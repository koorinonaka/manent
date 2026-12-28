//! 録画のシステム音: WASAPI のプロセスのループバックで、このプロセスの木を除いた音を取り込み、一時ファイルに書く。
//! 取り込みは専用スレッド。PCM の塊には録画の開始からの壁時計 (QPC) の時刻を付ける。録画を止めた後に、
//! 一時停止を詰めた録画の時刻 (コマの `ts` と同じ時計) へ並べ直す (`Audio::new`)。形式は 48 kHz・16 bit・ステレオで固定
//! (プロセスのループバックは `GetMixFormat` を持たない。AAC のエンコーダもこの形式を受ける)。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, SetEvent, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Error, HRESULT, Interface, Ref, Result, implement};

use crate::spool::Spool;

/// 1 秒のフレーム数。
pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
/// 1 フレームのバイト数 (16 bit × 2)。
const FRAME: u64 = 4;
/// 届いた塊の時刻と、前の塊から続けた時刻の差がこの幅を超えたら、塊を分けて時刻を付け直す。
const REANCHOR: Duration = Duration::from_millis(30);

/// 時刻 `t` のフレームの番号 (切り捨て)。
pub fn frame_at(t: Duration) -> i128 {
    (t.as_nanos() * u128::from(RATE) / 1_000_000_000) as i128
}

/// `n` フレームの長さ。
pub(crate) fn frames_dur(n: u64) -> Duration {
    Duration::from_nanos((u128::from(n) * 1_000_000_000 / u128::from(RATE)) as u64)
}

/// 時刻 `t` 以後の最初のフレームまでの数 (切り上げ)。
fn frames_ceil(t: Duration) -> u64 {
    (t.as_nanos() * u128::from(RATE)).div_ceil(1_000_000_000) as u64
}

/// 続いた PCM の塊: 始まりの時刻、一時ファイルの位置 (バイト)、フレーム数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seg {
    pub at: Duration,
    pub off: u64,
    pub frames: u64,
}

pub(crate) enum Join {
    Separate,
    Joined(Duration),
    Reanchored,
}

/// ファイル位置が続く塊は、時刻のずれが許容範囲なら前の塊に続ける。
pub(crate) fn join_segment(segs: &mut Vec<Seg>, s: Seg) -> Join {
    if let Some(last) = segs.last_mut()
        && last.off + last.frames * FRAME == s.off
    {
        let drift = (last.at + frames_dur(last.frames)).abs_diff(s.at);
        if drift <= REANCHOR {
            last.frames += s.frames;
            return Join::Joined(drift);
        }
        segs.push(s);
        return Join::Reanchored;
    }
    segs.push(s);
    Join::Separate
}

/// 取り込んだままの音。`segs` の時刻は録画の開始からの壁時計。
pub struct Raw {
    pub spool: Arc<Spool>,
    pub segs: Vec<Seg>,
}

/// 動いている取り込み。`finish` で止めて、取り込んだ音を受け取る。
pub struct Capture {
    stop: Arc<AtomicBool>,
    worker: JoinHandle<Raw>,
    gate: Arc<Mutex<Gate>>,
}

/// 取り込みを始める。`started` は録画の時計の原点 (コマの時刻と同じ `Instant`)。
/// 取り込めない (装置が無い・断られた) ときはログに残し、その録画の音は無音になる。
/// 0 でないサンプルが 1 つも無ければ、`finish` の `segs` は空。
pub fn start(started: Instant, at: Duration, active: bool) -> Capture {
    let gate = Arc::new(Mutex::new(Gate::default()));
    gate.lock().unwrap().set(at, active);
    let packet_gate = gate.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let worker = std::thread::spawn(move || {
        let spool = Spool::new();
        let mut segs = Vec::new();
        let mut stats = Stats::default();
        if let Err(e) = run(started, &flag, &packet_gate, &spool, &mut segs, &mut stats) {
            // shortcut: 途中で装置が消えた・切り替わったら、その後は無音。続けて録るなら作り直しを足す。
            eprintln!("audio: capture failed, the rest is silent: {e}");
        }
        eprintln!(
            "audio: captured {:.2} s in {} segments, {} packets ({} silent), {} reanchored, max drift {:.1} ms",
            segs.iter().map(|s| s.frames).sum::<u64>() as f64 / f64::from(RATE),
            segs.len(),
            stats.packets,
            stats.silent,
            stats.reanchored,
            stats.max_drift.as_secs_f64() * 1000.0
        );
        // 何も鳴らなかった録画は音を持たない (音の無い録画と同じく、GIF の既定とループで開く)。
        if !stats.audible {
            segs.clear();
        }
        Raw { spool, segs }
    });
    Capture { stop, worker, gate }
}

#[derive(Default)]
struct Gate {
    edges: Vec<Duration>,
}
impl Gate {
    fn set(&mut self, at: Duration, active: bool) {
        if (self.edges.len() % 2 == 1) != active {
            self.edges.push(at);
        }
    }
    // QPC 時刻の塊が過去の切り替えをまたぐ場合もサンプル単位で分ける。
    fn ranges(&self, at: Duration, frames: u64, out: &mut Vec<(usize, u64, u64)>) {
        out.clear();
        let first = self.edges.partition_point(|edge| *edge <= at) / 2;
        for (span, pair) in self.edges.chunks(2).enumerate().skip(first) {
            let lo = frames_ceil(pair[0].saturating_sub(at));
            if lo >= frames {
                break;
            }
            let hi = pair.get(1).map_or(frames, |end| {
                frames.min(frames_ceil(end.saturating_sub(at)))
            });
            if lo < hi {
                out.push((span, lo, hi));
            }
        }
    }
}
impl Capture {
    pub fn set_active(&self, at: Duration, active: bool) {
        self.gate.lock().unwrap().set(at, active);
    }

    pub fn finish(self) -> Raw {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.join().unwrap_or_else(|_| {
            eprintln!("audio: capture thread panicked");
            Raw {
                spool: Spool::new(),
                segs: Vec::new(),
            }
        })
    }
}

#[derive(Default)]
struct Stats {
    packets: u64,
    silent: u64,
    reanchored: u64,
    /// 0 でないサンプルを 1 つでも取り込んだ。
    audible: bool,
    /// 続けた塊の時刻と、届いた時刻の差の最大 (`REANCHOR` 以下で続けた分)。音の時計と QPC のずれの目安。
    max_drift: Duration,
}

/// 届いた塊を `segs` に足す。前の塊から続けた時刻と `REANCHOR` 以内なら続ける (時刻は前の塊の続き)。
fn join(segs: &mut Vec<Seg>, s: Seg, discontinuity: bool, stats: &mut Stats) {
    if discontinuity {
        segs.push(s);
        return;
    }
    match join_segment(segs, s) {
        Join::Joined(drift) => stats.max_drift = stats.max_drift.max(drift),
        Join::Reanchored => stats.reanchored += 1,
        Join::Separate => {}
    }
}

/// QPC (100 ns) から録画の開始からの時刻へ。
struct Qpc {
    base: i128,
    wall: Duration,
}

impl Qpc {
    fn now(started: Instant) -> Self {
        let (mut c, mut f) = (0i64, 0i64);
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
            let _ = QueryPerformanceCounter(&mut c);
        }
        let wall = started.elapsed();
        Self {
            base: i128::from(c) * 10_000_000 / i128::from(f.max(1)),
            wall,
        }
    }

    fn wall(&self, qpc_100ns: u64) -> Duration {
        let ns = (i128::from(qpc_100ns) - self.base) * 100 + self.wall.as_nanos() as i128;
        Duration::from_nanos(ns.max(0) as u64)
    }
}

/// 除くプロセス: 自分。debug ビルドだけ `MANENT_AUDIO_EXCLUDE_PID` で替えられる (除外が効くことを実機で確かめる対照)。
fn exclude_pid() -> u32 {
    #[cfg(debug_assertions)]
    if let Some(pid) = std::env::var("MANENT_AUDIO_EXCLUDE_PID")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return pid;
    }
    unsafe { GetCurrentProcessId() }
}

fn run(
    started: Instant,
    stop: &AtomicBool,
    gate: &Mutex<Gate>,
    spool: &Spool,
    segs: &mut Vec<Seg>,
    stats: &mut Stats,
) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let pid = exclude_pid();
        let client = activate(pid)?;
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * FRAME as u32,
            nBlockAlign: FRAME as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            2_000_000,
            0,
            &fmt,
            None,
        )?;
        let event = CreateEventW(None, false, false, None)?;
        let r = (|| {
            client.SetEventHandle(event)?;
            let cap: IAudioCaptureClient = client.GetService()?;
            let clock = Qpc::now(started);
            client.Start()?;
            eprintln!(
                "audio: capture started at {:.3} s (process loopback, excluding pid {pid})",
                started.elapsed().as_secs_f64()
            );
            let mut zeros = Vec::new();
            let mut ranges = Vec::new();
            let mut last_span = None;
            while !stop.load(Ordering::Relaxed) {
                // 鳴っていない間は塊が届かないことがある。止めるのを見るため待ちに上限を付ける。
                let _ = WaitForSingleObject(event, 100);
                while cap.GetNextPacketSize()? > 0 {
                    let (mut data, mut n, mut flags, mut qpc) =
                        (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                    cap.GetBuffer(&mut data, &mut n, &mut flags, None, Some(&mut qpc))?;
                    let bytes = (u64::from(n) * FRAME) as usize;
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                    let at = if qpc != 0 {
                        clock.wall(qpc)
                    } else {
                        started.elapsed().saturating_sub(frames_dur(u64::from(n)))
                    };
                    stats.packets += 1;
                    stats.silent += u64::from(silent);
                    let disc = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
                    gate.lock().unwrap().ranges(at, n.into(), &mut ranges);
                    if !ranges.is_empty() {
                        let pcm = if silent {
                            zeros.resize(bytes, 0u8);
                            &zeros[..]
                        } else {
                            std::slice::from_raw_parts(data, bytes)
                        };
                        for &(span, lo, hi) in &ranges {
                            let chunk = &pcm[(lo * FRAME) as usize..(hi * FRAME) as usize];
                            stats.audible |= chunk.iter().any(|&b| b != 0);
                            let off = spool.append(&[chunk]);
                            join(
                                segs,
                                Seg {
                                    at: at + frames_dur(lo),
                                    off,
                                    frames: hi - lo,
                                },
                                disc || last_span != Some(span),
                                stats,
                            );
                            last_span = Some(span);
                        }
                    }
                    cap.ReleaseBuffer(n)?;
                }
            }
            let _ = client.Stop();
            Ok(())
        })();
        let _ = CloseHandle(event);
        r
    }
}

// `#[implement]` は IAgileObject も付ける (完了は MTA の別の糸から呼ばれる)。
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(HANDLE);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        unsafe { SetEvent(self.0) }
    }
}

/// プロセスのループバックの `IAudioClient` を作る (`pid` のプロセスの木を除く)。
unsafe fn activate(pid: u32) -> Result<IAudioClient> {
    unsafe {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // BLOB は手元の `params` を指すだけ。`PROPVARIANT` の Drop は PropVariantClear で BLOB を CoTaskMemFree するので、
        // 落とさない (落とすとスタックの番地を解いてヒープが壊れる。2026-12-11 の実機で 0xc0000374)。
        let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        (*pv.Anonymous.Anonymous).vt = VT_BLOB;
        (*pv.Anonymous.Anonymous).Anonymous.blob = BLOB {
            cbSize: size_of_val(&params) as u32,
            pBlobData: &params as *const _ as *mut u8,
        };
        let event = CreateEventW(None, false, false, None)?;
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(event).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv),
            &handler,
        )?;
        if WaitForSingleObject(event, 5000) != WAIT_OBJECT_0 {
            // shortcut: 待ちを切った後に完了が来るとハンドルを触るので、閉じずに残す (1 個)。
            return Err(Error::new(E_FAIL, "audio: activation timed out"));
        }
        let _ = CloseHandle(event);
        let mut hr = HRESULT(0);
        let mut unk = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        unk.ok_or_else(|| Error::new(E_FAIL, "audio: no interface"))?
            .cast()
    }
}

/// 壁時計の時刻 `t` を、一時停止 (`pauses`: 壁時計の始まりと長さ、時刻の順) を詰めた録画の時刻へ。
/// 止めていた間の時刻は、その一時停止の始まり (詰めた後の同じ点) へ寄せる。
pub fn to_rec(t: Duration, pauses: &[(Duration, Duration)]) -> Duration {
    let mut shift = Duration::ZERO;
    for &(at, len) in pauses {
        if t < at {
            break;
        }
        if t < at + len {
            return at - shift;
        }
        shift += len;
    }
    t - shift
}

/// 一時停止を詰めた後の開始サンプルと、スプールでの位置・長さ。
struct PcmSeg {
    start: i128,
    off: u64,
    frames: u64,
}

impl PcmSeg {
    fn end(&self) -> i128 {
        self.start + i128::from(self.frames)
    }
}

/// 録画の時刻へ並べた音。録画のピンが持ち、mp4 の書き出しが読む。
pub struct Audio {
    spool: Arc<Spool>,
    /// 重なるサンプルは後から届いた塊で上書きするので、元の順を保持する。
    segs: Vec<PcmSeg>,
    /// 開始・終了がどちらも非減少なら、要求の前に終わった塊を二分探索で飛ばせる。
    ordered: bool,
    /// 録画のフレームの数。フレームを貼り付けたピン (数が変わる) では音を載せない。
    pub frames: usize,
}

impl Audio {
    /// 取り込んだ音を録画の時刻へ並べる。`pauses` は一時停止 (壁時計の始まりと長さ)。止めていた間の音は捨てる。
    pub fn new(raw: Raw, pauses: &[(Duration, Duration)], frames: usize) -> Audio {
        let mut segs = Vec::new();
        for s in &raw.segs {
            let mut cur = *s;
            loop {
                let end = cur.at + frames_dur(cur.frames);
                let Some(&(a, l)) = pauses.iter().find(|&&(a, l)| a + l > cur.at && a < end) else {
                    segs.push(PcmSeg {
                        start: frame_at(to_rec(cur.at, pauses)),
                        frames: cur.frames,
                        off: cur.off,
                    });
                    break;
                };
                if a > cur.at {
                    let n = (frame_at(a - cur.at) as u64).min(cur.frames);
                    segs.push(PcmSeg {
                        start: frame_at(to_rec(cur.at, pauses)),
                        frames: n,
                        off: cur.off,
                    });
                }
                let skip = frames_ceil((a + l).saturating_sub(cur.at)).min(cur.frames);
                if skip >= cur.frames {
                    break;
                }
                cur = Seg {
                    at: cur.at + frames_dur(skip),
                    off: cur.off + skip * FRAME,
                    frames: cur.frames - skip,
                };
            }
        }
        let ordered = segs
            .windows(2)
            .all(|w| w[0].start <= w[1].start && w[0].end() <= w[1].end());
        Audio {
            spool: raw.spool,
            segs,
            ordered,
            frames,
        }
    }

    /// 録画の時刻のフレーム `from` から `out.len() / 2` フレーム (16 bit のステレオ)。音の無い所は 0。
    pub fn read(&self, from: i128, out: &mut [i16]) {
        out.fill(0);
        let n = (out.len() / CHANNELS as usize) as i128;
        let until = from.saturating_add(n);
        let mut bytes = Vec::new();
        let first = if self.ordered {
            self.segs.partition_point(|s| s.end() <= from)
        } else {
            0
        };
        for s in &self.segs[first..] {
            if self.ordered && s.start >= until {
                break;
            }
            let (a, b) = (from.max(s.start), until.min(s.end()));
            if a >= b {
                continue;
            }
            bytes.resize(((b - a) as u64 * FRAME) as usize, 0);
            self.spool
                .read(s.off + (a - s.start) as u64 * FRAME, &mut bytes);
            let dst = &mut out[((a - from) as usize * 2)..((b - from) as usize * 2)];
            for (d, c) in dst.iter_mut().zip(bytes.chunks_exact(2)) {
                *d = i16::from_le_bytes([c[0], c[1]]);
            }
        }
    }
}

/// トリム内の削除位置で録画を区切る。各連続区間の終わりは次のフレームの時刻 (最後だけ録画終了時刻)。
pub fn kept_spans(
    ts: &[Duration],
    range: std::ops::Range<usize>,
    end: Duration,
    deleted: &std::collections::BTreeSet<usize>,
) -> Vec<(Duration, Duration)> {
    let mut first = range.start;
    let stop = range.end.min(ts.len());
    let mut out: Vec<(Duration, Duration)> = Vec::new();
    if first >= stop {
        return out;
    }
    for boundary in deleted
        .range(first..stop)
        .copied()
        .chain(std::iter::once(stop))
    {
        if first < boundary {
            let start = ts[first];
            let until = ts.get(boundary).copied().unwrap_or(end);
            // 同じ時刻のフレームだけを削除した場合、音は連続する。
            match out.last_mut() {
                Some(last) if last.1 == start => last.1 = until,
                _ => out.push((start, until)),
            }
        }
        first = boundary + 1;
    }
    out
}

/// 区間の切れ目に掛けるフェードの長さ (フレーム、5 ms)。切れ目で波形が飛ぶとプツッと鳴るので、両側を短く絞る。
/// 5 ms はクリックが消え、隙間には聞こえない長さ。60 fps の 1 フレーム (16.7 ms) の区間でも両側の 10 ms が収まる。
const FADE: i128 = (RATE / 200) as i128;

/// 区間をつないだ音: 削除した時間を詰めた再生と書き出しの時間 (0 から) で、録画の音を読む。
pub struct Cut {
    spans: Vec<CutSpan>,
}

struct CutSpan {
    /// 元の PCM の開始位置。
    source: i128,
    /// 区間をつないだ PCM の累積終端。この直前の区間の end がこの区間の開始位置。
    end: u64,
}

impl Cut {
    pub fn new(spans: &[(Duration, Duration)]) -> Cut {
        let mut end = 0;
        let spans = spans
            .iter()
            .filter_map(|&(a, b)| {
                let (a, b) = (frame_at(a), frame_at(b));
                if a >= b {
                    return None;
                }
                end += (b - a) as u64;
                Some(CutSpan { source: a, end })
            })
            .collect();
        Cut { spans }
    }

    /// つないだ長さ (フレーム)。
    pub fn len(&self) -> u64 {
        self.spans.last().map_or(0, |span| span.end)
    }

    /// 録画の時刻 `t` の、つないだ時間の位置 (フレーム)。区間の外なら次の区間の始め (後ろに無ければ終わり)。
    pub fn pos_of(&self, t: Duration) -> u64 {
        let f = frame_at(t);
        let mut start = 0;
        for span in &self.spans {
            let offset = (f - span.source).max(0);
            if offset < i128::from(span.end - start) {
                return start + offset as u64;
            }
            start = span.end;
        }
        start
    }

    /// つないだ時間のフレーム `from` から `out.len() / 2` フレームを読む。終わりより後は 0。
    /// 区間の切れ目の両側は `FADE` で絞る (区間が短ければ半分まで)。
    pub fn read(&self, audio: &Audio, from: u64, out: &mut [i16]) {
        out.fill(0);
        let end = from
            .saturating_add((out.len() / CHANNELS as usize) as u64)
            .min(self.len());
        if from >= end {
            return;
        }
        let first = self.spans.partition_point(|span| span.end <= from);
        let mut start = self.spans[..first].last().map_or(0, |span| span.end);
        for (k, span) in self.spans.iter().enumerate().skip(first) {
            let (s0, s1) = (from.max(start), end.min(span.end));
            let dst = &mut out[((s0 - from) * 2) as usize..((s1 - from) * 2) as usize];
            audio.read(span.source + i128::from(s0 - start), dst);
            let len = i128::from(span.end - start);
            let fade = FADE.min(len / 2).max(1);
            for (j, fr) in dst.chunks_exact_mut(2).enumerate() {
                let i = i128::from(s0 - start) + j as i128;
                let mut g = 1.0f32;
                if k > 0 && i < fade {
                    g = g.min(i as f32 / fade as f32);
                }
                if k + 1 < self.spans.len() && len - 1 - i < fade {
                    g = g.min((len - 1 - i) as f32 / fade as f32);
                }
                if g < 1.0 {
                    for v in fr {
                        *v = (f32::from(*v) * g) as i16;
                    }
                }
            }
            if s1 == end {
                break;
            }
            start = span.end;
        }
    }
}

/// 音量 `pct` (0〜100 %) を当てる。耳の感じ方に寄せ、振幅は割合の 2 乗で絞る (50 % で 1/4)。
pub fn apply_volume(pcm: &mut [i16], pct: u32) {
    if pct >= 100 {
        return;
    }
    let g = (pct as f32 / 100.0).powi(2);
    for v in pcm {
        *v = (f32::from(*v) * g) as i16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// 音量: 100 % はそのまま、50 % は振幅 1/4、0 % は無音。
    #[test]
    fn volume_scales_by_square() {
        for (pct, want) in [(100, [8000, -8000]), (50, [2000, -2000]), (0, [0, 0])] {
            let mut pcm = [8000i16, -8000];
            apply_volume(&mut pcm, pct);
            assert_eq!(pcm, want, "{pct} %");
        }
    }

    /// 壁時計 `at` から `ms` の長さの塊。フレームの値は壁時計のフレームの番号 (左右とも、0 にならないよう +1)。
    fn raw(at: Duration, ms: u64) -> Raw {
        let spool = Spool::new();
        let f0 = frame_at(at);
        let n = frame_at(MS(ms));
        let pcm: Vec<u8> = (0..n)
            .flat_map(|i| {
                let v = ((f0 + i) % 30_000 + 1) as i16;
                [v.to_le_bytes(), v.to_le_bytes()].concat()
            })
            .collect();
        let off = spool.append(&[pcm]);
        Raw {
            spool,
            segs: vec![Seg {
                at,
                off,
                frames: n as u64,
            }],
        }
    }

    #[test]
    fn source_pcm_preserves_order_and_seek_boundaries() {
        let at = |i: u64| Duration::from_nanos((i * 1_000_000_000).div_ceil(u64::from(RATE)));
        for (chunks, ordered) in [
            (vec![(0, 5), (3, 8), (3, 8), (12, 15)], true),
            (vec![(0, 12), (3, 5), (8, 14)], false),
            (vec![(8, 12), (0, 6), (5, 10), (14, 14)], false),
            (vec![], true),
        ] {
            let spool = Spool::new();
            let mut segs = Vec::new();
            let mut expected = [[0i16; 2]; 16];
            for (i, &(start, end)) in chunks.iter().enumerate() {
                let mut bytes = Vec::new();
                for (j, pair) in expected[start..end].iter_mut().enumerate() {
                    let v = (i * 100 + start + j + 1) as i16;
                    *pair = [v, -v];
                    bytes.extend_from_slice(&v.to_le_bytes());
                    bytes.extend_from_slice(&(-v).to_le_bytes());
                }
                segs.push(Seg {
                    at: at(start as u64),
                    off: spool.append(&[bytes]),
                    frames: (end - start) as u64,
                });
            }
            let audio = Audio::new(Raw { spool, segs }, &[], 0);
            assert_eq!(audio.ordered, ordered);
            for from in -4i128..20 {
                for len in [0, 1, 2, 5, 17, 42] {
                    let mut out = vec![1; len];
                    audio.read(from, &mut out);
                    let mut want = vec![0; len];
                    for (j, pair) in want.chunks_exact_mut(2).enumerate() {
                        if let Some(v) = usize::try_from(from + j as i128)
                            .ok()
                            .and_then(|i| expected.get(i))
                        {
                            pair.copy_from_slice(v);
                        }
                    }
                    assert_eq!(out, want, "{chunks:?}, from={from}, len={len}");
                }
            }
        }
    }

    /// 一時停止を詰める。読む区間は録画の時刻 (コマの `ts` と同じ時計)。
    /// 壁時計 1.0〜2.0 s の音、一時停止 1.4 s から 0.2 s。録画の時刻 1.0 s から 0.9 s を読むと:
    /// 0〜0.4 s は壁時計 1.0〜1.4 s、0.4〜0.8 s は壁時計 1.6〜2.0 s (止めた間を飛ばす)、
    /// 0.8 s から後は音が無いので 0。
    #[test]
    fn inactive_intervals_are_excluded_before_spooling() {
        let ms = Duration::from_millis;
        let mut gate = Gate::default();
        for (t, active) in [
            (0, true),
            (2, false),
            (3, false),
            (4, false),
            (5, true),
            (7, false),
            (8, true),
        ] {
            gate.set(ms(t), active);
        }
        let mut ranges = Vec::new();
        gate.ranges(ms(1), 384, &mut ranges);
        assert_eq!(ranges, [(0, 0, 48), (1, 192, 288), (2, 336, 384)]);
        let pcm: Vec<_> = (0..384u32).flat_map(u32::to_le_bytes).collect();
        let spool = Spool::new();
        for &(_, lo, hi) in &ranges {
            spool.append(&[&pcm[(lo * FRAME) as usize..(hi * FRAME) as usize]]);
        }
        assert_eq!(spool.len(), 192 * FRAME);
        let mut sample = [0; 4];
        spool.read(48 * FRAME, &mut sample);
        assert_eq!(u32::from_le_bytes(sample), 192);
        gate.ranges(ms(3), 48, &mut ranges);
        assert!(ranges.is_empty());
    }

    #[test]
    fn pauses_are_closed() {
        let pauses = [(MS(1400), MS(200))];
        let a = Audio::new(raw(MS(1000), 1000), &pauses, 0);
        let f = |ms| frame_at(MS(ms)) as usize;
        let mut out = vec![0i16; f(900) * 2];
        a.read(frame_at(MS(1000)), &mut out);
        let left: Vec<i16> = out.iter().step_by(2).copied().collect();
        assert_eq!(left.len(), f(900));
        let wall = |ms: u64| (frame_at(MS(ms)) % 30_000 + 1) as i16;
        // 一時停止の前は壁時計のまま、後は止めた 0.2 s を飛ばした壁時計の音。
        assert_eq!(left[0], wall(1000));
        assert_eq!(left[f(400) - 1], wall(1400) - 1);
        assert_eq!(left[f(400)], wall(1600));
        assert_eq!(left[f(500) - 1], wall(1700) - 1);
        // 音の無い所は 0。ほかに 0 は無い。
        let zero: Vec<usize> = (0..left.len()).filter(|&i| left[i] == 0).collect();
        let want: Vec<usize> = (f(800)..f(900)).collect();
        assert_eq!(zero, want);
        assert_eq!(out[1], out[0], "右も同じ値");
    }

    /// 鳴らす区間: トリムの外と削除したフレームの時間を飛ばし、続くフレームはまとめる。
    /// 10 フレーム (100 ms 間隔、止めたのは 1000 ms)、トリム 1..=8。
    #[test]
    fn kept_spans_skip_deleted_and_trimmed_frames() {
        let ts: Vec<Duration> = (0..10).map(|i| MS(i * 100)).collect();
        let spans =
            |range, del: &[usize]| kept_spans(&ts, range, MS(1000), &del.iter().copied().collect());
        // 削除なし: トリムの 1 区間。
        assert_eq!(spans(1..9, &[]), vec![(MS(100), MS(900))]);
        // トリムの先頭 (1)・続く 2 枚 (3, 4)・末尾 (8) を削除。トリムの外の削除 (0) は関係ない。
        assert_eq!(
            spans(1..9, &[0, 1, 3, 4, 8]),
            vec![(MS(200), MS(300)), (MS(500), MS(800))]
        );
        // 最後のフレームは止めた時刻まで。
        assert_eq!(
            spans(7..10, &[8]),
            vec![(MS(700), MS(800)), (MS(900), MS(1000))]
        );
        // 全部削除なら空。
        assert!(spans(2..4, &[2, 3]).is_empty());
    }

    #[test]
    fn kept_spans_match_frame_walk_and_pcm_with_duplicate_timestamps() {
        let ts = [0, 2, 2, 2, 4, 5].map(MS);
        let audio = Audio::new(raw(MS(0), 8), &[], 0);
        for mask in 0..1u32 << ts.len() {
            let deleted: std::collections::BTreeSet<_> = (0..ts.len())
                .filter(|i| mask & (1 << i) != 0)
                .chain([99])
                .collect();
            for range in [0..ts.len(), 1..5, 4..9, 3..3, 9..10] {
                let mut expected: Vec<(Duration, Duration)> = Vec::new();
                for i in range
                    .clone()
                    .take_while(|&i| i < ts.len())
                    .filter(|i| !deleted.contains(i))
                {
                    let end = ts.get(i + 1).copied().unwrap_or(MS(8));
                    match expected.last_mut() {
                        Some(last) if last.1 == ts[i] => last.1 = end,
                        _ => expected.push((ts[i], end)),
                    }
                }
                let actual = kept_spans(&ts, range.clone(), MS(8), &deleted);
                assert_eq!(actual, expected, "mask={mask}, range={range:?}");
                let pcm = |spans: &[_]| {
                    let cut = Cut::new(spans);
                    let mut out = vec![1; cut.len() as usize * 2 + 2];
                    cut.read(&audio, 0, &mut out);
                    out
                };
                assert_eq!(pcm(&actual), pcm(&expected));
            }
        }
    }

    /// つないだ音: 2 つ目の区間は 1 つ目のすぐ後に続き、切れ目の両側だけ 5 ms で絞る。
    #[test]
    fn cut_joins_spans_and_fades_only_the_seam() {
        let a = Audio::new(raw(MS(0), 1000), &[], 0);
        let cut = Cut::new(&[(MS(100), MS(200)), (MS(500), MS(600))]);
        let f = |ms| frame_at(MS(ms)) as usize;
        assert_eq!(cut.len(), 2 * f(100) as u64);
        assert_eq!(cut.pos_of(MS(150)), f(50) as u64);
        assert_eq!(cut.pos_of(MS(550)), (f(100) + f(50)) as u64);
        // 区間の間 (削除した所) は次の区間の始めへ寄せる。
        assert_eq!(cut.pos_of(MS(300)), f(100) as u64);
        let mut out = vec![0i16; f(200) * 2 + 20];
        cut.read(&a, 0, &mut out);
        let left: Vec<i16> = out.iter().step_by(2).copied().collect();
        let wall = |ms: u64| (frame_at(MS(ms)) % 30_000 + 1) as i16;
        // 始めと途中は録画のまま (始めは切れ目でないので絞らない)。
        assert_eq!(left[0], wall(100));
        assert_eq!(left[f(50)], wall(150));
        // 切れ目: 1 つ目の終わりと 2 つ目の始めは 0 へ絞る。5 ms 離れれば元の値。
        assert_eq!(left[f(100) - 1], 0);
        assert_eq!(left[f(100)], 0);
        assert_eq!(left[f(100) - 1 - f(5)], wall(195) - 1);
        assert_eq!(left[f(100) + f(5)], wall(505));
        // 半分の所は半分。
        let half = left[f(100) + f(5) / 2];
        let at = i32::from(wall(500)) + f(5) as i32 / 2;
        assert!((i32::from(half) - at / 2).abs() <= 1, "{half}");
        // 終わり (2 つ目の区間の後) は 0。終わりは切れ目でないので絞らない。
        assert_eq!(left[f(200) - 1], wall(600) - 1);
        assert!(left[f(200)..].iter().all(|&v| v == 0));
        // 途中から読んでも同じ値。
        let mut part = vec![0i16; 20];
        cut.read(&a, (f(100) + f(5) / 2) as u64, &mut part);
        assert_eq!(part[0], half);
    }

    #[test]
    fn cut_random_reads_match_joined_pcm_at_short_seams_and_eof() {
        let audio = Audio::new(raw(MS(0), 40), &[], 0);
        // 切れ目が 1 フレーム、2 フレーム、フェードより短い場合を含む。
        // 端数の時刻は対応するフレームへ切り捨てる。空区間・逆転区間も混ぜる。
        let at = |i: u64| Duration::from_nanos((i * 1_000_000_000).div_ceil(u64::from(RATE)));
        let spans = [(2, 5), (8, 8), (25, 26), (40, 42), (90, 89), (110, 700)];
        let cut = Cut::new(&spans.map(|(a, b)| (at(a), at(b))));
        let valid: Vec<_> = spans.into_iter().filter(|(a, b)| a < b).collect();
        // 元の PCM と切れ目の規則から編集結果を先に作り、ブロック境界に依存せず照合する。
        let mut pcm = Vec::new();
        for (k, &(a, b)) in valid.iter().enumerate() {
            let len = b - a;
            let fade = (FADE as u64).min(len / 2).max(1);
            for i in 0..len {
                let head = if k == 0 { fade } else { i.min(fade) };
                let tail = if k + 1 == valid.len() {
                    fade
                } else {
                    (len - i - 1).min(fade)
                };
                let gain = head.min(tail) as f32 / fade as f32;
                let sample = ((a + i + 1) as f32 * gain) as i16;
                pcm.extend_from_slice(&[sample, sample]);
            }
        }
        assert_eq!(cut.len(), (pcm.len() / 2) as u64);
        for (from, size) in [
            (0, 1200),
            (3, 9),
            (4, 6),
            (6, 1),
            (2, 6),
            (596, 16),
            (0, 0),
            (u64::MAX, 4),
        ] {
            let mut out = vec![-1; size];
            cut.read(&audio, from, &mut out);
            for (j, sample) in out.into_iter().enumerate() {
                let expected = from
                    .checked_mul(2)
                    .and_then(|i| i.checked_add(j as u64))
                    .and_then(|i| pcm.get(i as usize))
                    .copied()
                    .unwrap_or(0);
                assert_eq!(
                    sample,
                    if size % 2 == 1 && j + 1 == size {
                        0
                    } else {
                        expected
                    }
                );
            }
        }
        let empty = Cut::new(&[(at(5), at(5))]);
        let mut out = [-1; 4];
        empty.read(&audio, 0, &mut out);
        assert_eq!((empty.len(), out), (0, [0; 4]));
    }

    /// 一時停止が塊の外 (前) にあれば、塊の時刻だけが詰まる。壁時計で止めていた間の時刻は止めた点へ寄せる。
    #[test]
    fn to_rec_subtracts_earlier_pauses() {
        let p = [(MS(100), MS(50)), (MS(300), MS(100))];
        assert_eq!(to_rec(MS(90), &p), MS(90));
        assert_eq!(to_rec(MS(120), &p), MS(100));
        assert_eq!(to_rec(MS(200), &p), MS(150));
        assert_eq!(to_rec(MS(350), &p), MS(250));
        assert_eq!(to_rec(MS(500), &p), MS(350));
    }

    /// 続いた塊はまとめ、時刻が `REANCHOR` を超えてずれたら分ける (音の時計の遅れ・進みを詰める)。
    #[test]
    fn join_reanchors_on_drift() {
        let mut segs = Vec::new();
        let mut st = Stats::default();
        let n = 480; // 10 ms
        let seg = |at, off| Seg { at, off, frames: n };
        join(&mut segs, seg(MS(0), 0), false, &mut st);
        join(&mut segs, seg(MS(12), n * FRAME), false, &mut st);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].frames, 2 * n);
        join(&mut segs, seg(MS(60), 2 * n * FRAME), false, &mut st);
        assert_eq!(segs.len(), 2, "40 ms ずれたら分ける");
        join(&mut segs, seg(MS(70), 3 * n * FRAME), true, &mut st);
        assert_eq!(segs.len(), 3, "途切れの印でも分ける");
        assert_eq!(st.reanchored, 1);
        assert_eq!(st.max_drift, MS(2));
    }

    #[test]
    fn join_checks_both_drift_boundaries_and_file_continuity() {
        let ns = Duration::from_nanos(1);
        assert_eq!(frames_dur(1), Duration::from_nanos(20_833));
        let first = Seg {
            at: MS(50),
            off: 8,
            frames: 480, // 10 ms
        };
        let end = first.off + first.frames * FRAME;
        for (at, off, discontinuity, merged, reanchored) in [
            (MS(30), end, false, true, 0),
            (MS(90), end, false, true, 0),
            (MS(30) - ns, end, false, false, 1),
            (MS(90) + ns, end, false, false, 1),
            (MS(90), end + FRAME, false, false, 0),
            (MS(90) + ns, end + FRAME, false, false, 0),
            (MS(90), end, true, false, 0),
            (MS(90) + ns, end, true, false, 0),
        ] {
            let mut segs = Vec::new();
            let mut st = Stats::default();
            join(&mut segs, first, false, &mut st);
            assert_eq!(segs, [first]);
            let next = Seg { at, off, frames: 1 };
            join(&mut segs, next, discontinuity, &mut st);
            if merged {
                assert_eq!(
                    segs,
                    [Seg {
                        frames: 481,
                        ..first
                    }]
                );
                assert_eq!(st.max_drift, MS(30));
            } else {
                assert_eq!(segs, [first, next]);
                assert_eq!(st.max_drift, Duration::ZERO);
            }
            assert_eq!(st.reanchored, reanchored);
        }
    }
}
