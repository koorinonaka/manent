//! 内蔵 MCP サーバー (t261214-3c44)。設定でオンにすると、常駐が `http://127.0.0.1:<port>/mcp` で
//! MCP (Streamable HTTP、JSON の応答だけ) を受ける。エージェントは窓と UI の部品を一覧し、窓・部品・範囲を
//! 撮って静止画ピンにし、注釈を置き (`annotate`、t261214-774a)、そのピンを保存して閉じる。手順書やバグ報告の図を作るため。
//!
//! 輸送と JSON-RPC は liveback の `src/mcp.rs` (liveback の t261009-5ebd) を写した。共通の crate は作らない
//! (docs/design.md「位置づけ」)。`std::net` の手書きの HTTP/1.1 で、SSE も keep-alive も無い。
//! 1 接続を 1 スレッドで受ける。
//!
//! 信頼の境界: 待つのは loopback だけ。`Origin` が loopback でない要求は 403 (DNS rebinding)。
//! 引数はすべて検査し、誤りは `isError` の結果で返す。ファイルを消すツールも上書きするツールも無い。
//! 触れるピンは MCP が作ったものだけ (ID の表に在るもの)。
//!
//! 前半 (輸送・JSON-RPC・ツールの検査) は `Backend` の裏の物に触れない。テストは偽の `Backend` で回す。
//! 後半 (`Live` 以下) が本物: ピン・凍結・描画は UI スレッドの物なので、`WM_MCP` を `PostMessageW` で
//! 送って UI スレッドで実行する。UIA は呼び出しごとの専用スレッドで呼ぶ (`uia::list`)。

use std::cell::{Cell, RefCell};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};

use crate::annot::{DECOS, Deco, P, SIZES, Tool, WIDTHS};

/// 話せる MCP の版 (新しい順)。知らない版には先頭で答える。
const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// 1 要求の頭と本文の上限。
const MAX_HEAD: usize = 16 << 10;
const MAX_BODY: usize = 8 << 20;

/// 何も指定されないときの画像の幅の上限 (liveback と同じ。等倍の PNG は base64 で数 MB になる)。
const DEFAULT_MAX_WIDTH: u64 = 1280;
/// `list_elements` の件数と時間の上限。
const MAX_ELEMENTS: usize = 500;
const ELEMENT_BUDGET: Duration = Duration::from_secs(2);
/// 撮れる範囲の 1 辺の上限 (ピンのテクスチャの上限)。
const MAX_SIDE: i64 = 16384;

/// 画面の矩形 (物理 px)。`[x, y, w, h]`。
pub type Rect = [i32; 4];

/// 見えているトップレベル窓 (Manent 自身の窓は、キャプチャに写る物だけ)。
#[derive(Clone, Debug, PartialEq)]
pub struct Win {
    pub hwnd: isize,
    pub title: String,
    pub class: String,
    pub rect: Rect,
}

/// 窓の中の UI の部品。`depth` は窓そのものが 0。
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub depth: usize,
    pub kind: String,
    pub name: String,
    pub rect: Rect,
}

/// `capture` で出したピン。`png` は `width`×`height` に縮めた絵。
pub struct Shot {
    pub pin: u32,
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// 注釈を置く場所。`Pin` はピンの画像の px の点 (矢印・直線は始点と終点、矩形・楕円・モザイクは対角、
/// テキストは箱の左上、バッジは中心、ペンは通る点)。`Element` は部品の画面の矩形 (物理 px) で、
/// 2 つ目はバッジを部品の中心に置くか (偽なら左上の角)。
#[derive(Clone, Debug, PartialEq)]
pub enum Spot {
    Pin(Vec<P>),
    Element(Rect, bool),
}

/// `annotate` の注釈 1 つ (引数を検査した後)。省いた色・線幅・大きさ・装飾は UI スレッドがツールバーの
/// 既定 (`annot_edit::last()`) で埋める。
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub tool: Tool,
    pub spot: Spot,
    pub ink: Option<usize>,
    pub width: Option<f32>,
    pub size: Option<f32>,
    pub deco: Option<Deco>,
    pub fill: bool,
    pub number: Option<u32>,
    pub text: String,
}

/// `annotate` の結果。`png` は `width`×`height` に縮めた絵、`pin_size` はピンの画像 (注釈の座標の系)。
pub struct Drawn {
    pub placed: usize,
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub pin_size: (u32, u32),
}

/// ツールが読み書きする物。本物は `Live`、テストは偽物。
pub trait Backend: Send + Sync {
    /// 見えているトップレベル窓を Z 順 (手前から) で。
    fn windows(&self) -> Result<Vec<Win>, String>;
    /// 窓の中の部品を幅優先で。2 つ目は、上限で打ち切ったか。
    fn elements(&self, hwnd: isize) -> Result<(Vec<Part>, bool), String>;
    /// `hwnd` より手前にあり、`rect` に重なるほかのアプリの窓。
    fn overlapped_by(&self, hwnd: isize, rect: Rect) -> Vec<Win>;
    /// 範囲を撮って、その位置に等倍の静止画ピンを出す。返す絵は幅 `max_width` 以下に縮める。
    fn capture(&self, rect: Rect, max_width: u32) -> Result<Shot, String>;
    /// MCP のピンを設定の保存先に PNG で書き、フルパスを返す。`stem` は検査済みの名前 (拡張子なし)。
    fn save(&self, pin: u32, stem: Option<&str>) -> Result<String, String>;
    /// MCP のピンを閉じる。
    fn close_pin(&self, pin: u32) -> Result<(), String>;
    /// MCP のピンに注釈を 1 手で置き、焼き込んだ絵を幅 `max_width` 以下に縮めて返す。
    fn annotate(
        &self,
        pin: u32,
        marks: Vec<Mark>,
        replace: bool,
        max_width: u32,
    ) -> Result<Drawn, String>;
    /// MCP のピンの絵 (注釈を合成した物) の文字。文字が無ければ空。
    fn read_text(&self, pin: u32) -> Result<String, String>;
}

/// 待ち受け中のサーバー。Drop で受け付けを止め、ポートを返す。答えている途中の要求は自分のスレッドで終わる。
pub struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    /// `127.0.0.1:port` で待つ。ポートが使用中なら Err。
    pub fn start(port: u16, backend: Arc<dyn Backend>) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let accept = std::thread::Builder::new()
            .name("mcp-server".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let backend = backend.clone();
                    let _ = std::thread::Builder::new()
                        .name("mcp-connection".into())
                        .spawn(move || connection(stream, &*backend));
                }
            })?;
        Ok(Self {
            addr,
            stop,
            accept: Some(accept),
        })
    }

    #[cfg(test)]
    pub fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // `accept` は待ち続けるので、自分で 1 本つないで旗を見せる。つながったときだけ join する:
        // 戻った時点でポートは空く (オフからオンで使用中にならない)。つながらなければ待たない。
        if TcpStream::connect_timeout(&self.addr, Duration::from_secs(1)).is_ok()
            && let Some(accept) = self.accept.take()
        {
            let _ = accept.join();
        }
    }
}

fn connection(stream: TcpStream, backend: &dyn Backend) -> io::Result<()> {
    // 何も送らない相手にスレッドを持たせ続けない。
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let (status, body) = route(&mut reader, backend);
    respond(stream, status, &body)
}

/// 1 要求を読んで (HTTP の状態, 本文) を返す。
fn route(reader: &mut impl BufRead, backend: &dyn Backend) -> (u16, String) {
    let (method, path, headers) = match read_head(reader) {
        Ok(head) => head,
        Err(status) => return (status, String::new()),
    };
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let len = header("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if len > MAX_BODY {
        return (413, String::new());
    }
    // 本文を読んでから決める: 読まずに閉じると Windows は RST を返し、相手に状態が届かない。
    let mut body = vec![0; len];
    if reader.read_exact(&mut body).is_err() {
        return (400, String::new());
    }
    if path.split('?').next() != Some("/mcp") {
        return (404, String::new());
    }
    if !origin_allowed(header("origin")) {
        return (403, String::new());
    }
    if method != "POST" {
        // GET (SSE) も DELETE (セッションの終わり) も受けない。405 は仕様が許す。
        return (405, String::new());
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        let err = json!({"jsonrpc": "2.0", "id": null,
            "error": {"code": -32700, "message": "parse error"}});
        return (400, err.to_string());
    };
    // notification (id なし) と応答は受け取るだけ。
    if !msg.is_object()
        || msg.get("id").is_none()
        || msg.get("result").is_some()
        || msg.get("error").is_some()
    {
        return (202, String::new());
    }
    (200, dispatch(&msg, backend).to_string())
}

type Head = (String, String, Vec<(String, String)>);

/// 要求の行とヘッダ。壊れていれば 400、`MAX_HEAD` を超えたら 413。
fn read_head(reader: &mut impl BufRead) -> Result<Head, u16> {
    let mut total = 0;
    let mut line = String::new();
    let mut next = |line: &mut String| -> Result<(), u16> {
        line.clear();
        total += reader.read_line(line).map_err(|_| 400u16)?;
        if total > MAX_HEAD {
            return Err(413);
        }
        if line.is_empty() { Err(400) } else { Ok(()) }
    };
    next(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or(400u16)?.to_owned();
    let path = parts.next().ok_or(400u16)?.to_owned();
    let mut headers = Vec::new();
    loop {
        next(&mut line)?;
        let l = line.trim_end();
        if l.is_empty() {
            return Ok((method, path, headers));
        }
        let (k, v) = l.split_once(':').ok_or(400u16)?;
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
    }
}

fn respond(mut stream: TcpStream, status: u16, body: &str) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Payload Too Large",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if status == 405 {
        head.push_str("Allow: POST\r\n");
    }
    if !body.is_empty() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    // 413 で本文を読み残したまま閉じると RST になり、相手に状態が届かないことがある。送り終えたことを伝えてから、
    // 残りを少しだけ読み捨てる。
    if status == 413 {
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = io::copy(&mut (&stream).take(MAX_BODY as u64), &mut io::sink());
    }
    Ok(())
}

/// `Origin` が無い (ブラウザでない) か、loopback の http。
pub fn origin_allowed(origin: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    ["http://127.0.0.1", "http://localhost"]
        .iter()
        .any(|host| match origin.strip_prefix(host) {
            Some("") => true,
            Some(rest) => rest
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
            None => false,
        })
}

// ---- JSON-RPC ----

/// JSON-RPC の要求 1 つに答える。
pub fn dispatch(msg: &Value, backend: &dyn Backend) -> Value {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => Ok(initialize(msg)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => Ok(call(msg.get("params"), backend)),
        _ => Err(format!("method not found: {method}")),
    };
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(message) => json!({"jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": message}}),
    }
}

fn initialize(msg: &Value) -> Value {
    let asked = msg["params"]["protocolVersion"].as_str();
    let version = asked
        .filter(|v| VERSIONS.contains(v))
        .unwrap_or(VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "manent", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "Manent pins screenshots on the Windows desktop. With these tools you \
             list the visible windows and the UI elements inside one, capture a window, an \
             element or a screen rectangle as a still pin (you get the pin's id and a PNG), \
             annotate it (numbered badges, boxes, arrows, text, mosaic...), read the text in it, \
             save that pin as a PNG into the folder set in Manent's settings, and close it. Coordinates are \
             physical screen pixels, except annotate's, which are pixels of the full-size pin \
             image. You can only touch pins made through \
             these tools; nothing here deletes or overwrites a file.",
    })
}

fn call(params: Option<&Value>, backend: &dyn Backend) -> Value {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let args = params
        .and_then(|p| p.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let text = |value: Value| json!([{ "type": "text", "text": value.to_string() }]);
    let out = match name {
        "list_elements" => list_elements(backend, &args).map(text),
        "capture" => capture(backend, &args),
        "save" => save(backend, &args).map(text),
        "close_pin" => close_pin(backend, &args).map(text),
        "annotate" => annotate(backend, &args),
        "read_text" => read_text(backend, &args).map(text),
        _ => Err(format!("unknown tool: {name}")),
    };
    let (content, is_error) = match out {
        Ok(content) => (content, false),
        Err(message) => (json!([{ "type": "text", "text": message }]), true),
    };
    json!({ "content": content, "isError": is_error })
}

fn rect_json(r: Rect) -> Value {
    json!(r)
}

fn hwnd_text(hwnd: isize) -> String {
    format!("0x{:x}", hwnd as usize)
}

fn hwnd_value(text: &str) -> Option<isize> {
    let hex = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    usize::from_str_radix(hex, 16).ok().map(|v| v as isize)
}

/// 部品の ID の表: 直前の `list_elements` (`window` あり) が振った ID → (窓, 矩形)。次の呼び出しで振り直す。
static ELEMENTS: Mutex<Vec<(isize, Rect)>> = Mutex::new(Vec::new());

/// `window` の hwnd が今見えている窓なら、その窓。
fn window_of(backend: &dyn Backend, args: &Value) -> Result<Win, String> {
    let text = args
        .get("window")
        .and_then(Value::as_str)
        .ok_or("`window` must be a string hwnd such as \"0x1a2b\"")?;
    let hwnd = hwnd_value(text.trim())
        .ok_or("`window` must be a hexadecimal hwnd such as \"0x1a2b\" from list_elements")?;
    backend
        .windows()?
        .into_iter()
        .find(|w| w.hwnd == hwnd)
        .ok_or_else(|| {
            format!("window {text} is not a visible window (it may be minimized or closed); call list_elements")
        })
}

fn win_json(w: &Win) -> Value {
    json!({ "hwnd": hwnd_text(w.hwnd), "title": w.title, "class": w.class, "rect": rect_json(w.rect) })
}

fn list_elements(backend: &dyn Backend, args: &Value) -> Result<Value, String> {
    if args.get("window").is_none_or(Value::is_null) {
        let windows: Vec<Value> = backend.windows()?.iter().map(win_json).collect();
        return Ok(json!({ "windows": windows }));
    }
    let win = window_of(backend, args)?;
    let (parts, truncated) = backend.elements(win.hwnd)?;
    let mut table = ELEMENTS.lock().map_err(|_| "element table is poisoned")?;
    table.clear();
    let elements: Vec<Value> = parts
        .iter()
        .map(|p| {
            table.push((win.hwnd, p.rect));
            json!({
                "id": table.len(),
                "depth": p.depth,
                "type": p.kind,
                "name": p.name,
                "rect": rect_json(p.rect),
            })
        })
        .collect();
    Ok(json!({ "window": win_json(&win), "elements": elements, "truncated": truncated }))
}

fn whole(args: &Value, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be a whole number")),
    }
}

fn pin_arg(args: &Value) -> Result<u32, String> {
    whole(args, "pin")?
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| "`pin` (a pin id from capture) is required".to_string())
}

/// 撮る範囲と、重なりを調べる窓 (範囲の指定なら無い)。
fn target(backend: &dyn Backend, args: &Value) -> Result<(Rect, Option<isize>), String> {
    let given: Vec<&str> = ["window", "element", "rect"]
        .into_iter()
        .filter(|k| args.get(*k).is_some_and(|v| !v.is_null()))
        .collect();
    match given.as_slice() {
        ["window"] => {
            let win = window_of(backend, args)?;
            Ok((win.rect, Some(win.hwnd)))
        }
        ["element"] => {
            let id = whole(args, "element")?.unwrap_or(0);
            let table = ELEMENTS.lock().map_err(|_| "element table is poisoned")?;
            let (hwnd, rect) = usize::try_from(id)
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| table.get(i).copied())
                .ok_or_else(|| {
                    format!("element {id} is not in the last list_elements result; list again")
                })?;
            Ok((rect, Some(hwnd)))
        }
        ["rect"] => {
            let nums: Option<Vec<i64>> = args["rect"]
                .as_array()
                .filter(|a| a.len() == 4)
                .map(|a| a.iter().filter_map(Value::as_i64).collect());
            let Some([x, y, w, h]) = nums.as_deref().and_then(|n| <[i64; 4]>::try_from(n).ok())
            else {
                return Err("`rect` must be [x, y, width, height] in whole screen pixels".into());
            };
            if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
                return Err(format!(
                    "`rect` width and height must be 1 to {MAX_SIDE} pixels"
                ));
            }
            // 右下も i32 に収まること (足し算は i32 の範囲で検査する。i64 の端の値で溢れない)。
            let fits = |p: i64, d: i64| {
                i32::try_from(p)
                    .ok()
                    .and_then(|p| p.checked_add(d as i32))
                    .is_some()
            };
            if !fits(x, w) || !fits(y, h) {
                return Err("`rect` is outside the screen coordinates".into());
            }
            let r = [x as i32, y as i32, w as i32, h as i32];
            Ok((r, None))
        }
        _ => Err("pass exactly one of `window`, `element` or `rect`".into()),
    }
}

fn max_width(args: &Value) -> Result<u32, String> {
    Ok(match whole(args, "max_width")? {
        None => DEFAULT_MAX_WIDTH,
        Some(w) => u64::try_from(w)
            .ok()
            .filter(|w| (1..=u32::MAX as u64).contains(w))
            .ok_or("`max_width` must be a positive whole number of pixels")?,
    } as u32)
}

fn png_part(png: &[u8]) -> Value {
    json!({ "type": "image", "data": base64::engine::general_purpose::STANDARD.encode(png), "mimeType": "image/png" })
}

fn capture(backend: &dyn Backend, args: &Value) -> Result<Value, String> {
    let max_width = max_width(args)?;
    let (rect, hwnd) = target(backend, args)?;
    // 重なりは撮る前に調べる (撮った後は、出したピンが手前にある。ピンは自分の窓なので数えないが、順は崩さない)。
    let over: Vec<Value> = hwnd
        .map(|h| backend.overlapped_by(h, rect))
        .unwrap_or_default()
        .iter()
        .map(|w| json!({ "hwnd": hwnd_text(w.hwnd), "title": w.title }))
        .collect();
    let shot = backend.capture(rect, max_width)?;
    let info = json!({
        "pin": shot.pin,
        "rect": rect_json(rect),
        "width": shot.width,
        "height": shot.height,
        "overlapped_by": over,
    });
    Ok(json!([png_part(&shot.png), { "type": "text", "text": info.to_string() }]))
}

/// `annotate` の `type` の名前、道具、その種類だけが受ける引数 (`type`・`ink`・`width` はどれも受ける)。
const KINDS: [(&str, Tool, &[&str]); 9] = [
    ("arrow", Tool::Arrow, &["from", "to"]),
    ("line", Tool::Line, &["from", "to"]),
    ("rect", Tool::Rect, &["rect", "element", "fill"]),
    ("ellipse", Tool::Ellipse, &["rect", "element", "fill"]),
    ("text", Tool::Text, &["at", "text", "size", "deco"]),
    ("badge", Tool::Badge, &["at", "element", "anchor", "number"]),
    ("pen", Tool::Pen, &["points"]),
    ("highlighter", Tool::Highlighter, &["points"]),
    ("mosaic", Tool::Mosaic, &["rect", "element"]),
];
/// `annot::INKS` の並び。
const INK_NAMES: [&str; 7] = ["red", "orange", "yellow", "green", "blue", "black", "white"];
const DECO_NAMES: [&str; 3] = ["none", "outline", "box"];
/// 1 回の `annotate` で置ける数と、ペン 1 本の点の数の上限。
const MAX_MARKS: usize = 200;
const MAX_POINTS: usize = 10_000;
/// 座標の絶対値の上限 (ピンの画像の px)。
const MAX_COORD: f64 = 1e6;
/// 指定できる番号の上限 (バッジの円に収まる桁)。
const MAX_NUMBER: i64 = 9999;

fn point(v: &Value, key: &str) -> Result<P, String> {
    let bad = || format!("`{key}` must be [x, y] in pin image pixels");
    let a = v.as_array().filter(|a| a.len() == 2).ok_or_else(bad)?;
    let n = |v: &Value| {
        v.as_f64()
            .filter(|n| n.is_finite() && n.abs() <= MAX_COORD)
            .map(|n| n as f32)
    };
    Ok((n(&a[0]).ok_or_else(bad)?, n(&a[1]).ok_or_else(bad)?))
}

/// 表の値から選ぶ数 (`width`・`size`)。省けば None。
fn pick(m: &Value, key: &str, table: &[u32]) -> Result<Option<f32>, String> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| table.iter().any(|t| u64::from(*t) == *n))
            .map(|n| Some(n as f32))
            .ok_or_else(|| format!("`{key}` must be one of {table:?}")),
    }
}

fn name_of(m: &Value, key: &str, names: &[&str]) -> Result<Option<usize>, String> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .and_then(|s| names.iter().position(|n| *n == s))
            .map(Some)
            .ok_or_else(|| format!("`{key}` must be one of {}", names.join(", "))),
    }
}

/// 注釈 1 つの引数を検査する。`elements` は直前の `list_elements` の ID の表。
fn mark(m: &Value, elements: &[(isize, Rect)]) -> Result<Mark, String> {
    let obj = m.as_object().ok_or("must be an object")?;
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or("`type` is required")?;
    let names: Vec<&str> = KINDS.iter().map(|k| k.0).collect();
    let &(_, tool, keys) = KINDS
        .iter()
        .find(|k| k.0 == ty)
        .ok_or_else(|| format!("unknown type {ty:?}; use one of {}", names.join(", ")))?;
    if let Some(k) = obj
        .keys()
        .find(|k| !["type", "ink", "width"].contains(&k.as_str()) && !keys.contains(&k.as_str()))
    {
        return Err(format!("`{k}` does not apply to {ty}"));
    }
    let given = |k: &str| obj.get(k).is_some_and(|v| !v.is_null());
    let spot = match tool {
        Tool::Arrow | Tool::Line => {
            Spot::Pin(vec![point(&m["from"], "from")?, point(&m["to"], "to")?])
        }
        Tool::Text => Spot::Pin(vec![point(&m["at"], "at")?]),
        Tool::Pen | Tool::Highlighter => {
            let pts = m["points"]
                .as_array()
                .filter(|a| (2..=MAX_POINTS).contains(&a.len()))
                .ok_or_else(|| {
                    format!("`points` must be 2 to {MAX_POINTS} [x, y] points in pin image pixels")
                })?;
            Spot::Pin(
                pts.iter()
                    .map(|p| point(p, "points"))
                    .collect::<Result<_, _>>()?,
            )
        }
        _ => {
            let own = if tool == Tool::Badge { "at" } else { "rect" };
            match (given(own), given("element")) {
                (true, false) if tool == Tool::Badge => {
                    if given("anchor") {
                        return Err("`anchor` applies only with `element`".into());
                    }
                    Spot::Pin(vec![point(&m["at"], "at")?])
                }
                (true, false) => {
                    let bad = || "`rect` must be [x, y, width, height] in pin image pixels";
                    let r = m["rect"]
                        .as_array()
                        .filter(|a| a.len() == 4)
                        .ok_or_else(bad)?;
                    let (x, y) = point(&json!([r[0], r[1]]), "rect").map_err(|_| bad())?;
                    let (w, h) = point(&json!([r[2], r[3]]), "rect").map_err(|_| bad())?;
                    Spot::Pin(vec![(x, y), (x + w, y + h)])
                }
                (false, true) => {
                    let id = whole(m, "element")?.unwrap_or(0);
                    let (_, rect) = usize::try_from(id)
                        .ok()
                        .and_then(|i| i.checked_sub(1))
                        .and_then(|i| elements.get(i).copied())
                        .ok_or_else(|| {
                            format!(
                                "element {id} is not in the last list_elements result; list again"
                            )
                        })?;
                    let center = match name_of(m, "anchor", &["top_left", "center"])? {
                        None | Some(0) => false,
                        Some(_) => true,
                    };
                    Spot::Element(rect, center)
                }
                _ => return Err(format!("pass exactly one of `{own}` or `element`")),
            }
        }
    };
    let text = match tool {
        Tool::Text => m["text"]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .ok_or("`text` must be a non-empty string")?
            .to_owned(),
        _ => String::new(),
    };
    let number = match whole(m, "number")? {
        None => None,
        Some(n) if (1..=MAX_NUMBER).contains(&n) => Some(n as u32),
        Some(_) => return Err(format!("`number` must be 1 to {MAX_NUMBER}")),
    };
    let fill = match m.get("fill") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or("`fill` must be true or false")?,
    };
    Ok(Mark {
        tool,
        spot,
        ink: name_of(m, "ink", &INK_NAMES)?,
        width: pick(m, "width", &WIDTHS)?,
        size: pick(m, "size", &SIZES)?,
        deco: name_of(m, "deco", &DECO_NAMES)?.map(|i| DECOS[i]),
        fill,
        number,
        text,
    })
}

/// 部品の画面の矩形を、撮った矩形 `cap` (画面の物理 px) のピンの画像の px にする: 重なる分に切り詰め、
/// `cap` の左上を引く。このプロセスは per-monitor DPI v2 で、撮った絵も等倍なので拡大率は掛けない。
/// 重ならなければ None。
pub fn to_pin(r: Rect, cap: Rect) -> Option<(P, P)> {
    let [x, y, w, h] = r.map(i64::from);
    let [cx, cy, cw, ch] = cap.map(i64::from);
    let (l, t) = (x.max(cx), y.max(cy));
    let (rr, b) = ((x + w).min(cx + cw), (y + h).min(cy + ch));
    (l < rr && t < b).then(|| {
        (
            ((l - cx) as f32, (t - cy) as f32),
            ((rr - cx) as f32, (b - cy) as f32),
        )
    })
}

fn annotate(backend: &dyn Backend, args: &Value) -> Result<Value, String> {
    let pin = pin_arg(args)?;
    let max_width = max_width(args)?;
    let replace = match args.get("replace") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or("`replace` must be true or false")?,
    };
    let list = args
        .get("annotations")
        .and_then(Value::as_array)
        .filter(|a| (1..=MAX_MARKS).contains(&a.len()))
        .ok_or_else(|| format!("`annotations` must be an array of 1 to {MAX_MARKS} items"))?;
    let marks = {
        let table = ELEMENTS.lock().map_err(|_| "element table is poisoned")?;
        list.iter()
            .enumerate()
            .map(|(i, m)| mark(m, &table).map_err(|e| format!("annotations[{i}]: {e}")))
            .collect::<Result<Vec<_>, _>>()?
    };
    let drawn = backend.annotate(pin, marks, replace, max_width)?;
    let info = json!({
        "pin": pin,
        "placed": drawn.placed,
        "width": drawn.width,
        "height": drawn.height,
        "pin_width": drawn.pin_size.0,
        "pin_height": drawn.pin_size.1,
    });
    Ok(json!([png_part(&drawn.png), { "type": "text", "text": info.to_string() }]))
}

/// `save` の名前を検査して、拡張子を除いた名前を返す。直さずに拒む (同じ PC のどのプロセスも呼べる口なので)。
/// 区切り (`\` `/` `:`)・`..`・使えない字・制御文字・Windows の予約名・空・末尾の `.` と空白を拒む。
/// 末尾の `.png` (大小を問わない) は外す。拡張子は `.png` に固定する。
pub fn check_name(name: &str) -> Result<String, String> {
    let stem = match name.len().checked_sub(4) {
        Some(i) if name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".png") => &name[..i],
        _ => name,
    };
    let refuse = || {
        format!(
            "`name` {name:?} is not a plain file name: no path separators, `..`, \
             reserved names (CON, NUL, COM1...), control characters or * ? \" < > |"
        )
    };
    if stem.contains("..") || crate::export::sanitize(stem).as_deref() != Some(stem) {
        return Err(refuse());
    }
    Ok(stem.to_owned())
}

fn save(backend: &dyn Backend, args: &Value) -> Result<Value, String> {
    let pin = pin_arg(args)?;
    let stem = match args.get("name") {
        None | Some(Value::Null) => None,
        Some(v) => Some(check_name(v.as_str().ok_or("`name` must be a string")?)?),
    };
    let path = backend.save(pin, stem.as_deref())?;
    Ok(json!({ "pin": pin, "path": path }))
}

fn close_pin(backend: &dyn Backend, args: &Value) -> Result<Value, String> {
    let pin = pin_arg(args)?;
    backend.close_pin(pin)?;
    Ok(json!({ "pin": pin, "closed": true }))
}

fn read_text(backend: &dyn Backend, args: &Value) -> Result<Value, String> {
    let pin = pin_arg(args)?;
    Ok(json!({ "pin": pin, "text": backend.read_text(pin)? }))
}

fn tools() -> Value {
    json!([
        {
            "name": "list_elements",
            "description": "Without arguments: the visible top-level windows, front to back, each \
                 with hwnd (\"0x...\"), title, class and rect. With window: the UI Automation \
                 elements inside that window, breadth first, each with an id, depth (the window \
                 is 0), type, name and rect. At most 500 elements or 2 seconds; truncated is true \
                 when it stopped early. Element ids are valid only until the next call with a \
                 window. Every rect is [x, y, width, height] in physical screen pixels.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": { "type": "string", "description": "An hwnd from list_elements, such as \"0x1a2b\"." }
                },
            },
        },
        {
            "name": "capture",
            "description": "Capture a window, an element or a screen rectangle exactly as it is on \
                 screen now, and show it as a still pin at the same place (the window's own \
                 stacking is not changed, so a window in front of it is captured too). Pass \
                 exactly one of window, element or rect. Returns the PNG scaled down (never up) \
                 to at most max_width pixels wide, and a text part with the pin id, the captured \
                 rect, the PNG's width and height and overlapped_by: the other windows in front \
                 that overlap a window or element target. Bring the window to the front and \
                 capture again if overlapped_by is not empty.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window": { "type": "string", "description": "An hwnd from list_elements." },
                    "element": { "type": "integer", "description": "An element id from the last list_elements with a window." },
                    "rect": {
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "[x, y, width, height] in physical screen pixels."
                    },
                    "max_width": { "type": "integer", "description": "Largest width of the returned PNG in pixels. Default 1280. The PNG is scaled in whole percent steps down to 1%, so a max_width under 1% of the capture width is exceeded. The pin itself stays at full size." }
                },
            },
        },
        {
            "name": "save",
            "description": "Save a pin made by capture as a PNG at full size into the save folder \
                 set in Manent's settings, and return its full path. An existing file is never \
                 overwritten: a taken name gets \" (2)\", \" (3)\"... Without name, the file is \
                 named by the settings' name template.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pin": { "type": "integer", "description": "A pin id from capture." },
                    "name": { "type": "string", "description": "A plain file name; .png is added. No folders." }
                },
                "required": ["pin"],
            },
        },
        {
            "name": "close_pin",
            "description": "Close a pin made by capture. It does not go to the tray's list of \
                 closed pins to reopen.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pin": { "type": "integer", "description": "A pin id from capture." }
                },
                "required": ["pin"],
            },
        },
        {
            "name": "annotate",
            "description": "Draw annotations on a pin made by capture, as one undo step, and return \
                 the annotated image (scaled down to at most max_width pixels wide) and a text part \
                 with placed, the PNG's width and height, and pin_width and pin_height. Coordinates \
                 are pixels of the full-size pin image (origin at its top-left corner), not of the \
                 scaled PNG: multiply what you measure on the PNG by pin_width / width. Prefer \
                 element: a badge goes on the element's top-left corner (anchor center to put it \
                 in the middle), and a rect, ellipse or mosaic covers the element, clipped to the \
                 pin. Badges without number continue the pin's numbering; a number must be at \
                 least the next one, because numbers never repeat on a pin. replace: true removes \
                 the pin's annotations first (still one undo step); use it to redo a result. \
                 Omitted ink, width, size and deco take the toolbar's current defaults; fill is \
                 false. A pin in annotation mode is refused.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pin": { "type": "integer", "description": "A pin id from capture." },
                    "replace": { "type": "boolean", "description": "Remove the pin's annotations before drawing these." },
                    "max_width": { "type": "integer", "description": "Largest width of the returned PNG in pixels. Default 1280." },
                    "annotations": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_MARKS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": { "type": "string", "enum": KINDS.map(|k| k.0) },
                                "ink": { "type": "string", "enum": INK_NAMES },
                                "width": { "type": "integer", "enum": WIDTHS, "description": "Line width; a badge's size and a mosaic's cell also follow it." },
                                "size": { "type": "integer", "enum": SIZES, "description": "text: font size." },
                                "deco": { "type": "string", "enum": DECO_NAMES, "description": "text: outline or background box." },
                                "fill": { "type": "boolean", "description": "rect, ellipse: fill with the ink." },
                                "element": { "type": "integer", "description": "badge, rect, ellipse, mosaic: an element id from the last list_elements with a window." },
                                "anchor": { "type": "string", "enum": ["top_left", "center"], "description": "badge with element: where its center goes. Default top_left." },
                                "number": { "type": "integer", "minimum": 1, "maximum": MAX_NUMBER, "description": "badge: the number to show." },
                                "rect": { "type": "array", "items": { "type": "number" }, "minItems": 4, "maxItems": 4, "description": "rect, ellipse, mosaic: [x, y, width, height]." },
                                "at": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2, "description": "badge: center [x, y]. text: top-left [x, y]." },
                                "from": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2, "description": "arrow, line: start [x, y]." },
                                "to": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2, "description": "arrow, line: end [x, y]; an arrow's head is here." },
                                "points": { "type": "array", "items": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 }, "minItems": 2, "description": "pen, highlighter: [[x, y], ...]." },
                                "text": { "type": "string", "description": "text: the words to write." }
                            },
                            "required": ["type"],
                        },
                    },
                },
                "required": ["pin", "annotations"],
            },
        },
        {
            "name": "read_text",
            "description": "Read all the text in a pin made by capture with the OCR built into \
                 Windows, and return it as text: one line per row on screen, top to bottom, \
                 separated by \\r\\n; an empty string when no text is found. It reads the pin at \
                 full size with its annotations drawn in, so what a mosaic covers is not read. \
                 Expect mistakes in look-alike characters, symbols and icons. Fails when Windows \
                 has no language installed that can read text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pin": { "type": "integer", "description": "A pin id from capture." }
                },
                "required": ["pin"],
            },
        },
    ])
}

// ---- 本物の Backend (UI スレッドと UIA) ----

/// 設定の行に出す待ち受けの状態。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Line {
    Off,
    Listening(u16),
    Taken(u16),
}

thread_local! {
    /// 待ち受け中のサーバー (UI スレッド)。
    static SERVER: RefCell<Option<Server>> = const { RefCell::new(None) };
    static LINE: Cell<Line> = const { Cell::new(Line::Off) };
    /// MCP が作ったピン: (ID, 窓, 撮った矩形)。UI スレッドだけが触る。人が閉じたら `pin_destroyed` が外す。
    static PINS: RefCell<Vec<(u32, isize, Rect)>> = const { RefCell::new(Vec::new()) };
    static NEXT_PIN: Cell<u32> = const { Cell::new(1) };
    /// `close_pin` が閉じている最中の窓 (閉じたピンの列に積まない)。
    static QUIET: Cell<isize> = const { Cell::new(0) };
}

/// 設定に合わせてサーバーを立てるか止める (UI スレッド)。いつも先に止める: 使用中だったポートも、
/// オフからオンでもう一度取りに行く。
pub fn apply() {
    SERVER.with(|s| s.borrow_mut().take());
    let st = crate::settings();
    let port = st.mcp_port.max(1024);
    let line = if !st.mcp_enabled {
        Line::Off
    } else {
        match Server::start(port, Arc::new(Live)) {
            Ok(server) => {
                SERVER.with(|s| *s.borrow_mut() = Some(server));
                Line::Listening(port)
            }
            Err(e) => {
                eprintln!("mcp: port {port} could not be bound: {e}");
                Line::Taken(port)
            }
        }
    };
    eprintln!("mcp: {line:?}");
    LINE.set(line);
}

pub fn line() -> Line {
    LINE.get()
}

/// ピンの WM_DESTROY から (UI スレッド)。表から外し、`close_pin` が閉じたピンなら真。
pub fn pin_destroyed(hwnd: windows::Win32::Foundation::HWND) -> bool {
    let h = hwnd.0 as isize;
    PINS.with(|p| {
        if let Ok(mut p) = p.try_borrow_mut() {
            p.retain(|x| x.1 != h);
        }
    });
    QUIET.get() == h
}

struct Live;

enum Job {
    Capture(Rect, u32),
    Save(u32, Option<String>),
    Close(u32),
    Annotate(u32, Vec<Mark>, bool, u32),
    TextImage(u32),
}

enum Done {
    Shot(Shot),
    Saved(String),
    Closed,
    Drawn(Drawn),
    Image(crate::capture::Image),
}

struct Call {
    job: Job,
    answer: std::sync::mpsc::Sender<Result<Done, String>>,
}

/// UI スレッドが答えるまで待つ上限。過ぎたら、遅れて答えた分は捨てる。
const UI_WAIT: Duration = Duration::from_secs(60);

/// UI スレッドで `job` を実行して待つ。`SendMessageW` でなく `PostMessageW` で渡す: 送られた
/// メッセージ (入力の同期の呼び出し) を処理している間は、COM の外への呼び出しが
/// `RPC_E_CANTCALLOUT_ININPUTSYNCCALL` (0x8001010D) で断られ、凍結 (`capture::freeze`) が失敗する
/// (2026-12-14 の実機の検証)。`lparam` は箱に入れた `Call` で、受け手が箱を引き取る。
fn on_ui(job: Job) -> Result<Done, String> {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    let (answer, rx) = std::sync::mpsc::channel();
    let call = Box::into_raw(Box::new(Call { job, answer }));
    let posted = unsafe {
        PostMessageW(
            Some(crate::tray_hwnd()),
            crate::WM_MCP,
            WPARAM(0),
            LPARAM(call as isize),
        )
    };
    if posted.is_err() {
        // 届かなかった箱は自分で捨てる。
        drop(unsafe { Box::from_raw(call) });
        return Err("Manent is closing".into());
    }
    // 終わりかけで窓が先に消えると、箱は捨てられないまま残る (プロセスの終わりなので放っておく)。
    rx.recv_timeout(UI_WAIT)
        .unwrap_or_else(|_| Err("Manent did not answer".into()))
}

/// `WM_MCP` の受け手 (UI スレッド)。
pub fn on_message(
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    let call = unsafe { Box::from_raw(lparam.0 as *mut Call) };
    // 待ち手が諦めた (`UI_WAIT` を過ぎた) 後に撮れたピンは、ID がエージェントに届かず閉じられない。ここで閉じる。
    if let Err(std::sync::mpsc::SendError(Ok(Done::Shot(shot)))) = call.answer.send(run(&call.job))
    {
        let _ = run(&Job::Close(shot.pin));
    }
    windows::Win32::Foundation::LRESULT(0)
}

fn pin_hwnd(pin: u32) -> Result<windows::Win32::Foundation::HWND, String> {
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;
    let found = PINS.with(|p| {
        p.try_borrow()
            .ok()
            .and_then(|p| p.iter().find(|x| x.0 == pin).map(|x| x.1))
    });
    let hwnd = windows::Win32::Foundation::HWND(
        found.ok_or_else(|| format!("pin {pin} is not an open pin made by capture"))? as *mut _,
    );
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return Err(format!("pin {pin} is not an open pin made by capture"));
    }
    Ok(hwnd)
}

fn run(job: &Job) -> Result<Done, String> {
    match job {
        Job::Capture(r, max_width) => {
            if crate::overlay::active() || crate::record::active() || crate::countdown::active() {
                return Err(
                    "Manent is busy (selecting a range or recording); try again later".into(),
                );
            }
            let rect = windows::Win32::Foundation::RECT {
                left: r[0],
                top: r[1],
                right: r[0] + r[2],
                bottom: r[1] + r[3],
            };
            let shots =
                crate::capture::freeze(false).map_err(|e| format!("capture failed: {e}"))?;
            let image = crate::capture::crop(&shots, rect);
            drop(shots);
            let (png, width, height) = small_png(&image, *max_width)?;
            let hwnd =
                crate::pin::create_quiet(image, rect).map_err(|e| format!("pin failed: {e}"))?;
            let id = NEXT_PIN.get();
            NEXT_PIN.set(id + 1);
            PINS.with(|p| {
                p.try_borrow_mut()
                    .map(|mut p| p.push((id, hwnd.0 as isize, *r)))
                    .map_err(|_| "Manent is busy; try again".to_string())
            })?;
            Ok(Done::Shot(Shot {
                pin: id,
                png,
                width,
                height,
            }))
        }
        Job::Save(pin, stem) => {
            let hwnd = pin_hwnd(*pin)?;
            let image = crate::pin::single_image(hwnd)
                .ok_or_else(|| format!("pin {pin} is not an open pin made by capture"))?;
            let path = match stem {
                Some(stem) => crate::export::save_named(&image, stem),
                None => crate::export::save_auto(&image),
            }
            .map_err(|e| format!("save failed: {e}"))?;
            eprintln!("mcp: saved pin {pin} to {}", path.display());
            Ok(Done::Saved(path.display().to_string()))
        }
        Job::Close(pin) => {
            let hwnd = pin_hwnd(*pin)?;
            QUIET.set(hwnd.0 as isize);
            crate::pin::close_pin(hwnd);
            QUIET.set(0);
            Ok(Done::Closed)
        }
        Job::Annotate(pin, marks, replace, max_width) => {
            let hwnd = pin_hwnd(*pin)?;
            let cap = PINS
                .with(|p| {
                    p.try_borrow()
                        .ok()
                        .and_then(|p| p.iter().find(|x| x.0 == *pin).map(|x| x.2))
                })
                .ok_or("Manent is busy; try again")?;
            let last = crate::annot_edit::last();
            // 全部を組んでから置く: 1 つでも誤りならピンは変わらない。
            let items = marks
                .iter()
                .enumerate()
                .map(|(i, m)| build(m, cap, &last).map_err(|e| format!("annotations[{i}]: {e}")))
                .collect::<Result<Vec<_>, _>>()?;
            let (placed, image) = crate::pin::annotate(hwnd, items, *replace)?;
            let (png, width, height) = small_png(&image, *max_width)?;
            Ok(Done::Drawn(Drawn {
                placed,
                png,
                width,
                height,
                pin_size: (image.w, image.h),
            }))
        }
        Job::TextImage(pin) => crate::pin::text_image(pin_hwnd(*pin)?)
            .map(Done::Image)
            .ok_or_else(|| format!("pin {pin} is not an open pin made by capture")),
    }
}

/// 幅 `max_width` 以下に縮めた PNG (広げない)。拡大率は整数の % で、1% より小さくはしない。
fn small_png(image: &crate::capture::Image, max_width: u32) -> Result<(Vec<u8>, u32, u32), String> {
    let pct = if image.w > max_width {
        (u64::from(max_width) * 100 / u64::from(image.w)).max(1) as u32
    } else {
        100
    };
    let (bgra, width, height) = crate::clip::downscale(&image.bgra, image.w, image.h, pct);
    let small = crate::capture::Image {
        w: width,
        h: height,
        bgra: bgra.into_owned(),
    };
    let png = crate::export::png_bytes(&small).map_err(|e| format!("PNG failed: {e}"))?;
    Ok((png, width, height))
}

/// 検査した指定から注釈を組む (UI スレッド: 既定の値とテキストの大きさは UI スレッドの物)。
fn build(
    m: &Mark,
    cap: Rect,
    last: &crate::annot_edit::Last,
) -> Result<(crate::annot::Annot, Option<u32>), String> {
    use crate::annot::{Annot, Shape};
    let pts = match &m.spot {
        Spot::Pin(p) => p.clone(),
        Spot::Element(r, center) => {
            let (a, b) = to_pin(*r, cap).ok_or("the element is outside this pin")?;
            match (m.tool, center) {
                (Tool::Badge, true) => vec![((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)],
                (Tool::Badge, false) => vec![a],
                _ => vec![a, b],
            }
        }
    };
    let size = m.size.unwrap_or(last.size as f32);
    let shape = match m.tool {
        Tool::Arrow => Shape::Arrow(pts[0], pts[1]),
        Tool::Line => Shape::Line(pts[0], pts[1]),
        Tool::Rect => Shape::Rect(pts[0], pts[1]),
        Tool::Ellipse => Shape::Ellipse(pts[0], pts[1]),
        Tool::Mosaic => Shape::Mosaic(pts[0], pts[1]),
        Tool::Pen => Shape::Pen(pts),
        Tool::Highlighter => Shape::Highlighter(pts),
        Tool::Badge => Shape::Badge { at: pts[0], n: 0 },
        Tool::Text => {
            let t = crate::ui::ink_text(&m.text, size);
            Shape::Text {
                at: pts[0],
                text: m.text.clone(),
                w: t.w,
                h: t.h,
                deco: m.deco.unwrap_or(last.deco),
            }
        }
        Tool::Select => return Err("unknown type".into()),
    };
    let a = Annot {
        shape,
        ink: m.ink.unwrap_or(last.ink_for(m.tool)),
        width: m.width.unwrap_or(last.width as f32),
        size,
        fill: m.fill,
    };
    if a.degenerate() {
        return Err("too small to draw (under 2 pixels)".into());
    }
    Ok((a, m.number))
}

pub fn class_of(hwnd: isize) -> String {
    use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(windows::Win32::Foundation::HWND(hwnd as *mut _), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn to_rect(r: windows::Win32::Foundation::RECT) -> Rect {
    [r.left, r.top, r.right - r.left, r.bottom - r.top]
}

fn intersects(a: Rect, b: Rect) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

impl Backend for Live {
    fn windows(&self) -> Result<Vec<Win>, String> {
        Ok(crate::overlay::top_windows_with_own()
            .into_iter()
            .map(|w| Win {
                hwnd: w.hwnd,
                class: class_of(w.hwnd),
                title: w.title,
                rect: to_rect(w.rect),
            })
            .collect())
    }

    fn elements(&self, hwnd: isize) -> Result<(Vec<Part>, bool), String> {
        let (list, truncated) = crate::uia::list(hwnd, MAX_ELEMENTS, ELEMENT_BUDGET)?;
        let parts = list
            .into_iter()
            .map(|(depth, e)| Part {
                depth,
                kind: e.kind,
                name: e.name,
                rect: to_rect(e.rect),
            })
            .collect();
        Ok((parts, truncated))
    }

    fn overlapped_by(&self, hwnd: isize, rect: Rect) -> Vec<Win> {
        // `top_windows_with_own` は手前から。対象より前に出てきた窓が手前の窓。キャプチャに写らない自分の窓 (既定のピン) は入っていない。
        let Ok(all) = self.windows() else {
            return Vec::new();
        };
        let Some(at) = all.iter().position(|w| w.hwnd == hwnd) else {
            return Vec::new();
        };
        all.into_iter()
            .take(at)
            .filter(|w| intersects(w.rect, rect))
            .collect()
    }

    fn capture(&self, rect: Rect, max_width: u32) -> Result<Shot, String> {
        match on_ui(Job::Capture(rect, max_width))? {
            Done::Shot(shot) => Ok(shot),
            _ => Err("unexpected answer".into()),
        }
    }

    fn save(&self, pin: u32, stem: Option<&str>) -> Result<String, String> {
        match on_ui(Job::Save(pin, stem.map(str::to_owned)))? {
            Done::Saved(path) => Ok(path),
            _ => Err("unexpected answer".into()),
        }
    }

    fn close_pin(&self, pin: u32) -> Result<(), String> {
        match on_ui(Job::Close(pin))? {
            Done::Closed => Ok(()),
            _ => Err("unexpected answer".into()),
        }
    }

    fn annotate(
        &self,
        pin: u32,
        marks: Vec<Mark>,
        replace: bool,
        max_width: u32,
    ) -> Result<Drawn, String> {
        match on_ui(Job::Annotate(pin, marks, replace, max_width))? {
            Done::Drawn(d) => Ok(d),
            _ => Err("unexpected answer".into()),
        }
    }

    fn read_text(&self, pin: u32) -> Result<String, String> {
        use crate::ocr::Outcome;
        let Done::Image(image) = on_ui(Job::TextImage(pin))? else {
            return Err("unexpected answer".into());
        };
        // 数秒かかるので、UI スレッドでなくこの接続のスレッドで読む。
        match crate::ocr::read(image) {
            Outcome::Text(text) => Ok(text),
            Outcome::NoText => Ok(String::new()),
            Outcome::NoLanguage => Err(
                "Windows has no language installed that can read text; ask the user to add one \
                 in Windows Settings"
                    .into(),
            ),
            Outcome::Failed(e) => Err(format!("reading the text failed: {e}")),
        }
    }
}

#[cfg(test)]
mod tests;
