//! What the coordinator shows (plan.md E10.1, E10.2): a full-screen view when stderr is a
//! terminal ([`crate::tui`]), or log lines with a live status block below them, a summary line
//! every 10 s when it is not, and the run log.
//!
//! [`Display`] is the coordinator's only writer. Log lines go through its `Write` impl; the status
//! block is redrawn in place (no alternate screen) from a [`Snapshot`] the driver builds, at most
//! five times a second. The block is erased before a log line is written and drawn again after, so
//! lines scroll above it. While a prompt waits for an answer (a line without its newline), the
//! block stays away.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use xdis_ledger::{format_utc_ms, now_ms};

/// How often the live block may be redrawn.
const REDRAW_EVERY: Duration = Duration::from_millis(200);
/// How often a summary line is printed when stderr is not a terminal.
const SUMMARY_EVERY: Duration = Duration::from_secs(10);

/// How often the full-screen view's frame is written for `xdis view`.
const PUBLISH_EVERY: Duration = Duration::from_secs(1);
/// Log lines a published frame carries, for the viewer's log box.
const PUBLISH_LOG: usize = 200;
/// The frame's file name, in the ledger's directory.
pub const LIVE_FILE: &str = "live.json";

/// The run, as the display shows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Running, Draining or Aborting.
    #[serde(deserialize_with = "intern")]
    pub state: Name,
    pub units_total: usize,
    pub units_settled: usize,
    pub units_failed: usize,
    /// Pages encoded by this invocation.
    pub pages_done: u64,
    /// Bytes of the archives converted so far, before and after.
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub workers: Vec<WorkerRow>,
    pub units: Vec<UnitRow>,
    /// Questions waiting for an answer (E8.3).
    pub questions: usize,
    /// Since this invocation started, and the time left at the recent rate, once there is one.
    pub elapsed: Duration,
    pub eta: Option<Duration>,
    /// The machine keys act on, when keys are read (the full-screen view).
    pub selected: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerRow {
    pub name: String,
    /// connecting, ready, waiting for an answer, excluded, …
    pub state: String,
    pub busy: usize,
    pub slots: usize,
    pub pages_per_min: f64,
    /// Bytes per second, ssh workers only.
    pub push_rate: Option<f64>,
    pub pull_rate: Option<f64>,
    /// The worker's machine, once it has sent a sample.
    pub host: Option<HostRow>,
    /// The machine keys act on.
    pub selected: bool,
}

/// Samples of CPU use kept for the history line.
pub const HISTORY: usize = 240;

/// A worker's machine, for its panel.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostRow {
    pub stats: xdis_proto::HostStats,
    /// Average CPU use, oldest first, one per sample.
    pub history: Vec<u8>,
    /// The CPU model, from the fingerprint.
    pub cpu: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UnitRow {
    pub name: String,
    #[serde(deserialize_with = "intern")]
    pub phase: Name,
    /// Tasks (chunks of pages) done, of all of the archive's.
    pub done: usize,
    pub total: usize,
    /// The encoded pages' size against the originals' so far, 0.47 for 47%.
    pub ratio: Option<f64>,
    /// How far packing has come, 0 to 1, while the archive is packed.
    pub packed: Option<f64>,
}

/// A state or phase name. The alias keeps serde from treating it as borrowed from the input, which
/// [`intern`] makes it not.
pub type Name = &'static str;

/// Reads a state or phase name as the `&'static str` the snapshot keeps. Each distinct name is
/// leaked once, so a viewer reading a frame a second stays the same size.
fn intern<'de, D: serde::Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static NAMES: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let name = String::deserialize(d)?;
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    let names = names.get_or_insert_with(HashSet::new);
    if let Some(known) = names.get(name.as_str()) {
        return Ok(*known);
    }
    let leaked: &'static str = Box::leak(name.into_boxed_str());
    names.insert(leaked);
    Ok(leaked)
}

/// What `xdis view` draws: the full-screen view's snapshot and its log box, as the coordinator
/// last drew them, written about once a second to the file [`Display::publish_to`] names.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveFrame {
    /// When it was written, in ms since the Unix epoch.
    pub at_ms: i64,
    /// The xdis build that wrote it.
    #[serde(default)]
    pub rev: String,
    pub snapshot: Snapshot,
    pub log: Vec<String>,
}

#[derive(Serialize)]
struct LiveFrameRef<'a> {
    at_ms: i64,
    rev: &'a str,
    snapshot: &'a Snapshot,
    log: Vec<&'a str>,
}

impl Snapshot {
    /// The live block in plain text, each line at most `width` columns.
    pub fn lines(&self, width: usize) -> Vec<String> {
        crate::view::render(self, width, usize::MAX, crate::view::Style::PLAIN)
    }

    /// One line, for logs and pipes.
    pub fn summary_line(&self) -> String {
        let workers: Vec<String> = self
            .workers
            .iter()
            .map(|w| format!("{} {}/{} {:.0}/min", w.name, w.busy, w.slots, w.pages_per_min))
            .collect();
        format!(
            "{}: {}/{} archives ({} failed), {} pages, {} → {}{}; {}",
            self.state,
            self.units_settled,
            self.units_total,
            self.units_failed,
            self.pages_done,
            human_bytes(self.bytes_before),
            human_bytes(self.bytes_after),
            ratio(self.bytes_before, self.bytes_after),
            workers.join(", ")
        )
    }
}

fn ratio(before: u64, after: u64) -> String {
    if before == 0 {
        String::new()
    } else {
        format!(" ({:.1}%)", after as f64 * 100.0 / before as f64)
    }
}

/// `1.2 MiB`.
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// An amount per unit of time over the last minute (or since it started, if sooner).
#[derive(Debug, Clone)]
pub struct Meter {
    started: Instant,
    window: Duration,
    events: VecDeque<(Instant, u64)>,
}

impl Default for Meter {
    fn default() -> Self {
        Meter::new(Duration::from_secs(60))
    }
}

impl Meter {
    pub fn new(window: Duration) -> Self {
        Meter {
            started: Instant::now(),
            window,
            events: VecDeque::new(),
        }
    }

    pub fn add(&mut self, now: Instant, amount: u64) {
        self.events.push_back((now, amount));
        self.prune(now);
    }

    fn prune(&mut self, now: Instant) {
        while self
            .events
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > self.window)
        {
            self.events.pop_front();
        }
    }

    /// The amount per second.
    pub fn per_sec(&mut self, now: Instant) -> f64 {
        self.prune(now);
        let span = now
            .duration_since(self.started)
            .min(self.window)
            .as_secs_f64()
            .max(1.0);
        self.events.iter().map(|(_, n)| *n).sum::<u64>() as f64 / span
    }
}

/// How the status is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Full screen, on black, in the alternate screen ([`crate::tui`]).
    Tui,
    /// Redrawn in place below the log lines.
    Live,
    /// A summary line every `every`.
    Lines { every: Duration },
    /// Nothing (`xd` on a pipe, E13.5).
    Off,
}

impl Mode {
    /// Full screen when stderr is a terminal (`xd`, whose commands' output must stay readable:
    /// live); `XDIS_DISPLAY=tui`, `live` or `lines` decides instead, and `XDIS_STATUS_INTERVAL`
    /// (seconds) sets how often a summary line is printed.
    pub fn from_env(quiet: bool) -> Mode {
        let every = std::env::var("XDIS_STATUS_INTERVAL")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s > 0.0)
            .map_or(SUMMARY_EVERY, Duration::from_secs_f64);
        match std::env::var("XDIS_DISPLAY").as_deref() {
            Ok("tui") => Mode::Tui,
            Ok("live") => Mode::Live,
            Ok("lines") => Mode::Lines { every },
            _ if io::stderr().is_terminal() && !quiet => Mode::Tui,
            _ if io::stderr().is_terminal() => Mode::Live,
            _ if quiet => Mode::Off,
            _ => Mode::Lines { every },
        }
    }
}

pub struct Display<W: Write> {
    out: W,
    mode: Mode,
    /// Lines of the status block on screen, below the cursor's line.
    drawn: usize,
    /// The last write did not end its line: a prompt is waiting.
    mid_line: bool,
    last_draw: Option<Instant>,
    last_summary: Instant,
    log: Option<RunLog>,
    verbose: bool,
    /// Routine lines ([`Display::info`]) go to the run log only (`xd`).
    quiet: bool,
    style: crate::view::Style,
    /// Columns and rows, when not the terminal's (tests).
    size: Option<(usize, usize)>,
    /// The full-screen view, in [`Mode::Tui`].
    tui: Option<crate::tui::Tui>,
    /// Where frames for `xdis view` go, and when the last one did.
    live: Option<PathBuf>,
    last_live: Option<Instant>,
}

impl<W: Write> Display<W> {
    pub fn new(out: W, mode: Mode) -> Self {
        Display {
            out,
            mode,
            drawn: 0,
            mid_line: false,
            last_draw: None,
            last_summary: Instant::now(),
            log: None,
            verbose: false,
            quiet: false,
            style: if matches!(mode, Mode::Live | Mode::Tui) {
                crate::view::Style::detect()
            } else {
                crate::view::Style::PLAIN
            },
            size: None,
            tui: (mode == Mode::Tui).then(|| crate::tui::Tui::new(true)),
            live: None,
            last_live: None,
        }
    }

    /// Writes the view's frame to `path` about once a second while the view is drawn, for
    /// `xdis view` (on this machine, or over ssh from another). The file goes when the display does.
    pub fn publish_to(&mut self, path: PathBuf) {
        self.live = Some(path);
    }

    fn publish(&mut self, snapshot: &Snapshot, now: Instant) {
        let Some(path) = &self.live else {
            return;
        };
        if self
            .last_live
            .is_some_and(|t| now.duration_since(t) < PUBLISH_EVERY)
        {
            return;
        }
        self.last_live = Some(now);
        let log = self
            .tui
            .as_ref()
            .map(|t| t.log_tail(PUBLISH_LOG))
            .unwrap_or_default();
        let frame = LiveFrameRef {
            at_ms: now_ms(),
            rev: env!("XDIS_GIT_REV"),
            snapshot,
            log,
        };
        let Ok(bytes) = serde_json::to_vec(&frame) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// A display for tests: full screen, into `out`, without touching the process's terminal.
    #[cfg(test)]
    fn test_tui(out: W) -> Self {
        let mut d = Display::new(out, Mode::Lines { every: Duration::MAX });
        d.mode = Mode::Tui;
        d.tui = Some(crate::tui::Tui::new(false));
        d
    }

    /// Draws in `style` at `size` (columns, rows) instead of what the terminal says.
    pub fn set_look(&mut self, style: crate::view::Style, size: Option<(usize, usize)>) {
        self.style = style;
        self.size = size;
    }

    pub fn set_quiet(&mut self, quiet: bool) {
        self.quiet = quiet;
    }

    /// A routine line: shown unless quiet, and logged.
    pub fn info(&mut self, line: impl std::fmt::Display) {
        if self.quiet {
            self.log_line("INFO", &line.to_string());
        } else {
            let _ = writeln!(self, "{line}");
        }
    }

    /// Bytes shown whether quiet or not, such as a command's stderr.
    pub fn loud(&mut self, bytes: &[u8]) {
        let _ = self.write_all(bytes);
        let _ = self.flush();
    }

    /// Copies every line, timestamped, to `path` (E10.2). `verbose` adds [`Display::debug`] lines.
    pub fn log_to(&mut self, path: &Path, verbose: bool) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = File::options().create(true).append(true).open(path)?;
        self.log = Some(RunLog {
            path: path.to_path_buf(),
            file,
            partial: Vec::new(),
        });
        self.verbose = verbose;
        Ok(())
    }

    pub fn log_path(&self) -> Option<&Path> {
        self.log.as_ref().map(|l| l.path.as_path())
    }

    /// A detail for the run log only, kept with `-v`.
    pub fn debug(&mut self, line: impl std::fmt::Display) {
        if self.verbose {
            self.log_line("DEBUG", &line.to_string());
        }
    }

    /// A line for the run log only.
    pub fn log_line(&mut self, level: &str, text: &str) {
        if let Some(log) = &mut self.log {
            log.line(level, text);
        }
    }

    /// Full screen, where keys choose a machine and change its cores.
    pub fn is_tui(&self) -> bool {
        self.tui.is_some()
    }

    /// Draws again at the next chance, not after the usual wait.
    pub fn redraw_soon(&mut self) {
        self.last_draw = None;
    }

    /// True when [`Display::status`] would show something now: build the snapshot only then.
    pub fn due(&self, now: Instant) -> bool {
        match self.mode {
            Mode::Live | Mode::Tui => {
                !self.mid_line
                    && self
                        .last_draw
                        .is_none_or(|t| now.duration_since(t) >= REDRAW_EVERY)
            }
            Mode::Lines { every } => now.duration_since(self.last_summary) >= every,
            Mode::Off => false,
        }
    }

    /// Shows `snapshot`: redraws the live block, or prints a summary line when one is due.
    pub fn status(&mut self, snapshot: &Snapshot) {
        let now = Instant::now();
        if !self.due(now) {
            return;
        }
        if matches!(self.mode, Mode::Tui | Mode::Live) {
            self.publish(snapshot, now);
        }
        match self.mode {
            Mode::Tui => {
                let (columns, rows) = self.size.unwrap_or_else(terminal_size);
                if let Some(tui) = &mut self.tui {
                    if let Ok(bytes) = tui.draw(snapshot, columns, rows, self.style) {
                        let _ = self.out.write_all(&bytes);
                        let _ = self.out.flush();
                    }
                }
                self.last_draw = Some(now);
            }
            Mode::Live => {
                let (columns, rows) = self.size.unwrap_or_else(terminal_size);
                // One synchronized update, so the block never flickers (xs-rs does the same).
                let mut block = String::from("\x1b[?2026h");
                if self.drawn > 0 {
                    block.push_str(&format!("\x1b[{}F\x1b[J", self.drawn));
                    self.drawn = 0;
                }
                let lines = crate::view::render(snapshot, columns.saturating_sub(1), rows, self.style);
                for line in &lines {
                    block.push_str(line);
                    block.push_str("\x1b[K\n");
                }
                block.push_str("\x1b[?2026l");
                let _ = self.out.write_all(block.as_bytes());
                let _ = self.out.flush();
                self.drawn = lines.len();
                self.last_draw = Some(now);
            }
            Mode::Lines { .. } => {
                self.last_summary = now;
                let _ = writeln!(self, "{}", snapshot.summary_line());
            }
            Mode::Off => {}
        }
    }

    /// Removes the live block, leaving the log lines above it.
    pub fn erase(&mut self) {
        if self.drawn > 0 {
            let _ = write!(self.out, "\x1b[{}F\x1b[J", self.drawn);
            self.drawn = 0;
            // Draw again at the next chance.
            self.last_draw = None;
        }
    }
}

impl<W: Write> Write for Display<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let ends = buf.ends_with(b"\n");
        if let Some(tui) = &mut self.tui {
            // Lines go to the log box. A question steps out of the full screen to be answered.
            tui.record(&String::from_utf8_lossy(buf));
            if !tui.on_screen() {
                self.out.write_all(buf)?;
                if ends && self.mid_line {
                    // The answer is in: back to the full screen at once.
                    self.last_draw = None;
                }
            } else if !ends {
                let leave = tui.leave(crate::tui::REPLAY_QUESTION);
                self.out.write_all(leave.as_bytes())?;
                self.out.write_all(tui.partial().as_bytes())?;
                self.out.flush()?;
            }
        } else {
            self.erase();
            self.out.write_all(buf)?;
        }
        self.mid_line = !ends;
        if let Some(log) = &mut self.log {
            log.write(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

impl<W: Write> Drop for Display<W> {
    fn drop(&mut self) {
        if let Some(path) = &self.live {
            let _ = std::fs::remove_file(path);
        }
        if let Some(tui) = &mut self.tui {
            let _ = self.out.write_all(tui.leave(crate::tui::REPLAY_END).as_bytes());
            // Typing echoes again.
            crate::keys::restore();
        }
        self.erase();
        let _ = self.out.flush();
    }
}

/// The run log: `~/.local/state/xdis/logs/<run>.log`.
struct RunLog {
    path: PathBuf,
    file: File,
    partial: Vec<u8>,
}

impl RunLog {
    fn write(&mut self, buf: &[u8]) {
        self.partial.extend_from_slice(buf);
        while let Some(end) = self.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=end).collect();
            let text = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
            self.line("INFO", &text);
        }
    }

    fn line(&mut self, level: &str, text: &str) {
        let _ = writeln!(self.file, "{} {level:5} {text}", format_utc_ms(now_ms()));
    }
}

/// The terminal's columns and rows: stderr's, else `COLUMNS` and `LINES`, else 100 by 50.
pub(crate) fn terminal_size() -> (usize, usize) {
    if let Some((terminal_size::Width(w), terminal_size::Height(h))) =
        terminal_size::terminal_size_of(io::stderr())
    {
        return (usize::from(w), usize::from(h));
    }
    let var = |name: &str, default: usize| {
        std::env::var(name)
            .ok()
            .and_then(|c| c.parse::<usize>().ok())
            .filter(|c| *c >= 10)
            .unwrap_or(default)
    };
    (var("COLUMNS", 100), var("LINES", 50))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_published_frame_reads_back_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LIVE_FILE);
        let mut d = Display::test_tui(Vec::new());
        d.publish_to(path.clone());
        d.tui.as_mut().unwrap().record("one\ntwo\n");
        d.publish(&snapshot(), Instant::now());
        let frame: LiveFrame = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(frame.snapshot, snapshot());
        assert_eq!(frame.log, ["one", "two"]);
        // Not again within a second, and the file goes with the display.
        std::fs::remove_file(&path).unwrap();
        d.publish(&snapshot(), Instant::now());
        assert!(!path.exists());
        d.publish(&snapshot(), Instant::now() + PUBLISH_EVERY);
        assert!(path.exists());
        drop(d);
        assert!(!path.exists());
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            state: "Running",
            units_total: 10,
            units_settled: 5,
            units_failed: 1,
            pages_done: 120,
            bytes_before: 10 << 20,
            bytes_after: 6 << 20,
            workers: vec![
                WorkerRow {
                    name: "local".into(),
                    busy: 3,
                    slots: 4,
                    pages_per_min: 60.0,
                    ..Default::default()
                },
                WorkerRow {
                    name: "apollo".into(),
                    state: "connecting".into(),
                    busy: 0,
                    slots: 22,
                    pages_per_min: 0.0,
                    push_rate: Some(2048.0),
                    pull_rate: Some(0.0),
                    host: None,
                    selected: false,
                },
            ],
            units: vec![UnitRow {
                name: "Book.cbz".into(),
                phase: "encoding",
                done: 6,
                total: 12,
                ratio: Some(0.47),
                packed: None,
            }],
            questions: 1,
            elapsed: Duration::from_secs(75),
            eta: None,
            selected: None,
        }
    }

    #[test]
    fn the_block_has_the_run_each_machine_and_the_open_units() {
        let lines = snapshot().lines(100);
        let text = lines.join("\n");
        assert!(
            lines[0].starts_with("xdis · running · 0:01:15 elapsed · 1 question(s) waiting"),
            "{text}"
        );
        assert!(
            lines[1].contains("50.0%  5/10 archives · 1 failed · 120 pages"),
            "{text}"
        );
        assert_eq!(lines[2], "converted 10.0 MiB → 6.0 MiB (60.0%)");
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(" xdis  3/4 encoding · 60 pages/min")),
            "{text}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("── apollo · connecting ─")),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("6/12                   −53% encoding   Book.cbz")),
            "{text}"
        );
        assert!(snapshot().lines(30).iter().all(|l| crate::view::width(l) <= 30));
    }

    #[test]
    fn log_lines_scroll_above_the_live_block() {
        let mut d = Display::new(Vec::new(), Mode::Live);
        d.set_look(crate::view::Style::PLAIN, Some((101, 200)));
        d.status(&snapshot());
        let drawn = d.drawn;
        assert_eq!(drawn, snapshot().lines(100).len());
        writeln!(d, "converted a book").unwrap();
        let out = String::from_utf8(d.out.clone()).unwrap();
        // The block is drawn in one synchronized update, then erased before the log line.
        assert!(out.starts_with("\x1b[?2026hxdis · running"), "{out:?}");
        assert!(
            out.ends_with(&format!(
                "Book.cbz\x1b[K\n\x1b[?2026l\x1b[{drawn}F\x1b[Jconverted a book\n"
            )),
            "{out:?}"
        );
        // A prompt keeps the block away until its line ends.
        write!(d, "answer? ").unwrap();
        assert!(!d.due(Instant::now()));
        writeln!(d).unwrap();
        assert!(d.due(Instant::now()));
    }

    #[test]
    fn full_screen_keeps_lines_in_its_log_and_steps_out_for_a_question() {
        let mut d = Display::test_tui(Vec::new());
        d.set_look(crate::view::Style::PLAIN, Some((120, 40)));
        writeln!(d, "before the screen").unwrap();
        d.status(&snapshot());
        writeln!(d, "converted a book").unwrap();
        let out = String::from_utf8(d.out.clone()).unwrap();
        assert!(
            out.starts_with("before the screen\n\x1b[?2026h\x1b[?1049h"),
            "{out:?}"
        );
        assert!(!out.contains("converted a book"), "{out:?}");
        // A question: out of the alternate screen, the last lines, the question.
        d.out.clear();
        write!(d, "answer? ").unwrap();
        let out = String::from_utf8(d.out.clone()).unwrap();
        assert!(out.starts_with("\x1b[0m\x1b[?25h\x1b[?1049l"), "{out:?}");
        assert!(
            out.ends_with("before the screen\nconverted a book\nanswer? "),
            "{out:?}"
        );
        assert!(!d.due(Instant::now()));
        writeln!(d, "a").unwrap();
        assert!(d.due(Instant::now()));
        d.status(&snapshot());
        assert!(String::from_utf8(d.out.clone()).unwrap().contains("\x1b[?1049h"));
        // The end replays the log on the normal screen.
        d.out.clear();
        let Display { tui, .. } = &mut d;
        let end = tui.as_mut().unwrap().leave(crate::tui::REPLAY_END);
        assert!(end.ends_with("converted a book\nanswer? a\n"), "{end:?}");
    }

    #[test]
    fn pipes_get_a_summary_line_now_and_then() {
        let mut d = Display::new(
            Vec::new(),
            Mode::Lines {
                every: Duration::from_millis(0),
            },
        );
        d.status(&snapshot());
        let out = String::from_utf8(d.out.clone()).unwrap();
        assert_eq!(
            out,
            "Running: 5/10 archives (1 failed), 120 pages, 10.0 MiB → 6.0 MiB (60.0%); local 3/4 60/min, apollo 0/22 0/min\n"
        );
    }

    #[test]
    fn the_run_log_timestamps_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/run.log");
        let mut d = Display::new(
            Vec::new(),
            Mode::Lines {
                every: Duration::from_secs(10),
            },
        );
        d.log_to(&path, true).unwrap();
        write!(d, "one ").unwrap();
        writeln!(d, "line").unwrap();
        d.debug("a detail");
        let log = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(lines[0].ends_with(" INFO  one line"), "{log}");
        assert!(lines[1].ends_with(" DEBUG a detail"), "{log}");
    }

    #[test]
    fn the_meter_averages_over_its_window() {
        let mut m = Meter::new(Duration::from_secs(60));
        let now = m.started + Duration::from_secs(30);
        m.add(now, 60);
        assert!((m.per_sec(now) - 2.0).abs() < 1e-9);
        let later = m.started + Duration::from_secs(200);
        assert_eq!(m.per_sec(later), 0.0);
    }
}
