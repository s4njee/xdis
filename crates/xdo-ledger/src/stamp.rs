//! A file's identity as raw stat values: what "unchanged" means for resume, classification caching
//! and the commit protocol. Size, mtime, device, inode and ctime together also catch a file that
//! was replaced, or edited in place while keeping its size and mtime.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub size: u64,
    pub mtime_ns: i64,
    pub dev: u64,
    pub ino: u64,
    pub ctime_ns: i64,
}

impl FileStamp {
    pub fn from_metadata(meta: &Metadata) -> Self {
        Self {
            size: meta.size(),
            mtime_ns: meta
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.mtime_nsec()),
            dev: meta.dev(),
            ino: meta.ino(),
            ctime_ns: meta
                .ctime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.ctime_nsec()),
        }
    }

    /// The columns as SQLite stores them: `u64` values reinterpreted as `i64`, bit for bit.
    pub(crate) fn to_sql(self) -> [i64; 5] {
        [
            self.size as i64,
            self.mtime_ns,
            self.dev as i64,
            self.ino as i64,
            self.ctime_ns,
        ]
    }

    // Read back by the classify cache (E2.1) and commit intents (E6).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn from_sql(cols: [i64; 5]) -> Self {
        Self {
            size: cols[0] as u64,
            mtime_ns: cols[1],
            dev: cols[2] as u64,
            ino: cols[3] as u64,
            ctime_ns: cols[4],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_round_trip_keeps_values_above_i64_max() {
        let stamp = FileStamp {
            size: u64::MAX,
            mtime_ns: -5,
            dev: 1 << 63,
            ino: u64::MAX - 1,
            ctime_ns: i64::MAX,
        };
        assert_eq!(FileStamp::from_sql(stamp.to_sql()), stamp);
    }

    #[test]
    fn rewriting_a_file_changes_its_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"one").unwrap();
        let before = FileStamp::from_metadata(&std::fs::metadata(&path).unwrap());
        // Replace it with a same-sized file under the same name: the inode or ctime differs.
        let tmp = dir.path().join("g");
        std::fs::write(&tmp, b"two").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let after = FileStamp::from_metadata(&std::fs::metadata(&path).unwrap());
        assert_eq!(before.size, after.size);
        assert_ne!(before, after);
    }
}
