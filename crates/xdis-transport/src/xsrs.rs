//! [`XsRsTransport`]: one xs-rs process per batch (plan.md E4.1):
//!
//! ```sh
//! xs-rs -a --no-fallback --rsync-path=<worker xs-rs> -e "<ssh> -F <private config>" \
//!       --progress=json -0 --files-from=<list> <src-root>/ <dst-root>/
//! ```
//!
//! The NUL-separated list names every file, never a directory. xs-rs writes its JSON records on
//! stderr, between its text messages (xsyncv4 `docs/json.md`); the `complete` record and the exit
//! code decide the batch's outcome, and the text lines explain a failure.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;

use crate::{utf8, Error, Outcome, TaskDirs, Transport, WorkerDirs};

pub struct XsRsTransport {
    /// The coordinator's xs-rs.
    pub xs_rs: PathBuf,
    /// The worker's xs-rs, given to `--rsync-path` (a remote shell expands a leading `~/`).
    pub remote_xs_rs: String,
    /// The remote shell for `-e`, such as `ssh -F /home/me/.cache/xdis/ssh/apollo.conf`.
    pub rsh: String,
    pub host: String,
    /// The coordinator's staging root (`<run>/units`).
    pub root: PathBuf,
    /// Where batch file lists are written.
    pub tmp: PathBuf,
    running: Mutex<HashMap<u64, u32>>,
    next_batch: AtomicU64,
    /// Raised by `cancel_all`; a batch that started under an older value was cancelled.
    generation: AtomicU64,
}

/// What one xs-rs run reported.
#[derive(Debug)]
struct Run {
    exit: Option<i32>,
    complete: bool,
    errors: Vec<String>,
    stderr: String,
    cancelled: bool,
}

impl Run {
    fn describe(&self) -> String {
        let mut text = match self.exit {
            Some(code) => format!("xs-rs exited {code}"),
            None => "xs-rs was killed".into(),
        };
        if !self.complete {
            text.push_str(" without a complete record");
        }
        for e in &self.errors {
            text.push_str(&format!("; {e}"));
        }
        let stderr = self.stderr.trim();
        if !stderr.is_empty() {
            text.push_str(&format!(": {}", stderr.lines().last().unwrap_or(stderr)));
        }
        text
    }
}

impl XsRsTransport {
    pub fn new(
        xs_rs: PathBuf,
        remote_xs_rs: String,
        rsh: String,
        host: String,
        root: PathBuf,
        tmp: PathBuf,
    ) -> Self {
        XsRsTransport {
            xs_rs,
            remote_xs_rs,
            rsh,
            host,
            root,
            tmp,
            running: Mutex::new(HashMap::new()),
            next_batch: AtomicU64::new(0),
            generation: AtomicU64::new(0),
        }
    }

    /// Copies the listed files (relative to `src`) to `dst`. Either side may be `host:path`.
    /// `streams` sets `-j` (xs-rs splits one large file across that many streams).
    fn run(&self, files: &[PathBuf], src: &str, dst: &str, streams: Option<u32>) -> Result<Run, String> {
        let generation = self.generation.load(Ordering::SeqCst);
        let batch = self.next_batch.fetch_add(1, Ordering::SeqCst);
        fs::create_dir_all(&self.tmp).map_err(|e| format!("create {}: {e}", self.tmp.display()))?;
        let list_path = self
            .tmp
            .join(format!("xs-rs-list-{}-{batch}", std::process::id()));
        let mut list = Vec::new();
        for f in files {
            list.extend_from_slice(f.as_os_str().as_bytes());
            list.push(0);
        }
        fs::write(&list_path, list).map_err(|e| format!("write {}: {e}", list_path.display()))?;
        let spawned = Command::new(&self.xs_rs)
            .arg("-a")
            .arg("--no-fallback")
            .arg(format!("--rsync-path={}", self.remote_xs_rs))
            .arg("-e")
            .arg(&self.rsh)
            .arg("--progress=json")
            .arg("-0")
            .arg(format!("--files-from={}", list_path.display()))
            .args(streams.map(|n| format!("-j{n}")))
            .arg(src)
            .arg(dst)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let _ = fs::remove_file(&list_path);
                return Err(format!("could not run {}: {e}", self.xs_rs.display()));
            }
        };
        self.running
            .lock()
            .expect("running lock")
            .insert(batch, child.id());
        if self.generation.load(Ordering::SeqCst) != generation {
            // cancel_all ran between the check above and the registration.
            let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGTERM);
        }
        let mut stderr_pipe = child.stderr.take().expect("piped");
        let stderr = thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr_pipe.read_to_string(&mut text);
            text
        });
        let stdout: Vec<String> = BufReader::new(child.stdout.take().expect("piped"))
            .lines()
            .map_while(Result::ok)
            .collect();
        let status = child.wait().map_err(|e| format!("wait for xs-rs: {e}"))?;
        self.running.lock().expect("running lock").remove(&batch);
        let _ = fs::remove_file(&list_path);
        let stderr = stderr.join().unwrap_or_default();
        // The records are on stderr (stdout is read too, in case a build moves them there); the
        // other stderr lines are kept as the error text.
        let mut complete = false;
        let mut errors = Vec::new();
        let mut text = String::new();
        for line in stdout.iter().map(String::as_str).chain(stderr.lines()) {
            match serde_json::from_str::<serde_json::Value>(line) {
                Ok(record) if record.get("type").is_some() => match record["type"].as_str() {
                    Some("complete") => complete = record["success"].as_bool().unwrap_or(false),
                    Some("error") => errors.push(record["message"].as_str().unwrap_or(line).to_string()),
                    _ => {}
                },
                _ if stderr.contains(line) => {
                    text.push_str(line);
                    text.push('\n');
                }
                _ => {}
            }
        }
        Ok(Run {
            exit: status.code(),
            complete,
            errors,
            stderr: text,
            cancelled: self.generation.load(Ordering::SeqCst) != generation,
        })
    }
}

impl XsRsTransport {
    /// Copies `files` (relative to `src_root`) into `remote_dir` on the worker host, keeping their
    /// relative paths. Used to deploy the worker binary (E11.1).
    pub fn send_files(&self, src_root: &Path, files: &[PathBuf], remote_dir: &str) -> Outcome {
        let src = format!("{}/", src_root.display());
        let dst = format!("{}:{}/", self.host, remote_dir.trim_end_matches('/'));
        match self.run(files, &src, &dst, None) {
            Err(e) => Outcome::Failed(e),
            Ok(run) if run.cancelled => Outcome::Cancelled,
            Ok(run) if run.exit == Some(0) && run.complete => Outcome::Success,
            Ok(run) => Outcome::Failed(run.describe()),
        }
    }
}

/// Streams for a push whose largest file is `largest` bytes: 8 from [`LARGE_FILE`] up (E9.2), and
/// otherwise xs-rs's default.
fn push_streams(largest: u64) -> Option<u32> {
    (largest >= crate::LARGE_FILE).then_some(8)
}

/// Every regular file under `dir`, relative to `base`.
fn files_under(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(base.join(dir))? {
        let entry = entry?;
        let rel = dir.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files_under(base, &rel, out)?;
        } else if kind.is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

fn all(batch: impl Iterator<Item = i64>, outcome: Outcome) -> Vec<(i64, Outcome)> {
    batch.map(|id| (id, outcome.clone())).collect()
}

impl Transport for XsRsTransport {
    fn is_local(&self) -> bool {
        false
    }

    fn worker_dirs(&self, scratch: Option<&str>, task: &TaskDirs) -> Result<WorkerDirs, Error> {
        let scratch = Path::new(scratch.ok_or(Error::NoScratch)?);
        Ok(WorkerDirs {
            input: utf8(&scratch.join("in").join(&task.input))?,
            output: utf8(&scratch.join("out").join(&task.output))?,
        })
    }

    fn push(&self, scratch: &str, batch: &[TaskDirs]) -> Vec<(i64, Outcome)> {
        let ids = || batch.iter().map(|t| t.task_id);
        let mut files = Vec::new();
        for t in batch {
            if let Err(e) = files_under(&self.root, &t.input, &mut files) {
                return all(ids(), Outcome::Failed(format!("list {}: {e}", t.input.display())));
            }
        }
        let src = format!("{}/", self.root.display());
        let dst = format!("{}:{scratch}/in/", self.host);
        let largest = files
            .iter()
            .filter_map(|f| fs::metadata(self.root.join(f)).ok())
            .map(|m| m.len())
            .max()
            .unwrap_or(0);
        match self.run(&files, &src, &dst, push_streams(largest)) {
            Err(e) => all(ids(), Outcome::Failed(e)),
            Ok(run) if run.cancelled => all(ids(), Outcome::Cancelled),
            Ok(run) if run.exit == Some(0) && run.complete => all(ids(), Outcome::Success),
            Ok(run) => all(ids(), Outcome::Unknown(run.describe())),
        }
    }

    fn pull(&self, scratch: &str, batch: &[(TaskDirs, Vec<String>)]) -> Vec<(i64, Outcome)> {
        let ids = || batch.iter().map(|(t, _)| t.task_id);
        let files: Vec<PathBuf> = batch
            .iter()
            .flat_map(|(t, names)| names.iter().map(|n| t.output.join(n)))
            .collect();
        let src = format!("{}:{scratch}/out/", self.host);
        let dst = format!("{}/", self.root.display());
        match self.run(&files, &src, &dst, None) {
            Err(e) => all(ids(), Outcome::Failed(e)),
            Ok(run) if run.cancelled => all(ids(), Outcome::Cancelled),
            Ok(run) if run.exit == Some(0) && run.complete => all(ids(), Outcome::Success),
            // Exit 23 or 24 means some files did not arrive: the caller checks each task (E4.1).
            Ok(run) => all(ids(), Outcome::Unknown(run.describe())),
        }
    }

    fn cancel_all(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        for pid in self.running.lock().expect("running lock").values() {
            // xs-rs exits 20 on SIGTERM and removes its temporary files on both hosts.
            let _ = killpg(Pid::from_raw(*pid as i32), Signal::SIGTERM);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_files_get_eight_streams() {
        assert_eq!(push_streams(0), None);
        assert_eq!(push_streams(crate::LARGE_FILE - 1), None);
        assert_eq!(push_streams(crate::LARGE_FILE), Some(8));
    }
}
