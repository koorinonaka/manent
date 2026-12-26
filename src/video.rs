//! 動画ファイル (mp4/mov/webm/mkv/avi) を Media Foundation で読み、動画ピンに渡せる `Recorded` にする。
//! 音声のストリームがあれば 48 kHz・16 bit・ステレオの PCM (`crate::audio` の形) で読み、録画と同じ音付きの `Recorded` にする。
//! 呼ぶスレッドは COM (MTA) を初期化しておく (`decode` / `duration` は MF の起動と終了を自分で行う)。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Variant::VT_I8;
use windows::core::{Error, GUID, HSTRING, Result};

use crate::audio::{self, Audio, Raw};
use crate::clip::FrameStore;
use crate::mf::Mf;
use crate::record::{Recorded, thumbnail};
use crate::spool::{Spool, Thumbs};

/// 動画として開く拡張子 (小文字)。中身ではなく拡張子で決める。
pub const EXTENSIONS: [&str; 5] = ["mp4", "mov", "webm", "mkv", "avi"];

pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const AUDIO: u32 = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
const SOURCE: u32 = MF_SOURCE_READER_MEDIASOURCE.0 as u32;
/// MF の時刻の単位 (100 ns) の 1 秒。
const HNS: f64 = 10_000_000.0;
/// プレビューと取り込みで、丸めでわずかにずれた開始フレームを同じように拾う。
const START_TOLERANCE: f64 = 1e-4;

fn fail(e: impl std::fmt::Display) -> Error {
    Error::new(E_FAIL, e.to_string())
}

fn reader(path: &Path) -> Result<IMFSourceReader> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.ok_or_else(|| fail("MFCreateAttributes"))?;
        // YUV → RGB32 の変換と縮小を Source Reader に任せる。
        attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attrs)
    }
}

fn duration_of(r: &IMFSourceReader) -> Result<Duration> {
    let v = unsafe { r.GetPresentationAttribute(SOURCE, &MF_PD_DURATION)? };
    let hns = unsafe { v.Anonymous.Anonymous.Anonymous.uhVal };
    Ok(Duration::from_nanos(hns.saturating_mul(100)))
}

/// 動画の長さ。
pub fn duration(path: &Path) -> Result<Duration> {
    let _mf = Mf::start()?;
    duration_of(&reader(path)?)
}

fn size_of(t: &IMFMediaType) -> Result<(u32, u32)> {
    let v = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE)? };
    Ok(((v >> 32) as u32, v as u32))
}

/// `w`×`h` を `max` に収める大きさ (拡大はしない)。縦横は偶数に丸める (最小 2)。
fn fit((w, h): (u32, u32), (mw, mh): (u32, u32)) -> (u32, u32) {
    let k = (mw as f64 / w as f64).min(mh as f64 / h as f64).min(1.0);
    let even = |v: u32, max: u32| {
        ((f64::from(v) * k / 2.0).round() as u32)
            .max(1)
            .min(max / 2)
            * 2
    };
    if k >= 1.0 {
        (w, h)
    } else {
        (even(w, mw), even(h, mh))
    }
}

/// 縦横比を保って `max` にちょうど収める大きさ (拡大もする)。縦横は偶数に丸める (最小 2)。
fn fit_up((w, h): (u32, u32), (mw, mh): (u32, u32)) -> (u32, u32) {
    let k = (mw as f64 / w as f64).min(mh as f64 / h as f64);
    let even = |v: u32| (((f64::from(v) * k / 2.0).floor() as u32) * 2).max(2);
    (even(w), even(h))
}

/// 映像だけを RGB32 で読む Source Reader。大きさは回転を戻した向きの元の大きさを `size` で決める。
/// 戻り値は (reader, 動画の長さ, 出るフレームの大きさ)。
fn open(
    path: &Path,
    size: impl Fn((u32, u32)) -> (u32, u32),
) -> Result<(IMFSourceReader, Duration, (u32, u32))> {
    let r = reader(path)?;
    let total = duration_of(&r)?;
    unsafe {
        r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        r.SetStreamSelection(VIDEO, true)?;
    }
    let native = unsafe { r.GetNativeMediaType(VIDEO, 0)? };
    // 縦に撮ったスマホの動画は `MF_MT_VIDEO_ROTATION` (90/270) を持つ。Source Reader は回して出すが、
    // 出力の大きさは頼んだまま (横長に頼むと左右に黒い帯)。縦横を入れ替えて頼む (2026-11-18 実測)。
    let (nw, nh) = size_of(&native)?;
    let rotation = unsafe { native.GetUINT32(&MF_MT_VIDEO_ROTATION) }.unwrap_or(0);
    let upright = if rotation % 180 == 90 {
        (nh, nw)
    } else {
        (nw, nh)
    };
    let (w, h) = size(upright);
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))?;
        r.SetCurrentMediaType(VIDEO, None, &t)?;
        // 色変換・縮小のための MFT で、動画のサンプル時刻まで変換されないようにする。
        let ex: IMFSourceReaderEx = windows::core::Interface::cast(&r)?;
        for i in 0.. {
            let mut category = GUID::zeroed();
            let mut transform = None;
            if ex
                .GetTransformForStream(VIDEO, i, Some(&mut category), &mut transform)
                .is_err()
            {
                break;
            }
            if category == MFT_CATEGORY_VIDEO_PROCESSOR {
                if let Some(transform) = transform {
                    transform
                        .GetAttributes()?
                        .SetUINT32(&MF_XVP_DISABLE_FRC, 1)?;
                }
                break;
            }
        }
    }
    let wh = size_of(&unsafe { r.GetCurrentMediaType(VIDEO)? })?;
    Ok((r, total, wh))
}

/// `start` の前のキーフレームへシークする (0 なら何もしない)。
fn seek(r: &IMFSourceReader, start: Duration) -> Result<()> {
    if start > Duration::ZERO {
        let mut pos = PROPVARIANT::default();
        unsafe {
            (*pos.Anonymous.Anonymous).vt = VT_I8;
            (*pos.Anonymous.Anonymous).Anonymous.hVal = (start.as_nanos() / 100) as i64;
            r.SetCurrentPosition(&GUID::zeroed(), &pos)?;
        }
    }
    Ok(())
}

/// 次のサンプル。終わりなら `None`、サンプルの無い知らせ (ギャップなど) は `Some(None)`。
fn next_sample(r: &IMFSourceReader) -> Result<Option<Option<(f64, IMFSample)>>> {
    let (mut flags, mut t, mut sample) = (0u32, 0i64, None);
    unsafe {
        r.ReadSample(
            VIDEO,
            0,
            None,
            Some(&mut flags),
            Some(&mut t),
            Some(&mut sample),
        )?
    };
    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
        return Ok(None);
    }
    Ok(Some(sample.map(|s| (t as f64 / HNS, s))))
}

/// 時刻 `at` に映っているフレーム 1 枚 (プレビュー)。縦横比を保って `max` にちょうど収める (拡大もする)。
/// 戻り値は (幅, 高さ, BGRA)。要求が失効したらサンプル境界で中断する。
pub type PreviewFrame = (u32, u32, Vec<u8>);

pub fn frame_at_until(
    path: &Path,
    at: Duration,
    max: (u32, u32),
    cancelled: impl Fn() -> bool,
) -> Result<Option<PreviewFrame>> {
    if cancelled() {
        return Ok(None);
    }
    let _mf = Mf::start()?;
    let (r, _, (w, h)) = open(path, |wh| fit_up(wh, max))?;
    if cancelled() {
        return Ok(None);
    }
    seek(&r, at)?;
    let mut selected = None;
    // `at` 以前の最後のフレーム。`at` より後しか無ければ最初の 1 枚。
    loop {
        if cancelled() {
            return Ok(None);
        }
        let Some(next) = next_sample(&r)? else { break };
        if cancelled() {
            return Ok(None);
        }
        let Some((t, sample)) = next else { continue };
        if selected.is_some() && t > at.as_secs_f64() + START_TOLERANCE {
            break;
        }
        selected = Some(sample);
    }
    if cancelled() {
        return Ok(None);
    }
    let sample = selected.ok_or_else(|| fail("動画のフレームが無い"))?;
    let mut bgra = vec![0u8; w as usize * h as usize * 4];
    copy_frame(&sample, w, h, &mut bgra, None)?;
    Ok((!cancelled()).then_some((w, h, bgra)))
}

#[cfg(test)]
pub fn frame_at(path: &Path, at: Duration, max: (u32, u32)) -> Result<PreviewFrame> {
    frame_at_until(path, at, max, || false).map(Option::unwrap)
}

/// `decode` の結果。
pub struct Opened {
    pub rec: Recorded,
    /// フレームの大きさ (物理 px)。
    pub size: (u32, u32),
    /// 音声のストリームがあるのに読めなかった (無音で開く)。
    pub audio_lost: bool,
    /// 一時ファイルの置き場の空きが `min_free` を切ったので、区間の途中で読むのを止めた。
    pub disk_low: bool,
}

/// 区間 `[start, start+len)` を、`max` (物理 px) に収まる大きさ、`fps` 以下で `Recorded` にする。
/// 一時ファイルの置き場の空きが `min_free` を切ったら、そこまでのフレームと音で返す (録画と同じ。必ず 1 コマは残る)。
/// `ts` は区間の開始からの時刻 (先頭は 0)。`stop` が立てば `Ok(None)`。音は映像と並べて別のスレッドで読む。
/// `progress` は 0..=1 で、読んだサンプルごとに呼ぶ。シークは開始の前のキーフレームに着地するので、
/// 割合は最初に読んだサンプルの時刻から区間の終わりまでのうち読んだ時間 (開始の前を読み飛ばす間も進む)。
#[allow(clippy::too_many_arguments)]
pub fn decode(
    path: &Path,
    start: Duration,
    len: Duration,
    max: (u32, u32),
    fps: u32,
    thumb_size: (u32, u32),
    min_free: u64,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f32),
) -> Result<Option<Opened>> {
    // 映像が空きで止まった時刻 (区間の開始から、ns)。音はそこで読むのを止める。
    let cut = AtomicU64::new(u64::MAX);
    std::thread::scope(|scope| {
        let sound = scope.spawn(|| {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            read_audio(path, start, len, &cut, stop)
        });
        let picture = decode_video(
            path, start, len, max, fps, thumb_size, min_free, &cut, stop, progress,
        );
        // 映像が失敗・中止なら、音を読み終えるのを待たない。
        if !matches!(picture, Ok(Some(_))) {
            stop.store(true, Ordering::Relaxed);
        }
        let sound = sound
            .join()
            .unwrap_or_else(|_| Err(fail("音のスレッドが落ちた")));
        let Some(mut o) = picture? else {
            return Ok(None);
        };
        o.audio_lost = match sound {
            Ok(Some(mut raw)) => {
                // 音が映像より先へ読んでいたら、映像の終わりで切る。
                clip(&mut raw.segs, o.rec.end);
                if !raw.segs.is_empty() {
                    o.rec.audio = Some(Arc::new(Audio::new(raw, &[], o.rec.ts.len())));
                }
                false
            }
            Ok(None) => false,
            Err(e) => {
                eprintln!("video: audio unreadable, opening silent: {e}");
                true
            }
        };
        Ok(Some(o))
    })
}

/// 塊を `end` (区間の開始から) までに切る。
fn clip(segs: &mut Vec<audio::Seg>, end: Duration) {
    let n = audio::frame_at(end).max(0) as u64;
    segs.retain_mut(|s| {
        let at = audio::frame_at(s.at).max(0) as u64;
        s.frames = s.frames.min(n.saturating_sub(at));
        s.frames > 0
    });
}

/// 区間の音を PCM で読む。音声のストリームが無い・区間に音が無い・中止なら `Ok(None)`、読めなければ `Err`。
/// 塊の時刻は区間の開始からで、区間の外は切る。`cut` (区間の開始から、ns) が立ったら、そこより後は読まない。
fn read_audio(
    path: &Path,
    start: Duration,
    len: Duration,
    cut: &AtomicU64,
    stop: &AtomicBool,
) -> Result<Option<Raw>> {
    let _mf = Mf::start()?;
    let r = reader(path)?;
    let total = duration_of(&r)?;
    unsafe {
        r.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
        if r.GetNativeMediaType(AUDIO, 0).is_err() {
            return Ok(None);
        }
        r.SetStreamSelection(AUDIO, true)?;
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio::RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, audio::CHANNELS)?;
        t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, audio::CHANNELS * 2)?;
        t.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            audio::RATE * audio::CHANNELS * 2,
        )?;
        // 44.1 kHz やモノラルの音は、Source Reader が 48 kHz・ステレオへ変換する (Windows 8 から)。
        r.SetCurrentMediaType(AUDIO, None, &t)?;
    }
    seek(&r, start)?;
    // 区間の始めと終わりのフレームの番号 (動画の時刻)。
    let (a, b) = (
        audio::frame_at(start),
        audio::frame_at((start + len).min(total)),
    );
    let spool = Spool::new();
    let mut segs: Vec<audio::Seg> = Vec::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let (mut flags, mut t, mut sample) = (0u32, 0i64, None);
        unsafe {
            r.ReadSample(
                AUDIO,
                0,
                None,
                Some(&mut flags),
                Some(&mut t),
                Some(&mut sample),
            )?
        };
        let f0 = audio::frame_at(Duration::from_nanos(t.max(0) as u64 * 100));
        if let Some(sample) = sample {
            let buf = unsafe { sample.ConvertToContiguousBuffer()? };
            let (mut p, mut n) = (std::ptr::null_mut(), 0u32);
            unsafe { buf.Lock(&mut p, None, Some(&mut n))? };
            let pcm = unsafe { std::slice::from_raw_parts(p, n as usize) };
            let (lo, hi) = (a.max(f0), b.min(f0 + (pcm.len() / 4) as i128));
            if lo < hi {
                let off = spool.append(&[&pcm[((lo - f0) * 4) as usize..((hi - f0) * 4) as usize]]);
                audio::join_segment(
                    &mut segs,
                    audio::Seg {
                        at: audio::frames_dur((lo - a) as u64),
                        off,
                        frames: (hi - lo) as u64,
                    },
                );
            }
            unsafe { buf.Unlock()? };
        }
        let b = b.min(a + audio::frame_at(Duration::from_nanos(cut.load(Ordering::Relaxed))));
        if f0 >= b || flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
    }
    Ok((!segs.is_empty()).then_some(Raw { spool, segs }))
}

/// `decode` の映像。
#[allow(clippy::too_many_arguments)]
fn decode_video(
    path: &Path,
    start: Duration,
    len: Duration,
    max: (u32, u32),
    fps: u32,
    thumb_size: (u32, u32),
    min_free: u64,
    cut: &AtomicU64,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f32),
) -> Result<Option<Opened>> {
    let _mf = Mf::start()?;
    let (r, total, (w, h)) = open(path, |wh| fit(wh, max))?;
    seek(&r, start)?;
    let end = (start + len).min(total);
    if stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if end <= start {
        return Err(fail("動画のフレームが無い"));
    }
    let (start_s, end_s) = (start.as_secs_f64(), end.as_secs_f64());
    let period = 1.0 / f64::from(fps.max(1));
    // 前に採ったフレームから `period` 進んだら採る。時刻の丸め (60 fps の 33.33 ms が 33.3333 ms に届かない)
    // で 1 枚飛ばさないよう、`period` の 1/4 だけ早く採る。
    let slack = period / 4.0;
    let mut next = start_s;
    let mut store = FrameStore::new(w, h, fps.max(1) as usize);
    let (mut ts, mut thumbs) = (Vec::new(), Thumbs::new(store.spool().clone(), thumb_size));
    let mut bgra = vec![0u8; w as usize * h as usize * 4];
    let mut append = |sample: &IMFSample, rel| -> Result<()> {
        if copy_frame(sample, w, h, &mut bgra, store.repeat_candidate())? {
            let thumb = thumbnail(&bgra, w, h, thumb_size);
            bgra = store.push_owned(std::mem::take(&mut bgra), rel);
            thumbs.push(&thumb);
        } else {
            store.push_repeat(rel);
            thumbs.push_repeat();
        }
        ts.push(rel);
        Ok(())
    };
    // 空き: 押し込んだ後に見るので、止めても必ず 1 コマは残る。読めなければ止めない (録画と同じ)。
    let low = || crate::spool::free_bytes().is_some_and(|f| f < min_free);
    let mut disk_low = false;
    let mut at_start = None;
    let mut started = false;
    // 最初に読んだサンプルの時刻 (進捗の起点)。
    let mut from = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let sample = match next_sample(&r)? {
            Some(Some((at, sample))) if at < end_s => {
                let from = *from.get_or_insert(at);
                progress(((at - from) / (end_s - from).max(1e-9)).clamp(0.0, 1.0) as f32);
                if !started && at <= start_s + START_TOLERANCE {
                    at_start = Some(sample);
                    continue;
                }
                Some((at, sample))
            }
            Some(None) => continue,
            _ => None,
        };
        // 開始時点に映っていた最後のサンプルを、次の切り替えや読み終わりまで保持する。
        if let Some(sample) = at_start.take() {
            append(&sample, Duration::ZERO)?;
            next += period;
            started = true;
            if low() {
                disk_low = true;
                break;
            }
        }
        let Some((at, sample)) = sample else { break };
        if at + slack < next {
            continue;
        }
        while next <= at + slack {
            next += period;
        }
        let rel = if started {
            Duration::from_secs_f64(at - start_s)
        } else {
            Duration::ZERO
        };
        append(&sample, rel)?;
        started = true;
        if low() {
            disk_low = true;
            break;
        }
    }
    if ts.is_empty() {
        return Err(fail("動画のフレームが無い"));
    }
    store.finish();
    progress(1.0);
    // 空きで止めたら、最後のコマを 1 刻みぶん出したところで終わる。
    let full = end.saturating_sub(start);
    let end = if disk_low {
        let last = *ts.last().expect("ts is not empty");
        (last + Duration::from_secs_f64(period)).min(full)
    } else {
        full
    };
    if disk_low {
        cut.store(end.as_nanos() as u64, Ordering::Relaxed);
    }
    let rec = Recorded {
        store,
        ts,
        end,
        thumbs,
        thumb_size,
        audio: None,
    };
    Ok(Some(Opened {
        rec,
        size: (w, h),
        audio_lost: false,
        disk_low,
    }))
}

/// RGB32 の X は不定。4 画素ずつ RGB だけを比較し、残りも同じ規則で扱う。
fn same_rgb_row(raw: &[u8], previous: &[u8]) -> bool {
    debug_assert_eq!(raw.len(), previous.len());
    let (raw, raw_tail) = raw.as_chunks::<16>();
    let (previous, previous_tail) = previous.as_chunks::<16>();
    const RGB: u128 = 0x00ff_ffff_00ff_ffff_00ff_ffff_00ff_ffff;
    raw.iter()
        .zip(previous)
        .all(|(a, b)| (u128::from_le_bytes(*a) ^ u128::from_le_bytes(*b)) & RGB == 0)
        && raw_tail
            .chunks_exact(4)
            .zip(previous_tail.chunks_exact(4))
            .all(|(a, b)| a[..3] == b[..3])
}

/// BGRX を上から下の不透明 BGRA に写す。前のコマと同じ絵なら out に触れず false を返す。
fn copy_frame(
    sample: &IMFSample,
    w: u32,
    h: u32,
    out: &mut [u8],
    previous: Option<&[u8]>,
) -> Result<bool> {
    let row = w as usize * 4;
    let first_changed;
    unsafe {
        let buf = sample.ConvertToContiguousBuffer()?;
        let (mut p, mut pitch) = (std::ptr::null_mut(), 0i32);
        let b2: Option<IMF2DBuffer> = windows::core::Interface::cast(&buf).ok();
        if let Some(b2) = &b2 {
            b2.Lock2D(&mut p, &mut pitch)?;
        } else {
            buf.Lock(&mut p, None, None)?;
            pitch = row as i32;
        }
        let source_row =
            |y: usize| std::slice::from_raw_parts(p.offset(y as isize * pitch as isize), row);
        first_changed = previous.map_or(0, |pixels| {
            pixels
                .chunks_exact(row)
                .enumerate()
                .take_while(|(y, old)| same_rgb_row(source_row(*y), old))
                .count()
        });
        if first_changed < h as usize {
            let prefix = first_changed * row;
            if let Some(previous) = previous {
                out[..prefix].copy_from_slice(&previous[..prefix]);
            }
            for y in first_changed..h as usize {
                let dst = &mut out[y * row..][..row];
                dst.copy_from_slice(source_row(y));
                for pixel in dst.chunks_exact_mut(4) {
                    pixel[3] = 255;
                }
            }
        }
        if let Some(b2) = &b2 {
            b2.Unlock2D()?;
        } else {
            buf.Unlock()?;
        }
    }
    Ok(first_changed < h as usize)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    #[test]
    fn rgb32_repeat_ignores_x_and_restores_the_prefix_into_a_spare_buffer() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let _mf = Mf::start().unwrap();
        let (w, h) = (7, 3);
        let previous: Vec<u8> = (0..w * h).flat_map(|i| [i as u8, 30, 50, 255]).collect();
        for change in [None, Some(7 * 4 + 1), Some(20 * 4 + 2)] {
            let mut raw = previous.clone();
            for (i, px) in raw.chunks_exact_mut(4).enumerate() {
                px[3] = i as u8;
            }
            if let Some(at) = change {
                raw[at] ^= 1;
            }
            let sample = unsafe {
                let buf = MFCreateMemoryBuffer(raw.len() as u32).unwrap();
                let mut dst = std::ptr::null_mut();
                buf.Lock(&mut dst, None, None).unwrap();
                std::ptr::copy_nonoverlapping(raw.as_ptr(), dst, raw.len());
                buf.Unlock().unwrap();
                buf.SetCurrentLength(raw.len() as u32).unwrap();
                let sample = MFCreateSample().unwrap();
                sample.AddBuffer(&buf).unwrap();
                sample
            };
            let mut spare = vec![91; raw.len()];
            assert_eq!(
                copy_frame(&sample, w, h, &mut spare, Some(&previous)).unwrap(),
                change.is_some()
            );
            if let Some(at) = change {
                let mut expected = previous.clone();
                expected[at] ^= 1;
                assert_eq!(spare, expected);
            } else {
                assert!(spare.iter().all(|&b| b == 91));
            }
        }
    }

    /// テスト用の mp4 を SinkWriter (H.264) で書く。フレーム `i` は灰色 `i` (R=G=B=i、255 で頭打ち)。
    /// `rotation` は `MF_MT_VIDEO_ROTATION` (度)。
    pub(crate) fn write_mp4(path: &Path, w: u32, h: u32, fps: u32, frames: u32, rotation: u32) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _mf = Mf::start().unwrap();
            let _ = std::fs::remove_file(path);
            let sink =
                MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, None).unwrap();
            let out = MFCreateMediaType().unwrap();
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).unwrap();
            out.SetUINT32(&MF_MT_AVG_BITRATE, 4_000_000).unwrap();
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .unwrap();
            out.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))
                .unwrap();
            out.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)
                .unwrap();
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)
                .unwrap();
            if rotation != 0 {
                out.SetUINT32(&MF_MT_VIDEO_ROTATION, rotation).unwrap();
            }
            let stream = sink.AddStream(&out).unwrap();
            let inp = MFCreateMediaType().unwrap();
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).unwrap();
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .unwrap();
            inp.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))
                .unwrap();
            inp.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)
                .unwrap();
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)
                .unwrap();
            inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, w * 4).unwrap();
            sink.SetInputMediaType(stream, &inp, None).unwrap();
            sink.BeginWriting().unwrap();
            let dur = 10_000_000 / i64::from(fps);
            let bytes = w * h * 4;
            for i in 0..frames {
                let buf = MFCreateMemoryBuffer(bytes).unwrap();
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None).unwrap();
                let v = i.min(255) as u8;
                let px = std::slice::from_raw_parts_mut(p, bytes as usize);
                for (j, c) in px.chunks_exact_mut(4).enumerate() {
                    // 上半分は灰色 i、下半分は黒 (向きを確かめる)。
                    let g = if (j as u32 / w) < h / 2 { v } else { 0 };
                    c.copy_from_slice(&[g, g, g, 255]);
                }
                buf.Unlock().unwrap();
                buf.SetCurrentLength(bytes).unwrap();
                let s = MFCreateSample().unwrap();
                s.AddBuffer(&buf).unwrap();
                s.SetSampleTime(i64::from(i) * dur).unwrap();
                s.SetSampleDuration(dur).unwrap();
                sink.WriteSample(stream, &s).unwrap();
            }
            sink.Finalize().unwrap();
        }
    }

    fn fixture(name: &str, w: u32, h: u32, rotation: u32) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("manent-video-{name}.mp4"));
        write_mp4(&path, w, h, 60, 180, rotation);
        path
    }

    fn run(
        path: &Path,
        start: f64,
        len: f64,
        max: (u32, u32),
        stop: bool,
    ) -> Option<(Recorded, (u32, u32))> {
        decode(
            path,
            Duration::from_secs_f64(start),
            Duration::from_secs_f64(len),
            max,
            30,
            (8, 8),
            0,
            &AtomicBool::new(stop),
            &mut |_| {},
        )
        .unwrap()
        .map(|o| (o.rec, o.size))
    }

    /// 60 fps・3 秒 (180 枚) を `record_fps` 30 で読むと、1 枚おきの 90 枚・約 33 ms 間隔になる。
    #[test]
    fn thins_to_record_fps() {
        let p = fixture("thin", 640, 360, 0);
        let (rec, size) = run(&p, 0.0, 10.0, (10_000, 10_000), false).unwrap();
        assert_eq!(size, (640, 360));
        assert!(rec.ts.len().abs_diff(90) <= 1, "{} frames", rec.ts.len());
        for d in rec.ts.windows(2).map(|w| w[1] - w[0]) {
            assert!((30..=37).contains(&d.as_millis()), "{d:?}");
        }
        assert_eq!(rec.ts[0], Duration::ZERO);
        assert_eq!(rec.thumbs.len(), rec.ts.len());
        // 差分の基準を次の読取先に回しても、各サムネイルは同じ時刻の映像に対応する。
        for i in [0, 1, 45, rec.ts.len() - 1] {
            let bgra = rec.store.frame(i).bgra;
            assert_eq!(
                rec.thumbs.get(i).unwrap(),
                thumbnail(&bgra, 640, 360, (8, 8))
            );
        }
        // 向き: 上半分が灰色、下半分が黒。
        let f = rec.store.frame(45).bgra;
        let at = |y: usize| f[(y * 640 + 320) * 4];
        assert!(
            at(10) > 30 && at(350) < 10,
            "top {} bottom {}",
            at(10),
            at(350)
        );
    }

    #[test]
    fn fit_respects_work_area_bounds() {
        let cases = [
            ((1920, 1080), (1365, 768), (1364, 768)),
            ((1080, 1920), (768, 1365), (768, 1364)),
            ((1920, 1080), (1280, 720), (1280, 720)),
            ((641, 361), (1365, 768), (641, 361)),
        ];
        for (original, max, expected) in cases {
            let size = fit(original, max);
            assert_eq!(size, expected, "{original:?} within {max:?}");
            assert!(
                size.0 <= max.0 && size.1 <= max.1,
                "{size:?} exceeds {max:?}"
            );
        }
    }

    /// 最大の大きさを渡すと、そこに収まる大きさで読む。
    #[test]
    fn scales_to_fit() {
        let p = fixture("scale", 640, 360, 0);
        let (rec, size) = run(&p, 0.0, 1.0, (320, 180), false).unwrap();
        assert_eq!(size, (320, 180));
        assert_eq!(rec.store.frame(0).bgra.len(), 320 * 180 * 4);
    }

    /// 区間の先頭は開始時点の映像になる (シークは前のキーフレームに着地する)。フレーム i は灰色 i。
    #[test]
    fn segment_starts_at_start() {
        let p = fixture("segment", 640, 360, 0);
        let (rec, _) = run(&p, 1.0, 1.0, (10_000, 10_000), false).unwrap();
        let g = rec.store.frame(0).bgra[(10 * 640 + 320) * 4];
        assert!(g.abs_diff(60) <= 4, "first frame gray {g}");
        assert!(rec.ts.len().abs_diff(30) <= 1, "{} frames", rec.ts.len());
        assert_eq!(rec.end, Duration::from_secs(1));
    }

    #[test]
    fn segment_keeps_frame_held_at_start() {
        let p = std::env::temp_dir().join("manent-video-held.mp4");
        // 64×64 H.264 VFR。サンプルは 0 秒 (灰色 40)、5 秒 (200)、6 秒 (境界の番兵)。
        std::fs::write(&p, include_bytes!("testdata/video-held-start.mp4")).unwrap();
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let cases = [
            (2, 1, &[0][..], &[40][..]),
            (2, 3, &[0][..], &[40][..]),
            (2, 4, &[0, 3][..], &[40, 200][..]),
            (5, 1, &[0][..], &[200][..]),
        ];
        for (start, len, times, grays) in cases {
            let (rec, _) = run(&p, start as f64, len as f64, (64, 64), false).unwrap();
            let expected_times: Vec<_> = times.iter().copied().map(Duration::from_secs).collect();
            assert_eq!(rec.ts, expected_times, "start {start}, len {len}");
            assert_eq!(rec.end, Duration::from_secs(len));
            let (_, _, preview) = frame_at(&p, Duration::from_secs(start), (64, 64)).unwrap();
            assert_eq!(rec.store.frame(0).bgra[0], preview[0]);
            for (i, &gray) in grays.iter().enumerate() {
                let actual = rec.store.frame(i).bgra[0];
                assert!(
                    actual.abs_diff(gray) <= 4,
                    "frame {i}: gray {actual}, expected {gray}"
                );
            }
        }
    }

    /// 区間の開始が 0 でないときも、進捗は読み飛ばす前置きの間から呼ばれ、単調に増えて 1 で終わる。
    /// 採るフレーム (30 fps に間引いた ts) より多く呼ばれる = 捨てたサンプルでも呼ぶ。
    /// 開始 1.5 秒はキーフレーム (1 秒ごと) の間なので、シークは 1.0 秒に着地して 0.5 秒を読み飛ばす。
    #[test]
    fn progress_moves_while_skipping() {
        let p = fixture("progress", 64, 64, 0);
        let mut seen = Vec::new();
        let rec = decode(
            &p,
            Duration::from_millis(1500),
            Duration::from_secs(1),
            (10_000, 10_000),
            30,
            (8, 8),
            0,
            &AtomicBool::new(false),
            &mut |v| seen.push(v),
        )
        .unwrap()
        .unwrap()
        .rec;
        assert!(
            seen.len() > rec.ts.len() + 1,
            "{} calls, {} frames",
            seen.len(),
            rec.ts.len()
        );
        assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
        assert!(seen.iter().all(|v| (0.0..=1.0).contains(v)), "{seen:?}");
        assert_eq!(seen.last(), Some(&1.0));
        // 最初に採ったフレームより前に呼ばれた分は、開始の前の前置き (0 から上がっていく)。
        assert!(seen[0] < 0.05 && seen[seen.len() / 2] > 0.2, "{seen:?}");
    }

    /// プレビューの 1 枚は、シークの着地 (キーフレーム 1.0 秒 = 灰色 60) ではなく `at` に映るフレーム
    /// (1.5 秒 = フレーム 90)。小さい動画も枠いっぱいに拡大する (640×360 → 480×270)。
    #[test]
    fn frame_at_shows_the_time() {
        let p = fixture("frame-at", 640, 360, 0);
        let (w, h, f) = frame_at(&p, Duration::from_millis(1500), (480, 270)).unwrap();
        assert_eq!((w, h), (480, 270));
        let g = f[(10 * 480 + 240) * 4];
        assert!(g.abs_diff(90) <= 4, "gray {g}");
        let (w, h, _) = frame_at(&p, Duration::ZERO, (960, 1000)).unwrap();
        assert_eq!((w, h), (960, 540));
        // 次の時刻が EOF でも、最後に採用したサンプルを復元できる。
        let (_, _, last) = frame_at(&p, Duration::from_millis(2999), (480, 270)).unwrap();
        let g = last[(10 * 480 + 240) * 4];
        assert!(g.abs_diff(179) <= 4, "last frame gray {g}");
    }

    #[test]
    fn frame_at_cancellation_and_error_are_distinct() {
        let missing = std::env::temp_dir().join("manent-no-preview.mp4");
        let at = Duration::from_millis(1500);
        let size = (480, 270);
        assert!(
            frame_at_until(&missing, at, size, || true)
                .unwrap()
                .is_none()
        );
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        assert!(frame_at_until(&missing, at, size, || false).is_err());

        let p = fixture("cancel-preview", 640, 360, 0);
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() == 4
        };
        assert!(frame_at_until(&p, at, size, cancelled).unwrap().is_none());
        assert_eq!(checks.get(), 4);
        assert!(frame_at_until(&p, at, size, || false).unwrap().is_some());
    }

    /// 中止のフラグが立っていれば何も返さない (立っていない場合は他のテストが Some を見る)。
    #[test]
    fn stop_returns_none() {
        let p = fixture("stop", 64, 64, 0);
        assert!(run(&p, 0.0, 1.0, (10_000, 10_000), true).is_none());
        assert!(run(&p, 0.0, 1.0, (10_000, 10_000), false).is_some());
    }

    /// 縦の動画 (回転 90) は縦長で出る。横長で頼むと左右に黒い帯が付く (2026-11-18 実測)。
    #[test]
    fn rotated_comes_out_upright() {
        let p = fixture("rotate", 640, 360, 90);
        let (rec, size) = run(&p, 0.0, 1.0, (10_000, 10_000), false).unwrap();
        assert_eq!(size, (360, 640));
        let f = rec.store.frame(rec.ts.len() - 1).bgra;
        let at = |x: usize| f[(320 * 360 + x) * 4];
        // 元の上半分 (灰色) が片側に、下半分 (黒) が反対側に来る。帯なら両端とも黒。
        assert!(
            at(2).max(at(357)) > 10 && at(2).min(at(357)) < 5,
            "{} {}",
            at(2),
            at(357)
        );
    }

    #[test]
    fn video_extensions() {
        assert!(is_video(Path::new(r"C:\a\b.MP4")));
        assert!(is_video(Path::new("x.webm")));
        assert!(!is_video(Path::new("x.gif")));
        assert!(!is_video(Path::new("mp4")));
    }
    /// 音付きの mp4 (`mp4::encode_mp4` が録画の音を AAC で書いたもの) を読むと、音付きの `Recorded` になる。
    /// 映像は 100 ms × 10 枚、音は 0.3 s まで無音で、そこから終わりまで 1 kHz の矩形波。
    /// 全体を読むと 0.3 s から鳴り、終わり (1.0 s) まで鳴る (音のフレーム数が映像の長さと合う)。
    /// 0.2 s から読むと 0.1 s から鳴る (区間の開始に合わせる)。対照: 音を書かない mp4 は音なしで、読めなかった扱いでもない。
    #[test]
    fn reads_audio_with_the_video() {
        use crate::audio::{Cut, RATE, Seg, frame_at};
        use crate::clip::GifOptions;
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let ms = |f: usize| f as f64 * 1000.0 / f64::from(RATE);
        let n = frame_at(Duration::from_millis(1000)) as u64;
        let on = frame_at(Duration::from_millis(300)) as u64;
        let pcm: Vec<u8> = (0..n)
            .flat_map(|i| {
                let v: i16 = if i < on {
                    0
                } else if (i / 24) % 2 == 0 {
                    8000
                } else {
                    -8000
                };
                [v.to_le_bytes(), v.to_le_bytes()].concat()
            })
            .collect();
        let spool = Spool::new();
        let off = spool.append(&[pcm]);
        let segs = vec![Seg {
            at: Duration::ZERO,
            off,
            frames: n,
        }];
        let audio = Audio::new(Raw { spool, segs }, &[], 10);
        let mut store = FrameStore::new(48, 48, 30);
        for i in 0..10u8 {
            store.push(
                &vec![i * 20; 48 * 48 * 4],
                Duration::from_millis(u64::from(i) * 100),
            );
        }
        store.finish();
        let opts = GifOptions {
            range: 0..10,
            deleted: Default::default(),
            decimate_fps: None,
            end: Duration::from_secs(1),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let cut = Cut::new(&[(Duration::ZERO, Duration::from_secs(1))]);
        let write = |with_audio: bool| {
            let a = with_audio.then_some((&audio, &cut, 100));
            crate::mp4::encode_mp4(&store, &opts, a, &mut |_, _| {}).unwrap()
        };
        let read = |path: &Path, start: u64, min_free: u64| {
            decode(
                path,
                Duration::from_millis(start),
                Duration::from_secs(10),
                (64, 64),
                30,
                (8, 8),
                min_free,
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap()
            .unwrap()
        };
        // 鳴っている所 (ms): 左のチャンネルで振幅 2000 を超える最初と最後。
        let loud = |rec: &Recorded| {
            let a = rec.audio.as_ref().expect("音が無い");
            assert_eq!(a.frames, rec.ts.len());
            let mut out = vec![0i16; frame_at(Duration::from_secs(2)) as usize * 2];
            a.read(0, &mut out);
            let on: Vec<usize> = (0..out.len() / 2)
                .filter(|&i| out[i * 2].abs() > 2000)
                .collect();
            (ms(on[0]), ms(*on.last().unwrap()))
        };
        let mp4 = write(true);
        let path = mp4.path();
        let o = read(path, 0, 0);
        let rec = o.rec;
        assert!(!o.audio_lost && !o.disk_low);
        let (a, b) = loud(&rec);
        eprintln!("video audio: whole {a:.1}–{b:.1} ms, end {:?}", rec.end);
        assert!((a - 300.0).abs() <= 30.0, "音の始め {a:.1} ms");
        assert!((b - 1000.0).abs() <= 30.0, "音の終わり {b:.1} ms");
        let rec = read(path, 200, 0).rec;
        let (a, b) = loud(&rec);
        eprintln!("video audio: from 0.2 s {a:.1}–{b:.1} ms");
        assert!((a - 100.0).abs() <= 30.0, "区間の音の始め {a:.1} ms");
        assert!((b - 800.0).abs() <= 30.0, "区間の音の終わり {b:.1} ms");
        // 空きが足りない (どの空きも `min_free` を下回る): 1 コマで止め、音は映像の終わり (1 刻み) で切る。
        let o = read(path, 300, u64::MAX);
        assert!(o.disk_low && !o.audio_lost);
        assert_eq!(o.rec.ts.len(), 1);
        assert_eq!(o.rec.end, Duration::from_secs_f64(1.0 / 30.0));
        let (a, b) = loud(&o.rec);
        eprintln!(
            "video audio: disk low {a:.1}–{b:.1} ms, end {:?}",
            o.rec.end
        );
        assert!(a <= 20.0, "空きで止めた音の始め {a:.1} ms");
        assert!(b <= 34.0, "空きで止めた音の終わり {b:.1} ms");
        // 対照: 音なし。
        let o = read(write(false).path(), 0, 0);
        assert!(o.rec.audio.is_none() && !o.audio_lost);
    }
}
