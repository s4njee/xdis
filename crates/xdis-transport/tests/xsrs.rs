//! XsRsTransport against the real xs-rs, with a stand-in for ssh that runs the "remote" side on
//! this machine. Skipped (with a note) where `~/.local/bin/xs-rs` is missing; set `XDIS_TEST_XS_RS`
//! to use another build.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use xdis_transport::{Outcome, TaskDirs, Transport, XsRsTransport};

pub const FAKE_SSH: &str = r#"#!/bin/sh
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

fn transport(dir: &Path, xs: PathBuf) -> XsRsTransport {
    let ssh = dir.join("fakessh");
    std::fs::write(&ssh, FAKE_SSH).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    XsRsTransport::new(
        xs.clone(),
        xs.display().to_string(),
        format!("{} -F /dev/null", ssh.display()),
        "fakehost".into(),
        dir.join("units"),
        dir.join("tmp"),
    )
}

#[test]
fn pushes_inputs_and_pulls_named_outputs() {
    let Some(xs) = xs_rs() else {
        eprintln!("skipped: no xs-rs");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let t = transport(dir.path(), xs);
    let units = dir.path().join("units");
    for idx in 0..2 {
        let input = units.join(format!("7/tasks/{idx}"));
        std::fs::create_dir_all(input.join("pages")).unwrap();
        std::fs::write(input.join("task.json"), format!("{{\"idx\":{idx}}}")).unwrap();
        std::fs::write(input.join(format!("pages/{idx}.jpg")), b"page").unwrap();
    }
    let task = |idx: i64| TaskDirs {
        task_id: 100 + idx,
        input: format!("7/tasks/{idx}").into(),
        output: format!("7/incoming/{idx}").into(),
    };
    let scratch = dir.path().join("remote/run/session");
    let scratch_s = scratch.to_str().unwrap();
    let pushed = t.push(scratch_s, &[task(0), task(1)]);
    assert_eq!(pushed, [(100, Outcome::Success), (101, Outcome::Success)]);
    assert_eq!(
        std::fs::read(scratch.join("in/7/tasks/1/pages/1.jpg")).unwrap(),
        b"page"
    );
    let dirs = t.worker_dirs(Some(scratch_s), &task(1)).unwrap();
    assert_eq!(dirs.output, scratch.join("out/7/incoming/1").to_str().unwrap());

    // The worker writes its output; the pull brings back only the files named.
    let out = Path::new(&dirs.output);
    std::fs::create_dir_all(out).unwrap();
    std::fs::write(out.join("1.avif"), b"avif").unwrap();
    std::fs::write(out.join("manifest.json"), b"{}").unwrap();
    std::fs::write(out.join("stray.tmp"), b"x").unwrap();
    let pulled = t.pull(
        scratch_s,
        &[(task(1), vec!["1.avif".into(), "manifest.json".into()])],
    );
    assert_eq!(pulled, [(101, Outcome::Success)]);
    assert_eq!(std::fs::read(units.join("7/incoming/1/1.avif")).unwrap(), b"avif");
    assert!(!units.join("7/incoming/1/stray.tmp").exists());

    // A file that does not exist on the worker makes the outcome Unknown, never Success.
    let missing = t.pull(scratch_s, &[(task(0), vec!["0.avif".into()])]);
    assert!(matches!(missing[0].1, Outcome::Unknown(_)), "{missing:?}");
}

#[test]
fn a_missing_remote_xs_rs_fails_the_batch() {
    let Some(xs) = xs_rs() else { return };
    let dir = tempfile::tempdir().unwrap();
    let mut t = transport(dir.path(), xs);
    t.remote_xs_rs = "/nonexistent/xs-rs".into();
    std::fs::create_dir_all(dir.path().join("units/1/tasks/0")).unwrap();
    std::fs::write(dir.path().join("units/1/tasks/0/task.json"), b"{}").unwrap();
    let task = TaskDirs {
        task_id: 1,
        input: "1/tasks/0".into(),
        output: "1/incoming/0".into(),
    };
    let out = t.push(dir.path().join("remote").to_str().unwrap(), &[task]);
    assert!(!matches!(out[0].1, Outcome::Success), "{out:?}");
}
