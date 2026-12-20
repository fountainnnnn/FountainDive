use tokio::time::Instant;

use super::{Action, ControlError, Duration, Reason, Target, Update, Work, gate};
use crate::control::ExecutionMode;
use crate::models::{
    ModelError, RiskEscalation, RiskInput,
    motor::{is_explicit, is_explicit_query},
};

/// Points and pixel bounds refer to the frame the model saw. Descriptive
/// queries can be resolved against a fresh capture on the first turn.
pub(super) fn uses_frame_coordinates(update: &Update) -> bool {
    match update {
        Update::SceneDelta { changes, .. } => !changes.is_empty(),
        Update::SemanticAction { intent, target, .. }
            if intent.eq_ignore_ascii_case("click") || gate::destructive(intent) =>
        {
            let query = if target.trim().is_empty() {
                intent
            } else {
                target
            };
            is_explicit_query(query)
        }
        Update::Ready(action) => match action {
            Action::Click { target, .. }
            | Action::Move { target }
            | Action::Scroll { target, .. }
            | Action::Inspect {
                target: Some(target),
            } => is_explicit(target),
            Action::Drag { from, to } => is_explicit(from) || is_explicit(to),
            Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. } => true,
            Action::Inspect { target: None }
            | Action::Clear
            | Action::Stop
            | Action::Wait(_)
            | Action::Key { .. }
            | Action::Text(_)
            // Local patch: elements are checked again live before acting.
            | Action::Element { .. } => false,
        },
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| uses_frame_coordinates(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

/// Final disposition of one step, including the repeat guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Allow,
    Plan(crate::control::ResolvedAction),
    Review { review_id: u64, deadline: Instant },
    Block(Reason),
    RepeatBlocked,
}

pub(super) struct SafetyAdmission {
    pub review_id: u64,
    pub timeout: Duration,
    pub repeated: bool,
    pub visual_context: bool,
    /// Local patch: the agent has typed text earlier in this task, so a click
    /// may be pressing a send or submit button.
    pub typed: bool,
    /// Local patch: the turn, or the latest words steering it, came from
    /// speech without the wake word. Prompting an AI assistant then counts as
    /// sending, and whatever the send check cannot judge asks.
    pub overheard: bool,
    /// Local patch: the window in front asks for a password, a sign-in or a
    /// permission (it has a password field, or belongs to a system prompt).
    pub auth_dialog: bool,
}

/// Local patch: system processes whose windows are authentication or
/// permission prompts.
const AUTH_APPS: [&str; 5] = [
    "SecurityAgent",
    "UserNotificationCenter",
    "coreautha",
    "CoreServicesUIAgent",
    "universalAccessAuthWarn",
];

/// Local patch: whether the screen the model saw is such a dialog.
pub(super) fn auth_dialog(observation: Option<&crate::desktop::Observation>) -> bool {
    let Some(observation) = observation else {
        return false;
    };
    let system = |app: &str| AUTH_APPS.iter().any(|known| app.eq_ignore_ascii_case(known));
    let table = crate::desktop::elements::for_frame(&observation.frame);
    observation
        .active_window
        .as_ref()
        .and_then(|window| window.app.as_deref())
        .is_some_and(system)
        || table.is_some_and(|table| system(&table.app) || table.elements.iter().any(|e| e.secure))
}

/// Local patch: input that lands in the window in front (pointer, keys,
/// typing, element actions, a paste), as opposed to opening other apps.
fn into_front_window(update: &Update) -> bool {
    match update {
        Update::Ready(_) => gate::acts_on_desktop(update),
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| into_front_window(&Update::Ready(step.clone().into()))),
        Update::SemanticAction { intent, .. } => intent.eq_ignore_ascii_case("clipboard_paste"),
        _ => false,
    }
}

impl SafetyAdmission {
    pub async fn decide(
        &self,
        update: &Update,
        work: &mut Work,
    ) -> Result<AdmissionDecision, ControlError> {
        super::ControlValidation::update(update)?;
        let mode = work.ctx.execution_mode;
        if mode == ExecutionMode::Guide {
            return Ok(AdmissionDecision::Block(
                "Desktop input is disabled in Guide mode".into(),
            ));
        }
        if mode == ExecutionMode::DryRun {
            let frame = work.before().await?;
            let action = match update {
                Update::Ready(Action::Wait(delay)) => super::ResolvedAction::wait(&frame, *delay),
                _ => work.resolve(update, &frame, frame.bounds).await?,
            };
            return Ok(AdmissionDecision::Plan(action));
        }
        if self.repeated {
            return Ok(AdmissionDecision::RepeatBlocked);
        }
        // Local patch: password, sign-in and permission dialogs are the
        // user's. On overheard speech nothing is done in them; on the user's
        // own words every step in them waits for the user's Confirm click.
        let auth = self.auth_dialog && into_front_window(update);
        if auth && self.overheard {
            return Ok(AdmissionDecision::Block(
                "This dialog asks for a password, a sign-in or a permission: it is the user's. \
                 Tell the user in a few words that it needs them; do not act in it."
                    .into(),
            ));
        }
        let floor = if mode == ExecutionMode::StepConfirm || auth {
            true
        } else if gate::single_backspace(update) {
            // Local patch: Backspace edits text; it never needs a confirmation.
            false
        } else if let Some(model) = super::send_judge::model()
            && (gate::presses_return(update) || (self.typed && gate::clicks(update)))
        {
            // Local patch: judge from the screen whether this sends a message
            // or submits a form, in any app or website. Other reasons to ask
            // (a destructive command, emptying the Trash) still apply.
            let other = gate::requires_review(update) && !gate::presses_return(update);
            let frame = work.capture(work.capture_request.clone()).await?.frame;
            other
                || super::send_judge::sends_or_submits(
                    &model,
                    &frame,
                    &gate::describe(update),
                    !self.overheard,
                )
                .await
        } else if gate::requires_review(update) {
            // Local patch: without the judge nothing tells a prompt to an AI
            // assistant from a message, so overheard turns always ask here.
            self.overheard
                || !gate::newline_in_editor(update, &work.capture(work.capture_request.clone()).await?)
        } else {
            false
        };
        // A decider never receives an opportunity to waive the mandatory floor.
        let kind = match update {
            Update::Ready(Action::Key { chord }) => format!("key {}", chord.join("+")),
            Update::Ready(Action::Text(text)) => format!("text of {} chars, newline {}", text.chars().count(), text.contains(['\n', '\r'])),
            Update::Ready(Action::Click { .. }) => "click".into(),
            Update::Ready(Action::Element { action, .. }) => format!("element {}", action.name()),
            Update::SemanticAction { intent, .. } => format!("native {intent}"),
            Update::Block(_) => "action block".into(),
            _ => "other".into(),
        };
        if floor {
            tracing::warn!(%kind, "confirmation: mandatory rule");
        }
        if !floor {
            // A coordinate proposal can need visual context. Never give the
            // decider the client's or conversation's cached pixels. A separate
            // risk capture must not replace the caller's geometry binding.
            let frame = if self.visual_context
                && matches!(
                    update,
                    Update::Ready(Action::Click {
                        target: Target::Point(_),
                        ..
                    })
                ) {
                let request = work.capture_request.clone();
                Some(if work.last.is_some() {
                    work.capture_raw(request, None).await?.frame
                } else {
                    work.capture(request).await?.frame
                })
            } else {
                None
            };
            let input = RiskInput {
                update: update.clone(),
                frame,
            };
            match work
                .decide(|decider, ctx| decider.risk_escalation(ctx, input))
                .await
            {
                Ok(RiskEscalation::Allow) => return Ok(AdmissionDecision::Allow),
                Ok(RiskEscalation::Review) | Err(ModelError::DeadlineExceeded) => {
                    tracing::warn!(%kind, "confirmation: risk check");
                }
                Err(ModelError::Transport(reason)) => {
                    tracing::warn!(%reason, "Risk advice unavailable, requesting review");
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            work.decider_calls_saved += 1;
        }
        Ok(AdmissionDecision::Review {
            review_id: self.review_id,
            deadline: Instant::now() + self.timeout,
        })
    }
}

impl super::ResolvedAction {
    pub(super) fn wait(frame: &super::Observation, delay: Duration) -> Self {
        Self {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step: super::ResolvedStep::Wait(delay),
        }
    }
}
