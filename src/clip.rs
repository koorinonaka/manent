//! 録画フレームの差分圧縮ストア (`FrameStore`) と GIF 書き出し (`encode_gif_within`)。

// ponytail: 上限は時間のみ。変化の多い大画面で bytes() が膨らむなら byte 上限を足す

use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use quantette::color_space::{oklab_to_srgb8, srgb8_to_oklab};
use quantette::deps::palette::Srgb;
use quantette::{ImageRef, Pipeline};

use crate::settings::GIF_SCALES;
use crate::spool::Spool;

/// 復元済みの 1 フレーム。
pub struct Frame {
    pub bgra: Vec<u8>,
}

/// 画素の矩形 (左上と幅・高さ)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    fn union(self, o: Rect) -> Rect {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect {
            x,
            y,
            w: (self.x + self.w).max(o.x + o.w) - x,
            h: (self.y + self.h).max(o.y + o.h) - y,
        }
    }
}

struct Stored {
    timestamp: Duration,
    /// 書き換える矩形。キーフレームは全面。`None` は前フレームと同一。
    rect: Option<Rect>,
    /// 矩形の行を連結し、行の帯ごとに lz4 で圧縮したもの (`pack`) の、一時ファイルの中の位置と帯ごとの長さ。
    /// 帯は `off` から続けて並ぶ。前フレームと同一なら長さは空。
    off: u64,
    lens: Box<[u32]>,
}

impl Stored {
    fn packed(&self) -> usize {
        self.lens.iter().map(|&n| n as usize).sum()
    }
}

pub struct FrameStore {
    /// 圧縮データを書く一時ファイル。`splice` で作った置き場は元と同じファイルを指す。
    spool: Arc<Spool>,
    width: u32,
    height: u32,
    keyframe_interval: usize,
    frames: Vec<Stored>,
    /// フレームごとの、前フレームと違う画素の割合 (0..=1)。先頭は 0。録画時の値で、削除しても数え直さない。
    diffs: Vec<f32>,
    /// 最後に push したフレーム (差分の基準)。`finish` で解放する。
    prev: Vec<u8>,
    /// フレームごとの論理圧縮長の合計。同じキーへの参照も数える。一時ファイルの実長は spool.len()。
    packed: usize,
}

impl FrameStore {
    /// 新しい一時ファイルに貯める置き場。
    pub fn new(width: u32, height: u32, keyframe_interval: usize) -> Self {
        Self::with_spool(Spool::new(), width, height, keyframe_interval)
    }

    pub(crate) fn with_spool(
        spool: Arc<Spool>,
        width: u32,
        height: u32,
        keyframe_interval: usize,
    ) -> Self {
        assert!(width > 0 && height > 0, "空の画面は録画しない");
        Self {
            spool,
            width,
            height,
            keyframe_interval: keyframe_interval.max(1),
            frames: Vec::new(),
            diffs: Vec::new(),
            prev: vec![0; width as usize * height as usize * 4],
            packed: 0,
        }
    }

    #[cfg(any(debug_assertions, test))]
    pub fn push(&mut self, bgra: &[u8], timestamp: Duration) {
        self.push_rows(bgra, timestamp, None);
    }

    /// `push` の、前フレームから変わりうる行 (`rows`) を呼び手が知っているときの口。`None` は全面。
    /// `rows` の外の行は前フレームと同じこと (呼び手の約束)。差の走査をその行に絞り、結果は全面の走査と同じ。
    #[cfg(any(debug_assertions, test))]
    pub fn push_rows(&mut self, bgra: &[u8], timestamp: Duration, rows: Option<Range<usize>>) {
        self.try_push_rows(bgra, timestamp, rows)
            .expect("write frame");
    }

    pub fn try_push_rows(
        &mut self,
        bgra: &[u8],
        timestamp: Duration,
        rows: Option<Range<usize>>,
    ) -> std::io::Result<()> {
        let w = self.width as usize;
        let (changed, rect) = self.stats(&self.prev, bgra, rows);
        // 最初のフレームは全面を基準へ写す。ほかは値が違う矩形だけ写せば `prev` は `bgra` と同じになる。
        let put_rect = if self.frames.is_empty() {
            Some(self.full())
        } else {
            rect
        };
        self.record(timestamp, changed, rect, Some(bgra))?;
        if let Some(r) = put_rect {
            crate::insight_scope!("store_put");
            let rows = if r.w == w {
                Cow::Borrowed(&bgra[r.y * w * 4..(r.y + r.h) * w * 4])
            } else {
                Cow::Owned(extract(bgra, w, r))
            };
            put(&mut self.prev, w, r, &rows);
        }
        Ok(())
    }

    /// `push` の、バッファの所有権を受け取る口 (録画の保存段)。写さずに差分の基準 (`prev`) と入れ替え、
    /// 古い基準を返す (呼び手が次のコマの書き先に使い回す)。貯める物は `push` と同じ。
    pub fn push_owned(&mut self, mut bgra: Vec<u8>, timestamp: Duration) -> Vec<u8> {
        std::mem::swap(&mut self.prev, &mut bgra);
        let (changed, rect) = self.stats(&bgra, &self.prev, None);
        self.record(timestamp, changed, rect, None)
            .expect("write frame");
        bgra
    }

    /// 前のフレームと同じフレームを貯める (走査しない)。`push` に前と同じ画素を渡したのと同じ物を貯める。
    pub fn push_repeat(&mut self, timestamp: Duration) {
        assert!(!self.prev.is_empty(), "finish の後に push した");
        self.record(timestamp, 0, None, None).expect("write frame");
    }

    /// 前フレーム `prev` と `bgra` の、目に見えて違う画素の数と、値が違う矩形。最初のフレームは `(0, None)`。
    fn stats(&self, prev: &[u8], bgra: &[u8], rows: Option<Range<usize>>) -> (usize, Option<Rect>) {
        assert_eq!(
            bgra.len(),
            prev.len(),
            "BGRA の長さが画面サイズと違う (または finish の後)"
        );
        if self.frames.is_empty() {
            return (0, None);
        }
        let w = self.width as usize;
        // 前フレームとの差の割合と矩形は 1 度の並列の走査で求める (録画の 1 コマの大半だった)。
        crate::insight_scope!("store_diff");
        let rows = rows.unwrap_or(0..self.height as usize);
        let span = rows.start * w * 4..rows.end * w * 4;
        debug_assert!(
            prev[..span.start] == bgra[..span.start] && prev[span.end..] == bgra[span.end..],
            "push_rows: {rows:?} の外の行が前フレームと違う"
        );
        let (n, r) = diff_stats(&prev[span.clone()], &bgra[span], w);
        (
            n,
            r.map(|r| Rect {
                y: r.y + rows.start,
                ..r
            }),
        )
    }

    /// 前のキー以降の差分がすべて空なら、そのキーと同じ圧縮データから復元できる。
    /// キー境界でだけ呼ぶ。splice で写した前半も通常のフレーム列と同じ規則で扱う。
    fn unchanged_key(&self) -> Option<&Stored> {
        let start = self.frames.len().checked_sub(self.keyframe_interval)?;
        let (key, deltas) = self.frames[start..].split_first()?;
        deltas.iter().all(|f| f.rect.is_none()).then_some(key)
    }

    /// 3 つの push の口の共通の後半。キーフレームは全面の復元の起点にし、差の割合は直前のフレームと比べる。
    fn record(
        &mut self,
        timestamp: Duration,
        changed: usize,
        rect: Option<Rect>,
        input: Option<&[u8]>,
    ) -> std::io::Result<()> {
        let pixels = input.unwrap_or(&self.prev);
        let w = self.width as usize;
        let key = self.frames.len().is_multiple_of(self.keyframe_interval);
        // rect は全チャンネルのバイト差。表示用の差分率は小さな差を無視するので使えない。
        let reused = if key && rect.is_none() {
            self.unchanged_key()
        } else {
            None
        };
        let rect = if key { Some(self.full()) } else { rect };
        let (off, lens) = match (reused, rect) {
            (Some(previous), _) => (previous.off, previous.lens.clone()),
            (None, Some(r)) => {
                // 全幅の矩形は行が連続しているので、そのまま圧縮する。
                let rows = if r.w == w {
                    Cow::Borrowed(&pixels[r.y * w * 4..(r.y + r.h) * w * 4])
                } else {
                    crate::insight_scope!("store_put");
                    Cow::Owned(extract(pixels, w, r))
                };
                let bands = {
                    crate::insight_scope!("store_lz4");
                    pack(&rows, r.w * 4)
                };
                let lens = bands.iter().map(|b| b.len() as u32).collect();
                let off = {
                    crate::insight_scope!("store_spool");
                    self.spool.try_append(&bands)?
                };
                (off, lens)
            }
            (None, None) => (0, Box::default()),
        };
        let s = Stored {
            timestamp,
            rect,
            off,
            lens,
        };
        self.packed += s.packed();
        self.diffs
            .push(changed as f32 / (pixels.len() / 4).max(1) as f32);
        self.frames.push(s);
        Ok(())
    }

    /// 追加中の最後のコマの BGRA。最初の追加前と finish 後には基準画素がない。
    pub(crate) fn repeat_candidate(&self) -> Option<&[u8]> {
        let last = self.frames.last()?;
        // 動きが続く間は通常のコピーと差分計算だけにし、静止に戻った次のコマから比較する。
        (self.frames.len() == 1 || last.rect.is_none())
            .then_some(self.prev.as_slice())
            .filter(|pixels| !pixels.is_empty())
    }

    /// push を終える。差分の基準 (`prev`、w×h×4) を解放する。以後は push しない。
    pub fn finish(&mut self) {
        self.prev = Vec::new();
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// フレームの貼り付け: `at` の前に `from` のフレーム `src` を順に挟んだ新しい置き場。時刻は `ts` (新しい並びの分)。
    /// `0..at` は添字・キーフレームの位相・前フレームが元と同じなので、同じ一時ファイルの同じ位置を指し、差の割合を写す。
    /// `at` から後ろの詰め直したフレームは、その一時ファイルへ書き足す。
    /// `at` から後ろは差分を取り直すので、1 度ずつ復元して詰め直す。同じ置き場の続きのフレームは、差の走査をその矩形の行に絞る。
    pub fn splice(
        &self,
        at: usize,
        from: &FrameStore,
        src: &[usize],
        ts: &[Duration],
    ) -> std::io::Result<FrameStore> {
        crate::insight_scope!("gif_splice");
        assert_eq!((from.width, from.height), (self.width, self.height));
        assert_eq!(ts.len(), self.len() + src.len());
        let mut out = FrameStore::with_spool(
            self.spool.clone(),
            self.width,
            self.height,
            self.keyframe_interval,
        );
        for (s, &t) in self.frames[..at].iter().zip(ts) {
            out.packed += s.packed();
            out.frames.push(Stored {
                timestamp: t,
                rect: s.rect,
                off: s.off,
                lens: s.lens.clone(),
            });
        }
        out.diffs.extend_from_slice(&self.diffs[..at]);
        // 差分の基準はフレーム `at-1`。`a` はそこから順送りで `at` 以降を復元する。
        let have_a = at.checked_sub(1);
        if let Some(i) = have_a {
            self.frame_into(i, &mut out.prev, None);
        }
        let (mut a, mut b) = (out.prev.clone(), vec![0; self.size()]);
        // 直前に詰めたフレーム (置き場と添字)。
        let mut last = have_a.map(|i| (self as *const FrameStore, i));
        let (mut have_a, mut have_b) = (have_a, None);
        let order = src
            .iter()
            .map(|&i| (true, i))
            .chain((at..self.len()).map(|i| (false, i)));
        for ((other, i), &t) in order.zip(&ts[at..]) {
            let (store, buf, have) = if other {
                (from, &mut b, &mut have_b)
            } else {
                (self, &mut a, &mut have_a)
            };
            store.frame_into(i, buf, *have);
            *have = Some(i);
            // 同じ置き場の続きのフレームなら、前と違う画素はその置き場の矩形 (キーフレームは全面) の中にある。
            let rows = (i > 0 && last == Some((store as *const FrameStore, i - 1)))
                .then(|| store.frames[i].rect.map_or(0..0, |r| r.y..r.y + r.h));
            last = Some((store, i));
            out.try_push_rows(buf, t, rows)?;
        }
        out.finish();
        Ok(out)
    }

    /// このコマのデータだけで画面全体を復元できるか。キー以外の全面差分も含む。
    pub(crate) fn stores_full_frame(&self, i: usize) -> bool {
        self.frames[i].rect == Some(self.full())
    }

    pub(crate) fn read_full_frame<'a>(&'a self, i: usize, raw: &'a mut Vec<u8>) -> PackedFrame<'a> {
        assert!(self.stores_full_frame(i));
        self.read_packed(i, raw);
        PackedFrame {
            data: raw,
            bands: &self.frames[i].lens,
        }
    }

    /// フレームごとの、前フレームと違う画素の割合 (全体バーの差の棒)。
    pub fn diffs(&self) -> &[f32] {
        &self.diffs
    }

    /// 1 フレームの BGRA のバイト数。
    fn size(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    /// 直前のキーフレームから差分を当てて復元する。
    pub fn frame(&self, i: usize) -> Frame {
        let mut bgra = vec![0; self.size()];
        self.frame_into(i, &mut bgra, None);
        Frame { bgra }
    }

    /// すでに復元したコマの次か、目的のコマに最も近いキーフレームから始める。
    fn restore_start(&self, i: usize, have: Option<usize>) -> usize {
        let key = i - i % self.keyframe_interval;
        have.filter(|h| (key..=i).contains(h))
            .map_or(key, |h| h + 1)
    }

    /// `buf` をフレーム `i` にする。`have` は `buf` に今入っているフレーム。それが `i` より前で
    /// 同じキーフレームの区間にあれば、差分だけ当てる (再生とシークの順送り)。
    /// 戻り値は書き換えた矩形の和集合 (キーフレームから当て直したら全面)。何も書き換えなければ `None`。
    pub fn frame_into(&self, i: usize, buf: &mut [u8], have: Option<usize>) -> Option<Rect> {
        let from = self.restore_start(i, have);
        let (mut scratch, mut raw) = (Vec::new(), Vec::new());
        let mut dirty: Option<Rect> = None;
        for j in from..=i {
            if let Some(r) = self.apply(j, buf, &mut scratch, &mut raw) {
                dirty = Some(dirty.map_or(r, |d| d.union(r)));
            }
        }
        dirty
    }

    /// 巻き戻し用: キーフレームから `i` まで 1 度だけ復元し、`i` で終わる最大 `n` 枚
    /// (キーフレームの区間内) を返す。戻り値は先頭のフレーム番号と、その順の画素。
    pub fn frames_back(&self, i: usize, n: usize) -> (usize, Vec<Vec<u8>>) {
        let key = i - i % self.keyframe_interval;
        let start = (i + 1).saturating_sub(n.max(1)).max(key);
        let mut buf = vec![0; self.size()];
        let (mut scratch, mut raw) = (Vec::new(), Vec::new());
        let mut out = Vec::with_capacity(i + 1 - start);
        for j in key..=i {
            self.apply(j, &mut buf, &mut scratch, &mut raw);
            if j >= start {
                out.push(buf.clone());
            }
        }
        (start, out)
    }

    /// 論理圧縮長（共有キーもフレームごとに計上）と差分の基準フレームの合計。
    pub fn bytes(&self) -> usize {
        self.prev.len() + self.packed
    }

    fn full(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.width as usize,
            h: self.height as usize,
        }
    }

    /// 圧縮データを貯める一時ファイル (サムネイルも同じファイルに貯める)。
    pub fn spool(&self) -> &Arc<Spool> {
        &self.spool
    }

    /// フレーム `i` の圧縮データ (帯を続けた物) を一時ファイルから `raw` へ読む。
    fn read_packed(&self, i: usize, raw: &mut Vec<u8>) {
        let s = &self.frames[i];
        raw.resize(s.packed(), 0);
        crate::insight_scope!("store_read");
        self.spool.read(s.off, raw);
    }

    /// フレーム `i` の差分を `buf` に当て、その矩形を返す。全幅の矩形は `buf` へ直に復元し、
    /// ほかは呼び手が使い回す `scratch` に復元してから写す。`raw` は一時ファイルから読む圧縮データの置き場 (使い回す)。
    fn apply(
        &self,
        i: usize,
        buf: &mut [u8],
        scratch: &mut Vec<u8>,
        raw: &mut Vec<u8>,
    ) -> Option<Rect> {
        let s = &self.frames[i];
        let r = s.rect?;
        self.read_packed(i, raw);
        let w = self.width as usize;
        if r.w == w {
            unpack(raw, &s.lens, &mut buf[r.y * w * 4..(r.y + r.h) * w * 4]);
        } else {
            scratch.resize(r.w * r.h * 4, 0);
            unpack(raw, &s.lens, scratch);
            put(buf, w, r, scratch);
        }
        Some(r)
    }
}

/// 目に見える差とみなす、チャンネルの差の下限 (これを超えたら数える)。
/// 画面の目に見えない揺れや GIF の減色の揺れは 15 以下 (実測)。
const VISIBLE_DELTA: u8 = 24;

/// 行 (1 行 `row_len` バイト) を帯に分け、帯ごとに並列に lz4 で圧縮する (1 コマ全面で 11 ms かかった)。
/// 帯は rayon の全体のプールで回す (刻みごとにスレッドを起こすと 1 コマに数 ms かかった)。
fn pack(rows: &[u8], row_len: usize) -> Vec<Vec<u8>> {
    let band = band_rows(rows.len() / row_len) * row_len;
    // `compress_prepend_size` は最長で確保してから `shrink_to_fit` で縮める。縮めた塊はプロセスのヒープに commit されたまま
    // 残り、録画の間 1 秒に約 3.5 MB 増えた (t261210-81c9)。ちょうどの長さへ写し、確保した塊は丸ごと返す。
    rows.par_chunks(band)
        .map(|c| lz4_flex::compress_prepend_size(c).as_slice().to_vec())
        .collect()
}

/// `pack` の帯 (`data` に長さ `lens` で続けて並ぶ) を `dst` へ展開する。帯は互いに独立なので、展開先を帯の大きさで
/// 切り分けて並列に展開する (1080p の全面を 1 スレッドで 1.8 ms、並列で 0.3 ms。t261210-6acc)。
fn unpack(data: &[u8], lens: &[u32], dst: &mut [u8]) {
    unpack_bands(data, lens, dst, 1);
}

pub(crate) struct PackedFrame<'a> {
    data: &'a [u8],
    bands: &'a [u32],
}

impl PackedFrame<'_> {
    /// MP4 のエンコーダーも同時に走る。最大2組にまとめて帯を展開する。
    pub(crate) fn restore(&self, dst: &mut [u8]) {
        unpack_bands(
            self.data,
            self.bands,
            dst,
            self.bands.len().div_ceil(2).max(1),
        );
    }

    /// 1080p の直接展開用。帯を最大3組に分ける（実測した16帯では6・6・4帯）。
    pub(crate) fn restore_1080p(&self, dst: &mut [u8]) {
        let mut parts = split_bands(self.data, self.bands, dst);
        let group_len = parts.len().div_ceil(3).max(1);
        parts.par_chunks_mut(group_len).for_each(|group| {
            for (body, out) in group {
                decode_band(body, out);
            }
        });
    }
}

fn split_bands<'a, 'b>(
    mut data: &'a [u8],
    lens: &[u32],
    dst: &'b mut [u8],
) -> Vec<(&'a [u8], &'b mut [u8])> {
    let mut parts = Vec::with_capacity(lens.len());
    let mut rest = dst;
    for &len in lens {
        let (c, tail) = data.split_at(len as usize);
        data = tail;
        let (n, body) = lz4_flex::block::uncompressed_size(c).expect("自分で圧縮したデータ");
        let (head, tail) = std::mem::take(&mut rest).split_at_mut(n);
        parts.push((body, head));
        rest = tail;
    }
    parts
}

fn decode_band(body: &[u8], out: &mut [u8]) {
    lz4_flex::decompress_into(body, out).expect("自分で圧縮したデータ");
}

fn unpack_bands(data: &[u8], lens: &[u32], dst: &mut [u8], min_bands: usize) {
    split_bands(data, lens, dst)
        .into_par_iter()
        .with_min_len(min_bands)
        .for_each(|(body, out)| decode_band(body, out));
}

/// 並列に処理する帯の行数: 行を CPU の数 (16 まで) で割る。1 帯は 64 行以上。
pub(crate) fn band_rows(rows: usize) -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get().min(16));
    rows.div_ceil(cpus).max(64)
}

/// 目に見えて違う画素の数 (`changed_count`) と、値が違う画素の外接矩形 (`diff_rect`)。
/// 行の帯に分けて並列に数え、帯の結果を合わせる。
fn diff_stats(a: &[u8], b: &[u8], width: usize) -> (usize, Option<Rect>) {
    let stride = width * 4;
    let bh = band_rows(a.len() / stride.max(1));
    a.par_chunks(bh * stride)
        .zip(b.par_chunks(bh * stride))
        .enumerate()
        .map(|(k, (ca, cb))| {
            let r = diff_rect(ca, cb, width).map(|r| Rect {
                y: r.y + k * bh,
                ..r
            });
            (changed_count(ca, cb), r)
        })
        .reduce(
            || (0, None::<Rect>),
            |(n, acc), (c, r)| {
                let rect = match (acc, r) {
                    (Some(a), Some(r)) => Some(a.union(r)),
                    (a, r) => a.or(r),
                };
                (n + c, rect)
            },
        )
}

/// 目に見えて違う画素の数 (BGRA)。どれかのチャンネルの差が `VISIBLE_DELTA` を超えた画素を数える。
fn changed_count(a: &[u8], b: &[u8]) -> usize {
    a.chunks_exact(4)
        .zip(b.chunks_exact(4))
        .filter(|(p, q)| {
            p[..3]
                .iter()
                .zip(&q[..3])
                .any(|(x, y)| x.abs_diff(*y) > VISIBLE_DELTA)
        })
        .count()
}

/// 2 フレームで値が違う画素の外接矩形。同一なら `None`。
fn diff_rect(a: &[u8], b: &[u8], width: usize) -> Option<Rect> {
    let stride = width * 4;
    let (mut x0, mut x1, mut y0, mut y1) = (usize::MAX, 0, usize::MAX, 0);
    for (y, (ra, rb)) in a
        .chunks_exact(stride)
        .zip(b.chunks_exact(stride))
        .enumerate()
    {
        if ra == rb {
            continue;
        }
        let px = || ra.chunks_exact(4).zip(rb.chunks_exact(4));
        x0 = x0.min(px().position(|(p, q)| p != q).unwrap_or(0));
        x1 = x1.max(px().rposition(|(p, q)| p != q).unwrap_or(width - 1));
        y0 = y0.min(y);
        y1 = y;
    }
    (y0 != usize::MAX).then(|| Rect {
        x: x0,
        y: y0,
        w: x1 - x0 + 1,
        h: y1 - y0 + 1,
    })
}

fn extract(src: &[u8], width: usize, r: Rect) -> Vec<u8> {
    let mut out = Vec::with_capacity(r.w * r.h * 4);
    for y in r.y..r.y + r.h {
        let s = (y * width + r.x) * 4;
        out.extend_from_slice(&src[s..s + r.w * 4]);
    }
    out
}

fn put(dst: &mut [u8], width: usize, r: Rect, rows: &[u8]) {
    for (row, y) in rows.chunks_exact(r.w * 4).zip(r.y..) {
        let s = (y * width + r.x) * 4;
        dst[s..s + row.len()].copy_from_slice(row);
    }
}

pub struct GifOptions {
    /// トリム。`store.len()` を超える分は切る。
    pub range: Range<usize>,
    /// 削除するフレーム。表示時間ごと落とす (GIF はその分短くなる)。
    pub deleted: BTreeSet<usize>,
    /// fps の上限。間引いたフレームの表示時間は直前の残るフレームが引き継ぐ。
    pub decimate_fps: Option<u32>,
    /// 録画を止めた時刻。最後のフレームはここまで出す。
    pub end: Duration,
    /// 書き出しの倍率 (%)。100 は等倍。縦横比は変えない。
    pub scale_pct: u32,
    /// 注釈。同じ注釈が出ているフレームの組ごとに 1 つ。空なら合成しない (今までと同じバイト列)。
    pub annots: Vec<AnnotSeg>,
}

/// 保存したフレームの添字の `frames` に乗せる注釈 (全寸)。
pub struct AnnotSeg {
    pub frames: Range<usize>,
    /// モザイク以外の注釈を描いた透明な層 (premultiplied BGRA)。モザイクだけなら None。
    pub layer: Option<Vec<u8>>,
    /// モザイクの矩形 (左, 上, 右, 下)。升はそのフレームの画素から計算する。
    pub mosaics: Vec<crate::annot::Mosaic>,
}

/// 書き出す区間の注釈。層の外接矩形は区間ごとに一度だけ求める。
struct ExportAnnotations<'a> {
    segments: Vec<(&'a AnnotSeg, Option<crate::annot::Ltrb>)>,
    width: u32,
    height: u32,
}

impl<'a> ExportAnnotations<'a> {
    fn new(annots: &'a [AnnotSeg], width: u32, height: u32) -> Self {
        let segments = annots
            .iter()
            .map(|seg| {
                let bounds = seg
                    .layer
                    .as_deref()
                    .and_then(|l| crate::annot::layer_bounds(l, width));
                (seg, bounds)
            })
            .collect();
        Self {
            segments,
            width,
            height,
        }
    }

    fn segment_at(&self, frame: usize) -> Option<usize> {
        self.segments
            .iter()
            .position(|(seg, _)| seg.frames.contains(&frame))
    }

    /// 次の差分復元の基準を保つため、注釈を描くときだけ画素を複製する。
    fn draw(&self, index: usize, pixels: &[u8]) -> Vec<u8> {
        let (seg, bounds) = self.segments[index];
        let mut img = crate::capture::Image {
            w: self.width,
            h: self.height,
            bgra: pixels.to_vec(),
        };
        crate::annot::overlay(&mut img, seg.layer.as_deref().zip(bounds), &seg.mosaics);
        img.bgra
    }
}

/// 倍率 `pct` で書き出したときの寸法: round(w × pct / 100) × round(h × pct / 100)、どちらも最小 1。
pub fn scaled_size(w: u32, h: u32, pct: u32) -> (u32, u32) {
    let f = |v: u32| ((u64::from(v) * u64::from(pct) + 50) / 100).max(1) as u32;
    (f(w), f(h))
}

/// BGRA を `pct` % に面積平均で縮める。100 以上は複製せずにそのまま返す。
/// ponytail: 出力の 1 画素は元の整数の箱 (x·w/w2 から (x+1)·w/w2 まで) の平均。端数の画素を按分しない。
fn downscale(bgra: &[u8], w: u32, h: u32, pct: u32) -> (Cow<'_, [u8]>, u32, u32) {
    let (w2, h2) = scaled_size(w, h, pct);
    if (w2, h2) == (w, h) {
        return (Cow::Borrowed(bgra), w, h);
    }
    let mut out = vec![0u8; w2 as usize * h2 as usize * 4];
    let all = Rect {
        x: 0,
        y: 0,
        w: w as usize,
        h: h as usize,
    };
    downscale_part(bgra, w, h, (w2, h2), &mut out, all);
    (Cow::Owned(out), w2, h2)
}

/// `downscale` の出力 `out` (`w2`×`h2`) のうち、元の矩形 `dirty` に箱が掛かる画素だけを縮め直す。
/// 出力の 1 画素は自分の箱だけから決まるので、掛からない画素は前の値のままで全面を縮めたのと同じになる。
fn downscale_part(bgra: &[u8], w: u32, h: u32, (w2, h2): (u32, u32), out: &mut [u8], dirty: Rect) {
    let (w, h) = (w as usize, h as usize);
    let (ow, oh) = (w2 as usize, h2 as usize);
    let xs: Vec<usize> = (0..=ow).map(|x| x * w / ow).collect();
    let ys: Vec<usize> = (0..=oh).map(|y| y * h / oh).collect();
    // 箱 [s[i], s[i+1]) が [a, b) に掛かる出力の範囲。
    let span = |s: &[usize], a: usize, b: usize| {
        let lo = s.partition_point(|&v| v <= a).saturating_sub(1);
        let hi = s.partition_point(|&v| v < b).min(s.len() - 1);
        lo..hi.max(lo)
    };
    let (oxs, oys) = (
        span(&xs, dirty.x, dirty.x + dirty.w),
        span(&ys, dirty.y, dirty.y + dirty.h),
    );
    // 出力の行ごとに並列に縮める。整数だけの計算なので分け方によらずバイト列は同じ。
    out[oys.start * ow * 4..oys.end * ow * 4]
        .par_chunks_mut(ow * 4)
        .enumerate()
        .for_each_init(
            || vec![0u32; ow * 4],
            |acc, (r, orow)| {
                let oy = oys.start + r;
                let (y0, y1) = (ys[oy], ys[oy + 1]);
                acc.fill(0);
                for row in bgra[y0 * w * 4..y1 * w * 4].chunks_exact(w * 4) {
                    for ox in oxs.clone() {
                        let a = &mut acc[ox * 4..ox * 4 + 4];
                        for px in row[xs[ox] * 4..xs[ox + 1] * 4].chunks_exact(4) {
                            for c in 0..4 {
                                a[c] += u32::from(px[c]);
                            }
                        }
                    }
                }
                for ox in oxs.clone() {
                    let n = ((xs[ox + 1] - xs[ox]) * (y1 - y0)) as u32;
                    for c in 0..4 {
                        orow[ox * 4 + c] = ((acc[ox * 4 + c] + n / 2) / n) as u8;
                    }
                }
            },
        );
}

/// 書き出すフレームと、それぞれの表示時間 (ns)。
/// 各フレームの自分の時間は次のフレームの時刻まで (最後のフレームは録画を止めた時刻まで。
/// `Timeline::own` と同じ規則)。総時間はトリムの中の削除していないフレームの自分の時間の合計。
pub(crate) fn plan_frames(store: &FrameStore, opts: &GifOptions) -> Vec<(usize, u128)> {
    let n = store.len();
    let end = opts.range.end.min(n);
    let ts = |i: usize| store.frames[i].timestamp.as_nanos();
    let own = |i: usize| {
        let next = if i + 1 < n {
            ts(i + 1)
        } else {
            opts.end.as_nanos()
        };
        next.saturating_sub(ts(i))
    };
    let fps = opts.decimate_fps.filter(|&f| f > 0).map(u128::from);
    let mut out: Vec<(usize, u128)> = Vec::new();
    // 削除を詰めた後の時刻。間引きの枠はこれで数え、詰めた GIF の上で fps の上限を守る。
    let (mut at, mut last_bucket) = (0u128, None);
    for i in (opts.range.start..end).filter(|i| !opts.deleted.contains(i)) {
        // 1/fps 秒の枠ごとに先頭の 1 枚だけ残す。整数で数えるので 1/30 秒の端数で枠を取りこぼさない。
        let bucket = fps.map(|f| at * f / 1_000_000_000);
        match out.last_mut() {
            Some(last) if bucket.is_some() && bucket == last_bucket => last.1 += own(i),
            _ => out.push((i, own(i))),
        }
        last_bucket = bucket;
        at += own(i);
    }
    out
}

/// 書き出すフレームと GIF の delay (1/100 秒)。累積時間を丸めて差を取るので端数の誤差は持ち越される。
/// ブラウザと `open::load_gif` は delay 0 と 1 を 10 として再生するので、delay が 2 未満になるフレームは
/// 書かずに時間を次のフレームへ持ち越す (60 fps は実効 50 fps になる)。最後のフレームは必ず書く。
/// 最後でも delay が 2 未満なら、直前に書くフレームの枠を最後のフレームが引き継ぐ。
/// delay の合計は総時間を丸めた値のまま。
fn gif_delays(plan: &[(usize, u128)]) -> Vec<(usize, u16)> {
    let (mut elapsed_ns, mut elapsed_cs) = (0u128, 0u128);
    let mut out: Vec<(usize, u16)> = Vec::with_capacity(plan.len());
    for (k, &(idx, dur)) in plan.iter().enumerate() {
        elapsed_ns += dur;
        let cs = (elapsed_ns + 5_000_000) / 10_000_000;
        let delay = u16::try_from(cs - elapsed_cs).unwrap_or(u16::MAX);
        let last = k + 1 == plan.len();
        if delay < 2 && !last {
            continue;
        }
        match out.last_mut() {
            Some(prev) if delay < 2 => *prev = (idx, prev.1.saturating_add(delay)),
            _ => out.push((idx, delay)),
        }
        elapsed_cs = cs;
    }
    out
}

/// トリム・削除・fps 間引き・倍率を当てて GIF を作る。無限ループ。フレームごとにローカルパレット。
/// 倍率は復元したフレームを縮めてから当て、差分と量子化は縮めた画素で行う。
/// `progress(書いたフレーム数, このエンコードのフレーム数)` を、始めに 0 で、以後フレームを 1 枚書くごとに呼ぶ。
/// `cap` を超えたら残りを書かずに打ち切り、2 つ目に (書いたフレーム数, このエンコードのフレーム数) を返す。
/// 打ち切ったバイト列は大きさを見るためだけの物で、書き出さない。
///
/// 段は 3 つ。直列の段は復元・注釈・縮小・差で、フレームごとに書く矩形を作り、まとめに積む
/// (前のフレームに依るので順に回す)。並列の段は、まとめのフレームの量子化と LZW をフレームをまたいで並列に回す。
/// 書く段は、まとめの順にフレームを書き、`progress` と `cap` の判定を行う。打ち切ったらまとめの残りは捨てる。
/// まとめ N の並列の段の間に、まとめ N+1 の直列の段を回す (`rayon::join`)。
/// バイト列は 1 フレームずつ量子化して書いていた前の経路と同じ (gif のヘッダと LZW は同じ関数を通る)。
fn encode_gif_with(
    store: &FrameStore,
    opts: &GifOptions,
    cap: Option<usize>,
    progress: &mut dyn FnMut(usize, usize),
) -> (Vec<u8>, Option<(usize, usize)>) {
    crate::insight_scope!("gif_encode");
    let plan = gif_delays(&plan_frames(store, opts));
    progress(0, plan.len());
    let (sw, sh) = scaled_size(store.width, store.height, opts.scale_pct);
    let w = sw as usize;
    let mut out = Vec::new();
    let mut enc = gif::Encoder::new(&mut out, sw as u16, sh as u16, &[])
        .expect("Vec への書き込みは失敗しない");
    enc.set_repeat(gif::Repeat::Infinite)
        .expect("Vec への書き込みは失敗しない");

    let mut cur: Vec<u8> = Vec::new();
    // `apply` の復元先 (全幅でない差分)。フレームの間で使い回す。
    let (mut scratch, mut raw) = (Vec::new(), Vec::new());
    // 全面のフレームの展開先。`cur` と比べてから入れ替える。
    let mut key = Vec::new();
    // 縮めた画素の作り先 (前のフレームの写しに、変わった所だけ縮め直す)。
    let mut small_buf: Vec<u8> = Vec::new();
    let mut cur_idx: Option<usize> = None;
    // 直前に書き出したフレームの元画素。変わった矩形だけを次のフレームに書く。
    let mut shown: Option<Vec<u8>> = None;
    let annotations = ExportAnnotations::new(&opts.annots, store.width, store.height);
    // 直前に書いたフレームに当てた注釈の区間 (`opts.annots` の添字)。
    let mut seg_shown: Option<usize> = None;
    let mut cut = None;
    // 同一のときに書き直す 1 画素 (GIF のフレームは 1 画素以上要る)。
    let one = Rect {
        x: 0,
        y: 0,
        w: 1,
        h: 1,
    };

    // 直列の段: `plan[*at..]` から 1 まとめ (k, delay, 矩形, BGRA の行) を作り、`at` を進める。
    let mut serial = |at: &mut usize| {
        let mut batch: Vec<(usize, u16, Rect, Vec<u8>)> = Vec::new();
        let mut batch_px = 0usize;
        while *at < plan.len()
            && batch.len() < BATCH_FRAMES
            && batch_px * BATCH_BYTES_PER_PX < BATCH_BYTES
        {
            let (k, (idx, delay)) = (*at, plan[*at]);
            *at += 1;
            let seg = annotations.segment_at(idx);
            // 前に書いたフレームから録画の画素も注釈も変わらない: 合成・縮小・比較をせずに 1 画素を書く
            // (`diff_rect` が None を返す今までの経路と同じバイト列)。
            // 繰り返しコマでもキーフレームは `rect` が全面なので、ここは通らずに比べる。
            let unchanged = shown.is_some()
                && seg == seg_shown
                && cur_idx.is_some_and(|c| {
                    c < idx && store.frames[c + 1..=idx].iter().all(|f| f.rect.is_none())
                });
            let (rect, rows) = if let (true, Some(prev)) = (unchanged, &shown) {
                (one, extract(prev, w, one))
            } else {
                // 前のフレームから値が変わった矩形 (元の大きさ)。`None` は変わらない。
                let mut dirty: Option<Rect> = None;
                {
                    crate::insight_scope!("gif_restore");
                    match cur_idx {
                        Some(c) if c < idx => {
                            for j in c + 1..=idx {
                                let r = if store.frames[j].rect == Some(store.full()) {
                                    // 全面 (キーフレーム): 別の箱に展開して前と比べ、本当に変わった矩形だけにする
                                    // (録画では、絵が同じでもキーフレームは毎秒来る)。先に並列で等しいかだけ見る。
                                    key.resize(cur.len(), 0);
                                    store.apply(j, &mut key, &mut scratch, &mut raw);
                                    let same = cur
                                        .par_chunks(1 << 18)
                                        .zip(key.par_chunks(1 << 18))
                                        .all(|(a, b)| a == b);
                                    let r = if same {
                                        None
                                    } else {
                                        diff_stats(&cur, &key, store.width as usize).1
                                    };
                                    std::mem::swap(&mut cur, &mut key);
                                    r
                                } else {
                                    store.apply(j, &mut cur, &mut scratch, &mut raw)
                                };
                                if let Some(r) = r {
                                    dirty = Some(dirty.map_or(r, |d| d.union(r)));
                                }
                            }
                        }
                        _ => {
                            cur = store.frame(idx).bgra;
                            dirty = Some(store.full());
                        }
                    }
                }
                let drawn = seg.map(|i| {
                    crate::insight_scope!("gif_overlay");
                    annotations.draw(i, &cur)
                });
                let full = drawn.as_deref().unwrap_or(&cur);
                let small = {
                    crate::insight_scope!("gif_downscale");
                    match &shown {
                        // 注釈なしが続き縮める: `shown` は前のフレームを縮めた物と同じなので、
                        // 変わった矩形に掛かる画素だけ縮め直す。
                        Some(prev)
                            if seg.is_none()
                                && seg_shown.is_none()
                                && (sw, sh) != (store.width, store.height) =>
                        {
                            // 箱は使い回す (480×270 の 518 KB を毎回確保すると、それだけで 1 ms かかった)。
                            small_buf.clear();
                            small_buf.extend_from_slice(prev);
                            if let Some(d) = dirty {
                                downscale_part(
                                    full,
                                    store.width,
                                    store.height,
                                    (sw, sh),
                                    &mut small_buf,
                                    d,
                                );
                            }
                            Cow::Borrowed(small_buf.as_slice())
                        }
                        _ => downscale(full, store.width, store.height, opts.scale_pct).0,
                    }
                };

                crate::insight_scope!("gif_diff");
                let rect = match &shown {
                    None => Rect {
                        x: 0,
                        y: 0,
                        w,
                        h: sh as usize,
                    },
                    Some(prev) => diff_rect(prev, &small, w).unwrap_or(one),
                };
                let rows = extract(&small, w, rect);
                match &mut shown {
                    Some(prev) => put(prev, w, rect, &rows),
                    None => shown = Some(small.to_vec()),
                }
                (rect, rows)
            };
            cur_idx = Some(idx);
            seg_shown = seg;
            batch_px += rect.w * rect.h;
            batch.push((k, delay, rect, rows));
        }
        batch
    };

    // まとめ N の並列の段と、まとめ N+1 の直列の段を同時に回す。書く段は順のまま。
    let mut at = 0;
    let mut batch = serial(&mut at);
    'write: while !batch.is_empty() {
        let (frames, following) = rayon::join(
            || {
                batch
                    .into_par_iter()
                    .map(|(k, delay, rect, rows)| (k, quantize_frame(rect, &rows, delay)))
                    .collect::<Vec<_>>()
            },
            || serial(&mut at),
        );
        for (k, frame) in frames {
            enc.write_lzw_pre_encoded_frame(&frame)
                .expect("Vec への書き込みは失敗しない");
            progress(k + 1, plan.len());
            if k + 1 < plan.len() && cap.is_some_and(|c| enc.get_ref().len() > c) {
                // 先に作った次のまとめは書かずに捨てる。
                cut = Some((k + 1, plan.len()));
                break 'write;
            }
        }
        batch = following;
    }
    enc.into_inner().expect("Vec への書き込みは失敗しない");
    (out, cut)
}

/// まとめを閉じる画素の量 (バイト)。1 画素あたり、持っている行 (BGRA 4) + 量子化に渡す RGB (3)
/// + quantette の中の Oklab (12) + 添字 (1) の 20 バイトと見積もる。1080p の全面で約 12 フレーム。
const BATCH_BYTES: usize = 512 << 20;
const BATCH_BYTES_PER_PX: usize = 20;
/// まとめを閉じる枚数。矩形の小さい録画でも、書き出しの帯が数段に分かれて進むように。
const BATCH_FRAMES: usize = 32;

/// 1 フレームの量子化 (ローカルパレット) と LZW。書くのは `write_lzw_pre_encoded_frame`。
fn quantize_frame(rect: Rect, rows: &[u8], delay: u16) -> gif::Frame<'static> {
    // 1 画素 (前と同じフレーム・差の無いフレーム) は Pipeline を通さない。1 画素の Wu の 1 色は
    // その画素の Oklab (1 個の和を 1 で割るので丸めない) なので、Pipeline と同じ変換の往復で同じ色になる
    // (全 16,777,216 色で Pipeline と同じフレームになることを確かめた。t261210-6acc)。
    let (palette, indices) = if rect.w * rect.h == 1 {
        let px = Srgb::new(rows[2], rows[1], rows[0]);
        (oklab_to_srgb8(&srgb8_to_oklab(&[px])), vec![0])
    } else {
        crate::insight_scope!("gif_quant");
        let pixels: Vec<Srgb<u8>> = rows
            .chunks_exact(4)
            .map(|p| Srgb::new(p[2], p[1], p[0]))
            .collect();
        let image = ImageRef::new(rect.w as u32, rect.h as u32, pixels.as_slice())
            .expect("矩形と画素数は一致する");
        // ディザ無し: 画面録画では静止部分がちらつき、差分も大きくなる。
        Pipeline::new()
            .ditherer(None)
            .parallel(true)
            .input_image(image)
            .output_srgb8_indexed_image()
            .into_parts()
    };

    let mut frame = gif::Frame {
        left: rect.x as u16,
        top: rect.y as u16,
        width: rect.w as u16,
        height: rect.h as u16,
        delay,
        dispose: gif::DisposalMethod::Keep,
        palette: Some(
            palette
                .iter()
                .flat_map(|c| [c.red, c.green, c.blue])
                .collect(),
        ),
        buffer: Cow::Owned(indices),
        ..Default::default()
    };
    crate::insight_scope!("gif_lzw");
    frame.make_lzw_pre_encoded();
    frame
}

/// サイズ上限に収めた GIF と、収めるのに使った倍率と fps の上限。
pub struct Fitted {
    pub bytes: Vec<u8>,
    pub scale_pct: u32,
    pub decimate_fps: Option<u32>,
    /// 下げ切っても上限を超えた。
    pub over: bool,
    /// 上限を超えて下げる段を通ったときの、最後の fps (間引かないなら録画の fps 相当)。通らなければ `None`。
    pub reduced_fps: Option<u32>,
}

/// 上限 `limit` バイト (`None` は上限なし) に収まるまで、fps → 倍率 → fps の順に下げて焼き直す。
/// 順は trim-shot の `GifConverter.ReduceToTarget` と同じで、寸法を最後まで残す。`opts` の倍率と fps は上限で、上げない。
/// 見積りは直前に焼いた実測から、バイト数がフレーム数と画素数に比例するとして外挿する。
/// fps を下げると残るフレームの差分が大きくなるので、外挿は甘く出る。その分は焼き直しの実測で詰める。
/// `progress(何回目, 書いたフレーム数, そのエンコードのフレーム数)` は回ごとに 0 から呼ぶ (1 回目が 1)。
/// 上限を超えた回は、超えたフレームで打ち切る (最後になりうる回を除く)。
/// ponytail: 最後の回だけは最後まで焼くので、最悪 4 回目はフルにエンコードする。長い録画で遅ければ trim-shot のサンプル窓のモデルを移す。
pub fn encode_gif_within(
    store: &FrameStore,
    mut opts: GifOptions,
    limit: Option<usize>,
    progress: &mut dyn FnMut(u32, usize, usize),
) -> Fitted {
    let done = |bytes: Vec<u8>, opts: &GifOptions, limit: Option<usize>| Fitted {
        over: limit.is_some_and(|l| bytes.len() > l),
        bytes,
        scale_pct: opts.scale_pct,
        decimate_fps: opts.decimate_fps,
        reduced_fps: None,
    };
    let Some(limit) = limit else {
        let (bytes, _) = encode_gif_with(store, &opts, None, &mut |d, n| progress(1, d, n));
        return done(bytes, &opts, None);
    };
    // 間引き無しの fps (録画の fps 相当) と、fps ごとの書き出す枚数 (`counts[f]`)。
    // 1 回目を打ち切るかを焼き直しと同じ (倍率, fps) で決めるため、1 回目より先に数える。
    let user_fps = opts.decimate_fps.take();
    let plan = plan_frames(store, &opts);
    let secs = plan.iter().map(|f| f.1).sum::<u128>() as f64 / 1e9;
    let native = if secs > 0.0 {
        ((plan.len() as f64 / secs).ceil() as u32).max(1)
    } else {
        1
    };
    let mut counts = vec![0usize; native as usize + 1];
    counts[native as usize] = plan.len();
    for f in 1..native {
        opts.decimate_fps = Some(f);
        counts[f as usize] = plan_frames(store, &opts).len();
    }
    let area = |s: u32| {
        let (w, h) = scaled_size(store.width, store.height, s);
        f64::from(w) * f64::from(h)
    };
    let (mut scale, mut fps) = (opts.scale_pct, user_fps.unwrap_or(native).min(native));
    // 上限を超えた回は最後まで焼かずに打ち切る。ただし最後になりうる回 (4 回目と、下げ切った組) は
    // 打ち切らない: 下げ切っても超えた GIF をそのまま返す (`over`)。
    let floor = |s: u32, f: u32| reduce(s, f, |_, _| false) == (s, f);
    let cap = |pass: u32, s: u32, f: u32| (pass < 4 && !floor(s, f)).then_some(limit);
    opts.decimate_fps = user_fps;
    let (mut bytes, mut cut) = encode_gif_with(store, &opts, cap(1, scale, fps), &mut |d, n| {
        progress(1, d, n)
    });
    if cut.is_none() && bytes.len() <= limit {
        return done(bytes, &opts, Some(limit));
    }
    let target = limit as f64 * 0.93;
    for pass in 2..=4 {
        // 打ち切った回は、書いたフレームの割合で全体へ外挿する。先頭は全面なので多めに出て、下げ過ぎる側に倒れる。
        let b = match cut {
            Some((k, n)) => bytes.len() as f64 * n as f64 / k as f64,
            None => bytes.len() as f64,
        };
        let (s0, f0) = (scale, fps);
        let est = |s: u32, f: u32| {
            b * counts[f as usize] as f64 / counts[f0 as usize].max(1) as f64 * area(s) / area(s0)
        };
        let next = reduce(scale, fps, |s, f| est(s, f) <= target);
        if next == (scale, fps) {
            break;
        }
        (scale, fps) = next;
        opts.scale_pct = scale;
        opts.decimate_fps = (fps < native).then_some(fps);
        (bytes, cut) = encode_gif_with(store, &opts, cap(pass, scale, fps), &mut |d, n| {
            progress(pass, d, n)
        });
        if cut.is_none() && bytes.len() <= limit {
            break;
        }
    }
    // 打ち切った回の外挿は上限を超えるので、`reduce` は下げ切るまで同じ組を返さない。下げ切った組は打ち切らない。
    debug_assert!(cut.is_none(), "打ち切った回は返さない");
    opts.scale_pct = scale;
    opts.decimate_fps = (fps < native).then_some(fps);
    Fitted {
        reduced_fps: Some(fps),
        ..done(bytes, &opts, Some(limit))
    }
}

/// 書き出すフレーム (mp4 用)。`pixels` は倍率を当てた BGRA (`size` の寸法)。前に渡したフレームから
/// 録画の画素も注釈も変わらなければ `None` (呼び手は前のフレームの時間を延ばす)。
pub struct Rendered<'a> {
    pub pixels: Option<&'a [u8]>,
    /// 表示時間 (ns)。`plan_frames` の規則 (削除は詰め、間引きは直前の残るフレームが引き継ぐ)。
    pub dur_ns: u128,
}

/// 倍率 `pct` で書き出す寸法 (`scaled_size`)。
pub fn store_scaled_size(store: &FrameStore, pct: u32) -> (u32, u32) {
    scaled_size(store.width, store.height, pct)
}

/// トリム・削除・間引き・注釈・倍率 (`pct`、`opts.scale_pct` ではなく呼び手が決める) を当てたフレームを
/// 順に `f(何枚目, 枚数, フレーム)` へ渡す。復元と注釈の合成は `encode_gif_with` と同じ手順。
pub fn render_frames<E>(
    store: &FrameStore,
    plan: &[(usize, u128)],
    annots: &[AnnotSeg],
    pct: u32,
    f: &mut dyn FnMut(usize, usize, Rendered) -> Result<(), E>,
) -> Result<(), E> {
    let annotations = ExportAnnotations::new(annots, store.width, store.height);
    let (mut cur, mut scratch, mut raw) = (Vec::new(), Vec::new(), Vec::new());
    let size = scaled_size(store.width, store.height, pct);
    let mut scaled = Vec::new();
    let (mut cur_idx, mut seg_shown): (Option<usize>, Option<Option<usize>>) = (None, None);
    for (k, &(idx, dur_ns)) in plan.iter().enumerate() {
        let seg = annotations.segment_at(idx);
        let from = store.restore_start(idx, cur_idx);
        let unchanged =
            seg_shown == Some(seg) && store.frames[from..=idx].iter().all(|f| f.rect.is_none());
        if unchanged {
            cur_idx = Some(idx);
            f(
                k,
                plan.len(),
                Rendered {
                    pixels: None,
                    dur_ns,
                },
            )?;
            continue;
        }
        if cur_idx.is_none() {
            cur.resize(store.size(), 0);
        }
        let mut dirty: Option<Rect> = None;
        for j in from..=idx {
            if let Some(rect) = store.apply(j, &mut cur, &mut scratch, &mut raw) {
                dirty = Some(dirty.map_or(rect, |d| d.union(rect)));
            }
        }
        cur_idx = Some(idx);
        let drawn = seg.map(|i| annotations.draw(i, &cur));
        let full = drawn.as_deref().unwrap_or(&cur);
        let pixels = if size == (store.width, store.height) {
            full
        } else {
            // 注釈を消すときも元の画素に戻す。キーフレームの差分は常に全面。
            let update = if seg.is_none() && seg_shown == Some(None) {
                dirty
            } else {
                Some(store.full())
            };
            scaled.resize(size.0 as usize * size.1 as usize * 4, 0);
            if let Some(rect) = update {
                downscale_part(full, store.width, store.height, size, &mut scaled, rect);
            }
            &scaled
        };
        seg_shown = Some(seg);
        f(
            k,
            plan.len(),
            Rendered {
                pixels: Some(pixels),
                dur_ns,
            },
        )?;
    }
    Ok(())
}

/// 収まる (`fits`) まで fps を 10 へ → 倍率を `GIF_SCALES` で 25 へ → fps を 1 へ、の順に下げる。
/// どの段も今より上げない。収まらなければ下限まで下げた組を返す。
fn reduce(scale: u32, fps: u32, fits: impl Fn(u32, u32) -> bool) -> (u32, u32) {
    let (mut s, mut f) = (scale, fps);
    let down = |cur: u32, floor: u32, ok: &dyn Fn(u32) -> bool| {
        let floor = floor.min(cur);
        (floor..=cur).rev().find(|&v| ok(v)).unwrap_or(floor)
    };
    if !fits(s, f) {
        f = down(f, 10, &|v| fits(s, v));
    }
    if !fits(s, f) {
        let ladder = || GIF_SCALES.iter().copied().filter(|&v| v <= s);
        s = ladder()
            .find(|&v| fits(v, f))
            .or(ladder().next_back())
            .unwrap_or(s);
    }
    if !fits(s, f) {
        f = down(f, 1, &|v| fits(s, v));
    }
    (s, f)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 差の割合: 先頭は 0、同じは 0、1 画素だけ違えば 1/画素数、全面が違えば 1。
    /// 並列の帯に分かれる高さ (600 行) で、離れた帯の差が 1 つの矩形と 1 つの数にまとまる。
    #[test]
    fn diff_stats_merges_bands() {
        let (w, h) = (8, 600);
        let a = vec![0u8; w * h * 4];
        let mut b = a.clone();
        // (x, y) の画素を白に。行 10 と行 590 は別の帯 (帯は 64 行以上、16 本まで)。
        for (x, y) in [(2, 10), (5, 590), (3, 300)] {
            b[(y * w + x) * 4..][..3].fill(255);
        }
        let (n, r) = diff_stats(&a, &b, w);
        assert_eq!(n, 3);
        let r = r.unwrap();
        assert_eq!((r.x, r.y, r.w, r.h), (2, 10, 4, 581));
        assert_eq!(diff_stats(&a, &a, w), (0, None));
    }

    #[test]
    fn direct_1080p_restore_handles_uneven_band_groups() {
        for count in [1, 2, 7, 16] {
            let mut compressed = Vec::new();
            let mut lengths = Vec::new();
            let mut expected = Vec::new();
            for band in 0..count {
                let pixels = vec![band as u8; 19 + band];
                let block = lz4_flex::compress_prepend_size(&pixels);
                lengths.push(block.len() as u32);
                compressed.extend(block);
                expected.extend(pixels);
            }
            let frame = PackedFrame {
                data: &compressed,
                bands: &lengths,
            };
            let mut actual = vec![255; expected.len()];
            frame.restore_1080p(&mut actual);
            assert_eq!(actual, expected);
        }
    }

    /// キーフレームの位置 (間隔 3 の添字 3) も全面扱いにせず前フレームと比べる。
    /// 目に見えない揺れ (チャンネルの差 15) は数えないが、保存はする (再生の画素は厳密)。
    #[test]
    fn full_frame_payload_restores_keys_and_full_deltas_without_a_reference() {
        let mut store = FrameStore::new(8, 5, 30);
        let mut pixels = vec![255; 8 * 5 * 4];
        store.push(&pixels, Duration::ZERO);
        let first = pixels.clone();
        pixels[0] = 0;
        pixels[39 * 4] = 0;
        store.push(&pixels, Duration::from_millis(40));
        let second = pixels.clone();
        pixels[4] = 0;
        store.push(&pixels, Duration::from_millis(80));
        store.push_repeat(Duration::from_millis(120));
        store.finish();

        let mut raw = Vec::new();
        for (idx, expected) in [first, second].iter().enumerate() {
            assert!(store.stores_full_frame(idx));
            let mut actual = vec![19; expected.len()];
            store.read_full_frame(idx, &mut raw).restore(&mut actual);
            assert_eq!(&actual, expected);
        }
        assert!(!store.stores_full_frame(2));
        assert!(!store.stores_full_frame(3));
    }

    #[test]
    fn diff_ratio_counts_changed_pixels() {
        let (w, h) = (4usize, 2usize);
        let base = vec![10u8; w * h * 4];
        let mut one = base.clone();
        one[5 * 4] = 99;
        let all = vec![200u8; w * h * 4];
        let mut faint = all.clone();
        faint[2 * 4 + 1] = 215;
        let mut store = FrameStore::new(w as u32, h as u32, 3);
        // 0: 先頭, 1: 同じ, 2: 1 画素, 3: キーフレームで 1 画素, 4: 全面, 5: 見えない揺れ
        for (i, f) in [&base, &base, &one, &base, &all, &faint]
            .into_iter()
            .enumerate()
        {
            store.push(f, Duration::from_millis(i as u64 * 33));
        }
        assert_eq!(store.diffs(), &[0.0, 0.0, 0.125, 0.125, 1.0, 0.0]);
        assert_eq!(store.frame(5).bgra, faint);
    }

    fn encode_gif(store: &FrameStore, opts: &GifOptions) -> Vec<u8> {
        encode_gif_with(store, opts, None, &mut |_, _| {}).0
    }

    fn xorshift(state: &mut u32) -> u32 {
        *state ^= *state << 13;
        *state ^= *state >> 17;
        *state ^= *state << 5;
        *state
    }

    /// ノイズの背景に、フレームごとに位置の変わる矩形を描いた BGRA 列。
    fn moving_box(w: usize, h: usize, n: usize, seed: u32) -> Vec<Vec<u8>> {
        let mut s = seed;
        let base: Vec<u8> = (0..w * h * 4).map(|_| xorshift(&mut s) as u8).collect();
        (0..n)
            .map(|i| {
                let mut f = base.clone();
                for y in (i % (h / 2))..(i % (h / 2) + h / 4) {
                    for x in (i % (w / 2))..(i % (w / 2) + w / 4) {
                        let p = (y * w + x) * 4;
                        f[p..p + 4].copy_from_slice(&[(i * 7) as u8, 200, 30, 255]);
                    }
                }
                f
            })
            .collect()
    }

    fn ts30(i: usize) -> Duration {
        Duration::from_secs_f64(i as f64 / 30.0)
    }

    #[test]
    fn frames_round_trip_for_every_keyframe_interval() {
        // 300 行は並列の帯 (`band_rows`) に分かれて圧縮される。
        for (w, h) in [(17usize, 9usize), (17, 300)] {
            // 全面ノイズ (毎フレーム全面が変わる) と部分変化の両方を通す。
            let mut s = 7u32;
            let mut frames = moving_box(w, h, 12, 3);
            frames.extend((0..5).map(|_| (0..w * h * 4).map(|_| xorshift(&mut s) as u8).collect()));
            frames.push(frames[16].clone()); // 前フレームと同一
            for interval in [1, 4, 100] {
                let mut store = FrameStore::new(w as u32, h as u32, interval);
                for (i, f) in frames.iter().enumerate() {
                    store.push(f, ts30(i));
                }
                // 復元は差分の基準 (`prev`) を使わない。
                let held = store.bytes();
                store.finish();
                assert_eq!(held - store.bytes(), w * h * 4);
                assert_eq!(store.len(), frames.len());
                for (i, f) in frames.iter().enumerate() {
                    let got = store.frame(i);
                    assert!(got.bgra == *f, "interval {interval} frame {i}");
                }
                // 順送り・飛び・戻りの差分適用も全面の復元と同じになる。
                let mut buf = vec![0; w * h * 4];
                let mut have = None;
                for i in [0, 1, 2, 5, 3, 16, 17, 17, 8, 9, 12] {
                    let before = buf.clone();
                    let dirty = store.frame_into(i, &mut buf, have);
                    assert!(
                        buf == frames[i],
                        "interval {interval} into {i} from {have:?}"
                    );
                    // 戻り値の矩形の外は書き換えない (動画ピンはその矩形だけを送る)。
                    for (p, (a, b)) in before.chunks_exact(4).zip(buf.chunks_exact(4)).enumerate() {
                        let (x, y) = (p % w, p / w);
                        let inside = dirty.is_some_and(|r| {
                            (r.x..r.x + r.w).contains(&x) && (r.y..r.y + r.h).contains(&y)
                        });
                        assert!(
                            inside || a == b,
                            "interval {interval} into {i}: ({x}, {y}) outside {dirty:?}"
                        );
                    }
                    have = Some(i);
                }
                // 巻き戻しの先読みも同じ画素を、`i` で終わる区間内の順に返す。
                for (i, n) in [(0, 3), (2, 2), (3, 10), (7, 1), (17, 5)] {
                    let (a, got) = store.frames_back(i, n);
                    assert_eq!(a + got.len(), i + 1, "interval {interval} back {i}");
                    assert!(got.len() <= n && a >= i - i % interval);
                    for (k, g) in got.iter().enumerate() {
                        assert!(
                            *g == frames[a + k],
                            "interval {interval} back {i} at {}",
                            a + k
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn static_keys_share_payload_but_keep_exact_pixels_after_edits() {
        let (w, h) = (11, 7);
        let original = vec![80; w * h * 4];
        for interval in [1, 4] {
            let mut store = FrameStore::new(w as u32, h as u32, interval);
            store.push(&original, ts30(0));
            let first_size = store.spool().len();
            let mut pixels = original.clone();
            let mut expected = vec![pixels.clone()];
            for i in 1..=interval * 4 {
                if i == interval * 2 + 1 {
                    // 表示用の差分率がゼロのままでも次のキーを作り直す必要がある。
                    pixels[4] += 1;
                    store.push_rows(&pixels, ts30(i), Some(0..1));
                } else if i % 2 == 0 {
                    store.push_owned(pixels.clone(), ts30(i));
                } else {
                    store.push_repeat(ts30(i));
                }
                expected.push(pixels.clone());
                if i <= interval * 2 {
                    assert_eq!(store.spool().len(), first_size);
                }
            }
            let key = interval * 3;
            assert_ne!(store.frames[key].off, store.frames[0].off);
            assert_eq!(store.frames[key].off, store.frames[key + interval].off);
            assert!(store.diffs().iter().all(|&d| d == 0.0));
            store.finish();
            assert!(store.bytes() as u64 > store.spool().len());
            let mut seed = 19;
            for _ in 0..100 {
                let i = xorshift(&mut seed) as usize % expected.len();
                assert_eq!(store.frame(i).bgra, expected[i]);
            }

            // 直前のキーと異なる末尾を含む前半を写し、同じ画素を貼る場合も正しい起点を選ぶ。
            let at = interval * 2 + 2;
            let idx = at - 1;
            let times: Vec<_> = (0..=expected.len()).map(ts30).collect();
            let out = store.splice(at, &store, &[idx], &times).unwrap();
            expected.insert(at, expected[idx].clone());
            for i in (0..expected.len()).rev() {
                assert_eq!(out.frame(i).bgra, expected[i]);
                assert_eq!(out.frames[i].timestamp, times[i]);
            }
        }
    }

    /// 録画の保存段の口 (`push_owned` と `push_repeat`) で貯めた置き場は、同じ列を `push` で貯めた物と同じになる。
    /// 返ってきた古い基準を次のコマの書き先に使い回す (録画と同じ)。
    #[test]
    fn owned_and_repeat_push_match_push() {
        for (w, h) in [(17usize, 9usize), (17, 300)] {
            let mut s = 7u32;
            let mut frames = moving_box(w, h, 12, 3);
            // 前フレームと同一: キーフレーム (間隔 4) の位置 4 と、間隔 1 では毎回キーフレーム、ほかは途中。
            frames.insert(4, frames[3].clone());
            frames.extend((0..5).map(|_| (0..w * h * 4).map(|_| xorshift(&mut s) as u8).collect()));
            frames.push(frames[17].clone());
            frames.push(frames[17].clone());
            for interval in [1, 4, 100] {
                let mut want = FrameStore::new(w as u32, h as u32, interval);
                let mut owned = FrameStore::new(w as u32, h as u32, interval);
                let mut mixed = FrameStore::new(w as u32, h as u32, interval);
                for (i, f) in frames.iter().enumerate() {
                    want.push(f, ts30(i));
                }
                let (mut spare_a, mut spare_b) = (vec![0; w * h * 4], vec![0; w * h * 4]);
                for (i, f) in frames.iter().enumerate() {
                    spare_a.copy_from_slice(f);
                    spare_a = owned.push_owned(spare_a, ts30(i));
                    if i > 0 && *f == frames[i - 1] {
                        mixed.push_repeat(ts30(i));
                    } else {
                        spare_b.copy_from_slice(f);
                        spare_b = mixed.push_owned(spare_b, ts30(i));
                    }
                }
                assert_same_store(&owned, &want, &format!("owned {w}x{h} interval {interval}"));
                assert_same_store(&mixed, &want, &format!("mixed {w}x{h} interval {interval}"));
            }
        }
    }

    #[test]
    fn failed_splice_preserves_selection_pixels_and_history() {
        use crate::timeline::Timeline;
        use std::sync::atomic::Ordering;
        let frames = moving_box(16, 12, 10, 7);
        let store = store_of(&frames, 16, 12, ts30);
        let times: Vec<_> = (0..10).map(ts30).collect();
        let mut tl = Timeline::new(times.clone(), ts30(10));
        tl.seek(3);
        let before = (tl.sel, tl.cur, tl.trim, tl.end);
        let src = [7, 3, 4];
        let insert = |tl: &mut Timeline| {
            tl.try_insert(3, &[ts30(1); 3], |ts| store.splice(3, &store, &src, ts))
        };
        let off = store.spool().len();
        store
            .spool()
            .fail_write_at
            .store(off + 1, Ordering::Relaxed);
        assert!(insert(&mut tl).is_err());
        assert!(store.spool().len() > off);
        assert_eq!(tl.ts, times);
        assert_eq!((tl.sel, tl.cur, tl.trim, tl.end), before);
        assert!(!tl.undo_redo(false));
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(&store.frame(i).bgra, frame);
        }
        store
            .spool()
            .fail_write_at
            .store(u64::MAX, Ordering::Relaxed);
        let out = insert(&mut tl).unwrap();
        assert_eq!(out.frame(3).bgra, frames[7]);
        assert_eq!(tl.sel, Some((3, 5)));
        assert!(tl.undo_redo(false));
        assert_eq!(tl.ts, times);
        assert_eq!((tl.sel, tl.cur, tl.trim, tl.end), before);
        assert!(!tl.undo_redo(false));
    }

    #[test]
    fn splice_puts_copies_before_at_and_keeps_every_pixel() {
        let (w, h) = (16usize, 12usize);
        let frames = moving_box(w, h, 10, 7);
        let store = store_of(&frames, w as u32, h as u32, ts30);
        // 2 個目の置き場 (コピーした時点の置き場) から、後ろ向きを含む並びで挟む。
        let src = [7, 3, 4];
        let ts: Vec<_> = (0..13).map(ts30).collect();
        let out = store.splice(5, &store, &src, &ts).unwrap();
        let want: Vec<usize> = (0..5).chain(src).chain(5..10).collect();
        assert_eq!(out.len(), want.len());
        for (k, &i) in want.iter().enumerate() {
            assert!(out.frame(k).bgra == frames[i], "position {k} (frame {i})");
        }
        assert_eq!(out.frames[12].timestamp, ts30(12));
    }

    /// 2 つの置き場が、フレームごとの時刻・矩形・圧縮データ・差の割合・復元の画素と、保持量で一致する。
    fn assert_same_store(got: &FrameStore, want: &FrameStore, label: &str) {
        assert_eq!(got.len(), want.len(), "{label}");
        assert_eq!(got.diffs(), want.diffs(), "{label}");
        assert_eq!(got.bytes(), want.bytes(), "{label}");
        for (k, (g, w)) in got.frames.iter().zip(&want.frames).enumerate() {
            assert_eq!(g.timestamp, w.timestamp, "{label} frame {k}");
            assert_eq!(g.rect, w.rect, "{label} frame {k}");
            let (mut gd, mut wd) = (Vec::new(), Vec::new());
            got.read_packed(k, &mut gd);
            want.read_packed(k, &mut wd);
            assert!(g.lens == w.lens && gd == wd, "{label} frame {k}: data");
            assert!(
                got.frame(k).bgra == want.frame(k).bgra,
                "{label} frame {k}: pixels"
            );
        }
    }

    /// 前半を写す貼り付けは、新しい並びを全部 push し直した置き場と同じになる。
    /// `at` はキーフレーム (間隔 8) の直前・その位置・直後と、先頭・末尾。
    #[test]
    fn splice_matches_pushing_every_frame_again() {
        let (w, h) = (16usize, 12usize);
        let frames = moving_box(w, h, 10, 7);
        let mut store = store_of(&frames, w as u32, h as u32, ts30);
        store.finish();
        let src = [7, 3, 4];
        let ts: Vec<_> = (0..13)
            .map(|i| ts30(i) + Duration::from_millis(5))
            .collect();
        for at in [0, 7, 8, 9, 10] {
            let out = store.splice(at, &store, &src, &ts).unwrap();
            let mut want = FrameStore::new(w as u32, h as u32, 8);
            let order = (0..at).chain(src).chain(at..10);
            for (i, &t) in order.zip(&ts) {
                want.push(&frames[i], t);
            }
            want.finish();
            assert_same_store(&out, &want, &format!("at {at}"));
        }
    }

    /// 行の範囲つきの `push` は、全面の `push` と同じ置き場を作る。範囲は帯 (64 行以上) をまたぎ、
    /// 範囲の端の行の変化・範囲の中で変化なし・空の範囲・全面の変化を通す。
    #[test]
    fn push_rows_matches_a_full_scan() {
        let (w, h) = (20usize, 150usize);
        let mut seed = 3u32;
        let mut noise =
            || -> Vec<u8> { (0..w * h * 4).map(|_| xorshift(&mut seed) as u8).collect() };
        let mut f = noise();
        let mut seq = vec![(f.clone(), None)];
        f[(80 * w + 3) * 4..][..8].fill(9);
        seq.push((f.clone(), Some(60..100)));
        seq.push((f.clone(), Some(60..100)));
        seq.push((f.clone(), Some(0..0)));
        f[(130 * w) * 4..][..4].fill(1);
        f[(149 * w + 19) * 4..][..4].fill(2);
        seq.push((f.clone(), Some(130..150)));
        seq.push((noise(), None));
        seq.push((noise(), Some(0..h)));
        let (mut full, mut ranged) = (
            FrameStore::new(w as u32, h as u32, 100),
            FrameStore::new(w as u32, h as u32, 100),
        );
        for (i, (f, rows)) in seq.iter().enumerate() {
            full.push(f, ts30(i));
            ranged.push_rows(f, ts30(i), rows.clone());
        }
        assert_eq!(
            full.frames[4].rect,
            Some(Rect {
                x: 0,
                y: 130,
                w: 20,
                h: 20
            })
        );
        assert_same_store(&ranged, &full, "push_rows");
    }

    #[test]
    fn mp4_render_returns_the_first_error_on_changed_or_repeated_frames() {
        let mut store = FrameStore::new(16, 8, 8);
        for i in 0..5 {
            if i == 1 {
                store.push_repeat(ts30(i));
            } else {
                store.push(&[i as u8; 16 * 8 * 4], ts30(i));
            }
        }
        store.finish();
        let plan: Vec<_> = (0..5).map(|i| (i, 1_000_000)).collect();
        for fail in [0, 1, 2, 4] {
            let mut visited = Vec::new();
            let result = render_frames(&store, &plan, &[], 50, &mut |k, _, frame| {
                visited.push(k);
                assert_eq!(frame.pixels.is_some(), k != 1);
                if k == fail {
                    Err(("sample", k))
                } else {
                    Ok(())
                }
            });
            assert_eq!(result, Err(("sample", fail)));
            assert_eq!(visited, (0..=fail).collect::<Vec<_>>());
        }
    }

    #[test]
    fn mp4_partial_scaling_matches_full_frames_and_annotation_transitions() {
        let (w, h) = (37, 23);
        let frames = moving_box(w, h, 16, 73);
        let mut store = FrameStore::new(w as u32, h as u32, 5);
        for (i, pixels) in frames.iter().enumerate() {
            store.push(pixels, ts30(i));
        }
        store.finish();
        let mut layer = vec![0; w * h * 4];
        layer[..4].copy_from_slice(&[32, 32, 32, 128]);
        let opts = GifOptions {
            range: 1..15,
            deleted: [4, 5, 6, 11].into_iter().collect(),
            decimate_fps: None,
            end: ts30(16),
            scale_pct: 50,
            annots: vec![AnnotSeg {
                frames: 7..10,
                layer: Some(layer),
                mosaics: vec![((4, 3, 20, 17), 4)],
            }],
        };
        let plan = plan_frames(&store, &opts);
        for pct in [25, 50, 75, 100] {
            render_frames(&store, &plan, &opts.annots, pct, &mut |k, _, frame| {
                let (i, duration) = plan[k];
                let mut image = crate::capture::Image {
                    w: w as u32,
                    h: h as u32,
                    bgra: frames[i].clone(),
                };
                if let Some(seg) = opts.annots.iter().find(|s| s.frames.contains(&i)) {
                    let layer = seg.layer.as_deref().unwrap();
                    let bounds = crate::annot::layer_bounds(layer, image.w).unwrap();
                    crate::annot::overlay(&mut image, Some((layer, bounds)), &seg.mosaics);
                }
                let expected = downscale(&image.bgra, image.w, image.h, pct).0;
                assert_eq!(
                    frame.pixels.unwrap(),
                    expected.as_ref(),
                    "frame {i} ({pct}%)"
                );
                assert_eq!(frame.dur_ns, duration);
                Ok::<(), ()>(())
            })
            .unwrap();
        }
    }

    #[test]
    fn mp4_render_starts_at_the_nearest_key_after_deletions() {
        let (w, h) = (16, 8);
        let mut store = FrameStore::new(w, h, 4);
        for i in 0..20u64 {
            let t = Duration::from_millis(i * 10);
            if i == 2 || i == 14 {
                store.push_repeat(t);
            } else {
                store.push(&vec![i as u8; (w * h * 4) as usize], t);
            }
        }
        store.finish();
        assert_eq!(store.restore_start(3, Some(1)), 2);
        assert_eq!(store.restore_start(13, Some(3)), 12);
        let opts = GifOptions {
            range: 1..18,
            deleted: (4..13).chain(15..17).collect(),
            decimate_fps: None,
            end: Duration::from_millis(200),
            scale_pct: 100,
            annots: vec![AnnotSeg {
                frames: 14..15,
                layer: Some(vec![255; (w * h * 4) as usize]),
                mosaics: vec![],
            }],
        };
        let expected = [Some(1u8), None, Some(3), Some(13), Some(255), Some(17)];
        let plan = plan_frames(&store, &opts);
        render_frames(&store, &plan, &opts.annots, 100, &mut |k, n, frame| {
            assert_eq!(n, expected.len());
            assert_eq!(frame.dur_ns, 10_000_000);
            assert_eq!(frame.pixels.is_some(), expected[k].is_some());
            if let (Some(pixels), Some(v)) = (frame.pixels, expected[k]) {
                assert_eq!(pixels, vec![v; (w * h * 4) as usize]);
            }
            Ok::<(), ()>(())
        })
        .unwrap();
    }

    #[test]
    fn frame_into_returns_the_union_of_applied_rects() {
        let (w, h) = (8usize, 6usize);
        let white = vec![255u8; w * h * 4];
        let mut a = white.clone();
        a[(w + 1) * 4..][..4].copy_from_slice(&[0, 0, 255, 255]); // (1, 1)
        let mut b = a.clone();
        b[(4 * w + 6) * 4..][..8].copy_from_slice(&[0, 255, 0, 255, 0, 255, 0, 255]); // (6..8, 4)
        let mut store = FrameStore::new(w as u32, h as u32, 100);
        for (i, f) in [&white, &a, &b].into_iter().enumerate() {
            store.push(f, ts30(i));
        }
        store.finish();
        let full = Rect { x: 0, y: 0, w, h };
        let mut buf = vec![0; w * h * 4];
        // キーフレームから当て直したら全面。
        assert_eq!(store.frame_into(0, &mut buf, None), Some(full));
        assert_eq!(store.frame_into(0, &mut buf, Some(0)), None);
        // 2 つの差分の和集合: (1, 1) と (6..8, 4) を囲む矩形。
        assert_eq!(
            store.frame_into(2, &mut buf, Some(0)),
            Some(Rect {
                x: 1,
                y: 1,
                w: 7,
                h: 4
            })
        );
        assert!(buf == b);
        assert_eq!(
            store.frame_into(2, &mut buf, Some(1)),
            Some(Rect {
                x: 6,
                y: 4,
                w: 2,
                h: 1
            })
        );
    }

    #[test]
    fn partial_change_1080p_stores_under_a_tenth_of_raw() {
        let (w, h) = (1920usize, 1080usize);
        let mut s = 11u32;
        let base: Vec<u8> = (0..w * h * 4).map(|_| xorshift(&mut s) as u8).collect();
        let mut store = FrameStore::new(w as u32, h as u32, 30);
        let mut f = base.clone();
        for i in 0..60 {
            // 200x100 の矩形が右へ動く。背景はノイズで lz4 が効かない。
            for y in 400..500 {
                for x in 0..200 {
                    let p = (y * w + x + i * 10) * 4;
                    f[p..p + 4].copy_from_slice(&[i as u8, 255, 0, 255]);
                }
            }
            store.push(&f, ts30(i));
        }
        let raw = w * h * 4 * 60;
        assert!(store.bytes() * 10 < raw, "{} / {raw}", store.bytes());
    }

    /// 保持量 (録画の上限の判定に使う) は、全フレームの圧縮データ + `prev` と一致する。
    #[test]
    fn bytes_is_packed_data_plus_prev() {
        let (w, h) = (32usize, 24usize);
        let walked = |s: &FrameStore| -> usize { s.frames.iter().map(Stored::packed).sum() };
        let mut seed = 5u32;
        let mut noise =
            || -> Vec<u8> { (0..w * h * 4).map(|_| xorshift(&mut seed) as u8).collect() };
        let mut store = FrameStore::new(w as u32, h as u32, 4);
        let mut f = noise();
        for i in 0..10 {
            match i % 3 {
                0 => f = noise(),                             // 全面ノイズ
                1 => f[(w * 3 + 2) * 4..][..8].fill(i as u8), // 部分変化
                _ => {}                                       // 前フレームと同一
            }
            store.push(&f, ts30(i));
            assert_eq!(store.bytes(), walked(&store) + w * h * 4, "push {i}");
        }
        assert!(walked(&store) > 0);
        store.finish();
        assert_eq!(store.bytes(), walked(&store));
        let ts: Vec<_> = (0..12).map(ts30).collect();
        let file = store.spool().len();
        let out = store.splice(3, &store, &[0, 9], &ts).unwrap();
        assert_eq!(out.bytes(), walked(&out));
        assert!(walked(&out) > 0);
        // 貼り付けは前の 3 枚を写さず同じ一時ファイルの同じ位置を指し、詰め直した分だけ書き足す。
        assert!(Arc::ptr_eq(out.spool(), store.spool()));
        for i in 0..3 {
            assert_eq!(out.frames[i].off, store.frames[i].off, "frame {i}");
        }
        let tail: usize = out.frames[3..].iter().map(Stored::packed).sum();
        assert_eq!(store.spool().len() - file, tail as u64);
    }

    struct Decoded {
        frames: usize,
        delay_cs: u32,
        infinite: bool,
        size: (u16, u16),
        /// フレームごとの遅延 (1/100 秒)。
        delays: Vec<u16>,
    }

    fn decode(gif_bytes: &[u8]) -> Decoded {
        let mut d = gif::DecodeOptions::new()
            .read_info(std::io::Cursor::new(gif_bytes))
            .unwrap();
        let (mut frames, mut delay_cs, mut delays) = (0, 0u32, Vec::new());
        let size = (d.width(), d.height());
        while let Some(f) = d.read_next_frame().unwrap() {
            frames += 1;
            delay_cs += u32::from(f.delay);
            delays.push(f.delay);
        }
        Decoded {
            frames,
            delay_cs,
            infinite: d.repeat() == gif::Repeat::Infinite,
            size,
            delays,
        }
    }

    fn store_of(frames: &[Vec<u8>], w: u32, h: u32, ts: impl Fn(usize) -> Duration) -> FrameStore {
        let mut store = FrameStore::new(w, h, 8);
        for (i, f) in frames.iter().enumerate() {
            store.push(f, ts(i));
        }
        store
    }

    #[test]
    fn gif_frame_count_and_total_delay_follow_trim_and_delete() {
        // 間隔がばらつく timestamp (25ms〜58ms)。
        let t = |i: usize| Duration::from_millis((i * 37 + (i * i) % 23) as u64);
        let frames = moving_box(64, 48, 40, 5);
        let store = store_of(&frames, 64, 48, t);
        let opts = GifOptions {
            range: 5..30,
            deleted: BTreeSet::from([5, 12, 13, 29]),
            decimate_fps: None,
            end: t(40),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let gif_bytes = encode_gif(&store, &opts);
        let d = decode(&gif_bytes);
        assert_eq!(d.frames, 25 - 4);
        assert!(d.infinite);
        // 残る最初のフレーム (6) からトリム終端の次のフレーム (30) まで。削除した 12・13・29 の時間は詰める。
        let own = |i: usize| t(i + 1) - t(i);
        let elapsed_cs = ((t(30) - t(6)) - own(12) - own(13) - own(29)).as_secs_f64() * 100.0;
        assert!(
            (f64::from(d.delay_cs) - elapsed_cs).abs() <= 1.0,
            "{} vs {elapsed_cs}",
            d.delay_cs
        );

        std::fs::create_dir_all(concat!(env!("CARGO_MANIFEST_DIR"), "/artifacts")).unwrap();
        std::fs::write(
            concat!(env!("CARGO_MANIFEST_DIR"), "/artifacts/clip_test.gif"),
            &gif_bytes,
        )
        .unwrap();
    }

    #[test]
    fn gif_60fps_never_writes_a_delay_under_2() {
        // 60 fps × 60 枚 = 1 秒。delay 1 はブラウザと `load_gif` で 100 ms として再生される。
        let t = |i: usize| Duration::from_nanos(i as u64 * 16_666_667);
        let store = store_of(&moving_box(16, 16, 62, 3), 16, 16, t);
        let opts = |n: usize| GifOptions {
            range: 0..n,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: t(n),
            scale_pct: 100,
            annots: Vec::new(),
        };
        // 6 枚 (100 ms) ごとに 2 枚を間引き、残る 4 枚が 20・30・20・30 ms。
        // 62 枚は最後が 2・1 になるので、最後のフレームが 2 の枠を引き継いで 3。
        let rows = [
            (60, [2, 3, 2, 3].repeat(10), 100),
            (62, [[2, 3, 2, 3].repeat(10), vec![3]].concat(), 103),
        ];
        for (n, delays, total) in rows {
            let d = decode(&encode_gif(
                &store_of(&moving_box(16, 16, n, 3), 16, 16, t),
                &opts(n),
            ));
            assert_eq!(d.delays, delays, "{n}");
            assert_eq!(d.delay_cs, total, "{n}");
        }
        let gif_bytes = encode_gif(&store, &opts(60));

        // 読み戻しても各フレームが 20 ms 以上 (1 秒のまま)。
        let path =
            std::env::temp_dir().join(format!("odile-clip-60fps-{}.gif", std::process::id()));
        std::fs::write(&path, &gif_bytes).unwrap();
        let rec = crate::open::load_gif(&path, (4, 4)).unwrap().unwrap();
        std::fs::remove_file(&path).unwrap();
        let mut times = rec.ts.clone();
        times.push(rec.end);
        let gaps: Vec<_> = times.windows(2).map(|w| w[1] - w[0]).collect();
        eprintln!(
            "60fps readback: {} frames, min {:?}, total {:?}",
            gaps.len(),
            gaps.iter().min(),
            rec.end
        );
        assert!(gaps.iter().all(|g| *g >= Duration::from_millis(20)));
        assert_eq!(rec.end, Duration::from_secs(1));
    }

    #[test]
    fn decimate_30fps_to_10fps_keeps_a_third_and_total_time() {
        let frames = moving_box(64, 48, 60, 9);
        let store = store_of(&frames, 64, 48, ts30);
        let all = decode(&encode_gif(
            &store,
            &GifOptions {
                range: 0..60,
                deleted: BTreeSet::new(),
                decimate_fps: None,
                end: ts30(60),
                scale_pct: 100,
                annots: Vec::new(),
            },
        ));
        let dec = decode(&encode_gif(
            &store,
            &GifOptions {
                range: 0..60,
                deleted: BTreeSet::new(),
                decimate_fps: Some(10),
                end: ts30(60),
                scale_pct: 100,
                annots: Vec::new(),
            },
        ));
        assert_eq!(all.frames, 60);
        assert!(dec.frames.abs_diff(20) <= 1, "{}", dec.frames);
        // 60 フレーム × 1/30 秒 = 200cs。
        assert!(all.delay_cs.abs_diff(200) <= 1, "{}", all.delay_cs);
        assert!(dec.delay_cs.abs_diff(200) <= 1, "{}", dec.delay_cs);
        // 間引きの枠の中のフレーム (枠の先頭でない 1・4・7) を削除すると、その時間は合計から減る。
        // 57 枚 × 1/30 秒 = 190cs。枠は詰めた後の時刻で数えるので 10fps で 19 枚。
        let del = decode(&encode_gif(
            &store,
            &GifOptions {
                range: 0..60,
                deleted: BTreeSet::from([1, 4, 7]),
                decimate_fps: Some(10),
                end: ts30(60),
                scale_pct: 100,
                annots: Vec::new(),
            },
        ));
        assert!(del.delay_cs.abs_diff(190) <= 1, "{}", del.delay_cs);
        assert!(del.frames.abs_diff(19) <= 1, "{}", del.frames);
    }

    #[test]
    fn scaled_size_rounds_and_keeps_at_least_one() {
        // カードの見本: 560 × 315 の 50 % は 280 × 158。
        assert_eq!(scaled_size(560, 315, 50), (280, 158));
        assert_eq!(scaled_size(1, 1, 25), (1, 1));
        assert_eq!(scaled_size(3, 3, 33), (1, 1));
        assert_eq!(scaled_size(1920, 1080, 100), (1920, 1080));
    }

    #[test]
    fn downscale_averages_each_box() {
        // 4×4 を 50 %: 2×2 の箱ごとの平均 (四捨五入)。チャネルごとに B G R A。
        let px = |v: u8| [v, v / 2, 255 - v, 255];
        let vals: [[u8; 4]; 4] = [
            [0, 10, 100, 101],
            [20, 30, 102, 104],
            [200, 200, 1, 2],
            [200, 201, 3, 4],
        ];
        let src: Vec<u8> = vals.iter().flatten().flat_map(|&v| px(v)).collect();
        let (out, w, h) = downscale(&src, 4, 4, 50);
        assert_eq!((w, h), (2, 2));
        // 左上 (0,10,20,30) → B 15、G (0+5+10+15)/4=7.5→8、R 240。
        // 右上 (100,101,102,104) → B 101.75→102、G (50+50+51+52)/4=50.75→51、R 153.25→153。
        // 左下 (200,200,200,201) → B 200.25→200、G (100+100+100+100)/4=100、R 54.75→55。
        // 右下 (1,2,3,4) → B 2.5→3、G (0+1+1+2)/4=1、R 252.5→253。
        let want: Vec<u8> = [
            [15, 8, 240, 255],
            [102, 51, 153, 255],
            [200, 100, 55, 255],
            [3, 1, 253, 255],
        ]
        .concat();
        assert_eq!(&*out, &want[..]);

        // 3×3 を 33 %: 1×1。9 画素の平均。
        let src: Vec<u8> = (0..9u8).flat_map(|i| [i * 10, 0, 90, 255]).collect();
        let (out, w, h) = downscale(&src, 3, 3, 33);
        assert_eq!((w, h), (1, 1));
        assert_eq!(&*out, &[40, 0, 90, 255]);

        // 100 % は複製しない。
        assert!(matches!(downscale(&src, 3, 3, 100).0, Cow::Borrowed(_)));
    }

    /// 前の縮小に、変わった矩形に掛かる画素だけ縮め直すと、全面を縮め直したのと同じバイト列になる
    /// (GIF の書き出しが変わった所だけ縮める前提)。箱の幅が揃わない大きさと、端に掛かる矩形で確かめる。
    #[test]
    fn downscale_part_matches_full_downscale() {
        let (w, h) = (37u32, 23u32);
        let mut s = 5u32;
        let a: Vec<u8> = (0..w * h * 4).map(|_| xorshift(&mut s) as u8).collect();
        let rects = [
            (0, 0, 1, 1),
            (36, 22, 1, 1),
            (5, 3, 7, 4),
            (0, 10, 37, 2),
            (20, 0, 3, 23),
        ];
        for pct in [25, 33, 50, 75] {
            for (x, y, rw, rh) in rects {
                let r = Rect { x, y, w: rw, h: rh };
                let mut b = a.clone();
                for yy in y..y + rh {
                    for xx in x..x + rw {
                        let p = (yy * w as usize + xx) * 4;
                        b[p..p + 4].copy_from_slice(&[255, 0, 128, 7]);
                    }
                }
                let (part, w2, h2) = downscale(&a, w, h, pct);
                let mut part = part.into_owned();
                downscale_part(&b, w, h, (w2, h2), &mut part, r);
                assert_eq!(part, downscale(&b, w, h, pct).0.to_vec(), "{pct}% {r:?}");
            }
        }
    }

    /// 上限を超えたら fps を 10 まで下げてから倍率を下げ、それでも足りなければ fps を 1 へ下げる。今より上げない。
    #[test]
    fn reduce_lowers_fps_to_10_before_scale_and_never_raises() {
        // 見積り = 倍率 × fps。
        let under = |cap: u32| move |s: u32, f: u32| s * f <= cap;
        assert_eq!(reduce(100, 30, under(3000)), (100, 30));
        assert_eq!(reduce(100, 30, under(2000)), (100, 20));
        assert_eq!(reduce(100, 30, under(500)), (50, 10));
        assert_eq!(reduce(100, 30, under(100)), (25, 4));
        assert_eq!(reduce(100, 30, under(1)), (25, 1));
        assert_eq!(reduce(33, 8, under(200)), (25, 8));
    }

    /// 等倍の 3 分の 1 の上限を付けると、焼き直して上限の中に収める。上限が無ければ等倍のまま。
    #[test]
    fn encode_within_limit_fits_under_the_limit() {
        let frames = moving_box(64, 48, 30, 13);
        let store = store_of(&frames, 64, 48, ts30);
        let opts = || GifOptions {
            range: 0..30,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(30),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let full = encode_gif_within(&store, opts(), None, &mut |_, _, _| {});
        assert!(!full.over);
        assert_eq!((full.scale_pct, full.decimate_fps), (100, None));
        let limit = full.bytes.len() / 3;
        let fit = encode_gif_within(&store, opts(), Some(limit), &mut |_, _, _| {});
        assert!(
            !fit.over && fit.bytes.len() <= limit,
            "{} > {limit} at {}% {:?}",
            fit.bytes.len(),
            fit.scale_pct,
            fit.decimate_fps
        );
        assert!(fit.scale_pct < 100 || fit.decimate_fps.is_some());
    }

    /// 進捗は回ごとに 0 から 1 ずつ進み、焼き直すと回数が 1 つ増える。上限を超えて打ち切った回は
    /// そのエンコードのフレーム数に届かずに次の回へ移り (t261110-947e)、最後の回はフレーム数まで進む。
    /// 最後の回の全体は、書き出した GIF のフレーム数と同じ。
    #[test]
    fn encode_within_progress_restarts_from_zero_each_pass() {
        let frames = moving_box(64, 48, 30, 13);
        let store = store_of(&frames, 64, 48, ts30);
        let opts = || GifOptions {
            range: 0..30,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(30),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let full = encode_gif(&store, &opts()).len();
        let mut calls: Vec<(u32, usize, usize)> = Vec::new();
        let fit = encode_gif_within(&store, opts(), Some(full / 3), &mut |p, d, n| {
            calls.push((p, d, n))
        });
        let passes: Vec<u32> = calls.iter().map(|c| c.0).collect();
        let last_pass = *passes.last().unwrap();
        assert!(last_pass >= 2, "no re-encode: {passes:?}");
        let mut at = 0;
        for pass in 1..=last_pass {
            let run: Vec<_> = calls[at..].iter().take_while(|c| c.0 == pass).collect();
            assert!(!run.is_empty(), "pass {pass} missing: {passes:?}");
            let n = run[0].2;
            let last = if pass == last_pass { n } else { run.len() - 1 };
            assert!(last <= n, "pass {pass}");
            let expect: Vec<usize> = (0..=last).collect();
            assert_eq!(
                run.iter().map(|c| c.1).collect::<Vec<_>>(),
                expect,
                "pass {pass}"
            );
            assert!(run.iter().all(|c| c.2 == n));
            if pass == 1 {
                assert_eq!(n, 30);
            }
            at += run.len();
        }
        assert_eq!(at, calls.len());
        assert_eq!(calls.last().unwrap().2, decode(&fit.bytes).frames);
        assert!(fit.reduced_fps.is_some());
    }

    #[test]
    fn half_scale_gif_halves_screen_and_keeps_frames_and_delays() {
        let t = |i: usize| Duration::from_millis((i * 37 + (i * i) % 23) as u64);
        let frames = moving_box(64, 48, 30, 13);
        let store = store_of(&frames, 64, 48, t);
        let at = |scale_pct| {
            decode(&encode_gif(
                &store,
                &GifOptions {
                    range: 2..28,
                    deleted: BTreeSet::from([4, 9]),
                    decimate_fps: None,
                    end: t(30),
                    scale_pct,
                    annots: Vec::new(),
                },
            ))
        };
        let full = at(100);
        assert_eq!(full.size, (64, 48));
        for (pct, size) in [(50, (32, 24)), (25, (16, 12)), (33, (21, 16))] {
            let d = at(pct);
            assert_eq!(d.size, size, "{pct} %");
            assert_eq!(d.frames, full.frames, "{pct} %");
            assert_eq!(d.delays, full.delays, "{pct} %");
        }
    }

    /// 縮めた GIF の画素が、元のフレームを縮めた画素と同じになる (差分の矩形も縮めた画素で取っている)。
    /// 単色の面と 2 px 刻みで動く 8 × 8 の箱なので、50 % の箱の平均は色を混ぜず、量子化でも色が変わらない。
    #[test]
    fn half_scale_gif_pixels_match_downscaled_frames() {
        let (w, h) = (64usize, 48usize);
        let frames: Vec<Vec<u8>> = (0..12)
            .map(|i| {
                let (bx, by) = (2 * i, 2 * i);
                (0..w * h)
                    .flat_map(|k| {
                        let (x, y) = (k % w, k / w);
                        if (bx..bx + 8).contains(&x) && (by..by + 8).contains(&y) {
                            [40, 200, 30, 255]
                        } else if x < w / 2 {
                            [0, 0, 200, 255]
                        } else {
                            [200, 100, 0, 255]
                        }
                    })
                    .collect()
            })
            .collect();
        let store = store_of(&frames, w as u32, h as u32, ts30);
        let gif_bytes = encode_gif(
            &store,
            &GifOptions {
                range: 0..12,
                deleted: BTreeSet::new(),
                decimate_fps: None,
                end: ts30(12),
                scale_pct: 50,
                annots: Vec::new(),
            },
        );
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let mut d = opts.read_info(std::io::Cursor::new(&gif_bytes)).unwrap();
        let (cw, ch) = (usize::from(d.width()), usize::from(d.height()));
        assert_eq!((cw, ch), (32, 24));
        // 前のフレームの上に重ねる (DisposalMethod::Keep)。
        let mut canvas = vec![0u8; cw * ch * 4];
        let mut i = 0;
        while let Some(f) = d.read_next_frame().unwrap() {
            let (l, t, fw) = (
                usize::from(f.left),
                usize::from(f.top),
                usize::from(f.width),
            );
            for (row, y) in f.buffer.chunks_exact(fw * 4).zip(t..) {
                canvas[(y * cw + l) * 4..(y * cw + l + fw) * 4].copy_from_slice(row);
            }
            // 縮めた後: 箱は (i, i) から 4 × 4、左半分 (x < 16) は赤、右半分は青 (RGBA)。
            let rgba: Vec<u8> = (0..cw * ch)
                .flat_map(|k| {
                    let (x, y) = (k % cw, k / cw);
                    if (i..i + 4).contains(&x) && (i..i + 4).contains(&y) {
                        [30, 200, 40, 255]
                    } else if x < cw / 2 {
                        [200, 0, 0, 255]
                    } else {
                        [0, 100, 200, 255]
                    }
                })
                .collect();
            assert!(canvas == rgba, "frame {i}");
            i += 1;
        }
        assert_eq!(i, 12);
    }

    /// GIF を RGBA で読み、各フレームを前のフレームに重ねた全面の画素 (DisposalMethod::Keep)。
    fn canvases(gif_bytes: &[u8]) -> (usize, usize, Vec<Vec<u8>>) {
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let mut d = opts.read_info(std::io::Cursor::new(gif_bytes)).unwrap();
        let (cw, ch) = (usize::from(d.width()), usize::from(d.height()));
        let mut canvas = vec![0u8; cw * ch * 4];
        let mut out = Vec::new();
        while let Some(f) = d.read_next_frame().unwrap() {
            let (l, t, fw) = (
                usize::from(f.left),
                usize::from(f.top),
                usize::from(f.width),
            );
            for (row, y) in f.buffer.chunks_exact(fw * 4).zip(t..) {
                canvas[(y * cw + l) * 4..(y * cw + l + fw) * 4].copy_from_slice(row);
            }
            out.push(canvas.clone());
        }
        (cw, ch, out)
    }

    fn solid(w: usize, h: usize, bgra: [u8; 4]) -> Vec<u8> {
        bgra.repeat(w * h)
    }

    fn rgba_at(c: &[u8], cw: usize, x: usize, y: usize) -> [u8; 4] {
        let i = (y * cw + x) * 4;
        [c[i], c[i + 1], c[i + 2], c[i + 3]]
    }

    #[test]
    fn gif_export_annotation_only_in_interval_frames() {
        let (w, h) = (32usize, 16usize);
        // 毎フレーム同じ灰色の地。注釈の層は (8,4)–(16,12) の不透明な赤 (BGRA)。
        let frames: Vec<Vec<u8>> = (0..30).map(|_| solid(w, h, [90, 90, 90, 255])).collect();
        let store = store_of(&frames, w as u32, h as u32, ts30);
        let mut layer = vec![0u8; w * h * 4];
        for y in 4..12 {
            for x in 8..16 {
                layer[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        let segs = crate::annot::segments(&[crate::annot::Span::new((10, 20))], 0..30);
        assert_eq!(segs, vec![(10..21, vec![0])]);
        let at = |scale_pct| {
            let annots = segs
                .iter()
                .map(|(r, _)| AnnotSeg {
                    frames: r.clone(),
                    layer: Some(layer.clone()),
                    mosaics: Vec::new(),
                })
                .collect();
            encode_gif(
                &store,
                &GifOptions {
                    range: 0..30,
                    deleted: BTreeSet::new(),
                    decimate_fps: None,
                    end: ts30(30),
                    scale_pct,
                    annots,
                },
            )
        };
        let (cw, _, full) = canvases(&at(100));
        assert_eq!(full.len(), 30);
        for (i, c) in full.iter().enumerate() {
            let want = if (10..=20).contains(&i) {
                [255, 0, 0, 255]
            } else {
                [90, 90, 90, 255]
            };
            assert_eq!(rgba_at(c, cw, 8, 4), want, "frame {i} inside");
            assert_eq!(rgba_at(c, cw, 15, 11), want, "frame {i} inside corner");
            assert_eq!(rgba_at(c, cw, 7, 4), [90, 90, 90, 255], "frame {i} outside");
        }
        // 50 %: 注釈を合成した全寸のフレームを縮めた画素 (矩形は 2 px 刻みなので色は混ざらない)。
        let (cw, ch, half) = canvases(&at(50));
        assert_eq!((cw, ch), (16, 8));
        for (i, c) in half.iter().enumerate() {
            let inside = (10..=20).contains(&i);
            let want: Vec<u8> = (0..cw * ch)
                .flat_map(|k| {
                    let (x, y) = (k % cw, k / cw);
                    if inside && (4..8).contains(&x) && (2..6).contains(&y) {
                        [255, 0, 0, 255]
                    } else {
                        [90, 90, 90, 255]
                    }
                })
                .collect();
            assert!(*c == want, "half frame {i}");
        }
    }

    #[test]
    fn gif_export_without_annotations_is_unchanged() {
        // `gif_frame_count_and_total_delay_follow_trim_and_delete` と同じ入力。期待値はこのタスクの前
        // (3f8e1bc) の `encode_gif` が書いた artifacts/clip_test.gif の長さと FNV-1a 64。
        let t = |i: usize| Duration::from_millis((i * 37 + (i * i) % 23) as u64);
        let store = store_of(&moving_box(64, 48, 40, 5), 64, 48, t);
        let bytes = encode_gif(
            &store,
            &GifOptions {
                range: 5..30,
                deleted: BTreeSet::from([5, 12, 13, 29]),
                decimate_fps: None,
                end: t(40),
                scale_pct: 100,
                annots: Vec::new(),
            },
        );
        let fnv = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        assert_eq!((bytes.len(), fnv), (9523, 0x9236_2ae0_1d0b_e835));
    }

    /// 繰り返しコマ・注釈の区間 2 つ (境界は繰り返しの途中)・モザイク・倍率 50 % の入力。
    fn repeats_with_annots() -> (FrameStore, GifOptions) {
        let (w, h) = (64usize, 48usize);
        let mut store = FrameStore::new(w as u32, h as u32, 8);
        for (i, f) in moving_box(w, h, 10, 21).iter().enumerate() {
            for r in 0..3 {
                store.push(f, ts30(i * 3 + r));
            }
        }
        let layer = |x0: usize, y0: usize, px: [u8; 4]| {
            let mut l = vec![0u8; w * h * 4];
            for y in y0..y0 + 14 {
                for x in x0..x0 + 20 {
                    l[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&px);
                }
            }
            l
        };
        let opts = GifOptions {
            range: 0..30,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(30),
            scale_pct: 50,
            annots: vec![
                AnnotSeg {
                    frames: 4..13,
                    layer: Some(layer(10, 6, [0, 0, 255, 255])),
                    mosaics: vec![((0, 0, 24, 24), 8)],
                },
                AnnotSeg {
                    frames: 13..22,
                    layer: Some(layer(30, 20, [0, 64, 0, 128])),
                    mosaics: vec![((20, 10, 50, 40), 8), ((40, 30, 60, 46), 8)],
                },
            ],
        };
        (store, opts)
    }

    fn fnv(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    /// 期待値は t261110-947e の変更の前の `encode_gif` が書いた長さと FNV-1a 64。
    #[test]
    fn gif_export_with_repeats_annots_mosaic_half_scale_is_unchanged() {
        let (store, opts) = repeats_with_annots();
        let bytes = encode_gif(&store, &opts);
        assert_eq!((bytes.len(), fnv(&bytes)), (6161, 0x4b69_4249_76f6_3f92));
    }

    /// 320×240 は 4 スレッドで Wu のチャンクが 3 つ、50% の 120 行は縮小の帯が 2 つになる大きさ。
    /// 36 フレームは、32 フレームのまとめの境をまたぐ。スレッド数は 4 のプールで固定する
    /// (Wu のチャンクはスレッド数で決まる)。
    /// 期待値は t261204-f3f8 の変更の前の `encode_gif` の値。
    #[test]
    fn gif_export_multi_chunk_bytes_are_unchanged() {
        let (w, h) = (320usize, 240usize);
        let frames: Vec<Vec<u8>> = (0..36)
            .map(|i| {
                let mut f = vec![255u8; w * h * 4];
                for (p, px) in f.chunks_exact_mut(4).enumerate() {
                    let (x, y) = (p % w, p / w);
                    px[0] = (x * 3 + i * 17) as u8;
                    px[1] = (y * 5 + i * 11) as u8;
                    px[2] = ((x ^ y) + i * 29) as u8;
                }
                f
            })
            .collect();
        let store = store_of(&frames, w as u32, h as u32, ts30);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let got = [100, 50].map(|scale_pct| {
            let opts = GifOptions {
                range: 0..36,
                deleted: BTreeSet::new(),
                decimate_fps: None,
                end: ts30(36),
                scale_pct,
                annots: Vec::new(),
            };
            let bytes = pool.install(|| encode_gif(&store, &opts));
            (bytes.len(), fnv(&bytes))
        });
        assert_eq!(
            got,
            [
                (1_000_166, 0xb945_b5c4_e296_59c2),
                (394_542, 0x532a_373f_5b79_7dfc)
            ]
        );
    }

    /// 繰り返しコマが続く store では、注釈の合成と縮小を変化のあるフレームの分だけ行う。
    /// insight の区間の回数で数える。走らせ方: `cargo test --locked --features insight clip::tests::unchanged_frames`。
    #[cfg(feature = "insight")]
    #[test]
    fn unchanged_frames_skip_overlay_and_downscale() {
        let (w, h) = (64usize, 48usize);
        // キーフレームは全面を持つので、間隔を録画より長くして先頭の 1 枚だけにする。
        let mut store = FrameStore::new(w as u32, h as u32, 1000);
        let src = moving_box(w, h, 6, 31);
        for i in 0..30 {
            store.push(&src[i / 5], ts30(i));
        }
        let changed = (0..30).filter(|&i| store.frames[i].rect.is_some()).count();
        assert_eq!(changed, 6);
        let mut layer = vec![0u8; w * h * 4];
        layer[(10 * w + 10) * 4..(10 * w + 10) * 4 + 4].copy_from_slice(&[0, 0, 255, 255]);
        let opts = GifOptions {
            range: 0..30,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(30),
            scale_pct: 50,
            annots: vec![AnnotSeg {
                frames: 0..30,
                layer: Some(layer),
                mosaics: vec![((0, 0, 16, 16), 8)],
            }],
        };
        let count = || {
            (
                crate::insight::scope_count("gif_downscale"),
                crate::insight::scope_count("gif_overlay"),
                crate::insight::scope_count("gif_quant"),
            )
        };
        let before = count();
        let frames = decode(&encode_gif(&store, &opts)).frames;
        let after = count();
        let (down, over, quant) = (after.0 - before.0, after.1 - before.1, after.2 - before.2);
        eprintln!(
            "frames {frames} changed {changed} downscale {down} overlay {over} quant {quant}"
        );
        // 量子化は変化のあるフレームの分だけ (前と同じ 1 画素のフレームは減色しない。t261210-6acc)。
        // 書いたフレームは 30 のまま (計数が働いている対照は down・over の下限)。
        assert_eq!((frames, quant), (30, changed as u64));
        assert!(down >= 1 && down <= changed as u64 + 1, "downscale {down}");
        assert!(over >= 1 && over <= changed as u64 + 1, "overlay {over}");
    }

    /// 上限を 1 回目の出力の 1/4 にすると、1 回目は全フレームを書く前に打ち切って 2 回目へ移る。
    #[test]
    fn encode_within_cuts_an_over_limit_pass_short() {
        let store = store_of(&moving_box(64, 48, 30, 13), 64, 48, ts30);
        let opts = || GifOptions {
            range: 0..30,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(30),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let full = encode_gif(&store, &opts()).len();
        let mut first: Vec<(usize, usize)> = Vec::new();
        let mut passes = 0;
        encode_gif_within(&store, opts(), Some(full / 4), &mut |p, d, n| {
            passes = passes.max(p);
            if p == 1 {
                first.push((d, n));
            }
        });
        let (d, n) = first.iter().copied().max().unwrap();
        eprintln!("pass 1 reached {d} / {n}, passes {passes}");
        assert!(
            passes >= 2 && d < n,
            "pass 1 reached {d} / {n}, passes {passes}"
        );
    }

    #[test]
    fn gif_export_mosaic_follows_each_frame() {
        let (w, h) = (16usize, 16usize);
        // フレーム 0 は白黒の市松 (升の平均は 128 の灰)、フレーム 1 は一面の青。
        let checker: Vec<u8> = (0..w * h)
            .flat_map(|k| {
                if (k % w + k / w) % 2 == 0 {
                    [0, 0, 0, 255]
                } else {
                    [255, 255, 255, 255]
                }
            })
            .collect();
        let frames = vec![checker, solid(w, h, [200, 0, 0, 255])];
        let store = store_of(&frames, w as u32, h as u32, ts30);
        let bytes = encode_gif(
            &store,
            &GifOptions {
                range: 0..2,
                deleted: BTreeSet::new(),
                decimate_fps: None,
                end: ts30(2),
                scale_pct: 100,
                annots: vec![AnnotSeg {
                    frames: 0..2,
                    layer: None,
                    mosaics: vec![((0, 0, 8, 8), 8)],
                }],
            },
        );
        let (cw, _, c) = canvases(&bytes);
        for (x, y) in [(0, 0), (7, 7), (3, 5)] {
            assert_eq!(
                rgba_at(&c[0], cw, x, y),
                [128, 128, 128, 255],
                "frame 0 ({x},{y})"
            );
            assert_eq!(
                rgba_at(&c[1], cw, x, y),
                [0, 0, 200, 255],
                "frame 1 ({x},{y})"
            );
        }
        // 範囲の外は元の画素のまま。
        assert_eq!(rgba_at(&c[0], cw, 8, 0), [0, 0, 0, 255]);
    }
}
