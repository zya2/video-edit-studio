//! Phase 5 end-to-end verification with real ffmpeg renders:
//! multi-outline + gradient telop pixels from the in-process
//! renderer, typewriter sequence growth, Back-easing overshoot,
//! chromakey compositing, LUT colour shift, reverse playback
//! order and speed-ramp output duration. Skips without ffmpeg.

use std::path::PathBuf;
use ves_core::*;
use ves_media::*;

fn tools_or_skip() -> Option<FfmpegTools> {
    match find_tools() {
        Ok(tools) => Some(tools),
        Err(_) => {
            eprintln!("ffmpeg not found; skipping phase5 e2e test");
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

/// Count pixels close to an RGB colour (per-channel tolerance).
fn count_near(frame: &Frame, rgb: [i32; 3], tol: i32) -> usize {
    let mut count = 0;
    for i in 0..(frame.width * frame.height) as usize {
        let (r, g, b) = (
            frame.rgba[i * 4] as i32,
            frame.rgba[i * 4 + 1] as i32,
            frame.rgba[i * 4 + 2] as i32,
        );
        if (r - rgb[0]).abs() <= tol && (g - rgb[1]).abs() <= tol && (b - rgb[2]).abs() <= tol {
            count += 1;
        }
    }
    count
}

fn mean_rgb(frame: &Frame) -> [f64; 3] {
    let n = (frame.width * frame.height) as usize;
    let mut sum = [0f64; 3];
    for i in 0..n {
        for (c, s) in sum.iter_mut().enumerate() {
            *s += frame.rgba[i * 4 + c] as f64;
        }
    }
    [sum[0] / n as f64, sum[1] / n as f64, sum[2] / n as f64]
}

#[test]
fn multi_outline_and_gradient_telop_pixels() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase5-telop");
    std::fs::create_dir_all(&dir).unwrap();
    let bg = color_media(&tools, &dir, "black.mp4", "black", 2);

    // Double outline: white fill, red inner ring, blue outer ring.
    let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
    let media = add_media(&mut editor, &tools, &bg);
    let v1 = editor.project.tracks[0].id;
    let v2 = editor.project.tracks[1].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    let mut props = TextProps::new("あいうえお");
    props.font_size = 100.0;
    props.font_weight = 700;
    props.color = [255, 255, 255, 255];
    props.outlines = vec![
        OutlineLayer {
            width: 6.0,
            color: [255, 0, 0, 255],
        },
        OutlineLayer {
            width: 6.0,
            color: [0, 0, 255, 255],
        },
    ];
    editor.add_text_clip(v2, 0.0, 2.0, props).unwrap();
    let out = dir.join("outline.mp4");
    export(&tools, &editor.project, &out);
    let frame = extract_frame(&tools, &out, 1.0, 640, 360).unwrap();
    let white = count_near(&frame, [255, 255, 255], 40);
    let red = count_near(&frame, [255, 0, 0], 60);
    let blue = count_near(&frame, [0, 0, 255], 60);
    eprintln!("outline pixels: white={white} red(inner)={red} blue(outer)={blue}");
    assert!(white > 500, "fill pixels {white}");
    assert!(red > 200, "inner outline pixels {red}");
    assert!(blue > 200, "outer outline pixels {blue}");

    // Gradient fill: yellow top → cyan bottom, no outline.
    let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
    let media = add_media(&mut editor, &tools, &bg);
    let v1 = editor.project.tracks[0].id;
    let v2 = editor.project.tracks[1].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    let mut props = TextProps::new("あいうえお");
    props.font_size = 120.0;
    props.font_weight = 700;
    props.color = [255, 255, 0, 255];
    props.gradient_color = Some([0, 255, 255, 255]);
    editor.add_text_clip(v2, 0.0, 2.0, props).unwrap();
    let out = dir.join("gradient.mp4");
    export(&tools, &editor.project, &out);
    let frame = extract_frame(&tools, &out, 1.0, 640, 360).unwrap();
    // Mean colour of bright pixels in the top vs bottom band of
    // the text block (canvas centre ±60 px).
    let band_mean = |y0: u32, y1: u32| -> [f64; 3] {
        let mut sum = [0f64; 3];
        let mut n = 0usize;
        for y in y0..y1 {
            for x in 0..frame.width {
                let i = ((y * frame.width + x) * 4) as usize;
                let (r, g, b) = (
                    frame.rgba[i] as f64,
                    frame.rgba[i + 1] as f64,
                    frame.rgba[i + 2] as f64,
                );
                if r + g + b > 200.0 {
                    sum[0] += r;
                    sum[1] += g;
                    sum[2] += b;
                    n += 1;
                }
            }
        }
        assert!(n > 50, "band {y0}..{y1} has {n} bright pixels");
        [sum[0] / n as f64, sum[1] / n as f64, sum[2] / n as f64]
    };
    let top = band_mean(120, 165);
    let bottom = band_mean(195, 240);
    eprintln!("gradient top mean {top:?}, bottom mean {bottom:?}");
    // Yellow top: red high, blue low. Cyan bottom: red low, blue high.
    assert!(top[0] > 150.0 && top[2] < 120.0, "top {top:?}");
    assert!(bottom[0] < 120.0 && bottom[2] > 150.0, "bottom {bottom:?}");
}

#[test]
fn typewriter_sequence_grows() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase5-typewriter");
    std::fs::create_dir_all(&dir).unwrap();
    let bg = color_media(&tools, &dir, "black.mp4", "black", 3);

    let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
    let media = add_media(&mut editor, &tools, &bg);
    let v1 = editor.project.tracks[0].id;
    let v2 = editor.project.tracks[1].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: media,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 3.0,
            },
        )
        .unwrap();
    let mut props = TextProps::new("あいうえおかきくけこ");
    props.font_size = 64.0;
    props.font_weight = 700;
    props.animation = TextAnimation {
        kind: TextAnimKind::Typewriter,
        duration: 0.1,
        stagger: 0.15,
    };
    editor.add_text_clip(v2, 0.0, 3.0, props).unwrap();
    let out = dir.join("typewriter.mp4");
    export(&tools, &editor.project, &out);
    let early = extract_frame(&tools, &out, 0.2, 640, 360).unwrap();
    let late = extract_frame(&tools, &out, 2.5, 640, 360).unwrap();
    let early_px = count_near(&early, [255, 255, 255], 60);
    let late_px = count_near(&late, [255, 255, 255], 60);
    eprintln!("typewriter white pixels: early(0.2s)={early_px} late(2.5s)={late_px}");
    assert!(early_px > 0, "some text early");
    assert!(late_px > early_px * 3, "text grows: {early_px} -> {late_px}");
}

#[test]
fn back_easing_overshoots_scale() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase5-back");
    std::fs::create_dir_all(&dir).unwrap();
    let bg = color_media(&tools, &dir, "black.mp4", "black", 3);
    let red = color_media(&tools, &dir, "red.mp4", "red", 3);

    let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
    let bg_id = add_media(&mut editor, &tools, &bg);
    let red_id = add_media(&mut editor, &tools, &red);
    let v1 = editor.project.tracks[0].id;
    let v2 = editor.project.tracks[1].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: bg_id,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 3.0,
            },
        )
        .unwrap();
    let clip = editor
        .add_clip(
            v2,
            NewClip {
                media_id: red_id,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 3.0,
            },
        )
        .unwrap();
    // Pop-in: scale 0.2 -> 0.5 with Back over [0, 1].
    editor
        .set_keyframe(clip, KeyframeProp::Scale, 0.0, 0.2, Interp::Back)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Scale, 1.0, 0.5, Interp::Linear)
        .unwrap();
    let out = dir.join("back.mp4");
    export(&tools, &editor.project, &out);
    let red_width = |t: f64| -> usize {
        let frame = extract_frame(&tools, &out, t, 640, 360).unwrap();
        let y = 180u32;
        (0..frame.width)
            .filter(|&x| {
                let i = ((y * frame.width + x) * 4) as usize;
                frame.rgba[i] > 150 && frame.rgba[i + 1] < 100
            })
            .count()
    };
    // u = 0.75 (t=0.75): Back(0.75)=1.064 → scale 0.519 > 0.5.
    let over = red_width(0.75);
    let settled = red_width(2.0);
    eprintln!("back overshoot width: t=0.75 {over}px, settled {settled}px");
    assert!(settled > 250, "settled width {settled}");
    assert!(
        over > settled + 4,
        "overshoot {over} should exceed settled {settled}"
    );
}

#[test]
fn chromakey_reveals_layer_below() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase5-chroma");
    std::fs::create_dir_all(&dir).unwrap();
    let red = color_media(&tools, &dir, "red.mp4", "red", 2);
    let green = color_media(&tools, &dir, "green.mp4", "0x00FF00", 2);

    let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
    let red_id = add_media(&mut editor, &tools, &red);
    let green_id = add_media(&mut editor, &tools, &green);
    let v1 = editor.project.tracks[0].id;
    let v2 = editor.project.tracks[1].id;
    editor
        .add_clip(
            v1,
            NewClip {
                media_id: red_id,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    let top = editor
        .add_clip(
            v2,
            NewClip {
                media_id: green_id,
                timeline_start: 0.0,
                source_in: 0.0,
                duration: 2.0,
            },
        )
        .unwrap();
    let mut fx = Effects::default();
    fx.chroma.enabled = true;
    fx.chroma.color = [0, 255, 0];
    fx.chroma.similarity = 0.3;
    fx.chroma.blend = 0.1;
    editor.set_effects(top, fx).unwrap();
    let out = dir.join("chroma.mp4");
    export(&tools, &editor.project, &out);
    let frame = extract_frame(&tools, &out, 1.0, 640, 360).unwrap();
    let mean = mean_rgb(&frame);
    eprintln!("chromakey composite mean RGB {mean:?}");
    assert!(
        mean[0] > 180.0 && mean[1] < 80.0,
        "red below should dominate: {mean:?}"
    );
}

#[test]
fn lut_mono_desaturates() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase5-lut");
    std::fs::create_dir_all(&dir).unwrap();
    let orange = color_media(&tools, &dir, "orange.mp4", "0xFF8000", 2);

    let render_with_lut = |lut: &str, name: &str| -> [f64; 3] {
        let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
        let media = add_media(&mut editor, &tools, &orange);
        let v1 = editor.project.tracks[0].id;
        let clip = editor
            .add_clip(
                v1,
                NewClip {
                    media_id: media,
                    timeline_start: 0.0,
                    source_in: 0.0,
                    duration: 2.0,
                },
            )
            .unwrap();
        let mut fx = Effects::default();
        fx.lut = lut.to_string();
        editor.set_effects(clip, fx).unwrap();
        let out = dir.join(name);
        export(&tools, &editor.project, &out);
        mean_rgb(&extract_frame(&tools, &out, 1.0, 640, 360).unwrap())
    };
    let before = render_with_lut("", "plain.mp4");
    let after = render_with_lut("builtin:mono", "mono.mp4");
    let spread = |m: [f64; 3]| m.iter().cloned().fold(f64::MIN, f64::max)
        - m.iter().cloned().fold(f64::MAX, f64::min);
    eprintln!("lut mean before {before:?} after(mono) {after:?}");
    assert!(spread(before) > 150.0, "orange spread {}", spread(before));
    assert!(spread(after) < 12.0, "mono spread {}", spread(after));
}

#[test]
fn reverse_plays_segments_backwards() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase5-reverse");
    std::fs::create_dir_all(&dir).unwrap();
    // 2 s red then 2 s blue.
    let seg = dir.join("segments.mp4");
    generate(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "color=c=red:size=640x360:rate=30:duration=2",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:size=640x360:rate=30:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=4",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v]",
            "-map",
            "[v]",
            "-map",
            "2:a",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
        &seg,
    );

    let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
    let media = add_media(&mut editor, &tools, &seg);
    let v1 = editor.project.tracks[0].id;
    let clip = editor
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
    editor.set_reverse(clip, true).unwrap();
    let out = dir.join("reverse.mp4");
    export(&tools, &editor.project, &out);
    let early = mean_rgb(&extract_frame(&tools, &out, 0.5, 640, 360).unwrap());
    let late = mean_rgb(&extract_frame(&tools, &out, 3.5, 640, 360).unwrap());
    eprintln!("reverse mean early {early:?} late {late:?}");
    // Reversed: blue segment first, red last.
    assert!(early[2] > 150.0 && early[0] < 80.0, "early blue {early:?}");
    assert!(late[0] > 150.0 && late[2] < 80.0, "late red {late:?}");
}

#[test]
fn speed_ramp_output_duration_matches_integral() {
    let Some(tools) = tools_or_skip() else { return };
    let dir = std::env::temp_dir().join("ves-phase5-ramp");
    std::fs::create_dir_all(&dir).unwrap();
    let media_path = color_media(&tools, &dir, "gray.mp4", "gray", 10);

    // 4 s timeline clip, speed 0.5 -> 2.0: source span = 5.0 s.
    // The export must be 4 s long (timeline duration), proving the
    // ramp consumed the integral of the curve, not 4 s of source.
    let mut editor = Editor::new(Project::new("t", 640, 360, 30.0));
    let media = add_media(&mut editor, &tools, &media_path);
    let v1 = editor.project.tracks[0].id;
    let clip = editor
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
        .set_keyframe(clip, KeyframeProp::Speed, 0.0, 0.5, Interp::Linear)
        .unwrap();
    editor
        .set_keyframe(clip, KeyframeProp::Speed, 4.0, 2.0, Interp::Linear)
        .unwrap();
    let out = dir.join("ramp.mp4");
    export(&tools, &editor.project, &out);
    let info = probe_media(&tools, &out).unwrap();
    eprintln!("ramp export duration {:.3}s (expected 4.0)", info.duration);
    assert!(
        (info.duration - 4.0).abs() < 0.15,
        "duration {}",
        info.duration
    );
}
