use super::*;

const WIDTH: usize = 24;

fn row(text: &str) -> Row {
    let mut cells: Vec<Cell> = text.chars().map(|c| Cell { text: if c == ' ' { String::new() } else { c.to_string() }, ..Default::default() }).collect();
    cells.resize(WIDTH, Cell::default());
    Rc::new(cells)
}

fn text(row: &Row) -> String {
    row.iter().map(|c| if c.text.is_empty() { " " } else { c.text.as_str() }).collect::<String>().trim_end().to_owned()
}

fn hashes(rows: &[Row]) -> Vec<(u64, bool)> {
    rows.iter().map(|r| row_hash(r)).collect()
}

/// A program like Claude Code's fullscreen mode: a transcript (`lines`)
/// shown `height` rows at a time from `top`, a sticky header once scrolled
/// up, and fixed prompt and status rows below.
struct Program {
    lines: Vec<String>,
    top: usize,
    height: usize,
    header: bool,
}

impl Program {
    fn new(lines: usize, height: usize) -> Program {
        let lines = (0..lines).map(|i| if i % 2 == 1 { String::new() } else { format!("line {:03} says hi", i) }).collect::<Vec<_>>();
        let top = lines.len() - height;
        Program { lines, top, height, header: false }
    }

    fn scroll(&mut self, by: isize) {
        self.top = (self.top as isize + by).clamp(0, (self.lines.len() - self.height) as isize) as usize;
    }

    fn screen(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let at_bottom = self.top + self.height == self.lines.len();
        let header = self.header && !at_bottom;
        if header {
            rows.push(row("> the prompt"));
        }
        let skip = usize::from(header);
        rows.extend(self.lines[self.top + skip..self.top + self.height].iter().map(|l| row(l)));
        rows.extend(["------------", "> typing", "status bar"].map(row));
        rows
    }
}

fn clock() -> impl Fn(u64) -> Instant {
    let t0 = Instant::now();
    move |ms| t0 + Duration::from_millis(ms)
}

/// Where the picture's top region row stands in the program's text.
fn shown_line(s: &SmoothScroll) -> f32 {
    s.pos as f32 + s.region.as_ref().unwrap().start as f32 + s.shown
}

#[test]
fn a_move_is_the_rows_that_moved_together_not_the_fixed_bars() {
    let mut p = Program::new(100, 10);
    p.scroll(-20);
    let before = p.screen();
    p.scroll(-1);
    assert_eq!(detect(&hashes(&before), &hashes(&p.screen()), None), Change::Shift { k: 1, region: 0..10 });
    let before = p.screen();
    p.scroll(3);
    assert_eq!(detect(&hashes(&before), &hashes(&p.screen()), None), Change::Shift { k: -3, region: 0..10 });
}

#[test]
fn a_sticky_header_stays_out_of_the_region_once_it_stays_put() {
    let mut p = Program::new(100, 10);
    p.header = true;
    p.scroll(-5);
    let before = p.screen();
    p.scroll(-1);
    assert_eq!(detect(&hashes(&before), &hashes(&p.screen()), None), Change::Shift { k: 1, region: 1..10 });
}

#[test]
fn blank_and_repeated_rows_are_no_evidence_of_a_move() {
    let old = ["----", "", "----", "", "abc", "def"].map(row);
    let new = ["", "----", "", "----", "ghi", "jkl"].map(row);
    assert_eq!(detect(&hashes(&old), &hashes(&new), None), Change::Lost);
    let new = ["----", "", "----", "", "abc", "def!"].map(row);
    assert_eq!(detect(&hashes(&old), &hashes(&new), None), Change::Same, "one row changed in place");
}

#[test]
fn nothing_shows_before_a_move_has_been_seen() {
    let at = clock();
    let p = Program::new(100, 10);
    let mut s = SmoothScroll::default();
    assert!(s.frame(&p.screen(), at(0)).is_none());
    s.input(-3, 0.0, false, at(1));
    assert!(s.frame(&p.screen(), at(20)).is_none(), "no region known: the frame shows as it is");
    assert!(s.busy(at(20)), "steps are waiting for their reply");
    assert!(s.frame(&p.screen(), at(2000)).is_none());
    assert!(!s.busy(at(2000)), "unanswered steps are given up");
}

/// Scrolls up `n` single lines the way a person and the program take turns.
fn learn(p: &mut Program, s: &mut SmoothScroll, at: &impl Fn(u64) -> Instant, from: u64, n: usize) -> u64 {
    let mut t = from;
    s.frame(&p.screen(), at(t));
    for _ in 0..n {
        t += 300;
        s.input(-1, 0.0, false, at(t));
        p.scroll(-1);
        s.frame(&p.screen(), at(t + 5));
    }
    t + 5
}

#[test]
fn seen_lines_show_before_the_reply_and_the_reply_is_shown_exactly() {
    let at = clock();
    let mut p = Program::new(100, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 4) + 1000;
    assert!(s.frame(&p.screen(), at(t)).is_none(), "settled on the program's frame");
    assert_eq!(s.region, Some(0..10));
    // Down again: lines already seen show before the program answers.
    s.input(1, 0.0, false, at(t));
    s.input(1, 0.0, false, at(t + 1));
    let shifted = s.frame(&p.screen(), at(t + 20)).expect("ahead of the program");
    assert!(shifted.tops[0] < 0.0 && shifted.tops[0] > -1.0, "between rows: {:?}", shifted.tops[0]);
    // The first step after turning around isn't promised: one row ahead, the
    // line below the view (seen before scrolling up) coming in at the bottom.
    for y in 0..10 {
        assert_eq!(text(&shifted.rows[y]), p.lines[p.top + y], "row {y}");
    }
    assert_eq!(text(&shifted.rows[shifted.screen]), p.lines[p.top + 10]);
    assert_eq!(text(&shifted.rows[10]), "------------", "fixed rows come from the frame");
    assert!(!shifted.moves(10) && shifted.moves(9) && shifted.moves(shifted.screen));
    // The program answers with what was predicted: nothing moves on screen.
    let before = shown_line(&s);
    p.scroll(2);
    let answered = s.frame(&p.screen(), at(t + 20));
    assert_eq!(shown_line(&s), before);
    assert!(answered.is_some(), "one row past the promise: it glides there");
    assert!(s.frame(&p.screen(), at(t + 600)).is_none(), "ends on the program's frame");
}

#[test]
fn lines_never_seen_are_never_guessed() {
    let at = clock();
    let mut p = Program::new(100, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 2) + 1000;
    s.frame(&p.screen(), at(t));
    s.input(-1, 0.0, false, at(t + 1));
    assert!(s.frame(&p.screen(), at(t + 50)).is_none(), "nothing known above: wait for the program");
}

#[test]
fn an_unanswered_step_glides_back_to_the_frame() {
    let at = clock();
    let mut p = Program::new(100, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 4) + 1000;
    s.frame(&p.screen(), at(t));
    s.input(1, 0.0, false, at(t)); // turning around: not promised
    s.input(1, 0.0, false, at(t + 1));
    assert!(s.frame(&p.screen(), at(t + 100)).is_some(), "ahead of the program");
    // The program dropped it (or was at its end): give up and glide back.
    let mut t = t + 100;
    while s.busy(at(t)) {
        t += 16;
        s.frame(&p.screen(), at(t));
        assert!(t < 3000 + 2000, "never settles");
    }
    assert!(s.frame(&p.screen(), at(t)).is_none());
    assert_eq!(s.shown, 0.0);
}

#[test]
fn the_first_step_after_turning_around_is_not_promised() {
    let at = clock();
    let mut p = Program::new(100, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 4) + 1000;
    s.frame(&p.screen(), at(t));
    s.input(1, 0.0, false, at(t));
    assert!(s.pending.is_empty());
    assert!(s.frame(&p.screen(), at(t + 200)).is_none());
}

#[test]
fn a_program_that_scrolls_further_than_promised_glides_there_without_a_jump() {
    let at = clock();
    let mut p = Program::new(200, 10);
    let mut s = SmoothScroll::default();
    // Scroll up through the text, then come back down a little: lines above are known.
    let t = learn(&mut p, &mut s, &at, 0, 12);
    for i in 0..4 {
        s.input(1, 0.0, false, at(t + 300 * (i + 1)));
        if i > 0 {
            p.scroll(1);
        }
        s.frame(&p.screen(), at(t + 300 * (i + 1) + 5));
    }
    let t = t + 2000;
    assert!(s.frame(&p.screen(), at(t)).is_none());
    // Up once more; the program accelerates and moves four lines.
    s.input(-1, 0.0, false, at(t));
    s.input(-1, 0.0, false, at(t + 1));
    s.frame(&p.screen(), at(t + 5));
    let before = shown_line(&s);
    p.scroll(-4);
    let gliding = s.frame(&p.screen(), at(t + 5)).expect("gliding to the program's place");
    assert_eq!(shown_line(&s), before, "the picture didn't jump");
    assert!(s.pending.is_empty(), "the move answered the promised step");
    assert!(gliding.tops[0] != 0.0 || s.shown.fract() == 0.0);
    let mut t = t + 5;
    while s.busy(at(t)) {
        t += 16;
        s.frame(&p.screen(), at(t));
    }
    assert!(s.frame(&p.screen(), at(t)).is_none(), "settles on the frame");
}

#[test]
fn a_trackpad_moves_part_of_a_row_then_eases_back_when_it_stops() {
    let at = clock();
    let mut p = Program::new(100, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 4) + 1000;
    s.frame(&p.screen(), at(t));
    s.input(0, 0.5, true, at(t));
    let half = s.frame(&p.screen(), at(t + 1)).expect("half a row down");
    assert_eq!(half.tops[0], -0.5, "follows the finger at once");
    assert_eq!(half.rows.len(), half.screen + 1, "the next line shows partly below");
    assert_eq!(text(&half.rows[half.screen]), p.lines[p.top + 10]);
    assert!(half.moves(half.screen) && half.moves(0) && !half.moves(10));
    let mut t = t + 1;
    while s.busy(at(t)) {
        t += 16;
        s.frame(&p.screen(), at(t));
    }
    assert!(t > 150, "held while the gesture lasts");
    assert!(s.frame(&p.screen(), at(t)).is_none(), "the program never saw it: back to its frame");
}

#[test]
fn a_big_jump_back_into_seen_lines_is_followed() {
    let at = clock();
    let mut p = Program::new(200, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 30);
    let pos = s.pos;
    p.scroll(25);
    s.frame(&p.screen(), at(t + 10));
    assert_eq!(s.pos, pos + 25, "found in the lines seen");
    assert!(!s.lines.is_empty());
}

#[test]
fn another_view_forgets_the_lines() {
    let at = clock();
    let mut p = Program::new(100, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 3);
    let dialog: Vec<Row> = (0..13).map(|i| row(&format!("option {i} of a dialog"))).collect();
    s.frame(&dialog, at(t + 10));
    assert!(s.lines.is_empty() && s.region.is_none());
}

#[test]
fn a_resize_starts_over() {
    let at = clock();
    let mut p = Program::new(100, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 3);
    p.height = 12;
    s.frame(&p.screen(), at(t + 10));
    assert!(s.lines.is_empty() && s.region.is_none());
}

#[test]
fn history_stays_bounded() {
    let at = clock();
    let mut p = Program::new(6000, 10);
    let mut s = SmoothScroll::default();
    let mut t = 0;
    s.frame(&p.screen(), at(t));
    for _ in 0..5000 {
        t += 1;
        p.scroll(-1);
        s.frame(&p.screen(), at(t));
    }
    assert!(s.lines.len() as i64 <= 2 * KEEP_LINES + 13 + 10, "{} lines kept", s.lines.len());
    assert!(s.lines.contains_key(&(s.pos + 5)));
}

/// Claude Code 2.1 in fullscreen mode (`CLAUDE_CODE_NO_FLICKER=1`), 80x24,
/// recorded with a synthetic transcript: three slow wheel-ups, three
/// downs (the program drops the first after turning around), then eight
/// fast ups that it accelerates.
#[test]
fn claude_code_fullscreen_recording() {
    let log: Vec<(u64, String, String)> = serde_json::from_str(include_str!("claude_fullscreen.json")).unwrap();
    let at = clock();
    let mut vt = crate::vt::Vt::new(80, 24);
    let mut s = SmoothScroll::default();
    let mut rows = Vec::new();
    let mut predicted: Option<Vec<(usize, String)>> = None;
    let (mut checked, mut wrong) = (0, 0);
    for (ms, dir, data) in log {
        let now = at(ms);
        if dir == "in" {
            s.input(if data == "up" { -1 } else { 1 }, 0.0, false, now);
            // What the pane will show once the step is answered, if it shows anything.
            let target = s.target(now);
            predicted = s.region.clone().filter(|_| target.fract() == 0.0 && target != 0.0).map(|region| {
                region.filter_map(|y| s.lines.get(&(s.pos + y as i64 + target as i64)).map(|(_, r)| (y, text(r)))).collect()
            });
            continue;
        }
        vt.write(&data.chars().map(|c| c as u32 as u8).collect::<Vec<u8>>());
        rows = vt.frame().rows;
        let before = s.pos;
        s.frame(&rows, now);
        if let Some(lines) = predicted.take_if(|_| s.pos != before) {
            for (y, line) in lines {
                checked += 1;
                wrong += usize::from(text(&rows[y]) != line);
            }
        }
        // Whatever the frame shows in the region is what the lines say now.
        if let Some(region) = s.region.clone() {
            for y in region {
                assert!(Rc::ptr_eq(&s.lines[&(s.pos + y as i64)].1, &rows[y]), "row {y} at {ms} ms");
            }
        }
    }
    // The transcript rows between the sticky header and the "Jump to bottom" pill.
    assert_eq!(s.region, Some(1..18));
    assert!(checked >= 17, "only {checked} predicted rows were checked");
    assert_eq!(wrong, 0, "{wrong} of {checked} predicted rows differed from the reply");
    assert!(s.frame(&rows, at(20_000)).is_none(), "ends on the program's frame");
}

#[test]
fn a_slow_link_is_learned_from_late_replies() {
    let at = clock();
    let mut p = Program::new(200, 10);
    let mut s = SmoothScroll::default();
    let t = learn(&mut p, &mut s, &at, 0, 10) + 1000;
    s.frame(&p.screen(), at(t));
    // Down, over a link that takes 300 ms each way and back.
    let mut t = t;
    s.input(1, 0.0, false, at(t)); // turning around: not promised, and not answered by this program either
    for _ in 0..4 {
        t += 400;
        s.input(1, 0.0, false, at(t));
        s.frame(&p.screen(), at(t + 1));
        p.scroll(1);
        s.frame(&p.screen(), at(t + 300));
    }
    assert!(s.patience() >= Duration::from_millis(600), "learned the link: {:?}", s.patience());
    // Now a step stays shown until its late reply.
    t += 400;
    s.input(1, 0.0, false, at(t));
    assert!(s.frame(&p.screen(), at(t + 250)).is_some(), "still ahead of the program");
    let before = shown_line(&s);
    p.scroll(1);
    s.frame(&p.screen(), at(t + 250));
    assert_eq!(shown_line(&s), before, "the reply changes nothing on screen");
    assert!(s.pending.is_empty());
}
