//! Telop (text clip) rendering: each text clip is pre-rendered to a
//! transparent PNG with ffmpeg's `drawtext`, then composited like an
//! image clip.
//!
//! Phase 3 stabilisation (the v0.3.0 field report was "テロップ出しが
//! ちょっと不安定"). Bugs found in the old implementation and fixed
//! here:
//!
//! * `%` in the text (e.g. `100%の力`) made drawtext abort the line
//!   with "Stray %" — ffmpeg still exited 0 and produced a fully
//!   transparent PNG, so the telop silently vanished. Fixed with
//!   `expansion=none` (textfile content is expanded too) plus
//!   treating any drawtext stderr output as a render error.
//! * Long lines were never wrapped: `x=(w-text_w)/2` went negative
//!   and the text was clipped on both sides. Text is now wrapped to
//!   [`DEFAULT_WRAP_RATIO`] of the canvas width (see
//!   [`wrap_telop_text`]) with simple kinsoku handling, and multiple
//!   lines are centre-aligned (`text_align=center`; before, shorter
//!   lines hugged the left edge of the widest line).
//! * The temporary text file was named by process id only, so two
//!   renders in one process (preview + export, or two telops)
//!   overwrote each other's text. Temp names are now unique per
//!   render, and the cache file is replaced by rename from a unique
//!   temp file (atomic; a lost race against another process that
//!   already produced the same cache file is not an error).
//! * The cache key did not include the font, so switching fonts kept
//!   serving stale PNGs. The key now covers every render parameter:
//!   text, wrapped lines, font size, colours, background, outline,
//!   wrap ratio, canvas size, block size and the resolved font path.
//!
//! The PNG is a tight block around the wrapped text (not a
//! full-canvas image) with the text centred inside it, so the block
//! centre is the text centre by construction. The render graph
//! places the block by its centre (`overlay=(W-w)/2+tx:(H-h)/2+ty`,
//! see [`crate::graph`]), which keeps the telop anchored to the
//! clip position no matter how the PNG dimensions change with text
//! length, font size or wrapping.
//!
//! PNGs are cached under `temp_dir()/video-edit-studio-text/`.
//! Plan building stays pure: it records cache paths, and
//! [`ensure_text_png`] performs the actual render at export/preview
//! start, returning drawtext/font failures as `Err` so the UI can
//! show them instead of the telop silently disappearing.

use crate::expr::num;
use crate::tools::FfmpegTools;
use crate::MediaError;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use ves_core::TextProps;

/// Default wrap limit: a telop line may use at most this fraction of
/// the canvas width before it wraps.
pub const DEFAULT_WRAP_RATIO: f64 = 0.9;

/// One telop PNG to render (or reuse from cache).
#[derive(Debug, Clone, PartialEq)]
pub struct TextRender {
    pub props: TextProps,
    /// Project canvas size the telop was laid out for.
    pub width: u32,
    pub height: u32,
    /// Wrap limit used, as a fraction of the canvas width.
    pub wrap_ratio: f64,
    /// Wrapped lines actually drawn (explicit `\n` preserved).
    pub lines: Vec<String>,
    /// PNG dimensions: the tight text block, text centred inside.
    pub block_width: u32,
    pub block_height: u32,
    /// Font resolved at plan time, when one was found. `None` means
    /// [`ensure_text_png`] will retry the search and report the
    /// failure as an error.
    pub font: Option<PathBuf>,
    pub path: PathBuf,
}

/// Cache directory for rendered telop PNGs.
pub fn text_cache_dir() -> PathBuf {
    std::env::temp_dir().join("video-edit-studio-text")
}

/// FNV-1a 64-bit hash (deterministic across runs and platforms, no
/// extra dependency).
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

// ---------- wrapping (pure) ----------

/// Approximate glyph advance width as a fraction of the font size.
/// Full-width (CJK) characters are 1.0; Latin widths are estimated
/// per character class. This only drives wrapping and block sizing —
/// drawtext does the real layout, and the block carries padding that
/// absorbs estimation error.
pub fn char_width_factor(c: char) -> f64 {
    let cp = c as u32;
    let wide = matches!(cp,
        0x1100..=0x115F     // Hangul Jamo
        | 0x2E80..=0x303E   // CJK radicals, ideographic description
        | 0x3040..=0x33FF   // Hiragana, Katakana, CJK compat
        | 0x3400..=0x4DBF   // CJK ext A
        | 0x4E00..=0x9FFF   // CJK unified
        | 0xA000..=0xA4CF   // Yi
        | 0xAC00..=0xD7A3   // Hangul syllables
        | 0xF900..=0xFAFF   // CJK compat ideographs
        | 0xFE30..=0xFE6F   // CJK compat forms
        | 0xFF00..=0xFF60   // Fullwidth forms
        | 0xFFE0..=0xFFE6   // Fullwidth signs
        | 0x1F300..=0x1FAFF // Emoji / pictographs
        | 0x20000..=0x2FA1F // CJK ext B+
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

/// Estimated rendered width of `text` in pixels at `font_size`.
pub fn estimate_text_width(text: &str, font_size: f64) -> f64 {
    text.chars().map(char_width_factor).sum::<f64>() * font_size.max(1.0)
}

/// Maximum number of full-width characters on one line for the given
/// canvas/font/wrap settings (at least 1).
pub fn max_chars_per_line(font_size: f64, canvas_width: u32, wrap_ratio: f64) -> usize {
    let budget = canvas_width as f64 * wrap_ratio.clamp(0.1, 1.0);
    ((budget / font_size.max(1.0)).floor() as usize).max(1)
}

/// Characters that must not start a line (kinsoku): closing
/// punctuation and brackets, small kana, prolonged sound mark, etc.
/// When wrapping would put one at a line head it is pulled onto the
/// end of the previous line instead (slight overflow, standard
/// practice).
const NO_LINE_START: &str =
    "、。）」』】〕〉》・ー…‥？！?!:;：；,.％%)]}ぁぃぅぇぉっゃゅょゎァィゥェォッャュョヮヵヶ";
/// Characters that must not end a line: opening brackets are pushed
/// to the next line together with what follows.
const NO_LINE_END: &str = "（「『【〔〈《([{";

/// Wraps telop text to at most `wrap_ratio` of the canvas width.
///
/// Japanese text wraps character by character; Latin text prefers
/// breaking at spaces. Explicit newlines are preserved (each
/// paragraph wraps independently, blank lines stay blank). Simple
/// kinsoku rules apply (see [`NO_LINE_START`] / [`NO_LINE_END`]).
/// Pure function — the same inputs always produce the same lines,
/// which is what makes the PNG cache key stable.
pub fn wrap_telop_text(
    text: &str,
    font_size: f64,
    canvas_width: u32,
    wrap_ratio: f64,
) -> Vec<String> {
    let font_size = font_size.max(1.0);
    let budget = (canvas_width as f64 * wrap_ratio.clamp(0.1, 1.0)).max(font_size);
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        wrap_paragraph(paragraph, font_size, budget, &mut lines);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn wrap_paragraph(paragraph: &str, font_size: f64, budget: f64, lines: &mut Vec<String>) {
    let chars: Vec<char> = paragraph.chars().collect();
    if chars.is_empty() {
        lines.push(String::new());
        return;
    }
    let width_of = |c: char| char_width_factor(c) * font_size;
    let mut start = 0usize;
    while start < chars.len() {
        // Skip spaces at a line head (they were break points).
        while start < chars.len() && chars[start] == ' ' {
            start += 1;
        }
        if start >= chars.len() {
            break;
        }
        // Greedily take characters while they fit.
        let mut end = start;
        let mut width = 0.0;
        while end < chars.len() && width + width_of(chars[end]) <= budget {
            width += width_of(chars[end]);
            end += 1;
        }
        if end >= chars.len() {
            lines.push(
                chars[start..]
                    .iter()
                    .collect::<String>()
                    .trim_end()
                    .to_string(),
            );
            break;
        }
        if end == start {
            // A single character wider than the budget: take it alone
            // rather than looping forever.
            end = start + 1;
        }
        let next = chars[end];
        if NO_LINE_START.contains(next) {
            // Pull the prohibited character (and any run of them)
            // onto this line.
            while end < chars.len() && NO_LINE_START.contains(chars[end]) {
                end += 1;
            }
            lines.push(chars[start..end].iter().collect());
            start = end;
            continue;
        }
        // Latin word wrap: if we are mid-word and the line contains a
        // space in its latter half, break there instead.
        if next != ' ' && !NO_LINE_START.contains(next) {
            if let Some(space) = (start..end).rev().find(|&i| chars[i] == ' ') {
                let before: f64 = chars[start..space].iter().map(|&c| width_of(c)).sum();
                if before >= budget * 0.5 && space > start {
                    lines.push(chars[start..space].iter().collect());
                    start = space + 1;
                    continue;
                }
            }
        }
        // Opening bracket at the line end moves to the next line.
        if end - start > 1 && NO_LINE_END.contains(chars[end - 1]) {
            end -= 1;
        }
        lines.push(
            chars[start..end]
                .iter()
                .collect::<String>()
                .trim_end()
                .to_string(),
        );
        start = end;
    }
}

/// Line height used for block sizing (drawtext gets an explicit
/// `line_spacing`, and the block adds padding on top).
fn line_height(font_size: f64) -> f64 {
    font_size.max(1.0) * 1.5
}

fn even_ceil(v: f64) -> u32 {
    let v = v.ceil() as i64;
    (((v + 1) / 2) * 2).max(2) as u32
}

/// PNG block dimensions for the wrapped lines: full wrap width plus
/// padding (so glyph-width estimation error can never clip), and
/// enough height for every line. The text is drawn centred in this
/// block, so block centre == text centre.
pub fn text_block_size(
    props: &TextProps,
    canvas_width: u32,
    wrap_ratio: f64,
    lines: &[String],
) -> (u32, u32) {
    let font_size = props.font_size.max(1.0);
    let budget = canvas_width as f64 * wrap_ratio.clamp(0.1, 1.0);
    let pad_x = font_size * 0.6;
    let pad_y = font_size * 0.45;
    let width = even_ceil(budget + pad_x * 2.0);
    let height = even_ceil(lines.len().max(1) as f64 * line_height(font_size) + pad_y * 2.0);
    (width, height)
}

/// Deterministic cache path for a text clip. The key covers every
/// parameter that affects the pixels: canvas, wrap ratio, block
/// size, font size, colours, background/outline switches, the
/// resolved font path, and the text itself (plus its wrapped form).
pub fn text_cache_path(props: &TextProps, width: u32, height: u32) -> PathBuf {
    text_render(props, width, height).path
}

fn cache_path_for(
    props: &TextProps,
    width: u32,
    height: u32,
    wrap_ratio: f64,
    lines: &[String],
    block: (u32, u32),
    font: Option<&Path>,
) -> PathBuf {
    let key = format!(
        "v3|{}x{}|{:.3}|{}x{}|{:.3}|{:?}|{:?}|{}|{}|{}|{}|{}",
        width,
        height,
        wrap_ratio,
        block.0,
        block.1,
        props.font_size,
        props.color,
        props.bg_color,
        props.bg_enabled,
        props.outline_enabled,
        font.map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "nofont".to_string()),
        lines.join("\n"),
        props.text,
    );
    text_cache_dir().join(format!("text-{:016x}.png", fnv1a(key.as_bytes())))
}

pub fn text_render(props: &TextProps, width: u32, height: u32) -> TextRender {
    text_render_with_wrap(props, width, height, DEFAULT_WRAP_RATIO)
}

/// Like [`text_render`] with an explicit wrap limit (fraction of the
/// canvas width, clamped to 0.1..=1.0).
pub fn text_render_with_wrap(
    props: &TextProps,
    width: u32,
    height: u32,
    wrap_ratio: f64,
) -> TextRender {
    let wrap_ratio = wrap_ratio.clamp(0.1, 1.0);
    let lines = wrap_telop_text(&props.text, props.font_size, width, wrap_ratio);
    let block = text_block_size(props, width, wrap_ratio, &lines);
    let font = find_font().ok();
    let path = cache_path_for(
        props,
        width,
        height,
        wrap_ratio,
        &lines,
        block,
        font.as_deref(),
    );
    TextRender {
        props: props.clone(),
        width,
        height,
        wrap_ratio,
        lines,
        block_width: block.0,
        block_height: block.1,
        font,
        path,
    }
}

/// Finds a font file for drawtext.
///
/// Windows: Yu Gothic Medium → MS Gothic → Yu Gothic Regular under
/// `C:\Windows\Fonts`. Linux: Noto Sans CJK, then DejaVu Sans, searched
/// by known paths and a bounded walk of the usual font directories
/// (no `fc-list` subprocess, keeping every spawn on the FfmpegTools
/// CREATE_NO_WINDOW path). Every candidate is existence-checked.
pub fn find_font() -> Result<PathBuf, MediaError> {
    #[cfg(windows)]
    {
        let fonts_dir = std::env::var_os("WINDIR")
            .map(|w| PathBuf::from(w).join("Fonts"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\Fonts"));
        for name in ["YuGothM.ttc", "msgothic.ttc", "YuGothR.ttc"] {
            let path = fonts_dir.join(name);
            if path.is_file() {
                return Ok(path);
            }
        }
        Err(MediaError::TextRenderFailed(
            "フォントが見つかりません（YuGothM.ttc / msgothic.ttc / YuGothR.ttc）".into(),
        ))
    }
    #[cfg(not(windows))]
    {
        let known = [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/DejaVuSans.ttf",
        ];
        for path in known {
            if Path::new(path).is_file() {
                return Ok(PathBuf::from(path));
            }
        }
        let mut roots = vec![
            PathBuf::from("/usr/share/fonts"),
            PathBuf::from("/usr/local/share/fonts"),
        ];
        if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join(".fonts"));
        }
        for needle in ["NotoSansCJK", "NotoSansJP", "DejaVuSans.ttf"] {
            for root in &roots {
                if let Some(found) = find_font_named(root, needle, 4) {
                    return Ok(found);
                }
            }
        }
        Err(MediaError::TextRenderFailed(
            "フォントが見つかりません（Noto Sans CJK / DejaVu Sans）".into(),
        ))
    }
}

/// The font telops will be rendered with, for UI display (e.g. a
/// settings/status line showing the resolved font file, or the error
/// to show when none is available).
pub fn resolved_font_path() -> Result<PathBuf, MediaError> {
    find_font()
}

#[cfg(not(windows))]
fn find_font_named(dir: &Path, needle: &str, depth: u32) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.contains(needle) {
                    return Some(path);
                }
            }
        } else if path.is_dir() && depth > 0 {
            subdirs.push(path);
        }
    }
    for sub in subdirs {
        if let Some(found) = find_font_named(&sub, needle, depth - 1) {
            return Some(found);
        }
    }
    None
}

/// Escapes a path for use inside an ffmpeg filter argument (forward
/// slashes, escaped drive colon).
fn filter_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace(':', "\\:")
        .replace('\'', "\\'")
}

fn rgba_hex(color: [u8; 4]) -> String {
    format!(
        "0x{:02X}{:02X}{:02X}{:02X}",
        color[0], color[1], color[2], color[3]
    )
}

/// Builds the drawtext filter for one telop. `text_file` holds the
/// UTF-8 wrapped text (textfile avoids all filter-escaping of user
/// text; `expansion=none` additionally stops `%{...}` / stray-`%`
/// expansion inside that text, which otherwise silently drops the
/// whole line). The text block is centred in the PNG both ways, and
/// multi-line text is centre-aligned line by line.
pub fn drawtext_filter(props: &TextProps, font: &Path, text_file: &Path) -> String {
    let line_spacing = (props.font_size.max(1.0) * 0.25).round().max(0.0);
    let mut f = format!(
        "drawtext=fontfile='{}':textfile='{}':expansion=none:text_align=center:line_spacing={}:fontsize={}:fontcolor={}:x=(w-text_w)/2:y=(h-text_h)/2",
        filter_path(font),
        filter_path(text_file),
        num(line_spacing),
        num(props.font_size.max(1.0)),
        rgba_hex(props.color),
    );
    if props.bg_enabled {
        let pad = (props.font_size * 0.25).round().max(2.0);
        f.push_str(&format!(
            ":box=1:boxcolor={}:boxborderw={}",
            rgba_hex(props.bg_color),
            num(pad)
        ));
    }
    if props.outline_enabled {
        let w = (props.font_size / 16.0).round().max(1.0);
        f.push_str(&format!(":borderw={}:bordercolor=black", num(w)));
    }
    f
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".tmp-{}-{n}-{stem}.{ext}", std::process::id()))
}

/// Renders the telop PNG if the cache file is missing or empty.
/// Returns the PNG path. Font/drawtext failures are returned as
/// `Err` — never a silently blank PNG.
pub fn ensure_text_png(tools: &FfmpegTools, render: &TextRender) -> Result<PathBuf, MediaError> {
    if let Ok(meta) = std::fs::metadata(&render.path) {
        if meta.len() > 0 {
            return Ok(render.path.clone());
        }
    }
    let dir = text_cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| MediaError::Io(e.to_string()))?;

    let props = &render.props;
    let stem = render
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("text")
        .to_string();
    let tmp_path = unique_temp_path(&dir, &stem, "png");
    let text_file = unique_temp_path(&dir, &stem, "txt");

    let mut cmd = tools.ffmpeg_command();
    cmd.args(["-y", "-v", "error", "-f", "lavfi", "-i"])
        .arg(format!(
            // `format=rgba` is required: the lavfi colour source
            // otherwise negotiates yuv420p and the `@0` alpha (the
            // whole point of the transparent canvas) is discarded,
            // producing an opaque black PNG that covers the picture
            // below the telop when composited.
            "color=c=black@0:s={}x{}:r=1:d=1,format=rgba",
            render.block_width, render.block_height
        ));

    let has_text = render.lines.iter().any(|l| !l.trim().is_empty());
    if !has_text {
        // drawtext rejects empty text; a blank telop is just the
        // transparent block.
        cmd.args(["-frames:v", "1"]);
    } else {
        let font = match &render.font {
            Some(font) if font.is_file() => font.clone(),
            _ => find_font()?,
        };
        std::fs::write(&text_file, render.lines.join("\n"))
            .map_err(|e| MediaError::Io(e.to_string()))?;
        cmd.arg("-vf")
            .arg(drawtext_filter(props, &font, &text_file))
            .args(["-frames:v", "1"]);
    }
    let output = cmd
        .arg(&tmp_path)
        .output()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let _ = std::fs::remove_file(&text_file);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // drawtext reports some failures (stray %, missing glyphs, bad
    // font) on stderr while ffmpeg still exits 0 with a blank PNG.
    // With `-v error` a successful render is silent, so any stderr
    // output is treated as a failure the caller can surface.
    if !output.status.success() || !stderr.trim().is_empty() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(MediaError::TextRenderFailed(format!(
            "テロップの描画に失敗しました: {}",
            stderr.lines().last().unwrap_or("").trim()
        )));
    }
    match std::fs::metadata(&tmp_path) {
        Ok(meta) if meta.len() > 0 => {}
        _ => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(MediaError::TextRenderFailed(
                "テロップの描画結果が空でした".into(),
            ));
        }
    }
    // Atomic publish: rename the unique temp file over the cache
    // path. If another process won the race and the cache file now
    // exists (rename-over-open-file can fail on Windows while a
    // preview holds the PNG), the existing file is just as good.
    if let Err(e) = std::fs::rename(&tmp_path, &render.path) {
        let _ = std::fs::remove_file(&tmp_path);
        match std::fs::metadata(&render.path) {
            Ok(meta) if meta.len() > 0 => return Ok(render.path.clone()),
            _ => return Err(MediaError::Io(e.to_string())),
        }
    }
    Ok(render.path.clone())
}

/// Renders every telop in a plan (cache hits are free). The first
/// failure aborts with its error so the UI can show it.
pub fn ensure_text_renders(tools: &FfmpegTools, renders: &[TextRender]) -> Result<(), MediaError> {
    for render in renders {
        ensure_text_png(tools, render)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_path_is_deterministic_and_sensitive() {
        let a = TextProps::new("こんにちは");
        let b = TextProps::new("こんばんは");
        assert_eq!(
            text_cache_path(&a, 1920, 1080),
            text_cache_path(&a, 1920, 1080)
        );
        assert_ne!(
            text_cache_path(&a, 1920, 1080),
            text_cache_path(&b, 1920, 1080)
        );
        assert_ne!(
            text_cache_path(&a, 1920, 1080),
            text_cache_path(&a, 1280, 720)
        );
        let mut c = a.clone();
        c.font_size = 96.0;
        assert_ne!(
            text_cache_path(&a, 1920, 1080),
            text_cache_path(&c, 1920, 1080)
        );
        // Colour / background / outline / wrap all feed the key.
        let mut d = a.clone();
        d.color = [255, 0, 0, 255];
        assert_ne!(
            text_cache_path(&a, 1920, 1080),
            text_cache_path(&d, 1920, 1080)
        );
        let mut e = a.clone();
        e.bg_enabled = true;
        assert_ne!(
            text_cache_path(&a, 1920, 1080),
            text_cache_path(&e, 1920, 1080)
        );
        let mut f = a.clone();
        f.outline_enabled = true;
        assert_ne!(
            text_cache_path(&a, 1920, 1080),
            text_cache_path(&f, 1920, 1080)
        );
        assert_ne!(
            text_render_with_wrap(&a, 1920, 1080, 0.9).path,
            text_render_with_wrap(&a, 1920, 1080, 0.5).path
        );
        // Font path feeds the key.
        let lines = vec!["こんにちは".to_string()];
        let p1 = cache_path_for(
            &a,
            1920,
            1080,
            0.9,
            &lines,
            (100, 50),
            Some(Path::new("/fonts/A.ttf")),
        );
        let p2 = cache_path_for(
            &a,
            1920,
            1080,
            0.9,
            &lines,
            (100, 50),
            Some(Path::new("/fonts/B.ttf")),
        );
        assert_ne!(p1, p2);
    }

    #[test]
    fn drawtext_filter_shape() {
        let mut props = TextProps::new("test");
        props.bg_enabled = true;
        props.outline_enabled = true;
        let f = drawtext_filter(
            &props,
            Path::new("/usr/share/fonts/DejaVuSans.ttf"),
            Path::new("/tmp/t.txt"),
        );
        assert!(f.contains("drawtext=fontfile="), "{f}");
        assert!(f.contains("textfile="), "{f}");
        assert!(f.contains("expansion=none"), "{f}");
        assert!(f.contains("text_align=center"), "{f}");
        assert!(f.contains("fontcolor=0xFFFFFFFF"), "{f}");
        assert!(f.contains("box=1:boxcolor=0x000000FF"), "{f}");
        assert!(f.contains("bordercolor=black"), "{f}");
        assert!(f.contains("x=(w-text_w)/2"), "{f}");
        assert!(f.contains("y=(h-text_h)/2"), "{f}");
    }

    #[test]
    fn wrap_japanese_by_character_count() {
        // 1920 * 0.9 / 48 = 36 full-width chars per line.
        assert_eq!(max_chars_per_line(48.0, 1920, 0.9), 36);
        let text = "あ".repeat(80);
        let lines = wrap_telop_text(&text, 48.0, 1920, 0.9);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].chars().count(), 36);
        assert_eq!(lines[1].chars().count(), 36);
        assert_eq!(lines[2].chars().count(), 8);
        // Short text stays on one line.
        assert_eq!(wrap_telop_text("短い", 48.0, 1920, 0.9), vec!["短い"]);
    }

    #[test]
    fn wrap_respects_explicit_newlines_and_blank_lines() {
        let lines = wrap_telop_text("一行目\n\n三行目", 48.0, 1920, 0.9);
        assert_eq!(lines, vec!["一行目", "", "三行目"]);
    }

    #[test]
    fn wrap_kinsoku_no_line_start_punctuation() {
        // Budget fits exactly 4 full-width chars; the 。 must be
        // pulled onto the first line, not start the second.
        let lines = wrap_telop_text("あいうえ。おかき", 50.0, 223, 0.9);
        assert_eq!(lines[0], "あいうえ。", "{lines:?}");
        assert_eq!(lines[1], "おかき", "{lines:?}");
        // Closing bracket likewise.
        let lines = wrap_telop_text("あいう（え）お", 50.0, 278, 0.9);
        for line in &lines {
            assert!(
                !line.starts_with('）') && !line.starts_with('。'),
                "{lines:?}"
            );
        }
    }

    #[test]
    fn wrap_kinsoku_no_line_end_opening_bracket() {
        // Budget 5 chars: 「 would end line 1, so it moves down.
        let lines = wrap_telop_text("あいうえ「おかきく", 50.0, 278, 0.9);
        assert!(!lines[0].ends_with('「'), "{lines:?}");
        assert!(lines[1].starts_with('「'), "{lines:?}");
    }

    #[test]
    fn wrap_latin_at_spaces_and_percent_text() {
        let lines = wrap_telop_text(
            "the quick brown fox jumps over the lazy dog",
            40.0,
            444,
            0.9,
        );
        assert!(lines.len() >= 2, "{lines:?}");
        for line in &lines {
            assert!(
                estimate_text_width(line, 40.0) <= 444.0 * 0.9 + 1.0,
                "{line:?} too wide"
            );
            assert!(!line.starts_with(' ') && !line.ends_with(' '), "{line:?}");
        }
        // % and quotes are ordinary characters for wrapping.
        let lines = wrap_telop_text("100%の力: テスト'引用'", 48.0, 1920, 0.9);
        assert_eq!(lines, vec!["100%の力: テスト'引用'"]);
    }

    #[test]
    fn block_size_grows_with_lines_and_stays_centred() {
        let props = TextProps::new("x");
        let one = text_block_size(&props, 1920, 0.9, &["短い".to_string()]);
        let three = text_block_size(&props, 1920, 0.9, &["a".into(), "b".into(), "c".into()]);
        assert_eq!(one.0, three.0); // width is the wrap budget + padding
        assert!(three.1 > one.1);
        assert!(one.0 <= 1920, "block fits canvas width: {one:?}");
        assert_eq!(one.0 % 2, 0);
        assert_eq!(one.1 % 2, 0);
    }
}
