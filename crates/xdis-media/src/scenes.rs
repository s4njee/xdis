//! F2.2: scene detection, as its own pass over a source.
//!
//! ffmpeg decodes the video, scales it down (detection at 360 lines is av1an's fast mode, and
//! far cheaper than at full size) and runs the `scdet` filter. The `metadata` filter writes one
//! entry a scene cut to a file, which gives the frame number in presentation order. A cut at
//! frame `n` means a new scene starts at `n`.
//!
//! This decodes the whole film, so it is CPU work like an encode, and belongs on whichever host
//! has cores free. The result is small: a list of frame numbers, kept in the ledger.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

/// Bumped when detection changes in a way that moves cuts, so stored lists are taken again.
pub const SCENES_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot start {tool}: {source}")]
    Spawn { tool: String, source: std::io::Error },
    #[error("scene detection failed on {path} ({status}): {stderr}")]
    Failed { path: PathBuf, status: String, stderr: String },
    #[error("cannot use {0} for scene output: it must have no : , ; ' \\ [ or ] in it")]
    BadScratch(PathBuf),
    #[error("cannot read the scene list at {path}: {source}")]
    Read { path: PathBuf, source: std::io::Error },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneOptions {
    pub ffmpeg: PathBuf,
    /// `scdet`'s threshold, 0 to 100: higher finds fewer cuts. ffmpeg's default is 10.
    pub threshold: f64,
    /// Lines to scale to before detection.
    pub height: u32,
    /// Decoder threads (0: ffmpeg chooses).
    pub threads: u32,
}

impl Default for SceneOptions {
    fn default() -> Self {
        Self {
            ffmpeg: PathBuf::from("ffmpeg"),
            threshold: 10.0,
            height: 360,
            threads: 0,
        }
    }
}

impl SceneOptions {
    /// What the ledger keys a scene list by: the settings that move cuts.
    pub fn detector(&self) -> String {
        format!("scdet v{SCENES_VERSION} threshold={} height={}", self.threshold, self.height)
    }

    /// The `-vf` chain. `out` must need no escaping inside a filter graph.
    pub fn filter(&self, out: &Path) -> String {
        format!(
            "scale=-2:{}:flags=fast_bilinear,scdet=threshold={},metadata=mode=print:key=lavfi.scd.time:file={}",
            self.height,
            self.threshold,
            out.display()
        )
    }

    /// `ffmpeg` arguments that detect scenes in stream `video_index` of `src`, writing to `out`.
    pub fn args(&self, src: &Path, video_index: u32, out: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "-nostdin".into(),
            "-hide_banner".into(),
            "-v".into(),
            "error".into(),
            "-threads".into(),
            self.threads.to_string().into(),
            "-i".into(),
            src.into(),
        ];
        for a in [
            "-map".to_string(),
            format!("0:{video_index}"),
            "-an".into(),
            "-sn".into(),
            "-dn".into(),
            "-fps_mode".into(),
            "passthrough".into(),
            "-vf".into(),
            self.filter(out),
            "-f".into(),
            "null".into(),
            "-".into(),
        ] {
            args.push(a.into());
        }
        args
    }
}

/// Parses the `metadata` filter's output: a `frame:N pts:… pts_time:…` line for each frame that
/// has the key, followed by its `key=value` lines. Returns the frame numbers, sorted.
pub fn parse(text: &str) -> Vec<u64> {
    let mut frames: Vec<u64> = text
        .lines()
        .filter_map(|l| l.strip_prefix("frame:"))
        .filter_map(|rest| rest.split_whitespace().next()?.parse().ok())
        .filter(|&f| f > 0)
        .collect();
    frames.sort_unstable();
    frames.dedup();
    frames
}

fn safe_in_filter(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|s| !s.chars().any(|c| matches!(c, ':' | ',' | ';' | '\'' | '\\' | '[' | ']')))
}

/// Detects scene cuts in stream `video_index` of `src`, using a file in `scratch` for the
/// filter's output.
pub fn detect(src: &Path, video_index: u32, opts: &SceneOptions, scratch: &Path) -> Result<Vec<u64>, Error> {
    let out = scratch.join(format!("xdis-scenes-{}-{video_index}.txt", std::process::id()));
    if !safe_in_filter(&out) {
        return Err(Error::BadScratch(out));
    }
    let _ = std::fs::remove_file(&out);
    let result = Command::new(&opts.ffmpeg)
        .args(opts.args(src, video_index, &out))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|source| Error::Spawn {
            tool: opts.ffmpeg.display().to_string(),
            source,
        })?;
    if !result.status.success() {
        let _ = std::fs::remove_file(&out);
        return Err(Error::Failed {
            path: src.into(),
            status: result.status.to_string(),
            stderr: String::from_utf8_lossy(&result.stderr).trim().to_string(),
        });
    }
    // No file means the filter never had a cut to write.
    let text = match std::fs::read_to_string(&out) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(source) => return Err(Error::Read { path: out, source }),
    };
    let _ = std::fs::remove_file(&out);
    Ok(parse(&text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frame_numbers_from_metadata_output() {
        let text = "frame:0    pts:0       pts_time:0\nlavfi.scd.time=0\n\
                    frame:812  pts:33867   pts_time:33.867\nlavfi.scd.time=33.867\n\
                    frame:240  pts:10010   pts_time:10.01\nlavfi.scd.time=10.01\n\
                    frame:812  pts:33867   pts_time:33.867\n";
        assert_eq!(parse(text), vec![240, 812]);
        assert!(parse("").is_empty());
    }

    #[test]
    fn the_filter_writes_only_cuts_to_the_scratch_file() {
        let o = SceneOptions::default();
        assert_eq!(
            o.filter(Path::new("/tmp/s.txt")),
            "scale=-2:360:flags=fast_bilinear,scdet=threshold=10,metadata=mode=print:key=lavfi.scd.time:file=/tmp/s.txt"
        );
        assert!(o.detector().contains("threshold=10 height=360"));
        assert!(safe_in_filter(Path::new("/home/a/.cache/xdis/x.txt")));
        assert!(!safe_in_filter(Path::new("/mnt/c:/x.txt")));
    }
}
