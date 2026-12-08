//! The worker side of `comics-avif` (plan.md E2.4): encode one chunk of pages exactly as
//! `czbtoavif` does, check each result, and write the chunk's `manifest.json` last.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use xdis_zip::ChunkSpec;

use crate::process::{self, ToolError};
use crate::{CancelToken, FailureClass, TaskError};

/// The encoder settings, unchanged from czbtoavif. Changing them changes every output byte.
pub const AVIFENC_ARGS: [&str; 14] = [
    "--codec", "aom", "--qcolor", "85", "--qalpha", "100", "--yuv", "444", "--depth", "10", "--speed", "6",
    "--jobs", "1",
];

/// System sRGB profiles, in czbtoavif's order, then the macOS one.
const SRGB_PROFILES: &[&str] = &[
    "/usr/share/ghostscript/iccprofiles/srgb.icc",
    "/usr/share/color/icc/colord/sRGB.icc",
    "/usr/share/color/icc/sRGB.icc",
    "/usr/share/color/icc/sRGB.icm",
    "/usr/share/color/icc/ghostscript/srgb.icc",
    "/System/Library/ColorSync/Profiles/sRGB Profile.icc",
];

pub const TASK_FILE: &str = "task.json";
pub const MANIFEST_FILE: &str = "manifest.json";

/// The programs a chunk needs. `XDIS_TOOL_AVIFENC`, `XDIS_TOOL_AVIFDEC` and `XDIS_TOOL_MAGICK`
/// override the names looked up on `PATH` (tests use them to substitute fakes).
#[derive(Debug, Clone)]
pub struct Tools {
    pub avifenc: OsString,
    pub avifdec: OsString,
    pub magick: OsString,
}

impl Tools {
    pub fn from_env() -> Self {
        let tool = |var: &str, default: &str| std::env::var_os(var).unwrap_or_else(|| default.into());
        Tools {
            avifenc: tool("XDIS_TOOL_AVIFENC", "avifenc"),
            avifdec: tool("XDIS_TOOL_AVIFDEC", "avifdec"),
            magick: tool("XDIS_TOOL_MAGICK", "magick"),
        }
    }
}

/// The sRGB profile for the gray ICC fallback: `XDIS_SRGB_ICC`, or its alias `CZBTOAVIF_SRGB_ICC`,
/// or the first system profile that exists.
pub fn srgb_profile() -> Result<PathBuf, String> {
    for var in ["XDIS_SRGB_ICC", "CZBTOAVIF_SRGB_ICC"] {
        if let Some(p) = std::env::var_os(var) {
            let p = PathBuf::from(p);
            return if p.is_file() {
                Ok(p)
            } else {
                Err(format!("{var} is not a file: {}", p.display()))
            };
        }
    }
    SRGB_PROFILES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .ok_or_else(|| "no system sRGB ICC profile found; set XDIS_SRGB_ICC".into())
}

/// What `manifest.json` records about one encoded page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestPage {
    pub n: u32,
    /// The file in the task's output directory: `<n>.avif`.
    pub file: String,
    pub size: u64,
    /// xxh3-128, 32 lowercase hex digits.
    pub xxh3: String,
}

/// A finished chunk. The worker writes it last, so its presence means every page is in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub idx: u32,
    pub pages: Vec<ManifestPage>,
}

fn tool_error(e: ToolError) -> TaskError {
    match e {
        ToolError::Cancelled => TaskError::Cancelled,
        ToolError::Spawn { ref source, .. }
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            TaskError::failed(FailureClass::Capability, e.to_string())
        }
        ToolError::Spawn { .. } => TaskError::failed(FailureClass::Transient, e.to_string()),
        ToolError::Failed(m) => TaskError::failed(FailureClass::Deterministic, m),
    }
}

fn avifenc(tools: &Tools, image: &Path, avif: &Path, cancel: &CancelToken) -> Result<(), TaskError> {
    let mut cmd = Command::new(&tools.avifenc);
    cmd.args(AVIFENC_ARGS).arg(image).arg(avif);
    process::run(&mut cmd, cancel).map(drop).map_err(tool_error)
}

/// Encodes `image` to `avif`. avifenc refuses to put a grayscale ICC profile in a color image; then
/// the page is converted to a lossless truecolor sRGB PNG with ImageMagick (keeping any alpha) and
/// that is encoded instead, as czbtoavif does.
pub fn encode_page(tools: &Tools, image: &Path, avif: &Path, cancel: &CancelToken) -> Result<(), TaskError> {
    let original = match avifenc(tools, image, avif, cancel) {
        Ok(()) => return Ok(()),
        Err(TaskError::Failed { message, .. })
            if message.contains("gray ICC profile") && message.contains("incompatible") =>
        {
            message
        }
        Err(e) => return Err(e),
    };
    let converted = avif.with_extension("srgb.png");
    let retry = || -> Result<(), TaskError> {
        let profile = srgb_profile().map_err(|e| TaskError::failed(FailureClass::Capability, e))?;
        let mut cmd = Command::new(&tools.magick);
        cmd.args(["-limit", "thread", "1"])
            .arg(image)
            .arg("-profile")
            .arg(profile)
            .args(["-define", "png:color-type=6"])
            .arg(&converted);
        process::run(&mut cmd, cancel).map_err(tool_error)?;
        avifenc(tools, &converted, avif, cancel)
    };
    let result = retry();
    let _ = fs::remove_file(&converted);
    result.map_err(|e| match e {
        TaskError::Failed { class, message } => TaskError::Failed {
            class,
            message: format!("{original}\nGrayscale-to-sRGB retry failed: {message}"),
        },
        cancelled => cancelled,
    })
}

/// The calibration set (plan.md E8.1): tiny images built into the binary, which every worker
/// encodes so that differences in output bytes show before any archive is converted. They cover a
/// color JPEG, an RGBA PNG, and a grayscale JPEG with a gray ICC profile, which takes the
/// ImageMagick fallback. The gray profile is a minimal gamma-2.2 profile written for xdis. The
/// tiny images agree across some encoder versions that real pages do not, so a 256×256 synthetic
/// texture (`calibration/texture.py`) is encoded too: it tells aom 3.15.2 from 3.15.3.
pub const CALIBRATION: [(&str, &[u8]); 4] = [
    ("color.jpg", include_bytes!("../calibration/color.jpg")),
    ("rgba.png", include_bytes!("../calibration/rgba.png")),
    ("gray-icc.jpg", include_bytes!("../calibration/gray-icc.jpg")),
    (
        "texture-rgba.png",
        include_bytes!("../calibration/texture-rgba.png"),
    ),
];

/// Encodes the calibration set in `dir` (created, then removed) exactly as pages are encoded, and
/// returns each image's output hash (xxh3-128), or `error: <first line>` if it failed.
pub fn calibrate(tools: &Tools, dir: &Path, cancel: &CancelToken) -> Vec<(String, String)> {
    let mut results = Vec::new();
    let _ = fs::create_dir_all(dir);
    for (name, bytes) in CALIBRATION {
        let image = dir.join(name);
        let avif = dir.join(format!("{name}.avif"));
        let result = fs::write(&image, bytes)
            .map_err(|e| format!("write {}: {e}", image.display()))
            .and_then(|()| match encode_page(tools, &image, &avif, cancel) {
                Ok(()) => xdis_zip::hash_file(&avif)
                    .map(|(_, h)| h)
                    .map_err(|e| e.to_string()),
                Err(TaskError::Cancelled) => Err("cancelled".into()),
                Err(TaskError::Failed { message, .. }) => Err(message),
            });
        results.push((
            name.to_string(),
            result.unwrap_or_else(|e| format!("error: {}", e.lines().next().unwrap_or(""))),
        ));
    }
    let _ = fs::remove_dir_all(dir);
    results
}

/// True if `avifdec --info` output reports `name: value`, matched as czbtoavif matches it: the key
/// trimmed of `*` and compared without case, and only the first word of the value.
fn reports(info: &str, name: &str, value: &str) -> bool {
    info.lines().any(|line| {
        line.split_once(':').is_some_and(|(a, b)| {
            a.trim().trim_start_matches('*').trim().eq_ignore_ascii_case(name)
                && b.split_whitespace()
                    .next()
                    .is_some_and(|x| x.eq_ignore_ascii_case(value))
        })
    })
}

/// Confirms with avifdec that `avif` decodes as 10-bit YUV444.
pub fn check_avif(tools: &Tools, avif: &Path, cancel: &CancelToken) -> Result<(), TaskError> {
    let mut cmd = Command::new(&tools.avifdec);
    cmd.args(["--jobs", "1", "--info"]).arg(avif);
    let info = process::run(&mut cmd, cancel).map_err(tool_error)?.combined();
    if !reports(&info, "Bit Depth", "10") || !reports(&info, "Format", "YUV444") {
        return Err(TaskError::failed(
            FailureClass::Deterministic,
            format!("AVIF decoder did not confirm 10-bit YUV444\n{info}"),
        ));
    }
    Ok(())
}

fn transient(context: impl std::fmt::Display) -> impl FnOnce(io::Error) -> TaskError {
    move |e| TaskError::failed(FailureClass::Transient, format!("{context}: {e}"))
}

pub fn read_task(input_dir: &Path) -> Result<ChunkSpec, TaskError> {
    let path = input_dir.join(TASK_FILE);
    let bytes = fs::read(&path).map_err(transient(format!("read {}", path.display())))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| TaskError::failed(FailureClass::Transient, format!("parse {}: {e}", path.display())))
}

/// Runs one chunk: reads `input_dir/task.json` and `input_dir/pages/`, writes `<n>.avif` for each
/// page into `output_dir` (which must exist), then `manifest.json`. Every page is attempted, so
/// the error lists each failed page by number (counted from 1) and member name. A missing tool
/// stops the chunk at once. `progress` is called with (pages done, pages in the chunk).
pub fn execute_chunk(
    tools: &Tools,
    input_dir: &Path,
    output_dir: &Path,
    cancel: &CancelToken,
    mut progress: impl FnMut(usize, usize),
) -> Result<Manifest, TaskError> {
    let spec = read_task(input_dir)?;
    let total = spec.pages.len();
    let mut pages = Vec::with_capacity(total);
    let mut failures = Vec::new();
    let mut class = FailureClass::Deterministic;
    for (done, page) in spec.pages.iter().enumerate() {
        let image = input_dir.join("pages").join(page.input_file_name());
        let avif = output_dir.join(page.output_file_name());
        let encoded = encode_page(tools, &image, &avif, cancel)
            .and_then(|()| check_avif(tools, &avif, cancel))
            .and_then(|()| xdis_zip::hash_file(&avif).map_err(transient(format!("hash {}", avif.display()))));
        match encoded {
            Ok((size, xxh3)) => pages.push(ManifestPage {
                n: page.n,
                file: page.output_file_name(),
                size,
                xxh3,
            }),
            Err(TaskError::Cancelled) => return Err(TaskError::Cancelled),
            Err(TaskError::Failed { class: c, message }) => {
                let line = format!("Page {} {}: {message}", page.n + 1, page.name);
                if c == FailureClass::Capability {
                    return Err(TaskError::failed(c, line));
                }
                if c == FailureClass::Transient {
                    class = FailureClass::Transient;
                }
                failures.push(line);
            }
        }
        progress(done + 1, total);
    }
    if !failures.is_empty() {
        return Err(TaskError::failed(class, failures.join("\n")));
    }
    let manifest = Manifest { idx: spec.idx, pages };
    let tmp = output_dir.join(format!("{MANIFEST_FILE}.tmp"));
    let json = serde_json::to_vec_pretty(&manifest).expect("Manifest serializes");
    fs::write(&tmp, json).map_err(transient(format!("write {}", tmp.display())))?;
    fs::rename(&tmp, output_dir.join(MANIFEST_FILE)).map_err(transient("publish manifest.json"))?;
    Ok(manifest)
}

/// The coordinator's check of a returned chunk: `manifest.json` covers exactly the planned pages,
/// in order, and every file has its recorded size and hash.
pub fn check_output(output_dir: &Path, spec: &ChunkSpec) -> Result<Manifest, String> {
    let path = output_dir.join(MANIFEST_FILE);
    let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let manifest: Manifest =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if manifest.idx != spec.idx
        || manifest.pages.len() != spec.pages.len()
        || manifest
            .pages
            .iter()
            .zip(&spec.pages)
            .any(|(m, p)| m.n != p.n || m.file != p.output_file_name())
    {
        return Err(format!("{} does not match task {}", path.display(), spec.idx));
    }
    for page in &manifest.pages {
        let file = output_dir.join(&page.file);
        let (size, xxh3) = xdis_zip::hash_file(&file).map_err(|e| format!("hash {}: {e}", file.display()))?;
        if size != page.size || xxh3 != page.xxh3 {
            return Err(format!("{} does not match its manifest", file.display()));
        }
    }
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avifdec_info_matching_follows_czbtoavif() {
        let info = " * Bit Depth      : 10\n * Format         : YUV444\n";
        assert!(reports(info, "Bit Depth", "10"));
        assert!(reports(info, "format", "yuv444"));
        assert!(!reports(info, "Bit Depth", "8"));
        assert!(!reports(
            " * Format : YUV420 (YUV444 requested)",
            "Format",
            "YUV444"
        ));
    }
}
