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

/// Computes the display window and source trim range for a clip.
/// `media_duration` is `None` for unbounded sources (images, text).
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

    let speed = clip.speed;
    let src_needed_start = clip.source_in + (disp_start - clip.timeline_start) * speed;
    let src_needed_end = clip.source_in + (disp_end - clip.timeline_start) * speed;
    let src_trim_start = src_needed_start.max(0.0);
    let src_trim_end = match media_duration {
        Some(d) => src_needed_end.min(d),
        None => src_needed_end,
    }
    .max(src_trim_start);
    ClipWindow {
        disp_start,
        disp_end,
        src_trim_start,
        src_trim_end,
        pre_pad: (src_trim_start - src_needed_start) / speed,
        post_pad: (src_needed_end - src_trim_end) / speed,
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

    let mut chain: Vec<String> = Vec::new();
    chain.push(format!(
        "trim=start={}:end={}",
        num(p.trim_start),
        num(p.trim_end)
    ));
    // Speed + shift onto filter time. The first trimmed frame sits at
    // eff_start + pre_pad; tpad then clones backwards/forwards and a
    // final setpts renormalises (robust regardless of tpad's own
    // timestamp bookkeeping).
    let first_ft = ft(p.eff_start + p.pre_pad);
    if (clip.speed - 1.0).abs() <= EPS {
        chain.push(format!("setpts=PTS-STARTPTS+{}/TB", num(first_ft)));
    } else {
        chain.push(format!(
            "setpts=(PTS-STARTPTS)/{}+{}/TB",
            num(clip.speed),
            num(first_ft)
        ));
    }
    if p.pre_pad > EPS || p.post_pad > EPS {
        let mut tpad = String::from("tpad=");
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
        tpad.push_str(&parts.join(":"));
        chain.push(tpad);
        chain.push(format!("setpts=PTS-STARTPTS+{}/TB", num(ft(p.eff_start))));
    }
    chain.push(format!("fps={}", num(p.fps)));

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
    if identity {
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

    let mut statements: Vec<String> = Vec::new();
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
        // (telop PNGs, still images) must keep that shape: multiply
        // the extracted alpha plane per-pixel instead of replacing
        // it with a constant (a constant would turn the telop's
        // transparent canvas opaque black).
        let spatial_alpha = clip.is_text()
            || clip
                .media_id()
                .and_then(|id| p.project.media(id))
                .map(|m| m.kind == ves_core::MediaKind::Image)
                .unwrap_or(false);
        statements.push(format!(
            "[{input_label}]{},split[{out_label}a][{out_label}b]",
            chain.join(",")
        ));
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
        statements.push(format!("[{input_label}]{}[{out_label}]", chain.join(",")));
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

/// Builds the audio filter statement for one clip contribution, from
/// `[input_label]` to `[out_label]`. Local time 0 is the effective
/// display start; the pre-pad silence occupies `[0, pre_pad)` and all
/// fade/ramp positions are timeline instants minus `eff_start`.
pub fn audio_filters(p: &AudioChainParams, input_label: &str, out_label: &str) -> String {
    let clip = p.clip;
    let window = p.window;
    let mut chain: Vec<String> = Vec::new();
    chain.push(format!(
        "atrim=start={}:end={}",
        num(p.trim_start),
        num(p.trim_end)
    ));
    chain.push("asetpts=PTS-STARTPTS".to_string());
    if (clip.speed - 1.0).abs() > EPS {
        for stage in atempo_chain(clip.speed) {
            chain.push(format!("atempo={}", num(stage)));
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
    format!("[{input_label}]{}[{out_label}]", chain.join(","))
}
