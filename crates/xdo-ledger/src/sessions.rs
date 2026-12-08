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

    /// Why a session ended, or `None` while it is open (for tests and `xdo status`).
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
        let mut ledger = Ledger::open(&dir.path().join("xdo.db")).unwrap();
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
