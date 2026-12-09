//! Keeping xdis to a number of physical cores on the coordinator host (`[coordinator] cores`,
//! `--cores`). The coordinator pins itself before it starts anything, so the local worker, the
//! encoders, packing, verification and xs-rs all inherit the same CPUs.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context};
use nix::sched::{sched_getaffinity, sched_setaffinity, CpuSet};
use nix::unistd::Pid;

/// One physical core: the logical CPUs (SMT threads) it has, and the L3 cache it shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Core {
    /// Cores with the same key share an L3 cache (one CCD on Ryzen).
    pub cache: String,
    pub cpus: Vec<usize>,
}

/// Picks `n` cores and returns their logical CPUs, sorted. Cores sharing an L3 cache are taken
/// together, starting from the cache group with the highest CPU numbers, so that the group CPU 0
/// is in (where the system's own work tends to run) is left alone for as long as possible.
/// `None` when there are fewer than `n` cores.
pub fn choose(cores: &[Core], n: usize) -> Option<Vec<usize>> {
    if n == 0 || cores.len() < n {
        return None;
    }
    let mut groups: BTreeMap<usize, Vec<&Core>> = BTreeMap::new();
    let mut first: BTreeMap<&str, usize> = BTreeMap::new();
    for core in cores {
        let low = *core.cpus.iter().min()?;
        first
            .entry(core.cache.as_str())
            .and_modify(|v| *v = (*v).min(low))
            .or_insert(low);
    }
    for core in cores {
        groups.entry(first[core.cache.as_str()]).or_default().push(core);
    }
    let mut chosen = Vec::new();
    for group in groups.values_mut().rev() {
        group.sort_by_key(|c| c.cpus.iter().min().copied());
        for core in group.iter() {
            if chosen.len() == n {
                break;
            }
            chosen.push(*core);
        }
    }
    let mut cpus: Vec<usize> = chosen.iter().flat_map(|c| c.cpus.iter().copied()).collect();
    cpus.sort_unstable();
    Some(cpus)
}

/// The cores this process may run on now, from `/sys/devices/system/cpu`.
pub fn cores(allowed: &[usize]) -> anyhow::Result<Vec<Core>> {
    let sys = Path::new("/sys/devices/system/cpu");
    let mut by_core: BTreeMap<String, Core> = BTreeMap::new();
    for &cpu in allowed {
        let dir = sys.join(format!("cpu{cpu}"));
        let read = |rel: &str| fs::read_to_string(dir.join(rel)).map(|s| s.trim().to_string());
        let siblings = read("topology/core_cpus_list")
            .or_else(|_| read("topology/thread_siblings_list"))
            .unwrap_or_else(|_| cpu.to_string());
        let package = read("topology/physical_package_id").unwrap_or_default();
        let cache = read("cache/index3/shared_cpu_list")
            .map(|l3| format!("{package}/{l3}"))
            .unwrap_or(package);
        by_core
            .entry(siblings)
            .or_insert_with(|| Core {
                cache,
                cpus: Vec::new(),
            })
            .cpus
            .push(cpu);
    }
    if by_core.is_empty() {
        bail!("no CPUs found in {}", sys.display());
    }
    Ok(by_core.into_values().collect())
}

/// The logical CPUs this process may run on.
pub fn allowed() -> anyhow::Result<Vec<usize>> {
    let set = sched_getaffinity(Pid::from_raw(0)).context("read the CPU affinity")?;
    Ok((0..CpuSet::count())
        .filter(|&i| set.is_set(i).unwrap_or(false))
        .collect())
}

/// Keeps this process, its threads and everything it starts from here on to `n` physical cores.
/// Returns the CPUs chosen.
pub fn limit_to_cores(n: usize) -> anyhow::Result<Vec<usize>> {
    let allowed = allowed()?;
    let cores = cores(&allowed)?;
    let Some(cpus) = choose(&cores, n) else {
        bail!(
            "cores = {n}, but this host has {} cores available to xdis",
            cores.len()
        );
    };
    pin_threads(std::process::id() as i32, &cpus)?;
    Ok(cpus)
}

/// The logical CPUs that are online, from `/sys/devices/system/cpu/online` (`0-31`).
pub fn online() -> anyhow::Result<Vec<usize>> {
    let text = fs::read_to_string("/sys/devices/system/cpu/online").context("read the online CPUs")?;
    let mut cpus = Vec::new();
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b): (usize, usize) = (a.parse()?, b.parse()?);
        cpus.extend(a..=b);
    }
    Ok(cpus)
}

/// `n` of the machine's physical cores (all of them online, whatever this process's affinity is
/// now), as [`choose`] picks them; and the number of cores there are.
pub fn choose_of_all(n: usize) -> anyhow::Result<(Vec<usize>, usize)> {
    let cores = cores(&online()?)?;
    let total = cores.len();
    let n = n.clamp(1, total);
    Ok((choose(&cores, n).expect("n is at most the cores"), total))
}

/// Moves every thread of this process, and every process it started (and theirs), to `cpus`:
/// what is running now and what starts later.
pub fn pin_tree(cpus: &[usize]) -> anyhow::Result<()> {
    let me = std::process::id() as i32;
    let mut parents: BTreeMap<i32, Vec<i32>> = BTreeMap::new();
    for entry in fs::read_dir("/proc").context("list processes")?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        // `pid (comm) state ppid …`; comm may hold spaces and parentheses.
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(ppid) = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().nth(1))
            .and_then(|p| p.parse().ok())
        else {
            continue;
        };
        parents.entry(ppid).or_default().push(pid);
    }
    let mut todo = vec![me];
    while let Some(pid) = todo.pop() {
        // A process that ended meanwhile is fine.
        if let Err(e) = pin_threads(pid, cpus) {
            if pid == me {
                return Err(e);
            }
        }
        todo.extend(parents.get(&pid).into_iter().flatten());
    }
    Ok(())
}

/// Affinity is per thread: sets it on every thread of `pid` that exists already; new threads and
/// child processes inherit it.
fn pin_threads(pid: i32, cpus: &[usize]) -> anyhow::Result<()> {
    let mut set = CpuSet::new();
    for &cpu in cpus {
        set.set(cpu).context("build the CPU set")?;
    }
    let tasks: Vec<i32> = fs::read_dir(format!("/proc/{pid}/task"))
        .with_context(|| format!("list the threads of process {pid}"))?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    for tid in tasks {
        match sched_setaffinity(Pid::from_raw(tid), &set) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => {}
            Err(e) => return Err(e).context(format!("pin thread {tid} to CPUs {}", list(cpus))),
        }
    }
    Ok(())
}

/// `0-3,8-11` style, as in /proc/self/status.
pub fn list(cpus: &[usize]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < cpus.len() {
        let start = cpus[i];
        let mut end = start;
        while i + 1 < cpus.len() && cpus[i + 1] == end + 1 {
            i += 1;
            end = cpus[i];
        }
        out.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        i += 1;
    }
    out.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 7950X: two CCDs of 8 cores, SMT siblings n and n+16.
    fn zen4_16() -> Vec<Core> {
        (0..16)
            .map(|c| Core {
                cache: if c < 8 { "0/0-7,16-23" } else { "0/8-15,24-31" }.into(),
                cpus: vec![c, c + 16],
            })
            .collect()
    }

    #[test]
    fn eight_cores_of_a_7950x_are_the_second_ccd() {
        let cpus = choose(&zen4_16(), 8).unwrap();
        assert_eq!(list(&cpus), "8-15,24-31");
    }

    #[test]
    fn more_than_one_ccd_fills_the_last_one_first() {
        let cpus = choose(&zen4_16(), 10).unwrap();
        assert_eq!(list(&cpus), "0-1,8-17,24-31");
    }

    #[test]
    fn too_many_cores_is_none() {
        assert_eq!(choose(&zen4_16(), 17), None);
        assert_eq!(choose(&zen4_16(), 0), None);
        assert_eq!(choose(&zen4_16(), 16).unwrap().len(), 32);
    }

    #[test]
    fn this_host_has_cores() {
        let allowed = allowed().unwrap();
        let cores = cores(&allowed).unwrap();
        assert!(!cores.is_empty());
        let total: usize = cores.iter().map(|c| c.cpus.len()).sum();
        assert_eq!(total, allowed.len());
    }

    #[test]
    fn this_host_has_online_cpus_and_cores_to_choose() {
        let online = online().unwrap();
        assert!(!online.is_empty());
        let (cpus, total) = choose_of_all(1).unwrap();
        assert!(total >= 1 && !cpus.is_empty() && cpus.iter().all(|c| online.contains(c)));
        // More than there are is all of them.
        let (all, _) = choose_of_all(10_000).unwrap();
        assert_eq!(all, online);
    }

    #[test]
    fn lists_read_like_proc() {
        assert_eq!(list(&[0, 1, 2, 5, 7, 8]), "0-2,5,7-8");
        assert_eq!(list(&[]), "");
    }
}
