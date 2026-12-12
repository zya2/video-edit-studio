//! Shared filter-graph construction for export and preview.
//!
//! Both renderers build the same per-clip chains (trim → speed →
//! crop/flip → scale → rotate → colour → blur/sharpen → alpha →
//! overlay for video; atrim → atempo → volume → fades → pan → delay
//! for audio); they differ only in canvas size, time origin (export
//! graphs run on timeline time, preview graphs on `t - t0`), and how
//! the input stream is trimmed (export trims absolute source ranges,
//! preview inputs are seeked with `-ss` and trimmed from 0). This
//! module owns the common logic so the two can never drift apart.
//!
//! Time-base summary: after the `setpts` stage, video frame timestamps
//! equal filter time (timeline time in export, `timeline - t0` in
//! preview), so keyframe expressions compare the filter's time
//! variable against `clip_start + kf.t - origin`. Audio chains run on
//! clip-local time (0 at the clip's effective display start), which is
//! the same formula with `origin` = that start. Transition windows,
//! fade starts and overlay enable ranges are all converted to filter
//! time by subtracting `origin`.

use crate::expr::{
    atempo_chain, fade_gain_expr, keyframe_expr, num, pan_gains, ramp_down_expr, ramp_expr,
};
use std::path::Path;
use ves_core::{Clip, Project, Track, TrackKind, TransitionKind, EPS};

/// A transition adjacent to a clip, with its window clamped to the
/// two clips' span.
#[derive(Debug, Clone, Copy)]
pub struct TransInfo {
    pub kind: TransitionKind,
    pub win_start: f64,
    pub win_end: f64,
    pub cut: f64,
}

/// Display/source window for one clip including transition extension.
#[derive(Debug, Clone)]
pub struct ClipWindow {
    /// Timeline span the clip is displayed over (extended into
    /// transition windows).
    pub disp_start: f64,
    pub disp_end: f64,
    /// Source range actually trimmed from the media (clamped to the
    /// available media; deficits become clone padding).
    pub src_trim_start: f64,
    pub src_trim_end: f64,
    /// Timeline seconds of cloned-frame padding before/after the
    /// trimmed source (transition handle deficits).
    pub pre_pad: f64,
    pub post_pad: f64,
    pub incoming: Option<TransInfo>,
    pub outgoing: Option<TransInfo>,
}

fn transition_info(
    project: &Project,
    track: &Track,
    clip: &Clip,
    incoming: bool,
) -> Option<TransInfo> {
    let cut = if incoming {
        clip.timeline_start
    } else {
        clip.timeline_end()
    };
    let tr = project
        .transitions_on_track(track.id)
        .into_iter()
        .find(|tr| (tr.cut_time - cut).abs() <= EPS)?;
    let (left, right) = track.adjacent_pair_at(cut)?;
    let (ws, we) = tr.window();
    Some(TransInfo {
        kind: tr.kind,
        win_start: ws.max(left.timeline_start),
        win_end: we.min(right.timeline_end()),
        cut,
    })
}

/// Inverse of [`Clip::source_offset_extrapolated`]: the
/// clip-relative time at which `offset` source seconds have been
/// consumed, extrapolating linearly outside the clip at the
/// head/tail speed (transition handles).
pub fn rel_at_offset_extrapolated(clip: &Clip, offset: f64) -> f64 {
    let total = clip.source_offset_at_rel(clip.duration);
    if offset < 0.0 {
        offset / clip.speed_at_rel(0.0)
    } else if offset > total {
        clip.duration + (offset - total) / clip.speed_at_rel(clip.duration)
    } else {
        clip.rel_at_source_offset(offset)
    }
}

/// Absolute source time displayed at clip-relative time `rel`
/// (extrapolated into transition handles), honouring reverse
/// playback: a reversed clip shows `source_out` first and walks
/// back to `source_in`, so handle time before the head needs
/// source past `source_out` and handle time after the tail needs
/// source before `source_in`. Freeze clips are handled separately
/// by the callers (they show one fixed frame).
pub fn source_at_rel_extrapolated(clip: &Clip, rel: f64) -> f64 {
    let offset = clip.source_offset_extrapolated(rel);
    if clip.reverse {
        clip.source_in + clip.source_offset_at_rel(clip.duration) - offset
    } else {
        clip.source_in + offset
    }
}

/// Upper bound on constant-speed segments a speed ramp is split
/// into for rendering (each segment is a `split` branch + `concat`
/// input, so this also bounds graph size and, for reverse, the
/// per-segment buffering).
pub const MAX_SPEED_SEGMENTS: usize = 24;

/// Splits the clip-relative display interval `[rel_a, rel_b]` into
/// constant-speed segments `(rel_start, rel_end, avg_speed)` for
/// ramp rendering. Boundaries include speed-keyframe times and
/// subdivisions of at most ~0.25 s, capped at
/// [`MAX_SPEED_SEGMENTS`] total. Each segment's speed is its exact
/// average (source consumed ÷ display length), so the
/// source↔display mapping is exact at every segment boundary and
/// only approximated inside a segment.
pub fn speed_segments(clip: &Clip, rel_a: f64, rel_b: f64) -> Vec<(f64, f64, f64)> {
    if rel_b - rel_a <= EPS {
        return Vec::new();
    }
    // Keyframe-interval boundaries inside the display interval.
    let mut points: Vec<f64> = vec![rel_a];
    for k in &clip.keyframes.speed {
        if k.t > rel_a + EPS && k.t < rel_b - EPS {
            points.push(k.t);
        }
    }
    points.push(rel_b);
    points.sort_by(|a, b| a.partial_cmp(b).unwrap());
    points.dedup_by(|a, b| (*a - *b).abs() <= EPS);

    let intervals: Vec<(f64, f64)> = points.windows(2).map(|w| (w[0], w[1])).collect();
    let mut bounds: Vec<f64> = Vec::new();
    if intervals.len() > MAX_SPEED_SEGMENTS {
        // Too many keyframes to honour every boundary: uniform
        // segments (boundary mapping stays exact via avg speeds).
        for i in 0..=MAX_SPEED_SEGMENTS {
            bounds.push(rel_a + (rel_b - rel_a) * i as f64 / MAX_SPEED_SEGMENTS as f64);
        }
    } else {
        // Desired subdivisions per keyframe interval (~0.25 s
        // each), scaled down proportionally to fit the cap.
        let mut subs: Vec<usize> = intervals
            .iter()
            .map(|(a, b)| (((b - a) / 0.25).ceil() as usize).max(1))
            .collect();
        while subs.iter().sum::<usize>() > MAX_SPEED_SEGMENTS {
            // Shrink the currently finest interval.
            let idx = subs
                .iter()
                .enumerate()
                .filter(|(_, n)| **n > 1)
                .max_by_key(|(_, n)| **n)
                .map(|(i, _)| i)
                .expect("sum over cap with all ones is impossible here");
            subs[idx] -= 1;
        }
        for (i, (a, b)) in intervals.iter().enumerate() {
            for j in 0..subs[i] {
                bounds.push(a + (b - a) * j as f64 / subs[i] as f64);
            }
        }
        bounds.push(rel_b);
    }

    bounds
        .windows(2)
        .filter(|w| w[1] - w[0] > EPS)
        .map(|w| {
            let avg = (clip.source_offset_extrapolated(w[1])
                - clip.source_offset_extrapolated(w[0]))
                / (w[1] - w[0]);
            (w[0], w[1], avg.max(EPS))
        })
        .collect()
}

/// The constant playback speed over `[rel_a, rel_b]` when the clip
/// has no speed ramp (or a ramp that is flat over the interval),
/// else `None` (the caller must segment). Sampling is dense
/// enough to catch easing overshoot (Back/Elastic) in speed
/// keyframes.
pub fn constant_speed(clip: &Clip, rel_a: f64, rel_b: f64) -> Option<f64> {
    if !clip.has_speed_ramp() {
        return Some(clip.speed);
    }
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for i in 0..=32 {
        let rel = rel_a + (rel_b - rel_a) * i as f64 / 32.0;
        let s = clip.speed_at_rel(rel);
        lo = lo.min(s);
        hi = hi.max(s);
    }
    for k in &clip.keyframes.speed {
        if k.t >= rel_a && k.t <= rel_b {
            lo = lo.min(k.v);
            hi = hi.max(k.v);
        }
    }
    if hi - lo <= 1e-6 {
        Some(clip.speed_at_rel(rel_a))
    } else {
        None
    }
}

/// Computes the display window and source trim range for a clip.
/// `media_duration` is `None` for unbounded sources (images, text,
/// looping telop sequences).
///
/// The needed source range follows the speed curve
/// ([`Clip::source_offset_extrapolated`]) across the whole display
/// window including transition handles. For a reversed clip the
/// trim range is the same span of source (the `reverse` filter
/// flips it), mirrored around the clip span when handles extend
/// past the head/tail; deficits at the high source end become
/// pre-pad (shown first) and at the low end post-pad. A freeze
/// clip trims ~one frame at the frozen time and pads the whole
/// display length by cloning it.
pub fn clip_window(
    project: &Project,
    track: &Track,
    clip: &Clip,
    media_duration: Option<f64>,
) -> ClipWindow {
    let incoming = transition_info(project, track, clip, true);
    let outgoing = transition_info(project, track, clip, false);
    let disp_start = incoming.map(|t| t.win_start).unwrap_or(clip.timeline_start);
    let disp_end = outgoing.map(|t| t.win_end).unwrap_or(clip.timeline_end());

    if let Some(freeze) = clip.freeze_at {
        let f = freeze.max(0.0);
        let (src_trim_start, src_trim_end) = match media_duration {
            Some(d) => {
                let start = f.min((d - 0.04).max(0.0));
                (start, (start + 0.04).min(d.max(start + 0.001)))
            }
            None => (f, f + 0.04),
        };
        return ClipWindow {
            disp_start,
            disp_end,
            src_trim_start,
            src_trim_end,
            pre_pad: 0.0,
            post_pad: disp_end - disp_start,
            incoming,
            outgoing,
        };
    }

    let rel_start = disp_start - clip.timeline_start;
    let rel_end = disp_end - clip.timeline_start;
    let src_at_start = source_at_rel_extrapolated(clip, rel_start);
    let src_at_end = source_at_rel_extrapolated(clip, rel_end);
    let needed_lo = src_at_start.min(src_at_end);
    let needed_hi = src_at_start.max(src_at_end);
    let src_trim_start = needed_lo.max(0.0);
    let src_trim_end = match media_duration {
        Some(d) => needed_hi.min(d),
        None => needed_hi,
    }
    .max(src_trim_start);

    // Deficits converted back to display seconds through the exact
    // inverse mapping. Forward: the low source end is shown first.
    // Reverse: the high source end is shown first.
    let total = clip.source_offset_at_rel(clip.duration);
    let rel_at_source = |src: f64| {
        let offset = if clip.reverse {
            total - (src - clip.source_in)
        } else {
            src - clip.source_in
        };
        rel_at_offset_extrapolated(clip, offset)
    };
    let (pre_pad, post_pad) = if clip.reverse {
        (
            (rel_at_source(src_trim_end) - rel_start).max(0.0),
            (rel_end - rel_at_source(src_trim_start)).max(0.0),
        )
    } else {
        (
            (rel_at_source(src_trim_start) - rel_start).max(0.0),
            (rel_end - rel_at_source(src_trim_end)).max(0.0),
        )
    };
    ClipWindow {
        disp_start,
        disp_end,
        src_trim_start,
        src_trim_end,
        pre_pad,
        post_pad,
        incoming,
        outgoing,
    }
}

fn any_solo(project: &Project, kind: TrackKind) -> bool {
    project.tracks.iter().any(|t| t.kind == kind && t.solo)
}

/// Whether a video track contributes picture (hidden / video-solo).
pub fn video_track_active(project: &Project, track: &Track) -> bool {
    !track.hidden && !(any_solo(project, TrackKind::Video) && !track.solo)
}

/// Whether an audio track contributes sound (muted / audio-solo).
pub fn audio_track_active(project: &Project, track: &Track) -> bool {
    !track.muted && !(any_solo(project, TrackKind::Audio) && !track.solo)
}

/// Whether a video track's clip audio is audible: the track must be
/// picture-active, not muted, and not suppressed by an audio solo.
pub fn video_track_audio_active(project: &Project, track: &Track) -> bool {
    video_track_active(project, track)
        && !track.muted
        && !(any_solo(project, TrackKind::Audio) && !track.solo)
}

/// Where the overlay places a clip: expression or plain coordinates
/// plus the enable window, all in filter time.
pub struct OverlaySpec {
    pub x: String,
    pub y: String,
    pub enable_start: f64,
    pub enable_end: f64,
}

pub struct VideoChainParams<'a> {
    pub project: &'a Project,
    pub clip: &'a Clip,
    pub window: &'a ClipWindow,
    pub canvas_w: u32,
    pub canvas_h: u32,
    /// Canvas pixels per project pixel (1.0 for export).
    pub px_factor: f64,
    pub fps: f64,
    /// Timeline time corresponding to filter time 0.
    pub origin: f64,
    /// Trim range in input-stream source seconds.
    pub trim_start: f64,
    pub trim_end: f64,
    /// Effective display start (timeline): `disp_start` for export,
    /// `max(disp_start, t0)` for preview.
    pub eff_start: f64,
    /// Clone padding still needed at the effective start (preview
    /// seeks may land inside the deficit zone).
    pub pre_pad: f64,
    pub post_pad: f64,
    /// Source picture size (media size, or the telop block size for
    /// text).
    pub src_w: u32,
    pub src_h: u32,
    /// Telop blocks are already laid out at project resolution with
    /// the text centred in the PNG, so they must not be fit-scaled
    /// to the canvas like media: their natural size (× `px_factor`
    /// for preview, × transform scale) is used and the block is
    /// placed by its centre, keeping the text centre on the clip
    /// position whatever the PNG dimensions are.
    pub natural_size: bool,
}

fn even(v: f64) -> u32 {
    (((v.round() as i64) / 2) * 2).max(2) as u32
}

/// True when the clip can use the legacy fit+pad chain with a plain
/// `overlay=0:0` (identity placement, no wipe). Effects, opacity
/// keyframes and dissolve/fade transitions still work on this path.
/// Telop blocks never take this path: they are centre-anchored.
fn identity_placement(clip: &Clip, window: &ClipWindow, natural_size: bool) -> bool {
    if natural_size {
        return false;
    }
    let t = &clip.transform;
    let k = &clip.keyframes;
    t.x == 0.0
        && t.y == 0.0
        && t.scale == 1.0
        && t.rotation_deg == 0.0
        && k.pos_x.is_empty()
        && k.pos_y.is_empty()
        && k.scale.is_empty()
        && k.rotation.is_empty()
        && !matches!(
            window.incoming.map(|t| t.kind),
            Some(TransitionKind::WipeLeft) | Some(TransitionKind::WipeRight)
        )
}

/// Escapes a filesystem path for use inside a quoted filter option
/// (`lut3d=file='...'`): forward slashes, escaped `:` (Windows
/// drive letters) and `'`. Same escaping the old drawtext path
/// used.
fn filter_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace(':', "\\:")
        .replace('\'', "\\'")
}

/// How a clip's source span maps onto its display interval:
/// a frozen frame, one constant speed (legacy path, also used for
/// flat ramps), or a segmented speed ramp.
enum SpeedHead {
    Freeze,
    Const(f64),
    Ramp(Vec<(f64, f64, f64)>),
}

fn speed_head(clip: &Clip, rel_a: f64, rel_b: f64) -> SpeedHead {
    if clip.freeze_at.is_some() {
        return SpeedHead::Freeze;
    }
    if let Some(speed) = constant_speed(clip, rel_a, rel_b) {
        return SpeedHead::Const(speed);
    }
    let segments = speed_segments(clip, rel_a, rel_b);
    if segments.len() <= 1 {
        SpeedHead::Const(segments.first().map(|s| s.2).unwrap_or(clip.speed))
    } else {
        SpeedHead::Ramp(segments)
    }
}

/// Flushes the accumulated linear `chain` into a statement ending
/// at a fresh intermediate label and returns that label (the new
/// current stream). A no-op returning `cur` when the chain is
/// empty. Used where a stage needs a `split` (LUT blend,
/// alpha-preserving vignette, opacity keyframes).
fn flush_chain(
    statements: &mut Vec<String>,
    chain: &mut Vec<String>,
    cur: &mut String,
    out_label: &str,
    counter: &mut usize,
) -> String {
    if chain.is_empty() {
        return cur.clone();
    }
    *counter += 1;
    let label = format!("{out_label}m{counter}");
    statements.push(format!("[{cur}]{}[{label}]", chain.join(",")));
    chain.clear();
    *cur = label.clone();
    label
}

/// Builds the video filter statements for one clip, from
/// `[input_label]` to `[out_label]`, plus its overlay placement.
pub fn video_filters(
    p: &VideoChainParams,
    input_label: &str,
    out_label: &str,
) -> (Vec<String>, OverlaySpec) {
    let clip = p.clip;
    let window = p.window;
    let fx = clip.effects.clamped();
    let ft = |timeline: f64| timeline - p.origin; // to filter time

    let mut statements: Vec<String> = Vec::new();
    let mut chain: Vec<String> = Vec::new();
    let mut cur_label = input_label.to_string();
    let mut mid_counter = 0usize;

    // Trim + speed mapping + shift onto filter time. The first
    // source frame sits at eff_start + pre_pad; tpad then clones
    // backwards/forwards over handle deficits and a final setpts
    // renormalises (robust regardless of tpad's own timestamp
    // bookkeeping).
    let first_ft = ft(p.eff_start + p.pre_pad);
    let rel_a = p.eff_start + p.pre_pad - clip.timeline_start;
    let rel_b = window.disp_end - p.post_pad - clip.timeline_start;
    let push_tpad = |chain: &mut Vec<String>| {
        if p.pre_pad > EPS || p.post_pad > EPS {
            let mut parts = Vec::new();
            if p.pre_pad > EPS {
                parts.push(format!(
                    "start_duration={}:start_mode=clone",
                    num(p.pre_pad)
                ));
            }
            if p.post_pad > EPS {
                parts.push(format!("stop_duration={}:stop_mode=clone", num(p.post_pad)));
            }
            chain.push(format!("tpad={}", parts.join(":")));
            chain.push(format!("setpts=PTS-STARTPTS+{}/TB", num(ft(p.eff_start))));
        }
    };
    match speed_head(clip, rel_a, rel_b) {
        SpeedHead::Freeze => {
            // One frame at the frozen time, cloned over the whole
            // remaining display span (verified against ffmpeg:
            // select + tpad clone + fps).
            chain.push(format!(
                "trim=start={}:end={}",
                num(p.trim_start),
                num(p.trim_end)
            ));
            chain.push("setpts=PTS-STARTPTS".to_string());
            chain.push("select='eq(n,0)'".to_string());
            chain.push(format!("setpts=PTS-STARTPTS+{}/TB", num(ft(p.eff_start))));
            let freeze_len = window.disp_end - p.eff_start;
            let clone_dur = (freeze_len - 1.0 / p.fps.max(1.0)).max(0.0);
            if clone_dur > EPS {
                chain.push(format!(
                    "tpad=stop_duration={}:stop_mode=clone",
                    num(clone_dur)
                ));
                chain.push(format!("setpts=PTS-STARTPTS+{}/TB", num(ft(p.eff_start))));
            }
            chain.push(format!("fps={}", num(p.fps)));
        }
        SpeedHead::Const(speed) => {
            chain.push(format!(
                "trim=start={}:end={}",
                num(p.trim_start),
                num(p.trim_end)
            ));
            if clip.reverse {
                // Buffer the whole trimmed span and flip it; the
                // setpts after renormalises timestamps before the
                // speed scaling.
                chain.push("setpts=PTS-STARTPTS".to_string());
                chain.push("reverse".to_string());
            }
            if (speed - 1.0).abs() <= EPS {
                chain.push(format!("setpts=PTS-STARTPTS+{}/TB", num(first_ft)));
            } else {
                chain.push(format!(
                    "setpts=(PTS-STARTPTS)/{}+{}/TB",
                    num(speed),
                    num(first_ft)
                ));
            }
            push_tpad(&mut chain);
            chain.push(format!("fps={}", num(p.fps)));
        }
        SpeedHead::Ramp(segments) => {
            // Split into constant-speed segments (exact average
            // speed each, so segment boundaries land on the true
            // source mapping), rebase each to 0 and concat —
            // concat adds segment start offsets, so the shift
            // onto filter time happens once, after the concat.
            // A reversed ramp runs the segments in display order,
            // each trimming its mirrored source range and
            // reversing just that segment.
            let n = segments.len();
            let split_labels: Vec<String> = (0..n).map(|i| format!("[{out_label}s{i}]")).collect();
            statements.push(format!("[{input_label}]split={n}{}", split_labels.join("")));
            let off_a = clip.source_offset_extrapolated(rel_a);
            for (i, (seg_a, seg_b, avg)) in segments.iter().enumerate() {
                let d_a = clip.source_offset_extrapolated(*seg_a) - off_a;
                let d_b = clip.source_offset_extrapolated(*seg_b) - off_a;
                let (lo, hi) = if clip.reverse {
                    (p.trim_end - d_b, p.trim_end - d_a)
                } else {
                    (p.trim_start + d_a, p.trim_start + d_b)
                };
                let lo = lo.max(0.0);
                let hi = hi.max(lo + 0.001);
                let mut branch = vec![
                    format!("trim=start={}:end={}", num(lo), num(hi)),
                    "setpts=PTS-STARTPTS".to_string(),
                ];
                if clip.reverse {
                    branch.push("reverse".to_string());
                    branch.push("setpts=PTS-STARTPTS".to_string());
                }
                if (avg - 1.0).abs() > EPS {
                    branch.push(format!("setpts=(PTS-STARTPTS)/{}", num(*avg)));
                }
                statements.push(format!(
                    "[{out_label}s{i}]{}[{out_label}c{i}]",
                    branch.join(",")
                ));
            }
            let concat_labels: Vec<String> = (0..n).map(|i| format!("[{out_label}c{i}]")).collect();
            let mut tail = vec![
                format!("concat=n={n}:v=1:a=0"),
                format!("setpts=PTS-STARTPTS+{}/TB", num(first_ft)),
            ];
            push_tpad(&mut tail);
            tail.push(format!("fps={}", num(p.fps)));
            let head_label = format!("{out_label}h");
            statements.push(format!(
                "{}{}[{head_label}]",
                concat_labels.join(""),
                tail.join(",")
            ));
            cur_label = head_label;
        }
    }

    // Crop (project px → source px via the project fit scale), flips.
    let (mut sw, mut sh) = (p.src_w.max(2), p.src_h.max(2));
    if fx.crop.left > 0.0 || fx.crop.top > 0.0 || fx.crop.right > 0.0 || fx.crop.bottom > 0.0 {
        // Project px → source px. Telop blocks are at project
        // resolution already, so their factor is the preview scale.
        let fit = if p.natural_size {
            p.px_factor
        } else {
            (p.project.width as f64 / sw as f64).min(p.project.height as f64 / sh as f64)
        };
        let l = ((fx.crop.left / fit).round() as i64).clamp(0, sw as i64 - 2);
        let t = ((fx.crop.top / fit).round() as i64).clamp(0, sh as i64 - 2);
        let r = ((fx.crop.right / fit).round() as i64).clamp(0, sw as i64 - 2 - l);
        let b = ((fx.crop.bottom / fit).round() as i64).clamp(0, sh as i64 - 2 - t);
        sw = (sw as i64 - l - r).max(2) as u32;
        sh = (sh as i64 - t - b).max(2) as u32;
        chain.push(format!("crop=w={sw}:h={sh}:x={l}:y={t}"));
    }
    if fx.flip_h {
        chain.push("hflip".to_string());
    }
    if fx.flip_v {
        chain.push("vflip".to_string());
    }

    // Scale: fit × transform scale. The identity path keeps the legacy
    // fit+pad chain (bit-identical output for untransformed clips).
    let identity = identity_placement(clip, window, p.natural_size);
    // Picture size after the scale stage when it is statically
    // known (mosaic needs it to restore the exact size after its
    // down/up scale). Keyframed scale and rotation make it dynamic.
    let mut static_dims: Option<(u32, u32)> = None;
    if identity {
        static_dims = Some((p.canvas_w, p.canvas_h));
        chain.push(format!(
            "scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2",
            p.canvas_w, p.canvas_h, p.canvas_w, p.canvas_h
        ));
    } else {
        // Telop blocks: natural size at canvas scale (no fit), so a
        // font-size change changes the PNG, not the placement math.
        let fit = if p.natural_size {
            p.px_factor
        } else {
            (p.canvas_w as f64 / sw as f64).min(p.canvas_h as f64 / sh as f64)
        };
        let base_w = even(sw as f64 * fit);
        let base_h = even(sh as f64 * fit);
        if clip.keyframes.scale.is_empty() {
            let w = even(base_w as f64 * clip.transform.scale);
            let h = even(base_h as f64 * clip.transform.scale);
            static_dims = Some((w, h));
            chain.push(format!("scale={w}:{h}"));
        } else {
            let s = keyframe_expr(
                &clip.keyframes.scale,
                clip.transform.scale,
                clip.timeline_start,
                p.origin,
                "t",
                1.0,
            );
            chain.push(format!(
                "scale=w='trunc(max(2,{base_w}*({s}))/2)*2':h='trunc(max(2,{base_h}*({s}))/2)*2':eval=frame"
            ));
        }
    }

    // Rotation (per-frame angle; hypot canvas so animated angles never
    // clip, rotate keeps the picture centred in the output).
    if !clip.keyframes.rotation.is_empty() || clip.transform.rotation_deg != 0.0 {
        let deg = keyframe_expr(
            &clip.keyframes.rotation,
            clip.transform.rotation_deg,
            clip.timeline_start,
            p.origin,
            "t",
            1.0,
        );
        chain.push(format!(
            "rotate=angle='({deg})*PI/180':ow='trunc(hypot(iw,ih)/2)*2':oh='trunc(hypot(iw,ih)/2)*2':c=none"
        ));
        static_dims = None;
    }

    // Sources with a spatial alpha shape: telop PNGs/sequences,
    // still images, and anything chroma-keyed below. Several
    // stages must preserve that shape instead of treating the
    // picture as opaque (grain would noise the alpha, vignette
    // drops it entirely, and the opacity-keyframe geq path must
    // multiply the extracted plane rather than replace it).
    let spatial_alpha = clip.is_text()
        || fx.chroma.enabled
        || clip
            .media_id()
            .and_then(|id| p.project.media(id))
            .map(|m| m.kind == ves_core::MediaKind::Image)
            .unwrap_or(false);

    // Chroma key + despill, before colour correction so the
    // correction works on the keyed picture. Despill type follows
    // the dominant of green/blue in the key colour.
    if fx.chroma.enabled {
        let [r, g, b] = fx.chroma.color;
        chain.push(format!(
            "chromakey=color=0x{r:02X}{g:02X}{b:02X}:similarity={}:blend={}",
            num(fx.chroma.similarity),
            num(fx.chroma.blend)
        ));
        if fx.chroma.despill {
            let ty = if b > g { "blue" } else { "green" };
            chain.push(format!("despill=type={ty}"));
        }
    }

    // Colour: eq, colorbalance (lift→shadows, gamma→midtones,
    // gain→highlights; tint approximated on the green midtone axis),
    // colortemperature.
    if fx.brightness != 0.0 || fx.contrast != 1.0 || fx.saturation != 1.0 {
        chain.push(format!(
            "eq=brightness={}:contrast={}:saturation={}",
            num(fx.brightness),
            num(fx.contrast),
            num(fx.saturation)
        ));
    }
    let tint_adj = -fx.tint / 100.0 * 0.3;
    if fx.lift.iter().any(|v| *v != 0.0)
        || fx.gamma.iter().any(|v| *v != 0.0)
        || fx.gain.iter().any(|v| *v != 0.0)
        || fx.tint != 0.0
    {
        let gm = (fx.gamma[1] + tint_adj).clamp(-1.0, 1.0);
        chain.push(format!(
            "colorbalance=rs={}:gs={}:bs={}:rm={}:gm={}:bm={}:rh={}:gh={}:bh={}",
            num(fx.lift[0]),
            num(fx.lift[1]),
            num(fx.lift[2]),
            num(fx.gamma[0]),
            num(gm),
            num(fx.gamma[2]),
            num(fx.gain[0]),
            num(fx.gain[1]),
            num(fx.gain[2])
        ));
    }
    if fx.temperature != 0.0 {
        chain.push(format!(
            "colortemperature=temperature={}",
            num(6500.0 + fx.temperature)
        ));
    }
    // LUT (after colour correction). A missing/unknown LUT file
    // resolves to None and the stage is skipped, never an error.
    // Intensity below 1 blends the LUTed picture over the original
    // (both branches carry the same alpha, so the blend preserves
    // it). Note lut_file_for writes bundled LUTs to the cache on
    // first use, so plan building can touch the cache directory.
    if fx.lut_intensity > EPS {
        if let Some(lut_path) = crate::lut::lut_file_for(&fx.lut) {
            let lut_filter = format!("lut3d=file='{}'", filter_path(&lut_path));
            if fx.lut_intensity >= 1.0 - EPS {
                chain.push(lut_filter);
            } else {
                let base = flush_chain(
                    &mut statements,
                    &mut chain,
                    &mut cur_label,
                    out_label,
                    &mut mid_counter,
                );
                statements.push(format!("[{base}]split[{base}a][{base}b]"));
                statements.push(format!("[{base}b]{lut_filter}[{base}bl]"));
                mid_counter += 1;
                let next = format!("{out_label}m{mid_counter}");
                statements.push(format!(
                    "[{base}a][{base}bl]blend=all_mode=normal:all_opacity={}[{next}]",
                    num(fx.lut_intensity)
                ));
                cur_label = next;
            }
        }
    }

    // Vignette. The ffmpeg filter drops alpha (verified: output
    // is opaque), so with a spatial alpha shape the alpha plane
    // is extracted before and merged back after.
    if fx.vignette > EPS {
        let vignette = format!(
            "vignette=angle={}",
            num(fx.vignette * std::f64::consts::FRAC_PI_2)
        );
        if spatial_alpha {
            let base = flush_chain(
                &mut statements,
                &mut chain,
                &mut cur_label,
                out_label,
                &mut mid_counter,
            );
            statements.push(format!("[{base}]split[{base}a][{base}b]"));
            statements.push(format!("[{base}b]format=yuva420p,alphaextract[{base}al]"));
            statements.push(format!("[{base}a]{vignette}[{base}v]"));
            mid_counter += 1;
            let next = format!("{out_label}m{mid_counter}");
            statements.push(format!("[{base}v][{base}al]alphamerge[{next}]"));
            cur_label = next;
        } else {
            chain.push(vignette);
        }
    }

    // Film grain. `alls` would also noise the alpha plane, so
    // spatial-alpha pictures get per-component noise on Y/U/V
    // only (c0/c1/c2); opaque pictures take the plain form.
    if fx.grain > EPS {
        let strength = (fx.grain.round() as i64).clamp(1, 100);
        if spatial_alpha {
            chain.push(format!(
                "noise=c0s={strength}:c0f=t:c1s={strength}:c1f=t:c2s={strength}:c2f=t"
            ));
        } else {
            chain.push(format!("noise=alls={strength}:allf=t"));
        }
    }

    // Mosaic: downscale by the block size, upscale back with
    // nearest neighbour. With statically known dimensions the
    // size is restored exactly; with dynamic dimensions (scale /
    // rotation keyframes) expressions approximate it.
    let mosaic_block = (fx.mosaic * p.px_factor).round() as i64;
    if mosaic_block >= 2 {
        match static_dims {
            Some((w, h)) => {
                let dw = ((w as i64 / mosaic_block).max(2)) as u32;
                let dh = ((h as i64 / mosaic_block).max(2)) as u32;
                if dw < w || dh < h {
                    chain.push(format!("scale={dw}:{dh}"));
                    chain.push(format!("scale={w}:{h}:flags=neighbor"));
                }
            }
            None => {
                chain.push(format!(
                    "scale=w='max(2,trunc(iw/{mosaic_block}))':h='max(2,trunc(ih/{mosaic_block}))'"
                ));
                chain.push(format!(
                    "scale=w='iw*{mosaic_block}':h='ih*{mosaic_block}':flags=neighbor"
                ));
            }
        }
    }

    // RGB channel shift (chromatic aberration). Needs RGBA;
    // the chain returns to yuva420p at the end.
    let shift_px = ((fx.rgb_shift * p.px_factor).round() as i64).clamp(0, 255);
    if shift_px >= 1 {
        chain.push("format=rgba".to_string());
        chain.push(format!("rgbashift=rh={shift_px}:bh=-{shift_px}"));
    }

    // Fisheye / lens distortion. k = fisheye * 0.5 keeps the
    // correction inside the range verified not to collapse the
    // picture (k1=k2=±0.5); unmapped pixels default to
    // transparent black, so alpha shapes distort with the picture.
    if fx.fisheye.abs() > EPS {
        let k = num(fx.fisheye * 0.5);
        chain.push(format!("lenscorrection=k1={k}:k2={k}"));
    }

    if fx.blur > 0.0 {
        chain.push(format!("gblur=sigma={}", num(fx.blur * p.px_factor)));
    }
    if fx.sharpen > 0.0 {
        chain.push(format!("unsharp=5:5:{}:5:5:0", num(fx.sharpen)));
    }

    chain.push("setsar=1".to_string());
    chain.push("format=yuva420p".to_string());

    // Alpha: transition ramps (filter time) and opacity.
    let mut ramps: Vec<String> = Vec::new(); // for the geq path (var T)
    let mut fades: Vec<String> = Vec::new(); // for the static path
    if let Some(t) = &window.incoming {
        match t.kind {
            TransitionKind::Dissolve => {
                ramps.push(ramp_expr(ft(t.win_start), ft(t.win_end), "T"));
                fades.push(format!(
                    "fade=t=in:st={}:d={}:alpha=1",
                    num(ft(t.win_start)),
                    num(t.win_end - t.win_start)
                ));
            }
            TransitionKind::FadeBlack => {
                ramps.push(ramp_expr(ft(t.cut), ft(t.win_end), "T"));
                fades.push(format!(
                    "fade=t=in:st={}:d={}:alpha=1",
                    num(ft(t.cut)),
                    num(t.win_end - t.cut)
                ));
            }
            _ => {}
        }
    }
    if let Some(t) = &window.outgoing {
        if t.kind == TransitionKind::FadeBlack {
            ramps.push(ramp_down_expr(ft(t.win_start), ft(t.cut), "T"));
            fades.push(format!(
                "fade=t=out:st={}:d={}:alpha=1",
                num(ft(t.win_start)),
                num(t.cut - t.win_start)
            ));
        }
    }

    if !clip.keyframes.opacity.is_empty() {
        let op = keyframe_expr(
            &clip.keyframes.opacity,
            clip.transform.opacity,
            clip.timeline_start,
            p.origin,
            "T",
            1.0,
        );
        let mut alpha = format!("({op})");
        for r in &ramps {
            alpha = format!("{alpha}*({r})");
        }
        // The opacity multiplier depends only on time, never on
        // position. For opaque sources (video) the resulting alpha
        // is constant, so evaluate geq on a 2x2 plane and scale it
        // back up with scale2ref (which tracks the main stream's
        // per-frame size) — full-res geq measured ~0.5s/frame at
        // 1080p; this is ~free. Sources with a spatial alpha shape
        // (telop PNGs/sequences, still images, chroma-keyed
        // picture) must keep that shape: multiply the extracted
        // alpha plane per-pixel instead of replacing it with a
        // constant (a constant would turn the telop's transparent
        // canvas opaque black, and would un-key the chroma key).
        let base = flush_chain(
            &mut statements,
            &mut chain,
            &mut cur_label,
            out_label,
            &mut mid_counter,
        );
        statements.push(format!("[{base}]split[{out_label}a][{out_label}b]"));
        if spatial_alpha {
            statements.push(format!(
                "[{out_label}b]alphaextract,geq=lum='p(X,Y)*clip({alpha},0,1)'[{out_label}al]"
            ));
            statements.push(format!(
                "[{out_label}a][{out_label}al]alphamerge[{out_label}]"
            ));
        } else {
            statements.push(format!(
                "[{out_label}b]alphaextract,scale=2:2,geq=lum='255*clip({alpha},0,1)'[{out_label}bs]"
            ));
            statements.push(format!(
                "[{out_label}bs][{out_label}a]scale2ref=w=iw:h=ih[{out_label}al][{out_label}a2]"
            ));
            statements.push(format!(
                "[{out_label}a2][{out_label}al]alphamerge[{out_label}]"
            ));
        }
    } else {
        // Fades first, then the static alpha multiplier (mixer aa
        // multiplies whatever alpha the fades produced).
        chain.extend(fades);
        if clip.transform.opacity < 1.0 {
            chain.push(format!(
                "colorchannelmixer=aa={}",
                num(clip.transform.opacity)
            ));
        }
        statements.push(format!("[{cur_label}]{}[{out_label}]", chain.join(",")));
    }

    // Overlay placement: centre-based transform → top-left.
    let (x, y) = if identity {
        ("0".to_string(), "0".to_string())
    } else {
        let tx = keyframe_expr(
            &clip.keyframes.pos_x,
            clip.transform.x,
            clip.timeline_start,
            p.origin,
            "t",
            p.px_factor,
        );
        let ty = keyframe_expr(
            &clip.keyframes.pos_y,
            clip.transform.y,
            clip.timeline_start,
            p.origin,
            "t",
            p.px_factor,
        );
        let mut x = format!("(W-w)/2+({tx})");
        if let Some(t) = &window.incoming {
            let ramp = ramp_expr(ft(t.win_start), ft(t.win_end), "t");
            match t.kind {
                TransitionKind::WipeLeft => x = format!("{x}+(W*(1-{ramp}))"),
                TransitionKind::WipeRight => x = format!("{x}+(-w*(1-{ramp}))"),
                _ => {}
            }
        }
        (x, format!("(H-h)/2+({ty})"))
    };

    (
        statements,
        OverlaySpec {
            x,
            y,
            enable_start: ft(p.eff_start),
            enable_end: ft(window.disp_end),
        },
    )
}

pub struct AudioChainParams<'a> {
    pub track: &'a Track,
    pub clip: &'a Clip,
    pub window: &'a ClipWindow,
    pub sample_rate: u32,
    /// Trim range in input-stream source seconds.
    pub trim_start: f64,
    pub trim_end: f64,
    /// Effective display start (timeline).
    pub eff_start: f64,
    pub pre_pad: f64,
    pub post_pad: f64,
    /// Delay before the contribution starts, in filter time
    /// (export: disp_start; preview: eff_start - t0).
    pub delay: f64,
    /// Export uses afade filters; preview folds fades/transition ramps
    /// into the volume expression so mid-clip seeks stay exact.
    pub preview: bool,
}

/// Builds the audio filter statements for one clip contribution,
/// from `[input_label]` to `[out_label]` (multiple statements only
/// for a segmented speed ramp). Local time 0 is the effective
/// display start; the pre-pad silence occupies `[0, pre_pad)` and
/// all fade/ramp positions are timeline instants minus
/// `eff_start`. Freeze clips are silent: callers skip the
/// contribution entirely, and this function defensively returns
/// an `anullsrc` chain (input unused) if called for one anyway.
pub fn audio_filters(p: &AudioChainParams, input_label: &str, out_label: &str) -> Vec<String> {
    let clip = p.clip;
    let window = p.window;
    if clip.freeze_at.is_some() {
        let disp_len = (window.disp_end - p.eff_start).max(0.0);
        return vec![format!(
            "anullsrc=channel_layout=stereo:sample_rate={},atrim=end={},adelay={}:all=1[{out_label}]",
            p.sample_rate,
            num(disp_len),
            (p.delay * 1000.0).round() as u64
        )];
    }
    let mut statements: Vec<String> = Vec::new();
    let mut chain: Vec<String> = Vec::new();
    // For a ramp, the final statement starts with the segment
    // concat instead of `[input_label]`.
    let mut concat_prefix: Option<String> = None;
    let rel_a = p.eff_start + p.pre_pad - clip.timeline_start;
    let rel_b = window.disp_end - p.post_pad - clip.timeline_start;
    match speed_head(clip, rel_a, rel_b) {
        SpeedHead::Freeze => unreachable!("freeze returned above"),
        SpeedHead::Const(speed) => {
            chain.push(format!(
                "atrim=start={}:end={}",
                num(p.trim_start),
                num(p.trim_end)
            ));
            chain.push("asetpts=PTS-STARTPTS".to_string());
            if clip.reverse {
                chain.push("areverse".to_string());
                chain.push("asetpts=PTS-STARTPTS".to_string());
            }
            if (speed - 1.0).abs() > EPS {
                for stage in atempo_chain(speed) {
                    chain.push(format!("atempo={}", num(stage)));
                }
            }
        }
        SpeedHead::Ramp(segments) => {
            // Same segmentation as video: per-segment atrim +
            // atempo at the exact average speed, reversed
            // segments trim their mirrored range and areverse,
            // then concat (segments rebased to 0; local time of
            // the concat output starts at the first source frame,
            // exactly like the constant path before its pre-pad
            // adelay).
            let n = segments.len();
            let split_labels: Vec<String> = (0..n).map(|i| format!("[{out_label}s{i}]")).collect();
            statements.push(format!(
                "[{input_label}]asplit={n}{}",
                split_labels.join("")
            ));
            let off_a = clip.source_offset_extrapolated(rel_a);
            for (i, (seg_a, seg_b, avg)) in segments.iter().enumerate() {
                let d_a = clip.source_offset_extrapolated(*seg_a) - off_a;
                let d_b = clip.source_offset_extrapolated(*seg_b) - off_a;
                let (lo, hi) = if clip.reverse {
                    (p.trim_end - d_b, p.trim_end - d_a)
                } else {
                    (p.trim_start + d_a, p.trim_start + d_b)
                };
                let lo = lo.max(0.0);
                let hi = hi.max(lo + 0.001);
                let mut branch = vec![
                    format!("atrim=start={}:end={}", num(lo), num(hi)),
                    "asetpts=PTS-STARTPTS".to_string(),
                ];
                if clip.reverse {
                    branch.push("areverse".to_string());
                    branch.push("asetpts=PTS-STARTPTS".to_string());
                }
                if (avg - 1.0).abs() > EPS {
                    for stage in atempo_chain(*avg) {
                        branch.push(format!("atempo={}", num(stage)));
                    }
                }
                statements.push(format!(
                    "[{out_label}s{i}]{}[{out_label}c{i}]",
                    branch.join(",")
                ));
            }
            let concat_labels: Vec<String> = (0..n).map(|i| format!("[{out_label}c{i}]")).collect();
            concat_prefix = Some(format!("{}concat=n={n}:v=0:a=1", concat_labels.join("")));
        }
    }
    chain.push(format!("aresample={}", p.sample_rate));
    if p.pre_pad > EPS {
        chain.push(format!(
            "adelay={}:all=1",
            (p.pre_pad * 1000.0).round() as u64
        ));
    }
    // Local time of a timeline instant. After the pre-pad adelay,
    // local time maps 1:1 onto the timeline from eff_start (the
    // silence occupies [0, pre_pad), the first source frame sits at
    // local pre_pad = timeline eff_start + pre_pad).
    let lt = |timeline: f64| timeline - p.eff_start;
    let disp_len = window.disp_end - p.eff_start;

    if p.preview {
        // Volume expression folds keyframes × track volume × clip
        // fades × transition crossfade ramps.
        let vol = keyframe_expr(
            &clip.keyframes.volume,
            clip.volume,
            clip.timeline_start,
            p.eff_start,
            "t",
            1.0,
        );
        let fade = fade_gain_expr(
            if window.incoming.is_some() {
                0.0
            } else {
                clip.audio_fade_in
            },
            if window.outgoing.is_some() {
                0.0
            } else {
                clip.audio_fade_out
            },
            clip.duration,
            p.eff_start - clip.timeline_start,
            "t",
        );
        let mut expr = format!("({vol})*{}", num(p.track.volume));
        if fade != "1" {
            expr = format!("{expr}*({fade})");
        }
        if let Some(t) = &window.incoming {
            expr = format!(
                "{expr}*({})",
                ramp_expr(lt(t.win_start), lt(t.win_end), "t")
            );
        }
        if let Some(t) = &window.outgoing {
            expr = format!(
                "{expr}*({})",
                ramp_down_expr(lt(t.win_start), lt(t.win_end), "t")
            );
        }
        let needs_expr = !clip.keyframes.volume.is_empty()
            || fade != "1"
            || window.incoming.is_some()
            || window.outgoing.is_some();
        if needs_expr {
            chain.push(format!("volume='{expr}':eval=frame"));
        } else {
            chain.push(format!("volume={}", num(clip.volume * p.track.volume)));
        }
    } else {
        if clip.keyframes.volume.is_empty() {
            chain.push(format!("volume={}", num(clip.volume * p.track.volume)));
        } else {
            let vol = keyframe_expr(
                &clip.keyframes.volume,
                clip.volume,
                clip.timeline_start,
                p.eff_start,
                "t",
                1.0,
            );
            chain.push(format!(
                "volume='({vol})*{}':eval=frame",
                num(p.track.volume)
            ));
        }
        // Clip fades; a transition on a side replaces that side's clip
        // fade with the crossfade ramp.
        if window.incoming.is_none() && clip.audio_fade_in > EPS {
            chain.push(format!(
                "afade=t=in:st={}:d={}",
                num(lt(clip.timeline_start)),
                num(clip.audio_fade_in)
            ));
        }
        if window.outgoing.is_none() && clip.audio_fade_out > EPS {
            chain.push(format!(
                "afade=t=out:st={}:d={}",
                num(lt(clip.timeline_end() - clip.audio_fade_out)),
                num(clip.audio_fade_out)
            ));
        }
        if let Some(t) = &window.incoming {
            chain.push(format!(
                "afade=t=in:st={}:d={}",
                num(lt(t.win_start)),
                num(t.win_end - t.win_start)
            ));
        }
        if let Some(t) = &window.outgoing {
            chain.push(format!(
                "afade=t=out:st={}:d={}",
                num(lt(t.win_start)),
                num(t.win_end - t.win_start)
            ));
        }
    }

    if p.post_pad > EPS {
        chain.push("apad".to_string());
        chain.push(format!("atrim=end={}", num(disp_len)));
    }
    if p.track.pan != 0.0 {
        let (gl, gr) = pan_gains(p.track.pan);
        chain.push("aformat=channel_layouts=stereo".to_string());
        chain.push(format!("pan=stereo|c0={}*c0|c1={}*c1", num(gl), num(gr)));
    }
    chain.push(format!(
        "adelay={}:all=1",
        (p.delay * 1000.0).round() as u64
    ));
    match concat_prefix {
        Some(prefix) => statements.push(format!("{prefix},{}[{out_label}]", chain.join(","))),
        None => statements.push(format!("[{input_label}]{}[{out_label}]", chain.join(","))),
    }
    statements
}

#[cfg(test)]
mod tests {
    use super::*;
    use ves_core::{ClipId, Interp, Keyframe, MediaId};

    fn base_clip() -> Clip {
        Clip::new_media(ClipId(1), MediaId(1), 0.0, 0.0, 4.0)
    }

    fn video_graph(clip: &Clip) -> String {
        video_graph_media(clip, Some(60.0))
    }

    fn video_graph_media(clip: &Clip, media_duration: Option<f64>) -> String {
        let project = Project::new("t", 640, 360, 30.0);
        let track = &project.tracks[0];
        let window = clip_window(&project, track, clip, media_duration);
        let (statements, _) = video_filters(
            &VideoChainParams {
                project: &project,
                clip,
                window: &window,
                canvas_w: 640,
                canvas_h: 360,
                px_factor: 1.0,
                fps: 30.0,
                origin: 0.0,
                trim_start: window.src_trim_start,
                trim_end: window.src_trim_end,
                eff_start: window.disp_start,
                pre_pad: window.pre_pad,
                post_pad: window.post_pad,
                src_w: 640,
                src_h: 360,
                natural_size: false,
            },
            "0:v",
            "v0",
        );
        statements.join(";")
    }

    fn audio_graph(clip: &Clip) -> String {
        let project = Project::new("t", 640, 360, 30.0);
        let track = project
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .unwrap();
        let window = clip_window(&project, track, clip, Some(60.0));
        audio_filters(
            &AudioChainParams {
                track,
                clip,
                window: &window,
                sample_rate: 48000,
                trim_start: window.src_trim_start,
                trim_end: window.src_trim_end,
                eff_start: window.disp_start,
                pre_pad: window.pre_pad,
                post_pad: window.post_pad,
                delay: window.disp_start,
                preview: false,
            },
            "0:a",
            "a0",
        )
        .join(";")
    }

    fn speed_kf(clip: &mut Clip, points: &[(f64, f64)]) {
        clip.keyframes.speed = points
            .iter()
            .map(|(t, v)| Keyframe {
                t: *t,
                v: *v,
                interp: Interp::Linear,
            })
            .collect();
    }

    #[test]
    fn chromakey_and_despill_strings() {
        let mut clip = base_clip();
        clip.effects.chroma.enabled = true;
        clip.effects.chroma.color = [0, 255, 0];
        clip.effects.chroma.similarity = 0.2;
        clip.effects.chroma.blend = 0.05;
        let g = video_graph(&clip);
        assert!(
            g.contains("chromakey=color=0x00FF00:similarity=0.2:blend=0.05"),
            "{g}"
        );
        assert!(g.contains("despill=type=green"), "{g}");

        clip.effects.chroma.color = [0, 0, 255];
        let g = video_graph(&clip);
        assert!(g.contains("chromakey=color=0x0000FF"), "{g}");
        assert!(g.contains("despill=type=blue"), "{g}");

        clip.effects.chroma.despill = false;
        let g = video_graph(&clip);
        assert!(!g.contains("despill"), "{g}");
    }

    #[test]
    fn chromakey_keeps_spatial_alpha_for_opacity_keyframes() {
        let mut clip = base_clip();
        clip.effects.chroma.enabled = true;
        clip.keyframes.opacity = vec![
            Keyframe {
                t: 0.0,
                v: 0.0,
                interp: Interp::Linear,
            },
            Keyframe {
                t: 1.0,
                v: 1.0,
                interp: Interp::Linear,
            },
        ];
        let g = video_graph(&clip);
        // Per-pixel alpha multiply, not the constant 2x2 geq path.
        assert!(g.contains("geq=lum='p(X,Y)*clip("), "{g}");
        assert!(!g.contains("255*clip("), "{g}");
    }

    #[test]
    fn lut_strings_and_missing_lut_skips() {
        let mut clip = base_clip();
        clip.effects.lut = "builtin:mono".to_string();
        let g = video_graph(&clip);
        assert!(g.contains("lut3d=file='"), "{g}");
        assert!(g.contains("mono.cube"), "{g}");
        assert!(!g.contains("blend=all_mode"), "{g}");

        clip.effects.lut_intensity = 0.5;
        let g = video_graph(&clip);
        assert!(g.contains("lut3d=file='"), "{g}");
        assert!(g.contains("blend=all_mode=normal:all_opacity=0.5"), "{g}");

        clip.effects.lut = "/nonexistent/missing.cube".to_string();
        clip.effects.lut_intensity = 1.0;
        let g = video_graph(&clip);
        assert!(!g.contains("lut3d"), "{g}");
    }

    #[test]
    fn vignette_grain_mosaic_rgbshift_fisheye_strings() {
        let mut clip = base_clip();
        clip.effects.vignette = 0.5;
        clip.effects.grain = 20.0;
        clip.effects.mosaic = 16.0;
        clip.effects.rgb_shift = 4.0;
        clip.effects.fisheye = 0.5;
        let g = video_graph(&clip);
        assert!(g.contains("vignette=angle=0.785398"), "{g}");
        assert!(g.contains("noise=alls=20:allf=t"), "{g}");
        assert!(g.contains("scale=40:22"), "{g}");
        assert!(g.contains("scale=640:360:flags=neighbor"), "{g}");
        assert!(g.contains("format=rgba,rgbashift=rh=4:bh=-4"), "{g}");
        assert!(g.contains("lenscorrection=k1=0.25:k2=0.25"), "{g}");
    }

    #[test]
    fn vignette_and_grain_preserve_chroma_alpha() {
        let mut clip = base_clip();
        clip.effects.chroma.enabled = true;
        clip.effects.vignette = 0.5;
        clip.effects.grain = 20.0;
        let g = video_graph(&clip);
        // Vignette drops alpha, so it is extracted and merged back.
        assert!(g.contains("alphaextract"), "{g}");
        assert!(g.contains("alphamerge"), "{g}");
        // Grain must not noise the alpha plane.
        assert!(
            g.contains("noise=c0s=20:c0f=t:c1s=20:c1f=t:c2s=20:c2f=t"),
            "{g}"
        );
        assert!(!g.contains("noise=alls"), "{g}");
    }

    #[test]
    fn reverse_video_and_audio() {
        let mut clip = base_clip();
        clip.reverse = true;
        let g = video_graph(&clip);
        assert!(g.contains("trim=start=0:end=4"), "{g}");
        assert!(g.contains(",reverse,"), "{g}");
        let a = audio_graph(&clip);
        assert!(a.contains("areverse"), "{a}");
    }

    #[test]
    fn freeze_select_tpad_and_silent_audio() {
        let mut clip = base_clip();
        clip.freeze_at = Some(1.5);
        let project = Project::new("t", 640, 360, 30.0);
        let window = clip_window(&project, &project.tracks[0], &clip, Some(60.0));
        assert!((window.src_trim_start - 1.5).abs() < 1e-9);
        assert!(window.src_trim_end > window.src_trim_start);
        assert!(window.src_trim_end - window.src_trim_start <= 0.04 + 1e-9);
        assert_eq!(window.pre_pad, 0.0);
        assert!((window.post_pad - 4.0).abs() < 1e-9);

        let g = video_graph(&clip);
        assert!(g.contains("select='eq(n,0)'"), "{g}");
        assert!(g.contains("tpad=stop_duration="), "{g}");
        assert!(g.contains("stop_mode=clone"), "{g}");

        let a = audio_graph(&clip);
        assert!(a.contains("anullsrc"), "{a}");
        assert!(!a.contains("atrim=start="), "{a}");
    }

    #[test]
    fn speed_ramp_segments_within_cap() {
        let mut clip = base_clip();
        speed_kf(&mut clip, &[(0.0, 0.5), (4.0, 2.0)]);
        let g = video_graph(&clip);
        assert!(g.contains("split="), "{g}");
        assert!(g.contains("concat=n="), "{g}");
        let n: usize = g
            .split("concat=n=")
            .nth(1)
            .and_then(|s| s.split(':').next())
            .and_then(|s| s.parse().ok())
            .unwrap();
        assert!((2..=MAX_SPEED_SEGMENTS).contains(&n), "segments {n}: {g}");
        assert_eq!(g.matches("trim=start=").count(), n, "{g}");

        let a = audio_graph(&clip);
        assert!(a.contains("asplit="), "{a}");
        assert!(a.contains(&format!("concat=n={n}:v=0:a=1")), "{a}");
        assert!(a.contains("atempo="), "{a}");
    }

    #[test]
    fn long_speed_ramp_hits_segment_cap() {
        let mut clip = Clip::new_media(ClipId(1), MediaId(1), 0.0, 0.0, 30.0);
        speed_kf(&mut clip, &[(0.0, 0.25), (30.0, 4.0)]);
        let segments = speed_segments(&clip, 0.0, 30.0);
        assert_eq!(segments.len(), MAX_SPEED_SEGMENTS);
        // Boundary mapping is exact: segment source spans sum to
        // the integral of the speed curve.
        let total: f64 = segments.iter().map(|(a, b, avg)| (b - a) * avg).sum();
        assert!((total - clip.source_duration()).abs() < 1e-6);
        let g = video_graph(&clip);
        assert!(
            g.contains(&format!("concat=n={MAX_SPEED_SEGMENTS}:v=1:a=0")),
            "{g}"
        );
    }

    #[test]
    fn reverse_plus_ramp_reverses_each_segment() {
        let mut clip = base_clip();
        clip.reverse = true;
        speed_kf(&mut clip, &[(0.0, 0.5), (4.0, 2.0)]);
        let g = video_graph(&clip);
        let n: usize = g
            .split("concat=n=")
            .nth(1)
            .and_then(|s| s.split(':').next())
            .and_then(|s| s.parse().ok())
            .unwrap();
        assert_eq!(g.matches(",reverse,").count(), n, "{g}");
        let a = audio_graph(&clip);
        assert_eq!(a.matches("areverse").count(), n, "{a}");
    }

    #[test]
    fn constant_speed_keeps_legacy_path() {
        let mut clip = base_clip();
        clip.speed = 2.0;
        let g = video_graph(&clip);
        assert!(g.contains("trim=start=0:end=8"), "{g}");
        assert!(g.contains("setpts=(PTS-STARTPTS)/2+0/TB"), "{g}");
        assert!(!g.contains("split="), "{g}");
        assert!(!g.contains("concat="), "{g}");
    }

    #[test]
    fn clip_window_reverse_deficit_sides() {
        // Source span [2, 6) but media ends at 5: a reversed clip
        // shows the missing high end first (pre-pad), a forward
        // clip runs out at the end (post-pad).
        let project = Project::new("t", 640, 360, 30.0);
        let mut clip = Clip::new_media(ClipId(1), MediaId(1), 0.0, 2.0, 4.0);
        clip.reverse = true;
        let w = clip_window(&project, &project.tracks[0], &clip, Some(5.0));
        assert!((w.src_trim_start - 2.0).abs() < 1e-9);
        assert!((w.src_trim_end - 5.0).abs() < 1e-9);
        assert!((w.pre_pad - 1.0).abs() < 1e-9, "pre {}", w.pre_pad);
        assert!(w.post_pad.abs() < 1e-9);

        clip.reverse = false;
        let w = clip_window(&project, &project.tracks[0], &clip, Some(5.0));
        assert!(w.pre_pad.abs() < 1e-9);
        assert!((w.post_pad - 1.0).abs() < 1e-9);
    }

    #[test]
    fn clip_window_ramp_source_span() {
        // Linear ramp 1x -> 3x over 4 s consumes 8 source seconds.
        let project = Project::new("t", 640, 360, 30.0);
        let mut clip = base_clip();
        speed_kf(&mut clip, &[(0.0, 1.0), (4.0, 3.0)]);
        let w = clip_window(&project, &project.tracks[0], &clip, Some(60.0));
        assert!((w.src_trim_start - 0.0).abs() < 1e-9);
        assert!(
            (w.src_trim_end - 8.0).abs() < 1e-6,
            "end {}",
            w.src_trim_end
        );
        assert!(w.pre_pad.abs() < 1e-9 && w.post_pad.abs() < 1e-9);
    }
}
