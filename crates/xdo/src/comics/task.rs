//! A unit's tasks, for either job: a chunk of comic pages (E2), or one command (E9). The driver
//! treats them alike; this module holds what differs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use xdo_jobs::comics::{Manifest, MANIFEST_FILE};
use xdo_jobs::exec::{Collect, ExecManifest, ExecSpec};
use xdo_ledger::FileStamp;
use xdo_zip::ChunkSpec;

use crate::job::{ExecJob, Job};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum TaskSpec {
    Chunk(ChunkSpec),
    Exec(ExecSpec),
}

impl TaskSpec {
    /// A task's spec as the ledger keeps it.
    pub(super) fn from_json(job: &Job, json: &str) -> serde_json::Result<TaskSpec> {
        Ok(match job {
            Job::Comics => TaskSpec::Chunk(serde_json::from_str(json)?),
            Job::Exec(_) => TaskSpec::Exec(serde_json::from_str(json)?),
        })
    }

    pub(super) fn to_value(&self) -> Value {
        match self {
            TaskSpec::Chunk(c) => serde_json::to_value(c),
            TaskSpec::Exec(e) => serde_json::to_value(e),
        }
        .expect("a task spec serializes")
    }

    pub(super) fn idx(&self) -> u32 {
        match self {
            TaskSpec::Chunk(c) => c.idx,
            TaskSpec::Exec(e) => e.idx,
        }
    }

    /// Pages for comics; one for a command.
    pub(super) fn pages(&self) -> u64 {
        match self {
            TaskSpec::Chunk(c) => c.pages.len() as u64,
            TaskSpec::Exec(_) => 1,
        }
    }

    /// How long the task may run (E5.2, E9.1).
    pub(super) fn timeout(&self, job: &Job, page_timeout: Duration) -> Duration {
        match (self, job) {
            (TaskSpec::Exec(e), Job::Exec(j)) => j.timeout(e.input_size),
            _ => page_timeout * (self.pages() as u32).max(1),
        }
    }

    /// Checks a task's output directory; returns its manifest as JSON.
    pub(super) fn check(&self, dir: &Path) -> Result<String, String> {
        Ok(match self {
            TaskSpec::Chunk(c) => serde_json::to_string(&xdo_jobs::comics::check_output(dir, c)?)
                .expect("a manifest serializes"),
            TaskSpec::Exec(e) => {
                serde_json::to_string(&xdo_jobs::exec::check_output(dir, e)?).expect("a manifest serializes")
            }
        })
    }
}

/// The files to pull for a task whose worker sent `manifest` (E4.4), the manifest included.
pub(super) fn files_to_pull(job: &Job, manifest: Value) -> Result<Vec<String>, String> {
    let mut files: Vec<String> = match job {
        Job::Comics => serde_json::from_value::<Manifest>(manifest)
            .map_err(|e| e.to_string())?
            .pages
            .into_iter()
            .map(|p| p.file)
            .collect(),
        Job::Exec(_) => serde_json::from_value::<ExecManifest>(manifest)
            .map_err(|e| e.to_string())?
            .files
            .into_iter()
            .map(|f| f.name)
            .collect(),
    };
    files.push(MANIFEST_FILE.into());
    Ok(files)
}

/// Stages one file for a command (E9.1): a hard link to it (or a copy, across filesystems) in
/// `tasks/0/`, and the task's spec. A hard link changes the source's ctime, so the source's stamp
/// after staging comes back too; anything else about it must be as planned.
pub(super) fn plan_exec(
    job: &ExecJob,
    src: &Path,
    stamp: FileStamp,
    tasks_dir: &Path,
) -> Result<(Vec<TaskSpec>, FileStamp), String> {
    let size = stamp.size;
    let name = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("not a UTF-8 file name: {}", src.display()))?
        .to_string();
    let output = match &job.output_extension {
        Some(ext) => Path::new(&name)
            .with_extension(ext)
            .to_string_lossy()
            .into_owned(),
        None => name.clone(),
    };
    let tmp = tasks_dir.with_extension("tmp");
    let staged = tmp.join("0");
    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(tasks_dir);
    fs::create_dir_all(&staged).map_err(|e| format!("create {}: {e}", staged.display()))?;
    let at = staged.join(&name);
    if let Err(e) = fs::hard_link(src, &at) {
        if e.kind() == io::ErrorKind::NotFound {
            return Err(format!("the input is gone: {}", src.display()));
        }
        fs::copy(src, &at).map_err(|e| format!("stage {}: {e}", src.display()))?;
    }
    fs::rename(&tmp, tasks_dir).map_err(|e| format!("publish staging: {e}"))?;
    let now = src
        .symlink_metadata()
        .map(|m| FileStamp::from_metadata(&m))
        .map_err(|e| format!("read {}: {e}", src.display()))?;
    if (now.size, now.mtime_ns, now.dev, now.ino) != (stamp.size, stamp.mtime_ns, stamp.dev, stamp.ino) {
        return Err("the source changed while it was being staged".into());
    }
    let specs = vec![TaskSpec::Exec(ExecSpec {
        idx: 0,
        argv: job.command.clone(),
        verify: job.verify.clone(),
        input: Some(name),
        input_size: size,
        output: Some(output),
        env: Vec::new(),
        collect: Collect::Output,
        fail_on_exit: true,
    })];
    Ok((specs, now))
}

/// Puts a command's output at `part`, next to where it is published, and checks it against the
/// manifest: its size and xxh3.
pub(super) fn pack_exec(done_dir: &Path, part: &Path) -> Result<(u64, String), String> {
    let path = done_dir.join(MANIFEST_FILE);
    let manifest: ExecManifest = fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let [file] = manifest.files.as_slice() else {
        return Err(format!(
            "{} names {} files, not one",
            path.display(),
            manifest.files.len()
        ));
    };
    let out: PathBuf = done_dir.join(&file.name);
    let _ = fs::remove_file(part);
    if fs::hard_link(&out, part).is_err() {
        fs::copy(&out, part).map_err(|e| format!("copy {} to {}: {e}", out.display(), part.display()))?;
    }
    let (size, xxh3) = xdo_zip::hash_file(part).map_err(|e| format!("hash {}: {e}", part.display()))?;
    if size != file.size || xxh3 != file.xxh3 {
        let _ = fs::remove_file(part);
        return Err(format!("{} does not match its manifest", out.display()));
    }
    Ok((size, xxh3))
}
