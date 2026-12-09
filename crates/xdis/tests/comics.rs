//! End-to-end `xdis run comics-avif` on this machine (plan.md §6 step 2), with stand-ins for avifenc
//! and avifdec so the tests run anywhere and fast. The fake encoder writes `AVIF:` (or
//! `$XDIS_FAKE_PREFIX`) and the page's bytes, optionally padded (`XDIS_FAKE_PAD`) or after a pause
//! (`XDIS_FAKE_SLEEP`), and fails on pages containing `BADPAGE` while `XDIS_FAKE_FAIL` is set. Its
//! `--version` is `$XDIS_FAKE_VERSION`, or the contents of `$XDIS_FAKE_VERSION_FILE`. Calibration
//! encodes are neither slowed nor logged.

use std::io::{BufRead, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const FAKE_AVIFENC: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then
  if [ -n "$XDIS_FAKE_VERSION_FILE" ] && [ -f "$XDIS_FAKE_VERSION_FILE" ]; then cat "$XDIS_FAKE_VERSION_FILE"
  else echo "Version: ${XDIS_FAKE_VERSION:-1.0.0} (aom [enc/dec]:v3.0.0)"; fi
  exit 0
fi
for a; do in="$out"; out="$a"; done
case "$in" in *xdis-calibration*) calibration=1 ;; *) calibration= ;; esac
if [ -z "$calibration" ] && [ -n "$XDIS_FAKE_SLEEP" ]; then sleep "$XDIS_FAKE_SLEEP"; fi
if [ -z "$calibration" ] && [ -n "$XDIS_FAKE_LOG" ]; then echo "$in" >> "$XDIS_FAKE_LOG"; fi
if [ -n "$XDIS_FAKE_FAIL" ] && grep -q BADPAGE "$in"; then echo "broken page" >&2; exit 1; fi
{ printf '%s' "${XDIS_FAKE_PREFIX:-AVIF:}"; cat "$in"; if [ -n "$XDIS_FAKE_PAD" ]; then head -c "$XDIS_FAKE_PAD" /dev/zero; fi; } > "$out"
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
            env.path().join("xdis.toml"),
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
    fn xdis(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        self.command(args, vars).output().unwrap()
    }
    /// Starts xdis in the background with stderr captured.
    fn start(&self, args: &[&str], vars: &[(&str, &str)]) -> std::process::Child {
        self.command(args, vars)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }
    fn command(&self, args: &[&str], vars: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xdis"));
        cmd.args(args)
            .current_dir(self.path())
            .env("XDIS_CONFIG", self.path().join("xdis.toml"))
            .env("XDIS_DB", self.path().join("state/xdis.db"))
            .env("XDIS_TOOL_AVIFENC", self.path().join("avifenc"))
            .env("XDIS_TOOL_AVIFDEC", self.path().join("avifdec"))
            .env("XDIS_TOOL_MAGICK", "/nonexistent/magick")
            .env_remove("XDIS_FAKE_FAIL")
            .env_remove("XDIS_FAKE_PAD");
        for (k, v) in vars {
            cmd.env(k, v);
        }
        cmd
    }
    /// Processes started for this test (the coordinator, workers, fake encoders and their
    /// `sleep`s), found by the test directory in their command line or environment.
    fn processes(&self) -> Vec<u32> {
        let needle = self.path().as_os_str().as_encoded_bytes().to_vec();
        let me = std::process::id();
        std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| *pid != me)
            .filter(|pid| {
                ["cmdline", "environ"].iter().any(|f| {
                    std::fs::read(format!("/proc/{pid}/{f}"))
                        .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_slice()))
                })
            })
            .filter(|pid| {
                // Zombies awaiting their parent's wait() are gone in every way that matters.
                std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|st| {
                    st.rsplit(')')
                        .next()
                        .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
                })
            })
            .collect()
    }
    /// Waits up to `secs` for every process of this test to exit, returning the survivors.
    fn wait_for_no_processes(&self, secs: u64) -> Vec<u32> {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        loop {
            let left = self.processes();
            if left.is_empty() || std::time::Instant::now() > until {
                return left;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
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

/// A page with a minimal JPEG header (8x8, three components) around `body`, so it passes the
/// header checks at planning; the fake encoder copies it whole.
fn jpg(body: &[u8]) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xC0, 0, 17, 8, 0, 8, 0, 8, 3];
    for c in 1..=3 {
        out.extend([c, 0x11, 0]);
    }
    out.extend([0xFF, 0xDA, 0, 2]);
    out.extend(body);
    out.extend([0xFF, 0xD9]);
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
        .map(|i| jpg(format!("jpeg page {i}").as_bytes()))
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
    std::fs::read_dir(env.lib().join(".xdis/runs")).map_or(0, |d| d.count())
}

fn leftovers(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(".xdis-part-") {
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
fn staging_on_another_disk_keeps_the_pages_out_of_the_library() {
    let env = Env::new();
    let staging = env.path().join("fast disk");
    std::fs::write(
        env.path().join("xdis.toml"),
        format!(
            "[coordinator]\nstaging = \"{}\"\n\n[[worker]]\nname = \"local\"\nkind = \"local\"\nslots = 3\n",
            staging.display()
        ),
    )
    .unwrap();
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 5);
    }
    let log = env.path().join("encodes.log");
    let out = env.xdis(
        &[
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
        ],
        &[("XDIS_FAKE_LOG", log.to_str().unwrap())],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_all_converted(&env, 3, 5);
    // Every page was encoded from the staging disk.
    let inputs = std::fs::read_to_string(&log).unwrap();
    assert_eq!(inputs.lines().count(), 3 * 6, "{inputs}");
    assert!(
        inputs.lines().all(|l| l.starts_with(staging.to_str().unwrap())),
        "{inputs}"
    );
    // A finished run leaves nothing there.
    let left: Vec<_> = std::fs::read_dir(&staging)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert!(left.is_empty(), "{left:?}");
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

    let out = env.xdis(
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
    assert_eq!(
        converted[1].1,
        [b"AVIF:".as_slice(), &jpg(b"jpeg page 0")].concat()
    );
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
    let again = env.xdis(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    assert!(stderr(&again).contains("Started run"), "{}", stderr(&again));
    assert!(
        stderr(&again).contains("0 converted, 3 skipped"),
        "{}",
        stderr(&again)
    );
}

#[test]
fn a_failed_page_keeps_the_original_and_is_not_encoded_again() {
    let env = Env::new();
    let path = env.lib().join("Bad.cbz");
    write_zip(
        &path,
        &[
            ("001.jpg", &jpg(b"good")[..], CompressionMethod::Stored),
            ("002.jpg", &jpg(b"BADPAGE")[..], CompressionMethod::Stored),
            ("003.jpg", &jpg(b"good too")[..], CompressionMethod::Stored),
        ],
    );
    book(&env.lib().join("Good.cbz"), 3);
    let original = std::fs::read(&path).unwrap();

    let out = env.xdis(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDIS_FAKE_FAIL", "1")],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("FAILED Bad.cbz: Page 2 002.jpg: ") && err.contains("avifenc exited exit status: 1"),
        "{err}"
    );
    assert!(err.contains("1 converted") && err.contains("1 FAILED"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), original, "the original is kept");
    let run_dir = std::fs::read_dir(env.lib().join(".xdis/runs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let log = std::fs::read_to_string(run_dir.join("errors.log")).unwrap();
    assert!(log.contains("Bad.cbz\nPage 2 002.jpg: "), "{log}");
    assert!(log.contains("broken page"), "{log}");
    assert!(leftovers(&env.lib()).is_empty());

    // The failure is recorded with the file's hash, for processing later.
    let xxh3 = xdis_zip::hash_file(&path).unwrap().1;
    let listed = stdout(&env.xdis(&["failures", "--tsv"], &[]));
    let fields: Vec<&str> = listed.trim_end().split('\t').collect();
    assert_eq!(fields[0], "comics-avif", "{listed}");
    assert_eq!(fields[1], xxh3, "{listed}");
    assert_eq!(fields[2], original.len().to_string(), "{listed}");
    assert!(fields[6].ends_with("library/Bad.cbz"), "{listed}");
    assert!(fields[7].starts_with("Page 2 002.jpg: "), "{listed}");
    assert_eq!(listed.lines().count(), 1, "{listed}");

    // A rerun resumes the run and leaves the failed archive alone: nothing is encoded.
    let log_path = env.path().join("encodes.log");
    let log_s = log_path.to_str().unwrap();
    let again = env.xdis(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDIS_FAKE_LOG", log_s)],
    );
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    let err = stderr(&again);
    assert!(err.contains("Resuming run"), "{err}");
    assert!(err.contains("1 files failed before and are left alone"), "{err}");
    assert!(err.contains("2 finished earlier"), "{err}");
    assert_eq!(encodes(&log_path), 0, "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), original);

    // A new run (--fresh) leaves it alone too: the failure record outlives runs.
    let fresh = env.xdis(
        &["run", "comics-avif", "library", "--in-place", "--fresh"],
        &[("XDIS_FAKE_LOG", log_s)],
    );
    let err = stderr(&fresh);
    assert!(err.contains("1 failed before (not retried)"), "{err}");
    assert_eq!(encodes(&log_path), 0, "{err}");

    // --retry-failures encodes it again; once it converts, the record forgets it.
    let retry = env.xdis(
        &["run", "comics-avif", "library", "--in-place", "--retry-failures"],
        &[],
    );
    assert_eq!(retry.status.code(), Some(0), "{}", stderr(&retry));
    let err = stderr(&retry);
    assert!(
        err.contains("converted Bad.cbz") && !err.contains("converted Good.cbz"),
        "{err}"
    );
    let names: Vec<String> = members(&path).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["001.avif", "002.avif", "003.avif"]);
    let listed = stdout(&env.xdis(&["failures"], &[]));
    assert_eq!(listed.trim(), "No failures recorded.", "{listed}");
}

#[test]
fn output_mode_writes_cbz_files_and_never_overwrites() {
    let env = Env::new();
    book(&env.lib().join("x/Vol 1.zip"), 2);
    book(&env.lib().join("x/Vol 2.cbz"), 2);
    let before = std::fs::read(env.lib().join("x/Vol 1.zip")).unwrap();
    std::fs::create_dir_all(env.path().join("out/x")).unwrap();
    std::fs::write(env.path().join("out/x/Vol 2.cbz"), b"already here").unwrap();

    let out = env.xdis(&["run", "comics-avif", "library", "--output", "out"], &[]);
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
    let out = env.xdis(&["run", "comics-avif", "library", "--output", "out"], &[]);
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
    let out = env.xdis(
        &["run", "comics-avif", "library", "--in-place", "--smaller-only"],
        &[("XDIS_FAKE_PAD", "50000")],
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
    let out = env.xdis(&["run", "comics-avif", "library/One.cbz", "--in-place"], &[]);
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
    std::fs::create_dir_all(env.lib().join(".xdis")).unwrap();
    let lock = std::fs::File::create(env.lib().join(".xdis/lock")).unwrap();
    lock.lock().unwrap();
    let out = env.xdis(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("another xdis run"), "{}", stderr(&out));
}

#[test]
fn a_killed_run_resumes_where_it_stopped() {
    let env = Env::new();
    for i in 0..4 {
        book(&env.lib().join(format!("Book {i}.cbz")), 6);
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_xdis"))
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
        .env("XDIS_CONFIG", env.path().join("xdis.toml"))
        .env("XDIS_DB", env.path().join("state/xdis.db"))
        .env("XDIS_TOOL_AVIFENC", env.path().join("avifenc"))
        .env("XDIS_TOOL_AVIFDEC", env.path().join("avifdec"))
        .env("XDIS_TOOL_MAGICK", "/nonexistent/magick")
        .env("XDIS_FAKE_SLEEP", "0.1")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until some chunks are done, but not all.
    let started = std::time::Instant::now();
    let done_dirs = || -> usize {
        let Ok(runs) = std::fs::read_dir(env.lib().join(".xdis/runs")) else {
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

    let out = env.xdis(&["run", "comics-avif", "library", "--in-place"], &[]);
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

fn signal(child: &std::process::Child, times: usize, gap_ms: u64) {
    for i in 0..times {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(gap_ms));
        }
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(child.id() as i32),
            nix::sys::signal::Signal::SIGINT,
        )
        .unwrap();
    }
}

fn finish(child: std::process::Child) -> (Option<i32>, String, std::time::Duration) {
    let started = std::time::Instant::now();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        started.elapsed(),
    )
}

fn encodes(log: &Path) -> usize {
    std::fs::read_to_string(log).map_or(0, |s| s.lines().count())
}

/// Every book is fully converted, and nothing of the run is left behind.
fn assert_all_converted(env: &Env, books: usize, pages: usize) {
    for i in 0..books {
        let names: Vec<String> = members(&env.lib().join(format!("Book {i}.cbz")))
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            names.iter().filter(|n| n.ends_with(".avif")).count(),
            pages + 1,
            "Book {i}: {names:?}"
        );
    }
    assert_eq!(run_dir_count(env), 0);
    assert!(leftovers(&env.lib()).is_empty());
}

const SLOW: [(&str, &str); 1] = [("XDIS_FAKE_SLEEP", "0.2")];

#[test]
fn one_ctrl_c_drains_and_a_rerun_finishes() {
    let env = Env::new();
    for i in 0..6 {
        book(&env.lib().join(format!("Book {i}.cbz")), 6);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let child = env.start(&args, &[SLOW[0], ("XDIS_FAKE_LOG", log_s)]);
    while encodes(&log) < 4 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    signal(&child, 1, 0);
    let (code, err, took) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    assert!(
        err.contains("Draining: ") && err.contains("Interrupted. Rerun"),
        "{err}"
    );
    assert!(took < std::time::Duration::from_secs(5), "drain took {took:?}");
    assert!(
        env.wait_for_no_processes(3).is_empty(),
        "processes left after a drain"
    );
    let drained = encodes(&log);
    assert!(drained < 6 * 7, "the drain stopped early: {drained} pages");

    let out = env.xdis(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDIS_FAKE_LOG", log_s)],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stderr(&out).contains("Resuming run"), "{}", stderr(&out));
    assert_all_converted(&env, 6, 6);
    // Chunks finished during the drain are kept: nothing is encoded twice.
    assert_eq!(encodes(&log), 6 * 7);
}

#[test]
fn two_ctrl_c_abort_quickly_and_three_exit_at_once() {
    for times in [2, 3] {
        let env = Env::new();
        for i in 0..4 {
            book(&env.lib().join(format!("Book {i}.cbz")), 6);
        }
        let log = env.path().join("encodes.log");
        let log_s = log.to_str().unwrap();
        let child = env.start(
            &[
                "run",
                "comics-avif",
                "library",
                "--in-place",
                "--chunk-pages",
                "3",
            ],
            &[("XDIS_FAKE_SLEEP", "2"), ("XDIS_FAKE_LOG", log_s)],
        );
        // Wait for the first pages to be under way.
        let started = std::time::Instant::now();
        while env.processes().len() < 4 && started.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        signal(&child, times, 100);
        let (code, err, took) = finish(child);
        assert_eq!(code, Some(130), "{times} Ctrl-C: {err}");
        assert!(
            took < std::time::Duration::from_secs(6),
            "{times} Ctrl-C took {took:?}: {err}"
        );
        let left = env.wait_for_no_processes(5);
        assert!(left.is_empty(), "{times} Ctrl-C left processes {left:?}");

        let out = env.xdis(&["run", "comics-avif", "library", "--in-place"], &[]);
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        assert_all_converted(&env, 4, 6);
    }
}

#[test]
fn a_killed_coordinator_leaves_no_encoders() {
    let env = Env::new();
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    let mut child = env.start(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDIS_FAKE_SLEEP", "30")],
    );
    let started = std::time::Instant::now();
    while env.processes().len() < 4 && started.elapsed() < std::time::Duration::from_secs(10) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(env.processes().len() >= 4, "encoders never started");
    child.kill().unwrap();
    child.wait().unwrap();
    let left = env.wait_for_no_processes(5);
    assert!(left.is_empty(), "left behind after SIGKILL: {left:?}");
}

/// E7.3, scaled down: 1, 2 or 3 Ctrl-C at random moments, then a rerun.
#[test]
fn random_interrupts_always_resume() {
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for trial in 0..8 {
        let env = Env::new();
        for i in 0..3 {
            book(&env.lib().join(format!("Book {i}.cbz")), 5);
        }
        let log = env.path().join("encodes.log");
        let log_s = log.to_str().unwrap();
        let child = env.start(
            &[
                "run",
                "comics-avif",
                "library",
                "--in-place",
                "--chunk-pages",
                "2",
            ],
            &[("XDIS_FAKE_SLEEP", "0.05"), ("XDIS_FAKE_LOG", log_s)],
        );
        // xdis handles signals from the moment it holds the run lock; earlier, a Ctrl-C kills it
        // outright, before it has done anything.
        while !env.lib().join(".xdis/lock").exists() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(50 + next(600)));
        let times = 1 + next(3) as usize;
        signal(&child, times, next(200));
        let (code, err, _) = finish(child);
        assert!(
            matches!(code, Some(0) | Some(130)),
            "trial {trial} ({times} Ctrl-C): {err}"
        );
        assert!(
            env.wait_for_no_processes(5).is_empty(),
            "trial {trial}: processes left"
        );
        let out = env.xdis(
            &["run", "comics-avif", "library", "--in-place"],
            &[("XDIS_FAKE_LOG", log_s)],
        );
        assert_eq!(out.status.code(), Some(0), "trial {trial}: {}", stderr(&out));
        assert_all_converted(&env, 3, 5);
        // At most the chunks in flight at the interrupt are encoded again: 3 slots × 2 pages.
        assert!(
            encodes(&log) <= 3 * 6 + 3 * 2,
            "trial {trial}: {} encodes",
            encodes(&log)
        );
    }
}

/// E6.3: a crash after each step of the commit (E6.1) is resolved by the next run, in place and
/// into an output folder: the archive ends up converted exactly once, and nothing is left over.
#[test]
fn a_crash_at_any_commit_step_is_recovered() {
    for output in [false, true] {
        for step in 1..=6 {
            let env = Env::new();
            book(&env.lib().join("Book 0.cbz"), 3);
            let original = std::fs::read(env.lib().join("Book 0.cbz")).unwrap();
            let mode: &[&str] = if output {
                &["--output", "out"]
            } else {
                &["--in-place"]
            };
            let args: Vec<&str> = ["run", "comics-avif", "library"]
                .iter()
                .chain(mode)
                .copied()
                .collect();
            let step_s = step.to_string();
            let crashed = env.xdis(&args, &[("XDIS_TEST_CRASH_AFTER_COMMIT_STEP", &step_s)]);
            assert_eq!(
                crashed.status.code(),
                None,
                "step {step}: the crash hook did not fire: {}",
                stderr(&crashed)
            );
            env.wait_for_no_processes(5);

            let out = env.xdis(&args, &[]);
            let what = format!("output={output} step {step}");
            assert_eq!(out.status.code(), Some(0), "{what}: {}", stderr(&out));
            assert!(
                stderr(&out).contains("1 converted") || stderr(&out).contains("1 finished earlier"),
                "{what}: {}",
                stderr(&out)
            );
            let result = if output {
                env.path().join("out/Book 0.cbz")
            } else {
                env.lib().join("Book 0.cbz")
            };
            let names: Vec<String> = members(&result).into_iter().map(|(n, _)| n).collect();
            assert_eq!(
                names,
                [
                    "ch/",
                    "ch/001.avif",
                    "ch/002.avif",
                    "ch/003.avif",
                    "ComicInfo.xml",
                    "cover.avif"
                ],
                "{what}"
            );
            if output {
                assert_eq!(
                    std::fs::read(env.lib().join("Book 0.cbz")).unwrap(),
                    original,
                    "{what}"
                );
                assert!(leftovers(&env.path().join("out")).is_empty(), "{what}");
            }
            assert!(leftovers(&env.lib()).is_empty(), "{what}");
            assert_eq!(run_dir_count(&env), 0, "{what}");
        }
    }
}

#[test]
fn a_source_changed_during_a_commit_is_left_alone() {
    let env = Env::new();
    let path = env.lib().join("Book 0.cbz");
    book(&path, 2);
    let crashed = env.xdis(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDIS_TEST_CRASH_AFTER_COMMIT_STEP", "2")],
    );
    assert_eq!(crashed.status.code(), None);
    // Someone replaces the archive before the next run.
    book(&path, 4);
    let replaced = std::fs::read(&path).unwrap();
    let out = env.xdis(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("source changed during commit"),
        "{}",
        stderr(&out)
    );
    assert_eq!(std::fs::read(&path).unwrap(), replaced);
    assert!(leftovers(&env.lib()).is_empty());
    // The failed unit is retried on the next run, from the new source.
    let again = env.xdis(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    let avifs = members(&path)
        .into_iter()
        .filter(|(n, _)| n.ends_with(".avif"))
        .count();
    assert_eq!(avifs, 5);
}

/// E1.3: a finished chunk whose files were damaged in staging is encoded again, not packed.
#[test]
fn a_damaged_done_chunk_is_encoded_again() {
    let env = Env::new();
    for i in 0..3 {
        // Seven chunks each: the drain below finishes at most five, so Book 0 stays open with
        // done chunks in staging, however the threads are scheduled.
        book(&env.lib().join(format!("Book {i}.cbz")), 14);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let child = env.start(&args, &[SLOW[0], ("XDIS_FAKE_LOG", log_s)]);
    while encodes(&log) < 4 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    signal(&child, 1, 0);
    let (code, err, _) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    // Damage one page of every done chunk still in staging.
    let mut damaged = 0;
    for run in std::fs::read_dir(env.lib().join(".xdis/runs")).unwrap().flatten() {
        for unit in std::fs::read_dir(run.path().join("units")).unwrap().flatten() {
            for done in std::fs::read_dir(unit.path().join("done"))
                .into_iter()
                .flatten()
                .flatten()
            {
                let avif = std::fs::read_dir(done.path())
                    .unwrap()
                    .flatten()
                    .find(|f| f.file_name().to_string_lossy().ends_with(".avif"))
                    .unwrap();
                std::fs::write(avif.path(), b"bit rot").unwrap();
                damaged += 1;
            }
        }
    }
    assert!(damaged > 0, "the drain left no finished chunk to damage");
    let before = encodes(&log);
    let out = env.xdis(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDIS_FAKE_LOG", log_s)],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_all_converted(&env, 3, 14);
    for i in 0..3 {
        for (name, data) in members(&env.lib().join(format!("Book {i}.cbz"))) {
            assert_ne!(data, b"bit rot", "{name} was packed from a damaged chunk");
        }
    }
    assert!(
        encodes(&log) >= before + 2 * damaged.min(1),
        "damaged chunks were not encoded again"
    );
}

// ---------------------------------------------------------------------------------------------
// ssh workers (plan.md §6 step 5), with a stand-in for ssh that runs the "remote" side on this
// machine, so the real xs-rs, the deploy and the worker channel are all exercised. Skipped (with a
// note) where `~/.local/bin/xs-rs` is missing; set `XDIS_TEST_XS_RS` to use another build.

const FAKE_SSH: &str = r#"#!/bin/sh
while [ $# -gt 0 ]; do
  case "$1" in
    -F|-o|-O|-p|-l|-i|-c|-S|-E|-b|-J|-L|-R|-D|-W|-w|-m|-e) shift 2 ;;
    --) shift; break ;;
    -*) shift ;;
    *) break ;;
  esac
done
[ $# -gt 0 ] && shift
[ $# -eq 0 ] && exit 0
exec sh -c "$*"
"#;

fn xs_rs() -> Option<PathBuf> {
    let path = std::env::var_os("XDIS_TEST_XS_RS")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/bin/xs-rs")))?;
    path.is_file().then_some(path)
}

/// An environment with a local worker (1 slot) and an ssh worker `far` (2 slots) whose scratch is
/// `<env>/remote`. `None` when there is no xs-rs to test with.
fn remote_env() -> Option<Env> {
    let Some(xs) = xs_rs() else {
        eprintln!("skipped: no xs-rs");
        return None;
    };
    let env = Env::new();
    script(&env.path().join("fakessh"), FAKE_SSH);
    std::fs::write(
        env.path().join("xdis.toml"),
        format!(
            "[coordinator]\nxs_rs_path = \"{xs}\"\n\n\
             [[worker]]\nname = \"local\"\nkind = \"local\"\nslots = 1\n\n\
             [[worker]]\nname = \"far\"\nkind = \"ssh\"\nhost = \"fakehost\"\nslots = 2\n\
             scratch = \"{remote}\"\nxs_rs_path = \"{xs}\"\n",
            xs = xs.display(),
            remote = env.path().join("remote").display()
        ),
    )
    .unwrap();
    Some(env)
}

/// Like [`remote_env`], with these variables set for everything on the "remote" side.
fn remote_env_exporting(vars: &[(&str, &str)]) -> Option<Env> {
    let env = remote_env()?;
    let exports: String = vars.iter().map(|(k, v)| format!("export {k}='{v}'\n")).collect();
    script(
        &env.path().join("fakessh"),
        &FAKE_SSH.replace("exec sh -c", &format!("{exports}exec sh -c")),
    );
    Some(env)
}

fn ssh_vars(env: &Env) -> (&'static str, String) {
    ("XDIS_SSH", env.path().join("fakessh").display().to_string())
}

/// Encodes the ssh worker ran: their inputs are in its scratch.
fn remote_encodes(env: &Env, log: &Path) -> usize {
    let remote = env.path().join("remote").display().to_string();
    std::fs::read_to_string(log).map_or(0, |s| s.lines().filter(|l| l.starts_with(&remote)).count())
}

/// Files left in the ssh worker's scratch, other than its xdis builds and run locks.
fn remote_leftovers(env: &Env) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![env.path().join("remote")];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = e.path();
            if e.file_type().unwrap().is_dir() {
                if e.file_name() != "bin" {
                    dirs.push(path);
                }
            } else if e.file_name() != "worker.lock" {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn an_ssh_worker_converts_alone_and_alongside_the_local_one() {
    let Some(env) = remote_env() else { return };
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 5);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let (k, v) = ssh_vars(&env);
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];

    // Only the ssh worker: xdis is installed in its scratch, and every page is encoded there.
    let mut only_far = args.to_vec();
    only_far.extend(["--worker", "far"]);
    let out = env.xdis(&only_far, &[(k, &v), ("XDIS_FAKE_LOG", log_s)]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("Installed xdis on worker far: "), "{err}");
    assert!(err.contains("Worker far connected: 2 slots."), "{err}");
    assert_all_converted(&env, 3, 5);
    assert_eq!(encodes(&log), 3 * 6);
    assert_eq!(
        remote_encodes(&env, &log),
        3 * 6,
        "every page was encoded remotely"
    );
    assert!(remote_leftovers(&env).is_empty(), "{:?}", remote_leftovers(&env));
    let installed: Vec<_> = std::fs::read_dir(env.path().join("remote/bin"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(installed.len(), 1, "{installed:?}");
    assert!(installed[0].starts_with("xdis-"), "{installed:?}");

    // Both workers, slowly enough that both get work. xdis is already there.
    for i in 3..8 {
        book(&env.lib().join(format!("Book {i}.cbz")), 5);
    }
    std::fs::remove_file(&log).unwrap();
    let out = env.xdis(&args, &[(k, &v), ("XDIS_FAKE_LOG", log_s), SLOW[0]]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!err.contains("Installed xdis"), "{err}");
    assert_all_converted(&env, 8, 5);
    assert_eq!(encodes(&log), 5 * 6);
    let remote = remote_encodes(&env, &log);
    assert!(
        remote > 0 && remote < 5 * 6,
        "{remote} of 30 pages were encoded remotely"
    );
    assert!(remote_leftovers(&env).is_empty(), "{:?}", remote_leftovers(&env));
}

#[test]
fn an_unreachable_ssh_worker_does_not_hold_up_the_run() {
    let Some(env) = remote_env() else { return };
    script(
        &env.path().join("fakessh"),
        "#!/bin/sh\necho 'ssh: connect to host fakehost port 22: Connection refused' >&2\nexit 255\n",
    );
    for i in 0..2 {
        book(&env.lib().join(format!("Book {i}.cbz")), 3);
    }
    let (k, v) = ssh_vars(&env);
    let started = std::time::Instant::now();
    let out = env.xdis(&["run", "comics-avif", "library", "--in-place"], &[(k, &v)]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(
        err.contains("Worker far unavailable: ") && err.contains("Connection refused"),
        "{err}"
    );
    assert!(err.contains("trying again in 5 s"), "{err}");
    assert_all_converted(&env, 2, 3);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

/// The processes of the ssh worker `far`: with the stand-in for ssh, the worker itself.
fn remote_workers(env: &Env) -> Vec<u32> {
    let needle = format!("--scratch\0{}", env.path().join("remote").display());
    env.processes()
        .into_iter()
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
        })
        .collect()
}

#[test]
fn a_lost_ssh_worker_is_reconnected_and_the_run_completes() {
    let Some(env) = remote_env() else { return };
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 6);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let (k, v) = ssh_vars(&env);
    let child = env.start(
        &[
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
            "--worker",
            "far",
        ],
        &[(k, &v), ("XDIS_FAKE_LOG", log_s), SLOW[0]],
    );
    while encodes(&log) < 3 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // The link drops: the worker's channel closes mid-task.
    let workers = remote_workers(&env);
    assert_eq!(workers.len(), 1, "{workers:?}");
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(workers[0] as i32),
        nix::sys::signal::Signal::SIGKILL,
    )
    .unwrap();
    let (code, err, _) = finish(child);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("Worker far lost ("), "{err}");
    assert!(err.contains("trying again in 5 s"), "{err}");
    assert_eq!(err.matches("Worker far connected").count(), 2, "{err}");
    assert_all_converted(&env, 3, 6);
    assert!(env.wait_for_no_processes(5).is_empty(), "processes left");
    assert!(remote_leftovers(&env).is_empty(), "{:?}", remote_leftovers(&env));
}

#[test]
fn ctrl_c_with_an_ssh_worker_drains_or_aborts_cleanly() {
    for times in [1, 2] {
        let Some(env) = remote_env() else { return };
        for i in 0..4 {
            book(&env.lib().join(format!("Book {i}.cbz")), 6);
        }
        let log = env.path().join("encodes.log");
        let log_s = log.to_str().unwrap();
        let (k, v) = ssh_vars(&env);
        let args = [
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
        ];
        let child = env.start(&args, &[(k, &v), ("XDIS_FAKE_LOG", log_s), SLOW[0]]);
        while remote_encodes(&env, &log) < 2 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        signal(&child, times, 300);
        let (code, err, took) = finish(child);
        assert_eq!(code, Some(130), "{err}");
        assert!(
            took < std::time::Duration::from_secs(8),
            "{times} Ctrl-C took {took:?}"
        );
        let left = env.wait_for_no_processes(5);
        assert!(left.is_empty(), "processes left after {times} Ctrl-C: {left:?}");

        let out = env.xdis(&args, &[(k, &v), ("XDIS_FAKE_LOG", log_s)]);
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        assert_all_converted(&env, 4, 6);
        if times == 1 {
            // A drain keeps every finished chunk, pulled from the ssh worker too.
            assert_eq!(encodes(&log), 4 * 7, "{err}");
        }
        assert!(remote_leftovers(&env).is_empty(), "{:?}", remote_leftovers(&env));
    }
}

// ---------------------------------------------------------------------------------------------
// Mismatch detection (plan.md E8)

/// The fingerprint ID xdis suggests for `--accept-mismatch`.
fn accept_hint(err: &str) -> String {
    let at = err.find("--accept-mismatch ").expect("an --accept-mismatch hint") + "--accept-mismatch ".len();
    err[at..].chars().take_while(|c| c.is_ascii_hexdigit()).collect()
}

/// Runs xdis as if at a terminal (`XDIS_TEST_ASSUME_TTY`), typing `input`.
fn xdis_typing(env: &Env, args: &[&str], vars: &[(&str, &str)], input: &str) -> Output {
    let mut child = env
        .command(args, vars)
        .env("XDIS_TEST_ASSUME_TTY", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn a_differing_worker_is_excluded_without_a_terminal_and_accepted_by_id() {
    let Some(env) = remote_env_exporting(&[("XDIS_FAKE_VERSION", "2.0.0")]) else {
        return;
    };
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let (k, v) = ssh_vars(&env);
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let out = env.xdis(&args, &[(k, &v), ("XDIS_FAKE_LOG", log_s), SLOW[0]]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("Baseline fingerprint: "), "{err}");
    assert!(err.contains("Worker far is excluded: its fingerprint "), "{err}");
    assert!(
        err.contains("tool.avifenc.version") && err.contains("2.0.0"),
        "{err}"
    );
    assert_all_converted(&env, 3, 4);
    assert_eq!(remote_encodes(&env, &log), 0, "the excluded worker encoded pages");
    let id = accept_hint(&err);
    assert_eq!(id.len(), 16, "{err}");

    // The same fingerprint, accepted by ID: no question, and the worker is used.
    for i in 3..8 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    let out = env.xdis(
        &[&args[..], &["--accept-mismatch", &id]].concat(),
        &[(k, &v), ("XDIS_FAKE_LOG", log_s), SLOW[0]],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(
        err.contains(&format!("fingerprint {id} is accepted (--accept-mismatch)")),
        "{err}"
    );
    assert_all_converted(&env, 8, 4);
    assert!(remote_encodes(&env, &log) > 0, "{err}");
}

#[test]
fn a_worker_without_an_encoder_cannot_be_used() {
    let Some(env) = remote_env_exporting(&[("XDIS_TOOL_AVIFENC", "/nonexistent/avifenc")]) else {
        return;
    };
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    let (k, v) = ssh_vars(&env);
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let out = env.xdis(&args, &[(k, &v), SLOW[0]]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("Worker far cannot be used: "), "{err}");
    assert!(err.contains("tool.avifenc") && err.contains("blocking"), "{err}");
    assert_all_converted(&env, 3, 4);
}

#[test]
fn an_accepted_worker_is_remembered_for_the_run() {
    let Some(env) = remote_env_exporting(&[("XDIS_FAKE_VERSION", "2.0.0")]) else {
        return;
    };
    for i in 0..4 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    // A broken book keeps the run active, so the rerun resumes it.
    write_zip(
        &env.lib().join("Broken.cbz"),
        &[("001.jpg", &jpg(b"BADPAGE")[..], CompressionMethod::Stored)],
    );
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let (k, v) = ssh_vars(&env);
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let vars = [
        (k, v.as_str()),
        ("XDIS_FAKE_LOG", log_s),
        ("XDIS_FAKE_FAIL", "1"),
        SLOW[0],
    ];
    let out = xdis_typing(&env, &args, &vars, "a\n");
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("[a] accept for this run"), "{err}");
    assert!(err.contains("Worker far accepted for this run."), "{err}");
    assert!(remote_encodes(&env, &log) > 0, "{err}");

    // Resumed: the decision stands, so nothing is asked (stdin is empty).
    let out = xdis_typing(&env, &args, &vars, "");
    let err = stderr(&out);
    assert!(err.contains("Resuming run"), "{err}");
    assert!(!err.contains("[a] accept"), "{err}");
    assert!(!err.contains("excluded"), "{err}");
}

#[test]
fn a_worker_can_become_the_baseline() {
    let Some(env) = remote_env_exporting(&[("XDIS_FAKE_VERSION", "2.0.0")]) else {
        return;
    };
    for i in 0..4 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let (k, v) = ssh_vars(&env);
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    // `b` for far; then the local worker differs from the new baseline: `a`.
    let out = xdis_typing(
        &env,
        &args,
        &[(k, &v), ("XDIS_FAKE_LOG", log_s), SLOW[0]],
        "b\na\n",
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("Worker far is the new baseline"), "{err}");
    assert!(err.contains("Worker local differs from the baseline"), "{err}");
    assert!(err.contains("Worker local accepted for this run."), "{err}");
    assert_all_converted(&env, 4, 4);
}

/// E8.6: a worker whose calibration output differs needs `yes`; archives that end up with chunks
/// from both are kept mixed (`k`) or have the differing chunks encoded again on the baseline (`r`).
#[test]
fn archives_with_mixed_calibration_output_are_kept_or_reencoded() {
    for answer in ["r", "k"] {
        let Some(env) = remote_env_exporting(&[("XDIS_FAKE_PREFIX", "AVIF2:")]) else {
            return;
        };
        for i in 0..6 {
            book(&env.lib().join(format!("Book {i}.cbz")), 6);
        }
        let (k, v) = ssh_vars(&env);
        let args = [
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
        ];
        let out = xdis_typing(&env, &args, &[(k, &v), SLOW[0]], &format!("a\nyes\n{answer}\n"));
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(0), "{err}");
        assert!(err.contains("Its calibration output differs"), "{err}");
        assert!(err.contains("Type yes to confirm"), "{err}");
        assert!(err.contains("An archive mixes chunks"), "{err}");
        assert_all_converted(&env, 6, 6);
        let pages: Vec<Vec<u8>> = (0..6)
            .flat_map(|i| members(&env.lib().join(format!("Book {i}.cbz"))))
            .filter(|(n, _)| n.ends_with(".avif"))
            .map(|(_, d)| d)
            .collect();
        let from_far = pages.iter().filter(|d| d.starts_with(b"AVIF2:")).count();
        if answer == "r" {
            assert!(err.contains("again on the baseline"), "{err}");
            // Only whole archives that far encoded alone may keep its output.
            for i in 0..6 {
                let book: Vec<Vec<u8>> = members(&env.lib().join(format!("Book {i}.cbz")))
                    .into_iter()
                    .filter(|(n, _)| n.ends_with(".avif"))
                    .map(|(_, d)| d)
                    .collect();
                let far = book.iter().filter(|d| d.starts_with(b"AVIF2:")).count();
                assert!(far == 0 || far == book.len(), "Book {i} is mixed: {err}");
            }
        } else {
            assert!(from_far > 0, "{err}");
        }
    }
}

/// E8.5 and E8.4: an upgrade in the middle of a run is noticed; without a terminal the worker is
/// excluded, and with no worker left xdis exits 3. Accepting the new fingerprint finishes the run.
#[test]
fn a_fingerprint_change_mid_run_is_noticed() {
    let env = Env::new();
    for i in 0..4 {
        book(&env.lib().join(format!("Book {i}.cbz")), 6);
    }
    let version = env.path().join("version");
    std::fs::write(&version, "Version: 1.0.0\n").unwrap();
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let vars = [
        ("XDIS_FAKE_VERSION_FILE", version.to_str().unwrap()),
        ("XDIS_FINGERPRINT_INTERVAL", "0.2"),
        ("XDIS_FAKE_LOG", log_s),
        SLOW[0],
    ];
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let child = env.start(&args, &vars);
    while encodes(&log) < 3 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::fs::write(&version, "Version: 1.0.1\n").unwrap();
    let (code, err, _) = finish(child);
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("Worker local's fingerprint changed to "), "{err}");
    assert!(err.contains("Worker local is excluded"), "{err}");
    assert!(err.contains("no worker is left"), "{err}");
    assert!(env.wait_for_no_processes(5).is_empty(), "processes left");

    let id = accept_hint(&err);
    let out = env.xdis(&[&args[..], &["--accept-mismatch", &id]].concat(), &vars);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_all_converted(&env, 4, 6);
}

// ---------------------------------------------------------------------------------------------
// Display, logs and commands (plan.md E10)

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// The run ID from "Started run …." or "Resuming run …".
fn run_id(err: &str) -> String {
    let at = err
        .find("Started run ")
        .map(|i| i + "Started run ".len())
        .or_else(|| err.find("Resuming run ").map(|i| i + "Resuming run ".len()))
        .expect("a run line");
    err[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect()
}

#[test]
fn a_pipe_gets_summary_lines_and_the_run_log_keeps_everything() {
    let env = Env::new();
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    let out = env.xdis(
        &[
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
            "-v",
        ],
        &[("XDIS_STATUS_INTERVAL", "0.05"), SLOW[0]],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("Running: "), "{err}");
    assert!(err.contains(" archives (0 failed), "), "{err}");
    assert!(!err.contains('\x1b'), "escape codes on a pipe: {err:?}");
    let id = run_id(&err);
    let log = std::fs::read_to_string(env.path().join("state/logs").join(format!("{id}.log"))).unwrap();
    assert!(
        log.contains(&format!("INFO  xdis {} (", env!("CARGO_PKG_VERSION"))),
        "{log}"
    );
    assert!(log.contains("INFO  [3/3] converted Book"), "{log}");
    assert!(
        log.contains("DEBUG task ") && log.contains(" leased to local"),
        "{log}"
    );
    assert!(log.contains("finished"), "{log}");
}

#[test]
fn the_live_display_is_drawn_below_the_log_lines_and_erased() {
    let env = Env::new();
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    let out = env.xdis(
        &[
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
        ],
        &[("XDIS_DISPLAY", "live"), ("COLUMNS", "80"), SLOW[0]],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("pages/min\x1b[K\n"), "{err:?}");
    assert!(err.contains("converted "), "{err:?}");
    assert!(err.contains("encoding   Book "), "{err:?}");
    // The machine's panel, once the worker has sent a sample.
    assert!(err.contains("── local"), "{err:?}");
    assert!(err.contains(" mem  "), "{err:?}");
    assert!(err.contains("\x1b[J[1/3] converted Book"), "{err:?}");
    // The block is erased before the closing summary.
    let tail = &err[err.rfind("3 archives: 3 converted").unwrap()..];
    assert!(!tail.contains('\x1b'), "{tail:?}");
    for line in err.split(['\n', '\x1b']) {
        assert!(line.chars().count() <= 80, "{line:?}");
    }
}

#[test]
fn status_reports_a_run_while_it_runs_and_after() {
    let env = Env::new();
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    write_zip(
        &env.lib().join("Broken.cbz"),
        &[("001.jpg", &jpg(b"BADPAGE")[..], CompressionMethod::Stored)],
    );
    let log = env.path().join("encodes.log");
    let vars = [
        ("XDIS_FAKE_LOG", log.to_str().unwrap()),
        ("XDIS_FAKE_FAIL", "1"),
        ("XDIS_FAKE_SLEEP", "0.3"),
    ];
    let child = env.start(
        &[
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
        ],
        &vars,
    );
    while encodes(&log) < 2 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let during = env.xdis(&["status"], &[]);
    let text = stdout(&during);
    assert_eq!(during.status.code(), Some(0), "{}", stderr(&during));
    assert!(text.contains("(active, running now), comics-avif"), "{text}");
    assert!(text.contains("Archives: "), "{text}");
    assert!(text.contains("Workers:\n  local: "), "{text}");
    assert!(text.contains("(baseline)"), "{text}");
    let (code, err, _) = finish(child);
    assert_eq!(code, Some(1), "{err}");

    let id = run_id(&err);
    let after = env.xdis(&["status", &id], &[]);
    let text = stdout(&after);
    assert!(
        text.contains(&format!("Run {id} (active), comics-avif")),
        "{text}"
    );
    assert!(text.contains("Archives: 4/4 (1 failed)"), "{text}");
    assert!(text.contains("Converted: "), "{text}");
    assert!(
        text.contains("Failed archives:\n") && text.contains("Broken.cbz: "),
        "{text}"
    );
    assert!(text.contains("last session ended"), "{text}");

    let missing = env.xdis(&["status", "20990101-00000000"], &[]);
    assert_eq!(missing.status.code(), Some(1));
}

#[test]
fn clean_removes_staging_and_scratch_of_an_abandoned_run() {
    let Some(env) = remote_env() else { return };
    for i in 0..3 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    write_zip(
        &env.lib().join("Broken.cbz"),
        &[("001.jpg", &jpg(b"BADPAGE")[..], CompressionMethod::Stored)],
    );
    let (k, v) = ssh_vars(&env);
    let out = env.xdis(
        &[
            "run",
            "comics-avif",
            "library",
            "--in-place",
            "--chunk-pages",
            "2",
        ],
        &[(k, &v), ("XDIS_FAKE_FAIL", "1"), SLOW[0]],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let id = run_id(&err);
    let staging = env.lib().join(".xdis/runs").join(&id);
    let scratch = env.path().join("remote").join(&id);
    assert!(staging.is_dir(), "{err}");
    assert!(scratch.is_dir(), "{err}");

    let refused = env.xdis(&["clean", &id, "--yes"], &[(k, &v)]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(stderr(&refused).contains("still active"), "{}", stderr(&refused));
    let no_tty = env.xdis(&["clean", &id, "--abandon"], &[(k, &v)]);
    assert_eq!(no_tty.status.code(), Some(1));
    assert!(stderr(&no_tty).contains("pass --yes"), "{}", stderr(&no_tty));
    assert!(staging.is_dir());

    let cleaned = env.xdis(&["clean", &id, "--yes", "--abandon"], &[(k, &v)]);
    let err = stderr(&cleaned);
    assert_eq!(cleaned.status.code(), Some(0), "{err}");
    assert!(err.contains(&format!("Abandoned run {id}.")), "{err}");
    assert!(!staging.exists(), "{err}");
    assert!(!scratch.exists(), "{err}");
    let runs = stdout(&env.xdis(&["runs"], &[]));
    assert!(runs.contains(&format!("{id}  abandoned")), "{runs}");
    // The converted archives stay converted.
    for i in 0..3 {
        let names: Vec<String> = members(&env.lib().join(format!("Book {i}.cbz")))
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert!(names.iter().any(|n| n.ends_with(".avif")), "{names:?}");
        assert!(!names.iter().any(|n| n.ends_with(".jpg")), "{names:?}");
    }
}

#[test]
fn doctor_reaches_every_worker_and_shows_how_they_differ() {
    let Some(env) = remote_env_exporting(&[("XDIS_FAKE_VERSION", "2.0.0")]) else {
        return;
    };
    let (k, v) = ssh_vars(&env);
    let out = env.xdis(&["doctor"], &[(k, &v)]);
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{text}{}", stderr(&out));
    assert!(text.contains("Worker local:\n  fingerprint "), "{text}");
    assert!(text.contains("Worker far:\n"), "{text}");
    assert!(text.contains("tool.avifenc.version"), "{text}");
    assert!(text.contains("push and pull of 64 KiB: "), "{text}");
    assert!(text.contains("Compared with local ("), "{text}");
    assert!(
        text.contains("far: differs; a run asks first, or accepts it with --accept-mismatch "),
        "{text}"
    );
    // Nothing is left in the worker's scratch but its xdis.
    let left: Vec<_> = std::fs::read_dir(env.path().join("remote"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "bin")
        .collect();
    assert!(left.is_empty(), "{left:?}");

    // One worker only; and one that cannot be used fails the check.
    let only = env.xdis(&["doctor", "--worker", "local"], &[(k, &v)]);
    assert_eq!(only.status.code(), Some(0));
    assert!(!stdout(&only).contains("Worker far"));
    let env = remote_env_exporting(&[("XDIS_TOOL_AVIFENC", "/nonexistent/avifenc")]).unwrap();
    let (k, v) = ssh_vars(&env);
    let out = env.xdis(&["doctor"], &[(k, &v)]);
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("far: cannot be used"), "{text}");
}

// ---------------------------------------------------------------------------------------------
// The command job (plan.md E9)

/// A job that upper-cases text files, logging each run's working directory to `$XDIS_CMD_LOG`, and
/// failing on files that contain "bad".
fn upcase_job(env: &Env, output_extension: Option<&str>) -> PathBuf {
    let ext = output_extension.map_or(String::new(), |e| format!("output_extension = \"{e}\"\n"));
    let path = env.path().join("job.toml");
    std::fs::write(
        &path,
        format!(
            "kind = \"command\"\nmatch = [\"*.TXT\"]\n{ext}\
             command = [\"sh\", \"-c\", \"echo \\\"$PWD\\\" >> \\\"$XDIS_CMD_LOG\\\"; sleep ${{XDIS_CMD_SLEEP:-0}}; \
             ! grep -q bad \\\"$1\\\" && tr a-z A-Z < \\\"$1\\\" > \\\"$2\\\"\", \"sh\", \"{{input}}\", \"{{output}}\"]\n\
             verify = [\"test\", \"-s\", \"{{output}}\"]\n\
             tools = [\"sh\", \"tr\"]\n"
        ),
    )
    .unwrap();
    path
}

fn text_files(env: &Env, n: usize) {
    std::fs::create_dir_all(env.lib().join("sub")).unwrap();
    for i in 0..n {
        let dir = if i % 2 == 0 {
            env.lib()
        } else {
            env.lib().join("sub")
        };
        std::fs::write(dir.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
    }
    std::fs::write(env.lib().join("other.dat"), "not matched\n").unwrap();
}

fn cmd_log(env: &Env) -> (PathBuf, String) {
    let log = env.path().join("cmd.log");
    let s = log.to_str().unwrap().to_string();
    (log, s)
}

#[test]
fn a_command_job_writes_each_output_under_the_output_folder() {
    let env = Env::new();
    text_files(&env, 4);
    let job = upcase_job(&env, Some("up"));
    let (_, log) = cmd_log(&env);
    let out_dir = env.path().join("out");
    let args = [
        "run",
        "command",
        "--job",
        job.to_str().unwrap(),
        "library",
        "--output",
        out_dir.to_str().unwrap(),
    ];
    let out = env.xdis(&args, &[("XDIS_CMD_LOG", &log)]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("4 files: 4 converted"), "{err}");
    for i in 0..4 {
        let rel = if i % 2 == 0 {
            format!("f{i}.up")
        } else {
            format!("sub/f{i}.up")
        };
        assert_eq!(
            std::fs::read_to_string(out_dir.join(&rel)).unwrap(),
            format!("FILE {i}\n"),
            "{rel}"
        );
    }
    assert!(!out_dir.join("other.up").exists());
    assert_eq!(
        std::fs::read_to_string(env.lib().join("f0.txt")).unwrap(),
        "file 0\n"
    );

    // Again: every output exists, so nothing runs.
    std::fs::remove_file(env.path().join("cmd.log")).unwrap();
    let out = env.xdis(&args, &[("XDIS_CMD_LOG", &log)]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!env.path().join("cmd.log").exists(), "{}", stderr(&out));

    // A bad job file is a usage error.
    std::fs::write(&job, "kind = \"command\"\nmatch = []\ncommand = [\"x\"]\n").unwrap();
    let out = env.xdis(&args, &[]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}

#[test]
fn a_command_job_in_place_replaces_or_writes_beside_its_input() {
    let env = Env::new();
    text_files(&env, 3);
    std::fs::set_permissions(env.lib().join("f0.txt"), std::fs::Permissions::from_mode(0o640)).unwrap();
    let (_, log) = cmd_log(&env);
    let job = upcase_job(&env, None);
    let args = [
        "run",
        "command",
        "--job",
        job.to_str().unwrap(),
        "library",
        "--in-place",
    ];
    let out = env.xdis(&args, &[("XDIS_CMD_LOG", &log)]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(env.lib().join("f0.txt")).unwrap(),
        "FILE 0\n"
    );
    assert_eq!(
        std::fs::read_to_string(env.lib().join("sub/f1.txt")).unwrap(),
        "FILE 1\n"
    );
    let mode = std::fs::metadata(env.lib().join("f0.txt"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o640);
    assert!(!std::fs::read_dir(env.lib())
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(".xdis-part")));

    let env = Env::new();
    text_files(&env, 2);
    let job = upcase_job(&env, Some("up"));
    let args = [
        "run",
        "command",
        "--job",
        job.to_str().unwrap(),
        "library",
        "--in-place",
    ];
    let out = env.xdis(&args, &[("XDIS_CMD_LOG", &log)]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(env.lib().join("f0.up")).unwrap(),
        "FILE 0\n"
    );
    assert_eq!(
        std::fs::read_to_string(env.lib().join("f0.txt")).unwrap(),
        "file 0\n"
    );
}

#[test]
fn a_failing_command_fails_only_its_file() {
    let env = Env::new();
    text_files(&env, 3);
    std::fs::write(env.lib().join("f0.txt"), "bad\n").unwrap();
    let (log_path, log) = cmd_log(&env);
    let job = upcase_job(&env, Some("up"));
    let args = [
        "run",
        "command",
        "--job",
        job.to_str().unwrap(),
        "library",
        "--in-place",
    ];
    let out = env.xdis(&args, &[("XDIS_CMD_LOG", &log)]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("FAILED f0.txt: sh exited with 1 Original retained."),
        "{err}"
    );
    assert!(err.contains("3 files: 2 converted"), "{err}");
    // Deterministic: tried twice (E5.3).
    let runs = std::fs::read_to_string(&log_path).unwrap().lines().count();
    assert_eq!(runs, 2 + 2, "{err}");
    assert!(!env.lib().join("f0.up").exists());
    assert!(env.lib().join("sub/f1.up").exists());
}

#[test]
fn a_command_job_runs_on_ssh_workers_too() {
    let Some(env) = remote_env() else { return };
    text_files(&env, 8);
    let (log_path, log) = cmd_log(&env);
    let job = upcase_job(&env, Some("up"));
    let (k, v) = ssh_vars(&env);
    let args = [
        "run",
        "command",
        "--job",
        job.to_str().unwrap(),
        "library",
        "--in-place",
    ];
    let out = env.xdis(
        &args,
        &[(k, &v), ("XDIS_CMD_LOG", &log), ("XDIS_CMD_SLEEP", "0.3")],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("Worker far connected"), "{err}");
    assert!(err.contains("8 files: 8 converted"), "{err}");
    for i in 0..8 {
        let dir = if i % 2 == 0 {
            env.lib()
        } else {
            env.lib().join("sub")
        };
        assert_eq!(
            std::fs::read_to_string(dir.join(format!("f{i}.up"))).unwrap(),
            format!("FILE {i}\n")
        );
    }
    let remote = env.path().join("remote").display().to_string();
    let far = std::fs::read_to_string(&log_path)
        .unwrap()
        .lines()
        .filter(|l| l.starts_with(&remote))
        .count();
    assert!(far > 0, "{err}");
    assert!(remote_leftovers(&env).is_empty(), "{:?}", remote_leftovers(&env));
}

// ---------------------------------------------------------------------------------------------
// xd (plan.md E13)

fn have_fd() -> bool {
    Command::new("fd")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn xd_command(env: &Env, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Command {
    let cmd = env.command(&[], vars);
    let mut xd = Command::new(env!("CARGO_BIN_EXE_xd"));
    xd.args(args).current_dir(cwd);
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => xd.env(k, v),
            None => xd.env_remove(k),
        };
    }
    xd
}

fn xd(env: &Env, cwd: &Path, args: &[&str], vars: &[(&str, &str)]) -> Output {
    xd_command(env, cwd, args, vars).output().unwrap()
}

fn fd_x(cwd: &Path, args: &[&str]) -> Output {
    Command::new("fd").args(args).current_dir(cwd).output().unwrap()
}

/// Every file under `dir` (but `.xdis`) with its contents.
fn tree(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            if e.file_name() == ".xdis" {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                dirs.push(e.path());
            } else {
                out.insert(
                    e.path().strip_prefix(dir).unwrap().to_path_buf(),
                    std::fs::read(e.path()).unwrap(),
                );
            }
        }
    }
    out
}

/// Output lines, sorted: commands finish in any order.
fn lines(b: &[u8]) -> Vec<String> {
    let mut l: Vec<String> = String::from_utf8_lossy(b).lines().map(str::to_string).collect();
    l.sort();
    l
}

fn sample_tree(dir: &Path) {
    std::fs::create_dir_all(dir.join("sub/deeper")).unwrap();
    for (name, text) in [
        ("a.txt", "alpha\n"),
        ("sp ace.txt", "space\n"),
        ("-dash.txt", "dash\n"),
        ("sub/b.txt", "bravo\n"),
        ("sub/fail.txt", "fail\n"),
        ("sub/deeper/c.txt", "charlie\n"),
        ("other.md", "not matched\n"),
    ] {
        std::fs::write(dir.join(name), text).unwrap();
    }
}

#[test]
fn xd_expands_placeholders_exactly_like_fd() {
    if !have_fd() {
        eprintln!("skipped: no fd");
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    let env = Env::new();
    let root = env.path().join("names");
    let mut made = 0;
    for dir in ["", "sub", "sub/deeper", "-d", "sp ace", ".hidden"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        for name in [
            "a.txt",
            "a.tar.gz",
            "noext",
            ".dot",
            ".dot.txt",
            "sp ace.md",
            "-lead.txt",
            "new\nline.txt",
            "x.",
            "..y",
            "e.çé",
            "trail.txt ",
            "{}.txt",
            "a{{b}}.c",
            "many.dots.in.name",
        ] {
            std::fs::write(root.join(dir).join(name), "x").unwrap();
            made += 1;
        }
        // Some filesystems refuse names that are not UTF-8.
        let raw = std::ffi::OsStr::from_bytes(b"bad\xffbyte.txt");
        if std::fs::write(root.join(dir).join(raw), "x").is_ok() {
            made += 1;
        }
    }
    assert!(made >= 90);
    let template: Vec<std::ffi::OsString> = ["{}", "{/}", "{//}", "{.}", "{/.}", "x{.}y{{}}"]
        .iter()
        .map(Into::into)
        .collect();
    // (pattern, paths): everything; one subtree; everything again as absolute paths.
    let abs = root.to_str().unwrap().to_string();
    for (search, expect) in [
        (vec![], made),
        (vec![".", "sub"], made / 3),
        (vec![".", abs.as_str()], made),
    ] {
        let mut args = vec!["-H", "-t", "f", "--color", "never"];
        args.extend(&search);
        let mut x = args.clone();
        x.extend(["-j", "1", "-x", "printf", "%s\\0"]);
        x.extend(["{}", "{/}", "{//}", "{.}", "{/.}", "x{.}y{{}}"]);
        let fd_out = fd_x(&root, &x);
        assert!(fd_out.status.success());
        // Fields can be empty ({/.} of "..y"): only the final terminator is dropped.
        let mut fields: Vec<&[u8]> = fd_out.stdout.split(|b| *b == 0).collect();
        assert_eq!(fields.pop(), Some(&b""[..]));
        assert_eq!(fields.len() % 6, 0);
        let show = |f: &[u8]| String::from_utf8_lossy(f).into_owned();
        let mut theirs: Vec<Vec<String>> = fields
            .chunks(6)
            .map(|c| c.iter().map(|f| show(f)).collect())
            .collect();
        let mut p = args.clone();
        p.push("--print0");
        let found = fd_x(&root, &p).stdout;
        let mut ours: Vec<Vec<String>> = found
            .split(|b| *b == 0)
            .filter(|f| !f.is_empty())
            .map(|path| {
                xdis::xd::expand(&template, std::ffi::OsStr::from_bytes(path))
                    .into_iter()
                    .map(|a| show(a.as_bytes()))
                    .collect()
            })
            .collect();
        theirs.sort();
        ours.sort();
        assert_eq!(ours.len(), expect, "{search:?}");
        assert_eq!(ours, theirs, "{search:?}");
    }
}

/// The E13.9 templates, run by fd and by xd on copies of the same tree.
const TEMPLATES: [&[&str]; 5] = [
    &["cp", "{}", "{.}.bak"],
    &[
        "sh",
        "-c",
        "tr a-z A-Z < \"$1\" > \"$1.up\"; echo \"up $1\"; echo \"err $1\" >&2",
        "sh",
        "{}",
    ],
    &[
        "sh",
        "-c",
        "case \"$1\" in *fail*) echo \"no $1\" >&2; exit 3;; esac; echo \"ok $1\"",
        "sh",
        "{}",
    ],
    &["sh", "-c", "echo more >> \"$1\"", "sh", "{}"],
    &[
        "sh",
        "-c",
        "echo made > \"$(dirname \"$1\")/made-$(basename \"$1\")\"",
        "sh",
        "{}",
    ],
];

fn compare_with_fd(env: &Env, extra: &[&str], vars: &[(&str, &str)]) {
    for template in TEMPLATES {
        let (a, b) = (env.path().join("by-fd"), env.path().join("by-xd"));
        for d in [&a, &b] {
            let _ = std::fs::remove_dir_all(d);
            sample_tree(d);
        }
        let mut args = vec!["-e", "txt", "-x"];
        args.extend(template);
        args.push(";");
        let theirs = fd_x(&a, &args);
        args.extend(extra);
        let ours = xd(env, &b, &args, vars);
        assert_eq!(
            ours.status.code(),
            theirs.status.code(),
            "{template:?}: {}",
            stderr(&ours)
        );
        assert_eq!(lines(&ours.stdout), lines(&theirs.stdout), "{template:?}");
        assert_eq!(lines(&ours.stderr), lines(&theirs.stderr), "{template:?}");
        assert_eq!(tree(&b), tree(&a), "{template:?}");
    }
}

#[test]
fn xd_on_this_machine_is_fd() {
    if !have_fd() {
        return;
    }
    let env = Env::new();
    compare_with_fd(&env, &["-j", "2"], &[]);
    // Without -x, xd is fd.
    sample_tree(&env.lib());
    let theirs = fd_x(&env.lib(), &["-e", "txt"]);
    let ours = xd(&env, &env.lib(), &["-e", "txt"], &[]);
    assert_eq!(lines(&ours.stdout), lines(&theirs.stdout));
}

#[test]
fn xd_on_an_ssh_worker_brings_back_what_the_command_made() {
    if !have_fd() {
        return;
    }
    let Some(env) = remote_env() else { return };
    let (k, v) = ssh_vars(&env);
    compare_with_fd(&env, &["--xd-hosts", "far=2"], &[(k, &v)]);
    compare_with_fd(&env, &[], &[(k, &v)]);
    assert!(remote_leftovers(&env).is_empty(), "{:?}", remote_leftovers(&env));
}

#[test]
fn xd_refuses_to_overwrite_what_a_remote_command_creates() {
    if !have_fd() {
        return;
    }
    let Some(env) = remote_env() else { return };
    let (k, v) = ssh_vars(&env);
    sample_tree(&env.lib());
    std::fs::write(env.lib().join("a.bak"), "older\n").unwrap();
    let out = xd(
        &env,
        &env.lib(),
        &[
            "-e",
            "txt",
            "-x",
            "cp",
            "{}",
            "{.}.bak",
            ";",
            "--xd-hosts",
            "far=2",
        ],
        &[(k, &v)],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("a.bak already exists; the remote result is in "),
        "{err}"
    );
    assert_eq!(
        std::fs::read_to_string(env.lib().join("a.bak")).unwrap(),
        "older\n"
    );
    assert_eq!(
        std::fs::read_to_string(env.lib().join("sub/b.bak")).unwrap(),
        "bravo\n"
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn xd_dry_run_shows_the_commands_and_runs_none() {
    if !have_fd() {
        return;
    }
    let env = Env::new();
    sample_tree(&env.lib());
    std::os::unix::fs::symlink("a.txt", env.lib().join("link.txt")).unwrap();
    let before = tree(&env.lib());
    let out = xd(
        &env,
        &env.lib(),
        &["-e", "txt", "-x", "cp", "{}", "{.}.bak", ";", "--xd-dry-run"],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let shown = lines(&out.stdout);
    assert_eq!(shown.len(), 7, "{shown:?}");
    assert!(
        shown.contains(&"any worker\tcp ./a.txt a.bak".to_string()),
        "{shown:?}"
    );
    assert!(
        shown.contains(&"local\tcp ./link.txt link.bak".to_string()),
        "{shown:?}"
    );
    assert_eq!(tree(&env.lib()), before);
    assert!(!env.lib().join(".xdis").exists());
}

#[test]
fn xd_resumes_after_ctrl_c_and_reruns_after_completion() {
    if !have_fd() {
        return;
    }
    let env = Env::new();
    for i in 0..8 {
        std::fs::write(env.lib().join(format!("f{i}.txt")), "x").unwrap();
    }
    let log = env.path().join("ran.log");
    let log_s = log.to_str().unwrap();
    let args = [
        "-e",
        "txt",
        "-x",
        "sh",
        "-c",
        "echo \"$1\" >> \"$RAN\"; sleep 1",
        "sh",
        "{}",
        ";",
        "-j",
        "2",
    ];
    let mut cmd = xd_command(&env, &env.lib(), &args, &[("RAN", log_s)]);
    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while encodes(&log) < 2 {
        assert!(started.elapsed().as_secs() < 30, "nothing ran");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    signal(&child, 1, 0);
    let (code, err, _) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    let first = encodes(&log);
    assert!((2..8).contains(&first), "{first}");

    let out = xd(&env, &env.lib(), &args, &[("RAN", log_s)]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains(&format!("resuming: {first} of 8 done")), "{err}");
    assert_eq!(encodes(&log), 8, "each file ran once");

    // The run completed: running it again runs everything again, as fd would.
    let out = xd(&env, &env.lib(), &args, &[("RAN", log_s)]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(encodes(&log), 16);
}

#[test]
fn pushes_wait_for_scratch_space_on_the_worker() {
    let Some(env) = remote_env() else { return };
    text_files(&env, 4);
    let (log_path, log) = cmd_log(&env);
    let job = upcase_job(&env, Some("up"));
    let (k, v) = ssh_vars(&env);
    // The worker reports a full scratch disk until the test makes room (E9.2).
    let space = env.path().join("space");
    std::fs::write(&space, "50000 1000000").unwrap();
    let space_s = space.to_str().unwrap().to_string();
    let args = [
        "run",
        "command",
        "--job",
        job.to_str().unwrap(),
        "library",
        "--in-place",
        "--worker",
        "far",
    ];
    let mut cmd = env.command(
        &args,
        &[
            (k, &v),
            ("XDIS_CMD_LOG", &log),
            ("XDIS_TEST_SCRATCH_SPACE_FILE", &space_s),
        ],
    );
    let mut child = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pipe = child.stderr.take().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let reader = {
        let seen = seen.clone();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(pipe).lines() {
                let mut s = seen.lock().unwrap();
                s.push_str(&line.unwrap());
                s.push('\n');
            }
        })
    };
    let started = std::time::Instant::now();
    while !seen.lock().unwrap().contains("far: waiting for scratch space") {
        assert!(started.elapsed().as_secs() < 30, "{}", seen.lock().unwrap());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(!log_path.exists(), "nothing ran while there was no room");
    std::fs::write(&space, "900000 1000000").unwrap();
    let status = child.wait().unwrap();
    reader.join().unwrap();
    let err = seen.lock().unwrap().clone();
    assert_eq!(status.code(), Some(0), "{err}");
    assert!(err.contains("4 files: 4 converted"), "{err}");
    assert_eq!(err.matches("waiting for scratch space").count(), 1, "{err}");
    assert_eq!(encodes(&log_path), 4);
}

#[test]
fn in_place_replaces_a_zip_at_its_own_path() {
    let env = Env::new();
    book(&env.lib().join("Vol.zip"), 3);
    let args = ["run", "comics-avif", "library", "--in-place"];
    let out = env.xdis(&args, &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("converted Vol.zip"), "{err}");
    let names: Vec<String> = std::fs::read_dir(env.lib())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".xdis")
        .collect();
    assert_eq!(names, ["Vol.zip"]);
    assert!(members(&env.lib().join("Vol.zip"))
        .iter()
        .any(|(n, _)| n.ends_with(".avif")));
}

/// A coordinator blocked longer than the heartbeat timeout (a slow ledger disk) keeps its workers:
/// their heartbeats arrived on time, only the loop did not look at them.
#[test]
fn a_stalled_coordinator_does_not_lose_its_workers() {
    let Some(env) = remote_env() else { return };
    for i in 0..4 {
        book(&env.lib().join(format!("Book {i}.cbz")), 6);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let (k, v) = ssh_vars(&env);
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let out = env.xdis(
        &args,
        &[
            (k, &v),
            ("XDIS_FAKE_LOG", log_s),
            SLOW[0],
            ("XDIS_TEST_STALL", "1:20"),
        ],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!err.contains(" lost "), "{err}");
    assert_all_converted(&env, 4, 6);
    assert_eq!(encodes(&log), 4 * 7, "no page was encoded twice");
}

/// SIGINT is blocked in every thread of the coordinator but the one that waits for it, so a
/// Ctrl-C is never parked on a thread stuck in the filesystem (where a second one would merge
/// with it), and two Ctrl-Cs abort.
#[test]
fn only_the_signal_thread_takes_ctrl_c() {
    let env = Env::new();
    for i in 0..4 {
        book(&env.lib().join(format!("Book {i}.cbz")), 6);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let child = env.start(&args, &[SLOW[0], ("XDIS_FAKE_LOG", log_s)]);
    while encodes(&log) < 2 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let blocks_sigint = |status: &str| {
        let mask = status
            .lines()
            .find_map(|l| l.strip_prefix("SigBlk:"))
            .map(|m| u64::from_str_radix(m.trim(), 16).unwrap())
            .unwrap();
        mask & (1 << (2 - 1)) != 0
    };
    let tasks = Path::new("/proc").join(child.id().to_string()).join("task");
    let mut open = Vec::new();
    for t in std::fs::read_dir(&tasks).unwrap().flatten() {
        let Ok(status) = std::fs::read_to_string(t.path().join("status")) else {
            continue;
        };
        if !blocks_sigint(&status) {
            open.push(t.file_name().to_string_lossy().into_owned());
        }
    }
    assert_eq!(open.len(), 1, "threads taking SIGINT: {open:?}");
    assert_ne!(
        open[0],
        child.id().to_string(),
        "the main thread must block SIGINT"
    );
    signal(&child, 2, 200);
    let (code, err, took) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    assert!(err.contains("Aborting."), "{err}");
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

/// Commits run off the coordinator's loop: four commits that each take 3 s (a saturated pool)
/// overlap, and the run does not wait 12 s for them one by one.
#[test]
fn slow_commits_do_not_hold_up_the_run() {
    let env = Env::new();
    for i in 0..4 {
        book(&env.lib().join(format!("Book {i}.cbz")), 6);
    }
    let log = env.path().join("encodes.log");
    let log_s = log.to_str().unwrap();
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let started = std::time::Instant::now();
    let out = env.xdis(
        &args,
        &[SLOW[0], ("XDIS_FAKE_LOG", log_s), ("XDIS_TEST_SLOW_COMMIT", "3")],
    );
    let took = started.elapsed();
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("4 archives: 4 converted"), "{err}");
    assert_all_converted(&env, 4, 6);
    assert!(took < std::time::Duration::from_secs(10), "{took:?}");
}

/// How many CPUs a `Cpus_allowed_list` value such as `8-15,24-31` names.
fn cpu_count(list: &str) -> usize {
    list.split(',')
        .map(|r| match r.split_once('-') {
            Some((a, b)) => b.parse::<usize>().unwrap() - a.parse::<usize>().unwrap() + 1,
            None => 1,
        })
        .sum()
}

/// Runs one book with `config` and `args`, and returns the CPU lists the encoders ran on.
fn encoder_cpus(config: &str, args: &[&str]) -> (String, std::collections::BTreeSet<String>) {
    let env = Env::new();
    book(&env.lib().join("Book 0.cbz"), 4);
    let real = env.path().join("avifenc-real");
    std::fs::rename(env.path().join("avifenc"), &real).unwrap();
    let log = env.path().join("cpus.log");
    script(
        &env.path().join("avifenc"),
        &format!(
            "#!/bin/sh\nsed -n 's/^Cpus_allowed_list:[[:space:]]*//p' /proc/self/status >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        ),
    );
    std::fs::write(env.path().join("xdis.toml"), config).unwrap();
    let mut all = vec![
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    all.extend_from_slice(args);
    let out = env.xdis(&all, &[]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert_all_converted(&env, 1, 4);
    let seen = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    (err, seen)
}

/// `[coordinator] cores` keeps xdis and every encoder it starts on that many physical cores, and
/// `--cores` overrides it.
#[test]
fn cores_keep_the_encoders_on_that_many_cores() {
    let local = "[[worker]]\nname = \"local\"\nkind = \"local\"\nslots = 2\n";
    let smt = std::fs::read_to_string("/sys/devices/system/cpu/cpu0/topology/core_cpus_list")
        .map_or(1, |l| cpu_count(l.trim()));

    let (err, seen) = encoder_cpus(&format!("[coordinator]\ncores = 1\n\n{local}"), &[]);
    assert!(err.contains("xdis: using 1 core here (CPUs "), "{err}");
    assert_eq!(seen.len(), 1, "{seen:?}");
    let one = seen.first().unwrap();
    assert!(cpu_count(one) <= smt, "{one}");
    assert!(err.contains(&format!("(CPUs {one})")), "{err}");

    let (err, seen) = encoder_cpus(&format!("[coordinator]\ncores = 1\n\n{local}"), &["--cores", "2"]);
    assert!(err.contains("xdis: using 2 cores here"), "{err}");
    assert_eq!(seen.len(), 1, "{seen:?}");
    let two = seen.first().unwrap();
    assert!(
        cpu_count(two) > cpu_count(one) && cpu_count(two) <= 2 * smt,
        "{two}"
    );

    // Without a limit, xdis stays on whatever it was given.
    let (err, seen) = encoder_cpus(local, &[]);
    assert!(!err.contains("xdis: using"), "{err}");
    let mine = std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("Cpus_allowed_list:").map(|v| v.trim().to_string()))
        .unwrap();
    assert_eq!(seen, [mine].into_iter().collect(), "");
}

/// A Ctrl-C during the scan of the tree, before any work has started, ends the run at once
/// instead of waiting for the scan, and the same command resumes it.
#[test]
fn ctrl_c_during_the_scan_stops_at_once() {
    let env = Env::new();
    for i in 0..2 {
        book(&env.lib().join(format!("Book {i}.cbz")), 4);
    }
    let args = [
        "run",
        "comics-avif",
        "library",
        "--in-place",
        "--chunk-pages",
        "2",
    ];
    let child = env.start(&args, &[("XDIS_TEST_SLOW_SCAN", "30")]);
    let lock = env.lib().join(".xdis/lock");
    let started = std::time::Instant::now();
    while !lock.exists() {
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "no lock");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    signal(&child, 1, 0);
    let (code, err, took) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    assert!(err.contains("Interrupted before any work started"), "{err}");
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");

    let out = env.xdis(&args, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_all_converted(&env, 2, 4);
}

/// A failure holds only while the file is the one that failed: once it is replaced (repaired, say),
/// the next run, resumed or new, encodes it.
#[test]
fn a_changed_file_is_no_longer_a_known_failure() {
    let env = Env::new();
    let path = env.lib().join("Book 0.cbz");
    write_zip(
        &path,
        &[
            ("001.jpg", &jpg(b"good")[..], CompressionMethod::Stored),
            ("002.jpg", &jpg(b"BADPAGE")[..], CompressionMethod::Stored),
        ],
    );
    let args = ["run", "comics-avif", "library", "--in-place"];
    let out = env.xdis(&args, &[("XDIS_FAKE_FAIL", "1")]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));

    // The repaired file is a different size: the resumed run encodes it.
    book(&path, 3);
    let again = env.xdis(&args, &[]);
    let err = stderr(&again);
    assert_eq!(again.status.code(), Some(0), "{err}");
    assert!(err.contains("converted Book 0.cbz"), "{err}");
    assert_all_converted(&env, 1, 3);
    assert_eq!(
        stdout(&env.xdis(&["failures"], &[])).trim(),
        "No failures recorded."
    );
}

/// A page the encoders would refuse (here a GIF named `.jpg`) fails its archive at planning: none
/// of it is encoded, the original is kept, and the failure is recorded like any other.
#[test]
fn an_unreadable_page_fails_its_archive_before_any_encoding() {
    let env = Env::new();
    let path = env.lib().join("Gif.cbz");
    write_zip(
        &path,
        &[
            ("001.jpg", &jpg(b"good")[..], CompressionMethod::Stored),
            ("002.jpg", b"GIF89a not a jpeg", CompressionMethod::Stored),
        ],
    );
    let original = std::fs::read(&path).unwrap();
    let log_path = env.path().join("encodes.log");
    let out = env.xdis(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDIS_FAKE_LOG", log_path.to_str().unwrap())],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("Page 2 002.jpg: not a JPEG or PNG (it is a GIF)"),
        "{err}"
    );
    assert_eq!(encodes(&log_path), 0, "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let listed = stdout(&env.xdis(&["failures", "--tsv"], &[]));
    assert!(listed.contains("it is a GIF"), "{listed}");
}
