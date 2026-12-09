//! The run ledger (plan.md E1): one SQLite database, in WAL mode with `synchronous=FULL`, that holds
//! every run, unit, task, lease attempt, worker session, mismatch approval and commit intent.
//!
//! Rules every caller relies on:
//! - Each state transition is one `IMMEDIATE` transaction, so a crash at any instant leaves the
//!   ledger consistent (tested in `tests/crash.rs`).
//! - File identity is stored as raw stat columns ([`FileStamp`]), never as a hash, so it stays
//!   comparable across builds. (`czbtoavif` hashed it with `DefaultHasher`, whose output may change
//!   between Rust releases.)
//! - Paths are stored as raw bytes (`BLOB`), so non-UTF-8 names survive.

mod failures;
mod fingerprints;
mod intents;
mod probes;
mod runs;
mod schema;
mod sessions;
mod stamp;
mod states;
mod tasks;
mod time;
mod units;

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

pub use failures::FailureRecord;
pub use fingerprints::{Decision, MixedPolicy};
pub use intents::CommitIntent;
pub use runs::{OpenedRun, RunRecord, RunSpec, RunSummary};
pub use sessions::SessionRecord;
pub use stamp::FileStamp;
pub use states::{ErrorClass, ParseStateError, RunState, SkipReason, TaskState, UnitState, Verdict};
pub use tasks::{AttemptEnd, Lease, NewTask, NewUnit};
pub use time::{format_utc_ms, now_ms};
pub use units::{TaskRecord, UnitEnd, UnitRecord};

/// The newest schema version this build understands.
pub const SCHEMA_VERSION: i64 = schema::MIGRATIONS.len() as i64;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    // Not marked as the source: the message already includes it, and `{:#}` would repeat it.
    #[error("ledger database error: {0}")]
    Sql(rusqlite::Error),
    #[error("ledger I/O error at {path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error(
        "ledger schema version {found} is newer than this xdis supports ({supported}); use a newer xdis"
    )]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("ledger schema version {found} is older than this xdis expects ({expected}); open it read-write once to migrate it")]
    SchemaTooOld { found: i64, expected: i64 },
    #[error("SQLite did not switch to WAL mode (journal_mode is {0:?})")]
    NotWal(String),
    #[error("ledger row has an invalid value: {0}")]
    Corrupt(String),
    #[error("no run with id {0:?}")]
    NoSuchRun(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sql(e)
    }
}

/// An open ledger. Methods that change state take `&mut self` and run in one transaction.
pub struct Ledger {
    conn: Connection,
    path: PathBuf,
}

impl Ledger {
    /// `$XDG_STATE_HOME/xdis/xdis.db`, or `~/.local/state/xdis/xdis.db`; or `xdo/xdo.db` there,
    /// its name before the project was called xdis, when only that one exists.
    pub fn default_path() -> Option<PathBuf> {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
        let (new, old) = (state.join("xdis/xdis.db"), state.join("xdo/xdo.db"));
        Some(if !new.exists() && old.exists() { old } else { new })
    }

    /// Opens (creating it and its directory if needed) and migrates the ledger at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.into(),
                source,
            })?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::NotWal(mode));
        }
        conn.execute_batch("PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;")?;
        schema::migrate(&mut conn)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    /// Opens an existing ledger without writing to it, for `xdis status` while a run is active.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
        )?;
        conn.busy_timeout(Duration::from_secs(10))?;
        let found = schema::version(&conn)?;
        if found > SCHEMA_VERSION {
            return Err(Error::SchemaTooNew {
                found,
                supported: SCHEMA_VERSION,
            });
        }
        if found < SCHEMA_VERSION {
            return Err(Error::SchemaTooOld {
                found,
                expected: SCHEMA_VERSION,
            });
        }
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs `f` in one `IMMEDIATE` transaction: it commits if `f` returns `Ok`, and rolls back
    /// otherwise.
    pub(crate) fn write<T>(&mut self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// `PRAGMA integrity_check` and `foreign_key_check`; returns the problems found, if any.
    pub fn check_integrity(&self) -> Result<Vec<String>> {
        let mut problems = Vec::new();
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let row = row?;
            if row != "ok" {
                problems.push(row);
            }
        }
        let mut stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
        let rows = stmt.query_map([], |r| {
            Ok(format!("foreign key violation in {}", r.get::<_, String>(0)?))
        })?;
        for row in rows {
            problems.push(row?);
        }
        Ok(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_in_wal_mode_with_current_schema() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&dir.path().join("sub/xdis.db")).unwrap();
        let mode: String = ledger
            .conn()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let sync: i64 = ledger
            .conn()
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 2, "synchronous must be FULL");
        assert_eq!(schema::version(ledger.conn()).unwrap(), SCHEMA_VERSION);
        assert!(ledger.check_integrity().unwrap().is_empty());
    }

    #[test]
    fn reopening_does_not_remigrate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("xdis.db");
        drop(Ledger::open(&path).unwrap());
        let ledger = Ledger::open(&path).unwrap();
        assert_eq!(schema::version(ledger.conn()).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn refuses_a_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("xdis.db");
        let ledger = Ledger::open(&path).unwrap();
        ledger
            .conn()
            .execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
            .unwrap();
        drop(ledger);
        assert!(matches!(Ledger::open(&path), Err(Error::SchemaTooNew { .. })));
        assert!(matches!(
            Ledger::open_read_only(&path),
            Err(Error::SchemaTooNew { .. })
        ));
    }

    #[test]
    fn read_only_open_cannot_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("xdis.db");
        drop(Ledger::open(&path).unwrap());
        let ledger = Ledger::open_read_only(&path).unwrap();
        assert!(ledger.conn().execute("DELETE FROM runs", []).is_err());
    }
}
