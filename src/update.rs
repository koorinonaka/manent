//! 更新の確認: 新しい版があればトレイの窓へ知らせる。GitHub 版は GitHub の最新の Release を、
//! ストア版は `Windows.Services.Store` を調べる。
//! HTTP と JSON は Windows の `Windows.Web.Http` / `Windows.Data.Json` (crate を足さない)。
//! 取得はワーカースレッドで行い、結果を `WM_UPDATE` で投函する。

use std::path::PathBuf;
use std::sync::Mutex;

use windows::Data::Json::JsonObject;
use windows::Foundation::Uri;
use windows::Services::Store::StoreContext;
use windows::Storage::Streams::DataReader;
use windows::Web::Http::Filters::{HttpBaseProtocolFilter, HttpCacheReadBehavior};
use windows::Web::Http::{HttpClient, HttpResponseMessage};
use windows::Win32::Foundation::LPARAM;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::HSTRING;

/// 取得先の上書き (検証用。別の公開リポジトリやローカルの JSON に向ける)。release でも効かせる:
/// インストーラ版の経路は release でしか確かめられないため。環境変数を書ける者は既にこのプロセスを握っている。
const URL_ENV: &str = "ODILE_UPDATE_URL";

/// 最終 URL (リダイレクトの後) のホストの許可リスト。ここ以外から取ったものは使わない
/// (取ったインストーラをそのまま実行するので、DNS やプロキシで差し替えられた先を踏まない)。
const HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// ストアの Manent のページ。更新のボタンもここに出る。
const STORE_PAGE: &str = "ms-windows-store://pdp/?ProductId=9MZS4ZX9KT60";

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    /// `tag_name` から先頭の `v` を除いたもの。ストアは新しい版の番号を返さないので None。
    pub version: Option<String>,
    /// ボタンで開くページ。
    pub html_url: String,
    /// `Manent-Setup-*.exe` の `browser_download_url`。無ければ None。
    pub installer: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// まだ結果が無い (起動直後・確認中)。
    Unknown,
    Latest,
    Available(Release),
    Failed,
    /// インストーラを落としている。
    Downloading(Release),
}

struct State {
    status: Status,
    request_id: u64,
    /// 通知した版 (`Release::version`)。まだ通知していなければ None。
    notified: Option<Option<String>>,
}

#[derive(Debug, PartialEq)]
pub enum CheckEffect {
    Ignored,
    Refresh,
    /// まだ通知していない新しい版 (`Status::Available`)。
    Notify,
}

impl State {
    const fn new() -> Self {
        Self {
            status: Status::Unknown,
            request_id: 0,
            notified: None,
        }
    }

    fn start_check(&mut self, reset: bool) -> u64 {
        self.request_id += 1;
        if reset && !matches!(self.status, Status::Downloading(_)) {
            self.status = Status::Unknown;
        }
        self.request_id
    }

    fn checked(
        &mut self,
        enabled: bool,
        request_id: u64,
        result: Result<Option<Release>, String>,
    ) -> CheckEffect {
        if !enabled
            || request_id != self.request_id
            || matches!(self.status, Status::Downloading(_))
        {
            return CheckEffect::Ignored;
        }
        let release = match result {
            Ok(Some(release)) => release,
            Ok(None) => {
                self.status = Status::Latest;
                return CheckEffect::Refresh;
            }
            Err(e) => {
                eprintln!("update: check failed: {e}");
                self.status = Status::Failed;
                return CheckEffect::Refresh;
            }
        };
        let effect = if self.notified.as_ref() == Some(&release.version) {
            CheckEffect::Refresh
        } else {
            self.notified = Some(release.version.clone());
            CheckEffect::Notify
        };
        self.status = Status::Available(release);
        effect
    }

    fn start_download(&mut self) -> Option<Release> {
        let Status::Available(release) = &self.status else {
            return None;
        };
        let release = release.clone();
        self.status = Status::Downloading(release.clone());
        Some(release)
    }

    fn download_failed(&mut self) {
        // 取得中までの確認結果が遅れて来ても、再試行できる状態を上書きさせない。
        self.request_id += 1;
        self.status = match std::mem::replace(&mut self.status, Status::Failed) {
            Status::Downloading(release) => Status::Available(release),
            _ => Status::Failed,
        };
    }
}

static STATE: Mutex<State> = Mutex::new(State::new());

pub fn status() -> Status {
    STATE.lock().expect("update lock").status.clone()
}

pub fn checked(
    enabled: bool,
    request_id: u64,
    result: Result<Option<Release>, String>,
) -> CheckEffect {
    STATE
        .lock()
        .expect("update lock")
        .checked(enabled, request_id, result)
}

pub fn download_failed() {
    STATE.lock().expect("update lock").download_failed();
}

/// ワーカーからの知らせ。`WM_UPDATE` の LPARAM に Box で載せる。
pub enum Msg {
    /// 今より新しい版 (無ければ None)。
    Checked(u64, Result<Option<Release>, String>),
    /// 落とした (Ok はそのパス)。呼び手が起動して終了する。
    Downloaded(Result<PathBuf, String>),
}

pub fn take(lparam: LPARAM) -> Box<Msg> {
    unsafe { Box::from_raw(lparam.0 as *mut Msg) }
}

fn post(msg: Msg) {
    crate::post_owned(crate::tray_hwnd(), crate::WM_UPDATE, msg);
}

/// 別スレッドで新しい版を調べ、結果を投函する。
pub fn check_async(reset: bool) {
    let request_id = STATE.lock().expect("update lock").start_check(reset);
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let newer = if crate::is_store() {
            newer_in_store()
        } else {
            newer_on_github()
        };
        post(Msg::Checked(request_id, newer));
    });
}

/// 別スレッドで添付を `%TEMP%` に落とし、結果を投函する。
pub fn download_async() {
    let Some(release) = STATE.lock().expect("update lock").start_download() else {
        return;
    };
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        post(Msg::Downloaded(download(&release)));
    });
}

fn api_url() -> String {
    std::env::var(URL_ENV).unwrap_or_else(|_| {
        let repo = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
        let path = repo
            .strip_prefix("https://github.com/")
            .expect("repository is on github.com");
        format!("https://api.github.com/repos/{path}/releases/latest")
    })
}

/// 許可するホストか。上書きの URL のホストも許す (ローカルの JSON で検証するため)。
fn host_allowed(uri: &Uri) -> bool {
    let (Ok(host), Ok(scheme)) = (uri.Host(), uri.SchemeName()) else {
        return false;
    };
    let host = host.to_string().to_ascii_lowercase();
    if scheme == "https" && HOSTS.contains(&host.as_str()) {
        return true;
    }
    std::env::var(URL_ENV)
        .ok()
        .and_then(|u| Uri::CreateUri(&HSTRING::from(u)).ok())
        .and_then(|u| u.Host().ok())
        .is_some_and(|h| h.to_string().eq_ignore_ascii_case(&host))
}

/// `url` を取る。失敗の状態コードと許可リストの外の最終 URL はエラー。
/// WinRT の HTTP キャッシュは読まない: 同じ URL の古い応答 (別のインストーラ) が要求なしで返る (t261109-f7c5 で実測)。
fn get(url: &str) -> Result<HttpResponseMessage, String> {
    let e = |e: windows::core::Error| e.message();
    let filter = HttpBaseProtocolFilter::new().map_err(e)?;
    filter
        .CacheControl()
        .and_then(|c| c.SetReadBehavior(HttpCacheReadBehavior::NoCache))
        .map_err(e)?;
    let client = HttpClient::Create(&filter).map_err(e)?;
    let agent = format!("Manent/{}", env!("CARGO_PKG_VERSION"));
    client
        .DefaultRequestHeaders()
        .and_then(|h| h.UserAgent())
        .and_then(|u| u.TryParseAdd(&HSTRING::from(agent)))
        .map_err(e)?;
    let uri = Uri::CreateUri(&HSTRING::from(url)).map_err(e)?;
    if !host_allowed(&uri) {
        return Err(format!("host not allowed: {url}"));
    }
    let res = client.GetAsync(&uri).and_then(|op| op.join()).map_err(e)?;
    let last = res
        .RequestMessage()
        .and_then(|m| m.RequestUri())
        .map_err(e)?;
    if !host_allowed(&last) {
        return Err(format!(
            "redirected to a host not allowed: {}",
            last.ToString().map_err(e)?
        ));
    }
    let code = res.StatusCode().map_err(e)?.0;
    if !(200..300).contains(&code) {
        return Err(format!("HTTP {code}"));
    }
    Ok(res)
}

/// GitHub の最新の Release。今より新しくなければ None。
fn newer_on_github() -> Result<Option<Release>, String> {
    let release = latest()?;
    let version = release.version.as_deref().unwrap_or_default();
    let current = env!("CARGO_PKG_VERSION");
    let newer = is_newer(version, current) == Some(true);
    eprintln!("update: latest {version} (current {current}, newer: {newer})");
    Ok(newer.then_some(release))
}

/// ストアにあるこのパッケージの更新。30 分に 1 回・24 時間に 10 回を超えて呼ぶと、ストアは前の結果を返す。
/// UI スレッドでなくてよく、窓も要らない。20 秒ほど掛かることがある (2026-12-27 の実測)。
fn newer_in_store() -> Result<Option<Release>, String> {
    eprintln!("update: checking the Store");
    let count = StoreContext::GetDefault()
        .and_then(|c| c.GetAppAndOptionalStorePackageUpdatesAsync())
        .and_then(|op| op.join())
        .and_then(|updates| updates.Size())
        .map_err(|e| e.to_string())?;
    eprintln!("update: {count} pending in the Store");
    Ok((count > 0).then(|| Release {
        version: None,
        html_url: STORE_PAGE.into(),
        installer: None,
    }))
}

/// 最新の Release。ネットワークの失敗も、版の読めない `tag_name` もエラー (「更新なし」にしない)。
pub fn latest() -> Result<Release, String> {
    let url = api_url();
    eprintln!("update: checking {url}");
    let res = get(&url)?;
    let text = res
        .Content()
        .and_then(|c| c.ReadAsStringAsync())
        .and_then(|op| op.join())
        .map_err(|e| e.message())?;
    parse(&text.to_string())
}

/// Release の JSON から版・ページ・インストーラの添付を読む。
fn parse(json: &str) -> Result<Release, String> {
    let e = |e: windows::core::Error| e.message();
    let o = JsonObject::Parse(&HSTRING::from(json)).map_err(e)?;
    let s = |o: &JsonObject, k: &str| {
        o.GetNamedString(&HSTRING::from(k))
            .map(|v| v.to_string())
            .map_err(|err| format!("{k}: {}", err.message()))
    };
    let tag = s(&o, "tag_name")?;
    let version = tag.strip_prefix('v').unwrap_or(&tag).to_string();
    if version_of(&version).is_none() {
        return Err(format!("bad tag_name: {tag}"));
    }
    let assets = o.GetNamedArray(&HSTRING::from("assets")).map_err(e)?;
    let mut installer = None;
    for i in 0..assets.Size().map_err(e)? {
        let a = assets.GetObjectAt(i).map_err(e)?;
        let name = s(&a, "name")?;
        if name.starts_with("Manent-Setup-") && name.ends_with(".exe") {
            installer = Some(s(&a, "browser_download_url")?);
            break;
        }
    }
    Ok(Release {
        version: Some(version),
        html_url: s(&o, "html_url")?,
        installer,
    })
}

/// `x.y.z` (先頭の `v` は除く) を数値の 3 組に。それ以外は None。
fn version_of(s: &str) -> Option<[u32; 3]> {
    let mut it = s.strip_prefix('v').unwrap_or(s).split('.');
    let v = [
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    ];
    it.next().is_none().then_some(v)
}

/// `tag` が `current` より新しいか。どちらかが読めなければ None。数値で比べる (文字列だと 0.10.0 < 0.9.0)。
pub fn is_newer(tag: &str, current: &str) -> Option<bool> {
    Some(version_of(tag)? > version_of(current)?)
}

/// インストーラ版か: Inno Setup は exe と同じフォルダに `unins000.exe` を置く。
pub fn installed() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("unins000.exe").is_file()))
        .unwrap_or(false)
}

/// 添付を `%TEMP%\Manent-Setup-<版>.exe` に落とす。名前は JSON の `name` を使わず自分で組む。
fn download(release: &Release) -> Result<PathBuf, String> {
    let url = release.installer.as_deref().ok_or("no installer asset")?;
    let version = release.version.as_deref().ok_or("no version")?;
    eprintln!("update: downloading {url}");
    let res = get(url)?;
    let e = |e: windows::core::Error| e.message();
    let buf = res
        .Content()
        .and_then(|c| c.ReadAsBufferAsync())
        .and_then(|op| op.join())
        .map_err(e)?;
    let reader = DataReader::FromBuffer(&buf).map_err(e)?;
    let mut bytes = vec![0; reader.UnconsumedBufferLength().map_err(e)? as usize];
    reader.ReadBytes(&mut bytes).map_err(e)?;
    // 版は `version_of` を通った数字と点だけなので、パスに混ぜてよい。
    let path = std::env::temp_dir().join(format!("Manent-Setup-{version}.exe"));
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    eprintln!("update: saved {} ({} bytes)", path.display(), bytes.len());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> Release {
        Release {
            version: Some(version.into()),
            html_url: "https://github.com/o/r/releases".into(),
            installer: Some("https://github.com/o/r/releases/setup.exe".into()),
        }
    }

    #[test]
    fn ignores_check_completed_while_disabled() {
        let mut state = State::new();
        let request_id = state.start_check(false);
        assert_eq!(
            state.checked(false, request_id, Ok(Some(release("100.0.0")))),
            CheckEffect::Ignored
        );
        assert_eq!(state.status, Status::Unknown);
        assert_eq!(state.notified, None);
    }

    #[test]
    fn newest_request_wins_after_reenabling() {
        let mut state = State::new();
        let previous = state.start_check(false);
        let current = state.start_check(true);
        let release = release("101.0.0");
        let notifications = [
            state.checked(true, current, Ok(Some(release.clone()))),
            state.checked(true, previous, Err("old check failed".into())),
        ]
        .into_iter()
        .filter(|effect| matches!(effect, CheckEffect::Notify))
        .count();
        assert_eq!(notifications, 1);
        assert_eq!(state.status, Status::Available(release));
    }

    #[test]
    fn keeps_one_download_during_reenable_and_retries_after_failure() {
        let mut state = State::new();
        let release = release("101.0.0");
        let initial = state.start_check(false);
        assert_eq!(
            state.checked(true, initial, Ok(Some(release.clone()))),
            CheckEffect::Notify
        );
        let going_off = state.start_check(false);
        let first_download = state.start_download();
        assert_eq!(
            state.checked(false, going_off, Ok(Some(release.clone()))),
            CheckEffect::Ignored
        );
        let going_on = state.start_check(true);
        assert_eq!(
            state.checked(true, going_on, Ok(Some(release.clone()))),
            CheckEffect::Ignored
        );
        assert_eq!(state.status, Status::Downloading(release.clone()));
        let duplicate = state.start_download();
        assert_eq!([first_download, duplicate].into_iter().flatten().count(), 1);

        let pending = state.start_check(false);
        state.download_failed();
        assert_eq!(
            state.checked(true, pending, Err("late check failure".into())),
            CheckEffect::Ignored
        );
        assert_eq!(state.status, Status::Available(release.clone()));
        assert_eq!(state.start_download(), Some(release));
    }

    /// ストアの更新は版の番号が無い。それでも通知は出し、24 時間ごとの確認で繰り返さない。
    #[test]
    fn notifies_an_update_without_a_version_once() {
        let mut state = State::new();
        let update = Release {
            version: None,
            html_url: STORE_PAGE.into(),
            installer: None,
        };
        for effect in [CheckEffect::Notify, CheckEffect::Refresh] {
            let id = state.start_check(false);
            assert_eq!(state.checked(true, id, Ok(Some(update.clone()))), effect);
            assert_eq!(state.status, Status::Available(update.clone()));
        }
        let id = state.start_check(false);
        assert_eq!(state.checked(true, id, Ok(None)), CheckEffect::Refresh);
        assert_eq!(state.status, Status::Latest);
    }

    #[test]
    fn compare_versions() {
        assert_eq!(is_newer("0.10.0", "0.9.0"), Some(true));
        assert_eq!(is_newer("v0.9.1", "0.9.0"), Some(true));
        assert_eq!(is_newer("v1.0.0", "0.9.9"), Some(true));
        assert_eq!(is_newer("v0.9.0", "0.9.0"), Some(false));
        assert_eq!(is_newer("0.8.12", "0.9.0"), Some(false));
        for bad in ["", "v", "0.9", "0.9.0.1", "0.9.0-beta", "x.y.z", "0..1"] {
            assert_eq!(is_newer(bad, "0.9.0"), None, "{bad:?}");
        }
    }

    #[test]
    fn parse_release() {
        let json = r#"{"tag_name":"v0.9.1","html_url":"https://github.com/o/r/releases/tag/v0.9.1",
            "assets":[{"name":"Manent-0.9.1-portable.zip","browser_download_url":"https://github.com/z"},
                      {"name":"Manent-Setup-0.9.1.exe","browser_download_url":"https://github.com/s"}]}"#;
        assert_eq!(
            parse(json).unwrap(),
            Release {
                version: Some("0.9.1".into()),
                html_url: "https://github.com/o/r/releases/tag/v0.9.1".into(),
                installer: Some("https://github.com/s".into()),
            }
        );
        // インストーラの添付が無ければ None (ポータブルの zip を取り違えない)。
        let no_setup = json.replace("Manent-Setup-0.9.1.exe", "notes.txt");
        assert_eq!(parse(&no_setup).unwrap().installer, None);
        // 読めない tag はエラー (最新版扱いにしない)。
        assert!(parse(&json.replace("v0.9.1\",\"html", "nightly\",\"html")).is_err());
    }
}
