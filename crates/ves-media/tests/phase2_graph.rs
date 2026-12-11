//! Phase 2 graph assertions: keyframes, effects, speed, transitions,
//! fades, track volume/pan/solo and telop inputs in the generated
//! filter graphs (pure, no ffmpeg execution).

use ves_core::*;
use ves_media::*;

fn base_editor() -> Editor {
    Editor::new(Project::new("t", 640, 360, 30.0))
}

fn add_video(editor: &mut Editor, path: &str, duration: f64, has_audio: bool) -> MediaId {
    editor.add_media(path, MediaKind::Video, duration, 640, 360, 30.0, has_audio)
}

#[test]
fn effects_appear_in_graph() {
    let mut editor = base_editor();
    let m = add_video(&mut editor, "a.mp4", 20.0, false);
    let v1 = editor.project.tracks[0].id;
    let clip = editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 4.0,
            },
        )
        .unwrap();
    let mut fx = Effects::default();
    fx.brightness = 0.2;
    fx.contrast = 1.2;
    fx.saturation = 1.5;
    fx.temperature = 1000.0;
    fx.tint = 50.0;
    fx.lift = [0.1, 0.0, -0.1];
    fx.gamma = [0.0, 0.2, 0.0];
    fx.gain = [0.0, 0.0, 0.3];
    fx.blur = 3.0;
    fx.sharpen = 1.0;
    fx.flip_h = true;
    fx.crop.left = 10.0;
    editor.set_effects(clip, fx).unwrap();

    let plan = build_export_plan(&editor.project).unwrap();
    let g = &plan.filter_complex;
    assert!(
        g.contains("eq=brightness=0.2:contrast=1.2:saturation=1.5"),
        "{g}"
    );
    assert!(
        g.contains("colorbalance=rs=0.1:gs=0:bs=-0.1:rm=0:gm="),
        "{g}"
    );
    assert!(g.contains("rh=0:gh=0:bh=0.3"), "{g}");
    assert!(g.contains("colortemperature=temperature=7500"), "{g}");
    assert!(g.contains("gblur=sigma=3"), "{g}");
    assert!(g.contains("unsharp=5:5:1:5:5:0"), "{g}");
    assert!(g.contains("hflip"), "{g}");
    assert!(g.contains("crop=w=630:h=360:x=10:y=0"), "{g}");
    // Identity placement keeps the legacy overlay.
    assert!(g.contains("overlay=0:0"), "{g}");
}

#[test]
fn keyframed_transform_and_opacity_in_graph() {
    let mut editor = base_editor();
    let m = add_video(&mut editor, "a.mp4", 20.0, true);
    let v1 = editor.project.tracks[0].id;
    let clip = editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 1.0,
                source_in: 0.0,
                duration: 4.0,
            },
        )
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 0.0, -100.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 4.0, 100.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Scale, 0.0, 0.5, Interp::Smooth)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Scale, 2.0, 1.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Rotation, 0.0, 0.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Rotation, 4.0, 90.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Opacity, 0.0, 0.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Opacity, 1.0, 1.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Volume, 0.0, 0.2, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Volume, 4.0, 1.0, Interp::Linear)
        .unwrap();

    let plan = build_export_plan(&editor.project).unwrap();
    let g = &plan.filter_complex;
    // Animated scale uses eval=frame with a keyframe expression whose
    // times are on the timeline (clip starts at 1).
    assert!(g.contains("scale=w='trunc(max(2,640*("), "{g}");
    assert!(g.contains(":eval=frame"), "{g}");
    assert!(g.contains("if(lt(t,1)"), "{g}");
    // Smoothstep segment present.
    assert!(g.contains("3*((t-1)/2)*((t-1)/2)-2*"), "{g}");
    // Rotation per-frame.
    assert!(g.contains("rotate=angle='("), "{g}");
    assert!(g.contains("*PI/180"), "{g}");
    // Opacity keyframes take the geq alpha path (T variable; geq runs
    // on a 2x2 plane scaled back up with scale2ref).
    assert!(
        g.contains("alphaextract,scale=2:2,geq=lum='255*clip("),
        "{g}"
    );
    assert!(g.contains("scale2ref=w=iw:h=ih"), "{g}");
    assert!(g.contains("alphamerge"), "{g}");
    assert!(g.contains("if(lt(T,1)"), "{g}");
    // Centre-based overlay expression.
    assert!(g.contains("overlay='(W-w)/2+("), "{g}");
    assert!(g.contains("'(H-h)/2+("), "{g}");
    // Volume keyframes evaluate per frame.
    assert!(g.contains("volume='("), "{g}");
    assert!(
        g.contains(")':eval=frame") || g.contains(")*1':eval=frame"),
        "{g}"
    );
    // No pad on the transformed path.
    assert!(!g.contains("force_original_aspect_ratio"), "{g}");
}

#[test]
fn speed_in_graph() {
    let mut editor = base_editor();
    let m = add_video(&mut editor, "a.mp4", 20.0, true);
    let v1 = editor.project.tracks[0].id;
    let clip = editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 8.0,
            },
        )
        .unwrap();
    editor.set_speed(clip, 2.0).unwrap();
    let plan = build_export_plan(&editor.project).unwrap();
    let g = &plan.filter_complex;
    assert!(g.contains("setpts=(PTS-STARTPTS)/2+0/TB"), "{g}");
    assert!(g.contains("trim=start=0:end=8"), "{g}");
    assert!(g.contains("atempo=2"), "{g}");
    assert!((plan.duration - 4.0).abs() < 1e-9);

    // 4x decomposes into two atempo stages; 0.25x likewise.
    editor.set_speed(clip, 4.0).unwrap();
    let g = build_export_plan(&editor.project).unwrap().filter_complex;
    assert_eq!(g.matches("atempo=2").count(), 2, "{g}");
    editor.set_speed(clip, 0.25).unwrap();
    let g = build_export_plan(&editor.project).unwrap().filter_complex;
    assert_eq!(g.matches("atempo=0.5").count(), 2, "{g}");
    assert!(g.contains("setpts=(PTS-STARTPTS)/0.25"), "{g}");
}

#[test]
fn dissolve_transition_in_graph() {
    let mut editor = base_editor();
    let m = add_video(&mut editor, "a.mp4", 20.0, true);
    let v1 = editor.project.tracks[0].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 2.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    editor
        .add_transition(v1, 2.0, 1.0, TransitionKind::Dissolve)
        .unwrap();

    let plan = build_export_plan(&editor.project).unwrap();
    let g = &plan.filter_complex;
    // Window [1.5, 2.5): A display extends to 2.5, B starts at 1.5.
    assert!(g.contains("enable='between(t,0,2.5)'"), "{g}");
    assert!(g.contains("enable='between(t,1.5,4)'"), "{g}");
    // A trims into its handle (source 0..2.5); B has no pre-handle
    // (source_in 0) so it clones its first frame via tpad.
    assert!(g.contains("trim=start=0:end=2.5"), "{g}");
    assert!(
        g.contains("tpad=start_duration=0.5:start_mode=clone"),
        "{g}"
    );
    // B alpha ramps via fade alpha.
    assert!(g.contains("fade=t=in:st=1.5:d=1:alpha=1"), "{g}");
    // Audio crossfade pair.
    assert!(g.contains("afade=t=out:st=1.5:d=1"), "{g}");
    assert!(g.contains("afade=t=in:st=0:d=1"), "{g}");
}

#[test]
fn fade_black_and_wipe_in_graph() {
    let mut editor = base_editor();
    let m = add_video(&mut editor, "a.mp4", 20.0, false);
    let v1 = editor.project.tracks[0].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 2.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    editor
        .add_transition(v1, 2.0, 1.0, TransitionKind::FadeBlack)
        .unwrap();
    let g = build_export_plan(&editor.project).unwrap().filter_complex;
    assert!(g.contains("fade=t=out:st=1.5:d=0.5:alpha=1"), "{g}");
    assert!(g.contains("fade=t=in:st=2:d=0.5:alpha=1"), "{g}");

    editor
        .add_transition(v1, 2.0, 1.0, TransitionKind::WipeLeft)
        .unwrap();
    let g = build_export_plan(&editor.project).unwrap().filter_complex;
    assert!(g.contains("+(W*(1-clip((t-1.5)/1,0,1)))"), "{g}");

    editor
        .add_transition(v1, 2.0, 1.0, TransitionKind::WipeRight)
        .unwrap();
    let g = build_export_plan(&editor.project).unwrap().filter_complex;
    assert!(g.contains("+(-w*(1-clip((t-1.5)/1,0,1)))"), "{g}");
}

#[test]
fn fades_track_volume_pan_solo_in_graph() {
    let mut editor = base_editor();
    let m = add_video(&mut editor, "a.mp4", 20.0, true);
    let music = editor.add_media("m.mp3", MediaKind::Audio, 30.0, 0, 0, 0.0, true);
    let v1 = editor.project.tracks[0].id;
    let a1 = editor.project.tracks[2].id;
    let a2 = editor.project.tracks[3].id;
    let clip = editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 6.0,
            },
        )
        .unwrap();
    editor.set_audio_fades(clip, 1.0, 2.0).unwrap();
    editor.set_track_audio(v1, 0.5, 0.5, false, false).unwrap();
    editor
        .add_clip(
            a1,
            NewClip {
                media_id: music,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 6.0,
            },
        )
        .unwrap();
    editor
        .add_clip(
            a2,
            NewClip {
                media_id: music,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 6.0,
            },
        )
        .unwrap();

    let g = build_export_plan(&editor.project).unwrap().filter_complex;
    assert!(g.contains("afade=t=in:st=0:d=1"), "{g}");
    assert!(g.contains("afade=t=out:st=4:d=2"), "{g}");
    // Track volume 0.5 multiplies clip volume 1.
    assert!(g.contains("volume=0.5"), "{g}");
    // Pan 0.5 → constant-power gains.
    assert!(g.contains("pan=stereo|c0="), "{g}");
    assert!(g.contains("amix=inputs=3"), "{g}");

    // Solo on A1 suppresses A2 (and the video track's audio).
    editor.set_track_audio(a1, 1.0, 0.0, false, true).unwrap();
    let g = build_export_plan(&editor.project).unwrap().filter_complex;
    assert!(g.contains("amix=inputs=1"), "{g}");
    assert!(!g.contains("pan=stereo"), "{g}");
}

#[test]
fn text_clip_plan_inputs() {
    let mut editor = base_editor();
    let v2 = editor.project.tracks[1].id;
    let mut props = TextProps::new("テロップ");
    props.bg_enabled = true;
    editor.add_text_clip(v2, 1.0, 3.0, props).unwrap();

    let plan = build_export_plan(&editor.project).unwrap();
    assert_eq!(plan.text_renders.len(), 1);
    let render = &plan.text_renders[0];
    assert_eq!((render.width, render.height), (640, 360));
    assert!(
        render.path.starts_with(std::env::temp_dir()),
        "{:?}",
        render.path
    );
    assert_eq!(plan.inputs.len(), 1);
    assert!(plan.inputs[0].loop_image);
    assert_eq!(plan.inputs[0].path, render.path);
    assert!(
        plan.filter_complex.contains("enable='between(t,1,4)'"),
        "{}",
        plan.filter_complex
    );

    // Preview plan references the same PNG.
    let pv = build_preview_video_plan(&editor.project, 0.0, PreviewScale::Half).unwrap();
    assert_eq!(pv.text_renders.len(), 1);
    assert_eq!(pv.text_renders[0].path, render.path);
    assert_eq!(pv.inputs[0].path, render.path);
}

#[test]
fn preview_graph_scales_transform_and_origin() {
    let mut editor = base_editor();
    let m = add_video(&mut editor, "a.mp4", 20.0, false);
    let v1 = editor.project.tracks[0].id;
    let clip = editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 2.0,
                source_in: 0.0,
                duration: 4.0,
            },
        )
        .unwrap();
    let mut tr = Transform::default();
    tr.x = 100.0;
    tr.scale = 0.5;
    editor.set_transform(clip, tr).unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 0.0, 100.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 4.0, 300.0, Interp::Linear)
        .unwrap();

    // Half scale, t0=3: keyframe times shift by origin (clip 2..6 →
    // filter -1..3), pixel values halve.
    let plan = build_preview_video_plan(&editor.project, 3.0, PreviewScale::Half).unwrap();
    let g = &plan.filter_complex;
    assert!(g.contains("color=c=black:s=320x180"), "{g}");
    assert!(g.contains("if(lt(t,-1)"), "{g}");
    assert!(g.contains("50+(150-50)"), "{g}");
    // Static scale 0.5 of the 320x180 fit.
    assert!(g.contains("scale=160:90"), "{g}");
    assert!(g.contains("enable='between(t,0,3)'"), "{g}");
}

#[test]
fn preview_seek_into_transition_window() {
    let mut editor = base_editor();
    let m = add_video(&mut editor, "a.mp4", 20.0, true);
    let v1 = editor.project.tracks[0].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 2.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    editor
        .add_transition(v1, 2.0, 1.0, TransitionKind::Dissolve)
        .unwrap();

    // Seek to t0=2.0, the middle of the [1.5, 2.5) window: both clips
    // are active from filter time 0; B's fade start shifts to -0.5
    // (already half-ramped), A ends at filter time 0.5.
    let plan = build_preview_video_plan(&editor.project, 2.0, PreviewScale::Full).unwrap();
    let g = &plan.filter_complex;
    assert!(g.contains("enable='between(t,0,0.5)'"), "{g}");
    assert!(g.contains("enable='between(t,0,2)'"), "{g}");
    assert!(g.contains("fade=t=in:st=-0.5:d=1:alpha=1"), "{g}");
    assert_eq!(plan.inputs.len(), 2);

    // Preview audio folds the crossfade into the volume expression.
    let pa = build_preview_audio_plan(&editor.project, 2.0, 48000).unwrap();
    assert!(
        pa.filter_complex.contains("eval=frame"),
        "{}",
        pa.filter_complex
    );
    assert!(
        pa.filter_complex.contains("clip((t-"),
        "{}",
        pa.filter_complex
    );
}
