//! End-to-end checks of the `xdis` binary for E0.4 and E1.2. Every test points XDIS_CONFIG and
//! XDIS_DB at temporary files, so the user's real config and ledger are never touched.
//!
//! The library holds one archive that is not a ZIP, so every run ends with a failed unit and stays
//! active: that is what lets a rerun resume it. (A run whose units all settle cleanly completes,
//! and the next invocation starts a new one.)

use std::path::Path;
use std::process::{Command, Output};

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let env = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::write(env.config(), "[[worker]]\nname = \"local\"\nkind = \"local\"\n").unwrap();
        std::fs::create_dir(env.path().join("library")).unwrap();
        std::fs::write(env.path().join("library/broken.cbz"), "not a zip").unwrap();
        env
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn config(&self) -> std::path::PathBuf {
        self.path().join("xdis.toml")
    }
    fn xdis(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_xdis"))
            .args(args)
            .current_dir(self.path())
            .env("XDIS_CONFIG", self.config())
            .env("XDIS_DB", self.path().join("state/xdis.db"))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .output()
            .unwrap()
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn rerun_resumes_and_fresh_abandons() {
    let env = Env::new();
    let first = env.xdis(&["run", "comics-avif", "library", "--in-place"]);
    assert!(stderr(&first).contains("Started run "), "{}", stderr(&first));
    let id = stderr(&first)
        .split("Started run ")
        .nth(1)
        .unwrap()
        .split('.')
        .next()
        .unwrap()
        .to_string();

    let again = env.xdis(&["run", "comics-avif", "./library/", "--in-place"]);
    assert!(
        stderr(&again).contains(&format!("Resuming run {id}")),
        "{}",
        stderr(&again)
    );

    let other_options = env.xdis(&["run", "comics-avif", "library", "--in-place", "--smaller-only"]);
    assert!(
        stderr(&other_options).contains("Started run "),
        "{}",
        stderr(&other_options)
    );

    let fresh = env.xdis(&["run", "comics-avif", "library", "--in-place", "--fresh"]);
    assert!(
        stderr(&fresh).contains(&format!("Abandoned run {id}")),
        "{}",
        stderr(&fresh)
    );

    let runs = env.xdis(&["runs"]);
    assert!(runs.status.success(), "{}", stderr(&runs));
    let table = stdout(&runs);
    assert_eq!(table.lines().count(), 4, "header plus three runs:\n{table}");
    assert!(table.lines().next().unwrap().starts_with("RUN"));
    assert!(table.contains("abandoned") && table.contains("active"), "{table}");
    assert!(table.contains("(in place)"), "{table}");
}

#[test]
fn output_runs_resolve_symlinks_and_reject_nesting() {
    let env = Env::new();
    std::os::unix::fs::symlink(env.path().join("library"), env.path().join("alias")).unwrap();
    let a = env.xdis(&["run", "comics-avif", "library", "--output", "out"]);
    assert!(stderr(&a).contains("Started run "), "{}", stderr(&a));
    let b = env.xdis(&["run", "comics-avif", "alias", "--output", "./x/../out"]);
    assert!(
        stderr(&b).contains("Resuming run "),
        "same canonical paths: {}",
        stderr(&b)
    );
    assert!(
        !env.path().join("out").exists(),
        "no output directory is created yet"
    );

    let nested = env.xdis(&["run", "comics-avif", "library", "--output", "library/converted"]);
    assert_eq!(nested.status.code(), Some(1));
    assert!(
        stderr(&nested).contains("must be separate"),
        "{}",
        stderr(&nested)
    );
}

#[test]
fn bad_input_and_flag_combinations_fail() {
    let env = Env::new();
    std::fs::write(env.path().join("notes.txt"), "x").unwrap();
    let not_archive = env.xdis(&["run", "comics-avif", "notes.txt", "--in-place"]);
    assert_eq!(not_archive.status.code(), Some(1));
    assert!(
        stderr(&not_archive).contains(".cbz/.zip"),
        "{}",
        stderr(&not_archive)
    );

    let missing = env.xdis(&["run", "comics-avif", "nope", "--in-place"]);
    assert_eq!(missing.status.code(), Some(1));

    // clap's usage errors exit 2.
    let smaller_without_in_place =
        env.xdis(&["run", "comics-avif", "library", "--output", "o", "--smaller-only"]);
    assert_eq!(smaller_without_in_place.status.code(), Some(2));
    let neither = env.xdis(&["run", "comics-avif", "library"]);
    assert_eq!(neither.status.code(), Some(2));
    let both = env.xdis(&["run", "comics-avif", "library", "--in-place", "--output", "o"]);
    assert_eq!(both.status.code(), Some(2));
}

#[test]
fn invalid_config_exits_2_and_names_the_field() {
    let env = Env::new();
    std::fs::write(
        env.config(),
        "[[worker]]\nname = \"mac\"\nkind = \"ssh\"\nslots = 0\n",
    )
    .unwrap();
    let out = env.xdis(&["runs"]);
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(err.contains("worker[0] (\"mac\").host: required"), "{err}");
    assert!(
        err.contains("worker[0] (\"mac\").slots: must be between 1 and 256"),
        "{err}"
    );
}

#[test]
fn runs_with_no_ledger_says_so() {
    let env = Env::new();
    let out = env.xdis(&["runs"]);
    assert!(out.status.success());
    assert!(stdout(&out).starts_with("No runs recorded"), "{}", stdout(&out));
    assert!(
        !env.path().join("state/xdis.db").exists(),
        "listing never creates the ledger"
    );
}
