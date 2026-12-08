//! `xdis doctor` (plan.md E8.4, E10.3): reaches every worker, shows its fingerprint and how it
//! differs from the first worker's (normally the local one, which becomes a run's baseline), and
//! sends one file to each ssh worker and back.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use xdis_jobs::CancelToken;
use xdis_proto::{FromWorker, ToWorker};
use xdis_transport::{Outcome, TaskDirs, Transport, XsRsTransport};

use crate::comics::{WorkerSpec, WorkerSpecKind};
use crate::fingerprint::{self, Fingerprint, Severity};
use crate::remote::{deploy, sh_path, sh_quote, worker_script, DeploySource, Ssh};
use crate::session::{Session, SessionEvent};

/// How long a worker may take to answer `hello` (it runs the calibration first).
const HELLO_WAIT: Duration = Duration::from_secs(180);
const PROBE_BYTES: usize = 64 * 1024;

pub struct Options {
    pub workers: Vec<WorkerSpec>,
    /// The coordinator's xs-rs.
    pub xs_rs: PathBuf,
    pub state_dir: PathBuf,
}

/// What one worker answered.
struct Report {
    name: String,
    fingerprint: Option<Fingerprint>,
    problems: Vec<String>,
}

/// Checks every worker; true if all were reached, none differs in a blocking way, and every
/// probe came back intact.
pub fn run(opts: &Options, out: &mut impl Write) -> anyhow::Result<bool> {
    let deploy_source = DeploySource::from_env(opts.state_dir.join("deploy"))?;
    let session = format!("doctor-{}", std::process::id());
    let mut reports = Vec::new();
    for spec in &opts.workers {
        writeln!(out, "Worker {}:", spec.name)?;
        let report = match &spec.kind {
            WorkerSpecKind::Local => check_local(opts, spec, &session, out),
            WorkerSpecKind::Ssh { host, scratch, xs_rs } => {
                check_ssh(opts, spec, host, scratch, xs_rs, &deploy_source, &session, out)
            }
        };
        if let Some(fp) = &report.fingerprint {
            writeln!(out, "  fingerprint {}", fp.id)?;
            let width = fp.fields.keys().map(|k| k.chars().count()).max().unwrap_or(0);
            for (k, v) in &fp.fields {
                writeln!(out, "    {k:width$}  {v}")?;
            }
        }
        for p in &report.problems {
            writeln!(out, "  PROBLEM: {p}")?;
        }
        reports.push(report);
    }
    let mut ok = reports
        .iter()
        .all(|r| r.problems.is_empty() && r.fingerprint.is_some());
    let Some(base) = reports.iter().find(|r| r.fingerprint.is_some()) else {
        writeln!(out, "No worker answered.")?;
        return Ok(false);
    };
    let base_fp = base.fingerprint.clone().expect("found");
    writeln!(out)?;
    writeln!(out, "Compared with {} ({}):", base.name, base_fp.id)?;
    for r in &reports {
        let Some(fp) = &r.fingerprint else {
            writeln!(out, "  {}: not reached", r.name)?;
            continue;
        };
        if r.name == base.name {
            continue;
        }
        let diffs = fingerprint::compare(&base_fp, fp);
        match fingerprint::worst(&diffs) {
            None => writeln!(out, "  {}: the same", r.name)?,
            Some(worst) => {
                let what = match worst {
                    Severity::Info => "differs only in informational fields".to_string(),
                    Severity::Confirm => {
                        format!(
                            "differs; a run asks first, or accepts it with --accept-mismatch {}",
                            fp.id
                        )
                    }
                    Severity::Blocking => {
                        ok = false;
                        "cannot be used".to_string()
                    }
                };
                writeln!(out, "  {}: {what}", r.name)?;
                for line in fingerprint::table(&diffs).lines() {
                    writeln!(out, "    {line}")?;
                }
                if !fp.same_output(&base_fp) {
                    writeln!(
                        out,
                        "    Its calibration output differs: its pages are not byte-identical."
                    )?;
                }
            }
        }
    }
    Ok(ok)
}

fn check_local(opts: &Options, spec: &WorkerSpec, session: &str, out: &mut impl Write) -> Report {
    let mut report = Report {
        name: spec.name.clone(),
        fingerprint: None,
        problems: Vec::new(),
    };
    let xs_rs = Some(opts.xs_rs.as_path()).filter(|p| p.is_file());
    let started = Session::local_command(1, xs_rs, &[]).map(|cmd| start(cmd, &spec.name, session));
    match started {
        Ok(Ok((s, rx))) => match hello(s, &rx, &spec.name, out) {
            Ok((fp, _, mut s)) => {
                report.fingerprint = Some(fp);
                s.stop();
            }
            Err(e) => report.problems.push(e),
        },
        Ok(Err(e)) | Err(e) => report.problems.push(format!("start the worker: {e}")),
    }
    report
}

#[allow(clippy::too_many_arguments)]
fn check_ssh(
    opts: &Options,
    spec: &WorkerSpec,
    host: &str,
    scratch: &str,
    remote_xs_rs: &str,
    deploy_source: &DeploySource,
    session: &str,
    out: &mut impl Write,
) -> Report {
    let mut report = Report {
        name: spec.name.clone(),
        fingerprint: None,
        problems: Vec::new(),
    };
    let cancel = CancelToken::new();
    let ssh = match Ssh::new(&opts.state_dir.join("ssh"), &spec.name, host) {
        Ok(s) => s,
        Err(e) => {
            report.problems.push(format!("write the ssh config: {e}"));
            return report;
        }
    };
    let root = opts.state_dir.join("tmp").join(session).join(&spec.name);
    let xs = XsRsTransport::new(
        opts.xs_rs.clone(),
        remote_xs_rs.to_string(),
        ssh.rsh(),
        host.to_string(),
        root.clone(),
        opts.state_dir.join("tmp"),
    );
    let deployed = match deploy(&ssh, &xs, scratch, deploy_source, &cancel) {
        Ok(d) => d,
        Err(e) => {
            report.problems.push(format!("reach and deploy: {e}"));
            ssh.stop_master();
            return report;
        }
    };
    if deployed.installed {
        let _ = writeln!(out, "  installed {}", deployed.exe);
    }
    let script = worker_script(&deployed, Some(1), remote_xs_rs, &[]);
    match start(ssh.command(&script), &spec.name, session) {
        Ok((s, rx)) => match hello(s, &rx, &spec.name, out) {
            Ok((fp, scratch_root, mut s)) => {
                report.fingerprint = Some(fp);
                match scratch_root {
                    Some(dir) => {
                        if let Err(e) = probe(&xs, &ssh, &dir, &root, &cancel, out) {
                            report.problems.push(format!("push and pull: {e}"));
                        }
                    }
                    None => report.problems.push("the worker has no scratch directory".into()),
                }
                let _ = s.send(&ToWorker::Drain);
                s.stop();
            }
            Err(e) => report.problems.push(e),
        },
        Err(e) => report.problems.push(format!("start the worker: {e}")),
    }
    let _ = ssh.run(
        &format!("rm -rf {}/{}", sh_path(&deployed.scratch), sh_quote(session)),
        &cancel,
    );
    let _ = fs::remove_dir_all(&root);
    ssh.stop_master();
    report
}

type Events = mpsc::Receiver<SessionEvent>;

fn start(cmd: std::process::Command, name: &str, session: &str) -> std::io::Result<(Session, Events)> {
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let session_id = format!("{session}-{name}");
    let s = Session::spawn(cmd, name, session, &session_id, move |e| {
        let _ = tx.lock().map(|tx| tx.send(e));
    })?;
    Ok((s, rx))
}

/// Waits for `hello_ack`: the fingerprint and the session's scratch directory.
fn hello(
    s: Session,
    rx: &Events,
    name: &str,
    out: &mut impl Write,
) -> Result<(Fingerprint, Option<String>, Session), String> {
    let deadline = Instant::now() + HELLO_WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(SessionEvent::Message(FromWorker::HelloAck {
                fingerprint,
                scratch_root,
                ..
            })) => {
                let fp = Fingerprint::from_json(&fingerprint)
                    .ok_or_else(|| "the worker sent no usable fingerprint".to_string())?;
                return Ok((fp, scratch_root, s));
            }
            Ok(SessionEvent::Message(FromWorker::Bye { reason })) => {
                return Err(format!("the worker stopped: {reason}"))
            }
            Ok(SessionEvent::Message(_)) => {}
            Ok(SessionEvent::Stderr(line)) => {
                let _ = writeln!(out, "  [{name}] {line}");
            }
            Ok(SessionEvent::Gone(reason)) => return Err(format!("the worker went away: {reason}")),
            Err(_) => return Err(format!("no answer in {} s", HELLO_WAIT.as_secs())),
        }
    }
}

/// Sends a file to the worker's scratch, copies it there into an output directory, and pulls it
/// back (E4).
fn probe(
    xs: &XsRsTransport,
    ssh: &Ssh,
    scratch: &str,
    root: &Path,
    cancel: &CancelToken,
    out: &mut impl Write,
) -> Result<(), String> {
    let data: Vec<u8> = (0..PROBE_BYTES)
        .map(|i| (xxhash_rust::xxh3::xxh3_64(&i.to_le_bytes()) & 0xff) as u8)
        .collect();
    let dirs = TaskDirs {
        task_id: 0,
        input: PathBuf::from("probe/in"),
        output: PathBuf::from("probe/out"),
    };
    let input = root.join(&dirs.input);
    fs::create_dir_all(&input).map_err(|e| format!("create {}: {e}", input.display()))?;
    fs::write(input.join("probe.bin"), &data).map_err(|e| e.to_string())?;
    let t = Instant::now();
    match xs.push(scratch, std::slice::from_ref(&dirs)).pop() {
        Some((_, Outcome::Success)) => {}
        other => return Err(format!("push: {other:?}")),
    }
    let pushed = t.elapsed();
    let s = sh_quote(scratch);
    ssh.run(
        &format!("mkdir -p {s}/out/probe/out && cp {s}/in/probe/in/probe.bin {s}/out/probe/out/probe.bin"),
        cancel,
    )?;
    let t = Instant::now();
    match xs
        .pull(scratch, &[(dirs.clone(), vec!["probe.bin".into()])])
        .pop()
    {
        Some((_, Outcome::Success)) => {}
        other => return Err(format!("pull: {other:?}")),
    }
    let pulled = t.elapsed();
    let back =
        fs::read(root.join(&dirs.output).join("probe.bin")).map_err(|e| format!("read it back: {e}"))?;
    if back != data {
        return Err("the file came back different".into());
    }
    let _ = writeln!(
        out,
        "  push and pull of {} KiB: {} ms and {} ms",
        PROBE_BYTES / 1024,
        pushed.as_millis(),
        pulled.as_millis()
    );
    Ok(())
}
