//! Reading and settling units, reading tasks, returning leased tasks after a crash, and the
//! classification cache (E2.1).

use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, Row};

use crate::runs::{path_blob, path_from_blob};
use crate::states::{ErrorClass, SkipReason, TaskState, UnitState, Verdict};
use crate::time::now_ms;
use crate::{Error, FileStamp, Ledger, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitRecord {
    pub id: i64,
    pub path: PathBuf,
    pub ordinal: u64,
    pub stamp: FileStamp,
    pub state: UnitState,
    pub skip_reason: Option<SkipReason>,
    pub error: Option<String>,
    pub bytes_before: Option<u64>,
    pub bytes_after: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    pub id: i64,
    pub unit_id: i64,
    pub idx: u32,
    pub state: TaskState,
    pub spec_json: String,
    pub epoch: i64,
    pub failures: u32,
    pub error_class: Option<ErrorClass>,
    pub last_error: Option<String>,
    pub manifest_json: Option<String>,
    /// The fingerprint whose session produced the output (E8.6).
    pub fingerprint_id: Option<String>,
}

/// How a unit settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitEnd {
    Committed { bytes_before: u64, bytes_after: u64 },
    Skipped(SkipReason),
    Failed(String),
}

fn parse<T: std::str::FromStr<Err = crate::ParseStateError>>(what: &str, id: i64, text: &str) -> Result<T> {
    text.parse()
        .map_err(|e| Error::Corrupt(format!("{what} {id}: {e}")))
}

const UNIT_COLUMNS: &str =
    "id, path, ordinal, size, mtime_ns, dev, ino, ctime_ns, state, skip_reason, error, bytes_before, bytes_after";

struct RawUnit {
    id: i64,
    path: Vec<u8>,
    ordinal: i64,
    stamp: [i64; 5],
    state: String,
    skip_reason: Option<String>,
    error: Option<String>,
    bytes_before: Option<i64>,
    bytes_after: Option<i64>,
}

impl RawUnit {
    fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(RawUnit {
            id: r.get(0)?,
            path: r.get(1)?,
            ordinal: r.get(2)?,
            stamp: [r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?],
            state: r.get(8)?,
            skip_reason: r.get(9)?,
            error: r.get(10)?,
            bytes_before: r.get(11)?,
            bytes_after: r.get(12)?,
        })
    }

    fn into_record(self) -> Result<UnitRecord> {
        Ok(UnitRecord {
            id: self.id,
            path: path_from_blob(self.path),
            ordinal: self.ordinal as u64,
            stamp: FileStamp::from_sql(self.stamp),
            state: parse("unit", self.id, &self.state)?,
            skip_reason: self.skip_reason.map(|s| parse("unit", self.id, &s)).transpose()?,
            error: self.error,
            bytes_before: self.bytes_before.map(|b| b as u64),
            bytes_after: self.bytes_after.map(|b| b as u64),
        })
    }
}

impl Ledger {
    /// A run's units, by ordinal.
    pub fn units(&self, run_id: &str) -> Result<Vec<UnitRecord>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {UNIT_COLUMNS} FROM units WHERE run_id = ?1 ORDER BY ordinal, id"
        ))?;
        let raw = stmt
            .query_map([run_id], RawUnit::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw.into_iter().map(RawUnit::into_record).collect()
    }

    pub fn unit(&self, unit_id: i64) -> Result<UnitRecord> {
        self.conn()
            .query_row(
                &format!("SELECT {UNIT_COLUMNS} FROM units WHERE id = ?1"),
                [unit_id],
                RawUnit::from_row,
            )?
            .into_record()
    }

    /// Moves an unsettled unit to another unsettled state.
    pub fn set_unit_state(&mut self, unit_id: i64, state: UnitState) -> Result<()> {
        if state.is_settled() {
            return Err(Error::Corrupt(format!(
                "set_unit_state into settled state {state}; use settle_unit"
            )));
        }
        self.write(|tx| {
            tx.execute(
                "UPDATE units SET state = ?1, updated_at = ?2 WHERE id = ?3",
                params![state.as_str(), now_ms(), unit_id],
            )?;
            Ok(())
        })
    }

    /// Settles a unit. Any task of it still holding a lease is requeued first, so the lease
    /// invariants hold.
    pub fn settle_unit(&mut self, unit_id: i64, end: &UnitEnd) -> Result<()> {
        self.write(|tx| {
            let now = now_ms();
            requeue_where(tx, "t.unit_id = ?1", params![unit_id], "unit settled", now)?;
            // A settled unit has no commit in progress (E6.1 step 6 deletes it in this transaction).
            tx.execute("DELETE FROM commit_intents WHERE unit_id = ?1", [unit_id])?;
            let (state, reason, error, before, after) = match end {
                UnitEnd::Committed { bytes_before, bytes_after } => {
                    (UnitState::Committed, None, None, Some(*bytes_before as i64), Some(*bytes_after as i64))
                }
                UnitEnd::Skipped(r) => (UnitState::Skipped, Some(r.as_str()), None, None, None),
                UnitEnd::Failed(e) => (UnitState::Failed, None, Some(e.as_str()), None, None),
            };
            tx.execute(
                "UPDATE units SET state = ?1, skip_reason = ?2, error = ?3, bytes_before = ?4, bytes_after = ?5,
                   updated_at = ?6 WHERE id = ?7",
                params![state.as_str(), reason, error, before, after, now, unit_id],
            )?;
            Ok(())
        })
    }

    /// Returns a unit to `pending` with a new source stamp, dropping its tasks and their attempts:
    /// used when the source changed, when planning was cut short, and to retry a failed unit.
    pub fn reset_unit(&mut self, unit_id: i64, stamp: FileStamp) -> Result<()> {
        self.write(|tx| {
            let [size, mtime, dev, ino, ctime] = stamp.to_sql();
            tx.execute("DELETE FROM tasks WHERE unit_id = ?1", [unit_id])?;
            tx.execute("DELETE FROM commit_intents WHERE unit_id = ?1", [unit_id])?;
            tx.execute(
                "UPDATE units SET state = 'pending', skip_reason = NULL, error = NULL, bytes_before = NULL,
                   bytes_after = NULL, size = ?1, mtime_ns = ?2, dev = ?3, ino = ?4, ctime_ns = ?5, updated_at = ?6
                 WHERE id = ?7",
                params![size, mtime, dev, ino, ctime, now_ms(), unit_id],
            )?;
            Ok(())
        })
    }

    /// Records a unit's source stamp again, after xdis itself changed only its ctime (a hard link
    /// to it in staging, E9.1).
    pub fn set_unit_stamp(&mut self, unit_id: i64, stamp: FileStamp) -> Result<()> {
        self.write(|tx| {
            let [size, mtime, dev, ino, ctime] = stamp.to_sql();
            tx.execute(
                "UPDATE units SET size = ?1, mtime_ns = ?2, dev = ?3, ino = ?4, ctime_ns = ?5, updated_at = ?6
                 WHERE id = ?7",
                params![size, mtime, dev, ino, ctime, now_ms(), unit_id],
            )?;
            Ok(())
        })
    }

    /// Returns a `done` task to `staged`, because its output is missing or does not match its
    /// manifest (E1.3). Returns false if the task was not `done`.
    pub fn redo_task(&mut self, task_id: i64) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.execute(
                "UPDATE tasks SET state = 'staged', manifest_json = NULL, updated_at = ?1
                 WHERE id = ?2 AND state = 'done'",
                params![now_ms(), task_id],
            )? == 1)
        })
    }

    /// A unit's tasks, by index.
    pub fn tasks(&self, unit_id: i64) -> Result<Vec<TaskRecord>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, unit_id, idx, state, spec_json, epoch, failures, error_class, last_error, manifest_json,
                    fingerprint_id
             FROM tasks WHERE unit_id = ?1 ORDER BY idx",
        )?;
        let rows = stmt
            .query_map([unit_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, u32>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, u32>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(
                |(
                    id,
                    unit_id,
                    idx,
                    state,
                    spec_json,
                    epoch,
                    failures,
                    class,
                    last_error,
                    manifest_json,
                    fingerprint_id,
                )| {
                    Ok(TaskRecord {
                        id,
                        unit_id,
                        idx,
                        state: parse("task", id, &state)?,
                        spec_json,
                        epoch,
                        failures,
                        error_class: class.map(|c| parse("task", id, &c)).transpose()?,
                        last_error,
                        manifest_json,
                        fingerprint_id,
                    })
                },
            )
            .collect()
    }

    /// Ends every open lease in a run as `requeued` and returns how many there were. Used on start,
    /// when no lease from an earlier process can still be live (the run lock guarantees that).
    pub fn requeue_leased(&mut self, run_id: &str, reason: &str) -> Result<usize> {
        self.write(|tx| {
            requeue_where(
                tx,
                "t.unit_id IN (SELECT id FROM units WHERE run_id = ?1)",
                params![run_id],
                reason,
                now_ms(),
            )
        })
    }

    /// The cached verdict for `path`, if one was stored for exactly this stamp.
    pub fn cached_verdict(&self, job: &str, path: &Path, stamp: FileStamp) -> Result<Option<Verdict>> {
        let row: Option<(i64, i64, i64, i64, i64, String)> = self
            .conn()
            .query_row(
                "SELECT size, mtime_ns, dev, ino, ctime_ns, verdict FROM classify_cache WHERE job = ?1 AND path = ?2",
                params![job, path_blob(path)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;
        let Some((size, mtime, dev, ino, ctime, verdict)) = row else {
            return Ok(None);
        };
        if FileStamp::from_sql([size, mtime, dev, ino, ctime]) != stamp {
            return Ok(None);
        }
        Ok(Some(verdict.parse().map_err(|e| {
            Error::Corrupt(format!("classify_cache {}: {e}", path.display()))
        })?))
    }

    pub fn store_verdict(
        &mut self,
        job: &str,
        path: &Path,
        stamp: FileStamp,
        verdict: Verdict,
        detail: Option<&str>,
    ) -> Result<()> {
        self.write(|tx| {
            let [size, mtime, dev, ino, ctime] = stamp.to_sql();
            tx.execute(
                "INSERT INTO classify_cache (job, path, size, mtime_ns, dev, ino, ctime_ns, verdict, detail, checked_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (job, path) DO UPDATE SET size = excluded.size, mtime_ns = excluded.mtime_ns,
                   dev = excluded.dev, ino = excluded.ino, ctime_ns = excluded.ctime_ns, verdict = excluded.verdict,
                   detail = excluded.detail, checked_at = excluded.checked_at",
                params![job, path_blob(path), size, mtime, dev, ino, ctime, verdict.as_str(), detail, now_ms()],
            )?;
            Ok(())
        })
    }
}

/// Requeues the leased tasks matching `filter` (over `tasks t`) inside `tx`.
fn requeue_where(
    tx: &rusqlite::Transaction<'_>,
    filter: &str,
    args: impl rusqlite::Params + Clone,
    reason: &str,
    now: i64,
) -> Result<usize> {
    let leased = "t.state IN ('pushing', 'queued', 'running', 'pulling', 'verifying')";
    tx.execute(
        &format!(
            "UPDATE attempts SET ended_at = {now}, outcome = 'requeued', error = {reason}
             WHERE ended_at IS NULL AND (task_id, epoch) IN (SELECT t.id, t.epoch FROM tasks t WHERE {leased} AND {filter})",
            reason = sql_string(reason),
        ),
        args.clone(),
    )?;
    let n = tx.execute(
        &format!("UPDATE tasks AS t SET state = 'staged', updated_at = {now} WHERE {leased} AND {filter}"),
        args,
    )?;
    Ok(n)
}

fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AttemptEnd, NewTask, NewUnit, RunSpec};

    fn setup() -> (tempfile::TempDir, Ledger, String, i64) {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("xdis.db")).unwrap();
        let spec = RunSpec {
            job: "j".into(),
            input: "/in".into(),
            output: None,
            options: serde_json::json!({}),
        };
        let run = ledger.open_run(&spec, false).unwrap().run.id;
        let stamp = FileStamp {
            size: 10,
            mtime_ns: 1,
            dev: 2,
            ino: 3,
            ctime_ns: 4,
        };
        let ids = ledger
            .add_units(
                &run,
                &[NewUnit {
                    path: "/in/a.cbz".into(),
                    ordinal: 0,
                    stamp,
                }],
            )
            .unwrap();
        (dir, ledger, run, ids[0])
    }

    #[test]
    fn units_settle_and_reset() {
        let (_dir, mut ledger, run, unit) = setup();
        let tasks = ledger
            .add_tasks(
                unit,
                &[
                    NewTask {
                        idx: 0,
                        spec_json: "{}".into(),
                    },
                    NewTask {
                        idx: 1,
                        spec_json: "{}".into(),
                    },
                ],
            )
            .unwrap();
        ledger.set_unit_state(unit, UnitState::Encoding).unwrap();
        let lease = ledger
            .begin_attempt(tasks[0], "local", None, TaskState::Running)
            .unwrap()
            .unwrap();
        ledger
            .end_attempt(
                lease,
                &AttemptEnd::Done {
                    manifest_json: Some("{\"m\":1}".into()),
                    fingerprint_id: None,
                },
            )
            .unwrap();
        ledger
            .begin_attempt(tasks[1], "local", None, TaskState::Running)
            .unwrap()
            .unwrap();

        let t = ledger.tasks(unit).unwrap();
        assert_eq!(
            (t[0].state, t[0].manifest_json.as_deref()),
            (TaskState::Done, Some("{\"m\":1}"))
        );
        assert_eq!((t[1].state, t[1].epoch), (TaskState::Running, 1));

        ledger.settle_unit(unit, &UnitEnd::Failed("boom".into())).unwrap();
        assert!(ledger.check_lease_invariants().unwrap().is_empty());
        let u = ledger.unit(unit).unwrap();
        assert_eq!((u.state, u.error.as_deref()), (UnitState::Failed, Some("boom")));
        assert_eq!(ledger.tasks(unit).unwrap()[1].state, TaskState::Staged);

        let stamp = FileStamp {
            size: 11,
            mtime_ns: 5,
            dev: 2,
            ino: 3,
            ctime_ns: 6,
        };
        ledger.reset_unit(unit, stamp).unwrap();
        let u = ledger.unit(unit).unwrap();
        assert_eq!((u.state, u.stamp, u.error), (UnitState::Pending, stamp, None));
        assert!(ledger.tasks(unit).unwrap().is_empty());

        ledger
            .settle_unit(
                unit,
                &UnitEnd::Committed {
                    bytes_before: 11,
                    bytes_after: 7,
                },
            )
            .unwrap();
        let u = &ledger.units(&run).unwrap()[0];
        assert_eq!(
            (u.state, u.bytes_before, u.bytes_after),
            (UnitState::Committed, Some(11), Some(7))
        );
        ledger.reset_unit(unit, stamp).unwrap();
        ledger
            .settle_unit(unit, &UnitEnd::Skipped(SkipReason::NotSmaller))
            .unwrap();
        assert_eq!(
            ledger.unit(unit).unwrap().skip_reason,
            Some(SkipReason::NotSmaller)
        );
        assert!(ledger.check_lease_invariants().unwrap().is_empty());
    }

    #[test]
    fn requeue_leased_ends_open_attempts() {
        let (_dir, mut ledger, run, unit) = setup();
        let tasks = ledger
            .add_tasks(
                unit,
                &[NewTask {
                    idx: 0,
                    spec_json: "{}".into(),
                }],
            )
            .unwrap();
        let lease = ledger
            .begin_attempt(tasks[0], "local", None, TaskState::Running)
            .unwrap()
            .unwrap();
        assert_eq!(
            ledger.requeue_leased(&run, "xdis restarted, it's fine").unwrap(),
            1
        );
        assert_eq!(ledger.requeue_leased(&run, "again").unwrap(), 0);
        assert!(ledger.check_lease_invariants().unwrap().is_empty());
        assert!(!ledger
            .end_attempt(
                lease,
                &AttemptEnd::Requeued {
                    reason: "late".into()
                }
            )
            .unwrap());
        let error: String = ledger
            .conn()
            .query_row("SELECT error FROM attempts WHERE task_id = ?1", [tasks[0]], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(error, "xdis restarted, it's fine");
        let t = &ledger.tasks(unit).unwrap()[0];
        assert_eq!((t.state, t.failures), (TaskState::Staged, 0));
        assert!(ledger
            .begin_attempt(tasks[0], "local", None, TaskState::Running)
            .unwrap()
            .is_some());
    }

    #[test]
    fn classify_cache_needs_the_same_stamp() {
        let (_dir, mut ledger, _run, _unit) = setup();
        let path = Path::new("/in/a.cbz");
        let stamp = FileStamp {
            size: 10,
            mtime_ns: 1,
            dev: 2,
            ino: 3,
            ctime_ns: 4,
        };
        assert_eq!(ledger.cached_verdict("j", path, stamp).unwrap(), None);
        ledger
            .store_verdict("j", path, stamp, Verdict::Todo, None)
            .unwrap();
        assert_eq!(
            ledger.cached_verdict("j", path, stamp).unwrap(),
            Some(Verdict::Todo)
        );
        assert_eq!(ledger.cached_verdict("other", path, stamp).unwrap(), None);
        let touched = FileStamp { ctime_ns: 5, ..stamp };
        assert_eq!(ledger.cached_verdict("j", path, touched).unwrap(), None);
        ledger
            .store_verdict("j", path, touched, Verdict::Done, Some("no pages"))
            .unwrap();
        assert_eq!(
            ledger.cached_verdict("j", path, touched).unwrap(),
            Some(Verdict::Done)
        );
        assert_eq!(ledger.cached_verdict("j", path, stamp).unwrap(), None);
    }
}
