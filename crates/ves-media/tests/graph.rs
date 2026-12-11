use ves_core::*;
use ves_media::*;

fn sample_project() -> Project {
    let mut editor = Editor::new(Project::new("t", 1920, 1080, 30.0));
    let video = editor.add_media("a.mp4", MediaKind::Video, 20.0, 1920, 1080, 30.0, true);
    let overlay = editor.add_media("b.mp4", MediaKind::Video, 20.0, 1280, 720, 30.0, false);
    let music = editor.add_media("m.mp3", MediaKind::Audio, 30.0, 0, 0, 0.0, true);
    let v1 = editor.project.tracks[0].id;
    let v2 = editor.project.tracks[1].id;
    let a1 = editor.project.tracks[2].id;
    // V1: clip from 5s..15s of a.mp4 placed at 0 (a cut).
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: video,
                timeline_start: 0.0,
                source_in: 5.0,
                duration: 10.0,
            },
        )
        .unwrap();
    // V2: overlay at 3s..7s with 50% opacity.
    let ov = editor
        .add_clip(
            v2,
            NewClip {
                media_id: overlay,
                timeline_start: 3.0,
                source_in: 0.0,
                duration: 4.0,
            },
        )
        .unwrap();
    editor.set_clip_props(v2, ov, 1.0, 0.5).unwrap();
    // A1: music from 2s.
    editor
        .add_clip(
            a1,
            NewClip {
                media_id: music,
                timeline_start: 2.0,
                source_in: 0.0,
                duration: 8.0,
            },
        )
        .unwrap();
    editor.project
}

#[test]
fn graph_has_base_overlay_and_mix() {
    let plan = build_export_plan(&sample_project()).unwrap();
    let g = &plan.filter_complex;
    assert!(g.contains("color=c=black:s=1920x1080"), "{g}");
    // Cut applied: trim from 5 to 15.
    assert!(g.contains("trim=start=5:end=15"), "{g}");
    // Overlay clip shifted to its timeline position.
    assert!(g.contains("setpts=PTS-STARTPTS+3/TB"), "{g}");
    assert!(g.contains("enable='between(t,3,7)'"), "{g}");
    // Opacity becomes an alpha multiplier.
    assert!(g.contains("colorchannelmixer=aa=0.5"), "{g}");
    // Two overlays in track order.
    assert_eq!(g.matches("overlay=0:0").count(), 2, "{g}");
    // Audio: video clip audio + music, delayed and mixed.
    assert!(g.contains("adelay=2000:all=1"), "{g}");
    assert!(g.contains("amix=inputs=2"), "{g}");
    assert!(g.contains("[vout]") && g.contains("[aout]"), "{g}");
    assert!((plan.duration - 10.0).abs() < 1e-9);
    assert_eq!(plan.inputs.len(), 3);
}

#[test]
fn preview_video_plan_seeks_and_scales() {
    // t0=5: V1 clip (0..10, source 5..15) is mid-clip, so the input
    // seek must be 5 + 5 = 10 and the remaining length 5. The V2
    // overlay (3..7) has 2s left starting immediately.
    let plan = build_preview_video_plan(&sample_project(), 5.0, PreviewScale::Half).unwrap();
    assert_eq!((plan.width, plan.height), (960, 540));
    assert_eq!(plan.fps, 30.0);
    assert!((plan.duration - 5.0).abs() < 1e-9);
    assert_eq!(plan.inputs.len(), 2);
    assert!(
        (plan.inputs[0].seek - 10.0).abs() < 1e-9,
        "seek {}",
        plan.inputs[0].seek
    );
    assert!(
        (plan.inputs[1].seek - 2.0).abs() < 1e-9,
        "seek {}",
        plan.inputs[1].seek
    );
    let g = &plan.filter_complex;
    assert!(g.contains("color=c=black:s=960x540"), "{g}");
    assert!(g.contains("trim=start=0:end=5"), "{g}");
    assert!(g.contains("enable='between(t,0,2)'"), "{g}");
    assert!(g.contains("format=rgba[vout]"), "{g}");
}

#[test]
fn preview_video_plan_full_scale_and_fps_cap() {
    let mut project = sample_project();
    project.fps = 120.0;
    let plan = build_preview_video_plan(&project, 0.0, PreviewScale::Full).unwrap();
    assert_eq!((plan.width, plan.height), (1920, 1080));
    assert_eq!(plan.fps, 60.0, "preview fps is capped at 60");
}

#[test]
fn preview_audio_plan_mixes_from_t0() {
    // t0=5: A1 music (2..10) contributes from rel 0 with 5s left; the
    // V1 clip audio (0..10) also contributes. Both seek into source.
    let plan = build_preview_audio_plan(&sample_project(), 5.0, 48000).unwrap();
    assert_eq!(plan.sample_rate, 48000);
    assert!((plan.duration - 5.0).abs() < 1e-9);
    assert_eq!(plan.inputs.len(), 2);
    let g = &plan.filter_complex;
    assert!(g.contains("aresample=48000"), "{g}");
    assert!(g.contains("amix=inputs=2"), "{g}");
    assert!(g.contains("[aout]"), "{g}");
    // Music clip: source_in 0 + (5-2) = 3.
    assert!(plan.inputs.iter().any(|i| (i.seek - 3.0).abs() < 1e-9));
}

#[test]
fn preview_plans_handle_empty_tail() {
    // Past every clip: video falls back to a lavfi black source and
    // audio to lavfi silence, both still producing a stream.
    let v = build_preview_video_plan(&sample_project(), 10.0, PreviewScale::Quarter).unwrap();
    assert_eq!(v.inputs.len(), 1);
    assert!(v.inputs[0].lavfi.is_some());
    let a = build_preview_audio_plan(&sample_project(), 10.0, 44100).unwrap();
    assert_eq!(a.inputs.len(), 1);
    assert!(a.inputs[0].lavfi.is_some());
    assert!(
        a.filter_complex.contains("atrim=end=0"),
        "{}",
        a.filter_complex
    );
}

#[test]
fn silent_project_gets_silence() {
    let mut editor = Editor::new(Project::new("t", 1280, 720, 30.0));
    let img = editor.add_media("p.png", MediaKind::Image, 0.0, 800, 600, 0.0, false);
    let v1 = editor.project.tracks[0].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: img,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 5.0,
            },
        )
        .unwrap();
    let plan = build_export_plan(&editor.project).unwrap();
    assert!(
        plan.filter_complex.contains("anullsrc"),
        "{}",
        plan.filter_complex
    );
    assert!(plan.inputs[0].loop_image);
}

#[test]
fn empty_project_is_an_error() {
    let project = Project::new("t", 1920, 1080, 30.0);
    assert!(matches!(
        build_export_plan(&project),
        Err(MediaError::EmptyProject)
    ));
}

#[test]
fn hidden_tracks_are_excluded() {
    let mut project = sample_project();
    project.tracks[1].hidden = true;
    let plan = build_export_plan(&project).unwrap();
    assert_eq!(plan.filter_complex.matches("overlay=0:0").count(), 1);
    assert_eq!(plan.inputs.len(), 2);
}

#[test]
fn encoder_parsing_and_pick() {
    let text = "Encoders:\n V..... = Video\n ------\n V....D libx264              libx264 H.264\n V..... h264_nvenc           NVIDIA NVENC\n A..... aac                  AAC\n";
    let available = parse_encoders(text);
    assert!(available.contains("libx264"));
    assert!(available.contains("h264_nvenc"));
    // NVENC preferred over libx264 when QSV is absent.
    assert_eq!(
        pick_encoder(&available, None).as_deref(),
        Some("h264_nvenc")
    );
    // Explicit request wins.
    assert_eq!(
        pick_encoder(&available, Some("libx264")).as_deref(),
        Some("libx264")
    );
    // Unavailable request falls back to preference order.
    assert_eq!(
        pick_encoder(&available, Some("h264_qsv")).as_deref(),
        Some("h264_nvenc")
    );
}

#[test]
fn probe_json_parsing() {
    let json = r#"{
      "streams": [
        {"codec_type":"video","width":1920,"height":1080,"avg_frame_rate":"30000/1001","duration":"12.5"},
        {"codec_type":"audio","duration":"12.4"}
      ],
      "format": {"duration": "12.5"}
    }"#;
    let info = parse_probe_json(json).unwrap();
    assert_eq!(info.kind, MediaKind::Video);
    assert_eq!(info.width, 1920);
    assert!((info.fps - 29.97).abs() < 0.01);
    assert!(info.has_audio);
    assert!((info.duration - 12.5).abs() < 1e-9);

    let image_json = r#"{
      "streams": [{"codec_type":"video","width":800,"height":600,"avg_frame_rate":"25/1"}],
      "format": {}
    }"#;
    let info = parse_probe_json(image_json).unwrap();
    assert_eq!(info.kind, MediaKind::Image);
    assert_eq!(info.duration, 0.0);
}

#[test]
fn peaks_computation() {
    let mut bytes = Vec::new();
    for s in [0.1f32, -0.9, 0.2, 0.3, -0.4, 0.05] {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    let peaks = peaks_from_f32le(&bytes, 3);
    assert_eq!(peaks.len(), 3);
    assert!((peaks[0] - 0.9).abs() < 1e-6);
    assert!((peaks[1] - 0.3).abs() < 1e-6);
    assert!((peaks[2] - 0.4).abs() < 1e-6);
    assert_eq!(peaks_from_f32le(&[], 4), vec![0.0; 4]);
}
