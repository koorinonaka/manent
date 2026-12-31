//! 「1 つ前との違い」の絵。描き方の正は docs/design.md「違いの絵」。寸法は画像の px。

use rayon::prelude::*;

use crate::capture::Image;
use crate::clip::visibly_differs;

/// 間に挟まる画素が縦横ともこの数以下の違う画素を 1 つにまとめる。
const JOIN: i32 = 16;
/// まとまりの外接矩形を外へ広げる幅。
const PAD: i32 = 4;
/// 枠の太さ (四角の外に描く)。
const LINE: i32 = 2;
/// 枠の色 (BGRA)。`danger` のライトの値 (明るい絵) とダークの値 (暗い絵)。
const LINE_LIGHT: [u8; 4] = [0x2F, 0x43, 0xC6, 255];
const LINE_DARK: [u8; 4] = [0x6B, 0x7A, 0xFF, 255];

/// 枠の内側の四角 (両端の画素を含む)。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Bounds {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Bounds {
    fn union(self, b: Bounds) -> Bounds {
        Bounds {
            x0: self.x0.min(b.x0),
            y0: self.y0.min(b.y0),
            x1: self.x1.max(b.x1),
            y1: self.y1.max(b.y1),
        }
    }

    /// 枠どうしが重なるか接する。
    fn frames_touch(self, b: Bounds) -> bool {
        let reach = LINE * 2 + 1;
        self.x0 <= b.x1 + reach
            && b.x0 <= self.x1 + reach
            && self.y0 <= b.y1 + reach
            && b.y0 <= self.y1 + reach
    }
}

/// 同じ大きさの `prev` と `now` の違いの絵 (土台は `now`)。違う画素が無ければ `None`。
pub fn picture(prev: &Image, now: &Image) -> Option<Image> {
    let boxes = boxes(&segments(prev, now), now.w as i32, now.h as i32);
    if boxes.is_empty() {
        return None;
    }
    let sum: u64 = now
        .bgra
        .par_chunks(now.w as usize * 4)
        .map(|row| row.chunks_exact(4).map(|p| luma(p) as u64).sum::<u64>())
        .sum();
    let light = sum >= 128_000 * now.w as u64 * now.h as u64;
    let (paper, line) = if light {
        (255, LINE_LIGHT)
    } else {
        (0, LINE_DARK)
    };
    let stride = now.w as usize * 4;
    let mut bgra = vec![0u8; now.bgra.len()];
    bgra.par_chunks_mut(stride)
        .zip(now.bgra.par_chunks(stride))
        .enumerate()
        .for_each(|(y, (out, src))| {
            let y = y as i32;
            for (o, p) in out.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                // L × 0.25 + 地 × 0.75 の四捨五入 (`luma` は 1000 倍)。
                let v = ((luma(p) + 3000 * paper + 2000) / 4000) as u8;
                o.copy_from_slice(&[v, v, v, 255]);
            }
            for b in boxes
                .iter()
                .filter(|b| (b.y0 - LINE..=b.y1 + LINE).contains(&y))
            {
                let at = |x: i32| x as usize * 4;
                for o in out[at(b.x0 - LINE)..at(b.x1 + LINE + 1)].chunks_exact_mut(4) {
                    o.copy_from_slice(&line);
                }
                if (b.y0..=b.y1).contains(&y) && b.x0 <= b.x1 {
                    let inner = at(b.x0)..at(b.x1 + 1);
                    out[inner.clone()].copy_from_slice(&src[inner]);
                }
            }
        });
    Some(Image {
        w: now.w,
        h: now.h,
        bgra,
    })
}

/// 明るさ L の 1000 倍 (BGRA)。
fn luma(p: &[u8]) -> u32 {
    299 * p[2] as u32 + 587 * p[1] as u32 + 114 * p[0] as u32
}

/// 行ごとの、違う画素の区間 (両端を含む。間が `JOIN` 以下の画素は同じ区間)。
fn segments(prev: &Image, now: &Image) -> Vec<Vec<(i32, i32)>> {
    let stride = now.w as usize * 4;
    prev.bgra
        .par_chunks(stride)
        .zip(now.bgra.par_chunks(stride))
        .map(|(a, b)| {
            let mut row: Vec<(i32, i32)> = Vec::new();
            for (x, (p, q)) in a.chunks_exact(4).zip(b.chunks_exact(4)).enumerate() {
                if !visibly_differs(p, q) {
                    continue;
                }
                let x = x as i32;
                match row.last_mut() {
                    Some(last) if x - last.1 <= JOIN + 1 => last.1 = x,
                    _ => row.push((x, x)),
                }
            }
            row
        })
        .collect()
}

/// 区間をまとまりにし、枠の内側の四角にする (枠は `w` × `h` の内側に収まる)。
/// 上下左右に `JOIN` / 2 太らせた区間は長方形なので、上下左右でつながるかを行の差と x の間だけで決められる。
fn boxes(rows: &[Vec<(i32, i32)>], w: i32, h: i32) -> Vec<Bounds> {
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    // 行の最初の区間の通し番号。
    let mut first = Vec::with_capacity(rows.len());
    let mut n = 0;
    for row in rows {
        first.push(n);
        n += row.len();
    }
    let mut parent: Vec<usize> = (0..n).collect();
    for (y, row) in rows.iter().enumerate() {
        for back in 1..=(JOIN as usize + 1).min(y) {
            let above = &rows[y - back];
            // 角だけで接する物は、つながっていない。
            let reach = if back as i32 <= JOIN { JOIN + 1 } else { JOIN };
            let (mut i, mut j) = (0, 0);
            while i < row.len() && j < above.len() {
                let (a, b) = (row[i], above[j]);
                if a.0 - b.1 <= reach && b.0 - a.1 <= reach {
                    let (p, q) = (
                        root(&mut parent, first[y] + i),
                        root(&mut parent, first[y - back] + j),
                    );
                    parent[p.max(q)] = p.min(q);
                }
                if a.1 < b.1 {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        }
    }
    let mut groups: Vec<Option<Bounds>> = vec![None; n];
    for (y, row) in rows.iter().enumerate() {
        for (i, &(x0, x1)) in row.iter().enumerate() {
            let y = y as i32;
            let b = Bounds {
                x0,
                y0: y,
                x1,
                y1: y,
            };
            let g = &mut groups[root(&mut parent, first[y as usize] + i)];
            *g = Some(g.map_or(b, |g| g.union(b)));
        }
    }
    let mut out: Vec<Bounds> = groups
        .into_iter()
        .flatten()
        .map(|b| Bounds {
            x0: b.x0 - PAD,
            y0: b.y0 - PAD,
            x1: b.x1 + PAD,
            y1: b.y1 + PAD,
        })
        .collect();
    // 枠が重なるか接する四角を 1 つにする。大きくなった四角がほかに届くことがあるので、減らなくなるまで回す。
    loop {
        let before = out.len();
        out.sort_unstable_by_key(|b| (b.y0, b.x0));
        let mut i = 0;
        while i < out.len() {
            let mut j = i + 1;
            while j < out.len() && out[j].y0 <= out[i].y1 + LINE * 2 + 1 {
                if out[i].frames_touch(out[j]) {
                    out[i] = out[i].union(out.remove(j));
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
        if out.len() == before {
            break;
        }
    }
    for b in &mut out {
        b.x0 = b.x0.max(LINE);
        b.y0 = b.y0.max(LINE);
        b.x1 = b.x1.min(w - 1 - LINE);
        b.y1 = b.y1.min(h - 1 - LINE);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 灰色 `v` の `w` × `h` の絵に、`dots` の画素だけ `d` を足す。
    fn grey(w: u32, h: u32, v: u8, dots: &[(u32, u32)], d: u8) -> Image {
        let mut bgra = [v, v, v, 255].repeat((w * h) as usize);
        for &(x, y) in dots {
            bgra[((y * w + x) * 4) as usize] += d;
        }
        Image { w, h, bgra }
    }

    fn found(w: u32, h: u32, dots: &[(u32, u32)]) -> Vec<(i32, i32, i32, i32)> {
        let rows = segments(&grey(w, h, 100, &[], 0), &grey(w, h, 100, dots, 25));
        boxes(&rows, w as i32, h as i32)
            .iter()
            .map(|b| (b.x0, b.y0, b.x1, b.y1))
            .collect()
    }

    #[test]
    fn a_channel_must_differ_by_more_than_24() {
        let base = grey(40, 40, 100, &[], 0);
        let differs = |d| picture(&base, &grey(40, 40, 100, &[(20, 20)], d)).is_some();
        assert!(!differs(24));
        assert!(differs(25));
    }

    /// 違う画素 → 枠の内側の四角 (手で計算した、外接矩形 + 4)。
    #[test]
    fn nearby_pixels_share_a_box() {
        // 上の行を x 50〜100、右の列を y 10〜60 で囲む、間 10 の点の列 (鉤の形)。
        let hook: Vec<(u32, u32)> = (0..=5)
            .map(|i| (50 + i * 10, 10))
            .chain((1..=5).map(|i| (100, 10 + i * 10)))
            .collect();
        let with = |p| [hook.clone(), vec![p]].concat();
        for (dots, want) in [
            // 同じ行: 間の画素が 16 個なら 1 つ、17 個なら 2 つ。
            (vec![(50, 30), (67, 30)], vec![(46, 26, 71, 34)]),
            (
                vec![(50, 30), (68, 30)],
                vec![(46, 26, 54, 34), (64, 26, 72, 34)],
            ),
            // 同じ列も同じ。
            (vec![(50, 30), (50, 47)], vec![(46, 26, 54, 51)]),
            (
                vec![(50, 30), (50, 48)],
                vec![(46, 26, 54, 34), (46, 44, 54, 52)],
            ),
            // 斜め: 太らせた四角の辺が接すればつながり、角だけならつながらない。
            (vec![(50, 30), (67, 46)], vec![(46, 26, 71, 50)]),
            (vec![(67, 30), (50, 46)], vec![(46, 26, 71, 50)]),
            (
                vec![(50, 30), (67, 47)],
                vec![(46, 26, 54, 34), (63, 43, 71, 51)],
            ),
            // つながらなくても、枠が重なる四角は 1 つにする (鉤の外接矩形の中の点)。外の離れた点は別。
            (with((60, 50)), vec![(46, 6, 104, 64)]),
            (with((60, 90)), vec![(46, 6, 104, 64), (56, 86, 64, 94)]),
            // 絵の端: 枠 2 が内側に収まる。
            (vec![(0, 0)], vec![(2, 2, 4, 4)]),
            (vec![(199, 119)], vec![(195, 115, 197, 117)]),
        ] {
            assert_eq!(found(200, 120, &dots), want, "{dots:?}");
        }
    }

    /// 枠 2 px の外は薄め、中は土台のまま。明るい絵は白へ、暗い絵は黒へ薄める。
    #[test]
    fn outside_fades_and_frame_is_two_px() {
        // 200 × 0.25 + 255 × 0.75 = 241.25、40 × 0.25 = 10。
        for (v, faded, line) in [
            (200, 241, [0x2F, 0x43, 0xC6, 255]),
            (40, 10, [0x6B, 0x7A, 0xFF, 255]),
        ] {
            let out = picture(&grey(60, 40, v, &[], 0), &grey(60, 40, v, &[(20, 20)], 25)).unwrap();
            let at = |x: usize, y: usize| &out.bgra[(y * 60 + x) * 4..][..4];
            for (x, y, want) in [
                (13, 20, [faded, faded, faded, 255]),
                (14, 20, line),
                (15, 20, line),
                (16, 20, [v, v, v, 255]),
                (20, 20, [v + 25, v, v, 255]),
                (24, 24, [v, v, v, 255]),
                (25, 25, line),
                (26, 26, line),
                (27, 26, [faded, faded, faded, 255]),
                (20, 13, [faded, faded, faded, 255]),
                (20, 14, line),
            ] {
                assert_eq!(at(x, y), want, "{v} ({x}, {y})");
            }
        }
        // 端の画素と、枠より小さい絵でも、絵からはみ出さない。
        for (w, h) in [(60, 40), (3, 3), (1, 1)] {
            let out = picture(&grey(w, h, 200, &[], 0), &grey(w, h, 200, &[(0, 0)], 25)).unwrap();
            assert_eq!(out.bgra[..4], [0x2F, 0x43, 0xC6, 255], "{w}x{h}");
        }
    }
}
