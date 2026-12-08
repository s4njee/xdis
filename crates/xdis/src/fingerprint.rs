//! Worker fingerprints (plan.md E8.1, E8.2): everything about a worker that could change the
//! bytes it produces, and how two fingerprints differ.
//!
//! A fingerprint is a flat map of named fields, sent as `{"id": …, "fields": {…}}`. The ID is the
//! first 16 hex digits of the xxh3-128 of the fields' canonical JSON (keys sorted). The fields:
//!
//! - `proto`, `xdis.version`, `xdis.git`: the control protocol, and the xdis build.
//! - `os`, `kernel`, `cpu`: the host.
//! - `tool.<name>` (the resolved path, or `missing`) and `tool.<name>.version` (the `--version`
//!   output; for avifenc this includes the codec versions) for avifenc, avifdec and magick.
//! - `profile`: the sRGB profile's path and xxh3, or why there is none.
//! - `xs-rs`: the first line of `xs-rs --version`, when the worker was told where its xs-rs is.
//! - `calibration.<image>`: the xxh3 of each calibration image's output (E8.1), or the error.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use serde_json::{json, Value};
use xdis_jobs::comics::{calibrate, srgb_profile, Tools};
use xdis_jobs::process;
use xdis_jobs::CancelToken;
use xdis_proto::PROTOCOL_VERSION;

/// The value of `tool.<name>` for a tool that cannot be found.
pub const MISSING: &str = "missing";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub id: String,
    pub fields: BTreeMap<String, String>,
}

impl Fingerprint {
    pub fn new(fields: BTreeMap<String, String>) -> Fingerprint {
        let canonical = serde_json::to_string(&fields).expect("a string map serializes");
        let hash = xxhash_rust::xxh3::xxh3_128(canonical.as_bytes());
        Fingerprint {
            id: format!("{hash:032x}")[..16].to_string(),
            fields,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({ "id": self.id, "fields": self.fields })
    }

    /// Reads a fingerprint sent by a worker or stored in the ledger. The ID is recomputed, so a
    /// worker cannot claim another fingerprint's ID.
    pub fn from_json(value: &Value) -> Option<Fingerprint> {
        let fields: BTreeMap<String, String> = serde_json::from_value(value.get("fields")?.clone()).ok()?;
        Some(Fingerprint::new(fields))
    }

    pub fn from_str_json(text: &str) -> Option<Fingerprint> {
        Fingerprint::from_json(&serde_json::from_str(text).ok()?)
    }

    /// The calibration fields: equal for two workers that produce the same bytes.
    pub fn calibration(&self) -> BTreeMap<&str, &str> {
        self.fields
            .iter()
            .filter(|(k, _)| k.starts_with("calibration."))
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    pub fn same_output(&self, other: &Fingerprint) -> bool {
        self.calibration() == other.calibration()
    }
}

/// How much a difference matters (E8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Logged only.
    Info,
    /// The operator must accept it.
    Confirm,
    /// The worker cannot be used.
    Blocking,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    pub field: String,
    pub baseline: Option<String>,
    pub worker: Option<String>,
    pub severity: Severity,
}

fn severity(field: &str, worker: Option<&str>) -> Severity {
    match field {
        "proto" => Severity::Blocking,
        // Every tool a job needs; magick is only the gray-ICC fallback's.
        f if f.starts_with("tool.")
            && !f.ends_with(".version")
            && f != "tool.magick"
            && worker.is_none_or(|w| w == MISSING) =>
        {
            Severity::Blocking
        }
        "os" | "kernel" | "cpu" => Severity::Info,
        _ => Severity::Confirm,
    }
}

/// Every field in which `worker` differs from `baseline`, most serious first.
pub fn compare(baseline: &Fingerprint, worker: &Fingerprint) -> Vec<Difference> {
    let mut fields: Vec<&String> = baseline.fields.keys().chain(worker.fields.keys()).collect();
    fields.sort();
    fields.dedup();
    let mut diffs: Vec<Difference> = fields
        .into_iter()
        .filter_map(|f| {
            let (b, w) = (baseline.fields.get(f), worker.fields.get(f));
            (b != w).then(|| Difference {
                field: f.clone(),
                baseline: b.cloned(),
                worker: w.cloned(),
                severity: severity(f, w.map(String::as_str)),
            })
        })
        .collect();
    diffs.sort_by(|a, b| b.severity.cmp(&a.severity).then_with(|| a.field.cmp(&b.field)));
    diffs
}

pub fn worst(diffs: &[Difference]) -> Option<Severity> {
    diffs.iter().map(|d| d.severity).max()
}

/// The differences as a table, the baseline and the worker side by side (E8.3).
pub fn table(diffs: &[Difference]) -> String {
    fn cell(v: &Option<String>) -> String {
        let v = v.as_deref().unwrap_or("(none)");
        if v.chars().count() > 48 {
            format!("{}…", v.chars().take(47).collect::<String>())
        } else {
            v.to_string()
        }
    }
    let rows: Vec<[String; 4]> = diffs
        .iter()
        .map(|d| {
            let class = match d.severity {
                Severity::Blocking => "blocking",
                Severity::Confirm => "confirm",
                Severity::Info => "info",
            };
            [d.field.clone(), cell(&d.baseline), cell(&d.worker), class.into()]
        })
        .collect();
    let header = ["FIELD", "BASELINE", "WORKER", ""].map(String::from);
    let mut widths = [0usize; 4];
    for row in std::iter::once(&header).chain(&rows) {
        for (w, c) in widths.iter_mut().zip(row) {
            *w = (*w).max(c.chars().count());
        }
    }
    let mut out = String::new();
    for row in std::iter::once(&header).chain(&rows) {
        let line: Vec<String> = row.iter().zip(widths).map(|(c, w)| format!("{c:<w$}")).collect();
        out.push_str("  ");
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Collecting a fingerprint (worker side)

fn output(program: impl AsRef<OsStr>, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let out = process::run_unchecked(&mut cmd, &CancelToken::new()).ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    (!lines.is_empty()).then(|| lines.join("; "))
}

/// Where `tool` is: itself if it names a path, otherwise the first match on `PATH`.
fn resolve(tool: &OsStr) -> Option<PathBuf> {
    let path = Path::new(tool);
    if tool.as_encoded_bytes().contains(&b'/') {
        return path.is_file().then(|| path.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(tool))
        .find(|p| p.is_file())
}

fn os_name() -> String {
    if let Ok(text) = std::fs::read_to_string("/etc/os-release") {
        if let Some(name) = text.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")) {
            return name.trim_matches('"').to_string();
        }
    }
    match (
        output("sw_vers", &["-productName"]),
        output("sw_vers", &["-productVersion"]),
    ) {
        (Some(n), Some(v)) => format!("{n} {v}"),
        _ => std::env::consts::OS.to_string(),
    }
}

fn cpu_model() -> String {
    if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
        if let Some(model) = text
            .lines()
            .find_map(|l| l.strip_prefix("model name").and_then(|r| r.split_once(':')))
        {
            return model.1.trim().to_string();
        }
    }
    output("sysctl", &["-n", "machdep.cpu.brand_string"]).unwrap_or_else(|| std::env::consts::ARCH.into())
}

fn mtime(path: &Path) -> String {
    path.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or_else(|| "-".into(), |d| d.as_nanos().to_string())
}

/// The shared libraries `tool` loads, from `ldd` (`otool -L` on macOS); none if that fails. A
/// library can change a tool's output with no change to the tool: a rebuilt libavif of the same
/// version encodes some pages differently.
fn libraries(tool: &Path) -> Vec<PathBuf> {
    let text = if cfg!(target_os = "macos") {
        output("otool", &["-L", &tool.to_string_lossy()])
    } else {
        output("ldd", &[&tool.to_string_lossy()])
    };
    text.map(|t| {
        t.split("; ")
            .filter_map(|line| line.split_whitespace().find(|w| w.starts_with('/')))
            .map(|w| PathBuf::from(w.trim_end_matches(':')))
            .filter(|p| p != tool)
            .collect()
    })
    .unwrap_or_default()
}

/// The fingerprint without calibration, plus the modification times of the tools, the libraries
/// they load, and the profile: cheap to compute, and different whenever an upgrade could have
/// changed the output (E8.5).
pub fn cheap_state(profile: &Profile, xs_rs: Option<&Path>) -> String {
    let fields = fields(profile, xs_rs);
    let mut state = serde_json::to_string(&fields).expect("a string map serializes");
    let tools: Vec<OsString> = match profile {
        Profile::Comics(tools) => vec![tools.avifenc.clone(), tools.avifdec.clone(), tools.magick.clone()],
        Profile::Exec { tools } => tools.iter().map(OsString::from).collect(),
    };
    for tool in &tools {
        if let Some(p) = resolve(tool) {
            state.push_str(&mtime(&p));
            for lib in libraries(&p) {
                state.push_str(&format!(";{}={}", lib.display(), mtime(&lib)));
            }
        }
    }
    if matches!(profile, Profile::Comics(_)) {
        if let Ok(p) = srgb_profile() {
            state.push_str(&mtime(&p));
        }
    }
    state
}

/// What a worker's fingerprint covers: the job's tools.
#[derive(Debug, Clone)]
pub enum Profile {
    /// avifenc, avifdec and magick, the sRGB profile, and calibration output (E8.1).
    Comics(Tools),
    /// The tools an `exec` job names: their paths and versions only (E9.1, E13.8).
    Exec { tools: Vec<String> },
}

impl Profile {
    /// The worker's profile for `job`, from `xdis worker --job … --tool …`.
    pub fn for_job(job: &str, tools: &[String]) -> Profile {
        if job == xdis_jobs::exec::JOB {
            Profile::Exec {
                tools: tools.to_vec(),
            }
        } else {
            Profile::Comics(Tools::from_env())
        }
    }
}

/// The first line `<tool> --version` prints, or `<tool> -version` (ffmpeg's spelling), when it
/// succeeds.
fn version_line(path: &Path) -> String {
    for flag in ["--version", "-version"] {
        let mut cmd = Command::new(path);
        cmd.arg(flag);
        let Ok(out) = process::run_unchecked(&mut cmd, &CancelToken::new()) else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
            return line.to_string();
        }
    }
    "unknown".into()
}

fn fields(profile: &Profile, xs_rs: Option<&Path>) -> BTreeMap<String, String> {
    let mut f = BTreeMap::new();
    f.insert("proto".into(), PROTOCOL_VERSION.to_string());
    f.insert("xdis.version".into(), env!("CARGO_PKG_VERSION").into());
    f.insert("xdis.git".into(), env!("XDIS_GIT_REV").into());
    f.insert("os".into(), os_name());
    f.insert(
        "kernel".into(),
        output("uname", &["-sr"]).unwrap_or_else(|| "unknown".into()),
    );
    f.insert("cpu".into(), cpu_model());
    let tools = match profile {
        Profile::Comics(tools) => tools,
        Profile::Exec { tools } => {
            for name in tools {
                match resolve(OsStr::new(name)) {
                    Some(path) => {
                        f.insert(format!("tool.{name}.version"), version_line(&path));
                        f.insert(format!("tool.{name}"), path.display().to_string());
                    }
                    None => {
                        f.insert(format!("tool.{name}"), MISSING.into());
                    }
                }
            }
            xs_rs_field(&mut f, xs_rs);
            return f;
        }
    };
    for (name, tool) in [
        ("avifenc", &tools.avifenc),
        ("avifdec", &tools.avifdec),
        ("magick", &tools.magick),
    ] {
        match resolve(tool) {
            Some(path) => {
                let version = output(&path, &["--version"]).unwrap_or_else(|| "unknown".into());
                let version = if name == "magick" {
                    version.split("; ").next().unwrap_or("").to_string()
                } else {
                    version
                };
                f.insert(format!("tool.{name}"), path.display().to_string());
                f.insert(format!("tool.{name}.version"), version);
            }
            None => {
                f.insert(format!("tool.{name}"), MISSING.into());
            }
        }
    }
    let profile = match srgb_profile() {
        Ok(p) => match xdis_zip::hash_file(&p) {
            Ok((_, h)) => format!("{} {h}", p.display()),
            Err(e) => format!("{}: {e}", p.display()),
        },
        Err(e) => e,
    };
    f.insert("profile".into(), profile);
    xs_rs_field(&mut f, xs_rs);
    f
}

fn xs_rs_field(f: &mut BTreeMap<String, String>, xs_rs: Option<&Path>) {
    if let Some(xs) = xs_rs {
        let version = output(xs, &["--version"])
            .map(|v| v.split("; ").next().unwrap_or("").to_string())
            .unwrap_or_else(|| MISSING.into());
        f.insert("xs-rs".into(), version);
    }
}

/// The full fingerprint, calibration included for comics; `work` is a scratch directory for it.
pub fn collect(profile: &Profile, xs_rs: Option<&Path>, work: &Path) -> Fingerprint {
    let mut f = fields(profile, xs_rs);
    if let Profile::Comics(tools) = profile {
        for (name, hash) in calibrate(tools, work, &CancelToken::new()) {
            f.insert(format!("calibration.{name}"), hash);
        }
    }
    Fingerprint::new(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_libraries_a_tool_loads_are_found() {
        let sh = resolve(OsStr::new("sh")).unwrap();
        let libs = libraries(&sh);
        if cfg!(target_os = "linux") {
            assert!(
                libs.iter().any(|l| l.to_string_lossy().contains("libc.so")),
                "{libs:?}"
            );
        }
        assert!(libs.iter().all(|l| l.is_absolute()), "{libs:?}");
    }

    fn fp(pairs: &[(&str, &str)]) -> Fingerprint {
        Fingerprint::new(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn ids_are_stable_and_recomputed() {
        let a = fp(&[("proto", "1"), ("os", "Arch")]);
        assert_eq!(a.id.len(), 16);
        assert_eq!(a, fp(&[("os", "Arch"), ("proto", "1")]));
        let mut forged = a.to_json();
        forged["id"] = json!("0000000000000000");
        assert_eq!(Fingerprint::from_json(&forged).unwrap().id, a.id);
        assert_ne!(a.id, fp(&[("proto", "1"), ("os", "Debian")]).id);
    }

    #[test]
    fn differences_are_classed_and_sorted() {
        let base = fp(&[
            ("proto", "1"),
            ("os", "CachyOS"),
            ("tool.avifenc", "/usr/bin/avifenc"),
            ("tool.avifenc.version", "1.4.2"),
            ("calibration.color.jpg", "aa"),
        ]);
        let same_bytes = fp(&[
            ("proto", "1"),
            ("os", "Arch Linux"),
            ("tool.avifenc", "/usr/bin/avifenc"),
            ("tool.avifenc.version", "1.4.2"),
            ("calibration.color.jpg", "aa"),
        ]);
        let diffs = compare(&base, &same_bytes);
        assert_eq!(worst(&diffs), Some(Severity::Info));
        assert!(base.same_output(&same_bytes));

        let other = fp(&[
            ("proto", "1"),
            ("os", "Arch Linux"),
            ("tool.avifenc", "/usr/bin/avifenc"),
            ("tool.avifenc.version", "1.3.0"),
            ("calibration.color.jpg", "bb"),
        ]);
        let diffs = compare(&base, &other);
        let fields: Vec<&str> = diffs.iter().map(|d| d.field.as_str()).collect();
        assert_eq!(fields, ["calibration.color.jpg", "tool.avifenc.version", "os"]);
        assert_eq!(worst(&diffs), Some(Severity::Confirm));
        assert!(!base.same_output(&other));
        assert!(table(&diffs).contains("1.4.2"));

        let broken = fp(&[("proto", "2"), ("tool.avifenc", MISSING)]);
        let diffs = compare(&base, &broken);
        assert_eq!(worst(&diffs), Some(Severity::Blocking));
        assert_eq!(
            diffs.iter().filter(|d| d.severity == Severity::Blocking).count(),
            2,
            "{diffs:?}"
        );
    }

    #[test]
    fn collecting_works_with_whatever_tools_exist() {
        let dir = tempfile::tempdir().unwrap();
        let tools = Tools {
            avifenc: "/nonexistent/avifenc".into(),
            avifdec: "/nonexistent/avifdec".into(),
            magick: "/nonexistent/magick".into(),
        };
        let comics = Profile::Comics(tools);
        let f = collect(&comics, None, &dir.path().join("cal"));
        assert_eq!(f.fields["tool.avifenc"], MISSING);
        assert!(f.fields["calibration.color.jpg"].starts_with("error: "));
        assert_eq!(f.fields["xdis.git"], env!("XDIS_GIT_REV"));
        assert!(!cheap_state(&comics, None).is_empty());

        // An exec job's fingerprint covers its tools only, with no calibration.
        let exec = Profile::for_job("exec", &["sh".into(), "no-such-tool-xdis".into()]);
        let f = collect(&exec, None, &dir.path().join("cal"));
        assert!(f.fields["tool.sh"].ends_with("/sh"), "{:?}", f.fields);
        assert_eq!(f.fields["tool.no-such-tool-xdis"], MISSING);
        assert!(!f
            .fields
            .keys()
            .any(|k| k.starts_with("calibration.") || k == "tool.avifenc"));
        let base = Fingerprint::new(
            f.fields
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        if k == "tool.no-such-tool-xdis" {
                            "/bin/x".into()
                        } else {
                            v.clone()
                        },
                    )
                })
                .collect(),
        );
        assert_eq!(worst(&compare(&base, &f)), Some(Severity::Blocking));
    }
}
