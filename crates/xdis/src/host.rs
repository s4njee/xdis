//! What a worker's machine is doing, for the live view: per-CPU use and clock, temperatures,
//! load and pressure stall, memory, network and disk rates, from `/proc` and `/sys` (Linux). Elsewhere (macOS) there is
//! nothing to read and the worker sends no samples.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use xdis_proto::{DiskBusy, HostStats, NetLink, Temp};

/// Counters read last time, to turn into rates and percentages.
#[derive(Debug, Default, Clone)]
struct Counters {
    /// (busy, total) jiffies of each CPU.
    cpus: Vec<(u64, u64)>,
    /// Received and sent bytes of each real interface.
    net: HashMap<String, (u64, u64)>,
    /// Bytes read and written, and milliseconds with I/O in flight, of each whole disk.
    disks: HashMap<String, (u64, u64, u64)>,
}

/// The CPU package's RAPL domain (AMD and Intel alike).
const RAPL: &str = "sys/class/powercap/intel-rapl:0";

pub struct HostSampler {
    /// `/` normally; a test's fake tree otherwise.
    root: PathBuf,
    last: Option<(Instant, Counters)>,
    allowed: Vec<u16>,
    /// The physical core of each logical CPU, and how many cores there are.
    core_of: HashMap<usize, usize>,
    cores_total: usize,
    /// The CPU package's energy counter (µJ) when last read, and where it wraps.
    energy: Option<(Instant, u64)>,
    energy_range: u64,
}

impl HostSampler {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let allowed = crate::cpus::allowed()
            .map(|cpus| cpus.into_iter().filter_map(|c| u16::try_from(c).ok()).collect())
            .unwrap_or_default();
        let online = crate::cpus::online().unwrap_or_default();
        let mut core_of = HashMap::new();
        let cores = crate::cpus::cores(&online).unwrap_or_default();
        for (i, core) in cores.iter().enumerate() {
            for &cpu in &core.cpus {
                core_of.insert(cpu, i);
            }
        }
        let root: PathBuf = root.into();
        let energy_range = fs::read_to_string(root.join(RAPL).join("max_energy_range_uj"))
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(u64::MAX);
        let mut sampler = HostSampler {
            root,
            last: None,
            allowed,
            core_of,
            cores_total: cores.len(),
            energy: None,
            energy_range,
        };
        // The first sample has something to compare with.
        let _ = sampler.sample_at(Instant::now());
        sampler
    }

    /// The CPU package's average power since the last reading, from its RAPL energy counter
    /// (only root may read it on most systems).
    fn watts(&mut self, now: Instant) -> Option<f32> {
        let uj: u64 = self.read(&format!("{RAPL}/energy_uj"))?.trim().parse().ok()?;
        let last = self.energy.replace((now, uj));
        let (then, before) = last?;
        let secs = now.duration_since(then).as_secs_f64();
        if secs <= 0.0 {
            return None;
        }
        let used = if uj >= before {
            uj - before
        } else {
            self.energy_range.saturating_sub(before) + uj
        };
        Some((used as f64 / 1e6 / secs) as f32)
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
                .map(|t| net_counters(&t))
                .unwrap_or_default(),
            disks: self
                .read("proc/diskstats")
                .map(|t| disk_counters(&t, |name| self.is_whole_disk(name)))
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
        let field = |k: &str| mem.get(k).copied().unwrap_or(0);

        // Network: the total, and the busiest interface.
        let (mut net_rx, mut net_tx) = (0, 0);
        let mut top_net: Option<NetLink> = None;
        for (name, &(rx, tx)) in &counters.net {
            let (rx0, tx0) = previous.net.get(name).copied().unwrap_or((rx, tx));
            let (rx, tx) = (rate(rx, rx0), rate(tx, tx0));
            net_rx += rx;
            net_tx += tx;
            if top_net.as_ref().is_none_or(|t| rx + tx > t.rx + t.tx) {
                top_net = Some(NetLink {
                    name: name.clone(),
                    mbps: self
                        .read(&format!("sys/class/net/{name}/speed"))
                        .and_then(|v| v.trim().parse::<i64>().ok())
                        .filter(|v| *v > 0)
                        .map(|v| v as u32),
                    rx,
                    tx,
                });
            }
        }
        // Disks: the total, and the busiest one.
        let (mut disk_read, mut disk_write) = (0, 0);
        let mut top_disk: Option<DiskBusy> = None;
        for (name, &(r, w, ticks)) in &counters.disks {
            let (r0, w0, t0) = previous.disks.get(name).copied().unwrap_or((r, w, ticks));
            disk_read += rate(r, r0);
            disk_write += rate(w, w0);
            let busy = if secs > 0.0 {
                (ticks.saturating_sub(t0) as f64 / (secs * 10.0)).min(100.0) as u8
            } else {
                0
            };
            if top_disk.as_ref().is_none_or(|t| busy > t.busy) {
                top_disk = Some(DiskBusy {
                    name: name.clone(),
                    busy,
                });
            }
        }
        let temps = self.temperatures();
        let cpuinfo = self.read("proc/cpuinfo").unwrap_or_default();
        let loadavg_text = self.read("proc/loadavg").unwrap_or_default();
        let (procs_running, procs_total) = loadavg_text
            .split_whitespace()
            .nth(3)
            .and_then(|p| p.split_once('/'))
            .and_then(|(r, t)| Some((r.parse().ok()?, t.parse().ok()?)))
            .unwrap_or((0, 0));
        // The worker's CPUs change when it is given other cores.
        if let Ok(now_allowed) = crate::cpus::allowed() {
            self.allowed = now_allowed
                .into_iter()
                .filter_map(|c| u16::try_from(c).ok())
                .collect();
        }
        let cores = {
            let mut seen: Vec<usize> = self
                .allowed
                .iter()
                .filter_map(|c| self.core_of.get(&usize::from(*c)).copied())
                .collect();
            seen.sort_unstable();
            seen.dedup();
            seen.len()
        };
        let cpu_watts = self.watts(now);
        let pressure = |what: &str| -> Option<f32> {
            self.read(&format!("proc/pressure/{what}"))?
                .lines()
                .find(|l| l.starts_with("some"))?
                .split_whitespace()
                .find_map(|f| f.strip_prefix("avg10="))?
                .parse()
                .ok()
        };
        let stats = HostStats {
            cores: cores as u32,
            cores_total: self.cores_total as u32,
            cpu_watts,
            cpus,
            allowed: self.allowed.clone(),
            mhz: average_mhz(&cpuinfo),
            temp_c: temps.iter().find(|t| t.label == "cpu").map(|t| t.celsius),
            load: loadavg(&loadavg_text),
            mem_total: field("MemTotal"),
            mem_available: field("MemAvailable"),
            swap_total: field("SwapTotal"),
            swap_free: field("SwapFree"),
            net_rx,
            net_tx,
            disk_read,
            disk_write,
            uptime_secs: self
                .read("proc/uptime")
                .and_then(|t| t.split_whitespace().next()?.parse::<f64>().ok())
                .map_or(0, |s| s as u64),
            temps,
            cpu_mhz: cpu_mhz(&cpuinfo),
            psi: match (pressure("cpu"), pressure("memory"), pressure("io")) {
                (Some(c), Some(m), Some(i)) => Some([c, m, i]),
                _ => None,
            },
            procs_running,
            procs_total,
            mem_cached: field("Cached") + field("Buffers"),
            zfs_arc: self.read("proc/spl/kstat/zfs/arcstats").and_then(|t| {
                t.lines().find_map(|l| {
                    let f: Vec<&str> = l.split_whitespace().collect();
                    (f.first() == Some(&"size")).then(|| f.get(2)?.parse().ok())?
                })
            }),
            disks: counters.disks.len() as u32,
            top_net,
            top_disk,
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

    /// Every temperature worth showing, hottest-first within a kind:
    /// - the CPU: `k10temp`/`zenpower` Tctl, Intel's package, else a board chip's CPU sensor
    ///   (`nct6687`'s "AMD TSI"), else the first thermal zone;
    /// - the CPU's dies (Tccd1, Tccd2), the GPU's edge, each NVMe drive;
    /// - the hottest memory module and hard disk, with how many there are;
    /// - each NIC that has a sensor.
    fn temperatures(&self) -> Vec<Temp> {
        let mut cpu: Option<(u8, f32)> = None; // (preference, °C), lower is better
        let (mut dies, mut gpu, mut nvme, mut nics) = (Vec::new(), None, Vec::new(), Vec::new());
        let (mut dimm, mut hdd): (Vec<f32>, Vec<f32>) = (Vec::new(), Vec::new());
        fn offer(cpu: &mut Option<(u8, f32)>, rank: u8, c: f32) {
            if cpu.is_none_or(|(r, _)| rank < r) {
                *cpu = Some((rank, c));
            }
        }
        let hwmon = self.root.join("sys/class/hwmon");
        let mut dirs: Vec<PathBuf> = fs::read_dir(&hwmon)
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        dirs.sort();
        for dir in dirs {
            let Ok(name) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            let name = name.trim();
            let sensors = sensors(&dir);
            let first = sensors.first().map(|(_, c)| *c);
            match name {
                "k10temp" | "zenpower" => {
                    for (label, c) in &sensors {
                        match label.as_str() {
                            // temp1 is Tctl, labelled or not.
                            "Tctl" | "Tdie" | "temp1" => offer(&mut cpu, 0, *c),
                            l if l.starts_with("Tccd") => {
                                dies.push(Temp {
                                    label: format!("ccd{}", &l[4..]),
                                    celsius: *c,
                                    count: 1,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                "coretemp" => {
                    if let Some((_, c)) = sensors.iter().find(|(l, _)| l.starts_with("Package")) {
                        offer(&mut cpu, 0, *c);
                    }
                }
                n if n.starts_with("nct") || n.starts_with("it87") || n.starts_with("asus") => {
                    if let Some((_, c)) = sensors
                        .iter()
                        .find(|(l, _)| l.contains("TSI") || l.contains("CPUTIN") || l == "CPU")
                    {
                        offer(&mut cpu, 1, *c);
                    }
                }
                "amdgpu" if gpu.is_none() => {
                    gpu = sensors
                        .iter()
                        .find(|(l, _)| l == "edge")
                        .map(|(_, c)| *c)
                        .or(first);
                }
                "nvme" => {
                    let device = fs::read_link(dir.join("device"))
                        .ok()
                        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_else(|| format!("nvme{}", nvme.len()));
                    if let Some(c) = first {
                        nvme.push(Temp {
                            label: device,
                            celsius: c,
                            count: 1,
                        });
                    }
                }
                "spd5118" | "jc42" => dimm.extend(first),
                "drivetemp" => hdd.extend(first),
                n if n.starts_with("r8169")
                    || n.starts_with("en")
                    || n.starts_with("eth")
                    || n.starts_with("atlantic")
                    || n.starts_with("ixgbe")
                    || n.starts_with("mlx")
                    || n.starts_with("bnxt") =>
                {
                    if let Some(c) = first {
                        let label = if n.starts_with("r8169") { "nic" } else { n };
                        nics.push(Temp {
                            label: label.to_string(),
                            celsius: c,
                            count: 1,
                        });
                    }
                }
                _ => {}
            }
        }
        if cpu.is_none() {
            if let Some(m) = read_number(&self.root.join("sys/class/thermal/thermal_zone0/temp")) {
                offer(&mut cpu, 2, m as f32 / 1000.0);
            }
        }
        let hottest = |label: &str, all: &[f32]| {
            all.iter().copied().reduce(f32::max).map(|c| Temp {
                label: label.to_string(),
                celsius: c,
                count: all.len() as u32,
            })
        };
        nvme.sort_by(|a, b| a.label.cmp(&b.label));
        let mut out: Vec<Temp> = cpu
            .map(|(_, c)| Temp {
                label: "cpu".into(),
                celsius: c,
                count: 1,
            })
            .into_iter()
            .collect();
        out.extend(dies);
        out.extend(gpu.map(|c| Temp {
            label: "gpu".into(),
            celsius: c,
            count: 1,
        }));
        out.extend(nvme);
        out.extend(hottest("dimm", &dimm));
        out.extend(nics);
        out.extend(hottest("hdd", &hdd));
        out
    }
}

/// A hwmon device's temperatures in °C, by label (`temp3` when unlabelled), in sensor order.
fn sensors(dir: &Path) -> Vec<(String, f32)> {
    let mut found: Vec<(u32, String, f32)> = fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let n: u32 = name.strip_prefix("temp")?.strip_suffix("_input")?.parse().ok()?;
                    let milli = read_number(&e.path())?;
                    let label = fs::read_to_string(dir.join(format!("temp{n}_label")))
                        .map(|l| l.trim().to_string())
                        .unwrap_or_else(|_| format!("temp{n}"));
                    Some((n, label, milli as f32 / 1000.0))
                })
                .collect()
        })
        .unwrap_or_default();
    found.sort_by_key(|(n, _, _)| *n);
    found.into_iter().map(|(_, l, c)| (l, c)).collect()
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

/// Received and sent bytes of each real interface of `/proc/net/dev`.
fn net_counters(dev: &str) -> HashMap<String, (u64, u64)> {
    let virtual_ = ["lo", "veth", "docker", "br-", "virbr", "vnet", "tap", "tun"];
    dev.lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once(':')?;
            let name = name.trim();
            if virtual_.iter().any(|v| name.starts_with(v)) {
                return None;
            }
            let f: Vec<u64> = rest.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            Some((name.to_string(), (*f.first()?, *f.get(8)?)))
        })
        .collect()
}

/// Bytes read and written, and milliseconds with I/O in flight, of each disk of
/// `/proc/diskstats` that `whole` accepts.
fn disk_counters(stats: &str, whole: impl Fn(&str) -> bool) -> HashMap<String, (u64, u64, u64)> {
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
            let ticks: u64 = f.get(12)?.parse().ok()?;
            Some((name.to_string(), (read * 512, written * 512, ticks)))
        })
        .collect()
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

/// The clock of each logical CPU, in `/proc/cpuinfo` order.
fn cpu_mhz(cpuinfo: &str) -> Vec<u16> {
    cpuinfo
        .lines()
        .filter(|l| l.starts_with("cpu MHz"))
        .filter_map(|l| l.split_once(':')?.1.trim().parse::<f64>().ok())
        .map(|m| m.min(f64::from(u16::MAX)) as u16)
        .collect()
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
        assert_eq!(s.cpu_mhz.len(), s.cpus.len());
        // This machine has a CPU sensor of some kind.
        assert!(s.temps.iter().any(|t| t.label == "cpu"), "{:?}", s.temps);
    }
}
