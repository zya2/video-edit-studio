//! Timeline evaluation: given a timeline time, decide what each track
//! shows. This is a pure function of the project; preview and export
//! both consume it so they can never disagree about the picture.

use crate::model::*;

/// What one track contributes at the evaluated instant.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipEval {
    pub clip_id: ClipId,
    pub media_id: MediaId,
    /// Source time to read from the media at this instant.
    pub source_time: f64,
    pub volume: f64,
    pub opacity: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrackEval {
    pub track_id: TrackId,
    pub kind: TrackKind,
    pub hidden: bool,
    pub muted: bool,
    /// `None` when the track shows nothing at this instant (gap, or the
    /// track is hidden/muted for its kind).
    pub clip: Option<ClipEval>,
}

/// Evaluates every track at timeline time `t`, in track order (later
/// video tracks composite on top of earlier ones).
pub fn evaluate(project: &Project, t: f64) -> Vec<TrackEval> {
    project
        .tracks
        .iter()
        .map(|track| {
            let suppressed = match track.kind {
                TrackKind::Video => track.hidden,
                TrackKind::Audio => track.muted,
            };
            let clip = if suppressed {
                None
            } else {
                track.clip_at(t).map(|c| ClipEval {
                    clip_id: c.id,
                    media_id: c.media_id,
                    source_time: c.source_time_at(t),
                    volume: c.volume,
                    opacity: c.opacity,
                })
            };
            TrackEval {
                track_id: track.id,
                kind: track.kind,
                hidden: track.hidden,
                muted: track.muted,
                clip,
            }
        })
        .collect()
}

/// The topmost visible video clip at `t` (what a simple preview shows
/// first), if any.
pub fn top_video_clip_at<'a>(project: &'a Project, t: f64) -> Option<(&'a Track, &'a Clip)> {
    project
        .tracks
        .iter()
        .rev()
        .filter(|track| track.kind == TrackKind::Video && !track.hidden)
        .find_map(|track| track.clip_at(t).map(|c| (track, c)))
}

/// All visible video clips at `t`, bottom track first (compositing
/// order for the preview).
pub fn visible_video_clips_at<'a>(project: &'a Project, t: f64) -> Vec<(&'a Track, &'a Clip)> {
    project
        .tracks
        .iter()
        .filter(|track| track.kind == TrackKind::Video && !track.hidden)
        .filter_map(|track| track.clip_at(t).map(|c| (track, c)))
        .collect()
}
