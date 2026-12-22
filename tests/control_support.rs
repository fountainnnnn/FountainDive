//! In-memory implementations of the core model, desktop, overlay, and audio traits shared by integration suites.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};
use std::time::Duration;

use fountaindive::{
    audio::{AudioBackend, AudioError},
    control::{
        Action, ControlConfig, ControlHandle, ControlStatus, Envelope, Update, start_control,
    },
    desktop::*,
    models::*,
    overlay::*,
};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::{
    StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use image::RgbaImage;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub struct Events<T> {
    tx: Mutex<UnboundedSender<T>>,
    rx: Mutex<Option<UnboundedReceiver<T>>>,
}

impl<T> Default for Events<T> {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded();
        Self {
            tx: Mutex::new(tx),
            rx: Mutex::new(Some(rx)),
        }
    }
}

impl<T> Events<T> {
    pub fn push(&self, value: T) {
        self.tx.lock().unwrap().unbounded_send(value).unwrap();
    }

    pub fn stream(&self) -> UnboundedReceiver<T> {
        // Local patch: a stream opened again (the microphone after a pause)
        // gets a fresh channel.
        self.rx.lock().unwrap().take().unwrap_or_else(|| {
            let (tx, rx) = mpsc::unbounded();
            *self.tx.lock().unwrap() = tx;
            rx
        })
    }
}

#[derive(Default)]
pub struct Harness {
    pub preview_surface: FakeOverlay,
    pub input: Events<InputEvent>,
    pub hud: Events<OverlayEvent>,
    pub tokens: Mutex<Vec<CancellationToken>>,
    pub actuator: tokio::sync::Mutex<()>,
    pub preview_gate: tokio::sync::Mutex<()>,
    pub preview_ack: tokio::sync::Mutex<()>,
    pub brains: Mutex<Vec<(Ctx, UnboundedSender<BrainEvent>)>>,
    pub retired: Mutex<Vec<String>>,
    pub brain_inputs: Arc<Mutex<Vec<BrainInput>>>,
    /// Local patch: request texts as sent, with any new-task note.
    pub raw_texts: Arc<Mutex<Vec<String>>>,
    pub goals: Mutex<Vec<MotorGoal>>,
    pub motor_events: Mutex<Option<Vec<MotorEvent>>>,
    pub checks: Mutex<Vec<Check>>,
    pub capabilities: ModelCapabilities,
    pub microphones: Mutex<Vec<UnboundedSender<Pcm>>>,
    pub speech_tokens: Mutex<Vec<CancellationToken>>,
    pub captures: AtomicU64,
    pub pixel: AtomicU8,
    pub window: AtomicU64,
    pub fail_capture: AtomicBool,
    /// Capture works, but nothing can be injected, as on native Wayland today.
    pub capture_only: AtomicBool,
    pub stall_capture: AtomicBool,
    pub stall_prompt: AtomicBool,
    pub stall_canvas: AtomicBool,
    pub applied: Mutex<Vec<(u64, Primitive)>>,
    pub scenes: Mutex<Vec<Scene>>,
    pub trace: Mutex<Vec<&'static str>>,
    /// Local patch: "other apps" are playing sound now, or when they last were.
    pub media_on: AtomicBool,
    pub media_at: Mutex<Option<std::time::Instant>>,
    /// Local patch: the app in front, instead of "Editor".
    pub front_app: Mutex<Option<String>>,
    /// Local patch: the accessibility elements of the app in front, as they
    /// are now. Empty: the desktop offers no element list.
    pub elements: Mutex<Vec<elements::Element>>,
    /// Local patch: native element actions, by element handle.
    pub element_calls: Mutex<Vec<(u64, elements::ElementCall)>>,
    /// Local patch: no element takes native keyboard focus (AXFocused).
    pub focus_unsupported: AtomicBool,
}

/// Local patch: the wake-word pre-filter calls a paid remote model when a
/// key is configured on this machine. Tests never make that call: the
/// scripted stand-in gives no verdict (speech goes to the brain labelled as
/// unsure), except for words tagged #drop or #pass.
pub fn quiet_request_filter() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: set once, before this test starts an owner, and only ever to the
    // same value; Rust's own environment access is serialized.
    ONCE.call_once(|| unsafe { std::env::set_var("FOUNTAINDIVE_REQUEST_FILTER", "script") });
}

pub fn config() -> ControlConfig {
    quiet_request_filter();
    ControlConfig {
        deadband_px: 6.,
        double_escape_window: Duration::from_millis(400),
        review_timeout: Duration::from_secs(10),
        model_timeout: Duration::from_secs(30),
        capture: CaptureRequest::default(),
        // Local patch: these suites assert exact capture counts and frame ids
        // on a fake screen that never changes by itself, so they take the
        // post-action frame at once, as before. Settling has its own tests.
        settle_limit: Duration::ZERO,
        ..Default::default()
    }
}

impl Harness {
    pub async fn start(self: &Arc<Self>) -> ControlHandle {
        self.start_with_config(config()).await
    }

    pub async fn start_with_config(self: &Arc<Self>, config: ControlConfig) -> ControlHandle {
        self.start_with_overlay(config, self.clone()).await
    }

    pub async fn start_with_overlay(
        self: &Arc<Self>,
        config: ControlConfig,
        overlay: Arc<dyn Overlay>,
    ) -> ControlHandle {
        start_control(
            config,
            self.clone(),
            overlay,
            Some(self.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                speech: self.clone(),
                brain: self.clone(),
                motor: self.clone(),
                verify: self.clone(),
                capabilities: self.capabilities,
            },
        )
        .await
        .unwrap()
    }

    pub fn last_review(&self) -> ReviewPrompt {
        self.scenes
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find_map(|scene| match &scene.pill {
                PillState::Reviewing(prompt) => Some(prompt.clone()),
                _ => None,
            })
            .expect("review presented")
    }

    pub fn confirm(&self, review_id: u64) {
        self.hud
            .push(OverlayEvent::ConfirmClicked(ReviewActivation {
                review_id,
                presentation_id: self.last_review().presentation_id,
                verified_origin: true,
            }));
    }

    pub fn physical(&self, kind: InputKind) {
        self.input.push(InputEvent {
            server_time_ms: None,
            at: Instant::now(),
            source: InputSource::Physical,
            kind,
        });
    }

    /// Local patch: other apps play sound now (true) or fell silent at
    /// `silent_for` ago (false).
    pub fn media(&self, playing: bool, silent_for: Duration) {
        self.media_on.store(playing, Ordering::Relaxed);
        *self.media_at.lock().unwrap() = Some(std::time::Instant::now() - silent_for);
    }

    pub fn log(&self, entry: &'static str) {
        self.trace.lock().unwrap().push(entry);
    }
}

pub fn envelope(status: &ControlStatus) -> Envelope {
    Envelope {
        session_id: status.session_id.clone(),
        generation_id: status.generation_id,
        scene_revision: status.scene_revision,
        observation_id: status.observation_id,
        seq: status.next_seq,
        command_id: format!("command-{}", status.next_seq),
    }
}

impl DesktopBackend for Harness {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            self.log("observe");
            if self.fail_capture.load(Ordering::Relaxed)
                || request.monitor_id.as_deref() == Some("missing")
            {
                return Err(DesktopError::Unavailable("missing monitor".into()));
            }
            if self.stall_capture.load(Ordering::Relaxed) {
                self.log("capturing");
                futures::future::pending::<()>().await;
            }
            let mut frame = RgbaImage::new(64, 48);
            frame.get_pixel_mut(31, 23).0[1] = self.pixel.load(Ordering::Relaxed);
            let bounds = Rect {
                x: -20,
                y: 10,
                width: 640,
                height: 480,
            };
            Ok(Observation {
                observation_id: self.captures.fetch_add(1, Ordering::Relaxed) + 1,
                captured_at: Instant::now(),
                bounds,
                frame: Arc::new(frame),
                monitors: vec![],
                active_window: Some(WindowInfo {
                    editable: Some(true),
                    id: self.window.load(Ordering::Relaxed).to_string(),
                    title: "Draft".into(),
                    app: Some(
                        self.front_app
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| "Editor".into()),
                    ),
                    bounds: Some(bounds),
                }),
                pointer: None,
            })
        })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        Box::pin(async move {
            let _held = self.actuator.lock().await;
            let started_at = Instant::now();
            if token.is_cancelled() {
                return Err(DesktopError::Cancelled);
            }
            self.tokens.lock().unwrap().push(token.clone());
            if matches!(&primitive, Primitive::Text(text) if text == "slow") {
                self.log("holding");
                token.cancelled().await;
                return Err(DesktopError::Cancelled);
            }
            self.log("apply");
            self.applied
                .lock()
                .unwrap()
                .push((observation_id, primitive));
            Ok(Receipt {
                observation_id,
                started_at,
                completed_at: Instant::now(),
            })
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.log("monitor");
        self.input.stream().map(Ok).boxed()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        Box::pin(async {
            let _held = self.actuator.lock().await;
            self.log("release");
            Ok(())
        })
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            capture: true,
            capture_exclusion: true,
            input_injection: !self.capture_only.load(Ordering::Relaxed),
            physical_input_monitoring: true,
            keyboard_confirmation: false,
            intervention: Some(fountaindive::desktop::InterventionCapability {
                source: fountaindive::desktop::InterventionSource::Fake,
                relinquishment_bound: std::time::Duration::from_millis(50),
            }),
        }
    }

    // Local patch: a fake accessibility tree. The list is whatever
    // `elements` holds; reading one again returns its current state.
    fn element_table(
        &self,
        _limits: elements::ElementLimits,
    ) -> BoxFuture<'_, Option<elements::ElementTable>> {
        Box::pin(async move {
            let listed = self.elements.lock().unwrap().clone();
            (!listed.is_empty()).then(|| elements::ElementTable {
                app: "Editor".into(),
                window: "Draft".into(),
                elements: listed,
                ..Default::default()
            })
        })
    }

    fn element_now(
        &self,
        recorded: elements::Element,
    ) -> BoxFuture<'_, Result<Option<elements::Element>, DesktopError>> {
        Box::pin(async move {
            Ok(self
                .elements
                .lock()
                .unwrap()
                .iter()
                .find(|e| e.handle == recorded.handle)
                .cloned())
        })
    }

    fn element_call(
        &self,
        element: elements::Element,
        call: elements::ElementCall,
    ) -> BoxFuture<'_, Result<elements::ElementCallOutcome, DesktopError>> {
        Box::pin(async move {
            use elements::{ElementCall, ElementCallOutcome};
            self.log("element");
            let supported = match &call {
                ElementCall::Press => element.actions.press,
                ElementCall::ShowMenu => element.actions.show_menu,
                ElementCall::Focus => !self.focus_unsupported.load(Ordering::Relaxed),
                ElementCall::SetValue(_) => element.actions.settable_value,
            };
            self.element_calls
                .lock()
                .unwrap()
                .push((element.handle, call));
            Ok(if supported {
                ElementCallOutcome::Done
            } else {
                ElementCallOutcome::Unsupported
            })
        })
    }
}

impl Overlay for Harness {
    fn presentation_slot(&self) -> &PresentationSlot {
        self.preview_surface.presentation_slot()
    }

    fn supports_confirmation(&self) -> bool {
        true
    }

    fn present_reserved(
        &self,
        scene: Scene,
        context: HudContext,
        ticket: PresentationTicket,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            if matches!(context.presentation, HudPresentation::DryRun(_)) {
                self.log("preview queued");
                let _permit = self.preview_gate.lock().await;
                self.preview_surface
                    .present_reserved(scene.clone(), context.clone(), ticket)
                    .await?;
                self.log("preview drawn");
                let _ack = self.preview_ack.lock().await;
            }
            self.present_hud(scene, context).await
        })
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            self.log("present");
            if matches!(scene.pill, PillState::Reviewing(_))
                && self.stall_prompt.load(Ordering::Relaxed)
            {
                self.log("drawing");
                futures::future::pending::<()>().await;
            }
            if !scene.shapes.is_empty() && self.stall_canvas.load(Ordering::Relaxed) {
                self.log("canvas");
                futures::future::pending::<()>().await;
            }
            self.scenes.lock().unwrap().push(scene);
            Ok(())
        })
    }

    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        self.log("hud");
        self.hud.stream().map(Ok).boxed()
    }

    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async {
            self.log("hide");
            Ok(())
        })
    }

    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async {
            self.log("restore");
            Ok(())
        })
    }
}

impl AudioBackend for Harness {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        let (tx, rx) = mpsc::unbounded();
        self.microphones.lock().unwrap().push(tx);
        rx.map(Ok).boxed()
    }

    fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            self.log("play");
            Ok(())
        })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            self.log("flush");
            Ok(())
        })
    }

    fn is_playing(&self) -> bool {
        false
    }

    fn others_audible_at(&self) -> Option<std::time::Instant> {
        if self.media_on.load(Ordering::Relaxed) {
            return Some(std::time::Instant::now());
        }
        *self.media_at.lock().unwrap()
    }
}

impl Speech for Harness {
    fn open(&self, ctx: Ctx, input: Input<Pcm>) -> Output<SpeechEvent> {
        self.speech_tokens
            .lock()
            .unwrap()
            .push(ctx.cancellation_token);
        input
            .map(|samples| {
                Ok(match samples.as_slice() {
                    [1] => SpeechEvent::SpeechStarted,
                    [2] => SpeechEvent::Partial("dra".into()),
                    [3] => SpeechEvent::Final("draft".into()),
                    _ => SpeechEvent::Audio(samples),
                })
            })
            .boxed()
    }
}

impl Brain for Harness {
    fn retire_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.retired.lock().unwrap().push(session_id.into());
        })
    }

    fn open(&self, ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        self.log("brain");
        let (tx, rx) = mpsc::unbounded();
        self.brains.lock().unwrap().push((ctx, tx));
        let history = self.brain_inputs.clone();
        let raw = self.raw_texts.clone();
        let record = input.filter_map(move |item| {
            if let BrainInput::Text(text) = &item {
                raw.lock().unwrap().push(text.clone());
            }
            // Local patch: the new-task note is checked by its own tests;
            // the rest compare the request words themselves.
            let item = match item {
                BrainInput::Text(text) => BrainInput::Text(
                    text.strip_prefix(NEW_TASK_MARK)
                        .map(|rest| rest.trim_start().to_owned())
                        .unwrap_or(text),
                ),
                other => other,
            };
            history.lock().unwrap().push(item);
            futures::future::ready(None)
        });
        stream::select(record, rx.map(Ok)).boxed()
    }
}

impl Motor for Harness {
    fn run(&self, ctx: Ctx, goal: MotorGoal, mut input: Input<Observation>) -> Output<MotorEvent> {
        self.log("motor");
        self.goals.lock().unwrap().push(goal.clone());
        self.tokens.lock().unwrap().push(ctx.cancellation_token);
        if let Some(events) = self.motor_events.lock().unwrap().take() {
            return stream::iter(events.into_iter().map(Ok)).boxed();
        }
        if self.capabilities.continuous_motor {
            return stream::once(async move {
                let _ = input.next().await.unwrap();
                // Finish processing after the one-frame queue fills, then demand another frame.
                tokio::time::sleep(Duration::from_millis(55)).await;
                let _ = input.next().await.unwrap();
                let frame = input.next().await.unwrap();
                Ok(MotorEvent::Samples {
                    observation_id: frame.observation_id,
                    timed_pointer_states: vec![TimedPointerState {
                        offset: Duration::ZERO,
                        state: PointerState {
                            point: NormPoint { x: 0.4, y: 0.5 },
                            left: false,
                            right: false,
                            scroll: 0,
                        },
                    }],
                })
            })
            .chain(stream::iter([Ok(MotorEvent::Finished {
                status: MotorStatus::Completed,
            })]))
            .boxed();
        }
        stream::once(async move {
            let id = input.next().await.unwrap().observation_id;
            let locate = |query| {
                Ok(MotorEvent::Target {
                    observation_id: id,
                    point: match query {
                        Target::Point(point) => point,
                        Target::Query(_) => NormPoint { x: 0.25, y: 0.75 },
                    },
                    bounds: None,
                })
            };
            let mut events = match goal {
                MotorGoal::Click { query, .. }
                | MotorGoal::Move { query }
                | MotorGoal::Locate { query }
                | MotorGoal::Scroll { target: query, .. } => vec![locate(query)],
                MotorGoal::Drag { from, to } => vec![locate(from), locate(to)],
            };
            events.push(Ok(MotorEvent::Finished {
                status: MotorStatus::Completed,
            }));
            stream::iter(events)
        })
        .flatten()
        .boxed()
    }
}

impl Verify for Harness {
    fn assess(&self, _: Ctx, check: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        self.log("verify");
        self.checks.lock().unwrap().push(check);
        Box::pin(async {
            Ok(Verdict::Confirmed {
                reason: "matched".into(),
            })
        })
    }
}

pub fn query_click(label: &str) -> Update {
    Update::Ready(Action::Click {
        target: Target::Query(label.into()),
        button: MouseButton::Left,
        count: 1,
    })
}

#[derive(Default)]
pub struct Recorder {
    pub io: Arc<Harness>,
    pub shown: Mutex<Vec<(Scene, HudContext)>>,
    pub cues: Mutex<Vec<HudCue>>,
    pub recognition: Events<Result<SpeechEvent, ModelError>>,
    pub microphone: Mutex<Option<tokio_util::sync::CancellationToken>>,
}

impl Speech for Recorder {
    fn open(&self, ctx: Ctx, _: Input<Pcm>) -> Output<SpeechEvent> {
        *self.microphone.lock().unwrap() = Some(ctx.cancellation_token);
        self.recognition.stream().boxed()
    }
}

impl Overlay for Recorder {
    fn presentation_slot(&self) -> &PresentationSlot {
        self.io.presentation_slot()
    }

    fn supports_confirmation(&self) -> bool {
        true
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.io.present(scene)
    }

    fn present_hud(
        &self,
        scene: Scene,
        context: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            self.present(scene.clone()).await?;
            self.shown.lock().unwrap().push((scene, context));
            Ok(())
        })
    }

    fn invalidate_feedback(&self, _generation_id: u64) {
        self.io.log("invalidate");
    }

    fn feedback(&self, cue: HudCue) {
        self.cues.lock().unwrap().push(cue);
    }

    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        Overlay::events(self.io.as_ref())
    }

    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.io.hide_for_capture()
    }

    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.io.restore_after_capture()
    }
}

impl Recorder {
    pub fn listening(duplex: bool) -> Arc<Self> {
        quiet_request_filter();
        Arc::new(Self {
            io: Arc::new(Harness {
                capabilities: ModelCapabilities {
                    speech_input: true,
                    brain_audio_input: duplex,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    pub async fn start(self: &Arc<Self>) -> ControlHandle {
        self.start_with(self.io.clone(), self.io.clone()).await
    }

    pub async fn start_with(
        self: &Arc<Self>,
        desktop: Arc<dyn DesktopBackend>,
        verify: Arc<dyn Verify>,
    ) -> ControlHandle {
        start_control(
            config(),
            desktop,
            self.clone(),
            Some(self.io.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                speech: self.clone(),
                brain: self.io.clone(),
                motor: self.io.clone(),
                verify,
                capabilities: self.io.capabilities,
            },
        )
        .await
        .unwrap()
    }

    pub fn last(&self) -> (Scene, HudContext) {
        self.shown.lock().unwrap().last().unwrap().clone()
    }

    pub fn partials(&self) -> Vec<String> {
        self.cues
            .lock()
            .unwrap()
            .iter()
            .filter_map(|cue| match &cue.kind {
                HudCueKind::Partial(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}
