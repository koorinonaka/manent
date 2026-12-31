//! MCP の輸送と契約のテスト (t261214-3c44)。Backend は固定の答えを返す偽物: 検証しているのは
//! HTTP・JSON-RPC・引数の検査で、偽物はそのどれも持たない。

use super::*;

struct Fake;

impl Backend for Fake {
    fn windows(&self) -> Result<Vec<Win>, String> {
        Ok(vec![Win {
            hwnd: 0x1a2b,
            title: "Notepad".into(),
            class: "Notepad".into(),
            rect: [10, 20, 300, 200],
        }])
    }
    fn elements(&self, _hwnd: isize) -> Result<(Vec<Part>, bool), String> {
        Ok((Vec::new(), false))
    }
    fn overlapped_by(&self, _hwnd: isize, _rect: Rect) -> Vec<Win> {
        Vec::new()
    }
    fn capture(&self, _rect: Rect, _max_width: u32) -> Result<Shot, String> {
        Err("no screen in tests".into())
    }
    fn save(&self, _pin: u32, _stem: Option<&str>) -> Result<String, String> {
        Err("no pins in tests".into())
    }
    fn close_pin(&self, _pin: u32) -> Result<(), String> {
        Err("no pins in tests".into())
    }
    fn annotate(&self, _: u32, _: Vec<Mark>, _: bool, _: u32) -> Result<Drawn, String> {
        Err("no pins in tests".into())
    }
    fn read_text(&self, _pin: u32) -> Result<String, String> {
        Err("no pins in tests".into())
    }
}

fn rpc(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
}

/// 生の HTTP を送って (状態, 本文) を返す。`body` が None なら本文を送らない (`Content-Length` は `len`)。
fn send_raw(addr: SocketAddr, head: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out[9..12].parse().unwrap();
    (status, out.split_once("\r\n\r\n").unwrap().1.to_owned())
}

fn send(addr: SocketAddr, method: &str, path: &str, extra: &str, body: &str) -> (u16, String) {
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    send_raw(addr, &head, body)
}

#[test]
fn origin_is_loopback_only() {
    assert!(origin_allowed(None));
    assert!(origin_allowed(Some("http://127.0.0.1")));
    assert!(origin_allowed(Some("http://localhost:3000")));
    assert!(!origin_allowed(Some("http://evil.example")));
    assert!(!origin_allowed(Some("http://localhost.evil.example")));
    assert!(!origin_allowed(Some("http://127.0.0.1.evil.example")));
    assert!(!origin_allowed(Some("http://localhost:")));
    assert!(!origin_allowed(Some("null")));
}

/// 実ソケットの往復: 200 / 202 / 403 / 405 / 404 / 413、Drop でポートが閉じること。
#[test]
fn http_round_trip_over_a_real_socket_and_close_on_drop() {
    let server = Server::start(0, Arc::new(Fake)).unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], server.port()));
    assert_eq!(server.addr, addr, "bound to loopback only");

    let init = rpc("initialize", json!({ "protocolVersion": "2025-06-18" })).to_string();
    let (status, body) = send(addr, "POST", "/mcp", "", &init);
    assert_eq!(status, 200);
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(reply["result"]["serverInfo"]["name"], "manent");
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
    assert!(reply["result"]["instructions"].is_string());

    let initialized =
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
    assert_eq!(
        send(addr, "POST", "/mcp", "", &initialized),
        (202, String::new())
    );

    let list = rpc(
        "tools/call",
        json!({ "name": "list_elements", "arguments": {} }),
    )
    .to_string();
    let (status, body) = send(
        addr,
        "POST",
        "/mcp",
        "Origin: http://localhost:1234\r\n",
        &list,
    );
    assert_eq!(status, 200);
    assert!(body.contains("0x1a2b"), "{body}");

    let evil = "Origin: http://evil.example\r\n";
    assert_eq!(send(addr, "POST", "/mcp", evil, &list).0, 403);
    assert_eq!(send(addr, "GET", "/mcp", "", "").0, 405);
    assert_eq!(send(addr, "POST", "/other", "", &list).0, 404);
    // 本文の上限を超える長さは、本文を送る前に 413。
    let big = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY + 1
    );
    assert_eq!(send_raw(addr, &big, "").0, 413);
    // 頭の上限 (16 KB) を超えるヘッダも 413。
    let long = format!(
        "POST /mcp HTTP/1.1\r\nX-Pad: {}\r\nContent-Length: 0\r\n\r\n",
        "a".repeat(MAX_HEAD)
    );
    assert_eq!(send_raw(addr, &long, "").0, 413);

    drop(server);
    assert!(
        TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err(),
        "the port still accepts after the server was dropped"
    );
    let again = Server::start(addr.port(), Arc::new(Fake)).unwrap();
    assert_eq!(again.port(), addr.port());
}

/// ツールの名前と required の引数は外部クライアントとの契約。変えたらここが落ちる。
#[test]
fn the_tools_keep_their_names_and_required_arguments() {
    let tools = tools();
    let got: Vec<(String, Value, Vec<String>)> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            let schema = &t["inputSchema"];
            let mut props: Vec<String> = schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            props.sort();
            (
                t["name"].as_str().unwrap().to_owned(),
                schema.get("required").cloned().unwrap_or(json!([])),
                props,
            )
        })
        .collect();
    let want = |name: &str, required: Value, props: &[&str]| {
        (
            name.to_owned(),
            required,
            props.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        got,
        vec![
            want("list_elements", json!([]), &["window"]),
            want(
                "capture",
                json!([]),
                &["element", "max_width", "rect", "window"]
            ),
            want("save", json!(["pin"]), &["name", "pin"]),
            want("close_pin", json!(["pin"]), &["pin"]),
            want(
                "annotate",
                json!(["pin", "annotations"]),
                &["annotations", "max_width", "pin", "replace"]
            ),
            want("read_text", json!(["pin"]), &["pin"]),
        ]
    );
    // 注釈の値は、ツールバーの表と同じ enum (ユーザー決定 2026-12-14)。
    let item = &tools[4]["inputSchema"]["properties"]["annotations"]["items"]["properties"];
    for (key, values) in [
        (
            "type",
            json!([
                "arrow",
                "line",
                "rect",
                "ellipse",
                "text",
                "badge",
                "pen",
                "highlighter",
                "mosaic"
            ]),
        ),
        (
            "ink",
            json!(["red", "orange", "yellow", "green", "blue", "black", "white"]),
        ),
        ("width", json!([2, 4, 6, 8, 12])),
        ("size", json!([14, 18, 24, 32])),
        ("deco", json!(["none", "outline", "box"])),
    ] {
        assert_eq!(item[key]["enum"], values, "{key}");
    }
}

/// 部品の画面の矩形を、ピンの画像の px にする: 撮った原点を引き、はみ出しは切り詰め、丸ごと外は None。
#[test]
fn element_rects_map_onto_the_pin_image() {
    let cap = [100, 50, 400, 300];
    for (element, want) in [
        // 中: 原点を引くだけ (拡大率は掛けない)。
        ([110, 60, 30, 20], Some(((10.0, 10.0), (40.0, 30.0)))),
        // 左上と右下にはみ出す分は切り詰める。
        ([90, 40, 30, 20], Some(((0.0, 0.0), (20.0, 10.0)))),
        ([480, 330, 50, 50], Some(((380.0, 280.0), (400.0, 300.0)))),
        // 丸ごと外、辺が接するだけ。
        ([0, 0, 50, 40], None),
        ([500, 50, 10, 10], None),
    ] {
        assert_eq!(to_pin(element, cap), want, "{element:?}");
    }
    // 左のモニタ (負の座標)。
    assert_eq!(
        to_pin([-1900, 120, 50, 30], [-1920, 100, 800, 600]),
        Some(((20.0, 20.0), (70.0, 50.0)))
    );
}

/// 注釈の引数: 部品の ID は表の矩形に、`anchor` はバッジの置き方に。種類に合わない引数と表の外の値は拒む。
#[test]
fn annotation_arguments_are_checked_per_type() {
    let table = [(0x1a2b, [10, 20, 30, 40])];
    let one = |v: Value| mark(&v, &table);
    let m = one(json!({ "type": "badge", "element": 1 })).unwrap();
    assert_eq!(
        (m.tool, m.spot, m.number, m.ink, m.width),
        (
            Tool::Badge,
            Spot::Element([10, 20, 30, 40], false),
            None,
            None,
            None
        )
    );
    let m = one(json!({ "type": "badge", "element": 1, "anchor": "center", "number": 4, "ink": "blue", "width": 6 }))
        .unwrap();
    assert_eq!(
        (m.spot, m.number, m.ink, m.width),
        (
            Spot::Element([10, 20, 30, 40], true),
            Some(4),
            Some(4),
            Some(6.0)
        )
    );
    let m = one(json!({ "type": "rect", "rect": [5, 6, 10, -3], "fill": true })).unwrap();
    assert_eq!(
        (m.spot, m.fill),
        (Spot::Pin(vec![(5.0, 6.0), (15.0, 3.0)]), true)
    );
    let m = one(json!({ "type": "text", "at": [1, 2], "text": "保存", "size": 24, "deco": "box" }))
        .unwrap();
    assert_eq!(
        (m.spot, m.text.as_str(), m.size, m.deco),
        (
            Spot::Pin(vec![(1.0, 2.0)]),
            "保存",
            Some(24.0),
            Some(Deco::Box(None))
        )
    );
    for (bad, says) in [
        (
            json!({ "type": "arrow", "element": 1, "from": [0, 0], "to": [9, 9] }),
            "does not apply",
        ),
        (json!({ "type": "rect", "at": [0, 0] }), "does not apply"),
        (
            json!({ "type": "rect", "rect": [0, 0, 9, 9], "element": 1 }),
            "exactly one",
        ),
        (json!({ "type": "badge" }), "exactly one"),
        (
            json!({ "type": "badge", "at": [0, 0], "anchor": "center" }),
            "only with `element`",
        ),
        (
            json!({ "type": "badge", "element": 2 }),
            "not in the last list_elements",
        ),
        (
            json!({ "type": "rect", "rect": [0, 0, 9, 9], "width": 5 }),
            "`width`",
        ),
        (
            json!({ "type": "rect", "rect": [0, 0, 9, 9], "ink": "purple" }),
            "`ink`",
        ),
        (
            json!({ "type": "text", "at": [0, 0], "text": "a", "size": 20 }),
            "`size`",
        ),
        (
            json!({ "type": "text", "at": [0, 0], "text": "a", "deco": "shadow" }),
            "`deco`",
        ),
        (
            json!({ "type": "text", "at": [0, 0], "text": "  " }),
            "`text`",
        ),
        (
            json!({ "type": "badge", "at": [0, 0], "number": 0 }),
            "`number`",
        ),
        (json!({ "type": "pen", "points": [[0, 0]] }), "`points`"),
        (
            json!({ "type": "line", "from": [0, 0], "to": [1e9, 0] }),
            "`to`",
        ),
        (json!({ "type": "star" }), "unknown type"),
    ] {
        let e = one(bad.clone()).unwrap_err();
        assert!(e.contains(says), "{bad} -> {e}");
    }
}

/// `save` の名前は直さずに拒む。普通の名前と日本語の名前は通す。
#[test]
fn save_names_are_refused_not_rewritten() {
    for bad in [
        "", " ", "..", "..\\x", "../x", "a\\b", "a/b", "C:x", "a..b", "CON", "con.png", "nul.png",
        "COM1", "lpt9", "a*b", "a?b", "a\"b", "a<b", "a|b", "a\tb", "a.", "a ", ".png",
    ] {
        assert!(check_name(bad).is_err(), "{bad:?} must be refused");
    }
    assert_eq!(check_name("step-1").unwrap(), "step-1");
    assert_eq!(check_name("step-1.PNG").unwrap(), "step-1");
    assert_eq!(check_name("設定の保存先").unwrap(), "設定の保存先");
    assert_eq!(check_name("{n} shot").unwrap(), "{n} shot");
    assert_eq!(check_name("COM10").unwrap(), "COM10");
}

/// 引数の誤りは JSON-RPC のエラーでなく、`isError` のツールの結果で返る。
#[test]
fn bad_arguments_come_back_as_tool_errors() {
    let call = |name: &str, args: Value| {
        let reply = dispatch(
            &rpc("tools/call", json!({ "name": name, "arguments": args })),
            &Fake,
        );
        assert!(reply.get("error").is_none(), "{reply}");
        (
            reply["result"]["isError"].as_bool().unwrap(),
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        )
    };
    assert!(call("capture", json!({})).0);
    assert!(
        call(
            "capture",
            json!({ "rect": [0, 0, 10, 10], "window": "0x1a2b" })
        )
        .0
    );
    assert!(call("capture", json!({ "rect": [0, 0, 0, 10] })).0);
    assert!(call("capture", json!({ "rect": [0, 0, 10] })).0);
    let (err, text) = call("capture", json!({ "rect": [i64::MAX, 0, 10, 10] }));
    assert!(err && text.contains("outside the screen"), "{text}");
    let (err, text) = call("capture", json!({ "rect": [i32::MAX, 0, 10, 10] }));
    assert!(err && text.contains("outside the screen"), "{text}");
    assert!(call("capture", json!({ "window": "0x9999" })).0);
    assert!(call("capture", json!({ "element": 12345 })).0);
    // 名前の検査は偽物の手前で止まる (偽物も isError を返すので、文で見分ける)。
    let (err, text) = call("save", json!({ "pin": 1, "name": "..\\x" }));
    assert!(err && text.contains("not a plain file name"), "{text}");
    assert!(call("save", json!({})).0);
    assert!(call("close_pin", json!({ "pin": -1 })).0);
    assert!(call("read_text", json!({})).1.contains("`pin`"));
    assert_eq!(
        call("read_text", json!({ "pin": 1 })),
        (true, "no pins in tests".to_owned())
    );
    assert!(call("no_such_tool", json!({})).0);
    // annotate: 誤りは何番目の注釈かを添えて、偽物の手前で止まる。
    let (err, text) = call(
        "annotate",
        json!({ "pin": 1, "annotations": [{ "type": "badge", "at": [0, 0] }, { "type": "rect", "rect": [0, 0, 9, 9], "width": 5 }] }),
    );
    assert!(err && text.starts_with("annotations[1]: `width`"), "{text}");
    let (err, text) = call("annotate", json!({ "pin": 1, "annotations": [] }));
    assert!(err && text.contains("`annotations`"), "{text}");
    let (err, text) = call(
        "annotate",
        json!({ "pin": 1, "replace": 1, "annotations": [{ "type": "badge", "at": [0, 0] }] }),
    );
    assert!(err && text.contains("`replace`"), "{text}");
    let (err, text) = call(
        "annotate",
        json!({ "pin": 1, "annotations": [{ "type": "badge", "at": [0, 0] }] }),
    );
    assert!(err);
    assert_eq!(text, "no pins in tests");
    // 正しい引数は偽物まで届く (偽物は撮れないと答える)。
    let (err, text) = call("capture", json!({ "window": "0x1a2b" }));
    assert!(err);
    assert_eq!(text, "no screen in tests");
}
