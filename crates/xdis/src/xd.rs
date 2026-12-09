//! `xd` (plan.md E13): `fd … -x command -jN`, with the commands spread over xdis's workers.
//!
//! fd still finds the files, here. xd expands the command for each one exactly as fd would, and
//! runs it on a worker: on this machine in the real directory, or on an ssh worker in a mirror
//! of the file's path, whose new and changed files come back.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;

use anyhow::{bail, Context};
use xdis_ledger::{Ledger, RunSpec, RunState, UnitState};

use crate::cli::exit;
use crate::comics::{self, WorkerSpec, WorkerSpecKind};
use crate::config::Config;
use crate::guard;
use crate::job::Job;

const HELP: &str = "\
xd: fd -x, with the commands spread over xdis's workers (plan.md E13)

Usage: xd [fd options and arguments] -x COMMAND... [;] [-j N] [--xd-…]

Everything but -x/--exec, -j/--threads and the --xd- options goes to fd, which finds the files on
this machine. Each command runs on a worker: here in the current directory, as fd would run it,
or on an ssh worker in a mirror of the file's path. Files a remote command creates or changes
under that mirror come back; writes anywhere else (absolute paths, /tmp, the network) do not.

  -j, --threads N         commands at once, over all workers [default: all workers' slots]
  --xd-hosts A=N,B=M      use these workers, with this many commands each
  --xd-local-only         run plain fd
  --xd-fresh              do not resume an interrupted run
  --xd-env VAR            pass VAR from here to remote commands (repeatable)
  --xd-apply-deletes      delete a file here when its remote command deleted it (if unchanged)
  --xd-dry-run            print each command and where it may run, and run nothing
";

/// The command line, split into fd's part and xd's.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct XdArgs {
    /// For fd, in order.
    pub fd_args: Vec<OsString>,
    /// The `-x` command.
    pub exec: Option<Vec<OsString>>,
    /// `-X` was given: fd runs everything (E13.7).
    pub batch: bool,
    pub threads: Option<usize>,
    pub hosts: Option<Vec<(String, usize)>>,
    pub local_only: bool,
    pub fresh: bool,
    pub env: Vec<String>,
    pub dry_run: bool,
    pub apply_deletes: bool,
    pub help: bool,
}

fn value(
    args: &mut impl Iterator<Item = OsString>,
    inline: Option<&str>,
    name: &str,
) -> Result<String, String> {
    match inline {
        Some(v) => Ok(v.to_string()),
        None => args
            .next()
            .and_then(|v| v.into_string().ok())
            .ok_or_else(|| format!("{name} needs a value")),
    }
}

fn parse_hosts(text: &str) -> Result<Vec<(String, usize)>, String> {
    text.split(',')
        .map(|part| {
            let (name, n) = part
                .split_once('=')
                .ok_or_else(|| format!("--xd-hosts: {part:?} is not NAME=N"))?;
            let n: usize = n
                .parse()
                .map_err(|_| format!("--xd-hosts: {n:?} is not a number"))?;
            Ok((name.to_string(), n))
        })
        .collect()
}

/// Splits xd's command line (E13.1).
pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<XdArgs, String> {
    let mut out = XdArgs::default();
    let mut args = args.into_iter();
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        if positional_only {
            out.fd_args.push(arg);
            continue;
        }
        let Some(text) = arg.to_str() else {
            out.fd_args.push(arg);
            continue;
        };
        let (flag, inline) = match text.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (text, None),
        };
        match flag {
            "--" => {
                positional_only = true;
                out.fd_args.push(arg);
            }
            "-x" | "--exec" => {
                let mut command = Vec::new();
                for a in args.by_ref() {
                    if a == ";" {
                        break;
                    }
                    command.push(a);
                }
                if command.is_empty() {
                    return Err("-x needs a command".into());
                }
                out.exec = Some(command);
            }
            "-X" | "--exec-batch" => {
                out.batch = true;
                out.fd_args.push(arg);
            }
            "-j" | "--threads" => {
                let v = value(&mut args, inline, flag)?;
                out.threads = Some(v.parse().map_err(|_| format!("{flag}: {v:?} is not a number"))?);
            }
            _ if text.starts_with("-j")
                && text[2..].chars().all(|c| c.is_ascii_digit())
                && text.len() > 2 =>
            {
                out.threads = Some(text[2..].parse().expect("digits"));
            }
            "--xd-hosts" => out.hosts = Some(parse_hosts(&value(&mut args, inline, flag)?)?),
            "--xd-local-only" => out.local_only = true,
            "--xd-fresh" => out.fresh = true,
            "--xd-env" => out.env.push(value(&mut args, inline, flag)?),
            "--xd-dry-run" => out.dry_run = true,
            "--xd-apply-deletes" => out.apply_deletes = true,
            "--xd-help" => out.help = true,
            _ if flag.starts_with("--xd-") => {
                return Err(format!("unknown option {flag} (see xd --xd-help)"))
            }
            _ => out.fd_args.push(arg),
        }
    }
    if out.threads == Some(0) {
        return Err("-j needs at least 1".into());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Placeholders, exactly as fd 10 expands them (E13.2)

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Text(Vec<u8>),
    Path,
    Basename,
    Parent,
    NoExt,
    BasenameNoExt,
}

fn tokens(arg: &[u8]) -> Vec<Token> {
    const PLACEHOLDERS: [(&[u8], Token); 5] = [
        (b"{}", Token::Path),
        (b"{/}", Token::Basename),
        (b"{//}", Token::Parent),
        (b"{.}", Token::NoExt),
        (b"{/.}", Token::BasenameNoExt),
    ];
    let mut out = Vec::new();
    let mut text = Vec::new();
    let mut i = 0;
    while i < arg.len() {
        let rest = &arg[i..];
        if rest.starts_with(b"{{") || rest.starts_with(b"}}") {
            text.push(rest[0]);
            i += 2;
            continue;
        }
        if let Some((p, t)) = PLACEHOLDERS.iter().find(|(p, _)| rest.starts_with(p)) {
            if !text.is_empty() {
                out.push(Token::Text(std::mem::take(&mut text)));
            }
            out.push(t.clone());
            i += p.len();
            continue;
        }
        text.push(rest[0]);
        i += 1;
    }
    if !text.is_empty() {
        out.push(Token::Text(text));
    }
    out
}

fn basename(path: &Path) -> &OsStr {
    path.file_name().unwrap_or(path.as_os_str())
}

fn dirname(path: &Path) -> OsString {
    path.parent()
        .map(|p| {
            if p.as_os_str().is_empty() {
                OsString::from(".")
            } else {
                p.as_os_str().to_owned()
            }
        })
        .unwrap_or_else(|| path.as_os_str().to_owned())
}

fn remove_extension(path: &Path) -> OsString {
    let stem = path.file_stem().unwrap_or(path.as_os_str());
    let joined = PathBuf::from(dirname(path)).join(stem);
    joined.strip_prefix(".").unwrap_or(&joined).as_os_str().to_owned()
}

/// The command for `path`. With no placeholder anywhere, the path is appended.
pub fn expand(template: &[OsString], path: &OsStr) -> Vec<OsString> {
    let p = Path::new(path);
    let parsed: Vec<Vec<Token>> = template.iter().map(|a| tokens(a.as_bytes())).collect();
    let any = parsed.iter().flatten().any(|t| !matches!(t, Token::Text(_)));
    let mut argv: Vec<OsString> = parsed
        .iter()
        .map(|toks| {
            let mut arg = Vec::new();
            for t in toks {
                match t {
                    Token::Text(b) => arg.extend_from_slice(b),
                    Token::Path => arg.extend_from_slice(path.as_bytes()),
                    Token::Basename => arg.extend_from_slice(basename(p).as_bytes()),
                    Token::Parent => arg.extend_from_slice(dirname(p).as_bytes()),
                    Token::NoExt => arg.extend_from_slice(remove_extension(p).as_bytes()),
                    Token::BasenameNoExt => {
                        arg.extend_from_slice(remove_extension(Path::new(basename(p))).as_bytes())
                    }
                }
            }
            OsString::from_vec(arg)
        })
        .collect();
    if !any {
        argv.push(path.to_owned());
    }
    argv
}

/// Where a file fd printed lives in a remote task's mirror: relative to the mirror's root, which
/// is the command's working directory (E13.4).
pub fn mirror_path(printed: &OsStr) -> PathBuf {
    let p = Path::new(printed);
    p.strip_prefix("/").unwrap_or(p).to_path_buf()
}

// ---------------------------------------------------------------------------------------------
// The run

/// What a run of `xd` does: the job behind its tasks (E13).
#[derive(Debug, Clone, PartialEq)]
pub struct XdJob {
    /// Where fd ran: relative paths are relative to it.
    pub cwd: PathBuf,
    /// The `-x` command, unexpanded.
    pub template: Vec<OsString>,
    /// The paths fd printed, keyed by their absolute form.
    pub printed: HashMap<PathBuf, OsString>,
    /// Variables for remote commands, with their values here.
    pub env: Vec<(String, String)>,
    pub apply_deletes: bool,
}

impl XdJob {
    pub fn absolute(&self, printed: &OsStr) -> PathBuf {
        self.cwd.join(printed)
    }
}

fn fd_program(config: &Config) -> PathBuf {
    config
        .coordinator
        .fd_path
        .as_ref()
        .map_or_else(|| PathBuf::from("fd"), |p| p.resolve_local())
}

/// Runs `fd --print0 --color never ARGS`; its stderr passes through.
fn find(fd: &Path, args: &[OsString]) -> anyhow::Result<(Vec<OsString>, i32)> {
    let out = Command::new(fd)
        .args(["--print0", "--color", "never"])
        .args(args)
        .stderr(std::process::Stdio::inherit())
        .output()
        .with_context(|| format!("run {}", fd.display()))?;
    let paths = out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| OsString::from_vec(p.to_vec()))
        .collect();
    Ok((paths, out.status.code().unwrap_or(1)))
}

/// Gives each worker its share of `-j N` (E13.6): the local worker first, the rest in proportion
/// to the others' slots.
fn split(
    specs: &mut Vec<WorkerSpec>,
    threads: Option<usize>,
    hosts: Option<&[(String, usize)]>,
) -> anyhow::Result<()> {
    if let Some(hosts) = hosts {
        for (name, _) in hosts {
            if !specs.iter().any(|s| &s.name == name) {
                bail!("--xd-hosts: no worker named {name:?}");
            }
        }
        specs.retain(|s| hosts.iter().any(|(n, k)| *n == s.name && *k > 0));
        for s in specs.iter_mut() {
            s.slots = hosts.iter().find(|(n, _)| *n == s.name).map(|(_, k)| *k);
        }
        return Ok(());
    }
    let Some(mut left) = threads else {
        return Ok(());
    };
    let local = specs.iter().position(|s| s.kind == WorkerSpecKind::Local);
    if let Some(i) = local {
        let n = specs[i].slots.unwrap_or(1).min(left);
        specs[i].slots = Some(n);
        left -= n;
    }
    let remote: Vec<usize> = (0..specs.len()).filter(|i| Some(*i) != local).collect();
    let weights: Vec<usize> = remote
        .iter()
        .map(|i| specs[*i].slots.unwrap_or(1).max(1))
        .collect();
    let total: usize = weights.iter().sum();
    let mut given = 0;
    for (k, i) in remote.iter().enumerate() {
        let share = if k + 1 == remote.len() {
            left - given
        } else {
            left * weights[k] / total.max(1)
        };
        given += share;
        specs[*i].slots = Some(share);
    }
    specs.retain(|s| s.slots != Some(0));
    Ok(())
}

fn shell_words(argv: &[OsString]) -> String {
    argv.iter()
        .map(|a| {
            let s = a.to_string_lossy();
            if !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b))
            {
                s.into_owned()
            } else {
                crate::remote::sh_quote(&s)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn main() -> ExitCode {
    crate::legacy_env();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let xa = match parse_args(args) {
        Ok(xa) => xa,
        Err(e) => {
            eprintln!("xd: {e}");
            return ExitCode::from(exit::USAGE);
        }
    };
    match run(xa) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("xd: {e:#}");
            ExitCode::from(exit::FAILED)
        }
    }
}

fn run(xa: XdArgs) -> anyhow::Result<u8> {
    if xa.help {
        print!("{HELP}");
        return Ok(exit::OK);
    }
    let config = Config::load(std::env::var_os("XDIS_CONFIG").as_deref().map(Path::new))?;
    // Before fd or any worker starts, so that everything xd runs here inherits it.
    if let Some(n) = config.coordinator.cores {
        crate::cpus::limit_to_cores(n as usize)?;
    }
    let fd = fd_program(&config);
    let Some(template) = xa.exec.clone().filter(|_| !xa.batch && !xa.local_only) else {
        // Plain fd: no -x, -X (E13.7), or --xd-local-only.
        let mut cmd = Command::new(&fd);
        cmd.args(&xa.fd_args);
        if let Some(x) = &xa.exec {
            cmd.arg("-x").args(x).arg(";");
        }
        if let Some(j) = xa.threads {
            cmd.arg("-j").arg(j.to_string());
        }
        let e = cmd.exec();
        bail!("run {}: {e}", fd.display());
    };
    let (paths, fd_status) = find(&fd, &xa.fd_args)?;
    if fd_status == 2 {
        return Ok(2);
    }
    let cwd = std::env::current_dir().context("find the current directory")?;
    let own = [cwd.join(guard::XDIS_DIR), cwd.join(guard::LEGACY_DIR)];
    let paths: Vec<OsString> = paths
        .into_iter()
        .filter(|p| !own.iter().any(|o| cwd.join(p).starts_with(o)))
        .collect();
    if xa.dry_run {
        let mut stdout = std::io::stdout().lock();
        for p in &paths {
            let local_only = !cwd.join(p).symlink_metadata().is_ok_and(|m| m.is_file());
            let host = if local_only { "local" } else { "any worker" };
            writeln!(stdout, "{host}\t{}", shell_words(&expand(&template, p)))?;
        }
        eprintln!("xd: remote commands see a mirror of each file's path; only files they create or change there come back.");
        return Ok(exit::OK);
    }
    let mut env = Vec::new();
    for var in &xa.env {
        match std::env::var(var) {
            Ok(v) => env.push((var.clone(), v)),
            Err(_) => bail!("--xd-env {var}: it is not set here"),
        }
    }
    let job = XdJob {
        printed: paths.iter().map(|p| (cwd.join(p), p.clone())).collect(),
        cwd: cwd.clone(),
        template: template.clone(),
        env,
        apply_deletes: xa.apply_deletes,
    };
    let db = std::env::var_os("XDIS_DB")
        .map(PathBuf::from)
        .or_else(Ledger::default_path)
        .context("cannot find the ledger: set XDG_STATE_HOME or HOME, or XDIS_DB")?;
    let mut workers = crate::cli::worker_specs(&config, &[], None)?;
    split(&mut workers, xa.threads, xa.hosts.as_deref())?;
    let opts = comics::Options {
        job: Job::Xd(Arc::new(job)),
        input: cwd.clone(),
        output: None,
        smaller_only: false,
        chunk_pages: 1,
        open_units: 64,
        workers,
        xs_rs: config.coordinator.xs_rs_path.resolve_local(),
        state_dir: db.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf),
        staging: config
            .coordinator
            .staging
            .as_ref()
            .map(crate::config::HostPath::resolve_local),
        accept_mismatch: Vec::new(),
        exclude_workers: Vec::new(),
        ignore_czbtoavif: true,
        page_timeout: std::time::Duration::from_secs(120),
        drain_timeout: std::time::Duration::from_secs(120),
        retry_failures: false,
        verbose: false,
    };
    let signals = comics::interrupt_signals()?;
    let _lock = guard::lock(&cwd)?;
    let lossy = |v: &[OsString]| {
        v.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    };
    let spec = RunSpec {
        job: "xd".into(),
        input: cwd,
        output: None,
        options: serde_json::json!({ "fd": lossy(&xa.fd_args), "exec": lossy(&template) }),
    };
    if let Some(parent) = db.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut ledger = Ledger::open(&db)?;
    let opened = ledger.open_run(&spec, xa.fresh)?;
    if opened.resumed {
        let done = ledger
            .units(&opened.run.id)?
            .iter()
            .filter(|u| u.state == UnitState::Committed)
            .count();
        eprintln!("resuming: {done} of {} done", paths.len());
    }
    let summary = comics::run(&mut ledger, &opened.run, &opts, signals, std::io::stderr())?;
    if summary.interrupted {
        return Ok(exit::INTERRUPTED);
    }
    // Like fd, the next xd runs everything again, failures included (E13.8).
    ledger.set_run_state(&opened.run.id, RunState::Completed)?;
    Ok(if summary.failed > 0 || fd_status != 0 {
        exit::FAILED
    } else {
        exit::OK
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn arguments_are_split_between_fd_and_xd() {
        let a = parse_args(os(&[
            "-e",
            "mkv",
            "-x",
            "ffmpeg",
            "-i",
            "{}",
            "{.}.av1.mkv",
            ";",
            "-H",
            "-j4",
            "--xd-env",
            "PATH",
            "--xd-hosts=local=2,far=3",
        ]))
        .unwrap();
        assert_eq!(a.fd_args, os(&["-e", "mkv", "-H"]));
        assert_eq!(a.exec, Some(os(&["ffmpeg", "-i", "{}", "{.}.av1.mkv"])));
        assert_eq!(a.threads, Some(4));
        assert_eq!(a.env, ["PATH"]);
        assert_eq!(a.hosts, Some(vec![("local".into(), 2), ("far".into(), 3)]));
        let b = parse_args(os(&["--threads", "8", "-x", "echo", "--", "-x"])).unwrap();
        assert_eq!(b.exec, Some(os(&["echo", "--", "-x"])));
        assert_eq!(b.threads, Some(8));
        assert!(parse_args(os(&["--xd-nope"])).is_err());
        assert!(parse_args(os(&["-x"])).is_err());
        let c = parse_args(os(&["--", "-x", "pattern"])).unwrap();
        assert_eq!(c.fd_args, os(&["--", "-x", "pattern"]));
        assert_eq!(c.exec, None);
        assert!(parse_args(os(&["-X", "rm"])).unwrap().batch);
    }

    #[test]
    fn placeholders_expand_like_fd() {
        let t = os(&["cmd", "{}", "{/}", "{//}", "{.}", "{/.}", "x{}y", "{{}}", "{"]);
        let e = |p: &str| {
            expand(&t, OsStr::new(p))
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            e("./sub/b.tar.gz"),
            [
                "cmd",
                "./sub/b.tar.gz",
                "b.tar.gz",
                "./sub",
                "sub/b.tar",
                "b.tar",
                "x./sub/b.tar.gzy",
                "{}",
                "{"
            ]
        );
        assert_eq!(e("./a.txt")[1..6], ["./a.txt", "a.txt", ".", "a", "a"]);
        assert_eq!(e("./.hid")[3..6], [".", ".hid", ".hid"]);
        assert_eq!(e("sub/b.tar.gz")[3..5], ["sub", "sub/b.tar"]);
        assert_eq!(e("/abs/x.y")[3..5], ["/abs", "/abs/x"]);
        assert_eq!(
            expand(&os(&["echo", "hi"]), OsStr::new("./a")),
            os(&["echo", "hi", "./a"])
        );
    }

    #[test]
    fn mirror_paths_are_relative() {
        assert_eq!(mirror_path(OsStr::new("./sub/a")), PathBuf::from("./sub/a"));
        assert_eq!(mirror_path(OsStr::new("/abs/a")), PathBuf::from("abs/a"));
    }

    #[test]
    fn threads_are_split_local_first() {
        let spec = |name: &str, slots, local| WorkerSpec {
            name: name.into(),
            slots: Some(slots),
            kind: if local {
                WorkerSpecKind::Local
            } else {
                WorkerSpecKind::Ssh {
                    host: "h".into(),
                    scratch: "s".into(),
                    xs_rs: "x".into(),
                }
            },
        };
        let all = vec![
            spec("local", 6, true),
            spec("far", 20, false),
            spec("mac", 10, false),
        ];
        let mut w = all.clone();
        split(&mut w, Some(4), None).unwrap();
        assert_eq!(
            w.iter().map(|s| (s.name.as_str(), s.slots)).collect::<Vec<_>>(),
            [("local", Some(4))]
        );
        let mut w = all.clone();
        split(&mut w, Some(15), None).unwrap();
        assert_eq!(
            w.iter().map(|s| s.slots.unwrap()).collect::<Vec<_>>(),
            [6, 6, 3],
            "{w:?}"
        );
        let mut w = all.clone();
        split(&mut w, None, Some(&[("far".into(), 2)])).unwrap();
        assert_eq!(
            w.iter().map(|s| (s.name.as_str(), s.slots)).collect::<Vec<_>>(),
            [("far", Some(2))]
        );
        assert!(split(&mut all.clone(), None, Some(&[("nope".into(), 1)])).is_err());
    }
}
