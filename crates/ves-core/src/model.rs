//! Project data model.
//!
//! The model is deliberately plain data (serde-serialisable) so that the
//! project file (`.vesproj`, JSON) is just a dump of [`Project`]. Editing
//! operations live in [`crate::editor`]; this module only defines the
//! shapes and small derived helpers.

use serde::{Deserialize, Serialize};

/// Tolerance (seconds) for time comparisons. Two clips that touch at a
/// boundary (one ends exactly where the next starts) must not be treated
/// as overlapping because of floating point noise.
pub const EPS: f64 = 1e-6;

macro_rules! id_type {
    ($name:ident) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        pub struct $name(pub u64);
    };
}

id_type!(MediaId);
id_type!(TrackId);
id_type!(ClipId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind {
    Video,
    Audio,
    Image,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
}

/// A source file referenced by the project. The file itself is never
/// modified (non-destructive editing).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Media {
    pub id: MediaId,
    /// Path as stored in the project file. Kept as a string so project
    /// files stay readable and portable.
    pub path: String,
    pub kind: MediaKind,
    /// Length in seconds. For images this is 0.0 and means "unbounded":
    /// an image clip may have any duration.
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub has_audio: bool,
}

impl Media {
    /// Display name derived from the file name part of the path.
    pub fn display_name(&self) -> &str {
        let path = self.path.as_str();
        let cut = path.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0);
        &path[cut..]
    }

    /// Whether a source range `[source_in, source_in + duration)` fits
    /// inside this media. Images accept any range.
    pub fn range_fits(&self, source_in: f64, duration: f64) -> bool {
        if source_in < -EPS || duration <= EPS {
            return false;
        }
        match self.kind {
            MediaKind::Image => true,
            _ => source_in + duration <= self.duration + EPS,
        }
    }
}

/// One placed piece of media on a track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub id: ClipId,
    pub media_id: MediaId,
    /// Start position on the timeline, in seconds.
    pub timeline_start: f64,
    /// In-point inside the source media, in seconds.
    pub source_in: f64,
    /// Length on the timeline (and in the source; speed changes are a
    /// Phase 3 feature), in seconds.
    pub duration: f64,
    /// Linear gain, 1.0 = unity.
    pub volume: f64,
    /// 0.0 = transparent, 1.0 = opaque.
    pub opacity: f64,
}

impl Clip {
    pub fn timeline_end(&self) -> f64 {
        self.timeline_start + self.duration
    }

    pub fn source_out(&self) -> f64 {
        self.source_in + self.duration
    }

    /// Whether timeline time `t` falls inside this clip.
    pub fn contains(&self, t: f64) -> bool {
        t >= self.timeline_start - EPS && t < self.timeline_end() - EPS
    }

    /// Source time corresponding to timeline time `t`.
    pub fn source_time_at(&self, t: f64) -> f64 {
        self.source_in + (t - self.timeline_start)
    }

    /// Interval overlap test against another clip on the same track.
    /// Touching at a boundary is not an overlap.
    pub fn overlaps(&self, other: &Clip) -> bool {
        self.timeline_start < other.timeline_end() - EPS
            && other.timeline_start < self.timeline_end() - EPS
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: TrackId,
    pub kind: TrackKind,
    pub name: String,
    /// Clips are kept sorted by `timeline_start` and never overlap.
    pub clips: Vec<Clip>,
    pub locked: bool,
    pub muted: bool,
    pub hidden: bool,
}

impl Track {
    pub fn clip(&self, id: ClipId) -> Option<&Clip> {
        self.clips.iter().find(|c| c.id == id)
    }

    pub fn clip_mut(&mut self, id: ClipId) -> Option<&mut Clip> {
        self.clips.iter_mut().find(|c| c.id == id)
    }

    pub fn clip_index(&self, id: ClipId) -> Option<usize> {
        self.clips.iter().position(|c| c.id == id)
    }

    /// The clip visible at timeline time `t`, if any.
    pub fn clip_at(&self, t: f64) -> Option<&Clip> {
        self.clips.iter().find(|c| c.contains(t))
    }

    /// End of the last clip on this track (0.0 when empty).
    pub fn end(&self) -> f64 {
        self.clips.iter().map(|c| c.timeline_end()).fold(0.0, f64::max)
    }

    /// Whether `candidate` would overlap an existing clip (optionally
    /// ignoring one clip, e.g. the clip being moved).
    pub fn would_overlap(&self, candidate: &Clip, ignore: Option<ClipId>) -> bool {
        self.clips
            .iter()
            .filter(|c| Some(c.id) != ignore)
            .any(|c| c.overlaps(candidate))
    }

    pub fn sort_clips(&mut self) {
        self.clips
            .sort_by(|a, b| a.timeline_start.partial_cmp(&b.timeline_start).unwrap());
    }
}

/// The whole project. Serialised as-is to `.vesproj` JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub media: Vec<Media>,
    pub tracks: Vec<Track>,
    /// Next id to hand out. Persisted so ids stay unique across saves.
    pub next_id: u64,
}

impl Project {
    /// A new project with two video tracks (V2 above V1) and two audio
    /// tracks. Track order in `tracks` is compositing order: later video
    /// tracks draw on top of earlier ones.
    pub fn new(name: impl Into<String>, width: u32, height: u32, fps: f64) -> Self {
        let mut project = Project {
            name: name.into(),
            width,
            height,
            fps,
            media: Vec::new(),
            tracks: Vec::new(),
            next_id: 1,
        };
        project.add_track(TrackKind::Video, "V1");
        project.add_track(TrackKind::Video, "V2");
        project.add_track(TrackKind::Audio, "A1");
        project.add_track(TrackKind::Audio, "A2");
        project
    }

    pub fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn add_track(&mut self, kind: TrackKind, name: impl Into<String>) -> TrackId {
        let id = TrackId(self.alloc_id());
        self.tracks.push(Track {
            id,
            kind,
            name: name.into(),
            clips: Vec::new(),
            locked: false,
            muted: false,
            hidden: false,
        });
        id
    }

    pub fn media(&self, id: MediaId) -> Option<&Media> {
        self.media.iter().find(|m| m.id == id)
    }

    pub fn track(&self, id: TrackId) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }

    pub fn track_mut(&mut self, id: TrackId) -> Option<&mut Track> {
        self.tracks.iter_mut().find(|t| t.id == id)
    }

    /// Finds a clip and the track it sits on.
    pub fn find_clip(&self, clip_id: ClipId) -> Option<(&Track, &Clip)> {
        self.tracks
            .iter()
            .find_map(|t| t.clip(clip_id).map(|c| (t, c)))
    }

    /// Total timeline length: the latest clip end over all tracks.
    pub fn duration(&self) -> f64 {
        self.tracks.iter().map(|t| t.end()).fold(0.0, f64::max)
    }

    /// First track of the given kind, if any.
    pub fn first_track_of_kind(&self, kind: TrackKind) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == kind)
    }
}
