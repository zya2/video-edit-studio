//! Phase 2 end-to-end verification with real ffmpeg renders:
//! keyframed motion (red centroid), telop pixels + PNG cache,
//! dissolve midpoint colour, 2x speed duration, brightness effect,
//! keyframed-opacity (geq) timing, preview streaming with keyframes,
//! audio peak meter and export cancellation. Skips when ffmpeg is
//! unavailable.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use ves_core::*;
use ves_media::*;

fn tools_or_skip() -> Option<FfmpegTools> {
    match find_tools() {
        Ok(tools) => Some(tools),
        Err(_) => {
            eprintln!("ffmpeg not found; skipping phase2 e2e test");
            None
        }
    }
}

fn generate(tools: &FfmpegTools, args: &[&str], out: &PathBuf) {
    let status = tools
        .ffmpeg_command()
        .args(["-y", "-v", "error"])
        .args(args)
        .arg(out)
        .status()
        .unwrap();
    assert!(status.success(), "test media generation failed");
}

fn color_media(tools: &FfmpegTools, dir: &PathBuf, name: &str, color: &str, secs: u32) -> PathBuf {
    let path = dir.join(name);
    generate(
        tools,
        &[
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={color}:size=640x360:rate=30:duration={secs}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={secs}"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &path,
    );
    path
}

fn add_media(editor: &mut Editor, tools: &FfmpegTools, path: &PathBuf) -> MediaId {
    let info = probe_media(tools, path).unwrap();
    editor.add_media(
        path.to_string_lossy().into_owned(),
        info.kind,
        info.duration,
        info.width,
        info.height,
        info.fps,
        info.has_audio,
    )
}

fn export(tools: &FfmpegTools, project: &Project, out: &PathBuf) {
    export_mp4(tools, project, out, &ExportOptions::default(), &mut |_| {}).unwrap();
}

/// Centroid x of red-dominant pixels, plus their count.
fn red_centroid(frame: &Frame) -> (f64, usize) {
    let (mut sum_x, mut count) = (0f64, 0usize);
    for y in 0..frame.height {
        for x in 0..frame.width {
            let i = ((y * frame.width + x) * 4) as usize;
            let (r, g, b) = (frame.rgba[i], frame.rgba[i + 1], frame.rgba[i + 2]);
            if r > 150 && g < 100 && b < 100 {
                sum_x += x as f64;
                count += 1;
            }
        }
    }
    (
        if count > 0 {
            sum_x / count as f64
        } else {
            -1.0
        },
        count,
    )
}

fn mean_luma(frame: &Frame) -> f64 {
    let mut sum = 0f64;
    let n = (frame.width * frame.height) as usize;
    for i in 0..n {
        let (r, g, b) = (
            frame.rgba[i * 4] as f64,
            frame.rgba[i * 4 + 1] as f64,
            frame.rgba[i * 4 + 2] as f64,
        );
        sum += 0.299 * r + 0.587 * g + 0.114 * b;
    }
    sum / n as f64
}

#[test]
fn keyframed_motion_moves_red_centroid() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase2-motion");
    std::fs::create_dir_all(&dir).unwrap();
    let red = color_media(&tools, &dir, "red.mp4", "red", 4);

    let mut editor = Editor::new(Project::new("motion", 640, 360, 30.0));
    let m = add_media(&mut editor, &tools, &red);
    let v1 = editor.project.tracks[0].id;
    let clip = editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 3.0,
            },
        )
        .unwrap();
    let mut tr = Transform::default();
    tr.scale = 0.3;
    editor.set_transform(clip, tr).unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 0.0, -150.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 3.0, 150.0, Interp::Linear)
        .unwrap();

    let out = dir.join("out.mp4");
    export(&tools, &editor.project, &out);
    let f1 = extract_frame(&tools, &out, 0.5, 640, 360).unwrap();
    let f2 = extract_frame(&tools, &out, 2.5, 640, 360).unwrap();
    let (cx1, n1) = red_centroid(&f1);
    let (cx2, n2) = red_centroid(&f2);
    eprintln!("motion: centroid x t=0.5 -> {cx1:.1} ({n1}px), t=2.5 -> {cx2:.1} ({n2}px)");
    assert!(n1 > 1000 && n2 > 1000, "red rect should be visible");
    assert!(
        cx2 - cx1 > 100.0,
        "centroid should move right by >100px, got {cx1} -> {cx2}"
    );
    // Expected centres: 320-100=220 and 320+100=420.
    assert!((cx1 - 220.0).abs() < 25.0, "cx1 {cx1}");
    assert!((cx2 - 420.0).abs() < 25.0, "cx2 {cx2}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn telop_renders_and_caches() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase2-telop");
    std::fs::create_dir_all(&dir).unwrap();

    let mut editor = Editor::new(Project::new("telop", 640, 360, 30.0));
    let v1 = editor.project.tracks[0].id;
    let mut props = TextProps::new("HELLO TELOP");
    props.font_size = 64.0;
    props.bg_enabled = true;
    props.bg_color = [0, 0, 255, 255];
    props.outline_enabled = true;
    editor.add_text_clip(v1, 0.0, 2.0, props).unwrap();

    // PNG generation + cache reuse.
    let plan = build_export_plan(&editor.project).unwrap();
    let render = &plan.text_renders[0];
    let _ = std::fs::remove_file(&render.path);
    let path = ensure_text_png(&tools, render).unwrap();
    let size1 = std::fs::metadata(&path).unwrap().len();
    let mtime1 = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert!(size1 > 0, "telop PNG should be non-empty");
    std::thread::sleep(Duration::from_millis(50));
    ensure_text_png(&tools, render).unwrap();
    let mtime2 = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(mtime1, mtime2, "cache hit must not re-render");
    eprintln!("telop PNG: {} bytes at {}", size1, path.display());

    let out = dir.join("out.mp4");
    export(&tools, &editor.project, &out);
    let frame = extract_frame(&tools, &out, 1.0, 640, 360).unwrap();
    // Count non-black pixels in the centre band.
    let mut nonblack = 0usize;
    for y in 120..240 {
        for x in 0..640 {
            let i = ((y * 640 + x) * 4) as usize;
            if frame.rgba[i] > 30 || frame.rgba[i + 1] > 30 || frame.rgba[i + 2] > 30 {
                nonblack += 1;
            }
        }
    }
    eprintln!("telop: {nonblack} non-black pixels in centre band");
    assert!(nonblack > 500, "telop should be visible, got {nonblack} px");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn dissolve_midpoint_is_half_mix() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase2-dissolve");
    std::fs::create_dir_all(&dir).unwrap();
    let red = color_media(&tools, &dir, "red.mp4", "red", 4);
    let blue = color_media(&tools, &dir, "blue.mp4", "blue", 4);

    let mut editor = Editor::new(Project::new("dissolve", 640, 360, 30.0));
    let mr = add_media(&mut editor, &tools, &red);
    let mb = add_media(&mut editor, &tools, &blue);
    let v1 = editor.project.tracks[0].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: mr,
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
                media_id: mb,
                timeline_start: 2.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    editor
        .add_transition(v1, 2.0, 1.0, TransitionKind::Dissolve)
        .unwrap();

    let out = dir.join("out.mp4");
    export(&tools, &editor.project, &out);
    let frame = extract_frame(&tools, &out, 2.0, 640, 360).unwrap();
    let i = ((180 * 640 + 320) * 4) as usize;
    let (r, g, b) = (
        frame.rgba[i] as i32,
        frame.rgba[i + 1] as i32,
        frame.rgba[i + 2] as i32,
    );
    eprintln!("dissolve midpoint centre pixel: RGB=({r},{g},{b})");
    assert!((r - 127).abs() <= 25, "R {r}");
    assert!(g <= 25, "G {g}");
    assert!((b - 127).abs() <= 25, "B {b}");
    // Before the window: pure red; after: pure blue.
    let f_pre = extract_frame(&tools, &out, 0.5, 640, 360).unwrap();
    assert!(f_pre.rgba[i] > 200 && f_pre.rgba[i + 2] < 60);
    let f_post = extract_frame(&tools, &out, 3.5, 640, 360).unwrap();
    assert!(f_post.rgba[i + 2] > 200 && f_post.rgba[i] < 60);

    // FadeBlack: midpoint (the cut) is black.
    editor
        .add_transition(v1, 2.0, 1.0, TransitionKind::FadeBlack)
        .unwrap();
    let out_fb = dir.join("fb.mp4");
    export(&tools, &editor.project, &out_fb);
    let f_fb = extract_frame(&tools, &out_fb, 2.0, 640, 360).unwrap();
    let (r, g, b) = (f_fb.rgba[i], f_fb.rgba[i + 1], f_fb.rgba[i + 2]);
    eprintln!("fadeblack midpoint centre pixel: RGB=({r},{g},{b})");
    assert!(
        r < 40 && g < 40 && b < 40,
        "fadeblack midpoint should be black"
    );

    // WipeLeft: at the cut, B covers the right half.
    editor
        .add_transition(v1, 2.0, 1.0, TransitionKind::WipeLeft)
        .unwrap();
    let out_w = dir.join("wipe.mp4");
    export(&tools, &editor.project, &out_w);
    let f_w = extract_frame(&tools, &out_w, 2.0, 640, 360).unwrap();
    let px = |x: usize| {
        let j = ((180 * 640 + x) * 4) as usize;
        (f_w.rgba[j], f_w.rgba[j + 2])
    };
    let (lr, lb) = px(100);
    let (rr, rb) = px(540);
    eprintln!("wipeleft midpoint: left RGB=({lr},_,{lb}), right RGB=({rr},_,{rb})");
    assert!(lr > 200 && lb < 60, "left should still be red");
    assert!(rb > 200 && rr < 60, "right should be blue");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn double_speed_halves_duration() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase2-speed");
    std::fs::create_dir_all(&dir).unwrap();
    let red = color_media(&tools, &dir, "red.mp4", "red", 6);

    let mut editor = Editor::new(Project::new("speed", 640, 360, 30.0));
    let m = add_media(&mut editor, &tools, &red);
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
    editor.set_speed(clip, 2.0).unwrap();
    assert!((editor.project.duration() - 2.0).abs() < 1e-9);

    let out = dir.join("out.mp4");
    export(&tools, &editor.project, &out);
    let info = probe_media(&tools, &out).unwrap();
    eprintln!(
        "2x speed: output duration {:.3}s (expected 2.0)",
        info.duration
    );
    assert!(
        (info.duration - 2.0).abs() <= 0.1,
        "duration {}",
        info.duration
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn brightness_effect_raises_luma() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase2-bright");
    std::fs::create_dir_all(&dir).unwrap();
    let gray = color_media(&tools, &dir, "gray.mp4", "0x808080", 3);

    let build = |brightness: f64| {
        let mut editor = Editor::new(Project::new("bright", 640, 360, 30.0));
        let m = add_media(&mut editor, &tools, &gray);
        let v1 = editor.project.tracks[0].id;
        let clip = editor
            .add_clip(
                v1,
                NewClip {
                    media_id: m,
                    timeline_start: 0.0,
                    source_in: 0.0,
                    duration: 1.0,
                },
            )
            .unwrap();
        let mut fx = Effects::default();
        fx.brightness = brightness;
        editor.set_effects(clip, fx).unwrap();
        editor.project
    };

    let out_plain = dir.join("plain.mp4");
    export(&tools, &build(0.0), &out_plain);
    let out_bright = dir.join("bright.mp4");
    export(&tools, &build(0.3), &out_bright);
    let l_plain = mean_luma(&extract_frame(&tools, &out_plain, 0.5, 640, 360).unwrap());
    let l_bright = mean_luma(&extract_frame(&tools, &out_bright, 0.5, 640, 360).unwrap());
    eprintln!("brightness: plain luma {l_plain:.1}, +0.3 luma {l_bright:.1}");
    assert!(l_bright > l_plain + 20.0, "{l_plain} -> {l_bright}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn opacity_keyframes_geq_path_and_timing() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase2-geq");
    std::fs::create_dir_all(&dir).unwrap();
    // 1080p red for the timing measurement.
    let red = dir.join("red1080.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:size=1920x1080:rate=30:duration=6",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ],
        &red,
    );

    let build = |keyframed: bool| {
        let mut editor = Editor::new(Project::new("geq", 1920, 1080, 30.0));
        let m = add_media(&mut editor, &tools, &red);
        let v1 = editor.project.tracks[0].id;
        let clip = editor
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
        if keyframed {
            editor
                .set_keyframe(clip, KeyframeProp::Opacity, 0.0, 0.0, Interp::Linear)
                .unwrap();
            editor
                .set_keyframe(clip, KeyframeProp::Opacity, 5.0, 1.0, Interp::Linear)
                .unwrap();
        }
        editor.project
    };

    let out_kf = dir.join("kf.mp4");
    let t0 = Instant::now();
    export(&tools, &build(true), &out_kf);
    let kf_secs = t0.elapsed().as_secs_f64();
    let out_static = dir.join("static.mp4");
    let t0 = Instant::now();
    export(&tools, &build(false), &out_static);
    let static_secs = t0.elapsed().as_secs_f64();
    eprintln!(
        "geq timing: 1080p 5s keyframed-opacity export {kf_secs:.2}s vs static {static_secs:.2}s"
    );

    // Alpha ramp visible: dim early, bright late.
    let early = mean_luma(&extract_frame(&tools, &out_kf, 0.25, 640, 360).unwrap());
    let late = mean_luma(&extract_frame(&tools, &out_kf, 4.5, 640, 360).unwrap());
    eprintln!("geq opacity: luma t=0.25 {early:.1}, t=4.5 {late:.1}");
    assert!(late > early + 30.0, "{early} -> {late}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn preview_streams_keyframed_clip_and_peak() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase2-preview");
    std::fs::create_dir_all(&dir).unwrap();
    let red = dir.join("red720.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:size=1280x720:rate=30:duration=6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=6",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &red,
    );

    let mut editor = Editor::new(Project::new("pv", 1280, 720, 30.0));
    let m = add_media(&mut editor, &tools, &red);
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
    let mut tr = Transform::default();
    tr.scale = 0.4;
    editor.set_transform(clip, tr).unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 0.0, -400.0, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::PosX, 4.0, 400.0, Interp::Smooth)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Opacity, 0.0, 0.3, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Opacity, 4.0, 1.0, Interp::Linear)
        .unwrap();
    let project = editor.project.clone();

    let mut engine = PreviewEngine::start(&tools, &project, 0.0, PreviewScale::Half).unwrap();
    let started = Instant::now();
    let mut frames = 0usize;
    let mut last_pts = f64::NEG_INFINITY;
    while started.elapsed() < Duration::from_millis(8000) {
        let t = started.elapsed().as_secs_f64();
        if engine.poll(t).is_some() {
            let pts = engine.current_pts();
            if pts > last_pts {
                frames += 1;
                last_pts = pts;
            }
        }
        if last_pts >= 2.0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let wall = started.elapsed().as_secs_f64();
    let stderr = engine.stderr_tail();
    engine.stop();
    eprintln!("preview keyframed: {frames} frames over 2s pts in {wall:.2}s wall");
    assert!(last_pts >= 2.0, "stream stalled (stderr: {stderr})");
    assert!(
        frames >= 45,
        "expected >=45 frames, got {frames} (stderr: {stderr})"
    );
    assert!(wall < 4.0, "2s preview took {wall:.2}s wall");

    // Audio peak meter.
    let mut audio = PreviewAudio::start(&tools, &project, 0.0, 48000).unwrap();
    let shared = audio.shared();
    let mut buf = [0i16; 960];
    let mut peak = 0.0f32;
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(2500) {
        shared.fill_i16(&mut buf, 2);
        peak = peak.max(shared.peak());
        std::thread::sleep(Duration::from_millis(10));
    }
    audio.stop();
    eprintln!("preview audio peak: {peak:.3}");
    assert!(peak > 0.05, "sine tone should register on the peak meter");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn export_cancel_removes_partial_file() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase2-cancel");
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1920x1080:rate=30:duration=10",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ],
        &src,
    );
    let mut editor = Editor::new(Project::new("cancel", 1920, 1080, 30.0));
    let m = add_media(&mut editor, &tools, &src);
    let v1 = editor.project.tracks[0].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: m,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 10.0,
            },
        )
        .unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancel);
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        flag.store(true, Ordering::Relaxed);
    });
    let out = dir.join("out.mp4");
    let options = ExportOptions {
        cancel: Some(cancel),
        ..ExportOptions::default()
    };
    let started = Instant::now();
    let result = export_mp4(&tools, &editor.project, &out, &options, &mut |_| {});
    setter.join().unwrap();
    eprintln!(
        "cancel: returned {:?} after {:.2}s",
        result.as_ref().map(|_| ()),
        started.elapsed().as_secs_f64()
    );
    assert!(matches!(result, Err(MediaError::Cancelled)), "{result:?}");
    assert!(!out.exists(), "partial file must be removed");
    std::fs::remove_dir_all(&dir).ok();
}
