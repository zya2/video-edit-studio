//! FFmpeg expression generation for keyframed clip properties.
//!
//! A keyframe list (clip-relative seconds) plus a static fallback value
//! becomes a piecewise ffmpeg expression built from nested `if(lt(...))`
//! tests: before the first keyframe the value is the first keyframe's,
//! after the last it is the last keyframe's, and inside a segment the
//! left keyframe's interpolation governs (linear lerp, hold step, or
//! smoothstep `3u²-2u³`).
//!
//! Time-base convention (used consistently across ves-media): every
//! filter in a clip chain sees *timeline* time in export graphs (the
//! `setpts` stage shifts frames onto the timeline), and *timeline minus
//! `t0`* in preview graphs (the preview stream starts at `t0`). The
//! `origin` parameter is the timeline time that corresponds to filter
//! time 0, so a keyframe at clip-relative time `k.t` is compared
//! against filter time as `clip_start + k.t - origin`. Audio chains run
//! on clip-local time (0 at the clip's display start), which is the
//! same formula with `origin = display_start`.
//!
//! The time variable name differs per filter (`t` for overlay/scale/
//! rotate/volume, `T` for geq), so it is a parameter.

use ves_core::{Interp, Keyframe};

/// Formats a number for the filter graph without float noise.
pub fn num(v: f64) -> String {
    let s = format!("{v:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

/// Builds the ffmpeg expression evaluating one keyframed property.
///
/// * `kfs` — keyframes in clip-relative seconds (sorted by `t`).
/// * `static_value` — value used when `kfs` is empty.
/// * `clip_start` — timeline start of the clip.
/// * `origin` — timeline time corresponding to filter time 0.
/// * `var` — time variable name for the target filter (`"t"`/`"T"`).
/// * `value_scale` — multiplier applied to every value (e.g. preview
///   pixel scaling for position keyframes); 1.0 normally.
///
/// With no keyframes this returns just the static number, so callers can
/// detect the constant case by checking `kfs.is_empty()` themselves.
pub fn keyframe_expr(
    kfs: &[Keyframe],
    static_value: f64,
    clip_start: f64,
    origin: f64,
    var: &str,
    value_scale: f64,
) -> String {
    if kfs.is_empty() {
        return num(static_value * value_scale);
    }
    let at = |k: &Keyframe| clip_start + k.t - origin;
    let val = |k: &Keyframe| num(k.v * value_scale);

    // Build from the last segment backwards: expr_i is the value for
    // filter times >= keyframe i's time.
    let mut expr = val(kfs.last().unwrap());
    for i in (0..kfs.len() - 1).rev() {
        let a = &kfs[i];
        let b = &kfs[i + 1];
        let (t0, t1) = (at(a), at(b));
        let span = t1 - t0;
        let seg = if span <= 1e-9 {
            val(b)
        } else {
            match a.interp {
                Interp::Hold => val(a),
                Interp::Linear => format!(
                    "{}+({}-{})*(({var}-{})/{})",
                    val(a),
                    val(b),
                    val(a),
                    num(t0),
                    num(span)
                ),
                Interp::Smooth => format!("{}+({}-{})*(3*u*u-2*u*u*u)", val(a), val(b), val(a))
                    .replace("u", &format!("(({var}-{})/{})", num(t0), num(span))),
            }
        };
        expr = format!("if(lt({var},{}),{seg},{expr})", num(t1));
    }
    // Before the first keyframe: hold the first value.
    format!(
        "if(lt({var},{}),{},{} )",
        num(at(&kfs[0])),
        val(&kfs[0]),
        expr
    )
    .replace(" )", ")")
}

/// A 0→1 linear ramp expression over `[start, end]` in filter time,
/// clamped outside the window. Used for dissolve/fade alpha ramps.
pub fn ramp_expr(start: f64, end: f64, var: &str) -> String {
    let span = (end - start).max(1e-9);
    format!("clip(({var}-{})/{},0,1)", num(start), num(span))
}

/// A 1→0 linear ramp expression over `[start, end]` in filter time.
pub fn ramp_down_expr(start: f64, end: f64, var: &str) -> String {
    format!("(1-{})", ramp_expr(start, end, var))
}

/// Clip audio fade multiplier as an expression over clip-relative time
/// expressed through filter time: `rel = var + rel_offset` where
/// `rel_offset = origin - clip_start`... callers pass `rel_offset` =
/// (clip-relative time at filter time 0). Returns "1" when both fades
/// are zero.
pub fn fade_gain_expr(
    fade_in: f64,
    fade_out: f64,
    duration: f64,
    rel_offset: f64,
    var: &str,
) -> String {
    let rel = format!("({var}+{})", num(rel_offset));
    let mut parts: Vec<String> = Vec::new();
    if fade_in > 1e-9 {
        parts.push(format!("clip({rel}/{},0,1)", num(fade_in)));
    }
    if fade_out > 1e-9 {
        parts.push(format!(
            "clip(({}-{rel})/{},0,1)",
            num(duration),
            num(fade_out)
        ));
    }
    if parts.is_empty() {
        "1".to_string()
    } else {
        parts.join("*")
    }
}

/// Decomposes a speed factor into `atempo` stages (each within
/// ffmpeg's 0.5..=2.0 limit) whose product equals the speed.
pub fn atempo_chain(speed: f64) -> Vec<f64> {
    let mut stages = Vec::new();
    let mut s = speed.clamp(0.25, 4.0);
    while s > 2.0 {
        stages.push(2.0);
        s /= 2.0;
    }
    while s < 0.5 {
        stages.push(0.5);
        s /= 0.5;
    }
    stages.push(s);
    stages
}

/// Constant-power stereo pan gains `(left, right)` for pan in
/// -1.0 (left) .. 1.0 (right); centre gives (1.0, 1.0).
pub fn pan_gains(pan: f64) -> (f64, f64) {
    let angle = (pan.clamp(-1.0, 1.0) + 1.0) * std::f64::consts::FRAC_PI_4;
    (
        angle.cos() * std::f64::consts::SQRT_2,
        angle.sin() * std::f64::consts::SQRT_2,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ves_core::Interp;

    fn kf(t: f64, v: f64, interp: Interp) -> Keyframe {
        Keyframe { t, v, interp }
    }

    #[test]
    fn no_keyframes_is_static_number() {
        assert_eq!(keyframe_expr(&[], 0.5, 10.0, 0.0, "t", 1.0), "0.5");
        assert_eq!(keyframe_expr(&[], 100.0, 0.0, 0.0, "t", 0.5), "50");
    }

    #[test]
    fn single_keyframe_is_constant() {
        let e = keyframe_expr(&[kf(1.0, 3.0, Interp::Linear)], 0.0, 0.0, 0.0, "t", 1.0);
        assert_eq!(e, "if(lt(t,1),3,3)");
    }

    #[test]
    fn two_keyframes_linear_structure() {
        let kfs = [kf(0.0, 0.0, Interp::Linear), kf(2.0, 100.0, Interp::Linear)];
        let e = keyframe_expr(&kfs, 0.0, 5.0, 0.0, "t", 1.0);
        // One if per segment boundary + the lead-in if.
        assert_eq!(e.matches("if(lt(").count(), 2, "{e}");
        // Clip start 5 shifts keyframe times to 5 and 7.
        assert!(e.contains("lt(t,5)"), "{e}");
        assert!(e.contains("lt(t,7)"), "{e}");
        assert!(e.contains("(t-5)/2"), "{e}");
    }

    #[test]
    fn origin_shifts_times() {
        let kfs = [kf(0.0, 0.0, Interp::Linear), kf(2.0, 100.0, Interp::Linear)];
        // Preview: t0=3 origin, clip starts at 5 → filter times 2 and 4.
        let e = keyframe_expr(&kfs, 0.0, 5.0, 3.0, "t", 1.0);
        assert!(e.contains("lt(t,2)"), "{e}");
        assert!(e.contains("lt(t,4)"), "{e}");
    }

    #[test]
    fn hold_and_smooth_segments() {
        let kfs = [
            kf(0.0, 10.0, Interp::Hold),
            kf(1.0, 20.0, Interp::Smooth),
            kf(2.0, 40.0, Interp::Linear),
        ];
        let e = keyframe_expr(&kfs, 0.0, 0.0, 0.0, "T", 1.0);
        assert_eq!(e.matches("if(lt(").count(), 3, "{e}");
        // Smoothstep polynomial present with substituted u.
        assert!(
            e.contains("3*((T-1)/1)*((T-1)/1)-2*((T-1)/1)*((T-1)/1)*((T-1)/1)"),
            "{e}"
        );
        // Hold segment is a bare constant before t=1.
        assert!(e.contains("if(lt(T,1),10,"), "{e}");
    }

    #[test]
    fn value_scale_multiplies_values() {
        let kfs = [
            kf(0.0, 200.0, Interp::Linear),
            kf(1.0, 400.0, Interp::Linear),
        ];
        let e = keyframe_expr(&kfs, 0.0, 0.0, 0.0, "t", 0.5);
        assert!(e.contains("100+(200-100)"), "{e}");
    }

    #[test]
    fn ramp_and_fade_exprs() {
        assert_eq!(ramp_expr(2.0, 4.0, "t"), "clip((t-2)/2,0,1)");
        assert_eq!(fade_gain_expr(0.0, 0.0, 5.0, 0.0, "t"), "1");
        let f = fade_gain_expr(1.0, 2.0, 5.0, 0.0, "t");
        assert!(f.contains("clip((t+0)/1,0,1)"), "{f}");
        assert!(f.contains("clip((5-(t+0))/2,0,1)"), "{f}");
    }

    #[test]
    fn atempo_decomposition() {
        assert_eq!(atempo_chain(1.0), vec![1.0]);
        assert_eq!(atempo_chain(2.0), vec![2.0]);
        assert_eq!(atempo_chain(4.0), vec![2.0, 2.0]);
        assert_eq!(atempo_chain(0.25), vec![0.5, 0.5]);
        let p: f64 = atempo_chain(3.0).iter().product();
        assert!((p - 3.0).abs() < 1e-9);
        let p: f64 = atempo_chain(0.3).iter().product();
        assert!((p - 0.3).abs() < 1e-9);
    }

    #[test]
    fn pan_gain_law() {
        let (l, r) = pan_gains(0.0);
        assert!((l - 1.0).abs() < 1e-9 && (r - 1.0).abs() < 1e-9);
        let (l, r) = pan_gains(-1.0);
        assert!((l - std::f64::consts::SQRT_2).abs() < 1e-9 && r.abs() < 1e-9);
        let (l, r) = pan_gains(1.0);
        assert!(l.abs() < 1e-9 && (r - std::f64::consts::SQRT_2).abs() < 1e-9);
    }
}
