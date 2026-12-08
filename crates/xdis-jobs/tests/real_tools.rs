//! Encodes a small chunk with the real avifenc, avifdec and magick. Skipped (with a note) on a
//! machine without them.

use std::path::Path;
use std::process::Command;

use xdis_jobs::comics::{check_output, execute_chunk, Tools, AVIFENC_ARGS};
use xdis_jobs::{CancelToken, FailureClass, TaskError};
use xdis_zip::{ChunkSpec, ImageKind, Page};

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn magick(args: &[&str], out: &Path) {
    let status = Command::new("magick").args(args).arg(out).status().unwrap();
    assert!(status.success());
}

fn page(n: u32, kind: ImageKind, name: &str) -> Page {
    Page {
        n,
        member_index: n as usize,
        name: name.into(),
        crc32: 0,
        size: 0,
        compressed_size: 0,
        kind,
        target: name.into(),
    }
}

#[test]
fn encodes_a_chunk_like_czbtoavif() {
    if !["avifenc", "avifdec", "magick"].into_iter().all(have) {
        eprintln!("skipped: avifenc, avifdec and magick are needed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    std::fs::create_dir_all(input.join("pages")).unwrap();
    std::fs::create_dir(&output).unwrap();
    magick(
        &["-size", "32x48", "gradient:red-blue"],
        &input.join("pages/4.jpg"),
    );
    magick(&["-size", "32x48", "xc:#80ff0080"], &input.join("pages/5.png"));
    let spec = ChunkSpec {
        idx: 2,
        pages: vec![
            page(4, ImageKind::Jpeg, "a.jpg"),
            page(5, ImageKind::Png, "b.png"),
        ],
    };
    std::fs::write(input.join("task.json"), serde_json::to_vec(&spec).unwrap()).unwrap();

    let mut seen = Vec::new();
    let manifest = execute_chunk(
        &Tools::from_env(),
        &input,
        &output,
        &CancelToken::new(),
        |d, t| seen.push((d, t)),
    )
    .unwrap();
    assert_eq!(seen, [(1, 2), (2, 2)]);
    assert_eq!(manifest.idx, 2);
    assert_eq!(
        manifest.pages.iter().map(|p| p.file.as_str()).collect::<Vec<_>>(),
        ["4.avif", "5.avif"]
    );
    assert_eq!(check_output(&output, &spec).unwrap(), manifest);

    // The same bytes as avifenc run by hand with czbtoavif's arguments.
    let by_hand = dir.path().join("by-hand.avif");
    let status = Command::new("avifenc")
        .args(AVIFENC_ARGS)
        .arg(input.join("pages/4.jpg"))
        .arg(&by_hand)
        .output()
        .unwrap();
    assert!(status.status.success());
    assert_eq!(
        std::fs::read(&by_hand).unwrap(),
        std::fs::read(output.join("4.avif")).unwrap()
    );

    // A corrupted page is caught by the coordinator's check.
    std::fs::write(output.join("5.avif"), b"not an avif").unwrap();
    assert!(check_output(&output, &spec).is_err());
}

#[test]
fn a_bad_page_is_reported_by_number_and_name() {
    if !["avifenc", "avifdec"].into_iter().all(have) {
        eprintln!("skipped: avifenc and avifdec are needed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    let output = dir.path().join("out");
    std::fs::create_dir_all(input.join("pages")).unwrap();
    std::fs::create_dir(&output).unwrap();
    std::fs::write(input.join("pages/0.jpg"), b"this is not a jpeg").unwrap();
    let spec = ChunkSpec {
        idx: 0,
        pages: vec![page(0, ImageKind::Jpeg, "ch/001.jpg")],
    };
    std::fs::write(input.join("task.json"), serde_json::to_vec(&spec).unwrap()).unwrap();
    match execute_chunk(
        &Tools::from_env(),
        &input,
        &output,
        &CancelToken::new(),
        |_, _| {},
    ) {
        Err(TaskError::Failed {
            class: FailureClass::Deterministic,
            message,
        }) => {
            assert!(
                message.starts_with("Page 1 ch/001.jpg: avifenc exited"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(!output.join("manifest.json").exists());
}

#[test]
fn a_missing_tool_is_a_capability_failure() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in");
    std::fs::create_dir_all(input.join("pages")).unwrap();
    std::fs::write(input.join("pages/0.jpg"), b"x").unwrap();
    let spec = ChunkSpec {
        idx: 0,
        pages: vec![page(0, ImageKind::Jpeg, "p.jpg")],
    };
    std::fs::write(input.join("task.json"), serde_json::to_vec(&spec).unwrap()).unwrap();
    let tools = Tools {
        avifenc: "/nonexistent/avifenc".into(),
        avifdec: "avifdec".into(),
        magick: "magick".into(),
    };
    let err = execute_chunk(&tools, &input, dir.path(), &CancelToken::new(), |_, _| {}).unwrap_err();
    assert!(
        matches!(
            err,
            TaskError::Failed {
                class: FailureClass::Capability,
                ..
            }
        ),
        "{err:?}"
    );
}

/// E8.1: the calibration set encodes with the real tools, the gray-ICC image through the
/// ImageMagick fallback, the same way every time, in well under 5 s.
#[test]
fn calibration_is_deterministic_and_quick() {
    if !["avifenc", "avifdec", "magick"].into_iter().all(have) {
        eprintln!("skipped: avifenc, avifdec and magick are needed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let tools = Tools::from_env();
    let started = std::time::Instant::now();
    let first = xdis_jobs::comics::calibrate(&tools, &dir.path().join("a"), &CancelToken::new());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let second = xdis_jobs::comics::calibrate(&tools, &dir.path().join("b"), &CancelToken::new());
    assert_eq!(first, second);
    let names: Vec<&str> = first.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["color.jpg", "rgba.png", "gray-icc.jpg", "texture-rgba.png"]
    );
    for (name, hash) in &first {
        assert_eq!(hash.len(), 32, "{name}: {hash}");
    }
    assert!(!dir.path().join("a").exists(), "calibration cleans up");
}
