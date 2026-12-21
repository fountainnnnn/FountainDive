//! The control owner serializes model, HUD and MCP requests for one session.

use std::{sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{
    sync::{broadcast, mpsc, oneshot},
    time::Instant,
};

pub mod block;
// Local patch: Automation permission checked before scripting another app.
mod automation;
mod canvas;
pub mod claim;
mod element;
pub mod feed;
mod gate;
mod instant;
mod motion;
mod native;
mod owner;
// Local patch: shell commands that would replace existing files.
mod overwrite;
mod settle;
pub mod stream;
pub mod validation;
mod work;

pub use block::{ActionBlock, ActionBlockStep, BlockOutcome};
pub use claim::{ClaimError, DesktopClaim};
pub use owner::{
    admission::AdmissionDecision,
    authority::{Authority, ExecutionEpoch, GrantId, GrantLease, GrantOwner, ProposalOrigin},
    review::{ReviewApproval, ReviewOrigin},
};
pub use validation::ControlValidation;

use crate::audio::{AudioBackend, AudioError};
use crate::desktop::{
    CaptureRequest, DesktopBackend, DesktopError, MouseButton, NormPoint, Observation, Receipt,
    Rect,
};
use crate::models::{ModelBundle, ModelError, Target, Verdict};
use crate::overlay::{ConfirmPreview, HudTarget, Overlay, OverlayError, OverlayShape};

/// Larger values are more cautious. Combining restrictions uses `max`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    #[default]
    Standard,
    #[serde(alias = "step-confirm")]
    StepConfirm,
    #[serde(alias = "dry-run")]
    DryRun,
    Guide,
}

impl ExecutionMode {
    pub fn is_stricter_than(self, current: Self) -> bool {
        self > current
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionPacing {
    Calm,
    #[default]
    Standard,
    Fast,
}

/// Stamped at ingress, never deserialized from a tool call or IPC payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandOrigin {
    Cli,
    Tui,
    LocalText,
    ProvisionalSpeech,
    CommittedSpeech,
    Model,
    Mcp,
    Acp,
}

impl CommandOrigin {
    pub fn can_remember(self) -> bool {
        matches!(
            self,
            Self::Cli | Self::Tui | Self::LocalText | Self::CommittedSpeech
        )
    }
}

/// Terminal results only. Admission and pending reviews retain the execution grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    /// Verified successful completion, eligible for the companion's Done state.
    Completed,
    Planned,
    AppliedUnverified,
    Cancelled,
    Failed,
    Stopped,
}

impl CommandOutcome {
    pub fn is_success(self) -> bool {
        self == Self::Completed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionResetReason {
    UserRequested,
    ProfileChanged,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionResetOutcome {
    Reset {
        session_id: String,
        reason: SessionResetReason,
    },
    ReviewActive,
    AgentPermissionActive,
}

/// Keep the original generation and scene revision across asynchronous work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub session_id: String,
    pub generation_id: u64,
    pub seq: u64,
    pub command_id: String,
    pub observation_id: Option<u64>,
    pub scene_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Action,
    SceneDelta,
    SemanticAction,
}

pub type Fragment = String;
pub type Reason = String;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Update {
    Begin(Kind),
    Delta(Fragment),
    Ready(Action),
    Block(ActionBlock),
    Cancelled(Reason),
    SceneDelta {
        base_revision: u64,
        changes: Vec<OverlayShape>,
    },
    SemanticAction {
        intent: String,
        target: String,
        expected_effect: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Move {
        target: Target,
    },
    Click {
        target: Target,
        button: MouseButton,
        count: u8,
    },
    Drag {
        from: Target,
        to: Target,
    },
    Scroll {
        target: Target,
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Text(String),
    Inspect {
        target: Option<Target>,
    },
    Wait(Duration),
    Stop,
    Circle {
        center: NormPoint,
        radius_px: f64,
    },
    Box {
        bounds: Rect,
    },
    Arrow {
        from: NormPoint,
        to: NormPoint,
    },
    Label {
        at: NormPoint,
        text: String,
    },
    Clear,
    /// Local patch: act on element `number` of the element list that came
    /// with the screenshot.
    Element {
        number: u32,
        action: ElementVerb,
        /// The text for `set_value`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// The listed element, filled in by the owner from the list the
        /// model saw, never from the model or a client.
        #[serde(skip)]
        element: Option<Box<crate::desktop::elements::Element>>,
    },
}

/// Local patch: what to do with a numbered element.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElementVerb {
    /// Its own action (AXPress), else a click at its centre.
    Press,
    DoubleClick,
    /// Its context menu (AXShowMenu), else a right click at its centre.
    RightClick,
    /// Keyboard focus (AXFocused). Only a text-entry element is clicked when
    /// it cannot be focused natively; anything else is refused.
    Focus,
    /// Replace a text field's value.
    SetValue,
}

impl ElementVerb {
    pub fn name(self) -> &'static str {
        match self {
            Self::Press => "press",
            Self::DoubleClick => "double-click",
            Self::RightClick => "right-click",
            Self::Focus => "focus",
            Self::SetValue => "set the value of",
        }
    }

    /// Whether it can end in a click or activate the element, for the send
    /// check and the review rule: judged exactly like a click on a control
    /// with the element's label. Local patch: focus counts too, because it
    /// can fall back to a real click (was: press-like verbs only, which let
    /// `focus` on a "Send" button click it unconfirmed). Matched
    /// exhaustively, so a new verb has to be placed on one side.
    pub fn clicks(self) -> bool {
        match self {
            Self::Press | Self::DoubleClick | Self::RightClick | Self::Focus => true,
            // Only into an element that takes text; judged like typed text.
            Self::SetValue => false,
        }
    }
}

/// A pinned pixel and its optional target box in virtual desktop coordinates.
pub type ResolvedTarget = HudTarget;

/// Targets are pinned in virtual desktop pixels on one authoritative capture.
/// No variant can send a query back to the motor after confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAction {
    pub observation_id: u64,
    pub bounds: Rect,
    pub step: ResolvedStep,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedStep {
    Move(ResolvedTarget),
    Click {
        target: ResolvedTarget,
        button: MouseButton,
        count: u8,
    },
    Drag {
        from: ResolvedTarget,
        to: ResolvedTarget,
    },
    Scroll {
        target: ResolvedTarget,
        delta: i32,
    },
    Key {
        chord: Vec<String>,
    },
    Text(String),
    Wait(Duration),
    LaunchApp(String),
    OpenUrl(String),
    FocusWindow(String),
}

impl ResolvedAction {
    pub fn preview(&self) -> Option<ConfirmPreview> {
        match self.step {
            ResolvedStep::Move(target)
            | ResolvedStep::Click { target, .. }
            | ResolvedStep::Scroll { target, .. } => Some(ConfirmPreview::target(target)),
            ResolvedStep::Drag { from, to } => Some(ConfirmPreview::drag(from.point, to.point)),
            _ => None,
        }
    }

    pub fn planned(&self) -> ResultMsg {
        ResultMsg::Planned {
            observation_id: self.observation_id,
            preview: self.preview(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    Allow,
    /// Expiry cancels the pending action. Only the matching HUD review can confirm.
    Review {
        deadline: Instant,
        review_id: u64,
    },
    Block(Reason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResultMsg {
    Block(BlockOutcome),
    Planned {
        observation_id: u64,
        preview: Option<ConfirmPreview>,
    },
    /// Input already occurred. A failed follow-up capture must not trigger a retry.
    AppliedUnverified {
        receipt: Receipt,
        reason: Reason,
    },
    Executed {
        receipt: Receipt,
        timings: Timings,
    },
    Verified(Evidence),
    Failed(Reason),
    Nack {
        reason: Reason,
        current_generation: u64,
        current_revision: u64,
    },
}

/// Local patch: whether the app in front is the app asked for by name or
/// path ("Chess", "/Applications/Chess.app", "Keynote" for "Keynote Creator
/// Studio"), ignoring case.
pub fn same_app(front: &str, asked: &str) -> bool {
    let norm = |name: &str| {
        let name = name.trim().trim_end_matches('/');
        let name = name.rsplit('/').next().unwrap_or(name);
        name.trim_end_matches(".app").trim().to_lowercase()
    };
    let (front, asked) = (norm(front), norm(asked));
    if front.chars().count() < 3 || asked.chars().count() < 3 {
        return !front.is_empty() && front == asked;
    }
    front == asked || front.starts_with(&asked) || asked.starts_with(&front)
}

/// Local patch: what the screen did after a desktop action, measured on the
/// settled capture that travels with the tool result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionEffect {
    /// The screen differs from just before the action (None: not measured).
    pub screen_changed: Option<bool>,
    /// The app in front afterwards, when it changed or opening it was the aim.
    pub front_app: Option<String>,
    /// The screen was still changing when the wait limit ran out.
    pub still_changing: bool,
    /// One plain sentence for the model (no visible change, a repeat).
    pub note: Option<String>,
}

impl ResultMsg {
    /// Local patch: the tool output plus what the screen did, for the model.
    pub fn wire_payload_with(&self, effect: Option<&ActionEffect>) -> serde_json::Value {
        let mut payload = self.wire_payload();
        if let (Some(effect), Some(map)) = (effect, payload.as_object_mut()) {
            if let Some(changed) = effect.screen_changed {
                let screen = if changed { "changed" } else { "no visible change" };
                map.insert("screen".into(), screen.into());
            }
            if effect.still_changing {
                map.insert("still_changing".into(), true.into());
            }
            if let Some(app) = &effect.front_app {
                map.insert("front_app".into(), app.as_str().into());
            }
            if let Some(note) = &effect.note {
                map.insert("note".into(), note.as_str().into());
            }
        }
        payload
    }

    /// Shared structured tool output. Presentation labels and input text stay local.
    pub fn wire_payload(&self) -> serde_json::Value {
        use serde_json::json;
        match self {
            Self::Block(outcome) => json!({"status":"block", "outcome":outcome}),
            Self::Planned { observation_id, .. } => json!({
                "status":"planned", "observation_id":observation_id
            }),
            Self::AppliedUnverified { receipt, reason } => json!({
                "status":"applied_unverified", "observation_id":receipt.observation_id,
                "reason":reason, "retryable":false
            }),
            Self::Executed { receipt, timings } => json!({
                "status":"executed", "observation_id":receipt.observation_id,
                "queued_ms":timings.queued.as_millis(), "grounding_ms":timings.grounding.map(|t| t.as_millis()),
                "execution_ms":timings.execution.as_millis()
            }),
            Self::Verified(evidence) => json!({
                "status":"verified", "observation_id":evidence.observation_id,
                "verdict":evidence.verdict, "elapsed_ms":evidence.elapsed.as_millis()
            }),
            Self::Failed(reason) => json!({"status":"failed", "reason":reason}),
            Self::Nack {
                reason,
                current_generation,
                current_revision,
            } => json!({
                "status":"nack", "reason":reason, "current_generation":current_generation,
                "current_revision":current_revision
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timings {
    pub queued: Duration,
    pub grounding: Option<Duration>,
    pub execution: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Evidence {
    pub observation_id: u64,
    pub verdict: Verdict,
    pub elapsed: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Ready,
    Listening,
    Running,
    Paused,
    Editing,
    Reviewing,
    Terminated,
}

/// Read-only output for a local session. Transports choose how to display it.
#[derive(Clone, Debug)]
pub enum SessionEvent {
    State(SessionState),
    Text(String),
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlStatus {
    pub state: SessionState,
    pub session_id: String,
    pub generation_id: u64,
    pub scene_revision: u64,
    pub observation_id: Option<u64>,
    pub next_seq: u64,
    pub review_id: Option<u64>,
    #[serde(default)]
    pub execution_epoch: ExecutionEpoch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_owner: Option<GrantOwner>,
}

#[derive(Clone, Debug)]
pub struct ControlConfig {
    pub memory: crate::config::MemoryConfig,
    pub execution_mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub action_block_enabled: bool,
    pub motion_trail: bool,
    pub wake_enabled: bool,
    pub wake_words: Vec<String>,
    pub early_asr_ms: u64,
    pub min_silence_ms: u64,
    pub min_speech_ms: u64,
    pub max_session_micro_usd: Option<u64>,
    pub deadband_px: f64,
    /// Retained for source compatibility. Physical stop always uses 350 ms.
    pub double_escape_window: Duration,
    pub review_timeout: Duration,
    pub model_timeout: Duration,
    pub capture: CaptureRequest,
    /// Local patch: the longest wait after an action for the screen to change
    /// and settle before its result frame is taken. Zero takes the frame at
    /// once, as before.
    pub settle_limit: Duration,
    /// Local patch: run each tool call, and each step of an action block, as
    /// soon as the model has finished writing it (`FOUNTAINDIVE_STREAM_DISPATCH`).
    pub stream_dispatch: bool,
    /// Local patch: keep a fresh frame ready while acting
    /// (`FOUNTAINDIVE_CAPTURE_STREAM`).
    pub capture_stream: bool,
    /// Local patch: speech without the wake word is ignored while other apps
    /// play sound. On unless `FOUNTAINDIVE_MEDIA_GATE=off`, a testing switch
    /// for spoken tests whose voice comes out of the Mac's own speakers. The
    /// stricter send confirmation for turns without the wake word is not
    /// affected.
    pub media_gate: bool,
}

/// Local patch: `FOUNTAINDIVE_MEDIA_GATE`, read once. Only `off` (or `0`,
/// `false`, `no`) turns the media presumption off.
fn media_gate() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| media_gate_from(std::env::var("FOUNTAINDIVE_MEDIA_GATE").ok().as_deref()))
}

fn media_gate_from(value: Option<&str>) -> bool {
    !value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    })
}

#[cfg(test)]
mod media_gate_switch {
    #[test]
    fn only_an_explicit_off_turns_the_media_gate_off() {
        for off in ["off", "OFF", " 0 ", "false", "no"] {
            assert!(!super::media_gate_from(Some(off)), "{off}");
        }
        for on in [None, Some(""), Some("on"), Some("1"), Some("of")] {
            assert!(super::media_gate_from(on), "{on:?}");
        }
    }
}

const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(1000); // local patch: was 350

impl Default for ControlConfig {
    fn default() -> Self {
        Self::from(&crate::config::ControlSettings::default())
    }
}

impl From<&crate::config::AppConfig> for ControlConfig {
    fn from(app: &crate::config::AppConfig) -> Self {
        Self {
            memory: app.memory.clone(),
            motion_trail: app.ui.motion_trail,
            ..Self::from(&app.control)
        }
    }
}

impl From<&crate::config::ControlSettings> for ControlConfig {
    fn from(settings: &crate::config::ControlSettings) -> Self {
        Self {
            memory: Default::default(),
            execution_mode: settings.execution_mode,
            pacing: settings.pacing,
            action_block_enabled: settings.action_block_enabled,
            motion_trail: false,
            wake_enabled: settings.wake_enabled,
            wake_words: settings.wake_words.clone(),
            early_asr_ms: settings.early_asr_ms,
            min_silence_ms: settings.min_silence_ms,
            min_speech_ms: settings.min_speech_ms,
            max_session_micro_usd: settings.max_session_micro_usd,
            deadband_px: 40., // local patch: was 6; a resting hand moved the pointer that far
            double_escape_window: DOUBLE_ESCAPE_WINDOW,
            review_timeout: Duration::from_secs(10),
            model_timeout: Duration::from_secs(settings.model_timeout_secs.unwrap_or(60)),
            capture: CaptureRequest {
                monitor_id: settings.monitor_id.clone(),
                ..Default::default()
            },
            settle_limit: settle::DEFAULT_LIMIT,
            stream_dispatch: feed::switch(),
            capture_stream: stream::switch(),
            media_gate: media_gate(),
        }
    }
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("Control session is unavailable")]
    Unavailable,
    #[error("Action blocked by session state")]
    Blocked(SessionState),
    #[error("Control busy (owned by {0:?})")]
    Busy(GrantOwner),
    #[error("Invalid control request: {0}")]
    InvalidRequest(String),
    #[error("roi must fit inside the display bounds in virtual desktop pixels")]
    InvalidRoi {
        monitor_id: Option<String>,
        bounds: Rect,
    },
    #[error(transparent)]
    Desktop(#[from] DesktopError),
    #[error(transparent)]
    Overlay(#[from] OverlayError),
    #[error(transparent)]
    Audio(#[from] AudioError),
    #[error(transparent)]
    Model(#[from] ModelError),
}

pub(crate) fn blocked(state: SessionState) -> bool {
    matches!(
        state,
        SessionState::Paused
            | SessionState::Terminated
            | SessionState::Editing
            | SessionState::Reviewing
    )
}

type Reply<T> = oneshot::Sender<Result<T, ControlError>>;

enum CommandReply {
    Accepted(Reply<()>),
    Terminal(Reply<CommandOutcome>),
}

impl CommandReply {
    fn reject(self, error: ControlError) {
        match self {
            Self::Accepted(tx) => {
                let _ = tx.send(Err(error));
            }
            Self::Terminal(tx) => {
                let _ = tx.send(Err(error));
            }
        }
    }
}

// Session controls stay available while a serialized desktop operation is pending.
enum Control {
    Status(Reply<ControlStatus>),
    ClientStatus(Reply<ControlStatus>),
    Subscribe(Reply<broadcast::Receiver<SessionEvent>>),
    Command(CommandOrigin, String, CommandReply),
    ResetSession(SessionResetReason, Reply<SessionResetOutcome>),
    Pause(Reply<()>),
    SetExecutionMode(ExecutionMode, Reply<()>),
    SetPacing(ActionPacing, Reply<()>),
    SetMotionTrail(bool, Reply<()>),
    SetMuted(bool, Reply<()>),
    ReloadMemory(Reply<()>),
    Stop(Reply<()>),
    Interrupt(Envelope, Update, Reply<ResultMsg>),
    Cancel(u64, Reply<()>),
    BeginEdit(Reply<()>),
    Resume(Reply<()>),
    ReconnectMonitor(Reply<()>),
    AcquireGrant(
        GrantOwner,
        Option<std::time::Duration>,
        Reply<Result<GrantLease, GrantOwner>>,
    ),
    ReleaseGrant(GrantId, Option<Reply<()>>),
}

enum Request {
    Observe(CaptureRequest, Option<Rect>, Reply<Observation>),
    Submit(
        Instant,
        Option<GrantOwner>,
        Envelope,
        Update,
        Reply<ResultMsg>,
    ),
}

/// Read-only outcome of a physical confirmation attempt.
pub type ReviewOutcome = (u64, Result<ResultMsg, Arc<ControlError>>);

/// Optional process-level adapters injected by the executable or daemon host.
#[derive(Clone, Default)]
pub struct ControlRuntime {
    pub pricing: Option<Arc<dyn Fn(crate::models::brain::Usage) -> Option<u64> + Send + Sync>>,
    pub session_meter: Option<crate::models::SessionMeter>,
    pub telemetry: Option<(Arc<dyn crate::telemetry::TelemetrySink>, String, String)>,
    pub tray: Option<Arc<dyn crate::tray::TrayHost>>,
    pub handle_panel_locally: bool,
}

/// Clones address the same owner. Only start_control creates a session.
#[derive(Clone, Debug)]
pub struct ControlHandle {
    controls: mpsc::Sender<Control>,
    requests: mpsc::Sender<Request>,
    outcomes: broadcast::Sender<ReviewOutcome>,
}

pub async fn start_control(
    config: ControlConfig,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    audio: Option<Arc<dyn AudioBackend>>,
    models: ModelBundle,
) -> Result<ControlHandle, ControlError> {
    ControlHandle::start_with_runtime(
        config,
        desktop,
        overlay,
        audio,
        models,
        ControlRuntime::default(),
    )
    .await
}

impl ControlHandle {
    pub async fn start_with_runtime(
        config: ControlConfig,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        audio: Option<Arc<dyn AudioBackend>>,
        models: ModelBundle,
        runtime: ControlRuntime,
    ) -> Result<Self, ControlError> {
        ControlValidation::model_timeout(config.model_timeout)?;
        if !config.deadband_px.is_finite() || config.deadband_px < 0. {
            return Err(ControlError::InvalidRequest(
                "Invalid pointer deadband".into(),
            ));
        }
        let (controls, control_rx) = mpsc::channel(32);
        let (requests, request_rx) = mpsc::channel(32);
        // Subscribe synchronously so a broadcast backend cannot lose a stop
        // between handle delivery and the first poll of the owner task.
        let inputs = desktop.events();
        let hud = overlay.events();
        let mut owner = owner::Owner::new(config, desktop, overlay, audio, models, runtime);
        let outcomes = owner.outcomes.clone();
        owner.listen();
        owner.present().await?;
        owner.refresh_local_panel();
        tokio::spawn(owner.run(control_rx, request_rx, inputs, hud));
        Ok(Self {
            controls,
            requests,
            outcomes,
        })
    }
}

async fn ask<T, M>(
    sender: &mpsc::Sender<M>,
    message: impl FnOnce(Reply<T>) -> M,
) -> Result<T, ControlError> {
    let (tx, rx) = oneshot::channel();
    sender
        .send(message(tx))
        .await
        .map_err(|_| ControlError::Unavailable)?;
    rx.await.map_err(|_| ControlError::Unavailable)?
}

impl ControlHandle {
    pub async fn events(&self) -> Result<broadcast::Receiver<SessionEvent>, ControlError> {
        ask(&self.controls, Control::Subscribe).await
    }

    pub async fn status(&self) -> Result<ControlStatus, ControlError> {
        ask(&self.controls, Control::Status).await
    }

    /// The implicit MCP envelope must name the client's view during dialogue.
    pub(crate) async fn client_status(&self) -> Result<ControlStatus, ControlError> {
        ask(&self.controls, Control::ClientStatus).await
    }

    pub async fn observe(&self, request: CaptureRequest) -> Result<Observation, ControlError> {
        ask(&self.requests, |tx| Request::Observe(request, None, tx)).await
    }

    /// Validate the requested crop before publishing the full action frame.
    pub async fn observe_roi(
        &self,
        request: CaptureRequest,
        roi: Rect,
    ) -> Result<Observation, ControlError> {
        ask(&self.requests, |tx| {
            Request::Observe(request, Some(roi), tx)
        })
        .await
    }

    /// Compatibility entry point: acknowledge a prompt once its stream opens.
    pub async fn command(&self, text: String) -> Result<(), ControlError> {
        ask(&self.controls, |tx| {
            Control::Command(CommandOrigin::LocalText, text, CommandReply::Accepted(tx))
        })
        .await
    }

    /// A grant holder waits through review, tool feedback and playback.
    pub async fn command_with_origin(
        &self,
        origin: CommandOrigin,
        text: String,
    ) -> Result<CommandOutcome, ControlError> {
        ask(&self.controls, |tx| {
            Control::Command(origin, text, CommandReply::Terminal(tx))
        })
        .await
    }

    pub async fn reset_session(
        &self,
        reason: SessionResetReason,
    ) -> Result<SessionResetOutcome, ControlError> {
        ask(&self.controls, |tx| Control::ResetSession(reason, tx)).await
    }

    /// A proposal requiring review returns a Nack without applying it. Only a
    /// matching local confirmation can resume that specific proposal. When the
    /// active overlay does not support local confirmation
    /// (`!supports_confirmation()`), confirmation-gated proposals return
    /// [`ResultMsg::Failed`] immediately without entering
    /// [`SessionState::Reviewing`] or applying input.
    pub async fn submit(
        &self,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        self.submit_internal(None, envelope, update).await
    }

    /// Acquires `owner` inside [`Authority`] for the duration of the submission (including
    /// pending desktop review if one opens) and releases it once settled.
    pub async fn submit_with_owner(
        &self,
        owner: GrantOwner,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        self.submit_internal(Some(owner), envelope, update).await
    }

    async fn submit_internal(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> Result<ResultMsg, ControlError> {
        if matches!(update, Update::Ready(Action::Stop) | Update::Cancelled(_)) {
            return ask(&self.controls, |tx| {
                Control::Interrupt(envelope, update, tx)
            })
            .await;
        }
        let queued_at = Instant::now();
        ask(&self.requests, |tx| {
            Request::Submit(queued_at, owner, envelope, update, tx)
        })
        .await
    }

    pub async fn acquire_grant(
        &self,
        owner: GrantOwner,
        ttl: Option<std::time::Duration>,
    ) -> Result<Result<GrantLease, GrantOwner>, ControlError> {
        ask(&self.controls, |tx| Control::AcquireGrant(owner, ttl, tx)).await
    }

    pub async fn release_grant(&self, id: GrantId) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::ReleaseGrant(id, Some(tx))).await
    }

    pub fn try_release_grant(&self, id: GrantId) {
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) =
            self.controls.try_send(Control::ReleaseGrant(id, None))
        {
            let controls = self.controls.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = controls.send(msg).await;
                });
            }
        }
    }

    /// Observing review results grants no authority to approve a proposal.
    ///
    /// ```compile_fail
    /// async fn forge(handle: &fountaindive::control::ControlHandle) {
    ///     handle.confirm_review(1).await.unwrap();
    /// }
    /// ```
    pub fn review_outcomes(&self) -> broadcast::Receiver<ReviewOutcome> {
        self.outcomes.subscribe()
    }

    pub async fn cancel_review(&self, review_id: u64) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::Cancel(review_id, tx)).await
    }

    pub async fn begin_edit(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::BeginEdit).await
    }

    /// Reopen a failed backend stream. Resuming still requires a physical
    /// event from the replacement monitor and a separate resume request.
    pub async fn reconnect_monitor(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::ReconnectMonitor).await
    }

    pub async fn resume(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::Resume).await
    }

    pub async fn pause(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::Pause).await
    }

    pub async fn set_execution_mode(&self, mode: ExecutionMode) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetExecutionMode(mode, tx)).await
    }

    pub async fn set_pacing(&self, pacing: ActionPacing) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetPacing(pacing, tx)).await
    }

    pub async fn set_motion_trail(&self, enabled: bool) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetMotionTrail(enabled, tx)).await
    }

    pub async fn set_muted(&self, muted: bool) -> Result<(), ControlError> {
        ask(&self.controls, |tx| Control::SetMuted(muted, tx)).await
    }

    pub async fn reload_memory(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::ReloadMemory).await
    }

    pub async fn stop(&self) -> Result<(), ControlError> {
        ask(&self.controls, Control::Stop).await
    }
}
