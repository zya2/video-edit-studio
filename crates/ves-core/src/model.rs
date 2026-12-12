//! Project data model.
//!
//! The model is deliberately plain data (serde-serialisable) so that the
//! project file (`.vesproj`, JSON) is just a dump of [`Project`]. Editing
//! operations live in [`crate::editor`]; this module only defines the
//! shapes and small derived helpers.
//!
//! Phase 2 additions (multi-track audio params, keyframed transforms,
//! text clips, transitions, effects, clip speed, audio fades, markers)
//! all carry `#[serde(default)]` so project files written by v0.2.0
//! still load: a legacy clip's flat `media_id` / `opacity` fields are
//! migrated into [`ClipKind::Media`] / [`Transform::opacity`] on read
//! (see the manual `Deserialize` impl for [`Clip`]).

use serde::{Deserialize, Serialize};

/// Tolerance (seconds) for time comparisons. Two clips that touch at a
/// boundary (one ends exactly where the next starts) must not be treated
/// as overlapping because of floating point noise.
pub const EPS: f64 = 1e-6;

/// Clip speed limits (Phase 2). `1.0` is normal speed.
pub const MIN_SPEED: f64 = 0.25;
pub const MAX_SPEED: f64 = 4.0;

/// Track volume limit (linear gain; 1.0 = unity).
pub const MAX_TRACK_VOLUME: f64 = 1.5;

/// Resolution presets offered by the project-settings UI
/// (width, height): 1080p, 720p, vertical 9:16, 4K.
pub const RESOLUTION_PRESETS: [(u32, u32); 4] =
    [(1920, 1080), (1280, 720), (1080, 1920), (3840, 2160)];

/// Frame-rate presets offered by the project-settings UI.
pub const FPS_PRESETS: [f64; 3] = [24.0, 30.0, 60.0];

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
id_type!(TransitionId);

fn default_one() -> f64 {
    1.0
}

fn default_true() -> bool {
    true
}

fn default_marker_color() -> [u8; 4] {
    [255, 200, 0, 255]
}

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
    /// Generated proxy file (720p/540p editing copy), when one has
    /// been made. Preview/scrub use it when [`Project::use_proxies`]
    /// is on; export always uses [`Media::path`]. `None` in project
    /// files written before Phase 3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_path: Option<String>,
}

impl Media {
    /// Display name derived from the file name part of the path.
    pub fn display_name(&self) -> &str {
        let path = self.path.as_str();
        let cut = path.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0);
        &path[cut..]
    }

    /// Whether a source range `[source_in, source_in + source_duration)`
    /// fits inside this media. `source_duration` is in *source* seconds
    /// (timeline duration × clip speed). Images accept any range.
    pub fn range_fits(&self, source_in: f64, source_duration: f64) -> bool {
        if source_in < -EPS || source_duration <= EPS {
            return false;
        }
        match self.kind {
            MediaKind::Image => true,
            _ => source_in + source_duration <= self.duration + EPS,
        }
    }
}

/// Static placement of a clip's picture on the project canvas.
///
/// `x` / `y` are the offset of the clip's centre from the canvas centre,
/// in project-resolution pixels. `scale` is a uniform multiplier on top
/// of the fit-to-canvas size, `rotation_deg` is clockwise degrees, and
/// `opacity` is 0.0 (transparent) .. 1.0 (opaque). Keyframes (see
/// [`Keyframes`]) override these values over time; the struct holds the
/// static fallback used where a property has no keyframes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Transform {
    pub x: f64,
    pub y: f64,
    pub scale: f64,
    pub rotation_deg: f64,
    pub opacity: f64,
}

impl Default for Transform {
    fn default() -> Self {
        Transform {
            x: 0.0,
            y: 0.0,
            scale: 1.0,
            rotation_deg: 0.0,
            opacity: 1.0,
        }
    }
}

/// How a keyframed value travels from one keyframe to the next. The
/// interpolation stored on a keyframe governs the segment *after* it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Interp {
    #[default]
    Linear,
    /// Keep the left keyframe's value until the next keyframe.
    Hold,
    /// Smoothstep ease (`3u² - 2u³`) across the segment.
    Smooth,
}

/// One keyframe. `t` is clip-relative seconds (0 = clip start).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Keyframe {
    pub t: f64,
    pub v: f64,
    #[serde(default)]
    pub interp: Interp,
}

/// The animatable clip properties that can carry keyframes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyframeProp {
    PosX,
    PosY,
    Scale,
    Rotation,
    Opacity,
    Volume,
}

/// Per-property keyframe lists for one clip. Each list is kept sorted
/// by `t` (the editor maintains this; [`Keyframes::set`] inserts in
/// order and replaces a keyframe at the same time).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Keyframes {
    pub pos_x: Vec<Keyframe>,
    pub pos_y: Vec<Keyframe>,
    pub scale: Vec<Keyframe>,
    pub rotation: Vec<Keyframe>,
    pub opacity: Vec<Keyframe>,
    pub volume: Vec<Keyframe>,
}

impl Keyframes {
    pub fn get(&self, prop: KeyframeProp) -> &Vec<Keyframe> {
        match prop {
            KeyframeProp::PosX => &self.pos_x,
            KeyframeProp::PosY => &self.pos_y,
            KeyframeProp::Scale => &self.scale,
            KeyframeProp::Rotation => &self.rotation,
            KeyframeProp::Opacity => &self.opacity,
            KeyframeProp::Volume => &self.volume,
        }
    }

    pub fn get_mut(&mut self, prop: KeyframeProp) -> &mut Vec<Keyframe> {
        match prop {
            KeyframeProp::PosX => &mut self.pos_x,
            KeyframeProp::PosY => &mut self.pos_y,
            KeyframeProp::Scale => &mut self.scale,
            KeyframeProp::Rotation => &mut self.rotation,
            KeyframeProp::Opacity => &mut self.opacity,
            KeyframeProp::Volume => &mut self.volume,
        }
    }

    /// Inserts (or replaces, at the same `t` within [`EPS`]) a keyframe,
    /// keeping the list sorted by `t`.
    pub fn set(&mut self, prop: KeyframeProp, t: f64, v: f64, interp: Interp) {
        let list = self.get_mut(prop);
        if let Some(existing) = list.iter_mut().find(|k| (k.t - t).abs() <= EPS) {
            existing.t = t;
            existing.v = v;
            existing.interp = interp;
            return;
        }
        let index = list.partition_point(|k| k.t < t);
        list.insert(index, Keyframe { t, v, interp });
    }

    /// Removes the keyframe at `t` (within [`EPS`]). Returns whether
    /// one was removed.
    pub fn remove(&mut self, prop: KeyframeProp, t: f64) -> bool {
        let list = self.get_mut(prop);
        if let Some(index) = list.iter().position(|k| (k.t - t).abs() <= EPS) {
            list.remove(index);
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self, prop: KeyframeProp) {
        self.get_mut(prop).clear();
    }

    pub fn is_empty(&self) -> bool {
        self.pos_x.is_empty()
            && self.pos_y.is_empty()
            && self.scale.is_empty()
            && self.rotation.is_empty()
            && self.opacity.is_empty()
            && self.volume.is_empty()
    }

    /// Splits every property list at clip-relative time `at_rel`,
    /// returning the (left, right) keyframe sets for the two halves of
    /// a split clip. The evaluated value at the split point is baked in
    /// as the left half's final keyframe and the right half's first
    /// keyframe (at `t = 0`), so both halves keep the original
    /// animation shape; the right half's remaining keyframes shift by
    /// `-at_rel`. `transform` / `volume` supply the static fallbacks
    /// for evaluation. (For `Smooth` segments the baked point makes
    /// the curve exact at the cut and close elsewhere — the segment
    /// shape is re-eased on each side.)
    pub fn split_at(
        &self,
        at_rel: f64,
        transform: &Transform,
        volume: f64,
    ) -> (Keyframes, Keyframes) {
        let (lx, rx) = split_keyframes(&self.pos_x, at_rel, transform.x);
        let (ly, ry) = split_keyframes(&self.pos_y, at_rel, transform.y);
        let (ls, rs) = split_keyframes(&self.scale, at_rel, transform.scale);
        let (lr, rr) = split_keyframes(&self.rotation, at_rel, transform.rotation_deg);
        let (lo, ro) = split_keyframes(&self.opacity, at_rel, transform.opacity);
        let (lv, rv) = split_keyframes(&self.volume, at_rel, volume);
        (
            Keyframes {
                pos_x: lx,
                pos_y: ly,
                scale: ls,
                rotation: lr,
                opacity: lo,
                volume: lv,
            },
            Keyframes {
                pos_x: rx,
                pos_y: ry,
                scale: rs,
                rotation: rr,
                opacity: ro,
                volume: rv,
            },
        )
    }

    /// Keyframes for the remainder of a clip whose head was trimmed by
    /// `delta` timeline seconds (`delta > 0` trims, `delta < 0`
    /// extends). Trimming drops keyframes before the new head and
    /// bakes the evaluated value at `t = 0`; extending shifts every
    /// keyframe later so the animation stays aligned with the source
    /// content.
    pub fn head_trimmed(&self, delta: f64, transform: &Transform, volume: f64) -> Keyframes {
        if delta > EPS {
            return self.split_at(delta, transform, volume).1;
        }
        if delta < -EPS {
            let shift = |list: &Vec<Keyframe>| {
                list.iter()
                    .map(|k| Keyframe {
                        t: k.t - delta,
                        ..*k
                    })
                    .collect()
            };
            return Keyframes {
                pos_x: shift(&self.pos_x),
                pos_y: shift(&self.pos_y),
                scale: shift(&self.scale),
                rotation: shift(&self.rotation),
                opacity: shift(&self.opacity),
                volume: shift(&self.volume),
            };
        }
        self.clone()
    }

    /// Keyframes for a clip whose tail was trimmed to `new_duration`
    /// (only meaningful when `new_duration` is shorter than the old
    /// duration): keyframes past the new end are dropped and the
    /// evaluated value at the new end is baked in.
    pub fn tail_trimmed(&self, new_duration: f64, transform: &Transform, volume: f64) -> Keyframes {
        self.split_at(new_duration, transform, volume).0
    }

    /// Scales every keyframe time by `factor` (used when clip speed
    /// changes the timeline duration, so the animation stays aligned
    /// with the source content).
    pub fn scaled_times(&self, factor: f64) -> Keyframes {
        let scale = |list: &Vec<Keyframe>| {
            list.iter()
                .map(|k| Keyframe {
                    t: k.t * factor,
                    ..*k
                })
                .collect()
        };
        Keyframes {
            pos_x: scale(&self.pos_x),
            pos_y: scale(&self.pos_y),
            scale: scale(&self.scale),
            rotation: scale(&self.rotation),
            opacity: scale(&self.opacity),
            volume: scale(&self.volume),
        }
    }
}

/// Evaluates one property's keyframe list at clip-relative time `t`.
///
/// No keyframes → `static_value`. Before the first keyframe → the
/// first value; after the last → the last value. Inside a segment the
/// left keyframe's [`Interp`] governs: `Linear` lerps, `Hold` keeps
/// the left value, `Smooth` applies smoothstep (`3u² - 2u³`).
pub fn eval_keyframes(kfs: &[Keyframe], t: f64, static_value: f64) -> f64 {
    let Some(first) = kfs.first() else {
        return static_value;
    };
    if t <= first.t {
        return first.v;
    }
    let last = kfs.last().unwrap();
    if t >= last.t {
        return last.v;
    }
    let index = kfs.partition_point(|k| k.t <= t) - 1;
    let a = &kfs[index];
    let b = &kfs[index + 1];
    let span = b.t - a.t;
    if span <= EPS {
        return b.v;
    }
    let u = ((t - a.t) / span).clamp(0.0, 1.0);
    match a.interp {
        Interp::Linear => a.v + (b.v - a.v) * u,
        Interp::Hold => a.v,
        Interp::Smooth => {
            let s = u * u * (3.0 - 2.0 * u);
            a.v + (b.v - a.v) * s
        }
    }
}

/// Splits one property list at `at_rel`; see [`Keyframes::split_at`].
pub fn split_keyframes(
    kfs: &[Keyframe],
    at_rel: f64,
    static_value: f64,
) -> (Vec<Keyframe>, Vec<Keyframe>) {
    if kfs.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let v_at = eval_keyframes(kfs, at_rel, static_value);
    let at_keyframe = kfs.iter().find(|k| (k.t - at_rel).abs() <= EPS);
    // The interpolation governing the segment that starts at the split
    // point: the keyframe at the split if there is one, else the last
    // keyframe before it, else Linear (constant lead-in to the first
    // keyframe evaluates the same under Linear from the baked value).
    let interp_at = kfs
        .iter()
        .rfind(|k| k.t <= at_rel + EPS)
        .map(|k| k.interp)
        .unwrap_or(Interp::Linear);

    let mut left: Vec<Keyframe> = kfs.iter().filter(|k| k.t < at_rel - EPS).copied().collect();
    match at_keyframe {
        Some(k) => left.push(*k),
        None => left.push(Keyframe {
            t: at_rel,
            v: v_at,
            interp: Interp::Hold,
        }),
    }

    let mut right = vec![Keyframe {
        t: 0.0,
        v: v_at,
        interp: interp_at,
    }];
    right.extend(kfs.iter().filter(|k| k.t > at_rel + EPS).map(|k| Keyframe {
        t: k.t - at_rel,
        ..*k
    }));
    (left, right)
}

/// Text (telop) clip properties. Colours are RGBA bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextProps {
    pub text: String,
    /// Font size in project-resolution pixels.
    pub font_size: f64,
    pub color: [u8; 4],
    pub bg_enabled: bool,
    pub bg_color: [u8; 4],
    pub outline_enabled: bool,
}

impl Default for TextProps {
    fn default() -> Self {
        TextProps {
            text: String::new(),
            font_size: 48.0,
            color: [255, 255, 255, 255],
            bg_enabled: false,
            bg_color: [0, 0, 0, 255],
            outline_enabled: false,
        }
    }
}

impl TextProps {
    pub fn new(text: impl Into<String>) -> Self {
        TextProps {
            text: text.into(),
            ..TextProps::default()
        }
    }
}

/// Built-in telop style presets for the UI's preset picker:
/// `(display name, template)`. The template's `text` is empty; the
/// caller keeps the clip's current text and adopts the style fields.
/// Font sizes are for a 1080p canvas — scale by `height / 1080` for
/// other project sizes.
pub fn text_presets() -> Vec<(&'static str, TextProps)> {
    let base = TextProps::default();
    vec![
        (
            "白文字・黒縁取り",
            TextProps {
                font_size: 64.0,
                color: [255, 255, 255, 255],
                outline_enabled: true,
                ..base.clone()
            },
        ),
        (
            "黄文字・黒縁取り",
            TextProps {
                font_size: 64.0,
                color: [255, 235, 59, 255],
                outline_enabled: true,
                ..base.clone()
            },
        ),
        (
            "黒帯・白文字",
            TextProps {
                font_size: 56.0,
                color: [255, 255, 255, 255],
                bg_enabled: true,
                bg_color: [0, 0, 0, 200],
                ..base.clone()
            },
        ),
        (
            "大見出し",
            TextProps {
                font_size: 120.0,
                color: [255, 255, 255, 255],
                outline_enabled: true,
                ..base
            },
        ),
    ]
}

/// What a clip shows: a piece of imported media, or generated text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClipKind {
    Media(MediaId),
    Text(TextProps),
}

/// Pixel crop amounts (project-resolution pixels trimmed off each
/// edge before the transform is applied).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Crop {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

/// Per-clip picture effects. Defaults are the identity (no change);
/// see [`Effects::is_identity`]. `lift` / `gamma` / `gain` are RGB
/// offsets in the Lumetri-wheel sense (0 = neutral, clamped to
/// -1..1). `temperature` is a Kelvin-style correction amount
/// (0 = off, -2000..2000).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub brightness: f64,
    pub contrast: f64,
    pub saturation: f64,
    pub temperature: f64,
    pub tint: f64,
    pub lift: [f64; 3],
    pub gamma: [f64; 3],
    pub gain: [f64; 3],
    pub blur: f64,
    pub sharpen: f64,
    pub flip_h: bool,
    pub flip_v: bool,
    pub crop: Crop,
}

impl Default for Effects {
    fn default() -> Self {
        Effects {
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            temperature: 0.0,
            tint: 0.0,
            lift: [0.0; 3],
            gamma: [0.0; 3],
            gain: [0.0; 3],
            blur: 0.0,
            sharpen: 0.0,
            flip_h: false,
            flip_v: false,
            crop: Crop::default(),
        }
    }
}

impl Effects {
    /// True when every parameter is at its neutral default, so the
    /// render graph can skip the effect chain entirely.
    pub fn is_identity(&self) -> bool {
        let d = Effects::default();
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-9;
        let close3 = |a: [f64; 3], b: [f64; 3]| a.iter().zip(b.iter()).all(|(x, y)| close(*x, *y));
        close(self.brightness, d.brightness)
            && close(self.contrast, d.contrast)
            && close(self.saturation, d.saturation)
            && close(self.temperature, d.temperature)
            && close(self.tint, d.tint)
            && close3(self.lift, d.lift)
            && close3(self.gamma, d.gamma)
            && close3(self.gain, d.gain)
            && close(self.blur, d.blur)
            && close(self.sharpen, d.sharpen)
            && !self.flip_h
            && !self.flip_v
            && close(self.crop.left, 0.0)
            && close(self.crop.top, 0.0)
            && close(self.crop.right, 0.0)
            && close(self.crop.bottom, 0.0)
    }

    /// Returns a copy with every parameter clamped to its valid range
    /// (non-finite values fall back to the identity default).
    pub fn clamped(self) -> Effects {
        fn clamp_or(v: f64, lo: f64, hi: f64, fallback: f64) -> f64 {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                fallback
            }
        }
        let clamp3 = |a: [f64; 3]| {
            [
                clamp_or(a[0], -1.0, 1.0, 0.0),
                clamp_or(a[1], -1.0, 1.0, 0.0),
                clamp_or(a[2], -1.0, 1.0, 0.0),
            ]
        };
        Effects {
            brightness: clamp_or(self.brightness, -1.0, 1.0, 0.0),
            contrast: clamp_or(self.contrast, 0.0, 2.0, 1.0),
            saturation: clamp_or(self.saturation, 0.0, 3.0, 1.0),
            temperature: clamp_or(self.temperature, -2000.0, 2000.0, 0.0),
            tint: clamp_or(self.tint, -100.0, 100.0, 0.0),
            lift: clamp3(self.lift),
            gamma: clamp3(self.gamma),
            gain: clamp3(self.gain),
            blur: clamp_or(self.blur, 0.0, 50.0, 0.0),
            sharpen: clamp_or(self.sharpen, 0.0, 3.0, 0.0),
            flip_h: self.flip_h,
            flip_v: self.flip_v,
            crop: Crop {
                left: clamp_or(self.crop.left, 0.0, f64::MAX, 0.0),
                top: clamp_or(self.crop.top, 0.0, f64::MAX, 0.0),
                right: clamp_or(self.crop.right, 0.0, f64::MAX, 0.0),
                bottom: clamp_or(self.crop.bottom, 0.0, f64::MAX, 0.0),
            },
        }
    }
}

/// One placed clip on a track.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Clip {
    pub id: ClipId,
    pub kind: ClipKind,
    /// Start position on the timeline, in seconds.
    pub timeline_start: f64,
    /// In-point inside the source media, in seconds. Always 0 for
    /// text clips.
    pub source_in: f64,
    /// Length on the timeline, in seconds. The source span covered is
    /// `duration * speed` (see [`Clip::source_duration`]).
    pub duration: f64,
    /// Static linear gain, 1.0 = unity. Volume keyframes override it
    /// over time (see [`Clip::volume_at`]).
    pub volume: f64,
    /// Static picture placement; keyframes override it over time
    /// (see [`Clip::transform_at`]). The pre-Phase-2 flat `opacity`
    /// field lives here now as `transform.opacity`.
    pub transform: Transform,
    pub keyframes: Keyframes,
    pub effects: Effects,
    /// Playback speed multiplier ([`MIN_SPEED`]..=[`MAX_SPEED`]).
    /// Always 1.0 for text clips.
    pub speed: f64,
    /// Audio fade-in length in timeline seconds (0 = none).
    pub audio_fade_in: f64,
    /// Audio fade-out length in timeline seconds (0 = none).
    pub audio_fade_out: f64,
}

/// Deserialisation accepts both the current shape and the v0.2.0
/// shape (`media_id` + flat `opacity`, no Phase 2 fields).
impl<'de> Deserialize<'de> for Clip {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct ClipDe {
            id: ClipId,
            #[serde(default)]
            kind: Option<ClipKind>,
            /// Legacy (v0.2.0) flat media reference.
            #[serde(default)]
            media_id: Option<MediaId>,
            timeline_start: f64,
            #[serde(default)]
            source_in: f64,
            duration: f64,
            #[serde(default = "default_one")]
            volume: f64,
            /// Legacy (v0.2.0) flat opacity.
            #[serde(default)]
            opacity: Option<f64>,
            #[serde(default)]
            transform: Option<Transform>,
            #[serde(default)]
            keyframes: Keyframes,
            #[serde(default)]
            effects: Effects,
            #[serde(default = "default_one")]
            speed: f64,
            #[serde(default)]
            audio_fade_in: f64,
            #[serde(default)]
            audio_fade_out: f64,
        }

        let de = ClipDe::deserialize(deserializer)?;
        let kind = match (de.kind, de.media_id) {
            (Some(kind), _) => kind,
            (None, Some(media_id)) => ClipKind::Media(media_id),
            (None, None) => {
                return Err(serde::de::Error::custom(
                    "clip has neither `kind` nor legacy `media_id`",
                ))
            }
        };
        let transform = de.transform.unwrap_or(Transform {
            opacity: de.opacity.unwrap_or(1.0),
            ..Transform::default()
        });
        Ok(Clip {
            id: de.id,
            kind,
            timeline_start: de.timeline_start,
            source_in: de.source_in,
            duration: de.duration,
            volume: de.volume,
            transform,
            keyframes: de.keyframes,
            effects: de.effects,
            speed: de.speed,
            audio_fade_in: de.audio_fade_in,
            audio_fade_out: de.audio_fade_out,
        })
    }
}

impl Clip {
    /// A media clip with Phase 2 defaults (identity transform/effects,
    /// speed 1.0, no keyframes or fades).
    pub fn new_media(
        id: ClipId,
        media_id: MediaId,
        timeline_start: f64,
        source_in: f64,
        duration: f64,
    ) -> Self {
        Clip {
            id,
            kind: ClipKind::Media(media_id),
            timeline_start,
            source_in,
            duration,
            volume: 1.0,
            transform: Transform::default(),
            keyframes: Keyframes::default(),
            effects: Effects::default(),
            speed: 1.0,
            audio_fade_in: 0.0,
            audio_fade_out: 0.0,
        }
    }

    /// A text clip: `source_in` is 0, `duration` is the display
    /// length, and `speed` is fixed at 1.0.
    pub fn new_text(id: ClipId, timeline_start: f64, duration: f64, props: TextProps) -> Self {
        Clip {
            id,
            kind: ClipKind::Text(props),
            timeline_start,
            source_in: 0.0,
            duration,
            volume: 1.0,
            transform: Transform::default(),
            keyframes: Keyframes::default(),
            effects: Effects::default(),
            speed: 1.0,
            audio_fade_in: 0.0,
            audio_fade_out: 0.0,
        }
    }

    /// The referenced media, or `None` for a text clip.
    pub fn media_id(&self) -> Option<MediaId> {
        match self.kind {
            ClipKind::Media(id) => Some(id),
            ClipKind::Text(_) => None,
        }
    }

    pub fn is_text(&self) -> bool {
        matches!(self.kind, ClipKind::Text(_))
    }

    pub fn text_props(&self) -> Option<&TextProps> {
        match &self.kind {
            ClipKind::Text(props) => Some(props),
            ClipKind::Media(_) => None,
        }
    }

    pub fn timeline_end(&self) -> f64 {
        self.timeline_start + self.duration
    }

    /// Source seconds covered by this clip: `duration * speed`.
    pub fn source_duration(&self) -> f64 {
        self.duration * self.speed
    }

    pub fn source_out(&self) -> f64 {
        self.source_in + self.source_duration()
    }

    /// Whether timeline time `t` falls inside this clip.
    pub fn contains(&self, t: f64) -> bool {
        t >= self.timeline_start - EPS && t < self.timeline_end() - EPS
    }

    /// Clip-relative time (0 = clip start) for timeline time `t`.
    pub fn rel_time(&self, t: f64) -> f64 {
        t - self.timeline_start
    }

    /// Source time corresponding to timeline time `t`, honouring the
    /// clip speed: `source_in + (t - timeline_start) * speed`.
    pub fn source_time_at(&self, t: f64) -> f64 {
        self.source_in + self.rel_time(t) * self.speed
    }

    /// The transform at timeline time `t` with keyframes applied.
    pub fn transform_at(&self, timeline_t: f64) -> Transform {
        let rel = self.rel_time(timeline_t);
        let k = &self.keyframes;
        let s = &self.transform;
        Transform {
            x: eval_keyframes(&k.pos_x, rel, s.x),
            y: eval_keyframes(&k.pos_y, rel, s.y),
            scale: eval_keyframes(&k.scale, rel, s.scale),
            rotation_deg: eval_keyframes(&k.rotation, rel, s.rotation_deg),
            opacity: eval_keyframes(&k.opacity, rel, s.opacity),
        }
    }

    /// The clip volume at timeline time `t` with keyframes applied
    /// (audio fades and track volume are separate multipliers; see
    /// [`Clip::fade_gain_at`]).
    pub fn volume_at(&self, timeline_t: f64) -> f64 {
        eval_keyframes(
            &self.keyframes.volume,
            self.rel_time(timeline_t),
            self.volume,
        )
    }

    /// Linear audio fade multiplier (0..1) at timeline time `t`:
    /// ramps up over `audio_fade_in` seconds from the clip head and
    /// down over `audio_fade_out` seconds before the clip tail.
    pub fn fade_gain_at(&self, timeline_t: f64) -> f64 {
        let rel = self.rel_time(timeline_t).clamp(0.0, self.duration);
        let mut gain = 1.0;
        if self.audio_fade_in > EPS && rel < self.audio_fade_in {
            gain *= rel / self.audio_fade_in;
        }
        let remaining = self.duration - rel;
        if self.audio_fade_out > EPS && remaining < self.audio_fade_out {
            gain *= remaining / self.audio_fade_out;
        }
        gain.clamp(0.0, 1.0)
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
    /// Track volume (linear gain, 0..=[`MAX_TRACK_VOLUME`]).
    #[serde(default = "default_one")]
    pub volume: f64,
    /// Stereo pan, -1.0 (left) .. 1.0 (right).
    #[serde(default)]
    pub pan: f64,
    /// When any track of a kind is soloed, non-solo tracks of that
    /// kind evaluate to nothing.
    #[serde(default)]
    pub solo: bool,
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
        self.clips
            .iter()
            .map(|c| c.timeline_end())
            .fold(0.0, f64::max)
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

    /// The two clips adjacent at cut point `cut_time` (one ending
    /// there, one starting there), if both exist.
    pub fn adjacent_pair_at(&self, cut_time: f64) -> Option<(&Clip, &Clip)> {
        let left = self
            .clips
            .iter()
            .find(|c| (c.timeline_end() - cut_time).abs() <= EPS)?;
        let right = self
            .clips
            .iter()
            .find(|c| (c.timeline_start - cut_time).abs() <= EPS)?;
        Some((left, right))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TransitionKind {
    #[default]
    Dissolve,
    FadeBlack,
    WipeLeft,
    WipeRight,
}

/// A transition centred on the cut between two adjacent clips on one
/// track. The active window is
/// `[cut_time - duration/2, cut_time + duration/2)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transition {
    pub id: TransitionId,
    pub track_id: TrackId,
    pub cut_time: f64,
    pub duration: f64,
    #[serde(default)]
    pub kind: TransitionKind,
}

impl Transition {
    /// Active window `(start, end)` on the timeline.
    pub fn window(&self) -> (f64, f64) {
        let half = self.duration / 2.0;
        (self.cut_time - half, self.cut_time + half)
    }

    pub fn is_active_at(&self, t: f64) -> bool {
        if self.duration <= EPS {
            return false;
        }
        let (start, end) = self.window();
        t >= start - EPS && t < end - EPS
    }

    /// Transition progress 0.0 (fully outgoing clip) .. 1.0 (fully
    /// incoming clip) at timeline time `t`, or `None` when the
    /// transition is not active there.
    pub fn progress_at(&self, t: f64) -> Option<f64> {
        if !self.is_active_at(t) {
            return None;
        }
        let (start, _) = self.window();
        Some(((t - start) / self.duration).clamp(0.0, 1.0))
    }
}

/// A named timeline marker. Project markers are kept sorted by `t`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    pub t: f64,
    pub name: String,
    #[serde(default = "default_marker_color")]
    pub color: [u8; 4],
}

impl Marker {
    pub fn new(t: f64, name: impl Into<String>) -> Self {
        Marker {
            t,
            name: name.into(),
            color: default_marker_color(),
        }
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
    /// Transitions between adjacent clips (see [`Transition`]).
    #[serde(default)]
    pub transitions: Vec<Transition>,
    /// Timeline markers, sorted by `t`.
    #[serde(default)]
    pub markers: Vec<Marker>,
    /// Use generated proxies for preview/scrub when available
    /// (export always uses the originals). Defaults to `true`,
    /// including for project files written before Phase 3.
    #[serde(default = "default_true")]
    pub use_proxies: bool,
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
            transitions: Vec::new(),
            markers: Vec::new(),
            use_proxies: true,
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
            volume: 1.0,
            pan: 0.0,
            solo: false,
        });
        id
    }

    /// The next automatic track name for `kind`: `V{n}` / `A{n}` where
    /// `n` is one past the largest existing numeric suffix of that
    /// kind (so names never collide after deletions).
    pub fn suggested_track_name(&self, kind: TrackKind) -> String {
        let prefix = match kind {
            TrackKind::Video => 'V',
            TrackKind::Audio => 'A',
        };
        let max_n = self
            .tracks
            .iter()
            .filter(|t| t.kind == kind)
            .filter_map(|t| {
                t.name
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.parse::<u64>().ok())
            })
            .max()
            .unwrap_or(0);
        format!("{prefix}{}", max_n + 1)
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

    /// Mutable access to a clip wherever it sits (use
    /// [`Project::find_clip`] when the owning track is also needed).
    pub fn clip_mut(&mut self, clip_id: ClipId) -> Option<&mut Clip> {
        self.tracks.iter_mut().find_map(|t| t.clip_mut(clip_id))
    }

    /// Total timeline length: the latest clip end over all tracks.
    pub fn duration(&self) -> f64 {
        self.tracks.iter().map(|t| t.end()).fold(0.0, f64::max)
    }

    /// First track of the given kind, if any.
    pub fn first_track_of_kind(&self, kind: TrackKind) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == kind)
    }

    pub fn transition(&self, id: TransitionId) -> Option<&Transition> {
        self.transitions.iter().find(|tr| tr.id == id)
    }

    /// All transitions on one track, in storage order.
    pub fn transitions_on_track(&self, track_id: TrackId) -> Vec<&Transition> {
        self.transitions
            .iter()
            .filter(|tr| tr.track_id == track_id)
            .collect()
    }

    /// The transition on `track_id` active at timeline time `t`
    /// (its window is centred on the cut; see [`Transition::window`]).
    pub fn transition_at(&self, track_id: TrackId, t: f64) -> Option<&Transition> {
        self.transitions
            .iter()
            .find(|tr| tr.track_id == track_id && tr.is_active_at(t))
    }

    pub fn sort_markers(&mut self) {
        self.markers.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap());
    }
}
