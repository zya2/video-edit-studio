//! MP4 export: build an ffmpeg `filter_complex` graph from the project
//! and run it. The graph mirrors the timeline evaluation: a black base,
//! video clips trimmed/shifted and overlaid in track order, audio
//! clips trimmed/delayed and mixed, silence where there is no audio.
//!
//! Phase 2: keyframed transforms (position/scale/rotation/opacity),
//! clip speed, effects, telop PNGs, transitions, audio fades,
//! track volume/pan/solo and export cancellation are all reflected in
//! the graph (see [`crate::graph`]).

use crate::expr::num;
use crate::graph::{
    audio_filters, audio_track_active, clip_window, video_filters, video_track_active,
    video_track_audio_active, AudioChainParams, VideoChainParams,
};
use crate::text::{ensure_text_renders, text_render, TextRender};
use crate::tools::FfmpegTools;
use crate::MediaError;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use ves_core::{MediaId, MediaKind, Project, TrackKind};

/// One ffmpeg input: a media file plus the extra args it needs
/// (`-loop 1` for images and static telop PNGs; `-framerate` and
/// optionally `-stream_loop -1` for animated telop PNG sequences,
/// whose `path` is the image2 pattern).
#[derive(Debug, Clone, PartialEq)]
pub struct ExportInput {
    pub media_id: MediaId,
    pub path: PathBuf,
    pub loop_image: bool,
    /// Image2 sequence frame rate (animated telops only).
    pub framerate: Option<f64>,
    /// Loop the sequence forever (`-stream_loop -1`).
    pub stream_loop: bool,
}

/// The generated filter graph plus everything needed to run it.
#[derive(Debug, Clone)]
pub struct ExportPlan {
    pub inputs: Vec<ExportInput>,
    pub filter_complex: String,
    pub duration: f64,
    /// Telop PNGs referenced by the graph; rendered (or cache-hit) by
    /// [`export_mp4`] before ffmpeg starts. Plan building itself is
    /// pure — it only computes cache paths.
    pub text_renders: Vec<TextRender>,
}

/// Builds the export plan. Pure (no process execution) so the graph can
/// be unit-tested. Export always uses original media, never proxies
/// (see [`crate::proxy::resolve_media_path`]).
pub fn build_export_plan(project: &Project) -> Result<ExportPlan, MediaError> {
    build_export_plan_with(project, false)
}

/// Like [`build_export_plan`], with optional loudness normalisation
/// of the final mix (single-pass `loudnorm` to -14 LUFS integrated,
/// -1.5 dBTP true peak, LRA 11 — the YouTube target).
pub fn build_export_plan_with(project: &Project, loudnorm: bool) -> Result<ExportPlan, MediaError> {
    let duration = project.duration();
    if duration <= 0.0 {
        return Err(MediaError::EmptyProject);
    }
    let (w, h, fps) = (project.width, project.height, project.fps);

    let mut inputs: Vec<ExportInput> = Vec::new();
    let mut input_index: HashMap<MediaId, usize> = HashMap::new();
    let mut text_input_index: HashMap<PathBuf, usize> = HashMap::new();
    let mut text_renders: Vec<TextRender> = Vec::new();

    let mut media_input = |media_id: MediaId, inputs: &mut Vec<ExportInput>| -> usize {
        if let Some(&idx) = input_index.get(&media_id) {
            return idx;
        }
        let media = project.media(media_id).expect("clip media must exist");
        let idx = inputs.len();
        inputs.push(ExportInput {
            media_id,
            // Export always uses the original, never the proxy.
            path: crate::proxy::resolve_media_path(project, media, crate::proxy::MediaUse::Export),
            loop_image: media.kind == MediaKind::Image,
            framerate: None,
            stream_loop: false,
        });
        input_index.insert(media_id, idx);
        idx
    };

    let mut filters: Vec<String> = Vec::new();
    filters.push(format!(
        "color=c=black:s={w}x{h}:r={}:d={}[base]",
        num(fps),
        num(duration)
    ));

    let mut audio_filters_list: Vec<String> = Vec::new();
    let mut audio_count = 0usize;
    let mut overlay_prev = "base".to_string();
    let mut video_count = 0usize;

    for track in &project.tracks {
        match track.kind {
            TrackKind::Video => {
                if !video_track_active(project, track) {
                    continue;
                }
                for clip in &track.clips {
                    let (idx, media_duration, src_w, src_h, has_audio, natural_size) =
                        if let Some(props) = clip.text_props() {
                            let render = text_render(props, w, h, clip.duration, fps);
                            let (block_w, block_h) = (render.block_width, render.block_height);
                            // Animated telops are PNG sequences: the
                            // input is the image2 pattern at the
                            // sequence frame rate (looped forever
                            // for looping animations). A finite
                            // sequence reports its duration as the
                            // media duration, so a clip longer than
                            // the animation clone-pads the last
                            // frame via the window's post_pad.
                            let (input_path, loop_image, framerate, stream_loop, media_dur) =
                                match &render.sequence {
                                    Some(seq) => (
                                        seq.pattern_path.clone(),
                                        false,
                                        Some(seq.fps),
                                        seq.loop_forever,
                                        if seq.loop_forever {
                                            None
                                        } else {
                                            Some(seq.duration)
                                        },
                                    ),
                                    None => (render.path.clone(), true, None, false, None),
                                };
                            let idx = if let Some(&idx) = text_input_index.get(&input_path) {
                                idx
                            } else {
                                let idx = inputs.len();
                                inputs.push(ExportInput {
                                    media_id: MediaId(0),
                                    path: input_path.clone(),
                                    loop_image,
                                    framerate,
                                    stream_loop,
                                });
                                text_input_index.insert(input_path, idx);
                                text_renders.push(render);
                                idx
                            };
                            (idx, media_dur, block_w, block_h, false, true)
                        } else {
                            let media_id = clip.media_id().unwrap();
                            let media = project.media(media_id).ok_or(MediaError::EmptyProject)?;
                            let idx = media_input(media_id, &mut inputs);
                            let dur = if media.kind == MediaKind::Image {
                                None
                            } else {
                                Some(media.duration)
                            };
                            (idx, dur, media.width, media.height, media.has_audio, false)
                        };
                    let window = clip_window(project, track, clip, media_duration);
                    let label = format!("v{video_count}");
                    let (statements, overlay) = video_filters(
                        &VideoChainParams {
                            project,
                            clip,
                            window: &window,
                            canvas_w: w,
                            canvas_h: h,
                            px_factor: 1.0,
                            fps,
                            origin: 0.0,
                            trim_start: window.src_trim_start,
                            trim_end: window.src_trim_end,
                            eff_start: window.disp_start,
                            pre_pad: window.pre_pad,
                            post_pad: window.post_pad,
                            src_w,
                            src_h,
                            natural_size,
                        },
                        &format!("{idx}:v"),
                        &label,
                    );
                    filters.extend(statements);
                    let out_label = format!("ov{video_count}");
                    let (x, y) = if overlay.x == "0" && overlay.y == "0" {
                        ("0".to_string(), "0".to_string())
                    } else {
                        (format!("'{}'", overlay.x), format!("'{}'", overlay.y))
                    };
                    filters.push(format!(
                        "[{overlay_prev}][{label}]overlay={x}:{y}:enable='between(t,{},{})':eof_action=pass[{out_label}]",
                        num(overlay.enable_start),
                        num(overlay.enable_end),
                    ));
                    overlay_prev = out_label;
                    video_count += 1;

                    if has_audio
                        && clip.freeze_at.is_none()
                        && video_track_audio_active(project, track)
                    {
                        let alabel = format!("a{audio_count}");
                        audio_filters_list.extend(audio_filters(
                            &AudioChainParams {
                                track,
                                clip,
                                window: &window,
                                sample_rate: 48000,
                                trim_start: window.src_trim_start,
                                trim_end: window.src_trim_end,
                                eff_start: window.disp_start,
                                pre_pad: window.pre_pad,
                                post_pad: window.post_pad,
                                delay: window.disp_start,
                                preview: false,
                            },
                            &format!("{idx}:a"),
                            &alabel,
                        ));
                        audio_count += 1;
                    }
                }
            }
            TrackKind::Audio => {
                if !audio_track_active(project, track) {
                    continue;
                }
                for clip in &track.clips {
                    let Some(media_id) = clip.media_id() else {
                        continue;
                    };
                    let media = project.media(media_id).ok_or(MediaError::EmptyProject)?;
                    if !media.has_audio || clip.freeze_at.is_some() {
                        // Freeze clips are silent.
                        continue;
                    }
                    let idx = media_input(media_id, &mut inputs);
                    let media_duration = if media.kind == MediaKind::Image {
                        None
                    } else {
                        Some(media.duration)
                    };
                    let window = clip_window(project, track, clip, media_duration);
                    let alabel = format!("a{audio_count}");
                    audio_filters_list.extend(audio_filters(
                        &AudioChainParams {
                            track,
                            clip,
                            window: &window,
                            sample_rate: 48000,
                            trim_start: window.src_trim_start,
                            trim_end: window.src_trim_end,
                            eff_start: window.disp_start,
                            pre_pad: window.pre_pad,
                            post_pad: window.post_pad,
                            delay: window.disp_start,
                            preview: false,
                        },
                        &format!("{idx}:a"),
                        &alabel,
                    ));
                    audio_count += 1;
                }
            }
        }
    }

    filters.push(format!("[{overlay_prev}]format=yuv420p[vout]"));

    // loudnorm internally upsamples to 192 kHz; resample back to
    // 48 kHz for the AAC encoder. Skipped for silent timelines.
    let loudnorm_stage = if loudnorm && audio_count > 0 {
        ",loudnorm=I=-14:TP=-1.5:LRA=11,aresample=48000"
    } else {
        ""
    };
    if audio_count == 0 {
        filters.push(format!(
            "anullsrc=channel_layout=stereo:sample_rate=48000,atrim=end={}[aout]",
            num(duration)
        ));
    } else {
        filters.extend(audio_filters_list);
        let labels: Vec<String> = (0..audio_count).map(|i| format!("[a{i}]")).collect();
        filters.push(format!(
            "{}amix=inputs={}:duration=longest:normalize=0,apad,atrim=end={}{}[aout]",
            labels.join(""),
            audio_count,
            num(duration),
            loudnorm_stage
        ));
    }

    Ok(ExportPlan {
        inputs,
        filter_complex: filters.join(";"),
        duration,
        text_renders,
    })
}

/// Parses `ffmpeg -encoders` output into the set of encoder names.
pub fn parse_encoders(text: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    let mut in_list = false;
    for line in text.lines() {
        if line.trim_start().starts_with("------") {
            in_list = true;
            continue;
        }
        if !in_list {
            continue;
        }
        let mut fields = line.split_whitespace();
        if let (Some(_flags), Some(name)) = (fields.next(), fields.next()) {
            names.insert(name.to_string());
        }
    }
    names
}

pub fn list_encoders(tools: &FfmpegTools) -> Result<HashSet<String>, MediaError> {
    let output = tools
        .ffmpeg_command()
        .args(["-hide_banner", "-encoders"])
        .output()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    Ok(parse_encoders(&String::from_utf8_lossy(&output.stdout)))
}

/// Hardware encoders in preference order, then the CPU fallback.
pub const ENCODER_PREFERENCE: &[&str] = &["h264_qsv", "h264_nvenc", "libx264"];

/// Picks an encoder: an explicit request wins when available, otherwise
/// QSV → NVENC → libx264.
pub fn pick_encoder(available: &HashSet<String>, requested: Option<&str>) -> Option<String> {
    if let Some(req) = requested {
        if available.contains(req) {
            return Some(req.to_string());
        }
    }
    ENCODER_PREFERENCE
        .iter()
        .find(|name| available.contains(**name))
        .map(|name| name.to_string())
}

fn encoder_args(encoder: &str) -> Vec<&'static str> {
    match encoder {
        "libx264" => vec!["-preset", "medium", "-crf", "18"],
        "h264_nvenc" => vec!["-preset", "p5", "-cq", "19"],
        "h264_qsv" => vec!["-global_quality", "20"],
        _ => vec![],
    }
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// `None` = auto-select (QSV → NVENC → libx264).
    pub encoder: Option<String>,
    pub audio_bitrate_kbps: u32,
    /// Cooperative cancellation: when set to `true`, the export kills
    /// ffmpeg, deletes the partial output and returns
    /// [`MediaError::Cancelled`]. Checked between progress updates and
    /// before the CPU retry.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Normalise the final mix to -14 LUFS (YouTube) with
    /// single-pass loudnorm. Default off.
    pub loudnorm: bool,
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions {
            encoder: None,
            audio_bitrate_kbps: 192,
            cancel: None,
            loudnorm: false,
        }
    }
}

impl ExportOptions {
    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone)]
pub struct ExportReport {
    pub encoder: String,
    /// True when a hardware encoder failed and libx264 took over.
    pub retried_with_cpu: bool,
    pub duration: f64,
    pub output_path: PathBuf,
}

fn run_export_once(
    tools: &FfmpegTools,
    project: &Project,
    plan: &ExportPlan,
    encoder: &str,
    out_path: &Path,
    options: &ExportOptions,
    progress: &mut dyn FnMut(f64),
) -> Result<(), MediaError> {
    if options.cancelled() {
        return Err(MediaError::Cancelled);
    }
    let mut cmd = tools.ffmpeg_command();
    cmd.args(["-y", "-hide_banner", "-nostats", "-progress", "pipe:1"]);
    for input in &plan.inputs {
        if input.stream_loop {
            cmd.args(["-stream_loop", "-1"]);
        }
        if let Some(framerate) = input.framerate {
            cmd.args(["-framerate", &num(framerate)]);
        }
        if input.loop_image {
            cmd.args(["-loop", "1"]);
        }
        cmd.arg("-i").arg(&input.path);
    }
    cmd.arg("-filter_complex")
        .arg(&plan.filter_complex)
        .args(["-map", "[vout]", "-map", "[aout]"])
        .args(["-c:v", encoder])
        .args(encoder_args(encoder))
        .args(["-pix_fmt", "yuv420p"])
        .args(["-r", &num(project.fps)])
        .args(["-c:a", "aac"])
        .args(["-b:a", &format!("{}k", options.audio_bitrate_kbps)])
        .args(["-movflags", "+faststart"])
        .args(["-t", &num(plan.duration)])
        .arg(out_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| MediaError::Io(e.to_string()))?;

    // Drain stderr in a thread so a chatty ffmpeg cannot deadlock us.
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr_pipe.read_to_string(&mut buf);
        buf
    });

    let mut cancelled = false;
    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            if options.cancelled() {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            let Ok(line) = line else { break };
            if let Some(value) = line.strip_prefix("out_time_ms=") {
                if let Ok(ms) = value.trim().parse::<f64>() {
                    if plan.duration > 0.0 {
                        progress((ms / 1_000_000.0 / plan.duration).clamp(0.0, 1.0));
                    }
                }
            }
        }
    }

    let status = child.wait().map_err(|e| MediaError::Io(e.to_string()))?;
    let stderr = stderr_thread.join().unwrap_or_default();
    if cancelled || options.cancelled() {
        // Remove the partial file so a cancelled export never leaves a
        // truncated MP4 behind.
        let _ = std::fs::remove_file(out_path);
        return Err(MediaError::Cancelled);
    }
    if status.success() {
        progress(1.0);
        Ok(())
    } else {
        let tail: Vec<&str> = stderr.lines().rev().take(12).collect();
        let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        Err(MediaError::ExportFailed(tail))
    }
}

/// Exports the project to an MP4 file. When a hardware encoder is
/// selected but fails at runtime (driver/GPU problems), the export is
/// retried once with libx264 and the report says so. Cancellation via
/// [`ExportOptions::cancel`] kills ffmpeg, removes the partial output
/// and returns [`MediaError::Cancelled`] (never retried).
pub fn export_mp4(
    tools: &FfmpegTools,
    project: &Project,
    out_path: &Path,
    options: &ExportOptions,
    progress: &mut dyn FnMut(f64),
) -> Result<ExportReport, MediaError> {
    let plan = build_export_plan_with(project, options.loudnorm)?;
    ensure_text_renders(&plan.text_renders)?;
    let available = list_encoders(tools)?;
    let encoder = pick_encoder(&available, options.encoder.as_deref()).ok_or_else(|| {
        MediaError::ExportFailed(
            "利用できるH.264エンコーダがありません（h264_qsv / h264_nvenc / libx264）".into(),
        )
    })?;

    match run_export_once(tools, project, &plan, &encoder, out_path, options, progress) {
        Ok(()) => Ok(ExportReport {
            encoder,
            retried_with_cpu: false,
            duration: plan.duration,
            output_path: out_path.to_path_buf(),
        }),
        Err(MediaError::Cancelled) => Err(MediaError::Cancelled),
        Err(first_error) => {
            if options.cancelled() {
                let _ = std::fs::remove_file(out_path);
                return Err(MediaError::Cancelled);
            }
            if encoder != "libx264" && available.contains("libx264") {
                run_export_once(
                    tools, project, &plan, "libx264", out_path, options, progress,
                )?;
                Ok(ExportReport {
                    encoder: "libx264".to_string(),
                    retried_with_cpu: true,
                    duration: plan.duration,
                    output_path: out_path.to_path_buf(),
                })
            } else {
                Err(first_error)
            }
        }
    }
}

/// Measured loudness of a media file (ffmpeg `loudnorm` analysis).
#[derive(Debug, Clone, PartialEq)]
pub struct LoudnessReport {
    /// Integrated loudness, LUFS (the -14 YouTube target compares
    /// against this).
    pub integrated_lufs: f64,
    /// True peak, dBTP.
    pub true_peak_dbtp: f64,
    /// Loudness range, LU.
    pub loudness_range_lu: f64,
}

/// Parses the JSON block `loudnorm=print_format=json` prints to
/// stderr. Pure function; the block is located by its braces so
/// surrounding ffmpeg log lines are fine.
pub fn parse_loudnorm_json(stderr: &str) -> Option<LoudnessReport> {
    let start = stderr.rfind('{')?;
    let end = stderr.rfind('}')?;
    if end <= start {
        return None;
    }
    // The JSON block may start earlier than the last '{' if values
    // contained braces (they don't), but scan back for the block
    // that actually parses and carries input_i.
    let mut candidate = &stderr[start..=end];
    loop {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(candidate) {
            let get = |key: &str| {
                value
                    .get(key)
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
            };
            if let (Some(i), Some(tp), Some(lra)) =
                (get("input_i"), get("input_tp"), get("input_lra"))
            {
                return Some(LoudnessReport {
                    integrated_lufs: i,
                    true_peak_dbtp: tp,
                    loudness_range_lu: lra,
                });
            }
        }
        let pos = stderr[..stderr.len() - candidate.len()].rfind('{')?;
        candidate = &stderr[pos..=end];
    }
}

/// Measures integrated loudness / true peak / LRA of a file's audio
/// (e.g. to verify a loudnorm export actually landed near -14 LUFS).
pub fn measure_loudness(tools: &FfmpegTools, path: &Path) -> Result<LoudnessReport, MediaError> {
    let output = tools
        .ffmpeg_command()
        .args(["-hide_banner", "-nostats"])
        .arg("-i")
        .arg(path)
        .args([
            "-vn",
            "-af",
            "loudnorm=I=-14:TP=-1.5:LRA=11:print_format=json",
            "-f",
            "null",
            "-",
        ])
        .output()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    parse_loudnorm_json(&stderr).ok_or_else(|| {
        MediaError::ExportFailed(format!(
            "ラウドネスを測定できませんでした: {}",
            stderr.lines().last().unwrap_or("")
        ))
    })
}

#[cfg(test)]
mod loudness_tests {
    use super::*;

    #[test]
    fn parse_loudnorm_block() {
        let stderr = "[Parsed_loudnorm_0 @ 0x0] \n{\n\t\"input_i\" : \"-23.45\",\n\t\"input_tp\" : \"-3.21\",\n\t\"input_lra\" : \"7.50\",\n\t\"input_thresh\" : \"-34.00\",\n\t\"normalization_type\" : \"dynamic\"\n}\n";
        let report = parse_loudnorm_json(stderr).unwrap();
        assert!((report.integrated_lufs - -23.45).abs() < 1e-9);
        assert!((report.true_peak_dbtp - -3.21).abs() < 1e-9);
        assert!((report.loudness_range_lu - 7.50).abs() < 1e-9);
        assert!(parse_loudnorm_json("no json here").is_none());
    }
}
