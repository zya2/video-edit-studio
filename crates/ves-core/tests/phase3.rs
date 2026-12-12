//! Phase 3 core tests: proxy fields + old-project JSON compatibility,
//! subtitle track creation (single undo step), SRT import/export
//! through the model.

use ves_core::io::{project_from_json, project_to_json};
use ves_core::*;

fn seg(start: f64, end: f64, text: &str) -> SubtitleSegment {
    SubtitleSegment {
        start,
        end,
        text: text.to_string(),
    }
}

#[test]
fn old_project_json_without_phase3_fields_loads() {
    // A v0.3.0 project file: no use_proxies, no proxy_path.
    let json = r#"{
      "name": "old",
      "width": 1920,
      "height": 1080,
      "fps": 30.0,
      "media": [{
        "id": 1,
        "path": "a.mp4",
        "kind": "Video",
        "duration": 10.0,
        "width": 1920,
        "height": 1080,
        "fps": 30.0,
        "has_audio": true
      }],
      "tracks": [{
        "id": 2,
        "kind": "Video",
        "name": "V1",
        "clips": [{
          "id": 3,
          "kind": {"Media": 1},
          "timeline_start": 0.0,
          "source_in": 0.0,
          "duration": 5.0,
          "volume": 1.0,
          "transform": {"x": 0.0, "y": 0.0, "scale": 1.0, "rotation_deg": 0.0, "opacity": 1.0},
          "keyframes": {"pos_x": [], "pos_y": [], "scale": [], "rotation": [], "opacity": [], "volume": []},
          "effects": {"brightness": 0.0, "contrast": 1.0, "saturation": 1.0, "temperature": 0.0, "tint": 0.0, "lift": [0,0,0], "gamma": [0,0,0], "gain": [0,0,0], "blur": 0.0, "sharpen": 0.0, "flip_h": false, "flip_v": false, "crop": {"left": 0, "top": 0, "right": 0, "bottom": 0}},
          "speed": 1.0,
          "audio_fade_in": 0.0,
          "audio_fade_out": 0.0
        }],
        "locked": false,
        "muted": false,
        "hidden": false,
        "volume": 1.0,
        "pan": 0.0,
        "solo": false
      }],
      "transitions": [],
      "markers": [],
      "next_id": 4
    }"#;
    let project = project_from_json(json).unwrap();
    assert!(project.use_proxies, "proxies default on for old projects");
    assert_eq!(project.media[0].proxy_path, None);
    assert_eq!(project.duration(), 5.0);
}

#[test]
fn proxy_fields_round_trip_through_json() {
    let mut editor = Editor::new(Project::new("t", 1920, 1080, 30.0));
    let m = editor.add_media("a.mp4", MediaKind::Video, 10.0, 1920, 1080, 30.0, true);
    editor
        .set_media_proxy(m, Some("proxies/proxy-abc-720p.mp4".to_string()))
        .unwrap();
    editor.project.use_proxies = false;
    let json = project_to_json(&editor.project).unwrap();
    let back = project_from_json(&json).unwrap();
    assert!(!back.use_proxies);
    assert_eq!(
        back.media[0].proxy_path.as_deref(),
        Some("proxies/proxy-abc-720p.mp4")
    );
}

#[test]
fn subtitle_track_is_one_undo_step() {
    let mut editor = Editor::new(Project::new("t", 1920, 1080, 30.0));
    let tracks_before = editor.project.tracks.len();
    let (template, transform) = default_subtitle_style(&editor.project);
    let segments = vec![
        seg(0.0, 2.0, "最初"),
        seg(2.0, 4.5, "次"),
        seg(4.4, 6.0, "重なりは調整される"),
    ];
    let (track_id, count) = editor
        .add_subtitle_track("字幕", &segments, &template, transform)
        .unwrap();
    assert_eq!(count, 3);
    assert_eq!(editor.project.tracks.len(), tracks_before + 1);
    let track = editor.project.track(track_id).unwrap();
    assert_eq!(track.kind, TrackKind::Video);
    // New track sits on top of the other video tracks.
    let video_tracks: Vec<_> = editor
        .project
        .tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Video)
        .collect();
    assert_eq!(video_tracks.last().unwrap().id, track_id);
    assert!(track.clips.iter().all(|c| c.is_text()));
    assert_eq!(track.clips[0].text_props().unwrap().text, "最初");
    assert!((track.clips[1].timeline_end() - 4.4).abs() < 1e-9);
    assert!((track.clips[0].transform.y - 1080.0 * 0.40).abs() < 1e-9);

    // One undo removes the whole track; redo restores it with clips.
    assert!(editor.undo().unwrap());
    assert_eq!(editor.project.tracks.len(), tracks_before);
    assert!(editor.project.track(track_id).is_none());
    assert!(editor.redo().unwrap());
    let track = editor.project.track(track_id).unwrap();
    assert_eq!(track.clips.len(), 3);
}

#[test]
fn subtitle_track_rejects_empty_segments() {
    let mut editor = Editor::new(Project::new("t", 1920, 1080, 30.0));
    let (template, transform) = default_subtitle_style(&editor.project);
    assert!(editor
        .add_subtitle_track("字幕", &[seg(0.0, 1.0, "  ")], &template, transform)
        .is_err());
    assert!(editor
        .add_subtitle_track("字幕", &[], &template, transform)
        .is_err());
}

#[test]
fn srt_import_to_track_and_back() {
    let srt =
        "1\n00:00:00,500 --> 00:00:02,000\nこんにちは\n\n2\n00:00:02,500 --> 00:00:04,000\n世界\n";
    let segments = parse_srt(srt);
    let mut editor = Editor::new(Project::new("t", 1920, 1080, 30.0));
    let (template, transform) = default_subtitle_style(&editor.project);
    let (track_id, _) = editor
        .add_subtitle_track("字幕", &segments, &template, transform)
        .unwrap();
    let exported = track_to_srt(editor.project.track(track_id).unwrap());
    let back = parse_srt(&exported);
    assert_eq!(back.len(), 2);
    assert_eq!(back[0].text, "こんにちは");
    assert!((back[0].start - 0.5).abs() < 0.001);
    assert!((back[1].end - 4.0).abs() < 0.001);
}
