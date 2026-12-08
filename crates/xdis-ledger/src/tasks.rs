//! Units, tasks and leases. A lease is `(task, epoch)`: every grant raises the task's epoch and
//! opens one row in `attempts`, and every later transition names the epoch it holds, so a late
//! message from an expired lease changes nothing (plan.md E5.2).
//!
//! Invariants, kept by doing each transition in one transaction (`tests/crash.rs` checks them
//! after random kills):
//! - `tasks.epoch` equals the task's number of `attempts` rows.
//! - A task in a leased state has exactly one open attempt (`ended_at IS NULL`), whose epoch is
//!   the task's epoch. Any other task has none.
//! - `tasks.failures` equals the number of its attempts with `counted = 1`.

use std::path::PathBuf;

use rusqlite::{params, OptionalExtension};

use crate::runs::path_blob;
use crate::states::{ErrorClass, TaskState};
use crate::time::now_ms;
use crate::{Error, FileStamp, Ledger, Result};

#[derive(Debug, Clone)]
pub struct NewUnit {
    pub path: PathBuf,
    pub ordinal: u64,
    pub stamp: FileStamp,
}

#[derive(Debug, Clone)]
pub struct NewTask {
    pub idx: u32,
    pub spec_json: String,
}

/// A lease on one task. Only the holder of the current epoch can move the task on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    pub task_id: i64,
    pub epoch: i64,
}

/// How a leased attempt ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptEnd {
    /// The output verified. The task is done.
    Done {
        manifest_json: Option<String>,
        fingerprint_id: Option<String>,
    },
    /// The attempt failed. `counted` failures count toward the retry limit; `give_up` fails the
    /// task for good, and otherwise it returns to `staged`.
    Failed {
        class: ErrorClass,
        error: String,
        counted: bool,
        give_up: bool,
    },
    /// The attempt was cut short without being the task's fault: a lost session, a drain or an
    /// abort. The task returns to `staged` and nothing is counted.
    Requeued { reason: String },
}

impl Ledger {
    /// Adds units to a run, ignoring paths it already has, and returns each unit's id in order.
    pub fn add_units(&mut self, run_id: &str, units: &[NewUnit]) -> Result<Vec<i64>> {
        self.write(|tx| {
            let now = now_ms();
            let mut insert = tx.prepare(
                "INSERT INTO units (run_id, path, ordinal, size, mtime_ns, dev, ino, ctime_ns, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (run_id, path) DO NOTHING",
            )?;
            let mut select = tx.prepare("SELECT id FROM units WHERE run_id = ?1 AND path = ?2")?;
            let mut ids = Vec::with_capacity(units.len());
            for unit in units {
                let [size, mtime, dev, ino, ctime] = unit.stamp.to_sql();
                let path = path_blob(&unit.path);
                insert.execute(params![
                    run_id,
                    path,
                    unit.ordinal as i64,
                    size,
                    mtime,
                    dev,
                    ino,
                    ctime,
                    now
                ])?;
                ids.push(select.query_row(params![run_id, path], |r| r.get(0))?);
            }
            Ok(ids)
        })
    }

    /// Adds a unit's tasks in the `staged` state and returns their ids in order.
    pub fn add_tasks(&mut self, unit_id: i64, tasks: &[NewTask]) -> Result<Vec<i64>> {
        self.write(|tx| {
            let now = now_ms();
            let mut insert = tx.prepare(
                "INSERT INTO tasks (unit_id, idx, spec_json, state, updated_at) VALUES (?1, ?2, ?3, 'staged', ?4)",
            )?;
            let mut ids = Vec::with_capacity(tasks.len());
            for task in tasks {
                insert.execute(params![unit_id, task.idx, task.spec_json, now])?;
                ids.push(tx.last_insert_rowid());
            }
            Ok(ids)
        })
    }

    pub fn task_state(&self, task_id: i64) -> Result<TaskState> {
        let state: String =
            self.conn()
                .query_row("SELECT state FROM tasks WHERE id = ?1", [task_id], |r| r.get(0))?;
        state
            .parse()
            .map_err(|e| Error::Corrupt(format!("task {task_id}: {e}")))
    }

    /// Grants a lease on a `staged` (or `pending`) task and moves it to `first` (`pushing` for a
    /// remote worker, `running` for the local one). Returns `None` if the task is not leasable.
    pub fn begin_attempt(
        &mut self,
        task_id: i64,
        worker: &str,
        session_id: Option<&str>,
        first: TaskState,
    ) -> Result<Option<Lease>> {
        if !first.is_leased() {
            return Err(Error::Corrupt(format!(
                "begin_attempt into non-leased state {first}"
            )));
        }
        self.write(|tx| {
            let row: Option<(String, i64)> = tx
                .query_row("SELECT state, epoch FROM tasks WHERE id = ?1", [task_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let Some((state, epoch)) = row else { return Ok(None) };
            if !matches!(state.as_str(), "staged" | "pending") {
                return Ok(None);
            }
            let now = now_ms();
            let epoch = epoch + 1;
            tx.execute(
                "UPDATE tasks SET state = ?1, epoch = ?2, worker = ?3, session_id = ?4, updated_at = ?5 WHERE id = ?6",
                params![first.as_str(), epoch, worker, session_id, now, task_id],
            )?;
            tx.execute(
                "INSERT INTO attempts (task_id, epoch, worker, session_id, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![task_id, epoch, worker, session_id, now],
            )?;
            Ok(Some(Lease { task_id, epoch }))
        })
    }

    /// Moves a leased task between leased states (for example `pushing` → `queued`). Returns false,
    /// changing nothing, if the lease is no longer current.
    pub fn advance(&mut self, lease: Lease, to: TaskState) -> Result<bool> {
        if !to.is_leased() {
            return Err(Error::Corrupt(format!(
                "advance into non-leased state {to}; use end_attempt"
            )));
        }
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE tasks SET state = ?1, updated_at = ?2
                 WHERE id = ?3 AND epoch = ?4 AND state IN ('pushing', 'queued', 'running', 'pulling', 'verifying')",
                params![to.as_str(), now_ms(), lease.task_id, lease.epoch],
            )?;
            Ok(changed == 1)
        })
    }

    /// Ends a lease. Returns false, changing nothing, if the lease is no longer current.
    pub fn end_attempt(&mut self, lease: Lease, end: &AttemptEnd) -> Result<bool> {
        self.write(|tx| {
            let now = now_ms();
            let current = tx
                .query_row(
                    "SELECT 1 FROM tasks WHERE id = ?1 AND epoch = ?2
                       AND state IN ('pushing', 'queued', 'running', 'pulling', 'verifying')",
                    params![lease.task_id, lease.epoch],
                    |_| Ok(()),
                )
                .optional()?;
            if current.is_none() {
                return Ok(false);
            }
            let (outcome, next, class, error, counted) = match end {
                AttemptEnd::Done { .. } => ("done", TaskState::Done, None, None, false),
                AttemptEnd::Failed { class, error, counted, give_up } => (
                    "failed",
                    if *give_up { TaskState::Failed } else { TaskState::Staged },
                    Some(class.as_str()),
                    Some(error.as_str()),
                    *counted,
                ),
                AttemptEnd::Requeued { reason } => ("requeued", TaskState::Staged, None, Some(reason.as_str()), false),
            };
            tx.execute(
                "UPDATE attempts SET ended_at = ?1, outcome = ?2, error_class = ?3, counted = ?4, error = ?5
                 WHERE task_id = ?6 AND epoch = ?7",
                params![now, outcome, class, counted, error, lease.task_id, lease.epoch],
            )?;
            match end {
                AttemptEnd::Done { manifest_json, fingerprint_id } => tx.execute(
                    "UPDATE tasks SET state = 'done', manifest_json = ?1, fingerprint_id = ?2, updated_at = ?3
                     WHERE id = ?4",
                    params![manifest_json, fingerprint_id, now, lease.task_id],
                )?,
                _ => tx.execute(
                    "UPDATE tasks SET state = ?1, failures = failures + ?2, error_class = coalesce(?3, error_class),
                       last_error = coalesce(?4, last_error), updated_at = ?5
                     WHERE id = ?6",
                    params![next.as_str(), i64::from(counted), class, error, now, lease.task_id],
                )?,
            };
            Ok(true)
        })
    }
}

impl Ledger {
    /// Checks the lease invariants in this module's documentation and returns each violation.
    pub fn check_lease_invariants(&self) -> Result<Vec<String>> {
        let mut problems = Vec::new();
        let mut stmt = self.conn().prepare(
            "SELECT t.id, t.state, t.epoch, t.failures,
                    (SELECT count(*) FROM attempts a WHERE a.task_id = t.id),
                    (SELECT count(*) FROM attempts a WHERE a.task_id = t.id AND a.ended_at IS NULL),
                    (SELECT count(*) FROM attempts a WHERE a.task_id = t.id AND a.ended_at IS NULL AND a.epoch = t.epoch),
                    (SELECT count(*) FROM attempts a WHERE a.task_id = t.id AND a.counted = 1)
             FROM tasks t",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })?;
        for row in rows {
            let (id, state, epoch, failures, attempts, open, open_current, counted) = row?;
            let leased = state
                .parse::<TaskState>()
                .map_err(|e| Error::Corrupt(format!("task {id}: {e}")))?
                .is_leased();
            if epoch != attempts {
                problems.push(format!("task {id}: epoch {epoch} but {attempts} attempts"));
            }
            let expected_open = i64::from(leased);
            if open != expected_open || open_current != expected_open {
                problems.push(format!(
                    "task {id}: state {state} with {open} open attempts ({open_current} current)"
                ));
            }
            if failures != counted {
                problems.push(format!(
                    "task {id}: failures {failures} but {counted} counted attempts"
                ));
            }
        }
        Ok(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RunSpec;

    fn setup() -> (tempfile::TempDir, Ledger, i64) {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("xdis.db")).unwrap();
        let spec = RunSpec {
            job: "test".into(),
            input: "/in".into(),
            output: None,
            options: serde_json::json!({}),
        };
        let run = ledger.open_run(&spec, false).unwrap().run;
        let stamp = FileStamp {
            size: 1,
            mtime_ns: 2,
            dev: 3,
            ino: 4,
            ctime_ns: 5,
        };
        let unit = NewUnit {
            path: "/in/a.cbz".into(),
            ordinal: 0,
            stamp,
        };
        let ids = ledger.add_units(&run.id, &[unit.clone(), unit]).unwrap();
        assert_eq!(ids[0], ids[1], "a duplicate path maps to the same unit");
        let tasks = ledger
            .add_tasks(
                ids[0],
                &[NewTask {
                    idx: 0,
                    spec_json: "{}".into(),
                }],
            )
            .unwrap();
        (dir, ledger, tasks[0])
    }

    #[test]
    fn lease_lifecycle() {
        let (_dir, mut ledger, task) = setup();
        let lease = ledger
            .begin_attempt(task, "apollo", Some("s1"), TaskState::Pushing)
            .unwrap()
            .unwrap();
        assert_eq!(lease.epoch, 1);
        assert!(ledger
            .begin_attempt(task, "local", None, TaskState::Running)
            .unwrap()
            .is_none());
        assert!(ledger.advance(lease, TaskState::Running).unwrap());
        let fail = AttemptEnd::Failed {
            class: ErrorClass::Transient,
            error: "ENOSPC".into(),
            counted: true,
            give_up: false,
        };
        assert!(ledger.end_attempt(lease, &fail).unwrap());
        assert_eq!(ledger.task_state(task).unwrap(), TaskState::Staged);

        let second = ledger
            .begin_attempt(task, "local", None, TaskState::Running)
            .unwrap()
            .unwrap();
        assert_eq!(second.epoch, 2);
        // The first lease is stale now: nothing it says is applied.
        assert!(!ledger.advance(lease, TaskState::Verifying).unwrap());
        assert!(!ledger
            .end_attempt(
                lease,
                &AttemptEnd::Requeued {
                    reason: "late".into()
                }
            )
            .unwrap());
        let done = AttemptEnd::Done {
            manifest_json: Some("{}".into()),
            fingerprint_id: Some("fp".into()),
        };
        assert!(ledger.end_attempt(second, &done).unwrap());
        assert_eq!(ledger.task_state(task).unwrap(), TaskState::Done);
        assert!(ledger
            .begin_attempt(task, "local", None, TaskState::Running)
            .unwrap()
            .is_none());

        let (epoch, failures): (i64, i64) = ledger
            .conn()
            .query_row("SELECT epoch, failures FROM tasks WHERE id = ?1", [task], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((epoch, failures), (2, 1));
    }

    #[test]
    fn requeue_does_not_count_and_give_up_fails() {
        let (_dir, mut ledger, task) = setup();
        let lease = ledger
            .begin_attempt(task, "apollo", None, TaskState::Pushing)
            .unwrap()
            .unwrap();
        ledger
            .end_attempt(
                lease,
                &AttemptEnd::Requeued {
                    reason: "session lost".into(),
                },
            )
            .unwrap();
        assert_eq!(ledger.task_state(task).unwrap(), TaskState::Staged);
        let lease = ledger
            .begin_attempt(task, "apollo", None, TaskState::Pushing)
            .unwrap()
            .unwrap();
        let fail = AttemptEnd::Failed {
            class: ErrorClass::Deterministic,
            error: "avifenc exited 1".into(),
            counted: true,
            give_up: true,
        };
        ledger.end_attempt(lease, &fail).unwrap();
        assert_eq!(ledger.task_state(task).unwrap(), TaskState::Failed);
        let failures: i64 = ledger
            .conn()
            .query_row("SELECT failures FROM tasks WHERE id = ?1", [task], |r| r.get(0))
            .unwrap();
        assert_eq!(failures, 1);
    }

    #[test]
    fn leases_need_a_leased_state() {
        let (_dir, mut ledger, task) = setup();
        assert!(ledger
            .begin_attempt(task, "local", None, TaskState::Done)
            .is_err());
        let lease = ledger
            .begin_attempt(task, "local", None, TaskState::Running)
            .unwrap()
            .unwrap();
        assert!(ledger.advance(lease, TaskState::Staged).is_err());
    }
}
