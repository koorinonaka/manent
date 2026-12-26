//! 録画のフレームとサムネイルを貯める一時ファイル (`Spool`) と、サムネイルの列 (`Thumbs`)。
//!
//! 置き場は `%TEMP%\Manent` (`std::env::temp_dir` は `GetTempPath2W`)。ファイルは `FILE_FLAG_DELETE_ON_CLOSE` で開くので、
//! 最後の `Arc<Spool>` が落ちるか、アプリが落ちて OS がハンドルを閉じた時点で消える。電源断などで残った分は起動時に `sweep` で消す。

use std::fs::{File, OpenOptions};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE, GetDiskFreeSpaceExW,
};
use windows::core::HSTRING;

/// 一時ファイルの置き場。
pub fn dir() -> PathBuf {
    std::env::temp_dir().join(crate::PRODUCT_NAME)
}

/// 起動時の掃除: 置き場に残った `*.spool` を消す。単一起動なので、動いている別のインスタンスのファイルは無い
/// (開いているファイルは共有を許していないので消えない)。同じ置き場のほかのファイル (コピーの一時 GIF・mp4 の書き出し中) は消さない。
pub fn sweep() {
    let Ok(entries) = std::fs::read_dir(dir()) else {
        return;
    };
    let n = entries
        .flatten()
        .filter(|e| {
            let p = e.path();
            p.extension().is_some_and(|x| x == "spool") && std::fs::remove_file(p).is_ok()
        })
        .count();
    if n > 0 {
        eprintln!("spool: removed {n} leftover files");
    }
}

/// 置き場のボリュームの、このユーザーが使える空き (バイト)。読めなければ `None`。
pub fn free_bytes() -> Option<u64> {
    let d = dir();
    let _ = std::fs::create_dir_all(&d);
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(d.as_os_str()), Some(&mut free), None, None) }
        .ok()?;
    Some(free)
}

/// 書き足すだけの一時ファイル。書いた位置 (`append` の戻り値) で読み戻す。複数の糸から `&self` で使える。
pub struct Spool {
    file: File,
    /// ファイルの道 (壊れたときの知らせに出す)。
    path: PathBuf,
    /// 書いた長さ。書き足しはこの鍵の中で行う。
    len: Mutex<u64>,
    #[cfg(test)]
    pub(crate) fail_write_at: std::sync::atomic::AtomicU64,
}

impl Spool {
    /// 置き場に新しいファイルを作る。
    /// shortcut: 作れない・書けない (置き場が無い、ディスクが満杯) とパニックする。空きを見て止まるのは録画だけで、
    /// 貼り付けの詰め直し (`FrameStore::splice`、UI の糸)・GIF と動画を開く (`open`・`video`) は空きを見ずに書く。
    /// 上限「なし」の録画 (t261210-c2db) で空きの近くまで貯めると起きうる。起きるなら書く前に空きを見て断る道を足す。
    pub fn new() -> Arc<Spool> {
        Self::try_new().expect("create spool")
    }

    pub fn try_new() -> std::io::Result<Arc<Spool>> {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = dir();
        std::fs::create_dir_all(&d)?;
        let path = d.join(format!(
            "{}-{}.spool",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .attributes(FILE_ATTRIBUTE_TEMPORARY.0)
            .open(&path)?;
        Ok(Arc::new(Spool {
            file,
            path,
            len: Mutex::new(0),
            #[cfg(test)]
            fail_write_at: std::sync::atomic::AtomicU64::new(u64::MAX),
        }))
    }

    /// `parts` を続けて書き足し、先頭の位置を返す。
    pub fn append<P: AsRef<[u8]>>(&self, parts: &[P]) -> u64 {
        self.try_append(parts).expect("write spool")
    }

    pub fn try_append<P: AsRef<[u8]>>(&self, parts: &[P]) -> std::io::Result<u64> {
        let mut len = self.len.lock().unwrap_or_else(|e| e.into_inner());
        let off = *len;
        #[cfg(test)]
        if off >= self.fail_write_at.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("injected spool write failure"));
        }
        let mut end = off;
        for p in parts {
            let mut p = p.as_ref();
            while !p.is_empty() {
                let n = self.file.seek_write(p, end)?;
                if n == 0 {
                    return Err(std::io::ErrorKind::WriteZero.into());
                }
                p = &p[n..];
                end += n as u64;
            }
        }
        *len = end;
        Ok(off)
    }

    /// 位置 `off` から `buf` の長さだけ読む。
    pub fn read(&self, mut off: u64, mut buf: &mut [u8]) {
        while !buf.is_empty() {
            let n = self
                .file
                .seek_read(buf, off)
                .unwrap_or_else(|e| panic!("一時ファイル {} を読めない: {e}", self.path.display()));
            assert!(n > 0, "一時ファイルが書いた長さより短い");
            buf = &mut buf[n..];
            off += n as u64;
        }
    }

    /// 書いた長さ (バイト)。
    pub fn len(&self) -> u64 {
        *self.len.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// フィルムストリップのサムネイル (どれも同じ大きさの BGRA) の列。画素は一時ファイルにあり、ここは位置だけ持つ。
/// 同じ絵の続き (`push_repeat`) は前と同じ位置を指し、書き足さない。
#[derive(Clone)]
pub struct Thumbs {
    spool: Arc<Spool>,
    /// 1 枚のバイト数。
    size: usize,
    at: Vec<u64>,
}

impl Thumbs {
    /// `size` (幅, 高さ) のサムネイルを `spool` に貯める空の列。
    pub fn new(spool: Arc<Spool>, (w, h): (u32, u32)) -> Self {
        Self {
            spool,
            size: w as usize * h as usize * 4,
            at: Vec::new(),
        }
    }

    pub fn push(&mut self, bgra: &[u8]) {
        self.try_push(bgra).expect("write thumbnail");
    }

    pub fn try_push(&mut self, bgra: &[u8]) -> std::io::Result<()> {
        assert_eq!(bgra.len(), self.size, "サムネイルの大きさが違う");
        self.at.push(self.spool.try_append(&[bgra])?);
        Ok(())
    }

    /// 前と同じ絵を並べる (書き足さない)。前が無ければ黒の 1 枚を書く。
    pub fn push_repeat(&mut self) {
        match self.at.last() {
            Some(&off) => self.at.push(off),
            None => self.push(&vec![0; self.size]),
        }
    }

    pub fn len(&self) -> usize {
        self.at.len()
    }

    /// このサムネイル列が指す一時ファイル内での、画素の位置。
    pub fn offset(&self, i: usize) -> Option<u64> {
        self.at.get(i).copied()
    }

    /// `i` 番目の画素。
    pub fn get(&self, i: usize) -> Option<Vec<u8>> {
        let off = self.offset(i)?;
        let mut px = vec![0; self.size];
        self.spool.read(off, &mut px);
        Some(px)
    }

    /// 添字 `idx` の順に拾った列 (同じ一時ファイルを指す)。
    pub fn pick(&self, idx: &[usize]) -> Thumbs {
        Thumbs {
            at: idx.iter().map(|&i| self.at[i]).collect(),
            ..self.clone_empty()
        }
    }

    /// `at` の前に `mid` を挟んだ列 (位置だけ。書き足さない)。`mid` は同じファイルの列 (同じピンの中のコピー)。
    pub fn spliced(&self, at: usize, mid: &Thumbs) -> Thumbs {
        assert!(
            Arc::ptr_eq(&self.spool, &mid.spool),
            "フレームのコピーは同じピンの中でだけ貼る"
        );
        let at = at.min(self.at.len());
        let mut at_ = self.at[..at].to_vec();
        at_.extend_from_slice(&mid.at);
        at_.extend_from_slice(&self.at[at..]);
        Thumbs {
            at: at_,
            ..self.clone_empty()
        }
    }

    fn clone_empty(&self) -> Thumbs {
        Thumbs {
            spool: self.spool.clone(),
            size: self.size,
            at: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thumb(v: u8) -> Vec<u8> {
        vec![v; 8]
    }

    /// 繰り返しは書き足さず前の絵を指す。挿入の後も、添字の i 番目は元の i 番目の絵。
    #[test]
    fn thumbs_repeat_points_back_and_splice_keeps_order() {
        let spool = Spool::new();
        let mut t = Thumbs::new(spool.clone(), (2, 1));
        t.push(&thumb(1));
        t.push_repeat();
        t.push(&thumb(2));
        let one = 2 * 4;
        assert_eq!(spool.len(), 2 * one as u64, "繰り返しは書き足さない");
        let got: Vec<_> = (0..t.len()).map(|i| t.get(i).unwrap()).collect();
        assert_eq!(got, [thumb(1), thumb(1), thumb(2)]);

        // 挿入は位置だけ (書き足さない)。
        let clip = t.pick(&[2, 0]);
        let s = t.spliced(1, &clip);
        assert_eq!(spool.len(), 2 * one as u64);
        let got: Vec<_> = (0..s.len()).map(|i| s.get(i).unwrap()).collect();
        assert_eq!(got, [thumb(1), thumb(2), thumb(1), thumb(1), thumb(2)]);
        // 元の列は変わらない (元に戻すの履歴が持つ)。
        assert_eq!(t.len(), 3);
        assert_eq!(t.get(1).unwrap(), thumb(1));
    }

    /// 置き場のファイルは最後の `Arc` が落ちると消える。
    #[test]
    fn spool_file_is_deleted_when_dropped() {
        let spool = Spool::new();
        spool.append(&[[1u8; 16]]);
        let path = spool.path.clone();
        assert!(
            path.starts_with(dir()) && path.exists(),
            "{}",
            path.display()
        );
        let other = spool.clone();
        drop(spool);
        assert!(path.exists(), "ほかの Arc が持つ間は残る");
        drop(other);
        assert!(!path.exists(), "落としたら消える");
    }
}
