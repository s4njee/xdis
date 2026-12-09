//! F2.1 on the coordinator: cut a source into its layout's segments by stream copy, then check
//! every segment's packet count against the layout before any of them is used.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::layout::Layout;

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
    #[error("cannot create {path}: {source}")]
    Dir { path: PathBuf, source: std::io::Error },
    #[error("segment {path} is missing after the split")]
    Missing { path: PathBuf },
    #[error("segment {path} has {found} packets, the layout expects {expected}")]
    Count { path: PathBuf, expected: u64, found: u64 },
    #[error("the split made {found} segments, the layout has {expected}")]
    Extra { expected: usize, found: usize },
}

fn run(tool: &Path, args: &[std::ffi::OsString], path: &Path) -> Result<Vec<u8>, Error> {
    let out = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| Error::Spawn {
            tool: tool.display().to_string(),
            source,
        })?;
    if !out.status.success() {
        return Err(Error::Failed {
            tool: tool.display().to_string(),
            path: path.into(),
            status: out.status.to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(out.stdout)
}

/// The packets in the first video stream of `path`, counted by demuxing it.
pub fn count_packets(ffprobe: &Path, path: &Path) -> Result<u64, Error> {
    let args: Vec<std::ffi::OsString> = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-count_packets",
        "-show_entries",
        "stream=nb_read_packets",
        "-of",
        "default=nw=1:nk=1",
        "--",
    ]
    .iter()
    .map(Into::into)
    .chain(std::iter::once(path.into()))
    .collect();
    let out = run(ffprobe, &args, path)?;
    Ok(String::from_utf8_lossy(&out).trim().parse().unwrap_or(0))
}

/// Cuts stream `video_index` of `src` into `layout`'s segments in `out_dir`, then checks each
/// one's packet count. Returns the segment paths in order.
pub fn split(
    ffmpeg: &Path,
    ffprobe: &Path,
    src: &Path,
    video_index: u32,
    layout: &Layout,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, Error> {
    std::fs::create_dir_all(out_dir).map_err(|source| Error::Dir {
        path: out_dir.into(),
        source,
    })?;
    run(ffmpeg, &layout.split_args(src, video_index, out_dir), src)?;
    verify(ffprobe, layout, out_dir)
}

/// Checks the segments in `out_dir` against `layout`: each exists with exactly its packets, and
/// there is no extra one.
pub fn verify(ffprobe: &Path, layout: &Layout, out_dir: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut paths = Vec::with_capacity(layout.segments.len());
    for seg in &layout.segments {
        let path = out_dir.join(seg.file_name());
        if !path.is_file() {
            return Err(Error::Missing { path });
        }
        let found = count_packets(ffprobe, &path)?;
        if found != seg.frames {
            return Err(Error::Count {
                path,
                expected: seg.frames,
                found,
            });
        }
        paths.push(path);
    }
    let extra = out_dir.join(
        crate::layout::Segment {
            index: layout.segments.len() as u32,
            start_packet: 0,
            start_frame: 0,
            frames: 0,
        }
        .file_name(),
    );
    if extra.exists() {
        return Err(Error::Extra {
            expected: layout.segments.len(),
            found: layout.segments.len() + 1,
        });
    }
    Ok(paths)
}
