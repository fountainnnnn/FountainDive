use super::*;
use futures::{FutureExt, StreamExt};
use tokio::time::advance;

const SCREEN: Rect = Rect {
    x: -800,
    y: 0,
    width: 800,
    height: 600,
};
#[derive(Default)]
struct Display {
    poll: Option<Duration>,
    frames: Vec<Instant>,
    canvases: usize,
    region: Option<Rect>,
    inputs: Vec<UiInput>,
    panel: bool,
    panel_dirty: Vec<bool>,
}
impl Surfaces for Display {
    fn poll_interval(&self) -> Option<Duration> {
        self.poll
    }
    fn workspace(&self) -> ResultOf<Rect> {
        Ok(SCREEN)
    }
    fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
        Ok(vec![crate::desktop::MonitorInfo {
            id: "clock".into(),
            bounds: SCREEN,
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
    }
    fn draw_update(&mut self, u: DrawUpdate<'_>) -> ResultOf<()> {
        self.region = u.pill_input.map(|shape| shape.rect);
        self.panel = u.panel.is_some();
        self.panel_dirty.push(u.panel_dirty);
        self.draw(u.canvas, u.pill, u.workspace, u.pill_bounds)
    }
    fn draw(&mut self, canvas: Option<&Pixmap>, pill: &Pixmap, _: Rect, b: Rect) -> ResultOf<()> {
        assert_eq!((pill.width(), pill.height()), (b.width, b.height));
        self.frames.push(Instant::now());
        self.canvases += usize::from(canvas.is_some());
        Ok(())
    }
    fn set_visible(&mut self, _: bool) -> ResultOf<()> {
        Ok(())
    }
    fn set_editing(&mut self, _: bool) -> ResultOf<()> {
        Ok(())
    }
    fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
        Ok(std::mem::take(&mut self.inputs))
    }
}

fn hud(pill: PillState) -> Hud<Display> {
    let mut h = Hud::with_options(
        Display::default(),
        Events::default(),
        HudOptions {
            style: HudStyle::Companion,
            ..Default::default()
        },
        Shared::default(),
    );
    h.present_context(
        Scene {
            revision: 1,
            bounds: SCREEN,
            shapes: vec![],
            pill,
        },
        Some(HudContext::default()),
    )
    .unwrap();
    h
}

#[tokio::test(start_paused = true)]
async fn settled_minute_has_no_deadline_or_upload_even_with_backend_polls() {
    let mut h = hud(PillState::Ready);
    assert_eq!(
        h.wait_duration(Instant::now()),
        Some(Duration::from_secs(10))
    );
    advance(Duration::from_secs(10)).await;
    h.poll().unwrap();
    for _ in 0..6 {
        advance(companion::CADENCE).await;
        h.poll().unwrap();
    }
    assert_eq!(h.windows.region.unwrap().width, 18);
    assert_eq!(h.wait_duration(Instant::now()), None);
    let count = h.windows.frames.len();
    advance(Duration::from_secs(60)).await;
    assert_eq!(h.wait_duration(Instant::now()), None);
    h.windows.poll = Some(Duration::from_millis(16));
    for _ in 0..3750 {
        advance(Duration::from_millis(16)).await;
        h.poll().unwrap();
    }
    assert_eq!(h.windows.frames.len(), count);
    assert_eq!(h.windows.canvases, 1);
    h.windows.inputs.push(UiInput::Motion(-5, 48));
    h.poll().unwrap();
    let start = Instant::now();
    for _ in 0..6 {
        advance(companion::CADENCE).await;
        h.poll().unwrap();
    }
    assert!((200..=320).contains(&start.elapsed().as_millis()));
    assert_eq!(h.windows.region.unwrap().width, 56);
    assert_eq!(h.windows.canvases, 1);
}

#[tokio::test(start_paused = true)]
async fn active_helmet_frames_never_upload_canvas_or_exceed_24_fps() {
    use companion::CompanionState;
    let mut h = hud(PillState::Listening);
    assert_eq!(h.chrome.motion.state, CompanionState::Idle);
    for _ in 0..6 {
        advance(companion::CADENCE).await;
        h.poll().unwrap();
    }
    advance(Duration::from_secs(10)).await;
    h.poll().unwrap();
    for _ in 0..6 {
        advance(companion::CADENCE).await;
        h.poll().unwrap();
    }
    assert_eq!(h.wait_duration(Instant::now()), None);
    h.windows.poll = Some(Duration::from_millis(16));
    let settled_frames = h.windows.frames.len();
    for _ in 0..3750 {
        advance(Duration::from_millis(16)).await;
        h.poll().unwrap();
    }
    assert_eq!(h.windows.frames.len(), settled_frames);
    assert_eq!(h.windows.canvases, 1);

    h.shared.feedback.lock().unwrap().push(HudCue {
        generation_id: 0,
        seq: 1,
        at: Instant::now(),
        kind: HudCueKind::Partial("hello".into()),
    });
    h.poll().unwrap();
    let start = h.windows.frames.len();
    for _ in 0..1000 {
        advance(Duration::from_millis(1)).await;
        h.poll().unwrap();
    }
    assert_eq!(h.chrome.motion.state, CompanionState::Listening);
    assert!((20..=24).contains(&(h.windows.frames.len() - start)));
    assert_eq!(h.windows.canvases, 1);

    h.shared.feedback.lock().unwrap().push(HudCue {
        generation_id: 0,
        seq: 2,
        at: Instant::now(),
        kind: HudCueKind::Partial(String::new()),
    });
    advance(companion::CADENCE).await;
    h.poll().unwrap();
    assert_eq!(h.chrome.motion.state, CompanionState::Idle);

    let mut h = hud(PillState::Running);
    for _ in 0..1000 {
        advance(Duration::from_millis(1)).await;
        h.poll().unwrap();
    }
    assert!((20..=24).contains(&(h.windows.frames.len() - 1)));
    for times in h.windows.frames.windows(2) {
        assert!(times[1] - times[0] >= Duration::from_secs_f64(1. / 24.));
    }
    assert_eq!(h.windows.canvases, 1);
    assert_eq!(h.pill.unwrap().width(), 96);
}

#[tokio::test(start_paused = true)]
async fn paused_helmet_is_static_and_distinct_from_ready() {
    use companion::CompanionState;
    let ready = hud(PillState::Ready);
    let mut paused = hud(PillState::Paused);
    assert_eq!(paused.chrome.motion.state, CompanionState::Idle);
    assert_ne!(
        ready.pill.as_ref().unwrap().data(),
        paused.pill.as_ref().unwrap().data()
    );
    advance(Duration::from_secs(10)).await;
    paused.poll().unwrap();
    for _ in 0..6 {
        advance(companion::CADENCE).await;
        paused.poll().unwrap();
    }
    assert_eq!(paused.wait_duration(Instant::now()), None);
    let count = paused.windows.frames.len();
    for _ in 0..3750 {
        advance(Duration::from_millis(16)).await;
        paused.poll().unwrap();
    }
    assert_eq!(paused.windows.frames.len(), count);
    assert_eq!(paused.windows.canvases, 1);
}

#[tokio::test(start_paused = true)]
async fn drag_never_toggles_or_resumes_and_review_disables_drag() {
    let mut h = hud(PillState::Paused);
    let mut events = h.events.stream();
    let mut actions = h.shared.actions.stream();
    h.windows.inputs.extend([
        UiInput::Press(-48, 48),
        UiInput::Motion(-700, 510),
        UiInput::Release(-700, 510),
    ]);
    h.poll().unwrap();
    assert!(!h.windows.panel);
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::SetHudAnchor(HudAnchor::BottomLeft)))
    );
    h.windows.inputs.push(UiInput::Click(
        48,
        48,
        InputSource::Physical,
        Instant::now(),
    ));
    h.poll().unwrap();
    assert!(h.windows.panel);
    assert!(events.next().now_or_never().is_none());
    let mut scene = h.scene.clone().unwrap();
    scene.pill = PillState::Reviewing(ReviewPrompt {
        review_id: 1,
        presentation_id: 1,
        details: ReviewDetails::from_summary("Review"),
        deadline: Instant::now() + Duration::from_secs(5),
    });
    h.present_context(scene, Some(HudContext::default()))
        .unwrap();
    assert!(!h.windows.panel);
    h.windows
        .inputs
        .extend([UiInput::Press(-752, 552), UiInput::Release(-48, 48)]);
    h.poll().unwrap();
    assert!(actions.next().now_or_never().is_none());
}

#[tokio::test(start_paused = true)]
async fn acting_tracks_the_target_and_retires_without_showing_done() {
    use companion::CompanionState;
    let mut h = hud(PillState::Running);
    for (seq, x) in [(1, -790), (3, -1)] {
        {
            let mut pending = h.shared.feedback.lock().unwrap();
            for (seq, kind) in [
                (seq, HudCueKind::Phase(HudPhase::Moving)),
                (
                    seq + 1,
                    HudCueKind::Target(HudTarget {
                        point: (x, 48),
                        bounds: None,
                    }),
                ),
            ] {
                pending.push(HudCue {
                    generation_id: 0,
                    seq,
                    at: Instant::now(),
                    kind,
                });
            }
        }
        advance(companion::CADENCE).await;
        h.poll().unwrap();
        assert_eq!(h.chrome.motion.state, CompanionState::Acting);
        let p = h.pill.as_ref().unwrap();
        let eye = if x < -48 { 37 } else { 45 };
        assert_eq!(p.pixel(eye, 50).unwrap().red(), 244);
        assert_eq!(h.windows.canvases, 1);
    }
    advance(Duration::from_secs(2)).await;
    h.poll().unwrap();
    assert_eq!(h.chrome.motion.state, CompanionState::Thinking);
}

#[tokio::test(start_paused = true)]
async fn pointer_leave_returns_to_tuck_with_zero_settled_wakeups() {
    let mut h = hud(PillState::Ready);
    advance(Duration::from_secs(10)).await;
    h.poll().unwrap();
    for _ in 0..6 {
        advance(companion::CADENCE).await;
        h.poll().unwrap();
    }
    assert_eq!(h.wait_duration(Instant::now()), None);
    h.windows.inputs.push(UiInput::Motion(-5, 48));
    h.poll().unwrap();
    for _ in 0..6 {
        advance(companion::CADENCE).await;
        h.poll().unwrap();
    }
    assert!(h.chrome.motion.hovered);
    h.windows.inputs.push(UiInput::Leave);
    h.poll().unwrap();
    assert!(!h.chrome.motion.hovered);
    assert_eq!(
        h.wait_duration(Instant::now()),
        Some(Duration::from_secs(10))
    );
    advance(Duration::from_secs(10)).await;
    h.poll().unwrap();
    for _ in 0..6 {
        advance(companion::CADENCE).await;
        h.poll().unwrap();
    }
    assert_eq!(h.wait_duration(Instant::now()), None);
}

#[tokio::test(start_paused = true)]
async fn toggle_panel_opens_in_tray_only_and_press_click_does_not_double_toggle() {
    let mut h = hud(PillState::Ready);
    h.request(Command::Style(HudStyle::TrayOnly)).unwrap();
    h.request(Command::Tray(TrayAvailability::Available))
        .unwrap();
    assert!(!h.windows.panel);
    h.request(Command::TogglePanel).unwrap();
    assert!(h.chrome.open && h.windows.panel);
    assert_eq!(h.windows.panel_dirty.last().copied(), Some(true));
    h.request(Command::TogglePanel).unwrap();
    assert!(!h.chrome.open && !h.windows.panel);

    h.request(Command::Style(HudStyle::Companion)).unwrap();
    h.windows.panel_dirty.clear();
    // Native backends may emit Press + Click on down, then Release on up; only one toggle may fire.
    h.windows.inputs.extend([
        UiInput::Press(-48, 48),
        UiInput::Click(48, 48, InputSource::Physical, Instant::now()),
    ]);
    h.poll().unwrap();
    assert!(!h.chrome.open);
    h.windows.inputs.push(UiInput::Release(-48, 48));
    h.poll().unwrap();
    assert!(h.chrome.open && h.windows.panel);
}

#[test]
fn waker_and_wait_wake_immediately_and_drop_exits_cleanly() {
    use std::sync::{Condvar, Mutex};

    struct WakeState {
        woken: bool,
        waits: usize,
        panels: usize,
        wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    }

    struct WakeSurfaces {
        state: Arc<(Mutex<WakeState>, Condvar)>,
    }

    impl Surfaces for WakeSurfaces {
        fn poll_interval(&self) -> Option<Duration> {
            None
        }
        fn waker(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
            let state = self.state.clone();
            Some(Arc::new(move || {
                let (lock, cvar) = &*state;
                lock.lock().unwrap().woken = true;
                cvar.notify_all();
            }))
        }
        fn wait(&mut self, timeout: Option<Duration>) -> ResultOf<()> {
            let (lock, cvar) = &*self.state;
            let mut guard = lock.lock().unwrap();
            guard.waits += 1;
            cvar.notify_all();
            while !guard.woken {
                match timeout {
                    Some(d) => {
                        let (next, res) = cvar.wait_timeout(guard, d).unwrap();
                        guard = next;
                        if res.timed_out() {
                            break;
                        }
                    }
                    None => guard = cvar.wait(guard).unwrap(),
                }
            }
            guard.woken = false;
            Ok(())
        }
        fn set_wake(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
            let (lock, _) = &*self.state;
            lock.lock().unwrap().wake_cb = Some(wake);
        }
        fn supports_confirmation(&self) -> bool {
            false
        }
        fn workspace(&self) -> ResultOf<Rect> {
            Ok(SCREEN)
        }
        fn displays(&self) -> ResultOf<Vec<crate::desktop::MonitorInfo>> {
            Ok(vec![crate::desktop::MonitorInfo {
                id: "wake".into(),
                bounds: SCREEN,
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }])
        }
        fn draw_update(&mut self, u: DrawUpdate<'_>) -> ResultOf<()> {
            if u.panel.is_some() {
                let (lock, cvar) = &*self.state;
                lock.lock().unwrap().panels += 1;
                cvar.notify_all();
            }
            Ok(())
        }
        fn draw(&mut self, _: Option<&Pixmap>, _: &Pixmap, _: Rect, _: Rect) -> ResultOf<()> {
            Ok(())
        }
        fn set_visible(&mut self, _: bool) -> ResultOf<()> {
            Ok(())
        }
        fn set_editing(&mut self, _: bool) -> ResultOf<()> {
            Ok(())
        }
        fn poll(&mut self) -> ResultOf<Vec<UiInput>> {
            Ok(Vec::new())
        }
    }

    let state = Arc::new((
        Mutex::new(WakeState {
            woken: false,
            waits: 0,
            panels: 0,
            wake_cb: None,
        }),
        Condvar::new(),
    ));
    let clone = state.clone();
    let overlay = NativeOverlay::start(
        move || Ok(WakeSurfaces { state: clone }),
        HudOptions::default(),
    )
    .unwrap();
    assert!(!overlay.supports_confirmation());
    assert!(overlay.is_visible_surface());
    {
        let (lock, cvar) = &*state;
        let mut guard = lock.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while guard.waits == 0 {
            let (next, res) = cvar
                .wait_timeout(
                    guard,
                    deadline.saturating_duration_since(std::time::Instant::now()),
                )
                .unwrap();
            guard = next;
            assert!(!res.timed_out());
        }
        if let Some(cb) = guard.wake_cb.clone() {
            drop(guard);
            cb();
        }
    }
    overlay.toggle_quick_panel();
    {
        let (lock, cvar) = &*state;
        let mut guard = lock.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while guard.panels == 0 {
            let (next, res) = cvar
                .wait_timeout(
                    guard,
                    deadline.saturating_duration_since(std::time::Instant::now()),
                )
                .unwrap();
            guard = next;
            assert!(!res.timed_out());
        }
    }
    drop(overlay);
}

#[tokio::test(start_paused = true)]
async fn quiet_listening_pill_has_no_tick_and_one_press_per_gesture() {
    let mut h = hud(PillState::Listening);
    h.request(Command::Style(HudStyle::Pill)).unwrap();
    let mut actions = h.shared.actions.stream();
    advance(Duration::from_secs(60)).await;
    h.poll().unwrap();
    assert!(h.wait_duration(Instant::now()).is_none());
    let n = h.windows.frames.len();
    advance(Duration::from_secs(60)).await;
    h.poll().unwrap();
    assert_eq!(n, h.windows.frames.len());
    h.windows.inputs = vec![
        UiInput::Press(-400, 40),
        UiInput::Click(44, 22, InputSource::Physical, Instant::now()),
        UiInput::Release(-400, 40),
    ];
    h.poll().unwrap();
    assert!(h.windows.panel);
    let (r, _) = h
        .chrome
        .view
        .as_ref()
        .unwrap()
        .targets()
        .find(|(_, t)| **t == panel::PanelTarget::Action(PanelAction::Pause))
        .unwrap();
    h.windows.inputs = vec![
        UiInput::PanelClick(r.x + 5, r.y + 5),
        UiInput::PanelClick(r.x + 5, r.y + 5),
    ];
    h.poll().unwrap();
    assert!(!h.windows.panel);
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::Pause))
    );
    assert!(actions.next().now_or_never().is_none());
    h.windows.inputs = vec![UiInput::PillClick(0, 0)];
    h.poll().unwrap();
    assert!(!h.windows.panel);
    h.windows.inputs = vec![UiInput::PillClick(44, 22)];
    h.poll().unwrap();
    assert!(h.windows.panel);
}
