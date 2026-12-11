//! ves-core: the GUI-independent heart of video-edit-studio.
//!
//! - [`model`]: project/track/clip/media data shapes (Phase 2:
//!   keyframes, text clips, transitions, effects, speed, fades,
//!   markers).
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
    eval_keyframes, split_keyframes, Clip, ClipId, ClipKind, Crop, Effects, Interp, Keyframe,
    KeyframeProp, Keyframes, Marker, Media, MediaId, MediaKind, Project, TextProps, Track, TrackId,
    TrackKind, Transform, Transition, TransitionId, TransitionKind, EPS, FPS_PRESETS, MAX_SPEED,
    MAX_TRACK_VOLUME, MIN_SPEED, RESOLUTION_PRESETS,
};
