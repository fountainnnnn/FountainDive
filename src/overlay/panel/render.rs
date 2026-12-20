//! Shape at device scale, lay out the rows, then crop pixels and hits to one viewport.
use cosmic_text::{
    Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, FontSystem, Metrics, Shaping,
    SwashCache, Weight, Wrap,
};
use tiny_skia::{PathBuilder, Pixmap, PixmapPaint, Transform};

use super::*;
use crate::{
    i18n::measure::measure_width,
    overlay::{
        OverlayError,
        render::{draw_buffer, face, fill, rounded, stroke},
    },
};

const INK: Color = Color::rgb(244, 241, 234);
const SECONDARY: Color = Color::rgb(194, 191, 184);
const VERMILION: Color = Color::rgb(217, 78, 40);
const ACTION_INK: Color = Color::rgb(255, 182, 156);
const PAUSE: Color = Color::rgb(255, 211, 148);

pub fn render(
    panel: &QuickPanel,
    locale: Locale,
    anchor: Rect,
    workspace: Rect,
    scale: f32,
    fonts: &mut FontSystem,
) -> Result<PanelView, OverlayError> {
    let mut model = panel.clone();
    model.settings.locale = locale;
    Popover::default().render(
        &model,
        model.settings.hud_style,
        anchor,
        workspace,
        scale,
        fonts,
    )
}

#[derive(Clone, Copy)]
enum Type {
    Body,
    Value,
    Hint,
    Route,
}

struct Label {
    buffer: Buffer,
    width: f32,
    height: f32,
}

impl Label {
    fn shape(fonts: &mut FontSystem, text: &str, kind: Type, max: f32, s: f32) -> Self {
        let (size, line, weight) = match kind {
            Type::Body => (14., 20., Weight::NORMAL),
            Type::Value => (14., 20., Weight::SEMIBOLD),
            Type::Hint | Type::Route => (13., 18., Weight::MEDIUM),
        };
        let mut buffer = Buffer::new_empty(Metrics::new(size * s, line * s));
        buffer.set_size(Some((max * s).floor().max(1.)), None);
        buffer.set_wrap(Wrap::WordOrGlyph);
        if matches!(kind, Type::Route) {
            buffer.set_ellipsize(Ellipsize::Middle(EllipsizeHeightLimit::Lines(1)));
        }
        buffer.set_text(text, &Attrs::new().weight(weight), Shaping::Advanced, None);
        buffer.shape_until_scroll(fonts, false);
        let (width, height) = buffer.layout_runs().fold((0_f32, 0_f32), |(w, _), r| {
            (w.max(r.line_w), r.line_top + r.line_height)
        });
        Self {
            buffer,
            width: width.ceil() / s,
            height: height.ceil() / s,
        }
    }
}

#[derive(Clone, Copy)]
enum Symbol {
    Status(SessionState),
    Pending,
    Pause,
    Resume,
    Mic(bool),
    Stop,
    Check,
    Forward,
    Back,
}

enum Content {
    Target(PanelTarget, bool),
    Text(Box<Buffer>, Color),
    Icon(Symbol),
    Divider,
}

struct Item {
    // Logical edges are rounded once, using the same transform for paint and input.
    rect: [f32; 4],
    content: Content,
}

struct Sheet<'a> {
    fonts: &'a mut FontSystem,
    locale: I18nCatalog,
    s: f32,
    width: f32,
    right: f32,
    y: f32,
    items: Vec<Item>,
}

fn mode_label(mode: ExecutionMode) -> MsgKey {
    match mode {
        ExecutionMode::Guide => MsgKey::ModeGuide,
        ExecutionMode::DryRun => MsgKey::ModeDryRun,
        ExecutionMode::StepConfirm => MsgKey::ModeStepConfirm,
        ExecutionMode::Standard => MsgKey::ModeStandard,
    }
}

fn pacing_label(pacing: ActionPacing) -> MsgKey {
    match pacing {
        ActionPacing::Calm => MsgKey::PacingCalm,
        ActionPacing::Standard => MsgKey::PacingStandard,
        ActionPacing::Fast => MsgKey::PacingFast,
    }
}

fn strip(panel: &QuickPanel) -> [(MsgKey, Symbol, PanelAction); 3] {
    [
        if panel.state() == SessionState::Paused {
            (MsgKey::BtnResume, Symbol::Resume, PanelAction::Resume)
        } else {
            (MsgKey::BtnPause, Symbol::Pause, PanelAction::Pause)
        },
        (
            if panel.settings.muted {
                MsgKey::PanelMicOff
            } else {
                MsgKey::PanelMicOn
            },
            Symbol::Mic(panel.settings.muted),
            PanelAction::ToggleMute,
        ),
        (MsgKey::BtnStop, Symbol::Stop, PanelAction::Stop),
    ]
}

impl Sheet<'_> {
    fn label(&mut self, value: &str, kind: Type, width: f32) -> Label {
        Label::shape(self.fonts, value, kind, width, self.s)
    }

    fn add(&mut self, rect: [f32; 4], content: Content) {
        self.items.push(Item { rect, content });
    }

    fn text(&mut self, label: Label, left: f32, top: f32, ink: Color) {
        self.add(
            [left, top, label.width + 2., label.height],
            Content::Text(Box::new(label.buffer), ink),
        );
    }

    fn icon(&mut self, icon: Symbol, left: f32, center: f32) {
        self.add([left, center - 8., 16., 16.], Content::Icon(icon));
    }

    fn header(&mut self, panel: &QuickPanel) {
        let right = self.width - 16.;
        let jobs = self.label(&panel.jobs(), Type::Hint, (right - 48.) * 0.5);
        let x = right - jobs.width;
        let gap = if panel.permission_pending { 24. } else { 12. };
        let status = self.label(panel.status_label(), Type::Value, x - 38. - gap);
        let height = status.height.max(jobs.height);
        let center = 14. + height / 2.;
        self.icon(Symbol::Status(panel.state()), 16., center);
        self.text(status, 38., 14., INK);
        if panel.permission_pending {
            self.icon(Symbol::Pending, x - 18., center);
        }
        let top = center - jobs.height / 2.;
        self.text(jobs, x, top, SECONDARY);
        let route = self.label(panel.route(), Type::Route, right - 38.);
        self.y = 18. + height;
        let bottom = self.y + route.height;
        self.text(route, 38., self.y, SECONDARY);
        self.y = bottom + 8.;
    }

    fn immediate(&mut self, panel: &QuickPanel, labels: [Label; 3]) {
        let room = self.width - 48.;
        let required = labels.each_ref().map(|l| l.width + 32.);
        let spare = room - required.iter().sum::<f32>();
        let even = required.iter().all(|w| *w <= room / 3.);
        let mut height = 40_f32;
        let mut left = 16.;
        for (mut label, (key, icon, action)) in labels.into_iter().zip(strip(panel)) {
            let stop = action == PanelAction::Stop;
            let width = if even {
                room / 3.
            } else if spare >= 0. {
                label.width + 32. + spare / 3.
            } else if stop {
                left = 16.;
                self.y += height + 4.;
                height = 40.;
                self.width - 32.
            } else {
                (self.width - 40.) / 2.
            };
            if label.width + 24. > width {
                label = self.label(self.locale.text(key), Type::Value, width - 24.);
            }
            height = height.max(label.height + 12.);
            self.add(
                [left, self.y, width, height],
                Content::Target(PanelTarget::Action(action), false),
            );
            let x = left + (width - label.width - 20.) / 2.;
            self.icon(icon, x, self.y + height / 2.);
            let top = self.y + (height - label.height) / 2.;
            self.text(label, x + 20., top, if stop { ACTION_INK } else { INK });
            left += width + 8.;
        }
        self.y += height;
    }

    fn divider(&mut self) {
        self.add([24., self.y + 8., self.right - 32., 1.], Content::Divider);
        self.y += 16.;
    }

    fn row(
        &mut self,
        title: &str,
        value: Option<&str>,
        target: Option<PanelTarget>,
        selected: bool,
        detail: Option<&str>,
    ) {
        let back = target == Some(PanelTarget::Back);
        let disclosure = matches!(
            target,
            Some(
                PanelTarget::Mode | PanelTarget::Pacing | PanelTarget::Language | PanelTarget::Skin
            )
        );
        let x = if back { 44. } else { 24. };
        let right = self.right - if selected || disclosure { 24. } else { 8. };
        let room = right - x;
        let title_label = self.label(title, Type::Body, room);
        let value = value.map(|s| self.label(s, Type::Value, room));
        let stack = value.as_ref().is_some_and(|v| {
            title_label.height > 21.
                || v.height > 21.
                || measure_width(self.fonts, title, 14. * self.s).ceil() / self.s + 12. + v.width
                    > room
        });
        let mut height = title_label.height;
        if let Some(v) = &value {
            height = if stack {
                height + v.height
            } else {
                height.max(v.height)
            };
        }
        let detail = detail.map(|s| self.label(s, Type::Hint, room));
        let h = (height + detail.as_ref().map_or(0., |d| d.height + 2.) + 12.).max(36.);
        let center = self.y + h / 2.;
        let top = if detail.is_none() {
            center - height / 2.
        } else {
            self.y + 6.
        };
        let ink = if target.is_some() { INK } else { SECONDARY };
        if let Some(target) = target {
            self.add(
                [16., self.y, self.right - 16., h],
                Content::Target(target, selected),
            );
        }
        if selected || disclosure {
            self.icon(
                if selected {
                    Symbol::Check
                } else {
                    Symbol::Forward
                },
                self.right - 20.,
                center,
            );
        }
        if back {
            self.icon(Symbol::Back, 22., center);
        }
        if let Some(value) = value {
            let left = right - value.width;
            let y = if stack { top + title_label.height } else { top };
            self.text(value, left, y, ink);
        }
        self.text(title_label, x, top, ink);
        if let Some(detail) = detail {
            self.text(detail, x, top + height + 2., SECONDARY);
        }
        self.y += h;
    }

    fn footer(&mut self) {
        let quit = self.label(
            self.locale.text(MsgKey::PanelQuit),
            Type::Value,
            self.right * 0.4,
        );
        let quit_left = self.right - quit.width - 16.;
        let console = self.label(
            self.locale.text(MsgKey::PanelOpenConsole),
            Type::Value,
            quit_left - 44.,
        );
        let h = (console.height.max(quit.height) + 12.).max(40.);
        for (label, x, action) in [
            (console, 16., PanelAction::OpenConsole),
            (quit, quit_left, PanelAction::Quit),
        ] {
            self.add(
                [x, self.y, label.width + 16., h],
                Content::Target(PanelTarget::Action(action), false),
            );
            let top = self.y + (h - label.height) / 2.;
            self.text(label, x + 8., top, INK);
        }
        self.y += h;
    }

    fn main(&mut self, model: &QuickPanel, style: HudStyle, last_visible: HudStyle) {
        use PanelTarget::*;
        let l = self.locale;
        let settings = &model.settings;
        if model.permission_pending {
            self.row(
                l.text(MsgKey::PanelOpenPerm),
                None,
                Some(Action(PanelAction::ShowAgentPermission)),
                false,
                None,
            );
        }
        self.divider();
        self.row(
            l.text(MsgKey::PanelMode),
            Some(l.text(mode_label(settings.mode))),
            Some(Mode),
            false,
            None,
        );
        self.row(
            l.text(MsgKey::PanelPacing),
            Some(l.text(pacing_label(settings.pacing))),
            Some(Pacing),
            false,
            None,
        );
        let replay = model.replay_action().map(Action);
        let reason = if model.replay_busy() {
            MsgKey::PanelReplayBusy
        } else {
            MsgKey::PanelNoTrace
        };
        let reason = replay.is_none().then(|| l.text(reason));
        self.row(l.text(MsgKey::BtnReplay), reason, replay, false, None);
        self.divider();
        self.row(
            l.text(MsgKey::PanelLanguage),
            Some(l.locale.native_name()),
            Some(Language),
            false,
            None,
        );
        let builtin = SkinId::default();
        if style == HudStyle::Companion
            && (settings.skin != builtin || model.available_skins.iter().any(|id| id != &builtin))
        {
            let name = if settings.skin == builtin {
                l.text(MsgKey::PanelSkinDefault)
            } else {
                settings.skin.as_str()
            };
            self.row(
                l.text(MsgKey::PanelSkin),
                Some(name),
                Some(Skin),
                false,
                None,
            );
        }
        let (key, style) = if settings.hud_style == HudStyle::TrayOnly {
            (MsgKey::PanelShowHud, last_visible)
        } else {
            (MsgKey::PanelTrayOnly, HudStyle::TrayOnly)
        };
        self.row(
            l.text(key),
            (style == HudStyle::TrayOnly).then(|| l.text(MsgKey::TuiOff)),
            Some(Action(PanelAction::SetHudStyle(style))),
            false,
            None,
        );
        self.row(
            l.text(MsgKey::PanelResetSession),
            None,
            Some(Action(PanelAction::ResetSession)),
            false,
            None,
        );
        self.divider();
        self.footer();
    }

    fn choices(&mut self, model: &QuickPanel, picker: &PanelTarget, notice: Option<MsgKey>) {
        use PanelAction::*;
        use PanelTarget::*;
        let l = self.locale;
        let settings = &model.settings;
        match picker {
            Mode => {
                for (mode, desc) in [
                    (ExecutionMode::Guide, MsgKey::ModeGuideDesc),
                    (ExecutionMode::DryRun, MsgKey::ModeDryRunDesc),
                    (ExecutionMode::StepConfirm, MsgKey::ModeStepDesc),
                    (ExecutionMode::Standard, MsgKey::ModeStdDesc),
                ] {
                    self.row(
                        l.text(mode_label(mode)),
                        None,
                        Some(Action(SetMode(mode))),
                        mode == settings.mode,
                        Some(l.text(desc)),
                    );
                }
            }
            Pacing => {
                for pacing in [
                    ActionPacing::Calm,
                    ActionPacing::Standard,
                    ActionPacing::Fast,
                ] {
                    self.row(
                        l.text(pacing_label(pacing)),
                        None,
                        Some(Action(SetPacing(pacing))),
                        pacing == settings.pacing,
                        None,
                    );
                }
            }
            Language => {
                for locale in Locale::ALL {
                    self.row(
                        locale.native_name(),
                        None,
                        Some(Action(SetLocale(locale))),
                        l.locale == locale,
                        None,
                    );
                }
            }
            Skin => {
                let builtin = SkinId::default();
                if let Some(key) = notice {
                    self.row(l.text(key), None, None, false, None);
                }
                self.row(
                    l.text(MsgKey::PanelSkinDefault),
                    None,
                    Some(Action(SelectSkin(builtin.clone()))),
                    settings.skin == builtin,
                    None,
                );
                for skin in model.available_skins.iter().filter(|s| **s != builtin) {
                    self.row(
                        skin.as_str(),
                        None,
                        Some(Action(SelectSkin(skin.clone()))),
                        skin == &settings.skin,
                        None,
                    );
                }
            }
            _ => unreachable!(),
        }
    }
}

fn position(style: HudStyle, anchor: Rect, host: Rect, width: u32, height: u32, s: f32) -> Rect {
    let gap = (8. * s).round() as i32;
    let right = host.x + host.width as i32;
    let bottom = host.y + host.height as i32;
    let center = anchor.x + (anchor.width / 2) as i32;
    let mut x = center - (width / 2) as i32;
    let mut y;
    let mut height = height.min(host.height);
    let left_side = anchor.x - gap - width as i32;
    let right_side = anchor.x + anchor.width as i32 + gap;
    if style == HudStyle::TrayOnly {
        let inset = (12. * s).round() as i32;
        x = right - width as i32 - inset;
        y = host.y + inset;
    } else if style == HudStyle::Companion
        && (left_side >= host.x || right_side + width as i32 <= right)
    {
        x = if center < host.x + host.width as i32 / 2 {
            right_side
        } else {
            left_side
        };
        y = anchor.y + anchor.height as i32 / 2 - height as i32 / 2;
    } else {
        let under = anchor.y + anchor.height as i32 + gap;
        let above = anchor.y - gap - host.y;
        let below = bottom - under;
        let up = below < height as i32 && above > below;
        let space = above.max(below);
        if space as f32 >= 160. * s {
            height = height.min(space as u32);
        }
        y = if up {
            anchor.y - gap - height as i32
        } else {
            under
        };
    }
    y = y.clamp(host.y, bottom - height as i32);
    Rect {
        x: x.clamp(host.x, right - width as i32),
        y,
        width,
        height,
    }
}

impl Popover {
    pub(in crate::overlay) fn render(
        &mut self,
        model: &QuickPanel,
        style: HudStyle,
        anchor: Rect,
        host: Rect,
        scale: f32,
        fonts: &mut FontSystem,
    ) -> Result<PanelView, OverlayError> {
        let s = if scale.is_finite() {
            scale.clamp(0.5, 3.)
        } else {
            1.
        };
        let px = |v: f32| (v * s).round() as u32;
        let locale = I18nCatalog::new(model.settings.locale);
        let labels = strip(model)
            .map(|(key, _, _)| Label::shape(fonts, locale.text(key), Type::Value, 384., s));
        let natural = 48. + labels.iter().map(|label| label.width + 32.).sum::<f32>();
        let width = px(natural.clamp(336., 384.)).min(host.width);
        let mut sheet = Sheet {
            fonts,
            locale,
            s,
            width: width as f32 / s,
            right: width as f32 / s - 16.,
            y: 0.,
            items: Vec::new(),
        };
        if self.picker.is_some() {
            sheet.y = 12.;
            sheet.row(
                locale.text(MsgKey::TuiBack),
                None,
                Some(PanelTarget::Back),
                false,
                None,
            );
        } else {
            sheet.header(model);
            sheet.immediate(model, labels);
        }
        let split = sheet.items.len();
        let top = sheet.y;
        let mut bounds;
        loop {
            if let Some((picker, _, _)) = &self.picker {
                sheet.choices(model, picker, self.skin_notice);
            } else {
                sheet.main(model, style, self.last_visible);
            }
            let height = px(sheet.y + 16.);
            bounds = position(style, anchor, host, width, height, s);
            if let Some((_, old_y, _)) = self.picker {
                let bottom = host.y + host.height as i32;
                let min_height = px(128.).min(bounds.height);
                bounds.y = old_y.clamp(host.y, bottom - min_height as i32);
                bounds.height = bounds.height.min((bottom - bounds.y) as u32);
            }
            if bounds.height >= height || sheet.right < sheet.width - 16. {
                break;
            }
            // Make room for the thumb's 24 LU hit track only on overflow.
            sheet.right = sheet.width - 24.;
            sheet.items.truncate(split);
            sheet.y = top;
        }
        let pixels = Pixmap::new(width, bounds.height)
            .ok_or_else(|| OverlayError::Backend(format!("panel pixmap {bounds:?}")))?;
        let radius_px = px(18.).min(width.min(bounds.height) / 2);
        let mut view = PanelView {
            pixels,
            bounds,
            radius_px,
            hits: Vec::new(),
            scroll: None,
        };
        face(&mut view.pixels, radius_px, s, 245);
        let first = px(top).min(bounds.height);
        let last = bounds.height.saturating_sub(px(16.)).max(first);
        let visible = last - first;
        let content = px(sheet.y).saturating_sub(first);
        let max = content.saturating_sub(visible);
        self.offset = self.offset.min(max);
        let cache = self.cache.get_or_insert_with(SwashCache::new);
        let mut painter = Painter {
            fonts: sheet.fonts,
            cache,
            s,
            hits: &mut view.hits,
            hovered: self.hovered.as_ref(),
        };
        let (header, body) = sheet.items.split_at_mut(split);
        painter.paint(&mut view.pixels, header, 0, 0);
        if let Some(mut viewport) = Pixmap::new(width, visible) {
            painter.paint(&mut viewport, body, first, self.offset);
            view.pixels.draw_pixmap(
                0,
                first as i32,
                viewport.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        }
        if max > 0 && visible > 0 {
            let h = ((visible as f32 * visible as f32 / content as f32).round() as u32)
                .max(px(24.))
                .min(visible.saturating_sub(1));
            let dy = ((visible - h) as f32 * self.offset as f32 / max as f32).round() as i32;
            let track = Rect {
                x: width as i32 - px(24.) as i32,
                y: first as i32,
                width: px(24.),
                height: visible,
            };
            let thumb = Rect {
                y: track.y + dy,
                height: h,
                ..track
            };
            let visual = Rect {
                x: width as i32 - px(14.) as i32,
                width: px(5.),
                ..thumb
            };
            if let Some(path) = rounded(visual, 3. * s) {
                fill(&mut view.pixels, &path, SECONDARY);
            }
            view.scroll = Some(Scrollbar {
                track,
                thumb,
                max,
                step: px(36.),
            });
        }
        Ok(view)
    }
}

struct Painter<'a> {
    fonts: &'a mut FontSystem,
    cache: &'a mut SwashCache,
    s: f32,
    hits: &'a mut Vec<(Rect, PanelTarget)>,
    hovered: Option<&'a PanelTarget>,
}

impl Painter<'_> {
    fn paint(&mut self, pixels: &mut Pixmap, items: &mut [Item], top: u32, offset: u32) {
        let s = self.s;
        let px = |v: f32| (v * s).round() as i32;
        for Item {
            rect: [x, y, w, h],
            content,
        } in items
        {
            let b = Rect {
                x: px(*x),
                y: px(*y) - (top + offset) as i32,
                width: (px(*x + *w) - px(*x)).max(0) as u32,
                height: (px(*y + *h) - px(*y)).max(0) as u32,
            };
            let bottom = (b.y + b.height as i32).min(pixels.height() as i32);
            if bottom <= b.y.max(0) {
                continue;
            }
            match content {
                Content::Target(target, selected) => {
                    let hit = Rect {
                        y: b.y.max(0) + top as i32,
                        height: (bottom - b.y.max(0)) as u32,
                        ..b
                    };
                    self.hits.push((hit, target.clone()));
                    if let Some(path) = rounded(b, 9. * s) {
                        if *selected {
                            fill(pixels, &path, Color::rgb(53, 53, 57));
                        }
                        if self.hovered == Some(target) {
                            fill(pixels, &path, Color::rgba(244, 241, 234, 16));
                        }
                    }
                }
                Content::Text(buffer, ink) => {
                    draw_buffer((self.fonts, self.cache), pixels, b, *ink, buffer)
                }
                Content::Icon(icon) => icon.draw(pixels, b, s),
                Content::Divider => {
                    if let Some(path) = rounded(Rect { height: 1, ..b }, 0.) {
                        fill(pixels, &path, Color::rgba(244, 241, 234, 36));
                    }
                }
            }
        }
    }
}

impl Symbol {
    fn draw(self, dst: &mut Pixmap, b: Rect, s: f32) {
        let x = b.x as f32;
        let y = b.y as f32;
        let line = |dst: &mut Pixmap, points: &[(f32, f32)], color, width| {
            let mut path = PathBuilder::new();
            path.move_to(x + points[0].0 * s, y + points[0].1 * s);
            for &(u, v) in &points[1..] {
                path.line_to(x + u * s, y + v * s);
            }
            if let Some(path) = path.finish() {
                stroke(dst, &path, color, width * s);
            }
        };
        let circle = |r| PathBuilder::from_circle(x + 8. * s, y + 8. * s, r * s).unwrap();
        match self {
            Self::Status(SessionState::Paused) | Self::Pause => {
                for x in [5., 11.] {
                    line(dst, &[(x, 3.), (x, 13.)], PAUSE, 2.8);
                }
            }
            Self::Status(SessionState::Listening) => {
                for (x, h) in [(3., 2.), (8., 5.), (13., 2.)] {
                    line(dst, &[(x, 8. - h), (x, 8. + h)], INK, 2.);
                }
            }
            Self::Status(SessionState::Running) => {
                fill(dst, &circle(6.), VERMILION);
                line(dst, &[(8., 6.), (8., 10.)], INK, 2.);
            }
            Self::Status(_) => stroke(dst, &circle(5.), INK, 1.6 * s),
            Self::Pending => fill(dst, &circle(3.), VERMILION),
            Self::Stop => {
                let inset = (3. * s).round() as i32;
                let side = (10. * s).round() as u32;
                if let Some(path) = rounded(
                    Rect {
                        x: b.x + inset,
                        y: b.y + inset,
                        width: side,
                        height: side,
                    },
                    2. * s,
                ) {
                    fill(dst, &path, VERMILION);
                }
            }
            Self::Resume => line(dst, &[(4., 2.), (13., 8.), (4., 14.), (4., 2.)], INK, 1.8),
            Self::Forward => line(dst, &[(6., 4.), (10., 8.), (6., 12.)], SECONDARY, 1.6),
            Self::Back => line(dst, &[(10., 4.), (6., 8.), (10., 12.)], SECONDARY, 1.6),
            Self::Check => line(dst, &[(2., 8.), (6., 12.), (14., 4.)], INK, 2.),
            Self::Mic(muted) => {
                line(dst, &[(8., 3.), (8., 7.)], INK, 4.);
                line(
                    dst,
                    &[(3., 7.), (4., 10.), (8., 12.), (12., 10.), (13., 7.)],
                    INK,
                    1.6,
                );
                line(dst, &[(8., 12.), (8., 15.)], INK, 1.6);
                if muted {
                    line(dst, &[(2., 2.), (14., 14.)], Color::rgb(20, 21, 24), 4.);
                    line(dst, &[(2., 2.), (14., 14.)], INK, 1.6);
                }
            }
        }
    }
}
