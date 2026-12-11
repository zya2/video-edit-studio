//! End-to-end export test with real generated media. Skips itself when
//! ffmpeg/ffprobe are not available.

use std::path::PathBuf;
use ves_core::*;
use ves_media::*;

fn tools_or_skip() -> Option<FfmpegTools> {
    match find_tools() {
        Ok(tools) => Some(tools),
        Err(_) => {
            eprintln!("ffmpeg not found; skipping e2e test");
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
fn export_cut_overlay_and_audio() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-media-e2e");
    std::fs::create_dir_all(&dir).unwrap();

    // Source A: 8s 1080p test pattern + 440Hz tone.
    let a_path = dir.join("a.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1920x1080:rate=30:duration=8",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=8",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &a_path,
    );
    // Source B: 4s 720p colour + 880Hz tone (overlay material).
    let b_path = dir.join("b.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:size=1280x720:rate=30:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=4",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &b_path,
    );

    // Probe both through the real ffprobe path.
    let info_a = probe_media(&tools, &a_path).unwrap();
    assert_eq!(info_a.kind, MediaKind::Video);
    assert_eq!((info_a.width, info_a.height), (1920, 1080));
    assert!(info_a.has_audio);
    assert!(
        (info_a.duration - 8.0).abs() < 0.5,
        "duration {}",
        info_a.duration
    );

    // Build a project: cut A from 2s..7s on V1, overlay B at 1s..4s on
    // V2 at 50% opacity. Total timeline length 5s.
    let mut editor = Editor::new(Project::new("e2e", 1920, 1080, 30.0));
    let media_a = editor.add_media(
        a_path.to_string_lossy().into_owned(),
        info_a.kind,
        info_a.duration,
        info_a.width,
        info_a.height,
        info_a.fps,
        info_a.has_audio,
    );
    let info_b = probe_media(&tools, &b_path).unwrap();
    let media_b = editor.add_media(
        b_path.to_string_lossy().into_owned(),
        info_b.kind,
        info_b.duration,
        info_b.width,
        info_b.height,
        info_b.fps,
        info_b.has_audio,
    );
    let v1 = editor.project.tracks[0].id;
    let v2 = editor.project.tracks[1].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: media_a,
                timeline_start: 0.0,
                source_in: 2.0,
                duration: 5.0,
            },
        )
        .unwrap();
    let overlay = editor
        .add_clip(
            v2,
            NewClip {
                media_id: media_b,
                timeline_start: 1.0,
                source_in: 0.0,
                duration: 3.0,
            },
        )
        .unwrap();
    editor.set_clip_props(v2, overlay, 1.0, 0.5).unwrap();

    let out_path = dir.join("out.mp4");
    let mut last_progress = 0.0;
    let report = export_mp4(
        &tools,
        &editor.project,
        &out_path,
        &ExportOptions::default(),
        &mut |p| last_progress = p,
    )
    .unwrap();
    eprintln!(
        "export: encoder={} retried={} duration={}",
        report.encoder, report.retried_with_cpu, report.duration
    );
    assert!((last_progress - 1.0).abs() < 1e-9);
    assert!(out_path.is_file());

    // Verify the output with ffprobe.
    let out_info = probe_media(&tools, &out_path).unwrap();
    eprintln!(
        "output: {}x{} fps={} duration={:.3} audio={}",
        out_info.width, out_info.height, out_info.fps, out_info.duration, out_info.has_audio
    );
    assert_eq!((out_info.width, out_info.height), (1920, 1080));
    assert!(out_info.has_audio);
    assert!(
        (out_info.duration - 5.0).abs() < 0.3,
        "expected ~5s, got {}",
        out_info.duration
    );

    // Frame extraction and waveform peaks against the output.
    let frame = extract_frame(&tools, &out_path, 2.0, 320, 180).unwrap();
    assert_eq!(frame.rgba.len(), 320 * 180 * 4);
    let peaks = waveform_peaks(&tools, &out_path, 50).unwrap();
    assert_eq!(peaks.len(), 50);
    assert!(
        peaks.iter().any(|p| *p > 0.05),
        "audio should not be silent"
    );

    // Sanity: raw ffprobe stream listing shows one video + one audio.
    let probe_out = tools
        .ffprobe_command()
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
        ])
        .arg(&out_path)
        .output()
        .unwrap();
    let listing = String::from_utf8_lossy(&probe_out.stdout);
    assert!(listing.contains("video"), "{listing}");
    assert!(listing.contains("audio"), "{listing}");

    std::fs::remove_dir_all(&dir).ok();
}
