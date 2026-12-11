//! Telop (text clip) rendering: each text clip is pre-rendered to a
//! transparent PNG at project resolution with ffmpeg's `drawtext`, then
//! composited like an image clip (placement/movement happens in the
//! transform/overlay stage, so the text is drawn centred on the
//! canvas).
//!
//! PNGs are cached under `temp_dir()/video-edit-studio-text/` keyed by
//! a hash of the text properties + canvas size, and regenerated only
//! when the hash changes. Plan building stays pure: it records the
//! cache paths, and [`ensure_text_png`] performs the actual render at
//! export/preview start.

use crate::expr::num;
use crate::tools::FfmpegTools;
use crate::MediaError;
use std::path::{Path, PathBuf};
use ves_core::TextProps;

/// One telop PNG to render (or reuse from cache).
#[derive(Debug, Clone, PartialEq)]
pub struct TextRender {
    pub props: TextProps,
    pub width: u32,
    pub height: u32,
    pub path: PathBuf,
}

/// Cache directory for rendered telop PNGs.
pub fn text_cache_dir() -> PathBuf {
    std::env::temp_dir().join("video-edit-studio-text")
}

/// FNV-1a 64-bit hash (deterministic across runs and platforms, no
/// extra dependency).
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Deterministic cache path for a text clip at a canvas size.
pub fn text_cache_path(props: &TextProps, width: u32, height: u32) -> PathBuf {
    let key = format!(
        "v2|{}x{}|{:.3}|{:?}|{:?}|{}|{:?}|{}|{}",
        width,
        height,
        props.font_size,
        props.color,
        props.bg_color,
        props.bg_enabled,
        props.outline_enabled,
        props.text.len(),
        props.text
    );
    text_cache_dir().join(format!("text-{:016x}.png", fnv1a(key.as_bytes())))
}

pub fn text_render(props: &TextProps, width: u32, height: u32) -> TextRender {
    TextRender {
        props: props.clone(),
        width,
        height,
        path: text_cache_path(props, width, height),
    }
}

/// Finds a font file for drawtext.
///
/// Windows: Yu Gothic Medium → MS Gothic → Yu Gothic Regular under
/// `C:\Windows\Fonts`. Linux: Noto Sans CJK, then DejaVu Sans, searched
/// by known paths and a bounded walk of the usual font directories
/// (no `fc-list` subprocess, keeping every spawn on the FfmpegTools
/// CREATE_NO_WINDOW path).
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
/// UTF-8 text (textfile avoids all filter-escaping of user text).
pub fn drawtext_filter(props: &TextProps, font: &Path, text_file: &Path) -> String {
    let mut f = format!(
        "drawtext=fontfile='{}':textfile='{}':fontsize={}:fontcolor={}:x=(w-text_w)/2:y=(h-text_h)/2",
        filter_path(font),
        filter_path(text_file),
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

/// Renders the telop PNG if the cache file is missing or empty.
/// Returns the PNG path.
pub fn ensure_text_png(tools: &FfmpegTools, render: &TextRender) -> Result<PathBuf, MediaError> {
    if let Ok(meta) = std::fs::metadata(&render.path) {
        if meta.len() > 0 {
            return Ok(render.path.clone());
        }
    }
    let dir = text_cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| MediaError::Io(e.to_string()))?;

    let props = &render.props;
    let tmp_path = dir.join(format!(
        ".tmp-{}-{}.png",
        std::process::id(),
        render
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("text")
    ));

    let mut cmd = tools.ffmpeg_command();
    cmd.args(["-y", "-v", "error", "-f", "lavfi", "-i"])
        .arg(format!(
            // `format=rgba` is required: the lavfi colour source
            // otherwise negotiates yuv420p and the `@0` alpha (the
            // whole point of the transparent canvas) is discarded,
            // producing an opaque black PNG that covers the picture
            // below the telop when composited.
            "color=c=black@0:s={}x{}:r=1:d=1,format=rgba",
            render.width, render.height
        ));

    let text_file = dir.join(format!(".text-{}.txt", std::process::id()));
    if props.text.trim().is_empty() {
        // drawtext rejects empty text; a blank telop is just the
        // transparent canvas.
        cmd.args(["-frames:v", "1"]);
    } else {
        let font = find_font()?;
        std::fs::write(&text_file, &props.text).map_err(|e| MediaError::Io(e.to_string()))?;
        cmd.arg("-vf")
            .arg(drawtext_filter(props, &font, &text_file))
            .args(["-frames:v", "1"]);
    }
    let output = cmd
        .arg(&tmp_path)
        .output()
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let _ = std::fs::remove_file(&text_file);
    if !output.status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(MediaError::TextRenderFailed(format!(
            "テロップの描画に失敗しました: {}",
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .last()
                .unwrap_or("")
        )));
    }
    std::fs::rename(&tmp_path, &render.path).map_err(|e| MediaError::Io(e.to_string()))?;
    Ok(render.path.clone())
}

/// Renders every telop in a plan (cache hits are free).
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
        assert!(f.contains("fontcolor=0xFFFFFFFF"), "{f}");
        assert!(f.contains("box=1:boxcolor=0x000000FF"), "{f}");
        assert!(f.contains("bordercolor=black"), "{f}");
        assert!(f.contains("x=(w-text_w)/2"), "{f}");
    }
}
