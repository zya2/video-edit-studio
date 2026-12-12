//! In-process telop text renderer (Phase 5).
//!
//! Replaces the ffmpeg `drawtext` pipeline: fontdb enumerates system
//! fonts plus plugin fonts from the `fonts/` folder next to the
//! executable (see [`plugin_font_dirs`]; v0.6.0 font-pack support),
//! ab_glyph rasterises glyph coverage, and this module does
//! layout (measured wrapping with kinsoku, tracking, line spacing,
//! alignment, vertical writing, ruby), styling (gradient fill,
//! multi-layer outlines via distance-transform dilation, blurred
//! shadow, rounded background box) and per-character animation
//! frame sequences. Output is still a cached transparent PNG (or a
//! PNG sequence) composited by the existing graph; see
//! [`crate::text`] for the cache/plan-facing API.
//!
//! Pipeline: resolve a primary face (plus a Japanese fallback face
//! for glyphs the primary lacks) → lay out placed glyphs in a tight
//! content box → rasterise glyph coverage into an alpha mask →
//! dilate the mask with an exact Euclidean distance transform for
//! synthetic bold / outline layers / shadow silhouette → composite
//! background, shadow, outlines (outermost first) and fill in
//! premultiplied space. The block carries symmetric margins for
//! outline, shadow, background padding and animation travel, so the
//! block centre stays the text centre (the graph anchors by centre).

use crate::MediaError;
use ab_glyph::{point, Font, FontVec, ScaleFont};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use ves_core::{TextAlign, TextAnimKind, TextProps};

/// Japanese-preferred fallback families, in order, used when
/// `font_family` is empty (and as the glyph-fallback face).
const JP_FALLBACK_FAMILIES: &[&str] = &[
    "Yu Gothic",
    "YuGothic",
    "Meiryo",
    "MS Gothic",
    "Noto Sans CJK JP",
    "Noto Sans JP",
    "Hiragino Sans",
    "DejaVu Sans",
];

/// Characters that must not start a line (kinsoku): closing
/// punctuation and brackets, small kana, prolonged sound mark, etc.
/// When wrapping would put one at a line head it is pulled onto the
/// end of the previous line instead (slight overflow, standard
/// practice). Carried over from the drawtext-era wrapper.
const NO_LINE_START: &str =
    "、。）」』】〕〉》・ー…‥？！?!:;：；,.％%)]}ぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶ";
/// Characters that must not end a line: opening brackets are pushed
/// to the next line together with what follows.
const NO_LINE_END: &str = "（「『【〔〈《([{";

// ---------- font database ----------

/// One rasterised glyph: coverage tile plus its offset from the pen
/// origin (x) / baseline (y).
struct GlyphTile {
    w: u32,
    h: u32,
    left: f32,
    top: f32,
    cov: Vec<f32>,
}

/// A font face loaded into memory (owned bytes), with a glyph-tile
/// cache shared across frames of an animation sequence.
pub(crate) struct LoadedFace {
    family: String,
    weight: u16,
    style: fontdb::Style,
    /// Identity for cache keys: post-script name, source, index.
    desc: String,
    font: FontVec,
    upem: f32,
    /// ascent / units-per-em (≈0.8–0.9 for Japanese fonts).
    ascent_ratio: f64,
    tiles: Mutex<HashMap<(char, u32), Arc<GlyphTile>>>,
}

impl LoadedFace {
    /// ab_glyph's `PxScale` is the ascent–descent height, not the em
    /// size; convert so `size` means em pixels (a full-width glyph
    /// then advances ≈ `size`).
    fn px_scale(&self, size: f64) -> f32 {
        (size as f32) * self.font.height_unscaled() / self.upem
    }

    fn has_glyph(&self, c: char) -> bool {
        c.is_whitespace() || self.font.glyph_id(c).0 != 0
    }

    fn advance(&self, c: char, size: f64) -> f64 {
        let scaled = self.font.as_scaled(self.px_scale(size));
        scaled.h_advance(scaled.glyph_id(c)) as f64
    }

    fn tile(&self, c: char, size: f64) -> Option<Arc<GlyphTile>> {
        let key = (c, (size * 64.0).round() as u32);
        if let Some(tile) = self.tiles.lock().unwrap().get(&key) {
            return Some(tile.clone());
        }
        let glyph = self
            .font
            .glyph_id(c)
            .with_scale_and_position(self.px_scale(size), point(0.0, 0.0));
        let outlined = self.font.outline_glyph(glyph)?;
        let bounds = outlined.px_bounds();
        let w = bounds.width().max(0.0) as u32;
        let h = bounds.height().max(0.0) as u32;
        if w == 0 || h == 0 {
            return None;
        }
        let mut cov = vec![0.0f32; (w * h) as usize];
        outlined.draw(|x, y, c| {
            if x < w && y < h {
                cov[(y * w + x) as usize] = c.clamp(0.0, 1.0);
            }
        });
        let tile = Arc::new(GlyphTile {
            w,
            h,
            left: bounds.min.x,
            top: bounds.min.y,
            cov,
        });
        self.tiles.lock().unwrap().insert(key, tile.clone());
        Some(tile)
    }
}

/// One font family for the UI picker. `plugin` marks families that
/// come from a plugin `fonts/` folder (shown with a ★ and grouped
/// first); `name` is always the real family name that gets saved
/// into the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFamilyInfo {
    pub name: String,
    pub plugin: bool,
}

/// What a font (re)load found in the plugin folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontReloadReport {
    /// Plugin folders that were scanned, in priority order.
    pub dirs: Vec<PathBuf>,
    /// `.ttf` / `.otf` / `.ttc` files found under `dirs`.
    pub scanned_files: usize,
    /// Of those, files that yielded at least one usable face
    /// (broken / empty files are skipped, never fatal).
    pub loaded_files: usize,
    /// Faces registered from plugin files (a `.ttc` has several).
    pub plugin_faces: usize,
    /// Distinct primary family names among the plugin faces.
    pub plugin_families: usize,
}

/// Plugin font folders, in priority order (earlier wins when two
/// folders provide the same family):
///
/// 1. `$VES_FONTS_DIR` when set — the folder itself is scanned
///    (font files directly inside it count); for tests/screenshots.
/// 2. `fonts/` next to the executable — the normal font-pack
///    location: unzip a pack and drop its `fonts` folder beside
///    the exe.
/// 3. `fonts/` under the current directory — development runs.
///
/// The same folder reached two ways (exe dir == cwd, symlinks, …)
/// is listed once. Missing folders are fine; they scan as empty.
pub(crate) fn plugin_font_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(env_dir) = std::env::var_os("VES_FONTS_DIR").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(env_dir));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.join("fonts"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("fonts"));
    }
    let mut seen: HashSet<PathBuf> = HashSet::new();
    dirs.retain(|dir| seen.insert(dedupe_key(dir)));
    dirs
}

/// The primary plugin folder — the one the "fontsフォルダを開く"
/// button creates/opens (`$VES_FONTS_DIR` when set, else `fonts/`
/// next to the executable).
pub(crate) fn fonts_dir() -> PathBuf {
    plugin_font_dirs()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("fonts"))
}

/// Canonical form for duplicate detection, tolerating a not-yet
/// existing final component (canonicalise the parent instead).
fn dedupe_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|canon| canon.join(name))
            .unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    }
}

/// Recursive scan for plugin font files (`.ttf` / `.otf` / `.ttc`,
/// case-insensitive) under `dirs`. Deterministic order: folders in
/// the given priority order, entries sorted within each folder.
/// The same file reached twice (duplicate folders, symlinks) is
/// returned once. Unreadable / missing folders and entries are
/// skipped; symlink loops and pathological trees are bounded by a
/// visited-folder set, a depth cap and a file cap, so a stray
/// `fonts` folder can never hang startup.
pub(crate) fn collect_plugin_font_files(dirs: &[PathBuf]) -> Vec<PathBuf> {
    const MAX_DEPTH: usize = 32;
    const MAX_FILES: usize = 16_384;
    fn walk(
        dir: &Path,
        depth: usize,
        out: &mut Vec<PathBuf>,
        seen_files: &mut HashSet<PathBuf>,
        seen_dirs: &mut HashSet<PathBuf>,
    ) {
        if depth > MAX_DEPTH || out.len() >= MAX_FILES {
            return;
        }
        if !seen_dirs.insert(dedupe_key(dir)) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if out.len() >= MAX_FILES {
                return;
            }
            // `metadata` follows symlinks; broken links are skipped.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                walk(&path, depth + 1, out, seen_files, seen_dirs);
            } else if meta.is_file() {
                let is_font = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("ttf")
                            || ext.eq_ignore_ascii_case("otf")
                            || ext.eq_ignore_ascii_case("ttc")
                    });
                if is_font && seen_files.insert(dedupe_key(&path)) {
                    out.push(path);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut seen_files = HashSet::new();
    let mut seen_dirs = HashSet::new();
    for dir in dirs {
        walk(dir, 0, &mut out, &mut seen_files, &mut seen_dirs);
    }
    out
}

struct FontDb {
    db: fontdb::Database,
    faces: Mutex<HashMap<fontdb::ID, Option<Arc<LoadedFace>>>>,
    /// Faces that came from plugin folders.
    plugin_ids: HashSet<fontdb::ID>,
    dirs: Vec<PathBuf>,
    scanned_files: usize,
    loaded_files: usize,
}

/// Builds a font DB: plugin fonts first (so a font pack wins over
/// a same-named system family), then system fonts. Broken plugin
/// files are skipped — fontdb already ignores unparseable faces,
/// and the `catch_unwind` belt keeps even a parser panic on a
/// malformed file from taking the app down.
fn build_font_db(load_system: bool, dirs: &[PathBuf]) -> FontDb {
    let files = collect_plugin_font_files(dirs);
    let mut db = fontdb::Database::new();
    let mut plugin_ids = HashSet::new();
    let mut loaded_files = 0usize;
    for file in &files {
        let source = fontdb::Source::File(file.clone());
        let ids =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| db.load_font_source(source)));
        if let Ok(ids) = ids {
            if !ids.is_empty() {
                loaded_files += 1;
                plugin_ids.extend(ids);
            }
        }
    }
    if load_system {
        db.load_system_fonts();
    }
    FontDb {
        db,
        faces: Mutex::new(HashMap::new()),
        plugin_ids,
        dirs: dirs.to_vec(),
        scanned_files: files.len(),
        loaded_files,
    }
}

/// The live font DB cell, swapped wholesale on reload. Renders in
/// flight keep the `Arc` they started with.
fn font_db_cell() -> &'static RwLock<Arc<FontDb>> {
    static DB: OnceLock<RwLock<Arc<FontDb>>> = OnceLock::new();
    DB.get_or_init(|| RwLock::new(Arc::new(build_font_db(true, &plugin_font_dirs()))))
}

fn font_db() -> Arc<FontDb> {
    font_db_cell()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Bumped on every reload; part of the telop PNG cache key (see
/// `crate::text`), so cached renders from the old font set are
/// never reused after fonts are added/removed/replaced.
static FONT_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn font_generation() -> u64 {
    FONT_GENERATION.load(Ordering::Relaxed)
}

/// Rebuilds the font DB from the plugin folders + system fonts
/// without restarting, and invalidates telop PNG caches via the
/// generation counter.
pub(crate) fn reload_font_db() -> FontReloadReport {
    let fresh = Arc::new(build_font_db(true, &plugin_font_dirs()));
    let report = fresh.report();
    *font_db_cell()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = fresh;
    FONT_GENERATION.fetch_add(1, Ordering::Relaxed);
    report
}

impl FontDb {
    fn report(&self) -> FontReloadReport {
        FontReloadReport {
            dirs: self.dirs.clone(),
            scanned_files: self.scanned_files,
            loaded_files: self.loaded_files,
            plugin_faces: self.plugin_ids.len(),
            plugin_families: self
                .families_detailed()
                .iter()
                .filter(|family| family.plugin)
                .count(),
        }
    }

    /// All families (primary name per face), deduplicated, plugin
    /// families first, each group sorted by name. A family present
    /// both as plugin and system counts as plugin.
    fn families_detailed(&self) -> Vec<FontFamilyInfo> {
        let mut by_name: HashMap<String, bool> = HashMap::new();
        for face in self.db.faces() {
            if let Some((name, _)) = face.families.first() {
                let plugin = by_name.entry(name.clone()).or_insert(false);
                *plugin = *plugin || self.plugin_ids.contains(&face.id);
            }
        }
        let mut families: Vec<FontFamilyInfo> = by_name
            .into_iter()
            .map(|(name, plugin)| FontFamilyInfo { name, plugin })
            .collect();
        families.sort_by(|a, b| (!a.plugin, &a.name).cmp(&(!b.plugin, &b.name)));
        families
    }

    /// Whether any plugin face carries `family` (matched against
    /// every localized family name, case-insensitively, like
    /// [`list_font_weights`]).
    fn is_plugin_family(&self, family: &str) -> bool {
        self.db.faces().any(|face| {
            self.plugin_ids.contains(&face.id)
                && face
                    .families
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(family))
        })
    }

    fn query(&self, families: &[&str], weight: u16, italic: bool) -> Option<fontdb::ID> {
        let fams: Vec<fontdb::Family> = families.iter().map(|f| fontdb::Family::Name(f)).collect();
        self.db.query(&fontdb::Query {
            families: &fams,
            weight: fontdb::Weight(weight.clamp(100, 900)),
            style: if italic {
                fontdb::Style::Italic
            } else {
                fontdb::Style::Normal
            },
            ..Default::default()
        })
    }

    fn load(&self, id: fontdb::ID) -> Option<Arc<LoadedFace>> {
        if let Some(cached) = self.faces.lock().unwrap().get(&id) {
            return cached.clone();
        }
        let loaded = self.load_uncached(id);
        self.faces.lock().unwrap().insert(id, loaded.clone());
        loaded
    }

    fn load_uncached(&self, id: fontdb::ID) -> Option<Arc<LoadedFace>> {
        let info = self.db.face(id)?.clone();
        // Copy the font bytes out (TTC files included); the face is
        // cached for the process lifetime, so this happens once.
        let font = self.db.with_face_data(id, |data, index| {
            FontVec::try_from_vec_and_index(data.to_vec(), index).ok()
        })??;
        let upem = font.units_per_em().filter(|u| *u > 0.0).unwrap_or(1000.0);
        let source_desc = match &info.source {
            fontdb::Source::File(path) => path.to_string_lossy().into_owned(),
            fontdb::Source::SharedFile(path, _) => path.to_string_lossy().into_owned(),
            fontdb::Source::Binary(_) => "binary".to_string(),
        };
        // File stamp (size + mtime) so replacing a font file in
        // place — e.g. swapping a font pack between runs — changes
        // the cache key instead of reusing a stale telop PNG.
        let stamp = match &info.source {
            fontdb::Source::File(path) | fontdb::Source::SharedFile(path, _) => {
                std::fs::metadata(path)
                    .map(|meta| {
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        format!("{}:{mtime}", meta.len())
                    })
                    .unwrap_or_default()
            }
            fontdb::Source::Binary(_) => String::new(),
        };
        Some(Arc::new(LoadedFace {
            family: info
                .families
                .first()
                .map(|(name, _)| name.clone())
                .unwrap_or_default(),
            weight: info.weight.0,
            style: info.style,
            desc: format!(
                "{}|{}|{}|{}|{:?}|{}",
                info.post_script_name, source_desc, info.index, info.weight.0, info.style, stamp
            ),
            ascent_ratio: (font.ascent_unscaled() / upem) as f64,
            font,
            upem,
            tiles: Mutex::new(HashMap::new()),
        }))
    }
}

/// The faces a style resolves to, plus synthesis flags and a
/// human-readable label. `primary: None` means no usable font at
/// all — layout falls back to estimated widths and rendering
/// returns an error instead of a silent blank.
pub(crate) struct Resolved {
    pub(crate) primary: Option<Arc<LoadedFace>>,
    fallback: Option<Arc<LoadedFace>>,
    pub(crate) label: String,
    /// Resolved-face identity for cache keys.
    pub(crate) face_key: String,
    synth_bold: bool,
    synth_italic: bool,
    ascent_ratio: f64,
}

impl Resolved {
    /// Face to draw `c` with: primary if it has the glyph, else the
    /// Japanese fallback, else primary again (`.notdef` tofu box —
    /// visible, never silently dropped).
    fn face_for(&self, c: char) -> Option<&Arc<LoadedFace>> {
        if let Some(p) = &self.primary {
            if p.has_glyph(c) {
                return Some(p);
            }
            if let Some(f) = &self.fallback {
                if f.has_glyph(c) {
                    return Some(f);
                }
            }
            return Some(p);
        }
        self.fallback.as_ref()
    }

    fn advance(&self, c: char, size: f64) -> f64 {
        match self.face_for(c) {
            Some(face) => face.advance(c, size),
            None => char_width_factor(c) * size,
        }
    }
}

pub(crate) fn resolve(props: &TextProps) -> Resolved {
    let fdb = font_db();
    let weight = props.font_weight.clamp(100, 900);
    let specified = props.font_family.trim();
    let mut missing_specified = false;
    let mut primary_id = None;
    if !specified.is_empty() {
        primary_id = fdb.query(&[specified], weight, props.italic);
        missing_specified = primary_id.is_none();
    }
    if primary_id.is_none() {
        primary_id = fdb.query(JP_FALLBACK_FAMILIES, weight, props.italic);
    }
    if primary_id.is_none() {
        // No preferred family exists: take the closest-weight face
        // of whatever is installed rather than failing outright.
        primary_id = fdb
            .db
            .faces()
            .min_by_key(|face| {
                (
                    (face.weight.0 as i32 - weight as i32).abs(),
                    face.families.first().map(|(n, _)| n.clone()),
                )
            })
            .map(|face| face.id);
    }
    let fallback_id = fdb
        .query(JP_FALLBACK_FAMILIES, weight, props.italic)
        .or(primary_id);
    let primary = primary_id.and_then(|id| fdb.load(id));
    let fallback = fallback_id.and_then(|id| fdb.load(id));
    // If the primary failed to load but the fallback works, use it.
    let (primary, fallback) = match (primary, fallback) {
        (None, Some(f)) => (Some(f.clone()), Some(f)),
        pair => pair,
    };

    let synth_bold = primary
        .as_ref()
        .is_some_and(|p| weight >= 600 && p.weight + 100 < weight);
    let synth_italic = props.italic
        && primary
            .as_ref()
            .is_some_and(|p| p.style == fontdb::Style::Normal);
    let ascent_ratio = primary
        .as_ref()
        .map(|p| p.ascent_ratio.clamp(0.65, 0.95))
        .unwrap_or(0.8);
    let label = match &primary {
        None => "フォントが見つかりません".to_string(),
        Some(p) => {
            let mut label = if missing_specified {
                format!(
                    "「{specified}」が見つかりません（{} ({}) で代替）",
                    p.family, p.weight
                )
            } else {
                format!("{} ({})", p.family, p.weight)
            };
            if synth_bold {
                label.push_str("・合成太字");
            }
            if synth_italic {
                label.push_str("・合成斜体");
            }
            label
        }
    };
    let face_key = format!(
        "{}#{}#bold{}#italic{}",
        primary.as_ref().map(|p| p.desc.as_str()).unwrap_or("none"),
        fallback.as_ref().map(|f| f.desc.as_str()).unwrap_or("none"),
        synth_bold,
        synth_italic
    );
    Resolved {
        primary,
        fallback,
        label,
        face_key,
        synth_bold,
        synth_italic,
        ascent_ratio,
    }
}

/// All font families (primary name per face), sorted,
/// deduplicated — plugin and system families together.
pub(crate) fn list_font_families() -> Vec<String> {
    let mut names: Vec<String> = font_db()
        .families_detailed()
        .into_iter()
        .map(|family| family.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// All font families for the UI picker: plugin families first
/// (flagged), then system families, each group sorted.
pub(crate) fn list_font_families_detailed() -> Vec<FontFamilyInfo> {
    font_db().families_detailed()
}

/// Whether `family` is provided by a plugin `fonts/` folder.
pub(crate) fn is_plugin_font_family(family: &str) -> bool {
    font_db().is_plugin_family(family)
}

/// Weights available for `family` (matched against every localized
/// family name, case-insensitively), sorted, deduplicated.
pub(crate) fn list_font_weights(family: &str) -> Vec<u16> {
    let mut weights: Vec<u16> = font_db()
        .db
        .faces()
        .filter(|face| {
            face.families
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(family))
        })
        .map(|face| face.weight.0)
        .collect();
    weights.sort_unstable();
    weights.dedup();
    weights
}

/// Approximate glyph advance as a fraction of the font size; only
/// used for layout estimates when no font is available at all.
fn char_width_factor(c: char) -> f64 {
    let cp = c as u32;
    let wide = matches!(cp,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3040..=0x33FF | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1FAFF | 0x20000..=0x2FA1F
    );
    if wide {
        return 1.0;
    }
    match c {
        ' ' | '\t' => 0.30,
        'i' | 'l' | 'j' | '|' | '!' | ':' | ';' | '.' | ',' | '\'' | '`' => 0.32,
        'm' | 'w' => 0.85,
        'M' | 'W' => 0.95,
        'A'..='Z' => 0.72,
        '0'..='9' => 0.60,
        '(' | ')' | '[' | ']' | '{' | '}' | '-' | '/' | '\\' => 0.40,
        _ => 0.55,
    }
}

// ---------- ruby parsing ----------

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Segment {
    Text(String),
    Ruby { base: String, ruby: String },
}

/// Parses `｜親文字《ルビ》` ruby markup. The `｜` (or ASCII `|`)
/// only starts ruby when a well-formed `《…》` follows on the same
/// line; otherwise it stays literal text, as do stray `《》`.
pub(crate) fn parse_ruby(text: &str) -> Vec<Segment> {
    let chars: Vec<char> = text.chars().collect();
    let mut segments = Vec::new();
    let mut plain = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '｜' || chars[i] == '|' {
            if let Some((base, ruby, next)) = try_parse_ruby(&chars, i) {
                if !plain.is_empty() {
                    segments.push(Segment::Text(std::mem::take(&mut plain)));
                }
                segments.push(Segment::Ruby { base, ruby });
                i = next;
                continue;
            }
        }
        plain.push(chars[i]);
        i += 1;
    }
    if !plain.is_empty() {
        segments.push(Segment::Text(plain));
    }
    segments
}

/// At `chars[start]` = `｜`: reads base up to `《`, ruby up to `》`.
/// Both must be non-empty and newline-free.
fn try_parse_ruby(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let mut i = start + 1;
    let base_start = i;
    while i < chars.len() && chars[i] != '《' {
        if chars[i] == '\n' || chars[i] == '》' || chars[i] == '｜' {
            return None;
        }
        i += 1;
    }
    if i >= chars.len() || i == base_start {
        return None;
    }
    let base: String = chars[base_start..i].iter().collect();
    i += 1; // skip 《
    let ruby_start = i;
    while i < chars.len() && chars[i] != '》' {
        if chars[i] == '\n' || chars[i] == '《' {
            return None;
        }
        i += 1;
    }
    if i >= chars.len() || i == ruby_start {
        return None;
    }
    let ruby: String = chars[ruby_start..i].iter().collect();
    Some((base, ruby, i + 1))
}

/// Display character count (ruby readings excluded) — the count
/// per-character animation staggers over.
pub(crate) fn display_char_count(text: &str) -> usize {
    parse_ruby(text)
        .iter()
        .map(|seg| match seg {
            Segment::Text(s) => s.chars().filter(|c| *c != '\n').count(),
            Segment::Ruby { base, .. } => base.chars().count(),
        })
        .sum()
}

// ---------- layout ----------

/// One wrap unit: a single character, or a ruby group that must not
/// be split across lines/columns.
struct Unit {
    base: Vec<char>,
    ruby: Option<Vec<char>>,
    /// Horizontal extent (max of base / ruby widths).
    width: f64,
    /// Vertical extent (max of base / ruby stacked heights).
    height: f64,
    /// Animation index of the first base character.
    anim_start: usize,
}

impl Unit {
    fn first_char(&self) -> char {
        self.base.first().copied().unwrap_or(' ')
    }
    fn last_char(&self) -> char {
        self.base.last().copied().unwrap_or(' ')
    }
    fn is_space(&self) -> bool {
        self.ruby.is_none() && self.base.len() == 1 && self.base[0] == ' '
    }
}

/// A glyph positioned in content-box coordinates. `x`/`y` are the
/// pen origin / baseline; `center` is the rotation centre used for
/// vertical-writing rotated glyphs.
struct PlacedGlyph {
    ch: char,
    x: f64,
    y: f64,
    size: f64,
    rotate90: bool,
    center: (f64, f64),
    anim: usize,
}

pub(crate) struct Layout {
    pub(crate) block_w: u32,
    pub(crate) block_h: u32,
    content_w: f64,
    content_h: f64,
    origin_x: f64,
    origin_y: f64,
    /// Background box expansion beyond the content box (0 = no bg).
    bg_expand: f64,
    glyphs: Vec<PlacedGlyph>,
    /// Display characters (ruby excluded), for animation timing.
    pub(crate) char_count: usize,
    /// Any non-whitespace display character.
    pub(crate) has_text: bool,
    /// Wrapped line widths (horizontal) or column heights
    /// (vertical); exposed for tests.
    #[cfg_attr(not(test), allow(dead_code))]
    line_extents: Vec<f64>,
}

fn even_ceil(v: f64) -> u32 {
    let v = v.ceil() as i64;
    (((v + 1) / 2) * 2).max(2) as u32
}

/// Vertical cell height of one character: full-width characters get
/// a square cell; rotated Latin/digits advance along the column by
/// their horizontal advance.
fn vertical_cell_height(resolved: &Resolved, c: char, size: f64, tracking: f64) -> f64 {
    if c.is_ascii_graphic() {
        resolved.advance(c, size) + tracking
    } else {
        size + tracking
    }
}

fn measure_unit(
    resolved: &Resolved,
    base: Vec<char>,
    ruby: Option<Vec<char>>,
    font_size: f64,
    tracking: f64,
    anim_start: usize,
) -> Unit {
    let ruby_size = font_size * 0.5;
    let base_width: f64 = base
        .iter()
        .map(|c| resolved.advance(*c, font_size) + tracking)
        .sum::<f64>()
        - tracking;
    let base_height: f64 = base
        .iter()
        .map(|c| vertical_cell_height(resolved, *c, font_size, tracking))
        .sum::<f64>()
        - tracking;
    let (ruby_width, ruby_height) = match &ruby {
        Some(ruby) => (
            ruby.iter()
                .map(|c| resolved.advance(*c, ruby_size) + tracking * 0.5)
                .sum::<f64>()
                - tracking * 0.5,
            ruby.iter()
                .map(|c| vertical_cell_height(resolved, *c, ruby_size, tracking * 0.5))
                .sum::<f64>()
                - tracking * 0.5,
        ),
        None => (0.0, 0.0),
    };
    Unit {
        width: base_width.max(ruby_width).max(0.0),
        height: base_height.max(ruby_height).max(0.0),
        base,
        ruby,
        anim_start,
    }
}

/// Splits the text into paragraphs of wrap units (explicit newlines
/// preserved; an empty paragraph stays an empty line/column).
fn build_paragraphs(props: &TextProps, resolved: &Resolved, font_size: f64) -> Vec<Vec<Unit>> {
    let mut paragraphs: Vec<Vec<Unit>> = vec![Vec::new()];
    let mut anim = 0usize;
    for segment in parse_ruby(&props.text) {
        match segment {
            Segment::Text(s) => {
                for c in s.chars() {
                    if c == '\n' {
                        paragraphs.push(Vec::new());
                    } else {
                        paragraphs.last_mut().unwrap().push(measure_unit(
                            resolved,
                            vec![c],
                            None,
                            font_size,
                            props.tracking,
                            anim,
                        ));
                        anim += 1;
                    }
                }
            }
            Segment::Ruby { base, ruby } => {
                let base_chars: Vec<char> = base.chars().collect();
                let n = base_chars.len();
                paragraphs.last_mut().unwrap().push(measure_unit(
                    resolved,
                    base_chars,
                    Some(ruby.chars().collect()),
                    font_size,
                    props.tracking,
                    anim,
                ));
                anim += n;
            }
        }
    }
    paragraphs
}

/// Greedy measured wrapping of one paragraph. `extent` picks the
/// unit size along the writing direction. Kinsoku: a prohibited
/// line-head character is pulled onto the current line; an opening
/// bracket at a line end moves to the next line. Horizontal Latin
/// text prefers breaking at a space in the line's latter half.
fn wrap_paragraph(units: Vec<Unit>, budget: f64, tracking: f64, vertical: bool) -> Vec<Vec<Unit>> {
    let extent = |u: &Unit| if vertical { u.height } else { u.width };
    let line_extent = |slice: &[Unit]| -> f64 {
        if slice.is_empty() {
            0.0
        } else {
            slice.iter().map(&extent).sum::<f64>() + tracking * (slice.len() - 1) as f64
        }
    };
    let mut lines: Vec<Vec<Unit>> = Vec::new();
    let mut rest = units;
    loop {
        // Spaces at a line head were break points; drop them
        // (horizontal only — a vertical space is a blank cell).
        if !vertical {
            while rest.first().is_some_and(|u| u.is_space()) {
                rest.remove(0);
            }
        }
        if rest.is_empty() {
            break;
        }
        // Greedily take units while they fit.
        let mut end = 0usize;
        let mut width = 0.0f64;
        while end < rest.len() {
            let add = extent(&rest[end]) + if end > 0 { tracking } else { 0.0 };
            if width + add > budget {
                break;
            }
            width += add;
            end += 1;
        }
        if end >= rest.len() {
            lines.push(trim_trailing_spaces(rest, vertical));
            break;
        }
        if end == 0 {
            end = 1; // single unit wider than the budget: take it alone
        }
        if NO_LINE_START.contains(rest[end].first_char()) {
            while end < rest.len() && NO_LINE_START.contains(rest[end].first_char()) {
                end += 1;
            }
            let tail = rest.split_off(end);
            lines.push(trim_trailing_spaces(rest, vertical));
            rest = tail;
            continue;
        }
        // Latin word wrap at a space in the latter half.
        if !vertical && !rest[end].is_space() {
            if let Some(space) = (0..end).rev().find(|&i| rest[i].is_space()) {
                if space > 0 && line_extent(&rest[..space]) >= budget * 0.5 {
                    let tail = rest.split_off(space + 1);
                    let line: Vec<Unit> = rest.drain(..space).collect();
                    lines.push(line);
                    rest = tail;
                    continue;
                }
            }
        }
        if end > 1 && NO_LINE_END.contains(rest[end - 1].last_char()) {
            end -= 1;
        }
        let tail = rest.split_off(end);
        lines.push(trim_trailing_spaces(rest, vertical));
        rest = tail;
    }
    if lines.is_empty() {
        lines.push(Vec::new());
    }
    lines
}

fn trim_trailing_spaces(mut units: Vec<Unit>, vertical: bool) -> Vec<Unit> {
    if !vertical {
        while units.last().is_some_and(|u| u.is_space()) {
            units.pop();
        }
    }
    units
}

/// Characters drawn rotated 90° clockwise in vertical writing:
/// Latin/digits, the prolonged sound mark, brackets, leaders.
fn vertical_rotated(c: char) -> bool {
    c.is_ascii_graphic()
        || matches!(
            c,
            'ー' | '－'
                | '―'
                | '…'
                | '‥'
                | '〜'
                | '～'
                | '「'
                | '」'
                | '『'
                | '』'
                | '（'
                | '）'
                | '\u{3010}'
                | '\u{3011}'
                | '〔'
                | '〕'
                | '〈'
                | '〉'
                | '《'
                | '》'
                | '｜'
        )
}

/// Lays out the text for a canvas: tight content box plus symmetric
/// margins (outline, shadow, background, animation travel), even
/// block dimensions, content centred in the block.
pub(crate) fn layout(
    props: &TextProps,
    canvas_w: u32,
    canvas_h: u32,
    resolved: &Resolved,
) -> Layout {
    let font_size = props.font_size.max(1.0);
    let tracking = props.tracking;
    let paragraphs = build_paragraphs(props, resolved, font_size);
    let char_count: usize = paragraphs
        .iter()
        .flat_map(|p| p.iter())
        .map(|u| u.base.len())
        .sum();
    let has_text = paragraphs
        .iter()
        .flat_map(|p| p.iter())
        .any(|u| u.base.iter().any(|c| !c.is_whitespace()));
    let any_ruby = paragraphs
        .iter()
        .flat_map(|p| p.iter())
        .any(|u| u.ruby.is_some());
    let ruby_size = font_size * 0.5;

    let budget = if props.vertical {
        (canvas_h as f64 * crate::text::DEFAULT_WRAP_RATIO).max(font_size)
    } else {
        (canvas_w as f64 * crate::text::DEFAULT_WRAP_RATIO).max(font_size)
    };
    let mut lines: Vec<Vec<Unit>> = Vec::new();
    for paragraph in paragraphs {
        lines.extend(wrap_paragraph(paragraph, budget, tracking, props.vertical));
    }

    let line_extent = |line: &[Unit]| -> f64 {
        if line.is_empty() {
            0.0
        } else if props.vertical {
            line.iter().map(|u| u.height).sum::<f64>() + tracking * (line.len() - 1) as f64
        } else {
            line.iter().map(|u| u.width).sum::<f64>() + tracking * (line.len() - 1) as f64
        }
    };
    let line_extents: Vec<f64> = lines.iter().map(|l| line_extent(l)).collect();
    let ascent = resolved.ascent_ratio * font_size;
    let ruby_ascent = resolved.ascent_ratio * ruby_size;
    let line_spacing = props.line_spacing.clamp(0.5, 4.0);

    let mut glyphs: Vec<PlacedGlyph> = Vec::new();
    let (content_w, content_h);
    if !props.vertical {
        let ruby_reserve = if any_ruby { ruby_size * 1.15 } else { 0.0 };
        let mut pitch = font_size * line_spacing;
        if any_ruby {
            pitch = pitch.max(font_size + ruby_reserve);
        }
        content_w = line_extents.iter().copied().fold(font_size, f64::max);
        content_h = ruby_reserve + font_size + pitch * (lines.len() - 1) as f64;
        for (i, line) in lines.iter().enumerate() {
            let base_top = ruby_reserve + pitch * i as f64;
            let baseline = base_top + ascent;
            let align_offset = match props.align {
                TextAlign::Left => 0.0,
                TextAlign::Center => (content_w - line_extents[i]) / 2.0,
                TextAlign::Right => content_w - line_extents[i],
            };
            let mut pen = align_offset;
            for unit in line {
                place_unit_horizontal(
                    &mut glyphs,
                    unit,
                    resolved,
                    props,
                    pen,
                    baseline,
                    base_top,
                    ruby_ascent,
                );
                pen += unit.width + tracking;
            }
        }
    } else {
        let col_w = font_size + if any_ruby { ruby_size * 1.05 } else { 0.0 };
        let mut pitch = (font_size * line_spacing).max(font_size * 0.9);
        if any_ruby {
            pitch = pitch.max(col_w);
        }
        content_w = col_w + pitch * (lines.len() - 1) as f64;
        content_h = line_extents.iter().copied().fold(font_size, f64::max);
        for (j, line) in lines.iter().enumerate() {
            // Columns run right to left.
            let col_left = content_w - col_w - pitch * j as f64;
            let align_offset = match props.align {
                TextAlign::Left => 0.0,
                TextAlign::Center => (content_h - line_extents[j]) / 2.0,
                TextAlign::Right => content_h - line_extents[j],
            };
            let mut pen = align_offset;
            for unit in line {
                place_unit_vertical(
                    &mut glyphs,
                    unit,
                    resolved,
                    props,
                    col_left,
                    pen,
                    ascent,
                    ruby_ascent,
                );
                pen += unit.height + tracking;
            }
        }
    }

    // Symmetric margins so the block centre is the text centre even
    // with one-sided shadow/animation travel.
    let outline_total = props.total_outline_width();
    let bold_r = if resolved.synth_bold {
        font_size * 0.03
    } else {
        0.0
    };
    let bg_expand = if props.bg_enabled {
        props.bg_padding.max(0.0) + outline_total + bold_r
    } else {
        0.0
    };
    let base_margin = 2.0
        + outline_total
        + bold_r
        + if props.bg_enabled {
            props.bg_padding.max(0.0)
        } else {
            0.0
        };
    // Glyph ink spills outside the em content box: descenders
    // (and .notdef tofu boxes, 0.177em below the baseline in
    // DejaVu) hang below it, accented caps rise above the ascent,
    // and negative side bearings reach sideways. Allow for the
    // spill so outlines are not clipped at the block edge.
    let mut margin_x = base_margin + font_size * 0.1;
    let mut margin_y = base_margin + font_size * 0.25;
    if props.shadow_enabled {
        margin_x += props.shadow_offset_x.abs() + props.shadow_blur.max(0.0);
        margin_y += props.shadow_offset_y.abs() + props.shadow_blur.max(0.0);
    }
    if resolved.synth_italic {
        margin_x += font_size * 0.22;
    }
    match props.animation.kind {
        TextAnimKind::CharBounce => margin_y += font_size,
        TextAnimKind::Wave => margin_y += font_size * 0.15,
        _ => {}
    }
    let block_w = even_ceil(content_w + margin_x * 2.0);
    let block_h = even_ceil(content_h + margin_y * 2.0);
    Layout {
        block_w,
        block_h,
        content_w,
        content_h,
        origin_x: (block_w as f64 - content_w) / 2.0,
        origin_y: (block_h as f64 - content_h) / 2.0,
        bg_expand,
        glyphs,
        char_count,
        has_text,
        line_extents,
    }
}

/// Places one unit in horizontal writing: base characters on the
/// baseline, ruby centred (and spread to fill) above them. When the
/// ruby is wider than the base, the base spreads instead.
#[allow(clippy::too_many_arguments)]
fn place_unit_horizontal(
    glyphs: &mut Vec<PlacedGlyph>,
    unit: &Unit,
    resolved: &Resolved,
    props: &TextProps,
    pen: f64,
    baseline: f64,
    base_top: f64,
    ruby_ascent: f64,
) {
    let font_size = props.font_size.max(1.0);
    let tracking = props.tracking;
    let ruby_size = font_size * 0.5;
    let base_width: f64 = unit
        .base
        .iter()
        .map(|c| resolved.advance(*c, font_size) + tracking)
        .sum::<f64>()
        - tracking;
    let base_extra = if unit.width > base_width && !unit.base.is_empty() {
        ((unit.width - base_width) / unit.base.len() as f64).min(font_size)
    } else {
        0.0
    };
    let mut x = pen + base_extra / 2.0;
    for (k, c) in unit.base.iter().enumerate() {
        glyphs.push(PlacedGlyph {
            ch: *c,
            x,
            y: baseline,
            size: font_size,
            rotate90: false,
            center: (x, baseline),
            anim: unit.anim_start + k,
        });
        x += resolved.advance(*c, font_size) + tracking + base_extra;
    }
    if let Some(ruby) = &unit.ruby {
        let ruby_width: f64 = ruby
            .iter()
            .map(|c| resolved.advance(*c, ruby_size) + tracking * 0.5)
            .sum::<f64>()
            - tracking * 0.5;
        let ruby_extra = if unit.width > ruby_width && !ruby.is_empty() {
            ((unit.width - ruby_width) / ruby.len() as f64).min(ruby_size)
        } else {
            0.0
        };
        let ruby_baseline = base_top - ruby_size * 1.08 + ruby_ascent;
        let mut rx = pen
            + (unit.width - ruby_width - ruby_extra * ruby.len() as f64) / 2.0
            + ruby_extra / 2.0;
        for c in ruby {
            glyphs.push(PlacedGlyph {
                ch: *c,
                x: rx,
                y: ruby_baseline,
                size: ruby_size,
                rotate90: false,
                center: (rx, ruby_baseline),
                anim: unit.anim_start,
            });
            rx += resolved.advance(*c, ruby_size) + tracking * 0.5 + ruby_extra;
        }
    }
}

/// Places one unit in vertical writing: base characters stacked
/// top→bottom in the column, ruby stacked to their right. Latin,
/// digits, brackets and the prolonged sound mark rotate 90°;
/// 、。 move to the cell's top-right.
#[allow(clippy::too_many_arguments)]
fn place_unit_vertical(
    glyphs: &mut Vec<PlacedGlyph>,
    unit: &Unit,
    resolved: &Resolved,
    props: &TextProps,
    col_left: f64,
    pen: f64,
    ascent: f64,
    ruby_ascent: f64,
) {
    let font_size = props.font_size.max(1.0);
    let tracking = props.tracking;
    let ruby_size = font_size * 0.5;
    let base_height: f64 = unit
        .base
        .iter()
        .map(|c| vertical_cell_height(resolved, *c, font_size, tracking))
        .sum::<f64>()
        - tracking;
    let base_extra = if unit.height > base_height && !unit.base.is_empty() {
        ((unit.height - base_height) / unit.base.len() as f64).min(font_size)
    } else {
        0.0
    };
    let base_center_x = col_left + font_size / 2.0;
    let mut y = pen + base_extra / 2.0;
    for (k, c) in unit.base.iter().enumerate() {
        let cell_h = vertical_cell_height(resolved, *c, font_size, tracking) - tracking;
        place_vertical_char(
            glyphs,
            *c,
            base_center_x,
            y,
            cell_h,
            font_size,
            ascent,
            resolved,
            unit.anim_start + k,
        );
        y += cell_h + tracking + base_extra;
    }
    if let Some(ruby) = &unit.ruby {
        let ruby_height: f64 = ruby
            .iter()
            .map(|c| vertical_cell_height(resolved, *c, ruby_size, tracking * 0.5))
            .sum::<f64>()
            - tracking * 0.5;
        let ruby_extra = if unit.height > ruby_height && !ruby.is_empty() {
            ((unit.height - ruby_height) / ruby.len() as f64).min(ruby_size)
        } else {
            0.0
        };
        let ruby_center_x = col_left + font_size + ruby_size * 0.55;
        let mut ry = pen + ruby_extra / 2.0;
        for c in ruby {
            let cell_h =
                vertical_cell_height(resolved, *c, ruby_size, tracking * 0.5) - tracking * 0.5;
            place_vertical_char(
                glyphs,
                *c,
                ruby_center_x,
                ry,
                cell_h,
                ruby_size,
                ruby_ascent,
                resolved,
                unit.anim_start,
            );
            ry += cell_h + tracking * 0.5 + ruby_extra;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn place_vertical_char(
    glyphs: &mut Vec<PlacedGlyph>,
    c: char,
    center_x: f64,
    cell_top: f64,
    cell_h: f64,
    size: f64,
    ascent: f64,
    resolved: &Resolved,
    anim: usize,
) {
    let advance = resolved.advance(c, size);
    let x = center_x - advance / 2.0;
    if vertical_rotated(c) {
        glyphs.push(PlacedGlyph {
            ch: c,
            x,
            y: cell_top + cell_h / 2.0 + (ascent - size / 2.0),
            size,
            rotate90: true,
            center: (center_x, cell_top + cell_h / 2.0),
            anim,
        });
    } else {
        // 、。 and friends sit at the top-right of their cell.
        let (dx, dy) = if matches!(c, '、' | '。' | '，' | '．') {
            (size * 0.32, -size * 0.5)
        } else {
            (0.0, 0.0)
        };
        glyphs.push(PlacedGlyph {
            ch: c,
            x: x + dx,
            y: cell_top + ascent + dy,
            size,
            rotate90: false,
            center: (center_x, cell_top + cell_h / 2.0),
            anim,
        });
    }
}

// ---------- animation ----------

/// What moment of the animation to render: the settled final state
/// (stills / UI preview) or a time in seconds into the sequence.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AnimState {
    Final,
    At(f64),
}

fn ease_out_bounce(p: f64) -> f64 {
    let n1 = 7.5625;
    let d1 = 2.75;
    if p < 1.0 / d1 {
        n1 * p * p
    } else if p < 2.0 / d1 {
        let p = p - 1.5 / d1;
        n1 * p * p + 0.75
    } else if p < 2.5 / d1 {
        let p = p - 2.25 / d1;
        n1 * p * p + 0.9375
    } else {
        let p = p - 2.625 / d1;
        n1 * p * p + 0.984375
    }
}

/// (alpha multiplier, vertical offset in px) for character `index`.
fn glyph_anim(props: &TextProps, index: usize, state: AnimState) -> (f64, f64) {
    let anim = &props.animation;
    let t = match state {
        AnimState::Final => return (1.0, 0.0),
        AnimState::At(t) => t,
    };
    let font_size = props.font_size.max(1.0);
    let start = anim.stagger.max(0.0) * index as f64;
    match anim.kind {
        TextAnimKind::None => (1.0, 0.0),
        TextAnimKind::Typewriter => {
            if t >= start {
                (1.0, 0.0)
            } else {
                (0.0, 0.0)
            }
        }
        TextAnimKind::CharFade => {
            let p = ((t - start) / anim.duration.max(0.01)).clamp(0.0, 1.0);
            (p, 0.0)
        }
        TextAnimKind::CharBounce => {
            if t < start {
                return (0.0, 0.0);
            }
            let p = ((t - start) / anim.duration.max(0.01)).clamp(0.0, 1.0);
            (1.0, -font_size * (1.0 - ease_out_bounce(p)))
        }
        TextAnimKind::Wave => {
            let period = anim.duration.max(0.1);
            let phase = std::f64::consts::TAU * (t - start) / period;
            (1.0, font_size * 0.15 * phase.sin())
        }
    }
}

// ---------- mask operations ----------

/// Splat one coverage sample at continuous coordinates (pixel
/// centres at i+0.5) with bilinear weights, alpha-over combined.
fn splat(mask: &mut [f32], w: u32, h: u32, px: f64, py: f64, cov: f32) {
    if cov <= 0.0 {
        return;
    }
    let fx = px - 0.5;
    let fy = py - 0.5;
    let x0 = fx.floor() as i64;
    let y0 = fy.floor() as i64;
    let tx = (fx - x0 as f64) as f32;
    let ty = (fy - y0 as f64) as f32;
    for (dx, wx) in [(0i64, 1.0 - tx), (1, tx)] {
        for (dy, wy) in [(0i64, 1.0 - ty), (1, ty)] {
            let (x, y) = (x0 + dx, y0 + dy);
            if x >= 0 && y >= 0 && x < w as i64 && y < h as i64 {
                let idx = (y as u32 * w + x as u32) as usize;
                // Additive (convolution), not alpha-over: bilinear
                // weights of neighbouring source pixels must sum to
                // full coverage in glyph interiors.
                mask[idx] = (mask[idx] + cov * wx * wy).min(1.0);
            }
        }
    }
}

/// 1D squared distance transform (Felzenszwalb).
fn edt_1d(f: &[f64]) -> Vec<f64> {
    let n = f.len();
    let mut d = vec![0.0f64; n];
    if n == 0 {
        return d;
    }
    let mut v = vec![0usize; n]; // parabola locations
    let mut z = vec![0.0f64; n + 1]; // parabola boundaries
    let mut k = 0usize;
    v[0] = 0;
    z[0] = f64::NEG_INFINITY;
    z[1] = f64::INFINITY;
    for q in 1..n {
        let mut s = ((f[q] + (q * q) as f64) - (f[v[k]] + (v[k] * v[k]) as f64))
            / (2.0 * q as f64 - 2.0 * v[k] as f64);
        while s <= z[k] {
            k -= 1;
            s = ((f[q] + (q * q) as f64) - (f[v[k]] + (v[k] * v[k]) as f64))
                / (2.0 * q as f64 - 2.0 * v[k] as f64);
        }
        k += 1;
        v[k] = q;
        z[k] = s;
        z[k + 1] = f64::INFINITY;
    }
    let mut k = 0usize;
    for q in 0..n {
        while z[k + 1] < q as f64 {
            k += 1;
        }
        let dist = q as f64 - v[k] as f64;
        d[q] = dist * dist + f[v[k]];
    }
    d
}

/// Separable sliding-window maximum (square kernel, radius `r`):
/// the strongest mask value within reach, used as the alpha a
/// dilated outline inherits (so fading glyphs fade their outline,
/// while anti-aliased edge pixels don't weaken it).
fn max_filter(src: &[f32], w: u32, h: u32, r: usize) -> Vec<f32> {
    if r == 0 {
        return src.to_vec();
    }
    let (w, h) = (w as usize, h as usize);
    let mut tmp = vec![0.0f32; w * h];
    let mut out = vec![0.0f32; w * h];
    // Horizontal pass.
    for y in 0..h {
        let row = y * w;
        let mut deque: std::collections::VecDeque<usize> = Default::default();
        for x in 0..w + r {
            if x < w {
                while deque.back().is_some_and(|&i| src[row + i] <= src[row + x]) {
                    deque.pop_back();
                }
                deque.push_back(x);
            }
            if x >= r {
                let cx = x - r;
                while deque.front().is_some_and(|&i| i + r < cx) {
                    deque.pop_front();
                }
                tmp[row + cx] = deque.front().map(|&i| src[row + i]).unwrap_or(0.0);
            }
        }
    }
    // Vertical pass.
    for x in 0..w {
        let mut deque: std::collections::VecDeque<usize> = Default::default();
        for y in 0..h + r {
            if y < h {
                while deque
                    .back()
                    .is_some_and(|&i| tmp[i * w + x] <= tmp[y * w + x])
                {
                    deque.pop_back();
                }
                deque.push_back(y);
            }
            if y >= r {
                let cy = y - r;
                while deque.front().is_some_and(|&i| i + r < cy) {
                    deque.pop_front();
                }
                out[cy * w + x] = deque.front().map(|&i| tmp[i * w + x]).unwrap_or(0.0);
            }
        }
    }
    out
}

/// Dilates the mask by `radius` px: coverage from an exact
/// Euclidean distance transform to the nearest covered pixel
/// (1px anti-aliased falloff), scaled by the strongest mask value
/// within reach so per-character fade carries into the outline.
fn dilate_soft(mask: &[f32], w: u32, h: u32, radius: f64) -> Vec<f32> {
    if radius <= 0.0 {
        return mask.to_vec();
    }
    let (w_us, h_us) = (w as usize, h as usize);
    const INF: f64 = 1e12;
    // Column pass.
    let mut tmp_d = vec![INF; w_us * h_us];
    for x in 0..w_us {
        let f: Vec<f64> = (0..h_us)
            .map(|y| if mask[y * w_us + x] > 0.02 { 0.0 } else { INF })
            .collect();
        let d = edt_1d(&f);
        for y in 0..h_us {
            tmp_d[y * w_us + x] = d[y];
        }
    }
    let strength = max_filter(mask, w, h, radius.ceil() as usize);
    // Row pass.
    let mut out = mask.to_vec();
    for y in 0..h_us {
        let f: Vec<f64> = (0..w_us).map(|x| tmp_d[y * w_us + x]).collect();
        let d = edt_1d(&f);
        for x in 0..w_us {
            let idx = y * w_us + x;
            let cov = (radius + 0.5 - d[x].sqrt()).clamp(0.0, 1.0) as f32;
            let dilated = strength[idx] * cov;
            if dilated > out[idx] {
                out[idx] = dilated;
            }
        }
    }
    out
}

/// Separable box blur, `passes` iterations (≈ Gaussian), zero
/// padding at the edges.
fn box_blur(src: &[f32], w: u32, h: u32, radius: usize, passes: usize) -> Vec<f32> {
    if radius == 0 || passes == 0 {
        return src.to_vec();
    }
    let (w, h) = (w as usize, h as usize);
    let mut cur = src.to_vec();
    let mut tmp = vec![0.0f32; w * h];
    let norm = 1.0 / (2 * radius + 1) as f32;
    for _ in 0..passes {
        // Horizontal.
        for y in 0..h {
            let row = y * w;
            let mut sum = 0.0f32;
            for x in 0..w {
                let add = x + radius;
                if add < w {
                    sum += cur[row + add];
                }
                if x > radius {
                    sum -= cur[row + x - radius - 1];
                }
                // Prime the window on the first pixel.
                if x == 0 {
                    sum = (0..=radius.min(w - 1)).map(|i| cur[row + i]).sum();
                }
                tmp[row + x] = sum * norm;
            }
        }
        // Vertical.
        for x in 0..w {
            let mut sum = 0.0f32;
            for y in 0..h {
                if y == 0 {
                    sum = (0..=radius.min(h - 1)).map(|i| tmp[i * w + x]).sum();
                } else {
                    let add = y + radius;
                    if add < h {
                        sum += tmp[add * w + x];
                    }
                    if y > radius {
                        sum -= tmp[(y - radius - 1) * w + x];
                    }
                }
                cur[y * w + x] = sum * norm;
            }
        }
    }
    cur
}

/// Bilinear sample of a mask at continuous coordinates.
fn sample_mask(mask: &[f32], w: u32, h: u32, px: f64, py: f64) -> f32 {
    let fx = px - 0.5;
    let fy = py - 0.5;
    let x0 = fx.floor() as i64;
    let y0 = fy.floor() as i64;
    let tx = (fx - x0 as f64) as f32;
    let ty = (fy - y0 as f64) as f32;
    let mut sum = 0.0f32;
    for (dx, wx) in [(0i64, 1.0 - tx), (1, tx)] {
        for (dy, wy) in [(0i64, 1.0 - ty), (1, ty)] {
            let (x, y) = (x0 + dx, y0 + dy);
            if x >= 0 && y >= 0 && x < w as i64 && y < h as i64 {
                sum += mask[(y as u32 * w + x as u32) as usize] * wx * wy;
            }
        }
    }
    sum
}

// ---------- compositing ----------

/// Alpha-over one colour (straight RGBA bytes) at `coverage` into a
/// premultiplied f32 buffer.
fn over(buf: &mut [[f32; 4]], idx: usize, color: [f32; 4], coverage: f32) {
    let a = coverage * color[3];
    if a <= 0.0 {
        return;
    }
    let dst = &mut buf[idx];
    let inv = 1.0 - a;
    dst[0] = color[0] * a + dst[0] * inv;
    dst[1] = color[1] * a + dst[1] * inv;
    dst[2] = color[2] * a + dst[2] * inv;
    dst[3] = a + dst[3] * inv;
}

fn color_f32(color: [u8; 4]) -> [f32; 4] {
    [
        color[0] as f32 / 255.0,
        color[1] as f32 / 255.0,
        color[2] as f32 / 255.0,
        color[3] as f32 / 255.0,
    ]
}

/// Renders one frame (still or animation moment) to straight-alpha
/// RGBA bytes at block size. Assumes a font resolved when the text
/// is non-empty; callers check that and error out first.
pub(crate) fn render_layout(
    props: &TextProps,
    layout: &Layout,
    resolved: &Resolved,
    state: AnimState,
) -> Vec<u8> {
    let (bw, bh) = (layout.block_w, layout.block_h);
    let n = (bw * bh) as usize;
    if !layout.has_text {
        // Blank telop: transparent block (background box included
        // only when there is text to put on it — matches the old
        // drawtext behaviour of a fully transparent PNG).
        return vec![0u8; n * 4];
    }

    // Glyph coverage mask.
    let mut mask = vec![0.0f32; n];
    let font_size = props.font_size.max(1.0);
    for glyph in &layout.glyphs {
        if glyph.ch.is_whitespace() {
            continue;
        }
        let (alpha, dy) = glyph_anim(props, glyph.anim, state);
        if alpha <= 0.0 {
            continue;
        }
        let Some(face) = resolved.face_for(glyph.ch) else {
            continue;
        };
        let Some(tile) = face.tile(glyph.ch, glyph.size) else {
            continue;
        };
        let baseline_y = layout.origin_y + glyph.y;
        let center = (
            layout.origin_x + glyph.center.0,
            layout.origin_y + glyph.center.1,
        );
        for ty in 0..tile.h {
            for tx in 0..tile.w {
                let cov = tile.cov[(ty * tile.w + tx) as usize];
                if cov <= 0.0 {
                    continue;
                }
                let mut px = layout.origin_x + glyph.x + tile.left as f64 + tx as f64 + 0.5;
                let mut py = baseline_y + tile.top as f64 + ty as f64 + 0.5;
                if glyph.rotate90 {
                    // 90° clockwise about the cell centre: text
                    // direction (→) becomes ↓, glyph tops face right.
                    let (dx, dyv) = (px - center.0, py - center.1);
                    px = center.0 - dyv;
                    py = center.1 + dx;
                } else if resolved.synth_italic {
                    // Synthetic oblique: shear ≈ tan(12°) about the
                    // baseline.
                    px += (baseline_y - py) * 0.2126;
                }
                splat(&mut mask, bw, bh, px, py + dy, cov * alpha as f32);
            }
        }
    }
    if resolved.synth_bold {
        mask = dilate_soft(&mask, bw, bh, font_size * 0.03);
    }

    let mut buf = vec![[0.0f32; 4]; n];

    // Background box (rounded, padded, may be translucent).
    if props.bg_enabled {
        let x0 = layout.origin_x - layout.bg_expand;
        let y0 = layout.origin_y - layout.bg_expand;
        let x1 = layout.origin_x + layout.content_w + layout.bg_expand;
        let y1 = layout.origin_y + layout.content_h + layout.bg_expand;
        let radius = props
            .bg_radius
            .max(0.0)
            .min((x1 - x0) / 2.0)
            .min((y1 - y0) / 2.0);
        let color = color_f32(props.bg_color);
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let (hx, hy) = ((x1 - x0) / 2.0 - radius, (y1 - y0) / 2.0 - radius);
        for y in 0..bh {
            for x in 0..bw {
                let qx = (x as f64 + 0.5 - cx).abs() - hx;
                let qy = (y as f64 + 0.5 - cy).abs() - hy;
                let sdf = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0)
                    - radius;
                let cov = (0.5 - sdf).clamp(0.0, 1.0) as f32;
                if cov > 0.0 {
                    over(&mut buf, (y * bw + x) as usize, color, cov);
                }
            }
        }
    }

    // Shadow: silhouette (glyphs + outlines) offset and blurred.
    let outlines = props.effective_outlines();
    let outline_total: f64 = outlines.iter().map(|l| l.width.max(0.0)).sum();
    if props.shadow_enabled {
        let silhouette = dilate_soft(&mask, bw, bh, outline_total);
        let mut shadow = vec![0.0f32; n];
        for y in 0..bh {
            for x in 0..bw {
                shadow[(y * bw + x) as usize] = sample_mask(
                    &silhouette,
                    bw,
                    bh,
                    x as f64 + 0.5 - props.shadow_offset_x,
                    y as f64 + 0.5 - props.shadow_offset_y,
                );
            }
        }
        let blur_radius = props.shadow_blur.max(0.0).round() as usize;
        let shadow = box_blur(&shadow, bw, bh, blur_radius, 3);
        let color = color_f32(props.shadow_color);
        for (idx, cov) in shadow.iter().enumerate() {
            if *cov > 0.0 {
                over(&mut buf, idx, color, *cov);
            }
        }
    }

    // Outlines, outermost layer first; each layer dilates by the
    // cumulative width up to and including it.
    let mut cumulative = Vec::with_capacity(outlines.len());
    let mut acc = 0.0;
    for layer in &outlines {
        acc += layer.width.max(0.0);
        cumulative.push(acc);
    }
    for i in (0..outlines.len()).rev() {
        if cumulative[i] <= 0.0 {
            continue;
        }
        let dilated = dilate_soft(&mask, bw, bh, cumulative[i]);
        let color = color_f32(outlines[i].color);
        for (idx, cov) in dilated.iter().enumerate() {
            if *cov > 0.0 {
                over(&mut buf, idx, color, *cov);
            }
        }
    }

    // Fill: solid, or a vertical gradient across the content box.
    let top = color_f32(props.color);
    let bottom = props.gradient_color.map(color_f32);
    for y in 0..bh {
        let color = match bottom {
            Some(bottom) => {
                let t = ((y as f64 + 0.5 - layout.origin_y) / layout.content_h.max(1.0))
                    .clamp(0.0, 1.0) as f32;
                [
                    top[0] + (bottom[0] - top[0]) * t,
                    top[1] + (bottom[1] - top[1]) * t,
                    top[2] + (bottom[2] - top[2]) * t,
                    top[3] + (bottom[3] - top[3]) * t,
                ]
            }
            None => top,
        };
        for x in 0..bw {
            let idx = (y * bw + x) as usize;
            if mask[idx] > 0.0 {
                over(&mut buf, idx, color, mask[idx]);
            }
        }
    }

    // Unpremultiply to straight-alpha bytes.
    let mut rgba = vec![0u8; n * 4];
    for (i, px) in buf.iter().enumerate() {
        let a = px[3].clamp(0.0, 1.0);
        if a <= 0.0 {
            continue;
        }
        for c in 0..3 {
            rgba[i * 4 + c] = ((px[c] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
        }
        rgba[i * 4 + 3] = (a * 255.0).round() as u8;
    }
    rgba
}

/// Whether the style could paint anything at all (used to turn a
/// fully transparent result for non-empty text into an error rather
/// than a silently vanished telop).
fn style_can_paint(props: &TextProps) -> bool {
    props.color[3] > 0
        || props.gradient_color.is_some_and(|c| c[3] > 0)
        || (props.bg_enabled && props.bg_color[3] > 0)
        || props
            .effective_outlines()
            .iter()
            .any(|l| l.width > 0.0 && l.color[3] > 0)
        || (props.shadow_enabled && props.shadow_color[3] > 0)
}

/// Renders the settled final state, erroring when no font is
/// available or the result would be silently transparent.
pub(crate) fn render_final(
    props: &TextProps,
    canvas_w: u32,
    canvas_h: u32,
) -> Result<(u32, u32, Vec<u8>), MediaError> {
    let resolved = resolve(props);
    let layout = layout(props, canvas_w, canvas_h, &resolved);
    if layout.has_text && resolved.primary.is_none() {
        return Err(MediaError::TextRenderFailed(
            "フォントが見つかりません（システムフォントを列挙できませんでした）".into(),
        ));
    }
    let rgba = render_layout(props, &layout, &resolved, AnimState::Final);
    if layout.has_text && style_can_paint(props) && rgba.iter().skip(3).step_by(4).all(|a| *a == 0)
    {
        return Err(MediaError::TextRenderFailed(
            "テキストを描画できませんでした（グリフが見つかりません）".into(),
        ));
    }
    Ok((layout.block_w, layout.block_h, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ves_core::OutlineLayer;

    fn props(text: &str) -> TextProps {
        TextProps {
            font_size: 64.0,
            ..TextProps::new(text)
        }
    }

    fn layout_of(p: &TextProps, w: u32, h: u32) -> Layout {
        layout(p, w, h, &resolve(p))
    }

    /// Measured advance of `c` in whatever font `p` resolves to
    /// here: full-width in a Japanese font, ~0.6em for the
    /// .notdef tofu fallback on CI runners without Japanese
    /// fonts. Layout tests derive budgets and expectations from
    /// this instead of assuming full-width glyphs.
    fn advance_of(p: &TextProps, c: char) -> f64 {
        resolve(p).advance(c, p.font_size)
    }

    #[test]
    fn ruby_parse_separates_base_and_reading() {
        assert_eq!(
            parse_ruby("｜漢字《かんじ》です"),
            vec![
                Segment::Ruby {
                    base: "漢字".into(),
                    ruby: "かんじ".into()
                },
                Segment::Text("です".into()),
            ]
        );
        // No markup: plain text passes through untouched.
        assert_eq!(
            parse_ruby("普通の文《かっこ》と｜棒"),
            vec![Segment::Text("普通の文《かっこ》と｜棒".into())]
        );
        // Malformed markup stays literal.
        assert_eq!(
            parse_ruby("｜漢字《かんじ"),
            vec![Segment::Text("｜漢字《かんじ".into())]
        );
        assert_eq!(display_char_count("｜漢字《かんじ》です"), 4);
    }

    #[test]
    fn wrap_uses_measured_width_within_budget() {
        // How many glyphs fit the 1920*0.9 budget depends on the
        // resolved font's advance; derive it, then feed two full
        // lines plus one glyph.
        let budget = 1920.0 * crate::text::DEFAULT_WRAP_RATIO;
        let adv = advance_of(&props("あ"), 'あ');
        assert!(adv > 0.0 && adv < budget, "advance {adv}");
        let mut per_line = (budget / adv).floor() as usize;
        while (per_line + 1) as f64 * adv <= budget {
            per_line += 1;
        }
        while per_line as f64 * adv > budget {
            per_line -= 1;
        }
        assert!(per_line >= 2, "per_line {per_line} advance {adv}");

        let p = props(&"あ".repeat(per_line * 2 + 1));
        let layout = layout_of(&p, 1920, 1080);
        assert_eq!(layout.line_extents.len(), 3, "{:?}", layout.line_extents);
        for extent in &layout.line_extents {
            assert!(*extent <= budget + 1.0, "line too wide: {extent}");
        }
        // The first two lines are packed to the measured capacity,
        // the last holds the single remaining glyph.
        let packed = per_line as f64 * adv;
        for (i, want) in [packed, packed, adv].iter().enumerate() {
            assert!(
                (layout.line_extents[i] - want).abs() < 1.0,
                "line {i}: {} want {want}",
                layout.line_extents[i]
            );
        }
        assert!(layout.block_w <= 1920, "block {}", layout.block_w);
        assert_eq!(layout.block_w % 2, 0);
        assert_eq!(layout.block_h % 2, 0);
    }

    #[test]
    fn wrap_kinsoku_keeps_punctuation_off_line_head() {
        // Pick a canvas whose wrap budget fits あいうえ exactly but
        // not the following 。, whatever the resolved font's
        // advances are; the 。 must be pulled onto line 1.
        let p = props("あいうえ。おかき");
        let resolved = resolve(&p);
        let adv = |c: char| resolved.advance(c, p.font_size);
        let head: f64 = "あいうえ".chars().map(adv).sum();
        let punct = adv('。');
        let tail: f64 = "おかき".chars().map(adv).sum();
        assert!(head > 0.0 && punct > 0.0, "head {head} punct {punct}");
        let ratio = crate::text::DEFAULT_WRAP_RATIO;
        let mut canvas_w = ((head + punct * 0.5) / ratio).round() as u32;
        while canvas_w as f64 * ratio < head {
            canvas_w += 1;
        }
        while canvas_w as f64 * ratio >= head + punct {
            canvas_w -= 1;
        }
        let budget = (canvas_w as f64 * ratio).max(p.font_size);
        assert!(
            budget >= head && budget < head + punct,
            "budget {budget} head {head} punct {punct}"
        );

        let layout = layout_of(&p, canvas_w, 1080);
        assert_eq!(layout.line_extents.len(), 2, "{:?}", layout.line_extents);
        assert!(
            layout.line_extents[0] > budget,
            "。 pulled onto line 1 (overflow): {:?}",
            layout.line_extents
        );
        assert!(
            (layout.line_extents[0] - (head + punct)).abs() < 1.0,
            "line 1: {} want {}",
            layout.line_extents[0],
            head + punct
        );
        assert!(
            (layout.line_extents[1] - tail).abs() < 1.0,
            "line 2: {} want {tail}",
            layout.line_extents[1]
        );
    }

    #[test]
    fn tracking_widens_block() {
        let plain = layout_of(&props("こんにちは"), 1920, 1080);
        let mut spaced = props("こんにちは");
        spaced.tracking = 20.0;
        let spaced = layout_of(&spaced, 1920, 1080);
        assert!(
            spaced.block_w > plain.block_w + 60,
            "tracking: {} -> {}",
            plain.block_w,
            spaced.block_w
        );
    }

    #[test]
    fn vertical_block_is_taller_than_wide() {
        let mut p = props("縦書きのテキストです");
        let horizontal = layout_of(&p, 1920, 1080);
        assert!(horizontal.block_w > horizontal.block_h);
        p.vertical = true;
        let vertical = layout_of(&p, 1920, 1080);
        assert!(
            vertical.block_h > vertical.block_w,
            "vertical {}x{}",
            vertical.block_w,
            vertical.block_h
        );
        // And it actually paints.
        let (_, _, rgba) = render_final(&p, 1920, 1080).unwrap();
        assert!(rgba.iter().skip(3).step_by(4).any(|a| *a > 0));
    }

    #[test]
    fn ruby_adds_height_and_paints() {
        let plain = layout_of(&props("漢字です"), 1920, 1080);
        let ruby = layout_of(&props("｜漢字《かんじ》です"), 1920, 1080);
        assert!(
            ruby.block_h > plain.block_h,
            "ruby height {} vs {}",
            ruby.block_h,
            plain.block_h
        );
        let (_, _, rgba) = render_final(&props("｜漢字《かんじ》です"), 1920, 1080).unwrap();
        assert!(rgba.iter().skip(3).step_by(4).filter(|a| **a > 0).count() > 100);
    }

    /// Bounding box of pixels matching a colour predicate.
    fn bbox_of(
        rgba: &[u8],
        w: u32,
        pred: impl Fn([u8; 4]) -> bool,
    ) -> Option<(u32, u32, u32, u32)> {
        let mut bbox: Option<(u32, u32, u32, u32)> = None;
        for (i, px) in rgba.chunks_exact(4).enumerate() {
            if pred([px[0], px[1], px[2], px[3]]) {
                let (x, y) = (i as u32 % w, i as u32 / w);
                bbox = Some(match bbox {
                    None => (x, y, x, y),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                });
            }
        }
        bbox
    }

    #[test]
    fn multi_outline_layers_nest_fill_inner_outer() {
        let mut p = props("あ");
        p.font_size = 128.0;
        p.color = [255, 255, 255, 255];
        p.outlines = vec![
            OutlineLayer {
                width: 6.0,
                color: [255, 0, 0, 255],
            },
            OutlineLayer {
                width: 8.0,
                color: [0, 0, 255, 255],
            },
        ];
        let (w, h, rgba) = render_final(&p, 1920, 1080).unwrap();
        let white = bbox_of(&rgba, w, |px| {
            px[3] > 200 && px[0] > 200 && px[1] > 200 && px[2] > 200
        })
        .expect("fill pixels");
        let red = bbox_of(&rgba, w, |px| {
            px[3] > 200 && px[0] > 180 && px[1] < 80 && px[2] < 80
        })
        .expect("inner outline pixels");
        let blue = bbox_of(&rgba, w, |px| {
            px[3] > 200 && px[2] > 180 && px[0] < 80 && px[1] < 80
        })
        .expect("outer outline pixels");
        // Each layer strictly contains the previous one.
        assert!(
            red.0 < white.0 && red.2 > white.2,
            "red {red:?} white {white:?}"
        );
        assert!(
            blue.0 < red.0 && blue.2 > red.2,
            "blue {blue:?} red {red:?}"
        );
        assert!(
            blue.1 < red.1 && blue.3 > red.3,
            "blue {blue:?} red {red:?}"
        );
        // Nothing is clipped at the block edge: glyph ink that
        // spills below the baseline (descenders, .notdef tofu)
        // plus its outline must fit inside the margins.
        assert!(
            blue.0 > 0 && blue.1 > 0 && blue.2 + 1 < w && blue.3 + 1 < h,
            "blue {blue:?} clipped in block {w}x{h}"
        );
    }

    #[test]
    fn gradient_runs_top_colour_to_bottom_colour() {
        let mut p = props("あ");
        p.font_size = 160.0;
        p.color = [255, 0, 0, 255];
        p.gradient_color = Some([0, 0, 255, 255]);
        let (w, h, rgba) = render_final(&p, 1920, 1080).unwrap();
        let opaque: Vec<(u32, [u8; 4])> = rgba
            .chunks_exact(4)
            .enumerate()
            .filter(|(_, px)| px[3] > 200)
            .map(|(i, px)| (i as u32 / w, [px[0], px[1], px[2], px[3]]))
            .collect();
        assert!(!opaque.is_empty());
        let top_y = opaque.iter().map(|(y, _)| *y).min().unwrap();
        let bottom_y = opaque.iter().map(|(y, _)| *y).max().unwrap();
        assert!(
            bottom_y > top_y + (h / 4),
            "glyph spans {top_y}..{bottom_y} of {h}"
        );
        let top_px = opaque.iter().find(|(y, _)| *y == top_y).unwrap().1;
        let bottom_px = opaque.iter().find(|(y, _)| *y == bottom_y).unwrap().1;
        assert!(top_px[0] > 160 && top_px[2] < 100, "top {top_px:?}");
        assert!(
            bottom_px[2] > 160 && bottom_px[0] < 100,
            "bottom {bottom_px:?}"
        );
    }

    #[test]
    fn shadow_lands_at_offset() {
        let mut p = props("あ");
        p.font_size = 128.0;
        p.color = [255, 255, 255, 255];
        p.shadow_enabled = true;
        p.shadow_color = [255, 0, 0, 255];
        p.shadow_offset_x = 24.0;
        p.shadow_offset_y = 24.0;
        p.shadow_blur = 2.0;
        let (w, _h, rgba) = render_final(&p, 1920, 1080).unwrap();
        let centroid = |pred: &dyn Fn([u8; 4]) -> bool| -> (f64, f64, usize) {
            let (mut sx, mut sy, mut n) = (0.0, 0.0, 0usize);
            for (i, px) in rgba.chunks_exact(4).enumerate() {
                if pred([px[0], px[1], px[2], px[3]]) {
                    sx += (i as u32 % w) as f64;
                    sy += (i as u32 / w) as f64;
                    n += 1;
                }
            }
            (sx / n.max(1) as f64, sy / n.max(1) as f64, n)
        };
        let (wx, wy, wn) = centroid(&|px| px[3] > 200 && px[1] > 200);
        let (rx, ry, rn) = centroid(&|px| px[3] > 100 && px[0] > 150 && px[1] < 100);
        assert!(wn > 100 && rn > 100, "white {wn} shadow {rn}");
        assert!(
            rx > wx + 8.0 && ry > wy + 8.0,
            "shadow offset ({wx:.0},{wy:.0}) -> ({rx:.0},{ry:.0})"
        );
    }

    #[test]
    fn percent_text_paints() {
        // Regression: drawtext silently dropped lines containing %.
        let (_, _, rgba) = render_final(&props("100%の力"), 1920, 1080).unwrap();
        assert!(rgba.iter().skip(3).step_by(4).filter(|a| **a > 0).count() > 100);
    }

    #[test]
    fn empty_text_is_transparent_block() {
        let (w, h, rgba) = render_final(&props(""), 1920, 1080).unwrap();
        assert!(w >= 2 && h >= 2 && w % 2 == 0 && h % 2 == 0);
        assert!(rgba.iter().all(|b| *b == 0));
    }

    #[test]
    fn font_enumeration_is_not_empty() {
        let families = list_font_families();
        assert!(!families.is_empty(), "system fonts enumerated");
        let mut sorted = families.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(families, sorted);
        assert!(!list_font_weights(&families[0]).is_empty());
        // The Japanese fallback resolves to something real here.
        let resolved = resolve(&props("あ"));
        assert!(resolved.primary.is_some(), "label: {}", resolved.label);
        // Detailed list: same name set, plugin group first.
        let detailed = list_font_families_detailed();
        let mut detailed_names: Vec<String> =
            detailed.iter().map(|family| family.name.clone()).collect();
        detailed_names.sort();
        assert_eq!(detailed_names, families);
        let first_system = detailed
            .iter()
            .position(|family| !family.plugin)
            .unwrap_or(detailed.len());
        assert!(detailed[first_system..].iter().all(|f| !f.plugin));
    }

    // ----- plugin fonts (v0.6.0) -----

    /// A real font file already on this machine, copied into a
    /// temp plugin folder by the tests (never committed). Prefers
    /// small well-known files; falls back to the smallest font in
    /// the usual system folders. `None` = no fonts here, skip.
    fn find_real_font_file() -> Option<PathBuf> {
        const CANDIDATES: &[&str] = &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            r"C:\Windows\Fonts\msgothic.ttc",
            "/System/Library/Fonts/Helvetica.ttc",
            "/Library/Fonts/Arial.ttf",
        ];
        for candidate in CANDIDATES {
            let path = PathBuf::from(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
        let system_dirs: Vec<PathBuf> = [
            "/usr/share/fonts",
            "/usr/local/share/fonts",
            r"C:\Windows\Fonts",
            "/System/Library/Fonts",
            "/Library/Fonts",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        collect_plugin_font_files(&system_dirs)
            .into_iter()
            .filter_map(|path| {
                let len = std::fs::metadata(&path).ok()?.len();
                (20_000..=8_000_000).contains(&len).then_some((len, path))
            })
            .min()
            .map(|(_, path)| path)
    }

    /// Unique temp folder, removed on drop.
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ves-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn plugin_scan_registers_real_font_and_skips_broken() {
        let Some(real_font) = find_real_font_file() else {
            return; // no fonts on this machine: nothing to copy
        };
        let root = TempDir::new("plugin-scan");
        // Nested pack layout, uppercase extension, broken files of
        // several flavours, and a real font with a wrong extension
        // (must be ignored).
        let nested = root.0.join("pack").join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        let ext = real_font
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("ttf")
            .to_uppercase();
        std::fs::copy(&real_font, nested.join(format!("RealFont.{ext}"))).unwrap();
        std::fs::copy(&real_font, root.0.join("ignored.txt")).unwrap();
        std::fs::write(root.0.join("broken.ttf"), b"this is not a font").unwrap();
        std::fs::write(root.0.join("empty.otf"), b"").unwrap();
        let deep = root.0.join("a").join("b").join("c");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(
            deep.join("garbage.ttc"),
            [0xDE, 0xAD, 0xBE, 0xEF].repeat(64),
        )
        .unwrap();

        // Same folder listed twice: files still come back once.
        let files = collect_plugin_font_files(&[root.0.clone(), root.0.clone()]);
        assert_eq!(files.len(), 4, "{files:?}");
        assert!(files.iter().all(|f| !f.ends_with("ignored.txt")));

        // Plugin-only DB (no system fonts): exactly the copied
        // font's families, all flagged plugin, queryable by name.
        let fdb = build_font_db(false, &[root.0.clone()]);
        let report = fdb.report();
        assert_eq!(report.scanned_files, 4);
        assert_eq!(report.loaded_files, 1, "broken files skipped: {report:?}");
        assert!(report.plugin_faces >= 1);
        assert!(report.plugin_families >= 1);
        let families = fdb.families_detailed();
        assert_eq!(families.len(), report.plugin_families);
        assert!(families.iter().all(|family| family.plugin), "{families:?}");
        let family = &families[0].name;
        assert!(fdb.is_plugin_family(family));
        assert!(fdb.is_plugin_family(&family.to_lowercase()));
        assert!(!fdb.is_plugin_family("No Such Family XYZ"));
        let id = fdb
            .query(&[family], 400, false)
            .expect("plugin family resolves");
        assert!(fdb.plugin_ids.contains(&id));
        assert!(fdb.load(id).is_some(), "plugin face loads for rendering");
    }

    #[test]
    fn plugin_scan_tolerates_missing_and_empty_folders() {
        let root = TempDir::new("plugin-empty");
        let missing = root.0.join("does-not-exist");
        let a_file = root.0.join("plain-file");
        std::fs::write(&a_file, b"x").unwrap();
        // Missing folder, empty folder, a file where a folder is
        // expected, and no folders at all: all scan as empty.
        for dirs in [
            vec![missing.clone()],
            vec![root.0.clone()],
            vec![a_file],
            vec![],
        ] {
            assert!(collect_plugin_font_files(&dirs).is_empty(), "{dirs:?}");
            let fdb = build_font_db(false, &dirs);
            assert_eq!(fdb.report().plugin_families, 0);
            assert!(fdb.families_detailed().is_empty());
        }
    }
}
