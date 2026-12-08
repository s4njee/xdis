//! Moving task inputs and outputs between the coordinator and workers (plan.md E4). The scheduler
//! sees only the [`Transport`] trait. [`LocalTransport`] moves nothing: the local worker reads and
//! writes the coordinator's staging directly. [`XsRsTransport`] runs the xs-rs CLI, one process
//! per batch.
//!
//! Paths: a task's directories are given relative to the coordinator's staging root
//! (`<run>/units`): `<unit>/tasks/<idx>` for its input and `<unit>/incoming/<idx>` for its output. A
//! remote worker keeps the same relative layout under its session scratch: `<scratch>/in/...` and
//! `<scratch>/out/...`.

mod xsrs;

use std::path::{Path, PathBuf};

pub use xsrs::XsRsTransport;

/// A file this large or larger is pushed with several xs-rs streams, and a whole-file job keeps
/// at most `slots` of them in a worker's scratch (E9.2).
pub const LARGE_FILE: u64 = 1 << 30;

/// One task's directories, relative to the staging root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDirs {
    pub task_id: i64,
    /// `<unit>/tasks/<idx>`
    pub input: PathBuf,
    /// `<unit>/incoming/<idx>`
    pub output: PathBuf,
}

/// The same task's directories as the worker sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerDirs {
    pub input: String,
    pub output: String,
}

/// How one task's transfer ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Success,
    Failed(String),
    Cancelled,
    /// The transfer may or may not have happened; the task's files must be checked, never trusted.
    Unknown(String),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("path is not valid UTF-8, which the control protocol needs: {0}")]
    NotUtf8(PathBuf),
    #[error("the worker has not reported its scratch directory")]
    NoScratch,
}

pub trait Transport: Send + Sync {
    /// True when the worker shares the coordinator's filesystem, so `push` and `pull` are not
    /// needed and the task skips the `pushing` and `pulling` states.
    fn is_local(&self) -> bool;
    /// Where the worker reads the task's input and writes its output. `scratch` is the session's
    /// scratch root from `hello_ack` (remote workers only).
    fn worker_dirs(&self, scratch: Option<&str>, task: &TaskDirs) -> Result<WorkerDirs, Error>;
    /// Copies each task's input directory (every file in it) to the worker.
    fn push(&self, scratch: &str, batch: &[TaskDirs]) -> Vec<(i64, Outcome)>;
    /// Copies the named files of each task's output (relative to its output directory) back into
    /// staging. Every file is checked by the caller afterwards (E4.4).
    fn pull(&self, scratch: &str, batch: &[(TaskDirs, Vec<String>)]) -> Vec<(i64, Outcome)>;
    /// Stops every transfer in progress; they return `Cancelled`.
    fn cancel_all(&self);
}

/// The local worker reads and writes staging in place.
#[derive(Debug, Clone)]
pub struct LocalTransport {
    pub root: PathBuf,
}

fn utf8(path: &Path) -> Result<String, Error> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::NotUtf8(path.to_path_buf()))
}

impl Transport for LocalTransport {
    fn is_local(&self) -> bool {
        true
    }

    fn worker_dirs(&self, _scratch: Option<&str>, task: &TaskDirs) -> Result<WorkerDirs, Error> {
        Ok(WorkerDirs {
            input: utf8(&self.root.join(&task.input))?,
            output: utf8(&self.root.join(&task.output))?,
        })
    }

    fn push(&self, _scratch: &str, batch: &[TaskDirs]) -> Vec<(i64, Outcome)> {
        batch.iter().map(|t| (t.task_id, Outcome::Success)).collect()
    }

    fn pull(&self, _scratch: &str, batch: &[(TaskDirs, Vec<String>)]) -> Vec<(i64, Outcome)> {
        batch.iter().map(|(t, _)| (t.task_id, Outcome::Success)).collect()
    }

    fn cancel_all(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> TaskDirs {
        TaskDirs {
            task_id: 3,
            input: "9/tasks/3".into(),
            output: "9/incoming/3".into(),
        }
    }

    #[test]
    fn local_transport_hands_out_staging_paths() {
        let t = LocalTransport {
            root: "/lib/.xdis/runs/r/units".into(),
        };
        let dirs = t.worker_dirs(None, &task()).unwrap();
        assert_eq!(dirs.input, "/lib/.xdis/runs/r/units/9/tasks/3");
        assert_eq!(dirs.output, "/lib/.xdis/runs/r/units/9/incoming/3");
        assert_eq!(t.push("", &[task()]), [(3, Outcome::Success)]);
        assert_eq!(t.pull("", &[(task(), vec![])]), [(3, Outcome::Success)]);
        assert!(t.is_local());
    }

    #[test]
    fn non_utf8_paths_are_refused() {
        use std::os::unix::ffi::OsStrExt;
        let t = LocalTransport {
            root: PathBuf::from(std::ffi::OsStr::from_bytes(b"/lib/\xff")),
        };
        assert!(matches!(t.worker_dirs(None, &task()), Err(Error::NotUtf8(_))));
    }
}
