//! 動画の録画: 選んだ矩形を Windows.Graphics.Capture で取り、`FrameStore` に貯める。
//! 録画は専用スレッド (自分の D3D11 デバイスを持つ。`ui::gfx()` はメインスレッド専用)。
//! 録画枠 (透明な窓に D2D) と録画バー (残り・停止、経過のツールチップ) はメインスレッドの窓。
//! 止めると (同じホットキー・停止のボタン・上限時間) その位置に 動画ピンを出す (`videopin`)。

use rayon::prelude::*;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Foundation::Metadata::ApiInformation;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{HMONITOR, ValidateRect};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PCWSTR, h, w};

use crate::clip::FrameStore;
use crate::overlay::WinInfo;
use crate::spool::Thumbs;
use crate::timeline::{clock, clock_hms};
use crate::ui::widgets::status::{Band, Kind};
use crate::ui::widgets::{self, Acrylic, Capture, Tooltip};
use crate::ui::{
    self, Style, Surface, draw_text, fill_round, lparam_point, px, rectf, stroke, track_leave,
};

const FRAME_CLASS: PCWSTR = w!("OdileRecFrame");
const BAR_CLASS: PCWSTR = w!("OdileRecBar");
const TIMER_TICK: usize = 1;
/// 窓だけの録画で、録画枠を窓の動きに付ける刻み。
const TIMER_FOLLOW: usize = 2;

/// 録画の結果。`thumbs` はフィルムストリップのサムネイル (BGRA、`thumb_size`)。
pub struct Recorded {
    pub store: FrameStore,
    pub ts: Vec<Duration>,
    /// 録画を止めた時刻 (`ts` と同じ基準)。
    pub end: Duration,
    pub thumbs: Thumbs,
    pub thumb_size: (u32, u32),
    /// システム音 (録画の時刻に並べた音)。何も鳴らなかった録画と、録画でない動画ピンは `None`。
    pub audio: Option<Arc<crate::audio::Audio>>,
}

/// 録画スレッドの結果: 録ったものと、実際に詰めた一時停止 (壁時計の始まりと長さ。音を同じ時計に並べる)。
type Worker = JoinHandle<(Result<Recorded, String>, Vec<(Duration, Duration)>)>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hot {
    Time,
    Pause,
    Stop,
}

struct Rec {
    /// 録画する矩形 (仮想画面の物理 px)。
    rect: RECT,
    started: Instant,
    /// 録画の上限。`None` は上限なし (バーは残りの代わりに経過を出す)。
    limit: Option<Duration>,
    stop: Arc<AtomicBool>,
    /// 録画スレッドがディスクの空きの下限を切って止まった (バーの刻みが `stop` を呼び、帯で理由を出す)。
    capped: Arc<AtomicBool>,
    /// 一時停止中 (録画スレッドはコマを採らず、再開で刻みの基準を止めた長さだけずらす)。
    paused: Arc<AtomicBool>,
    /// 一時停止を始めた時刻と、これまでに止めていた長さの合計 (残り時間から除く)。
    paused_at: Option<Instant>,
    paused_total: Duration,
    worker: Option<Worker>,
    /// システム音の取り込み。録画を始めたときに始め、止めるまで続ける (途中で切る口は持たない)。
    audio: crate::audio::Capture,
    /// 窓だけの録画: その窓と、窓の左上から `rect` の左上まで。`None` は画面の矩形。
    window: Option<(HWND, POINT)>,
    frame: HWND,
    _frame_surface: Surface,
    bar: Acrylic,
    tip: Acrylic,
    s: f32,
    work: RECT,
    bar_rect: RECT,
    hover: Option<Hot>,
    pressed: Option<Hot>,
}

thread_local! {
    static REC: RefCell<Option<Rec>> = const { RefCell::new(None) };
}

pub fn active() -> bool {
    REC.with(|r| r.try_borrow().map(|r| r.is_some()).unwrap_or(true))
}

/// 録画枠の線 (`rec` 2 の 1 本) と、その全幅。白と黒の縁は付けない (赤だけで明暗どちらの地でも見える)。
fn frame_lines(
    s: f32,
) -> [(
    i32,
    windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F,
); 1] {
    [(stroke(2.0, s), ui::REC)]
}

fn frame_width(s: f32) -> i32 {
    frame_lines(s).iter().map(|l| l.0).sum()
}

/// 録画バーの左上: 枠の外形の下端から `gap` 下、右端を外形に揃える。
/// 下に入らなければ上、どちらも入らなければ矩形の内側の右下 (内側へ `gap`)。
fn place_bar(outer: RECT, rect: RECT, w: i32, h: i32, gap: i32, work: RECT) -> POINT {
    let x = outer.right - w;
    let below = outer.bottom + gap;
    if below + h <= work.bottom {
        return POINT { x, y: below };
    }
    let above = outer.top - gap - h;
    if above >= work.top {
        return POINT { x, y: above };
    }
    POINT {
        x: rect.right - gap - w,
        y: rect.bottom - gap - h,
    }
}

/// 録画バーの中の位置 (外形の左上から): 残りの段、残りの時間、一時停止・停止のボタン、外形の幅。
/// 並び: 余白 4 | 左 8・点の場所 6・gap 6・「残り」・gap 6・時間・右 8 | gap 2 | 一時停止 32 | gap 2
/// | 停止 32 | 余白 4 (DS `RecordingBar`)。システム音は常に録るので、ボタンを置かない。
struct BarLayout {
    row: RECT,
    dot_x: f32,
    label_x: f32,
    time: RECT,
    pause: RECT,
    stop: RECT,
    w: i32,
}

fn bar_layout(label_w: f32, time_w: f32, s: f32) -> BarLayout {
    let pad = px(4.0, s);
    let h = px(40.0, s);
    let row_l = pad;
    let dot_x = row_l + px(8.0, s);
    let label_x = dot_x + px(6.0, s) + px(6.0, s);
    let time_l = label_x + label_w.ceil() as i32 + px(6.0, s);
    let time_r = time_l + time_w.ceil() as i32;
    let row_r = time_r + px(8.0, s);
    let b = px(32.0, s);
    let pause_l = row_r + px(2.0, s);
    let stop_l = pause_l + b + px(2.0, s);
    BarLayout {
        row: RECT {
            left: row_l,
            top: pad,
            right: row_r,
            bottom: h - pad,
        },
        dot_x: dot_x as f32,
        label_x: label_x as f32,
        time: RECT {
            left: time_l,
            top: pad,
            right: time_r,
            bottom: h - pad,
        },
        pause: ui::rect_at(POINT { x: pause_l, y: pad }, b, b),
        stop: ui::rect_at(POINT { x: stop_l, y: pad }, b, b),
        w: stop_l + b + pad,
    }
}

/// 残りの段のラベル: 上限ありは「残り」、なしは「経過」。
fn time_label(limit: Option<Duration>) -> &'static str {
    let t = crate::strings();
    if limit.is_some() {
        t.remaining
    } else {
        t.elapsed
    }
}

fn layout_now(limit: Option<Duration>, s: f32) -> BarLayout {
    let label = ui::text(time_label(limit), Style::Caption, s);
    // 時間の幅は上限の書き方で決める (tabular figures なので桁が同じなら幅も同じ。バーの幅は変わらない)。
    // 上限なしは初めから「0:00:00」の幅を取る (1 時間を超えて h:mm:ss になっても広がらない)。
    let widest = match limit {
        Some(l) => clock(l),
        None => "0:00:00".into(),
    };
    let time = ui::text(&widest, Style::NumStrong, s)
        .w
        .max(ui::text("0:00", Style::NumStrong, s).w);
    bar_layout(label.w, time, s)
}

/// 枠だけを出した範囲 (録画の前のカウントダウンの間)。`start_prepared` で録画を始め、`cancel` で枠を消す。
pub struct Prepared {
    monitor: HMONITOR,
    mon: RECT,
    /// 選んだ点のモニタに切り詰めた、録画する矩形。
    pub rect: RECT,
    pub work: RECT,
    pub s: f32,
    window: Option<WinInfo>,
    frame: HWND,
    frame_surface: Surface,
}

/// 範囲が決まった: 録画を始める。`window` があれば、その窓だけを録る。
pub fn start(sel: RECT, window: Option<WinInfo>) {
    if let Some(p) = prepare(sel, window) {
        start_prepared(p);
    }
}

/// 範囲を選んだ点 (左上) のモニタに切り詰め、録画枠だけを出す。録画中・範囲が空・窓が作れないなら `None`。
pub fn prepare(sel: RECT, window: Option<WinInfo>) -> Option<Prepared> {
    if active() {
        return None;
    }
    widgets::register_class(FRAME_CLASS, frame_proc);
    widgets::register_class(BAR_CLASS, bar_proc);
    // ponytail: 単一モニタのみ。選択開始点 (左上) のモニタに切り詰める。複数モニタ合成が要るなら足す。
    let m = ui::monitor_at(POINT {
        x: sel.left,
        y: sel.top,
    });
    let (monitor, mon, work, s) = (m.handle, m.rect, m.work, m.dpi as f32 / 96.0);
    let rect = RECT {
        left: sel.left.max(mon.left),
        top: sel.top.max(mon.top),
        right: sel.right.min(mon.right),
        bottom: sel.bottom.min(mon.bottom),
    };
    if rect.right - rect.left < 1 || rect.bottom - rect.top < 1 {
        return None;
    }
    let (frame, frame_surface) = match frame_window(rect, s) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("record: frame window failed: {e}");
            return None;
        }
    };
    Some(Prepared {
        monitor,
        mon,
        rect,
        work,
        s,
        window,
        frame,
        frame_surface,
    })
}

/// 録画を始めずに枠を消す (カウントダウンの中止)。
pub fn cancel(p: Prepared) {
    unsafe {
        let _ = DestroyWindow(p.frame);
    }
}

/// 録画を止めるディスクの空き (バイト): 一時ファイルの置き場のボリュームがこれを切ったら止める (1 GB)。
/// debug ビルドでは `MANENT_RECORD_MIN_FREE_MB` で上げられる (実機の確認用)。
pub(crate) fn min_free() -> u64 {
    #[cfg(debug_assertions)]
    if let Some(mb) = std::env::var("MANENT_RECORD_MIN_FREE_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return mb << 20;
    }
    1 << 30
}

/// 枠を出した範囲で録画を始める (録画のバーもここで出す)。
pub fn start_prepared(p: Prepared) {
    if active() {
        cancel(p);
        return;
    }
    let Prepared {
        monitor,
        mon,
        rect,
        work,
        s,
        window,
        frame,
        frame_surface,
    } = p;
    let settings = crate::settings();
    let fps = settings.record_fps.clamp(1, 120);
    let limit = crate::settings::record_limit(settings.record_limit_secs);
    let cursor = settings.cursor_in_video;
    let highlight = cursor && settings.click_highlight;
    let thumb_size = (px(56.0, s).max(1) as u32, px(32.0, s).max(1) as u32);

    let (bar, tip) = match (
        Acrylic::new(BAR_CLASS, false, Capture::Never),
        Acrylic::new(BAR_CLASS, true, Capture::Never),
    ) {
        (Ok(b), Ok(t)) => (b, t),
        _ => {
            eprintln!("record: bar window failed");
            unsafe {
                let _ = DestroyWindow(frame);
            }
            return;
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    let capped = Arc::new(AtomicBool::new(false));
    let min_free = min_free();
    let started = Instant::now();
    // 窓の item を作れなければ、画面の矩形を録る。
    let window = window.and_then(|w| {
        crate::capture::window_item(HWND(w.hwnd as _))
            .inspect_err(|e| eprintln!("record: window capture failed, using the screen: {e}"))
            .ok()
            .map(|item| (item, w))
    });
    // 切り出しの原点: 窓の左上かモニタの左上。
    let from = window.as_ref().map_or(mon, |(_, w)| w.rect);
    let crop = RECT {
        left: rect.left - from.left,
        top: rect.top - from.top,
        right: rect.right - from.left,
        bottom: rect.bottom - from.top,
    };
    let (item, window) = match window {
        Some((item, w)) => (Some((item, w.hwnd)), Some(w.hwnd)),
        None => (None, None),
    };
    let outer = ui::inflate(rect, frame_width(s));
    let lay = layout_now(limit, s);
    let h = px(40.0, s);
    let at = place_bar(outer, rect, lay.w, h, px(8.0, s), work);
    let bar_rect = ui::rect_at(at, lay.w, h);
    let clicks = highlight.then_some(ClickOpts {
        origin: POINT {
            x: rect.left,
            y: rect.top,
        },
        bar: bar_rect,
        s,
    });
    let worker = {
        let stop = stop.clone();
        let paused = paused.clone();
        let capped = capped.clone();
        let m = monitor.0 as isize;
        std::thread::spawn(move || {
            let mut pauses = Vec::new();
            let r = capture_loop(
                HMONITOR(m as _),
                item,
                crop,
                cursor,
                clicks,
                fps,
                thumb_size,
                &stop,
                &paused,
                started,
                min_free,
                &capped,
                &mut pauses,
            )
            .map_err(|e| e.message());
            (r, pauses)
        })
    };
    // システム音は常に録る (途中で切って録れていなかった、を起こさない)。
    let audio = crate::audio::start(started, Duration::ZERO, true);
    REC.with(|r| {
        *r.borrow_mut() = Some(Rec {
            rect,
            started,
            limit,
            stop,
            capped,
            paused,
            paused_at: None,
            paused_total: Duration::ZERO,
            worker: Some(worker),
            audio,
            window: window.map(|h| {
                let at = POINT {
                    x: crop.left,
                    y: crop.top,
                };
                (HWND(h as _), at)
            }),
            frame,
            _frame_surface: frame_surface,
            bar,
            tip,
            s,
            work,
            bar_rect,
            hover: None,
            pressed: None,
        });
    });
    with_rec(|r| {
        r.bar.show_at(r.bar_rect);
        unsafe {
            SetTimer(Some(r.bar.hwnd), TIMER_TICK, 100, None);
            if r.window.is_some() {
                SetTimer(Some(r.bar.hwnd), TIMER_FOLLOW, 16, None);
            }
        }
    });
    paint_bar();
    eprintln!(
        "record: start {}x{} at ({}, {}), window {}, fps {fps}, limit {}, min free {} MB, cursor {cursor}, clicks {highlight}, bar {}x{} at ({}, {})",
        rect.right - rect.left,
        rect.bottom - rect.top,
        rect.left,
        rect.top,
        window.is_some(),
        limit.map_or("none".into(), |l| format!("{}s", l.as_secs())),
        min_free >> 20,
        lay.w,
        h,
        at.x,
        at.y
    );
}

/// debug ビルドだけ: `MANENT_RECORD_AHEAD_SECS` の秒数だけバーの時計を進める (1 時間を超えた録画バーの実機の確認用)。
/// 録ったフレームの時刻には効かない。
fn debug_ahead() -> Duration {
    if !cfg!(debug_assertions) {
        return Duration::ZERO;
    }
    std::env::var("MANENT_RECORD_AHEAD_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::ZERO, Duration::from_secs)
}

impl Rec {
    /// 録画した長さ (一時停止の間を除く)。
    fn elapsed(&self) -> Duration {
        let now = self.paused_at.map_or(Duration::ZERO, |t| t.elapsed());
        self.started
            .elapsed()
            .saturating_sub(self.paused_total + now)
            + debug_ahead()
    }

    /// 録っている窓が動いたら、録画枠を付けて動かす (動画ピンも窓の今の位置に出る)。バーは置いた所のまま。
    /// shortcut: 枠の大きさは録画を始めたときのまま。録画中の大きさの変更に付けるなら、コマの大きさも変える。
    fn follow_window(&mut self) {
        let Some((x, y)) = self.window.and_then(|(h, at)| window_origin(h, at)) else {
            return;
        };
        let r = self.rect;
        if (x, y) == (r.left, r.top) {
            return;
        }
        self.rect = ui::rect_at(POINT { x, y }, r.right - r.left, r.bottom - r.top);
        unsafe {
            let fw = frame_width(self.s);
            let _ = SetWindowPos(
                self.frame,
                None,
                x - fw,
                y - fw,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn toggle_pause(&mut self) {
        match self.paused_at.take() {
            Some(t) => self.paused_total += t.elapsed(),
            None => self.paused_at = Some(Instant::now()),
        }
        self.paused
            .store(self.paused_at.is_some(), Ordering::Relaxed);
        self.audio
            .set_active(self.started.elapsed(), self.paused_at.is_none());
        eprintln!("record: paused {}", self.paused_at.is_some());
    }
}

/// 窓の左上から `at` だけ離れた点の、今の位置 (仮想画面)。窓が閉じたか最小化されていれば `None`。
fn window_origin(hwnd: HWND, at: POINT) -> Option<(i32, i32)> {
    if unsafe { !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() } {
        return None;
    }
    let b = ui::frame_bounds(hwnd);
    Some((b.left + at.x, b.top + at.y))
}

fn with_rec<R>(f: impl FnOnce(&mut Rec) -> R) -> Option<R> {
    REC.with(|r| r.try_borrow_mut().ok()?.as_mut().map(f))
}

/// 録画枠の窓: 矩形の外 4 を囲む透明な窓。クリックは下へ通す (`WS_EX_LAYERED | WS_EX_TRANSPARENT`)。
fn frame_window(rect: RECT, s: f32) -> windows::core::Result<(HWND, Surface)> {
    let fw = frame_width(s);
    let outer = ui::inflate(rect, fw);
    let (w, h) = (outer.right - outer.left, outer.bottom - outer.top);
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            FRAME_CLASS,
            &HSTRING::from(crate::PRODUCT_NAME),
            WS_POPUP,
            outer.left,
            outer.top,
            w,
            h,
            None,
            None,
            GetModuleHandleW(None).ok().map(Into::into),
            None,
        )?;
        let _ = widgets::set_attr(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_DONOTROUND);
        ui::always_exclude_from_capture(hwnd);
        let surface = Surface::new(hwnd, w as u32, h as u32)?;
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            ex | (WS_EX_LAYERED | WS_EX_TRANSPARENT).0 as isize,
        );
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        surface.draw(|ctx| {
            let mut d = 0;
            for (lw, color) in frame_lines(s) {
                let l = (fw - d - lw) as f32;
                let (r, b) = ((w - fw + d + lw) as f32, (h - fw + d + lw) as f32);
                let wf = lw as f32;
                // 矩形の外の、内から d の位置に太さ lw の輪。
                for band in [
                    rectf(l, l, r, l + wf),
                    rectf(l, b - wf, r, b),
                    rectf(l, l, l + wf, b),
                    rectf(r - wf, l, r, b),
                ] {
                    ui::fill_rect(ctx, band, color);
                }
                d += lw;
            }
        });
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            outer.left,
            outer.top,
            w,
            h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        Ok((hwnd, surface))
    }
}

fn paint_bar() {
    let pal = ui::palette();
    with_rec(|r| {
        let s = r.s;
        let lay = layout_now(r.limit, s);
        // 上限ありは残り (切り上げ)、なしは経過 (切り捨て)。上限なしでは残りの少ない点を出さない。
        let (shown, low) = match r.limit {
            Some(l) => {
                let left = l.saturating_sub(r.elapsed());
                (clock(left), left <= Duration::from_secs(10))
            }
            None => (clock_hms(r.elapsed()), false),
        };
        let paused = r.paused_at.is_some();
        let hover = r.hover;
        let pressed = r.pressed;
        r.bar.paint(pal, |ctx| {
            let label = ui::text(time_label(r.limit), Style::Caption, s);
            let time = ui::text(&shown, Style::NumStrong, s);
            let rowh = (lay.row.bottom - lay.row.top) as f32;
            let top = lay.row.top as f32;
            if low {
                let d = px(6.0, s) as f32;
                let y = top + ((rowh - d) / 2.0).round();
                fill_round(
                    ctx,
                    rectf(lay.dot_x, y, lay.dot_x + d, y + d),
                    d / 2.0,
                    pal.danger,
                );
            }
            draw_text(
                ctx,
                &label,
                lay.label_x,
                top + ((rowh - label.h) / 2.0).round(),
                pal.text_secondary,
            );
            draw_text(
                ctx,
                &time,
                lay.time.left as f32,
                top + ((rowh - time.h) / 2.0).round(),
                pal.text_primary,
            );
            let icon = px(16.0, s) as f32;
            // 一時停止のボタン (地は透明、ホバーで fill_hover)。止めている間は再開の play を出す。
            let pr = rectf(
                lay.pause.left as f32,
                lay.pause.top as f32,
                lay.pause.right as f32,
                lay.pause.bottom as f32,
            );
            if hover == Some(Hot::Pause) || pressed == Some(Hot::Pause) {
                fill_round(ctx, pr, px(4.0, s) as f32, pal.fill_hover);
            }
            let off = ((pr.right - pr.left - icon) / 2.0).round();
            widgets::draw_icon(
                ctx,
                if paused { "play" } else { "pause" },
                pr.left + off,
                pr.top + off,
                icon,
                pal.text_primary,
            );
            let st = lay.stop;
            let fill = if hover == Some(Hot::Stop) || pressed == Some(Hot::Stop) {
                ui::REC_HOVER
            } else {
                ui::REC
            };
            let sr = rectf(
                st.left as f32,
                st.top as f32,
                st.right as f32,
                st.bottom as f32,
            );
            fill_round(ctx, sr, px(4.0, s) as f32, fill);
            let off = ((sr.right - sr.left - icon) / 2.0).round();
            widgets::draw_icon(ctx, "stop", sr.left + off, sr.top + off, icon, ui::ON_REC);
        });
    });
}

/// バーのツールチップ。残りの時間にホバーしている間は経過を、バーの下 8 に残りの段の中央で出す
/// (上限なしのバーは経過そのものを出しているので出さない)。
fn update_tip() {
    let pal = ui::palette();
    let t = crate::strings();
    with_rec(|r| {
        let s = r.s;
        let lay = layout_now(r.limit, s);
        let (tip, (left, right)) = match r.hover {
            Some(Hot::Time) if r.limit.is_some() => {
                let elapsed = Duration::from_secs(r.elapsed().as_secs());
                (
                    Tooltip::new(t.elapsed, &clock(elapsed), s),
                    (lay.row.left, lay.row.right),
                )
            }
            _ => {
                r.tip.hide();
                return;
            }
        };
        // 上下はバーの外形。
        let target = RECT {
            left: r.bar_rect.left + left,
            top: r.bar_rect.top,
            right: r.bar_rect.left + right,
            bottom: r.bar_rect.bottom,
        };
        tip.show(&mut r.tip, target, r.work, pal, s);
    });
}

/// 録画を止め、動画ピンを出す。
pub fn stop() {
    let Some(mut rec) = REC.with(|r| r.try_borrow_mut().ok().and_then(|mut r| r.take())) else {
        return;
    };
    rec.stop.store(true, Ordering::Relaxed);
    let joined = rec.worker.take().map(|w| {
        w.join()
            .unwrap_or_else(|_| (Err("worker panicked".into()), Vec::new()))
    });
    let (result, pauses) = match joined {
        Some((r, p)) => (Some(r), p),
        None => (None, Vec::new()),
    };
    // 音は取り込みを止めて、コマと同じ時計 (一時停止を詰めた録画の時刻) に並べる。
    // 録画が失敗しても取り込みのスレッドは止める。
    let raw = rec.audio.finish();
    let result = result.map(|r| {
        r.map(|mut done| {
            eprintln!(
                "record: system audio: {} segments, {} pauses",
                raw.segs.len(),
                pauses.len()
            );
            if !raw.segs.is_empty() {
                done.audio = Some(Arc::new(crate::audio::Audio::new(
                    raw,
                    &pauses,
                    done.ts.len(),
                )));
            }
            done
        })
    });
    unsafe {
        let _ = KillTimer(Some(rec.bar.hwnd), TIMER_TICK);
        let _ = DestroyWindow(rec.tip.hwnd);
        let _ = DestroyWindow(rec.bar.hwnd);
        let _ = DestroyWindow(rec.frame);
    }
    match result {
        Some(Ok(done)) if done.store.len() > 0 => {
            eprintln!(
                "record: stop after {:.2} s: {} frames, {:.1} MB spooled (frames and thumbnails)",
                rec.started.elapsed().as_secs_f64(),
                done.store.len(),
                done.store.spool().len() as f64 / 1_048_576.0
            );
            let band = rec.capped.load(Ordering::Relaxed).then(|| {
                Band::result(
                    Kind::Warn,
                    crate::strings().band_record_disk_low,
                    None,
                    None,
                )
            });
            if crate::videopin::create(done, rec.rect, true, false, band).is_err() {
                crate::notify(crate::tray_hwnd(), crate::strings().capture_failed);
            }
        }
        Some(Ok(_)) => eprintln!("record: stop: no frames"),
        Some(Err(e)) => {
            eprintln!("record: failed: {e}");
            crate::notify(crate::tray_hwnd(), crate::strings().capture_failed);
        }
        None => {}
    }
}

/// 刻み `k` (時刻 `t0 + interval * k`) が `now` までに来ていれば、今採るコマの時刻と次の刻みの番号。来ていなければ `None`。
/// 遅れて過ぎた刻みは飛ばし、`now` 以前で一番新しい刻みの時刻を付ける。1 回に 1 コマしか採らないので、
/// 飛ばさないと遅れた分だけコマの時刻が壁時計より短くなり、GIF が速く再生される。飛ばした分は前のコマが長く出る。
fn due_tick(t0: Duration, interval: Duration, k: u32, now: Duration) -> Option<(Duration, u32)> {
    let t = t0 + interval * k;
    if now < t {
        return None;
    }
    let k = k + ((now - t).as_nanos() / interval.as_nanos()) as u32;
    Some((t0 + interval * k, k + 1))
}

/// 録画と HDR 計測に同じ WGC 設定を使う。未対応の設定は読み飛ばす。
pub(crate) fn configure_capture_session(session: &GraphicsCaptureSession, cursor: bool) {
    let _ = session.SetIsCursorCaptureEnabled(cursor);
    // 既定の最小間隔 16 ms だと 144 Hz の画面で 3 リフレッシュに 1 回 (48 fps) しか届かない。0 で毎リフレッシュ届く。
    // 古い OS には無い (Err を捨てる)。
    let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 0 });
    if ApiInformation::IsPropertyPresent(
        h!("Windows.Graphics.Capture.GraphicsCaptureSession"),
        h!("IsBorderRequired"),
    )
    .unwrap_or(false)
    {
        let _ = session.SetIsBorderRequired(false);
    }
}

/// 録画スレッド: 届いたフレームを fps で間引き、矩形を切り出して貯める。止めた時刻を `Recorded.end` に載せ、
/// 最後のフレームの表示時間が止めた時刻まで続くようにする (画面が動かないと WGC はフレームを送らない)。
/// `window` (item と窓) があれば、モニタでなくその窓だけを録る。`crop` の原点は録る物 (窓かモニタ) の左上。
#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_loop(
    monitor: HMONITOR,
    window: Option<(GraphicsCaptureItem, isize)>,
    crop: RECT,
    cursor: bool,
    mut clicks: Option<ClickOpts>,
    fps: u32,
    thumb_size: (u32, u32),
    stop: &AtomicBool,
    paused: &AtomicBool,
    started: Instant,
    min_free: u64,
    capped: &AtomicBool,
    pauses: &mut Vec<(Duration, Duration)>,
) -> windows::core::Result<Recorded> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut d3d = None;
        let mut ctx = None;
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
        let d3d: ID3D11Device = d3d.unwrap();
        let ctx: ID3D11DeviceContext = ctx.unwrap();
        let device: IDirect3DDevice =
            CreateDirect3D11DeviceFromDXGIDevice(&d3d.cast::<IDXGIDevice>()?)?.cast()?;
        let (item, window) = match window {
            Some((item, hwnd)) => (item, Some(hwnd)),
            None => {
                let interop =
                    windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
                (interop.CreateForMonitor(monitor)?, None)
            }
        };
        let size = item.Size()?;
        // HDR のモニタは fp16 で撮り、コマごとに SDR へ変換する (`capture::freeze` と同じ。BGRA8 だと白飛びする)。
        // 変換は GPU (`hdr_gpu::Gpu`) で行い、使えなければ CPU の表引き (`lut`) で行う (t261204-108a)。
        let white = crate::capture::sdr_white(monitor);
        let lut = white.map(crate::capture::sdr_lut);
        let (format, dxgi_format) = if white.is_some() {
            (
                DirectXPixelFormat::R16G16B16A16Float,
                windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT,
            )
        } else {
            (
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            )
        };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, format, 2, size)?;
        let session: GraphicsCaptureSession = pool.CreateCaptureSession(&item)?;
        configure_capture_session(&session, cursor);
        // 切り出しはフレームの大きさに収める。
        let crop = RECT {
            left: crop.left.clamp(0, size.Width),
            top: crop.top.clamp(0, size.Height),
            right: crop.right.clamp(0, size.Width),
            bottom: crop.bottom.clamp(0, size.Height),
        };
        let (w, h) = (
            (crop.right - crop.left).max(1) as u32,
            (crop.bottom - crop.top).max(1) as u32,
        );
        let make_staging = |f| {
            crate::hdr_gpu::texture(
                &d3d,
                (w, h),
                f,
                D3D11_USAGE_STAGING,
                D3D11_BIND_FLAG(0),
                None,
            )
        };
        // HDR は GPU の経路を先に試す。失敗したら最初から CPU の経路 (fp16 の staging と `lut`)。
        let mut gpu = match white {
            Some(_) => {
                // 計測専用の強制の口: 実機で CPU の経路 (戻り先) を確かめる。
                #[cfg(feature = "insight")]
                let forced = std::env::var_os("MANENT_RECORD_HDR_CPU").is_some();
                #[cfg(not(feature = "insight"))]
                let forced = false;
                let g = if forced {
                    Err(windows::core::Error::new(E_FAIL, "MANENT_RECORD_HDR_CPU"))
                } else {
                    crate::hdr_gpu::Gpu::new(&d3d, (w, h))
                };
                g.inspect_err(|e| eprintln!("record: hdr gpu unavailable, using cpu: {e}"))
                    .ok()
            }
            None => None,
        };
        // `record: capture:` の行に出す経路 (`gpu->cpu` は録画の途中で CPU へ移った)。
        let mut path = match (white, &gpu) {
            (None, _) => "sdr",
            (Some(_), Some(_)) => "gpu",
            (Some(_), None) => "cpu",
        };
        // CPU で写す経路 (SDR の BGRA8、HDR の戻り先の fp16) の staging。GPU の経路は `Gpu.staging` を読む。
        let mut staging = match gpu {
            Some(_) => None,
            None => Some(make_staging(dxgi_format)?),
        };
        session.StartCapture()?;

        // キーフレームは 1 秒ごと (シークの復元は最大 1 秒ぶんの差分)。
        let store = FrameStore::new(w, h, fps as usize);
        let n = (w * h * 4) as usize;
        let row = w as usize * 4;
        // コマは 1/fps 秒の刻みで採る (届いた時刻では採らない。遅れた刻みは `due_tick` が飛ばす)。WGC は画面が変わったときだけ送るので、
        // 届いた順に並べるとコマの間隔がばらつく。刻みでは届いている中で一番新しいフレームを写し、
        // 無ければ前のコマを繰り返す。最初の刻みは最初のフレームが届いた時刻。
        let interval = Duration::from_secs(1) / fps;
        let mut first: Option<Duration> = None;
        let mut k = 0u32;
        // これまでに止めていた長さの合計。コマの時刻 (`ts`) は刻みの時刻からこれを引く。
        let mut shift = Duration::ZERO;
        let mut latest = None;
        // コマ落ちの切り分け (`record: capture` の 1 行と insight の `rec_arrive_gap` / `rec_late` / `rec_map`)。
        // arrived: WGC が届けた数。dropped: 読む前に drain で閉じた数 (このスレッドが遅れた証拠)。
        // repeated: 届いていなくて前のコマを繰り返した刻み (WGC が届けなかった証拠)。
        // skipped: 遅れて飛ばした刻み (`due_tick`)。
        // gap: 到着の間隔の最大 (`SystemRelativeTime`)。late: 刻みに対する遅れの最大。
        let (mut arrived, mut dropped, mut repeated, mut skipped) = (0u32, 0u32, 0u32, 0u32);
        let (mut max_gap, mut max_late) = (Duration::ZERO, Duration::ZERO);
        let mut last_arrival: Option<Duration> = None;
        // クリックの強調: 強調を描く前の画面 `clean` を取り込み段が持つ (変換の同じ走査で写す)。
        // 強調は送るバッファへ描く。フレームが届かずに強調だけ変わる刻みは、`clean` を送るバッファへ写してから描く。
        let min_drag = clicks.as_ref().map_or(0, |o| px(4.0, o.s));
        let mut fx = ClickFx::new(buttons_down(), min_drag);
        let mut clean = clicks.is_some().then(|| vec![0u8; n]);
        let bh = crate::clip::band_rows(h as usize);
        let mut drew_prev = false;
        // 2 段: このスレッド (取り込み段) は drain・刻み・変換・強調まで。保存段のスレッド (`store_loop`) が
        // `FrameStore`・時刻・サムネイルを持つ。全画面ぶんのバッファは 3 枚を回す (書き中・保存段へ渡る途中か処理中・
        // `FrameStore` の差分の基準)。空きは保存段から戻る。空きが無い間は待ち、その間の刻みは `due_tick` が飛ばす
        // (コマを貯めて遅れを後へ回さない)。
        let (saved, wall) = std::thread::scope(|sc| -> windows::core::Result<_> {
            let (to_store, ticks) = mpsc::channel::<Tick>();
            let (free_tx, free) = mpsc::channel::<Vec<u8>>();
            for _ in 0..2 {
                let _ = free_tx.send(vec![0u8; n]);
            }
            let saver = sc.spawn(move || {
                store_loop(store, ticks, free_tx, (w, h), thumb_size, min_free, capped)
            });
            let mut spare: Option<Vec<u8>> = None;
            while !stop.load(Ordering::Relaxed) && !capped.load(Ordering::Relaxed) {
                // 古いフレームは閉じて枠を空ける (枠は 2 つ: 持っていると次が届かない)。
                while let Ok(f) = pool.TryGetNextFrame() {
                    arrived += 1;
                    if let Ok(ts) = f.SystemRelativeTime() {
                        let at = Duration::from_nanos(ts.Duration.max(0) as u64 * 100);
                        if let Some(prev) = last_arrival {
                            let gap = at.saturating_sub(prev);
                            max_gap = max_gap.max(gap);
                            crate::insight_sample!("rec_arrive_gap", gap);
                        }
                        last_arrival = Some(at);
                    }
                    if let Some(old) = latest.replace(f) {
                        dropped += 1;
                        let _ = old.Close();
                    }
                }
                // 一時停止中: コマを採らず、届いたフレームは最新の 1 枚だけ持つ (再開の最初のコマを今の画面にする。
                // 画面が動かないと WGC は送らない)。再開したら刻みの基準を止めた長さだけ後ろへずらす (`ts` は止めた間を詰めて続く)。
                if paused.load(Ordering::Relaxed) {
                    let at = Instant::now();
                    while paused.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed) {
                        while let Ok(f) = pool.TryGetNextFrame() {
                            if let Some(old) = latest.replace(f) {
                                let _ = old.Close();
                            }
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let len = at.elapsed();
                    if let Some(t0) = first.as_mut() {
                        *t0 += len;
                    }
                    // 刻みは壁時計で来るので、コマの時刻から止めた長さを引く (止めた間を詰める。t261210-69df まで詰めていなかった)。
                    shift += len;
                    pauses.push((at.duration_since(started), len));
                    last_arrival = None;
                    // 止めている間の押下 (再開のボタンなど) は描かない。
                    fx = ClickFx::new(buttons_down(), min_drag);
                    continue;
                }
                // 空きバッファを刻みの前に持つ。待つ間も上の drain で古いフレームを閉じ続ける。
                if spare.is_none() {
                    crate::insight_scope!("rec_wait");
                    match free.try_recv() {
                        Ok(b) => spare = Some(b),
                        Err(TryRecvError::Empty) => {
                            std::thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        // 保存段が終わった (ディスクの空きの下限、またはパニック)。
                        Err(TryRecvError::Disconnected) => break,
                    }
                }
                let now = started.elapsed();
                // 押下は刻みより細かく見る (刻みの間に押して離したクリックも輪にし、ドラッグの道筋を細かく取る)。
                if let Some(o) = &mut clicks {
                    let p = cursor_pos();
                    let down = buttons_down();
                    let mut blocked = ui::contains(&o.bar, p);
                    if let Some(h) = window.filter(|_| down) {
                        let (h, at) = (
                            HWND(h as _),
                            POINT {
                                x: crop.left,
                                y: crop.top,
                            },
                        );
                        // 窓は録画中に動く。ほかの窓の上の押下は、写っていないので描かない。
                        if let Some((x, y)) = window_origin(h, at) {
                            o.origin = POINT { x, y };
                        }
                        blocked |= GetAncestor(WindowFromPoint(p), GA_ROOT) != h;
                    }
                    fx.poll(
                        down,
                        blocked,
                        POINT {
                            x: p.x - o.origin.x,
                            y: p.y - o.origin.y,
                        },
                        now,
                    );
                }
                if first.is_none() && latest.is_some() {
                    first = Some(now);
                }
                let Some(t0) = first else {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                };
                let due = t0 + interval * k;
                let Some((t, next)) = due_tick(t0, interval, k, now) else {
                    std::thread::sleep((due - now).min(Duration::from_millis(2)));
                    continue;
                };
                skipped += next - k - 1;
                k = next;
                let late = now - due;
                max_late = max_late.max(late);
                crate::insight_sample!("rec_late", late);
                if latest.is_none() {
                    repeated += 1;
                }
                // このコマの画素を書いたバッファ (保存段へ送る)。`None` は前のコマの繰り返し。
                let mut out: Option<Vec<u8>> = None;
                if let Some(frame) = latest.take() {
                    crate::insight_scope!("rec_frame");
                    let texture: ID3D11Texture2D = frame
                        .Surface()?
                        .cast::<IDirect3DDxgiInterfaceAccess>()?
                        .GetInterface()?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut desc);
                    // 窓の録画では、texture は始めた大きさのままで、絵の大きさ (`content`) だけが窓に付いて変わる。
                    let content = frame.ContentSize()?;
                    // 最小化の途中の絵は崩れているので採らない。
                    let iconic = window.is_some_and(|h| IsIconic(HWND(h as _)).as_bool());
                    // モニタの大きさが録画の途中で変わったら、その後は前のコマを繰り返す。
                    if !iconic
                        && desc.Width as i32 == size.Width
                        && desc.Height as i32 == size.Height
                    {
                        // GPU の経路。失敗はこの録画の中で 1 回だけ起き、その後は CPU の経路で録る。
                        let mut failed = None;
                        let mut closed = false;
                        if let Some(g) = &gpu {
                            let off = (crop.left as u32, crop.top as u32);
                            // `frame` を閉じる前に判定する (失敗したらこのコマを CPU の経路で写す)。
                            match g.convert(&d3d, &ctx, &texture, off, white.unwrap_or(1.0)) {
                                Err(e) => failed = Some(e),
                                Ok(_) => {
                                    let _ = frame.Close();
                                    closed = true;
                                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                    let r = {
                                        // staging が 1 枚なので、ここで描画と写しの GPU 完了を待つ。
                                        crate::insight_scope!("rec_map");
                                        ctx.Map(&g.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                                    };
                                    match r {
                                        Ok(()) => {
                                            let mut b = spare.take().expect("刻みの前に持った");
                                            {
                                                crate::insight_scope!("rec_copy");
                                                let src = (
                                                    mapped.pData as usize,
                                                    mapped.RowPitch as usize,
                                                );
                                                convert(
                                                    src,
                                                    &mut b,
                                                    clean.as_deref_mut(),
                                                    row,
                                                    bh,
                                                    None,
                                                );
                                            }
                                            ctx.Unmap(&g.staging, 0);
                                            out = Some(b);
                                        }
                                        // フレームは閉じた。このコマは前のコマの繰り返し。
                                        Err(e) => failed = Some(e),
                                    }
                                }
                            }
                        }
                        if let Some(e) = failed {
                            eprintln!("record: hdr gpu failed, falling back to cpu: {e}");
                            gpu = None;
                            staging = Some(make_staging(dxgi_format)?);
                            path = "gpu->cpu";
                        }
                        if gpu.is_none() && !closed {
                            let staging = staging.as_ref().expect("CPU の経路は staging を持つ");
                            ctx.CopySubresourceRegion(
                                staging,
                                0,
                                0,
                                0,
                                0,
                                &texture,
                                0,
                                Some(&D3D11_BOX {
                                    left: crop.left as u32,
                                    top: crop.top as u32,
                                    front: 0,
                                    right: crop.left as u32 + w,
                                    bottom: crop.top as u32 + h,
                                    back: 1,
                                }),
                            );
                            let _ = frame.Close();
                            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                            {
                                // staging が 1 枚なので、ここで直前のコピーの GPU 完了を待つ。
                                crate::insight_scope!("rec_map");
                                ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                            }
                            let mut b = spare.take().expect("刻みの前に持った");
                            {
                                crate::insight_scope!("rec_copy");
                                let src = (mapped.pData as usize, mapped.RowPitch as usize);
                                convert(src, &mut b, clean.as_deref_mut(), row, bh, lut.as_deref());
                            }
                            ctx.Unmap(staging, 0);
                            out = Some(b);
                        }
                        if window.is_some() {
                            // 縮んだ窓の外には前の絵が残っている。
                            let keep = (
                                (content.Width - crop.left).clamp(0, w as i32) as usize,
                                (content.Height - crop.top).clamp(0, h as i32) as usize,
                            );
                            for b in out.iter_mut().chain(clean.as_mut()) {
                                blacken_outside(b, row, keep);
                            }
                        }
                    } else {
                        let _ = frame.Close();
                    }
                }
                let marks = fx.marks(now);
                let drew = match (&clicks, clean.as_deref()) {
                    (Some(o), Some(c)) if !marks.is_empty() || drew_prev => {
                        crate::insight_scope!("rec_clicks");
                        // フレームが届かない刻みは、強調を描く前の画面から描き直す (前の刻みの強調を消す)。
                        let b = out.get_or_insert_with(|| {
                            let mut b = spare.take().expect("刻みの前に持った");
                            b.par_chunks_mut(bh * row)
                                .zip(c.par_chunks(bh * row))
                                .for_each(|(d, s)| d.copy_from_slice(s));
                            b
                        });
                        let p = cursor_pos();
                        let held = POINT {
                            x: p.x - o.origin.x,
                            y: p.y - o.origin.y,
                        };
                        paint_clicks(b, w, h, &marks, held, o.s);
                        !marks.is_empty()
                    }
                    _ => false,
                };
                drew_prev = drew;
                let t = t.saturating_sub(shift);
                let msg = match out {
                    Some(bgra) => Tick::Frame { t, bgra },
                    None => Tick::Repeat(t),
                };
                // 送れない = 保存段が終わった (ディスクの空きの下限、またはパニック)。
                if to_store.send(msg).is_err() {
                    break;
                }
            }
            if let Some(f) = latest.take() {
                let _ = f.Close();
            }
            // 刻み k 回に対して壁時計が何秒進んだか。遅れた刻みは飛ばすので、nominal は wall から 1 刻み以上ずれない。
            let wall = first.map_or(Duration::ZERO, |t0| started.elapsed() - t0);
            drop(to_store);
            let saved = saver.join().expect("録画の保存段がパニックした");
            Ok((saved, wall))
        })?;
        let (store, ts, thumbs) = saved;
        eprintln!(
            "record: capture: {} ticks over {:.2} s wall ({:.2} s nominal, {:.2} s stamped), {arrived} arrived, {dropped} dropped in drain, {repeated} repeated, {skipped} skipped, max gap {:.1} ms, max late {:.1} ms, size {w}x{h}, path {path}",
            ts.len(),
            wall.as_secs_f64(),
            (interval * k).as_secs_f64(),
            ts.last()
                .zip(ts.first())
                .map_or(0.0, |(l, f)| (*l - *f).as_secs_f64()),
            max_gap.as_secs_f64() * 1000.0,
            max_late.as_secs_f64() * 1000.0,
        );
        if capped.load(Ordering::Relaxed) {
            eprintln!(
                "record: capture: disk free under {} MB, {:.1} MB spooled ({:.1} MB logical incl. reference frame)",
                min_free >> 20,
                store.spool().len() as f64 / 1_048_576.0,
                store.bytes() as f64 / 1_048_576.0
            );
        }
        // 最後のコマも 1 刻みぶん出す (遅れて刻みを飛ばさなければ、どのコマも同じ長さ)。
        let end = ts.last().map_or(Duration::ZERO, |&last| last + interval);
        let _ = session.Close();
        let _ = pool.Close();
        debug_assert!(
            store.len() == ts.len()
                && thumbs.len() == ts.len()
                && ts.windows(2).all(|p| p[0] < p[1]),
            "record: frames, times and thumbs must pair up"
        );
        Ok(Recorded {
            store,
            ts,
            end,
            thumbs,
            thumb_size,
            audio: None,
        })
    }
}

/// 取り込み段から保存段へのコマ。
enum Tick {
    /// 画素つきのコマ (全画面ぶんのバッファ。保存段が `FrameStore` の基準と入れ替え、古い基準を空きとして返す)。
    Frame { t: Duration, bgra: Vec<u8> },
    /// 前のコマの繰り返し (新しいフレームが届かず、強調も描かず、前の刻みでも描いていない)。
    Repeat(Duration),
}

/// 録画の保存段: コマを `FrameStore` に貯め、時刻とサムネイルを並べる。空いたバッファを `free` で取り込み段へ返す。
/// 送り口が閉じたら (取り込み段が止まった) 残りを処理して返す。一時ファイルの置き場の空きが `min_free` を切ったら旗を立てて先に終わる。
fn store_loop(
    mut store: FrameStore,
    ticks: mpsc::Receiver<Tick>,
    free: mpsc::Sender<Vec<u8>>,
    (w, h): (u32, u32),
    thumb_size: (u32, u32),
    min_free: u64,
    capped: &AtomicBool,
) -> (FrameStore, Vec<Duration>, Thumbs) {
    let (mut ts, mut thumbs) = (Vec::new(), Thumbs::new(store.spool().clone(), thumb_size));
    for tick in ticks {
        let t = match tick {
            Tick::Frame { t, bgra } => {
                // 画素が来たコマ (新しいフレームか強調の変化) はサムネイルを作り直す。
                {
                    crate::insight_scope!("rec_thumb");
                    thumbs.push(&thumbnail(&bgra, w, h, thumb_size));
                }
                crate::insight_scope!("rec_store_push");
                let _ = free.send(store.push_owned(bgra, t));
                t
            }
            Tick::Repeat(t) => {
                crate::insight_scope!("rec_store_push");
                store.push_repeat(t);
                // 前の絵を指す (書き足さない)。最初のコマは必ず画素つき (最初の刻みはフレームが届いた時刻)。
                // 大きさが変わった録画だけ、ここで空になりうる (黒の 1 枚)。
                thumbs.push_repeat();
                t
            }
        };
        ts.push(t);
        // ディスクの空き: 押し込んだ後に見るので、止めても必ず 1 コマは残る。読めなければ止めない。
        if crate::spool::free_bytes().is_some_and(|f| f < min_free) {
            capped.store(true, Ordering::Relaxed);
            break;
        }
    }
    (store, ts, thumbs)
}

/// 1 行 `row` バイトの BGRA で、左上の `w`×`h` の外を不透明な黒にする。
fn blacken_outside(buf: &mut [u8], row: usize, (w, h): (usize, usize)) {
    for (y, line) in buf.chunks_exact_mut(row).enumerate() {
        let from = if y < h { w * 4 } else { 0 };
        for p in line[from..].chunks_exact_mut(4) {
            p.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
}

/// HDR (fp16) または BGRA8 のマップ済みの切り出し `src` (先頭の番地, 行の間隔) を BGRA8 で `dst` へ書く。
/// `also` があれば同じ帯をそこへも写す (クリックの強調を描く前の画面)。行の帯ごとに並列 (HDR の変換は 1 スレッドで 1 コマ 20 ms を超えた)。
/// デスクトップの α は不定のことがある。不透明にそろえる。
fn convert(
    (src, pitch): (usize, usize),
    dst: &mut [u8],
    also: Option<&mut [u8]>,
    row: usize,
    bh: usize,
    lut: Option<&[u8]>,
) {
    let conv = |k: usize, band: &mut [u8]| {
        for (i, dst) in band.chunks_exact_mut(row).enumerate() {
            let at = (src + (k * bh + i) * pitch) as *const u8;
            // SAFETY: `src` は Map した切り出しで、行 `k * bh + i` は高さの内 (`dst` が切り出しと同じ大きさ)。
            unsafe {
                match lut {
                    None => {
                        dst.copy_from_slice(std::slice::from_raw_parts(at, row));
                        dst.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                    }
                    // fp16 の RGBA → BGRA8。
                    Some(lut) => {
                        let src = std::slice::from_raw_parts(at as *const u16, row);
                        crate::capture::hdr_to_sdr_row(src, dst, lut);
                    }
                }
            }
        }
    };
    match also {
        None => dst
            .par_chunks_mut(bh * row)
            .enumerate()
            .for_each(|(k, b)| conv(k, b)),
        Some(also) => dst
            .par_chunks_mut(bh * row)
            .zip(also.par_chunks_mut(bh * row))
            .enumerate()
            .for_each(|(k, (b, a))| {
                conv(k, b);
                a.copy_from_slice(b);
            }),
    }
}

/// クリックの強調の設定 (録画スレッドへ渡す)。
pub(crate) struct ClickOpts {
    /// 録画する矩形の左上 (仮想画面の物理 px)。カーソルの位置をコマの座標へ直す。
    pub(crate) origin: POINT,
    /// 録画バーの外形。バーの上の押下 (一時停止・停止) は描かない。
    pub(crate) bar: RECT,
    pub(crate) s: f32,
}

/// 押した位置の輪が広がって消えるまでの長さ。
const RING_LIFE: Duration = Duration::from_millis(450);
/// 強調の色 (B, G, R)。明るい黄色: 明暗どちらの地でも、録画枠の赤とも見分けられる。
const CLICK_COLOR: [u8; 3] = [0x1E, 0xC8, 0xFF];

/// 左右どちらかのボタンが押されている (左右を入れ替えた設定でも、物理のボタンで見る)。
fn buttons_down() -> bool {
    unsafe {
        [VK_LBUTTON, VK_RBUTTON]
            .iter()
            .any(|vk| GetAsyncKeyState(i32::from(vk.0)) as u16 & 0x8000 != 0)
    }
}

fn cursor_pos() -> POINT {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    p
}

/// ドラッグの線が、離してから消えるまでの長さ。
const TRAIL_LIFE: Duration = Duration::from_millis(600);

/// クリックの押下の記録。録画スレッドが押下の状態を何度も読み (`poll`)、刻みごとに描くものを取る (`marks`)。
struct ClickFx {
    down: bool,
    /// 押下を見てから離すまでの間。録画の前から押していたボタンは数えない。
    held: bool,
    /// 押した位置 (コマの座標) と時刻。
    rings: Vec<(POINT, Duration)>,
    /// 押している間のカーソルの道筋 (押した位置から)。
    path: Vec<POINT>,
    /// 離したドラッグの道筋と、離した時刻 (`TRAIL_LIFE` で消える)。
    trails: Vec<(Vec<POINT>, Duration)>,
    /// 押した位置からこの px より離れたらドラッグ (線を描く)。手ぶれのクリックは線にしない。
    min_drag: i32,
}

/// 1 コマに描くもの。`rings` は (位置, 広がりの進み 0..1)。`held` は押している間の円 (カーソルの下)。
/// `trails` はドラッグの道筋と濃さ (1 は押している間、離した後は 1 → 0)。
#[derive(Debug, PartialEq)]
struct Marks {
    rings: Vec<(POINT, f32)>,
    held: bool,
    trails: Vec<(Vec<POINT>, f32)>,
}

impl Marks {
    fn is_empty(&self) -> bool {
        self.rings.is_empty() && !self.held && self.trails.is_empty()
    }
}

impl ClickFx {
    /// `down` は今の押下の状態。押したままのボタンは、離して押し直すまで描かない。
    fn new(down: bool, min_drag: i32) -> Self {
        Self {
            down,
            held: false,
            rings: Vec::new(),
            path: Vec::new(),
            trails: Vec::new(),
            min_drag,
        }
    }

    /// `blocked` なら、ここで始まる押下は描かない (録画バーの上、録っていない窓の上)。押している途中のドラッグは続ける。
    fn poll(&mut self, down: bool, blocked: bool, at: POINT, now: Duration) {
        if down && !self.down && !blocked {
            self.rings.push((at, now));
            self.held = true;
            self.path = vec![at];
        }
        if self.held {
            if down {
                // 道筋は 2 px 以上動いたら足す (2 ms ごとに読むので、止まっている間の点を貯めない)。
                let last = *self.path.last().expect("path starts at the press");
                if (at.x - last.x).abs().max((at.y - last.y).abs()) >= 2 {
                    self.path.push(at);
                }
            } else {
                self.held = false;
                let path = std::mem::take(&mut self.path);
                if self.dragged(&path) {
                    self.trails.push((path, now));
                }
            }
        }
        self.down = down;
    }

    fn dragged(&self, path: &[POINT]) -> bool {
        let o = path[0];
        path.iter()
            .any(|p| (p.x - o.x).abs().max((p.y - o.y).abs()) > self.min_drag)
    }

    /// 時刻 `now` のコマに描くもの。消えた輪と線はここで捨てる。
    fn marks(&mut self, now: Duration) -> Marks {
        let k = |at: Duration, life: Duration| {
            now.saturating_sub(at).as_secs_f32() / life.as_secs_f32()
        };
        self.rings
            .retain(|&(_, at)| now.saturating_sub(at) < RING_LIFE);
        self.trails
            .retain(|(_, at)| now.saturating_sub(*at) < TRAIL_LIFE);
        let mut trails: Vec<_> = self
            .trails
            .iter()
            .map(|(path, at)| (path.clone(), 1.0 - k(*at, TRAIL_LIFE)))
            .collect();
        if self.held && self.dragged(&self.path) {
            trails.push((self.path.clone(), 1.0));
        }
        Marks {
            rings: self
                .rings
                .iter()
                .map(|&(p, at)| (p, k(at, RING_LIFE)))
                .collect(),
            held: self.held,
            trails,
        }
    }
}

/// クリックの強調を BGRA のコマに重ねる。輪は半径 10 → 30 へ広がりながら薄れ、押している間は半径 12 の円。
/// ドラッグは道筋に太さ 4 の線 (線の上に輪と円を重ねる)。
fn paint_clicks(buf: &mut [u8], w: u32, h: u32, marks: &Marks, cursor: POINT, s: f32) {
    for (path, k) in &marks.trails {
        blend_path(buf, w, h, &smooth_path(path), 2.0 * s, 0.7 * k);
    }
    if marks.held {
        let r = 12.0 * s;
        blend_circle(buf, w, h, cursor, r, 0.45, |d| r - d + 0.5);
    }
    for &(p, k) in &marks.rings {
        // 早く広がり、ゆっくり止まる (ease-out)。
        let e = 1.0 - (1.0 - k) * (1.0 - k);
        let r = (10.0 + 20.0 * e) * s;
        let half = 1.5 * s;
        blend_circle(buf, w, h, p, r + half, 0.9 * (1.0 - k), |d| {
            half - (d - r).abs() + 0.5
        });
    }
}

/// ドラッグの道筋を、画素の中心の座標で角を丸めた折れ線にする (Chaikin の角削りを 3 回)。
/// 読んだ点は整数の px なので、そのままだと斜めの線が階段に、速い動きが角張った折れ線になる。端の 2 点は動かさない。
fn smooth_path(path: &[POINT]) -> Vec<(f32, f32)> {
    let mut p: Vec<(f32, f32)> = path
        .iter()
        .map(|q| (q.x as f32 + 0.5, q.y as f32 + 0.5))
        .collect();
    for _ in 0..3 {
        if p.len() < 3 {
            break;
        }
        let lerp =
            |a: (f32, f32), b: (f32, f32), t: f32| (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        let mut n = Vec::with_capacity(p.len() * 2);
        n.push(p[0]);
        for s in p.windows(2) {
            n.push(lerp(s[0], s[1], 0.25));
            n.push(lerp(s[0], s[1], 0.75));
        }
        n.push(p[p.len() - 1]);
        p = n;
    }
    p
}

/// 折れ線 `path` (画素の座標、画素の中心は +0.5) を半幅 `half` で混ぜる。線分ごとの被覆を 1 枚のマスクに
/// 最大で集めてから 1 回だけ混ぜる (線分ごとに混ぜると、継ぎ目が二重に濃くなる)。
fn blend_path(buf: &mut [u8], w: u32, h: u32, path: &[(f32, f32)], half: f32, alpha: f32) {
    let ext = half + 1.0;
    let Some(&first) = path.first() else {
        return;
    };
    let (lo, hi) = path.iter().fold((first, first), |(lo, hi), &(x, y)| {
        ((lo.0.min(x), lo.1.min(y)), (hi.0.max(x), hi.1.max(y)))
    });
    let x0 = ((lo.0 - ext).floor() as i32).max(0);
    let y0 = ((lo.1 - ext).floor() as i32).max(0);
    let x1 = ((hi.0 + ext).ceil() as i32 + 1).min(w as i32);
    let y1 = ((hi.1 + ext).ceil() as i32 + 1).min(h as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let mw = (x1 - x0) as usize;
    let mut mask = vec![0f32; mw * (y1 - y0) as usize];
    for seg in path.windows(2) {
        let ((ax, ay), (bx, by)) = (seg[0], seg[1]);
        let (dx, dy) = (bx - ax, by - ay);
        let len2 = (dx * dx + dy * dy).max(f32::EPSILON);
        let sx0 = ((ax.min(bx) - ext).floor() as i32).max(x0);
        let sx1 = ((ax.max(bx) + ext).ceil() as i32 + 1).min(x1);
        let sy0 = ((ay.min(by) - ext).floor() as i32).max(y0);
        let sy1 = ((ay.max(by) + ext).ceil() as i32 + 1).min(y1);
        for y in sy0..sy1 {
            for x in sx0..sx1 {
                let (qx, qy) = (x as f32 + 0.5 - ax, y as f32 + 0.5 - ay);
                let t = ((qx * dx + qy * dy) / len2).clamp(0.0, 1.0);
                let d = ((qx - t * dx).powi(2) + (qy - t * dy).powi(2)).sqrt();
                let c = (half - d + 0.5).clamp(0.0, 1.0);
                let m = &mut mask[(y - y0) as usize * mw + (x - x0) as usize];
                *m = m.max(c);
            }
        }
    }
    for y in y0..y1 {
        for x in x0..x1 {
            let a = mask[(y - y0) as usize * mw + (x - x0) as usize] * alpha;
            if a > 0.0 {
                blend_px(buf, w, x, y, a);
            }
        }
    }
}

fn blend_px(buf: &mut [u8], w: u32, x: i32, y: i32, a: f32) {
    let at = ((y as u32 * w + x as u32) * 4) as usize;
    for (ch, &col) in buf[at..at + 3].iter_mut().zip(&CLICK_COLOR) {
        *ch = (f32::from(*ch) * (1.0 - a) + f32::from(col) * a).round() as u8;
    }
}

/// 中心 `c`・外径 `r` の範囲の画素に、中心からの距離 d の被覆 `cover(d)` (0..1 に切る) × `alpha` で色を混ぜる。
#[allow(clippy::too_many_arguments)]
fn blend_circle(
    buf: &mut [u8],
    w: u32,
    h: u32,
    c: POINT,
    r: f32,
    alpha: f32,
    cover: impl Fn(f32) -> f32,
) {
    let (cx, cy) = (c.x as f32 + 0.5, c.y as f32 + 0.5);
    let ext = r.ceil() as i32 + 1;
    let (x0, x1) = ((c.x - ext).max(0), (c.x + ext + 1).min(w as i32));
    let (y0, y1) = ((c.y - ext).max(0), (c.y + ext + 1).min(h as i32));
    for y in y0..y1 {
        for x in x0..x1 {
            let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
            let a = cover(d).clamp(0.0, 1.0) * alpha;
            if a > 0.0 {
                blend_px(buf, w, x, y, a);
            }
        }
    }
}

/// サムネイル: 枠いっぱいに覆う大きさに縮め、中央を切り出す。
/// 1 画素ごとに元の範囲から最大 4 × 4 点を拾って平均する (ニアレストだと細部がつぶれる)。
/// ponytail: 4 × 4 で頭打ち。1/16 より縮むと間引きが残る。録画の毎コマで呼ぶので全画素の平均はしない。
pub(crate) fn thumbnail(bgra: &[u8], w: u32, h: u32, (tw, th): (u32, u32)) -> Vec<u8> {
    let k = (tw as f32 / w as f32).max(th as f32 / h as f32);
    let (ox, oy) = (
        (w as f32 * k - tw as f32) / 2.0,
        (h as f32 * k - th as f32) / 2.0,
    );
    let n = ((1.0 / k).ceil() as u32).clamp(1, 4);
    let mut out = Vec::with_capacity((tw * th * 4) as usize);
    for y in 0..th {
        for x in 0..tw {
            let mut acc = [0u32; 4];
            for j in 0..n {
                let sy = (((y as f32 + (j as f32 + 0.5) / n as f32 + oy) / k) as u32).min(h - 1);
                for i in 0..n {
                    let sx =
                        (((x as f32 + (i as f32 + 0.5) / n as f32 + ox) / k) as u32).min(w - 1);
                    let at = ((sy * w + sx) * 4) as usize;
                    for c in 0..4 {
                        acc[c] += u32::from(bgra[at + c]);
                    }
                }
            }
            out.extend(acc.map(|v| (v / (n * n)) as u8));
        }
    }
    out
}

fn hit(p: POINT) -> Option<Hot> {
    with_rec(|r| {
        let lay = layout_now(r.limit, r.s);
        let inside = |q: RECT| ui::contains(&q, p);
        if inside(lay.stop) {
            Some(Hot::Stop)
        } else if inside(lay.pause) {
            Some(Hot::Pause)
        } else if inside(lay.time) {
            Some(Hot::Time)
        } else {
            None
        }
    })
    .flatten()
}

unsafe extern "system" fn frame_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_PAINT => {
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn bar_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let is_bar = with_rec(|r| r.bar.hwnd == hwnd).unwrap_or(false);
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            unsafe {
                SetCursor(LoadCursorW(None, IDC_ARROW).ok());
            }
            LRESULT(1)
        }
        WM_TIMER if is_bar && wparam.0 == TIMER_TICK => {
            let (over, capped) = with_rec(|r| {
                (
                    r.limit.is_some_and(|l| r.elapsed() >= l),
                    r.capped.load(Ordering::Relaxed),
                )
            })
            .unwrap_or((false, false));
            if over || capped {
                eprintln!(
                    "record: {}",
                    if capped {
                        "disk free space low"
                    } else {
                        "limit reached"
                    }
                );
                stop();
            } else {
                paint_bar();
                update_tip();
            }
            LRESULT(0)
        }
        WM_TIMER if is_bar && wparam.0 == TIMER_FOLLOW => {
            with_rec(Rec::follow_window);
            LRESULT(0)
        }
        WM_MOUSEMOVE if is_bar => {
            let h = hit(lparam_point(lparam));
            let changed = with_rec(|r| std::mem::replace(&mut r.hover, h) != h).unwrap_or(false);
            track_leave(hwnd);
            if changed {
                paint_bar();
                update_tip();
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE if is_bar => {
            with_rec(|r| r.hover = None);
            paint_bar();
            update_tip();
            LRESULT(0)
        }
        WM_LBUTTONDOWN if is_bar => {
            let h = hit(lparam_point(lparam));
            if matches!(h, Some(Hot::Stop | Hot::Pause)) {
                with_rec(|r| r.pressed = h);
                unsafe {
                    SetCapture(hwnd);
                }
                paint_bar();
            }
            LRESULT(0)
        }
        WM_LBUTTONUP if is_bar => {
            let pressed = with_rec(|r| r.pressed.take()).flatten();
            unsafe {
                let _ = ReleaseCapture();
            }
            let h = hit(lparam_point(lparam));
            if pressed == Some(Hot::Stop) && h == pressed {
                eprintln!("record: stop button");
                stop();
            } else {
                if pressed == Some(Hot::Pause) && h == pressed {
                    with_rec(Rec::toggle_pause);
                }
                paint_bar();
                update_tip();
            }
            LRESULT(0)
        }
        WM_PAINT => {
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_tick_keeps_frame_times_on_the_wall_clock() {
        let ms = Duration::from_millis;
        let (t0, iv) = (ms(100), ms(30));
        let rows = [
            // (k, now, 期待)
            (0, ms(99), None),
            (0, ms(100), Some((ms(100), 1))),
            (2, ms(165), Some((ms(160), 3))),
            // 2 刻み半遅れた: 2 つ飛ばして 220 ms の刻みを付ける。
            (2, ms(235), Some((ms(220), 5))),
        ];
        for (k, now, want) in rows {
            assert_eq!(due_tick(t0, iv, k, now), want, "k {k} now {now:?}");
        }
        // 1 コマに 2.2 刻みかかる録画スレッド: コマの時刻は壁時計から 1 刻み以上遅れない (倍速にならない)。
        let (mut k, mut now, mut last) = (0, t0, Duration::ZERO);
        for _ in 0..100 {
            let (t, next) = due_tick(t0, iv, k, now).unwrap();
            assert!(t > last || k == 0);
            (k, last) = (next, t);
            now += ms(66);
        }
        assert!(now - last <= iv + ms(66), "{last:?} vs {now:?}");
    }

    #[test]
    fn blacken_outside_keeps_only_the_top_left() {
        let mut b = vec![9u8; 3 * 2 * 4];
        blacken_outside(&mut b, 12, (2, 1));
        let (keep, black) = ([9u8; 4], [0u8, 0, 0, 255]);
        assert_eq!(b, [keep, keep, black, black, black, black].concat());
    }

    #[test]
    fn click_marks() {
        let ms = Duration::from_millis;
        let p = POINT { x: 5, y: 7 };
        // 録画の前から押していたボタンは描かない (範囲選択のドラッグの名残など)。
        let mut fx = ClickFx::new(true, 4);
        fx.poll(true, false, p, ms(0));
        assert!(fx.marks(ms(10)).is_empty());
        // 刻みの間に押して離したクリックも、次の刻みで輪になる。押している間の円も線も出ない。
        fx.poll(false, false, p, ms(20));
        fx.poll(true, false, p, ms(30));
        fx.poll(false, false, p, ms(35));
        let m = fx.marks(ms(30) + RING_LIFE / 2);
        assert_eq!(m.rings, vec![(p, 0.5)]);
        assert!(!m.held && m.trails.is_empty());
        // 輪は RING_LIFE で消える。
        assert!(fx.marks(ms(30) + RING_LIFE).is_empty());
        // 押している間は円が出る。min_drag 以内の手ぶれは線にしない。
        fx.poll(true, false, p, ms(1000));
        fx.poll(true, false, POINT { x: 9, y: 7 }, ms(1002));
        let m = fx.marks(ms(1003));
        assert!(m.held && m.trails.is_empty());
        fx.poll(false, false, p, ms(1004));
        assert!(fx.marks(ms(1005)).trails.is_empty());
        // 録画バーの上で始まる押下は描かない。
        fx.poll(true, true, p, ms(2000));
        assert!(fx.marks(ms(2001)).is_empty());
        fx.poll(false, false, p, ms(2001));
    }

    #[test]
    fn drag_trail() {
        let ms = Duration::from_millis;
        let pt = |x| POINT { x, y: 0 };
        let mut fx = ClickFx::new(false, 4);
        fx.poll(true, false, pt(0), ms(0));
        // 押している間は、道筋を濃さ 1 で描く。2 px 未満の動きは点を足さない。
        for (x, t) in [(1, 2), (3, 4), (10, 6)] {
            fx.poll(true, false, pt(x), ms(t));
        }
        assert_eq!(
            fx.marks(ms(8)).trails,
            vec![(vec![pt(0), pt(3), pt(10)], 1.0)]
        );
        // 離した後は TRAIL_LIFE で薄れて消える。
        fx.poll(false, false, pt(10), ms(10));
        let m = fx.marks(ms(10) + TRAIL_LIFE / 2);
        assert_eq!(m.trails, vec![(vec![pt(0), pt(3), pt(10)], 0.5)]);
        assert!(fx.marks(ms(10) + TRAIL_LIFE).is_empty());
    }

    /// 道筋の角は丸めて描く (角の画素を通らない)。端の 2 点は押した位置と今の位置のまま。
    #[test]
    fn smooth_trail_cuts_corners() {
        let pt = |x, y| POINT { x, y };
        let s = smooth_path(&[pt(0, 0), pt(10, 0), pt(10, 10)]);
        assert_eq!((s[0], s[s.len() - 1]), ((0.5, 0.5), (10.5, 10.5)));
        let near = s
            .iter()
            .map(|&(x, y)| ((x - 10.5).powi(2) + (y - 0.5).powi(2)).sqrt())
            .fold(f32::MAX, f32::min);
        assert!(near > 1.0, "corner kept: {near}");
        // 2 点の線は丸める角が無いので、そのまま。
        assert_eq!(
            smooth_path(&[pt(0, 0), pt(4, 4)]),
            vec![(0.5, 0.5), (4.5, 4.5)]
        );
    }

    #[test]
    fn bar_dimensions() {
        // 4 + (8 + 6 + 6 + 「残り」24 + 6 + 「0:48」26 + 8) + 2 + 一時停止 32 + 2 + 停止 32 + 4。
        let lay = bar_layout(24.0, 26.0, 1.0);
        assert_eq!(lay.w, 160);
        assert_eq!((lay.pause.left, lay.pause.right), (90, 122));
        assert_eq!((lay.stop.left, lay.stop.right), (124, 156));
        assert_eq!((lay.pause.top, lay.pause.bottom), (4, 36));
        assert_eq!(lay.stop.bottom - lay.stop.top, 32);
        // 置き方: 下 8 → 上 8 → 矩形の内側の右下 8。
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let rect = RECT {
            left: 100,
            top: 100,
            right: 500,
            bottom: 400,
        };
        let outer = ui::inflate(rect, 4);
        assert_eq!(
            place_bar(outer, rect, 126, 40, 8, work),
            POINT { x: 378, y: 412 }
        );
        let tall = RECT {
            left: 100,
            top: 100,
            right: 500,
            bottom: 1020,
        };
        assert_eq!(
            place_bar(ui::inflate(tall, 4), tall, 126, 40, 8, work).y,
            100 - 4 - 8 - 40
        );
        let full = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(
            place_bar(ui::inflate(full, 4), full, 126, 40, 8, work),
            POINT {
                x: 1920 - 8 - 126,
                y: 1040 - 8 - 40
            }
        );
    }
}
