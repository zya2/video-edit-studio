//! Phase 3 graph assertions (pure, no ffmpeg execution): proxy path
//! selection in preview vs export graphs, loudnorm stage, telop
//! centre-anchor placement, and whisper JSON → subtitle clips.

use std::path::PathBuf;
use ves_core::*;
use ves_media::*;

fn editor_with_proxy() -> (Editor, PathBuf) {
    // The proxy file must exist for preview resolution to pick it.
    let dir = std::env::temp_dir().join(format!("ves-phase3-graph-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let proxy = dir.join("proxy-720p.mp4");
    std::fs::write(&proxy, b"proxy").unwrap();

    let mut editor = Editor::new(Project::new("t", 1920, 1080, 30.0));
    let m = editor.add_media(
        "original-4k.mp4",
        MediaKind::Video,
        20.0,
        3840,
        2160,
        30.0,
        true,
    );
    editor
        .set_media_proxy(m, Some(proxy.to_string_lossy().into_owned()))
        .unwrap();
    let v1 = editor.project.tracks[0].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 5.0,
            },
        )
        .unwrap();
    (editor, proxy)
}

#[test]
fn preview_graph_uses_proxy_export_graph_uses_original() {
    let (editor, proxy) = editor_with_proxy();

    let pv = build_preview_video_plan(&editor.project, 0.0, PreviewScale::Half).unwrap();
    assert_eq!(pv.inputs.len(), 1);
    assert_eq!(pv.inputs[0].path, proxy, "preview video must use proxy");

    let pa = build_preview_audio_plan(&editor.project, 0.0, 48000).unwrap();
    assert_eq!(pa.inputs[0].path, proxy, "preview audio must use proxy");

    let plan = build_export_plan(&editor.project).unwrap();
    assert_eq!(plan.inputs.len(), 1);
    assert_eq!(
        plan.inputs[0].path,
        PathBuf::from("original-4k.mp4"),
        "export must always use the original"
    );
}

#[test]
fn proxies_off_means_preview_uses_original() {
    let (mut editor, _proxy) = editor_with_proxy();
    editor.project.use_proxies = false;
    let pv = build_preview_video_plan(&editor.project, 0.0, PreviewScale::Half).unwrap();
    assert_eq!(pv.inputs[0].path, PathBuf::from("original-4k.mp4"));
}

#[test]
fn loudnorm_stage_in_export_graph_only_when_enabled() {
    let (editor, _proxy) = editor_with_proxy();
    let plain = build_export_plan(&editor.project).unwrap();
    assert!(
        !plain.filter_complex.contains("loudnorm"),
        "{}",
        plain.filter_complex
    );
    let norm = build_export_plan_with(&editor.project, true).unwrap();
    assert!(
        norm.filter_complex
            .contains("loudnorm=I=-14:TP=-1.5:LRA=11,aresample=48000[aout]"),
        "{}",
        norm.filter_complex
    );
}

#[test]
fn telop_block_is_centre_anchored_in_graph() {
    let mut editor = Editor::new(Project::new("t", 1920, 1080, 30.0));
    let v2 = editor.project.tracks[1].id;
    let mut props = TextProps::new("100%の力: テスト'引用'");
    props.font_size = 64.0;
    editor.add_text_clip(v2, 0.0, 3.0, props).unwrap();

    let plan = build_export_plan(&editor.project).unwrap();
    let render = &plan.text_renders[0];
    // Tight block, not a full-canvas PNG.
    assert!(render.block_width < 1920, "{render:?}");
    assert!(render.block_height < 1080, "{render:?}");
    assert!(render.sequence.is_none());
    // Natural-size scale (no fit+pad) and centre overlay placement.
    let g = &plan.filter_complex;
    assert!(
        g.contains(&format!(
            "scale={}:{}",
            render.block_width, render.block_height
        )),
        "{g}"
    );
    assert!(g.contains("overlay='(W-w)/2+"), "{g}");
    assert!(g.contains("'(H-h)/2+"), "{g}");
    assert!(!g.contains("force_original_aspect_ratio"), "{g}");

    // Preview at half scale halves the block, same centre anchor.
    let pv = build_preview_video_plan(&editor.project, 0.0, PreviewScale::Half).unwrap();
    assert!(
        pv.filter_complex.contains("overlay='(W-w)/2+"),
        "{}",
        pv.filter_complex
    );
    assert_eq!(pv.text_renders[0].path, render.path);
}

#[test]
fn long_telop_wraps_in_render_block() {
    let mut editor = Editor::new(Project::new("t", 1280, 720, 30.0));
    let v2 = editor.project.tracks[1].id;
    let long = "これは折り返しのテストです。".repeat(6);
    let mut props = TextProps::new(long);
    props.font_size = 48.0;
    editor.add_text_clip(v2, 0.0, 3.0, props).unwrap();
    let plan = build_export_plan(&editor.project).unwrap();
    let render = &plan.text_renders[0];
    // Measured wrapping (Phase 5 renderer): the block fits the
    // 0.9-width budget and stacks at least three lines
    // (3 * 48px * 1.4 line spacing = 201.6px).
    assert!(
        render.block_width as f64 <= 1280.0 * 0.9 + 64.0,
        "block {} too wide",
        render.block_width
    );
    assert!(
        render.block_height >= 190,
        "block {} too short for 3 lines",
        render.block_height
    );
}

#[test]
fn whisper_json_to_subtitle_clips() {
    let json = r#"{"transcription":[
      {"offsets":{"from":0,"to":2000},"text":" 最初の字幕です。"},
      {"offsets":{"from":2000,"to":9000},"text":" これはとても長い字幕で、分割されるべき文章です。文字数が多いので複数に分かれます。さらに続きます。"}
    ]}"#;
    let segments = parse_whisper_json(json).unwrap();
    assert_eq!(segments.len(), 2);
    let split = split_long_segments(&segments, DEFAULT_MAX_SUBTITLE_CHARS);
    assert!(split.len() >= 3, "{split:?}");

    let mut editor = Editor::new(Project::new("t", 1920, 1080, 30.0));
    let (template, transform) = default_subtitle_style(&editor.project);
    let (track_id, count) = editor
        .add_subtitle_track("自動字幕", &split, &template, transform)
        .unwrap();
    assert_eq!(count, split.len());
    let track = editor.project.track(track_id).unwrap();
    assert_eq!(
        track.clips[0].text_props().unwrap().text,
        "最初の字幕です。"
    );
    // Clips never overlap and stay inside the segment span.
    for pair in track.clips.windows(2) {
        assert!(pair[0].timeline_end() <= pair[1].timeline_start + 1e-9);
    }
    assert!(track.clips.last().unwrap().timeline_end() <= 9.0 + 1e-9);
}
