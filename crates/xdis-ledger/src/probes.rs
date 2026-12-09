//! Stored `ffprobe` results (schema V4, backlog-ffmpeg.md F1.1): one row a source file, as JSON
//! the media crate writes and reads. The ledger only checks that the file and the probe's version
//! are unchanged; it never looks inside.

use std::path::Path;

use rusqlite::{params, OptionalExtension};

use crate::runs::path_blob;
use crate::{FileStamp, Ledger, Result};

impl Ledger {
    /// The probe stored for `path`, if the file still has `stamp` and it was taken by probe
    /// `version`.
    pub fn probe(&self, path: &Path, stamp: FileStamp, version: u32) -> Result<Option<String>> {
        let [size, mtime, dev, ino, ctime] = stamp.to_sql();
        Ok(self
            .conn()
            .query_row(
                "SELECT probe_json FROM probes WHERE path = ?1 AND size = ?2 AND mtime_ns = ?3
                 AND dev = ?4 AND ino = ?5 AND ctime_ns = ?6 AND version = ?7",
                params![path_blob(path), size, mtime, dev, ino, ctime, version],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Stores the probe of `path`, replacing any older one.
    pub fn store_probe(&mut self, path: &Path, stamp: FileStamp, version: u32, json: &str, at: i64) -> Result<()> {
        let [size, mtime, dev, ino, ctime] = stamp.to_sql();
        self.write(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO probes (path, size, mtime_ns, dev, ino, ctime_ns, version, probe_json, probed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![path_blob(path), size, mtime, dev, ino, ctime, version, json, at],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(size: u64) -> FileStamp {
        FileStamp { size, mtime_ns: 5, dev: 1, ino: 2, ctime_ns: 6 }
    }

    #[test]
    fn a_probe_is_found_only_for_the_same_file_and_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = Ledger::open(&dir.path().join("xdis.db")).unwrap();
        let path = Path::new("/films/a.mkv");
        assert_eq!(ledger.probe(path, stamp(10), 1).unwrap(), None);
        ledger.store_probe(path, stamp(10), 1, "{\"a\":1}", 7).unwrap();
        assert_eq!(ledger.probe(path, stamp(10), 1).unwrap().as_deref(), Some("{\"a\":1}"));
        assert_eq!(ledger.probe(path, stamp(11), 1).unwrap(), None, "the file changed");
        assert_eq!(ledger.probe(path, stamp(10), 2).unwrap(), None, "a newer probe shape");
        ledger.store_probe(path, stamp(11), 1, "{\"a\":2}", 8).unwrap();
        assert_eq!(ledger.probe(path, stamp(11), 1).unwrap().as_deref(), Some("{\"a\":2}"));
    }
}
