//! Timeline evaluation: given a timeline time, decide what each track
//! shows. This is a pure function of the project; preview and export
//! both consume it so they can never disagree about the picture.
//!
//! Phase 2: the evaluated clip carries its keyframed transform and
//! volume, its speed, effects, audio fades and kind (text clips carry
//! their [`TextProps`] inside [`ClipKind::Text`]). Track evaluation
//! also resolves solo: when any track of a kind is soloed, non-solo
//! tracks of that kind contribute nothing.

use crate::model::*;

/// What one track contributes at the evaluated instant.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipEval {
    pub clip_id: ClipId,
    /// The clip's media, or `None` for a text clip (renderers skip
    /// media lookup for text and use `kind` instead).
    pub media_id: Option<MediaId>,
    /// Source time to read from the media at this instant
    /// (speed-aware; for text clips this is the clip-relative time).
    pub source_time: f64,
    /// Keyframed clip volume at this instant. The audible gain is
    /// `volume * fade_gain * track volume` (track volume/pan ride on
    /// [`TrackEval`]).
    pub volume: f64,
    /// Evaluated opacity (same as `transform.opacity`, kept as a
    /// convenience for simple renderers).
    pub opacity: f64,
    /// Keyframed transform at this instant.
    pub transform: Transform,
    pub speed: f64,
    pub reverse: bool,
    pub freeze_at: Option<f64>,
    pub effects: Effects,
    pub audio_fade_in: f64,
    pub audio_fade_out: f64,
    /// Linear fade multiplier at this instant (see
    /// [`Clip::fade_gain_at`]).
    pub fade_gain: f64,
    /// Media reference or text properties.
    pub kind: ClipKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackEval {
    pub track_id: TrackId,
    pub kind: TrackKind,
    pub hidden: bool,
    pub muted: bool,
    pub volume: f64,
    pub pan: f64,
    pub solo: bool,
    /// `None` when the track shows nothing at this instant (gap, or
    /// the track is hidden/muted/solo-suppressed for its kind).
    pub clip: Option<ClipEval>,
}

fn any_solo(project: &Project, kind: TrackKind) -> bool {
    project.tracks.iter().any(|t| t.kind == kind && t.solo)
}

/// Whether a track is suppressed by hidden/muted/solo at evaluation
/// time (video tracks by `hidden`, audio tracks by `muted`, both by
/// another track's solo of the same kind).
fn track_suppressed(project: &Project, track: &Track) -> bool {
    let base = match track.kind {
        TrackKind::Video => track.hidden,
        TrackKind::Audio => track.muted,
    };
    base || (any_solo(project, track.kind) && !track.solo)
}

/// Evaluates every track at timeline time `t`, in track order (later
/// video tracks composite on top of earlier ones).
pub fn evaluate(project: &Project, t: f64) -> Vec<TrackEval> {
    project
        .tracks
        .iter()
        .map(|track| {
            let clip = if track_suppressed(project, track) {
                None
            } else {
                track.clip_at(t).map(|c| {
                    let transform = c.transform_at(t);
                    ClipEval {
                        clip_id: c.id,
                        media_id: c.media_id(),
                        source_time: c.source_time_at(t),
                        volume: c.volume_at(t),
                        opacity: transform.opacity,
                        transform,
                        speed: c.speed_at_rel(c.rel_time(t)),
                        reverse: c.reverse,
                        freeze_at: c.freeze_at,
                        effects: c.effects.clone(),
                        audio_fade_in: c.audio_fade_in,
                        audio_fade_out: c.audio_fade_out,
                        fade_gain: c.fade_gain_at(t),
                        kind: c.kind.clone(),
                    }
                })
            };
            TrackEval {
                track_id: track.id,
                kind: track.kind,
                hidden: track.hidden,
                muted: track.muted,
                volume: track.volume,
                pan: track.pan,
                solo: track.solo,
                clip,
            }
        })
        .collect()
}

/// The topmost visible video clip at `t` (what a simple preview shows
/// first), if any. May be a text clip; callers that need media should
/// check [`Clip::media_id`].
pub fn top_video_clip_at<'a>(project: &'a Project, t: f64) -> Option<(&'a Track, &'a Clip)> {
    project
        .tracks
        .iter()
        .rev()
        .filter(|track| track.kind == TrackKind::Video && !track_suppressed(project, track))
        .find_map(|track| track.clip_at(t).map(|c| (track, c)))
}

/// All visible video clips at `t`, bottom track first (compositing
/// order for the preview). Includes text clips.
pub fn visible_video_clips_at<'a>(project: &'a Project, t: f64) -> Vec<(&'a Track, &'a Clip)> {
    project
        .tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Video && !track_suppressed(project, track))
        .filter_map(|track| track.clip_at(t).map(|c| (track, c)))
        .collect()
}
