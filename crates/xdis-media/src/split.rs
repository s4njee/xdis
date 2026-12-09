//! F1.2: choose how to split a probed source, and say why.
//!
//! - **Whole file:** there is nothing to gain or something chunking would break: no video, a
//!   source shorter than two chunks, HDR10+ or Dolby Vision metadata (F3.5), interlacing (F2.5),
//!   or keyframes too sparse to give two chunks.
//! - **Keyframe chunks (F2.1):** cut at keyframes that close their GOP, merged toward the target
//!   length. A stream copy cuts there with no re-encode.
//! - **Scene chunks (F2.2):** asked for explicitly. Scene detection is not built yet, so the plan
//!   says so and falls back to keyframe chunks.

use serde::{Deserialize, Serialize};

use crate::probe::{clock, FieldOrder, FrameRate, Probe, Video};

/// What the job asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Requested {
    /// Let the planner choose.
    #[default]
    Auto,
    Whole,
    Keyframes,
    Scenes,
}

impl std::str::FromStr for Requested {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "whole" => Ok(Self::Whole),
            "keyframes" => Ok(Self::Keyframes),
            "scenes" => Ok(Self::Scenes),
            _ => Err(format!("{s:?} is not one of auto, whole, keyframes, scenes")),
        }
    }
}

/// What the planner chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Method {
    Whole,
    Keyframes,
    Scenes,
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Method::Whole => "whole file",
            Method::Keyframes => "keyframe chunks",
            Method::Scenes => "scene chunks",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SplitSettings {
    pub requested: Requested,
    /// The chunk length to aim for, in seconds (backlog F2.1: default 30, 5 to 120).
    pub target_s: f64,
    /// No chunk shorter than this, except a source that is shorter.
    pub min_s: f64,
    /// No chunk longer than this, unless the source has no cut point in that stretch.
    pub max_s: f64,
}

impl SplitSettings {
    /// A target length, with the shortest chunk a third of it and the longest twice it.
    pub fn with_target(requested: Requested, target_s: f64) -> Self {
        Self {
            requested,
            target_s,
            min_s: target_s / 3.0,
            max_s: target_s * 2.0,
        }
    }
}

impl Default for SplitSettings {
    fn default() -> Self {
        Self::with_target(Requested::Auto, 30.0)
    }
}

/// A span of frames in presentation order, `[start_frame, start_frame + frames)`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    pub start_frame: u64,
    pub frames: u64,
    pub start_s: f64,
    pub duration_s: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitPlan {
    pub method: Method,
    /// Why this method, in plain words.
    pub reasons: Vec<String>,
    /// What the split, encode or join must take care of.
    pub notes: Vec<String>,
    /// The chunks; one spanning every frame for a whole-file plan.
    pub chunks: Vec<Chunk>,
    /// Keyframes a stream copy may cut at.
    pub cut_points: usize,
}

impl SplitPlan {
    pub fn predicted_chunks(&self) -> usize {
        self.chunks.len()
    }

    /// Several indented lines for `xdis plan --explain`.
    pub fn explain(&self) -> String {
        let mut out = String::new();
        let sizes = if self.method == Method::Whole || self.chunks.len() < 2 {
            String::from("1 task")
        } else {
            let mut d: Vec<f64> = self.chunks.iter().map(|c| c.duration_s).collect();
            d.sort_by(f64::total_cmp);
            format!(
                "{} chunks, {:.0}–{:.0} s, median {:.0} s",
                self.chunks.len(),
                d[0],
                d[d.len() - 1],
                d[d.len() / 2]
            )
        };
        out.push_str(&format!("  plan    {}: {sizes}\n", self.method));
        for r in &self.reasons {
            out.push_str(&format!("  why     {r}\n"));
        }
        for n in &self.notes {
            out.push_str(&format!("  note    {n}\n"));
        }
        out
    }
}

/// Seconds of video in `v`, from the frame count and rate where that is exact.
fn video_seconds(v: &Video, fallback_s: f64) -> f64 {
    let rate = match &v.frame_rate {
        FrameRate::Constant { rate } => *rate,
        FrameRate::Variable { average, .. } => *average,
    };
    if rate.num > 0 && v.frames > 0 {
        v.frames as f64 / rate.as_f64()
    } else {
        fallback_s
    }
}

/// Chooses how to split `probe` under `settings` (see the module notes).
pub fn choose(probe: &Probe, settings: &SplitSettings) -> SplitPlan {
    let mut notes = Vec::new();
    let whole = |reason: String, notes: Vec<String>, frames: u64, total_s: f64, cut_points: usize| SplitPlan {
        method: Method::Whole,
        reasons: vec![reason],
        notes,
        chunks: vec![Chunk {
            start_frame: 0,
            frames,
            start_s: 0.0,
            duration_s: total_s,
        }],
        cut_points,
    };
    let Some(v) = &probe.video else {
        return whole("no video stream to split".into(), notes, 0, probe.duration_s, 0);
    };
    let total_s = video_seconds(v, probe.duration_s);
    let cuts: Vec<(u64, f64)> = v
        .cut_points()
        .filter(|k| k.frame > 0)
        .map(|k| (k.frame, v.seconds(k.pts)))
        .collect();
    let open = v.open_keyframes();

    if v.frame_rate.is_variable() {
        notes.push("variable frame rate: pass timestamps through (-fps_mode passthrough) and check them at the join".into());
    }
    if v.discarded_packets > 0 {
        notes.push(format!("{} packets discarded by an edit list: normalize at the split, restore at the mux", v.discarded_packets));
    }
    if probe.start_time_s.abs() > 0.0005 {
        notes.push(format!("starts at {:.3} s: restore the offset at the mux", probe.start_time_s));
    }
    if v.keyframes.first().is_none_or(|k| k.frame != 0) {
        notes.push("the first frame is not a keyframe: the frames before it cannot be stream-copied".into());
    }
    if let Some(d) = v.decoded_frames.filter(|&d| d != v.frames) {
        notes.push(format!("{} packets but {d} decoded frames: count chunks by decoded frame", v.frames));
    }
    if v.field_order == FieldOrder::Unknown {
        notes.push("field order unknown: check for interlacing before trusting chunk boundaries".into());
    }
    if v.frames == 0 {
        return whole("the video stream has no frames".into(), notes, 0, total_s, 0);
    }

    match settings.requested {
        Requested::Whole => return whole("the job asks for whole files".into(), notes, v.frames, total_s, cuts.len()),
        Requested::Auto if v.hdr.has_dynamic_metadata() => {
            return whole(
                "HDR10+ or Dolby Vision metadata is per frame, and chunks would lose it until F3.5".into(),
                notes,
                v.frames,
                total_s,
                cuts.len(),
            )
        }
        Requested::Auto if matches!(v.field_order, FieldOrder::Interlaced(_)) => {
            return whole(
                "interlaced: deinterlacing inside each chunk is F2.5, not built yet".into(),
                notes,
                v.frames,
                total_s,
                cuts.len(),
            )
        }
        _ => {}
    }
    if total_s < 2.0 * settings.min_s {
        return whole(
            format!("{} long, under two chunks of at least {:.0} s", clock(total_s), settings.min_s),
            notes,
            v.frames,
            total_s,
            cuts.len(),
        );
    }

    let (chunks, longest) = keyframe_chunks(v.frames, total_s, &cuts, settings);
    if chunks.len() < 2 {
        let why = if cuts.is_empty() && open > 0 {
            format!("all {open} keyframes are open-GOP, so a stream copy has nowhere to cut (F2.3 would)")
        } else {
            format!("{} usable keyframes over {} allow only one chunk", cuts.len(), clock(total_s))
        };
        return whole(why, notes, v.frames, total_s, cuts.len());
    }

    let mut reasons = Vec::new();
    let method = if settings.requested == Requested::Scenes {
        reasons.push("scene chunks (F2.2) are not built yet, so this is the keyframe plan".into());
        Method::Keyframes
    } else {
        Method::Keyframes
    };
    let mut gaps: Vec<f64> = std::iter::once(0.0)
        .chain(cuts.iter().map(|c| c.1))
        .collect::<Vec<_>>()
        .windows(2)
        .map(|w| w[1] - w[0])
        .collect();
    gaps.sort_by(f64::total_cmp);
    let spacing = gaps.get(gaps.len() / 2).copied().unwrap_or(total_s);
    if open > 0 {
        reasons.push(format!(
            "{open} of {} keyframes are open-GOP and skipped; cutting at the {} closed ones, about every {spacing:.1} s",
            v.keyframes.len(),
            cuts.len() + 1,
        ));
    } else {
        reasons.push(format!(
            "every GOP is closed: {} keyframes, about every {spacing:.1} s, merged toward {:.0} s chunks",
            v.keyframes.len(),
            settings.target_s
        ));
    }
    if longest > settings.max_s {
        notes.push(format!(
            "no usable keyframe for {longest:.0} s somewhere: that chunk is longer than {:.0} s",
            settings.max_s
        ));
    }
    SplitPlan {
        method,
        reasons,
        notes,
        chunks,
        cut_points: cuts.len(),
    }
}

/// Greedy keyframe chunks: from each chunk's start, cut at the usable keyframe in `[min, max]`
/// seconds that is nearest the target, or else at the first one past `min`. A tail shorter than
/// `min` joins the chunk before it. Returns the chunks and the longest chunk in seconds.
fn keyframe_chunks(frames: u64, total_s: f64, cuts: &[(u64, f64)], s: &SplitSettings) -> (Vec<Chunk>, f64) {
    let mut starts = vec![(0u64, 0.0f64)];
    let mut i = 0;
    loop {
        let (_, start_s) = *starts.last().expect("never empty");
        if total_s - start_s < s.min_s * 2.0 && total_s - start_s <= s.max_s {
            break;
        }
        while i < cuts.len() && cuts[i].1 - start_s < s.min_s {
            i += 1;
        }
        let mut best: Option<usize> = None;
        let mut j = i;
        while j < cuts.len() && cuts[j].1 - start_s <= s.max_s {
            let better = best.is_none_or(|b| {
                (cuts[j].1 - start_s - s.target_s).abs() < (cuts[b].1 - start_s - s.target_s).abs()
            });
            if better {
                best = Some(j);
            }
            j += 1;
        }
        let pick = best.or((i < cuts.len()).then_some(i));
        let Some(p) = pick else { break };
        if total_s - cuts[p].1 < s.min_s {
            break;
        }
        starts.push(cuts[p]);
        i = p + 1;
    }
    let mut chunks = Vec::with_capacity(starts.len());
    for (n, &(frame, at)) in starts.iter().enumerate() {
        let (end_frame, end_s) = starts.get(n + 1).copied().unwrap_or((frames, total_s));
        chunks.push(Chunk {
            start_frame: frame,
            frames: end_frame - frame,
            start_s: at,
            duration_s: end_s - at,
        });
    }
    let longest = chunks.iter().map(|c| c.duration_s).fold(0.0, f64::max);
    (chunks, longest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{Color, Hdr, Keyframe, Rational};

    const RATE: Rational = Rational { num: 24000, den: 1001 };

    /// A 23.976 fps source with time base 1/24000 (one tick of 1001 a frame), with keyframes at
    /// the given frames and the given ones open.
    fn probe(frames: u64, keys: &[u64], open: &[u64]) -> Probe {
        Probe {
            version: crate::PROBE_VERSION,
            container: "matroska,webm".into(),
            duration_s: frames as f64 / RATE.as_f64(),
            start_time_s: 0.0,
            bit_rate: None,
            streams: Vec::new(),
            video: Some(Video {
                index: 0,
                codec: "h264".into(),
                profile: None,
                pix_fmt: None,
                width: 1920,
                height: 1080,
                field_order: FieldOrder::Progressive,
                time_base: Rational { num: 1, den: 24000 },
                frame_rate: FrameRate::Constant { rate: RATE },
                start_pts: 0,
                frames,
                decoded_frames: None,
                discarded_packets: 0,
                keyframes: keys
                    .iter()
                    .map(|&f| Keyframe {
                        pts: f as i64 * 1001,
                        frame: f,
                        packet: f,
                        open: open.contains(&f),
                    })
                    .collect(),
                color: Color::default(),
                hdr: Hdr::default(),
            }),
            warnings: Vec::new(),
        }
    }

    fn every(step: u64, frames: u64) -> Vec<u64> {
        (0..frames).step_by(step as usize).collect()
    }

    fn assert_covers(plan: &SplitPlan, frames: u64) {
        let mut next = 0;
        for c in &plan.chunks {
            assert_eq!(c.start_frame, next, "{plan:?}");
            next += c.frames;
        }
        assert_eq!(next, frames);
    }

    #[test]
    fn an_x264_film_with_10_s_gops_gets_30_s_chunks() {
        // 100 minutes, a keyframe every 240 frames (about 10 s).
        let frames = 143_856;
        let p = probe(frames, &every(240, frames), &[]);
        let plan = choose(&p, &SplitSettings::default());
        assert_eq!(plan.method, Method::Keyframes);
        assert_covers(&plan, frames);
        assert!((195..=205).contains(&plan.predicted_chunks()), "{}", plan.predicted_chunks());
        for c in &plan.chunks[..plan.chunks.len() - 1] {
            assert!((25.0..=35.0).contains(&c.duration_s), "{c:?}");
        }
    }

    #[test]
    fn a_blu_ray_with_open_gops_cuts_only_at_closed_keyframes() {
        // A keyframe every 24 frames, only every eighth one closed.
        let frames = 24 * 600;
        let keys = every(24, frames);
        let open: Vec<u64> = keys.iter().copied().filter(|f| f % (24 * 8) != 0).collect();
        let p = probe(frames, &keys, &open);
        let plan = choose(&p, &SplitSettings::default());
        assert_eq!(plan.method, Method::Keyframes);
        assert_covers(&plan, frames);
        for c in &plan.chunks {
            assert_eq!(c.start_frame % (24 * 8), 0, "cut at an open keyframe: {c:?}");
        }
        assert!(plan.reasons[0].contains("open-GOP"), "{:?}", plan.reasons);
    }

    #[test]
    fn short_sources_and_no_cut_points_stay_whole() {
        let short = probe(24 * 15, &[0], &[]);
        assert_eq!(choose(&short, &SplitSettings::default()).method, Method::Whole);

        let frames = 24 * 600;
        let all_open = probe(frames, &every(24, frames), &every(24, frames)[1..]);
        let plan = choose(&all_open, &SplitSettings::default());
        assert_eq!(plan.method, Method::Whole);
        assert!(plan.reasons[0].contains("open-GOP"), "{:?}", plan.reasons);
        assert_covers(&plan, frames);
    }

    #[test]
    fn dynamic_hdr_and_interlacing_stay_whole_unless_forced() {
        let frames = 24 * 600;
        let mut p = probe(frames, &every(240, frames), &[]);
        p.video.as_mut().unwrap().hdr.dolby_vision = Some("profile 8.1".into());
        assert_eq!(choose(&p, &SplitSettings::default()).method, Method::Whole);
        let forced = SplitSettings::with_target(Requested::Keyframes, 30.0);
        assert_eq!(choose(&p, &forced).method, Method::Keyframes);

        let mut i = probe(frames, &every(240, frames), &[]);
        i.video.as_mut().unwrap().field_order = FieldOrder::Interlaced("tt".into());
        assert_eq!(choose(&i, &SplitSettings::default()).method, Method::Whole);
    }

    #[test]
    fn a_long_stretch_without_keyframes_makes_one_long_chunk() {
        let frames = 24 * 600;
        let mut keys = every(240, 24 * 100);
        keys.extend(every(240, frames).into_iter().filter(|&f| f >= 24 * 300));
        let p = probe(frames, &keys, &[]);
        let plan = choose(&p, &SplitSettings::default());
        assert_covers(&plan, frames);
        assert!(plan.notes.iter().any(|n| n.contains("longer than")), "{:?}", plan.notes);
    }

    #[test]
    fn a_short_tail_joins_the_last_chunk() {
        // 65 s with keyframes every 5 s: 30 s + 35 s, never a 5 s tail.
        let frames = (65.0 * RATE.as_f64()) as u64;
        let p = probe(frames, &every(120, frames), &[]);
        let plan = choose(&p, &SplitSettings::default());
        assert_covers(&plan, frames);
        assert!(plan.chunks.iter().all(|c| c.duration_s >= 10.0), "{:?}", plan.chunks);
    }
}
