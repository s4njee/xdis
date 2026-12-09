//! `xdis probe` and `xdis plan --explain` (backlog-ffmpeg.md F1): probe video sources once, keep
//! the result in the ledger, and show how each would be split into chunks.
//!
//! Probing reads each file once (the packet scan demuxes all of it), so a directory of films is
//! probed a few files at a time, and a rerun reads only the files that changed since.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

use anyhow::Context;
use xdis_ledger::{FileStamp, Ledger};
use xdis_media::{probe, split, Probe, ProbeOptions, SplitPlan, SplitSettings, PROBE_VERSION};

use crate::guard;

/// What to probe and how.
pub struct ProbeRequest {
    pub paths: Vec<PathBuf>,
    pub ffprobe: PathBuf,
    /// Probe again even where the ledger has a current probe.
    pub refresh: bool,
    /// Files probed at once.
    pub jobs: usize,
}

/// The video files under `paths`: each file named as given, and the video files found
/// recursively in each directory, in path order. xdis's own work directories are skipped.
pub fn sources(paths: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for path in paths {
        let meta = std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
        if meta.is_dir() {
            let mut found = Vec::new();
            walk(path, &mut found)?;
            found.sort();
            out.extend(found);
        } else {
            out.push(path.clone());
        }
    }
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if !entry.file_name().to_str().is_some_and(guard::is_work_dir) {
                walk(&path, out)?;
            }
        } else if kind.is_file() && xdis_media::is_video(&path) {
            out.push(path);
        }
    }
    Ok(())
}

/// One file's probe, from the ledger or taken now.
pub struct Probed {
    pub path: PathBuf,
    pub result: anyhow::Result<Probe>,
    /// True if the ledger already had it.
    pub cached: bool,
}

fn stamp(path: &Path) -> anyhow::Result<FileStamp> {
    Ok(FileStamp::from_metadata(
        &std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?,
    ))
}

/// Probes every source, `req.jobs` at a time, storing each new probe in `ledger`. `each` sees
/// every file once: those the ledger had first, then the rest as they finish.
pub fn probe_all(ledger: &mut Ledger, req: &ProbeRequest, mut each: impl FnMut(Probed)) -> anyhow::Result<()> {
    let files = sources(&req.paths)?;
    let mut todo = VecDeque::new();
    for path in files {
        let stamp = match stamp(&path) {
            Ok(s) => s,
            Err(e) => {
                each(Probed { path, result: Err(e), cached: false });
                continue;
            }
        };
        if !req.refresh {
            // A row this build cannot read is probed again and replaced.
            let stored = ledger.probe(&path, stamp, PROBE_VERSION)?;
            if let Some(p) = stored.and_then(|json| serde_json::from_str::<Probe>(&json).ok()) {
                each(Probed { path, result: Ok(p), cached: true });
                continue;
            }
        }
        todo.push_back((path, stamp));
    }

    let opts = ProbeOptions {
        ffprobe: req.ffprobe.clone(),
        ..ProbeOptions::default()
    };
    let queue = Arc::new(Mutex::new(todo));
    let (tx, rx) = mpsc::channel::<(PathBuf, FileStamp, Result<Probe, probe::Error>)>();
    std::thread::scope(|scope| -> anyhow::Result<()> {
        for _ in 0..req.jobs.max(1) {
            let (queue, tx, opts) = (Arc::clone(&queue), tx.clone(), opts.clone());
            scope.spawn(move || loop {
                let Some((path, stamp)) = queue.lock().expect("queue lock").pop_front() else {
                    break;
                };
                let result = probe::probe(&path, &opts);
                if tx.send((path, stamp, result)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for (path, before, result) in rx {
            let result = match result {
                Ok(p) => {
                    // Keep the probe only if the file did not change while it was read.
                    if stamp(&path).is_ok_and(|after| after == before) {
                        let json = serde_json::to_string(&p)?;
                        ledger.store_probe(&path, before, PROBE_VERSION, &json, xdis_ledger::now_ms())?;
                    }
                    Ok(p)
                }
                Err(e) => Err(anyhow::Error::new(e)),
            };
            each(Probed { path, result, cached: false });
        }
        Ok(())
    })
}

/// `xdis probe`: one summary a file, or one JSON object a line with `--json`. Returns the number
/// of files that could not be probed.
pub fn probe_cmd(ledger: &mut Ledger, req: &ProbeRequest, json: bool) -> anyhow::Result<usize> {
    let mut out = std::io::stdout().lock();
    let mut failed = 0;
    probe_all(ledger, req, |p| {
        let _ = match (&p.result, json) {
            (Ok(probe), true) => writeln!(
                out,
                "{}",
                serde_json::json!({ "path": p.path, "probe": probe })
            ),
            (Ok(probe), false) => write_probe(&mut out, &p.path, probe, p.cached),
            (Err(e), _) => {
                failed += 1;
                writeln!(out, "{}\n  error   {e:#}", p.path.display())
            }
        };
    })?;
    Ok(failed)
}

fn write_probe(out: &mut impl Write, path: &Path, probe: &Probe, cached: bool) -> std::io::Result<()> {
    writeln!(out, "{}", path.display())?;
    writeln!(
        out,
        "  video   {}{}",
        probe.summary(),
        if cached { " (from the ledger)" } else { "" }
    )?;
    for w in &probe.warnings {
        writeln!(out, "  warn    {w}")?;
    }
    Ok(())
}

/// `xdis plan --explain`: the probe and the split plan of each file, then a total. Returns the
/// number of files that could not be probed.
pub fn plan_cmd(
    ledger: &mut Ledger,
    req: &ProbeRequest,
    settings: &SplitSettings,
    json: bool,
) -> anyhow::Result<usize> {
    let mut out = std::io::stdout().lock();
    let (mut failed, mut whole, mut chunked, mut chunks) = (0usize, 0usize, 0usize, 0usize);
    probe_all(ledger, req, |p| {
        let _ = match &p.result {
            Ok(probe) => {
                let plan: SplitPlan = split::choose(probe, settings);
                if plan.method == xdis_media::Method::Whole {
                    whole += 1;
                } else {
                    chunked += 1;
                    chunks += plan.predicted_chunks();
                }
                if json {
                    writeln!(out, "{}", serde_json::json!({ "path": p.path, "plan": plan }))
                } else {
                    write_probe(&mut out, &p.path, probe, p.cached)
                        .and_then(|()| write!(out, "{}", plan.explain()))
                }
            }
            Err(e) => {
                failed += 1;
                writeln!(out, "{}\n  error   {e:#}", p.path.display())
            }
        };
    })?;
    if !json {
        writeln!(
            out,
            "\n{} file(s): {chunked} in {chunks} chunks, {whole} whole{}",
            chunked + whole + failed,
            if failed > 0 { format!(", {failed} could not be probed") } else { String::new() }
        )?;
    }
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_finds_videos_in_path_order_and_skips_work_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in ["b/film.MKV", "a/film.mp4", "a/notes.nfo", "a/subs.srt", ".xdis/part.mkv", "c.m2ts"] {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"").unwrap();
        }
        let found = sources(&[root.to_path_buf(), root.join("a/notes.nfo")]).unwrap();
        let rel: Vec<_> = found
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(rel, vec!["a/film.mp4", "b/film.MKV", "c.m2ts", "a/notes.nfo"]);
    }
}
