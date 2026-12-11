//! ves-core: the GUI-independent heart of video-edit-studio.
//!
//! - [`model`]: project/track/clip/media data shapes.
//! - [`editor`]: undoable editing commands (split, trim, move, ripple…).
//! - [`eval`]: pure timeline evaluation shared by preview and export.
//! - [`io`]: `.vesproj` JSON save/load and autosave recovery.

pub mod editor;
pub mod eval;
pub mod io;
pub mod model;

pub use editor::{EditError, Editor, NewClip};
pub use eval::{evaluate, top_video_clip_at, visible_video_clips_at, ClipEval, TrackEval};
pub use model::{
    Clip, ClipId, Media, MediaId, MediaKind, Project, Track, TrackId, TrackKind, EPS,
};
