//! Phase 5 core tests: easing curves, speed ramp integration and
//! editor mapping, reverse/freeze clip semantics, and v0.4.0
//! project compatibility (legacy telop outline migration).

use ves_core::io::{project_from_json, project_to_json};
use ves_core::*;

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

fn editor_with_video() -> (Editor, TrackId, MediaId) {
    let mut editor = Editor::new(Project::new("phase5", 1920, 1080, 30.0));
    let media = editor.add_media(
        "clip.mp4".to_string(),
        MediaKind::Video,
        60.0,
        1920,
        1080,
        30.0,
        true,
    );
    let v1 = editor.project.tracks[0].id;
    (editor, v1, media)
}

fn clip_of<'a>(editor: &'a Editor, track: TrackId, id: ClipId) -> &'a Clip {
    editor.project.track(track).unwrap().clip(id).unwrap()
}

// ---------- easing ----------

#[test]
fn easing_representative_values() {
    // (interp, u=0.25, u=0.5, u=0.75) from the standard formulas.
    let cases: [(Interp, f64, f64, f64); 8] = [
        (Interp::Linear, 0.25, 0.5, 0.75),
        (Interp::Smooth, 0.15625, 0.5, 0.84375),
        (Interp::EaseIn, 0.015625, 0.125, 0.421875),
        (Interp::EaseOut, 0.578125, 0.875, 0.984375),
        (Interp::EaseInOut, 0.0625, 0.5, 0.9375),
        // easeOutBack overshoots above 1 before settling.
        (Interp::Back, 0.8174097, 1.0876975, 1.0641367),
        (Interp::Bounce, 0.47265625, 0.765625, 0.97265625),
        (Interp::Elastic, 0.9116116, 1.015625, 1.0055243),
    ];
    for (interp, q1, mid, q3) in cases {
        assert!(approx(interp.apply(0.0), 0.0), "{interp:?} at 0");
        assert!(approx(interp.apply(1.0), 1.0), "{interp:?} at 1");
        assert!(
            (interp.apply(0.25) - q1).abs() < 1e-4,
            "{interp:?} at 0.25: {} vs {q1}",
            interp.apply(0.25)
        );
        assert!(
            (interp.apply(0.5) - mid).abs() < 1e-4,
            "{interp:?} at 0.5: {} vs {mid}",
            interp.apply(0.5)
        );
        assert!(
            (interp.apply(0.75) - q3).abs() < 1e-4,
            "{interp:?} at 0.75: {} vs {q3}",
            interp.apply(0.75)
        );
    }
    // Back must actually overshoot; Bounce must touch 1.0 at the
    // first bounce point (u = 1/2.75) and dip below after it.
    assert!(Interp::Back.apply(0.75) > 1.0);
    assert!(approx(Interp::Bounce.apply(1.0 / 2.75), 1.0));
    assert!(Interp::Bounce.apply(0.5) < 1.0);
}

#[test]
fn easing_through_keyframe_eval() {
    let kfs = [
        Keyframe {
            t: 0.0,
            v: 0.0,
            interp: Interp::Back,
        },
        Keyframe {
            t: 2.0,
            v: 100.0,
            interp: Interp::Linear,
        },
    ];
    // u = 0.75 → overshoot beyond the target value.
    assert!(eval_keyframes(&kfs, 1.5, 0.0) > 100.0);
    assert!(approx(eval_keyframes(&kfs, 2.0, 0.0), 100.0));
    assert!(approx(eval_keyframes(&kfs, 0.0, 0.0), 0.0));
}

// ---------- speed ramp ----------

fn ramp_clip() -> Clip {
    // 4 s clip, speed 0.5 → 2.0 linearly (source span = integral
    // = average speed 1.25 × 4 = 5.0 source seconds).
    let mut clip = Clip::new_media(ClipId(1), MediaId(1), 0.0, 10.0, 4.0);
    clip.keyframes.speed = vec![
        Keyframe {
            t: 0.0,
            v: 0.5,
            interp: Interp::Linear,
        },
        Keyframe {
            t: 4.0,
            v: 2.0,
            interp: Interp::Linear,
        },
    ];
    clip
}

#[test]
fn speed_ramp_integral_and_inverse() {
    let clip = ramp_clip();
    assert!(approx(clip.speed_at_rel(0.0), 0.5));
    assert!(approx(clip.speed_at_rel(2.0), 1.25));
    assert!(approx(clip.speed_at_rel(4.0), 2.0));
    assert!(
        (clip.source_duration() - 5.0).abs() < 1e-3,
        "integral {}",
        clip.source_duration()
    );
    // Offset at rel 2: integral of 0.5+0.375t over [0,2] = 1.75.
    assert!((clip.source_offset_at_rel(2.0) - 1.75).abs() < 1e-3);
    assert!(approx(clip.source_time_at(2.0), 11.75));
    // Inverse mapping round-trips.
    for rel in [0.5, 1.0, 2.0, 3.3] {
        let off = clip.source_offset_at_rel(rel);
        assert!(
            (clip.rel_at_source_offset(off) - rel).abs() < 1e-3,
            "rel {rel}"
        );
    }
    // Extrapolation for transition handles.
    assert!(approx(clip.source_offset_extrapolated(-1.0), -0.5));
    assert!((clip.source_offset_extrapolated(5.0) - 7.0).abs() < 1e-3);
}

#[test]
fn speed_ramp_editor_split_and_trim() {
    let (mut editor, v1, media) = editor_with_video();
    let clip_id = editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 10.0,
                duration: 4.0,
            },
        )
        .unwrap();
    editor
        .set_keyframe(clip_id, KeyframeProp::Speed, 0.0, 0.5, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip_id, KeyframeProp::Speed, 4.0, 2.0, Interp::Linear)
        .unwrap();
    assert!((clip_of(&editor, v1, clip_id).source_duration() - 5.0).abs() < 1e-3);

    // Split at rel 2: right half starts at source 11.75 and both
    // halves keep the curve shape (baked split value 1.25).
    let right_id = editor.split_clip(v1, clip_id, 2.0).unwrap();
    let left = clip_of(&editor, v1, clip_id);
    let right = clip_of(&editor, v1, right_id);
    assert!(approx(left.source_in, 10.0));
    assert!((right.source_in - 11.75).abs() < 1e-3, "{}", right.source_in);
    assert!(approx(right.speed_at_rel(0.0), 1.25));
    assert!(approx(right.speed_at_rel(2.0), 2.0));
    // Total source span is preserved across the split.
    assert!((left.source_duration() + right.source_duration() - 5.0).abs() < 1e-3);
    editor.undo().unwrap();

    // Head trim by 1 s: in-point advances by the integral over
    // [0,1] = 0.6875, remaining span = 5 - 0.6875.
    editor.trim_head(v1, clip_id, 1.0).unwrap();
    let clip = clip_of(&editor, v1, clip_id);
    assert!((clip.source_in - 10.6875).abs() < 1e-3, "{}", clip.source_in);
    assert!((clip.source_duration() - 4.3125).abs() < 1e-3);
}

#[test]
fn set_speed_scales_ramp_curve() {
    let (mut editor, v1, media) = editor_with_video();
    let clip_id = editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 4.0,
            },
        )
        .unwrap();
    editor
        .set_keyframe(clip_id, KeyframeProp::Speed, 0.0, 0.5, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip_id, KeyframeProp::Speed, 4.0, 2.0, Interp::Linear)
        .unwrap();
    // Double the overall speed: duration halves, curve values
    // double, source span (5.0) is preserved.
    editor.set_speed(clip_id, 2.0).unwrap();
    let clip = clip_of(&editor, v1, clip_id);
    assert!(approx(clip.duration, 2.0));
    assert!(approx(clip.speed_at_rel(0.0), 1.0));
    assert!(approx(clip.speed_at_rel(2.0), 4.0));
    assert!((clip.source_duration() - 5.0).abs() < 1e-3);
}

// ---------- reverse / freeze ----------

#[test]
fn reverse_source_mapping_and_split() {
    let (mut editor, v1, media) = editor_with_video();
    let clip_id = editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 10.0,
                duration: 4.0,
            },
        )
        .unwrap();
    editor.set_reverse(clip_id, true).unwrap();
    let clip = clip_of(&editor, v1, clip_id);
    // Plays 14 → 10 backwards.
    assert!(approx(clip.source_time_at(0.0), 14.0));
    assert!(approx(clip.source_time_at(1.0), 13.0));
    assert!(approx(clip.source_time_at(4.0), 10.0));

    // Split at 1 s: left owns source [13,14], right owns [10,13],
    // both reversed, content continuous across the cut.
    let right_id = editor.split_clip(v1, clip_id, 1.0).unwrap();
    let left = clip_of(&editor, v1, clip_id);
    let right = clip_of(&editor, v1, right_id);
    assert!(left.reverse && right.reverse);
    assert!(approx(left.source_in, 13.0));
    assert!(approx(right.source_in, 10.0));
    assert!(approx(left.source_time_at(0.0), 14.0));
    assert!(approx(right.source_time_at(1.0), 13.0));
    assert!(approx(right.source_time_at(4.0), 10.0));
    editor.undo().unwrap();

    // Tail trim to 2 s keeps the head content (14 → 12).
    editor.trim_tail(v1, clip_id, 2.0).unwrap();
    let clip = clip_of(&editor, v1, clip_id);
    assert!(approx(clip.source_in, 12.0));
    assert!(approx(clip.source_time_at(0.0), 14.0));
    assert!(approx(clip.source_time_at(2.0), 12.0));
}

#[test]
fn freeze_clip_semantics() {
    let (mut editor, v1, media) = editor_with_video();
    let clip_id = editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 10.0,
                duration: 4.0,
            },
        )
        .unwrap();
    editor.set_freeze(clip_id, Some(12.5)).unwrap();
    let clip = clip_of(&editor, v1, clip_id);
    assert!(approx(clip.source_time_at(0.0), 12.5));
    assert!(approx(clip.source_time_at(3.9), 12.5));
    assert!(approx(clip.source_duration(), 0.0));

    // Duration trims freely (no source range to exhaust).
    editor.trim_tail(v1, clip_id, 30.0).unwrap();
    assert!(approx(clip_of(&editor, v1, clip_id).duration, 30.0));
    editor.trim_head(v1, clip_id, 5.0).unwrap();
    let clip = clip_of(&editor, v1, clip_id);
    assert!(approx(clip.duration, 25.0));
    assert_eq!(clip.freeze_at, Some(12.5));

    // Freeze outside the media is rejected; unfreeze restores
    // normal range validation.
    assert!(editor.set_freeze(clip_id, Some(999.0)).is_err());
    editor.set_freeze(clip_id, None).unwrap();
    assert_eq!(clip_of(&editor, v1, clip_id).freeze_at, None);
}

// ---------- legacy compatibility ----------

#[test]
fn legacy_v040_project_json_loads_with_defaults() {
    // A .vesproj as written by v0.4.0: telop with the old flat
    // outline switch, effects without the Phase 5 fields, no
    // reverse/freeze/speed keyframes.
    let json = r#"{
      "name": "old",
      "width": 1920, "height": 1080, "fps": 30.0,
      "media": [
        {"id": 1, "path": "clip.mp4", "kind": "Video", "duration": 60.0,
         "width": 1920, "height": 1080, "fps": 30.0, "has_audio": true}
      ],
      "tracks": [
        {"id": 2, "kind": "Video", "name": "V1",
         "clips": [
           {"id": 3, "kind": {"Media": 1}, "timeline_start": 0.0,
            "source_in": 0.0, "duration": 4.0, "volume": 1.0,
            "transform": {"x": 0.0, "y": 0.0, "scale": 1.0,
                          "rotation_deg": 0.0, "opacity": 1.0},
            "keyframes": {"pos_x": [], "pos_y": [], "scale": [],
                          "rotation": [], "opacity": [], "volume": []},
            "effects": {"brightness": 0.1, "contrast": 1.0,
                        "saturation": 1.0, "temperature": 0.0, "tint": 0.0,
                        "lift": [0.0,0.0,0.0], "gamma": [0.0,0.0,0.0],
                        "gain": [0.0,0.0,0.0], "blur": 0.0, "sharpen": 0.0,
                        "flip_h": false, "flip_v": false,
                        "crop": {"left": 0.0, "top": 0.0, "right": 0.0, "bottom": 0.0}},
            "speed": 1.0, "audio_fade_in": 0.0, "audio_fade_out": 0.0},
           {"id": 4, "kind": {"Text": {"text": "こんにちは", "font_size": 64.0,
                        "color": [255,255,255,255], "bg_enabled": false,
                        "bg_color": [0,0,0,255], "outline_enabled": true}},
            "timeline_start": 0.0, "source_in": 0.0, "duration": 4.0,
            "volume": 1.0,
            "transform": {"x": 0.0, "y": 0.0, "scale": 1.0,
                          "rotation_deg": 0.0, "opacity": 1.0},
            "keyframes": {"pos_x": [], "pos_y": [], "scale": [],
                          "rotation": [], "opacity": [], "volume": []},
            "effects": {"brightness": 0.0, "contrast": 1.0,
                        "saturation": 1.0, "temperature": 0.0, "tint": 0.0,
                        "lift": [0.0,0.0,0.0], "gamma": [0.0,0.0,0.0],
                        "gain": [0.0,0.0,0.0], "blur": 0.0, "sharpen": 0.0,
                        "flip_h": false, "flip_v": false,
                        "crop": {"left": 0.0, "top": 0.0, "right": 0.0, "bottom": 0.0}},
            "speed": 1.0, "audio_fade_in": 0.0, "audio_fade_out": 0.0}
         ],
         "locked": false, "muted": false, "hidden": false,
         "volume": 1.0, "pan": 0.0, "solo": false}
      ],
      "transitions": [], "markers": [], "use_proxies": true,
      "next_id": 5
    }"#;
    let project = project_from_json(json).unwrap();
    let media_clip = &project.tracks[0].clips[0];
    assert!(!media_clip.reverse);
    assert_eq!(media_clip.freeze_at, None);
    assert!(media_clip.keyframes.speed.is_empty());
    assert!(!media_clip.effects.chroma.enabled);
    assert!(media_clip.effects.lut.is_empty());
    assert!(approx(media_clip.effects.brightness, 0.1));

    let text_clip = &project.tracks[0].clips[1];
    let props = text_clip.text_props().unwrap();
    assert_eq!(props.text, "こんにちは");
    assert!(props.font_family.is_empty());
    assert_eq!(props.font_weight, 400);
    assert_eq!(props.align, TextAlign::Center);
    assert!(!props.vertical);
    assert_eq!(props.animation.kind, TextAnimKind::None);
    // Legacy outline switch migrates to one black layer whose width
    // matches the old drawtext border (font_size / 16).
    let outlines = props.effective_outlines();
    assert_eq!(outlines.len(), 1);
    assert!(approx(outlines[0].width, 4.0));
    assert_eq!(outlines[0].color, [0, 0, 0, 255]);

    // Re-saving and reloading is lossless.
    let json2 = project_to_json(&project).unwrap();
    let restored = project_from_json(&json2).unwrap();
    assert_eq!(restored, project);
}

#[test]
fn text_animation_total_duration() {
    let anim = TextAnimation {
        kind: TextAnimKind::Typewriter,
        duration: 0.5,
        stagger: 0.1,
    };
    assert!(approx(anim.total_duration(1), 0.5));
    assert!(approx(anim.total_duration(6), 1.0));
    let wave = TextAnimation {
        kind: TextAnimKind::Wave,
        duration: 2.0,
        stagger: 0.1,
    };
    assert!(approx(wave.total_duration(10), 2.0));
    assert!(approx(TextAnimation::default().total_duration(10), 0.0));
}
