//! GIF ピン: 録画を止めた位置に出す窓 (静止画ピンと同じ作り: DirectComposition の透過窓、物理 px の 1:1、
//! 枠 1 と影、移動・拡縮・閉じる・最前面)。画像の下端に全体バーの帯を重ね、下に acrylic のトレイ
//! (状態の文・削除のアイコンのボタン・フィルムストリップ) を付ける。
//! ホバーで静止画ピンと同じ並びのツールバー (コピー・今のフレーム・保存 / 注釈 / オプション、拡大率 /
//! 最前面 / 閉じる) を出す。オプションは書き出しの寸法のポップアップ (倍率の一覧) を開く。
//! 注釈は静止画ピンと同じエディタ (`annot_edit`) をホストする。注釈ごとに表示の区間 (保存したフレームの添字)
//! を持ち、注釈モードでは帯を画像から外してトレイのいちばん下の段に付ける (トレイは 108)。
//! 書き出しは元のフレームレートのまま、選んだ倍率で: コピーは一時 .gif を CF_HDROP と `GIF` で載せ、保存は .gif を保存する。

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D_RECT_U};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_LEFT, VK_RIGHT,
    VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::annot::{self, Annot, Doc, History, Span, Tool};
use crate::annot_edit::{self, Choice, Editor, HostRef, Vis};
use crate::capture::Image;
use crate::clip::{AnnotSeg, FrameStore, GifOptions, Rect, scaled_size};
use crate::layout::{local_img, pin_window_rect, place_popup, rescue_rect};
use crate::pin::{
    Lead, Resize, ZOOMS, alt, aspect, create_window, ctrl, draw_group_list, draw_marks,
    edge_cursor, edge_hit, group_list_size, in_pack, lead, lead_items, lead_len, lead_tip, shift,
    toolbar_rect, wheel_zoom, zoom_anchor, zoom_label, zoom_rect, zoom_sel,
};
use crate::record::Recorded;
use crate::settings::{GIF_LIMITS, GIF_SCALES};
use crate::timeline::Timeline;
use crate::traymenu;
use crate::ui::anim::{self, Anim};
use crate::ui::widgets::status::{self, Band, Kind, Status};
use crate::ui::widgets::timeline::{
    BandBtn, BandGeo, band_btn, band_geo, bracket_hit, center_scroll, draw_band, draw_head,
    draw_strip, follow, frame_at, frame_xf, head_extent, strip_hit, strip_items, strip_width,
    thumb_x, visible_frames,
};
use crate::ui::widgets::{
    self, Acrylic, BtnState, Capture, Item, Look, Tooltip, draw_icon, draw_toolbar, toolbar_hit,
    toolbar_layout, tray_icon_button,
};
use crate::ui::{
    self, Palette, Sprite, Style, Surface, contains, cursor, draw_text, fill_round, lparam_point,
    px, rectf, rf, stroke, track_leave, work_area,
};

const PIN_CLASS: PCWSTR = w!("OdileGifPin");
const HUD_CLASS: PCWSTR = w!("OdileGifHud");
const TIMER_PLAY: usize = 1;
const TIMER_TIP: usize = 2;
/// ツールバーを残すかの見回り (ピンの窓に張る)。
const TIMER_BAR: usize = 3;
/// ボタンの遷移のコマ (ツールバーとトレイの窓に張る)。
const TIMER_ANIM: usize = 4;
/// エンコードが長引いたらコピーと保存を無効の見た目にする (ピンの窓に張る)。
const TIMER_BUSY: usize = 5;
/// コピー・保存の帯の刻み (進捗の数・出入り・残す時間。ピンの窓に張る)。帯が出ている間だけ回す。
const TIMER_STATUS: usize = 6;
const STATUS_TICK_MS: u32 = 16;
/// 端のスクロールが始まる帯の幅 (DIP)。
const EDGE_PX: f32 = 32.0;
/// 端の帯へ入った深さ d (DIP、窓の外まで続く) からの速さ: `EDGE_SPEED*d + EDGE_ACCEL*d²` (DIP/秒)、上限つき。
/// 帯の中はゆっくり、窓の外へ出るほど急に速くなる。
const EDGE_SPEED: f32 = 4.0;
const EDGE_ACCEL: f32 = 0.6;
/// 帯の外 (窓の外) へ出た分 o (DIP) に足す `EDGE_OUT*o²`。帯の中の速さは変えずに、外だけ速くする。
const EDGE_OUT: f32 = 2.0;
const EDGE_MAX: f32 = 8000.0;
/// 帯の「見えている範囲」と再生位置の遷移の時間。
const VIS_MS: f32 = 90.0;
/// 短いエンコードでは見た目を変えない (変えるとボタンが一瞬点滅する)。
const BUSY_LOOK_MS: u32 = 400;
/// トレイの削除のボタンの遷移の鍵 (ツールバーの添字と被らない)。
const K_DELETE: usize = 100;
const K_DOCK: usize = 101;
const K_DIFF: usize = 102;
const K_CLEAR: usize = 103;
/// ピンがオフのとき、カーソルが離れてからタイムライン (トレイとシークバー) を隠すまで。
const TIMELINE_HIDE: Duration = Duration::from_millis(1500);

/// 静止画ピンのツールバーと同じ作り。保存の前に「今のフレームをコピー」があり、不透明度の代わりに書き出しのオプション。
/// 注釈は保存の後ろの区切りの右、オプションはその後ろの区切りの右。
/// 注釈モードではエディタの並び (`annot_edit::items`) に替える。
/// 最前面は右クリックのメニュー (`open_menu`) にある。
const ITEMS: [Item; 11] = [
    Item::Tool("copy"),
    Item::Tool("image"),
    Item::Tool("save"),
    Item::Sep,
    Item::Tool("annotate"),
    Item::Sep,
    Item::Tool("sliders"),
    Item::Wide,
    Item::Tool("restore"),
    Item::Sep,
    Item::Tool("close"),
];
const I_COPY: usize = 0;
const I_FRAME: usize = 1;
const I_SAVE: usize = 2;
const I_ANNOTATE: usize = 4;
const I_OPT: usize = 6;
const I_ZOOM: usize = 7;
const I_RESTORE: usize = 8;
const I_CLOSE: usize = 10;
/// 別スレッドのエンコードが終わった (`GifPin::encoding` に結果がある)。
const WM_GIF_DONE: u32 = WM_APP + 1;
/// 帯の遷移の 1 コマ (画面の更新ごとに `tick_on_vsync` の糸が投函する)。
const WM_VIS_FRAME: u32 = WM_APP + 2;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag {
    /// カーソルから画像の左上までのずれと、Alt+ドラッグ (束に入れたまま 1 枚だけ動かす) か。
    Move(POINT, bool),
    /// 画像の縁のドラッグ (縦横比を保つ拡縮)。
    Resize(Resize),
    Seek,
    Select,
    /// トリムの括弧 (true は始め)。
    Trim(bool),
    /// 帯の下の段のつまみ (ストリップのスクロール): 押した x からつまみの中心までのずれ。
    Scroll(i32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TrayHot {
    /// 前のフレームとの差の棒のトグル (通常モードも注釈モードも)。
    Diff,
    /// タイムラインを常に表示するピン。
    Dock,
    /// 区間外の注釈のトグル (注釈モードでピンの場所に出す)。
    Ghost,
    /// フレームの範囲を外す。
    Clear,
    Delete,
    Strip,
    /// 選んだ注釈の区間が窓の外にあるときの、窓の端の印。
    Edge,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    Tray,
    Tip,
    Bar,
    Pop,
    List,
}

struct GifPin {
    hwnd: HWND,
    surface: Surface,
    /// 再生中の再生位置の印だけを載せる面 (`surface` の手前)。DComp が動かすので、画面の更新ごとに描かない。
    /// 作れなければ `None` で、印は帯と一緒に画面の更新ごとに描く (前の描き方)。
    head: Option<Sprite>,
    /// 注釈モードのトレイの帯の印を載せる面 (`tray.surface` の手前)。役目は `head` と同じ。
    tray_head: Option<Sprite>,
    /// 録画後は書き換えない。エンコードのスレッドと共有する。
    store: Arc<FrameStore>,
    tl: Timeline,
    thumbs: Vec<Vec<u8>>,
    thumb_size: (u32, u32),
    w: u32,
    h: u32,
    bitmap: ID2D1Bitmap1,
    /// `bitmap` に入っているフレーム。
    shown: usize,
    /// 復元済みのフレームの画素と、その番号。次のフレームは差分だけ当てる。注釈のモザイクの元。
    frame: Image,
    decoded: Option<usize>,
    /// 注釈のモザイクの升の bitmap (`frame` の番号が鍵)。
    mosaics: annot::MosaicCache,
    /// 巻き戻し用に先に復元したフレーム (先頭の番号と画素)。差分は前へしか当てられないため。
    back: Option<(usize, Vec<Vec<u8>>)>,
    /// 最後に描いたタイムラインの状態。同じなら `update` は描かない。
    painted: Option<Painted>,
    /// サムネイルのビットマップ。描くときに初めて作り、以後は使い回す (全 HUD が同じ D2D デバイス)。
    thumb_bmps: RefCell<Vec<Option<ID2D1Bitmap1>>>,
    /// 画面上の画像の矩形 (物理 px、拡縮後)。
    img: RECT,
    /// 出したときの位置と倍率。
    home: crate::pin::Home,
    zoom: f32,
    s: f32,
    /// 影を描き置いた bitmap (`paint_pin` が大きさと s で作り直す)。
    shadow: RefCell<Option<ui::ShadowBitmap>>,
    drag: Option<Drag>,
    /// 再生中: 直前の刻みの時刻と、使い残した時間。
    playing: Option<(Instant, Duration)>,
    /// ループ再生 (既定でオン)。オフは最後のフレームで止まる。
    looping: bool,
    /// 帯のボタンのホバー。
    play_hover: Option<BandBtn>,
    /// 帯の下の段 (ストリップのスクロールバー) にホバー中。
    rail_hover: bool,
    tray: Acrylic,
    tip: Acrylic,
    bar: Acrylic,
    tray_rect: RECT,
    /// タイムラインを常に表示する (トレイのピン)。オフなら離れて `TIMELINE_HIDE` で隠す。
    dock: bool,
    /// 全体バーに前のフレームとの差の棒を出す (トレイの差のボタン)。このピンにだけ効く。
    diff: bool,
    /// タイムライン (トレイとシークバー) を出している。
    timeline: bool,
    /// カーソルが最後にピン・トレイ・ツールバーの上にいた時刻。
    last_in: Instant,
    scroll: i32,
    tray_hover: Option<TrayHot>,
    tray_pressed: Option<TrayHot>,
    /// ストリップの矩形ドラッグ。
    marquee: Option<Marquee>,
    bar_rect: RECT,
    bar_hover: Option<usize>,
    bar_pressed: Option<usize>,
    /// 書き出しの寸法のポップアップと、倍率の一覧。
    pop: Acrylic,
    list: Acrylic,
    pop_rect: RECT,
    list_rect: RECT,
    pop_open: bool,
    /// `list` の窓をこのドロップダウンの一覧として開いている。
    list_open: Option<Dd>,
    /// `list` の窓を拡大率の一覧 (ツールバーの拡大率のボタンの下) として開いている。
    zoom_open: bool,
    /// `list` の窓を束の一覧 (束のピンを閉じるときの一覧。閉じるのボタンの下) として開いている。
    group_open: bool,
    /// この上にいるドロップダウン。
    dd_hover: Option<Dd>,
    list_hover: Option<usize>,
    /// 書き出しの倍率 (%)。`GIF_SCALES` のどれか。
    scale: u32,
    /// 書き出しのファイルサイズの上限 (MB)。`GIF_LIMITS` のどれか。0 は上限なし。
    limit_mb: u32,
    /// ボタンの遷移中の見た目。描く (`&GifPin`) の中で進めるので RefCell。
    anims: RefCell<Anim<(usize, u8)>>,
    /// 帯の遷移のコマを画面の更新ごとに刻む糸の番号。0 は止まっている。
    vsync: Arc<AtomicU32>,
    /// 投函した `WM_VIS_FRAME` がまだ処理されていない。糸は次を投函しない。
    vis_pending: Arc<AtomicBool>,
    topmost: bool,
    /// 端のスクロールの刻み (`edge_pump`) を回している。
    edge_timer: bool,
    /// 端のスクロールの刻みの糸の番号。0 は止まっている。
    edge_gen: Arc<AtomicU32>,
    /// Ctrl+C で作った一時 .gif。ピンを閉じたら消す。
    temp: Vec<PathBuf>,
    /// エンコード中 (busy) の結果の受け口。`Some` の間はコピーと保存を無効にする。
    encoding: Option<mpsc::Receiver<Encoded>>,
    /// エンコードが `BUSY_LOOK_MS` を超えた。コピーと保存を無効の見た目で描く。
    busy_look: bool,
    /// エンコードの進捗 (`pack_progress`)。エンコードのスレッドが書き、帯の刻みが読む。
    progress: Arc<AtomicU64>,
    /// 今のエンコードはコピー (進捗の帯のアイコン)。
    export_copy: bool,
    /// コピー・保存の帯。
    status: Status,
    /// 保存ダイアログが開いている。HUD の窓はダイアログに無効にされないので、自分で押下を捨てる。
    modal: bool,
    /// 注釈 (画像の物理 px)。
    doc: Doc,
    /// 区間と undo の印の列。
    ann: RefCell<Ann>,
    /// 注釈モードの間だけある。
    edit: Option<Editor>,
    /// 区間外の注釈を灰色で出す (トレイのトグル、既定オフ)。注釈モードの間だけ効く。
    ghosts: bool,
    /// 注釈のツールバーの色・線幅・文字の大きさのポップアップ (`pop` の窓を使う) と、そのホバー。
    ann_pop: Option<Choice>,
    ann_hover: Option<usize>,
    /// タスクバーから最小化している。
    minimized: bool,
    /// Ctrl+C で覚えたフレーム (このピンの中でだけ貼る)。
    frame_clip: Option<FrameClip>,
}

/// コピーしたフレーム: そのときの保存したフレーム (貼り付けで差し替わっても残る)、その添字、自分の時間、サムネイル。
struct FrameClip {
    store: Arc<FrameStore>,
    src: Vec<usize>,
    durs: Vec<Duration>,
    thumbs: Vec<Vec<u8>>,
}

/// 注釈の区間と undo の印の列。エディタは `Host::toolbar_changed` (`&self`) の中で手を知らせるので RefCell。
#[derive(Default)]
struct Ann {
    /// `doc.items` と同じ並び。
    spans: Vec<Span>,
    /// フレームの編集と注釈の undo の印の列。
    hist: History,
    /// 最後に合わせたときの `doc.items` と `doc.depth()`。
    snap: Vec<Annot>,
    depth: usize,
}

/// ストリップの矩形ドラッグ: 押した点 (x はストリップの中身の座標、y はトレイの座標) と今の点 (トレイの座標)。
/// 4 px 動くまでは `moved` が偽 (ただのクリック)。
#[derive(Clone, Copy)]
struct Marquee {
    x0: i32,
    y0: i32,
    cur: POINT,
    moved: bool,
    /// Ctrl で始めた、注釈の区間のトグル: なぞったフレームを足す (true) か外す (false)。押したフレームが
    /// 区間に入っていれば外す。None は普通のドラッグ (区間を置き換える)。
    toggle: Option<bool>,
    /// 端のスクロールの前回の時刻と、整数 px に満たない端数。
    last: Instant,
    acc: f32,
}

/// `update` が描いた状態: 今・範囲・トリム・削除の数・再生中・ストリップの矩形ドラッグの今の点。
type Painted = (
    usize,
    Option<(usize, usize)>,
    (usize, usize),
    usize,
    bool,
    Option<(i32, i32)>,
);

thread_local! {
    static PINS: RefCell<Vec<Rc<RefCell<GifPin>>>> = const { RefCell::new(Vec::new()) };
}

fn find(hwnd: HWND) -> Option<Rc<RefCell<GifPin>>> {
    PINS.with(|p| {
        p.try_borrow()
            .ok()?
            .iter()
            .find(|x| x.try_borrow().is_ok_and(|x| x.hwnd == hwnd))
            .cloned()
    })
}

/// `hwnd` が GIF ピンのツールバーなどの窓なら、そのピンの窓。
pub fn hud_owner(hwnd: HWND) -> Option<HWND> {
    find_hud(hwnd).and_then(|(p, _)| p.try_borrow().ok().map(|p| p.hwnd))
}

fn find_hud(hwnd: HWND) -> Option<(Rc<RefCell<GifPin>>, Role)> {
    PINS.with(|p| {
        p.try_borrow().ok()?.iter().find_map(|x| {
            let g = x.try_borrow().ok()?;
            let role = if g.tray.hwnd == hwnd {
                Role::Tray
            } else if g.tip.hwnd == hwnd {
                Role::Tip
            } else if g.bar.hwnd == hwnd {
                Role::Bar
            } else if g.pop.hwnd == hwnd {
                Role::Pop
            } else if g.list.hwnd == hwnd {
                Role::List
            } else {
                return None;
            };
            Some((x.clone(), role))
        })
    })
}

fn offset(r: RECT, x: i32, y: i32) -> RECT {
    RECT {
        left: r.left + x,
        top: r.top + y,
        right: r.right + x,
        bottom: r.bottom + y,
    }
}

/// 録画を `at` (録画した矩形、物理 px) に GIF ピンとして出す。
/// 窓・面・ビットマップを作れなければ (一辺が D2D の上限を超えるなど) `Err` を返し、窓は残さない。
/// `captured` は画面から録ったピン (`pin::Home::blends`)。`band` は出した直後に帯で見せる知らせ (録画を上限で止めた理由)。
pub fn create(
    mut rec: Recorded,
    at: RECT,
    captured: bool,
    band: Option<Band>,
) -> windows::core::Result<()> {
    // 録画も GIF の読み込みもここを通る。以後 push しないので差分の基準を捨てる。
    rec.store.finish();
    let tl = Timeline::new(rec.ts, rec.end);
    let pin = build(
        Arc::new(rec.store),
        tl,
        rec.thumbs,
        rec.thumb_size,
        at,
        captured,
    )?;
    if let Some(band) = band {
        show_status(&pin, band);
    }
    Ok(())
}

/// フレームとタイムラインから GIF ピンを `at` (拡縮前の画像の矩形、物理 px) に出す (`create` と `reopen` の共通)。
fn build(
    store: Arc<FrameStore>,
    tl: Timeline,
    thumbs: Vec<Vec<u8>>,
    thumb_size: (u32, u32),
    at: RECT,
    captured: bool,
) -> windows::core::Result<Rc<RefCell<GifPin>>> {
    widgets::register_class(PIN_CLASS, pin_proc);
    widgets::register_class(HUD_CLASS, hud_proc);
    let (w, h) = (
        (at.right - at.left).max(1) as u32,
        (at.bottom - at.top).max(1) as u32,
    );
    let img = ui::rect_at(
        POINT {
            x: at.left,
            y: at.top,
        },
        w as i32,
        h as i32,
    );
    let hwnd = create_window(PIN_CLASS, pin_window_rect(img, 1.0), "gifpin")?;
    let first = store.frame(0).bgra;
    let n_thumbs = thumbs.len();
    let parts = (|| {
        let surface = Surface::new(hwnd, 1, 1)?;
        let bitmap = ui::bitmap_from_bgra(&surface.ctx, w, h, &first)?;
        let hud = |small| Acrylic::new(HUD_CLASS, small, Capture::Setting);
        let huds = (
            hud(false)?,
            hud(true)?,
            hud(false)?,
            hud(false)?,
            hud(false)?,
        );
        Ok((surface, bitmap, huds))
    })();
    let (surface, bitmap, (tray, tip, mut bar, pop, list)) = match parts {
        Ok(v) => v,
        Err(e) => {
            eprintln!("gifpin: create failed: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return Err(e);
        }
    };
    bar.soft = true;
    let pin = Rc::new(RefCell::new(GifPin {
        hwnd,
        head: surface
            .sprite()
            .inspect_err(|e| eprintln!("gifpin: head sprite failed: {e}"))
            .ok(),
        surface,
        tray_head: tray
            .surface
            .sprite()
            .inspect_err(|e| eprintln!("gifpin: tray head sprite failed: {e}"))
            .ok(),
        tl,
        store,
        thumbs,
        thumb_size,
        w,
        h,
        bitmap,
        shown: 0,
        frame: Image { w, h, bgra: first },
        decoded: Some(0),
        mosaics: Default::default(),
        back: None,
        painted: None,
        thumb_bmps: RefCell::new(vec![None; n_thumbs]),
        img,
        home: crate::pin::Home {
            img,
            zoom: 1.0,
            captured,
        },
        zoom: 1.0,
        s: ui::scale_of(hwnd),
        shadow: RefCell::new(None),
        drag: None,
        playing: None,
        looping: true,
        play_hover: None,
        rail_hover: false,
        tray,
        tip,
        bar,
        tray_rect: RECT::default(),
        scroll: 0,
        tray_hover: None,
        tray_pressed: None,
        dock: true,
        diff: crate::settings().gif_frame_diff,
        timeline: true,
        last_in: Instant::now(),
        marquee: None,
        bar_rect: RECT::default(),
        bar_hover: None,
        bar_pressed: None,
        pop,
        list,
        pop_rect: RECT::default(),
        list_rect: RECT::default(),
        pop_open: false,
        list_open: None,
        zoom_open: false,
        group_open: false,
        dd_hover: None,
        list_hover: None,
        scale: crate::settings().gif_export_scale,
        limit_mb: crate::settings().gif_export_limit_mb,
        anims: RefCell::new(Anim::default()),
        vsync: Arc::new(AtomicU32::new(0)),
        vis_pending: Arc::new(AtomicBool::new(false)),
        topmost: true,
        edge_timer: false,
        edge_gen: Arc::new(AtomicU32::new(0)),
        temp: Vec::new(),
        encoding: None,
        busy_look: false,
        progress: Arc::new(AtomicU64::new(0)),
        export_copy: false,
        status: Status::default(),
        modal: false,
        doc: Doc::default(),
        ann: RefCell::new(Ann::default()),
        edit: None,
        ghosts: false,
        ann_pop: None,
        ann_hover: None,
        minimized: false,
        frame_clip: None,
    }));
    PINS.with(|p| p.borrow_mut().push(pin.clone()));
    crate::pin::retitle();
    apply_rect(&pin);
    crate::pin::show_now(hwnd);
    unsafe {
        // 隠れたツールバーの場所のホバーも見るので、出ていなくても回す。
        SetTimer(Some(hwnd), TIMER_BAR, 100, None);
    }
    crate::force_foreground(hwnd);
    let p = pin.borrow();
    eprintln!(
        "gifpin: {}x{} at ({}, {}), {} frames, {:.2} s, tray {}x{} at ({}, {})",
        w,
        h,
        img.left,
        img.top,
        p.tl.len(),
        p.tl.total().as_secs_f64(),
        p.tray_rect.right - p.tray_rect.left,
        p.tray_rect.bottom - p.tray_rect.top,
        p.tray_rect.left,
        p.tray_rect.top
    );
    let dl = offset(tray_layout(&p).del, p.tray_rect.left, p.tray_rect.top);
    eprintln!(
        "gifpin: tray delete ({}, {})-({}, {})",
        dl.left, dl.top, dl.right, dl.bottom
    );
    drop(p);
    Ok(pin)
}

/// 閉じた GIF ピン。トレイの「閉じたピンを戻す」で出し直す (`crate::pin` が静止画ピンと同じ列に積む)。
pub struct Closed {
    store: Arc<FrameStore>,
    tl: Timeline,
    thumbs: Vec<Vec<u8>>,
    thumb_size: (u32, u32),
    w: u32,
    h: u32,
    img: RECT,
    home: crate::pin::Home,
    zoom: f32,
    topmost: bool,
    doc: Doc,
    ann: Ann,
}

/// 閉じた GIF ピンを、閉じたときの場所・倍率・フレームの編集・注釈 (undo の列も)・最前面のまま出し直す。
/// 再生・クリックの透過・束は戻さない (静止画ピンと同じ)。
pub fn reopen(c: Closed) {
    let at = ui::rect_at(
        POINT {
            x: c.img.left,
            y: c.img.top,
        },
        c.w as i32,
        c.h as i32,
    );
    let pin = match build(c.store, c.tl, c.thumbs, c.thumb_size, at, c.home.captured) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("gifpin: reopen failed: {e}");
            return;
        }
    };
    {
        let mut p = pin.borrow_mut();
        p.home = c.home;
        p.zoom = c.zoom;
        p.img = c.img;
        p.doc = c.doc;
        *p.ann.get_mut() = c.ann;
        frames_changed(&mut p);
    }
    apply_rect(&pin);
    update(&pin);
    if !c.topmost {
        set_topmost(&pin, false);
    }
    eprintln!("gifpin: reopened closed pin");
}

// ---- 置き方 ----

/// 帯の矩形 (画面の物理 px)。注釈モードではトレイのいちばん下の段。
fn band_of(p: &GifPin) -> (RECT, BandGeo) {
    if let Some(b) = tray_layout(p).band {
        let b = offset(b, p.tray_rect.left, p.tray_rect.top);
        return (b, band_geo(b.right - b.left, p.s));
    }
    let g = band_geo(p.img.right - p.img.left, p.s);
    let band = RECT {
        left: p.img.left,
        top: p.img.bottom - g.h,
        right: p.img.right,
        bottom: p.img.bottom,
    };
    (band, g)
}

/// トレイの中の位置 (トレイの左上から)。
#[derive(Debug, PartialEq)]
struct TrayLayout {
    w: i32,
    h: i32,
    /// 前のフレームとの差のトグル: `dock` の左 4。
    diff: RECT,
    /// タイムラインのピン。注釈モードでは同じ場所が区間外の注釈のトグル。`clear` の左 4。
    dock: RECT,
    /// フレームの範囲を外す: `del` の左 4。
    clear: RECT,
    del: RECT,
    view: RECT,
    /// 注釈モードのシークバー (帯) の段。通常は画像の下端に重ねるので無い。
    band: Option<RECT>,
}

fn tray_layout(p: &GifPin) -> TrayLayout {
    tray_layout_for(p.img.right - p.img.left, p.s, p.edit.is_some())
}

/// 削除は 22 × 22 のアイコンのボタン。右辺はトレイの右から 8・上から 4。選択の解除は削除の左 4、ピンはその左 4、差はピンの左 4。
/// 注釈モード (`edit`) は高さ 108 = 状態の段 26 + サムネイルの段 38 + シークバー 44 (GifPinAnnotate のカード)。
fn tray_layout_for(img_w: i32, s: f32, edit: bool) -> TrayLayout {
    let w = img_w.max(px(400.0, s));
    let h = px(if edit { 108.0 } else { 72.0 }, s);
    let bh = px(22.0, s);
    let top = px(4.0, s);
    let dr = w - px(8.0, s);
    let del = RECT {
        left: dr - bh,
        top,
        right: dr,
        bottom: top + bh,
    };
    let clear = offset(del, -(bh + px(4.0, s)), 0);
    let dock = offset(clear, -(bh + px(4.0, s)), 0);
    let diff = offset(dock, -(bh + px(4.0, s)), 0);
    let vt = px(26.0, s);
    let view = RECT {
        left: px(8.0, s),
        top: vt,
        right: w - px(8.0, s),
        bottom: vt + px(if edit { 42.0 } else { 46.0 }, s),
    };
    let band = edit.then(|| RECT {
        left: 0,
        top: px(64.0, s),
        right: w,
        bottom: h,
    });
    TrayLayout {
        w,
        h,
        diff,
        dock,
        clear,
        del,
        view,
        band,
    }
}

fn status_text(n: usize, d: Duration) -> String {
    status_with(crate::strings().frames_status, n, d)
}

fn status_with(form: &str, n: usize, d: Duration) -> String {
    form.replace("{n}", &n.to_string())
        .replace("{s}", &format!("{:.2}", d.as_secs_f64()))
}

/// 窓を画像の矩形と s に合わせて置き、トレイとポップアップも付いて動かして、描き直す。
/// 面の大きさを変えられなければ false (窓は動かさない)。
fn apply_rect(pin: &Rc<RefCell<GifPin>>) -> bool {
    for _ in 0..2 {
        let (hwnd, want) = {
            let mut p = pin.borrow_mut();
            let want = pin_window_rect(p.img, p.s);
            if let Err(e) = p.surface.resize(
                (want.right - want.left) as u32,
                (want.bottom - want.top) as u32,
            ) {
                eprintln!("gifpin: resize failed: {e}");
                return false;
            }
            (p.hwnd, want)
        };
        // 描いてから窓を動かし、すぐ出す (動かしてから描くと、描き終えるまで古い中身が新しい位置に出る)。
        {
            let p = pin.borrow();
            p.surface.hold();
            paint_pin(&p);
            p.surface.align();
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                want.left,
                want.top,
                want.right - want.left,
                want.bottom - want.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        pin.borrow().surface.present();
        let again = {
            let p = pin.borrow();
            let mut now = RECT::default();
            unsafe {
                let _ = GetWindowRect(hwnd, &mut now);
            }
            now != pin_window_rect(p.img, p.s)
        };
        if !again {
            break;
        }
    }
    place_huds(pin);
    let p = pin.borrow();
    paint_tray(&p);
    if p.bar.visible() {
        paint_bar(&p);
        paint_pop(&p);
        paint_zoom_list(&p);
    }
    true
}

/// 移動のドラッグ: 大きさも s も変わらないので、描かずに窓だけを動かし、トレイとツールバーを付いて動かす
/// (中身は窓に付いて動く。付属の窓の中身も位置に依らない)。動いた先で DPI が変われば、
/// WM_DPICHANGED (`set_scale`) が `apply_rect` で描き直す。
fn move_to(pin: &Rc<RefCell<GifPin>>) {
    let (hwnd, want) = {
        let p = pin.borrow();
        (p.hwnd, pin_window_rect(p.img, p.s))
    };
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            want.left,
            want.top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    place_huds(pin);
}

/// s を `dpi` / 96 にする (画像は物理 px のまま)。同じ s なら何もしない。
fn set_scale(pin: &Rc<RefCell<GifPin>>, dpi: u32) {
    let s = dpi as f32 / 96.0;
    let old = std::mem::replace(&mut pin.borrow_mut().s, s);
    if old == s {
        return;
    }
    eprintln!("gifpin: dpi {} -> {dpi}", (old * 96.0).round());
    apply_rect(pin);
}

/// 拡大率がその場で変わった。モニタの DPI を読み直す (WM_DPICHANGED も来るが、`set_scale` は同じ s なら
/// 何もしない)。最小化中の GIF ピンは戻すときに読み直す。
pub fn dpi_changed() {
    let pins: Vec<_> = PINS.with(|p| p.borrow().clone());
    for pin in pins {
        let (hwnd, minimized) = {
            let p = pin.borrow();
            (p.hwnd, p.minimized)
        };
        if !minimized {
            set_scale(&pin, crate::monitor_dpi(hwnd));
        }
    }
}

/// タスクバーのボタンの題に使う、開いている GIF ピンの (窓, 幅, 高さ)。開いた順。
pub fn sizes() -> Vec<(HWND, u32, u32)> {
    PINS.with(|p| {
        p.try_borrow()
            .map(|v| {
                v.iter()
                    .filter_map(|x| x.try_borrow().ok().map(|x| (x.hwnd, x.w, x.h)))
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// タスクバーから最小化した / 戻した (`WM_SIZE`)。最小化でトレイ・ツールバー・ポップアップを消す
/// (タイムラインの表示の設定はそのまま)。戻すときは DPI を読み直して置き直す (`apply_rect` がトレイも出す)。
/// `apply_rect` の `SetWindowPos` も `WM_SIZE` を出すので、状態が変わったときだけ動く。
fn set_minimized(pin: &Rc<RefCell<GifPin>>, min: bool) {
    if std::mem::replace(&mut pin.borrow_mut().minimized, min) == min {
        return;
    }
    let hwnd = pin.borrow().hwnd;
    if min {
        let mut p = pin.borrow_mut();
        set_pop(&mut p, false);
        p.ann_pop = None;
        for a in [&p.tray, &p.tip, &p.bar, &p.pop, &p.list] {
            a.hide_now();
        }
    } else {
        set_scale(pin, crate::monitor_dpi(hwnd));
        apply_rect(pin);
    }
    eprintln!("gifpin: minimized {min}");
    crate::pin::sync_minimized(hwnd, min);
}

/// トレイを画像の下 8 に左を揃えて置く。ツールバーが出ていれば付いて動かす。最小化中は出さない。
fn place_huds(pin: &Rc<RefCell<GifPin>>) {
    if pin.borrow().minimized {
        return;
    }
    let mut p = pin.borrow_mut();
    let s = p.s;
    let lay = tray_layout(&p);
    let work = work_area(p.img);
    let below = p.img.bottom + px(8.0, s);
    let top = if below + lay.h <= work.bottom {
        below
    } else {
        // 下に入らない (画面の下端まである録画): 画像の内側の下端。通常はシークバーの帯の上に置く
        // (注釈モードの帯はトレイの中)。ponytail: 低い画像ではツールバー (内側の右上) と重なりうる。
        let floor = if lay.band.is_some() {
            p.img.bottom
        } else {
            band_of(&p).0.top
        };
        floor.min(work.bottom) - px(8.0, s) - lay.h
    };
    p.tray_rect = ui::rect_at(
        POINT {
            x: p.img.left,
            y: top,
        },
        lay.w,
        lay.h,
    );
    let tr = p.tray_rect;
    if p.timeline {
        p.tray.show_at(tr);
    }
    if p.bar.visible() {
        place_bar(&mut p);
    }
}

/// タイムライン (トレイとシークバー) を出す / 隠す。
fn set_timeline(pin: &Rc<RefCell<GifPin>>, on: bool) {
    let mut p = pin.borrow_mut();
    if p.timeline == on {
        return;
    }
    p.timeline = on;
    if on {
        let tr = p.tray_rect;
        p.tray.show_at(tr);
        paint_tray(&p);
    } else {
        // トレイは帯の不透明度に付いて薄れ、0 で隠れる (`paint_pin`)。
        p.tray_hover = None;
        p.tip.hide();
    }
    paint_pin(&p);
    eprintln!("gifpin: timeline {}", if on { "shown" } else { "hidden" });
}

/// ピンがオフのとき: カーソルがピンの窓・トレイ・ツールバー・ポップアップにいれば出し、
/// 離れて `TIMELINE_HIDE` たったら隠す。ドラッグ中・再生の操作中は残す。
fn timeline_tick(pin: &Rc<RefCell<GifPin>>) {
    let pt = cursor();
    let (hide, show) = {
        let Ok(mut p) = pin.try_borrow_mut() else {
            return;
        };
        let inside = p.drag.is_some()
            || p.marquee.is_some()
            || p.modal
            || contains(&pin_window_rect(p.img, p.s), pt)
            // 消える途中のトレイに戻れば出し直す。
            || (p.tray.on_screen() && contains(&p.tray_rect, pt))
            || (p.bar.visible() && contains(&p.bar_rect, pt))
            || ((p.pop_open || p.ann_pop.is_some()) && contains(&p.pop_rect, pt))
            || ((p.list_open.is_some() || p.zoom_open) && contains(&p.list_rect, pt));
        if inside {
            p.last_in = Instant::now();
        }
        (
            // 注釈モードではいつも出す (区間を直すのに使う)。
            !p.dock
                && p.edit.is_none()
                && p.timeline
                && !inside
                && p.last_in.elapsed() >= TIMELINE_HIDE,
            !p.timeline && (p.dock || inside),
        )
    };
    if hide {
        set_timeline(pin, false);
    } else if show {
        set_timeline(pin, true);
    }
}

fn set_dock(pin: &Rc<RefCell<GifPin>>, on: bool) {
    {
        let mut p = pin.borrow_mut();
        p.dock = on;
        p.last_in = Instant::now();
        paint_tray(&p);
    }
    eprintln!("gifpin: keep timeline {on}");
}

/// ツールバーを静止画ピンと同じ置き方 (上 8 → 下 8 → 内側の右上 8) で置いて出す。
fn place_bar(p: &mut GifPin) {
    p.bar_rect = bar_rect(p);
    let r = p.bar_rect;
    p.bar.show_at(r);
    if p.pop_open {
        place_pop(p);
    }
    if p.zoom_open {
        place_zoom_list(p);
    }
    if p.group_open {
        place_group_list(p);
    }
}

/// 束の選択・束の枠・ツールバーの左端の 1 群が変わった (`pin` の束の操作から): ピンを描き直し、
/// 出ているツールバーを置き直す。ボタンの位置がずれるので、開いたポップアップと一覧は閉じる。
pub fn refresh(hwnd: HWND) {
    let Some(pin) = find(hwnd) else { return };
    let Ok(mut p) = pin.try_borrow_mut() else {
        return;
    };
    paint_pin(&p);
    if p.bar.visible() {
        if p.pop_open {
            set_pop(&mut p, false);
        }
        set_zoom_list(&mut p, false);
        set_group_list(&mut p, false);
        place_bar(&mut p);
        paint_bar(&p);
    }
}

/// ピンだけを描き直す (束の枠の出入り)。
pub fn repaint(hwnd: HWND) {
    if let Some(pin) = find(hwnd)
        && let Ok(p) = pin.try_borrow()
    {
        paint_pin(&p);
    }
}

/// 束のほかのピンのドラッグに付いて動く。
/// グループのホイールの拡縮 (`pin::wheel_group`): `around` を中心にホイールの刻みで拡縮する。
pub fn wheel_zoom_at(hwnd: HWND, delta: i16, around: POINT) {
    let Some(pin) = find(hwnd) else { return };
    let z = pin.borrow().zoom;
    set_zoom(&pin, wheel_zoom(z, delta), around, false);
}

/// 束のツールバーの拡大率 (`pin::zoom_pack`): `around` を中心に今の倍率の `k` 倍にする。
pub fn zoom_by(hwnd: HWND, k: f32, around: POINT) {
    let Some(pin) = find(hwnd) else { return };
    let z = pin.borrow().zoom;
    set_zoom(&pin, z * k, around, false);
}

/// 画面の画像の矩形 (束の枠の重なりを抜く `pin::without_mates`)。
pub fn image_rect(hwnd: HWND) -> Option<RECT> {
    find(hwnd).and_then(|p| p.try_borrow().ok().map(|p| p.img))
}

/// 束のコピー・保存の合成 (`pin::output`): 画面の画像の矩形と、今のフレーム (そのフレームの注釈込み)。
pub fn snapshot(hwnd: HWND) -> Option<(RECT, crate::capture::Image)> {
    let pin = find(hwnd)?;
    let p = pin.try_borrow().ok()?;
    let image = annot::composite_frame(
        &p.frame,
        &p.doc.items,
        &p.ann.borrow().spans,
        &p.tl,
        p.tl.cur,
    );
    Some((p.img, image))
}

pub fn nudge(hwnd: HWND, dx: i32, dy: i32) {
    let Some(pin) = find(hwnd) else { return };
    {
        let mut p = pin.borrow_mut();
        let (w, h) = (p.img.right - p.img.left, p.img.bottom - p.img.top);
        let at = POINT {
            x: p.img.left + dx,
            y: p.img.top + dy,
        };
        p.img = ui::rect_at(at, w, h);
    }
    move_to(&pin);
}

/// 拡大率の一覧をツールバーの下 4 に、左端を拡大率のボタンに揃えて出す (下に入らなければ上 4、
/// 右に入らなければ作業領域に入るまで左へ)。
fn place_zoom_list(p: &mut GifPin) {
    let s = p.s;
    let (layout, _) = toolbar_layout(&items(p), s);
    let (lw, lh) = widgets::list_size(ZOOMS.len(), 0, s);
    let x = p.bar_rect.left + layout[I_ZOOM + lead_off(p)].0;
    p.list_rect = place_popup(x, p.bar_rect, lw, lh, work_area(p.img), s);
    let r = p.list_rect;
    p.list.show_at(r);
}

/// 拡大率の一覧を開く / 閉じる。開くと書き出しのポップアップは閉じる。
fn set_zoom_list(p: &mut GifPin, open: bool) {
    if open {
        if p.pop_open {
            set_pop(p, false);
        }
        set_group_list(p, false);
        p.zoom_open = true;
        p.list_hover = zoom_sel(p.zoom);
        place_zoom_list(p);
        paint_zoom_list(p);
    } else if p.zoom_open {
        p.zoom_open = false;
        p.list_hover = None;
        p.list.hide();
    }
}

/// 束の一覧を開いている GIF ピンがあれば、その一覧を閉じる。閉じたら true (`pin::close_group_lists` から呼ぶ)。
pub fn close_group_list() -> bool {
    let pins: Vec<_> = PINS.with(|p| p.borrow().clone());
    let mut closed = false;
    for pin in pins {
        let Ok(mut p) = pin.try_borrow_mut() else {
            continue;
        };
        if p.group_open {
            set_group_list(&mut p, false);
            paint_bar(&p);
            closed = true;
        }
    }
    closed
}

/// 束の一覧を開く (`Some`) / 閉じる (`list` の窓)。開くとほかのポップアップと一覧は閉じる。
fn set_group_list(p: &mut GifPin, open: bool) {
    if open {
        if p.pop_open {
            set_pop(p, false);
        }
        set_zoom_list(p, false);
        p.group_open = true;
        p.list_hover = None;
        place_group_list(p);
        paint_zoom_list(p);
    } else if p.group_open {
        p.group_open = false;
        p.list_hover = None;
        p.list.hide();
    }
}

/// 束の一覧 (閉じるときの一覧) をツールバーの下 4 に、閉じるのボタンに揃えて出す。
fn place_group_list(p: &mut GifPin) {
    let (lw, lh) = group_list_size(p.s);
    let at = I_CLOSE + lead_off(p);
    let x = p.bar_rect.left + toolbar_layout(&items(p), p.s).0[at].0;
    p.list_rect = place_popup(x, p.bar_rect, lw, lh, work_area(p.img), p.s);
    let r = p.list_rect;
    p.list.show_at(r);
}

/// 拡大率の一覧か束の一覧 (どちらも `list` の窓) を描く。
fn paint_zoom_list(p: &GifPin) {
    let pal = ui::palette();
    if p.group_open {
        let w = p.list_rect.right - p.list_rect.left;
        p.list
            .paint(pal, |ctx| draw_group_list(ctx, p.list_hover, w, pal, p.s));
        return;
    }
    if !p.zoom_open {
        return;
    }
    let labels: Vec<String> = ZOOMS.iter().map(|v| format!("{v}%")).collect();
    let w = p.list_rect.right - p.list_rect.left;
    p.list.paint(pal, |ctx| {
        widgets::draw_list(ctx, &labels, zoom_sel(p.zoom), p.list_hover, w, pal, p.s)
    });
}

/// 書き出しのポップアップのドロップダウン。値は `pop_layout` の矩形の添字。
#[derive(Clone, Copy, PartialEq, Debug)]
enum Dd {
    Scale = 0,
    Limit = 1,
}

impl Dd {
    fn values(self) -> &'static [u32] {
        match self {
            Dd::Scale => &GIF_SCALES,
            Dd::Limit => &GIF_LIMITS,
        }
    }

    fn current(self, p: &GifPin) -> u32 {
        match self {
            Dd::Scale => p.scale,
            Dd::Limit => p.limit_mb,
        }
    }

    fn label(self, v: u32) -> String {
        match (self, v) {
            (Dd::Scale, v) => format!("{v}%"),
            (Dd::Limit, 0) => crate::strings().export_limit_off.into(),
            (Dd::Limit, v) => format!("{v} MB"),
        }
    }
}

/// 書き出しのポップアップの大きさと、その中のドロップダウン (ポップアップの左上から、倍率・サイズ上限の順)。
/// 248 × 134。ドロップダウンは 144 × 32 で、右端は右から 16、上から 42 (見出しの上 14 + 16 + 12) と、その下 12。
fn pop_layout(s: f32) -> (i32, i32, [RECT; 2]) {
    let (w, h) = (px(248.0, s), px(134.0, s));
    let right = w - px(16.0, s);
    let dd = |top: i32| RECT {
        left: right - px(144.0, s),
        top,
        right,
        bottom: top + px(32.0, s),
    };
    (w, h, [dd(px(42.0, s)), dd(px(86.0, s))])
}

/// ポップアップをツールバーの下 4 に、左端をオプションのボタンに揃えて出す (下に入らなければ上 4、
/// 右に入らなければ作業領域に入るまで左へ)。一覧を開いていれば、ドロップダウンの下 4 に右端を揃えて出す。
fn place_pop(p: &mut GifPin) {
    let s = p.s;
    let (layout, _) = toolbar_layout(&items(p), s);
    let work = work_area(p.img);
    // 注釈の色・線幅・文字の大きさは開いたボタン、書き出しはオプションのボタンに揃える。
    let (pw, ph, dd) = pop_layout(s);
    let (anchor, pw, ph) = match p.ann_pop {
        Some(c) => annot_edit::popup_geometry(c, s),
        None => (I_OPT + lead_off(p), pw, ph),
    };
    p.pop_rect = place_popup(
        p.bar_rect.left + layout[anchor].0,
        p.bar_rect,
        pw,
        ph,
        work,
        s,
    );
    let r = p.pop_rect;
    p.pop.show_at(r);
    let (x, y) = (r.left, r.top);
    if p.ann_pop.is_none()
        && let Some(k) = p.list_open
    {
        let dd = dd[k as usize];
        let (lw, lh) = widgets::list_size(k.values().len(), dd.right - dd.left, s);
        let right = x + dd.right;
        let below = y + dd.bottom + px(4.0, s);
        let top = if below + lh <= work.bottom {
            below
        } else {
            y + dd.top - px(4.0, s) - lh
        };
        p.list_rect = RECT {
            left: right - lw,
            top,
            right,
            bottom: top + lh,
        };
        let r = p.list_rect;
        p.list.show_at(r);
    }
}

/// ツールバーの並び: 注釈モードはエディタの並び。
/// ツールバーの並び。注釈モードでなければ、左端に束の 1 群 (あれば) が付く。
fn items(p: &GifPin) -> Vec<Item> {
    if p.edit.is_some() {
        annot_edit::items()
    } else {
        lead_items(p.hwnd, &ITEMS)
    }
}

/// ツールバーの左端の 1 群の数。並びの添字からこれを引くと `ITEMS` の添字。
fn lead_off(p: &GifPin) -> usize {
    if p.edit.is_some() {
        0
    } else {
        lead_len(&items(p))
    }
}

fn bar_rect(p: &GifPin) -> RECT {
    toolbar_rect(p.img, p.s, &items(p), &crate::pin::front_images(p.hwnd))
}

// ---- 描画 ----

fn paint_all(pin: &Rc<RefCell<GifPin>>) {
    let p = pin.borrow();
    paint_pin(&p);
    paint_tray(&p);
    if p.bar.visible() {
        paint_bar(&p);
        paint_pop(&p);
        paint_zoom_list(&p);
    }
}

fn visible(p: &GifPin) -> Option<(usize, usize)> {
    let lay = tray_layout(p);
    let items = strip_items(&p.tl, p.s);
    visible_frames(&items, p.scroll, lay.view.right - lay.view.left)
}

/// 遷移の間、画面の更新 (DwmFlush) ごとに `WM_VIS_FRAME` を投函する。WM_TIMER は 15.6 ms 刻みでカクつく。
/// `vsync` は今の糸の番号 (0 は止まっている)。遷移が終われば `paint_pin` が 0 にし、糸は次の更新で抜ける。
/// 止めてすぐ次の遷移が始まると新しい番号の糸を出し、古い糸は番号が変わったのを見て抜ける。
/// 番号が無いと古い糸が残って糸が増え、投函が列を埋めて入力と WM_TIMER が届かなくなる
/// (2026-11-06、端のスクロールで遷移が毎コマ止まり・始まり、4 ms ごとに投函され、ボタンを離しても止まらなかった)。
fn tick_on_vsync(p: &GifPin) {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    if p.vsync.load(Ordering::Acquire) != 0 {
        return;
    }
    let mine = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
    p.vsync.store(mine, Ordering::Release);
    let (run, pending, hwnd) = (p.vsync.clone(), p.vis_pending.clone(), p.hwnd.0 as usize);
    std::thread::spawn(move || {
        while run.load(Ordering::Acquire) == mine {
            unsafe {
                let _ = DwmFlush();
                // 前の 1 コマが未処理なら投函しない: 再生は遷移と違い続くので、描くのが更新に追い付かないと
                // 列が埋まり、WM_TIMER (再生の刻み) が遅れる。
                if pending.swap(true, Ordering::AcqRel) {
                    if !IsWindow(Some(HWND(hwnd as _))).as_bool() {
                        break;
                    }
                    continue;
                }
                // 窓が閉じていれば投函に失敗する。
                if PostMessageW(Some(HWND(hwnd as _)), WM_VIS_FRAME, WPARAM(0), LPARAM(0)).is_err()
                {
                    pending.store(false, Ordering::Release);
                    break;
                }
            }
        }
    });
}

/// 帯の見えている範囲・再生位置・選んだ範囲・不透明度の、遷移の途中の値。遷移が残っていればコマを刻む。
/// 再生位置が `None` なら印は帯に描かず、5 つ目 (`head_slide` の値) で小さな面に載せて DComp に動かさせる。
type BandAnim = (
    Option<(f32, f32)>,
    Option<f32>,
    Option<(f32, f32)>,
    f32,
    Option<(f32, f32, f32)>,
);

/// 再生中の印の動き: (今の位置, 着く位置, 着くまでの秒)。位置はフレーム (端数)。`t` は今のフレームを出してからの時間。
/// 一周で戻る所と削除した区間の手前では動かさない (今のフレームに置く): 帯を逆向きに滑る・区間の中を通る。
fn head_slide(tl: &Timeline, cur: usize, t: f32) -> (f32, f32, f32) {
    let c = cur as f32;
    let own = tl.own(cur).as_secs_f32();
    if tl.next_play(cur) != cur + 1 || own <= 0.0 {
        return (c, c, 0.0);
    }
    let g = (t / own).clamp(0.0, 1.0);
    (c + g, c + 1.0, (own - t).max(0.0))
}

/// `sprite` は印を載せる小さな面があるか (ピンの帯は `head`、注釈モードのトレイの帯は `tray_head`)。
fn band_anim(p: &GifPin, sprite: bool) -> BandAnim {
    {
        let mut an = p.anims.borrow_mut();
        // 端のスクロール中は遷移させない: 画面の更新ごとの投函 (279 Hz のモニタで 3.9 ms ごと) が
        // UI スレッドを埋め、端のスクロールの刻みが 14〜114 ms に散ってガタつく。範囲は毎刻み動くので跳ばない。
        let m = anim::motion() && !p.edge_timer;
        // 帯のドラッグ中 (シーク・範囲・トリム・つまみ) も遷移させない: ポインタに遅れて付いてくる。
        let m = m
            && !matches!(
                p.drag,
                Some(Drag::Seek | Drag::Select | Drag::Trim(_) | Drag::Scroll(_))
            );
        let vis = visible(p).map(|(a, b)| {
            (
                an.to((usize::MAX, 0), a as f32, VIS_MS, m),
                an.to((usize::MAX, 1), b as f32, VIS_MS, m),
            )
        });
        // タイムラインの出入り (常に表示がオフのとき): 出すのは速く、消すのはゆっくり薄める。
        let (to, ms) = if p.timeline {
            (1.0, anim::SHOW_MS)
        } else {
            (0.0, anim::FADE_OUT_MS)
        };
        let alpha = an.to((usize::MAX, 5), to, ms, anim::motion());
        // 再生中は遷移しない (遅れて見える)。代わりに今のフレームを出してからの時間で次のフレームへ滑らせる:
        // 刻み (フレームの切り替わり) だけで描くと 1 コマずつ跳んでカクつく。
        // 一周で戻る所と削除した区間の手前では滑らせない (戻る・区間の中を通る)。
        // 帯が見えていなければ滑らせない (`paint_pin` は α が 0 の帯を描かない): 画面の更新ごとの描画は絵を変えない。
        // そのときの再生は WM_TIMER の刻み (フレームの切り替わり) だけで描く。
        let cur = p.tl.cur;
        let band_shown = p.timeline || alpha > 0.0;
        let slide = p
            .playing
            .filter(|_| anim::motion() && band_shown)
            .map(|(last, carry)| head_slide(&p.tl, cur, (last.elapsed() + carry).as_secs_f32()));
        let glide = slide.map(|(at, _, _)| at - cur as f32);
        // 印を小さな面に載せるのは帯が薄まっていないときだけ (面の不透明度は帯と別)。コピー・保存の帯に重なる所は
        // `place_head` が切り抜きで外す (小さな面はいちばん手前に出る)。
        let slide = slide.filter(|_| sprite && alpha >= 1.0);
        let head = an.to(
            (usize::MAX, 2),
            cur as f32 + glide.unwrap_or(0.0),
            VIS_MS,
            m && p.playing.is_none(),
        );
        // 選んだ範囲の両端。消えたら鍵を捨て、次に出た範囲はその場から始める。
        let sel = match p.tl.sel {
            Some((a, b)) => Some((
                an.to((usize::MAX, 3), a as f32, VIS_MS, m),
                an.to((usize::MAX, 4), b as f32, VIS_MS, m),
            )),
            None => {
                an.retain(|k| !matches!(k, (usize::MAX, 3 | 4)));
                None
            }
        };
        // 帯が見えていなければ、帯の遷移 (見えている範囲・ボタン) が残っていても刻まない: 描いても絵が変わらない。
        // 遷移は時刻で決まるので、次に帯を出したときにその時点の値から描く。
        // 小さな面に載せた印は DComp が動かすので、再生の滑りだけでは刻まない (フレームの切り替わりで描く)。
        if band_shown && (an.busy() || (glide.is_some() && slide.is_none())) {
            tick_on_vsync(p);
        } else {
            p.vsync.store(0, Ordering::Release);
        }
        (vis, slide.is_none().then_some(head), sel, alpha, slide)
    }
}

fn paint_pin(p: &GifPin) {
    crate::insight_scope!("gif_paint_pin");
    let s = p.s;
    let local = local_img(p.img, p.s);
    let image = rf(local);
    let (_, g) = band_of(p);
    // 見えている範囲と再生位置は滑らかに動く。注釈モードの帯はトレイが描く。
    let anim = p.edit.is_none().then(|| band_anim(p, p.head.is_some()));
    // タイムラインを隠す途中: トレイを帯と同じ不透明度にする。画面の更新ごとに進む (WM_TIMER は再生中に遅れる)。
    if let Some(a) = anim
        .map(|a| a.3)
        .filter(|_| !p.timeline && p.tray.visible())
    {
        if a <= 0.0 {
            p.tray.hide_now();
            p.tray.set_alpha(1.0);
        } else {
            p.tray.set_alpha(a);
        }
    }
    p.surface.draw(|ctx| unsafe {
        // shadow-pin 0 12 34 .42: 標準偏差 17、下へ 12。画像の下には落とさない。
        ui::cached_shadow(
            ctx,
            &p.shadow,
            image,
            17.0 * s,
            ui::rgba(0, 0, 0, 0.42),
            (0.0, px(12.0, s) as f32),
            1.0,
        );
        let fw = stroke(1.0, s) as f32;
        ui::stroke_rect(
            ctx,
            rectf(
                image.left - fw / 2.0,
                image.top - fw / 2.0,
                image.right + fw / 2.0,
                image.bottom + fw / 2.0,
            ),
            fw,
            ui::PIN_FRAME,
        );
        let interp = if p.zoom >= 1.0 {
            D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else {
            D2D1_INTERPOLATION_MODE_LINEAR
        };
        ctx.DrawBitmap(&p.bitmap, Some(&image), 1.0, interp, None, None);
        annot_edit::draw(ctx, p, local, 1.0);
        if let Some(a) = anim.filter(|a| a.3 > 0.0) {
            draw_seek_band(ctx, p, image, local, g.h, a);
        }
        // コピー・保存の帯は最後に描く (低い画像ではシークバーの帯の手前に重なる)。注釈モードでも出す。
        p.status.draw(ctx, image, s);
        draw_marks(ctx, p.hwnd, local, false, ui::palette(), s);
    });
    // 描いた後で印を出し入れする: 止めたときは帯の印が出てから小さな面を隠す。
    let slide = anim.and_then(|a| a.4);
    place_head(p, p.head.as_ref(), image, &g, slide, p.status.rect());
}

/// 再生中の印を小さな面 `sp` に置き、`slide` の時間で次のフレームの位置へ動かす。`None` なら隠す (印は帯が描く)。
/// `area` は帯の左端と下端を持つ矩形で、印はその外に出さない (ピンは画像、トレイは帯の段)。
/// `cover` (コピー・保存の帯) が印の段に重なれば、その分を切り抜きから外す。
fn place_head(
    p: &GifPin,
    sp: Option<&Sprite>,
    area: D2D_RECT_F,
    g: &BandGeo,
    slide: Option<(f32, f32, f32)>,
    cover: Option<D2D_RECT_F>,
) {
    let Some(sp) = sp else { return };
    let s = p.s;
    // 全体バーが狭すぎると帯は印を描かない (`draw_band`)。
    let Some((from, to, secs)) = slide.filter(|_| g.bar_w >= px(8.0, s)) else {
        sp.clip(None);
        return;
    };
    let (hw, hh) = head_extent(s);
    sp.draw(s.to_bits(), (2.0 * hw) as u32, (2.0 * hh) as u32, |ctx| {
        draw_head(ctx, hw, hh, &ui::DARK, s)
    });
    let n = p.tl.len();
    let x = |f: f32| area.left + frame_xf(f, n, g) - hw;
    let y = area.bottom - g.h as f32 + g.seek_cy as f32 - hh;
    sp.slide(x(from), x(to), y, secs);
    sp.clip(Some(head_clip(area, y, y + 2.0 * hh, cover)));
}

/// 印の切り抜き: `area` のうち、印の段 (`top`..`bottom`) に縦で重なる `cover` より左。
/// コピー・保存の帯は右寄せなので、右端を帯の左端にする。重ならなければ `area` のまま。
fn head_clip(area: D2D_RECT_F, top: f32, bottom: f32, cover: Option<D2D_RECT_F>) -> D2D_RECT_F {
    match cover {
        Some(c) if c.top < bottom && c.bottom > top => D2D_RECT_F {
            right: c.left.clamp(area.left, area.right),
            ..area
        },
        _ => area,
    }
}

/// 画像の下端の全体バーの帯。帯は画像の下端から上へ 44。画像の外には描かない。
fn draw_seek_band(
    ctx: &ID2D1DeviceContext,
    p: &GifPin,
    image: D2D_RECT_F,
    local: RECT,
    band_h: i32,
    (vis, head, sel, alpha, _): BandAnim,
) {
    let s = p.s;
    unsafe {
        ctx.PushAxisAlignedClip(&image, D2D1_ANTIALIAS_MODE_ALIASED);
        let fading = alpha < 1.0;
        if fading {
            ctx.PushLayer(
                &D2D1_LAYER_PARAMETERS1 {
                    // 帯の範囲だけ (画像全体の層は大きい GIF で描画を倍にし、再生の刻みを飢えさせた)。
                    contentBounds: rectf(
                        image.left,
                        image.bottom - band_h as f32,
                        image.right,
                        image.bottom,
                    ),
                    maskTransform: ui::identity(),
                    opacity: alpha,
                    ..Default::default()
                },
                None,
            );
        }
        draw_band(
            ctx,
            image.left,
            image.bottom - band_h as f32,
            local.right - local.left,
            &p.tl,
            p.playing.is_some(),
            p.looping,
            p.play_hover,
            vis,
            rail_hot(p),
            head,
            sel,
            None,
            None,
            p.diff.then(|| p.store.diffs()),
            s,
        );
        if fading {
            ctx.PopLayer();
        }
        ctx.PopAxisAlignedClip();
    }
}

fn paint_tray(p: &GifPin) {
    crate::insight_scope!("gif_paint_tray");
    let pal = ui::palette();
    let s = p.s;
    let lay = tray_layout(p);
    let items = strip_items(&p.tl, s);
    let span = ann_span(p);
    let status = match &span {
        // 注釈を選んでいる: 実効の区間 (削除とトリムを除く) の枚数と秒。
        Some(sp) => {
            let (n, d) =
                p.tl.effective(sp.ranges())
                    .fold((0, Duration::ZERO), |(n, d), j| (n + 1, d + p.tl.own(j)));
            status_with(crate::strings().span_status, n, d)
        }
        None => {
            let (n, d) = p.tl.status();
            status_text(n, d)
        }
    };
    let edit = p.edit.is_some();
    let band = lay.band.map(|b| (b, band_anim(p, p.tray_head.is_some())));
    let edge = edge_mark(p);
    let state = |hot: TrayHot, disabled: bool| {
        let on = (hot == TrayHot::Dock && p.dock)
            || (hot == TrayHot::Ghost && p.ghosts)
            || (hot == TrayHot::Diff && p.diff);
        // トレイは押下にホバーを掛けない。
        let pressed = p.tray_pressed == Some(hot);
        BtnState::of((on, disabled, false), p.tray_hover == Some(hot), pressed)
    };
    let (tw_, th_) = p.thumb_size;
    p.tray.paint(pal, |ctx| {
        let row = px(30.0, s) as f32;
        let st = ui::text(&status, Style::NumStrong, s);
        draw_text(
            ctx,
            &st,
            px(12.0, s) as f32,
            ((row - st.h) / 2.0).round(),
            pal.text_primary,
        );
        let (left_icon, left_hot) = if edit {
            ("onion", TrayHot::Ghost)
        } else {
            ("topmost", TrayHot::Dock)
        };
        tray_icon_button(
            ctx,
            lay.diff.left as f32,
            lay.diff.top as f32,
            "diff",
            eased(p, p.tray.hwnd, K_DIFF, state(TrayHot::Diff, false)),
            pal,
            s,
        );
        tray_icon_button(
            ctx,
            lay.dock.left as f32,
            lay.dock.top as f32,
            left_icon,
            eased(p, p.tray.hwnd, K_DOCK, state(left_hot, false)),
            pal,
            s,
        );
        tray_icon_button(
            ctx,
            lay.clear.left as f32,
            lay.clear.top as f32,
            "close",
            eased(
                p,
                p.tray.hwnd,
                K_CLEAR,
                state(TrayHot::Clear, p.tl.sel.is_none()),
            ),
            pal,
            s,
        );
        tray_icon_button(
            ctx,
            lay.del.left as f32,
            lay.del.top as f32,
            "trash",
            eased(
                p,
                p.tray.hwnd,
                K_DELETE,
                state(TrayHot::Delete, !can_delete(p)),
            ),
            pal,
            s,
        );
        let thumb = |i: usize| -> Option<ID2D1Bitmap1> {
            let mut cache = p.thumb_bmps.borrow_mut();
            let slot = cache.get_mut(i)?;
            if slot.is_none() {
                let px_ = p.thumbs.get(i)?;
                *slot = (px_.len() == (tw_ * th_ * 4) as usize)
                    .then(|| ui::bitmap_from_bgra(ctx, tw_, th_, px_).ok())
                    .flatten();
            }
            slot.clone()
        };
        // 矩形ドラッグの枠は描かない: 選んだコマの見た目だけで足りる。
        draw_strip(
            ctx,
            rf(lay.view),
            &items,
            p.scroll,
            &p.tl,
            span.as_ref().map(Span::ranges),
            &thumb,
            pal,
            s,
        );
        if let Some((r, right, f)) = edge {
            draw_edge_mark(ctx, r, right, f, pal, s);
        }
        if let Some((b, (vis, head, sel, _, _))) = band {
            draw_band(
                ctx,
                0.0,
                b.top as f32,
                lay.w,
                &p.tl,
                p.playing.is_some(),
                p.looping,
                p.play_hover,
                vis,
                rail_hot(p),
                head,
                sel,
                span.as_ref().map(Span::ranges),
                Some(pal),
                p.diff.then(|| p.store.diffs()),
                s,
            );
        }
    });
    // 帯の段が無い (注釈モードでない) か、印を帯が描くなら、小さな面を隠す。
    let area = lay.band.map_or(D2D_RECT_F::default(), |b| {
        rectf(0.0, b.top as f32, lay.w as f32, b.bottom as f32)
    });
    let slide = band.and_then(|(_, a)| a.4);
    place_head(
        p,
        p.tray_head.as_ref(),
        area,
        &band_geo(lay.w, s),
        slide,
        None,
    );
}

/// 選んだ注釈の区間。ストリップのドラッグ中は、離したらなる区間 (Ctrl のトグルなら、なぞった所を足すか外した区間)。
/// 複数を選んで区間が混ざっていれば None (範囲を作ると、選んだ注釈がみなその区間に揃う)。
fn ann_span(p: &GifPin) -> Option<Span> {
    let sel = p
        .edit
        .as_ref()
        .map(Editor::sels)
        .filter(|v| !v.is_empty())?;
    let a = p.ann.try_borrow().ok()?;
    let first = a.spans.get(sel[0])?;
    let common = sel
        .iter()
        .all(|&k| a.spans.get(k) == Some(first))
        .then(|| first.clone());
    match (p.marquee, p.tl.sel) {
        (Some(m), Some(r)) if m.moved || m.toggle.is_some() => match m.toggle {
            None => Some(Span::new(r)),
            Some(on) => common.map(|mut sp| {
                sp.set(r, on);
                sp
            }),
        },
        _ => common,
    }
}

/// Shift+クリックで広げる元の区間: 選んだ注釈の区間を外接した範囲。注釈を選んでいなければ None。
fn span_base(p: &GifPin) -> Option<(usize, usize)> {
    let sel = p.edit.as_ref()?.sels();
    let a = p.ann.try_borrow().ok()?;
    sel.iter()
        .filter_map(|&k| a.spans.get(k).map(Span::hull))
        .reduce(|x, y| (x.0.min(y.0), x.1.max(y.1)))
}

/// Ctrl+クリックでフレーム `i` を足すか: 選んだ注釈のどれかの区間に入っていなければ足す (全部に入っていれば外す)。
/// 注釈を選んでいなければ None。
fn toggle_on(p: &GifPin, i: usize) -> Option<bool> {
    let sel = p
        .edit
        .as_ref()
        .map(Editor::sels)
        .filter(|v| !v.is_empty())?;
    let a = p.ann.try_borrow().ok()?;
    Some(
        !sel.iter()
            .all(|&k| a.spans.get(k).is_some_and(|s| s.contains(i))),
    )
}

/// 削除のボタンが効くか: 注釈を選んでいる (注釈を消す) か、範囲がある (フレームを消す)。
fn can_delete(p: &GifPin) -> bool {
    p.edit.as_ref().is_some_and(Editor::any_sel) || p.tl.sel.is_some()
}

/// フレームの範囲を外す (今のフレームは動かさない)。範囲が無ければ何もせず false。
fn clear_frames(pin: &Rc<RefCell<GifPin>>) -> bool {
    {
        let mut p = pin.borrow_mut();
        if p.tl.sel.is_none() {
            return false;
        }
        let cur = p.tl.cur;
        p.tl.seek(cur);
        eprintln!("gifpin: frame selection cleared");
    }
    paint_all(pin);
    true
}

/// 窓の端の印 (トレイの座標)、向き (true は右)、押すと送る先のフレーム。選んだ注釈の区間が丸ごと
/// ストリップの窓の外にあるときだけ。高さ 16、左右の padding 6 と 4 (向きの側が 4)、番号と chevron 12 を gap 2。
/// 縦の中央は窓の上から 14。
fn edge_mark(p: &GifPin) -> Option<(RECT, bool, usize)> {
    let (a, b) = ann_span(p)?.hull();
    let s = p.s;
    let lay = tray_layout(p);
    let items = strip_items(&p.tl, s);
    let (first, last) = visible_frames(&items, p.scroll, lay.view.right - lay.view.left)?;
    let (right, f) = if a > last {
        (true, a)
    } else if b < first {
        (false, b)
    } else {
        return None;
    };
    let t = ui::text(&(f + 1).to_string(), Style::NumSmallStrong, s);
    let w = px(6.0 + 2.0 + 12.0 + 4.0, s) + t.w.ceil() as i32;
    let h = px(16.0, s);
    let top = lay.view.top + px(14.0, s) - h / 2;
    let left = if right {
        lay.view.right - w
    } else {
        lay.view.left
    };
    Some((ui::rect_at(POINT { x: left, y: top }, w, h), right, f))
}

fn draw_edge_mark(ctx: &ID2D1DeviceContext, r: RECT, right: bool, f: usize, pal: &Palette, s: f32) {
    let r = rf(r);
    fill_round(ctx, r, px(4.0, s) as f32, pal.on_fill);
    let t = ui::text(&(f + 1).to_string(), Style::NumSmallStrong, s);
    let ch = px(12.0, s) as f32;
    let (pad_n, pad_c, gap) = (px(6.0, s) as f32, px(4.0, s) as f32, px(2.0, s) as f32);
    let (tx, cx) = if right {
        (r.left + pad_n, r.left + pad_n + t.w + gap)
    } else {
        (r.right - pad_n - t.w, r.left + pad_c)
    };
    let mid = (r.top + r.bottom) / 2.0;
    draw_text(
        ctx,
        &t,
        tx.round(),
        (mid - t.h / 2.0).round(),
        pal.on_content,
    );
    // `chevron-down` を回して左右に向ける (D2D の角度は時計回り)。
    let cy = (mid - ch / 2.0).round();
    let turn = windows_numerics::Matrix3x2::rotation_around(
        if right { -90.0 } else { 90.0 },
        windows_numerics::Vector2 {
            X: cx + ch / 2.0,
            Y: cy + ch / 2.0,
        },
    );
    unsafe {
        let mut old = ui::identity();
        ctx.GetTransform(&mut old);
        ctx.SetTransform(&(turn * old));
        draw_icon(ctx, "chevron-down", cx, cy, ch, pal.on_content);
        ctx.SetTransform(&old);
    }
}

fn paint_bar(p: &GifPin) {
    crate::insight_scope!("gif_paint_bar");
    if let Some(e) = &p.edit {
        paint_ann_bar(p, e.tool);
        return;
    }
    let pal = ui::palette();
    let busy = p.busy_look || p.modal;
    let items = items(p);
    let off = lead_len(&items);
    let bundle = matches!(lead(p.hwnd), Some(Lead::Bundle(_)));
    let packed = in_pack(p.hwnd);
    let state = |i: usize| {
        let hover = p.bar_hover == Some(i);
        // 左端の 1 群: 束のボタンはオンの面、押している間だけオンの押下の面 (押すと束を解く)。
        let pressed = p.bar_pressed == Some(i) && hover;
        let flags = match i.checked_sub(off) {
            None => (bundle, false, false),
            Some(i) => (
                false,
                (busy && matches!(i, I_COPY | I_SAVE))
                    || (i == I_RESTORE && p.home.here(p.img, p.zoom))
                    || (packed && solo_only(i)),
                (i == I_OPT && p.pop_open) || (i == I_ZOOM && p.zoom_open),
            ),
        };
        BtnState::of(flags, hover, pressed)
    };
    let looks: Vec<Look> = (0..items.len())
        .map(|i| eased(p, p.bar.hwnd, i, state(i)))
        .collect();
    let s = p.s;
    p.bar.paint(pal, |ctx| {
        draw_toolbar(ctx, &items, |i| looks[i], pal, s);
        let (layout, _) = toolbar_layout(&items, s);
        let top = px(4.0, s) as f32;
        widgets::label_button(
            ctx,
            layout[I_ZOOM + off].0 as f32,
            top,
            &zoom_label(p.zoom),
            looks[I_ZOOM + off],
            pal,
            s,
        );
    });
}

/// 注釈のツールバー (静止画ピンと同じ並び)。元に戻す・やり直すの可否は undo の印の列から。
fn paint_ann_bar(p: &GifPin, tool: Tool) {
    let pal = ui::palette();
    let s = p.s;
    let items = annot_edit::items();
    let sh = annot_edit::shown(p);
    let (undo, redo) = p
        .ann
        .try_borrow()
        .map_or((false, false), |a| (a.hist.can_undo(), a.hist.can_redo()));
    let state = |i: usize| {
        let hover = p.bar_hover == Some(i);
        let pressed = p.bar_pressed == Some(i) && hover;
        BtnState::of(
            annot_edit::button(i, tool, undo, redo, &sh, p.ann_pop),
            hover,
            pressed,
        )
    };
    let looks: Vec<Look> = (0..items.len())
        .map(|i| eased(p, p.bar.hwnd, i, state(i)))
        .collect();
    p.bar.paint(pal, |ctx| {
        draw_toolbar(ctx, &items, |i| looks[i], pal, s);
        let (layout, _) = toolbar_layout(&items, s);
        annot_edit::draw_slots(
            ctx,
            &layout,
            &sh,
            state(annot_edit::A_COLOR),
            state(annot_edit::A_WIDTH),
            state(annot_edit::A_DECO),
            pal,
            s,
        );
    });
}

/// 書き出しの寸法のポップアップ (と開いていれば一覧) を描く。
/// 見出しは「書き出しの寸法」(`caption`) と書き出し後の寸法 (`num`)、下の段に「倍率」(`body`) とドロップダウン。
fn paint_pop(p: &GifPin) {
    if let Some(c) = p.ann_pop {
        let pal = ui::palette();
        let sh = annot_edit::shown(p);
        let pw = (p.pop_rect.right - p.pop_rect.left) as f32;
        p.pop.paint(pal, |ctx| {
            annot_edit::draw_popup(ctx, c, &sh, p.ann_hover, pw, pal, p.s)
        });
        return;
    }
    if !p.pop_open {
        return;
    }
    crate::insight_scope!("gif_paint_pop");
    let pal = ui::palette();
    let t = crate::strings();
    let s = p.s;
    let (pw, _, dds) = pop_layout(s);
    let (w2, h2) = scaled_size(p.w, p.h, p.scale);
    p.pop.paint(pal, |ctx| {
        let pad = px(16.0, s) as f32;
        let y = px(14.0, s) as f32;
        let title = ui::text(t.export_size, Style::Caption, s);
        draw_text(ctx, &title, pad, y, pal.text_secondary);
        let v = ui::text(&format!("{w2} × {h2}"), Style::Num, s);
        draw_text(ctx, &v, pw as f32 - pad - v.w, y, pal.text_secondary);
        for (k, name) in [(Dd::Scale, t.export_scale), (Dd::Limit, t.export_limit)] {
            let dd = dds[k as usize];
            let row = ui::text(name, Style::Body, s);
            let cy = dd.top as f32 + (((dd.bottom - dd.top) as f32 - row.h) / 2.0).round();
            draw_text(ctx, &row, pad, cy, pal.text_primary);
            let open = p.dd_hover == Some(k) || p.list_open == Some(k);
            let hot = if open { 1.0 } else { 0.0 };
            widgets::dropdown(ctx, rf(dd), &k.label(k.current(p)), hot, pal, s);
        }
    });
    if let Some(k) = p.list_open {
        let labels: Vec<String> = k.values().iter().map(|&v| k.label(v)).collect();
        let sel = k.values().iter().position(|&v| v == k.current(p));
        let w = p.list_rect.right - p.list_rect.left;
        p.list.paint(pal, |ctx| {
            widgets::draw_list(ctx, &labels, sel, p.list_hover, w, pal, s)
        });
    }
}

/// ポップアップを開く / 閉じる。開け閉めのどちらでも一覧は閉じる。
fn set_pop(p: &mut GifPin, open: bool) {
    p.pop_open = open;
    p.list_open = None;
    p.zoom_open = false;
    p.group_open = false;
    p.dd_hover = None;
    p.list_hover = None;
    p.list.hide();
    if !open {
        p.pop.hide();
        eprintln!("gifpin: export popup closed");
        return;
    }
    place_pop(p);
    paint_pop(p);
    let (r, b) = (p.pop_rect, p.bar_rect);
    let dd = pop_layout(p.s).2[Dd::Scale as usize];
    let (w2, h2) = scaled_size(p.w, p.h, p.scale);
    eprintln!(
        "gifpin: export popup {}x{} at bar+({}, {}), bar {}x{}, dropdown {}x{} at ({}, {}), scale {}% -> {w2}x{h2}, limit {} MB",
        r.right - r.left,
        r.bottom - r.top,
        r.left - b.left,
        r.top - b.top,
        b.right - b.left,
        b.bottom - b.top,
        dd.right - dd.left,
        dd.bottom - dd.top,
        dd.left,
        dd.top,
        p.scale,
        p.limit_mb
    );
}

/// 注釈の色・線幅・文字の大きさのポップアップを開く (`Some`) / 閉じる。
fn set_ann_pop(p: &mut GifPin, c: Option<Choice>) {
    p.ann_pop = c;
    p.ann_hover = None;
    if c.is_some() {
        p.tip.hide();
        place_pop(p);
        paint_pop(p);
    } else {
        p.pop.hide();
    }
}

/// ドロップダウンの一覧を開く (`Some`) / 閉じる。
fn set_list(p: &mut GifPin, open: Option<Dd>) {
    p.list_open = open;
    if let Some(k) = open {
        p.list_hover = k.values().iter().position(|&v| v == k.current(p));
        place_pop(p);
        let (r, pr) = (p.list_rect, p.pop_rect);
        eprintln!(
            "gifpin: {k:?} list {}x{} at pop+({}, {})",
            r.right - r.left,
            r.bottom - r.top,
            r.left - pr.left,
            r.top - pr.top
        );
    } else {
        p.list_hover = None;
        p.list.hide();
    }
    paint_pop(p);
}

/// 一覧で倍率かサイズ上限を選んだ: 一覧を閉じて描き直し、次の GIF ピンのために設定へ残す。
fn choose_export(pin: &Rc<RefCell<GifPin>>, k: Dd, v: u32) {
    {
        let mut p = pin.borrow_mut();
        match k {
            Dd::Scale => p.scale = v,
            Dd::Limit => p.limit_mb = v,
        }
        set_list(&mut p, None);
        let (w2, h2) = scaled_size(p.w, p.h, p.scale);
        eprintln!(
            "gifpin: export scale {}% -> {w2}x{h2}, limit {} MB",
            p.scale, p.limit_mb
        );
    }
    crate::update_settings(|s| match k {
        Dd::Scale => s.gif_export_scale = v,
        Dd::Limit => s.gif_export_limit_mb = v,
    });
}

/// ボタン `key` の途中の見た目。遷移が残っていれば `hwnd` にコマのタイマーを張る。
fn eased(p: &GifPin, hwnd: HWND, key: usize, target: BtnState) -> Look {
    let mut a = p.anims.borrow_mut();
    let look = Look::eased(target, key, &mut a, anim::motion());
    // このボタンの遷移だけを見る: `anims` は帯の遷移 (`VIS_MS`) と共有で、`a.busy()` だと再生中のストリップの
    // ページ送りのたびにタイマーでトレイを描き直した (注釈モードの再生 3 秒で約 27 回、t261205-097e)。
    if easing(look, target) {
        unsafe {
            SetTimer(Some(hwnd), TIMER_ANIM, 15, None);
        }
    }
    look
}

/// ボタンの見た目がまだ `target` へ動いている。着く手前の 1/1000 は着いたとみなす (浮動小数の端数でタイマーが止まらないのを防ぐ)。
fn easing(look: Look, target: BtnState) -> bool {
    let t = Look::from(target);
    [look.hover - t.hover, look.press - t.press, look.on - t.on]
        .iter()
        .any(|d| d.abs() > 1e-3)
}

/// 削除 (「削除 Delete」) のツールチップ。
fn show_tray_tip(pin: &Rc<RefCell<GifPin>>) {
    let pal: &Palette = ui::palette();
    let t = crate::strings();
    let mut p = pin.borrow_mut();
    if p.tray_pressed.is_some() {
        return;
    }
    let s = p.s;
    let lay = tray_layout(&p);
    let annot = p.edit.as_ref().is_some_and(Editor::any_sel);
    let (tip, btn) = match p.tray_hover {
        Some(TrayHot::Delete) if annot => (Tooltip::new(t.delete_annot, "Delete", s), lay.del),
        Some(TrayHot::Delete) => (Tooltip::new(t.delete, "Delete", s), lay.del),
        Some(TrayHot::Diff) => (Tooltip::new(t.frame_diff, "", s), lay.diff),
        Some(TrayHot::Clear) => (Tooltip::new(t.clear_frames, "Esc", s), lay.clear),
        Some(TrayHot::Dock) => (Tooltip::new(t.keep_timeline, "", s), lay.dock),
        Some(TrayHot::Ghost) => (Tooltip::new(t.ghost_annots, "", s), lay.dock),
        _ => return,
    };
    let target = offset(btn, p.tray_rect.left, p.tray_rect.top);
    let work = work_area(p.tray_rect);
    tip.show(&mut p.tip, target, work, pal, s);
}

// ---- 操作 ----

/// タイムラインが変わった: 今のフレームを復元し、ストリップを今のフレームに合わせて、全部描き直す。
fn update(pin: &Rc<RefCell<GifPin>>) {
    crate::insight_scope!("gif_update");
    {
        let mut p = pin.borrow_mut();
        let cur = p.tl.cur;
        // 再生の刻み (15 ms) は録画の 1 コマ (30 fps で 33 ms) より短く、シークのドラッグも同じフレームの上を動く。
        // 何も変わっていなければ描かない。
        let sig = (
            cur,
            p.tl.sel,
            p.tl.trim,
            p.tl.deleted.len(),
            p.playing.is_some(),
            p.marquee.map(|m| (m.cur.x, m.cur.y)),
        );
        if p.shown == cur && p.painted == Some(sig) {
            return;
        }
        p.painted = Some(sig);
        if p.shown != cur {
            // `bitmap` へ送る矩形 (`bitmap` は `decoded` のフレームを持っている)。`None` は変化なし。
            let dirty = {
                crate::insight_scope!("gif_decode");
                let backward = p.decoded.is_some_and(|d| cur < d);
                if backward
                    && !p
                        .back
                        .as_ref()
                        .is_some_and(|(a, v)| (*a..*a + v.len()).contains(&cur))
                {
                    // 前のフレームはキーフレームから当て直すしかない。1 度に数枚ぶん復元して続く巻き戻しに使う。
                    // ponytail: 64 MB 固定。大画面で足りなければ間引きの基準点に替える
                    let n = (64 << 20) / p.frame.bgra.len().max(1);
                    p.back = Some(p.store.frames_back(cur, n));
                }
                let q = &mut *p;
                match &q.back {
                    Some((a, v)) if (*a..*a + v.len()).contains(&cur) => {
                        q.frame.bgra.copy_from_slice(&v[cur - a]);
                        Some(Rect {
                            x: 0,
                            y: 0,
                            w: q.w as usize,
                            h: q.h as usize,
                        })
                    }
                    _ => {
                        p.back = None;
                        let mut px_ = std::mem::take(&mut p.frame.bgra);
                        let dirty = p.store.frame_into(cur, &mut px_, p.decoded);
                        p.frame.bgra = px_;
                        dirty
                    }
                }
            };
            p.decoded = Some(cur);
            if let Some(r) = dirty {
                crate::insight_scope!("gif_upload");
                let pitch = p.w * 4;
                let dst = D2D_RECT_U {
                    left: r.x as u32,
                    top: r.y as u32,
                    right: (r.x + r.w) as u32,
                    bottom: (r.y + r.h) as u32,
                };
                let src = &p.frame.bgra[(r.y * p.w as usize + r.x) * 4..];
                if let Err(e) = unsafe {
                    p.bitmap
                        .CopyFromMemory(Some(&dst), src.as_ptr().cast(), pitch)
                } {
                    eprintln!("gifpin: frame upload failed: {e}");
                }
            }
            p.shown = cur;
            let lay = tray_layout(&p);
            let items = strip_items(&p.tl, p.s);
            // ストリップの矩形ドラッグ中と、帯の下の段のつまみのドラッグ中は追わない (跳ぶ)。
            if !p.marquee.is_some_and(|m| m.moved) && !matches!(p.drag, Some(Drag::Scroll(_))) {
                let w = lay.view.right - lay.view.left;
                // 上の段のシーク (押下とドラッグ) は今のフレームを窓の中央に固定する。ほかは見えていれば動かさない。
                p.scroll = if p.drag == Some(Drag::Seek) {
                    center_scroll(&items, w, cur).unwrap_or(p.scroll)
                } else {
                    follow(&items, p.scroll, w, cur, p.playing.is_some())
                };
            }
        }
        // 再生中は毎刻みなので書かない。番号は 1 始まり。
        if p.playing.is_none() {
            let (n, d) = p.tl.status();
            let one = |r: (usize, usize)| (r.0 + 1, r.1 + 1);
            eprintln!(
                "gifpin: frame {} sel {:?} trim {:?} deleted {} status {n} / {:.2} s, export {}",
                cur + 1,
                p.tl.sel.map(one),
                one(p.tl.trim),
                p.tl.deleted.len(),
                d.as_secs_f64(),
                p.tl.export_span().0
            );
        }
    }
    // ツールバーはフレームに依らないので描き直さない (シークと再生の毎コマで要らない)。
    let p = pin.borrow();
    paint_pin(&p);
    paint_tray(&p);
}

fn set_playing(pin: &Rc<RefCell<GifPin>>, on: bool) {
    let mut p = pin.borrow_mut();
    if on == p.playing.is_some() {
        return;
    }
    unsafe {
        if on {
            // 既定の 15.6 ms 刻みでは 33 ms のフレームが 31 / 47 ms に揺れる。再生中だけ 1 ms にする。
            timeBeginPeriod(1);
            // 再生は前へしか進まないので、巻き戻しの先読みは要らない。
            p.back = None;
            // ループしない再生が最後で止まっていれば、トリムの始めから出す。
            if !p.looping && p.tl.cur == p.tl.last_play() {
                p.tl.cur = p.tl.next_play(p.tl.cur);
            }
            p.playing = Some((Instant::now(), Duration::ZERO));
            schedule_play(p.hwnd, p.tl.own(p.tl.cur));
        } else {
            // 帯の印はここから今のフレームへ戻る: 滑らせた印は帯の描いた値より先にいる (帯はフレームの切り替わりでしか描かない)。
            if let Some((last, carry)) = p.playing.filter(|_| anim::motion()) {
                let at = head_slide(&p.tl, p.tl.cur, (last.elapsed() + carry).as_secs_f32()).0;
                p.anims.borrow_mut().to((usize::MAX, 2), at, VIS_MS, false);
            }
            p.playing = None;
            let _ = KillTimer(Some(p.hwnd), TIMER_PLAY);
            timeEndPeriod(1);
        }
    }
    eprintln!("gifpin: play {on} at frame {}", p.tl.cur + 1);
}

fn play_tick(pin: &Rc<RefCell<GifPin>>) {
    {
        let mut p = pin.borrow_mut();
        let Some((last, carry)) = p.playing else {
            return;
        };
        let now = Instant::now();
        let d = now - last + carry;
        if !p.looping && p.tl.in_trim(p.tl.cur) && d >= p.tl.left_from(p.tl.cur) {
            // 最後のフレームを出し切った: そこで止める。
            p.tl.cur = p.tl.last_play();
            drop(p);
            set_playing(pin, false);
            paint_all(pin);
            return;
        }
        let (cur, left) = p.tl.advance(p.tl.cur, d);
        p.tl.cur = cur;
        p.playing = Some((now, left));
        schedule_play(p.hwnd, p.tl.own(cur).saturating_sub(left));
    }
    update(pin);
}

/// 次のフレームの切り替わりに合わせて再生の刻みを張り直す (毎刻み)。
fn schedule_play(hwnd: HWND, wait: Duration) {
    let ms = wait.as_micros().div_ceil(1000).clamp(1, u32::MAX as u128) as u32;
    unsafe {
        SetTimer(Some(hwnd), TIMER_PLAY, ms, None);
    }
}

/// ホバーで出す。もう出ていれば何もしない。
fn show_bar(pin: &Rc<RefCell<GifPin>>) {
    let mut p = pin.borrow_mut();
    if p.bar.visible() {
        return;
    }
    p.bar_hover = None;
    p.bar_pressed = None;
    p.anims.borrow_mut().clear();
    place_bar(&mut p);
    paint_bar(&p);
}

/// ツールバーを残すか: カーソルがピンの窓 (画像と影の余白)・トレイ・ツールバーにある、またはドラッグ中。
fn bar_tick(pin: &Rc<RefCell<GifPin>>) {
    let pt = cursor();
    let Ok(mut p) = pin.try_borrow_mut() else {
        return;
    };
    if !p.bar.visible() {
        // ponytail: 最前面オフでは、ほかのアプリの窓がその場所を覆っていても出る。
        // このアプリの別のピンやツールバーが出ていれば出さない (重なった 2 つが交互に上へ出て震えた)。
        let hit =
            p.drag.is_none() && !p.modal && contains(&bar_rect(&p), pt) && !ui::ours_above(p.hwnd);
        drop(p);
        if hit {
            show_bar(pin);
        }
        return;
    }
    let keep = p.drag.is_some()
        || p.modal
        || p.edit.is_some()
        || p.bar_pressed.is_some()
        || [pin_window_rect(p.img, p.s), p.bar_rect]
            .iter()
            .any(|r| contains(r, pt))
        || (p.timeline && contains(&p.tray_rect, pt))
        || ((p.pop_open || p.ann_pop.is_some()) && contains(&p.pop_rect, pt))
        // 一覧はツールバーとの間の隙間も含める (隙間で消えると、一覧へ動かす途中で閉じる)。
        || ((p.list_open.is_some() || p.zoom_open || p.group_open)
            && contains(&ui::union(p.bar_rect, p.list_rect), pt));
    if !keep {
        p.bar_hover = None;
        p.bar.hide();
        set_zoom_list(&mut p, false);
        set_group_list(&mut p, false);
        if p.pop_open {
            set_pop(&mut p, false);
        }
        if p.tray_hover.is_none() {
            p.tip.hide();
        }
        unsafe {
            let _ = KillTimer(Some(p.bar.hwnd), TIMER_TIP);
        }
    }
}

fn set_topmost(pin: &Rc<RefCell<GifPin>>, on: bool) {
    let mut p = pin.borrow_mut();
    p.topmost = on;
    crate::pin::moving_z(|| ui::set_topmost(p.hwnd, on));
    // トレイ・ツールバー・ツールチップも一緒に下ろす (残すと画像から離れて浮く)。
    for h in [&p.tray, &p.bar, &p.tip, &p.pop, &p.list] {
        h.set_topmost(on);
    }
    eprintln!("gifpin: topmost {on}");
}

/// 閉じるのボタン・Esc: 束のピンなら、閉じるのボタンの下に「このピンだけ閉じる / 束ごと閉じる」の一覧を出す
/// (静止画ピンと同じ)。束でなければ閉じる。ツールバーを出せないときも閉じる。
fn close(pin: &Rc<RefCell<GifPin>>) {
    let hwnd = pin.borrow().hwnd;
    if in_pack(hwnd) && pin.borrow().edit.is_none() {
        show_bar(pin);
        let mut p = pin.borrow_mut();
        if p.bar.visible() {
            // もう一度押すと一覧を閉じる (やめる)。
            let open = !p.group_open;
            set_group_list(&mut p, open);
            paint_bar(&p);
            return;
        }
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

/// 束 (簡易の束も) では押せないボタン (`ITEMS` の添字): 注釈・元の位置に戻す (静止画ピンの `solo_only` と同じ)。
fn solo_only(i: usize) -> bool {
    matches!(i, I_ANNOTATE | I_RESTORE)
}

fn bar_action(pin: &Rc<RefCell<GifPin>>, i: usize) {
    if pin.borrow().edit.is_some() {
        ann_action(pin, i);
        return;
    }
    let off = lead_off(&pin.borrow());
    if i < off {
        // 「束ねる」は束ねる。束のボタンは束を解く (トグル)。
        let hwnd = pin.borrow().hwnd;
        if i == 0 {
            crate::pin::lead_pressed(hwnd);
        }
        return;
    }
    if solo_only(i - off) && in_pack(pin.borrow().hwnd) {
        return;
    }
    match i - off {
        I_COPY => copy(pin),
        I_ANNOTATE => enter_edit(pin),
        I_FRAME => copy_frame(pin),
        I_SAVE => save_as(pin),
        I_OPT => {
            let mut p = pin.borrow_mut();
            let open = !p.pop_open;
            set_pop(&mut p, open);
        }
        I_ZOOM => {
            let mut p = pin.borrow_mut();
            let open = !p.zoom_open;
            set_zoom_list(&mut p, open);
        }
        I_RESTORE => restore(pin),
        I_CLOSE => close(pin),
        _ => {}
    }
}

/// 右クリックのメニューの行 (`None` は区切り)。添字は `menu_action` と揃える。
/// コピー・今のフレームをコピー・保存 / 最前面 / 最小化・閉じる。書き出し中はコピーと保存を押せない (ツールバーと同じ)。
fn menu_rows(busy: bool, topmost: bool) -> Vec<Option<traymenu::Row>> {
    let t = crate::strings();
    let row = |icon, name, key, check, enabled| {
        Some(traymenu::Row {
            name,
            key,
            check,
            enabled,
            icon,
        })
    };
    vec![
        row("copy", t.copy, "Ctrl+C", None, !busy),
        row("image", t.copy_frame, "Ctrl+Shift+C", None, true),
        row("save", t.save, "Ctrl+S", None, !busy),
        None,
        row("topmost", t.topmost, "", Some(topmost), true),
        None,
        row("minimize", t.minimize, "", None, true),
        row("close", t.close, "", None, true),
    ]
}

fn open_menu(pin: &Rc<RefCell<GifPin>>) {
    // 借りたまま開かない (前面を取ると、このピンの窓へメッセージが戻る)。
    let (hwnd, busy, topmost) = {
        let p = pin.borrow();
        (p.hwnd, p.busy_look || p.modal, p.topmost)
    };
    traymenu::popup(cursor(), menu_rows(busy, topmost), hwnd, menu_action);
}

/// メニューの行を実行する (メニューはもう閉じている)。
fn menu_action(hwnd: HWND, i: usize) {
    let Some(pin) = find(hwnd) else { return };
    match i {
        0 => {
            eprintln!("gifpin: menu copy");
            copy(&pin);
        }
        1 => {
            eprintln!("gifpin: menu copy frame");
            copy_frame(&pin);
        }
        2 => {
            eprintln!("gifpin: menu save");
            save(&pin);
        }
        4 => {
            let on = !pin.borrow().topmost;
            eprintln!("gifpin: menu topmost {on}");
            set_topmost(&pin, on);
        }
        6 => {
            // タスクバーからの最小化と同じ経路 (`WM_SIZE` → `set_minimized`): HUD を消し、束のほかのピンも合わせる。
            eprintln!("gifpin: menu minimize");
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
        }
        7 => {
            eprintln!("gifpin: menu close");
            close(&pin);
        }
        _ => {}
    }
}

fn show_bar_tip(pin: &Rc<RefCell<GifPin>>) {
    let pal: &Palette = ui::palette();
    let mut p = pin.borrow_mut();
    let Some(i) = p.bar_hover.filter(|_| {
        p.bar_pressed.is_none()
            && p.ann_pop.is_none()
            && !p.pop_open
            && !p.zoom_open
            && !p.group_open
    }) else {
        return;
    };
    let off = lead_off(&p);
    let (name, key) = match (&p.edit, i.checked_sub(off)) {
        (Some(_), _) => {
            let (n, k) = annot_edit::tip(i, annot_edit::slot_tool(&*p));
            (n.to_string(), k)
        }
        (None, Some(i)) => {
            let (n, k) = bar_tip(i);
            (n.to_string(), k)
        }
        (None, None) => lead(p.hwnd)
            .filter(|_| i == 0)
            .map_or((String::new(), ""), lead_tip),
    };
    if name.is_empty() {
        return;
    }
    let s = p.s;
    let tip = Tooltip::new(&name, key, s);
    let (layout, _) = toolbar_layout(&items(&p), s);
    let (x, bw) = layout[i];
    let top = p.bar_rect.top + px(4.0, s);
    let target = ui::rect_at(
        POINT {
            x: p.bar_rect.left + x,
            y: top,
        },
        bw,
        px(32.0, s),
    );
    let work = work_area(p.bar_rect);
    tip.show(&mut p.tip, target, work, pal, s);
}

/// 通常のツールバーのツールチップの (名前, キー)。
fn bar_tip(i: usize) -> (&'static str, &'static str) {
    let t = crate::strings();
    match i {
        I_COPY => (t.copy, "Ctrl+C"),
        I_FRAME => (t.copy_frame, "Ctrl+Shift+C"),
        I_SAVE => (t.save, "Ctrl+Shift+S"),
        I_ANNOTATE => (t.annotate, ""),
        I_OPT => (t.export_size, ""),
        I_ZOOM => (t.zoom, ""),
        I_RESTORE => (t.restore, ""),
        I_CLOSE => (t.close, "Esc"),
        _ => ("", ""),
    }
}

/// Delete とトレイの削除のボタン: 注釈を選んでいればその注釈を、選んでいなければ範囲のフレームを消す。
fn delete_key(pin: &Rc<RefCell<GifPin>>) {
    let annot = pin.borrow().edit.as_ref().is_some_and(Editor::any_sel);
    if annot {
        annot_edit::delete_selected(&(pin.clone() as HostRef));
    } else {
        delete(pin);
    }
}

fn delete(pin: &Rc<RefCell<GifPin>>) {
    set_playing(pin, false);
    let done = {
        let mut p = pin.borrow_mut();
        let done = p.tl.delete();
        if done {
            p.ann.get_mut().hist.frames();
        }
        done
    };
    let p = pin.borrow();
    eprintln!(
        "gifpin: delete {done}: {} deleted, export {} frames",
        p.tl.deleted.len(),
        p.tl.export_span().0
    );
    drop(p);
    // 今のフレームが変わらなくても、ストリップの並びが変わる。
    pin.borrow_mut().shown = usize::MAX;
    update(pin);
}

/// 別スレッドのエンコードの結果。
struct Encoded {
    /// `true` はコピー (一時 .gif)、`false` は保存。
    copy: bool,
    path: PathBuf,
    bytes: Vec<u8>,
    written: std::io::Result<()>,
    /// サイズ上限まで下げ切っても超えた。
    over: bool,
    /// 上限に合わせて下げた fps と倍率 (下げる段を通ったときだけ)。
    reduced: Option<(u32, u32)>,
    /// 書き出したときの上限 (MB)。
    limit_mb: u32,
}

/// 進捗 (何回目, 書いたフレーム数, そのエンコードのフレーム数) を 1 つの数に詰める (UI スレッドが 1 回で読む)。
fn pack_progress(pass: u32, done: usize, total: usize) -> u64 {
    (u64::from(pass) << 48) | ((done as u64 & 0xFF_FFFF) << 24) | (total as u64 & 0xFF_FFFF)
}

fn unpack_progress(v: u64) -> (u32, usize, usize) {
    (
        (v >> 48) as u32,
        ((v >> 24) & 0xFF_FFFF) as usize,
        (v & 0xFF_FFFF) as usize,
    )
}

/// GIF を別スレッドでエンコードして `path` へ書く。終わったら窓へ `WM_GIF_DONE` を投函する。
/// 窓が先に閉じたら投函は捨てられ、書いたファイルは残る。
fn start_export(pin: &Rc<RefCell<GifPin>>, path: PathBuf, copy: bool) {
    let (tx, rx) = mpsc::channel();
    let progress = Arc::new(AtomicU64::new(pack_progress(1, 0, 0)));
    let (store, opts, limit, limit_mb, (w, h), hwnd) = {
        let p = pin.borrow();
        let base = p.tl.options(None);
        // 注釈の層は D2D (`ui::gfx()`) で描くので、ここ (UI スレッド) で作って渡す。
        let annots = annot::segments(&p.ann.borrow().spans, base.range.clone())
            .into_iter()
            .map(|(frames, on)| {
                let items: Vec<_> = on.iter().map(|&k| p.doc.items[k].clone()).collect();
                AnnotSeg {
                    frames,
                    layer: annot::layer(p.w, p.h, &items),
                    mosaics: annot::mosaic_rects(&items, p.w, p.h),
                }
            })
            .collect();
        let opts = GifOptions {
            scale_pct: p.scale,
            annots,
            ..base
        };
        // 上限は 10 進の MB (trim-shot のサイズ指定と同じ)。
        let limit = (p.limit_mb > 0).then(|| p.limit_mb as usize * 1_000_000);
        // HWND は Send でないので数で渡す。
        (
            p.store.clone(),
            opts,
            limit,
            p.limit_mb,
            (p.w, p.h),
            p.hwnd.0 as isize,
        )
    };
    let prog = progress.clone();
    std::thread::spawn(move || {
        let started = Instant::now();
        let (range, deleted) = (opts.range.clone(), opts.deleted.len());
        let fit = crate::clip::encode_gif_within(&store, opts, limit, &mut |pass, d, n| {
            prog.store(pack_progress(pass, d, n), Ordering::Relaxed)
        });
        let out = scaled_size(w, h, fit.scale_pct);
        eprintln!(
            "gifpin: encoded range {}..{} (1-based {}–{}), {} deleted, decimate {:?}, scale {}% {}x{}, limit {:?}{}: {} bytes in {:.0} ms",
            range.start,
            range.end,
            range.start + 1,
            range.end,
            deleted,
            fit.decimate_fps,
            fit.scale_pct,
            out.0,
            out.1,
            limit,
            if fit.over { " (over)" } else { "" },
            fit.bytes.len(),
            started.elapsed().as_secs_f64() * 1000.0
        );
        let (bytes, over) = (fit.bytes, fit.over);
        let written = std::fs::write(&path, &bytes);
        let failed = written.is_err();
        let _ = tx.send(Encoded {
            copy,
            path: path.clone(),
            bytes,
            written,
            over,
            reduced: fit.reduced_fps.map(|f| (f, fit.scale_pct)),
            limit_mb,
        });
        let posted = unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut _)),
                WM_GIF_DONE,
                WPARAM(0),
                LPARAM(0),
            )
        };
        if posted.is_err() {
            // ピンが先に閉じた: 帯の代わりにトレイのバルーンで知らせる。コピーはクリップボードの持ち主の窓が
            // 無いので載せられない (一時 .gif も消す)。ponytail: 投函の後、処理の前に閉じた分は知らせない。
            let t = crate::strings();
            if copy {
                let _ = std::fs::remove_file(&path);
                crate::notify(crate::tray_hwnd(), t.copy_failed);
            } else if failed {
                crate::notify(crate::tray_hwnd(), t.save_failed);
            } else if over {
                crate::notify(crate::tray_hwnd(), t.export_over_limit);
            }
        }
    });
    let mut p = pin.borrow_mut();
    p.encoding = Some(rx);
    p.progress = progress;
    p.export_copy = copy;
    unsafe {
        SetTimer(Some(p.hwnd), TIMER_BUSY, BUSY_LOOK_MS, None);
    }
}

/// エンコードが長引いた: コピーと保存を無効の見た目に描き直す (Ctrl+C / Ctrl+S の経路でも)。
fn busy_tick(pin: &Rc<RefCell<GifPin>>) {
    let mut p = pin.borrow_mut();
    unsafe {
        let _ = KillTimer(Some(p.hwnd), TIMER_BUSY);
    }
    p.busy_look = p.encoding.is_some();
    if p.busy_look && p.bar.visible() {
        paint_bar(&p);
    }
    if p.busy_look {
        let band = progress_band(&p);
        drop(p);
        show_status(pin, band);
    }
}

fn progress_band(p: &GifPin) -> Band {
    let (pass, done, total) = unpack_progress(p.progress.load(Ordering::Relaxed));
    let op = if p.export_copy { "copy" } else { "save" };
    Band::progress(op, progress_label(pass), done, total)
}

fn progress_label(pass: u32) -> String {
    let t = crate::strings();
    if pass <= 1 {
        t.band_encoding.to_string()
    } else {
        t.band_reencoding.replace("{n}", &pass.to_string())
    }
}

/// 帯の中身を替えて刻みを回す。
fn show_status(pin: &Rc<RefCell<GifPin>>, band: Band) {
    let mut p = pin.borrow_mut();
    eprintln!(
        "gifpin: status {:?} {} {:?} {:?}",
        band.kind, band.label, band.size, band.sub
    );
    p.status.show(band);
    unsafe {
        SetTimer(Some(p.hwnd), TIMER_STATUS, STATUS_TICK_MS, None);
    }
    p.status.tick();
    paint_pin(&p);
}

/// 帯の刻み: 進捗の数を読み、出入りと残す時間を進める。帯が消えたら止める。
fn status_tick(pin: &Rc<RefCell<GifPin>>) {
    let mut p = pin.borrow_mut();
    if p.encoding.is_some() {
        let (pass, done, total) = unpack_progress(p.progress.load(Ordering::Relaxed));
        p.status.set_progress(progress_label(pass), done, total);
    }
    let repaint = p.status.tick();
    if !p.status.active() {
        // エンコード中に別の帯 (「今のフレームをコピー」の結果) が出て消えた: 進捗の帯を出し直す。
        if p.busy_look && p.encoding.is_some() {
            let band = progress_band(&p);
            drop(p);
            show_status(pin, band);
            return;
        }
        unsafe {
            let _ = KillTimer(Some(p.hwnd), TIMER_STATUS);
        }
    }
    if repaint {
        paint_pin(&p);
    }
}

/// 書き出しの結果の帯: 「コピーしました · 0.9 MB」。下げたときと超えたときは 2 行目にその値を出す。
fn result_band(label: &str, e: &Encoded) -> Band {
    let t = crate::strings();
    let values = |text: &str, (fps, scale): (u32, u32)| {
        text.replace("{fps}", &fps.to_string())
            .replace("{scale}", &scale.to_string())
            .replace("{mb}", &e.limit_mb.to_string())
    };
    let sub = e
        .reduced
        .map(|v| values(if e.over { t.band_over } else { t.band_lowered }, v));
    let kind = if e.over { Kind::Warn } else { Kind::Done };
    Band::result(
        kind,
        label,
        Some(status::size_text(e.bytes.len(), e.over)),
        sub,
    )
}

/// エンコードが終わった: コピーならクリップボードへ載せる (所有者の窓が要るので UI スレッドで)。
fn finish_export(pin: &Rc<RefCell<GifPin>>) {
    let Some(e) = pin
        .borrow_mut()
        .encoding
        .take()
        .and_then(|rx| rx.try_recv().ok())
    else {
        return;
    };
    let hwnd = pin.borrow().hwnd;
    let t = crate::strings();
    let failed = |label| Band::result(Kind::Warn, label, None, None);
    let band = match &e.written {
        Err(err) => {
            eprintln!("gifpin: write {} failed: {err}", e.path.display());
            failed(if e.copy {
                t.band_copy_failed
            } else {
                t.band_save_failed
            })
        }
        Ok(()) if e.copy => {
            pin.borrow_mut().temp.push(e.path.clone());
            match crate::export::copy_gif(hwnd, &e.path, &e.bytes) {
                Ok(()) => {
                    eprintln!("gifpin: copied {}", e.path.display());
                    result_band(t.band_copied, &e)
                }
                Err(err) => {
                    eprintln!("gifpin: copy failed: {err}");
                    failed(t.band_copy_failed)
                }
            }
        }
        Ok(()) => {
            eprintln!("gifpin: saved {}", e.path.display());
            result_band(t.band_saved, &e)
        }
    };
    {
        let mut p = pin.borrow_mut();
        unsafe {
            let _ = KillTimer(Some(p.hwnd), TIMER_BUSY);
        }
        if std::mem::take(&mut p.busy_look) && p.bar.visible() {
            paint_bar(&p);
        }
    }
    show_status(pin, band);
}

/// エンコード中か保存ダイアログが開いているなら、コピーと保存は何もしない。
fn busy(pin: &Rc<RefCell<GifPin>>) -> bool {
    let busy = {
        let p = pin.borrow();
        p.encoding.is_some() || p.modal
    };
    if busy {
        eprintln!("gifpin: busy, export ignored");
    }
    busy
}

fn temp_path() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join(crate::PRODUCT_NAME);
    std::fs::create_dir_all(&dir).ok()?;
    let name = crate::export::default_name("gif");
    let stem = name.trim_end_matches(".gif").to_string();
    (1..1000)
        .map(|k| {
            if k == 1 {
                dir.join(&name)
            } else {
                dir.join(format!("{stem} ({k}).gif"))
            }
        })
        .find(|p| !p.exists())
}

fn copy(pin: &Rc<RefCell<GifPin>>) {
    if busy(pin) {
        return;
    }
    let Some(path) = temp_path() else {
        eprintln!("gifpin: no temp folder");
        let t = crate::strings();
        show_status(
            pin,
            Band::result(Kind::Warn, t.band_copy_failed, None, None),
        );
        return;
    };
    start_export(pin, path, true);
}

/// その場保存 (Ctrl+S・メニュー): 設定の保存先とテンプレートの名前で書く。
fn save(pin: &Rc<RefCell<GifPin>>) {
    if busy(pin) {
        return;
    }
    set_playing(pin, false);
    match crate::export::auto_path("gif") {
        Ok(path) => start_export(pin, path, false),
        Err(e) => {
            eprintln!("gifpin: save failed: {e}");
            let t = crate::strings();
            show_status(
                pin,
                Band::result(Kind::Warn, t.band_save_failed, None, None),
            );
        }
    }
}

/// 名前を付けて保存 (Ctrl+Shift+S・ツールバー): 保存ダイアログで先を選ぶ。
fn save_as(pin: &Rc<RefCell<GifPin>>) {
    if busy(pin) {
        return;
    }
    set_playing(pin, false);
    let hwnd = pin.borrow().hwnd;
    let dir = crate::settings().save_dir.clone();
    // 先は先に UI スレッドで聞く (モーダル)。取り消しならエンコードしない。
    // ダイアログが無効にするのはピンの窓だけで、HUD の窓は押せるので `modal` で塞ぐ。
    pin.borrow_mut().modal = true;
    let asked = crate::export::ask_path(hwnd, "gif", dir.as_deref());
    pin.borrow_mut().modal = false;
    match asked {
        Ok(Some(path)) => start_export(pin, path, false),
        Ok(None) => {}
        Err(e) => {
            eprintln!("gifpin: save failed: {e}");
            let t = crate::strings();
            show_status(
                pin,
                Band::result(Kind::Warn, t.band_save_failed, None, None),
            );
        }
    }
}

fn copy_frame(pin: &Rc<RefCell<GifPin>>) {
    crate::insight_scope!("gif_copy_frame");
    let copied = {
        let p = pin.borrow();
        // `frame` は `update` で今のフレームにしてある。注釈はそのフレームで出ている物だけ合成する。
        let image = annot::composite_frame(
            &p.frame,
            &p.doc.items,
            &p.ann.borrow().spans,
            &p.tl,
            p.tl.cur,
        );
        match crate::export::copy(p.hwnd, &image) {
            Ok(()) => {
                eprintln!(
                    "gifpin: copied frame {} ({:.2} s)",
                    p.tl.cur + 1,
                    p.tl.ts[p.tl.cur].saturating_sub(p.tl.ts[0]).as_secs_f64()
                );
                true
            }
            Err(e) => {
                eprintln!("gifpin: copy frame failed: {e}");
                false
            }
        }
    };
    let t = crate::strings();
    let band = if copied {
        Band::result(Kind::Done, t.band_copied, None, None)
    } else {
        Band::result(Kind::Warn, t.band_copy_failed, None, None)
    };
    show_status(pin, band);
}

fn set_zoom(pin: &Rc<RefCell<GifPin>>, zoom: f32, around: POINT, even: bool) {
    // 入力中の文字の欄は画像の位置に重ねてあるので、先に確定する。
    annot_edit::finish_text(&(pin.clone() as HostRef), true);
    let before = {
        let mut p = pin.borrow_mut();
        let before = (p.zoom, p.img);
        let (zoom, img) = zoom_rect(
            (p.w, p.h),
            p.zoom,
            p.img,
            zoom,
            around,
            p.s,
            if even {
                1.0
            } else {
                aspect(p.h, p.zoom, p.img)
            },
        );
        p.zoom = zoom;
        p.img = rescue_rect(img, work_area(img));
        before
    };
    if !apply_rect(pin) {
        let mut p = pin.borrow_mut();
        (p.zoom, p.img) = before;
        return;
    }
    let p = pin.borrow();
    let (w, h) = (p.img.right - p.img.left, p.img.bottom - p.img.top);
    eprintln!("gifpin: zoom {:.3}, image {w}x{h}", p.zoom);
}

/// 出したときの位置と倍率 (`pin::Home`) へ戻す。束 (簡易の束も) では押せない (`solo_only`)。
/// ツールバーは先にその場で消し、戻した先にカーソルがあるときだけ出し直す (静止画ピンと同じ)。
fn restore(pin: &Rc<RefCell<GifPin>>) {
    annot_edit::finish_text(&(pin.clone() as HostRef), true);
    {
        let mut p = pin.borrow_mut();
        p.bar_hover = None;
        p.bar.hide_now();
        p.tip.hide();
        set_zoom_list(&mut p, false);
        set_group_list(&mut p, false);
        if p.pop_open {
            set_pop(&mut p, false);
        }
    }
    let before = {
        let mut p = pin.borrow_mut();
        let before = (p.zoom, p.img);
        (p.zoom, p.img) = (p.home.zoom, p.home.img);
        before
    };
    if !apply_rect(pin) {
        let mut p = pin.borrow_mut();
        (p.zoom, p.img) = before;
        return;
    }
    let over = {
        let p = pin.borrow();
        let pt = cursor();
        contains(&pin_window_rect(p.img, p.s), pt) || contains(&bar_rect(&p), pt)
    };
    if over {
        show_bar(pin);
    }
    eprintln!("gifpin: restored to home");
}

/// 縁のドラッグの途中: 押したときの矩形と倍率から置き直す (静止画ピンと同じ `Resize::at`)。
fn resize_to(pin: &Rc<RefCell<GifPin>>, r: &Resize) {
    let before = {
        let mut p = pin.borrow_mut();
        let (zoom, img) = r.at((p.w, p.h), cursor(), p.s, crate::pin::keep_aspect());
        if img == p.img {
            return;
        }
        let before = (p.zoom, p.img);
        (p.zoom, p.img) = (zoom, img);
        before
    };
    if !apply_rect(pin) {
        let mut p = pin.borrow_mut();
        (p.zoom, p.img) = before;
    }
}

fn scroll_strip(pin: &Rc<RefCell<GifPin>>, delta: i16) {
    {
        let mut p = pin.borrow_mut();
        let lay = tray_layout(&p);
        let items = strip_items(&p.tl, p.s);
        let max = (strip_width(&items) - (lay.view.right - lay.view.left)).max(0);
        let step = px(60.0, p.s) * 3;
        p.scroll = (p.scroll - delta as i32 * step / WHEEL_DELTA as i32).clamp(0, max);
    }
    paint_all(pin);
}

/// 帯の上の押下: 再生のボタン、トリムの括弧、全体バー (Shift で範囲)。帯の外なら `false`。
fn band_down(pin: &Rc<RefCell<GifPin>>, pt: POINT) -> bool {
    let (band, g, s) = {
        let p = pin.borrow();
        let (band, g) = band_of(&p);
        (band, g, p.s)
    };
    if !pin.borrow().timeline || !contains(&band, pt) {
        return false;
    }
    let (x, y) = (pt.x - band.left, pt.y - band.top);
    match band_btn(&g, POINT { x, y }) {
        Some(BandBtn::Play) => {
            let on = pin.borrow().playing.is_none();
            set_playing(pin, on);
            paint_all(pin);
            return true;
        }
        Some(b @ (BandBtn::First | BandBtn::Last)) => {
            // 端へのシークも ←→ と同じく再生を止める。
            set_playing(pin, false);
            {
                let p = &mut *pin.borrow_mut();
                let j = if b == BandBtn::First {
                    0
                } else {
                    p.tl.len() - 1
                };
                p.tl.seek(j);
            }
            update(pin);
            return true;
        }
        Some(BandBtn::Loop) => {
            let mut p = pin.borrow_mut();
            p.looping = !p.looping;
            eprintln!("gifpin: loop {}", p.looping);
            drop(p);
            paint_all(pin);
            return true;
        }
        None => {}
    }
    let slack = px(6.0, s);
    if x < g.bar_x - slack || x > g.bar_x + g.bar_w + slack {
        // 再生のボタンと全体バーの外: ピンの移動にする (低いピンは全面が帯に入る)。
        return false;
    }
    if y >= g.split {
        // 下の段はストリップのスクロールだけ。再生位置は動かさず、再生も止めない。
        // つまみの上はつかんだ位置のずれを持ってドラッグ、レールの空いた所は押した位置のフレームを中央に送り、
        // そのままつまみの中心を押した位置としてドラッグを続ける。
        {
            let mut p = pin.borrow_mut();
            let off = match rail_thumb(&p, &g) {
                Some((l, r)) if (x as f32) >= l && (x as f32) <= r => {
                    x - ((l + r) / 2.0).round() as i32
                }
                _ => {
                    rail_scroll_to(&mut p, x);
                    0
                }
            };
            p.drag = Some(Drag::Scroll(off));
            p.tip.hide();
            eprintln!("gifpin: strip scroll {} (rail)", p.scroll);
        }
        unsafe {
            SetCapture(pin.borrow().hwnd);
        }
        paint_all(pin);
        return true;
    }
    // 再生はどのドラッグでも止める。離しても止めたまま (再び再生するのは Space)。
    let drag = {
        let p = pin.borrow();
        match bracket_hit(x, &p.tl, &g, s) {
            Some(start) => Drag::Trim(start),
            None if shift() => Drag::Select,
            None => Drag::Seek,
        }
    };
    set_playing(pin, false);
    {
        let mut p = pin.borrow_mut();
        let n = p.tl.len();
        p.drag = Some(drag);
        apply_band_drag(&mut p, drag, frame_at(x, n, &g));
    }
    unsafe {
        SetCapture(pin.borrow().hwnd);
    }
    update(pin);
    true
}

fn apply_band_drag(p: &mut GifPin, drag: Drag, i: usize) {
    match drag {
        Drag::Seek => p.tl.seek(i),
        Drag::Select => p.tl.select_to(i),
        Drag::Trim(start) => {
            if start {
                p.tl.set_trim_start(i);
            } else {
                p.tl.set_trim_end(i);
            }
            // Shift: 再生位置も動かした端へ (端のフレームを見ながら合わせる)。押した後に Shift を押しても効く。
            if shift() {
                p.tl.cur = if start { p.tl.trim.0 } else { p.tl.trim.1 };
            }
        }
        Drag::Move(..) | Drag::Resize(_) | Drag::Scroll(_) => {}
    }
}

/// 下の段のつまみ (`thumb_x`、帯の左から)。ストリップに何も見えていなければ無い。
fn rail_thumb(p: &GifPin, g: &BandGeo) -> Option<(f32, f32)> {
    visible(p).map(|(a, b)| thumb_x((a as f32, b as f32), p.tl.len(), g, p.s))
}

/// 帯の下の段の当たり (画面の点): 段の中なら `Some(つまみの上か)`。横は全体バーの左右 6 まで。
fn rail_hit(p: &GifPin, pt: POINT) -> Option<bool> {
    if !p.timeline {
        return None;
    }
    let (band, g) = band_of(p);
    if !contains(&band, pt) {
        return None;
    }
    let (x, y) = (pt.x - band.left, pt.y - band.top);
    let slack = px(6.0, p.s);
    if y < g.split || x < g.bar_x - slack || x > g.bar_x + g.bar_w + slack {
        return None;
    }
    Some(rail_thumb(p, &g).is_some_and(|(l, r)| (x as f32) >= l && (x as f32) <= r))
}

/// 帯の上のカーソル (`c` は画面の座標)。帯の外なら `None`。`band_down` の当たりと同じ分け方:
/// 帯のボタンは指、トリムの括弧とつまみは左右の矢印、上の段のシークと下の段のレールの空きは指、
/// 全体バーの左右の外 (押すとピンを動かす) は矢印。WM_SETCURSOR は WM_MOUSEMOVE より先に来るので、
/// ホバーの印でなく今の位置で測る。
fn band_cursor(p: &GifPin, c: POINT) -> Option<PCWSTR> {
    if !p.timeline {
        return None;
    }
    let (band, g) = band_of(p);
    if !contains(&band, c) {
        return None;
    }
    let (x, y) = (c.x - band.left, c.y - band.top);
    let slack = px(6.0, p.s);
    Some(if band_btn(&g, POINT { x, y }).is_some() {
        IDC_HAND
    } else if x < g.bar_x - slack || x > g.bar_x + g.bar_w + slack {
        IDC_ARROW
    } else if y >= g.split {
        if rail_hit(p, c) == Some(true) {
            IDC_SIZEWE
        } else {
            IDC_HAND
        }
    } else if bracket_hit(x, &p.tl, &g, p.s).is_some() {
        IDC_SIZEWE
    } else {
        IDC_HAND
    })
}

/// 下の段: 帯の左からの x が指すフレーム (削除したフレームはそれを含む `Gap`) を、ストリップの窓の中央に送る。
fn rail_scroll_to(p: &mut GifPin, x: i32) {
    let (_, g) = band_of(p);
    let lay = tray_layout(p);
    let items = strip_items(&p.tl, p.s);
    let f = frame_at(x, p.tl.len(), &g);
    if let Some(to) = center_scroll(&items, lay.view.right - lay.view.left, f) {
        p.scroll = to;
    }
}

/// 下の段をホバー中かドラッグ中: レールは `track`、つまみは高さ 6 の `on-fill`。
fn rail_hot(p: &GifPin) -> bool {
    p.rail_hover || matches!(p.drag, Some(Drag::Scroll(_)))
}

/// 下の段のホバーが変わったら描き直し、入ったらツールチップの時計 (`hwnd` の `TIMER_TIP`) を張る。
/// 時計は止めない: トレイの窓ではボタンのツールチップと同じ時計で、鳴ったときに `rail_hover` を見て分ける。
fn set_rail_hover(pin: &Rc<RefCell<GifPin>>, hwnd: HWND, hover: bool) {
    if std::mem::replace(&mut pin.borrow_mut().rail_hover, hover) == hover {
        return;
    }
    pin.borrow().tip.hide();
    if hover {
        unsafe {
            SetTimer(Some(hwnd), TIMER_TIP, 500, None);
        }
    }
    paint_all(pin);
}

/// 下の段のツールチップ「ストリップの表示範囲」: 帯の上端の 6 上に、つまみの中心に合わせて出す。
fn show_rail_tip(pin: &Rc<RefCell<GifPin>>) {
    let pal: &Palette = ui::palette();
    let mut p = pin.borrow_mut();
    if !p.rail_hover || p.drag.is_some() {
        return;
    }
    let s = p.s;
    let (band, g) = band_of(&p);
    let tip = Tooltip::new(crate::strings().strip_range, "", s);
    let cx = band.left
        + rail_thumb(&p, &g).map_or(g.bar_x + g.bar_w / 2, |(l, r)| {
            ((l + r) / 2.0).round() as i32
        });
    let work = work_area(band);
    let x = (cx - tip.w / 2).clamp(work.left, (work.right - tip.w).max(work.left));
    let y = band.top - px(6.0, s) - tip.h;
    tip.show_at(&mut p.tip, POINT { x, y }, pal, s);
}

fn key_down(pin: &Rc<RefCell<GifPin>>, vk: u16, repeat: bool) {
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    let editing = pin.borrow().edit.is_some();
    match (ctrl, vk) {
        // Ctrl+Shift+C: 今のフレームをコピー (メニュー・ツールバーと同じ)。
        (true, 0x43) if shift() => copy_frame(pin),
        // 注釈モードで選んでいれば注釈のコピー、ほかは GIF のコピー。
        // 注釈を選んでいなければ、フレームの範囲を選んでいればフレーム、ほかは GIF。
        (true, 0x43) => {
            if !(editing && annot_edit::copy_selected(&(pin.clone() as HostRef)))
                && !copy_frames(pin)
            {
                copy(pin);
            }
        }
        (true, 0x56) if editing => {
            annot_edit::paste(&(pin.clone() as HostRef));
        }
        (true, 0x56) => paste_frames(pin),
        // Ctrl+X: 選んでいる注釈を覚えて消す。選んでいなければ何もしない。
        (true, 0x58) if editing => {
            let h = pin.clone() as HostRef;
            if annot_edit::copy_selected(&h) {
                annot_edit::delete_selected(&h);
            }
        }
        // Ctrl+G 束ねる / 束を解く (静止画ピンと同じ)。
        (true, 0x47) if !editing => crate::pin::toggle_group(pin.borrow().hwnd),
        // Ctrl+Z 元に戻す、Ctrl+Y / Ctrl+Shift+Z やり直す (フレームの削除と注釈の 1 本の列)。
        (true, 0x5A) | (true, 0x59) => history(pin, vk == 0x59 || shift()),
        (true, 0x53) if shift() => save_as(pin),
        (true, 0x53) => save(pin),
        // 静止画ピンと同じくカーソルを中心に戻す (左上を基準にすると、拡大で左へ伸びたピンが画面外に出る)。
        (true, 0x30) | (true, 0x60) => set_zoom(pin, 1.0, cursor(), true),
        (false, k) if k == VK_LEFT.0 || k == VK_RIGHT.0 => {
            // コマ送りは再生を止める (再び再生するのは Space)。
            set_playing(pin, false);
            {
                let p = &mut *pin.borrow_mut();
                if shift() {
                    // Shift: 前フレームと差のあるフレームへ飛ぶ (差の棒の表示に関係なく効く)。
                    let diffs = p.store.diffs();
                    p.tl.step_to(k == VK_RIGHT.0, |j| diffs.get(j).is_some_and(|&d| d > 0.0));
                } else {
                    p.tl.step(k == VK_RIGHT.0);
                }
            }
            update(pin);
        }
        (false, k) if k == VK_SPACE.0 => {
            let on = pin.borrow().playing.is_none();
            set_playing(pin, on);
            paint_all(pin);
        }
        (false, k) if k == VK_DELETE.0 => delete_key(pin),
        // Esc の押しっぱなし (lparam の bit 30 = リピート) は何もしない。1 回目で注釈モードを出て、2 回目で閉じてしまう (静止画ピンと同じ)。
        (false, k) if k == VK_ESCAPE.0 && repeat => {}
        // 注釈モードの Esc は注釈の選択を外す。
        (false, k)
            if k == VK_ESCAPE.0 && editing && annot_edit::deselect(&(pin.clone() as HostRef)) =>
        {
            paint_tray(&pin.borrow());
        }
        // 次にフレームの範囲を外す (どちらのモードも)。条件の `clear_frames` が外して描き直す。
        (false, k) if k == VK_ESCAPE.0 && clear_frames(pin) => {}
        // 何も選んでいなければ、注釈モードは終える (ピンは閉じない)。
        (false, k) if k == VK_ESCAPE.0 && editing => leave_edit(pin),
        // Shift+Esc は束ごと閉じる (束でなければ Esc と同じく 1 枚)。
        (false, k)
            if k == VK_ESCAPE.0
                && shift()
                && in_pack(pin.borrow().hwnd)
                && crate::pin::esc_closes() =>
        {
            let hwnd = pin.borrow().hwnd;
            crate::pin::close_group(hwnd);
        }
        // 束の一覧を開いている間の Esc は、一覧だけを閉じる (ピンは閉じない。静止画ピンと同じ)。Shift+Esc は上の腕で束ごと閉じる。
        // 条件の `close_group_lists` が一覧を閉じる。閉じたらこの腕に入らず、下の `_` で終わる。
        // 設定 `esc_closes_pin` がオフなら一覧だけを閉じ、ピンは閉じない。
        (false, k)
            if k == VK_ESCAPE.0 && !crate::pin::close_group_lists() && crate::pin::esc_closes() =>
        {
            close(pin)
        }
        _ => {}
    }
}

/// Ctrl+C: 選んだ範囲の残るフレームを覚える。範囲が無ければ何もせず false。
fn copy_frames(pin: &Rc<RefCell<GifPin>>) -> bool {
    let n = {
        let mut p = pin.borrow_mut();
        let Some((a, b)) = p.tl.sel else {
            return false;
        };
        let src: Vec<usize> = (a..=b).filter(|&i| p.tl.kept(i)).collect();
        if src.is_empty() {
            return false;
        }
        let durs: Vec<Duration> = src.iter().map(|&i| p.tl.own(i)).collect();
        let thumbs = src
            .iter()
            .map(|&i| p.thumbs.get(i).cloned().unwrap_or_default())
            .collect();
        let n = (src.len(), durs.iter().sum());
        p.frame_clip = Some(FrameClip {
            store: p.store.clone(),
            src,
            durs,
            thumbs,
        });
        n
    };
    eprintln!("gifpin: copied {} frames", n.0);
    // GIF のコピーと見分けるため、枚数と時間を添える。
    let t = crate::strings();
    let sub = Some(status_text(n.0, n.1));
    show_status(pin, Band::result(Kind::Done, t.band_copied, None, sub));
    true
}

/// Ctrl+V: 覚えたフレームがあれば、選んだフレームの前と後のどちらに挟むかを聞く。
fn paste_frames(pin: &Rc<RefCell<GifPin>>) {
    if pin.borrow().frame_clip.is_none() {
        return;
    }
    set_playing(pin, false);
    let t = crate::strings();
    let row = |icon, name| {
        Some(traymenu::Row {
            name,
            key: "",
            check: None,
            enabled: true,
            icon,
        })
    };
    let hwnd = pin.borrow().hwnd;
    traymenu::popup(
        cursor(),
        vec![row("first", t.paste_before), row("last", t.paste_after)],
        hwnd,
        |hwnd, i| {
            if let Some(pin) = find(hwnd) {
                insert_frames(&pin, i == 1);
            }
        },
    );
}

/// ストリップの右クリックのメニュー: コピー・前に挿入・後に挿入・削除。
fn strip_menu(pin: &Rc<RefCell<GifPin>>) {
    let t = crate::strings();
    let (hwnd, sel, clip) = {
        let p = pin.borrow();
        (p.hwnd, p.tl.sel.is_some(), p.frame_clip.is_some())
    };
    let row = |icon, name, key, enabled| {
        Some(traymenu::Row {
            name,
            key,
            check: None,
            enabled,
            icon,
        })
    };
    let rows = vec![
        row("copy", t.copy, "Ctrl+C", sel),
        row("first", t.paste_before, "", clip),
        row("last", t.paste_after, "", clip),
        None,
        row("trash", t.delete, "Delete", sel),
    ];
    traymenu::popup(cursor(), rows, hwnd, |hwnd, i| {
        let Some(pin) = find(hwnd) else { return };
        match i {
            0 => {
                copy_frames(&pin);
            }
            1 | 2 => insert_frames(&pin, i == 2),
            4 => delete(&pin),
            _ => {}
        }
    });
}

/// 覚えたフレームを、選んだ範囲 (無ければ今のフレーム) の前か後 (`after`) に挟む。1 手として元に戻せる。
fn insert_frames(pin: &Rc<RefCell<GifPin>>, after: bool) {
    set_playing(pin, false);
    {
        let mut guard = pin.borrow_mut();
        sync_ann(&guard);
        let p = &mut *guard;
        let Some(clip) = p.frame_clip.take() else {
            return;
        };
        let (a, b) = p.tl.sel.unwrap_or((p.tl.cur, p.tl.cur));
        let at = if after { b + 1 } else { a };
        let k = clip.src.len();
        p.tl.insert(at, &clip.durs);
        // shortcut: 貼る位置から後ろを UI の糸で詰め直す (前は写す)。1080p・330 枚・変化の小さい GIF の中央へ 10 枚で 0.21 秒 (release で実測、t261204-e133)。重ければ糸へ出す。
        let store = Arc::new(p.store.splice(at, &clip.store, &clip.src, &p.tl.ts));
        let old_store = std::mem::replace(&mut p.store, store);
        let mut thumbs = p.thumbs[..at.min(p.thumbs.len())].to_vec();
        thumbs.extend(clip.thumbs.iter().cloned());
        thumbs.extend_from_slice(&p.thumbs[at.min(p.thumbs.len())..]);
        let old_thumbs = std::mem::replace(&mut p.thumbs, thumbs);
        let ann = p.ann.get_mut();
        let old_spans = ann.spans.clone();
        for s in &mut ann.spans {
            s.shift(at, k);
        }
        ann.hist.splice((old_spans, old_store, old_thumbs));
        p.frame_clip = Some(clip);
        frames_changed(p);
        eprintln!("gifpin: inserted {k} frames at {at}, {} frames", p.tl.len());
    }
    update(pin);
}

/// 保存したフレームの並びが変わった: 番号で引く覚えを捨てる。
fn frames_changed(p: &mut GifPin) {
    p.shown = usize::MAX;
    p.decoded = None;
    p.back = None;
    p.painted = None;
    p.mosaics = Default::default();
    *p.thumb_bmps.borrow_mut() = vec![None; p.thumbs.len()];
}

/// 元に戻す・やり直す: 印の列 (`annot::History`) から 1 手。フレームの削除も注釈も、この列だけを通す。
fn history(pin: &Rc<RefCell<GifPin>>, redo: bool) {
    set_playing(pin, false);
    if pin.borrow().edit.is_some() {
        // 入力中の文字を確定し、選択を外し、ドラッグを終える (どれも `Doc` に手を積みうる)。
        annot_edit::settle(&(pin.clone() as HostRef));
    }
    let done = {
        let mut guard = pin.borrow_mut();
        sync_ann(&guard);
        let p = &mut *guard;
        let a = p.ann.get_mut();
        let done = a.hist.undo_redo(
            redo,
            &mut p.tl,
            &mut p.doc,
            &mut a.spans,
            &mut p.store,
            &mut p.thumbs,
        );

        // 戻した手は印の列が回したもの: 次の `sync_ann` で新しい手と読まない。
        a.snap = p.doc.items.clone();
        a.depth = p.doc.depth();
        if done {
            // 貼り付けの手なら並びが変わっている。ほかの手でも捨てて困らない。
            frames_changed(p);
        }
        done
    };
    eprintln!(
        "gifpin: {} {done}, {} items",
        if redo { "redo" } else { "undo" },
        pin.borrow().doc.items.len()
    );
    if done {
        pin.borrow_mut().shown = usize::MAX;
        update(pin);
    }
    let p = pin.borrow();
    if p.bar.visible() {
        paint_bar(&p);
    }
}

/// エディタが `Doc` に積んだ手に、区間と undo の印を合わせる (足した注釈の区間は全体、消した注釈の区間は消す)。
/// 手の数は `doc.depth()` で知り、どの注釈かは前の `doc.items` との違いで知る (`Doc::add` はいつも末尾に足す)。
fn sync_ann(p: &GifPin) {
    let Ok(mut guard) = p.ann.try_borrow_mut() else {
        return;
    };
    let a = &mut *guard;
    let depth = p.doc.depth();
    if depth > a.depth {
        let before = a.spans.clone();
        let (old, new) = (a.snap.len(), p.doc.items.len());
        if new > old {
            // タイムラインで範囲を選んでいれば、その区間で足す。無ければ全体。貼り付けは 1 手で何個も足す。
            let span = Span::new(p.tl.sel.unwrap_or((0, p.tl.len() - 1)));
            a.spans.extend(std::iter::repeat_n(span, new - old));
        } else if new < old {
            // 消した注釈 (矩形選択なら複数) の区間を消す: 残った注釈は前の並びの部分列なので、前から照らし合わせる。
            // ponytail: 同じ注釈が隣り合っていると、消した方でなく隣の区間を消すことがある。困ったら Doc に消した添字を聞く。
            let mut rest = p.doc.items.iter().peekable();
            let mut k = 0;
            a.spans.retain(|_| {
                let keep = a
                    .snap
                    .get(k)
                    .is_none_or(|x| rest.next_if(|y| *y == x).is_some());
                k += 1;
                keep
            });
        }
        for _ in a.depth..depth {
            a.hist.doc(before.clone());
        }
    }
    a.depth = depth;
    if a.snap != p.doc.items {
        a.snap = p.doc.items.clone();
    }
}

/// 注釈 `i` の見え方: 今のフレームが実効の区間 (削除とトリムを除く) にあれば出す。区間外は、注釈モードで
/// トグルがオンのときだけ灰色。実効の区間が空の注釈 (区間が全部消えた) はいつも出さない。
fn vis(p: &GifPin, i: usize) -> Vis {
    let Ok(a) = p.ann.try_borrow() else {
        return Vis::Shown;
    };
    // 合わせる前 (エディタが足した直後の描画) の注釈は区間が全体。
    let Some(sp) = a.spans.get(i) else {
        return Vis::Shown;
    };
    let cur = p.tl.cur;
    if sp.contains(cur) && p.tl.kept(cur) && p.tl.in_trim(cur) {
        Vis::Shown
    } else if p.edit.is_some() && p.ghosts && p.tl.effective(sp.ranges()).next().is_some() {
        Vis::Ghost
    } else {
        Vis::Hidden
    }
}

/// 注釈を選んでいる間のストリップの範囲: ドラッグか Shift+クリックで作った範囲 (`make`) を、選んだ注釈
/// (複数ならみな) の区間にする (1 手)。`toggle` (Ctrl) なら、範囲を区間に足す (true) か外す。全部は外さない。
/// 範囲は消す (ただのクリックはシークだけ)。注釈を選んでいなければ何もしない。
fn commit_span(p: &mut GifPin, make: bool, toggle: Option<bool>) {
    let Some(ks) = p
        .edit
        .as_ref()
        .map(|e| e.sels().to_vec())
        .filter(|v| !v.is_empty())
    else {
        return;
    };
    let sel = p.tl.sel.take();
    let (Some(r), true) = (sel, make) else {
        return;
    };
    let a = p.ann.get_mut();
    let news: Vec<(usize, Span)> = ks
        .into_iter()
        .filter_map(|k| {
            let old = a.spans.get(k)?;
            let new = match toggle {
                None => Span::new(r),
                Some(on) => {
                    let mut sp = old.clone();
                    sp.set(r, on).then_some(sp)?
                }
            };
            (new != *old).then_some((k, new))
        })
        .collect();
    if !news.is_empty() {
        let before = a.spans.clone();
        let ks: Vec<usize> = news.iter().map(|n| n.0).collect();
        for (k, sp) in news {
            a.spans[k] = sp;
        }
        a.hist.span(before);
        let how = match toggle {
            None => "=",
            Some(true) => "+",
            Some(false) => "-",
        };
        eprintln!("gifpin: span {ks:?} {how} {}–{}", r.0 + 1, r.1 + 1);
    }
}

/// 注釈モードに入る: 再生を止め、ツールバーをエディタの並びに替え、帯をトレイの下の段に付ける (トレイは 108)。
fn enter_edit(pin: &Rc<RefCell<GifPin>>) {
    if pin.borrow().edit.is_some() || in_pack(pin.borrow().hwnd) {
        return;
    }
    set_playing(pin, false);
    set_timeline(pin, true);
    {
        let mut p = pin.borrow_mut();
        if p.pop_open {
            set_pop(&mut p, false);
        }
        set_zoom_list(&mut p, false);
        p.edit = Some(Editor::new());
        swap_bar(&mut p);
    }
    apply_rect(pin);
    let hwnd = pin.borrow().hwnd;
    unsafe {
        // Ctrl+Z・Delete・Esc をピンが受ける。
        let _ = SetForegroundWindow(hwnd);
    }
    let p = pin.borrow();
    let t = p.tray_rect;
    eprintln!(
        "gifpin: annotate on, bar {}x{}, tray {}x{}",
        p.bar_rect.right - p.bar_rect.left,
        p.bar_rect.bottom - p.bar_rect.top,
        t.right - t.left,
        t.bottom - t.top
    );
}

/// 注釈モードの GIF ピンを出る。`except` のピンは残す (`pin::leave_other_edits`)。
pub fn leave_edits_except(except: HWND) {
    let pins: Vec<_> = PINS.with(|p| p.borrow().clone());
    for pin in pins {
        if pin
            .try_borrow()
            .is_ok_and(|p| p.hwnd != except && p.edit.is_some())
        {
            leave_edit(&pin);
        }
    }
}

/// 「完了」: 入力中の文字を確定し、通常のツールバーに戻す。トレイは 72、帯は画像の下端に戻る。
fn leave_edit(pin: &Rc<RefCell<GifPin>>) {
    if pin.borrow().edit.is_none() {
        return;
    }
    annot_edit::finish_text(&(pin.clone() as HostRef), true);
    {
        let mut p = pin.borrow_mut();
        sync_ann(&p);
        p.edit = None;
        set_ann_pop(&mut p, None);
        swap_bar(&mut p);
    }
    apply_rect(pin);
    let p = pin.borrow();
    eprintln!(
        "gifpin: annotate off, {} items, tray {}",
        p.doc.items.len(),
        p.tray_rect.bottom - p.tray_rect.top
    );
}

/// ツールバーの並びが替わる: ホバー・押下・チップを外し、ボタンの遷移を捨てる (帯とトレイの鍵は残す)。
fn swap_bar(p: &mut GifPin) {
    p.bar_hover = None;
    p.bar_pressed = None;
    p.tip.hide();
    p.anims.borrow_mut().retain(|k| k.0 >= K_DELETE);
    p.painted = None;
}

/// 注釈のツールバーのボタン。
fn ann_action(pin: &Rc<RefCell<GifPin>>, i: usize) {
    use annot_edit::Action;
    let sh = annot_edit::shown(&*pin.borrow());
    let host = pin.clone() as HostRef;
    let action = annot_edit::action(i, &sh);
    if let Some(Action::Tool(t)) = action {
        annot_edit::set_tool(&host, t);
        set_ann_pop(&mut pin.borrow_mut(), None);
        eprintln!("gifpin: tool {t:?}");
        return;
    }
    // 色・大きさ・装飾のポップアップは、入力中の文字に当てるので確定しない。
    if !matches!(action, Some(Action::Popup(_))) {
        annot_edit::finish_text(&host, true);
    }
    match action {
        Some(Action::Popup(c)) => {
            let mut p = pin.borrow_mut();
            let open = (p.ann_pop != Some(c)).then_some(c);
            set_ann_pop(&mut p, open);
        }
        Some(Action::Fill) => {
            annot_edit::toggle_fill(&host);
            let p = pin.borrow();
            sync_ann(&p);
            paint_pin(&p);
            paint_bar(&p);
            eprintln!("gifpin: toggle fill");
        }
        Some(Action::Undo) => history(pin, false),
        Some(Action::Redo) => history(pin, true),
        Some(Action::Done) => leave_edit(pin),
        Some(Action::Tool(_)) | None => {}
    }
}

/// 色・線幅・文字の大きさ・装飾を選んだ。選んでもポップアップは閉じない (静止画ピンと同じ)。
fn choose(pin: &Rc<RefCell<GifPin>>, c: Choice, idx: usize) {
    annot_edit::choose(&(pin.clone() as HostRef), c, idx);
    let p = pin.borrow();
    // `choose` は `toolbar_changed` を呼ばない: 属性の変更の手はここで合わせる。
    sync_ann(&p);
    paint_pin(&p);
    paint_bar(&p);
    paint_pop(&p);
    eprintln!("gifpin: choose {c:?} {idx}");
}

// ---- アプリから ----

/// OS のテーマが変わった。トレイとポップアップを描き直す (画像の上の帯はいつもダーク、注釈モードのトレイの帯はトレイの色)。
pub fn theme_changed() {
    let dark = ui::apps_dark();
    let pins: Vec<_> = PINS.with(|p| p.borrow().clone());
    for pin in pins {
        {
            let p = pin.borrow();
            for a in [&p.tray, &p.tip, &p.bar, &p.pop, &p.list] {
                a.set_theme(dark);
            }
        }
        paint_all(&pin);
    }
}

/// アプリの終了: まだ開いているピンの一時 .gif を消す。
pub fn remove_temp_files() {
    PINS.with(|p| {
        for pin in p.borrow().iter() {
            for f in pin.borrow_mut().temp.drain(..) {
                let _ = std::fs::remove_file(&f);
            }
        }
    });
}

// ---- 窓 ----

/// 帯のボタン (再生・ループ) の上か (`c` は画面の座標)。WM_SETCURSOR は WM_MOUSEMOVE より先に来るので、
/// ホバーの印 (`play_hover`) でなく今の位置で測る。
fn play_hit(p: &GifPin, c: POINT) -> Option<BandBtn> {
    let (band, g) = band_of(p);
    band_btn(
        &g,
        POINT {
            x: c.x - band.left,
            y: c.y - band.top,
        },
    )
}

fn tray_hit(p: &GifPin, pt: POINT) -> Option<TrayHot> {
    let lay = tray_layout(p);
    if contains(&lay.diff, pt) {
        Some(TrayHot::Diff)
    } else if contains(&lay.dock, pt) {
        Some(if p.edit.is_some() {
            TrayHot::Ghost
        } else {
            TrayHot::Dock
        })
    } else if contains(&lay.clear, pt) {
        Some(TrayHot::Clear)
    } else if contains(&lay.del, pt) {
        Some(TrayHot::Delete)
    } else if edge_mark(p).is_some_and(|(r, ..)| contains(&r, pt)) {
        Some(TrayHot::Edge)
    } else if contains(&lay.view, pt) {
        Some(TrayHot::Strip)
    } else {
        None
    }
}

/// ストリップの矩形ドラッグ。端の帯 (`EDGE_PX`) に入ると、入った深さに比例した速さでスクロールし、
/// 止まっていても `edge_pump` の刻みで続ける。今のコマを中央へ寄せる `follow` はドラッグ中は使わない (跳ぶ)。
/// マウスの移動でも刻みでも、前回からの経過時間ぶん進める (動かしている間は刻みが来ないことがある)。
fn marquee_move(pin: &Rc<RefCell<GifPin>>, hwnd: HWND, pt: POINT) {
    let edging = {
        let mut p = pin.borrow_mut();
        let lay = tray_layout(&p);
        let Some(mut m) = p.marquee else { return };
        let now = Instant::now();
        m.cur = pt;
        let start = lay.view.left + m.x0 - p.scroll;
        m.moved |= (pt.x - start).abs().max((pt.y - m.y0).abs()) >= px(4.0, p.s);
        p.marquee = Some(m);
        if !m.moved {
            return;
        }
        let items = strip_items(&p.tl, p.s);
        let edge = px(EDGE_PX, p.s);
        let over = if pt.x < lay.view.left + edge {
            pt.x - (lay.view.left + edge)
        } else if pt.x > lay.view.right - edge {
            pt.x - (lay.view.right - edge)
        } else {
            0
        };
        if over != 0 && !p.edge_timer {
            // 帯に入った: 最初の刻みの dt はここから測る。
            m.last = now;
            p.marquee = Some(m);
        }
        if over != 0 {
            let dt = now.duration_since(m.last).as_secs_f32().min(0.05);
            m.last = now;
            let max = (strip_width(&items) - (lay.view.right - lay.view.left)).max(0);
            let d = over.abs() as f32 / p.s;
            let o = (d - EDGE_PX).max(0.0);
            let v = (EDGE_SPEED * d + EDGE_ACCEL * d * d + EDGE_OUT * o * o).min(EDGE_MAX)
                * over.signum() as f32
                * p.s;
            m.acc += v * dt;
            let d = m.acc as i32;
            m.acc -= d as f32;
            p.scroll = (p.scroll + d).clamp(0, max);
            p.marquee = Some(m);
        }
        // 遠い側の辺にかかるフレームまで。窓の外は端のフレーム、隙間 (削除の印) の上は前のまま。
        // 窓の外で余白に当たったら、見えている端のフレーム (末尾までスクロールすると右端の 1 px は最後のサムネの右の余白)。
        let x = pt.x.clamp(lay.view.left, lay.view.right - 1) - lay.view.left;
        let vw = lay.view.right - lay.view.left;
        let hit = strip_hit(&items, p.scroll, x).or_else(|| {
            let (first, last) = visible_frames(&items, p.scroll, vw)?;
            if pt.x >= lay.view.right {
                Some(last)
            } else if pt.x < lay.view.left {
                Some(first)
            } else {
                None
            }
        });
        if let Some(i) = hit {
            p.tl.select_to(i);
        }
        over != 0
    };
    edge_timer(pin, hwnd, edging);
    update(pin);
    paint_tray(&pin.borrow());
}

/// 端のスクロールの刻みを回す・止める。刻みは画面の更新ごとに、別の糸がトレイの窓を `InvalidateRect` する。
/// 届く `WM_PAINT` は列が空のときだけ出て 1 つにまとまるので、投函と違って入力を押しのけない。
/// WM_TIMER は 15.6 ms 刻みで、279 Hz のモニタではシークバー (画面の更新ごと) より粗く見えた (2026-11-07 RTX 4070 の机)。
fn edge_timer(pin: &Rc<RefCell<GifPin>>, hwnd: HWND, on: bool) {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let mut p = pin.borrow_mut();
    if p.edge_timer == on {
        return;
    }
    p.edge_timer = on;
    if !on {
        p.edge_gen.store(0, Ordering::Release);
        return;
    }
    let mine = NEXT.fetch_add(1, Ordering::Relaxed).max(1);
    p.edge_gen.store(mine, Ordering::Release);
    let (run, hwnd) = (p.edge_gen.clone(), hwnd.0 as usize);
    std::thread::spawn(move || {
        while run.load(Ordering::Acquire) == mine {
            unsafe {
                if DwmFlush().is_err() {
                    std::thread::sleep(Duration::from_millis(16));
                }
                // 窓が閉じていれば失敗する。
                if !InvalidateRect(Some(HWND(hwnd as _)), None, false).as_bool() {
                    break;
                }
            }
        }
    });
}

/// トレイの窓の `WM_PAINT`: 端のスクロールの 1 刻み。モーダルの間などで借りられなければ飛ばす。
fn edge_frame(pin: &Rc<RefCell<GifPin>>, hwnd: HWND) {
    let Ok(p) = pin.try_borrow() else { return };
    if !p.edge_timer {
        return;
    }
    let cur = p.marquee.map(|m| m.cur);
    drop(p);
    match cur {
        Some(pt) => marquee_move(pin, hwnd, pt),
        None => edge_timer(pin, hwnd, false),
    }
}

fn tray_msg(pin: &Rc<RefCell<GifPin>>, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    if pin.borrow().modal && matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE) {
        return;
    }
    let pt = lparam_point(lparam);
    match msg {
        WM_MOUSEMOVE if pin.borrow().marquee.is_some() => marquee_move(pin, hwnd, pt),
        WM_MOUSEMOVE => {
            show_bar(pin);
            let changed = {
                let mut p = pin.borrow_mut();
                let hot = tray_hit(&p, pt);
                std::mem::replace(&mut p.tray_hover, hot) != hot
            };
            track_leave(hwnd);
            if changed {
                pin.borrow().tip.hide();
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_TIP);
                    if matches!(
                        pin.borrow().tray_hover,
                        Some(
                            TrayHot::Delete
                                | TrayHot::Clear
                                | TrayHot::Diff
                                | TrayHot::Dock
                                | TrayHot::Ghost
                        )
                    ) {
                        SetTimer(Some(hwnd), TIMER_TIP, 500, None);
                    }
                }
                paint_tray(&pin.borrow());
            }
            // 注釈モードの帯 (トレイのいちばん下の段) の再生のボタン。
            let play = {
                let p = pin.borrow();
                p.edit.as_ref().and_then(|_| {
                    play_hit(
                        &p,
                        POINT {
                            x: pt.x + p.tray_rect.left,
                            y: pt.y + p.tray_rect.top,
                        },
                    )
                })
            };
            if std::mem::replace(&mut pin.borrow_mut().play_hover, play) != play {
                paint_tray(&pin.borrow());
            }
            // 注釈モードの帯 (トレイのいちばん下の段) の下の段。
            let rail = {
                let p = pin.borrow();
                p.edit.is_some()
                    && rail_hit(
                        &p,
                        POINT {
                            x: pt.x + p.tray_rect.left,
                            y: pt.y + p.tray_rect.top,
                        },
                    )
                    .is_some()
            };
            set_rail_hover(pin, hwnd, rail);
        }
        WM_MOUSELEAVE => {
            {
                let mut p = pin.borrow_mut();
                p.tray_hover = None;
                p.rail_hover = false;
                p.play_hover = None;
            }
            pin.borrow().tip.hide();
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_TIP);
            }
            paint_tray(&pin.borrow());
        }
        WM_TIMER if wparam.0 == TIMER_TIP => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_TIP);
            }
            if pin.borrow().rail_hover {
                show_rail_tip(pin);
            } else {
                show_tray_tip(pin);
            }
        }
        WM_TIMER if wparam.0 == TIMER_ANIM => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
            }
            paint_tray(&pin.borrow());
        }
        // ストリップの右クリック: 押したフレームが範囲の外ならそれを選び、フレームのメニューを出す。
        WM_RBUTTONUP if tray_hit(&pin.borrow(), pt) == Some(TrayHot::Strip) => {
            set_playing(pin, false);
            {
                let mut p = pin.borrow_mut();
                let lay = tray_layout(&p);
                let items = strip_items(&p.tl, p.s);
                if let Some(i) = strip_hit(&items, p.scroll, pt.x - lay.view.left)
                    && !p.tl.sel.is_some_and(|(a, b)| (a..=b).contains(&i))
                {
                    p.tl.pick(i);
                }
            }
            update(pin);
            strip_menu(pin);
        }
        WM_LBUTTONDOWN => {
            let hot = tray_hit(&pin.borrow(), pt);
            pin.borrow().tip.hide();
            // 注釈モードの帯 (トレイのいちばん下の段): 画像の上の帯と同じ操作。ドラッグはピンの窓が受ける。
            let (band, tr) = {
                let p = pin.borrow();
                (tray_layout(&p).band, p.tray_rect)
            };
            if hot.is_none()
                && let Some(b) = band
                && contains(&b, pt)
            {
                band_down(
                    pin,
                    POINT {
                        x: pt.x + tr.left,
                        y: pt.y + tr.top,
                    },
                );
                return;
            }
            if hot == Some(TrayHot::Strip) {
                set_playing(pin, false);
                {
                    let mut p = pin.borrow_mut();
                    let lay = tray_layout(&p);
                    let items = strip_items(&p.tl, p.s);
                    let hit = strip_hit(&items, p.scroll, pt.x - lay.view.left);
                    // Ctrl: 注釈を選んでいれば、押したフレームから区間をトグルする (なぞった所を同じ向きに)。
                    let toggle = hit
                        .filter(|_| crate::pin::ctrl() && !shift())
                        .and_then(|i| toggle_on(&p, i));
                    if let Some(i) = hit {
                        if shift() {
                            // 注釈を選んでいれば、その区間の近い方の端から広げる (複数で混ざっていれば外接の区間)。
                            match span_base(&p) {
                                Some(base) => p.tl.extend_span(base, i),
                                None => p.tl.select_to(i),
                            }
                        } else {
                            p.tl.pick(i);
                        }
                    }
                    if shift() {
                        commit_span(&mut p, true, None);
                    } else {
                        p.marquee = Some(Marquee {
                            x0: pt.x - lay.view.left + p.scroll,
                            y0: pt.y,
                            cur: pt,
                            moved: false,
                            toggle,
                            last: Instant::now(),
                            acc: 0.0,
                        });
                    }
                }
                unsafe {
                    SetCapture(hwnd);
                }
                update(pin);
                return;
            }
            pin.borrow_mut().tray_pressed = hot;
            unsafe {
                SetCapture(hwnd);
            }
            paint_tray(&pin.borrow());
        }
        // キャプチャが外れた (Alt+Tab など): ドラッグと押下を捨てる。選択はドラッグ中の値で確定。
        WM_CAPTURECHANGED => {
            let mut p = pin.borrow_mut();
            if let Some(m) = p.marquee.take() {
                commit_span(&mut p, m.moved || m.toggle.is_some(), m.toggle);
            }
            p.tray_pressed = None;
            paint_tray(&p);
        }
        WM_LBUTTONUP => {
            // 先に状態を取り、区間を確定する: ReleaseCapture は WM_CAPTURECHANGED を同期で送り、そこで
            // トレイを描く。確定の前に描くと、離した瞬間に前の区間が 1 回出る。
            let marquee = pin.borrow_mut().marquee.take();
            let pressed = pin.borrow_mut().tray_pressed.take();
            if let Some(m) = marquee {
                let mut p = pin.borrow_mut();
                eprintln!(
                    "gifpin: strip drag sel {:?}",
                    p.tl.sel.map(|(a, b)| (a + 1, b + 1))
                );
                commit_span(&mut p, m.moved || m.toggle.is_some(), m.toggle);
            }
            unsafe {
                let _ = ReleaseCapture();
            }
            if marquee.is_some() {
                let p = pin.borrow();
                paint_pin(&p);
                paint_tray(&p);
                if p.bar.visible() {
                    paint_bar(&p);
                }
                return;
            }
            let fire = {
                let p = pin.borrow();
                let hot = tray_hit(&p, pt);
                (pressed == hot).then_some(hot).flatten()
            };
            match fire {
                Some(TrayHot::Delete) if can_delete(&pin.borrow()) => delete_key(pin),
                Some(TrayHot::Clear) if clear_frames(pin) => {}
                Some(TrayHot::Ghost) => {
                    let on = {
                        let mut p = pin.borrow_mut();
                        p.ghosts = !p.ghosts;
                        p.ghosts
                    };
                    eprintln!("gifpin: out-of-span annotations {on}");
                    paint_all(pin);
                }
                Some(TrayHot::Edge) => {
                    {
                        let mut p = pin.borrow_mut();
                        if let Some((_, _, f)) = edge_mark(&p) {
                            let lay = tray_layout(&p);
                            let items = strip_items(&p.tl, p.s);
                            p.scroll =
                                follow(&items, p.scroll, lay.view.right - lay.view.left, f, false);
                            eprintln!("gifpin: edge mark -> frame {}", f + 1);
                        }
                    }
                    paint_all(pin);
                }
                Some(TrayHot::Dock) => {
                    let on = !pin.borrow().dock;
                    set_dock(pin, on);
                }
                Some(TrayHot::Diff) => {
                    // 押したピンにだけ効く。設定は次に開く GIF ピンの始めの値。
                    let on = {
                        let mut p = pin.borrow_mut();
                        p.diff = !p.diff;
                        p.diff
                    };
                    eprintln!("gifpin: frame diff bars {on}");
                    crate::update_settings(|s| s.gif_frame_diff = on);
                    paint_all(pin);
                }
                _ => paint_tray(&pin.borrow()),
            }
        }
        WM_MOUSEWHEEL => scroll_strip(pin, (wparam.0 >> 16) as u16 as i16),
        _ => {}
    }
}

fn bar_msg(pin: &Rc<RefCell<GifPin>>, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    if pin.borrow().modal && matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE) {
        return;
    }
    let pt = lparam_point(lparam);
    let hit = |p: &GifPin| toolbar_hit(&items(p), p.s, pt.x, pt.y);
    match msg {
        WM_MOUSEMOVE => {
            let changed = {
                let mut p = pin.borrow_mut();
                let hot = hit(&p);
                std::mem::replace(&mut p.bar_hover, hot) != hot
            };
            track_leave(hwnd);
            if changed {
                pin.borrow().tip.hide();
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_TIP);
                    if pin.borrow().bar_hover.is_some() {
                        SetTimer(Some(hwnd), TIMER_TIP, 500, None);
                    }
                }
                paint_bar(&pin.borrow());
            }
        }
        WM_MOUSELEAVE => {
            pin.borrow_mut().bar_hover = None;
            pin.borrow().tip.hide();
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_TIP);
            }
            paint_bar(&pin.borrow());
        }
        WM_TIMER if wparam.0 == TIMER_TIP => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_TIP);
            }
            show_bar_tip(pin);
        }
        WM_TIMER if wparam.0 == TIMER_ANIM => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
            }
            paint_bar(&pin.borrow());
        }
        WM_LBUTTONDOWN => {
            let hot = hit(&pin.borrow());
            pin.borrow_mut().bar_pressed = hot;
            pin.borrow().tip.hide();
            unsafe {
                SetCapture(hwnd);
            }
            paint_bar(&pin.borrow());
        }
        WM_CAPTURECHANGED => {
            pin.borrow_mut().bar_pressed = None;
            paint_bar(&pin.borrow());
        }
        WM_LBUTTONUP => {
            // 先に押下を取る: ReleaseCapture は WM_CAPTURECHANGED を同期で送り、押下を消す。
            let pressed = pin.borrow_mut().bar_pressed.take();
            unsafe {
                let _ = ReleaseCapture();
            }
            let fire = {
                let p = pin.borrow();
                let hot = hit(&p);
                (pressed == hot).then_some(hot).flatten()
            };
            // 閉じたあとは描かない (窓ごと消えている)。注釈モードの添字 11 は蛍光ペン (閉じるではない)。
            if fire == Some(I_CLOSE + lead_off(&pin.borrow())) && pin.borrow().edit.is_none() {
                // 束のピンは閉じずに一覧を開く (`close` が描く)。どちらでもここで終える。
                close(pin);
                return;
            }
            if let Some(i) = fire {
                bar_action(pin, i);
            }
            paint_bar(&pin.borrow());
        }
        // 拡大率のボタンの上のホイールは、ボタンが逃げないよう画像の右上を基準に拡縮する。
        WM_MOUSEWHEEL
            if pin.borrow().bar_hover == Some(I_ZOOM + lead_off(&pin.borrow()))
                && pin.borrow().edit.is_none() =>
        {
            let delta = (wparam.0 >> 16) as u16 as i16;
            let (z, img) = {
                let p = pin.borrow();
                (p.zoom, p.img)
            };
            set_zoom(pin, wheel_zoom(z, delta), zoom_anchor(img), false);
        }
        _ => {}
    }
}

/// ポップアップ: ドロップダウンのホバーと、押して一覧の開け閉め (ほかの所を押すと一覧を閉じる)。
fn pop_msg(pin: &Rc<RefCell<GifPin>>, hwnd: HWND, msg: u32, lparam: LPARAM) {
    if pin.borrow().modal && matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE) {
        return;
    }
    let pt = lparam_point(lparam);
    let ann = pin.borrow().ann_pop;
    if let Some(c) = ann {
        match msg {
            WM_MOUSEMOVE => {
                track_leave(hwnd);
                let mut p = pin.borrow_mut();
                let hot = annot_edit::popup_hit(c, pt.x, pt.y, p.s);
                if std::mem::replace(&mut p.ann_hover, hot) != hot {
                    paint_pop(&p);
                }
            }
            WM_MOUSELEAVE => {
                let mut p = pin.borrow_mut();
                if p.ann_hover.take().is_some() {
                    paint_pop(&p);
                }
            }
            WM_LBUTTONDOWN => {
                let hot = annot_edit::popup_hit(c, pt.x, pt.y, pin.borrow().s);
                if let Some(i) = hot {
                    choose(pin, c, i);
                }
            }
            _ => {}
        }
        return;
    }
    let on_dd = |p: &GifPin| {
        let dds = pop_layout(p.s).2;
        [Dd::Scale, Dd::Limit]
            .into_iter()
            .find(|&k| contains(&dds[k as usize], pt))
    };
    match msg {
        WM_MOUSEMOVE => {
            // 離れの追跡は移動のときだけ入れる (KNOWLEDGE「WM_MOUSELEAVE の投函の連鎖」)。
            track_leave(hwnd);
            let mut p = pin.borrow_mut();
            let hot = on_dd(&p);
            if std::mem::replace(&mut p.dd_hover, hot) != hot {
                paint_pop(&p);
            }
        }
        WM_MOUSELEAVE => {
            let mut p = pin.borrow_mut();
            if p.dd_hover.take().is_some() {
                paint_pop(&p);
            }
        }
        WM_LBUTTONDOWN => {
            let mut p = pin.borrow_mut();
            // 開いている一覧のドロップダウンをもう一度押すと閉じる。別のを押せば開き直す。
            let open = on_dd(&p).filter(|&k| p.list_open != Some(k));
            if open.is_some() || p.list_open.is_some() {
                set_list(&mut p, open);
            }
        }
        _ => {}
    }
}

/// 倍率の一覧: ホバーの行を追い、離した行の倍率を選ぶ (ドロップダウンを押したまま行で離しても選ぶ)。
fn list_msg(pin: &Rc<RefCell<GifPin>>, hwnd: HWND, msg: u32, lparam: LPARAM) {
    if pin.borrow().modal && matches!(msg, WM_LBUTTONUP | WM_MOUSEMOVE) {
        return;
    }
    let pt = lparam_point(lparam);
    let hit = |p: &GifPin| {
        let w = p.list_rect.right - p.list_rect.left;
        let n = match p.list_open {
            _ if p.group_open => 2,
            _ if p.zoom_open => ZOOMS.len(),
            Some(k) => k.values().len(),
            None => 0,
        };
        widgets::list_hit(n, w, pt.x, pt.y, p.s)
    };
    match msg {
        WM_MOUSEMOVE => {
            track_leave(hwnd);
            let mut p = pin.borrow_mut();
            let row = hit(&p);
            if row.is_some() && std::mem::replace(&mut p.list_hover, row) != row {
                paint_pop(&p);
                paint_zoom_list(&p);
            }
        }
        WM_LBUTTONUP if pin.borrow().group_open => {
            let row = hit(&pin.borrow());
            if let Some(i) = row {
                let hwnd = {
                    let mut p = pin.borrow_mut();
                    set_group_list(&mut p, false);
                    paint_bar(&p);
                    p.hwnd
                };
                crate::pin::group_row_chosen(hwnd, i);
            }
        }
        WM_LBUTTONUP if pin.borrow().zoom_open => {
            let row = hit(&pin.borrow());
            if let Some(i) = row {
                let img = {
                    let mut p = pin.borrow_mut();
                    set_zoom_list(&mut p, false);
                    paint_bar(&p);
                    p.img
                };
                set_zoom(pin, ZOOMS[i] as f32 / 100.0, zoom_anchor(img), false);
            }
        }
        WM_LBUTTONUP => {
            let open = pin.borrow().list_open;
            let row = open.and_then(|k| Some((k, hit(&pin.borrow())?)));
            if let Some((k, i)) = row {
                choose_export(pin, k, k.values()[i]);
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn hud_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => {
            // 注釈モードの帯 (トレイの段) は `band_cursor`。注釈のツールバーの押せるボタンと、
            // トレイのボタン (常に表示・区間外の注釈・削除・窓の端の印) の上は指。押せない削除は矢印。
            let id = find_hud(hwnd).and_then(|(pin, role)| {
                let p = pin.try_borrow().ok()?;
                match role {
                    Role::Tray => {
                        let c = cursor();
                        if let Some(id) = band_cursor(&p, c) {
                            return Some(id);
                        }
                        let pt = POINT {
                            x: c.x - p.tray_rect.left,
                            y: c.y - p.tray_rect.top,
                        };
                        let button = match tray_hit(&p, pt) {
                            Some(
                                TrayHot::Diff | TrayHot::Dock | TrayHot::Ghost | TrayHot::Edge,
                            ) => true,
                            Some(TrayHot::Delete) => can_delete(&p),
                            Some(TrayHot::Clear) => p.tl.sel.is_some(),
                            _ => false,
                        };
                        button.then_some(IDC_HAND)
                    }
                    Role::Bar => {
                        let mut c = cursor();
                        unsafe {
                            let _ = ScreenToClient(hwnd, &mut c);
                        }
                        let i = toolbar_hit(&items(&p), p.s, c.x, c.y);
                        Some(match p.edit {
                            Some(_) => annot_edit::bar_cursor(&*p, i),
                            None if i.is_some() => IDC_HAND,
                            None => IDC_ARROW,
                        })
                    }
                    _ => None,
                }
            });
            unsafe {
                SetCursor(LoadCursorW(None, id.unwrap_or(IDC_ARROW)).ok());
            }
            return LRESULT(1);
        }
        WM_PAINT => {
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            if let Some((pin, Role::Tray)) = find_hud(hwnd) {
                edge_frame(&pin, hwnd);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    let Some((pin, role)) = find_hud(hwnd) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    let handled = matches!(
        msg,
        WM_MOUSEMOVE
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_RBUTTONUP
            | WM_MOUSEWHEEL
            | WM_TIMER
            | WM_CAPTURECHANGED
            | WM_MOUSELEAVE
    );
    if !handled {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // ツールバーなどの上は持ち主のピンにホバー中。外れたら、束の枠を残すかはカーソルの下の窓で決める。
    if msg == WM_MOUSEMOVE {
        let owner = pin.try_borrow().ok().map(|p| p.hwnd);
        crate::pin::set_hover(owner);
    } else if msg == WM_MOUSELEAVE {
        crate::pin::hover_left();
    } else if msg == WM_LBUTTONDOWN
        && let Ok(owner) = pin.try_borrow().map(|p| p.hwnd)
    {
        crate::pin::leave_other_edits(owner);
        // HUD は `MA_NOACTIVATE`。再生ボタンやタイムラインを押した後も Space・矢印をピンが受けるよう、持ち主を前面にする。
        unsafe {
            // 文字の入力中は欄が前面のまま (奪うと欄が確定する)。
            let fg = GetForegroundWindow();
            if fg != owner && !annot_edit::is_text_window(fg) {
                let _ = SetForegroundWindow(owner);
            }
        }
    }
    match role {
        Role::Tray => tray_msg(&pin, hwnd, msg, wparam, lparam),
        Role::Bar => bar_msg(&pin, hwnd, msg, wparam, lparam),
        Role::Pop => pop_msg(&pin, hwnd, msg, lparam),
        Role::List => list_msg(&pin, hwnd, msg, lparam),
        Role::Tip => {}
    }
    LRESULT(0)
}

unsafe extern "system" fn pin_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 枠なし: クライアント領域を窓全体にする (`pin::show_now` が足す `WS_CAPTION` は閉じる遷移のため)。
    // `find` の前に返す (窓を作る間にも来る)。
    if msg == WM_NCCALCSIZE {
        return LRESULT(0);
    }
    // アクティブの切り替えで DWM に枠・影を描き直させない (クリックで画像の上の縁がちらついた)。
    if msg == WM_NCACTIVATE {
        return LRESULT(1);
    }
    let Some(pin) = find(hwnd) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        // グループのピンと、Ctrl+クリック (ピンを選ぶ) では重なりの順を変えない (押してもアクティブにはなる)。
        WM_WINDOWPOSCHANGING => {
            crate::pin::hold_z(hwnd, lparam);
            let home = pin.try_borrow().is_ok_and(|p| p.home.blends(p.img, p.zoom));
            crate::pin::close_transition(hwnd, lparam, !home);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCHITTEST => {
            let pt = lparam_point(lparam);
            let inside = pin.try_borrow().is_ok_and(|p| contains(&p.img, pt));
            if !inside {
                // 影の余白は下の窓へ通す (別プロセスの窓へも)。
                widgets::pass_margin(hwnd);
            }
            LRESULT(if inside {
                HTCLIENT as isize
            } else {
                HTTRANSPARENT as isize
            })
        }
        WM_SETCURSOR => {
            let id = pin.try_borrow().map_or(IDC_SIZEALL, |p| {
                if p.edit.is_some() {
                    annot_edit::cursor_id(&*p)
                } else if let Some(id) = band_cursor(&p, cursor()) {
                    id
                } else {
                    // 帯が出ていれば帯が先 (下の縁は帯の上なので掴めない)。
                    edge_hit(p.img, cursor(), p.s).map_or(IDC_SIZEALL, edge_cursor)
                }
            });
            unsafe {
                SetCursor(LoadCursorW(None, id).ok());
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN if pin.borrow().edit.is_some() => {
            crate::pin::leave_other_edits(hwnd);
            {
                let mut p = pin.borrow_mut();
                if p.ann_pop.is_some() {
                    set_ann_pop(&mut p, None);
                    paint_bar(&p);
                }
            }
            annot_edit::down(&(pin.clone() as HostRef));
            // 選んだ注釈が替わると、トレイの区間・状態・削除のツールチップが替わる。
            paint_tray(&pin.borrow());
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            crate::pin::leave_other_edits(hwnd);
            // 画像のクリックで書き出しのポップアップと拡大率の一覧を閉じる (静止画ピンと同じ)。
            {
                let mut p = pin.borrow_mut();
                if p.pop_open || p.zoom_open || p.group_open {
                    if p.pop_open {
                        set_pop(&mut p, false);
                    }
                    set_zoom_list(&mut p, false);
                    set_group_list(&mut p, false);
                    paint_bar(&p);
                }
            }
            // 注釈モードでない Ctrl+クリックはピンを選ぶ / 外す (ドラッグしない)。
            if ctrl() {
                crate::pin::toggle_select(hwnd);
                return LRESULT(0);
            }
            crate::pin::clear_selection(hwnd);
            let c = cursor();
            // 縁のダブルクリック: 横の倍率のまま、元の縦横比に戻す (静止画ピンと同じ)。
            let edge = {
                let p = pin.borrow();
                edge_hit(p.img, c, p.s).is_some() && !(p.timeline && contains(&band_of(&p).0, c))
            };
            if edge && crate::pin::edge_double(c) {
                let (z, img) = {
                    let p = pin.borrow();
                    (p.zoom, p.img)
                };
                set_zoom(&pin, z, crate::pin::zoom_center(img), true);
                return LRESULT(0);
            }
            if !band_down(&pin, c) {
                {
                    let mut p = pin.borrow_mut();
                    p.drag = Some(match edge_hit(p.img, c, p.s) {
                        Some(edge) => Drag::Resize(Resize {
                            edge,
                            start: c,
                            img: p.img,
                            zoom: p.zoom,
                        }),
                        None => Drag::Move(
                            POINT {
                                x: c.x - p.img.left,
                                y: c.y - p.img.top,
                            },
                            alt(),
                        ),
                    });
                }
                unsafe {
                    SetCapture(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if annot_edit::drag(&*pin) {
                paint_pin(&pin.borrow());
                return LRESULT(0);
            }
            let c = cursor();
            let drag = pin.borrow().drag;
            match drag {
                Some(Drag::Move(off, solo)) => {
                    let (dx, dy) = {
                        let mut p = pin.borrow_mut();
                        let (w, h) = (p.img.right - p.img.left, p.img.bottom - p.img.top);
                        let (l, t) = (c.x - off.x, c.y - off.y);
                        let d = (l - p.img.left, t - p.img.top);
                        p.img = ui::rect_at(POINT { x: l, y: t }, w, h);
                        d
                    };
                    move_to(&pin);
                    if solo {
                        crate::pin::repaint_pack(hwnd);
                    }
                    if !solo {
                        crate::pin::move_mates(hwnd, dx, dy);
                    }
                }
                Some(Drag::Resize(r)) => resize_to(&pin, &r),
                Some(Drag::Scroll(off)) => {
                    {
                        let mut p = pin.borrow_mut();
                        let band = band_of(&p).0;
                        rail_scroll_to(&mut p, c.x - band.left - off);
                    }
                    paint_all(&pin);
                }
                Some(d) => {
                    {
                        let mut p = pin.borrow_mut();
                        let (band, g) = band_of(&p);
                        let n = p.tl.len();
                        apply_band_drag(&mut p, d, frame_at(c.x - band.left, n, &g));
                    }
                    update(&pin);
                }
                None => {
                    show_bar(&pin);
                    set_timeline(&pin, true);
                    crate::pin::set_hover(Some(hwnd));
                    let hover = play_hit(&pin.borrow(), c);
                    let changed =
                        std::mem::replace(&mut pin.borrow_mut().play_hover, hover) != hover;
                    track_leave(hwnd);
                    if changed {
                        paint_pin(&pin.borrow());
                    }
                    // 注釈モードの帯はトレイの窓が受ける。
                    if pin.borrow().edit.is_none() {
                        let rail = rail_hit(&pin.borrow(), c).is_some();
                        set_rail_hover(&pin, hwnd, rail);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            crate::pin::hover_left();
            if pin.borrow_mut().play_hover.take().is_some() {
                paint_pin(&pin.borrow());
            }
            if pin.borrow().edit.is_none() {
                set_rail_hover(&pin, hwnd, false);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TIP => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_TIP);
            }
            show_rail_tip(&pin);
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            annot_edit::up(&*pin);
            let (mut scrolled, mut selected) = (false, false);
            if let Ok(mut p) = pin.try_borrow_mut() {
                let drag = p.drag.take();
                // 後ろへのシークを終えた。巻き戻しの先読み (最大 64 MB) を捨てる。
                if drag == Some(Drag::Seek) {
                    p.back = None;
                }
                // 帯の Shift+ドラッグの範囲も、注釈を選んでいれば区間にする (ストリップのドラッグと同じ)。
                if drag == Some(Drag::Select) {
                    commit_span(&mut p, true, None);
                    selected = true;
                }
                if matches!(drag, Some(Drag::Resize(_))) {
                    let (w, h) = (p.img.right - p.img.left, p.img.bottom - p.img.top);
                    eprintln!(
                        "gifpin: edge resize done, zoom {:.3}, image {w}x{h}",
                        p.zoom
                    );
                }
                scrolled = matches!(drag, Some(Drag::Scroll(_)));
                if scrolled {
                    eprintln!("gifpin: strip scroll {} (thumb)", p.scroll);
                    // 離した所が下の段の外なら、ホバーの見た目を戻す。
                    p.rail_hover = rail_hit(&p, cursor()).is_some();
                }
            }
            if msg == WM_LBUTTONUP {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            if scrolled || selected {
                paint_all(&pin);
            }
            LRESULT(0)
        }
        // 右クリックはメニューを開く。注釈モードの間はメニューを出さず、前と同じくツールバーを出す。
        WM_RBUTTONUP => {
            if pin.borrow().edit.is_some() {
                show_bar(&pin);
            } else {
                open_menu(&pin);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = (wparam.0 >> 16) as u16 as i16;
            let over_tray = {
                let p = pin.borrow();
                p.timeline && contains(&p.tray_rect, cursor())
            };
            if over_tray {
                scroll_strip(&pin, delta);
            } else {
                let hwnd = pin.borrow().hwnd;
                crate::pin::wheel_group(hwnd, delta);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            key_down(&pin, wparam.0 as u16, lparam.0 & (1 << 30) != 0);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_PLAY => {
            play_tick(&pin);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_BAR => {
            // 最小化中は、元の場所のホバーでトレイとツールバーを出さない。
            if !unsafe { IsIconic(hwnd) }.as_bool() {
                timeline_tick(&pin);
                bar_tick(&pin);
            }
            LRESULT(0)
        }
        WM_VIS_FRAME => {
            let p = pin.borrow();
            if p.edit.is_some() {
                paint_tray(&p);
            } else {
                paint_pin(&p);
            }
            // 描き終えてから下ろす: 糸は次の更新まで投函しないので、列が空く間に WM_TIMER (再生の刻み) が出る。
            // 描く前に下ろすと、描くのが 1 更新に近い大きい GIF では列が空かず、再生が数コマ止まった (2026-11-08)。
            p.vis_pending.store(false, Ordering::Release);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_BUSY => {
            busy_tick(&pin);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_STATUS => {
            status_tick(&pin);
            LRESULT(0)
        }
        WM_GIF_DONE => {
            finish_export(&pin);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // 最小化中は捨てる (戻すときに `set_minimized` が読み直す)。
            if !pin.borrow().minimized {
                set_scale(&pin, (wparam.0 & 0xFFFF) as u32);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            set_minimized(&pin, wparam.0 as u32 == SIZE_MINIMIZED);
            LRESULT(0)
        }
        WM_DWMSENDICONICTHUMBNAIL | WM_DWMSENDICONICLIVEPREVIEWBITMAP => {
            let p = pin.borrow();
            let win = pin_window_rect(p.img, p.s);
            let size = (win.right - win.left, win.bottom - win.top);
            crate::pin::send_iconic(hwnd, msg, lparam, &p.frame, size, local_img(p.img, p.s));
            LRESULT(0)
        }
        WM_PAINT => {
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            {
                let mut p = pin.borrow_mut();
                // 入力の欄は持ち主と一緒に消える。GDI の物だけ返す。
                if let Some(e) = p.edit.as_mut() {
                    annot_edit::release_text(e);
                }
                unsafe {
                    if p.playing.take().is_some() {
                        timeEndPeriod(1);
                    }
                    p.edge_gen.store(0, Ordering::Release);
                    let _ = KillTimer(Some(hwnd), TIMER_PLAY);
                    let _ = KillTimer(Some(hwnd), TIMER_BAR);
                    let _ = KillTimer(Some(hwnd), TIMER_BUSY);
                    let _ = KillTimer(Some(hwnd), TIMER_STATUS);
                    for a in [&p.tray, &p.tip, &p.bar, &p.pop, &p.list] {
                        let _ = DestroyWindow(a.hwnd);
                    }
                }
                for f in p.temp.drain(..) {
                    match std::fs::remove_file(&f) {
                        Ok(()) => eprintln!("gifpin: removed {}", f.display()),
                        Err(e) => eprintln!("gifpin: remove {} failed: {e}", f.display()),
                    }
                }
                // トレイの「閉じたピンを戻す」用に覚えておく。区間と undo の印を注釈に合わせてから取る。
                sync_ann(&p);
                let p = &mut *p;
                let closed = Closed {
                    store: p.store.clone(),
                    // `Timeline` は空にできないので、捨てるピンには 1 フレームの仮のものを置く。
                    tl: std::mem::replace(
                        &mut p.tl,
                        Timeline::new(vec![Duration::ZERO], Duration::ZERO),
                    ),
                    thumbs: std::mem::take(&mut p.thumbs),
                    thumb_size: p.thumb_size,
                    w: p.w,
                    h: p.h,
                    img: p.img,
                    home: p.home,
                    zoom: p.zoom,
                    topmost: p.topmost,
                    doc: std::mem::take(&mut p.doc),
                    ann: std::mem::take(p.ann.get_mut()),
                };
                crate::pin::push_closed_gif(closed);
            }
            PINS.with(|p| p.borrow_mut().retain(|x| !Rc::ptr_eq(x, &pin)));
            crate::pin::retitle();
            eprintln!("gifpin: closed");
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

impl annot_edit::Host for GifPin {
    fn window(&self) -> HWND {
        self.hwnd
    }
    fn tag(&self) -> &'static str {
        "gifpin"
    }
    fn img(&self) -> RECT {
        self.img
    }
    fn scale(&self) -> f32 {
        self.s
    }
    fn image(&self) -> &Image {
        &self.frame
    }
    fn doc(&self) -> &Doc {
        &self.doc
    }
    fn mosaics(&self) -> (&annot::MosaicCache, usize) {
        (&self.mosaics, self.decoded.unwrap_or(usize::MAX))
    }
    fn editor(&self) -> Option<&Editor> {
        self.edit.as_ref()
    }
    fn parts(&mut self) -> (&mut Doc, Option<&mut Editor>) {
        (&mut self.doc, self.edit.as_mut())
    }
    fn repaint(&self) {
        paint_pin(self);
    }
    /// エディタが `Doc` に手を積んだ後にも呼ばれる。呼び手は `borrow()` を持っているので、ここでは
    /// GifPin を借り直さない (`ann` の RefCell だけを借りる)。
    fn toolbar_changed(&self) {
        sync_ann(self);
        paint_pin(self);
        if self.bar.visible() {
            paint_bar(self);
        }
        // 選択が変わると、開いているポップアップの値も変わる。
        paint_pop(self);
        paint_tray(self);
    }
    fn vis(&self, i: usize) -> Vis {
        vis(self, i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::widgets::toolbar_height;

    /// カード (GifPin README「寸法と置き方」) の 100% の値と、150% でその 1.5 倍 (丸め ±1)。
    #[test]
    fn export_popup_geometry_follows_card() {
        for s in [1.0f32, 1.5] {
            let near = |got: i32, card: f32, what: &str| {
                let want = card * s;
                let tol = if s == 1.0 { 0.0 } else { 1.0 };
                assert!(
                    (got as f32 - want).abs() <= tol,
                    "{what} at {s}: {got} vs {want}"
                );
            };
            let (layout, bar_w) = toolbar_layout(&ITEMS, s);
            // DS「Odile」GifPin の README「ツールバーの並び」: 注釈の左端は外形の左から 121、オプションは 170。
            near(layout[I_ANNOTATE].0, 121.0, "annotate x");
            near(layout[I_OPT].0, 170.0, "option x");
            near(layout[I_OPT].1, 32.0, "option w");
            near(toolbar_height(s), 40.0, "toolbar h");
            // 外形は DS の GifPin のツールバーの 362 (拡大率のボタン 56 を含む。t261107-d93c) に、
            // 「元の位置と拡大率に戻す」のボタン (34) を足し、右クリックのメニューへ移した最前面のボタン (34) と
            // その前の区切り (15) を引いた 347。DS (version 56) も 347。
            // 150%: 区切り 3 つの 13 × 1.5 = 19.5 がそれぞれ 20 に丸まる。
            if s == 1.0 {
                near(bar_w, 347.0, "toolbar w");
            } else {
                assert_eq!(bar_w, 522);
            }
            let (pw, ph, dd) = pop_layout(s);
            near(pw, 248.0, "popup w");
            near(ph, 134.0, "popup h");
            near(dd[1].top, 86.0, "limit dropdown y");
            let dd = dd[0];
            near(dd.left, 88.0, "dropdown x");
            near(dd.top, 42.0, "dropdown y");
            near(dd.right - dd.left, 144.0, "dropdown w");
            near(dd.bottom - dd.top, 32.0, "dropdown h");
            near(pw - dd.right, 16.0, "dropdown right");
            let (lw, lh) = widgets::list_size(GIF_SCALES.len(), dd.right - dd.left, s);
            near(lw, 180.0, "list w");
            near(lh, 176.0, "list h");
        }
    }

    /// GifPinAnnotate のカードの「寸法と置き方」(100% の px、トレイの左上から) と、通常モードの 72。
    #[test]
    fn tray_layout_follows_card() {
        let r = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let n = tray_layout_for(560, 1.0, false);
        assert_eq!((n.w, n.h, n.band), (560, 72, None));
        assert_eq!(n.view, r(8, 26, 552, 72));
        let e = tray_layout_for(560, 1.0, true);
        // 108 = 状態の段 26 + サムネイルの段 38 + シークバー 44。
        assert_eq!((e.w, e.h), (560, 108));
        // 削除は右から 8・上から 4、選択の解除は削除の左 4、区間外の注釈のトグルはその左 4。
        assert_eq!(e.del, r(530, 4, 552, 26));
        assert_eq!(e.clear, r(504, 4, 526, 26));
        assert_eq!(e.dock, r(478, 4, 500, 26));
        // 差のトグルはその左 4 (通常モードも同じ位置)。
        assert_eq!(e.diff, r(452, 4, 474, 26));
        assert_eq!(n.diff, e.diff);
        // フィルムストリップの窓は上から 26・左右 8・高さ 42、シークバーの段は上から 64・高さ 44。
        assert_eq!(e.view, r(8, 26, 552, 68));
        assert_eq!(e.band, Some(r(0, 64, 560, 108)));
        // 幅は画像と同じで、400 未満なら 400。
        assert_eq!(tray_layout_for(300, 1.0, true).w, 400);
        // 150%: 108 × 1.5 = 162、シークバーの段は 64 × 1.5 = 96 から。
        let e = tray_layout_for(840, 1.5, true);
        assert_eq!(
            (e.h, e.band.map(|b| (b.top, b.bottom))),
            (162, Some((96, 162)))
        );
    }

    /// 低い画像では、コピー・保存の帯が印の段に重なる。印の切り抜きは帯の左端で止め、印を帯の上に出さない。
    /// 帯が印の段の上か下にあれば切り抜きは画像のまま。
    #[test]
    fn head_clip_stops_at_status_band_over_head_row() {
        let area = rectf(100.0, 0.0, 900.0, 90.0);
        let band = rectf(500.0, 12.0, 888.0, 84.0);
        assert_eq!(head_clip(area, 30.0, 84.0, Some(band)).right, 500.0);
        assert_eq!(head_clip(area, 30.0, 84.0, Some(band)).left, 100.0);
        // 帯が印の段の上で終わる・印の段の下から始まる・帯が無い。
        let above = rectf(500.0, 0.0, 888.0, 30.0);
        let below = rectf(500.0, 84.0, 888.0, 130.0);
        for c in [Some(above), Some(below), None] {
            assert_eq!(head_clip(area, 30.0, 84.0, c).right, 900.0);
        }
        // 帯の左端が画像より左でも、切り抜きは画像の左端より左へ行かない。
        assert_eq!(
            head_clip(area, 30.0, 84.0, Some(rectf(50.0, 12.0, 888.0, 84.0))).right,
            100.0
        );
    }

    /// ボタンのタイマーは、そのボタンの遷移だけで張る。帯の遷移 (共有の `anims`) が動いていても、着いたボタンは張らない。
    #[test]
    fn button_easing_ignores_band_transitions() {
        let mut a = Anim::default();
        a.to((usize::MAX, 0), 0.0, VIS_MS, true);
        a.to((usize::MAX, 0), 10.0, VIS_MS, true);
        let look = Look::eased(BtnState::Normal, K_DIFF, &mut a, true);
        assert!(a.busy());
        assert!(!easing(look, BtnState::Normal));
        // 対照: ボタンの目標が変われば張る。
        let look = Look::eased(BtnState::Hover, K_DIFF, &mut a, true);
        assert!(easing(look, BtnState::Hover));
    }

    /// 再生中の印は次のフレームへ等速で滑り、遅れた刻みでは着いた所で待つ。一周で戻る所と削除した区間の手前では
    /// 動かさない: 動かすと印が帯を逆向きに滑る・削除した区間の中を通る。
    #[test]
    fn head_slide_stays_at_wrap_and_before_deleted() {
        let ms = Duration::from_millis;
        let mut tl = Timeline::new((0..10).map(|i| ms(40 * i)).collect(), ms(400));
        let (at, to, secs) = head_slide(&tl, 3, 0.02);
        assert!((at - 3.5).abs() < 1e-4 && to == 4.0 && (secs - 0.02).abs() < 1e-4);
        assert_eq!(head_slide(&tl, 3, 0.1), (4.0, 4.0, 0.0));
        // 一周で先頭へ戻る所。
        assert_eq!(head_slide(&tl, 9, 0.02), (9.0, 9.0, 0.0));
        // 次のフレームを削除した。
        tl.deleted.insert(5);
        assert_eq!(head_slide(&tl, 4, 0.02), (4.0, 4.0, 0.0));
    }
}
