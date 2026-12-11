//! Editing operations with undo/redo.
//!
//! Every mutation goes through a [`Command`]. Applying a command returns
//! its inverse, which is what the undo stack stores; this keeps undo
//! exact (including ripple deletes that shift many clips) without
//! snapshotting the whole project on every edit.

use crate::model::*;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum EditError {
    TrackNotFound(TrackId),
    ClipNotFound(ClipId),
    MediaNotFound(MediaId),
    /// The operation would make two clips overlap on one track.
    Overlap { track: TrackId },
    /// The track is locked.
    LockedTrack(TrackId),
    /// A numeric range (in/out/duration/start) is invalid.
    InvalidRange(String),
    /// Split point is not strictly inside the clip.
    SplitOutsideClip,
    /// Media kind does not fit the track kind (e.g. audio-only media on
    /// a video track).
    KindMismatch,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::TrackNotFound(_) => write!(f, "トラックが見つかりません"),
            EditError::ClipNotFound(_) => write!(f, "クリップが見つかりません"),
            EditError::MediaNotFound(_) => write!(f, "素材が見つかりません"),
            EditError::Overlap { .. } => {
                write!(f, "同じトラックのクリップと重なってしまいます")
            }
            EditError::LockedTrack(_) => write!(f, "トラックがロックされています"),
            EditError::InvalidRange(msg) => write!(f, "範囲が不正です: {msg}"),
            EditError::SplitOutsideClip => {
                write!(f, "分割位置がクリップの内側ではありません")
            }
            EditError::KindMismatch => {
                write!(f, "素材の種類がトラックに合いません")
            }
        }
    }
}

impl std::error::Error for EditError {}

/// Parameters for placing a new clip. The clip id is allocated by the
/// editor so that redo can recreate the identical clip.
#[derive(Debug, Clone, PartialEq)]
pub struct NewClip {
    pub media_id: MediaId,
    pub timeline_start: f64,
    pub source_in: f64,
    pub duration: f64,
}

#[derive(Debug, Clone, PartialEq)]
enum Command {
    InsertClip {
        track: TrackId,
        clip: Clip,
    },
    RemoveClip {
        track: TrackId,
        clip_id: ClipId,
    },
    /// Restores a removed clip and the pre-ripple positions of shifted
    /// clips. Only produced as the inverse of a ripple delete.
    RestoreRipple {
        track: TrackId,
        removed: Clip,
        shifted: Vec<(ClipId, f64)>,
    },
    RippleDelete {
        track: TrackId,
        clip_id: ClipId,
    },
    /// Replaces a clip's placement fields (start/in/duration). Move and
    /// trim are both expressed through this so their inverses are exact.
    SetPlacement {
        track: TrackId,
        clip_id: ClipId,
        timeline_start: f64,
        source_in: f64,
        duration: f64,
    },
    SetClipProps {
        track: TrackId,
        clip_id: ClipId,
        volume: f64,
        opacity: f64,
    },
    SplitClip {
        track: TrackId,
        clip_id: ClipId,
        at: f64,
        /// Id for the right-hand part, pre-allocated for redo stability.
        new_clip_id: ClipId,
    },
    /// Inverse of a split: removes the right part and restores the
    /// original clip wholesale.
    Unsplit {
        track: TrackId,
        original: Clip,
        created_id: ClipId,
        /// The split point, so redo can split at the same place.
        at: f64,
    },
    SetTrackFlags {
        track: TrackId,
        locked: bool,
        muted: bool,
        hidden: bool,
    },
    /// Moves a clip between tracks. `clip` carries the placement the
    /// clip should have after the move; the inverse carries the old one.
    MoveClipToTrack {
        from: TrackId,
        to: TrackId,
        clip: Clip,
    },
}

fn check_track_writable(project: &Project, track_id: TrackId) -> Result<&Track, EditError> {
    let track = project
        .track(track_id)
        .ok_or(EditError::TrackNotFound(track_id))?;
    if track.locked {
        return Err(EditError::LockedTrack(track_id));
    }
    Ok(track)
}

fn validate_placement(
    project: &Project,
    track_id: TrackId,
    candidate: &Clip,
    ignore: Option<ClipId>,
) -> Result<(), EditError> {
    let track = check_track_writable(project, track_id)?;
    let media = project
        .media(candidate.media_id)
        .ok_or(EditError::MediaNotFound(candidate.media_id))?;
    match (track.kind, media.kind) {
        (TrackKind::Video, MediaKind::Audio) => return Err(EditError::KindMismatch),
        (TrackKind::Audio, MediaKind::Image) => return Err(EditError::KindMismatch),
        (TrackKind::Audio, MediaKind::Video) if !media.has_audio => {
            return Err(EditError::KindMismatch)
        }
        _ => {}
    }
    if candidate.timeline_start < -EPS {
        return Err(EditError::InvalidRange(
            "タイムライン開始位置が負です".into(),
        ));
    }
    if !media.range_fits(candidate.source_in, candidate.duration) {
        return Err(EditError::InvalidRange(
            "素材の範囲を超えています".into(),
        ));
    }
    if track.would_overlap(candidate, ignore) {
        return Err(EditError::Overlap { track: track_id });
    }
    Ok(())
}

impl Command {
    /// Applies the command and returns its inverse.
    fn apply(self, project: &mut Project) -> Result<Command, EditError> {
        match self {
            Command::InsertClip { track, clip } => {
                validate_placement(project, track, &clip, None)?;
                let clip_id = clip.id;
                let t = project.track_mut(track).unwrap();
                t.clips.push(clip);
                t.sort_clips();
                Ok(Command::RemoveClip {
                    track,
                    clip_id,
                })
            }
            Command::RemoveClip { track, clip_id } => {
                check_track_writable(project, track)?;
                let t = project.track_mut(track).unwrap();
                let index = t
                    .clip_index(clip_id)
                    .ok_or(EditError::ClipNotFound(clip_id))?;
                let removed = t.clips.remove(index);
                Ok(Command::InsertClip {
                    track,
                    clip: removed,
                })
            }
            Command::RippleDelete { track, clip_id } => {
                check_track_writable(project, track)?;
                let t = project.track_mut(track).unwrap();
                let index = t
                    .clip_index(clip_id)
                    .ok_or(EditError::ClipNotFound(clip_id))?;
                let removed = t.clips.remove(index);
                let gap = removed.duration;
                let mut shifted = Vec::new();
                for clip in t.clips.iter_mut() {
                    if clip.timeline_start >= removed.timeline_end() - EPS {
                        shifted.push((clip.id, clip.timeline_start));
                        clip.timeline_start -= gap;
                    }
                }
                t.sort_clips();
                Ok(Command::RestoreRipple {
                    track,
                    removed,
                    shifted,
                })
            }
            Command::RestoreRipple {
                track,
                removed,
                shifted,
            } => {
                let t = project
                    .track_mut(track)
                    .ok_or(EditError::TrackNotFound(track))?;
                for (id, start) in &shifted {
                    if let Some(clip) = t.clip_mut(*id) {
                        clip.timeline_start = *start;
                    }
                }
                let removed_id = removed.id;
                t.clips.push(removed);
                t.sort_clips();
                Ok(Command::RippleDelete {
                    track,
                    clip_id: removed_id,
                })
            }
            Command::SetPlacement {
                track,
                clip_id,
                timeline_start,
                source_in,
                duration,
            } => {
                let old = {
                    let t = check_track_writable(project, track)?;
                    let clip = t.clip(clip_id).ok_or(EditError::ClipNotFound(clip_id))?;
                    let mut candidate = clip.clone();
                    candidate.timeline_start = timeline_start;
                    candidate.source_in = source_in;
                    candidate.duration = duration;
                    validate_placement(project, track, &candidate, Some(clip_id))?;
                    (clip.timeline_start, clip.source_in, clip.duration)
                };
                let t = project.track_mut(track).unwrap();
                let clip = t.clip_mut(clip_id).unwrap();
                clip.timeline_start = timeline_start;
                clip.source_in = source_in;
                clip.duration = duration;
                t.sort_clips();
                Ok(Command::SetPlacement {
                    track,
                    clip_id,
                    timeline_start: old.0,
                    source_in: old.1,
                    duration: old.2,
                })
            }
            Command::SetClipProps {
                track,
                clip_id,
                volume,
                opacity,
            } => {
                if volume < 0.0 || !(0.0..=1.0).contains(&opacity) {
                    return Err(EditError::InvalidRange(
                        "音量は0以上、不透明度は0〜1です".into(),
                    ));
                }
                check_track_writable(project, track)?;
                let t = project.track_mut(track).unwrap();
                let clip = t
                    .clip_mut(clip_id)
                    .ok_or(EditError::ClipNotFound(clip_id))?;
                let old = (clip.volume, clip.opacity);
                clip.volume = volume;
                clip.opacity = opacity;
                Ok(Command::SetClipProps {
                    track,
                    clip_id,
                    volume: old.0,
                    opacity: old.1,
                })
            }
            Command::SplitClip {
                track,
                clip_id,
                at,
                new_clip_id,
            } => {
                let original = {
                    let t = check_track_writable(project, track)?;
                    let clip = t.clip(clip_id).ok_or(EditError::ClipNotFound(clip_id))?;
                    if at <= clip.timeline_start + EPS || at >= clip.timeline_end() - EPS {
                        return Err(EditError::SplitOutsideClip);
                    }
                    clip.clone()
                };
                let mut right = original.clone();
                right.id = new_clip_id;
                right.timeline_start = at;
                right.source_in = original.source_time_at(at);
                right.duration = original.timeline_end() - at;
                let t = project.track_mut(track).unwrap();
                let left = t.clip_mut(clip_id).unwrap();
                left.duration = at - original.timeline_start;
                t.clips.push(right);
                t.sort_clips();
                Ok(Command::Unsplit {
                    track,
                    original,
                    created_id: new_clip_id,
                    at,
                })
            }
            Command::Unsplit {
                track,
                original,
                created_id,
                at,
            } => {
                let t = project
                    .track_mut(track)
                    .ok_or(EditError::TrackNotFound(track))?;
                if let Some(index) = t.clip_index(created_id) {
                    t.clips.remove(index);
                }
                let original_id = original.id;
                if let Some(clip) = t.clip_mut(original_id) {
                    *clip = original;
                }
                t.sort_clips();
                Ok(Command::SplitClip {
                    track,
                    clip_id: original_id,
                    at,
                    new_clip_id: created_id,
                })
            }
            Command::SetTrackFlags {
                track,
                locked,
                muted,
                hidden,
            } => {
                let t = project
                    .track_mut(track)
                    .ok_or(EditError::TrackNotFound(track))?;
                let old = (t.locked, t.muted, t.hidden);
                t.locked = locked;
                t.muted = muted;
                t.hidden = hidden;
                Ok(Command::SetTrackFlags {
                    track,
                    locked: old.0,
                    muted: old.1,
                    hidden: old.2,
                })
            }
            Command::MoveClipToTrack { from, to, clip } => {
                validate_placement(project, to, &clip, None)?;
                check_track_writable(project, from)?;
                let old = {
                    let t = project.track_mut(from).unwrap();
                    let index = t
                        .clip_index(clip.id)
                        .ok_or(EditError::ClipNotFound(clip.id))?;
                    t.clips.remove(index)
                };
                let t = project.track_mut(to).unwrap();
                t.clips.push(clip);
                t.sort_clips();
                Ok(Command::MoveClipToTrack {
                    from: to,
                    to: from,
                    clip: old,
                })
            }
        }
    }
}

/// A project plus its undo/redo history. All GUI editing goes through
/// this type so that every change is undoable.
#[derive(Debug, Clone)]
pub struct Editor {
    pub project: Project,
    undo_stack: Vec<Command>,
    redo_stack: Vec<Command>,
    /// Set when the project changed since the last save.
    pub dirty: bool,
}

impl Editor {
    pub fn new(project: Project) -> Self {
        Editor {
            project,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            dirty: false,
        }
    }

    fn execute(&mut self, command: Command) -> Result<(), EditError> {
        let inverse = command.apply(&mut self.project)?;
        self.undo_stack.push(inverse);
        self.redo_stack.clear();
        self.dirty = true;
        Ok(())
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo(&mut self) -> Result<bool, EditError> {
        let Some(command) = self.undo_stack.pop() else {
            return Ok(false);
        };
        let inverse = command.apply(&mut self.project)?;
        self.redo_stack.push(inverse);
        self.dirty = true;
        Ok(true)
    }

    pub fn redo(&mut self) -> Result<bool, EditError> {
        let Some(command) = self.redo_stack.pop() else {
            return Ok(false);
        };
        let inverse = command.apply(&mut self.project)?;
        self.undo_stack.push(inverse);
        self.dirty = true;
        Ok(true)
    }

    /// Registers media and returns its id. Media registration is not an
    /// undoable edit (it does not change the timeline).
    pub fn add_media(
        &mut self,
        path: impl Into<String>,
        kind: MediaKind,
        duration: f64,
        width: u32,
        height: u32,
        fps: f64,
        has_audio: bool,
    ) -> MediaId {
        let id = MediaId(self.project.alloc_id());
        self.project.media.push(Media {
            id,
            path: path.into(),
            kind,
            duration,
            width,
            height,
            fps,
            has_audio,
        });
        self.dirty = true;
        id
    }

    /// Places a clip on a track. Returns the new clip id.
    pub fn add_clip(&mut self, track: TrackId, new: NewClip) -> Result<ClipId, EditError> {
        let clip = Clip {
            id: ClipId(self.project.alloc_id()),
            media_id: new.media_id,
            timeline_start: new.timeline_start,
            source_in: new.source_in,
            duration: new.duration,
            volume: 1.0,
            opacity: 1.0,
        };
        let id = clip.id;
        self.execute(Command::InsertClip { track, clip })?;
        Ok(id)
    }

    /// Appends a clip at the end of a track (used by "add to timeline").
    pub fn append_clip(
        &mut self,
        track: TrackId,
        media_id: MediaId,
        duration: f64,
    ) -> Result<ClipId, EditError> {
        let start = self
            .project
            .track(track)
            .ok_or(EditError::TrackNotFound(track))?
            .end();
        self.add_clip(
            track,
            NewClip {
                media_id,
                timeline_start: start,
                source_in: 0.0,
                duration,
            },
        )
    }

    pub fn remove_clip(&mut self, track: TrackId, clip_id: ClipId) -> Result<(), EditError> {
        self.execute(Command::RemoveClip { track, clip_id })
    }

    /// Deletes a clip and pulls later clips on the same track left to
    /// close the gap.
    pub fn ripple_delete(&mut self, track: TrackId, clip_id: ClipId) -> Result<(), EditError> {
        self.execute(Command::RippleDelete { track, clip_id })
    }

    pub fn move_clip(
        &mut self,
        track: TrackId,
        clip_id: ClipId,
        new_start: f64,
    ) -> Result<(), EditError> {
        let clip = self
            .project
            .track(track)
            .ok_or(EditError::TrackNotFound(track))?
            .clip(clip_id)
            .ok_or(EditError::ClipNotFound(clip_id))?;
        let (source_in, duration) = (clip.source_in, clip.duration);
        self.execute(Command::SetPlacement {
            track,
            clip_id,
            timeline_start: new_start,
            source_in,
            duration,
        })
    }

    /// Moves a clip to a different track at `new_start`.
    pub fn move_clip_to_track(
        &mut self,
        from: TrackId,
        to: TrackId,
        clip_id: ClipId,
        new_start: f64,
    ) -> Result<(), EditError> {
        if from == to {
            return self.move_clip(from, clip_id, new_start);
        }
        let mut clip = self
            .project
            .track(from)
            .ok_or(EditError::TrackNotFound(from))?
            .clip(clip_id)
            .ok_or(EditError::ClipNotFound(clip_id))?
            .clone();
        clip.timeline_start = new_start;
        self.execute(Command::MoveClipToTrack { from, to, clip })
    }

    /// Trims the head: the clip's timeline start moves to `new_start`
    /// and the source in-point moves by the same amount, so the content
    /// stays aligned with the timeline.
    pub fn trim_head(
        &mut self,
        track: TrackId,
        clip_id: ClipId,
        new_start: f64,
    ) -> Result<(), EditError> {
        let clip = self
            .project
            .track(track)
            .ok_or(EditError::TrackNotFound(track))?
            .clip(clip_id)
            .ok_or(EditError::ClipNotFound(clip_id))?;
        let delta = new_start - clip.timeline_start;
        let (source_in, duration) = (clip.source_in + delta, clip.duration - delta);
        self.execute(Command::SetPlacement {
            track,
            clip_id,
            timeline_start: new_start,
            source_in,
            duration,
        })
    }

    /// Trims the tail: the clip ends at `new_end` on the timeline.
    pub fn trim_tail(
        &mut self,
        track: TrackId,
        clip_id: ClipId,
        new_end: f64,
    ) -> Result<(), EditError> {
        let clip = self
            .project
            .track(track)
            .ok_or(EditError::TrackNotFound(track))?
            .clip(clip_id)
            .ok_or(EditError::ClipNotFound(clip_id))?;
        let (start, source_in) = (clip.timeline_start, clip.source_in);
        self.execute(Command::SetPlacement {
            track,
            clip_id,
            timeline_start: start,
            source_in,
            duration: new_end - start,
        })
    }

    /// Slip edit: changes the source in-point without moving the clip.
    pub fn set_source_in(
        &mut self,
        track: TrackId,
        clip_id: ClipId,
        source_in: f64,
    ) -> Result<(), EditError> {
        let clip = self
            .project
            .track(track)
            .ok_or(EditError::TrackNotFound(track))?
            .clip(clip_id)
            .ok_or(EditError::ClipNotFound(clip_id))?;
        let (start, duration) = (clip.timeline_start, clip.duration);
        self.execute(Command::SetPlacement {
            track,
            clip_id,
            timeline_start: start,
            source_in,
            duration,
        })
    }

    /// Splits a clip at timeline time `at`. Returns the id of the new
    /// right-hand clip.
    pub fn split_clip(
        &mut self,
        track: TrackId,
        clip_id: ClipId,
        at: f64,
    ) -> Result<ClipId, EditError> {
        let new_clip_id = ClipId(self.project.alloc_id());
        self.execute(Command::SplitClip {
            track,
            clip_id,
            at,
            new_clip_id,
        })?;
        Ok(new_clip_id)
    }

    /// Splits every clip that strictly contains `at` (all tracks).
    /// Returns how many clips were split.
    pub fn split_all_at(&mut self, at: f64) -> Result<usize, EditError> {
        let targets: Vec<(TrackId, ClipId)> = self
            .project
            .tracks
            .iter()
            .filter(|t| !t.locked)
            .filter_map(|t| {
                t.clip_at(at)
                    .filter(|c| at > c.timeline_start + EPS)
                    .map(|c| (t.id, c.id))
            })
            .collect();
        let count = targets.len();
        for (track, clip) in targets {
            self.split_clip(track, clip, at)?;
        }
        Ok(count)
    }

    pub fn set_clip_props(
        &mut self,
        track: TrackId,
        clip_id: ClipId,
        volume: f64,
        opacity: f64,
    ) -> Result<(), EditError> {
        self.execute(Command::SetClipProps {
            track,
            clip_id,
            volume,
            opacity,
        })
    }

    pub fn set_track_flags(
        &mut self,
        track: TrackId,
        locked: bool,
        muted: bool,
        hidden: bool,
    ) -> Result<(), EditError> {
        self.execute(Command::SetTrackFlags {
            track,
            locked,
            muted,
            hidden,
        })
    }

    pub fn mark_saved(&mut self) {
        self.dirty = false;
    }
}
