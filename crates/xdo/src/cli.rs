//! The `xdo` command line. Commands that exist so far: `run comics-avif` and `runs`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context};
use clap::{ArgGroup, Args, Parser, Subcommand};
use xdo_ledger::{format_utc_ms, Ledger, RunSpec, RunSummary, UnitState};

use crate::comics;
use crate::config::{Config, ConfigError, Slots, WorkerKind};
use crate::guard;
use crate::paths::{is_archive, nested, resolve_target};

/// Exit codes from plan.md E7.1.
pub mod exit {
    pub const OK: u8 = 0;
    pub const FAILED: u8 = 1;
    pub const USAGE: u8 = 2;
    /// Every worker was excluded because its fingerprint differs (E8.4).
    pub const NO_WORKERS: u8 = 3;
    /// Ctrl-C stopped the run; rerunning resumes it.
    pub const INTERRUPTED: u8 = 130;
}

#[derive(Debug, Parser)]
#[command(
    name = "xdo",
    version,
    about = "Distributed, resumable batch runs over several machines"
)]
pub struct Cli {
    /// Config file [default: $XDG_CONFIG_HOME/xdo/xdo.toml, or built-in local-only settings]
    #[arg(long, global = true, env = "XDO_CONFIG", value_name = "FILE")]
    config: Option<PathBuf>,
    /// Ledger database [default: $XDG_STATE_HOME/xdo/xdo.db]
    #[arg(long, global = true, env = "XDO_DB", value_name = "FILE")]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start a run, or resume the unfinished run with the same input, output and options
    Run(RunArgs),
    /// List recorded runs, newest first
    Runs,
    /// Run tasks for a coordinator over stdin and stdout (started by xdo itself)
    #[command(hide = true)]
    Worker(WorkerCmd),
}

#[derive(Debug, Args)]
struct WorkerCmd {
    /// Speak the control protocol on stdin and stdout (the only mode)
    #[arg(long, required = true)]
    stdio: bool,
    /// Tasks to run at once [default: the CPU count]
    #[arg(long)]
    slots: Option<u32>,
    /// Scratch root for task files copied to this host
    #[arg(long, value_name = "DIR")]
    scratch: Option<PathBuf>,
    /// This host's xs-rs, reported in the fingerprint
    #[arg(long, value_name = "PATH")]
    xs_rs: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct RunArgs {
    #[command(subcommand)]
    job: Job,
}

#[derive(Debug, Subcommand)]
enum Job {
    /// Convert the JPEG and PNG pages of CBZ/ZIP archives to AVIF
    ComicsAvif(ComicsAvifArgs),
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("target").required(true).args(["in_place", "output"])))]
struct ComicsAvifArgs {
    /// A .cbz/.zip file, or a directory searched recursively
    input: PathBuf,
    /// Replace each archive at its own path once its replacement verifies (no backup)
    #[arg(long)]
    in_place: bool,
    /// Write converted archives under this directory instead
    #[arg(long, value_name = "DIR")]
    output: Option<PathBuf>,
    /// Keep the original when the replacement is not smaller (requires --in-place)
    // `requires = "in_place"` is not enforced for a boolean flag, but exactly one of --in-place and
    // --output is required, so conflicting with --output means the same thing.
    #[arg(long, conflicts_with = "output")]
    smaller_only: bool,
    /// Abandon the unfinished run with these settings and start a new one
    #[arg(long)]
    fresh: bool,
    /// Pages per task
    #[arg(long, default_value_t = 12, value_parser = clap::value_parser!(u16).range(1..=256))]
    chunk_pages: u16,
    /// Most archives planned and staged at once (fewer are opened when the encoders have enough work)
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(1..=256))]
    open_units: u16,
    /// Pages encoded at once on this machine [default: the local worker's slots]
    #[arg(short = 'j', long, value_parser = clap::value_parser!(u16).range(1..=1024))]
    jobs: Option<u16>,
    /// Use only this worker from the config; repeat for several [default: every worker]
    #[arg(long = "worker", value_name = "NAME")]
    workers: Vec<String>,
    /// Accept a worker whose fingerprint differs from the baseline, by fingerprint ID; repeatable
    #[arg(long, value_name = "ID")]
    accept_mismatch: Vec<String>,
    /// Exclude this worker, without asking, if its fingerprint differs; repeatable
    #[arg(long, value_name = "NAME")]
    exclude_worker: Vec<String>,
    /// Start even though czbtoavif seems to be running
    #[arg(long)]
    ignore_czbtoavif: bool,
    /// Seconds a task may run per page before it is cancelled and retried
    #[arg(long, default_value_t = 120, value_name = "SECS")]
    page_timeout: u64,
    /// Seconds the first Ctrl-C waits for tasks in flight before aborting
    #[arg(long, default_value_t = 120, value_name = "SECS")]
    drain_timeout: u64,
}

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            let code = if e.downcast_ref::<ConfigError>().is_some() {
                exit::USAGE
            } else if e.downcast_ref::<comics::NoWorkers>().is_some() {
                exit::NO_WORKERS
            } else {
                exit::FAILED
            };
            eprintln!("xdo: {e:#}");
            ExitCode::from(code)
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<u8> {
    if let Command::Worker(w) = &cli.command {
        let slots = w
            .slots
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get() as u32));
        return crate::worker::main(crate::worker::WorkerArgs {
            slots: slots.max(1),
            scratch: w.scratch.clone(),
            xs_rs: w.xs_rs.clone(),
        });
    }
    let config = Config::load(cli.config.as_deref())?;
    let db = match cli.db {
        Some(db) => db,
        None => Ledger::default_path()
            .context("cannot find the ledger: set XDG_STATE_HOME or HOME, or pass --db")?,
    };
    match cli.command {
        Command::Run(RunArgs {
            job: Job::ComicsAvif(args),
        }) => comics_avif(&config, &db, args),
        Command::Runs => runs(&db),
        Command::Worker(_) => unreachable!("handled above"),
    }
}

/// The configured workers, or the ones `--worker` names. The local worker's slots are `-j`, its
/// configured count, or the CPU count minus two (at least one); an ssh worker's are its configured
/// count or what it reports.
fn worker_specs(
    config: &Config,
    only: &[String],
    jobs: Option<u16>,
) -> anyhow::Result<Vec<comics::WorkerSpec>> {
    for name in only {
        if !config.workers.iter().any(|w| &w.name == name) {
            let known: Vec<&str> = config.workers.iter().map(|w| w.name.as_str()).collect();
            bail!(
                "no worker named {name:?} in the config (workers: {})",
                known.join(", ")
            );
        }
    }
    let auto = || {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .saturating_sub(2)
            .max(1)
    };
    let specs: Vec<comics::WorkerSpec> = config
        .workers
        .iter()
        .filter(|w| only.is_empty() || only.contains(&w.name))
        .map(|w| {
            let configured = match w.slots {
                Slots::Fixed(n) => Some(n as usize),
                Slots::Auto => None,
            };
            match &w.kind {
                WorkerKind::Local => comics::WorkerSpec {
                    name: w.name.clone(),
                    slots: Some(jobs.map_or_else(|| configured.unwrap_or_else(auto), usize::from)),
                    kind: comics::WorkerSpecKind::Local,
                },
                WorkerKind::Ssh {
                    host,
                    scratch,
                    xs_rs_path,
                } => comics::WorkerSpec {
                    name: w.name.clone(),
                    slots: configured,
                    kind: comics::WorkerSpecKind::Ssh {
                        host: host.clone(),
                        scratch: scratch.as_str().into(),
                        xs_rs: xs_rs_path.as_str().into(),
                    },
                },
            }
        })
        .collect();
    if specs.is_empty() {
        bail!("the config has no workers");
    }
    Ok(specs)
}

fn comics_avif(config: &Config, db: &Path, args: ComicsAvifArgs) -> anyhow::Result<u8> {
    let input = args
        .input
        .canonicalize()
        .with_context(|| format!("open input {}", args.input.display()))?;
    let meta = input
        .metadata()
        .with_context(|| format!("read input {}", input.display()))?;
    if !(meta.is_dir() || (meta.is_file() && is_archive(&input))) {
        bail!(
            "input must be a directory or a .cbz/.zip file: {}",
            input.display()
        );
    }
    let output = args
        .output
        .as_deref()
        .map(|o| resolve_target(o).with_context(|| format!("resolve output {}", o.display())))
        .transpose()?;
    if let Some(out) = &output {
        let input_dir = if meta.is_dir() {
            input.as_path()
        } else {
            input.parent().unwrap_or(&input)
        };
        if meta.is_dir() && nested(input_dir, out) {
            bail!("input and output directories must be separate (neither may contain the other)");
        }
        if !meta.is_dir()
            && out
                .join(input.file_name().unwrap_or_default())
                .with_extension("cbz")
                == input
        {
            bail!("the output would replace the input: {}", input.display());
        }
    }
    let opts = comics::Options {
        input: input.clone(),
        output: output.clone(),
        smaller_only: args.smaller_only,
        chunk_pages: args.chunk_pages.into(),
        open_units: args.open_units.into(),
        workers: worker_specs(config, &args.workers, args.jobs)?,
        xs_rs: config.coordinator.xs_rs_path.resolve_local(),
        state_dir: db.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf),
        accept_mismatch: args.accept_mismatch.clone(),
        exclude_workers: args.exclude_worker.clone(),
        ignore_czbtoavif: args.ignore_czbtoavif,
        page_timeout: std::time::Duration::from_secs(args.page_timeout.max(1)),
        drain_timeout: std::time::Duration::from_secs(args.drain_timeout),
    };
    // Before the lock, so that a Ctrl-C from the moment the lock exists is a drain, not a kill.
    let signals =
        signal_hook::iterator::Signals::new([signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM])
            .context("install signal handlers")?;
    let _lock = guard::lock(opts.root())?;
    if !args.ignore_czbtoavif {
        let pids = guard::czbtoavif_processes(opts.root());
        if !pids.is_empty() {
            bail!(
                "czbtoavif is working on {} (pid {}); wait for it to finish, or pass --ignore-czbtoavif",
                opts.root().display(),
                pids.iter().map(u32::to_string).collect::<Vec<_>>().join(", ")
            );
        }
    }
    let spec = RunSpec {
        job: comics::JOB.into(),
        input,
        output,
        options: serde_json::json!({ "smaller_only": args.smaller_only }),
    };
    let mut ledger = Ledger::open(db)?;
    let opened = ledger.open_run(&spec, args.fresh)?;
    if let Some(old) = &opened.abandoned {
        eprintln!("Abandoned run {old}. Its committed archives stay as they are.");
    }
    if opened.resumed {
        eprintln!(
            "Resuming run {} (started {}).",
            opened.run.id,
            format_utc_ms(opened.run.created_at_ms)
        );
    } else {
        eprintln!("Started run {}.", opened.run.id);
    }
    let summary = comics::run(&mut ledger, &opened.run, &opts, signals, std::io::stderr())?;
    eprintln!("{}", comics::summary_text(&summary));
    if summary.interrupted {
        eprintln!("Interrupted. Rerun the same command to resume.");
        return Ok(exit::INTERRUPTED);
    }
    if summary.failed > 0 {
        eprintln!(
            "Errors are in {}. Rerun the same command to retry the failed archives.",
            opts.root()
                .join(guard::XDO_DIR)
                .join("runs")
                .join(&opened.run.id)
                .join("errors.log")
                .display()
        );
        return Ok(exit::FAILED);
    }
    Ok(exit::OK)
}

fn runs(db: &Path) -> anyhow::Result<u8> {
    if !db.exists() {
        println!("No runs recorded ({} does not exist yet).", db.display());
        return Ok(exit::OK);
    }
    let ledger = Ledger::open_read_only(db)?;
    let summaries = ledger.list_runs()?;
    if summaries.is_empty() {
        println!("No runs recorded in {}.", db.display());
        return Ok(exit::OK);
    }
    let mut out = std::io::stdout().lock();
    write_runs_table(&mut out, &summaries)?;
    Ok(exit::OK)
}

fn units_cell(s: &RunSummary) -> String {
    let settled = s.count(UnitState::Committed) + s.count(UnitState::Skipped) + s.count(UnitState::Failed);
    let failed = s.count(UnitState::Failed);
    let mut cell = format!("{settled}/{}", s.total_units());
    if failed > 0 {
        cell.push_str(&format!(" ({failed} failed)"));
    }
    cell
}

fn write_runs_table(out: &mut impl Write, summaries: &[RunSummary]) -> std::io::Result<()> {
    let header = ["RUN", "STATE", "JOB", "UNITS", "CREATED", "INPUT", "OUTPUT"].map(String::from);
    let rows: Vec<[String; 7]> = summaries
        .iter()
        .map(|s| {
            [
                s.run.id.clone(),
                s.run.state.to_string(),
                s.run.job.clone(),
                units_cell(s),
                format_utc_ms(s.run.created_at_ms),
                s.run.input.display().to_string(),
                s.run
                    .output
                    .as_ref()
                    .map_or_else(|| "(in place)".to_string(), |o| o.display().to_string()),
            ]
        })
        .collect();
    let mut widths = header.clone().map(|h| h.chars().count());
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    for row in std::iter::once(&header).chain(&rows) {
        let mut line = String::new();
        for (i, (cell, w)) in row.iter().zip(widths).enumerate() {
            if i + 1 == row.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<w$}  "));
            }
        }
        writeln!(out, "{}", line.trim_end())?;
    }
    Ok(())
}
