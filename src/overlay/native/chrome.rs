use super::*;
use crate::i18n::MsgKey;
use companion::{CompanionSurface, Helmet, Motion, SkinCatalog, SkinLoadOutcome, SkinWorker};

#[derive(Default)]
pub(in crate::overlay) struct Chrome {
    pub compact: bool,
    visible: bool,
    pub tray: TrayAvailability,
    pub open: bool,
    pub model: QuickPanel,
    pub view: Option<panel::PanelView>,
    pub panel_gen: u64,
    panel: panel::Popover,
    hover_changed: bool,
    pub motion: Motion,
    helmet: Helmet,
    loader: Option<SkinWorker>,
    pub skin: Option<SkinCatalog>,
    available: Vec<SkinId>,
    drag: Option<((i32, i32), bool)>,
}

impl Chrome {
    pub(super) fn start_loader(
        &mut self,
        tx: std::sync::Weak<mpsc::Sender<Request>>,
        id: SkinId,
        waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) {
        if let Some(root) = crate::config::default_config_dir() {
            self.loader = SkinWorker::with_wake(root, move || {
                if let Some(tx) = tx.upgrade() {
                    let _ = tx.send((Command::SkinReady, Box::new(|_| {})));
                    if let Some(waker) = &waker {
                        waker();
                    }
                }
            })
            .ok();
            if id != SkinId::default() {
                self.select(id);
            }
        }
    }

    pub fn select(&mut self, id: SkinId) {
        if self.loader.is_none()
            && let Some(path) = crate::config::default_config_dir()
        {
            self.loader = SkinWorker::new(path).ok();
        }
        self.skin = None;
        self.panel.skin_notice = self.loader.is_none().then_some(MsgKey::SkinDiscoveryFailed);
        if let Some(worker) = &mut self.loader {
            worker.request(id);
        }
        self.invalidate();
    }

    pub fn loaded(&mut self) -> bool {
        let Some(update) = self.loader.as_mut().and_then(SkinWorker::try_recv) else {
            return false;
        };
        self.panel.skin_notice = if update.discovery_failed {
            Some(MsgKey::SkinDiscoveryFailed)
        } else if update.outcome == SkinLoadOutcome::Fallback {
            Some(MsgKey::SkinUnavailable)
        } else {
            None
        };
        self.skin = Some(update.catalog);
        self.available = update.available;
        self.invalidate();
        true
    }

    pub fn invalidate(&mut self) {
        if self.view.is_some() || self.open {
            self.panel_gen = self.panel_gen.wrapping_add(1);
        }
        self.view = None;
    }
    pub fn close(&mut self) {
        if self.open || self.view.is_some() {
            self.invalidate();
            self.open = false;
            self.panel.reset();
        }
    }

    pub fn toggle(&mut self, skin: &SkinId) {
        if self.open {
            self.close();
            return;
        }
        self.open = true;
        if self.visible
            && self.skin.is_none()
            && let Some(worker) = &mut self.loader
        {
            worker.request(skin.clone());
        }
        self.invalidate();
    }

    pub fn panel_click(&mut self, x: i32, y: i32) -> Option<PanelAction> {
        let (changed, action) = self.panel.click(self.view.as_ref()?, x, y);
        if matches!(
            action,
            Some(
                PanelAction::SetMode(_)
                    | PanelAction::SetPacing(_)
                    | PanelAction::SetLocale(_)
                    | PanelAction::SelectSkin(_)
            ) | None
        ) {
            if changed {
                self.invalidate();
            }
        } else {
            self.close();
        }
        action
    }

    pub fn panel_hover(&mut self, point: Option<(i32, i32)>) -> bool {
        if self
            .view
            .as_ref()
            .is_some_and(|view| self.panel.hover(view, point))
        {
            // Only the tint changes. A press from the same native batch still
            // refers to these hit rectangles.
            self.hover_changed = true;
            self.panel_gen = self.panel_gen.wrapping_add(1);
            true
        } else {
            false
        }
    }

    pub fn panel_scroll(&mut self, rows: i32) -> bool {
        let changed = self
            .view
            .as_ref()
            .is_some_and(|view| self.panel.scroll(view, rows));
        if changed {
            self.invalidate();
        }
        changed
    }

    pub fn panel_drag(&mut self, _x: i32, y: i32, end: bool) -> bool {
        let changed = self.panel.drag(y, end);
        if changed {
            self.invalidate();
        }
        changed
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn cancel_drag(&mut self) {
        self.drag = None;
    }

    pub fn allows_panel(state: &PillState, presentation: &HudPresentation) -> bool {
        !matches!(
            state,
            PillState::Reviewing(_) | PillState::Editing | PillState::Terminated
        ) && !matches!(presentation, HudPresentation::Trusted(_))
    }

    pub fn resolved_style(&self, style: HudStyle) -> HudStyle {
        self.tray.resolved_style(style, self.panel.last_visible)
    }

    pub fn uses_companion(
        &self,
        state: &PillState,
        presentation: &HudPresentation,
        live: bool,
        options: &HudOptions,
    ) -> bool {
        live && self.resolved_style(options.style) != HudStyle::Pill
            && Self::allows_panel(state, presentation)
    }

    pub fn remember_style(&mut self, style: HudStyle) {
        if style != HudStyle::TrayOnly {
            self.panel.last_visible = style;
        }
    }

    pub fn configure(
        &mut self,
        state: &PillState,
        presentation: &HudPresentation,
        live: bool,
        options: &HudOptions,
        layout: &mut PillLayout,
    ) {
        self.remember_style(options.style);
        self.compact = self.uses_companion(state, presentation, live, options);
        self.visible = self.compact && self.resolved_style(options.style) == HudStyle::Companion;
        self.invalidate();
        if !Self::allows_panel(state, presentation) {
            self.close();
        }
        if !self.visible {
            self.motion = Motion::default();
            self.drag = None;
        }
        if self.compact {
            layout.stop = None;
            layout.resume = None;
            layout.editor = None;
        }
    }
    pub fn input(&self, layout: &PillLayout) -> Option<Rect> {
        if !self.compact {
            return Some(Rect {
                x: 0,
                y: 0,
                ..layout.bounds
            });
        }
        self.visible.then_some(layout.orb)
    }
    pub fn hover(&mut self, layout: &PillLayout, point: Option<(i32, i32)>) -> bool {
        if !self.visible {
            return false;
        }
        let inside = point.is_some_and(|(x, y)| {
            layout
                .orb
                .contains(x - layout.bounds.x, y - layout.bounds.y)
        });
        let changed = self.motion.hovered != inside;
        self.motion.hovered = inside;
        changed
    }
    pub fn pointer(
        &mut self,
        input: &UiInput,
        (x, y): (i32, i32),
        layout: &PillLayout,
        skin: &SkinId,
    ) -> Option<HudAnchor> {
        use HudAnchor::*;
        self.hover(layout, Some((x, y)));
        if matches!(input, UiInput::Press(..)) && self.motion.hovered {
            self.drag = Some(((x, y), false));
        }
        let ((sx, sy), dragging) = self.drag.as_mut()?;
        let distance = (x.abs_diff(*sx) as f32).hypot(y.abs_diff(*sy) as f32);
        *dragging |= distance > 5. * layout.scale;
        if !matches!(input, UiInput::Release(..)) {
            return None;
        }
        let moved = *dragging;
        self.drag = None;
        if !moved {
            self.toggle(skin);
            return None;
        }
        self.close();
        let h = layout.host;
        let left = x < h.x + (h.width / 2) as i32;
        let anchors = if left {
            [TopLeft, MiddleLeft, BottomLeft]
        } else {
            [TopRight, MiddleRight, BottomRight]
        };
        Some(anchors[((y - h.y).max(0) as u32 * 3 / h.height).min(2) as usize])
    }

    pub fn ensure_panel_view(
        &mut self,
        layout: &PillLayout,
        options: &HudOptions,
        pill: &PillState,
        fonts: &mut cosmic_text::FontSystem,
    ) -> ResultOf<()> {
        if !self.open || (self.view.is_some() && !self.hover_changed) {
            return Ok(());
        }
        self.hover_changed = false;
        let mut model = self.model.clone();
        use crate::control::SessionState;
        model.session_state.get_or_insert(match pill {
            PillState::Ready | PillState::Muted => SessionState::Ready,
            PillState::Listening | PillState::Hearing | PillState::CantHear(_) => {
                SessionState::Listening
            }
            PillState::Running => SessionState::Running,
            PillState::Paused => SessionState::Paused,
            PillState::Reviewing(_) => SessionState::Reviewing,
            PillState::Editing => SessionState::Editing,
            PillState::Terminated => SessionState::Terminated,
        });
        if *pill == PillState::Paused {
            model.session_state = Some(SessionState::Paused);
        } else if *pill == PillState::Running {
            model.session_state = Some(SessionState::Running);
        }
        model.settings.locale = options.locale;
        model.settings.hud_style = options.style;
        model.settings.hud_anchor = options.anchor;
        model.settings.skin = options.skin.clone();
        if model.available_skins.is_empty() {
            model.available_skins.clone_from(&self.available);
        }
        let anchor = if self.compact {
            companion::CompanionGeometry::docked(layout.host, options.anchor, layout.scale, 0.)
                .sprite_bounds
        } else {
            layout.bounds
        };
        self.view = Some(self.panel.render(
            &model,
            self.resolved_style(options.style),
            anchor,
            layout.host,
            layout.scale,
            fonts,
        )?);
        Ok(())
    }

    pub fn draw(
        &mut self,
        layout: &mut PillLayout,
        options: &HudOptions,
        pill: &PillState,
        animation: &Animation,
        now: Instant,
        fonts: &mut cosmic_text::FontSystem,
    ) -> ResultOf<Pixmap> {
        if !self.visible {
            layout.bounds = Rect {
                x: layout.host.x,
                y: layout.host.y,
                width: 1,
                height: 1,
            };
            layout.orb = Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            };
            self.ensure_panel_view(layout, options, pill, fonts)?;
            return Ok(Pixmap::new(1, 1).unwrap());
        }
        let state = companion::expression(
            pill,
            animation.phase(),
            !animation.partial.is_empty(),
            self.motion.done,
            now,
        );
        let paused = *pill == PillState::Paused;
        self.motion
            .update(now, state, self.open, paused, self.skin.as_ref());
        let surface =
            CompanionSurface::docked(layout.host, options, layout.scale, &self.motion, now);
        let g = surface.geometry();
        layout.bounds = g.surface_bounds;
        layout.orb = g.local(g.interactive_region);
        self.ensure_panel_view(layout, options, pill, fonts)?;
        let t = now
            .saturating_duration_since(self.motion.since.unwrap())
            .as_secs_f32();
        Ok(surface.render(
            &mut self.helmet,
            layout.host,
            self.skin.as_ref(),
            t,
            animation.direction(g.sprite_bounds),
            paused,
        ))
    }
}
