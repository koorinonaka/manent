//! 動画ピンの音の再生: WASAPI の共有モードのレンダー (既定の出力) で、録画の音を区間をつないで (`audio::Cut`) 鳴らす。
//! 映像が親の時計: ピンは再生を始めたとき・一周して戻ったとき・ミュートを解いたときに、
//! (その時の `Instant`, つないだ時間の位置) を `play` で渡す。糸は渡された時刻からの経過と出力の遅れの分だけ先から鳴らす。
//! 出力の装置が無い・開けないときはログに残し、映像だけ再生する。

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Result;

use crate::audio::{Audio, CHANNELS, Cut, RATE, apply_volume};

enum Cmd {
    /// `at` の時点で `from` (つないだ時間のフレーム) を鳴らしていたとして続きを鳴らす。
    Play {
        audio: Arc<Audio>,
        cut: Arc<Cut>,
        from: u64,
        at: Instant,
    },
    Stop,
}

/// ピンごとの再生の糸。落とすと糸が抜ける。
pub struct Player {
    tx: Sender<Cmd>,
}

impl Player {
    /// `volume` は再生の音量 (%)。ピンが書き換え、糸は書く塊ごとに読む (溜めの 40 ms のうちに効く)。
    pub fn new(volume: Arc<AtomicU32>) -> Player {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if let Err(e) = run(&rx, &volume) {
                eprintln!("audio_out: render failed, the pin plays silently: {e}");
                // 糸が抜けた後の `play` は送れずに捨てられる。
            }
        });
        Player { tx }
    }

    pub fn play(&self, audio: Arc<Audio>, cut: Arc<Cut>, from: u64, at: Instant) {
        let _ = self.tx.send(Cmd::Play {
            audio,
            cut,
            from,
            at,
        });
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Cmd::Stop);
    }
}

/// 鳴らしている音と、次に書くつないだ時間の位置。
struct Now {
    audio: Arc<Audio>,
    cut: Arc<Cut>,
    pos: u64,
}

fn frames_in(d: Duration) -> u64 {
    (d.as_nanos() * u128::from(RATE) / 1_000_000_000) as u64
}

fn run(rx: &Receiver<Cmd>, volume: &AtomicU32) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * CHANNELS * 2,
            nBlockAlign: (CHANNELS * 2) as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        // 40 ms の溜め。録画と同じ形式を渡し、装置の形式へは Windows が変える。
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            400_000,
            0,
            &fmt,
            None,
        )?;
        let event = CreateEventW(None, false, false, None)?;
        let r = (|| {
            client.SetEventHandle(event)?;
            let out: IAudioRenderClient = client.GetService()?;
            let size = client.GetBufferSize()?;
            // 書いた音が鳴るまでの装置の遅れ (100 ns)。鳴らし始めはこの分だけ先から書く。
            let latency = Duration::from_nanos(client.GetStreamLatency()?.max(0) as u64 * 100);
            eprintln!(
                "audio_out: render ready, buffer {size} frames, latency {:.1} ms",
                latency.as_secs_f64() * 1000.0
            );
            let mut now: Option<Now> = None;
            let mut running = false;
            let mut pcm: Vec<i16> = Vec::new();
            loop {
                // 鳴らしている間は装置の合図を待ち、合間に指示を見る。止めている間は指示だけを待つ。
                let cmd = if running {
                    let _ = WaitForSingleObject(event, 20);
                    match rx.try_recv() {
                        Ok(c) => Some(c),
                        Err(mpsc::TryRecvError::Empty) => None,
                        Err(mpsc::TryRecvError::Disconnected) => break,
                    }
                } else {
                    match rx.recv_timeout(Duration::from_secs(1)) {
                        Ok(c) => Some(c),
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                };
                if let Some(cmd) = cmd {
                    if running {
                        client.Stop()?;
                        client.Reset()?;
                        running = false;
                    }
                    now = match cmd {
                        Cmd::Play {
                            audio,
                            cut,
                            from,
                            at,
                        } => {
                            let pos = from + frames_in(at.elapsed() + latency);
                            eprintln!(
                                "audio_out: play from {:.3} s (asked {:.3} s), {:.3} s long",
                                pos as f64 / f64::from(RATE),
                                from as f64 / f64::from(RATE),
                                cut.len() as f64 / f64::from(RATE)
                            );
                            Some(Now { audio, cut, pos })
                        }
                        Cmd::Stop => None,
                    };
                }
                let Some(n) = now.as_mut() else {
                    continue;
                };
                let free = size - client.GetCurrentPadding()?;
                if free > 0 {
                    let buf = out.GetBuffer(free)?;
                    pcm.resize((free * CHANNELS) as usize, 0);
                    n.cut.read(&n.audio, n.pos, &mut pcm);
                    apply_volume(&mut pcm, volume.load(Ordering::Relaxed));
                    std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, buf, pcm.len() * 2);
                    out.ReleaseBuffer(free, 0)?;
                    n.pos += u64::from(free);
                }
                if !running {
                    client.Start()?;
                    running = true;
                }
                // 終わりの後の溜め (無音) まで鳴らしたら止める。
                if n.pos >= n.cut.len() + u64::from(size) {
                    client.Stop()?;
                    client.Reset()?;
                    running = false;
                    now = None;
                }
            }
            if running {
                let _ = client.Stop();
            }
            Ok(())
        })();
        let _ = CloseHandle(event);
        r
    }
}
