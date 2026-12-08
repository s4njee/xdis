//! Running tools as cancellable child processes. Each child leads its own process group, so a
//! cancel kills it together with anything it started (plan.md E2.4, E7).

use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;

use crate::CancelToken;

/// How often a waiting call looks at its cancel token.
const POLL: Duration = Duration::from_millis(25);

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// stdout followed by stderr, as text.
    pub fn combined(&self) -> String {
        let mut all = self.stdout.clone();
        all.extend_from_slice(&self.stderr);
        String::from_utf8_lossy(&all).into_owned()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("could not run {program}: {source}")]
    Spawn { program: String, source: io::Error },
    /// The message matches czbtoavif's: `<program> exited <status>` and then stderr, or stdout if
    /// stderr is empty.
    #[error("{0}")]
    Failed(String),
    #[error("cancelled")]
    Cancelled,
}

/// Runs `cmd` to completion with stdin closed and its output captured. A non-zero exit is an
/// error. When `cancel` fires, the child's whole process group is killed and `Cancelled` returned.
pub fn run(cmd: &mut Command, cancel: &CancelToken) -> Result<Output, ToolError> {
    let program = program_name(cmd.get_program());
    let output = run_unchecked(cmd, cancel)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let message = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(ToolError::Failed(format!(
            "{program} exited {}\n{message}",
            output.status
        )));
    }
    Ok(output)
}

/// Like [`run`], but returns the output whatever the exit status.
pub fn run_unchecked(cmd: &mut Command, cancel: &CancelToken) -> Result<Output, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let program = program_name(cmd.get_program());
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|source| ToolError::Spawn { program, source })?;
    let pgid = Pid::from_raw(child.id() as i32);
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let (tx, rx) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let _ = tx.send(child.wait());
    });
    let status = loop {
        match rx.recv_timeout(POLL) {
            Ok(status) => break status,
            Err(mpsc::RecvTimeoutError::Timeout) if cancel.is_cancelled() => {
                let _ = killpg(pgid, Signal::SIGKILL);
                let _ = rx.recv();
                let _ = waiter.join();
                let _ = (stdout.join(), stderr.join());
                return Err(ToolError::Cancelled);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(io::Error::other("the process waiter stopped"));
            }
        }
    };
    let _ = waiter.join();
    // The group is not killed after a normal exit: the child is reaped, so its id may already
    // belong to someone else. The tools xdis runs do not leave children behind.
    let status = status.map_err(|e| ToolError::Failed(format!("wait for child: {e}")))?;
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

fn program_name(program: &OsStr) -> String {
    program.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn captures_output_and_status() {
        let out = run(&mut sh("echo out; echo err >&2"), &CancelToken::new()).unwrap();
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.combined(), "out\nerr\n");
        match run(&mut sh("echo bad >&2; exit 3"), &CancelToken::new()) {
            Err(ToolError::Failed(m)) => {
                assert!(m.starts_with("sh exited exit status: 3\n"), "{m}");
                assert!(m.ends_with("bad"), "{m}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn missing_program_is_a_spawn_error() {
        let err = run(&mut Command::new("/nonexistent/xdis-tool"), &CancelToken::new()).unwrap_err();
        assert!(
            matches!(err, ToolError::Spawn { ref source, .. } if source.kind() == io::ErrorKind::NotFound)
        );
    }

    #[test]
    fn cancel_kills_the_whole_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("grandchild-survived");
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            c2.cancel();
        });
        let started = Instant::now();
        // The grandchild would write the marker after 1 s if it were not killed with its group.
        let script = format!("(sleep 1; touch '{}') & sleep 30", marker.display());
        let err = run(&mut sh(&script), &cancel).unwrap_err();
        t.join().unwrap();
        assert!(matches!(err, ToolError::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(1500));
        assert!(!marker.exists(), "the grandchild outlived the cancel");
    }
}
