//! Mismatch detection (plan.md E8): the run's baseline fingerprint, each session's fingerprint,
//! the operator's decisions, and what to do with archives whose chunks came from fingerprints with
//! different calibration output.

use std::fmt;
use std::str::FromStr;

use rusqlite::{params, OptionalExtension};

use crate::time::now_ms;
use crate::{Error, Ledger, Result};

/// The operator's answer for one fingerprint in one run (E8.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Use the worker for this run.
    Accept,
    /// Do not use the worker for this run.
    Exclude,
    /// The fingerprint is the run's baseline.
    Baseline,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Accept => "accept",
            Decision::Exclude => "exclude",
            Decision::Baseline => "baseline",
        }
    }
}

impl FromStr for Decision {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "accept" => Ok(Decision::Accept),
            "exclude" => Ok(Decision::Exclude),
            "baseline" => Ok(Decision::Baseline),
            other => Err(format!("unknown decision {other:?}")),
        }
    }
}

/// What to do with an archive whose chunks come from fingerprints with different calibration
/// output (E8.6). Asked once per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MixedPolicy {
    /// Pack it as it is.
    Keep,
    /// Encode the chunks that differ from the baseline again, on baseline-like workers.
    Reencode,
}

impl MixedPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            MixedPolicy::Keep => "keep",
            MixedPolicy::Reencode => "reencode",
        }
    }
}

impl fmt::Display for MixedPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Ledger {
    /// The run's baseline fingerprint (JSON), once one was accepted.
    pub fn baseline(&self, run_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT baseline_fingerprint FROM runs WHERE id = ?1",
                [run_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn set_baseline(&mut self, run_id: &str, fingerprint_json: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE runs SET baseline_fingerprint = ?1, updated_at = ?2 WHERE id = ?3",
                params![fingerprint_json, now_ms(), run_id],
            )?;
            Ok(())
        })
    }

    /// Records the fingerprint a session reported (in `hello_ack`, or later when it changed).
    pub fn set_session_fingerprint(&mut self, session_id: &str, id: &str, json: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE sessions SET fingerprint_id = ?1, fingerprint_json = ?2 WHERE id = ?3",
                params![id, json, session_id],
            )?;
            Ok(())
        })
    }

    /// A fingerprint some session of the run reported, by ID.
    pub fn fingerprint_json(&self, run_id: &str, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT fingerprint_json FROM sessions
                 WHERE run_id = ?1 AND fingerprint_id = ?2 AND fingerprint_json IS NOT NULL
                 ORDER BY started_at DESC LIMIT 1",
                params![run_id, id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn approval(&self, run_id: &str, fingerprint_id: &str) -> Result<Option<Decision>> {
        let text: Option<String> = self
            .conn()
            .query_row(
                "SELECT decision FROM approvals WHERE run_id = ?1 AND fingerprint_id = ?2",
                params![run_id, fingerprint_id],
                |r| r.get(0),
            )
            .optional()?;
        text.map(|t| t.parse().map_err(Error::Corrupt)).transpose()
    }

    pub fn set_approval(
        &mut self,
        run_id: &str,
        fingerprint_id: &str,
        worker: &str,
        decision: Decision,
    ) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO approvals (run_id, fingerprint_id, worker, decision, decided_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (run_id, fingerprint_id) DO UPDATE
                 SET worker = excluded.worker, decision = excluded.decision, decided_at = excluded.decided_at",
                params![run_id, fingerprint_id, worker, decision.as_str(), now_ms()],
            )?;
            Ok(())
        })
    }

    pub fn drop_approval(&mut self, run_id: &str, fingerprint_id: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "DELETE FROM approvals WHERE run_id = ?1 AND fingerprint_id = ?2",
                params![run_id, fingerprint_id],
            )?;
            Ok(())
        })
    }

    pub fn mixed_policy(&self, run_id: &str) -> Result<Option<MixedPolicy>> {
        let text: Option<String> = self
            .conn()
            .query_row("SELECT mixed_chunks FROM runs WHERE id = ?1", [run_id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten();
        Ok(match text.as_deref() {
            None => None,
            Some("keep") => Some(MixedPolicy::Keep),
            Some("reencode") => Some(MixedPolicy::Reencode),
            Some(other) => return Err(Error::Corrupt(format!("run {run_id}: mixed_chunks = {other:?}"))),
        })
    }

    pub fn set_mixed_policy(&mut self, run_id: &str, policy: MixedPolicy) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE runs SET mixed_chunks = ?1, updated_at = ?2 WHERE id = ?3",
                params![policy.as_str(), now_ms(), run_id],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RunSpec;

    #[test]
    fn baselines_fingerprints_and_decisions_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("xdis.db")).unwrap();
        let spec = RunSpec {
            job: "j".into(),
            input: "/in".into(),
            output: None,
            options: serde_json::json!({}),
        };
        let run = ledger.open_run(&spec, false).unwrap().run.id;
        assert_eq!(ledger.baseline(&run).unwrap(), None);
        ledger.set_baseline(&run, "{\"a\":1}").unwrap();
        assert_eq!(ledger.baseline(&run).unwrap().as_deref(), Some("{\"a\":1}"));

        ledger.start_session("s1", &run, "far").unwrap();
        ledger.set_session_fingerprint("s1", "f1", "{\"b\":2}").unwrap();
        assert_eq!(
            ledger.fingerprint_json(&run, "f1").unwrap().as_deref(),
            Some("{\"b\":2}")
        );
        assert_eq!(ledger.fingerprint_json(&run, "f2").unwrap(), None);

        assert_eq!(ledger.approval(&run, "f1").unwrap(), None);
        ledger.set_approval(&run, "f1", "far", Decision::Exclude).unwrap();
        ledger.set_approval(&run, "f1", "far", Decision::Accept).unwrap();
        assert_eq!(ledger.approval(&run, "f1").unwrap(), Some(Decision::Accept));
        ledger.drop_approval(&run, "f1").unwrap();
        assert_eq!(ledger.approval(&run, "f1").unwrap(), None);

        assert_eq!(ledger.mixed_policy(&run).unwrap(), None);
        ledger.set_mixed_policy(&run, MixedPolicy::Reencode).unwrap();
        assert_eq!(ledger.mixed_policy(&run).unwrap(), Some(MixedPolicy::Reencode));
    }
}
