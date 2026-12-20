use super::*;
use crate::daemon::{AgentPermissionDecision, AgentPermissionRequest};
use crate::i18n::{I18nCatalog, Locale, MsgKey};
use crate::ui_copy::*;
use cosmic_text::{FontSystem, Weight};

// Keep AppKit's bottom-left point coordinates out of the pixel layout.
#[cfg(any(target_os = "macos", test))]
pub(super) mod appkit_geometry {
    pub fn top_inset(
        (y, height): (f64, f64),
        (visible_y, visible_height): (f64, f64),
        safe_top: f64,
        scale: f64,
    ) -> u32 {
        let menu = (y + height) - (visible_y + visible_height);
        (menu.max(safe_top).max(0.0) * scale.max(0.0)).ceil() as u32
    }

    pub fn flip_y(primary_height: f64, top: f64, height: f64) -> f64 {
        primary_height - top - height
    }

    pub fn local_pixel(x: f64, y: f64, height: f64, scale: f64) -> (i32, i32) {
        (
            (x * scale).floor() as i32,
            ((height - y) * scale).floor() as i32,
        )
    }
}

impl PillState {
    pub fn status(&self) -> &'static str {
        match self {
            Self::Ready => STATUS_READY,
            Self::Listening => STATUS_LISTENING,
            Self::Running => STATUS_RUNNING,
            Self::Paused => STATUS_PAUSED,
            Self::Editing => STATUS_EDITING,
            Self::Reviewing(_) => STATUS_REVIEWING,
            Self::Terminated => STATUS_TERMINATED,
            Self::Muted => STATUS_MUTED,
            Self::Hearing => STATUS_HEARING,
            Self::CantHear(HearingFault::Microphone) => STATUS_NO_MIC,
            Self::CantHear(HearingFault::SpeechEngine) => STATUS_NO_SPEECH,
        }
    }

    pub fn countdown(&self, now: Instant) -> Option<String> {
        self.review_timer(now, false)
    }

    pub(super) fn review_timer(&self, now: Instant, compact: bool) -> Option<String> {
        let seconds = self.review_seconds(now)?;
        Some(if compact {
            format!("{seconds}s")
        } else {
            FMT_AUTO_CANCEL.replace("{}", &seconds.to_string())
        })
    }

    pub(super) fn review_seconds(&self, now: Instant) -> Option<u64> {
        let Self::Reviewing(prompt) = self else {
            return None;
        };
        let remaining = prompt.deadline.saturating_duration_since(now);
        Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0))
    }
}

#[derive(Clone, Debug)]
pub(super) struct CardLayout {
    pub title: String,
    pub timer: Option<Rect>,
    pub detail: String,
    pub summary: Rect,
    pub accept: &'static str,
    pub decline: &'static str,
    pub scroll: u32,
    pub overflow: u32,
}

impl CardLayout {
    pub fn scroll_by(&mut self, rows: i32, scale: f32) -> bool {
        let next = self
            .scroll
            .saturating_add_signed((rows as f32 * 20. * scale).round() as i32)
            .min(self.overflow);
        let changed = self.scroll != next;
        self.scroll = next;
        changed
    }
}

fn line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn review_text(
    c: I18nCatalog,
    d: &ReviewDetails,
    preview: Option<&ConfirmPreview>,
) -> (String, String) {
    use crate::desktop::MouseButton;
    use MsgKey::*;
    use ReviewAction::*;
    let mut title = match &d.action {
        Move => c.text(ReviewMove).into(),
        Click { button, count } => c
            .text(ReviewClick)
            .replace(
                "{button}",
                c.text(match button {
                    MouseButton::Left => ReviewLeftButton,
                    MouseButton::Middle => ReviewMiddleButton,
                    MouseButton::Right => ReviewRightButton,
                }),
            )
            .replace("{count}", &count.to_string()),
        Drag => c.text(ReviewDrag).into(),
        Scroll { delta } => c.text(ReviewScroll).replace("{delta}", &delta.to_string()),
        Key { chord } => c
            .text(ReviewKey)
            .replace("{chord}", &line(&chord.join("+"))),
        Text { characters } => c
            .text(ReviewText)
            .replace("{count}", &characters.to_string()),
        Paste { characters: None } => c.text(ReviewPaste).into(),
        Paste {
            characters: Some(n),
        } => c.text(ReviewPasteText).replace("{count}", &n.to_string()),
        Wait { ms } => c.text(ReviewWait).replace("{ms}", &ms.to_string()),
        LaunchApp => c.text(ReviewLaunchApp).into(),
        OpenUrl => c.text(ReviewOpenUrl).into(),
        FocusWindow => c.text(ReviewFocusWindow).into(),
        Block { steps } => c.text(ReviewBlock).replace("{count}", &steps.to_string()),
    };
    if let Some(target) = d.target.as_deref().map(line).filter(|s| !s.is_empty()) {
        let target = if matches!(d.action, OpenUrl) {
            target.split(['?', '#']).next().unwrap_or_default()
        } else {
            &target
        };
        title.push_str(&format!("  {target}"));
    }
    let mut context = Vec::new();
    if let Some(app) = d.application.as_deref().map(line).filter(|s| !s.is_empty()) {
        context.push(app);
    }
    if let Some(index) = d.display {
        context.push(
            c.text(ReviewDisplay)
                .replace("{number}", &index.saturating_add(1).to_string()),
        );
    }
    if let Some(preview) = preview {
        let point = |(x, y): (i32, i32)| {
            c.text(ReviewPoint)
                .replace("{x}", &x.to_string())
                .replace("{y}", &y.to_string())
        };
        context.push(match preview.geometry {
            PreviewGeometry::Target(target) => point(target.point),
            PreviewGeometry::Drag { from, to } => c
                .text(ReviewVector)
                .replace("{from}", &point(from))
                .replace("{to}", &point(to)),
        });
    }
    let mut lines = Vec::new();
    if !context.is_empty() {
        lines.push(context.join("  ·  "));
    }
    if let Some(effect) = d.effect.as_deref().map(line).filter(|s| !s.is_empty()) {
        lines.push(c.text(ReviewEffect).replace("{effect}", &effect));
    }
    // Local patch: the desktop review button reads "Allow" in English, so the
    // hint names it too. Other locales keep their catalog text.
    lines.push(if c.locale == Locale::En {
        "Click Allow with your mouse to continue".to_owned()
    } else {
        c.text(ReviewClickHint).to_owned()
    });
    (title, lines.join("\n"))
}

/// Global face, local controls. Layout, paint and native input use the same pixels.
#[derive(Debug, Clone)]
pub struct PillLayout {
    pub bounds: Rect,
    pub scale: f32,
    pub orb: Rect,
    pub editor: Option<Rect>,
    pub stop: Option<Rect>,
    pub resume: Option<Rect>,
    pub confirm: Option<Rect>,
    pub cancel: Option<Rect>,
    pub(super) card: Option<CardLayout>,
    pub(super) permission: Option<(u64, AgentPermissionRequest)>,
    pub(super) status: Rect,
    pub(super) host: Rect,
    pub(super) locale: Locale,
    pub(super) muted: bool,
    /// Local patch: pixels above the pill kept for the floating logo.
    pub(super) top: u32,
}

pub(super) fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right =
        a.x.saturating_add_unsigned(a.width)
            .min(b.x.saturating_add_unsigned(b.width));
    let bottom =
        a.y.saturating_add_unsigned(a.height)
            .min(b.y.saturating_add_unsigned(b.height));
    (right > x && bottom > y).then(|| Rect {
        x,
        y,
        width: right.abs_diff(x),
        height: bottom.abs_diff(y),
    })
}

impl InputShape {
    pub(super) fn contains(self, x: i32, y: i32) -> bool {
        let b = self.rect;
        if !b.contains(x, y) {
            return false;
        }
        let r = self.radius_px.min(b.width / 2).min(b.height / 2) as f32;
        let dx = (x - b.x) as f32 + 0.5;
        let dy = (y - b.y) as f32 + 0.5;
        let dx = dx - dx.clamp(r, b.width as f32 - r);
        let dy = dy - dy.clamp(r, b.height as f32 - r);
        dx * dx + dy * dy <= r * r
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct InteractiveLayout {
    bounds: Rect,
    editor: Option<Rect>,
    resume: Option<Rect>,
    orb: Rect,
    pub stop: Option<(Rect, Rect)>,
    pub confirm: Option<(Rect, Rect)>,
    cancel: Option<Rect>,
    pub permission_id: Option<u64>,
    pub review: Option<(u64, u64)>,
}

pub const DEFAULT_TOP_OFFSET: u32 = 18;

/// Local patch: English text of the paused pill.
pub(super) const PAUSED_HINT: &str = "Paused · press Return";
/// Local patch: English text of the muted pill: what it is and the way back.
pub(super) const MUTED_HINT: &str = "Muted · click or Esc Esc";

/// Local patch: the muted pill's text in the HUD locale.
pub(super) fn muted_text(locale: Locale) -> &'static str {
    if locale == Locale::En {
        MUTED_HINT
    } else {
        I18nCatalog::new(locale).text(MsgKey::StatusMicMuted)
    }
}

fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        x: x as i32,
        y: y as i32,
        width,
        height,
    }
}

impl PillLayout {
    pub fn new(scene: &Scene, host: Rect) -> Self {
        Self::with_top_offset(scene, host, DEFAULT_TOP_OFFSET)
    }

    pub fn with_top_offset(scene: &Scene, host: Rect, top_offset: u32) -> Self {
        Self::with_options(
            scene,
            host,
            HudOptions {
                top_offset,
                ..Default::default()
            },
        )
    }

    pub fn with_options(scene: &Scene, host: Rect, options: HudOptions) -> Self {
        Self::live(scene, host, options, &HudPresentation::None)
    }

    pub(super) fn live(
        scene: &Scene,
        host: Rect,
        options: HudOptions,
        presentation: &HudPresentation,
    ) -> Self {
        Self::live_with_fonts(
            scene,
            host,
            options,
            presentation,
            &mut render::font_system(),
        )
    }

    pub(super) fn live_with_fonts(
        scene: &Scene,
        host: Rect,
        options: HudOptions,
        presentation: &HudPresentation,
        fonts: &mut FontSystem,
    ) -> Self {
        Self::layout(scene, host, options, presentation, fonts, true)
    }

    pub(super) fn layout(
        scene: &Scene,
        host: Rect,
        options: HudOptions,
        presentation: &HudPresentation,
        fonts: &mut FontSystem,
        can_edit: bool,
    ) -> Self {
        let c = I18nCatalog::new(options.locale);
        let state = &scene.pill;
        let trusted = matches!(presentation, HudPresentation::Trusted(_))
            || matches!(state, PillState::Reviewing(_));
        let requested = options
            .scale
            .filter(|s| s.is_finite())
            .unwrap_or(1.)
            .clamp(0.5, 3.);
        let s = requested
            .min(host.width.max(1) as f32 / if trusted { 280. } else { 204. })
            .min(host.height.max(1) as f32 / if trusted { 200. } else { 44. });
        let px = |n: u32| (s * n as f32).round() as u32;
        let empty = rect(0, 0, 0, 0);
        let mut l = Self {
            bounds: empty,
            scale: s,
            host,
            orb: empty,
            status: empty,
            editor: None,
            stop: None,
            resume: None,
            confirm: None,
            cancel: None,
            card: None,
            permission: None,
            locale: options.locale,
            muted: false,
            top: 0,
        };
        let stop_w = (34.
            + (render::measure_text(fonts, c.text(MsgKey::BtnStop), None, s, Weight::SEMIBOLD).0
                as f32
                / s))
            .ceil() as u32;
        let stop_w = stop_w.max(68);
        // Local patch: Skydive-style widget: a round stop button and the
        // logo floating above the pill.
        let stop_w = if trusted { stop_w } else { 32 };
        let lift = if trusted { 0 } else { px(28) };
        let mut preferred_right = None;
        if trusted {
            l.trusted_card(state, presentation, fonts, px(stop_w));
        } else {
            use MsgKey::*;
            let label_width = |fonts: &mut FontSystem, key| {
                (render::measure_text(fonts, c.text(key), None, s, Weight::SEMIBOLD).0 as f32 / s)
                    .ceil() as u32
            };
            let stopped = *state == PillState::Terminated;
            let editing = *state == PillState::Editing;
            let paused = *state == PillState::Paused;
            let mut labels = [
                StatusReady,
                StatusListening,
                StatusMicMuted,
                StatusRunning,
                StatusPausedShort,
                PhaseThinking,
                PhaseLocating,
                PhaseMoving,
                PhaseClicking,
                PhaseDragging,
                PhaseScrolling,
                PhaseTyping,
                PhaseChecking,
            ];
            if stopped {
                labels.fill(StatusStopped);
            }
            let mut longest = labels
                .iter()
                .map(|&k| label_width(fonts, k))
                .max()
                .unwrap()
                .max(if trusted { 72 } else { 150 });
            // Local patch: "Paused · press Return" must fit in English, in every
            // state, so the width (and with it Stop) never moves.
            if c.locale == Locale::En {
                longest = longest.max(
                    // The renderer draws it in two parts with a gap: allow for it.
                    (render::measure_text(fonts, PAUSED_HINT, None, s, Weight::SEMIBOLD).0 as f32
                        / s)
                        .ceil() as u32
                        + 12,
                );
            }
            let available = (host.width as f32 / s).floor() as u32;
            // Local patch: a 46px icon column, then the text, then the
            // controls. Constant width keeps Stop fixed in every live state.
            let secondary = !stopped && (can_edit || paused) && 102 + longest + stop_w <= available;
            let reserved = if stopped {
                62
            } else if secondary {
                102 + stop_w
            } else {
                62 + stop_w
            };
            let live_w = (reserved + longest).min(available);
            let w = if editing { 448.min(available) } else { live_w };
            let h = if !editing && live_w < reserved + longest && host.height >= px(64) {
                64
            } else {
                44
            };
            l.bounds = rect(0, 0, px(w), px(h) + lift);
            l.top = lift;
            let control = |x: u32, width: u32| {
                rect(
                    px(x),
                    px((h - 32) / 2) + lift,
                    px(x + width) - px(x),
                    px((h + 32) / 2) - px((h - 32) / 2),
                )
            };
            // Local patch: the left icon column is the microphone toggle.
            l.orb = control(4, 38);
            // The running pill has no icon: its text starts at the left padding.
            let left = if *state == PillState::Running { 22 } else { 46 };
            let right = w.saturating_sub(reserved - 46);
            l.status = rect(px(left), lift, px(right.max(left + 1)) - px(left), px(h));
            if !stopped {
                let x = w - 6 - stop_w;
                l.stop = Some(control(x, stop_w));
                if editing {
                    l.editor = Some(control(40, x - 52));
                    preferred_right = Some((host.width + px(live_w)) / 2);
                } else if secondary {
                    let action = control(x - 40, 32);
                    if paused {
                        l.resume = Some(action);
                    } else {
                        l.editor = Some(action);
                    }
                }
            }
            if *state == PillState::Muted {
                // Small and quiet: no logo, no controls, one short line
                // saying how to come back. The whole pill unmutes.
                let text = muted_text(c.locale);
                let text_w = (render::measure_text(fonts, text, None, s, Weight::SEMIBOLD).0
                    as f32
                    / s)
                    .ceil() as u32;
                let (w, h) = ((38 + text_w + 26).min(available), 34);
                l.bounds = rect(0, 0, px(w), px(h));
                l.top = 0;
                l.orb = rect(px(4), px(2), px(32), px(h - 4));
                l.status = rect(px(36), 0, px(w.saturating_sub(36 + 10).max(1)), px(h));
                l.stop = None;
                l.editor = None;
                l.resume = None;
            }
        }
        let (w, h) = (l.bounds.width, l.bounds.height);
        let room = host.height.saturating_sub(h);
        let left = preferred_right.map_or_else(
            || host.width.saturating_sub(w) / 2,
            |right| right.saturating_sub(w),
        );
        l.bounds.x = host.x.saturating_add_unsigned(left);
        let top = options.top_offset.min(room);
        l.bounds.y = host.y.saturating_add_unsigned(top);
        if let HudPresentation::Trusted(TrustedPresentation::DesktopReview {
            preview: Some(preview),
            ..
        }) = presentation
        {
            let covered = |(x, y)| l.bounds.contains(x, y);
            if match preview.geometry {
                PreviewGeometry::Target(t) => covered(t.point),
                PreviewGeometry::Drag { from, to } => covered(from) || covered(to),
            } {
                l.bounds.y = host.y.saturating_add_unsigned(if top < room / 2 {
                    room.saturating_sub(top)
                } else {
                    0
                });
            }
        }
        l
    }

    pub(super) fn radius(&self) -> u32 {
        (if self.card.is_some() { 20. } else { 22. } * self.scale).round() as u32
    }

    pub(super) fn contains(&self, x: i32, y: i32) -> bool {
        InputShape {
            rect: rect(0, 0, self.bounds.width, self.bounds.height),
            radius_px: self.radius(),
        }
        .contains(x, y)
    }
    fn trusted_card(
        &mut self,
        state: &PillState,
        presentation: &HudPresentation,
        fonts: &mut FontSystem,
        stop_w: u32,
    ) {
        use MsgKey::*;
        let c = I18nCatalog::new(self.locale);
        let s = self.scale;
        let px = |n: u32| (s * n as f32).round() as u32;
        let (title, detail, accept, decline, allow) =
            if let HudPresentation::Trusted(TrustedPresentation::AgentPermission {
                presentation_id,
                uplink_name,
                request,
            }) = presentation
            {
                self.permission = Some((*presentation_id, request.clone()));
                let title = c.text(ReviewUplink).replace("{name}", &line(uplink_name));
                let mut detail = line(&request.title);
                if detail.is_empty() {
                    detail = c.text(ReviewRequestUntitled).into();
                }
                (
                    title,
                    detail,
                    BtnAllowOnce,
                    BtnDeny,
                    request.allow_once.as_ref().is_some_and(|id| {
                        !id.trim().is_empty() && Some(id) != request.reject_once.as_ref()
                    }),
                )
            } else {
                let (prompt, preview) = match presentation {
                    HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                        prompt,
                        preview,
                    }) => (prompt, preview.as_ref()),
                    _ => {
                        let PillState::Reviewing(prompt) = state else {
                            unreachable!()
                        };
                        (prompt, None)
                    }
                };
                let (title, detail) = review_text(c, &prompt.details, preview);
                (title, detail, BtnConfirm, BtnCancel, true)
            };
        // Local patch: Skydive-style wording for the English desktop review.
        let accept = if c.locale == Locale::En && matches!(accept, BtnConfirm) {
            "Allow"
        } else {
            c.text(accept)
        };
        let decline = c.text(decline);
        let margin = px(18);
        let gap = px(8);
        let header_scale = s * 16. / 14.;
        let natural = render::measure_text(fonts, &title, None, header_scale, Weight::SEMIBOLD).0;
        let w = (natural + 2 * margin + stop_w + px(12))
            .clamp(px(380), px(480))
            .min(self.host.width);
        let inner = w.saturating_sub(2 * margin);
        let right = w - margin;
        let title_w = inner.saturating_sub(stop_w + px(12));
        let title_h =
            render::measure_text(fonts, &title, Some(title_w), header_scale, Weight::SEMIBOLD).1;
        let head_h = title_h.max(px(32));
        let mut button_w =
            |t| (render::measure_text(fonts, t, None, s, Weight::SEMIBOLD).0 + px(28)).max(px(80));
        let (yes, no) = (button_w(accept), button_w(decline));
        let stack = allow && yes + gap + no > inner;
        let buttons = if allow { yes + gap + no } else { no };
        let row_h = px(36);
        let timer_w = if self.permission.is_none() {
            let seconds = state
                .review_seconds(Instant::now())
                .unwrap_or_default()
                .max(99);
            render::measure_text(
                fonts,
                &c.format_auto_cancel(seconds),
                None,
                s * 13. / 14.,
                Weight::MEDIUM,
            )
            .0 + px(4)
        } else {
            0
        };
        let separate = timer_w > 0 && buttons + px(12) + timer_w > inner;
        let footer =
            row_h + if stack { row_h + gap } else { 0 } + if separate { px(26) } else { 0 };
        let body = px(14) + head_h + px(4);
        let detail_h = render::measure_text(fonts, &detail, Some(inner), s, Weight::NORMAL).1;
        let height = (body + detail_h + px(28) + footer).min(self.host.height);
        let bottom = height.saturating_sub(px(14) + row_h);
        let start = height.saturating_sub(px(14) + footer);
        let viewport = start.saturating_sub(px(14));
        self.bounds = rect(0, 0, w, height);
        self.status = rect(margin, px(14) + (head_h - title_h) / 2, title_w, title_h);
        self.stop = Some(rect(right - stop_w, px(14), stop_w, px(32)));
        self.confirm = allow.then(|| {
            if stack {
                rect(margin, bottom, inner, row_h)
            } else {
                rect(right - yes, bottom, yes, row_h)
            }
        });
        self.cancel = Some(if stack {
            rect(margin, bottom - row_h - gap, inner, row_h)
        } else {
            rect(right - buttons, bottom, no, row_h)
        });
        let timer = (timer_w > 0).then(|| {
            rect(
                margin,
                if separate { start } else { bottom + px(8) },
                timer_w,
                px(20),
            )
        });
        self.card = Some(CardLayout {
            title,
            detail,
            summary: rect(margin, body, inner, detail_h),
            timer,
            accept,
            decline,
            scroll: 0,
            overflow: (body + detail_h).saturating_sub(viewport),
        });
    }

    pub(super) fn badge(&self, fonts: &mut FontSystem, text: &str) -> Rect {
        let scale = self.scale;
        let gap = (10. * scale).round() as i32;
        let (width, height) = render::label_size(fonts, text, scale, self.host, false);
        let b = self.bounds;
        let max_x = self.host.x.saturating_add_unsigned(self.host.width - width);
        let max_y = self
            .host
            .y
            .saturating_add_unsigned(self.host.height - height);
        let x =
            b.x.saturating_add((b.width as i32 - width as i32) / 2)
                .clamp(self.host.x, max_x);
        let below_edge = b.y.saturating_add_unsigned(b.height);
        let above = b.y.saturating_sub_unsigned(height).saturating_sub(gap);
        let y = if below_edge.saturating_add(gap) <= max_y {
            below_edge.saturating_add(gap)
        } else if below_edge <= max_y {
            max_y
        } else if above >= self.host.y {
            above
        } else if b.y.saturating_sub_unsigned(height) >= self.host.y {
            self.host.y
        } else {
            above.max(self.host.y)
        };
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    pub(super) fn interactive(&self, state: &PillState) -> InteractiveLayout {
        let local_and_screen = |r: Rect| {
            (
                r,
                Rect {
                    x: self.bounds.x.saturating_add(r.x),
                    y: self.bounds.y.saturating_add(r.y),
                    ..r
                },
            )
        };
        InteractiveLayout {
            bounds: self.bounds,
            editor: self.editor,
            resume: self.resume,
            orb: self.orb,
            stop: self.stop.map(local_and_screen),
            confirm: self.confirm.map(local_and_screen),
            cancel: self.cancel,
            permission_id: self.permission.as_ref().map(|(id, _)| *id),
            review: match state {
                PillState::Reviewing(p) => Some((p.review_id, p.presentation_id)),
                _ => None,
            },
        }
    }

    pub fn hit_test(
        &self,
        state: &PillState,
        x: i32,
        y: i32,
        now: Instant,
        source: crate::desktop::InputSource,
    ) -> Option<OverlayEvent> {
        use OverlayEvent::*;
        if !self.contains(x, y) {
            return None;
        }
        let hit = |r: Option<Rect>| r.is_some_and(|rect| rect.contains(x, y));
        if hit(self.stop) {
            return Some(StopClicked);
        }
        if let Some((presentation_id, request)) = &self.permission {
            if source != crate::desktop::InputSource::Physical {
                return None;
            }
            let decision = if hit(self.confirm) {
                AgentPermissionDecision::AllowOnce {
                    option_id: request.allow_once.clone()?,
                }
            } else if hit(self.cancel) {
                request
                    .reject_once
                    .as_ref()
                    .filter(|id| !id.trim().is_empty())
                    .map_or(AgentPermissionDecision::Cancelled, |id| {
                        AgentPermissionDecision::RejectOnce {
                            option_id: id.clone(),
                        }
                    })
            } else {
                return None;
            };
            return Some(AgentPermissionDecided {
                presentation_id: *presentation_id,
                decision,
            });
        }
        if let PillState::Reviewing(p) = state {
            if hit(self.cancel) || (hit(self.confirm) && p.deadline <= now) {
                return (source == crate::desktop::InputSource::Physical)
                    .then_some(CancelClicked(p.review_id));
            }
            if hit(self.confirm) {
                return Some(ConfirmClicked(ReviewActivation {
                    review_id: p.review_id,
                    presentation_id: p.presentation_id,
                    verified_origin: source == crate::desktop::InputSource::Physical,
                }));
            }
            return None;
        }
        // Local patch: the muted pill is one button: it turns listening back
        // on. While idle, the microphone icon turns listening off.
        if *state == PillState::Muted {
            return Some(MicClicked);
        }
        // The compact surface routes its only hit through the Quick Panel.
        // It has no editor, resume control or standalone Stop button.
        self.stop?;
        if matches!(
            state,
            PillState::Ready | PillState::Listening | PillState::Hearing | PillState::CantHear(_)
        ) && hit(Some(self.orb))
        {
            return Some(MicClicked);
        }
        if hit(self.resume) {
            return Some(ResumeClicked);
        }
        if *state != PillState::Editing && hit(self.editor) {
            return Some(BeginEdit);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene() -> Scene {
        Scene {
            revision: 0,
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1512,
                height: 982,
            },
            shapes: vec![],
            pill: PillState::Ready,
        }
    }

    #[test]
    fn top_offset_moves_the_pill_below_a_notch() {
        let workspace = Rect {
            x: 0,
            y: 0,
            width: 1512,
            height: 982,
        };
        assert_eq!(PillLayout::new(&scene(), workspace).bounds.y, 18);
        // ~32pt notch at 2x plus a small gap.
        assert_eq!(
            PillLayout::with_top_offset(&scene(), workspace, 72)
                .bounds
                .y,
            72
        );
    }

    #[test]
    fn pill_docks_on_the_host_display_not_the_virtual_desktop() {
        // A 1920x1080 primary beside a taller portrait display: the union
        // is 3000x1920, but the Pill must stay on the primary even with a
        // large offset, never in the dead space below it.
        let host = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let layout = PillLayout::with_top_offset(&scene(), host, 10_000);
        assert_eq!(layout.bounds.y + layout.bounds.height as i32, 1080);
        assert!(layout.bounds.x >= host.x);
        assert!(layout.bounds.x + layout.bounds.width as i32 <= host.x + host.width as i32);
    }

    #[test]
    fn top_offset_is_clamped_inside_the_workspace() {
        let workspace = Rect {
            x: 10,
            y: 20,
            width: 800,
            height: 100,
        };
        let layout = PillLayout::with_top_offset(&scene(), workspace, 10_000);
        assert_eq!(layout.bounds.y + layout.bounds.height as i32, 120);
    }

    #[test]
    fn fractional_edges_and_safe_area_stay_in_backing_pixels() {
        let now = Instant::now();
        for scale in [0.5, 0.75, 1., 1.25, 1.5, 2., 2.5, 3.] {
            for width in [160, 280, 320, 511, 2560] {
                let host = Rect {
                    x: -2800,
                    y: 430,
                    width,
                    height: 1440,
                };
                let options = HudOptions {
                    top_offset: 76 + 18,
                    scale: Some(scale),
                    ..Default::default()
                };
                for pill in [
                    PillState::Running,
                    PillState::Editing,
                    PillState::Paused,
                    PillState::Reviewing(ReviewPrompt {
                        review_id: 1,
                        presentation_id: 2,
                        details: ReviewDetails::from_summary(""),
                        deadline: now,
                    }),
                ] {
                    let s = Scene { pill, ..scene() };
                    let l = PillLayout::with_options(&s, host, options.clone());
                    assert_eq!(l.bounds.y, 524);
                    assert!(
                        l.bounds.x >= host.x
                            && l.bounds.x + l.bounds.width as i32 <= host.x + width as i32
                    );
                    let mut regions = Vec::new();
                    for r in [l.editor, l.resume, l.confirm, l.cancel, l.stop]
                        .into_iter()
                        .flatten()
                    {
                        assert!(r.x >= 0 && r.width > 0 && r.x as u32 + r.width <= l.bounds.width);
                        assert!(
                            regions
                                .iter()
                                .all(|other| intersection(*other, r).is_none())
                        );
                        regions.push(r);
                    }
                    let r = l.stop.unwrap();
                    let edge = r.x + r.width as i32;
                    assert_eq!(
                        l.hit_test(
                            &s.pill,
                            edge - 1,
                            r.y + r.height as i32 / 2,
                            now,
                            crate::desktop::InputSource::Physical
                        ),
                        Some(OverlayEvent::StopClicked)
                    );
                    assert_eq!(
                        l.hit_test(
                            &s.pill,
                            edge,
                            r.y + r.height as i32 / 2,
                            now,
                            crate::desktop::InputSource::Physical
                        ),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn unit_scale_keeps_stop_fixed_through_live_states_and_expands_only_for_typing() {
        let mut edge = None;
        for pill in [
            PillState::Ready,
            PillState::Listening,
            PillState::Running,
            PillState::Paused,
            PillState::Editing,
        ] {
            let scene = Scene { pill, ..scene() };
            let l = PillLayout::new(&scene, scene.bounds);
            let stop = l.stop.unwrap();
            // 44 for the pill plus the 28 px lift for the floating cloud.
            assert_eq!(l.bounds.height, 44 + 28);
            assert_eq!(
                *edge.get_or_insert(l.bounds.x + stop.x),
                l.bounds.x + stop.x
            );
            if scene.pill == PillState::Editing {
                assert_eq!(l.bounds.width, 448);
            } else {
                assert!((234..320).contains(&l.bounds.width));
                assert!(l.editor.or(l.resume).is_some());
            }
        }
    }

    #[test]
    fn narrow_review_uses_seconds_and_badge_moves_above_bottom_dock() {
        let now = Instant::now();
        let pill = PillState::Reviewing(ReviewPrompt {
            review_id: 1,
            presentation_id: 2,
            details: ReviewDetails::from_summary(""),
            deadline: now + std::time::Duration::from_millis(4200),
        });
        let host = Rect {
            x: -470,
            y: 200,
            width: 280,
            height: 460,
        };
        let s = Scene { pill, ..scene() };
        let layout = PillLayout::live(
            &s,
            host,
            HudOptions {
                top_offset: u32::MAX,
                scale: Some(1.),
                ..Default::default()
            },
            &HudPresentation::None,
        );
        assert_eq!(layout.bounds.width, 280);
        assert_eq!(s.pill.review_timer(now, true).as_deref(), Some("5s"));
        let b = layout.badge(
            &mut render::font_system(),
            "Ctrl+Alt+Shift+VeryLongShortcut",
        );
        assert!(b.x >= host.x && b.x + b.width as i32 <= host.x + host.width as i32);
        assert!(b.y >= host.y && b.y + (b.height as i32) < layout.bounds.y);
    }

    #[test]
    fn high_scale_badge_shrinks_gap_instead_of_overlapping_pill_when_space_remains_below() {
        let host = Rect {
            x: 0,
            y: 0,
            width: 840,
            height: 480,
        };
        let s = Scene {
            pill: PillState::Running,
            bounds: host,
            ..scene()
        };
        let layout = PillLayout::live(
            &s,
            host,
            HudOptions {
                top_offset: 0,
                scale: Some(3.),
                ..Default::default()
            },
            &HudPresentation::None,
        );
        let b = layout.badge(&mut render::font_system(), "Ctrl+A");
        assert!(b.x >= host.x && b.x + b.width as i32 <= host.x + host.width as i32);
        assert!(b.y >= layout.bounds.y + layout.bounds.height as i32);
        assert!(b.y + b.height as i32 <= host.y + host.height as i32);
    }
}
