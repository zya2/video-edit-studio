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
