//! Local patch: the frame sent with an action's result shows the action's
//! effect, and the result says plainly whether the screen changed.
#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};

use fountaindive::{
    control::*,
    desktop::{
        Capabilities, CaptureRequest, DesktopBackend, DesktopError, InputEvent, MouseButton,
        NormPoint, Observation, Primitive, Receipt,
    },
    models::{BrainEvent, BrainInput, ModelBundle, NoopDecider, Target},
};
use futures::{future::BoxFuture, stream::BoxStream};
use tokio::time::{Instant, timeout};

use support::*;

/// A screen that redraws `lag` after each input, the way a launched app or a
/// Spotlight panel appears some time after the key or command that opened it.
/// From then on the frame shows a new region, and the front app becomes
/// `front` when one is set.
struct LaggingDesktop {
    io: Arc<Harness>,
    lag: Duration,
    front: Option<&'static str>,
    applied: Mutex<Vec<Instant>>,
}

impl LaggingDesktop {
    fn new(io: &Arc<Harness>, lag: Duration, front: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            io: io.clone(),
            lag,
            front,
            applied: Mutex::default(),
        })
    }
}

impl DesktopBackend for LaggingDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            let mut observation = self.io.observe(request).await?;
            let shown = self
                .applied
                .lock()
                .unwrap()
                .iter()
                .filter(|at| at.elapsed() >= self.lag)
                .count();
            if shown > 0 {
                let mut frame = (*observation.frame).clone();
                // Each landed input draws a block in its own place.
                for x in 0..8 {
                    for y in 0..8 {
                        frame.get_pixel_mut(4 + x, (4 + 9 * shown as u32 + y) % 48).0 =
                            [255, 255, 255, 255];
                    }
                }
                observation.frame = Arc::new(frame);
                if let (Some(app), Some(window)) = (self.front, &mut observation.active_window) {
                    window.app = Some(app.into());
                    window.title = app.into();
                }
            }
            Ok(observation)
        })
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        Box::pin(async move {
            let receipt = self.io.apply(id, primitive, token).await?;
            self.applied.lock().unwrap().push(Instant::now());
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.io.as_ref())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.io.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.io.capabilities()
    }
}

async fn start(
    io: &Arc<Harness>,
    desktop: Arc<dyn DesktopBackend>,
    settle_limit: Duration,
) -> ControlHandle {
    let control = start_control(
        ControlConfig {
            settle_limit,
            action_block_enabled: true,
            ..config()
        },
        desktop,
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("go".into()).await.unwrap();
    wait_inputs(io, 2).await;
    control
}

/// Sleeps rather than yields, so a paused test clock can move on to the
/// owner's own timers.
async fn wait_inputs(io: &Harness, count: usize) {
    timeout(Duration::from_secs(30), async {
        while io.brain_inputs.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("brain input timed out");
}

struct Step {
    result: ResultMsg,
    effect: Option<ActionEffect>,
    frame: Observation,
    /// Test-clock time from sending the step to its result.
    took: Duration,
}

async fn step(io: &Harness, control: &ControlHandle, update: Update) -> Step {
    let offset = io.brain_inputs.lock().unwrap().len();
    let envelope = envelope(&control.status().await.unwrap());
    let started = Instant::now();
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    wait_inputs(io, offset + 2).await;
    let took = started.elapsed();
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { result, effect, .. } = &inputs[offset] else {
        panic!("expected a tool result, got {:?}", inputs[offset]);
    };
    let BrainInput::Observation { observation, .. } = &inputs[offset + 1] else {
        panic!("expected the frame after the result");
    };
    Step {
        result: result.clone(),
        effect: effect.clone(),
        frame: observation.clone(),
        took,
    }
}

fn key(keys: &[&str]) -> Update {
    Update::Ready(Action::Key {
        chord: keys.iter().map(|k| (*k).into()).collect(),
    })
}

fn drawn(frame: &Observation) -> bool {
    frame.frame.get_pixel(5, 14).0 == [255, 255, 255, 255]
}

#[tokio::test(start_paused = true)]
async fn the_result_frame_shows_an_effect_that_lands_after_the_input() {
    // Before: the frame was taken right after the key, so the model saw no
    // Spotlight panel and tried another way.
    let io = Arc::new(Harness::default());
    let desktop = LaggingDesktop::new(&io, Duration::from_millis(400), Some("Spotlight"));
    let control = start(&io, desktop, Duration::ZERO).await;
    let early = step(&io, &control, key(&["Cmd", "Space"])).await;
    assert!(!drawn(&early.frame), "the old behaviour looked too early");
    assert_eq!(early.effect.unwrap().screen_changed, Some(false));

    // After: the owner waits for the change and for the screen to settle.
    let io = Arc::new(Harness::default());
    let desktop = LaggingDesktop::new(&io, Duration::from_millis(400), Some("Spotlight"));
    let control = start(&io, desktop, Duration::from_millis(1500)).await;
    let settled = step(&io, &control, key(&["Cmd", "Space"])).await;
    assert!(matches!(settled.result, ResultMsg::Executed { .. }));
    assert!(drawn(&settled.frame), "the frame must show the effect");
    assert_eq!(
        settled.frame.active_window.as_ref().unwrap().app.as_deref(),
        Some("Spotlight")
    );
    let effect = settled.effect.unwrap();
    assert_eq!(effect.screen_changed, Some(true));
    assert_eq!(effect.front_app.as_deref(), Some("Spotlight"));
    assert!(!effect.still_changing);
    assert_eq!(effect.note, None);
    // It waited about as long as the effect took, not the whole limit.
    assert!(settled.took >= Duration::from_millis(400), "{:?}", settled.took);
    assert!(settled.took < Duration::from_millis(1000), "{:?}", settled.took);
    assert_eq!(
        control.status().await.unwrap().observation_id,
        Some(settled.frame.observation_id)
    );
}

#[tokio::test(start_paused = true)]
async fn typing_whose_effect_is_already_visible_adds_no_wait() {
    let io = Arc::new(Harness::default());
    let desktop = LaggingDesktop::new(&io, Duration::ZERO, None);
    let control = start(&io, desktop, Duration::from_millis(1500)).await;
    let captures = io.captures.load(Ordering::Relaxed);
    let typed = step(&io, &control, Update::Ready(Action::Text("hello".into()))).await;
    assert!(drawn(&typed.frame));
    assert_eq!(typed.effect.unwrap().screen_changed, Some(true));
    // One capture, as before, and no time spent waiting.
    assert_eq!(io.captures.load(Ordering::Relaxed), captures + 1);
    assert!(typed.took < Duration::from_millis(20), "{:?}", typed.took);

    // A shortcut whose effect is drawn at once costs one more capture to see
    // that the screen is stable, and a single short poll gap.
    let captures = io.captures.load(Ordering::Relaxed);
    let shortcut = step(&io, &control, key(&["Cmd", "N"])).await;
    assert_eq!(shortcut.effect.unwrap().screen_changed, Some(true));
    assert!(shortcut.took < Duration::from_millis(60), "{:?}", shortcut.took);
    assert!(io.captures.load(Ordering::Relaxed) <= captures + 3);

    // A wait is not an action on the screen: one capture, no settling.
    let captures = io.captures.load(Ordering::Relaxed);
    let wait = step(&io, &control, Update::Ready(Action::Wait(Duration::from_millis(5)))).await;
    assert_eq!(wait.effect, None);
    assert_eq!(io.captures.load(Ordering::Relaxed), captures + 1);
}

#[tokio::test(start_paused = true)]
async fn waiting_for_a_change_is_bounded_and_typing_gives_up_sooner() {
    let io = Arc::new(Harness::default());
    let control = start(&io, io.clone(), Duration::from_millis(1500)).await;
    let shortcut = step(&io, &control, key(&["Cmd", "N"])).await;
    assert!(shortcut.took >= Duration::from_millis(1500), "{:?}", shortcut.took);
    assert!(shortcut.took < Duration::from_millis(1700), "{:?}", shortcut.took);
    // Fewer captures than the desktop keeps in its observation history.
    assert!(io.captures.load(Ordering::Relaxed) < 16);
    let typed = step(&io, &control, Update::Ready(Action::Text("x".into()))).await;
    assert!(typed.took >= Duration::from_millis(300), "{:?}", typed.took);
    assert!(typed.took < Duration::from_millis(400), "{:?}", typed.took);
}

#[tokio::test(start_paused = true)]
async fn no_visible_change_is_said_plainly_and_a_third_identical_try_is_blocked() {
    let io = Arc::new(Harness::default());
    let control = start(&io, io.clone(), Duration::from_millis(300)).await;
    let first = step(&io, &control, key(&["Cmd", "N"])).await;
    assert!(matches!(first.result, ResultMsg::Executed { .. }));
    let effect = first.effect.clone().unwrap();
    assert_eq!(effect.screen_changed, Some(false));
    assert!(effect.note.as_deref().unwrap().contains("did not change"));
    let payload = first.result.wire_payload_with(first.effect.as_ref());
    assert_eq!(payload["screen"], "no visible change");
    assert_eq!(payload["status"], "executed");

    let second = step(&io, &control, key(&["Cmd", "N"])).await;
    assert!(matches!(second.result, ResultMsg::Executed { .. }));
    assert!(
        second.effect.unwrap().note.unwrap().contains("third identical attempt will be blocked")
    );

    let third = step(&io, &control, key(&["Cmd", "N"])).await;
    assert!(
        matches!(&third.result, ResultMsg::Nack { reason, .. } if reason.contains("twice with no visible change")),
        "{:?}",
        third.result
    );
    assert_eq!(io.applied.lock().unwrap().len(), 2, "the third try never ran");
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    // Something different still runs, and resets the streak.
    let other = step(&io, &control, key(&["Cmd", "O"])).await;
    assert!(matches!(other.result, ResultMsg::Executed { .. }));
    assert_eq!(io.applied.lock().unwrap().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn repeating_an_action_that_worked_is_allowed_but_flagged() {
    let io = Arc::new(Harness::default());
    let desktop = LaggingDesktop::new(&io, Duration::ZERO, None);
    let control = start(&io, desktop, Duration::from_millis(300)).await;
    let first = step(&io, &control, key(&["Cmd", "N"])).await;
    let effect = first.effect.unwrap();
    assert_eq!(effect.screen_changed, Some(true));
    assert_eq!(effect.note, None);
    let again = step(&io, &control, key(&["Cmd", "N"])).await;
    assert!(matches!(again.result, ResultMsg::Executed { .. }));
    let note = again.effect.unwrap().note.unwrap();
    assert!(note.contains("already took effect"), "{note}");
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn pressing_down_five_times_and_scrolling_keep_working() {
    let io = Arc::new(Harness::default());
    let desktop = LaggingDesktop::new(&io, Duration::ZERO, None);
    let control = start(&io, desktop, Duration::from_millis(300)).await;
    for _ in 0..5 {
        let down = step(&io, &control, key(&["Down"])).await;
        assert!(matches!(down.result, ResultMsg::Executed { .. }));
        let effect = down.effect.unwrap();
        assert_eq!(effect.screen_changed, Some(true));
        assert_eq!(effect.note, None, "stepping keys are meant to repeat");
    }
    let scroll = Update::Ready(Action::Scroll {
        target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
        delta: -3,
    });
    for _ in 0..5 {
        let scrolled = step(&io, &control, scroll.clone()).await;
        assert!(
            !matches!(scrolled.result, ResultMsg::Nack { .. } | ResultMsg::Failed(_)),
            "{:?}",
            scrolled.result
        );
        assert_eq!(scrolled.effect.unwrap().note, None);
    }
    assert_eq!(io.applied.lock().unwrap().len(), 10);
}

#[tokio::test(start_paused = true)]
async fn a_block_reports_one_effect_and_names_the_step_that_changed_nothing() {
    let io = Arc::new(Harness::default());
    let control = start(&io, io.clone(), Duration::from_millis(300)).await;
    let block = ActionBlock::new(vec![
        ActionBlockStep::PressKey {
            chord: vec!["Cmd".into(), "N".into()],
        },
        ActionBlockStep::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        },
    ])
    .unwrap();
    let ran = step(&io, &control, Update::Block(block)).await;
    assert!(
        matches!(ran.result, ResultMsg::Block(BlockOutcome::Completed { completed_steps: 2 })),
        "{:?}",
        ran.result
    );
    let effect = ran.effect.unwrap();
    assert_eq!(effect.screen_changed, Some(false));
    assert!(effect.note.unwrap().starts_with("Step 2: "));
}

#[test]
fn the_wire_payload_carries_the_effect_fields_only_when_measured() {
    let result = ResultMsg::Failed("nope".into());
    assert_eq!(result.wire_payload_with(None), result.wire_payload());
    let unmeasured = ActionEffect {
        note: Some("n".into()),
        ..Default::default()
    };
    let payload = result.wire_payload_with(Some(&unmeasured));
    assert!(payload.get("screen").is_none());
    assert_eq!(payload["note"], "n");
    let launched = ActionEffect {
        screen_changed: Some(true),
        front_app: Some("Calculator".into()),
        still_changing: true,
        note: None,
    };
    let payload = result.wire_payload_with(Some(&launched));
    assert_eq!(payload["screen"], "changed");
    assert_eq!(payload["front_app"], "Calculator");
    assert_eq!(payload["still_changing"], true);
    assert!(payload.get("note").is_none());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_script_result_comes_with_a_frame_taken_after_it_ran() {
    // Real time: a paused test clock would jump past the script's own timeout
    // while the child process runs.
    // Before: scripts answered without a new capture, so the model got the
    // screen from before the script ran and repeated work that had worked.
    let io = Arc::new(Harness::default());
    let control = start(&io, io.clone(), Duration::from_millis(1500)).await;
    let before = control.status().await.unwrap().observation_id.unwrap();
    let script = Update::SemanticAction {
        intent: "run_shell".into(),
        target: "true".into(),
        expected_effect: "nothing visible".into(),
    };
    let ran = step(&io, &control, script).await;
    assert!(matches!(ran.result, ResultMsg::Verified(_)), "{:?}", ran.result);
    assert!(ran.frame.observation_id > before);
    let effect = ran.effect.unwrap();
    assert_eq!(effect.screen_changed, Some(false));
    // A quiet screen after a script is not a failure: no advice to change course.
    assert_eq!(effect.note, None);
    // A command that does not touch the screen is not waited on (the old
    // fixed 600 ms sleep is gone too).
    assert!(ran.took < Duration::from_millis(500), "{:?}", ran.took);
}

/// Local patch: a screen whose content changes on a timer, not on input:
/// a page that finishes loading at `ready`, and from the first input on an
/// optional square that changes on every capture (an animation in place
/// when small, a busy screen when large).
struct TimedDesktop {
    io: Arc<Harness>,
    ready: Mutex<Option<Instant>>,
    flicker: Option<u32>,
    inputs: std::sync::atomic::AtomicUsize,
    frames: std::sync::atomic::AtomicU32,
}

impl TimedDesktop {
    fn new(io: &Arc<Harness>, flicker: Option<u32>) -> Arc<Self> {
        Arc::new(Self {
            io: io.clone(),
            ready: Mutex::default(),
            flicker,
            inputs: Default::default(),
            frames: Default::default(),
        })
    }
}

impl DesktopBackend for TimedDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            let mut observation = self.io.observe(request).await?;
            let mut frame = (*observation.frame).clone();
            let loaded = self.ready.lock().unwrap().is_some_and(|at| Instant::now() >= at);
            if loaded || self.inputs.load(Ordering::Relaxed) > 0 {
                // The page, or the action's effect: the block `drawn` checks.
                for x in 0..8 {
                    for y in 0..8 {
                        frame.get_pixel_mut(4 + x, 13 + y).0 = [255, 255, 255, 255];
                    }
                }
            }
            if let Some(size) = self.flicker.filter(|_| self.inputs.load(Ordering::Relaxed) > 0) {
                let shade = 40 + 30 * (self.frames.fetch_add(1, Ordering::Relaxed) % 4) as u8;
                for x in 0..size {
                    for y in 0..size.min(40) {
                        frame.get_pixel_mut(20 + x, 4 + y).0 = [shade, shade, shade, 255];
                    }
                }
            }
            observation.frame = Arc::new(frame);
            Ok(observation)
        })
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        Box::pin(async move {
            let receipt = self.io.apply(id, primitive, token).await?;
            self.inputs.fetch_add(1, Ordering::Relaxed);
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.io.as_ref())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.io.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.io.capabilities()
    }
}

/// Local patch: every wait in a day's runs was for a page to load (3 s or
/// 3.5 s). A long wait now ends once the screen has changed and held still;
/// a screen that does not change still gets the whole wait, and short waits
/// between steps are plain sleeps.
#[tokio::test(start_paused = true)]
async fn a_long_wait_ends_once_the_page_has_loaded_and_held_still() {
    let io = Arc::new(Harness::default());
    let desktop = TimedDesktop::new(&io, None);
    let control = start(&io, desktop.clone(), Duration::from_millis(1500)).await;
    *desktop.ready.lock().unwrap() = Some(Instant::now() + Duration::from_millis(600));
    let captures = io.captures.load(Ordering::Relaxed);
    let loaded = step(&io, &control, Update::Ready(Action::Wait(Duration::from_secs(3)))).await;
    assert!(matches!(loaded.result, ResultMsg::Executed { .. }), "{:?}", loaded.result);
    assert!(drawn(&loaded.frame), "the frame shows the loaded page");
    assert!(loaded.took >= Duration::from_millis(600), "{:?}", loaded.took);
    assert!(loaded.took < Duration::from_millis(2000), "{:?}", loaded.took);
    // A few looks, well inside the desktop's history of 16 frames.
    assert!(io.captures.load(Ordering::Relaxed) - captures <= 9);

    // Nothing changes: the whole wait, as asked.
    let still = step(&io, &control, Update::Ready(Action::Wait(Duration::from_secs(3)))).await;
    assert!(still.took >= Duration::from_secs(3), "{:?}", still.took);
    assert!(still.took < Duration::from_millis(3200), "{:?}", still.took);

    // A short wait is a plain sleep: one capture for the result, no looks.
    let captures = io.captures.load(Ordering::Relaxed);
    let short = step(&io, &control, Update::Ready(Action::Wait(Duration::from_millis(800)))).await;
    assert!(short.took >= Duration::from_millis(800), "{:?}", short.took);
    assert_eq!(io.captures.load(Ordering::Relaxed), captures + 1);
}

/// Local patch: after the action's effect appeared, a small animation that
/// keeps repeating in one place ends the wait at ANIMATION_LIMIT (0.9 s)
/// instead of the full bound; the result still says the screen was
/// changing. A large area that keeps changing keeps the full bound.
#[tokio::test(start_paused = true)]
async fn a_small_animation_in_one_place_ends_the_settle_wait_sooner() {
    let io = Arc::new(Harness::default());
    let desktop = TimedDesktop::new(&io, Some(6));
    let control = start(&io, desktop, Duration::from_millis(1500)).await;
    let spinner = step(&io, &control, key(&["Cmd", "N"])).await;
    assert!(drawn(&spinner.frame));
    let effect = spinner.effect.unwrap();
    assert_eq!(effect.screen_changed, Some(true));
    assert!(effect.still_changing, "the screen was still moving");
    assert!(spinner.took >= Duration::from_millis(900), "{:?}", spinner.took);
    assert!(spinner.took < Duration::from_millis(1200), "{:?}", spinner.took);

    let io = Arc::new(Harness::default());
    let desktop = TimedDesktop::new(&io, Some(40));
    let control = start(&io, desktop, Duration::from_millis(1500)).await;
    let busy = step(&io, &control, key(&["Cmd", "N"])).await;
    assert!(busy.effect.unwrap().still_changing);
    assert!(busy.took >= Duration::from_millis(1500), "{:?}", busy.took);
}
