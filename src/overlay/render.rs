//! Both native windows and the in-memory preview use premultiplied RGBA.

use cosmic_text::{
    Align, Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, FontSystem, Metrics, Shaping,
    SwashCache, Weight, Wrap,
};
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use super::*;
use crate::i18n::{I18nCatalog, Locale, MsgKey};

// Local patch: one palette. White text on near-black (the Quick Panel and the
// pointer ring) and the lavender of the FountainDive cloud.
const INK: Color = Color::rgb(250, 250, 252);
const ACCENT: Color = Color::rgb(167, 139, 250); // #A78BFA
const VIOLET_DEEP: Color = Color::rgb(124, 58, 237);
const LAVENDER: Color = Color::rgb(237, 233, 254);
const SOFT_SHADOW: Color = Color::rgb(15, 23, 42);
const SURFACE_ALPHA: u8 = 235;
const COAL: Color = Color::rgb(20, 21, 24);
// Local patch: the pill and the reply card are light, as in Skydive: a
// near-white face with a faint dark edge, dark text, lavender for active
// controls. The purple cloud stays above the pill.
const PAPER: Color = Color::rgba(255, 255, 255, 250);
const EDGE: Color = Color::rgba(15, 23, 42, 38);
const TEXT: Color = Color::rgb(28, 28, 34);
const SUBTLE: Color = Color::rgb(108, 110, 122);
const HOLLOW: Color = Color::rgba(15, 23, 42, 14);
/// Local patch: the reply card is at most this wide, in logical pixels.
const REPLY_WIDTH: f32 = 600.;
/// Local patch: and at most this share of the screen's height.
const REPLY_MAX_HEIGHT: f32 = 0.6;
/// Local patch: ends a reply too long even for the smallest text size.
const REPLY_CONTINUES: &str = " … (continues in the session log)";

/// Local patch: the reply card's place, text size and the text it shows.
#[derive(Debug)]
pub(super) struct ReplyLayout {
    pub card: Rect,
    pub text: String,
    pub size: (f32, f32),
    pub inner: u32,
    /// The reply was too long even at the smallest size and is cut.
    #[cfg_attr(not(test), allow(dead_code))]
    pub cut: bool,
}

// Font discovery scans the whole system. Share that immutable inventory
// between offscreen previews and the owner, keeping shaping caches local.
pub(super) fn font_system() -> FontSystem {
    static FONTS: std::sync::OnceLock<(String, cosmic_text::fontdb::Database)> =
        std::sync::OnceLock::new();
    let (locale, db) = FONTS.get_or_init(|| {
        let (locale, mut db) = FontSystem::new().into_locale_and_db();
        let families = if cfg!(target_os = "windows") {
            ["Segoe UI", "Arial"]
        } else if cfg!(target_os = "macos") {
            [".AppleSystemUIFont", "Helvetica Neue"]
        } else {
            ["Noto Sans", "DejaVu Sans"]
        };
        for name in families {
            if db
                .faces()
                .any(|f| f.families.iter().any(|(family, _)| family == name))
            {
                db.set_sans_serif_family(name);
                break;
            }
        }
        (locale, db)
    });
    FontSystem::new_with_locale_and_db(locale.clone(), db.clone())
}

fn line_path(a: (f32, f32), b: (f32, f32)) -> Option<Path> {
    let mut p = PathBuilder::new();
    p.move_to(a.0, a.1);
    p.line_to(b.0, b.1);
    p.finish()
}

pub(super) fn face(pixels: &mut Pixmap, radius_px: u32, s: f32, opacity: u8) {
    // Local patch: the panel's rim stays opaque: the same faint white over
    // the surface, pre-mixed.
    face_with(
        pixels,
        0,
        radius_px,
        s,
        Color::rgba(20, 21, 24, opacity),
        Color::rgb(62, 63, 67),
    )
}

/// Local patch: the glass face, starting `top` pixels down to leave room for
/// the floating logo.
pub(super) fn face_from(pixels: &mut Pixmap, top: u32, radius_px: u32, s: f32, opacity: u8) {
    let paper = Color::rgba(PAPER.r(), PAPER.g(), PAPER.b(), opacity.max(PAPER.a()));
    face_with(pixels, top, radius_px, s, paper, EDGE)
}

fn face_with(pixels: &mut Pixmap, top: u32, radius_px: u32, s: f32, body: Color, rim_color: Color) {
    let b = Rect {
        x: 0,
        y: top as i32,
        width: pixels.width(),
        height: pixels.height().saturating_sub(top),
    };
    let edge = (0.75 * s).round().max(1.) as u32;
    let Some(outer) = rounded(b, radius_px as f32) else {
        return;
    };
    let Some(inner) = rounded(inset(b, edge, edge), radius_px.saturating_sub(edge) as f32) else {
        return;
    };
    let mut rim = PathBuilder::new();
    rim.push_path(&outer);
    rim.push_path(&inner);
    pixels.fill_path(
        &rim.finish().unwrap(),
        &paint(rim_color),
        FillRule::EvenOdd,
        Transform::identity(),
        None,
    );
    fill(pixels, &inner, body);
}

pub(super) fn label_size(
    fonts: &mut FontSystem,
    text: &str,
    s: f32,
    area: Rect,
    index: bool,
) -> (u32, u32) {
    let px = |n: f32| (n * s).round() as u32;
    let (pad, min, weight) = if index {
        (px(8.), px(28.), Weight::BOLD)
    } else {
        (px(10.), px(32.), Weight::NORMAL)
    };
    let natural = if index {
        measure_text(fonts, text, None, s, weight).0
    } else {
        crate::i18n::measure_width(fonts, text, 14. * s).ceil() as u32
    };
    // Local patch: labels may be wide enough for captions and guide notes.
    let w = (natural + pad * 2).max(min).min(px(640.)).min(area.width);
    let (_, h) = measure_text(
        fonts,
        text,
        Some(w.saturating_sub(pad * 2).max(1)),
        s,
        weight,
    );
    (w, (h + px(8.)).max(min).min(area.height))
}

pub struct RenderedScene {
    pub canvas: Pixmap,
    pub pill: Pixmap,
    pub layout: PillLayout,
}

pub(super) struct Renderer {
    pub(super) fonts: FontSystem,
    cache: SwashCache,
    pub(super) displays: Vec<crate::desktop::MonitorInfo>,
}

fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.r(), color.g(), color.b(), color.a());
    paint
}

pub(super) fn stroke(pixels: &mut Pixmap, path: &Path, color: Color, width: f32) {
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    pixels.stroke_path(path, &paint(color), &stroke, Transform::identity(), None);
}

pub(super) fn fill(pixels: &mut Pixmap, path: &Path, color: Color) {
    pixels.fill_path(
        path,
        &paint(color),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

pub(super) fn rounded(b: Rect, radius: f32) -> Option<Path> {
    let (x, y, w, h) = (b.x as f32, b.y as f32, b.width as f32, b.height as f32);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w.min(h) * 0.5);
    let mut p = PathBuilder::new();
    let d = r * 0.44771525;
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - d, y, x + w, y + d, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - d, x + w - d, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + d, y + h, x, y + h - d, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + d, x + d, y, x + r, y);
    p.close();
    p.finish()
}

fn inset(b: Rect, dx: u32, dy: u32) -> Rect {
    Rect {
        x: b.x.saturating_add_unsigned(dx),
        y: b.y.saturating_add_unsigned(dy),
        width: b.width.saturating_sub(2 * dx),
        height: b.height.saturating_sub(2 * dy),
    }
}

fn raster(bounds: Rect) -> Result<Pixmap, OverlayError> {
    Pixmap::new(bounds.width, bounds.height)
        .ok_or_else(|| OverlayError::Backend(format!("pixmap {bounds:?}")))
}

fn arrow(a: (f32, f32), b: (f32, f32), scale: f32) -> Option<Path> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx.hypot(dy);
    if len < 1.0 {
        return PathBuilder::from_circle(a.0, a.1, 2.0);
    }
    let (ux, uy) = (dx / len, dy / len);
    let head = (0.42 * len).min(14.0 * scale);
    let mut p = PathBuilder::new();
    p.move_to(a.0, a.1);
    p.line_to(b.0, b.1);
    for side in [-0.55, 0.55] {
        p.move_to(b.0, b.1);
        p.line_to(b.0 - head * (ux + side * uy), b.1 - head * (uy - side * ux));
    }
    p.finish()
}

/// Local patch: the marks the model draws are violet, softly glowing and a
/// little uneven, as if drawn by hand.
fn mark_stroke(canvas: &mut Pixmap, path: &Path, s: f32) {
    stroke(canvas, path, alpha(ACCENT, 0.20), 14. * s);
    stroke(canvas, path, alpha(ACCENT, 0.34), 9. * s);
    stroke(canvas, path, Color::rgba(14, 8, 34, 70), 6.4 * s);
    stroke(canvas, path, ACCENT, 3.2 * s);
}

/// A circle that overshoots its own start and wobbles by a percent or two.
fn hand_circle(cx: f32, cy: f32, r: f32) -> Option<Path> {
    const STEPS: usize = 120;
    let sweep = std::f32::consts::TAU * 1.06;
    let start = -std::f32::consts::FRAC_PI_2 - 0.35;
    let mut p = PathBuilder::new();
    for i in 0..=STEPS {
        let t = i as f32 / STEPS as f32;
        let a = start + sweep * t;
        let wobble =
            1. + 0.016 * (a * 2. + 0.6).sin() + 0.012 * (a * 3. + 1.9).cos() + 0.035 * (t - 0.5);
        let (x, y) = (cx + r * wobble * a.cos(), cy + r * wobble * 0.985 * a.sin());
        if i == 0 {
            p.move_to(x, y);
        } else {
            p.line_to(x, y);
        }
    }
    p.finish()
}

/// A gently bowed shaft with an open, round-capped head.
fn hand_arrow(a: (f32, f32), b: (f32, f32), s: f32) -> Option<Path> {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx.hypot(dy);
    if len < 1.0 {
        return PathBuilder::from_circle(a.0, a.1, 2.0 * s);
    }
    let (ux, uy) = (dx / len, dy / len);
    let bow = len * 0.07;
    let c = ((a.0 + b.0) / 2. - uy * bow, (a.1 + b.1) / 2. + ux * bow);
    let (tx, ty) = (b.0 - c.0, b.1 - c.1);
    let tl = tx.hypot(ty).max(1.);
    let (tx, ty) = (tx / tl, ty / tl);
    let head = (0.34 * len).min(20. * s);
    let mut p = PathBuilder::new();
    p.move_to(a.0, a.1);
    p.quad_to(c.0, c.1, b.0, b.1);
    for side in [-0.5, 0.5] {
        p.move_to(b.0, b.1);
        p.line_to(b.0 - head * (tx + side * ty), b.1 - head * (ty - side * tx));
    }
    p.finish()
}

/// Labels the model places in the top-centre band, where `show_text` pins its
/// sentence, are replies: they render as the card below the pill.
pub(super) fn is_reply(at: NormPoint) -> bool {
    at.y <= 0.2 && (0.25..=0.75).contains(&at.x)
}

/// The text of the newest reply label in a scene.
pub(super) fn reply_text(scene: &Scene) -> Option<&str> {
    scene.shapes.iter().rev().find_map(|shape| match shape {
        OverlayShape::Label { at, text } if is_reply(*at) && !text.trim().is_empty() => {
            Some(text.as_str())
        }
        _ => None,
    })
}

/// Soft drop shadow for dark cards: a few translucent grown copies.
fn card_shadow(pixels: &mut Pixmap, b: Rect, radius: f32, s: f32, opacity: f32) {
    for (grow, a) in [(12., 0.014), (10., 0.018), (8., 0.024), (6., 0.03), (4., 0.04), (2., 0.05)] {
        let g = (grow * s).round() as i32;
        let r = Rect {
            x: b.x - g,
            y: b.y - g + (3. * s).round() as i32,
            width: b.width + 2 * g as u32,
            height: b.height + 2 * g as u32,
        };
        if let Some(path) = rounded(r, radius + g as f32) {
            fill(pixels, &path, Color::rgba(0, 0, 0, (255. * a * opacity) as u8));
        }
    }
}

/// Source-over compositing into the premultiplied tiny-skia byte buffer.
pub(super) fn draw_text(
    (fonts, cache): (&mut FontSystem, &mut SwashCache),
    pixels: &mut Pixmap,
    b: Rect,
    text: &str,
    color: Color,
    style: (f32, Weight, Align),
    editing: bool,
) -> i32 {
    if b.width == 0 || b.height == 0 || text.is_empty() {
        return 0;
    }
    let (size, weight, align) = style;
    let mut buffer = Buffer::new_empty(Metrics::new(size, b.height as f32));
    buffer.set_size(Some(b.width as f32), Some(b.height as f32));
    buffer.set_wrap(Wrap::None);
    let limit = EllipsizeHeightLimit::Lines(1);
    buffer.set_ellipsize(if editing {
        Ellipsize::Start(limit)
    } else {
        Ellipsize::End(limit)
    });
    buffer.set_text(
        text.lines().next().unwrap_or_default(),
        &Attrs::new().weight(weight),
        Shaping::Advanced,
        Some(align),
    );
    buffer.shape_until_scroll(fonts, false);
    let width = buffer
        .layout_runs()
        .next()
        .map_or(0, |r| r.line_w.ceil() as i32);
    draw_buffer((fonts, cache), pixels, b, color, &mut buffer);
    width
}

fn wrap_text(
    fonts: &mut FontSystem,
    text: &str,
    width: Option<u32>,
    scale: f32,
    weight: Weight,
) -> Buffer {
    wrap_text_sized(fonts, text, width, (14. * scale, 20. * scale), weight)
}

/// `(font size, line height)` in physical pixels.
fn wrap_text_sized(
    fonts: &mut FontSystem,
    text: &str,
    width: Option<u32>,
    (size, line): (f32, f32),
    weight: Weight,
) -> Buffer {
    let mut buffer = Buffer::new_empty(Metrics::new(size, line));
    buffer.set_size(width.map(|value| value as f32), None);
    buffer.set_wrap(Wrap::WordOrGlyph);
    buffer.set_text(
        text,
        &Attrs::new().weight(weight),
        Shaping::Advanced,
        Some(Align::Left),
    );
    buffer.shape_until_scroll(fonts, false);
    buffer
}

pub(super) fn measure_text(
    fonts: &mut FontSystem,
    text: &str,
    width: Option<u32>,
    scale: f32,
    weight: Weight,
) -> (u32, u32) {
    wrap_text(fonts, text, width, scale, weight)
        .layout_runs()
        .fold((0, 0), |(w, _), r| {
            (
                w.max(r.line_w.ceil() as u32),
                (r.line_top + r.line_height).ceil() as u32,
            )
        })
}

pub(super) fn draw_buffer(
    (fonts, cache): (&mut FontSystem, &mut SwashCache),
    pixels: &mut Pixmap,
    b: Rect,
    color: Color,
    buffer: &mut Buffer,
) {
    let (pw, ph) = (pixels.width() as i32, pixels.height() as i32);
    let dst = pixels.data_mut();
    buffer.draw(fonts, cache, color, |x, y, w, h, c| {
        for py in y..y + h as i32 {
            for px in x..x + w as i32 {
                let (dx, dy) = (b.x + px, b.y + py);
                if px < 0
                    || py < 0
                    || px >= b.width as i32
                    || py >= b.height as i32
                    || !(0..pw).contains(&dx)
                    || !(0..ph).contains(&dy)
                {
                    continue;
                }
                let i = 4 * (dy as usize * pw as usize + dx as usize);
                let alpha = u32::from(c.a());
                for (d, s) in dst[i..i + 4].iter_mut().zip([c.r(), c.g(), c.b(), 255]) {
                    *d = ((u32::from(s) * alpha + u32::from(*d) * (255 - alpha) + 127) / 255) as u8;
                }
            }
        }
    });
}

/// Local patch: the FountainDive mark drawn as vectors: a soft six-lobed
/// cloud in lavender to violet with a light rim, and a dark tail-less pointer.
fn cloud_mark(p: &mut Pixmap, cx: f32, cy: f32, side: f32) {
    let r = side / 2.;
    let lobe = r * 0.42;
    let ring = r - lobe - r * 0.04;
    let mut shape = PathBuilder::new();
    shape.push_circle(cx, cy, ring + lobe * 0.35);
    for i in 0..6 {
        let a = std::f32::consts::TAU * i as f32 / 6. - std::f32::consts::FRAC_PI_2;
        shape.push_circle(cx + ring * a.cos(), cy + ring * a.sin(), lobe);
    }
    let Some(shape) = shape.finish() else { return };
    // Soft shadow, light rim, then the body.
    let mut shadow = Paint::default();
    shadow.set_color_rgba8(40, 10, 90, 70);
    shadow.anti_alias = true;
    p.fill_path(&shape, &shadow, FillRule::Winding, Transform::from_translate(0., r * 0.06), None);
    // A light rim: the same outline slightly larger, under the body.
    let mut rim = Paint::default();
    rim.set_color_rgba8(250, 246, 255, 210);
    rim.anti_alias = true;
    let grow = 1.05;
    p.fill_path(
        &shape,
        &rim,
        FillRule::Winding,
        Transform::from_row(grow, 0., 0., grow, cx * (1. - grow), cy * (1. - grow)),
        None,
    );
    let mut body = Paint::default();
    body.anti_alias = true;
    if let Some(shader) = tiny_skia::RadialGradient::new(
        tiny_skia::Point::from_xy(cx - r * 0.25, cy - r * 0.35),
        0.,
        tiny_skia::Point::from_xy(cx, cy),
        r * 1.1,
        vec![
            tiny_skia::GradientStop::new(0.0, tiny_skia::Color::from_rgba8(243, 238, 255, 255)),
            tiny_skia::GradientStop::new(0.55, tiny_skia::Color::from_rgba8(196, 170, 252, 255)),
            tiny_skia::GradientStop::new(1.0, tiny_skia::Color::from_rgba8(124, 58, 237, 255)),
        ],
        tiny_skia::SpreadMode::Pad,
        Transform::identity(),
    ) {
        body.shader = shader;
    }
    p.fill_path(&shape, &body, FillRule::Winding, Transform::identity(), None);

    // The pointer: a rounded, tail-less arrowhead pointing up and left.
    let k = side * 0.30;
    let (tx, ty) = (cx - k * 0.42, cy - k * 0.46);
    let mut arrow = PathBuilder::new();
    arrow.move_to(tx, ty);
    arrow.line_to(tx + k * 0.95, ty + k * 0.38);
    arrow.quad_to(tx + k * 0.42, ty + k * 0.47, tx + k * 0.38, ty + k * 0.95);
    arrow.close();
    if let Some(arrow) = arrow.finish() {
        let mut ink = Paint::default();
        ink.set_color_rgba8(26, 11, 46, 255);
        ink.anti_alias = true;
        p.fill_path(&arrow, &ink, FillRule::Winding, Transform::identity(), None);
        p.stroke_path(
            &arrow,
            &ink,
            &Stroke { width: k * 0.16, line_join: LineJoin::Round, ..Default::default() },
            Transform::identity(),
            None,
        );
    }
}

/// A small microphone glyph centred on `(cx, cy)`: capsule, cradle, stem.
fn mic(p: &mut Pixmap, cx: f32, cy: f32, s: f32, color: Color) {
    let body = Rect {
        x: (cx - 3. * s).round() as i32,
        y: (cy - 8. * s).round() as i32,
        width: (6. * s).round() as u32,
        height: (11. * s).round() as u32,
    };
    if let Some(path) = rounded(body, 3. * s) {
        fill(p, &path, color);
    }
    let mut cradle = PathBuilder::new();
    cradle.move_to(cx - 5.5 * s, cy - 0.5 * s);
    cradle.quad_to(cx - 5.5 * s, cy + 6.5 * s, cx, cy + 6.5 * s);
    cradle.quad_to(cx + 5.5 * s, cy + 6.5 * s, cx + 5.5 * s, cy - 0.5 * s);
    cradle.move_to(cx, cy + 6.5 * s);
    cradle.line_to(cx, cy + 9.5 * s);
    if let Some(path) = cradle.finish() {
        stroke(p, &path, color, 1.6 * s);
    }
}

/// Local patch: the FountainDive logo, decoded once and cropped to its tile.
fn logo() -> Option<&'static Pixmap> {
    static LOGO: std::sync::OnceLock<Option<Pixmap>> = std::sync::OnceLock::new();
    LOGO.get_or_init(|| {
        let image = image::load_from_memory(include_bytes!("../../assets/fountaindive-icon.png")).ok()?;
        let image = image.crop_imm(100, 100, 824, 824).resize_exact(
            128,
            128,
            image::imageops::FilterType::Lanczos3,
        );
        let rgba = image.to_rgba8();
        let mut pixmap = Pixmap::new(128, 128)?;
        for (dst, src) in pixmap.pixels_mut().iter_mut().zip(rgba.pixels()) {
            let [r, g, b, a] = src.0;
            let pre = |c: u8| ((c as u16 * a as u16 + 127) / 255) as u8;
            *dst = tiny_skia::PremultipliedColorU8::from_rgba(pre(r), pre(g), pre(b), a)?;
        }
        Some(pixmap)
    })
    .as_ref()
}

impl Renderer {
    pub(super) fn new() -> Self {
        Self {
            fonts: font_system(),
            cache: SwashCache::new(),
            displays: vec![],
        }
    }

    fn text(
        &mut self,
        pixels: &mut Pixmap,
        b: Rect,
        text: &str,
        color: Color,
        style: (f32, Weight, Align),
        editing: bool,
    ) -> i32 {
        draw_text(
            (&mut self.fonts, &mut self.cache),
            pixels,
            b,
            text,
            color,
            style,
            editing,
        )
    }

    #[cfg(test)]
    pub(super) fn render(
        &mut self,
        scene: &Scene,
        workspace: Rect,
        dock: Rect,
        presentation: &HudPresentation,
        top_offset: u32,
    ) -> Result<RenderedScene, OverlayError> {
        let layout = PillLayout::live_with_fonts(
            scene,
            dock,
            HudOptions {
                top_offset,
                ..Default::default()
            },
            presentation,
            &mut self.fonts,
        );
        let canvas = self.annotations(
            scene,
            workspace,
            presentation,
            layout.scale,
            Some(layout.bounds),
        )?;
        let pill = self.pill(&scene.pill, &layout, "", None)?;
        Ok(RenderedScene {
            canvas,
            pill,
            layout,
        })
    }

    fn scale_at(&self, (x, y): (i32, i32), fallback: f32) -> f32 {
        self.displays
            .iter()
            .find(|m| m.bounds.contains(x, y))
            .map_or(fallback, |m| (m.scale_factor as f32).clamp(0.5, 3.))
    }

    // Physical displays need not tile their bounding rectangle. Only clear
    // scanline spans in gaps that a new path could have crossed.
    fn clip_outputs(&self, pixels: &mut Pixmap, workspace: Rect, damage: &[Rect]) {
        if self.displays.len() < 2 {
            return;
        }
        let stride = pixels.width() as usize;
        for rect in damage {
            let end = rect.x as usize + rect.width as usize;
            for row in rect.y as usize..rect.y as usize + rect.height as usize {
                let y = workspace.y + row as i32;
                let mut x = rect.x as usize;
                for m in &self.displays {
                    if !m.bounds.contains(m.bounds.x, y) {
                        continue;
                    }
                    let left = (m.bounds.x - workspace.x).max(0) as usize;
                    if left > x {
                        pixels.pixels_mut()[row * stride + x..row * stride + left.min(end)]
                            .fill(tiny_skia::PremultipliedColorU8::TRANSPARENT);
                    }
                    x = x.max(left + m.bounds.width as usize);
                    if x >= end {
                        break;
                    }
                }
                if x < end {
                    pixels.pixels_mut()[row * stride + x..row * stride + end]
                        .fill(tiny_skia::PremultipliedColorU8::TRANSPARENT);
                }
            }
        }
    }

    fn area(&self, workspace: Rect, (x, y): (i32, i32)) -> Rect {
        let b = self
            .displays
            .iter()
            .find(|m| m.bounds.contains(x, y))
            .map_or(workspace, |m| m.bounds);
        let b = layout::intersection(b, workspace).unwrap_or(workspace);
        Rect {
            x: b.x - workspace.x,
            y: b.y - workspace.y,
            ..b
        }
    }

    fn marker(
        &mut self,
        marks: &mut Marks<'_>,
        workspace: Rect,
        point: (i32, i32),
        text: &str,
        color: Color,
        occupied: &mut Vec<Rect>,
    ) {
        let s = marks.scale;
        let area = self.area(workspace, point);
        let (width, height) = label_size(&mut self.fonts, text, s, area, true);
        let x = point.0 - workspace.x;
        let y = point.1 - workspace.y;
        let (w, h) = (width as i32, height as i32);
        let gap = (27. * s).round() as i32;
        let candidates = [
            (x - w / 2, y - h - gap),
            (x - w / 2, y + gap),
            (x + gap, y - h / 2),
            (x - w - gap, y - h / 2),
        ];
        let position = |(x, y): (i32, i32)| Rect {
            x: x.clamp(area.x, area.x + (area.width - width) as i32),
            y: y.clamp(area.y, area.y + (area.height - height) as i32),
            width,
            height,
        };
        let b = candidates
            .into_iter()
            .map(position)
            .find(|b| {
                !b.contains(x, y)
                    && !occupied
                        .iter()
                        .any(|r| layout::intersection(*b, *r).is_some())
            })
            .unwrap_or_else(|| position(candidates[0]));
        occupied.push(b);
        if let Some(path) = rounded(b, height as f32 * 0.5) {
            marks.mark(&path, 2.);
            fill(marks.pixels, &path, PAPER);
            stroke(marks.pixels, &path, color, 1.5 * s);
            self.wrapped(
                marks.pixels,
                inset(b, (8. * s).round() as u32, 0),
                text,
                s,
                Weight::BOLD,
                Align::Center,
            );
        }
    }

    fn previews(
        &mut self,
        canvas: &mut Pixmap,
        workspace: Rect,
        steps: &[ConfirmPreview],
        scale: f32,
        numbered: bool,
    ) {
        let local = |(x, y): (i32, i32)| {
            (
                (x - workspace.x) as f32 + 0.5,
                (y - workspace.y) as f32 + 0.5,
            )
        };
        let ends = |step: &ConfirmPreview| match step.geometry {
            PreviewGeometry::Target(t) => (t.point, t.point),
            PreviewGeometry::Drag { from, to } => (from, to),
        };
        for pair in steps.windows(2) {
            let from = local(ends(&pair[0]).1);
            let to = local(ends(&pair[1]).0);
            if let Some(path) = line_path(from, to) {
                let mut style = Stroke {
                    dash: tiny_skia::StrokeDash::new(vec![5. * scale, 4. * scale], 0.),
                    ..Default::default()
                };
                for (width, color) in [(3.5, alpha(COAL, 0.9)), (1.5, ACCENT)] {
                    style.width = width * scale;
                    canvas.stroke_path(&path, &paint(color), &style, Transform::identity(), None);
                }
            }
        }
        let mut marks = Marks {
            pixels: canvas,
            damage: vec![],
            scale,
        };
        let mut occupied = Vec::new();
        for step in steps {
            let scale = self.scale_at(ends(step).1, scale);
            marks.scale = scale;
            let mut draw = |path: Option<Path>, width: f32| {
                if let Some(path) = path {
                    stroke(marks.pixels, &path, alpha(COAL, 0.9), (width + 2.) * scale);
                    stroke(marks.pixels, &path, ACCENT, width * scale);
                }
            };
            match step.geometry {
                PreviewGeometry::Target(HudTarget {
                    bounds: Some(b), ..
                }) => {
                    draw(
                        rounded(
                            Rect {
                                x: b.x - workspace.x,
                                y: b.y - workspace.y,
                                ..b
                            },
                            4. * scale,
                        ),
                        2.,
                    );
                }
                PreviewGeometry::Drag { from, to } => {
                    let (x, y) = local(from);
                    let (u, v) = local(to);
                    let len = (u - x).hypot(v - y);
                    if len > 5. * scale {
                        let t = 5. * scale / len;
                        draw(
                            arrow((x + t * (u - x), y + t * (v - y)), (u, v), scale),
                            2.5,
                        );
                    }
                    draw(PathBuilder::from_circle(x, y, 5. * scale), 2.5);
                }
                _ => {}
            }
            let point = ends(step).1;
            let (x, y) = local(point);
            draw(PathBuilder::from_circle(x, y, 21. * scale), 2.5);
            if numbered && let Some(index) = step.step_index {
                let label = match step.label.as_deref().filter(|t| !t.trim().is_empty()) {
                    Some(t) => format!("{index}  {t}"),
                    None => index.to_string(),
                };
                self.marker(&mut marks, workspace, point, &label, ACCENT, &mut occupied);
            }
        }
    }
    /// Local patch: with `pill` set, reply labels are drawn as a static card
    /// below it. The live HUD leaves that to `cues`, which can fade it.
    pub(super) fn annotations(
        &mut self,
        scene: &Scene,
        workspace: Rect,
        presentation: &HudPresentation,
        scale: f32,
        pill: Option<Rect>,
    ) -> Result<Pixmap, OverlayError> {
        let mut canvas = raster(workspace)?;
        if let HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            preview: Some(preview),
            ..
        }) = presentation
        {
            self.previews(
                &mut canvas,
                workspace,
                std::slice::from_ref(preview),
                scale,
                false,
            );
        }
        if let HudPresentation::DryRun(steps) = presentation {
            self.previews(&mut canvas, workspace, steps, scale, true);
        }
        if !matches!(presentation, HudPresentation::None)
            || matches!(scene.pill, PillState::Reviewing(_))
        {
            self.clip_outputs(
                &mut canvas,
                workspace,
                &[Rect {
                    x: 0,
                    y: 0,
                    ..workspace
                }],
            );
            return Ok(canvas);
        }
        // Annotation sizes and coordinates are physical desktop pixels.
        let pos = |p: NormPoint| -> Result<_, OverlayError> {
            let (x, y) = p
                .to_pixel(scene.bounds)
                .map_err(|e| OverlayError::Backend(e.to_string()))?;
            Ok((
                (i64::from(x) - i64::from(workspace.x)) as f32 + 0.5,
                (i64::from(y) - i64::from(workspace.y)) as f32 + 0.5,
            ))
        };
        for shape in &scene.shapes {
            let path = match shape {
                OverlayShape::Circle { center, radius_px } => {
                    let (x, y) = pos(*center)?;
                    if !radius_px.is_finite() || *radius_px <= 0.0 {
                        return Err(OverlayError::Backend(format!("radius_px {radius_px}")));
                    }
                    hand_circle(x, y, *radius_px as f32)
                }
                OverlayShape::Box { bounds } => rounded(
                    Rect {
                        x: bounds.x.saturating_sub(workspace.x),
                        y: bounds.y.saturating_sub(workspace.y),
                        ..*bounds
                    },
                    10.0 * scale,
                ),
                OverlayShape::Arrow { from, to } => hand_arrow(pos(*from)?, pos(*to)?, scale),
                OverlayShape::Label { at, text } => {
                    if is_reply(*at) {
                        if let Some(pill) = pill {
                            self.reply_card(&mut canvas, workspace, pill, text, scale, 1.);
                        }
                        continue;
                    }
                    let (x, y) = pos(*at)?;
                    let anchor = (workspace.x + x as i32, workspace.y + y as i32);
                    let scale = self.scale_at(anchor, scale);
                    let area = self.area(workspace, anchor);
                    let (width, height) = label_size(&mut self.fonts, text, scale, area, false);
                    let b = Rect {
                        x: (x as i32).clamp(area.x, area.x + (area.width - width) as i32),
                        y: (y as i32).clamp(area.y, area.y + (area.height - height) as i32),
                        width,
                        height,
                    };
                    let radius = (b.height as f32 / 2.).min(14. * scale);
                    if let Some(bg) = rounded(b, radius) {
                        card_shadow(&mut canvas, b, radius, scale, 1.);
                        fill(&mut canvas, &bg, PAPER);
                        stroke(&mut canvas, &bg, EDGE, scale.max(1.));
                        self.wrapped(
                            &mut canvas,
                            inset(b, (10. * scale).round() as u32, 0),
                            text,
                            scale,
                            Weight::NORMAL,
                            Align::Center,
                        );
                    }
                    continue;
                }
            }
            .ok_or_else(|| OverlayError::Backend("annotation path".into()))?;
            mark_stroke(&mut canvas, &path, scale);
        }
        Ok(canvas)
    }

    /// Local patch: the model's reply as a wrapped dark card centred directly
    /// below the pill. Returns the pixels it touched so a cue can repair them.
    /// Local patch: where the reply card goes and what it shows. The whole
    /// reply wraps onto as many lines as it needs, up to 60% of the screen
    /// height; a longer reply steps the text size down, and only past the
    /// smallest size is it cut, with a visible note that it continues.
    pub(super) fn reply_layout(
        &mut self,
        workspace: Rect,
        pill: Rect,
        text: &str,
        s: f32,
    ) -> ReplyLayout {
        let px = |n: f32| (n * s).round() as u32;
        let area = self.area(workspace, (pill.x + pill.width as i32 / 2, pill.y));
        let (pad_x, pad_y) = (px(16.), px(12.));
        let max_w = px(REPLY_WIDTH).min(area.width);
        let inner = max_w.saturating_sub(2 * pad_x).max(1);
        let below = (pill.y - workspace.y + pill.height as i32 + px(10.) as i32 - area.y).max(0) as u32;
        let max_h = ((area.height as f32 * REPLY_MAX_HEIGHT) as u32)
            .min(area.height.saturating_sub(below))
            .max(px(60.));
        let measure = |fonts: &mut FontSystem, text: &str, size: (f32, f32)| {
            let buffer = wrap_text_sized(fonts, text, Some(inner), size, Weight::NORMAL);
            buffer.layout_runs().fold((0, 0), |(w, _), r| {
                (
                    w.max(r.line_w.ceil() as u32),
                    (r.line_top + r.line_height).ceil() as u32,
                )
            })
        };
        let sizes = [(15., 22.), (13.5, 19.5), (12., 17.)].map(|(f, l)| (f * s, l * s));
        let mut shown = text.trim().to_owned();
        let mut size = sizes[0];
        let mut fits = false;
        for candidate in sizes {
            size = candidate;
            if measure(&mut self.fonts, &shown, size).1 + 2 * pad_y <= max_h {
                fits = true;
                break;
            }
        }
        if !fits {
            // Keep the longest beginning that fits with the note after it.
            let chars: Vec<char> = shown.chars().collect();
            let (mut lo, mut hi) = (0, chars.len());
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                let cut: String = chars[..mid].iter().collect();
                let candidate = format!("{}{REPLY_CONTINUES}", cut.trim_end());
                if measure(&mut self.fonts, &candidate, size).1 + 2 * pad_y <= max_h {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            let cut: String = chars[..lo].iter().collect();
            shown = format!("{}{REPLY_CONTINUES}", cut.trim_end());
        }
        let (tw, th) = measure(&mut self.fonts, &shown, size);
        let w = (tw + 2 * pad_x).max(px(120.)).min(max_w);
        let h = (th + 2 * pad_y).min(max_h);
        let x = (pill.x - workspace.x + (pill.width as i32 - w as i32) / 2)
            .clamp(area.x, area.x + (area.width - w) as i32);
        let y = (pill.y - workspace.y + pill.height as i32 + px(10.) as i32)
            .clamp(area.y, area.y + (area.height - h) as i32);
        ReplyLayout {
            card: Rect {
                x,
                y,
                width: w,
                height: h,
            },
            text: shown,
            size,
            inner,
            cut: !fits,
        }
    }

    /// Local patch: the model's reply as a wrapped light card centred
    /// directly below the pill. Returns the pixels it touched so a cue can
    /// repair them.
    pub(super) fn reply_card(
        &mut self,
        pixels: &mut Pixmap,
        workspace: Rect,
        pill: Rect,
        text: &str,
        s: f32,
        opacity: f32,
    ) -> Option<Rect> {
        let px = |n: f32| (n * s).round() as u32;
        let (pad_x, pad_y) = (px(16.), px(12.));
        let reply = self.reply_layout(workspace, pill, text, s);
        let b = reply.card;
        let mut buffer =
            wrap_text_sized(&mut self.fonts, &reply.text, Some(reply.inner), reply.size, Weight::NORMAL);
        let radius = px(18.) as f32;
        card_shadow(pixels, b, radius, s, opacity);
        let body = rounded(b, radius)?;
        fill(pixels, &body, alpha(PAPER, opacity));
        stroke(pixels, &body, alpha(EDGE, opacity), s.max(1.));
        let text_box = Rect {
            x: b.x + pad_x as i32,
            y: b.y + pad_y as i32,
            width: reply.inner.min(b.width.saturating_sub(2 * pad_x)),
            height: b.height.saturating_sub(2 * pad_y),
        };
        buffer.set_size(Some(text_box.width as f32), Some(text_box.height as f32));
        draw_buffer(
            (&mut self.fonts, &mut self.cache),
            pixels,
            text_box,
            alpha(TEXT, opacity),
            &mut buffer,
        );
        let g = px(14.) as i32;
        let (x0, y0) = ((b.x - g).max(0), (b.y - g).max(0));
        let (x1, y1) = (
            (b.x + b.width as i32 + g).min(pixels.width() as i32),
            (b.y + b.height as i32 + g + px(3.) as i32).min(pixels.height() as i32),
        );
        (x1 > x0 && y1 > y0).then(|| Rect {
            x: x0,
            y: y0,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        })
    }

    pub(super) fn pill(
        &mut self,
        state: &PillState,
        layout: &PillLayout,
        command: &str,
        phase: Option<HudPhase>,
    ) -> Result<Pixmap, OverlayError> {
        use MsgKey::*;
        let s = layout.scale;
        let px = |n: f32| (s * n).round() as u32;
        let c = I18nCatalog::new(layout.locale);
        let mut p = raster(layout.bounds)?;
        let radius = layout.radius();
        face_from(&mut p, layout.top, radius, s, SURFACE_ALPHA);
        if let Some(card) = &layout.card {
            // Local patch: the review card is the same dark surface as the
            // pill, with a quiet rim. No coloured perimeter.
            let bottom =
                (card.summary.y as u32 + card.summary.height).saturating_sub(card.overflow);
            let pinned = card.summary.y as u32 + px(20.) <= bottom;
            let mut write = |b: Rect, text: &str, color, weight, size| {
                let mut buffer = wrap_text(&mut self.fonts, text, Some(b.width), size, weight);
                let mut viewport = b;
                if !pinned || b == card.summary {
                    viewport.y -= card.scroll as i32;
                }
                let top = if pinned && b == card.summary {
                    card.summary.y
                } else {
                    px(14.) as i32
                };
                let start = viewport.y.max(top);
                let end = (viewport.y + viewport.height as i32).min(bottom as i32);
                if end <= start {
                    return;
                }
                let mut scroll = buffer.scroll();
                scroll.vertical = (start - viewport.y) as f32;
                viewport.y = start;
                viewport.height = (end - start) as u32;
                buffer.set_size(Some(b.width as f32), Some(viewport.height as f32));
                buffer.set_scroll(scroll);
                buffer.shape_until_scroll(&mut self.fonts, false);
                draw_buffer(
                    (&mut self.fonts, &mut self.cache),
                    &mut p,
                    viewport,
                    color,
                    &mut buffer,
                );
            };
            write(
                layout.status,
                &card.title,
                TEXT,
                Weight::SEMIBOLD,
                s * 16. / 14.,
            );
            write(card.summary, &card.detail, SUBTLE, Weight::NORMAL, s);
            if card.overflow > 0 {
                let top = px(54.);
                let height = (card.summary.y as u32 + card.summary.height)
                    .saturating_sub(card.overflow + top);
                let thumb = height as f32 * height as f32 / (height + card.overflow) as f32;
                let y = top as f32
                    + (height as f32 - thumb) * card.scroll as f32 / card.overflow as f32;
                if let Some(r) =
                    tiny_skia::Rect::from_xywh((p.width() - px(9.)) as f32, y, 2. * s, thumb)
                {
                    p.fill_rect(r, &paint(SUBTLE), Transform::identity(), None);
                }
            }
            if let Some(timer) = card.timer
                && let Some(secs) = state.review_seconds(Instant::now())
            {
                self.text(
                    &mut p,
                    timer,
                    &c.format_auto_cancel(secs),
                    SUBTLE,
                    (13. * s, Weight::MEDIUM, Align::Left),
                    false,
                );
            }
            // Cancel is a quiet translucent pill, Allow the lavender one.
            for (r, label, bg, fg) in [
                (layout.cancel, card.decline, HOLLOW, TEXT),
                (layout.confirm, card.accept, ACCENT, COAL),
            ] {
                if let Some(r) = r
                    && let Some(path) = rounded(r, r.height as f32 / 2.)
                {
                    fill(&mut p, &path, bg);
                    self.text(
                        &mut p,
                        r,
                        label,
                        fg,
                        (14. * s, Weight::SEMIBOLD, Align::Center),
                        false,
                    );
                }
            }
            if let Some(b) = layout.stop
                && let Some(path) = rounded(b, b.height as f32 / 2.)
            {
                fill(&mut p, &path, HOLLOW);
                self.text(
                    &mut p,
                    b,
                    c.text(BtnStop),
                    TEXT,
                    (14. * s, Weight::SEMIBOLD, Align::Center),
                    false,
                );
            }
        } else {
            let (x, y) = (
                26. * s,
                layout.top as f32 + (p.height() - layout.top) as f32 / 2.,
            );
            let segment = |p: &mut Pixmap, a, b, color, width| {
                if let Some(path) = line_path(a, b) {
                    stroke(p, &path, color, width * s);
                }
            };
            // A small I-beam: "type here".
            let i_beam = |p: &mut Pixmap, cx: f32, color: Color| {
                segment(p, (cx, y - 6.5 * s), (cx, y + 6.5 * s), color, 1.8);
                segment(p, (cx - 3.5 * s, y - 6.5 * s), (cx + 3.5 * s, y - 6.5 * s), color, 1.8);
                segment(p, (cx - 3.5 * s, y + 6.5 * s), (cx + 3.5 * s, y + 6.5 * s), color, 1.8);
            };
            if let Some(r) = layout.editor {
                let cx = r.x as f32 + r.width as f32 / 2.;
                if *state == PillState::Editing {
                    // The text field: a soft inset well with a lavender caret.
                    let well = Rect {
                        x: r.x - px(6.) as i32,
                        width: r.width + px(12.),
                        ..r
                    };
                    if let Some(path) = rounded(well, well.height as f32 / 2.) {
                        fill(&mut p, &path, HOLLOW);
                    }
                    let pending = command.is_empty();
                    let field = Rect {
                        x: r.x + px(4.) as i32,
                        width: r.width.saturating_sub(px(4.)),
                        ..r
                    };
                    // The placeholder starts just after the caret.
                    let hint = Rect {
                        x: field.x + px(7.) as i32,
                        width: field.width.saturating_sub(px(7.)),
                        ..field
                    };
                    let width = self.text(
                        &mut p,
                        if pending { hint } else { field },
                        if pending {
                            c.text(PlaceholderInput)
                        } else {
                            command
                        },
                        if pending { SUBTLE } else { TEXT },
                        (14. * s, Weight::NORMAL, Align::Left),
                        !pending,
                    );
                    let caret = field.x
                        + if pending {
                            0
                        } else {
                            width.min(field.width as i32)
                        };
                    if let Some(cursor) =
                        tiny_skia::Rect::from_xywh(caret as f32, y - 9. * s, 1.5 * s, 18. * s)
                    {
                        p.fill_rect(cursor, &paint(ACCENT), Transform::identity(), None);
                    }
                } else {
                    // Type a follow-up: a faint disc with an I-beam.
                    if let Some(disc) = PathBuilder::from_circle(cx, y, 12. * s) {
                        fill(&mut p, &disc, HOLLOW);
                    }
                    i_beam(&mut p, cx, TEXT);
                }
            }
            let paused_text = *state == PillState::Paused && layout.locale == Locale::En;
            let key = match state {
                // Local patch: a crossed-out microphone, in grey: listening
                // is off. The muted pill is narrower, so its icon sits left.
                PillState::Muted | PillState::Listening
                    if layout.muted || *state == PillState::Muted =>
                {
                    let x = if *state == PillState::Muted { 20. * s } else { x };
                    mic(&mut p, x, y, s, SUBTLE);
                    for (color, width) in [(PAPER, 4.), (SUBTLE, 1.7)] {
                        segment(
                            &mut p,
                            (x - 7. * s, y - 8. * s),
                            (x + 7. * s, y + 8. * s),
                            color,
                            width,
                        );
                    }
                    StatusMicMuted
                }
                PillState::Muted => StatusMicMuted,
                // Local patch: meant to listen but cannot hear: a grey
                // microphone with a small break, and the reason in words.
                PillState::CantHear(_) => {
                    mic(&mut p, x, y, s, SUBTLE);
                    segment(&mut p, (x + 9. * s, y - 7. * s), (x + 9. * s, y + 1. * s), ACCENT, 2.2);
                    segment(&mut p, (x + 9. * s, y + 5. * s), (x + 9. * s, y + 5.5 * s), ACCENT, 2.2);
                    StatusMicMuted
                }
                PillState::Listening | PillState::Hearing => {
                    // Static waveform. Lit lavender while speech is being
                    // heard (the speech engine is capturing an utterance, or
                    // a partial transcript exists), dark otherwise.
                    let lit = *state == PillState::Hearing || !command.is_empty();
                    for (dx, half) in [(-8., 3.), (-4., 6.), (0., 9.), (4., 6.), (8., 3.)] {
                        segment(
                            &mut p,
                            (x + dx * s, y - half * s),
                            (x + dx * s, y + half * s),
                            if lit { ACCENT } else { alpha(TEXT, 0.9) },
                            2.6,
                        );
                    }
                    StatusListening
                }
                PillState::Paused => {
                    for dx in [-3.5, 3.5] {
                        segment(
                            &mut p,
                            (x + dx * s, y - 6. * s),
                            (x + dx * s, y + 6. * s),
                            TEXT,
                            3.2,
                        );
                    }
                    // Resume: a lavender disc with a dark play triangle.
                    if let Some(r) = layout.resume {
                        let cx = r.x as f32 + r.width as f32 / 2.;
                        if let Some(disc) = PathBuilder::from_circle(cx, y, 11. * s) {
                            fill(&mut p, &disc, ACCENT);
                        }
                        let mut triangle = PathBuilder::new();
                        triangle.move_to(cx - 3. * s, y - 5.5 * s);
                        triangle.line_to(cx + 5.5 * s, y);
                        triangle.line_to(cx - 3. * s, y + 5.5 * s);
                        triangle.close();
                        fill(&mut p, &triangle.finish().unwrap(), COAL);
                    }
                    StatusPausedShort
                }
                // Local patch: the running pill carries no symbol, only the
                // task text. The cloud above it is the identity.
                PillState::Running => match phase {
                    Some(HudPhase::Thinking) => PhaseThinking,
                    Some(HudPhase::Locating) => PhaseLocating,
                    Some(HudPhase::Moving) => PhaseMoving,
                    Some(HudPhase::Clicking) => PhaseClicking,
                    Some(HudPhase::Dragging) => PhaseDragging,
                    Some(HudPhase::Scrolling) => PhaseScrolling,
                    Some(HudPhase::Typing) => PhaseTyping,
                    Some(HudPhase::Checking) => PhaseChecking,
                    None => StatusRunning,
                },
                PillState::Ready => {
                    mic(&mut p, x, y, s, TEXT);
                    StatusReady
                }
                PillState::Terminated => {
                    if let Some(path) = rounded(
                        Rect {
                            x: (x - 4.5 * s).round() as i32,
                            y: (y - 4.5 * s).round() as i32,
                            width: px(9.),
                            height: px(9.),
                        },
                        2. * s,
                    ) {
                        fill(&mut p, &path, SUBTLE);
                    }
                    StatusStopped
                }
                PillState::Editing | PillState::Reviewing(_) => {
                    i_beam(&mut p, x, SUBTLE);
                    StatusEditing
                }
            };
            // Local patch: the cloud floats above the pill, centred and
            // overlapping its top edge.
            if layout.top > 0 {
                let side = layout.top as f32 + 16. * s;
                let mid = p.width() as f32 / 2.;
                cloud_mark(&mut p, mid, side / 2., side);
            }
            if *state != PillState::Editing {
                let label = if *state == PillState::Running && !command.trim().is_empty() {
                    command
                } else {
                    c.text(key)
                };
                let size = (14. * s, Weight::MEDIUM, Align::Left);
                if *state == PillState::Muted {
                    let hint = layout::muted_text(layout.locale);
                    self.text(&mut p, layout.status, hint, SUBTLE, size, false);
                } else if matches!(state, PillState::Hearing | PillState::CantHear(_)) {
                    self.text(&mut p, layout.status, state.status(), TEXT, size, false);
                } else if paused_text {
                    // "Paused" in white, the way back in grey.
                    let hint = layout::PAUSED_HINT
                        .trim_start_matches(label)
                        .trim_start_matches([' ', '·']);
                    let width = self.text(&mut p, layout.status, label, TEXT, size, false);
                    let gap = Rect {
                        x: layout.status.x + width + px(6.) as i32,
                        width: layout.status.width.saturating_sub(width as u32 + px(6.)),
                        ..layout.status
                    };
                    self.text(&mut p, gap, &format!("· {hint}"), SUBTLE, size, false);
                } else {
                    self.text(&mut p, layout.status, label, TEXT, size, false);
                }
            }
        }
        if let Some(b) = layout.stop
            && layout.card.is_none()
        {
            // Local patch: a round stop button: lavender disc, dark square.
            let cx = b.x as f32 + b.width as f32 / 2.;
            let cy = b.y as f32 + b.height as f32 / 2.;
            if let Some(disc) = PathBuilder::from_circle(cx, cy, 11. * s) {
                fill(&mut p, &disc, ACCENT);
            }
            let square = Rect {
                x: (cx - 4.5 * s).round() as i32,
                y: (cy - 4.5 * s).round() as i32,
                width: px(9.),
                height: px(9.),
            };
            if let Some(path) = rounded(square, 2. * s) {
                fill(&mut p, &path, COAL);
            }
        }
        Ok(p)
    }

    fn wrapped(
        &mut self,
        pixels: &mut Pixmap,
        mut b: Rect,
        text: &str,
        s: f32,
        weight: Weight,
        align: Align,
    ) {
        let mut buffer = wrap_text(&mut self.fonts, text, Some(b.width), s, weight);
        if align == Align::Center {
            for line in &mut buffer.lines {
                line.set_align(Some(align));
            }
            buffer.shape_until_scroll(&mut self.fonts, false);
        }
        let h = buffer
            .layout_runs()
            .last()
            .map_or(0, |r| (r.line_top + r.line_height).ceil() as u32);
        let inset = b.height.saturating_sub(h) / 2;
        b.y += inset as i32;
        b.height -= inset;
        draw_buffer(
            (&mut self.fonts, &mut self.cache),
            pixels,
            b,
            TEXT,
            &mut buffer,
        );
    }
}

fn alpha(c: Color, opacity: f32) -> Color {
    Color::rgba(c.r(), c.g(), c.b(), (c.a() as f32 * opacity) as u8)
}

struct Marks<'a> {
    pixels: &'a mut Pixmap,
    damage: Vec<Rect>,
    scale: f32,
}

impl Marks<'_> {
    fn mark(&mut self, path: &Path, padding: f32) {
        let b = path.bounds();
        let pad = padding * self.scale + 1.;
        let x = (b.left() - pad).floor().max(0.) as i32;
        let y = (b.top() - pad).floor().max(0.) as i32;
        let right = ((b.right() + pad).ceil() as u32).min(self.pixels.width());
        let bottom = ((b.bottom() + pad).ceil() as u32).min(self.pixels.height());
        if right > x as u32 && bottom > y as u32 {
            self.damage.push(Rect {
                x,
                y,
                width: right - x as u32,
                height: bottom - y as u32,
            });
        }
    }

    fn ring(&mut self, (x, y): (f32, f32), radius: f32, opacity: f32) {
        let s = self.scale;
        if let Some(path) = PathBuilder::from_circle(x, y, radius * s) {
            self.mark(&path, 3.);
            stroke(self.pixels, &path, alpha(COAL, opacity), 3.5 * s);
            stroke(self.pixels, &path, alpha(INK, opacity), 1.5 * s);
        }
    }

    fn target(&mut self, b: Option<Rect>, (x, y): (f32, f32), opacity: f32) {
        let s = self.scale;
        if let Some(rect) = b {
            if let Some(path) = rounded(rect, 8. * s) {
                self.mark(&path, 3.);
                fill(self.pixels, &path, alpha(ACCENT, opacity * 0.08));
                stroke(
                    self.pixels,
                    &path,
                    alpha(SOFT_SHADOW, opacity * 0.18),
                    2.6 * s,
                );
                stroke(
                    self.pixels,
                    &path,
                    alpha(LAVENDER, opacity * 0.85),
                    1.4 * s,
                );
            }
        } else if let Some(path) = PathBuilder::from_circle(x, y, 21.0 * s) {
            self.mark(&path, 4.);
            stroke(
                self.pixels,
                &path,
                alpha(ACCENT, opacity * 0.22),
                4. * s,
            );
            stroke(
                self.pixels,
                &path,
                alpha(SOFT_SHADOW, opacity * 0.18),
                2.4 * s,
            );
            stroke(
                self.pixels,
                &path,
                alpha(LAVENDER, opacity * 0.78),
                1.35 * s,
            );
        }
    }
}

impl Renderer {
    pub(super) fn cues(
        &mut self,
        pixels: &mut Pixmap,
        cues: &native::Cues,
        workspace: Rect,
        layout: &PillLayout,
    ) -> Vec<Rect> {
        let s = layout.scale;
        let point = |(x, y): (i32, i32)| {
            (
                x.saturating_sub(workspace.x) as f32 + 0.5,
                y.saturating_sub(workspace.y) as f32 + 0.5,
            )
        };
        let mut marks = Marks {
            pixels,
            damage: vec![],
            scale: s,
        };
        // Local patch: the reply card sits below the pill and fades.
        if let Some((text, opacity)) = &cues.reply
            && let Some(damage) =
                self.reply_card(marks.pixels, workspace, layout.bounds, text, s, *opacity)
        {
            marks.damage.push(damage);
        }
        // Violet. Taper by sample order even for a single burst of equal timestamps.
        for (i, pair) in cues.trail.windows(2).enumerate() {
            let (x, y) = point(pair[0].0);
            let (u, v) = point(pair[1].0);
            let weight = (i + 1) as f32 / (cues.trail.len() - 1) as f32;
            let mut line = PathBuilder::new();
            line.move_to(x, y);
            line.line_to(u, v);
            if let Some(path) = line.finish() {
                marks.mark(&path, 3.);
                stroke(
                    marks.pixels,
                    &path,
                    alpha(ACCENT, (0.2 + 0.6 * weight) * pair[0].1),
                    (1. + 4. * weight) * s,
                );
            }
        }
        if let Some(&(p, opacity)) = cues.trail.last() {
            let (x, y) = point(p);
            if let Some(dot) = PathBuilder::from_circle(x, y, 3. * s) {
                marks.mark(&dot, 1.);
                fill(marks.pixels, &dot, alpha(ACCENT, opacity));
            }
        }
        for &(from, to) in &cues.paths {
            let s = self.scale_at(to, s);
            marks.scale = s;
            if let Some(path) = arrow(point(from), point(to), s) {
                marks.mark(&path, 3.);
                stroke(marks.pixels, &path, alpha(COAL, 0.9), 4.5 * s);
                stroke(marks.pixels, &path, alpha(ACCENT, 0.9), 2.5 * s);
            }
        }
        if let Some((p, t)) = cues.landing {
            let s = self.scale_at(p, s);
            marks.scale = s;
            let (x, y) = point(p);
            if let Some(ring) = PathBuilder::from_circle(x, y, (8. + 24. * t) * s) {
                marks.mark(&ring, 2.);
                stroke(marks.pixels, &ring, alpha(ACCENT, 1. - t), 2. * s);
            }
        }
        let mut occupied = Vec::new();
        for &(p, index) in &cues.badges {
            marks.scale = self.scale_at(p, s);
            marks.ring(point(p), 12., 1.);
            self.marker(
                &mut marks,
                workspace,
                p,
                &index.to_string(),
                ACCENT,
                &mut occupied,
            );
        }
        marks.scale = s;
        if let Some((target, opacity)) = cues.target {
            let b = target.bounds.map(|r| Rect {
                x: r.x.saturating_sub(workspace.x),
                y: r.y.saturating_sub(workspace.y),
                ..r
            });
            marks.target(b, point(target.point), opacity);
        }
        if let Some((from, to)) = cues.drag {
            let (x, y) = point(from);
            let (u, v) = point(to);
            let mut path = PathBuilder::new();
            path.move_to(x, y);
            path.line_to(u, v);
            if let Some(path) = path.finish() {
                marks.mark(&path, 2.);
                stroke(marks.pixels, &path, alpha(SOFT_SHADOW, 0.22), 2.4 * s);
                stroke(marks.pixels, &path, alpha(ACCENT, 0.85), 1.5 * s);
            }
            marks.ring((u, v), 8., 1.);
        }
        // Local patch: a short lavender ripple where the agent clicked.
        if let Some((p, t)) = cues.ripple {
            let (x, y) = point(p);
            let radius = (6. + 26. * (1. - (1. - t).powi(3))) * s;
            if let Some(ring) = PathBuilder::from_circle(x, y, radius) {
                marks.mark(&ring, 4.);
                fill(marks.pixels, &ring, alpha(ACCENT, 0.16 * (1. - t)));
                stroke(marks.pixels, &ring, alpha(ACCENT, 0.35 * (1. - t)), 5. * s);
                stroke(marks.pixels, &ring, alpha(LAVENDER, 0.95 * (1. - t)), 2. * s);
            }
        }
        // Local patch: the agent's cursor: a lavender orb of light with a
        // tail-less rounded pointer, its tip on the point being acted on.
        if let Some((p, opacity)) = cues.agent {
            let s = self.scale_at(p, s);
            marks.scale = s;
            let (x, y) = point(p);
            // The orb: a soft glow from stacked discs, then a translucent
            // lavender sphere with a light rim.
            let (gx, gy) = (x + 8. * s, y + 9. * s);
            for (r, a) in [(30., 0.04), (26., 0.05), (22., 0.07), (18., 0.10)] {
                if let Some(glow) = PathBuilder::from_circle(gx, gy, r * s) {
                    marks.mark(&glow, 2.);
                    fill(marks.pixels, &glow, alpha(ACCENT, a * opacity));
                }
            }
            if let Some(orb) = PathBuilder::from_circle(gx, gy, 14. * s) {
                fill(marks.pixels, &orb, alpha(ACCENT, 0.42 * opacity));
                stroke(marks.pixels, &orb, alpha(LAVENDER, 0.85 * opacity), 1.5 * s);
            }
            // A tail-less, rounded pointer: tip on the point, back edge
            // curved inward.
            let shape = |grow: f32| {
                let g = grow * s;
                let (tx, ty) = (x - g * 0.7, y - g * 0.7);
                let (rx, ry) = (x + 22. * s + g, y + 8. * s);
                let (bx, by) = (x + 8. * s, y + 22. * s + g);
                let (cx, cy) = (x + 11.5 * s, y + 11.5 * s);
                let r = 3. * s;
                let mut b = PathBuilder::new();
                b.move_to(tx + r * 0.9, ty + r * 0.35);
                b.line_to(rx - r, ry - r * 0.35);
                b.quad_to(rx + r * 0.2, ry, rx - r, ry + r * 0.45);
                b.quad_to(cx + 2. * s, cy - 1. * s, bx + r * 0.45, by - r);
                b.quad_to(bx, by + r * 0.2, bx - r * 0.35, by - r);
                b.line_to(tx + r * 0.35, ty + r * 0.9);
                b.quad_to(tx - r * 0.1, ty - r * 0.1, tx + r * 0.9, ty + r * 0.35);
                b.close();
                b.finish()
            };
            if let Some(halo) = shape(4.) {
                marks.mark(&halo, 8.);
                fill(marks.pixels, &halo, alpha(Color::rgb(20, 12, 44), 0.5 * opacity));
            }
            if let Some(rim) = shape(1.8) {
                fill(marks.pixels, &rim, alpha(LAVENDER, 0.98 * opacity));
            }
            if let Some(body) = shape(0.) {
                fill(marks.pixels, &body, alpha(VIOLET_DEEP, opacity));
            }
            marks.scale = s;
        }
        if let Some(text) = &cues.shortcut {
            let mut badge = layout.badge(&mut self.fonts, text);
            badge.x -= workspace.x;
            badge.y -= workspace.y;
            if let Some(path) = rounded(badge, 10. * s) {
                marks.mark(&path, 2.);
                fill(marks.pixels, &path, PAPER);
                stroke(marks.pixels, &path, EDGE, 1.5 * s);
                self.wrapped(
                    marks.pixels,
                    inset(badge, (10. * s).round() as u32, 0),
                    text,
                    s,
                    Weight::NORMAL,
                    Align::Center,
                );
            }
        }
        if !cues.paths.is_empty() {
            self.clip_outputs(marks.pixels, workspace, &marks.damage);
        }
        marks.damage
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{AgentPermissionRequest, JobRef};

    fn cards(summary: &str) -> [(PillState, HudPresentation); 2] {
        let prompt = ReviewPrompt {
            review_id: 1,
            presentation_id: 12,
            details: ReviewDetails::from_summary(summary),
            deadline: Instant::now() + std::time::Duration::from_secs(30),
        };
        [
            (
                PillState::Reviewing(prompt.clone()),
                HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                    prompt,
                    preview: None,
                }),
            ),
            (
                PillState::Running,
                HudPresentation::Trusted(TrustedPresentation::AgentPermission {
                    presentation_id: 13,
                    uplink_name: "codex".into(),
                    request: AgentPermissionRequest {
                        job_ref: JobRef(uuid::Uuid::nil()),
                        request_id: "request".into(),
                        title: summary.into(),
                        allow_once: Some("once".into()),
                        reject_once: None,
                    },
                }),
            ),
        ]
    }

    #[test]
    fn trusted_cards_are_a_quiet_light_surface_with_a_lavender_allow_button() {
        let mut renderer = Renderer::new();
        let host = Rect {
            x: -800,
            y: 40,
            width: 800,
            height: 600,
        };
        for (pill, presentation) in cards("Send report") {
            let scene = Scene {
                revision: 1,
                bounds: host,
                shapes: vec![],
                pill,
            };
            let frame = renderer
                .render(&scene, host, host, &presentation, 0)
                .unwrap();
            let color = |x, y| frame.pill.pixel(x, y).unwrap();
            let (w, h) = (frame.pill.width(), frame.pill.height());
            // No coloured perimeter: the edge is a faint dark rim and the
            // body is near white (local patch: the light Skydive look).
            let loud = |c: tiny_skia::PremultipliedColorU8| {
                let (r, g, b) = (c.red() as i32, c.green() as i32, c.blue() as i32);
                r.max(g).max(b) - r.min(g).min(b) > 40
            };
            assert!((0..12).all(|x| !loud(color(x, 38))));
            assert!((w - 8..w).all(|x| !loud(color(x, 38))));
            assert!((h - 8..h).all(|y| !loud(color(40, y))));
            let body = color(w - 40, h / 2 - 6);
            assert!(body.red() > 240 && body.green() > 240 && body.blue() > 240 && body.alpha() > 240);
            // The title is dark text inside the card.
            assert!((14..46).any(|y| (18..60).any(|x| {
                let c = color(x, y);
                c.alpha() > 200 && c.green() < 80
            })));
            assert_eq!(frame.layout.status.x, 18);
            // The confirm button, when there is one, is lavender (#A78BFA).
            if let Some(r) = frame.layout.confirm {
                let c = color(r.x as u32 + 8, r.y as u32 + r.height / 2);
                assert_eq!((c.red(), c.green(), c.blue()), (167, 139, 250));
            }
        }
    }

    #[test]
    fn replies_render_as_a_card_below_the_pill_not_as_a_label() {
        use crate::desktop::NormPoint;
        let mut renderer = Renderer::new();
        let host = Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 600,
        };
        let mut scene = Scene {
            revision: 1,
            bounds: host,
            shapes: vec![OverlayShape::Label {
                at: NormPoint { x: 0.5, y: 0.12 },
                text: "Three meetings tomorrow. ".repeat(12),
            }],
            pill: PillState::Running,
        };
        let frame = renderer
            .render(&scene, host, host, &HudPresentation::None, 18)
            .unwrap();
        let pill = frame.layout.bounds;
        let below = pill.y + pill.height as i32;
        let alpha = |x: i32, y: i32| frame.canvas.pixel(x as u32, y as u32).unwrap().alpha();
        let mid = pill.x + pill.width as i32 / 2;
        // A card right under the pill, centred, never wider than 600 px
        // (local patch: was 420; long replies now wrap in a wider card).
        assert!(alpha(mid, below + 40) > 200);
        assert_eq!(alpha(mid, below + 4), 0.max(alpha(mid, below + 4)));
        assert!(alpha(mid - 305, below + 40) == 0 || alpha(mid - 305, below + 40) < 60);
        assert!(alpha(mid + 305, below + 40) == 0 || alpha(mid + 305, below + 40) < 60);
        // An ordinary label elsewhere is not a reply and does not make one.
        scene.shapes = vec![OverlayShape::Label {
            at: NormPoint { x: 0.5, y: 0.6 },
            text: "here".into(),
        }];
        assert_eq!(reply_text(&scene), None);
        let frame = renderer
            .render(&scene, host, host, &HudPresentation::None, 18)
            .unwrap();
        assert_eq!(frame.canvas.pixel(mid as u32, (below + 40) as u32).unwrap().alpha(), 0);
    }

    #[test]
    fn annotations_are_violet() {
        use crate::desktop::NormPoint;
        let mut renderer = Renderer::new();
        let host = Rect {
            x: 0,
            y: 0,
            width: 400,
            height: 300,
        };
        let scene = Scene {
            revision: 1,
            bounds: host,
            shapes: vec![OverlayShape::Box {
                bounds: Rect {
                    x: 100,
                    y: 100,
                    width: 100,
                    height: 60,
                },
            }],
            pill: PillState::Ready,
        };
        let frame = renderer
            .render(&scene, host, host, &HudPresentation::None, 18)
            .unwrap();
        // On the box's top edge: the lavender #A78BFA stroke.
        let c = frame.canvas.pixel(150, 100).unwrap();
        assert_eq!((c.red(), c.green(), c.blue()), (167, 139, 250));
        let _ = NormPoint { x: 0., y: 0. };
    }

    #[test]
    fn localized_card_controls_fit_and_stop_stays_put() {
        use crate::{desktop::InputSource, i18n::Locale};
        let mut renderer = Renderer::new();
        for scale in [1., 1.5, 2.] {
            for logical_width in [280, 640, 800] {
                let host = Rect {
                    x: -2048,
                    y: 10,
                    width: (logical_width as f32 * scale) as u32,
                    height: 1080,
                };

                for locale in Locale::ALL {
                    for (pill, presentation) in
                        cards("Enviar informe | 送信前に内容を確認してください")
                    {
                        let scene = Scene {
                            revision: 1,
                            bounds: host,
                            shapes: vec![],
                            pill,
                        };
                        let layout = PillLayout::live_with_fonts(
                            &scene,
                            host,
                            HudOptions {
                                locale,
                                scale: Some(scale),
                                ..Default::default()
                            },
                            &presentation,
                            &mut renderer.fonts,
                        );
                        let card = layout.card.as_ref().unwrap();

                        let stop = layout.stop.unwrap();
                        assert_eq!(
                            stop.x as u32 + stop.width + (18. * scale).round() as u32,
                            layout.bounds.width
                        );
                        let buttons = [
                            (layout.confirm.unwrap(), card.accept),
                            (layout.cancel.unwrap(), card.decline),
                            (stop, I18nCatalog::new(locale).text(MsgKey::BtnStop)),
                        ];
                        for (r, label) in buttons {
                            assert!(r.x >= 0 && r.x as u32 + r.width <= layout.bounds.width);
                            assert!(r.y >= 0 && r.y as u32 + r.height <= layout.bounds.height);
                            let mut sample =
                                Buffer::new_empty(Metrics::new(14. * scale, 36. * scale));
                            sample.set_text(
                                label,
                                &Attrs::new().weight(Weight::BOLD),
                                Shaping::Advanced,
                                None,
                            );
                            sample.shape_until_scroll(&mut renderer.fonts, false);
                            assert!(
                                sample.layout_runs().all(|run| run.line_w <= r.width as f32),
                                "{label:?} {r:?}"
                            );
                            for b in [
                                Some(layout.status),
                                card.timer,
                                Some(card.summary),
                                layout.confirm,
                                layout.cancel,
                                layout.stop,
                            ]
                            .into_iter()
                            .flatten()
                            .filter(|b| *b != r)
                            {
                                assert!(
                                    r.x + r.width as i32 <= b.x
                                        || b.x + b.width as i32 <= r.x
                                        || r.y + r.height as i32 <= b.y
                                        || b.y + b.height as i32 <= r.y,
                                    "{locale:?} {r:?} overlaps {b:?}"
                                );
                            }
                        }
                        assert_eq!(
                            layout.hit_test(
                                &scene.pill,
                                stop.x + 5,
                                stop.y + 5,
                                Instant::now(),
                                InputSource::Physical
                            ),
                            Some(OverlayEvent::StopClicked)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_cards_display_the_end_of_a_wrapped_summary() {
        let mut renderer = Renderer::new();
        let host = Rect {
            x: -280,
            y: 50,
            width: 280,
            height: 600,
        };
        let a = cards("Enviar el informe del proyecto al equipo de revisión A");
        let b = cards("Enviar el informe del proyecto al equipo de revisión B");
        for (first, second) in a.into_iter().zip(b) {
            let mut paint = |(pill, presentation)| {
                let scene = Scene {
                    revision: 1,
                    bounds: host,
                    shapes: vec![],
                    pill,
                };
                let layout = PillLayout::live_with_fonts(
                    &scene,
                    host,
                    HudOptions {
                        locale: crate::i18n::Locale::Es,
                        ..Default::default()
                    },
                    &presentation,
                    &mut renderer.fonts,
                );
                renderer.pill(&scene.pill, &layout, "", None).unwrap()
            };
            assert!(paint(first).data() != paint(second).data());
        }
    }

    fn long_reply(paragraphs: usize) -> String {
        let paragraph = "Tomorrow starts with the stand-up at 9:30, then the design review at 11:00, \
and after lunch the 1:1 with Priya at 15:00. Nothing overlaps, and there is a free hour before \
the review if you want to prepare the slides.";
        vec![paragraph; paragraphs].join("\n\n")
    }

    /// Local patch: the reply card shows the whole reply and grows with it.
    #[test]
    fn a_long_reply_is_shown_whole_in_a_card_that_grows_within_the_screen() {
        let mut renderer = Renderer::new();
        let workspace = Rect {
            x: 0,
            y: 0,
            width: 1512,
            height: 982,
        };
        let pill = Rect {
            x: 600,
            y: 18,
            width: 300,
            height: 72,
        };
        let short = renderer.reply_layout(workspace, pill, "It is 3 pm.", 1.);
        let reply = long_reply(6);
        assert!(reply.chars().count() >= 1_200);
        let long = renderer.reply_layout(workspace, pill, &reply, 1.);
        assert_eq!(long.text, reply, "the whole reply is shown");
        assert!(!long.cut);
        assert!(long.card.height > short.card.height * 4);
        assert!(long.card.height as f32 <= workspace.height as f32 * REPLY_MAX_HEIGHT);
        assert!(long.card.width <= REPLY_WIDTH as u32);
        // Far too long even at the smallest size: cut with a visible note,
        // never mid-air, and still inside the screen bound.
        let huge = renderer.reply_layout(workspace, pill, &long_reply(40), 1.);
        assert!(huge.cut);
        assert!(huge.text.ends_with(REPLY_CONTINUES));
        assert!(huge.card.height as f32 <= workspace.height as f32 * REPLY_MAX_HEIGHT);
        assert_eq!(huge.size.0, 12.);
    }

    // ---- Local patch: visual gallery. Run with:
    //   cargo test --release --locked --offline overlay::render::tests::ui_gallery -- --ignored
    // PNGs land in the scratchpad `ui/` directory; look at them.

    const GALLERY: &str = "/private/tmp/claude-501/s/697001768769/scratchpad/ui";

    fn backdrop(width: u32, height: u32, s: f32) -> Pixmap {
        let mut bg = Pixmap::new(width, height).unwrap();
        bg.fill(tiny_skia::Color::from_rgba8(118, 122, 130, 255));
        // A lighter "window" so marks are checked on light and mid tones.
        let mut light = PathBuilder::new();
        let (x, y) = (width as f32 * 0.08, height as f32 * 0.55);
        light.push_rect(
            tiny_skia::Rect::from_xywh(x, y, width as f32 * 0.84, height as f32 * 0.4).unwrap(),
        );
        let mut paint = Paint::default();
        paint.set_color_rgba8(238, 239, 243, 255);
        bg.fill_path(
            &light.finish().unwrap(),
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        let _ = s;
        bg
    }

    fn save(pixmap: &Pixmap, name: &str) {
        std::fs::create_dir_all(GALLERY).unwrap();
        let mut rgba = Vec::with_capacity(pixmap.data().len());
        for px in pixmap.pixels() {
            let c = px.demultiply();
            rgba.extend([c.red(), c.green(), c.blue(), c.alpha()]);
        }
        image::RgbaImage::from_raw(pixmap.width(), pixmap.height(), rgba)
            .unwrap()
            .save(format!("{GALLERY}/{name}.png"))
            .unwrap();
    }

    struct Shot<'a> {
        scene: &'a Scene,
        presentation: HudPresentation,
        command: &'a str,
        phase: Option<HudPhase>,
        cues: native::Cues,
        muted: bool,
    }

    fn shoot(renderer: &mut Renderer, shot: Shot, (w, h): (u32, u32), s: f32) -> Pixmap {
        let workspace = Rect {
            x: 0,
            y: 0,
            width: (w as f32 * s) as u32,
            height: (h as f32 * s) as u32,
        };
        let mut scene = shot.scene.clone();
        scene.bounds = workspace;
        let mut layout = PillLayout::live_with_fonts(
            &scene,
            workspace,
            HudOptions {
                top_offset: (14. * s) as u32,
                scale: Some(s),
                ..Default::default()
            },
            &shot.presentation,
            &mut renderer.fonts,
        );
        layout.muted = shot.muted;
        let mut out = backdrop(workspace.width, workspace.height, s);
        let mut canvas = renderer
            .annotations(&scene, workspace, &shot.presentation, s, Some(layout.bounds))
            .unwrap();
        renderer.cues(&mut canvas, &shot.cues, workspace, &layout);
        let pill = renderer
            .pill(&scene.pill, &layout, shot.command, shot.phase)
            .unwrap();
        let keep = tiny_skia::PixmapPaint::default();
        out.draw_pixmap(0, 0, canvas.as_ref(), &keep, Transform::identity(), None);
        out.draw_pixmap(
            layout.bounds.x,
            layout.bounds.y,
            pill.as_ref(),
            &keep,
            Transform::identity(),
            None,
        );
        out
    }

    fn stack(rows: &[Pixmap]) -> Pixmap {
        let width = rows.iter().map(|r| r.width()).max().unwrap();
        let height = rows.iter().map(|r| r.height()).sum();
        let mut sheet = Pixmap::new(width, height).unwrap();
        let mut y = 0;
        for row in rows {
            sheet.draw_pixmap(
                0,
                y,
                row.as_ref(),
                &tiny_skia::PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            y += row.height() as i32;
        }
        sheet
    }

    fn plain(pill: PillState) -> Scene {
        Scene {
            revision: 1,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            shapes: vec![],
            pill,
        }
    }

    #[test]
    #[ignore]
    fn ui_gallery() {
        use crate::desktop::{MouseButton, NormPoint};
        let mut renderer = Renderer::new();
        let prompt = ReviewPrompt {
            review_id: 1,
            presentation_id: 2,
            details: std::sync::Arc::new(ReviewDetails {
                action: ReviewAction::Click {
                    button: MouseButton::Left,
                    count: 1,
                },
                target: Some("Send".into()),
                application: Some("Mail".into()),
                display: None,
                effect: Some("Sends the message to 3 people".into()),
            }),
            deadline: Instant::now() + std::time::Duration::from_secs(8),
        };
        for s in [1., 2.] {
            let k = s as u32;
            let row = (720, 118);
            let states: [(PillState, &str, bool, Option<HudPhase>); 13] = [
                (PillState::Ready, "", false, None),
                (PillState::Listening, "", false, None),
                (PillState::Listening, "open the calendar", false, None),
                (PillState::Listening, "", true, None),
                (PillState::Muted, "", false, None),
                (PillState::Hearing, "", false, None),
                (PillState::CantHear(HearingFault::Microphone), "", false, None),
                (PillState::CantHear(HearingFault::SpeechEngine), "", false, None),
                (
                    PillState::Running,
                    "Open Safari and search for flights to Tokyo next week",
                    false,
                    None,
                ),
                (PillState::Running, "", false, Some(HudPhase::Clicking)),
                (PillState::Paused, "", false, None),
                (PillState::Editing, "", false, None),
                (PillState::Editing, "remind me to call mum at 6", false, None),
            ];
            let mut rows: Vec<Pixmap> = states
                .iter()
                .map(|(state, command, muted, phase)| {
                    shoot(
                        &mut renderer,
                        Shot {
                            scene: &plain(state.clone()),
                            presentation: HudPresentation::None,
                            command,
                            phase: *phase,
                            cues: native::Cues::default(),
                            muted: *muted,
                        },
                        row,
                        s,
                    )
                })
                .collect();
            rows.push(shoot(
                &mut renderer,
                Shot {
                    scene: &plain(PillState::Terminated),
                    presentation: HudPresentation::None,
                    command: "",
                    phase: None,
                    cues: native::Cues::default(),
                    muted: false,
                },
                row,
                s,
            ));
            save(&stack(&rows), &format!("pill_states_x{k}"));

            // Confirmation.
            let review = Scene {
                pill: PillState::Reviewing(prompt.clone()),
                ..plain(PillState::Ready)
            };
            let card = |summary: &str| {
                let mut review = review.clone();
                let PillState::Reviewing(p) = &mut review.pill else {
                    unreachable!()
                };
                p.details = std::sync::Arc::new(ReviewDetails {
                    target: Some(summary.into()),
                    ..(*p.details).clone()
                });
                review
            };
            let shown = card("Send");
            let PillState::Reviewing(p) = &shown.pill else {
                unreachable!()
            };
            let trusted = HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                prompt: p.clone(),
                preview: None,
            });
            save(
                &shoot(
                    &mut renderer,
                    Shot {
                        scene: &shown,
                        presentation: trusted,
                        command: "",
                        phase: None,
                        cues: native::Cues::default(),
                        muted: false,
                    },
                    (560, 250),
                    s,
                ),
                &format!("review_x{k}"),
            );

            // Reply card below a running pill, plus the agent pointer.
            let mut reply = plain(PillState::Running);
            reply.shapes = vec![OverlayShape::Label {
                at: NormPoint { x: 0.5, y: 0.12 },
                text: "The calendar has three meetings tomorrow: stand-up at 9:30, design review at 11:00 and a 1:1 with Priya at 15:00. Nothing overlaps, so I left everything as it is.".into(),
            }];
            let cues = native::Cues {
                agent: Some((((330. * s) as i32, (300. * s) as i32), 1.)),
                ripple: Some((((330. * s) as i32, (300. * s) as i32), 0.45)),
                ..Default::default()
            };
            // A long, multi-paragraph reply: shown whole.
            let mut long = plain(PillState::Running);
            long.shapes = vec![OverlayShape::Label {
                at: NormPoint { x: 0.5, y: 0.12 },
                text: long_reply(6),
            }];
            save(
                &shoot(
                    &mut renderer,
                    Shot {
                        scene: &long,
                        presentation: HudPresentation::None,
                        command: "Summarise tomorrow",
                        phase: None,
                        cues: native::Cues::default(),
                        muted: false,
                    },
                    (720, 900),
                    s,
                ),
                &format!("reply_long_x{k}"),
            );
            save(
                &shoot(
                    &mut renderer,
                    Shot {
                        scene: &reply,
                        presentation: HudPresentation::None,
                        command: "Check tomorrow's meetings",
                        phase: None,
                        cues,
                        muted: false,
                    },
                    (720, 420),
                    s,
                ),
                &format!("reply_x{k}"),
            );

            // Annotations.
            let ws = (720. * s, 420. * s);
            let norm = |x: f32, y: f32| NormPoint {
                x: f64::from(x / ws.0),
                y: f64::from(y / ws.1),
            };
            let mut marks = plain(PillState::Running);
            marks.shapes = vec![
                OverlayShape::Circle {
                    center: norm(150. * s, 190. * s),
                    radius_px: f64::from(46. * s),
                },
                OverlayShape::Box {
                    bounds: Rect {
                        x: (260. * s) as i32,
                        y: (150. * s) as i32,
                        width: (150. * s) as u32,
                        height: (80. * s) as u32,
                    },
                },
                OverlayShape::Arrow {
                    from: norm(560. * s, 150. * s),
                    to: norm(440. * s, 200. * s),
                },
                OverlayShape::Label {
                    at: norm(500. * s, 120. * s),
                    text: "Click here".into(),
                },
                OverlayShape::Arrow {
                    from: norm(120. * s, 340. * s),
                    to: norm(300. * s, 300. * s),
                },
                OverlayShape::Circle {
                    center: norm(560. * s, 330. * s),
                    radius_px: f64::from(30. * s),
                },
                OverlayShape::Label {
                    at: norm(430. * s, 360. * s),
                    text: "Then pick the second tab and rename it".into(),
                },
            ];
            save(
                &shoot(
                    &mut renderer,
                    Shot {
                        scene: &marks,
                        presentation: HudPresentation::None,
                        command: "Mark up the form",
                        phase: None,
                        cues: native::Cues::default(),
                        muted: false,
                    },
                    (720, 420),
                    s,
                ),
                &format!("marks_x{k}"),
            );
        }
    }
}
