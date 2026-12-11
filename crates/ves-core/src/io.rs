//! Project file I/O and autosave bookkeeping.
//!
//! The project file is plain JSON (`.vesproj`). Autosave writes to a
//! sibling file `<project>.vesproj.autosave`; on open, a newer autosave
//! file means the previous session ended without a clean save and the
//! autosave should be offered as recovery.

use crate::model::Project;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Default autosave interval.
pub const AUTOSAVE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum IoError {
    Io(std::io::Error),
    Json(serde_json::Error),
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IoError::Io(e) => write!(f, "ファイルの読み書きに失敗しました: {e}"),
            IoError::Json(e) => write!(f, "プロジェクトファイルの形式が不正です: {e}"),
        }
    }
}

impl std::error::Error for IoError {}

impl From<std::io::Error> for IoError {
    fn from(e: std::io::Error) -> Self {
        IoError::Io(e)
    }
}

impl From<serde_json::Error> for IoError {
    fn from(e: serde_json::Error) -> Self {
        IoError::Json(e)
    }
}

pub fn project_to_json(project: &Project) -> Result<String, IoError> {
    Ok(serde_json::to_string_pretty(project)?)
}

pub fn project_from_json(text: &str) -> Result<Project, IoError> {
    Ok(serde_json::from_str(text)?)
}

/// Saves atomically enough for a desktop editor: write to a temp file in
/// the same directory, then rename over the target, so a crash mid-save
/// cannot truncate the previous good project file.
pub fn save_project(project: &Project, path: &Path) -> Result<(), IoError> {
    let text = project_to_json(project)?;
    let tmp = path.with_extension("vesproj.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load_project(path: &Path) -> Result<Project, IoError> {
    let text = std::fs::read_to_string(path)?;
    project_from_json(&text)
}

/// The autosave sibling path for a project file:
/// `foo.vesproj` → `foo.vesproj.autosave`.
pub fn autosave_path(project_path: &Path) -> PathBuf {
    let mut name = project_path.as_os_str().to_owned();
    name.push(".autosave");
    PathBuf::from(name)
}

pub fn save_autosave(project: &Project, project_path: &Path) -> Result<PathBuf, IoError> {
    let path = autosave_path(project_path);
    std::fs::write(&path, project_to_json(project)?)?;
    Ok(path)
}

/// Returns the autosave path when a recovery file exists and is newer
/// than the project file itself (or the project file is missing).
pub fn find_recovery(project_path: &Path) -> Option<PathBuf> {
    let auto = autosave_path(project_path);
    let auto_time = std::fs::metadata(&auto).and_then(|m| m.modified()).ok()?;
    let project_time = std::fs::metadata(project_path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH);
    if auto_time > project_time {
        Some(auto)
    } else {
        None
    }
}

/// Pure autosave decision: save when the project is dirty and at least
/// `interval` has passed since the last save/autosave.
pub fn should_autosave(dirty: bool, since_last_save: Duration, interval: Duration) -> bool {
    dirty && since_last_save >= interval
}
