//! 動画ピンの mp4 の書き出し。Media Foundation の Sink Writer で H.264 にし、完成した一時ファイルを渡す。
//! トリム・削除の計画を GIF と共有。合成が不要な全面差分は RGB32 の入力面に直接展開する。

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{Error, HSTRING, Interface, Result};

use crate::audio::{Audio, Cut};
use crate::clip::{
    FrameStore, GifOptions, Lock, Prediction, Quality, SampleFn, Sizer, TARGET, changed_frames,
    plan_frames, reduce, render_frames, store_scaled_size,
};
use crate::mf::Mf;

/// Windows の H.264 エンコーダ (MFT) が受ける寸法: 16 × 16 の升の数が 36864 (4096 × 2304、レベル 5.2 の上限) まで、
/// 各辺は 34 以上 (32 は通らない)。2026-12-10 にこの機械で `probe_encoder_sizes` で測った (KNOWLEDGE「mp4 の書き出し」)。
const MAX_MB: u32 = 36_864;
const MIN_SIDE: u32 = 34;
/// `eAVEncCommonRateControlMode_Quality`。
const RATE_QUALITY: u32 = 3;
/// サイズ上限に合わせるエンコードの回数の上限 (1 回目を含む)。
const FIT_PASSES: u32 = 4;
/// 画質を下げる段で止める、上限の割合の下端 (`lg-in4`)。
const FIT_LOW: f64 = 0.85;
/// H.264 の平均ビットレートの目安 (1 画素 1 フレームあたりのビット数)。
const BITS_PER_PIXEL: f64 = 0.15;
/// 上限調整の fps 比を計算する従来モデルの基準間隔。長尺のサイズ推定は別に扱う。
const KEY_SECS: f64 = 3.0;
/// 上限に合わせて下げる mp4 の fps の床 (fps のセグメントのいちばん低い値)。
pub const FPS_FLOOR: u32 = 15;

/// 品質のプリセットの画質 (`CODECAPI_AVEncCommonQuality`、0〜100。Q12)。バランスの 70 の根拠は d06c の
/// Context「ビットレート」。
pub fn quality_value(q: Quality) -> u32 {
    match q {
        Quality::High => 85,
        Quality::Balanced => 70,
        Quality::Small => 55,
    }
}

/// Sink Writer に先行投入し得る未圧縮 RGB32 データの上限。
const MP4_QUEUE_BYTES: u64 = 96 * 1024 * 1024;

fn can_queue_video(size: (u32, u32), frames: usize, has_audio: bool) -> bool {
    // 小さな削除結果は通常の書き手で足りる。長い映像・音声は別途キューの空きを確認する。
    !has_audio
        && (16..=1024).contains(&frames)
        && u128::from(size.0) * u128::from(size.1) * 4 * frames as u128
            <= u128::from(MP4_QUEUE_BYTES)
}

/// MF の時刻の単位 (100 ns)。
const HNS: u128 = 100;

/// 書き出しの寸法: (倍率の寸法を升の上限 `max_mb` に収めた中身の寸法, 広げた mp4 の寸法, 当てた倍率)。
/// 上限を超えるなら、縦横比を保つため倍率を下げる。奇数の辺と 34 に満たない辺は、最後の列・行を複製して広げる。
/// shortcut: 34 に満たない辺は複製した端の画素で埋まる。小さな録画が多いなら拡大に替える。
fn mp4_size(store: &FrameStore, pct: u32, max_mb: u32) -> ((u32, u32), (u32, u32), u32) {
    let even = |v: u32| (v + v % 2).max(MIN_SIDE);
    let mut p = pct.max(1);
    loop {
        let (w, h) = store_scaled_size(store, p);
        if even(w).div_ceil(16) * even(h).div_ceil(16) <= max_mb || p == 1 {
            return ((w, h), (even(w), even(h)), p);
        }
        p -= 1;
    }
}

/// 呼び出し元のスレッドで増やした COM の初期化回数を、同じスレッドで戻す。
struct ComApartment(std::marker::PhantomData<*mut ()>);

impl ComApartment {
    fn try_init() -> Option<Self> {
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        result.is_ok().then(|| Self(std::marker::PhantomData))
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// 予測または書き出しのワーカーごとに 1 つ。最初の実エンコードで初期化し、
/// 全試行と再試行が終わってから同じスレッドで MF → COM の順に解放する。
#[derive(Default)]
struct Session<'a> {
    mf: OnceCell<(Mf, Option<ComApartment>)>,
    stop: Option<&'a dyn Fn() -> bool>,
}

impl Session<'_> {
    fn start(&self) -> Result<()> {
        if self.mf.get().is_none() {
            let com = ComApartment::try_init();
            let _ = self.mf.set((Mf::start()?, com));
            #[cfg(test)]
            tests::STARTS.set(tests::STARTS.get() + 1);
        }
        Ok(())
    }
}

fn video_type(subtype: &windows::core::GUID, (w, h): (u32, u32), fps: u32) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        Ok(t)
    }
}

/// H.264 が参照中の入力を上書きせず、使用済みの RGB32 面を最大2枚のプールから再利用する。
fn video_sample_pool(input: &IMFMediaType) -> Result<IMFVideoSampleAllocatorEx> {
    unsafe {
        let mut raw = std::ptr::null_mut();
        MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)?;
        let pool = IMFVideoSampleAllocatorEx::from_raw(raw);
        pool.InitializeSampleAllocatorEx(1, 2, None, input)?;
        Ok(pool)
    }
}

fn pooled_sample(pool: &IMFVideoSampleAllocatorEx, pixels: &[u8]) -> Result<IMFSample> {
    unsafe {
        let sample = pool.AllocateSample()?;
        let buffer = sample.GetBufferByIndex(0)?;
        buffer.cast::<IMF2DBuffer>()?.ContiguousCopyFrom(pixels)?;
        buffer.SetCurrentLength(pixels.len() as u32)?;
        Ok(sample)
    }
}

/// 全面差分をデコーダー用の中間画面に写さず、書き手の RGB32 面に直接展開する。
fn full_sample(
    pool: &IMFVideoSampleAllocatorEx,
    frame: &crate::clip::PackedFrame<'_>,
    size: (u32, u32),
) -> Result<IMFSample> {
    struct Locked<'a>(&'a IMF2DBuffer2);
    impl Drop for Locked<'_> {
        fn drop(&mut self) {
            unsafe {
                let _ = self.0.Unlock2D();
            }
        }
    }

    let bytes = size.0 * size.1 * 4;
    unsafe {
        let sample = pool.AllocateSample()?;
        let buf = sample.GetBufferByIndex(0)?;
        let surface: IMF2DBuffer2 = buf.cast()?;
        let (mut line, mut pitch, mut base, mut len) =
            (std::ptr::null_mut(), 0, std::ptr::null_mut(), 0);
        surface.Lock2DSize(
            MF2DBuffer_LockFlags_Write,
            &mut line,
            &mut pitch,
            &mut base,
            &mut len,
        )?;
        let lock = Locked(&surface);
        if line.is_null() || line != base || pitch != (size.0 * 4) as i32 || len < bytes {
            return Err(Error::new(
                E_FAIL,
                "mp4: RGB32 surface is not packed top-down",
            ));
        }
        // 新規の面にも初期化済みのスライスを渡す。Lock2DSize の有効範囲を上で確認済み。
        std::ptr::write_bytes(line, 0, bytes as usize);
        let pixels = std::slice::from_raw_parts_mut(line, bytes as usize);
        if size == (1920, 1080) {
            frame.restore_1080p(pixels);
        } else {
            frame.restore(pixels);
        }
        std::mem::forget(lock);
        surface.Unlock2D()?;
        buf.SetCurrentLength(bytes)?;
        Ok(sample)
    }
}

/// 縮小して奇数の辺ができたら、プールの面に直接端を複製する。
fn padded_sample(
    pool: &IMFVideoSampleAllocatorEx,
    px: &[u8],
    inner: (u32, u32),
    size: (u32, u32),
) -> Result<IMFSample> {
    if inner.0 == 0
        || inner.1 == 0
        || inner.0 > size.0
        || inner.1 > size.1
        || u64::from(inner.0) * u64::from(inner.1) != (px.len() / 4) as u64
        || size.0 > i32::MAX as u32 / 4
        || u64::from(size.0) * u64::from(size.1) > u64::from(u32::MAX) / 4
    {
        return Err(Error::new(E_FAIL, "mp4: invalid RGB32 dimensions"));
    }
    unsafe {
        let sample = pool.AllocateSample()?;
        let buf = sample.GetBufferByIndex(0)?;
        let bytes = size.0 * size.1 * 4;
        let surface: IMF2DBuffer2 = buf.cast()?;
        let (mut line, mut pitch, mut base, mut capacity) =
            (std::ptr::null_mut(), 0, std::ptr::null_mut(), 0);
        surface.Lock2DSize(
            MF2DBuffer_LockFlags_Write,
            &mut line,
            &mut pitch,
            &mut base,
            &mut capacity,
        )?;
        // 2D 面を一度連続バッファに変換してから書き戻す処理を避ける。
        // 正のピッチで面全体を格納できる場合に限る。ほかは通常の sample に戻す。
        let row_bytes = size.0 * 4;
        let fits = pitch >= row_bytes as i32
            && (pitch as u64) * (u64::from(size.1) - 1) + u64::from(row_bytes)
                <= u64::from(capacity);
        if line.is_null() || line != base || !fits {
            surface.Unlock2D()?;
            return Err(Error::new(E_FAIL, "mp4: unsupported RGB32 pitch"));
        }
        let src_width = inner.0 as usize * 4;
        for y in 0..size.1 {
            let src = px.as_ptr().add(y.min(inner.1 - 1) as usize * src_width);
            let dst = line.add(y as usize * pitch as usize);
            std::ptr::copy_nonoverlapping(src, dst, src_width);
            for x in inner.0..size.0 {
                std::ptr::copy_nonoverlapping(src.add(src_width - 4), dst.add(x as usize * 4), 4);
            }
        }
        surface.Unlock2D()?;
        buf.SetCurrentLength(bytes)?;
        Ok(sample)
    }
}

/// `(w, h)` の BGRA を `(ew, eh)` (偶数) の RGB32 のサンプルに写す。足りない列と行は最後の列・行を複製する。
fn sample(px: &[u8], (w, h): (u32, u32), (ew, eh): (u32, u32)) -> Result<IMFSample> {
    let (w, h, ew, eh) = (w as usize, h as usize, ew as usize, eh as usize);
    let bytes = (ew * eh * 4) as u32;
    unsafe {
        let buf = MFCreateMemoryBuffer(bytes)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        let out = std::slice::from_raw_parts_mut(p, bytes as usize);
        if w == ew && h == eh {
            out.copy_from_slice(px);
        } else {
            for (y, row) in out.chunks_exact_mut(ew * 4).enumerate() {
                let src = &px[y.min(h - 1) * w * 4..][..w * 4];
                row[..w * 4].copy_from_slice(src);
                for x in w..ew {
                    row.copy_within((w - 1) * 4..w * 4, x * 4);
                }
            }
        }
        buf.Unlock()?;
        buf.SetCurrentLength(bytes)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        Ok(s)
    }
}

/// 書き出しの途中のファイル。落とすときに消す。
struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new() -> std::io::Result<Self> {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(crate::PRODUCT_NAME);
        std::fs::create_dir_all(&dir)?;
        let n = N.fetch_add(1, Ordering::Relaxed);
        Ok(Self(
            dir.join(format!("encoding-{}-{n}.mp4", std::process::id())),
        ))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Finalize 済みの MP4。一時ファイルは転送が終わるまで所有する。
pub struct CompletedMp4 {
    scratch: Scratch,
    pub len: u64,
}

impl CompletedMp4 {
    pub fn path(&self) -> &std::path::Path {
        &self.scratch.0
    }

    pub fn write_to(&self, dest: &mut std::fs::File) -> std::io::Result<()> {
        let mut source =
            std::io::BufReader::with_capacity(256 * 1024, std::fs::File::open(self.path())?);
        if std::io::copy(&mut source, dest)? != self.len {
            return Err(std::io::Error::other("incomplete mp4 transfer"));
        }
        Ok(())
    }
}

/// AAC のビットレート (バイト/秒。Windows の AAC のエンコーダが受けるのは 12000・16000・20000・24000)。
const AAC_BYTES_PER_SEC: u32 = 24_000;
/// 音のサンプル 1 つの長さ (フレーム数。100 ms)。
const AUDIO_CHUNK: u64 = crate::audio::RATE as u64 / 10;

/// mp4 に載せる音: 録画の音と、書き出すフレームの時間をつないだ区間 (`audio::kept_spans` から作る)、音量 (%、`audio::apply_volume`)。
pub type AudioSrc<'a> = (&'a Audio, &'a Cut, u32);

/// トリム・削除・注釈・倍率 (`opts.scale_pct`) を当てて mp4 (H.264、`audio` があれば AAC の音も) を作る。
/// サンプルの時刻は削除を詰めた累積の時刻 (可変フレームレート)。同じ画のフレームは前のサンプルの長さに足す。
/// 音は `audio.1` の区間をつないで映像の 0 から載せ、映像と同じ長さだけ書く (音の無い所は無音)。
/// 区間は削除とトリムで飛ばしたフレームの時間を除くので、詰めた映像と合う。切れ目は短くフェードする (`audio::Cut::read`)。
/// `progress(書いたフレーム数, フレーム数)` を始めに 0 で、以後 1 枚ごとに呼ぶ。
/// 呼ぶスレッドの COM と MF は自分で起こす。H.264 のエンコーダが無い環境 (N エディション) では Err。
/// 画質はバランス。書き出しは品質を選ぶ `encode_mp4_within` を通る (これはテストが直に呼ぶ)。
#[cfg(test)]
pub fn encode_mp4(
    store: &FrameStore,
    opts: &GifOptions,
    audio: Option<AudioSrc>,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<CompletedMp4> {
    encode_with(
        &Session::default(),
        store,
        opts,
        audio,
        quality_value(Quality::Balanced),
        MAX_MB,
        progress,
    )
}

/// 収まった画質と超えた画質の間に、まだ試せる整数がある場合だけ補間する。
fn interpolate_quality((ql, bl): (u32, usize), (qh, bh): (u32, usize), target: f64) -> Option<u32> {
    if qh.saturating_sub(ql) <= 1 {
        return None;
    }
    let (ll, lh) = ((bl as f64).ln(), (bh as f64).ln());
    let t = ((target.ln() - ll) / (lh - ll).max(1e-9)).clamp(0.0, 1.0);
    let q = (f64::from(ql) + t * f64::from(qh - ql)).round() as u32;
    Some(q.clamp(ql + 1, qh - 1))
}

/// `encode_mp4` を品質 `quality`・固定 `lock` で `limit` バイトに収める (`lg-in4`・`lg-keep1`・`lg-keep2`)。
/// 1 回目は選んだ設定 (`opts` の fps の上限と倍率、`quality` の画質) で作り、収まればそれを返す (上限の無いときと同じ)。
/// 超えたら試しエンコードでモデルを作り、fps → 倍率 → 画質の順に上限の `TARGET` に入る組を探して焼き直す
/// (`clip::reduce`)。fps と倍率を下げた回が収まれば、それを返す。
/// 画質を下げる段では、同じ fps と倍率で収まった回と超えた回の画質の間を、大きさの対数で補間して次を決め、
/// 上限の `FIT_LOW`〜100 % に入ったら止める。エンコードは 1 回目を含め最大 `FIT_PASSES` 回。
/// 最後が超えたら、収まった中でいちばん画質の高いものを返す。何も収まらなければ、いちばん小さいものと `true` を返す。
/// ビットレートの指定 (CBR・VBR) は Windows の H.264 エンコーダがほとんど守らない (平均 50 kbps の指定で
/// 画質 0 の 3 倍の大きさ、2026-12-14 に `size_limit_fits_by_lowering_quality` の素材で測った) ので、画質で下げる。
/// `progress(何回目, 書いたフレーム数, フレーム数)`。
#[allow(clippy::too_many_arguments)]
pub fn encode_mp4_within(
    store: &Arc<FrameStore>,
    cache: &SampleCache,
    mut opts: GifOptions,
    audio: Option<AudioSrc>,
    quality: Quality,
    lock: Lock,
    limit: Option<usize>,
    progress: &mut dyn FnMut(u32, usize, usize),
) -> Result<(CompletedMp4, bool)> {
    let q0 = quality_value(quality);
    let session = Session::default();
    let first = encode_with(&session, store, &opts, audio, q0, MAX_MB, &mut |d, n| {
        progress(1, d, n)
    })?;
    let Some(limit) = limit.filter(|&l| first.len as usize > l) else {
        return Ok((first, false));
    };
    let samples = cache.samples(store, &opts);
    // 短い素材では頭の窓が全体と一致する。音付きのファイルの長さは音なしの試し書きには使えない。
    if audio.is_none() {
        samples.remember(&opts, q0, first.len as usize);
    }
    let base = (opts.decimate_fps, q0);
    let mut encode = mp4_sampler(&session, store, &samples, Some(base), &|| false);
    let len = first.len as usize;
    // 元の設定で上限を超えた場合に限り、同じ条件で全区間を検証済みの候補を次に試す。
    let verified = *samples.verified.lock().unwrap_or_else(|e| e.into_inner());
    let next = verified
        .filter(|v| v.matches(limit, audio.is_some(), q0, lock))
        .map(|v| v.prediction);
    let (file, _, bytes) = fit_mp4(
        store,
        &mut opts,
        q0,
        lock,
        limit,
        audio.is_some(),
        (first, len),
        next,
        &mut encode,
        |pass, o, q| {
            let file = encode_with(&session, store, o, audio, q, MAX_MB, &mut |d, n| {
                progress(pass, d, n)
            })?;
            let bytes = file.len as usize;
            eprintln!(
                "mp4: pass {pass} {:?} fps {}% quality {q}: {bytes} bytes, limit {limit}",
                o.decimate_fps, o.scale_pct
            );
            Ok((file, bytes))
        },
    )?;
    Ok((file, bytes > limit))
}

type Settings = (u32, u32, u32);

fn initial_settings(opts: &GifOptions, native: u32, q: u32) -> Settings {
    (
        opts.decimate_fps
            .filter(|&f| f > 0)
            .unwrap_or(native)
            .min(native),
        opts.scale_pct,
        q,
    )
}

/// 予測と本番で、同じ順序で設定を下げ、同じ規則で最終候補を選ぶ。
/// 本番はファイルを保持し、予測は各候補の映像サイズと音声の見込みだけを使う。
#[allow(clippy::too_many_arguments)]
fn fit_mp4<T>(
    store: &FrameStore,
    opts: &mut GifOptions,
    q0: u32,
    lock: Lock,
    limit: usize,
    audio: bool,
    (first, first_len): (T, usize),
    verified: Option<Prediction<u32>>,
    encode: &mut SampleFn<u32>,
    mut write: impl FnMut(u32, &mut GifOptions, u32) -> Result<(T, usize)>,
) -> Result<(T, Settings, usize)> {
    let native = crate::clip::source_fps(store, opts);
    let initial = initial_settings(opts, native, q0);
    let extra = if audio {
        audio_bytes(duration_secs(store, opts))
    } else {
        0.0
    };
    let mut model = None;
    let target = limit as f64 * TARGET;
    let mut cur = initial;
    // 焼いた回の (fps, 倍率, 画質) と大きさ。
    let mut tried = vec![(cur, first_len)];
    let mut best: Option<(T, Settings, usize)> = None;
    let mut smallest = (first, initial, first_len);
    for pass in 2..=FIT_PASSES {
        let (f, s, q) = cur;
        let same = |t: &&((u32, u32, u32), usize)| (t.0.0, t.0.1) == (f, s);
        let fit = tried
            .iter()
            .filter(same)
            .filter(|t| t.1 <= limit)
            .max_by_key(|t| t.0.2);
        let over = tried
            .iter()
            .filter(same)
            .filter(|t| t.1 > limit)
            .min_by_key(|t| t.0.2);
        let next = if let Some(p) = verified.filter(|_| pass == 2) {
            Some((p.fps, p.scale_pct, p.quality))
        } else {
            match (fit, over) {
                // 収まった画質と超えた画質の間を、大きさの対数で補間する。間に整数が無ければ止める。
                (Some(&((_, _, ql), bl)), Some(&((_, _, qh), bh))) => {
                    interpolate_quality((ql, bl), (qh, bh), target).map(|q| (f, s, q))
                }
                (Some(_), _) => None,
                (None, _) => {
                    // 直前の回の実測と予測の比でモデルを直し、今の組から下げる。
                    let last = tried.last().map_or(0, |t| t.1) as f64;
                    // fps をこれ以上下げないときは、補正後の予測は直前の映像サイズ × 面積比。
                    // 品質もそのままで収まれば、fps モデルを作る試し書きは不要。
                    let scale = if (f <= FPS_FLOOR || lock == Lock::Fps) && lock != Lock::Scale {
                        let area = |pct| {
                            let (w, h) = mp4_size(store, pct, MAX_MB).1;
                            f64::from(w) * f64::from(h)
                        };
                        let current = area(s);
                        (crate::clip::SCALE_FLOOR..s).rev().find(|&pct| {
                            (last - extra).max(1.0) * area(pct) / current + extra <= target
                        })
                    } else {
                        None
                    };
                    let n = if let Some(pct) = scale {
                        (f, pct, q)
                    } else {
                        if model.is_none() {
                            // 倍率を下げた後で初めて品質を探す場合も、元の条件でモデルを作る。
                            let saved = (opts.decimate_fps, opts.scale_pct);
                            opts.decimate_fps = (initial.0 < native).then_some(initial.0);
                            opts.scale_pct = initial.1;
                            model = mp4_sizer(store, opts, q0, encode);
                            (opts.decimate_fps, opts.scale_pct) = saved;
                        }
                        let Some(sizer) = model.as_mut() else { break };
                        let predicted =
                            sizer.ratio(opts, q, encode).unwrap_or(1.0) * sizer.estimate(f, s);
                        let c = (last - extra).max(1.0) / predicted.max(1.0);
                        let qualities: Vec<u32> = (0..=q).rev().collect();
                        reduce(f, s, &qualities, lock, FPS_FLOOR, |f, s, q| {
                            sizer.ratio(opts, q, encode).unwrap_or(1.0) * sizer.estimate(f, s) * c
                                + extra
                                <= target
                        })
                    };
                    (n != cur).then_some(n)
                }
            }
        };
        let Some(next) = next else {
            break;
        };
        let (f, s, q) = next;
        opts.decimate_fps = (f < native).then_some(f);
        opts.scale_pct = s;
        let (file, len) = write(pass, opts, q)?;
        tried.push((next, len));
        cur = next;
        if len <= limit {
            let done = q == q0 || len as f64 >= limit as f64 * FIT_LOW;
            if best
                .as_ref()
                .is_none_or(|(_, (_, _, quality), _)| q > *quality)
            {
                best = Some((file, next, len));
            }
            if done {
                break;
            }
        } else if len < smallest.2 {
            smallest = (file, next, len);
        }
    }
    Ok(best.unwrap_or(smallest))
}

fn duration_secs(store: &FrameStore, opts: &GifOptions) -> f64 {
    plan_frames(store, opts).iter().map(|p| p.1).sum::<u128>() as f64 / 1e9
}

/// mp4 の音の大きさ (バイト): AAC の平均のバイト毎秒 × 秒。
fn audio_bytes(secs: f64) -> f64 {
    f64::from(AAC_BYTES_PER_SEC) * secs
}

/// ピンごとに直近の映像条件 1 組だけを保持。試し書きは音なしなので音声・上限・固定の変更では捨てない。
/// 元の録画や一時ファイル、注釈の画素は保持しない。
#[derive(Default)]
pub struct SampleCache(Mutex<Option<SampleSet>>);

struct SampleSet {
    store: Weak<FrameStore>,
    signature: u64,
    samples: Arc<Samples>,
}

impl SampleCache {
    fn samples(&self, store: &Arc<FrameStore>, opts: &GifOptions) -> Arc<Samples> {
        let mut h = DefaultHasher::new();
        opts.range.hash(&mut h);
        opts.deleted.hash(&mut h);
        opts.end.hash(&mut h);
        opts.scale_pct.hash(&mut h);
        opts.decimate_fps.hash(&mut h);
        for seg in &opts.annots {
            seg.frames.hash(&mut h);
            seg.layer.hash(&mut h);
            seg.mosaics.hash(&mut h);
        }
        let signature = h.finish();
        let weak = Arc::downgrade(store);
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = &*slot
            && entry.store.ptr_eq(&weak)
            && entry.signature == signature
        {
            return entry.samples.clone();
        }
        let samples = Arc::new(Samples::default());
        *slot = Some(SampleSet {
            store: weak,
            signature,
            samples: samples.clone(),
        });
        samples
    }
}

type Trial = (Range<usize>, Option<u32>, u32);
type TrialSize = Arc<Mutex<Option<usize>>>;

#[derive(Default)]
struct Samples {
    sizes: Mutex<HashMap<(Trial, u32), TrialSize>>,
    verified: Mutex<Option<VerifiedFit>>,
}

impl Samples {
    fn slot(&self, key: Trial, scale: u32) -> TrialSize {
        self.sizes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((key, scale))
            .or_default()
            .clone()
    }

    fn remember(&self, o: &GifOptions, q: u32, size: usize) {
        *self
            .slot((o.range.clone(), o.decimate_fps, q), o.scale_pct)
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(size);
    }
}

/// 音なしの試し書きから先頭 1 枚分 (コンテナを含む) を見積もる。
/// H.264 のまま 2 枚目以降のバイト数を引く。2 枚目以降の stsz の項目 (各 4 バイト) も除く。
/// 読めなければ Sizer が先頭 1 枚だけを従来どおり書き出す。
fn first_frame_bytes(mp4: &CompletedMp4) -> Option<usize> {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut bytes = usize::try_from(mp4.len).ok()?;
    let mut seen = false;
    unsafe {
        let reader =
            MFCreateSourceReaderFromURL(&HSTRING::from(mp4.path().as_os_str()), None).ok()?;
        let ty = reader.GetCurrentMediaType(stream).ok()?;
        if ty.GetGUID(&MF_MT_SUBTYPE).ok()? != MFVideoFormat_H264 {
            return None;
        }
        loop {
            let (mut flags, mut sample) = (0, None);
            reader
                .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                .ok()?;
            if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                return None;
            }
            if let Some(s) = sample {
                if seen {
                    let payload = s.GetTotalLength().ok()? as usize;
                    bytes = bytes.checked_sub(payload)?.checked_sub(4)?;
                }
                seen = true;
            } else if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 == 0 {
                return None;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return (seen && bytes > 0).then_some(bytes);
            }
        }
    }
}

/// 同じ窓を予測と書き出しが同時に求めたときだけ待ち合わせる。失敗・中止は記録しない。
fn mp4_sampler<'a>(
    session: &'a Session<'_>,
    store: &'a FrameStore,
    samples: &'a Samples,
    base: Option<(Option<u32>, u32)>,
    stop: &'a dyn Fn() -> bool,
) -> impl FnMut(&GifOptions, u32) -> Option<usize> + 'a {
    move |o, q| {
        if stop() {
            return None;
        }
        let slot = samples.slot((o.range.clone(), o.decimate_fps, q), o.scale_pct);
        let mut size = slot.lock().unwrap_or_else(|e| e.into_inner());
        if stop() {
            return None;
        }
        if size.is_none() {
            let m = encode_with(session, store, o, None, q, MAX_MB, &mut |_, _| {}).ok()?;
            // Sizer は基準の窓の直後に同じ fps・品質で先頭 1 枚を求める。
            // 素材 fps 以上の指定は None に正規化される。半速・品質探索の窓は読み返さない。
            if o.range.len() > 1
                && let Some((fps, quality)) = base
                && q == quality
                && (o.decimate_fps.is_none() || o.decimate_fps == fps)
                && let Some(first) = first_frame_bytes(&m)
            {
                let start = o.range.start;
                let head = samples.slot((start..start + 1, o.decimate_fps, q), o.scale_pct);
                head.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(first);
            }
            *size = Some(m.len as usize);
        }
        *size
    }
}

fn mp4_sizer(
    store: &FrameStore,
    opts: &mut GifOptions,
    q0: u32,
    encode: &mut SampleFn<u32>,
) -> Option<Sizer<u32>> {
    Sizer::sample(
        store,
        opts,
        q0,
        &|plan| changed_frames(store, plan),
        &|s| {
            let (w, h) = mp4_size(store, s, MAX_MB).1;
            f64::from(w) * f64::from(h)
        },
        KEY_SECS,
        encode,
    )
}

/// 先に必要になる小さな窓だけを、全体の試し書きと並行して測る。
/// 本体の MF セッションをスレッド間で渡さない。先行計測できなくても通常の経路で再試行する。
fn prefetch<R>(
    store: &FrameStore,
    samples: &Samples,
    opts: &GifOptions,
    q: u32,
    jobs: &[(Range<usize>, Option<u32>)],
    stop: &(dyn Fn() -> bool + Sync),
    run: impl FnOnce() -> R,
) -> R {
    if jobs.is_empty() || !opts.annots.is_empty() || stop() {
        return run();
    }
    let (w, h) = store_scaled_size(store, 100);
    if u64::from(w) * u64::from(h) > 1280 * 720 {
        return run();
    }
    // 全体と並走する上限調整は3ワーカー。独立した長尺の窓は1巡で測れるようにする。
    let windows_only = jobs.iter().all(|(_, f)| *f == opts.decimate_fps);
    let workers = std::thread::available_parallelism()
        .map_or(0, |n| n.get() / 4)
        .min(if windows_only { LONG_WINDOWS } else { 3 });
    if workers == 0 {
        return run();
    }
    let ready = |(r, fps): &(Range<usize>, Option<u32>)| {
        samples
            .slot((r.clone(), *fps, q), opts.scale_pct)
            .try_lock()
            .is_ok_and(|v| v.is_some())
    };
    if jobs.iter().all(ready) {
        return run();
    }
    std::thread::scope(|scope| {
        for worker in 0..workers.min(jobs.len()) {
            let _ = std::thread::Builder::new().spawn_scoped(scope, move || {
                let session = Session {
                    stop: Some(stop),
                    ..Session::default()
                };
                let mut o = GifOptions {
                    range: 0..0,
                    decimate_fps: None,
                    deleted: opts.deleted.clone(),
                    end: opts.end,
                    scale_pct: opts.scale_pct,
                    annots: Vec::new(),
                };
                for (r, f) in jobs.iter().skip(worker).step_by(workers) {
                    if stop() {
                        break;
                    }
                    o.range = r.clone();
                    o.decimate_fps = *f;
                    let base = (*f == opts.decimate_fps).then_some((*f, q));
                    let mut encode = mp4_sampler(&session, store, samples, base, stop);
                    if encode(&o, q).is_none() {
                        break;
                    }
                }
            });
        }
        run()
    })
}

const LONG_WINDOWS: usize = 5;
/// 実録画の試し書きを読み戻すと、30 fps は 60 枚、15 fps は 30 枚おきに CleanPoint が付いた。
const LONG_KEY_SECS: f64 = 2.0;

// 変化の少ない窓を含み、区間によって後続フレームの平均が一桁以上違う場合に限る。
fn needs_more_windows(width: usize, low: f64, high: f64) -> bool {
    width >= 16 && high > 16.0 * low
}

/// 長尺を等分して各区間の中央を測る。窓を短くし、窓内の次のキーフレームを
/// 2 枚目以降の平均に入れない。全区間の先頭と末尾ばかりに重みを置かない。
fn long_estimate(
    store: &FrameStore,
    o: &mut GifOptions,
    q: u32,
    samples: &Samples,
    session: &Session<'_>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<usize> {
    let plan = plan_frames(store, o);
    let secs = plan.iter().map(|p| p.1).sum::<u128>() as f64 / 1e9;
    let rate = (plan.len() as f64 / secs).round().clamp(1.0, 120.0);
    let key_interval = (rate * LONG_KEY_SECS) as usize;
    let width = 24
        .min(plan.len() / LONG_WINDOWS)
        .min(key_interval.saturating_sub(1));
    let mut encode = mp4_sampler(session, store, samples, Some((o.decimate_fps, q)), stop);
    if width < 3 {
        let model = mp4_sizer(store, o, q, &mut encode)?;
        return Some(model.estimate(model.fps0(), o.scale_pct) as usize);
    }
    let saved = o.range.clone();
    let mut sample = || -> Option<usize> {
        let (mut heads, mut body, mut steps, mut windows) = (0, 0, 0, 0);
        // 静止と動きが混在すると中央の窓だけでは動き出しが抜ける。
        // そのときだけ分割数を変え、最初とずれた位置の短い窓を追加する。
        for (count, width) in [(LONG_WINDOWS, width), (LONG_WINDOWS - 1, width.min(16))] {
            let ranges: Vec<_> = (0..count)
                .map(|k| {
                    let start = ((2 * k + 1) * plan.len() / count - width) / 2;
                    (
                        plan[start].0..plan.get(start + width).map_or(saved.end, |p| p.0),
                        o.decimate_fps,
                    )
                })
                .collect();
            prefetch(store, samples, o, q, &ranges, stop, || ());
            let (mut low, mut high) = (f64::INFINITY, 0.0_f64);
            for (range, _) in ranges {
                o.range = range.clone();
                let frames = changed_frames(store, &plan_frames(store, o));
                let bytes = encode(o, q)?;
                o.range = range.start..range.start + 1;
                let first = encode(o, q)?;
                let rest = bytes.saturating_sub(first);
                let delta = rest as f64 / frames.saturating_sub(1).max(1) as f64;
                low = low.min(delta);
                high = high.max(delta);
                heads += first;
                body += rest;
                steps += frames.saturating_sub(1);
                windows += 1;
            }
            if !needs_more_windows(width, low, high) {
                break;
            }
        }
        let n = changed_frames(store, &plan) as f64;
        let keys = (n / (LONG_KEY_SECS * rate)).ceil().max(1.0);
        let delta = body as f64 / steps.max(1) as f64;
        Some((heads as f64 / windows as f64 * keys + delta * (n - keys).max(0.0)) as usize)
    };
    let result = sample();
    o.range = saved;
    result
}

/// 試し書きは無音。AAC の平均レートに含まれないコンテナとサンプル表の余裕を、
/// 倍率の選定と実測の合否判定の両方で同じだけ確保する。
fn audio_margin(extra: usize) -> usize {
    if extra > 0 { 4096 + extra / 100 } else { 0 }
}

fn near_target(bytes: usize, cap: usize, extra: usize) -> bool {
    let margin = audio_margin(extra);
    bytes > 0 && bytes as f64 >= cap as f64 * TARGET && bytes <= cap.saturating_sub(margin)
}

/// 上限に収まる倍率の初期値。H.264 のサイズは縮小すると画素数ほどは減らない。
/// 実録画の面積比に対する指数を 7/8 と置く。表示にはこの式でなく候補の全区間の実測を使う。
fn scale_for_budget(store: &FrameStore, scale: u32, video: f64, budget: f64) -> Option<u32> {
    let area = |pct| {
        let (w, h) = mp4_size(store, pct, MAX_MB).1;
        f64::from(w) * f64::from(h)
    };
    let max_area = area(scale) * (budget / video).powf(8.0 / 7.0);
    (crate::clip::SCALE_FLOOR..scale)
        .rev()
        .find(|&s| area(s) <= max_area)
}

#[derive(Clone, Copy)]
struct VerifiedFit {
    limit: usize,
    audio: bool,
    prediction: Prediction<u32>,
}

impl VerifiedFit {
    fn matches(&self, limit: usize, audio: bool, q: u32, lock: Lock) -> bool {
        lock == Lock::None
            && self.limit == limit
            && self.audio == audio
            && self.prediction.quality == q
    }
}

/// 頭・中・末を最終候補の fps だけで測る。窓が個別に持つ先頭フレームを引き、
/// Sizer と同じように先頭の大きさと後続の平均を全体の枚数へ換算する。
fn floor_video_bytes(
    store: &FrameStore,
    opts: &mut GifOptions,
    windows: Vec<Range<usize>>,
    q: u32,
    samples: &Samples,
    session: &Session<'_>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<f64> {
    let n = changed_frames(store, &plan_frames(store, opts));
    let jobs: Vec<_> = windows
        .into_iter()
        .map(|r| (r, opts.decimate_fps))
        .collect();
    prefetch(store, samples, opts, q, &jobs, stop, || ());
    let mut measure = mp4_sampler(session, store, samples, Some((opts.decimate_fps, q)), stop);
    let mut head = None;
    let (mut delta, mut steps) = (0usize, 0usize);
    for (range, _) in jobs {
        let start = range.start;
        opts.range = range;
        let count = changed_frames(store, &plan_frames(store, opts));
        let bytes = measure(opts, q)?;
        opts.range = start..start + 1;
        let first = measure(opts, q)?;
        head.get_or_insert(first);
        delta += bytes.saturating_sub(first);
        steps += count.saturating_sub(1);
    }
    if steps == 0 {
        return None;
    }
    let keys = (n as f64 / (KEY_SECS * f64::from(FPS_FLOOR))).ceil();
    let mean = delta as f64 / steps as f64;
    Some(n as f64 * mean + keys * (head? as f64 - mean).max(0.0))
}

/// fps の床でも上限を超えそうなら、縮小する候補だけ全区間で検証する。
/// 余りが大きい、上限ぎりぎり、または見積もりが外れたときは従来の探索で確認する。
#[allow(clippy::too_many_arguments)]
fn verify_fit(
    store: &FrameStore,
    opts: &mut GifOptions,
    initial: Settings,
    cap: usize,
    extra: usize,
    samples: &Samples,
    session: &Session<'_>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Prediction<u32>> {
    let (fps, scale, q) = initial;
    if !(FPS_FLOOR..=2 * FPS_FLOOR).contains(&fps) || !opts.annots.is_empty() || stop() {
        return None;
    }
    let budget = cap as f64 * TARGET - extra as f64 - audio_margin(extra) as f64;
    let (w, h) = mp4_size(store, scale, MAX_MB).1;
    let plan = plan_frames(store, opts);
    let rough = f64::from(w) * f64::from(h) * plan.len() as f64 * BITS_PER_PIXEL / 8.0;
    if budget <= 0.0 || rough <= budget {
        return None;
    }
    let floor = (FPS_FLOOR < crate::clip::source_fps(store, opts)).then_some(FPS_FLOOR);
    let windows = crate::clip::sample_windows(&plan, opts.range.end.min(store.len()));
    let mut measure = mp4_sampler(session, store, samples, None, stop);
    let video = if windows.len() == 1 && fps == 2 * FPS_FLOOR {
        // 窓が全体の短い素材は、先に半分の fps だけを実測できる。
        let saved = opts.decimate_fps;
        opts.decimate_fps = floor;
        let size = measure(opts, q);
        opts.decimate_fps = saved;
        size? as f64
    } else {
        // 窓のほうが割高になる中間の長さは、従来の全区間計測に任せる。
        let sampled = plan
            .iter()
            .filter(|p| windows.iter().any(|w| w.contains(&p.0)))
            .count();
        if plan.len() < 4 * sampled {
            return None;
        }
        // 目的の fps は既知。fps 間を補間するための全速・半速の組は要らない。
        let saved = (opts.range.clone(), opts.decimate_fps);
        opts.decimate_fps = floor;
        let estimate = floor_video_bytes(store, opts, windows, q, samples, session, stop);
        (opts.range, opts.decimate_fps) = saved;
        estimate?
    };
    if video + extra as f64 <= cap as f64 || !video.is_finite() {
        return None;
    }
    let pct = scale_for_budget(store, scale, video, budget)?;
    // 大幅な縮小は面積近似の誤差が大きい。
    if pct * 3 < scale * 2 {
        return None;
    }
    let saved = (opts.decimate_fps, opts.scale_pct);
    opts.decimate_fps = floor;
    opts.scale_pct = pct;
    let size = measure(opts, q);
    (opts.decimate_fps, opts.scale_pct) = saved;
    let bytes = size?.checked_add(extra)?;
    // AAC とコンテナの実サイズは平均レートより大きくなりうる。
    if !near_target(bytes, cap, extra) || stop() {
        return None;
    }
    Some(Prediction {
        bytes: bytes as u64,
        fps: FPS_FLOOR,
        scale_pct: pct,
        quality: q,
        reduced: true,
        over: false,
        fit_secs: None,
    })
}

/// mp4 の予測 (`lg-no2`: 式ではなく試しエンコード)。`opts` の fps の上限・倍率と `quality` を選んだ設定とし、
/// `limit` (バイト) に合わせて下げた後を返す。品質は画質の値 (0〜100)。`audio` なら音の大きさを足す。
/// 裏のスレッドから呼ぶ。`stop()` が真になったら試し書き中でもフレームの区切りでやめる。
#[allow(clippy::too_many_arguments)]
pub fn predict_mp4(
    store: &Arc<FrameStore>,
    cache: &SampleCache,
    mut opts: GifOptions,
    quality: Quality,
    lock: Lock,
    limit: Option<usize>,
    audio: bool,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Prediction<u32>> {
    let q0 = quality_value(quality);
    if stop() {
        return None;
    }
    let session = Session {
        stop: Some(stop),
        ..Session::default()
    };
    let samples = cache.samples(store, &opts);
    let base = (opts.decimate_fps, q0);

    let (w, h) = store_scaled_size(store, 100);
    let whole = opts.range.len() as u64
        <= (1920u64 * 1080 * 240 / (u64::from(w) * u64::from(h)).max(1)).min(1800);
    let secs = duration_secs(store, &opts);
    let long = secs > 30.0;
    let extra = if audio { audio_bytes(secs) as usize } else { 0 };
    let native = crate::clip::source_fps(store, &opts);
    let initial = initial_settings(&opts, native, q0);
    if whole
        && !long
        && lock == Lock::None
        && let Some(cap) = limit
        && let Some(prediction) = verify_fit(
            store, &mut opts, initial, cap, extra, &samples, &session, stop,
        )
    {
        *samples.verified.lock().unwrap_or_else(|e| e.into_inner()) = Some(VerifiedFit {
            limit: cap,
            audio,
            prediction,
        });
        return Some(prediction);
    }
    if stop() {
        return None;
    }
    let mut encode = mp4_sampler(&session, store, &samples, Some(base), stop);
    let trial = |o: &mut GifOptions, q| {
        let video = if long {
            long_estimate(store, o, q, &samples, &session, stop)?
        } else if whole {
            mp4_sampler(&session, store, &samples, None, stop)(o, q)?
        } else {
            let mut window =
                mp4_sampler(&session, store, &samples, Some((o.decimate_fps, q)), stop);
            let model = mp4_sizer(store, o, q, &mut window)?;
            let audio_size = if audio {
                audio_bytes(model.secs())
            } else {
                0.0
            };
            return (!stop())
                .then_some((model.estimate(model.fps0(), o.scale_pct) + audio_size) as usize);
        };
        (!stop()).then_some(video.saturating_add(extra))
    };
    let first = if whole && !long && initial.0 > FPS_FLOOR && lock != Lock::Fps && limit.is_some() {
        let plan = plan_frames(store, &opts);
        let (ew, eh) = mp4_size(store, opts.scale_pct, MAX_MB).1;
        let rough =
            f64::from(ew) * f64::from(eh) * plan.len() as f64 * BITS_PER_PIXEL / 8.0 + extra as f64;
        if limit.is_some_and(|cap| (cap as f64) < rough) {
            let windows = crate::clip::sample_windows(&plan, opts.range.end.min(store.len()));
            let mut jobs = Vec::new();
            let one = windows.len() == 1;
            for range in windows {
                if range != opts.range {
                    jobs.push((range.clone(), opts.decimate_fps));
                }
                jobs.push((range, Some(initial.0 / 2)));
            }
            // 1 窓の短い素材は最初の試し書きから先頭サイズも得られる。
            prefetch(store, &samples, &opts, q0, &jobs, stop, || {
                let size = if one {
                    encode(&opts, q0)
                } else {
                    mp4_sampler(&session, store, &samples, None, stop)(&opts, q0)
                };
                size.map(|b| b.saturating_add(extra))
            })?
        } else {
            trial(&mut opts, q0)?
        }
    } else {
        trial(&mut opts, q0)?
    };
    let ((), settings, bytes) = if let Some(cap) = limit.filter(|&cap| first > cap) {
        fit_mp4(
            store,
            &mut opts,
            q0,
            lock,
            cap,
            audio,
            ((), first),
            None,
            &mut encode,
            |_, o, q| {
                trial(o, q)
                    .map(|bytes| ((), bytes))
                    .ok_or_else(|| Error::new(E_FAIL, "mp4: prediction cancelled or failed"))
            },
        )
        .ok()?
    } else {
        ((), initial, first)
    };
    if stop() {
        return None;
    }
    let over = limit.is_some_and(|cap| bytes > cap);
    let fit_secs = limit.filter(|_| over).and_then(|cap| {
        let fit = (secs * cap as f64 * TARGET / bytes.max(1) as f64).floor();
        (fit >= 1.0 && fit < secs).then_some(fit)
    });
    Some(Prediction {
        bytes: bytes as u64,
        fps: settings.0,
        scale_pct: settings.1,
        quality: settings.2,
        reduced: settings != initial,
        over,
        fit_secs,
    })
}

fn audio_type(aac: bool) -> Result<IMFMediaType> {
    use crate::audio::{CHANNELS, RATE};
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(
            &MF_MT_SUBTYPE,
            if aac {
                &MFAudioFormat_AAC
            } else {
                &MFAudioFormat_PCM
            },
        )?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
        if aac {
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SEC)?;
        } else {
            t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS * 2)?;
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * CHANNELS * 2)?;
        }
        Ok(t)
    }
}

// エンコーダーが出力を始める前にも複数コマを受け取れるようにする。
fn video_queue_limit(frame_bytes: u32) -> Option<u32> {
    let window = frame_bytes.checked_mul(32)?;
    (window <= 32 * 1024 * 1024).then_some(window.max(8 * 1024 * 1024))
}

/// 縮小の試し書きでは、フレームを用意する間にもエンコードを進める。
/// 音声なしの単一ストリームだけ。32 枚で既存の全体予算を超える場合は同期に戻す。
fn trial_queue_limit(trial: bool, pct: u32, bytes: u32) -> Option<u32> {
    let queue = bytes.checked_mul(32)?;
    (trial && pct < 100 && u64::from(queue) <= MP4_QUEUE_BYTES).then_some(queue)
}

const AUDIO_QUEUE_BYTES: u32 = 1024 * 1024;

struct StreamQueue<'a> {
    limit: u32,
    retry_default: &'a Cell<bool>,
}

impl StreamQueue<'_> {
    fn wait(&self, sink: &IMFSinkWriter, stream: u32, bytes: u32) -> Result<()> {
        let mut stats = MF_SINK_WRITER_STATISTICS {
            cb: std::mem::size_of::<MF_SINK_WRITER_STATISTICS>() as u32,
            ..Default::default()
        };
        let start = std::time::Instant::now();
        loop {
            if let Err(e) = unsafe { sink.GetStatistics(stream, &mut stats) } {
                self.retry_default.set(true);
                return Err(e);
            }
            if stats.dwByteCountQueued <= self.limit - bytes {
                return Ok(());
            }
            // 別ストリームの入力を待つコーデックなどで停止したら、標準の流量制御で最初から書く。
            if start.elapsed() >= std::time::Duration::from_secs(2) {
                self.retry_default.set(true);
                return Err(Error::new(E_FAIL, "mp4: input queue stalled"));
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

/// 音の書き手: 映像を書いた時刻まで、音を `AUDIO_CHUNK` ずつ書く (映像と音を交互に渡し、Sink Writer に溜めない)。
struct AudioOut<'a> {
    audio: &'a Audio,
    cut: &'a Cut,
    /// 音量 (%)。
    volume: u32,
    index: u32,
    /// 書いたフレーム数。
    done: u64,
    pcm: Vec<i16>,
    queue: Option<StreamQueue<'a>>,
}

impl AudioOut<'_> {
    /// 映像の時刻 `to_ns` までの音を書く。
    fn write_until(&mut self, sink: &IMFSinkWriter, to_ns: u128) -> Result<()> {
        let rate = u64::from(crate::audio::RATE);
        let want = (to_ns * u128::from(rate) / 1_000_000_000) as u64;
        while self.done < want {
            let n = (want - self.done).min(AUDIO_CHUNK);
            self.pcm.resize((n * 2) as usize, 0);
            self.cut.read(self.audio, self.done, &mut self.pcm);
            crate::audio::apply_volume(&mut self.pcm, self.volume);
            let bytes = (n * 4) as u32;
            unsafe {
                if let Some(queue) = &self.queue {
                    queue.wait(sink, self.index, bytes)?;
                }
                let buf = MFCreateMemoryBuffer(bytes)?;
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None)?;
                std::ptr::copy_nonoverlapping(self.pcm.as_ptr() as *const u8, p, bytes as usize);
                buf.Unlock()?;
                buf.SetCurrentLength(bytes)?;
                let s = MFCreateSample()?;
                s.AddBuffer(&buf)?;
                let hns = |f: u64| (u128::from(f) * 10_000_000 / u128::from(rate)) as i64;
                s.SetSampleTime(hns(self.done))?;
                s.SetSampleDuration(hns(self.done + n) - hns(self.done))?;
                sink.WriteSample(self.index, &s)?;
            }
            self.done += n;
        }
        Ok(())
    }
}

/// `encode_mp4` の本体。画質と寸法の上限を引数で受ける (テストが効き目と上限を測る)。
fn encode_with(
    session: &Session<'_>,
    store: &FrameStore,
    opts: &GifOptions,
    audio: Option<AudioSrc>,
    quality: u32,
    max_mb: u32,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<CompletedMp4> {
    session.start()?;
    #[cfg(test)]
    tests::ENCODES.with_borrow_mut(|v| v.push((opts.range.clone(), opts.decimate_fps, quality)));
    let trial = session.stop.is_some();
    let retry_default = Cell::new(false);
    let mut reported = None;
    let mut report_once = |done, total| {
        if session.stop.is_some_and(|stop| stop()) {
            return Err(Error::new(E_FAIL, "mp4: prediction cancelled"));
        }
        if reported.is_none_or(|last| done > last) {
            reported = Some(done);
            progress(done, total);
        }
        Ok(())
    };
    let first = encode_attempt(
        store,
        opts,
        audio,
        quality,
        max_mb,
        &retry_default,
        trial,
        &mut report_once,
    );
    if first.is_err() && retry_default.get() {
        return encode_attempt(
            store,
            opts,
            audio,
            quality,
            max_mb,
            &retry_default,
            trial,
            &mut report_once,
        );
    }
    first
}

#[allow(clippy::too_many_arguments)]
fn encode_attempt(
    store: &FrameStore,
    opts: &GifOptions,
    audio: Option<AudioSrc>,
    quality: u32,
    max_mb: u32,
    retry_default: &Cell<bool>,
    trial: bool,
    progress: &mut dyn FnMut(usize, usize) -> Result<()>,
) -> Result<CompletedMp4> {
    crate::insight_scope!("mp4_encode");
    let (inner, size, pct) = mp4_size(store, opts.scale_pct, max_mb);
    if pct != opts.scale_pct {
        eprintln!(
            "mp4: {}% exceeds the encoder limit of {max_mb} macroblocks, using {pct}%",
            opts.scale_pct
        );
    }
    // fps はエンコーダのビットの配分の目安。時刻はサンプルごとに渡す。
    let plan = plan_frames(store, opts);
    let ns: u128 = plan.iter().map(|frame| frame.1).sum();
    let secs = ns as f64 / 1e9;
    let fps = if secs > 0.0 {
        ((plan.len() as f64 / secs).round() as u32).clamp(1, 120)
    } else {
        30
    };
    unsafe {
        // メモリの IStream (`MFCreateMFByteStreamOnStream`) では MP4 の sink の `BeginWriting` が E_INVALIDARG を返し、
        // `MFCreateTempFile` のストリームは `Finalize` で閉じられて読み戻せない (2026-12-10 実測)。名前の付いた一時ファイルに書く。
        let scratch = Scratch::new().map_err(|e| Error::new(E_FAIL, e.to_string()))?;
        let mut writer_attrs = None;
        let entire_video_fits = can_queue_video(size, plan.len(), audio.is_some());
        let video_bytes = size.0 * size.1 * 4;
        let video_queue = video_queue_limit(video_bytes)
            .or_else(|| trial_queue_limit(trial, pct, video_bytes))
            .filter(|_| !entire_video_fits && plan.len() >= 16 && !retry_default.get())
            .map(|limit| StreamQueue {
                limit,
                retry_default,
            });
        let bounded = video_queue.is_some();
        if entire_video_fits || bounded {
            // ファイル出力では書き手が入力を制限すると WriteSample が待つ。長い映像・音声はストリームごとに待つ。
            MFCreateAttributes(&mut writer_attrs, 1)?;
            writer_attrs
                .as_ref()
                .ok_or_else(|| Error::new(E_FAIL, "MFCreateAttributes"))?
                .SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        }
        let sink = MFCreateSinkWriterFromURL(
            &HSTRING::from(scratch.0.as_os_str()),
            None,
            writer_attrs.as_ref(),
        )?;
        let out = video_type(&MFVideoFormat_H264, size, fps)?;
        // 画質の指定 (下) が効くエンコーダでは目安。効かないときの値: 1 画素 1 フレームあたり 0.15 bit。
        let bitrate =
            (f64::from(size.0) * f64::from(size.1) * f64::from(fps) * BITS_PER_PIXEL) as u32;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate.max(500_000))?;
        let index = sink.AddStream(&out)?;
        let inp = video_type(&MFVideoFormat_RGB32, size, fps)?;
        inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, size.0 * 4)?;
        let mut enc = None;
        MFCreateAttributes(&mut enc, 2)?;
        let enc = enc.ok_or_else(|| Error::new(E_FAIL, "MFCreateAttributes"))?;
        enc.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, RATE_QUALITY)?;
        enc.SetUINT32(&CODECAPI_AVEncCommonQuality, quality)?;
        // 音声付きの長い HD 素材では RGB32 の割り当てと全面コピーが重い。
        // 端の複製が必要な寸法は従来の sample で処理する。
        let hd_pixels = u64::from(size.0) * u64::from(size.1);
        // 縮小を含む長い試し書きも、大きな RGB32 面をコマごとに確保しない。
        let trial_pool =
            trial && plan.len() >= 150 && (640 * 360..=1280 * 720).contains(&hd_pixels);
        let use_pool = trial_pool
            || audio.is_some()
                && plan.len() >= 150
                && inner == size
                && (1280 * 720..=1920 * 1080).contains(&hd_pixels);
        let pool = if use_pool {
            video_sample_pool(&inp).ok()
        } else {
            None
        };
        // ごく短い動画の全体ではワーカーの起動・終了が支配的。ワーカー数がヘッダー長に
        // 影響するため、同じ設定の試し書きと保存には同じ上限を使う。
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        // fps 比を求める短い窓も、全体のエンコーダーと CPU を奪い合わないようにする。
        let short = opts.range == (0..store.len()) && plan.len() <= 32;
        let workers = if (short || (trial && plan.len() <= 13)) && hd_pixels <= 1280 * 720 {
            (cpus > 4).then_some(4)
        } else if pool.is_some() && !trial {
            Some(cpus.min(8) as u32)
        } else if trial && !(trial_pool && pct == 100) && cpus > 10 {
            Some(10)
        } else {
            None
        };
        if let Some(n) = workers {
            enc.SetUINT32(&CODECAPI_AVEncNumWorkerThreads, n)?;
        }
        if let Err(err) = sink.SetInputMediaType(index, &inp, &enc) {
            if workers.is_none() {
                return Err(err);
            }
            enc.DeleteItem(&CODECAPI_AVEncNumWorkerThreads)?;
            sink.SetInputMediaType(index, &inp, &enc)?;
        }
        let mut aout = match audio {
            Some((audio, cut, volume)) => {
                let a = sink.AddStream(&audio_type(true)?)?;
                sink.SetInputMediaType(a, &audio_type(false)?, None)?;
                Some(AudioOut {
                    audio,
                    cut,
                    volume,
                    index: a,
                    done: 0,
                    pcm: Vec::new(),
                    queue: bounded.then_some(StreamQueue {
                        limit: AUDIO_QUEUE_BYTES,
                        retry_default,
                    }),
                })
            }
            None => None,
        };
        sink.BeginWriting()?;

        // 書く前のサンプルと、その始まりの時刻 (ns)。次の違う画が来たら長さを決めて書く。
        let mut pending: Option<(IMFSample, u128)> = None;
        let mut at = 0u128;
        // 間引いた計画は 1/30 と 2/30 秒のサンプルが混ざる。エンコーダは `MF_MT_FRAME_RATE` の刻みで
        // フレームを出すので、刻みをまたぐサンプルを 2 枠に出し、次のサンプルを飛ばしていた (t261214-e16f)。
        // 間引くときは、サンプルを名目の fps の刻みにそろえる。枠は計画のバケツと同じく切り捨てで決め、
        // ns の丸めの誤差に 1 ms の余裕を持たせる。前のサンプルの枠と重ねない。
        let grid = opts.decimate_fps.is_some().then_some(u128::from(fps));
        let mut slot_end = 0u128;
        let mut put = |s: &IMFSample, from: u128, to: u128| -> Result<()> {
            let (t0, t1) = match grid {
                Some(f) => {
                    let slot = |ns: u128| (ns + 1_000_000) * f / 1_000_000_000;
                    let a = slot(from).max(slot_end);
                    let b = slot(to).max(a + 1);
                    slot_end = b;
                    let hns = |k: u128| (k * 10_000_000 / f) as i64;
                    (hns(a), hns(b))
                }
                None => ((from / HNS) as i64, (to / HNS) as i64),
            };
            s.SetSampleTime(t0)?;
            s.SetSampleDuration((t1 - t0).max(1))?;
            if let Some(queue) = &video_queue {
                queue.wait(&sink, index, video_bytes)?;
            }
            sink.WriteSample(index, s)?;
            if let Some(a) = aout.as_mut() {
                a.write_until(&sink, to)?;
            }
            Ok(())
        };
        // 同じ画をまとめる必要がない全面差分だけなら、各サンプルの終了時刻は既に決まっている。
        // 実測した720p・1080p等倍に限定。部分差分・注釈・縮小は通常の合成器を通す。
        if let Some(pool) = pool.as_ref().filter(|_| {
            matches!(size, (1280, 720) | (1920, 1080))
                && pct == 100
                && opts.annots.is_empty()
                && plan.iter().all(|&(idx, _)| store.stores_full_frame(idx))
        }) {
            let mut raw = Vec::new();
            let mut fallback = Vec::new();
            progress(0, plan.len())?;
            for (k, &(idx, duration)) in plan.iter().enumerate() {
                // 入力面の返却待ちと、圧縮データの読み出しを重ねる。
                let frame = store.read_full_frame(idx, &mut raw);
                let next = if fallback.is_empty() {
                    full_sample(pool, &frame, size).ok()
                } else {
                    None
                };
                let next = match next {
                    Some(next) => next,
                    None => {
                        // 連続した上向きの面を取得できない実装では、以降は通常の転送へ戻す。
                        fallback.resize(video_bytes as usize, 0);
                        frame.restore(&mut fallback);
                        pooled_sample(pool, &fallback)
                            .or_else(|_| sample(&fallback, inner, size))?
                    }
                };
                put(&next, at, at + duration)?;
                at += duration;
                progress(k + 1, plan.len())?;
            }
        } else {
            render_frames(
                store,
                &plan,
                &opts.annots,
                pct,
                &mut |k, n, f| -> Result<()> {
                    if k == 0 {
                        progress(0, n)?;
                    }
                    if let Some(px) = f.pixels {
                        if let Some((s, from)) = pending.take() {
                            put(&s, from, at)?;
                        }
                        let next = match pool.as_ref().and_then(|p| {
                            if inner == size {
                                pooled_sample(p, px).ok()
                            } else {
                                padded_sample(p, px, inner, size).ok()
                            }
                        }) {
                            Some(sample) => sample,
                            None => sample(px, inner, size)?,
                        };
                        pending = Some((next, at));
                    }
                    at += f.dur_ns;
                    progress(k + 1, n)?;
                    Ok(())
                },
            )?;
            let (s, from) = pending.ok_or_else(|| Error::new(E_FAIL, "mp4: no frames"))?;
            put(&s, from, at)?;
        }
        sink.Finalize()?;
        drop(sink);
        let len = std::fs::metadata(&scratch.0)?.len();
        Ok(CompletedMp4 { scratch, len })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::AnnotSeg;
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    thread_local! {
        pub(super) static STARTS: Cell<usize> = const { Cell::new(0) };
        pub(super) static ENCODES: std::cell::RefCell<Vec<Trial>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// フレーム `i` は灰色 (i × 40) の `w`×`h`。間隔 100 ms、止めたのは最後の 100 ms 後。
    #[test]
    fn streaming_queue_leaves_room_for_encoder_lookahead_within_budget() {
        assert_eq!(video_queue_limit(320 * 180 * 4), Some(8 * 1024 * 1024));
        assert_eq!(video_queue_limit(640 * 360 * 4), Some(32 * 640 * 360 * 4));
        assert_eq!(video_queue_limit(1024 * 1024), Some(32 * 1024 * 1024));
        assert_eq!(video_queue_limit(1024 * 1024 + 4), None);
        assert_eq!(video_queue_limit(1920 * 1080 * 4), None);
    }

    #[test]
    fn pooled_rgb32_keeps_scanline_order_and_visible_bytes() {
        let _com = ComApartment::try_init();
        let _mf = Mf::start().unwrap();
        let size = (66, 38);
        let input = video_type(&MFVideoFormat_RGB32, size, 25).unwrap();
        unsafe { input.SetUINT32(&MF_MT_DEFAULT_STRIDE, size.0 * 4) }.unwrap();
        let pool = video_sample_pool(&input).unwrap();
        let pixels: Vec<_> = (0..size.0 * size.1)
            .flat_map(|i| [i as u8, (i / size.0) as u8, (i % size.0) as u8, 255])
            .collect();
        let sample = pooled_sample(&pool, &pixels).unwrap();
        let mut actual = vec![0; pixels.len()];
        unsafe {
            let buffer = sample.GetBufferByIndex(0).unwrap();
            assert_eq!(buffer.GetCurrentLength().unwrap() as usize, pixels.len());
            buffer
                .cast::<IMF2DBuffer>()
                .unwrap()
                .ContiguousCopyTo(&mut actual)
                .unwrap();
        }
        assert_eq!(actual, pixels);
    }

    #[test]
    fn padded_pool_replicates_odd_edges_across_reuse() {
        let _com = ComApartment::try_init();
        let _mf = Mf::start().unwrap();
        let size = (66u32, 38u32);
        let input = video_type(&MFVideoFormat_RGB32, size, 25).unwrap();
        unsafe { input.SetUINT32(&MF_MT_DEFAULT_STRIDE, size.0 * 4) }.unwrap();
        let pool = video_sample_pool(&input).unwrap();
        for (w, h) in [(65u32, 38u32), (66, 37), (65, 37)] {
            let src: Vec<_> = (0..w * h)
                .flat_map(|i| [i as u8, (i / w) as u8, (i % w) as u8, 255])
                .collect();
            let sample = padded_sample(&pool, &src, (w, h), size).unwrap();
            let mut out = vec![0; (size.0 * size.1 * 4) as usize];
            unsafe {
                let buf = sample.GetBufferByIndex(0).unwrap();
                assert_eq!(buf.GetCurrentLength().unwrap() as usize, out.len());
                buf.cast::<IMF2DBuffer>()
                    .unwrap()
                    .ContiguousCopyTo(&mut out)
                    .unwrap();
            }
            for (i, pixel) in out.chunks_exact(4).enumerate() {
                let i = i as u32;
                let offset = (((i / size.0).min(h - 1) * w + (i % size.0).min(w - 1)) * 4) as usize;
                assert_eq!(pixel, &src[offset..offset + 4]);
            }
        }
    }

    #[test]
    fn scaled_trial_queue_respects_memory_budget() {
        let frame = (MP4_QUEUE_BYTES / 32) as u32;
        assert_eq!(trial_queue_limit(true, 90, frame), Some(frame * 32));
        assert_eq!(trial_queue_limit(true, 90, frame + 4), None);
        assert_eq!(trial_queue_limit(true, 90, u32::MAX), None);
        assert_eq!(trial_queue_limit(false, 90, frame), None);
        assert_eq!(trial_queue_limit(true, 100, frame), None);
    }

    #[test]
    fn writer_queue_is_limited_by_samples_and_padded_rgb32_bytes() {
        assert!(can_queue_video((320, 180), 301, false));
        assert!(!can_queue_video((320, 180), 2, false));
        assert!(!can_queue_video((320, 180), 301, true));
        assert!(can_queue_video((512, 512), 96, false));
        assert!(!can_queue_video((512, 512), 97, false));
        assert!(can_queue_video((34, 34), 1024, false));
        assert!(!can_queue_video((34, 34), 1025, false));
    }

    fn store(w: u32, h: u32, n: usize) -> FrameStore {
        let mut s = FrameStore::new(w, h, 30);
        for i in 0..n {
            let g = (i * 40).min(255) as u8;
            let px: Vec<u8> = (0..w * h).flat_map(|_| [g, g, g, 255]).collect();
            s.push(&px, Duration::from_millis(i as u64 * 100));
        }
        s.finish();
        s
    }

    fn opts(n: usize, scale_pct: u32) -> GifOptions {
        GifOptions {
            range: 0..n,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: Duration::from_millis(n as u64 * 100),
            scale_pct,
            annots: Vec::new(),
        }
    }

    #[test]
    fn samples_follow_recording_edits_and_annotations() {
        let cache = SampleCache::default();
        let s = Arc::new(store(48, 48, 6));
        let original = cache.samples(&s, &opts(6, 100));
        assert!(Arc::ptr_eq(&original, &cache.samples(&s, &opts(6, 100))));
        let other = Arc::new(store(48, 48, 6));
        assert!(!Arc::ptr_eq(
            &original,
            &cache.samples(&other, &opts(6, 100))
        ));
        let mut o = opts(6, 100);
        let mut current = cache.samples(&s, &o);
        let mut check = |o: &GifOptions| {
            let next = cache.samples(&s, o);
            assert!(!Arc::ptr_eq(&current, &next));
            current = next;
        };
        o.range.start = 1;
        check(&o);
        o.deleted.insert(2);
        check(&o);
        o.scale_pct = 75;
        check(&o);
        o.decimate_fps = Some(5);
        check(&o);
        o.end += Duration::from_millis(10);
        check(&o);
        o.annots.push(AnnotSeg {
            frames: 1..4,
            layer: Some(vec![0; 48 * 48 * 4]),
            mosaics: vec![],
        });
        check(&o);
        o.annots[0].layer.as_mut().unwrap()[0] = 255;
        check(&o);
        o.annots[0].mosaics.push(((1, 2, 10, 12), 4));
        check(&o);
        o.annots[0].frames.end = 5;
        check(&o);
        drop(s);
        assert!(
            cache
                .0
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .store
                .upgrade()
                .is_none()
        );
    }

    #[test]
    fn prediction_reuses_only_completed_trials_without_starting_mf_again() {
        let cache = SampleCache::default();
        let s = Arc::new(store(48, 48, 6));
        let predict = |q, audio, stop: &(dyn Fn() -> bool + Sync)| {
            predict_mp4(&s, &cache, opts(6, 100), q, Lock::None, None, audio, stop)
        };
        STARTS.set(0);
        ENCODES.take();
        assert!(predict(Quality::Balanced, false, &|| true).is_none());
        assert_eq!(STARTS.get(), 0);
        let p = predict(Quality::Balanced, false, &|| false).unwrap();
        assert_eq!((STARTS.get(), ENCODES.take().len()), (1, 1));
        let with_sound = predict(Quality::Balanced, true, &|| false).unwrap();
        assert!(with_sound.bytes > p.bytes);
        assert_eq!((STARTS.get(), ENCODES.take().len()), (1, 0));
        predict(Quality::High, false, &|| false).unwrap();
        assert_eq!((STARTS.get(), ENCODES.take().len()), (2, 1));
        let q = quality_value(Quality::Balanced);
        let (file, _) = encode_mp4_within(
            &s,
            &cache,
            opts(6, 100),
            None,
            Quality::Balanced,
            Lock::None,
            Some(1),
            &mut |_, _, _| {},
        )
        .unwrap();
        assert!(file.len > 0);
        assert_eq!(STARTS.get(), 3);
        let trials: Vec<_> = ENCODES.take().into_iter().filter(|t| t.2 == q).collect();
        assert_eq!(
            trials,
            [(0..6, None, q), (0..1, None, q), (0..6, Some(5), q)]
        );
    }

    #[test]
    fn size_trials_are_distinct_at_each_scale() {
        let samples = Samples::default();
        let mut o = opts(12, 100);
        samples.remember(&o, 70, 18_000);
        o.scale_pct = 50;
        samples.remember(&o, 70, 6_000);
        let s = store(48, 48, 12);
        let session = Session::default();
        let mut measure = mp4_sampler(&session, &s, &samples, None, &|| false);
        assert_eq!(measure(&o, 70), Some(6_000));
        o.scale_pct = 100;
        assert_eq!(measure(&o, 70), Some(18_000));
        assert!(session.mf.get().is_none());
    }

    #[test]
    fn cancelled_full_trial_is_not_cached() {
        let s = Arc::new(store(64, 48, 16));
        let cache = SampleCache::default();
        let run = |stop: &(dyn Fn() -> bool + Sync)| {
            predict_mp4(
                &s,
                &cache,
                opts(16, 100),
                Quality::Balanced,
                Lock::None,
                None,
                false,
                stop,
            )
        };
        let checks = AtomicU32::new(0);
        ENCODES.take();
        assert!(run(&|| { checks.fetch_add(1, Ordering::Relaxed) >= 7 }).is_none());
        assert_eq!(ENCODES.take().len(), 1);
        let p = run(&|| false).unwrap();
        assert_eq!(ENCODES.take().len(), 1);
        assert_eq!(run(&|| false), Some(p));
        assert!(ENCODES.take().is_empty());
    }

    #[test]
    fn prediction_and_export_choose_the_same_scaled_file() {
        let mut store = FrameStore::new(320, 180, 30);
        for i in 0..60u32 {
            let pixels: Vec<_> = (0..320 * 180)
                .flat_map(|k| {
                    let v = ((k % 320 + i * 5) ^ (k / 320)) as u8;
                    [v, v.wrapping_mul(3), v, 255]
                })
                .collect();
            store.push(&pixels, Duration::from_millis(i as u64 * 100));
        }
        store.finish();
        let s = Arc::new(store);
        let cache = SampleCache::default();
        let predict = |cap| {
            predict_mp4(
                &s,
                &cache,
                opts(60, 100),
                Quality::Balanced,
                Lock::Fps,
                cap,
                false,
                &|| false,
            )
            .unwrap()
        };
        let full = predict(None);
        let cap = Some(full.bytes as usize * 2 / 3);
        let p = predict(cap);
        assert!(p.reduced && p.scale_pct < 100);
        assert_eq!(p.fps, full.fps);
        assert_eq!(predict(None), full);
        assert_eq!(predict(cap), p);
        let (actual, over) = encode_mp4_within(
            &s,
            &cache,
            opts(60, 100),
            None,
            Quality::Balanced,
            Lock::Fps,
            cap,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!((p.bytes, p.over), (actual.len, over));
        assert_eq!(decode_file(&actual).1, mp4_size(&s, p.scale_pct, MAX_MB).1);
    }

    #[test]
    fn tight_cap_reuses_the_two_measured_scales_without_full_rate_trial() {
        let n = 30;
        let mut store = FrameStore::new(320, 180, 30);
        let pixels = [50, 40, 30, 255].repeat(320 * 180);
        for i in 0..n {
            store.push(&pixels, Duration::from_secs_f64(i as f64 / 30.0));
        }
        store.finish();
        let store = Arc::new(store);
        let cache = SampleCache::default();
        let mut o = opts(n, 100);
        o.end = Duration::from_secs(1);
        let samples = cache.samples(&store, &o);
        let cap = 20000;
        let q = quality_value(Quality::Balanced);
        o.decimate_fps = Some(15);
        samples.remember(&o, q, 30000);
        let pct = scale_for_budget(&store, 100, 30000.0, cap as f64 * TARGET).unwrap();
        o.scale_pct = pct;
        samples.remember(&o, q, 19500);
        o.decimate_fps = None;
        o.scale_pct = 100;
        ENCODES.take();
        let p = predict_mp4(
            &store,
            &cache,
            o,
            Quality::Balanced,
            Lock::None,
            Some(cap),
            false,
            &|| false,
        )
        .unwrap();
        assert_eq!(
            (p.fps, p.scale_pct, p.bytes, p.over),
            (15, pct, 19500, false)
        );
        assert!(ENCODES.take().is_empty());
        assert_eq!(samples.verified.lock().unwrap().unwrap().prediction, p);
    }

    #[test]
    fn verified_fit_requires_matching_export_options() {
        let fit = VerifiedFit {
            limit: 500_000,
            audio: true,
            prediction: Prediction {
                bytes: 480_000,
                fps: 15,
                scale_pct: 80,
                quality: 70,
                reduced: true,
                over: false,
                fit_secs: None,
            },
        };
        assert!(fit.matches(500_000, true, 70, Lock::None));
        assert!(!fit.matches(490_000, true, 70, Lock::None));
        assert!(!fit.matches(500_000, false, 70, Lock::None));
        assert!(!fit.matches(500_000, true, 65, Lock::None));
        assert!(!fit.matches(500_000, true, 70, Lock::Scale));
        assert!(!fit.matches(500_000, true, 70, Lock::Fps));
    }

    #[test]
    fn verified_fit_leaves_room_for_audio_and_rejects_undershoot() {
        assert!(near_target(960_000, 1_000_000, 288_000));
        assert!(!near_target(995_000, 1_000_000, 288_000));
        assert!(!near_target(900_000, 1_000_000, 288_000));
        assert!(near_target(100_000, 100_000, 0));
        assert!(!near_target(100_001, 100_000, 0));
        assert!(!near_target(0, 0, 0));
    }

    #[test]
    fn extra_windows_only_for_uneven_motion() {
        assert!(!needs_more_windows(24, 0.0, 0.0));
        assert!(!needs_more_windows(24, 1200.0, 8100.0));
        assert!(needs_more_windows(24, 99.0, 7142.0));
        assert!(!needs_more_windows(12, 0.0, 7142.0));
    }

    #[test]
    fn long_prediction_reuses_all_five_windows() {
        let n = 1920;
        let mut store = FrameStore::new(64, 48, 30);
        for i in 0..n {
            let px = [i as u8, 17, 48, 255].repeat(64 * 48);
            store.push(&px, Duration::from_secs_f64(i as f64 / 30.0));
        }
        store.finish();
        let store = Arc::new(store);
        let cache = SampleCache::default();
        let predict = || {
            let mut o = opts(n, 100);
            o.end = Duration::from_secs(64);
            o.decimate_fps = Some(15);
            predict_mp4(
                &store,
                &cache,
                o,
                Quality::Balanced,
                Lock::None,
                None,
                false,
                &|| false,
            )
            .unwrap()
        };
        ENCODES.take();
        let p = predict();
        ENCODES.take();
        let guard = cache.0.lock().unwrap();
        let slots = guard.as_ref().unwrap().samples.sizes.lock().unwrap();
        assert_eq!(
            slots
                .keys()
                .filter(|((range, _, _), _)| range.len() > 1)
                .count(),
            LONG_WINDOWS
        );
        drop(slots);
        drop(guard);
        assert_eq!(predict(), p);
        assert!(ENCODES.take().is_empty());
    }

    #[test]
    fn short_silent_export_uses_first_pass_as_the_whole_window() {
        let s = Arc::new(store(48, 48, 6));
        let cache = SampleCache::default();
        STARTS.set(0);
        ENCODES.take();
        let (_, over) = encode_mp4_within(
            &s,
            &cache,
            opts(6, 100),
            None,
            Quality::Balanced,
            Lock::None,
            Some(1),
            &mut |_, _, _| {},
        )
        .unwrap();
        assert!(over);
        assert_eq!(STARTS.get(), 1);
        let trials: Vec<_> = ENCODES.take().into_iter().filter(|t| t.2 == 70).collect();
        assert_eq!(
            trials,
            [(0..6, None, 70), (0..1, None, 70), (0..6, Some(5), 70)]
        );
    }

    /// 書いた mp4 を `video::decode` で読み直す (fps 30、寸法の上限なし)。
    fn decode_file(mp4: &CompletedMp4) -> (crate::record::Recorded, (u32, u32), Duration) {
        let path = mp4.path();
        let _com = ComApartment::try_init();
        let _mf = Mf::start().unwrap();
        let len = crate::video::duration(path).unwrap();
        let o = crate::video::decode(
            path,
            Duration::ZERO,
            Duration::from_secs(60),
            (100_000, 100_000),
            30,
            (8, 8),
            0,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap()
        .unwrap();
        (o.rec, o.size, len)
    }

    /// 往復: 寸法 (奇数は偶数へ、倍率は `scaled_size` の偶数)・長さ・フレームの並び (灰色が増える) が書いた値と合う。
    /// 削除したフレームの時間は詰める (5 枚 500 ms から 1 枚消すと 400 ms)。
    #[test]
    fn round_trip_size_duration_and_frames() {
        // (幅, 高さ, 倍率, 期待する寸法)
        for (w, h, pct, want) in [
            (64, 48, 100, (64, 48)),
            (63, 47, 100, (64, 48)),
            (128, 96, 50, (64, 48)),
            (130, 98, 50, (66, 50)),
            (129, 97, 50, (66, 50)),
        ] {
            let s = store(w, h, 5);
            let mut o = opts(5, pct);
            o.deleted.insert(2);
            let mut calls = Vec::new();
            let mp4 = encode_mp4(&s, &o, None, &mut |d, n| calls.push((d, n))).unwrap();
            assert_eq!(calls.first(), Some(&(0, 4)));
            assert_eq!(calls.last(), Some(&(4, 4)));
            let (rec, size, len) = decode_file(&mp4);
            assert_eq!(size, want, "{w}x{h} {pct}%");
            assert!(
                len.abs_diff(Duration::from_millis(400)) <= Duration::from_millis(100),
                "{w}x{h} {pct}%: {len:?}"
            );
            // 30 fps で読むと 1 枚 100 ms のフレームが 1 枚ずつ出る。灰色の順 0, 40, 120, 160 (80 は削除)。
            let greys: Vec<u8> = (0..rec.store.len())
                .map(|i| rec.store.frame(i).bgra[0])
                .collect();
            assert_eq!(greys.len(), 4, "{w}x{h} {pct}%: {greys:?}");
            for (g, want) in greys.iter().zip([0u8, 40, 120, 160]) {
                assert!(g.abs_diff(want) <= 6, "{w}x{h} {pct}%: {greys:?}");
            }
            assert_eq!(rec.ts[1], Duration::from_millis(100));
            assert_eq!(rec.ts[2], Duration::from_millis(200));
        }
    }

    #[test]
    fn trimmed_deleted_and_decimated_plan_drives_samples_and_progress() {
        let s = store(64, 48, 10);
        let mut o = opts(10, 100);
        o.range = 1..9;
        o.deleted.extend([3, 6]);
        o.decimate_fps = Some(5);
        let mut calls = Vec::new();
        let mp4 = encode_mp4(&s, &o, None, &mut |d, n| calls.push((d, n))).unwrap();
        assert_eq!(calls, [(0, 3), (1, 3), (2, 3), (3, 3)]);
        let (rec, _, len) = decode_file(&mp4);
        assert_eq!(len, Duration::from_millis(600));
        assert_eq!(rec.ts, [0, 200, 400].map(Duration::from_millis));
        for (i, want) in [40, 160, 255].into_iter().enumerate() {
            assert!(rec.store.frame(i).bgra[0].abs_diff(want) <= 6);
        }
    }

    /// 同じ画のフレームはまとめて 1 サンプルにするが、長さは変えない (最後のサンプルの長さが止めた時刻まで届く)。
    /// 読み戻すと、エンコーダは `MF_MT_FRAME_RATE` の刻みでフレームを出す (2026-12-10 実測) ので、枚数は数えない。
    #[test]
    fn repeated_frames_keep_duration() {
        let (w, h) = (48, 48);
        let mut s = FrameStore::new(w, h, 30);
        let px = vec![200u8; (w * h * 4) as usize];
        s.push(&px, Duration::ZERO);
        for i in 1..10 {
            s.push_repeat(Duration::from_millis(i * 100));
        }
        s.finish();
        let mp4 = encode_mp4(&s, &opts(10, 100), None, &mut |_, _| {}).unwrap();
        let (rec, _, len) = decode_file(&mp4);
        assert!(
            len.abs_diff(Duration::from_secs(1)) <= Duration::from_millis(100),
            "{len:?}"
        );
        for i in 0..rec.store.len() {
            assert!(rec.store.frame(i).bgra[0].abs_diff(200) <= 6, "frame {i}");
        }
    }

    /// 注釈は表示の区間のフレームにだけ写る (モザイクの無い、白の層で確かめる)。
    #[test]
    fn annots_follow_their_frames() {
        let (w, h) = (48, 48);
        let s = store(w, h, 4);
        let mut o = opts(4, 100);
        o.annots = vec![AnnotSeg {
            frames: 1..3,
            layer: Some(vec![255u8; (w * h * 4) as usize]),
            mosaics: Vec::new(),
        }];
        let mp4 = encode_mp4(&s, &o, None, &mut |_, _| {}).unwrap();
        let (rec, _, _) = decode_file(&mp4);
        let greys: Vec<u8> = (0..rec.store.len())
            .map(|i| rec.store.frame(i).bgra[0])
            .collect();
        assert_eq!(greys.len(), 4, "{greys:?}");
        for (g, want) in greys.iter().zip([0u8, 255, 255, 120]) {
            assert!(g.abs_diff(want) <= 6, "{greys:?}");
        }
    }

    /// 画質の指定が効いている: 画質 10 と 90 で大きさが違う (同じ入力)。
    /// 細かい模様の画面で測る (一様な灰色はどちらでも小さい)。
    #[test]
    fn quality_setting_changes_size() {
        let (w, h) = (320, 240);
        let mut s = FrameStore::new(w, h, 30);
        for i in 0..10u32 {
            let px: Vec<u8> = (0..w * h)
                .flat_map(|p| {
                    let v = (p.wrapping_mul(2654435761).wrapping_add(i * 977) >> 24) as u8;
                    [v, v.wrapping_mul(3), v ^ 0x5a, 255]
                })
                .collect();
            s.push(&px, Duration::from_millis(u64::from(i) * 100));
        }
        s.finish();
        let s = Arc::new(s);
        let size = |q: u32| {
            encode_with(
                &Session::default(),
                &s,
                &opts(10, 100),
                None,
                q,
                MAX_MB,
                &mut |_, _| {},
            )
            .unwrap()
            .len
        };
        let (low, high) = (size(10), size(90));
        eprintln!("mp4 quality 10: {low} bytes, 90: {high} bytes");
        assert!(high > low * 2, "low {low}, high {high}");
        // 品質のプリセット (Q12): 高品質 85・バランス 70・サイズ重視 55 の画質で作り、この順に小さくなる。
        let preset = |q| {
            encode_mp4_within(
                &s,
                &SampleCache::default(),
                opts(10, 100),
                None,
                q,
                Lock::None,
                None,
                &mut |_, _, _| {},
            )
            .unwrap()
            .0
            .len
        };
        let got = [Quality::High, Quality::Balanced, Quality::Small].map(preset);
        assert_eq!(got, [size(85), size(70), size(55)]);
        assert!(got[0] > got[1] && got[1] > got[2], "{got:?}");
    }

    #[test]
    fn adjacent_qualities_keep_the_best_fit() {
        let fit = (69, 840_000);
        let target = 930_000.0;
        assert_eq!(interpolate_quality(fit, (70, 1_010_000), target), None);
        assert_eq!(interpolate_quality(fit, (69, 1_010_000), target), None);
        assert_eq!(interpolate_quality(fit, (68, 1_010_000), target), None);
        assert_eq!(interpolate_quality(fit, (71, 1_010_000), target), Some(70));
    }

    /// サイズ上限: 選んだ設定で上限を超える録画も、倍率 (10 fps の素材は fps の床 15 より低いので fps は下げない) と
    /// 画質を下げて上限に収める。エンコードは最大 4 回。上限 1 バイトは下げ切っても収まらず、倍率は床の 25 % で止まる。
    #[test]
    fn size_limit_fits_by_lowering_scale_and_quality() {
        let (w, h) = (640, 360);
        let mut s = FrameStore::new(w, h, 30);
        for i in 0..60u32 {
            let px: Vec<u8> = (0..w * h)
                .flat_map(|p| {
                    // XOR の模様を 1 フレームに 7 画素ずつ横へ流す (スクロールする画面に近い)。
                    let v = ((p % w + i * 7) ^ (p / w)) as u8;
                    [v, v.wrapping_mul(3), v ^ 0x5a, 255]
                })
                .collect();
            s.push(&px, Duration::from_millis(u64::from(i) * 100));
        }
        s.finish();
        let s = Arc::new(s);
        let within = |limit, passes: &mut u32| {
            encode_mp4_within(
                &s,
                &SampleCache::default(),
                opts(60, 100),
                None,
                Quality::Balanced,
                Lock::None,
                limit,
                &mut |p, _, _| *passes = (*passes).max(p),
            )
            .unwrap()
        };
        let (free, over) = within(None, &mut 0);
        assert!(!over);
        let limit = free.len as usize / 3;
        let mut passes = 0;
        let (fit, over) = within(Some(limit), &mut passes);
        eprintln!(
            "mp4 limit {limit}: {} -> {} bytes in {passes} passes",
            free.len, fit.len
        );
        assert!(!over && fit.len as usize <= limit, "{} bytes", fit.len);
        assert!(passes <= 4, "{passes} passes");
        // 上限 1 バイトは画質 0 でも収まらない: 超えたと返し、それでも結果は渡す。倍率は 25 % より下げない。
        let (tiny, over) = within(Some(1), &mut 0);
        assert!(over && tiny.len < free.len);
        assert_eq!(decode_file(&tiny).1, mp4_size(&s, 25, MAX_MB).1);
    }

    /// 予測 (`predict_mp4`) が実際の大きさの ±25 % に入る (選んだ設定のまま、`clip` の模様 3 本、品質 バランス)。
    #[test]
    fn mp4_prediction_lands_within_25_percent() {
        let mut worst = 0f64;
        for (name, frames) in crate::clip::tests::prediction_patterns() {
            let n = frames.len();
            let mut s = FrameStore::new(320, 240, 30);
            for (i, f) in frames.iter().enumerate() {
                s.push(f, Duration::from_secs_f64(i as f64 / 30.0));
            }
            s.finish();
            let o = || GifOptions {
                end: Duration::from_secs_f64(n as f64 / 30.0),
                ..opts(n, 100)
            };
            let s = Arc::new(s);
            let cache = SampleCache::default();
            let p = predict_mp4(
                &s,
                &cache,
                o(),
                Quality::Balanced,
                Lock::None,
                None,
                false,
                &|| false,
            )
            .unwrap();
            let (mp4, _) = encode_mp4_within(
                &s,
                &cache,
                o(),
                None,
                Quality::Balanced,
                Lock::None,
                None,
                &mut |_, _, _| {},
            )
            .unwrap();
            assert_eq!(p.bytes, mp4.len, "{name}");
            // 長い映像で通る 3 窓のモデルも同じ模様で検証する。
            let samples = Samples::default();
            let session = Session::default();
            let q = quality_value(Quality::Balanced);
            let mut encode = mp4_sampler(&session, &s, &samples, Some((None, q)), &|| false);
            let mut opts = o();
            let model = mp4_sizer(&s, &mut opts, q, &mut encode).unwrap();
            let sampled = model.estimate(model.fps0(), 100);
            let err = (sampled / mp4.len as f64 - 1.0) * 100.0;
            eprintln!(
                "mp4 prediction {name}: predicted {}, actual {}, error {err:+.1}%",
                sampled, mp4.len
            );
            worst = worst.max(err.abs());
        }
        assert!(worst <= 25.0, "worst {worst:.1}%");
    }

    /// 受けない寸法の録画も書き出せる:升の上限を超える録画は縦横比を保って縮み、34 に満たない辺は広がる。
    /// 対照: 上限と下限を外すとエンコーダが断る (`probe_encoder_sizes` の 4096 × 2306 と 32 × 32)。
    #[test]
    fn out_of_range_sizes_still_encode() {
        for (w, h, want) in [
            (4200, 2400, (4032, 2304)),
            (20, 9, (34, 34)),
            (40, 9, (40, 34)),
        ] {
            let s = store(w, h, 1);
            let mp4 = encode_mp4(&s, &opts(1, 100), None, &mut |_, _| {}).unwrap();
            let (_, size, _) = decode_file(&mp4);
            assert_eq!(size, want, "{w}x{h}");
        }
    }

    /// mp4 の音を PCM の左のチャンネルで読み直す。
    fn decode_audio(mp4: &CompletedMp4) -> Vec<i16> {
        let path = mp4.path();
        let _com = ComApartment::try_init();
        let _mf = Mf::start().unwrap();
        let first = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        let mut left = Vec::new();
        unsafe {
            let r = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None).unwrap();
            r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                .unwrap();
            r.SetStreamSelection(first, true).unwrap();
            r.SetCurrentMediaType(first, None, &audio_type(false).unwrap())
                .unwrap();
            loop {
                let (mut flags, mut sample) = (0u32, None);
                r.ReadSample(first, 0, None, Some(&mut flags), None, Some(&mut sample))
                    .unwrap();
                if let Some(s) = sample {
                    let b = s.ConvertToContiguousBuffer().unwrap();
                    let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
                    b.Lock(&mut p, None, Some(&mut len)).unwrap();
                    let pcm = std::slice::from_raw_parts(p as *const i16, len as usize / 2);
                    left.extend(pcm.iter().step_by(2));
                    b.Unlock().unwrap();
                }
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    break;
                }
            }
        }
        left
    }

    /// 音は映像の 0 をトリムの始めの録画の時刻に合わせ、映像と同じ長さだけ載る。
    /// 録画の音: 0〜0.5 s は無音、0.5〜1.2 s は 1 kHz の矩形波。トリムの始めを 0.2 s にして 1 s の映像を書くと、
    /// mp4 の音は 1 s で、0.3 s から鳴る。対照: 音を渡さない mp4 には音のストリームが無い (読むと Err)。
    #[test]
    fn audio_follows_the_trim_start() {
        use crate::audio::{Audio, RATE, Raw, Seg, frame_at};
        let spool = crate::spool::Spool::new();
        let n = frame_at(Duration::from_millis(1200)) as u64;
        let tone_at = frame_at(Duration::from_millis(500)) as u64;
        let pcm: Vec<u8> = (0..n)
            .flat_map(|i| {
                let v: i16 = if i < tone_at {
                    0
                } else if (i / 24) % 2 == 0 {
                    8000
                } else {
                    -8000
                };
                [v.to_le_bytes(), v.to_le_bytes()].concat()
            })
            .collect();
        let off = spool.append(&[pcm]);
        let segs = vec![Seg {
            at: Duration::ZERO,
            off,
            frames: n,
        }];
        let audio = Audio::new(Raw { spool, segs }, &[], 10);
        let s = store(48, 48, 10);
        let cut = Cut::new(&[(Duration::from_millis(200), Duration::from_millis(1200))]);
        let mp4 = encode_mp4(
            &s,
            &opts(10, 100),
            Some((&audio, &cut, 100)),
            &mut |_, _| {},
        )
        .unwrap();
        let left = decode_audio(&mp4);
        let ms = |i: usize| i as f64 * 1000.0 / f64::from(RATE);
        eprintln!(
            "mp4 audio: {} frames ({:.1} ms)",
            left.len(),
            ms(left.len())
        );
        assert!((ms(left.len()) - 1000.0).abs() <= 50.0, "{}", left.len());
        let onset = left.iter().position(|v| v.abs() > 2000).unwrap();
        eprintln!("mp4 audio: onset {:.1} ms", ms(onset));
        assert!(
            (ms(onset) - 300.0).abs() <= 30.0,
            "onset {:.1} ms",
            ms(onset)
        );
        let loud = left[frame_at(Duration::from_millis(400)) as usize..]
            [..frame_at(Duration::from_millis(500)) as usize]
            .iter()
            .filter(|v| v.abs() > 2000)
            .count();
        assert!(loud > 10_000, "{loud}");
        // 対照: 音なし。
        let silent = encode_mp4(&s, &opts(10, 100), None, &mut |_, _| {}).unwrap();
        let r = std::panic::catch_unwind(|| decode_audio(&silent));
        assert!(r.is_err(), "音を渡さない mp4 に音のストリームがある");
    }

    /// 削除したフレームの時間の音は載らず、後ろの音は詰めた映像の時刻に来る。
    /// 録画の音: 0.3〜0.6 s と 0.7〜0.8 s に 1 kHz の矩形波 (ほかは無音)。フレームは 100 ms ごとに 10 枚。
    /// フレーム 3〜5 (0.3〜0.6 s) を削除すると、mp4 の音は 0.7 s で、0.4 s (0.7 s を 0.3 s 詰めた所) から 0.1 s だけ鳴る。
    /// 対照: 削除しなければ 0.3 s から鳴る。
    #[test]
    fn deleted_frames_cut_the_audio() {
        use crate::audio::{Audio, RATE, Raw, Seg, frame_at, kept_spans};
        let spool = crate::spool::Spool::new();
        let f = |ms: u64| frame_at(Duration::from_millis(ms)) as u64;
        let pcm: Vec<u8> = (0..f(1000))
            .flat_map(|i| {
                let on = (f(300)..f(600)).contains(&i) || (f(700)..f(800)).contains(&i);
                let v: i16 = if !on {
                    0
                } else if (i / 24) % 2 == 0 {
                    8000
                } else {
                    -8000
                };
                [v.to_le_bytes(), v.to_le_bytes()].concat()
            })
            .collect();
        let off = spool.append(&[pcm]);
        let segs = vec![Seg {
            at: Duration::ZERO,
            off,
            frames: f(1000),
        }];
        let audio = Audio::new(Raw { spool, segs }, &[], 10);
        let s = store(48, 48, 10);
        let ts: Vec<Duration> = (0..10).map(|i| Duration::from_millis(i * 100)).collect();
        let ms = |i: usize| i as f64 * 1000.0 / f64::from(RATE);
        // 鳴っている区間 (ms): 振幅 2000 を超えるサンプルの最初と最後。
        let loud = |left: &[i16]| {
            let on: Vec<usize> = (0..left.len()).filter(|&i| left[i].abs() > 2000).collect();
            (ms(on[0]), ms(*on.last().unwrap()), on.len())
        };
        let mut o = opts(10, 100);
        let cut = Cut::new(&kept_spans(&ts, o.range.clone(), o.end, &o.deleted));
        let whole =
            decode_audio(&encode_mp4(&s, &o, Some((&audio, &cut, 100)), &mut |_, _| {}).unwrap());
        let (a, _, _) = loud(&whole);
        eprintln!("mp4 cut control: onset {a:.1} ms");
        assert!((a - 300.0).abs() <= 30.0, "対照の音の始め {a:.1} ms");
        o.deleted.extend(3..=5);
        let cut = Cut::new(&kept_spans(&ts, o.range.clone(), o.end, &o.deleted));
        let left =
            decode_audio(&encode_mp4(&s, &o, Some((&audio, &cut, 100)), &mut |_, _| {}).unwrap());
        let (a, b, n) = loud(&left);
        eprintln!(
            "mp4 cut: {:.1} ms long, loud {a:.1}–{b:.1} ms ({n} samples)",
            ms(left.len())
        );
        assert!(
            (ms(left.len()) - 700.0).abs() <= 50.0,
            "長さ {:.1} ms",
            ms(left.len())
        );
        assert!((a - 400.0).abs() <= 30.0, "後ろの音の始め {a:.1} ms");
        assert!((b - 500.0).abs() <= 30.0, "後ろの音の終わり {b:.1} ms");
        // 鳴るのは 0.1 s ぶん (0.3〜0.6 s の 0.3 s は載らない)。
        assert!(n < f(150) as usize, "{n}");
    }

    /// 間引いた書き出しで、計画に残したフレームが 1 枚ずつ順に出力に出る (t261214-e16f)。名目の fps の刻みと
    /// サンプルの時刻がずれると、エンコーダは 2/30 秒のサンプルを 2 枠に出し、次のフレームを飛ばしていた。
    /// 枚数でなく画の内容で確かめる (`decode_file` は名目の刻みでフレームを出す)。フレームの番号は左右の
    /// 半分の灰色 (40 刻み) に焼く。灰色 1 つでは刻みが細かく、エンコーダの誤差 (±5) で隣と取り違える。
    #[test]
    fn decimated_frames_are_not_dropped() {
        let (w, h, n) = (48u32, 48u32, 30usize);
        let mut s = FrameStore::new(w, h, 30);
        for i in 0..n {
            let (l, r) = ((i % 6 * 40) as u8, (i / 6 * 40) as u8);
            let px: Vec<u8> = (0..w * h)
                .flat_map(|p| {
                    let g = if p % w < w / 2 { l } else { r };
                    [g, g, g, 255]
                })
                .collect();
            s.push(&px, Duration::from_nanos(i as u64 * 1_000_000_000 / 30));
        }
        s.finish();
        let index = |bgra: &[u8]| {
            let at = |x: u32| f32::from(bgra[((h / 2 * w + x) * 4) as usize]) / 40.0;
            at(w / 4).round() as usize + 6 * at(w * 3 / 4).round() as usize
        };
        for fps in [25, 20] {
            let o = GifOptions {
                decimate_fps: Some(fps),
                end: Duration::from_secs(1),
                ..opts(n, 100)
            };
            let kept: Vec<usize> = plan_frames(&s, &o).iter().map(|f| f.0).collect();
            let mp4 = encode_mp4(&s, &o, None, &mut |_, _| {}).unwrap();
            let (rec, _, _) = decode_file(&mp4);
            let got: Vec<usize> = (0..rec.store.len())
                .map(|i| index(&rec.store.frame(i).bgra))
                .collect();
            assert_eq!(got, kept, "{fps} fps");
        }
    }
}
