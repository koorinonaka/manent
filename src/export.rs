//! ピンの画像の書き出し: クリップボード (CF_DIB) と PNG 保存 (`IFileSaveDialog` + WIC)。
//! 動画ピンの書き出し: 一時 .gif をクリップボード (CF_HDROP と登録形式 `GIF`) と .gif の保存。

use std::fs::File;
use std::io::{self, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER, HBITMAP};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_BITMAP, CF_DIB, CF_HDROP};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::core::{HSTRING, PCWSTR, Result, w};

use crate::capture::Image;

/// 32bpp の下から上の DIB にして載せる (ペイントなどがそのまま貼れる)。
pub fn copy(hwnd: HWND, image: &Image) -> Result<()> {
    put(hwnd, vec![(CF_DIB.0 as u32, dib(image, false))])
}

/// 透明な所のある画像 (束の合成の空き): 透明を保つ PNG (登録形式 `PNG`) と、白に重ねた DIB を載せる
/// (Office・ブラウザなどアルファを読むアプリは先に載せた PNG を取る)。
pub fn copy_clear(hwnd: HWND, image: &Image) -> Result<()> {
    let png = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    put(
        hwnd,
        vec![
            (png, png_bytes(image)?),
            (CF_DIB.0 as u32, dib(image, true)),
        ],
    )
}

struct OpenClipboardGuard;

impl OpenClipboardGuard {
    fn open(hwnd: HWND) -> Result<Self> {
        unsafe { OpenClipboard(Some(hwnd))? };
        Ok(Self)
    }

    fn empty(&self) {
        let _ = unsafe { EmptyClipboard() };
    }

    fn set(&self, format: u32, mem: ClipboardMemory) -> Result<()> {
        mem.transfer(|handle| unsafe { SetClipboardData(format, Some(handle)) })
    }
}

impl Drop for OpenClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

struct ClipboardMemory(HGLOBAL);

impl ClipboardMemory {
    fn new(size: usize, fill: impl FnOnce(*mut u8)) -> Result<Self> {
        Self(unsafe { GlobalAlloc(GMEM_MOVEABLE, size)? }).fill(fill)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Self::new(bytes.len(), |ptr| unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        })
    }

    fn fill(self, fill: impl FnOnce(*mut u8)) -> Result<Self> {
        let ptr = lock_global(self.0)?;
        fill(ptr.as_ptr());
        let _ = unsafe { GlobalUnlock(self.0) };
        Ok(self)
    }

    fn transfer(self, set: impl FnOnce(HANDLE) -> Result<HANDLE>) -> Result<()> {
        set(HANDLE(self.0.0))?;
        // SetClipboardData が成功したハンドルは Windows が解放する。
        std::mem::forget(self);
        Ok(())
    }
}

impl Drop for ClipboardMemory {
    fn drop(&mut self) {
        let _released = unsafe { GlobalFree(Some(self.0)) };
        // GlobalFree の成功値は NULL。windows 0.62 はこの戻り値を Err に変換する。
        #[cfg(test)]
        if _released.is_err() {
            tests::FREED_HANDLE.set(Some(self.0));
        }
    }
}

fn lock_global(mem: HGLOBAL) -> Result<std::ptr::NonNull<u8>> {
    std::ptr::NonNull::new(unsafe { GlobalLock(mem) }.cast())
        .ok_or_else(windows::core::Error::from_thread)
}

/// クリップボードの中身を `formats` (形式, バイト列) に置き換える。
fn put(hwnd: HWND, formats: Vec<(u32, Vec<u8>)>) -> Result<()> {
    let clipboard = OpenClipboardGuard::open(hwnd)?;
    clipboard.empty();
    for (format, bytes) in formats {
        clipboard.set(format, ClipboardMemory::from_bytes(&bytes)?)?;
    }
    Ok(())
}

/// `BITMAPINFOHEADER` + 下から上の 32bpp の画素。`white` なら白の上に重ねて不透明にする。
fn dib(image: &Image, white: bool) -> Vec<u8> {
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: image.w as i32,
        biHeight: image.h as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: image.w * image.h * 4,
        ..Default::default()
    };
    let row = image.w as usize * 4;
    let mut out = Vec::with_capacity(size_of::<BITMAPINFOHEADER>() + row * image.h as usize);
    out.extend_from_slice(unsafe {
        std::slice::from_raw_parts(
            (&raw const header).cast::<u8>(),
            size_of::<BITMAPINFOHEADER>(),
        )
    });
    for y in (0..image.h as usize).rev() {
        let src = &image.bgra[y * row..(y + 1) * row];
        if white {
            for p in src.chunks_exact(4) {
                let a = p[3] as u32;
                let over = |c: u8| ((c as u32 * a + 255 * (255 - a)) / 255) as u8;
                out.extend_from_slice(&[over(p[0]), over(p[1]), over(p[2]), 255]);
            }
        } else {
            out.extend_from_slice(src);
        }
    }
    out
}

/// PNG にしたバイト列 (クリップボードの `PNG` 形式。MCP の画像の content も使う)。
pub(crate) fn png_bytes(image: &Image) -> Result<Vec<u8>> {
    use windows::Win32::System::Com::StructuredStorage::{
        CreateStreamOnHGlobal, GetHGlobalFromStream,
    };
    unsafe {
        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        encode_png(&stream, image)?;
        let mut stat = Default::default();
        stream.Stat(&mut stat, STATFLAG_NONAME)?;
        let len = stat.cbSize;
        let mem = GetHGlobalFromStream(&stream)?;
        let ptr = lock_global(mem)?.as_ptr();
        let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        let _ = GlobalUnlock(mem);
        Ok(bytes)
    }
}

/// 文字をクリップボードへ (CF_UNICODETEXT)。
pub fn copy_text(hwnd: HWND, text: &str) -> Result<()> {
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    set_clipboard(hwnd, CF_UNICODETEXT, wide.len() * 2, |ptr| unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.cast::<u16>(), wide.len());
    })
}

/// クリップボードの中身を 1 形式に置き換える。`fill` が `size` バイトを書く。
fn set_clipboard(hwnd: HWND, format: u32, size: usize, fill: impl FnOnce(*mut u8)) -> Result<()> {
    let clipboard = OpenClipboardGuard::open(hwnd)?;
    let mem = ClipboardMemory::new(size, fill)?;
    clipboard.empty();
    clipboard.set(format, mem)
}

/// 保存名のテンプレートの既定値。
pub const DEFAULT_TEMPLATE: &str = "Capture {yyyy}-{MM}-{dd} {HH}{mm}{ss}";

/// テンプレートを展開する。`{yyyy}` `{MM}` `{dd}` `{HH}` `{mm}` `{ss}` は時刻、`{n}` `{nn}` `{nnn}`… は連番 `n`
/// (n の数の桁に 0 で埋める)。知らない `{…}` はそのまま残す。返り値の bool は連番を含むか。
pub fn expand(template: &str, t: [u16; 6], n: u32) -> (String, bool) {
    let mut out = String::new();
    let mut counter = false;
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(j) = tail.find('}') else {
            out.push_str(tail);
            return (out, counter);
        };
        let key = &tail[1..j];
        match key {
            "yyyy" => out.push_str(&format!("{:04}", t[0])),
            "MM" => out.push_str(&format!("{:02}", t[1])),
            "dd" => out.push_str(&format!("{:02}", t[2])),
            "HH" => out.push_str(&format!("{:02}", t[3])),
            "mm" => out.push_str(&format!("{:02}", t[4])),
            "ss" => out.push_str(&format!("{:02}", t[5])),
            k if !k.is_empty() && k.bytes().all(|b| b == b'n') => {
                counter = true;
                out.push_str(&format!("{n:0w$}", w = k.len()));
            }
            _ => out.push_str(&tail[..=j]),
        }
        rest = &tail[j + 1..];
    }
    out.push_str(rest);
    (out, counter)
}

/// ファイル名に使えない字 (`\ / : * ? " < > |` と制御文字) を `_` にし、前後の空白と末尾の `.` を落とす。
/// 予約名 (CON・NUL など) は前に `_` を付ける。空になったら None。
/// 設定は手で書き換えられるので、入力のときでなく使うときに通す。
pub fn sanitize(name: &str) -> Option<String> {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_control() || r#"\/:*?"<>|"#.contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s = s.trim().trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() {
        return None;
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    Some(if reserved { format!("_{s}") } else { s })
}

struct GeneratedName {
    stem: String,
    has_counter: bool,
    corrected: bool,
}

fn generate_name(template: &str, t: [u16; 6], n: u32) -> GeneratedName {
    let (raw, has_counter) = expand(template, t, n);
    let stem = sanitize(&raw).unwrap_or_else(|| expand(DEFAULT_TEMPLATE, t, n).0);
    let corrected = stem != raw;
    GeneratedName {
        stem,
        has_counter,
        corrected,
    }
}

/// 既定のファイル名 (`ext` は拡張子)。
fn default_name(ext: &str, t: [u16; 6]) -> String {
    let stem = generate_name(DEFAULT_TEMPLATE, t, 1).stem;
    format!("{stem}.{ext}")
}

/// 保存先のフォルダ: 設定 `save_dir`、無ければピクチャ。
pub fn save_folder() -> Result<PathBuf> {
    if let Some(d) = crate::settings().save_dir.clone() {
        return Ok(d);
    }
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None)?;
        let path = p.to_string();
        CoTaskMemFree(Some(p.0 as _));
        Ok(PathBuf::from(path?))
    }
}

/// 排他的に作ったファイル。書き込み失敗や中断で手放したら消す。
pub struct ReservedFile {
    path: PathBuf,
    file: Option<File>,
}

impl ReservedFile {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write_with(|out| out.write_all(bytes))
    }

    pub fn write_with(
        &mut self,
        write: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut file = self.file.take().expect("export file already written");
        write(&mut file)
    }

    /// 保存できたファイルは残す。
    pub fn keep(mut self) -> PathBuf {
        std::mem::take(&mut self.path)
    }
}

impl Drop for ReservedFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.path.as_os_str().is_empty()
            && let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("export: remove {} failed: {err}", self.path.display());
        }
    }
}

/// 連番があれば空いている最小の番号、無ければ末尾に ` (2)` から付ける。
fn reserve(
    dir: &Path,
    template: &str,
    t: [u16; 6],
    ext: &str,
    limit: u32,
) -> io::Result<ReservedFile> {
    std::fs::create_dir_all(dir)?;
    let first = generate_name(template, t, 1);
    for k in 1..limit {
        let path = if k == 1 {
            dir.join(format!("{}.{ext}", first.stem))
        } else if first.has_counter {
            let stem = generate_name(template, t, k).stem;
            dir.join(format!("{stem}.{ext}"))
        } else {
            dir.join(format!("{} ({k}).{ext}", first.stem))
        };
        match File::create_new(&path) {
            Ok(file) => {
                return Ok(ReservedFile {
                    path,
                    file: Some(file),
                });
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            // Windows は候補名にディレクトリがあるとアクセス拒否を返す。
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied && path.exists() => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free file name",
    ))
}

pub fn local_time() -> [u16; 6] {
    let t = unsafe { GetLocalTime() };
    [t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond]
}

/// その場保存の先を確保する。設定のテンプレートを使い、既存名は上書きしない。
pub fn reserve_auto(ext: &str) -> Result<ReservedFile> {
    let dir = save_folder()?;
    let template = crate::settings().save_name.clone();
    Ok(reserve(&dir, &template, local_time(), ext, 100_000)?)
}

/// コピー用の一時ファイル (`ext` は `gif` か `mp4`) を確保する。
pub fn reserve_temp(ext: &str) -> io::Result<ReservedFile> {
    let dir = std::env::temp_dir().join(crate::PRODUCT_NAME);
    reserve(&dir, DEFAULT_TEMPLATE, local_time(), ext, 1000)
}

/// 今の時刻で展開した名前 (設定窓の例)。連番は 1。使えない名前なら既定のテンプレートの名前。
/// bool は、使えない字を置き換えたか落としたか (展開した名前と保存する名前が違う)。
pub fn preview(template: &str) -> (String, bool) {
    preview_at(template, local_time())
}

fn preview_at(template: &str, t: [u16; 6]) -> (String, bool) {
    let name = generate_name(template, t, 1);
    (name.stem, name.corrected)
}

/// クリップボードの文字 (CF_UNICODETEXT)。無ければ None。
pub fn paste_text(hwnd: HWND) -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        OpenClipboard(Some(hwnd)).ok()?;
        let text = GetClipboardData(CF_UNICODETEXT).ok().and_then(|h| {
            let mem = HGLOBAL(h.0);
            let ptr = GlobalLock(mem) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let s = windows::core::PCWSTR(ptr).to_string().ok();
            let _ = GlobalUnlock(mem);
            s
        });
        let _ = CloseClipboard();
        text
    }
}

/// クリップボードにある、ピンとして開けるもの。
pub enum Pasted {
    File(PathBuf),
    Image(Image),
}

/// クリップボードのファイル (先頭の 1 つ)・PNG・ビットマップを、この順で探す。どれも無ければ `None`。
/// ファイルが先: Manent の GIF と mp4 のコピーが動画ピンに戻る。PNG がビットマップより先: 透明を保つ。
pub fn paste_pin(hwnd: HWND) -> Result<Option<Pasted>> {
    let _clipboard = open_to_read(hwnd)?;
    let has = |format: u32| unsafe { IsClipboardFormatAvailable(format) }.is_ok();
    if has(CF_HDROP.0 as u32) {
        let drop = HDROP(unsafe { GetClipboardData(CF_HDROP.0 as u32)? }.0);
        let len = unsafe { DragQueryFileW(drop, 0, None) } as usize;
        let mut name = vec![0; len + 1];
        let len = unsafe { DragQueryFileW(drop, 0, Some(&mut name)) } as usize;
        if len > 0 {
            let path = std::ffi::OsString::from_wide(&name[..len]);
            return Ok(Some(Pasted::File(path.into())));
        }
    }
    let wic = &crate::ui::gfx().wic;
    let png = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    if has(png) {
        match clipboard_bytes(png).and_then(|b| crate::open::image_from_bytes(wic, &b)) {
            Ok(image) => return Ok(Some(Pasted::Image(image))),
            Err(e) => eprintln!("paste: PNG failed, trying the bitmap: {e}"),
        }
    }
    // DIB と DIBV5 だけが載っていても、Windows が CF_BITMAP を合成する。
    if has(CF_BITMAP.0 as u32) {
        let bitmap = HBITMAP(unsafe { GetClipboardData(CF_BITMAP.0 as u32)? }.0);
        return crate::open::image_from_bitmap(wic, bitmap).map(|i| Some(Pasted::Image(i)));
    }
    Ok(None)
}

/// コピーした直後は、履歴などの常駐アプリが短い間クリップボードを開いている。少し待って開き直す。
fn open_to_read(hwnd: HWND) -> Result<OpenClipboardGuard> {
    for _ in 0..9 {
        if let Ok(guard) = OpenClipboardGuard::open(hwnd) {
            return Ok(guard);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    OpenClipboardGuard::open(hwnd)
}

/// 開いているクリップボードの `format` の中身を写す。
fn clipboard_bytes(format: u32) -> Result<Vec<u8>> {
    unsafe {
        let mem = HGLOBAL(GetClipboardData(format)?.0);
        let ptr = lock_global(mem)?;
        let bytes = std::slice::from_raw_parts(ptr.as_ptr(), GlobalSize(mem)).to_vec();
        let _ = GlobalUnlock(mem);
        Ok(bytes)
    }
}

/// その場保存: 設定の保存先とテンプレートの名前で PNG を書く。
pub fn save_auto(image: &Image) -> Result<PathBuf> {
    let mut file = reserve_auto("png")?;
    file.write(&png_bytes(image)?)?;
    Ok(file.keep())
}

/// MCP の `save` (t261214-3c44): 設定の保存先に、呼び手が検査済みの名前 `stem` で PNG を書く。
/// 上書きはしない (同名があれば ` (2)` からの連番)。テンプレートとして展開はしない (`{n}` なども字のまま)。
pub(crate) fn save_named(image: &Image, stem: &str) -> Result<PathBuf> {
    let dir = save_folder()?;
    std::fs::create_dir_all(&dir)?;
    let bytes = png_bytes(image)?;
    for k in 1..100_000u32 {
        let path = if k == 1 {
            dir.join(format!("{stem}.png"))
        } else {
            dir.join(format!("{stem} ({k}).png"))
        };
        match File::create_new(&path) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(&bytes) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(err.into());
                }
                return Ok(path);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            // Windows は候補名にディレクトリがあるとアクセス拒否を返す。
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied && path.exists() => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free file name").into())
}

/// 名前を付けて保存する。書き込みが完了した同じディレクトリのファイルで置換する。
pub fn save_as_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace_after_write(path, |file| file.write_all(bytes))
}

pub fn replace_after_write(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let ext = if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("tmp"))
    {
        "stage"
    } else {
        "tmp"
    };
    let mut staged = reserve(dir, ".manent-save-{n}", [0; 6], ext, 100_000)?;
    {
        let mut file = staged.file.take().expect("new reservation");
        write(&mut file)?;
        file.sync_all()?;
    }
    std::fs::rename(staged.path(), path)?;
    staged.keep();
    Ok(())
}

/// 保存ダイアログを出し、選ばれたら PNG で書く。取り消しは `Ok(None)`。
/// 初期フォルダは `dir` (設定 `save_dir`)、無ければピクチャ。
pub fn save(hwnd: HWND, image: &Image, dir: Option<&Path>) -> Result<Option<PathBuf>> {
    let Some(path) = ask_path(hwnd, "png", dir)? else {
        return Ok(None);
    };
    save_as_bytes(&path, &png_bytes(image)?)?;
    Ok(Some(path))
}

/// 保存ダイアログ (`ext` は `png`・`gif`・`mp4`)。取り消しは `Ok(None)`。
/// `gif` と `mp4` は動画ピンの書き出しで、ファイルの種類で GIF と mp4 を選び替えられる (初めは `ext`)。
/// 書く形式は呼び手が返った拡張子で決める。
pub fn ask_path(hwnd: HWND, ext: &str, dir: Option<&Path>) -> Result<Option<PathBuf>> {
    let spec = |name, spec| COMDLG_FILTERSPEC {
        pszName: name,
        pszSpec: spec,
    };
    let (types, index) = match ext {
        "gif" | "mp4" => (
            vec![spec(w!("GIF"), w!("*.gif")), spec(w!("MP4"), w!("*.mp4"))],
            if ext == "gif" { 1 } else { 2 },
        ),
        _ => (vec![spec(w!("PNG"), w!("*.png"))], 1),
    };
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetFileTypes(&types)?;
        dialog.SetFileTypeIndex(index)?;
        dialog.SetDefaultExtension(&HSTRING::from(ext))?;
        dialog.SetFileName(&HSTRING::from(default_name(ext, local_time())))?;
        show_path_dialog(&dialog, dir, || {
            save_dialog_accepted(dialog.Show(Some(hwnd)))
        })
    }
}

/// ピンで開く画像か動画を選ぶダイアログ。取り消しは `Ok(None)`。画像の拡張子は `packaging/AppxManifest.xml` と揃える。
pub fn ask_open(title: &str, dir: Option<&Path>) -> Result<Option<PathBuf>> {
    let mut pattern = String::from("*.png;*.jpg;*.jpeg;*.jpe;*.bmp;*.gif;*.webp;*.tif;*.tiff");
    for ext in crate::video::EXTENSIONS {
        pattern += &format!(";*.{ext}");
    }
    let pattern = HSTRING::from(pattern);
    let types = [COMDLG_FILTERSPEC {
        pszName: PCWSTR(pattern.as_ptr()),
        pszSpec: PCWSTR(pattern.as_ptr()),
    }];
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(dialog.GetOptions()? | FOS_FORCEFILESYSTEM)?;
        dialog.SetFileTypes(&types)?;
        dialog.SetTitle(&HSTRING::from(title))?;
        // 持ち主は付けない。トレイの窓は見えないので、付けるとダイアログがタスクバーに出ない。
        show_path_dialog(&dialog, dir, || save_dialog_accepted(dialog.Show(None)))
    }
}

fn save_dialog_accepted(result: Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if e.code() == windows::Win32::Foundation::ERROR_CANCELLED.to_hresult() => Ok(false),
        Err(e) => Err(e),
    }
}

/// 初期フォルダを設定して表示し、選択したファイルまたはフォルダのパスを返す。
pub(crate) fn show_path_dialog(
    dialog: &IFileDialog,

    dir: Option<&Path>,
    show: impl FnOnce() -> Result<bool>,
) -> Result<Option<PathBuf>> {
    unsafe {
        let folder: Option<IShellItem> = match dir {
            Some(d) => SHCreateItemFromParsingName(&HSTRING::from(d.as_os_str()), None).ok(),
            None => SHGetKnownFolderItem(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None).ok(),
        };
        if let Some(f) = folder {
            let _ = dialog.SetFolder(&f);
        }
        if !show()? {
            return Ok(None);
        }
        let item = dialog.GetResult()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = name.to_string();
        CoTaskMemFree(Some(name.0 as _));
        Ok(Some(PathBuf::from(path?)))
    }
}

/// CF_HDROP の中身: `DROPFILES` と 1 つのファイル名。
fn drop_files(path: &Path) -> Vec<u8> {
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        fWide: true.into(),
        ..Default::default()
    };
    let mut drop = unsafe {
        std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>())
    }
    .to_vec();
    // ファイル名の並び: 1 つの名前と、終わりの 2 つの NUL。
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    drop.extend(wide.iter().flat_map(|c| c.to_le_bytes()));
    drop
}

/// 一時 .mp4 (`path`) をファイル (CF_HDROP) としてクリップボードに載せる。
pub fn copy_file(hwnd: HWND, path: &Path) -> Result<()> {
    let drop = drop_files(path);
    set_clipboard(hwnd, CF_HDROP.0 as u32, drop.len(), |p| unsafe {
        std::ptr::copy_nonoverlapping(drop.as_ptr(), p, drop.len())
    })
}

/// 一時 .gif (`path`、中身は `bytes`) をクリップボードに載せる: ファイル (CF_HDROP) と登録形式 `GIF`。
/// Explorer はファイルとして、チャットはアニメーションのまま貼れる。
pub fn copy_gif(hwnd: HWND, path: &Path, bytes: &[u8]) -> Result<()> {
    let drop = drop_files(path);
    let clipboard = OpenClipboardGuard::open(hwnd)?;
    let (hdrop, gif) = (
        ClipboardMemory::from_bytes(&drop),
        ClipboardMemory::from_bytes(bytes),
    );
    let hdrop = hdrop?;
    let gif = gif?;
    clipboard.empty();
    let a = clipboard.set(CF_HDROP.0 as u32, hdrop);
    let b = clipboard.set(unsafe { RegisterClipboardFormatW(w!("GIF")) }, gif);
    if b.is_err() {
        // 部分的に載ったファイル名を残すと、一時ファイルを片付けた後に貼れない。
        clipboard.empty();
    }
    a.and(b)
}

#[cfg(any(debug_assertions, test))]
pub fn write_png(path: &Path, image: &Image) -> Result<()> {
    let wic = &crate::ui::gfx().wic;
    unsafe {
        let stream = wic.CreateStream()?;
        stream.InitializeFromFilename(
            &HSTRING::from(path.as_os_str()),
            0x4000_0000, /* GENERIC_WRITE */
        )?;
        encode_png(&stream, image)
    }
}

/// `stream` へ PNG (32bpp BGRA) を書く。
fn encode_png(stream: &IStream, image: &Image) -> Result<()> {
    let wic = &crate::ui::gfx().wic;
    unsafe {
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
        let frame = frame.unwrap();
        frame.Initialize(None)?;
        frame.SetSize(image.w, image.h)?;
        let mut format = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut format)?;
        frame.WritePixels(image.h, image.w * 4, &image.bgra)?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_FAIL;

    #[test]
    fn save_dialog_distinguishes_cancel_from_failure() {
        use windows::Win32::Foundation::ERROR_CANCELLED;
        assert!(save_dialog_accepted(Ok(())).unwrap());
        assert!(!save_dialog_accepted(Err(ERROR_CANCELLED.to_hresult().into())).unwrap());
        assert_eq!(
            save_dialog_accepted(Err(E_FAIL.into())).unwrap_err().code(),
            E_FAIL
        );
    }

    #[test]
    fn save_as_preserves_target_on_write_and_replace_errors() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("manent-save-as-test-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let target = dir.join("video.gif");
        let partial = |f: &mut File| -> io::Result<()> {
            f.write_all(b"partial")?;
            Err(io::Error::other("injected write failure"))
        };
        assert!(replace_after_write(&target, partial).is_err());
        assert_eq!(dir.read_dir()?.count(), 0);
        std::fs::write(&target, b"original")?;
        assert!(replace_after_write(&target, partial).is_err());
        assert_eq!(std::fs::read(&target)?, b"original");
        let locked = File::options().read(true).share_mode(1).open(&target)?;
        assert!(save_as_bytes(&target, b"new").is_err());
        drop(locked);
        assert_eq!(std::fs::read(&target)?, b"original");
        assert_eq!(dir.read_dir()?.count(), 1);
        save_as_bytes(&target, b"new")?;
        assert_eq!(std::fs::read(&target)?, b"new");
        std::fs::remove_file(target)?;
        std::fs::remove_dir(dir)
    }

    // 解放後の番号は別スレッドで即座に再利用される。解放した側で結果を記録する。
    thread_local! {
        pub(super) static FREED_HANDLE: std::cell::Cell<Option<HGLOBAL>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn clipboard_memory_frees_after_lock_failure_without_writing() -> Result<()> {
        // 0 バイトの可動メモリは破棄済みとして扱われ、GlobalLock が失敗する。
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, 0)? };
        let result = ClipboardMemory(handle).fill(|_| panic!("filled after a failed lock"));
        assert!(result.is_err());
        assert_eq!(FREED_HANDLE.take(), Some(handle));
        Ok(())
    }

    #[test]
    fn clipboard_memory_frees_after_registration_failure() -> Result<()> {
        let mem = ClipboardMemory::from_bytes(b"gif")?;
        let handle = mem.0;
        let result = mem.transfer(|passed| {
            assert_eq!(passed, HANDLE(handle.0));
            Err(E_FAIL.into())
        });
        assert_eq!(result.unwrap_err().code(), E_FAIL);
        assert_eq!(FREED_HANDLE.take(), Some(handle));
        Ok(())
    }

    #[test]
    fn clipboard_memory_transfers_only_after_successful_registration() -> Result<()> {
        let mem = ClipboardMemory::from_bytes(b"gif")?;
        let handle = mem.0;
        mem.transfer(|passed| {
            assert_eq!(passed, HANDLE(handle.0));
            Ok(passed)
        })?;
        assert_eq!(FREED_HANDLE.take(), None);
        let result = unsafe { GlobalSize(handle) };
        let _ = unsafe { GlobalFree(Some(handle)) };
        assert!(result >= 3);
        Ok(())
    }

    #[test]
    fn reserves_distinct_names_before_writing() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("manent-export-test-{}", std::process::id()));
        let t = [2026, 11, 7, 9, 5, 3];
        for (template, paths) in [
            (
                "fixed",
                [
                    "fixed.gif",
                    "fixed (2).gif",
                    "fixed (3).gif",
                    "fixed (4).gif",
                ],
            ),
            (
                "count-{nn}",
                [
                    "count-01.gif",
                    "count-02.gif",
                    "count-03.gif",
                    "count-04.gif",
                ],
            ),
        ] {
            let [existing, first, second, failed] = paths.map(|name| dir.join(name));
            let mut old = reserve(&dir, template, t, "gif", 1000)?;
            old.write(b"existing")?;
            let mut a = reserve(&dir, template, t, "gif", 1000)?;
            let mut b = reserve(&dir, template, t, "gif", 1000)?;
            assert_eq!(a.path(), first);
            assert_eq!(b.path(), second);
            assert_eq!(old.path(), existing);
            b.write(b"second")?;
            a.write(b"first")?;

            let aborted = || -> io::Result<()> {
                let mut file = reserve(&dir, template, t, "gif", 1000)?;
                assert_eq!(file.path(), failed);
                file.write(b"partial")?;
                Err(io::Error::other("export failed after writing"))
            };
            assert_eq!(
                aborted().unwrap_err().to_string(),
                "export failed after writing"
            );
            assert!(!failed.exists());
            assert_eq!(std::fs::read(&existing)?, b"existing");
            assert_eq!(std::fs::read(&first)?, b"first");
            assert_eq!(std::fs::read(&second)?, b"second");
            drop(a);
            assert!(!first.exists());
            assert_eq!(std::fs::read(&second)?, b"second");
            assert_eq!(b.keep(), second);
            assert_eq!(std::fs::read(&second)?, b"second");
            std::fs::remove_file(second)?;
        }
        let folder = dir.join("folder.gif");
        std::fs::create_dir(&folder)?;
        let cancelled = reserve(&dir, "folder", t, "gif", 1000)?;
        let name = dir.join("folder (2).gif");
        assert_eq!(cancelled.path(), name);
        drop(cancelled);
        assert!(!name.exists());
        std::fs::remove_dir(folder)?;
        std::fs::remove_dir(dir)
    }

    #[test]
    fn preview_matches_first_reserved_name() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("manent-name-test-{}", std::process::id()));
        let t = [2026, 11, 7, 9, 5, 3];
        let default_stem = "Capture 2026-11-07 090503";
        assert_eq!(default_name("png", t), format!("{default_stem}.png"));
        assert_eq!(default_name("gif", t), format!("{default_stem}.gif"));

        for (template, stem, corrected) in [
            (DEFAULT_TEMPLATE, default_stem, false),
            ("{nn}", "01", false),
            ("con", "_con", true),
            (" .. ", default_stem, true),
            ("{unknown}", "{unknown}", false),
            ("shot:{nn}", "shot_01", true),
        ] {
            let (preview, warning) = preview_at(template, t);
            assert_eq!(preview, stem, "{template}");
            assert_eq!(warning, corrected, "{template}");
            let file = reserve(&dir, template, t, "gif", 1000)?;
            assert_eq!(
                file.path(),
                dir.join(format!("{preview}.gif")),
                "{template}"
            );
            if template == "shot:{nn}" {
                let next = reserve(&dir, template, t, "gif", 1000)?;
                assert_eq!(next.path(), dir.join("shot_02.gif"));
            }
        }
        std::fs::remove_dir(dir)
    }

    /// 既定のテンプレートは前の版の既定の名前と同じ。連番は桁を埋め、知らない `{…}` は残す。
    #[test]
    fn template_expands() {
        let t = [2026, 11, 7, 9, 5, 3];
        let cases = [
            (DEFAULT_TEMPLATE, 1, "Capture 2026-11-07 090503", false),
            ("shot_{nnn}", 7, "shot_007", true),
            ("{n}-{yyyy}{MM}{dd}", 12, "12-20261107", true),
            ("{x}{", 1, "{x}{", false),
        ];
        for (tpl, n, want, counter) in cases {
            assert_eq!(expand(tpl, t, n), (want.to_string(), counter), "{tpl}");
        }
    }

    #[test]
    fn sanitize_names() {
        assert_eq!(sanitize(r"a/b:c?.").as_deref(), Some("a_b_c_"));
        assert_eq!(sanitize(" .. "), None);
        assert_eq!(sanitize("con").as_deref(), Some("_con"));
        assert_eq!(sanitize("COM1.x").as_deref(), Some("_COM1.x"));
        assert_eq!(sanitize("COMMA").as_deref(), Some("COMMA"));
    }

    /// 透明は白、半透明は白に重ね、不透明はそのまま。行は下から上。
    #[test]
    fn dib_flattens_on_white_bottom_up() {
        let image = Image {
            w: 1,
            h: 3,
            bgra: vec![10, 20, 30, 255, 0, 0, 0, 0, 0, 0, 0, 128],
        };
        let px = &dib(&image, true)[size_of::<BITMAPINFOHEADER>()..];
        assert_eq!(
            px,
            [127, 127, 127, 255, 255, 255, 255, 255, 10, 20, 30, 255]
        );
    }
}
