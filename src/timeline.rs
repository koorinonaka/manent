//! 動画ピンのタイムラインの状態 (今のフレーム・範囲選択・トリム・削除) と、そこから作る `GifOptions`。
//! 添字は 0 始まり、範囲は両端を含む。画面に出す番号は 1 始まり (DS: 180–240 = 61 フレーム)。

use std::collections::BTreeSet;
use std::time::Duration;

use crate::clip::GifOptions;

pub struct Timeline {
    /// 各フレームの録画開始からの時刻。
    pub ts: Vec<Duration>,
    pub cur: usize,
    /// Shift+クリックの起点。
    anchor: Option<usize>,
    pub sel: Option<(usize, usize)>,
    pub trim: (usize, usize),
    pub deleted: BTreeSet<usize>,
    /// ループの印を探す範囲の終わり (トグルがオンの間だけ)。オンにした時のトリムの終わりを覚え、トリムの終わりより手前にはしない。
    pub loop_end: Option<usize>,
    /// 録画を止めた時刻。最後のフレームはここまで出す。
    pub end: Duration,
    /// 削除と貼り付けの前後の状態。元に戻す・やり直すで行き来する。
    undo: Vec<Snap>,
    redo: Vec<Snap>,
}

struct Snap {
    deleted: BTreeSet<usize>,
    cur: usize,
    sel: Option<(usize, usize)>,
    anchor: Option<usize>,
    /// 貼り付けの手は並びも変えるので (時刻, 止めた時刻, トリム, 印の範囲の終わり) も持つ。
    frames: Option<Frames>,
}

type Frames = (Vec<Duration>, Duration, (usize, usize), Option<usize>);

impl Timeline {
    pub fn new(ts: Vec<Duration>, end: Duration) -> Self {
        assert!(!ts.is_empty(), "フレームの無い録画はピンにしない");
        let last = ts.len() - 1;
        Self {
            ts,
            cur: 0,
            anchor: None,
            sel: None,
            trim: (0, last),
            deleted: BTreeSet::new(),
            loop_end: None,
            end,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.ts.len()
    }

    pub fn kept(&self, i: usize) -> bool {
        !self.deleted.contains(&i)
    }

    /// 注釈の区間 (保存したフレームの添字、両端を含む範囲の並び) の実効の区間: 削除されておらず
    /// トリムの中のフレーム。空なら、その注釈は消えたものとして扱う。区間の数値は詰めない。
    pub fn effective<'a>(
        &'a self,
        ranges: &'a [(usize, usize)],
    ) -> impl Iterator<Item = usize> + 'a {
        let last = self.len() - 1;
        ranges
            .iter()
            .flat_map(move |&(a, b)| a..=b.min(last))
            .filter(|&j| self.kept(j) && self.in_trim(j))
    }

    /// `i` か、その後ろ (無ければ前) で最も近い削除されていないフレーム。
    fn nearest_kept(&self, i: usize) -> usize {
        let i = i.min(self.len() - 1);
        (i..self.len())
            .find(|&j| self.kept(j))
            .or_else(|| (0..i).rev().find(|&j| self.kept(j)))
            .unwrap_or(i)
    }

    /// クリック: その位置へ。範囲は外す。
    pub fn seek(&mut self, i: usize) {
        self.cur = self.nearest_kept(i);
        self.sel = None;
        self.anchor = None;
    }

    /// 帯のクリック: その 1 枚を選ぶ (1 枚だけ囲んだ矩形と同じ状態)。
    pub fn pick(&mut self, i: usize) {
        self.seek(i);
        self.sel = Some((self.cur, self.cur));
        self.anchor = Some(self.cur);
    }

    /// Shift+クリック: 起点 (最初の Shift+クリックの前の今のフレーム) から `i` までを選ぶ。
    pub fn select_to(&mut self, i: usize) {
        let i = i.min(self.len() - 1);
        let a = *self.anchor.get_or_insert(self.cur);
        self.sel = Some((a.min(i), a.max(i)));
        self.cur = self.nearest_kept(i);
    }

    /// 注釈の区間の Shift+クリック: 区間 `(a, b)` の `i` に近い方の端を `i` へ動かす (外なら広げ、内なら縮める。
    /// 等しい距離なら始点)。もう一方の端を起点に残す。
    pub fn extend_span(&mut self, (a, b): (usize, usize), i: usize) {
        let i = i.min(self.len() - 1);
        let (lo, hi) = if i < a || (i <= b && i - a <= b - i) {
            (i, b)
        } else {
            (a, i)
        };
        self.sel = Some((lo, hi));
        self.anchor = Some(if lo == i { hi } else { lo });
        self.cur = self.nearest_kept(i);
    }

    /// ← → : 削除されていない隣のフレームへ。範囲は外さない。1 枚だけ選んでいれば選択も一緒に動く。
    pub fn step(&mut self, forward: bool) {
        self.step_to(forward, |_| true);
    }

    /// Shift+← → : `stop(j)` が真の、削除されていない次のフレームへ (差の無いフレームを飛ばす)。無ければ動かない。
    pub fn step_to(&mut self, forward: bool, stop: impl Fn(usize) -> bool) {
        let ok = |j: &usize| self.kept(*j) && stop(*j);
        let next = if forward {
            (self.cur + 1..self.len()).find(ok)
        } else {
            (0..self.cur).rev().find(ok)
        };
        if let Some(j) = next {
            if self.sel == Some((self.cur, self.cur)) {
                self.sel = Some((j, j));
                self.anchor = Some(j);
            }
            self.cur = j;
        }
    }

    /// 範囲 (無ければ今のフレーム) を削除する。トリムの中が空になる削除はしない。
    /// 今のフレームは削除した区間の後ろの最初の残るフレーム (無ければ前) へ移す。
    pub fn delete(&mut self) -> bool {
        let (a, b) = self.sel.unwrap_or((self.cur, self.cur));
        let left = (self.trim.0..=self.trim.1).filter(|&j| self.kept(j) && (j < a || j > b));
        if left.count() == 0 {
            return false;
        }
        let snap = self.snap();
        self.undo.push(snap);
        self.redo.clear();
        self.deleted.extend(a..=b);
        self.cur = self.nearest_kept(b + 1);
        if !self.kept(self.cur) || self.cur < a {
            self.cur = (0..a).rev().find(|&j| self.kept(j)).unwrap_or(self.cur);
        }
        self.sel = None;
        self.anchor = None;
        true
    }

    fn snap(&self) -> Snap {
        Snap {
            deleted: self.deleted.clone(),
            cur: self.cur,
            sel: self.sel,
            anchor: self.anchor,
            frames: None,
        }
    }

    /// 貼り付け: `at` の前に、自分の時間が `durs` のフレームを挟む。後ろの添字と時刻をずらし、挟んだ分を選ぶ。
    /// `at` がトリムの始めならトリムの中に入れる。保存したフレームの並び替えは呼び手 (`FrameStore::splice`)。
    #[cfg(test)]
    pub fn insert(&mut self, at: usize, durs: &[Duration]) {
        self.try_insert(at, durs, |_| Ok(())).unwrap();
    }

    /// 画像の準備が成功した後だけタイムラインと履歴を確定する。
    pub fn try_insert<T>(
        &mut self,
        at: usize,
        durs: &[Duration],
        prepare: impl FnOnce(&[Duration]) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let k = durs.len();
        if k == 0 {
            return prepare(&self.ts);
        }
        let t0 = self.ts.get(at).copied().unwrap_or(self.end);
        let total: Duration = durs.iter().sum();
        let mut ts = self.ts[..at].to_vec();
        ts.extend(durs.iter().scan(t0, |t, &d| {
            let now = *t;
            *t += d;
            Some(now)
        }));
        ts.extend(self.ts[at..].iter().map(|&t| t + total));
        let prepared = prepare(&ts)?;
        let mut snap = self.snap();
        snap.frames = Some((
            std::mem::replace(&mut self.ts, ts),
            self.end,
            self.trim,
            self.loop_end,
        ));
        self.undo.push(snap);
        self.redo.clear();
        self.end += total;
        let shift = |i: usize| if i >= at { i + k } else { i };
        self.deleted = self.deleted.iter().map(|&i| shift(i)).collect();
        if self.trim.0 > at {
            self.trim.0 += k;
        }
        if self.trim.1 + 1 >= at {
            self.trim.1 += k;
        }
        self.loop_end = self.loop_end.map(|e| if e + 1 >= at { e + k } else { e });
        self.sel = Some((at, at + k - 1));
        self.anchor = Some(at);
        self.cur = at;
        Ok(prepared)
    }

    /// 削除を元に戻す (`redo` なら やり直す)。戻す物が無ければ false。
    pub fn undo_redo(&mut self, redo: bool) -> bool {
        let Some(to) = (if redo {
            self.redo.pop()
        } else {
            self.undo.pop()
        }) else {
            return false;
        };
        let mut now = self.snap();
        if to.frames.is_some() {
            now.frames = Some((self.ts.clone(), self.end, self.trim, self.loop_end));
        }
        if redo {
            self.undo.push(now);
        } else {
            self.redo.push(now);
        }
        self.deleted = to.deleted;
        self.cur = to.cur;
        self.sel = to.sel;
        self.anchor = to.anchor;
        if let Some((ts, end, trim, loop_end)) = to.frames {
            (self.ts, self.end, self.trim) = (ts, end, trim);
            // オンかオフかは今のまま。貼り付けの後でオンにしていれば、戻したトリムの終わりから。
            self.loop_end = self.loop_end.map(|_| loop_end.unwrap_or(trim.1));
        }
        // トリムは履歴に積まないので、戻した削除がトリムの中を空にすることがある。残るフレームまで広げる。
        if !(self.trim.0..=self.trim.1).any(|j| self.kept(j)) {
            if let Some(j) = (self.trim.1 + 1..self.len()).find(|&j| self.kept(j)) {
                self.trim.1 = j;
            } else if let Some(j) = (0..self.trim.0).rev().find(|&j| self.kept(j)) {
                self.trim.0 = j;
            }
        }
        self.loop_end_covers_trim();
        self.cur_into_trim();
        true
    }

    fn loop_end_covers_trim(&mut self) {
        self.loop_end = self.loop_end.map(|e| e.max(self.trim.1));
    }

    /// 今のフレームがトリムの外なら、トリムの中の近い端の残るフレームへ寄せる。
    fn cur_into_trim(&mut self) {
        let (a, b) = self.trim;
        let to = if self.cur < a {
            (a..=b).find(|&j| self.kept(j))
        } else if self.cur > b {
            (a..=b).rev().find(|&j| self.kept(j))
        } else {
            None
        };
        if let Some(j) = to {
            self.cur = j;
        }
    }

    /// トリムの始め。削除した位置なら後ろの残るフレームへ寄せる。トリムの中に無ければ変えない。
    pub fn set_trim_start(&mut self, i: usize) {
        if let Some(j) = (i.min(self.trim.1)..=self.trim.1).find(|&j| self.kept(j)) {
            self.trim.0 = j;
        }
        self.cur_into_trim();
    }

    /// トリムの終わり。削除した位置なら前の残るフレームへ寄せる。トリムの中に無ければ変えない。
    pub fn set_trim_end(&mut self, i: usize) {
        let i = i.clamp(self.trim.0, self.len() - 1);
        if let Some(j) = (self.trim.0..=i).rev().find(|&j| self.kept(j)) {
            self.trim.1 = j;
        }
        self.loop_end_covers_trim();
        self.cur_into_trim();
    }

    pub fn in_trim(&self, i: usize) -> bool {
        i >= self.trim.0 && i <= self.trim.1
    }

    /// 再生と MP4 書き出しで共有する、トリム・削除後の音声区間。
    pub fn audio_spans(&self) -> Vec<(Duration, Duration)> {
        crate::audio::kept_spans(
            &self.ts,
            self.trim.0..self.trim.1 + 1,
            self.end,
            &self.deleted,
        )
    }

    /// 書き出しの指定。`range` は終わりを含まない。倍率は等倍 (呼び手が `scale_pct` を替える)。
    pub fn options(&self, decimate_fps: Option<u32>) -> GifOptions {
        GifOptions {
            range: self.trim.0..self.trim.1 + 1,
            deleted: self
                .deleted
                .range(self.trim.0..=self.trim.1)
                .copied()
                .collect(),
            decimate_fps,
            end: self.end,
            scale_pct: 100,
            annots: Vec::new(),
        }
    }

    /// フレーム `b` の表示の終わり: 次のフレームの時刻。最後なら録画を止めた時刻 (`clip::encode_gif_within` と同じ)。
    fn end_of(&self, b: usize) -> Duration {
        if b + 1 < self.len() {
            self.ts[b + 1]
        } else {
            self.end
        }
    }

    /// フレーム `i` の自分の時間: 次のフレームの時刻まで (`clip::plan_frames` と同じ規則)。
    pub fn own(&self, i: usize) -> Duration {
        self.end_of(i).saturating_sub(self.ts[i])
    }

    /// `a..=b` の残るフレームの枚数と、その自分の時間の合計。削除したフレームの時間は詰める
    /// (書き出す GIF もその分短い)。
    fn span(&self, a: usize, b: usize) -> (usize, Duration) {
        (a..=b)
            .filter(|&j| self.kept(j))
            .fold((0, Duration::ZERO), |(n, d), j| (n + 1, d + self.own(j)))
    }

    /// 状態の文の枚数と時間: 範囲を選んでいれば範囲の、ほかは書き出す分。
    pub fn status(&self) -> (usize, Duration) {
        match self.sel {
            Some((a, b)) => self.span(a, b),
            None => self.export_span(),
        }
    }

    /// 書き出す分 (トリムの中の残るフレーム)。
    pub fn export_span(&self) -> (usize, Duration) {
        self.span(self.trim.0, self.trim.1)
    }

    /// `i` からトリムの終わりまで出す時間 (`i` 自身を含む)。ループしない再生の止め時。
    pub fn left_from(&self, i: usize) -> Duration {
        self.span(i, self.trim.1).1
    }

    /// トリムの中の最後の残るフレーム。
    pub fn last_play(&self) -> usize {
        (self.trim.0..=self.trim.1)
            .rev()
            .find(|&j| self.kept(j))
            .unwrap_or(self.trim.1)
    }

    /// 録画の全体の時間。
    pub fn total(&self) -> Duration {
        self.end_of(self.len() - 1).saturating_sub(self.ts[0])
    }

    /// 再生: 今のフレームの次に出す、トリムの中の残るフレーム。終わりまで来たらトリムの始めへ戻る。
    pub fn next_play(&self, i: usize) -> usize {
        (i + 1..=self.trim.1)
            .find(|&j| self.kept(j))
            .or_else(|| (self.trim.0..=self.trim.1).find(|&j| self.kept(j)))
            // トリムの中に残るフレームは delete・set_trim_*・undo_redo が守る。破れても落とさず今の所に留まる。
            .unwrap_or(i)
    }

    /// `i` を時間 `d` だけ進めた先のフレームと、そのフレームで使い残した時間 (次の刻みに足す)。
    /// 各フレームは自分の時間だけ出す。削除したフレームの時間は飛ばす (書き出す GIF と同じ)。
    pub fn advance(&self, mut i: usize, d: Duration) -> (usize, Duration, bool) {
        if !self.in_trim(i) || !self.kept(i) {
            return (self.next_play(self.trim.1), Duration::ZERO, true);
        }
        let mut left = d;
        loop {
            let next = self.next_play(i);
            let wraps = next <= i;
            let step = self.own(i);
            if step > left {
                return (i, left, false);
            }
            if wraps {
                // 一周した。トリムの始めで止める (1 刻みで 2 周はしない)。
                return (next, Duration::ZERO, true);
            }
            left -= step;
            i = next;
        }
    }
}

/// 時計の書き方 m:ss (切り上げ)。録画バーの残りと経過。
pub fn clock(d: Duration) -> String {
    let s = d.as_secs() + u64::from(d.subsec_nanos() > 0);
    format!("{}:{:02}", s / 60, s % 60)
}

/// 録画の経過 (秒未満は切り捨て): 1 時間未満は m:ss、以上は h:mm:ss。
pub fn clock_hms(d: Duration) -> String {
    let s = d.as_secs();
    if s < 3600 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    }
}

/// 帯の時間 m:ss.cc。
pub fn clock_cs(d: Duration) -> String {
    let cs = d.as_millis() / 10;
    format!("{}:{:02}.{:02}", cs / 6000, cs / 100 % 60, cs % 100)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    /// 30 fps ちょうど (33.333 ms 間隔) の n 枚。
    fn line(n: usize) -> Timeline {
        Timeline::new(
            (0..n)
                .map(|i| Duration::from_nanos(i as u64 * 33_333_333))
                .collect(),
            Duration::from_nanos(n as u64 * 33_333_333),
        )
    }

    /// 区間の Shift+クリックは近い方の端を動かす: 外は広げ、内は縮める。
    #[test]
    fn extend_span_moves_nearer_end() {
        let mut t = line(100);
        let run = |t: &mut Timeline, i| {
            t.extend_span((20, 40), i);
            t.sel
        };
        assert_eq!(run(&mut t, 10), Some((10, 40)));
        assert_eq!(run(&mut t, 60), Some((20, 60)));
        assert_eq!(run(&mut t, 25), Some((25, 40)));
        assert_eq!(run(&mut t, 35), Some((20, 35)));
        assert_eq!(t.cur, 35);
    }

    #[test]
    fn options_from_timeline() {
        let mut t = line(1800);
        // 初期: 全体を書き出す。
        let o = t.options(None);
        assert_eq!(o.range, 0..1800);
        assert!(o.deleted.is_empty());
        // DS の見本: トリム 91–1620 (1 始まり) = 添字 90..=1619、削除 180–240 (添字 179..=239)。
        t.set_trim_start(90);
        t.set_trim_end(1619);
        t.seek(179);
        t.select_to(239);
        assert_eq!(t.sel, Some((179, 239)));
        assert!(t.delete());
        let o = t.options(Some(15));
        assert_eq!(o.range, 90..1620);
        assert_eq!(o.deleted.len(), 61);
        assert_eq!(o.deleted.first(), Some(&179));
        assert_eq!(o.deleted.last(), Some(&239));
        assert_eq!(o.decimate_fps, Some(15));
        // トリムの外の削除は渡さない。
        t.seek(5);
        assert!(t.delete());
        assert_eq!(t.options(None).deleted.len(), 61);
    }

    /// 貼り付け: 後ろの削除・時刻・トリムがずれ、挟んだ分が選ばれ、総時間が延びる。undo で元に戻り、redo で再び挟む。
    #[test]
    fn insert_shifts_the_tail_and_undoes() {
        let mut t = line(10);
        t.deleted.insert(6);
        t.set_trim_start(2);
        t.set_trim_end(8);
        let before = (t.ts.clone(), t.end, t.trim, t.export_span());
        let d = [ms(40), ms(50)];
        // トリムの始めの前に挟むと、トリムの中に入る。
        t.insert(2, &d);
        assert_eq!(t.len(), 12);
        assert_eq!(t.ts[2], before.0[2]);
        assert_eq!((t.own(2), t.own(3)), (ms(40), ms(50)));
        assert_eq!(t.ts[4], before.0[2] + ms(90));
        assert_eq!(t.end, before.1 + ms(90));
        assert!(t.deleted.contains(&8) && !t.deleted.contains(&6));
        assert_eq!(t.trim, (2, 10));
        assert_eq!((t.cur, t.sel), (2, Some((2, 3))));
        assert_eq!(t.export_span(), (before.3.0 + 2, before.3.1 + ms(90)));
        assert!(t.undo_redo(false));
        assert_eq!((t.ts.clone(), t.end, t.trim, t.export_span()), before);
        assert!(t.deleted.contains(&6));
        assert!(t.undo_redo(true));
        assert_eq!((t.len(), t.trim), (12, (2, 10)));
        // 最後のフレームの後ろ (at = len) に挟むと、止めた時刻から続く。
        let end = t.end;
        t.insert(12, &[ms(10)]);
        assert_eq!((t.ts[12], t.end, t.trim.1), (end, end + ms(10), 10));
    }

    /// ループの印の範囲の終わりは、終わりの括弧を手前へ動かしても残り、後ろへ動かすと付いてくる。
    /// 貼り付けでは同じ絵を指したままずれ、元に戻すと戻る。オンかオフかは履歴で変わらない。
    #[test]
    fn loop_end_follows_trim_and_paste_history() {
        let mut t = line(20);
        t.set_trim_end(10);
        t.loop_end = Some(10);
        t.set_trim_end(4);
        assert_eq!(t.loop_end, Some(10));
        t.set_trim_end(12);
        assert_eq!(t.loop_end, Some(12));
        t.set_trim_end(4);
        // 覚えた終わりの前に 3 枚、後ろに 2 枚。
        t.insert(6, &[Duration::from_millis(33); 3]);
        assert_eq!((t.trim.1, t.loop_end), (4, Some(15)));
        t.insert(18, &[Duration::from_millis(33); 2]);
        assert_eq!(t.loop_end, Some(15));
        t.undo_redo(false);
        t.undo_redo(false);
        assert_eq!(t.loop_end, Some(12));
        // 貼り付けの後でオンにしたら、戻したトリムの終わりから。オフのままなら出ない。
        t.loop_end = None;
        t.undo_redo(true);
        assert_eq!(t.loop_end, None);
        t.loop_end = Some(21);
        t.undo_redo(false);
        assert_eq!(t.loop_end, Some(4));
    }

    #[test]
    fn undo_redo_deletion() {
        let mut t = line(10);
        t.pick(3);
        t.select_to(5);
        assert!(t.delete());
        assert!(t.undo_redo(false));
        assert!(t.deleted.is_empty());
        assert_eq!((t.cur, t.sel), (5, Some((3, 5))));
        assert!(!t.undo_redo(false));
        assert!(t.undo_redo(true));
        assert_eq!(t.deleted.len(), 3);
        // 新しい削除の後はやり直しが消える。
        t.undo_redo(false);
        t.pick(8);
        assert!(t.delete());
        assert!(!t.undo_redo(true));
        // 削除 → undo → トリムを削除した区間の中へ縮める → redo: トリムの中に残るフレームが無くならない。
        let mut t = line(30);
        t.seek(10);
        t.select_to(20);
        assert!(t.delete());
        assert!(t.undo_redo(false));
        t.set_trim_start(12);
        t.set_trim_end(18);
        assert!(t.undo_redo(true));
        assert!(t.export_span().0 > 0, "{:?}", t.trim);
        let i = t.next_play(t.cur);
        assert!(t.kept(i) && t.in_trim(i), "{i} {:?}", t.trim);
        assert!(t.kept(t.cur) && t.in_trim(t.cur), "{} {:?}", t.cur, t.trim);
    }

    #[test]
    fn deletion_undo_preserves_the_next_selection_and_delete() {
        for (start, end, next, expected) in [
            (7, Some(3), 2, (2, 7)),
            (3, Some(7), 8, (3, 8)),
            (7, None, 2, (2, 7)),
        ] {
            let run = |round_trip| {
                let mut t = line(10);
                if let Some(end) = end {
                    t.pick(start);
                    t.select_to(end);
                } else {
                    t.seek(start);
                }
                if round_trip {
                    assert!(t.delete());
                    assert!(t.undo_redo(false));
                    assert!(t.undo_redo(true));
                    assert!(t.undo_redo(false));
                }
                t.select_to(next);
                let selection = t.sel;
                assert!(t.delete());
                (selection, t.deleted)
            };
            assert_eq!(
                run(false),
                (Some(expected), (expected.0..=expected.1).collect())
            );
            assert_eq!(run(true), run(false));
        }
    }

    #[test]
    fn insertion_history_preserves_the_selection_anchor_in_both_directions() {
        let mut t = line(10);
        t.pick(7);
        t.select_to(3);
        t.insert(4, &[ms(20), ms(20)]);
        t.pick(9);
        t.select_to(5);
        assert!(t.undo_redo(false));
        assert_eq!(t.sel, Some((3, 7)));
        t.select_to(2);
        assert_eq!(t.sel, Some((2, 7)));

        assert!(t.undo_redo(true));
        assert_eq!(t.sel, Some((5, 9)));
        t.select_to(4);
        assert_eq!(t.sel, Some((4, 9)));

        assert!(t.undo_redo(false));
        assert_eq!(t.sel, Some((2, 7)));
        t.select_to(1);
        assert_eq!(t.sel, Some((1, 7)));
    }

    #[test]
    fn pick_matches_a_one_frame_marquee() {
        // 帯のクリックと、1 枚だけを囲んだ矩形 (押下で pick、動かして同じ 1 枚へ select_to) は同じ状態。
        let mut click = line(10);
        click.pick(4);
        let mut marquee = line(10);
        marquee.pick(4);
        marquee.select_to(4);
        assert_eq!((click.cur, click.sel), (marquee.cur, marquee.sel));
        assert_eq!(click.sel, Some((4, 4)));
        // 1 枚の選択は → で一緒に動く。
        click.step(true);
        assert_eq!((click.cur, click.sel), (5, Some((5, 5))));
    }

    #[test]
    fn delete_moves_the_current_frame() {
        let mut t = line(10);
        // 範囲 3..=5 を消すと、今のフレームは後ろの 6 へ。
        t.seek(3);
        t.select_to(5);
        assert!(t.delete());
        assert_eq!(t.cur, 6);
        assert_eq!(t.sel, None);
        // 末尾 8..=9 を消すと、後ろが無いので前の 7 へ。
        t.seek(8);
        t.select_to(9);
        assert!(t.delete());
        assert_eq!(t.cur, 7);
        // 削除した所へのシークは後ろの残るフレームへ寄せる。
        t.seek(4);
        assert_eq!(t.cur, 6);
        // ← は削除を飛ばす。
        t.step(false);
        assert_eq!(t.cur, 2);
        t.step(true);
        assert_eq!(t.cur, 6);
        // Shift+← →: 条件に合うフレームだけに止まる。削除 (3..=5) も飛ばし、無ければ動かない。
        t.seek(0);
        t.step_to(true, |j| j % 3 == 0);
        assert_eq!(t.cur, 6);
        t.step_to(false, |j| j == 4 || j == 1);
        assert_eq!(t.cur, 1);
        t.step_to(false, |j| j == 4);
        assert_eq!(t.cur, 1);
        // 範囲が無ければ今のフレームだけ消す。
        t.seek(6);
        assert!(t.delete());
        assert_eq!(t.cur, 7);
        // 全部が消える削除はしない。
        t.seek(0);
        t.select_to(9);
        assert!(!t.delete());
        assert_eq!(t.deleted.len(), 6);
    }

    #[test]
    fn status_counts_and_seconds() {
        let mut t = line(1800);
        // 通常: 全体 1800 フレーム · 60.00 秒。
        let (n, d) = t.status();
        assert_eq!(n, 1800);
        assert_eq!(format!("{:.2}", d.as_secs_f64()), "60.00");
        // 範囲選択 180–240 (1 始まり): 61 フレーム · 2.03 秒。
        t.seek(179);
        t.select_to(239);
        let (n, d) = t.status();
        assert_eq!(n, 61);
        assert_eq!(format!("{:.2}", d.as_secs_f64()), "2.03");
        // 削除とトリム: 91–1620 の 1530 枚から 61 枚を引いた 1469 枚。
        // 削除したフレームの時間は詰める: 1469 / 30 = 48.97 秒 (DS の VideoPin の見本と同じ)。
        assert!(t.delete());
        t.set_trim_start(90);
        t.set_trim_end(1619);
        let (n, d) = t.status();
        assert_eq!(n, 1469);
        assert_eq!(format!("{:.2}", d.as_secs_f64()), "48.97");
        assert_eq!(t.export_span().0, 1469);
    }

    #[test]
    fn same_frame_loop_restarts_audio_only_at_boundaries() {
        let t = Timeline::new(vec![Duration::ZERO], ms(1000));
        let mut carry = Duration::ZERO;
        for (elapsed, expected) in [(750, false), (250, true), (999, false), (1, true)] {
            let (frame, left, restart_audio) = t.advance(0, carry + ms(elapsed));
            assert_eq!(frame, 0);
            assert_eq!(restart_audio, expected);
            carry = left;
        }
    }

    #[test]
    fn playback_stays_in_trim() {
        let mut t = line(10);
        t.set_trim_start(2);
        t.set_trim_end(5);
        t.deleted.insert(4);
        assert_eq!(t.next_play(3), 5);
        assert_eq!(t.next_play(5), 2);
        // 削除した 4 の時間は飛ばす: 2 と 3 が 33.3 ms ずつ出て、5 は 66.7 ms から。
        assert_eq!(t.advance(2, ms(60)).0, 3);
        assert_eq!(t.advance(2, ms(70)).0, 5);
        // 5 は自分の時間 (33.3 ms) だけ出す: 99 ms 進めた残りは 32.3 ms 前後で、まだ 2 へ戻らない。
        let (i, left, restart_audio) = t.advance(2, ms(99));
        assert!(!restart_audio);
        assert_eq!(i, 5);
        assert!(left > ms(32) && left < ms(33), "{left:?}");
        // トリムの中を一周するのは 3 枚 × 33.3 ms = 100 ms。
        assert_eq!(t.advance(2, ms(101)), (2, Duration::ZERO, true));
        // トリムの外からはトリムの始めへ。
        assert_eq!(t.advance(8, ms(10)).0, 2);
        // ループしない再生: 3 から終わりまでは 3 と 5 (削除した 4 は数えない)、最後は 5。
        let d = t.left_from(3);
        assert!(d > ms(66) && d < ms(67), "{d:?}");
        assert_eq!(t.last_play(), 5);
    }

    #[test]
    fn still_tail_lasts_until_stop() {
        // 30 fps で 240 枚 (0.0〜7.97 s) のあと画面が止まり、10.0 s で録画を止めた。
        // 最後のフレーム (7.97 s) は止めた時刻まで出る: 全体 10.0 s、最後の 1 枚が 2.03 s。
        let ts: Vec<Duration> = (0..240)
            .map(|i| Duration::from_nanos(i as u64 * 33_333_333))
            .collect();
        let t = Timeline::new(ts.clone(), ms(10_000));
        let total = t.total();
        assert!(total.abs_diff(ms(10_000)) <= ms(34), "{total:?}");
        assert_eq!(t.export_span().1, total);
        // 止めた時刻に複製を足した旧い形の列でも 2 倍にならない (複製の自分の時間は 0)。
        let mut dup = ts;
        dup.push(ms(10_000));
        let total = Timeline::new(dup, ms(10_000)).total();
        assert!(total.abs_diff(ms(10_000)) <= ms(34), "{total:?}");
    }

    #[test]
    fn delete_never_empties_the_trim() {
        let mut t = line(10);
        t.set_trim_start(2);
        t.set_trim_end(5);
        t.seek(2);
        t.select_to(5);
        assert!(!t.delete());
        assert!(t.deleted.is_empty());
        // トリムの外に残るフレームがあっても、トリムの中の最後の 1 枚は消せない。
        t.seek(2);
        t.select_to(4);
        assert!(t.delete());
        t.seek(5);
        assert!(!t.delete());
        assert_eq!(t.export_span().0, 1);
    }

    #[test]
    fn trim_brackets_keep_a_frame_inside() {
        let mut t = line(10);
        t.set_trim_start(2);
        t.set_trim_end(5);
        t.deleted.extend(2..=4);
        // 終わりを削除した区間へ動かしても、中に残るフレームが無いので変えない。
        t.set_trim_end(3);
        assert_eq!(t.trim, (2, 5));
        // 始めを削除した位置へ動かすと、後ろの残るフレームへ寄せる。
        t.set_trim_start(3);
        assert_eq!(t.trim, (5, 5));
        // 広げた終わりが削除した位置なら、前の残るフレームへ寄せる。
        t.deleted.insert(8);
        t.set_trim_end(8);
        assert_eq!(t.trim, (5, 7));
        // 始めを削除した位置へ広げると、後ろの残るフレームへ寄せる。
        t.set_trim_start(2);
        assert_eq!(t.trim, (5, 7));
        t.set_trim_start(0);
        assert_eq!(t.trim, (0, 7));
        // 再生は削除したフレームに落ちない。
        let mut i = 0;
        for _ in 0..20 {
            i = t.next_play(i);
            assert!(t.kept(i) && t.in_trim(i), "{i}");
        }
        // 削除済みのトリムの終わりからも残るフレームへ。
        let mut t = line(10);
        t.set_trim_start(2);
        t.set_trim_end(5);
        t.deleted.insert(5);
        assert_eq!(t.next_play(5), 2);
        assert_eq!(t.advance(8, ms(10)).0, 2);
        // 括弧を今のフレームの向こうへ動かすと、今のフレームはトリムの近い端へ寄る。
        let mut t = line(10);
        t.seek(1);
        t.set_trim_start(4);
        assert_eq!(t.cur, 4);
        t.seek(9);
        t.set_trim_end(6);
        assert_eq!(t.cur, 6);
    }

    #[test]
    fn clocks() {
        assert_eq!(clock(ms(48_000)), "0:48");
        assert_eq!(clock(ms(47_100)), "0:48");
        assert_eq!(clock(ms(60_000)), "1:00");
        assert_eq!(clock_hms(ms(47_900)), "0:47");
        assert_eq!(clock_hms(ms(3_599_999)), "59:59");
        assert_eq!(clock_hms(ms(3_600_000)), "1:00:00");
        assert_eq!(clock_hms(ms(4_200_000)), "1:10:00");
        assert_eq!(clock_hms(ms(36_000_000)), "10:00:00");
        assert_eq!(clock_cs(ms(6_000)), "0:06.00");
        assert_eq!(clock_cs(ms(61_230)), "1:01.23");
    }

    #[test]
    fn effective_interval_skips_deleted_and_trim() {
        let mut t = line(30);
        let all: Vec<usize> = t.effective(&[(10, 20)]).collect();
        assert_eq!(all, (10..=20).collect::<Vec<_>>());
        // 区間の中の 12–13 を削除し、トリムを 0..=18 にすると、残るのは 10・11・14–18。
        t.seek(12);
        t.select_to(13);
        assert!(t.delete());
        t.set_trim_end(18);
        let got: Vec<usize> = t.effective(&[(10, 20)]).collect();
        assert_eq!(got, vec![10, 11, 14, 15, 16, 17, 18]);
        // 区間はフレーム数を超えても切り詰める。
        assert_eq!(t.effective(&[(25, 99)]).count(), 0);
        t.set_trim_end(29);
        assert_eq!(t.effective(&[(25, 99)]).count(), 5);
    }

    #[test]
    fn annotation_vanishes_when_interval_has_no_kept_frame_and_returns_on_undo() {
        let mut t = line(30);
        // 区間内のフレームを全部削除すると消え、削除の undo で戻る。
        t.seek(10);
        t.select_to(20);
        assert!(t.delete());
        assert_eq!(t.effective(&[(10, 20)]).count(), 0);
        assert!(t.undo_redo(false));
        assert_eq!(t.effective(&[(10, 20)]).count(), 11);
        // トリムを区間の外へ縮めると消え、トリムを戻すと戻る。
        t.set_trim_end(5);
        assert_eq!(t.effective(&[(10, 20)]).count(), 0);
        t.set_trim_end(29);
        assert_eq!(t.effective(&[(10, 20)]).count(), 11);
        t.set_trim_start(21);
        assert_eq!(t.effective(&[(10, 20)]).count(), 0);
        t.set_trim_start(0);
        assert_eq!(t.effective(&[(10, 20)]).count(), 11);
    }
}
