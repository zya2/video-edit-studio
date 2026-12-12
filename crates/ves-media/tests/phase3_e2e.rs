//! Phase 3 end-to-end verification with real ffmpeg renders:
//! percent/quote telop + wrapped long telop pixels, proxy generation
//! (1080p → 720p), 16 kHz mono WAV extraction, loudnorm export
//! measured loudness, export queue (2 jobs), frame PNG export, and
//! the whisper-cli invocation path via a stub executable. Skips when
//! ffmpeg is unavailable.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use ves_core::*;
use ves_media::*;

fn tools_or_skip() -> Option<FfmpegTools> {
    match find_tools() {
        Ok(tools) => Some(tools),
        Err(_) => {
            eprintln!("ffmpeg not found; skipping phase3 e2e test");
            None
        }
    }
}

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ves-phase3-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

/// (non-black pixel count, min x, max x, centroid x, centroid y) of
/// bright pixels in a frame.
fn bright_stats(frame: &Frame) -> (usize, u32, u32, f64, f64) {
    let mut count = 0usize;
    let mut min_x = u32::MAX;
    let mut max_x = 0u32;
    let mut sum_x = 0f64;
    let mut sum_y = 0f64;
    for y in 0..frame.height {
        for x in 0..frame.width {
            let i = ((y * frame.width + x) * 4) as usize;
            let (r, g, b) = (frame.rgba[i], frame.rgba[i + 1], frame.rgba[i + 2]);
            if r > 180 && g > 180 && b > 180 {
                count += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                sum_x += x as f64;
                sum_y += y as f64;
            }
        }
    }
    let centroid = if count > 0 {
        (sum_x / count as f64, sum_y / count as f64)
    } else {
        (0.0, 0.0)
    };
    (count, min_x, max_x, centroid.0, centroid.1)
}

#[test]
fn percent_telop_and_wrapped_telop_render() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = test_dir("telop");
    // Black 1280x720 background, 4 s.
    let bg = dir.join("bg.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:size=1280x720:rate=30:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=4",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &bg,
    );
    let mut editor = Editor::new(Project::new("t", 1280, 720, 30.0));
    let m = add_media(&mut editor, &tools, &bg);
    let v1 = editor.project.tracks[0].id;
    let v2 = editor.project.tracks[1].id;
    editor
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
    // The exact regression case: % : ' in the text (used to vanish).
    let mut props = TextProps::new("100%の力: テスト'引用'");
    props.font_size = 64.0;
    editor.add_text_clip(v2, 0.0, 2.0, props).unwrap();
    // Long Japanese sentence: must wrap, not clip at the edges.
    let mut props = TextProps::new(
        "これはとても長い日本語のテロップです。画面の幅に収まるように自動で折り返されて、左右の端で切れてはいけません。",
    );
    props.font_size = 48.0;
    editor.add_text_clip(v2, 2.0, 2.0, props).unwrap();

    let out = dir.join("out.mp4");
    export_mp4(
        &tools,
        &editor.project,
        &out,
        &ExportOptions::default(),
        &mut |_| {},
    )
    .unwrap();

    // Percent telop at t=1: visible, roughly centred.
    let frame = extract_frame(&tools, &out, 1.0, 1280, 720).unwrap();
    let (count, min_x, max_x, cx, cy) = bright_stats(&frame);
    assert!(count > 500, "percent telop pixels: {count}");
    assert!(min_x > 100 && max_x < 1180, "telop span {min_x}..{max_x}");
    assert!((cx - 640.0).abs() < 80.0, "centroid x {cx}");
    assert!((cy - 360.0).abs() < 60.0, "centroid y {cy}");

    // Wrapped telop at t=3: visible on multiple lines, not touching
    // either edge.
    let frame = extract_frame(&tools, &out, 3.0, 1280, 720).unwrap();
    let (count, min_x, max_x, cx, _cy) = bright_stats(&frame);
    assert!(count > 2000, "wrapped telop pixels: {count}");
    assert!(min_x >= 30, "left edge touched: min_x={min_x}");
    assert!(max_x <= 1250, "right edge touched: max_x={max_x}");
    assert!((cx - 640.0).abs() < 100.0, "wrapped centroid x {cx}");

    // Frame PNG export of the same moment.
    let png = dir.join("frame.png");
    export_frame_png(&tools, &editor.project, 1.0, &png, true).unwrap();
    let info = probe_media(&tools, &png).unwrap();
    assert_eq!((info.width, info.height), (1280, 720));
}

#[test]
fn proxy_generation_1080p_to_720p() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = test_dir("proxy");
    let src = dir.join("src1080.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1920x1080:rate=30:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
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
    let cancel = AtomicBool::new(false);
    let mut last_progress = 0.0;
    let started = std::time::Instant::now();
    let proxy = generate_proxy(
        &tools,
        &src,
        &dir.join("proxies"),
        &ProxyOptions::default(),
        &cancel,
        &mut |p| last_progress = p,
    )
    .unwrap();
    eprintln!("proxy generation took {:?}", started.elapsed());
    assert_eq!(last_progress, 1.0);
    let info = probe_media(&tools, &proxy).unwrap();
    assert_eq!((info.width, info.height), (1280, 720));
    assert!(info.has_audio);
    // Second call reuses the existing proxy.
    let again = generate_proxy(
        &tools,
        &src,
        &dir.join("proxies"),
        &ProxyOptions::default(),
        &cancel,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(again, proxy);
}

#[test]
fn timeline_wav16k_and_loudnorm_export() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = test_dir("loud");
    // Quiet sine (-30 dBFS-ish) so loudnorm has something to lift.
    let src = dir.join("quiet.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=black:size=640x360:rate=30:duration=6",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=6",
            "-af",
            "volume=0.03",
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
    let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
    let m = add_media(&mut editor, &tools, &src);
    let v1 = editor.project.tracks[0].id;
    editor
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

    // 16 kHz mono WAV for whisper.
    let wav = dir.join("timeline.wav");
    let cancel = AtomicBool::new(false);
    export_timeline_wav16k(&tools, &editor.project, &wav, &cancel, &mut |_| {}).unwrap();
    let output = tools
        .ffprobe_command()
        .args(["-v", "quiet", "-print_format", "json", "-show_streams"])
        .arg(&wav)
        .output()
        .unwrap();
    let probe = String::from_utf8_lossy(&output.stdout);
    assert!(probe.contains("\"sample_rate\": \"16000\""), "{probe}");
    assert!(probe.contains("\"channels\": 1"), "{probe}");
    assert!(probe.contains("\"codec_name\": \"pcm_s16le\""), "{probe}");

    // Loudnorm export lands near -14 LUFS.
    let out = dir.join("loud.mp4");
    let options = ExportOptions {
        loudnorm: true,
        ..ExportOptions::default()
    };
    export_mp4(&tools, &editor.project, &out, &options, &mut |_| {}).unwrap();
    let report = measure_loudness(&tools, &out).unwrap();
    eprintln!("loudnorm measured: {report:?}");
    assert!(
        (report.integrated_lufs - -14.0).abs() <= 1.5,
        "integrated {} LUFS, want -14 ±1.5",
        report.integrated_lufs
    );
    assert!(
        report.true_peak_dbtp <= -1.0,
        "true peak {}",
        report.true_peak_dbtp
    );
}

#[test]
fn export_queue_two_jobs() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = test_dir("queue");
    let src = dir.join("src.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:size=320x180:rate=30:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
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
    let mut editor = Editor::new(Project::new("t", 320, 180, 30.0));
    let m = add_media(&mut editor, &tools, &src);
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

    let jobs: Vec<ExportJob> = (0..2)
        .map(|i| ExportJob {
            project: editor.project.clone(),
            out_path: dir.join(format!("job{i}.mp4")),
            options: ExportOptions::default(),
        })
        .collect();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut finished = Vec::new();
    let outcomes = run_export_queue(&tools, &jobs, &cancel, &mut |event| {
        if let QueueEvent::Finished { index, state } = event {
            finished.push((index, state));
        }
    });
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes.iter().all(|o| o.state == JobState::Done),
        "{outcomes:?}"
    );
    assert!(outcomes.iter().all(|o| o.report.is_some()));
    assert_eq!(
        finished,
        vec![(0, JobState::Done), (1, JobState::Done)],
        "jobs finish in order"
    );
    for job in &jobs {
        assert!(std::fs::metadata(&job.out_path).unwrap().len() > 0);
    }
}

/// The whisper-cli invocation path (args, progress parsing, JSON
/// reading) against a stub executable that mimics whisper-cli's
/// interface. Real whisper.cpp is verified separately when built.
#[cfg(unix)]
#[test]
fn transcribe_via_stub_cli() {
    use std::os::unix::fs::PermissionsExt;
    let dir = test_dir("whisper-stub");
    let stub = dir.join("whisper-cli");
    std::fs::write(
        &stub,
        "#!/bin/sh\n\
         echo 'whisper_print_progress_callback: progress =  50%' >&2\n\
         out=\"\"\n\
         prev=\"\"\n\
         for a in \"$@\"; do if [ \"$prev\" = \"-of\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\n\
         cat > \"$out.json\" <<'JSON'\n\
         {\"transcription\":[{\"offsets\":{\"from\":0,\"to\":1500},\"text\":\" スタブ字幕\"},{\"offsets\":{\"from\":1500,\"to\":3000},\"text\":\" 二つ目\"}]}\n\
         JSON\n\
         echo 'whisper_print_progress_callback: progress = 100%' >&2\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let model = dir.join("ggml-small.bin");
    std::fs::write(&model, b"model").unwrap();
    let wav = dir.join("audio.wav");
    std::fs::write(&wav, b"wav").unwrap();

    let cancel = AtomicBool::new(false);
    let mut fractions = Vec::new();
    let segments = transcribe(&stub, &model, &wav, "ja", &cancel, &mut |p| {
        if let Some(f) = p.fraction {
            fractions.push(f);
        }
    })
    .unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0].text, "スタブ字幕");
    assert!((segments[1].end - 3.0).abs() < 1e-9);
    assert!(fractions.contains(&0.5), "{fractions:?}");
    assert_eq!(fractions.last(), Some(&1.0));
}
