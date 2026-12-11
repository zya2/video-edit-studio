//! MP4 export: build an ffmpeg `filter_complex` graph from the project
//! and run it. The graph mirrors the timeline evaluation: a black base,
//! video clips trimmed/shifted and overlaid in track order, audio
//! clips trimmed/delayed and mixed, silence where there is no audio.

use crate::tools::FfmpegTools;
use crate::MediaError;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use ves_core::{MediaId, MediaKind, Project, TrackKind};

/// Formats a number for the filter graph without float noise.
fn num(v: f64) -> String {
    let s = format!("{v:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

/// One ffmpeg input: a media file plus the extra args it needs
/// (`-loop 1` for images).
#[derive(Debug, Clone, PartialEq)]
pub struct ExportInput {
    pub media_id: MediaId,
    pub path: PathBuf,
    pub loop_image: bool,
}

/// The generated filter graph plus everything needed to run it.
#[derive(Debug, Clone)]
pub struct ExportPlan {
    pub inputs: Vec<ExportInput>,
    pub filter_complex: String,
    pub duration: f64,
}

struct AudioContribution {
    input: usize,
    source_in: f64,
    source_out: f64,
    delay_ms: u64,
    volume: f64,
}

/// Builds the export plan. Pure (no process execution) so the graph can
/// be unit-tested.
pub fn build_export_plan(project: &Project) -> Result<ExportPlan, MediaError> {
    let duration = project.duration();
    if duration <= 0.0 {
        return Err(MediaError::EmptyProject);
    }
    let (w, h, fps) = (project.width, project.height, project.fps);

    // Collect inputs: every media referenced by a visible clip.
    let mut inputs: Vec<ExportInput> = Vec::new();
    let mut input_index: HashMap<MediaId, usize> = HashMap::new();
    let mut input_for = |project: &Project, media_id: MediaId, inputs: &mut Vec<ExportInput>| {
        if let Some(&idx) = input_index.get(&media_id) {
            return idx;
        }
        let media = project.media(media_id).expect("clip media must exist");
        let idx = inputs.len();
        inputs.push(ExportInput {
            media_id,
            path: PathBuf::from(&media.path),
            loop_image: media.kind == MediaKind::Image,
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

    let mut audio: Vec<AudioContribution> = Vec::new();
    let mut overlay_prev = "base".to_string();
    let mut video_count = 0usize;

    for track in &project.tracks {
        match track.kind {
            TrackKind::Video => {
                if track.hidden {
                    continue;
                }
                for clip in &track.clips {
                    let media = project
                        .media(clip.media_id)
                        .ok_or(MediaError::EmptyProject)?;
                    let idx = input_for(project, clip.media_id, &mut inputs);
                    let label = format!("v{video_count}");
                    let opacity = if clip.opacity < 1.0 {
                        format!(",colorchannelmixer=aa={}", num(clip.opacity))
                    } else {
                        String::new()
                    };
                    filters.push(format!(
                        "[{idx}:v]trim=start={}:end={},setpts=PTS-STARTPTS+{}/TB,fps={},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=yuva420p{opacity}[{label}]",
                        num(clip.source_in),
                        num(clip.source_out()),
                        num(clip.timeline_start),
                        num(fps),
                    ));
                    let out_label = format!("ov{video_count}");
                    filters.push(format!(
                        "[{overlay_prev}][{label}]overlay=0:0:enable='between(t,{},{})':eof_action=pass[{out_label}]",
                        num(clip.timeline_start),
                        num(clip.timeline_end()),
                    ));
                    overlay_prev = out_label;
                    video_count += 1;

                    if media.has_audio && !track.muted {
                        audio.push(AudioContribution {
                            input: idx,
                            source_in: clip.source_in,
                            source_out: clip.source_out(),
                            delay_ms: (clip.timeline_start * 1000.0).round() as u64,
                            volume: clip.volume,
                        });
                    }
                }
            }
            TrackKind::Audio => {
                if track.muted {
                    continue;
                }
                for clip in &track.clips {
                    let media = project
                        .media(clip.media_id)
                        .ok_or(MediaError::EmptyProject)?;
                    if !media.has_audio {
                        continue;
                    }
                    let idx = input_for(project, clip.media_id, &mut inputs);
                    audio.push(AudioContribution {
                        input: idx,
                        source_in: clip.source_in,
                        source_out: clip.source_out(),
                        delay_ms: (clip.timeline_start * 1000.0).round() as u64,
                        volume: clip.volume,
                    });
                }
            }
        }
    }

    filters.push(format!("[{overlay_prev}]format=yuv420p[vout]"));

    if audio.is_empty() {
        filters.push(format!(
            "anullsrc=channel_layout=stereo:sample_rate=48000,atrim=end={}[aout]",
            num(duration)
        ));
    } else {
        let mut labels = Vec::new();
        for (i, a) in audio.iter().enumerate() {
            let label = format!("a{i}");
            filters.push(format!(
                "[{}:a]atrim=start={}:end={},asetpts=PTS-STARTPTS,aresample=48000,volume={},adelay={}:all=1[{label}]",
                a.input,
                num(a.source_in),
                num(a.source_out),
                num(a.volume),
                a.delay_ms,
            ));
            labels.push(format!("[{label}]"));
        }
        filters.push(format!(
            "{}amix=inputs={}:duration=longest:normalize=0,apad,atrim=end={}[aout]",
            labels.join(""),
            audio.len(),
            num(duration)
        ));
    }

    Ok(ExportPlan {
        inputs,
        filter_complex: filters.join(";"),
        duration,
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
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions {
            encoder: None,
            audio_bitrate_kbps: 192,
        }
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
    let mut cmd = tools.ffmpeg_command();
    cmd.args(["-y", "-hide_banner", "-nostats", "-progress", "pipe:1"]);
    for input in &plan.inputs {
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

    let mut child = cmd
        .spawn()
        .map_err(|e| MediaError::Io(e.to_string()))?;

    // Drain stderr in a thread so a chatty ffmpeg cannot deadlock us.
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr_pipe.read_to_string(&mut buf);
        buf
    });

    if let Some(stdout) = child.stdout.take() {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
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

    let status = child
        .wait()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let stderr = stderr_thread.join().unwrap_or_default();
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
/// retried once with libx264 and the report says so.
pub fn export_mp4(
    tools: &FfmpegTools,
    project: &Project,
    out_path: &Path,
    options: &ExportOptions,
    progress: &mut dyn FnMut(f64),
) -> Result<ExportReport, MediaError> {
    let plan = build_export_plan(project)?;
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
        Err(first_error) => {
            if encoder != "libx264" && available.contains("libx264") {
                run_export_once(
                    tools,
                    project,
                    &plan,
                    "libx264",
                    out_path,
                    options,
                    progress,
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
