//! Proxy media: lightweight editing copies of heavy sources.
//!
//! Preview, scrubbing and the source monitor resolve media through
//! [`resolve_media_path`] with [`MediaUse::Preview`], which picks the
//! generated proxy when the project enables proxies and the proxy
//! file actually exists. Export always resolves with
//! [`MediaUse::Export`] and therefore always uses the original —
//! that split is the whole point of proxies, and it is enforced in
//! exactly one place (here) so the graph builders cannot drift.

use crate::text::fnv1a;
use crate::tools::{probe_media, FfmpegTools};
use crate::MediaError;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use ves_core::{Media, MediaKind, Project};

/// What a resolved media path will be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaUse {
    /// Preview / scrub / source monitor: proxy when available.
    Preview,
    /// Final export: always the original file.
    Export,
}

/// Resolves the file to open for `media`.
///
/// Preview use returns the proxy path only when
/// `project.use_proxies` is on, a proxy is recorded, and that file
/// exists (a deleted proxy falls back to the original instead of
/// breaking preview). Export use always returns the original path.
pub fn resolve_media_path(project: &Project, media: &Media, use_: MediaUse) -> PathBuf {
    if use_ == MediaUse::Preview && project.use_proxies {
        if let Some(proxy) = &media.proxy_path {
            let path = PathBuf::from(proxy);
            if path.is_file() {
                return path;
            }
        }
    }
    PathBuf::from(&media.path)
}

/// True when preview would currently use a proxy for this media
/// (for UI badges).
pub fn proxy_active(project: &Project, media: &Media) -> bool {
    resolve_media_path(project, media, MediaUse::Preview) != Path::new(&media.path)
}

/// Proxy height choices offered by the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyHeight {
    P540,
    P720,
}

impl ProxyHeight {
    pub fn pixels(&self) -> u32 {
        match self {
            ProxyHeight::P540 => 540,
            ProxyHeight::P720 => 720,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ProxyHeight::P540 => "540p",
            ProxyHeight::P720 => "720p",
        }
    }
}

impl Default for ProxyHeight {
    fn default() -> Self {
        ProxyHeight::P720
    }
}

#[derive(Debug, Clone)]
pub struct ProxyOptions {
    pub height: ProxyHeight,
    /// Regenerate even when the output file already exists.
    pub overwrite: bool,
}

impl Default for ProxyOptions {
    fn default() -> Self {
        ProxyOptions {
            height: ProxyHeight::P720,
            overwrite: false,
        }
    }
}

/// Deterministic proxy file name for a source: hash of the source
/// path plus its modification time (so replacing the source file
/// invalidates the old proxy) and the proxy height. Pure function.
pub fn proxy_file_name(
    source_path: &str,
    mtime_unix_secs: i64,
    mtime_nanos: u32,
    height: ProxyHeight,
) -> String {
    let key = format!(
        "{source_path}|{mtime_unix_secs}.{mtime_nanos:09}|{}",
        height.pixels()
    );
    format!(
        "proxy-{:016x}-{}p.mp4",
        fnv1a(key.as_bytes()),
        height.pixels()
    )
}

/// The path [`generate_proxy`] would write for `source` inside
/// `out_dir` (reads the source's mtime; a missing source hashes as
/// mtime 0 and generation will fail later with a clear error).
pub fn proxy_output_path(source: &Path, out_dir: &Path, height: ProxyHeight) -> PathBuf {
    let (secs, nanos) = std::fs::metadata(source)
        .and_then(|m| m.modified())
        .map(|t| match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                (-(d.as_secs() as i64), d.subsec_nanos())
            }
        })
        .unwrap_or((0, 0));
    out_dir.join(proxy_file_name(
        &source.to_string_lossy(),
        secs,
        nanos,
        height,
    ))
}

/// Generates a proxy for `source` into `out_dir` (created if needed)
/// and returns its path: height capped at the chosen proxy height
/// (never upscaled), libx264 veryfast CRF 23, AAC 128 kbps when the
/// source has audio. Progress is reported as 0.0..=1.0 from
/// ffmpeg's `-progress` stream; setting `cancel` kills ffmpeg,
/// removes the partial file and returns [`MediaError::Cancelled`].
/// An existing non-empty output is reused unless
/// `options.overwrite` is set (progress jumps straight to 1.0).
pub fn generate_proxy(
    tools: &FfmpegTools,
    source: &Path,
    out_dir: &Path,
    options: &ProxyOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(f64),
) -> Result<PathBuf, MediaError> {
    let info = probe_media(tools, source)?;
    if info.kind != MediaKind::Video {
        return Err(MediaError::ProxyFailed(format!(
            "{} は映像素材ではないためプロキシを作れません",
            source.display()
        )));
    }
    std::fs::create_dir_all(out_dir).map_err(|e| MediaError::Io(e.to_string()))?;
    let out_path = proxy_output_path(source, out_dir, options.height);
    if !options.overwrite {
        if let Ok(meta) = std::fs::metadata(&out_path) {
            if meta.len() > 0 {
                progress(1.0);
                return Ok(out_path);
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }
    // Write to a temp sibling and rename, so a cancelled/crashed
    // generation never leaves a truncated file at the final path
    // (which the reuse check above would then trust).
    let tmp_path = out_path.with_extension("part.mp4");
    let height = options.height.pixels();
    let mut cmd = tools.ffmpeg_command();
    cmd.args(["-y", "-hide_banner", "-nostats", "-progress", "pipe:1"])
        .arg("-i")
        .arg(source)
        .args([
            "-vf",
            &format!("scale=-2:'min({height},ih)'"),
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
        ]);
    if info.has_audio {
        cmd.args(["-c:a", "aac", "-b:a", "128k"]);
    } else {
        cmd.arg("-an");
    }
    cmd.arg(&tmp_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| MediaError::Io(e.to_string()))?;
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr_pipe.read_to_string(&mut buf);
        buf
    });
    let mut cancelled = false;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines() {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            let Ok(line) = line else { break };
            if let Some(value) = line.strip_prefix("out_time_ms=") {
                if let Ok(ms) = value.trim().parse::<f64>() {
                    if info.duration > 0.0 {
                        progress((ms / 1_000_000.0 / info.duration).clamp(0.0, 1.0));
                    }
                }
            }
        }
    }
    let status = child.wait().map_err(|e| MediaError::Io(e.to_string()))?;
    let stderr = stderr_thread.join().unwrap_or_default();
    if cancelled || cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(MediaError::Cancelled);
    }
    if !status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        let tail: Vec<&str> = stderr.lines().rev().take(8).collect();
        return Err(MediaError::ProxyFailed(
            tail.into_iter().rev().collect::<Vec<_>>().join("\n"),
        ));
    }
    std::fs::rename(&tmp_path, &out_path).map_err(|e| MediaError::Io(e.to_string()))?;
    progress(1.0);
    Ok(out_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ves_core::{MediaId, Project};

    fn media_with_proxy(proxy: Option<String>) -> Media {
        Media {
            id: MediaId(1),
            path: "original.mp4".to_string(),
            kind: MediaKind::Video,
            duration: 10.0,
            width: 1920,
            height: 1080,
            fps: 30.0,
            has_audio: true,
            proxy_path: proxy,
        }
    }

    #[test]
    fn proxy_file_name_is_deterministic_and_sensitive() {
        let a = proxy_file_name("C:/video/a.mp4", 100, 5, ProxyHeight::P720);
        assert_eq!(
            a,
            proxy_file_name("C:/video/a.mp4", 100, 5, ProxyHeight::P720)
        );
        assert!(a.ends_with("-720p.mp4"), "{a}");
        // Source replaced (mtime changed) → different proxy.
        assert_ne!(
            a,
            proxy_file_name("C:/video/a.mp4", 101, 5, ProxyHeight::P720)
        );
        assert_ne!(
            a,
            proxy_file_name("C:/video/b.mp4", 100, 5, ProxyHeight::P720)
        );
        assert_ne!(
            a,
            proxy_file_name("C:/video/a.mp4", 100, 5, ProxyHeight::P540)
        );
    }

    #[test]
    fn resolve_prefers_proxy_for_preview_only() {
        let dir = std::env::temp_dir().join(format!("ves-proxy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let proxy_file = dir.join("p.mp4");
        std::fs::write(&proxy_file, b"x").unwrap();
        let media = media_with_proxy(Some(proxy_file.to_string_lossy().into_owned()));
        let mut project = Project::new("t", 1920, 1080, 30.0);
        assert_eq!(
            resolve_media_path(&project, &media, MediaUse::Preview),
            proxy_file
        );
        assert_eq!(
            resolve_media_path(&project, &media, MediaUse::Export),
            PathBuf::from("original.mp4")
        );
        assert!(proxy_active(&project, &media));
        // Toggle off → original everywhere.
        project.use_proxies = false;
        assert_eq!(
            resolve_media_path(&project, &media, MediaUse::Preview),
            PathBuf::from("original.mp4")
        );
        assert!(!proxy_active(&project, &media));
        // Missing proxy file → fall back, never break preview.
        project.use_proxies = true;
        let missing = media_with_proxy(Some(dir.join("gone.mp4").to_string_lossy().into_owned()));
        assert_eq!(
            resolve_media_path(&project, &missing, MediaUse::Preview),
            PathBuf::from("original.mp4")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
