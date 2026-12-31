// debug ビルドはコンソールを残し、stderr のログを見えるようにする。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// MCP のツールの表 (`mcp::tools` の `json!`) が既定の 128 を超える。
#![recursion_limit = "256"]

mod annot;
mod annot_cursor;
mod annot_edit;
mod audio;
mod audio_out;
mod capture;
mod clip;
mod countdown;
mod export;
mod hdr_gpu;
mod hotkey;
mod i18n;
#[cfg(feature = "insight")]
mod insight;
mod jumplist;
mod layout;
mod mark;
mod mcp;
mod mf;
mod mp4;
mod ocr;
mod open;
mod overlay;
mod pin;
#[cfg(debug_assertions)]
mod probe;
mod record;
mod settings;
mod setwin;
mod spool;
mod timeline;
mod traymenu;
mod ui;
mod uia;
mod update;
mod video;
mod video_open;
mod videopin;

/// 囲んだブロックの時間を `name` で測る (`--insight` の実行だけ)。`insight` feature が無ければ何も残さない。
/// ブロックの先頭に置く。ブロックの終わりで計測が終わる。
#[cfg(feature = "insight")]
macro_rules! insight_scope {
    ($name:literal) => {
        let _insight_scope = crate::insight::Scope::new($name);
    };
}

#[cfg(not(feature = "insight"))]
macro_rules! insight_scope {
    ($name:literal) => {};
}
pub(crate) use insight_scope;

/// 自分で測った `Duration` を `name` の区間に足す (`--insight` の実行だけ)。
#[cfg(feature = "insight")]
macro_rules! insight_sample {
    ($name:literal, $elapsed:expr) => {
        crate::insight::add($name, $elapsed);
    };
}

#[cfg(not(feature = "insight"))]
macro_rules! insight_sample {
    ($name:literal, $elapsed:expr) => {
        let _ = &$elapsed;
    };
}
pub(crate) use insight_sample;

use std::cell::RefCell;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};

use windows::ApplicationModel::Activation::ActivationKind;
use windows::ApplicationModel::{AppInstance, StartupTask, StartupTaskState};
use windows::Win32::Foundation::{
    E_FAIL, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, GetLastError,
    HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::Graphics::Imaging::{CLSID_WICImagingFactory, IWICImagingFactory};
use windows::Win32::Storage::Packaging::Appx::{
    GetCurrentPackageFamilyName, GetCurrentPackageFullName,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoCreateInstance,
    CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Recovery::{
    RESTART_NO_CRASH, RESTART_NO_HANG, RESTART_NO_REBOOT, RegisterApplicationRestart,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegDeleteTreeW,
    RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{AttachThreadInput, CreateMutexW, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    GetSystemMetricsForDpi, GetThreadDpiAwarenessContext, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
    VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    ASSOCF_IS_PROTOCOL, ASSOCSTR_APPID, ASSOCSTR_PROGID, AssocQueryStringW, NIF_GUID, NIF_ICON,
    NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HSTRING, PCWSTR, w};

/// 製品名。%APPDATA% のフォルダ・mutex・Run キーの値名・トレイの表示名はここから作る。
/// exe 名だけは Cargo.toml の `name` が決める。
pub const PRODUCT_NAME: &str = "Manent";

const WM_TRAY: u32 = WM_APP + 1;
/// LL フックからの投函。wparam は `ACTIONS` の添字。
const WM_TAKEOVER: u32 = WM_APP + 2;
/// UIA のスレッドからの答え。lparam は `uia::Answer` の箱 (`uia::take`)。
pub const WM_UIA: u32 = WM_APP + 3;
/// ホットキー記録中の LL フックが飲んだキー。設定窓へ送る。wparam は VK、lparam は押し下げなら 1。
pub const WM_REC_KEY: u32 = WM_APP + 4;
/// 更新の確認のスレッドからの知らせ。lparam は `update::Msg` の箱 (`update::take`)。
pub const WM_UPDATE: u32 = WM_APP + 5;
/// GIF の展開のスレッドからの結果。lparam は `GifOpened` の箱 (`on_gif_opened`)。
const WM_GIF_OPENED: u32 = WM_APP + 6;
/// 静止画 worker の結果が共有スロットに届いた。メッセージにポインターは載せない。
const WM_STILL_OPENED: u32 = WM_APP + 7;
const WM_EXPORT_DONE: u32 = WM_APP + 8;
/// MCP の要求を UI スレッドで実行する (`mcp::on_message`、`PostMessageW` で渡す)。lparam は箱に入れた `mcp` の呼び出しで、受け手が引き取る。
pub const WM_MCP: u32 = WM_APP + 9;
/// 文字の読み取りが終わった (LPARAM は `pin::TextRead` の Box)。
pub const WM_TEXT_READ: u32 = WM_APP + 10;
/// ピンを選んでいる間に左ボタンを押した (`pin::watch_clicks` の LL フックからの投函)。
pub const WM_CLICK: u32 = WM_APP + 11;
/// 更新の確認。起動の少し後に 1 回 (サインイン直後はネットワークがまだ繋がっていないことがある)、以後 24 時間ごと。
const TIMER_UPDATE: usize = 3;
const UPDATE_FIRST_MS: u32 = 15_000;
const UPDATE_EVERY_MS: u32 = 24 * 60 * 60 * 1000;
/// 録画中に見つけた更新の通知を、録画が止まるまで待つ間隔。
const TIMER_UPDATE_NOTICE: usize = 8;
const UPDATE_NOTICE_POLL_MS: u32 = 1000;
/// トレイの左クリックから静止画キャプチャまでのタイマー。
const TIMER_TRAY_CLICK: usize = 1;
const TRAY_CLICK_DELAY_MS: u32 = 150;
/// バルーンをクリックした時刻。Store 版は通知のクリックで引数なしの 2 本目も起こす (2026-11-29 実測)。
/// その静止画の頼みを、この時刻から `BALLOON_RELAUNCH_MS` の間は捨てる。
static BALLOON_CLICKED: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const BALLOON_RELAUNCH_MS: u128 = 3000;
/// いま出しているバルーンのクリックで開くページ (ストア版の更新の通知)。None なら設定窓を開く。
static BALLOON_PAGE: Mutex<Option<String>> = Mutex::new(None);
/// 1 本目が自動起動で起きた時刻。再起動の直後は自動起動とは別に引数なしの 2 本目が来ることがある
/// (2026-12-14、Store 版で再起動のあとキャプチャが始まった)。その静止画の頼みを `STARTUP_RELAUNCH_MS` の間は捨てる。
/// 手で起こした 1 本目では記録しない (直後のタスクバーのクリックを捨てないため)。
static STARTED: OnceLock<std::time::Instant> = OnceLock::new();
/// GitHub 版の Run キーの値と、ストアの更新の後の再起動に付ける引数。手で起こした起動と見分ける。
const AUTOSTART_ARG: &str = "--autostart";
const STARTUP_RELAUNCH_MS: u128 = 30_000;
/// ms-screenclip で起こされたら、PrintScreen が離されるまでこの間隔で待ってから撮る。
const TIMER_CLIP: usize = 2;
const CLIP_POLL_MS: u32 = 10;
/// 待つのはここまで (押しっぱなしでも撮る)。
const CLIP_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(1);
static CLIP_T0: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// ジャンプリストの動画キャプチャ・設定・ファイルを開く。静止画は `TIMER_TRAY_CLICK` を使う。
/// どれもジャンプリストのメニューが消えてから (`TRAY_CLICK_DELAY_MS`)。凍結すると写る。
const TIMER_JUMP_VIDEO: usize = 4;
const TIMER_JUMP_SETTINGS: usize = 5;
const TIMER_JUMP_OPEN: usize = 6;
const TIMER_JUMP_PASTE: usize = 7;

/// ms-screenclip の起動を受けた。押したキーが離れる前に範囲選択が前面を取ると、前面のアプリ
/// (FF14 のスクショ) は離しを受け取れず、次の押下を取りこぼす (2026-11-08 RTX 4070 の机)。離されてから撮る。
/// ponytail: 見るのは PrintScreen だけ。Win+Shift+S は S の離しを待たない。
fn start_clip(hwnd: HWND) {
    *CLIP_T0.lock().expect("clip lock") = Some(std::time::Instant::now());
    unsafe { SetTimer(Some(hwnd), TIMER_CLIP, CLIP_POLL_MS, None) };
}
/// `WM_COPYDATA` の `dwData`: 2 本目のプロセスが `--open` のパス (UTF-16、終端なし) を渡す。
const COPYDATA_OPEN: usize = 0x4F50_454E;
/// `WM_COPYDATA` の `dwData`: 2 本目のプロセスが `ms-screenclip:` で起こされた (中身なし)。
const COPYDATA_CLIP: usize = 0x434C_4950;
/// `WM_COPYDATA` の `dwData`: 2 本目のプロセスがジャンプリストから起こされた。中身は `jumplist::Task` の添字 1 つ。
const COPYDATA_TASK: usize = 0x5441_534B;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Still,
    Video,
    /// クリップボードをピンとして開く。
    Paste,
}

/// `RegisterHotKey` の id は添字 + 1。
const ACTIONS: [Action; 3] = [Action::Still, Action::Video, Action::Paste];

/// ホットキー押下の入口 (トレイのメニューのキャプチャの行も)。
pub(crate) fn dispatch(action: Action) {
    eprintln!("hotkey: {action:?}");
    match action {
        Action::Still => still(),
        Action::Video => video(),
        Action::Paste => paste(),
    }
}

/// 録画中なら止める。カウント中なら中止する。ほかは生の画面の上で範囲を選び (凍結しない)、
/// 選んだら録画を始める (`record_countdown_secs` が 0 でなければ、録画枠を出してその秒数を数えてから)。
fn video() {
    if countdown::active() {
        countdown::cancel();
        return;
    }
    if record::active() {
        record::stop();
        return;
    }
    if overlay::active() {
        return;
    }
    overlay::start(
        None,
        Box::new(|sel| {
            let Some(sel) = sel else {
                return;
            };
            let secs = settings().record_countdown_secs;
            if secs == 0 {
                record::start(sel.rect, sel.window);
                return;
            }
            let Some(p) = record::prepare(sel.rect, sel.window) else {
                return;
            };
            let (rect, work, s) = (p.rect, p.work, p.s);
            countdown::start(
                secs,
                rect,
                work,
                s,
                Box::new(move |go| {
                    if go {
                        record::start_prepared(p);
                    } else {
                        record::cancel(p);
                    }
                }),
            );
        }),
    );
}

/// 全モニタを凍結してオーバーレイで選び、選んだ位置にピンを出す。
fn still() {
    crate::insight_scope!("still_to_overlay");
    if overlay::active() {
        return;
    }
    let shots = match capture::freeze(settings().cursor_in_still) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("capture failed: {e}");
            notify(tray_hwnd(), strings().capture_failed);
            return;
        }
    };
    overlay::start(
        Some(shots),
        Box::new(|sel| {
            if let Some(sel) = sel {
                let screen = || capture::crop(&sel.shots, sel.rect);
                let image = match &sel.window {
                    Some(w) => match capture::window(HWND(w.hwnd as _), w.rect) {
                        Ok(shot) => capture::crop(&[shot], sel.rect),
                        Err(e) => {
                            eprintln!("still: window capture failed, using the screen: {e}");
                            screen()
                        }
                    },
                    None => screen(),
                };
                if let Err(e) = export::copy(tray_hwnd(), &image) {
                    eprintln!("still: copy failed: {e}");
                }
                pin::create(image, sel.rect);
            }
        }),
    );
}

struct App {
    settings_path: PathBuf,
    /// 設定窓が書き換える。読み手は `settings()` の写しを使う (キャプチャのたびに読む)。
    settings: Mutex<settings::Settings>,
}

/// 文言の言語。設定窓で変えたらすぐ切り替わる。
static LANG_JA: AtomicBool = AtomicBool::new(false);

pub fn strings() -> &'static i18n::Strings {
    i18n::pick(LANG_JA.load(Ordering::Relaxed))
}

pub fn settings() -> settings::Settings {
    APP.get()
        .expect("APP is set at startup")
        .settings
        .lock()
        .expect("settings lock")
        .clone()
}

/// 設定を変えて、すぐ settings.toml に保存する。
pub fn update_settings(f: impl FnOnce(&mut settings::Settings)) {
    let app = APP.get().expect("APP is set at startup");
    let mut guard = app.settings.lock().expect("settings lock");
    f(&mut guard);
    match settings::save(&app.settings_path, &guard) {
        Ok(()) => eprintln!("settings: saved {}", app.settings_path.display()),
        Err(e) => eprintln!("settings: save failed: {e}"),
    }
}

pub fn set_language(language: &str) {
    update_settings(|s| s.language = language.to_string());
    LANG_JA.store(i18n::is_ja(language), Ordering::Relaxed);
    eprintln!("settings: language {language}");
    // メニューの表示名とピンのタスクバーの題は言語で変わる。
    apply_explorer_menu();
    pin::retitle();
    jumplist::update();
}

pub fn tray_hwnd() -> HWND {
    HWND(TRAY_HWND.load(Ordering::Relaxed) as *mut _)
}

/// 前面にする。ホットキーの後でも前面の権利が無いことがあるので、前面窓の入力に一時的に繋ぐ。
pub fn force_foreground(hwnd: HWND) {
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return;
        }
        let fg = GetForegroundWindow();
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != me && AttachThreadInput(me, fg_tid, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = AttachThreadInput(me, fg_tid, false);
        }
    }
}

static APP: OnceLock<App> = OnceLock::new();

fn main() {
    // COM: WIC・保存ダイアログ・Windows.Graphics.Capture。UI スレッドは STA。
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    #[cfg(debug_assertions)]
    if std::env::args().nth(1).as_deref() == Some("--probe") {
        #[cfg(feature = "insight")]
        insight::start();
        probe::run(std::env::args().skip(2).collect());
        return;
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let open_path = open_arg(&args);
    let clip = clip_arg(&args);
    let task = jumplist::task_arg(&args);
    let autostart = autostart_launch(&args);
    let mutex_name = HSTRING::from(format!("Local\\{PRODUCT_NAME}-single-instance"));
    // ハンドルは閉じない。プロセスが終わるまで mutex を持ち続ける。
    let _mutex = unsafe { CreateMutexW(None, true, &mutex_name) }.expect("CreateMutexW failed");
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        match (open_path, clip) {
            (Some(path), _) => {
                let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
                send_to_first(COPYDATA_OPEN, &wide, &format!("--open {}", path.display()));
            }
            (None, true) => send_to_first(COPYDATA_CLIP, &[], "ms-screenclip"),
            // 自動起動が 2 本目になった (先に別の起動が来た)。頼みごとは無いので黙って終わる。
            (None, false) if autostart => eprintln!("already running; autostart launch exits"),
            // 引数なし (タスクバーに固定したボタンや exe をもう一度開いた) はトレイのクリックと同じく静止画キャプチャ。
            (None, false) if args.is_empty() || task.is_some() => {
                let task = task.unwrap_or(jumplist::Task::Still);
                let i = jumplist::Task::ALL
                    .iter()
                    .position(|&t| t == task)
                    .unwrap_or(0);
                send_to_first(COPYDATA_TASK, &[i as u16], &format!("{task:?}"));
            }
            (None, false) => eprintln!("already running; exiting"),
        }
        return;
    }
    if autostart {
        let _ = STARTED.set(std::time::Instant::now());
    }
    if is_store() {
        register_update_restart();
    }
    migrate_from_odile();
    spool::sweep();
    #[cfg(feature = "insight")]
    insight::start();

    let v2 = unsafe {
        AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    }
    .as_bool();
    eprintln!("dpi awareness per-monitor v2: {v2}");

    let settings_path = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(PRODUCT_NAME)
        .join("settings.toml");
    let mut broken = false;
    let mut first_run = false;
    let mut settings = match settings::load(&settings_path) {
        Ok(settings::Loaded::Ok(s)) => s,
        Ok(settings::Loaded::Created(s)) => {
            eprintln!("settings: created {}", settings_path.display());
            first_run = true;
            s
        }
        Ok(settings::Loaded::Broken { settings, error }) => {
            eprintln!("settings: broken, backed up: {error}");
            broken = true;
            settings
        }
        Err(e) => {
            eprintln!("settings: {e}; using defaults");
            settings::Settings::default()
        }
    };
    if let Some(language) = take_installer_language() {
        settings.language = language.into();
        match settings::save(&settings_path, &settings) {
            Ok(()) => eprintln!("settings: language {language} from the installer"),
            Err(e) => eprintln!("settings: save failed: {e}"),
        }
    }
    LANG_JA.store(i18n::is_ja(&settings.language), Ordering::Relaxed);
    ui::set_show_in_capture(settings.show_in_capture);
    let strings = strings();
    APP.get_or_init(|| App {
        settings_path,
        settings: Mutex::new(settings.clone()),
    });

    let changed = |c: bool| if c { "written" } else { "unchanged" };
    match set_autostart(settings.autostart) {
        Ok(c) => eprintln!("autostart: {} ({})", settings.autostart, changed(c)),
        Err(e) => eprintln!("autostart: failed: {e}"),
    }
    apply_explorer_menu();
    match write_screenclip_handler() {
        Ok(c) => eprintln!("screenclip handler: registered ({})", changed(c)),
        Err(e) => eprintln!("screenclip handler: failed: {e}"),
    }

    let hwnd = create_window().expect("failed to create the tray window");
    TRAY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    add_tray_icon(hwnd).expect("Shell_NotifyIconW(NIM_ADD) failed");
    // MCP の待ち受けは、要求を受ける窓 (`tray_hwnd`) ができてから立てる。
    mcp::apply();
    unsafe { SetTimer(Some(hwnd), TIMER_UPDATE, UPDATE_FIRST_MS, None) };

    let mut notices = Vec::new();
    if broken {
        notices.push(strings.settings_broken.to_string());
    }
    if settings.printscreen_takeover {
        match start_takeover() {
            Ok(hook) => *HOOK.lock().expect("hook lock") = Some(hook),
            Err(e) => {
                eprintln!("takeover: failed: {e}");
                notices.push(strings.takeover_failed.to_string());
            }
        }
    }
    if let Some(failed) = register_hotkeys(hwnd, &settings, strings, hooked()) {
        notices.push(failed);
    }
    if first_run {
        balloon(hwnd, &welcome(&settings, strings, notices), true);
    } else if !notices.is_empty() {
        notify(hwnd, &notices.join("\n"));
    }
    if let Some(path) = open_path {
        open_file(&path);
    } else if clip {
        eprintln!("screenclip: launched");
        start_clip(hwnd);
    } else if let Some(task) = task {
        run_task(hwnd, task);
    }
    jumplist::update();

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    videopin::remove_temp_files();
    // フック用スレッドを止め、UnhookWindowsHookEx を済ませてから抜ける。
    stop_takeover();
}

/// 引数が `--open <path>` ならそのパス。エクスプローラのメニューは `"<exe>" --open "%1"` で起こす。
/// `--probe` (debug) はこれより先に分岐し、残りの引数を自分で読む。
fn open_arg(args: &[OsString]) -> Option<PathBuf> {
    match args {
        [flag, path, ..] if flag == "--open" => Some(PathBuf::from(path)),
        _ => None,
    }
}

/// ストアの更新は動いているアプリを閉じ、登録したアプリだけを起こし直す。クラッシュ・ハング・PC の再起動では起こさない。
/// `AUTOSTART_ARG` で起こすので、先に別の起動が来ていても、2 本目がキャプチャを始めない。
fn register_update_restart() {
    let args = HSTRING::from(AUTOSTART_ARG);
    let flags = RESTART_NO_CRASH | RESTART_NO_HANG | RESTART_NO_REBOOT;
    match unsafe { RegisterApplicationRestart(&args, flags) } {
        Ok(()) => eprintln!("update restart: registered"),
        Err(e) => eprintln!("update restart: failed: {e}"),
    }
}

/// 自動起動か、ストアの更新の後の再起動で起きたか。GitHub 版の Run キーの値と更新の後の再起動は `--autostart`、
/// ストア版の自動起動は引数なしで StartupTask の起動。
fn autostart_launch(args: &[OsString]) -> bool {
    match args {
        [a] => a == AUTOSTART_ARG,
        [] if is_store() => {
            let kind = AppInstance::GetActivatedEventArgs().and_then(|a| a.Kind());
            eprintln!("activation kind: {kind:?}");
            kind.is_ok_and(|k| k == ActivationKind::StartupTask)
        }
        _ => false,
    }
}

/// Windows が `ms-screenclip:` を開くときの引数 (`ms-screenclip:///?source=PrintScreen`、
/// Win+Shift+S は `source=HotKey`)。どちらも静止画にするので source は読まない。
fn clip_arg(args: &[OsString]) -> bool {
    args.first()
        .and_then(|a| a.to_str())
        .and_then(|a| a.get(..14))
        .is_some_and(|p| p.eq_ignore_ascii_case("ms-screenclip:"))
}

/// ジャンプリストの頼みごと (2 本目から、または引数付きで起動した 1 本目)。送り手の SendMessage の中では
/// キャプチャ (COM) を呼べないので、タイマーで戻ってからする。
fn run_task(hwnd: HWND, task: jumplist::Task) {
    eprintln!("jumplist: {task:?}");
    let id = match task {
        jumplist::Task::Still => TIMER_TRAY_CLICK,
        jumplist::Task::Video => TIMER_JUMP_VIDEO,
        jumplist::Task::Settings => TIMER_JUMP_SETTINGS,
        jumplist::Task::OpenFile => TIMER_JUMP_OPEN,
        jumplist::Task::Paste => TIMER_JUMP_PASTE,
    };
    unsafe { SetTimer(Some(hwnd), id, TRAY_CLICK_DELAY_MS, None) };
}

/// 2 本目のプロセス: 1 本目のトレイの窓へ `WM_COPYDATA` (`kind` と `wide`) を渡す。
/// 窓が無ければ 1 本目が起動の途中なので、少し待って送り直す。
fn send_to_first(kind: usize, wide: &[u16], what: &str) {
    let class = HSTRING::from(format!("{PRODUCT_NAME}Tray"));
    let data = COPYDATASTRUCT {
        dwData: kind,
        cbData: (wide.len() * 2) as u32,
        lpData: wide.as_ptr() as *mut _,
    };
    for _ in 0..10 {
        if let Ok(hwnd) = unsafe { FindWindowW(&class, PCWSTR::null()) } {
            unsafe {
                // エクスプローラから貰った前面の権利を 1 本目へ渡す。無いとピンがエクスプローラの後ろに出る。
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let _ = AllowSetForegroundWindow(pid);
                SendMessageTimeoutW(
                    hwnd,
                    WM_COPYDATA,
                    WPARAM(0),
                    LPARAM(&raw const data as isize),
                    SMTO_ABORTIFHUNG,
                    5000,
                    None,
                );
            }
            eprintln!("already running; sent {what}");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    eprintln!("already running; tray window not found, {what} dropped");
}

/// 大きさ `w`×`h` の画像の左上: 中心を `pt` に合わせ、`work` に収める。収まらなければ `work` の左上に揃える。
fn place(w: i32, h: i32, pt: POINT, work: RECT) -> POINT {
    let fit = |c: i32, len: i32, lo: i32, hi: i32| (c - len / 2).min(hi - len).max(lo);
    POINT {
        x: fit(pt.x, w, work.left, work.right),
        y: fit(pt.y, h, work.top, work.bottom),
    }
}

/// 動画を開く窓 (`video_open`) の結果を 動画ピンにする。`pt` は開いたときのマウスの位置、`work` はその作業領域。
/// 読めなければ通知する。`Ok(None)` (中止・キャンセル) は何もしない。main thread で呼ぶ。
/// 3 つめの `true` は音声を読めなかったこと: 無音のピンを出し、警告の帯で知らせる。
pub(crate) fn video_done(
    path: &Path,
    pt: POINT,
    work: RECT,
    result: windows::core::Result<Option<video::Opened>>,
) {
    let result = match result {
        Ok(Some(video::Opened {
            rec,
            size: (w, h),
            audio_lost,
            disk_low,
        })) => {
            eprintln!(
                "open: video {w}x{h}, {} frames, end {:.2} s, audio {}{}",
                rec.ts.len(),
                rec.end.as_secs_f64(),
                match (&rec.audio, audio_lost) {
                    (Some(_), _) => "yes",
                    (None, true) => "unreadable",
                    (None, false) => "none",
                },
                if disk_low { ", disk low" } else { "" }
            );
            let (w, h) = (w as i32, h as i32);
            // 帯は 1 つ。空きで止めた (尺が欠けた) 方を、音を読めなかったことより先に出す。
            let warn = if disk_low {
                Some(strings().band_video_disk_low)
            } else if audio_lost {
                Some(strings().band_audio_unreadable)
            } else {
                None
            };
            let band = warn.map(|label| {
                ui::widgets::status::Band::result(
                    ui::widgets::status::Kind::Warn,
                    label,
                    None,
                    None,
                )
            });
            videopin::create(
                rec,
                ui::rect_at(place(w, h, pt, work), w, h),
                false,
                false,
                band,
            )
        }
        Ok(None) => return,
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        eprintln!("open: video failed: {e}");
        let name = path.file_name().unwrap_or(path.as_os_str());
        notify(
            tray_hwnd(),
            &strings()
                .video_open_failed
                .replace("{name}", &name.to_string_lossy()),
        );
    }
}

/// ダイアログで選んだファイルをピンで開く。
fn open_from_dialog(hwnd: HWND) {
    // ダイアログの間もメッセージは回る。もう一度選ばれても 2 枚めは出さない。
    static SHOWING: AtomicBool = AtomicBool::new(false);
    if SHOWING.swap(true, Ordering::Relaxed) {
        return;
    }
    force_foreground(hwnd);
    let picked = export::ask_open(strings().open_file_pin, settings().save_dir.as_deref());
    SHOWING.store(false, Ordering::Relaxed);
    match picked {
        Ok(Some(path)) => open_file(&path),
        Ok(None) => {}
        Err(e) => eprintln!("open: file dialog failed: {e}"),
    }
}

/// クリップボードの画像かファイルを、マウスの位置にピンで開く。
fn paste() {
    if overlay::active() {
        return;
    }
    let result = match export::paste_pin(tray_hwnd()) {
        Ok(Some(export::Pasted::File(path))) => return open_file(&path),
        Ok(Some(export::Pasted::Image(image))) => {
            let pt = ui::cursor();
            open_still(image, pt, ui::work_area(ui::rect_at(pt, 1, 1)))
        }
        Ok(None) => return notify(tray_hwnd(), strings().paste_empty),
        Err(e) => Err(e),
    };
    if let Err(e) = result {
        eprintln!("paste: failed: {e}");
        notify(tray_hwnd(), strings().paste_failed);
    }
}

/// 画像・GIF・動画を、受付時のマウス位置と作業領域で開く。
fn open_file(path: &Path) {
    eprintln!("open: {}", path.display());
    let pt = ui::cursor();
    let work = ui::work_area(ui::rect_at(pt, 1, 1));
    if video::is_video(path) {
        video_open::open(path, pt, work);
        return;
    }
    let s = ui::monitor_at(pt).dpi.max(96) as f32 / 96.0;
    let thumb = (ui::px(56.0, s).max(1) as u32, ui::px(32.0, s).max(1) as u32);
    queue_still(path, pt, work, Some(thumb));
}

struct StillRequest {
    path: PathBuf,
    pt: POINT,
    work: RECT,
    /// GIF 判定が要る場合だけサムネイル寸法を載せる。判定済みの GIF の再試行では静止画として読む。
    gif_thumb: Option<(u32, u32)>,
}

struct StillOpened {
    request: StillRequest,
    result: windows::core::Result<capture::Image>,
}

enum DecodedStill {
    Image(capture::Image),
    Animated((u32, u32)),
}

struct StillOpener {
    requests: mpsc::Sender<StillRequest>,
    ready: Arc<Mutex<Option<StillOpened>>>,
}

thread_local! {
    static STILL_OPENER: RefCell<Option<StillOpener>> = const { RefCell::new(None) };
}

fn queue_still(path: &Path, pt: POINT, work: RECT, gif_thumb: Option<(u32, u32)>) {
    let result = STILL_OPENER.with_borrow_mut(|slot| -> std::io::Result<()> {
        if slot.is_none() {
            let (requests, queue) = mpsc::channel();
            let ready = Arc::new(Mutex::new(None));
            let output = ready.clone();
            std::thread::Builder::new()
                .name("open-still".into())
                .spawn(move || open_still_worker(queue, output))?;
            *slot = Some(StillOpener { requests, ready });
        }
        let request = StillRequest {
            path: path.to_path_buf(),
            pt,
            work,
            gif_thumb,
        };
        if slot.as_ref().unwrap().requests.send(request).is_err() {
            *slot = None;
            return Err(std::io::Error::other("still image worker has exited"));
        }
        Ok(())
    });
    if let Err(error) = result {
        open_failed(path, &windows::core::Error::new(E_FAIL, error.to_string()));
    }
}

fn open_still_worker(queue: mpsc::Receiver<StillRequest>, ready: Arc<Mutex<Option<StillOpened>>>) {
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() };
    let mut wic: Option<IWICImagingFactory> = None;
    for request in queue {
        let result = (|| {
            if let Some(thumb) = request.gif_thumb
                && open::is_gif(&request.path)
                    .map_err(|error| windows::core::Error::new(E_FAIL, error.to_string()))?
                && open::is_animated_gif(&request.path)?
            {
                return Ok(DecodedStill::Animated(thumb));
            }
            com.as_ref().map_err(Clone::clone)?;
            if wic.is_none() {
                wic = Some(unsafe {
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?
                });
            }
            open::load_image(wic.as_ref().unwrap(), &request.path).map(DecodedStill::Image)
        })();
        let result = match result {
            Ok(DecodedStill::Animated(thumb)) => {
                open_gif(request, thumb);
                continue;
            }
            Ok(DecodedStill::Image(image)) => Ok(image),
            Err(error) => Err(error),
        };
        *ready.lock().expect("still output lock") = Some(StillOpened { request, result });
        // ピンを作るまで次の展開は始めない。UI は worker を待たず、終了時にも join しない。
        let received = unsafe { SendMessageW(tray_hwnd(), WM_STILL_OPENED, None, None) };
        if received.0 == 0 {
            ready.lock().expect("still output lock").take();
            break;
        }
    }
    drop(wic);
    if com.is_ok() {
        unsafe { CoUninitialize() };
    }
}

// The receiver for this message must take exactly one Box<T> from LPARAM.
fn post_owned<T: Send + 'static>(hwnd: HWND, message: u32, payload: T) {
    let raw = Box::into_raw(Box::new(payload));
    if unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(raw as isize)) }.is_err() {
        drop(unsafe { Box::from_raw(raw) });
    }
}

fn open_gif(request: StillRequest, thumb: (u32, u32)) {
    let StillRequest { path, pt, work, .. } = request;
    std::thread::spawn(move || {
        let t0 = std::time::Instant::now();
        let result = open::load_gif(&path, thumb);
        eprintln!(
            "open: gif decoded in {} ms (worker)",
            t0.elapsed().as_millis()
        );
        post_owned(
            tray_hwnd(),
            WM_GIF_OPENED,
            GifOpened {
                path,
                pt,
                work,
                result,
            },
        );
    });
}

/// GIF の展開のスレッドの結果。`WM_GIF_OPENED` の LPARAM に Box で載せる。
struct GifOpened {
    path: PathBuf,
    pt: POINT,
    work: RECT,
    result: windows::core::Result<Option<record::Recorded>>,
}

fn gif_pin_rect(store: &clip::FrameStore, pt: POINT, work: RECT) -> RECT {
    let (w, h) = clip::store_scaled_size(store, 100);
    let (w, h) = (w as i32, h as i32);
    ui::rect_at(place(w, h, pt, work), w, h)
}

/// `WM_GIF_OPENED` を UI スレッドで受ける。2 フレーム以上なら 動画ピン、1 フレームなら静止画ピン。
fn on_gif_opened(msg: GifOpened) {
    let GifOpened {
        path,
        pt,
        work,
        result,
    } = msg;
    let result = result.and_then(|rec| match rec {
        Some(rec) => {
            let rect = gif_pin_rect(&rec.store, pt, work);
            videopin::create(rec, rect, false, true, None)
        }
        None => {
            // 判定から GIF の読み直しまでにファイルが単一フレームへ変わった場合。
            queue_still(&path, pt, work, None);
            Ok(())
        }
    });
    if let Err(e) = result {
        open_failed(&path, &e);
    }
}

/// 静止画ピンで開く (1 フレームの GIF を含む)。
fn open_still(image: capture::Image, pt: POINT, work: RECT) -> windows::core::Result<()> {
    // 作業領域より大きければ、収まる拡大率で出す。
    let (iw, ih) = (image.w as f32, image.h as f32);
    let zoom = ((work.right - work.left) as f32 / iw)
        .min((work.bottom - work.top) as f32 / ih)
        .min(1.0);
    let (w, h) = ((iw * zoom).round() as i32, (ih * zoom).round() as i32);
    pin::create_zoomed(image, place(w, h, pt, work), zoom)
}

fn open_failed(path: &Path, e: &windows::core::Error) {
    eprintln!("open: failed: {e}");
    let name = path.file_name().unwrap_or(path.as_os_str());
    notify(
        tray_hwnd(),
        &strings()
            .open_failed
            .replace("{name}", &name.to_string_lossy()),
    );
}

static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TAKEOVER_HELD: AtomicBool = AtomicBool::new(false);
/// 横取りフックのスレッド (thread id, JoinHandle)。設定窓が入り切りする。
pub type HookThread = (u32, std::thread::JoinHandle<()>);
static HOOK: Mutex<Option<HookThread>> = Mutex::new(None);

fn hooked() -> bool {
    HOOK.lock().expect("hook lock").is_some()
}

fn stop_takeover() {
    let hook = HOOK.lock().expect("hook lock").take();
    if let Some(hook) = hook {
        stop_hook(hook);
        eprintln!("takeover: hook removed");
    }
}

pub fn stop_hook((tid, thread): HookThread) {
    let _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
    let _ = thread.join();
}

/// `printscreen_takeover` を実行中に入り切りする。ホットキーはフックの有無で登録する組が変わるので登録し直す。
/// フックを入れられなければ通知し、設定を OFF のまま Err を返す (設定窓はトグルを OFF に描く)。
pub fn set_takeover(on: bool) -> Result<(), String> {
    let strings = strings();
    if on && !hooked() {
        match start_takeover() {
            Ok(hook) => *HOOK.lock().expect("hook lock") = Some(hook),
            Err(e) => {
                eprintln!("takeover: failed: {e}");
                update_settings(|s| s.printscreen_takeover = false);
                let s = settings();
                let mut lines = vec![strings.takeover_failed.to_string()];
                lines.extend(prtsc_notice(&hotkey_texts(&s).map(String::as_str), false));
                notify(tray_hwnd(), &lines.join("\n"));
                return Err(e);
            }
        }
    } else if !on {
        stop_takeover();
    }
    update_settings(|s| s.printscreen_takeover = on);
    let results = reregister_hotkeys();
    let s = settings();
    let texts = hotkey_texts(&s).map(String::as_str);
    let failed: Vec<&str> = texts
        .iter()
        .zip(&results)
        .filter(|(_, r)| r.is_err())
        .map(|(t, _)| *t)
        .collect();
    let mut lines = Vec::new();
    if !failed.is_empty() {
        lines.push(format!("{} {}", strings.hotkey_failed, failed.join(", ")));
    }
    lines.extend(prtsc_notice(&texts, hooked()));
    if !lines.is_empty() {
        notify(tray_hwnd(), &lines.join("\n"));
    }
    Ok(())
}

const HOTKEY_IDS: std::ops::RangeInclusive<i32> = 1..=ACTIONS.len() as i32;

/// すべてのホットキーを外す (記録中は押したキーを設定窓へ届けるため)。
pub fn unregister_hotkeys() {
    for id in HOTKEY_IDS {
        let _ = unsafe { UnregisterHotKey(Some(tray_hwnd()), id) };
    }
}

/// 今の設定ですべてを登録し直す。結果は 1 つずつ返す (添字は ACTIONS と同じ)。
pub fn reregister_hotkeys() -> [Result<(), String>; ACTIONS.len()] {
    unregister_hotkeys();
    let s = settings();
    let texts = hotkey_texts(&s);
    let hooked = hooked();
    std::array::from_fn(|i| register_one(tray_hwnd(), i, texts[i], hooked).map(|_| ()))
}

/// ホットキー i (ACTIONS の添字) を `text` にする。登録に失敗したら前の値に戻して登録し直し、Err を返す。
/// Err は設定窓にそのまま出す文。
pub fn set_hotkey(i: usize, text: String) -> Result<(), String> {
    let strings = strings();
    let current = settings();
    let texts = hotkey_texts(&current).map(String::as_str);
    if let Some(j) = duplicate_of(&texts, i, &text) {
        eprintln!(
            "hotkey: {:?} rejected: {text} is the key of {:?}",
            ACTIONS[i], ACTIONS[j]
        );
        // 記録の開始ですべて外している。拒んでも登録し直す。
        let _ = reregister_hotkeys();
        return Err(strings
            .hotkey_duplicate
            .replace("{a}", action_label(strings, j)));
    }
    let old = texts[i].to_string();
    let set = |t: String| {
        update_settings(|s| match i {
            0 => s.hotkey_still = t,
            1 => s.hotkey_video = t,
            _ => s.hotkey_paste = t,
        })
    };
    set(text.clone());
    let results = reregister_hotkeys();
    if let Err(e) = &results[i] {
        eprintln!("hotkey: {:?} rejected, restoring {old}", ACTIONS[i]);
        set(old);
        let _ = reregister_hotkeys();
        return Err(if e == strings.hotkey_taken_by_takeover {
            e.clone()
        } else {
            strings.hotkey_in_use.replace("{key}", &text)
        });
    }
    if let Some(notice) = prtsc_notice(&[&text], hooked()) {
        notify(tray_hwnd(), &notice);
    }
    Ok(())
}

/// `texts` のうち i 以外で `text` と同じキーを持つ添字。未割当て (空) と読めない文字列は比べない。
/// 文字列は `hotkey::parse` → `format` で揃えてから比べる (手で書き換えた toml の修飾の順を吸収する)。
fn duplicate_of(texts: &[&str; ACTIONS.len()], i: usize, text: &str) -> Option<usize> {
    let norm = |t: &str| {
        hotkey::parse(t)
            .ok()
            .flatten()
            .map(|h| hotkey::format(Some(h)))
    };
    let key = norm(text)?;
    (0..texts.len()).find(|&j| j != i && norm(texts[j]).as_ref() == Some(&key))
}

/// 設定窓のホットキーの行の名前 (添字は ACTIONS と同じ)。
fn action_label(strings: &i18n::Strings, i: usize) -> &'static str {
    [
        strings.hotkey_still,
        strings.hotkey_video,
        strings.paste_pin,
    ][i]
}

pub fn hotkey_texts(settings: &settings::Settings) -> [&String; ACTIONS.len()] {
    [
        &settings.hotkey_still,
        &settings.hotkey_video,
        &settings.hotkey_paste,
    ]
}

/// LL フックが飲む組み合わせ。修飾なし → 静止画、Shift だけ → 動画。
/// Alt (前面窓をクリップボードへ) / Win (ピクチャへ保存) / Ctrl を含むものは OS に渡す。
fn takeover_action(vk: u32, shift: bool, ctrl: bool, alt: bool, win: bool) -> Option<Action> {
    if vk != hotkey::VK_SNAPSHOT || ctrl || alt || win {
        return None;
    }
    Some(if shift { Action::Video } else { Action::Still })
}

fn start_takeover() -> Result<HookThread, String> {
    let hook = start_hook(WH_KEYBOARD_LL, takeover_hook)?;
    eprintln!("takeover: hook installed");
    Ok(hook)
}

/// LL フックを専用スレッドで入れる。外すのは `stop_hook`。
/// 専用スレッドにする理由: フックは入れたスレッドのメッセージループで呼ばれ、
/// `LowLevelHooksTimeout` を超えると黙って外される。メインスレッドの重い処理に巻き込まない。
pub fn start_hook(
    id: WINDOWS_HOOK_ID,
    proc: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT,
) -> Result<HookThread, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || unsafe {
        let mut msg = MSG::default();
        // スレッドのメッセージキューを作り、WM_QUIT の投函を受けられるようにする。
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let hook = match SetWindowsHookExW(
            id,
            Some(proc),
            GetModuleHandleW(None).ok().map(Into::into),
            0,
        ) {
            Ok(hook) => hook,
            Err(e) => {
                let _ = tx.send(Err(e.message()));
                return;
            }
        };
        let _ = tx.send(Ok(GetCurrentThreadId()));
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
        let _ = UnhookWindowsHookEx(hook);
    });
    let tid = rx.recv().map_err(|e| e.to_string())??;
    Ok((tid, thread))
}

/// 判定と投函だけをしてすぐ返す。飲んだ組み合わせは KEYDOWN と KEYUP の両方を飲み、
/// dispatch は押されていない状態からの最初の KEYDOWN だけ (`MOD_NOREPEAT` 相当)。
/// `LLKHF_INJECTED` では絞らない (合成入力で検証するため。他ツールの合成 PrintScreen も取る)。
unsafe extern "system" fn takeover_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let down = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if kb.vkCode == hotkey::VK_SNAPSHOT {
            if !down {
                if TAKEOVER_HELD.swap(false, Ordering::Relaxed) {
                    return LRESULT(1);
                }
            } else if TAKEOVER_HELD.load(Ordering::Relaxed) {
                return LRESULT(1);
            } else {
                let held = |vk: u16| unsafe { GetAsyncKeyState(vk as i32) } < 0;
                let action = takeover_action(
                    kb.vkCode,
                    held(VK_SHIFT.0),
                    held(VK_CONTROL.0),
                    held(VK_MENU.0),
                    held(VK_LWIN.0) || held(VK_RWIN.0),
                );
                if let Some(i) = action.and_then(|a| ACTIONS.iter().position(|&b| b == a)) {
                    TAKEOVER_HELD.store(true, Ordering::Relaxed);
                    let hwnd = HWND(TRAY_HWND.load(Ordering::Relaxed) as *mut _);
                    let _ = unsafe { PostMessageW(Some(hwnd), WM_TAKEOVER, WPARAM(i), LPARAM(0)) };
                    return LRESULT(1);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 失敗があれば通知文を返す。
fn register_hotkeys(
    hwnd: HWND,
    settings: &settings::Settings,
    strings: &i18n::Strings,
    hooked: bool,
) -> Option<String> {
    let texts = hotkey_texts(settings).map(String::as_str);
    let failed: Vec<&str> = (0..texts.len())
        .filter(|&i| register_one(hwnd, i, texts[i], hooked).is_err())
        .map(|i| texts[i])
        .collect();
    let mut lines = Vec::new();
    if !failed.is_empty() {
        lines.push(format!("{} {}", strings.hotkey_failed, failed.join(", ")));
    }
    lines.extend(prtsc_notice(&texts, hooked));
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `texts` のどれかが修飾なし PrintScreen で、横取りが OFF で、Snipping Tool が PrintScreen を取るときの案内
/// (`prtsc_taken` と `prtsc_hint`)。Win11 の Snipping が先に取り、WM_HOTKEY は来ない (RTX 4070 の机で実測。
/// 今は登録もしない)。修飾付きは届くので案内しない。ms-screenclip の既定が Manent なら届くので案内しない。
fn prtsc_notice(texts: &[&str], hooked: bool) -> Option<String> {
    let bare = texts.iter().any(|t| {
        matches!(hotkey::parse(t), Ok(Some(hk)) if hk.vk == hotkey::VK_SNAPSHOT && hk.mods == 0)
    });
    if !bare || hooked || !snipping_takes_prtsc() || screenclip_is_ours() {
        return None;
    }
    eprintln!("hotkey: PrintScreen is taken by Snipping Tool");
    let strings = strings();
    Some(format!("{}\n{}", strings.prtsc_taken, strings.prtsc_hint))
}

/// ホットキー i を登録する。`Ok(None)` は未割当てか、横取りフックが受ける組み合わせ。
/// フックが別の操作として受ける組み合わせは Err (`hotkey_taken_by_takeover`)。
fn register_one(
    hwnd: HWND,
    i: usize,
    text: &str,
    hooked: bool,
) -> Result<Option<hotkey::Hotkey>, String> {
    let action = ACTIONS[i];
    let result = hotkey::parse(text).and_then(|hk| {
        let Some(hk) = hk else { return Ok(None) };
        // フックが飲む組み合わせは WM_HOTKEY が来ないので登録しない (案内も出さない)。
        let has = |m: u32| hk.mods & m != 0;
        let mods = (
            has(hotkey::MOD_SHIFT),
            has(hotkey::MOD_CONTROL),
            has(hotkey::MOD_ALT),
            has(hotkey::MOD_WIN),
        );
        let taken = hooked
            .then(|| takeover_action(hk.vk, mods.0, mods.1, mods.2, mods.3))
            .flatten();
        // フックは素の PrintScreen を静止画、Shift+PrintScreen を動画に送る。ほかの操作には使えない。
        if taken.is_some_and(|a| a != action) {
            return Err(strings().hotkey_taken_by_takeover.to_string());
        }
        if taken.is_some() {
            eprintln!(
                "hotkey: {action:?} = {} is handled by the takeover hook",
                hotkey::format(Some(hk))
            );
            return Ok(None);
        }
        // Snipping が取る素の PrintScreen は、登録しても WM_HOTKEY が来ず、前面のアプリ
        // (FF14 のスクショ) からキーを奪うだけ (2026-11-08 RTX 4070 の机)。登録しない。案内は prtsc_notice が出す。
        if !hooked && hk.vk == hotkey::VK_SNAPSHOT && hk.mods == 0 && snipping_takes_prtsc() {
            eprintln!("hotkey: {action:?} = PrintScreen not registered (Snipping takes it)");
            return Ok(None);
        }
        unsafe {
            RegisterHotKey(
                Some(hwnd),
                i as i32 + 1,
                HOT_KEY_MODIFIERS(hk.mods) | MOD_NOREPEAT,
                hk.vk,
            )
        }
        .map(|()| Some(hk))
        .map_err(|e| e.message())
    });
    match &result {
        Ok(Some(hk)) => eprintln!(
            "hotkey registered: {action:?} = {}",
            hotkey::format(Some(*hk))
        ),
        Ok(None) => {}
        Err(e) => eprintln!("hotkey failed: {action:?} = {text}: {e}"),
    }
    result
}

/// `HKCU\Control Panel\Keyboard\PrintScreenKeyForSnippingEnabled`。
/// 値が無いときも ON とみなす (RTX 4070 の机の Win11 は値なしで Snipping が開いた)。
/// ponytail: 値なしで OFF が既定の Win10 / 古い Win11 では余計な通知が1回出る。
fn snipping_takes_prtsc() -> bool {
    let mut value = 1u32;
    let mut size = size_of::<u32>() as u32;
    let _ = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Control Panel\Keyboard"),
            w!("PrintScreenKeyForSnippingEnabled"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    value != 0
}

/// インストーラで選んだ言語 (`HKCU\Software\<製品名>\Language`、`ja` / `en`)。
/// 読んだら消す: 設定へ1回だけ移し、後で設定画面で変えた言語を次の更新で上書きしない。
/// インストーラは OS の UI 言語と違う言語を選んだときだけ書く (installer/manent.iss)。
fn take_installer_language() -> Option<&'static str> {
    let key = HSTRING::from(format!(r"Software\{PRODUCT_NAME}"));
    let mut buf = [0u16; 8];
    let mut size = size_of_val(&buf) as u32;
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            w!("Language"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &key, w!("Language")) };
    if read.is_err() {
        return None;
    }
    // size は終端の NUL を含むバイト数。
    let len = (size as usize / 2).saturating_sub(1);
    match String::from_utf16_lossy(&buf[..len]).as_str() {
        "ja" => Some("ja"),
        "en" => Some("en"),
        _ => None,
    }
}

fn create_window() -> windows::core::Result<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = HSTRING::from(format!("{PRODUCT_NAME}Tray"));
        ui::widgets::register_class(PCWSTR(class.as_ptr()), wndproc);
        // メッセージ専用ウインドウ (HWND_MESSAGE) ではなく、表示しないトップレベル窓にする。
        // メッセージ専用窓は前面にできず、トレイメニューが外側クリックで閉じない。
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            &class,
            &HSTRING::from(PRODUCT_NAME),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

/// Windows は「^」の外に出す設定を、アイコンの GUID か、exe のパス + uID で覚える。Store 版のパスは版を含むので、
/// uID だけだと更新のたびに外れる。GUID なら新しいパスへ引き継ぐ (2026-12-23 実測)。
const TRAY_GUID: GUID = GUID::from_u128(0xe5db37ca_1919_4dfc_add9_41b4ac8d45bb);
/// アイコンを GUID で登録したか。以後の呼び出しも同じ名指しにする。
static TRAY_BY_GUID: AtomicBool = AtomicBool::new(false);

/// 自分のアイコンを名指しする欄だけを入れる。`uFlags` は足す (`|=`)。上書きすると `NIF_GUID` が消える。
fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    if TRAY_BY_GUID.load(Ordering::Relaxed) {
        nid.uFlags = NIF_GUID;
        nid.guidItem = TRAY_GUID;
    }
    nid
}

fn copy_wide(dst: &mut [u16], text: &str) {
    let src: Vec<u16> = text.encode_utf16().take(dst.len() - 1).collect();
    dst[..src.len()].copy_from_slice(&src);
    dst[src.len()] = 0;
}

/// トレイに渡した今のマーク (`HICON`)。シェルは複製を持つので、渡した後は前のを壊してよい。
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);

/// `icon` を今のマークにし、前のを `DestroyIcon` する。null を渡すと今のを壊すだけ。
fn swap_tray_icon(icon: HICON) {
    let old = TRAY_ICON.swap(icon.0 as isize, Ordering::Relaxed);
    if old != 0 {
        let _ = unsafe { DestroyIcon(HICON(old as *mut _)) };
    }
}

fn add_tray_icon(hwnd: HWND) -> windows::core::Result<()> {
    TRAY_BY_GUID.store(is_store(), Ordering::Relaxed);
    let mut nid = tray_data(hwnd);
    nid.uFlags |= NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = mark::tray_icon(mark::tray_size())?;
    TRAY_DPI.store(monitor_dpi(hwnd), Ordering::Relaxed);
    copy_wide(&mut nid.szTip, PRODUCT_NAME);
    let mut added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.ok();
    if added.is_err() && TRAY_BY_GUID.swap(false, Ordering::Relaxed) {
        // 同じ GUID を別の生きたプロセスが持つ間は断られる。
        eprintln!("tray: GUID refused, using the uID");
        nid.uFlags &= !NIF_GUID;
        added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.ok();
    }
    swap_tray_icon(nid.hIcon);
    added
}

/// タスクバーの明暗か DPI が変わった。トレイのマークを描き直す。
/// 大きさはいまのモニタの DPI から取る (`GetSystemMetrics` は system DPI の値で、その場の拡大率の変更を映さない)。
fn refresh_tray_icon(hwnd: HWND) {
    let dpi = monitor_dpi(hwnd);
    TRAY_DPI.store(dpi, Ordering::Relaxed);
    let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, dpi) }.max(16) as u32;
    let mut nid = tray_data(hwnd);
    nid.uFlags |= NIF_ICON;
    match mark::tray_icon(size) {
        Ok(icon) => {
            nid.hIcon = icon;
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
            swap_tray_icon(icon);
            eprintln!(
                "tray: icon redrawn ({size} px, taskbar dark: {})",
                ui::taskbar_dark()
            );
        }
        Err(e) => eprintln!("tray: icon failed: {e}"),
    }
}

/// トレイのバルーン (失敗の知らせ)。続けて出すと前のものを置き換えるので、呼び手が1つにまとめる。
fn notify(hwnd: HWND, text: &str) {
    balloon(hwnd, text, false);
}

/// 初回の起動の案内。起動時の失敗の知らせ (`notices`) も同じバルーンに入れる (続けて出すと上書きされる)。
/// 知らせがあればキーと設定の行は出さない: 効かないかもしれないキーを案内せず、本文の上限 (255 文字) にも収める。
fn welcome(settings: &settings::Settings, strings: &i18n::Strings, notices: Vec<String>) -> String {
    let mut lines = vec![strings.welcome.to_string()];
    if notices.is_empty() {
        let keys = hotkey_texts(settings);
        for (key, line) in keys
            .into_iter()
            .zip([strings.welcome_still, strings.welcome_video])
        {
            if !key.is_empty() {
                lines.push(line.replace("{key}", key));
            }
        }
        lines.push(strings.welcome_tray.to_string());
    }
    lines.extend(notices);
    lines.join("\n")
}

/// `info` なら情報のアイコン (更新と初回の案内)、ほかは警告のアイコン。本文は 255 文字まで
/// (`i18n` の `startup_balloons_fit`)。
fn balloon(hwnd: HWND, text: &str, info: bool) {
    eprintln!("notice: {}", text.replace('\n', " / "));
    *BALLOON_PAGE.lock().expect("balloon page lock") = None;
    let mut nid = tray_data(hwnd);
    nid.uFlags |= NIF_INFO;
    nid.dwInfoFlags = if info { NIIF_INFO } else { NIIF_WARNING };
    copy_wide(&mut nid.szInfoTitle, PRODUCT_NAME);
    copy_wide(&mut nid.szInfo, text);
    if let Err(e) = unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) }.ok() {
        eprintln!("notice failed: {e}");
    }
}

/// 窓のいまのモニタの DPI。拡大率をその場で替えると、窓の `GetDpiForWindow` は動かすまで古いままの
/// ことがあるので、モニタから読む。この症状は `WS_EX_TOOLWINDOW` の窓で見つけた。ピンはいまはタスクバーに
/// 出る普通の窓だが、ほかの窓は tool window のままなので、どの窓でもモニタから読む。
pub fn monitor_dpi(hwnd: HWND) -> u32 {
    let (mut x, mut y) = (0, 0);
    let ok = unsafe {
        GetDpiForMonitor(
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
            MDT_EFFECTIVE_DPI,
            &mut x,
            &mut y,
        )
    }
    .is_ok();
    if ok && x > 0 { x } else { 96 }
}

/// トレイのマークを描いた DPI。同じ DPI の知らせでは描き直さない。
static TRAY_DPI: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            if let Some(action) = wparam.0.checked_sub(1).and_then(|i| ACTIONS.get(i)) {
                dispatch(*action);
            }
            LRESULT(0)
        }
        WM_TAKEOVER => {
            if let Some(action) = ACTIONS.get(wparam.0) {
                dispatch(*action);
            }
            LRESULT(0)
        }
        WM_CLICK => {
            pin::clicked();
            LRESULT(0)
        }
        WM_COPYDATA => {
            let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            if data.dwData == COPYDATA_CLIP {
                // 送り手の SendMessage の中ではキャプチャ (COM) を呼べない
                // (RPC_E_CANTCALLOUT_ININPUTSYNCCALL、2026-11-08 RTX 4070 の机)。タイマーで戻ってから撮る。
                eprintln!("screenclip: received");
                start_clip(hwnd);
                return LRESULT(1);
            }
            if data.dwData == COPYDATA_TASK && data.cbData == 2 && !data.lpData.is_null() {
                let i = unsafe { *(data.lpData as *const u16) } as usize;
                if let Some(&task) = jumplist::Task::ALL.get(i) {
                    let from_balloon = task == jumplist::Task::Still
                        && BALLOON_CLICKED
                            .lock()
                            .expect("balloon lock")
                            .is_some_and(|t| t.elapsed().as_millis() < BALLOON_RELAUNCH_MS);
                    let at_startup = task == jumplist::Task::Still
                        && STARTED
                            .get()
                            .is_some_and(|t| t.elapsed().as_millis() < STARTUP_RELAUNCH_MS);
                    if from_balloon {
                        eprintln!("jumplist: Still dropped (balloon click relaunch)");
                    } else if at_startup {
                        eprintln!("jumplist: Still dropped (second launch right after startup)");
                    } else {
                        run_task(hwnd, task);
                    }
                }
                return LRESULT(1);
            }
            if data.dwData != COPYDATA_OPEN || data.lpData.is_null() {
                return LRESULT(0);
            }
            // 送り手のバッファは戻るまでしか生きない。先に写す。
            let wide = unsafe {
                std::slice::from_raw_parts(data.lpData as *const u16, data.cbData as usize / 2)
            };
            let path = PathBuf::from(OsString::from_wide(wide));
            open_file(&path);
            LRESULT(1)
        }
        WM_UIA => {
            overlay::on_uia(uia::take(lparam));
            LRESULT(0)
        }
        WM_MCP => mcp::on_message(lparam),
        WM_SETTINGCHANGE => {
            // "ImmersiveColorSet": アプリとタスクバーの明暗が変わった。
            let topic = if lparam.0 == 0 {
                String::new()
            } else {
                unsafe { PCWSTR(lparam.0 as *const u16).to_string() }.unwrap_or_default()
            };
            if topic == "ImmersiveColorSet" {
                refresh_tray_icon(hwnd);
                pin::theme_changed();
                videopin::theme_changed();
            }
            LRESULT(0)
        }
        // 拡大率をその場で替えると、ツール窓 (トレイ・ピン・動画ピン・HUD) には WM_DPICHANGED が来ない。
        // 全部の窓に来るのは WM_SETTINGCHANGE (0x9F・0x2F) と WM_DISPLAYCHANGE (2026-11-04 RTX 4070 の机、
        // dpi.ps1 でも設定アプリでも同じ)。ここで 1 回、モニタの DPI を読み直す。
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            capture::forget_items();
            if TRAY_DPI.load(Ordering::Relaxed) != monitor_dpi(hwnd) {
                refresh_tray_icon(hwnd);
            }
            pin::dpi_changed();
            videopin::dpi_changed();
            overlay::dpi_changed();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_CLIP => {
            let waited = CLIP_T0
                .lock()
                .expect("clip lock")
                .map_or(CLIP_WAIT_MAX, |t| t.elapsed());
            let down = unsafe { GetAsyncKeyState(hotkey::VK_SNAPSHOT as i32) } < 0;
            if down && waited < CLIP_WAIT_MAX {
                return LRESULT(0);
            }
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_CLIP) };
            eprintln!(
                "screenclip: start after {} ms ({})",
                waited.as_millis(),
                if down { "still down" } else { "released" }
            );
            dispatch(Action::Still);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_UPDATE => {
            unsafe { SetTimer(Some(hwnd), TIMER_UPDATE, UPDATE_EVERY_MS, None) };
            check_update(false);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_UPDATE_NOTICE => {
            notify_update(hwnd);
            LRESULT(0)
        }
        WM_UPDATE => {
            on_update(hwnd, *update::take(lparam));
            LRESULT(0)
        }
        WM_STILL_OPENED => {
            let opened = STILL_OPENER.with_borrow(|slot| {
                slot.as_ref()?
                    .ready
                    .lock()
                    .expect("still output lock")
                    .take()
            });
            let Some(StillOpened { request, result }) = opened else {
                return LRESULT(0);
            };
            if let Err(error) = result.and_then(|image| open_still(image, request.pt, request.work))
            {
                open_failed(&request.path, &error);
            }
            LRESULT(1)
        }
        WM_EXPORT_DONE => {
            videopin::on_export_done(wparam.0);
            LRESULT(0)
        }
        WM_TEXT_READ => {
            pin::on_text_read(*unsafe { Box::from_raw(lparam.0 as *mut pin::TextRead) });
            LRESULT(0)
        }
        WM_GIF_OPENED => {
            on_gif_opened(*unsafe { Box::from_raw(lparam.0 as *mut GifOpened) });
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_JUMP_VIDEO => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_JUMP_VIDEO) };
            dispatch(Action::Video);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_JUMP_SETTINGS => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_JUMP_SETTINGS) };
            setwin::show();
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_JUMP_OPEN => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_JUMP_OPEN) };
            open_from_dialog(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_JUMP_PASTE => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_JUMP_PASTE) };
            dispatch(Action::Paste);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRAY_CLICK => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_TRAY_CLICK) };
            dispatch(Action::Still);
            LRESULT(0)
        }
        WM_TRAY => {
            match lparam.0 as u32 & 0xFFFF {
                // 凍結はフライアウト (溢れたアイコンの一覧) が閉じてから。クリックの中で凍結すると写る。
                // ダブルクリックは同じ id のタイマーを掛け直すので 1 回。
                WM_LBUTTONUP => {
                    eprintln!("tray: left click");
                    unsafe { SetTimer(Some(hwnd), TIMER_TRAY_CLICK, TRAY_CLICK_DELAY_MS, None) };
                }
                WM_RBUTTONUP => traymenu::show(),
                // ストア版の更新の通知はストアのページを、ほかは設定窓を開く。失敗の知らせの直し方は設定窓にある (`prtsc_hint`)。
                // 2 本目の頼みが先に着いてタイマーを掛けていたら、それも止める。
                NIN_BALLOONUSERCLICK => {
                    eprintln!("tray: balloon click");
                    *BALLOON_CLICKED.lock().expect("balloon lock") =
                        Some(std::time::Instant::now());
                    let _ = unsafe { KillTimer(Some(hwnd), TIMER_TRAY_CLICK) };
                    let page = BALLOON_PAGE.lock().expect("balloon page lock").clone();
                    match page {
                        Some(url) => open_page(hwnd, &url),
                        None => setwin::show(),
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        // インストーラ (Restart Manager) やログオフの終了要求。窓を壊して WM_DESTROY から抜ける。
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            STILL_OPENER.with_borrow_mut(|slot| *slot = None);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &tray_data(hwnd));
                swap_tray_icon(HICON::default());
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 設定で確認がオンなら、別スレッドで最新の版を調べる。オフなら外へは何も送らない。
pub fn check_update(reset: bool) {
    if settings().update_check {
        update::check_async(reset);
    }
}

/// 更新の通知を出す。録画中 (前のカウントダウンを含む) は、通知が録画に写らないように止まるまで待つ。
fn notify_update(hwnd: HWND) {
    if record::active() || countdown::active() {
        unsafe { SetTimer(Some(hwnd), TIMER_UPDATE_NOTICE, UPDATE_NOTICE_POLL_MS, None) };
        return;
    }
    let _ = unsafe { KillTimer(Some(hwnd), TIMER_UPDATE_NOTICE) };
    // 待つ間に確認をオフにしたか、更新を始めたら出さない。
    let update::Status::Available(release) = update::status() else {
        return;
    };
    if !settings().update_check {
        return;
    }
    let t = strings();
    match release.version {
        Some(v) => balloon(hwnd, &t.update_available.replace("{v}", &v), true),
        None => {
            balloon(hwnd, t.update_available_store, true);
            *BALLOON_PAGE.lock().expect("balloon page lock") = Some(release.html_url);
        }
    }
}

/// 新しい版のページ (GitHub の Release かストア) を開く。
pub fn open_page(hwnd: HWND, url: &str) {
    let r = unsafe {
        ShellExecuteW(
            Some(hwnd),
            w!("open"),
            &HSTRING::from(url),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    eprintln!("update: open release page ({})", r.0 as isize);
}

fn on_update(hwnd: HWND, msg: update::Msg) {
    match msg {
        update::Msg::Checked(request_id, result) => {
            match update::checked(settings().update_check, request_id, result) {
                update::CheckEffect::Ignored => return,
                update::CheckEffect::Refresh => {}
                update::CheckEffect::Notify => notify_update(hwnd),
            }
        }
        update::Msg::Downloaded(Ok(path)) => {
            let r = unsafe {
                ShellExecuteW(
                    None,
                    w!("open"),
                    &HSTRING::from(path.as_os_str()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            eprintln!("update: launched installer ({})", r.0 as isize);
            if r.0 as isize > 32 {
                // インストーラは CloseApplications=force。待たずに抜ける。
                let _ = unsafe { DestroyWindow(hwnd) };
                return;
            }
            update::download_failed();
        }
        update::Msg::Downloaded(Err(e)) => {
            eprintln!("update: download failed: {e}");
            update::download_failed();
        }
    }
    setwin::update_changed();
}

/// 旧製品名 Odile の名残を新しい名前へ移す (2026-11-06 改名)。
/// %APPDATA% と %LOCALAPPDATA% のフォルダは改名する。新しい名前のフォルダが既にあれば触らない。
/// 自動起動の値と右クリックのメニューは消すだけ。新しい名前で書くのは後の `set_autostart` と `apply_explorer_menu`。
// ponytail: 改名直後の移行用。旧版の利用者が一度起動し終えたら消してよい。
/// ストア版では何もしない: 旧名 Odile の版は GitHub 版だけで、パッケージの中の HKCU の削除は外に届かない。
fn migrate_from_odile() {
    if is_store() {
        return;
    }
    const OLD: &str = "Odile";
    for var in ["APPDATA", "LOCALAPPDATA"] {
        let Some(base) = std::env::var_os(var).map(PathBuf::from) else {
            continue;
        };
        let (old, new) = (base.join(OLD), base.join(PRODUCT_NAME));
        if old.is_dir() && !new.exists() {
            match std::fs::rename(&old, &new) {
                Ok(()) => eprintln!("migrate: {} -> {}", old.display(), new.display()),
                Err(e) => eprintln!("migrate: {}: {e}", old.display()),
            }
        }
    }
    unsafe {
        let menu = format!(r"Software\Classes\SystemFileAssociations\image\shell\{OLD}");
        // 鍵・値が無ければどちらも ERROR_FILE_NOT_FOUND で何も書かない。
        let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(menu));
        let _ = RegDeleteKeyValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Run"),
            &HSTRING::from(OLD),
        );
    }
}

/// package identity があるか (ストア版の MSIX から起きたか)。1 回だけ調べて覚える。
/// identity があれば長さを問う呼び出しが ERROR_INSUFFICIENT_BUFFER、無ければ APPMODEL_ERROR_NO_PACKAGE (15700)。
pub fn is_store() -> bool {
    static STORE: OnceLock<bool> = OnceLock::new();
    *STORE.get_or_init(|| {
        let mut len = 0u32;
        let store =
            unsafe { GetCurrentPackageFullName(&mut len, None) } == ERROR_INSUFFICIENT_BUFFER;
        eprintln!("package identity: {store}");
        store
    })
}

/// マニフェストの `desktop:StartupTask` の TaskId。
const STARTUP_TASK: &str = "ManentStartup";

/// ストア版の `StartupTask` で `f` を走らせる。待つ間に UI の STA を挟まないよう、別のスレッドで呼んで待つ。
fn with_startup_task<T: Send + 'static>(
    f: impl FnOnce(&StartupTask) -> windows::core::Result<T> + Send + 'static,
) -> Result<T, String> {
    std::thread::spawn(move || {
        let task = StartupTask::GetAsync(&HSTRING::from(STARTUP_TASK))?.join()?;
        f(&task)
    })
    .join()
    .map_err(|_| "startup task thread panicked".to_string())?
    .map_err(|e| e.message())
}

/// ストア版の設定窓の自動起動のトグルに出す値。`DisabledByUser` (「設定 > スタートアップ」で切られた) は OFF。
pub fn startup_task_enabled() -> bool {
    with_startup_task(|t| t.State()).is_ok_and(|s| {
        matches!(
            s,
            StartupTaskState::Enabled | StartupTaskState::EnabledByPolicy
        )
    })
}

/// 自動起動を `enabled` に合わせる。戻り値は「変えたか」。
/// GitHub 版は `HKCU\...\Run` の値 (名前は製品名)。ストア版は `StartupTask`
/// (パッケージの中の HKCU の書き込みは仮想化され、外の Run に届かない)。
/// Debug ビルドは登録に触れない: Run の値を debug の exe へ書き換えず、release の値も消さない。
pub fn set_autostart(enabled: bool) -> Result<bool, String> {
    if cfg!(debug_assertions) {
        eprintln!("autostart: skipped (debug build)");
        return Ok(false);
    }
    if is_store() {
        // ユーザーやポリシーが決めた状態はアプリから変えない。設定の `autostart` も書き換えない
        // (共有の値を false にすると、GitHub 版が次の起動で Run の値を消すため)。
        return with_startup_task(move |t| {
            let state = t.State()?;
            eprintln!("autostart: startup task state {}", state.0);
            Ok(match state {
                StartupTaskState::Enabled if !enabled => {
                    t.Disable()?;
                    true
                }
                StartupTaskState::Disabled if enabled => {
                    t.RequestEnableAsync()?.join()?;
                    true
                }
                _ => false,
            })
        });
    }
    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut value = OsString::from("\"");
        value.push(exe.as_os_str());
        value.push("\" ");
        value.push(AUTOSTART_ARG);
        return set_values(&[(RUN.into(), PRODUCT_NAME, value)]);
    }
    let name = HSTRING::from(PRODUCT_NAME);
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN), &name) } {
        ERROR_FILE_NOT_FOUND => Ok(false),
        other => other.ok().map(|()| true).map_err(|e| e.message()),
    }
}

/// 設定の `explorer_menu` と今の言語で、エクスプローラの右クリックのメニューを書き直すか消す。
/// ストア版は HKCU に書かない。メニューはマニフェストの DLL が出し、同じ設定ファイルを読んで消す。
pub fn apply_explorer_menu() {
    let on = settings().explorer_menu;
    if is_store() {
        eprintln!("explorer menu: {on} (store build, manifest)");
        return;
    }
    match set_explorer_menu(on) {
        Ok(true) => eprintln!("explorer menu: {on} (written, SHChangeNotify sent)"),
        Ok(false) => eprintln!("explorer menu: {on} (unchanged, no SHChangeNotify)"),
        Err(e) => eprintln!("explorer menu: failed: {e}"),
    }
}

/// `HKCU\Software\Classes\SystemFileAssociations\<種類>\shell\<製品名>` を `enabled` に合わせる。
/// 種類は `explorer_menu_kinds`。`image` と `video` は PerceivedType なので PNG・JPEG・GIF や MP4・MOV などに
/// まとめて出る (Win11 では「その他のオプションを確認」の先)。
/// 書き換えたときだけ `SHCNE_ASSOCCHANGED` を送り、Explorer に関連付けを読み直させる。
/// 戻り値は「書き換えたか」。値が同じなら書かず送らない (起動のたびに Explorer のキャッシュを捨てさせない)。
fn set_explorer_menu(enabled: bool) -> Result<bool, String> {
    let changed = write_explorer_menu(enabled)?;
    if changed {
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
    Ok(changed)
}

/// 右クリックのメニューを書く `SystemFileAssociations` の下の鍵。動画は PerceivedType の `video` に加えて
/// 拡張子ごとにも書く: 2026-11-18 ALICE で `video` の鍵だけでは `.mp4`・`.mov` に項目が出ず、`.mp4` の鍵では出た。
/// その机では HKCU の `Classes\.mp4`・`.mov` を VLC が PerceivedType なしで書いていた。原因はそれと見ているが、
/// 対照 (HKCU の鍵が無い動画の拡張子) が無く確かめていない。
/// 同じ名前の動詞は Explorer が 1 つにまとめる (`.png` と `image` の両方に書いても 1 行だった)。
fn explorer_menu_kinds() -> impl Iterator<Item = String> {
    ["image", "video"]
        .into_iter()
        .map(String::from)
        .chain(video::EXTENSIONS.iter().map(|e| format!(".{e}")))
}

/// 戻り値は「変えたか」。消すときは鍵が無ければ変えていない。
fn write_explorer_menu(enabled: bool) -> Result<bool, String> {
    let mut changed = false;
    for kind in explorer_menu_kinds() {
        let key = format!(r"Software\Classes\SystemFileAssociations\{kind}\shell\{PRODUCT_NAME}");
        changed |= unsafe {
            if !enabled {
                match RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) {
                    ERROR_FILE_NOT_FOUND => false,
                    other => other.ok().map(|()| true).map_err(|e| e.message())?,
                }
            } else {
                let exe = std::env::current_exe().map_err(|e| e.to_string())?;
                let mut command = OsString::from("\"");
                command.push(exe.as_os_str());
                command.push("\" --open \"%1\"");
                let label = OsString::from(strings().explorer_verb.replace("{app}", PRODUCT_NAME));
                set_values(&[
                    (key.clone(), "MUIVerb", label),
                    (key.clone(), "Icon", exe.into_os_string()),
                    (format!(r"{key}\command"), "", command),
                ])?
            }
        };
    }
    Ok(changed)
}

/// `ms-screenclip:` の受け口を HKCU に書く。Windows の「既定のアプリ > リンクの種類」の
/// MS-SCREENCLIP に Manent が候補として出るだけで、既定はユーザーが選ぶまで Snipping Tool のまま。
/// 既定にすると PrintScreen と Win+Shift+S で `"<exe>" "ms-screenclip:///?source=…"` が起動する
/// (2026-11-08 RTX 4070 の机で実測)。exe の場所が変わっても追うよう、起動のたびに比べて違えば書き直す。
/// 戻り値は「書いたか」。ストア版は書かない (受け口はマニフェストの `uap3:Protocol`)。
fn write_screenclip_handler() -> Result<bool, String> {
    if is_store() {
        return Ok(false);
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let caps = format!(r"Software\{PRODUCT_NAME}\Capabilities");
    let prog = format!(r"Software\Classes\{PRODUCT_NAME}.ScreenClip");
    let mut command = OsString::from("\"");
    command.push(exe.as_os_str());
    command.push("\" \"%1\"");
    let name = OsString::from(PRODUCT_NAME);
    set_values(&[
        (caps.clone(), "ApplicationName", name.clone()),
        (
            format!(r"{caps}\URLAssociations"),
            "ms-screenclip",
            OsString::from(format!("{PRODUCT_NAME}.ScreenClip")),
        ),
        (
            r"Software\RegisteredApplications".into(),
            PRODUCT_NAME,
            caps.into(),
        ),
        (prog.clone(), "", OsString::from("URL:ms-screenclip")),
        (format!(r"{prog}\Application"), "ApplicationName", name),
        (format!(r"{prog}\DefaultIcon"), "", exe.into_os_string()),
        (format!(r"{prog}\shell\open\command"), "", command),
    ])
}

/// `ms-screenclip:` の既定が Manent か。ユーザーが既定のアプリで選んでも `UserChoice` の ProgId は
/// AppX のままだったが、`AssocQueryString` は選んだ ProgId を返した (2026-11-08 RTX 4070 の机)。
/// ストア版の ProgId は `AppX<hash>` で名前から分からないので、AppUserModelID
/// (`<PackageFamilyName>!App`) の family を自分の family と比べる (2026-11-24 実測)。
pub fn screenclip_is_ours() -> bool {
    let query = |what| {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        unsafe {
            AssocQueryStringW(
                ASSOCF_IS_PROTOCOL,
                what,
                w!("ms-screenclip"),
                PCWSTR::null(),
                Some(windows::core::PWSTR(buf.as_mut_ptr())),
                &mut len,
            )
        }
        .ok()
        .ok()?;
        Some(String::from_utf16_lossy(
            &buf[..(len as usize).saturating_sub(1).min(buf.len())],
        ))
    };
    if !is_store() {
        return query(ASSOCSTR_PROGID).is_some_and(|p| p == format!("{PRODUCT_NAME}.ScreenClip"));
    }
    let mut family = [0u16; 128];
    let mut len = family.len() as u32;
    if unsafe {
        GetCurrentPackageFamilyName(&mut len, Some(windows::core::PWSTR(family.as_mut_ptr())))
    } != windows::Win32::Foundation::ERROR_SUCCESS
    {
        return false;
    }
    let family = String::from_utf16_lossy(&family[..(len as usize).saturating_sub(1).min(128)]);
    query(ASSOCSTR_APPID).is_some_and(|id| id.split('!').next() == Some(family.as_str()))
}

/// (HKCU 下のキー, 値の名前, 文字列) を REG_SZ で書く。今の値と同じものは書かない。
/// 戻り値は「1 つでも書いたか」。
fn set_values(values: &[(String, &str, OsString)]) -> Result<bool, String> {
    let mut wrote = false;
    unsafe {
        for (sub, name, value) in values {
            let (sub, name) = (HSTRING::from(sub.as_str()), HSTRING::from(*name));
            let wide: Vec<u16> = value.encode_wide().chain([0]).collect();
            // 1 文字多く読める大きさで読む。長い値は ERROR_MORE_DATA、短い値は size で違いが分かる。
            let mut buf = vec![0u16; wide.len() + 1];
            let mut size = (buf.len() * 2) as u32;
            let same = RegGetValueW(
                HKEY_CURRENT_USER,
                &sub,
                &name,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut size),
            )
            .is_ok()
                && size as usize == wide.len() * 2
                && buf[..wide.len()] == wide[..];
            if same {
                continue;
            }
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &sub,
                &name,
                REG_SZ.0,
                Some(wide.as_ptr().cast()),
                (wide.len() * 2) as u32,
            )
            .ok()
            .map_err(|e| e.message())?;
            wrote = true;
        }
    }
    Ok(wrote)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_owned_transfers_or_drops_once() {
        use std::sync::{Arc, atomic::AtomicUsize};

        struct Payload(Arc<AtomicUsize>);
        impl Drop for Payload {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let mut msg = MSG::default();
        let id = WM_APP + 0x4af;
        unsafe {
            let _ = PeekMessageW(&mut msg, None, id, id, PM_NOREMOVE);
        }
        // A null destination posts to the calling thread's private queue.
        post_owned(HWND::default(), id, Payload(drops.clone()));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert!(unsafe { PeekMessageW(&mut msg, None, id, id, PM_REMOVE) }.as_bool());
        assert_eq!(msg.wParam.0, 0);
        drop(unsafe { Box::from_raw(msg.lParam.0 as *mut Payload) });
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        post_owned(HWND((-12345isize) as _), id, Payload(drops.clone()));
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    /// 本物の HKCU に書く。同じ値は書かない (起動のたびの書き込みと SHChangeNotify を止める根拠)。
    #[test]
    fn set_values_writes_only_on_change() {
        let root = format!(
            r"Software\{PRODUCT_NAME}-test-set-values-{}",
            std::process::id()
        );
        let sub = format!(r"{root}\k");
        let v = |s: &str| [(sub.clone(), "", OsString::from(s))];
        // (値, 書いたか): 初回・同じ・長く・短く・同じ・空。
        let rows = [
            ("abc", true),
            ("abc", false),
            ("abcd", true),
            ("ab", true),
            ("ab", false),
            ("", true),
            ("", false),
        ];
        let got: Vec<_> = rows.iter().map(|(s, _)| set_values(&v(s))).collect();
        let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(root)) };
        for ((s, want), got) in rows.iter().zip(got) {
            assert_eq!(got, Ok(*want), "{s:?}");
        }
    }

    #[test]
    fn open_arg_table() {
        let rows: [(&[&str], Option<&str>); 5] = [
            (
                &["--open", r"C:\My Pictures\a b.png"],
                Some(r"C:\My Pictures\a b.png"),
            ),
            (&["--open"], None),
            (&[], None),
            (&["--probe", "--open", "x.png"], None),
            (&["x.png", "--open"], None),
        ];
        for (args, want) in rows {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            assert_eq!(open_arg(&args), want.map(PathBuf::from), "{args:?}");
        }
    }

    #[test]
    fn clip_arg_table() {
        let rows: [(&[&str], bool); 6] = [
            (&["ms-screenclip:///?source=PrintScreen"], true),
            (&["MS-ScreenClip:///?source=HotKey"], true),
            (&["ms-screenclip:"], true),
            (&["--open", "ms-screenclip:x"], false),
            (&["ms-screen"], false),
            // 14 バイト目が文字の途中に来る引数でも落ちない。
            (&["あいうえおか.png"], false),
        ];
        for (args, want) in rows {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            assert_eq!(clip_arg(&args), want, "{args:?}");
        }
    }

    #[test]
    fn place_table() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1000,
            bottom: 800,
        };
        let pt = |x, y| POINT { x, y };
        // (w, h, マウス, 左上): 中心に置く・下端と左端・右端と上端に寄せる・大きすぎれば左上。
        let rows = [
            (100, 50, pt(500, 400), pt(450, 375)),
            (100, 50, pt(10, 790), pt(0, 750)),
            (100, 50, pt(990, 5), pt(900, 0)),
            (1500, 900, pt(500, 400), pt(0, 0)),
        ];
        for (w, h, at, want) in rows {
            let got = place(w, h, at, work);
            assert_eq!((got.x, got.y), (want.x, want.y), "{w}x{h} at {at:?}");
        }
    }

    #[test]
    fn duplicate_of_table() {
        let texts = ["Ctrl+Alt+Shift+S", "", "Ctrl+F3"];
        // (i, text, want)
        let rows = [
            (1, "Ctrl+Alt+Shift+S", Some(0)),
            (1, "Shift+Ctrl+Alt+S", Some(0)),
            (0, "Ctrl+Alt+Shift+S", None),
            (0, "", None),
            (1, "F13", None),
            (1, "Ctrl+F3", Some(2)),
            (2, "Ctrl+F3", None),
        ];
        for (i, text, want) in rows {
            assert_eq!(duplicate_of(&texts, i, text), want, "{i} {text:?}");
        }
    }

    #[test]
    fn takeover_action_table() {
        const P: u32 = hotkey::VK_SNAPSHOT;
        // (vk, shift, ctrl, alt, win)
        let rows = [
            ((P, false, false, false, false), Some(Action::Still)),
            ((P, true, false, false, false), Some(Action::Video)),
            ((P, false, false, true, false), None),
            ((P, false, false, false, true), None),
            ((P, false, true, false, false), None),
            ((P, true, true, false, false), None),
            ((P, true, false, true, false), None),
            ((0x53, false, false, false, false), None),
            ((0x53, true, false, false, false), None),
        ];
        for ((vk, shift, ctrl, alt, win), want) in rows {
            assert_eq!(
                takeover_action(vk, shift, ctrl, alt, win),
                want,
                "{vk:#x} s{shift} c{ctrl} a{alt} w{win}"
            );
        }
    }
}
