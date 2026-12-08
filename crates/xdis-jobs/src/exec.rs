//! The worker side of the `exec` job (plan.md E9, E13): one command per input file, run without a
//! shell. `xdis run command` (E9) collects one output file; `xd` (E13) collects every file the
//! command creates or changes under its working directory.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::comics::MANIFEST_FILE;
use crate::process::{run_unchecked, ToolError};
use crate::{CancelToken, FailureClass, TaskError};

/// The job name in `run_task`.
pub const JOB: &str = "exec";
/// Where collected changes go in the output directory.
pub const CHANGES_DIR: &str = "files";

/// What comes back from a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Collect {
    /// Nothing: the command ran on the real files (a local `xd` task).
    Nothing,
    /// The file `{output}` names (E9).
    Output,
    /// Every new or changed file under the working directory (E13.4).
    Changes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecSpec {
    pub idx: u32,
    /// The command. Elements that are exactly `{input}` or `{output}` become those paths.
    pub argv: Vec<String>,
    /// Run after the command, with the same placeholders; a non-zero exit fails the task.
    #[serde(default)]
    pub verify: Option<Vec<String>>,
    /// The input file, relative to the task's input directory (the working directory).
    #[serde(default)]
    pub input: Option<String>,
    /// The size of the input, for the task's deadline.
    #[serde(default)]
    pub input_size: u64,
    /// The output file's name in the task's output directory.
    #[serde(default)]
    pub output: Option<String>,
    /// Variables added to the worker's environment.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    pub collect: Collect,
    /// The path as fd printed it (`xd`).
    #[serde(default)]
    pub path: Option<String>,
    /// A non-zero exit fails the task (E9). Otherwise it is reported in the manifest (E13.5).
    #[serde(default)]
    pub fail_on_exit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    New,
    Changed,
}

/// A file in the task's output directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFile {
    /// Relative to the output directory.
    pub name: String,
    /// Relative to the working directory, for collected changes.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub change: Option<Change>,
    pub size: u64,
    pub xxh3: String,
}

/// A finished task. The worker writes it last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecManifest {
    pub idx: u32,
    pub files: Vec<OutputFile>,
    /// Files under the working directory the command deleted.
    #[serde(default)]
    pub deleted: Vec<String>,
    /// The command's exit code (-1 if a signal ended it).
    pub exit: i32,
    #[serde(default)]
    pub stdout: Vec<u8>,
    #[serde(default)]
    pub stderr: Vec<u8>,
}

fn substitute(argv: &[String], input: Option<&Path>, output: Option<&Path>) -> Vec<OsString> {
    argv.iter()
        .map(|a| match (a.as_str(), input, output) {
            ("{input}", Some(p), _) | ("{output}", _, Some(p)) => p.as_os_str().to_os_string(),
            _ => OsString::from(a),
        })
        .collect()
}

fn command(argv: &[OsString], cwd: &Path, env: &[(String, String)]) -> Result<Command, TaskError> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| TaskError::failed(FailureClass::Deterministic, "the command is empty"))?;
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    for (k, v) in env {
        cmd.env(k, v);
    }
    Ok(cmd)
}

/// `ffmpeg exited with 1: <stderr, or stdout>`.
fn failed(program: &str, out: &crate::process::Output) -> String {
    let how = match out.status.code() {
        Some(code) => format!("{program} exited with {code}"),
        None => format!("{program} was killed ({})", out.status),
    };
    let text = if out.stderr.trim_ascii().is_empty() {
        &out.stdout
    } else {
        &out.stderr
    };
    let text = String::from_utf8_lossy(text);
    match text.trim() {
        "" => how,
        t => format!("{how}: {t}"),
    }
}

fn tool_error(e: ToolError) -> TaskError {
    match e {
        ToolError::Cancelled => TaskError::Cancelled,
        ToolError::Spawn { source, program }
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            TaskError::failed(
                FailureClass::Capability,
                format!("could not run {program}: {source}"),
            )
        }
        e => TaskError::failed(FailureClass::Transient, e.to_string()),
    }
}

fn io_error(what: &str, path: &Path, e: io::Error) -> TaskError {
    TaskError::failed(FailureClass::Transient, format!("{what} {}: {e}", path.display()))
}

/// xxh3-128 of a file, as 32 hex digits.
pub fn hash_file(path: &Path) -> io::Result<(u64, String)> {
    xdis_zip::hash_file(path)
}

type Snapshot = BTreeMap<PathBuf, (u64, i64, u64)>;

/// Every regular file under `root`: size, mtime and inode.
fn snapshot(root: &Path) -> io::Result<Snapshot> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if kind.is_file() {
                let meta = entry.metadata()?;
                let rel = entry.path().strip_prefix(root).expect("under root").to_path_buf();
                files.insert(
                    rel,
                    (
                        meta.len(),
                        meta.mtime_nsec() + meta.mtime() * 1_000_000_000,
                        meta.ino(),
                    ),
                );
            }
        }
    }
    Ok(files)
}

fn utf8(path: &Path) -> Result<String, TaskError> {
    path.to_str().map(str::to_string).ok_or_else(|| {
        TaskError::failed(
            FailureClass::Deterministic,
            format!("not a UTF-8 path: {}", path.display()),
        )
    })
}

/// Runs one task: the command in `input_dir`, then `verify`, then collects what `spec` asks for
/// into `output_dir` with a manifest.
pub fn execute(
    spec: &ExecSpec,
    input_dir: &Path,
    output_dir: &Path,
    cancel: &CancelToken,
) -> Result<ExecManifest, TaskError> {
    let input = spec.input.as_ref().map(|i| input_dir.join(i));
    let output = spec.output.as_ref().map(|o| output_dir.join(o));
    if let Some(i) = &input {
        if !i.is_file() {
            return Err(TaskError::failed(
                FailureClass::Transient,
                format!("the input is missing: {}", i.display()),
            ));
        }
    }
    let before = match spec.collect {
        Collect::Changes => Some(snapshot(input_dir).map_err(|e| io_error("list", input_dir, e))?),
        _ => None,
    };
    let argv = substitute(&spec.argv, input.as_deref(), output.as_deref());
    let out = run_unchecked(&mut command(&argv, input_dir, &spec.env)?, cancel).map_err(tool_error)?;
    let exit = out.status.code().unwrap_or(-1);
    if spec.fail_on_exit && !out.status.success() {
        return Err(TaskError::failed(
            FailureClass::Deterministic,
            failed(&spec.argv[0], &out),
        ));
    }
    if let Some(verify) = &spec.verify {
        let argv = substitute(verify, input.as_deref(), output.as_deref());
        let v = run_unchecked(&mut command(&argv, input_dir, &spec.env)?, cancel).map_err(tool_error)?;
        if !v.status.success() {
            return Err(TaskError::failed(
                FailureClass::Deterministic,
                format!("verify: {}", failed(&verify[0], &v)),
            ));
        }
    }
    let mut files = Vec::new();
    let mut deleted = Vec::new();
    match spec.collect {
        Collect::Nothing => {}
        Collect::Output => {
            let (name, path) = (spec.output.clone(), output.clone());
            let (Some(name), Some(path)) = (name, path) else {
                return Err(TaskError::failed(
                    FailureClass::Deterministic,
                    "the job names no output",
                ));
            };
            let meta = path.metadata().map_err(|_| {
                TaskError::failed(
                    FailureClass::Deterministic,
                    format!("{} did not write {name}", spec.argv[0]),
                )
            })?;
            let (_, xxh3) = hash_file(&path).map_err(|e| io_error("hash", &path, e))?;
            files.push(OutputFile {
                name,
                path: None,
                change: None,
                size: meta.len(),
                xxh3,
            });
        }
        Collect::Changes => {
            let before = before.expect("taken");
            let after = snapshot(input_dir).map_err(|e| io_error("list", input_dir, e))?;
            for (rel, state) in &after {
                let change = match before.get(rel) {
                    None => Change::New,
                    Some(old) if old != state => Change::Changed,
                    Some(_) => continue,
                };
                let src = input_dir.join(rel);
                let name = Path::new(CHANGES_DIR).join(rel);
                let dst = output_dir.join(&name);
                fs::create_dir_all(dst.parent().expect("has a parent"))
                    .map_err(|e| io_error("create", &dst, e))?;
                fs::rename(&src, &dst).map_err(|e| io_error("collect", &src, e))?;
                let (size, xxh3) = hash_file(&dst).map_err(|e| io_error("hash", &dst, e))?;
                files.push(OutputFile {
                    name: utf8(&name)?,
                    path: Some(utf8(rel)?),
                    change: Some(change),
                    size,
                    xxh3,
                });
            }
            for rel in before.keys().filter(|r| !after.contains_key(*r)) {
                deleted.push(utf8(rel)?);
            }
        }
    }
    let manifest = ExecManifest {
        idx: spec.idx,
        files,
        deleted,
        exit,
        stdout: out.stdout,
        stderr: out.stderr,
    };
    let tmp = output_dir.join(format!("{MANIFEST_FILE}.tmp"));
    let json = serde_json::to_vec(&manifest).expect("a manifest serializes");
    fs::write(&tmp, json).map_err(|e| io_error("write", &tmp, e))?;
    fs::rename(&tmp, output_dir.join(MANIFEST_FILE)).map_err(|e| io_error("write", &tmp, e))?;
    Ok(manifest)
}

/// The coordinator's check of a task's output directory: the manifest is there, and every file it
/// names has the size it says (the hash is checked when the file is published).
pub fn check_output(output_dir: &Path, spec: &ExecSpec) -> Result<ExecManifest, String> {
    let path = output_dir.join(MANIFEST_FILE);
    let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let manifest: ExecManifest =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if manifest.idx != spec.idx {
        return Err(format!("{} belongs to another task", path.display()));
    }
    for f in &manifest.files {
        let p = output_dir.join(&f.name);
        match p.symlink_metadata() {
            Ok(m) if m.is_file() && m.len() == f.size => {}
            Ok(_) => return Err(format!("{} does not match its manifest", p.display())),
            Err(e) => return Err(format!("{}: {e}", p.display())),
        }
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(argv: &[&str], collect: Collect) -> ExecSpec {
        ExecSpec {
            idx: 0,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            verify: None,
            input: Some("a b.txt".into()),
            input_size: 5,
            output: Some("out.txt".into()),
            env: vec![("XDIS_TEST_VAR".into(), "set".into())],
            collect,
            path: None,
            fail_on_exit: true,
        }
    }

    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let (i, o) = (t.path().join("in"), t.path().join("out"));
        fs::create_dir_all(&i).unwrap();
        fs::create_dir_all(&o).unwrap();
        fs::write(i.join("a b.txt"), "hello").unwrap();
        (t, i, o)
    }

    #[test]
    fn output_is_collected_and_checked() {
        let (_t, i, o) = dirs();
        let s = spec(
            &[
                "sh",
                "-c",
                "tr a-z A-Z < \"$1\" > \"$2\"; echo \"$XDIS_TEST_VAR\"",
                "sh",
                "{input}",
                "{output}",
            ],
            Collect::Output,
        );
        let m = execute(&s, &i, &o, &CancelToken::new()).unwrap();
        assert_eq!(fs::read_to_string(o.join("out.txt")).unwrap(), "HELLO");
        assert_eq!(m.files.len(), 1);
        assert_eq!(m.files[0].size, 5);
        assert_eq!(m.stdout, b"set\n");
        assert_eq!(check_output(&o, &s).unwrap(), m);
        fs::write(o.join("out.txt"), "HELLO!").unwrap();
        assert!(check_output(&o, &s).is_err());
    }

    #[test]
    fn failures_are_classed() {
        let (_t, i, o) = dirs();
        let fails = spec(&["sh", "-c", "echo bad >&2; exit 3"], Collect::Output);
        match execute(&fails, &i, &o, &CancelToken::new()) {
            Err(TaskError::Failed { class, message }) => {
                assert_eq!(class, FailureClass::Deterministic);
                assert_eq!(message, "sh exited with 3: bad");
            }
            other => panic!("{other:?}"),
        }
        let missing = spec(&["/nonexistent/tool", "{input}"], Collect::Output);
        assert!(matches!(
            execute(&missing, &i, &o, &CancelToken::new()),
            Err(TaskError::Failed {
                class: FailureClass::Capability,
                ..
            })
        ));
        let mut verify = spec(&["cp", "{input}", "{output}"], Collect::Output);
        verify.verify = Some(vec!["sh".into(), "-c".into(), "exit 1".into()]);
        assert!(matches!(
            execute(&verify, &i, &o, &CancelToken::new()),
            Err(TaskError::Failed { message, .. }) if message == "verify: sh exited with 1"
        ));
        // Without fail_on_exit, the exit code is reported.
        let mut reported = spec(&["sh", "-c", "exit 4"], Collect::Nothing);
        reported.fail_on_exit = false;
        assert_eq!(execute(&reported, &i, &o, &CancelToken::new()).unwrap().exit, 4);
    }

    #[test]
    fn changes_are_new_and_changed_files_and_deletions() {
        let (_t, i, o) = dirs();
        fs::create_dir_all(i.join("sub")).unwrap();
        fs::write(i.join("sub/keep"), "same").unwrap();
        fs::write(i.join("gone"), "x").unwrap();
        let mut s = spec(
            &[
                "sh",
                "-c",
                "echo more >> 'a b.txt'; mkdir -p new; echo n > new/file; rm gone",
            ],
            Collect::Changes,
        );
        s.fail_on_exit = false;
        let m = execute(&s, &i, &o, &CancelToken::new()).unwrap();
        let got: Vec<(String, Option<String>, Option<Change>)> = m
            .files
            .iter()
            .map(|f| (f.name.clone(), f.path.clone(), f.change.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "files/a b.txt".into(),
                    Some("a b.txt".into()),
                    Some(Change::Changed)
                ),
                (
                    "files/new/file".into(),
                    Some("new/file".into()),
                    Some(Change::New)
                ),
            ]
        );
        assert_eq!(m.deleted, vec!["gone".to_string()]);
        assert_eq!(fs::read_to_string(o.join("files/new/file")).unwrap(), "n\n");
        check_output(&o, &s).unwrap();
    }
}
