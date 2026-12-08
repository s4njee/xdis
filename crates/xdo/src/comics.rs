//! The `comics-avif` run on this machine alone (plan.md §6 step 2): discovery and classification
//! (E2.1), planning and extraction (E2.2, E2.3), encoding in a pool of threads (E2.4), packing and
//! verification (E2.5), and publication (E2.6).
//!
//! One thread owns the ledger and makes every decision. Encoding runs in `slots` threads; planning
//! and packing run in one short-lived thread per unit. All of them report back over one channel.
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
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use xdo_jobs::comics::{check_output, execute_chunk, Manifest, Tools};
use xdo_jobs::{CancelToken, FailureClass, TaskError};
use xdo_ledger::{
    AttemptEnd, ErrorClass, FileStamp, Lease, Ledger, NewTask, NewUnit, RunRecord, RunState, SkipReason,
    TaskState, UnitEnd, UnitRecord, UnitState, Verdict,
};
use xdo_zip::{ChunkSpec, Classification, ExpectedPage};

use crate::guard::{self, XDO_DIR};
use crate::paths::is_archive;

pub const JOB: &str = "comics-avif";
const WORKER: &str = "local";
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
    pub slots: usize,
    pub ignore_czbtoavif: bool,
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

struct EncodeJob {
    unit: i64,
    idx: u32,
    lease: Lease,
    input: PathBuf,
    output: PathBuf,
    cancel: CancelToken,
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
    Part { size: u64 },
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
    Ok(Packed::Part { size })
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
    Encoded {
        unit: i64,
        idx: u32,
        lease: Lease,
        result: Result<(), TaskError>,
    },
    Packed {
        unit: i64,
        result: Result<Packed, String>,
    },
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

fn encoder_pool(
    slots: usize,
    tools: Tools,
    events: &Sender<Event>,
) -> (Sender<EncodeJob>, Vec<thread::JoinHandle<()>>) {
    let (tx, rx) = mpsc::channel::<EncodeJob>();
    let rx = Arc::new(Mutex::new(rx));
    let handles = (0..slots)
        .map(|_| {
            let rx = Arc::clone(&rx);
            let events = events.clone();
            let tools = tools.clone();
            thread::spawn(move || loop {
                let job = match rx.lock().expect("encoder queue").recv() {
                    Ok(job) => job,
                    Err(_) => return,
                };
                let result = panic::catch_unwind(AssertUnwindSafe(|| {
                    execute_chunk(&tools, &job.input, &job.output, &job.cancel, |_, _| {}).map(drop)
                }))
                .unwrap_or_else(|p| Err(TaskError::failed(FailureClass::Transient, panic_message(&p))));
                let _ = events.send(Event::Encoded {
                    unit: job.unit,
                    idx: job.idx,
                    lease: job.lease,
                    result,
                });
            })
        })
        .collect();
    (tx, handles)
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
    cancel: CancelToken,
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

struct Driver<'a, W: Write> {
    ledger: &'a mut Ledger,
    opts: &'a Options,
    layout: Layout,
    out: W,
    events_tx: Sender<Event>,
    events: Receiver<Event>,
    encode_tx: Option<Sender<EncodeJob>>,
    pending: VecDeque<(UnitRecord, Option<PathBuf>)>,
    open: HashMap<i64, OpenUnit>,
    ready: BTreeSet<Ready>,
    /// Tasks waiting out a retry backoff.
    delayed: Vec<(Instant, Ready)>,
    busy: usize,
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
    let mut driver = Driver {
        ledger,
        opts,
        layout,
        out,
        events_tx,
        events,
        encode_tx: None,
        pending: VecDeque::new(),
        open: HashMap::new(),
        ready: BTreeSet::new(),
        delayed: Vec::new(),
        busy: 0,
        summary: Summary::default(),
        settled: 0,
    };
    driver.reconcile(&discovered.candidates)?;
    let (encode_tx, workers) = encoder_pool(opts.slots, Tools::from_env(), &driver.events_tx);
    driver.encode_tx = Some(encode_tx);
    let result = driver.main_loop();
    if result.is_err() {
        for unit in driver.open.values() {
            unit.cancel.cancel();
        }
    }
    driver.encode_tx = None;
    for w in workers {
        let _ = w.join();
    }
    result?;
    let summary = driver.summary.clone();
    if summary.failed == 0 {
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
            if state == UnitState::Committing {
                // Until E6's commit intents: the part's presence says whether the rename happened.
                let publish_to = dst.clone().unwrap_or_else(|| unit.path.clone());
                let part = self.layout.part(unit.id, &publish_to);
                if part.exists() {
                    remove_file(&part)?;
                    state = UnitState::Encoding;
                } else {
                    let after = current_stamp(&publish_to).map_or(0, |s| s.size);
                    let end = UnitEnd::Committed {
                        bytes_before: unit.stamp.size,
                        bytes_after: after,
                    };
                    self.ledger.settle_unit(unit.id, &end)?;
                    remove_dir(&self.layout.unit_dir(unit.id))?;
                    self.summary.already_settled += 1;
                    continue;
                }
            }
            match state {
                UnitState::Committed | UnitState::Skipped => {
                    self.summary.already_settled += 1;
                    continue;
                }
                UnitState::Finalizing => {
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

    fn main_loop(&mut self) -> anyhow::Result<()> {
        loop {
            self.fill_window()?;
            self.dispatch()?;
            if self.open.is_empty() && self.pending.is_empty() {
                return Ok(());
            }
            let timeout = self
                .delayed
                .iter()
                .map(|(at, _)| at.saturating_duration_since(Instant::now()))
                .min()
                .unwrap_or(Duration::from_secs(60))
                .max(Duration::from_millis(1));
            match self.events.recv_timeout(timeout) {
                Ok(event) => self.handle(event)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => unreachable!("the driver holds a sender"),
            }
        }
    }

    /// Opens units while the encoders could use more work (about two tasks per slot) and fewer
    /// than `open_units` are open, settling cached and empty ones on the way. A unit still being
    /// planned counts as [`PLANNING_ESTIMATE`] tasks.
    fn fill_window(&mut self) -> anyhow::Result<()> {
        loop {
            let planning = self.open.values().filter(|u| u.phase == Phase::Planning).count();
            let queued = self.ready.len() + self.delayed.len() + self.busy + planning * PLANNING_ESTIMATE;
            if self.open.len() >= self.opts.open_units || queued >= 2 * self.opts.slots {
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
            match task.state {
                TaskState::Done => {}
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
        while self.busy < self.opts.slots {
            let Some(next) = self.ready.pop_first() else {
                return Ok(());
            };
            let Some(unit) = self.open.get(&next.unit) else {
                continue;
            };
            if unit.failed.is_some() {
                continue;
            }
            let i = next.idx as usize;
            let task_id = unit.task_ids[i];
            let done_dir = self.layout.done(next.unit, next.idx);
            // A chunk finished before a crash, but not recorded, is adopted (E1.3).
            if done_dir.is_dir() {
                if let Ok(manifest) = check_output(&done_dir, &unit.chunks[i]) {
                    if let Some(lease) =
                        self.ledger
                            .begin_attempt(task_id, WORKER, None, TaskState::Verifying)?
                    {
                        self.ledger.end_attempt(lease, &done_with(&manifest))?;
                    }
                    self.open.get_mut(&next.unit).expect("open").remaining -= 1;
                    self.after_task(next.unit)?;
                    continue;
                }
                remove_dir(&done_dir)?;
            }
            let incoming = self.layout.incoming(next.unit, next.idx);
            remove_dir(&incoming)?;
            fs::create_dir_all(&incoming).with_context(|| format!("create {}", incoming.display()))?;
            let Some(lease) = self
                .ledger
                .begin_attempt(task_id, WORKER, None, TaskState::Running)?
            else {
                bail!("task {task_id} could not be leased");
            };
            let job = EncodeJob {
                unit: next.unit,
                idx: next.idx,
                lease,
                input: self.layout.task_input(next.unit, next.idx),
                output: incoming,
                cancel: unit.cancel.clone(),
            };
            self.open.get_mut(&next.unit).expect("open").in_flight += 1;
            self.busy += 1;
            self.encode_tx
                .as_ref()
                .expect("pool running")
                .send(job)
                .expect("encoder pool alive");
        }
        Ok(())
    }

    fn handle(&mut self, event: Event) -> anyhow::Result<()> {
        match event {
            Event::Planned { unit, result } => self.on_planned(unit, result),
            Event::Encoded {
                unit,
                idx,
                lease,
                result,
            } => {
                self.busy -= 1;
                self.on_encoded(unit, idx, lease, result)
            }
            Event::Packed { unit, result } => self.on_packed(unit, result),
        }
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

    fn on_encoded(
        &mut self,
        id: i64,
        idx: u32,
        lease: Lease,
        result: Result<(), TaskError>,
    ) -> anyhow::Result<()> {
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
                    unit.cancel.cancel();
                    unit.failed.get_or_insert(message.clone());
                    let path = unit.record.path.clone();
                    self.ready.retain(|r| r.unit != id);
                    self.delayed.retain(|(_, r)| r.unit != id);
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
            Ok(Packed::Part { size }) => {
                let part = self.layout.part(id, unit.publish_to());
                match self.publish(&unit, &part, size) {
                    Ok(end) => end,
                    Err(e) => {
                        let _ = remove_file(&part);
                        self.log_error(&path, &e);
                        UnitEnd::Failed(e)
                    }
                }
            }
        };
        remove_dir(&self.layout.unit_dir(id))?;
        self.settle(id, &path, end)
    }

    /// E2.6: replaces the source, or links the part to its output path without overwriting.
    fn publish(&mut self, unit: &OpenUnit, part: &Path, size: u64) -> Result<UnitEnd, String> {
        let src = &unit.record.path;
        let before = unit.record.stamp.size;
        let committed = UnitEnd::Committed {
            bytes_before: before,
            bytes_after: size,
        };
        let ledger_err = |e: xdo_ledger::Error| e.to_string();
        match &unit.dst {
            None => {
                let src_meta = src
                    .symlink_metadata()
                    .map_err(|e| format!("read input metadata: {e}"))?;
                let file = File::options()
                    .write(true)
                    .open(part)
                    .map_err(|e| format!("open part: {e}"))?;
                file.set_permissions(src_meta.permissions())
                    .map_err(|e| format!("preserve source permissions: {e}"))?;
                file.sync_all()
                    .map_err(|e| format!("sync replacement archive: {e}"))?;
                if current_stamp(src) != Some(unit.record.stamp) {
                    return Err(
                        "source archive changed while it was being processed. Original retained.".into(),
                    );
                }
                self.ledger
                    .set_unit_state(unit.record.id, UnitState::Committing)
                    .map_err(ledger_err)?;
                fs::rename(part, src)
                    .map_err(|e| format!("atomically replace source (original retained): {e}"))?;
                let folder = src.parent().unwrap_or(Path::new("/"));
                sync_dir(folder)
                    .map_err(|e| format!("replacement was published, but directory sync failed: {e}"))?;
                Ok(committed)
            }
            Some(dst) => {
                if current_stamp(src) != Some(unit.record.stamp) {
                    return Err("source archive changed while it was being processed".into());
                }
                self.ledger
                    .set_unit_state(unit.record.id, UnitState::Committing)
                    .map_err(ledger_err)?;
                match fs::hard_link(part, dst) {
                    Ok(()) => {
                        let _ = remove_file(part);
                        let folder = dst.parent().unwrap_or(Path::new("/"));
                        sync_dir(folder).map_err(|e| format!("output was published, but directory sync failed: {e}"))?;
                        Ok(committed)
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        let _ = remove_file(part);
                        Ok(UnitEnd::Skipped(SkipReason::Exists))
                    }
                    Err(e) => Err(format!(
                        "publish without overwriting any file (the output folder must support hard links): {e}"
                    )),
                }
            }
        }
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
            cancel: CancelToken::new(),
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
