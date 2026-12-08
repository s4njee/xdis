//! A unit's tasks, for either job: a chunk of comic pages (E2), or one command (E9). The driver
//! treats them alike; this module holds what differs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use std::sync::Arc;
use xdis_jobs::comics::{Manifest, MANIFEST_FILE};

use xdis_jobs::exec::{Change, Collect, ExecManifest, ExecSpec};
use xdis_ledger::FileStamp;
use xdis_zip::ChunkSpec;

use crate::job::{ExecJob, Job};
use crate::xd::{expand, mirror_path, XdJob};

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
            Job::Exec(_) | Job::Xd(_) => TaskSpec::Exec(serde_json::from_str(json)?),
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
            // fd has no deadline; a week stands for none.
            (_, Job::Xd(_)) => Duration::from_secs(7 * 24 * 3600),
            (TaskSpec::Exec(e), Job::Exec(j)) => j.timeout(e.input_size),
            _ => page_timeout * (self.pages() as u32).max(1),
        }
    }

    /// Checks a task's output directory; returns its manifest as JSON.
    pub(super) fn check(&self, dir: &Path) -> Result<String, String> {
        Ok(match self {
            TaskSpec::Chunk(c) => serde_json::to_string(&xdis_jobs::comics::check_output(dir, c)?)
                .expect("a manifest serializes"),
            TaskSpec::Exec(e) => {
                serde_json::to_string(&xdis_jobs::exec::check_output(dir, e)?).expect("a manifest serializes")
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
        Job::Exec(_) | Job::Xd(_) => serde_json::from_value::<ExecManifest>(manifest)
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
        path: None,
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
    let (size, xxh3) = xdis_zip::hash_file(part).map_err(|e| format!("hash {}: {e}", part.display()))?;
    if size != file.size || xxh3 != file.xxh3 {
        let _ = fs::remove_file(part);
        return Err(format!("{} does not match its manifest", out.display()));
    }
    Ok((size, xxh3))
}

// ---------------------------------------------------------------------------------------------
// xd (E13)

fn utf8(s: &std::ffi::OsStr, what: &str) -> Result<String, String> {
    s.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{what} is not UTF-8, which xd cannot send to a worker yet; run it with fd"))
}

/// Stages a path fd found: a regular file is linked into the mirror `tasks/0/<path>`, so any worker
/// may run it; anything else runs only on this machine, with nothing staged.
pub(super) fn plan_xd(
    job: &XdJob,
    src: &Path,
    stamp: FileStamp,
    tasks_dir: &Path,
) -> Result<(Vec<TaskSpec>, FileStamp), String> {
    let printed = job
        .printed
        .get(src)
        .ok_or_else(|| format!("fd did not find {} this time", src.display()))?;
    let path = utf8(printed, "the path")?;
    let argv = job
        .template
        .iter()
        .map(|a| utf8(a, "the command"))
        .collect::<Result<Vec<_>, _>>()?;
    let tmp = tasks_dir.with_extension("tmp");
    let _ = fs::remove_dir_all(&tmp);
    let _ = fs::remove_dir_all(tasks_dir);
    let root = tmp.join("0");
    fs::create_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
    let regular = src.symlink_metadata().is_ok_and(|m| m.is_file());
    let mut input = None;
    if regular {
        let mirror = mirror_path(printed);
        let at = root.join(&mirror);
        fs::create_dir_all(at.parent().expect("has a parent")).map_err(|e| format!("stage: {e}"))?;
        if fs::hard_link(src, &at).is_err() {
            fs::copy(src, &at).map_err(|e| format!("stage {}: {e}", src.display()))?;
        }
        input = Some(utf8(mirror.as_os_str(), "the path")?);
    }
    fs::rename(&tmp, tasks_dir).map_err(|e| format!("publish staging: {e}"))?;
    let now = src
        .symlink_metadata()
        .map(|m| FileStamp::from_metadata(&m))
        .map_err(|e| format!("read {}: {e}", src.display()))?;
    if (now.size, now.mtime_ns, now.dev, now.ino) != (stamp.size, stamp.mtime_ns, stamp.dev, stamp.ino) {
        return Err("the file changed while it was being staged".into());
    }
    let spec = ExecSpec {
        idx: 0,
        argv,
        verify: None,
        input,
        input_size: stamp.size,
        output: None,
        env: job.env.clone(),
        collect: Collect::Changes,
        path: Some(path),
        fail_on_exit: false,
    };
    Ok((vec![TaskSpec::Exec(spec)], now))
}

impl TaskSpec {
    /// Only this machine can run it: an xd path that is not a regular file.
    pub(super) fn local_only(&self, job: &Job) -> bool {
        matches!((self, job), (TaskSpec::Exec(e), Job::Xd(_)) if e.input.is_none())
    }

    /// The spec to send to a worker, and the working directory a local xd task runs in. An xd
    /// command is expanded here, as fd would expand it (E13.2): on this machine with the real
    /// path, in the real directory (E13.3); elsewhere with the path in the mirror (E13.4).
    pub(super) fn for_worker(&self, job: &Job, local: bool) -> (Value, Option<String>) {
        let (TaskSpec::Exec(e), Job::Xd(x)) = (self, job) else {
            return (self.to_value(), None);
        };
        let mut e = e.clone();
        let printed = e.path.clone().unwrap_or_default();
        let template: Vec<std::ffi::OsString> = e.argv.iter().map(Into::into).collect();
        let at = if local {
            std::ffi::OsString::from(&printed)
        } else {
            mirror_path(printed.as_ref()).into_os_string()
        };
        e.argv = expand(&template, &at)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        if local {
            e.collect = Collect::Nothing;
            e.input = None;
            e.env = Vec::new();
            return (
                serde_json::to_value(e).expect("serializes"),
                Some(x.cwd.display().to_string()),
            );
        }
        (serde_json::to_value(e).expect("serializes"), None)
    }
}

/// What an xd task left, once its files are published.
#[derive(Debug)]
pub(super) struct XdDone {
    pub exit: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Lines for stderr: deletions that were not applied.
    pub notes: Vec<String>,
    /// Why a file could not be published; it stays in staging.
    pub conflict: Option<String>,
}

pub(super) struct XdFinish {
    pub job: Arc<XdJob>,
    pub done_dir: PathBuf,
    pub src: PathBuf,
    pub stamp: FileStamp,
    pub printed: std::ffi::OsString,
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((xdis_zip::hash_file(a), xdis_zip::hash_file(b)), (Ok(x), Ok(y)) if x == y)
}

/// Publishes what a remote xd command created or changed (E13.4): a new file only where nothing
/// is; the changed input only if it is unchanged here since it was staged.
pub(super) fn finish_xd(f: &XdFinish) -> Result<XdDone, String> {
    let path = f.done_dir.join(MANIFEST_FILE);
    let manifest: ExecManifest = fs::read(&path)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let absolute = Path::new(&f.printed).is_absolute();
    let real = |rel: &str| {
        if absolute {
            Path::new("/").join(rel)
        } else {
            f.job.cwd.join(rel)
        }
    };
    let mut notes = Vec::new();
    let mut conflicts = Vec::new();
    for file in &manifest.files {
        let (Some(rel), Some(change)) = (&file.path, &file.change) else {
            continue;
        };
        let from = f.done_dir.join(&file.name);
        let dst = real(rel);
        let unchanged = || {
            dst.symlink_metadata()
                .is_ok_and(|m| FileStamp::from_metadata(&m) == f.stamp)
        };
        let result = match change {
            Change::Changed if dst == f.src && unchanged() => replace(&from, &dst),
            Change::Changed => Err(format!("{} changed here too", dst.display())),
            Change::New => publish_new(&from, &dst),
        };
        if let Err(e) = result {
            conflicts.push(format!("{e}; the remote result is in {}", from.display()));
        }
    }
    for rel in &manifest.deleted {
        let dst = real(rel);
        let unchanged = dst
            .symlink_metadata()
            .is_ok_and(|m| FileStamp::from_metadata(&m) == f.stamp);
        if f.job.apply_deletes && dst == f.src && unchanged {
            fs::remove_file(&dst).map_err(|e| format!("delete {}: {e}", dst.display()))?;
        } else {
            notes.push(format!(
                "xd: the command deleted {} remotely; it is kept here",
                dst.display()
            ));
        }
    }
    Ok(XdDone {
        exit: manifest.exit,
        stdout: manifest.stdout,
        stderr: manifest.stderr,
        notes,
        conflict: (!conflicts.is_empty()).then(|| conflicts.join("\n")),
    })
}

/// A temporary name beside `dst`.
fn beside(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .map_or_else(Default::default, |n| n.to_string_lossy().into_owned());
    dst.with_file_name(format!(".xdis-part-{}-{name}", std::process::id()))
}

fn publish_new(from: &Path, dst: &Path) -> Result<(), String> {
    if let Some(dir) = dst.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    let linked = match fs::hard_link(from, dst) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            let tmp = beside(dst);
            fs::copy(from, &tmp).map_err(|e| format!("copy to {}: {e}", tmp.display()))?;
            let r = fs::hard_link(&tmp, dst);
            let _ = fs::remove_file(&tmp);
            r
        }
        r => r,
    };
    match linked {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && same_file(from, dst) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            Err(format!("{} already exists", dst.display()))
        }
        Err(e) => Err(format!("publish {}: {e}", dst.display())),
    }
}

fn replace(from: &Path, dst: &Path) -> Result<(), String> {
    let tmp = beside(dst);
    let _ = fs::remove_file(&tmp);
    if fs::hard_link(from, &tmp).is_err() {
        fs::copy(from, &tmp).map_err(|e| format!("copy to {}: {e}", tmp.display()))?;
    }
    if let Ok(meta) = dst.metadata() {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    fs::rename(&tmp, dst).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("replace {}: {e}", dst.display())
    })
}
