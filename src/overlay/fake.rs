use std::sync::{Arc, Mutex};

use super::{
    native::{Animation, Chrome, Events, PanelEvents},
    render::Renderer,
    *,
};

#[derive(Clone, Default)]
pub struct NoopOverlay(PresentationSlot);

impl NoopOverlay {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Overlay for NoopOverlay {
    fn presentation_slot(&self) -> &PresentationSlot {
        &self.0
    }

    fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        Box::pin(futures::stream::pending())
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct State {
    scene: Option<Scene>,
    presentation: HudPresentation,
    hides: usize,
    options: HudOptions,
    chrome: Chrome,
    live: bool,
}

/// No display is needed. Pixel rendering is opt-in so control tests do not
/// incur font discovery or allocate a full screen for every scene.
#[derive(Default, Clone)]
pub struct FakeOverlay {
    slot: PresentationSlot,
    state: Arc<Mutex<State>>,
    events: Events,
    actions: PanelEvents,
}

impl FakeOverlay {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_options(options: HudOptions) -> Self {
        let overlay = Self::new();
        if options.skin != crate::config::SkinId::default() {
            overlay.set_skin(options.skin.clone());
        }
        overlay.state.lock().unwrap().options = options;
        overlay
    }

    /// Render a preloaded pack without changing the process home directory.
    pub fn with_skin_catalog(catalog: companion::SkinCatalog) -> Self {
        let overlay = Self::new();
        {
            let mut state = overlay.state.lock().unwrap();
            state.options.skin = catalog.active().clone();
            state.chrome.skin = Some(catalog);
        }
        overlay
    }

    pub fn scene(&self) -> Option<Scene> {
        self.state.lock().unwrap().scene.clone()
    }

    pub fn presentation(&self) -> HudPresentation {
        self.state.lock().unwrap().presentation.clone()
    }

    fn show(&self, scene: Scene, context: HudContext, live: bool) {
        let mut state = self.state.lock().unwrap();
        state.live = live;
        state.chrome.invalidate();
        if matches!(scene.pill, PillState::Listening | PillState::Running)
            && state.scene.as_ref().is_none_or(|s| s.pill != scene.pill)
        {
            state.chrome.motion.done = None;
        }
        if !Chrome::allows_panel(&scene.pill, &context.presentation) {
            state.chrome.close();
            state.chrome.motion.done = None;
        }
        state.scene = Some(scene);
        state.presentation = context.presentation;
    }

    pub fn is_hidden(&self) -> bool {
        self.state.lock().unwrap().hides > 0
    }

    pub fn emit(&self, event: OverlayEvent) {
        self.events.send(event);
    }

    pub fn panel_open(&self) -> bool {
        self.state.lock().unwrap().chrome.open
    }

    pub fn panel_targets(&self) -> Vec<(Rect, panel::PanelTarget)> {
        let state = self.state.lock().unwrap();
        state
            .chrome
            .view
            .iter()
            .flat_map(|v| v.targets())
            .map(|(r, t)| (r, t.clone()))
            .collect()
    }

    pub fn click_panel(&self, x: i32, y: i32) {
        let mut state = self.state.lock().unwrap();
        if state.hides == 0
            && state.chrome.open
            && let Some(action) = state.chrome.panel_click(x, y)
        {
            self.actions.send(action);
        }
    }

    pub fn click(&self, x: i32, y: i32) {
        let mut state = self.state.lock().unwrap();
        if state.hides != 0 {
            return;
        }
        let State {
            options,
            chrome,
            scene: Some(scene),
            presentation,
            live,
            ..
        } = &mut *state
        else {
            return;
        };
        if chrome.uses_companion(&scene.pill, presentation, *live, options) {
            let g = companion::CompanionGeometry::docked(
                scene.bounds,
                options.anchor,
                options.scale.unwrap_or(1.),
                chrome.motion.pose(Instant::now()),
            );
            if chrome.resolved_style(options.style) == crate::config::HudStyle::Companion
                && g.local(g.interactive_region).contains(x, y)
            {
                chrome.toggle(&options.skin);
            }
            return;
        }
        let layout = PillLayout::live(scene, scene.bounds, options.clone(), presentation);
        if let Some(event) = layout.hit_test(
            &scene.pill,
            x,
            y,
            Instant::now(),
            crate::desktop::InputSource::Physical,
        ) {
            chrome.close();
            self.emit(event);
        } else if Chrome::allows_panel(&scene.pill, presentation) && layout.contains(x, y) {
            chrome.toggle(&options.skin);
        }
    }

    pub fn render(&self) -> Result<Option<RenderedScene>, OverlayError> {
        let mut state = self.state.lock().unwrap();
        if state.hides != 0 {
            return Ok(None);
        }
        let State {
            options,
            chrome,
            scene: Some(scene),
            presentation,
            live,
            ..
        } = &mut *state
        else {
            return Ok(None);
        };
        let mut renderer = Renderer::new();
        chrome.loaded();
        let mut layout = PillLayout::live_with_fonts(
            scene,
            scene.bounds,
            options.clone(),
            presentation,
            &mut renderer.fonts,
        );
        chrome.configure(&scene.pill, presentation, *live, options, &mut layout);
        let canvas = renderer.annotations(
            scene,
            scene.bounds,
            presentation,
            layout.scale,
            Some(layout.bounds),
        )?;
        layout.muted = chrome.model.settings.muted;
        let pill = if chrome.compact {
            chrome.draw(
                &mut layout,
                options,
                &scene.pill,
                &Animation::default(),
                Instant::now(),
                &mut renderer.fonts,
            )?
        } else {
            chrome.ensure_panel_view(&layout, options, &scene.pill, &mut renderer.fonts)?;
            renderer.pill(&scene.pill, &layout, "", None)?
        };
        Ok(Some(RenderedScene {
            canvas,
            pill,
            layout,
        }))
    }
}

impl Overlay for FakeOverlay {
    fn set_locale(&self, v: crate::i18n::Locale) {
        let mut s = self.state.lock().unwrap();
        s.options.locale = v;
        s.chrome.invalidate();
    }
    fn set_skin(&self, v: crate::config::SkinId) {
        let mut s = self.state.lock().unwrap();
        s.options.skin = v.clone();
        s.chrome.select(v);
    }
    fn set_hud_anchor(&self, v: crate::config::HudAnchor) {
        let mut s = self.state.lock().unwrap();
        s.options.anchor = v;
        s.chrome.invalidate();
    }
    fn set_hud_style(&self, v: crate::config::HudStyle) {
        let mut s = self.state.lock().unwrap();
        let old = s.options.style;
        s.chrome.remember_style(old);
        s.options.style = v;
        s.chrome.invalidate();
        if !s
            .chrome
            .tray
            .is_hud_visible(v, crate::config::HudStyle::Pill)
        {
            s.chrome.close();
        }
    }
    fn set_tray_availability(&self, v: crate::tray::TrayAvailability) {
        let mut s = self.state.lock().unwrap();
        s.chrome.tray = v;
        s.chrome.invalidate();
        if !v.is_hud_visible(s.options.style, crate::config::HudStyle::Pill) {
            s.chrome.close();
        }
    }
    fn set_quick_panel(&self, v: panel::QuickPanel) {
        let mut s = self.state.lock().unwrap();
        s.chrome.model = v;
        s.chrome.invalidate();
    }
    fn set_companion_outcome(&self, v: crate::control::CommandOutcome) {
        self.state.lock().unwrap().chrome.motion.done = v.is_success().then(Instant::now);
    }
    fn panel_actions(&self) -> BoxStream<'static, PanelAction> {
        self.actions.stream()
    }
    fn presentation_slot(&self) -> &PresentationSlot {
        &self.slot
    }

    fn active_trusted(&self) -> Option<TrustedPresentation> {
        match self.presentation() {
            HudPresentation::Trusted(card) => Some(card),
            _ => None,
        }
    }

    fn clear_trusted(&self, presentation_id: u64) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let was_agent = match &state.presentation {
                HudPresentation::Trusted(card) if card.presentation_id() == presentation_id => {
                    Some(matches!(card, TrustedPresentation::AgentPermission { .. }))
                }
                _ => None,
            };
            if let Some(was_agent) = was_agent {
                state.presentation = HudPresentation::None;
                if let Some(scene) = state.scene.as_mut()
                    && (matches!(scene.pill, PillState::Reviewing(_)) || was_agent)
                {
                    scene.pill = PillState::Ready;
                }
                state.chrome.invalidate();
                self.slot.dismiss(None);
            }
            Ok(())
        })
    }

    fn supports_confirmation(&self) -> bool {
        true
    }

    fn toggle_quick_panel(&self) {
        let mut state = self.state.lock().unwrap();
        let State {
            options,
            chrome,
            scene,
            presentation,
            ..
        } = &mut *state;
        if let Some(scene) = scene
            && Chrome::allows_panel(&scene.pill, presentation)
        {
            chrome.toggle(&options.skin);
        }
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            self.show(scene, HudContext::default(), false);
            self.slot.dismiss(None);
            Ok(())
        })
    }

    fn present_reserved(
        &self,
        scene: Scene,
        context: HudContext,
        ticket: PresentationTicket,
    ) -> BoxFuture<'_, ResultOf<()>> {
        Box::pin(async move {
            self.slot.commit(ticket, || {
                self.show(scene, context, true);
                Ok(())
            })
        })
    }

    fn present_hud(
        &self,
        scene: Scene,
        context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            self.show(scene, context, true);
            self.slot.dismiss(None);
            Ok(())
        })
    }

    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        self.events.stream()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            self.state.lock().unwrap().hides += 1;
            Ok(())
        })
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.hides = state.hides.saturating_sub(1);
            Ok(())
        })
    }
}
