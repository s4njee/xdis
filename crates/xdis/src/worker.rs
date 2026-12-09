//! `xdis worker --stdio` (plan.md E3): runs tasks for one coordinator session, speaking the control
//! protocol on stdin and stdout. Diagnostics go to stderr, which the coordinator forwards.
//!
//! The worker never outlives its session (E3.2): EOF on stdin, a broken stdout, `abort`, SIGTERM,
//! SIGHUP or SIGINT each cancel every task (killing its process group), delete this session's
//! scratch, and exit within 3 s.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, TryLockError};
use std::io::{self, BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use serde_json::Value;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use xdis_jobs::comics::{execute_chunk, Tools};
use xdis_jobs::exec::ExecSpec;
use xdis_jobs::{CancelToken, TaskError};
use xdis_proto::{decode, encode, FromWorker, ToWorker, HEARTBEAT_SECS, PROTOCOL_VERSION, STATS_SECS};

/// How long a stopping worker waits for its tasks to return after cancelling them.
const STOP_GRACE: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone)]
pub struct WorkerArgs {
    pub slots: u32,
    /// Scratch root for remote workers; the local worker reads and writes staging directly.
    pub scratch: Option<PathBuf>,
    /// This host's xs-rs, whose version goes into the fingerprint.
    pub xs_rs: Option<PathBuf>,
    /// The run's job, which decides what the fingerprint covers.
    pub job: String,
    /// The tools an `exec` job names (E9.1).
    pub tools: Vec<String>,
}

/// How often the worker checks whether its fingerprint changed (E8.5): `$XDIS_FINGERPRINT_INTERVAL`
/// seconds, or 10 minutes.
fn fingerprint_interval() -> Duration {
    let secs = std::env::var("XDIS_FINGERPRINT_INTERVAL")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|s| *s > 0.0)
        .unwrap_or(600.0);
    Duration::from_secs_f64(secs)
}

enum Input {
    Line(String),
    Eof,
    Signal(i32),
    /// The fingerprint changed since the last one sent.
    Fingerprint(Value),
    Ended {
        task_id: i64,
        epoch: i64,
        result: Result<Value, TaskError>,
    },
}

/// Writes protocol lines. A failed write means the coordinator is gone.
#[derive(Clone)]
struct Out(Arc<Mutex<BufWriter<io::Stdout>>>);

impl Out {
    fn send(&self, msg: &FromWorker) -> io::Result<()> {
        let mut out = self.0.lock().expect("stdout lock");
        writeln!(out, "{}", encode(msg))?;
        out.flush()
    }
}

#[derive(Clone)]
struct Task {
    epoch: i64,
    job: String,
    /// The `exec` job's spec; comics reads `task.json` from the input directory instead.
    spec: serde_json::Value,
    input_dir: PathBuf,
    output_dir: PathBuf,
}

struct Scratch {
    _lock: File,
    session_dir: PathBuf,
}

/// Takes `<scratch>/<run>/worker.lock`, so one worker per host serves a run, and deletes what other
/// sessions of the run left behind.
fn open_scratch(root: &Path, run_id: &str, session_id: &str) -> anyhow::Result<Scratch> {
    let run_dir = root.join(run_id);
    fs::create_dir_all(&run_dir).with_context(|| format!("create {}", run_dir.display()))?;
    let lock_path = run_dir.join("worker.lock");
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => bail!("another worker is serving run {run_id} on this host"),
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("lock {}", lock_path.display()))
        }
    }
    for entry in fs::read_dir(&run_dir)?.flatten() {
        if entry.file_name() != "worker.lock" && entry.file_name() != session_id {
            let _ = fs::remove_dir_all(entry.path()).or_else(|_| fs::remove_file(entry.path()));
        }
    }
    let session_dir = run_dir.join(session_id);
    fs::create_dir_all(&session_dir)?;
    Ok(Scratch {
        _lock: lock,
        session_dir,
    })
}

fn run_task(
    tools: &Tools,
    task: &Task,
    cancel: &CancelToken,
    progress: impl FnMut(usize, usize),
) -> Result<Value, TaskError> {
    let io_err = |what: &str, e: io::Error| {
        TaskError::failed(
            xdis_jobs::FailureClass::Transient,
            format!("{what} {}: {e}", task.output_dir.display()),
        )
    };
    match fs::remove_dir_all(&task.output_dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_err("clear", e)),
        _ => {}
    }
    fs::create_dir_all(&task.output_dir).map_err(|e| io_err("create", e))?;
    match task.job.as_str() {
        crate::comics::JOB => {
            let manifest = execute_chunk(tools, &task.input_dir, &task.output_dir, cancel, progress)?;
            Ok(serde_json::to_value(manifest).expect("manifest serializes"))
        }
        xdis_jobs::exec::JOB => {
            let spec: ExecSpec = serde_json::from_value(task.spec.clone()).map_err(|e| {
                TaskError::failed(
                    xdis_jobs::FailureClass::Deterministic,
                    format!("bad exec spec: {e}"),
                )
            })?;
            let manifest = xdis_jobs::exec::execute(&spec, &task.input_dir, &task.output_dir, cancel)?;
            Ok(serde_json::to_value(manifest).expect("manifest serializes"))
        }
        other => Err(TaskError::failed(
            xdis_jobs::FailureClass::Capability,
            format!("this worker cannot run {other:?} tasks"),
        )),
    }
}

/// Bytes available to this user, and the size, of the filesystem holding `dir` (E9.2).
/// `XDIS_TEST_SCRATCH_SPACE_FILE` names a file holding "free total" to report instead.
fn scratch_space(dir: &Path) -> Option<(u64, u64)> {
    if let Some(path) = std::env::var_os("XDIS_TEST_SCRATCH_SPACE_FILE") {
        let text = fs::read_to_string(path).ok()?;
        let mut numbers = text.split_whitespace().filter_map(|n| n.parse().ok());
        return Some((numbers.next()?, numbers.next()?));
    }
    let st = nix::sys::statvfs::statvfs(dir).ok()?;
    let block = st.fragment_size() as u64;
    Some((st.blocks_available() as u64 * block, st.blocks() as u64 * block))
}

fn load1() -> f64 {
    fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(0.0)
}

pub fn main(args: WorkerArgs) -> anyhow::Result<u8> {
    let out = Out(Arc::new(Mutex::new(BufWriter::new(io::stdout()))));
    let (tx, rx) = mpsc::channel::<Input>();
    {
        let tx = tx.clone();
        thread::spawn(move || {
            for line in io::stdin().lock().lines() {
                match line {
                    Ok(line) if line.trim().is_empty() => {}
                    Ok(line) => {
                        if tx.send(Input::Line(line)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(Input::Eof);
        });
    }
    let mut signals = Signals::new([SIGTERM, SIGHUP, SIGINT]).context("install signal handlers")?;
    {
        let tx = tx.clone();
        thread::spawn(move || {
            for sig in signals.forever() {
                let _ = tx.send(Input::Signal(sig));
            }
        });
    }

    // The session starts with `hello`.
    let (run_id, session_id) = match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(Input::Line(line)) => match decode::<ToWorker>(&line) {
            Ok(ToWorker::Hello {
                proto,
                run_id,
                session_id,
            }) if proto == PROTOCOL_VERSION => (run_id, session_id),
            Ok(other) => bail!("expected hello, got {other:?}"),
            Err(e) => bail!("{e}"),
        },
        _ => bail!("no hello from the coordinator"),
    };
    let scratch = match &args.scratch {
        Some(root) => match open_scratch(root, &run_id, &session_id) {
            Ok(s) => Some(s),
            Err(e) => {
                let _ = out.send(&FromWorker::Bye {
                    reason: format!("{e:#}"),
                });
                return Err(e);
            }
        },
        None => None,
    };
    // The fingerprint (E8.1), calibration included: a few seconds at most.
    let tools = Tools::from_env();
    let work = match &scratch {
        Some(s) => s.session_dir.join("xdis-calibration"),
        None => std::env::temp_dir().join(format!("xdis-calibration-{}", std::process::id())),
    };
    let profile = crate::fingerprint::Profile::for_job(&args.job, &args.tools);
    let fingerprint = crate::fingerprint::collect(&profile, args.xs_rs.as_deref(), &work);
    {
        // E8.5: recheck the cheap part now and then, and the whole fingerprint when that changed.
        let (profile, xs_rs, tx) = (profile.clone(), args.xs_rs.clone(), tx.clone());
        let mut last_id = fingerprint.id.clone();
        let mut last_state = crate::fingerprint::cheap_state(&profile, xs_rs.as_deref());
        let interval = fingerprint_interval();
        thread::spawn(move || loop {
            thread::sleep(interval);
            let state = crate::fingerprint::cheap_state(&profile, xs_rs.as_deref());
            if state == last_state {
                continue;
            }
            last_state = state;
            let fp = crate::fingerprint::collect(&profile, xs_rs.as_deref(), &work);
            if fp.id != last_id {
                last_id = fp.id.clone();
                if tx.send(Input::Fingerprint(fp.to_json())).is_err() {
                    return;
                }
            }
        });
    }
    out.send(&FromWorker::HelloAck {
        proto: PROTOCOL_VERSION,
        xdis_version: env!("CARGO_PKG_VERSION").into(),
        slots: args.slots,
        scratch_root: scratch.as_ref().map(|s| s.session_dir.display().to_string()),
        fingerprint: fingerprint.to_json(),
    })?;

    let mut slots = args.slots as usize;
    // Threads kept free beside the slots (the local worker leaves two for packing and the rest),
    // kept when the worker is given other cores.
    let spare = crate::cpus::allowed()
        .map_or(0, |cpus| cpus.len())
        .saturating_sub(slots);
    let mut queue: VecDeque<(i64, Task)> = VecDeque::new();
    let mut running: HashMap<i64, (i64, CancelToken)> = HashMap::new();
    // Every task this session started, until `release`: its scratch directories.
    let mut known: HashMap<i64, Task> = HashMap::new();
    let mut draining = false;
    // The first heartbeat goes out at once: it tells the coordinator how much scratch space there is (E9.2).
    let mut next_heartbeat = Instant::now();
    // Host samples for the live view, every STATS_SECS.
    let mut host = crate::host::HostSampler::new("/");
    let mut next_stats = Instant::now() + Duration::from_secs(STATS_SECS);
    let stop_reason = loop {
        // Start queued tasks while slots are free.
        while !draining && running.len() < slots {
            let Some((task_id, task)) = queue.pop_front() else {
                break;
            };
            let cancel = CancelToken::new();
            running.insert(task_id, (task.epoch, cancel.clone()));
            if out
                .send(&FromWorker::TaskStarted {
                    task_id,
                    epoch: task.epoch,
                })
                .is_err()
            {
                break;
            }
            known.insert(task_id, task.clone());
            spawn_task(&tools, task_id, task, cancel, &out, &tx);
        }
        // A remote worker keeps its outputs until the coordinator has pulled them and said
        // `release`, because exiting deletes this session's scratch.
        if draining && running.is_empty() && (scratch.is_none() || known.is_empty()) {
            break "drained".to_string();
        }
        let timeout = next_heartbeat
            .min(next_stats)
            .saturating_duration_since(Instant::now());
        let input = match rx.recv_timeout(timeout) {
            Ok(input) => input,
            Err(RecvTimeoutError::Timeout) if Instant::now() < next_heartbeat => {
                next_stats = Instant::now() + Duration::from_secs(STATS_SECS);
                if let Some(stats) = host.sample() {
                    if out.send(&FromWorker::Host(Box::new(stats))).is_err() {
                        break "the coordinator's channel broke".into();
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {
                next_heartbeat = Instant::now() + Duration::from_secs(HEARTBEAT_SECS);
                let busy = running.len() as u32;
                let space = scratch.as_ref().and_then(|s| scratch_space(&s.session_dir));
                let heartbeat = FromWorker::Heartbeat {
                    busy,
                    load1: load1(),
                    scratch_free: space.map(|s| s.0),
                    scratch_total: space.map(|s| s.1),
                };
                if out.send(&heartbeat).is_err() {
                    break "the coordinator's channel broke".into();
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break "internal channel closed".into(),
        };
        let sent = match input {
            Input::Eof => break "the coordinator closed the channel".into(),
            Input::Signal(sig) => break format!("signal {sig}"),
            Input::Fingerprint(fingerprint) => out.send(&FromWorker::FingerprintChanged { fingerprint }),
            Input::Ended {
                task_id,
                epoch,
                result,
            } => {
                running.remove(&task_id);
                let msg = match result {
                    Ok(manifest) => FromWorker::TaskDone {
                        task_id,
                        epoch,
                        manifest,
                    },
                    Err(TaskError::Cancelled) => FromWorker::TaskFailed {
                        task_id,
                        epoch,
                        class: "transient".into(),
                        error: "cancelled".into(),
                    },
                    Err(TaskError::Failed { class, message }) => FromWorker::TaskFailed {
                        task_id,
                        epoch,
                        class: class.as_str().into(),
                        error: message,
                    },
                };
                out.send(&msg)
            }
            Input::Line(line) => match decode::<ToWorker>(&line) {
                Err(e) => break format!("protocol error: {e}"),
                Ok(ToWorker::Hello { .. }) => break "protocol error: a second hello".into(),
                // A comics chunk's spec is also in its input directory (`task.json`); an exec
                // task's is only in the message.
                Ok(ToWorker::RunTask {
                    task_id,
                    epoch,
                    job,
                    spec,
                    input_dir,
                    output_dir,
                }) => {
                    let task = Task {
                        epoch,
                        job,
                        spec,
                        input_dir: input_dir.into(),
                        output_dir: output_dir.into(),
                    };
                    if draining {
                        out.send(&FromWorker::TaskFailed {
                            task_id,
                            epoch,
                            class: "transient".into(),
                            error: "not started: the worker is draining".into(),
                        })
                    } else {
                        queue.retain(|(id, _)| *id != task_id);
                        queue.push_back((task_id, task));
                        Ok(())
                    }
                }
                Ok(ToWorker::CancelTask { task_id, epoch }) => {
                    if let Some((e, cancel)) = running.get(&task_id) {
                        if *e == epoch {
                            cancel.cancel();
                        }
                        Ok(())
                    } else if let Some(pos) = queue
                        .iter()
                        .position(|(id, t)| *id == task_id && t.epoch == epoch)
                    {
                        queue.remove(pos);
                        out.send(&FromWorker::TaskFailed {
                            task_id,
                            epoch,
                            class: "transient".into(),
                            error: "cancelled".into(),
                        })
                    } else {
                        Ok(())
                    }
                }
                Ok(ToWorker::Release { task_ids }) => {
                    for id in task_ids {
                        if let (Some(task), Some(scratch)) = (known.remove(&id), &scratch) {
                            for dir in [&task.input_dir, &task.output_dir] {
                                if dir.starts_with(&scratch.session_dir) {
                                    let _ = fs::remove_dir_all(dir);
                                }
                            }
                        }
                    }
                    Ok(())
                }
                Ok(ToWorker::SetCores { cores }) => {
                    let msg = match set_cores(cores as usize, spare) {
                        Ok((cores, cpus, n)) => {
                            slots = n;
                            FromWorker::Cores {
                                cores,
                                cpus,
                                slots: n as u32,
                                error: None,
                            }
                        }
                        Err(e) => FromWorker::Cores {
                            cores,
                            cpus: Vec::new(),
                            slots: slots as u32,
                            error: Some(format!("{e:#}")),
                        },
                    };
                    out.send(&msg)
                }
                Ok(ToWorker::Drain) => {
                    draining = true;
                    let mut result = Ok(());
                    for (task_id, task) in queue.drain(..) {
                        result = result.and(out.send(&FromWorker::TaskFailed {
                            task_id,
                            epoch: task.epoch,
                            class: "transient".into(),
                            error: "not started: the worker is draining".into(),
                        }));
                    }
                    result
                }
                Ok(ToWorker::Abort) => break "aborted by the coordinator".into(),
                Ok(ToWorker::Ping) => Ok(()),
            },
        };
        if sent.is_err() {
            break "the coordinator's channel broke".into();
        }
    };

    // Stop: cancel everything, give the tasks a moment to kill their process groups, clean up.
    for (_, cancel) in running.values() {
        cancel.cancel();
    }
    let deadline = Instant::now() + STOP_GRACE;
    while !running.is_empty() {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Input::Ended { task_id, .. }) => {
                running.remove(&task_id);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    if let Some(s) = &scratch {
        let _ = fs::remove_dir_all(&s.session_dir);
    }
    let _ = out.send(&FromWorker::Bye {
        reason: stop_reason.clone(),
    });
    if !matches!(
        stop_reason.as_str(),
        "drained" | "the coordinator closed the channel" | "aborted by the coordinator"
    ) {
        eprintln!("worker stopping: {stop_reason}");
    }
    Ok(0)
}

fn spawn_task(tools: &Tools, task_id: i64, task: Task, cancel: CancelToken, out: &Out, tx: &Sender<Input>) {
    let (tools, out, tx) = (tools.clone(), out.clone(), tx.clone());
    let epoch = task.epoch;
    thread::spawn(move || {
        let progress = |done: usize, total: usize| {
            let _ = out.send(&FromWorker::TaskProgress {
                task_id,
                epoch,
                done: done as u32,
                total: total as u32,
            });
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_task(&tools, &task, &cancel, progress)
        }))
        .unwrap_or_else(|_| {
            Err(TaskError::failed(
                xdis_jobs::FailureClass::Transient,
                "the task panicked",
            ))
        });
        let _ = tx.send(Input::Ended {
            task_id,
            epoch,
            result,
        });
    });
}

/// Moves this worker and its encoders to `cores` of the machine's physical cores. Returns the
/// cores, their CPUs, and the slots that fit them: their threads less `spare`, at least one.
fn set_cores(cores: usize, spare: usize) -> anyhow::Result<(u32, Vec<u16>, usize)> {
    let (cpus, total) = crate::cpus::choose_of_all(cores)?;
    crate::cpus::pin_tree(&cpus)?;
    let slots = cpus.len().saturating_sub(spare).max(1);
    Ok((
        cores.clamp(1, total) as u32,
        cpus.iter().filter_map(|&c| u16::try_from(c).ok()).collect(),
        slots,
    ))
}
