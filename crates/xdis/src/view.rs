//! The live view's look: greyscale text in shades, and thin pip-style `━` bars with half cells,
//! crimson where filled on a grey track. Temperatures go from green to red. Each machine gets a
//! btop-like panel: CPU history, a meter per CPU, temperatures, memory, network, disk and xdis's
//! own share. The bar glyphs and palette detection came from xs-rs's progress display.

use std::io::{self, IsTerminal};
use std::time::Duration;

use xdis_proto::HostStats;

use crate::display::{human_bytes, Snapshot, UnitRow, WorkerRow};

// ---------------------------------------------------------------- style

/// The colours a terminal takes: none (`NO_COLOR`, a pipe, `TERM=dumb`), the 16 basic ones, the
/// 256 of xterm-256color, or 24-bit (`COLORTERM=truecolor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Palette {
    None,
    Basic,
    Ansi256,
    TrueColor,
}

/// How lines are drawn: in which colours, and with Unicode glyphs or ASCII.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub palette: Palette,
    pub unicode: bool,
}

impl Style {
    /// Plain text with Unicode glyphs, for tests and logs.
    pub const PLAIN: Style = Style {
        palette: Palette::None,
        unicode: true,
    };

    /// What stderr's terminal can show.
    pub fn detect() -> Style {
        let term = std::env::var("TERM").unwrap_or_default();
        let palette = if !io::stderr().is_terminal()
            || term == "dumb"
            || std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
        {
            Palette::None
        } else {
            let colorterm = std::env::var("COLORTERM")
                .unwrap_or_default()
                .to_ascii_lowercase();
            if colorterm == "truecolor" || colorterm == "24bit" {
                Palette::TrueColor
            } else if term.contains("256") || term.contains("direct") {
                Palette::Ansi256
            } else {
                Palette::Basic
            }
        };
        // The first locale variable that is set decides; none set means a modern terminal.
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .find(|v| !v.is_empty());
        let unicode = locale.is_none_or(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("utf-8") || l.contains("utf8")
        });
        Style { palette, unicode }
    }
}

type Rgb = (u8, u8, u8);

/// Greyscale, in shades, except for the bars (asked 2026-12-08: "remove almost all color and make
/// it greyscale, except for progress/activity/temperature bars that are crimson red", "use
/// different shades of grey"). Temperatures go from green to red.
const CRIMSON: Rgb = (220, 20, 60);
/// pip's bar track (rich's `bar.back`, grey23): the bars are thin lines, coloured where filled.
const TRACK: Rgb = (58, 58, 58);
const RULE: Rgb = (84, 84, 84);
const DIM: Rgb = (122, 122, 122);
const RATE: Rgb = (160, 160, 160);
const SIZE: Rgb = (178, 178, 178);
const TIME: Rgb = (192, 192, 192);
const PLAIN: Rgb = (208, 208, 208);
const LIVE: Rgb = (242, 242, 242);
/// Temperatures: cool green, amber, hot red.
const COOL: Rgb = (64, 200, 96);
const WARM: Rgb = (232, 176, 32);
const HOT: Rgb = (224, 24, 40);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Ink {
    Plain,
    Dim,
    /// Rules and box borders.
    Rule,
    /// A machine's name, xdis's own CPUs.
    Live,
    /// A bar's filled part: progress, load, activity.
    Fill,
    /// A full progress bar.
    Done,
    /// Packing's progress bar, green.
    Pack,
    /// A bar's track.
    Track,
    Size,
    Rate,
    Time,
    Failed,
    /// How loaded something is, 0-100, as a number: brighter grey when higher.
    Level(u8),
    /// How hot a sensor is, 0-100: green, then amber, then red.
    Heat(u8),
}

fn blend(from: Rgb, to: Rgb, amount: f32) -> Rgb {
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * amount).round() as u8;
    (mix(from.0, to.0), mix(from.1, to.1), mix(from.2, to.2))
}

fn level_rgb(level: u8) -> Rgb {
    blend(DIM, LIVE, f32::from(level.min(100)) / 100.0)
}

fn heat_rgb(heat: u8) -> Rgb {
    let h = f32::from(heat.min(100));
    if h <= 50.0 {
        blend(COOL, WARM, h / 50.0)
    } else {
        blend(WARM, HOT, (h - 50.0) / 50.0)
    }
}

/// The xterm-256 colour nearest `rgb`: from the 6x6x6 cube or the grey ramp.
fn nearest_256((r, g, b): Rgb) -> u8 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let level = |v: u8| {
        (0..6)
            .min_by_key(|&i| (LEVELS[i] - i32::from(v)).abs())
            .unwrap_or(0)
    };
    let (ri, gi, bi) = (level(r), level(g), level(b));
    let cube = (LEVELS[ri], LEVELS[gi], LEVELS[bi]);
    let average = (i32::from(r) + i32::from(g) + i32::from(b)) / 3;
    let grey_index = ((average - 8).max(0) / 10).min(23);
    let grey = 8 + grey_index * 10;
    let distance = |(cr, cg, cb): (i32, i32, i32)| {
        (cr - i32::from(r)).pow(2) + (cg - i32::from(g)).pow(2) + (cb - i32::from(b)).pow(2)
    };
    if distance((grey, grey, grey)) < distance(cube) {
        232 + grey_index as u8
    } else {
        16 + 36 * ri as u8 + 6 * gi as u8 + bi as u8
    }
}

impl Ink {
    fn sgr(self, palette: Palette) -> Option<String> {
        if palette == Palette::None {
            return None;
        }
        let (rgb, basic) = match self {
            Ink::Plain => return None,
            Ink::Dim => return Some("2".into()),
            Ink::Rule => (RULE, "90"),
            Ink::Live => (LIVE, "97"),
            Ink::Fill | Ink::Done => (CRIMSON, "31"),
            Ink::Pack => (COOL, "32"),
            Ink::Track => (TRACK, "90"),
            Ink::Size => (SIZE, "37"),
            Ink::Rate => (RATE, "37"),
            Ink::Time => (TIME, "37"),
            Ink::Failed => return Some(format!("1;{}", Ink::Live.sgr(palette)?)),
            Ink::Level(l) => (level_rgb(l), if l >= 80 { "97" } else { "37" }),
            Ink::Heat(h) => (
                heat_rgb(h),
                match h {
                    0..=49 => "32",
                    50..=79 => "33",
                    _ => "31",
                },
            ),
        };
        Some(match palette {
            Palette::Basic => basic.to_string(),
            Palette::Ansi256 => format!("38;5;{}", nearest_256(rgb)),
            _ => format!("38;2;{};{};{}", rgb.0, rgb.1, rgb.2),
        })
    }
}

impl Ink {
    /// The colour on the TUI's black background, always 24-bit.
    pub(crate) fn tui(self) -> ratatui::style::Style {
        use ratatui::style::{Color, Modifier};
        let rgb = |(r, g, b): Rgb| Color::Rgb(r, g, b);
        let base = ratatui::style::Style::new().bg(Color::Black);
        match self {
            Ink::Plain => base.fg(rgb(PLAIN)),
            Ink::Dim => base.fg(rgb(DIM)),
            Ink::Rule => base.fg(rgb(RULE)),
            Ink::Live => base.fg(rgb(LIVE)),
            Ink::Fill | Ink::Done => base.fg(rgb(CRIMSON)),
            Ink::Pack => base.fg(rgb(COOL)),
            Ink::Track => base.fg(rgb(TRACK)),
            Ink::Size => base.fg(rgb(SIZE)),
            Ink::Rate => base.fg(rgb(RATE)),
            Ink::Time => base.fg(rgb(TIME)),
            Ink::Failed => base.fg(rgb(LIVE)).add_modifier(Modifier::BOLD),
            Ink::Level(l) => base.fg(rgb(level_rgb(l))),
            Ink::Heat(h) => base.fg(rgb(heat_rgb(h))),
        }
    }
}

/// Columns a character takes: 0 for controls and combining marks, 2 for wide CJK and emoji.
fn char_width(c: char) -> usize {
    let code = c as u32;
    if code < 0x20
        || (0x7f..0xa0).contains(&code)
        || (0x300..0x370).contains(&code)
        || (0x200b..0x2010).contains(&code)
    {
        return 0;
    }
    let wide = (0x1100..=0x115f).contains(&code)
        || (0x2e80..=0xa4cf).contains(&code)
        || (0xac00..=0xd7a3).contains(&code)
        || (0xf900..=0xfaff).contains(&code)
        || (0xfe30..=0xfe4f).contains(&code)
        || (0xff00..=0xff60).contains(&code)
        || (0xffe0..=0xffe6).contains(&code)
        || (0x1f300..=0x1f64f).contains(&code)
        || (0x1f900..=0x1f9ff).contains(&code)
        || (0x20000..=0x3fffd).contains(&code);
    if wide {
        2
    } else {
        1
    }
}

pub fn width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// The start of `text` that fits `columns`.
fn clip(text: &str, columns: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for c in text.chars() {
        let w = char_width(c);
        if used + w > columns {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

/// A line as coloured runs, measured and clipped by its text alone.
#[derive(Default, Debug, Clone)]
pub(crate) struct Line(pub(crate) Vec<(Ink, String)>);

impl Line {
    pub(crate) fn push(&mut self, ink: Ink, text: impl Into<String>) -> &mut Self {
        let text = text.into();
        if !text.is_empty() {
            match self.0.last_mut() {
                Some((last, run)) if *last == ink => run.push_str(&text),
                _ => self.0.push((ink, text)),
            }
        }
        self
    }

    pub(crate) fn width(&self) -> usize {
        self.0.iter().map(|(_, t)| width(t)).sum()
    }

    /// The line for ratatui.
    pub(crate) fn tui(&self) -> ratatui::text::Line<'static> {
        ratatui::text::Line::from(
            self.0
                .iter()
                .map(|(ink, text)| ratatui::text::Span::styled(text.clone(), ink.tui()))
                .collect::<Vec<_>>(),
        )
    }

    /// The line in `palette`, cut to `columns`; a cut line ends with `…`.
    fn render(&self, palette: Palette, columns: usize, unicode: bool) -> String {
        let cut = self.width() > columns;
        let room = if cut { columns.saturating_sub(1) } else { columns };
        let mut out = String::new();
        let mut used = 0;
        for (ink, text) in &self.0 {
            let left = room - used;
            if left == 0 {
                break;
            }
            let text = if width(text) > left {
                clip(text, left)
            } else {
                text.clone()
            };
            used += width(&text);
            match ink.sgr(palette) {
                Some(sgr) => out.push_str(&format!("\x1b[{sgr}m{text}\x1b[0m")),
                None => out.push_str(&text),
            }
        }
        if cut {
            out.push_str(if unicode { "…" } else { "~" });
        }
        out
    }
}

/// A progress bar `w` columns wide, pip's: `━` runs, crimson on a grey track, with a half cell at
/// the edge. Without colour the track needs other glyphs to show.
pub(crate) fn push_bar(line: &mut Line, frac: f64, w: usize, style: Style) {
    push_bar_in(line, frac, w, style, None);
}

/// [`push_bar`] in `ink` (crimson when `None`).
pub(crate) fn push_bar_in(line: &mut Line, frac: f64, w: usize, style: Style, ink: Option<Ink>) {
    let frac = if frac.is_finite() {
        frac.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if style.palette == Palette::None || !style.unicode {
        let full = (frac * w as f64) as usize;
        let (on, edge, off) = if style.unicode {
            ("━", "╸", "─")
        } else {
            ("#", ">", "-")
        };
        let mut text = on.repeat(full);
        if full < w {
            text.push_str(edge);
            text.push_str(&off.repeat(w - full - 1));
        }
        line.push(Ink::Plain, text);
        return;
    }
    let halves = (frac * w as f64 * 2.0) as usize;
    let (full, half) = (halves / 2, halves % 2);
    let ink = ink.unwrap_or(if frac >= 1.0 { Ink::Done } else { Ink::Fill });
    line.push(ink, "━".repeat(full));
    if half == 1 {
        line.push(ink, "╸");
    }
    let mut rest = w.saturating_sub(full + half);
    if rest > 0 && half == 0 && full > 0 {
        line.push(Ink::Track, "╺");
        rest -= 1;
    }
    line.push(Ink::Track, "━".repeat(rest));
}

/// A load meter, pip-style like the progress bar: a thin line, crimson where filled, grey after.
pub(crate) fn push_meter(line: &mut Line, percent: u8, w: usize, style: Style) {
    let percent = percent.min(100);
    if style.palette == Palette::None || !style.unicode {
        let full = (usize::from(percent) * w).div_ceil(100).min(w);
        let (on, off) = if style.unicode { ("━", "─") } else { ("#", "-") };
        line.push(Ink::Plain, format!("{}{}", on.repeat(full), off.repeat(w - full)));
        return;
    }
    let halves = (usize::from(percent) * w * 2).div_ceil(100).min(w * 2);
    let (full, half) = (halves / 2, halves % 2);
    let ink = Ink::Fill;
    line.push(ink, "━".repeat(full));
    if half == 1 {
        line.push(ink, "╸");
    }
    let mut rest = w - full - half;
    if rest > 0 && half == 0 && full > 0 {
        line.push(Ink::Track, "╺");
        rest -= 1;
    }
    line.push(Ink::Track, "━".repeat(rest));
}

/// The last `w` values (0-100) as a fine braille line, one to four dots high, green when light
/// to red when full; an idle moment is a grey baseline.
pub(crate) fn push_sparkline(line: &mut Line, values: &[u8], w: usize, style: Style) {
    const DOTS: [&str; 5] = ["⣀", "⣀", "⣤", "⣶", "⣿"];
    const ASCII: [&str; 5] = ["_", ".", ":", "=", "#"];
    let glyphs = if style.unicode { &DOTS } else { &ASCII };
    let shown = &values[values.len().saturating_sub(w)..];
    line.push(Ink::Plain, " ".repeat(w - shown.len()));
    for &v in shown {
        let step = (usize::from(v.min(100)) * 4 + 50) / 100;
        line.push(
            if step == 0 {
                Ink::Track
            } else {
                Ink::Heat(v.min(100))
            },
            glyphs[step],
        );
    }
}

/// A rule across `w` columns with a title: `── title ─────`.
fn rule(title: Line, w: usize, style: Style) -> Line {
    let dash = if style.unicode { "─" } else { "-" };
    let mut line = Line::default();
    line.push(Ink::Rule, dash.repeat(2)).push(Ink::Plain, " ");
    for (ink, text) in title.0 {
        line.push(ink, text);
    }
    line.push(Ink::Plain, " ");
    let rest = w.saturating_sub(line.width());
    line.push(Ink::Rule, dash.repeat(rest));
    line
}

// ---------------------------------------------------------------- formatting

/// `1:02:03`, or `2d 01:02:03` past a day.
pub fn hms(d: Duration) -> String {
    let s = d.as_secs();
    let (days, h, m, sec) = (s / 86_400, s / 3600 % 24, s / 60 % 60, s % 60);
    if days > 0 {
        format!("{days}d {h:02}:{m:02}:{sec:02}")
    } else {
        format!("{h}:{m:02}:{sec:02}")
    }
}

/// `2d 10h`, `6h 27m`, `12m`.
pub(crate) fn uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// `31.0/61.9 GiB`, one unit when both share it, as xs-rs shows sizes.
pub(crate) fn size_pair(done: u64, total: u64) -> String {
    let (done, total) = (human_bytes(done), human_bytes(total));
    match (done.split_once(' '), total.split_once(' ')) {
        (Some((d, a)), Some((t, b))) if a == b => format!("{d}/{t} {b}"),
        _ => format!("{done}/{total}"),
    }
}

pub(crate) fn rate(bytes_per_sec: u64) -> String {
    format!("{}/s", human_bytes(bytes_per_sec))
}

/// `8-15,24-31`.
fn cpu_list(cpus: &[u16]) -> String {
    let as_usize: Vec<usize> = cpus.iter().map(|&c| usize::from(c)).collect();
    crate::cpus::list(&as_usize)
}

pub(crate) fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The CPU model without the marketing: "AMD Ryzen 9 7950X".
pub(crate) fn short_cpu(model: &str) -> String {
    let cut = [
        " 16-Core",
        " 12-Core",
        " 8-Core",
        " 6-Core",
        " Processor",
        " CPU @",
    ]
    .iter()
    .filter_map(|m| model.find(m))
    .min()
    .unwrap_or(model.len());
    model[..cut].trim().to_string()
}

// ---------------------------------------------------------------- the view

/// How much of each machine panel is shown, most first; the first that fits the screen wins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Detail {
    /// Everything, with a meter per CPU.
    Full,
    /// Without the per-CPU meters.
    NoCores,
    /// One line per machine.
    Compact,
}

/// The live block for `snapshot`, at most `columns` wide and, when it can be, fewer than `rows`
/// lines, rendered in `style`.
pub fn render(snapshot: &Snapshot, columns: usize, rows: usize, style: Style) -> Vec<String> {
    let columns = columns.max(20);
    let mut lines = Vec::new();
    for detail in [Detail::Full, Detail::NoCores, Detail::Compact] {
        lines = build(snapshot, columns, detail, UNIT_ROWS, style);
        if lines.len() < rows {
            break;
        }
    }
    if lines.len() >= rows {
        // Fewer open archives, down to none.
        let over = lines.len() + 1 - rows;
        let units = UNIT_ROWS.saturating_sub(over);
        lines = build(snapshot, columns, Detail::Compact, units, style);
    }
    lines
        .iter()
        .map(|l| l.render(style.palette, columns, style.unicode))
        .collect()
}

/// Open archives shown at most; the rest are counted.
const UNIT_ROWS: usize = 8;

/// The run: state, times, the progress bar and counts, and the bytes converted.
pub(crate) fn header(s: &Snapshot, w: usize, style: Style) -> Vec<Line> {
    let dot = if style.unicode { " · " } else { " - " };
    let mut out = Vec::new();

    // The run: state, time, archives.
    let mut head = Line::default();
    head.push(Ink::Live, "xdis")
        .push(Ink::Dim, dot)
        .push(Ink::Plain, s.state.to_lowercase());
    if s.elapsed > Duration::ZERO {
        head.push(Ink::Dim, dot)
            .push(Ink::Time, hms(s.elapsed))
            .push(Ink::Dim, " elapsed");
    }
    if let Some(eta) = s.eta {
        head.push(Ink::Dim, dot)
            .push(Ink::Dim, "eta ")
            .push(Ink::Time, hms(eta));
    }
    if s.questions > 0 {
        head.push(Ink::Dim, dot)
            .push(Ink::Failed, format!("{} question(s) waiting", s.questions));
    }
    if s.selected.is_some() {
        let (lr, ud) = if style.unicode {
            ("←→", "↑↓")
        } else {
            ("tab", "+/-")
        };
        head.push(Ink::Dim, dot)
            .push(Ink::Plain, lr)
            .push(Ink::Dim, " machine  ")
            .push(Ink::Plain, ud)
            .push(Ink::Dim, " cores");
    }
    out.push(head);

    let frac = if s.units_total == 0 {
        0.0
    } else {
        s.units_settled as f64 / s.units_total as f64
    };
    let mut counts = Line::default();
    counts
        .push(Ink::Fill, format!(" {:>5.1}%", frac * 100.0))
        .push(Ink::Plain, "  ")
        .push(
            Ink::Plain,
            format!("{}/{}", thousands(s.units_settled), thousands(s.units_total)),
        )
        .push(Ink::Dim, " archives");
    if s.units_failed > 0 {
        counts
            .push(Ink::Dim, dot)
            .push(Ink::Failed, format!("{} failed", thousands(s.units_failed)));
    }
    counts
        .push(Ink::Dim, dot)
        .push(Ink::Plain, thousands(s.pages_done as usize))
        .push(Ink::Dim, " pages");
    let mut progress = Line::default();
    let bar_w = w.saturating_sub(counts.width() + 1).clamp(10, 60);
    push_bar(&mut progress, frac, bar_w, style);
    for (ink, text) in counts.0 {
        progress.push(ink, text);
    }
    out.push(progress);

    let mut converted = Line::default();
    converted
        .push(Ink::Dim, "converted ")
        .push(Ink::Size, human_bytes(s.bytes_before))
        .push(Ink::Dim, if style.unicode { " → " } else { " -> " })
        .push(Ink::Size, human_bytes(s.bytes_after));
    if s.bytes_before > 0 {
        converted.push(
            Ink::Dim,
            format!(" ({:.1}%)", s.bytes_after as f64 * 100.0 / s.bytes_before as f64),
        );
    }
    out.push(converted);
    out
}

fn build(s: &Snapshot, w: usize, detail: Detail, unit_rows: usize, style: Style) -> Vec<Line> {
    let mut out = header(s, w, style);

    // A panel per machine.
    for worker in &s.workers {
        if detail == Detail::Compact {
            out.push(compact_worker(worker, style));
        } else {
            out.push(Line::default());
            out.extend(panel(worker, w, detail, style));
        }
    }

    // The archives being worked on.
    if !s.units.is_empty() && unit_rows > 0 {
        if detail != Detail::Compact {
            out.push(Line::default());
            let mut title = Line::default();
            title.push(Ink::Plain, "open archives");
            out.push(rule(title, w, style));
        }
        if detail != Detail::Compact {
            out.push(unit_heading());
        }
        for u in s.units.iter().take(unit_rows) {
            out.push(unit_row(u, style));
        }
        if s.units.len() > unit_rows {
            let mut more = Line::default();
            more.push(
                Ink::Dim,
                format!(
                    "  {} and {} more open",
                    if style.unicode { "…" } else { "..." },
                    s.units.len() - unit_rows
                ),
            );
            out.push(more);
        }
    }
    out
}

pub(crate) fn unit_row(u: &UnitRow, style: Style) -> Line {
    let mut line = Line::default();
    line.push(Ink::Plain, "  ");
    let frac = if u.total == 0 {
        0.0
    } else {
        u.done as f64 / u.total as f64
    };
    push_bar(&mut line, frac, 16, style);
    line.push(Ink::Plain, format!(" {:>5}/{:<5} ", u.done, u.total));
    // Packing, in green: a bare track (or nothing, without colour) until it starts.
    match u.packed {
        Some(p) => {
            push_bar_in(&mut line, p, 8, style, Some(Ink::Pack));
            line.push(Ink::Pack, format!(" {:>3.0}%", p * 100.0));
        }
        None if style.palette != Palette::None && style.unicode => {
            line.push(Ink::Track, "━".repeat(8)).push(Ink::Plain, "     ");
        }
        None => {
            line.push(Ink::Plain, " ".repeat(13));
        }
    }
    // What the pages encoded so far saved.
    match u.ratio {
        Some(r) => line.push(Ink::Size, format!(" {:>5}", saving(r, style))),
        None => line.push(Ink::Dim, format!(" {:>5}", "")),
    };
    line.push(Ink::Plain, " ")
        .push(Ink::Dim, format!("{:<10} ", u.phase))
        .push(Ink::Plain, u.name.clone());
    line
}

/// The heading over [`unit_row`]s.
pub(crate) fn unit_heading() -> Line {
    let mut line = Line::default();
    line.push(
        Ink::Dim,
        format!(
            "  {:<16}{:^13}{:<13} {:>5} {:<10} archive",
            "encoded", "chunks", "packed", "saved", "phase"
        ),
    );
    line
}

/// How much smaller, `−53%` (or `+4%` when larger), from the new size as a fraction of the old.
pub(crate) fn saving(ratio: f64, style: Style) -> String {
    let change = (ratio - 1.0) * 100.0;
    if change.round() == 0.0 {
        "0%".into()
    } else if change < 0.0 {
        format!("{}{:.0}%", if style.unicode { "−" } else { "-" }, -change)
    } else {
        format!("+{change:.0}%")
    }
}

/// xdis's share of a machine: slots, pages, transfers.
fn xdis_line(wk: &WorkerRow, host: Option<&HostStats>, style: Style) -> Line {
    let dot = if style.unicode { " · " } else { " - " };
    let mut line = Line::default();
    line.push(Ink::Dim, " xdis  ")
        .push(Ink::Plain, format!("{}/{}", wk.busy, wk.slots))
        .push(Ink::Dim, " encoding");
    if let Some(h) = host.filter(|h| h.cores_total > 0) {
        line.push(Ink::Dim, dot)
            .push(Ink::Live, h.cores.to_string())
            .push(Ink::Dim, format!("/{} cores", h.cores_total));
    }
    line.push(Ink::Dim, dot)
        .push(Ink::Rate, format!("{:.0}", wk.pages_per_min))
        .push(Ink::Dim, " pages/min");
    if let (Some(push), Some(pull)) = (wk.push_rate, wk.pull_rate) {
        line.push(Ink::Dim, dot)
            .push(Ink::Dim, "push ")
            .push(Ink::Rate, rate(push as u64))
            .push(Ink::Dim, dot)
            .push(Ink::Dim, "pull ")
            .push(Ink::Rate, rate(pull as u64));
    }
    if let Some(h) = host {
        if !h.allowed.is_empty() && h.allowed.len() < h.cpus.len() {
            line.push(Ink::Dim, dot)
                .push(Ink::Dim, "on CPUs ")
                .push(Ink::Live, cpu_list(&h.allowed));
        }
    }
    line
}

/// How hot a sensor is on a 0-100 scale, from where its kind runs cool to its limit.
pub(crate) fn heat(label: &str, celsius: f32) -> u8 {
    let (cool, limit) = match label {
        "cpu" => (50.0, 95.0),
        l if l.starts_with("ccd") => (50.0, 95.0),
        "gpu" => (50.0, 100.0),
        l if l.starts_with("nvme") => (40.0, 80.0),
        "dimm" => (40.0, 85.0),
        "hdd" => (30.0, 55.0),
        _ => (45.0, 100.0),
    };
    ((celsius - cool) / (limit - cool) * 100.0).clamp(0.0, 100.0) as u8
}

pub(crate) fn push_temp(line: &mut Line, label: &str, celsius: f32, style: Style) {
    line.push(Ink::Heat(heat(label, celsius)), format!("{celsius:.0}"))
        .push(Ink::Dim, if style.unicode { "°" } else { "C" });
}

pub(crate) fn average(cpus: &[u8]) -> u8 {
    (cpus.iter().map(|&c| usize::from(c)).sum::<usize>() / cpus.len().max(1)) as u8
}

fn panel(wk: &WorkerRow, w: usize, detail: Detail, style: Style) -> Vec<Line> {
    let (title, body) = panel_parts(wk, w, detail, style);
    let mut out = vec![rule(title, w, style)];
    out.extend(body);
    out
}

/// A machine's panel: its title, and its lines `w` columns wide.
pub(crate) fn panel_parts(wk: &WorkerRow, w: usize, detail: Detail, style: Style) -> (Line, Vec<Line>) {
    let dot = if style.unicode { " · " } else { " - " };
    let mut out = Vec::new();
    let mut title = Line::default();
    if wk.selected {
        title.push(Ink::Fill, if style.unicode { "▸ " } else { "> " });
    }
    title.push(Ink::Live, wk.name.clone());
    if let Some(cpu) = wk.host.as_ref().and_then(|h| h.cpu.as_deref()) {
        title.push(Ink::Dim, dot).push(Ink::Plain, short_cpu(cpu));
    }
    if let Some(h) = &wk.host {
        let h = &h.stats;
        title
            .push(Ink::Dim, dot)
            .push(Ink::Plain, h.cpus.len().to_string())
            .push(Ink::Dim, " threads")
            .push(Ink::Dim, dot)
            .push(Ink::Dim, "up ")
            .push(Ink::Time, uptime(h.uptime_secs));
        if h.procs_total > 0 {
            title
                .push(Ink::Dim, dot)
                .push(Ink::Plain, format!("{}/{}", h.procs_running, h.procs_total))
                .push(Ink::Dim, " tasks");
        }
    }
    if !wk.state.is_empty() {
        title.push(Ink::Dim, dot).push(Ink::Size, wk.state.clone());
    }

    let Some(host) = &wk.host else {
        out.push(xdis_line(wk, None, style));
        return (title, out);
    };
    let h = &host.stats;
    let avg = average(&h.cpus);

    // CPU: history, now, clock, load, pressure stall.
    let mut tail = Line::default();
    tail.push(Ink::Level(avg), format!(" {avg:>3}%"));
    if let Some(mhz) = h.mhz {
        tail.push(Ink::Plain, format!(" {:.2}", f64::from(mhz) / 1000.0))
            .push(Ink::Dim, "GHz");
    }
    if let Some(watts) = h.cpu_watts {
        tail.push(Ink::Plain, format!(" {watts:.0}")).push(Ink::Dim, "W");
    }
    tail.push(Ink::Dim, "  load ").push(
        Ink::Plain,
        format!("{:.1} {:.1} {:.1}", h.load[0], h.load[1], h.load[2]),
    );
    if let Some([cpu, mem, io]) = h.psi {
        tail.push(Ink::Dim, "  stall ");
        for (name, v) in [("cpu", cpu), ("mem", mem), ("io", io)] {
            tail.push(Ink::Dim, format!("{name} "))
                .push(Ink::Level(v.min(100.0) as u8), format!("{v:.0}%"))
                .push(Ink::Plain, " ");
        }
    }
    let mut cpu = Line::default();
    cpu.push(Ink::Dim, " cpu  ");
    let spark_w = w.saturating_sub(cpu.width() + tail.width() + 1).clamp(8, 120);
    push_sparkline(&mut cpu, &host.history, spark_w, style);
    for (ink, text) in tail.0 {
        cpu.push(ink, text);
    }
    out.push(cpu);

    // Every temperature, hottest of a kind with how many it stands for.
    if !h.temps.is_empty() {
        let mut temp = Line::default();
        temp.push(Ink::Dim, " temp");
        let mut last_kind = "";
        for t in &h.temps {
            let kind = if t.label.starts_with("ccd") {
                "ccd"
            } else if t.label.starts_with("nvme") {
                "nvme"
            } else {
                t.label.as_str()
            };
            if kind == last_kind {
                temp.push(Ink::Plain, " ");
            } else {
                temp.push(Ink::Plain, "  ");
                temp.push(Ink::Dim, format!("{kind} "));
            }
            last_kind = kind;
            push_temp(&mut temp, &t.label, t.celsius, style);
            if t.count > 1 {
                temp.push(Ink::Dim, format!(" of {}", t.count));
            }
        }
        out.push(temp);
    }

    if detail == Detail::Full {
        out.extend(core_grid(h, w, style));
    }

    // Memory: used, cache, ZFS ARC, swap.
    let used = h.mem_total.saturating_sub(h.mem_available);
    let mem_pct = used.saturating_mul(100).checked_div(h.mem_total).unwrap_or(0) as u8;
    let mut mem = Line::default();
    mem.push(Ink::Dim, " mem  ");
    push_meter(&mut mem, mem_pct, 16, style);
    mem.push(Ink::Level(mem_pct), format!(" {mem_pct:>3}% "))
        .push(Ink::Size, size_pair(used, h.mem_total));
    if h.mem_cached > 0 {
        mem.push(Ink::Dim, "  cache ")
            .push(Ink::Size, human_bytes(h.mem_cached));
    }
    if let Some(arc) = h.zfs_arc {
        mem.push(Ink::Dim, "  arc ").push(Ink::Size, human_bytes(arc));
    }
    if h.swap_total > 0 {
        let swap_used = h.swap_total.saturating_sub(h.swap_free);
        let swap_pct = (swap_used * 100).checked_div(h.swap_total).unwrap_or(0) as u8;
        mem.push(Ink::Dim, "  swap ")
            .push(Ink::Level(swap_pct), size_pair(swap_used, h.swap_total));
    }
    out.push(mem);

    // Network and disks: totals, the busiest interface and disk.
    let (down, up) = if style.unicode {
        ("↓", "↑")
    } else {
        ("in ", "out ")
    };
    let mut io = Line::default();
    io.push(Ink::Dim, " net  ")
        .push(Ink::Dim, down)
        .push(Ink::Rate, rate(h.net_rx))
        .push(Ink::Dim, " ")
        .push(Ink::Dim, up)
        .push(Ink::Rate, rate(h.net_tx));
    if let Some(n) = &h.top_net {
        io.push(Ink::Dim, " (").push(Ink::Plain, n.name.clone());
        if let Some(mbps) = n.mbps {
            let speed = if mbps >= 1000 && mbps % 1000 == 0 {
                format!("{}G", mbps / 1000)
            } else if mbps >= 1000 {
                format!("{:.1}G", f64::from(mbps) / 1000.0)
            } else {
                format!("{mbps}M")
            };
            io.push(Ink::Dim, format!(" {speed}"));
        }
        io.push(Ink::Dim, ")");
    }
    io.push(Ink::Dim, "   disk  r ")
        .push(Ink::Rate, rate(h.disk_read))
        .push(Ink::Dim, " w ")
        .push(Ink::Rate, rate(h.disk_write));
    if let Some(d) = &h.top_disk {
        io.push(Ink::Dim, "  busiest ")
            .push(Ink::Plain, d.name.clone())
            .push(Ink::Plain, " ")
            .push(Ink::Level(d.busy), format!("{}%", d.busy));
        if h.disks > 1 {
            io.push(Ink::Dim, format!(" of {}", h.disks));
        }
    }
    out.push(io);

    out.push(xdis_line(wk, Some(h), style));
    (title, out)
}

/// A meter per CPU, btop's grid: numbered down the columns, each with its use and clock. xdis's
/// own CPUs have bright numbers.
fn core_grid(h: &HostStats, w: usize, style: Style) -> Vec<Line> {
    let n = h.cpus.len();
    if n == 0 {
        return Vec::new();
    }
    const METER: usize = 5;
    const GAP: usize = 2;
    let clocks = h.cpu_mhz.len() == n;
    // " 12 ━━━━━ 45% 5.1"
    let cell = 4 + METER + 4 + if clocks { 4 } else { 0 };
    let fit = ((w.saturating_sub(1) + GAP) / (cell + GAP)).clamp(1, 16);
    let rows = n.div_ceil(fit);
    let cols = n.div_ceil(rows);
    let all_allowed = h.allowed.is_empty() || h.allowed.len() >= n;
    let mut out = Vec::new();
    for r in 0..rows {
        let mut line = Line::default();
        line.push(Ink::Plain, " ");
        for c in 0..cols {
            let i = c * rows + r;
            let Some(&pct) = h.cpus.get(i) else {
                continue;
            };
            if c > 0 {
                line.push(Ink::Plain, " ".repeat(GAP));
            }
            let mine = all_allowed || h.allowed.contains(&(i as u16));
            line.push(
                if mine && !all_allowed {
                    Ink::Live
                } else if mine {
                    Ink::Plain
                } else {
                    Ink::Dim
                },
                format!("{i:>3} "),
            );
            push_meter(&mut line, pct, METER, style);
            line.push(Ink::Level(pct), format!("{pct:>3}%"));
            if clocks {
                line.push(Ink::Dim, format!(" {:.1}", f64::from(h.cpu_mhz[i]) / 1000.0));
            }
        }
        out.push(line);
    }
    out
}

pub(crate) fn compact_worker(wk: &WorkerRow, style: Style) -> Line {
    let mut line = Line::default();
    line.push(Ink::Live, format!("  {:<8}", wk.name));
    if let Some(host) = &wk.host {
        let h = &host.stats;
        let avg = average(&h.cpus);
        line.push(Ink::Dim, " cpu ")
            .push(Ink::Level(avg), format!("{avg:>3}%"));
        if let Some(t) = h.temps.first() {
            line.push(Ink::Plain, " ");
            push_temp(&mut line, &t.label, t.celsius, style);
        }
        let used = h.mem_total.saturating_sub(h.mem_available);
        let pct = (used * 100).checked_div(h.mem_total).unwrap_or(0) as u8;
        line.push(Ink::Dim, " mem ")
            .push(Ink::Level(pct), format!("{pct:>3}%"));
        if let Some([_, _, io]) = h.psi {
            line.push(Ink::Dim, " io stall ")
                .push(Ink::Level(io.min(100.0) as u8), format!("{io:.0}%"));
        }
    }
    let mut xdis = xdis_line(wk, None, style);
    // " xdis  " is said by the name here.
    if let Some((_, first)) = xdis.0.first_mut() {
        *first = "  ".into();
    }
    for (ink, text) in xdis.0 {
        line.push(ink, text);
    }
    if !wk.state.is_empty() {
        line.push(Ink::Size, format!("  ({})", wk.state));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::HostRow;

    fn host(cpus: usize, allowed: Vec<u16>) -> HostRow {
        HostRow {
            stats: HostStats {
                cpus: (0..cpus).map(|i| (i * 3 % 101) as u8).collect(),
                allowed,
                mhz: Some(4850),
                temp_c: Some(71.0),
                load: [14.2, 12.8, 10.1],
                mem_total: 64 << 30,
                mem_available: 24 << 30,
                swap_total: 8 << 30,
                swap_free: 8 << 30,
                net_rx: 2 << 20,
                net_tx: 14 << 20,
                disk_read: 120 << 20,
                disk_write: 40 << 20,
                uptime_secs: 2 * 86_400 + 10 * 3600,
                temps: vec![
                    xdis_proto::Temp {
                        label: "cpu".into(),
                        celsius: 71.0,
                        count: 1,
                    },
                    xdis_proto::Temp {
                        label: "nvme0".into(),
                        celsius: 44.0,
                        count: 1,
                    },
                    xdis_proto::Temp {
                        label: "dimm".into(),
                        celsius: 52.0,
                        count: 2,
                    },
                ],
                cpu_mhz: vec![4850; cpus],
                psi: Some([3.0, 0.0, 12.5]),
                procs_running: 30,
                procs_total: 900,
                mem_cached: 20 << 30,
                zfs_arc: Some(8 << 30),
                top_net: Some(xdis_proto::NetLink {
                    name: "enp20s0".into(),
                    mbps: Some(2500),
                    rx: 2 << 20,
                    tx: 14 << 20,
                }),
                top_disk: Some(xdis_proto::DiskBusy {
                    name: "sda".into(),
                    busy: 64,
                }),
                disks: 6,
                cores: 8,
                cores_total: 16,
                cpu_watts: Some(142.0),
            },
            history: (0..200).map(|i| (i % 100) as u8).collect(),
            cpu: Some("AMD Ryzen 9 7950X 16-Core Processor".into()),
        }
    }

    pub(crate) fn snapshot() -> Snapshot {
        Snapshot {
            state: "Running",
            units_total: 28_858,
            units_settled: 490,
            units_failed: 17,
            pages_done: 3710,
            bytes_before: 10 << 20,
            bytes_after: 6 << 20,
            elapsed: Duration::from_secs(14 * 60 + 32),
            eta: Some(Duration::from_secs(41 * 3600)),
            workers: vec![
                WorkerRow {
                    name: "local".into(),
                    busy: 14,
                    slots: 14,
                    pages_per_min: 420.0,
                    host: Some(host(32, (8..16).chain(24..32).collect())),
                    ..Default::default()
                },
                WorkerRow {
                    name: "apollo".into(),
                    busy: 24,
                    slots: 24,
                    pages_per_min: 468.0,
                    push_rate: Some(13.7 * 1048576.0),
                    pull_rate: Some(3.0 * 1048576.0),
                    host: Some(host(24, (0..24).collect())),
                    ..Default::default()
                },
            ],
            units: vec![UnitRow {
                name: "Adekan [MD-374][8CEBC200].zip".into(),
                phase: "encoding",
                done: 51,
                total: 223,
                ratio: Some(0.47),
                packed: None,
            }],
            questions: 0,
            selected: None,
        }
    }

    #[test]
    fn archives_show_packing_and_saving_and_keys_choose_a_machine() {
        let mut s = snapshot();
        s.units[0].phase = "packing";
        s.units[0].packed = Some(0.5);
        s.units[0].ratio = Some(1.04);
        s.selected = Some(1);
        s.workers[1].selected = true;
        let lines = render(&s, 120, 200, Style::PLAIN);
        let text = lines.join("\n");
        assert!(lines[0].ends_with(" · ←→ machine  ↑↓ cores"), "{text}");
        assert!(lines.iter().any(|l| l.starts_with("── ▸ apollo ·")), "{text}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("51/223   ━━━━╸───  50%   +4% packing    Adekan")),
            "{text}"
        );
        assert!(lines.iter().any(|l| l.starts_with("  encoded  ")), "{text}");
        // In colour the packing bar is green.
        let colour = render(
            &s,
            120,
            200,
            Style {
                palette: Palette::TrueColor,
                ..Style::PLAIN
            },
        );
        let (r, g, b) = COOL;
        assert!(
            colour.iter().any(|l| l.contains(&format!("{r};{g};{b}m━━━━"))),
            "{colour:?}"
        );
        assert_eq!(saving(0.47, Style::PLAIN), "−53%");
        assert_eq!(saving(0.999, Style::PLAIN), "0%");
    }

    #[test]
    fn a_panel_per_machine_with_a_meter_per_cpu() {
        let lines = render(&snapshot(), 100, 200, Style::PLAIN);
        let text = lines.join("\n");
        assert!(lines.iter().all(|l| width(l) <= 100), "{text}");
        assert!(
            lines[0].starts_with("xdis · running · 0:14:32 elapsed · eta 1d 17:00:00"),
            "{text}"
        );
        assert!(
            lines[1].contains("1.7%  490/28,858 archives · 17 failed · 3,710 pages"),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l
                    .starts_with("── local · AMD Ryzen 9 7950X · 32 threads · up 2d 10h · 30/900 tasks ─")),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("46% 4.85GHz 142W  load 14.2 12.8 10.1  stall cpu 3% mem 0% io 12%")),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l == " temp  cpu 71°  nvme 44°  dimm 52° of 2"),
            "{text}"
        );
        // Each CPU's clock beside its meter.
        assert!(
            lines.iter().any(|l| l.starts_with("   0 ─────  0% 4.8 ")),
            "{text}"
        );
        assert!(
            lines.iter().any(|l| l.contains(" mem  ")
                && l.contains("62% 40.0/64.0 GiB  cache 20.0 GiB  arc 8.0 GiB  swap 0 B/8.0 GiB")),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("net  ↓2.0 MiB/s ↑14.0 MiB/s (enp20s0 2.5G)")
                    && l.contains("busiest sda 64% of 6")),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("xdis  14/14 encoding · 8/16 cores · 420 pages/min · on CPUs 8-15,24-31")),
            "{text}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("push 13.7 MiB/s · pull 3.0 MiB/s")),
            "{text}"
        );
        // 32 CPUs in 5 columns of 7 rows, numbered down the columns, and 24 in 5 of 5.
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("   0 ") && l.contains("   7 ")),
            "{text}"
        );
        let cpu31 = lines.iter().filter(|l| l.contains(" 31 ")).count();
        assert_eq!(cpu31, 1, "{text}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("51/223                  −53% encoding   Adekan")),
            "{text}"
        );
    }

    #[test]
    fn a_short_screen_drops_detail_first() {
        let full = render(&snapshot(), 100, 200, Style::PLAIN);
        let short = render(&snapshot(), 100, 20, Style::PLAIN);
        assert!(short.len() < 20 && short.len() < full.len(), "{short:#?}");
        assert!(
            short.iter().any(|l| l.contains(" cpu  ")),
            "the CPU line stays: {short:#?}"
        );
        let tiny = render(&snapshot(), 100, 8, Style::PLAIN);
        assert!(tiny.len() <= 7, "{tiny:#?}");
        assert!(
            tiny.iter()
                .any(|l| l.starts_with("  local") && l.contains("14/14")),
            "{tiny:#?}"
        );
    }

    #[test]
    fn greyscale_with_crimson_bars_and_green_to_red_temperatures() {
        let style = Style {
            palette: Palette::TrueColor,
            unicode: true,
        };
        let lines = render(&snapshot(), 120, 200, style);
        // The progress bar: crimson on pip's grey track.
        assert!(lines[1].contains("\x1b[38;2;220;20;60m━"), "{:?}", lines[1]);
        assert!(lines[1].contains("\x1b[38;2;58;58;58m"), "{:?}", lines[1]);
        // Text in shades of grey.
        assert!(
            lines[0].contains("\x1b[38;2;192;192;192m0:14:32"),
            "{:?}",
            lines[0]
        );
        assert!(
            lines[2].contains("\x1b[38;2;178;178;178m10.0 MiB"),
            "{:?}",
            lines[2]
        );
        // The CPU history goes from green when light to red when full.
        let cpu = lines.iter().find(|l| l.contains(" cpu ")).unwrap();
        let (r, g, b) = heat_rgb(99);
        assert!(cpu.contains(&format!("{r};{g};{b}m⣿")), "{cpu:?}");
        let (r, g, b) = heat_rgb(1);
        assert!(!cpu.contains(&format!("{r};{g};{b}m⣿")), "{cpu:?}");
        // Nothing else has colour: every 24-bit colour is a grey, crimson, or a temperature (the
        // CPU history's included).
        let text: String = lines
            .iter()
            .filter(|l| !l.contains(" cpu "))
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let temps: Vec<String> = [71.0f32, 44.0, 52.0]
            .iter()
            .zip(["cpu", "nvme0", "dimm"])
            .map(|(c, l)| {
                let (r, g, b) = heat_rgb(heat(l, *c));
                format!("{r};{g};{b}")
            })
            .collect();
        for colour in text.split("\x1b[38;2;").skip(1) {
            let rgb = colour.split('m').next().unwrap();
            let v: Vec<&str> = rgb.split(';').collect();
            assert!(
                (v[0] == v[1] && v[1] == v[2]) || rgb == "220;20;60" || temps.iter().any(|t| t == rgb),
                "{rgb} in {text}"
            );
        }
        // A full bar stays crimson.
        let mut line = Line::default();
        push_bar(&mut line, 1.0, 4, style);
        assert_eq!(line.0, vec![(Ink::Done, "━━━━".to_string())]);
        assert_eq!(Ink::Done.tui(), Ink::Fill.tui());
        // Without colour or Unicode, the glyphs still show the track.
        let mut line = Line::default();
        push_bar(
            &mut line,
            0.5,
            6,
            Style {
                palette: Palette::None,
                unicode: false,
            },
        );
        assert_eq!(line.render(Palette::None, 80, false), "###>--");
    }

    #[test]
    fn temperatures_go_green_to_amber_to_red_and_loads_brighten() {
        assert_eq!(heat_rgb(0), COOL);
        assert_eq!(heat_rgb(50), WARM);
        assert_eq!(heat_rgb(100), HOT);
        assert_eq!(level_rgb(0), DIM);
        assert_eq!(level_rgb(100), LIVE);
        // Meters are thin lines; the history is a braille line.
        let mut line = Line::default();
        push_meter(&mut line, 50, 8, Style::PLAIN);
        assert_eq!(line.render(Palette::None, 80, true), "━━━━────");
        let style = Style {
            palette: Palette::TrueColor,
            unicode: true,
        };
        let mut line = Line::default();
        push_meter(&mut line, 45, 5, style);
        assert_eq!(
            line.0,
            vec![(Ink::Fill, "━━╸".to_string()), (Ink::Track, "━━".to_string())]
        );
        let mut line = Line::default();
        push_sparkline(&mut line, &[0, 30, 50, 100], 6, Style::PLAIN);
        assert_eq!(line.render(Palette::None, 80, true), "  ⣀⣀⣤⣿");
    }

    #[test]
    fn wide_names_are_measured_and_cut() {
        let mut line = Line::default();
        line.push(Ink::Plain, "進撃の巨人 volume");
        assert_eq!(line.width(), 17);
        assert_eq!(line.render(Palette::None, 8, true), "進撃の…");
    }

    #[test]
    fn a_machine_without_samples_shows_xdis_only() {
        let mut s = snapshot();
        s.workers[1].host = None;
        s.workers[1].state = "connecting".into();
        let lines = render(&s, 100, 200, Style::PLAIN);
        let i = lines.iter().position(|l| l.starts_with("── apollo")).unwrap();
        assert!(lines[i].contains("connecting"), "{:?}", lines[i]);
        assert!(lines[i + 1].starts_with(" xdis  24/24"), "{:?}", lines[i + 1]);
    }

    #[test]
    fn short_cpu_names() {
        assert_eq!(
            short_cpu("AMD Ryzen 9 7900X 12-Core Processor"),
            "AMD Ryzen 9 7900X"
        );
        assert_eq!(
            short_cpu("Intel(R) Core(TM) i7-8700 CPU @ 3.20GHz"),
            "Intel(R) Core(TM) i7-8700"
        );
        assert_eq!(short_cpu("Apple M1 Max"), "Apple M1 Max");
    }
}
