//! Video sources for chunked ffmpeg jobs (backlog-ffmpeg.md F1 and F2): probe a file once with
//! `ffprobe` ([`probe`]), find its scene cuts ([`scenes`]), decide how to split it ([`split`]),
//! lay the chunks out over segments cut at closed keyframes ([`layout`]), and cut and check those
//! segments ([`segment`]).
//!
//! The probe is plain data that serializes to JSON, so the ledger can keep it per file stamp and a
//! rerun never reads a 30 GB remux again to learn its keyframes.

pub mod layout;
pub mod probe;
pub mod scenes;
pub mod segment;
pub mod split;

pub use probe::{FieldOrder, FrameRate, Keyframe, Probe, ProbeOptions, Stream, Video, PROBE_VERSION};
pub use layout::{ChunkSource, Layout, Segment};
pub use scenes::{SceneOptions, SCENES_VERSION};
pub use split::{Chunk, Method, Requested, SplitPlan, SplitSettings};

/// File extensions treated as video sources when a directory is searched.
pub const VIDEO_EXTENSIONS: &[&str] = &["mkv", "mp4", "m4v", "mov", "m2ts", "mts", "ts", "webm", "avi"];

/// True if `path` has one of [`VIDEO_EXTENSIONS`], in any case.
pub fn is_video(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|v| v.eq_ignore_ascii_case(e)))
}
