//! The coordinator's end of a worker session (plan.md E3, E5.2): the worker process (or the ssh
//! client that runs it remotely), its control channel, and a thread that turns its stdout into
//! events. The process runs in its own process group, so the terminal's Ctrl-C reaches only the
//! coordinator (E7.2). A remote worker sees its stdin close when the ssh client exits or the link
//! drops, and stops itself (E3.2).

use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use xdis_proto::{decode, encode, FromWorker, ToWorker, PROTOCOL_VERSION};

/// What a session's reader thread reports.
#[derive(Debug)]
pub enum SessionEvent {
    Message(FromWorker),
    /// A line the worker wrote on stderr.
    Stderr(String),
    /// The channel closed or broke; nothing more will arrive.
    Gone(String),
}

pub struct Session {
    pub id: String,
    pub worker: String,
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    /// Set by `hello_ack`.
    pub slots: Option<u32>,
    pub last_seen: Instant,
    /// When the reader thread last received a line. Unlike `last_seen`, it keeps time while the
    /// coordinator's loop is blocked (on a slow disk, say), so a stall there does not make a
    /// healthy worker look lost.
    heard: Arc<Mutex<Instant>>,
    pub started: Instant,
    pub gone: bool,
}

impl Session {
    /// Starts `xdis worker --stdio` on this host. `xs_rs` is reported in its fingerprint; `extra`
    /// names the job (`Job::worker_args`).
    pub fn local_command(
        slots: usize,
        xs_rs: Option<&std::path::Path>,
        extra: &[String],
    ) -> io::Result<Command> {
        let mut cmd = Command::new(crate::paths::xdis_executable()?);
        cmd.args(["worker", "--stdio", "--slots", &slots.to_string()]);
        cmd.args(extra);
        if let Some(xs) = xs_rs {
            cmd.arg("--xs-rs").arg(xs);
        }
        Ok(cmd)
    }

    /// Starts the worker command (`xdis worker --stdio`, here or through ssh) and says hello.
    /// `on_event` runs on the reader thread for every message, then once with `Gone`.
    pub fn spawn(
        mut command: Command,
        worker: &str,
        run_id: &str,
        session_id: &str,
        on_event: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> io::Result<Session> {
        let on_event = Arc::new(on_event);
        let on_stderr = on_event.clone();
        let heard = Arc::new(Mutex::new(Instant::now()));
        let heard_by_reader = heard.clone();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        thread::spawn(move || {
            let mut reason = "the worker closed its channel".to_string();
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(line) if line.trim().is_empty() => {}
                    Ok(line) => match decode::<FromWorker>(&line) {
                        Ok(msg) => {
                            *heard_by_reader.lock().expect("heard lock") = Instant::now();
                            on_event(SessionEvent::Message(msg))
                        }
                        Err(e) => {
                            reason = format!("protocol error: {e}");
                            break;
                        }
                    },
                    Err(e) => {
                        reason = format!("read from the worker: {e}");
                        break;
                    }
                }
            }
            on_event(SessionEvent::Gone(reason));
        });
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                on_stderr(SessionEvent::Stderr(line));
            }
        });
        let mut session = Session {
            id: session_id.to_string(),
            worker: worker.to_string(),
            stdin: child.stdin.take().map(BufWriter::new),
            child,
            slots: None,
            last_seen: Instant::now(),
            heard,
            started: Instant::now(),
            gone: false,
        };
        session.send(&ToWorker::Hello {
            proto: PROTOCOL_VERSION,
            run_id: run_id.to_string(),
            session_id: session_id.to_string(),
        })?;
        Ok(session)
    }

    /// How long since the worker last sent anything, as of `now`.
    pub fn quiet(&self, now: Instant) -> Duration {
        let heard = *self.heard.lock().expect("heard lock");
        now.saturating_duration_since(heard.max(self.last_seen))
    }

    pub fn send(&mut self, msg: &ToWorker) -> io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::BrokenPipe))?;
        writeln!(stdin, "{}", encode(msg))?;
        stdin.flush()
    }

    /// Closes the channel: the worker treats EOF as `abort`.
    pub fn close(&mut self) {
        self.stdin = None;
    }

    pub fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    /// Stops the worker: closes its channel, which makes it cancel its tasks (killing each task's
    /// process group) and exit, and waits up to [`STOP_WAIT`]. A worker still alive then has its
    /// own process group killed. That cannot reach encoders it started (each has its own group),
    /// which is why the graceful path comes first.
    pub fn stop(&mut self) {
        self.close();
        let deadline = Instant::now() + STOP_WAIT;
        while !self.exited() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if !self.exited() {
            let _ = killpg(Pid::from_raw(self.child.id() as i32), Signal::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

/// How long [`Session::stop`] waits for a worker to exit on its own (it promises 3 s, E3.2).
pub const STOP_WAIT: Duration = Duration::from_secs(4);

impl Drop for Session {
    fn drop(&mut self) {
        if !self.exited() {
            self.stop();
        }
    }
}
