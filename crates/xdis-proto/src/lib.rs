//! The control protocol between the coordinator and a worker (plan.md §4): newline-delimited JSON,
//! one message per line, each carrying `"v": 1` and a `"type"`. The coordinator writes to the
//! worker's stdin and reads its stdout. EOF on the worker's stdin means `abort`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROTOCOL_VERSION: u32 = 1;

/// A worker with no message for this long is treated as lost (three missed heartbeats).
pub const HEARTBEAT_SECS: u64 = 5;
pub const LOST_AFTER_SECS: u64 = 3 * HEARTBEAT_SECS;

/// Coordinator → worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWorker {
    Hello {
        proto: u32,
        run_id: String,
        session_id: String,
    },
    /// Run one task. `input_dir` and `output_dir` are paths on the worker host; the worker
    /// creates `output_dir` (empty) itself.
    RunTask {
        task_id: i64,
        epoch: i64,
        job: String,
        spec: Value,
        input_dir: String,
        output_dir: String,
    },
    CancelTask {
        task_id: i64,
        epoch: i64,
    },
    /// The coordinator has verified these tasks' outputs: the worker may delete its copies.
    Release {
        task_ids: Vec<i64>,
    },
    /// Run on `cores` physical cores of the machine from now on (its encoders included), with
    /// slots to match. The worker answers with [`FromWorker::Cores`].
    SetCores {
        cores: u32,
    },
    /// Accept no more tasks; finish the current ones, then say `bye` and exit.
    Drain,
    /// Cancel everything, clean up, and exit.
    Abort,
    Ping,
}

/// Worker → coordinator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromWorker {
    HelloAck {
        proto: u32,
        xdis_version: String,
        slots: u32,
        scratch_root: Option<String>,
        /// Tool versions and calibration hashes (E8.1); `null` until E8.
        fingerprint: Value,
    },
    TaskStarted {
        task_id: i64,
        epoch: i64,
    },
    TaskProgress {
        task_id: i64,
        epoch: i64,
        done: u32,
        total: u32,
    },
    TaskDone {
        task_id: i64,
        epoch: i64,
        manifest: Value,
    },
    TaskFailed {
        task_id: i64,
        epoch: i64,
        /// `transient`, `deterministic` or `capability`.
        class: String,
        error: String,
    },
    Heartbeat {
        busy: u32,
        load1: f64,
        /// Bytes free for this session's scratch, and the filesystem's size (E9.2). Absent for a
        /// worker without scratch; older workers never send them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scratch_free: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scratch_total: Option<u64>,
    },
    FingerprintChanged {
        fingerprint: Value,
    },
    /// After [`ToWorker::SetCores`]: the cores and CPUs it now runs on, and its slots; or why
    /// it could not.
    Cores {
        cores: u32,
        cpus: Vec<u16>,
        slots: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// What the worker's machine is doing, every [`STATS_SECS`], for the live view.
    Host(Box<HostStats>),
    Bye {
        reason: String,
    },
}

/// How often a worker reports [`HostStats`].
pub const STATS_SECS: u64 = 1;

/// One sample of a worker's machine. Rates and CPU use are averages since the previous sample.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostStats {
    /// Busy percent of each logical CPU, 0-100, by CPU number.
    pub cpus: Vec<u8>,
    /// The CPUs the worker and its encoders may run on (its affinity).
    #[serde(default)]
    pub allowed: Vec<u16>,
    /// The average clock of the CPUs, in MHz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mhz: Option<u32>,
    /// The CPU package temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_c: Option<f32>,
    /// The 1, 5 and 15 minute load averages.
    pub load: [f64; 3],
    pub mem_total: u64,
    pub mem_available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    /// Bytes per second over the network interfaces, loopback and virtual ones left out.
    pub net_rx: u64,
    pub net_tx: u64,
    /// Bytes per second read from and written to the disks.
    pub disk_read: u64,
    pub disk_write: u64,
    pub uptime_secs: u64,
    /// Temperatures by sensor: the CPU, its dies, the GPU, NVMe drives, memory, NICs, hard disks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub temps: Vec<Temp>,
    /// The clock of each logical CPU, in MHz, by CPU number.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cpu_mhz: Vec<u16>,
    /// Pressure stall: the percent of the last 10 s in which some task waited for CPU, memory or
    /// I/O.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psi: Option<[f32; 3]>,
    /// Runnable tasks, and all tasks.
    #[serde(default)]
    pub procs_running: u32,
    #[serde(default)]
    pub procs_total: u32,
    /// Page cache and buffers, and the ZFS ARC, in bytes.
    #[serde(default)]
    pub mem_cached: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zfs_arc: Option<u64>,
    /// The busiest network interface now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_net: Option<NetLink>,
    /// The busiest disk now, and how many disks there are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_disk: Option<DiskBusy>,
    #[serde(default)]
    pub disks: u32,
    /// Physical cores the worker may run on, and the machine's.
    #[serde(default)]
    pub cores: u32,
    #[serde(default)]
    pub cores_total: u32,
    /// The CPU package's power draw, in watts (RAPL), where it is readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_watts: Option<f32>,
}

/// A temperature sensor: `cpu`, `ccd1`, `gpu`, `nvme0`, `dimm`, `enp20s0`, `hdd`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Temp {
    pub label: String,
    pub celsius: f32,
    /// Sensors this one stands for, when it is the hottest of several (memory, hard disks).
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub count: u32,
}

fn one() -> u32 {
    1
}

fn is_one(n: &u32) -> bool {
    *n == 1
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NetLink {
    pub name: String,
    /// The link speed in Mb/s, when the interface reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mbps: Option<u32>,
    pub rx: u64,
    pub tx: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DiskBusy {
    pub name: String,
    /// Percent of the time the disk had I/O in flight.
    pub busy: u8,
}

#[derive(Debug, Serialize)]
struct EnvelopeOut<'a, T> {
    v: u32,
    #[serde(flatten)]
    msg: &'a T,
}

#[derive(Debug, Deserialize)]
struct EnvelopeIn<T> {
    v: u32,
    #[serde(flatten)]
    msg: T,
}

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("bad protocol line: {0}")]
    Json(#[from] serde_json::Error),
    #[error("protocol version {0} is not {PROTOCOL_VERSION}")]
    Version(u32),
}

/// One line of the protocol, without its newline.
pub fn encode<T: Serialize>(msg: &T) -> String {
    serde_json::to_string(&EnvelopeOut {
        v: PROTOCOL_VERSION,
        msg,
    })
    .expect("protocol messages serialize")
}

pub fn decode<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, DecodeError> {
    let envelope: EnvelopeIn<T> = serde_json::from_str(line)?;
    if envelope.v != PROTOCOL_VERSION {
        return Err(DecodeError::Version(envelope.v));
    }
    Ok(envelope.msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_with_version_and_type() {
        let msg = ToWorker::RunTask {
            task_id: 7,
            epoch: 2,
            job: "comics-avif".into(),
            spec: serde_json::json!({"idx": 0}),
            input_dir: "/s/in/7".into(),
            output_dir: "/s/out/7".into(),
        };
        let line = encode(&msg);
        assert!(line.starts_with(r#"{"v":1,"type":"run_task","#), "{line}");
        assert_eq!(decode::<ToWorker>(&line).unwrap(), msg);
        assert_eq!(
            decode::<ToWorker>(r#"{"v":1,"type":"drain"}"#).unwrap(),
            ToWorker::Drain
        );
        let line = encode(&FromWorker::Heartbeat {
            busy: 3,
            load1: 2.5,
            scratch_free: None,
            scratch_total: None,
        });
        assert_eq!(line, r#"{"v":1,"type":"heartbeat","busy":3,"load1":2.5}"#);
        let line = encode(&FromWorker::Heartbeat {
            busy: 1,
            load1: 0.5,
            scratch_free: Some(10),
            scratch_total: Some(100),
        });
        assert_eq!(
            line,
            r#"{"v":1,"type":"heartbeat","busy":1,"load1":0.5,"scratch_free":10,"scratch_total":100}"#
        );
        // A heartbeat from a worker that predates the fields.
        let old: FromWorker = decode(r#"{"v":1,"type":"heartbeat","busy":0,"load1":0.0}"#).unwrap();
        assert!(matches!(
            old,
            FromWorker::Heartbeat {
                scratch_free: None,
                ..
            }
        ));
    }

    #[test]
    fn host_stats_round_trip() {
        let stats = HostStats {
            cpus: vec![0, 50, 100],
            allowed: vec![1, 2],
            mhz: Some(4800),
            temp_c: Some(71.5),
            load: [1.0, 2.0, 3.0],
            mem_total: 64,
            mem_available: 32,
            net_rx: 10,
            ..HostStats::default()
        };
        let line = encode(&FromWorker::Host(Box::new(stats.clone())));
        assert!(
            line.starts_with(r#"{"v":1,"type":"host","cpus":[0,50,100],"#),
            "{line}"
        );
        assert_eq!(
            decode::<FromWorker>(&line).unwrap(),
            FromWorker::Host(Box::new(stats))
        );
    }

    #[test]
    fn rejects_other_versions_and_garbage() {
        assert!(matches!(
            decode::<ToWorker>(r#"{"v":2,"type":"drain"}"#),
            Err(DecodeError::Version(2))
        ));
        assert!(decode::<ToWorker>(r#"{"v":1,"type":"explode"}"#).is_err());
        assert!(decode::<ToWorker>("not json").is_err());
    }
}
