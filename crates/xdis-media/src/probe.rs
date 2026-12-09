//! F1.1: probe a source once. Three `ffprobe` passes, the last two only when they are needed:
//!
//! 1. Header: the container, every stream, colour and HDR stream side data. Reads only the start
//!    of the file.
//! 2. Packet scan of the first video stream: every packet's pts, dts and flags. This demuxes the
//!    whole file without decoding, so it costs a read of the file and little CPU. It gives the
//!    frame count, the keyframes (with whether each opens a closed GOP), CFR versus VFR, and
//!    discarded packets from edit lists.
//! 3. Only for PQ, HLG or Dolby Vision sources: the side data of the first frames (mastering
//!    display, content light level, HDR10+ and Dolby Vision RPU), which needs a short decode.
//!
//! For short files a fourth pass decodes the video and checks the decoded frame count against the
//! packet count (they differ for field-coded MPEG-2, for example).
//!
//! A keyframe is *open* when a packet after it in decode order, before the next keyframe, has an
//! earlier pts: those leading pictures reference the previous GOP, so a cut there would leave
//! frames that cannot be decoded. This needs no codec knowledge, and it is what tells an x264
//! encode's IDR frames from a Blu-ray's open-GOP recovery points.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bumped whenever [`Probe`] gains or changes a field, so the ledger's stored probes of an older
/// shape are taken again rather than misread.
pub const PROBE_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot start {tool}: {source}")]
    Spawn { tool: String, source: std::io::Error },
    #[error("{tool} failed on {path} ({status}): {stderr}")]
    Failed {
        tool: String,
        path: PathBuf,
        status: String,
        stderr: String,
    },
    #[error("cannot read ffprobe's output for {path}: {detail}")]
    Parse { path: PathBuf, detail: String },
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone)]
pub struct ProbeOptions {
    /// The `ffprobe` to run.
    pub ffprobe: PathBuf,
    /// Files shorter than this many seconds also get a full decode, to check the frame count.
    pub decode_check_below_s: f64,
}

impl Default for ProbeOptions {
    fn default() -> Self {
        Self {
            ffprobe: PathBuf::from("ffprobe"),
            decode_check_below_s: 600.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rational {
    pub num: i64,
    pub den: i64,
}

impl Rational {
    pub fn parse(s: &str) -> Option<Self> {
        let (n, d) = s.split_once('/').unwrap_or((s, "1"));
        let (num, den) = (n.trim().parse().ok()?, d.trim().parse().ok()?);
        (den != 0).then_some(Self { num, den })
    }

    pub fn as_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }
}

impl std::fmt::Display for Rational {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Probe {
    pub version: u32,
    /// ffprobe's `format_name`, such as `matroska,webm`.
    pub container: String,
    pub duration_s: f64,
    pub start_time_s: f64,
    pub bit_rate: Option<u64>,
    pub streams: Vec<Stream>,
    /// The first video stream, the one a chunked job encodes. `None` for audio-only files.
    pub video: Option<Video>,
    /// Things a chunked encode should know about, in plain words.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stream {
    pub index: u32,
    /// `video`, `audio`, `subtitle`, `attachment` or `data`.
    pub kind: String,
    pub codec: String,
    pub profile: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<u32>,
    pub default: bool,
    pub forced: bool,
    /// Cover art and other still pictures stored as a video stream.
    pub attached_pic: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Video {
    pub index: u32,
    pub codec: String,
    pub profile: Option<String>,
    pub pix_fmt: Option<String>,
    pub width: u32,
    pub height: u32,
    pub field_order: FieldOrder,
    pub time_base: Rational,
    pub frame_rate: FrameRate,
    /// The pts of the first frame shown, in `time_base` units.
    pub start_pts: i64,
    /// Packets in the stream: one per frame for every progressive codec in use.
    pub frames: u64,
    /// Frames counted by decoding, for files short enough to check (see [`ProbeOptions`]).
    pub decoded_frames: Option<u64>,
    /// Packets flagged to discard, as an MP4 edit list leaves at the start.
    pub discarded_packets: u64,
    /// Keyframes in presentation order.
    pub keyframes: Vec<Keyframe>,
    pub color: Color,
    pub hdr: Hdr,
}

impl Video {
    /// The keyframes a stream copy may cut at: all of them when no GOP is open, otherwise only
    /// the closed ones.
    pub fn cut_points(&self) -> impl Iterator<Item = &Keyframe> {
        self.keyframes.iter().filter(|k| !k.open)
    }

    pub fn open_keyframes(&self) -> usize {
        self.keyframes.iter().filter(|k| k.open).count()
    }

    /// Seconds from the first frame to `pts`.
    pub fn seconds(&self, pts: i64) -> f64 {
        (pts - self.start_pts) as f64 * self.time_base.as_f64()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keyframe {
    pub pts: i64,
    /// Its frame number in presentation order, from 0.
    pub frame: u64,
    /// Its packet number in decode order, from 0.
    pub packet: u64,
    /// Leading pictures after it reference the GOP before (see the module notes).
    pub open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldOrder {
    Progressive,
    /// `tt`, `bb`, `tb` or `bt`, as ffprobe reports it.
    Interlaced(String),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum FrameRate {
    /// Every frame lasts the same, to within the time base's rounding (Matroska's millisecond
    /// ticks give 41 and 42 ms frames at 23.976 fps).
    Constant { rate: Rational },
    /// Frame durations vary: timestamps must be passed through, never regenerated.
    Variable {
        average: Rational,
        shortest_s: f64,
        longest_s: f64,
    },
}

impl FrameRate {
    pub fn is_variable(&self) -> bool {
        matches!(self, FrameRate::Variable { .. })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Color {
    pub range: Option<String>,
    pub space: Option<String>,
    pub transfer: Option<String>,
    pub primaries: Option<String>,
}

impl Color {
    /// PQ (HDR10, HDR10+, Dolby Vision) or HLG.
    pub fn is_hdr(&self) -> bool {
        matches!(self.transfer.as_deref(), Some("smpte2084" | "arib-std-b67"))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Hdr {
    /// Mastering display in SVT-AV1's `--mastering-display` form:
    /// `G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)`.
    pub mastering_display: Option<String>,
    /// `max_cll,max_fall`, SVT-AV1's `--content-light` form.
    pub content_light: Option<String>,
    /// HDR10+ dynamic metadata (SMPTE 2094-40) seen in the first frames.
    pub hdr10plus: bool,
    /// The Dolby Vision configuration, such as `profile 8.1`, when the stream carries one.
    pub dolby_vision: Option<String>,
}

impl Hdr {
    /// Per-frame metadata that a chunked encode loses unless it is cut and re-injected per chunk
    /// (backlog-ffmpeg.md F3.5).
    pub fn has_dynamic_metadata(&self) -> bool {
        self.hdr10plus || self.dolby_vision.is_some()
    }
}

/// Probes `path` (see the module notes).
pub fn probe(path: &Path, opts: &ProbeOptions) -> Result<Probe> {
    let header = run_json(
        opts,
        path,
        &["-show_format", "-show_streams"],
    )?;
    let mut probe = parse_header(&header).map_err(|detail| Error::Parse {
        path: path.into(),
        detail,
    })?;
    let Some(index) = probe.video.as_ref().map(|v| v.index) else {
        return Ok(probe);
    };

    let scan = scan_packets(opts, path, index)?;
    let video = probe.video.as_mut().expect("checked above");
    let warnings = apply_scan(video, &scan, probe.duration_s);
    probe.warnings.extend(warnings);

    let video = probe.video.as_mut().expect("checked above");
    if video.color.is_hdr() || video.hdr.dolby_vision.is_some() {
        let frames = run_json(
            opts,
            path,
            &[
                "-select_streams",
                &index.to_string(),
                "-read_intervals",
                "%+#3",
                "-show_frames",
                "-show_entries",
                "frame=side_data_list",
            ],
        )?;
        apply_frame_side_data(&mut video.hdr, &frames);
    }

    if probe.duration_s > 0.0 && probe.duration_s < opts.decode_check_below_s {
        let out = run(
            opts,
            path,
            &[
                "-select_streams",
                &index.to_string(),
                "-count_frames",
                "-show_entries",
                "stream=nb_read_frames",
                "-of",
                "default=nw=1:nk=1",
            ],
        )?;
        let video = probe.video.as_mut().expect("checked above");
        video.decoded_frames = String::from_utf8_lossy(&out).trim().parse().ok();
        if let Some(decoded) = video.decoded_frames.filter(|&d| d != video.frames) {
            probe.warnings.push(format!(
                "{} packets but {decoded} decoded frames: chunk by decoded frame, not by packet",
                video.frames
            ));
        }
    }
    Ok(probe)
}

fn command(opts: &ProbeOptions, path: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(&opts.ffprobe);
    cmd.args(["-v", "error", "-hide_banner"]).args(args).arg("--").arg(path);
    cmd.stdin(Stdio::null());
    cmd
}

fn tool(opts: &ProbeOptions) -> String {
    opts.ffprobe.display().to_string()
}

fn run(opts: &ProbeOptions, path: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = command(opts, path, args)
        .output()
        .map_err(|source| Error::Spawn { tool: tool(opts), source })?;
    if !out.status.success() {
        return Err(Error::Failed {
            tool: tool(opts),
            path: path.into(),
            status: out.status.to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(out.stdout)
}

fn run_json(opts: &ProbeOptions, path: &Path, args: &[&str]) -> Result<Value> {
    let mut all = args.to_vec();
    all.extend(["-of", "json"]);
    let out = run(opts, path, &all)?;
    serde_json::from_slice(&out).map_err(|e| Error::Parse {
        path: path.into(),
        detail: e.to_string(),
    })
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "unknown" && *s != "N/A")
        .map(str::to_string)
}

fn num_of<T: std::str::FromStr>(v: &Value, key: &str) -> Option<T> {
    match v.get(key)? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

fn flag(v: &Value, key: &str) -> bool {
    v.get("disposition")
        .and_then(|d| d.get(key))
        .and_then(Value::as_i64)
        == Some(1)
}

/// Parses the header pass (`-show_format -show_streams -of json`).
pub fn parse_header(json: &Value) -> std::result::Result<Probe, String> {
    let format = json.get("format").ok_or("no format section")?;
    let streams_json = json
        .get("streams")
        .and_then(Value::as_array)
        .ok_or("no streams section")?;
    let mut streams = Vec::new();
    let mut video = None;
    let mut warnings = Vec::new();
    for s in streams_json {
        let tags = s.get("tags").cloned().unwrap_or(Value::Null);
        let stream = Stream {
            index: num_of(s, "index").ok_or("a stream has no index")?,
            kind: str_of(s, "codec_type").unwrap_or_else(|| "data".into()),
            codec: str_of(s, "codec_name").unwrap_or_else(|| "unknown".into()),
            profile: str_of(s, "profile"),
            language: str_of(&tags, "language").or_else(|| str_of(&tags, "LANGUAGE")),
            title: str_of(&tags, "title").or_else(|| str_of(&tags, "TITLE")),
            channels: num_of(s, "channels"),
            default: flag(s, "default"),
            forced: flag(s, "forced"),
            attached_pic: flag(s, "attached_pic"),
        };
        if stream.kind == "video" && !stream.attached_pic && video.is_none() {
            video = Some(parse_video(s, &stream, &mut warnings)?);
        }
        streams.push(stream);
    }
    let extra_video = streams
        .iter()
        .filter(|s| s.kind == "video" && !s.attached_pic)
        .count()
        .saturating_sub(1);
    if extra_video > 0 {
        warnings.push(format!(
            "{extra_video} more video stream(s): only the first is encoded"
        ));
    }
    Ok(Probe {
        version: PROBE_VERSION,
        container: str_of(format, "format_name").unwrap_or_default(),
        duration_s: num_of(format, "duration").unwrap_or(0.0),
        start_time_s: num_of(format, "start_time").unwrap_or(0.0),
        bit_rate: num_of(format, "bit_rate"),
        streams,
        video,
        warnings,
    })
}

fn parse_video(s: &Value, stream: &Stream, warnings: &mut Vec<String>) -> std::result::Result<Video, String> {
    let field_order = match str_of(s, "field_order").as_deref() {
        Some("progressive") => FieldOrder::Progressive,
        Some(other) => FieldOrder::Interlaced(other.to_string()),
        None => FieldOrder::Unknown,
    };
    let time_base = str_of(s, "time_base")
        .and_then(|t| Rational::parse(&t))
        .ok_or("the video stream has no time base")?;
    let rate = str_of(s, "avg_frame_rate")
        .and_then(|r| Rational::parse(&r))
        .filter(|r| r.num > 0)
        .or_else(|| str_of(s, "r_frame_rate").and_then(|r| Rational::parse(&r)))
        .unwrap_or(Rational { num: 0, den: 1 });
    let mut hdr = Hdr::default();
    if let Some(list) = s.get("side_data_list").and_then(Value::as_array) {
        for sd in list {
            if str_of(sd, "side_data_type").as_deref() == Some("DOVI configuration record") {
                let major: Option<u32> = num_of(sd, "dv_profile");
                let compat: Option<u32> = num_of(sd, "dv_bl_signal_compatibility_id");
                hdr.dolby_vision = Some(match (major, compat) {
                    (Some(p), Some(c)) => format!("profile {p}.{c}"),
                    (Some(p), None) => format!("profile {p}"),
                    _ => "present".into(),
                });
            }
        }
    }
    let color = Color {
        range: str_of(s, "color_range"),
        space: str_of(s, "color_space"),
        transfer: str_of(s, "color_transfer"),
        primaries: str_of(s, "color_primaries"),
    };
    if stream.codec == "unknown" {
        warnings.push("the video codec is unknown to this ffprobe".into());
    }
    Ok(Video {
        index: stream.index,
        codec: stream.codec.clone(),
        profile: stream.profile.clone(),
        pix_fmt: str_of(s, "pix_fmt"),
        width: num_of(s, "width").unwrap_or(0),
        height: num_of(s, "height").unwrap_or(0),
        field_order,
        time_base,
        frame_rate: FrameRate::Constant { rate },
        start_pts: num_of(s, "start_pts").unwrap_or(0),
        frames: 0,
        decoded_frames: None,
        discarded_packets: 0,
        keyframes: Vec::new(),
        color,
        hdr,
    })
}

/// One video packet from the scan, in decode order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    pub pts: i64,
    pub key: bool,
    pub discard: bool,
}

/// What the packet scan found, before it is folded into [`Video`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PacketScan {
    pub packets: Vec<Packet>,
    /// Packets with neither a pts nor a dts, which cannot be placed.
    pub untimed: u64,
}

fn scan_packets(opts: &ProbeOptions, path: &Path, index: u32) -> Result<PacketScan> {
    let mut child = command(
        opts,
        path,
        &[
            "-select_streams",
            &index.to_string(),
            "-show_entries",
            "packet=pts,dts,flags",
            "-of",
            "compact=p=0:nk=0",
        ],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .map_err(|source| Error::Spawn { tool: tool(opts), source })?;
    let stdout = child.stdout.take().expect("piped");
    let scan = parse_packets(BufReader::new(stdout));
    let out = child
        .wait_with_output()
        .map_err(|source| Error::Spawn { tool: tool(opts), source })?;
    if !out.status.success() {
        return Err(Error::Failed {
            tool: tool(opts),
            path: path.into(),
            status: out.status.to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(scan)
}

/// Parses `ffprobe -show_entries packet=pts,dts,flags -of compact=p=0:nk=0` output: one
/// `pts=…|dts=…|flags=K__` line a packet.
pub fn parse_packets(input: impl BufRead) -> PacketScan {
    let mut scan = PacketScan::default();
    for line in input.lines() {
        let Ok(line) = line else { break };
        let (mut pts, mut dts, mut flags) = (None, None, None);
        for field in line.split('|') {
            match field.split_once('=') {
                Some(("pts", v)) => pts = v.parse::<i64>().ok(),
                Some(("dts", v)) => dts = v.parse::<i64>().ok(),
                Some(("flags", v)) => flags = Some(v.to_string()),
                _ => {}
            }
        }
        let Some(flags) = flags else { continue };
        match pts.or(dts) {
            Some(pts) => scan.packets.push(Packet {
                pts,
                key: flags.contains('K'),
                discard: flags.contains('D'),
            }),
            None => scan.untimed += 1,
        }
    }
    scan
}

/// Frame rates sources use, to name the exact rate behind rounded timestamps.
const STANDARD_RATES: &[(i64, i64)] = &[
    (24000, 1001),
    (24, 1),
    (25, 1),
    (30000, 1001),
    (30, 1),
    (48000, 1001),
    (48, 1),
    (50, 1),
    (60000, 1001),
    (60, 1),
    (120, 1),
];

/// Folds the packet scan into `video`: frame count, keyframes, open GOPs, CFR or VFR. Returns
/// warnings for the probe.
pub fn apply_scan(video: &mut Video, scan: &PacketScan, duration_s: f64) -> Vec<String> {
    let mut warnings = Vec::new();
    let shown: Vec<&Packet> = scan.packets.iter().filter(|p| !p.discard).collect();
    video.frames = shown.len() as u64;
    video.discarded_packets = scan.packets.len() as u64 - video.frames;
    if scan.untimed > 0 {
        warnings.push(format!("{} video packets have no timestamp", scan.untimed));
    }
    if video.discarded_packets > 0 {
        warnings.push(format!(
            "{} packets are discarded by an edit list: normalize at split, restore at mux",
            video.discarded_packets
        ));
    }
    if shown.is_empty() {
        warnings.push("the video stream has no packets".into());
        return warnings;
    }

    let mut order: Vec<i64> = shown.iter().map(|p| p.pts).collect();
    order.sort_unstable();
    let duplicates = order.windows(2).filter(|w| w[0] == w[1]).count();
    if duplicates > 0 {
        warnings.push(format!("{duplicates} video packets repeat a timestamp"));
    }
    video.start_pts = order[0];

    // Keyframes, and whether each opens a closed GOP: look at the packets after it in decode
    // order, up to the next keyframe.
    let packets = &scan.packets;
    let keys: Vec<usize> = (0..packets.len())
        .filter(|&i| packets[i].key && !packets[i].discard)
        .collect();
    video.keyframes = keys
        .iter()
        .enumerate()
        .map(|(n, &i)| {
            let end = keys.get(n + 1).copied().unwrap_or(packets.len());
            let open = packets[i + 1..end].iter().any(|p| p.pts < packets[i].pts);
            Keyframe {
                pts: packets[i].pts,
                frame: order.partition_point(|&t| t < packets[i].pts) as u64,
                packet: i as u64,
                open,
            }
        })
        .collect();
    video.keyframes.sort_by_key(|k| k.pts);
    if video.keyframes.first().is_none_or(|k| k.frame != 0) {
        warnings.push("the first frame is not a keyframe: the frames before the first keyframe need a decode-and-trim split".into());
    }

    video.frame_rate = frame_rate(&order, video.time_base, duration_s);
    warnings
}

fn frame_rate(order: &[i64], tb: Rational, duration_s: f64) -> FrameRate {
    let deltas: Vec<i64> = order.windows(2).map(|w| w[1] - w[0]).filter(|&d| d > 0).collect();
    let tick = tb.as_f64();
    if deltas.is_empty() || tick <= 0.0 {
        return FrameRate::Constant {
            rate: Rational { num: 0, den: 1 },
        };
    }
    let (min, max) = (
        *deltas.iter().min().expect("not empty"),
        *deltas.iter().max().expect("not empty"),
    );
    let span_s = (order[order.len() - 1] - order[0]) as f64 * tick;
    let fps = if span_s > 0.0 {
        (order.len() - 1) as f64 / span_s
    } else if duration_s > 0.0 {
        order.len() as f64 / duration_s
    } else {
        0.0
    };
    let average = nearest_rate(fps);
    let mut sorted = deltas.clone();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    // Rounding to the time base moves a frame by at most one tick.
    let slack = 1 + median / 1000;
    if max - min <= slack {
        FrameRate::Constant { rate: average }
    } else {
        FrameRate::Variable {
            average,
            shortest_s: min as f64 * tick,
            longest_s: max as f64 * tick,
        }
    }
}

/// The standard rate within 0.1% of `fps`, or `fps` in thousandths.
fn nearest_rate(fps: f64) -> Rational {
    STANDARD_RATES
        .iter()
        .map(|&(num, den)| Rational { num, den })
        .find(|r| (r.as_f64() - fps).abs() <= fps * 0.001)
        .unwrap_or(Rational {
            num: (fps * 1000.0).round() as i64,
            den: 1000,
        })
}

/// Reads mastering display, content light level, HDR10+ and Dolby Vision RPU side data from the
/// frame pass.
pub fn apply_frame_side_data(hdr: &mut Hdr, json: &Value) {
    let frames = json.get("frames").and_then(Value::as_array);
    for sd in frames
        .into_iter()
        .flatten()
        .filter_map(|f| f.get("side_data_list").and_then(Value::as_array))
        .flatten()
    {
        let kind = str_of(sd, "side_data_type").unwrap_or_default();
        if kind == "Mastering display metadata" && hdr.mastering_display.is_none() {
            hdr.mastering_display = mastering_display(sd);
        } else if kind == "Content light level metadata" && hdr.content_light.is_none() {
            let cll: Option<u32> = num_of(sd, "max_content");
            let fall: Option<u32> = num_of(sd, "max_average");
            if let (Some(c), Some(f)) = (cll, fall) {
                hdr.content_light = Some(format!("{c},{f}"));
            }
        } else if kind.contains("SMPTE2094-40") {
            hdr.hdr10plus = true;
        } else if kind.starts_with("Dolby Vision") && hdr.dolby_vision.is_none() {
            hdr.dolby_vision = Some("RPU".into());
        }
    }
}

fn mastering_display(sd: &Value) -> Option<String> {
    let r = |k: &str| str_of(sd, k).and_then(|s| Rational::parse(&s)).map(Rational::as_f64);
    let xy = |x: &str, y: &str| Some(format!("({:.4},{:.4})", r(x)?, r(y)?));
    Some(format!(
        "G{}B{}R{}WP{}L({:.4},{:.4})",
        xy("green_x", "green_y")?,
        xy("blue_x", "blue_y")?,
        xy("red_x", "red_y")?,
        xy("white_point_x", "white_point_y")?,
        r("max_luminance")?,
        r("min_luminance")?,
    ))
}

impl Probe {
    /// One line for a terminal: what the video is and what the scan found.
    pub fn summary(&self) -> String {
        let Some(v) = &self.video else {
            return format!("no video; {} stream(s), {:.0} s", self.streams.len(), self.duration_s);
        };
        let rate = match &v.frame_rate {
            FrameRate::Constant { rate } => format!("CFR {}", fps_name(*rate)),
            FrameRate::Variable { average, .. } => format!("VFR ~{}", fps_name(*average)),
        };
        let field = match &v.field_order {
            FieldOrder::Progressive => String::new(),
            FieldOrder::Interlaced(o) => format!(", interlaced {o}"),
            FieldOrder::Unknown => ", field order unknown".into(),
        };
        let range = if v.color.is_hdr() {
            let mut kinds = vec![if v.color.transfer.as_deref() == Some("arib-std-b67") { "HLG" } else { "HDR10" }];
            if v.hdr.hdr10plus {
                kinds.push("HDR10+");
            }
            if v.hdr.dolby_vision.is_some() {
                kinds.push("DV");
            }
            kinds.join("+")
        } else if v.hdr.dolby_vision.is_some() {
            "DV".into()
        } else {
            "SDR".into()
        };
        let audio: Vec<String> = self
            .streams
            .iter()
            .filter(|s| s.kind == "audio")
            .map(|s| match s.channels {
                Some(c) => format!("{} {c}ch", s.codec),
                None => s.codec.clone(),
            })
            .collect();
        let subs = self.streams.iter().filter(|s| s.kind == "subtitle").count();
        format!(
            "{} {}{} {}x{}, {rate}{field}, {} frames, {}, {} keyframes ({} open), {range}; audio {}; {subs} subtitle(s)",
            v.codec,
            v.profile.as_deref().unwrap_or(""),
            v.pix_fmt.as_deref().map(|p| format!(" {p}")).unwrap_or_default(),
            v.width,
            v.height,
            v.frames,
            clock(self.duration_s),
            v.keyframes.len(),
            v.open_keyframes(),
            if audio.is_empty() { "none".into() } else { audio.join(", ") },
        )
    }
}

fn fps_name(r: Rational) -> String {
    format!("{:.3}", r.as_f64()).trim_end_matches('0').trim_end_matches('.').to_string()
}

/// `1:43:12` or `12:05`.
pub fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(tb: Rational) -> Video {
        Video {
            index: 0,
            codec: "h264".into(),
            profile: Some("High".into()),
            pix_fmt: Some("yuv420p".into()),
            width: 1920,
            height: 1040,
            field_order: FieldOrder::Progressive,
            time_base: tb,
            frame_rate: FrameRate::Constant {
                rate: Rational { num: 0, den: 1 },
            },
            start_pts: 0,
            frames: 0,
            decoded_frames: None,
            discarded_packets: 0,
            keyframes: Vec::new(),
            color: Color::default(),
            hdr: Hdr::default(),
        }
    }

    const MS: Rational = Rational { num: 1, den: 1000 };

    /// Matroska millisecond pts for 23.976 fps, in decode order with one B-frame per P-frame.
    fn ms_pts(n: u64) -> i64 {
        (n as f64 * 1001.0 / 24.0).round() as i64
    }

    #[test]
    fn reads_packet_lines_and_skips_noise() {
        let text = "pts=0|dts=-83|flags=K__\npts=125|dts=-42|flags=___\nside_data|x\npts=N/A|dts=N/A|flags=___\npts=42|dts=0|flags=_D_\n";
        let scan = parse_packets(text.as_bytes());
        assert_eq!(scan.untimed, 1);
        assert_eq!(
            scan.packets,
            vec![
                Packet { pts: 0, key: true, discard: false },
                Packet { pts: 125, key: false, discard: false },
                Packet { pts: 42, key: false, discard: true },
            ]
        );
    }

    #[test]
    fn a_closed_gop_stream_at_23_976_is_cfr_with_every_keyframe_usable() {
        // I P B B ... in decode order: each GOP of 10 frames starts with an IDR whose leading
        // B-frames come after it, never before.
        let mut packets = Vec::new();
        for gop in 0..3u64 {
            let base = gop * 10;
            packets.push(Packet { pts: ms_pts(base), key: true, discard: false });
            for k in (1..10).step_by(3) {
                let p = base + k + 2;
                if p < base + 10 {
                    packets.push(Packet { pts: ms_pts(p), key: false, discard: false });
                }
                for b in 0..2 {
                    if base + k + b < base + 10 {
                        packets.push(Packet { pts: ms_pts(base + k + b), key: false, discard: false });
                    }
                }
            }
        }
        let mut v = video(MS);
        let warnings = apply_scan(&mut v, &PacketScan { packets, untimed: 0 }, 30.0 * 1001.0 / 24000.0);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(v.frames, 30);
        assert_eq!(v.keyframes.iter().map(|k| k.frame).collect::<Vec<_>>(), vec![0, 10, 20]);
        assert_eq!(v.open_keyframes(), 0);
        assert_eq!(v.frame_rate, FrameRate::Constant { rate: Rational { num: 24000, den: 1001 } });
    }

    #[test]
    fn leading_pictures_mark_a_keyframe_open() {
        // Blu-ray style: the second I-frame is followed in decode order by two B-frames shown
        // before it.
        let pts = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8];
        let keys = [0usize, 4];
        let packets = pts
            .iter()
            .enumerate()
            .map(|(i, &p)| Packet { pts: ms_pts(p), key: keys.contains(&i), discard: false })
            .collect();
        let mut v = video(MS);
        apply_scan(&mut v, &PacketScan { packets, untimed: 0 }, 1.0);
        assert_eq!(v.keyframes.len(), 2);
        assert!(!v.keyframes[0].open);
        assert!(v.keyframes[1].open);
        assert_eq!(v.keyframes[1].frame, 6);
        assert_eq!(v.cut_points().count(), 1);
    }

    #[test]
    fn mixed_frame_durations_are_vfr() {
        let pts = [0i64, 33, 67, 100, 142, 183, 225, 267];
        let packets = pts
            .iter()
            .enumerate()
            .map(|(i, &p)| Packet { pts: p, key: i == 0, discard: false })
            .collect();
        let mut v = video(MS);
        apply_scan(&mut v, &PacketScan { packets, untimed: 0 }, 0.3);
        assert!(v.frame_rate.is_variable());
    }

    #[test]
    fn header_finds_the_first_real_video_stream_and_dolby_vision() {
        let json: Value = serde_json::from_str(
            r#"{"format":{"format_name":"matroska,webm","duration":"6192.5","start_time":"0.000000","bit_rate":"11234567"},
                "streams":[
                 {"index":0,"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}},
                 {"index":1,"codec_type":"video","codec_name":"hevc","profile":"Main 10","pix_fmt":"yuv420p10le",
                  "width":3840,"height":2160,"field_order":"progressive","time_base":"1/1000","avg_frame_rate":"24000/1001",
                  "color_transfer":"smpte2084","color_primaries":"bt2020",
                  "side_data_list":[{"side_data_type":"DOVI configuration record","dv_profile":8,"dv_bl_signal_compatibility_id":1}]},
                 {"index":2,"codec_type":"audio","codec_name":"truehd","channels":8,"tags":{"language":"eng"},"disposition":{"default":1}},
                 {"index":3,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle","tags":{"language":"eng"},"disposition":{"forced":1}}]}"#,
        )
        .unwrap();
        let p = parse_header(&json).unwrap();
        let v = p.video.unwrap();
        assert_eq!(v.index, 1);
        assert!(v.color.is_hdr());
        assert_eq!(v.hdr.dolby_vision.as_deref(), Some("profile 8.1"));
        assert_eq!(p.streams[2].language.as_deref(), Some("eng"));
        assert!(p.streams[2].default && p.streams[3].forced);
        assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    }

    #[test]
    fn mastering_display_is_written_for_svt_av1() {
        let json: Value = serde_json::from_str(
            r#"{"frames":[{"side_data_list":[
                {"side_data_type":"Mastering display metadata","red_x":"34000/50000","red_y":"16000/50000",
                 "green_x":"13250/50000","green_y":"34500/50000","blue_x":"7500/50000","blue_y":"3000/50000",
                 "white_point_x":"15635/50000","white_point_y":"16450/50000","max_luminance":"10000000/10000","min_luminance":"50/10000"},
                {"side_data_type":"Content light level metadata","max_content":1000,"max_average":400},
                {"side_data_type":"HDR Dynamic Metadata SMPTE2094-40 (HDR10+)"}]}]}"#,
        )
        .unwrap();
        let mut hdr = Hdr::default();
        apply_frame_side_data(&mut hdr, &json);
        assert_eq!(
            hdr.mastering_display.as_deref(),
            Some("G(0.2650,0.6900)B(0.1500,0.0600)R(0.6800,0.3200)WP(0.3127,0.3290)L(1000.0000,0.0050)")
        );
        assert_eq!(hdr.content_light.as_deref(), Some("1000,400"));
        assert!(hdr.hdr10plus && hdr.has_dynamic_metadata());
    }

    #[test]
    fn a_probe_round_trips_through_json() {
        let p = Probe {
            version: PROBE_VERSION,
            container: "matroska,webm".into(),
            duration_s: 10.0,
            start_time_s: 0.0,
            bit_rate: None,
            streams: Vec::new(),
            video: Some(video(MS)),
            warnings: Vec::new(),
        };
        let back: Probe = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }
}
