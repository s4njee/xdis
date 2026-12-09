//! F2.1 and F2.3: how a split plan is cut from the source, and what each chunk's worker gets.
//!
//! The coordinator cuts the video stream once, with a stream copy, into **segments** that start at
//! closed keyframes. A stream copy can cut nowhere else, and only a closed keyframe decodes on
//! its own, without leading pictures that reference the GOP before.
//!
//! A **chunk** is a span of frames `[a, b)` to encode. Its worker gets the segments from the last
//! closed keyframe at or before `a` to the first one at or after `b`, decodes them as one input,
//! and keeps only `[a, b)` with a `trim` filter. A keyframe chunk starts and ends on segment
//! boundaries, so it needs no trim. A scene chunk usually does, and its padding costs a little
//! transport and decode, never extra encode.
//!
//! Segments are cut by packet number (`-segment_frames`, which counts the reference stream's
//! packets in decode order). At a closed keyframe, the packets before it in decode order are
//! exactly the frames shown before it, so a segment's packet count is also its frame count.

use std::ffi::OsString;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::probe::Video;
use crate::split::Chunk;

/// A piece of the source's video stream, between two closed keyframes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub index: u32,
    /// The packet it starts at, in decode order.
    pub start_packet: u64,
    /// The frame it starts at, in presentation order.
    pub start_frame: u64,
    /// Its frames, which equal its packets.
    pub frames: u64,
}

impl Segment {
    pub fn end_frame(&self) -> u64 {
        self.start_frame + self.frames
    }

    /// Its file name in the split directory.
    pub fn file_name(&self) -> String {
        format!("seg{:05}.mkv", self.index)
    }
}

/// What one chunk's worker gets and does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkSource {
    pub index: u32,
    /// The chunk's first frame in the source, and its length: the encoded chunk must have exactly
    /// this many frames.
    pub start_frame: u64,
    pub frames: u64,
    /// The segments to decode, first and last inclusive.
    pub first_segment: u32,
    pub last_segment: u32,
    /// Frames to drop from the start of the decoded segments.
    pub trim_start: u64,
    /// Frames in those segments together.
    pub source_frames: u64,
}

impl ChunkSource {
    /// True if the chunk is its segments exactly, with nothing to trim.
    pub fn is_exact(&self) -> bool {
        self.trim_start == 0 && self.frames == self.source_frames
    }

    /// The filter that keeps the chunk's frames, or `None` when there is nothing to drop. It
    /// counts decoded frames from 0, and restarts timestamps at 0.
    pub fn trim_filter(&self) -> Option<String> {
        (!self.is_exact()).then(|| {
            format!(
                "trim=start_frame={}:end_frame={},setpts=PTS-STARTPTS",
                self.trim_start,
                self.trim_start + self.frames
            )
        })
    }

    pub fn segments(&self) -> std::ops::RangeInclusive<u32> {
        self.first_segment..=self.last_segment
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    pub segments: Vec<Segment>,
    pub chunks: Vec<ChunkSource>,
}

impl Layout {
    /// Frames decoded only to be trimmed, over all chunks.
    pub fn padded_frames(&self) -> u64 {
        self.chunks.iter().map(|c| c.source_frames - c.frames).sum()
    }

    /// The `-segment_frames` list: the packet each segment after the first starts at.
    pub fn segment_frames_arg(&self) -> String {
        self.segments
            .iter()
            .skip(1)
            .map(|s| s.start_packet.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    /// `ffmpeg` arguments that cut the video stream `video_index` of `src` into this layout's
    /// segments in `out_dir`, by stream copy.
    pub fn split_args(&self, src: &Path, video_index: u32, out_dir: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = ["-nostdin", "-hide_banner", "-v", "error", "-y", "-i"]
            .iter()
            .map(OsString::from)
            .collect();
        args.push(src.into());
        for a in ["-map", &format!("0:{video_index}"), "-c", "copy", "-an", "-sn", "-dn"] {
            args.push(a.into());
        }
        if self.segments.len() > 1 {
            for a in [
                "-f",
                "segment",
                "-segment_format",
                "matroska",
                "-segment_start_number",
                "0",
                "-segment_frames",
                &self.segment_frames_arg(),
            ] {
                args.push(a.into());
            }
            args.push(out_dir.join("seg%05d.mkv").into());
        } else {
            args.extend(["-f".into(), "matroska".into()]);
            args.push(out_dir.join(self.segments[0].file_name()).into());
        }
        args
    }

    /// The concat demuxer list that joins a chunk's segments, with paths relative to the list.
    pub fn concat_list(&self, chunk: &ChunkSource) -> String {
        let mut out = String::from("ffconcat version 1.0\n");
        for i in chunk.segments() {
            out.push_str(&format!("file '{}'\n", self.segments[i as usize].file_name()));
        }
        out
    }
}

/// Lays out `chunks` (which must cover every frame of `video`, in order) over segments cut at
/// `video`'s closed keyframes.
pub fn layout(video: &Video, chunks: &[Chunk]) -> Result<Layout, String> {
    let total = video.frames;
    let mut next = 0;
    for c in chunks {
        if c.start_frame != next || c.frames == 0 {
            return Err(format!("the chunks do not cover the frames in order at frame {next}"));
        }
        next += c.frames;
    }
    if next != total {
        return Err(format!("the chunks cover {next} of {total} frames"));
    }

    // Closed keyframes as (frame, packet), and the stream's own start.
    let mut keys: Vec<(u64, u64)> = video.cut_points().map(|k| (k.frame, k.packet)).collect();
    keys.retain(|k| k.0 > 0);
    keys.sort_unstable();
    let before = |f: u64| keys[..keys.partition_point(|k| k.0 <= f)].last().copied().unwrap_or((0, 0));
    let after = |f: u64| keys.get(keys.partition_point(|k| k.0 < f)).copied();

    let mut bounds: Vec<(u64, u64)> = vec![(0, 0)];
    for c in chunks {
        bounds.push(before(c.start_frame));
        let end = c.start_frame + c.frames;
        if end < total {
            if let Some(k) = after(end) {
                bounds.push(k);
            }
        }
    }
    bounds.sort_unstable();
    bounds.dedup();

    let segments: Vec<Segment> = bounds
        .iter()
        .enumerate()
        .map(|(i, &(frame, packet))| Segment {
            index: i as u32,
            start_packet: packet,
            start_frame: frame,
            frames: bounds.get(i + 1).map_or(total, |b| b.0) - frame,
        })
        .collect();
    let seg_at = |f: u64| (segments.partition_point(|s| s.start_frame <= f) - 1) as u32;

    let chunks = chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let first = seg_at(c.start_frame);
            let last = seg_at(c.start_frame + c.frames - 1);
            let start = segments[first as usize].start_frame;
            ChunkSource {
                index: i as u32,
                start_frame: c.start_frame,
                frames: c.frames,
                first_segment: first,
                last_segment: last,
                trim_start: c.start_frame - start,
                source_frames: segments[last as usize].end_frame() - start,
            }
        })
        .collect();
    Ok(Layout { segments, chunks })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{Color, FieldOrder, FrameRate, Hdr, Keyframe, Rational};

    fn video(frames: u64, keys: &[(u64, bool)]) -> Video {
        Video {
            index: 0,
            codec: "h264".into(),
            profile: None,
            pix_fmt: None,
            width: 1920,
            height: 1080,
            field_order: FieldOrder::Progressive,
            time_base: Rational { num: 1, den: 24000 },
            frame_rate: FrameRate::Constant {
                rate: Rational { num: 24000, den: 1001 },
            },
            start_pts: 0,
            frames,
            decoded_frames: None,
            discarded_packets: 0,
            // The packet number is the frame number plus 3, as if B-frames shifted decode order.
            keyframes: keys
                .iter()
                .map(|&(f, open)| Keyframe {
                    pts: f as i64 * 1001,
                    frame: f,
                    packet: if f == 0 { 0 } else { f + 3 },
                    open,
                })
                .collect(),
            color: Color::default(),
            hdr: Hdr::default(),
        }
    }

    fn chunk(start: u64, frames: u64) -> Chunk {
        Chunk {
            start_frame: start,
            frames,
            start_s: 0.0,
            duration_s: 0.0,
        }
    }

    #[test]
    fn keyframe_chunks_are_whole_segments() {
        let v = video(300, &[(0, false), (100, false), (200, false)]);
        let l = layout(&v, &[chunk(0, 100), chunk(100, 100), chunk(200, 100)]).unwrap();
        assert_eq!(l.segments.len(), 3);
        assert!(l.chunks.iter().all(ChunkSource::is_exact));
        assert_eq!(l.padded_frames(), 0);
        assert_eq!(l.segment_frames_arg(), "103,203");
        assert_eq!(l.chunks[1].segments(), 1..=1);
    }

    #[test]
    fn a_scene_chunk_is_padded_to_closed_keyframes_and_trimmed() {
        // Closed keyframes at 0, 100, 200; an open one at 150 is never a segment boundary.
        let v = video(300, &[(0, false), (100, false), (150, true), (200, false)]);
        let l = layout(&v, &[chunk(0, 130), chunk(130, 170)]).unwrap();
        let starts: Vec<u64> = l.segments.iter().map(|s| s.start_frame).collect();
        assert_eq!(starts, vec![0, 100, 200]);
        let (a, b) = (l.chunks[0], l.chunks[1]);
        assert_eq!((a.first_segment, a.last_segment, a.trim_start, a.source_frames), (0, 1, 0, 200));
        assert_eq!((b.first_segment, b.last_segment, b.trim_start, b.source_frames), (1, 2, 30, 200));
        assert_eq!(a.trim_filter().as_deref(), Some("trim=start_frame=0:end_frame=130,setpts=PTS-STARTPTS"));
        assert_eq!(b.trim_filter().as_deref(), Some("trim=start_frame=30:end_frame=200,setpts=PTS-STARTPTS"));
        assert_eq!(l.padded_frames(), 70 + 30);
        assert_eq!(l.concat_list(&b), "ffconcat version 1.0\nfile 'seg00001.mkv'\nfile 'seg00002.mkv'\n");
    }

    #[test]
    fn segments_cover_the_stream_and_chunks_must_cover_the_film() {
        let v = video(300, &[(0, false), (100, false), (200, false)]);
        let l = layout(&v, &[chunk(0, 150), chunk(150, 150)]).unwrap();
        assert_eq!(l.segments.iter().map(|s| s.frames).sum::<u64>(), 300);
        assert!(layout(&v, &[chunk(0, 100), chunk(120, 180)]).is_err());
        assert!(layout(&v, &[chunk(0, 100)]).is_err());
    }

    #[test]
    fn split_arguments_name_the_stream_and_packets() {
        let v = video(300, &[(0, false), (100, false), (200, false)]);
        let l = layout(&v, &[chunk(0, 100), chunk(100, 200)]).unwrap();
        let args: Vec<String> = l
            .split_args(Path::new("/films/a.mkv"), 0, Path::new("/tmp/split"))
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let at = |k: &str| args[args.iter().position(|a| a == k).unwrap() + 1].clone();
        assert_eq!(at("-map"), "0:0");
        assert_eq!(at("-segment_frames"), "103");
        assert_eq!(args.last().unwrap(), "/tmp/split/seg%05d.mkv");
    }
}
