//! E1.4: one xdis run per tree, and no xdis run while `czbtoavif` is converting the same library.

use std::fs::{self, File, TryLockError};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context};

use crate::paths::nested;

/// The directory xdis keeps beside the inputs: the lock, and staging under `runs/`.
pub const XDIS_DIR: &str = ".xdis";
/// Its name before the project was called xdis. A tree that has one keeps using it, so that runs
/// started under the old name resume, and an old build and a new one share the same lock.
pub const LEGACY_DIR: &str = ".xdo";

/// `<root>/.xdis`, or `<root>/.xdo` where only that one exists.
pub fn work_dir(root: &Path) -> PathBuf {
    legacy_or(root.join(XDIS_DIR), root.join(LEGACY_DIR))
}

/// True for a directory name xdis keeps for itself, which scans skip.
pub fn is_work_dir(name: &str) -> bool {
    name == XDIS_DIR || name == LEGACY_DIR
}

/// `new`, unless only `old`, its name from before the rename, exists.
pub fn legacy_or(new: PathBuf, old: PathBuf) -> PathBuf {
    if !new.exists() && old.exists() {
        old
    } else {
        new
    }
}

/// A `.czbtoavif-work-*` directory changed this recently means czbtoavif may still be working.
pub const CZBTOAVIF_QUIET: Duration = Duration::from_secs(10 * 60);

/// Holds `<root>/.xdis/lock` for as long as it lives.
#[derive(Debug)]
pub struct RunLock {
    _file: File,
    pub path: PathBuf,
}

/// Takes the run lock for `root`, failing at once if another xdis holds it.
pub fn lock(root: &Path) -> anyhow::Result<RunLock> {
    let dir = work_dir(root);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(RunLock { _file: file, path }),
        Err(TryLockError::WouldBlock) => bail!(
            "another xdis run is working on {} (it holds {})",
            root.display(),
            path.display()
        ),
        Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("lock {}", path.display())),
    }
}

/// True while an xdis run holds the lock for `root`. Creates nothing.
pub fn is_locked(root: &Path) -> bool {
    let path = work_dir(root).join("lock");
    match File::options().write(true).open(&path) {
        Ok(file) => matches!(file.try_lock(), Err(TryLockError::WouldBlock)),
        Err(_) => false,
    }
}

/// The process ids of running `czbtoavif` processes that may be working on `root`: one of their
/// arguments, resolved against their working directory, contains `root` or lies inside it. A
/// process whose arguments cannot be read counts. Empty where there is no `/proc`.
pub fn czbtoavif_processes(root: &Path) -> Vec<u32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let comm = fs::read_to_string(e.path().join("comm")).ok()?;
            if comm.trim_end() != "czbtoavif" {
                return None;
            }
            let overlaps = match (
                fs::read(e.path().join("cmdline")),
                fs::read_link(e.path().join("cwd")),
            ) {
                (Ok(cmdline), Ok(cwd)) => cmdline
                    .split(|b| *b == 0)
                    .skip(1)
                    .filter(|a| !a.is_empty() && !a.starts_with(b"-"))
                    .any(|arg| {
                        let arg = Path::new(std::ffi::OsStr::from_bytes(arg));
                        cwd.join(arg).canonicalize().is_ok_and(|p| nested(&p, root))
                    }),
                _ => true,
            };
            overlaps.then_some(pid)
        })
        .collect()
}

/// True if a directory changed within [`CZBTOAVIF_QUIET`].
pub fn recently_changed(dir: &Path) -> bool {
    dir.symlink_metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < CZBTOAVIF_QUIET)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_from_before_the_rename_keeps_its_xdo_dir() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(work_dir(root), root.join(".xdis"));
        fs::create_dir(root.join(".xdo")).unwrap();
        assert_eq!(work_dir(root), root.join(".xdo"));
        // The old build's lock is the new build's lock.
        let held = lock(root).unwrap();
        assert_eq!(held.path, root.join(".xdo/lock"));
        assert!(is_locked(root));
        drop(held);
        fs::create_dir(root.join(".xdis")).unwrap();
        assert_eq!(work_dir(root), root.join(".xdis"));
        assert!(is_work_dir(".xdo") && is_work_dir(".xdis") && !is_work_dir("xdis"));
    }

    #[test]
    fn a_second_lock_fails() {
        let dir = tempfile::tempdir().unwrap();
        let first = lock(dir.path()).unwrap();
        let err = lock(dir.path()).unwrap_err().to_string();
        assert!(err.contains("another xdis run"), "{err}");
        drop(first);
        // A process another test forks at that moment holds the descriptor, and with it the
        // lock, until it execs: retry briefly.
        let started = std::time::Instant::now();
        while let Err(e) = lock(dir.path()) {
            assert!(started.elapsed().as_secs() < 2, "{e}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn fresh_directories_count_as_recent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(recently_changed(dir.path()));
        assert!(!recently_changed(&dir.path().join("missing")));
    }
}
