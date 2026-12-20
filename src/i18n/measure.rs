use std::collections::HashMap;

use cosmic_text::{Attrs, Buffer, FontSystem, Metrics, Shaping, Wrap};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

fn shape(fonts: &mut FontSystem, text: &str, size: f32, width: Option<f32>) -> Buffer {
    let mut buffer = Buffer::new(fonts, Metrics::new(size, size * 1.3));
    buffer.set_wrap(if width.is_some() {
        Wrap::WordOrGlyph
    } else {
        Wrap::None
    });
    buffer.set_size(width, None);
    buffer.set_text(text, &Attrs::new(), Shaping::Advanced, None);
    buffer.shape_until_scroll(fonts, false);
    buffer
}

fn fallback_width(text: &str, font_size: f32) -> f32 {
    text.lines().map(UnicodeWidthStr::width).max().unwrap_or(0) as f32 * font_size * 0.5
}

fn wrap_fallback(text: &str, font_size: f32, max_width: f32) -> (Vec<String>, f32) {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut width = 0.;
        for cluster in paragraph.trim_end_matches('\r').graphemes(true) {
            let advance = cluster.width() as f32 * font_size * 0.5;
            if !line.is_empty() && width + advance > max_width {
                lines.push(std::mem::take(&mut line));
                width = 0.;
            }
            line.push_str(cluster);
            width += advance;
        }
        lines.push(line);
    }
    let height = lines.len() as f32 * font_size * 1.3;
    (lines, height)
}

fn has_missing_glyphs(buffer: &Buffer, text: &str) -> bool {
    let mut lines: HashMap<usize, (&str, Vec<bool>)> = HashMap::new();
    for run in buffer.layout_runs() {
        let (_, covered) = lines
            .entry(run.line_i)
            .or_insert_with(|| (run.text, vec![false; run.text.len()]));
        for glyph in run.glyphs {
            if glyph.glyph_id == 0 {
                return true;
            }
            let start = glyph.start.min(covered.len());
            let end = glyph.end.min(covered.len());
            if start < end {
                covered[start..end].fill(true);
            }
        }
    }
    if lines.is_empty() {
        return text
            .chars()
            .any(|ch| !ch.is_whitespace() && !ch.is_control());
    }
    for (line, covered) in lines.values() {
        if line
            .char_indices()
            .any(|(idx, ch)| !ch.is_whitespace() && !ch.is_control() && !covered[idx])
        {
            return true;
        }
    }
    false
}

pub fn measure_width(fonts: &mut FontSystem, text: &str, font_size: f32) -> f32 {
    if text.is_empty() || font_size <= 0.0 {
        return 0.0;
    }
    // Advanced shaping requires at least one face, even for missing glyphs.
    if fonts.db().is_empty() {
        return fallback_width(text, font_size);
    }
    let buffer = shape(fonts, text, font_size, None);
    let shaped = buffer
        .layout_runs()
        .map(|run| run.line_w)
        .fold(0., f32::max);
    if has_missing_glyphs(&buffer, text) {
        shaped.max(fallback_width(text, font_size))
    } else {
        shaped
    }
}

pub fn measure_button_size(
    fonts: &mut FontSystem,
    text: &str,
    font_size: f32,
    pad_x: f32,
    min_w: f32,
    height: f32,
) -> (f32, f32) {
    (
        (measure_width(fonts, text, font_size) + 2. * pad_x).max(min_w),
        height,
    )
}

pub fn wrap_text(
    fonts: &mut FontSystem,
    text: &str,
    font_size: f32,
    max_width: f32,
) -> (Vec<String>, f32) {
    if text.is_empty() || font_size <= 0.0 {
        return (Vec::new(), 0.);
    }
    if fonts.db().is_empty() {
        return wrap_fallback(text, font_size, max_width);
    }
    let buffer = shape(fonts, text, font_size, Some(max_width.max(1.)));
    if has_missing_glyphs(&buffer, text) {
        return wrap_fallback(text, font_size, max_width);
    }
    let mut lines = Vec::new();
    let mut height = 0.;
    let mut runs = buffer.layout_runs().peekable();
    let mut start = 0;
    while let Some(run) = runs.next() {
        // Break at the next cluster to retain spaces omitted by the line breaker.
        let next = runs
            .peek()
            .filter(|next| next.line_i == run.line_i)
            .and_then(|next| next.glyphs.iter().map(|g| g.start).min());
        let end = next.unwrap_or(run.text.len()).max(start);
        lines.push(run.text[start..end].to_owned());
        start = if next.is_some() { end } else { 0 };
        height += run.line_height;
    }
    (lines, height)
}
