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
        // Local patch: freehand strokes are points on the frame the model saw.
        Update::SemanticAction { intent, .. }
            if intent.eq_ignore_ascii_case(crate::control::validation::DRAW_STROKES) =>
        {
            true
        }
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
    /// permission (it has a password field, or belongs to a system prompt),
    /// on the screenshot the model saw. Checked again live before each step.
    pub auth_dialog: bool,
    /// Local patch: a possibly misheard wake phrase heard while other apps
    /// played sound started or reached this turn: every step that acts on
    /// the desktop asks first; looking and answering stay free.
    pub media_turn: bool,
    /// Local patch: when the current task began. Files made since then may
    /// be replaced by a shell command without asking.
    pub task_since: Option<std::time::SystemTime>,
    /// Local patch: no overheard words and no possible media wake steer this
    /// turn, so a prompt typed into an AI assistant is not a send.
    pub ai_prompt_trusted: bool,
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

fn system_prompt(app: &str) -> bool {
    AUTH_APPS.iter().any(|known| app.eq_ignore_ascii_case(known))
}

fn auth_table(table: &crate::desktop::elements::ElementTable) -> bool {
    system_prompt(&table.app) || table.elements.iter().any(|e| e.secure)
}

/// Local patch: whether the screen the model saw is such a dialog.
pub(super) fn auth_dialog(observation: Option<&crate::desktop::Observation>) -> bool {
    let Some(observation) = observation else {
        return false;
    };
    let table = crate::desktop::elements::for_frame(&observation.frame);
    observation
        .active_window
        .as_ref()
        .and_then(|window| window.app.as_deref())
        .is_some_and(system_prompt)
        || table.is_some_and(|table| auth_table(&table))
}

/// What a live look at the window in front found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Front {
    AuthDialog,
    Other,
    /// The accessibility read did not answer in time.
    Unknown,
}

/// Local patch: read the window in front again, now, for a password field
/// or a system prompt. The model's screenshot can predate a dialog that
/// appeared since. No answer (no focused app, no Accessibility, which input
/// needs anyway) counts as no such dialog; a read that does not finish in
/// time counts as unknown.
async fn front_now(work: &Work) -> Front {
    let limits = crate::desktop::elements::ElementLimits {
        budget: Duration::from_millis(120),
        ..Default::default()
    };
    match tokio::time::timeout(
        Duration::from_millis(400),
        work.desktop.element_table(limits),
    )
    .await
    {
        Ok(Some(table)) if auth_table(&table) => Front::AuthDialog,
        Ok(_) => Front::Other,
        Err(_) => Front::Unknown,
    }
}

/// Local patch: what an authentication dialog in front holds back: every
/// update that acts on the desktop (pointer, keys, typing, drags, scrolling,
/// element actions, each step of an action block, pastes, shell commands and
/// AppleScript, which can click, type into or dismiss the dialog). Exempt
/// are pure observation (reading the screen or a web page, watching a video)
/// and opening or raising another app or a URL, which moves focus away from
/// the dialog without answering it.
fn held_by_auth_dialog(update: &Update) -> bool {
    match update {
        Update::SemanticAction { intent, .. } => !matches!(
            intent.to_ascii_lowercase().as_str(),
            "read_screen" | "read_url" | "watch_video" | "launch_app" | "open_url" | "focus_window"
        ),
        _ => gate::acts_on_desktop(update),
    }
}

/// Local patch: acting, as opposed to looking: everything that acts on the
/// desktop except reading the screen or a page and watching a video.
fn acts_beyond_looking(update: &Update) -> bool {
    match update {
        Update::SemanticAction { intent, .. } => !matches!(
            intent.to_ascii_lowercase().as_str(),
            "read_screen" | "read_url" | "watch_video"
        ),
        _ => gate::acts_on_desktop(update),
    }
}

/// Local patch: whether a freehand stroke presses or lets go on a control
/// whose label needs confirmation when clicked, in the element list that went
/// with the model's screenshot or in a live read of the window in front.
async fn strokes_touch_gated_control(update: &Update, work: &mut Work) -> bool {
    let ends = gate::stroke_ends(update);
    if ends.is_empty() {
        return false;
    }
    let Ok(frame) = work.before().await else {
        return false;
    };
    let limits = crate::desktop::elements::ElementLimits {
        budget: Duration::from_millis(120),
        ..Default::default()
    };
    let live = tokio::time::timeout(Duration::from_millis(400), work.desktop.element_table(limits))
        .await
        .ok()
        .flatten();
    let tables: Vec<_> = crate::desktop::elements::for_frame(&frame.frame)
        .into_iter()
        .chain(live.map(std::sync::Arc::new))
        .collect();
    ends.iter()
        .flat_map(|(press, release)| std::iter::once(*press).chain(*release))
        .filter_map(|point| point.to_pixel(frame.bounds).ok())
        .any(|(x, y)| {
            tables.iter().any(|table| {
                table
                    .elements
                    .iter()
                    .any(|e| e.frame.contains(x, y) && gate::destructive(&e.label))
            })
        })
}

impl SafetyAdmission {
    /// Local patch: a shell command that would replace a file that existed
    /// before this task (mv or cp onto it, `>`, tee, dd) asks like a delete.
    /// The destination is looked at on disk now; see control::overwrite.
    fn overwrites_existing_data(&self, update: &Update) -> bool {
        let Update::SemanticAction { intent, target, .. } = update else {
            return false;
        };
        if !intent.eq_ignore_ascii_case("run_shell") {
            return false;
        }
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
            return true;
        };
        match crate::control::overwrite::shell_overwrites(target, self.task_since, &home) {
            Some(reason) => {
                tracing::warn!(%reason, "confirmation: shell command replaces existing data");
                true
            }
            None => false,
        }
    }

    fn removes_only_new_paths(&self, update: &Update) -> bool {
        let Update::SemanticAction { intent, target, .. } = update else {
            return false;
        };
        if !intent.eq_ignore_ascii_case("run_shell") {
            return false;
        }
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
            return false;
        };
        crate::control::overwrite::removes_only_new_paths(target, self.task_since, &home)
    }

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
        // The screen is read again before each step (each step of an action
        // block comes through here); a read that cannot finish counts as a
        // dialog on overheard speech, and as the screenshot showed otherwise.
        let held = held_by_auth_dialog(update);
        let auth = held
            && (self.auth_dialog
                || match front_now(work).await {
                    Front::AuthDialog => true,
                    Front::Other => false,
                    Front::Unknown => self.overheard,
                });
        if auth && self.overheard {
            return Ok(AdmissionDecision::Block(
                "This dialog asks for a password, a sign-in or a permission: it is the user's. \
                 Tell the user in a few words that it needs them; do not act in it."
                    .into(),
            ));
        }
        // Local patch: a freehand stroke presses and releases the button. A
        // press or release on a control whose label would need confirmation
        // as a click (Send, Delete...) needs the same confirmation.
        let extra = strokes_touch_gated_control(update, work).await
            || self.overwrites_existing_data(update);
        // Local patch: removing only what this task made (or what is not
        // there) loses nothing, so that alone does not ask; every other
        // reason to ask still applies.
        let harmless_removal = self.removes_only_new_paths(update);
        let review = if harmless_removal {
            gate::review_beyond_removal(update)
                || extra
                || matches!(update, Update::SemanticAction { expected_effect, .. }
                    if gate::destructive(expected_effect))
        } else {
            gate::requires_review(update) || extra
        };
        let floor = if mode == ExecutionMode::StepConfirm
            || auth
            || (self.media_turn && acts_beyond_looking(update))
        {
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
            // Local patch (security review): only the new-line reason goes to
            // the send check; every other reason still asks.
            let other = gate::review_beyond_newline(update) || extra;
            let observation = work.capture(work.capture_request.clone()).await?;
            // Local patch: the app in front, and its window title as marked
            // untrusted data; from the picture alone the judge took a prompt
            // in an AI app for a message.
            let place = observation
                .active_window
                .as_ref()
                .map(|w| (w.app.clone().unwrap_or_default(), w.title.clone()));
            other
                || super::send_judge::sends_or_submits(
                    &model,
                    &observation.frame,
                    &gate::describe_for_judge(update),
                    self.ai_prompt_trusted,
                    place.as_ref().map(|(app, title)| (app.as_str(), title.as_str())),
                )
                .await
        } else if review {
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
        // Local patch: the risk check would only see the word rm again.
        if !floor && harmless_removal {
            tracing::debug!("removal of paths made in this task: no confirmation");
            return Ok(AdmissionDecision::Allow);
        }
        if !floor {
            // A coordinate proposal can need visual context. Never give the
            // decider the client's or conversation's cached pixels. A separate
            // risk capture must not replace the caller's geometry binding.
            // Local patch: freehand strokes are clicks at points too.
            let frame = if self.visual_context
                && (matches!(
                    update,
                    Update::Ready(Action::Click {
                        target: Target::Point(_),
                        ..
                    })
                ) || !gate::stroke_ends(update).is_empty())
            {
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
