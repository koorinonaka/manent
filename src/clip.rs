//! 録画フレームの差分圧縮ストア (`FrameStore`) と GIF 書き出し (`encode_gif_within`)。

// ponytail: 上限は時間のみ。変化の多い大画面で bytes() が膨らむなら byte 上限を足す

use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use quantette::color_map::{IndexedColorMap, NearestNeighborColorMap};
use quantette::color_space::{oklab_to_srgb8, srgb8_to_oklab};
use quantette::deps::palette::Srgb;
use quantette::dither::FloydSteinberg;
use quantette::{ImageRef, PaletteSize, Pipeline};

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
        .filter(|(p, q)| visibly_differs(p, q))
        .count()
}

/// 目に見えて違う画素か (BGRA。どれかのチャンネルの差が `VISIBLE_DELTA` を超える)。静止画ピンの「1 つ前との違い」も使う。
pub(crate) fn visibly_differs(p: &[u8], q: &[u8]) -> bool {
    p[..3]
        .iter()
        .zip(&q[..3])
        .any(|(x, y)| x.abs_diff(*y) > VISIBLE_DELTA)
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
pub(crate) fn downscale(bgra: &[u8], w: u32, h: u32, pct: u32) -> (Cow<'_, [u8]>, u32, u32) {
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

/// 50% 以上の縮小では 1 箱は最大 2×2 画素。1×1 はそのまま、残りは
/// BGRA を 2 チャンネルずつ並列に加算する。一般経路と同じく最後に 1 回だけ丸める。
fn small_boxes(
    bgra: &[u8],
    stride: usize,
    xs: &[usize],
    ys: &[usize],
    oxs: Range<usize>,
    oys: Range<usize>,
    out: &mut [u8],
) {
    let ow = xs.len() - 1;
    let pixels =
        |row: &[u8], x: usize| u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into().unwrap());
    let avg = |a: u32, b: u32| (a | b) - (((a ^ b) & 0xfefe_fefe) >> 1);
    let four = |a: u32, b: u32, c: u32, d: u32| {
        let mean = |a: u32, b: u32, c: u32, d: u32| {
            let mask = 0x00ff_00ff;
            (((a & mask) + (b & mask) + (c & mask) + (d & mask) + 0x0002_0002) >> 2) & mask
        };
        mean(a, b, c, d) | (mean(a >> 8, b >> 8, c >> 8, d >> 8) << 8)
    };
    // 等倍に近い縮小では 1×1 の箱が横に続く。行ごとに同じ分岐を繰り返さず、
    // 2 画素を平均する列の間はまとめてコピーする。更新矩形の両端で切る。
    let wide: Vec<_> = if 5 * ow >= 4 * xs[ow] && oxs.len() >= 32 {
        oxs.clone().filter(|&x| xs[x + 1] - xs[x] == 2).collect()
    } else {
        Vec::new()
    };
    out[oys.start * ow * 4..oys.end * ow * 4]
        .par_chunks_mut(ow * 4)
        .with_min_len(16)
        .enumerate()
        .for_each(|(r, row)| {
            let y = oys.start + r;
            let top = &bgra[ys[y] * stride..(ys[y] + 1) * stride];
            let bottom = &bgra[(ys[y + 1] - 1) * stride..ys[y + 1] * stride];
            let two_rows = ys[y + 1] - ys[y] == 2;
            if !two_rows && !wide.is_empty() {
                let mut start = oxs.start;
                for &ox in &wide {
                    let x = xs[ox];
                    row[start * 4..ox * 4].copy_from_slice(&top[xs[start] * 4..x * 4]);
                    let v = avg(pixels(top, x), pixels(top, x + 1));
                    row[ox * 4..ox * 4 + 4].copy_from_slice(&v.to_le_bytes());
                    start = ox + 1;
                }
                row[start * 4..oxs.end * 4].copy_from_slice(&top[xs[start] * 4..xs[oxs.end] * 4]);
                return;
            }
            for ox in oxs.clone() {
                let x = xs[ox];
                let a = pixels(top, x);
                let v = match (two_rows, xs[ox + 1] - x == 2) {
                    (false, false) => a,
                    (false, true) => avg(a, pixels(top, x + 1)),
                    (true, false) => avg(a, pixels(bottom, x)),
                    (true, true) => four(
                        a,
                        pixels(top, x + 1),
                        pixels(bottom, x),
                        pixels(bottom, x + 1),
                    ),
                };
                row[ox * 4..ox * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
        });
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
    if w <= ow * 2 && h <= oh * 2 {
        small_boxes(bgra, w * 4, &xs, &ys, oxs, oys, out);
        return;
    }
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
    plan_with(store, opts, opts.decimate_fps)
}

/// `plan_frames` を fps の上限 `fps` で。
fn plan_with(store: &FrameStore, opts: &GifOptions, fps: Option<u32>) -> Vec<(usize, u128)> {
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
    let fps = fps.filter(|&f| f > 0).map(u128::from);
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

/// 試し書きはヘッダや終端を含むバイト数だけを数え、GIF 本体のメモリを確保しない。
#[derive(Default)]
struct GifOutput<'a> {
    bytes: Option<&'a mut Vec<u8>>,
    len: usize,
}

impl std::io::Write for GifOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(bytes) = &mut self.bytes {
            bytes.extend_from_slice(buf);
        }
        self.len += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encode_gif_with(
    store: &FrameStore,
    opts: &GifOptions,
    quality: Quality,
    cap: Option<usize>,
    progress: &mut dyn FnMut(usize, usize),
) -> (Vec<u8>, Option<(usize, usize)>) {
    let mut bytes = Vec::new();
    let mut out = GifOutput {
        bytes: Some(&mut bytes),
        len: 0,
    };
    let cut = encode_gif_into(store, opts, quality, cap, progress, &mut out);
    (bytes, cut)
}

/// トリム・削除・fps 間引き・倍率を当てて GIF を作る。無限ループ。フレームごとにローカルパレット。
/// 倍率は復元したフレームを縮めてから当て、差分と量子化は縮めた画素で行う。
/// `progress(書いたフレーム数, このエンコードのフレーム数)` を、始めに 0 で、以後フレームを 1 枚書くごとに呼ぶ。
/// `cap` を超えたら残りを書かずに打ち切り、(書いたフレーム数, このエンコードのフレーム数) を返す。
/// 打ち切ったバイト列は大きさを見るためだけの物で、書き出さない。
///
/// 段は 3 つ。直列の段は復元・注釈・縮小・差で、フレームごとに書く矩形を作り、まとめに積む
/// (前のフレームに依るので順に回す)。並列の段は、まとめのフレームの量子化と LZW をフレームをまたいで並列に回す。
/// 書く段は、まとめの順にフレームを書き、`progress` と `cap` の判定を行う。打ち切ったらまとめの残りは捨てる。
/// まとめ N の並列の段の間に、まとめ N+1 の直列の段を回す (`rayon::join`)。
/// バイト列は 1 フレームずつ量子化して書いていた前の経路と同じ (gif のヘッダと LZW は同じ関数を通る)。
fn encode_gif_into(
    store: &FrameStore,
    opts: &GifOptions,
    quality: Quality,
    cap: Option<usize>,
    progress: &mut dyn FnMut(usize, usize),
    out: &mut GifOutput<'_>,
) -> Option<(usize, usize)> {
    crate::insight_scope!("gif_encode");
    let plan = gif_delays(&plan_frames(store, opts));
    progress(0, plan.len());
    let (sw, sh) = scaled_size(store.width, store.height, opts.scale_pct);
    let w = sw as usize;
    let mut enc =
        gif::Encoder::new(out, sw as u16, sh as u16, &[]).expect("Vec への書き込みは失敗しない");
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
        let mut batch: Vec<BatchFrame> = Vec::new();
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
            let (rect, rows, before) = if let (true, Some(prev)) = (unchanged, &shown) {
                (one, extract(prev, w, one), None)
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
                let before = shown
                    .as_ref()
                    .filter(|_| quality != Quality::High)
                    .map(|prev| extract(prev, w, rect));
                match &mut shown {
                    Some(prev) => put(prev, w, rect, &rows),
                    None => shown = Some(small.to_vec()),
                }
                (rect, rows, before)
            };
            cur_idx = Some(idx);
            seg_shown = seg;
            batch_px += rect.w * rect.h;
            batch.push((k, delay, rect, rows, before));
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
                    .map(|(k, delay, rect, rows, before)| {
                        (
                            k,
                            quantize_frame(rect, &rows, before.as_deref(), delay, quality),
                        )
                    })
                    .collect::<Vec<_>>()
            },
            || serial(&mut at),
        );
        for (k, frame) in frames {
            enc.write_lzw_pre_encoded_frame(&frame)
                .expect("Vec への書き込みは失敗しない");
            progress(k + 1, plan.len());
            if k + 1 < plan.len() && cap.is_some_and(|c| enc.get_ref().len > c) {
                // 先に作った次のまとめは書かずに捨てる。
                cut = Some((k + 1, plan.len()));
                break 'write;
            }
        }
        batch = following;
    }
    enc.into_inner().expect("Vec への書き込みは失敗しない");
    cut
}

/// まとめを閉じる画素の量 (バイト)。1 画素あたり、持っている行 (BGRA 4) + 量子化に渡す RGB (3)
/// + quantette の中の Oklab (12) + 添字 (1) の 20 バイトと見積もる。1080p の全面で約 12 フレーム。
const BATCH_BYTES: usize = 512 << 20;
const BATCH_BYTES_PER_PX: usize = 20;
/// まとめを閉じる枚数。矩形の小さい録画でも、書き出しの帯が数段に分かれて進むように。
const BATCH_FRAMES: usize = 32;

/// 1 フレームの量子化 (ローカルパレット) と LZW。書くのは `write_lzw_pre_encoded_frame`。
/// `before` は前に書いた画素の同じ矩形 (バランスとサイズ重視)。あれば、変わらない画素を透明の色にする。
fn quantize_frame(
    rect: Rect,
    rows: &[u8],
    before: Option<&[u8]>,
    delay: u16,
    quality: Quality,
) -> gif::Frame<'static> {
    let mut transparent = None;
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
        match quality {
            // 誤差拡散は前の画素の誤差に依るので、静止部分も模様が動いてちらつき、差分も大きくなる。
            Quality::High => Pipeline::new()
                .ditherer(FloydSteinberg::new())
                .parallel(true)
                .input_image(image)
                .output_srgb8_indexed_image()
                .into_parts(),
            Quality::Balanced => match indexed(rect, &pixels, before, true) {
                Some((palette, indices, t)) => {
                    transparent = t;
                    (palette, indices)
                }
                None => Pipeline::new()
                    .ditherer(None)
                    .input_image(image)
                    .output_srgb8_indexed_image()
                    .into_parts(),
            },
            // 変わらない画素を透明にする (前のフレームがあるとき)。
            Quality::Small if before.is_some() => match indexed(rect, &pixels, before, false) {
                Some((palette, indices, t)) => {
                    transparent = t;
                    (palette, indices)
                }
                None => Pipeline::new()
                    .ditherer(None)
                    .input_image(image)
                    .output_srgb8_indexed_image()
                    .into_parts(),
            },
            Quality::Small => Pipeline::new()
                .ditherer(None)
                .parallel(true)
                .input_image(image)
                .output_srgb8_indexed_image()
                .into_parts(),
        }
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
        transparent,
        ..Default::default()
    };
    crate::insight_scope!("gif_lzw");
    frame.make_lzw_pre_encoded();
    frame
}

/// 書き出しの品質のプリセット。GIF はディザ (高品質 = Floyd-Steinberg、バランス = Bayer、サイズ重視 = なし)、
/// mp4 は画質 (`mp4::quality_value`)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    High,
    #[default]
    Balanced,
    Small,
}

/// 量子化したフレーム: (パレット, 添字, 透明の色の添字)。
type Indexed = (Vec<Srgb<u8>>, Vec<u8>, Option<u8>);

/// まとめの 1 フレーム: (k, delay, 矩形, BGRA の行, 前に書いた画素の同じ矩形 (高品質のほか。変わらない画素を透明にする))。
type BatchFrame = (usize, u16, Rect, Vec<u8>, Option<Vec<u8>>);

/// 8×8 の Bayer 行列 (0〜63)。
const BAYER8: [u8; 64] = [
    0, 32, 8, 40, 2, 34, 10, 42, 48, 16, 56, 24, 50, 18, 58, 26, 12, 44, 4, 36, 14, 46, 6, 38, 60,
    28, 52, 20, 62, 30, 54, 22, 3, 35, 11, 43, 1, 33, 9, 41, 51, 19, 59, 27, 49, 17, 57, 25, 15,
    47, 7, 39, 13, 45, 5, 37, 63, 31, 55, 23, 61, 29, 53, 21,
];

/// バランス (`dither`、順序ディザ) とサイズ重視の、前のフレームがあるときの量子化: 矩形の画素から作ったパレットへ、
/// Bayer の閾値を足した画素 (サイズ重視は足さない) をいちばん近い色で引く。
/// 閾値はフレーム全体の座標 (`rect.x + x`, `rect.y + y`) で引く。変わっていない画素は前のフレームと同じ入力になり、
/// 模様が矩形の位置に合わせて動かない (動くとちらつく)。
/// 閾値の振れ幅はパレットの 1 段 (各色からいちばん近い別の色までの sRGB の距離の平均)。色の少ないパレット
/// (文字だけなど) で段が開きすぎないよう、均等な 256 色の 1 段 (255 / ∛256 ≈ 40) を上限にする。
/// `before` (前に書いた画素の同じ矩形、BGRA) があれば、それと同じ画素を透明の色 (3 つ目の値) にする。
/// GIF のフレームは前を残す (dispose = keep) ので、変わらない画素は前のフレームの色のまま表示される。
/// パレットは変わった画素だけから 255 色まで作り、最後に透明の色を足す。
/// パレットを作れなければ (変わった画素が無い) `None` (呼び手はディザなしにする)。
fn indexed(
    rect: Rect,
    pixels: &[Srgb<u8>],
    before: Option<&[u8]>,
    dither: bool,
) -> Option<Indexed> {
    let same = |i: usize| {
        before.is_some_and(|b| {
            let p = pixels[i];
            b[i * 4 + 2] == p.red && b[i * 4 + 1] == p.green && b[i * 4] == p.blue
        })
    };
    let changed: Vec<Srgb<u8>> = (0..pixels.len())
        .filter(|&i| !same(i))
        .map(|i| pixels[i])
        .collect();
    let mut pipeline = Pipeline::new().ditherer(None).parallel(true);
    if before.is_some() {
        pipeline = pipeline.palette_size(PaletteSize::from_u16_clamped(255));
    }
    let palette = pipeline.input_slice(&changed).ok()?.output_oklab_palette();
    let mut srgb = oklab_to_srgb8(&palette);
    let d2 = |a: &Srgb<u8>, b: &Srgb<u8>| {
        let d = |x: u8, y: u8| (f32::from(x) - f32::from(y)).powi(2);
        d(a.red, b.red) + d(a.green, b.green) + d(a.blue, b.blue)
    };
    let step = if srgb.len() > 1 {
        let sum: f32 = srgb
            .iter()
            .enumerate()
            .map(|(i, a)| {
                srgb.iter()
                    .enumerate()
                    .filter(|&(j, _)| j != i)
                    .map(|(_, b)| d2(a, b))
                    .fold(f32::INFINITY, f32::min)
                    .sqrt()
            })
            .sum();
        (sum / srgb.len() as f32).min(255.0 / 256f32.cbrt())
    } else {
        0.0
    };
    // サイズ重視 (`dither` でない) は閾値を足さない。
    let step = if dither { step } else { 0.0 };
    let map = NearestNeighborColorMap::new(palette);
    // 透明の色はパレットの最後 (255 色までなので 255 以下)。
    let clear = before.map(|_| {
        srgb.push(Srgb::new(0, 0, 0));
        (srgb.len() - 1) as u8
    });
    let indices = pixels
        .par_chunks(rect.w)
        .enumerate()
        .flat_map_iter(|(y, row)| {
            let gy = (rect.y + y) & 7;
            let shifted: Vec<Srgb<u8>> = row
                .iter()
                .enumerate()
                .map(|(x, p)| {
                    let t = (f32::from(BAYER8[gy * 8 + ((rect.x + x) & 7)]) + 0.5) / 64.0 - 0.5;
                    let c = |v: u8| (f32::from(v) + t * step).round().clamp(0.0, 255.0) as u8;
                    Srgb::new(c(p.red), c(p.green), c(p.blue))
                })
                .collect();
            srgb8_to_oklab(&shifted)
                .into_iter()
                .enumerate()
                .map(|(x, c)| match clear {
                    Some(t) if same(y * rect.w + x) => t,
                    _ => map.palette_index(&c),
                })
                .collect::<Vec<u8>>()
        })
        .collect();
    Some((srgb, indices, clear))
}

/// サイズ上限に収めた GIF と、収めるのに使った倍率・fps の上限・品質。
pub struct Fitted {
    pub bytes: Vec<u8>,
    pub scale_pct: u32,
    pub decimate_fps: Option<u32>,
    pub quality: Quality,
    /// 下げ切っても上限を超えた。
    pub over: bool,
    /// 上限を超えて下げる段を通ったときの、最後の fps (間引かないなら録画の fps 相当)。通らなければ `None`。
    pub reduced_fps: Option<u32>,
    /// GIF が `budget` を超えたので作るのをやめた (`bytes` は空)。
    pub out_of_memory: bool,
}

/// GIF を組み立ててよいメモリ (バイト): 今の `min(空き物理, 空きコミット) ÷ 2`。GIF はメモリの上で全体を作るので、
/// これを超えたら確保の失敗 (abort) の前に止める。読めなければ上限なし。
/// debug ビルドでは `MANENT_GIF_MEMORY_MB` で下げられる (実機の確認用)。
pub fn gif_memory_budget() -> usize {
    #[cfg(debug_assertions)]
    if let Some(mb) = std::env::var("MANENT_GIF_MEMORY_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        return mb << 20;
    }
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    match unsafe { GlobalMemoryStatusEx(&mut m) } {
        Ok(()) => (m.ullAvailPhys.min(m.ullAvailPageFile) / 2) as usize,
        Err(_) => usize::MAX,
    }
}

/// 書き出しの固定。固定したものは上限に合わせて下げない。上限が無ければ意味を持たない。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lock {
    #[default]
    None,
    Fps,
    Scale,
}

/// 上限に合わせて下げる倍率の床 (%)。
pub const SCALE_FLOOR: u32 = 25;
/// 上限に合わせて下げる GIF の fps の床 (fps のセグメントのいちばん低い値)。
pub const GIF_FPS_FLOOR: u32 = 10;
/// 上限に合わせるときに狙う、上限の割合 (`lg-in2`)。予測の外れの分の余裕。
pub const TARGET: f64 = 0.93;

/// 素材の fps: 書き出す区間 (トリム・削除の後) を間引かずに出す枚数 ÷ 秒の切り上げ。最小 1。
pub fn source_fps(store: &FrameStore, opts: &GifOptions) -> u32 {
    let plan = plan_with(store, opts, None);
    let ns = plan.iter().map(|f| f.1).sum::<u128>();
    if ns == 0 {
        return 1;
    }
    // 録画の刻みは 1 秒 / fps の ns 未満を切り捨てる。1 枚あたり 1 ns 未満の不足で
    // 30 fps を 31 と判定すると、同じ 30 fps を指定しても 2 枚目が落ちる。
    let n = plan.len() as u128;
    let fps = (n * 1_000_000_000).div_ceil(ns + n);
    u32::try_from(fps).unwrap_or(u32::MAX)
}

/// fps の選択肢 `choices` (昇順) のうち、素材の fps `native` 以下でいちばん近い値。どれも素材より高ければ `None`
/// (間引かない)。
pub fn initial_fps(choices: &[u32], native: u32) -> Option<u32> {
    choices.iter().copied().rfind(|&f| f <= native)
}

/// 大きさのモデル: 固定分 + フレームあたり × フレーム数 + 秒あたり × 秒 (`lg-in1`。trim-shot の `GifSizeModel`)。
/// 固定分は、先頭のフレーム (GIF は全面、mp4 はキーフレームと入れ物) が 2 枚目以降の 1 枚より余分にかかる分。
/// 秒あたりは絵の変化の分で、fps を下げても払う。フレームあたりは fps に比例する分 (フレームの頭・パレット)。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SizeModel {
    fixed: f64,
    per_frame: f64,
    per_sec: f64,
}

impl SizeModel {
    fn total(&self, frames: usize, secs: f64) -> f64 {
        if frames == 0 {
            return 0.0;
        }
        self.fixed + self.per_frame * frames as f64 + self.per_sec * secs.max(0.0)
    }

    /// 窓を合わせて解く (trim-shot の `SolveSizeModel` を、窓ごとではなく全部の窓の和で)。
    /// 窓は (大きさ, fps 半分で作った大きさ, 先頭の 1 枚だけで作った大きさ, 枚数, fps 半分の枚数, フレームの間隔の秒)。
    /// 2 枚目以降の 1 枚あたりは、全部の窓の (大きさ − 先頭) の和 ÷ (枚数 − 1) の和。中央値で窓を選ばないのは、
    /// 窓の半分より少ない窓にしか入らない変化 (15 枚ごとの点滅など) を捨てないため。
    /// fps を半分にして増えた 1 枚あたりが、間隔 1 つ分の絵の変化 (秒あたり)。固定分は頭の窓の先頭からだけ取る
    /// (ほかの窓の先頭は窓を別に作った副産物で、書き出しには出ない)。
    fn pooled(windows: &[(f64, f64, f64, usize, usize, f64)], head_first: f64) -> Self {
        let (mut body, mut steps, mut half_body, mut half_steps, mut gaps) = (0.0, 0, 0.0, 0, 0.0);
        for &(whole, half, first, n, n_half, gap) in windows {
            body += whole - first;
            steps += n.saturating_sub(1);
            gaps += gap * n.saturating_sub(1) as f64;
            if n_half >= 2 {
                half_body += half - first;
                half_steps += n_half - 1;
            }
        }
        if steps == 0 {
            return Self {
                fixed: 0.0,
                per_frame: head_first,
                per_sec: 0.0,
            };
        }
        let delta = (body / steps as f64).max(0.0);
        let gap = gaps / steps as f64;
        let fixed = (head_first - delta).max(0.0);
        if half_steps == 0 || gap <= 0.0 {
            return Self {
                fixed,
                per_frame: delta,
                per_sec: 0.0,
            };
        }
        let half_delta = (half_body / half_steps as f64).max(0.0);
        let per_gap = (half_delta - delta).clamp(0.0, delta);
        Self {
            fixed,
            per_frame: delta - per_gap,
            per_sec: per_gap / gap,
        }
    }
}

/// 書き出す計画 (`plan_frames`)。
type Plan = [(usize, u128)];

/// 試しエンコードの 1 回: (指定を当てた `opts`, 品質) → バイト数。`None` はやめた (新しい設定が来た・失敗)。
pub(crate) type SampleFn<'a, Q> = dyn FnMut(&GifOptions, Q) -> Option<usize> + 'a;

/// 試しエンコードから作る、(fps, 倍率, 品質) → 大きさの見積り。基準はサンプルを作った (fps, 倍率, 品質)。
pub(crate) struct Sizer<Q> {
    model: SizeModel,
    /// 書き出す秒。
    secs: f64,
    /// 間引かないときの fps。
    pub native: u32,
    /// サンプルを作った fps と倍率。
    f0: u32,
    s0: u32,
    q0: Q,
    /// fps (添字) ごとの書き出す枚数と、計画の枚数。
    counts: Vec<usize>,
    plan_counts: Vec<usize>,
    /// キーフレームの間隔 (秒)。0 は先頭だけ (GIF)。間隔ごとに固定分を払う。
    key_secs: f64,
    /// 倍率 (添字) ごとの面積。
    areas: Vec<f64>,
    /// サンプルの窓と、基準の品質での窓の大きさの和。
    windows: Vec<Range<usize>>,
    window_sum: f64,
    /// 測った品質ごとの、基準の品質に対する大きさの比。
    ratios: Vec<(Q, f64)>,
    /// 倍率で縮まない分の割合 (`calibrate_scale`)。0 は全部が面積に比例する (mp4)。
    fixed_share: f64,
}

/// 試しエンコードの窓の数と、1 つの窓の枚数 (頭・中・末の 13 枚ずつ、`lg-in1`)。窓は和でまとめる (`SizeModel::pooled`)。
const WINDOWS: usize = 3;
const WINDOW: usize = 13;

/// 頭・中・末の測定範囲。mp4 の先行計測と Sizer が同じ入力を使う。
pub(crate) fn sample_windows(plan: &[(usize, u128)], end: usize) -> Vec<Range<usize>> {
    let at = |k: usize| plan.get(k).map_or(end, |p| p.0);
    if plan.len() <= WINDOWS * WINDOW {
        std::iter::once(at(0)..end).collect()
    } else {
        // 頭から末まで等間隔に置く (末の窓は計画の終わりで終わる)。
        let last = plan.len() - WINDOW;
        (0..WINDOWS)
            .map(|k| {
                let a = (k * last + (WINDOWS - 1) / 2) / (WINDOWS - 1);
                at(a)..at(a + WINDOW)
            })
            .collect()
    }
}

impl<Q: Copy + PartialEq> Sizer<Q> {
    /// `opts` の (fps の上限, 倍率) と品質 `q0` で、頭・中・末の 3 か所 (各 `WINDOW` 枚) を試しにエンコードする。
    /// 書き出す枚数が 3 窓に足りなければ全体を 1 つの窓にする。`opts` の区間と fps は一時的に書き換え、戻して返す。
    /// `frames(plan)` は計画から書く枚数 (GIF の delay で落ちる枚数、mp4 の同じ画で延ばす分を除く)、
    /// `area(倍率)` は書き出す画素数。
    pub(crate) fn sample(
        store: &FrameStore,
        opts: &mut GifOptions,
        q0: Q,
        frames: &dyn Fn(&Plan) -> usize,
        area: &dyn Fn(u32) -> f64,
        key_secs: f64,
        encode: &mut SampleFn<Q>,
    ) -> Option<Self> {
        let (range, user_fps) = (opts.range.clone(), opts.decimate_fps);
        let native = source_fps(store, opts);
        let f0 = user_fps
            .filter(|&f| f > 0)
            .map_or(native, |f| f.min(native));
        let (counts, plan_counts): (Vec<usize>, Vec<usize>) = (0..=native)
            .map(|f| {
                let plan = match f {
                    0 => Vec::new(),
                    f if f == native => plan_with(store, opts, None),
                    f => plan_with(store, opts, Some(f)),
                };
                (frames(&plan), plan.len())
            })
            .unzip();
        let fps = |f: u32| (f < native).then_some(f);
        let plan = plan_with(store, opts, fps(f0));
        let secs = plan.iter().map(|f| f.1).sum::<u128>() as f64 / 1e9;
        let end = range.end.min(store.len());
        let windows = sample_windows(&plan, end);
        let mut run = |opts: &mut GifOptions, r: Range<usize>, f: u32| {
            opts.range = r;
            opts.decimate_fps = fps(f);
            let n = frames(&plan_frames(store, opts));
            let gap = plan_frames(store, opts).iter().map(|p| p.1).sum::<u128>() as f64
                / 1e9
                / n.max(1) as f64;
            encode(opts, q0).map(|b| (b as f64, n, gap))
        };
        let mut sampled_windows = Vec::new();
        let (mut head_first, mut window_sum) = (0.0, 0.0);
        let mut sampled = || -> Option<()> {
            for (k, w) in windows.iter().enumerate() {
                let (whole, n, gap) = run(opts, w.clone(), f0)?;
                let (first, _, _) = run(opts, w.start..w.start + 1, f0)?;
                let (half, n_half) = if f0 >= 2 && n >= 3 {
                    let (b, n, _) = run(opts, w.clone(), f0 / 2)?;
                    (b, n)
                } else {
                    (0.0, 0)
                };
                if k == 0 {
                    head_first = first;
                }
                window_sum += whole;
                sampled_windows.push((whole, half, first, n, n_half, gap));
            }
            Some(())
        };
        let done = sampled();
        opts.range = range;
        opts.decimate_fps = user_fps;
        done?;
        Some(Self {
            model: SizeModel::pooled(&sampled_windows, head_first),
            secs,
            native,
            f0,
            s0: opts.scale_pct,
            q0,
            counts,
            plan_counts,
            key_secs,
            areas: (0..=100).map(area).collect(),
            windows,
            window_sum,
            ratios: Vec::new(),
            fixed_share: 0.0,
        })
    }

    /// 書き出す秒。
    pub(crate) fn secs(&self) -> f64 {
        self.secs
    }

    /// 選んだ fps (`opts` の fps の上限を素材の fps までにした値)。
    pub(crate) fn fps0(&self) -> u32 {
        self.f0
    }

    /// (fps, 倍率) と基準の品質での大きさ。倍率は面積の 1 次式 (`calibrate_scale`。測っていなければ面積の比)、
    /// fps は枚数で換算する。
    pub(crate) fn estimate(&self, f: u32, s: u32) -> f64 {
        let f = f.clamp(1, self.native) as usize;
        let n = self.counts[f];
        // キーフレームの数: 入力の `key_secs` × fps (計画の枚数 ÷ 秒、mp4 の `MF_MT_FRAME_RATE`) 枚ごとに 1 つ。
        let keys = if self.key_secs > 0.0 && self.secs > 0.0 {
            let rate = (self.plan_counts[f] as f64 / self.secs).round().max(1.0);
            (n as f64 / (self.key_secs * rate)).ceil().max(1.0)
        } else {
            1.0
        };
        let k = self.fixed_share;
        (self.model.total(n, self.secs) + self.model.fixed * (keys - 1.0))
            * (k + (1.0 - k) * self.area_ratio(s))
    }

    /// 倍率 `s` の、基準の倍率に対する面積の比。
    fn area_ratio(&self, s: u32) -> f64 {
        self.areas[s.min(100) as usize] / self.areas[self.s0.min(100) as usize].max(1.0)
    }

    /// 窓を基準の fps・倍率 `s`・品質 `q` で作った大きさの和。`opts` は戻して返す。
    fn window_bytes(
        &self,
        opts: &mut GifOptions,
        s: u32,
        q: Q,
        encode: &mut SampleFn<Q>,
    ) -> Option<f64> {
        let saved = (opts.range.clone(), opts.decimate_fps, opts.scale_pct);
        opts.decimate_fps = (self.f0 < self.native).then_some(self.f0);
        opts.scale_pct = s;
        let sum = self.windows.iter().try_fold(0.0, |sum, w| {
            opts.range = w.clone();
            encode(opts, q).map(|b| sum + b as f64)
        });
        (opts.range, opts.decimate_fps, opts.scale_pct) = saved;
        sum
    }

    /// 倍率で縮まない分 (GIF はフレームごとのパレットと頭) を、窓を倍率 `s1` でも作って測る。以後の `estimate` は
    /// 大きさを面積の 1 次式 (縮まない分 + 面積に比例する分) で換算する。面積の比だけでは、25 % で −24 % 外れた
    /// (t261214-a003)。`s1` が基準の倍率より小さくなければ測らない。`None` はやめた。
    pub(crate) fn calibrate_scale(
        &mut self,
        opts: &mut GifOptions,
        s1: u32,
        encode: &mut SampleFn<Q>,
    ) -> Option<()> {
        let x = self.area_ratio(s1);
        if x >= 1.0 {
            return Some(());
        }
        let r = self.window_bytes(opts, s1, self.q0, encode)? / self.window_sum.max(1.0);
        self.fixed_share = ((r - x) / (1.0 - x)).clamp(0.0, 1.0);
        Some(())
    }

    /// 品質 `q` の、基準の品質に対する大きさの比。初めて聞かれた品質は、窓を (基準の fps と倍率で) 作り直して測る。
    pub(crate) fn ratio(
        &mut self,
        opts: &mut GifOptions,
        q: Q,
        encode: &mut SampleFn<Q>,
    ) -> Option<f64> {
        if q == self.q0 {
            return Some(1.0);
        }
        if let Some(&(_, r)) = self.ratios.iter().find(|(k, _)| *k == q) {
            return Some(r);
        }
        let r = self.window_bytes(opts, self.s0, q, encode)? / self.window_sum.max(1.0);
        self.ratios.push((q, r));
        Some(r)
    }

    /// 全体を `bytes` にしたとき、収まるトリムの秒 (`lg-in5`): 大きさが秒に比例するとして、`limit` の `TARGET` に
    /// 入る秒の切り捨て。1 秒未満か、今より短くならなければ `None`。
    fn fit_secs(&self, bytes: f64, limit: usize) -> Option<f64> {
        let fit = (self.secs * limit as f64 * TARGET / bytes.max(1.0)).floor();
        (fit >= 1.0 && fit < self.secs).then_some(fit)
    }
}

/// 上限に合わせて下げる組 (fps, 倍率, 品質) を選ぶ (`lg-in2`、Q3・Q5・Q13・Q14)。
/// `fits` になるまで fps を `fps_floor` へ → 倍率を `SCALE_FLOOR` へ → 品質を下げる、の順。どの段も今より上げず、
/// 選んだ値がすでに床より低ければ下げない。固定したものは下げない。品質は `qualities` (先頭が選んだ品質、
/// 後ろほど小さくなる) の中で収まるいちばん前を二分で探す。どれも収まらなければいちばん後ろを返す。
pub(crate) fn reduce<Q: Copy>(
    fps: u32,
    scale: u32,
    qualities: &[Q],
    lock: Lock,
    fps_floor: u32,
    mut fits: impl FnMut(u32, u32, Q) -> bool,
) -> (u32, u32, Q) {
    let q0 = qualities[0];
    let (mut f, mut s) = (fps, scale);
    if fits(f, s, q0) {
        return (f, s, q0);
    }
    if lock != Lock::Fps {
        let floor = fps_floor.min(f);
        f = (floor..=f).rev().find(|&v| fits(v, s, q0)).unwrap_or(floor);
    }
    if lock != Lock::Scale && !fits(f, s, q0) {
        let floor = SCALE_FLOOR.min(s);
        s = (floor..=s).rev().find(|&v| fits(f, v, q0)).unwrap_or(floor);
    }
    if fits(f, s, q0) {
        return (f, s, q0);
    }
    // 収まらない品質が前、収まる品質が後ろに並ぶとして、収まる最初の添字。
    let (mut lo, mut hi) = (1, qualities.len() - 1);
    if lo > hi {
        return (f, s, q0);
    }
    while lo < hi {
        let mid = (lo + hi) / 2;
        if fits(f, s, qualities[mid]) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    (f, s, qualities[lo])
}

/// 予測 (`lg-in1`〜`lg-in5`): 書き出す前に見込む大きさと、上限に合わせて下げた後の設定。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Prediction<Q> {
    /// 予測サイズ (バイト)。下げた後の設定での値。
    pub bytes: u64,
    /// 下げた後の fps (間引かないなら素材の fps)。
    pub fps: u32,
    pub scale_pct: u32,
    pub quality: Q,
    /// 上限に合わせて fps・倍率・品質のどれかを下げた。
    pub reduced: bool,
    /// 下げ切っても上限を超える見込み。
    pub over: bool,
    /// 超える見込みのとき、上限に収まるトリムの秒 (`lg-in5`)。
    pub fit_secs: Option<f64>,
}

/// `Sizer` から予測を作る (GIF と mp4 で共通)。`extra` は映像の外の大きさ (mp4 の音)。
/// 上限が無いか、選んだ設定で上限に収まる見込みなら下げない (`lg-keep2`)。`None` はやめた。
#[allow(clippy::too_many_arguments)]
pub(crate) fn predict_with<Q: Copy + PartialEq>(
    sizer: &mut Sizer<Q>,
    opts: &mut GifOptions,
    qualities: &[Q],
    lock: Lock,
    fps_floor: u32,
    limit: Option<usize>,
    extra: f64,
    encode: &mut SampleFn<Q>,
) -> Option<Prediction<Q>> {
    let (f0, s0, q0) = (sizer.fps0(), opts.scale_pct, qualities[0]);
    let mut stopped = false;
    let mut est = |sizer: &mut Sizer<Q>, f: u32, s: u32, q: Q| -> f64 {
        match sizer.ratio(opts, q, encode) {
            Some(r) => sizer.estimate(f, s) * r + extra,
            None => {
                stopped = true;
                f64::INFINITY
            }
        }
    };
    let first = est(sizer, f0, s0, q0);
    let (f, s, q) = match limit {
        Some(l) if first > l as f64 => {
            let target = l as f64 * TARGET;
            reduce(f0, s0, qualities, lock, fps_floor, |f, s, q| {
                est(sizer, f, s, q) <= target
            })
        }
        _ => (f0, s0, q0),
    };
    let bytes = est(sizer, f, s, q);
    if stopped {
        return None;
    }
    let over = limit.is_some_and(|l| bytes > l as f64);
    Some(Prediction {
        bytes: bytes as u64,
        fps: f,
        scale_pct: s,
        quality: q,
        reduced: (f, s) != (f0, s0) || q != q0,
        over,
        fit_secs: limit
            .filter(|_| over)
            .and_then(|l| sizer.fit_secs(bytes, l)),
    })
}

/// 計画のうち、前に書いたフレームから画素の変わるフレームの数 (mp4 の書くサンプルの数。同じ画のフレームは
/// 前のサンプルを延ばす。注釈の切り替わりは数えない)。
pub(crate) fn changed_frames(store: &FrameStore, plan: &[(usize, u128)]) -> usize {
    let mut prev: Option<usize> = None;
    plan.iter()
        .filter(|&&(i, _)| {
            let changed =
                prev.is_none_or(|p| store.frames[p + 1..=i].iter().any(|f| f.rect.is_some()));
            prev = Some(i);
            changed
        })
        .count()
}

/// GIF の品質の段: 選んだ品質と、それより小さくなる品質 (高品質 → バランス → サイズ重視)。
fn gif_qualities(q: Quality) -> &'static [Quality] {
    const ALL: [Quality; 3] = [Quality::High, Quality::Balanced, Quality::Small];
    &ALL[ALL.iter().position(|&a| a == q).unwrap_or(1)..]
}

/// GIF の書く枚数 (delay が 2 未満で落ちる枚数を除く)。
fn gif_count(plan: &[(usize, u128)]) -> usize {
    gif_delays(plan).len()
}

/// GIF の試しエンコード。`stop()` が真ならやめる。
fn gif_sampler<'a>(
    store: &'a FrameStore,
    stop: &'a dyn Fn() -> bool,
) -> impl FnMut(&GifOptions, Quality) -> Option<usize> + 'a {
    move |o, q| {
        if stop() {
            return None;
        }
        let mut out = GifOutput::default();
        encode_gif_into(store, o, q, None, &mut |_, _| {}, &mut out);
        Some(out.len)
    }
}

fn gif_sizer(
    store: &FrameStore,
    opts: &mut GifOptions,
    quality: Quality,
    encode: &mut SampleFn<Quality>,
) -> Option<Sizer<Quality>> {
    let (w, h) = (store.width, store.height);
    let mut sizer = Sizer::sample(
        store,
        opts,
        quality,
        &gif_count,
        &|s| {
            let (w, h) = scaled_size(w, h, s);
            f64::from(w) * f64::from(h)
        },
        0.0,
        encode,
    )?;
    sizer.calibrate_scale(opts, SCALE_FLOOR, encode)?;
    Some(sizer)
}

/// GIF の予測。`opts` の fps の上限・倍率と `quality` を選んだ設定とし、`limit` (バイト) に合わせて下げた後を返す。
/// 裏のスレッドから呼ぶ。`stop()` が真になったら (新しい設定が来たら) 試しエンコードの間でやめて `None` を返す。
pub fn predict_gif(
    store: &FrameStore,
    mut opts: GifOptions,
    quality: Quality,
    lock: Lock,
    limit: Option<usize>,
    stop: &dyn Fn() -> bool,
) -> Option<Prediction<Quality>> {
    let mut encode = gif_sampler(store, stop);
    let mut sizer = gif_sizer(store, &mut opts, quality, &mut encode)?;
    predict_with(
        &mut sizer,
        &mut opts,
        gif_qualities(quality),
        lock,
        GIF_FPS_FLOOR,
        limit,
        0.0,
        &mut encode,
    )
}

/// `encode_gif_fit` を品質 サイズ重視 (ディザなし、変わらない画素は透明)・固定なしで呼ぶ。
#[cfg(any(debug_assertions, test))]
pub fn encode_gif_within(
    store: &FrameStore,
    opts: GifOptions,
    limit: Option<usize>,
    budget: usize,
    progress: &mut dyn FnMut(u32, usize, usize),
) -> Fitted {
    encode_gif_fit(
        store,
        opts,
        Quality::Small,
        Lock::None,
        limit,
        budget,
        progress,
    )
}

/// 上限 `limit` バイト (`None` は上限なし) に収まるように GIF を作る (`lg-in2`・`lg-in3`・`lg-keep2`・`lg-keep3`)。
/// 1 回目は選んだ設定 (`opts` の fps の上限と倍率、`quality`) のまま作り、収まればそれを返す (上限の無いときと同じ)。
/// 超えたら試しエンコードでモデルを作り、fps → 倍率 → 品質の順に上限の `TARGET` に入る組を探して焼き直す
/// (`reduce`)。焼き直しのたびに実測と予測の比でモデルを直す。エンコードは 1 回目を含め最大 3 回。
/// `progress(何回目, 書いたフレーム数, そのエンコードのフレーム数)` は回ごとに 0 から呼ぶ (1 回目が 1)。
/// 上限を超えた回は、超えたフレームで打ち切る (最後になりうる回を除く)。
/// `budget` (`gif_memory_budget`) を超える GIF は、そこで打ち切って `out_of_memory` を返す。
pub fn encode_gif_fit(
    store: &FrameStore,
    mut opts: GifOptions,
    quality: Quality,
    lock: Lock,
    limit: Option<usize>,
    budget: usize,
    progress: &mut dyn FnMut(u32, usize, usize),
) -> Fitted {
    let done = |bytes: Vec<u8>, opts: &GifOptions, q: Quality, limit: Option<usize>| Fitted {
        over: limit.is_some_and(|l| bytes.len() > l),
        bytes,
        scale_pct: opts.scale_pct,
        decimate_fps: opts.decimate_fps,
        quality: q,
        reduced_fps: None,
        out_of_memory: false,
    };
    let no_memory = |opts: &GifOptions, q: Quality| Fitted {
        out_of_memory: true,
        ..done(Vec::new(), opts, q, None)
    };
    let Some(limit) = limit else {
        let (bytes, cut) = encode_gif_with(store, &opts, quality, Some(budget), &mut |d, n| {
            progress(1, d, n)
        });
        if cut.is_some() || bytes.len() > budget {
            return no_memory(&opts, quality);
        }
        return done(bytes, &opts, quality, None);
    };
    let native = source_fps(store, &opts);
    let qualities = gif_qualities(quality);
    let (mut f, mut s, mut q) = (
        opts.decimate_fps
            .filter(|&f| f > 0)
            .map_or(native, |f| f.min(native)),
        opts.scale_pct,
        quality,
    );
    // 下げ切った組。ここまで来た回は打ち切らない (超えた GIF をそのまま返す)。
    let bottom = reduce(f, s, qualities, lock, GIF_FPS_FLOOR, |_, _, _| false);
    let mut pass = 1;
    let mut model = None;
    let mut encode = gif_sampler(store, &|| false);
    let target = limit as f64 * TARGET;
    loop {
        let last = pass == 3 || (f, s, q) == bottom;
        let cap = if last { budget } else { limit.min(budget) };
        let (bytes, cut) =
            encode_gif_with(store, &opts, q, Some(cap), &mut |d, n| progress(pass, d, n));
        let measured = bytes.len();
        if pass > 1 {
            eprintln!(
                "gif: pass {pass} {f} fps {s}% {q:?}: {measured} bytes, cut {cut:?}, limit {limit}"
            );
        }
        if cap == budget && (cut.is_some() || measured > budget) {
            return no_memory(&opts, q);
        }
        if last || (cut.is_none() && measured <= limit) {
            return Fitted {
                reduced_fps: (pass > 1).then_some(f),
                ..done(bytes, &opts, q, Some(limit))
            };
        }
        // 試し書きや次の回と前回の出力を同時に持たない。下げる余地があるときだけモデルを作る。
        drop(bytes);
        if model.is_none() {
            model = gif_sizer(store, &mut opts, quality, &mut encode);
        }
        let Some(sizer) = model.as_mut() else {
            return no_memory(&opts, q);
        };
        // 実測と予測の比。打ち切った回は、書いた枚数までの予測と比べる。
        let whole = sizer.ratio(&mut opts, q, &mut encode).unwrap_or(1.0) * sizer.estimate(f, s);
        let predicted = match cut {
            Some((k, n)) => {
                let m = sizer.model;
                let part = m.total(k, sizer.secs * k as f64 / n as f64);
                whole * part / m.total(n, sizer.secs).max(1.0)
            }
            None => whole,
        };
        let c = measured as f64 / predicted.max(1.0);
        let next = reduce(f, s, qualities, lock, GIF_FPS_FLOOR, |f, s, q| {
            sizer.ratio(&mut opts, q, &mut encode).unwrap_or(1.0) * sizer.estimate(f, s) * c
                <= target
        });
        (f, s, q) = next;
        opts.scale_pct = s;
        opts.decimate_fps = (f < native).then_some(f);
        pass += 1;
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
        // 間引いた区間の途中でも、全面を持つコマより前の差分は後からすべて上書きされる。
        let from = (from..=idx)
            .rev()
            .find(|&i| store.stores_full_frame(i))
            .unwrap_or(from);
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

#[cfg(test)]
pub(crate) mod tests {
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
        encode_gif_with(store, opts, Quality::Small, None, &mut |_, _| {}).0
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
    fn recorded_ticks_keep_all_frames_at_the_selected_rate() {
        let frames = moving_box(16, 16, 30, 7);
        for fps in [10, 15, 24, 30, 60] {
            let tick = Duration::from_secs(1) / fps;
            let store = store_of(&frames, 16, 16, |i| tick * i as u32);
            for range in [0..30, 12..14, 29..30] {
                let mut opts = GifOptions {
                    range: range.clone(),
                    deleted: BTreeSet::new(),
                    decimate_fps: None,
                    end: tick * 30,
                    scale_pct: 100,
                    annots: Vec::new(),
                };
                let native = source_fps(&store, &opts);
                assert_eq!(native, fps);
                opts.decimate_fps = Some(fps).filter(|&f| f < native);
                let plan = plan_frames(&store, &opts);
                assert_eq!(plan.len(), range.len());
                if fps == 30 {
                    assert_eq!(gif_count(&plan), range.len());
                }
            }
        }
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
    fn small_boxes_match_channel_means() {
        let (w, h) = (73u32, 55u32);
        let src: Vec<_> = (0..w * h * 4)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        for pct in [50, 51, 67, 87, 90, 93, 99] {
            let (out, ow, oh) = downscale(&src, w, h, pct);
            for y in 0..oh {
                for x in 0..ow {
                    let mut sum = [0u32; 4];
                    let mut n = 0;
                    for sy in y * h / oh..(y + 1) * h / oh {
                        for sx in x * w / ow..(x + 1) * w / ow {
                            let start = ((sy * w + sx) * 4) as usize;
                            for (v, &c) in sum.iter_mut().zip(&src[start..start + 4]) {
                                *v += u32::from(c);
                            }
                            n += 1;
                        }
                    }
                    let start = ((y * ow + x) * 4) as usize;
                    assert_eq!(
                        out[start..start + 4],
                        sum.map(|v| ((v + n / 2) / n) as u8),
                        "{pct}% at {x},{y}"
                    );
                }
            }
        }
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

    /// 下げる順と床と固定 (Q3・Q5・Q13・Q14): fps を床まで → 倍率を 25 % まで → 品質、の順に、収まる所まで下げる。
    /// 固定したものは下げない。選んだ値が床より低ければ上げない。見積り = fps × 倍率 × 品質の係数。
    #[test]
    fn reduce_lowers_fps_then_scale_then_quality_to_the_floors() {
        let q = [3u32, 2, 1];
        for (fps, scale, lock, floor, cap, want) in [
            (30, 100, Lock::None, 10, 9000, (30, 100, 3)),
            (30, 100, Lock::None, 10, 6000, (20, 100, 3)),
            (30, 100, Lock::None, 10, 1500, (10, 50, 3)),
            (30, 100, Lock::None, 10, 500, (10, 25, 2)),
            (30, 100, Lock::None, 10, 1, (10, 25, 1)),
            (60, 100, Lock::None, 15, 1, (15, 25, 1)),
            (30, 100, Lock::Fps, 10, 1500, (30, 25, 2)),
            (30, 100, Lock::Scale, 10, 1500, (10, 100, 1)),
            (8, 20, Lock::None, 10, 1, (8, 20, 1)),
        ] {
            let got = reduce(fps, scale, &q, lock, floor, |f, s, q| f * s * q <= cap);
            assert_eq!(
                got, want,
                "{fps} fps {scale}% {lock:?} floor {floor} cap {cap}"
            );
        }
    }

    #[test]
    fn quality_ratio_uses_original_scale_and_restores_options_even_on_cancel() {
        let store = store_of(&moving_box(32, 24, 15, 7), 32, 24, ts30);
        let mut opts = GifOptions {
            range: 0..15,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(15),
            scale_pct: 80,
            annots: Vec::new(),
        };
        let mut sizer =
            gif_sizer(&store, &mut opts, Quality::High, &mut |_, _| Some(1000)).unwrap();
        let mut sample = |o: &GifOptions, q: Quality| {
            assert_eq!((o.scale_pct, o.decimate_fps), (80, None));
            assert_eq!(q, Quality::Balanced);
            Some(750)
        };
        opts.scale_pct = 25;
        opts.decimate_fps = Some(10);
        opts.range = 2..12;
        assert_eq!(
            sizer.ratio(&mut opts, Quality::Balanced, &mut sample),
            Some(0.75)
        );
        assert_eq!(
            (opts.range.clone(), opts.decimate_fps, opts.scale_pct),
            (2..12, Some(10), 25)
        );
        assert_eq!(
            sizer.ratio(&mut opts, Quality::Small, &mut |_, _| None),
            None
        );
        assert_eq!(
            (opts.range, opts.decimate_fps, opts.scale_pct),
            (2..12, Some(10), 25)
        );
    }

    #[test]
    fn gif_trials_count_bytes_and_minimum_settings_return_the_first_pass() {
        let store = store_of(&moving_box(32, 24, 8, 5), 32, 24, ts30);
        let opts = || GifOptions {
            range: 0..8,
            deleted: BTreeSet::new(),
            decimate_fps: Some(10),
            end: ts30(8),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let bytes = encode_gif(&store, &opts());
        assert_eq!(
            gif_sampler(&store, &|| false)(&opts(), Quality::Small),
            Some(bytes.len())
        );
        let mut passes = 0;
        let fit = encode_gif_fit(
            &store,
            opts(),
            Quality::Small,
            Lock::Scale,
            Some(1),
            usize::MAX,
            &mut |p, _, _| passes = p,
        );
        assert!(fit.over && !fit.out_of_memory);
        assert_eq!(passes, 1);
        assert_eq!(fit.reduced_fps, None);
        assert_eq!(fit.bytes, bytes);
        // 終端だけで予算を超える場合も、途中の GIF や予算超過の GIF を返さない。
        for limit in [None, Some(1), Some(bytes.len() * 2)] {
            let fit = encode_gif_fit(
                &store,
                opts(),
                Quality::Small,
                Lock::Scale,
                limit,
                bytes.len() - 1,
                &mut |_, _, _| {},
            );
            assert!(fit.out_of_memory && fit.bytes.is_empty());
        }
    }

    /// 等倍の 3 分の 1 の上限を付けると、焼き直して上限の中に収める。上限が無ければ等倍のまま。
    /// 160 × 120 にする: 64 × 48 では 1 フレームのパレット (最大 768 バイト) が画素と同じくらいの大きさで、
    /// 面積の比の換算 (`lg-in1`) が外れ、3 回で収まらない (t261214-12e4 で測った)。
    #[test]
    fn encode_within_limit_fits_under_the_limit() {
        let frames = moving_box(160, 120, 30, 13);
        let store = store_of(&frames, 160, 120, ts30);
        let opts = || GifOptions {
            range: 0..30,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(30),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let full = encode_gif_within(&store, opts(), None, usize::MAX, &mut |_, _, _| {});
        assert!(!full.over);
        assert_eq!((full.scale_pct, full.decimate_fps), (100, None));
        let limit = full.bytes.len() / 3;
        let fit = encode_gif_within(&store, opts(), Some(limit), usize::MAX, &mut |_, _, _| {});
        assert!(
            !fit.over && fit.bytes.len() <= limit,
            "{} > {limit} at {}% {:?}",
            fit.bytes.len(),
            fit.scale_pct,
            fit.decimate_fps
        );
        assert!(fit.scale_pct < 100 || fit.decimate_fps.is_some());
    }

    /// GIF がメモリの上限 (`budget`) を超えたら、上限なしでも、下げ切っても超えるサイズ上限でも作るのをやめる。
    /// 上限の中に収まる GIF はそのまま作る。打ち切るのは最後のフレームの前なので、下げ切っても 3 枚残る 3 秒にする。
    #[test]
    fn encode_within_stops_over_the_memory_budget() {
        let frames = moving_box(64, 48, 90, 13);
        let store = store_of(&frames, 64, 48, ts30);
        let opts = || GifOptions {
            range: 0..90,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(90),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let full = encode_gif_within(&store, opts(), None, usize::MAX, &mut |_, _, _| {});
        let n = full.bytes.len();
        // 1 バイトの上限は下げ切っても超える。その下げ切った GIF の大きさを基準にする。
        let floor = encode_gif_within(&store, opts(), Some(1), usize::MAX, &mut |_, _, _| {});
        assert!(floor.over && !floor.out_of_memory);
        let m = floor.bytes.len();
        for (limit, budget, oom) in [
            (None, n / 2, true),
            (Some(1), m / 2, true),
            (Some(1), m * 2, false),
            (None, n * 2, false),
        ] {
            let fit = encode_gif_within(&store, opts(), limit, budget, &mut |_, _, _| {});
            assert_eq!(fit.out_of_memory, oom, "limit {limit:?}, budget {budget}");
            assert_eq!(
                fit.bytes.is_empty(),
                oom,
                "limit {limit:?}, budget {budget}"
            );
        }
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
        let fit = encode_gif_within(
            &store,
            opts(),
            Some(full / 3),
            usize::MAX,
            &mut |p, d, n| calls.push((p, d, n)),
        );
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
            // 透明の画素 (alpha 0) は前のフレームを残す。
            for (row, y) in f.buffer.chunks_exact(fw * 4).zip(t..) {
                for (px, x) in row.chunks_exact(4).zip(l..) {
                    if px[3] != 0 {
                        canvas[(y * cw + x) * 4..(y * cw + x) * 4 + 4].copy_from_slice(px);
                    }
                }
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
            // 透明の画素 (alpha 0) は前のフレームを残す (dispose = keep)。
            for (row, y) in f.buffer.chunks_exact(fw * 4).zip(t..) {
                for (px, x) in row.chunks_exact(4).zip(l..) {
                    if px[3] != 0 {
                        canvas[(y * cw + x) * 4..(y * cw + x) * 4 + 4].copy_from_slice(px);
                    }
                }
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
        // t261214-12e4 でサイズ重視も変わらない画素を透明の色にした後の値 (前のフレームのある差分の量子化が変わる)。
        // 期待値の更新はユーザーが 2026-12-14 に許可した (Gate 2 の答え (a))。
        assert_eq!((bytes.len(), fnv), (9298, 0x844e_c4bb_2dd3_dcfa));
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
        // t261214-12e4 でサイズ重視も変わらない画素を透明の色にした後の値 (前のフレームのある差分の量子化が変わる)。
        // 期待値の更新はユーザーが 2026-12-14 に許可した (Gate 2 の答え (a))。
        assert_eq!((bytes.len(), fnv(&bytes)), (5263, 0x331e_995f_a119_5275));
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
        // t261214-12e4 でサイズ重視も変わらない画素を透明の色にした後の値 (前のフレームのある差分の量子化が変わる)。
        // 期待値の更新はユーザーが 2026-12-14 に許可した (Gate 2 の答え (a))。
        assert_eq!(
            got,
            [
                (942_802, 0xf5c2_27f8_2f2f_c502),
                (380_415, 0xa3cd_a2dc_1892_0c2e)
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
        encode_gif_within(
            &store,
            opts(),
            Some(full / 4),
            usize::MAX,
            &mut |p, d, n| {
                passes = passes.max(p);
                if p == 1 {
                    first.push((d, n));
                }
            },
        );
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

    /// 縦横のグラデーションの背景に、文字に見立てた暗い点の行がフレームごとに 2 画素ずつ上へ流れる BGRA 列。
    fn scrolling_text(w: usize, h: usize, n: usize) -> Vec<Vec<u8>> {
        let mut s = 7u32;
        // 流れる頁 (高さ h + 2n) の文字の画素。行は 10 画素ごと、字は 3 × 5 の升の中の点。
        let page_h = h + 2 * n;
        let mut ink = vec![false; w * page_h];
        for line in (2..page_h.saturating_sub(7)).step_by(10) {
            for gx in (4..w.saturating_sub(4)).step_by(4) {
                for dy in 0..5 {
                    for dx in 0..3 {
                        ink[(line + dy) * w + gx + dx] = xorshift(&mut s).is_multiple_of(3);
                    }
                }
            }
        }
        (0..n)
            .map(|i| {
                let mut f = Vec::with_capacity(w * h * 4);
                for y in 0..h {
                    for x in 0..w {
                        if ink[(y + 2 * i) * w + x] {
                            f.extend_from_slice(&[40, 30, 30, 255]);
                        } else {
                            f.extend_from_slice(&[
                                (x * 255 / w) as u8,
                                (y * 255 / h) as u8,
                                (128 + x * 60 / w) as u8,
                                255,
                            ]);
                        }
                    }
                }
                f
            })
            .collect()
    }

    /// 品質の 3 種: 同じ設定で 高品質 ≥ バランス ≥ サイズ重視 の大きさになる。ディザが効く模様 (グラデーション)
    /// なので、3 つが同じ大きさにはならない (`>` で比べる)。
    #[test]
    fn dither_sizes_order_high_balanced_small() {
        let (w, h, n) = (240, 160, 30);
        let store = store_of(&scrolling_text(w, h, n), w as u32, h as u32, ts30);
        let opts = GifOptions {
            range: 0..n,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(n),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let size = |q| {
            encode_gif_with(&store, &opts, q, None, &mut |_, _| {})
                .0
                .len()
        };
        let [high, balanced, small] = [Quality::High, Quality::Balanced, Quality::Small].map(size);
        eprintln!("dither sizes: high {high}, balanced {balanced}, small {small}");
        assert!(
            high > balanced && balanced > small,
            "{high} {balanced} {small}"
        );
    }

    /// 静止部分: 書き直す矩形の中でも、元の画素が変わらない所は前のフレームの色のまま表示される (バランスと
    /// サイズ重視は透明の色で前を残す)。対照の高品質 (透明の色を使わない) は、フレームごとのパレットと誤差拡散で
    /// 全部は保たれない (この検査が色の変化を拾える証し)。
    #[test]
    fn bayer_keeps_static_pixels_inside_the_rewritten_rect() {
        let (w, h, n) = (160usize, 120usize, 8usize);
        let bg: Vec<u8> = (0..w * h)
            .flat_map(|p| {
                let (x, y) = (p % w, p / w);
                [(x * 255 / w) as u8, (y * 255 / h) as u8, 90, 255]
            })
            .collect();
        // 2 つの離れた小さな箱がフレームごとに動く: 差の矩形は 2 つを囲み、間の静止した背景も書き直す。
        let boxes = |i: usize| [(10 + 3 * i, 9 + i), (130 - i, 90 + 3 * i)];
        let in_box = |i: usize, x: usize, y: usize| {
            boxes(i)
                .iter()
                .any(|&(bx, by)| (bx..bx + 6).contains(&x) && (by..by + 6).contains(&y))
        };
        let frames: Vec<Vec<u8>> = (0..n)
            .map(|i| {
                let mut f = bg.clone();
                for y in 0..h {
                    for x in 0..w {
                        if in_box(i, x, y) {
                            f[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&[255; 4]);
                        }
                    }
                }
                f
            })
            .collect();
        let store = store_of(&frames, w as u32, h as u32, ts30);
        let opts = GifOptions {
            range: 0..n,
            deleted: BTreeSet::new(),
            decimate_fps: None,
            end: ts30(n),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let kept = |q| {
            let gif = encode_gif_with(&store, &opts, q, None, &mut |_, _| {}).0;
            let (_, _, c) = canvases(&gif);
            let (mut same, mut total) = (0, 0);
            for k in 1..n {
                // 2 つの箱を囲む矩形の中の、前後どちらのフレームでも箱でない画素。
                for y in 9 + k - 1..90 + 3 * k + 6 {
                    for x in 10 + 3 * (k - 1)..136 - (k - 1) {
                        if in_box(k, x, y) || in_box(k - 1, x, y) {
                            continue;
                        }
                        total += 1;
                        let p = (y * w + x) * 4;
                        same += usize::from(c[k][p..p + 4] == c[k - 1][p..p + 4]);
                    }
                }
            }
            same as f64 / total as f64
        };
        let [high, balanced, small] = [Quality::High, Quality::Balanced, Quality::Small].map(kept);
        eprintln!("static pixels kept: high {high:.3}, balanced {balanced:.3}, small {small:.3}");
        assert!(high < 1.0, "control: {high:.3}");
        assert_eq!((balanced, small), (1.0, 1.0));
    }

    /// 予測の当たり具合の模様 (320 × 240、30 fps、10 秒): 静止に近い・スクロール・全面が動く。
    pub(crate) fn prediction_patterns() -> Vec<(&'static str, Vec<Vec<u8>>)> {
        let (w, h, n) = (320usize, 240usize, 300usize);
        // 静止に近い: 平らな面と文字の塊の画面で、小さな矢印 (箱) がゆっくり動き、文字の入力位置が 0.5 秒ごとに点滅する。
        let mut s = 11u32;
        let ui: Vec<u8> = (0..w * h)
            .flat_map(|p| {
                let (x, y) = (p % w, p / w);
                let text = (40..200).contains(&y) && (80..300).contains(&x) && y % 12 < 8;
                if text && xorshift(&mut s).is_multiple_of(3) {
                    [30, 30, 30, 255]
                } else if x < 64 {
                    [70, 60, 55, 255]
                } else if y < 24 {
                    [200, 190, 185, 255]
                } else {
                    [245, 245, 245, 255]
                }
            })
            .collect();
        let near_static = (0..n)
            .map(|i| {
                let mut f = ui.clone();
                let (bx, by) = (100 + i / 3, 60 + i / 5);
                for y in by..by + 12 {
                    for x in bx..bx + 8 {
                        f[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&[0, 0, 0, 255]);
                    }
                }
                if (i / 15) % 2 == 0 {
                    for y in 210..226 {
                        f[(y * w + 90) * 4..(y * w + 90) * 4 + 4].copy_from_slice(&[0, 0, 0, 255]);
                    }
                }
                f
            })
            .collect();
        // 全面が動く: 斜めに流れる縞の明暗と、毎フレーム変わる弱い粒。
        let mut s = 5u32;
        let motion = (0..n)
            .map(|i| {
                (0..w * h)
                    .flat_map(|p| {
                        let (x, y) = (p % w, p / w);
                        let t =
                            ((x + 3 * i) as f32 / 23.0).sin() + ((y + 2 * i) as f32 / 17.0).cos();
                        let v = (128.0 + 60.0 * t) as i32 + (xorshift(&mut s) % 9) as i32 - 4;
                        let v = v.clamp(0, 255) as u8;
                        [v, v / 2 + 40, 255 - v, 255]
                    })
                    .collect()
            })
            .collect();
        vec![
            ("near-static", near_static),
            ("scroll", scrolling_text(w, h, n)),
            ("full-motion", motion),
        ]
    }

    /// 予測 (`predict_gif`) が実際の大きさの ±25 % に入る (選んだ設定のまま、模様 3 本、品質 バランス)。
    #[test]
    fn gif_prediction_lands_within_25_percent() {
        let mut worst = 0f64;
        for (name, frames) in prediction_patterns() {
            let n = frames.len();
            let store = store_of(&frames, 320, 240, ts30);
            let opts = || GifOptions {
                range: 0..n,
                deleted: BTreeSet::new(),
                decimate_fps: None,
                end: ts30(n),
                scale_pct: 100,
                annots: Vec::new(),
            };
            let p = predict_gif(&store, opts(), Quality::Balanced, Lock::None, None, &|| {
                false
            })
            .unwrap();
            let actual = encode_gif_with(&store, &opts(), Quality::Balanced, None, &mut |_, _| {})
                .0
                .len();
            let err = (p.bytes as f64 / actual as f64 - 1.0) * 100.0;
            eprintln!(
                "gif prediction {name}: predicted {}, actual {actual}, error {err:+.1}%",
                p.bytes
            );
            worst = worst.max(err.abs());
        }
        assert!(worst <= 25.0, "worst {worst:.1}%");
    }

    /// 上限に合わせて下げるとき、予測 (`predict_gif`) がエンコーダ (`encode_gif_fit`) と同じ組 (fps・倍率・品質) を
    /// 選び、予測サイズが実際の ±25 % に入る (t261214-a003)。全面が動く模様、選んだ設定は 15 fps・100 %・バランス。
    /// 上限が 15 fps・100 % の大きさの 5 % なら、エンコーダは倍率を床まで下げ、品質も下げる (倍率を面積の比だけで
    /// 換算した予測は 26 %・バランスで入ると見込んだ)。6 % なら品質は下げない。上限が大きければどちらも下げない。
    #[test]
    fn gif_prediction_lowers_like_the_encoder() {
        let (_, frames) = prediction_patterns()
            .into_iter()
            .find(|p| p.0 == "full-motion")
            .unwrap();
        let n = frames.len();
        let store = store_of(&frames, 320, 240, ts30);
        let opts = || GifOptions {
            range: 0..n,
            deleted: BTreeSet::new(),
            decimate_fps: Some(15),
            end: ts30(n),
            scale_pct: 100,
            annots: Vec::new(),
        };
        let full = gif_sampler(&store, &|| false)(&opts(), Quality::Balanced).unwrap();
        for (limit, lowered) in [
            (full * 5 / 100, Some(true)),
            (full * 6 / 100, Some(false)),
            (full * 2, None),
        ] {
            let p = predict_gif(
                &store,
                opts(),
                Quality::Balanced,
                Lock::None,
                Some(limit),
                &|| false,
            )
            .unwrap();
            let fit = encode_gif_fit(
                &store,
                opts(),
                Quality::Balanced,
                Lock::None,
                Some(limit),
                usize::MAX,
                &mut |_, _, _| {},
            );
            let err = (p.bytes as f64 / fit.bytes.len() as f64 - 1.0) * 100.0;
            eprintln!(
                "limit {limit}: predicted {} fps {}% {:?} {} bytes, encoded {:?} fps {}% {:?} {} bytes, error {err:+.1}%",
                p.fps,
                p.scale_pct,
                p.quality,
                p.bytes,
                fit.decimate_fps,
                fit.scale_pct,
                fit.quality,
                fit.bytes.len()
            );
            match lowered {
                // 下げる上限: エンコーダが品質を下げたか (対照) を確かめてから、予測の組と比べる。
                Some(q) => {
                    assert_eq!(fit.quality != Quality::Balanced, q, "control");
                    assert_eq!(
                        (Some(p.fps), p.scale_pct, p.quality),
                        (fit.decimate_fps, fit.scale_pct, fit.quality)
                    );
                }
                None => {
                    assert!(!p.reduced);
                    assert_eq!(
                        (fit.reduced_fps, fit.scale_pct, fit.quality),
                        (None, 100, Quality::Balanced)
                    );
                }
            }
            assert!(err.abs() <= 25.0, "error {err:+.1}%");
        }
    }
}
