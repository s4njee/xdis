//! `xdis probe`, `xdis scenes`, `xdis plan --explain` and `xdis split` (backlog-ffmpeg.md F1 and
//! F2): probe video sources once and find their scene cuts, keeping both in the ledger; show how
//! each would be split into chunks; and cut one into checked segments with the chunk layout
//! beside them.
//!
//! Probing reads each file once (the packet scan demuxes all of it), so a directory of films is
//! probed a few files at a time, and a rerun reads only the files that changed since.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};

use anyhow::Context;
use xdis_ledger::{FileStamp, Ledger};
use xdis_media::{layout, probe, scenes, segment, split, Probe, ProbeOptions, SceneOptions, SplitPlan, SplitSettings, PROBE_VERSION, SCENES_VERSION};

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

/// Every probe, sorted by path, with nothing printed.
fn probe_sorted(ledger: &mut Ledger, req: &ProbeRequest) -> anyhow::Result<Vec<Probed>> {
    let mut all = Vec::new();
    probe_all(ledger, req, |p| all.push(p))?;
    all.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(all)
}

/// The newest scene list the ledger has for `path`, as `(detector, frames)`.
fn stored_scenes(ledger: &Ledger, path: &Path) -> anyhow::Result<Option<(String, Vec<u64>)>> {
    let Ok(stamp) = stamp(path) else { return Ok(None) };
    Ok(ledger
        .scenes(path, stamp, SCENES_VERSION)?
        .and_then(|(detector, json)| Some((detector, serde_json::from_str(&json).ok()?))))
}

/// `xdis plan --explain`: the probe and the split plan of each file, then a total. Uses each
/// file's newest scene list, if `xdis scenes` made one. Returns the number of files that could
/// not be probed.
pub fn plan_cmd(
    ledger: &mut Ledger,
    req: &ProbeRequest,
    settings: &SplitSettings,
    json: bool,
) -> anyhow::Result<usize> {
    let all = probe_sorted(ledger, req)?;
    let mut out = std::io::stdout().lock();
    let (mut failed, mut whole, mut chunked, mut chunks) = (0usize, 0usize, 0usize, 0usize);
    for p in &all {
        match &p.result {
            Ok(probe) => {
                let scenes = stored_scenes(ledger, &p.path)?;
                let plan: SplitPlan = split::choose(probe, settings, scenes.as_ref().map(|s| s.1.as_slice()));
                if plan.method == xdis_media::Method::Whole {
                    whole += 1;
                } else {
                    chunked += 1;
                    chunks += plan.predicted_chunks();
                }
                if json {
                    writeln!(out, "{}", serde_json::json!({ "path": p.path, "plan": plan }))?;
                } else {
                    write_probe(&mut out, &p.path, probe, p.cached)?;
                    if let Some((detector, list)) = &scenes {
                        writeln!(out, "  scenes  {} cuts ({detector})", list.len())?;
                    }
                    write!(out, "{}", plan.explain())?;
                }
            }
            Err(e) => {
                failed += 1;
                writeln!(out, "{}\n  error   {e:#}", p.path.display())?;
            }
        }
    }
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

/// `xdis scenes`: finds the scene cuts of each source that has no list from these settings yet,
/// `req.jobs` files at a time, and keeps them in the ledger. Returns the number of files that
/// failed.
pub fn scenes_cmd(ledger: &mut Ledger, req: &ProbeRequest, opts: &SceneOptions) -> anyhow::Result<usize> {
    let all = probe_sorted(ledger, req)?;
    let detector = opts.detector();
    let mut out = std::io::stdout().lock();
    let mut failed = 0;
    let mut todo = VecDeque::new();
    for p in all {
        let probe = match p.result {
            Ok(probe) => probe,
            Err(e) => {
                failed += 1;
                writeln!(out, "{}\n  error   {e:#}", p.path.display())?;
                continue;
            }
        };
        let Some(video) = probe.video.as_ref() else {
            writeln!(out, "{}\n  scenes  no video", p.path.display())?;
            continue;
        };
        let stamp = stamp(&p.path)?;
        if !req.refresh {
            if let Some(json) = ledger.scenes_by(&p.path, stamp, SCENES_VERSION, &detector)? {
                let n = serde_json::from_str::<Vec<u64>>(&json).map_or(0, |v| v.len());
                writeln!(out, "{}\n  scenes  {n} cuts (from the ledger)", p.path.display())?;
                continue;
            }
        }
        todo.push_back((p.path, stamp, video.index));
    }

    let scratch = std::env::temp_dir();
    let queue = Arc::new(Mutex::new(todo));
    let (tx, rx) = mpsc::channel::<(PathBuf, FileStamp, Result<Vec<u64>, scenes::Error>)>();
    std::thread::scope(|scope| -> anyhow::Result<()> {
        for _ in 0..req.jobs.max(1) {
            let (queue, tx, scratch) = (Arc::clone(&queue), tx.clone(), scratch.clone());
            scope.spawn(move || loop {
                let Some((path, stamp, index)) = queue.lock().expect("queue lock").pop_front() else {
                    break;
                };
                let result = scenes::detect(&path, index, opts, &scratch);
                if tx.send((path, stamp, result)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for (path, before, result) in rx {
            match result {
                Ok(frames) => {
                    if stamp(&path).is_ok_and(|after| after == before) {
                        let json = serde_json::to_string(&frames)?;
                        ledger.store_scenes(&path, before, SCENES_VERSION, &detector, &json, xdis_ledger::now_ms())?;
                    }
                    writeln!(out, "{}\n  scenes  {} cuts", path.display(), frames.len())?;
                }
                Err(e) => {
                    failed += 1;
                    writeln!(out, "{}\n  error   {e:#}", path.display())?;
                }
            }
        }
        Ok(())
    })?;
    Ok(failed)
}

/// What `xdis split` needs besides the source.
pub struct SplitRequest {
    pub source: PathBuf,
    pub out_dir: PathBuf,
    pub settings: SplitSettings,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub dry_run: bool,
}

/// `xdis split`: plans `source` (using its stored scene list, if any), cuts it into segments in
/// `out_dir` by stream copy, checks every segment's packet count, and writes `chunks.json` there:
/// the plan, the layout, and for each chunk its segments and trim. With `dry_run`, prints the plan
/// and the ffmpeg command instead.
pub fn split_cmd(ledger: &mut Ledger, req: &SplitRequest) -> anyhow::Result<()> {
    let probe_req = ProbeRequest {
        paths: vec![req.source.clone()],
        ffprobe: req.ffprobe.clone(),
        refresh: false,
        jobs: 1,
    };
    let probed = probe_sorted(ledger, &probe_req)?
        .into_iter()
        .next()
        .context("nothing to split")?;
    let probe = probed.result?;
    let video = probe.video.as_ref().context("the source has no video stream")?;
    let scenes = stored_scenes(ledger, &req.source)?;
    let plan = split::choose(&probe, &req.settings, scenes.as_ref().map(|s| s.1.as_slice()));
    let layout = layout::layout(video, &plan.chunks).map_err(|e| anyhow::anyhow!("cannot lay out the chunks: {e}"))?;

    let mut out = std::io::stdout().lock();
    write_probe(&mut out, &req.source, &probe, probed.cached)?;
    write!(out, "{}", plan.explain())?;
    let trimmed = layout.chunks.iter().filter(|c| !c.is_exact()).count();
    writeln!(
        out,
        "  layout  {} segments; {} chunks, {trimmed} trimmed, {} frames of padding",
        layout.segments.len(),
        layout.chunks.len(),
        layout.padded_frames()
    )?;
    let args = layout.split_args(&req.source, video.index, &req.out_dir);
    if req.dry_run {
        let line: Vec<String> = std::iter::once(req.ffmpeg.as_os_str())
            .chain(args.iter().map(|a| a.as_os_str()))
            .map(|a| shell_word(&a.to_string_lossy()))
            .collect();
        writeln!(out, "  run     {}", line.join(" "))?;
        return Ok(());
    }

    if req.out_dir.join("chunks.json").exists() {
        anyhow::bail!(
            "{} already holds a split (chunks.json); remove it or choose another --out",
            req.out_dir.display()
        );
    }
    out.flush()?;
    let started = std::time::Instant::now();
    let paths = segment::split(&req.ffmpeg, &req.ffprobe, &req.source, video.index, &layout, &req.out_dir)?;
    let manifest = serde_json::json!({
        "source": req.source,
        "video_index": video.index,
        "frames": video.frames,
        "scenes": scenes.as_ref().map(|s| &s.0),
        "plan": plan,
        "layout": layout,
    });
    let tmp = req.out_dir.join("chunks.json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&manifest)?)?;
    std::fs::rename(&tmp, req.out_dir.join("chunks.json"))?;
    writeln!(
        out,
        "  split   {} segments checked in {:.1} s, in {}",
        paths.len(),
        started.elapsed().as_secs_f64(),
        req.out_dir.display()
    )?;
    Ok(())
}

/// `word` quoted for a POSIX shell when it needs it.
fn shell_word(word: &str) -> String {
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,%+@".contains(c)) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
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

    #[test]
    fn shell_words_are_quoted_only_when_needed() {
        assert_eq!(shell_word("-segment_frames"), "-segment_frames");
        assert_eq!(shell_word("/films/12 Angry Men.mkv"), "'/films/12 Angry Men.mkv'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
    }
}
