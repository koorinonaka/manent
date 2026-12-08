//! 手順 1 の実測用 (debug ビルドだけ)。`manent --probe <freeze|uia|record|acrylic> …`。
//! 結果は stderr に出す。手順と値は KNOWLEDGE「ガラス HUD と凍結の実測」。

use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, w};

use crate::ui::{self, widgets};

pub fn run(args: Vec<String>) {
    match args.first().map(String::as_str) {
        Some("freeze") => freeze(&args[1..]),
        Some("uia") => uia(),
        Some("acrylic") => acrylic(&args[1..]),
        Some("mark") => mark(args.get(1).map(String::as_str).unwrap_or(".")),
        Some("record") => record(&args[1..]),
        Some("encode") => encode(&args[1..]),
        Some("hdr") => hdr::run(&args[1..]),
        Some("hdrdiff") => hdr::diff(&args[1..]),
        Some("sdrwhite") => hdr::white(&args[1..]),
        _ => eprintln!(
            "usage: --probe freeze [n] [dump=<dir>] | uia | record <w> <h> [secs] [fps] [x] [cap=MB] [clicks] | encode <motion|desktop> [scale=<%>] [runs=N] | hdr <cpu|gpu> <w> <h> [secs] [fps] [x] [white=F] | hdrdiff [x] [white=F] [gpuwhite=F] [off=X,Y] | sdrwhite [x] | acrylic <clear|opaque|gdi…> <x> <y> [selffg|activate|attr|accent4|tint|small|w=N|h=N|secs=N]"
        ),
    }
}

/// 主モニタの左上 w×h を secs 秒録る。録画スレッドが刻みに遅れたかは `record: capture:` の行 (wall と nominal) と
/// 下の 1 行 (コマの時刻の合計と壁時計) で見る。画面が動いていないと WGC はフレームを送らないので、動く物を出しておく。
/// `cap=MB` (位置によらない) は保持量の上限。`clicks` (位置によらない) はクリックの強調を有効にする。無ければ上限なし。上限で止まれば `secs` より前に終わる。
fn record(args: &[String]) {
    let cap = args
        .iter()
        .find_map(|v| v.strip_prefix("cap=").and_then(|n| n.parse::<usize>().ok()))
        .map(|mb| mb * 1_048_576);
    // `clicks` (位置によらない) はクリックの強調を有効にする (録る間に押したボタンを描く)。
    let clicks = args.iter().any(|v| v == "clicks");
    let args: Vec<&String> = args
        .iter()
        .filter(|v| !v.starts_with("cap=") && *v != "clicks")
        .collect();
    let n = |i: usize, d: u32| args.get(i).and_then(|v| v.parse().ok()).unwrap_or(d);
    let (w, h, secs, fps) = (n(0, 1920) as i32, n(1, 1080) as i32, n(2, 5), n(3, 30));
    // 5 つ目は録るモニタの中の 1 点の x (仮想画面の座標)。
    let x = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
    let monitor = unsafe {
        windows::Win32::Graphics::Gdi::MonitorFromPoint(
            POINT { x, y: 100 },
            windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTOPRIMARY,
        )
    };
    println!(
        "record: hdr sdr_white {:?}",
        crate::capture::sdr_white(monitor)
    );
    let crop = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    // 強調の座標の原点は録る矩形の左上 (仮想画面の物理 px)。矩形はモニタの左上から。
    let clicks = clicks.then(|| {
        let origin = crate::capture::monitors()
            .into_iter()
            .find(|(m, ..)| *m == monitor)
            .map_or(POINT::default(), |(_, r, _)| POINT {
                x: r.left + crop.left,
                y: r.top + crop.top,
            });
        crate::record::ClickOpts {
            origin,
            bar: RECT::default(),
            s: 1.0,
        }
    });
    let stop = std::sync::atomic::AtomicBool::new(false);
    let paused = std::sync::atomic::AtomicBool::new(false);
    let capped = std::sync::atomic::AtomicBool::new(false);
    let started = Instant::now();
    let m = monitor.0 as isize;
    let rec = std::thread::scope(|sc| {
        let t = sc.spawn(|| {
            let monitor = windows::Win32::Graphics::Gdi::HMONITOR(m as _);
            crate::record::capture_loop(
                monitor,
                crop,
                true,
                clicks,
                fps,
                (56, 32),
                &stop,
                &paused,
                started,
                cap,
                &capped,
            )
        });
        let until = started + Duration::from_secs(u64::from(secs));
        while Instant::now() < until && !t.is_finished() {
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        t.join().expect("capture thread")
    });
    match rec {
        Ok(r) => println!(
            "record {w}x{h} @ {fps} fps: {} frames, timeline {:.2} s, wall {:.2} s, held {:.1} MB, capped {}",
            r.ts.len(),
            (r.end - r.ts.first().copied().unwrap_or_default()).as_secs_f64(),
            started.elapsed().as_secs_f64(),
            r.store.bytes() as f64 / 1_048_576.0,
            capped.load(std::sync::atomic::Ordering::Relaxed)
        ),
        Err(e) => println!("record: error {e}"),
    }
}

/// GIF の書き出し (`clip::encode_gif_within`、上限なし) を基準のクリップで `runs` 回 (既定 3) 回す。
/// クリップは 1920×1080・300 フレーム・30 fps をこの中で作る (GIF ファイルはパレット化されていて量子化が軽く出るので使わない)。
/// - `motion`: 滑らかなグラデーションと 3 px の市松を重ねた大きい絵を、1 フレームに (3, 2) px ずつずらして切り出す。
/// - `desktop`: 同じ絵を止めた地に、400×300 の窓 (中身が 5 px ずつ流れる) と 32×32 のカーソルの四角。10 フレームのうち 3 つは変化なし。
///
/// 回の間は 5.5 秒空ける。insight の集計は 5 秒ごとなので、回 k の区間は、回 k の開始から回 k+1 の開始までの `scope=` の行に入る。
/// 回ごとの行 `encode run k: start_s … ms … bytes … fnv …` の `start_s` は probe の開始からの秒 (insight の `t` とほぼ同じ原点)。
fn encode(args: &[String]) {
    const W: usize = 1920;
    const H: usize = 1080;
    const N: usize = 300;
    const FPS: u64 = 30;
    let t0 = Instant::now();
    let kind = args.first().map(String::as_str).unwrap_or("motion");
    let opt = |k: &str, d: u32| {
        args.iter()
            .find_map(|v| v.strip_prefix(k).and_then(|n| n.parse().ok()))
            .unwrap_or(d)
    };
    let (scale, runs) = (opt("scale=", 100), opt("runs=", 3));
    // 地の絵: 動かす分だけ大きく作る。ノイズは使わない (量子化と LZW の最悪で、録画を表さない)。
    let (cw, ch) = (W + 3 * N, H + 2 * N);
    let mut canvas = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        for x in 0..cw {
            let (fx, fy) = (x as f32, y as f32);
            let fine = if (x / 3 + y / 3) % 2 == 0 {
                20.0
            } else {
                -20.0
            };
            let c = |v: f32| (v + fine).clamp(0.0, 255.0) as u8;
            let i = (y * cw + x) * 4;
            canvas[i] = c(128.0 + 90.0 * (fx / 150.0 - fy / 210.0).cos());
            canvas[i + 1] = c(128.0 + 90.0 * ((fx + fy) / 300.0).sin());
            canvas[i + 2] = c(128.0 + 90.0 * (fx / 180.0).sin() * (fy / 240.0).cos());
            canvas[i + 3] = 255;
        }
    }
    let crop = |dst: &mut [u8],
                dw: usize,
                (dx, dy): (usize, usize),
                (sx, sy): (usize, usize),
                (w, h): (usize, usize)| {
        for r in 0..h {
            let s = ((sy + r) * cw + sx) * 4;
            let d = ((dy + r) * dw + dx) * 4;
            dst[d..d + w * 4].copy_from_slice(&canvas[s..s + w * 4]);
        }
    };
    let frame_at = |i: usize, buf: &mut Vec<u8>| {
        buf.resize(W * H * 4, 0);
        match kind {
            "desktop" => {
                crop(buf, W, (0, 0), (0, 0), (W, H));
                // 変化なしのフレーム (10 のうち 2・5・8) は直前と同じ絵: 時刻を直前の変わるフレームに戻す。
                let k = (0..=i)
                    .rev()
                    .find(|j| ![2, 5, 8].contains(&(j % 10)))
                    .unwrap_or(0);
                // 窓: 400×300、題の帯 24 px、中身は地の絵を 5 px ずつ流す。
                let (wx, wy) = (760, 390);
                for r in 0..24 {
                    let d = ((wy + r) * W + wx) * 4;
                    for p in buf[d..d + 400 * 4].chunks_exact_mut(4) {
                        p.copy_from_slice(&[230, 230, 230, 255]);
                    }
                }
                crop(
                    buf,
                    W,
                    (wx, wy + 24),
                    (300 + 5 * (k % 180), 5 * (k % 120)),
                    (400, 276),
                );
                // カーソル: 32×32、窓のまわり 800×500 の中を回る。
                let a = k as f32 * 0.21;
                let (cx, cy) = (
                    (960.0 + 380.0 * a.cos()) as usize - 16,
                    (540.0 + 230.0 * (1.3 * a).sin()) as usize - 16,
                );
                for r in 0..32 {
                    let d = ((cy + r) * W + cx) * 4;
                    for (q, p) in buf[d..d + 32 * 4].chunks_exact_mut(4).enumerate() {
                        let edge = !(2..=29).contains(&r) || !(2..=29).contains(&q);
                        p.copy_from_slice(if edge {
                            &[0, 0, 0, 255]
                        } else {
                            &[255, 255, 255, 255]
                        });
                    }
                }
            }
            _ => crop(buf, W, (0, 0), (3 * i, 2 * i), (W, H)),
        }
    };
    let dt = Duration::from_nanos(1_000_000_000 / FPS);
    let mut store = crate::clip::FrameStore::new(W as u32, H as u32, FPS as usize);
    let (mut buf, mut prev) = (Vec::new(), Vec::new());
    let (mut changed_px, mut unchanged) = (0usize, 0usize);
    for i in 0..N {
        frame_at(i, &mut buf);
        if i > 0 {
            let n = buf
                .chunks_exact(4)
                .zip(prev.chunks_exact(4))
                .filter(|(a, b)| a != b)
                .count();
            changed_px += n;
            unchanged += usize::from(n == 0);
        }
        store.push(&buf, dt * i as u32);
        std::mem::swap(&mut buf, &mut prev);
    }
    frame_at(0, &mut buf);
    let colors = buf
        .chunks_exact(4)
        .map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0]))
        .collect::<std::collections::HashSet<_>>()
        .len();
    println!(
        "encode {kind}: {W}x{H} {N} frames {FPS} fps, scale {scale}%, frame 0 colors {colors}, changed px per frame {:.1}%, unchanged frames {unchanged}/{}, built in {:.1} s",
        changed_px as f64 * 100.0 / ((N - 1) * W * H) as f64,
        N - 1,
        t0.elapsed().as_secs_f64()
    );
    let opts = || crate::clip::GifOptions {
        range: 0..N,
        deleted: Default::default(),
        decimate_fps: None,
        end: dt * N as u32,
        scale_pct: scale,
        annots: Vec::new(),
    };
    // 貯める間の区間 (store_*) を回 1 の窓に入れない。
    std::thread::sleep(Duration::from_millis(5500));
    for k in 1..=runs {
        let start = t0.elapsed().as_secs_f64();
        let t = Instant::now();
        let fit = crate::clip::encode_gif_within(&store, opts(), None, &mut |_, _, _| {});
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        // FNV-1a 64 (`clip.rs` のテストの `fnv` と同じ式): 書き出しの変更の前後でバイト列の一致を見る。
        let fnv = fit.bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        println!(
            "encode run {k}: start_s {start:.3} ms {ms:.1} bytes {} fnv {fnv:016x}",
            fit.bytes.len()
        );
        std::thread::sleep(Duration::from_millis(5500));
    }
}

/// トレイのマークを 16・20・24 と両方のインクで PNG に書く。
fn mark(dir: &str) {
    for size in [16, 20, 24] {
        for (dark, name) in [(true, "dark-taskbar"), (false, "light-taskbar")] {
            let bgra = crate::mark::pixels(size, dark).expect("mark");
            let path = std::path::Path::new(dir).join(format!("tray-mark-{name}-{size}.png"));
            let image = crate::capture::Image {
                w: size,
                h: size,
                bgra,
            };
            crate::export::write_png(&path, &image).expect("png");
            println!("{}", path.display());
        }
    }
}

/// `freeze [n] [dump=<dir>]`。`dump` は 1 回目の凍結の各モニタを `<dir>/mon<i>.png` に書く (t261204-e327 の画素の比べ合い)。
fn freeze(args: &[String]) {
    let n = args.first().and_then(|n| n.parse().ok()).unwrap_or(5);
    let dump = args
        .iter()
        .find_map(|v| v.strip_prefix("dump="))
        .map(std::path::PathBuf::from);
    // アプリは起動時にトレイのマークを描くので、デバイスは凍結の前にできている。
    let t = Instant::now();
    let _ = ui::gfx();
    println!("device init: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    for i in 0..n {
        let t = Instant::now();
        let result = crate::capture::freeze(false).inspect(|shots| {
            // HDR の変換 (GPU) は積むだけで返るので、各モニタの 1 画素を読んで GPU の完了まで待ってから測る (t261204-e327)。
            for s in shots {
                let r = s.rect;
                crate::capture::crop(
                    shots,
                    RECT {
                        right: r.left + 1,
                        bottom: r.top + 1,
                        ..r
                    },
                );
            }
        });
        match result {
            Ok(shots) => {
                println!(
                    "freeze {i}: {:.1} ms, {} monitor(s) {:?}",
                    t.elapsed().as_secs_f64() * 1000.0,
                    shots.len(),
                    shots.iter().map(|s| (s.w, s.h)).collect::<Vec<_>>()
                );
                if let (0, Some(dir)) = (i, &dump) {
                    std::fs::create_dir_all(dir).expect("dump dir");
                    for (m, s) in shots.iter().enumerate() {
                        let path = dir.join(format!("mon{m}.png"));
                        crate::export::write_png(&path, &crate::capture::crop(&shots, s.rect))
                            .expect("png");
                        println!("dump {}", path.display());
                    }
                }
            }
            Err(e) => println!("freeze {i}: error {e}"),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // `--insight` の集計 (5 秒ごと) を書かせてから終わる。
    #[cfg(feature = "insight")]
    std::thread::sleep(Duration::from_millis(5500));
}

fn uia() {
    let notify = unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            &HSTRING::new(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    }
    .expect("message window");
    let tx = crate::uia::start(notify, crate::WM_UIA);
    let windows = crate::overlay::top_windows();
    for (seq, win) in windows.iter().take(10).enumerate() {
        let r = win.rect;
        let pt = POINT {
            x: (r.left + r.right) / 2,
            y: r.top + (r.bottom - r.top) / 3,
        };
        let sent = Instant::now();
        let _ = tx.send(crate::uia::Request { hwnd: win.hwnd, pt });
        let mut msg = MSG::default();
        loop {
            if !unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                return;
            }
            if msg.message == crate::WM_UIA {
                let a = crate::uia::take(msg.lParam);
                let deepest = a
                    .chain
                    .first()
                    .map(|e| format!("{} '{}'", e.kind, e.name))
                    .unwrap_or_default();
                println!(
                    "uia {seq}: query {:.1} ms, round trip {:.1} ms, depth {}, title chars {}, deepest {}",
                    a.ms,
                    sent.elapsed().as_secs_f64() * 1000.0,
                    a.chain.len(),
                    win.title.chars().count(),
                    deepest
                );
                break;
            }
            unsafe {
                DispatchMessageW(&msg);
            }
        }
    }
}

unsafe extern "system" fn plain_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 枠 (WS_THICKFRAME) のある WS_POPUP は、非クライアント域を 0 にして全面をクライアントにする。
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    if msg == WM_NCCALCSIZE
        && wparam.0 != 0
        && style & WS_POPUP.0 != 0
        && style & WS_THICKFRAME.0 != 0
    {
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// GDI の窓 (リダイレクトあり、DirectComposition なし) に backdrop を付ける。地は黒 = 拡張枠の中では透明。
fn gdi_window(x: i32, y: i32, noactivate: bool, framed: bool, thick: bool) -> HWND {
    use windows::Win32::Graphics::Dwm::*;
    use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(plain_proc),
            lpszClassName: w!("OdileProbeGdi"),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let mut ex = WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        if noactivate {
            ex |= WS_EX_NOACTIVATE;
        }
        // framed: 普通の枠付きの窓 (backdrop が出るはずの形) を陽性の対照にする。
        let (style, x, y, w, h) = if framed {
            (WS_OVERLAPPEDWINDOW, x - 10, y - 30, 320, 120)
        } else if thick {
            (WS_POPUP | WS_THICKFRAME, x, y, 289, 40)
        } else {
            (WS_POPUP, x, y, 289, 40)
        };
        let hwnd = CreateWindowExW(
            ex,
            w!("OdileProbeGdi"),
            &HSTRING::new(),
            style,
            x,
            y,
            w,
            h,
            None,
            None,
            None,
            None,
        )
        .expect("gdi window");
        let _ = windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea(
            hwnd,
            &windows::Win32::UI::Controls::MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            },
        );
        let ok =
            widgets::set_attr(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &DWMSBT_TRANSIENTWINDOW).is_ok();
        let _ = widgets::set_attr(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND);
        let _ = widgets::set_attr(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &windows::core::BOOL::from(ui::apps_dark()),
        );
        println!(
            "acrylic: gdi window, framed {framed}, thick {thick}, noactivate {noactivate}, backdrop attribute accepted: {ok}"
        );
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        hwnd
    }
}

/// acrylic の窓を (x, y) に出し、20 秒 (`secs=N`) そのままにする。撮影と輝度の統計はスクリプト側。
/// mode: clear (DComp、透明) / opaque (DComp、surface-opaque) / gdi (GDI、NOACTIVATE) / gdiact (GDI、NOACTIVATE なし)。
/// 旗 (t261104-ca82 の手順 1 の arm): `attr` は作った後に `DWMSBT_TRANSIENTWINDOW` を付ける、`accent4` は accent を
/// ACRYLICBLURBEHIND に替える、`tint` は地を `surface-acrylic` で塗る、`small` は角を `DWMWCP_ROUNDSMALL`、
/// `w=N` / `h=N` は大きさ (既定 289 × 40)。accent を外すのは環境変数 `ODILE_NO_BLUR=1`。
fn acrylic(args: &[String]) {
    use windows::Win32::Graphics::Dwm::*;
    let mode = args.first().map(String::as_str).unwrap_or("clear");
    let x: i32 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(200);
    let y: i32 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(200);
    let flags = args.get(3..).unwrap_or_default();
    let has = |f: &str| flags.iter().any(|v| v == f);
    let num = |k: &str, d: i32| {
        flags
            .iter()
            .find_map(|v| v.strip_prefix(k).and_then(|n| n.parse().ok()))
            .unwrap_or(d)
    };
    let (w, h) = (num("w=", 289), num("h=", 40));
    let self_fg = has("selffg");
    let activate = has("activate");
    widgets::register_class(w!("OdileProbe"), plain_proc);
    let mut keep = None;
    let target = if mode.starts_with("gdi") || mode == "framed" || mode.starts_with("thick") {
        gdi_window(
            x,
            y,
            mode == "gdi" || mode == "thick",
            mode == "framed",
            mode.starts_with("thick"),
        )
    } else {
        let mut win =
            widgets::Acrylic::new(w!("OdileProbe"), has("small"), widgets::Capture::Never)
                .expect("acrylic");
        if has("accent4") {
            win.blur = widgets::set_accent(
                win.hwnd,
                widgets::ACCENT_ENABLE_ACRYLICBLURBEHIND,
                0x0100_0000,
            );
        }
        if has("attr") {
            let ok =
                widgets::set_attr(win.hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &DWMSBT_TRANSIENTWINDOW)
                    .is_ok();
            println!("acrylic: backdrop attribute accepted: {ok}");
        }
        println!("acrylic: blur behind: {}", win.blur);
        win.show_at(ui::rect_at(POINT { x, y }, w, h));
        let pal = ui::palette();
        let ground = if mode == "opaque" {
            Some(pal.surface_opaque)
        } else if has("tint") {
            Some(pal.surface_acrylic)
        } else {
            None
        };
        win.surface.draw(|ctx| {
            if let Some(c) = ground {
                ui::fill_rect(ctx, ui::rectf(0.0, 0.0, w as f32, h as f32), c)
            }
        });
        let h = win.hwnd;
        keep = Some(win);
        h
    };
    if self_fg {
        // 自アプリの普通の窓を前面にする (条件 a: 自分が前面、acrylic の窓は前面を取らない)。
        let main = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("OdileProbe"),
                &HSTRING::from("probe-fg"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                x,
                y + 300,
                300,
                120,
                None,
                None,
                None,
                None,
            )
        }
        .expect("fg window");
        crate::force_foreground(main);
    }
    if activate {
        // 陽性の対照: acrylic の窓そのものをアクティブにする。
        crate::force_foreground(target);
    }
    let fg = unsafe { GetForegroundWindow() };
    println!(
        "acrylic: foreground is the acrylic window: {}",
        fg == target
    );
    println!("acrylic: shown at ({x}, {y}); foreground is ours: {}", {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(fg, Some(&mut pid)) };
        pid == std::process::id()
    });
    let until = Instant::now() + Duration::from_secs(num("secs=", 20) as u64);
    let mut msg = MSG::default();
    while Instant::now() < until {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(keep);
}

/// t261204-890b: HDR の録画の変換 (WGC の fp16 → BGRA8) を、今の CPU の経路 (`sdr_lut` を引く、`capture_loop` と同じ) と
/// GPU の試作 (ピクセルシェーダーで同じ式を当てて BGRA8 に描き、BGRA8 の staging へ写して読む) で比べる。
/// - `hdr <cpu|gpu> <w> <h> [secs] [fps] [x] [white=F]`: `record` と同じ刻み (1/fps、届いた中で最新、遅れた刻みは飛ばす) で
///   左上 w×h を変換し続け、`rec_map` (Map の待ち) と `rec_copy` (バッファへ写す) を insight に取る。出力は `record` と同じ形。
/// - `hdrdiff [x] [white=F] [gpuwhite=F] [off=X,Y]`: 全 65536 の fp16 のビット列を並べた絵と、モニタの今の 1 枚を両方の経路に通し、
///   チャンネルごとの差の最大と差が出た画素の数を出す。`gpuwhite=` は対照 (GPU だけ白を変えて差が出ることを見る)。
///
/// `white=` は fp16 の取り込みを強制する (SDR のモニタで試すため)。強制した回は `hdr sdr_white forced(…)` と出るので、
/// 有効な回 (`Some(…)`) と取り違えない。
mod hdr {
    use std::time::{Duration, Instant};

    use rayon::prelude::*;
    use windows::Foundation::Metadata::ApiInformation;
    use windows::Graphics::Capture::{
        Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
        GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Win32::Foundation::*;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::core::{Interface, Result, h};

    use crate::hdr_gpu::{Gpu, texture};

    /// 写した staging (fp16 なら `lut` で BGRA8 に、BGRA8 ならそのまま) を `buf` (w×4 バイトの行) へ。
    /// `capture_loop` の `rec_copy` と同じ並列 (行の帯ごと)。α は 255 にそろえる。
    fn read_rows(buf: &mut [u8], w: u32, src: usize, pitch: usize, lut: Option<&[u8]>) {
        let row = w as usize * 4;
        let bh = crate::clip::band_rows(buf.len() / row);
        buf.par_chunks_mut(bh * row)
            .enumerate()
            .for_each(|(k, band)| {
                for (i, dst) in band.chunks_exact_mut(row).enumerate() {
                    let at = (src + (k * bh + i) * pitch) as *const u8;
                    match lut {
                        None => {
                            dst.copy_from_slice(unsafe { std::slice::from_raw_parts(at, row) });
                            dst.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                        }
                        Some(lut) => {
                            let src = unsafe { std::slice::from_raw_parts(at as *const u16, row) };
                            for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                                d[0] = lut[s[2] as usize];
                                d[1] = lut[s[1] as usize];
                                d[2] = lut[s[0] as usize];
                                d[3] = 255;
                            }
                        }
                    }
                }
            });
    }

    /// staging を Map して `read_rows` で読む (待ちを含む)。
    fn map_read(
        ctx: &ID3D11DeviceContext,
        staging: &ID3D11Texture2D,
        buf: &mut [u8],
        w: u32,
        lut: Option<&[u8]>,
    ) -> Result<()> {
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            {
                crate::insight_scope!("rec_map");
                ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            }
            {
                crate::insight_scope!("rec_copy");
                read_rows(buf, w, m.pData as usize, m.RowPitch as usize, lut);
            }
            ctx.Unmap(staging, 0);
        }
        Ok(())
    }

    struct Wgc {
        d3d: ID3D11Device,
        ctx: ID3D11DeviceContext,
        pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        size: (i32, i32),
    }

    fn device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let (mut d3d, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0]),
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                Some(&mut ctx),
            )?;
            Ok((d3d.unwrap(), ctx.unwrap()))
        }
    }

    /// `capture_loop` と同じ作り方の fp16 のプール (枠 2 つ、カーソルあり、枠線なし)。
    fn wgc(monitor: HMONITOR) -> Result<Wgc> {
        let (d3d, ctx) = device()?;
        let device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&d3d.cast::<IDXGIDevice>()?)? }.cast()?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor)? };
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::R16G16B16A16Float,
            2,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(true);
        // `capture_loop` と同じ最小間隔 (既定の 16 ms だと 144 Hz で 48 fps に落ちる)。
        let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 0 });
        if ApiInformation::IsPropertyPresent(
            h!("Windows.Graphics.Capture.GraphicsCaptureSession"),
            h!("IsBorderRequired"),
        )
        .unwrap_or(false)
        {
            let _ = session.SetIsBorderRequired(false);
        }
        session.StartCapture()?;
        Ok(Wgc {
            d3d,
            ctx,
            pool,
            session,
            size: (size.Width, size.Height),
        })
    }

    fn frame_texture(f: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
        unsafe {
            f.Surface()?
                .cast::<IDirect3DDxgiInterfaceAccess>()?
                .GetInterface()
        }
    }

    fn monitor_at(x: i32) -> HMONITOR {
        unsafe { MonitorFromPoint(POINT { x, y: 100 }, MONITOR_DEFAULTTOPRIMARY) }
    }

    fn opt_f32(args: &[String], k: &str) -> Option<f32> {
        args.iter()
            .find_map(|v| v.strip_prefix(k).and_then(|n| n.parse().ok()))
    }

    pub fn run(args: &[String]) {
        let forced = opt_f32(args, "white=");
        let args: Vec<&String> = args.iter().filter(|v| !v.contains('=')).collect();
        let gpu = match args.first().map(|s| s.as_str()) {
            Some("gpu") => true,
            Some("cpu") => false,
            _ => return println!("hdr: mode must be cpu or gpu"),
        };
        let n = |i: usize, d: u32| args.get(i).and_then(|v| v.parse().ok()).unwrap_or(d);
        let (w, h, secs, fps) = (n(1, 1920), n(2, 1080), n(3, 5), n(4, 30));
        let x = args.get(5).and_then(|v| v.parse().ok()).unwrap_or(0);
        let monitor = monitor_at(x);
        let real = crate::capture::sdr_white(monitor);
        match forced {
            Some(f) => println!("record: hdr sdr_white forced({f}) real {real:?}"),
            None => println!("record: hdr sdr_white {real:?}"),
        }
        let Some(white) = forced.or(real) else {
            return println!("hdr: not an HDR monitor; pass white=F to force fp16");
        };
        println!("hdr: mode {}", if gpu { "gpu" } else { "cpu" });
        if let Err(e) = paced(monitor, (w, h), secs, fps, gpu, white) {
            println!("record: error {e}");
        }
        #[cfg(feature = "insight")]
        std::thread::sleep(Duration::from_millis(5500));
    }

    fn paced(
        monitor: HMONITOR,
        (w, h): (u32, u32),
        secs: u32,
        fps: u32,
        gpu: bool,
        white: f32,
    ) -> Result<()> {
        let c = wgc(monitor)?;
        let (w, h) = (w.min(c.size.0 as u32).max(1), h.min(c.size.1 as u32).max(1));
        let lut = crate::capture::sdr_lut(white);
        let conv = if gpu {
            Some(Gpu::new(&c.d3d, (w, h))?)
        } else {
            None
        };
        let staging16 = texture(
            &c.d3d,
            (w, h),
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            D3D11_USAGE_STAGING,
            D3D11_BIND_FLAG(0),
            None,
        )?;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let interval = Duration::from_secs(1) / fps;
        let started = Instant::now();
        let until = Duration::from_secs(u64::from(secs));
        let (mut first, mut latest) = (None, None);
        let (mut k, mut ticks, mut arrived, mut dropped, mut repeated, mut skipped) =
            (0u32, 0u32, 0u32, 0u32, 0u32, 0u32);
        let mut max_late = Duration::ZERO;
        let mut direct = None;
        loop {
            let now = started.elapsed();
            if now >= until {
                break;
            }
            while let Ok(f) = c.pool.TryGetNextFrame() {
                arrived += 1;
                if let Some(old) = latest.replace(f) {
                    dropped += 1;
                    let _ = old.Close();
                }
            }
            if first.is_none() && latest.is_some() {
                first = Some(now);
            }
            let Some(t0) = first else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            // `record::due_tick` と同じ: 遅れた刻みは飛ばす。
            let due = t0 + interval * k;
            if now < due {
                std::thread::sleep((due - now).min(Duration::from_millis(2)));
                continue;
            }
            let at = k + ((now - due).as_nanos() / interval.as_nanos()) as u32;
            skipped += at - k;
            k = at + 1;
            ticks += 1;
            max_late = max_late.max(now - (t0 + interval * at));
            let Some(frame) = latest.take() else {
                repeated += 1;
                continue;
            };
            crate::insight_scope!("rec_frame");
            let tex = frame_texture(&frame)?;
            match &conv {
                Some(g) => {
                    direct = Some(g.convert(&c.d3d, &c.ctx, &tex, (0, 0), white)?);
                    let _ = frame.Close();
                    map_read(&c.ctx, &g.staging, &mut buf, w, None)?;
                }
                None => unsafe {
                    c.ctx.CopySubresourceRegion(
                        &staging16,
                        0,
                        0,
                        0,
                        0,
                        &tex,
                        0,
                        Some(&D3D11_BOX {
                            left: 0,
                            top: 0,
                            front: 0,
                            right: w,
                            bottom: h,
                            back: 1,
                        }),
                    );
                    let _ = frame.Close();
                    map_read(&c.ctx, &staging16, &mut buf, w, Some(&lut))?;
                },
            }
        }
        let _ = c.session.Close();
        println!(
            "record: capture: {ticks} ticks over {:.2} s wall, {arrived} arrived, {dropped} dropped in drain, {repeated} repeated, {skipped} skipped, max late {:.1} ms, size {w}x{h}",
            started.elapsed().as_secs_f64(),
            max_late.as_secs_f64() * 1000.0,
        );
        if let Some(d) = direct {
            println!("hdr: wgc texture bound as SRV directly: {d}");
        }
        Ok(())
    }

    /// fp16 のビット列の値 (正の有限の範囲だけ要る。それ以外は 0)。
    fn half(b: u16) -> f32 {
        let (e, m) = ((b >> 10) & 31, (b & 1023) as f32);
        match (b & 0x8000, e) {
            (0, 0) => m * 2f32.powi(-24),
            (0, 1..=30) => (1.0 + m / 1024.0) * 2f32.powi(e as i32 - 15),
            _ => 0.0,
        }
    }

    /// `cpu` と `gpu` (BGRA8) の差を出す。`src` (fp16 の RGBA) は差の例と白を超えた値の数に使う。
    fn report(label: &str, cpu: &[u8], gpu: &[u8], src: &[u16], white: f32) {
        let mut max = [0u8; 4];
        let mut px = 0usize;
        let mut ex = Vec::new();
        for (i, (a, b)) in cpu.chunks_exact(4).zip(gpu.chunks_exact(4)).enumerate() {
            let mut d = false;
            for c in 0..4 {
                let v = a[c].abs_diff(b[c]);
                max[c] = max[c].max(v);
                if v != 0 {
                    d = true;
                    if ex.len() < 6 {
                        // BGRA の c は fp16 の RGBA の 2 - c (α は 3)。
                        let s = src[i * 4 + if c < 3 { 2 - c } else { 3 }];
                        ex.push(format!("{s:#06x}->{}/{}", a[c], b[c]));
                    }
                }
            }
            px += usize::from(d);
        }
        let above = src
            .chunks_exact(4)
            .flat_map(|p| &p[..3])
            .filter(|&&b| b == 0x7c00 || half(b) > white)
            .count();
        println!(
            "hdrdiff {label}: max b {} g {} r {} a {}, differing px {px} of {}, above-white channels {above}, examples (fp16->cpu/gpu) {}",
            max[0],
            max[1],
            max[2],
            max[3],
            cpu.len() / 4,
            ex.join(" ")
        );
    }

    /// fp16 の texture (大きさ `full`) の矩形 (左上 `off` から右下の端まで) を CPU (`sdr_lut`) と GPU の両方で変換し、差を出す。
    /// GPU は 2 回通して、同じ入力で同じ答えかも見る。
    fn compare(
        d3d: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
        full: (u32, u32),
        off: (u32, u32),
        label: &str,
        (white, gwhite): (f32, f32),
    ) -> Result<()> {
        let (w, h) = (full.0 - off.0, full.1 - off.1);
        let lut = crate::capture::sdr_lut(white);
        let staging16 = texture(
            d3d,
            (w, h),
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            D3D11_USAGE_STAGING,
            D3D11_BIND_FLAG(0),
            None,
        )?;
        unsafe {
            ctx.CopySubresourceRegion(
                &staging16,
                0,
                0,
                0,
                0,
                tex,
                0,
                Some(&D3D11_BOX {
                    left: off.0,
                    top: off.1,
                    front: 0,
                    right: full.0,
                    bottom: full.1,
                    back: 1,
                }),
            )
        };
        // 入力の fp16 そのもの (差の例と白を超えた数のため)。
        let mut src = vec![0u16; (w * h * 4) as usize];
        let mut cpu = vec![0u8; (w * h * 4) as usize];
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging16, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            for r in 0..h as usize {
                let at = (m.pData as *const u8).add(r * m.RowPitch as usize) as *const u16;
                src[r * w as usize * 4..(r + 1) * w as usize * 4]
                    .copy_from_slice(std::slice::from_raw_parts(at, w as usize * 4));
            }
            read_rows(
                &mut cpu,
                w,
                m.pData as usize,
                m.RowPitch as usize,
                Some(&lut),
            );
            ctx.Unmap(&staging16, 0);
        }
        let g = Gpu::new(d3d, (w, h))?;
        let mut gpu = vec![0u8; cpu.len()];
        let mut again = vec![0u8; cpu.len()];
        let direct = g.convert(d3d, ctx, tex, off, gwhite)?;
        map_read(ctx, &g.staging, &mut gpu, w, None)?;
        g.convert(d3d, ctx, tex, off, gwhite)?;
        map_read(ctx, &g.staging, &mut again, w, None)?;
        println!(
            "hdrdiff {label}: {w}x{h} at off {},{}, input bound as SRV directly: {direct}",
            off.0, off.1
        );
        report(label, &cpu, &gpu, &src, white);
        report(&format!("{label} gpu-vs-gpu"), &gpu, &again, &src, white);
        Ok(())
    }

    /// t261207-937e: `sdrwhite [x]`。全ての経路の生の値 (source の名前・target の名前・advanced color・SDR の白) と、
    /// `sdr_white` が選ぶ経路を出す。続けてモニタの今の 1 枚 (fp16) の R・G・B の最頻値と中央値を出す (白の窓を全面に出して測る)。
    pub fn white(args: &[String]) {
        use windows::Win32::Devices::Display::*;
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO, MONITORINFOEXW};
        let x = args.iter().find_map(|v| v.parse().ok()).unwrap_or(0);
        let monitor = monitor_at(x);
        let s16 = |w: &[u16]| {
            String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())])
        };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        unsafe {
            let _ = GetMonitorInfoW(monitor, &mut info as *mut _ as *mut MONITORINFO);
            let r = info.monitorInfo.rcMonitor;
            println!(
                "sdrwhite: monitor at x={x}: {} ({},{})-({},{}) sdr_white {:?}",
                s16(&info.szDevice),
                r.left,
                r.top,
                r.right,
                r.bottom,
                crate::capture::sdr_white(monitor)
            );
            let (mut np, mut nm) = (0u32, 0u32);
            let _ = GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm);
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            let q = QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut np,
                paths.as_mut_ptr(),
                &mut nm,
                modes.as_mut_ptr(),
                None,
            );
            println!("sdrwhite: QueryDisplayConfig {q:?}, {np} paths");
            let mut chosen = false;
            for (k, p) in paths[..np as usize].iter().enumerate() {
                let hdr = |t: i32, size: usize, adapter, id| DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE(t),
                    size: size as u32,
                    adapterId: adapter,
                    id,
                };
                let (ta, ti) = (p.targetInfo.adapterId, p.targetInfo.id);
                let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                    header: hdr(
                        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME.0,
                        size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(),
                        p.sourceInfo.adapterId,
                        p.sourceInfo.id,
                    ),
                    ..Default::default()
                };
                let rs = DisplayConfigGetDeviceInfo(&mut source.header);
                let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                    header: hdr(
                        DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME.0,
                        size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(),
                        ta,
                        ti,
                    ),
                    ..Default::default()
                };
                let rt = DisplayConfigGetDeviceInfo(&mut target.header);
                let mut color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
                    header: hdr(
                        DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO.0,
                        size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(),
                        ta,
                        ti,
                    ),
                    ..Default::default()
                };
                let rc = DisplayConfigGetDeviceInfo(&mut color.header);
                // DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_2 (型 15、24H2〜): value・colorEncoding・bitsPerColorChannel・activeColorMode。
                #[repr(C)]
                struct Info2 {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
                    v: [u32; 4],
                }
                let mut c2 = Info2 {
                    header: hdr(15, size_of::<Info2>(), ta, ti),
                    v: [0; 4],
                };
                let r2 = DisplayConfigGetDeviceInfo(&mut c2.header);
                let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                    header: hdr(
                        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL.0,
                        size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(),
                        ta,
                        ti,
                    ),
                    SDRWhiteLevel: 0,
                };
                let rw = DisplayConfigGetDeviceInfo(&mut white.header);
                let pick = !chosen && rs == 0 && source.viewGdiDeviceName == info.szDevice;
                chosen |= pick;
                println!(
                    "sdrwhite path {k}{}: source {:?} (adapter {:x}:{:x} id {}) rc {rs}; target adapter {:x}:{:x} id {} name {:?} path {:?} edid {:04x}/{:04x} tech {} rc {rt}; advcolor value {:#x} enc {} bpc {} rc {rc}; info2 {:x?} rc {r2}; SDRWhiteLevel {} rc {rw}",
                    if pick { " (sdr_white picks this)" } else { "" },
                    s16(&source.viewGdiDeviceName),
                    p.sourceInfo.adapterId.HighPart,
                    p.sourceInfo.adapterId.LowPart,
                    p.sourceInfo.id,
                    ta.HighPart,
                    ta.LowPart,
                    ti,
                    s16(&target.monitorFriendlyDeviceName),
                    s16(&target.monitorDevicePath),
                    target.edidManufactureId,
                    target.edidProductCodeId,
                    target.outputTechnology.0,
                    color.Anonymous.value,
                    color.colorEncoding.0,
                    color.bitsPerColorChannel,
                    c2.v,
                    white.SDRWhiteLevel,
                );
                // t261207-4ae2: sdr_white が DisplayConfig より先に使う値。
                let (key, store) = crate::capture::monitor_data_store_white(
                    ti,
                    target.edidManufactureId,
                    target.edidProductCodeId,
                );
                let dc = (rw == 0 && white.SDRWhiteLevel != 0).then_some(white.SDRWhiteLevel);
                let chosen = match (store, dc) {
                    (Some(_), _) => "MonitorDataStore",
                    (None, Some(_)) => "DisplayConfig",
                    _ => "none",
                };
                println!(
                    "sdrwhite path {k}: MonitorDataStore key {key:?} SDRWhiteLevel {store:?}; DisplayConfig {dc:?}; chosen {chosen}"
                );
            }
        }
        let t = Instant::now();
        for _ in 0..100 {
            crate::capture::sdr_white(monitor);
        }
        println!(
            "sdrwhite: sdr_white {:.3} ms per call (mean of 100)",
            t.elapsed().as_secs_f64() * 10.0
        );
        let r = (|| -> Result<()> {
            let c = wgc(monitor)?;
            let t = Instant::now();
            let mut latest = None;
            while t.elapsed() < Duration::from_secs(3)
                && (latest.is_none() || t.elapsed() < Duration::from_millis(500))
            {
                while let Ok(f) = c.pool.TryGetNextFrame() {
                    if let Some(old) = latest.replace(f) {
                        let _ = old.Close();
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let Some(f) = latest else {
                println!("sdrwhite screen: no frame in 3 s");
                return Ok(());
            };
            let tex = frame_texture(&f)?;
            let (w, h) = (c.size.0 as u32, c.size.1 as u32);
            let staging = texture(
                &c.d3d,
                (w, h),
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                D3D11_USAGE_STAGING,
                D3D11_BIND_FLAG(0),
                None,
            )?;
            let mut hist = vec![[0u64; 65536]; 3];
            unsafe {
                c.ctx.CopyResource(&staging, &tex);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                c.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                for r in 0..h as usize {
                    let at = (m.pData as *const u8).add(r * m.RowPitch as usize) as *const u16;
                    for p in std::slice::from_raw_parts(at, w as usize * 4).chunks_exact(4) {
                        for ch in 0..3 {
                            hist[ch][p[ch] as usize] += 1;
                        }
                    }
                }
                c.ctx.Unmap(&staging, 0);
            }
            let n = w as u64 * h as u64;
            for (ch, name) in ["r", "g", "b"].iter().enumerate() {
                let hs = &hist[ch];
                let mode = (0..65536).max_by_key(|&b| hs[b]).unwrap();
                // 中央値は値の順 (正の有限の fp16 はビット列の順と値の順が同じ。負は 0 と見る)。
                let mut order: Vec<usize> = (0..65536).collect();
                order.sort_by(|&a, &b| half(a as u16).total_cmp(&half(b as u16)));
                let mut acc = 0;
                let med = order
                    .into_iter()
                    .find(|&b| {
                        acc += hs[b];
                        acc * 2 >= n
                    })
                    .unwrap();
                println!(
                    "sdrwhite screen {w}x{h} {name}: mode {mode:#06x} = {} ({:.1}% of px), median {med:#06x} = {}",
                    half(mode as u16),
                    hs[mode] as f64 * 100.0 / n as f64,
                    half(med as u16)
                );
            }
            let _ = f.Close();
            let _ = c.session.Close();
            Ok(())
        })();
        if let Err(e) = r {
            println!("sdrwhite: error {e}");
        }
    }

    pub fn diff(args: &[String]) {
        let x = args.iter().find_map(|v| v.parse().ok()).unwrap_or(0);
        let monitor = monitor_at(x);
        let real = crate::capture::sdr_white(monitor);
        let white = opt_f32(args, "white=").or(real).unwrap_or(1.0);
        let gwhite = opt_f32(args, "gpuwhite=").unwrap_or(white);
        // `off=x,y` (t261204-108a): 矩形の左上をずらす (録画の切り出しの左上が 0 でない場合)。既定は (0,0)。
        // ずらすと all-fp16 の絵は右下の残りだけを通すので、全 65536 の値は通らない。
        let off = args
            .iter()
            .find_map(|v| {
                let (a, b) = v.strip_prefix("off=")?.split_once(',')?;
                Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?))
            })
            .unwrap_or((0, 0));
        println!(
            "hdrdiff: sdr_white {real:?} white {white} gpuwhite {gwhite} off {},{}",
            off.0, off.1
        );
        let r = (|| -> Result<()> {
            // 1. 全 65536 のビット列。R・G・B にずらして並べ、どのチャンネルも全部の値を通る (取り違えも見える)。
            let (d3d, ctx) = device()?;
            let data: Vec<u16> = (0..=u16::MAX)
                .flat_map(|i| [i, i.wrapping_add(21845), i.wrapping_add(43690), 0x3c00])
                .collect();
            let tex = texture(
                &d3d,
                (256, 256),
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                D3D11_USAGE_DEFAULT,
                D3D11_BIND_SHADER_RESOURCE,
                Some(&data),
            )?;
            compare(
                &d3d,
                &ctx,
                &tex,
                (256, 256),
                (off.0.min(255), off.1.min(255)),
                "all-fp16",
                (white, gwhite),
            )?;
            // 2. モニタの今の 1 枚 (全面)。届いてから 0.5 秒待った最新を使う。
            let c = wgc(monitor)?;
            let t = Instant::now();
            let mut latest = None;
            while t.elapsed() < Duration::from_secs(3)
                && (latest.is_none() || t.elapsed() < Duration::from_millis(500))
            {
                while let Ok(f) = c.pool.TryGetNextFrame() {
                    if let Some(old) = latest.replace(f) {
                        let _ = old.Close();
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let Some(f) = latest else {
                println!("hdrdiff screen: no frame in 3 s");
                return Ok(());
            };
            let tex = frame_texture(&f)?;
            compare(
                &c.d3d,
                &c.ctx,
                &tex,
                (c.size.0 as u32, c.size.1 as u32),
                (
                    off.0.min(c.size.0 as u32 - 1),
                    off.1.min(c.size.1 as u32 - 1),
                ),
                "screen",
                (white, gwhite),
            )?;
            let _ = f.Close();
            let _ = c.session.Close();
            Ok(())
        })();
        if let Err(e) = r {
            println!("hdrdiff: error {e}");
        }
    }
}
