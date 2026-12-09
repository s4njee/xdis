//! `xdis worker --stdio` driven by hand over its control protocol (plan.md E3).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Worker {
    fn start(dir: &Path, extra: &[&str]) -> Worker {
        let enc = dir.join("avifenc");
        std::fs::write(
            &enc,
            "#!/bin/sh\nfor a; do in=\"$out\"; out=\"$a\"; done\nsleep \"${XDIS_FAKE_SLEEP:-0}\"\ncp \"$in\" \"$out\"\n",
        )
        .unwrap();
        let dec = dir.join("avifdec");
        std::fs::write(&dec, "#!/bin/sh\necho 'Bit Depth: 10'; echo 'Format: YUV444'\n").unwrap();
        for f in [&enc, &dec] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_xdis"))
            .args(["worker", "--stdio", "--slots", "2"])
            .args(extra)
            .env("XDIS_TOOL_AVIFENC", &enc)
            .env("XDIS_TOOL_AVIFDEC", &dec)
            .env("XDIS_FAKE_SLEEP", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Worker { child, stdin, stdout }
    }

    fn send(&mut self, msg: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    /// The next message that is not a heartbeat or progress report.
    fn recv(&mut self) -> Value {
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "the worker closed its stdout"
            );
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(v["v"], 1);
            if v["type"] != "heartbeat" && v["type"] != "task_progress" {
                return v;
            }
        }
    }

    fn hello(&mut self, run: &str, session: &str) -> Value {
        self.send(json!({"v": 1, "type": "hello", "proto": 1, "run_id": run, "session_id": session}));
        self.recv()
    }

    fn wait_exit(&mut self, within: Duration) -> bool {
        let until = Instant::now() + within;
        while Instant::now() < until {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

fn task_dir(dir: &Path, name: &str) -> std::path::PathBuf {
    let input = dir.join(name);
    std::fs::create_dir_all(input.join("pages")).unwrap();
    std::fs::write(input.join("pages/0.jpg"), b"page zero").unwrap();
    let spec = json!({"idx": 0, "pages": [{"n": 0, "member_index": 0, "name": "a.jpg", "crc32": 0, "size": 9,
        "compressed_size": 9, "kind": "jpeg", "target": "a.avif"}]});
    std::fs::write(input.join("task.json"), spec.to_string()).unwrap();
    input
}

#[test]
fn runs_a_task_and_exits_on_eof() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = Worker::start(dir.path(), &[]);
    let ack = w.hello("r1", "s1");
    assert_eq!(ack["type"], "hello_ack", "{ack}");
    assert_eq!(ack["slots"], 2);
    let input = task_dir(dir.path(), "in");
    let output = dir.path().join("out");
    w.send(
        json!({"v": 1, "type": "run_task", "task_id": 5, "epoch": 3, "job": "comics-avif", "spec": null,
        "input_dir": input, "output_dir": output}),
    );
    assert_eq!(
        w.recv(),
        json!({"v": 1, "type": "task_started", "task_id": 5, "epoch": 3})
    );
    let done = w.recv();
    assert_eq!(done["type"], "task_done", "{done}");
    assert_eq!(done["manifest"]["pages"][0]["file"], "0.avif");
    assert_eq!(std::fs::read(output.join("0.avif")).unwrap(), b"page zero");

    // An unknown job is a capability failure.
    w.send(
        json!({"v": 1, "type": "run_task", "task_id": 6, "epoch": 1, "job": "teleport", "spec": null,
        "input_dir": input, "output_dir": dir.path().join("out6")}),
    );
    assert_eq!(w.recv()["type"], "task_started");
    let failed = w.recv();
    assert_eq!(
        (failed["type"].as_str(), failed["class"].as_str()),
        (Some("task_failed"), Some("capability"))
    );

    w.stdin = None;
    assert_eq!(w.recv()["type"], "bye");
    assert!(w.wait_exit(Duration::from_secs(3)), "the worker outlived EOF");
}

#[test]
fn cancel_and_abort_stop_tasks_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = Worker::start(dir.path(), &[]);
    w.hello("r1", "s1");
    // A slow encoder: the task runs until cancelled.
    std::fs::write(
        dir.path().join("avifenc"),
        "#!/bin/sh\nfor a; do in=\"$out\"; out=\"$a\"; done\nsleep 30\ncp \"$in\" \"$out\"\n",
    )
    .unwrap();
    let input = task_dir(dir.path(), "in");
    let run = |id: i64| {
        json!({"v": 1, "type": "run_task", "task_id": id, "epoch": 1, "job": "comics-avif", "spec": null,
            "input_dir": input, "output_dir": dir.path().join(format!("out{id}"))})
    };
    w.send(run(1));
    w.send(run(2));
    assert_eq!(w.recv()["type"], "task_started");
    assert_eq!(w.recv()["type"], "task_started");
    let t = Instant::now();
    w.send(json!({"v": 1, "type": "cancel_task", "task_id": 1, "epoch": 1}));
    let failed = w.recv();
    assert_eq!(
        (failed["task_id"].as_i64(), failed["error"].as_str()),
        (Some(1), Some("cancelled"))
    );
    assert!(t.elapsed() < Duration::from_secs(2));
    let t = Instant::now();
    w.send(json!({"v": 1, "type": "abort"}));
    assert!(w.wait_exit(Duration::from_secs(3)), "abort took too long");
    assert!(t.elapsed() < Duration::from_secs(3));
}

#[test]
fn one_worker_per_run_per_host_and_old_scratch_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("scratch");
    std::fs::create_dir_all(scratch.join("r1/old-session/out")).unwrap();
    let scratch_arg = scratch.to_str().unwrap();
    let mut first = Worker::start(dir.path(), &["--scratch", scratch_arg]);
    let ack = first.hello("r1", "s2");
    assert_eq!(ack["scratch_root"], scratch.join("r1/s2").to_str().unwrap());
    assert!(
        !scratch.join("r1/old-session").exists(),
        "scratch from an earlier session is deleted"
    );

    let mut second = Worker::start(dir.path(), &["--scratch", scratch_arg]);
    let bye = second.hello("r1", "s3");
    assert_eq!(bye["type"], "bye", "{bye}");
    assert!(
        bye["reason"].as_str().unwrap().contains("another worker"),
        "{bye}"
    );
    assert!(second.wait_exit(Duration::from_secs(3)));

    first.stdin = None;
    assert!(first.wait_exit(Duration::from_secs(3)));
    assert!(
        !scratch.join("r1/s2").exists(),
        "the session's scratch is deleted on exit"
    );
}

#[test]
fn set_cores_moves_the_worker_and_resizes_its_slots() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = Worker::start(dir.path(), &[]);
    assert_eq!(w.hello("r1", "s1")["type"], "hello_ack");
    let pid = w.child.id();
    let affinity = || {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
        status
            .lines()
            .find_map(|l| l.strip_prefix("Cpus_allowed_list:"))
            .unwrap()
            .trim()
            .to_string()
    };
    let cores = |w: &mut Worker| loop {
        let v = w.recv();
        if v["type"] != "host" {
            return v;
        }
    };
    w.send(json!({"v": 1, "type": "set_cores", "cores": 1}));
    let one = cores(&mut w);
    assert_eq!(
        (one["type"].as_str(), one["cores"].as_u64()),
        (Some("cores"), Some(1)),
        "{one}"
    );
    assert!(one["error"].is_null(), "{one}");
    let cpus: Vec<u64> = one["cpus"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_u64().unwrap())
        .collect();
    assert!(!cpus.is_empty() && cpus.len() <= 2, "{one}");
    // The threads it started with were moved, not only those to come.
    let list = affinity();
    assert!(
        list == cpus[0].to_string()
            || list == format!("{}-{}", cpus[0], cpus[cpus.len() - 1])
            || list.contains(','),
        "{list} vs {cpus:?}"
    );
    assert!(one["slots"].as_u64().unwrap() >= 1);

    // More than the machine has is all of it.
    w.send(json!({"v": 1, "type": "set_cores", "cores": 100000}));
    let all = cores(&mut w);
    assert!(all["cores"].as_u64().unwrap() >= 1, "{all}");
    let online = std::fs::read_to_string("/sys/devices/system/cpu/online").unwrap();
    assert_eq!(affinity(), online.trim());
    w.stdin = None;
    assert!(w.wait_exit(Duration::from_secs(3)));
}
