//! Phase 2 model tests: keyframes, speed, text clips, transitions,
//! effects, fades, markers, track/project editing, and v0.2.0
//! project-file compatibility.

use ves_core::io::*;
use ves_core::*;

fn editor_with_video() -> (Editor, TrackId, MediaId) {
    let mut editor = Editor::new(Project::new("test", 1920, 1080, 30.0));
    let media = editor.add_media("clip.mp4", MediaKind::Video, 60.0, 1920, 1080, 30.0, true);
    let v1 = editor.project.tracks[0].id;
    (editor, v1, media)
}

fn add(editor: &mut Editor, track: TrackId, media: MediaId, start: f64, dur: f64) -> ClipId {
    editor
        .add_clip(
            track,
            NewClip {
                media_id: media,
                timeline_start: start,
                source_in: 0.0,
                duration: dur,
            },
        )
        .unwrap()
}

fn clip_of<'a>(editor: &'a Editor, track: TrackId, clip: ClipId) -> &'a Clip {
    editor.project.track(track).unwrap().clip(clip).unwrap()
}

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

// ---------- keyframe evaluation ----------

#[test]
fn keyframe_linear_interpolation_and_bounds() {
    let kfs = vec![
        Keyframe {
            t: 0.0,
            v: 0.0,
            interp: Interp::Linear,
        },
        Keyframe {
            t: 10.0,
            v: 100.0,
            interp: Interp::Linear,
        },
    ];
    assert!(approx(eval_keyframes(&kfs, -5.0, 42.0), 0.0)); // before first
    assert!(approx(eval_keyframes(&kfs, 0.0, 42.0), 0.0));
    assert!(approx(eval_keyframes(&kfs, 5.0, 42.0), 50.0));
    assert!(approx(eval_keyframes(&kfs, 2.5, 42.0), 25.0));
    assert!(approx(eval_keyframes(&kfs, 10.0, 42.0), 100.0));
    assert!(approx(eval_keyframes(&kfs, 15.0, 42.0), 100.0)); // after last
                                                              // No keyframes: the static value wins.
    assert!(approx(eval_keyframes(&[], 3.0, 42.0), 42.0));
}

#[test]
fn keyframe_hold_and_smooth_interpolation() {
    let hold = vec![
        Keyframe {
            t: 0.0,
            v: 10.0,
            interp: Interp::Hold,
        },
        Keyframe {
            t: 5.0,
            v: 20.0,
            interp: Interp::Linear,
        },
    ];
    assert!(approx(eval_keyframes(&hold, 2.5, 0.0), 10.0));
    assert!(approx(eval_keyframes(&hold, 4.999, 0.0), 10.0));
    assert!(approx(eval_keyframes(&hold, 5.0, 0.0), 20.0));

    let smooth = vec![
        Keyframe {
            t: 0.0,
            v: 0.0,
            interp: Interp::Smooth,
        },
        Keyframe {
            t: 10.0,
            v: 100.0,
            interp: Interp::Linear,
        },
    ];
    // smoothstep(0.5) = 0.5, smoothstep(0.25) = 0.15625.
    assert!(approx(eval_keyframes(&smooth, 5.0, 0.0), 50.0));
    assert!(approx(eval_keyframes(&smooth, 2.5, 0.0), 15.625));
    assert!(approx(eval_keyframes(&smooth, 7.5, 0.0), 84.375));
}

#[test]
fn keyframe_editor_ops_and_transform_at() {
    let (mut editor, v1, media) = editor_with_video();
    let clip = add(&mut editor, v1, media, 2.0, 10.0);
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 0.0, -100.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 10.0, 100.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Volume, 0.0, 0.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Volume, 10.0, 1.0, Interp::Linear)
        .unwrap();
    let c = clip_of(&editor, v1, clip);
    // Timeline t=7 is clip-relative 5: halfway.
    assert!(approx(c.transform_at(7.0).x, 0.0));
    assert!(approx(c.transform_at(2.0).x, -100.0));
    assert!(approx(c.volume_at(7.0), 0.5));
    // Properties without keyframes fall back to the static transform.
    assert!(approx(c.transform_at(7.0).opacity, 1.0));

    // Setting the same time replaces instead of duplicating.
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 10.0, 50.0, Interp::Hold)
        .unwrap();
    let c = clip_of(&editor, v1, clip);
    assert_eq!(c.keyframes.pos_x.len(), 2);
    assert!(approx(c.transform_at(7.0).x, -25.0));

    // Out-of-clip keyframe times are rejected.
    assert!(editor
        .set_keyframe(clip, KeyframeProp::PosX, 11.0, 0.0, Interp::Linear)
        .is_err());
    assert!(editor
        .set_keyframe(clip, KeyframeProp::PosX, -1.0, 0.0, Interp::Linear)
        .is_err());

    // Remove and clear.
    editor
        .remove_keyframe(clip, KeyframeProp::PosX, 10.0)
        .unwrap();
    assert!(editor
        .remove_keyframe(clip, KeyframeProp::PosX, 10.0)
        .is_err());
    editor.clear_keyframes(clip, KeyframeProp::Volume).unwrap();
    let c = clip_of(&editor, v1, clip);
    assert!(c.keyframes.volume.is_empty());
    assert!(approx(c.volume_at(7.0), 1.0)); // static volume again

    // Undo restores the cleared volume keyframes.
    editor.undo().unwrap();
    assert_eq!(clip_of(&editor, v1, clip).keyframes.volume.len(), 2);
}

#[test]
fn split_shifts_right_keyframes_and_bakes_cut_value() {
    let (mut editor, v1, media) = editor_with_video();
    let clip = add(&mut editor, v1, media, 0.0, 10.0);
    editor
        .set_keyframe(clip, KeyframeProp::Opacity, 0.0, 0.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Opacity, 10.0, 1.0, Interp::Linear)
        .unwrap();
    let right = editor.split_clip(v1, clip, 4.0).unwrap();

    let left = clip_of(&editor, v1, clip);
    assert_eq!(left.keyframes.opacity.len(), 2);
    assert!(approx(left.keyframes.opacity[1].t, 4.0));
    assert!(approx(left.keyframes.opacity[1].v, 0.4));
    assert!(approx(left.transform_at(2.0).opacity, 0.2));

    let right_clip = clip_of(&editor, v1, right);
    assert_eq!(right_clip.keyframes.opacity.len(), 2);
    assert!(approx(right_clip.keyframes.opacity[0].t, 0.0));
    assert!(approx(right_clip.keyframes.opacity[0].v, 0.4));
    assert!(approx(right_clip.keyframes.opacity[1].t, 6.0));
    assert!(approx(right_clip.keyframes.opacity[1].v, 1.0));
    // Animation is continuous across the cut.
    assert!(approx(right_clip.transform_at(4.0).opacity, 0.4));
    assert!(approx(right_clip.transform_at(7.0).opacity, 0.7));

    // Undo restores the unsplit keyframes exactly.
    editor.undo().unwrap();
    let restored = clip_of(&editor, v1, clip);
    assert_eq!(restored.keyframes.opacity.len(), 2);
    assert!(approx(restored.keyframes.opacity[1].t, 10.0));
}

#[test]
fn trim_head_shifts_keyframes_with_content() {
    let (mut editor, v1, media) = editor_with_video();
    let clip = add(&mut editor, v1, media, 0.0, 10.0);
    editor
        .set_keyframe(clip, KeyframeProp::PosY, 0.0, 0.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosY, 10.0, 100.0, Interp::Linear)
        .unwrap();
    editor.trim_head(v1, clip, 4.0).unwrap();
    let c = clip_of(&editor, v1, clip);
    assert!(approx(c.duration, 6.0));
    // The keyframe that was at relative 10 (value 100) is now at 6,
    // and relative 0 holds the value the animation had at t=4 (40).
    assert!(approx(c.transform_at(4.0).y, 40.0));
    assert!(approx(c.transform_at(7.0).y, 70.0));
    assert!(approx(c.transform_at(10.0).y, 100.0));
}

// ---------- speed ----------

#[test]
fn speed_split_maps_source_time() {
    let (mut editor, v1, media) = editor_with_video();
    let clip = editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 10.0,
                duration: 16.0,
            },
        )
        .unwrap();
    editor.set_speed(clip, 2.0).unwrap();
    let c = clip_of(&editor, v1, clip);
    assert!(approx(c.duration, 8.0));
    assert!(approx(c.source_out(), 26.0));

    let right = editor.split_clip(v1, clip, 3.0).unwrap();
    let right_clip = clip_of(&editor, v1, right);
    // 10 + 3 * 2 = 16.
    assert!(approx(right_clip.source_in, 16.0));
    assert!(approx(right_clip.duration, 5.0));
    assert!(approx(right_clip.source_out(), 26.0));
    assert!(approx(right_clip.source_time_at(4.0), 18.0));
}

#[test]
fn set_speed_halves_duration_and_rejects_overlap() {
    let (mut editor, v1, media) = editor_with_video();
    let a = add(&mut editor, v1, media, 0.0, 10.0);
    add(&mut editor, v1, media, 10.0, 10.0);
    // Slowing down would double A's duration into B: rejected.
    assert!(matches!(
        editor.set_speed(a, 0.5),
        Err(EditError::Overlap { .. })
    ));
    // Speeding up halves the duration, source range preserved.
    editor.set_speed(a, 2.0).unwrap();
    let c = clip_of(&editor, v1, a);
    assert!(approx(c.duration, 5.0));
    assert!(approx(c.source_out(), 10.0));
    // Out-of-range speeds are rejected.
    assert!(editor.set_speed(a, 5.0).is_err());
    assert!(editor.set_speed(a, 0.1).is_err());
    // Undo restores speed and duration.
    editor.undo().unwrap();
    let c = clip_of(&editor, v1, a);
    assert!(approx(c.speed, 1.0));
    assert!(approx(c.duration, 10.0));
}

#[test]
fn trim_head_with_speed_moves_source_by_delta_times_speed() {
    let (mut editor, v1, media) = editor_with_video();
    let clip = editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 10.0,
                duration: 16.0,
            },
        )
        .unwrap();
    editor.set_speed(clip, 2.0).unwrap(); // duration 8
    editor.trim_head(v1, clip, 2.0).unwrap();
    let c = clip_of(&editor, v1, clip);
    assert!(approx(c.source_in, 14.0)); // 10 + 2*2
    assert!(approx(c.duration, 6.0));
    assert!(approx(c.source_out(), 26.0));
}

// ---------- legacy compatibility ----------

#[test]
fn legacy_v020_project_json_loads_with_defaults() {
    // A .vesproj as written by v0.2.0: flat `media_id` / `opacity`
    // on clips, no Phase 2 fields anywhere.
    let json = r#"{
      "name": "old",
      "width": 1920,
      "height": 1080,
      "fps": 30.0,
      "media": [
        {"id": 1, "path": "clip.mp4", "kind": "Video", "duration": 60.0,
         "width": 1920, "height": 1080, "fps": 30.0, "has_audio": true}
      ],
      "tracks": [
        {"id": 2, "kind": "Video", "name": "V1",
         "clips": [
           {"id": 3, "media_id": 1, "timeline_start": 1.5, "source_in": 2.0,
            "duration": 4.25, "volume": 0.5, "opacity": 0.75}
         ],
         "locked": false, "muted": false, "hidden": false}
      ],
      "next_id": 4
    }"#;
    let project = project_from_json(json).unwrap();
    assert_eq!(project.tracks.len(), 1);
    let track = &project.tracks[0];
    assert!(approx(track.volume, 1.0));
    assert!(approx(track.pan, 0.0));
    assert!(!track.solo);
    let clip = &track.clips[0];
    assert_eq!(clip.media_id(), Some(MediaId(1)));
    assert!(!clip.is_text());
    assert!(approx(clip.timeline_start, 1.5));
    assert!(approx(clip.duration, 4.25));
    assert!(approx(clip.volume, 0.5));
    assert!(approx(clip.transform.opacity, 0.75)); // migrated
    assert!(approx(clip.transform.x, 0.0));
    assert!(approx(clip.transform.scale, 1.0));
    assert!(approx(clip.speed, 1.0));
    assert!(approx(clip.source_out(), 6.25));
    assert!(approx(clip.source_time_at(2.5), 3.0));
    assert!(clip.keyframes.is_empty());
    assert!(clip.effects.is_identity());
    assert!(approx(clip.audio_fade_in, 0.0));
    assert!(project.transitions.is_empty());
    assert!(project.markers.is_empty());
    assert!(approx(project.duration(), 5.75));

    // Re-saving in the new format and reloading is lossless.
    let json2 = project_to_json(&project).unwrap();
    let restored = project_from_json(&json2).unwrap();
    assert_eq!(restored, project);
}

// ---------- tracks ----------

#[test]
fn add_and_remove_tracks() {
    let (mut editor, v1, media) = editor_with_video();
    let v3 = editor.add_track(TrackKind::Video).unwrap();
    // New video track goes right after V2 (compositing on top).
    let names: Vec<&str> = editor
        .project
        .tracks
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names, vec!["V1", "V2", "V3", "A1", "A2"]);
    assert_eq!(editor.project.tracks[2].id, v3);
    let a3 = editor.add_track(TrackKind::Audio).unwrap();
    assert_eq!(editor.project.track(a3).unwrap().name, "A3");

    // Removing an empty track works and undoes cleanly.
    editor.remove_track(v3).unwrap();
    assert!(editor.project.track(v3).is_none());
    editor.undo().unwrap();
    assert_eq!(editor.project.tracks[2].id, v3);

    // A track with clips cannot be removed.
    add(&mut editor, v1, media, 0.0, 5.0);
    assert!(matches!(
        editor.remove_track(v1),
        Err(EditError::TrackNotEmpty(_))
    ));
}

#[test]
fn set_track_audio_clamps_and_solo_suppresses() {
    let (mut editor, v1, media) = editor_with_video();
    let a1 = editor.project.tracks[2].id;
    let a2 = editor.project.tracks[3].id;
    let audio = editor.add_media("song.mp3", MediaKind::Audio, 30.0, 0, 0, 0.0, true);
    add(&mut editor, a1, audio, 0.0, 5.0);
    add(&mut editor, a2, audio, 0.0, 5.0);
    add(&mut editor, v1, media, 0.0, 5.0);

    editor.set_track_audio(a1, 2.0, -3.0, false, false).unwrap();
    let t = editor.project.track(a1).unwrap();
    assert!(approx(t.volume, 1.5)); // clamped to MAX_TRACK_VOLUME
    assert!(approx(t.pan, -1.0));

    // Soloing A1 silences A2 in evaluation but not the video track.
    editor.set_track_audio(a1, 1.0, 0.0, false, true).unwrap();
    let eval = evaluate(&editor.project, 1.0);
    assert!(eval
        .iter()
        .find(|e| e.track_id == a1)
        .unwrap()
        .clip
        .is_some());
    assert!(eval
        .iter()
        .find(|e| e.track_id == a2)
        .unwrap()
        .clip
        .is_none());
    assert!(eval
        .iter()
        .find(|e| e.track_id == v1)
        .unwrap()
        .clip
        .is_some());
    let a1_eval = eval.iter().find(|e| e.track_id == a1).unwrap();
    assert!(a1_eval.solo);
}

// ---------- text clips ----------

#[test]
fn text_clip_lifecycle() {
    let (mut editor, v1, _media) = editor_with_video();
    let a1 = editor.project.tracks[2].id;
    let props = TextProps::new("こんにちは");
    // Text on an audio track is rejected.
    assert!(matches!(
        editor.add_text_clip(a1, 0.0, 3.0, props.clone()),
        Err(EditError::KindMismatch)
    ));
    let clip = editor.add_text_clip(v1, 1.0, 3.0, props).unwrap();
    let c = clip_of(&editor, v1, clip);
    assert!(c.is_text());
    assert_eq!(c.media_id(), None);
    assert!(approx(c.source_in, 0.0));
    assert!(approx(c.speed, 1.0));
    assert_eq!(c.text_props().unwrap().text, "こんにちは");

    // Evaluation carries the text props and no media id.
    let eval = evaluate(&editor.project, 2.0);
    let shown = eval
        .iter()
        .find(|e| e.track_id == v1)
        .unwrap()
        .clip
        .as_ref()
        .unwrap();
    assert_eq!(shown.media_id, None);
    match &shown.kind {
        ClipKind::Text(p) => assert_eq!(p.text, "こんにちは"),
        other => panic!("expected text kind, got {other:?}"),
    }

    // Props update + speed rejection + split keeps source_in = 0.
    let mut updated = TextProps::new("タイトル");
    updated.font_size = 72.0;
    editor.set_text_props(clip, updated).unwrap();
    assert!(approx(
        clip_of(&editor, v1, clip).text_props().unwrap().font_size,
        72.0
    ));
    assert!(editor.set_speed(clip, 2.0).is_err());
    let right = editor.split_clip(v1, clip, 2.0).unwrap();
    assert!(approx(clip_of(&editor, v1, right).source_in, 0.0));
    assert!(clip_of(&editor, v1, right).is_text());
}

// ---------- transitions ----------

#[test]
fn transition_add_replace_and_prune() {
    let (mut editor, v1, media) = editor_with_video();
    add(&mut editor, v1, media, 0.0, 5.0);
    let b = add(&mut editor, v1, media, 5.0, 5.0);

    // No adjacent pair at 3.0: rejected.
    assert!(editor
        .add_transition(v1, 3.0, 1.0, TransitionKind::Dissolve)
        .is_err());
    // Too long for the neighbours (2 * min(5,5) = 10): rejected.
    assert!(editor
        .add_transition(v1, 5.0, 11.0, TransitionKind::Dissolve)
        .is_err());

    let id = editor
        .add_transition(v1, 5.0, 1.0, TransitionKind::Dissolve)
        .unwrap();
    assert_eq!(editor.project.transitions.len(), 1);
    // Window is centred on the cut: [4.5, 5.5).
    assert!(editor.project.transition_at(v1, 5.0).is_some());
    assert!(editor.project.transition_at(v1, 4.6).is_some());
    assert!(editor.project.transition_at(v1, 4.4).is_none());
    let tr = editor.project.transition(id).unwrap();
    assert!(approx(tr.progress_at(5.0).unwrap(), 0.5));
    assert!(approx(tr.progress_at(4.5).unwrap(), 0.0));

    // Adding again at the same cut replaces (same id, new kind).
    let id2 = editor
        .add_transition(v1, 5.0, 2.0, TransitionKind::WipeLeft)
        .unwrap();
    assert_eq!(id2, id);
    assert_eq!(editor.project.transitions.len(), 1);
    assert_eq!(
        editor.project.transition(id).unwrap().kind,
        TransitionKind::WipeLeft
    );

    // Removing the neighbouring clip prunes the transition; undo
    // brings both back.
    editor.remove_clip(v1, b).unwrap();
    assert!(editor.project.transitions.is_empty());
    editor.undo().unwrap();
    assert_eq!(editor.project.transitions.len(), 1);
    assert!(editor.project.track(v1).unwrap().clip(b).is_some());

    // Explicit removal + undo.
    editor.remove_transition(id).unwrap();
    assert!(editor.project.transitions.is_empty());
    editor.undo().unwrap();
    assert_eq!(editor.project.transitions.len(), 1);
}

#[test]
fn ripple_delete_shifts_surviving_transition() {
    let (mut editor, v1, media) = editor_with_video();
    add(&mut editor, v1, media, 0.0, 3.0);
    let b = add(&mut editor, v1, media, 3.0, 2.0);
    add(&mut editor, v1, media, 5.0, 4.0);
    add(&mut editor, v1, media, 9.0, 3.0);
    let tr = editor
        .add_transition(v1, 9.0, 1.0, TransitionKind::Dissolve)
        .unwrap();
    editor.ripple_delete(v1, b).unwrap();
    // The 9.0 cut (between the two shifted clips) moved to 7.0.
    assert!(approx(editor.project.transition(tr).unwrap().cut_time, 7.0));
    editor.undo().unwrap();
    assert!(approx(editor.project.transition(tr).unwrap().cut_time, 9.0));
}

// ---------- effects & fades ----------

#[test]
fn effects_clamp_and_identity() {
    let (mut editor, v1, media) = editor_with_video();
    let clip = add(&mut editor, v1, media, 0.0, 5.0);
    assert!(clip_of(&editor, v1, clip).effects.is_identity());
    let fx = Effects {
        brightness: 5.0,
        contrast: -1.0,
        blur: 100.0,
        flip_h: true,
        crop: Crop {
            left: -4.0,
            ..Crop::default()
        },
        ..Effects::default()
    };
    editor.set_effects(clip, fx).unwrap();
    let stored = clip_of(&editor, v1, clip).effects.clone();
    assert!(approx(stored.brightness, 1.0));
    assert!(approx(stored.contrast, 0.0));
    assert!(approx(stored.blur, 50.0));
    assert!(approx(stored.crop.left, 0.0));
    assert!(stored.flip_h);
    assert!(!stored.is_identity());
    editor.undo().unwrap();
    assert!(clip_of(&editor, v1, clip).effects.is_identity());
}

#[test]
fn audio_fades_clamp_and_gain() {
    let (mut editor, v1, media) = editor_with_video();
    let clip = add(&mut editor, v1, media, 0.0, 8.0);
    editor.set_audio_fades(clip, 10.0, 10.0).unwrap();
    let c = clip_of(&editor, v1, clip);
    assert!(approx(c.audio_fade_in, 4.0)); // duration/2
    assert!(approx(c.audio_fade_out, 4.0));
    assert!(approx(c.fade_gain_at(0.0), 0.0));
    assert!(approx(c.fade_gain_at(2.0), 0.5));
    assert!(approx(c.fade_gain_at(4.0), 1.0));
    assert!(approx(c.fade_gain_at(7.0), 0.25));
    // Split: left keeps the fade-in, right keeps the fade-out.
    let right = editor.split_clip(v1, clip, 4.0).unwrap();
    let left = clip_of(&editor, v1, clip);
    assert!(approx(left.audio_fade_in, 2.0)); // clamped to 4/2
    assert!(approx(left.audio_fade_out, 0.0));
    let right_clip = clip_of(&editor, v1, right);
    assert!(approx(right_clip.audio_fade_in, 0.0));
    assert!(approx(right_clip.audio_fade_out, 2.0));
}

// ---------- markers & project settings ----------

#[test]
fn markers_stay_sorted() {
    let (mut editor, _v1, _media) = editor_with_video();
    editor.add_marker(5.0, "c").unwrap();
    editor.add_marker(1.0, "a").unwrap();
    let index = editor.add_marker(3.0, "b").unwrap();
    assert_eq!(index, 1);
    let names: Vec<&str> = editor
        .project
        .markers
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    assert_eq!(names, vec!["a", "b", "c"]);
    editor.rename_marker(0, "start").unwrap();
    assert_eq!(editor.project.markers[0].name, "start");
    editor.remove_marker_at(3.0).unwrap();
    assert_eq!(editor.project.markers.len(), 2);
    assert!(editor.remove_marker_at(3.0).is_err());
    editor.undo().unwrap();
    assert_eq!(editor.project.markers.len(), 3);
}

#[test]
fn project_settings_change_and_presets() {
    let (mut editor, _v1, _media) = editor_with_video();
    assert!(RESOLUTION_PRESETS.contains(&(1080, 1920)));
    assert!(FPS_PRESETS.contains(&24.0));
    editor.set_project_settings(1280, 720, 24.0).unwrap();
    assert_eq!(editor.project.width, 1280);
    assert!(approx(editor.project.fps, 24.0));
    assert!(editor.set_project_settings(0, 720, 24.0).is_err());
    editor.undo().unwrap();
    assert_eq!(editor.project.width, 1920);
}

// ---------- eval carries Phase 2 state ----------

#[test]
fn eval_includes_transform_speed_effects_and_fades() {
    let (mut editor, v1, media) = editor_with_video();
    let clip = add(&mut editor, v1, media, 0.0, 10.0);
    editor
        .set_transform(
            clip,
            Transform {
                x: 10.0,
                y: -5.0,
                scale: 1.5,
                rotation_deg: 30.0,
                opacity: 0.8,
            },
        )
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Opacity, 0.0, 0.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Opacity, 10.0, 1.0, Interp::Linear)
        .unwrap();
    let fx = Effects {
        saturation: 1.5,
        ..Effects::default()
    };
    editor.set_effects(clip, fx).unwrap();
    editor.set_audio_fades(clip, 2.0, 0.0).unwrap();

    let eval = evaluate(&editor.project, 1.0);
    let shown = eval
        .iter()
        .find(|e| e.track_id == v1)
        .unwrap()
        .clip
        .as_ref()
        .unwrap();
    assert!(approx(shown.transform.x, 10.0));
    assert!(approx(shown.transform.scale, 1.5));
    assert!(approx(shown.opacity, 0.1)); // keyframed, overrides static 0.8
    assert!(approx(shown.speed, 1.0));
    assert!(approx(shown.effects.saturation, 1.5));
    assert!(approx(shown.audio_fade_in, 2.0));
    assert!(approx(shown.fade_gain, 0.5));
    assert_eq!(shown.media_id, Some(media));
}

// ---------- undo/redo over Phase 2 operations ----------

fn same_phase2_state(a: &Project, b: &Project) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.fps == b.fps
        && a.media == b.media
        && a.tracks == b.tracks
        && a.transitions == b.transitions
        && a.markers == b.markers
}

#[test]
fn undo_redo_round_trip_phase2_ops() {
    let (mut editor, v1, media) = editor_with_video();
    let a = add(&mut editor, v1, media, 0.0, 6.0);
    add(&mut editor, v1, media, 6.0, 6.0);
    editor.add_track(TrackKind::Video).unwrap();
    editor
        .set_keyframe(a, KeyframeProp::Scale, 0.0, 1.0, Interp::Smooth)
        .unwrap();
    editor
        .set_keyframe(a, KeyframeProp::Scale, 6.0, 2.0, Interp::Linear)
        .unwrap();
    editor
        .add_transition(v1, 6.0, 1.0, TransitionKind::FadeBlack)
        .unwrap();
    editor.add_marker(3.0, "mid").unwrap();
    editor.set_speed(a, 1.5).unwrap();
    editor.set_audio_fades(a, 1.0, 1.0).unwrap();
    editor.set_project_settings(3840, 2160, 60.0).unwrap();
    let snapshot = editor.project.clone();

    while editor.undo().unwrap() {}
    assert!(editor.project.track(v1).unwrap().clips.is_empty());
    assert!(editor.project.transitions.is_empty());
    assert!(editor.project.markers.is_empty());
    assert_eq!(editor.project.width, 1920);
    while editor.redo().unwrap() {}
    assert!(same_phase2_state(&editor.project, &snapshot));
}

#[test]
fn phase2_project_json_round_trip() {
    let (mut editor, v1, media) = editor_with_video();
    let a = add(&mut editor, v1, media, 0.0, 6.0);
    add(&mut editor, v1, media, 6.0, 6.0);
    editor
        .set_keyframe(a, KeyframeProp::PosX, 1.0, 42.0, Interp::Smooth)
        .unwrap();
    editor
        .add_transition(v1, 6.0, 1.5, TransitionKind::WipeRight)
        .unwrap();
    editor
        .add_text_clip(v1, 12.0, 2.0, TextProps::new("END"))
        .unwrap();
    editor.add_marker(6.0, "cut").unwrap();
    let json = project_to_json(&editor.project).unwrap();
    let restored = project_from_json(&json).unwrap();
    assert_eq!(restored, editor.project);
}
