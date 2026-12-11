//! ves-media: FFmpeg integration for video-edit-studio.
//!
//! Everything runs the external `ffmpeg`/`ffprobe` binaries (found next
//! to the executable or on PATH). Keeping FFmpeg out-of-process means an
//! encoder crash can never take the editor down with it.

pub mod export;
pub mod expr;
pub mod frame;
pub mod graph;
pub mod preview;
pub mod text;
pub mod tools;

pub use export::{
    build_export_plan, export_mp4, list_encoders, parse_encoders, pick_encoder, ExportInput,
    ExportOptions, ExportPlan, ExportReport, ENCODER_PREFERENCE,
};
pub use frame::{extract_frame, peaks_from_f32le, waveform_peaks, Frame};
pub use preview::{
    build_preview_audio_plan, build_preview_video_plan, AudioShared, PreviewAudio,
    PreviewAudioPlan, PreviewEngine, PreviewInput, PreviewScale, PreviewVideoPlan,
};
pub use text::{ensure_text_png, ensure_text_renders, find_font, text_cache_path, TextRender};
pub use tools::{find_tools, parse_probe_json, probe_media, FfmpegTools, MediaInfo};

#[derive(Debug, Clone, PartialEq)]
pub enum MediaError {
    FfmpegNotFound,
    ProbeFailed(String),
    ExportFailed(String),
    FrameFailed(String),
    NoAudioStream(String),
    EmptyProject,
    Io(String),
    /// The export was cancelled via `ExportOptions::cancel`; the
    /// partial output file was removed.
    Cancelled,
    /// Telop PNG rendering failed (e.g. no usable font found).
    TextRenderFailed(String),
}

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaError::FfmpegNotFound => write!(
                f,
                "FFmpegが見つかりません。ffmpeg.exe と ffprobe.exe をこのソフトと同じフォルダに置くか、PATHの通った場所にインストールしてください"
            ),
            MediaError::ProbeFailed(msg) => write!(f, "素材情報の取得に失敗しました: {msg}"),
            MediaError::ExportFailed(msg) => write!(f, "書き出しに失敗しました:\n{msg}"),
            MediaError::FrameFailed(msg) => write!(f, "プレビュー取得に失敗しました: {msg}"),
            MediaError::NoAudioStream(path) => {
                write!(f, "{path} には音声ストリームがありません")
            }
            MediaError::EmptyProject => {
                write!(f, "タイムラインにクリップがありません")
            }
            MediaError::Io(msg) => write!(f, "入出力エラー: {msg}"),
            MediaError::Cancelled => write!(f, "書き出しをキャンセルしました"),
            MediaError::TextRenderFailed(msg) => {
                write!(f, "テロップの描画に失敗しました: {msg}")
            }
        }
    }
}

impl std::error::Error for MediaError {}
