//! Archives a job could not convert, kept across runs (schema V3, plan.md step 10).
//!
//! A failure is recorded when a unit settles as failed. Its row stays valid while the file's
//! size and mtime match: a run then skips the file instead of encoding it again, after a Ctrl-C
//! and resume as much as in a new run. `xxh3` names the content, so the files can be found and
//! processed later even if they move; it is filled in once the coordinator has read the file.

use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension};

use crate::runs::{path_blob, path_from_blob};
use crate::{FileStamp, Ledger, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureRecord {
    pub job: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ns: i64,
    /// xxh3-128 of the whole file, as 32 hex digits; `None` until it has been read.
    pub xxh3: Option<String>,
    pub error: String,
    pub run_id: String,
    pub failed_at: i64,
}

impl FailureRecord {
    /// True while the file on disk is still the one that failed.
    pub fn matches(&self, stamp: FileStamp) -> bool {
        self.size == stamp.size && self.mtime_ns == stamp.mtime_ns
    }
}

const COLUMNS: &str = "job, path, size, mtime_ns, xxh3, error, run_id, failed_at";

fn record(r: &rusqlite::Row<'_>) -> rusqlite::Result<FailureRecord> {
    Ok(FailureRecord {
        job: r.get(0)?,
        path: path_from_blob(r.get(1)?),
        size: r.get::<_, i64>(2)? as u64,
        mtime_ns: r.get(3)?,
        xxh3: r.get(4)?,
        error: r.get(5)?,
        run_id: r.get(6)?,
        failed_at: r.get(7)?,
    })
}

impl Ledger {
    /// Records that `path` failed. The hash is kept when the file is unchanged since it was taken.
    pub fn record_failure(
        &mut self,
        job: &str,
        path: &Path,
        stamp: FileStamp,
        error: &str,
        run_id: &str,
        at: i64,
    ) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO failures (job, path, size, mtime_ns, xxh3, error, run_id, failed_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7)
                 ON CONFLICT (job, path) DO UPDATE SET
                   xxh3 = CASE WHEN size = excluded.size AND mtime_ns = excluded.mtime_ns THEN xxh3 END,
                   size = excluded.size, mtime_ns = excluded.mtime_ns, error = excluded.error,
                   run_id = excluded.run_id, failed_at = excluded.failed_at",
                params![
                    job,
                    path_blob(path),
                    stamp.size as i64,
                    stamp.mtime_ns,
                    error,
                    run_id,
                    at
                ],
            )?;
            Ok(())
        })
    }

    /// Stores the hash read from `path`, if the file is still the one that failed.
    pub fn set_failure_hash(&mut self, job: &str, path: &Path, stamp: FileStamp, xxh3: &str) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.execute(
                "UPDATE failures SET xxh3 = ?5 WHERE job = ?1 AND path = ?2 AND size = ?3 AND mtime_ns = ?4",
                params![job, path_blob(path), stamp.size as i64, stamp.mtime_ns, xxh3],
            )? > 0)
        })
    }

    /// The failure recorded for `path`, whether or not the file has changed since.
    pub fn failure(&self, job: &str, path: &Path) -> Result<Option<FailureRecord>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM failures WHERE job = ?1 AND path = ?2"),
                params![job, path_blob(path)],
                record,
            )
            .optional()?)
    }

    /// Every recorded failure, of `job` or of all jobs, oldest first.
    pub fn failures(&self, job: Option<&str>) -> Result<Vec<FailureRecord>> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLUMNS} FROM failures WHERE ?1 IS NULL OR job = ?1 ORDER BY failed_at, path"
        ))?;
        let rows = stmt.query_map(params![job], record)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forgets the failure of `path`, once it converted after all. Returns whether there was one.
    pub fn forget_failure(&mut self, job: &str, path: &Path) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.execute(
                "DELETE FROM failures WHERE job = ?1 AND path = ?2",
                params![job, path_blob(path)],
            )? > 0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(size: u64, mtime_ns: i64) -> FileStamp {
        FileStamp {
            size,
            mtime_ns,
            dev: 1,
            ino: 2,
            ctime_ns: 3,
        }
    }

    #[test]
    fn a_failure_is_kept_hashed_and_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("x.db")).unwrap();
        let path = Path::new("/lib/a.cbz");
        assert_eq!(ledger.failure("comics-avif", path).unwrap(), None);

        ledger
            .record_failure("comics-avif", path, stamp(10, 5), "bad page", "r1", 100)
            .unwrap();
        // A hash for another version of the file is not taken.
        assert!(!ledger
            .set_failure_hash("comics-avif", path, stamp(11, 5), "ff")
            .unwrap());
        assert!(ledger
            .set_failure_hash("comics-avif", path, stamp(10, 5), "abcd")
            .unwrap());
        let f = ledger.failure("comics-avif", path).unwrap().unwrap();
        assert_eq!(
            (f.xxh3.as_deref(), f.error.as_str(), f.run_id.as_str()),
            (Some("abcd"), "bad page", "r1")
        );
        assert!(f.matches(stamp(10, 5)));
        assert!(!f.matches(stamp(10, 6)));
        assert!(ledger.failure("other-job", path).unwrap().is_none());

        // Failing again, unchanged, keeps the hash; a changed file loses it.
        ledger
            .record_failure("comics-avif", path, stamp(10, 5), "bad page", "r2", 200)
            .unwrap();
        assert_eq!(
            ledger
                .failure("comics-avif", path)
                .unwrap()
                .unwrap()
                .xxh3
                .as_deref(),
            Some("abcd")
        );
        ledger
            .record_failure("comics-avif", path, stamp(12, 5), "worse", "r3", 300)
            .unwrap();
        let f = ledger.failure("comics-avif", path).unwrap().unwrap();
        assert_eq!((f.xxh3, f.size, f.error.as_str()), (None, 12, "worse"));

        assert_eq!(ledger.failures(Some("comics-avif")).unwrap().len(), 1);
        assert_eq!(ledger.failures(None).unwrap().len(), 1);
        assert!(ledger.forget_failure("comics-avif", path).unwrap());
        assert!(!ledger.forget_failure("comics-avif", path).unwrap());
        assert!(ledger.failures(None).unwrap().is_empty());
    }
}
