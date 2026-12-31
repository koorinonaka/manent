//! 動画ピン: 録画を止めた位置に出す窓 (静止画ピンと同じ作り: DirectComposition の透過窓、物理 px の 1:1、
//! 枠 1 と影、移動・拡縮・閉じる・最前面)。画像の下端に全体バーの帯を重ね、下に acrylic のトレイ
//! (状態の文・削除のアイコンのボタン・フィルムストリップ) を付ける。
//! ホバーで静止画ピンと同じ並びのツールバー (コピー・今のフレーム・保存 / 注釈 / オプション、拡大率 /
//! 最前面 / 閉じる) を出す。オプションは書き出しの寸法のポップアップ (倍率の一覧) を開く。
//! 注釈は静止画ピンと同じエディタ (`annot_edit`) をホストする。注釈ごとに表示の区間 (保存したフレームの添字)
//! を持ち、注釈モードでは帯を画像から外してトレイのいちばん下の段に付ける (トレイは 108)。
//! 書き出しは元のフレームレートのまま、選んだ倍率で: コピーは一時 .gif を CF_HDROP と `GIF` で載せ、保存は .gif を保存する。

mod loopmark;
mod thumb_cache;

use self::thumb_cache::ThumbCache;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D_RECT_U};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, MAPVK_VSC_TO_VK, MapVirtualKeyW, ReleaseCapture, SetCapture, VK_BACK, VK_CONTROL,
    VK_DELETE, VK_ESCAPE, VK_LEFT, VK_PROCESSKEY, VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use crate::annot::{self, Annot, Doc, History, Span, Tool};
use crate::annot_edit::{self, Choice, Editor, HostRef, Vis};
use crate::capture::Image;
use crate::clip::{AnnotSeg, FrameStore, GifOptions, Lock, Quality, Rect, scaled_size};
use crate::export::ReservedFile;
use crate::layout::{local_img, pin_window_rect, place_popup, rescue_rect};
use crate::pin::{
    Lead, Resize, ZOOMS, alt, aspect, create_window, ctrl, draw_group_list, draw_marks,
    edge_cursor, edge_hit, group_list_size, in_pack, lead, lead_items, lead_len, lead_tip, shift,
    toolbar_rect, wheel_zoom, zoom_anchor, zoom_label, zoom_rect, zoom_sel,
};
use crate::record::Recorded;
use crate::settings::{GIF_FPS, LIMIT_TENTHS_MAX, MP4_FPS, SCALE_MIN};
use crate::spool::Thumbs;
use crate::timeline::{Timeline, clock_hms};
use crate::traymenu;
use crate::ui::anim::{self, Anim};
use crate::ui::widgets::status::{self, Band, Kind, Status};
use crate::ui::widgets::timeline::{
    BandBtn, BandGeo, LoopBtn, StripLayout, band_btn, band_geo, bracket_hit, bracket_side,
    center_scroll, draw_band, draw_head, draw_strip, follow, frame_at, frame_x, frame_xf,
    head_extent, loop_button, show_two_line_tip, strip_hit, strip_width, thumb_x, visible_frames,
};
use crate::ui::widgets::{
    self, Acrylic, BtnState, Capture, Item, Look, Tooltip, draw_icon, draw_toolbar, toolbar_hit,
    toolbar_layout, tray_icon_button,
};
use crate::ui::{
    self, Palette, Sprite, Style, Surface, contains, cursor, draw_text, fill_round, lparam_point,
    px, rectf, rf, stroke, track_leave, work_area,
};

const PIN_CLASS: PCWSTR = w!("OdileVideoPin");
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
/// 音量のスライダーを残すかの見回り (スライダーの窓に張る)。出ている間だけ回す。
const TIMER_VOL: usize = 7;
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
const K_LOOP: usize = 104;
/// 終わりの括弧がループの印に吸い付く距離 (100% の画面の px)。
const SNAP_PX: f32 = 5.0;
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

/// 帯の遷移の 1 コマ (画面の更新ごとに `tick_on_vsync` の糸が投函する)。
const WM_VIS_FRAME: u32 = WM_APP + 2;
/// 書き出しのポップアップの予測が出た (`pred_slot` に入れた)。
const WM_PRED: u32 = WM_APP + 0x10;
/// ループの印の準備が進んだか済んだ (`Loop::slot` に入れた)。
const WM_LOOP: u32 = WM_APP + 0x11;
/// 書き出しのポップアップの予測を計算し直すまでの待ち (`b3-d3`)。
const TIMER_PRED: usize = 8;
const PRED_DELAY_MS: u32 = 400;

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
    /// 重なったトリムの括弧: 押した画面の x。広げる向きへ動いたら `Trim` に替わる。
    TrimBoth(i32),
    /// 帯の下の段のつまみ (ストリップのスクロール): 押した x からつまみの中心までのずれ。
    Scroll(i32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TrayHot {
    /// ループの印のトグル (通常モードも注釈モードも)。
    Loop,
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
    Vol,
}

/// ループの印の状態。オンかどうかは `Timeline::loop_end` が持つ。
#[derive(Default)]
struct Loop {
    /// 縮めた絵の列。`None` は準備中かオフ。
    gray: Option<loopmark::Gray>,
    /// 裏で準備している録画。
    job: Option<Arc<FrameStore>>,
    marks: Vec<(usize, f32)>,
    /// 準備の世代。進めると古い準備は止まる。
    generation: Arc<AtomicU32>,
    slot: Arc<Mutex<Option<(u32, loopmark::Gray)>>>,
    /// 準備の済んだ割合 (千分率)。
    done: Arc<AtomicU32>,
}

/// 終わりの括弧のドラッグ: 押した x と終わりのフレーム。
#[derive(Clone, Copy)]
struct EndDrag {
    x: i32,
    from: usize,
    /// 括弧が 1 度でも動いた。
    moved: bool,
}

struct VideoPin {
    strip_layout: StripLayout,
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
    /// 録画のシステム音 (`record::Recorded::audio`)。再生で鳴らし、mp4 の書き出しが載せる。
    audio: Option<Arc<crate::audio::Audio>>,
    /// 音を鳴らす (帯の音のボタン。既定でオン、オフはミュート)。音付きのピンだけに効く。
    sound: bool,
    /// 再生の音量 (0〜100 %。帯の音のボタンのホバーの縦スライダー)。再生の糸と共有する。
    volume: Arc<AtomicU32>,
    /// 音の再生の糸。初めて鳴らすときに作る。
    player: Option<crate::audio_out::Player>,
    /// 最後に音を合わせたときの (今のフレーム, トリム, 削除の数)。再生の刻みで違えば、位置や区間が変わったので合わせ直す。
    heard: Option<(usize, (usize, usize), usize)>,
    thumbs: Thumbs,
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
    /// サムネイルのビットマップ。描くときに作り、可視範囲と隣接する左右各 1 画面の間だけ使い回す。
    thumb_bmps: RefCell<ThumbCache<ID2D1Bitmap1>>,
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
    /// ループ再生 (既定でオン。音付きのピンはオフ)。オフは最後のフレームで止まる。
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
    /// ループの印 (トレイのループできる位置のボタン)。
    loops: Loop,
    end_drag: Option<EndDrag>,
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
    /// 書き出しのポップアップと、拡大率・束の一覧。
    pop: Acrylic,
    list: Acrylic,
    /// 帯の音のボタンのホバーで出す、再生の音量の縦スライダー (`show_volume`)。
    vol: Acrylic,
    /// 音量のスライダーの窓の画面の矩形。隠れている間は空。
    vol_rect: RECT,
    /// 音量のスライダーをドラッグしている (スライダーの窓がマウスを捕まえている)。
    vol_drag: bool,
    pop_rect: RECT,
    list_rect: RECT,
    pop_open: bool,
    /// `list` の窓を拡大率の一覧 (ツールバーの拡大率のボタンの下) として開いている。
    zoom_open: bool,
    /// `list` の窓を束の一覧 (束のピンを閉じるときの一覧。閉じるのボタンの下) として開いている。
    group_open: bool,
    /// この上にいる書き出しのポップアップの部品。
    pop_hover: Option<PopHot>,
    list_hover: Option<usize>,
    /// 書き出しの倍率 (%)。`SCALE_MIN`〜100 の整数 (欄に打てるので `SCALES` に無い値もある)。
    scale: u32,
    /// mp4 の書き出しに載せる音の音量 (0〜100 %)。再生の音量とミュートとは別。
    export_volume: u32,
    /// 書き出しの音量のスライダーをドラッグしている (ポップアップの窓がマウスを捕まえている)。
    pop_drag: bool,
    /// 書き出しのファイルサイズの上限 (0.1 MB 単位)。0 は上限なし。GIF と mp4 の両方に効く。
    limit_tenths: u32,
    /// 入力中の欄と、その字と、全部を選んでいるか (欄を押した直後。字を打つと置き換わる)。
    /// 確定 (`end_field_edit`) するまで `limit_tenths`・`scale` に入れない。
    field_edit: Option<(Field, String, bool)>,
    /// 書き出しの形式。出したときは `Format::initial` で決める。録画のピンで選ぶと設定 `gif_export_format` に覚える。
    format: Format,
    /// 書き出しの fps と品質 (形式ごと。添字は `Format as usize`)。fps の 0 は未設定 (`chosen_fps`)。
    export_fps: [u32; 2],
    export_quality: [Quality; 2],
    /// 上限に合わせて下げないもの (GIF と mp4 で共通)。
    export_lock: Lock,
    /// 書き出しのポップアップの予測。`None` は計算中。
    pred: Option<PredOut>,
    /// 予測の世代。設定を変えたら進め、古い計算をやめさせる (`stop`) / 結果を捨てる。
    pred_gen: Arc<AtomicU32>,
    /// 裏の計算の結果 (世代, 予測)。`WM_PRED` で受け取る。
    pred_slot: Arc<Mutex<Option<(u32, PredOut)>>>,
    /// ポップアップを閉じた後の書き出しでも、同じ映像の試し書きを再利用する。
    mp4_samples: Arc<crate::mp4::SampleCache>,
    /// ボタンの遷移中の見た目。描く (`&VideoPin`) の中で進めるので RefCell。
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
    temp: Vec<ReservedFile>,
    /// エンコード中 (busy) の結果の受け口。`Some` の間はコピーと保存を無効にする。
    encoding: bool,
    /// エンコードが `BUSY_LOOK_MS` を超えた。コピーと保存を無効の見た目で描く。
    busy_look: bool,
    /// エンコードの進捗 (`pack_progress`)。エンコードのスレッドが書き、帯の刻みが読む。
    progress: Arc<AtomicU64>,
    /// 今のエンコードはコピー (進捗の帯のアイコン)。
    export_copy: bool,
    /// 今のエンコードの形式 (進捗の帯の文言)。
    export_format: Format,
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
    /// 閉じるときの未保存の確認 (`pop` の窓) を開いている。
    confirm: Option<Confirm>,
    /// 保存かコピーを終えた (閉じるときに確認を出さない)。
    exported: bool,
}

/// 未保存の確認の状態。ボタンは 0 = 保存、1 = 保存せずに閉じる。
#[derive(Clone, Copy, Default)]
struct Confirm {
    focus: usize,
    hover: Option<usize>,
}

/// これより長い未保存の録画は、閉じる前に確かめる。
const CONFIRM_OVER: Duration = Duration::from_secs(60);

/// 閉じる前に未保存の確認を出すか: 画面から録った録画で、`CONFIRM_OVER` を超え、まだ保存もコピーもしていない。
/// ファイルから開いたピンは元のファイルが残るので出さない。
fn needs_confirm(captured: bool, total: Duration, exported: bool) -> bool {
    captured && !exported && total > CONFIRM_OVER
}

fn wants_confirm(p: &VideoPin) -> bool {
    needs_confirm(p.home.captured, p.tl.total(), p.exported)
}

/// `WM_CLOSE` で閉じると未保存の確認が出る動画ピンか (トレイのメニュー)。
pub fn asks_before_close(hwnd: HWND) -> bool {
    find(hwnd).is_some_and(|p| wants_confirm(&p.borrow()))
}

/// 確認のポップアップの中身 (ポップアップの左上から): 幅 296、上 14・左右 16・下 16 (canvas t261210-0079 の B08)。
/// 題 (`body-strong` 20) の下 4 に説明 (`caption`、幅 264 で折り返す)、その下 12 にボタン (高さ 32、右に寄せて間 8)。
struct ConfirmLay {
    w: i32,
    h: i32,
    desc_top: i32,
    desc: ui::Text,
    /// 保存・保存せずに閉じる。
    btns: [RECT; 2],
}

fn confirm_layout(total: Duration, s: f32) -> ConfirmLay {
    let t = crate::strings();
    let body = t.confirm_body.replace("{t}", &clock_hms(total));
    let desc = ui::text_wrapped(
        &body,
        Style::Caption,
        s,
        (px(296.0, s) - 2 * px(16.0, s)) as f32,
    );
    let (w, h, desc_top, btns) = confirm_geometry(
        desc.h,
        widgets::text_button_width(t.save, s),
        widgets::text_button_width(t.confirm_discard, s),
        s,
    );
    ConfirmLay {
        w,
        h,
        desc_top,
        desc,
        btns,
    }
}

/// `confirm_layout` の寸法だけ (説明の高さとボタンの幅から): 幅・高さ・説明の上・ボタン 2 つ。
fn confirm_geometry(desc_h: f32, w0: i32, w1: i32, s: f32) -> (i32, i32, i32, [RECT; 2]) {
    let w = px(296.0, s);
    let pad = px(16.0, s);
    let desc_top = px(14.0, s) + px(20.0, s) + px(4.0, s);
    let top = desc_top + desc_h.ceil() as i32 + px(12.0, s);
    let bh = px(32.0, s);
    let r1 = RECT {
        left: w - pad - w1,
        top,
        right: w - pad,
        bottom: top + bh,
    };
    let r0 = RECT {
        left: r1.left - px(8.0, s) - w0,
        top,
        right: r1.left - px(8.0, s),
        bottom: top + bh,
    };
    (w, top + bh + pad, desc_top, [r0, r1])
}

/// コピーしたフレーム: そのときの保存したフレーム (貼り付けで差し替わっても残る)、その添字、自分の時間、サムネイル。
struct FrameClip {
    store: Arc<FrameStore>,
    src: Vec<usize>,
    durs: Vec<Duration>,
    thumbs: Thumbs,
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
    static PINS: RefCell<Vec<Rc<RefCell<VideoPin>>>> = const { RefCell::new(Vec::new()) };
}

fn find(hwnd: HWND) -> Option<Rc<RefCell<VideoPin>>> {
    PINS.with(|p| {
        p.try_borrow()
            .ok()?
            .iter()
            .find(|x| x.try_borrow().is_ok_and(|x| x.hwnd == hwnd))
            .cloned()
    })
}

/// `hwnd` が 動画ピンのツールバーなどの窓なら、そのピンの窓。
pub fn hud_owner(hwnd: HWND) -> Option<HWND> {
    find_hud(hwnd).and_then(|(p, _)| p.try_borrow().ok().map(|p| p.hwnd))
}

fn find_hud(hwnd: HWND) -> Option<(Rc<RefCell<VideoPin>>, Role)> {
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
            } else if g.vol.hwnd == hwnd {
                Role::Vol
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

/// 録画を `at` (録画した矩形、物理 px) に 動画ピンとして出す。
/// 窓・面・ビットマップを作れなければ (一辺が D2D の上限を超えるなど) `Err` を返し、窓は残さない。
/// `captured` は画面から録ったピン (`pin::Home::blends`)。`from_gif` は GIF のファイルから開いたピン (書き出しの形式の既定が GIF)。
/// `band` は出した直後に帯で見せる知らせ (録画を上限で止めた理由)。
pub fn create(
    mut rec: Recorded,
    at: RECT,
    captured: bool,
    from_gif: bool,
    band: Option<Band>,
) -> windows::core::Result<()> {
    // 録画も GIF の読み込みもここを通る。以後 push しないので差分の基準を捨てる。
    rec.store.finish();
    let tl = Timeline::new(rec.ts, rec.end);
    let pin = build(
        Arc::new(rec.store),
        tl,
        rec.audio,
        rec.thumbs,
        rec.thumb_size,
        at,
        captured,
    )?;
    pin.borrow_mut().format =
        Format::initial(captured, from_gif, &crate::settings().gif_export_format);
    if let Some(band) = band {
        show_status(&pin, band);
    }
    // 音付きの録画は、出たらすぐ音と一緒に再生する (1 周で止まる)。
    if pin.borrow().audio.is_some() {
        set_playing(&pin, true);
        paint_all(&pin);
    }
    Ok(())
}

/// フレームとタイムラインから 動画ピンを `at` (拡縮前の画像の矩形、物理 px) に出す (`create` と `reopen` の共通)。
fn build(
    store: Arc<FrameStore>,
    mut tl: Timeline,
    audio: Option<Arc<crate::audio::Audio>>,
    thumbs: Thumbs,
    thumb_size: (u32, u32),
    at: RECT,
    captured: bool,
) -> windows::core::Result<Rc<RefCell<VideoPin>>> {
    tl.loop_end = crate::settings()
        .gif_loop_marks
        .then(|| tl.loop_end.unwrap_or(tl.trim.1));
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
            hud(false)?,
        );
        Ok((surface, bitmap, huds))
    })();
    let (surface, bitmap, (tray, tip, mut bar, pop, list, vol)) = match parts {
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
    let has_audio = audio.is_some();
    let pin = Rc::new(RefCell::new(VideoPin {
        strip_layout: StripLayout::default(),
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
        audio,
        sound: true,
        volume: Arc::new(AtomicU32::new(100)),
        player: None,
        heard: None,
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
        thumb_bmps: RefCell::new(ThumbCache::new()),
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
        // 音付きのピンは 1 周で止める (音を繰り返し鳴らさない)。
        looping: !has_audio,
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
        loops: Loop::default(),
        end_drag: None,
        timeline: true,
        last_in: Instant::now(),
        marquee: None,
        bar_rect: RECT::default(),
        bar_hover: None,
        bar_pressed: None,
        pop,
        list,
        vol,
        vol_rect: RECT::default(),
        vol_drag: false,
        pop_rect: RECT::default(),
        list_rect: RECT::default(),
        pop_open: false,
        zoom_open: false,
        group_open: false,
        pop_hover: None,
        list_hover: None,
        scale: crate::settings().gif_export_scale,
        export_volume: 100,
        pop_drag: false,
        limit_tenths: crate::settings().limit_tenths(),
        field_edit: None,
        // 呼び手 (`create`・`reopen`) が決め直す。
        format: Format::Mp4,
        export_fps: [
            crate::settings().export_gif_fps,
            crate::settings().export_mp4_fps,
        ],
        export_quality: [
            crate::settings().export_gif_quality,
            crate::settings().export_mp4_quality,
        ],
        export_lock: crate::settings().export_lock,
        pred: None,
        pred_gen: Arc::new(AtomicU32::new(0)),
        pred_slot: Arc::new(Mutex::new(None)),
        mp4_samples: Arc::default(),
        anims: RefCell::new(Anim::default()),
        vsync: Arc::new(AtomicU32::new(0)),
        vis_pending: Arc::new(AtomicBool::new(false)),
        topmost: true,
        edge_timer: false,
        edge_gen: Arc::new(AtomicU32::new(0)),
        temp: Vec::new(),
        encoding: false,
        busy_look: false,
        progress: Arc::new(AtomicU64::new(0)),
        export_copy: false,
        export_format: Format::Gif,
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
        confirm: None,
        exported: false,
    }));
    PINS.with(|p| p.borrow_mut().push(pin.clone()));
    sync_loop(&mut pin.borrow_mut());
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

struct ClosedTimeline {
    timeline: Timeline,
    exported: bool,
}

impl ClosedTimeline {
    fn take(timeline: &mut Timeline, exported: bool) -> Self {
        Self {
            timeline: std::mem::replace(
                timeline,
                Timeline::new(vec![Duration::ZERO], Duration::ZERO),
            ),
            exported,
        }
    }
}

/// 閉じた 動画ピン。トレイの「閉じたピンを戻す」で出し直す (`crate::pin` が静止画ピンと同じ列に積む)。
pub struct Closed {
    store: Arc<FrameStore>,
    tl: ClosedTimeline,
    audio: Option<Arc<crate::audio::Audio>>,
    thumbs: Thumbs,
    thumb_size: (u32, u32),
    w: u32,
    h: u32,
    img: RECT,
    home: crate::pin::Home,
    zoom: f32,
    topmost: bool,
    doc: Doc,
    ann: Ann,
    format: Format,
    export_volume: u32,
}

/// 閉じた 動画ピンを、閉じたときの場所・倍率・フレームの編集・注釈 (undo の列も)・最前面のまま出し直す。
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
    let pin = match build(
        c.store,
        c.tl.timeline,
        c.audio,
        c.thumbs,
        c.thumb_size,
        at,
        c.home.captured,
    ) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("gifpin: reopen failed: {e}");
            return;
        }
    };
    {
        let mut p = pin.borrow_mut();
        p.exported = c.tl.exported;
        p.format = c.format;
        p.export_volume = c.export_volume;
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
fn band_of(p: &VideoPin) -> (RECT, BandGeo) {
    if let Some(b) = tray_layout(p).band {
        let b = offset(b, p.tray_rect.left, p.tray_rect.top);
        return (b, band_geo(b.right - b.left, p.s, p.audio.is_some()));
    }
    let g = band_geo(p.img.right - p.img.left, p.s, p.audio.is_some());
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
    /// ループの印のトグル: `diff` の左 4。
    loops: RECT,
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

fn tray_layout(p: &VideoPin) -> TrayLayout {
    tray_layout_for(p.img.right - p.img.left, p.s, p.edit.is_some())
}

/// 削除は 22 × 22 のアイコンのボタン。右辺はトレイの右から 8・上から 4。選択の解除は削除の左 4、ピンはその左 4、差はピンの左 4、ループの印は差の左 4。
/// 注釈モード (`edit`) は高さ 108 = 状態の段 26 + サムネイルの段 38 + シークバー 44 (VideoPinAnnotate のカード)。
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
    let loops = offset(diff, -(bh + px(4.0, s)), 0);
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
        loops,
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
fn apply_rect(pin: &Rc<RefCell<VideoPin>>) -> bool {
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
fn move_to(pin: &Rc<RefCell<VideoPin>>) {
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
fn set_scale(pin: &Rc<RefCell<VideoPin>>, dpi: u32) {
    let s = dpi as f32 / 96.0;
    let old = std::mem::replace(&mut pin.borrow_mut().s, s);
    if old == s {
        return;
    }
    eprintln!("gifpin: dpi {} -> {dpi}", (old * 96.0).round());
    apply_rect(pin);
}

/// 拡大率がその場で変わった。モニタの DPI を読み直す (WM_DPICHANGED も来るが、`set_scale` は同じ s なら
/// 何もしない)。最小化中の 動画ピンは戻すときに読み直す。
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

/// タスクバーのボタンの題に使う、開いている 動画ピンの (窓, 幅, 高さ)。開いた順。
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
fn set_minimized(pin: &Rc<RefCell<VideoPin>>, min: bool) {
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
fn place_huds(pin: &Rc<RefCell<VideoPin>>) {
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
fn set_timeline(pin: &Rc<RefCell<VideoPin>>, on: bool) {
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
fn timeline_tick(pin: &Rc<RefCell<VideoPin>>) {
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
            || ((p.pop_open || p.ann_pop.is_some() || p.confirm.is_some())
                && contains(&p.pop_rect, pt))
            || (p.zoom_open && contains(&p.list_rect, pt));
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

fn set_dock(pin: &Rc<RefCell<VideoPin>>, on: bool) {
    {
        let mut p = pin.borrow_mut();
        p.dock = on;
        p.last_in = Instant::now();
        paint_tray(&p);
    }
    eprintln!("gifpin: keep timeline {on}");
}

/// ツールバーを静止画ピンと同じ置き方 (上 8 → 下 8 → 内側の右上 8) で置いて出す。
fn place_bar(p: &mut VideoPin) {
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
    if p.confirm.is_some() {
        place_confirm(p);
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
        if p.pop_open || p.confirm.is_some() {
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
fn place_zoom_list(p: &mut VideoPin) {
    let s = p.s;
    let (layout, _) = toolbar_layout(&items(p), s);
    let (lw, lh) = widgets::list_size(ZOOMS.len(), 0, s);
    let x = p.bar_rect.left + layout[I_ZOOM + lead_off(p)].0;
    p.list_rect = place_popup(x, p.bar_rect, lw, lh, work_area(p.img), s);
    let r = p.list_rect;
    p.list.show_at(r);
}

/// 拡大率の一覧を開く / 閉じる。開くと書き出しのポップアップは閉じる。
fn set_zoom_list(p: &mut VideoPin, open: bool) {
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

/// 束の一覧を開いている 動画ピンがあれば、その一覧を閉じる。閉じたら true (`pin::close_group_lists` から呼ぶ)。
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
fn set_group_list(p: &mut VideoPin, open: bool) {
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
fn place_group_list(p: &mut VideoPin) {
    let (lw, lh) = group_list_size(p.s);
    let at = I_CLOSE + lead_off(p);
    let x = p.bar_rect.left + toolbar_layout(&items(p), p.s).0[at].0;
    p.list_rect = place_popup(x, p.bar_rect, lw, lh, work_area(p.img), p.s);
    let r = p.list_rect;
    p.list.show_at(r);
}

/// 拡大率の一覧か束の一覧 (どちらも `list` の窓) を描く。
fn paint_zoom_list(p: &VideoPin) {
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

/// 書き出しのポップアップの数字の欄。
#[derive(Clone, Copy, PartialEq, Debug)]
enum Field {
    /// サイズ上限 (MB、小数 1 桁、0.1〜9999)。
    Limit,
    /// 倍率 (%、整数、`SCALE_MIN`〜100)。
    Scale,
    /// mp4 に載せる音の音量 (%、整数、0〜100)。
    Volume,
}

/// 書き出しのポップアップの押せる部品。セグメントは項目の添字を持つ。
#[derive(Clone, Copy, PartialEq, Debug)]
enum PopHot {
    Format(usize),
    Limit(usize),
    LimitField,
    Fps(usize),
    FpsLock,
    Scale(usize),
    ScaleField,
    ScaleLock,
    Quality(usize),
    Volume,
    VolumeField,
}

/// サイズ上限のセグメント (0.1 MB 単位。0 は「なし」)。
const LIMITS: [u32; 4] = [0, 100, 250, 500];
/// 倍率のセグメント (%)。
const SCALES: [u32; 4] = [100, 75, 50, 25];
/// 品質のセグメントの並び。
const QUALITIES: [Quality; 3] = [Quality::High, Quality::Balanced, Quality::Small];

/// 書き出しのポップアップの予測 (`clip::Prediction` の GIF と mp4 をそろえたもの)。
#[derive(Clone, Copy, Debug, PartialEq)]
struct PredOut {
    bytes: u64,
    /// 上限に合わせて下げた後の fps と倍率。
    fps: u32,
    scale_pct: u32,
    /// 上限に合わせて品質を下げる。
    lowered: bool,
    /// 下げ切っても上限を超える見込み。
    over: bool,
    /// 超える見込みのとき、上限に収まるトリムの秒。
    fit_secs: Option<f64>,
}

/// 書き出しの形式。
#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    Gif,
    Mp4,
}

impl Format {
    /// ピンを出したときの形式。録画は設定に覚えた形式 (`v`、無ければ mp4)、
    /// 開いたファイルは元の形式 (GIF のファイルは GIF、動画のファイルは mp4)。
    fn initial(captured: bool, from_gif: bool, v: &str) -> Format {
        if captured {
            Format::remembered(v).unwrap_or(Format::Mp4)
        } else if from_gif {
            Format::Gif
        } else {
            Format::Mp4
        }
    }

    /// 設定に残した形式 (`ext` の文字列)。`auto` と無い値は `None`。
    fn remembered(v: &str) -> Option<Format> {
        [Format::Gif, Format::Mp4]
            .into_iter()
            .find(|f| f.ext() == v)
    }

    fn ext(self) -> &'static str {
        match self {
            Format::Gif => "gif",
            Format::Mp4 => "mp4",
        }
    }

    /// 保存ダイアログで選ばれたファイルの拡張子の形式。mp4 でなければ GIF。
    fn of_path(path: &std::path::Path) -> Format {
        match path.extension().and_then(|e| e.to_str()) {
            Some(e) if e.eq_ignore_ascii_case("mp4") => Format::Mp4,
            _ => Format::Gif,
        }
    }
}

impl Field {
    /// 打てる整数の桁数。範囲の外 (10000 MB・250 %) も打てて、確定のときに端へ寄せる (`value`)。
    fn digits(self) -> usize {
        match self {
            Field::Limit => 5,
            Field::Scale | Field::Volume => 3,
        }
    }

    /// 欄の字 `buf` に `c` を打った後の字。数字 (全角も) と、サイズ上限だけ小数点 (`.`・`．`) を 1 つ受け、
    /// 小数は 1 桁まで。受けない字と桁のあふれは `None` (打たなかったことにする)。
    fn push(self, buf: &str, c: char) -> Option<String> {
        let c = match c {
            '0'..='9' | '.' => c,
            '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
            '．' => '.',
            _ => return None,
        };
        let (int, frac) = match buf.split_once('.') {
            Some((i, f)) => (i, Some(f)),
            None => (buf, None),
        };
        let ok = match (c, frac) {
            ('.', _) if self != Field::Limit => false,
            ('.', f) => f.is_none(),
            (_, Some(f)) => f.is_empty(),
            (_, None) => int.len() < self.digits(),
        };
        ok.then(|| format!("{buf}{c}"))
    }

    /// 確定した値: サイズ上限は 0.1 MB 単位で 1〜`LIMIT_TENTHS_MAX`、倍率は `SCALE_MIN`〜100、音量は 0〜100 に寄せる
    /// (`b3-d1`・`b4-d1`)。空と小数点だけは `None` (前の値のまま)。
    fn value(self, buf: &str) -> Option<u32> {
        let (int, frac) = buf.split_once('.').unwrap_or((buf, ""));
        if int.is_empty() && frac.is_empty() {
            return None;
        }
        let int: u32 = if int.is_empty() { 0 } else { int.parse().ok()? };
        Some(match self {
            Field::Limit => {
                let d = frac.parse::<u32>().unwrap_or(0);
                (int * 10 + d).clamp(1, LIMIT_TENTHS_MAX)
            }
            Field::Scale => int.clamp(SCALE_MIN, 100),
            Field::Volume => int.min(100),
        })
    }
}

/// 0.1 MB 単位の上限を欄の字にする (「0.5」・「10」)。
fn tenths_text(v: u32) -> String {
    if v.is_multiple_of(10) {
        (v / 10).to_string()
    } else {
        format!("{}.{}", v / 10, v % 10)
    }
}

/// 欄 `f` を入力中にする (ほかの欄を入力中なら先に確定する)。今の値を全部選んだ状態で始める (`b1-d2`)。
fn begin_field_edit(p: &mut VideoPin, f: Field) {
    if p.field_edit.as_ref().is_some_and(|e| e.0 == f) {
        return;
    }
    end_field_edit(p, true);
    let v = match f {
        Field::Limit if p.limit_tenths > 0 => tenths_text(p.limit_tenths),
        Field::Limit => String::new(),
        Field::Scale => p.scale.to_string(),
        Field::Volume => p.export_volume.to_string(),
    };
    p.field_edit = Some((f, v, true));
    paint_pop(p);
}

/// 入力中の欄を閉じる。`commit` なら打った値を入れ、次の動画ピンのために設定へ残す (空は前の値のまま)。
/// 入力中でなければ何もしない。
fn end_field_edit(p: &mut VideoPin, commit: bool) {
    let Some((f, buf, _)) = p.field_edit.take() else {
        return;
    };
    match (f, commit.then(|| f.value(&buf)).flatten()) {
        (Field::Limit, Some(v)) => set_limit(p, v),
        (Field::Scale, Some(v)) => set_export_scale(p, v),
        (Field::Volume, Some(v)) => set_export_volume(p, v),
        _ => paint_pop(p),
    }
}

/// 入力中の欄に字を打った (IME で打った全角の数字と小数点も `WM_CHAR` で届く)。
fn field_char(p: &mut VideoPin, c: char) {
    let Some((f, buf, all)) = p.field_edit.as_mut() else {
        return;
    };
    let base = if *all { "" } else { buf.as_str() };
    if let Some(next) = f.push(base, c) {
        *buf = next;
        *all = false;
        paint_pop(p);
    }
}

/// 入力中の欄のキー。Enter で確定、Esc で取り消し、Backspace・Delete で消す。
/// Ctrl の付いたキー (Ctrl+S など) は確定してからピンのショートカットに回す (`false` を返す)。
/// ほかのキー (矢印・Delete のフレームの削除など) はピンに回さない。
fn field_key(p: &mut VideoPin, vk: u16) -> bool {
    if p.field_edit.is_none() {
        return false;
    }
    if unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0 {
        end_field_edit(p, true);
        return false;
    }
    match vk {
        v if v == VK_RETURN.0 => end_field_edit(p, true),
        v if v == VK_ESCAPE.0 => end_field_edit(p, false),
        v if v == VK_BACK.0 || v == VK_DELETE.0 => {
            if let Some((_, buf, all)) = p.field_edit.as_mut() {
                if std::mem::take(all) {
                    buf.clear();
                } else if v == VK_BACK.0 {
                    buf.pop();
                }
            }
            paint_pop(p);
        }
        _ => {}
    }
    true
}

/// サイズ上限を入れ、設定に残し、予測を計算し直す。
fn set_limit(p: &mut VideoPin, v: u32) {
    p.limit_tenths = v;
    crate::update_settings(|s| s.set_limit_tenths(v));
    eprintln!("gifpin: export limit {} MB", tenths_text(v));
    export_changed(p);
}

/// 倍率を入れ、設定に残し、予測を計算し直す。
fn set_export_scale(p: &mut VideoPin, v: u32) {
    p.scale = v;
    crate::update_settings(|s| s.gif_export_scale = v);
    let (w2, h2) = scaled_size(p.w, p.h, v);
    eprintln!("gifpin: export scale {v}% -> {w2}x{h2}");
    export_changed(p);
}

/// 書き出しの音量を入れ、予測を計算し直す (0 % は音のトラックを書かないので大きさが変わる)。
/// 再生の音量と同じくピンごとに持ち、設定に残さない。
fn set_export_volume(p: &mut VideoPin, v: u32) {
    p.export_volume = v;
    eprintln!("gifpin: export volume {v}%");
    export_changed(p);
}

/// 書き出しのポップアップに音量の行を出す: 音付きのピンで、形式が mp4 のとき。
fn volume_row(p: &VideoPin) -> bool {
    p.audio.is_some() && p.format == Format::Mp4
}

/// 書き出しの設定が変わった: 予測を計算中にして `PRED_DELAY_MS` 後に計算し直し (`b3-d3`)、描き直す。
/// 注意の行の有無でポップアップの高さが変わるので置き直す。
fn export_changed(p: &mut VideoPin) {
    if !p.pop_open {
        return;
    }
    p.pred_gen.fetch_add(1, Ordering::AcqRel);
    p.pred = None;
    unsafe {
        SetTimer(Some(p.hwnd), TIMER_PRED, PRED_DELAY_MS, None);
    }
    place_pop(p);
    paint_pop(p);
}

/// 予測をやめる (ポップアップを閉じた・ピンを閉じた)。走っている計算は次の試しエンコードの前で止まる。
fn stop_pred(p: &mut VideoPin) {
    p.pred_gen.fetch_add(1, Ordering::AcqRel);
    p.pred = None;
    unsafe {
        let _ = KillTimer(Some(p.hwnd), TIMER_PRED);
    }
}

/// 書き出しのポップアップの部品 (ポップアップの左上から)。canvas「書き出しのサイズ指定」(`gen.js` の `POP`)。
struct PopLayout {
    w: i32,
    h: i32,
    /// 行 (形式・サイズ上限・fps・倍率・品質) のセグメント。
    seg: [RECT; 5],
    /// サイズ上限と倍率の欄。
    limit_field: RECT,
    scale_field: RECT,
    /// 音量の行のスライダーと欄 (`volume_row` のときだけ)。
    volume: Option<(RECT, RECT)>,
    /// fps と倍率の固定の鍵。
    fps_lock: RECT,
    scale_lock: RECT,
    /// サイズ上限の行と fps の行の間の区切り線。
    rule: RECT,
    /// 予測の欄。
    pred: RECT,
}

/// 424 × 346 (注意の行 `msg` があれば 382)。行は段 32、上から 42・86・142・186・230 (区切り線をはさむ所だけ間 24)。
/// セグメントは左 104 から、欄と組む行は 176、ほかは 264 (右端 368)。欄 80 × 32 は左 288、鍵 32 × 32 は左 376。
/// 区切り線は上から 130 (サイズ上限の行の下 12)、幅 392。予測の欄は上から 274、392 × 56 (注意の行で 92)。下の内側 16。
/// `volume` なら品質の行の下 (上から 274) に音量の行を足し、予測の欄から下を 44 下げる。
fn pop_layout(s: f32, msg: bool, volume: bool) -> PopLayout {
    let r = |l: f32, t: f32, w: f32, h: f32| RECT {
        left: px(l, s),
        top: px(t, s),
        right: px(l + w, s),
        bottom: px(t + h, s),
    };
    let rows = [42.0, 86.0, 142.0, 186.0, 230.0];
    let seg_w = [264.0, 176.0, 264.0, 176.0, 264.0];
    let pred_h = if msg { 92.0 } else { 56.0 };
    let pred_y = if volume { 318.0 } else { 274.0 };
    PopLayout {
        w: px(424.0, s),
        h: px(pred_y + pred_h + 16.0, s),
        seg: std::array::from_fn(|i| r(104.0, rows[i], seg_w[i], 32.0)),
        limit_field: r(288.0, rows[1], 80.0, 32.0),
        scale_field: r(288.0, rows[3], 80.0, 32.0),
        volume: volume.then(|| (r(104.0, 274.0, 176.0, 32.0), r(288.0, 274.0, 80.0, 32.0))),
        fps_lock: r(376.0, rows[2], 32.0, 32.0),
        scale_lock: r(376.0, rows[3], 32.0, 32.0),
        rule: r(16.0, 130.0, 392.0, 1.0),
        pred: r(16.0, pred_y, 392.0, pred_h),
    }
}

/// ポップアップをツールバーの下 4 に、左端をオプションのボタンに揃えて出す (下に入らなければ上 4、
/// 右に入らなければ作業領域に入るまで左へ)。
fn place_pop(p: &mut VideoPin) {
    let s = p.s;
    let (layout, _) = toolbar_layout(&items(p), s);
    let work = work_area(p.img);
    // 注釈の色・線幅・文字の大きさは開いたボタン、書き出しはオプションのボタンに揃える。
    let lay = pop_layout(s, pred_msg(p).is_some(), volume_row(p));
    let (pw, ph) = (lay.w, lay.h);
    let (anchor, pw, ph) = match p.ann_pop {
        Some(c) => annot_edit::popup_geometry(c, &annot_edit::shown(p), s),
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
}

/// ツールバーの並び: 注釈モードはエディタの並び。
/// ツールバーの並び。注釈モードでなければ、左端に束の 1 群 (あれば) が付く。
fn items(p: &VideoPin) -> Vec<Item> {
    if p.edit.is_some() {
        annot_edit::items()
    } else {
        lead_items(p.hwnd, &ITEMS)
    }
}

/// ツールバーの左端の 1 群の数。並びの添字からこれを引くと `ITEMS` の添字。
fn lead_off(p: &VideoPin) -> usize {
    if p.edit.is_some() {
        0
    } else {
        lead_len(&items(p))
    }
}

fn bar_rect(p: &VideoPin) -> RECT {
    toolbar_rect(p.img, p.s, &items(p), &crate::pin::front_images(p.hwnd))
}

// ---- 描画 ----

fn paint_all(pin: &Rc<RefCell<VideoPin>>) {
    let mut p = pin.borrow();
    if p.shown != p.tl.cur {
        // 再生境界で位置だけ移ったときも、現在の画像を転送してから描く。
        drop(p);
        update(pin);
        p = pin.borrow();
    } else {
        paint_pin(&p);
        paint_tray(&p);
    }
    if p.bar.visible() {
        paint_bar(&p);
        paint_pop(&p);
        paint_zoom_list(&p);
    }
}

fn visible(p: &VideoPin) -> Option<(usize, usize)> {
    let lay = tray_layout(p);
    let items = p.strip_layout.items(&p.tl, p.s);
    visible_frames(&items, p.scroll, lay.view.right - lay.view.left)
}

/// 遷移の間、画面の更新 (DwmFlush) ごとに `WM_VIS_FRAME` を投函する。WM_TIMER は 15.6 ms 刻みでカクつく。
/// `vsync` は今の糸の番号 (0 は止まっている)。遷移が終われば `paint_pin` が 0 にし、糸は次の更新で抜ける。
/// 止めてすぐ次の遷移が始まると新しい番号の糸を出し、古い糸は番号が変わったのを見て抜ける。
/// 番号が無いと古い糸が残って糸が増え、投函が列を埋めて入力と WM_TIMER が届かなくなる
/// (2026-11-06、端のスクロールで遷移が毎コマ止まり・始まり、4 ms ごとに投函され、ボタンを離しても止まらなかった)。
fn tick_on_vsync(p: &VideoPin) {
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
fn band_anim(p: &VideoPin, sprite: bool) -> BandAnim {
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

fn paint_pin(p: &VideoPin) {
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
    p: &VideoPin,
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
    p: &VideoPin,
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
            p.audio.is_some().then_some(p.sound),
            p.play_hover,
            vis,
            rail_hot(p),
            head,
            sel,
            None,
            None,
            p.diff.then(|| p.store.diffs()),
            &p.loops.marks,
            s,
        );
        if fading {
            ctx.PopLayer();
        }
        ctx.PopAxisAlignedClip();
    }
}

fn paint_tray(p: &VideoPin) {
    // timeline はフェード開始時に false になる。実際に窓を隠すまでは描き続ける。
    if !p.tray.on_screen() {
        return;
    }
    crate::insight_scope!("gif_paint_tray");
    let pal = ui::palette();
    let s = p.s;
    let lay = tray_layout(p);
    let items = p.strip_layout.items(&p.tl, s);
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
            || (hot == TrayHot::Diff && p.diff)
            || (hot == TrayHot::Loop && p.tl.loop_end.is_some());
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
        loop_button(
            ctx,
            lay.loops.left as f32,
            lay.loops.top as f32,
            loop_state(p),
            eased(p, p.tray.hwnd, K_LOOP, state(TrayHot::Loop, false)),
            pal,
            s,
        );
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
            "deselect",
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
            if p.edit.as_ref().is_some_and(Editor::any_sel) {
                "trash"
            } else {
                "framedel"
            },
            eased(
                p,
                p.tray.hwnd,
                K_DELETE,
                state(TrayHot::Delete, !can_delete(p)),
            ),
            pal,
            s,
        );
        p.thumb_bmps.borrow_mut().retain_nearby(
            &items,
            &p.thumbs,
            p.scroll,
            lay.view.right - lay.view.left,
        );
        let thumb = |i: usize| {
            p.thumb_bmps.borrow_mut().get(&p.thumbs, i, |pixels| {
                (pixels.len() == (tw_ * th_ * 4) as usize)
                    .then(|| ui::bitmap_from_bgra(ctx, tw_, th_, pixels).ok())
                    .flatten()
            })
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
                p.audio.is_some().then_some(p.sound),
                p.play_hover,
                vis,
                rail_hot(p),
                head,
                sel,
                span.as_ref().map(Span::ranges),
                Some(pal),
                p.diff.then(|| p.store.diffs()),
                &p.loops.marks,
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
        &band_geo(lay.w, s, p.audio.is_some()),
        slide,
        None,
    );
}

/// 選んだ注釈の区間。ストリップのドラッグ中は、離したらなる区間 (Ctrl のトグルなら、なぞった所を足すか外した区間)。
/// 複数を選んで区間が混ざっていれば None (範囲を作ると、選んだ注釈がみなその区間に揃う)。
fn ann_span(p: &VideoPin) -> Option<Span> {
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
fn span_base(p: &VideoPin) -> Option<(usize, usize)> {
    let sel = p.edit.as_ref()?.sels();
    let a = p.ann.try_borrow().ok()?;
    sel.iter()
        .filter_map(|&k| a.spans.get(k).map(Span::hull))
        .reduce(|x, y| (x.0.min(y.0), x.1.max(y.1)))
}

/// Ctrl+クリックでフレーム `i` を足すか: 選んだ注釈のどれかの区間に入っていなければ足す (全部に入っていれば外す)。
/// 注釈を選んでいなければ None。
fn toggle_on(p: &VideoPin, i: usize) -> Option<bool> {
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
fn can_delete(p: &VideoPin) -> bool {
    p.edit.as_ref().is_some_and(Editor::any_sel) || p.tl.sel.is_some()
}

/// フレームの範囲を外す (今のフレームは動かさない)。範囲が無ければ何もせず false。
fn clear_frames(pin: &Rc<RefCell<VideoPin>>) -> bool {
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
fn edge_mark(p: &VideoPin) -> Option<(RECT, bool, usize)> {
    let (a, b) = ann_span(p)?.hull();
    let s = p.s;
    let lay = tray_layout(p);
    let items = p.strip_layout.items(&p.tl, s);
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

fn paint_bar(p: &VideoPin) {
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
                (i == I_OPT && p.pop_open)
                    || (i == I_ZOOM && p.zoom_open)
                    || (i == I_CLOSE && p.confirm.is_some()),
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
fn paint_ann_bar(p: &VideoPin, tool: Tool) {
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

/// 書き出す区間 (トリム・削除の後) の素材の fps と秒。
fn source_info(p: &VideoPin) -> (u32, f64) {
    let base = p.tl.options(None);
    let native = crate::clip::source_fps(&p.store, &base);
    let ts = &p.tl.ts;
    let secs = base
        .range
        .clone()
        .filter(|i| !base.deleted.contains(i))
        .map(|i| {
            let next = ts.get(i + 1).copied().unwrap_or(base.end);
            next.saturating_sub(ts[i]).as_secs_f64()
        })
        .sum();
    (native, secs)
}

/// 形式の fps のセグメント (`b1-d3`)。
fn fps_choices(f: Format) -> &'static [u32] {
    match f {
        Format::Gif => &GIF_FPS,
        Format::Mp4 => &MP4_FPS,
    }
}

/// 形式 `f` で選んでいる fps: 覚えた値 (素材の fps `native` 以下のとき) か、素材の fps 以下でいちばん近い選択肢。
/// どの選択肢も素材より高ければ `None` (間引かない)。
fn chosen_fps(p: &VideoPin, f: Format, native: u32) -> Option<u32> {
    let choices = fps_choices(f);
    Some(p.export_fps[f as usize])
        .filter(|&v| choices.contains(&v) && v <= native)
        .or_else(|| crate::clip::initial_fps(choices, native))
}

/// 固定の鍵を描く: 上限があるか、サイズ上限の欄を入力中 (`b2-d1`。上限が「なし」なら場所だけ残す)。
fn locks_shown(p: &VideoPin) -> bool {
    p.limit_tenths > 0 || matches!(p.field_edit, Some((Field::Limit, ..)))
}

/// 予測の MB の字 (10 進の MB。100 未満は小数 1 桁)。
fn mb_text(bytes: u64) -> String {
    let mb = bytes as f64 / 1e6;
    if mb >= 100.0 {
        format!("{mb:.0}")
    } else {
        format!("{mb:.1}")
    }
}

/// 予測の欄の注意の行 (`b3-d2`・`lg-in5`): 下げ切っても上限を超える見込みで、収まるトリムの秒が分かるとき。
fn pred_msg(p: &VideoPin) -> Option<String> {
    let r = p.pred.filter(|r| r.over)?;
    let secs = r.fit_secs?;
    Some(
        crate::strings()
            .pred_over
            .replace("{n}", &mb_text(r.bytes))
            .replace("{s}", &(secs.floor() as u64).to_string()),
    )
}

/// 書き出しのポップアップ (canvas「書き出しのサイズ指定」) を描く。見出しは「書き出し」(`caption`) と素材の
/// 寸法・fps・長さ (`num`)。行は形式・サイズ上限 (セグメントと欄)・fps (と固定の鍵)・倍率 (セグメントと欄と固定の鍵)・
/// 品質・音量 (スライダーと欄。`volume_row` のときだけ)。下に予測の欄 (寸法・fps・予測サイズ)。
fn paint_pop(p: &VideoPin) {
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
    let msg = pred_msg(p);
    let lay = pop_layout(s, msg.is_some(), volume_row(p));
    let (native, secs) = source_info(p);
    let fmt = p.format as usize;
    let chosen = chosen_fps(p, p.format, native);
    let hover = p.pop_hover;
    let hov = |f: fn(usize) -> PopHot, n: usize| (0..n).find(|&i| hover == Some(f(i)));
    let secs = secs.round() as u64;
    let source = t
        .export_source
        .replace("{w}", &p.w.to_string())
        .replace("{h}", &p.h.to_string())
        .replace("{fps}", &native.to_string())
        .replace("{m}", &(secs / 60).to_string())
        .replace("{ss}", &format!("{:02}", secs % 60));
    let editing = |f: Field| p.field_edit.as_ref().filter(|e| e.0 == f);
    // 欄を入力している間は、その行のセグメントの選択を外す (`b3-d1`)。
    let limit_sel = editing(Field::Limit)
        .is_none()
        .then(|| LIMITS.iter().position(|&v| v == p.limit_tenths))
        .flatten();
    let scale_sel = editing(Field::Scale)
        .is_none()
        .then(|| SCALES.iter().position(|&v| v == p.scale))
        .flatten();
    let choices = fps_choices(p.format);
    let fps_dis: Vec<bool> = choices.iter().map(|&f| f > native).collect();
    let fps_sel = chosen.and_then(|c| choices.iter().position(|&f| f == c));
    let q_sel = QUALITIES.iter().position(|&q| q == p.export_quality[fmt]);
    // 予測の欄: 選んだまま使う値は太字、上限に合わせて下げた値は細字の `text-secondary`、超える見込みと
    // 品質を下げる見込みは `danger` (`b2-d3`)。寸法と fps は計算を待たずに出す (`b4-d2`)。
    let fps_c = chosen.filter(|&f| f < native).unwrap_or(native);
    let (bold, thin) = (Style::BodyStrongTabular, Style::BodyTabular);
    let (scale_p, fps_p) = p.pred.map_or((p.scale, fps_c), |r| (r.scale_pct, r.fps));
    let (w2, h2) = scaled_size(p.w, p.h, scale_p);
    let dims = format!("{w2} × {h2}");
    let fps_v = fps_p.to_string();
    let est = p
        .pred
        .map(|r| t.pred_about.replace("{n}", &mb_text(r.bytes)));
    let col = |adj: bool| {
        if adj {
            (thin, pal.text_secondary)
        } else {
            (bold, pal.text_primary)
        }
    };
    let (dims_st, dims_ink) = col(scale_p < p.scale);
    let (fps_st, fps_ink) = col(fps_p < fps_c);
    let (est_st, est_ink) = match p.pred {
        None => (thin, pal.text_secondary),
        Some(r) if r.over || r.lowered => (bold, pal.danger),
        Some(_) => (bold, pal.text_primary),
    };
    let limit_labels: Vec<String> = LIMITS
        .iter()
        .map(|&v| match v {
            0 => t.export_limit_off.to_string(),
            v => (v / 10).to_string(),
        })
        .collect();
    let num_labels = |v: &[u32]| v.iter().map(|v| v.to_string()).collect::<Vec<_>>();
    p.pop.paint(pal, |ctx| {
        let pad = px(16.0, s) as f32;
        let y = px(14.0, s) as f32;
        let title = ui::text(t.export_size, Style::Caption, s);
        draw_text(ctx, &title, pad, y, pal.text_secondary);
        let v = ui::text(&source, Style::Num, s);
        draw_text(ctx, &v, lay.w as f32 - pad - v.w, y, pal.text_secondary);
        let names = [
            t.export_format,
            t.export_limit,
            t.export_fps,
            t.export_scale,
            t.export_quality,
        ];
        let volume = lay.volume.iter().map(|(r, _)| (r, t.export_volume));
        for (r, name) in lay.seg.iter().zip(names).chain(volume) {
            let row = ui::text(name, Style::Body, s);
            let cy = r.top as f32 + (((r.bottom - r.top) as f32 - row.h) / 2.0).round();
            draw_text(ctx, &row, pad, cy, pal.text_primary);
        }
        let seg = |i: usize, labels: &[String], sel, hot, dis: &[bool]| {
            widgets::draw_seg_dis(
                ctx,
                rf(lay.seg[i]),
                labels,
                sel,
                hot,
                dis,
                Style::Body,
                pal,
                s,
            )
        };
        let field = |r: RECT, f: Field, value: String, unit: &str, off: bool, hot: PopHot| {
            let (v, edit) = match editing(f) {
                Some((_, buf, all)) => (buf.clone(), Some(*all)),
                None => (value, None),
            };
            let hot = if hover == Some(hot) { 1.0 } else { 0.0 };
            widgets::unit_field(ctx, rf(r), &v, unit, off, edit, hot, pal, s);
        };
        let formats = ["GIF".to_string(), "mp4".to_string()];
        seg(0, &formats, Some(fmt), hov(PopHot::Format, 2), &[]);
        seg(1, &limit_labels, limit_sel, hov(PopHot::Limit, 4), &[]);
        // 上限なしは「—」を `text-secondary` で、単位を付けずに出す (`b1-d2`)。
        let limit_on = p.limit_tenths > 0 || editing(Field::Limit).is_some();
        let (lv, lu) = if limit_on {
            (tenths_text(p.limit_tenths), "MB")
        } else {
            ("—".to_string(), "")
        };
        field(
            lay.limit_field,
            Field::Limit,
            lv,
            lu,
            !limit_on,
            PopHot::LimitField,
        );
        ui::fill_rect(ctx, rf(lay.rule), pal.separator);
        seg(
            2,
            &num_labels(choices),
            fps_sel,
            hov(PopHot::Fps, choices.len()),
            &fps_dis,
        );
        seg(
            3,
            &num_labels(&SCALES),
            scale_sel,
            hov(PopHot::Scale, 4),
            &[],
        );
        field(
            lay.scale_field,
            Field::Scale,
            p.scale.to_string(),
            "%",
            false,
            PopHot::ScaleField,
        );
        let qualities: Vec<String> = t.export_qualities.iter().map(|q| q.to_string()).collect();
        seg(4, &qualities, q_sel, hov(PopHot::Quality, 3), &[]);
        if let Some((sr, fr)) = lay.volume {
            let t = p.export_volume as f32 / 100.0;
            widgets::draw_slider(ctx, rf(sr), t, false, None, pal, s);
            let value = p.export_volume.to_string();
            field(fr, Field::Volume, value, "%", false, PopHot::VolumeField);
        }
        if locks_shown(p) {
            for (r, me, other, hot) in [
                (lay.fps_lock, Lock::Fps, Lock::Scale, PopHot::FpsLock),
                (lay.scale_lock, Lock::Scale, Lock::Fps, PopHot::ScaleLock),
            ] {
                let (on, dis) = (p.export_lock == me, p.export_lock == other);
                let look = BtnState::of((on, dis, false), hover == Some(hot) && !dis, false);
                let icon = if on { "lock" } else { "unlock" };
                widgets::small_icon_button(ctx, r.left as f32, r.top as f32, icon, look, pal, s);
            }
        }
        let busy = est.as_deref().unwrap_or(t.pred_busy);
        let cols = [
            (t.pred_heads[0], dims.as_str(), dims_st, dims_ink),
            (t.pred_heads[1], fps_v.as_str(), fps_st, fps_ink),
            (t.pred_heads[2], busy, est_st, est_ink),
        ];
        let msg = msg.as_deref().map(|m| (m, pal.danger));
        widgets::pred_box(ctx, rf(lay.pred), &cols, msg, pal, s);
    });
}

/// 矩形を「左,上 幅x高さ」で (ログ用)。
fn rect_log(r: RECT) -> String {
    format!(
        "{},{} {}x{}",
        r.left,
        r.top,
        r.right - r.left,
        r.bottom - r.top
    )
}

/// ポップアップを開く / 閉じる。開け閉めのどちらでも一覧は閉じる。開いたら予測を計算し直す。
fn set_pop(p: &mut VideoPin, open: bool) {
    end_field_edit(p, true);
    p.confirm = None;
    p.pop_open = open;
    p.pop_drag = false;
    p.zoom_open = false;
    p.group_open = false;
    let lock_tip_shown = matches!(p.pop_hover, Some(PopHot::FpsLock | PopHot::ScaleLock));
    p.pop_hover = None;
    p.list_hover = None;
    p.list.hide();
    if lock_tip_shown {
        p.tip.hide();
    }
    if !open {
        stop_pred(p);
        p.pop.hide();
        eprintln!("gifpin: export popup closed");
        return;
    }
    export_changed(p);
    let (r, b) = (p.pop_rect, p.bar_rect);
    let lay = pop_layout(p.s, false, volume_row(p));
    let (native, secs) = source_info(p);
    eprintln!(
        "gifpin: export popup {}x{} at bar+({}, {}), bar {}x{}, rows [{}], limit field {}, scale field {}, volume {}, locks {} / {}, rule {}, pred {}; source {}x{} {native} fps {secs:.2} s, format {:?}, fps {:?}, scale {}%, limit {} MB, quality {:?}, lock {:?}",
        r.right - r.left,
        r.bottom - r.top,
        r.left - b.left,
        r.top - b.top,
        b.right - b.left,
        b.bottom - b.top,
        lay.seg.map(rect_log).join("; "),
        rect_log(lay.limit_field),
        rect_log(lay.scale_field),
        lay.volume.map_or("none".into(), |(a, b)| format!(
            "{} / {}",
            rect_log(a),
            rect_log(b)
        )),
        rect_log(lay.fps_lock),
        rect_log(lay.scale_lock),
        rect_log(lay.rule),
        rect_log(lay.pred),
        p.w,
        p.h,
        p.format,
        chosen_fps(p, p.format, native),
        p.scale,
        tenths_text(p.limit_tenths),
        p.export_quality[p.format as usize],
        p.export_lock
    );
}

/// 形式のセグメントで形式を選んだ: 描き直し、次の動画ピンのために設定へ残す。
fn choose_format(p: &mut VideoPin, f: Format) {
    end_field_edit(p, true);
    if std::mem::replace(&mut p.format, f) != f {
        eprintln!("gifpin: export format {f:?}");
    }
    // 覚えるのは録画のピンで選んだときだけ。開いたファイルのピンは元の形式で始まるので、録画の既定を変えない。
    if p.home.captured {
        crate::update_settings(|s| s.gif_export_format = f.ext().into());
    }
    export_changed(p);
}

/// ポップアップの部品 `pt` (ポップアップの左上から)。
fn pop_hit(p: &VideoPin, pt: POINT) -> Option<PopHot> {
    let s = p.s;
    let lay = pop_layout(s, pred_msg(p).is_some(), volume_row(p));
    let seg = |i: usize, n: usize| widgets::seg_hit_in(rf(lay.seg[i]), n, pt.x, pt.y, s);
    let n_fps = fps_choices(p.format).len();
    let locks = locks_shown(p);
    seg(0, 2)
        .map(PopHot::Format)
        .or_else(|| seg(1, 4).map(PopHot::Limit))
        .or_else(|| contains(&lay.limit_field, pt).then_some(PopHot::LimitField))
        .or_else(|| seg(2, n_fps).map(PopHot::Fps))
        .or_else(|| (locks && contains(&lay.fps_lock, pt)).then_some(PopHot::FpsLock))
        .or_else(|| seg(3, 4).map(PopHot::Scale))
        .or_else(|| contains(&lay.scale_field, pt).then_some(PopHot::ScaleField))
        .or_else(|| (locks && contains(&lay.scale_lock, pt)).then_some(PopHot::ScaleLock))
        .or_else(|| seg(4, 3).map(PopHot::Quality))
        .or_else(|| {
            let (sr, fr) = lay.volume?;
            contains(&sr, pt)
                .then_some(PopHot::Volume)
                .or_else(|| contains(&fr, pt).then_some(PopHot::VolumeField))
        })
}

/// ポップアップの部品を押した。欄なら入力を始め、ほかは入力中の欄を確定してから値を入れる。
fn press_pop(p: &mut VideoPin, hot: PopHot) {
    match hot {
        PopHot::LimitField => return begin_field_edit(p, Field::Limit),
        PopHot::ScaleField => return begin_field_edit(p, Field::Scale),
        PopHot::VolumeField => return begin_field_edit(p, Field::Volume),
        _ => end_field_edit(p, true),
    }
    let f = p.format;
    match hot {
        PopHot::Format(i) => choose_format(p, [Format::Gif, Format::Mp4][i]),
        PopHot::Limit(i) => set_limit(p, LIMITS[i]),
        PopHot::Scale(i) => set_export_scale(p, SCALES[i]),
        PopHot::Fps(i) => {
            let v = fps_choices(f)[i];
            // 素材の fps より高い値は押せない (`b1-d3`)。
            if v > source_info(p).0 {
                return;
            }
            p.export_fps[f as usize] = v;
            crate::update_settings(|s| match f {
                Format::Gif => s.export_gif_fps = v,
                Format::Mp4 => s.export_mp4_fps = v,
            });
            eprintln!("gifpin: export fps {v} ({f:?})");
            export_changed(p);
        }
        PopHot::Quality(i) => {
            let q = QUALITIES[i];
            p.export_quality[f as usize] = q;
            crate::update_settings(|s| match f {
                Format::Gif => s.export_gif_quality = q,
                Format::Mp4 => s.export_mp4_quality = q,
            });
            eprintln!("gifpin: export quality {q:?} ({f:?})");
            export_changed(p);
        }
        PopHot::FpsLock | PopHot::ScaleLock => {
            let (me, other) = if hot == PopHot::FpsLock {
                (Lock::Fps, Lock::Scale)
            } else {
                (Lock::Scale, Lock::Fps)
            };
            // 固定は fps と倍率のどちらか 1 つまで (`b2-d1`)。
            if !locks_shown(p) || p.export_lock == other {
                return;
            }
            let v = if p.export_lock == me { Lock::None } else { me };
            p.export_lock = v;
            crate::update_settings(|s| s.export_lock = v);
            eprintln!("gifpin: export lock {v:?}");
            export_changed(p);
        }
        // 音量のスライダーはドラッグで動かす (`pop_msg`)。
        PopHot::LimitField | PopHot::ScaleField | PopHot::Volume | PopHot::VolumeField => {}
    }
}

/// 固定の鍵のホバーが変わった (`prev` から): 鍵の上ならツールチップ (読み上げ名と同じ) を出し、離れたら消す。
fn lock_tip(p: &mut VideoPin, prev: Option<PopHot>) {
    let t = crate::strings();
    let lay = pop_layout(p.s, pred_msg(p).is_some(), volume_row(p));
    let (name, r) = match p.pop_hover {
        Some(PopHot::FpsLock) => (t.export_lock_fps, lay.fps_lock),
        Some(PopHot::ScaleLock) => (t.export_lock_scale, lay.scale_lock),
        _ => {
            if matches!(prev, Some(PopHot::FpsLock | PopHot::ScaleLock)) {
                p.tip.hide();
            }
            return;
        }
    };
    let s = p.s;
    let at = POINT {
        x: p.pop_rect.left + r.left,
        y: p.pop_rect.top + r.top,
    };
    let target = ui::rect_at(at, r.right - r.left, r.bottom - r.top);
    let work = work_area(p.pop_rect);
    Tooltip::new(name, "", s).show(&mut p.tip, target, work, ui::palette(), s);
}

/// 注釈の色・線幅・文字の大きさのポップアップを開く (`Some`) / 閉じる。
fn set_ann_pop(p: &mut VideoPin, c: Option<Choice>) {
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

/// ボタン `key` の途中の見た目。遷移が残っていれば `hwnd` にコマのタイマーを張る。
fn eased(p: &VideoPin, hwnd: HWND, key: usize, target: BtnState) -> Look {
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
fn show_tray_tip(pin: &Rc<RefCell<VideoPin>>) {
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
        Some(TrayHot::Loop) => match loop_state(&p) {
            LoopBtn::Nothing => {
                let target = offset(lay.loops, p.tray_rect.left, p.tray_rect.top);
                let work = work_area(p.tray_rect);
                show_two_line_tip(&mut p.tip, t.loop_marks_none, target, work, pal, s);
                return;
            }
            LoopBtn::Preparing(_) => (Tooltip::new(t.loop_marks_finding, "", s), lay.loops),
            LoopBtn::Off | LoopBtn::Found => (Tooltip::new(t.loop_marks, "", s), lay.loops),
        },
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
fn update(pin: &Rc<RefCell<VideoPin>>) {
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
            let items = p.strip_layout.items(&p.tl, p.s);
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

fn set_playing(pin: &Rc<RefCell<VideoPin>>, on: bool) {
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
    sync_audio(&mut p);
    eprintln!("gifpin: play {on} at frame {}", p.tl.cur + 1);
}

/// 音を映像の再生に合わせる: 再生中で音を鳴らすなら、今の位置 (`playing` の時刻と使い残し) から鳴らす。ほかは止める。
/// 再生を始めた・止めた・一周して戻った・音を切り替えた・再生中に位置や区間が変わったときに呼ぶ。
/// フレームを貼り付けたピン (録画とフレームの数が違う) は、映像と音の時刻が合わないので鳴らさない (mp4 にも載せない)。
fn sync_audio(p: &mut VideoPin) {
    p.heard = Some((p.tl.cur, p.tl.trim, p.tl.deleted.len()));
    let live = p.audio.clone().filter(|a| a.frames == p.tl.len());
    match (p.playing, live) {
        (Some((last, carry)), Some(a)) if p.sound => {
            let spans = p.tl.audio_spans();
            let cut = Arc::new(crate::audio::Cut::new(&spans));
            let from = cut.pos_of(p.tl.ts[p.tl.cur] + carry);
            let volume = p.volume.clone();
            p.player
                .get_or_insert_with(|| crate::audio_out::Player::new(volume))
                .play(a, cut, from, last);
        }
        _ => {
            if let Some(pl) = &p.player {
                pl.stop();
            }
        }
    }
}

fn play_tick(pin: &Rc<RefCell<VideoPin>>) {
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
        let before = (p.tl.cur, p.tl.trim, p.tl.deleted.len());
        let (cur, left, restart_audio) = p.tl.advance(p.tl.cur, d);
        p.tl.cur = cur;
        p.playing = Some((now, left));
        // 一周して戻った (`advance` は戻る所で使い残しを捨てる) か、刻みの間に位置や区間が変わった: 音を合わせ直す。
        if restart_audio || p.heard != Some(before) {
            sync_audio(&mut p);
        } else {
            p.heard = Some((cur, p.tl.trim, p.tl.deleted.len()));
        }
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
fn show_bar(pin: &Rc<RefCell<VideoPin>>) {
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
fn bar_tick(pin: &Rc<RefCell<VideoPin>>) {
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
    // 確認を開いている間は、取り消すまでツールバーと確認を残す (Esc で開いたときはカーソルが遠くにある)。
    let keep = p.drag.is_some()
        || p.modal
        || p.confirm.is_some()
        || p.edit.is_some()
        || p.bar_pressed.is_some()
        || [pin_window_rect(p.img, p.s), p.bar_rect]
            .iter()
            .any(|r| contains(r, pt))
        || (p.timeline && contains(&p.tray_rect, pt))
        || ((p.pop_open || p.ann_pop.is_some()) && contains(&p.pop_rect, pt))
        // 一覧はツールバーとの間の隙間も含める (隙間で消えると、一覧へ動かす途中で閉じる)。
        || ((p.zoom_open || p.group_open)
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

fn set_topmost(pin: &Rc<RefCell<VideoPin>>, on: bool) {
    let mut p = pin.borrow_mut();
    p.topmost = on;
    crate::pin::moving_z(|| ui::set_topmost(p.hwnd, on));
    // トレイ・ツールバー・ツールチップも一緒に下ろす (残すと画像から離れて浮く)。
    for h in [&p.tray, &p.bar, &p.tip, &p.pop, &p.list, &p.vol] {
        h.set_topmost(on);
    }
    eprintln!("gifpin: topmost {on}");
}

/// 閉じるのボタン・Esc: 束のピンなら、閉じるのボタンの下に「このピンだけ閉じる / 束ごと閉じる」の一覧を出す
/// (静止画ピンと同じ)。束でなければ閉じる。ツールバーを出せないときも閉じる。
/// 長い未保存の録画 (`wants_confirm`) は、閉じる代わりに確認を出す (開いていればもう一度押すと取り消す)。
fn close(pin: &Rc<RefCell<VideoPin>>) {
    let hwnd = pin.borrow().hwnd;
    if !in_pack(hwnd) && wants_confirm(&pin.borrow()) {
        if pin.borrow().confirm.is_some() {
            cancel_confirm(pin);
        } else {
            open_confirm(pin);
        }
        return;
    }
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

/// 未保存の確認を閉じるのボタンの下に出す (ツールバーも出す)。初めのフォーカスは「保存」。
fn open_confirm(pin: &Rc<RefCell<VideoPin>>) {
    let hwnd = pin.borrow().hwnd;
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
    }
    if pin.borrow().edit.is_some() {
        leave_edit(pin);
    }
    show_bar(pin);
    {
        let mut p = pin.borrow_mut();
        if p.pop_open {
            set_pop(&mut p, false);
        }
        set_zoom_list(&mut p, false);
        set_group_list(&mut p, false);
        p.confirm = Some(Confirm::default());
        place_confirm(&mut p);
        paint_confirm(&p);
        paint_bar(&p);
        eprintln!(
            "gifpin: confirm close {:.1} s at ({}, {}) {}x{}",
            p.tl.total().as_secs_f64(),
            p.pop_rect.left,
            p.pop_rect.top,
            p.pop_rect.right - p.pop_rect.left,
            p.pop_rect.bottom - p.pop_rect.top
        );
    }
    // Enter・Esc を受けるため前面を取る (Alt+F4 以外の経路、タスクバーから閉じたときは前面にいない)。
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
}

/// 確認を取り消す (Esc・外のクリック・ほかのボタン)。開いていなければ何もしない。
fn cancel_confirm(pin: &Rc<RefCell<VideoPin>>) {
    let Ok(mut p) = pin.try_borrow_mut() else {
        return;
    };
    if p.confirm.take().is_some() {
        p.pop.hide();
        paint_bar(&p);
        eprintln!("gifpin: confirm cancelled");
    }
}

/// 確認をツールバーの下 4 に、右端を閉じるのボタンの右端に揃えて出す (下に入らなければ上 4)。
fn place_confirm(p: &mut VideoPin) {
    let lay = confirm_layout(p.tl.total(), p.s);
    let (tb, _) = toolbar_layout(&items(p), p.s);
    let (x, w) = tb[I_CLOSE + lead_off(p)];
    let right = p.bar_rect.left + x + w;
    p.pop_rect = place_popup(
        right - lay.w,
        p.bar_rect,
        lay.w,
        lay.h,
        work_area(p.img),
        p.s,
    );
    let r = p.pop_rect;
    p.pop.show_at(r);
}

fn paint_confirm(p: &VideoPin) {
    let Some(c) = p.confirm else { return };
    let pal = ui::palette();
    let t = crate::strings();
    let s = p.s;
    let lay = confirm_layout(p.tl.total(), s);
    p.pop.paint(pal, |ctx| {
        let pad = px(16.0, s) as f32;
        let title = ui::text(t.confirm_title, Style::BodyStrong, s);
        draw_text(ctx, &title, pad, px(14.0, s) as f32, pal.text_primary);
        draw_text(ctx, &lay.desc, pad, lay.desc_top as f32, pal.text_secondary);
        for (i, (r, label)) in lay.btns.iter().zip([t.save, t.confirm_discard]).enumerate() {
            let hot = if c.hover == Some(i) { 1.0 } else { 0.0 };
            widgets::text_button(ctx, rf(*r), label, hot, pal, s);
            if c.focus == i {
                widgets::focus_ring(ctx, rf(*r), px(4.0, s) as f32, pal, s);
            }
        }
    });
}

/// 確認のボタンを押した: 0 は保存してピンを残す、1 は保存せずに閉じる。
fn confirm_choose(pin: &Rc<RefCell<VideoPin>>, i: usize) {
    cancel_confirm(pin);
    if i == 0 {
        eprintln!("gifpin: confirm save");
        save(pin);
    } else {
        eprintln!("gifpin: confirm discard");
        let hwnd = pin.borrow().hwnd;
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// 確認を開いている間のキー: Esc で取り消し、Enter・Space でフォーカスのボタン、Tab・← → でフォーカスを移す。
/// ほかのキーは捨てる (確認の裏でピンを操作しない)。
fn confirm_key(pin: &Rc<RefCell<VideoPin>>, vk: u16, repeat: bool) {
    let ctrl_w = vk == 0x57 && unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    // Ctrl+W は閉じるのボタンと同じく、開いている確認を取り消す。
    if vk == VK_ESCAPE.0 || ctrl_w {
        if !repeat {
            cancel_confirm(pin);
        }
    } else if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
        let focus = pin.borrow().confirm.map_or(0, |c| c.focus);
        if !repeat {
            confirm_choose(pin, focus);
        }
    } else if [VK_TAB, VK_LEFT, VK_RIGHT].iter().any(|k| k.0 == vk) {
        let mut p = pin.borrow_mut();
        if let Some(c) = p.confirm.as_mut() {
            c.focus = 1 - c.focus;
        }
        paint_confirm(&p);
    }
}

/// 確認のポップアップの上のマウス: ボタンのホバーを追い、離したボタンを押す。
fn confirm_msg(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, msg: u32, pt: POINT) {
    let hit = |p: &VideoPin| {
        confirm_layout(p.tl.total(), p.s)
            .btns
            .iter()
            .position(|r| contains(r, pt))
    };
    match msg {
        WM_MOUSEMOVE => {
            track_leave(hwnd);
            let mut p = pin.borrow_mut();
            let h = hit(&p);
            if let Some(c) = p.confirm.as_mut()
                && std::mem::replace(&mut c.hover, h) != h
            {
                paint_confirm(&p);
            }
        }
        WM_MOUSELEAVE => {
            let mut p = pin.borrow_mut();
            if let Some(c) = p.confirm.as_mut()
                && c.hover.take().is_some()
            {
                paint_confirm(&p);
            }
        }
        WM_LBUTTONUP => {
            let h = hit(&pin.borrow());
            if let Some(i) = h {
                confirm_choose(pin, i);
            }
        }
        _ => {}
    }
}

/// 束 (簡易の束も) では押せないボタン (`ITEMS` の添字): 注釈・元の位置に戻す (静止画ピンの `solo_only` と同じ)。
fn solo_only(i: usize) -> bool {
    matches!(i, I_ANNOTATE | I_RESTORE)
}

fn bar_action(pin: &Rc<RefCell<VideoPin>>, i: usize) {
    let off = lead_off(&pin.borrow());
    if i.checked_sub(off) != Some(I_CLOSE) || pin.borrow().edit.is_some() {
        cancel_confirm(pin);
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuAction {
    Copy,
    CopyFrame,
    Save,
    Topmost,
    Minimize,
    Close,
    CopyFrames,
    PasteBefore,
    PasteAfter,
    DeleteFrames,
}

/// 右クリックのメニューの行 (`None` は区切り)。
/// コピー・今のフレームをコピー・保存 / 最前面 / 最小化・閉じる。書き出し中はコピーと保存を押せない (ツールバーと同じ)。
fn menu_rows(busy: bool, topmost: bool) -> Vec<Option<traymenu::Row>> {
    let t = crate::strings();
    use MenuAction::*;
    let row = |action, icon, name, key, check, enabled| {
        Some(traymenu::Row {
            action: traymenu::PopupAction::Video(action),
            name,
            key,
            check,
            enabled,
            icon,
        })
    };
    vec![
        row(Copy, "copy", t.copy, "Ctrl+C", None, !busy),
        row(CopyFrame, "image", t.copy_frame, "Ctrl+Shift+C", None, true),
        row(Save, "save", t.save, "Ctrl+S", None, !busy),
        None,
        row(Topmost, "topmost", t.topmost, "", Some(topmost), true),
        None,
        row(Minimize, "minimize", t.minimize, "", None, true),
        row(Close, "close", t.close, "", None, true),
    ]
}

fn open_menu(pin: &Rc<RefCell<VideoPin>>) {
    cancel_confirm(pin);
    // 借りたまま開かない (前面を取ると、このピンの窓へメッセージが戻る)。
    let (hwnd, busy, topmost) = {
        let p = pin.borrow();
        (p.hwnd, p.busy_look || p.modal, p.topmost)
    };
    traymenu::popup(cursor(), menu_rows(busy, topmost), hwnd);
}

/// メニューの行を実行する (メニューはもう閉じている)。
pub(super) fn menu_action(hwnd: HWND, action: MenuAction) {
    let Some(pin) = find(hwnd) else { return };
    match action {
        MenuAction::Copy => {
            eprintln!("gifpin: menu copy");
            copy(&pin);
        }
        MenuAction::CopyFrame => {
            eprintln!("gifpin: menu copy frame");
            copy_frame(&pin);
        }
        MenuAction::Save => {
            eprintln!("gifpin: menu save");
            save(&pin);
        }
        MenuAction::Topmost => {
            let on = !pin.borrow().topmost;
            eprintln!("gifpin: menu topmost {on}");
            set_topmost(&pin, on);
        }
        MenuAction::Minimize => {
            // タスクバーからの最小化と同じ経路 (`WM_SIZE` → `set_minimized`): HUD を消し、束のほかのピンも合わせる。
            eprintln!("gifpin: menu minimize");
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
        }
        MenuAction::Close => {
            eprintln!("gifpin: menu close");
            close(&pin);
        }
        MenuAction::CopyFrames => {
            copy_frames(&pin);
        }
        MenuAction::PasteBefore => insert_frames(&pin, false),
        MenuAction::PasteAfter => insert_frames(&pin, true),
        MenuAction::DeleteFrames => delete(&pin),
    }
}

fn show_bar_tip(pin: &Rc<RefCell<VideoPin>>) {
    let pal: &Palette = ui::palette();
    let mut p = pin.borrow_mut();
    let Some(i) = p.bar_hover.filter(|_| {
        p.bar_pressed.is_none()
            && p.ann_pop.is_none()
            && !p.pop_open
            && !p.zoom_open
            && !p.group_open
            && p.confirm.is_none()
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
fn delete_key(pin: &Rc<RefCell<VideoPin>>) {
    let annot = pin.borrow().edit.as_ref().is_some_and(Editor::any_sel);
    if annot {
        annot_edit::delete_selected(&(pin.clone() as HostRef));
    } else {
        delete(pin);
    }
}

fn delete(pin: &Rc<RefCell<VideoPin>>) {
    set_playing(pin, false);
    let done = {
        let mut p = pin.borrow_mut();
        let done = p.tl.delete();
        if done {
            p.strip_layout.invalidate();
            p.ann.get_mut().hist.frames();
            sync_loop(&mut p);
        }
        done
    };
    let p = pin.borrow();
    eprintln!(
        "gifpin: delete {done}: {} deleted, export {} frames, {:.3} s",
        p.tl.deleted.len(),
        p.tl.export_span().0,
        p.tl.export_span().1.as_secs_f64()
    );
    drop(p);
    // 今のフレームが変わらなくても、ストリップの並びが変わる。
    pin.borrow_mut().shown = usize::MAX;
    update(pin);
}

enum ExportTarget {
    Copy(ReservedFile),
    Save(ReservedFile),
    SaveAs(PathBuf),
}

enum ExportData {
    Gif(Vec<u8>),
    Mp4(crate::mp4::CompletedMp4),
}

impl ExportData {
    fn write_to(&self, dest: &mut std::fs::File) -> std::io::Result<()> {
        use std::io::Write;
        match self {
            Self::Gif(bytes) => dest.write_all(bytes),
            Self::Mp4(mp4) => mp4.write_to(dest),
        }
    }
}

struct Delivered {
    temp: Option<ReservedFile>,
    gif: Option<Vec<u8>>,
    size: u64,
}

impl ExportTarget {
    fn path(&self) -> &std::path::Path {
        match self {
            Self::Copy(f) | Self::Save(f) => f.path(),
            Self::SaveAs(path) => path,
        }
    }

    fn write(self, data: ExportData) -> std::io::Result<Delivered> {
        let temp = match self {
            Self::Copy(mut file) => {
                file.write_with(|f| data.write_to(f))?;
                Some(file)
            }
            Self::Save(mut file) => {
                file.write_with(|f| data.write_to(f))?;
                file.keep();
                None
            }
            Self::SaveAs(path) => {
                crate::export::replace_after_write(&path, |f| data.write_to(f))?;
                None
            }
        };
        let (size, gif) = match data {
            ExportData::Gif(bytes) => (bytes.len() as u64, temp.is_some().then_some(bytes)),
            ExportData::Mp4(mp4) => (mp4.len, None),
        };
        Ok(Delivered { temp, gif, size })
    }
}

/// 別スレッドのエンコードの結果。
struct Encoded {
    /// `true` はコピー (一時 .gif か .mp4)、`false` は保存。
    copy: bool,
    path: PathBuf,
    written: std::io::Result<Delivered>,
    /// サイズ上限まで下げ切っても超えた。
    over: bool,
    /// 上限に合わせて下げた fps と倍率と、下げた品質 (品質も下げたときだけ) (下げる段を通ったときだけ)。
    reduced: Option<(u32, u32, Option<Quality>)>,
    /// 書き出したときの上限 (0.1 MB 単位)。
    limit_tenths: u32,
}

struct PendingExport {
    owner: std::rc::Weak<RefCell<VideoPin>>,
    result: mpsc::Receiver<Encoded>,
}
thread_local! {
    static EXPORTS: RefCell<std::collections::HashMap<usize, PendingExport>> = RefCell::default();
}

fn dispatch_export<T>(
    result: Encoded,
    owner: Option<T>,
    pin: impl FnOnce(T, Encoded),
    tray: impl FnOnce(&Encoded),
) {
    if let Some(owner) = owner {
        pin(owner, result);
    } else if result.copy || result.written.is_err() || result.over {
        tray(&result);
    }
}

/// GIF がメモリの上限を超えて作るのをやめた結果か。
fn is_no_memory(written: &std::io::Result<Delivered>) -> bool {
    written
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::OutOfMemory)
}

pub fn on_export_done(id: usize) {
    let Some(job) = EXPORTS.with(|jobs| jobs.borrow_mut().remove(&id)) else {
        return;
    };
    let Ok(result) = job.result.try_recv() else {
        return;
    };
    let owner = job.owner.upgrade().filter(|p| p.borrow().encoding);
    dispatch_export(
        result,
        owner,
        |pin, result| finish_export(&pin, result),
        |result| {
            let t = crate::strings();
            let label = if is_no_memory(&result.written) {
                t.band_gif_no_memory
            } else if result.copy {
                t.copy_failed
            } else if result.written.is_err() {
                t.save_failed
            } else {
                t.export_over_limit
            };
            crate::notify(crate::tray_hwnd(), label);
        },
    );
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

/// 形式 `format` の書き出しの設定 (ポップアップの今の値): 区間・間引き・倍率・注釈と、品質・固定・上限 (バイト)。
/// 書き出し (`start_export`) と予測 (`run_pred`) が同じものを使う。注釈の層は D2D (`ui::gfx()`) で描くので、
/// UI スレッドで呼ぶ。
fn export_plan(p: &VideoPin, format: Format) -> (GifOptions, Quality, Lock, Option<usize>) {
    let mut base = p.tl.options(None);
    // fps は選んだ値。素材の fps 以上なら間引かない。
    let native = crate::clip::source_fps(&p.store, &base);
    base.decimate_fps = chosen_fps(p, format, native).filter(|&f| f < native);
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
    // 上限は 10 進の MB (trim-shot のサイズ指定と同じ)。0.1 MB は 100,000 バイト。
    let limit = (p.limit_tenths > 0).then(|| p.limit_tenths as usize * 100_000);
    (
        opts,
        p.export_quality[format as usize],
        p.export_lock,
        limit,
    )
}

/// mp4 に載せる音: 書き出すフレームの時間の区間をつなぐ (削除した時間の音は切る)。`start` は書き出す区間の頭。
/// 貼り付けのあるピンは、映像と音の時刻が合わないので載せない。書き出しの音量が 0 % なら音のトラックを書かない
/// (再生の音量とミュートは見ない)。`log` なら載せない理由をログに出す。
fn export_audio(
    p: &VideoPin,
    format: Format,
    start: usize,
    log: bool,
) -> Option<(Arc<crate::audio::Audio>, crate::audio::Cut, Duration)> {
    match (&p.audio, format) {
        (Some(_), Format::Mp4) if p.export_volume == 0 => {
            if log {
                eprintln!("gifpin: mp4 without audio: export volume 0%");
            }
            None
        }
        (Some(a), Format::Mp4) if a.frames != p.tl.len() => {
            if log {
                eprintln!(
                    "gifpin: mp4 without audio: frames pasted ({} recorded, {} now)",
                    a.frames,
                    p.tl.len()
                );
            }
            None
        }
        (Some(a), Format::Mp4) => Some((
            a.clone(),
            crate::audio::Cut::new(&p.tl.audio_spans()),
            p.tl.ts[start],
        )),
        _ => None,
    }
}

/// `PRED_DELAY_MS` が過ぎた: 今の設定の予測を裏のスレッドで計算し、`pred_slot` に入れて `WM_PRED` を投函する。
/// 設定が変わったら (`pred_gen` が進んだら) 試しエンコードの間でやめる。
fn run_pred(p: &VideoPin) {
    unsafe {
        let _ = KillTimer(Some(p.hwnd), TIMER_PRED);
    }
    if !p.pop_open {
        return;
    }
    let format = p.format;
    let (opts, quality, lock, limit) = export_plan(p, format);
    let audio = export_audio(p, format, opts.range.start, false).is_some();
    let store = p.store.clone();
    let (gens, slot) = (p.pred_gen.clone(), p.pred_slot.clone());
    let mp4_samples = p.mp4_samples.clone();
    let gen_now = gens.load(Ordering::Acquire);
    let hwnd = p.hwnd.0 as isize;
    std::thread::spawn(move || {
        let started = Instant::now();
        let stop = || gens.load(Ordering::Acquire) != gen_now;
        let out =
            match format {
                Format::Gif => crate::clip::predict_gif(&store, opts, quality, lock, limit, &stop)
                    .map(|r| PredOut {
                        bytes: r.bytes,
                        fps: r.fps,
                        scale_pct: r.scale_pct,
                        lowered: r.quality != quality,
                        over: r.over,
                        fit_secs: r.fit_secs,
                    }),
                Format::Mp4 => crate::mp4::predict_mp4(
                    &store,
                    &mp4_samples,
                    opts,
                    quality,
                    lock,
                    limit,
                    audio,
                    &stop,
                )
                .map(|r| PredOut {
                    bytes: r.bytes,
                    fps: r.fps,
                    scale_pct: r.scale_pct,
                    lowered: r.quality != crate::mp4::quality_value(quality),
                    over: r.over,
                    fit_secs: r.fit_secs,
                }),
            };
        let Some(out) = out else {
            return;
        };
        eprintln!(
            "gifpin: predicted {format:?} quality {quality:?} lock {lock:?} limit {limit:?}: {} bytes, fps {}, scale {}%, lowered {}, over {}, fit {:?} s in {:.0} ms",
            out.bytes,
            out.fps,
            out.scale_pct,
            out.lowered,
            out.over,
            out.fit_secs,
            started.elapsed().as_secs_f64() * 1000.0
        );
        if let Ok(mut s) = slot.lock() {
            *s = Some((gen_now, out));
        }
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_PRED, WPARAM(0), LPARAM(0));
        }
    });
}

/// ループの印を今の状態に合わせる: オフなら捨て、録画の絵の列が古ければ裏で作り直し、あれば判定し直す。
/// オンオフ・始めの括弧・覚えた終わり・削除・貼り付け・元に戻す・やり直すの後に呼ぶ (描き直しは呼び手)。
fn sync_loop(p: &mut VideoPin) {
    if p.tl.loop_end.is_none() {
        stop_loop(p);
        return;
    }
    if let Some(g) = p
        .loops
        .gray
        .as_ref()
        .filter(|g| Arc::ptr_eq(&g.store, &p.store))
    {
        p.loops.marks = loopmark::marks(g, &p.tl);
        return;
    }
    let same = |s: &Arc<FrameStore>| Arc::ptr_eq(s, &p.store);
    if p.loops.job.as_ref().is_some_and(same) {
        return;
    }
    stop_loop(p);
    let l = &mut p.loops;
    l.job = Some(p.store.clone());
    l.done.store(0, Ordering::Release);
    let (gens, slot, done) = (l.generation.clone(), l.slot.clone(), l.done.clone());
    let mine = gens.load(Ordering::Acquire);
    let (store, size) = (p.store.clone(), (p.w as usize, p.h as usize));
    let hwnd = p.hwnd.0 as isize;
    std::thread::spawn(move || {
        let started = Instant::now();
        let post = || unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_LOOP, WPARAM(0), LPARAM(0));
        };
        let told = std::cell::Cell::new(started);
        let gray = loopmark::Gray::build(
            store,
            size,
            || gens.load(Ordering::Acquire) != mine,
            |f| {
                // 進みの線は 50 ms ごと (毎フレーム投函すると、再生の刻みの WM_TIMER が出ない)。
                if told.get().elapsed() >= Duration::from_millis(50) {
                    told.set(Instant::now());
                    done.store((f * 1000.0) as u32, Ordering::Release);
                    post();
                }
            },
        );
        let Some(gray) = gray else { return };
        eprintln!(
            "gifpin: loop marks ready, {} frames in {:.0} ms",
            gray.store.len(),
            started.elapsed().as_secs_f64() * 1000.0
        );
        if let Ok(mut s) = slot.lock()
            && gens.load(Ordering::Acquire) == mine
        {
            *s = Some((mine, gray));
        }
        post();
    });
}

/// 準備をやめて、印と絵の列を捨てる。
fn stop_loop(p: &mut VideoPin) {
    let l = &mut p.loops;
    l.generation.fetch_add(1, Ordering::AcqRel);
    if let Ok(mut s) = l.slot.lock() {
        *s = None;
    }
    l.gray = None;
    l.job = None;
    l.marks = Vec::new();
}

/// `WM_LOOP`: 準備が済んでいれば印を出す。途中ならボタンの進みの線だけ描く。
fn loop_ready(pin: &Rc<RefCell<VideoPin>>) {
    let ready = {
        let mut p = pin.borrow_mut();
        let got = p.loops.slot.lock().ok().and_then(|mut s| s.take());
        let now = p.loops.generation.load(Ordering::Acquire);
        let ready = got.filter(|(g, _)| *g == now);
        if let Some((_, gray)) = ready {
            p.loops.job = None;
            p.loops.gray = Some(gray);
            sync_loop(&mut p);
            eprintln!("gifpin: loop marks {:?}", p.loops.marks);
            true
        } else {
            false
        }
    };
    if !ready {
        paint_tray(&pin.borrow());
        return;
    }
    paint_all(pin);
    // 「探しています」を出したままにしない。
    let p = pin.borrow();
    let tip = p.tray_hover == Some(TrayHot::Loop) && p.tip.visible();
    drop(p);
    if tip {
        show_tray_tip(pin);
    }
}

fn loop_state(p: &VideoPin) -> LoopBtn {
    if p.tl.loop_end.is_none() {
        LoopBtn::Off
    } else if p.loops.gray.is_none() {
        LoopBtn::Preparing(p.loops.done.load(Ordering::Acquire) as f32 / 1000.0)
    } else if p.loops.marks.is_empty() {
        LoopBtn::Nothing
    } else {
        LoopBtn::Found
    }
}

/// GIF か mp4 (`format`) を別スレッドでエンコードして書き、トレイへ完了を知らせる。
/// 窓が先に閉じても保存は続ける。コピー用の一時ファイルは結果と一緒に片付く。
fn start_export(pin: &Rc<RefCell<VideoPin>>, target: ExportTarget, format: Format) {
    end_field_edit(&mut pin.borrow_mut(), true);
    let copy = matches!(&target, ExportTarget::Copy(_));
    static NEXT_EXPORT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let id = NEXT_EXPORT.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    EXPORTS.with(|jobs| {
        jobs.borrow_mut().insert(
            id,
            PendingExport {
                owner: Rc::downgrade(pin),
                result: rx,
            },
        )
    });
    let progress = Arc::new(AtomicU64::new(pack_progress(1, 0, 0)));
    let (store, opts, limit, limit_tenths, (w, h), audio, quality, lock) = {
        let p = pin.borrow();
        let (opts, quality, lock, limit) = export_plan(&p, format);
        let audio = export_audio(&p, format, opts.range.start, true);
        (
            p.store.clone(),
            opts,
            limit,
            p.limit_tenths,
            (p.w, p.h),
            audio,
            quality,
            lock,
        )
    };
    let prog = progress.clone();
    let mp4_samples = pin.borrow().mp4_samples.clone();
    let volume = pin.borrow().export_volume;
    std::thread::spawn(move || {
        let started = Instant::now();
        let (range, deleted) = (opts.range.clone(), opts.deleted.len());
        if format == Format::Mp4 {
            let (scale, fps) = (opts.scale_pct, opts.decimate_fps);
            let encoded = crate::mp4::encode_mp4_within(
                &store,
                &mp4_samples,
                opts,
                audio.as_ref().map(|(a, cut, _)| (&**a, cut, volume)),
                quality,
                lock,
                limit,
                &mut |pass, d, n| prog.store(pack_progress(pass, d, n), Ordering::Relaxed),
            );
            let over = encoded.as_ref().is_ok_and(|e| e.1);
            eprintln!(
                "gifpin: encoded mp4 range {}..{} (1-based {}–{}), {} deleted, fps {:?}, scale {}%, quality {:?}, lock {:?}, limit {:?}{}, audio {}: {} in {:.0} ms",
                range.start,
                range.end,
                range.start + 1,
                range.end,
                deleted,
                fps,
                scale,
                quality,
                lock,
                limit,
                if over { " (over)" } else { "" },
                audio
                    .as_ref()
                    .map_or("none".into(), |(_, cut, from)| format!(
                        "from {:.3} s, {:.3} s long, volume {volume}%",
                        from.as_secs_f64(),
                        cut.len() as f64 / f64::from(crate::audio::RATE)
                    )),
                match &encoded {
                    Ok((mp4, _)) => format!("{} bytes", mp4.len),
                    Err(e) => format!("failed ({e})"),
                },
                started.elapsed().as_secs_f64() * 1000.0
            );
            deliver(
                target,
                encoded
                    .map(|e| ExportData::Mp4(e.0))
                    .map_err(std::io::Error::other),
                copy,
                tx,
                id,
                over,
                None,
                limit_tenths,
            );
            return;
        }
        let budget = crate::clip::gif_memory_budget();
        let fit = crate::clip::encode_gif_fit(
            &store,
            opts,
            quality,
            lock,
            limit,
            budget,
            &mut |pass, d, n| prog.store(pack_progress(pass, d, n), Ordering::Relaxed),
        );
        if fit.out_of_memory {
            eprintln!(
                "gifpin: GIF over the memory budget ({budget} bytes), stopped in {:.0} ms",
                started.elapsed().as_secs_f64() * 1000.0
            );
            let err = std::io::Error::from(std::io::ErrorKind::OutOfMemory);
            deliver(target, Err(err), copy, tx, id, false, None, limit_tenths);
            return;
        }
        let out = scaled_size(w, h, fit.scale_pct);
        eprintln!(
            "gifpin: encoded range {}..{} (1-based {}–{}), {} deleted, decimate {:?}, scale {}% {}x{}, quality {:?}, lock {:?}, limit {:?}{}: {} bytes in {:.0} ms",
            range.start,
            range.end,
            range.start + 1,
            range.end,
            deleted,
            fit.decimate_fps,
            fit.scale_pct,
            out.0,
            out.1,
            fit.quality,
            lock,
            limit,
            if fit.over { " (over)" } else { "" },
            fit.bytes.len(),
            started.elapsed().as_secs_f64() * 1000.0
        );
        let lowered = (fit.quality != quality).then_some(fit.quality);
        let reduced = fit.reduced_fps.map(|f| (f, fit.scale_pct, lowered));
        deliver(
            target,
            Ok(ExportData::Gif(fit.bytes)),
            copy,
            tx,
            id,
            fit.over,
            reduced,
            limit_tenths,
        );
    });
    let mut p = pin.borrow_mut();
    p.encoding = true;
    p.progress = progress;
    p.export_copy = copy;
    p.export_format = format;
    unsafe {
        SetTimer(Some(p.hwnd), TIMER_BUSY, BUSY_LOOK_MS, None);
    }
}

/// 完成したデータを保存してから受信側に所有権を渡す。
#[allow(clippy::too_many_arguments)]
fn deliver(
    target: ExportTarget,
    data: std::io::Result<ExportData>,
    copy: bool,
    tx: mpsc::Sender<Encoded>,
    id: usize,
    over: bool,
    reduced: Option<(u32, u32, Option<Quality>)>,
    limit_tenths: u32,
) {
    let path = target.path().to_path_buf();
    let written = data.and_then(|data| target.write(data));
    let _ = tx.send(Encoded {
        copy,
        path,
        written,
        over,
        reduced,
        limit_tenths,
    });
    let tray = crate::tray_hwnd();
    unsafe {
        // メッセージキューが満杯なら同期で渡す。結果はすでに受信可能。
        if PostMessageW(Some(tray), crate::WM_EXPORT_DONE, WPARAM(id), LPARAM(0)).is_err() {
            SendMessageW(tray, crate::WM_EXPORT_DONE, Some(WPARAM(id)), None);
        }
    }
}

/// エンコードが長引いた: コピーと保存を無効の見た目に描き直す (Ctrl+C / Ctrl+S の経路でも)。
fn busy_tick(pin: &Rc<RefCell<VideoPin>>) {
    let mut p = pin.borrow_mut();
    unsafe {
        let _ = KillTimer(Some(p.hwnd), TIMER_BUSY);
    }
    p.busy_look = p.encoding;
    if p.busy_look && p.bar.visible() {
        paint_bar(&p);
    }
    if p.busy_look {
        let band = progress_band(&p);
        drop(p);
        show_status(pin, band);
    }
}

fn progress_band(p: &VideoPin) -> Band {
    let (pass, done, total) = unpack_progress(p.progress.load(Ordering::Relaxed));
    let op = if p.export_copy { "copy" } else { "save" };
    Band::progress(op, progress_label(pass, p.export_format), done, total)
}

fn progress_label(pass: u32, format: Format) -> String {
    let t = crate::strings();
    if pass > 1 {
        t.band_reencoding.replace("{n}", &pass.to_string())
    } else if format == Format::Mp4 {
        t.band_encoding_mp4.to_string()
    } else {
        t.band_encoding.to_string()
    }
}

/// 帯の中身を替えて刻みを回す。
fn show_status(pin: &Rc<RefCell<VideoPin>>, band: Band) {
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
fn status_tick(pin: &Rc<RefCell<VideoPin>>) {
    let mut p = pin.borrow_mut();
    if p.encoding {
        let (pass, done, total) = unpack_progress(p.progress.load(Ordering::Relaxed));
        let label = progress_label(pass, p.export_format);
        p.status.set_progress(label, done, total);
    }
    let repaint = p.status.tick();
    if !p.status.active() {
        // エンコード中に別の帯 (「今のフレームをコピー」の結果) が出て消えた: 進捗の帯を出し直す。
        if p.busy_look && p.encoding {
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
fn result_band(label: &str, e: &Encoded, size: u64) -> Band {
    let t = crate::strings();
    let values = |text: &str, (fps, scale, q): (u32, u32, Option<Quality>)| {
        let mut set = format!("{fps} fps · {scale}%");
        if let Some(q) = q {
            let i = QUALITIES.iter().position(|&a| a == q).unwrap_or(1);
            set = format!("{set} · {}", t.export_qualities[i]);
        }
        text.replace("{set}", &set)
            .replace("{mb}", &tenths_text(e.limit_tenths))
    };
    let sub = e
        .reduced
        .map(|v| values(if e.over { t.band_over } else { t.band_lowered }, v));
    let kind = if e.over { Kind::Warn } else { Kind::Done };
    Band::result(kind, label, Some(status::size_text(size, e.over)), sub)
}

/// エンコードが終わった: コピーならクリップボードへ載せる (所有者の窓が要るので UI スレッドで)。
fn finish_export(pin: &Rc<RefCell<VideoPin>>, mut e: Encoded) {
    pin.borrow_mut().encoding = false;
    let hwnd = pin.borrow().hwnd;
    let t = crate::strings();
    let failed = |label| Band::result(Kind::Warn, label, None, None);
    let band = match &mut e.written {
        Err(err) if err.kind() == std::io::ErrorKind::OutOfMemory => Band::result(
            Kind::Warn,
            t.band_gif_no_memory,
            None,
            Some(t.gif_no_memory_hint.to_string()),
        ),
        Err(err) => {
            eprintln!("gifpin: write {} failed: {err}", e.path.display());
            failed(if e.copy {
                t.band_copy_failed
            } else {
                t.band_save_failed
            })
        }
        Ok(done) if e.copy => match match &done.gif {
            Some(bytes) => crate::export::copy_gif(hwnd, &e.path, bytes),
            None => crate::export::copy_file(hwnd, &e.path),
        } {
            Ok(()) => {
                pin.borrow_mut()
                    .temp
                    .push(done.temp.take().expect("successful copy owns its file"));
                pin.borrow_mut().exported = true;
                eprintln!("gifpin: copied {}", e.path.display());
                let size = done.size;
                result_band(t.band_copied, &e, size)
            }
            Err(err) => {
                eprintln!("gifpin: copy failed: {err}");
                failed(t.band_copy_failed)
            }
        },
        Ok(done) => {
            let size = done.size;
            pin.borrow_mut().exported = true;
            eprintln!("gifpin: saved {}", e.path.display());
            result_band(t.band_saved, &e, size)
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
fn busy(pin: &Rc<RefCell<VideoPin>>) -> bool {
    let busy = {
        let p = pin.borrow();
        p.encoding || p.modal
    };
    if busy {
        eprintln!("gifpin: busy, export ignored");
    }
    busy
}

fn copy(pin: &Rc<RefCell<VideoPin>>) {
    if busy(pin) {
        return;
    }
    let format = pin.borrow().format;
    match crate::export::reserve_temp(format.ext()) {
        Ok(file) => start_export(pin, ExportTarget::Copy(file), format),
        Err(err) => {
            eprintln!("gifpin: reserve copy failed: {err}");
            let t = crate::strings();
            show_status(
                pin,
                Band::result(Kind::Warn, t.band_copy_failed, None, None),
            );
        }
    }
}

/// その場保存 (Ctrl+S・メニュー): 設定の保存先とテンプレートの名前で書く。
fn save(pin: &Rc<RefCell<VideoPin>>) {
    if busy(pin) {
        return;
    }
    set_playing(pin, false);
    let format = pin.borrow().format;
    match crate::export::reserve_auto(format.ext()) {
        Ok(file) => start_export(pin, ExportTarget::Save(file), format),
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
fn save_as(pin: &Rc<RefCell<VideoPin>>) {
    if busy(pin) {
        return;
    }
    set_playing(pin, false);
    let hwnd = pin.borrow().hwnd;
    let dir = crate::settings().save_dir.clone();
    // 先は先に UI スレッドで聞く (モーダル)。取り消しならエンコードしない。
    // ダイアログが無効にするのはピンの窓だけで、HUD の窓は押せるので `modal` で塞ぐ。
    pin.borrow_mut().modal = true;
    let format = pin.borrow().format;
    let asked = crate::export::ask_path(hwnd, format.ext(), dir.as_deref());
    pin.borrow_mut().modal = false;
    match asked {
        // ダイアログでファイルの種類を替えたら、その拡張子の形式で書く (ピンの形式は替えない)。
        Ok(Some(path)) => {
            let format = Format::of_path(&path);
            start_export(pin, ExportTarget::SaveAs(path), format)
        }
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

fn copy_frame(pin: &Rc<RefCell<VideoPin>>) {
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

fn set_zoom(pin: &Rc<RefCell<VideoPin>>, zoom: f32, around: POINT, even: bool) {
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
fn restore(pin: &Rc<RefCell<VideoPin>>) {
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
fn resize_to(pin: &Rc<RefCell<VideoPin>>, r: &Resize) {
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

fn scroll_strip(pin: &Rc<RefCell<VideoPin>>, delta: i16) {
    {
        let mut p = pin.borrow_mut();
        let lay = tray_layout(&p);
        let items = p.strip_layout.items(&p.tl, p.s);
        let max = (strip_width(&items) - (lay.view.right - lay.view.left)).max(0);
        let step = px(60.0, p.s) * 3;
        p.scroll = (p.scroll - delta as i32 * step / WHEEL_DELTA as i32).clamp(0, max);
    }
    paint_all(pin);
}

/// 帯の上の押下: 再生のボタン、トリムの括弧、全体バー (Shift で範囲)。帯の外なら `false`。
fn band_down(pin: &Rc<RefCell<VideoPin>>, pt: POINT) -> bool {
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
            // トリムの端へのシークも ←→ と同じく再生を止める。
            set_playing(pin, false);
            {
                let p = &mut *pin.borrow_mut();
                let j = if b == BandBtn::First {
                    p.tl.trim.0
                } else {
                    p.tl.last_play()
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
        Some(BandBtn::Sound) => {
            let mut p = pin.borrow_mut();
            p.sound = !p.sound;
            sync_audio(&mut p);
            eprintln!("gifpin: sound {}", p.sound);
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
    // 例外: 終わりの括弧をループの印で離すと、始めから再生する。
    let drag = {
        let p = pin.borrow();
        let n = p.tl.len();
        match bracket_hit(x, &p.tl, &g, s) {
            Some(_) if frame_x(p.tl.trim.0, n, &g) == frame_x(p.tl.trim.1, n, &g) => {
                Drag::TrimBoth(pt.x)
            }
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
        p.end_drag = (drag == Drag::Trim(false)).then_some(EndDrag {
            x: pt.x,
            from: p.tl.trim.1,
            moved: false,
        });
        // 印が出ている間、終わりの括弧は押しただけでは動かさない (印に合わせた括弧がずれる)。
        if p.loops.marks.is_empty() || p.end_drag.is_none() {
            apply_band_drag(&mut p, drag, frame_at(x, n, &g));
        }
    }
    unsafe {
        SetCapture(pin.borrow().hwnd);
    }
    update(pin);
    true
}

fn apply_band_drag(p: &mut VideoPin, drag: Drag, i: usize) {
    match drag {
        Drag::Seek => p.tl.seek(i),
        Drag::Select => p.tl.select_to(i),
        Drag::Trim(start) => {
            let was = (p.tl.trim.0, p.tl.loop_end);
            if start {
                p.tl.set_trim_start(i);
            } else {
                p.tl.set_trim_end(i);
            }
            if was != (p.tl.trim.0, p.tl.loop_end) {
                sync_loop(p);
            }
            // Shift: 再生位置も動かした端へ (端のフレームを見ながら合わせる)。押した後に Shift を押しても効く。
            if shift() {
                p.tl.cur = if start { p.tl.trim.0 } else { p.tl.trim.1 };
            }
        }
        Drag::TrimBoth(_) | Drag::Move(..) | Drag::Resize(_) | Drag::Scroll(_) => {}
    }
}

/// 下の段のつまみ (`thumb_x`、帯の左から)。ストリップに何も見えていなければ無い。
fn rail_thumb(p: &VideoPin, g: &BandGeo) -> Option<(f32, f32)> {
    visible(p).map(|(a, b)| thumb_x((a as f32, b as f32), p.tl.len(), g, p.s))
}

/// 帯の下の段の当たり (画面の点): 段の中なら `Some(つまみの上か)`。横は全体バーの左右 6 まで。
fn rail_hit(p: &VideoPin, pt: POINT) -> Option<bool> {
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
fn band_cursor(p: &VideoPin, c: POINT) -> Option<PCWSTR> {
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
fn rail_scroll_to(p: &mut VideoPin, x: i32) {
    let (_, g) = band_of(p);
    let lay = tray_layout(p);
    let items = p.strip_layout.items(&p.tl, p.s);
    let f = frame_at(x, p.tl.len(), &g);
    if let Some(to) = center_scroll(&items, lay.view.right - lay.view.left, f) {
        p.scroll = to;
    }
}

/// 下の段をホバー中かドラッグ中: レールは `track`、つまみは高さ 6 の `on-fill`。
fn rail_hot(p: &VideoPin) -> bool {
    p.rail_hover || matches!(p.drag, Some(Drag::Scroll(_)))
}

/// 下の段のホバーが変わったら描き直し、入ったらツールチップの時計 (`hwnd` の `TIMER_TIP`) を張る。
/// 時計は止めない: トレイの窓ではボタンのツールチップと同じ時計で、鳴ったときに `rail_hover` を見て分ける。
fn set_rail_hover(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, hover: bool) {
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
fn show_rail_tip(pin: &Rc<RefCell<VideoPin>>) {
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

/// 帯の音のボタンに入った・出た: ツールチップを隠し、入ったなら音量のスライダーの時計 (`hwnd` の `TIMER_TIP`、
/// 200 ms。通りすがりでは出さない) を張る。時計が来たら `show_volume`。出たときはスライダーの見回りが隠す。
fn sound_tip_timer(
    pin: &Rc<RefCell<VideoPin>>,
    hwnd: HWND,
    old: Option<BandBtn>,
    new: Option<BandBtn>,
) {
    let sound = Some(BandBtn::Sound);
    if old != sound && new != sound {
        return;
    }
    pin.borrow().tip.hide();
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_TIP);
        if new == sound {
            SetTimer(Some(hwnd), TIMER_TIP, 200, None);
        }
    }
}

/// 再生の音量のスライダーの窓: 44 × 140。上に値 (余白 12・高さ 20)、その 8 下から下の余白 12 まで縦のスライダー (幅 16)。
fn vol_layout(
    s: f32,
) -> (
    i32,
    i32,
    windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F,
) {
    let (w, h) = (px(44.0, s), px(140.0, s));
    let k = px(16.0, s) as f32;
    let left = ((w as f32 - k) / 2.0).round();
    let top = (px(12.0, s) + px(20.0, s) + px(8.0, s)) as f32;
    let bottom = (h - px(12.0, s)) as f32;
    (w, h, ui::rectf(left, top, left + k, bottom))
}

/// 帯の音のボタンの画面の矩形。音の無いピンは `None`。
fn sound_button(p: &VideoPin) -> Option<RECT> {
    let (band, g) = band_of(p);
    g.sound.map(|r| RECT {
        left: band.left + r.left,
        top: band.top + r.top,
        right: band.left + r.right,
        bottom: band.top + r.bottom,
    })
}

/// 帯の音のボタンにホバーした: 再生の音量の縦スライダーを、帯の上端の 6 上に、ボタンの中心に合わせて出す
/// (ツールチップ「音」の代わり)。出ている間はスライダーの窓の `TIMER_VOL` で、離れたら隠す。
fn show_volume(pin: &Rc<RefCell<VideoPin>>) {
    let mut p = pin.borrow_mut();
    if p.play_hover != Some(BandBtn::Sound) {
        return;
    }
    let Some(button) = sound_button(&p) else {
        return;
    };
    let s = p.s;
    let (band, _) = band_of(&p);
    let (w, h, _) = vol_layout(s);
    let work = work_area(band);
    let cx = (button.left + button.right) / 2;
    let x = (cx - w / 2).clamp(work.left, (work.right - w).max(work.left));
    let y = (band.top - px(6.0, s) - h).max(work.top);
    p.tip.hide();
    p.vol_rect = ui::rect_at(POINT { x, y }, w, h);
    let r = p.vol_rect;
    p.vol.show_at(r);
    paint_vol(&p);
    unsafe {
        SetTimer(Some(p.vol.hwnd), TIMER_VOL, 150, None);
    }
}

fn hide_volume(p: &mut VideoPin) {
    if p.vol_rect == RECT::default() {
        return;
    }
    p.vol.hide();
    p.vol_rect = RECT::default();
    p.vol_drag = false;
    unsafe {
        let _ = KillTimer(Some(p.vol.hwnd), TIMER_VOL);
    }
}

fn paint_vol(p: &VideoPin) {
    let pal = ui::palette();
    let s = p.s;
    let (w, _, track) = vol_layout(s);
    let v = p.volume.load(Ordering::Relaxed);
    p.vol.paint(pal, |ctx| {
        let t = ui::text(&format!("{v}%"), Style::Num, s);
        let row = px(20.0, s) as f32;
        let y = px(12.0, s) as f32 + ((row - t.h) / 2.0).round();
        draw_text(
            ctx,
            &t,
            ((w as f32 - t.w) / 2.0).round(),
            y,
            pal.text_primary,
        );
        widgets::draw_slider(ctx, track, v as f32 / 100.0, true, None, pal, s);
    });
}

/// 再生の音量のスライダーの窓: 押してドラッグで音量を変える (窓の幅全体で押せる)。見回りの時計で、
/// カーソルがボタンとスライダー (と間) から出て、ドラッグもしていなければ隠す。
fn vol_msg(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    let slide = |p: &mut VideoPin, y: i32| {
        let (_, _, track) = vol_layout(p.s);
        let t = widgets::slider_t(track, 0.0, y as f32, true, p.s);
        let v = (t * 100.0).round() as u32;
        if p.volume.swap(v, Ordering::Relaxed) != v {
            paint_vol(p);
        }
    };
    match msg {
        WM_LBUTTONDOWN => {
            let mut p = pin.borrow_mut();
            p.vol_drag = true;
            unsafe {
                SetCapture(hwnd);
            }
            slide(&mut p, lparam_point(lparam).y);
        }
        WM_MOUSEMOVE if pin.borrow().vol_drag => {
            slide(&mut pin.borrow_mut(), lparam_point(lparam).y);
        }
        WM_LBUTTONUP if pin.borrow().vol_drag => {
            let mut p = pin.borrow_mut();
            p.vol_drag = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            eprintln!("gifpin: volume {}%", p.volume.load(Ordering::Relaxed));
        }
        WM_CAPTURECHANGED => pin.borrow_mut().vol_drag = false,
        WM_TIMER if wparam.0 == TIMER_VOL => {
            let mut p = pin.borrow_mut();
            let c = cursor();
            let keep = p.vol_drag
                || sound_button(&p).is_some_and(|b| contains(&ui::union(b, p.vol_rect), c));
            if !keep {
                hide_volume(&mut p);
            }
        }
        _ => {}
    }
}

fn key_down(pin: &Rc<RefCell<VideoPin>>, vk: u16, repeat: bool) {
    if pin.borrow().confirm.is_some() {
        confirm_key(pin, vk, repeat);
        return;
    }
    if field_key(&mut pin.borrow_mut(), vk) {
        return;
    }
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
        // Ctrl+W はこのピンを閉じる (閉じるのボタンと同じ。長い未保存の録画なら確認を出す)。設定 `esc_closes_pin` には従わない。
        // 注釈モードではツールバーに閉じるのボタンが無いので、Ctrl+W も何もしない (描いた注釈を一手で消さない)。
        (true, 0x57) if !editing => close(pin),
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
fn copy_frames(pin: &Rc<RefCell<VideoPin>>) -> bool {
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
        let thumbs = p.thumbs.pick(&src);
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
fn paste_frames(pin: &Rc<RefCell<VideoPin>>) {
    if pin.borrow().frame_clip.is_none() {
        return;
    }
    set_playing(pin, false);
    let hwnd = pin.borrow().hwnd;
    traymenu::popup(cursor(), Vec::from(paste_rows(true)), hwnd);
}

fn frame_row(
    action: MenuAction,
    icon: &'static str,
    name: &'static str,
    key: &'static str,
    enabled: bool,
) -> Option<traymenu::Row> {
    Some(traymenu::Row {
        action: traymenu::PopupAction::Video(action),
        icon,
        name,
        key,
        check: None,
        enabled,
    })
}

fn paste_rows(enabled: bool) -> [Option<traymenu::Row>; 2] {
    let t = crate::strings();
    [
        frame_row(
            MenuAction::PasteBefore,
            "first",
            t.paste_before,
            "",
            enabled,
        ),
        frame_row(MenuAction::PasteAfter, "last", t.paste_after, "", enabled),
    ]
}

pub(super) fn strip_rows(sel: bool, clip: bool) -> Vec<Option<traymenu::Row>> {
    let t = crate::strings();
    let [before, after] = paste_rows(clip);
    vec![
        frame_row(MenuAction::CopyFrames, "copy", t.copy, "Ctrl+C", sel),
        before,
        after,
        None,
        frame_row(
            MenuAction::DeleteFrames,
            "framedel",
            t.delete,
            "Delete",
            sel,
        ),
    ]
}

/// ストリップの右クリックのメニュー: コピー・前に挿入・後に挿入・削除。
fn strip_menu(pin: &Rc<RefCell<VideoPin>>) {
    let (hwnd, sel, clip) = {
        let p = pin.borrow();
        (p.hwnd, p.tl.sel.is_some(), p.frame_clip.is_some())
    };
    traymenu::popup(cursor(), strip_rows(sel, clip), hwnd);
}

/// 覚えたフレームを、選んだ範囲 (無ければ今のフレーム) の前か後 (`after`) に挟む。1 手として元に戻せる。
fn insert_frames(pin: &Rc<RefCell<VideoPin>>, after: bool) {
    set_playing(pin, false);
    {
        let mut guard = pin.borrow_mut();
        sync_ann(&guard);
        let p = &mut *guard;
        let Some(clip) = p.frame_clip.as_ref() else {
            return;
        };
        let (a, b) = p.tl.sel.unwrap_or((p.tl.cur, p.tl.cur));
        let at = if after { b + 1 } else { a };
        let k = clip.src.len();

        // shortcut: 貼る位置から後ろを UI の糸で詰め直す (前は写す)。1080p・330 枚・変化の小さい GIF の中央へ 10 枚で 0.21 秒 (release で実測、t261204-e133)。重ければ糸へ出す。
        let store = match p.tl.try_insert(at, &clip.durs, |ts| {
            p.store.splice(at, &clip.store, &clip.src, ts)
        }) {
            Ok(store) => Arc::new(store),
            Err(error) => {
                eprintln!("gifpin: frame paste failed: {error}");
                drop(guard);
                show_status(
                    pin,
                    Band::result(Kind::Warn, crate::strings().band_paste_failed, None, None),
                );
                return;
            }
        };
        p.strip_layout.invalidate();
        let old_store = std::mem::replace(&mut p.store, store);
        let thumbs = p.thumbs.spliced(at, &clip.thumbs);
        let old_thumbs = std::mem::replace(&mut p.thumbs, thumbs);
        let ann = p.ann.get_mut();
        let old_spans = ann.spans.clone();
        for s in &mut ann.spans {
            s.shift(at, k);
        }
        ann.hist.splice((old_spans, old_store, old_thumbs));
        frames_changed(p);
        sync_loop(p);
        eprintln!("gifpin: inserted {k} frames at {at}, {} frames", p.tl.len());
    }
    update(pin);
}

/// 保存したフレームの並びが変わった: 番号で引く覚えを捨てる。
fn frames_changed(p: &mut VideoPin) {
    p.shown = usize::MAX;
    p.decoded = None;
    p.back = None;
    p.painted = None;
    p.mosaics = Default::default();
    *p.thumb_bmps.get_mut() = ThumbCache::new();
}

/// 元に戻す・やり直す: 印の列 (`annot::History`) から 1 手。フレームの削除も注釈も、この列だけを通す。
fn history(pin: &Rc<RefCell<VideoPin>>, redo: bool) {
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
        let strip_shape = (p.tl.len(), p.tl.deleted.len());
        let done = a.hist.undo_redo(
            redo,
            &mut p.tl,
            &mut p.doc,
            &mut a.spans,
            &mut p.store,
            &mut p.thumbs,
        );

        // 1 手で並びが変わるのは挿入・削除だけ。前者は全体の枚数、後者は削除数が変わる。
        if strip_shape != (p.tl.len(), p.tl.deleted.len()) {
            p.strip_layout.invalidate();
        }

        // 戻した手は印の列が回したもの: 次の `sync_ann` で新しい手と読まない。
        a.snap = p.doc.items.clone();
        a.depth = p.doc.depth();
        if done {
            // 貼り付けの手なら並びが変わっている。ほかの手でも捨てて困らない。
            frames_changed(p);
            sync_loop(p);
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
fn sync_ann(p: &VideoPin) {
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
fn vis(p: &VideoPin, i: usize) -> Vis {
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
fn commit_span(p: &mut VideoPin, make: bool, toggle: Option<bool>) {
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
fn enter_edit(pin: &Rc<RefCell<VideoPin>>) {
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

/// 注釈モードの 動画ピンを出る。`except` のピンは残す (`pin::leave_other_edits`)。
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
fn leave_edit(pin: &Rc<RefCell<VideoPin>>) {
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
fn swap_bar(p: &mut VideoPin) {
    p.bar_hover = None;
    p.bar_pressed = None;
    p.tip.hide();
    p.anims.borrow_mut().retain(|k| k.0 >= K_DELETE);
    p.painted = None;
}

/// 注釈のツールバーのボタン。
fn ann_action(pin: &Rc<RefCell<VideoPin>>, i: usize) {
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
fn choose(pin: &Rc<RefCell<VideoPin>>, c: Choice, idx: usize) {
    // 色の設定の画面を出している間は、ツールバーなどを塞ぐ。
    pin.borrow_mut().modal = true;
    annot_edit::choose(&(pin.clone() as HostRef), c, idx);
    pin.borrow_mut().modal = false;
    if c == Choice::Deco && pin.borrow().ann_pop.is_some() {
        // 背景の色の行の有無でポップアップの高さが変わる。
        place_pop(&mut pin.borrow_mut());
    }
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
    EXPORTS.with(|jobs| jobs.borrow_mut().clear());
    PINS.with(|p| {
        for pin in p.borrow().iter() {
            let mut pin = pin.borrow_mut();
            pin.encoding = false;
            pin.temp.clear();
        }
    });
}

// ---- 窓 ----

/// 帯のボタン (再生・ループ) の上か (`c` は画面の座標)。WM_SETCURSOR は WM_MOUSEMOVE より先に来るので、
/// ホバーの印 (`play_hover`) でなく今の位置で測る。
fn play_hit(p: &VideoPin, c: POINT) -> Option<BandBtn> {
    let (band, g) = band_of(p);
    band_btn(
        &g,
        POINT {
            x: c.x - band.left,
            y: c.y - band.top,
        },
    )
}

fn tray_hit(p: &VideoPin, pt: POINT) -> Option<TrayHot> {
    let lay = tray_layout(p);
    if contains(&lay.loops, pt) {
        Some(TrayHot::Loop)
    } else if contains(&lay.diff, pt) {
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
fn marquee_move(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, pt: POINT) {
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
        let items = p.strip_layout.items(&p.tl, p.s);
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
fn edge_timer(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, on: bool) {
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
fn edge_frame(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND) {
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

fn tray_msg(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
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
                                | TrayHot::Loop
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
            let old = std::mem::replace(&mut pin.borrow_mut().play_hover, play);
            if old != play {
                sound_tip_timer(pin, hwnd, old, play);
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
            } else if pin.borrow().play_hover == Some(BandBtn::Sound) {
                show_volume(pin);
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
                let items = p.strip_layout.items(&p.tl, p.s);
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
                    let items = p.strip_layout.items(&p.tl, p.s);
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
                            let items = p.strip_layout.items(&p.tl, p.s);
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
                Some(TrayHot::Loop) => {
                    let on = {
                        let mut p = pin.borrow_mut();
                        p.tl.loop_end = p.tl.loop_end.is_none().then_some(p.tl.trim.1);
                        sync_loop(&mut p);
                        p.tl.loop_end.is_some()
                    };
                    eprintln!("gifpin: loop marks {on}");
                    crate::update_settings(|s| s.gif_loop_marks = on);
                    paint_all(pin);
                }
                Some(TrayHot::Diff) => {
                    // 押したピンにだけ効く。設定は次に開く 動画ピンの始めの値。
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

fn bar_msg(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    if pin.borrow().modal && matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE) {
        return;
    }
    let pt = lparam_point(lparam);
    let hit = |p: &VideoPin| toolbar_hit(&items(p), p.s, pt.x, pt.y);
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
fn pop_msg(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, msg: u32, lparam: LPARAM) {
    if pin.borrow().modal && matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE) {
        return;
    }
    let pt = lparam_point(lparam);
    if pin.borrow().confirm.is_some() {
        confirm_msg(pin, hwnd, msg, pt);
        return;
    }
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
    // 音量のスライダー: ドラッグ中は値と絵だけを変え、離したら予測を計算し直す。
    let slide = |p: &mut VideoPin| {
        let Some((sr, _)) = pop_layout(p.s, pred_msg(p).is_some(), volume_row(p)).volume else {
            return;
        };
        let v = (widgets::slider_t(rf(sr), pt.x as f32, 0.0, false, p.s) * 100.0).round() as u32;
        if std::mem::replace(&mut p.export_volume, v) != v {
            paint_pop(p);
        }
    };
    match msg {
        WM_MOUSEMOVE if pin.borrow().pop_drag => slide(&mut pin.borrow_mut()),
        WM_LBUTTONUP | WM_CAPTURECHANGED if pin.borrow().pop_drag => {
            let mut p = pin.borrow_mut();
            p.pop_drag = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            let v = p.export_volume;
            set_export_volume(&mut p, v);
        }
        WM_MOUSEMOVE => {
            // 離れの追跡は移動のときだけ入れる (KNOWLEDGE「WM_MOUSELEAVE の投函の連鎖」)。
            track_leave(hwnd);
            let mut p = pin.borrow_mut();
            let hot = pop_hit(&p, pt);
            let prev = std::mem::replace(&mut p.pop_hover, hot);
            if prev != hot {
                lock_tip(&mut p, prev);
                paint_pop(&p);
            }
        }
        WM_MOUSELEAVE => {
            let mut p = pin.borrow_mut();
            let prev = p.pop_hover.take();
            if prev.is_some() {
                lock_tip(&mut p, prev);
                paint_pop(&p);
            }
        }
        WM_LBUTTONDOWN => {
            let mut p = pin.borrow_mut();
            match pop_hit(&p, pt) {
                Some(PopHot::Volume) => {
                    end_field_edit(&mut p, true);
                    p.pop_drag = true;
                    unsafe {
                        SetCapture(hwnd);
                    }
                    slide(&mut p);
                }
                Some(hot) => press_pop(&mut p, hot),
                // 欄の外を押したら、打った値を確定する。
                None => end_field_edit(&mut p, true),
            }
        }
        _ => {}
    }
}

/// 拡大率・束の一覧: ホバーの行を追い、離した行を選ぶ (ボタンを押したまま行で離しても選ぶ)。
fn list_msg(pin: &Rc<RefCell<VideoPin>>, hwnd: HWND, msg: u32, lparam: LPARAM) {
    if pin.borrow().modal && matches!(msg, WM_LBUTTONUP | WM_MOUSEMOVE) {
        return;
    }
    let pt = lparam_point(lparam);
    let hit = |p: &VideoPin| {
        let w = p.list_rect.right - p.list_rect.left;
        let n = if p.group_open {
            2
        } else if p.zoom_open {
            ZOOMS.len()
        } else {
            0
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
                let (hwnd, ask) = {
                    let mut p = pin.borrow_mut();
                    set_group_list(&mut p, false);
                    paint_bar(&p);
                    (p.hwnd, wants_confirm(&p))
                };
                // 「このピンだけ閉じる」は 1 枚のピンを閉じるのと同じく確かめる。「束ごと閉じる」は確かめない。
                if i == 0 && ask {
                    open_confirm(pin);
                } else {
                    crate::pin::group_row_chosen(hwnd, i);
                }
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
                                TrayHot::Loop
                                | TrayHot::Diff
                                | TrayHot::Dock
                                | TrayHot::Ghost
                                | TrayHot::Edge,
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
        Role::Vol => vol_msg(&pin, hwnd, msg, wparam, lparam),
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
        // ピンが前へ出たら、付属の窓をその手前へ上げ直す (トレイが画像に重なる置き方で、ピンの後ろに隠れた)。
        // 借りている間 (`set_topmost`) は、借り手が付属の窓も動かす。
        WM_WINDOWPOSCHANGED => {
            let wp = lparam.0 as *const WINDOWPOS;
            if unsafe { wp.as_ref() }.is_some_and(|w| !w.flags.contains(SWP_NOZORDER))
                && let Ok(p) = pin.try_borrow()
            {
                // 後に入れた物ほど下になる。
                for h in [&p.tip, &p.vol, &p.list, &p.pop, &p.bar, &p.tray] {
                    h.raise_over(hwnd);
                }
            }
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
            if let Ok(p) = pin.try_borrow()
                && p.edit.is_some()
            {
                annot_edit::set_cursor(&*p);
                return LRESULT(1);
            }
            let id = pin.try_borrow().map_or(IDC_SIZEALL, |p| {
                if let Some(id) = band_cursor(&p, cursor()) {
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
                if p.pop_open || p.zoom_open || p.group_open || p.confirm.is_some() {
                    if p.pop_open || p.confirm.is_some() {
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
                Some(mut d) => {
                    {
                        let mut p = pin.borrow_mut();
                        let (band, g) = band_of(&p);
                        let n = p.tl.len();
                        let x = c.x - band.left;
                        if let Drag::TrimBoth(from) = d {
                            let Some(start) = bracket_side(from - band.left, x, &p.tl, &g) else {
                                return LRESULT(0);
                            };
                            d = Drag::Trim(start);
                            p.drag = Some(d);
                            p.end_drag = (!start).then_some(EndDrag {
                                x: from,
                                from: p.tl.trim.1,
                                moved: false,
                            });
                        }
                        let mut to = frame_at(x, n, &g);
                        if let Some(e) = p.end_drag {
                            // 押した直後に、動かしていなくても WM_MOUSEMOVE が来る。
                            if !e.moved && e.x == c.x {
                                return LRESULT(0);
                            }
                            let tol = px(SNAP_PX, p.s) as f32;
                            to = loopmark::snap(&p.loops.marks, x as f32, tol, |f| {
                                frame_x(f, n, &g)
                            })
                            .unwrap_or(to);
                        }
                        apply_band_drag(&mut p, d, to);
                        let end = p.tl.trim.1;
                        if let Some(e) = &mut p.end_drag {
                            e.moved |= end != e.from;
                        }
                    }
                    update(&pin);
                }
                None => {
                    show_bar(&pin);
                    set_timeline(&pin, true);
                    crate::pin::set_hover(Some(hwnd));
                    let hover = play_hit(&pin.borrow(), c);
                    let old = std::mem::replace(&mut pin.borrow_mut().play_hover, hover);
                    track_leave(hwnd);
                    if old != hover {
                        sound_tip_timer(&pin, hwnd, old, hover);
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
            if pin.borrow().play_hover == Some(BandBtn::Sound) {
                show_volume(&pin);
            } else {
                show_rail_tip(&pin);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_CAPTURECHANGED => {
            annot_edit::up(&*pin);
            let (mut scrolled, mut selected, mut play) = (false, false, false);
            if let Ok(mut p) = pin.try_borrow_mut() {
                let drag = p.drag.take();
                // 終わりの括弧を印で離した (キャプチャが外れただけなら再生しない)。
                play = p.end_drag.take().is_some_and(|e| e.moved)
                    && msg == WM_LBUTTONUP
                    && p.loops.marks.iter().any(|m| m.0 == p.tl.trim.1);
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
            if play {
                {
                    let mut p = pin.borrow_mut();
                    p.looping = true;
                    // 最後の次 = トリムの始め。
                    p.tl.cur = p.tl.next_play(p.tl.last_play());
                }
                set_playing(&pin, true);
                update(&pin);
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
            let mut vk = wparam.0 as u16;
            // IME が開いていると Space などは IME が取り、VK_PROCESSKEY で届く (MS-IME は Shift の単独押しでかなに戻るので、
            // 帯の Shift+ドラッグの後に Space が効かなくなった)。欄の入力中でなければ元のキーとして扱う。
            // ImmGetVirtualKey は TSF の IME で VK_PROCESSKEY のまま返す (2026-12-18 実測) ので、lparam のスキャンコードから引く。
            if vk == VK_PROCESSKEY.0 && pin.borrow().field_edit.is_none() {
                let scan = (lparam.0 >> 16) as u32 & 0xFF;
                vk = unsafe { MapVirtualKeyW(scan, MAPVK_VSC_TO_VK) } as u16;
            }
            key_down(&pin, vk, lparam.0 & (1 << 30) != 0);
            LRESULT(0)
        }
        // 書き出しのポップアップの欄の入力 (IME で打った全角の数字と小数点も WM_CHAR で届く)。
        WM_CHAR if pin.borrow().field_edit.is_some() => {
            if let Some(c) = char::from_u32(wparam.0 as u32) {
                field_char(&mut pin.borrow_mut(), c);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_PRED => {
            run_pred(&pin.borrow());
            LRESULT(0)
        }
        WM_LOOP => {
            loop_ready(&pin);
            LRESULT(0)
        }
        // 予測が出た: 今の世代の結果だけを出す (古い計算の結果は捨てる、`b3-d3`)。
        WM_PRED => {
            let mut p = pin.borrow_mut();
            let got = p.pred_slot.lock().ok().and_then(|mut s| s.take());
            let now = p.pred_gen.load(Ordering::Acquire);
            if let Some((g, out)) = got
                && g == now
                && p.pop_open
            {
                p.pred = Some(out);
                place_pop(&mut p);
                paint_pop(&p);
            }
            LRESULT(0)
        }
        // Alt+F4・タスクバーの閉じる: 長い未保存の録画は確認を出して閉じない。
        WM_CLOSE if wants_confirm(&pin.borrow()) => {
            if pin.borrow().confirm.is_none() {
                open_confirm(&pin);
            }
            LRESULT(0)
        }
        // ほかの窓へ移ったら確認を取り消す (ポップアップの外のクリック)。
        WM_ACTIVATE if wparam.0 & 0xFFFF == WA_INACTIVE as usize => {
            cancel_confirm(&pin);
            // 保存のダイアログなど、ピンを借りている間にも届く。
            if let Ok(mut p) = pin.try_borrow_mut() {
                end_field_edit(&mut p, true);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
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
                    // 落とすと再生の糸が音を止めて抜ける。
                    p.player = None;
                    p.edge_gen.store(0, Ordering::Release);
                    // 予測の計算をやめさせる (試しエンコードが `store` を持ち続けない)。
                    p.pred_gen.fetch_add(1, Ordering::AcqRel);
                    stop_loop(&mut p);
                    let _ = KillTimer(Some(hwnd), TIMER_PRED);
                    let _ = KillTimer(Some(hwnd), TIMER_PLAY);
                    let _ = KillTimer(Some(hwnd), TIMER_BAR);
                    let _ = KillTimer(Some(hwnd), TIMER_BUSY);
                    let _ = KillTimer(Some(hwnd), TIMER_STATUS);
                    for a in [&p.tray, &p.tip, &p.bar, &p.pop, &p.list, &p.vol] {
                        let _ = DestroyWindow(a.hwnd);
                    }
                }
                p.encoding = false;
                p.temp.clear();
                // トレイの「閉じたピンを戻す」用に覚えておく。区間と undo の印を注釈に合わせてから取る。
                sync_ann(&p);
                let p = &mut *p;
                let closed = Closed {
                    store: p.store.clone(),
                    audio: p.audio.clone(),
                    tl: ClosedTimeline::take(&mut p.tl, p.exported),
                    thumbs: p.thumbs.clone(),
                    thumb_size: p.thumb_size,
                    w: p.w,
                    h: p.h,
                    img: p.img,
                    home: p.home,
                    zoom: p.zoom,
                    topmost: p.topmost,
                    doc: std::mem::take(&mut p.doc),
                    ann: std::mem::take(p.ann.get_mut()),
                    format: p.format,
                    export_volume: p.export_volume,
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

impl annot_edit::Host for VideoPin {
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
    /// VideoPin を借り直さない (`ann` の RefCell だけを借りる)。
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

    #[test]
    fn distinct_frames_at_non_looping_playback_boundaries() {
        let ms = Duration::from_millis;
        let mut tl = Timeline::new(vec![ms(0), ms(900), ms(1000)], ms(1100));
        let mut store = FrameStore::new(1, 1, 3);
        for (i, &at) in tl.ts.iter().enumerate() {
            store.push(&[i as u8, 0, 0, 255], at);
        }
        store.finish();
        tl.cur = tl.last_play();
        let mut shown = tl.cur;
        let mut pixels = store.frame(shown).bgra;
        tl.cur = tl.next_play(tl.cur);
        store.frame_into(tl.cur, &mut pixels, Some(shown));
        assert_eq!((tl.cur, pixels[0]), (0, 0));
        assert_eq!(tl.advance(tl.cur, ms(899)).0, 0);
        shown = tl.cur;
        assert!(ms(1200) >= tl.left_from(tl.cur));
        tl.cur = tl.last_play();
        store.frame_into(tl.cur, &mut pixels, Some(shown));
        assert_eq!((tl.cur, pixels[0]), (2, 2));
    }

    #[test]
    fn mp4_delivery_preserves_size_and_owns_files_until_handoff() {
        let mut store = FrameStore::new(48, 48, 30);
        store.push(&vec![255; 48 * 48 * 4], Duration::ZERO);
        store.finish();
        let opts = GifOptions {
            range: 0..1,
            deleted: Default::default(),
            decimate_fps: None,
            end: Duration::from_millis(100),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let encode = || crate::mp4::encode_mp4(&store, &opts, None, &mut |_, _| {}).unwrap();
        let reserve = || crate::export::reserve_temp("mp4").unwrap();

        // Copy: ピンが通知の前後で閉じたとき、受け渡しに失敗した結果もキュー内の結果も片付く。
        for close_first in [false, true] {
            let mp4 = encode();
            let size = mp4.len;
            let scratch = mp4.path().to_owned();
            let copy = ExportTarget::Copy(reserve());
            let path = copy.path().to_owned();
            let done = copy.write(ExportData::Mp4(mp4)).unwrap();
            assert!(!scratch.exists());
            assert_eq!(done.size, size);
            assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
            assert!(done.gif.is_none());
            let (tx, rx) = mpsc::channel();
            if close_first {
                drop(rx);
                drop(tx.send(done).unwrap_err());
            } else {
                assert!(tx.send(done).is_ok());
                assert!(path.exists());
                drop(rx);
            }
            assert!(!path.exists());
        }

        let saved = ExportTarget::Save(reserve());
        let path = saved.path().to_owned();
        let done = saved.write(ExportData::Mp4(encode())).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), done.size);
        drop(done);
        let original = std::fs::read(&path).unwrap();

        // 一時ファイルの長さの不一致を転送失敗として注入。選択先の内容と scratch の寿命を確認。
        let mut invalid = encode();
        let scratch = invalid.path().to_owned();
        invalid.len += 1;
        let save_as = || ExportTarget::SaveAs(path.clone());
        assert!(save_as().write(ExportData::Mp4(invalid)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(!scratch.exists());
        let done = save_as().write(ExportData::Mp4(encode())).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), done.size);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn export_result_follows_original_owner_at_dispatch() {
        for close_at in 0..3 {
            let mut owner = Some(Rc::new(()));
            let original = Rc::downgrade(owner.as_ref().unwrap());
            let file = crate::export::reserve_temp("gif").unwrap();
            let path = file.path().to_owned();
            if close_at == 0 {
                owner.take();
            }
            let (tx, rx) = mpsc::channel();
            assert!(
                tx.send(Encoded {
                    copy: true,
                    path: path.clone(),
                    written: Ok(Delivered {
                        temp: Some(file),
                        gif: Some(vec![]),
                        size: 0
                    }),
                    over: false,
                    reduced: None,
                    limit_tenths: 0
                })
                .is_ok()
            );
            if close_at == 1 {
                owner.take();
            }
            let (mut pins, mut trays) = (0, 0);
            let mut kept = None;
            dispatch_export(
                rx.try_recv().unwrap(),
                original.upgrade(),
                |_, mut e| {
                    pins += 1;
                    kept = e.written.as_mut().unwrap().temp.take();
                },
                |_| trays += 1,
            );
            assert_eq!((pins, trays), if close_at == 2 { (1, 0) } else { (0, 1) });
            assert_eq!(path.exists(), close_at == 2);
            drop(owner);
            drop(kept);
            assert!(!path.exists());
        }
    }

    #[test]
    fn closing_keeps_export_history_with_the_recording() {
        for (case, exported) in [
            ("saved", true),
            ("copied video", true),
            ("unsaved", false),
            ("failed export", false),
            ("copied frame", false),
        ] {
            let mut timeline = Timeline::new(vec![Duration::ZERO], Duration::from_secs(61));
            let closed = ClosedTimeline::take(&mut timeline, exported);
            assert_eq!(closed.timeline.total(), Duration::from_secs(61));
            assert_eq!(
                needs_confirm(true, closed.timeline.total(), closed.exported),
                !exported,
                "{case}",
            );
        }
    }

    #[test]
    fn confirm_only_long_unsaved_recordings() {
        let tick = Duration::from_millis(33);
        // (画面から録った, 長さ, 保存かコピーをした, 確かめる)
        let rows = [
            (true, CONFIRM_OVER, false, false),
            (true, CONFIRM_OVER + tick, false, true),
            (true, Duration::from_secs(4200), false, true),
            (true, CONFIRM_OVER + tick, true, false),
            (false, CONFIRM_OVER + tick, false, false),
        ];
        for (captured, total, exported, want) in rows {
            assert_eq!(
                needs_confirm(captured, total, exported),
                want,
                "{captured} {total:?} {exported}"
            );
        }
    }

    #[test]
    fn confirm_popup_geometry_follows_card() {
        // canvas t261210-0079 の B08: 幅 296、上 14・左右 16・下 16、説明は題の下 4 (上から 38)、
        // ボタンは高さ 32 で右に寄せて間 8、説明の下 12。見本の説明は 2 行 (32)、ボタンは 72 と 136。
        let (w, h, desc_top, [save, discard]) = confirm_geometry(32.0, 72, 136, 1.0);
        assert_eq!((w, desc_top), (296, 38));
        assert_eq!(
            discard,
            RECT {
                left: 144,
                top: 82,
                right: 280,
                bottom: 114
            }
        );
        assert_eq!(
            save,
            RECT {
                left: 64,
                top: 82,
                right: 136,
                bottom: 114
            }
        );
        assert_eq!(h, 130);
        // 150%: 各値が 1.5 倍。
        let (w, h, desc_top, [_, discard]) = confirm_geometry(48.0, 108, 204, 1.5);
        assert_eq!((w, h, desc_top, discard.right), (444, 195, 57, 420));
    }

    /// カード (VideoPin README「寸法と置き方」) の 100% の値と、150% でその 1.5 倍 (丸め ±1)。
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
            // DS「Odile」VideoPin の README「ツールバーの並び」: 注釈の左端は外形の左から 121、オプションは 170。
            near(layout[I_ANNOTATE].0, 121.0, "annotate x");
            near(layout[I_OPT].0, 170.0, "option x");
            near(layout[I_OPT].1, 32.0, "option w");
            near(toolbar_height(s), 40.0, "toolbar h");
            // 外形は DS の VideoPin のツールバーの 362 (拡大率のボタン 56 を含む。t261107-d93c) に、
            // 「元の位置と拡大率に戻す」のボタン (34) を足し、右クリックのメニューへ移した最前面のボタン (34) と
            // その前の区切り (15) を引いた 347。DS (version 56) も 347。
            // 150%: 区切り 3 つの 13 × 1.5 = 19.5 がそれぞれ 20 に丸まる。
            if s == 1.0 {
                near(bar_w, 347.0, "toolbar w");
            } else {
                assert_eq!(bar_w, 522);
            }
            // canvas「書き出しのサイズ指定」(2026-12-14 承認、ffd2a5a で区切り線の上下を広げた。`gen.js` の POP: 424 × 346、
            // 注意の行で 382。行は上から 42・86・142・186・230、区切り線は 130、セグメントは左 104 で右端 368、欄は左 288、
            // 鍵は左 376、予測の欄は上から 274)。
            // 音量の行 (音付きのピンの mp4) は上から 274 に入り、予測の欄から下が 44 下がる。
            for (msg, volume, h, pred_y, pred_h) in [
                (false, false, 346.0, 274.0, 56.0),
                (true, false, 382.0, 274.0, 92.0),
                (false, true, 390.0, 318.0, 56.0),
                (true, true, 426.0, 318.0, 92.0),
            ] {
                let lay = pop_layout(s, msg, volume);
                near(lay.w, 424.0, "popup w");
                near(lay.h, h, "popup h");
                near(lay.pred.top, pred_y, "pred y");
                near(lay.pred.left, 16.0, "pred x");
                near(lay.pred.right - lay.pred.left, 392.0, "pred w");
                near(lay.pred.bottom - lay.pred.top, pred_h, "pred h");
            }
            let lay = pop_layout(s, false, true);
            for (r, top, w) in lay
                .seg
                .iter()
                .zip([42.0, 86.0, 142.0, 186.0, 230.0])
                .zip([264.0, 176.0, 264.0, 176.0, 264.0])
                .map(|((r, t), w)| (r, t, w))
            {
                near(r.left, 104.0, "segment x");
                near(r.top, top, "segment y");
                near(r.right - r.left, w, "segment w");
                near(r.bottom - r.top, 32.0, "segment h");
            }
            let (vol_slider, vol_field) = lay.volume.unwrap();
            near(vol_slider.left, 104.0, "volume slider x");
            near(vol_slider.top, 274.0, "volume slider y");
            near(vol_slider.right - vol_slider.left, 176.0, "volume slider w");
            near(vol_slider.bottom - vol_slider.top, 32.0, "volume slider h");
            for (r, top) in [
                (lay.limit_field, 86.0),
                (lay.scale_field, 186.0),
                (vol_field, 274.0),
            ] {
                near(r.left, 288.0, "field x");
                near(r.top, top, "field y");
                near(r.right, 368.0, "field right");
                near(r.bottom - r.top, 32.0, "field h");
            }
            for (r, top) in [(lay.fps_lock, 142.0), (lay.scale_lock, 186.0)] {
                near(r.left, 376.0, "lock x");
                near(r.top, top, "lock y");
                near(r.right - r.left, 32.0, "lock w");
                near(r.bottom - r.top, 32.0, "lock h");
            }
            near(lay.rule.top, 130.0, "rule y");
            near(lay.rule.left, 16.0, "rule x");
            near(lay.rule.right - lay.rule.left, 392.0, "rule w");
        }
    }

    /// 書き出しのポップアップの欄 (`b3-d1`・`b4-d1`、Q15): 打った字を 1 字ずつ `push` し、確定 (`value`) した値。
    /// サイズ上限は 0.1 MB 単位で 0.1〜9999、倍率は 10〜100、音量は 0〜100 に寄せる。全角の数字と小数点も受ける。
    #[test]
    fn export_field_input() {
        for (f, typed, want) in [
            (Field::Limit, "0.5", Some(5)),
            (Field::Limit, "０．５", Some(5)),
            (Field::Limit, "10", Some(100)),
            (Field::Limit, "10000", Some(99_990)),
            (Field::Limit, "123456", Some(99_990)),
            (Field::Limit, "0", Some(1)),
            (Field::Limit, "1.25", Some(12)),
            (Field::Limit, "1..5", Some(15)),
            (Field::Limit, ".5", Some(5)),
            (Field::Limit, "2a", Some(20)),
            (Field::Limit, "", None),
            (Field::Limit, ".", None),
            (Field::Scale, "60", Some(60)),
            (Field::Scale, "5", Some(10)),
            (Field::Scale, "250", Some(100)),
            (Field::Scale, "1000", Some(100)),
            (Field::Scale, "7.5", Some(75)),
            (Field::Scale, "６０", Some(60)),
            (Field::Volume, "0", Some(0)),
            (Field::Volume, "5", Some(5)),
            (Field::Volume, "250", Some(100)),
            (Field::Volume, "7.5", Some(75)),
        ] {
            let buf = typed
                .chars()
                .fold(String::new(), |b, c| f.push(&b, c).unwrap_or(b));
            assert_eq!(f.value(&buf), want, "{f:?} {typed:?} -> {buf:?}");
        }
        assert_eq!(tenths_text(5), "0.5");
        assert_eq!(tenths_text(100), "10");
        assert_eq!(tenths_text(99_990), "9999");
    }

    /// 形式の既定: 録画は覚えた形式 (無ければ mp4)、GIF のファイルは GIF、動画のファイルは mp4。
    /// 開いたファイルは、覚えた形式によらず元の形式で始まる。`auto` と知らない値は覚えていない扱い。
    #[test]
    fn initial_format_by_origin() {
        for (captured, from_gif, v, want) in [
            (true, false, "auto", Format::Mp4),
            (true, false, "webm", Format::Mp4),
            (true, false, "gif", Format::Gif),
            (true, false, "mp4", Format::Mp4),
            (false, true, "auto", Format::Gif),
            (false, true, "mp4", Format::Gif),
            (false, false, "auto", Format::Mp4),
            (false, false, "gif", Format::Mp4),
        ] {
            assert_eq!(
                Format::initial(captured, from_gif, v),
                want,
                "captured {captured}, from_gif {from_gif}, {v}"
            );
        }
    }

    /// VideoPinAnnotate のカードの「寸法と置き方」(100% の px、トレイの左上から) と、通常モードの 72。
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
        // ループの印のトグルはその左 4 (左辺はトレイの右辺から 134)。
        assert_eq!(e.loops, r(426, 4, 448, 26));
        assert_eq!(n.loops, e.loops);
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
