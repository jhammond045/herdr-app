//! Smooth scrolling in full-screen programs that scroll themselves (Claude
//! Code, less, vim). Such a program moves its text by whole rows, and only
//! after a wheel report or arrow key has reached it and its redraw has come
//! back. So the pane watches the frames: which rows move together (the
//! region) and by how much. It keeps the lines it has seen, shows them ahead
//! of the program's reply (one line per event sent, and only lines it has
//! seen), and glides between rows. With nothing pending it paints the
//! program's frame unchanged.

use crate::vt::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

type Row = Rc<Vec<Cell>>;

/// Rows that must agree before a move counts: fewer is too easily a
/// coincidence (separator lines, repeated output).
const MIN_EVIDENCE: usize = 3;
/// A scroll gesture lasts this long after its last event. Meanwhile the
/// program's own moves glide; otherwise they show at once, as before.
const GESTURE: Duration = Duration::from_millis(400);
/// A trackpad's progress toward its next step shows this long after the last
/// event, then eases back (the program never sees it).
const FRACTION_HOLD: Duration = Duration::from_millis(150);
/// How fast the picture follows: about 95% of the way in three of these.
const EASE: Duration = Duration::from_millis(40);
/// Below this many rows apart, the picture is where it should be.
const SETTLED: f32 = 0.02;
/// How long a given-up step can still be answered late.
const LATE: Duration = Duration::from_secs(2);
/// Claude Code ignores the first event after a turn of direction this soon
/// after the event before it (as trackpad jitter); measured 1.43 s ignored,
/// 1.51 s answered.
const TURN: Duration = Duration::from_millis(1450);
/// A frame can arrive in parts: the top of a move first, the rest a moment
/// later. Within this long, a frame is also compared with the one before
/// the latest change.
const TORN: Duration = Duration::from_millis(50);
/// Lines kept on each side of the view.
const KEEP_LINES: i64 = 2000;
/// The furthest a prediction looks into known lines.
const MAX_LEAD: usize = 400;

/// What to paint instead of the frame's rows.
pub struct Shifted {
    /// One row per screen row, then possibly the line that shows partly
    /// below the region.
    pub rows: Vec<Row>,
    /// Each row's top, in rows from the grid's top.
    pub tops: Vec<f32>,
    /// The screen rows that move. Rows drawn there are clipped to them.
    pub region: Range<usize>,
    /// Screen rows: `rows` beyond them belong to the region.
    pub screen: usize,
}

impl Shifted {
    /// Whether display row `y` moves with the region (and is clipped to it).
    pub fn moves(&self, y: usize) -> bool {
        self.region.contains(&y) || y >= self.screen
    }
}

/// How a frame relates to the one before it.
#[derive(Debug, PartialEq)]
enum Change {
    /// The region's content moved down by `k` rows (negative: up).
    Shift { k: isize, region: Range<usize> },
    /// Nothing moved (rows may have changed in place).
    Same,
    /// Something else is on screen.
    Lost,
}

#[derive(Default)]
pub struct SmoothScroll {
    /// The last frame seen, with each row's hash and whether it is blank.
    last: Vec<Row>,
    hashes: Vec<(u64, bool)>,
    width: usize,
    /// Rows that move, once a move has been seen.
    region: Option<Range<usize>>,
    /// The line, in the program's text, that screen row 0 stands for.
    pos: i64,
    /// Lines seen, by their line in the program's text, with their hashes.
    lines: BTreeMap<i64, (u64, Row)>,
    /// Steps sent that the program hasn't shown yet: when, and which way
    /// (+1 toward newer lines, down; -1 toward older, up).
    pending: VecDeque<(Instant, i8)>,
    /// Steps given up on, for a while: a reply that comes after all still
    /// tells how slow the program (or the link to it) is.
    given_up: VecDeque<(Instant, i8)>,
    last_dir: i8,
    last_step_at: Option<Instant>,
    /// The frame before the latest change (its rows, hashes and place), and
    /// when it changed: a torn frame's rest is compared with it.
    before_change: Option<(Instant, Vec<Row>, Vec<(u64, bool)>, i64)>,
    /// Where the program stopped answering steps up and down (the top and the
    /// bottom of its text, as `pos`), until it moves past them.
    ends: (Option<i64>, Option<i64>),
    /// Rows above the region that stayed put while it moved, by screen row:
    /// drawn over the text (Claude Code's sticky header), not part of it.
    fixed: Vec<Option<u64>>,
    /// A trackpad's progress toward its next step, in lines (down positive).
    fraction: f32,
    input_at: Option<Instant>,
    /// How long the program takes to show a step, smoothed.
    reply: Option<Duration>,
    /// Rows the picture is below the program's (negative: above).
    shown: f32,
    painted_at: Option<Instant>,
}

impl SmoothScroll {
    /// Forgets everything: the next frames show as they are.
    pub fn reset(&mut self) {
        *self = SmoothScroll::default();
    }

    /// Scroll input sent to the program: `steps` wheel reports or arrow keys
    /// (down positive) and the trackpad's progress toward the next one.
    /// `precise` (a trackpad) moves the picture at once; a wheel glides.
    pub fn input(&mut self, steps: i32, fraction: f32, precise: bool, now: Instant) {
        let before = self.target(now);
        self.input_at = Some(now);
        let dir = steps.signum() as i8;
        for _ in 0..steps.unsigned_abs() {
            // Claude Code ignores the first event after a quick turn: don't
            // promise it.
            if !self.turning(dir, now) {
                self.pending.push_back((now, dir));
            }
            self.last_dir = dir;
            self.last_step_at = Some(now);
        }
        self.fraction = fraction;
        if precise {
            self.shown += self.target(now) - before;
        }
    }

    /// Takes in the program's newest frame and returns what to paint
    /// instead, if the picture is between rows or ahead of the program.
    pub fn frame(&mut self, rows: &[Row], now: Instant) -> Option<Shifted> {
        self.observe(rows, now);
        self.view(rows, now)
    }

    /// Whether the scroll region is known: the program has been seen moving
    /// its text.
    pub fn tracking(&self) -> bool {
        self.region.is_some()
    }

    /// Whether a step `dir` (down positive) now would be the first after a
    /// quick turn, which the program ignores.
    fn turning(&self, dir: i8, now: Instant) -> bool {
        self.last_dir != 0 && dir != self.last_dir && self.last_step_at.is_some_and(|at| now.saturating_duration_since(at) < TURN)
    }

    /// Whether the picture still has somewhere to go (paint again next frame).
    pub fn busy(&self, now: Instant) -> bool {
        self.shown != 0.0 || !self.pending.is_empty() || (self.fraction != 0.0 && self.fraction_live(now))
    }

    fn fraction_live(&self, now: Instant) -> bool {
        self.input_at.is_some_and(|at| now.saturating_duration_since(at) < FRACTION_HOLD)
    }

    fn in_gesture(&self, now: Instant) -> bool {
        !self.pending.is_empty() || self.input_at.is_some_and(|at| now.saturating_duration_since(at) < GESTURE)
    }

    /// Where the picture is headed, in rows below the program's.
    fn target(&self, now: Instant) -> f32 {
        if self.region.is_none() {
            return 0.0;
        }
        let steps: i32 = self.pending.iter().map(|&(_, dir)| i32::from(dir)).sum();
        // Progress toward a step the program will ignore doesn't show: a
        // small turn back stays where it is.
        let toward = if self.fraction > 0.0 { 1 } else { -1 };
        let fraction = if self.fraction_live(now) && !self.turning(toward, now) { self.fraction } else { 0.0 };
        let (above, below) = self.known();
        // Nor past where the program stopped answering.
        let above = self.ends.0.map_or(above, |end| above.min((self.pos - end).max(0) as usize));
        let below = self.ends.1.map_or(below, |end| below.min((end - self.pos).max(0) as usize));
        (steps as f32 + fraction).clamp(-(above as f32), below as f32)
    }

    /// Lines known right above and right below the region.
    fn known(&self) -> (usize, usize) {
        let Some(region) = &self.region else { return (0, 0) };
        let (top, bottom) = (self.pos + region.start as i64, self.pos + region.end as i64);
        let run = |mut lines: Box<dyn Iterator<Item = &i64> + '_>, mut next: i64, step: i64| {
            let mut n = 0;
            while n < MAX_LEAD && lines.next() == Some(&next) {
                n += 1;
                next += step;
            }
            n
        };
        (run(Box::new(self.lines.range(..top).rev().map(|(k, _)| k)), top - 1, -1), run(Box::new(self.lines.range(bottom..).map(|(k, _)| k)), bottom, 1))
    }

    /// How long a step may go unanswered before it is given up: the
    /// program dropped it, or it was at the end of its text.
    fn patience(&self) -> Duration {
        (self.reply.unwrap_or(Duration::from_millis(40)) * 3 + Duration::from_millis(60)).clamp(Duration::from_millis(120), Duration::from_secs(1))
    }

    fn observe(&mut self, rows: &[Row], now: Instant) {
        let patience = self.patience();
        while let Some(&(_, dir)) = self.pending.front().filter(|&&(at, _)| now.saturating_duration_since(at) > patience) {
            // Unanswered: the program is at the end of its text that way.
            if dir > 0 {
                self.ends.1 = Some(self.pos);
            } else {
                self.ends.0 = Some(self.pos);
            }
            self.given_up.extend(self.pending.pop_front());
        }
        while self.given_up.front().is_some_and(|&(at, _)| now.saturating_duration_since(at) > LATE) {
            self.given_up.pop_front();
        }
        let width = rows.first().map_or(0, |r| r.len());
        if rows.len() != self.last.len() || width != self.width {
            // A new size reflows the program's text: start over.
            self.reset();
            self.width = width;
            self.hashes = rows.iter().map(|r| row_hash(r)).collect();
            self.last = rows.to_vec();
            return;
        }
        if rows.iter().zip(&self.last).all(|(a, b)| Rc::ptr_eq(a, b)) {
            return;
        }
        let hashes: Vec<(u64, bool)> = rows.iter().zip(&self.last).zip(&self.hashes).map(|((r, l), h)| if Rc::ptr_eq(r, l) { *h } else { row_hash(r) }).collect();
        let mut change = detect(&self.hashes, &hashes, self.region.as_ref());
        let before = self.before_change.take().filter(|(at, ..)| now.saturating_duration_since(*at) < TORN);
        let mut torn = false;
        if let Some((_, base_rows, base, base_pos)) = &before {
            // The rest of a frame that came in parts: compared with the frame
            // before it started, it is one move, not a second one.
            if let Change::Shift { k, region } = detect(base, &hashes, self.region.as_ref()) {
                let k = (self.pos - base_pos) as isize + k;
                torn = !matches!(change, Change::Shift { k: by, .. } if by == k);
                if torn {
                    // What the part stored over the lines that moved away goes back.
                    let region = self.content(region, base);
                    let (pos, kept) = (self.pos, self.region.replace(region.clone()));
                    self.pos = *base_pos;
                    self.store(base_rows, base);
                    (self.pos, self.region) = (pos, kept);
                    change = Change::Shift { k, region };
                }
            }
        }
        if change == Change::Lost {
            change = self.relocate(&hashes);
        }
        if let (Change::Shift { k, region }, false) = (&change, torn) {
            if *k != 0 {
                self.fixed.resize(hashes.len(), None);
                for y in (0..region.start).filter(|&y| !hashes[y].1 && hashes[y] == self.hashes[y]) {
                    self.fixed[y] = Some(hashes[y].0);
                }
            }
        }
        self.before_change = before.or_else(|| Some((now, self.last.clone(), self.hashes.clone(), self.pos)));
        match change {
            Change::Shift { k, region } => {
                let region = self.content(region, &hashes);
                if self.region.is_none() {
                    // The rows that just moved away were where they were.
                    self.region = Some(region.clone());
                    let previous = std::mem::take(&mut self.last);
                    self.store(&previous, &self.hashes.clone());
                }
                if k != 0 {
                    self.moved(k as i64, now);
                }
                self.region = Some(region);
            }
            Change::Same => {}
            Change::Lost => {
                // Something else is on screen: what we knew no longer applies.
                self.lines.clear();
                self.region = None;
                self.pending.clear();
                self.shown = 0.0;
                self.ends = (None, None);
                self.before_change = None;
                self.fixed.clear();
            }
        }
        self.grow(&hashes);
        self.store(rows, &hashes);
        self.last = rows.to_vec();
        self.hashes = hashes;
    }

    /// The program's view moved by `k` rows down (its content; the view
    /// itself went up `k` lines).
    fn moved(&mut self, k: i64, now: Instant) {
        self.pos -= k;
        if self.ends.0.is_some_and(|end| self.pos < end) {
            self.ends.0 = None;
        }
        if self.ends.1.is_some_and(|end| self.pos > end) {
            self.ends.1 = None;
        }
        // The view moved toward older lines when the content moved down.
        let dir: i8 = if k > 0 { -1 } else { 1 };
        let mut owed = k.unsigned_abs();
        for steps in [&mut self.pending, &mut self.given_up] {
            let mut i = 0;
            while owed > 0 && i < steps.len() {
                if steps[i].1 == dir {
                    let (at, _) = steps.remove(i).unwrap();
                    let took = now.saturating_duration_since(at);
                    self.reply = Some(self.reply.map_or(took, |r| (r * 3 + took) / 4));
                    owed -= 1;
                } else {
                    i += 1;
                }
            }
        }
        if self.in_gesture(now) {
            // Keep the picture where it is; it glides to the new place.
            self.shown += k as f32;
        } else {
            self.shown = 0.0;
        }
    }

    /// A frame that matches no small move: perhaps a big one, back into lines
    /// already seen (a fast flick moves more rows than the screen has).
    fn relocate(&self, hashes: &[(u64, bool)]) -> Change {
        let Some(region) = self.region.clone() else { return Change::Lost };
        let Some(anchor) = region.clone().find(|&y| !hashes[y].1) else { return Change::Lost };
        let mut best: Option<(usize, i64)> = None;
        for (&line, &(hash, _)) in &self.lines {
            if hash != hashes[anchor].0 {
                continue;
            }
            let pos = line - anchor as i64;
            if pos == self.pos {
                continue;
            }
            let (mut agree, mut differ) = (0, 0);
            for y in region.clone() {
                match self.lines.get(&(pos + y as i64)) {
                    Some(&(h, _)) if h == hashes[y].0 => agree += usize::from(!hashes[y].1),
                    Some(_) => differ += 1,
                    None => {}
                }
            }
            if agree >= MIN_EVIDENCE && differ * 4 <= agree && best.is_none_or(|(a, _)| agree > a) {
                best = Some((agree, pos));
            }
        }
        match best {
            Some((_, pos)) => Change::Shift { k: (self.pos - pos) as isize, region },
            None => Change::Lost,
        }
    }

    /// Rows beside the region that show the lines known to be there move
    /// with it too: a program can draw more of its text at the end of it
    /// (Claude Code drops its header and its "Jump to bottom" at the bottom).
    fn grow(&mut self, hashes: &[(u64, bool)]) {
        let Some(region) = self.region.clone() else { return };
        let mut region = self.content(region, hashes);
        let fits = |y: usize| !hashes[y].1 && !self.drawn_over(y, hashes) && self.lines.get(&(self.pos + y as i64)).is_some_and(|&(h, _)| h == hashes[y].0);
        while region.start > 0 && fits(region.start - 1) {
            region.start -= 1;
        }
        while region.end < hashes.len() && fits(region.end) {
            region.end += 1;
        }
        self.region = Some(region);
    }

    /// Whether screen row `y` shows a row known to be drawn over the text.
    fn drawn_over(&self, y: usize, hashes: &[(u64, bool)]) -> bool {
        self.fixed.get(y).copied().flatten() == Some(hashes[y].0)
    }

    /// `region` without the rows at its top drawn over the text.
    fn content(&self, mut region: Range<usize>, hashes: &[(u64, bool)]) -> Range<usize> {
        while region.start < region.end && self.drawn_over(region.start, hashes) {
            region.start += 1;
        }
        region
    }

    fn store(&mut self, rows: &[Row], hashes: &[(u64, bool)]) {
        let Some(region) = self.region.clone() else { return };
        for y in region.start..region.end.min(rows.len()) {
            self.lines.insert(self.pos + y as i64, (hashes[y].0, rows[y].clone()));
        }
        if self.lines.len() as i64 > 2 * KEEP_LINES + rows.len() as i64 {
            let mut kept = self.lines.split_off(&(self.pos - KEEP_LINES));
            kept.split_off(&(self.pos + rows.len() as i64 + KEEP_LINES));
            self.lines = kept;
        }
    }

    fn view(&mut self, rows: &[Row], now: Instant) -> Option<Shifted> {
        let target = self.target(now);
        let dt = self.painted_at.map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        self.painted_at = Some(now);
        self.shown += (target - self.shown) * (1.0 - (-dt.as_secs_f32() / EASE.as_secs_f32()).exp());
        if (target - self.shown).abs() < SETTLED {
            self.shown = target;
        }
        if self.shown == 0.0 {
            return None;
        }
        let Some(region) = self.region.clone().filter(|r| r.end <= rows.len()) else {
            self.shown = 0.0;
            return None;
        };
        let base = self.shown.floor();
        let part = self.shown - base;
        let line = |y: usize| self.lines.get(&(self.pos + y as i64 + base as i64)).map_or_else(|| Rc::new(Vec::new()), |(_, row)| row.clone());
        let mut shown = rows.to_vec();
        let mut tops: Vec<f32> = (0..rows.len()).map(|y| y as f32).collect();
        for y in region.clone() {
            shown[y] = line(y);
            tops[y] = y as f32 - part;
        }
        if part > 0.0 {
            shown.push(line(region.end));
            tops.push(region.end as f32 - part);
        }
        Some(Shifted { rows: shown, tops, region, screen: rows.len() })
    }
}

/// A row's hash, and whether it shows nothing (blank rows match anything
/// blank, so they are no evidence of a move).
fn row_hash(row: &[Cell]) -> (u64, bool) {
    let mut h = std::hash::DefaultHasher::new();
    let mut blank = true;
    for c in row {
        let rgb = |c: crate::vt::Rgb| (c.0, c.1, c.2);
        // A space written and a cell cleared look the same.
        let text = if c.text.trim().is_empty() { "" } else { c.text.as_str() };
        (text, rgb(c.fg), c.bg.map(rgb), c.bold, c.italic, c.faint, c.strike, c.wide).hash(&mut h);
        c.underline.as_ref().map(std::mem::discriminant).hash(&mut h);
        c.underline_color.map(rgb).hash(&mut h);
        blank &= c.text.trim().is_empty() && c.bg.is_none() && c.underline.is_none();
    }
    (h.finish(), blank)
}

/// Compares two frames' rows: the longest run of rows that moved together
/// by the same amount, if that explains more than nothing moving. `region`,
/// once known, is where a change of content means something else is shown.
fn detect(old: &[(u64, bool)], new: &[(u64, bool)], region: Option<&Range<usize>>) -> Change {
    let n = old.len().min(new.len()) as isize;
    // (evidence, k, rows of the new frame)
    let mut best: (usize, isize, Range<usize>) = (0, 0, 0..0);
    for k in (1 - n)..n {
        if k == 0 {
            continue;
        }
        let (mut start, mut evidence) = (None, 0);
        let lo = k.max(0);
        let hi = n.min(n + k);
        for y in lo..=hi {
            let same = y < hi && new[y as usize].0 == old[(y - k) as usize].0;
            match (same, start) {
                (true, None) => {
                    start = Some(y);
                    evidence = usize::from(!new[y as usize].1);
                }
                (true, Some(_)) => evidence += usize::from(!new[y as usize].1),
                (false, Some(s)) => {
                    // Ties go to the smaller move.
                    if evidence > best.0 || evidence == best.0 && k.abs() < best.1.abs() {
                        best = (evidence, k, s as usize..y as usize);
                    }
                    start = None;
                }
                (false, None) => {}
            }
        }
    }
    // Rows of `rows` unchanged and showing something, and rows that changed.
    let compare = |rows: Range<usize>| {
        let (mut kept, mut changed) = (0, 0);
        for y in rows.start..rows.end.min(n as usize) {
            if old[y].0 == new[y].0 {
                kept += usize::from(!new[y].1);
            } else if !(old[y].1 && new[y].1) {
                changed += 1;
            }
        }
        (kept, changed)
    };
    let (evidence, k, run) = best;
    // The region: where the moved rows were and where they are now. Fixed
    // rows outside it (bars, prompts) say nothing about whether it moved.
    let from = (run.start as isize - k) as usize..(run.end as isize - k) as usize;
    let moved = from.start.min(run.start)..from.end.max(run.end);
    if evidence >= MIN_EVIDENCE && evidence > compare(moved.clone()).0 {
        return Change::Shift { k, region: moved };
    }
    let (kept, changed) = compare(region.cloned().unwrap_or(0..n as usize));
    if changed > kept.max(MIN_EVIDENCE - 1) { Change::Lost } else { Change::Same }
}

#[cfg(test)]
mod tests;
