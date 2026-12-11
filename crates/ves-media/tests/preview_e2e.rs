//! Streaming preview integration test with real generated media.
//! Skips itself when ffmpeg/ffprobe are not available.

use std::path::PathBuf;
use std::time::{Duration, Instant};
use ves_core::*;
use ves_media::*;

fn tools_or_skip() -> Option<FfmpegTools> {
    match find_tools() {
        Ok(tools) => Some(tools),
        Err(_) => {
            eprintln!("ffmpeg not found; skipping preview e2e test");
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

#[test]
fn preview_engine_streams_frames_and_audio() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-media-preview-e2e");
    std::fs::create_dir_all(&dir).unwrap();

    // 6s 720p test pattern + 440Hz tone.
    let src = dir.join("src.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=30:duration=6",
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
        &src,
    );
    let info = probe_media(&tools, &src).unwrap();

    // Timeline: clip source 1s..5s placed at 0 (4s long).
    let mut editor = Editor::new(Project::new("preview-e2e", 1280, 720, 30.0));
    let media = editor.add_media(
        src.to_string_lossy().into_owned(),
        info.kind,
        info.duration,
        info.width,
        info.height,
        info.fps,
        info.has_audio,
    );
    let v1 = editor.project.tracks[0].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 1.0,
                duration: 4.0,
            },
        )
        .unwrap();
    let project = editor.project.clone();

    // --- video stream: play from t0=1.0 for 2 seconds of wall time ---
    let t0 = 1.0;
    let mut engine = PreviewEngine::start(&tools, &project, t0, PreviewScale::Half).unwrap();
    assert_eq!((engine.width, engine.height), (640, 360));
    let frame_bytes = 640 * 360 * 4;

    // Collect until the stream reaches t0+2.0s of pts (or a generous
    // timeout). Measuring by pts span instead of a fixed wall window
    // keeps this robust on slow CI runners while still catching a
    // slideshow-speed engine: reaching 2s of pts must take < 4s of
    // wall time (>= 15fps effective) with most frames present.
    let started = Instant::now();
    let mut seen_pts: Vec<f64> = Vec::new();
    let mut last_pts = f64::NEG_INFINITY;
    while started.elapsed() < Duration::from_millis(8000) {
        let t = t0 + started.elapsed().as_secs_f64();
        if let Some(frame) = engine.poll(t) {
            assert_eq!(frame.rgba.len(), frame_bytes, "frame size must be exact");
            let pts = engine.current_pts();
            if pts > last_pts {
                assert!(pts >= t0, "pts {pts} before t0");
                seen_pts.push(pts);
                last_pts = pts;
            }
        }
        if last_pts >= t0 + 2.0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let wall = started.elapsed().as_secs_f64();
    let stderr = engine.stderr_tail();
    engine.stop();
    eprintln!(
        "preview video: {} distinct frames, pts {:?}..{:?} in {wall:.2}s wall; ffmpeg stderr tail: {}",
        seen_pts.len(),
        seen_pts.first(),
        seen_pts.last(),
        stderr.trim()
    );
    assert!(
        last_pts >= t0 + 2.0,
        "stream did not reach t0+2.0s of pts within 8s (last pts {last_pts}, stderr: {stderr})"
    );
    assert!(
        wall < 4.0,
        "2s of preview took {wall:.2}s wall (slideshow speed; stderr: {stderr})"
    );
    assert!(
        seen_pts.len() >= 45,
        "expected >=45 distinct frames over 2s of pts, got {} (stderr: {stderr})",
        seen_pts.len()
    );
    assert!(
        seen_pts.windows(2).all(|w| w[1] > w[0]),
        "pts must be strictly increasing"
    );

    // --- audio stream: pull ~2s of PCM through the shared ring ---
    let mut audio = PreviewAudio::start(&tools, &project, t0, 48000).unwrap();
    let shared = audio.shared();
    let started = Instant::now();
    let mut nonzero_samples = 0usize;
    let mut total_frames = 0usize;
    // 480 stereo frames per 10ms pull = realtime consumption, like a
    // real audio device callback.
    let mut buf = [0i16; 960];
    while started.elapsed() < Duration::from_millis(3500) {
        shared.fill_i16(&mut buf, 2);
        nonzero_samples += buf.iter().filter(|s| **s != 0).count();
        total_frames += buf.len() / 2;
        std::thread::sleep(Duration::from_millis(10));
    }
    let played = shared.played_seconds();
    let position = audio.position_seconds();
    let stderr = audio.stderr_tail();
    audio.stop();
    eprintln!(
        "preview audio: played={played:.3}s position={position:.3}s nonzero_samples={nonzero_samples} total_frames={total_frames}; ffmpeg stderr tail: {}",
        stderr.trim()
    );
    // The sine tone should produce ~2s of non-silent audio. Allow
    // startup slack but require at least 1.5s worth of samples.
    assert!(
        nonzero_samples >= 48000 * 2 * 3 / 2,
        "expected >=1.5s of non-silent stereo samples, got {nonzero_samples} (stderr: {stderr})"
    );
    assert!(
        (1.5..=3.8).contains(&played),
        "audio clock should advance with consumption, got {played}"
    );

    std::fs::remove_dir_all(&dir).ok();
}
