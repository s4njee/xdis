//! End-to-end `xdo run comics-avif` on this machine (plan.md §6 step 2), with stand-ins for avifenc
//! and avifdec so the tests run anywhere and fast. The fake encoder writes `AVIF:` and the page's
//! bytes, optionally padded (`XDO_FAKE_PAD`) or after a pause (`XDO_FAKE_SLEEP`), and fails on
//! pages containing `BADPAGE` while `XDO_FAKE_FAIL` is set.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const FAKE_AVIFENC: &str = r#"#!/bin/sh
for a; do in="$out"; out="$a"; done
if [ -n "$XDO_FAKE_SLEEP" ]; then sleep "$XDO_FAKE_SLEEP"; fi
if [ -n "$XDO_FAKE_FAIL" ] && grep -q BADPAGE "$in"; then echo "broken page" >&2; exit 1; fi
{ printf 'AVIF:'; cat "$in"; if [ -n "$XDO_FAKE_PAD" ]; then head -c "$XDO_FAKE_PAD" /dev/zero; fi; } > "$out"
"#;

const FAKE_AVIFDEC: &str = "#!/bin/sh\nprintf ' * Bit Depth : 10\\n * Format    : YUV444\\n'\n";

struct Env {
    dir: tempfile::TempDir,
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Env {
    fn new() -> Self {
        let env = Env {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::write(
            env.path().join("xdo.toml"),
            "[[worker]]\nname = \"local\"\nkind = \"local\"\nslots = 3\n",
        )
        .unwrap();
        std::fs::create_dir_all(env.lib()).unwrap();
        script(&env.path().join("avifenc"), FAKE_AVIFENC);
        script(&env.path().join("avifdec"), FAKE_AVIFDEC);
        env
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn lib(&self) -> PathBuf {
        self.path().join("library")
    }
    fn xdo(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xdo"));
        cmd.args(args)
            .current_dir(self.path())
            .env("XDO_CONFIG", self.path().join("xdo.toml"))
            .env("XDO_DB", self.path().join("state/xdo.db"))
            .env("XDO_TOOL_AVIFENC", self.path().join("avifenc"))
            .env("XDO_TOOL_AVIFDEC", self.path().join("avifdec"))
            .env("XDO_TOOL_MAGICK", "/nonexistent/magick")
            .env_remove("XDO_FAKE_FAIL")
            .env_remove("XDO_FAKE_PAD");
        for (k, v) in vars {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn png() -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", &[0u8; 13][..]), (b"IDAT", b"pixels"), (b"IEND", b"")] {
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(kind);
        out.extend(data);
        out.extend([0, 0, 0, 0]);
    }
    out
}

fn write_zip(path: &Path, members: &[(&str, &[u8], CompressionMethod)]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut w = ZipWriter::new(std::fs::File::create(path).unwrap());
    w.set_comment("kept").unwrap();
    for (name, data, method) in members {
        let options = SimpleFileOptions::default()
            .compression_method(*method)
            .unix_permissions(0o644);
        if name.ends_with('/') {
            w.add_directory(*name, options).unwrap();
        } else {
            w.start_file(*name, options).unwrap();
            w.write_all(data).unwrap();
        }
    }
    w.finish().unwrap();
}

/// Each member's name and contents.
fn members(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut archive = ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    (0..archive.len())
        .map(|i| {
            let mut m = archive.by_index(i).unwrap();
            let mut data = Vec::new();
            m.read_to_end(&mut data).unwrap();
            (m.name().unwrap().into_owned(), data)
        })
        .collect()
}

fn book(path: &Path, pages: usize) {
    let png = png();
    let jpegs: Vec<Vec<u8>> = (0..pages)
        .map(|i| format!("jpeg page {i}").into_bytes())
        .collect();
    let names: Vec<String> = (0..pages).map(|i| format!("ch/{:03}.jpg", i + 1)).collect();
    let mut list: Vec<(&str, &[u8], CompressionMethod)> = vec![("ch/", b"", CompressionMethod::Stored)];
    for (name, data) in names.iter().zip(&jpegs) {
        list.push((name, data, CompressionMethod::Deflated));
    }
    list.push(("ComicInfo.xml", b"<ComicInfo/>", CompressionMethod::Deflated));
    list.push(("cover.png", &png, CompressionMethod::Stored));
    write_zip(path, &list);
}

fn run_dir_count(env: &Env) -> usize {
    std::fs::read_dir(env.lib().join(".xdo/runs")).map_or(0, |d| d.count())
}

fn leftovers(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(".xdo-part-") {
                found.push(e.path());
            }
            if e.file_type().unwrap().is_dir() {
                dirs.push(e.path());
            }
        }
    }
    found
}

#[test]
fn in_place_converts_every_page_and_keeps_the_rest() {
    let env = Env::new();
    book(&env.lib().join("a/Book One.cbz"), 5);
    write_zip(
        &env.lib().join("Text Only.zip"),
        &[("notes.txt", b"words", CompressionMethod::Deflated)],
    );
    std::fs::write(env.lib().join("Empty.cbz"), b"").unwrap();
    std::fs::set_permissions(
        env.lib().join("a/Book One.cbz"),
        std::fs::Permissions::from_mode(0o604),
    )
    .unwrap();

    let out = env.xdo(
        &[
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("converted Book One.cbz"), "{err}");
    assert!(err.contains("3 archives: 1 converted, 2 skipped"), "{err}");

    let converted = members(&env.lib().join("a/Book One.cbz"));
    let names: Vec<&str> = converted.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "ch/",
            "ch/001.avif",
            "ch/002.avif",
            "ch/003.avif",
            "ch/004.avif",
            "ch/005.avif",
            "ComicInfo.xml",
            "cover.avif"
        ]
    );
    assert_eq!(converted[1].1, b"AVIF:jpeg page 0");
    assert_eq!(converted[6].1, b"<ComicInfo/>");
    assert_eq!(converted[7].1, [b"AVIF:".as_slice(), &png()].concat());
    let mode = std::fs::metadata(env.lib().join("a/Book One.cbz"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o604, "the source's permissions are kept");
    assert_eq!(run_dir_count(&env), 0, "a completed run removes its staging");
    assert!(leftovers(&env.lib()).is_empty());

    // The run completed, so the same command starts a new run, which finds nothing to do.
    let again = env.xdo(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    assert!(stderr(&again).contains("Started run"), "{}", stderr(&again));
    assert!(
        stderr(&again).contains("0 converted, 3 skipped"),
        "{}",
        stderr(&again)
    );
}

#[test]
fn a_failed_page_keeps_the_original_and_a_rerun_retries_it() {
    let env = Env::new();
    let path = env.lib().join("Bad.cbz");
    write_zip(
        &path,
        &[
            ("001.jpg", b"good", CompressionMethod::Stored),
            ("002.jpg", b"BADPAGE", CompressionMethod::Stored),
            ("003.jpg", b"good too", CompressionMethod::Stored),
        ],
    );
    book(&env.lib().join("Good.cbz"), 3);
    let original = std::fs::read(&path).unwrap();

    let out = env.xdo(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDO_FAKE_FAIL", "1")],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("FAILED Bad.cbz: Page 2 002.jpg: ") && err.contains("avifenc exited exit status: 1"),
        "{err}"
    );
    assert!(err.contains("1 converted") && err.contains("1 FAILED"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), original, "the original is kept");
    let run_dir = std::fs::read_dir(env.lib().join(".xdo/runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let log = std::fs::read_to_string(run_dir.join("errors.log")).unwrap();
    assert!(log.contains("Bad.cbz\nPage 2 002.jpg: "), "{log}");
    assert!(log.contains("broken page"), "{log}");
    assert!(leftovers(&env.lib()).is_empty());

    // The run stays active; rerunning resumes it and retries only the failed archive.
    let again = env.xdo(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    let err = stderr(&again);
    assert!(err.contains("Resuming run"), "{err}");
    assert!(
        err.contains("converted Bad.cbz") && !err.contains("converted Good.cbz"),
        "{err}"
    );
    assert!(err.contains("1 finished earlier"), "{err}");
    let names: Vec<String> = members(&path).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["001.avif", "002.avif", "003.avif"]);
}

#[test]
fn output_mode_writes_cbz_files_and_never_overwrites() {
    let env = Env::new();
    book(&env.lib().join("x/Vol 1.zip"), 2);
    book(&env.lib().join("x/Vol 2.cbz"), 2);
    let before = std::fs::read(env.lib().join("x/Vol 1.zip")).unwrap();
    std::fs::create_dir_all(env.path().join("out/x")).unwrap();
    std::fs::write(env.path().join("out/x/Vol 2.cbz"), b"already here").unwrap();

    let out = env.xdo(&["run", "comics-avif", "library", "--output", "out"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("1 converted, 1 skipped (1 output exists)"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        std::fs::read(env.lib().join("x/Vol 1.zip")).unwrap(),
        before,
        "the input is untouched"
    );
    let names: Vec<String> = members(&env.path().join("out/x/Vol 1.cbz"))
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(
        names,
        ["ch/", "ch/001.avif", "ch/002.avif", "ComicInfo.xml", "cover.avif"]
    );
    assert_eq!(
        std::fs::read(env.path().join("out/x/Vol 2.cbz")).unwrap(),
        b"already here"
    );
    assert!(leftovers(env.path()).is_empty());
}

#[test]
fn output_collisions_are_refused_before_any_work() {
    let env = Env::new();
    book(&env.lib().join("Same.zip"), 1);
    book(&env.lib().join("Same.cbz"), 1);
    let out = env.xdo(&["run", "comics-avif", "library", "--output", "out"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("would both be written to"),
        "{}",
        stderr(&out)
    );
    assert!(!env.path().join("out").exists());
}

#[test]
fn smaller_only_keeps_an_original_that_would_grow() {
    let env = Env::new();
    let path = env.lib().join("Tiny.cbz");
    book(&path, 2);
    let original = std::fs::read(&path).unwrap();
    let out = env.xdo(
        &["run", "comics-avif", "library", "--in-place", "--smaller-only"],
        &[("XDO_FAKE_PAD", "50000")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("1 skipped (1 not smaller)"),
        "{}",
        stderr(&out)
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(leftovers(&env.lib()).is_empty());
}

#[test]
fn a_single_archive_can_be_the_input() {
    let env = Env::new();
    let path = env.lib().join("One.cbz");
    book(&path, 1);
    book(&env.lib().join("Other.cbz"), 1);
    let out = env.xdo(&["run", "comics-avif", "library/One.cbz", "--in-place"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("1 archives: 1 converted"),
        "{}",
        stderr(&out)
    );
    assert!(members(&env.lib().join("Other.cbz"))
        .iter()
        .any(|(n, _)| n == "ch/001.jpg"));
}

#[test]
fn a_second_run_on_the_same_tree_is_refused() {
    let env = Env::new();
    std::fs::create_dir_all(env.lib().join(".xdo")).unwrap();
    let lock = std::fs::File::create(env.lib().join(".xdo/lock")).unwrap();
    lock.lock().unwrap();
    let out = env.xdo(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("another xdo run"), "{}", stderr(&out));
}

#[test]
fn a_killed_run_resumes_where_it_stopped() {
    let env = Env::new();
    for i in 0..4 {
        book(&env.lib().join(format!("Book {i}.cbz")), 6);
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_xdo"))
        .args([
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "1",
            "--open-units",
            "2",
        ])
        .current_dir(env.path())
        .env("XDO_CONFIG", env.path().join("xdo.toml"))
        .env("XDO_DB", env.path().join("state/xdo.db"))
        .env("XDO_TOOL_AVIFENC", env.path().join("avifenc"))
        .env("XDO_TOOL_AVIFDEC", env.path().join("avifdec"))
        .env("XDO_FAKE_SLEEP", "0.1")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until some chunks are done, but not all.
    let started = std::time::Instant::now();
    let done_dirs = || -> usize {
        let Ok(runs) = std::fs::read_dir(env.lib().join(".xdo/runs")) else {
            return 0;
        };
        runs.flatten()
            .flat_map(|r| {
                std::fs::read_dir(r.path().join("units"))
                    .into_iter()
                    .flatten()
                    .flatten()
            })
            .flat_map(|u| std::fs::read_dir(u.path().join("done")).into_iter().flatten())
            .count()
    };
    while done_dirs() < 3 && started.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    // Let encoders the kill orphaned finish, as they would after a real crash.
    std::thread::sleep(std::time::Duration::from_millis(300));

    let out = env.xdo(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stderr(&out).contains("Resuming run"), "{}", stderr(&out));
    for i in 0..4 {
        let names: Vec<String> = members(&env.lib().join(format!("Book {i}.cbz")))
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            names.iter().filter(|n| n.ends_with(".avif")).count(),
            7,
            "Book {i}: {names:?}"
        );
    }
    assert_eq!(run_dir_count(&env), 0);
    assert!(leftovers(&env.lib()).is_empty());
}
