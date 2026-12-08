//! Moving task inputs and outputs between the coordinator and workers (plan.md E4). The scheduler
//! sees only this trait. [`LocalTransport`] moves nothing: the local worker reads and writes the
//! coordinator's staging directly. `XsRsTransport`, which runs the xs-rs CLI, arrives with step 5.

use std::path::{Path, PathBuf};

/// One task's directories on the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDirs {
    pub task_id: i64,
    /// The task input in staging: `units/<unit>/tasks/<idx>`.
    pub input: PathBuf,
    /// Where its output lands on the coordinator, unverified: `units/<unit>/incoming/<idx>`.
    pub incoming: PathBuf,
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
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("path is not valid UTF-8, which the control protocol needs: {0}")]
    NotUtf8(PathBuf),
}

pub trait Transport: Send {
    /// True when the worker shares the coordinator's filesystem, so `push` and `pull` are no-ops
    /// and the task skips the `pushing` and `pulling` states.
    fn is_local(&self) -> bool;
    fn worker_dirs(&self, task: &TaskDirs) -> Result<WorkerDirs, Error>;
    fn push(&mut self, batch: &[TaskDirs]) -> Vec<(i64, Outcome)>;
    fn pull(&mut self, batch: &[TaskDirs]) -> Vec<(i64, Outcome)>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LocalTransport;

fn utf8(path: &Path) -> Result<String, Error> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::NotUtf8(path.to_path_buf()))
}

impl Transport for LocalTransport {
    fn is_local(&self) -> bool {
        true
    }

    fn worker_dirs(&self, task: &TaskDirs) -> Result<WorkerDirs, Error> {
        Ok(WorkerDirs {
            input: utf8(&task.input)?,
            output: utf8(&task.incoming)?,
        })
    }

    fn push(&mut self, batch: &[TaskDirs]) -> Vec<(i64, Outcome)> {
        batch.iter().map(|t| (t.task_id, Outcome::Success)).collect()
    }

    fn pull(&mut self, batch: &[TaskDirs]) -> Vec<(i64, Outcome)> {
        batch.iter().map(|t| (t.task_id, Outcome::Success)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_transport_hands_out_staging_paths() {
        let mut t = LocalTransport;
        let task = TaskDirs {
            task_id: 3,
            input: "/lib/.xdo/t/3".into(),
            incoming: "/lib/.xdo/i/3".into(),
        };
        let dirs = t.worker_dirs(&task).unwrap();
        assert_eq!(
            (dirs.input.as_str(), dirs.output.as_str()),
            ("/lib/.xdo/t/3", "/lib/.xdo/i/3")
        );
        assert_eq!(t.push(std::slice::from_ref(&task)), [(3, Outcome::Success)]);
        assert_eq!(t.pull(&[task]), [(3, Outcome::Success)]);
        assert!(t.is_local());
    }

    #[test]
    fn non_utf8_paths_are_refused() {
        use std::os::unix::ffi::OsStrExt;
        let bad = PathBuf::from(std::ffi::OsStr::from_bytes(b"/lib/\xff"));
        let task = TaskDirs {
            task_id: 1,
            input: bad.clone(),
            incoming: bad,
        };
        assert!(matches!(
            LocalTransport.worker_dirs(&task),
            Err(Error::NotUtf8(_))
        ));
    }
}
