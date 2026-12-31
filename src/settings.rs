//! 設定の全キー。後続タスクはこの型を変えずに値を使う。
//! 欠けたキーは既定値、未知のキーは無視する。

use serde::{Deserialize, Serialize};

use crate::clip::{Lock, Quality};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// ホットキーは `hotkey::parse` の文字列表現。空文字列は未割当て。
    pub hotkey_still: String,
    pub hotkey_video: String,
    /// クリップボードをピンとして開く。
    pub hotkey_paste: String,
    /// PrintScreen (静止画) / Shift+PrintScreen (動画) を LL フックで横取りする。
    /// Win11 の「Print Screen キーで画面キャプチャを開く」が ON のままでも届く。
    pub printscreen_takeover: bool,
    pub autostart: bool,
    /// エクスプローラの画像と動画の右クリック (旧メニュー) に「Manent でピン留め」を出す (HKCU の SystemFileAssociations)。
    pub explorer_menu: bool,
    pub record_fps: u32,
    /// 録画の上限 (秒)。0 は上限なし。設定窓の選択肢は `RECORD_LIMITS` だが、一覧に無い値 (前の版の 10・30 秒など) も
    /// そのまま上限として使う (設定窓では一覧のどの行にも印が付かない)。
    pub record_limit_secs: u32,
    pub cursor_in_still: bool,
    pub cursor_in_video: bool,
    /// 動画でクリックを強調する (押した位置に広がる輪、押している間はカーソルの下に円、ドラッグの道筋に線)。
    /// `cursor_in_video` がオンのときだけ描く。
    pub click_highlight: bool,
    /// ピン・動画ピンとそのツールバー、トレイメニューを、このアプリやほかのアプリのキャプチャに写す。
    /// オフなら `WDA_EXCLUDEFROMCAPTURE` で写さない。範囲選択の面と録画のバーは常に写さない。設定窓は常に写る。
    pub show_in_capture: bool,
    /// 範囲を確定してから録画を始めるまでに数える秒数。`COUNTDOWNS` のどれか。0 はカウントダウンなし。
    /// 前の版の `record_countdown = true/false` は 3 / 0 として読む。
    #[serde(alias = "record_countdown", deserialize_with = "countdown")]
    pub record_countdown_secs: u32,
    /// 未設定なら保存ダイアログは「ピクチャ」から開く。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_dir: Option<PathBuf>,
    /// その場保存 (Ctrl+S) のファイル名のテンプレート (拡張子なし)。トークンは `export::expand`。
    pub save_name: String,
    /// `auto` / `ja` / `en`。
    pub language: String,
    /// 動画ピンの書き出し (GIF・mp4 で共通) の倍率 (%)。`SCALE_MIN`〜100 の整数。範囲の外は端に寄せて読む。
    #[serde(deserialize_with = "gif_scale")]
    pub gif_export_scale: u32,
    /// 前の版のサイズ上限 (整数の MB = 1,000,000 バイト)。0 は上限なし。`GIF_LIMIT_MAX` を超える値は
    /// `GIF_LIMIT_MAX` として読む。前の版が読めるように書き続ける (`set_limit_tenths` が切り上げて入れる)。
    /// 読むのは `limit_tenths`。
    #[serde(deserialize_with = "gif_limit")]
    pub gif_export_limit_mb: u32,
    /// 動画ピンの書き出し (GIF・mp4 で共通) のサイズ上限 (0.1 MB 単位)。0 は上限なし。無ければ
    /// `gif_export_limit_mb` を同じ MB として読む。範囲 (`LIMIT_TENTHS_MAX` まで) の外は端に寄せて読む。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "limit_tenths"
    )]
    pub export_limit_tenths: Option<u32>,
    /// 書き出しの fps (形式ごと)。`GIF_FPS` / `MP4_FPS` のどれか。0 は未設定 (素材の fps 以下でいちばん近い選択肢)。
    /// 選択肢に無い値は 0 として読む。
    #[serde(deserialize_with = "gif_fps")]
    pub export_gif_fps: u32,
    #[serde(deserialize_with = "mp4_fps")]
    pub export_mp4_fps: u32,
    /// 書き出しの品質 (形式ごと)。`high` / `balanced` / `small`。知らない値は既定 (`balanced`) として読む。
    #[serde(deserialize_with = "or_default")]
    pub export_gif_quality: Quality,
    #[serde(deserialize_with = "or_default")]
    pub export_mp4_quality: Quality,
    /// 上限に合わせて下げないもの (GIF・mp4 で共通)。`none` / `fps` / `scale`。知らない値は `none`。
    #[serde(deserialize_with = "or_default")]
    pub export_lock: Lock,
    /// 動画ピンの書き出しの形式 (前回選んだもの)。`gif` / `mp4`。`auto` と無い値は録画の中身で決める。
    pub gif_export_format: String,
    /// 動画ピンの全体バーに前のフレームとの差の棒を出す (トレイの差のボタン)。次に開く 動画ピンの始めの値。
    pub gif_frame_diff: bool,
    /// 動画ピンの全体バーにループの印を出す (トレイのループできる位置のボタン)。次に開く 動画ピンの始めの値。
    pub gif_loop_marks: bool,
    /// 起動の後と 24 時間ごとに、GitHub (ストア版は Microsoft Store) で新しい版を調べる。オフなら外部と一切通信しない。
    pub update_check: bool,
    /// ピンの縁のドラッグで縦横比を保つ。Shift を押している間は逆になる。
    pub pin_keep_aspect: bool,
    /// ピン・動画ピンを Esc (束は Shift+Esc) で閉じる。オフでも、注釈モードを出る Esc と一覧を閉じる Esc は効く。
    pub esc_closes_pin: bool,
    /// 内蔵 MCP サーバー (`src/mcp.rs`、t261214-3c44)。オンなら `http://127.0.0.1:{mcp_port}/mcp` で待つ。
    pub mcp_enabled: bool,
    /// MCP の待ち受けのポート。設定窓には出さない (自由入力欄を増やさない)。1024 未満は 1024 にして使う。
    pub mcp_port: u16,
}

/// 書き出しの倍率の下限 (%)。上限は 100。
pub const SCALE_MIN: u32 = 10;

/// 書き出しの fps の選択肢 (昇順)。
pub const GIF_FPS: [u32; 4] = [10, 15, 24, 30];
pub const MP4_FPS: [u32; 3] = [15, 30, 60];

/// サイズ上限の最大 (0.1 MB 単位、9999 MB)。
pub const LIMIT_TENTHS_MAX: u32 = GIF_LIMIT_MAX * 10;

/// 動画ピンの書き出しのサイズ上限の最大 (MB)。書き出しのポップアップの欄で 4 桁まで打てる。
pub const GIF_LIMIT_MAX: u32 = 9999;

/// 録画の上限の選択肢 (秒)。0 は上限なしで、一覧の末尾。
pub const RECORD_LIMITS: [u32; 5] = [60, 300, 1200, 3600, 0];

/// 録画の上限 (`record_limit_secs`)。0 は上限なし。
pub fn record_limit(secs: u32) -> Option<std::time::Duration> {
    (secs > 0).then(|| std::time::Duration::from_secs(u64::from(secs)))
}

/// 録画前のカウントダウンの秒数の選択肢。0 はオフ。
pub const COUNTDOWNS: [u32; 6] = [0, 1, 2, 3, 5, 10];

/// 秒数か、前の版のトグル (bool)。一覧に無い秒数は 3 として読む。
fn countdown<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        On(bool),
        Secs(u32),
    }
    Ok(match V::deserialize(d)? {
        V::On(false) => 0,
        V::Secs(v) if COUNTDOWNS.contains(&v) => v,
        _ => 3,
    })
}

fn gif_limit<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let v = u32::deserialize(d)?;
    Ok(v.min(GIF_LIMIT_MAX))
}

fn gif_scale<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    Ok(u32::deserialize(d)?.clamp(SCALE_MIN, 100))
}

fn limit_tenths<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    Ok(Some(u32::deserialize(d)?.min(LIMIT_TENTHS_MAX)))
}

fn gif_fps<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let v = u32::deserialize(d)?;
    Ok(if GIF_FPS.contains(&v) { v } else { 0 })
}

fn mp4_fps<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let v = u32::deserialize(d)?;
    Ok(if MP4_FPS.contains(&v) { v } else { 0 })
}

/// 読めない値は既定値として読む (設定ファイル全体を壊れた扱いにしない)。
fn or_default<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(toml::Value::deserialize(d)?.try_into().unwrap_or_default())
}

impl Settings {
    /// サイズ上限 (0.1 MB 単位)。0 は上限なし。新しいキーが無ければ前の版の整数の MB。
    pub fn limit_tenths(&self) -> u32 {
        self.export_limit_tenths
            .unwrap_or(self.gif_export_limit_mb.saturating_mul(10))
    }

    /// サイズ上限を `LIMIT_TENTHS_MAX` までで入れる。前の版のキーには切り上げた整数の MB を入れる。
    pub fn set_limit_tenths(&mut self, v: u32) {
        let v = v.min(LIMIT_TENTHS_MAX);
        self.export_limit_tenths = Some(v);
        self.gif_export_limit_mb = v.div_ceil(10);
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hotkey_still: "PrintScreen".into(),
            hotkey_video: "Shift+PrintScreen".into(),
            hotkey_paste: String::new(),
            // 既定の PrintScreen / Shift+PrintScreen をそのまま届けるため既定は ON。
            // 横取りはキーを捨て、ゲームのスクショのキーなどを潰す。嫌なら OFF にし、
            // ms-screenclip の受け口で取る (docs/design.md)。
            printscreen_takeover: true,
            autostart: true,
            explorer_menu: true,
            record_fps: 30,
            record_limit_secs: 60,
            cursor_in_still: false,
            cursor_in_video: true,
            click_highlight: true,
            show_in_capture: false,
            record_countdown_secs: 3,
            save_dir: None,
            save_name: crate::export::DEFAULT_TEMPLATE.into(),
            language: "auto".into(),
            gif_export_scale: 100,
            gif_export_limit_mb: 0,
            export_limit_tenths: None,
            export_gif_fps: 0,
            export_mp4_fps: 0,
            export_gif_quality: Quality::Balanced,
            export_mp4_quality: Quality::Balanced,
            export_lock: Lock::None,
            gif_export_format: "auto".into(),
            gif_frame_diff: false,
            gif_loop_marks: false,
            update_check: true,
            pin_keep_aspect: true,
            esc_closes_pin: true,
            mcp_enabled: false,
            mcp_port: 47825,
        }
    }
}

pub enum Loaded {
    Ok(Settings),
    /// ファイルが無かった。既定値を書き出した。
    Created(Settings),
    /// 壊れていた。`.bak` に退避して既定値を書き出した。
    Broken {
        settings: Settings,
        error: String,
    },
}

pub fn parse(text: &str) -> Result<Settings, toml::de::Error> {
    toml::from_str(text)
}

pub fn save(path: &Path, settings: &Settings) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = toml::to_string(settings).expect("Settings always serializes");
    // 一時ファイルに書き切ってから置き換える。途中で切れても settings.toml は前の中身のまま。
    let tmp = path.with_extension("toml.tmp");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// 無いファイルは既定値で作る。読めない・0 バイト・UTF-8 でない・TOML として壊れたファイルは
/// `.bak` に退避して既定値で作り直す (`Broken`)。`Err` は退避か書き出しの失敗。
pub fn load(path: &Path) -> std::io::Result<Loaded> {
    let parsed = match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let settings = Settings::default();
            save(path, &settings)?;
            return Ok(Loaded::Created(settings));
        }
        Err(e) => Err(e.to_string()),
        // 空の TOML は parse に通って既定値になるが、書き込みが途中で切れた跡なので壊れた扱い。
        Ok(bytes) if bytes.is_empty() => Err("empty file".to_string()),
        Ok(bytes) => String::from_utf8(bytes)
            .map_err(|e| e.to_string())
            .and_then(|text| parse(&text).map_err(|e| e.to_string())),
    };
    match parsed {
        Ok(settings) => Ok(Loaded::Ok(settings)),
        Err(error) => {
            std::fs::rename(path, path.with_extension("toml.bak"))?;
            let settings = Settings::default();
            save(path, &settings)?;
            Ok(Loaded::Broken { settings, error })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_roundtrip() {
        let text = toml::to_string(&Settings::default()).unwrap();
        assert_eq!(parse(&text).unwrap(), Settings::default());
        let with_dir = Settings {
            save_dir: Some(PathBuf::from(r"C:\shots")),
            ..Settings::default()
        };
        assert_eq!(
            parse(&toml::to_string(&with_dir).unwrap()).unwrap(),
            with_dir
        );
    }

    #[test]
    fn missing_and_unknown_keys() {
        let settings = parse("record_fps = 15\nno_such_key = 1\n").unwrap();
        assert_eq!(
            settings,
            Settings {
                record_fps: 15,
                ..Settings::default()
            }
        );
        // カウントダウンは既定 3 秒 (キーの無い古い設定も 3 秒)。前の版のトグルは 3 / 0 秒、一覧に無い値は 3 秒。
        assert_eq!(parse("").unwrap().record_countdown_secs, 3);
        assert_eq!(
            parse(
                "record_countdown = true
"
            )
            .unwrap()
            .record_countdown_secs,
            3
        );
        assert_eq!(
            parse(
                "record_countdown_secs = 4
"
            )
            .unwrap()
            .record_countdown_secs,
            3
        );
        let five = parse(
            "record_countdown_secs = 5
",
        )
        .unwrap();
        assert_eq!(five.record_countdown_secs, 5);
        assert_eq!(parse(&toml::to_string(&five).unwrap()).unwrap(), five);
        // 更新の確認も既定 ON (キーの無い古い設定も ON)。
        assert!(parse("").unwrap().update_check);
        assert!(!parse("update_check = false\n").unwrap().update_check);
        let off = parse("record_countdown = false\n").unwrap();
        assert_eq!(
            off,
            Settings {
                record_countdown_secs: 0,
                ..Settings::default()
            }
        );
        assert_eq!(parse(&toml::to_string(&off).unwrap()).unwrap(), off);
        // 動画ピンの差の棒とループの印: 既定はオフ (キーの無い古い設定もオフ)、オンは読み書きで残る。
        for (key, get) in [
            (
                "gif_frame_diff",
                (|s: &Settings| s.gif_frame_diff) as fn(&Settings) -> bool,
            ),
            ("gif_loop_marks", |s| s.gif_loop_marks),
        ] {
            assert!(!get(&parse("").unwrap()), "{key}");
            let on = parse(&format!("{key} = true\n")).unwrap();
            assert!(get(&on), "{key}");
            assert_eq!(parse(&toml::to_string(&on).unwrap()).unwrap(), on);
        }
        // 書き出しの倍率: 10〜100 の整数は読み書きで残る (前の版の 33 も)。キーが無ければ 100、範囲の外は端に寄せる
        // (Q15。前の版は 5 つに無い値を 100 として読んだ)。
        assert_eq!(parse("").unwrap().gif_export_scale, 100);
        for v in [100, 75, 60, 50, 33, 25, 10] {
            let s = parse(&format!(
                "gif_export_scale = {v}
"
            ))
            .unwrap();
            assert_eq!(s.gif_export_scale, v);
            assert_eq!(parse(&toml::to_string(&s).unwrap()).unwrap(), s);
        }
        for (v, want) in [(0, 10), (9, 10), (101, 100), (200, 100)] {
            let s = parse(&format!(
                "gif_export_scale = {v}
"
            ))
            .unwrap();
            assert_eq!(s.gif_export_scale, want, "{v}");
        }
        // サイズ上限: 前の版の整数の MB はそのまま同じ MB として読む。小数 1 桁 (0.1 MB 単位) は読み書きで残り、
        // 前の版のキーには切り上げた MB を書く。
        for (text, tenths) in [
            ("", 0),
            ("gif_export_limit_mb = 25\n", 250),
            ("gif_export_limit_mb = 20000\n", 99_990),
            ("gif_export_limit_mb = 25\nexport_limit_tenths = 5\n", 5),
            ("export_limit_tenths = 200000\n", 99_990),
        ] {
            let s = parse(text).unwrap();
            assert_eq!(s.limit_tenths(), tenths, "{text:?}");
            assert_eq!(parse(&toml::to_string(&s).unwrap()).unwrap(), s);
        }
        let mut half = Settings::default();
        half.set_limit_tenths(5);
        let text = toml::to_string(&half).unwrap();
        assert!(text.contains("gif_export_limit_mb = 1\n"), "{text}");
        assert_eq!(parse(&text).unwrap().limit_tenths(), 5);
        // fps・品質・固定: 選択肢の値は読み書きで残る。無い値は未設定 (fps 0)・既定として読み、ファイルは壊れない。
        let s = parse(
            "export_gif_fps = 15\nexport_mp4_fps = 60\nexport_gif_quality = \"high\"\nexport_mp4_quality = \"small\"\nexport_lock = \"scale\"\n",
        )
        .unwrap();
        assert_eq!(
            (
                s.export_gif_fps,
                s.export_mp4_fps,
                s.export_gif_quality,
                s.export_mp4_quality,
                s.export_lock
            ),
            (15, 60, Quality::High, Quality::Small, Lock::Scale)
        );
        assert_eq!(parse(&toml::to_string(&s).unwrap()).unwrap(), s);
        let s = parse(
            "export_gif_fps = 60\nexport_mp4_fps = 24\nexport_gif_quality = \"best\"\nexport_lock = 3\n",
        )
        .unwrap();
        assert_eq!(
            (
                s.export_gif_fps,
                s.export_mp4_fps,
                s.export_gif_quality,
                s.export_lock
            ),
            (0, 0, Quality::Balanced, Lock::None)
        );
        // 録画の上限: 0 は上限なし。一覧に無い前の版の値 (30 秒) は丸めずにそのまま上限にする。
        let secs = std::time::Duration::from_secs;
        assert_eq!(
            record_limit(parse("").unwrap().record_limit_secs),
            Some(secs(60))
        );
        for (text, limit) in [
            ("record_limit_secs = 0\n", None),
            ("record_limit_secs = 30\n", Some(secs(30))),
            ("record_limit_secs = 3600\n", Some(secs(3600))),
        ] {
            let s = parse(text).unwrap();
            assert_eq!(record_limit(s.record_limit_secs), limit, "{text}");
            assert_eq!(parse(&toml::to_string(&s).unwrap()).unwrap(), s, "{text}");
        }
    }

    #[test]
    fn broken_file_is_backed_up() {
        let dir = std::env::temp_dir().join(format!("odile-test-{}", std::process::id()));
        let path = dir.join("settings.toml");
        std::fs::create_dir_all(&dir).unwrap();
        // UTF-16 LE (BOM 付き) の `record_fps = 15`: メモ帳などで保存し直したファイル。
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(
                "record_fps = 15\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        let rows: [(&str, &[u8]); 3] = [
            ("toml", b"record_fps = = broken"),
            // 書き込みが途中で切れた跡。
            ("empty", b""),
            ("utf16", &utf16),
        ];
        for (name, bytes) in rows {
            std::fs::write(&path, bytes).unwrap();
            let loaded = load(&path).unwrap();
            assert!(matches!(loaded, Loaded::Broken { .. }), "{name}");
            assert_eq!(
                std::fs::read(dir.join("settings.toml.bak")).unwrap(),
                bytes,
                "{name}"
            );
            assert_eq!(
                parse(&std::fs::read_to_string(&path).unwrap()).unwrap(),
                Settings::default(),
                "{name}"
            );
        }
        // 一時ファイルは残らない。
        assert!(!dir.join("settings.toml.tmp").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
