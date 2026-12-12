//! Preview frame extraction and waveform peaks, both via ffmpeg
//! subprocesses producing raw bytes on stdout.

use crate::tools::FfmpegTools;
use crate::MediaError;
use std::io::Read;
use std::path::Path;
use std::process::Stdio;

/// One RGBA frame, row-major, `width * height * 4` bytes.
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Extracts the frame at `time` seconds, scaled to exactly
/// `width`×`height` (the caller computes an aspect-preserving size).
pub fn extract_frame(
    tools: &FfmpegTools,
    path: &Path,
    time: f64,
    width: u32,
    height: u32,
) -> Result<Frame, MediaError> {
    let output = tools
        .ffmpeg_command()
        .args(["-v", "error", "-ss", &format!("{time:.3}")])
        .arg("-i")
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={width}:{height}"),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .output()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let expected = (width * height * 4) as usize;
    if !output.status.success() || output.stdout.len() < expected {
        return Err(MediaError::FrameFailed(format!(
            "{} のフレーム取得に失敗しました: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .last()
                .unwrap_or("")
        )));
    }
    Ok(Frame {
        width,
        height,
        rgba: output.stdout[..expected].to_vec(),
    })
}

/// Computes `buckets` peak amplitudes (0.0–1.0) over the whole audio
/// stream, for timeline waveform display. Decodes to mono f32 at
/// 8 kHz, which is plenty for a peak overview.
pub fn waveform_peaks(
    tools: &FfmpegTools,
    path: &Path,
    buckets: usize,
) -> Result<Vec<f32>, MediaError> {
    if buckets == 0 {
        return Ok(Vec::new());
    }
    let mut child = tools
        .ffmpeg_command()
        .args(["-v", "error"])
        .arg("-i")
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar", "8000", "-f", "f32le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let mut bytes = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout
            .read_to_end(&mut bytes)
            .map_err(|e| MediaError::Io(e.to_string()))?;
    }
    let status = child.wait().map_err(|e| MediaError::Io(e.to_string()))?;
    if !status.success() {
        return Err(MediaError::NoAudioStream(path.display().to_string()));
    }
    Ok(peaks_from_f32le(&bytes, buckets))
}

/// Pure peak computation over little-endian f32 samples.
pub fn peaks_from_f32le(bytes: &[u8], buckets: usize) -> Vec<f32> {
    let samples: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if samples.is_empty() || buckets == 0 {
        return vec![0.0; buckets];
    }
    let per_bucket = (samples.len() as f64 / buckets as f64).ceil() as usize;
    (0..buckets)
        .map(|b| {
            let start = b * per_bucket;
            if start >= samples.len() {
                return 0.0;
            }
            let end = ((b + 1) * per_bucket).min(samples.len());
            samples[start..end]
                .iter()
                .fold(0.0f32, |acc, s| acc.max(s.abs()))
                .clamp(0.0, 1.0)
        })
        .collect()
}

/// Saves one composited timeline frame at `time` seconds as a PNG
/// (full project resolution). With `full_quality` the original media
/// is used even when proxies are enabled; otherwise the preview
/// path (proxy when available) is used, which is faster.
pub fn export_frame_png(
    tools: &FfmpegTools,
    project: &ves_core::Project,
    time: f64,
    out_path: &Path,
    full_quality: bool,
) -> Result<(), MediaError> {
    let owned;
    let project = if full_quality && project.use_proxies {
        owned = {
            let mut p = project.clone();
            p.use_proxies = false;
            p
        };
        &owned
    } else {
        project
    };
    // Clamp inside the timeline: at exactly the end there is no
    // frame to take.
    let time = time.clamp(
        0.0,
        (project.duration() - 1.0 / project.fps.max(1.0)).max(0.0),
    );
    let plan = crate::preview::build_preview_video_plan(
        project,
        time,
        crate::preview::PreviewScale::Full,
    )?;
    crate::text::ensure_text_renders(tools, &plan.text_renders)?;
    let mut cmd = tools.ffmpeg_command();
    cmd.args(["-y", "-v", "error", "-nostdin"]);
    crate::preview::add_inputs(&mut cmd, &plan.inputs);
    let output = cmd
        .arg("-filter_complex")
        .arg(&plan.filter_complex)
        .args(["-map", "[vout]", "-frames:v", "1"])
        .arg(out_path)
        .output()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    if !output.status.success() {
        return Err(MediaError::FrameFailed(format!(
            "フレームPNGの書き出しに失敗しました: {}",
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .last()
                .unwrap_or("")
        )));
    }
    Ok(())
}

/// Encodes an in-memory RGBA [`Frame`] (e.g. from [`extract_frame`]
/// for the source monitor) as a PNG file.
pub fn save_frame_png(
    tools: &FfmpegTools,
    frame: &Frame,
    out_path: &Path,
) -> Result<(), MediaError> {
    use std::io::Write;
    let mut child = tools
        .ffmpeg_command()
        .args(["-y", "-v", "error", "-f", "rawvideo", "-pix_fmt", "rgba"])
        .args(["-s", &format!("{}x{}", frame.width, frame.height)])
        .args(["-i", "pipe:0", "-frames:v", "1"])
        .arg(out_path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&frame.rgba)
            .map_err(|e| MediaError::Io(e.to_string()))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    if !output.status.success() {
        return Err(MediaError::FrameFailed(format!(
            "フレームPNGの書き出しに失敗しました: {}",
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .last()
                .unwrap_or("")
        )));
    }
    Ok(())
}
