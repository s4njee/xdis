//! What a run does to each file: `comics-avif` (E2), or an `exec` command from a job file (E9.1).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use serde::Deserialize;

/// The job of a run.
#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    /// Convert the pages of CBZ/ZIP archives to AVIF, in chunks.
    Comics,
    /// One command per matching file.
    Exec(Arc<ExecJob>),
    /// `xd`: one command per path fd found (E13).
    Xd(Arc<crate::xd::XdJob>),
}

impl Job {
    /// The job name in the ledger and in `run_task`.
    pub fn name(&self) -> &'static str {
        match self {
            Job::Comics => crate::comics::JOB,
            Job::Exec(_) => xdis_jobs::exec::JOB,
            Job::Xd(_) => "xd",
        }
    }

    /// The job name workers run tasks under.
    pub fn task_job(&self) -> &'static str {
        match self {
            Job::Comics => crate::comics::JOB,
            Job::Exec(_) | Job::Xd(_) => xdis_jobs::exec::JOB,
        }
    }

    /// Arguments for `xdis worker`, so its fingerprint covers this job's tools.
    pub fn worker_args(&self) -> Vec<String> {
        match self {
            Job::Comics => Vec::new(),
            Job::Exec(e) => {
                let mut args = vec!["--job".to_string(), xdis_jobs::exec::JOB.into()];
                for t in &e.tools {
                    args.push("--tool".into());
                    args.push(t.clone());
                }
                args
            }
            // The command's program, when it is one (E13.8).
            Job::Xd(x) => {
                let mut args = vec!["--job".to_string(), xdis_jobs::exec::JOB.into()];
                if let Some(program) = x
                    .template
                    .first()
                    .and_then(|p| p.to_str())
                    .filter(|p| !p.contains('{'))
                {
                    args.push("--tool".into());
                    args.push(program.into());
                }
                args
            }
        }
    }

    /// True if discovery takes `name` (a file name).
    pub fn matches(&self, name: &std::ffi::OsStr) -> bool {
        match self {
            Job::Comics => crate::paths::is_archive(Path::new(name)),
            Job::Exec(e) => {
                let name = name.to_string_lossy().to_lowercase();
                e.matches.iter().any(|g| glob_match(g, &name))
            }
            Job::Xd(_) => false,
        }
    }
}

/// A command job file (E9.1).
#[derive(Debug, Clone, PartialEq)]
pub struct ExecJob {
    /// Lowercase file-name globs (`*` and `?`).
    pub matches: Vec<String>,
    /// The output's extension; `None` keeps the input's.
    pub output_extension: Option<String>,
    /// The command; `{input}` and `{output}` are whole elements.
    pub command: Vec<String>,
    pub verify: Option<Vec<String>>,
    pub tools: Vec<String>,
    /// A task's deadline per GB of input (at least a minute).
    pub timeout_per_gb: Duration,
    /// xxh3-128 of the job file, part of the run identity.
    pub hash: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobFile {
    kind: String,
    #[serde(rename = "match")]
    matches: Vec<String>,
    output_extension: Option<String>,
    command: Vec<String>,
    verify: Option<Vec<String>>,
    #[serde(default)]
    tools: Vec<String>,
    timeout_per_gb: Option<String>,
}

impl ExecJob {
    pub fn load(path: &Path) -> anyhow::Result<ExecJob> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("job file {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<ExecJob> {
        let f: JobFile = toml::from_str(text)?;
        if f.kind != "command" {
            bail!("kind must be \"command\", not {:?}", f.kind);
        }
        if f.matches.is_empty() {
            bail!("match needs at least one glob");
        }
        if f.command.is_empty() {
            bail!("command is empty");
        }
        if !f.command.iter().any(|a| a == "{output}") {
            bail!("command must have an {{output}} argument");
        }
        for a in f.command.iter().chain(f.verify.iter().flatten()) {
            if a != "{input}" && a != "{output}" && (a.contains("{input}") || a.contains("{output}")) {
                bail!("{a:?}: placeholders must be whole arguments");
            }
        }
        if let Some(ext) = &f.output_extension {
            if ext.is_empty() || ext.contains('/') || ext.starts_with('.') {
                bail!("output_extension must be like \"mkv\", not {ext:?}");
            }
        }
        let timeout_per_gb = match &f.timeout_per_gb {
            None => Duration::from_secs(2 * 3600),
            Some(t) => parse_duration(t)?,
        };
        Ok(ExecJob {
            matches: f.matches.iter().map(|g| g.to_lowercase()).collect(),
            output_extension: f.output_extension,
            command: f.command,
            verify: f.verify,
            tools: f.tools,
            timeout_per_gb,
            hash: format!("{:032x}", xxhash_rust::xxh3::xxh3_128(text.as_bytes())),
        })
    }

    /// The deadline for an input of `size` bytes.
    pub fn timeout(&self, size: u64) -> Duration {
        self.timeout_per_gb
            .mul_f64(size as f64 / 1e9)
            .max(Duration::from_secs(60))
    }
}

/// `90s`, `30m`, `2h`.
fn parse_duration(text: &str) -> anyhow::Result<Duration> {
    let text = text.trim();
    let (n, unit) = text.split_at(
        text.find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(text.len()),
    );
    let n: f64 = n.parse().with_context(|| format!("bad duration {text:?}"))?;
    let secs = match unit {
        "s" | "" => n,
        "m" => n * 60.0,
        "h" => n * 3600.0,
        _ => bail!("bad duration {text:?}: use s, m or h"),
    };
    Ok(Duration::from_secs_f64(secs))
}

/// Matches `name` against `glob`, where `*` is any run of characters and `?` one character.
pub fn glob_match(glob: &str, name: &str) -> bool {
    let (g, n): (Vec<char>, Vec<char>) = (glob.chars().collect(), name.chars().collect());
    let (mut gi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if gi < g.len() && (g[gi] == '?' || g[gi] == n[ni]) {
            gi += 1;
            ni += 1;
        } else if gi < g.len() && g[gi] == '*' {
            star = Some((gi, ni));
            gi += 1;
        } else if let Some((sg, sn)) = star {
            gi = sg + 1;
            ni = sn + 1;
            star = Some((sg, sn + 1));
        } else {
            return false;
        }
    }
    g[gi..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOB: &str = r#"
kind = "command"
match = ["*.MKV", "*.mp4"]
output_extension = "mkv"
command = ["ffmpeg", "-hide_banner", "-nostdin", "-i", "{input}", "-c:v", "libsvtav1", "{output}"]
verify = ["ffprobe", "-v", "error", "{output}"]
tools = ["ffmpeg", "ffprobe"]
timeout_per_gb = "2h"
"#;

    #[test]
    fn the_example_job_file_parses() {
        let j = ExecJob::parse(JOB).unwrap();
        assert_eq!(j.matches, ["*.mkv", "*.mp4"]);
        assert_eq!(j.output_extension.as_deref(), Some("mkv"));
        assert_eq!(j.tools, ["ffmpeg", "ffprobe"]);
        assert_eq!(j.timeout(500_000_000), Duration::from_secs(3600));
        assert_eq!(j.timeout(1), Duration::from_secs(60));
        let job = Job::Exec(Arc::new(j));
        assert!(job.matches("Film.MKV".as_ref()));
        assert!(!job.matches("film.mkv.part".as_ref()));
        assert_eq!(
            job.worker_args(),
            ["--job", "exec", "--tool", "ffmpeg", "--tool", "ffprobe"]
        );
    }

    #[test]
    fn bad_job_files_are_refused() {
        for (bad, why) in [
            (JOB.replace("\"command\"\n", "\"other\"\n"), "kind"),
            (
                JOB.replace("\"{output}\"]\nverify", "\"out\"]\nverify"),
                "{output}",
            ),
            (JOB.replace("\"{input}\"", "\"x{input}\""), "whole"),
            (JOB.replace("\"2h\"", "\"2 weeks\""), "duration"),
            (format!("{JOB}\nextra = 1\n"), "unknown field"),
        ] {
            let e = format!("{:#}", ExecJob::parse(&bad).unwrap_err());
            assert!(e.contains(why), "{why}: {e}");
        }
    }

    #[test]
    fn globs() {
        assert!(glob_match("*.mkv", "a.b.mkv"));
        assert!(glob_match("ep??.*", "ep01.mp4"));
        assert!(!glob_match("ep??.*", "ep1.mp4"));
        assert!(glob_match("*", ""));
        assert!(!glob_match("*.mkv", "mkv"));
        assert!(glob_match("*a*b*", "xxaYYbzz"));
    }
}
