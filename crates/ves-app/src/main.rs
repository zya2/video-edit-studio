//! video-edit-studio GUI (v0.3: DaVinci-style pages + Phase 2 editing).
//!
//! Layout: menu bar on top, one of five pages (メディア / エディット /
//! カラー / オーディオ / デリバー) in the middle, a shared timeline on
//! the edit/colour/audio pages, a status line and the page bar at the
//! bottom. The edit page is Premiere-style: project panel on the left,
//! source + program monitors in the centre, effect controls (transform
//! keyframes, effects, telop, transitions, markers) on the right, and
//! a tool palette + timeline at the bottom. The program monitor
//! supports direct manipulation of the selected clip (move / scale /
//! rotate handles, keyframe aware).
//!
//! Playback streams composited frames from one long-lived ffmpeg
//! process (`ves_media::PreviewEngine`) with audio from
//! `ves_media::PreviewAudio` driving the clock through cpal. Paused
//! frames come from a short-lived "still" engine run (true composite:
//! transforms, effects, telops, transitions) with a single-shot
//! fallback while it renders; the still frame's RGBA buffer also
//! feeds the colour-page scopes. All editing goes through
//! `ves_core::Editor` so every operation is undoable; slider/drag
//! edits mutate the project live for preview and are committed as a
//! single editor operation when the gesture ends (see
//! [`App::commit_snapshot`]).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use ves_core::io::{self as core_io, AUTOSAVE_INTERVAL};
use ves_core::{
    Clip, ClipId, ClipKind, Editor, Effects, Interp, KeyframeProp, Keyframes, MediaId, MediaKind,
    NewClip, Project, TextProps, TrackId, TrackKind, Transform, Transition, TransitionId,
    TransitionKind, FPS_PRESETS, MAX_SPEED, MIN_SPEED, RESOLUTION_PRESETS,
};
use ves_media::{AudioShared, FfmpegTools, PreviewAudio, PreviewEngine, PreviewScale};

const DEFAULT_TRACK_HEIGHT: f32 = 56.0;
const RULER_HEIGHT: f32 = 30.0;
const HEADER_WIDTH: f32 = 176.0;
const TOOLBAR_WIDTH: f32 = 40.0;
const TRIM_EDGE_PX: f32 = 6.0;
const MIN_CLIP_DURATION: f64 = 0.05;
const WAVEFORM_BUCKETS: usize = 400;
const STRIP_FRAMES: usize = 8;

// DaVinci/Premiere-style dark palette (Phase 2 spec values).
const BG: egui::Color32 = egui::Color32::from_rgb(30, 30, 30); // #1e1e1e
const PANEL_BG: egui::Color32 = egui::Color32::from_rgb(42, 42, 42); // #2a2a2a
const PANEL_BG2: egui::Color32 = egui::Color32::from_rgb(42, 42, 42);
const BORDER: egui::Color32 = egui::Color32::from_rgb(58, 58, 58); // #3a3a3a
const ACCENT: egui::Color32 = egui::Color32::from_rgb(38, 128, 235); // #2680eb
const PLAYHEAD: egui::Color32 = egui::Color32::from_rgb(229, 72, 77); // #e5484d
const TEXT: egui::Color32 = egui::Color32::from_rgb(214, 214, 214);
const TEXT_DIM: egui::Color32 = egui::Color32::from_rgb(154, 154, 154);
const CLIP_VIDEO: egui::Color32 = egui::Color32::from_rgb(46, 93, 163);
const CLIP_AUDIO: egui::Color32 = egui::Color32::from_rgb(62, 125, 79);
const CLIP_TEXT: egui::Color32 = egui::Color32::from_rgb(128, 84, 196);
const HEADER_BG: egui::Color32 = egui::Color32::from_rgb(47, 47, 47);
const ROW_BG_A: egui::Color32 = egui::Color32::from_rgb(30, 30, 30);
const ROW_BG_B: egui::Color32 = egui::Color32::from_rgb(37, 37, 37);
const TRANSITION_FILL: egui::Color32 = egui::Color32::from_rgba_premultiplied(120, 84, 16, 160);

/// Candidate system fonts with Japanese glyphs, tried in order. egui's
/// bundled font has no Japanese glyphs; without this the UI is tofu.
/// (Same approach as hybrid-sim-studio v0.2.3.)
const JP_FONT_CANDIDATES: &[&str] = &[
    r"C:\Windows\Fonts\msgothic.ttc",
    r"C:\Windows\Fonts\meiryo.ttc",
    r"C:\Windows\Fonts\meiryob.ttc",
    r"C:\Windows\Fonts\YuGothM.ttc",
    r"C:\Windows\Fonts\YuGothR.ttc",
    r"C:\Windows\Fonts\NotoSansJP-VF.ttf",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
];

fn install_japanese_font(ctx: &egui::Context) {
    for path in JP_FONT_CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut definitions = egui::FontDefinitions::default();
        definitions
            .font_data
            .insert("system_jp".to_owned(), egui::FontData::from_owned(bytes));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            definitions
                .families
                .entry(family)
                .or_default()
                .insert(0, "system_jp".to_owned());
        }
        ctx.set_fonts(definitions);
        return;
    }
}

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = PANEL_BG;
    visuals.faint_bg_color = PANEL_BG;
    visuals.extreme_bg_color = egui::Color32::from_rgb(24, 24, 24);
    visuals.override_text_color = Some(TEXT);
    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = egui::Stroke::new(1.0, ACCENT);
    visuals.window_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(51, 51, 51);
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(64, 64, 64);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, BORDER);
    visuals.widgets.active.bg_fill = ACCENT.gamma_multiply(0.85);
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, ACCENT);
    ctx.set_visuals(visuals);
}

fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    let m = (t / 60.0).floor() as u64;
    let s = t - m as f64 * 60.0;
    format!("{m:02}:{s:05.2}")
}

/// Premiere-style timecode `HH:MM:SS:FF`.
fn fmt_timecode(t: f64, fps: f64) -> String {
    let fps = fps.max(1.0);
    let t = t.max(0.0);
    let total_frames = (t * fps).floor() as u64;
    let ff = total_frames % fps as u64;
    let total_secs = total_frames / fps as u64;
    let ss = total_secs % 60;
    let mm = (total_secs / 60) % 60;
    let hh = total_secs / 3600;
    format!("{hh:02}:{mm:02}:{ss:02}:{ff:02}")
}

/// Aspect-preserving fit of `w`×`h` inside `max_w`×`max_h`, even numbers.
fn fit_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (max_w, max_h);
    }
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(w as f64 * scale), even(h as f64 * scale))
}

fn fit_rect(container: egui::Rect, aspect_w: f32, aspect_h: f32) -> egui::Rect {
    if aspect_w <= 0.0 || aspect_h <= 0.0 {
        return container;
    }
    let scale = (container.width() / aspect_w).min(container.height() / aspect_h);
    let size = egui::vec2(aspect_w * scale, aspect_h * scale);
    egui::Rect::from_center_size(container.center(), size)
}

fn rgba_to_color(c: [u8; 4]) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3])
}

fn color_to_rgba(c: egui::Color32) -> [u8; 4] {
    [c.r(), c.g(), c.b(), c.a()]
}

fn prop_label(prop: KeyframeProp) -> &'static str {
    match prop {
        KeyframeProp::PosX => "位置X",
        KeyframeProp::PosY => "位置Y",
        KeyframeProp::Scale => "スケール",
        KeyframeProp::Rotation => "回転",
        KeyframeProp::Opacity => "不透明度",
        KeyframeProp::Volume => "音量",
    }
}

fn interp_label(interp: Interp) -> &'static str {
    match interp {
        Interp::Linear => "Linear",
        Interp::Hold => "Hold",
        Interp::Smooth => "Smooth",
    }
}

fn transition_kind_label(kind: TransitionKind) -> &'static str {
    match kind {
        TransitionKind::Dissolve => "ディゾルブ",
        TransitionKind::FadeBlack => "黒フェード",
        TransitionKind::WipeLeft => "ワイプ左",
        TransitionKind::WipeRight => "ワイプ右",
    }
}

/// Evaluated value of one animatable property at clip-relative time.
fn eval_prop(clip: &Clip, prop: KeyframeProp, rel: f64) -> f64 {
    let s = &clip.transform;
    let (kfs, stat) = match prop {
        KeyframeProp::PosX => (&clip.keyframes.pos_x, s.x),
        KeyframeProp::PosY => (&clip.keyframes.pos_y, s.y),
        KeyframeProp::Scale => (&clip.keyframes.scale, s.scale),
        KeyframeProp::Rotation => (&clip.keyframes.rotation, s.rotation_deg),
        KeyframeProp::Opacity => (&clip.keyframes.opacity, s.opacity),
        KeyframeProp::Volume => (&clip.keyframes.volume, clip.volume),
    };
    ves_core::eval_keyframes(kfs, rel, stat)
}

/// Display rectangle of a clip on the project canvas, in project
/// pixels: centre, size, clockwise rotation, opacity. Mirrors the
/// ves-media graph (fit-to-canvas × transform scale, centred at
/// canvas centre + offset; crop shrinks the source first). Text clips
/// use an estimated text box (the renderer centres the text on a
/// canvas-sized PNG).
fn clip_display_rect(
    project: &Project,
    clip: &Clip,
    t: f64,
) -> Option<(egui::Vec2, egui::Vec2, f64, f64)> {
    let tr = clip.transform_at(t);
    let (w, h) = (project.width as f64, project.height as f64);
    let size = match &clip.kind {
        ClipKind::Media(id) => {
            let media = project.media(*id)?;
            if media.kind == MediaKind::Audio || media.width == 0 || media.height == 0 {
                return None;
            }
            let (mut sw, mut sh) = (media.width as f64, media.height as f64);
            let fx = clip.effects;
            if fx.crop.left > 0.0 || fx.crop.top > 0.0 || fx.crop.right > 0.0 || fx.crop.bottom > 0.0
            {
                let fit0 = (w / sw).min(h / sh);
                sw = (sw - (fx.crop.left + fx.crop.right) / fit0).max(2.0);
                sh = (sh - (fx.crop.top + fx.crop.bottom) / fit0).max(2.0);
            }
            let fit = (w / sw).min(h / sh);
            egui::vec2(
                (sw * fit * tr.scale) as f32,
                (sh * fit * tr.scale) as f32,
            )
        }
        ClipKind::Text(props) => {
            let mut max_w = 0.0f64;
            let mut lines = 0usize;
            for line in props.text.lines() {
                lines += 1;
                let lw: f64 = line
                    .chars()
                    .map(|c| if c.is_ascii() { 0.55 } else { 1.0 })
                    .sum::<f64>()
                    * props.font_size;
                max_w = max_w.max(lw);
            }
            if lines == 0 {
                lines = 1;
                max_w = props.font_size;
            }
            let pad = if props.bg_enabled {
                props.font_size * 0.5
            } else {
                0.0
            };
            egui::vec2(
                ((max_w + pad) * tr.scale) as f32,
                ((lines as f64 * props.font_size * 1.3 + pad) * tr.scale) as f32,
            )
        }
    };
    let centre = egui::vec2((w / 2.0 + tr.x) as f32, (h / 2.0 + tr.y) as f32);
    Some((centre, size, tr.rotation_deg, tr.opacity))
}

/// Rotates `p` around `centre` by `deg` clockwise (screen coords).
fn rotate_point(centre: egui::Pos2, p: egui::Pos2, deg: f64) -> egui::Pos2 {
    let rad = (deg as f32).to_radians();
    let (s, c) = rad.sin_cos();
    let d = p - centre;
    centre + egui::vec2(d.x * c - d.y * s, d.x * s + d.y * c)
}

/// Whether `p` is inside the rotated rectangle (centre/size/deg).
fn point_in_rotated_rect(centre: egui::Pos2, size: egui::Vec2, deg: f64, p: egui::Pos2) -> bool {
    let local = rotate_point(centre, p, -deg) - centre;
    local.x.abs() <= size.x / 2.0 && local.y.abs() <= size.y / 2.0
}

/// The four rotated corners (TL, TR, BR, BL) of a rectangle.
fn rotated_corners(centre: egui::Pos2, size: egui::Vec2, deg: f64) -> [egui::Pos2; 4] {
    let half = size / 2.0;
    [
        rotate_point(centre, centre + egui::vec2(-half.x, -half.y), deg),
        rotate_point(centre, centre + egui::vec2(half.x, -half.y), deg),
        rotate_point(centre, centre + egui::vec2(half.x, half.y), deg),
        rotate_point(centre, centre + egui::vec2(-half.x, half.y), deg),
    ]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Media,
    Edit,
    Color,
    Audio,
    Deliver,
}

impl Page {
    fn label(&self) -> &'static str {
        match self {
            Page::Media => "メディア",
            Page::Edit => "エディット",
            Page::Color => "カラー",
            Page::Audio => "オーディオ",
            Page::Deliver => "デリバー",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tool {
    Select,
    Razor,
    Hand,
    Zoom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeliverPreset {
    Youtube1080,
    Youtube4k,
    Vertical,
    HighQuality,
}

impl DeliverPreset {
    fn label(&self) -> &'static str {
        match self {
            DeliverPreset::Youtube1080 => "YouTube 1080p",
            DeliverPreset::Youtube4k => "YouTube 4K",
            DeliverPreset::Vertical => "縦動画 1080x1920",
            DeliverPreset::HighQuality => "高画質",
        }
    }
    /// Target resolution; `None` keeps the project's.
    fn resolution(&self) -> Option<(u32, u32)> {
        match self {
            DeliverPreset::Youtube1080 => Some((1920, 1080)),
            DeliverPreset::Youtube4k => Some((3840, 2160)),
            DeliverPreset::Vertical => Some((1080, 1920)),
            DeliverPreset::HighQuality => None,
        }
    }
    fn audio_kbps(&self) -> u32 {
        match self {
            DeliverPreset::HighQuality => 320,
            _ => 192,
        }
    }
    /// Encoder override; `None` = auto (QSV → NVENC → libx264).
    fn encoder(&self) -> Option<&'static str> {
        match self {
            DeliverPreset::HighQuality => Some("libx264"),
            _ => None,
        }
    }
    fn note(&self) -> &'static str {
        match self {
            DeliverPreset::Youtube1080 => "1920x1080 / 音声192kbps / エンコーダ自動",
            DeliverPreset::Youtube4k => "3840x2160 / 音声192kbps / エンコーダ自動",
            DeliverPreset::Vertical => "1080x1920（縦）/ 音声192kbps / エンコーダ自動",
            DeliverPreset::HighQuality => "現在の解像度 / libx264 CRF18 / 音声320kbps",
        }
    }
}

#[derive(Clone, Copy)]
struct DragState {
    track: TrackId,
    clip: ClipId,
    orig_start: f64,
    pointer_start_x: f32,
    current_start: f64,
    current_track: TrackId,
}

#[derive(Clone, Copy, PartialEq)]
enum TrimEdge {
    Head,
    Tail,
}

#[derive(Clone, Copy)]
struct TrimDrag {
    track: TrackId,
    clip: ClipId,
    edge: TrimEdge,
    orig_start: f64,
    orig_end: f64,
    current: f64,
    min: f64,
    max: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum MonitorMode {
    Move,
    Scale,
    Rotate,
}

struct MonitorDrag {
    clip: ClipId,
    mode: MonitorMode,
    start_pointer: egui::Pos2,
    orig_eval: Transform,
    centre_screen: egui::Pos2,
    corner_screen: egui::Pos2,
    start_angle: f64,
    was_playing: bool,
}

struct KfDrag {
    clip: ClipId,
    prop: KeyframeProp,
    current_t: f64,
}

struct TransDrag {
    id: TransitionId,
    start_x: f32,
    orig: Transition,
    max_duration: f64,
}

/// Pre-gesture clip state. Live slider/drag edits mutate the project
/// directly (so the preview follows); on commit the snapshot is
/// restored and the final state is replayed through the editor,
/// producing (normally) a single undo step.
struct EditSnapshot {
    clip: ClipId,
    transform: Transform,
    volume: f64,
    keyframes: Keyframes,
    effects: Effects,
    text: Option<TextProps>,
    last_change: Instant,
}

enum ExportMessage {
    Progress(f64),
    Done(Result<ves_media::ExportReport, String>),
}

struct ExportRunning {
    receiver: Receiver<ExportMessage>,
    progress: f64,
    cancel: Arc<AtomicBool>,
}

enum LoaderMsg {
    Thumb(MediaId, ves_media::Frame),
    Wave(MediaId, Vec<f32>),
    Strip(MediaId, Vec<ves_media::Frame>),
}

/// Single-shot frame cache for paused/scrub/source display (0.1s buckets).
#[derive(Default)]
struct PreviewCache {
    textures: HashMap<(MediaId, i64), egui::TextureHandle>,
    order: Vec<(MediaId, i64)>,
}

impl PreviewCache {
    fn get(
        &mut self,
        ctx: &egui::Context,
        tools: &FfmpegTools,
        media: &ves_core::Media,
        source_time: f64,
    ) -> Option<egui::TextureHandle> {
        let bucket = (source_time * 10.0).floor() as i64;
        let key = (media.id, bucket);
        if let Some(tex) = self.textures.get(&key) {
            return Some(tex.clone());
        }
        let (w, h) = fit_size(media.width, media.height, 854, 480);
        let frame = ves_media::extract_frame(
            tools,
            Path::new(&media.path),
            bucket as f64 / 10.0,
            w,
            h,
        )
        .ok()?;
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [frame.width as usize, frame.height as usize],
            &frame.rgba,
        );
        let tex = ctx.load_texture(
            format!("preview-{}-{bucket}", media.id.0),
            image,
            egui::TextureOptions::LINEAR,
        );
        if self.textures.len() >= 64 {
            let evict: Vec<_> = self.order.drain(..32).collect();
            for k in evict {
                self.textures.remove(&k);
            }
        }
        self.textures.insert(key, tex.clone());
        self.order.push(key);
        Some(tex)
    }
}

struct App {
    editor: Editor,
    project_path: Option<PathBuf>,
    tools: Option<FfmpegTools>,
    tools_error: Option<String>,
    page: Page,
    tool: Tool,
    selected_clip: Option<(TrackId, ClipId)>,
    selected_track: Option<TrackId>,
    selected_media: Option<MediaId>,
    target_video: Option<TrackId>,
    target_audio: Option<TrackId>,
    selected_transition: Option<TransitionId>,
    selected_cut: Option<(TrackId, f64)>,
    selected_marker: Option<usize>,
    marker_name_buf: String,
    marker_buf_for: Option<usize>,
    playhead: f64,
    playing: bool,
    scrubbing: bool,
    px_per_sec: f32,
    snap_enabled: bool,
    tl_scroll: egui::Vec2,
    track_heights: HashMap<TrackId, f32>,
    hand_drag: Option<(egui::Pos2, egui::Vec2)>,
    header_resize: Option<(TrackId, f32, f32)>,
    status: String,
    preview: PreviewCache,
    export: Option<ExportRunning>,
    last_autosave: Instant,
    show_new_project: bool,
    np_name: String,
    np_preset: usize,
    np_fps: f64,
    show_settings: bool,
    set_preset: usize,
    set_w: u32,
    set_h: u32,
    set_fps: f64,
    drag: Option<DragState>,
    trim_drag: Option<TrimDrag>,
    monitor_drag: Option<MonitorDrag>,
    kf_drag: Option<KfDrag>,
    trans_drag: Option<TransDrag>,
    snapshot: Option<EditSnapshot>,
    track_audio_snapshot: Option<(TrackId, f64, f64, bool, bool)>,
    trans_snapshot: Option<Transition>,
    selected_prop: KeyframeProp,
    selected_kf: Option<(KeyframeProp, f64)>,
    // Property edit buffers (placement, committed with the apply button).
    prop_start: f64,
    prop_source_in: f64,
    prop_duration: f64,
    prop_volume: f64,
    prop_opacity: f64,
    prop_for: Option<(TrackId, ClipId)>,
    text_buf: String,
    text_buf_for: Option<ClipId>,
    pending_speed: Option<(ClipId, f64)>,
    pending_fades: Option<(ClipId, f64, f64)>,
    // Source monitor.
    source_media: Option<MediaId>,
    source_t: f64,
    source_in: f64,
    source_out: f64,
    source_playing: bool,
    source_anchor: Option<(Instant, f64)>,
    // Streaming playback + shuttle.
    preview_scale: PreviewScale,
    engine: Option<PreviewEngine>,
    audio: Option<PreviewAudio>,
    audio_stream: Option<cpal::Stream>,
    play_anchor: Option<(Instant, f64, f64)>, // (instant, t0, rate)
    shuttle_rate: f64,
    reverse_playing: bool,
    reverse_last: Option<Instant>,
    engine_tex: Option<egui::TextureHandle>,
    engine_tex_pts: f64,
    engine_dirty: bool,
    // Paused "still" composite + scopes.
    edit_rev: u64,
    still_engine: Option<PreviewEngine>,
    still_start_rev: u64,
    still_tex: Option<egui::TextureHandle>,
    still_rgba: Option<(u32, u32, Vec<u8>)>,
    still_rev: u64,
    still_t: f64,
    still_seen: (u64, f64),
    still_changed_at: Instant,
    scope_rev: u64,
    hist_tex: Option<egui::TextureHandle>,
    wave_tex: Option<egui::TextureHandle>,
    // Master meter.
    meter_level: f32,
    meter_hold: f32,
    meter_hold_until: Option<Instant>,
    meter_clip: bool,
    meter_last: Instant,
    // Deliver page.
    deliver_preset: DeliverPreset,
    deliver_out: Option<PathBuf>,
    deliver_encoder: Option<String>,
    encoders_cache: Option<Result<Vec<String>, String>>,
    // Media thumbnails / waveforms / strips (background loaders).
    thumbnails: HashMap<MediaId, egui::TextureHandle>,
    waveforms: HashMap<MediaId, Vec<f32>>,
    strips: HashMap<MediaId, Vec<egui::TextureHandle>>,
    thumb_pending: HashSet<MediaId>,
    wave_pending: HashSet<MediaId>,
    strip_pending: HashSet<MediaId>,
    loader_tx: Sender<LoaderMsg>,
    loader_rx: Receiver<LoaderMsg>,
    media_grid: bool,
}

const PRESETS: &[(&str, u32, u32)] = &[
    ("1920x1080 (Full HD)", 1920, 1080),
    ("1280x720 (HD)", 1280, 720),
    ("1080x1920 (縦動画)", 1080, 1920),
    ("3840x2160 (4K)", 3840, 2160),
];

impl App {
    fn new() -> Self {
        let (tools, tools_error) = match ves_media::find_tools() {
            Ok(t) => (Some(t), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let mut editor = Editor::new(Project::new("無題のプロジェクト", 1920, 1080, 30.0));
        let mut project_path = None;
        let mut status = "素材を追加して編集を始めてください".to_string();
        if let Some(arg) = std::env::args().nth(1) {
            let path = PathBuf::from(&arg);
            let load_path = core_io::find_recovery(&path).unwrap_or_else(|| path.clone());
            match core_io::load_project(&load_path) {
                Ok(project) => {
                    editor = Editor::new(project);
                    project_path = Some(path);
                    status = "プロジェクトを開きました".to_string();
                }
                Err(e) => status = e.to_string(),
            }
        }
        // Optional initial playhead / page (screenshots, debugging).
        let playhead = std::env::var("VES_START_PLAYHEAD")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
            .clamp(0.0, editor.project.duration());
        let page_env = std::env::var("VES_PAGE").ok();
        let page = match page_env.as_deref() {
            Some("media") => Page::Media,
            Some("color") => Page::Color,
            Some("audio") => Page::Audio,
            Some("deliver") => Page::Deliver,
            _ => Page::Edit,
        };
        let (loader_tx, loader_rx) = std::sync::mpsc::channel();
        let mut app = App {
            editor,
            project_path,
            tools,
            tools_error,
            page,
            tool: Tool::Select,
            selected_clip: None,
            selected_track: None,
            selected_media: None,
            target_video: None,
            target_audio: None,
            selected_transition: None,
            selected_cut: None,
            selected_marker: None,
            marker_name_buf: String::new(),
            marker_buf_for: None,
            playhead,
            playing: false,
            scrubbing: false,
            px_per_sec: 60.0,
            snap_enabled: true,
            tl_scroll: egui::Vec2::ZERO,
            track_heights: HashMap::new(),
            hand_drag: None,
            header_resize: None,
            status,
            preview: PreviewCache::default(),
            export: None,
            last_autosave: Instant::now(),
            show_new_project: false,
            np_name: "無題のプロジェクト".to_string(),
            np_preset: 0,
            np_fps: 30.0,
            show_settings: false,
            set_preset: 0,
            set_w: 1920,
            set_h: 1080,
            set_fps: 30.0,
            drag: None,
            trim_drag: None,
            monitor_drag: None,
            kf_drag: None,
            trans_drag: None,
            snapshot: None,
            track_audio_snapshot: None,
            trans_snapshot: None,
            selected_prop: KeyframeProp::PosX,
            selected_kf: None,
            prop_start: 0.0,
            prop_source_in: 0.0,
            prop_duration: 0.0,
            prop_volume: 1.0,
            prop_opacity: 1.0,
            prop_for: None,
            text_buf: String::new(),
            text_buf_for: None,
            pending_speed: None,
            pending_fades: None,
            source_media: None,
            source_t: 0.0,
            source_in: 0.0,
            source_out: 0.0,
            source_playing: false,
            source_anchor: None,
            preview_scale: PreviewScale::Half,
            engine: None,
            audio: None,
            audio_stream: None,
            play_anchor: None,
            shuttle_rate: 1.0,
            reverse_playing: false,
            reverse_last: None,
            engine_tex: None,
            engine_tex_pts: f64::NEG_INFINITY,
            engine_dirty: false,
            edit_rev: 0,
            still_engine: None,
            still_start_rev: 0,
            still_tex: None,
            still_rgba: None,
            still_rev: u64::MAX,
            still_t: -1.0,
            still_seen: (u64::MAX, -1.0),
            still_changed_at: Instant::now(),
            scope_rev: u64::MAX,
            hist_tex: None,
            wave_tex: None,
            meter_level: 0.0,
            meter_hold: 0.0,
            meter_hold_until: None,
            meter_clip: false,
            meter_last: Instant::now(),
            deliver_preset: DeliverPreset::Youtube1080,
            deliver_out: None,
            deliver_encoder: None,
            encoders_cache: None,
            thumbnails: HashMap::new(),
            waveforms: HashMap::new(),
            strips: HashMap::new(),
            thumb_pending: HashSet::new(),
            wave_pending: HashSet::new(),
            strip_pending: HashSet::new(),
            loader_tx,
            loader_rx,
            media_grid: true,
        };
        app.request_all_media_assets();
        if page_env.is_some() {
            // Screenshot/demo mode: preselect a keyframed clip under
            // the playhead (so the keyframe strip shows diamonds) and
            // load the first media into the source monitor.
            let demo_clip = app
                .editor
                .project
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Video)
                .find_map(|t| {
                    t.clip_at(playhead)
                        .filter(|c| !c.keyframes.pos_x.is_empty())
                        .map(|c| (t.id, c.id, c.keyframes.pos_x[0].t))
                });
            if let Some((track_id, clip_id, kf_t)) = demo_clip {
                app.selected_clip = Some((track_id, clip_id));
                app.selected_track = Some(track_id);
                app.selected_kf = Some((KeyframeProp::PosX, kf_t));
            } else if let Some((track, clip)) =
                ves_core::top_video_clip_at(&app.editor.project, playhead)
            {
                app.selected_clip = Some((track.id, clip.id));
                app.selected_track = Some(track.id);
            }
            if let Some(m) = app.editor.project.media.first().cloned() {
                app.load_source(m.id);
                if m.duration > 4.0 {
                    app.source_in = 0.5;
                    app.source_out = 3.5;
                    app.source_t = 1.0;
                }
            }
        }
        app
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
    }

    fn bump_rev(&mut self) {
        self.edit_rev += 1;
        self.engine_dirty = true;
    }

    fn report<T>(&mut self, result: Result<T, ves_core::EditError>, ok_msg: &str) -> Option<T> {
        match result {
            Ok(v) => {
                if !ok_msg.is_empty() {
                    self.set_status(ok_msg.to_string());
                }
                self.bump_rev();
                Some(v)
            }
            Err(e) => {
                self.set_status(e.to_string());
                None
            }
        }
    }

    fn selected_clip_ref(&self) -> Option<(TrackId, Clip)> {
        let (track, clip) = self.selected_clip?;
        self.editor
            .project
            .track(track)
            .and_then(|t| t.clip(clip))
            .cloned()
            .map(|c| (track, c))
    }

    fn resolve_target_video(&self) -> Option<TrackId> {
        if let Some(id) = self.target_video {
            if self
                .editor
                .project
                .track(id)
                .map(|t| t.kind == TrackKind::Video)
                .unwrap_or(false)
            {
                return Some(id);
            }
        }
        // Topmost video track = last in compositing order.
        self.editor
            .project
            .tracks
            .iter()
            .rev()
            .find(|t| t.kind == TrackKind::Video)
            .map(|t| t.id)
    }

    fn resolve_target_audio(&self) -> Option<TrackId> {
        if let Some(id) = self.target_audio {
            if self
                .editor
                .project
                .track(id)
                .map(|t| t.kind == TrackKind::Audio)
                .unwrap_or(false)
            {
                return Some(id);
            }
        }
        self.editor
            .project
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .map(|t| t.id)
    }

    // ---------- live-edit snapshot / commit ----------

    fn snapshot_clip(&mut self, clip_id: ClipId) {
        if let Some(s) = &self.snapshot {
            if s.clip == clip_id {
                return;
            }
            self.commit_snapshot();
        }
        if let Some((_, clip)) = self.editor.project.find_clip(clip_id) {
            self.snapshot = Some(EditSnapshot {
                clip: clip_id,
                transform: clip.transform,
                volume: clip.volume,
                keyframes: clip.keyframes.clone(),
                effects: clip.effects,
                text: clip.text_props().cloned(),
                last_change: Instant::now(),
            });
        }
    }

    fn touch_snapshot(&mut self) {
        if let Some(s) = &mut self.snapshot {
            s.last_change = Instant::now();
        }
        self.bump_rev();
    }

    /// Replays the live-edited clip state through the editor: restore
    /// the snapshot, then apply the final values with editor calls.
    /// Transform/effects/text/volume each become one undo step;
    /// keyframe diffs become one step per changed keyframe.
    fn commit_snapshot(&mut self) {
        let Some(snap) = self.snapshot.take() else {
            return;
        };
        let Some((_, final_clip)) = self
            .editor
            .project
            .find_clip(snap.clip)
            .map(|(t, c)| (t.id, c.clone()))
        else {
            return;
        };
        // Restore the pre-gesture state directly (not an edit).
        if let Some(clip) = self.editor.project.clip_mut(snap.clip) {
            clip.transform = snap.transform;
            clip.volume = snap.volume;
            clip.keyframes = snap.keyframes.clone();
            clip.effects = snap.effects;
            if let (ClipKind::Text(props), Some(orig)) = (&mut clip.kind, &snap.text) {
                *props = orig.clone();
            }
        }
        let mut any = false;
        if final_clip.transform != snap.transform {
            let r = self.editor.set_transform(snap.clip, final_clip.transform);
            any |= self.report(r, "").is_some();
        }
        if (final_clip.volume - snap.volume).abs() > 1e-12 {
            let r = self.editor.set_clip_volume(snap.clip, final_clip.volume);
            any |= self.report(r, "").is_some();
        }
        for prop in [
            KeyframeProp::PosX,
            KeyframeProp::PosY,
            KeyframeProp::Scale,
            KeyframeProp::Rotation,
            KeyframeProp::Opacity,
            KeyframeProp::Volume,
        ] {
            let orig = snap.keyframes.get(prop);
            let fin = final_clip.keyframes.get(prop);
            if orig == fin {
                continue;
            }
            for okf in orig {
                if !fin.iter().any(|k| (k.t - okf.t).abs() <= ves_core::EPS) {
                    let r = self.editor.remove_keyframe(snap.clip, prop, okf.t);
                    any |= self.report(r, "").is_some();
                }
            }
            for fkf in fin {
                let same = orig
                    .iter()
                    .any(|k| (k.t - fkf.t).abs() <= ves_core::EPS && k.v == fkf.v && k.interp == fkf.interp);
                if !same {
                    let r = self
                        .editor
                        .set_keyframe(snap.clip, prop, fkf.t, fkf.v, fkf.interp);
                    any |= self.report(r, "").is_some();
                }
            }
        }
        if final_clip.effects != snap.effects {
            let r = self.editor.set_effects(snap.clip, final_clip.effects);
            any |= self.report(r, "").is_some();
        }
        if let (Some(fin_text), Some(orig_text)) = (final_clip.text_props(), &snap.text) {
            if fin_text != orig_text {
                let r = self.editor.set_text_props(snap.clip, fin_text.clone());
                any |= self.report(r, "").is_some();
            }
        }
        if any {
            self.set_status("変更を適用しました");
        }
        self.bump_rev();
    }

    /// Sets an animatable property live (keyframe at the playhead when
    /// the property is keyframed, otherwise the static value).
    fn live_set_prop(&mut self, clip_id: ClipId, prop: KeyframeProp, value: f64) {
        self.snapshot_clip(clip_id);
        let playhead = self.playhead;
        if let Some(clip) = self.editor.project.clip_mut(clip_id) {
            let rel = (playhead - clip.timeline_start).clamp(0.0, clip.duration);
            if clip.keyframes.get(prop).is_empty() {
                match prop {
                    KeyframeProp::PosX => clip.transform.x = value,
                    KeyframeProp::PosY => clip.transform.y = value,
                    KeyframeProp::Scale => clip.transform.scale = value.max(0.0),
                    KeyframeProp::Rotation => clip.transform.rotation_deg = value,
                    KeyframeProp::Opacity => clip.transform.opacity = value.clamp(0.0, 1.0),
                    KeyframeProp::Volume => clip.volume = value.max(0.0),
                }
            } else {
                let interp = clip
                    .keyframes
                    .get(prop)
                    .iter()
                    .find(|k| (k.t - rel).abs() <= ves_core::EPS)
                    .map(|k| k.interp)
                    .unwrap_or(Interp::Linear);
                let v = match prop {
                    KeyframeProp::Opacity => value.clamp(0.0, 1.0),
                    KeyframeProp::Scale | KeyframeProp::Volume => value.max(0.0),
                    _ => value,
                };
                clip.keyframes.set(prop, rel, v, interp);
            }
        }
        self.touch_snapshot();
    }

    fn live_set_effects(&mut self, clip_id: ClipId, effects: Effects) {
        self.snapshot_clip(clip_id);
        if let Some(clip) = self.editor.project.clip_mut(clip_id) {
            clip.effects = effects.clamped();
        }
        self.touch_snapshot();
    }

    fn live_set_text(&mut self, clip_id: ClipId, props: TextProps) {
        self.snapshot_clip(clip_id);
        if let Some(clip) = self.editor.project.clip_mut(clip_id) {
            if let ClipKind::Text(p) = &mut clip.kind {
                *p = props;
            }
        }
        self.touch_snapshot();
    }

    // ---------- thumbnails & waveforms (background loaders) ----------

    fn request_media_assets(&mut self, media: &ves_core::Media) {
        let Some(tools) = self.tools.clone() else {
            return;
        };
        if media.kind != MediaKind::Audio
            && !self.thumbnails.contains_key(&media.id)
            && !self.thumb_pending.contains(&media.id)
        {
            self.thumb_pending.insert(media.id);
            let tx = self.loader_tx.clone();
            let tools = tools.clone();
            let media = media.clone();
            std::thread::spawn(move || {
                let t = match media.kind {
                    MediaKind::Image => 0.0,
                    _ => (media.duration * 0.5).min(1.0),
                };
                let (w, h) = fit_size(media.width, media.height, 160, 90);
                if let Ok(frame) = ves_media::extract_frame(&tools, Path::new(&media.path), t, w, h)
                {
                    let _ = tx.send(LoaderMsg::Thumb(media.id, frame));
                }
            });
        }
        if media.kind == MediaKind::Video
            && !self.strips.contains_key(&media.id)
            && !self.strip_pending.contains(&media.id)
        {
            self.strip_pending.insert(media.id);
            let tx = self.loader_tx.clone();
            let tools = tools.clone();
            let media = media.clone();
            std::thread::spawn(move || {
                let (w, h) = fit_size(media.width, media.height, 160, 90);
                let mut frames = Vec::new();
                for i in 0..STRIP_FRAMES {
                    let t = media.duration * (i as f64 + 0.5) / STRIP_FRAMES as f64;
                    match ves_media::extract_frame(&tools, Path::new(&media.path), t, w, h) {
                        Ok(frame) => frames.push(frame),
                        Err(_) => break,
                    }
                }
                if !frames.is_empty() {
                    let _ = tx.send(LoaderMsg::Strip(media.id, frames));
                }
            });
        }
        if media.has_audio
            && !self.waveforms.contains_key(&media.id)
            && !self.wave_pending.contains(&media.id)
        {
            self.wave_pending.insert(media.id);
            let tx = self.loader_tx.clone();
            let media = media.clone();
            std::thread::spawn(move || {
                if let Ok(peaks) =
                    ves_media::waveform_peaks(&tools, Path::new(&media.path), WAVEFORM_BUCKETS)
                {
                    let _ = tx.send(LoaderMsg::Wave(media.id, peaks));
                }
            });
        }
    }

    fn request_all_media_assets(&mut self) {
        let media: Vec<ves_core::Media> = self.editor.project.media.clone();
        for m in &media {
            self.request_media_assets(m);
        }
    }

    fn poll_loaders(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.loader_rx.try_recv() {
            match msg {
                LoaderMsg::Thumb(id, frame) => {
                    self.thumb_pending.remove(&id);
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    let tex = ctx.load_texture(
                        format!("thumb-{}", id.0),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.thumbnails.insert(id, tex);
                }
                LoaderMsg::Wave(id, peaks) => {
                    self.wave_pending.remove(&id);
                    self.waveforms.insert(id, peaks);
                }
                LoaderMsg::Strip(id, frames) => {
                    self.strip_pending.remove(&id);
                    let textures = frames
                        .iter()
                        .enumerate()
                        .map(|(i, frame)| {
                            let image = egui::ColorImage::from_rgba_unmultiplied(
                                [frame.width as usize, frame.height as usize],
                                &frame.rgba,
                            );
                            ctx.load_texture(
                                format!("strip-{}-{i}", id.0),
                                image,
                                egui::TextureOptions::LINEAR,
                            )
                        })
                        .collect();
                    self.strips.insert(id, textures);
                }
            }
        }
    }

    fn clear_media_caches(&mut self) {
        self.thumbnails.clear();
        self.waveforms.clear();
        self.strips.clear();
        self.thumb_pending.clear();
        self.wave_pending.clear();
        self.strip_pending.clear();
        self.preview = PreviewCache::default();
    }

    // ---------- streaming playback + shuttle ----------

    fn start_playback_rate(&mut self, rate: f64) {
        self.stop_playback();
        self.reverse_playing = false;
        let duration = self.editor.project.duration();
        if duration <= 0.0 {
            self.set_status("タイムラインにクリップがありません");
            return;
        }
        if self.playhead >= duration {
            self.playhead = 0.0;
        }
        let Some(tools) = self.tools.clone() else {
            self.set_status("FFmpegが無いため再生できません");
            return;
        };
        match PreviewEngine::start(&tools, &self.editor.project, self.playhead, self.preview_scale)
        {
            Ok(engine) => self.engine = Some(engine),
            Err(e) => {
                self.set_status(e.to_string());
                return;
            }
        }
        // Audio drives the clock at 1x only; shuttle rates use a wall
        // clock and silent video (frames are dropped to keep up).
        if (rate - 1.0).abs() < 1e-9 {
            if let Some((rate_hz, channels, format)) = probe_audio_device() {
                if let Ok(audio) =
                    PreviewAudio::start(&tools, &self.editor.project, self.playhead, rate_hz)
                {
                    if let Some(stream) =
                        build_audio_stream(audio.shared(), rate_hz, channels, format)
                    {
                        self.audio_stream = Some(stream);
                        self.audio = Some(audio);
                    }
                }
            }
        }
        self.play_anchor = Some((Instant::now(), self.playhead, rate));
        self.shuttle_rate = rate;
        self.engine_tex_pts = f64::NEG_INFINITY;
        self.engine_dirty = false;
        self.playing = true;
    }

    fn start_playback(&mut self) {
        self.start_playback_rate(1.0);
    }

    fn stop_playback(&mut self) {
        self.audio_stream = None;
        self.audio = None;
        self.engine = None;
        self.play_anchor = None;
        self.playing = false;
        self.reverse_playing = false;
        self.shuttle_rate = 1.0;
    }

    fn toggle_playback(&mut self) {
        if self.playing || self.reverse_playing {
            self.stop_playback();
        } else {
            self.start_playback();
        }
    }

    fn shuttle_forward(&mut self) {
        if self.reverse_playing {
            self.start_playback_rate(1.0);
            return;
        }
        if !self.playing {
            self.start_playback_rate(1.0);
            return;
        }
        let next = if self.shuttle_rate < 2.0 {
            2.0
        } else if self.shuttle_rate < 4.0 {
            4.0
        } else {
            4.0
        };
        if (next - self.shuttle_rate).abs() > 1e-9 {
            self.start_playback_rate(next);
            self.set_status(format!("早送り再生 ×{next:.0}"));
        }
    }

    fn shuttle_reverse(&mut self) {
        self.stop_playback();
        self.reverse_playing = true;
        self.reverse_last = Some(Instant::now());
        self.set_status("逆方向スクラブ再生（単発フレーム）");
    }

    fn seek_to(&mut self, t: f64) {
        let duration = self.editor.project.duration();
        self.playhead = t.clamp(0.0, duration);
        if self.reverse_playing {
            return;
        }
        if self.playing && !self.scrubbing {
            if self.playhead >= duration {
                self.stop_playback();
            } else {
                let rate = self.shuttle_rate;
                self.start_playback_rate(rate);
            }
        }
    }

    fn step_frames(&mut self, frames: i64) {
        self.stop_playback();
        let fps = self.editor.project.fps.max(1.0);
        let duration = self.editor.project.duration();
        self.playhead = (self.playhead + frames as f64 / fps).clamp(0.0, duration);
    }

    fn update_playback_clock(&mut self, ctx: &egui::Context) {
        if self.reverse_playing {
            if let Some(last) = self.reverse_last {
                let dt = last.elapsed().as_secs_f64();
                self.playhead -= dt;
                if self.playhead <= 0.0 {
                    self.playhead = 0.0;
                    self.stop_playback();
                }
            }
            self.reverse_last = Some(Instant::now());
            ctx.request_repaint();
            return;
        }
        if !self.playing || self.scrubbing || self.monitor_drag.is_some() {
            return;
        }
        if self.engine_dirty {
            let rate = self.shuttle_rate;
            self.start_playback_rate(rate);
            return;
        }
        if let Some(audio) = &self.audio {
            self.playhead = audio.position_seconds();
        } else if let Some((anchor, t0, rate)) = self.play_anchor {
            self.playhead = t0 + anchor.elapsed().as_secs_f64() * rate;
        }
        let duration = self.editor.project.duration();
        if self.playhead >= duration {
            self.playhead = duration;
            self.stop_playback();
        }
        ctx.request_repaint();
    }

    /// Uploads the newest engine frame (if any) to the monitor texture.
    fn poll_engine_frame(&mut self, ctx: &egui::Context) {
        if !self.playing || self.scrubbing {
            return;
        }
        let Some(engine) = &mut self.engine else {
            return;
        };
        let playhead = self.playhead;
        let mut new_image: Option<egui::ColorImage> = None;
        let mut new_pts = self.engine_tex_pts;
        engine.poll(playhead);
        let pts = engine.current_pts();
        if pts > self.engine_tex_pts {
            if let Some(frame) = engine.poll(playhead) {
                new_image = Some(egui::ColorImage::from_rgba_unmultiplied(
                    [frame.width as usize, frame.height as usize],
                    &frame.rgba,
                ));
                new_pts = pts;
            }
        }
        if let Some(image) = new_image {
            match &mut self.engine_tex {
                Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.engine_tex =
                        Some(ctx.load_texture("program-monitor", image, egui::TextureOptions::LINEAR));
                }
            }
            self.engine_tex_pts = new_pts;
        }
    }

    // ---------- paused still composite ----------

    fn still_valid(&self) -> bool {
        self.still_tex.is_some()
            && self.still_rev == self.edit_rev
            && (self.still_t - self.playhead).abs() < 1e-9
    }

    fn update_still(&mut self, ctx: &egui::Context) {
        // Track when (rev, playhead) last changed for debouncing.
        if self.still_seen != (self.edit_rev, self.playhead) {
            self.still_seen = (self.edit_rev, self.playhead);
            self.still_changed_at = Instant::now();
            if self.still_engine.is_some() {
                self.still_engine = None; // stale; restart below
            }
        }
        if self.playing && !self.scrubbing && self.monitor_drag.is_none() {
            return;
        }
        if self.still_valid() {
            return;
        }
        if self.still_engine.is_none() {
            if self.still_changed_at.elapsed() < Duration::from_millis(120) {
                ctx.request_repaint_after(Duration::from_millis(30));
                return;
            }
            let Some(tools) = self.tools.clone() else {
                return;
            };
            if self.editor.project.duration() <= 0.0 {
                return;
            }
            match PreviewEngine::start(
                &tools,
                &self.editor.project,
                self.playhead,
                self.preview_scale,
            ) {
                Ok(engine) => {
                    self.still_start_rev = self.edit_rev;
                    self.still_engine = Some(engine);
                }
                Err(_) => {
                    // Leave the single-shot fallback on screen.
                    self.still_rev = self.edit_rev;
                    self.still_t = self.playhead;
                    return;
                }
            }
        }
        if let Some(engine) = &mut self.still_engine {
            let t = self.playhead;
            let mut captured: Option<(u32, u32, Vec<u8>)> = None;
            engine.poll(t);
            if engine.current_pts() >= t - 1e-9 {
                if let Some(frame) = engine.poll(t) {
                    captured = Some((frame.width, frame.height, frame.rgba.clone()));
                }
            }
            if let Some((w, h, rgba)) = captured {
                let image =
                    egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                match &mut self.still_tex {
                    Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
                    None => {
                        self.still_tex =
                            Some(ctx.load_texture("still-monitor", image, egui::TextureOptions::LINEAR));
                    }
                }
                self.still_rgba = Some((w, h, rgba));
                self.still_rev = self.still_start_rev;
                self.still_t = t;
                self.still_engine = None; // one frame is enough
            } else if engine.ended() {
                self.still_engine = None;
                self.still_rev = self.edit_rev;
                self.still_t = t;
            } else {
                ctx.request_repaint_after(Duration::from_millis(16));
            }
        }
    }

    // ---------- source monitor ----------

    fn source_duration(&self, media: &ves_core::Media) -> f64 {
        if media.kind == MediaKind::Image {
            10.0
        } else {
            media.duration
        }
    }

    fn load_source(&mut self, media_id: MediaId) {
        let Some(media) = self.editor.project.media(media_id).cloned() else {
            return;
        };
        self.source_media = Some(media_id);
        self.selected_media = Some(media_id);
        self.source_t = 0.0;
        self.source_in = 0.0;
        self.source_out = match media.kind {
            MediaKind::Image => 5.0,
            _ => media.duration,
        };
        self.source_playing = false;
        self.source_anchor = None;
    }

    fn update_source_clock(&mut self, ctx: &egui::Context) {
        if !self.source_playing {
            return;
        }
        let Some(media_id) = self.source_media else {
            self.source_playing = false;
            return;
        };
        let Some(media) = self.editor.project.media(media_id).cloned() else {
            self.source_playing = false;
            return;
        };
        if let Some((anchor, t0)) = self.source_anchor {
            self.source_t = t0 + anchor.elapsed().as_secs_f64();
        }
        let limit = if self.source_out > self.source_in {
            self.source_out
        } else {
            self.source_duration(&media)
        };
        if self.source_t >= limit {
            self.source_t = limit;
            self.source_playing = false;
            self.source_anchor = None;
        }
        ctx.request_repaint();
    }

    fn source_range(&self) -> Option<(ves_core::Media, f64, f64)> {
        let media = self
            .source_media
            .and_then(|id| self.editor.project.media(id))
            .cloned()?;
        let dur = (self.source_out - self.source_in).max(0.0);
        if dur < MIN_CLIP_DURATION {
            return None;
        }
        Some((media, self.source_in, dur))
    }

    fn split_straddling(&mut self, track: TrackId, at: f64) -> Result<(), ves_core::EditError> {
        let target = self
            .editor
            .project
            .track(track)
            .and_then(|t| t.clip_at(at))
            .filter(|c| at > c.timeline_start + ves_core::EPS && at < c.timeline_end() - ves_core::EPS)
            .map(|c| c.id);
        if let Some(clip) = target {
            self.editor.split_clip(track, clip, at)?;
        }
        Ok(())
    }

    /// Ripple insert of the source range at the playhead. Composed of
    /// split + move + add editor operations, so undo takes several
    /// steps (noted in the UI status).
    fn insert_edit(&mut self) {
        let Some((media, src_in, dur)) = self.source_range() else {
            self.set_status("ソースの I/O 区間が設定されていません");
            return;
        };
        let ph = self.playhead;
        let mut targets: Vec<TrackId> = Vec::new();
        if media.kind == MediaKind::Audio {
            if let Some(a) = self.resolve_target_audio() {
                targets.push(a);
            }
        } else {
            if let Some(v) = self.resolve_target_video() {
                targets.push(v);
            }
            if media.has_audio {
                if let Some(a) = self.resolve_target_audio() {
                    targets.push(a);
                }
            }
        }
        if targets.is_empty() {
            self.set_status("挿入先のトラックがありません");
            return;
        }
        let mut inserted: Option<(TrackId, ClipId)> = None;
        for track in targets {
            if let Err(e) = self.split_straddling(track, ph) {
                self.set_status(e.to_string());
                return;
            }
            let mut shifting: Vec<(ClipId, f64)> = self
                .editor
                .project
                .track(track)
                .map(|t| {
                    t.clips
                        .iter()
                        .filter(|c| c.timeline_start >= ph - ves_core::EPS)
                        .map(|c| (c.id, c.timeline_start))
                        .collect()
                })
                .unwrap_or_default();
            shifting.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            for (clip, start) in shifting {
                if let Err(e) = self.editor.move_clip(track, clip, start + dur) {
                    self.set_status(e.to_string());
                    return;
                }
            }
            match self.editor.add_clip(
                track,
                NewClip {
                    media_id: media.id,
                    timeline_start: ph,
                    source_in: src_in,
                    duration: dur,
                },
            ) {
                Ok(id) => {
                    if inserted.is_none() {
                        inserted = Some((track, id));
                    }
                }
                Err(e) => {
                    self.set_status(e.to_string());
                    return;
                }
            }
        }
        if let Some(sel) = inserted {
            self.selected_clip = Some(sel);
            self.selected_track = Some(sel.0);
        }
        self.bump_rev();
        self.set_status("挿入しました（Undoは数回に分かれます）");
    }

    /// Overwrite edit: place the source range at the playhead,
    /// replacing whatever overlaps it on the target tracks.
    fn overwrite_edit(&mut self) {
        let Some((media, src_in, dur)) = self.source_range() else {
            self.set_status("ソースの I/O 区間が設定されていません");
            return;
        };
        let ph = self.playhead;
        let end = ph + dur;
        let mut targets: Vec<TrackId> = Vec::new();
        if media.kind == MediaKind::Audio {
            if let Some(a) = self.resolve_target_audio() {
                targets.push(a);
            }
        } else {
            if let Some(v) = self.resolve_target_video() {
                targets.push(v);
            }
            if media.has_audio {
                if let Some(a) = self.resolve_target_audio() {
                    targets.push(a);
                }
            }
        }
        if targets.is_empty() {
            self.set_status("上書き先のトラックがありません");
            return;
        }
        let mut inserted: Option<(TrackId, ClipId)> = None;
        for track in targets {
            if let Err(e) = self.split_straddling(track, ph) {
                self.set_status(e.to_string());
                return;
            }
            if let Err(e) = self.split_straddling(track, end) {
                self.set_status(e.to_string());
                return;
            }
            let inside: Vec<ClipId> = self
                .editor
                .project
                .track(track)
                .map(|t| {
                    t.clips
                        .iter()
                        .filter(|c| {
                            c.timeline_start >= ph - ves_core::EPS
                                && c.timeline_end() <= end + ves_core::EPS
                        })
                        .map(|c| c.id)
                        .collect()
                })
                .unwrap_or_default();
            for clip in inside {
                if let Err(e) = self.editor.remove_clip(track, clip) {
                    self.set_status(e.to_string());
                    return;
                }
            }
            match self.editor.add_clip(
                track,
                NewClip {
                    media_id: media.id,
                    timeline_start: ph,
                    source_in: src_in,
                    duration: dur,
                },
            ) {
                Ok(id) => {
                    if inserted.is_none() {
                        inserted = Some((track, id));
                    }
                }
                Err(e) => {
                    self.set_status(e.to_string());
                    return;
                }
            }
        }
        if let Some(sel) = inserted {
            self.selected_clip = Some(sel);
            self.selected_track = Some(sel.0);
        }
        self.bump_rev();
        self.set_status("上書きしました（Undoは数回に分かれます）");
    }

    // ---------- file operations ----------

    fn save_project(&mut self, save_as: bool) {
        let path = if save_as || self.project_path.is_none() {
            let picked = rfd::FileDialog::new()
                .set_title("プロジェクトを保存")
                .add_filter("video-edit-studio プロジェクト", &["vesproj"])
                .set_file_name(format!("{}.vesproj", self.editor.project.name))
                .save_file();
            match picked {
                Some(p) => p,
                None => return,
            }
        } else {
            self.project_path.clone().unwrap()
        };
        match core_io::save_project(&self.editor.project, &path) {
            Ok(()) => {
                self.editor.mark_saved();
                self.last_autosave = Instant::now();
                self.set_status(format!("保存しました: {}", path.display()));
                self.project_path = Some(path);
            }
            Err(e) => self.set_status(e.to_string()),
        }
    }

    fn open_project(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("プロジェクトを開く")
            .add_filter("video-edit-studio プロジェクト", &["vesproj"])
            .pick_file()
        else {
            return;
        };
        let (load_path, recovered) = match core_io::find_recovery(&path) {
            Some(auto) => (auto, true),
            None => (path.clone(), false),
        };
        match core_io::load_project(&load_path) {
            Ok(project) => {
                self.stop_playback();
                self.editor = Editor::new(project);
                self.editor.dirty = recovered;
                self.project_path = Some(path);
                self.selected_clip = None;
                self.selected_media = None;
                self.selected_transition = None;
                self.selected_cut = None;
                self.selected_marker = None;
                self.source_media = None;
                self.playhead = 0.0;
                self.tl_scroll = egui::Vec2::ZERO;
                self.clear_media_caches();
                self.request_all_media_assets();
                self.last_autosave = Instant::now();
                self.bump_rev();
                if recovered {
                    self.set_status("自動保存から復旧しました。内容を確認して保存してください");
                } else {
                    self.set_status("プロジェクトを開きました");
                }
            }
            Err(e) => self.set_status(e.to_string()),
        }
    }

    fn add_media_files(&mut self) {
        let Some(tools) = self.tools.clone() else {
            self.set_status("FFmpegが無いため素材を追加できません");
            return;
        };
        let Some(files) = rfd::FileDialog::new()
            .set_title("素材を追加")
            .add_filter(
                "動画・音声・画像",
                &[
                    "mp4", "mov", "mkv", "webm", "avi", "mp3", "wav", "m4a", "aac", "flac",
                    "png", "jpg", "jpeg", "webp", "bmp",
                ],
            )
            .pick_files()
        else {
            return;
        };
        let mut added = 0;
        for file in files {
            match ves_media::probe_media(&tools, &file) {
                Ok(info) => {
                    let id = self.editor.add_media(
                        file.to_string_lossy().into_owned(),
                        info.kind,
                        info.duration,
                        info.width,
                        info.height,
                        info.fps,
                        info.has_audio,
                    );
                    if let Some(media) = self.editor.project.media(id).cloned() {
                        self.request_media_assets(&media);
                    }
                    added += 1;
                }
                Err(e) => self.set_status(e.to_string()),
            }
        }
        if added > 0 {
            self.set_status(format!("{added} 件の素材を追加しました"));
        }
    }

    fn media_in_use(&self, media_id: MediaId) -> bool {
        self.editor
            .project
            .tracks
            .iter()
            .flat_map(|t| t.clips.iter())
            .any(|c| c.media_id() == Some(media_id))
    }

    /// Removes unused media from the project. Media registration is
    /// not an editor command, so this is not undoable (stated in the
    /// status line).
    fn delete_media(&mut self, media_id: MediaId) {
        if self.media_in_use(media_id) {
            self.set_status("使用中の素材は削除できません");
            return;
        }
        self.editor.project.media.retain(|m| m.id != media_id);
        self.editor.dirty = true;
        self.thumbnails.remove(&media_id);
        self.waveforms.remove(&media_id);
        self.strips.remove(&media_id);
        if self.selected_media == Some(media_id) {
            self.selected_media = None;
        }
        if self.source_media == Some(media_id) {
            self.source_media = None;
        }
        self.set_status("素材をプロジェクトから削除しました（Undo対象外）");
    }

    fn add_media_to_timeline(&mut self, media_id: MediaId) {
        let Some(media) = self.editor.project.media(media_id).cloned() else {
            return;
        };
        let want_kind = match media.kind {
            MediaKind::Audio => TrackKind::Audio,
            _ => TrackKind::Video,
        };
        let target = self
            .selected_track
            .and_then(|id| self.editor.project.track(id))
            .filter(|t| t.kind == want_kind)
            .map(|t| t.id)
            .or_else(|| match want_kind {
                TrackKind::Video => self.resolve_target_video(),
                TrackKind::Audio => self.resolve_target_audio(),
            });
        let Some(track) = target else {
            self.set_status("追加先のトラックがありません");
            return;
        };
        let duration = match media.kind {
            MediaKind::Image => 5.0,
            _ => media.duration,
        };
        match self.editor.append_clip(track, media_id, duration) {
            Ok(clip_id) => {
                self.selected_clip = Some((track, clip_id));
                self.selected_track = Some(track);
                self.bump_rev();
                self.set_status(format!("{} をタイムラインに追加しました", media.display_name()));
            }
            Err(e) => self.set_status(e.to_string()),
        }
    }

    fn add_text_clip(&mut self) {
        let Some(track) = self.resolve_target_video() else {
            self.set_status("映像トラックがありません");
            return;
        };
        let mut start = self.playhead;
        let occupied = self
            .editor
            .project
            .track(track)
            .map(|t| {
                t.clips
                    .iter()
                    .any(|c| start < c.timeline_end() - ves_core::EPS && c.timeline_start < start + 3.0 - ves_core::EPS)
            })
            .unwrap_or(false);
        if occupied {
            start = self
                .editor
                .project
                .track(track)
                .map(|t| t.end())
                .unwrap_or(start);
        }
        let result = self
            .editor
            .add_text_clip(track, start, 3.0, TextProps::new("テロップ"));
        if let Some(id) = self.report(result, "テロップを追加しました") {
            self.selected_clip = Some((track, id));
            self.selected_track = Some(track);
            self.text_buf_for = None;
        }
    }

    fn add_marker_at_playhead(&mut self) {
        let n = self.editor.project.markers.len() + 1;
        let at = self.playhead;
        let result = self.editor.add_marker(at, format!("マーカー{n}"));
        if let Some(idx) = self.report(result, "マーカーを追加しました") {
            self.selected_marker = Some(idx);
            self.marker_buf_for = None;
        }
    }

    fn start_export_with(&mut self, out: PathBuf, options: ves_media::ExportOptions) {
        let Some(tools) = self.tools.clone() else {
            self.set_status("FFmpegが無いため書き出せません");
            return;
        };
        if self.editor.project.duration() <= 0.0 {
            self.set_status("タイムラインにクリップがありません");
            return;
        }
        self.stop_playback();
        let cancel = options
            .cancel
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let project = self.editor.project.clone();
        let (tx, rx): (Sender<ExportMessage>, Receiver<ExportMessage>) =
            std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let result = ves_media::export_mp4(&tools, &project, &out, &options, &mut |p| {
                let _ = progress_tx.send(ExportMessage::Progress(p));
            })
            .map_err(|e| e.to_string());
            let _ = tx.send(ExportMessage::Done(result));
        });
        self.export = Some(ExportRunning {
            receiver: rx,
            progress: 0.0,
            cancel,
        });
        self.set_status("書き出し中…（キャンセルできます）");
    }

    fn start_export(&mut self) {
        let Some(out) = rfd::FileDialog::new()
            .set_title("MP4を書き出す")
            .add_filter("MP4", &["mp4"])
            .set_file_name(format!("{}.mp4", self.editor.project.name))
            .save_file()
        else {
            return;
        };
        let options = ves_media::ExportOptions {
            cancel: Some(Arc::new(AtomicBool::new(false))),
            ..Default::default()
        };
        self.start_export_with(out, options);
    }

    fn cancel_export(&mut self) {
        if let Some(running) = &self.export {
            running.cancel.store(true, Ordering::Relaxed);
            self.set_status("書き出しをキャンセルしています…");
        }
    }

    fn poll_export(&mut self) {
        let Some(running) = &mut self.export else {
            return;
        };
        let mut done: Option<Result<ves_media::ExportReport, String>> = None;
        while let Ok(msg) = running.receiver.try_recv() {
            match msg {
                ExportMessage::Progress(p) => running.progress = p,
                ExportMessage::Done(result) => done = Some(result),
            }
        }
        if let Some(result) = done {
            self.export = None;
            match result {
                Ok(report) => {
                    let retry_note = if report.retried_with_cpu {
                        "（GPUエンコーダが失敗したためCPUで書き出しました）"
                    } else {
                        ""
                    };
                    self.set_status(format!(
                        "書き出し完了: {}（エンコーダ: {}）{retry_note}",
                        report.output_path.display(),
                        report.encoder
                    ));
                }
                Err(e) => self.set_status(e),
            }
        }
    }

    // ---------- editing actions ----------

    fn split_selected_at_playhead(&mut self) {
        let Some((track, clip)) = self.selected_clip else {
            self.set_status("分割するクリップが選択されていません");
            return;
        };
        let inside = self
            .editor
            .project
            .track(track)
            .and_then(|t| t.clip(clip))
            .map(|c| c.contains(self.playhead))
            .unwrap_or(false);
        if !inside {
            self.set_status("再生ヘッドが選択クリップの上にありません");
            return;
        }
        let at = self.playhead;
        let result = self.editor.split_clip(track, clip, at);
        self.report(result, "クリップを分割しました");
    }

    fn split_all_at_playhead(&mut self) {
        let at = self.playhead;
        match self.editor.split_all_at(at) {
            Ok(0) => self.set_status("再生ヘッドの位置に分割できるクリップがありません"),
            Ok(n) => {
                self.bump_rev();
                self.set_status(format!("{n} 件のクリップを分割しました"))
            }
            Err(e) => self.set_status(e.to_string()),
        }
    }

    fn delete_selected(&mut self, ripple: bool) {
        // A selected keyframe takes Delete first.
        if let (Some((prop, t)), Some((_, clip_id))) = (self.selected_kf, self.selected_clip) {
            let result = self.editor.remove_keyframe(clip_id, prop, t);
            if self.report(result, "キーフレームを削除しました").is_some() {
                self.selected_kf = None;
            }
            return;
        }
        let Some((track, clip)) = self.selected_clip else {
            return;
        };
        let result = if ripple {
            self.editor.ripple_delete(track, clip)
        } else {
            self.editor.remove_clip(track, clip)
        };
        if self
            .report(result, if ripple { "リップル削除しました" } else { "クリップを削除しました" })
            .is_some()
        {
            self.selected_clip = None;
            self.selected_kf = None;
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let keys = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::S) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::K) && i.modifiers.ctrl,
                i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
                i.key_pressed(egui::Key::Z) && i.modifiers.ctrl && !i.modifiers.shift,
                (i.key_pressed(egui::Key::Z) && i.modifiers.ctrl && i.modifiers.shift)
                    || (i.key_pressed(egui::Key::Y) && i.modifiers.ctrl),
                i.key_pressed(egui::Key::S) && i.modifiers.ctrl,
                i.key_pressed(egui::Key::M) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::V) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::C) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::H) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::Z) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::I) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::O) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::Comma),
                i.key_pressed(egui::Key::Period),
                i.key_pressed(egui::Key::Home),
                i.key_pressed(egui::Key::End),
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::J) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::K) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::L) && !i.modifiers.ctrl,
                i.modifiers.shift,
            )
        });
        let (
            space,
            s_key,
            ctrl_k,
            delete,
            undo,
            redo,
            save,
            m_key,
            v_key,
            c_key,
            h_key,
            z_key,
            i_key,
            o_key,
            comma,
            period,
            home,
            end,
            left,
            right,
            j_key,
            k_key,
            l_key,
            shift,
        ) = keys;
        if space {
            self.toggle_playback();
        }
        if s_key {
            self.split_selected_at_playhead();
        }
        if ctrl_k {
            self.split_all_at_playhead();
        }
        if delete {
            self.delete_selected(shift);
        }
        if undo {
            self.commit_snapshot();
            let r = self.editor.undo();
            self.report(r, "元に戻しました");
            self.prop_for = None;
            self.text_buf_for = None;
        }
        if redo {
            let r = self.editor.redo();
            self.report(r, "やり直しました");
            self.prop_for = None;
            self.text_buf_for = None;
        }
        if save {
            self.save_project(false);
        }
        if m_key {
            self.add_marker_at_playhead();
        }
        if v_key {
            self.tool = Tool::Select;
        }
        if c_key {
            self.tool = Tool::Razor;
        }
        if h_key {
            self.tool = Tool::Hand;
        }
        if z_key {
            self.tool = Tool::Zoom;
        }
        if i_key && self.source_media.is_some() {
            self.source_in = self.source_t;
            if self.source_out <= self.source_in {
                self.source_out = self.source_in + 1.0;
            }
            self.set_status(format!("ソース I 点: {}", fmt_time(self.source_in)));
        }
        if o_key && self.source_media.is_some() {
            self.source_out = self.source_t;
            if self.source_out <= self.source_in {
                self.source_in = (self.source_out - 1.0).max(0.0);
            }
            self.set_status(format!("ソース O 点: {}", fmt_time(self.source_out)));
        }
        if comma {
            self.insert_edit();
        }
        if period {
            self.overwrite_edit();
        }
        if home {
            self.seek_to(0.0);
        }
        if end {
            let d = self.editor.project.duration();
            self.seek_to(d);
        }
        if left {
            self.step_frames(if shift { -10 } else { -1 });
        }
        if right {
            self.step_frames(if shift { 10 } else { 1 });
        }
        if j_key {
            self.shuttle_reverse();
        }
        if k_key {
            self.stop_playback();
        }
        if l_key {
            self.shuttle_forward();
        }
    }

    fn sync_prop_buffers(&mut self) {
        if self.prop_for != self.selected_clip {
            self.prop_for = self.selected_clip;
            if let Some((track, clip)) = self.selected_clip {
                if let Some(c) = self
                    .editor
                    .project
                    .track(track)
                    .and_then(|t| t.clip(clip))
                {
                    self.prop_start = c.timeline_start;
                    self.prop_source_in = c.source_in;
                    self.prop_duration = c.duration;
                    self.prop_volume = c.volume;
                    self.prop_opacity = c.transform.opacity;
                }
            }
        }
    }

    /// Track rows in display order: video tracks topmost-first
    /// (V2 above V1), then audio tracks.
    fn display_tracks(&self) -> Vec<ves_core::Track> {
        let mut rows: Vec<_> = self
            .editor
            .project
            .tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Video)
            .rev()
            .cloned()
            .collect();
        rows.extend(
            self.editor
                .project
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Audio)
                .cloned(),
        );
        rows
    }

    fn track_height(&self, id: TrackId) -> f32 {
        self.track_heights
            .get(&id)
            .copied()
            .unwrap_or(DEFAULT_TRACK_HEIGHT)
    }

    fn add_track(&mut self, kind: TrackKind) {
        let result = self.editor.add_track(kind);
        if let Some(id) = self.report(result, "トラックを追加しました") {
            self.selected_track = Some(id);
        }
    }

    fn remove_track(&mut self, id: TrackId) {
        let result = self.editor.remove_track(id);
        if self.report(result, "トラックを削除しました").is_some() {
            if self.selected_track == Some(id) {
                self.selected_track = None;
            }
            if self.target_video == Some(id) {
                self.target_video = None;
            }
            if self.target_audio == Some(id) {
                self.target_audio = None;
            }
            self.track_heights.remove(&id);
        }
    }

    // ---------- UI: menu / page / status bars ----------

    fn menu_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("menu_bar").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                ui.menu_button("ファイル", |ui| {
                    if ui.button("新規プロジェクト").clicked() {
                        self.show_new_project = true;
                        ui.close_menu();
                    }
                    if ui.button("開く").clicked() {
                        self.open_project();
                        ui.close_menu();
                    }
                    if ui.button("保存").clicked() {
                        self.save_project(false);
                        ui.close_menu();
                    }
                    if ui.button("名前を付けて保存").clicked() {
                        self.save_project(true);
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("素材を追加…").clicked() {
                        self.add_media_files();
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("プロジェクト設定…").clicked() {
                        self.set_w = self.editor.project.width;
                        self.set_h = self.editor.project.height;
                        self.set_fps = self.editor.project.fps;
                        self.set_preset = RESOLUTION_PRESETS
                            .iter()
                            .position(|(w, h)| *w == self.set_w && *h == self.set_h)
                            .unwrap_or(0);
                        self.show_settings = true;
                        ui.close_menu();
                    }
                });
                ui.menu_button("編集", |ui| {
                    if ui
                        .add_enabled(self.editor.can_undo(), egui::Button::new("元に戻す"))
                        .clicked()
                    {
                        self.commit_snapshot();
                        let r = self.editor.undo();
                        self.report(r, "元に戻しました");
                        ui.close_menu();
                    }
                    if ui
                        .add_enabled(self.editor.can_redo(), egui::Button::new("やり直す"))
                        .clicked()
                    {
                        let r = self.editor.redo();
                        self.report(r, "やり直しました");
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("選択クリップを分割 (S)").clicked() {
                        self.split_selected_at_playhead();
                        ui.close_menu();
                    }
                    if ui.button("全トラック分割 (Ctrl+K)").clicked() {
                        self.split_all_at_playhead();
                        ui.close_menu();
                    }
                    if ui.button("削除 (Delete)").clicked() {
                        self.delete_selected(false);
                        ui.close_menu();
                    }
                    if ui.button("リップル削除 (Shift+Delete)").clicked() {
                        self.delete_selected(true);
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("テロップ追加").clicked() {
                        self.add_text_clip();
                        ui.close_menu();
                    }
                    if ui.button("マーカー追加 (M)").clicked() {
                        self.add_marker_at_playhead();
                        ui.close_menu();
                    }
                    if ui.button("挿入編集 (,)").clicked() {
                        self.insert_edit();
                        ui.close_menu();
                    }
                    if ui.button("上書き編集 (.)").clicked() {
                        self.overwrite_edit();
                        ui.close_menu();
                    }
                });
                ui.menu_button("表示", |ui| {
                    ui.label("ページ");
                    for page in [
                        Page::Media,
                        Page::Edit,
                        Page::Color,
                        Page::Audio,
                        Page::Deliver,
                    ] {
                        if ui.selectable_label(self.page == page, page.label()).clicked() {
                            self.page = page;
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    ui.label("プレビュー解像度");
                    for scale in [
                        PreviewScale::Full,
                        PreviewScale::Half,
                        PreviewScale::Quarter,
                    ] {
                        if ui
                            .selectable_label(self.preview_scale == scale, scale.label())
                            .clicked()
                        {
                            self.preview_scale = scale;
                            self.bump_rev();
                            if self.playing {
                                self.start_playback();
                            }
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    ui.label("タイムラインズーム");
                    ui.add(egui::Slider::new(&mut self.px_per_sec, 5.0..=400.0).logarithmic(true));
                    ui.checkbox(&mut self.snap_enabled, "スナップ");
                });
                ui.menu_button("書き出し", |ui| {
                    if ui.button("デリバーページを開く").clicked() {
                        self.page = Page::Deliver;
                        ui.close_menu();
                    }
                    let exporting = self.export.is_some();
                    if ui
                        .add_enabled(!exporting, egui::Button::new("MP4書き出し（クイック）"))
                        .clicked()
                    {
                        self.start_export();
                        ui.close_menu();
                    }
                    if exporting && ui.button("書き出しをキャンセル").clicked() {
                        self.cancel_export();
                        ui.close_menu();
                    }
                });
                ui.separator();
                let dirty = if self.editor.dirty { " ●" } else { "" };
                ui.label(format!(
                    "{}（{}x{} / {}fps）{dirty}",
                    self.editor.project.name,
                    self.editor.project.width,
                    self.editor.project.height,
                    self.editor.project.fps
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "video-edit-studio v{}",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .color(TEXT_DIM),
                    );
                });
            });
        });
    }

    fn page_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("page_bar")
            .exact_height(40.0)
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for page in [
                        Page::Media,
                        Page::Edit,
                        Page::Color,
                        Page::Audio,
                        Page::Deliver,
                    ] {
                        let selected = self.page == page;
                        let fill = if selected {
                            ACCENT
                        } else {
                            egui::Color32::from_rgb(51, 51, 51)
                        };
                        let button = egui::Button::new(
                            egui::RichText::new(page.label()).size(14.0),
                        )
                        .fill(fill)
                        .min_size(egui::vec2(110.0, 30.0));
                        if ui.add(button).clicked() {
                            self.page = page;
                        }
                    }
                });
            });
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(err) = &self.tools_error {
                    ui.colored_label(egui::Color32::from_rgb(220, 80, 80), err);
                    ui.separator();
                }
                ui.label(&self.status);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(running) = &self.export {
                        ui.add(
                            egui::ProgressBar::new(running.progress as f32)
                                .desired_width(160.0)
                                .text(format!("{:.0}%", running.progress * 100.0)),
                        );
                        if ui.button("キャンセル").clicked() {
                            self.cancel_export();
                        }
                    }
                    if self.editor.dirty {
                        ui.label("未保存の変更あり");
                    }
                });
            });
        });
    }

    // ---------- UI: media page / project panel ----------

    fn media_page(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("メディア");
            if ui.button("素材を取り込む").clicked() {
                self.add_media_files();
            }
            ui.label("ダブルクリックでソースモニタへ。使用中の素材は削除できません。");
        });
        ui.separator();
        let media_list: Vec<ves_core::Media> = self.editor.project.media.clone();
        if media_list.is_empty() {
            ui.label("素材がまだありません。「素材を取り込む」から動画・音声・画像を取り込んでください。");
            return;
        }
        ui.horizontal(|ui| {
            ui.allocate_space(egui::vec2(100.0, 16.0));
            ui.add_sized(
                egui::vec2(430.0, 16.0),
                egui::Label::new(egui::RichText::new("名前").strong()),
            );
            ui.add_sized(
                egui::vec2(70.0, 16.0),
                egui::Label::new(egui::RichText::new("長さ").strong()),
            );
            ui.add_sized(
                egui::vec2(90.0, 16.0),
                egui::Label::new(egui::RichText::new("解像度").strong()),
            );
            ui.add_sized(
                egui::vec2(50.0, 16.0),
                egui::Label::new(egui::RichText::new("fps").strong()),
            );
            ui.label(egui::RichText::new("音声").strong());
        });
        ui.separator();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for media in &media_list {
                let selected = self.selected_media == Some(media.id);
                ui.horizontal(|ui| {
                    if let Some(tex) = self.thumbnails.get(&media.id) {
                        ui.image((tex.id(), egui::vec2(96.0, 54.0)));
                    } else {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(96.0, 54.0), egui::Sense::hover());
                        let painter = ui.painter_at(rect);
                        painter.rect_filled(rect, 2.0, egui::Color32::BLACK);
                        let label = match media.kind {
                            MediaKind::Video => "動画",
                            MediaKind::Audio => "音声",
                            MediaKind::Image => "画像",
                        };
                        painter.text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            label,
                            egui::FontId::proportional(12.0),
                            TEXT_DIM,
                        );
                    }
                    let name_resp = ui.add_sized(
                        egui::vec2(430.0, 54.0),
                        egui::SelectableLabel::new(
                            selected,
                            format!("{}\n{}", media.display_name(), media.path),
                        ),
                    );
                    if name_resp.clicked() {
                        self.selected_media = Some(media.id);
                    }
                    if name_resp.double_clicked() {
                        self.load_source(media.id);
                        self.page = Page::Edit;
                    }
                    ui.add_sized(
                        egui::vec2(70.0, 54.0),
                        egui::Label::new(fmt_time(media.duration)),
                    );
                    ui.add_sized(
                        egui::vec2(90.0, 54.0),
                        egui::Label::new(if media.width > 0 {
                            format!("{}x{}", media.width, media.height)
                        } else {
                            "—".to_string()
                        }),
                    );
                    ui.add_sized(
                        egui::vec2(50.0, 54.0),
                        egui::Label::new(if media.fps > 0.0 {
                            format!("{:.2}", media.fps)
                        } else {
                            "—".to_string()
                        }),
                    );
                    ui.label(if media.has_audio { "あり" } else { "なし" });
                    if ui.button("ソースへ").clicked() {
                        self.load_source(media.id);
                        self.page = Page::Edit;
                    }
                    if ui.button("追加").clicked() {
                        self.add_media_to_timeline(media.id);
                    }
                    let used = self.media_in_use(media.id);
                    if ui
                        .add_enabled(!used, egui::Button::new("削除"))
                        .on_hover_text(if used {
                            "使用中のため削除できません"
                        } else {
                            "プロジェクトから削除（Undo対象外）"
                        })
                        .clicked()
                    {
                        self.delete_media(media.id);
                    }
                });
                ui.separator();
            }
        });
    }

    fn project_panel(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("project_panel")
            .default_width(260.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("プロジェクト");
                    if ui.button("素材追加").clicked() {
                        self.add_media_files();
                    }
                });
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.media_grid, true, "グリッド");
                    ui.selectable_value(&mut self.media_grid, false, "リスト");
                });
                ui.separator();
                let media_list: Vec<(MediaId, String, MediaKind, f64, bool)> = self
                    .editor
                    .project
                    .media
                    .iter()
                    .map(|m| {
                        (
                            m.id,
                            m.display_name().to_string(),
                            m.kind,
                            m.duration,
                            m.has_audio,
                        )
                    })
                    .collect();
                if media_list.is_empty() {
                    ui.label("素材がまだありません。\n「素材追加」から動画・音声・画像を取り込んでください。");
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if self.media_grid {
                        ui.horizontal_wrapped(|ui| {
                            for (id, name, kind, duration, _) in &media_list {
                                self.media_grid_cell(ui, *id, name, *kind, *duration);
                            }
                        });
                    } else {
                        for (id, name, kind, duration, _) in &media_list {
                            self.media_list_row(ui, *id, name, *kind, *duration);
                        }
                    }
                });
                if let Some(id) = self.selected_media {
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("ソースモニタへ").clicked() {
                            self.load_source(id);
                        }
                        if ui.button("タイムラインに追加").clicked() {
                            self.add_media_to_timeline(id);
                        }
                    });
                }
                ui.separator();
                ui.label("ダブルクリックでソースモニタに開きます。I/O点を設定して ,（挿入）/ .（上書き）で編集できます。");
            });
    }

    fn media_grid_cell(
        &mut self,
        ui: &mut egui::Ui,
        id: MediaId,
        name: &str,
        kind: MediaKind,
        duration: f64,
    ) {
        let selected = self.selected_media == Some(id);
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(124.0, 104.0), egui::Sense::click());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 4.0, PANEL_BG);
        if selected {
            painter.rect_stroke(rect, 4.0, egui::Stroke::new(2.0, ACCENT));
        }
        let thumb_rect = egui::Rect::from_min_size(
            rect.min + egui::vec2(4.0, 4.0),
            egui::vec2(116.0, 64.0),
        );
        painter.rect_filled(thumb_rect, 2.0, egui::Color32::BLACK);
        if let Some(tex) = self.thumbnails.get(&id) {
            let size = tex.size_vec2();
            let draw = fit_rect(thumb_rect, size.x, size.y);
            painter.image(
                tex.id(),
                draw,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        } else {
            let label = match kind {
                MediaKind::Video => "動画",
                MediaKind::Audio => "音声",
                MediaKind::Image => "画像",
            };
            painter.text(
                thumb_rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(12.0),
                TEXT_DIM,
            );
        }
        let clip_painter = painter.with_clip_rect(rect);
        clip_painter.text(
            rect.min + egui::vec2(4.0, 72.0),
            egui::Align2::LEFT_TOP,
            name,
            egui::FontId::proportional(11.0),
            TEXT,
        );
        painter.text(
            rect.min + egui::vec2(4.0, 88.0),
            egui::Align2::LEFT_TOP,
            fmt_time(duration),
            egui::FontId::proportional(10.0),
            TEXT_DIM,
        );
        if response.clicked() {
            self.selected_media = Some(id);
        }
        if response.double_clicked() {
            self.load_source(id);
        }
    }

    fn media_list_row(
        &mut self,
        ui: &mut egui::Ui,
        id: MediaId,
        name: &str,
        kind: MediaKind,
        duration: f64,
    ) {
        let selected = self.selected_media == Some(id);
        ui.horizontal(|ui| {
            if let Some(tex) = self.thumbnails.get(&id) {
                ui.image((tex.id(), egui::vec2(48.0, 27.0)));
            } else {
                let label = match kind {
                    MediaKind::Video => "動画",
                    MediaKind::Audio => "音声",
                    MediaKind::Image => "画像",
                };
                ui.allocate_exact_size(egui::vec2(48.0, 27.0), egui::Sense::hover());
                ui.label(label);
            }
            let kind_label = match kind {
                MediaKind::Video => "動画",
                MediaKind::Audio => "音声",
                MediaKind::Image => "画像",
            };
            let resp = ui.selectable_label(
                selected,
                format!("{name}\n{kind_label} {}", fmt_time(duration)),
            );
            if resp.clicked() {
                self.selected_media = Some(id);
            }
            if resp.double_clicked() {
                self.load_source(id);
            }
            if ui.button("追加").clicked() {
                self.add_media_to_timeline(id);
            }
        });
        ui.separator();
    }

    // ---------- UI: source monitor ----------

    fn source_monitor(&mut self, ui: &mut egui::Ui, height: f32) {
        let media = self
            .source_media
            .and_then(|id| self.editor.project.media(id))
            .cloned();
        ui.horizontal(|ui| {
            ui.heading("ソースモニタ");
            if let Some(m) = &media {
                ui.label(m.display_name());
            }
        });
        let Some(media) = media else {
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), height),
                egui::Sense::hover(),
            );
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, 0.0, egui::Color32::BLACK);
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "素材を選ぶとここに表示されます",
                egui::FontId::proportional(14.0),
                TEXT_DIM,
            );
            return;
        };
        let duration = self.source_duration(&media);
        let fps = self.editor.project.fps;
        // Picture / waveform area.
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, egui::Color32::BLACK);
        if media.kind == MediaKind::Audio {
            if let Some(peaks) = self.waveforms.get(&media.id) {
                let wave = rect.shrink(8.0);
                let mid = wave.center().y;
                let half = wave.height() * 0.45;
                let steps = wave.width() as usize;
                for i in 0..steps {
                    let bucket = i * peaks.len() / steps.max(1);
                    let amp = peaks.get(bucket).copied().unwrap_or(0.0);
                    let x = wave.left() + i as f32;
                    painter.line_segment(
                        [egui::pos2(x, mid - amp * half), egui::pos2(x, mid + amp * half)],
                        egui::Stroke::new(1.0, egui::Color32::from_rgb(120, 200, 140)),
                    );
                }
                let px = wave.left() + (self.source_t / duration) as f32 * wave.width();
                painter.line_segment(
                    [egui::pos2(px, wave.top()), egui::pos2(px, wave.bottom())],
                    egui::Stroke::new(1.5, PLAYHEAD),
                );
            }
        } else if let Some(tools) = self.tools.clone() {
            let ctx = ui.ctx().clone();
            if let Some(tex) = self.preview.get(&ctx, &tools, &media, self.source_t) {
                let draw = fit_rect(rect, media.width as f32, media.height as f32);
                painter.image(
                    tex.id(),
                    draw,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        }
        // Transport.
        ui.horizontal(|ui| {
            let label = if self.source_playing { "停止" } else { "再生" };
            if ui.button(label).clicked() {
                if self.source_playing {
                    self.source_playing = false;
                    self.source_anchor = None;
                } else {
                    if self.source_t >= self.source_out && self.source_out > self.source_in {
                        self.source_t = self.source_in;
                    }
                    self.source_playing = true;
                    self.source_anchor = Some((Instant::now(), self.source_t));
                }
            }
            ui.label(
                egui::RichText::new(format!(
                    "{} / {}",
                    fmt_timecode(self.source_t, fps),
                    fmt_timecode(duration, fps)
                ))
                .monospace(),
            );
            if ui.button("I点").clicked() {
                self.source_in = self.source_t;
                if self.source_out <= self.source_in {
                    self.source_out = (self.source_in + 1.0).min(duration);
                }
            }
            if ui.button("O点").clicked() {
                self.source_out = self.source_t;
                if self.source_out <= self.source_in {
                    self.source_in = (self.source_out - 1.0).max(0.0);
                }
            }
        });
        // Scrub bar with I/O range.
        let (bar, bar_resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 22.0),
            egui::Sense::click_and_drag(),
        );
        let painter = ui.painter_at(bar);
        painter.rect_filled(bar, 2.0, egui::Color32::from_rgb(40, 40, 40));
        let x_of = |t: f64| bar.left() + (t / duration) as f32 * bar.width();
        let in_x = x_of(self.source_in);
        let out_x = x_of(self.source_out);
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(in_x, bar.top() + 3.0), egui::pos2(out_x, bar.bottom() - 3.0)),
            2.0,
            ACCENT.gamma_multiply(0.55),
        );
        for (x, label) in [(in_x, "I"), (out_x, "O")] {
            painter.line_segment(
                [egui::pos2(x, bar.top()), egui::pos2(x, bar.bottom())],
                egui::Stroke::new(2.0, egui::Color32::WHITE),
            );
            painter.text(
                egui::pos2(x, bar.top() - 1.0),
                egui::Align2::CENTER_BOTTOM,
                label,
                egui::FontId::proportional(9.0),
                TEXT_DIM,
            );
        }
        let px = x_of(self.source_t);
        painter.line_segment(
            [egui::pos2(px, bar.top()), egui::pos2(px, bar.bottom())],
            egui::Stroke::new(2.0, PLAYHEAD),
        );
        if bar_resp.clicked() || bar_resp.dragged() {
            if let Some(pos) = bar_resp.interact_pointer_pos() {
                let t = ((pos.x - bar.left()) / bar.width()) as f64 * duration;
                self.source_t = t.clamp(0.0, duration);
                if self.source_playing {
                    self.source_anchor = Some((Instant::now(), self.source_t));
                }
            }
        }
        ui.horizontal(|ui| {
            ui.label(format!(
                "I/O: {} 〜 {}（{}）",
                fmt_time(self.source_in),
                fmt_time(self.source_out),
                fmt_time((self.source_out - self.source_in).max(0.0))
            ));
            if ui.button("挿入 ,").clicked() {
                self.insert_edit();
            }
            if ui.button("上書き .").clicked() {
                self.overwrite_edit();
            }
        });
    }

    // ---------- UI: program monitor + direct manipulation ----------

    fn program_monitor(&mut self, ui: &mut egui::Ui, height: f32, direct: bool) {
        let duration = self.editor.project.duration();
        let fps = self.editor.project.fps;
        ui.horizontal(|ui| {
            ui.heading("プログラムモニタ");
            ui.separator();
            if ui.button("先頭へ").clicked() {
                self.seek_to(0.0);
            }
            if ui.button("逆再生 J").clicked() {
                self.shuttle_reverse();
            }
            let play_label = if self.playing || self.reverse_playing {
                "停止"
            } else {
                "再生"
            };
            let play_button = egui::Button::new(play_label).fill(if self.playing {
                ACCENT
            } else {
                egui::Color32::from_rgb(51, 51, 51)
            });
            if ui.add(play_button).clicked() {
                self.toggle_playback();
            }
            let ff_label = if self.playing && self.shuttle_rate > 1.0 {
                format!("早送り ×{:.0}", self.shuttle_rate)
            } else {
                "早送り L".to_string()
            };
            if ui.button(ff_label).clicked() {
                self.shuttle_forward();
            }
            if ui.button("末尾へ").clicked() {
                self.seek_to(duration);
            }
            ui.separator();
            ui.label(
                egui::RichText::new(format!(
                    "{} / {}",
                    fmt_timecode(self.playhead, fps),
                    fmt_timecode(duration, fps)
                ))
                .monospace()
                .size(15.0),
            );
            ui.separator();
            ui.label("解像度:");
            egui::ComboBox::from_id_salt("preview_scale")
                .selected_text(self.preview_scale.label())
                .show_ui(ui, |ui| {
                    for scale in [
                        PreviewScale::Full,
                        PreviewScale::Half,
                        PreviewScale::Quarter,
                    ] {
                        if ui
                            .selectable_value(&mut self.preview_scale, scale, scale.label())
                            .clicked()
                        {
                            self.bump_rev();
                            if self.playing {
                                self.start_playback();
                            }
                        }
                    }
                });
        });

        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height.max(80.0)),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, egui::Color32::BLACK);
        let project_rect = fit_rect(
            rect,
            self.editor.project.width as f32,
            self.editor.project.height as f32,
        );
        painter.rect_stroke(project_rect, 0.0, egui::Stroke::new(1.0, BORDER));
        let scale = project_rect.width() / self.editor.project.width.max(1) as f32;

        // Picture.
        if self.playing && !self.scrubbing && self.monitor_drag.is_none() {
            if let Some(tex) = &self.engine_tex {
                painter.image(
                    tex.id(),
                    project_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        } else if self.still_valid() {
            if let Some(tex) = &self.still_tex {
                painter.image(
                    tex.id(),
                    project_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        } else {
            self.draw_single_shot_composite(ui, &painter, project_rect, scale);
        }

        if direct {
            self.monitor_overlay(ui, project_rect, scale);
        }
    }

    /// Paused fallback while the still composite renders: draws each
    /// visible clip at its transform rectangle (rotated mesh), with a
    /// painter-drawn approximation for telops.
    fn draw_single_shot_composite(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        project_rect: egui::Rect,
        scale: f32,
    ) {
        let Some(tools) = self.tools.clone() else {
            painter.text(
                project_rect.center(),
                egui::Align2::CENTER_CENTER,
                "FFmpegが無いためプレビューできません",
                egui::FontId::proportional(16.0),
                egui::Color32::WHITE,
            );
            return;
        };
        let clips: Vec<Clip> =
            ves_core::visible_video_clips_at(&self.editor.project, self.playhead)
                .into_iter()
                .map(|(_, c)| c.clone())
                .collect();
        if clips.is_empty() {
            painter.text(
                project_rect.center(),
                egui::Align2::CENTER_CENTER,
                "映像なし",
                egui::FontId::proportional(16.0),
                TEXT_DIM,
            );
            return;
        }
        let ctx = ui.ctx().clone();
        let project = self.editor.project.clone();
        for clip in &clips {
            let Some((centre_px, size_px, rot, opacity)) =
                clip_display_rect(&project, clip, self.playhead)
            else {
                continue;
            };
            let centre = project_rect.min + centre_px * scale;
            let size = size_px * scale;
            match &clip.kind {
                ClipKind::Media(id) => {
                    let Some(media) = project.media(*id).cloned() else {
                        continue;
                    };
                    let source_time = clip.source_time_at(self.playhead);
                    if let Some(tex) = self.preview.get(&ctx, &tools, &media, source_time) {
                        let corners = rotated_corners(centre, size, rot);
                        let alpha = (opacity.clamp(0.0, 1.0) * 255.0) as u8;
                        let color = egui::Color32::from_rgba_unmultiplied(255, 255, 255, alpha);
                        let uvs = [
                            egui::pos2(0.0, 0.0),
                            egui::pos2(1.0, 0.0),
                            egui::pos2(1.0, 1.0),
                            egui::pos2(0.0, 1.0),
                        ];
                        let mut mesh = egui::Mesh::with_texture(tex.id());
                        for (pos, uv) in corners.iter().zip(uvs.iter()) {
                            mesh.vertices.push(egui::epaint::Vertex {
                                pos: *pos,
                                uv: *uv,
                                color,
                            });
                        }
                        mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
                        painter.add(egui::Shape::mesh(mesh));
                    }
                }
                ClipKind::Text(props) => {
                    let rect = egui::Rect::from_center_size(centre, size);
                    if props.bg_enabled {
                        painter.rect_filled(rect, 2.0, rgba_to_color(props.bg_color));
                    }
                    let font_px = (props.font_size as f32 * scale).max(6.0);
                    painter.text(
                        centre,
                        egui::Align2::CENTER_CENTER,
                        &props.text,
                        egui::FontId::proportional(font_px),
                        rgba_to_color(props.color),
                    );
                }
            }
        }
    }

    /// Selection frame + handles over the program monitor; drag to
    /// move / scale / rotate the selected clip (keyframe aware).
    fn monitor_overlay(&mut self, ui: &mut egui::Ui, project_rect: egui::Rect, scale: f32) {
        let response = ui.interact(
            project_rect,
            egui::Id::new("program_monitor_overlay"),
            egui::Sense::click_and_drag(),
        );
        // Geometry of the selected clip, if it is on screen now.
        let selected = self.selected_clip_ref().and_then(|(track, clip)| {
            if self.playhead < clip.timeline_start - ves_core::EPS
                || self.playhead >= clip.timeline_end() - ves_core::EPS
            {
                return None;
            }
            clip_display_rect(&self.editor.project, &clip, self.playhead)
                .map(|(c, s, r, _)| (track, clip, c, s, r))
        });
        let painter = ui.painter_at(project_rect);
        if let Some((_, clip, centre_px, size_px, rot)) = &selected {
            let centre = project_rect.min + *centre_px * scale;
            let size = *size_px * scale;
            let corners = rotated_corners(centre, size, *rot);
            for i in 0..4 {
                painter.line_segment(
                    [corners[i], corners[(i + 1) % 4]],
                    egui::Stroke::new(1.5, ACCENT),
                );
            }
            for corner in &corners {
                let h = egui::Rect::from_center_size(*corner, egui::vec2(9.0, 9.0));
                painter.rect_filled(h, 1.0, egui::Color32::WHITE);
                painter.rect_stroke(h, 1.0, egui::Stroke::new(1.0, ACCENT));
            }
            // Rotation handle above the top edge.
            let top_mid = rotate_point(centre, centre + egui::vec2(0.0, -size.y / 2.0), *rot);
            let rot_handle = rotate_point(centre, centre + egui::vec2(0.0, -size.y / 2.0 - 26.0), *rot);
            painter.line_segment([top_mid, rot_handle], egui::Stroke::new(1.0, ACCENT));
            painter.circle_filled(rot_handle, 6.0, egui::Color32::WHITE);
            painter.circle_stroke(rot_handle, 6.0, egui::Stroke::new(1.0, ACCENT));
            let _ = clip;
        }

        if response.drag_started() {
            if let Some(pos) = response.interact_pointer_pos() {
                // Hit-test the selected clip's handles first.
                let mut started = false;
                if let Some((_, clip, centre_px, size_px, rot)) = &selected {
                    let centre = project_rect.min + *centre_px * scale;
                    let size = *size_px * scale;
                    let corners = rotated_corners(centre, size, *rot);
                    let rot_handle =
                        rotate_point(centre, centre + egui::vec2(0.0, -size.y / 2.0 - 26.0), *rot);
                    let eval = clip.transform_at(self.playhead);
                    if pos.distance(rot_handle) <= 10.0 {
                        self.snapshot_clip(clip.id);
                        self.monitor_drag = Some(MonitorDrag {
                            clip: clip.id,
                            mode: MonitorMode::Rotate,
                            start_pointer: pos,
                            orig_eval: eval,
                            centre_screen: centre,
                            corner_screen: rot_handle,
                            start_angle: ((pos.y - centre.y) as f64)
                                .atan2((pos.x - centre.x) as f64),
                            was_playing: self.playing,
                        });
                        started = true;
                    } else if let Some(corner) =
                        corners.iter().find(|c| pos.distance(**c) <= 10.0)
                    {
                        self.snapshot_clip(clip.id);
                        self.monitor_drag = Some(MonitorDrag {
                            clip: clip.id,
                            mode: MonitorMode::Scale,
                            start_pointer: pos,
                            orig_eval: eval,
                            centre_screen: centre,
                            corner_screen: *corner,
                            start_angle: 0.0,
                            was_playing: self.playing,
                        });
                        started = true;
                    } else if point_in_rotated_rect(centre, size, *rot, pos) {
                        self.snapshot_clip(clip.id);
                        self.monitor_drag = Some(MonitorDrag {
                            clip: clip.id,
                            mode: MonitorMode::Move,
                            start_pointer: pos,
                            orig_eval: eval,
                            centre_screen: centre,
                            corner_screen: centre,
                            start_angle: 0.0,
                            was_playing: self.playing,
                        });
                        started = true;
                    }
                }
                if !started {
                    // Select the topmost clip under the pointer and
                    // start moving it.
                    let visible: Vec<(TrackId, Clip)> =
                        ves_core::visible_video_clips_at(&self.editor.project, self.playhead)
                            .into_iter()
                            .map(|(t, c)| (t.id, c.clone()))
                            .collect();
                    for (track_id, clip) in visible.iter().rev() {
                        if let Some((centre_px, size_px, rot, _)) =
                            clip_display_rect(&self.editor.project, clip, self.playhead)
                        {
                            let centre = project_rect.min + centre_px * scale;
                            let size = size_px * scale;
                            if point_in_rotated_rect(centre, size, rot, pos) {
                                self.selected_clip = Some((*track_id, clip.id));
                                self.selected_track = Some(*track_id);
                                self.prop_for = None;
                                self.text_buf_for = None;
                                self.snapshot_clip(clip.id);
                                self.monitor_drag = Some(MonitorDrag {
                                    clip: clip.id,
                                    mode: MonitorMode::Move,
                                    start_pointer: pos,
                                    orig_eval: clip.transform_at(self.playhead),
                                    centre_screen: centre,
                                    corner_screen: centre,
                                    start_angle: 0.0,
                                    was_playing: self.playing,
                                });
                                break;
                            }
                        }
                    }
                }
                if self.monitor_drag.is_some() && self.playing {
                    // Pause the stream while dragging; single-shot /
                    // still frames take over (restarted on release).
                    self.audio_stream = None;
                    self.audio = None;
                    self.engine = None;
                }
            }
        }

        if response.dragged() {
            if let (Some(pos), Some(drag)) =
                (response.interact_pointer_pos(), self.monitor_drag.as_ref())
            {
                let (clip_id, mode, orig) = (drag.clip, drag.mode, drag.orig_eval);
                match mode {
                    MonitorMode::Move => {
                        let dx = (pos.x - drag.start_pointer.x) as f64 / scale as f64;
                        let dy = (pos.y - drag.start_pointer.y) as f64 / scale as f64;
                        self.live_set_prop(clip_id, KeyframeProp::PosX, orig.x + dx);
                        self.live_set_prop(clip_id, KeyframeProp::PosY, orig.y + dy);
                    }
                    MonitorMode::Scale => {
                        let d0 = drag.start_pointer.distance(drag.centre_screen).max(1.0);
                        let d1 = pos.distance(drag.centre_screen);
                        let new_scale = (orig.scale * (d1 / d0) as f64).clamp(0.01, 20.0);
                        self.live_set_prop(clip_id, KeyframeProp::Scale, new_scale);
                    }
                    MonitorMode::Rotate => {
                        let angle = ((pos.y - drag.centre_screen.y) as f64)
                            .atan2((pos.x - drag.centre_screen.x) as f64);
                        let delta_deg = (angle - drag.start_angle).to_degrees();
                        self.live_set_prop(
                            clip_id,
                            KeyframeProp::Rotation,
                            orig.rotation_deg + delta_deg,
                        );
                    }
                }
            }
        }

        if response.drag_stopped() {
            if let Some(drag) = self.monitor_drag.take() {
                self.commit_snapshot();
                if drag.was_playing {
                    self.start_playback();
                }
            }
        }

        let hint = if selected.is_none() && self.selected_clip.is_some() {
            Some("再生ヘッドを選択クリップ上に置くと直接操作できます")
        } else if selected.is_some() {
            Some("枠ドラッグ=移動 / 隅=拡大縮小 / 上のハンドル=回転")
        } else {
            None
        };
        if let Some(hint) = hint {
            let font = egui::FontId::proportional(11.0);
            let galley = painter.layout_no_wrap(hint.to_string(), font.clone(), TEXT);
            let text_rect = egui::Rect::from_min_size(
                project_rect.left_bottom() + egui::vec2(6.0, -6.0 - galley.size().y),
                galley.size(),
            );
            painter.rect_filled(
                text_rect.expand(3.0),
                2.0,
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 170),
            );
            painter.text(
                text_rect.min,
                egui::Align2::LEFT_TOP,
                hint,
                font,
                TEXT,
            );
        }
    }

    // ---------- UI: effect controls ----------

    fn stopwatch_button(ui: &mut egui::Ui, on: bool) -> bool {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
        let painter = ui.painter_at(rect);
        let colour = if on { ACCENT } else { TEXT_DIM };
        let centre = rect.center() + egui::vec2(0.0, 1.0);
        painter.circle_stroke(centre, 7.0, egui::Stroke::new(1.5, colour));
        painter.line_segment(
            [centre, centre + egui::vec2(0.0, -4.5)],
            egui::Stroke::new(1.5, colour),
        );
        painter.line_segment(
            [
                rect.center() + egui::vec2(-3.0, -9.0),
                rect.center() + egui::vec2(3.0, -9.0),
            ],
            egui::Stroke::new(1.5, colour),
        );
        if on {
            painter.circle_filled(centre, 2.0, ACCENT);
        }
        response
            .on_hover_text(if on {
                "キーフレーム有効（クリックで全削除）"
            } else {
                "キーフレームを有効化（現在位置に打つ）"
            })
            .clicked()
    }

    /// One transform/volume property row: stopwatch toggle, label,
    /// numeric input (percent for scale/opacity/volume).
    fn prop_row(
        &mut self,
        ui: &mut egui::Ui,
        clip: &Clip,
        prop: KeyframeProp,
        range: std::ops::RangeInclusive<f64>,
        speed: f64,
        percent: bool,
    ) {
        let rel = (self.playhead - clip.timeline_start).clamp(0.0, clip.duration);
        let value = eval_prop(clip, prop, rel);
        let kf_on = !clip.keyframes.get(prop).is_empty();
        ui.horizontal(|ui| {
            if Self::stopwatch_button(ui, kf_on) {
                if kf_on {
                    let r = self.editor.clear_keyframes(clip.id, prop);
                    self.report(r, "キーフレームを削除しました");
                    if self.selected_kf.map(|(p, _)| p) == Some(prop) {
                        self.selected_kf = None;
                    }
                } else {
                    let r = self
                        .editor
                        .set_keyframe(clip.id, prop, rel, value, Interp::Linear);
                    self.report(r, "キーフレームを有効化しました");
                    self.selected_prop = prop;
                }
            }
            let label_resp = ui.selectable_label(
                self.selected_prop == prop,
                egui::RichText::new(prop_label(prop)).size(12.0),
            );
            if label_resp.clicked() {
                self.selected_prop = prop;
            }
            let mut shown = if percent { value * 100.0 } else { value };
            let shown_range = if percent {
                (*range.start() * 100.0)..=(*range.end() * 100.0)
            } else {
                range
            };
            let mut dv = egui::DragValue::new(&mut shown)
                .speed(if percent { speed * 100.0 } else { speed })
                .range(shown_range);
            if percent {
                dv = dv.suffix("%");
            }
            let resp = ui.add(dv);
            if resp.changed() {
                let v = if percent { shown / 100.0 } else { shown };
                self.live_set_prop(clip.id, prop, v);
                self.selected_prop = prop;
            }
            if resp.drag_stopped() || resp.lost_focus() {
                self.commit_snapshot();
            }
            if kf_on {
                ui.label(
                    egui::RichText::new(format!("KF×{}", clip.keyframes.get(prop).len()))
                        .size(10.0)
                        .color(ACCENT),
                );
            }
        });
    }

    fn kf_strip(&mut self, ui: &mut egui::Ui, clip: &Clip) {
        let prop = self.selected_prop;
        ui.horizontal(|ui| {
            ui.label(format!("キーフレーム: {}", prop_label(prop)));
            if ui.button("追加").clicked() {
                let rel = (self.playhead - clip.timeline_start).clamp(0.0, clip.duration);
                let v = eval_prop(clip, prop, rel);
                let r = self.editor.set_keyframe(clip.id, prop, rel, v, Interp::Linear);
                if self.report(r, "キーフレームを追加しました").is_some() {
                    self.selected_kf = Some((prop, rel));
                }
            }
            let has_sel = self
                .selected_kf
                .map(|(p, _)| p == prop)
                .unwrap_or(false);
            if ui
                .add_enabled(has_sel, egui::Button::new("削除"))
                .clicked()
            {
                if let Some((_, t)) = self.selected_kf {
                    let r = self.editor.remove_keyframe(clip.id, prop, t);
                    if self.report(r, "キーフレームを削除しました").is_some() {
                        self.selected_kf = None;
                    }
                }
            }
        });
        // Interpolation buttons for the selected keyframe.
        let sel_interp = self.selected_kf.and_then(|(p, t)| {
            if p != prop {
                return None;
            }
            clip.keyframes
                .get(prop)
                .iter()
                .find(|k| (k.t - t).abs() <= ves_core::EPS)
                .map(|k| (k.t, k.v, k.interp))
        });
        ui.horizontal(|ui| {
            ui.label("補間:");
            for interp in [Interp::Linear, Interp::Hold, Interp::Smooth] {
                let on = sel_interp.map(|(_, _, i)| i == interp).unwrap_or(false);
                let btn = egui::Button::new(interp_label(interp)).fill(if on {
                    ACCENT
                } else {
                    egui::Color32::from_rgb(51, 51, 51)
                });
                if ui.add_enabled(sel_interp.is_some(), btn).clicked() {
                    if let Some((t, v, _)) = sel_interp {
                        let r = self.editor.set_keyframe(clip.id, prop, t, v, interp);
                        self.report(r, "補間を変更しました");
                    }
                }
            }
        });

        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 44.0),
            egui::Sense::click_and_drag(),
        );
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 2.0, egui::Color32::from_rgb(26, 26, 26));
        painter.rect_stroke(rect, 2.0, egui::Stroke::new(1.0, BORDER));
        let dur = clip.duration.max(1e-6);
        // Inset by the diamond radius so keyframes at t=0 / t=duration
        // are fully visible.
        let x_of = |t: f64| rect.left() + 7.0 + (t / dur) as f32 * (rect.width() - 14.0);
        // Value curve.
        let mut vmin = f64::INFINITY;
        let mut vmax = f64::NEG_INFINITY;
        for i in 0..=48 {
            let v = eval_prop(clip, prop, dur * i as f64 / 48.0);
            vmin = vmin.min(v);
            vmax = vmax.max(v);
        }
        if !vmin.is_finite() || (vmax - vmin).abs() < 1e-9 {
            vmin -= 0.5;
            vmax += 0.5;
        }
        let pad = (vmax - vmin) * 0.15;
        vmin -= pad;
        vmax += pad;
        let y_of = |v: f64| {
            rect.bottom() - 4.0 - ((v - vmin) / (vmax - vmin)) as f32 * (rect.height() - 8.0)
        };
        let mut prev: Option<egui::Pos2> = None;
        for i in 0..=48 {
            let t = dur * i as f64 / 48.0;
            let p = egui::pos2(x_of(t), y_of(eval_prop(clip, prop, t)));
            if let Some(prev) = prev {
                painter.line_segment([prev, p], egui::Stroke::new(1.0, TEXT_DIM));
            }
            prev = Some(p);
        }
        // Playhead marker.
        if self.playhead >= clip.timeline_start && self.playhead <= clip.timeline_end() {
            let px = x_of(self.playhead - clip.timeline_start);
            painter.line_segment(
                [egui::pos2(px, rect.top()), egui::pos2(px, rect.bottom())],
                egui::Stroke::new(1.0, PLAYHEAD),
            );
        }
        // Diamonds.
        let kfs = clip.keyframes.get(prop).clone();
        for kf in &kfs {
            let centre = egui::pos2(x_of(kf.t), y_of(kf.v));
            let r = 6.0;
            let diamond = vec![
                centre + egui::vec2(0.0, -r),
                centre + egui::vec2(r, 0.0),
                centre + egui::vec2(0.0, r),
                centre + egui::vec2(-r, 0.0),
            ];
            let selected = self
                .selected_kf
                .map(|(p, t)| p == prop && (t - kf.t).abs() <= ves_core::EPS)
                .unwrap_or(false);
            painter.add(egui::Shape::convex_polygon(
                diamond,
                if selected { ACCENT } else { egui::Color32::WHITE },
                egui::Stroke::new(1.0, ACCENT),
            ));
        }
        if kfs.is_empty() {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "キーフレームなし（ストップウォッチで有効化）",
                egui::FontId::proportional(11.0),
                TEXT_DIM,
            );
        }
        // Interaction: select / drag keyframes, click seeks.
        if response.drag_started() || response.clicked() {
            if let Some(pos) = response.interact_pointer_pos() {
                let hit = kfs.iter().find(|kf| {
                    let centre = egui::pos2(x_of(kf.t), y_of(kf.v));
                    centre.distance(pos) <= 9.0
                });
                if let Some(kf) = hit {
                    self.selected_kf = Some((prop, kf.t));
                    if response.drag_started() {
                        self.snapshot_clip(clip.id);
                        self.kf_drag = Some(KfDrag {
                            clip: clip.id,
                            prop,
                            current_t: kf.t,
                        });
                    }
                } else if response.clicked() {
                    let t = ((pos.x - rect.left() - 7.0) / (rect.width() - 14.0)) as f64 * dur;
                    self.stop_playback();
                    self.playhead = clip.timeline_start + t.clamp(0.0, dur);
                }
            }
        }
        if response.dragged() {
            if let (Some(pos), Some(drag)) =
                (response.interact_pointer_pos(), self.kf_drag.as_ref())
            {
                if drag.clip == clip.id {
                    let new_t = (((pos.x - rect.left() - 7.0) / (rect.width() - 14.0)) as f64 * dur)
                        .clamp(0.0, dur);
                    let cur_t = drag.current_t;
                    if (new_t - cur_t).abs() > 1e-9 {
                        if let Some(c) = self.editor.project.clip_mut(clip.id) {
                            let list = c.keyframes.get(prop).clone();
                            if let Some(kf) =
                                list.iter().find(|k| (k.t - cur_t).abs() <= ves_core::EPS)
                            {
                                let (v, interp) = (kf.v, kf.interp);
                                let collision = list.iter().any(|k| {
                                    (k.t - cur_t).abs() > ves_core::EPS
                                        && (k.t - new_t).abs() <= ves_core::EPS
                                });
                                if !collision {
                                    c.keyframes.remove(prop, cur_t);
                                    c.keyframes.set(prop, new_t, v, interp);
                                    self.selected_kf = Some((prop, new_t));
                                    if let Some(d) = self.kf_drag.as_mut() {
                                        d.current_t = new_t;
                                    }
                                }
                            }
                        }
                        self.touch_snapshot();
                    }
                }
            }
        }
        if response.drag_stopped() && self.kf_drag.is_some() {
            self.kf_drag = None;
            self.commit_snapshot();
        }
        ui.label(
            egui::RichText::new("ダイヤモンド: クリック選択 / ドラッグで時刻移動 / Deleteで削除")
                .size(10.0)
                .color(TEXT_DIM),
        );
    }

    fn fx_slider(
        &mut self,
        ui: &mut egui::Ui,
        clip_id: ClipId,
        label: &str,
        range: std::ops::RangeInclusive<f64>,
        get: impl Fn(&Effects) -> f64,
        set: impl Fn(&mut Effects, f64),
    ) {
        let Some((_, clip)) = self.editor.project.find_clip(clip_id) else {
            return;
        };
        let mut v = get(&clip.effects);
        let resp = ui.add(egui::Slider::new(&mut v, range).text(label));
        if resp.changed() {
            let mut fx = self
                .editor
                .project
                .find_clip(clip_id)
                .map(|(_, c)| c.effects)
                .unwrap_or_default();
            set(&mut fx, v);
            self.live_set_effects(clip_id, fx);
        }
        if resp.drag_stopped() || resp.lost_focus() {
            self.commit_snapshot();
        }
    }

    fn effects_section(&mut self, ui: &mut egui::Ui, clip: &Clip, colour_only: bool) {
        let id = clip.id;
        ui.heading("エフェクト");
        self.fx_slider(ui, id, "明るさ", -1.0..=1.0, |e| e.brightness, |e, v| e.brightness = v);
        self.fx_slider(ui, id, "コントラスト", 0.0..=2.0, |e| e.contrast, |e, v| e.contrast = v);
        self.fx_slider(ui, id, "彩度", 0.0..=3.0, |e| e.saturation, |e, v| e.saturation = v);
        self.fx_slider(ui, id, "色温度", -2000.0..=2000.0, |e| e.temperature, |e, v| e.temperature = v);
        self.fx_slider(ui, id, "ティント", -100.0..=100.0, |e| e.tint, |e, v| e.tint = v);
        if colour_only {
            ui.separator();
            ui.label("リフト（シャドウ）");
            for (i, name) in ["R", "G", "B"].iter().enumerate() {
                self.fx_slider(ui, id, &format!("リフト{name}"), -1.0..=1.0, move |e| e.lift[i], move |e, v| e.lift[i] = v);
            }
            ui.label("ガンマ（ミッドトーン）");
            for (i, name) in ["R", "G", "B"].iter().enumerate() {
                self.fx_slider(ui, id, &format!("ガンマ{name}"), -1.0..=1.0, move |e| e.gamma[i], move |e, v| e.gamma[i] = v);
            }
            ui.label("ゲイン（ハイライト）");
            for (i, name) in ["R", "G", "B"].iter().enumerate() {
                self.fx_slider(ui, id, &format!("ゲイン{name}"), -1.0..=1.0, move |e| e.gain[i], move |e, v| e.gain[i] = v);
            }
            if ui.button("カラーをリセット").clicked() {
                self.snapshot_clip(id);
                let mut fx = clip.effects;
                let d = Effects::default();
                fx.brightness = d.brightness;
                fx.contrast = d.contrast;
                fx.saturation = d.saturation;
                fx.temperature = d.temperature;
                fx.tint = d.tint;
                fx.lift = d.lift;
                fx.gamma = d.gamma;
                fx.gain = d.gain;
                self.live_set_effects(id, fx);
                self.commit_snapshot();
            }
            return;
        }
        self.fx_slider(ui, id, "ぼかし", 0.0..=50.0, |e| e.blur, |e, v| e.blur = v);
        self.fx_slider(ui, id, "シャープ", 0.0..=3.0, |e| e.sharpen, |e, v| e.sharpen = v);
        ui.horizontal(|ui| {
            let mut fh = clip.effects.flip_h;
            let mut fv = clip.effects.flip_v;
            let mut changed = false;
            if ui.checkbox(&mut fh, "水平反転").changed() {
                changed = true;
            }
            if ui.checkbox(&mut fv, "垂直反転").changed() {
                changed = true;
            }
            if changed {
                let mut fx = clip.effects;
                fx.flip_h = fh;
                fx.flip_v = fv;
                self.live_set_effects(id, fx);
                self.commit_snapshot();
            }
        });
        ui.label("クロップ（px）");
        ui.horizontal(|ui| {
            for (label, get, set) in [
                ("左", (|e: &Effects| e.crop.left) as fn(&Effects) -> f64, (|e: &mut Effects, v: f64| e.crop.left = v) as fn(&mut Effects, f64)),
                ("上", (|e: &Effects| e.crop.top) as fn(&Effects) -> f64, (|e: &mut Effects, v: f64| e.crop.top = v) as fn(&mut Effects, f64)),
                ("右", (|e: &Effects| e.crop.right) as fn(&Effects) -> f64, (|e: &mut Effects, v: f64| e.crop.right = v) as fn(&mut Effects, f64)),
                ("下", (|e: &Effects| e.crop.bottom) as fn(&Effects) -> f64, (|e: &mut Effects, v: f64| e.crop.bottom = v) as fn(&mut Effects, f64)),
            ] {
                ui.label(label);
                let mut v = get(&clip.effects);
                let resp = ui.add(
                    egui::DragValue::new(&mut v)
                        .speed(1.0)
                        .range(0.0..=4000.0),
                );
                if resp.changed() {
                    let mut fx = self
                        .editor
                        .project
                        .find_clip(id)
                        .map(|(_, c)| c.effects)
                        .unwrap_or_default();
                    set(&mut fx, v);
                    self.live_set_effects(id, fx);
                }
                if resp.drag_stopped() || resp.lost_focus() {
                    self.commit_snapshot();
                }
            }
        });
        if !clip.is_text() {
            ui.separator();
            ui.label("速度");
            let mut speed = self
                .pending_speed
                .filter(|(cid, _)| *cid == id)
                .map(|(_, v)| v)
                .unwrap_or(clip.speed);
            let resp = ui.add(
                egui::Slider::new(&mut speed, MIN_SPEED..=MAX_SPEED)
                    .text("速度")
                    .custom_formatter(|v, _| format!("×{v:.2}")),
            );
            if resp.changed() {
                self.pending_speed = Some((id, speed));
            }
            if resp.drag_stopped() || resp.lost_focus() {
                if let Some((cid, v)) = self.pending_speed.take() {
                    if (v - clip.speed).abs() > 1e-9 {
                        let r = self.editor.set_speed(cid, v);
                        self.report(r, "速度を変更しました");
                        self.prop_for = None;
                    }
                }
            }
            ui.horizontal(|ui| {
                ui.label("速度（数値）:");
                let mut v = speed;
                let r2 = ui.add(
                    egui::DragValue::new(&mut v)
                        .speed(0.05)
                        .range(MIN_SPEED..=MAX_SPEED),
                );
                if r2.changed() {
                    self.pending_speed = Some((id, v));
                }
                if r2.lost_focus() || r2.drag_stopped() {
                    if let Some((cid, vv)) = self.pending_speed.take() {
                        if (vv - clip.speed).abs() > 1e-9 {
                            let r = self.editor.set_speed(cid, vv);
                            self.report(r, "速度を変更しました");
                            self.prop_for = None;
                        }
                    }
                }
            });
        }
        ui.separator();
        ui.label("音声フェード（秒）");
        let (mut fi, mut fo) = self
            .pending_fades
            .filter(|(cid, _, _)| *cid == id)
            .map(|(_, a, b)| (a, b))
            .unwrap_or((clip.audio_fade_in, clip.audio_fade_out));
        let max_fade = (clip.duration / 2.0).max(0.0);
        let r1 = ui.add(egui::Slider::new(&mut fi, 0.0..=max_fade).text("フェードイン"));
        let r2 = ui.add(egui::Slider::new(&mut fo, 0.0..=max_fade).text("フェードアウト"));
        if r1.changed() || r2.changed() {
            self.pending_fades = Some((id, fi, fo));
        }
        if r1.drag_stopped() || r2.drag_stopped() || r1.lost_focus() || r2.lost_focus() {
            if let Some((cid, a, b)) = self.pending_fades.take() {
                let r = self.editor.set_audio_fades(cid, a, b);
                self.report(r, "フェードを設定しました");
            }
        }
    }

    fn text_section(&mut self, ui: &mut egui::Ui, clip: &Clip) {
        let Some(props) = clip.text_props().cloned() else {
            return;
        };
        ui.heading("テロップ");
        if self.text_buf_for != Some(clip.id) {
            self.text_buf = props.text.clone();
            self.text_buf_for = Some(clip.id);
        }
        let resp = ui.add(
            egui::TextEdit::multiline(&mut self.text_buf)
                .desired_rows(3)
                .hint_text("テロップのテキスト"),
        );
        if resp.changed() {
            let mut p = props.clone();
            p.text = self.text_buf.clone();
            self.live_set_text(clip.id, p);
        }
        if resp.lost_focus() {
            self.commit_snapshot();
        }
        let mut font_size = props.font_size;
        let r = ui.add(egui::Slider::new(&mut font_size, 8.0..=300.0).text("フォントサイズ"));
        if r.changed() {
            let mut p = props.clone();
            p.font_size = font_size;
            self.live_set_text(clip.id, p);
        }
        if r.drag_stopped() || r.lost_focus() {
            self.commit_snapshot();
        }
        ui.horizontal(|ui| {
            ui.label("文字色:");
            let mut colour = rgba_to_color(props.color);
            let r = ui.color_edit_button_srgba(&mut colour);
            if r.changed() {
                let mut p = props.clone();
                p.color = color_to_rgba(colour);
                self.live_set_text(clip.id, p);
            }
        });
        let mut bg = props.bg_enabled;
        if ui.checkbox(&mut bg, "背景").changed() {
            let mut p = props.clone();
            p.bg_enabled = bg;
            self.live_set_text(clip.id, p);
            self.commit_snapshot();
        }
        if props.bg_enabled {
            ui.horizontal(|ui| {
                ui.label("背景色:");
                let mut colour = rgba_to_color(props.bg_color);
                let r = ui.color_edit_button_srgba(&mut colour);
                if r.changed() {
                    let mut p = props.clone();
                    p.bg_color = color_to_rgba(colour);
                    self.live_set_text(clip.id, p);
                }
            });
        }
        let mut outline = props.outline_enabled;
        if ui.checkbox(&mut outline, "縁取り").changed() {
            let mut p = props.clone();
            p.outline_enabled = outline;
            self.live_set_text(clip.id, p);
            self.commit_snapshot();
        }
    }

    fn transition_section(&mut self, ui: &mut egui::Ui) {
        // Resolve the transition to show: explicit selection, or the
        // one at the selected cut.
        let mut trans: Option<Transition> = self
            .selected_transition
            .and_then(|id| self.editor.project.transition(id).cloned());
        if trans.is_none() {
            if let Some((track, cut)) = self.selected_cut {
                trans = self
                    .editor
                    .project
                    .transitions
                    .iter()
                    .find(|t| t.track_id == track && (t.cut_time - cut).abs() <= ves_core::EPS)
                    .cloned();
                if let Some(t) = &trans {
                    self.selected_transition = Some(t.id);
                }
            }
        }
        if let Some(tr) = trans {
            ui.heading("トランジション");
            ui.label(format!("カット点: {}", fmt_time(tr.cut_time)));
            ui.horizontal(|ui| {
                for kind in [
                    TransitionKind::Dissolve,
                    TransitionKind::FadeBlack,
                    TransitionKind::WipeLeft,
                    TransitionKind::WipeRight,
                ] {
                    let on = tr.kind == kind;
                    let btn = egui::Button::new(transition_kind_label(kind)).fill(if on {
                        ACCENT
                    } else {
                        egui::Color32::from_rgb(51, 51, 51)
                    });
                    if ui.add(btn).clicked() && !on {
                        let r = self.editor.set_transition(tr.id, tr.duration, kind);
                        self.report(r, "トランジションを変更しました");
                    }
                }
            });
            let max_dur = self
                .editor
                .project
                .track(tr.track_id)
                .and_then(|t| t.adjacent_pair_at(tr.cut_time))
                .map(|(l, r)| 2.0 * l.duration.min(r.duration))
                .unwrap_or(2.0);
            let mut dur = tr.duration;
            let resp = ui.add(
                egui::Slider::new(&mut dur, 0.1..=max_dur.max(0.2)).text("長さ（秒）"),
            );
            if resp.changed() {
                if self.trans_snapshot.is_none() {
                    self.trans_snapshot = Some(tr.clone());
                }
                if let Some(t) = self
                    .editor
                    .project
                    .transitions
                    .iter_mut()
                    .find(|t| t.id == tr.id)
                {
                    t.duration = dur;
                }
                self.bump_rev();
            }
            if resp.drag_stopped() || resp.lost_focus() {
                if let Some(orig) = self.trans_snapshot.take() {
                    if let Some(t) = self
                        .editor
                        .project
                        .transitions
                        .iter_mut()
                        .find(|t| t.id == orig.id)
                    {
                        t.duration = orig.duration;
                    }
                    let r = self.editor.set_transition(orig.id, dur, orig.kind);
                    self.report(r, "トランジションの長さを変更しました");
                }
            }
            if ui.button("トランジションを削除").clicked() {
                let r = self.editor.remove_transition(tr.id);
                if self.report(r, "トランジションを削除しました").is_some() {
                    self.selected_transition = None;
                }
            }
            return;
        }
        if let Some((track, cut)) = self.selected_cut {
            ui.heading("カット点");
            ui.label(format!("カット点: {}", fmt_time(cut)));
            if ui.button("トランジション追加（ディゾルブ 0.5秒）").clicked() {
                let r = self
                    .editor
                    .add_transition(track, cut, 0.5, TransitionKind::Dissolve);
                if let Some(id) = self.report(r, "トランジションを追加しました") {
                    self.selected_transition = Some(id);
                }
            }
        }
    }

    fn marker_section(&mut self, ui: &mut egui::Ui) {
        let Some(idx) = self.selected_marker else {
            return;
        };
        let Some(marker) = self.editor.project.markers.get(idx).cloned() else {
            self.selected_marker = None;
            return;
        };
        ui.heading("マーカー");
        ui.label(format!("位置: {}", fmt_timecode(marker.t, self.editor.project.fps)));
        if self.marker_buf_for != Some(idx) {
            self.marker_name_buf = marker.name.clone();
            self.marker_buf_for = Some(idx);
        }
        ui.horizontal(|ui| {
            ui.label("名前:");
            let resp = ui.text_edit_singleline(&mut self.marker_name_buf);
            if resp.lost_focus() && self.marker_name_buf != marker.name {
                let name = self.marker_name_buf.clone();
                let r = self.editor.rename_marker(idx, name);
                self.report(r, "マーカー名を変更しました");
            }
        });
        ui.horizontal(|ui| {
            ui.label("色:");
            let mut colour = rgba_to_color(marker.color);
            let r = ui.color_edit_button_srgba(&mut colour);
            if r.changed() {
                let rr = self.editor.set_marker_color(idx, color_to_rgba(colour));
                self.report(rr, "");
            }
        });
        ui.horizontal(|ui| {
            if ui.button("ジャンプ").clicked() {
                self.seek_to(marker.t);
            }
            if ui.button("削除").clicked() {
                let r = self.editor.remove_marker(idx);
                if self.report(r, "マーカーを削除しました").is_some() {
                    self.selected_marker = None;
                    self.marker_buf_for = None;
                }
            }
        });
    }

    fn effect_controls(&mut self, ctx: &egui::Context) {
        egui::SidePanel::right("effect_controls")
            .default_width(300.0)
            .show(ctx, |ui| {
                ui.heading("エフェクトコントロール");
                egui::ScrollArea::vertical().show(ui, |ui| {
                    self.sync_prop_buffers();
                    match self.selected_clip_ref() {
                        Some((track, clip)) => {
                            let clip_name = if let Some(props) = clip.text_props() {
                                let head: String = props.text.chars().take(16).collect();
                                format!("テロップ: {head}")
                            } else {
                                clip.media_id()
                                    .and_then(|id| self.editor.project.media(id))
                                    .map(|m| m.display_name().to_string())
                                    .unwrap_or_default()
                            };
                            ui.label(format!("クリップ: {clip_name}"));
                            ui.separator();
                            ui.label("トランスフォーム");
                            self.prop_row(ui, &clip, KeyframeProp::PosX, -4000.0..=4000.0, 1.0, false);
                            self.prop_row(ui, &clip, KeyframeProp::PosY, -4000.0..=4000.0, 1.0, false);
                            self.prop_row(ui, &clip, KeyframeProp::Scale, 0.0..=5.0, 0.01, true);
                            self.prop_row(ui, &clip, KeyframeProp::Rotation, -360.0..=360.0, 0.5, false);
                            self.prop_row(ui, &clip, KeyframeProp::Opacity, 0.0..=1.0, 0.01, true);
                            self.prop_row(ui, &clip, KeyframeProp::Volume, 0.0..=2.0, 0.01, true);
                            ui.separator();
                            self.kf_strip(ui, &clip);
                            ui.separator();
                            if clip.is_text() {
                                self.text_section(ui, &clip);
                                ui.separator();
                            }
                            self.effects_section(ui, &clip, false);
                            ui.separator();
                            ui.label("クリップ基本情報");
                            ui.add(egui::DragValue::new(&mut self.prop_start).speed(0.05).prefix("開始位置(秒): "));
                            ui.add(egui::DragValue::new(&mut self.prop_source_in).speed(0.05).prefix("イン点(秒): "));
                            ui.add(egui::DragValue::new(&mut self.prop_duration).speed(0.05).prefix("長さ(秒): "));
                            ui.add(egui::Slider::new(&mut self.prop_volume, 0.0..=2.0).text("音量（静的値）"));
                            ui.add(egui::Slider::new(&mut self.prop_opacity, 0.0..=1.0).text("不透明度（静的値）"));
                            if ui.button("適用").clicked() {
                                let (start, source_in, duration, volume, opacity) = (
                                    self.prop_start,
                                    self.prop_source_in,
                                    self.prop_duration,
                                    self.prop_volume,
                                    self.prop_opacity,
                                );
                                let moved = self.editor.move_clip(track, clip.id, start);
                                if self.report(moved, "").is_some() {
                                    let slipped =
                                        self.editor.set_source_in(track, clip.id, source_in);
                                    if self.report(slipped, "").is_some() {
                                        let trimmed = self
                                            .editor
                                            .trim_tail(track, clip.id, start + duration);
                                        if self.report(trimmed, "").is_some() {
                                            let props = self.editor.set_clip_props(
                                                track, clip.id, volume, opacity,
                                            );
                                            self.report(props, "クリップを更新しました");
                                        }
                                    }
                                }
                                self.prop_for = None;
                            }
                            ui.separator();
                            ui.horizontal(|ui| {
                                if ui.button("分割 (S)").clicked() {
                                    self.split_selected_at_playhead();
                                }
                                if ui.button("削除").clicked() {
                                    self.delete_selected(false);
                                }
                                if ui.button("リップル削除").clicked() {
                                    self.delete_selected(true);
                                }
                            });
                        }
                        None => {
                            ui.label("タイムラインのクリップを選ぶと、ここで位置・キーフレーム・エフェクトを編集できます。");
                            ui.separator();
                            if ui.button("テロップ追加").clicked() {
                                self.add_text_clip();
                            }
                            if ui.button("マーカー追加 (M)").clicked() {
                                self.add_marker_at_playhead();
                            }
                        }
                    }
                    ui.separator();
                    self.transition_section(ui);
                    ui.separator();
                    self.marker_section(ui);
                    ui.separator();
                    ui.heading("プロジェクト情報");
                    ui.label(format!(
                        "解像度: {}x{}\nfps: {}\n長さ: {}",
                        self.editor.project.width,
                        self.editor.project.height,
                        self.editor.project.fps,
                        fmt_timecode(self.editor.project.duration(), self.editor.project.fps)
                    ));
                    if ui.button("プロジェクト設定…").clicked() {
                        self.set_w = self.editor.project.width;
                        self.set_h = self.editor.project.height;
                        self.set_fps = self.editor.project.fps;
                        self.show_settings = true;
                    }
                });
            });
    }

    // ---------- UI: colour page ----------

    fn compute_scopes(&mut self, ctx: &egui::Context) {
        if self.scope_rev == self.still_rev && self.hist_tex.is_some() {
            return;
        }
        let Some((w, h, rgba)) = self.still_rgba.clone() else {
            return;
        };
        let mut hist = [[0u32; 3]; 256];
        let mut wave = vec![0u32; 256 * 256];
        let (w_us, h_us) = (w as usize, h as usize);
        for y in 0..h_us {
            for x in 0..w_us {
                let i = (y * w_us + x) * 4;
                if i + 2 >= rgba.len() {
                    break;
                }
                let (r, g, b) = (rgba[i], rgba[i + 1], rgba[i + 2]);
                hist[r as usize][0] += 1;
                hist[g as usize][1] += 1;
                hist[b as usize][2] += 1;
                let luma = (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) as usize;
                let col = x * 256 / w_us.max(1);
                wave[col * 256 + luma.min(255)] += 1;
            }
        }
        // Histogram image 256x128.
        let max_hist = hist.iter().flat_map(|c| c.iter()).copied().max().unwrap_or(1) as f32;
        let mut hist_img = egui::ColorImage::new([256, 128], egui::Color32::from_rgb(18, 18, 18));
        for x in 0..256 {
            for ch in 0..3 {
                let frac = ((hist[x][ch] as f32 / max_hist).sqrt()).clamp(0.0, 1.0);
                let height = (frac * 127.0) as usize;
                for y in 0..height {
                    let idx = (127 - y) * 256 + x;
                    let px = &mut hist_img.pixels[idx];
                    let add = [90u8, 90, 90];
                    let mut rgb = [px.r(), px.g(), px.b()];
                    rgb[ch] = rgb[ch].saturating_add(add[ch]);
                    *px = egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                }
            }
        }
        // Luma waveform image 256x256.
        let max_wave = wave.iter().copied().max().unwrap_or(1) as f32;
        let log_max = (max_wave + 1.0).ln().max(1e-6);
        let mut wave_img = egui::ColorImage::new([256, 256], egui::Color32::from_rgb(10, 14, 10));
        for col in 0..256 {
            for luma in 0..256 {
                let count = wave[col * 256 + luma];
                if count == 0 {
                    continue;
                }
                let intensity = (((count as f32 + 1.0).ln() / log_max) * 255.0) as u8;
                let idx = (255 - luma) * 256 + col;
                wave_img.pixels[idx] = egui::Color32::from_rgb(20, intensity, 30);
            }
        }
        match &mut self.hist_tex {
            Some(tex) => tex.set(hist_img, egui::TextureOptions::NEAREST),
            None => {
                self.hist_tex =
                    Some(ctx.load_texture("scope-hist", hist_img, egui::TextureOptions::NEAREST));
            }
        }
        match &mut self.wave_tex {
            Some(tex) => tex.set(wave_img, egui::TextureOptions::NEAREST),
            None => {
                self.wave_tex =
                    Some(ctx.load_texture("scope-wave", wave_img, egui::TextureOptions::NEAREST));
            }
        }
        self.scope_rev = self.still_rev;
    }

    fn scopes_panel(&mut self, ctx: &egui::Context) {
        self.compute_scopes(ctx);
        egui::SidePanel::left("scopes_panel")
            .default_width(300.0)
            .show(ctx, |ui| {
                ui.heading("スコープ");
                ui.label("RGBヒストグラム");
                if let Some(tex) = &self.hist_tex {
                    ui.image((tex.id(), egui::vec2(280.0, 140.0)));
                } else {
                    ui.label("フレーム取得中…（再生ヘッドを動かすと更新されます）");
                }
                ui.separator();
                ui.label("ルマ波形");
                if let Some(tex) = &self.wave_tex {
                    ui.image((tex.id(), egui::vec2(280.0, 280.0)));
                } else {
                    ui.label("フレーム取得中…");
                }
                ui.separator();
                ui.label("スコープは現在のプログラムフレーム（合成結果）から計算しています。");
                if ui.button("フレームを再取得").clicked() {
                    self.still_rev = u64::MAX;
                    self.scope_rev = u64::MAX;
                    self.still_seen = (u64::MAX, -1.0);
                }
            });
    }

    fn color_controls(&mut self, ctx: &egui::Context) {
        egui::SidePanel::right("color_controls")
            .default_width(300.0)
            .show(ctx, |ui| {
                ui.heading("カラー調整");
                egui::ScrollArea::vertical().show(ui, |ui| {
                    match self.selected_clip_ref() {
                        Some((_, clip)) => {
                            let name = if clip.is_text() {
                                "テロップ".to_string()
                            } else {
                                clip.media_id()
                                    .and_then(|id| self.editor.project.media(id))
                                    .map(|m| m.display_name().to_string())
                                    .unwrap_or_default()
                            };
                            ui.label(format!("対象クリップ: {name}"));
                            ui.label("スライダは即時プレビューされ、離すと1回分のUndoとして確定します。");
                            ui.separator();
                            self.effects_section(ui, &clip, true);
                        }
                        None => {
                            ui.label("カラー調整するクリップが選択されていません。");
                            if ui.button("再生ヘッドのクリップを選択").clicked() {
                                if let Some((track, clip)) =
                                    ves_core::top_video_clip_at(&self.editor.project, self.playhead)
                                {
                                    self.selected_clip = Some((track.id, clip.id));
                                    self.selected_track = Some(track.id);
                                    self.prop_for = None;
                                } else {
                                    self.set_status("再生ヘッド位置に映像クリップがありません");
                                }
                            }
                        }
                    }
                });
            });
    }

    // ---------- UI: audio page ----------

    fn update_meter(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.meter_last).as_secs_f32();
        self.meter_last = now;
        let peak = self
            .audio
            .as_ref()
            .map(|a| a.shared().peak())
            .unwrap_or(0.0);
        let decay = (-dt * 7.0).exp();
        self.meter_level = peak.max(self.meter_level * decay);
        if peak >= self.meter_hold {
            self.meter_hold = peak;
            self.meter_hold_until = Some(now + Duration::from_millis(1500));
        } else if self.meter_hold_until.map(|t| now >= t).unwrap_or(true) {
            self.meter_hold *= decay;
        }
        if peak > 0.99 {
            self.meter_clip = true;
        }
    }

    fn draw_meter(&mut self, ui: &mut egui::Ui, width: f32, height: f32) {
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 2.0, egui::Color32::from_rgb(18, 18, 18));
        painter.rect_stroke(rect, 2.0, egui::Stroke::new(1.0, BORDER));
        let level = self.meter_level.clamp(0.0, 1.0);
        let bar_h = level * (rect.height() - 16.0);
        let bar = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 4.0, rect.bottom() - 4.0 - bar_h),
            egui::pos2(rect.right() - 4.0, rect.bottom() - 4.0),
        );
        // Zones: green < 0.7, yellow < 0.9, red above (drawn as
        // segments of the filled bar).
        let zone = |frac_lo: f32, frac_hi: f32, colour: egui::Color32| {
            let lo = frac_lo.min(level);
            let hi = frac_hi.min(level);
            if hi <= lo {
                return;
            }
            let y_hi = rect.bottom() - 4.0 - hi * (rect.height() - 16.0);
            let y_lo = rect.bottom() - 4.0 - lo * (rect.height() - 16.0);
            painter.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(bar.left(), y_hi),
                    egui::pos2(bar.right(), y_lo),
                ),
                0.0,
                colour,
            );
        };
        zone(0.0, 0.7, egui::Color32::from_rgb(60, 200, 90));
        zone(0.7, 0.9, egui::Color32::from_rgb(230, 200, 60));
        zone(0.9, 1.0, egui::Color32::from_rgb(230, 70, 60));
        // Peak hold tick.
        let hold_y = rect.bottom() - 4.0 - self.meter_hold.clamp(0.0, 1.0) * (rect.height() - 16.0);
        painter.line_segment(
            [
                egui::pos2(bar.left(), hold_y),
                egui::pos2(bar.right(), hold_y),
            ],
            egui::Stroke::new(2.0, egui::Color32::WHITE),
        );
        // Clip lamp.
        let lamp_centre = egui::pos2(rect.center().x, rect.top() + 7.0);
        painter.circle_filled(
            lamp_centre,
            5.0,
            if self.meter_clip {
                egui::Color32::from_rgb(240, 50, 40)
            } else {
                egui::Color32::from_rgb(70, 40, 40)
            },
        );
        if resp.clicked() {
            self.meter_clip = false;
            self.meter_hold = 0.0;
        }
        resp.on_hover_text("クリックでクリップランプとピークホールドをリセット");
    }

    fn mixer(&mut self, ui: &mut egui::Ui) {
        ui.heading("ミキサー");
        let tracks = self.display_tracks();
        let audible: Vec<ves_core::Track> = tracks
            .into_iter()
            .filter(|t| t.kind == TrackKind::Audio || t.kind == TrackKind::Video)
            .collect();
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal_top(|ui| {
                for track in &audible {
                    ui.vertical(|ui| {
                        ui.set_width(92.0);
                        let chip = match track.kind {
                            TrackKind::Video => CLIP_VIDEO,
                            TrackKind::Audio => CLIP_AUDIO,
                        };
                        ui.horizontal(|ui| {
                            let (r, _) =
                                ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter_at(r).rect_filled(r, 2.0, chip);
                            ui.label(egui::RichText::new(&track.name).strong());
                        });
                        // Fader (vertical).
                        let mut vol = track.volume;
                        let resp = ui.add_sized(
                            egui::vec2(30.0, 190.0),
                            egui::Slider::new(&mut vol, 0.0..=ves_core::MAX_TRACK_VOLUME)
                                .vertical()
                                .show_value(false),
                        );
                        if resp.changed() {
                            if self.track_audio_snapshot.is_none() {
                                self.track_audio_snapshot = Some((
                                    track.id,
                                    track.volume,
                                    track.pan,
                                    track.muted,
                                    track.solo,
                                ));
                            }
                            if let Some(t) = self.editor.project.track_mut(track.id) {
                                t.volume = vol;
                            }
                            self.bump_rev();
                        }
                        if resp.drag_stopped() || resp.lost_focus() {
                            self.commit_track_audio(track.id);
                        }
                        let db = if vol > 1e-4 {
                            format!("{:.1}dB", 20.0 * vol.log10())
                        } else {
                            "-∞dB".to_string()
                        };
                        ui.label(format!("×{vol:.2} ({db})"));
                        // Pan.
                        let mut pan = track.pan;
                        let resp = ui.add(egui::Slider::new(&mut pan, -1.0..=1.0).show_value(false));
                        if resp.changed() {
                            if self.track_audio_snapshot.is_none() {
                                self.track_audio_snapshot = Some((
                                    track.id,
                                    track.volume,
                                    track.pan,
                                    track.muted,
                                    track.solo,
                                ));
                            }
                            if let Some(t) = self.editor.project.track_mut(track.id) {
                                t.pan = pan;
                            }
                            self.bump_rev();
                        }
                        if resp.drag_stopped() || resp.lost_focus() {
                            self.commit_track_audio(track.id);
                        }
                        ui.label(format!("パン {pan:+.2}"));
                        ui.horizontal(|ui| {
                            let mute_btn = egui::Button::new("M").fill(if track.muted {
                                egui::Color32::from_rgb(200, 80, 60)
                            } else {
                                egui::Color32::from_rgb(51, 51, 51)
                            });
                            if ui.add(mute_btn).clicked() {
                                let r = self.editor.set_track_audio(
                                    track.id,
                                    track.volume,
                                    track.pan,
                                    !track.muted,
                                    track.solo,
                                );
                                self.report(r, "ミュートを切り替えました");
                            }
                            let solo_btn = egui::Button::new("S").fill(if track.solo {
                                egui::Color32::from_rgb(220, 180, 40)
                            } else {
                                egui::Color32::from_rgb(51, 51, 51)
                            });
                            if ui.add(solo_btn).clicked() {
                                let r = self.editor.set_track_audio(
                                    track.id,
                                    track.volume,
                                    track.pan,
                                    track.muted,
                                    !track.solo,
                                );
                                self.report(r, "ソロを切り替えました");
                            }
                        });
                    });
                    ui.separator();
                }
                // Master meter.
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("マスター").strong());
                    self.draw_meter(ui, 36.0, 220.0);
                    let db = if self.meter_hold > 1e-4 {
                        format!("{:.1}dB", 20.0 * self.meter_hold.log10())
                    } else {
                        "-∞dB".to_string()
                    };
                    ui.label(format!("ピーク {db}"));
                    if self.meter_clip {
                        ui.colored_label(egui::Color32::from_rgb(240, 80, 70), "CLIP!");
                    }
                });
            });
        });
        ui.label("フェーダ/パンは離すと1回分のUndoとして確定します。再生中にマスターメーターが動きます。");
    }

    fn commit_track_audio(&mut self, track_id: TrackId) {
        let Some((id, vol, pan, muted, solo)) = self.track_audio_snapshot.take() else {
            return;
        };
        if id != track_id {
            return;
        }
        let Some(track) = self.editor.project.track(id).cloned() else {
            return;
        };
        let (fv, fp, fm, fs) = (track.volume, track.pan, track.muted, track.solo);
        if let Some(t) = self.editor.project.track_mut(id) {
            t.volume = vol;
            t.pan = pan;
            t.muted = muted;
            t.solo = solo;
        }
        if (fv - vol).abs() > 1e-12 || (fp - pan).abs() > 1e-12 || fm != muted || fs != solo {
            let r = self.editor.set_track_audio(id, fv, fp, fm, fs);
            self.report(r, "トラック音量を変更しました");
        }
    }

    // ---------- UI: deliver page ----------

    fn ensure_encoders(&mut self) {
        if self.encoders_cache.is_some() {
            return;
        }
        let Some(tools) = self.tools.clone() else {
            self.encoders_cache = Some(Err("FFmpegが見つかりません".to_string()));
            return;
        };
        self.encoders_cache = Some(match ves_media::list_encoders(&tools) {
            Ok(set) => {
                // Only the H.264 encoders this app can use, in
                // preference order (list_encoders returns every
                // encoder ffmpeg knows).
                let list: Vec<String> = ves_media::ENCODER_PREFERENCE
                    .iter()
                    .filter(|e| set.contains(**e))
                    .map(|e| e.to_string())
                    .collect();
                Ok(list)
            }
            Err(e) => Err(e.to_string()),
        });
    }

    fn apply_deliver_preset(&mut self, preset: DeliverPreset) {
        self.deliver_preset = preset;
        self.deliver_encoder = preset.encoder().map(|e| e.to_string());
        if let Some((w, h)) = preset.resolution() {
            if self.editor.project.width != w || self.editor.project.height != h {
                let fps = self.editor.project.fps;
                let r = self.editor.set_project_settings(w, h, fps);
                if self.report(r, "").is_some() {
                    self.set_status(format!(
                        "プリセット適用: プロジェクト解像度を {w}x{h} に変更しました（Undoで戻せます。クリップの絶対位置は維持されます）"
                    ));
                }
            }
        }
    }

    fn deliver_page(&mut self, ui: &mut egui::Ui) {
        self.ensure_encoders();
        ui.heading("デリバー（書き出し）");
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.label("プリセットを選ぶと、プロジェクト解像度がそのプリセットに変更されます（Undoで戻せます。クリップの絶対位置（ピクセル）は維持されます）。縦動画プリセットも同様に解像度を変更したまま書き出します。");
            ui.horizontal_wrapped(|ui| {
                for preset in [
                    DeliverPreset::Youtube1080,
                    DeliverPreset::Youtube4k,
                    DeliverPreset::Vertical,
                    DeliverPreset::HighQuality,
                ] {
                    let selected = self.deliver_preset == preset;
                    let btn = egui::Button::new(format!(
                        "{}\n{}",
                        preset.label(),
                        preset.note()
                    ))
                    .fill(if selected {
                        ACCENT
                    } else {
                        egui::Color32::from_rgb(51, 51, 51)
                    })
                    .min_size(egui::vec2(210.0, 52.0));
                    if ui.add(btn).clicked() {
                        self.apply_deliver_preset(preset);
                    }
                }
            });
            ui.separator();
            ui.label(format!(
                "現在のプロジェクト: {}x{} / {}fps / 長さ {}",
                self.editor.project.width,
                self.editor.project.height,
                self.editor.project.fps,
                fmt_timecode(self.editor.project.duration(), self.editor.project.fps)
            ));
            // Encoder info.
            match &self.encoders_cache {
                Some(Ok(list)) => {
                    let set: std::collections::HashSet<String> = list.iter().cloned().collect();
                    let auto = ves_media::pick_encoder(&set, None)
                        .unwrap_or_else(|| "なし".to_string());
                    ui.label(format!(
                        "利用可能なH.264エンコーダ: {}",
                        if list.is_empty() {
                            "なし".to_string()
                        } else {
                            list.join(", ")
                        }
                    ));
                    ui.label(format!("自動選択: {auto}（QSV → NVENC → libx264、GPU失敗時はCPUへ自動再試行）"));
                    ui.horizontal(|ui| {
                        ui.label("エンコーダ:");
                        let current = self
                            .deliver_encoder
                            .clone()
                            .unwrap_or_else(|| "自動".to_string());
                        egui::ComboBox::from_id_salt("deliver_encoder")
                            .selected_text(current)
                            .show_ui(ui, |ui| {
                                if ui.selectable_label(self.deliver_encoder.is_none(), "自動").clicked() {
                                    self.deliver_encoder = None;
                                }
                                for enc in list {
                                    if ui
                                        .selectable_label(
                                            self.deliver_encoder.as_deref() == Some(enc.as_str()),
                                            enc,
                                        )
                                        .clicked()
                                    {
                                        self.deliver_encoder = Some(enc.clone());
                                    }
                                }
                            });
                    });
                }
                Some(Err(e)) => {
                    ui.colored_label(egui::Color32::from_rgb(220, 80, 80), e);
                }
                None => {
                    ui.label("エンコーダを確認中…");
                }
            }
            ui.label(format!(
                "音声ビットレート: {}kbps（プリセット）",
                self.deliver_preset.audio_kbps()
            ));
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("出力先:");
                match &self.deliver_out {
                    Some(p) => ui.label(p.display().to_string()),
                    None => ui.label("（未選択）"),
                };
                if ui.button("選択…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .set_title("MP4の出力先")
                        .add_filter("MP4", &["mp4"])
                        .set_file_name(format!("{}.mp4", self.editor.project.name))
                        .save_file()
                    {
                        self.deliver_out = Some(p);
                    }
                }
            });
            ui.horizontal(|ui| {
                let exporting = self.export.is_some();
                if ui
                    .add_enabled(!exporting, egui::Button::new("書き出し開始"))
                    .clicked()
                {
                    // Make sure the preset resolution is in effect.
                    let preset = self.deliver_preset;
                    self.apply_deliver_preset(preset);
                    let out = match self.deliver_out.clone() {
                        Some(p) => Some(p),
                        None => rfd::FileDialog::new()
                            .set_title("MP4を書き出す")
                            .add_filter("MP4", &["mp4"])
                            .set_file_name(format!("{}.mp4", self.editor.project.name))
                            .save_file(),
                    };
                    if let Some(out) = out {
                        self.deliver_out = Some(out.clone());
                        let options = ves_media::ExportOptions {
                            encoder: self.deliver_encoder.clone(),
                            audio_bitrate_kbps: self.deliver_preset.audio_kbps(),
                            cancel: Some(Arc::new(AtomicBool::new(false))),
                        };
                        self.start_export_with(out, options);
                    }
                }
                if exporting && ui.button("キャンセル").clicked() {
                    self.cancel_export();
                }
            });
            if let Some(running) = &self.export {
                ui.add(
                    egui::ProgressBar::new(running.progress as f32)
                        .desired_width(420.0)
                        .text(format!("書き出し中 {:.0}%", running.progress * 100.0)),
                );
            }
            ui.separator();
            ui.heading("プロジェクト設定");
            ui.label("解像度・fpsを変更できます。キャンバスのみ変わり、クリップの絶対位置（ピクセル）は維持されます。");
            self.project_settings_controls(ui);
        });
    }

    fn project_settings_controls(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("解像度プリセット:");
            for (i, (w, h)) in RESOLUTION_PRESETS.iter().enumerate() {
                let label = format!("{w}x{h}");
                if ui
                    .selectable_label(
                        self.editor.project.width == *w && self.editor.project.height == *h,
                        label,
                    )
                    .clicked()
                {
                    let fps = self.editor.project.fps;
                    let r = self.editor.set_project_settings(*w, *h, fps);
                    self.report(r, "解像度を変更しました");
                }
                let _ = i;
            }
        });
        ui.horizontal(|ui| {
            ui.label("fps:");
            for fps in FPS_PRESETS {
                if ui
                    .selectable_label((self.editor.project.fps - fps).abs() < 1e-9, format!("{fps:.0}"))
                    .clicked()
                {
                    let (w, h) = (self.editor.project.width, self.editor.project.height);
                    let r = self.editor.set_project_settings(w, h, fps);
                    self.report(r, "fpsを変更しました");
                }
            }
        });
    }

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let mut open = true;
        egui::Window::new("プロジェクト設定")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label("キャンバスのみ変わり、クリップの絶対位置（ピクセル）は維持されます。");
                egui::ComboBox::from_label("解像度プリセット")
                    .selected_text(format!("{}x{}", self.set_w, self.set_h))
                    .show_ui(ui, |ui| {
                        for (i, (w, h)) in RESOLUTION_PRESETS.iter().enumerate() {
                            if ui
                                .selectable_label(self.set_preset == i, format!("{w}x{h}"))
                                .clicked()
                            {
                                self.set_preset = i;
                                self.set_w = *w;
                                self.set_h = *h;
                            }
                        }
                    });
                ui.horizontal(|ui| {
                    ui.label("幅:");
                    ui.add(egui::DragValue::new(&mut self.set_w).range(16..=7680));
                    ui.label("高さ:");
                    ui.add(egui::DragValue::new(&mut self.set_h).range(16..=7680));
                });
                ui.horizontal(|ui| {
                    ui.label("fps:");
                    for fps in FPS_PRESETS {
                        ui.selectable_value(&mut self.set_fps, fps, format!("{fps:.0}"));
                    }
                    ui.add(egui::DragValue::new(&mut self.set_fps).speed(0.1).range(1.0..=120.0));
                });
                if ui.button("適用").clicked() {
                    let (w, h, fps) = (self.set_w, self.set_h, self.set_fps);
                    let r = self.editor.set_project_settings(w, h, fps);
                    self.report(r, "プロジェクト設定を変更しました");
                    self.show_settings = false;
                }
            });
        if !open {
            self.show_settings = false;
        }
    }

    fn new_project_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_new_project {
            return;
        }
        let mut open = true;
        egui::Window::new("新規プロジェクト")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("名前:");
                    ui.text_edit_singleline(&mut self.np_name);
                });
                egui::ComboBox::from_label("解像度")
                    .selected_text(PRESETS[self.np_preset].0)
                    .show_ui(ui, |ui| {
                        for (i, (label, _, _)) in PRESETS.iter().enumerate() {
                            ui.selectable_value(&mut self.np_preset, i, *label);
                        }
                    });
                ui.horizontal(|ui| {
                    ui.label("fps:");
                    for fps in [24.0, 30.0, 60.0] {
                        ui.selectable_value(&mut self.np_fps, fps, format!("{fps:.0}"));
                    }
                });
                if ui.button("作成").clicked() {
                    let (_, w, h) = PRESETS[self.np_preset];
                    self.stop_playback();
                    self.editor =
                        Editor::new(Project::new(self.np_name.clone(), w, h, self.np_fps));
                    self.project_path = None;
                    self.selected_clip = None;
                    self.selected_media = None;
                    self.selected_transition = None;
                    self.selected_cut = None;
                    self.selected_marker = None;
                    self.source_media = None;
                    self.playhead = 0.0;
                    self.tl_scroll = egui::Vec2::ZERO;
                    self.clear_media_caches();
                    self.show_new_project = false;
                    self.bump_rev();
                    self.set_status("新規プロジェクトを作成しました");
                }
            });
        if !open {
            self.show_new_project = false;
        }
    }

    // ---------- UI: timeline ----------

    fn snap_time(&self, t: f64, track: TrackId, ignore: ClipId) -> f64 {
        if !self.snap_enabled {
            return t.max(0.0);
        }
        let threshold = 8.0 / self.px_per_sec as f64;
        let mut candidates = vec![0.0, self.playhead];
        if let Some(track) = self.editor.project.track(track) {
            for clip in &track.clips {
                if clip.id != ignore {
                    candidates.push(clip.timeline_start);
                    candidates.push(clip.timeline_end());
                }
            }
        }
        for marker in &self.editor.project.markers {
            candidates.push(marker.t);
        }
        let mut best = t;
        let mut best_dist = threshold;
        for c in candidates {
            let d = (t - c).abs();
            if d < best_dist {
                best_dist = d;
                best = c;
            }
        }
        best.max(0.0)
    }

    fn small_toggle(
        ui: &mut egui::Ui,
        rect: egui::Rect,
        id: egui::Id,
        label: &str,
        on: bool,
        on_colour: egui::Color32,
    ) -> bool {
        let response = ui.interact(rect, id, egui::Sense::click());
        let painter = ui.painter_at(rect);
        painter.rect_filled(
            rect,
            2.0,
            if on {
                on_colour
            } else {
                egui::Color32::from_rgb(58, 58, 58)
            },
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(9.0),
            egui::Color32::WHITE,
        );
        response.clicked()
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        // Toolbar.
        ui.horizontal(|ui| {
            ui.label("タイムライン");
            ui.checkbox(&mut self.snap_enabled, "スナップ");
            ui.add(
                egui::Slider::new(&mut self.px_per_sec, 5.0..=400.0)
                    .logarithmic(true)
                    .text("ズーム"),
            );
            if ui.button("全体表示").clicked() {
                let duration = self.editor.project.duration().max(1.0);
                let width = (ui.available_width() - HEADER_WIDTH - TOOLBAR_WIDTH).max(200.0);
                self.px_per_sec = (width / duration as f32).clamp(5.0, 400.0);
                self.tl_scroll.x = 0.0;
            }
            if ui.button("分割 (S)").clicked() {
                self.split_selected_at_playhead();
            }
            if ui.button("全分割 (Ctrl+K)").clicked() {
                self.split_all_at_playhead();
            }
            if ui.button("削除").clicked() {
                self.delete_selected(false);
            }
            if ui.button("リップル削除").clicked() {
                self.delete_selected(true);
            }
            ui.separator();
            if ui.button("テロップ追加").clicked() {
                self.add_text_clip();
            }
            if ui.button("マーカー (M)").clicked() {
                self.add_marker_at_playhead();
            }
            ui.separator();
            if ui.button("+映像").clicked() {
                self.add_track(TrackKind::Video);
            }
            if ui.button("+音声").clicked() {
                self.add_track(TrackKind::Audio);
            }
            ui.separator();
            let tv = self
                .resolve_target_video()
                .and_then(|id| self.editor.project.track(id))
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "—".to_string());
            let ta = self
                .resolve_target_audio()
                .and_then(|id| self.editor.project.track(id))
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "—".to_string());
            ui.label(format!("対象: 映像 {tv} / 音声 {ta}（ヘッダクリックで変更）"));
        });

        let rows = self.display_tracks();
        let heights: Vec<f32> = rows.iter().map(|t| self.track_height(t.id)).collect();
        let total_rows_h: f32 = heights.iter().sum();
        let duration = self.editor.project.duration().max(10.0);
        let fps = self.editor.project.fps;

        let avail = ui.available_size();
        let (area, _) = ui.allocate_exact_size(
            egui::vec2(avail.x, avail.y.max(120.0)),
            egui::Sense::hover(),
        );
        let toolbar_rect = egui::Rect::from_min_size(area.min, egui::vec2(TOOLBAR_WIDTH, area.height()));
        let header_rect = egui::Rect::from_min_size(
            area.min + egui::vec2(TOOLBAR_WIDTH, 0.0),
            egui::vec2(HEADER_WIDTH, area.height()),
        );
        let canvas_rect = egui::Rect::from_min_max(
            area.min + egui::vec2(TOOLBAR_WIDTH + HEADER_WIDTH, 0.0),
            area.max,
        );
        let pps = self.px_per_sec;
        let content_w = duration as f32 * pps + 200.0;
        // Clamp scroll.
        let max_scroll_x = (content_w - canvas_rect.width()).max(0.0);
        let max_scroll_y = (total_rows_h - (canvas_rect.height() - RULER_HEIGHT)).max(0.0);
        self.tl_scroll.x = self.tl_scroll.x.clamp(0.0, max_scroll_x);
        self.tl_scroll.y = self.tl_scroll.y.clamp(0.0, max_scroll_y);
        // Playhead follow while playing.
        if self.playing {
            let px = self.playhead as f32 * pps - self.tl_scroll.x;
            if px > canvas_rect.width() - 40.0 || px < 0.0 {
                self.tl_scroll.x =
                    (self.playhead as f32 * pps - canvas_rect.width() * 0.25).clamp(0.0, max_scroll_x);
            }
        }
        // Mouse wheel over the canvas: scroll / Ctrl+wheel zoom.
        let canvas_hovered = ui
            .ctx()
            .input(|i| i.pointer.hover_pos())
            .map(|p| canvas_rect.contains(p))
            .unwrap_or(false);
        if canvas_hovered {
            let (delta, ctrl, hover) = ui.ctx().input(|i| {
                (
                    i.smooth_scroll_delta,
                    i.modifiers.ctrl,
                    i.pointer.hover_pos(),
                )
            });
            if ctrl && delta.y.abs() > 0.01 {
                if let Some(pos) = hover {
                    let t_at = ((pos.x - canvas_rect.left() + self.tl_scroll.x) / pps) as f64;
                    let factor = (delta.y * 0.002).exp();
                    let new_pps = (pps * factor).clamp(5.0, 400.0);
                    self.tl_scroll.x =
                        (t_at as f32 * new_pps - (pos.x - canvas_rect.left())).max(0.0);
                    self.px_per_sec = new_pps;
                }
            } else if delta.length() > 0.01 {
                self.tl_scroll.x = (self.tl_scroll.x - delta.x - delta.y).clamp(0.0, max_scroll_x);
            }
        }
        let pps = self.px_per_sec;
        let scroll = self.tl_scroll;
        let x_of = |t: f64| canvas_rect.left() + t as f32 * pps - scroll.x;
        let t_of = |x: f32| ((x - canvas_rect.left() + scroll.x) / pps) as f64;
        let row_y = |row: usize| -> f32 {
            canvas_rect.top()
                + RULER_HEIGHT
                + heights.iter().take(row).sum::<f32>()
                - scroll.y
        };

        // ----- tool palette -----
        {
            let painter = ui.painter_at(toolbar_rect);
            painter.rect_filled(toolbar_rect, 0.0, PANEL_BG);
            painter.line_segment(
                [toolbar_rect.right_top(), toolbar_rect.right_bottom()],
                egui::Stroke::new(1.0, BORDER),
            );
            let tools = [
                (Tool::Select, "V", "選択ツール (V)"),
                (Tool::Razor, "C", "レーザーツール (C): クリックで分割"),
                (Tool::Hand, "H", "ハンドツール (H): ドラッグでスクロール"),
                (Tool::Zoom, "Z", "ズームツール (Z): クリック拡大 / Alt+クリック縮小"),
            ];
            for (i, (tool, label, tip)) in tools.iter().enumerate() {
                let rect = egui::Rect::from_min_size(
                    toolbar_rect.min + egui::vec2(4.0, 6.0 + i as f32 * 36.0),
                    egui::vec2(32.0, 32.0),
                );
                let resp = ui
                    .interact(rect, egui::Id::new(("tool", i)), egui::Sense::click())
                    .on_hover_text(*tip);
                let painter = ui.painter_at(rect);
                painter.rect_filled(
                    rect,
                    3.0,
                    if self.tool == *tool {
                        ACCENT
                    } else {
                        egui::Color32::from_rgb(51, 51, 51)
                    },
                );
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::proportional(14.0),
                    egui::Color32::WHITE,
                );
                if resp.clicked() {
                    self.tool = *tool;
                }
            }
        }

        // ----- track headers -----
        {
            let header_view = egui::Rect::from_min_max(
                egui::pos2(header_rect.left(), header_rect.top() + RULER_HEIGHT),
                header_rect.max,
            );
            let painter = ui.painter_at(header_rect);
            painter.rect_filled(
                egui::Rect::from_min_size(header_rect.min, egui::vec2(HEADER_WIDTH, RULER_HEIGHT)),
                0.0,
                PANEL_BG,
            );
            let target_v = self.resolve_target_video();
            let target_a = self.resolve_target_audio();
            for (row, track) in rows.iter().enumerate() {
                let y = row_y(row);
                let h = heights[row];
                let rect = egui::Rect::from_min_size(
                    egui::pos2(header_rect.left(), y),
                    egui::vec2(HEADER_WIDTH, h),
                );
                if !rect.intersects(header_view) {
                    continue;
                }
                let is_target = Some(track.id) == target_v || Some(track.id) == target_a;
                let bg = if self.selected_track == Some(track.id) {
                    egui::Color32::from_rgb(58, 58, 58)
                } else {
                    HEADER_BG
                };
                painter.rect_filled(rect, 2.0, bg);
                painter.rect_stroke(rect, 2.0, egui::Stroke::new(1.0, BORDER));
                if is_target {
                    painter.rect_stroke(rect, 2.0, egui::Stroke::new(2.0, ACCENT));
                }
                let chip_color = match track.kind {
                    TrackKind::Video => CLIP_VIDEO,
                    TrackKind::Audio => CLIP_AUDIO,
                };
                painter.rect_filled(
                    egui::Rect::from_min_size(rect.min + egui::vec2(6.0, 5.0), egui::vec2(10.0, 10.0)),
                    2.0,
                    chip_color,
                );
                // Name click: select + set target track.
                let name_rect = egui::Rect::from_min_size(
                    rect.min + egui::vec2(20.0, 2.0),
                    egui::vec2(HEADER_WIDTH - 48.0, 18.0),
                );
                let name_resp = ui
                    .interact(
                        name_rect,
                        egui::Id::new(("track_name", track.id.0)),
                        egui::Sense::click(),
                    )
                    .on_hover_text("クリックで対象トラックに設定");
                painter.text(
                    rect.min + egui::vec2(22.0, 11.0),
                    egui::Align2::LEFT_CENTER,
                    &track.name,
                    egui::FontId::proportional(13.0),
                    TEXT,
                );
                if is_target {
                    painter.text(
                        rect.min + egui::vec2(HEADER_WIDTH - 44.0, 11.0),
                        egui::Align2::CENTER_CENTER,
                        "対象",
                        egui::FontId::proportional(9.0),
                        ACCENT,
                    );
                }
                if name_resp.clicked() {
                    self.selected_track = Some(track.id);
                    match track.kind {
                        TrackKind::Video => self.target_video = Some(track.id),
                        TrackKind::Audio => self.target_audio = Some(track.id),
                    }
                }
                // Delete track button (top right).
                let del_rect = egui::Rect::from_min_size(
                    rect.min + egui::vec2(HEADER_WIDTH - 22.0, 3.0),
                    egui::vec2(16.0, 16.0),
                );
                if Self::small_toggle(
                    ui,
                    del_rect,
                    egui::Id::new(("track_del", track.id.0)),
                    "×",
                    false,
                    ACCENT,
                ) {
                    self.remove_track(track.id);
                }
                // Toggle row.
                let btn_y = rect.top() + 24.0;
                let btn_w = 38.0;
                let mut x = rect.left() + 5.0;
                let mut mk = |ui: &mut egui::Ui, label: &str, on: bool, colour: egui::Color32| {
                    let r = egui::Rect::from_min_size(egui::pos2(x, btn_y), egui::vec2(btn_w, 16.0));
                    x += btn_w + 3.0;
                    Self::small_toggle(ui, r, egui::Id::new(("track_tgl", track.id.0, label)), label, on, colour)
                };
                if mk(ui, "ロック", track.locked, ACCENT) {
                    let r = self.editor.set_track_flags(
                        track.id,
                        !track.locked,
                        track.muted,
                        track.hidden,
                    );
                    self.report(r, "トラック設定を更新しました");
                }
                match track.kind {
                    TrackKind::Video => {
                        if mk(ui, "表示", !track.hidden, ACCENT) {
                            let r = self.editor.set_track_flags(
                                track.id,
                                track.locked,
                                track.muted,
                                !track.hidden,
                            );
                            self.report(r, "トラック設定を更新しました");
                        }
                        if mk(ui, "音声", !track.muted, ACCENT) {
                            let r = self.editor.set_track_flags(
                                track.id,
                                track.locked,
                                !track.muted,
                                track.hidden,
                            );
                            self.report(r, "トラック設定を更新しました");
                        }
                    }
                    TrackKind::Audio => {
                        if mk(ui, "ミュート", track.muted, egui::Color32::from_rgb(200, 80, 60)) {
                            let r = self.editor.set_track_audio(
                                track.id,
                                track.volume,
                                track.pan,
                                !track.muted,
                                track.solo,
                            );
                            self.report(r, "トラック設定を更新しました");
                        }
                    }
                }
                if mk(ui, "ソロ", track.solo, egui::Color32::from_rgb(220, 180, 40)) {
                    let r = self.editor.set_track_audio(
                        track.id,
                        track.volume,
                        track.pan,
                        track.muted,
                        !track.solo,
                    );
                    self.report(r, "トラック設定を更新しました");
                }
                // Height resize handle (bottom edge).
                let resize_rect = egui::Rect::from_min_size(
                    egui::pos2(rect.left(), rect.bottom() - 5.0),
                    egui::vec2(HEADER_WIDTH, 5.0),
                );
                let resize_resp = ui.interact(
                    resize_rect,
                    egui::Id::new(("track_resize", track.id.0)),
                    egui::Sense::drag(),
                );
                if resize_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
                }
                if resize_resp.drag_started() {
                    if let Some(pos) = resize_resp.interact_pointer_pos() {
                        self.header_resize = Some((track.id, pos.y, h));
                    }
                }
                if resize_resp.dragged() {
                    if let (Some(pos), Some((tid, start_y, start_h))) =
                        (resize_resp.interact_pointer_pos(), self.header_resize)
                    {
                        if tid == track.id {
                            let new_h = (start_h + (pos.y - start_y)).clamp(32.0, 160.0);
                            self.track_heights.insert(track.id, new_h);
                        }
                    }
                }
                if resize_resp.drag_stopped() {
                    self.header_resize = None;
                }
            }
        }

        // ----- canvas -----
        let canvas_painter = ui.painter_at(canvas_rect);
        canvas_painter.rect_filled(canvas_rect, 0.0, BG);
        // Background interaction for hand/zoom tools (registered first
        // so clips win when they are interactive).
        let canvas_resp = ui.interact(
            canvas_rect,
            egui::Id::new("timeline_canvas"),
            egui::Sense::click_and_drag(),
        );
        match self.tool {
            Tool::Hand => {
                if canvas_resp.drag_started() {
                    if let Some(pos) = canvas_resp.interact_pointer_pos() {
                        self.hand_drag = Some((pos, self.tl_scroll));
                    }
                }
                if canvas_resp.dragged() {
                    if let (Some(pos), Some((start, start_scroll))) =
                        (canvas_resp.interact_pointer_pos(), self.hand_drag)
                    {
                        self.tl_scroll = start_scroll - (pos - start);
                    }
                }
                if canvas_resp.drag_stopped() {
                    self.hand_drag = None;
                }
                if canvas_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                }
            }
            Tool::Zoom => {
                if canvas_resp.clicked() {
                    if let Some(pos) = canvas_resp.interact_pointer_pos() {
                        let alt = ui.ctx().input(|i| i.modifiers.alt);
                        let t_at = t_of(pos.x);
                        let factor = if alt { 1.0 / 1.5 } else { 1.5 };
                        let new_pps = (pps * factor).clamp(5.0, 400.0);
                        self.tl_scroll.x =
                            (t_at as f32 * new_pps - (pos.x - canvas_rect.left())).max(0.0);
                        self.px_per_sec = new_pps;
                    }
                }
                if canvas_resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ZoomIn);
                }
            }
            _ => {}
        }

        // Ruler.
        let ruler_rect = egui::Rect::from_min_size(
            canvas_rect.min,
            egui::vec2(canvas_rect.width(), RULER_HEIGHT),
        );
        canvas_painter.rect_filled(ruler_rect, 0.0, PANEL_BG);
        let step = [0.1f64, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 300.0]
            .into_iter()
            .find(|s| *s as f32 * pps >= 90.0)
            .unwrap_or(300.0);
        let minor = step / 5.0;
        let tick_count = (duration / minor).ceil() as u64;
        for i in 0..=tick_count {
            let tick = i as f64 * minor;
            let x = x_of(tick);
            if x < canvas_rect.left() - 2.0 || x > canvas_rect.right() + 2.0 {
                continue;
            }
            if i % 5 == 0 {
                let major = (i / 5) as f64 * step;
                canvas_painter.line_segment(
                    [
                        egui::pos2(x, canvas_rect.top() + RULER_HEIGHT - 8.0),
                        egui::pos2(x, canvas_rect.top() + RULER_HEIGHT),
                    ],
                    egui::Stroke::new(1.0, TEXT_DIM),
                );
                canvas_painter.text(
                    egui::pos2(x + 3.0, canvas_rect.top() + 3.0),
                    egui::Align2::LEFT_TOP,
                    fmt_timecode(major, fps),
                    egui::FontId::monospace(10.0),
                    TEXT_DIM,
                );
            } else {
                canvas_painter.line_segment(
                    [
                        egui::pos2(x, canvas_rect.top() + RULER_HEIGHT - 4.0),
                        egui::pos2(x, canvas_rect.top() + RULER_HEIGHT),
                    ],
                    egui::Stroke::new(1.0, BORDER),
                );
            }
        }
        let ruler_response = ui.interact(
            ruler_rect,
            egui::Id::new("ruler"),
            egui::Sense::click_and_drag(),
        );
        if ruler_response.drag_started() {
            self.scrubbing = true;
            if self.playing {
                self.audio_stream = None;
                self.audio = None;
                self.engine = None;
            }
        }
        if ruler_response.clicked() || ruler_response.dragged() {
            if let Some(pos) = ruler_response.interact_pointer_pos() {
                self.playhead = t_of(pos.x).clamp(0.0, duration);
            }
        }
        if ruler_response.drag_stopped() {
            self.scrubbing = false;
            if self.playing {
                self.start_playback();
            }
        }
        if ruler_response.clicked() && self.playing && !self.scrubbing {
            self.start_playback();
        }
        // Markers on the ruler (registered after the ruler so they
        // win hit-testing).
        let markers = self.editor.project.markers.clone();
        for (idx, marker) in markers.iter().enumerate() {
            let x = x_of(marker.t);
            if x < canvas_rect.left() - 10.0 || x > canvas_rect.right() + 10.0 {
                continue;
            }
            let colour = rgba_to_color(marker.color);
            let diamond = vec![
                egui::pos2(x, canvas_rect.top() + 2.0),
                egui::pos2(x + 6.0, canvas_rect.top() + 9.0),
                egui::pos2(x, canvas_rect.top() + 16.0),
                egui::pos2(x - 6.0, canvas_rect.top() + 9.0),
            ];
            let selected = self.selected_marker == Some(idx);
            canvas_painter.add(egui::Shape::convex_polygon(
                diamond,
                colour,
                egui::Stroke::new(if selected { 2.0 } else { 1.0 }, egui::Color32::WHITE),
            ));
            canvas_painter.line_segment(
                [
                    egui::pos2(x, canvas_rect.top() + 16.0),
                    egui::pos2(x, canvas_rect.top() + RULER_HEIGHT),
                ],
                egui::Stroke::new(1.0, colour),
            );
            let hit = egui::Rect::from_min_size(
                egui::pos2(x - 7.0, canvas_rect.top()),
                egui::vec2(14.0, RULER_HEIGHT),
            );
            let resp = ui
                .interact(hit, egui::Id::new(("marker", idx)), egui::Sense::click())
                .on_hover_text(format!("{}（右クリックで削除）", marker.name));
            if resp.clicked() {
                self.selected_marker = Some(idx);
                self.marker_buf_for = None;
                self.seek_to(marker.t);
            }
            if resp.secondary_clicked() {
                let r = self.editor.remove_marker(idx);
                if self.report(r, "マーカーを削除しました").is_some() {
                    self.selected_marker = None;
                    self.marker_buf_for = None;
                }
            }
        }

        // Track rows and clips.
        let rows_view = egui::Rect::from_min_max(
            egui::pos2(canvas_rect.left(), canvas_rect.top() + RULER_HEIGHT),
            canvas_rect.max,
        );
        let row_painter = canvas_painter.with_clip_rect(rows_view);
        let mut finished_drag: Option<DragState> = None;
        let mut finished_trim: Option<TrimDrag> = None;
        for (row, track) in rows.iter().enumerate() {
            let y = row_y(row);
            let h = heights[row];
            let row_rect = egui::Rect::from_min_size(
                egui::pos2(canvas_rect.left(), y),
                egui::vec2(canvas_rect.width(), h),
            );
            if !row_rect.intersects(rows_view) {
                continue;
            }
            row_painter.rect_filled(
                row_rect,
                0.0,
                if row % 2 == 0 { ROW_BG_A } else { ROW_BG_B },
            );
            row_painter.line_segment(
                [row_rect.left_bottom(), row_rect.right_bottom()],
                egui::Stroke::new(1.0, BORDER),
            );

            for clip in &track.clips {
                let dragging_this = self.drag.map(|d| d.clip == clip.id).unwrap_or(false);
                let trimming_this =
                    self.trim_drag.map(|d| d.clip == clip.id).unwrap_or(false);
                let (draw_start, draw_duration) = if dragging_this {
                    (self.drag.unwrap().current_start, clip.duration)
                } else if trimming_this {
                    let td = self.trim_drag.unwrap();
                    match td.edge {
                        TrimEdge::Head => (td.current, td.orig_end - td.current),
                        TrimEdge::Tail => (td.orig_start, td.current - td.orig_start),
                    }
                } else {
                    (clip.timeline_start, clip.duration)
                };
                let draw_row = if dragging_this {
                    rows.iter()
                        .position(|t| t.id == self.drag.unwrap().current_track)
                        .unwrap_or(row)
                } else {
                    row
                };
                let draw_y = row_y(draw_row);
                let draw_h = heights[draw_row];
                let rect = egui::Rect::from_min_size(
                    egui::pos2(x_of(draw_start), draw_y + 3.0),
                    egui::vec2((draw_duration as f32 * pps).max(4.0), draw_h - 6.0),
                );
                if rect.right() < canvas_rect.left() || rect.left() > canvas_rect.right() {
                    continue;
                }
                let selected = self.selected_clip == Some((track.id, clip.id));
                let color = if clip.is_text() {
                    CLIP_TEXT
                } else {
                    match track.kind {
                        TrackKind::Video => CLIP_VIDEO,
                        TrackKind::Audio => CLIP_AUDIO,
                    }
                };
                let color = if dragging_this || trimming_this {
                    color.gamma_multiply(1.3)
                } else {
                    color
                };
                row_painter.rect_filled(rect, 3.0, color);
                row_painter.rect_stroke(
                    rect,
                    3.0,
                    egui::Stroke::new(
                        if selected { 2.0 } else { 1.0 },
                        if selected {
                            egui::Color32::WHITE
                        } else {
                            BORDER
                        },
                    ),
                );
                let clip_painter = row_painter.with_clip_rect(rect);

                // Video thumbnail strip.
                if track.kind == TrackKind::Video && !clip.is_text() && rect.width() > 24.0 {
                    if let Some(media_id) = clip.media_id() {
                        if let Some(strip) = self.strips.get(&media_id) {
                            if !strip.is_empty() {
                                let media_dur = self
                                    .editor
                                    .project
                                    .media(media_id)
                                    .map(|m| m.duration)
                                    .unwrap_or(0.0);
                                let thumb_h = rect.height() - 4.0;
                                let thumb_w = (thumb_h * 16.0 / 9.0).max(20.0);
                                let mut tx = rect.left() + 2.0;
                                while tx < rect.right() - 4.0 {
                                    let frac =
                                        ((tx - rect.left()) / rect.width()) as f64;
                                    let src_t = clip.source_in
                                        + frac * draw_duration * clip.speed;
                                    let idx = if media_dur > 0.0 {
                                        ((src_t / media_dur) * strip.len() as f64) as usize
                                    } else {
                                        0
                                    }
                                    .min(strip.len() - 1);
                                    let trect = egui::Rect::from_min_size(
                                        egui::pos2(tx, rect.top() + 2.0),
                                        egui::vec2(thumb_w.min(rect.right() - tx - 2.0), thumb_h),
                                    );
                                    clip_painter.image(
                                        strip[idx].id(),
                                        trect,
                                        egui::Rect::from_min_max(
                                            egui::pos2(0.0, 0.0),
                                            egui::pos2(1.0, 1.0),
                                        ),
                                        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 190),
                                    );
                                    tx += thumb_w + 1.0;
                                }
                            }
                        } else if let Some(tex) = self.thumbnails.get(&media_id) {
                            if rect.width() > 70.0 {
                                let thumb_w = ((rect.height() - 4.0) * 16.0 / 9.0).min(64.0);
                                let trect = egui::Rect::from_min_size(
                                    rect.min + egui::vec2(2.0, 2.0),
                                    egui::vec2(thumb_w, rect.height() - 4.0),
                                );
                                clip_painter.image(
                                    tex.id(),
                                    trect,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    egui::Color32::WHITE,
                                );
                            }
                        }
                    }
                }

                // Waveform inside audio clips.
                if track.kind == TrackKind::Audio {
                    if let (Some(peaks), Some(media)) = (
                        clip.media_id().and_then(|id| self.waveforms.get(&id)),
                        clip.media_id()
                            .and_then(|id| self.editor.project.media(id)),
                    ) {
                        if media.duration > 0.0 && rect.width() > 8.0 && !peaks.is_empty() {
                            let wave_rect = rect.shrink(2.0);
                            let mid_y = wave_rect.center().y;
                            let half_h = wave_rect.height() * 0.42;
                            let steps = (wave_rect.width() / 2.0) as usize;
                            for i in 0..steps {
                                let frac = i as f64 / steps.max(1) as f64;
                                let src_t = clip.source_in + frac * draw_duration * clip.speed;
                                let bucket =
                                    ((src_t / media.duration) * peaks.len() as f64) as usize;
                                let amp = peaks
                                    .get(bucket.min(peaks.len() - 1))
                                    .copied()
                                    .unwrap_or(0.0);
                                let x = wave_rect.left() + i as f32 * 2.0;
                                let hh = (amp * half_h).max(0.5);
                                clip_painter.line_segment(
                                    [
                                        egui::pos2(x, mid_y - hh),
                                        egui::pos2(x, mid_y + hh),
                                    ],
                                    egui::Stroke::new(
                                        1.0,
                                        egui::Color32::from_rgba_unmultiplied(220, 245, 225, 200),
                                    ),
                                );
                            }
                        }
                    }
                }

                // Fade triangles at the top corners.
                if clip.audio_fade_in > ves_core::EPS {
                    let fw = (clip.audio_fade_in as f32 * pps).min(rect.width());
                    let tri = vec![
                        rect.left_top(),
                        egui::pos2(rect.left() + fw, rect.top()),
                        egui::pos2(rect.left(), rect.top() + 12.0),
                    ];
                    clip_painter.add(egui::Shape::convex_polygon(
                        tri,
                        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 50),
                        egui::Stroke::new(1.0, egui::Color32::WHITE),
                    ));
                }
                if clip.audio_fade_out > ves_core::EPS {
                    let fw = (clip.audio_fade_out as f32 * pps).min(rect.width());
                    let tri = vec![
                        rect.right_top(),
                        egui::pos2(rect.right() - fw, rect.top()),
                        egui::pos2(rect.right(), rect.top() + 12.0),
                    ];
                    clip_painter.add(egui::Shape::convex_polygon(
                        tri,
                        egui::Color32::from_rgba_unmultiplied(255, 255, 255, 50),
                        egui::Stroke::new(1.0, egui::Color32::WHITE),
                    ));
                }

                // Name / telop head.
                let media_name = if let Some(props) = clip.text_props() {
                    let head: String = props
                        .text
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(24)
                        .collect();
                    format!("T {head}")
                } else {
                    clip.media_id()
                        .and_then(|id| self.editor.project.media(id))
                        .map(|m| m.display_name().to_string())
                        .unwrap_or_default()
                };
                clip_painter.text(
                    egui::pos2(rect.left() + 4.0, rect.top() + 3.0),
                    egui::Align2::LEFT_TOP,
                    media_name,
                    egui::FontId::proportional(11.0),
                    egui::Color32::WHITE,
                );
                // Speed badge.
                if (clip.speed - 1.0).abs() > 1e-9 {
                    let label = format!("×{:.2}", clip.speed);
                    let badge = egui::Rect::from_min_size(
                        egui::pos2(rect.right() - 40.0, rect.top() + 3.0),
                        egui::vec2(37.0, 14.0),
                    );
                    clip_painter.rect_filled(
                        badge,
                        2.0,
                        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 160),
                    );
                    clip_painter.text(
                        badge.center(),
                        egui::Align2::CENTER_CENTER,
                        label,
                        egui::FontId::proportional(10.0),
                        egui::Color32::WHITE,
                    );
                }
                // Keyframe indicator.
                if !clip.keyframes.is_empty() {
                    let c = egui::pos2(rect.left() + 8.0, rect.bottom() - 8.0);
                    let diamond = vec![
                        c + egui::vec2(0.0, -4.0),
                        c + egui::vec2(4.0, 0.0),
                        c + egui::vec2(0.0, 4.0),
                        c + egui::vec2(-4.0, 0.0),
                    ];
                    clip_painter.add(egui::Shape::convex_polygon(
                        diamond,
                        egui::Color32::WHITE,
                        egui::Stroke::new(0.5, ACCENT),
                    ));
                }

                // Interaction depends on the tool.
                if self.tool == Tool::Razor {
                    let response = ui.interact(
                        rect,
                        egui::Id::new(("clip_razor", clip.id.0)),
                        egui::Sense::click(),
                    );
                    if response.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                    }
                    if response.clicked() {
                        if let Some(pos) = response.interact_pointer_pos() {
                            let at = t_of(pos.x);
                            self.selected_clip = Some((track.id, clip.id));
                            self.selected_track = Some(track.id);
                            let r = self.editor.split_clip(track.id, clip.id, at);
                            self.report(r, "レーザーで分割しました");
                        }
                    }
                    continue;
                }
                if self.tool != Tool::Select {
                    continue;
                }
                let response = ui.interact(
                    rect,
                    egui::Id::new(("clip", clip.id.0)),
                    egui::Sense::click_and_drag(),
                );
                if response.hovered() && rect.width() > TRIM_EDGE_PX * 3.0 {
                    if let Some(pos) = response.hover_pos() {
                        if pos.x - rect.left() <= TRIM_EDGE_PX
                            || rect.right() - pos.x <= TRIM_EDGE_PX
                        {
                            ui.ctx()
                                .set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        }
                    }
                }
                if response.clicked() {
                    self.selected_clip = Some((track.id, clip.id));
                    self.selected_track = Some(track.id);
                    self.prop_for = None;
                    self.text_buf_for = None;
                    // Near an edge with an adjacent clip: select the cut.
                    let mut cut_selected = false;
                    if let Some(pos) = response.interact_pointer_pos() {
                        for edge_t in [clip.timeline_start, clip.timeline_end()] {
                            if (pos.x - x_of(edge_t)).abs() <= 6.0 {
                                let has_pair = self
                                    .editor
                                    .project
                                    .track(track.id)
                                    .map(|t| t.adjacent_pair_at(edge_t).is_some())
                                    .unwrap_or(false);
                                if has_pair {
                                    self.selected_cut = Some((track.id, edge_t));
                                    self.selected_transition = self
                                        .editor
                                        .project
                                        .transitions
                                        .iter()
                                        .find(|t| {
                                            t.track_id == track.id
                                                && (t.cut_time - edge_t).abs() <= ves_core::EPS
                                        })
                                        .map(|t| t.id);
                                    cut_selected = true;
                                }
                            }
                        }
                    }
                    if !cut_selected {
                        self.selected_cut = None;
                        self.selected_transition = None;
                    }
                }
                if response.drag_started() {
                    if let Some(pos) = response.interact_pointer_pos() {
                        self.selected_clip = Some((track.id, clip.id));
                        self.selected_track = Some(track.id);
                        self.prop_for = None;
                        self.text_buf_for = None;
                        let on_head = pos.x - rect.left() <= TRIM_EDGE_PX;
                        let on_tail = rect.right() - pos.x <= TRIM_EDGE_PX;
                        if (on_head || on_tail) && rect.width() > TRIM_EDGE_PX * 3.0 {
                            let media = clip
                                .media_id()
                                .and_then(|id| self.editor.project.media(id));
                            let (min, max) = if on_head {
                                let prev_end = track
                                    .clips
                                    .iter()
                                    .filter(|c| c.id != clip.id)
                                    .map(|c| c.timeline_end())
                                    .filter(|e| *e <= clip.timeline_start + 1e-6)
                                    .fold(0.0, f64::max);
                                (
                                    prev_end.max(clip.timeline_start - clip.source_in / clip.speed),
                                    clip.timeline_end() - MIN_CLIP_DURATION,
                                )
                            } else {
                                let next_start = track
                                    .clips
                                    .iter()
                                    .filter(|c| c.id != clip.id)
                                    .map(|c| c.timeline_start)
                                    .filter(|s| *s >= clip.timeline_end() - 1e-6)
                                    .fold(f64::INFINITY, f64::min);
                                let media_limit = match media {
                                    Some(m) if m.kind != MediaKind::Image => {
                                        clip.timeline_start
                                            + (m.duration - clip.source_in) / clip.speed
                                    }
                                    _ => f64::INFINITY,
                                };
                                (
                                    clip.timeline_start + MIN_CLIP_DURATION,
                                    next_start.min(media_limit),
                                )
                            };
                            self.trim_drag = Some(TrimDrag {
                                track: track.id,
                                clip: clip.id,
                                edge: if on_head {
                                    TrimEdge::Head
                                } else {
                                    TrimEdge::Tail
                                },
                                orig_start: clip.timeline_start,
                                orig_end: clip.timeline_end(),
                                current: if on_head {
                                    clip.timeline_start
                                } else {
                                    clip.timeline_end()
                                },
                                min,
                                max,
                            });
                        } else {
                            self.drag = Some(DragState {
                                track: track.id,
                                clip: clip.id,
                                orig_start: clip.timeline_start,
                                pointer_start_x: pos.x,
                                current_start: clip.timeline_start,
                                current_track: track.id,
                            });
                        }
                    }
                }
                if response.dragged() {
                    if let Some(pos) = response.interact_pointer_pos() {
                        if let Some(td) = self.trim_drag {
                            if td.clip == clip.id {
                                let raw = t_of(pos.x);
                                let snapped = self.snap_time(raw, track.id, clip.id);
                                let clamped = snapped.clamp(td.min, td.max);
                                if let Some(d) = self.trim_drag.as_mut() {
                                    d.current = clamped;
                                }
                            }
                        } else if let Some(drag) = self.drag {
                            if drag.clip == clip.id {
                                let delta =
                                    (pos.x - drag.pointer_start_x) as f64 / pps as f64;
                                let raw = (drag.orig_start + delta).max(0.0);
                                // Row under the pointer (variable heights).
                                let mut acc = canvas_rect.top() + RULER_HEIGHT - scroll.y;
                                let mut row_under = row;
                                for (ri, hh) in heights.iter().enumerate() {
                                    if pos.y >= acc && pos.y < acc + hh {
                                        row_under = ri;
                                        break;
                                    }
                                    acc += hh;
                                }
                                let candidate = &rows[row_under];
                                let new_track = if candidate.kind == track.kind {
                                    candidate.id
                                } else {
                                    drag.current_track
                                };
                                let new_start = self.snap_time(raw, new_track, clip.id);
                                if let Some(d) = self.drag.as_mut() {
                                    d.current_track = new_track;
                                    d.current_start = new_start;
                                }
                            }
                        }
                    }
                }
                if response.drag_stopped() {
                    if let Some(td) = self.trim_drag.take() {
                        if td.clip == clip.id {
                            finished_trim = Some(td);
                        }
                    }
                    if let Some(drag) = self.drag.take() {
                        if drag.clip == clip.id {
                            finished_drag = Some(drag);
                        }
                    }
                }
            }

            // Transition bands on this track.
            let transitions: Vec<Transition> = self
                .editor
                .project
                .transitions_on_track(track.id)
                .into_iter()
                .cloned()
                .collect();
            for tr in &transitions {
                let (ws, we) = tr.window();
                let band = egui::Rect::from_min_size(
                    egui::pos2(x_of(ws), y + h / 2.0 - 9.0),
                    egui::vec2(((we - ws) as f32 * pps).max(6.0), 18.0),
                );
                if band.right() < canvas_rect.left() || band.left() > canvas_rect.right() {
                    continue;
                }
                let selected = self.selected_transition == Some(tr.id);
                row_painter.rect_filled(band, 2.0, TRANSITION_FILL);
                // Diagonal stripes.
                let stripe_painter = row_painter.with_clip_rect(band);
                let mut sx = band.left() - band.height();
                while sx < band.right() {
                    stripe_painter.line_segment(
                        [
                            egui::pos2(sx, band.bottom()),
                            egui::pos2(sx + band.height(), band.top()),
                        ],
                        egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 200, 80, 120)),
                    );
                    sx += 8.0;
                }
                row_painter.rect_stroke(
                    band,
                    2.0,
                    egui::Stroke::new(
                        if selected { 2.0 } else { 1.0 },
                        if selected {
                            egui::Color32::WHITE
                        } else {
                            egui::Color32::from_rgb(255, 190, 60)
                        },
                    ),
                );
                if self.tool == Tool::Select {
                    let resp = ui.interact(
                        band,
                        egui::Id::new(("transition", tr.id.0)),
                        egui::Sense::click_and_drag(),
                    );
                    if resp.clicked() {
                        self.selected_transition = Some(tr.id);
                        self.selected_cut = Some((track.id, tr.cut_time));
                    }
                    if resp.drag_started() {
                        if let Some(pos) = resp.interact_pointer_pos() {
                            let max_dur = track
                                .adjacent_pair_at(tr.cut_time)
                                .map(|(l, r)| 2.0 * l.duration.min(r.duration))
                                .unwrap_or(tr.duration);
                            self.selected_transition = Some(tr.id);
                            self.selected_cut = Some((track.id, tr.cut_time));
                            self.trans_drag = Some(TransDrag {
                                id: tr.id,
                                start_x: pos.x,
                                orig: tr.clone(),
                                max_duration: max_dur,
                            });
                        }
                    }
                    if resp.dragged() {
                        if let (Some(pos), Some(drag)) =
                            (resp.interact_pointer_pos(), self.trans_drag.as_ref())
                        {
                            if drag.id == tr.id {
                                let new_dur = (drag.orig.duration
                                    + (pos.x - drag.start_x) as f64 * 2.0 / pps as f64)
                                    .clamp(0.1, drag.max_duration.max(0.1));
                                if let Some(t) = self
                                    .editor
                                    .project
                                    .transitions
                                    .iter_mut()
                                    .find(|t| t.id == tr.id)
                                {
                                    t.duration = new_dur;
                                }
                                self.bump_rev();
                            }
                        }
                    }
                    if resp.drag_stopped() {
                        if let Some(drag) = self.trans_drag.take() {
                            if drag.id == tr.id {
                                let final_dur = self
                                    .editor
                                    .project
                                    .transition(tr.id)
                                    .map(|t| t.duration)
                                    .unwrap_or(drag.orig.duration);
                                if let Some(t) = self
                                    .editor
                                    .project
                                    .transitions
                                    .iter_mut()
                                    .find(|t| t.id == tr.id)
                                {
                                    t.duration = drag.orig.duration;
                                }
                                if (final_dur - drag.orig.duration).abs() > 1e-9 {
                                    let r = self
                                        .editor
                                        .set_transition(tr.id, final_dur, drag.orig.kind);
                                    self.report(r, "トランジションの長さを変更しました");
                                }
                            }
                        }
                    }
                }
            }

            // Selected cut indicator.
            if let Some((cut_track, cut)) = self.selected_cut {
                if cut_track == track.id {
                    let x = x_of(cut);
                    row_painter.line_segment(
                        [egui::pos2(x, y + 2.0), egui::pos2(x, y + h - 2.0)],
                        egui::Stroke::new(2.0, egui::Color32::from_rgb(255, 190, 60)),
                    );
                }
            }
        }

        // Playhead (red line + handle).
        let px = x_of(self.playhead);
        if px >= canvas_rect.left() && px <= canvas_rect.right() {
            canvas_painter.line_segment(
                [
                    egui::pos2(px, canvas_rect.top()),
                    egui::pos2(px, canvas_rect.bottom()),
                ],
                egui::Stroke::new(1.5, PLAYHEAD),
            );
            let handle = vec![
                egui::pos2(px - 6.0, canvas_rect.top()),
                egui::pos2(px + 6.0, canvas_rect.top()),
                egui::pos2(px, canvas_rect.top() + 11.0),
            ];
            canvas_painter.add(egui::Shape::convex_polygon(
                handle,
                PLAYHEAD,
                egui::Stroke::new(1.0, PLAYHEAD),
            ));
        }

        if let Some(td) = finished_trim {
            let result = match td.edge {
                TrimEdge::Head => {
                    if (td.current - td.orig_start).abs() > 1e-9 {
                        self.editor.trim_head(td.track, td.clip, td.current)
                    } else {
                        Ok(())
                    }
                }
                TrimEdge::Tail => {
                    if (td.current - td.orig_end).abs() > 1e-9 {
                        self.editor.trim_tail(td.track, td.clip, td.current)
                    } else {
                        Ok(())
                    }
                }
            };
            self.report(result, "トリムしました");
            self.prop_for = None;
        }
        if let Some(drag) = finished_drag {
            if (drag.current_start - drag.orig_start).abs() > 1e-9
                || drag.current_track != drag.track
            {
                let result = self.editor.move_clip_to_track(
                    drag.track,
                    drag.current_track,
                    drag.clip,
                    drag.current_start,
                );
                if self.report(result, "クリップを移動しました").is_some() {
                    self.selected_clip = Some((drag.current_track, drag.clip));
                    self.prop_for = None;
                }
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_loaders(ctx);
        self.update_playback_clock(ctx);
        self.update_source_clock(ctx);
        self.poll_engine_frame(ctx);
        self.update_still(ctx);
        self.update_meter();
        if self.playing || self.reverse_playing || self.source_playing {
            ctx.request_repaint();
        }
        // Idle commit for live edits (colour pickers, text): commit
        // after 700ms without changes and with no pointer held down.
        if let Some(snap) = &self.snapshot {
            let pointer_down = ctx.input(|i| i.pointer.any_down());
            if !pointer_down
                && snap.last_change.elapsed() > Duration::from_millis(700)
                && self.monitor_drag.is_none()
                && self.kf_drag.is_none()
            {
                self.commit_snapshot();
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }

        // Autosave.
        if let Some(path) = self.project_path.clone() {
            if core_io::should_autosave(
                self.editor.dirty,
                self.last_autosave.elapsed(),
                AUTOSAVE_INTERVAL,
            ) {
                match core_io::save_autosave(&self.editor.project, &path) {
                    Ok(_) => self.last_autosave = Instant::now(),
                    Err(e) => self.set_status(e.to_string()),
                }
            }
        }

        self.poll_export();
        if self.export.is_some() {
            ctx.request_repaint();
        }
        // Background loaders (thumbnails / waveforms / strips) deliver
        // results asynchronously; keep repainting while any are in
        // flight so their messages get polled even when the UI would
        // otherwise go idle.
        if !self.thumb_pending.is_empty()
            || !self.wave_pending.is_empty()
            || !self.strip_pending.is_empty()
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        self.handle_keys(ctx);

        self.menu_bar(ctx);
        self.page_bar(ctx);
        self.status_bar(ctx);
        match self.page {
            Page::Media => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    self.media_page(ui);
                });
            }
            Page::Deliver => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    self.deliver_page(ui);
                });
            }
            Page::Edit => {
                egui::TopBottomPanel::bottom("timeline_panel")
                    .default_height(360.0)
                    .show(ctx, |ui| {
                        self.timeline(ui);
                    });
                self.project_panel(ctx);
                self.effect_controls(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    let avail = ui.available_size();
                    let monitor_h = (avail.y - 150.0).max(140.0);
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width((avail.x / 2.0 - 4.0).max(160.0));
                            self.source_monitor(ui, monitor_h);
                        });
                        ui.separator();
                        ui.vertical(|ui| {
                            ui.set_width((avail.x / 2.0 - 4.0).max(160.0));
                            self.program_monitor(ui, monitor_h, true);
                        });
                    });
                });
            }
            Page::Color => {
                egui::TopBottomPanel::bottom("timeline_panel")
                    .default_height(300.0)
                    .show(ctx, |ui| {
                        self.timeline(ui);
                    });
                self.scopes_panel(ctx);
                self.color_controls(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    let h = (ui.available_height() - 60.0).max(140.0);
                    self.program_monitor(ui, h, true);
                });
            }
            Page::Audio => {
                egui::TopBottomPanel::bottom("timeline_panel")
                    .default_height(300.0)
                    .show(ctx, |ui| {
                        self.timeline(ui);
                    });
                egui::CentralPanel::default().show(ctx, |ui| {
                    self.program_monitor(ui, 220.0, false);
                    ui.separator();
                    self.mixer(ui);
                });
            }
        }
        self.new_project_dialog(ctx);
        self.settings_dialog(ctx);
    }
}

// ---------- audio device (cpal) ----------

/// Picks an output configuration: 48 kHz when available (the preview
/// audio graph is rendered at the returned rate). Returns
/// `(sample_rate, channels, sample_format)`.
fn probe_audio_device() -> Option<(u32, usize, cpal::SampleFormat)> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    if let Ok(configs) = device.supported_output_configs() {
        let mut fallback: Option<(u32, usize, cpal::SampleFormat)> = None;
        for range in configs {
            let rate_ok =
                range.min_sample_rate().0 <= 48000 && 48000 <= range.max_sample_rate().0;
            if rate_ok && range.sample_format() == cpal::SampleFormat::F32 {
                return Some((48000, range.channels() as usize, cpal::SampleFormat::F32));
            }
            if fallback.is_none() {
                fallback = Some((
                    range.max_sample_rate().0.min(48000),
                    range.channels() as usize,
                    range.sample_format(),
                ));
            }
        }
        if let Some(fb) = fallback {
            return Some(fb);
        }
    }
    let default = device.default_output_config().ok()?;
    Some((
        default.sample_rate().0,
        default.channels() as usize,
        default.sample_format(),
    ))
}

fn build_audio_stream(
    shared: Arc<AudioShared>,
    rate: u32,
    channels: usize,
    format: cpal::SampleFormat,
) -> Option<cpal::Stream> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let device = host.default_output_device()?;
    let config = cpal::StreamConfig {
        channels: channels as u16,
        sample_rate: cpal::SampleRate(rate),
        buffer_size: cpal::BufferSize::Default,
    };
    let err_fn = |e: cpal::StreamError| eprintln!("audio stream error: {e}");
    let stream = match format {
        cpal::SampleFormat::F32 => {
            let shared = Arc::clone(&shared);
            device.build_output_stream(
                &config,
                move |data: &mut [f32], _| shared.fill_f32(data, channels),
                err_fn,
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let shared = Arc::clone(&shared);
            device.build_output_stream(
                &config,
                move |data: &mut [i16], _| shared.fill_i16(data, channels),
                err_fn,
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let shared = Arc::clone(&shared);
            device.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    let mut buf = vec![0i16; data.len()];
                    shared.fill_i16(&mut buf, channels);
                    for (dst, src) in data.iter_mut().zip(buf.iter()) {
                        *dst = (*src as i32 + 32768) as u16;
                    }
                },
                err_fn,
                None,
            )
        }
        _ => return None,
    }
    .ok()?;
    stream.play().ok()?;
    Some(stream)
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!(
                "video-edit-studio v{}",
                env!("CARGO_PKG_VERSION")
            ))
            .with_inner_size([1600.0, 900.0]),
        ..Default::default()
    };
    eframe::run_native(
        "video-edit-studio",
        options,
        Box::new(|cc| {
            install_japanese_font(&cc.egui_ctx);
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    )
}
