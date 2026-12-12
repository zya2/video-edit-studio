//! Subtitle segments: the interchange shape between speech
//! recognition (whisper), SRT files, and telop clips on the timeline.
//!
//! Everything here is pure data manipulation — no processes, no I/O —
//! so segment splitting, SRT round-trips and clip placement are unit
//! testable without ffmpeg or whisper. Placing segments on the
//! timeline goes through [`crate::Editor::add_subtitle_track`], which
//! creates one new video track holding one text clip per segment
//! (undoable as a single step).

use crate::model::{Project, TextProps, Track, Transform, EPS};
use serde::{Deserialize, Serialize};

/// One subtitle cue: timeline seconds plus its text (may contain
/// `\n` for multi-line cues).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubtitleSegment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

impl SubtitleSegment {
    pub fn duration(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }
}

/// Default maximum characters per subtitle clip. Longer whisper
/// segments are split (see [`split_long_segments`]) so a cue never
/// becomes a wall of text; the telop renderer wraps what remains.
pub const DEFAULT_MAX_SUBTITLE_CHARS: usize = 42;

/// Minimum on-screen time for a subtitle clip, in seconds. Segments
/// shorter than this are extended (or dropped when the next cue
/// leaves no room) by [`normalize_segments`].
pub const MIN_SUBTITLE_DURATION: f64 = 0.4;

/// Splits segments whose text exceeds `max_chars` characters into
/// consecutive pieces, apportioning the time span by character count.
/// Splits prefer sentence punctuation (。！？) and spaces near the
/// limit; otherwise they cut at exactly `max_chars`. Existing line
/// breaks count as characters but are kept.
pub fn split_long_segments(segments: &[SubtitleSegment], max_chars: usize) -> Vec<SubtitleSegment> {
    let max_chars = max_chars.max(1);
    let mut out = Vec::new();
    for seg in segments {
        let chars: Vec<char> = seg.text.chars().collect();
        if chars.len() <= max_chars {
            out.push(seg.clone());
            continue;
        }
        // Cut points (char indices) chosen greedily.
        let mut cuts: Vec<usize> = Vec::new();
        let mut start = 0usize;
        while chars.len() - start > max_chars {
            let limit = start + max_chars;
            // Prefer breaking after punctuation/space in the last
            // 40% of the window.
            let search_from = start + (max_chars * 3 / 5).max(1);
            let mut cut = limit;
            for i in (search_from..limit).rev() {
                if matches!(chars[i], '。' | '！' | '？' | '!' | '?' | '、' | ' ' | '　') {
                    cut = i + 1;
                    break;
                }
            }
            cuts.push(cut);
            start = cut;
        }
        let total = chars.len() as f64;
        let span = seg.duration();
        let mut prev = 0usize;
        for cut in cuts.iter().copied().chain(std::iter::once(chars.len())) {
            let text: String = chars[prev..cut].iter().collect();
            let text = text.trim().to_string();
            if !text.is_empty() {
                out.push(SubtitleSegment {
                    start: seg.start + span * prev as f64 / total,
                    end: seg.start + span * cut as f64 / total,
                    text,
                });
            }
            prev = cut;
        }
    }
    out
}

/// Makes segments safe to place as clips on one track: sorted by
/// start, empty text dropped, negative starts clamped to 0, overlaps
/// resolved by ending the earlier cue where the next begins, and
/// cues shorter than [`MIN_SUBTITLE_DURATION`] extended into the gap
/// after them when there is room (dropped when there is not).
pub fn normalize_segments(segments: &[SubtitleSegment]) -> Vec<SubtitleSegment> {
    let mut segs: Vec<SubtitleSegment> = segments
        .iter()
        .filter_map(|s| {
            let text = s.text.trim().to_string();
            if text.is_empty() || !s.start.is_finite() || !s.end.is_finite() {
                return None;
            }
            let start = s.start.max(0.0);
            let end = s.end.max(start);
            Some(SubtitleSegment { start, end, text })
        })
        .collect();
    segs.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap());

    let mut out: Vec<SubtitleSegment> = Vec::new();
    for seg in segs {
        if let Some(prev) = out.last_mut() {
            let prev: &mut SubtitleSegment = prev;
            if seg.start < prev.end - EPS {
                // Overlap: the earlier cue yields.
                prev.end = seg.start;
            }
        }
        out.push(seg);
    }
    // Enforce the minimum duration using the following gap.
    let mut result: Vec<SubtitleSegment> = Vec::new();
    for i in 0..out.len() {
        let mut seg = out[i].clone();
        if seg.duration() < MIN_SUBTITLE_DURATION {
            let limit = out.get(i + 1).map(|n| n.start).unwrap_or(f64::INFINITY);
            seg.end = (seg.start + MIN_SUBTITLE_DURATION).min(limit);
        }
        if seg.duration() > EPS {
            result.push(seg);
        }
    }
    result
}

/// Default subtitle look for a project: white text with a black
/// outline on a translucent black band, sized to the canvas height
/// and anchored near the bottom (transform `y` is the offset of the
/// text-block centre from the canvas centre, in project pixels).
pub fn default_subtitle_style(project: &Project) -> (TextProps, Transform) {
    let h = project.height.max(1) as f64;
    let props = TextProps {
        text: String::new(),
        font_size: (h * 0.045).clamp(20.0, 96.0),
        color: [255, 255, 255, 255],
        bg_enabled: true,
        bg_color: [0, 0, 0, 160],
        bg_radius: 6.0,
        outlines: vec![crate::model::OutlineLayer {
            width: 3.0,
            color: [0, 0, 0, 255],
        }],
        ..TextProps::default()
    };
    let transform = Transform {
        y: h * 0.40,
        ..Transform::default()
    };
    (props, transform)
}

// ---------- SRT ----------

fn format_srt_time(seconds: f64) -> String {
    let total_ms = (seconds.max(0.0) * 1000.0).round() as u64;
    let (ms, total_s) = (total_ms % 1000, total_ms / 1000);
    let (s, total_m) = (total_s % 60, total_s / 60);
    let (m, h) = (total_m % 60, total_m / 60);
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

/// Parses one SRT timestamp (`HH:MM:SS,mmm`; `.` also accepted, the
/// hours field may be omitted).
fn parse_srt_time(text: &str) -> Option<f64> {
    let text = text.trim().replace('.', ",");
    let (hms, ms) = text.split_once(',')?;
    let ms: f64 = format!("0.{}", ms.trim()).parse().ok()?;
    let parts: Vec<&str> = hms.split(':').collect();
    let (h, m, s) = match parts.as_slice() {
        [h, m, s] => (
            h.trim().parse::<f64>().ok()?,
            m.trim().parse::<f64>().ok()?,
            s.trim().parse::<f64>().ok()?,
        ),
        [m, s] => (
            0.0,
            m.trim().parse::<f64>().ok()?,
            s.trim().parse::<f64>().ok()?,
        ),
        _ => return None,
    };
    Some(h * 3600.0 + m * 60.0 + s + ms)
}

/// Parses SRT text into segments. Tolerates a BOM, CRLF, missing or
/// non-numeric cue indices, and blank lines inside the file. Cues
/// with unparseable timing lines are skipped rather than failing the
/// whole import. Simple HTML tags (`<i>`, `<font …>`) are stripped.
pub fn parse_srt(text: &str) -> Vec<SubtitleSegment> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut segments = Vec::new();
    for block in text.replace("\r\n", "\n").split("\n\n") {
        let mut lines = block.lines().filter(|l| !l.trim().is_empty());
        let Some(first) = lines.next() else { continue };
        // The timing line is either first or follows the cue index.
        let (timing, rest): (&str, Vec<&str>) = if first.contains("-->") {
            (first, lines.collect())
        } else {
            match lines.next() {
                Some(t) if t.contains("-->") => (t, lines.collect()),
                _ => continue,
            }
        };
        let Some((from, to)) = timing.split_once("-->") else {
            continue;
        };
        // The end time may be followed by positioning metadata.
        let to = to.split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (parse_srt_time(from), parse_srt_time(to)) else {
            continue;
        };
        let body = strip_html_tags(&rest.join("\n"));
        let body = body.trim().to_string();
        if body.is_empty() {
            continue;
        }
        segments.push(SubtitleSegment {
            start,
            end: end.max(start),
            text: body,
        });
    }
    segments
}

fn strip_html_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Serialises segments as SRT (1-based cue numbers, CRLF-free).
pub fn segments_to_srt(segments: &[SubtitleSegment]) -> String {
    let mut out = String::new();
    for (i, seg) in segments.iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            format_srt_time(seg.start),
            format_srt_time(seg.end),
            seg.text.trim()
        ));
    }
    out
}

/// Exports a track's text clips as SRT. Non-text clips are ignored;
/// clips are emitted in timeline order.
pub fn track_to_srt(track: &Track) -> String {
    let mut segments: Vec<SubtitleSegment> = track
        .clips
        .iter()
        .filter_map(|clip| {
            clip.text_props().map(|props| SubtitleSegment {
                start: clip.timeline_start,
                end: clip.timeline_end(),
                text: props.text.clone(),
            })
        })
        .collect();
    segments.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap());
    segments_to_srt(&segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start: f64, end: f64, text: &str) -> SubtitleSegment {
        SubtitleSegment {
            start,
            end,
            text: text.to_string(),
        }
    }

    #[test]
    fn srt_round_trip() {
        let segments = vec![
            seg(0.5, 2.25, "こんにちは"),
            seg(65.0, 67.5, "2行目\nつづき"),
            seg(3661.123, 3663.0, "1時間超え"),
        ];
        let srt = segments_to_srt(&segments);
        assert!(srt.contains("00:00:00,500 --> 00:00:02,250"), "{srt}");
        assert!(srt.contains("01:01:01,123 --> 01:01:03,000"), "{srt}");
        let back = parse_srt(&srt);
        assert_eq!(back.len(), 3);
        for (a, b) in segments.iter().zip(back.iter()) {
            assert!((a.start - b.start).abs() < 0.001, "{a:?} vs {b:?}");
            assert!((a.end - b.end).abs() < 0.001, "{a:?} vs {b:?}");
            assert_eq!(a.text, b.text);
        }
    }

    #[test]
    fn srt_parse_tolerates_variants() {
        let text = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,000\r\n<i>斜体</i>テスト\r\n\r\n00:00:03.500 --> 00:00:04.000 X1:10\r\n番号なし\r\n";
        let segs = parse_srt(text);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].text, "斜体テスト");
        assert!((segs[1].start - 3.5).abs() < 1e-9);
    }

    #[test]
    fn split_long_apportions_time() {
        let long = "あ".repeat(100);
        let out = split_long_segments(&[seg(0.0, 10.0, &long)], 42);
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|s| s.text.chars().count() <= 42));
        assert!((out[0].start - 0.0).abs() < 1e-9);
        assert!((out[2].end - 10.0).abs() < 1e-9);
        // Contiguous, time proportional to characters (42/42/16).
        assert!((out[0].end - out[1].start).abs() < 1e-9);
        assert!((out[0].duration() - 4.2).abs() < 0.01);
        assert!((out[2].duration() - 1.6).abs() < 0.01);
    }

    #[test]
    fn split_prefers_punctuation() {
        let text = format!("{}。{}", "あ".repeat(30), "い".repeat(30));
        let out = split_long_segments(&[seg(0.0, 6.0, &text)], 42);
        assert_eq!(out.len(), 2);
        assert!(out[0].text.ends_with('。'), "{}", out[0].text);
        assert_eq!(out[0].text.chars().count(), 31);
    }

    #[test]
    fn normalize_resolves_overlaps_and_short_cues() {
        let out = normalize_segments(&[
            seg(2.0, 4.0, "後"),
            seg(0.0, 3.0, "前"),
            seg(5.0, 5.1, "短い"),
            seg(6.0, 6.05, "詰まる"),
            seg(6.1, 7.0, "次"),
            seg(8.0, 9.0, "   "),
        ]);
        assert_eq!(out.len(), 5);
        assert_eq!(out[0].text, "前");
        assert!((out[0].end - 2.0).abs() < 1e-9); // yielded to next
        assert!((out[2].end - 5.4).abs() < 1e-9); // extended to minimum
                                                  // "詰まる" cannot reach the minimum before "次" starts, so it
                                                  // keeps only the room available.
        assert!((out[3].end - 6.1).abs() < 1e-9);
    }
}
