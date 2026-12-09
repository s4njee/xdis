//! The full-screen live view: a ratatui frame on a black background, in the terminal's alternate
//! screen, the way btop draws. Bordered boxes for the run, one per machine (side by side when the
//! terminal is wide enough), the open archives and the log.
//!
//! The coordinator never reads the keyboard, so there is no raw mode: Ctrl-C still reaches it as
//! SIGINT. Log lines go to the log box instead of scrolling. When a question needs an answer (a
//! line without its newline), the view steps out of the alternate screen, replays the last lines
//! and shows the question; it comes back once the answer's line ends. On the way out the last
//! lines are replayed, so the scrollback keeps them; the run log keeps them all.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;

use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style as RStyle};
use ratatui::text::{Line as RLine, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};

use crate::display::Snapshot;
use crate::view::{self, Detail, Ink, Line, Style};

/// The alternate screen, a hidden cursor, and black everywhere.
const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[0;40m\x1b[2J";
const LEAVE: &str = "\x1b[0m\x1b[?25h\x1b[?1049l";
/// Log lines kept for the log box and for the replay on the way out.
const LOG_KEEP: usize = 1000;
/// Lines replayed when the view steps out for a question, and when it ends.
pub const REPLAY_QUESTION: usize = 12;
pub const REPLAY_END: usize = 40;

/// Whether stderr is in the alternate screen, for [`restore_terminal`].
static ON_SCREEN: AtomicBool = AtomicBool::new(false);

/// Leaves the full-screen view, if one is up: before the process exits without unwinding, and
/// on a panic.
pub fn restore_terminal() {
    crate::keys::restore();
    if ON_SCREEN.swap(false, Ordering::SeqCst) {
        let _ = io::stderr().write_all(LEAVE.as_bytes());
        let _ = io::stderr().flush();
    }
}

/// What ratatui writes, kept for the display to send on.
#[derive(Default, Clone)]
struct Sink(Rc<RefCell<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct Tui {
    terminal: Option<Terminal<CrosstermBackend<Sink>>>,
    sink: Sink,
    size: (u16, u16),
    on_screen: bool,
    /// The view is on the process's stderr (not a test's buffer): keep [`ON_SCREEN`] current.
    stderr: bool,
    log: VecDeque<String>,
    partial: String,
}

impl Tui {
    pub fn new(stderr: bool) -> Self {
        if stderr {
            static HOOK: Once = Once::new();
            HOOK.call_once(|| {
                let previous = std::panic::take_hook();
                std::panic::set_hook(Box::new(move |info| {
                    restore_terminal();
                    previous(info);
                }));
            });
        }
        Tui {
            terminal: None,
            sink: Sink::default(),
            size: (0, 0),
            on_screen: false,
            stderr,
            log: VecDeque::new(),
            partial: String::new(),
        }
    }

    pub fn on_screen(&self) -> bool {
        self.on_screen
    }

    /// The log box's last `n` lines, oldest first.
    pub fn log_tail(&self, n: usize) -> Vec<&str> {
        self.log
            .iter()
            .skip(self.log.len().saturating_sub(n))
            .map(String::as_str)
            .collect()
    }

    /// Replaces the log box's lines (`xdis view`, which draws another process's frame).
    pub fn set_log(&mut self, lines: Vec<String>) {
        self.log = lines.into();
    }

    /// The line being written, before its newline.
    pub fn partial(&self) -> &str {
        &self.partial
    }

    /// Text written to the display, for the log box.
    pub fn record(&mut self, text: &str) {
        self.partial.push_str(text);
        while let Some(end) = self.partial.find('\n') {
            let line = self.partial[..end].trim_end_matches('\r').to_string();
            self.partial.drain(..=end);
            self.log.push_back(line);
            if self.log.len() > LOG_KEEP {
                self.log.pop_front();
            }
        }
    }

    /// What steps out of the view, then the last `replay` log lines; nothing when not in it.
    pub fn leave(&mut self, replay: usize) -> String {
        if !self.on_screen {
            return String::new();
        }
        self.on_screen = false;
        if self.stderr {
            ON_SCREEN.store(false, Ordering::SeqCst);
        }
        let mut out = String::from(LEAVE);
        for line in self.log.iter().skip(self.log.len().saturating_sub(replay)) {
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    /// The bytes that draw `snapshot` on a `columns` by `rows` screen, entering it if need be.
    /// Only what changed since the last frame is sent.
    pub fn draw(
        &mut self,
        snapshot: &Snapshot,
        columns: usize,
        rows: usize,
        style: Style,
    ) -> io::Result<Vec<u8>> {
        let size = (
            columns.clamp(20, usize::from(u16::MAX)) as u16,
            rows.clamp(5, usize::from(u16::MAX)) as u16,
        );
        let mut out = b"\x1b[?2026h".to_vec();
        if !self.on_screen {
            out.extend_from_slice(ENTER.as_bytes());
            self.on_screen = true;
            if self.stderr {
                ON_SCREEN.store(true, Ordering::SeqCst);
            }
            self.terminal = None;
        } else if size != self.size {
            out.extend_from_slice(b"\x1b[0;40m\x1b[2J");
            self.terminal = None;
        }
        self.size = size;
        let Tui {
            terminal, log, sink, ..
        } = self;
        let terminal = match terminal {
            Some(t) => t,
            None => terminal.insert(Terminal::with_options(
                CrosstermBackend::new(sink.clone()),
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, size.0, size.1)),
                },
            )?),
        };
        terminal.draw(|f| frame(f, snapshot, log, style))?;
        out.append(&mut sink.0.borrow_mut());
        out.extend_from_slice(b"\x1b[?2026l");
        Ok(out)
    }
}

fn black() -> RStyle {
    RStyle::new().bg(Color::Black)
}

/// A rounded crimson box titled `title`.
fn boxed(title: &Line) -> Block<'static> {
    let mut spans = vec![Span::styled(" ", black())];
    spans.extend(title.tui().spans);
    spans.push(Span::styled(" ", black()));
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Ink::Rule.tui())
        .style(black())
        .title(RLine::from(spans))
}

fn text(lines: &[Line]) -> Paragraph<'static> {
    Paragraph::new(lines.iter().map(Line::tui).collect::<Vec<_>>()).style(black())
}

fn titled(words: &str) -> Line {
    let mut l = Line::default();
    l.push(Ink::Plain, words.to_string());
    l
}

/// Rows the open-archives and log boxes need at least.
const BOTTOM_MIN: u16 = 8;
/// Columns a machine's box needs to stand beside another.
const PANEL_MIN: u16 = 96;

fn frame(f: &mut Frame, s: &Snapshot, log: &VecDeque<String>, style: Style) {
    let area = f.area();
    f.render_widget(Block::new().style(black()), area);

    // The run.
    let mut head = view::header(s, usize::from(area.width.saturating_sub(4)), style);
    let title = head.remove(0);
    if area.width >= 140 && head.len() == 2 {
        let converted = head.pop().unwrap_or_default();
        head[0].push(Ink::Plain, "     ");
        for (ink, t) in converted.0 {
            head[0].push(ink, t);
        }
    }
    let head_h = head.len() as u16 + 2;

    // The machines: full panels, then without the per-CPU grid, then a line each.
    let n = s.workers.len().max(1);
    let cols = if n > 1 && area.width >= PANEL_MIN * 2 {
        2
    } else {
        1
    };
    let panel_w = area.width / cols as u16;
    let room = area.height.saturating_sub(head_h + BOTTOM_MIN);
    let mut panels: Option<Vec<(Line, Vec<Line>)>> = None;
    let mut rows_h: Vec<u16> = Vec::new();
    for detail in [Detail::Full, Detail::NoCores] {
        let built: Vec<(Line, Vec<Line>)> = s
            .workers
            .iter()
            .map(|w| view::panel_parts(w, usize::from(panel_w.saturating_sub(2)), detail, style))
            .collect();
        let heights: Vec<u16> = built
            .chunks(cols)
            .map(|row| row.iter().map(|(_, b)| b.len()).max().unwrap_or(0) as u16 + 2)
            .collect();
        if heights.iter().sum::<u16>() <= room {
            panels = Some(built);
            rows_h = heights;
            break;
        }
    }
    let machines_h = match &panels {
        Some(_) => rows_h.iter().sum(),
        None => s.workers.len() as u16 + 2,
    };

    let [head_area, machines_area, bottom] = Layout::vertical([
        Constraint::Length(head_h),
        Constraint::Length(machines_h),
        Constraint::Min(0),
    ])
    .areas(area);
    f.render_widget(text(&head).block(boxed(&title)), head_area);

    match panels {
        Some(panels) => {
            let row_areas =
                Layout::vertical(rows_h.iter().map(|h| Constraint::Length(*h))).split(machines_area);
            for (row, row_area) in panels.chunks(cols).zip(row_areas.iter()) {
                let cells =
                    Layout::horizontal(vec![Constraint::Ratio(1, cols as u32); cols]).split(*row_area);
                for ((title, body), cell) in row.iter().zip(cells.iter()) {
                    f.render_widget(text(body).block(boxed(title)), *cell);
                }
            }
        }
        None => {
            let lines: Vec<Line> = s.workers.iter().map(|w| view::compact_worker(w, style)).collect();
            f.render_widget(text(&lines).block(boxed(&titled("machines"))), machines_area);
        }
    }

    // The open archives, and the log.
    let [units_area, log_area] = if bottom.width >= 140 {
        Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(bottom)
    } else {
        let units_h = (s.units.len() as u16 + 2).min(bottom.height / 2).max(3);
        Layout::vertical([Constraint::Length(units_h), Constraint::Min(0)]).areas(bottom)
    };
    let mut fits = usize::from(units_area.height.saturating_sub(2));
    let mut units: Vec<Line> = Vec::new();
    if fits > 1 && !s.units.is_empty() {
        units.push(view::unit_heading());
        fits -= 1;
    }
    let shown = if s.units.len() > fits {
        fits.saturating_sub(1)
    } else {
        s.units.len()
    };
    for u in s.units.iter().take(shown) {
        units.push(view::unit_row(u, style));
    }
    if s.units.len() > shown && fits > 0 {
        let mut more = Line::default();
        more.push(
            Ink::Dim,
            format!(
                "  {} and {} more open",
                if style.unicode { "…" } else { "..." },
                s.units.len() - shown
            ),
        );
        units.push(more);
    }
    let mut units_title = titled("open archives");
    units_title.push(Ink::Dim, format!(" {}", s.units.len()));
    f.render_widget(text(&units).block(boxed(&units_title)), units_area);

    let fits = usize::from(log_area.height.saturating_sub(2));
    let lines: Vec<Line> = log
        .iter()
        .skip(log.len().saturating_sub(fits))
        .map(|l| {
            let lower = l.to_lowercase();
            let ink = if lower.contains("fail") || lower.contains("error") || lower.contains("cannot") {
                Ink::Failed
            } else if lower.starts_with("converted") || lower.contains(" converted") {
                Ink::Plain
            } else {
                Ink::Dim
            };
            let mut line = Line::default();
            line.push(Ink::Plain, " ").push(ink, l.clone());
            line
        })
        .collect();
    f.render_widget(text(&lines).block(boxed(&titled("log"))), log_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::{HostRow, UnitRow, WorkerRow};
    use ratatui::backend::TestBackend;

    fn snapshot() -> Snapshot {
        let host = |cpus: usize| HostRow {
            stats: xdis_proto::HostStats {
                cpus: vec![50; cpus],
                cpu_mhz: vec![4500; cpus],
                mem_total: 64 << 30,
                mem_available: 20 << 30,
                temps: vec![xdis_proto::Temp {
                    label: "cpu".into(),
                    celsius: 71.0,
                    count: 1,
                }],
                ..Default::default()
            },
            history: vec![40, 50, 60],
            cpu: Some("AMD Ryzen 9 7950X 16-Core Processor".into()),
        };
        Snapshot {
            state: "Running",
            units_total: 100,
            units_settled: 40,
            workers: vec![
                WorkerRow {
                    name: "local".into(),
                    busy: 14,
                    slots: 14,
                    host: Some(host(32)),
                    ..Default::default()
                },
                WorkerRow {
                    name: "apollo".into(),
                    busy: 24,
                    slots: 24,
                    host: Some(host(24)),
                    ..Default::default()
                },
            ],
            units: (0..20)
                .map(|i| UnitRow {
                    name: format!("Book {i}.cbz"),
                    phase: "encoding",
                    done: 1,
                    total: 4,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn screen(w: u16, h: u16) -> (String, ratatui::buffer::Buffer) {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut log = VecDeque::new();
        log.push_back("converted Book 9.cbz".to_string());
        let style = Style {
            palette: view::Palette::TrueColor,
            unicode: true,
        };
        t.draw(|f| frame(f, &snapshot(), &log, style)).unwrap();
        let buf = t.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..h {
            for x in 0..w {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        (text, buf)
    }

    #[test]
    fn every_cell_is_on_black_and_each_machine_has_a_box() {
        let (text, buf) = screen(220, 70);
        assert!(buf.content().iter().all(|c| c.bg == Color::Black), "{text}");
        assert!(text.contains("╭ local · AMD Ryzen 9 7950X"), "{text}");
        assert!(text.contains("╭ apollo · AMD Ryzen 9 7950X"), "{text}");
        // Side by side when there is room.
        let local = text.lines().position(|l| l.contains("╭ local")).unwrap();
        assert!(text.lines().nth(local).unwrap().contains("╭ apollo"), "{text}");
        assert!(text.contains("╭ open archives 20"), "{text}");
        assert!(text.contains("converted Book 9.cbz"), "{text}");
        assert!(text.contains(" temp  cpu 71°"), "{text}");
    }

    #[test]
    fn a_small_terminal_stacks_then_drops_detail() {
        let (text, _) = screen(100, 40);
        let local = text.lines().position(|l| l.contains("local")).unwrap();
        assert!(!text.lines().nth(local).unwrap().contains("apollo"), "{text}");
        assert!(text.lines().count() == 40);
        let (text, _) = screen(80, 20);
        assert!(text.contains("╭ machines"), "{text}");
    }

    #[test]
    fn a_question_steps_out_and_the_end_replays_the_log() {
        let mut tui = Tui::new(false);
        tui.record("one\ntwo\n");
        let style = Style::PLAIN;
        let first = String::from_utf8(tui.draw(&snapshot(), 120, 40, style).unwrap()).unwrap();
        assert!(first.starts_with("\x1b[?2026h\x1b[?1049h"), "{first:?}");
        assert!(first.contains("local"));
        let again = tui.draw(&snapshot(), 120, 40, style).unwrap();
        assert!(again.len() < first.len() / 4, "only changes are sent");
        tui.record("answer? ");
        assert_eq!(tui.partial(), "answer? ");
        assert_eq!(tui.leave(1), format!("{LEAVE}two\n"));
        assert_eq!(tui.leave(1), "");
    }

    /// Frames of a made-up two-machine run, drawn by the real view, for the README's animation:
    /// `XDIS_DEMO_DIR=target/demo cargo test -p xdis --lib record_demo_frames -- --ignored`, then
    /// `scripts/demo.py target/demo assets/demo.gif`. Each frame is a file of rows of cells:
    /// symbol, foreground as RRGGBB, and B when bold, separated by tabs.
    #[test]
    #[ignore]
    fn record_demo_frames() {
        use crate::display::HostRow;
        use ratatui::style::Modifier;
        use std::fmt::Write as _;
        use std::time::Duration;
        use xdis_proto::{DiskBusy, HostStats, NetLink, Temp};

        let Ok(dir) = std::env::var("XDIS_DEMO_DIR") else {
            return;
        };
        std::fs::create_dir_all(&dir).unwrap();
        const W: u16 = 200;
        const H: u16 = 58;
        const FRAMES: usize = 90;
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;

        // A small deterministic generator, so the animation is the same every time.
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 10_000) as f64 / 10_000.0
        };
        let temp = |label: &str, celsius: f32, count: u32| Temp {
            label: label.into(),
            celsius,
            count,
        };
        let titles = [
            "Akane Station",
            "Blue Harbor",
            "Clockwork Garden",
            "Dawn Lantern",
            "Ember Road",
            "Fox and Willow",
            "Glass Orchard",
            "Hollow Bell",
            "Iron Lotus",
            "Juniper Line",
            "Kite Weather",
            "Lumen Alley",
            "Moth Library",
            "North Ferry",
            "Opal Tide",
            "Paper Comet",
            "Quiet Forge",
            "River Atlas",
            "Salt Meridian",
            "Tin Shrine",
            "Umber Coast",
            "Velvet Signal",
            "Winter Loom",
            "Yarrow Hill",
        ];
        let mut book = 0usize;
        let mut next_book = |rnd: &mut dyn FnMut() -> f64| {
            book += 1;
            let title = titles[book % titles.len()];
            let pages = 18 + (rnd() * 220.0) as usize;
            (format!("{title} v{:02}.cbz", 1 + book % 23), pages.div_ceil(12))
        };
        let mut units: Vec<(String, usize, usize, f64)> = (0..16)
            .map(|i| {
                let (name, total) = next_book(&mut rnd);
                let done = if i < 12 {
                    (total as f64 * rnd()) as usize
                } else {
                    0
                };
                (name, done, total, 0.0)
            })
            .collect();
        // CPU history: here it swings with packing and verification on the free cores; apollo
        // dips while new archives are planned.
        let local_at =
            |t: f64, r: f64| (52.0 + 14.0 * (t / 9.0).sin() + 9.0 * (t / 3.1).cos() + r * 10.0) as u8;
        let apollo_at = |t: f64, r: f64| {
            let dip = if (t as i64).rem_euclid(41) < 3 { 34.0 } else { 0.0 };
            (93.0 - dip + 4.0 * (t / 5.0).sin() + r * 4.0).min(100.0) as u8
        };
        let hist = view_history();
        let mut local_hist: Vec<u8> = (0..hist).map(|t| local_at(t as f64, rnd())).collect();
        let mut apollo_hist: Vec<u8> = (0..hist).map(|t| apollo_at(t as f64, rnd())).collect();
        let mut log: VecDeque<String> = VecDeque::new();
        let (total, mut settled, mut failed) = (28_858usize, 17_406usize, 61usize);
        let (mut pages, mut before, mut after) = (412_870u64, 1_287 * GIB / 10, 518 * GIB / 10);
        for i in 0..40 {
            let (name, _) = next_book(&mut rnd);
            let b = (40.0 + rnd() * 160.0) as u64 * MIB;
            log.push_back(format!(
                "[{}/{total}] converted {name}: {} → {}",
                settled - 40 + i,
                crate::display::human_bytes(b),
                crate::display::human_bytes(b * 2 / 5)
            ));
        }
        let elapsed0 = Duration::from_secs(3 * 3600 + 12 * 60 + 40);

        for f in 0..FRAMES {
            // Archives move along; finished ones are published and new ones opened.
            let mut finished = Vec::new();
            for (n, u) in units.iter_mut().enumerate() {
                u.3 += 0.35 + rnd() * 0.5;
                while u.3 >= 1.0 && u.1 < u.2 {
                    u.3 -= 1.0;
                    u.1 += 1;
                    pages += 12;
                }
                if u.1 >= u.2 {
                    finished.push(n);
                }
            }
            for n in finished.into_iter().rev() {
                let (name, _, total_tasks, _) = units.remove(n);
                settled += 1;
                let b = (total_tasks as u64 * 12) * (500 + (rnd() * 300.0) as u64) * 1024;
                let a = b * (34 + (rnd() * 12.0) as u64) / 100;
                if rnd() < 0.06 {
                    failed += 1;
                    log.push_back(format!(
                        "[{settled}/{total}] FAILED {name}: page 0042.jpg: Unsupported color conversion request"
                    ));
                } else {
                    before += b;
                    after += a;
                    log.push_back(format!(
                        "[{settled}/{total}] converted {name}: {} → {}",
                        crate::display::human_bytes(b),
                        crate::display::human_bytes(a)
                    ));
                }
                let (name, tasks) = next_book(&mut rnd);
                units.push((name, 0, tasks, 0.0));
            }

            let wobble = |rnd: &mut dyn FnMut() -> f64, base: f64, spread: f64| base + (rnd() - 0.5) * spread;
            // Here: xdis keeps to 8 cores (CPUs 8-15 and 24-31); the rest stays free for the desktop.
            let allowed: Vec<u16> = (8..16).chain(24..32).collect();
            let local_cpus: Vec<u8> = (0..32u16)
                .map(|c| {
                    if allowed.contains(&c) {
                        wobble(&mut rnd, 95.0, 9.0).clamp(0.0, 100.0) as u8
                    } else {
                        (rnd() * rnd() * 38.0) as u8
                    }
                })
                .collect();
            let apollo_cpus: Vec<u8> = (0..24)
                .map(|_| wobble(&mut rnd, 96.0, 8.0).clamp(0.0, 100.0) as u8)
                .collect();
            let avg = |c: &[u8]| (c.iter().map(|&x| u32::from(x)).sum::<u32>() / c.len() as u32) as u8;
            let _ = avg;
            let t = (hist + f) as f64;
            local_hist.remove(0);
            local_hist.push(local_at(t, rnd()));
            apollo_hist.remove(0);
            apollo_hist.push(apollo_at(t, rnd()));
            let mhz = |cpus: &[u8], rnd: &mut dyn FnMut() -> f64, busy: f64| -> Vec<u16> {
                cpus.iter()
                    .map(|&c| if c > 50 { wobble(rnd, busy, 180.0) } else { wobble(rnd, 3600.0, 1400.0) } as u16)
                    .collect()
            };
            let local_mhz = mhz(&local_cpus, &mut rnd, 5050.0);
            let apollo_mhz = mhz(&apollo_cpus, &mut rnd, 4950.0);
            let mean = |m: &[u16]| Some(m.iter().map(|&x| u32::from(x)).sum::<u32>() / m.len() as u32);

            let local = HostStats {
                mhz: mean(&local_mhz),
                cpus: local_cpus,
                cpu_mhz: local_mhz,
                allowed,
                load: [16.4 + rnd() * 0.4, 16.1, 15.7],
                psi: Some([
                    wobble(&mut rnd, 9.0, 4.0) as f32,
                    0.2,
                    wobble(&mut rnd, 6.0, 4.0) as f32,
                ]),
                procs_running: 17 + (rnd() * 4.0) as u32,
                procs_total: 1_268,
                mem_total: 62 * GIB,
                mem_available: 62 * GIB - (31 * GIB + (rnd() * 0.6 * GIB as f64) as u64),
                mem_cached: 9 * GIB,
                zfs_arc: Some(12 * GIB + 300 * MIB),
                swap_total: 64 * GIB,
                swap_free: 63 * GIB,
                net_rx: (wobble(&mut rnd, 34.0, 12.0) * MIB as f64) as u64,
                net_tx: (wobble(&mut rnd, 98.0, 18.0) * MIB as f64) as u64,
                top_net: Some(NetLink {
                    name: "enp18s0".into(),
                    mbps: Some(1000),
                    rx: 0,
                    tx: 0,
                }),
                disk_read: (wobble(&mut rnd, 88.0, 50.0) * MIB as f64) as u64,
                disk_write: (wobble(&mut rnd, 31.0, 16.0) * MIB as f64) as u64,
                top_disk: Some(DiskBusy {
                    name: "sdc".into(),
                    busy: wobble(&mut rnd, 58.0, 24.0) as u8,
                }),
                disks: 9,
                temps: vec![
                    temp("cpu", wobble(&mut rnd, 81.0, 3.0) as f32, 1),
                    temp("ccd1", wobble(&mut rnd, 64.0, 3.0) as f32, 1),
                    temp("ccd2", wobble(&mut rnd, 79.0, 3.0) as f32, 1),
                    temp("gpu", 43.0, 1),
                    temp("nvme0", 46.0, 1),
                    temp("nvme1", 41.0, 1),
                    temp("dimm", 51.0, 2),
                    temp("nic", 57.0, 1),
                    temp("hdd", 38.0, 8),
                ],
                uptime_secs: 6 * 86_400 + 4 * 3600 + 11 * 60 + f as u64,
                ..Default::default()
            };
            let apollo = HostStats {
                mhz: mean(&apollo_mhz),
                cpus: apollo_cpus,
                cpu_mhz: apollo_mhz,
                load: [24.6 + rnd() * 0.5, 24.3, 23.9],
                psi: Some([wobble(&mut rnd, 22.0, 6.0) as f32, 0.0, 1.0]),
                procs_running: 25 + (rnd() * 3.0) as u32,
                procs_total: 612,
                mem_total: 30 * GIB,
                mem_available: 30 * GIB - (13 * GIB + (rnd() * 0.8 * GIB as f64) as u64),
                mem_cached: 6 * GIB,
                net_rx: (wobble(&mut rnd, 97.0, 18.0) * MIB as f64) as u64,
                net_tx: (wobble(&mut rnd, 33.0, 12.0) * MIB as f64) as u64,
                top_net: Some(NetLink {
                    name: "enp20s0".into(),
                    mbps: Some(10_000),
                    rx: 0,
                    tx: 0,
                }),
                disk_read: (wobble(&mut rnd, 12.0, 8.0) * MIB as f64) as u64,
                disk_write: (wobble(&mut rnd, 140.0, 60.0) * MIB as f64) as u64,
                top_disk: Some(DiskBusy {
                    name: "nvme0n1".into(),
                    busy: wobble(&mut rnd, 18.0, 10.0) as u8,
                }),
                disks: 2,
                temps: vec![
                    temp("cpu", wobble(&mut rnd, 88.0, 3.0) as f32, 1),
                    temp("ccd1", wobble(&mut rnd, 86.0, 3.0) as f32, 1),
                    temp("ccd2", wobble(&mut rnd, 84.0, 3.0) as f32, 1),
                    temp("gpu", 45.0, 1),
                    temp("nvme0", 53.0, 1),
                    temp("nvme1", 49.0, 1),
                    temp("dimm", 49.0, 2),
                    temp("nic", 61.0, 1),
                ],
                uptime_secs: 2 * 86_400 + 19 * 3600 + 2 * 60 + f as u64,
                ..Default::default()
            };
            let cpu = |m: &str| Some(m.to_string());
            let snapshot = Snapshot {
                state: "Running",
                units_total: total,
                units_settled: settled,
                units_failed: failed,
                pages_done: pages,
                bytes_before: before,
                bytes_after: after,
                elapsed: elapsed0 + Duration::from_secs(f as u64),
                eta: Some(Duration::from_secs(
                    ((total - settled) as f64 * 1.62) as u64 - f as u64,
                )),
                questions: 0,
                selected: Some(1),
                workers: vec![
                    WorkerRow {
                        name: "local".into(),
                        busy: 14,
                        slots: 14,
                        pages_per_min: wobble(&mut rnd, 905.0, 60.0),
                        host: Some(HostRow {
                            stats: local,
                            history: local_hist.clone(),
                            cpu: cpu("AMD Ryzen 9 7950X 16-Core Processor"),
                        }),
                        ..Default::default()
                    },
                    WorkerRow {
                        name: "apollo".into(),
                        busy: 22 + (rnd() * 3.0) as usize,
                        slots: 24,
                        pages_per_min: wobble(&mut rnd, 1_480.0, 90.0),
                        push_rate: Some(wobble(&mut rnd, 97.0, 18.0) * MIB as f64),
                        pull_rate: Some(wobble(&mut rnd, 33.0, 12.0) * MIB as f64),
                        host: Some(HostRow {
                            stats: apollo,
                            history: apollo_hist.clone(),
                            cpu: cpu("AMD Ryzen 9 7900X 12-Core Processor"),
                        }),
                        ..Default::default()
                    },
                ],
                units: units
                    .iter()
                    .enumerate()
                    .map(|(n, (name, done, total, _))| UnitRow {
                        name: name.clone(),
                        phase: if n >= 14 {
                            "planning"
                        } else if done + 1 >= *total && n % 3 == 0 {
                            "packing"
                        } else {
                            "encoding"
                        },
                        done: *done,
                        total: *total,
                        ratio: (*done > 0).then_some(0.38 + (n % 7) as f64 * 0.06),
                        packed: (n < 14 && done + 1 >= *total && n % 3 == 0)
                            .then(|| (f as f64 / 20.0 + n as f64 * 0.1) % 1.0),
                    })
                    .collect(),
            };

            let mut t = Terminal::new(TestBackend::new(W, H)).unwrap();
            let style = Style {
                palette: view::Palette::TrueColor,
                unicode: true,
            };
            t.draw(|fr| frame(fr, &snapshot, &log, style)).unwrap();
            let buf = t.backend().buffer();
            let mut out = String::new();
            for y in 0..H {
                for x in 0..W {
                    let c = &buf[(x, y)];
                    let fg = match c.fg {
                        Color::Rgb(r, g, b) => format!("{r:02x}{g:02x}{b:02x}"),
                        _ => "d6d6dc".into(),
                    };
                    let bold = if c.modifier.contains(Modifier::BOLD) {
                        "B"
                    } else {
                        ""
                    };
                    let _ = write!(out, "{}\t{fg}\t{bold}\t", c.symbol());
                }
                out.push('\n');
            }
            std::fs::write(format!("{dir}/{f:03}.cells"), out).unwrap();
        }
    }

    fn view_history() -> usize {
        crate::display::HISTORY
    }
}
