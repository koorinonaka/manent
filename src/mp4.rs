//! 動画ピンの mp4 の書き出し。Media Foundation の Sink Writer で H.264 にし、完成した一時ファイルを渡す。
//! トリム・削除の計画を GIF と共有。合成が不要な全面差分は RGB32 の入力面に直接展開する。

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{Error, HSTRING, Interface, Result};

use crate::audio::{Audio, Cut};
use crate::clip::{FrameStore, GifOptions, plan_frames, render_frames, store_scaled_size};
use crate::mf::Mf;

/// Windows の H.264 エンコーダ (MFT) が受ける寸法: 16 × 16 の升の数が 36864 (4096 × 2304、レベル 5.2 の上限) まで、
/// 各辺は 34 以上 (32 は通らない)。2026-12-10 にこの機械で `probe_encoder_sizes` で測った (KNOWLEDGE「mp4 の書き出し」)。
const MAX_MB: u32 = 36_864;
const MIN_SIDE: u32 = 34;
/// 一定の画質 (`CODECAPI_AVEncCommonQuality`、0〜100)。根拠は d06c の Context「ビットレート」。
const QUALITY: u32 = 70;
/// `eAVEncCommonRateControlMode_Quality`。
const RATE_QUALITY: u32 = 3;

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

/// `(w, h)` の BGRA を `(ew, eh)` (偶数) の RGB32 のサンプルに写す。足りない列と行は最後の列・行を複製する。
fn sample(px: &[u8], (w, h): (u32, u32), (ew, eh): (u32, u32)) -> Result<IMFSample> {
    let (w, h, ew, eh) = (w as usize, h as usize, ew as usize, eh as usize);
    let bytes = (ew * eh * 4) as u32;
    unsafe {
        let buf = MFCreateMemoryBuffer(bytes)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        let out = std::slice::from_raw_parts_mut(p, bytes as usize);
        for (y, row) in out.chunks_exact_mut(ew * 4).enumerate() {
            let src = &px[y.min(h - 1) * w * 4..][..w * 4];
            row[..w * 4].copy_from_slice(src);
            for x in w..ew {
                row.copy_within((w - 1) * 4..w * 4, x * 4);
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
pub fn encode_mp4(
    store: &FrameStore,
    opts: &GifOptions,
    audio: Option<AudioSrc>,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<CompletedMp4> {
    encode_with(store, opts, audio, QUALITY, MAX_MB, progress)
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
    store: &FrameStore,
    opts: &GifOptions,
    audio: Option<AudioSrc>,
    quality: u32,
    max_mb: u32,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<CompletedMp4> {
    let retry_default = Cell::new(false);
    let mut reported = None;
    let mut report_once = |done, total| {
        if reported.is_none_or(|last| done > last) {
            reported = Some(done);
            progress(done, total);
        }
    };
    let first = encode_attempt(
        store,
        opts,
        audio,
        quality,
        max_mb,
        &retry_default,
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
            &mut report_once,
        );
    }
    first
}

fn encode_attempt(
    store: &FrameStore,
    opts: &GifOptions,
    audio: Option<AudioSrc>,
    quality: u32,
    max_mb: u32,
    retry_default: &Cell<bool>,
    progress: &mut dyn FnMut(usize, usize),
) -> Result<CompletedMp4> {
    crate::insight_scope!("mp4_encode");
    let _com = ComApartment::try_init();
    let _mf = Mf::start()?;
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
        let bitrate = (f64::from(size.0) * f64::from(size.1) * f64::from(fps) * 0.15) as u32;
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
        let use_pool = audio.is_some()
            && plan.len() >= 150
            && inner == size
            && (1280 * 720..=1920 * 1080).contains(&hd_pixels);
        let pool = if use_pool {
            video_sample_pool(&inp).ok()
        } else {
            None
        };
        if pool.is_some() {
            // 並列処理中にエンコーダーが保持するフレーム数を抑える。
            let workers = std::thread::available_parallelism().map_or(8, |n| n.get().min(8)) as u32;
            enc.SetUINT32(&CODECAPI_AVEncNumWorkerThreads, workers)?;
        }
        if let Err(err) = sink.SetInputMediaType(index, &inp, &enc) {
            if pool.is_none() {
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
        let mut put = |s: &IMFSample, from: u128, to: u128| -> Result<()> {
            let (t0, t1) = ((from / HNS) as i64, (to / HNS) as i64);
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
            progress(0, plan.len());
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
                progress(k + 1, plan.len());
            }
        } else {
            render_frames(
                store,
                &plan,
                &opts.annots,
                pct,
                &mut |k, n, f| -> Result<()> {
                    if k == 0 {
                        progress(0, n);
                    }
                    if let Some(px) = f.pixels {
                        if let Some((s, from)) = pending.take() {
                            put(&s, from, at)?;
                        }
                        let next = match pool.as_ref().and_then(|p| pooled_sample(p, px).ok()) {
                            Some(sample) => sample,
                            None => sample(px, inner, size)?,
                        };
                        pending = Some((next, at));
                    }
                    at += f.dur_ns;
                    progress(k + 1, n);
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
        let size = |q: u32| {
            encode_with(&s, &opts(10, 100), None, q, MAX_MB, &mut |_, _| {})
                .unwrap()
                .len
        };
        let (low, high) = (size(10), size(90));
        eprintln!("mp4 quality 10: {low} bytes, 90: {high} bytes");
        assert!(high > low * 2, "low {low}, high {high}");
    }

    /// 受けない寸法の録画も書き出せる: 升の上限を超える録画は縦横比を保って縮み、34 に満たない辺は広がる。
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
}
