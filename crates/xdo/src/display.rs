//! What the coordinator shows (plan.md E10.1, E10.2): log lines, a live status block below them
//! when stderr is a terminal, a summary line every 10 s when it is not, and the run log.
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

use xdo_ledger::{format_utc_ms, now_ms};

/// How often the live block may be redrawn.
const REDRAW_EVERY: Duration = Duration::from_millis(200);
/// How often a summary line is printed when stderr is not a terminal.
const SUMMARY_EVERY: Duration = Duration::from_secs(10);
/// Open units shown in the live block; the rest are counted.
const UNIT_ROWS: usize = 8;

/// The run, as the display shows it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// Running, Draining or Aborting.
    pub state: &'static str,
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
}

#[derive(Debug, Clone, Default, PartialEq)]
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
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnitRow {
    pub name: String,
    pub phase: &'static str,
    /// Tasks (chunks of pages) done, of all of the archive's.
    pub done: usize,
    pub total: usize,
}

impl Snapshot {
    /// The live block, each line at most `width` characters.
    pub fn lines(&self, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let ratio = ratio(self.bytes_before, self.bytes_after);
        let failed = if self.units_failed > 0 {
            format!(", {} failed", self.units_failed)
        } else {
            String::new()
        };
        let counts = format!(
            " {}/{} archives{failed}  {} pages",
            self.units_settled, self.units_total, self.pages_done
        );
        let bar_width = width.saturating_sub(counts.chars().count() + 2).clamp(10, 40);
        lines.push(format!(
            "{}{counts}",
            bar(self.units_settled, self.units_total, bar_width)
        ));
        lines.push(format!(
            "converted: {} → {}{ratio}",
            human_bytes(self.bytes_before),
            human_bytes(self.bytes_after)
        ));
        let name_width = self
            .workers
            .iter()
            .map(|w| w.name.chars().count())
            .max()
            .unwrap_or(0);
        for w in &self.workers {
            let mut line = format!(
                "  {:name_width$}  {:>3}/{:<3} {:>6.1} pages/min",
                w.name, w.busy, w.slots, w.pages_per_min
            );
            if let (Some(push), Some(pull)) = (w.push_rate, w.pull_rate) {
                line.push_str(&format!(
                    "  push {}/s  pull {}/s",
                    human_bytes(push as u64),
                    human_bytes(pull as u64)
                ));
            }
            if !w.state.is_empty() {
                line.push_str(&format!("  ({})", w.state));
            }
            lines.push(line);
        }
        for u in self.units.iter().take(UNIT_ROWS) {
            lines.push(format!(
                "  {} {:>4}/{:<4} {:<9} {}",
                bar(u.done, u.total, 12),
                u.done,
                u.total,
                u.phase,
                u.name
            ));
        }
        if self.units.len() > UNIT_ROWS {
            lines.push(format!("  … and {} more open", self.units.len() - UNIT_ROWS));
        }
        let mut state = self.state.to_string();
        if self.questions > 0 {
            state.push_str(&format!(" — {} question(s) waiting", self.questions));
        }
        lines.push(state);
        lines.into_iter().map(|l| truncate(&l, width)).collect()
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

fn bar(done: usize, total: usize, width: usize) -> String {
    let filled = (done.min(total) * width).checked_div(total).unwrap_or(0);
    format!("[{}{}]", "#".repeat(filled), ".".repeat(width - filled))
}

fn truncate(line: &str, width: usize) -> String {
    if line.chars().count() <= width {
        line.to_string()
    } else {
        let mut s: String = line.chars().take(width.saturating_sub(1)).collect();
        s.push('…');
        s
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
    /// Redrawn in place below the log lines.
    Live,
    /// A summary line every `every`.
    Lines { every: Duration },
    /// Nothing (`xd` on a pipe, E13.5).
    Off,
}

impl Mode {
    /// Live when stderr is a terminal; `XDO_DISPLAY=live` or `XDO_DISPLAY=lines` decides instead,
    /// and `XDO_STATUS_INTERVAL` (seconds) sets how often a summary line is printed.
    pub fn from_env(quiet: bool) -> Mode {
        let every = std::env::var("XDO_STATUS_INTERVAL")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s > 0.0)
            .map_or(SUMMARY_EVERY, Duration::from_secs_f64);
        match std::env::var("XDO_DISPLAY").as_deref() {
            Ok("live") => Mode::Live,
            Ok("lines") => Mode::Lines { every },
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
        }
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

    /// True when [`Display::status`] would show something now: build the snapshot only then.
    pub fn due(&self, now: Instant) -> bool {
        match self.mode {
            Mode::Live => {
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
        match self.mode {
            Mode::Live => {
                self.erase();
                let width = terminal_width();
                let mut block = String::new();
                let lines = snapshot.lines(width);
                for line in &lines {
                    block.push_str(line);
                    block.push_str("\x1b[K\n");
                }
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
        self.erase();
        self.out.write_all(buf)?;
        self.mid_line = !buf.ends_with(b"\n");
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
        self.erase();
        let _ = self.out.flush();
    }
}

/// The run log: `~/.local/state/xdo/logs/<run>.log`.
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

/// The terminal's width: `COLUMNS`, else 100. (No ioctl: unsafe code is forbidden here.)
fn terminal_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse::<usize>().ok())
        .filter(|c| *c >= 20)
        .unwrap_or(100)
        .saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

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
                },
            ],
            units: vec![UnitRow {
                name: "Book.cbz".into(),
                phase: "encoding",
                done: 6,
                total: 12,
            }],
            questions: 1,
        }
    }

    #[test]
    fn the_block_has_a_row_per_worker_and_open_unit() {
        let lines = snapshot().lines(100);
        assert_eq!(lines.len(), 6, "{lines:#?}");
        assert!(lines[0].starts_with("[####") && lines[0].contains("5/10 archives, 1 failed  120 pages"));
        assert_eq!(lines[1], "converted: 10.0 MiB → 6.0 MiB (60.0%)");
        assert!(
            lines[2].contains("local") && lines[2].contains("3/4") && lines[2].contains("60.0 pages/min")
        );
        assert!(lines[3].contains("push 2.0 KiB/s") && lines[3].ends_with("(connecting)"));
        assert!(lines[4].contains("[######......]") && lines[4].ends_with("encoding  Book.cbz"));
        assert_eq!(lines[5], "Running — 1 question(s) waiting");
        assert!(snapshot().lines(30).iter().all(|l| l.chars().count() <= 30));
    }

    #[test]
    fn log_lines_scroll_above_the_live_block() {
        let mut d = Display::new(Vec::new(), Mode::Live);
        d.status(&snapshot());
        writeln!(d, "converted a book").unwrap();
        let out = String::from_utf8(d.out.clone()).unwrap();
        // Six lines drawn, then erased before the log line.
        assert!(
            out.contains("Running — 1 question(s) waiting\x1b[K\n\x1b[6F\x1b[Jconverted a book\n"),
            "{out:?}"
        );
        // A prompt keeps the block away until its line ends.
        write!(d, "answer? ").unwrap();
        assert!(!d.due(Instant::now()));
        writeln!(d).unwrap();
        assert!(d.due(Instant::now()));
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
