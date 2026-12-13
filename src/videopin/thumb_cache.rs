use std::collections::HashMap;

use crate::spool::Thumbs;
use crate::ui::widgets::timeline::{Kind, StripItem};

/// ピンのトレイ専用。描画面・サイズ・spool が同じ間だけ位置をキーにできる。
pub(super) struct ThumbCache<T> {
    /// 値の bool は retain_nearby の走査中だけ使う印。通常時は false。
    images: HashMap<u64, (T, bool)>,
}

impl<T: Clone> ThumbCache<T> {
    pub(super) fn new() -> Self {
        Self {
            images: HashMap::new(),
        }
    }

    /// 可視幅とその左右各 1 幅にある画素だけ残す。隣の画面への短い往復は読み直さない。
    /// 隣接する範囲を先読みせず、実際に描くときに初めて spool を読む。
    pub(super) fn retain_nearby(
        &mut self,
        items: &[StripItem],
        thumbs: &Thumbs,
        scroll: i32,
        width: i32,
    ) {
        let width = width.max(0);
        let left = scroll.saturating_sub(width);
        let right = scroll.saturating_add(width.saturating_mul(2));
        let start = items.partition_point(|item| item.x.saturating_add(item.w) <= left);
        let end = items.partition_point(|item| item.x < right);
        for item in &items[start..end] {
            if let Kind::Thumb(i) = item.kind
                && let Some(offset) = thumbs.offset(i)
                && let Some((_, keep)) = self.images.get_mut(&offset)
            {
                *keep = true;
            }
        }
        self.images.retain(|_, (_, keep)| std::mem::take(keep));
    }

    pub(super) fn get(
        &mut self,
        thumbs: &Thumbs,
        i: usize,
        load: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Option<T> {
        use std::collections::hash_map::Entry;
        let image = match self.images.entry(thumbs.offset(i)?) {
            Entry::Occupied(entry) => &entry.into_mut().0,
            Entry::Vacant(entry) => &entry.insert((load(&thumbs.get(i)?)?, false)).0,
        };
        Some(image.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spool::Spool;

    fn strip(n: usize) -> Vec<StripItem> {
        (0..n)
            .map(|i| StripItem {
                kind: Kind::Thumb(i),
                x: (i * 60) as i32,
                w: 56,
            })
            .collect()
    }

    #[test]
    fn retains_adjacent_images_and_reuses_offsets_after_edit() {
        let mut thumbs = Thumbs::new(Spool::new(), (1, 1));
        for i in 0..12 {
            thumbs.push(&[i; 4]);
        }
        let items = strip(thumbs.len());
        let mut cache = ThumbCache::new();
        let mut reads = 0;
        let mut load = |pixels: &[u8]| {
            reads += 1;
            Some(pixels[0])
        };
        // 幅は 2 枚。2 枚ずつ進めて戻ると、直前の画面までは再生成しない。
        for page in [0, 1, 2, 1] {
            cache.retain_nearby(&items, &thumbs, (page * 120) as i32, 120);
            for i in page * 2..page * 2 + 2 {
                assert_eq!(cache.get(&thumbs, i, &mut load), Some(i as u8));
            }
        }
        assert_eq!(reads, 6);
        assert_eq!(cache.images.len(), 4);

        // 表示済みの 3 番を先頭に 2 枚挿入。フレーム番号が変わっても同じ位置は同じ画像。
        let pasted = thumbs.spliced(0, &thumbs.pick(&[3, 3]));
        let layout = strip(pasted.len());
        cache.retain_nearby(&layout, &pasted, 0, 120);
        for i in 0..2 {
            assert_eq!(cache.get(&pasted, i, |_| panic!("cached")), Some(3));
        }
        cache.retain_nearby(&items, &thumbs, 0, 120);
        assert_eq!(cache.get(&thumbs, 0, |_| None), None);
        assert_eq!(cache.get(&thumbs, 0, |pixels| Some(pixels[0])), Some(0));
        assert_eq!(
            cache.get(&thumbs, thumbs.len(), |_| panic!("no frame")),
            None
        );
    }

    /// 実際の spool から読み、GPU bitmap の代わりに先頭 4 バイトの識別値を持つ。
    /// release で保持・読込／生成回数と CPU 側の時間を比較する。描画時間は実機で別に測る。
    #[test]
    #[ignore = "release 計測用"]
    fn scroll_cache_ab() {
        use std::time::Instant;
        const COUNT: usize = 4096;
        const PAGE: usize = 16;
        let items = strip(COUNT);
        for repeated in [false, true] {
            let mut thumbs = Thumbs::new(Spool::new(), (56, 32));
            let mut pixels = vec![0; 56 * 32 * 4];
            for i in 0..COUNT {
                if repeated && i != 0 {
                    thumbs.push_repeat();
                } else {
                    pixels[..4].copy_from_slice(&(i as u32).to_le_bytes());
                    thumbs.push(&pixels);
                }
            }
            let all: Vec<usize> = (0..COUNT / PAGE).chain((0..COUNT / PAGE).rev()).collect();
            let near = [16, 17, 16, 17].repeat(16);
            for (short, pages) in [(false, all.as_slice()), (true, near.as_slice())] {
                for run in 0..3 {
                    for bounded in [run % 2 != 0, run % 2 == 0] {
                        let mut cache = ThumbCache::new();
                        let mut legacy = vec![None; COUNT];
                        let (mut reads, mut peak) = (0, 0);
                        let mut elapsed = Vec::new();
                        for &page in pages {
                            let start = Instant::now();
                            let first = page * PAGE;
                            if bounded {
                                cache.retain_nearby(
                                    &items,
                                    &thumbs,
                                    (first * 60) as i32,
                                    (PAGE * 60) as i32,
                                );
                            }
                            for (j, slot) in legacy[first..first + PAGE].iter_mut().enumerate() {
                                let i = first + j;
                                let mut load = |pixels: &[u8]| {
                                    reads += 1;
                                    Some(u32::from_le_bytes(pixels[..4].try_into().unwrap()))
                                };
                                let id = if bounded {
                                    cache.get(&thumbs, i, load).unwrap()
                                } else {
                                    *slot.get_or_insert_with(|| {
                                        load(&thumbs.get(i).unwrap()).unwrap()
                                    })
                                };
                                assert_eq!(id, if repeated { 0 } else { i as u32 });
                            }
                            elapsed.push(start.elapsed().as_nanos());
                            peak = peak.max(if bounded { cache.images.len() } else { reads });
                        }
                        if bounded {
                            assert!(peak <= PAGE * 3);
                            if repeated {
                                assert_eq!(reads, 1);
                            } else if short {
                                assert_eq!(reads, PAGE * 2);
                            }
                        }
                        elapsed.sort_unstable();
                        eprintln!(
                            "repeat={repeated} short={short} run={run} bounded={bounded} peak={peak} reads={reads} cpu_p95_ns={}",
                            elapsed[(elapsed.len() * 95).div_ceil(100) - 1]
                        );
                    }
                }
            }
        }
    }
}
