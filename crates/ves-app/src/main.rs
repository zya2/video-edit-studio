//! video-edit-studio GUI (v0.2: Premiere-style layout + streaming
//! preview).
//!
//! Layout: menu bar on top, project panel (media bin with thumbnails)
//! on the left, program monitor in the centre, effect controls on the
//! right, timeline (track headers, ruler, waveforms) at the bottom.
//! Playback streams composited frames from one long-lived ffmpeg
//! process (`ves_media::PreviewEngine`) with audio from
//! `ves_media::PreviewAudio` driving the clock through cpal; paused
//! and scrubbing frames come from single-shot extraction. All editing
//! goes through `ves_core::Editor` so every operation is undoable.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;
use ves_core::io::{self as core_io, AUTOSAVE_INTERVAL};
use ves_core::{ClipId, Editor, MediaId, MediaKind, Project, TrackId, TrackKind};
use ves_media::{AudioShared, FfmpegTools, PreviewAudio, PreviewEngine, PreviewScale};

const TRACK_HEIGHT: f32 = 56.0;
const RULER_HEIGHT: f32 = 28.0;
const HEADER_WIDTH: f32 = 150.0;
const TRIM_EDGE_PX: f32 = 6.0;
const MIN_CLIP_DURATION: f64 = 0.05;
const WAVEFORM_BUCKETS: usize = 400;

// Premiere-style dark palette.
const PANEL_BG: egui::Color32 = egui::Color32::from_rgb(35, 35, 35);
const PANEL_BG2: egui::Color32 = egui::Color32::from_rgb(42, 42, 42);
const BORDER: egui::Color32 = egui::Color32::from_rgb(58, 58, 58);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(38, 128, 235);
const TEXT: egui::Color32 = egui::Color32::from_rgb(214, 214, 214);
const TEXT_DIM: egui::Color32 = egui::Color32::from_rgb(154, 154, 154);
const CLIP_VIDEO: egui::Color32 = egui::Color32::from_rgb(46, 93, 163);
const CLIP_AUDIO: egui::Color32 = egui::Color32::from_rgb(62, 125, 79);
const HEADER_BG: egui::Color32 = egui::Color32::from_rgb(47, 47, 47);
const ROW_BG_A: egui::Color32 = egui::Color32::from_rgb(30, 30, 30);
const ROW_BG_B: egui::Color32 = egui::Color32::from_rgb(37, 37, 37);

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
    visuals.panel_fill = PANEL_BG;
    visuals.window_fill = PANEL_BG2;
    visuals.faint_bg_color = PANEL_BG2;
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
    /// New start (head) or new end (tail), clamped and snapped.
    current: f64,
    min: f64,
    max: f64,
}

enum ExportMessage {
    Progress(f64),
    Done(Result<ves_media::ExportReport, String>),
}

struct ExportRunning {
    receiver: Receiver<ExportMessage>,
    progress: f64,
}

enum LoaderMsg {
    Thumb(MediaId, ves_media::Frame),
    Wave(MediaId, Vec<f32>),
}

/// Single-shot frame cache for paused/scrub display (0.1s buckets).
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
    selected_clip: Option<(TrackId, ClipId)>,
    selected_track: Option<TrackId>,
    selected_media: Option<MediaId>,
    playhead: f64,
    playing: bool,
    scrubbing: bool,
    px_per_sec: f32,
    status: String,
    preview: PreviewCache,
    export: Option<ExportRunning>,
    last_autosave: Instant,
    show_new_project: bool,
    np_name: String,
    np_preset: usize,
    np_fps: f64,
    drag: Option<DragState>,
    trim_drag: Option<TrimDrag>,
    // Property edit buffers (committed with the apply button).
    prop_start: f64,
    prop_source_in: f64,
    prop_duration: f64,
    prop_volume: f64,
    prop_opacity: f64,
    prop_for: Option<(TrackId, ClipId)>,
    // Streaming playback.
    preview_scale: PreviewScale,
    engine: Option<PreviewEngine>,
    audio: Option<PreviewAudio>,
    audio_stream: Option<cpal::Stream>,
    play_anchor: Option<(Instant, f64)>,
    engine_tex: Option<egui::TextureHandle>,
    engine_tex_pts: f64,
    engine_dirty: bool,
    // Media thumbnails / waveforms (loaded in background threads).
    thumbnails: HashMap<MediaId, egui::TextureHandle>,
    waveforms: HashMap<MediaId, Vec<f32>>,
    thumb_pending: HashSet<MediaId>,
    wave_pending: HashSet<MediaId>,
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
        // Optional initial playhead (used for screenshots / debugging).
        let playhead = std::env::var("VES_START_PLAYHEAD")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
            .clamp(0.0, editor.project.duration());
        let (loader_tx, loader_rx) = std::sync::mpsc::channel();
        let mut app = App {
            editor,
            project_path,
            tools,
            tools_error,
            selected_clip: None,
            selected_track: None,
            selected_media: None,
            playhead,
            playing: false,
            scrubbing: false,
            px_per_sec: 60.0,
            status,
            preview: PreviewCache::default(),
            export: None,
            last_autosave: Instant::now(),
            show_new_project: false,
            np_name: "無題のプロジェクト".to_string(),
            np_preset: 0,
            np_fps: 30.0,
            drag: None,
            trim_drag: None,
            prop_start: 0.0,
            prop_source_in: 0.0,
            prop_duration: 0.0,
            prop_volume: 1.0,
            prop_opacity: 1.0,
            prop_for: None,
            preview_scale: PreviewScale::Half,
            engine: None,
            audio: None,
            audio_stream: None,
            play_anchor: None,
            engine_tex: None,
            engine_tex_pts: f64::NEG_INFINITY,
            engine_dirty: false,
            thumbnails: HashMap::new(),
            waveforms: HashMap::new(),
            thumb_pending: HashSet::new(),
            wave_pending: HashSet::new(),
            loader_tx,
            loader_rx,
            media_grid: true,
        };
        app.request_all_media_assets();
        app
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
    }

    fn report<T>(&mut self, result: Result<T, ves_core::EditError>, ok_msg: &str) -> Option<T> {
        match result {
            Ok(v) => {
                if !ok_msg.is_empty() {
                    self.set_status(ok_msg.to_string());
                }
                // Any successful edit invalidates the running stream.
                self.engine_dirty = true;
                Some(v)
            }
            Err(e) => {
                self.set_status(e.to_string());
                None
            }
        }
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
            }
        }
    }

    fn clear_media_caches(&mut self) {
        self.thumbnails.clear();
        self.waveforms.clear();
        self.thumb_pending.clear();
        self.wave_pending.clear();
        self.preview = PreviewCache::default();
    }

    // ---------- streaming playback ----------

    fn start_playback(&mut self) {
        self.stop_playback();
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
        // Audio is best-effort: when no device can be opened we fall
        // back to a wall clock and silent playback.
        if let Some((rate, channels, format)) = probe_audio_device() {
            if let Ok(audio) =
                PreviewAudio::start(&tools, &self.editor.project, self.playhead, rate)
            {
                if let Some(stream) = build_audio_stream(audio.shared(), rate, channels, format) {
                    self.audio_stream = Some(stream);
                    self.audio = Some(audio);
                }
            }
        }
        self.play_anchor = Some((Instant::now(), self.playhead));
        self.engine_tex_pts = f64::NEG_INFINITY;
        self.engine_dirty = false;
        self.playing = true;
    }

    fn stop_playback(&mut self) {
        self.audio_stream = None;
        self.audio = None;
        self.engine = None;
        self.play_anchor = None;
        self.playing = false;
    }

    fn toggle_playback(&mut self) {
        if self.playing {
            self.stop_playback();
        } else {
            self.start_playback();
        }
    }

    fn seek_to(&mut self, t: f64) {
        let duration = self.editor.project.duration();
        self.playhead = t.clamp(0.0, duration);
        if self.playing && !self.scrubbing {
            if self.playhead >= duration {
                self.stop_playback();
            } else {
                self.start_playback();
            }
        }
    }

    fn update_playback_clock(&mut self, ctx: &egui::Context) {
        if !self.playing || self.scrubbing {
            return;
        }
        if self.engine_dirty {
            self.start_playback();
            return;
        }
        if let Some(audio) = &self.audio {
            self.playhead = audio.position_seconds();
        } else if let Some((anchor, t0)) = self.play_anchor {
            self.playhead = t0 + anchor.elapsed().as_secs_f64();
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
                self.playhead = 0.0;
                self.clear_media_caches();
                self.request_all_media_assets();
                self.last_autosave = Instant::now();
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
            .or_else(|| {
                self.editor
                    .project
                    .first_track_of_kind(want_kind)
                    .map(|t| t.id)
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
                self.engine_dirty = true;
                self.set_status(format!("{} をタイムラインに追加しました", media.display_name()));
            }
            Err(e) => self.set_status(e.to_string()),
        }
    }

    fn start_export(&mut self) {
        let Some(tools) = self.tools.clone() else {
            self.set_status("FFmpegが無いため書き出せません");
            return;
        };
        if self.editor.project.duration() <= 0.0 {
            self.set_status("タイムラインにクリップがありません");
            return;
        }
        let Some(out) = rfd::FileDialog::new()
            .set_title("MP4を書き出す")
            .add_filter("MP4", &["mp4"])
            .set_file_name(format!("{}.mp4", self.editor.project.name))
            .save_file()
        else {
            return;
        };
        self.stop_playback();
        let project = self.editor.project.clone();
        let (tx, rx): (Sender<ExportMessage>, Receiver<ExportMessage>) =
            std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let result = ves_media::export_mp4(
                &tools,
                &project,
                &out,
                &ves_media::ExportOptions::default(),
                &mut |p| {
                    let _ = progress_tx.send(ExportMessage::Progress(p));
                },
            )
            .map_err(|e| e.to_string());
            let _ = tx.send(ExportMessage::Done(result));
        });
        self.export = Some(ExportRunning {
            receiver: rx,
            progress: 0.0,
        });
        self.set_status("書き出し中…");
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

    fn split_at_playhead(&mut self) {
        if let Some((track, clip)) = self.selected_clip {
            let inside = self
                .editor
                .project
                .track(track)
                .and_then(|t| t.clip(clip))
                .map(|c| c.contains(self.playhead))
                .unwrap_or(false);
            if inside {
                let at = self.playhead;
                let result = self.editor.split_clip(track, clip, at);
                self.report(result, "クリップを分割しました");
                return;
            }
        }
        let at = self.playhead;
        match self.editor.split_all_at(at) {
            Ok(0) => self.set_status("再生ヘッドの位置に分割できるクリップがありません"),
            Ok(n) => {
                self.engine_dirty = true;
                self.set_status(format!("{n} 件のクリップを分割しました"))
            }
            Err(e) => self.set_status(e.to_string()),
        }
    }

    fn delete_selected(&mut self, ripple: bool) {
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
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let (space, s_key, delete, undo, redo, save) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::S) && !i.modifiers.ctrl,
                i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
                i.key_pressed(egui::Key::Z) && i.modifiers.ctrl && !i.modifiers.shift,
                (i.key_pressed(egui::Key::Z) && i.modifiers.ctrl && i.modifiers.shift)
                    || (i.key_pressed(egui::Key::Y) && i.modifiers.ctrl),
                i.key_pressed(egui::Key::S) && i.modifiers.ctrl,
            )
        });
        if space {
            self.toggle_playback();
        }
        if s_key {
            self.split_at_playhead();
        }
        if delete {
            let ripple = ctx.input(|i| i.modifiers.shift);
            self.delete_selected(ripple);
        }
        if undo {
            { let r = self.editor.undo(); self.report(r, "元に戻しました"); }
        }
        if redo {
            { let r = self.editor.redo(); self.report(r, "やり直しました"); }
        }
        if save {
            self.save_project(false);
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
                    self.prop_opacity = c.opacity;
                }
            }
        }
    }

    /// Track rows in display order: video tracks topmost-first
    /// (V2 above V1), then audio tracks.
    fn display_tracks(&self) -> Vec<(TrackId, String, TrackKind, bool, bool, bool)> {
        let mut rows: Vec<_> = self
            .editor
            .project
            .tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Video)
            .rev()
            .map(|t| (t.id, t.name.clone(), t.kind, t.locked, t.muted, t.hidden))
            .collect();
        rows.extend(
            self.editor
                .project
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Audio)
                .map(|t| (t.id, t.name.clone(), t.kind, t.locked, t.muted, t.hidden)),
        );
        rows
    }

    fn add_track(&mut self, kind: TrackKind) {
        let prefix = match kind {
            TrackKind::Video => "V",
            TrackKind::Audio => "A",
        };
        let n = self
            .editor
            .project
            .tracks
            .iter()
            .filter(|t| t.kind == kind)
            .count()
            + 1;
        self.editor.project.add_track(kind, format!("{prefix}{n}"));
        self.editor.dirty = true;
        self.engine_dirty = true;
    }

    // ---------- UI: menu bar ----------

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
                });
                ui.menu_button("編集", |ui| {
                    if ui
                        .add_enabled(self.editor.can_undo(), egui::Button::new("元に戻す"))
                        .clicked()
                    {
                        { let r = self.editor.undo(); self.report(r, "元に戻しました"); }
                        ui.close_menu();
                    }
                    if ui
                        .add_enabled(self.editor.can_redo(), egui::Button::new("やり直す"))
                        .clicked()
                    {
                        { let r = self.editor.redo(); self.report(r, "やり直しました"); }
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("再生ヘッドで分割 (S)").clicked() {
                        self.split_at_playhead();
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
                });
                ui.menu_button("表示", |ui| {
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
                            if self.playing {
                                self.start_playback();
                            }
                            ui.close_menu();
                        }
                    }
                    ui.separator();
                    ui.label("タイムラインズーム");
                    ui.add(egui::Slider::new(&mut self.px_per_sec, 5.0..=400.0).logarithmic(true));
                });
                ui.menu_button("書き出し", |ui| {
                    let exporting = self.export.is_some();
                    if ui
                        .add_enabled(!exporting, egui::Button::new("MP4書き出し"))
                        .clicked()
                    {
                        self.start_export();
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
            });
        });
    }

    // ---------- UI: project panel ----------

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
                    if ui.button("選択中の素材をタイムラインに追加").clicked() {
                        self.add_media_to_timeline(id);
                    }
                }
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
        painter.rect_filled(rect, 4.0, PANEL_BG2);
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
            self.selected_media = Some(id);
            self.add_media_to_timeline(id);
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
            if ui
                .selectable_label(selected, format!("{name}\n{kind_label} {}", fmt_time(duration)))
                .clicked()
            {
                self.selected_media = Some(id);
            }
            if ui.button("追加").clicked() {
                self.add_media_to_timeline(id);
            }
        });
        ui.separator();
    }

    // ---------- UI: effect controls ----------

    fn effect_controls(&mut self, ctx: &egui::Context) {
        egui::SidePanel::right("effect_controls")
            .default_width(270.0)
            .show(ctx, |ui| {
                ui.heading("エフェクトコントロール");
                self.sync_prop_buffers();
                match self.selected_clip {
                    Some((track, clip)) => {
                        let media_name = self
                            .editor
                            .project
                            .track(track)
                            .and_then(|t| t.clip(clip))
                            .and_then(|c| self.editor.project.media(c.media_id))
                            .map(|m| m.display_name().to_string())
                            .unwrap_or_default();
                        ui.label(format!("クリップ: {media_name}"));
                        ui.add(egui::DragValue::new(&mut self.prop_start).speed(0.05).prefix("開始位置(秒): "));
                        ui.add(egui::DragValue::new(&mut self.prop_source_in).speed(0.05).prefix("イン点(秒): "));
                        ui.add(egui::DragValue::new(&mut self.prop_duration).speed(0.05).prefix("長さ(秒): "));
                        ui.add(egui::Slider::new(&mut self.prop_volume, 0.0..=2.0).text("音量"));
                        ui.add(egui::Slider::new(&mut self.prop_opacity, 0.0..=1.0).text("不透明度"));
                        if ui.button("適用").clicked() {
                            let (start, source_in, duration, volume, opacity) = (
                                self.prop_start,
                                self.prop_source_in,
                                self.prop_duration,
                                self.prop_volume,
                                self.prop_opacity,
                            );
                            let moved = self.editor.move_clip(track, clip, start);
                            if self.report(moved, "").is_some() {
                                let slipped = self.editor.set_source_in(track, clip, source_in);
                                if self.report(slipped, "").is_some() {
                                    let trimmed = self
                                        .editor
                                        .trim_tail(track, clip, start + duration);
                                    if self.report(trimmed, "").is_some() {
                                        let props =
                                            self.editor.set_clip_props(track, clip, volume, opacity);
                                        self.report(props, "クリップを更新しました");
                                    }
                                }
                            }
                            self.prop_for = None;
                        }
                        ui.separator();
                        if ui.button("再生ヘッドで分割 (S)").clicked() {
                            self.split_at_playhead();
                        }
                        if ui.button("削除 (Delete)").clicked() {
                            self.delete_selected(false);
                        }
                        if ui.button("リップル削除 (Shift+Delete)").clicked() {
                            self.delete_selected(true);
                        }
                    }
                    None => {
                        ui.label("タイムラインのクリップを選ぶと、ここで位置・イン点・長さ・音量・不透明度を編集できます。");
                    }
                }
                ui.separator();
                ui.heading("プロジェクト情報");
                ui.label(format!(
                    "解像度: {}x{}\nfps: {}\n長さ: {}",
                    self.editor.project.width,
                    self.editor.project.height,
                    self.editor.project.fps,
                    fmt_timecode(self.editor.project.duration(), self.editor.project.fps)
                ));
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("映像トラック追加").clicked() {
                        self.add_track(TrackKind::Video);
                    }
                    if ui.button("音声トラック追加").clicked() {
                        self.add_track(TrackKind::Audio);
                    }
                });
            });
    }

    // ---------- UI: program monitor ----------

    fn program_monitor(&mut self, ui: &mut egui::Ui) {
        let duration = self.editor.project.duration();
        let fps = self.editor.project.fps;
        ui.horizontal(|ui| {
            ui.heading("プログラムモニタ");
            ui.separator();
            if ui.button("先頭へ").clicked() {
                self.seek_to(0.0);
            }
            let play_label = if self.playing { "停止" } else { "再生" };
            let play_button = egui::Button::new(play_label).fill(if self.playing {
                ACCENT
            } else {
                egui::Color32::from_rgb(51, 51, 51)
            });
            if ui.add(play_button).clicked() {
                self.toggle_playback();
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
                            && self.playing
                        {
                            self.start_playback();
                        }
                    }
                });
        });

        let avail = ui.available_size();
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(avail.x, (avail.y - 8.0).max(80.0)),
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

        // Streaming frame while playing.
        if self.playing && !self.scrubbing {
            if let Some(tex) = &self.engine_tex {
                painter.image(
                    tex.id(),
                    project_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
                return;
            }
        }

        // Paused / scrubbing: single-shot composite.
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
        let clips: Vec<(ves_core::Media, f64, f64)> =
            ves_core::visible_video_clips_at(&self.editor.project, self.playhead)
                .into_iter()
                .filter_map(|(_, clip)| {
                    self.editor
                        .project
                        .media(clip.media_id)
                        .cloned()
                        .map(|m| (m, clip.source_time_at(self.playhead), clip.opacity))
                })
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
        for (media, source_time, opacity) in clips {
            if let Some(tex) = self.preview.get(&ctx, &tools, &media, source_time) {
                let draw_rect = fit_rect(project_rect, media.width as f32, media.height as f32);
                let alpha = (opacity.clamp(0.0, 1.0) * 255.0) as u8;
                painter.image(
                    tex.id(),
                    draw_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
                );
            }
        }
    }

    // ---------- UI: timeline ----------

    fn snap_time(&self, t: f64, track: TrackId, ignore: ClipId) -> f64 {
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

    fn toggle_button(ui: &mut egui::Ui, label: &str, on: bool) -> bool {
        let fill = if on {
            ACCENT
        } else {
            egui::Color32::from_rgb(58, 58, 58)
        };
        ui.add(
            egui::Button::new(egui::RichText::new(label).size(10.0))
                .fill(fill)
                .min_size(egui::vec2(40.0, 16.0)),
        )
        .clicked()
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("タイムライン");
            ui.add(
                egui::Slider::new(&mut self.px_per_sec, 5.0..=400.0)
                    .logarithmic(true)
                    .text("ズーム"),
            );
            if ui.button("分割 (S)").clicked() {
                self.split_at_playhead();
            }
            if ui.button("削除").clicked() {
                self.delete_selected(false);
            }
            if ui.button("リップル削除").clicked() {
                self.delete_selected(true);
            }
            ui.separator();
            if ui.button("+映像").clicked() {
                self.add_track(TrackKind::Video);
            }
            if ui.button("+音声").clicked() {
                self.add_track(TrackKind::Audio);
            }
        });

        let rows = self.display_tracks();
        let total_height = RULER_HEIGHT + rows.len() as f32 * TRACK_HEIGHT + 8.0;
        let duration = self.editor.project.duration().max(10.0);
        let canvas_width = (duration as f32 * self.px_per_sec + 200.0).max(600.0);
        let fps = self.editor.project.fps;

        egui::ScrollArea::vertical()
            .max_height(340.0)
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    // Track headers (fixed column).
                    ui.vertical(|ui| {
                        ui.allocate_space(egui::vec2(HEADER_WIDTH, RULER_HEIGHT));
                        for (id, name, kind, locked, muted, hidden) in &rows {
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(HEADER_WIDTH, TRACK_HEIGHT),
                                egui::Sense::hover(),
                            );
                            let painter = ui.painter_at(rect);
                            let bg = if self.selected_track == Some(*id) {
                                egui::Color32::from_rgb(58, 58, 58)
                            } else {
                                HEADER_BG
                            };
                            painter.rect_filled(rect, 2.0, bg);
                            painter.rect_stroke(rect, 2.0, egui::Stroke::new(1.0, BORDER));
                            if self.selected_track == Some(*id) {
                                painter.rect_filled(
                                    egui::Rect::from_min_size(rect.min, egui::vec2(3.0, TRACK_HEIGHT)),
                                    0.0,
                                    ACCENT,
                                );
                            }
                            let chip_color = match kind {
                                TrackKind::Video => CLIP_VIDEO,
                                TrackKind::Audio => CLIP_AUDIO,
                            };
                            painter.rect_filled(
                                egui::Rect::from_min_size(
                                    rect.min + egui::vec2(8.0, 6.0),
                                    egui::vec2(10.0, 10.0),
                                ),
                                2.0,
                                chip_color,
                            );
                            let name_response = ui.interact(
                                egui::Rect::from_min_size(
                                    rect.min + egui::vec2(22.0, 2.0),
                                    egui::vec2(HEADER_WIDTH - 26.0, 20.0),
                                ),
                                egui::Id::new(("track_name", id.0)),
                                egui::Sense::click(),
                            );
                            painter.text(
                                rect.min + egui::vec2(24.0, 12.0),
                                egui::Align2::LEFT_CENTER,
                                name,
                                egui::FontId::proportional(13.0),
                                TEXT,
                            );
                            if name_response.clicked() {
                                self.selected_track = Some(*id);
                            }
                            // Toggle buttons row.
                            let mut child = ui.new_child(
                                egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(
                                    rect.min + egui::vec2(6.0, 28.0),
                                    egui::vec2(HEADER_WIDTH - 12.0, 20.0),
                                )),
                            );
                            child.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 3.0;
                                let mut changed = false;
                                let (mut l, mut m, mut h) = (*locked, *muted, *hidden);
                                if Self::toggle_button(ui, "ロック", l) {
                                    l = !l;
                                    changed = true;
                                }
                                match kind {
                                    TrackKind::Video => {
                                        if Self::toggle_button(ui, "表示", !h) {
                                            h = !h;
                                            changed = true;
                                        }
                                        if Self::toggle_button(ui, "音声", !m) {
                                            m = !m;
                                            changed = true;
                                        }
                                    }
                                    TrackKind::Audio => {
                                        if Self::toggle_button(ui, "ミュート", m) {
                                            m = !m;
                                            changed = true;
                                        }
                                    }
                                }
                                if changed {
                                    let r = self.editor.set_track_flags(*id, l, m, h);
                                    self.report(r, "トラック設定を更新しました");
                                }
                            });
                        }
                    });

                    // Clips canvas.
                    egui::ScrollArea::horizontal().show(ui, |ui| {
                        let (canvas_rect, _) = ui.allocate_exact_size(
                            egui::vec2(canvas_width, total_height),
                            egui::Sense::hover(),
                        );
                        let origin = canvas_rect.min;
                        let pps = self.px_per_sec;
                        let x_of = |t: f64| origin.x + t as f32 * pps;
                        let t_of = |x: f32| ((x - origin.x) / pps) as f64;
                        let painter = ui.painter_at(canvas_rect);

                        // Ruler with timecode ticks.
                        let ruler_rect = egui::Rect::from_min_size(
                            origin,
                            egui::vec2(canvas_width, RULER_HEIGHT),
                        );
                        painter.rect_filled(ruler_rect, 0.0, PANEL_BG2);
                        let step = [0.1f64, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 300.0]
                            .into_iter()
                            .find(|s| *s as f32 * pps >= 90.0)
                            .unwrap_or(300.0);
                        let minor = step / 5.0;
                        let tick_count = (duration / minor).ceil() as u64;
                        for i in 0..=tick_count {
                            let tick = i as f64 * minor;
                            let x = x_of(tick);
                            if i % 5 == 0 {
                                // Exact step multiple (no float drift in labels).
                                let major = (i / 5) as f64 * step;
                                painter.line_segment(
                                    [
                                        egui::pos2(x, origin.y + RULER_HEIGHT - 8.0),
                                        egui::pos2(x, origin.y + RULER_HEIGHT),
                                    ],
                                    egui::Stroke::new(1.0, TEXT_DIM),
                                );
                                painter.text(
                                    egui::pos2(x + 3.0, origin.y + 3.0),
                                    egui::Align2::LEFT_TOP,
                                    fmt_timecode(major, fps),
                                    egui::FontId::monospace(10.0),
                                    TEXT_DIM,
                                );
                            } else {
                                painter.line_segment(
                                    [
                                        egui::pos2(x, origin.y + RULER_HEIGHT - 4.0),
                                        egui::pos2(x, origin.y + RULER_HEIGHT),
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
                                // Pause the stream while scrubbing;
                                // single-shot frames take over.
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

                        // Track rows and clips.
                        let mut finished_drag: Option<DragState> = None;
                        let mut finished_trim: Option<TrimDrag> = None;
                        for (row, (track_id, _, kind, _, _, _)) in rows.iter().enumerate() {
                            let row_y = origin.y + RULER_HEIGHT + row as f32 * TRACK_HEIGHT;
                            let row_rect = egui::Rect::from_min_size(
                                egui::pos2(origin.x, row_y),
                                egui::vec2(canvas_width, TRACK_HEIGHT),
                            );
                            painter.rect_filled(
                                row_rect,
                                0.0,
                                if row % 2 == 0 { ROW_BG_A } else { ROW_BG_B },
                            );
                            painter.line_segment(
                                [row_rect.left_bottom(), row_rect.right_bottom()],
                                egui::Stroke::new(1.0, BORDER),
                            );

                            let clips: Vec<ves_core::Clip> = self
                                .editor
                                .project
                                .track(*track_id)
                                .map(|t| t.clips.clone())
                                .unwrap_or_default();
                            for clip in clips {
                                let dragging_this =
                                    self.drag.map(|d| d.clip == clip.id).unwrap_or(false);
                                let trimming_this =
                                    self.trim_drag.map(|d| d.clip == clip.id).unwrap_or(false);
                                let (draw_start, draw_duration) = if dragging_this {
                                    (self.drag.unwrap().current_start, clip.duration)
                                } else if trimming_this {
                                    let td = self.trim_drag.unwrap();
                                    match td.edge {
                                        TrimEdge::Head => (td.current, td.orig_end - td.current),
                                        TrimEdge::Tail => {
                                            (td.orig_start, td.current - td.orig_start)
                                        }
                                    }
                                } else {
                                    (clip.timeline_start, clip.duration)
                                };
                                let draw_row = if dragging_this {
                                    rows.iter()
                                        .position(|(id, _, _, _, _, _)| {
                                            *id == self.drag.unwrap().current_track
                                        })
                                        .unwrap_or(row)
                                } else {
                                    row
                                };
                                let draw_y =
                                    origin.y + RULER_HEIGHT + draw_row as f32 * TRACK_HEIGHT;
                                let rect = egui::Rect::from_min_size(
                                    egui::pos2(x_of(draw_start), draw_y + 3.0),
                                    egui::vec2(
                                        (draw_duration as f32 * pps).max(4.0),
                                        TRACK_HEIGHT - 6.0,
                                    ),
                                );
                                let selected = self.selected_clip == Some((*track_id, clip.id));
                                let color = match kind {
                                    TrackKind::Video => CLIP_VIDEO,
                                    TrackKind::Audio => CLIP_AUDIO,
                                };
                                let color = if dragging_this || trimming_this {
                                    color.gamma_multiply(1.3)
                                } else {
                                    color
                                };
                                painter.rect_filled(rect, 3.0, color);
                                painter.rect_stroke(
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

                                // Video clip thumbnail at the left edge.
                                let mut name_x = rect.left() + 4.0;
                                if *kind == TrackKind::Video && rect.width() > 70.0 {
                                    if let Some(tex) = self.thumbnails.get(&clip.media_id) {
                                        let thumb_w =
                                            ((TRACK_HEIGHT - 10.0) * 16.0 / 9.0).min(64.0);
                                        let thumb_rect = egui::Rect::from_min_size(
                                            rect.min + egui::vec2(2.0, 2.0),
                                            egui::vec2(thumb_w, TRACK_HEIGHT - 10.0),
                                        );
                                        painter.image(
                                            tex.id(),
                                            thumb_rect,
                                            egui::Rect::from_min_max(
                                                egui::pos2(0.0, 0.0),
                                                egui::pos2(1.0, 1.0),
                                            ),
                                            egui::Color32::WHITE,
                                        );
                                        name_x = thumb_rect.right() + 4.0;
                                    }
                                }

                                // Waveform inside audio clips.
                                if *kind == TrackKind::Audio {
                                    if let (Some(peaks), Some(media)) = (
                                        self.waveforms.get(&clip.media_id),
                                        self.editor.project.media(clip.media_id),
                                    ) {
                                        if media.duration > 0.0 && rect.width() > 8.0 {
                                            let wave_rect = rect.shrink(2.0);
                                            let mid_y = wave_rect.center().y;
                                            let half_h = wave_rect.height() * 0.42;
                                            let steps = (wave_rect.width() / 2.0) as usize;
                                            for i in 0..steps {
                                                let frac = i as f64 / steps.max(1) as f64;
                                                let src_t = clip.source_in
                                                    + frac * draw_duration;
                                                let bucket = ((src_t / media.duration)
                                                    * peaks.len() as f64)
                                                    as usize;
                                                let amp = peaks
                                                    .get(bucket.min(peaks.len() - 1))
                                                    .copied()
                                                    .unwrap_or(0.0);
                                                let x = wave_rect.left() + i as f32 * 2.0;
                                                let h = (amp * half_h).max(0.5);
                                                painter.line_segment(
                                                    [
                                                        egui::pos2(x, mid_y - h),
                                                        egui::pos2(x, mid_y + h),
                                                    ],
                                                    egui::Stroke::new(
                                                        1.0,
                                                        egui::Color32::from_rgba_unmultiplied(
                                                            220, 245, 225, 200,
                                                        ),
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }

                                let media_name = self
                                    .editor
                                    .project
                                    .media(clip.media_id)
                                    .map(|m| m.display_name().to_string())
                                    .unwrap_or_default();
                                let clip_painter = painter.with_clip_rect(rect);
                                clip_painter.text(
                                    egui::pos2(name_x, rect.top() + 3.0),
                                    egui::Align2::LEFT_TOP,
                                    media_name,
                                    egui::FontId::proportional(11.0),
                                    egui::Color32::WHITE,
                                );

                                let response = ui.interact(
                                    rect,
                                    egui::Id::new(("clip", clip.id.0)),
                                    egui::Sense::click_and_drag(),
                                );
                                // Trim cursor on edges.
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
                                    self.selected_clip = Some((*track_id, clip.id));
                                    self.selected_track = Some(*track_id);
                                }
                                if response.drag_started() {
                                    if let Some(pos) = response.interact_pointer_pos() {
                                        self.selected_clip = Some((*track_id, clip.id));
                                        self.selected_track = Some(*track_id);
                                        let on_head = pos.x - rect.left() <= TRIM_EDGE_PX;
                                        let on_tail = rect.right() - pos.x <= TRIM_EDGE_PX;
                                        if (on_head || on_tail)
                                            && rect.width() > TRIM_EDGE_PX * 3.0
                                        {
                                            let media =
                                                self.editor.project.media(clip.media_id);
                                            let (min, max) = if on_head {
                                                let prev_end = self
                                                    .editor
                                                    .project
                                                    .track(*track_id)
                                                    .map(|t| {
                                                        t.clips
                                                            .iter()
                                                            .filter(|c| c.id != clip.id)
                                                            .map(|c| c.timeline_end())
                                                            .filter(|e| {
                                                                *e <= clip.timeline_start + 1e-6
                                                            })
                                                            .fold(0.0, f64::max)
                                                    })
                                                    .unwrap_or(0.0);
                                                (
                                                    prev_end
                                                        .max(clip.timeline_start - clip.source_in),
                                                    clip.timeline_end() - MIN_CLIP_DURATION,
                                                )
                                            } else {
                                                let next_start = self
                                                    .editor
                                                    .project
                                                    .track(*track_id)
                                                    .map(|t| {
                                                        t.clips
                                                            .iter()
                                                            .filter(|c| c.id != clip.id)
                                                            .map(|c| c.timeline_start)
                                                            .filter(|s| {
                                                                *s >= clip.timeline_end() - 1e-6
                                                            })
                                                            .fold(f64::INFINITY, f64::min)
                                                    })
                                                    .unwrap_or(f64::INFINITY);
                                                let media_limit = match media {
                                                    Some(m) if m.kind != MediaKind::Image => {
                                                        clip.timeline_start
                                                            + (m.duration - clip.source_in)
                                                    }
                                                    _ => f64::INFINITY,
                                                };
                                                (
                                                    clip.timeline_start + MIN_CLIP_DURATION,
                                                    next_start.min(media_limit),
                                                )
                                            };
                                            self.trim_drag = Some(TrimDrag {
                                                track: *track_id,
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
                                                track: *track_id,
                                                clip: clip.id,
                                                orig_start: clip.timeline_start,
                                                pointer_start_x: pos.x,
                                                current_start: clip.timeline_start,
                                                current_track: *track_id,
                                            });
                                        }
                                    }
                                }
                                if response.dragged() {
                                    if let Some(pos) = response.interact_pointer_pos() {
                                        if let Some(td) = self.trim_drag {
                                            if td.clip == clip.id {
                                                let raw = t_of(pos.x);
                                                let snapped =
                                                    self.snap_time(raw, *track_id, clip.id);
                                                let clamped = snapped.clamp(td.min, td.max);
                                                if let Some(d) = self.trim_drag.as_mut() {
                                                    d.current = clamped;
                                                }
                                            }
                                        } else if let Some(drag) = self.drag {
                                            if drag.clip == clip.id {
                                                let delta = (pos.x - drag.pointer_start_x)
                                                    as f64
                                                    / pps as f64;
                                                let raw = (drag.orig_start + delta).max(0.0);
                                                let row_under = (((pos.y
                                                    - origin.y
                                                    - RULER_HEIGHT)
                                                    / TRACK_HEIGHT)
                                                    .floor()
                                                    as i32)
                                                    .clamp(0, rows.len() as i32 - 1)
                                                    as usize;
                                                let (candidate_track, _, candidate_kind, _, _, _) =
                                                    rows[row_under];
                                                let new_track = if candidate_kind == *kind {
                                                    candidate_track
                                                } else {
                                                    drag.current_track
                                                };
                                                let new_start =
                                                    self.snap_time(raw, new_track, clip.id);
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
                        }

                        // Playhead with handle.
                        let px = x_of(self.playhead);
                        painter.line_segment(
                            [
                                egui::pos2(px, origin.y),
                                egui::pos2(px, origin.y + total_height),
                            ],
                            egui::Stroke::new(1.5, egui::Color32::from_rgb(232, 232, 232)),
                        );
                        let handle = vec![
                            egui::pos2(px - 6.0, origin.y),
                            egui::pos2(px + 6.0, origin.y),
                            egui::pos2(px, origin.y + 11.0),
                        ];
                        painter.add(egui::Shape::convex_polygon(
                            handle,
                            ACCENT,
                            egui::Stroke::new(1.0, ACCENT),
                        ));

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
                                    self.selected_clip =
                                        Some((drag.current_track, drag.clip));
                                }
                            }
                        }
                    });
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
                    }
                    if self.editor.dirty {
                        ui.label("未保存の変更あり");
                    }
                });
            });
        });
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
                    self.playhead = 0.0;
                    self.clear_media_caches();
                    self.show_new_project = false;
                    self.set_status("新規プロジェクトを作成しました");
                }
            });
        if !open {
            self.show_new_project = false;
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_loaders(ctx);
        self.update_playback_clock(ctx);
        self.poll_engine_frame(ctx);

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
        self.handle_keys(ctx);

        self.menu_bar(ctx);
        self.status_bar(ctx);
        egui::TopBottomPanel::bottom("timeline_panel")
            .default_height(360.0)
            .show(ctx, |ui| {
                self.timeline(ui);
            });
        self.project_panel(ctx);
        self.effect_controls(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            self.program_monitor(ui);
        });
        self.new_project_dialog(ctx);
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
            .with_title("video-edit-studio")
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
