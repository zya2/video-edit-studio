//! Font-plugin E2E (v0.6.0): a real font placed in a temp folder
//! and pointed at with `VES_FONTS_DIR` is registered as a plugin
//! family, renders telop pixels, disappears on reload when the
//! folder is emptied, and comes back on the next reload — with
//! broken files mixed in throughout. The font binary is copied
//! from this machine into the temp folder; nothing is committed.
//!
//! Manual proof with a family that is NOT installed system-wide:
//! point `VES_TEST_PLUGIN_FONT` at any `.ttf`/`.otf`/`.ttc` whose
//! family the system does not have, e.g.
//! `VES_TEST_PLUGIN_FONT=/path/to/STIXGeneral.ttf cargo test -p ves-media --test font_plugin_e2e -- --nocapture`
//! The log then shows the family missing without the plugin
//! folder and rendering through it with the folder present.
//!
//! One test function on purpose: it mutates `VES_FONTS_DIR` and
//! the process-global font DB, so it must not run in parallel
//! with itself. (Other test binaries are separate processes.)

use std::path::PathBuf;
use ves_core::TextProps;

/// A real font file on this machine: `$VES_TEST_PLUGIN_FONT` when
/// set, else a small well-known system font, else the smallest
/// font in the usual system folders. `None` = skip.
fn find_real_font_file() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("VES_TEST_PLUGIN_FONT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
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
    fn collect(dir: &std::path::Path, out: &mut Vec<PathBuf>, depth: usize) {
        if depth > 6 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, out, depth + 1);
            } else if path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                e.eq_ignore_ascii_case("ttf")
                    || e.eq_ignore_ascii_case("otf")
                    || e.eq_ignore_ascii_case("ttc")
            }) {
                out.push(path);
            }
        }
    }
    let mut found = Vec::new();
    for dir in [
        "/usr/share/fonts",
        "/usr/local/share/fonts",
        r"C:\Windows\Fonts",
        "/System/Library/Fonts",
        "/Library/Fonts",
    ] {
        collect(std::path::Path::new(dir), &mut found, 0);
    }
    found
        .into_iter()
        .filter_map(|path| {
            let len = std::fs::metadata(&path).ok()?.len();
            (20_000..=8_000_000).contains(&len).then_some((len, path))
        })
        .min()
        .map(|(_, path)| path)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ves-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn opaque_pixels(props: &TextProps) -> usize {
    let (_w, _h, rgba) = ves_media::render_text_rgba(props, 1920, 1080).unwrap();
    rgba.iter().skip(3).step_by(4).filter(|a| **a > 0).count()
}

#[test]
fn plugin_font_registers_renders_and_reloads() {
    let Some(real_font) = find_real_font_file() else {
        eprintln!("no real font file found on this machine; skipping");
        return;
    };
    let plugin_dir = temp_dir("plugin-e2e-fonts");
    let empty_dir = temp_dir("plugin-e2e-empty");
    // Font-pack layout: nested subfolder + broken neighbours.
    let nested = plugin_dir.join("pack").join("fonts");
    std::fs::create_dir_all(&nested).unwrap();
    let file_name = real_font.file_name().unwrap().to_owned();
    std::fs::copy(&real_font, nested.join(&file_name)).unwrap();
    std::fs::write(plugin_dir.join("broken.ttf"), b"not a font at all").unwrap();
    std::fs::write(nested.join("empty.otf"), b"").unwrap();

    // Phase A: VES_FONTS_DIR points at the pack before the first
    // font call in this process, so the initial DB build scans it.
    std::env::set_var("VES_FONTS_DIR", &plugin_dir);
    assert_eq!(ves_media::fonts_dir(), plugin_dir);
    let detailed = ves_media::list_font_families_detailed();
    let plugin_families: Vec<&str> = detailed
        .iter()
        .filter(|family| family.plugin)
        .map(|family| family.name.as_str())
        .collect();
    assert!(
        !plugin_families.is_empty(),
        "plugin family registered from {plugin_dir:?}"
    );
    // Plugin group comes first in the picker list.
    assert!(detailed[0].plugin, "plugin families first: {detailed:?}");
    let family = plugin_families[0].to_string();
    assert!(ves_media::is_plugin_font_family(&family));
    eprintln!("plugin family: {family} (from {})", real_font.display());

    let mut props = TextProps::new("Plugin Font あいう 123");
    props.font_family = family.clone();
    props.font_size = 96.0;
    let label = ves_media::resolved_font_label(&props);
    assert!(label.contains(&family), "label: {label}");
    assert!(!label.contains("見つかりません"), "label: {label}");
    let pixels_a = opaque_pixels(&props);
    assert!(pixels_a > 100, "plugin font paints: {pixels_a} px");
    let plan_a = ves_media::text_render(&props, 1920, 1080, 5.0, 30.0);
    eprintln!("phase A: label={label} opaque={pixels_a}px");

    // Phase B: point at an empty folder and reload — the plugin
    // family must go away (broken files in phase A/C never crash
    // anything). If the family is not installed system-wide it
    // vanishes entirely and resolution reports it missing, which
    // is the proof that phase A/C rendering came via the plugin.
    std::env::set_var("VES_FONTS_DIR", &empty_dir);
    let report = ves_media::reload_fonts();
    eprintln!("phase B reload report: {report:?}");
    assert!(
        !ves_media::is_plugin_font_family(&family),
        "plugin family gone after reload with empty folder"
    );
    let still_listed = ves_media::list_font_families().contains(&family);
    let label_b = ves_media::resolved_font_label(&props);
    eprintln!("phase B: system-installed={still_listed} label={label_b}");
    if !still_listed {
        assert!(
            label_b.contains("見つかりません"),
            "family absent without plugin folder: {label_b}"
        );
    }
    // Rendering still works via fallback, and the PNG cache key
    // changed with the reload generation.
    assert!(opaque_pixels(&props) > 100);
    let plan_b = ves_media::text_render(&props, 1920, 1080, 5.0, 30.0);
    assert_ne!(plan_a.path, plan_b.path, "cache invalidated by reload");

    // Phase C: pack back in place, reload, plugin rendering again.
    std::env::set_var("VES_FONTS_DIR", &plugin_dir);
    let report = ves_media::reload_fonts();
    eprintln!("phase C reload report: {report:?}");
    assert_eq!(report.loaded_files, 1, "only the real font loads");
    assert_eq!(report.scanned_files, 3, "real + broken + empty");
    assert!(report.plugin_families >= 1);
    assert!(ves_media::is_plugin_font_family(&family));
    let label_c = ves_media::resolved_font_label(&props);
    assert!(label_c.contains(&family) && !label_c.contains("見つかりません"));
    let pixels_c = opaque_pixels(&props);
    assert!(pixels_c > 100, "plugin font paints again: {pixels_c} px");
    assert_eq!(pixels_c, pixels_a, "same font, same pixels");
    let plan_c = ves_media::text_render(&props, 1920, 1080, 5.0, 30.0);
    assert_ne!(plan_b.path, plan_c.path, "cache invalidated again");
    eprintln!("phase C: label={label_c} opaque={pixels_c}px");

    std::env::remove_var("VES_FONTS_DIR");
    let _ = std::fs::remove_dir_all(&plugin_dir);
    let _ = std::fs::remove_dir_all(&empty_dir);
}

/// Spawns the OS file manager; run manually, e.g.
/// `VES_FONTS_DIR=/tmp/ves-fonts cargo test -p ves-media --test font_plugin_e2e -- --ignored --nocapture`
#[test]
#[ignore = "spawns the OS file manager"]
fn open_fonts_dir_creates_and_spawns() {
    let dir = ves_media::open_fonts_dir().unwrap();
    assert!(dir.is_dir(), "created: {}", dir.display());
    eprintln!("opened {}", dir.display());
}
