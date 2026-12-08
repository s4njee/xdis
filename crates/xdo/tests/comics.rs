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
if [ -n "$XDO_FAKE_LOG" ]; then echo "$in" >> "$XDO_FAKE_LOG"; fi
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
        self.command(args, vars).output().unwrap()
    }
    /// Starts xdo in the background with stderr captured.
    fn start(&self, args: &[&str], vars: &[(&str, &str)]) -> std::process::Child {
        self.command(args, vars)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }
    fn command(&self, args: &[&str], vars: &[(&str, &str)]) -> Command {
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

const SLOW: [(&str, &str); 1] = [("XDO_FAKE_SLEEP", "0.2")];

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
    let child = env.start(&args, &[SLOW[0], ("XDO_FAKE_LOG", log_s)]);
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

    let out = env.xdo(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDO_FAKE_LOG", log_s)],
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
            &[("XDO_FAKE_SLEEP", "2"), ("XDO_FAKE_LOG", log_s)],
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

        let out = env.xdo(&["run", "comics-avif", "library", "--in-place"], &[]);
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
        &[("XDO_FAKE_SLEEP", "30")],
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
            &[("XDO_FAKE_SLEEP", "0.05"), ("XDO_FAKE_LOG", log_s)],
        );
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
        let out = env.xdo(
            &["run", "comics-avif", "library", "--in-place"],
            &[("XDO_FAKE_LOG", log_s)],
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
            let crashed = env.xdo(&args, &[("XDO_TEST_CRASH_AFTER_COMMIT_STEP", &step_s)]);
            assert_eq!(
                crashed.status.code(),
                None,
                "step {step}: the crash hook did not fire: {}",
                stderr(&crashed)
            );
            env.wait_for_no_processes(5);

            let out = env.xdo(&args, &[]);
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
    let crashed = env.xdo(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDO_TEST_CRASH_AFTER_COMMIT_STEP", "2")],
    );
    assert_eq!(crashed.status.code(), None);
    // Someone replaces the archive before the next run.
    book(&path, 4);
    let replaced = std::fs::read(&path).unwrap();
    let out = env.xdo(&["run", "comics-avif", "library", "--in-place"], &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("source changed during commit"),
        "{}",
        stderr(&out)
    );
    assert_eq!(std::fs::read(&path).unwrap(), replaced);
    assert!(leftovers(&env.lib()).is_empty());
    // The failed unit is retried on the next run, from the new source.
    let again = env.xdo(&["run", "comics-avif", "library", "--in-place"], &[]);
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
    let child = env.start(&args, &[SLOW[0], ("XDO_FAKE_LOG", log_s)]);
    while encodes(&log) < 6 {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    signal(&child, 1, 0);
    let (code, err, _) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    // Damage one page of every done chunk still in staging.
    let mut damaged = 0;
    for run in std::fs::read_dir(env.lib().join(".xdo/runs")).unwrap().flatten() {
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
    let out = env.xdo(
        &["run", "comics-avif", "library", "--in-place"],
        &[("XDO_FAKE_LOG", log_s)],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_all_converted(&env, 3, 6);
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
