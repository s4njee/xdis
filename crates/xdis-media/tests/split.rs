//! End to end with real ffmpeg (backlog-ffmpeg.md F2.4), ignored by default because it encodes:
//! `cargo test -p xdis-media --test split -- --ignored`.
//!
//! Two 20-second 320x180 clips, one with closed GOPs and one with open GOPs, are probed, planned
//! as scene chunks whose cuts fall between keyframes, cut into segments (checked by packet count),
//! and each chunk is decoded from its segments with its trim: it must give exactly its frames.

use std::path::Path;
use std::process::Command;

use xdis_media::{layout, probe, segment, split, ProbeOptions, Requested, SplitSettings};

fn make_clip(path: &Path, x264_params: &str) {
    let status = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=320x180:rate=24000/1001:duration=20")
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-bf", "2", "-x264-params", x264_params])
        .arg(path)
        .status()
        .expect("ffmpeg runs");
    assert!(status.success());
}

/// Frames that come out of decoding a chunk's segments through its trim, one `framecrc` line
/// each.
fn decoded_frames(dir: &Path, list: &str, filter: Option<String>) -> u64 {
    let list_path = dir.join("chunk.ffconcat");
    std::fs::write(&list_path, list).unwrap();
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-v", "error", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list_path)
        .args(["-map", "0:v:0", "-fps_mode", "passthrough"]);
    if let Some(f) = filter {
        cmd.args(["-vf", &f]);
    }
    let out = cmd.args(["-f", "framecrc", "-"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .count() as u64
}

fn round_trip(x264_params: &str, expect_open: bool) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.mkv");
    make_clip(&src, x264_params);
    let p = probe::probe(&src, &ProbeOptions::default()).unwrap();
    let v = p.video.as_ref().unwrap();
    assert_eq!(v.frames, 480, "{}", p.summary());
    assert_eq!(v.open_keyframes() > 0, expect_open, "{}", p.summary());

    // Scene cuts between keyframes, so every chunk but the first is padded and trimmed.
    let scenes = [101u64, 203, 317];
    let mut settings = SplitSettings::with_target(Requested::Scenes, 5.0);
    settings.min_s = 2.0;
    let plan = split::choose(&p, &settings, Some(&scenes));
    let l = layout::layout(v, &plan.chunks).unwrap();
    let segs = dir.path().join("segs");
    segment::split(Path::new("ffmpeg"), Path::new("ffprobe"), &src, v.index, &l, &segs).unwrap();
    for c in &l.chunks {
        let n = decoded_frames(&segs, &l.concat_list(c), c.trim_filter());
        assert_eq!(n, c.frames, "chunk {c:?}");
    }
}

#[test]
#[ignore = "encodes test clips with ffmpeg"]
fn closed_gop_clip_splits_into_exact_chunks() {
    round_trip("keyint=48:min-keyint=48:scenecut=0", false);
}

#[test]
#[ignore = "encodes test clips with ffmpeg"]
fn open_gop_clip_splits_into_exact_chunks() {
    round_trip("keyint=48:min-keyint=12:open-gop=1:scenecut=40", true);
}
