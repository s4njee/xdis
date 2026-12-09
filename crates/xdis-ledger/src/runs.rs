//! Run identity and resume (plan.md E1.2).
//!
//! A run's identity is the job kind, the canonical input, the canonical output (or "in place") and
//! the options that change what gets written. Scheduling knobs such as chunk size or the open-unit
//! window are deliberately not part of it. Rerunning with the same identity resumes the one active
//! run; `--fresh` abandons it and starts another. A completed run is never resumed: the next run
//! with that identity is new.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, OptionalExtension, Row};
use serde_json::Value;
use xxhash_rust::xxh3::{xxh3_128, xxh3_64};

use crate::states::{RunState, UnitState};
use crate::time::{now_ms, utc_date_compact};
use crate::{Error, Ledger, Result};

/// Bumped only if the identity's definition changes; doing so stops old runs from resuming.
const IDENTITY_VERSION: u64 = 1;

/// What a run is. Paths must already be canonical (absolute, symlinks resolved): the caller owns
/// path resolution, so the ledger never touches the filesystem.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSpec {
    pub job: String,
    pub input: PathBuf,
    /// `None` means the job replaces its inputs in place.
    pub output: Option<PathBuf>,
    /// Options that change the output, as a JSON object. Key order does not matter.
    pub options: Value,
}

impl RunSpec {
    pub fn in_place(&self) -> bool {
        self.output.is_none()
    }

    /// The canonical JSON the identity hashes: sorted keys, no whitespace, paths as hex bytes.
    pub fn canonical_json(&self) -> String {
        let value = serde_json::json!({
            "v": IDENTITY_VERSION,
            "job": self.job,
            "input": hex(self.input.as_os_str().as_bytes()),
            "output": self.output.as_ref().map(|p| hex(p.as_os_str().as_bytes())),
            "options": self.options,
        });
        canonical(&value)
    }

    /// xxh3-128 of [`canonical_json`](Self::canonical_json), as 32 lowercase hex digits.
    pub fn identity(&self) -> String {
        format!("{:032x}", xxh3_128(self.canonical_json().as_bytes()))
    }
}

/// JSON with object keys sorted at every level. Written out by hand so the result cannot depend
/// on whether some dependency turned on `serde_json`'s `preserve_order` feature.
fn canonical(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                out.push('{');
                for (i, (key, item)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String(key.clone()).to_string());
                    out.push(':');
                    write(item, out);
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(item, out);
                }
                out.push(']');
            }
            scalar => out.push_str(&scalar.to_string()),
        }
    }
    let mut out = String::new();
    write(value, &mut out);
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn path_from_blob(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes))
}

pub(crate) fn path_blob(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    pub id: String,
    pub identity: String,
    pub job: String,
    pub input: PathBuf,
    pub output: Option<PathBuf>,
    pub options: Value,
    pub state: RunState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub completed_at_ms: Option<i64>,
}

impl RunRecord {
    pub fn in_place(&self) -> bool {
        self.output.is_none()
    }

    fn from_row(row: &Row<'_>) -> rusqlite::Result<std::result::Result<Self, Error>> {
        let options_json: String = row.get("options_json")?;
        let state: String = row.get("state")?;
        let id: String = row.get("id")?;
        let record = (|| {
            Ok(Self {
                options: serde_json::from_str(&options_json)
                    .map_err(|e| Error::Corrupt(format!("run {id}: options_json: {e}")))?,
                state: state
                    .parse()
                    .map_err(|e| Error::Corrupt(format!("run {id}: {e}")))?,
                identity: row.get("identity")?,
                job: row.get("job")?,
                input: path_from_blob(row.get("input")?),
                output: row.get::<_, Option<Vec<u8>>>("output")?.map(path_from_blob),
                created_at_ms: row.get("created_at")?,
                updated_at_ms: row.get("updated_at")?,
                completed_at_ms: row.get("completed_at")?,
                id: id.clone(),
            })
        })();
        // Database errors propagate through rusqlite; decoding errors become `Error::Corrupt`.
        match record {
            Ok(r) => Ok(Ok(r)),
            Err(Error::Sql(e)) => Err(e),
            Err(e) => Ok(Err(e)),
        }
    }
}

/// The result of [`Ledger::open_run`].
#[derive(Debug, Clone, PartialEq)]
pub struct OpenedRun {
    pub run: RunRecord,
    /// True when an active run with this identity already existed and is being continued.
    pub resumed: bool,
    /// The run `--fresh` abandoned, if any.
    pub abandoned: Option<String>,
}

/// A run plus how many of its units are in each state.
#[derive(Debug, Clone, PartialEq)]
pub struct RunSummary {
    pub run: RunRecord,
    pub units: BTreeMap<UnitState, u64>,
}

impl RunSummary {
    pub fn total_units(&self) -> u64 {
        self.units.values().sum()
    }

    pub fn count(&self, state: UnitState) -> u64 {
        self.units.get(&state).copied().unwrap_or(0)
    }
}

const RUN_COLUMNS: &str =
    "id, identity, job, input, output, options_json, state, created_at, updated_at, completed_at";

impl Ledger {
    /// Resumes the active run with `spec`'s identity, or creates one. With `fresh`, an active run
    /// with this identity is marked abandoned first and a new run is created.
    pub fn open_run(&mut self, spec: &RunSpec, fresh: bool) -> Result<OpenedRun> {
        let identity = spec.identity();
        let options_json = canonical(&spec.options);
        let (id, resumed, abandoned) = self.write(|tx| {
            let now = now_ms();
            let active: Option<String> = tx
                .query_row(
                    "SELECT id FROM runs WHERE identity = ?1 AND state = 'active'",
                    [&identity],
                    |r| r.get(0),
                )
                .optional()?;
            let mut abandoned = None;
            if let Some(id) = active {
                if !fresh {
                    tx.execute("UPDATE runs SET updated_at = ?1 WHERE id = ?2", params![now, id])?;
                    return Ok((id, true, None));
                }
                tx.execute(
                    "UPDATE runs SET state = 'abandoned', updated_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
                abandoned = Some(id);
            }
            for salt in 0u64.. {
                let id = new_run_id(&identity, now, salt);
                let inserted = tx.execute(
                    "INSERT OR IGNORE INTO runs
                       (id, identity, job, input, output, options_json, state, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7, ?7)",
                    params![
                        id,
                        identity,
                        spec.job,
                        path_blob(&spec.input),
                        spec.output.as_deref().map(path_blob),
                        options_json,
                        now
                    ],
                )?;
                if inserted == 1 {
                    return Ok((id, false, abandoned));
                }
            }
            unreachable!("u64 salts exhausted")
        })?;
        Ok(OpenedRun {
            run: self.get_run(&id)?,
            resumed,
            abandoned,
        })
    }

    pub fn get_run(&self, id: &str) -> Result<RunRecord> {
        self.conn()
            .query_row(
                &format!("SELECT {RUN_COLUMNS} FROM runs WHERE id = ?1"),
                [id],
                RunRecord::from_row,
            )
            .optional()?
            .ok_or_else(|| Error::NoSuchRun(id.to_string()))?
    }

    /// Marks a run completed or abandoned (or active again).
    pub fn set_run_state(&mut self, id: &str, state: RunState) -> Result<()> {
        let changed = self.write(|tx| {
            let now = now_ms();
            let completed_at = (state == RunState::Completed).then_some(now);
            Ok(tx.execute(
                "UPDATE runs SET state = ?1, updated_at = ?2, completed_at = ?3 WHERE id = ?4",
                params![state.as_str(), now, completed_at, id],
            )?)
        })?;
        if changed == 0 {
            return Err(Error::NoSuchRun(id.to_string()));
        }
        Ok(())
    }

    /// Every run, newest first, with unit counts by state.
    pub fn list_runs(&self) -> Result<Vec<RunSummary>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {RUN_COLUMNS} FROM runs ORDER BY created_at DESC, id DESC"
        ))?;
        let runs = stmt
            .query_map([], RunRecord::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut counts = self
            .conn()
            .prepare("SELECT state, count(*) FROM units WHERE run_id = ?1 GROUP BY state")?;
        let mut out = Vec::with_capacity(runs.len());
        for run in runs {
            let run = run?;
            let mut units = BTreeMap::new();
            for row in counts.query_map([&run.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (state, n) = row?;
                let state = state
                    .parse()
                    .map_err(|e| Error::Corrupt(format!("run {}: {e}", run.id)))?;
                units.insert(state, n as u64);
            }
            out.push(RunSummary { run, units });
        }
        Ok(out)
    }
}

/// `20261208-3fa2c1d9`: the UTC creation date plus 32 bits of a hash of the identity, the time,
/// the process and a salt that is raised if the id is taken.
fn new_run_id(identity: &str, now_ms: i64, salt: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = format!("{identity}/{nanos}/{}/{salt}", std::process::id());
    format!(
        "{}-{:08x}",
        utc_date_compact(now_ms),
        xxh3_64(seed.as_bytes()) as u32
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(options: Value) -> RunSpec {
        RunSpec {
            job: "comics-avif".into(),
            input: PathBuf::from("/mnt/raid6/comics/Dekai"),
            output: None,
            options,
        }
    }

    fn ledger() -> (tempfile::TempDir, Ledger) {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("xdis.db")).unwrap();
        (dir, ledger)
    }

    #[test]
    fn identity_is_pinned() {
        // Changing this value means every existing run stops resuming. Do it only on purpose, and
        // bump IDENTITY_VERSION with it.
        let s = spec(json!({"smaller_only": false}));
        assert_eq!(
            s.canonical_json(),
            r#"{"input":"2f6d6e742f72616964362f636f6d6963732f44656b6169","job":"comics-avif","options":{"smaller_only":false},"output":null,"v":1}"#
        );
        assert_eq!(
            s.identity(),
            format!("{:032x}", xxh3_128(s.canonical_json().as_bytes()))
        );
    }

    #[test]
    fn identity_ignores_key_order_and_sees_every_field() {
        let a = spec(json!({"a": 1, "b": {"y": [1, 2], "x": null}}));
        let b = spec(json!({"b": {"x": null, "y": [1, 2]}, "a": 1}));
        assert_eq!(a.identity(), b.identity());
        assert_ne!(
            a.identity(),
            spec(json!({"a": 2, "b": {"x": null, "y": [1, 2]}})).identity()
        );
        let mut out = a.clone();
        out.output = Some("/tmp/out".into());
        assert_ne!(a.identity(), out.identity());
        let mut job = a.clone();
        job.job = "exec".into();
        assert_ne!(a.identity(), job.identity());
        let mut input = a.clone();
        input.input = "/mnt/raid6/comics/Dekai2".into();
        assert_ne!(a.identity(), input.identity());
    }

    #[test]
    fn non_utf8_paths_round_trip() {
        let (_dir, mut ledger) = ledger();
        let mut s = spec(json!({}));
        s.input = PathBuf::from(OsString::from_vec(b"/tmp/\xff\xfe name\n".to_vec()));
        let opened = ledger.open_run(&s, false).unwrap();
        assert_eq!(opened.run.input, s.input);
    }

    #[test]
    fn rerun_resumes_the_active_run() {
        let (_dir, mut ledger) = ledger();
        let s = spec(json!({"smaller_only": true}));
        let first = ledger.open_run(&s, false).unwrap();
        assert!(!first.resumed);
        assert_eq!(first.run.state, RunState::Active);
        let second = ledger.open_run(&s, false).unwrap();
        assert!(second.resumed);
        assert_eq!(second.run.id, first.run.id);
        assert_eq!(ledger.list_runs().unwrap().len(), 1);
    }

    #[test]
    fn different_options_make_a_different_run() {
        let (_dir, mut ledger) = ledger();
        let a = ledger
            .open_run(&spec(json!({"smaller_only": true})), false)
            .unwrap();
        let b = ledger
            .open_run(&spec(json!({"smaller_only": false})), false)
            .unwrap();
        assert_ne!(a.run.id, b.run.id);
        assert!(!b.resumed);
    }

    #[test]
    fn fresh_abandons_the_active_run() {
        let (_dir, mut ledger) = ledger();
        let s = spec(json!({}));
        let first = ledger.open_run(&s, false).unwrap();
        let fresh = ledger.open_run(&s, true).unwrap();
        assert!(!fresh.resumed);
        assert_eq!(fresh.abandoned.as_deref(), Some(first.run.id.as_str()));
        assert_ne!(fresh.run.id, first.run.id);
        assert_eq!(ledger.get_run(&first.run.id).unwrap().state, RunState::Abandoned);
        // The new run is the one that resumes now.
        assert_eq!(ledger.open_run(&s, false).unwrap().run.id, fresh.run.id);
    }

    #[test]
    fn completed_runs_are_not_resumed() {
        let (_dir, mut ledger) = ledger();
        let s = spec(json!({}));
        let first = ledger.open_run(&s, false).unwrap();
        ledger.set_run_state(&first.run.id, RunState::Completed).unwrap();
        let done = ledger.get_run(&first.run.id).unwrap();
        assert!(done.completed_at_ms.is_some());
        let next = ledger.open_run(&s, false).unwrap();
        assert!(!next.resumed);
        assert_ne!(next.run.id, first.run.id);
    }

    #[test]
    fn database_allows_one_active_run_per_identity() {
        let (_dir, ledger) = ledger();
        let insert = |id: &str| {
            ledger.conn().execute(
                "INSERT INTO runs (id, identity, job, input, options_json, state, created_at, updated_at)
                 VALUES (?1, 'same', 'j', x'2f', '{}', 'active', 0, 0)",
                [id],
            )
        };
        insert("a").unwrap();
        assert!(insert("b").is_err());
    }

    #[test]
    fn run_ids_look_right() {
        let id = new_run_id("abc", 1_796_749_445_000, 0);
        assert!(id.starts_with("20261208-"), "{id}");
        assert_eq!(id.len(), "20261208-".len() + 8);
        assert_ne!(new_run_id("abc", 0, 0), new_run_id("abc", 0, 1));
    }

    #[test]
    fn upgrading_to_v3_carries_failed_units_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("xdis.db");
        let mut ledger = Ledger::open(&path).unwrap();
        let run = ledger.open_run(&spec(json!({})), false).unwrap().run;
        // A ledger from before V3: its failed units are all it knows of failures.
        ledger
            .conn()
            .execute_batch(&format!(
                "DROP TABLE failures; DROP TABLE probes; DROP TABLE scenes; PRAGMA user_version = 2;
                 INSERT INTO units (run_id, path, ordinal, size, mtime_ns, dev, ino, ctime_ns, state, error, updated_at) VALUES
                   ('{0}', x'61', 0, 7, 9, 0, 0, 0, 'failed', 'bad page', 5),
                   ('{0}', x'62', 1, 0, 0, 0, 0, 0, 'failed', 'the source archive is gone', 6),
                   ('{0}', x'63', 2, 0, 0, 0, 0, 0, 'committed', NULL, 7)",
                run.id
            ))
            .unwrap();
        drop(ledger);
        let ledger = Ledger::open(&path).unwrap();
        let failures = ledger.failures(None).unwrap();
        assert_eq!(failures.len(), 1, "{failures:?}");
        let f = &failures[0];
        assert_eq!(
            (
                f.path.as_path(),
                f.size,
                f.mtime_ns,
                f.xxh3.as_deref(),
                f.error.as_str(),
                f.run_id.as_str()
            ),
            (std::path::Path::new("a"), 7, 9, None, "bad page", run.id.as_str())
        );
    }

    #[test]
    fn list_counts_units_by_state() {
        let (_dir, mut ledger) = ledger();
        let run = ledger.open_run(&spec(json!({})), false).unwrap().run;
        ledger
            .conn()
            .execute_batch(&format!(
                "INSERT INTO units (run_id, path, ordinal, size, mtime_ns, dev, ino, ctime_ns, state, updated_at) VALUES
                   ('{0}', x'61', 0, 0, 0, 0, 0, 0, 'committed', 0),
                   ('{0}', x'62', 1, 0, 0, 0, 0, 0, 'committed', 0),
                   ('{0}', x'63', 2, 0, 0, 0, 0, 0, 'failed', 0),
                   ('{0}', x'64', 3, 0, 0, 0, 0, 0, 'pending', 0)",
                run.id
            ))
            .unwrap();
        let summaries = ledger.list_runs().unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].count(UnitState::Committed), 2);
        assert_eq!(summaries[0].count(UnitState::Failed), 1);
        assert_eq!(summaries[0].count(UnitState::Skipped), 0);
        assert_eq!(summaries[0].total_units(), 4);
    }

    #[test]
    fn unknown_run_is_an_error() {
        let (_dir, mut ledger) = ledger();
        assert!(matches!(ledger.get_run("nope"), Err(Error::NoSuchRun(_))));
        assert!(matches!(
            ledger.set_run_state("nope", RunState::Completed),
            Err(Error::NoSuchRun(_))
        ));
    }
}
