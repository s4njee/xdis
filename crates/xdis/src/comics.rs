//! The `comics-avif` coordinator: discovery and classification (E2.1), planning and extraction
//! (E2.2, E2.3), handing tasks to worker sessions under leases (E3, E5), packing and verification
//! (E2.5), publication (E2.6), and Ctrl-C (E7).
//!
//! One thread owns the ledger and makes every decision. Encoding runs in worker processes
//! (`xdis worker --stdio`, one session each); planning and packing run in one short-lived thread per
//! unit. Session readers, unit threads and the signal thread all report over one channel.
//! Archives are opened (planned and staged) while the encoders could use more work, up to
//! `open_units` at once, and tasks are handed out earliest archive first, so archives finish
//! roughly in order and staging stays bounded (E5.1).
//!
//! Staging (plan.md §4): `<root>/.xdis/runs/<run>/units/<unit>/{tasks,incoming,done}/<idx>`. The
//! packed archive is written as `.xdis-part-<run>-<unit>` in the folder it will be published to.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use nix::sys::signal::{pthread_sigmask, SigSet, SigmaskHow, Signal};
use signal_hook::iterator::Signals;
use xdis_jobs::comics::Manifest;
use xdis_jobs::{CancelToken, FailureClass, TaskError};
use xdis_ledger::{
    AttemptEnd, CommitIntent, ErrorClass, FileStamp, Lease, Ledger, NewTask, NewUnit, RunRecord, RunState,
    SkipReason, TaskState, UnitEnd, UnitRecord, UnitState, Verdict,
};
use xdis_proto::{FromWorker, ToWorker, LOST_AFTER_SECS};
use xdis_transport::{LocalTransport, Outcome, TaskDirs, Transport, XsRsTransport};
use xdis_zip::{ChunkSpec, Classification, ExpectedPage};

use crate::display::{self, Display, Meter, Snapshot, UnitRow, WorkerRow};
use crate::fingerprint::Fingerprint;
use crate::guard;
use crate::job::Job;
use crate::remote::{DeploySource, Ssh};
use crate::session::{Session, SessionEvent};

mod mismatch;
mod task;

use task::TaskSpec;

pub use mismatch::NoWorkers;

pub const JOB: &str = "comics-avif";
/// The worker name recorded for chunks adopted from staging after a crash.
const ADOPTED: &str = "local";
/// A worker that has not answered `hello` within this long is treated as lost.
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// Consecutive worker sessions that may end without finishing a task before the run gives up.
const MAX_WORKER_FAILURES: u32 = 5;
/// Attempts a transient failure gets before the task gives up (E5.3).
const TRANSIENT_ATTEMPTS: u32 = 5;
/// Attempts a deterministic failure gets (E5.3): one retry.
const DETERMINISTIC_ATTEMPTS: u32 = 2;
/// Tasks a unit is assumed to bring while it is being planned (a 50-page book in 12-page chunks).
const PLANNING_ESTIMATE: usize = 4;
/// Tasks an ssh worker keeps pushed or queued, as a multiple of its slots: a queue on its own
/// disk, so its encoders never wait for the next archive to be planned or pushed (asked
/// 2026-12-08: "buffer a queue of things to encode in a cache on apollo so it never idles").
const REMOTE_DEPTH: usize = 3;
/// Tasks kept ready (planned, not yet handed out) beyond every worker's full queue, as a multiple
/// of all slots: planning reads whole archives from the library's disks, which can take tens of
/// seconds.
const READY_AHEAD: usize = 2;
/// Archives planned (read from the library and extracted), and separately packed (read from
/// staging and written to the library), at once. Each is a stream of large reads or writes; more of
/// them at once on spinning disks (or during a scrub) only adds seeks, and starves the pushes.
const PLANS_MAX: usize = 3;
const PACKS_MAX: usize = 3;
/// Packed archives copied from staging into the library at once, when staging is on another disk.
const WRITES_MAX: usize = 2;
/// Most tasks in one push or pull (E4.3).
const BATCH_MAX: usize = 32;
/// Pushes, and separately pulls, in flight at once per ssh worker (E4.3).
const TRANSFERS_MAX: usize = 2;
/// Failed files hashed at once for the failure record: each read is a whole archive.
const HASHES_MAX: usize = 2;
/// A push must leave at least this share of a worker's scratch filesystem free (E9.2).
const SCRATCH_RESERVE_DIVISOR: u64 = 10;
/// An ssh worker that could not be reached, or was lost, is tried again after 5 s, doubling up
/// to 60 s, for as long as the run lasts (E5.4).
const REMOTE_RETRY_FIRST: u64 = 5;
const REMOTE_RETRY_MAX: u64 = 60;

#[derive(Debug, Clone)]
pub struct Options {
    /// What is done to each file.
    pub job: Job,
    /// Canonical input: a directory, or one archive.
    pub input: PathBuf,
    /// Canonical output root; `None` means in place.
    pub output: Option<PathBuf>,
    pub smaller_only: bool,
    pub chunk_pages: usize,
    pub open_units: usize,
    /// The workers to use.
    pub workers: Vec<WorkerSpec>,
    /// The coordinator's xs-rs, for ssh workers.
    pub xs_rs: PathBuf,
    /// Where ssh configs, xs-rs file lists and the copies deployed to workers are kept.
    pub state_dir: PathBuf,
    /// Where a run's extracted pages and encoded chunks go (`<staging>/<run>/units`); `None` for
    /// beside the inputs.
    pub staging: Option<PathBuf>,
    /// Fingerprint IDs to accept without asking (E8.4).
    pub accept_mismatch: Vec<String>,
    /// Workers to exclude, rather than ask about, when their fingerprint differs (E8.4).
    pub exclude_workers: Vec<String>,
    pub ignore_czbtoavif: bool,
    /// A task is cancelled and retried once it has run this long per page (E5.2).
    pub page_timeout: Duration,
    /// After the first Ctrl-C, how long to wait for tasks in flight before aborting (E7.4).
    pub drain_timeout: Duration,
    /// Debug lines in the run log (E10.2).
    pub verbose: bool,
    /// Encode archives that failed before again, in this run and from the failure record.
    pub retry_failures: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSpec {
    pub name: String,
    /// Tasks at once; `None` means as many as the worker reports.
    pub slots: Option<usize>,
    pub kind: WorkerSpecKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerSpecKind {
    /// On this host, reading and writing staging directly.
    Local,
    /// Reached with ssh; task files travel with xs-rs.
    Ssh {
        host: String,
        /// Scratch root on the worker host (absolute, or `~/…`).
        scratch: String,
        /// The worker host's xs-rs.
        xs_rs: String,
    },
}

impl Options {
    /// The folder that holds `.xdis/`: the input directory, or the input archive's folder.
    pub fn root(&self) -> &Path {
        if self.input.is_dir() {
            &self.input
        } else {
            self.input.parent().unwrap_or(Path::new("/"))
        }
    }
}

/// What one invocation did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Summary {
    pub units: usize,
    pub committed: usize,
    pub skipped: HashMap<SkipReason, usize>,
    pub failed: usize,
    /// Units not encoded because they failed before, unchanged (`xdis failures` lists them).
    pub failed_before: usize,
    /// Units settled by an earlier invocation of this run.
    pub already_settled: usize,
    /// Ctrl-C (or SIGTERM) stopped the run before every unit settled.
    pub interrupted: bool,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// The units are files of a command job, not archives.
    pub files: bool,
}

impl Summary {
    pub fn skipped_total(&self) -> usize {
        self.skipped.values().sum()
    }
}

// ---------------------------------------------------------------------------------------------
// Discovery (E2.1)

#[derive(Debug, Clone)]
struct Candidate {
    path: PathBuf,
    stamp: FileStamp,
    /// The output path, in `--output` mode.
    dst: Option<PathBuf>,
}

struct Discovered {
    candidates: Vec<Candidate>,
    /// `.czbtoavif-work-*` directories that changed recently.
    busy_czbtoavif_dirs: Vec<PathBuf>,
}

fn discover(opts: &Options) -> anyhow::Result<Discovered> {
    if let Job::Xd(x) = &opts.job {
        // fd found them (E13.1); one that is gone by now is left out.
        let mut paths: Vec<&PathBuf> = x.printed.keys().collect();
        paths.sort();
        let candidates = paths
            .into_iter()
            .filter_map(|p| {
                let meta = p.symlink_metadata().ok()?;
                Some(Candidate {
                    path: p.clone(),
                    stamp: FileStamp::from_metadata(&meta),
                    dst: None,
                })
            })
            .collect();
        return Ok(Discovered {
            candidates,
            busy_czbtoavif_dirs: Vec::new(),
        });
    }
    // Test hook: a scan as slow as one of a large tree on a busy pool.
    if let Some(secs) = std::env::var("XDIS_TEST_SLOW_SCAN")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        thread::sleep(Duration::from_secs_f64(secs));
    }
    let dir_mode = opts.input.is_dir();
    let (found, busy) = if dir_mode {
        let (mut found, busy) = walk(&opts.input, &opts.job, SCAN_THREADS)?;
        found.sort();
        (found, busy)
    } else {
        (vec![opts.input.clone()], Vec::new())
    };
    let metas = stat_all(&found, SCAN_THREADS)?;
    let mut destinations = HashMap::new();
    let mut candidates = Vec::with_capacity(found.len());
    for (path, meta) in found.into_iter().zip(metas) {
        let extension = match &opts.job {
            Job::Comics => Some("cbz".to_string()),
            Job::Exec(e) => e.output_extension.clone(),
            Job::Xd(_) => None,
        };
        let with_extension = |p: PathBuf| match &extension {
            Some(ext) => p.with_extension(ext),
            None => p,
        };
        let dst = match &opts.output {
            // In place, an archive is replaced at its own path, `.zip` included, as czbtoavif does.
            None if matches!(opts.job, Job::Comics) => None,
            // In place, a command whose output has another extension writes beside its input.
            None => Some(with_extension(path.clone())).filter(|d| *d != path),
            Some(root) => {
                let relative = if dir_mode {
                    path.strip_prefix(&opts.input)
                        .expect("found under the input")
                        .to_path_buf()
                } else {
                    PathBuf::from(path.file_name().expect("an archive has a file name"))
                };
                let dst = with_extension(root.join(relative));
                if let Some(other) = destinations.insert(dst.clone(), path.clone()) {
                    bail!(
                        "{} and {} would both be written to {}",
                        other.display(),
                        path.display(),
                        dst.display()
                    );
                }
                Some(dst)
            }
        };
        candidates.push(Candidate {
            stamp: FileStamp::from_metadata(&meta),
            path,
            dst,
        });
    }
    Ok(Discovered {
        candidates,
        busy_czbtoavif_dirs: busy,
    })
}

/// Threads for the input scan. Its directory reads and `stat`s wait on the disk, and a busy ZFS
/// pool serves many of them at once much faster than one after another.
const SCAN_THREADS: usize = 16;

/// The files under `root` that `job` takes, and the `.czbtoavif-work-*` directories that changed
/// recently, read by `threads` threads at once. `.xdis` directories are skipped.
fn walk(root: &Path, job: &Job, threads: usize) -> anyhow::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    struct Queue {
        dirs: Vec<PathBuf>,
        /// Directories being read now; the walk is over when none are and none wait.
        reading: usize,
        error: Option<anyhow::Error>,
    }
    let queue = std::sync::Mutex::new(Queue {
        dirs: vec![root.to_path_buf()],
        reading: 0,
        error: None,
    });
    let more = std::sync::Condvar::new();
    let results = std::sync::Mutex::new((Vec::new(), Vec::new()));
    thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                let (mut found, mut busy) = (Vec::new(), Vec::new());
                loop {
                    let dir = {
                        let mut q = queue.lock().expect("scan queue");
                        loop {
                            if q.error.is_some() {
                                break None;
                            }
                            if let Some(d) = q.dirs.pop() {
                                q.reading += 1;
                                break Some(d);
                            }
                            if q.reading == 0 {
                                break None;
                            }
                            q = more.wait(q).expect("scan queue");
                        }
                    };
                    let Some(dir) = dir else { break };
                    let mut subdirs = Vec::new();
                    let read = read_dir_once(&dir, job, &mut subdirs, &mut found, &mut busy);
                    let mut q = queue.lock().expect("scan queue");
                    q.reading -= 1;
                    match read {
                        Ok(()) => q.dirs.extend(subdirs),
                        Err(e) => {
                            q.error.get_or_insert(e);
                        }
                    }
                    more.notify_all();
                }
                let mut r = results.lock().expect("scan results");
                r.0.extend(found);
                r.1.extend(busy);
            });
        }
    });
    if let Some(e) = queue.into_inner().expect("scan queue").error {
        return Err(e);
    }
    Ok(results.into_inner().expect("scan results"))
}

fn read_dir_once(
    dir: &Path,
    job: &Job,
    subdirs: &mut Vec<PathBuf>,
    found: &mut Vec<PathBuf>,
    busy: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .with_context(|| format!("read {}", path.display()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind.is_dir() {
            if name.starts_with(".czbtoavif-work-") {
                if guard::recently_changed(&path) {
                    busy.push(path);
                }
            } else if !guard::is_work_dir(&name) {
                subdirs.push(path);
            }
        } else if kind.is_file() && job.matches(&entry.file_name()) {
            found.push(path);
        }
    }
    Ok(())
}

/// The metadata of each of `paths`, in order, read by `threads` threads at once.
fn stat_all(paths: &[PathBuf], threads: usize) -> anyhow::Result<Vec<fs::Metadata>> {
    let per = paths.len().div_ceil(threads.max(1)).max(1);
    thread::scope(|scope| {
        let parts: Vec<_> = paths
            .chunks(per)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|p| {
                            p.symlink_metadata()
                                .with_context(|| format!("read {}", p.display()))
                        })
                        .collect::<anyhow::Result<Vec<_>>>()
                })
            })
            .collect();
        let mut all = Vec::with_capacity(paths.len());
        for part in parts {
            all.extend(part.join().expect("scan thread")?);
        }
        Ok(all)
    })
}

// ---------------------------------------------------------------------------------------------
// Staging layout

struct Layout {
    run_id: String,
    /// Beside the inputs: the error log.
    run_dir: PathBuf,
    /// The units' pages and chunks: under `run_dir`, or under the configured staging.
    units: PathBuf,
}

impl Layout {
    fn new(opts: &Options, run_id: &str) -> Self {
        let run_dir = guard::work_dir(opts.root()).join("runs").join(run_id);
        let units = match &opts.staging {
            Some(staging) => staging.join(run_id).join("units"),
            None => run_dir.join("units"),
        };
        Layout {
            run_id: run_id.to_string(),
            run_dir,
            units,
        }
    }

    /// The root that task directories are relative to, for transports.
    fn units_root(&self) -> PathBuf {
        self.units.clone()
    }
    fn task_dirs(&self, task_id: i64, unit: i64, idx: u32) -> TaskDirs {
        let unit = PathBuf::from(unit.to_string());
        TaskDirs {
            task_id,
            input: unit.join("tasks").join(idx.to_string()),
            output: unit.join("incoming").join(idx.to_string()),
        }
    }
    fn unit_dir(&self, unit: i64) -> PathBuf {
        self.units.join(unit.to_string())
    }
    fn tasks_dir(&self, unit: i64) -> PathBuf {
        self.unit_dir(unit).join("tasks")
    }
    fn incoming(&self, unit: i64, idx: u32) -> PathBuf {
        self.unit_dir(unit).join("incoming").join(idx.to_string())
    }
    fn done(&self, unit: i64, idx: u32) -> PathBuf {
        self.unit_dir(unit).join("done").join(idx.to_string())
    }
    fn errors_log(&self) -> PathBuf {
        self.run_dir.join("errors.log")
    }
    /// The packed archive, in the folder it is published to (so the rename or link stays on one
    /// filesystem).
    fn part(&self, unit: i64, publish_to: &Path) -> PathBuf {
        let folder = publish_to.parent().unwrap_or(Path::new("/"));
        folder.join(format!(".xdis-part-{}-{unit}", self.run_id))
    }
}

fn remove_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn current_stamp(path: &Path) -> Option<FileStamp> {
    let meta = path.symlink_metadata().ok()?;
    meta.is_file().then(|| FileStamp::from_metadata(&meta))
}

/// Creates `dir` and its parents below `root`, refusing any that exists as something other than a
/// real directory (a symlink included), as czbtoavif does.
fn create_output_dirs(dir: &Path, root: &Path) -> Result<(), String> {
    let relative = dir.strip_prefix(root).map_err(|e| e.to_string())?;
    let mut current = root.to_path_buf();
    fs::create_dir_all(root).map_err(|e| format!("create {}: {e}", root.display()))?;
    for part in relative.components() {
        current.push(part.as_os_str());
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let meta = current
                    .symlink_metadata()
                    .map_err(|e| format!("check {}: {e}", current.display()))?;
                if !meta.is_dir() {
                    return Err(format!(
                        "output parent must be a real directory: {}",
                        current.display()
                    ));
                }
            }
            Err(e) => return Err(format!("create {}: {e}", current.display())),
        }
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

// ---------------------------------------------------------------------------------------------
// Work done off the main thread

enum Planned {
    Skip(SkipReason),
    /// The tasks, and the source's stamp if planning changed its ctime.
    Tasks(Vec<TaskSpec>, Option<FileStamp>),
}

struct PlanJob {
    job: Job,
    src: PathBuf,
    stamp: FileStamp,
    dst: Option<PathBuf>,
    tasks_dir: PathBuf,
    chunk_pages: usize,
}

fn plan_unit(job: &PlanJob) -> Result<Planned, String> {
    if current_stamp(&job.src) != Some(job.stamp) {
        return Err("source archive changed or disappeared before planning".into());
    }
    if let Some(dst) = &job.dst {
        match dst.symlink_metadata() {
            Ok(meta) if meta.is_file() => return Ok(Planned::Skip(SkipReason::Exists)),
            Ok(_) => {
                return Err(format!(
                    "output path exists but is not a regular file: {}",
                    dst.display()
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("check output path: {e}")),
        }
    }
    if let Job::Xd(x) = &job.job {
        return task::plan_xd(x, &job.src, job.stamp, &job.tasks_dir)
            .map(|(tasks, stamp)| Planned::Tasks(tasks, Some(stamp)));
    }
    if let Job::Exec(e) = &job.job {
        return task::plan_exec(e, &job.src, job.stamp, &job.tasks_dir)
            .map(|(tasks, stamp)| Planned::Tasks(tasks, Some(stamp)));
    }
    if job.stamp.size == 0 {
        return Ok(Planned::Skip(SkipReason::Empty));
    }
    if xdis_zip::classify(&job.src).map_err(|e| e.to_string())? == Classification::NoWork {
        return Ok(Planned::Skip(SkipReason::NoWork));
    }
    let plan = xdis_zip::plan(&job.src).map_err(|e| e.to_string())?;
    if plan.pages.is_empty() {
        return Ok(Planned::Skip(SkipReason::NoWork));
    }
    let tmp = job.tasks_dir.with_extension("tmp");
    remove_dir(&tmp)
        .and_then(|()| remove_dir(&job.tasks_dir))
        .map_err(|e| format!("clear staging: {e}"))?;
    let chunks =
        xdis_zip::extract_chunks(&job.src, &plan, job.chunk_pages, &tmp).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &job.tasks_dir).map_err(|e| format!("publish staging: {e}"))?;
    Ok(Planned::Tasks(
        chunks.into_iter().map(TaskSpec::Chunk).collect(),
        None,
    ))
}

struct PackJob {
    src: PathBuf,
    stamp: FileStamp,
    chunks: Vec<TaskSpec>,
    done_dirs: Vec<PathBuf>,
    part: PathBuf,
    output_dirs: Option<(PathBuf, PathBuf)>,
    smaller_only: bool,
    /// In place: the part takes the source's permissions before it is made durable.
    permissions_from: Option<PathBuf>,
    /// With staging on another disk: the archive is packed, verified and hashed here, then
    /// copied to `part` in one sequential write (checked against the hash as it is copied).
    build: Option<PathBuf>,
    writes: Gate,
}

/// Copies `from` to `to` (replacing it), and returns the size and xxh3-128 of what was written.
fn copy_hashed(from: &Path, to: &Path) -> io::Result<(u64, String)> {
    let mut src = File::open(from)?;
    let mut dst = File::create(to)?;
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    let mut buf = vec![0u8; 4 << 20];
    let mut size = 0;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    dst.flush()?;
    Ok((size, format!("{:032x}", hasher.digest128())))
}

/// E6.1 step 1, on the pack thread: the part gets the source's permissions (in place) and is
/// synced to disk. A failure removes the part.
fn make_durable(part: &Path, permissions_from: Option<&Path>) -> Result<(), String> {
    let durable = || -> Result<(), String> {
        let file = File::options()
            .write(true)
            .open(part)
            .map_err(|e| format!("open part: {e}"))?;
        if let Some(src) = permissions_from {
            let meta = src
                .symlink_metadata()
                .map_err(|e| format!("read input metadata: {e}"))?;
            file.set_permissions(meta.permissions())
                .map_err(|e| format!("preserve source permissions: {e}"))?;
        }
        file.sync_all().map_err(|e| format!("sync the new archive: {e}"))
    };
    durable().inspect_err(|_| {
        let _ = remove_file(part);
    })?;
    crash_point(1);
    Ok(())
}

enum Packed {
    Part {
        size: u64,
        xxh3: String,
    },
    NotSmaller,
    /// An xd command finished and what it made is published.
    Xd(task::XdDone),
}

fn pack_unit(job: &PackJob) -> Result<Packed, String> {
    if current_stamp(&job.src) != Some(job.stamp) {
        return Err("source archive changed while it was being processed. Original retained.".into());
    }
    if let [TaskSpec::Exec(_)] = job.chunks.as_slice() {
        if let Some((dir, root)) = &job.output_dirs {
            create_output_dirs(dir, root)?;
        }
        let (size, xxh3) = task::pack_exec(&job.done_dirs[0], &job.part)?;
        make_durable(&job.part, job.permissions_from.as_deref())?;
        return Ok(Packed::Part { size, xxh3 });
    }
    let chunks: Vec<ChunkSpec> = job
        .chunks
        .iter()
        .filter_map(|c| match c {
            TaskSpec::Chunk(c) => Some(c.clone()),
            TaskSpec::Exec(_) => None,
        })
        .collect();
    let plan = xdis_zip::plan(&job.src).map_err(|e| e.to_string())?;
    let planned: Vec<_> = chunks.iter().flat_map(|c| c.pages.iter().cloned()).collect();
    if plan.pages != planned {
        return Err("source archive no longer matches its plan. Original retained.".into());
    }
    let mut avif_for = HashMap::new();
    let mut expected = Vec::with_capacity(planned.len());
    for (chunk, dir) in chunks.iter().zip(&job.done_dirs) {
        let manifest = read_manifest(dir)?;
        for (page, m) in chunk.pages.iter().zip(&manifest.pages) {
            avif_for.insert(page.n, dir.join(&m.file));
            expected.push(ExpectedPage {
                target: page.target.clone(),
                size: m.size,
                xxh3: m.xxh3.clone(),
            });
        }
    }
    if let Some((dir, root)) = &job.output_dirs {
        create_output_dirs(dir, root)?;
    }
    remove_file(&job.part).map_err(|e| format!("remove stale {}: {e}", job.part.display()))?;
    let target = job.build.as_deref().unwrap_or(&job.part);
    remove_file(target).map_err(|e| format!("remove stale {}: {e}", target.display()))?;
    let packed = xdis_zip::pack(&job.src, &plan, |n| avif_for[&n].clone(), target)
        .and_then(|size| xdis_zip::verify(target, plan.member_count, &expected).map(|()| size));
    let size = match packed {
        Ok(size) => size,
        Err(e) => {
            let _ = remove_file(target);
            return Err(format!("pack: {e}"));
        }
    };
    if job.smaller_only && size >= job.stamp.size {
        let _ = remove_file(target);
        return Ok(Packed::NotSmaller);
    }
    let (_, xxh3) = xdis_zip::hash_file(target).map_err(|e| format!("hash {}: {e}", target.display()))?;
    if let Some(build) = &job.build {
        // One sequential write into the library, checked as it goes.
        let copied = job.writes.run(|| copy_hashed(build, &job.part));
        let _ = remove_file(build);
        match copied {
            Ok((n, h)) if n == size && h == xxh3 => {}
            Ok(_) => {
                let _ = remove_file(&job.part);
                return Err("the copy into the library does not match the packed archive".into());
            }
            Err(e) => {
                let _ = remove_file(&job.part);
                return Err(format!("copy into the library: {e}"));
            }
        }
    }
    make_durable(&job.part, job.permissions_from.as_deref())?;
    Ok(Packed::Part { size, xxh3 })
}

fn read_manifest(dir: &Path) -> Result<Manifest, String> {
    let path = dir.join(xdis_jobs::comics::MANIFEST_FILE);
    let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))
}

enum Event {
    /// A failed file was read for the failure record.
    Hashed {
        path: PathBuf,
        stamp: FileStamp,
        result: Result<String, String>,
    },
    Planned {
        unit: i64,
        result: Result<Planned, String>,
    },
    Packed {
        unit: i64,
        result: Result<Packed, String>,
    },
    /// E6.1 steps 3 to 5 ran on a thread: the unit is published, or why not.
    Published {
        unit: i64,
        result: Result<UnitEnd, String>,
    },
    /// A settled unit's staging was removed, on a thread.
    Cleaned(Result<(), String>),
    /// From worker `worker`'s session number `seq`. Events from an earlier session are ignored.
    Session {
        worker: usize,
        seq: u32,
        event: SessionEvent,
    },
    /// An ssh worker was reached, given xdis, and its session started (or not).
    Connected {
        worker: usize,
        seq: u32,
        result: Result<Connected, String>,
    },
    Pushed {
        worker: usize,
        seq: u32,
        results: Vec<(i64, Outcome)>,
        /// Bytes of the task directories, for the display.
        bytes: u64,
    },
    Pulled {
        worker: usize,
        seq: u32,
        results: Vec<(i64, Outcome)>,
        bytes: u64,
    },
    /// A line typed at a mismatch prompt, or `None` once stdin is closed (E8.3).
    Answer(Option<String>),
    /// A key or line typed at the full-screen view.
    Typed(crate::keys::Input),
    /// The first or second Ctrl-C (or SIGTERM). A third exits at once.
    Interrupt(u32),
}

struct Connected {
    session: Session,
    /// Set when xdis was copied or built on the worker for this session.
    installed: Option<String>,
}

/// At most `n` holders at once: a thread waits in [`Gate::run`] for its turn.
#[derive(Clone)]
struct Gate(Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>, usize);

impl Gate {
    fn new(n: usize) -> Self {
        Gate(
            Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new())),
            n.max(1),
        )
    }

    fn run<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Held<'a>(&'a Gate);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                let (count, freed) = &*(self.0).0;
                *count.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
                freed.notify_one();
            }
        }
        let (count, freed) = &*self.0;
        let mut held = count.lock().unwrap_or_else(|e| e.into_inner());
        while *held >= self.1 {
            held = freed.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        *held += 1;
        drop(held);
        let _held = Held(self);
        f()
    }
}

/// Runs `f` on a new thread and sends its result as an event, turning a panic into an error.
fn spawn_unit_work<T: Send + 'static>(
    events: &Sender<Event>,
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
    wrap: impl FnOnce(Result<T, String>) -> Event + Send + 'static,
) {
    let events = events.clone();
    thread::spawn(move || {
        let result = panic::catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|p| Err(panic_message(&p)));
        let _ = events.send(wrap(result));
    });
}

fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    let text = p
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into());
    format!("internal error: {text}")
}

// ---------------------------------------------------------------------------------------------
// The coordinator loop

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Planning,
    Encoding,
    Packing,
    /// Its commit (rename and folder sync) runs on a thread.
    Publishing,
}

struct OpenUnit {
    record: UnitRecord,
    dst: Option<PathBuf>,
    phase: Phase,
    chunks: Vec<TaskSpec>,
    task_ids: Vec<i64>,
    failures: Vec<u32>,
    remaining: usize,
    in_flight: usize,
    /// Set when a task gave up: the unit fails once its in-flight tasks return.
    failed: Option<String>,
    /// Chunks that only a worker with the baseline's output may encode (E8.3, E8.6).
    baseline_only: HashSet<u32>,
    /// Packing waits for the answer about mixed chunks (E8.6).
    awaiting_mixed: bool,
    /// The original and encoded bytes of the pages of the chunks done so far.
    bytes_in: u64,
    bytes_out: u64,
}

impl OpenUnit {
    fn publish_to(&self) -> &Path {
        self.dst.as_deref().unwrap_or(&self.record.path)
    }
}

/// A task ready to run, ordered so the earliest archive goes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Ready {
    ordinal: u64,
    unit: i64,
    idx: u32,
}

/// Why a task in flight was cancelled by the coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelWhy {
    /// It ran past its deadline: retried as a transient failure.
    Deadline,
    /// Its unit failed: the result no longer matters.
    UnitFailed,
}

/// Where a leased task is. Local tasks are only ever `Sent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Its input is being copied to the worker.
    Pushing,
    /// `run_task` was sent.
    Sent,
    /// The worker finished it; its output is being copied back.
    Pulling,
}

struct InFlight {
    unit: i64,
    idx: u32,
    lease: Lease,
    stage: Stage,
    /// Set while `Sent`, and again from when the worker starts it: a task may wait in an ssh
    /// worker's queue first.
    deadline: Option<Instant>,
    /// How long it may run.
    timeout: Duration,
    cancelled: Option<CancelWhy>,
    /// The output files to pull, from the worker's manifest.
    files: Vec<String>,
    /// The fingerprint of the session that ran it (E8.6).
    fingerprint: Option<String>,
}

/// What an ssh worker needs to be reached and deployed to.
struct Remote {
    ssh: Arc<Ssh>,
    xs: Arc<XsRsTransport>,
    scratch: String,
    deploy: Arc<DeploySource>,
    /// `xdis worker` arguments that name the job.
    job_args: Vec<String>,
}

/// One configured worker and its current session.
struct Worker {
    name: String,
    /// Tasks at once: the configured count capped by what the worker reports, or what it reports
    /// (0 until then).
    slots: usize,
    configured_slots: Option<usize>,
    remote: Option<Remote>,
    transport: Arc<dyn Transport>,
    session: Option<Session>,
    /// The session's scratch root on the worker host (ssh workers).
    scratch: Option<String>,
    /// Numbers this worker's sessions; events carry it.
    seq: u32,
    in_flight: HashMap<i64, InFlight>,
    /// When to start the next session, after a lost one.
    restart_at: Option<Instant>,
    /// Sessions in a row that ended without finishing a task.
    failures_in_row: u32,
    finished_a_task: bool,
    /// Set while an ssh worker is being reached and deployed to; cancelling it stops that.
    connecting: Option<CancelToken>,
    /// Events of the session being connected that arrived before the session did.
    early: Vec<SessionEvent>,
    pushes: usize,
    pulls: usize,
    to_pull: VecDeque<i64>,
    /// The session's fingerprint (E8).
    fingerprint: Option<Fingerprint>,
    /// The fingerprint is approved: the worker gets tasks.
    approved: bool,
    /// Excluded for the rest of this invocation: never restarted.
    excluded: bool,
    /// Tasks that finished while the fingerprint awaited a decision (E8.5).
    held: Vec<InFlight>,
    /// Pages encoded, and bytes pushed and pulled, for the display (E10.1).
    pages: Meter,
    pushed: Meter,
    pulled: Meter,
    /// Free and total scratch bytes, from the last heartbeat (E9.2). Nothing is pushed before
    /// the session's first heartbeat.
    space: Option<(u64, u64)>,
    heard: bool,
    /// Bytes of the pushes running, and of those started since that heartbeat.
    pushing_bytes: u64,
    unreported: u64,
    /// A push is held back for space; the operator has been told.
    waiting_for_space: bool,
    /// The worker's machine, from its last sample, and its CPU use over the last samples.
    host: Option<xdis_proto::HostStats>,
    cpu_history: VecDeque<u8>,
    /// Physical cores chosen at the keyboard; given to every session of this worker.
    cores: Option<u32>,
}

impl Worker {
    fn ready(&self) -> bool {
        self.approved && !self.excluded && self.session.as_ref().is_some_and(|s| s.slots.is_some())
    }

    /// The tasks this worker keeps: its slots locally, and [`REMOTE_DEPTH`] × slots pushed or
    /// queued for an ssh worker (E4.3).
    fn depth(&self) -> usize {
        if self.remote.is_some() {
            self.slots * REMOTE_DEPTH
        } else {
            self.slots
        }
    }

    /// More tasks this worker should be given now to hold `depth`.
    fn wants_to(&self, depth: usize) -> usize {
        let active = self
            .in_flight
            .values()
            .filter(|f| f.stage != Stage::Pulling)
            .count();
        depth.saturating_sub(active)
    }

    /// Forgets transfers and stops the ones running: their results will be ignored.
    fn reset_transfers(&mut self) {
        self.transport.cancel_all();
        self.pushes = 0;
        self.pulls = 0;
        self.pushing_bytes = 0;
        self.unreported = 0;
        self.space = None;
        self.heard = false;
        self.to_pull.clear();
        self.early.clear();
        if let Some(c) = self.connecting.take() {
            c.cancel();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Running,
    /// No new units or tasks; tasks in flight finish, and finished units are packed and published.
    Draining {
        until: Instant,
    },
}

struct Driver<'a, W: Write> {
    ledger: &'a mut Ledger,
    opts: &'a Options,
    layout: Layout,
    out: Display<W>,
    events_tx: Sender<Event>,
    events: Receiver<Event>,
    workers: Vec<Worker>,
    mode: Mode,
    pending: VecDeque<(UnitRecord, Option<PathBuf>)>,
    open: HashMap<i64, OpenUnit>,
    ready: BTreeSet<Ready>,
    /// Tasks waiting out a retry backoff.
    delayed: Vec<(Instant, Ready)>,
    summary: Summary,
    /// xd prints only what commands print (E13.5): set when a failure was already shown that way.
    failure_shown: bool,
    settled: usize,
    /// Staging removals and failure hashes running on threads; the run ends once they are done.
    cleaning: usize,
    /// Failed files still to be hashed for the failure record, and the hashes running now.
    to_hash: VecDeque<(PathBuf, FileStamp)>,
    hashing: usize,
    /// Test hook: `XDIS_TEST_STALL=N:SECS` blocks the loop once, for SECS, after N units settle,
    /// as a slow ledger disk does.
    stall: Option<(usize, Duration)>,
    mismatch: mismatch::State,
    /// Pages encoded by this invocation (E10.1).
    pages_done: u64,
    /// When this invocation started, and archives settled over the last 10 minutes, for the
    /// elapsed time and the estimate of what is left.
    started: Instant,
    settles: Meter,
    /// Turns for planning and packing threads.
    plans: Gate,
    packs: Gate,
    writes: Gate,
    /// Keys typed at the full-screen view, and the machine they act on.
    keys: Option<crate::keys::Keys>,
    selected: usize,
}

/// Runs (or resumes) `run` to the end. The caller holds the run lock, and installed `signals`
/// (SIGINT and SIGTERM) before taking it, so a Ctrl-C at any moment of the run is handled (E7).
pub fn run(
    ledger: &mut Ledger,
    run: &RunRecord,
    opts: &Options,
    signals: Signals,
    out: impl Write,
) -> anyhow::Result<Summary> {
    // The only thread that takes the signals (see `interrupt_signals`). It starts before the scan,
    // which can take minutes on a large tree: a Ctrl-C then ends the process at once, because
    // nothing has started yet. Once the loop runs, it drains and then aborts (E7).
    let interrupts: Arc<std::sync::Mutex<Option<Sender<Event>>>> = Arc::default();
    let mut signals = signals;
    let signal_handle = signals.handle();
    {
        let interrupts = interrupts.clone();
        thread::spawn(move || {
            let _ = signal_mask(SigmaskHow::SIG_UNBLOCK);
            let mut count = 0;
            for _ in signals.forever() {
                let Some(tx) = interrupts.lock().ok().and_then(|t| t.clone()) else {
                    crate::tui::restore_terminal();
                    eprintln!("Interrupted before any work started. Rerun the same command to resume.");
                    std::process::exit(130);
                };
                count += 1;
                if count >= 3 {
                    crate::tui::restore_terminal();
                    eprintln!("Interrupted. Rerun the same command to resume.");
                    std::process::exit(130);
                }
                let _ = tx.send(Event::Interrupt(count));
            }
        });
    }
    let discovered = discover(opts)?;
    if !opts.ignore_czbtoavif && !discovered.busy_czbtoavif_dirs.is_empty() {
        bail!(
            "czbtoavif may still be working here: {} changed in the last 10 minutes (pass --ignore-czbtoavif \
             if it is not)",
            discovered.busy_czbtoavif_dirs[0].display()
        );
    }
    let new_units: Vec<NewUnit> = discovered
        .candidates
        .iter()
        .enumerate()
        .map(|(i, c)| NewUnit {
            path: c.path.clone(),
            ordinal: i as u64,
            stamp: c.stamp,
        })
        .collect();
    ledger.add_units(&run.id, &new_units)?;
    ledger.requeue_leased(&run.id, "xdis restarted")?;

    let layout = Layout::new(opts, &run.id);
    let (events_tx, events) = mpsc::channel();
    ledger.end_open_sessions(&run.id, "coordinator restarted")?;
    let workers = make_workers(opts, &layout)?;
    let mismatch = mismatch::State::load(ledger, &run.id)?;
    let quiet = matches!(opts.job, Job::Xd(_));
    let mut out = Display::new(out, display::Mode::from_env(quiet));
    out.set_quiet(quiet);
    let log = opts.state_dir.join("logs").join(format!("{}.log", run.id));
    out.publish_to(opts.state_dir.join(crate::display::LIVE_FILE));
    match out.log_to(&log, opts.verbose) {
        Ok(()) => out.log_line(
            "INFO",
            &format!(
                "xdis {} ({}) run {}: {}",
                env!("CARGO_PKG_VERSION"),
                env!("XDIS_GIT_REV"),
                run.id,
                opts.input.display()
            ),
        ),
        Err(e) => {
            let _ = writeln!(out, "Cannot write the run log {}: {e}", log.display());
        }
    }
    let mut driver = Driver {
        ledger,
        opts,
        layout,
        out,
        events_tx,
        events,
        workers,
        mode: Mode::Running,
        pending: VecDeque::new(),
        open: HashMap::new(),
        ready: BTreeSet::new(),
        delayed: Vec::new(),
        failure_shown: false,
        summary: Summary {
            files: matches!(opts.job, Job::Exec(_)),
            ..Summary::default()
        },
        settled: 0,
        cleaning: 0,
        to_hash: VecDeque::new(),
        hashing: 0,
        stall: std::env::var("XDIS_TEST_STALL").ok().and_then(|v| {
            let (n, secs) = v.split_once(':')?;
            Some((n.parse().ok()?, Duration::from_secs_f64(secs.parse().ok()?)))
        }),
        mismatch,
        pages_done: 0,
        started: Instant::now(),
        settles: Meter::new(Duration::from_secs(600)),
        plans: Gate::new(PLANS_MAX),
        packs: Gate::new(PACKS_MAX),
        writes: Gate::new(WRITES_MAX),
        keys: None,
        selected: 0,
    };
    if driver.out.is_tui() {
        let tx = driver.events_tx.clone();
        driver.keys = crate::keys::Keys::start(move |input| tx.send(Event::Typed(input)).is_ok());
    }
    driver.reconcile(&discovered.candidates)?;
    driver.known_failures(&discovered.candidates)?;
    *interrupts.lock().expect("interrupts") = Some(driver.events_tx.clone());
    let result = driver.main_loop();
    signal_handle.close();
    let interrupted = match result {
        Ok(interrupted) => interrupted,
        Err(e) => {
            driver.stop_workers("the coordinator failed");
            return Err(e);
        }
    };
    driver.stop_workers(if interrupted {
        "interrupted"
    } else {
        "run finished"
    });
    let mut summary = driver.summary.clone();
    summary.interrupted = interrupted;
    // A run with failures stays active, with its errors.log, whether they happened now or in an
    // earlier invocation; the failure record keeps them from being encoded again.
    let any_failed = summary.failed > 0
        || driver
            .ledger
            .units(&run.id)?
            .iter()
            .any(|u| u.state == UnitState::Failed);
    if !any_failed && !interrupted {
        driver.ledger.set_run_state(&run.id, RunState::Completed)?;
        let _ = remove_dir(&driver.layout.run_dir);
        if let Some(staging) = &driver.opts.staging {
            let _ = remove_dir(&staging.join(&run.id));
        }
    }
    Ok(summary)
}

fn make_workers(opts: &Options, layout: &Layout) -> anyhow::Result<Vec<Worker>> {
    let units_root = layout.units_root();
    let deploy =
        Arc::new(DeploySource::from_env(opts.state_dir.join("deploy")).context("find this executable")?);
    let mut workers = Vec::new();
    for spec in &opts.workers {
        let (transport, remote): (Arc<dyn Transport>, Option<Remote>) = match &spec.kind {
            WorkerSpecKind::Local => (
                Arc::new(LocalTransport {
                    root: units_root.clone(),
                }),
                None,
            ),
            WorkerSpecKind::Ssh { host, scratch, xs_rs } => {
                let ssh = Arc::new(
                    Ssh::new(&opts.state_dir.join("ssh"), &spec.name, host)
                        .with_context(|| format!("write the ssh config for worker {}", spec.name))?,
                );
                let xs = Arc::new(XsRsTransport::new(
                    opts.xs_rs.clone(),
                    xs_rs.clone(),
                    ssh.rsh(),
                    host.clone(),
                    units_root.clone(),
                    opts.state_dir.join("tmp"),
                ));
                let remote = Remote {
                    ssh,
                    xs: xs.clone(),
                    scratch: scratch.clone(),
                    deploy: deploy.clone(),
                    job_args: opts.job.worker_args(),
                };
                (xs, Some(remote))
            }
        };
        workers.push(Worker {
            name: spec.name.clone(),
            slots: spec.slots.unwrap_or(0),
            configured_slots: spec.slots,
            remote,
            transport,
            session: None,
            scratch: None,
            seq: 0,
            in_flight: HashMap::new(),
            restart_at: Some(Instant::now()),
            failures_in_row: 0,
            finished_a_task: false,
            connecting: None,
            early: Vec::new(),
            pushes: 0,
            pulls: 0,
            to_pull: VecDeque::new(),
            fingerprint: None,
            approved: false,
            excluded: false,
            held: Vec::new(),
            pages: Meter::default(),
            pushed: Meter::default(),
            pulled: Meter::default(),
            space: None,
            heard: false,
            pushing_bytes: 0,
            unreported: 0,
            waiting_for_space: false,
            host: None,
            cpu_history: VecDeque::new(),
            cores: None,
        });
    }
    Ok(workers)
}

/// Reaches an ssh worker, deploys xdis to it, and starts its session. Runs on its own thread.
fn connect_remote(
    r: &Remote,
    name: &str,
    run_id: &str,
    session_id: &str,
    slots: Option<usize>,
    cancel: &CancelToken,
    on_event: impl Fn(SessionEvent) + Send + Sync + 'static,
) -> Result<Connected, String> {
    let deployed = crate::remote::deploy(&r.ssh, &r.xs, &r.scratch, &r.deploy, cancel)?;
    let script = crate::remote::worker_script(&deployed, slots, &r.xs.remote_xs_rs, &r.job_args);
    let session = Session::spawn(r.ssh.command(&script), name, run_id, session_id, on_event)
        .map_err(|e| format!("start {}: {e}", r.ssh.program.display()))?;
    Ok(Connected {
        session,
        installed: deployed.installed.then_some(deployed.exe),
    })
}

impl<W: Write> Driver<'_, W> {
    /// Brings every unit to a state this process can continue from, and queues the unsettled ones.
    fn reconcile(&mut self, candidates: &[Candidate]) -> anyhow::Result<()> {
        let by_path: HashMap<&Path, &Candidate> = candidates.iter().map(|c| (c.path.as_path(), c)).collect();
        let units = self.ledger.units(&self.layout.run_id)?;
        let mut intents: HashMap<i64, CommitIntent> = self
            .ledger
            .intents(&self.layout.run_id)?
            .into_iter()
            .map(|i| (i.unit_id, i))
            .collect();
        self.summary.units = units
            .iter()
            .filter(|u| by_path.contains_key(u.path.as_path()))
            .count();
        for unit in units {
            let Some(candidate) = by_path.get(unit.path.as_path()) else {
                if !unit.state.is_settled() {
                    self.ledger
                        .settle_unit(unit.id, &UnitEnd::Failed("the source archive is gone".into()))?;
                    remove_dir(&self.layout.unit_dir(unit.id))?;
                }
                continue;
            };
            let dst = candidate.dst.clone();
            let mut state = unit.state;
            if let Some(intent) = intents.remove(&unit.id) {
                match self.recover_commit(&intent, &unit.path)? {
                    Some(end) => {
                        self.settle(unit.id, &unit.path, end)?;
                        remove_dir(&self.layout.unit_dir(unit.id))?;
                        continue;
                    }
                    None => state = UnitState::Encoding,
                }
            }
            let stale = unit.stamp != candidate.stamp;
            // A failure stays one across a Ctrl-C and resume, unless the file has changed since or
            // --retry-failures asks for it again (plan.md step 10).
            let keep_failure = state == UnitState::Failed
                && !self.opts.retry_failures
                && unit.stamp.size == candidate.stamp.size
                && unit.stamp.mtime_ns == candidate.stamp.mtime_ns;
            match state {
                UnitState::Failed if keep_failure => {
                    self.summary.already_settled += 1;
                    remove_dir(&self.layout.unit_dir(unit.id))?;
                    continue;
                }
                UnitState::Committed | UnitState::Skipped => {
                    self.summary.already_settled += 1;
                    // Staging left by a crash between settling and cleaning up (E6.2).
                    remove_dir(&self.layout.unit_dir(unit.id))?;
                    continue;
                }
                // `committing` without an intent cannot happen (both are written in one
                // transaction); treat it like `finalizing`.
                UnitState::Finalizing | UnitState::Committing => {
                    let publish_to = dst.clone().unwrap_or_else(|| unit.path.clone());
                    remove_file(&self.layout.part(unit.id, &publish_to))?;
                    state = UnitState::Encoding;
                }
                _ => {}
            }
            let staging_lost = state == UnitState::Encoding && !self.layout.tasks_dir(unit.id).is_dir();
            if stale || staging_lost || matches!(state, UnitState::Failed | UnitState::Planning) {
                remove_dir(&self.layout.unit_dir(unit.id))?;
                self.ledger.reset_unit(unit.id, candidate.stamp)?;
                state = UnitState::Pending;
            } else if state != unit.state {
                self.ledger.set_unit_state(unit.id, state)?;
            }
            remove_dir(&self.layout.unit_dir(unit.id).join("incoming"))?;
            let record = self.ledger.unit(unit.id)?;
            if state == UnitState::Encoding {
                self.open_encoding(record, dst)?;
            } else {
                self.pending.push_back((record, dst));
            }
        }
        Ok(())
    }

    /// Runs until every unit settles (`Ok(false)`) or Ctrl-C stops the run (`Ok(true)`).
    fn main_loop(&mut self) -> anyhow::Result<bool> {
        loop {
            self.maintain_workers()?;
            self.pump_pulls();
            self.pump_hashes();
            match self.mode {
                Mode::Running => {
                    self.fill_window()?;
                    self.dispatch()?;
                    if self.open.is_empty() && self.pending.is_empty() && self.cleaning == 0 {
                        return Ok(false);
                    }
                }
                Mode::Draining { until } => {
                    if self.open.is_empty() && self.pending.is_empty() && self.cleaning == 0 {
                        return Ok(false);
                    }
                    let busy = self.in_flight_total() > 0
                        || self.cleaning > 0
                        || self.open.values().any(|u| u.phase != Phase::Encoding);
                    if !busy {
                        return Ok(true);
                    }
                    if Instant::now() >= until {
                        let _ = writeln!(self.out, "Drain timeout reached: aborting.");
                        self.abort()?;
                        return Ok(true);
                    }
                }
            }
            match self.events.recv_timeout(self.next_wakeup()) {
                Ok(Event::Interrupt(1)) => self.start_drain(),
                Ok(Event::Interrupt(_)) => {
                    let _ = writeln!(self.out, "Aborting.");
                    self.abort()?;
                    return Ok(true);
                }
                Ok(event) => {
                    self.handle(event)?;
                    if let Some((_, pause)) = self.stall.filter(|(after, _)| self.settled >= *after) {
                        self.stall = None;
                        thread::sleep(pause);
                    }
                    self.take_typed()?;
                    if self.mismatch.quit {
                        let _ = writeln!(self.out, "Quitting.");
                        self.abort()?;
                        return Ok(true);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => unreachable!("the driver holds a sender"),
            }
            if self.out.due(Instant::now()) {
                let snapshot = self.snapshot();
                self.out.status(&snapshot);
            }
        }
    }

    /// What the display shows (E10.1).
    /// How far an archive being packed has come, from the size of what is written so far: with
    /// staging elsewhere, the archive built there and then its copy into the library, half each.
    fn pack_progress(&self, u: &OpenUnit) -> Option<f64> {
        let estimate = u.packed_estimate()? as f64;
        let size = |p: &Path| fs::metadata(p).map_or(0, |m| m.len()) as f64;
        let part = size(&self.layout.part(u.record.id, u.publish_to()));
        let done = if self.opts.staging.is_some() {
            let built = size(&self.layout.unit_dir(u.record.id).join("packed.zip"));
            // The built archive is gone once it is copied.
            let built = if built == 0.0 && part > 0.0 {
                estimate
            } else {
                built
            };
            (built + part) / (2.0 * estimate)
        } else {
            part / estimate
        };
        Some(done.clamp(0.0, 1.0))
    }

    fn snapshot(&mut self) -> Snapshot {
        let (keys, selected) = (self.keys.is_some(), self.selected);
        let now = Instant::now();
        let workers = self
            .workers
            .iter_mut()
            .enumerate()
            .map(|(wi, w)| {
                let state = if w.excluded {
                    "excluded"
                } else if w.connecting.is_some() {
                    "connecting"
                } else if w.session.is_none() {
                    "lost, retrying"
                } else if w.fingerprint.is_some() && !w.approved {
                    "waiting for an answer"
                } else if w.session.as_ref().is_some_and(|s| s.slots.is_none()) {
                    "starting"
                } else {
                    ""
                };
                let remote = w.remote.is_some();
                WorkerRow {
                    name: w.name.clone(),
                    state: state.to_string(),
                    // Tasks the worker holds; past its slots they wait in its queue, and tasks
                    // being pushed or pulled are not running (E10.1).
                    busy: w
                        .in_flight
                        .values()
                        .filter(|f| f.stage == Stage::Sent)
                        .count()
                        .min(w.slots),
                    slots: w.slots,
                    pages_per_min: w.pages.per_sec(now) * 60.0,
                    push_rate: remote.then(|| w.pushed.per_sec(now)),
                    pull_rate: remote.then(|| w.pulled.per_sec(now)),
                    host: w.host.clone().map(|stats| display::HostRow {
                        stats,
                        history: w.cpu_history.iter().copied().collect(),
                        cpu: w.fingerprint.as_ref().and_then(|f| f.fields.get("cpu").cloned()),
                    }),
                    selected: keys && wi == selected,
                }
            })
            .collect();
        let mut open: Vec<&OpenUnit> = self.open.values().collect();
        open.sort_by_key(|u| u.record.ordinal);
        let units = open
            .into_iter()
            .map(|u| UnitRow {
                name: u.record.path.file_name().map_or_else(
                    || u.record.path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                ),
                phase: match u.phase {
                    _ if u.awaiting_mixed => "waiting",
                    Phase::Planning => "planning",
                    Phase::Encoding => "encoding",
                    Phase::Packing => "packing",
                    Phase::Publishing => "publishing",
                },
                done: u.chunks.len().saturating_sub(u.remaining),
                total: u.chunks.len(),
                ratio: (u.bytes_in > 0).then(|| u.bytes_out as f64 / u.bytes_in as f64),
                packed: (u.phase == Phase::Packing)
                    .then(|| self.pack_progress(u))
                    .flatten(),
            })
            .collect();
        Snapshot {
            state: match self.mode {
                Mode::Running => "Running",
                Mode::Draining { .. } => "Draining (Ctrl-C again aborts)",
            },
            units_total: self.summary.units,
            units_settled: self.settled + self.summary.already_settled,
            units_failed: self.summary.failed,
            pages_done: self.pages_done,
            bytes_before: self.summary.bytes_before,
            bytes_after: self.summary.bytes_after,
            workers,
            units,
            questions: self.waiting(),
            selected: self.keys.is_some().then_some(self.selected),
            elapsed: now.duration_since(self.started),
            eta: self.eta(now),
        }
    }

    /// What is left at the rate of the last 10 minutes, once there have been 2 of them.
    fn eta(&mut self, now: Instant) -> Option<Duration> {
        if now.duration_since(self.started) < Duration::from_secs(120) {
            return None;
        }
        let rate = self.settles.per_sec(now);
        let left = self
            .summary
            .units
            .saturating_sub(self.settled + self.summary.already_settled);
        (rate > 0.0).then(|| Duration::from_secs_f64(left as f64 / rate))
    }

    /// The soonest moment something time-based is due: a retry, a deadline, a worker restart, or
    /// the next liveness check.
    fn next_wakeup(&self) -> Duration {
        let now = Instant::now();
        let mut next = now + Duration::from_secs(1);
        for (at, _) in &self.delayed {
            next = next.min(*at);
        }
        for w in &self.workers {
            if let Some(at) = w.restart_at {
                next = next.min(at);
            }
            for f in w.in_flight.values() {
                if let (None, Some(deadline)) = (f.cancelled, f.deadline) {
                    next = next.min(deadline);
                }
            }
        }
        if let Mode::Draining { until } = self.mode {
            next = next.min(until);
        }
        next.saturating_duration_since(now).max(Duration::from_millis(1))
    }

    fn in_flight_total(&self) -> usize {
        self.workers
            .iter()
            .map(|w| w.in_flight.len() + w.held.len())
            .sum()
    }

    fn slots_total(&self) -> usize {
        self.workers.iter().map(|w| w.slots).sum()
    }

    fn start_drain(&mut self) {
        if self.mode != Mode::Running {
            return;
        }
        self.mode = Mode::Draining {
            until: Instant::now() + self.opts.drain_timeout,
        };
        let _ = writeln!(
            self.out,
            "Draining: {} tasks in flight. Press Ctrl-C again to abort.",
            self.in_flight_total()
        );
        for w in &mut self.workers {
            if let Some(s) = &mut w.session {
                let _ = s.send(&ToWorker::Drain);
            }
            w.restart_at = None;
            if let Some(c) = w.connecting.take() {
                c.cancel();
            }
        }
    }

    /// E7.1 Aborting: stop every worker (which kills its encoders), return their leased tasks to
    /// `staged`, and delete what they were writing. Units being planned or packed are left for the
    /// next start to reconcile; nothing is ever renamed halfway, because publishing happens on
    /// this thread.
    fn abort(&mut self) -> anyhow::Result<()> {
        for w in &mut self.workers {
            if let Some(s) = &mut w.session {
                let _ = s.send(&ToWorker::Abort);
            }
        }
        self.stop_workers("aborted");
        Ok(())
    }

    /// Stops every session and transfer, requeues whatever the workers still held, and closes the
    /// ssh control masters.
    fn stop_workers(&mut self, reason: &str) {
        for i in 0..self.workers.len() {
            let w = &mut self.workers[i];
            w.restart_at = None;
            w.reset_transfers();
            if let Some(mut s) = w.session.take() {
                s.stop();
                let _ = self.ledger.end_session(&s.id, reason);
            }
            if let Some(r) = &w.remote {
                r.ssh.stop_master();
            }
            let _ = self.requeue_held(i, reason);
            let in_flight: Vec<InFlight> = self.workers[i].in_flight.drain().map(|(_, f)| f).collect();
            for f in in_flight {
                let _ = self.ledger.end_attempt(
                    f.lease,
                    &AttemptEnd::Requeued {
                        reason: reason.into(),
                    },
                );
                let _ = remove_dir(&self.layout.incoming(f.unit, f.idx));
            }
        }
    }

    /// Starts sessions that are due, and ends ones that went quiet. Cancels tasks past their
    /// deadline.
    fn maintain_workers(&mut self) -> anyhow::Result<()> {
        let now = Instant::now();
        for i in 0..self.workers.len() {
            let w = &mut self.workers[i];
            if let Some(s) = &w.session {
                let quiet = s.quiet(now);
                if s.slots.is_none() && now.saturating_duration_since(s.started) > HELLO_TIMEOUT {
                    self.lose_worker(i, "no hello_ack within 30 s")?;
                } else if s.slots.is_some() && quiet > Duration::from_secs(LOST_AFTER_SECS) {
                    self.lose_worker(i, "no heartbeat for 15 s")?;
                }
                continue;
            }
            if w.connecting.is_some()
                || !w.restart_at.is_some_and(|at| at <= now)
                || self.mode != Mode::Running
            {
                continue;
            }
            w.restart_at = None;
            w.seq += 1;
            w.finished_a_task = false;
            let seq = w.seq;
            let session_id = format!(
                "{}-{}-{}-{seq}",
                self.layout.run_id,
                w.name,
                xdis_ledger::now_ms()
            );
            let tx = self.events_tx.clone();
            let on_event = move |event| {
                let _ = tx.send(Event::Session {
                    worker: i,
                    seq,
                    event,
                });
            };
            match &w.remote {
                None => {
                    let xs_rs = Some(self.opts.xs_rs.as_path()).filter(|p| p.is_file());
                    let job_args = self.opts.job.worker_args();
                    let session = Session::local_command(w.slots, xs_rs, &job_args).and_then(|cmd| {
                        Session::spawn(cmd, &w.name, &self.layout.run_id, &session_id, on_event)
                    });
                    let session = session.with_context(|| format!("start worker {}", w.name))?;
                    self.ledger
                        .start_session(&session_id, &self.layout.run_id, &w.name)?;
                    self.workers[i].session = Some(session);
                }
                Some(r) => {
                    let cancel = CancelToken::new();
                    w.connecting = Some(cancel.clone());
                    let r = Remote {
                        ssh: r.ssh.clone(),
                        xs: r.xs.clone(),
                        scratch: r.scratch.clone(),
                        deploy: r.deploy.clone(),
                        job_args: r.job_args.clone(),
                    };
                    let (name, run_id, slots, tx) = (
                        w.name.clone(),
                        self.layout.run_id.clone(),
                        w.configured_slots,
                        self.events_tx.clone(),
                    );
                    thread::spawn(move || {
                        let result = panic::catch_unwind(AssertUnwindSafe(|| {
                            connect_remote(&r, &name, &run_id, &session_id, slots, &cancel, on_event)
                        }))
                        .unwrap_or_else(|p| Err(panic_message(&p)));
                        let _ = tx.send(Event::Connected {
                            worker: i,
                            seq,
                            result,
                        });
                    });
                }
            }
        }
        for w in &mut self.workers {
            let Some(session) = &mut w.session else { continue };
            for (task_id, f) in &mut w.in_flight {
                if f.cancelled.is_none() && f.deadline.is_some_and(|d| d <= now) {
                    f.cancelled = Some(CancelWhy::Deadline);
                    let _ = session.send(&ToWorker::CancelTask {
                        task_id: *task_id,
                        epoch: f.lease.epoch,
                    });
                }
            }
        }
        Ok(())
    }

    fn on_connected(&mut self, wi: usize, result: Result<Connected, String>) -> anyhow::Result<()> {
        let w = &mut self.workers[wi];
        if w.connecting.take().is_none() {
            // Cancelled by a drain or abort meanwhile; dropping the session stops it.
            return Ok(());
        }
        match result {
            Ok(connected) => {
                if let Some(exe) = &connected.installed {
                    self.out
                        .info(format_args!("Installed xdis on worker {}: {exe}", w.name));
                }
                let id = connected.session.id.clone();
                w.session = Some(connected.session);
                self.ledger.start_session(&id, &self.layout.run_id, &w.name)?;
                let early = std::mem::take(&mut self.workers[wi].early);
                let seq = self.workers[wi].seq;
                for event in early {
                    self.handle(Event::Session {
                        worker: wi,
                        seq,
                        event,
                    })?;
                }
                Ok(())
            }
            Err(e) => {
                w.early.clear();
                self.schedule_restart(wi, &format!("unavailable: {e}"))
            }
        }
    }

    /// Ends worker `i`'s session: its tasks go back to the queue without counting as failures
    /// (E5.3), and a new session is started with backoff while the run is running.
    fn lose_worker(&mut self, i: usize, reason: &str) -> anyhow::Result<()> {
        let w = &mut self.workers[i];
        let Some(mut session) = w.session.take() else {
            return Ok(());
        };
        w.reset_transfers();
        w.scratch = None;
        w.fingerprint = None;
        w.approved = false;
        session.stop();
        self.ledger.end_session(&session.id, reason)?;
        self.requeue_held(i, &format!("lost worker: {reason}"))?;
        let in_flight: Vec<InFlight> = self.workers[i].in_flight.drain().map(|(_, f)| f).collect();
        for f in in_flight {
            self.ledger.end_attempt(
                f.lease,
                &AttemptEnd::Requeued {
                    reason: format!("lost worker: {reason}"),
                },
            )?;
            remove_dir(&self.layout.incoming(f.unit, f.idx))?;
            if let Some(unit) = self.open.get_mut(&f.unit) {
                unit.in_flight -= 1;
                if unit.failed.is_none() {
                    self.ready.insert(Ready {
                        ordinal: unit.record.ordinal,
                        unit: f.unit,
                        idx: f.idx,
                    });
                }
                self.after_task(f.unit)?;
            }
        }
        if self.mode != Mode::Running || reason == "drained" {
            return Ok(());
        }
        self.schedule_restart(i, &format!("lost ({reason})"))
    }

    /// Plans the next session of worker `i` after one that ended or never started. A local
    /// worker that keeps failing stops the run; an ssh worker is retried as long as the run
    /// lasts, every 5 s up to every 60 s (E5.4).
    fn schedule_restart(&mut self, i: usize, what: &str) -> anyhow::Result<()> {
        let w = &mut self.workers[i];
        if w.excluded {
            return Ok(());
        }
        if w.finished_a_task {
            w.failures_in_row = 0;
        }
        w.failures_in_row += 1;
        let failures = w.failures_in_row;
        let name = w.name.clone();
        if self.mode != Mode::Running {
            return Ok(());
        }
        let backoff = if w.remote.is_some() {
            Duration::from_secs((REMOTE_RETRY_FIRST << (failures - 1).min(4)).min(REMOTE_RETRY_MAX))
        } else {
            if failures >= MAX_WORKER_FAILURES {
                bail!(
                    "worker {name} failed {failures} times in a row without finishing a task (last: {what})"
                );
            }
            Duration::from_secs(1 << failures.min(3))
        };
        w.restart_at = Some(Instant::now() + backoff);
        let _ = writeln!(
            self.out,
            "Worker {name} {what}; trying again in {} s.",
            backoff.as_secs()
        );
        Ok(())
    }

    /// Opens units while there is less work than every worker's full queue plus [`READY_AHEAD`] ×
    /// all slots, and fewer than `open_units` are open, settling cached and empty ones on the way. A
    /// unit still being planned counts as [`PLANNING_ESTIMATE`] tasks.
    fn fill_window(&mut self) -> anyhow::Result<()> {
        loop {
            let planning = self.open.values().filter(|u| u.phase == Phase::Planning).count();
            let queued =
                self.ready.len() + self.delayed.len() + self.in_flight_total() + planning * PLANNING_ESTIMATE;
            let enough: usize =
                self.workers.iter().map(Worker::depth).sum::<usize>() + READY_AHEAD * self.slots_total();
            if self.open.len() >= self.opts.open_units || queued >= enough {
                return Ok(());
            }
            let Some((record, dst)) = self.pending.pop_front() else {
                return Ok(());
            };
            if record.stamp.size == 0 && self.opts.job == Job::Comics {
                self.settle(record.id, &record.path, UnitEnd::Skipped(SkipReason::Empty))?;
                continue;
            }
            if let Some(known) = self.known_failure(&record)? {
                // Failed before and unchanged: not encoded again (plan.md step 10).
                self.ledger.settle_unit(record.id, &UnitEnd::Failed(known))?;
                self.settled += 1;
                self.summary.failed_before += 1;
                continue;
            }
            let cached = self
                .ledger
                .cached_verdict(self.opts.job.name(), &record.path, record.stamp)?;
            let exists = dst
                .as_ref()
                .is_some_and(|d| d.symlink_metadata().is_ok_and(|m| m.is_file()));
            if cached == Some(Verdict::Done) && !exists {
                self.settle(record.id, &record.path, UnitEnd::Skipped(SkipReason::NoWork))?;
                continue;
            }
            self.ledger.set_unit_state(record.id, UnitState::Planning)?;
            let job = PlanJob {
                job: self.opts.job.clone(),
                src: record.path.clone(),
                stamp: record.stamp,
                dst: dst.clone(),
                tasks_dir: self.layout.tasks_dir(record.id),
                chunk_pages: self.opts.chunk_pages,
            };
            let unit = record.id;
            let gate = self.plans.clone();
            spawn_unit_work(
                &self.events_tx,
                move || gate.run(|| plan_unit(&job)),
                move |result| Event::Planned { unit, result },
            );
            self.open
                .insert(record.id, OpenUnit::new(record, dst, Phase::Planning));
        }
    }

    /// Opens a unit whose tasks are already in the ledger.
    fn open_encoding(&mut self, record: UnitRecord, dst: Option<PathBuf>) -> anyhow::Result<()> {
        let tasks = self.ledger.tasks(record.id)?;
        let mut unit = OpenUnit::new(record, dst, Phase::Encoding);
        for task in &tasks {
            let chunk = TaskSpec::from_json(&self.opts.job, &task.spec_json)
                .with_context(|| format!("task {} has an unreadable spec", task.id))?;
            unit.chunks.push(chunk);
            unit.task_ids.push(task.id);
            unit.failures.push(task.failures);
            // A chunk recorded as done must still be in staging, intact (E1.3).
            let redo = task.state == TaskState::Done
                && unit
                    .chunks
                    .last()
                    .expect("pushed")
                    .check(&self.layout.done(task.unit_id, task.idx))
                    .is_err();
            if redo {
                self.ledger.redo_task(task.id)?;
                remove_dir(&self.layout.done(task.unit_id, task.idx))?;
            }
            match task.state {
                TaskState::Done if !redo => {}
                TaskState::Failed => {
                    let error = task.last_error.clone().unwrap_or_else(|| "a task failed".into());
                    unit.failed.get_or_insert(error);
                }
                _ => {
                    unit.remaining += 1;
                    self.ready.insert(Ready {
                        ordinal: unit.record.ordinal,
                        unit: unit.record.id,
                        idx: task.idx,
                    });
                }
            }
        }
        let id = unit.record.id;
        self.open.insert(id, unit);
        self.after_task(id)
    }

    fn dispatch(&mut self) -> anyhow::Result<()> {
        let now = Instant::now();
        let (due, waiting): (Vec<_>, Vec<_>) = self.delayed.drain(..).partition(|(at, _)| *at <= now);
        self.delayed = waiting;
        self.ready.extend(due.into_iter().map(|(_, r)| r));
        // When tasks are scarce, ssh workers come first up to their slots (a push takes a while,
        // the local worker starts a task at once), then the local worker, then the ssh workers'
        // queues on their own disks.
        let remote: Vec<usize> = (0..self.workers.len())
            .filter(|&wi| self.workers[wi].remote.is_some())
            .collect();
        for &wi in &remote {
            let slots = self.workers[wi].slots;
            self.push_to(wi, slots)?;
        }
        for wi in 0..self.workers.len() {
            if self.workers[wi].remote.is_some() {
                continue;
            }
            let depth = self.workers[wi].depth();
            while self.workers[wi].ready() && self.workers[wi].wants_to(depth) > 0 {
                let Some((next, task_id)) = self.take_ready(wi)? else {
                    break;
                };
                self.lease_task(wi, next, task_id, TaskState::Queued)?;
                if !self.send_run_task(wi, task_id)? {
                    break;
                }
            }
        }
        for &wi in &remote {
            let depth = self.workers[wi].depth();
            self.push_to(wi, depth)?;
        }
        Ok(())
    }

    /// Pushes batches to ssh worker `wi` while it holds fewer than `depth` tasks, a push is free
    /// (E4.3), and its scratch has room (E9.2).
    fn push_to(&mut self, wi: usize, depth: usize) -> anyhow::Result<()> {
        while self.workers[wi].ready() && self.workers[wi].pushes < TRANSFERS_MAX {
            let n = self.workers[wi].wants_to(depth).min(BATCH_MAX);
            let mut batch = Vec::new();
            let mut batch_bytes = 0;
            let mut held = false;
            while batch.len() < n {
                let Some((next, task_id)) = self.take_ready(wi)? else {
                    break;
                };
                let dirs = self.layout.task_dirs(task_id, next.unit, next.idx);
                let bytes = dir_bytes(&self.layout.units_root().join(&dirs.input));
                if !self.room_for(wi, batch_bytes + bytes, bytes) {
                    self.ready.insert(next);
                    held = true;
                    break;
                }
                self.lease_task(wi, next, task_id, TaskState::Pushing)?;
                batch.push(dirs);
                batch_bytes += bytes;
            }
            if batch.is_empty() {
                break;
            }
            let w = &mut self.workers[wi];
            w.pushing_bytes += batch_bytes;
            w.unreported += batch_bytes;
            w.waiting_for_space = false;
            self.start_transfer(wi, batch.into_iter().map(|d| (d, Vec::new())).collect(), true);
            if held {
                break;
            }
        }
        Ok(())
    }

    /// Whether ssh worker `wi` can take a push of `bytes` more (`file` of them in the next task)
    /// now (E9.2). A whole-file job keeps at most `slots` files over 1 GB in a worker's scratch, and
    /// no push may leave less than a tenth of the scratch filesystem free. Waiting for space is
    /// reported once.
    fn room_for(&mut self, wi: usize, bytes: u64, file: u64) -> bool {
        let w = &mut self.workers[wi];
        let whole_files = !matches!(self.opts.job, Job::Comics);
        if whole_files && file >= xdis_transport::LARGE_FILE && w.in_flight.len() >= w.slots {
            return false;
        }
        let Some((free, total)) = w.space else {
            // A worker that reports no space (an older build) is not limited.
            return w.heard;
        };
        let left = free.saturating_sub(w.unreported + bytes);
        if left >= total / SCRATCH_RESERVE_DIVISOR {
            return true;
        }
        if !w.waiting_for_space {
            w.waiting_for_space = true;
            let line = format!(
                "{}: waiting for scratch space: {} to push, {} free of {}",
                w.name,
                display::human_bytes(bytes),
                display::human_bytes(free.saturating_sub(w.unreported)),
                display::human_bytes(total)
            );
            self.out.info(line);
        }
        false
    }

    /// The next ready task that worker `wi` may run. Tasks of failed units are dropped, a chunk
    /// that finished before a crash without being recorded is adopted (E1.3), and chunks to be
    /// encoded on the baseline are left for baseline-like workers (E8.6).
    fn take_ready(&mut self, wi: usize) -> anyhow::Result<Option<(Ready, i64)>> {
        let baseline_like = self.baseline_like(wi);
        let remote = self.workers[wi].remote.is_some();
        loop {
            let found = self.ready.iter().copied().find(|r| {
                let Some(u) = self.open.get(&r.unit) else {
                    return true;
                };
                (baseline_like || !u.baseline_only.contains(&r.idx))
                    && !(remote && u.chunks[r.idx as usize].local_only(&self.opts.job))
            });
            let Some(next) = found else { break };
            self.ready.remove(&next);
            let Some(unit) = self.open.get(&next.unit) else {
                continue;
            };
            if unit.failed.is_some() {
                continue;
            }
            let i = next.idx as usize;
            let task_id = unit.task_ids[i];
            let done_dir = self.layout.done(next.unit, next.idx);
            if done_dir.is_dir() {
                if let Ok(manifest) = unit.chunks[i].check(&done_dir) {
                    self.open
                        .get_mut(&next.unit)
                        .expect("open")
                        .count_done(i, &manifest);
                    if let Some(lease) =
                        self.ledger
                            .begin_attempt(task_id, ADOPTED, None, TaskState::Verifying)?
                    {
                        self.ledger.end_attempt(lease, &done_with(manifest, None))?;
                    }
                    self.open.get_mut(&next.unit).expect("open").remaining -= 1;
                    self.after_task(next.unit)?;
                    continue;
                }
                remove_dir(&done_dir)?;
            }
            return Ok(Some((next, task_id)));
        }
        Ok(None)
    }

    /// Leases a task to worker `wi`'s session, starting in state `first`.
    fn lease_task(&mut self, wi: usize, next: Ready, task_id: i64, first: TaskState) -> anyhow::Result<()> {
        remove_dir(&self.layout.incoming(next.unit, next.idx))?;
        let worker = &mut self.workers[wi];
        let session = worker.session.as_ref().expect("a ready worker has a session");
        let Some(lease) = self
            .ledger
            .begin_attempt(task_id, &worker.name, Some(&session.id), first)?
        else {
            bail!("task {task_id} could not be leased");
        };
        self.out.debug(format_args!(
            "task {task_id} (unit {}, chunk {}) leased to {} (epoch {})",
            next.unit, next.idx, worker.name, lease.epoch
        ));
        worker.in_flight.insert(
            task_id,
            InFlight {
                unit: next.unit,
                idx: next.idx,
                lease,
                stage: if first == TaskState::Pushing {
                    Stage::Pushing
                } else {
                    Stage::Sent
                },
                deadline: None,
                timeout: Duration::ZERO,
                cancelled: None,
                files: Vec::new(),
                fingerprint: worker.fingerprint.as_ref().map(|f| f.id.clone()),
            },
        );
        self.open.get_mut(&next.unit).expect("open").in_flight += 1;
        Ok(())
    }

    /// Sends `run_task` for a leased task. Returns false if the worker's channel broke (the worker
    /// is then lost and its tasks requeued).
    fn send_run_task(&mut self, wi: usize, task_id: i64) -> anyhow::Result<bool> {
        let worker = &mut self.workers[wi];
        let f = worker.in_flight.get_mut(&task_id).expect("leased");
        let unit = &self.open[&f.unit];
        let chunk = &unit.chunks[f.idx as usize];
        let (spec, cwd) = chunk.for_worker(&self.opts.job, worker.remote.is_none());
        let dirs = self.layout.task_dirs(task_id, f.unit, f.idx);
        let mut wdirs = worker.transport.worker_dirs(worker.scratch.as_deref(), &dirs)?;
        if let Some(cwd) = cwd {
            wdirs.input = cwd;
        }
        f.stage = Stage::Sent;
        f.timeout = chunk.timeout(&self.opts.job, self.opts.page_timeout);
        f.deadline = Some(Instant::now() + f.timeout);
        let epoch = f.lease.epoch;
        let session = worker.session.as_mut().expect("a ready worker has a session");
        let sent = session.send(&ToWorker::RunTask {
            task_id,
            epoch,
            job: self.opts.job.task_job().into(),
            spec,
            input_dir: wdirs.input,
            output_dir: wdirs.output,
        });
        if sent.is_err() {
            self.lose_worker(wi, "its channel broke")?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Starts one push (`push`) or pull on its own thread; its result comes back as an event.
    fn start_transfer(&mut self, wi: usize, batch: Vec<(TaskDirs, Vec<String>)>, push: bool) {
        let w = &mut self.workers[wi];
        if push {
            w.pushes += 1;
        } else {
            w.pulls += 1;
        }
        let transport = w.transport.clone();
        let scratch = w.scratch.clone().unwrap_or_default();
        let (tx, seq) = (self.events_tx.clone(), w.seq);
        let root = self.layout.units_root();
        thread::spawn(move || {
            let ids: Vec<i64> = batch.iter().map(|(d, _)| d.task_id).collect();
            let dirs: Vec<PathBuf> = batch
                .iter()
                .map(|(d, _)| root.join(if push { &d.input } else { &d.output }))
                .collect();
            let results = panic::catch_unwind(AssertUnwindSafe(|| {
                if push {
                    let dirs: Vec<TaskDirs> = batch.into_iter().map(|(d, _)| d).collect();
                    transport.push(&scratch, &dirs)
                } else {
                    transport.pull(&scratch, &batch)
                }
            }))
            .unwrap_or_else(|p| {
                let e = panic_message(&p);
                ids.iter().map(|id| (*id, Outcome::Failed(e.clone()))).collect()
            });
            let bytes = dirs.iter().map(|d| dir_bytes(d)).sum();
            let _ = tx.send(if push {
                Event::Pushed {
                    worker: wi,
                    seq,
                    results,
                    bytes,
                }
            } else {
                Event::Pulled {
                    worker: wi,
                    seq,
                    results,
                    bytes,
                }
            });
        });
    }

    /// Starts pulls of finished remote tasks while fewer than two are running per worker.
    /// Says how many files here failed before and are left alone, and queues those recorded
    /// without a hash (by an older xdis, or a run that ended first) to be hashed.
    fn known_failures(&mut self, candidates: &[Candidate]) -> anyhow::Result<()> {
        if matches!(self.opts.job, Job::Xd(_)) {
            return Ok(());
        }
        let here: HashMap<&Path, FileStamp> =
            candidates.iter().map(|c| (c.path.as_path(), c.stamp)).collect();
        let mut known = 0;
        for f in self.ledger.failures(Some(self.opts.job.name()))? {
            let Some(&stamp) = here.get(f.path.as_path()) else {
                continue;
            };
            if !f.matches(stamp) {
                continue;
            }
            known += 1;
            if f.xxh3.is_none() {
                self.to_hash.push_back((f.path, stamp));
            }
        }
        if known > 0 {
            let line = if self.opts.retry_failures {
                format!("Retrying {known} files that failed before (--retry-failures).")
            } else {
                format!(
                    "{known} files failed before and are left alone: `xdis failures` lists them, and \
                     --retry-failures encodes them again."
                )
            };
            self.out.info(line);
        }
        Ok(())
    }

    /// The failure recorded for `record`'s file, as its unit's error, while the file is unchanged.
    fn known_failure(&self, record: &UnitRecord) -> anyhow::Result<Option<String>> {
        if self.opts.retry_failures || matches!(self.opts.job, Job::Xd(_)) {
            return Ok(None);
        }
        Ok(self
            .ledger
            .failure(self.opts.job.name(), &record.path)?
            .filter(|f| f.matches(record.stamp))
            .map(|f| {
                let hash = f.xxh3.map(|h| format!(", xxh3 {h}")).unwrap_or_default();
                format!("failed before (run {}{hash}): {}", f.run_id, f.error)
            }))
    }

    /// Hashes failed files for the failure record, a few at a time, while the run is running.
    fn pump_hashes(&mut self) {
        while self.mode == Mode::Running && self.hashing < HASHES_MAX {
            let Some((path, stamp)) = self.to_hash.pop_front() else {
                break;
            };
            self.hashing += 1;
            self.cleaning += 1;
            let file = path.clone();
            spawn_unit_work(
                &self.events_tx,
                move || {
                    xdis_zip::hash_file(&file)
                        .map(|(_, xxh3)| xxh3)
                        .map_err(|e| e.to_string())
                },
                move |result| Event::Hashed { path, stamp, result },
            );
        }
    }

    fn pump_pulls(&mut self) {
        for wi in 0..self.workers.len() {
            while self.workers[wi].session.is_some()
                && self.workers[wi].pulls < TRANSFERS_MAX
                && !self.workers[wi].to_pull.is_empty()
            {
                let w = &mut self.workers[wi];
                let mut batch = Vec::new();
                while batch.len() < BATCH_MAX {
                    let Some(task_id) = w.to_pull.pop_front() else {
                        break;
                    };
                    let Some(f) = w.in_flight.get(&task_id).filter(|f| f.stage == Stage::Pulling) else {
                        continue;
                    };
                    let _ = remove_dir(&self.layout.incoming(f.unit, f.idx));
                    batch.push((self.layout.task_dirs(task_id, f.unit, f.idx), f.files.clone()));
                }
                if batch.is_empty() {
                    break;
                }
                self.start_transfer(wi, batch, false);
            }
        }
    }

    fn on_pushed(&mut self, wi: usize, results: Vec<(i64, Outcome)>) -> anyhow::Result<()> {
        self.workers[wi].pushes -= 1;
        for (task_id, outcome) in results {
            let w = &mut self.workers[wi];
            let Some(f) = w.in_flight.get(&task_id).filter(|f| f.stage == Stage::Pushing) else {
                continue;
            };
            let error = match outcome {
                _ if f.cancelled == Some(CancelWhy::UnitFailed) => None,
                Outcome::Success => {
                    self.ledger.advance(f.lease, TaskState::Queued)?;
                    if !self.send_run_task(wi, task_id)? {
                        return Ok(());
                    }
                    continue;
                }
                Outcome::Cancelled => Some("cancelled".to_string()),
                Outcome::Failed(e) | Outcome::Unknown(e) => Some(e),
            };
            let name = w.name.clone();
            let f = w.in_flight.remove(&task_id).expect("checked");
            let result = match error {
                None => Err(TaskError::Cancelled),
                Some(e) => Err(TaskError::failed(
                    FailureClass::Transient,
                    format!("push to {name}: {e}"),
                )),
            };
            self.on_task_result(f, wi, result)?;
        }
        Ok(())
    }

    /// Pulled outputs are verified against the worker's manifest by `on_task_result`, whatever
    /// xs-rs said: an `Unknown` transfer that verifies is complete (E4.4).
    fn on_pulled(&mut self, wi: usize, results: Vec<(i64, Outcome)>) -> anyhow::Result<()> {
        self.workers[wi].pulls -= 1;
        let mut released = Vec::new();
        for (task_id, outcome) in results {
            let w = &mut self.workers[wi];
            if !w
                .in_flight
                .get(&task_id)
                .is_some_and(|f| f.stage == Stage::Pulling)
            {
                continue;
            }
            let f = w.in_flight.remove(&task_id).expect("checked");
            released.push(task_id);
            let result = match outcome {
                _ if f.cancelled == Some(CancelWhy::UnitFailed) => Err(TaskError::Cancelled),
                Outcome::Success | Outcome::Unknown(_) => Ok(()),
                Outcome::Cancelled => Err(TaskError::failed(FailureClass::Transient, "pull cancelled")),
                Outcome::Failed(e) => Err(TaskError::failed(
                    FailureClass::Transient,
                    format!("pull from {}: {e}", w.name),
                )),
            };
            self.deliver(wi, f, result)?;
        }
        if let Some(s) = &mut self.workers[wi].session {
            let _ = s.send(&ToWorker::Release { task_ids: released });
        }
        Ok(())
    }

    fn handle(&mut self, event: Event) -> anyhow::Result<()> {
        match event {
            Event::Planned { unit, result } => self.on_planned(unit, result),
            Event::Packed { unit, result } => self.on_packed(unit, result),
            Event::Published { unit, result } => self.on_published(unit, result),
            Event::Hashed { path, stamp, result } => {
                self.cleaning -= 1;
                self.hashing -= 1;
                match result {
                    Ok(xxh3) => {
                        self.ledger
                            .set_failure_hash(self.opts.job.name(), &path, stamp, &xxh3)?;
                    }
                    Err(e) => self
                        .out
                        .debug(format_args!("could not hash {}: {e}", path.display())),
                }
                self.pump_hashes();
                Ok(())
            }
            Event::Cleaned(result) => {
                self.cleaning -= 1;
                if let Err(e) = result {
                    let _ = writeln!(self.out, "could not remove a unit's staging: {e}");
                }
                Ok(())
            }
            Event::Session { worker, seq, event } => {
                let w = &mut self.workers[worker];
                if w.seq != seq {
                    return Ok(());
                }
                if let SessionEvent::Stderr(line) = &event {
                    let _ = writeln!(self.out, "[{}] {line}", w.name);
                    return Ok(());
                }
                if w.session.is_none() {
                    if w.connecting.is_some() {
                        w.early.push(event);
                    }
                    return Ok(());
                }
                match event {
                    SessionEvent::Message(msg) => self.on_message(worker, msg),
                    SessionEvent::Gone(reason) => self.lose_worker(worker, &reason),
                    SessionEvent::Stderr(_) => Ok(()),
                }
            }
            Event::Connected { worker, seq, result } => {
                if self.workers[worker].seq != seq {
                    return Ok(());
                }
                self.on_connected(worker, result)
            }
            Event::Pushed {
                worker,
                seq,
                results,
                bytes,
            } => {
                if self.workers[worker].seq != seq || self.workers[worker].session.is_none() {
                    return Ok(());
                }
                if results.iter().any(|(_, o)| matches!(o, Outcome::Success)) {
                    self.workers[worker].pushed.add(Instant::now(), bytes);
                }
                let w = &mut self.workers[worker];
                w.pushing_bytes = w.pushing_bytes.saturating_sub(bytes);
                self.on_pushed(worker, results)
            }
            Event::Pulled {
                worker,
                seq,
                results,
                bytes,
            } => {
                if self.workers[worker].seq != seq || self.workers[worker].session.is_none() {
                    return Ok(());
                }
                if results
                    .iter()
                    .any(|(_, o)| matches!(o, Outcome::Success | Outcome::Unknown(_)))
                {
                    self.workers[worker].pulled.add(Instant::now(), bytes);
                }
                self.on_pulled(worker, results)
            }
            Event::Answer(line) | Event::Typed(crate::keys::Input::Line(line)) => {
                self.on_answer(line);
                if self.waiting() == 0 {
                    if let Some(keys) = &self.keys {
                        keys.lines(false);
                    }
                }
                Ok(())
            }
            Event::Typed(crate::keys::Input::Key(key)) => {
                self.on_key(key);
                Ok(())
            }
            Event::Interrupt(_) => Ok(()),
        }
    }

    /// A key at the full-screen view: choose a machine, or give it a core more or fewer.
    fn on_key(&mut self, key: crate::keys::Key) {
        use crate::keys::Key;
        let n = self.workers.len().max(1);
        match key {
            Key::Next => self.selected = (self.selected + 1) % n,
            Key::Previous => self.selected = (self.selected + n - 1) % n,
            Key::Machine(i) if i < self.workers.len() => self.selected = i,
            Key::Machine(_) => {}
            Key::More => self.change_cores(self.selected, 1),
            Key::Fewer => self.change_cores(self.selected, -1),
        }
        // Show it at once.
        self.out.redraw_soon();
    }

    /// Gives worker `wi` `delta` more physical cores (fewer when negative), within 1 and its
    /// machine's. This machine's: the coordinator, packing and transfers move along with it.
    fn change_cores(&mut self, wi: usize, delta: i32) {
        let Some(w) = self.workers.get_mut(wi) else {
            return;
        };
        let Some(host) = &w.host else {
            return;
        };
        if host.cores_total == 0 {
            return;
        }
        let now = w.cores.unwrap_or(host.cores.max(1));
        let cores = (i64::from(now) + i64::from(delta)).clamp(1, i64::from(host.cores_total)) as u32;
        if Some(cores) == w.cores || (w.cores.is_none() && cores == host.cores) {
            return;
        }
        w.cores = Some(cores);
        if w.remote.is_none() {
            let pinned =
                crate::cpus::choose_of_all(cores as usize).and_then(|(cpus, _)| crate::cpus::pin_tree(&cpus));
            if let Err(e) = pinned {
                let _ = writeln!(self.out, "Cannot move xdis to {cores} cores here: {e:#}");
            }
        }
        if let Some(s) = &mut w.session {
            let _ = s.send(&ToWorker::SetCores { cores });
        }
    }

    fn on_message(&mut self, wi: usize, msg: FromWorker) -> anyhow::Result<()> {
        let w = &mut self.workers[wi];
        let session = w.session.as_mut().expect("checked by handle");
        session.last_seen = Instant::now();
        let remote = w.remote.is_some();
        match msg {
            FromWorker::HelloAck {
                slots,
                scratch_root,
                fingerprint,
                ..
            } => {
                session.slots = Some(slots);
                w.slots = w
                    .configured_slots
                    .map_or(slots as usize, |c| c.min(slots as usize))
                    .max(1);
                if remote {
                    let Some(scratch) = scratch_root else {
                        return self.lose_worker(wi, "the worker reported no scratch directory");
                    };
                    w.scratch = Some(scratch);
                    self.out
                        .info(format_args!("Worker {} connected: {} slots.", w.name, w.slots));
                }
                if let Some(cores) = w.cores {
                    let _ = session.send(&ToWorker::SetCores { cores });
                }
                return self.on_fingerprint(wi, &fingerprint, false);
            }
            FromWorker::TaskStarted { task_id, epoch } => {
                if let Some(f) = w.in_flight.get_mut(&task_id).filter(|f| f.lease.epoch == epoch) {
                    if f.stage == Stage::Sent && f.cancelled.is_none() {
                        f.deadline = Some(Instant::now() + f.timeout);
                    }
                    self.ledger.advance(f.lease, TaskState::Running)?;
                }
            }
            FromWorker::TaskDone {
                task_id,
                epoch,
                manifest,
            } => {
                let current = w
                    .in_flight
                    .get(&task_id)
                    .is_some_and(|f| f.lease.epoch == epoch && f.stage == Stage::Sent);
                if !current {
                    return Ok(());
                }
                w.finished_a_task = true;
                let f = w.in_flight.get_mut(&task_id).expect("checked");
                if remote && f.cancelled != Some(CancelWhy::UnitFailed) {
                    // The output is pulled before it is checked (E4.4).
                    match task::files_to_pull(&self.opts.job, manifest) {
                        Ok(files) => {
                            f.files = files;
                            f.stage = Stage::Pulling;
                            f.deadline = None;
                            self.ledger.advance(f.lease, TaskState::Pulling)?;
                            w.to_pull.push_back(task_id);
                            return Ok(());
                        }
                        Err(e) => {
                            let f = w.in_flight.remove(&task_id).expect("checked");
                            let _ = session.send(&ToWorker::Release {
                                task_ids: vec![task_id],
                            });
                            let e = format!("the worker's manifest is unreadable: {e}");
                            return self.on_task_result(
                                f,
                                wi,
                                Err(TaskError::failed(FailureClass::Transient, e)),
                            );
                        }
                    }
                }
                let f = w.in_flight.remove(&task_id).expect("checked");
                let _ = session.send(&ToWorker::Release {
                    task_ids: vec![task_id],
                });
                let result = match f.cancelled {
                    Some(CancelWhy::UnitFailed) => Err(TaskError::Cancelled),
                    _ => Ok(()),
                };
                self.deliver(wi, f, result)?;
            }
            FromWorker::TaskFailed {
                task_id,
                epoch,
                class,
                error,
            } => {
                let current = w
                    .in_flight
                    .get(&task_id)
                    .is_some_and(|f| f.lease.epoch == epoch && f.stage == Stage::Sent);
                if !current {
                    return Ok(());
                }
                let f = w.in_flight.remove(&task_id).expect("checked");
                if remote {
                    let _ = session.send(&ToWorker::Release {
                        task_ids: vec![task_id],
                    });
                }
                let result = match f.cancelled {
                    Some(CancelWhy::Deadline) => Err(TaskError::failed(
                        FailureClass::Transient,
                        format!(
                            "the task ran past its deadline of {} s per page",
                            self.opts.page_timeout.as_secs()
                        ),
                    )),
                    Some(CancelWhy::UnitFailed) => Err(TaskError::Cancelled),
                    None if matches!(self.mode, Mode::Draining { .. }) && class == "transient" => {
                        Err(TaskError::Cancelled)
                    }
                    None => Err(TaskError::failed(failure_class(&class), error)),
                };
                self.on_task_result(f, wi, result)?;
            }
            FromWorker::FingerprintChanged { fingerprint } => {
                return self.on_fingerprint(wi, &fingerprint, true);
            }
            FromWorker::Heartbeat {
                scratch_free,
                scratch_total,
                ..
            } => {
                // The worker's disk now holds every finished push; running ones are still to come.
                w.heard = true;
                w.space = scratch_free.zip(scratch_total);
                w.unreported = w.pushing_bytes;
            }
            FromWorker::TaskProgress { .. } => {}
            FromWorker::Cores {
                cores,
                cpus,
                slots,
                error,
            } => {
                if let Some(e) = error {
                    let _ = writeln!(self.out, "Worker {} cannot change its cores: {e}", w.name);
                    w.cores = None;
                } else {
                    w.slots = slots as usize;
                    let cpus: Vec<usize> = cpus.into_iter().map(usize::from).collect();
                    self.out.info(format_args!(
                        "Worker {}: {cores} {} (CPUs {}), {slots} slots.",
                        w.name,
                        if cores == 1 { "core" } else { "cores" },
                        crate::cpus::list(&cpus)
                    ));
                }
            }
            FromWorker::Host(stats) => {
                let all: u64 = stats.cpus.iter().map(|&c| u64::from(c)).sum();
                let average = all.checked_div(stats.cpus.len() as u64).unwrap_or(0) as u8;
                if w.cpu_history.len() == display::HISTORY {
                    w.cpu_history.pop_front();
                }
                w.cpu_history.push_back(average);
                w.host = Some(*stats);
            }
            FromWorker::Bye { reason } => {
                if reason != "drained" {
                    let _ = writeln!(self.out, "Worker {} says goodbye: {reason}", w.name);
                }
            }
        }
        Ok(())
    }

    fn on_planned(&mut self, id: i64, result: Result<Planned, String>) -> anyhow::Result<()> {
        let path = self.open[&id].record.path.clone();
        let stamp = self.open[&id].record.stamp;
        match result {
            Err(e) => {
                self.open.remove(&id);
                self.log_error(&path, &e);
                self.settle(id, &path, UnitEnd::Failed(e))
            }
            Ok(Planned::Skip(reason)) => {
                if reason == SkipReason::NoWork {
                    self.ledger
                        .store_verdict(self.opts.job.name(), &path, stamp, Verdict::Done, None)?;
                }
                self.open.remove(&id);
                remove_dir(&self.layout.unit_dir(id))?;
                self.settle(id, &path, UnitEnd::Skipped(reason))
            }
            Ok(Planned::Tasks(chunks, restamp)) => {
                if let Some(stamp) = restamp {
                    self.ledger.set_unit_stamp(id, stamp)?;
                }
                self.ledger
                    .store_verdict(self.opts.job.name(), &path, stamp, Verdict::Todo, None)?;
                let tasks: Vec<NewTask> = chunks
                    .iter()
                    .map(|c| NewTask {
                        idx: c.idx(),
                        spec_json: c.to_value().to_string(),
                    })
                    .collect();
                self.ledger.add_tasks(id, &tasks)?;
                self.ledger.set_unit_state(id, UnitState::Encoding)?;
                let (record, dst) = {
                    let u = self.open.remove(&id).expect("open");
                    (self.ledger.unit(id)?, u.dst)
                };
                self.open_encoding(record, dst)
            }
        }
    }

    /// A task's lease ended with a result from its worker. A local worker wrote straight into
    /// `incoming/`; a remote one's output was pulled there first (E4).
    /// Worker `wi` ran it.
    fn on_task_result(
        &mut self,
        f: InFlight,
        wi: usize,
        result: Result<(), TaskError>,
    ) -> anyhow::Result<()> {
        let (id, idx, lease) = (f.unit, f.idx, f.lease);
        let fingerprint = f.fingerprint.clone();
        self.out.debug(format_args!(
            "task {} (unit {id}, chunk {idx}) from {}: {}",
            lease.task_id,
            self.workers[wi].name,
            match &result {
                Ok(()) => "finished".to_string(),
                Err(e) => format!("{e:?}"),
            }
        ));
        if result.is_ok() {
            self.ledger.advance(lease, TaskState::Verifying)?;
        }
        let unit = self.open.get_mut(&id).expect("an in-flight task's unit is open");
        unit.in_flight -= 1;
        let i = idx as usize;
        let incoming = self.layout.incoming(id, idx);
        let outcome = result.and_then(|()| {
            unit.chunks[i]
                .check(&incoming)
                .map_err(|e| TaskError::failed(FailureClass::Transient, format!("output check: {e}")))
        });
        match outcome {
            Ok(manifest) => {
                let done = self.layout.done(id, idx);
                remove_dir(&done)?;
                fs::create_dir_all(done.parent().expect("done has a parent"))?;
                fs::rename(&incoming, &done)
                    .with_context(|| format!("move {} into done/", incoming.display()))?;
                unit.count_done(i, &manifest);
                self.ledger
                    .end_attempt(lease, &done_with(manifest, fingerprint))?;
                unit.remaining -= 1;
                let pages = unit.chunks[i].pages();
                self.pages_done += pages;
                self.workers[wi].pages.add(Instant::now(), pages);
            }
            Err(TaskError::Cancelled) => {
                remove_dir(&incoming)?;
                self.ledger.end_attempt(
                    lease,
                    &AttemptEnd::Requeued {
                        reason: "cancelled".into(),
                    },
                )?;
            }
            Err(TaskError::Failed { class, message }) => {
                remove_dir(&incoming)?;
                unit.failures[i] += 1;
                let failures = unit.failures[i];
                let give_up = match class {
                    FailureClass::Transient => failures >= TRANSIENT_ATTEMPTS,
                    FailureClass::Deterministic => failures >= DETERMINISTIC_ATTEMPTS,
                    FailureClass::Capability => true,
                };
                let end = AttemptEnd::Failed {
                    class: error_class(class),
                    error: message.clone(),
                    counted: true,
                    give_up,
                };
                self.ledger.end_attempt(lease, &end)?;
                let ready = Ready {
                    ordinal: unit.record.ordinal,
                    unit: id,
                    idx,
                };
                if give_up {
                    unit.failed.get_or_insert(message.clone());
                    let path = unit.record.path.clone();
                    self.ready.retain(|r| r.unit != id);
                    self.delayed.retain(|(_, r)| r.unit != id);
                    self.cancel_unit_tasks(id);
                    self.log_error(&path, &message);
                } else if class == FailureClass::Transient {
                    let backoff = Duration::from_secs(1 << failures.min(4));
                    self.delayed.push((Instant::now() + backoff, ready));
                } else {
                    self.ready.insert(ready);
                }
            }
        }
        self.after_task(id)
    }

    /// Asks the workers to cancel every task of a failed unit still in flight. Tasks being
    /// pushed or pulled are marked, and dropped when their transfer returns.
    fn cancel_unit_tasks(&mut self, unit: i64) {
        for w in &mut self.workers {
            let Some(session) = &mut w.session else { continue };
            for (task_id, f) in &mut w.in_flight {
                if f.unit == unit && f.cancelled.is_none() {
                    f.cancelled = Some(CancelWhy::UnitFailed);
                    if f.stage == Stage::Sent {
                        let _ = session.send(&ToWorker::CancelTask {
                            task_id: *task_id,
                            epoch: f.lease.epoch,
                        });
                    }
                }
            }
        }
    }

    /// Fails the unit once its last in-flight task returns, or packs it once every task is done.
    fn after_task(&mut self, id: i64) -> anyhow::Result<()> {
        let unit = &self.open[&id];
        if unit.in_flight > 0 {
            return Ok(());
        }
        if let Some(error) = unit.failed.clone() {
            let path = unit.record.path.clone();
            self.open.remove(&id);
            remove_dir(&self.layout.unit_dir(id))?;
            let pages = error.lines().filter(|l| l.starts_with("Page ")).count();
            let message = if pages > 1 {
                format!("{pages} pages failed; see errors.log. Original retained.")
            } else {
                format!(
                    "{} Original retained.",
                    error.lines().next().unwrap_or("a task failed")
                )
            };
            return self.settle(id, &path, UnitEnd::Failed(message));
        }
        if unit.remaining > 0 || matches!(unit.phase, Phase::Packing | Phase::Publishing) {
            return Ok(());
        }
        if self.mixed_hold(id)? {
            return Ok(());
        }
        self.ledger.set_unit_state(id, UnitState::Finalizing)?;
        let unit = self.open.get_mut(&id).expect("open");
        unit.phase = Phase::Packing;
        if let Job::Xd(x) = &self.opts.job {
            let finish = task::XdFinish {
                job: x.clone(),
                done_dir: self.layout.done(id, 0),
                src: unit.record.path.clone(),
                stamp: unit.record.stamp,
                printed: x.printed.get(&unit.record.path).cloned().unwrap_or_default(),
            };
            spawn_unit_work(
                &self.events_tx,
                move || task::finish_xd(&finish).map(Packed::Xd),
                move |result| Event::Packed { unit: id, result },
            );
            return Ok(());
        }
        let job = PackJob {
            src: unit.record.path.clone(),
            stamp: unit.record.stamp,
            chunks: unit.chunks.clone(),
            done_dirs: unit
                .chunks
                .iter()
                .map(|c| self.layout.done(id, c.idx()))
                .collect(),
            part: self.layout.part(id, unit.publish_to()),
            output_dirs: self.opts.output.as_ref().and_then(|root| {
                unit.dst.as_ref().map(|d| {
                    (
                        d.parent().expect("output has a folder").to_path_buf(),
                        root.clone(),
                    )
                })
            }),
            smaller_only: self.opts.smaller_only,
            permissions_from: unit.dst.is_none().then(|| unit.record.path.clone()),
            build: self
                .opts
                .staging
                .is_some()
                .then(|| self.layout.unit_dir(id).join("packed.zip")),
            writes: self.writes.clone(),
        };
        let gate = self.packs.clone();
        spawn_unit_work(
            &self.events_tx,
            move || gate.run(|| pack_unit(&job)),
            move |result| Event::Packed { unit: id, result },
        );
        Ok(())
    }

    fn on_packed(&mut self, id: i64, result: Result<Packed, String>) -> anyhow::Result<()> {
        let result = match result {
            Ok(Packed::Part { size, xxh3 }) => return self.start_publish(id, size, xxh3),
            other => other,
        };
        let unit = self.open.remove(&id).expect("a packing unit is open");
        let path = unit.record.path.clone();
        let end = match result {
            Err(e) => {
                self.log_error(&path, &e);
                UnitEnd::Failed(e)
            }
            Ok(Packed::NotSmaller) => UnitEnd::Skipped(SkipReason::NotSmaller),
            Ok(Packed::Xd(done)) => {
                // The command's output, in one block (E13.5).
                self.out.erase();
                {
                    let mut stdout = io::stdout().lock();
                    let _ = stdout.write_all(&done.stdout);
                    let _ = stdout.flush();
                }
                self.out.loud(&done.stderr);
                for note in &done.notes {
                    self.out.loud(format!("{note}\n").as_bytes());
                }
                match done.conflict {
                    Some(c) => {
                        self.out.loud(format!("xd: {c}\n").as_bytes());
                        self.log_error(&path, &c);
                        self.failure_shown = true;
                        self.settle(id, &path, UnitEnd::Failed(c))?;
                        // The remote results stay in staging for inspection.
                        return Ok(());
                    }
                    None if done.exit != 0 => {
                        self.failure_shown = true;
                        UnitEnd::Failed(format!("the command exited with {}", done.exit))
                    }
                    None => UnitEnd::Committed {
                        bytes_before: unit.record.stamp.size,
                        bytes_after: unit.record.stamp.size,
                    },
                }
            }
            Ok(Packed::Part { .. }) => unreachable!("a part is published by start_publish"),
        };
        self.settle(id, &path, end)?;
        self.clean_unit(id);
        Ok(())
    }

    /// E6.1 step 2 here (the ledger lives on this thread), then steps 3 to 5 on a thread: on a
    /// busy disk, a rename and a folder sync can take minutes, and the loop must keep serving
    /// workers and Ctrl-C meanwhile. The part was made durable (step 1) by the pack thread.
    fn start_publish(&mut self, id: i64, size: u64, xxh3: String) -> anyhow::Result<()> {
        let unit = self.open.get_mut(&id).expect("a packing unit is open");
        let intent = CommitIntent {
            unit_id: unit.record.id,
            part: self.layout.part(id, unit.publish_to()),
            part_size: size,
            part_xxh3: xxh3,
            src_stamp: unit.record.stamp,
            dst: unit.publish_to().to_path_buf(),
        };
        let (src, in_place) = (unit.record.path.clone(), unit.dst.is_none());
        if let Err(e) = self.ledger.record_intent(&intent) {
            let _ = remove_file(&intent.part);
            let e = e.to_string();
            self.log_error(&src, &e);
            return self.finish_unit(id, UnitEnd::Failed(e));
        }
        crash_point(2);
        self.open.get_mut(&id).expect("open").phase = Phase::Publishing;
        spawn_unit_work(
            &self.events_tx,
            move || commit(&intent, &src, in_place),
            move |result| Event::Published { unit: id, result },
        );
        Ok(())
    }

    fn on_published(&mut self, id: i64, result: Result<UnitEnd, String>) -> anyhow::Result<()> {
        let end = match result {
            Ok(end) => end,
            Err(e) => {
                let unit = &self.open[&id];
                let (part, path) = (self.layout.part(id, unit.publish_to()), unit.record.path.clone());
                let _ = remove_file(&part);
                self.log_error(&path, &e);
                UnitEnd::Failed(e)
            }
        };
        self.finish_unit(id, end)
    }

    /// Settles a published (or failed) unit and removes its staging.
    fn finish_unit(&mut self, id: i64, end: UnitEnd) -> anyhow::Result<()> {
        let unit = self.open.remove(&id).expect("a publishing unit is open");
        let committed = matches!(end, UnitEnd::Committed { .. });
        self.settle(id, &unit.record.path, end)?;
        if committed {
            crash_point(6);
        }
        self.clean_unit(id);
        Ok(())
    }

    /// Removes a settled unit's staging on a thread: Detective Conan's is 24,000 pages.
    fn clean_unit(&mut self, id: i64) {
        self.cleaning += 1;
        let dir = self.layout.unit_dir(id);
        spawn_unit_work(
            &self.events_tx,
            move || remove_dir(&dir).map_err(|e| format!("{}: {e}", dir.display())),
            Event::Cleaned,
        );
    }

    /// E6.3: finishes or undoes a commit that was cut short. Returns the unit's end, or `None`
    /// when the unit must be packed again.
    fn recover_commit(&mut self, intent: &CommitIntent, src: &Path) -> anyhow::Result<Option<UnitEnd>> {
        let in_place = intent.dst == src;
        let matches = |path: &Path| {
            path.symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() == intent.part_size)
                && xdis_zip::hash_file(path).is_ok_and(|(_, h)| h == intent.part_xxh3)
        };
        if matches(&intent.dst) {
            if intent.part != intent.dst {
                remove_file(&intent.part)?;
            }
            return Ok(Some(UnitEnd::Committed {
                bytes_before: intent.src_stamp.size,
                bytes_after: intent.part_size,
            }));
        }
        if current_stamp(src) == Some(intent.src_stamp) {
            if matches(&intent.part) {
                return Ok(Some(commit(intent, src, in_place).unwrap_or_else(|e| {
                    self.log_error(src, &e);
                    UnitEnd::Failed(e)
                })));
            }
            remove_file(&intent.part)?;
            self.ledger.drop_intent(intent.unit_id)?;
            return Ok(None);
        }
        remove_file(&intent.part)?;
        let e = "source changed during commit. The source was left as it is.".to_string();
        self.log_error(src, &e);
        Ok(Some(UnitEnd::Failed(e)))
    }

    fn settle(&mut self, id: i64, path: &Path, end: UnitEnd) -> anyhow::Result<()> {
        self.ledger.settle_unit(id, &end)?;
        // The failure record (plan.md step 10). `xd` is fd: it runs every command each time.
        if !matches!(self.opts.job, Job::Xd(_)) {
            let job = self.opts.job.name();
            match &end {
                UnitEnd::Failed(e) => {
                    let stamp = self.ledger.unit(id)?.stamp;
                    self.ledger.record_failure(
                        job,
                        path,
                        stamp,
                        e,
                        &self.layout.run_id,
                        xdis_ledger::now_ms(),
                    )?;
                    self.to_hash.push_back((path.to_path_buf(), stamp));
                    self.pump_hashes();
                }
                _ => {
                    if self.ledger.failure(job, path)?.is_some() {
                        self.ledger.forget_failure(job, path)?;
                    }
                }
            }
        }
        self.settled += 1;
        self.settles.add(Instant::now(), 1);
        let progress = format!(
            "[{}/{}]",
            self.settled + self.summary.already_settled,
            self.summary.units
        );
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let line = match &end {
            UnitEnd::Committed {
                bytes_before,
                bytes_after,
            } => {
                self.summary.committed += 1;
                self.summary.bytes_before += bytes_before;
                self.summary.bytes_after += bytes_after;
                format!(
                    "{progress} converted {name}: {} → {} ({})",
                    human_bytes(*bytes_before),
                    human_bytes(*bytes_after),
                    crate::view::saving(
                        *bytes_after as f64 / (*bytes_before).max(1) as f64,
                        crate::view::Style::PLAIN
                    )
                )
            }
            UnitEnd::Skipped(reason) => {
                *self.summary.skipped.entry(*reason).or_default() += 1;
                format!("{progress} skipped {name} ({})", skip_text(*reason))
            }
            UnitEnd::Failed(e) => {
                self.summary.failed += 1;
                format!("{progress} FAILED {name}: {}", e.lines().next().unwrap_or(""))
            }
        };
        // Only conversions and failures are worth a line each; skips are counted in the summary.
        if !matches!(end, UnitEnd::Skipped(_)) {
            self.out.info(&line);
        }
        // xd is quiet, but a file that failed without its command saying why must not pass unseen.
        let shown = std::mem::take(&mut self.failure_shown);
        if let (UnitEnd::Failed(e), Job::Xd(x), false) = (&end, &self.opts.job, shown) {
            let printed = x.printed.get(path).map_or(path, Path::new);
            self.out
                .loud(format!("xd: {}: {e}\n", printed.display()).as_bytes());
        }
        Ok(())
    }

    fn log_error(&mut self, path: &Path, error: &str) {
        let log = self.layout.errors_log();
        let written = fs::create_dir_all(&self.layout.run_dir).and_then(|()| {
            let mut f = File::options().create(true).append(true).open(&log)?;
            writeln!(f, "{}\n{error}\n", path.display())?;
            f.flush()
        });
        if let Err(e) = written {
            let _ = writeln!(
                self.out,
                "could not write {} ({e}):\n{}\n{error}",
                log.display(),
                path.display()
            );
        }
    }
}

impl OpenUnit {
    fn new(record: UnitRecord, dst: Option<PathBuf>, phase: Phase) -> Self {
        OpenUnit {
            record,
            dst,
            phase,
            chunks: Vec::new(),
            task_ids: Vec::new(),
            failures: Vec::new(),
            remaining: 0,
            in_flight: 0,
            failed: None,
            baseline_only: HashSet::new(),
            awaiting_mixed: false,
            bytes_in: 0,
            bytes_out: 0,
        }
    }

    /// Counts a chunk done, with its manifest, toward the archive's size so far.
    fn count_done(&mut self, idx: usize, manifest_json: &str) {
        let Some(TaskSpec::Chunk(chunk)) = self.chunks.get(idx) else {
            return;
        };
        let Ok(manifest) = serde_json::from_str::<Manifest>(manifest_json) else {
            return;
        };
        self.bytes_in += chunk.pages.iter().map(|p| p.compressed_size).sum::<u64>();
        self.bytes_out += manifest.pages.iter().map(|p| p.size).sum::<u64>();
    }

    /// The size the packed archive will roughly have: the source less its pages, plus what they
    /// were encoded to (complete once every chunk is done).
    fn packed_estimate(&self) -> Option<u64> {
        let pages: u64 = self
            .chunks
            .iter()
            .map(|c| match c {
                TaskSpec::Chunk(c) => c.pages.iter().map(|p| p.compressed_size).sum(),
                TaskSpec::Exec(_) => 0,
            })
            .sum();
        if pages == 0 {
            return None;
        }
        Some(self.record.stamp.size.saturating_sub(pages) + self.bytes_out)
    }
}

fn done_with(manifest_json: String, fingerprint_id: Option<String>) -> AttemptEnd {
    AttemptEnd::Done {
        manifest_json: Some(manifest_json),
        fingerprint_id,
    }
}

/// Handlers for SIGINT and SIGTERM (E7), and those signals blocked in this thread and every
/// thread it starts later. Only the thread that listens on the returned iterator unblocks them.
/// Otherwise the kernel delivers a Ctrl-C to the main thread even while that thread is in
/// uninterruptible sleep in the filesystem, and a second Ctrl-C arriving meanwhile is merged
/// with the first: a double Ctrl-C became a drain. Child processes start with an empty mask
/// (Rust's `Command` clears it), so workers and encoders still see the terminal's Ctrl-C.
pub fn interrupt_signals() -> anyhow::Result<Signals> {
    let signals = Signals::new([signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM])
        .context("install signal handlers")?;
    signal_mask(SigmaskHow::SIG_BLOCK).context("block SIGINT and SIGTERM")?;
    Ok(signals)
}

fn signal_mask(how: SigmaskHow) -> nix::Result<()> {
    let mut set = SigSet::empty();
    set.add(Signal::SIGINT);
    set.add(Signal::SIGTERM);
    pthread_sigmask(how, Some(&set), None)
}

/// Test hook for E6.3: `XDIS_TEST_CRASH_AFTER_COMMIT_STEP=N` aborts the process right after step N
/// of E6.1, as a power cut would. Only tests set it.
fn crash_point(step: u32) {
    if std::env::var("XDIS_TEST_CRASH_AFTER_COMMIT_STEP").is_ok_and(|v| v == step.to_string()) {
        std::process::abort();
    }
}

/// E6.1 steps 3 to 5, after the intent is recorded: recheck the source, rename (in place) or link
/// without overwriting (to an output path), and sync the directory. The caller settles the unit,
/// which deletes the intent (step 6).
fn commit(intent: &CommitIntent, src: &Path, in_place: bool) -> Result<UnitEnd, String> {
    if current_stamp(src) != Some(intent.src_stamp) {
        let _ = remove_file(&intent.part);
        return Err("source archive changed while it was being processed. Original retained.".into());
    }
    crash_point(3);
    // Test hook: a commit as slow as one on a saturated pool.
    if let Some(secs) = std::env::var("XDIS_TEST_SLOW_COMMIT")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        thread::sleep(Duration::from_secs_f64(secs));
    }
    let committed = UnitEnd::Committed {
        bytes_before: intent.src_stamp.size,
        bytes_after: intent.part_size,
    };
    let end = if in_place {
        fs::rename(&intent.part, &intent.dst)
            .map_err(|e| format!("atomically replace source (original retained): {e}"))?;
        committed
    } else {
        match fs::hard_link(&intent.part, &intent.dst) {
            Ok(()) => {
                let _ = remove_file(&intent.part);
                committed
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let _ = remove_file(&intent.part);
                return Ok(UnitEnd::Skipped(SkipReason::Exists));
            }
            Err(e) => {
                return Err(format!(
                    "publish without overwriting any file (the output folder must support hard links): {e}"
                ))
            }
        }
    };
    crash_point(4);
    let folder = intent.dst.parent().unwrap_or(Path::new("/"));
    sync_dir(folder).map_err(|e| format!("the archive was published, but syncing its folder failed: {e}"))?;
    crash_point(5);
    Ok(end)
}

fn failure_class(class: &str) -> FailureClass {
    match class {
        "deterministic" => FailureClass::Deterministic,
        "capability" => FailureClass::Capability,
        _ => FailureClass::Transient,
    }
}

fn error_class(class: FailureClass) -> ErrorClass {
    match class {
        FailureClass::Transient => ErrorClass::Transient,
        FailureClass::Deterministic => ErrorClass::Deterministic,
        FailureClass::Capability => ErrorClass::Capability,
    }
}

pub fn skip_text(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::Empty => "empty file",
        SkipReason::NoWork => "no JPEG or PNG pages",
        SkipReason::NotSmaller => "not smaller",
        SkipReason::Exists => "output exists",
    }
}

pub use crate::display::human_bytes;

/// Bytes of the files under `dir` (0 if it is gone).
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

/// The closing summary lines.
pub fn summary_text(s: &Summary) -> String {
    let mut text = String::new();
    let noun = if s.files { "files" } else { "archives" };
    let _ = write!(text, "{} {noun}: {} converted", s.units, s.committed);
    if s.skipped_total() > 0 {
        let mut reasons: Vec<_> = s.skipped.iter().collect();
        reasons.sort();
        let detail: Vec<String> = reasons
            .iter()
            .map(|(r, n)| format!("{n} {}", skip_text(**r)))
            .collect();
        let _ = write!(text, ", {} skipped ({})", s.skipped_total(), detail.join(", "));
    }
    if s.failed > 0 {
        let _ = write!(text, ", {} FAILED", s.failed);
    }
    if s.failed_before > 0 {
        let _ = write!(text, ", {} failed before (not retried)", s.failed_before);
    }
    if s.already_settled > 0 {
        let _ = write!(text, ", {} finished earlier", s.already_settled);
    }
    text.push('.');
    if s.committed > 0 && s.bytes_before > 0 {
        let _ = write!(
            text,
            "\nConverted {noun}: {} → {} ({:.1}%).",
            human_bytes(s.bytes_before),
            human_bytes(s.bytes_after),
            s.bytes_after as f64 * 100.0 / s.bytes_before as f64
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_into_the_library_is_hashed_as_it_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("packed.zip"), dir.path().join("lib.part"));
        let data: Vec<u8> = (0..(9u32 << 20)).map(|i| (i % 251) as u8).collect();
        fs::write(&from, &data).unwrap();
        fs::write(&to, b"stale").unwrap();
        let (size, xxh3) = copy_hashed(&from, &to).unwrap();
        assert_eq!(size, data.len() as u64);
        assert_eq!(fs::read(&to).unwrap(), data);
        assert_eq!((size, xxh3), xdis_zip::hash_file(&from).unwrap());
    }

    #[test]
    fn a_gate_lets_in_at_most_its_number() {
        let gate = Gate::new(2);
        let inside = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let most = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (gate, inside, most) = (gate.clone(), inside.clone(), most.clone());
                thread::spawn(move || {
                    gate.run(|| {
                        let now = inside.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        most.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(20));
                        inside.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    });
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(most.load(std::sync::atomic::Ordering::SeqCst), 2);
        // A panic inside gives its turn back.
        let g = gate.clone();
        assert!(thread::spawn(move || g.run(|| panic!("boom"))).join().is_err());
        gate.run(|| ());
        gate.run(|| ());
    }

    #[test]
    fn the_parallel_scan_finds_what_a_plain_walk_does() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut expected = Vec::new();
        for a in 0..20 {
            for b in 0..5 {
                let d = root.join(format!("s{a}/v{b}"));
                fs::create_dir_all(&d).unwrap();
                for c in 0..3 {
                    let f = d.join(format!("b{c}.cbz"));
                    fs::write(&f, b"x").unwrap();
                    expected.push(f);
                }
                fs::write(d.join("notes.txt"), b"x").unwrap();
            }
        }
        fs::create_dir_all(root.join(".xdis/units")).unwrap();
        fs::write(root.join(".xdis/units/staged.cbz"), b"x").unwrap();
        expected.sort();
        for threads in [1, 16] {
            let (mut found, busy) = walk(root, &Job::Comics, threads).unwrap();
            found.sort();
            assert_eq!(found, expected);
            assert!(busy.is_empty());
            let metas = stat_all(&found, threads).unwrap();
            assert_eq!(metas.len(), found.len());
        }
        assert!(stat_all(&[], 16).unwrap().is_empty());

        // An unreadable directory fails the scan, as it did before.
        let locked = root.join("s3/v1");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(&locked).is_ok(); // root ignores permissions
        let result = walk(root, &Job::Comics, 16);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        if !readable {
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("s3/v1"), "{err}");
        }
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn output_dirs_refuse_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("out");
        create_output_dirs(&root.join("a/b"), &root).unwrap();
        assert!(root.join("a/b").is_dir());
        std::os::unix::fs::symlink(dir.path(), root.join("link")).unwrap();
        let err = create_output_dirs(&root.join("link/c"), &root).unwrap_err();
        assert!(err.contains("real directory"), "{err}");
    }
}
