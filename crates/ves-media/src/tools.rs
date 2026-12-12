//! FFmpeg tool discovery and media probing (ffprobe).

use crate::MediaError;
use std::path::{Path, PathBuf};
use std::process::Command;
use ves_core::MediaKind;

#[derive(Debug, Clone)]
pub struct FfmpegTools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

fn exe_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

fn find_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// Search order: the folder containing this executable (where the release
/// zip bundles ffmpeg.exe/ffprobe.exe), its `ffmpeg` subfolder, then PATH.
pub fn find_tools() -> Result<FfmpegTools, MediaError> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.to_path_buf());
            dirs.push(parent.join("ffmpeg"));
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path_var));
    }
    let ffmpeg = find_in_dirs(&exe_name("ffmpeg"), &dirs);
    let ffprobe = find_in_dirs(&exe_name("ffprobe"), &dirs);
    match (ffmpeg, ffprobe) {
        (Some(ffmpeg), Some(ffprobe)) => Ok(FfmpegTools { ffmpeg, ffprobe }),
        _ => Err(MediaError::FfmpegNotFound),
    }
}

/// Suppresses the console window Windows would otherwise open for a
/// child process spawned from a GUI app. Without CREATE_NO_WINDOW every
/// ffmpeg/ffprobe spawn flashes a CMD window on screen. Every child
/// process in ves-media (ffmpeg, ffprobe, whisper-cli) must go
/// through this.
pub fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// A `Command` for an arbitrary helper binary (e.g. whisper-cli)
/// with the console window suppressed, same as ffmpeg spawns.
pub fn helper_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    no_window(&mut cmd);
    cmd
}

/// A `Command` that opens `path` in the OS file manager
/// (Explorer / Finder / xdg-open), console window suppressed like
/// every other child process. Spawn it and drop the child:
/// explorer.exe exits non-zero even on success, so the exit status
/// must not be treated as an error.
pub fn open_folder_command(path: &Path) -> Command {
    #[cfg(windows)]
    let program = "explorer.exe";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(any(windows, target_os = "macos")))]
    let program = "xdg-open";
    let mut cmd = helper_command(Path::new(program));
    cmd.arg(path);
    cmd
}

impl FfmpegTools {
    pub fn ffmpeg_command(&self) -> Command {
        let mut cmd = Command::new(&self.ffmpeg);
        no_window(&mut cmd);
        cmd
    }

    pub fn ffprobe_command(&self) -> Command {
        let mut cmd = Command::new(&self.ffprobe);
        no_window(&mut cmd);
        cmd
    }
}

/// Information about a media file, as reported by ffprobe.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    pub kind: MediaKind,
    /// Seconds; 0.0 for images.
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub has_audio: bool,
}

fn parse_rate(rate: &str) -> f64 {
    if let Some((num, den)) = rate.split_once('/') {
        let num: f64 = num.parse().unwrap_or(0.0);
        let den: f64 = den.parse().unwrap_or(0.0);
        if den > 0.0 {
            return num / den;
        }
        return 0.0;
    }
    rate.parse().unwrap_or(0.0)
}

/// Parses `ffprobe -print_format json -show_format -show_streams` output.
/// Kept separate from process execution so it is unit-testable.
pub fn parse_probe_json(text: &str) -> Result<MediaInfo, MediaError> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| MediaError::ProbeFailed(e.to_string()))?;
    let streams = value
        .get("streams")
        .and_then(|s| s.as_array())
        .ok_or_else(|| MediaError::ProbeFailed("ストリーム情報がありません".into()))?;

    let mut width = 0u32;
    let mut height = 0u32;
    let mut fps = 0.0f64;
    let mut has_video = false;
    let mut has_audio = false;
    let mut stream_duration = 0.0f64;

    for stream in streams {
        match stream.get("codec_type").and_then(|v| v.as_str()) {
            Some("video") => {
                // Attached pictures (album art) report as video streams
                // with disposition attached_pic; ignore those.
                let attached = stream
                    .get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if attached != 0 {
                    continue;
                }
                has_video = true;
                width = stream.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                height = stream.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                let rate = stream
                    .get("avg_frame_rate")
                    .and_then(|v| v.as_str())
                    .filter(|r| *r != "0/0")
                    .or_else(|| stream.get("r_frame_rate").and_then(|v| v.as_str()))
                    .unwrap_or("0/1");
                fps = parse_rate(rate);
                if let Some(d) = stream
                    .get("duration")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                {
                    stream_duration = stream_duration.max(d);
                }
            }
            Some("audio") => {
                has_audio = true;
                if let Some(d) = stream
                    .get("duration")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                {
                    stream_duration = stream_duration.max(d);
                }
            }
            _ => {}
        }
    }

    let format_duration = value
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let duration = format_duration.max(stream_duration);

    let kind = if has_video && duration > 0.05 {
        MediaKind::Video
    } else if has_video {
        // A video stream with no meaningful duration is a still image.
        MediaKind::Image
    } else if has_audio {
        MediaKind::Audio
    } else {
        return Err(MediaError::ProbeFailed(
            "映像・音声ストリームが見つかりません".into(),
        ));
    };

    Ok(MediaInfo {
        kind,
        duration: if kind == MediaKind::Image {
            0.0
        } else {
            duration
        },
        width,
        height,
        fps,
        has_audio,
    })
}

pub fn probe_media(tools: &FfmpegTools, path: &Path) -> Result<MediaInfo, MediaError> {
    let output = tools
        .ffprobe_command()
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    if !output.status.success() {
        return Err(MediaError::ProbeFailed(format!(
            "{} の情報を取得できませんでした",
            path.display()
        )));
    }
    parse_probe_json(&String::from_utf8_lossy(&output.stdout))
}
