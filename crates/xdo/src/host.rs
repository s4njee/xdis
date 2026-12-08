//! What a worker's machine is doing, for the live view: per-CPU use, clock, temperature, load,
//! memory, network and disk rates, from `/proc` and `/sys` (Linux). Elsewhere (macOS) there is
//! nothing to read and the worker sends no samples.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use xdo_proto::HostStats;

/// Counters read last time, to turn into rates and percentages.
#[derive(Debug, Default, Clone)]
struct Counters {
    /// (busy, total) jiffies of each CPU.
    cpus: Vec<(u64, u64)>,
    net: (u64, u64),
    disk: (u64, u64),
}

pub struct HostSampler {
    /// `/` normally; a test's fake tree otherwise.
    root: PathBuf,
    last: Option<(Instant, Counters)>,
    allowed: Vec<u16>,
}

impl HostSampler {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let allowed = crate::cpus::allowed()
            .map(|cpus| cpus.into_iter().filter_map(|c| u16::try_from(c).ok()).collect())
            .unwrap_or_default();
        let mut sampler = HostSampler {
            root: root.into(),
            last: None,
            allowed,
        };
        // The first sample has something to compare with.
        let _ = sampler.sample_at(Instant::now());
        sampler
    }

    /// The machine since the last sample; `None` where there is no `/proc`.
    pub fn sample(&mut self) -> Option<HostStats> {
        self.sample_at(Instant::now())
    }

    fn sample_at(&mut self, now: Instant) -> Option<HostStats> {
        let stat = self.read("proc/stat")?;
        let counters = Counters {
            cpus: cpu_counters(&stat),
            net: self
                .read("proc/net/dev")
                .map(|t| net_bytes(&t))
                .unwrap_or_default(),
            disk: self
                .read("proc/diskstats")
                .map(|t| disk_bytes(&t, |name| self.is_whole_disk(name)))
                .unwrap_or_default(),
        };
        let (secs, previous) = match &self.last {
            Some((then, previous)) => (now.duration_since(*then).as_secs_f64(), previous.clone()),
            None => (0.0, counters.clone()),
        };
        let rate = |now: u64, then: u64| {
            if secs > 0.0 {
                (now.saturating_sub(then) as f64 / secs) as u64
            } else {
                0
            }
        };
        let cpus = counters
            .cpus
            .iter()
            .enumerate()
            .map(|(i, &(busy, total))| {
                let (b0, t0) = previous.cpus.get(i).copied().unwrap_or((busy, total));
                let dt = total.saturating_sub(t0);
                (busy.saturating_sub(b0) * 100)
                    .checked_div(dt)
                    .map_or(0, |p| p.min(100) as u8)
            })
            .collect();
        let mem = self.read("proc/meminfo").map(|t| meminfo(&t)).unwrap_or_default();
        let stats = HostStats {
            cpus,
            allowed: self.allowed.clone(),
            mhz: self.read("proc/cpuinfo").and_then(|t| average_mhz(&t)),
            temp_c: self.temperature(),
            load: self.read("proc/loadavg").map(|t| loadavg(&t)).unwrap_or_default(),
            mem_total: mem.get("MemTotal").copied().unwrap_or(0),
            mem_available: mem.get("MemAvailable").copied().unwrap_or(0),
            swap_total: mem.get("SwapTotal").copied().unwrap_or(0),
            swap_free: mem.get("SwapFree").copied().unwrap_or(0),
            net_rx: rate(counters.net.0, previous.net.0),
            net_tx: rate(counters.net.1, previous.net.1),
            disk_read: rate(counters.disk.0, previous.disk.0),
            disk_write: rate(counters.disk.1, previous.disk.1),
            uptime_secs: self
                .read("proc/uptime")
                .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
                .map_or(0, |s| s as u64),
        };
        self.last = Some((now, counters));
        Some(stats)
    }

    fn read(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.root.join(rel)).ok()
    }

    /// A disk itself, not a partition, loop device, RAM disk or a device built from other disks
    /// (md, dm), so that no byte is counted twice.
    fn is_whole_disk(&self, name: &str) -> bool {
        let skip = ["loop", "ram", "zram", "dm-", "md", "sr", "fd"];
        !skip.iter().any(|p| name.starts_with(p)) && self.root.join("sys/block").join(name).exists()
    }

    /// The CPU package temperature: AMD's `k10temp` (Tctl), Intel's `coretemp`, else the first
    /// thermal zone.
    fn temperature(&self) -> Option<f32> {
        let hwmon = self.root.join("sys/class/hwmon");
        let mut found: HashMap<String, PathBuf> = HashMap::new();
        for entry in fs::read_dir(&hwmon).ok()?.flatten() {
            if let Ok(name) = fs::read_to_string(entry.path().join("name")) {
                found.insert(name.trim().to_string(), entry.path());
            }
        }
        let milli = ["k10temp", "coretemp", "zenpower", "cpu_thermal"]
            .iter()
            .find_map(|n| found.get(*n))
            .and_then(|dir| read_number(&dir.join("temp1_input")))
            .or_else(|| read_number(&self.root.join("sys/class/thermal/thermal_zone0/temp")))?;
        Some(milli as f32 / 1000.0)
    }
}

fn read_number(path: &Path) -> Option<i64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// (busy, total) jiffies of each `cpuN` line of `/proc/stat`. Idle and I/O wait are not busy.
fn cpu_counters(stat: &str) -> Vec<(u64, u64)> {
    let mut cpus: Vec<(usize, (u64, u64))> = stat
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let n: usize = fields.next()?.strip_prefix("cpu")?.parse().ok()?;
            let values: Vec<u64> = fields.filter_map(|f| f.parse().ok()).collect();
            // user nice system idle iowait irq softirq steal (guest time is inside user).
            let total: u64 = values.iter().take(8).sum();
            let idle = values.get(3).copied().unwrap_or(0) + values.get(4).copied().unwrap_or(0);
            Some((n, (total - idle, total)))
        })
        .collect();
    cpus.sort_by_key(|(n, _)| *n);
    let len = cpus.last().map_or(0, |(n, _)| n + 1);
    let mut out = vec![(0, 0); len];
    for (n, c) in cpus {
        out[n] = c;
    }
    out
}

/// Received and sent bytes over the real interfaces of `/proc/net/dev`.
fn net_bytes(dev: &str) -> (u64, u64) {
    let virtual_ = ["lo", "veth", "docker", "br-", "virbr", "vnet", "tap", "tun"];
    dev.lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once(':')?;
            let name = name.trim();
            if virtual_.iter().any(|v| name.starts_with(v)) {
                return None;
            }
            let f: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            Some((*f.first()?, *f.get(8)?))
        })
        .fold((0, 0), |(r, t), (r2, t2)| (r + r2, t + t2))
}

/// Bytes read and written by the disks of `/proc/diskstats` that `whole` accepts.
fn disk_bytes(stats: &str, whole: impl Fn(&str) -> bool) -> (u64, u64) {
    stats
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let name = *f.get(2)?;
            if !whole(name) {
                return None;
            }
            let read: u64 = f.get(5)?.parse().ok()?;
            let written: u64 = f.get(9)?.parse().ok()?;
            Some((read * 512, written * 512))
        })
        .fold((0, 0), |(r, w), (r2, w2)| (r + r2, w + w2))
}

/// `/proc/meminfo` in bytes.
fn meminfo(text: &str) -> HashMap<String, u64> {
    text.lines()
        .filter_map(|line| {
            let (key, rest) = line.split_once(':')?;
            let kib: u64 = rest.split_whitespace().next()?.parse().ok()?;
            Some((key.to_string(), kib * 1024))
        })
        .collect()
}

fn loadavg(text: &str) -> [f64; 3] {
    let mut f = text.split_whitespace().filter_map(|x| x.parse::<f64>().ok());
    [
        f.next().unwrap_or(0.0),
        f.next().unwrap_or(0.0),
        f.next().unwrap_or(0.0),
    ]
}

fn average_mhz(cpuinfo: &str) -> Option<u32> {
    let mhz: Vec<f64> = cpuinfo
        .lines()
        .filter(|l| l.starts_with("cpu MHz"))
        .filter_map(|l| l.split_once(':')?.1.trim().parse().ok())
        .collect();
    (!mhz.is_empty()).then(|| (mhz.iter().sum::<f64>() / mhz.len() as f64) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn fake(root: &Path, cpu1_busy: u64, rx: u64, sectors: u64) {
        write(
            root,
            "proc/stat",
            &format!(
                "cpu  0 0 0 0 0 0 0 0 0 0\ncpu0 10 0 0 90 0 0 0 0 0 0\ncpu1 {cpu1_busy} 0 0 {} 0 0 0 0 0 0\nintr 1\n",
                1000 + cpu1_busy
            ),
        );
        write(
            root,
            "proc/net/dev",
            &format!(
                "Inter-|   Receive\n face |bytes\n    lo: 999 0 0 0 0 0 0 0 999 0 0 0 0 0 0 0\n  eth0: {rx} 0 0 0 0 0 0 0 {} 0 0 0 0 0 0 0\n",
                rx / 2
            ),
        );
        write(
            root,
            "proc/diskstats",
            &format!(
                " 259 0 nvme0n1 1 0 {sectors} 0 1 0 {sectors} 0 0 0 0\n 259 1 nvme0n1p1 1 0 {sectors} 0 1 0 {sectors} 0 0 0 0\n   9 0 md0 1 0 {sectors} 0 1 0 {sectors} 0 0 0 0\n"
            ),
        );
        write(root, "sys/block/nvme0n1/size", "1");
        write(root, "sys/block/md0/size", "1");
        write(
            root,
            "proc/meminfo",
            "MemTotal:       1000 kB\nMemAvailable:    250 kB\nSwapTotal:   0 kB\nSwapFree:  0 kB\n",
        );
        write(root, "proc/loadavg", "1.50 2.25 3.00 4/500 123\n");
        write(root, "proc/cpuinfo", "cpu MHz\t\t: 4000.0\ncpu MHz\t\t: 5000.0\n");
        write(root, "proc/uptime", "3600.5 100.0\n");
        write(root, "sys/class/hwmon/hwmon0/name", "nvme\n");
        write(root, "sys/class/hwmon/hwmon0/temp1_input", "40000\n");
        write(root, "sys/class/hwmon/hwmon3/name", "k10temp\n");
        write(root, "sys/class/hwmon/hwmon3/temp1_input", "71500\n");
    }

    #[test]
    fn a_sample_reads_the_machine_since_the_last() {
        let dir = tempfile::tempdir().unwrap();
        fake(dir.path(), 0, 1_000, 0);
        let mut sampler = HostSampler::new(dir.path());
        let start = sampler.last.as_ref().unwrap().0;
        // A second later: CPU 1 was busy for half its time, 2,000 bytes came in, 4 sectors were
        // read and written.
        fake(dir.path(), 500, 3_000, 4);
        let s = sampler.sample_at(start + Duration::from_secs(1)).unwrap();
        assert_eq!(s.cpus, vec![0, 50]);
        assert_eq!((s.net_rx, s.net_tx), (2_000, 1_000));
        // The partition and the md device are not counted again.
        assert_eq!((s.disk_read, s.disk_write), (2_048, 2_048));
        assert_eq!((s.mem_total, s.mem_available), (1_024_000, 256_000));
        assert_eq!(s.load, [1.5, 2.25, 3.0]);
        assert_eq!(s.mhz, Some(4500));
        assert_eq!(s.temp_c, Some(71.5));
        assert_eq!(s.uptime_secs, 3600);
    }

    #[test]
    fn no_proc_no_sample() {
        let dir = tempfile::tempdir().unwrap();
        assert!(HostSampler::new(dir.path()).sample().is_none());
    }

    #[test]
    fn this_machine_can_be_sampled() {
        if !Path::new("/proc/stat").exists() {
            return;
        }
        let mut sampler = HostSampler::new("/");
        std::thread::sleep(Duration::from_millis(50));
        let s = sampler.sample().unwrap();
        assert!(!s.cpus.is_empty());
        assert!(s.mem_total > 0);
        assert!(!s.allowed.is_empty());
    }
}
