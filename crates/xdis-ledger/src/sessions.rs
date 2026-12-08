//! Worker sessions (plan.md E5.2): one row per worker process the coordinator started for a run.

use rusqlite::params;

use crate::time::now_ms;
use crate::{Ledger, Result};

impl Ledger {
    pub fn start_session(&mut self, id: &str, run_id: &str, worker: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO sessions (id, run_id, worker, started_at) VALUES (?1, ?2, ?3, ?4)",
                params![id, run_id, worker, now_ms()],
            )?;
            Ok(())
        })
    }

    /// Records why a session ended. Ending it twice keeps the first reason.
    pub fn end_session(&mut self, id: &str, reason: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE sessions SET ended_at = ?1, end_reason = ?2 WHERE id = ?3 AND ended_at IS NULL",
                params![now_ms(), reason, id],
            )?;
            Ok(())
        })
    }

    /// Ends every session of a run still marked open: none can be live once a new coordinator
    /// holds the run lock.
    pub fn end_open_sessions(&mut self, run_id: &str, reason: &str) -> Result<usize> {
        self.write(|tx| {
            Ok(tx.execute(
                "UPDATE sessions SET ended_at = ?1, end_reason = ?2 WHERE run_id = ?3 AND ended_at IS NULL",
                params![now_ms(), reason, run_id],
            )?)
        })
    }

    /// Why a session ended, or `None` while it is open (for tests and `xdis status`).
    pub fn session_end(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT end_reason FROM sessions WHERE id = ?1", [id], |r| {
                r.get(0)
            })?)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Ledger, RunSpec};

    #[test]
    fn sessions_start_and_end_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("xdis.db")).unwrap();
        let spec = RunSpec {
            job: "j".into(),
            input: "/in".into(),
            output: None,
            options: serde_json::json!({}),
        };
        let run = ledger.open_run(&spec, false).unwrap().run.id;
        ledger.start_session("s1", &run, "local").unwrap();
        ledger.start_session("s2", &run, "local").unwrap();
        assert_eq!(ledger.session_end("s1").unwrap(), None);
        ledger.end_session("s1", "drained").unwrap();
        ledger.end_session("s1", "later").unwrap();
        assert_eq!(ledger.session_end("s1").unwrap().as_deref(), Some("drained"));
        assert_eq!(
            ledger.end_open_sessions(&run, "coordinator restarted").unwrap(),
            1
        );
        assert_eq!(
            ledger.session_end("s2").unwrap().as_deref(),
            Some("coordinator restarted")
        );
    }
}

/// A worker session, as `xdis status` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub id: String,
    pub worker: String,
    pub fingerprint_id: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub end_reason: Option<String>,
}

impl Ledger {
    /// A run's sessions, oldest first.
    pub fn sessions(&self, run_id: &str) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.conn().prepare(
            "SELECT id, worker, fingerprint_id, started_at, ended_at, end_reason FROM sessions \
             WHERE run_id = ?1 ORDER BY started_at, id",
        )?;
        let rows = stmt.query_map([run_id], |r| {
            Ok(SessionRecord {
                id: r.get(0)?,
                worker: r.get(1)?,
                fingerprint_id: r.get(2)?,
                started_at_ms: r.get(3)?,
                ended_at_ms: r.get(4)?,
                end_reason: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Tasks of a run by state.
    pub fn task_counts(&self, run_id: &str) -> Result<std::collections::BTreeMap<crate::TaskState, u64>> {
        let mut stmt = self.conn().prepare(
            "SELECT t.state, count(*) FROM tasks t JOIN units u ON u.id = t.unit_id \
             WHERE u.run_id = ?1 GROUP BY t.state",
        )?;
        let mut counts = std::collections::BTreeMap::new();
        for row in stmt.query_map([run_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (state, n) = row?;
            let state = state
                .parse()
                .map_err(|e| crate::Error::Corrupt(format!("run {run_id}: {e}")))?;
            counts.insert(state, n as u64);
        }
        Ok(counts)
    }

    /// Attempts of a run that ended `done`, by worker.
    pub fn done_by_worker(&self, run_id: &str) -> Result<std::collections::BTreeMap<String, u64>> {
        let mut stmt = self.conn().prepare(
            "SELECT a.worker, count(*) FROM attempts a JOIN tasks t ON t.id = a.task_id \
             JOIN units u ON u.id = t.unit_id WHERE u.run_id = ?1 AND a.outcome = 'done' GROUP BY a.worker",
        )?;
        let rows = stmt.query_map([run_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod status_tests {
    use crate::{Ledger, NewUnit, RunSpec};

    #[test]
    fn sessions_and_counts_for_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("x.db")).unwrap();
        let spec = RunSpec {
            job: "comics-avif".into(),
            input: "/lib".into(),
            output: None,
            options: serde_json::json!({}),
        };
        let run = ledger.open_run(&spec, false).unwrap().run;
        ledger
            .add_units(
                &run.id,
                &[NewUnit {
                    path: "/lib/a.cbz".into(),
                    ordinal: 0,
                    stamp: crate::FileStamp {
                        size: 1,
                        mtime_ns: 1,
                        dev: 1,
                        ino: 1,
                        ctime_ns: 1,
                    },
                }],
            )
            .unwrap();
        ledger.start_session("s1", &run.id, "local").unwrap();
        ledger.end_session("s1", "run finished").unwrap();
        let sessions = ledger.sessions(&run.id).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].worker, "local");
        assert_eq!(sessions[0].end_reason.as_deref(), Some("run finished"));
        assert!(ledger.task_counts(&run.id).unwrap().is_empty());
        assert!(ledger.done_by_worker(&run.id).unwrap().is_empty());
    }
}
