//! video-edit-studio GUI (Phase 1).
//!
//! Layout: top bar (file/export), left media bin, centre preview,
//! right properties, bottom timeline. All editing goes through
//! `ves_core::Editor` so every operation is undoable; preview frames
//! and export go through `ves_media` (FFmpeg subprocesses).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;
use ves_core::io::{self as core_io, AUTOSAVE_INTERVAL};
use ves_core::{
    ClipId, Editor, MediaId, MediaKind, Project, TrackId, TrackKind,
};
use ves_media::FfmpegTools;

const TRACK_HEIGHT: f32 = 48.0;
const RULER_HEIGHT: f32 = 24.0;
const HEADER_WIDTH: f32 = 150.0;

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

fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    let m = (t / 60.0).floor() as u64;
    let s = t - m as f64 * 60.0;
    format!("{m:02}:{s:05.2}")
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

enum ExportMessage {
    Progress(f64),
    Done(Result<ves_media::ExportReport, String>),
}

struct ExportRunning {
    receiver: Receiver<ExportMessage>,
    progress: f64,
}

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
        // Bucket source time to 0.1s so scrubbing/playback does not spawn
        // an ffmpeg process for every single frame.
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
            // Simple eviction: drop the oldest half.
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

struct App {
    editor: Editor,
    project_path: Option<PathBuf>,
    tools: Option<FfmpegTools>,
    tools_error: Option<String>,
    selected_clip: Option<(TrackId, ClipId)>,
    selected_track: Option<TrackId>,
    playhead: f64,
    playing: bool,
    last_tick: Instant,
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
    // Property edit buffers (committed with the apply button).
    prop_start: f64,
    prop_source_in: f64,
    prop_duration: f64,
    prop_volume: f64,
    prop_opacity: f64,
    prop_for: Option<(TrackId, ClipId)>,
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
        // `video-edit-studio <project.vesproj>` opens that project
        // (file association / drag-and-drop onto the exe).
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
        App {
            editor,
            project_path,
            tools,
            tools_error,
            selected_clip: None,
            selected_track: None,
            playhead: 0.0,
            playing: false,
            last_tick: Instant::now(),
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
            prop_start: 0.0,
            prop_source_in: 0.0,
            prop_duration: 0.0,
            prop_volume: 1.0,
            prop_opacity: 1.0,
            prop_for: None,
        }
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
    }

    fn report<T>(&mut self, result: Result<T, ves_core::EditError>, ok_msg: &str) -> Option<T> {
        match result {
            Ok(v) => {
                self.set_status(ok_msg.to_string());
                Some(v)
            }
            Err(e) => {
                self.set_status(e.to_string());
                None
            }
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
        // A newer autosave means the last session did not end cleanly.
        let (load_path, recovered) = match core_io::find_recovery(&path) {
            Some(auto) => (auto, true),
            None => (path.clone(), false),
        };
        match core_io::load_project(&load_path) {
            Ok(project) => {
                self.editor = Editor::new(project);
                self.editor.dirty = recovered;
                self.project_path = Some(path);
                self.selected_clip = None;
                self.playhead = 0.0;
                self.preview = PreviewCache::default();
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
                    self.editor.add_media(
                        file.to_string_lossy().into_owned(),
                        info.kind,
                        info.duration,
                        info.width,
                        info.height,
                        info.fps,
                        info.has_audio,
                    );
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
        // Prefer the selected track when its kind fits.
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
            Ok(n) => self.set_status(format!("{n} 件のクリップを分割しました")),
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
            self.playing = !self.playing;
            if self.playing && self.playhead >= self.editor.project.duration() {
                self.playhead = 0.0;
            }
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

    // ---------- UI sections ----------

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("新規").clicked() {
                    self.show_new_project = true;
                }
                if ui.button("開く").clicked() {
                    self.open_project();
                }
                if ui.button("保存").clicked() {
                    self.save_project(false);
                }
                if ui.button("名前を付けて保存").clicked() {
                    self.save_project(true);
                }
                ui.separator();
                if ui.button("素材追加").clicked() {
                    self.add_media_files();
                }
                ui.separator();
                if ui
                    .add_enabled(self.editor.can_undo(), egui::Button::new("元に戻す"))
                    .clicked()
                {
                    { let r = self.editor.undo(); self.report(r, "元に戻しました"); }
                }
                if ui
                    .add_enabled(self.editor.can_redo(), egui::Button::new("やり直す"))
                    .clicked()
                {
                    { let r = self.editor.redo(); self.report(r, "やり直しました"); }
                }
                ui.separator();
                let exporting = self.export.is_some();
                if ui
                    .add_enabled(!exporting, egui::Button::new("MP4書き出し"))
                    .clicked()
                {
                    self.start_export();
                }
                if let Some(running) = &self.export {
                    ui.add(
                        egui::ProgressBar::new(running.progress as f32)
                            .desired_width(160.0)
                            .text(format!("{:.0}%", running.progress * 100.0)),
                    );
                }
            });
            if let Some(err) = &self.tools_error {
                ui.colored_label(egui::Color32::from_rgb(220, 80, 80), err);
            }
            ui.horizontal(|ui| {
                let dirty = if self.editor.dirty { " ●" } else { "" };
                ui.label(format!(
                    "{}（{}x{} / {}fps）{dirty}",
                    self.editor.project.name,
                    self.editor.project.width,
                    self.editor.project.height,
                    self.editor.project.fps
                ));
                ui.separator();
                ui.label(&self.status);
            });
        });
    }

    fn media_bin(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("media_bin")
            .default_width(230.0)
            .show(ctx, |ui| {
                ui.heading("素材");
                if ui.button("素材を追加…").clicked() {
                    self.add_media_files();
                }
                ui.separator();
                let media_list: Vec<(MediaId, String, MediaKind, f64)> = self
                    .editor
                    .project
                    .media
                    .iter()
                    .map(|m| (m.id, m.display_name().to_string(), m.kind, m.duration))
                    .collect();
                if media_list.is_empty() {
                    ui.label("素材がまだありません。\n「素材を追加」から動画・音声・画像を取り込んでください。");
                }
                egui::ScrollArea::vertical().show(ui, |ui| {
                    for (id, name, kind, duration) in media_list {
                        ui.horizontal(|ui| {
                            let kind_label = match kind {
                                MediaKind::Video => "動画",
                                MediaKind::Audio => "音声",
                                MediaKind::Image => "画像",
                            };
                            ui.label(format!("{name}\n{kind_label} {}", fmt_time(duration)));
                            if ui.button("追加").clicked() {
                                self.add_media_to_timeline(id);
                            }
                        });
                        ui.separator();
                    }
                });
            });
    }

    fn properties(&mut self, ctx: &egui::Context) {
        egui::SidePanel::right("properties")
            .default_width(250.0)
            .show(ctx, |ui| {
                ui.heading("プロパティ");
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
                            self.prop_for = None; // resync buffers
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
                ui.heading("トラック");
                let tracks: Vec<(TrackId, String, TrackKind, bool, bool, bool)> = self
                    .editor
                    .project
                    .tracks
                    .iter()
                    .map(|t| (t.id, t.name.clone(), t.kind, t.locked, t.muted, t.hidden))
                    .collect();
                for (id, name, kind, locked, muted, hidden) in tracks {
                    ui.horizontal(|ui| {
                        let selected = self.selected_track == Some(id);
                        if ui.selectable_label(selected, &name).clicked() {
                            self.selected_track = Some(id);
                        }
                        let (mut l, mut m, mut h) = (locked, muted, hidden);
                        let mut changed = false;
                        changed |= ui.checkbox(&mut l, "ロック").changed();
                        match kind {
                            TrackKind::Audio => changed |= ui.checkbox(&mut m, "ミュート").changed(),
                            TrackKind::Video => {
                                changed |= ui.checkbox(&mut h, "非表示").changed();
                                changed |= ui.checkbox(&mut m, "音声ミュート").changed();
                            }
                        }
                        if changed {
                            let r = self.editor.set_track_flags(id, l, m, h);
                            self.report(r, "トラック設定を更新しました");
                        }
                    });
                }
                ui.horizontal(|ui| {
                    if ui.button("映像トラック追加").clicked() {
                        let n = self
                            .editor
                            .project
                            .tracks
                            .iter()
                            .filter(|t| t.kind == TrackKind::Video)
                            .count()
                            + 1;
                        self.editor.project.add_track(TrackKind::Video, format!("V{n}"));
                        self.editor.dirty = true;
                    }
                    if ui.button("音声トラック追加").clicked() {
                        let n = self
                            .editor
                            .project
                            .tracks
                            .iter()
                            .filter(|t| t.kind == TrackKind::Audio)
                            .count()
                            + 1;
                        self.editor.project.add_track(TrackKind::Audio, format!("A{n}"));
                        self.editor.dirty = true;
                    }
                });
            });
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        let duration = self.editor.project.duration();
        ui.horizontal(|ui| {
            if ui.button(if self.playing { "停止" } else { "再生" }).clicked() {
                self.playing = !self.playing;
                if self.playing && self.playhead >= duration {
                    self.playhead = 0.0;
                }
            }
            if ui.button("先頭へ").clicked() {
                self.playhead = 0.0;
            }
            ui.label(format!("{} / {}", fmt_time(self.playhead), fmt_time(duration)));
            ui.add(
                egui::Slider::new(&mut self.playhead, 0.0..=duration.max(0.01))
                    .show_value(false),
            );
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
        painter.rect_stroke(
            project_rect,
            0.0,
            egui::Stroke::new(1.0, egui::Color32::from_gray(70)),
        );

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

        // Composite visible video clips bottom-to-top, matching export.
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
                egui::Color32::from_gray(160),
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
        });

        let tracks: Vec<(TrackId, String, TrackKind)> = self
            .editor
            .project
            .tracks
            .iter()
            .map(|t| (t.id, t.name.clone(), t.kind))
            .collect();
        let total_height = RULER_HEIGHT + tracks.len() as f32 * TRACK_HEIGHT + 8.0;
        let duration = self.editor.project.duration().max(10.0);
        let canvas_width = (duration as f32 * self.px_per_sec + 200.0).max(600.0);

        egui::ScrollArea::vertical()
            .max_height(320.0)
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    // Track headers (fixed column).
                    ui.vertical(|ui| {
                        ui.allocate_space(egui::vec2(HEADER_WIDTH, RULER_HEIGHT));
                        for (id, name, kind) in &tracks {
                            let (rect, response) = ui.allocate_exact_size(
                                egui::vec2(HEADER_WIDTH, TRACK_HEIGHT),
                                egui::Sense::click(),
                            );
                            let painter = ui.painter_at(rect);
                            let bg = if self.selected_track == Some(*id) {
                                egui::Color32::from_gray(70)
                            } else {
                                egui::Color32::from_gray(45)
                            };
                            painter.rect_filled(rect, 2.0, bg);
                            let kind_label = match kind {
                                TrackKind::Video => "映像",
                                TrackKind::Audio => "音声",
                            };
                            painter.text(
                                rect.left_center() + egui::vec2(6.0, 0.0),
                                egui::Align2::LEFT_CENTER,
                                format!("{name}（{kind_label}）"),
                                egui::FontId::proportional(13.0),
                                egui::Color32::WHITE,
                            );
                            if response.clicked() {
                                self.selected_track = Some(*id);
                            }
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

                        // Ruler.
                        let ruler_rect = egui::Rect::from_min_size(
                            origin,
                            egui::vec2(canvas_width, RULER_HEIGHT),
                        );
                        painter.rect_filled(ruler_rect, 0.0, egui::Color32::from_gray(35));
                        let step = [0.1f64, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0]
                            .into_iter()
                            .find(|s| *s as f32 * pps >= 70.0)
                            .unwrap_or(60.0);
                        let mut tick = 0.0;
                        while tick <= duration {
                            let x = x_of(tick);
                            painter.line_segment(
                                [egui::pos2(x, origin.y + RULER_HEIGHT - 6.0), egui::pos2(x, origin.y + RULER_HEIGHT)],
                                egui::Stroke::new(1.0, egui::Color32::from_gray(150)),
                            );
                            painter.text(
                                egui::pos2(x + 3.0, origin.y + 4.0),
                                egui::Align2::LEFT_TOP,
                                fmt_time(tick),
                                egui::FontId::proportional(10.0),
                                egui::Color32::from_gray(180),
                            );
                            tick += step;
                        }
                        let ruler_response =
                            ui.interact(ruler_rect, egui::Id::new("ruler"), egui::Sense::click_and_drag());
                        if ruler_response.clicked() || ruler_response.dragged() {
                            if let Some(pos) = ruler_response.interact_pointer_pos() {
                                self.playhead = t_of(pos.x).clamp(0.0, duration);
                                self.playing = false;
                            }
                        }

                        // Track rows and clips.
                        let mut finished_drag: Option<DragState> = None;
                        for (row, (track_id, _, kind)) in tracks.iter().enumerate() {
                            let row_y = origin.y + RULER_HEIGHT + row as f32 * TRACK_HEIGHT;
                            let row_rect = egui::Rect::from_min_size(
                                egui::pos2(origin.x, row_y),
                                egui::vec2(canvas_width, TRACK_HEIGHT),
                            );
                            let row_bg = if row % 2 == 0 {
                                egui::Color32::from_gray(30)
                            } else {
                                egui::Color32::from_gray(38)
                            };
                            painter.rect_filled(row_rect, 0.0, row_bg);

                            let clips: Vec<ves_core::Clip> = self
                                .editor
                                .project
                                .track(*track_id)
                                .map(|t| t.clips.clone())
                                .unwrap_or_default();
                            for clip in clips {
                                let dragging_this = self
                                    .drag
                                    .map(|d| d.clip == clip.id)
                                    .unwrap_or(false);
                                let draw_start = if dragging_this {
                                    self.drag.unwrap().current_start
                                } else {
                                    clip.timeline_start
                                };
                                let draw_row = if dragging_this {
                                    tracks
                                        .iter()
                                        .position(|(id, _, _)| {
                                            *id == self.drag.unwrap().current_track
                                        })
                                        .unwrap_or(row)
                                } else {
                                    row
                                };
                                let draw_y =
                                    origin.y + RULER_HEIGHT + draw_row as f32 * TRACK_HEIGHT;
                                let rect = egui::Rect::from_min_size(
                                    egui::pos2(x_of(draw_start), draw_y + 4.0),
                                    egui::vec2(
                                        (clip.duration as f32 * pps).max(4.0),
                                        TRACK_HEIGHT - 8.0,
                                    ),
                                );
                                let selected = self.selected_clip == Some((*track_id, clip.id));
                                let color = match kind {
                                    TrackKind::Video => egui::Color32::from_rgb(50, 110, 180),
                                    TrackKind::Audio => egui::Color32::from_rgb(60, 140, 90),
                                };
                                let color = if dragging_this {
                                    color.gamma_multiply(1.3)
                                } else {
                                    color
                                };
                                painter.rect_filled(rect, 3.0, color);
                                if selected {
                                    painter.rect_stroke(
                                        rect,
                                        3.0,
                                        egui::Stroke::new(2.0, egui::Color32::WHITE),
                                    );
                                }
                                let media_name = self
                                    .editor
                                    .project
                                    .media(clip.media_id)
                                    .map(|m| m.display_name().to_string())
                                    .unwrap_or_default();
                                painter.text(
                                    rect.left_center() + egui::vec2(4.0, 0.0),
                                    egui::Align2::LEFT_CENTER,
                                    media_name,
                                    egui::FontId::proportional(11.0),
                                    egui::Color32::WHITE,
                                );

                                let response = ui.interact(
                                    rect,
                                    egui::Id::new(("clip", clip.id.0)),
                                    egui::Sense::click_and_drag(),
                                );
                                if response.clicked() {
                                    self.selected_clip = Some((*track_id, clip.id));
                                    self.selected_track = Some(*track_id);
                                }
                                if response.drag_started() {
                                    if let Some(pos) = response.interact_pointer_pos() {
                                        self.drag = Some(DragState {
                                            track: *track_id,
                                            clip: clip.id,
                                            orig_start: clip.timeline_start,
                                            pointer_start_x: pos.x,
                                            current_start: clip.timeline_start,
                                            current_track: *track_id,
                                        });
                                        self.selected_clip = Some((*track_id, clip.id));
                                    }
                                }
                                if response.dragged() {
                                    if let (Some(pos), Some(drag)) =
                                        (response.interact_pointer_pos(), self.drag)
                                    {
                                        if drag.clip == clip.id {
                                            let delta =
                                                (pos.x - drag.pointer_start_x) as f64 / pps as f64;
                                            let raw = (drag.orig_start + delta).max(0.0);
                                            // Vertical: track row under the pointer.
                                            let row_under = (((pos.y - origin.y - RULER_HEIGHT)
                                                / TRACK_HEIGHT)
                                                .floor() as i32)
                                                .clamp(0, tracks.len() as i32 - 1)
                                                as usize;
                                            let (candidate_track, _, candidate_kind) =
                                                tracks[row_under];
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
                                if response.drag_stopped() {
                                    if let Some(drag) = self.drag.take() {
                                        finished_drag = Some(drag);
                                    }
                                }
                            }
                        }

                        // Playhead.
                        let px = x_of(self.playhead);
                        painter.line_segment(
                            [
                                egui::pos2(px, origin.y),
                                egui::pos2(px, origin.y + total_height),
                            ],
                            egui::Stroke::new(1.5, egui::Color32::from_rgb(240, 80, 80)),
                        );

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
                    self.editor =
                        Editor::new(Project::new(self.np_name.clone(), w, h, self.np_fps));
                    self.project_path = None;
                    self.selected_clip = None;
                    self.playhead = 0.0;
                    self.preview = PreviewCache::default();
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
        // Playback clock.
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f64();
        self.last_tick = now;
        if self.playing {
            self.playhead += dt;
            let duration = self.editor.project.duration();
            if self.playhead >= duration {
                self.playhead = duration;
                self.playing = false;
            }
            ctx.request_repaint();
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
        self.handle_keys(ctx);

        self.top_bar(ctx);
        self.media_bin(ctx);
        self.properties(ctx);
        egui::TopBottomPanel::bottom("timeline_panel")
            .default_height(360.0)
            .show(ctx, |ui| {
                self.timeline(ui);
            });
        egui::CentralPanel::default().show(ctx, |ui| {
            self.preview(ui);
        });
        self.new_project_dialog(ctx);
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("video-edit-studio")
            .with_inner_size([1400.0, 900.0]),
        ..Default::default()
    };
    eframe::run_native(
        "video-edit-studio",
        options,
        Box::new(|cc| {
            install_japanese_font(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    )
}
