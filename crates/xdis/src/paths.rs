//! Canonical paths for run identity (E1.2). Ported from `resolve_target` in `czbtoavif.rs`.

use std::io;
use std::path::{Component, Path, PathBuf};

/// Makes `p` absolute and resolves every existing symlink in it, without creating anything. Parts
/// that do not exist yet are kept as written (with `.` and `..` applied), so an output directory
/// that is about to be created still has one canonical spelling.
pub fn resolve_target(p: &Path) -> io::Result<PathBuf> {
    let absolute = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()?.join(p)
    };
    let mut current = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                current.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                current.push(name);
                match current.symlink_metadata() {
                    Ok(_) => current = current.canonicalize()?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            other => current.push(other.as_os_str()),
        }
    }
    Ok(current)
}

/// True if either path contains the other (or they are equal). Both must be canonical.
pub fn nested(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// `.cbz` or `.zip`, case-insensitive (E2.1).
pub fn is_archive(p: &Path) -> bool {
    p.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("cbz") || s.eq_ignore_ascii_case("zip"))
}

/// The `xdis` executable, which runs workers: this one, or the `xdis` beside `xd`.
pub fn xdis_executable() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if exe
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("xdis"))
    {
        return Ok(exe);
    }
    let sibling = exe.with_file_name("xdis");
    if sibling.is_file() {
        Ok(sibling)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no xdis beside {}", exe.display()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_symlinks_in_existing_parts_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        let resolved = resolve_target(&root.join("link/new/../out")).unwrap();
        assert_eq!(resolved, root.join("real/out"));
        assert!(!root.join("real/out").exists(), "nothing is created");
    }

    #[test]
    fn nesting() {
        assert!(nested(Path::new("/a/b"), Path::new("/a")));
        assert!(nested(Path::new("/a"), Path::new("/a/b/c")));
        assert!(nested(Path::new("/a"), Path::new("/a")));
        assert!(!nested(Path::new("/a/b"), Path::new("/a/bc")));
    }

    #[test]
    fn archive_extensions() {
        assert!(is_archive(Path::new("x/Book 1.CBZ")));
        assert!(is_archive(Path::new("b.zip")));
        assert!(!is_archive(Path::new("b.cbr")));
        assert!(!is_archive(Path::new("cbz")));
    }
}
