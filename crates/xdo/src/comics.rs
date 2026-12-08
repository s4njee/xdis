//! The `comics-avif` coordinator: discovery and classification (E2.1), planning and extraction
//! (E2.2, E2.3), handing tasks to worker sessions under leases (E3, E5), packing and verification
//! (E2.5), publication (E2.6), and Ctrl-C (E7).
//!
//! One thread owns the ledger and makes every decision. Encoding runs in worker processes
//! (`xdo worker --stdio`, one session each); planning and packing run in one short-lived thread per
//! unit. Session readers, unit threads and the signal thread all report over one channel.
//! Archives are opened (planned and staged) while the encoders could use more work, up to
//! `open_units` at once, and tasks are handed out earliest archive first, so archives finish
//! roughly in order and staging stays bounded (E5.1).
//!
//! Staging (plan.md §4): `<root>/.xdo/runs/<run>/units/<unit>/{tasks,incoming,done}/<idx>`. The
//! packed archive is written as `.xdo-part-<run>-<unit>` in the folder it will be published to.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use xdo_jobs::comics::{check_output, Manifest};
use xdo_jobs::{FailureClass, TaskError};
use xdo_ledger::{
    AttemptEnd, CommitIntent, ErrorClass, FileStamp, Lease, Ledger, NewTask, NewUnit, RunRecord, RunState,
    SkipReason, TaskState, UnitEnd, UnitRecord, UnitState, Verdict,
};
use xdo_proto::{FromWorker, ToWorker, LOST_AFTER_SECS};
use xdo_transport::{LocalTransport, TaskDirs, Transport};
use xdo_zip::{ChunkSpec, Classification, ExpectedPage};

use crate::guard::{self, XDO_DIR};
use crate::paths::is_archive;
use crate::session::{Session, SessionEvent};

pub const JOB: &str = "comics-avif";
const WORKER: &str = "local";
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

#[derive(Debug, Clone)]
pub struct Options {
    /// Canonical input: a directory, or one archive.
    pub input: PathBuf,
    /// Canonical output root; `None` means in place.
    pub output: Option<PathBuf>,
    pub smaller_only: bool,
    pub chunk_pages: usize,
    pub open_units: usize,
    /// Slots of the local worker.
    pub slots: usize,
    pub ignore_czbtoavif: bool,
    /// A task is cancelled and retried once it has run this long per page (E5.2).
    pub page_timeout: Duration,
    /// After the first Ctrl-C, how long to wait for tasks in flight before aborting (E7.4).
    pub drain_timeout: Duration,
}

impl Options {
    /// The folder that holds `.xdo/`: the input directory, or the input archive's folder.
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
    /// Units settled by an earlier invocation of this run.
    pub already_settled: usize,
    /// Ctrl-C (or SIGTERM) stopped the run before every unit settled.
    pub interrupted: bool,
    pub bytes_before: u64,
    pub bytes_after: u64,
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
    let mut found = Vec::new();
    let mut busy = Vec::new();
    let dir_mode = opts.input.is_dir();
    if dir_mode {
        let mut dirs = vec![opts.input.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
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
                    } else if name != XDO_DIR {
                        dirs.push(path);
                    }
                } else if kind.is_file() && is_archive(&path) {
                    found.push(path);
                }
            }
        }
    } else {
        found.push(opts.input.clone());
    }
    found.sort();
    let mut destinations = HashMap::new();
    let mut candidates = Vec::with_capacity(found.len());
    for path in found {
        let meta = path
            .symlink_metadata()
            .with_context(|| format!("read {}", path.display()))?;
        let dst = match &opts.output {
            None => None,
            Some(root) => {
                let relative = if dir_mode {
                    path.strip_prefix(&opts.input)
                        .expect("found under the input")
                        .to_path_buf()
                } else {
                    PathBuf::from(path.file_name().expect("an archive has a file name"))
                };
                let dst = root.join(relative).with_extension("cbz");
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

// ---------------------------------------------------------------------------------------------
// Staging layout

struct Layout {
    run_id: String,
    run_dir: PathBuf,
}

impl Layout {
    fn unit_dir(&self, unit: i64) -> PathBuf {
        self.run_dir.join("units").join(unit.to_string())
    }
    fn tasks_dir(&self, unit: i64) -> PathBuf {
        self.unit_dir(unit).join("tasks")
    }
    fn task_input(&self, unit: i64, idx: u32) -> PathBuf {
        self.tasks_dir(unit).join(idx.to_string())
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
        folder.join(format!(".xdo-part-{}-{unit}", self.run_id))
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
    Chunks(Vec<ChunkSpec>),
}

struct PlanJob {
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
    if job.stamp.size == 0 {
        return Ok(Planned::Skip(SkipReason::Empty));
    }
    if xdo_zip::classify(&job.src).map_err(|e| e.to_string())? == Classification::NoWork {
        return Ok(Planned::Skip(SkipReason::NoWork));
    }
    let plan = xdo_zip::plan(&job.src).map_err(|e| e.to_string())?;
    if plan.pages.is_empty() {
        return Ok(Planned::Skip(SkipReason::NoWork));
    }
    let tmp = job.tasks_dir.with_extension("tmp");
    remove_dir(&tmp)
        .and_then(|()| remove_dir(&job.tasks_dir))
        .map_err(|e| format!("clear staging: {e}"))?;
    let chunks =
        xdo_zip::extract_chunks(&job.src, &plan, job.chunk_pages, &tmp).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &job.tasks_dir).map_err(|e| format!("publish staging: {e}"))?;
    Ok(Planned::Chunks(chunks))
}

struct PackJob {
    src: PathBuf,
    stamp: FileStamp,
    chunks: Vec<ChunkSpec>,
    done_dirs: Vec<PathBuf>,
    part: PathBuf,
    output_dirs: Option<(PathBuf, PathBuf)>,
    smaller_only: bool,
}

enum Packed {
    Part { size: u64, xxh3: String },
    NotSmaller,
}

fn pack_unit(job: &PackJob) -> Result<Packed, String> {
    if current_stamp(&job.src) != Some(job.stamp) {
        return Err("source archive changed while it was being processed. Original retained.".into());
    }
    let plan = xdo_zip::plan(&job.src).map_err(|e| e.to_string())?;
    let planned: Vec<_> = job.chunks.iter().flat_map(|c| c.pages.iter().cloned()).collect();
    if plan.pages != planned {
        return Err("source archive no longer matches its plan. Original retained.".into());
    }
    let mut avif_for = HashMap::new();
    let mut expected = Vec::with_capacity(planned.len());
    for (chunk, dir) in job.chunks.iter().zip(&job.done_dirs) {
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
    let packed = xdo_zip::pack(&job.src, &plan, |n| avif_for[&n].clone(), &job.part)
        .and_then(|size| xdo_zip::verify(&job.part, plan.member_count, &expected).map(|()| size));
    let size = match packed {
        Ok(size) => size,
        Err(e) => {
            let _ = remove_file(&job.part);
            return Err(format!("pack: {e}"));
        }
    };
    if job.smaller_only && size >= job.stamp.size {
        let _ = remove_file(&job.part);
        return Ok(Packed::NotSmaller);
    }
    let (_, xxh3) = xdo_zip::hash_file(&job.part).map_err(|e| format!("hash {}: {e}", job.part.display()))?;
    Ok(Packed::Part { size, xxh3 })
}

fn read_manifest(dir: &Path) -> Result<Manifest, String> {
    let path = dir.join(xdo_jobs::comics::MANIFEST_FILE);
    let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))
}

enum Event {
    Planned {
        unit: i64,
        result: Result<Planned, String>,
    },
    Packed {
        unit: i64,
        result: Result<Packed, String>,
    },
    /// From worker `worker`'s session number `seq`. Events from an earlier session are ignored.
    Session {
        worker: usize,
        seq: u32,
        event: SessionEvent,
    },
    /// The first or second Ctrl-C (or SIGTERM). A third exits at once.
    Interrupt(u32),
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
}

struct OpenUnit {
    record: UnitRecord,
    dst: Option<PathBuf>,
    phase: Phase,
    chunks: Vec<ChunkSpec>,
    task_ids: Vec<i64>,
    failures: Vec<u32>,
    remaining: usize,
    in_flight: usize,
    /// Set when a task gave up: the unit fails once its in-flight tasks return.
    failed: Option<String>,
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

struct InFlight {
    unit: i64,
    idx: u32,
    lease: Lease,
    deadline: Instant,
    cancelled: Option<CancelWhy>,
}

/// One configured worker and its current session.
struct Worker {
    name: String,
    slots: usize,
    transport: Box<dyn Transport>,
    session: Option<Session>,
    /// Numbers this worker's sessions; events carry it.
    seq: u32,
    in_flight: HashMap<i64, InFlight>,
    /// When to start the next session, after a lost one.
    restart_at: Option<Instant>,
    /// Sessions in a row that ended without finishing a task.
    failures_in_row: u32,
    finished_a_task: bool,
}

impl Worker {
    fn ready(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.slots.is_some())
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
    out: W,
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
    settled: usize,
}

/// Runs (or resumes) `run` to the end. The caller holds the run lock.
pub fn run(ledger: &mut Ledger, run: &RunRecord, opts: &Options, out: impl Write) -> anyhow::Result<Summary> {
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
    ledger.requeue_leased(&run.id, "xdo restarted")?;

    let layout = Layout {
        run_id: run.id.clone(),
        run_dir: opts.root().join(XDO_DIR).join("runs").join(&run.id),
    };
    let (events_tx, events) = mpsc::channel();
    ledger.end_open_sessions(&run.id, "coordinator restarted")?;
    let mut driver = Driver {
        ledger,
        opts,
        layout,
        out,
        events_tx,
        events,
        workers: vec![Worker {
            name: WORKER.into(),
            slots: opts.slots,
            transport: Box::new(LocalTransport),
            session: None,
            seq: 0,
            in_flight: HashMap::new(),
            restart_at: Some(Instant::now()),
            failures_in_row: 0,
            finished_a_task: false,
        }],
        mode: Mode::Running,
        pending: VecDeque::new(),
        open: HashMap::new(),
        ready: BTreeSet::new(),
        delayed: Vec::new(),
        summary: Summary::default(),
        settled: 0,
    };
    driver.reconcile(&discovered.candidates)?;
    let mut signals = Signals::new([SIGINT, SIGTERM]).context("install signal handlers")?;
    let signal_handle = signals.handle();
    {
        let tx = driver.events_tx.clone();
        thread::spawn(move || {
            let mut count = 0;
            for _ in signals.forever() {
                count += 1;
                if count >= 3 {
                    eprintln!("Interrupted. Rerun the same command to resume.");
                    std::process::exit(130);
                }
                let _ = tx.send(Event::Interrupt(count));
            }
        });
    }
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
    if summary.failed == 0 && !interrupted {
        driver.ledger.set_run_state(&run.id, RunState::Completed)?;
        let _ = remove_dir(&driver.layout.run_dir);
    }
    Ok(summary)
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
            match state {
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
            let stale = unit.stamp != candidate.stamp;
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
            match self.mode {
                Mode::Running => {
                    self.fill_window()?;
                    self.dispatch()?;
                    if self.open.is_empty() && self.pending.is_empty() {
                        return Ok(false);
                    }
                }
                Mode::Draining { until } => {
                    if self.open.is_empty() && self.pending.is_empty() {
                        return Ok(false);
                    }
                    let busy =
                        self.in_flight_total() > 0 || self.open.values().any(|u| u.phase != Phase::Encoding);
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
                Ok(event) => self.handle(event)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => unreachable!("the driver holds a sender"),
            }
        }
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
                if f.cancelled.is_none() {
                    next = next.min(f.deadline);
                }
            }
        }
        if let Mode::Draining { until } = self.mode {
            next = next.min(until);
        }
        next.saturating_duration_since(now).max(Duration::from_millis(1))
    }

    fn in_flight_total(&self) -> usize {
        self.workers.iter().map(|w| w.in_flight.len()).sum()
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

    /// Stops every session and requeues whatever it still held.
    fn stop_workers(&mut self, reason: &str) {
        for i in 0..self.workers.len() {
            let w = &mut self.workers[i];
            w.restart_at = None;
            if let Some(mut s) = w.session.take() {
                s.stop();
                let _ = self.ledger.end_session(&s.id, reason);
            }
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
                let quiet = now.saturating_duration_since(s.last_seen);
                if s.slots.is_none() && now.saturating_duration_since(s.started) > HELLO_TIMEOUT {
                    self.lose_worker(i, "no hello_ack within 30 s")?;
                } else if s.slots.is_some() && quiet > Duration::from_secs(LOST_AFTER_SECS) {
                    self.lose_worker(i, "no heartbeat for 15 s")?;
                }
                continue;
            }
            if w.restart_at.is_some_and(|at| at <= now) && self.mode == Mode::Running {
                w.restart_at = None;
                w.seq += 1;
                let seq = w.seq;
                let session_id = format!("{}-{}-{}-{seq}", self.layout.run_id, w.name, xdo_ledger::now_ms());
                let tx = self.events_tx.clone();
                let session =
                    Session::spawn_local(&w.name, &self.layout.run_id, &session_id, w.slots, move |event| {
                        let _ = tx.send(Event::Session {
                            worker: i,
                            seq,
                            event,
                        });
                    })
                    .with_context(|| format!("start worker {}", w.name))?;
                w.finished_a_task = false;
                self.ledger
                    .start_session(&session_id, &self.layout.run_id, &w.name)?;
                self.workers[i].session = Some(session);
            }
        }
        for w in &mut self.workers {
            let Some(session) = &mut w.session else { continue };
            for (task_id, f) in &mut w.in_flight {
                if f.cancelled.is_none() && f.deadline <= now {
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

    /// Ends worker `i`'s session: its tasks go back to the queue without counting as failures
    /// (E5.3), and a new session is started with backoff while the run is running.
    fn lose_worker(&mut self, i: usize, reason: &str) -> anyhow::Result<()> {
        let w = &mut self.workers[i];
        let Some(mut session) = w.session.take() else {
            return Ok(());
        };
        session.stop();
        self.ledger.end_session(&session.id, reason)?;
        let w = &mut self.workers[i];
        if w.finished_a_task {
            w.failures_in_row = 0;
        } else {
            w.failures_in_row += 1;
        }
        let failures = w.failures_in_row;
        let name = w.name.clone();
        let in_flight: Vec<InFlight> = w.in_flight.drain().map(|(_, f)| f).collect();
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
        let _ = writeln!(self.out, "Worker {name} lost ({reason}); restarting it.");
        if failures >= MAX_WORKER_FAILURES {
            bail!("worker {name} failed {failures} times in a row without finishing a task (last: {reason})");
        }
        let backoff = Duration::from_secs(1 << failures.min(3));
        self.workers[i].restart_at = Some(Instant::now() + backoff);
        Ok(())
    }

    /// Opens units while the encoders could use more work (about two tasks per slot) and fewer
    /// than `open_units` are open, settling cached and empty ones on the way. A unit still being
    /// planned counts as [`PLANNING_ESTIMATE`] tasks.
    fn fill_window(&mut self) -> anyhow::Result<()> {
        loop {
            let planning = self.open.values().filter(|u| u.phase == Phase::Planning).count();
            let queued =
                self.ready.len() + self.delayed.len() + self.in_flight_total() + planning * PLANNING_ESTIMATE;
            if self.open.len() >= self.opts.open_units || queued >= 2 * self.slots_total() {
                return Ok(());
            }
            let Some((record, dst)) = self.pending.pop_front() else {
                return Ok(());
            };
            if record.stamp.size == 0 {
                self.settle(record.id, &record.path, UnitEnd::Skipped(SkipReason::Empty))?;
                continue;
            }
            let cached = self.ledger.cached_verdict(JOB, &record.path, record.stamp)?;
            let exists = dst
                .as_ref()
                .is_some_and(|d| d.symlink_metadata().is_ok_and(|m| m.is_file()));
            if cached == Some(Verdict::Done) && !exists {
                self.settle(record.id, &record.path, UnitEnd::Skipped(SkipReason::NoWork))?;
                continue;
            }
            self.ledger.set_unit_state(record.id, UnitState::Planning)?;
            let job = PlanJob {
                src: record.path.clone(),
                stamp: record.stamp,
                dst: dst.clone(),
                tasks_dir: self.layout.tasks_dir(record.id),
                chunk_pages: self.opts.chunk_pages,
            };
            let unit = record.id;
            spawn_unit_work(
                &self.events_tx,
                move || plan_unit(&job),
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
            let chunk: ChunkSpec = serde_json::from_str(&task.spec_json)
                .with_context(|| format!("task {} has an unreadable spec", task.id))?;
            unit.chunks.push(chunk);
            unit.task_ids.push(task.id);
            unit.failures.push(task.failures);
            // A chunk recorded as done must still be in staging, intact (E1.3).
            let redo = task.state == TaskState::Done
                && check_output(
                    &self.layout.done(task.unit_id, task.idx),
                    unit.chunks.last().expect("pushed"),
                )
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
        for wi in 0..self.workers.len() {
            while self.workers[wi].ready() && self.workers[wi].in_flight.len() < self.workers[wi].slots {
                let Some(next) = self.ready.pop_first() else {
                    return Ok(());
                };
                if !self.dispatch_one(wi, next)? {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Hands one ready task to worker `wi`, or adopts its output if it finished before a crash.
    /// Returns false if the worker could not take it.
    fn dispatch_one(&mut self, wi: usize, next: Ready) -> anyhow::Result<bool> {
        let Some(unit) = self.open.get(&next.unit) else {
            return Ok(true);
        };
        if unit.failed.is_some() {
            return Ok(true);
        }
        let i = next.idx as usize;
        let task_id = unit.task_ids[i];
        let pages = unit.chunks[i].pages.len() as u32;
        let done_dir = self.layout.done(next.unit, next.idx);
        // A chunk finished before a crash, but not recorded, is adopted (E1.3).
        if done_dir.is_dir() {
            if let Ok(manifest) = check_output(&done_dir, &unit.chunks[i]) {
                if let Some(lease) = self
                    .ledger
                    .begin_attempt(task_id, WORKER, None, TaskState::Verifying)?
                {
                    self.ledger.end_attempt(lease, &done_with(&manifest))?;
                }
                self.open.get_mut(&next.unit).expect("open").remaining -= 1;
                self.after_task(next.unit)?;
                return Ok(true);
            }
            remove_dir(&done_dir)?;
        }
        let spec = serde_json::to_value(&unit.chunks[i]).expect("ChunkSpec serializes");
        let dirs = TaskDirs {
            task_id,
            input: self.layout.task_input(next.unit, next.idx),
            incoming: self.layout.incoming(next.unit, next.idx),
        };
        remove_dir(&dirs.incoming)?;
        let worker = &mut self.workers[wi];
        let wdirs = worker.transport.worker_dirs(&dirs)?;
        let session = worker.session.as_mut().expect("a ready worker has a session");
        let Some(lease) =
            self.ledger
                .begin_attempt(task_id, &worker.name, Some(&session.id), TaskState::Queued)?
        else {
            bail!("task {task_id} could not be leased");
        };
        let sent = session.send(&ToWorker::RunTask {
            task_id,
            epoch: lease.epoch,
            job: JOB.into(),
            spec,
            input_dir: wdirs.input,
            output_dir: wdirs.output,
        });
        if sent.is_err() {
            self.ledger.end_attempt(
                lease,
                &AttemptEnd::Requeued {
                    reason: "worker channel broke".into(),
                },
            )?;
            self.ready.insert(next);
            self.lose_worker(wi, "its channel broke")?;
            return Ok(false);
        }
        worker.in_flight.insert(
            task_id,
            InFlight {
                unit: next.unit,
                idx: next.idx,
                lease,
                deadline: Instant::now() + self.opts.page_timeout * pages.max(1),
                cancelled: None,
            },
        );
        self.open.get_mut(&next.unit).expect("open").in_flight += 1;
        Ok(true)
    }

    fn handle(&mut self, event: Event) -> anyhow::Result<()> {
        match event {
            Event::Planned { unit, result } => self.on_planned(unit, result),
            Event::Packed { unit, result } => self.on_packed(unit, result),
            Event::Session { worker, seq, event } => {
                if self.workers[worker].seq != seq || self.workers[worker].session.is_none() {
                    return Ok(());
                }
                match event {
                    SessionEvent::Message(msg) => self.on_message(worker, msg),
                    SessionEvent::Gone(reason) => self.lose_worker(worker, &reason),
                }
            }
            Event::Interrupt(_) => Ok(()),
        }
    }

    fn on_message(&mut self, wi: usize, msg: FromWorker) -> anyhow::Result<()> {
        let w = &mut self.workers[wi];
        let session = w.session.as_mut().expect("checked by handle");
        session.last_seen = Instant::now();
        match msg {
            FromWorker::HelloAck { slots, .. } => {
                session.slots = Some(slots);
                w.slots = w.slots.min(slots as usize).max(1);
            }
            FromWorker::TaskStarted { task_id, epoch } => {
                if let Some(f) = w.in_flight.get(&task_id).filter(|f| f.lease.epoch == epoch) {
                    self.ledger.advance(f.lease, TaskState::Running)?;
                }
            }
            FromWorker::TaskDone { task_id, epoch, .. } => {
                if let Some(f) = take_in_flight(&mut w.in_flight, task_id, epoch) {
                    w.finished_a_task = true;
                    let _ = session.send(&ToWorker::Release {
                        task_ids: vec![task_id],
                    });
                    let result = match f.cancelled {
                        Some(CancelWhy::UnitFailed) => Err(TaskError::Cancelled),
                        _ => Ok(()),
                    };
                    self.on_task_result(f, result)?;
                }
            }
            FromWorker::TaskFailed {
                task_id,
                epoch,
                class,
                error,
            } => {
                if let Some(f) = take_in_flight(&mut w.in_flight, task_id, epoch) {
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
                    self.on_task_result(f, result)?;
                }
            }
            FromWorker::TaskProgress { .. }
            | FromWorker::Heartbeat { .. }
            | FromWorker::FingerprintChanged { .. } => {}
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
                        .store_verdict(JOB, &path, stamp, Verdict::Done, None)?;
                }
                self.open.remove(&id);
                remove_dir(&self.layout.unit_dir(id))?;
                self.settle(id, &path, UnitEnd::Skipped(reason))
            }
            Ok(Planned::Chunks(chunks)) => {
                self.ledger
                    .store_verdict(JOB, &path, stamp, Verdict::Todo, None)?;
                let tasks: Vec<NewTask> = chunks
                    .iter()
                    .map(|c| NewTask {
                        idx: c.idx,
                        spec_json: serde_json::to_string(c).expect("ChunkSpec serializes"),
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
    /// `incoming/`; a remote one would be pulled first (E4).
    fn on_task_result(&mut self, f: InFlight, result: Result<(), TaskError>) -> anyhow::Result<()> {
        let (id, idx, lease) = (f.unit, f.idx, f.lease);
        if result.is_ok() {
            self.ledger.advance(lease, TaskState::Verifying)?;
        }
        let unit = self.open.get_mut(&id).expect("an in-flight task's unit is open");
        unit.in_flight -= 1;
        let i = idx as usize;
        let incoming = self.layout.incoming(id, idx);
        let outcome = result.and_then(|()| {
            check_output(&incoming, &unit.chunks[i])
                .map_err(|e| TaskError::failed(FailureClass::Transient, format!("output check: {e}")))
        });
        match outcome {
            Ok(manifest) => {
                let done = self.layout.done(id, idx);
                remove_dir(&done)?;
                fs::create_dir_all(done.parent().expect("done has a parent"))?;
                fs::rename(&incoming, &done)
                    .with_context(|| format!("move {} into done/", incoming.display()))?;
                self.ledger.end_attempt(lease, &done_with(&manifest))?;
                unit.remaining -= 1;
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

    /// Asks the workers to cancel every task of a failed unit still in flight.
    fn cancel_unit_tasks(&mut self, unit: i64) {
        for w in &mut self.workers {
            let Some(session) = &mut w.session else { continue };
            for (task_id, f) in &mut w.in_flight {
                if f.unit == unit && f.cancelled.is_none() {
                    f.cancelled = Some(CancelWhy::UnitFailed);
                    let _ = session.send(&ToWorker::CancelTask {
                        task_id: *task_id,
                        epoch: f.lease.epoch,
                    });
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
        if unit.remaining > 0 || unit.phase == Phase::Packing {
            return Ok(());
        }
        self.ledger.set_unit_state(id, UnitState::Finalizing)?;
        let unit = self.open.get_mut(&id).expect("open");
        unit.phase = Phase::Packing;
        let job = PackJob {
            src: unit.record.path.clone(),
            stamp: unit.record.stamp,
            chunks: unit.chunks.clone(),
            done_dirs: unit.chunks.iter().map(|c| self.layout.done(id, c.idx)).collect(),
            part: self.layout.part(id, unit.publish_to()),
            output_dirs: unit.dst.as_ref().map(|d| {
                (
                    d.parent().expect("output has a folder").to_path_buf(),
                    self.opts.output.clone().expect("output mode"),
                )
            }),
            smaller_only: self.opts.smaller_only,
        };
        spawn_unit_work(
            &self.events_tx,
            move || pack_unit(&job),
            move |result| Event::Packed { unit: id, result },
        );
        Ok(())
    }

    fn on_packed(&mut self, id: i64, result: Result<Packed, String>) -> anyhow::Result<()> {
        let unit = self.open.remove(&id).expect("a packing unit is open");
        let path = unit.record.path.clone();
        let end = match result {
            Err(e) => {
                self.log_error(&path, &e);
                UnitEnd::Failed(e)
            }
            Ok(Packed::NotSmaller) => UnitEnd::Skipped(SkipReason::NotSmaller),
            Ok(Packed::Part { size, xxh3 }) => {
                let part = self.layout.part(id, unit.publish_to());
                match self.publish(&unit, &part, size, xxh3) {
                    Ok(end) => end,
                    Err(e) => {
                        let _ = remove_file(&part);
                        self.log_error(&path, &e);
                        UnitEnd::Failed(e)
                    }
                }
            }
        };
        let committed = matches!(end, UnitEnd::Committed { .. });
        self.settle(id, &path, end)?;
        if committed {
            crash_point(6);
        }
        remove_dir(&self.layout.unit_dir(id))?;
        Ok(())
    }

    /// E6.1 steps 1 and 2: makes the part durable (with the source's permissions, in place) and
    /// records the commit intent, then commits.
    fn publish(&mut self, unit: &OpenUnit, part: &Path, size: u64, xxh3: String) -> Result<UnitEnd, String> {
        let file = File::options()
            .write(true)
            .open(part)
            .map_err(|e| format!("open part: {e}"))?;
        if unit.dst.is_none() {
            let src_meta = unit
                .record
                .path
                .symlink_metadata()
                .map_err(|e| format!("read input metadata: {e}"))?;
            file.set_permissions(src_meta.permissions())
                .map_err(|e| format!("preserve source permissions: {e}"))?;
        }
        file.sync_all()
            .map_err(|e| format!("sync the new archive: {e}"))?;
        crash_point(1);
        let intent = CommitIntent {
            unit_id: unit.record.id,
            part: part.to_path_buf(),
            part_size: size,
            part_xxh3: xxh3,
            src_stamp: unit.record.stamp,
            dst: unit.publish_to().to_path_buf(),
        };
        self.ledger.record_intent(&intent).map_err(|e| e.to_string())?;
        crash_point(2);
        commit(&intent, &unit.record.path, unit.dst.is_none())
    }

    /// E6.3: finishes or undoes a commit that was cut short. Returns the unit's end, or `None`
    /// when the unit must be packed again.
    fn recover_commit(&mut self, intent: &CommitIntent, src: &Path) -> anyhow::Result<Option<UnitEnd>> {
        let in_place = self.opts.output.is_none();
        let matches = |path: &Path| {
            path.symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() == intent.part_size)
                && xdo_zip::hash_file(path).is_ok_and(|(_, h)| h == intent.part_xxh3)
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
        self.settled += 1;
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
                    "{progress} converted {name}: {} → {}",
                    human_bytes(*bytes_before),
                    human_bytes(*bytes_after)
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
            let _ = writeln!(self.out, "{line}");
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
        }
    }
}

fn done_with(manifest: &Manifest) -> AttemptEnd {
    AttemptEnd::Done {
        manifest_json: Some(serde_json::to_string(manifest).expect("Manifest serializes")),
        fingerprint_id: None,
    }
}

/// Test hook for E6.3: `XDO_TEST_CRASH_AFTER_COMMIT_STEP=N` aborts the process right after step N
/// of E6.1, as a power cut would. Only tests set it.
fn crash_point(step: u32) {
    if std::env::var("XDO_TEST_CRASH_AFTER_COMMIT_STEP").is_ok_and(|v| v == step.to_string()) {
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

fn take_in_flight(in_flight: &mut HashMap<i64, InFlight>, task_id: i64, epoch: i64) -> Option<InFlight> {
    // A message about an earlier lease of the task is ignored (E5.2).
    if in_flight.get(&task_id)?.lease.epoch != epoch {
        return None;
    }
    in_flight.remove(&task_id)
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

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The closing summary lines.
pub fn summary_text(s: &Summary) -> String {
    let mut text = String::new();
    let _ = write!(text, "{} archives: {} converted", s.units, s.committed);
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
    if s.already_settled > 0 {
        let _ = write!(text, ", {} finished earlier", s.already_settled);
    }
    text.push('.');
    if s.committed > 0 && s.bytes_before > 0 {
        let _ = write!(
            text,
            "\nConverted archives: {} → {} ({:.1}%).",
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
