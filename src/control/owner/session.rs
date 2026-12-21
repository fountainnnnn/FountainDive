//! Owner transitions, execution authority and completed-turn records.
use super::*;
use crate::telemetry::history::{
    HistoryAction, HistoryDescriptor, HistoryPoint, HistoryStep, HistoryVersion,
};

/// Local patch: a task that was paused, not ended. On resume the model
/// continues it in the same conversation, told why it stopped.
#[derive(Clone, Debug)]
pub(super) struct Suspension {
    pub reason: String,
    /// Resume by itself once the user has been idle for a moment.
    pub auto: bool,
    /// The front window when the task paused, to tell whether the user has
    /// stepped back or moved on to something else.
    pub window: Option<String>,
    pub at: Instant,
}

impl Suspension {
    pub(super) fn new(reason: impl Into<String>, auto: bool) -> Self {
        Self {
            reason: reason.into(),
            auto,
            window: None,
            at: Instant::now(),
        }
    }

    /// Local patch: a paused task the user has not come back to is gone.
    pub(super) fn expired(&self) -> bool {
        self.at.elapsed() >= SUSPENDED_FOR
    }
}

/// Local patch: how long a paused task can still be resumed.
pub(super) const SUSPENDED_FOR: Duration = Duration::from_secs(120);

fn front_window(observation: Option<&Observation>) -> Option<String> {
    observation
        .and_then(|frame| frame.active_window.as_ref())
        .map(|window| format!("{}|{}", window.app.as_deref().unwrap_or(""), window.id))
}

/// Local patch: how long the user must leave the mouse and keyboard alone
/// before a task paused by their own input resumes by itself.
pub(super) const AUTO_RESUME_AFTER: Duration = Duration::from_secs(4);

pub(super) struct Turn {
    started: Instant,
    generation_id: u64,
    steps: Vec<HistoryStep>,
}

impl Owner {
    pub(super) fn proposal_origin(&self) -> ProposalOrigin {
        ProposalOrigin {
            session_id: self.status.session_id.clone(),
            epoch: self.authority.epoch(),
            generation_id: self.status.generation_id,
            turn_id: self.turn_id + u64::from(self.turn.is_none()),
        }
    }

    pub(super) fn permits(&self, origin: &ProposalOrigin) -> bool {
        self.authority.permits(origin)
            && origin.session_id == self.status.session_id
            && origin.generation_id == self.status.generation_id
    }

    pub(super) fn intervention_available(&self) -> bool {
        let caps = self.desktop.capabilities();
        caps.physical_input_monitoring && caps.intervention.is_some()
    }

    pub(super) fn require_monitor(&self) -> Result<(), ControlError> {
        let acting = self.config.execution_mode <= ExecutionMode::StepConfirm
            && self.desktop.capabilities().input_injection;
        if self.monitor != MonitorState::Healthy || (acting && !self.intervention_available()) {
            return Err(
                DesktopError::Unavailable("Physical input monitor unavailable".into()).into(),
            );
        }
        Ok(())
    }

    pub(super) fn target_capture(&self, reply: &Destination) -> CaptureRequest {
        let mut request = self.config.capture.clone();
        if reply.caller.is_some()
            && let Some(frame) = &self.client_observation
            && !frame.monitors.is_empty()
        {
            request.monitor_id = frame
                .monitors
                .iter()
                .find(|m| m.bounds == frame.bounds)
                .map(|m| m.id.clone());
        }
        request
    }

    pub(super) async fn settle_turn(&mut self) {
        let was_running = self.status.state == Running;
        if was_running {
            if self.speech.is_some() {
                self.status.state = Listening;
            } else {
                self.status.state = Ready;
                self.listen();
            }
        }
        self.finish_command();
        if was_running
            && let Err(error) = self
                .overlay
                .finish_hud(self.scene(), self.hud_context())
                .await
        {
            self.report_error(error);
        }
    }

    pub(super) async fn reset_session(
        &mut self,
        reason: SessionResetReason,
    ) -> Result<SessionResetOutcome, ControlError> {
        if self.pending.is_some() {
            return Ok(SessionResetOutcome::ReviewActive);
        }
        if matches!(
            self.overlay.active_trusted(),
            Some(crate::overlay::TrustedPresentation::AgentPermission { .. })
        ) {
            return Ok(SessionResetOutcome::AgentPermissionActive);
        }
        let next_state = match self.status.state {
            Paused | Terminated | Editing => self.status.state,
            _ if self.monitor != MonitorState::Healthy => Paused,
            _ => Ready,
        };
        let takeover = self.takeover_until;
        let drained = self.interrupt(next_state).await;
        self.takeover_until = takeover;
        drained?;
        self.spending_limit_reached();
        self.review_ctrl = false;
        self.progress = gate::ProgressGuard::default();
        self.command_acted = false;
        // Local patch: a fresh conversation holds no earlier requests.
        self.task_history = false;
        self.models
            .brain
            .retire_session(&self.status.session_id)
            .await;
        self.status.session_id = Uuid::new_v4().to_string();
        self.client_observation = None;
        self.capture_request = self.config.capture.clone();
        if next_state == Ready {
            self.listen();
        }
        Ok(SessionResetOutcome::Reset {
            session_id: self.status.session_id.clone(),
            reason,
        })
    }

    pub(super) async fn begin_edit(&mut self) -> Result<(), ControlError> {
        self.require_monitor()?;
        if matches!(self.status.state, Terminated | Paused) {
            return Err(ControlError::Blocked(self.status.state));
        }
        self.interrupt(Editing).await
    }

    /// Local patch: resume, and continue a suspended task where it stopped.
    pub(super) async fn resume_task(&mut self) -> Result<(), ControlError> {
        let suspended = if self.status.state == Paused {
            self.suspended.take().filter(|s| !s.expired())
        } else {
            None
        };
        if let Err(error) = self.resume().await {
            self.suspended = suspended;
            return Err(error);
        }
        let Some(suspended) = suspended else {
            return Ok(());
        };
        if self.acquire_voice_grant().is_err() {
            return Ok(());
        }
        tracing::warn!(reason = %suspended.reason, "Resuming the paused task");
        let note = format!(
            "{} You were paused because {}. While you were paused the user may have done the step \
themselves, changed their mind or moved on to something else. Look at the screen first. If the request \
is already done, or the user now seems to be doing something unrelated, stop: reply with nothing and \
call no tool. Only if the rest of the task still clearly makes sense, carry on from where things stand; \
never start over or redo steps that are already done.",
            crate::models::brain::history::RESUME_MARK,
            suspended.reason
        );
        self.begin_turn();
        self.command_acted = false;
        self.command_origin = Some(CommandOrigin::LocalText);
        self.status.state = Running;
        self.prepare_brain(BrainInput::Text(note), None);
        Ok(())
    }

    /// Local patch: when a takeover pause should end by itself.
    pub(super) fn auto_resume_at(&self) -> Option<Instant> {
        (self.suspended.as_ref().is_some_and(|s| s.auto && !s.expired())
            && self.status.state == Paused
            && self.monitor == MonitorState::Healthy)
            .then(|| self.last_physical.unwrap_or_else(Instant::now) + AUTO_RESUME_AFTER)
    }

    /// Local patch: the user has gone idle after taking over. Resume only if
    /// they stepped back to where the task was; if they are now working in
    /// another window, leave the task paused and quiet.
    pub(super) async fn auto_resume(&mut self) {
        let mut work = self.work();
        let here = work.capture(work.capture_request.clone()).await.ok();
        let same = self.suspended.as_ref().is_some_and(|suspended| {
            suspended.window.is_some() && front_window(here.as_ref()) == suspended.window
        });
        if !same {
            tracing::warn!("The user is working elsewhere: the paused task stays paused");
            if let Some(suspended) = &mut self.suspended {
                suspended.auto = false;
            }
            return;
        }
        tracing::warn!("The user is idle again: resuming the paused task");
        if self.resume_task().await.is_err()
            && let Some(suspended) = &mut self.suspended
        {
            suspended.auto = false;
        }
    }

    pub(super) async fn resume(&mut self) -> Result<(), ControlError> {
        self.require_monitor()?;
        if self.status.state == Reviewing {
            return Err(ControlError::Blocked(Reviewing));
        }
        if matches!(self.status.state, Terminated | Paused | Editing) {
            self.authority.reactivate();
            self.progress = gate::ProgressGuard::default();
            self.status.state = Ready;
            self.listen();
            self.present().await?;
        }
        Ok(())
    }

    pub(super) async fn apply_execution_mode(
        &mut self,
        mode: ExecutionMode,
    ) -> Result<(), ControlError> {
        let stricter = mode.is_stricter_than(self.config.execution_mode);
        self.config.execution_mode = mode;
        if stricter && matches!(self.status.state, Running | Reviewing) {
            self.interrupt(Paused).await
        } else {
            if self.dialogue.as_ref().is_some_and(|brain| brain.dormant) {
                self.dialogue = None;
            }
            Ok(())
        }
    }

    /// Local patch: the one way listening is turned off or on: the pill's
    /// icon, Stop or Esc twice while idle, "stop listening", the Quick Panel
    /// and the daemon all end here. Muting also drops a turn on overheard
    /// speech that has shown nothing yet. The pill shows the muted state.
    pub(super) async fn mute(&mut self, muted: bool) {
        // Local patch: a check running behind a shown answer is dropped too,
        // so Stop or Esc twice while it runs never leaves it going.
        if muted && self.status.state == Running && (self.filler_turn || self.quiet_check) {
            let _ = self.interrupt(Ready).await;
        }
        if muted {
            self.dismiss_reply();
        }
        self.set_muted(muted).await;
        self.refresh_local_panel();
        if let Err(error) = self.present().await {
            self.report_error(error);
        }
    }

    pub(super) async fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            self.partial(String::new());
            self.speech = None;
            if self.status.state == Listening {
                self.status.state = Ready;
                if let Err(error) = self.present().await {
                    self.report_error(error);
                }
            }
        } else if self.status.state == Ready {
            self.listen();
            if self.status.state == Listening
                && let Err(error) = self.present().await
            {
                self.report_error(error);
            }
        }
    }

    pub(super) fn clear_playback(&mut self) {
        self.playback = None;
        self.playing_turn = None;
    }

    pub(super) fn cancel_work(&mut self) {
        self.active_command = None;
        self.review_observation = None;
        std::mem::take(&mut self.token).cancel();
    }

    pub(super) fn clear_turn(&mut self) {
        self.partial(String::new());
        self.repeats.reset();
        self.progress = gate::ProgressGuard::default();
        self.cancel_work();
        self.audio_queue.clear();
        self.clear_playback();
        self.hud_command = None;
        self.instant_turn = false;
        self.takeover_until = None;
        self.interjected = false;
        self.owed.clear();
        self.holding = false;
        self.media_turn = false;
        self.filler_turn = false;
        self.checking = false;
        self.quiet_check = false;
        self.queued_speech.clear();
        self.status.generation_id += 1;
    }

    pub(super) fn retire_generation(&mut self) {
        self.clear_turn();
        self.dialogue = None;
        self.speech = None;
    }

    pub(super) fn report_error(&self, error: impl std::fmt::Display) {
        tracing::warn!("Error: {error}");
        let _ = self.events.send(SessionEvent::Error(error.to_string()));
    }

    pub(super) async fn pause_with_error(&mut self, error: impl std::fmt::Display) {
        if self.pause_why.is_none() {
            self.pause_why = Some(Some(Suspension::new(format!("of an error: {error}"), false)));
        }
        self.report_error(error);
        self.record_outcome(CommandOutcome::Failed);
        let _ = self.interrupt(Paused).await;
    }

    pub(super) async fn interrupt(&mut self, state: SessionState) -> Result<(), ControlError> {
        let cause = if blocked(state) {
            ControlError::Blocked(state)
        } else {
            ModelError::Cancelled.into()
        };
        self.interrupt_with(state, cause).await
    }

    pub(super) fn status_snapshot(&mut self) -> ControlStatus {
        self.status.execution_epoch = self.authority.epoch();
        self.status.grant_owner = self.authority.owner(Instant::now().into());
        self.status.clone()
    }

    // The destination state alone cannot distinguish an explicit model
    // cancellation from a blocked desktop or a failed transport.
    pub(super) async fn interrupt_with(
        &mut self,
        state: SessionState,
        cause: ControlError,
    ) -> Result<(), ControlError> {
        // Local patch: a pause suspends a task the model was working on; a
        // stop ends it. The conversation itself is kept either way.
        let was_task = matches!(self.status.state, Running | Reviewing)
            && !self.instant_turn
            && !self.holding
            && self.dialogue.as_ref().is_some_and(|brain| !brain.dormant);
        let reviewing = self.status.state == Reviewing;
        let why = self.pause_why.take();
        let window = front_window(self.last.as_ref());
        match state {
            Paused if was_task => {
                self.taken_over = true;
                self.suspended = why.unwrap_or_else(|| {
                    Some(Suspension::new(
                        if reviewing {
                            "a confirmation was declined or could not go ahead"
                        } else {
                            "the task was paused"
                        },
                        false,
                    ))
                });
                if let Some(suspended) = &mut self.suspended {
                    suspended.window = window;
                }
                if self.suspended.as_ref().is_some_and(|s| s.auto) {
                    self.last_physical = Some(Instant::now());
                }
            }
            Listening | Ready | Terminated => {
                self.suspended = None;
                self.resumed_from = None;
            }
            _ => {}
        }
        // Local patch: keep listening while paused, so the user can say what
        // to do next.
        let microphone = if state == Paused { self.speech.take() } else { None };
        if matches!(state, Paused | Terminated | Editing) {
            tracing::warn!(from = ?self.status.state, to = ?state, cause = %cause, "Session interrupted");
            self.authority.revoke();
            self.voice_grant = None;
        }
        let leaving_running = self.status.state == Running && state == Listening;
        self.overlay.invalidate_feedback(self.status.generation_id);
        self.retire_generation();
        if microphone.is_some() {
            self.speech = microphone;
        }
        self.status.scene_revision += 1;
        self.status.state = state;
        self.status.review_id = None;
        if let Some(pending) = &self.pending {
            if let Some(lease) = pending.grant {
                self.authority.release(lease.id);
            }
            if pending.pin.is_some() {
                self.block = None;
            }
        }
        self.pending = None;
        self.status.observation_id = None;
        self.last = None;
        self.client_observation = None;
        self.shapes.clear();
        let drained = self.drain_cancelled(true, cause).await;
        self.record_outcome(if state == Terminated {
            CommandOutcome::Stopped
        } else {
            CommandOutcome::Cancelled
        });
        if drained.is_err() && state != Terminated {
            if self.authority.is_active() {
                self.authority.revoke();
            }
            self.status.state = Paused;
        }
        self.finish_command();
        // A replacement command draws Running in its cancellable capture job.
        if self.status.state != Running {
            self.present()
                .await
                .inspect_err(|error| self.report_error(error))?;
        }
        if leaving_running {
            self.takeover_until = Some(Instant::now());
        }
        drained
    }

    pub(super) async fn drain_cancelled(
        &mut self,
        flush_playback: bool,
        interrupted: ControlError,
    ) -> Result<(), ControlError> {
        // Poll cancellation while releasing. An in-flight apply may still hold
        // the backend lock that release_all_inputs needs. A hidden HUD also
        // needs its paired restore before we present the new state.
        let job = self.job.take();
        let (drained, released, flushed) = tokio::join!(
            async move {
                match job {
                    Some(job) => Some(job.await),
                    None => None,
                }
            },
            self.desktop.release_all_inputs(),
            async {
                if flush_playback && let Some(audio) = &self.audio {
                    audio.flush_playback().await?;
                }
                Ok::<_, AudioError>(())
            }
        );
        if let Some((work, completion)) = drained {
            self.record_work(&work);
            // Withdrawal suppresses the tool response, not the grant holder's outcome.
            if !matches!(completion, Completion::Observed(..)) {
                self.record_outcome(match interrupted {
                    ControlError::Blocked(Terminated) => CommandOutcome::Stopped,
                    ControlError::Model(ModelError::Cancelled) => CommandOutcome::Cancelled,
                    _ => CommandOutcome::Failed,
                });
            }
            match completion {
                Completion::Submitted(
                    mut reply,
                    approval,
                    _,
                    Ok(message @ ResultMsg::AppliedUnverified { .. }),
                ) => {
                    // The input already landed. Keep its receipt for the local
                    // caller or reviewer, but do not answer a withdrawn tool.
                    self.record_outcome(CommandOutcome::AppliedUnverified);
                    self.last = None;
                    self.client_observation = None;
                    self.status.observation_id = None;
                    reply.tool = None;
                    self.finish_step(reply, approval, Ok(message));
                }
                Completion::Admitted(mut reply, _, _)
                | Completion::Proposed(mut reply, _)
                | Completion::Submitted(mut reply, None, ..)
                | Completion::Annotated(mut reply, _, _)
                | Completion::Fed(mut reply, _) => {
                    // A withdrawn call must never receive tool feedback.
                    reply.tool = None;
                    self.finish_step(reply, None, Err(interrupted));
                }
                Completion::Rechecked(approval, _) => {
                    self.finish_review(approval, None, Err(interrupted));
                }
                Completion::Submitted(mut reply, Some(approval), ..) => {
                    reply.tool = None;
                    self.finish_review(approval, Some(reply), Err(interrupted));
                }
                Completion::Prompt(_, reply, _) => {
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(interrupted));
                    }
                }
                Completion::Observed(reply, _) => {
                    let _ = reply.send(Err(interrupted));
                }
            }
        }
        if let Err(error) = &released {
            self.record_outcome(CommandOutcome::Failed);
            self.report_error(error);
        }
        if let Err(error) = &flushed {
            self.record_outcome(CommandOutcome::Failed);
            self.report_error(error);
        }
        released?;
        flushed?;
        Ok(())
    }

    // Successful stream completion cannot upgrade a failed or unverified action.
    pub(super) fn record_outcome(&mut self, outcome: CommandOutcome) {
        fn merge(current: &mut CommandOutcome, outcome: CommandOutcome) {
            match (*current, outcome) {
                (CommandOutcome::AppliedUnverified, _) => {}
                (_, CommandOutcome::AppliedUnverified) => *current = outcome,
                (CommandOutcome::Stopped, _) => {}
                (_, CommandOutcome::Stopped) => *current = outcome,
                (CommandOutcome::Failed, _) => {}
                (_, CommandOutcome::Completed) => {}
                _ => *current = outcome,
            }
        }
        merge(&mut self.turn_outcome, outcome);
        if let Some((_, current)) = &mut self.terminal {
            merge(current, outcome);
        }
    }

    pub(super) fn begin_turn(&mut self) {
        if self.turn.is_none() {
            self.check_rounds = 0;
            self.turn = Some(Turn {
                started: Instant::now(),
                generation_id: self.status.generation_id,
                steps: Vec::new(),
            });
            self.dry_run_steps.clear();
            self.active_step = None;
            self.turn_id += 1;
            self.turn_outcome = CommandOutcome::Completed;
            self.verify_budget = work::VerifyBudget::default();
        }
    }

    pub(super) fn acquire_voice_grant(&mut self) -> Result<(), ControlError> {
        if self.voice_grant.is_none() {
            self.voice_grant = Some(
                self.authority
                    .acquire(GrantOwner::Voice, None, Instant::now().into())
                    .map_err(ControlError::Busy)?,
            );
        }
        Ok(())
    }

    pub(super) fn release_voice_grant(&mut self) {
        if let Some(lease) = self.voice_grant.take() {
            self.authority.release(lease.id);
        }
    }

    fn usage_delta(&mut self) -> crate::models::brain::Usage {
        let current = self.models.brain.usage();
        let prev = self.last_usage;
        self.last_usage = current;
        if current.input_tokens < prev.input_tokens || current.output_tokens < prev.output_tokens {
            current
        } else {
            crate::models::brain::Usage {
                input_tokens: current.input_tokens - prev.input_tokens,
                text_input_tokens: current
                    .text_input_tokens
                    .saturating_sub(prev.text_input_tokens),
                image_input_tokens: current
                    .image_input_tokens
                    .saturating_sub(prev.image_input_tokens),
                audio_input_tokens: current
                    .audio_input_tokens
                    .saturating_sub(prev.audio_input_tokens),
                cached_input_tokens: current
                    .cached_input_tokens
                    .saturating_sub(prev.cached_input_tokens),
                cached_text_input_tokens: current
                    .cached_text_input_tokens
                    .saturating_sub(prev.cached_text_input_tokens),
                cached_image_input_tokens: current
                    .cached_image_input_tokens
                    .saturating_sub(prev.cached_image_input_tokens),
                cached_audio_input_tokens: current
                    .cached_audio_input_tokens
                    .saturating_sub(prev.cached_audio_input_tokens),
                output_tokens: current.output_tokens - prev.output_tokens,
                text_output_tokens: current
                    .text_output_tokens
                    .saturating_sub(prev.text_output_tokens),
                audio_output_tokens: current
                    .audio_output_tokens
                    .saturating_sub(prev.audio_output_tokens),
                retries: current.retries.saturating_sub(prev.retries),
                images_sent: current.images_sent.saturating_sub(prev.images_sent),
                frames_skipped: current.frames_skipped.saturating_sub(prev.frames_skipped),
                rotations: current.rotations.saturating_sub(prev.rotations),
            }
        }
    }

    pub(super) fn finish_command(&mut self) {
        self.release_voice_grant();
        let turn = self.turn.take();
        self.dry_run_steps.clear();
        self.active_step = None;
        let delta = self.usage_delta();
        let bytes_avoided = std::mem::take(&mut self.bytes_avoided);
        let decider_calls_saved = std::mem::take(&mut self.decider_calls_saved);
        let has_usage = delta != crate::models::brain::Usage::default()
            || bytes_avoided != 0
            || decider_calls_saved != 0;
        if (turn.is_some() || has_usage)
            && let Some((sink, provider, model)) = self.runtime.telemetry.clone()
        {
            let timestamp_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            let session_id =
                Uuid::parse_str(&self.status.session_id).expect("owner-generated session UUID");
            let turn_id = self.turn_id;
            let state = self.status.state;
            let finished = Instant::now();
            tokio::task::spawn_blocking(move || {
                if has_usage {
                    let record = crate::telemetry::UsageRecord::from_brain_usage(
                        timestamp_ms,
                        "brain",
                        provider,
                        model,
                        delta,
                        bytes_avoided,
                        decider_calls_saved,
                    );
                    if let Err(error) = sink.record(crate::telemetry::TelemetryEvent::Usage(record))
                    {
                        tracing::warn!(%error, "Failed to record usage telemetry");
                    }
                }
                if let Some(turn) = turn {
                    let record = crate::telemetry::HistoryRecord {
                        timestamp_ms,
                        session_id,
                        generation_id: turn.generation_id,
                        turn_id,
                        state,
                        elapsed_ms: finished.duration_since(turn.started).as_millis() as u64,
                        steps: crate::telemetry::history::HistorySteps::try_from(turn.steps)
                            .expect("monotonic owner history"),
                    };
                    if let Err(error) =
                        sink.record(crate::telemetry::TelemetryEvent::History(record))
                    {
                        tracing::warn!(%error, "Failed to record history telemetry");
                    }
                }
            });
        }
        let had_command = self.command_origin.take().is_some();
        let outcome = std::mem::replace(&mut self.turn_outcome, CommandOutcome::Completed);
        if let Some((reply, outcome)) = self.terminal.take() {
            self.overlay.set_companion_outcome(outcome);
            let _ = reply.send(Ok(outcome));
        } else if had_command {
            self.overlay.set_companion_outcome(outcome);
        }
    }

    pub(super) fn record_work(&mut self, work: &Work) {
        self.decider_calls_saved += work.decider_calls_saved;
        if let Some(step) = &mut self.active_step
            && work.location.is_some()
        {
            step.location = work.location;
        }
    }

    fn push_history_step(
        &mut self,
        step: Step,
        dry_run: bool,
        result: &Result<ResultMsg, ControlError>,
    ) {
        let turn = self.turn.as_mut().expect("step belongs to an active turn");
        let offset_ms = turn.started.elapsed().as_millis() as u64;
        let (display_ref, descriptor) = step
            .location
            .map_or((0, HistoryDescriptor::NonSpatial), |p| {
                (p.display_ref, p.descriptor)
            });
        turn.steps.push(HistoryStep {
            version: HistoryVersion::V1,
            action: step.action,
            descriptor,
            display_ref,
            offset_ms,
            disposition: step_disposition(result),
            confirmed: step.confirmed,
            dry_run,
        });
    }

    pub(super) fn finalize_active_step(&mut self, result: &Result<ResultMsg, ControlError>) {
        if let Some(step) = self.active_step.take() {
            self.push_history_step(step, false, result);
        }
    }

    pub(super) fn flush_dry_run_steps(&mut self, result: &Result<ResultMsg, ControlError>) {
        for step in std::mem::take(&mut self.dry_run_steps) {
            self.push_history_step(step, true, result);
        }
    }
}

pub(super) struct Step {
    action: HistoryAction,
    pub location: Option<Location>,
    confirmed: bool,
}

impl Step {
    pub(super) fn new(update: &Update, confirmed: bool) -> Option<Self> {
        use HistoryAction as A;
        let action = match update {
            Update::Ready(Action::Move { .. }) => A::Move,
            Update::Ready(Action::Click { .. }) => A::Click,
            Update::Ready(Action::Drag { .. }) => A::Drag,
            Update::Ready(Action::Scroll { .. }) => A::Scroll,
            Update::Ready(Action::Key { .. }) => A::Key,
            Update::Ready(Action::Text(_)) => A::Text,
            Update::Ready(Action::Wait(_)) => A::Wait,
            Update::Ready(Action::Inspect { .. }) => A::Inspect,
            // Local patch: element steps show in the history as what they do.
            Update::Ready(Action::Element { action, .. }) => match action {
                super::ElementVerb::Focus => A::Focus,
                super::ElementVerb::SetValue => A::Text,
                _ => A::Click,
            },
            Update::SemanticAction { intent, .. } => match intent.to_ascii_lowercase().as_str() {
                "open_url" | "launch_app" => A::Launch,
                "focus_window" => A::Focus,
                "clipboard_paste" => A::Text,
                name if name == "click" || gate::destructive(name) => A::Click,
                _ => return None,
            },
            _ => return None,
        };
        Some(Self {
            action,
            location: None,
            confirmed,
        })
    }
}

#[derive(Clone, Copy)]
pub(in crate::control) struct Location {
    display_ref: u32,
    descriptor: HistoryDescriptor,
}

impl Location {
    pub(in crate::control) fn new(
        frame: &Observation,
        from: Option<(i32, i32)>,
        to: (i32, i32),
    ) -> Result<Self, DesktopError> {
        let mut displays: Vec<_> = frame.monitors.iter().collect();
        displays.sort_by_key(|m| (m.bounds.x, m.bounds.y, &m.id));
        let display = |(x, y)| {
            if frame.bounds.contains(x, y) {
                if displays.is_empty() {
                    return Ok((0, frame.bounds));
                }
                if let Some((index, monitor)) = displays
                    .iter()
                    .enumerate()
                    .find(|(_, m)| m.bounds.contains(x, y))
                {
                    return Ok((index as u32, monitor.bounds));
                }
            }
            Err(DesktopError::InvalidInput(
                "Target outside active displays".into(),
            ))
        };
        let (display_ref, bounds) = display(to)?;
        let point = |bounds, (x, y)| {
            let p = NormPoint::from_pixel(bounds, x, y)?;
            HistoryPoint::try_from([p.x, p.y]).map_err(|e| DesktopError::InvalidInput(e.into()))
        };
        // V1 has one display index. Points are display-local, while both
        // endpoints of a drag use the desktop union, including cross-display drags.
        let descriptor = if let Some(from) = from {
            display(from)?;
            let union = if frame.monitors.is_empty() {
                frame.bounds
            } else {
                crate::desktop::CoordinateMapper::new(frame.monitors.clone())?.bounds(None)?
            };
            HistoryDescriptor::Vector {
                from: point(union, from)?,
                to: point(union, to)?,
            }
        } else {
            HistoryDescriptor::Point(point(bounds, to)?)
        };
        Ok(Self {
            display_ref,
            descriptor,
        })
    }
}

fn step_disposition(
    result: &Result<ResultMsg, ControlError>,
) -> crate::telemetry::history::HistoryDisposition {
    use crate::telemetry::history::HistoryDisposition as D;
    match result {
        Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. })) => {
            D::Planned
        }
        Ok(ResultMsg::Executed { .. } | ResultMsg::Block(BlockOutcome::Completed { .. })) => {
            D::Executed
        }
        Ok(ResultMsg::Verified(ev)) => match ev.verdict {
            Verdict::Confirmed { .. } => D::Verified,
            Verdict::Uncertain { .. } => D::AppliedUnverified,
            Verdict::Contradicted { .. } => D::Failed,
        },
        Ok(ResultMsg::AppliedUnverified { .. }) => D::AppliedUnverified,
        Ok(ResultMsg::Nack { .. }) => D::Blocked,
        Ok(ResultMsg::Failed(_)) | Ok(ResultMsg::Block(BlockOutcome::Aborted { .. })) => D::Failed,
        Err(ControlError::Blocked(_)) => D::Blocked,
        Err(ControlError::Model(ModelError::Cancelled)) => D::Cancelled,
        Err(_) => D::Failed,
    }
}
