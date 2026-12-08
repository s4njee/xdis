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
    let fits = usize::from(units_area.height.saturating_sub(2));
    let mut units: Vec<Line> = Vec::new();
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
            stats: xdo_proto::HostStats {
                cpus: vec![50; cpus],
                cpu_mhz: vec![4500; cpus],
                mem_total: 64 << 30,
                mem_available: 20 << 30,
                temps: vec![xdo_proto::Temp {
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
}
