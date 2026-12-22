//! The only writer of session state. Slow work is polled alongside input and
//! HUD events. A second operation cannot start until the first one has drained.
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures::{StreamExt, future::BoxFuture, stream::BoxStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::desktop::{InputEvent, InputKind, InputSource};
use crate::models::{BrainEvent, BrainInput, BudgetGuard, Ctx, Output, Pcm, SpeechEvent};
use crate::overlay::{HudContext, HudCue, HudCueKind, HudPhase, OverlayEvent, PillState, Scene};

use super::{work::Work, *};
use SessionState::*;

pub(super) mod admission;
mod send_judge;
pub(super) mod authority;
mod dialogue;
use dialogue::{Destination, Dialogue, Microphone, ToolCall, TurnWork, next_work};
mod feedback;
pub(super) mod session;
use feedback::ActionFeedback;
use session::Step;
pub(super) mod review;
use review::Pending;

const MAX_AUDIO_CHUNKS: usize = 512;
const MAX_AUDIO_SAMPLES: usize = 24_000 * 60;

type Job = BoxFuture<'static, (Work, Completion)>;
type MemoryReloadTask = (
    Reply<()>,
    tokio::task::JoinHandle<Result<crate::config::MemorySnapshot, ControlError>>,
);

enum Completion {
    Prompt(
        ProposalOrigin,
        Option<Reply<()>>,
        Result<BrainInput, ControlError>,
    ),
    Admitted(Destination, Update, Result<AdmissionDecision, ControlError>),
    Proposed(Destination, Result<ResolvedAction, ControlError>),
    Rechecked(ReviewApproval, Result<Gate, ControlError>),
    Submitted(
        Destination,
        Option<ReviewApproval>,
        Option<gate::ActionProgress>,
        Result<ResultMsg, ControlError>,
    ),
    Observed(Reply<Observation>, Result<Observation, ControlError>),
    /// Local patch: streamed dispatch. The next step (or the end) of a block
    /// the model is still writing.
    Fed(Destination, Result<super::feed::Fed, ControlError>),
    Annotated(
        Destination,
        Result<Vec<OverlayShape>, ControlError>,
        Option<ResultMsg>,
    ),
}

#[derive(PartialEq)]
enum MonitorState {
    Healthy,
    Failed,
    AwaitingPhysicalInput,
}

type Pricing = Arc<dyn Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync>;

// Bind the selected route only during construction. Concurrent control owners
// may use different providers and must never share a process-wide price.
tokio::task_local! { static ROUTE_PRICING: Pricing; }

impl ControlHandle {
    /// Start with a quote for cumulative Brain usage in micro-USD. Return
    /// None when the active route cannot be priced, including partial usage.
    pub async fn start_with_pricing(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        quote: impl Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync + 'static,
    ) -> Result<Self, ControlError> {
        ROUTE_PRICING
            .scope(
                Arc::new(quote),
                start_control(config, desktop, overlay, audio, models),
            )
            .await
    }
}

pub(super) struct Owner {
    pub(super) outcomes: broadcast::Sender<ReviewOutcome>,
    budget: Option<BudgetGuard>,
    monitor: MonitorState,
    review_ctrl: bool,
    status: ControlStatus,
    events: broadcast::Sender<SessionEvent>,
    job: Option<Job>,
    last: Option<Observation>,
    client_observation: Option<Observation>,
    capture_request: CaptureRequest,
    token: CancellationToken,
    config: ControlConfig,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    audio: Option<Arc<dyn AudioBackend>>,
    models: ModelBundle,
    shapes: Vec<OverlayShape>,
    last_escape: Option<InputEvent>,
    takeover_until: Option<Instant>,
    progress: gate::ProgressGuard,
    verify_budget: work::VerifyBudget,
    decider_calls_saved: u64,
    bytes_avoided: u64,
    block: Option<block::BlockRun>,
    /// Local patch: the background capture stream, when switched on.
    capture_stream: Option<Arc<super::stream::CaptureStream>>,
    repeats: gate::RepeatGuard,
    /// Local patch: why the repeat guard refused the last refused step.
    repeat_reason: &'static str,
    /// Local patch: what the tool call in flight did to the screen so far
    /// (all steps of a block), sent with its result.
    pub(super) step_effect: Option<ActionEffect>,
    /// Local patch: a model step acted on the desktop since the last task check.
    pub(super) acted_since_check: bool,
    /// Local patch: the last step's own result confirmed it: a script that
    /// succeeded, or an action whose screen changed and settled.
    pub(super) step_sure: bool,
    pub(super) last_step_sure: bool,
    /// Local patch: the user added to or corrected this task while it ran.
    pub(super) steered_in_task: bool,
    /// Local patch: this conversation already holds an earlier request.
    pub(super) task_history: bool,
    pending: Option<Pending>,
    active_command: Option<ToolCall>,
    hud_command: Option<Arc<str>>,
    /// Local patch: what the model last said it is doing, shown on the pill.
    status_line: String,
    /// Local patch: pointer travel summed over a short window, so a slow,
    /// deliberate mouse movement also counts as taking over.
    travel: (f64, Option<std::time::Instant>),
    /// Local patch: until then, speech needs no wake word.
    pub(super) awake_until: Option<std::time::Instant>,
    /// Local patch: "go to sleep" / "stop listening" was just heard; the
    /// speech handler turns it into the muted state.
    pub(super) sleep_requested: bool,
    last_option: Option<std::time::Instant>,
    last_synthetic: Option<std::time::Instant>,
    /// Local patch: task-check rounds used in the current task.
    pub(super) check_rounds: u8,
    /// Local patch: the request that began the current task.
    pub(super) objective: Option<(std::time::Instant, String)>,
    /// Local patch: user words went to the model after its last request;
    /// it still owes them an answer.
    pub(super) interjected: bool,
    /// Local patch: words passed to the running model that it has not yet
    /// answered with a step or a reply.
    pub(super) owed: Vec<String>,
    /// Local patch: this turn was started by speech that may not have been
    /// for Dive, and the model has not acted on it.
    pub(super) filler_turn: bool,
    /// Local patch: the end-of-task check runs behind an answer already
    /// shown: Dive looks and acts ready, and the check shows only if it acts.
    pub(super) quiet_check: bool,
    /// Local patch: a task paused mid-way, to be continued on resume.
    suspended: Option<session::Suspension>,
    /// Local patch: why the next pause happens; `Some(None)` ends the task.
    pause_why: Option<Option<session::Suspension>>,
    /// Local patch: words said while paused were put to the model; if it
    /// does not act on them, the task goes back to being paused.
    resumed_from: Option<session::Suspension>,
    /// Local patch: the user stepped in during this task.
    taken_over: bool,
    /// Local patch: speech whose turn started before the pre-filter's
    /// verdict, and whether that turn's output is still held.
    ahead: Option<String>,
    holding: bool,
    objective_before: Option<Option<(std::time::Instant, String)>>,
    /// Local patch: utterances the pre-filter dropped in a row.
    drops_in_a_row: u8,
    /// Local patch: a speculative turn is being started right now.
    speculating: bool,
    /// Local patch: the held speculative turn may run once its words are
    /// final; it was started by a wake word; the pre-filter's verdict on it.
    ahead_final: bool,
    ahead_named: bool,
    ahead_verdict: Option<dialogue::Trust>,
    /// Local patch: the utterance in progress: its last partial, and how
    /// many speculative requests it has started.
    draft_last: Option<String>,
    draft_requests: u8,
    /// Local patch: partial texts sent to the pre-filter, and the latest
    /// verdict on one, kept for a final with the same words.
    partial_screens: Vec<String>,
    partial_verdict: Option<(String, dialogue::Trust)>,
    /// Local patch: the user's last physical mouse or keyboard input.
    pub(super) last_physical: Option<Instant>,
    /// Local patch: the turn about to be prepared comes from unsure speech
    /// (set around the call that starts it), so it opens without a busy look.
    pub(super) unsure_next: bool,
    /// Local patch: a task-check round is under way and the model has not
    /// acted in it; its "all done" reply is not shown again.
    pub(super) checking: bool,
    /// Local patch: when the open microphone last delivered audio; shared
    /// with its stream. "Listening" is shown only while this is fresh.
    pub(super) mic_level_at: Arc<Mutex<Option<std::time::Instant>>>,
    /// Local patch: when the current microphone stream was opened.
    pub(super) mic_opened_at: Option<std::time::Instant>,
    /// Local patch: the speech engine is capturing an utterance.
    pub(super) hearing: bool,
    /// Local patch: transcriptions that failed or timed out in a row, and
    /// when the first of them did; a success clears both.
    pub(super) speech_failures: (u8, Option<std::time::Instant>),
    /// Local patch: the pill state last put in a scene, so a change of the
    /// listening look is drawn once and nothing is redrawn otherwise.
    shown_pill: Mutex<Option<PillState>>,
    /// Local patch: words heard while a turn's first request was prepared.
    pub(super) queued_speech: Vec<String>,
    /// Local patch: the latest lines between the user and Dive.
    pub(super) exchange: VecDeque<String>,
    pub(super) task_steps: u32,
    pub(super) typed_in_task: bool,
    /// Local patch: the turn, or the latest words steering it, came from
    /// speech without the wake word, so its sends ask first (see admission).
    pub(super) overheard_turn: bool,
    /// Local patch: when recent speech without the wake word was not for
    /// Dive (dropped by the filter, or left unanswered by the model).
    room: VecDeque<std::time::Instant>,
    /// Local patch: the user was evidently talking to Dive until then (a
    /// task they asked for acted or answered).
    engaged_until: Option<std::time::Instant>,
    /// Local patch: the current turn was started by the user's own words.
    user_turn: bool,
    /// Local patch: the model's last reply showed something.
    said_something: bool,
    /// Local patch: a possibly misheard wake phrase heard while other apps
    /// played sound started or reached this turn: every desktop step asks.
    pub(super) media_turn: bool,
    pub(super) last_finish: Option<std::time::Instant>,
    /// Local patch: the model is doing an ongoing job over what it hears
    /// (it said so with the listening marker); nearby speech goes to it.
    pub(super) interpreting: bool,
    /// Local patch: model text since its last tool call (its reply).
    pub(super) reply_buf: String,
    hud_seq: Arc<AtomicU64>,
    has_partial: bool,
    review_observation: Option<u64>,
    instant_turn: bool,
    command_origin: Option<CommandOrigin>,
    command_acted: bool,
    turn_outcome: CommandOutcome,
    terminal: Option<(Reply<CommandOutcome>, CommandOutcome)>,
    audio_queue: VecDeque<(u64, Pcm)>,
    playing_turn: Option<u64>,
    dialogue: Option<Dialogue>,
    speech: Option<Microphone>,
    playback: Option<BoxFuture<'static, Result<(), AudioError>>>,
    runtime: ControlRuntime,
    muted: bool,
    authority: authority::Authority,
    voice_grant: Option<GrantLease>,
    memory_reload_task: Option<MemoryReloadTask>,
    pending_memory: Option<crate::config::MemorySnapshot>,
    local_locale: crate::i18n::Locale,
    local_skin: crate::config::SkinId,
    local_anchor: crate::config::HudAnchor,
    local_style: crate::config::HudStyle,
    turn: Option<session::Turn>,
    turn_id: u64,
    dry_run_steps: Vec<Step>,
    last_usage: crate::models::brain::Usage,
    active_step: Option<Step>,
}

impl Owner {
    pub(super) fn new(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        runtime: ControlRuntime,
    ) -> Self {
        let events = broadcast::channel(256).0;
        // A bound session meter checks each route at dispatch, including its FreeLocal exemption.
        let brain_limit = config
            .max_session_micro_usd
            .filter(|_| runtime.session_meter.is_none());
        let budget = brain_limit.map(|limit| {
            let pricing = runtime
                .pricing
                .clone()
                .or_else(|| ROUTE_PRICING.try_with(Arc::clone).ok());
            let brain = models.brain.clone();
            let events = events.clone();
            let spent = Mutex::new((0_u64, 0_u64));
            let warned = AtomicBool::new(false);
            BudgetGuard::new(move || {
                let (retired_base, current_meter) = &mut *spent.lock().unwrap();
                if let Some(total) = pricing.as_ref().and_then(|price| price(brain.usage())) {
                    // A lower cumulative quote starts a new meter after retirement.
                    if total < *current_meter {
                        *retired_base = retired_base.saturating_add(*current_meter);
                    }
                    *current_meter = total;
                } else if limit != 0 && !warned.swap(true, Ordering::Relaxed) {
                    let _ = events.send(SessionEvent::Error(
                        "Brain pricing unavailable. The session spending limit cannot be verified."
                            .into(),
                    ));
                }
                retired_base.saturating_add(*current_meter) >= limit
            })
        });
        Self {
            outcomes: broadcast::channel(16).0,
            budget,
            monitor: MonitorState::Healthy,
            review_ctrl: false,
            events,
            status: ControlStatus {
                session_id: Uuid::new_v4().to_string(),
                generation_id: 1,
                scene_revision: 0,
                observation_id: None,
                next_seq: 1,
                state: Ready,
                review_id: None,
                execution_epoch: ExecutionEpoch(1),
                grant_owner: None,
            },
            token: CancellationToken::new(),
            job: None,
            last: None,
            client_observation: None,
            capture_request: config.capture.clone(),
            capture_stream: (config.capture_stream && desktop.capabilities().capture).then(|| {
                super::stream::CaptureStream::start(
                    desktop.clone(),
                    overlay.clone(),
                    config.capture.clone(),
                )
            }),
            config,
            desktop,
            overlay,
            audio,
            models,
            shapes: Vec::new(),
            last_escape: None,
            takeover_until: None,
            progress: gate::ProgressGuard::default(),
            verify_budget: work::VerifyBudget::default(),
            decider_calls_saved: 0,
            bytes_avoided: 0,
            block: None,
            repeats: gate::RepeatGuard::default(),
            repeat_reason: gate::REPEAT_REASON,
            step_effect: None,
            acted_since_check: false,
            step_sure: false,
            last_step_sure: false,
            steered_in_task: false,
            task_history: false,
            pending: None,
            active_command: None,
            hud_command: None,
            status_line: String::new(),
            travel: (0.0, None),
            awake_until: None,
            sleep_requested: false,
            last_option: None,
            last_synthetic: None,
            check_rounds: 0,
            objective: None,
            interjected: false,
            owed: Vec::new(),
            filler_turn: false,
            quiet_check: false,
            suspended: None,
            pause_why: None,
            resumed_from: None,
            taken_over: false,
            ahead: None,
            holding: false,
            objective_before: None,
            drops_in_a_row: 0,
            speculating: false,
            ahead_final: false,
            ahead_named: false,
            ahead_verdict: None,
            draft_last: None,
            draft_requests: 0,
            partial_screens: Vec::new(),
            partial_verdict: None,
            last_physical: None,
            unsure_next: false,
            checking: false,
            mic_level_at: Arc::default(),
            mic_opened_at: None,
            hearing: false,
            speech_failures: (0, None),
            shown_pill: Mutex::new(None),
            queued_speech: Vec::new(),
            exchange: VecDeque::new(),
            task_steps: 0,
            typed_in_task: false,
            overheard_turn: false,
            room: VecDeque::new(),
            engaged_until: None,
            user_turn: false,
            said_something: false,
            media_turn: false,
            last_finish: None,
            interpreting: false,
            reply_buf: String::new(),
            hud_seq: Arc::default(),
            has_partial: false,
            review_observation: None,
            instant_turn: false,
            command_origin: None,
            command_acted: false,
            turn_outcome: CommandOutcome::Completed,
            terminal: None,
            audio_queue: VecDeque::new(),
            playing_turn: None,
            dialogue: None,
            speech: None,
            playback: None,
            runtime,
            muted: false,
            authority: authority::Authority::new(),
            voice_grant: None,
            memory_reload_task: None,
            pending_memory: None,
            local_locale: crate::i18n::Locale::default(),
            local_skin: crate::config::SkinId::default(),
            local_anchor: crate::config::HudAnchor::default(),
            local_style: crate::config::HudStyle::default(),
            turn: None,
            turn_id: 0,
            dry_run_steps: Vec::new(),
            last_usage: crate::models::brain::Usage::default(),
            active_step: None,
        }
    }

    fn spending_limit_reached(&self) -> bool {
        self.budget.as_ref().is_some_and(BudgetGuard::exceeded)
    }

    pub(super) async fn run(
        mut self,
        mut controls: mpsc::Receiver<Control>,
        mut requests: mpsc::Receiver<Request>,
        mut inputs: BoxStream<'static, Result<InputEvent, DesktopError>>,
        hud: BoxStream<'static, Result<OverlayEvent, OverlayError>>,
    ) {
        let mut hud = hud.fuse();
        let mut panel = self.overlay.panel_actions().fuse();
        let mut tray_actions = self
            .runtime
            .tray
            .as_ref()
            .map(|tray| tray.actions())
            .unwrap_or_else(|| Box::pin(futures::stream::pending()))
            .fuse();
        let mut tray_avail = match self.runtime.tray.as_ref() {
            Some(tray) => {
                let mut rx = tray.availability();
                self.overlay.set_tray_availability(*rx.borrow_and_update());
                rx
            }
            None => tokio::sync::watch::channel(crate::tray::TrayAvailability::Unavailable).1,
        };
        let mut watch_tray = self.runtime.tray.is_some();
        self.overlay.set_motion_trail(self.config.motion_trail);
        let mut state = self.status.state;
        // Local patch: a live screen feed while a task runs, one frame a
        // second, so the model sees pages load and its actions land.
        let mut feed = tokio::time::interval(std::time::Duration::from_millis(400));
        feed.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Local patch: re-check once a second that "Listening" is still true
        // (audio still arriving), so a silent microphone shows as such.
        let mut look = tokio::time::interval(std::time::Duration::from_secs(1));
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            // Arm before testing idle so the last read cannot fall between
            // the idle check and registration of the receiver wakeup.
            let feedback_wakeup = self.dialogue.as_ref().and_then(Dialogue::feedback_wakeup);
            let draining_audio = self.finish_if_idle().await;
            self.pace_capture_stream();
            // Local patch: a check running behind a shown answer is ready
            // as far as anyone watching can tell.
            let shown = match self.status.state {
                Running if self.quiet_check => {
                    if self.speech.is_some() { Listening } else { Ready }
                }
                state => state,
            };
            if state != shown {
                state = shown;
                let _ = self.events.send(SessionEvent::State(state));
                self.refresh_local_panel();
            }
            let deadline = self
                .pending
                .as_ref()
                .map(|review| review.prompt.deadline)
                .or_else(|| self.dialogue.as_ref().and_then(|brain| brain.deadline));
            let backlogged = self.dialogue.as_ref().and_then(Dialogue::backlogged);
            let auto_resume = self.auto_resume_at();
            let has_pending = self.pending.is_some();
            let can_request = self.job.is_none();
            let has_work = self.has_work();
            let listening = self.status.state == Listening
                || (self.status.state == Running && (self.filler_turn || self.quiet_check));
            let feeding = self.job.is_none()
                && matches!(self.status.state, Running)
                && self.models.capabilities.brain_video
                && self.dialogue.as_ref().is_some_and(|brain| !brain.dormant);
            tokio::select! {
                biased;
                _ = feed.tick(), if feeding => {
                    let mut work = self.work();
                    if let Ok(observation) = work.capture(work.capture_request.clone()).await {
                        let revision = self.status.scene_revision;
                        self.last = Some(observation.clone());
                        if let Some(brain) = self.dialogue.as_mut() {
                            // The model is still working: keep its deadline fresh.
                            if brain.deadline.is_some() {
                                brain.deadline = Some(Instant::now() + self.config.model_timeout);
                            }
                            brain.push_frame(&observation, revision);
                        }
                    }
                }
                // Local patch: a takeover pause ends by itself once the user
                // has left the mouse and keyboard alone for a moment.
                _ = async { tokio::time::sleep_until(auto_resume.unwrap()).await }, if auto_resume.is_some() => {
                    self.auto_resume().await;
                }
                _ = look.tick(), if listening => self.refresh_look().await,
                _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                    self.pause_with_error(if has_pending {
                        "Confirmation expired. The action was cancelled.".into()
                    } else {
                        ModelError::DeadlineExceeded.to_string()
                    }).await;
                }
                input = inputs.next(), if self.monitor != MonitorState::Failed => match input {
                    Some(Ok(event)) => {
                        if self.monitor == MonitorState::AwaitingPhysicalInput
                            && event.source == InputSource::Physical
                            && self.intervention_available()
                        {
                            self.monitor = MonitorState::Healthy;
                        }
                        self.input(event).await;
                    }
                    failure => {
                        self.monitor = MonitorState::Failed;
                        let reason = failure.and_then(Result::err).map_or_else(|| "disconnected".into(), |e| e.to_string());
                        self.pause_with_error(format!("Physical input monitor unavailable: {reason}")).await;
                    }
                },
                Some(event) = hud.next() => match event {
                    Ok(event) => self.overlay_event(event, &mut inputs).await,
                    Err(_) => { let _ = self.interrupt(Terminated).await; }
                },
                control = controls.recv() => match control {
                    Some(control) => self.control(control, &mut inputs).await,
                    None => break,
                },
                Some(action) = panel.next(), if self.runtime.handle_panel_locally => {
                    self.handle_panel_action(action).await;
                }
                Some(action) = tray_actions.next(), if self.runtime.handle_panel_locally => {
                    self.handle_panel_action(action).await;
                }
                res = tray_avail.changed(), if watch_tray && self.runtime.handle_panel_locally => match res {
                    Ok(()) => self.overlay.set_tray_availability(*tray_avail.borrow_and_update()),
                    Err(_) => watch_tray = false,
                },
                work = next_work(
                    &mut self.dialogue,
                    &mut self.playback,
                    &mut self.job,
                    &mut self.speech,
                    has_pending,
                    self.status.state,
                ), if has_work => match work {
                    TurnWork::Dialogue(event) => self.brain_event(event).await,
                    TurnWork::Playback(Ok(())) => {
                        // The sink can still hold samples after submission completes.
                        self.playback = None;
                        self.start_playback();
                    }
                    TurnWork::Playback(Err(error)) => {
                        self.clear_playback();
                        self.pause_with_error(error).await;
                    }
                    TurnWork::Job(work, completion) => {
                        let mut work = *work;
                        self.record_work(&work);
                        if let Some(effect) = work.effect.take() {
                            self.note_step_effect(effect);
                        }
                        self.job = None;
                        self.active_command = None;
                        self.review_observation = match completion {
                            Completion::Admitted(_, _, Ok(AdmissionDecision::Review { .. }))
                                if self.overlay.supports_confirmation() =>
                            {
                                self.status.observation_id
                            }
                            Completion::Proposed(..) | Completion::Rechecked(..) => {
                                self.review_observation
                            }
                            _ => None,
                        };
                        if let Completion::Observed(reply, Err(error)) = completion {
                            let _ = reply.send(Err(error));
                            continue;
                        }
                        if let Some(frame) = &work.last {
                            self.progress.captured(frame);
                        }
                        if matches!(completion, Completion::Observed(..))
                            && let Some(previous) = self.client_observation.as_ref().or(self.last.as_ref())
                            && let Some(current) = work.last.as_ref()
                        {
                            self.progress.observe(previous, current);
                        }
                        if work.client_frame {
                            self.client_observation = work.last;
                            if self.dialogue.is_none() {
                                self.status.observation_id = self.client_id();
                            }
                        } else {
                            self.last = work.last;
                            self.capture_request = work.capture_request;
                            self.status.observation_id = self.last.as_ref().map(|o| o.observation_id);
                            self.client_observation = None;
                        }
                        match (work.marker, completion) {
                            (Some(marker), Completion::Submitted(reply, None, None, Ok(receipt))) => {
                                // Motor-generated annotations did not pass through submit.
                                match ControlValidation::shape(&marker) {
                                    Ok(()) => self.annotate(reply, vec![marker], Some(receipt)),
                                    Err(error) => self.finish_step(reply, None, Err(error)),
                                }
                            }
                            (_, completion) => self.complete(completion).await,
                        }
                    }
                    TurnWork::Speech(speech) => {
                        self.speech_event(speech).await;
                        self.refresh_look().await;
                    }
                },
                _ = async { feedback_wakeup.unwrap().await }, if feedback_wakeup.is_some() => {}
                permit = async { backlogged.as_ref().unwrap().reserve().await }, if backlogged.is_some() => {
                    // Release the reservation before the sole producer drains feedback first.
                    drop(permit);
                    self.dialogue.as_mut().unwrap().flush_input();
                }
                request = requests.recv(), if can_request => match request {
                    Some(Request::Submit(queued_at, owner, envelope, update, reply)) => {
                        let grant = match owner.filter(|_| self.authority.is_active()) {
                            Some(owner) => {
                                match self.authority.acquire(owner, None, Instant::now().into()) {
                                    Ok(lease) => Some(lease),
                                    Err(holder) => {
                                        let _ = reply.send(Err(ControlError::Busy(holder)));
                                        continue;
                                    }
                                }
                            }
                            None => None,
                        };
                        let reply = Destination {
                            queued: queued_at.elapsed(),
                            grant,
                            caller: Some(reply),
                            ..Destination::new(self.proposal_origin())
                        };
                        self.submit(envelope, update, reply).await;
                    }
                    Some(Request::Observe(request, roi, reply)) => {
                        if blocked(self.status.state) {
                            let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                            continue;
                        }
                        let mut work = self.client_work();
                        self.job = Some(Box::pin(async move {
                            let result = work.capture(request).await.and_then(|frame| {
                                let bounds = frame.bounds;
                                if let Some(roi) = roi
                                    && (roi.width == 0 || roi.height == 0
                                        || !bounds.contains(roi.x, roi.y)
                                        || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
                                        || roi.height > bounds.height - roi.y.abs_diff(bounds.y))
                                {
                                    return Err(ControlError::InvalidRoi {
                                        monitor_id: work.capture_request.monitor_id.take(),
                                        bounds,
                                    });
                                }
                                Ok(frame)
                            });
                            (work, Completion::Observed(reply, result))
                        }));
                    }
                    None => break,
                },
                reloaded = async { (&mut self.memory_reload_task.as_mut().unwrap().1).await }, if self.memory_reload_task.is_some() => {
                    let (reply, _) = self.memory_reload_task.take().unwrap();
                    let result = if self.status.state == Reviewing {
                        Err(ControlError::Blocked(Reviewing))
                    } else {
                        match reloaded {
                            Ok(Ok(snapshot)) => {
                                self.apply_memory_snapshot(snapshot);
                                Ok(())
                            }
                            Ok(Err(error)) => Err(error),
                            Err(_) => Err(ControlError::InvalidRequest("Memory loader unavailable".into())),
                        }
                    };
                    let _ = reply.send(result);
                }
                _ = tokio::time::sleep(Duration::from_millis(50)), if draining_audio => {}
            }
        }
        let _ = self.interrupt(Terminated).await;
    }

    async fn control(
        &mut self,
        control: Control,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        match control {
            Control::Cancel(id, reply) => {
                let _ = reply.send(self.cancel_review(id).await);
            }
            Control::Status(reply) => {
                let status = self.status_snapshot();
                let _ = reply.send(Ok(status));
            }
            Control::ClientStatus(reply) => {
                let mut status = self.status_snapshot();
                if self.dialogue.is_some() || self.client_observation.is_some() {
                    status.observation_id = self.client_id();
                }
                let _ = reply.send(Ok(status));
            }
            Control::AcquireGrant(owner, ttl, reply) => {
                let result = if !self.authority.is_active() {
                    Err(ControlError::Blocked(self.status.state))
                } else {
                    self.require_monitor()
                        .map(|()| self.authority.acquire(owner, ttl, Instant::now().into()))
                };
                let _ = reply.send(result);
            }
            Control::ReleaseGrant(id, reply) => {
                self.authority.release(id);
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
            }
            Control::Subscribe(reply) => {
                let _ = reply.send(Ok(self.events.subscribe()));
            }
            Control::Stop(reply) => {
                let _ = reply.send(self.interrupt(Terminated).await);
            }
            Control::BeginEdit(reply) => {
                let _ = reply.send(self.begin_edit().await);
            }
            Control::ReconnectMonitor(reply) => {
                if self.monitor == MonitorState::Failed {
                    *inputs = self.desktop.events();
                    self.monitor = MonitorState::AwaitingPhysicalInput;
                }
                let _ = reply.send(Ok(()));
            }
            Control::Resume(reply) => {
                let _ = reply.send(self.resume_task().await);
            }
            Control::Interrupt(envelope, update, reply) => {
                let destination = Destination {
                    caller: Some(reply),
                    ..Destination::new(self.proposal_origin())
                };
                self.submit(envelope, update, destination).await;
            }
            Control::Command(origin, text, reply) => self.command(origin, text, Some(reply)).await,
            Control::ResetSession(reason, reply) => {
                let _ = reply.send(self.reset_session(reason).await);
            }
            Control::Pause(reply) => {
                let result = if self.status.state == Terminated {
                    Err(ControlError::Blocked(Terminated))
                } else {
                    self.interrupt(Paused).await
                };
                let _ = reply.send(result);
            }
            Control::SetExecutionMode(mode, reply) => {
                let result = self.apply_execution_mode(mode).await;
                self.refresh_local_panel();
                let _ = reply.send(result);
            }
            Control::SetPacing(pacing, reply) => {
                self.config.pacing = pacing;
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::SetMotionTrail(enabled, reply) => {
                self.config.motion_trail = enabled;
                self.overlay.set_motion_trail(enabled);
                self.refresh_local_panel();
                let _ = reply.send(Ok(()));
            }
            Control::SetMuted(muted, reply) => {
                self.mute(muted).await;
                let _ = reply.send(Ok(()));
            }
            Control::ReloadMemory(reply) => {
                if self.status.state == Reviewing {
                    let _ = reply.send(Err(ControlError::Blocked(Reviewing)));
                } else if !self.config.memory.enabled {
                    let _ = reply.send(Ok(()));
                } else if self.memory_reload_task.is_some() {
                    let _ = reply.send(Err(ControlError::Blocked(self.status.state)));
                } else {
                    let profile = self.config.memory.profile.clone();
                    let handle = tokio::task::spawn_blocking(move || {
                        let root = crate::config::default_config_dir().ok_or_else(|| {
                            ControlError::InvalidRequest("Home directory unavailable".into())
                        })?;
                        crate::config::MemoryStore::new(root, &profile)
                            .map_err(|e| ControlError::InvalidRequest(e.to_string()))?
                            .load()
                            .map_err(|e| ControlError::InvalidRequest(e.to_string()))
                    });
                    self.memory_reload_task = Some((reply, handle));
                }
            }
        }
    }

    async fn overlay_event(
        &mut self,
        event: OverlayEvent,
        inputs: &mut BoxStream<'static, Result<InputEvent, DesktopError>>,
    ) {
        match event {
            // Local patch: with nothing visibly going on, Stop turns
            // listening off (the muted pill says how to come back).
            OverlayEvent::StopClicked if self.looks_idle() => {
                if !self.muted {
                    self.mute(true).await;
                }
            }
            OverlayEvent::MicClicked => {
                if self.muted {
                    self.mute(false).await;
                } else if self.looks_idle() {
                    self.mute(true).await;
                }
            }
            OverlayEvent::StopClicked => {
                // Local patch: Stop ends the task and keeps the app listening
                // (it ends a live-caption job too, but never stops listening).
                tracing::warn!("Stop cause: Stop clicked on the pill");
                self.interpreting = false;
                let next = if self.speech.is_some() { Listening } else { Ready };
                let microphone = self.speech.take();
                if self.interrupt(next).await.is_ok() {
                    self.speech = microphone;
                }
            }
            OverlayEvent::BeginEdit => {
                let _ = self.begin_edit().await;
            }
            OverlayEvent::CancelEdit => {
                if self.status.state == Editing {
                    let _ = self.interrupt(Paused).await;
                }
            }
            OverlayEvent::ResumeClicked => {
                if self.monitor == MonitorState::Failed {
                    *inputs = self.desktop.events();
                    self.monitor = MonitorState::AwaitingPhysicalInput;
                    return;
                }
                if matches!(self.status.state, Paused | Editing) {
                    let _ = self.resume_task().await;
                }
            }
            OverlayEvent::ConfirmClicked(click) => {
                if click.verified_origin
                    && self.overlay.supports_confirmation()
                    && self.intervention_available()
                    && self.pending.as_ref().is_none_or(|pending| {
                        pending.prompt.presentation_id == click.presentation_id
                    })
                {
                    self.activate_review(click.review_id, ReviewOrigin::PhysicalHud)
                        .await;
                }
            }
            OverlayEvent::CancelClicked(id) => {
                let _ = self.cancel_review(id).await;
            }
            // Only the pending ACP request may consume this event. It can never
            // activate a desktop review, even if both UI identifiers coincide.
            OverlayEvent::AgentPermissionDecided { .. } => {}
            OverlayEvent::SubmitCommand(text) => {
                // Only an explicit commit from the local editor can resume editing.
                if self.status.state == Editing {
                    match self.resume().await {
                        Ok(()) => self.command(CommandOrigin::LocalText, text, None).await,
                        Err(error) => self.report_error(error),
                    }
                }
            }
        }
    }

    async fn input(&mut self, event: InputEvent) {
        if event.source == InputSource::Synthetic {
            self.last_synthetic = Some(std::time::Instant::now());
            return;
        }
        self.last_physical = Some(Instant::now());
        // Local patch: the app switcher (Cmd+Tab) and similar system UI post
        // an unmarked mouse button event right after our own input. A click
        // that close to our action is not the user taking over.
        if matches!(event.kind, InputKind::Button { .. })
            && self
                .last_synthetic
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(700))
        {
            tracing::debug!("ignored a mouse button right after our own input");
            return;
        }
        // Local patch: any physical click, on the card or elsewhere, takes
        // the reply card away (the click still reaches the app under it).
        // Our own clicks never get here: synthetic input returned above.
        if matches!(event.kind, InputKind::Button { pressed: true, .. })
            && self.dismiss_reply()
            && self.status.state != Reviewing
        {
            let _ = self.present().await;
        }
        // Physical events can queue while a local speech interruption drains.
        let running = self.status.state == Running
            || (matches!(self.status.state, Ready | Listening)
                && self.authority.current_owner().is_some())
            || self.job.is_some() && self.pending.is_none()
            || (self.status.state == Listening
                && self.takeover_until.is_some_and(|until| event.at <= until));
        // Local diagnostic: name the kind of input, never the key itself.
        let what = match &event.kind {
            InputKind::Key { .. } => "key press".to_owned(),
            InputKind::Motion { dx, dy } => format!("pointer moved {:.0}px", dx.hypot(*dy)),
            InputKind::Button { .. } => "mouse button".to_owned(),
            InputKind::Scroll { .. } => "scroll".to_owned(),
        };
        // Local patch: tapping Option twice means the next thing said is for Dive,
        // with no wake word; while a task runs it stops the task instead.
        let double_option = matches!(&event.kind, InputKind::Key { key, pressed: true } if key == "Option")
            && {
                let now = std::time::Instant::now();
                let double = self
                    .last_option
                    .is_some_and(|at| now.duration_since(at) <= std::time::Duration::from_millis(450));
                self.last_option = if double { None } else { Some(now) };
                double
            };
        if matches!(&event.kind, InputKind::Key { key, pressed: true } if key == "Option") && !double_option {
            return;
        }
        if double_option {
            if matches!(self.status.state, Running | Reviewing) {
                tracing::warn!("Stop cause: Option pressed twice");
                let next = if self.speech.is_some() { Listening } else { Ready };
                let microphone = self.speech.take();
                if self.interrupt(next).await.is_ok() {
                    self.speech = microphone;
                }
            } else {
                if self.status.state == Paused {
                    let _ = self.resume_task().await;
                }
                // Local patch: it also brings a muted Dive back.
                if self.muted {
                    self.mute(false).await;
                }
                self.awake_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(120));
                tracing::warn!("Option twice: Dive is awake");
            }
            return;
        }
        // Local patch: Return resumes a paused task, as in Skydive.
        if self.status.state == Paused
            && matches!(&event.kind, InputKind::Key { key, pressed: true }
                if key.eq_ignore_ascii_case("return") || key.eq_ignore_ascii_case("enter"))
        {
            let _ = self.resume_task().await;
            return;
        }
        let takeover = match event.kind {
            InputKind::Key {
                ref key,
                pressed: true,
            } if key.eq_ignore_ascii_case("Escape") || key.eq_ignore_ascii_case("Esc") => {
                if self
                    .last_escape
                    .as_ref()
                    .and_then(|last| event.interval_since(last))
                    .is_some_and(|gap| gap <= DOUBLE_ESCAPE_WINDOW)
                {
                    // Local patch: Esc twice stops the task and keeps the app
                    // open and listening, as Skydive does. Quit from the
                    // terminal or the tray.
                    self.last_escape = None;
                    // Local patch: with no task to stop, Esc twice turns
                    // listening off, or back on when muted.
                    if self.muted || self.looks_idle() {
                        tracing::warn!(muted = !self.muted, "Listening toggled by double Escape");
                        self.mute(!self.muted).await;
                        return;
                    }
                    tracing::warn!("Task stopped by double Escape; still open");
                    self.interpreting = false;
                    let next = if self.speech.is_some() { Listening } else { Ready };
                    let microphone = self.speech.take();
                    if self.interrupt(next).await.is_ok() {
                        self.speech = microphone;
                    }
                    // The app stays open and ready for the next command.
                    self.authority.reactivate();
                    return;
                }
                self.last_escape = Some(event);
                // Local patch: one Esc pauses only a task that is acting;
                // pressing Esc in other apps must not touch an idle Dive,
                // nor a turn on overheard speech that has shown nothing.
                if matches!(self.status.state, Running | Reviewing) && !self.looks_idle() {
                    self.pause_why = Some(Some(session::Suspension::new("the user pressed Escape", false)));
                    let _ = self.interrupt(Paused).await;
                } else if let Some(suspended) = &mut self.suspended {
                    // Local patch: Esc while paused keeps it paused.
                    suspended.auto = false;
                }
                return;
            }
            InputKind::Key { key, pressed } if self.status.state == Reviewing => {
                match key.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" | "control_l" | "control_r" => {
                        self.review_ctrl = pressed && self.job.is_none();
                        return;
                    }
                    "enter" | "return" | "ctrl+enter"
                        if pressed
                            && (self.review_ctrl || key.eq_ignore_ascii_case("ctrl+enter")) =>
                    {
                        self.review_ctrl = false;
                        self.activate_review(
                            self.status.review_id.unwrap(),
                            ReviewOrigin::PhysicalShortcut,
                        )
                        .await;
                        return;
                    }
                    _ => pressed,
                }
            }
            InputKind::Key { pressed, .. } => pressed,
            // The user must be able to move the pointer to a trusted decision.
            InputKind::Motion { dx, dy } => {
                let now = std::time::Instant::now();
                let fresh = self
                    .travel
                    .1
                    .is_some_and(|since| now.duration_since(since) < std::time::Duration::from_millis(500));
                self.travel = if fresh {
                    (self.travel.0 + dx.hypot(dy), self.travel.1)
                } else {
                    (dx.hypot(dy), Some(now))
                };
                running
                    && self.travel.0 > self.config.deadband_px
                    && self.overlay.active_trusted().is_none()
            }
            InputKind::Button {
                pressed,
                on_overlay,
                ..
            } => pressed && !on_overlay,
            InputKind::Scroll { delta } => delta != 0,
        };
        // Local patch: while the model is only listening or thinking, the user's
        // own typing and pointer are not a takeover. They become one as soon
        // as the agent has acted in this turn or has an action in flight.
        let engaged = self.command_acted
            || self.pending.is_some()
            || self.status.state == Reviewing;
        if takeover && !engaged {
            return;
        }
        if takeover && (running || self.status.state == Reviewing) {
            tracing::warn!(state = ?self.status.state, "Pause cause: physical input ({what})");
            self.pause_why = Some(Some(session::Suspension::new(
                "the user took over the mouse or keyboard",
                true,
            )));
            let _ = self.interrupt(Paused).await;
        }
    }

    pub(super) fn refresh_local_panel(&self) {
        if !self.runtime.handle_panel_locally {
            return;
        }
        let settings = crate::daemon::RuntimeSettings {
            revision: 0,
            mode: self.config.execution_mode,
            pacing: self.config.pacing,
            motion_trail: self.config.motion_trail,
            skin: self.local_skin.clone(),
            locale: self.local_locale,
            hud_anchor: self.local_anchor,
            hud_style: self.local_style,
            muted: self.muted,
        };
        let panel = crate::overlay::panel::QuickPanel {
            session_state: Some(self.status.state),
            settings,
            ..Default::default()
        };
        if let Some(tray) = &self.runtime.tray {
            let _ = tray.update(panel.clone());
        }
        self.overlay.set_quick_panel(panel);
    }

    async fn handle_panel_action(&mut self, action: crate::overlay::panel::PanelAction) {
        use crate::overlay::panel::PanelAction::*;
        match action {
            TogglePanel => {
                self.overlay.toggle_quick_panel();
                return;
            }
            Pause => {
                if self.status.state != Terminated {
                    let _ = self.interrupt(Paused).await;
                }
            }
            Resume => {
                let _ = self.resume_task().await;
            }
            Stop | Quit => {
                let _ = self.interrupt(Terminated).await;
            }
            ToggleMute => {
                self.mute(!self.muted).await;
            }
            SetMode(mode) => {
                let _ = self.apply_execution_mode(mode).await;
            }
            SetPacing(pacing) => {
                self.config.pacing = pacing;
            }
            SetLocale(locale) => {
                self.local_locale = locale;
                self.overlay.set_locale(locale);
                crate::i18n::set_ui_locale(locale);
            }
            SetHudAnchor(anchor) => {
                self.local_anchor = anchor;
                self.overlay.set_hud_anchor(anchor);
            }
            SetHudStyle(style) => {
                self.local_style = style;
                self.overlay.set_hud_style(style);
            }
            SelectSkin(skin) => {
                self.local_skin = skin.clone();
                self.overlay.set_skin(skin);
            }
            ResetSession => {
                let _ = self.reset_session(SessionResetReason::UserRequested).await;
            }
            ShowAgentPermission | ReplayHistory { .. } | OpenConsole => return,
        }
        self.refresh_local_panel();
    }

    pub(super) fn present(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.overlay.present_hud(self.scene(), self.hud_context())
    }

    fn hud_context(&self) -> HudContext {
        HudContext {
            generation_id: self.status.generation_id,
            command: self.hud_command.clone(),
            ..Default::default()
        }
    }

    /// Local patch: remove the reply card's label, if one is shown. The card
    /// lives until a physical click, a new request, a new reply or mute.
    pub(super) fn dismiss_reply(&mut self) -> bool {
        let before = self.shapes.len();
        self.shapes.retain(|shape| {
            !matches!(shape, crate::overlay::OverlayShape::Label { at, .. }
                if at.y <= 0.2 && (0.25..=0.75).contains(&at.x))
        });
        let removed = self.shapes.len() != before;
        if removed {
            self.status.scene_revision += 1;
        }
        removed
    }

    /// Local patch: nothing the user can see is going on: idle, or a turn
    /// on speech that may not have been for Dive and has not acted yet.
    pub(super) fn looks_idle(&self) -> bool {
        matches!(self.status.state, Ready | Listening)
            || (self.status.state == Running && (self.filler_turn || self.quiet_check))
    }

    /// Local patch: "Listening" only when it is true: a microphone stream
    /// delivered audio in the last few seconds (or has just opened) and the
    /// speech engine is not failing. One failed or slow transcription that
    /// the next utterance recovers from is not worth alarming anyone: the
    /// fault shows after two failures in a row, or when nothing has been
    /// transcribed for 15 s since a failure while audio still flows.
    fn listening_look(&self) -> PillState {
        const FRESH: std::time::Duration = std::time::Duration::from_secs(3);
        const FAILING: std::time::Duration = std::time::Duration::from_secs(15);
        let now = std::time::Instant::now();
        let fresh = |at: std::time::Instant| now.saturating_duration_since(at) <= FRESH;
        let audio = self.mic_level_at.lock().unwrap().is_some_and(fresh)
            || self.mic_opened_at.is_some_and(fresh);
        let (failures, since) = self.speech_failures;
        let failing = failures >= 2
            || (audio && since.is_some_and(|at| now.saturating_duration_since(at) > FAILING));
        if failing {
            PillState::CantHear(crate::overlay::HearingFault::SpeechEngine)
        } else if !audio {
            PillState::CantHear(crate::overlay::HearingFault::Microphone)
        } else if self.hearing {
            PillState::Hearing
        } else {
            PillState::Listening
        }
    }

    /// Local patch: draw the listening look again only when it changed.
    pub(super) async fn refresh_look(&mut self) {
        let listening = self.status.state == Listening
            || (self.status.state == Running && (self.filler_turn || self.quiet_check));
        if !listening {
            return;
        }
        let look = self.pill_state();
        if self.shown_pill.lock().unwrap().as_ref() != Some(&look) {
            if let Err(error) = self.present().await {
                self.report_error(error);
            }
        }
    }

    fn pill_state(&self) -> PillState {
        match self.status.state {
            Ready | Listening if self.muted => PillState::Muted,
            Ready => PillState::Ready,
            Listening => self.listening_look(),
            // Local patch: a turn on unsure speech keeps the idle look until
            // the model acts; then it shows as running.
            Running if self.filler_turn || self.quiet_check => match self.speech {
                Some(_) => self.listening_look(),
                None => PillState::Ready,
            },
            Running => PillState::Running,
            Paused => PillState::Paused,
            Editing => PillState::Editing,
            Reviewing => PillState::Reviewing(self.pending.as_ref().unwrap().prompt.clone()),
            Terminated => PillState::Terminated,
        }
    }

    fn scene(&self) -> Scene {
        let pill = self.pill_state();
        *self.shown_pill.lock().unwrap() = Some(pill.clone());
        // The reference rectangle is only used by canvas shapes after a capture.
        let bounds = self.last.as_ref().map(|o| o.bounds).unwrap_or(Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        });
        Scene {
            revision: self.status.scene_revision,
            bounds,
            shapes: self.shapes.clone(),
            pill,
        }
    }

    async fn complete(&mut self, completion: Completion) {
        match completion {
            Completion::Prompt(origin, reply, result) => {
                if !self.permits(&origin) {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(ModelError::Cancelled.into()));
                    }
                    return;
                }
                if let Ok(BrainInput::Text(text)) = &result {
                    // Local patch: the new-task note is not part of the words.
                    let text = text
                        .strip_prefix(crate::models::NEW_TASK_MARK)
                        .map_or(text.as_str(), str::trim_start);
                    let caps = self.desktop.capabilities();
                    let active = self.last.as_ref().and_then(|o| o.active_window.as_ref());
                    if caps.capture
                        && caps.input_injection
                        && let Some(update) = instant::parse_browser(text, active)
                    {
                        self.submit_instant(update, reply).await;
                        return;
                    }
                }
                if let Err(error) = &result {
                    self.pause_with_error(error).await;
                }
                let result = if result.is_ok() && self.spending_limit_reached() {
                    let error = ControlError::InvalidRequest("Session spending limit reached".into());
                    self.pause_with_error(&error).await;
                    Err(error)
                } else {
                    result.map(|input| self.start_turn(input))
                };
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
            Completion::Admitted(reply, update, result) => match result {
                Ok(AdmissionDecision::Allow) => self.execute(update, reply, None),
                Ok(AdmissionDecision::Plan(action)) => {
                    let work = self.work_for(&reply);
                    let frame = work.last.as_ref().expect("plan needs a source frame");
                    let mut step = Step::new(&update, false).expect("admitted desktop action");
                    let mut preview = action.preview();
                    if let Some(preview) = &preview {
                        let (from, to) = match preview.geometry {
                            crate::overlay::PreviewGeometry::Target(target) => (None, target.point),
                            crate::overlay::PreviewGeometry::Drag { from, to } => (Some(from), to),
                        };
                        match session::Location::new(frame, from, to) {
                            Ok(location) => step.location = Some(location),
                            Err(error) => {
                                self.finish_step(reply, None, Err(error.into()));
                                return;
                            }
                        }
                    }
                    self.dry_run_steps.push(step);
                    let previews = if let Some(run) = &mut self.block {
                        run.preview(preview.take(), &frame.monitors);
                        if let Some(next) = run.next() {
                            let observation = run.observation_id();
                            self.admit(next, reply, observation);
                            return;
                        }
                        run.take_previews()
                    } else {
                        if let Some(step) = &mut preview {
                            step.step_index = std::num::NonZeroUsize::new(1);
                        }
                        preview.clone().into_iter().collect()
                    };
                    let mut scene = self.scene();
                    scene.bounds = frame.bounds;
                    let context = self.hud_context();
                    self.active_command = reply.active_tool();
                    self.job = Some(Box::pin(async move {
                        let result = work
                            .wait(work.overlay.present_dry_run(scene, context, previews))
                            .await
                            .map(|()| ResultMsg::Planned { observation_id: action.observation_id, preview });
                        (work, Completion::Submitted(reply, None, None, result))
                    }));
                }
                Ok(AdmissionDecision::Review { review_id, deadline }) => {
                    if !self.overlay.supports_confirmation() {
                        self.finish_step(
                            reply,
                            None,
                            Ok(ResultMsg::Failed(
                                crate::ui_copy::ERR_REVIEW_UNAVAILABLE.into(),
                            )),
                        );
                        return;
                    }
                    self.propose(update, reply, review_id, deadline);
                }
                Ok(AdmissionDecision::Block(reason)) => {
                    self.finish_step(reply, None, Ok(ResultMsg::Failed(reason)));
                }
                Ok(AdmissionDecision::RepeatBlocked) => {
                    let reason = self.repeat_reason;
                    self.finish_step(reply, None, Ok(self.nack(reason)))
                }
                // Local patch: a failed capture while judging the action is
                // reported and pauses, like the other capture failures.
                Err(error @ ControlError::Desktop(_)) => {
                    self.pause_with_error(&error).await;
                    self.finish_step(reply, None, Err(error));
                }
                Err(error) => self.finish_step(reply, None, Err(error)),
            },
            Completion::Proposed(reply, result) => {
                let result = result.map(|pin| {
                    self.pending.as_mut().expect("active proposal").pin = Some(pin);
                });
                if let Err(error) = &result {
                    self.pause_with_error(error).await;
                }
                // A tool has one response, delivered after review. Retain only
                // the counts until then. A local submitter gets the pause now.
                if result.is_ok() && reply.caller.is_none() && let Some(run) = &mut self.block {
                    run.discard_tail();
                    return;
                }
                self.finish_step(
                    reply, None,
                    result.map(|()| self.nack("Awaiting confirmation on the desktop")),
                );
            }
            Completion::Rechecked(approval, result) => {
                if let Err(error) = &result {
                    self.report_error(error);
                }
                self.rechecked(approval, result).await;
            }
            Completion::Submitted(reply, approval, progress, result) => {
                let halt = if progress.is_some_and(|progress| self.progress.record(progress)) {
                    Some(gate::INEFFECTIVE_REASON)
                } else if self.verify_budget.exhausted(&result) {
                    Some("Paused after 60 unverified steps in a row")
                } else if matches!(result, Err(ControlError::Desktop(DesktopError::Cancelled))) {
                    Some("Desktop action cancelled")
                } else {
                    None
                };
                if let Some(reason) = halt {
                    self.finalize_active_step(&result);
                    if matches!(result, Ok(ResultMsg::AppliedUnverified { .. } | ResultMsg::Verified(Evidence { verdict: Verdict::Uncertain { .. }, .. }))) {
                        self.record_outcome(CommandOutcome::AppliedUnverified);
                    }
                    self.pause_with_error(reason).await;
                } else if result.is_err() && let Err(error) = self.desktop.release_all_inputs().await {
                    self.pause_with_error(error).await;
                }
                let result = match result {
                    Err(ControlError::Desktop(DesktopError::StaleObservation(_))) => {
                        Ok(self.nack("Stale observation"))
                    }
                    // Local patch: inputs are released above; the model hears
                    // that the step ran out of time and carries on.
                    result => work::timed_out_for_model(result, reply.tool.is_some()),
                };
                self.finish_step(reply, approval, result);
            }
            Completion::Observed(reply, result) => {
                let _ = reply.send(result);
            }
            Completion::Fed(reply, fed) => {
                let Some(mut run) = self.block.take() else {
                    self.respond(reply, Ok(self.nack("The action block ended")));
                    return;
                };
                let fed = fed.unwrap_or_else(|error| {
                    super::feed::Fed::Closed(super::feed::Close::Cut(error.to_string()))
                });
                let flow = run.fed(fed, self.status.state);
                self.continue_block(run, flow, reply);
            }
            Completion::Annotated(reply, result, receipt) => {
                let result = result.map(|shapes| {
                    self.shapes = shapes;
                    self.status.scene_revision += 1;
                    receipt.unwrap_or_else(|| self.ack())
                });
                self.finish_step(reply, None, result);
            }
        }
    }

    fn context(&self, cancellation_token: CancellationToken) -> Ctx {
        Ctx {
            budget: self.budget.clone(),
            memory: self.config.memory.clone(),
            execution_mode: self.config.execution_mode,
            command_origin: None,
            session_id: self.status.session_id.clone(),
            generation_id: self.status.generation_id,
            deadline: Instant::now() + self.config.model_timeout,
            cancellation_token,
        }
    }

    fn client_id(&self) -> Option<u64> {
        self.client_observation
            .as_ref()
            .map(|frame| frame.observation_id)
    }

    fn local_observation_id(&self) -> Option<u64> {
        self.client_id().or(self.status.observation_id)
    }

    fn client_work(&self) -> Work {
        Work {
            client_frame: true,
            last: self.client_observation.clone(),
            ..self.work()
        }
    }

    fn work_for(&self, reply: &Destination) -> Work {
        if reply.caller.is_some() && self.client_observation.is_some() {
            Work {
                capture_request: self.target_capture(reply),
                ..self.client_work()
            }
        } else {
            self.work()
        }
    }

    fn work(&self) -> Work {
        Work {
            ctx: self.context(self.token.child_token()),
            pacing: self.config.pacing,
            verify: self.models.verify.clone(),
            motor: self.models.motor.clone(),
            decider: self.models.decider.clone(),
            decider_calls_saved: 0,
            continuous: self.models.capabilities.continuous_motor,
            marker: None,
            location: None,
            desktop: self.desktop.clone(),
            overlay: self.overlay.clone(),
            capture_request: self.capture_request.clone(),
            client_frame: false,
            last: self.last.clone(),
            settle: None,
            settled: None,
            effect: None,
            // Local patch: realtime brains watch video and get no lists.
            elements: !self.models.capabilities.brain_video && super::element::enabled(),
            stream: self.capture_stream.clone(),
        }
    }

    fn ack(&self) -> ResultMsg {
        let now = Instant::now();
        work::executed(
            Receipt {
                observation_id: self.status.observation_id.unwrap_or_default(),
                started_at: now,
                completed_at: now,
            },
            None,
        )
    }

    fn nack(&self, reason: &str) -> ResultMsg {
        ResultMsg::Nack {
            reason: reason.into(),
            current_generation: self.status.generation_id,
            current_revision: self.status.scene_revision,
        }
    }

    fn reject(
        &self,
        envelope: &Envelope,
        update: &Update,
        from_brain: bool,
    ) -> Option<Result<ResultMsg, ControlError>> {
        let status = &self.status;
        if envelope.session_id != status.session_id
            || envelope.generation_id != status.generation_id
        {
            return Some(Ok(self.nack("Stale session or generation")));
        }
        if envelope.scene_revision != status.scene_revision
            || matches!(update, Update::SceneDelta { base_revision, .. } if *base_revision != status.scene_revision)
        {
            return Some(Ok(self.nack("Stale scene revision")));
        }
        // Confirmation captures a fresh frame; multi-step blocks can also advance
        // observations after step one. Cancellation still matches the command's
        // starting frame for the active tool.
        let cancels_reviewed = matches!(update, Update::Cancelled(_))
            && self
                .active_command
                .as_ref()
                .is_some_and(|tool| tool.command_id == envelope.command_id)
            && (envelope.observation_id == self.review_observation
                || self
                    .block
                    .as_ref()
                    .is_some_and(|block| block.observation_id() == envelope.observation_id));
        let expected = if from_brain && let Some(dialogue) = &self.dialogue {
            self.last.as_ref().and_then(|frame| {
                dialogue
                    .frames
                    .visible_id(frame.observation_id, status.scene_revision)
            })
        } else {
            self.local_observation_id()
        };
        // Local patch: with a live video feed a newer frame is usually
        // captured but not yet sent; the frame the model last saw still counts.
        let last_seen = if from_brain && let Some(dialogue) = &self.dialogue {
            dialogue.frames.last_sent_id(status.scene_revision)
        } else {
            None
        };
        let stale = match envelope.observation_id {
            Some(id) => Some(id) != expected && Some(id) != last_seen && !cancels_reviewed,
            None => from_brain && admission::uses_frame_coordinates(update),
        };
        if stale {
            return Some(Ok(self.nack("Stale observation")));
        }
        if blocked(status.state) && !matches!(update, Update::Ready(Action::Stop)) {
            return Some(Err(ControlError::Blocked(status.state)));
        }
        None
    }

    fn input_error(&self, update: &Update) -> Option<ControlError> {
        if self
            .config
            .execution_mode
            .is_stricter_than(ExecutionMode::StepConfirm)
        {
            return None;
        }
        if !gate::acts_on_desktop(update) {
            return None;
        }
        let caps = self.desktop.capabilities();
        if !caps.input_injection {
            return Some(
                DesktopError::Unavailable(
                    "Input control is not available on this desktop. It can be observed only"
                        .into(),
                )
                .into(),
            );
        }
        self.require_monitor().err()
    }

    async fn submit(&mut self, envelope: Envelope, update: Update, reply: Destination) {
        if reply.tool.is_some() {
            // Local patch: a new tool call starts with no effect recorded.
            self.step_effect = None;
        }
        let from_brain = reply.caller.is_none() && !self.instant_turn && self.dialogue.is_some();
        if let Some(rejected) = self.reject(&envelope, &update, from_brain) {
            self.respond(reply, rejected);
            return;
        }
        if let Err(error) = ControlValidation::update(&update) {
            let result = match error {
                ControlError::InvalidRequest(reason) if reply.tool.is_some() => {
                    Ok(ResultMsg::Failed(reason))
                }
                other => Err(other),
            };
            self.respond(reply, result);
            return;
        }
        if matches!(update, Update::Block(_))
            && (!self.config.action_block_enabled
                || self.config.execution_mode == ExecutionMode::Guide)
        {
            self.respond(
                reply,
                Ok(ResultMsg::Failed("Action blocks are disabled".into())),
            );
            return;
        }
        if !self.desktop.capabilities().capture
            && !matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_))
        {
            self.respond(
                reply,
                Err(DesktopError::Unavailable("No display connected".into()).into()),
            );
            return;
        }
        // A capture-only desktop can be watched but not driven. This runs before
        // anything is proposed for review or handed to a motor or the launcher,
        // so no route to the desktop is left open, semantic actions included.
        if let Some(error) = self.input_error(&update) {
            self.respond(reply, Err(error));
            return;
        }
        if reply.caller.is_some()
            && reply.grant.is_none()
            && gate::acts_on_desktop(&update)
            && let Some(holder) = self.authority.current_owner()
        {
            self.respond(reply, Err(ControlError::Busy(holder)));
            return;
        }
        self.status.next_seq += 1;
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            let state = if matches!(update, Update::Cancelled(_)) {
                Paused
            } else {
                Terminated
            };
            let result = self.interrupt(state).await.map(|_| self.ack());
            self.respond(reply, result);
            return;
        }
        if reply.caller.is_some() && !matches!(update, Update::Begin(_) | Update::Delta(_)) {
            self.begin_turn();
        }
        if !gate::acts_on_desktop(&update) {
            self.execute(update, reply, None);
            return;
        }
        // Local patch: the screenshot the call refers to; element numbers are
        // read in the list that went with it.
        let mut observation = envelope.observation_id;
        let update = if let Update::Block(block) = update {
            let block_obs = envelope
                .observation_id
                .or_else(|| self.local_observation_id());
            observation = block_obs;
            // Local patch: a block the model is still writing comes with a
            // feed for its remaining steps.
            let feed = (reply.tool.is_some() && reply.caller.is_none())
                .then(|| super::feed::take(&envelope.session_id, &envelope.command_id))
                .flatten();
            let (run, first) = block::BlockRun::start(block, block_obs, feed);
            self.block = Some(run);
            first
        } else {
            update
        };
        self.admit(update, reply, observation);
    }

    fn finish_step(
        &mut self,
        reply: Destination,
        approval: Option<ReviewApproval>,
        mut result: Result<ResultMsg, ControlError>,
    ) {
        self.finalize_active_step(&result);
        if self.block.is_none() {
            self.flush_dry_run_steps(&result);
        }
        if let Some(mut run) = self.block.take() {
            if matches!(
                result,
                Ok(ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Verified(Evidence {
                        verdict: Verdict::Uncertain { .. },
                        ..
                    }))
            ) {
                self.record_outcome(CommandOutcome::AppliedUnverified);
            }
            match run.advance(result, self.status.state) {
                std::ops::ControlFlow::Continue(next) => {
                    self.continue_block(run, std::ops::ControlFlow::Continue(next), reply);
                    return;
                }
                std::ops::ControlFlow::Break(message) => {
                    result = Ok(message);
                    self.flush_dry_run_steps(&result);
                }
            }
        }
        if let Some(approval) = approval {
            self.finish_review(approval, Some(reply), result);
        } else {
            self.respond(reply, result);
        }
    }

    /// Local patch: the capture stream runs while an action is in flight in
    /// a running task, and while the user speaks with no model request out;
    /// otherwise it pauses (no captures at all).
    fn pace_capture_stream(&self) {
        let Some(stream) = &self.capture_stream else {
            return;
        };
        let acting = self.status.state == Running
            && self.job.is_some()
            && self.active_command.is_some();
        let speaking = self.hearing
            && matches!(self.status.state, Ready | Listening)
            && self.dialogue.as_ref().is_none_or(|brain| brain.dormant);
        stream.set_active(acting || speaking);
    }

    /// Local patch: run a block's next step, or (streamed dispatch) wait for
    /// the model to finish writing it, or report the block's outcome.
    fn continue_block(
        &mut self,
        run: block::BlockRun,
        flow: std::ops::ControlFlow<ResultMsg, Option<Update>>,
        reply: Destination,
    ) {
        match flow {
            std::ops::ControlFlow::Continue(Some(next)) => {
                let observation = run.observation_id();
                self.block = Some(run);
                self.admit(next, reply, observation);
            }
            std::ops::ControlFlow::Continue(None) => {
                let feed = run.feed().expect("only a streamed block waits");
                self.block = Some(run);
                let work = self.work_for(&reply);
                self.job = Some(Box::pin(async move {
                    let fed = work
                        .wait(async { Ok::<_, ControlError>(feed.next().await) })
                        .await;
                    (work, Completion::Fed(reply, fed))
                }));
            }
            std::ops::ControlFlow::Break(message) => {
                let result = Ok(message);
                self.flush_dry_run_steps(&result);
                self.respond(reply, result);
            }
        }
    }

    /// Local patch: fold one finished step's effect into the tool call's
    /// effect, and let the repeat guard know whether the screen changed.
    fn note_step_effect(&mut self, effect: settle::StepEffect) {
        self.acted_since_check = true;
        // Local patch: only a script's own exit status confirms a step. A
        // screen change after a click or a launch does not show that the
        // right thing happened (a launch "succeeded" while the file the user
        // asked for was never opened), so those keep the end-of-task check.
        self.step_sure = !effect.judged;
        let note = if effect.judged {
            self.repeats.record(effect.changed)
        } else {
            None
        };
        let total = self.step_effect.get_or_insert_with(ActionEffect::default);
        total.screen_changed = Some(total.screen_changed == Some(true) || effect.changed);
        total.still_changing = effect.still_changing;
        if effect.front_app.is_some() {
            total.front_app = effect.front_app;
        }
        if let Some(note) = note {
            self.add_effect_note(note);
        }
    }

    /// Local patch: notes inside an action block name their step.
    fn add_effect_note(&mut self, note: &str) {
        let note = match &self.block {
            Some(run) => format!("Step {}: {note}", run.current_step()),
            None => note.to_owned(),
        };
        self.step_effect
            .get_or_insert_with(ActionEffect::default)
            .note = Some(note);
    }

    /// `observation`: the screenshot the call (or its action block) refers to.
    fn admit(&mut self, mut update: Update, reply: Destination, observation: Option<u64>) {
        if !self.permits(&reply.origin) {
            self.finish_step(reply, None, Ok(self.nack("Execution authority expired")));
            return;
        }
        ControlValidation::normalize(&mut update);
        // Local patch: an element number means the element in the list that
        // went with the screenshot the call refers to (was: the newest list,
        // which may have been rebuilt since the model chose the number). A
        // newer list showing something else under that number refuses the
        // step. The gate below judges the element's own label.
        let lists = self.dialogue.as_ref().map(|d| &d.elements);
        let newer: Vec<_> = lists
            .and_then(|lists| lists.held().cloned())
            .into_iter()
            .chain(
                self.last
                    .as_ref()
                    .and_then(|frame| crate::desktop::elements::for_frame(&frame.frame)),
            )
            .collect();
        if let Err(reason) = element::bind(&mut update, lists, observation, &newer) {
            self.finish_step(reply, None, Ok(ResultMsg::Failed(reason)));
            return;
        }
        self.active_command = reply.active_tool();
        // Local patch: exact repeats that changed nothing are refused early;
        // a repeat of an action that already worked is allowed but noted.
        let repeat = if reply.tool.is_some() && gate::acts_on_desktop(&update) {
            self.repeats.check(&update)
        } else {
            gate::Repeat::Allow
        };
        let repeated = match repeat {
            gate::Repeat::Block(reason) => {
                self.repeat_reason = reason;
                true
            }
            gate::Repeat::AlreadyDone(note) => {
                self.add_effect_note(note);
                false
            }
            gate::Repeat::Allow => false,
        };
        let admission = admission::SafetyAdmission {
            review_id: self.status.next_seq - 1,
            timeout: self.config.review_timeout,
            repeated,
            visual_context: self.last.is_none()
                || self.dialogue.is_some()
                || self.client_observation.is_some(),
            typed: self.typed_in_task,
            overheard: (self.overheard_turn || self.media_turn) && reply.tool.is_some(),
            auth_dialog: reply.tool.is_some() && admission::auth_dialog(self.last.as_ref()),
            media_turn: self.media_turn && reply.tool.is_some(),
            ai_prompt_trusted: !self.overheard_turn && !self.media_turn,
            task_since: self
                .objective
                .as_ref()
                .and_then(|(at, _)| std::time::SystemTime::now().checked_sub(at.elapsed())),
        };
        if gate::types_text(&update) {
            self.typed_in_task = true;
        }
        let mut work = self.work_for(&reply);
        self.job = Some(Box::pin(async move {
            let result = admission.decide(&update, &mut work).await;
            (work, Completion::Admitted(reply, update, result))
        }));
    }

    fn execute(
        &mut self,
        update: Update,
        reply: Destination,
        review: Option<(ReviewApproval, ResolvedAction)>,
    ) {
        let (approval, pin) = review.unzip();
        if !self.permits(&reply.origin) {
            self.finish_step(
                reply,
                approval,
                Ok(self.nack("Execution authority expired")),
            );
            return;
        }
        if let Some(error) = self.input_error(&update) {
            self.finish_step(reply, approval, Err(error));
            return;
        }
        let entering = self.status.state != Running;
        self.status.state = Running;
        if let Some(changes) = canvas::changes(&update) {
            self.annotate(reply, changes, None);
            return;
        }
        if !matches!(update, Update::Begin(_) | Update::Delta(_)) {
            self.active_step = Step::new(&update, approval.is_some());
        }
        let mut work = self.work_for(&reply);
        let instant = self.instant_turn;
        // The next review capture can also measure a local key/text action.
        // Always refresh immediately when this input could trigger the halt.
        let defer = approval.is_some()
            && reply.tool.is_none()
            && matches!(update, Update::Ready(Action::Key { .. } | Action::Text(_)))
            && self.progress.can_defer();
        let presentation = (entering || instant).then(|| (self.scene(), self.hud_context()));
        let cues = self.feedback();
        let fragment = matches!(update, Update::Begin(_) | Update::Delta(_));
        let ack = self.ack();
        let settle_limit = self.config.settle_limit;
        // Local patch: the frame that goes back to the model gets an element
        // list; inside a block only the last step's frame (or a refusal's)
        // goes back.
        let label = reply.tool.is_some() && !instant && !fragment;
        let last_step = self.block.as_ref().is_none_or(block::BlockRun::on_last_step);
        // Local patch: a step the model is waiting on always reports back to
        // it. The step's own deadline (plus a grace for a part that ignores
        // it) ends it with a result the model sees, and the silent-model
        // deadline waits for that result instead of pausing the task first.
        // A launch that never returned left a task with no result for 60 s,
        // and speech passed to the model meanwhile kept pushing that
        // deadline back.
        let step_deadline = work.ctx.deadline;
        if reply.tool.is_some()
            && let Some(brain) = self.dialogue.as_mut()
            && let Some(silent) = brain.deadline
        {
            brain.deadline = Some(silent.max(step_deadline + 2 * work::STEP_REPORT_GRACE));
        }
        self.active_command = reply.active_tool();
        self.job = Some(Box::pin(async move {
            let mut progress = None;
            let result = async {
                if let Some((scene, context)) = presentation {
                    work.wait(work.overlay.present_hud(scene, context)).await?;
                }
                if fragment {
                    return Ok(ack);
                }
                let raw_desktop = work.desktop.clone();
                ActionFeedback::attach(&mut work, cues.clone());
                let acts = gate::acts_on_desktop(&update);
                let is_move = matches!(update, Update::Ready(Action::Move { .. }));
                let waits = matches!(update, Update::Ready(Action::Wait(_)));
                let before = if acts {
                    Some(work.before().await?)
                } else {
                    None
                };
                // Local patch: plan how the post-action frame is taken, so the
                // result shows the action's effect rather than the moment it
                // was sent.
                let judged = settle::judged_by_screen(&update);
                let forward = settle::brings_app_forward(&update);
                // Local patch: an app launch is confirmed when that app is in
                // front afterwards, like a script by its exit status.
                let launched = match &update {
                    Update::SemanticAction { intent, target, .. }
                        if intent.eq_ignore_ascii_case("launch_app") =>
                    {
                        Some(target.clone())
                    }
                    _ => None,
                };
                if let Some(before) = before.as_ref().filter(|_| !instant && !defer) {
                    let expect = settle::expect(&update);
                    let fresh = !settle_limit.is_zero()
                        && expect == settle::Expect::Visible
                        && settle::wants_fresh_reference(&update)
                        && before.captured_at.elapsed() >= settle::STALE_REFERENCE;
                    // Local patch: a capture-stream frame serves when fresh.
                    let streamed = fresh
                        .then(|| work.stream.as_ref()?.fresh(&work.capture_request, super::stream::FRESH))
                        .flatten();
                    let reference = match (fresh, streamed) {
                        (true, Some(frame)) => frame,
                        (true, None) => work
                            .capture_raw(work.capture_request.clone(), None)
                            .await
                            .unwrap_or_else(|_| before.clone()),
                        (false, _) => before.clone(),
                    };
                    work.settle = Some(settle::Plan {
                        expect,
                        limit: settle_limit,
                        reference,
                    });
                }
                let result = work.execute(update, instant, pin.as_ref()).await?;
                if instant {
                    work.last = None;
                    work.settle = None;
                    return Ok(result);
                }
                if waits
                    && reply.tool.is_some()
                    && let ResultMsg::Executed { receipt, .. } = result
                    && let Err(failure) = work.after(receipt).await
                {
                    return Ok(failure);
                }
                if let Some(before) = before {
                    if defer && matches!(result, ResultMsg::Executed { .. }) {
                        progress = Some(gate::ActionProgress::AwaitingCapture(Box::new(before)));
                        work.last = None;
                        return Ok(result);
                    }
                    if reply.tool.is_none() {
                        work.desktop = raw_desktop;
                    }
                    // Local patch: a script reports back without a new frame;
                    // the model still needs to see what it did on screen.
                    if !judged
                        && work.settle.is_some()
                        && work
                            .last
                            .as_ref()
                            .is_none_or(|last| last.observation_id == before.observation_id)
                        && work.settle().await.is_err()
                    {
                        work.last = None;
                    }
                    let already_refreshed = reply.tool.is_none()
                        && work.continuous
                        && work
                            .last
                            .as_ref()
                            .is_some_and(|after| after.observation_id != before.observation_id);
                    // Verified actions already captured their post-action observation.
                    if !already_refreshed
                        && let ResultMsg::Executed { receipt, .. } = result
                        && let Err(failure) = work.after(receipt).await
                    {
                        return Ok(failure);
                    }
                    let settled = work.settled.take();
                    if let Some(after) = &work.last
                        && before.observation_id != after.observation_id
                    {
                        // Local patch: reuse the settling comparison when there
                        // was one (against the fresh pre-action frame).
                        let made_progress = match settled {
                            Some(settled) if !is_move => settled.changed,
                            _ => gate::progressed_for(is_move, &before, after),
                        };
                        if matches!(result, ResultMsg::Executed { .. } | ResultMsg::Verified(_)) {
                            progress = Some(gate::ActionProgress::Compared(made_progress));
                        }
                        if reply.tool.is_some() {
                            let app = |frame: &Observation| {
                                frame.active_window.as_ref().and_then(|w| w.app.clone())
                            };
                            let front = app(after);
                            let launch_confirmed = launched.as_deref().is_some_and(|asked| {
                                front.as_deref().is_some_and(|front| super::same_app(front, asked))
                            });
                            work.effect = Some(settle::StepEffect {
                                changed: made_progress,
                                still_changing: settled.is_some_and(|s| s.still_changing),
                                front_app: (forward || front != app(&before))
                                    .then_some(front)
                                    .flatten(),
                                judged: judged && !launch_confirmed,
                            });
                        }
                    }
                }
                Ok(result)
            };
            let result = work::bounded_step(result, step_deadline + work::STEP_REPORT_GRACE).await;
            if label
                && (last_step
                    || !matches!(result, Ok(ResultMsg::Executed { .. } | ResultMsg::Verified(_))))
            {
                work.label_frame().await;
            }
            if !fragment {
                cues.send(HudCueKind::ActionFinished);
            }
            (
                work,
                Completion::Submitted(reply, approval, progress, result),
            )
        }));
    }

    fn annotate(
        &mut self,
        reply: Destination,
        changes: Vec<OverlayShape>,
        receipt: Option<ResultMsg>,
    ) {
        let mut scene = self.scene();
        let context = self.hud_context();
        scene.revision += 1;
        if changes.is_empty() {
            scene.shapes.clear();
        }
        scene.shapes.extend(changes);
        let mut work = self.work_for(&reply);
        self.active_command = reply.active_tool();
        self.job = Some(Box::pin(async move {
            let result = async {
                if !scene.shapes.is_empty() {
                    scene.bounds = work.before().await?.bounds;
                }
                work.wait(work.overlay.present_hud(scene.clone(), context))
                    .await?;
                Ok(scene.shapes)
            }
            .await;
            (work, Completion::Annotated(reply, result, receipt))
        }));
    }
}
