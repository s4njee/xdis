//! Member names: the safety key, suffixes, and target names. Each function mirrors the Python
//! that `czbtoavif` used (`PurePosixPath.suffix`, `.with_suffix`, `str.casefold`).

use crate::{Error, Result};

/// Full Unicode case folding, like Python's `str.casefold`.
pub fn casefold(s: &str) -> String {
    caseless::default_case_fold_str(s)
}

/// The collision key of a member name, or an error if the name could escape an extraction root:
/// NUL or `\`, an empty, `.` or `..` component, a drive letter, or a symlink entry.
pub(crate) fn member_key(name: &str, external_attributes: u32) -> Result<String> {
    let trimmed = name.trim_end_matches('/');
    let parts: Vec<&str> = trimmed.split('/').collect();
    let drive = {
        let b = name.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    let symlink = (external_attributes >> 16) & 0o170000 == 0o120000;
    if name.contains(['\0', '\\']) || parts.iter().any(|p| matches!(*p, "" | "." | "..")) || drive || symlink
    {
        return Err(Error::UnsafeMember(name.to_string()));
    }
    Ok(casefold(&parts.join("/")))
}

/// The final component's suffix, including the dot, as `PurePosixPath.suffix` defines it:
/// empty for `name`, `.hidden` and `name.`.
pub fn suffix(name: &str) -> &str {
    let last = name.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    match last.rfind('.') {
        Some(i) if i > 0 && i + 1 < last.len() => &last[i..],
        _ => "",
    }
}

/// Replaces (or adds) the final component's suffix, as `PurePosixPath.with_suffix` does.
pub fn with_suffix(name: &str, new_suffix: &str) -> String {
    let old = suffix(name);
    format!("{}{new_suffix}", &name[..name.len() - old.len()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffixes_follow_purepath() {
        assert_eq!(suffix("a/b.JPG"), ".JPG");
        assert_eq!(suffix("a/b.tar.gz"), ".gz");
        assert_eq!(suffix(".png"), "");
        assert_eq!(suffix("dir.d/file"), "");
        assert_eq!(suffix("file."), "");
        assert_eq!(with_suffix("ch1/001.jpeg", ".avif"), "ch1/001.avif");
        assert_eq!(with_suffix("ch1/v1.0/001.png", ".avif"), "ch1/v1.0/001.avif");
    }

    #[test]
    fn unsafe_names_are_rejected() {
        for bad in [
            "/abs.jpg",
            "a/../b.jpg",
            "a//b.jpg",
            "./a.jpg",
            "a\\b.jpg",
            "C:x.jpg",
            "a\0b",
            "",
        ] {
            assert!(member_key(bad, 0).is_err(), "{bad:?} should be unsafe");
        }
        let symlink = 0o120777 << 16;
        assert!(member_key("link.jpg", symlink).is_err());
        assert_eq!(
            member_key("Dir/Page.JPG", 0o100644 << 16).unwrap(),
            "dir/page.jpg"
        );
        assert_eq!(member_key("dir/", 0o040755 << 16).unwrap(), "dir");
    }

    #[test]
    fn casefold_is_full_unicode() {
        assert_eq!(casefold("Straße.JPG"), "strasse.jpg");
        assert_eq!(casefold("ΣΑΣ"), casefold("σας"));
    }
}
