//! ループの印の判定: 縮めた灰色の絵の列から、始めの絵に戻る終わりの位置を探す。画面には依存しない。
//! 規則と値の根拠は KNOWLEDGE.md の「ループの印の判定」(t261224-5759 と、見逃しを減らした 2026-12-26 の計測)。

use std::sync::Arc;
use std::time::Duration;

use rayon::prelude::*;

use crate::clip::{FrameStore, Rect};
use crate::timeline::Timeline;

/// 続けて比べる枚数。
const RUN: usize = 3;
/// これ未満の差は「差なし」とみなす: 元の画素で `FLOOR` (濃さ × 画素)。升の差の合計では `FLOOR_SUM` に収める。
/// 下げすぎると mp4 の雑音が動きに見え、上げすぎると広い録画の小さい動きが消える。
const FLOOR: f64 = 1_152.0;
const FLOOR_SUM: (f64, f64) = (2.0, 8.0);
/// 谷に入る、直前の山との比。
const ACCEPT: f64 = 0.18;
/// 谷に入る、フレームの間に落ちた分を引いた差と山の比。
const SPLIT: f64 = 0.05;
/// 1 フレームの動きが山のこの割合を超えるほど速いと、分かれた底と別の絵を見分けられないので、上の比を使わない。
const FAST: f64 = 0.8;
/// 谷を閉じる、谷の底と今の比。
const RISE: f64 = 0.35;
/// 底との差が山のこの割合以内なら同じ近さとし、先の方を採る。
const TIE: f64 = 0.01;
/// 逆向きの方が、始めの近くの 1 フレームの動きのこの割合より近ければ捨てる。
const BACK: f64 = 0.5;
/// 動きを測る前後の枚数。
const NEAR: usize = 4;
/// 残る差の上限: 1 コマの動きのこの割合か、元の画素で `CURSOR` (濃さ × 画素) の大きい方。
const STEP: f64 = 1.5;
const CURSOR: f64 = 160_000.0;
/// これより短いループには印を出さない。
const MIN_LOOP: f64 = 0.5;
/// カーソルに隠れた動きを探す升の塊の大きさ (横と縦) と、その中で「差なし」とみなす差。
const TILE: usize = 8;
const TILE_FLOOR: f64 = 1.0;
/// 塊の中の動きは、戻るはずの周のこの割合以上で戻っていること。
const EVERY: f64 = 0.7;
/// 等間隔に並ばない印は、近さがこれ未満なら出さない。戻らない録画に付く嘘の印は、ここに集まる。
const WEAK: f32 = 0.3;

/// 録画の全フレームの、縮めた灰色の絵。番号は保存したフレームの添字なので、削除では作り直さない。
pub(super) struct Gray {
    /// この絵の元。ピンの置き場と違えば (貼り付けなど) 古い。
    pub(super) store: Arc<FrameStore>,
    /// 縮めた絵の幅。
    gw: usize,
    cells: usize,
    /// 升 1 つに入る元の画素の数。
    area: f64,
    px: Vec<u8>,
}

impl Gray {
    /// 全フレームを順に復元して縮める。`stop` が真になったら `None`。`tick` には済んだ割合 (0〜1) を渡す。
    pub(super) fn build(
        store: Arc<FrameStore>,
        (w, h): (usize, usize),
        stop: impl Fn() -> bool,
        tick: impl Fn(f32),
    ) -> Option<Gray> {
        crate::insight_scope!("loop_gray");
        let n = store.len();
        let (gw, gh) = small((w, h), side(n));
        let cells = gw * gh;
        let mut px: Vec<u8> = Vec::with_capacity(cells * n);
        let mut buf = vec![0; w * h * 4];
        for i in 0..n {
            if stop() {
                return None;
            }
            match i.checked_sub(1) {
                Some(p) => px.extend_from_within(p * cells..),
                None => px.resize(cells, 0),
            }
            if let Some(r) = store.frame_into(i, &mut buf, i.checked_sub(1)) {
                shrink(&buf, (w, h), &mut px[i * cells..], (gw, gh), r);
            }
            tick((i + 1) as f32 / n as f32);
        }
        Some(Gray {
            store,
            gw,
            cells,
            area: (w * h) as f64 / cells as f64,
            px,
        })
    }

    fn at(&self, i: usize) -> &[u8] {
        &self.px[i * self.cells..(i + 1) * self.cells]
    }

    /// i と j の差を `part` の中だけで数える。
    fn diff(&self, i: usize, j: usize, part: Part) -> f64 {
        let (a, b) = (self.at(i), self.at(j));
        match part {
            Part::Whole => sad(a, b),
            Part::Tile(x, y) => (y..(y + TILE).min(self.cells / self.gw))
                .map(|y| y * self.gw + x..y * self.gw + (x + TILE).min(self.gw))
                .map(|r| sad(&a[r.clone()], &b[r]))
                .sum(),
        }
    }

    fn tiles(&self) -> Vec<Part> {
        (0..self.cells / self.gw)
            .step_by(TILE)
            .flat_map(|y| (0..self.gw).step_by(TILE).map(move |x| Part::Tile(x, y)))
            .collect()
    }
}

/// 縮めた絵の長辺。約 58,000 フレームまで 128 MB に収める。
/// shortcut: 大きさは範囲でなく録画の枚数で決める。長い録画の短い範囲で見逃しが目立てば、範囲ごとに作り直す。
fn side(frames: usize) -> usize {
    match frames {
        0..=9_300 => 160,
        9_301..=25_900 => 96,
        _ => 64,
    }
}

/// 長辺 `l` の大きさ (縦横比は保つ。元が小さければ元のまま)。
fn small((w, h): (usize, usize), l: usize) -> (usize, usize) {
    let k = (l as f64 / w.max(h) as f64).min(1.0);
    let f = |v: usize| ((v as f64 * k).round() as usize).max(1);
    (f(w), f(h))
}

/// `r` に触れる升だけ、升の中の全画素の平均の濃さに書き直す。
fn shrink(bgra: &[u8], (w, h): (usize, usize), out: &mut [u8], (gw, gh): (usize, usize), r: Rect) {
    let y0 = r.y * gh / h;
    let y1 = ((r.y + r.h) * gh).div_ceil(h).min(gh);
    let x0 = r.x * gw / w;
    let x1 = ((r.x + r.w) * gw).div_ceil(w).min(gw);
    out[y0 * gw..y1 * gw]
        .par_chunks_mut(gw)
        .with_min_len(8)
        .enumerate()
        .for_each(|(j, row)| {
            let gy = y0 + j;
            let (a, b) = (gy * h / gh, ((gy + 1) * h / gh).max(gy * h / gh + 1));
            for (gx, cell) in row.iter_mut().enumerate().take(x1).skip(x0) {
                let (c, d) = (gx * w / gw, ((gx + 1) * w / gw).max(gx * w / gw + 1));
                let mut acc = 0u64;
                for y in a..b {
                    for p in bgra[(y * w + c) * 4..(y * w + d) * 4].chunks_exact(4) {
                        acc += u64::from(
                            u32::from(p[0]) * 29 + u32::from(p[1]) * 150 + u32::from(p[2]) * 77,
                        );
                    }
                }
                *cell = (acc / (((b - a) * (d - c)) as u64 * 256)) as u8;
            }
        });
}

/// 2 枚の差: 升ごとの差から 1 (mp4 の雑音) を引いた残りの合計。
fn sad(a: &[u8], b: &[u8]) -> f64 {
    // 128 升ずつ u16 で足す (255 × 128 < 65536)。
    let sum: u32 = a
        .chunks(128)
        .zip(b.chunks(128))
        .map(|(a, b)| {
            u32::from(
                a.iter()
                    .zip(b)
                    .map(|(x, y)| u16::from(x.abs_diff(*y).saturating_sub(1)))
                    .sum::<u16>(),
            )
        })
        .sum();
    f64::from(sum)
}

/// 縮めた絵の中の、比べる範囲。
#[derive(Clone, Copy)]
enum Part {
    Whole,
    /// 左上の升 (横, 縦) から `TILE` 升四方。
    Tile(usize, usize),
}

/// 印 (終わりのフレーム, 始めの絵への近さ 0〜1)。終わりは「次の残るフレームが始めの絵とほぼ同じ」位置で、
/// 覚えた終わり (`Timeline::loop_end`) まで。始めは、トリムの中の最初の残るフレーム。
pub(super) fn marks(gray: &Gray, tl: &Timeline) -> Vec<(usize, f32)> {
    crate::insight_scope!("loop_marks");
    let Some(end) = tl.loop_end else {
        return Vec::new();
    };
    // 残るフレームだけの列で見る。以下の s・k は `seq` の添字。
    let seq: Vec<usize> = (0..tl.len()).filter(|&i| tl.kept(i)).collect();
    let (s, n) = (seq.partition_point(|&i| i < tl.trim.0), seq.len());
    if n < s + RUN + 1 {
        return Vec::new();
    }
    // s から k の手前までを再生する時間が足りる最初の k (削除したフレームの時間は数えない)。
    let mut played = Duration::ZERO;
    let first = (s + 1..n)
        .find(|&k| {
            played += tl.own(seq[k - 1]);
            played.as_secs_f64() >= MIN_LOOP - 1e-6
        })
        .unwrap_or(n);
    let look = |part| Look::new(gray, &seq, s, part);
    let whole = look(Part::Whole);
    let mut found = whole.returns(first);
    pick(&mut found, s, n);
    // 残りの差がカーソルの大きさに収まる k。無ければ、下の塊を見るまでもない。
    let small = |k: usize| whole.es[k] <= CURSOR / gray.area;
    if found.is_empty() && (first..whole.es.len()).any(small) {
        // 動き続けるカーソルが小さい動きを隠している: 升の塊ごとに探し、いちばんよく動く塊の印を採る。
        found = gray
            .tiles()
            .into_par_iter()
            .filter_map(|t| {
                // ほとんど動かない塊は、全フレームを比べる前に飛ばす (`busy` は半分より多くを求める)。
                let some = |k: &usize| gray.diff(seq[*k], seq[s], t) > 0.0;
                let probe = || (s + 1..n).step_by(16);
                if probe().filter(some).count() * 4 < probe().count() {
                    return None;
                }
                let l = look(t);
                let busy = l.busy()?;
                let mut v = l.returns(first);
                v.retain(|&(k, _)| small(k));
                lap(&v, s, n).map(|_| (busy, v))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map_or(Vec::new(), |t| t.1);
    }
    // k は始めと同じ絵なので、終わりはその 1 つ前。
    found
        .into_iter()
        .map(|(k, near)| (seq[k - 1], near))
        .filter(|m| m.0 <= end)
        .collect()
}

/// 始め `s` から録画の終わり `n` まで、同じ間隔でほぼ毎周 (2 周以上) 戻っているか。
fn lap(found: &[(usize, f32)], s: usize, n: usize) -> Option<f64> {
    let at = |i: usize| i.checked_sub(1).map_or(s, |i| found[i].0);
    let gap = (1..=found.len()).map(|i| at(i) - at(i - 1)).min()?;
    let span = (at(found.len()) - s) as f64;
    let lap = span / (span / gap as f64).round();
    let ok = found.len() as f64 >= (EVERY * ((n - s) as f64 / lap).floor()).max(2.0)
        && (at(1) - s) as f64 <= lap + 2.0
        && found.iter().all(|&(k, _)| off(k - s, lap) <= 2.0);
    ok.then_some(lap)
}

/// 近い印だけで等間隔に並ぶなら、その間隔から外れた印を捨てる。並ばなければ、弱い印を捨てる。
fn pick(found: &mut Vec<(usize, f32)>, s: usize, n: usize) {
    let mut lows: Vec<f32> = found.iter().map(|m| m.1).collect();
    lows.sort_by(f32::total_cmp);
    let every = lows.iter().find_map(|&low| {
        let top: Vec<_> = found.iter().copied().filter(|m| m.1 >= low).collect();
        lap(&top, s, n)
    });
    found.retain(|&(k, near)| every.map_or(near >= WEAK, |lap| off(k - s, lap) <= 2.0));
}

/// 始めから `k` フレーム目と、いちばん近い周の戻りとの差。
fn off(k: usize, lap: f64) -> f64 {
    let laps = k as f64 / lap;
    (laps - laps.round()).abs() * lap
}

/// 始め `s` の 3 枚と全フレームの差を、`part` の中だけで比べた物。
struct Look<'a> {
    gray: &'a Gray,
    seq: &'a [usize],
    s: usize,
    part: Part,
    /// `rows[k][j]`: k と s + j の差。
    rows: Vec<[f64; RUN]>,
    /// 3 枚の差の平均。3 枚そろう k だけ。
    es: Vec<f64>,
    floor: f64,
}

impl<'a> Look<'a> {
    fn new(gray: &'a Gray, seq: &'a [usize], s: usize, part: Part) -> Self {
        let n = seq.len();
        let rows: Vec<[f64; RUN]> = (0..n)
            .into_par_iter()
            .with_min_len(64)
            .map(|k| std::array::from_fn(|j| gray.diff(seq[k], seq[s + j], part)))
            .collect();
        let es = (0..=n - RUN)
            .map(|k| (0..RUN).map(|j| rows[k + j][j]).sum::<f64>() / RUN as f64)
            .collect();
        Look {
            gray,
            seq,
            s,
            part,
            rows,
            es,
            floor: match part {
                Part::Whole => (FLOOR / gray.area).clamp(FLOOR_SUM.0, FLOOR_SUM.1),
                Part::Tile(..) => TILE_FLOOR,
            },
        }
    }

    /// i と次のフレームの差。
    fn step(&self, i: usize) -> f64 {
        self.gray.diff(self.seq[i], self.seq[i + 1], self.part)
    }

    /// その近くの 1 コマの動き: 前後 `NEAR` 枚の中の、絵が変わった所の差の中央値。
    /// 同じ絵が続く所 (コマの少ない動画など) は数えない。1 回だけの切り替わりは動きとみなさない。
    fn motion(&self, i: usize) -> f64 {
        let steps = self.seq.len() - 1;
        let near = |from: usize, to: usize| {
            let mut v: Vec<f64> = (from..to.min(steps))
                .map(|i| self.step(i))
                .filter(|&d| d > self.floor)
                .collect();
            v.sort_by(f64::total_cmp);
            (v.len() > 1).then(|| v[v.len() / 2])
        };
        let from = i.saturating_sub(NEAR);
        // 端では片側しか見えず、10 fps の動画だと絵が 1 回しか変わらない。窓を内側へずらして見直す。
        let inner = from.min(steps.saturating_sub(2 * NEAR));
        near(from, i + NEAR)
            .or_else(|| near(inner, inner + 2 * NEAR))
            .unwrap_or(0.0)
    }

    /// 始めの後の差の中央値。半分より多くのフレームで始めと同じ所 (カーソルが通り過ぎるだけの所など) は `None`。
    fn busy(&self) -> Option<f64> {
        let mut v = self.es.get(self.s + 1..)?.to_vec();
        v.sort_by(f64::total_cmp);
        v.get(v.len() / 2).copied().filter(|&v| v > self.floor)
    }

    /// 始めの近くとは逆の向きに動いているか。
    fn reversed(&self, k: usize) -> bool {
        let (s, rows) = (self.s, &self.rows);
        let g = (1..RUN).map(|j| rows[s + j - 1][j]).sum::<f64>() / (RUN - 1) as f64;
        let go = |sign: isize| {
            (-2isize..=2)
                .filter_map(|t| {
                    (1..RUN)
                        .map(|j| {
                            let i = k.checked_add_signed(t + sign * j as isize)?;
                            rows.get(i).map(|r| r[j])
                        })
                        .sum::<Option<f64>>()
                })
                .fold(f64::INFINITY, f64::min)
        };
        go(1) - go(-1) > (BACK * g).max(self.floor)
    }

    /// 始めの絵に戻る k (`first` 以後) と近さ。
    fn returns(&self, first: usize) -> Vec<(usize, f32)> {
        let (s, es, floor) = (self.s, &self.es, self.floor);
        let last = es.len() - 1;
        let here = self.motion(s);
        // 周期がフレームの間に落ちると、谷の底の 2 枚に、1 フレームの動きが分かれて残る。その分を引いた差。
        let split = (s..(s + RUN).min(last + RUN - 1))
            .map(|i| self.step(i))
            .sum::<f64>()
            / RUN as f64;
        let between = |k: usize| {
            let side = es[k - 1].min(*es.get(k + 1).unwrap_or(&f64::INFINITY));
            ((es[k] + side - split) / 2.0).max(floor)
        };
        let mut out = Vec::new();
        // 谷の区間 `from..=to` を閉じる: 底と同じ近さの最初の所から、下り切った所。
        let mut close = |from: usize, to: usize, low: f64, peak: f64| {
            let tie = |k: usize| es[k].max(floor) <= low + TIE * peak;
            let Some(mut k) = (from..=to).find(|&k| tie(k)) else {
                return;
            };
            // 底が 0.5 秒より手前にある谷の、上り坂に入った所: 戻る位置ではない。
            if es[k - 1].max(floor) < es[k] - TIE * peak {
                return;
            }
            while k < to && es[k + 1] < es[k] {
                k += 1;
            }
            // 止まっている所は、始めと同じ向きに動き出す所まで進める。
            let Some(k) = (k..=to)
                .take_while(|&i| i == k || tie(i))
                .find(|&k| !self.reversed(k))
            else {
                return;
            };
            // 床より小さい差が続く所は、縮めた絵ではほぼ止まって見える。その中で、いちばん近い所。
            let still = || (k..=to).take_while(|&i| i == k || es[i] <= floor);
            let k = still()
                .min_by(|&a, &b| es[a].total_cmp(&es[b]))
                .unwrap_or(k);
            let limit = (STEP * here.min(self.motion(k))).max(CURSOR / self.gray.area);
            // 下りの途中で録画が終わった所は、底か分からない。
            if (k == last && es[k] < es[k - 1]) || es[k] > limit {
                return;
            }
            let near = (1.0 - es[k] / (ACCEPT * peak)).clamp(0.0, 1.0);
            out.push((k, near as f32));
        };
        let (mut peak, mut cand) = (0.0f64, None::<(usize, f64)>);
        for (k, e) in es.iter().enumerate().skip(s + 1) {
            let v = e.max(floor);
            match cand {
                None => {
                    peak = peak.max(v);
                    if k >= first
                        && (v <= ACCEPT * peak
                            || split <= FAST * peak && between(k) <= SPLIT * peak)
                    {
                        cand = Some((k, v));
                    }
                }
                Some((from, low)) if low <= RISE * v => {
                    close(from, k - 1, low, peak);
                    (peak, cand) = (v, None);
                }
                Some((from, low)) => cand = Some((from, low.min(v))),
            }
        }
        if let Some((from, low)) = cand {
            close(from, last, low, peak);
        }
        out
    }
}

/// 終わりの括弧の吸い付き: 帯の x から `tol` px 以内でいちばん近い印のフレーム。
pub(super) fn snap(
    marks: &[(usize, f32)],
    x: f32,
    tol: f32,
    x_of: impl Fn(usize) -> f32,
) -> Option<usize> {
    marks
        .iter()
        .map(|&(f, _)| (f, (x_of(f) - x).abs()))
        .filter(|&(_, d)| d <= tol)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(f, _)| f)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 幅 40 の 1 行の絵を `n` 枚 (30 fps)。`ink(i, c)` は i 枚目の升 c の濃さ、`area` は升 1 つの元の画素の数。
    fn strip(n: usize, area: f64, ink: impl Fn(usize, usize) -> f64) -> (Gray, Timeline) {
        let px = (0..n * 40).map(|v| ink(v / 40, v % 40) as u8).collect();
        let at = |i: usize| Duration::from_nanos(i as u64 * 33_333_334);
        let mut tl = Timeline::new((0..n).map(at).collect(), at(n));
        tl.loop_end = Some(n - 1);
        let gray = Gray {
            store: Arc::new(FrameStore::new(1, 1, 1)),
            gw: 40,
            cells: 40,
            area,
            px,
        };
        (gray, tl)
    }

    /// `p` に置いた幅 5 の塊の、升 c の濃さ。
    fn blob(p: f64, c: usize) -> f64 {
        (3.0 - (c as f64 - p).abs()).clamp(0.0, 1.0) * 200.0
    }

    /// 位置の列から、幅 5 の塊を置いた絵の列を作る。
    fn line(pos: &[f64]) -> (Gray, Timeline) {
        strip(pos.len(), 144.0, |i, c| blob(pos[i], c))
    }

    fn ends((gray, tl): &(Gray, Timeline)) -> Vec<usize> {
        marks(gray, tl).into_iter().map(|m| m.0).collect()
    }

    /// 周期 `2 * half` の往復で、1 フレームに `step` 動く。
    fn there_and_back(n: usize, half: usize, step: f64) -> Vec<f64> {
        (0..n)
            .map(|i| i % (2 * half))
            .map(|u| u.min(2 * half - u) as f64 * step + 4.0)
            .collect()
    }

    /// 終わりは、始めと同じ絵の 1 つ前 (同じ絵が 2 回続かない)。期待値は周期から手で出した。
    #[test]
    fn marks_known_periods() {
        // 周期 30 の一方向の動き: 3 周と次の周の頭。
        let laps: Vec<f64> = (0..95).map(|i| (i % 30) as f64 + 4.0).collect();
        // 20 フレーム目から 40 フレーム止まる、周期 70 の動き。
        let hold: Vec<f64> = (0..210)
            .map(|i| i % 70)
            .map(|u| if u < 55 { u.min(15) } else { u - 40 } as f64 + 4.0)
            .collect();
        // 周期 10 (0.33 秒)。
        let fast: Vec<f64> = (0..60).map(|i| (i % 10) as f64 * 3.0 + 4.0).collect();
        let away: Vec<f64> = (0..90).map(|i| i as f64 * 0.35 + 3.0).collect();
        for (name, pos, start, want) in [
            ("3 周", laps.clone(), 0, vec![29, 59, 89]),
            ("3 周、始め 7", laps, 7, vec![36, 66]),
            ("往復", there_and_back(180, 30, 1.0), 10, vec![69, 129]),
            // 差の小ささだけでは逆向きを落とせない速さ。
            (
                "ゆっくりの往復",
                there_and_back(360, 60, 0.5),
                30,
                vec![149, 269],
            ),
            ("途中で止まる", hold, 20, vec![84, 154]),
            ("動かない", vec![9.0; 90], 3, vec![]),
            ("戻らない", away, 3, vec![]),
            ("0.5 秒未満", fast, 2, vec![21, 31, 41, 51]),
            ("3 フレーム", vec![4.0, 9.0, 4.0], 0, vec![]),
        ] {
            let mut x = line(&pos);
            x.1.trim.0 = start;
            assert_eq!(ends(&x), want, "{name}");
        }
    }

    /// 始めの絵へ大まかにしか戻らないループにも印を出す。周期は 30 枚。
    /// 半端な周期の行だけ、始め 5・周期 16.5 枚 (戻る所は 21.5・38・54.5 枚目)。
    #[test]
    fn marks_loops_that_return_only_roughly() {
        let turn = |i: usize, lap: f64| (i as f64 / lap).fract();
        // 4K の中の小さい輪を 1 周だけ: 升 2 つの濃さが少し変わる。
        let tiny = strip(40, 576.0, |i, c| match c {
            20 => 60.0 + 20.0 * turn(i, 30.0),
            21 => 80.0 - 20.0 * turn(i, 30.0),
            _ => 60.0,
        });
        // 10 fps の動画: 同じ絵が 3 枚ずつ続き、1 周おきにすこし違う所へ戻る。
        let held = strip(95, 1_440.0, |i, c| {
            let shift = (i / 30 % 2) as f64 * 0.4;
            blob((i / 3 % 10) as f64 * 3.0 + 4.0 + shift, c)
        });
        // 速い動き: 1 周目と 3 周目の戻りは、2 枚の間に落ちる。
        let mut split = strip(60, 144.0, |i, c| blob(turn(i, 16.5) * 36.0 + 2.0, c));
        split.1.trim.0 = 5;
        // カーソルが戻らずに動き続ける。左の小さい動きは、その差に隠れる。
        let cursor = |i: usize, c| 0.4 * blob(24.0 + 11.0 * (i as f64 * 0.047).sin(), c);
        let hidden = strip(95, 144.0, |i, c| match c {
            0..8 => 60.0 + 30.0 * turn(i, 30.0),
            _ => cursor(i, c),
        });
        // 戻らない速い文字の送り: 1 コマの動きが、別の絵との差と同じくらい大きい。
        let mix = |v: usize| v.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let scroll = strip(80, 144.0, |i, c| {
            let row = mix(i + c / 3 + 39_000);
            60.0 + (mix(row ^ row >> 32) >> 62) as f64 * 30.0
        });
        // 周の途中 (18 枚目) で、始めとすこし違う所を同じ向きに通る。
        let path = |u: usize, miss: f64| match u {
            0..18 => 4.0 + u as f64 * 1.5,
            _ => 4.0 + miss + (u - 18) as f64 * 1.5,
        };
        let stray = strip(95, 144.0, |i, c| blob(path(i % 30, 0.5), c));
        // 1 度だけ始めの近くを通り、二度と戻らない。
        let once = strip(45, 144.0, |i, c| blob(path(i, 0.75), c));
        // ちらつきながら薄くなって消え、また現れる。薄い間の差は床より小さい。
        let fade = strip(70, 144.0, |i, c| {
            let u = (i % 30) as f64;
            let ink = match i % 30 {
                26 => 4.0,
                _ => (u * 2.0).min((30.0 - u) * 2.0).min(24.0),
            };
            60.0 + if c < 3 { ink } else { 0.0 }
        });
        for (name, x, want) in [
            ("小さい", tiny, vec![29]),
            ("同じ絵が続く", held, vec![29, 59, 89]),
            ("半端な周期", split, vec![21, 37, 53]),
            ("カーソルに隠れる", hidden, vec![29, 59, 89]),
            ("カーソルだけ", strip(95, 144.0, cursor), vec![]),
            ("速い送り", scroll, vec![]),
            ("途中で似る", stray, vec![29, 59, 89]),
            ("1 度だけ似る", once, vec![]),
            ("薄くなる", fade, vec![29, 59]),
        ] {
            assert_eq!(ends(&x), want, "{name}");
        }
    }

    /// 削除したフレームは飛ばして比べる。印は残るフレームにだけ付き、長さは再生する時間で測る。
    #[test]
    fn marks_skip_deleted_frames_and_stop_at_loop_end() {
        let laps: Vec<f64> = (0..95).map(|i| (i % 30) as f64 + 4.0).collect();
        // 1 周目の終わり 29 を消すと、その前の 28 が終わりになる。始めの 0 を消すと、1 が始めになる。
        let mut x = line(&laps);
        x.1.deleted.extend([0, 29]);
        assert_eq!(ends(&x), [30, 60, 90]);
        let mut x = line(&laps);
        x.1.deleted.insert(29);
        assert_eq!(ends(&x), [28, 59, 89]);
        // 1 周の中の 16 枚を消すと 14 枚 (0.47 秒) しか再生しない。
        let mut x = line(&laps);
        x.1.deleted.extend(8..24);
        assert_eq!(ends(&x), [59, 89]);
        // 覚えた終わりより後ろには出さない。終わりの括弧を手前へ動かしても減らない。
        let mut x = line(&laps);
        x.1.loop_end = Some(59);
        x.1.set_trim_end(29);
        assert_eq!(ends(&x), [29, 59]);
    }

    #[test]
    fn snap_takes_the_nearest_mark_within_tolerance() {
        let marks = [(10, 1.0), (14, 0.5), (40, 0.0)];
        let x_of = |f: usize| f as f32 * 2.0;
        for (x, want) in [
            (15.0, Some(10)),
            (14.9, None),
            (23.0, Some(10)),
            (25.0, Some(14)),
            (85.0, Some(40)),
            (85.1, None),
        ] {
            assert_eq!(snap(&marks, x, 5.0, x_of), want, "{x}");
        }
    }

    /// 変わった矩形にかかる升だけを書き直す。色は濃さ (29B + 150G + 77R) / 256 の平均。
    #[test]
    fn shrink_averages_touched_cells_only() {
        // 4 × 2 を 2 × 1 へ。左の升は白 2 画素と黒 2 画素、右の升は白 4 画素。
        let mut bgra = vec![255u8; 4 * 2 * 4];
        for (x, y) in [(0, 0), (1, 1)] {
            bgra[(y * 4 + x) * 4..][..4].fill(0);
        }
        let mut out = [7, 7];
        let r = Rect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        };
        shrink(&bgra, (4, 2), &mut out, (2, 1), r);
        assert_eq!(out, [127, 7]);
        assert_eq!(small((1920, 1080), 160), (160, 90));
        assert_eq!(small((100, 40), 160), (100, 40));
    }
}
