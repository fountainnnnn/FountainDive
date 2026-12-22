//! One in-flight operation. Only the owner polls this future, so cancellation
//! never leaves a detached task able to inject input into a later generation.
use std::future::Future;
use tokio_util::sync::CancellationToken;

use crate::{
    desktop::Primitive,
    models::{Check, Ctx, Decider, Motor, MotorGoal, OsPredicate, Verify, motor::telemetry},
};

use super::owner::session::Location;
use super::*;

/// Local patch: how long after a step's deadline the step may take to
/// report back before it is ended without its own report.
pub(super) const STEP_REPORT_GRACE: Duration = Duration::from_secs(5);

/// Local patch: what the model is told about a step that ran out of time.
pub(super) const STEP_TIMED_OUT: &str = "This step did not finish in time and was stopped. Look at the screen to see whether it happened, then carry on.";

/// Local patch: a step ends by `limit` at the latest. A step that has not
/// reported back by then is dropped and reported as out of time, like one
/// whose own deadline passed; the owner releases any held input and tells
/// the model (see `timed_out_for_model`).
pub(super) async fn bounded_step(
    step: impl Future<Output = Result<ResultMsg, ControlError>>,
    limit: Instant,
) -> Result<ResultMsg, ControlError> {
    tokio::time::timeout_at(limit, step).await.unwrap_or_else(|_| {
        tracing::warn!("step did not report back in time");
        Err(ModelError::DeadlineExceeded.into())
    })
}

/// Local patch: a step the model asked for that ran out of time is the
/// step's result for the model, so the task goes on from what is on screen.
pub(super) fn timed_out_for_model(
    result: Result<ResultMsg, ControlError>,
    for_model: bool,
) -> Result<ResultMsg, ControlError> {
    match result {
        Err(ControlError::Model(ModelError::DeadlineExceeded)) if for_model => {
            Ok(ResultMsg::Failed(STEP_TIMED_OUT.into()))
        }
        result => result,
    }
}

pub(super) struct Work {
    pub ctx: Ctx,
    pub pacing: ActionPacing,
    pub desktop: Arc<dyn DesktopBackend>,
    pub verify: Arc<dyn Verify>,
    pub motor: Arc<dyn Motor>,
    pub decider: Arc<dyn Decider>,
    pub decider_calls_saved: u64,
    pub continuous: bool,
    pub marker: Option<OverlayShape>,
    pub location: Option<Location>,
    pub overlay: Arc<dyn Overlay>,
    pub capture_request: CaptureRequest,
    /// Client captures return to their own slot and never become Brain feedback.
    pub client_frame: bool,
    pub last: Option<Observation>,
    /// Local patch: how to take the next post-action frame. `after` consumes it.
    pub settle: Option<super::settle::Plan>,
    /// Local patch: what that settling observed.
    pub settled: Option<super::settle::Settled>,
    /// Local patch: the finished step's effect, for the model's tool result.
    pub effect: Option<super::settle::StepEffect>,
    /// Local patch: the background capture stream, when switched on.
    pub stream: Option<Arc<super::stream::CaptureStream>>,
    /// Local patch: build element lists for frames the model will see.
    pub elements: bool,
}

// A sequence of inconclusive tool results must not drive an unbounded
// re-plan / re-apply loop, even if the model varies its proposed coordinates.
#[derive(Default)]
pub(super) struct VerifyBudget {
    misses: u8,
}

impl VerifyBudget {
    pub fn exhausted(&mut self, result: &Result<ResultMsg, ControlError>) -> bool {
        match result {
            Ok(ResultMsg::Verified(Evidence {
                verdict: Verdict::Confirmed { .. },
                ..
            })) => self.misses = 0,
            Ok(ResultMsg::Verified(_) | ResultMsg::AppliedUnverified { .. }) => self.misses += 1,
            _ => return false,
        }
        // Local patch: was 3. With OS-only verification every click is
        // "unverified", so three steps ended any real task. Still bounded.
        self.misses >= 60
    }
}

impl Work {
    // A short advisory call may expire independently of the enclosing action.
    pub(super) async fn decide<T>(
        &self,
        start: impl FnOnce(&dyn Decider, Ctx) -> crate::models::decider::Decision<T>,
    ) -> Result<T, ModelError> {
        let deadline = self
            .ctx
            .deadline
            .min(Instant::now() + Duration::from_millis(2500));
        let token = self.ctx.cancellation_token.child_token();
        let _cancel = token.clone().drop_guard();
        let ctx = Ctx {
            deadline,
            cancellation_token: token,
            ..self.ctx.clone()
        };
        tokio::select! {
            biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(ModelError::DeadlineExceeded),
            result = start(self.decider.as_ref(), ctx) => result,
        }
    }

    pub async fn wait<T, E: Into<ControlError>>(
        &self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, ControlError> {
        tokio::select! {
            biased;
            _ = self.ctx.cancellation_token.cancelled() => Err(ModelError::Cancelled.into()),
            _ = tokio::time::sleep_until(self.ctx.deadline) => {
                self.ctx.cancellation_token.cancel();
                Err(ModelError::DeadlineExceeded.into())
            }
            result = future => result.map_err(Into::into),
        }
    }

    pub(super) async fn capture_raw(
        &self,
        request: CaptureRequest,
        stop: Option<&CancellationToken>,
    ) -> Result<Observation, ControlError> {
        if stop.is_some_and(CancellationToken::is_cancelled)
            || self.ctx.cancellation_token.is_cancelled()
        {
            return Err(ModelError::Cancelled.into());
        }
        if Instant::now() >= self.ctx.deadline {
            self.ctx.cancellation_token.cancel();
            return Err(ModelError::DeadlineExceeded.into());
        }
        let observe = async {
            self.wait(self.overlay.hide_for_capture()).await?;
            self.wait(self.desktop.observe(request)).await
        };
        let result = match stop {
            Some(local) => tokio::select! {
                biased;
                _ = local.cancelled() => Err(ModelError::Cancelled.into()),
                frame = observe => frame,
            },
            None => observe.await,
        };
        // Local playback completion must drain restoration without cancelling the command.
        let restored = self.overlay.restore_after_capture().await;
        match result {
            Ok(observation) => {
                restored?;
                Ok(observation)
            }
            Err(ControlError::Model(ModelError::Cancelled))
                if stop.is_some_and(CancellationToken::is_cancelled)
                    && !self.ctx.cancellation_token.is_cancelled() =>
            {
                restored?;
                Err(ModelError::Cancelled.into())
            }
            Err(err) => Err(err),
        }
    }

    pub async fn release_all(&self) -> Result<(), ControlError> {
        let started = Instant::now();
        let result = self.desktop.release_all_inputs().await;
        telemetry::record_release(started.elapsed());
        Ok(result?)
    }

    pub async fn capture(&mut self, request: CaptureRequest) -> Result<Observation, ControlError> {
        let observation = self.capture_raw(request.clone(), None).await?;
        self.capture_request = request;
        self.last = Some(observation.clone());
        Ok(observation)
    }

    pub async fn before(&mut self) -> Result<Observation, ControlError> {
        match &self.last {
            Some(value) => Ok(value.clone()),
            None => self.capture(self.capture_request.clone()).await,
        }
    }

    // A failed refresh after an input cannot leave its original frame current.
    pub async fn after(&mut self, receipt: Receipt) -> Result<Observation, ResultMsg> {
        self.last = None;
        self.settle()
            .await
            .map_err(|err| ResultMsg::AppliedUnverified {
                receipt,
                reason: format!("Action executed. Capture failed: {err}"),
            })
    }

    /// Local patch: capture the post-action frame once the action's effect
    /// had a chance to appear. Without a plan this is one capture, as before.
    /// With one, keep capturing (bounded by the plan) until the screen differs
    /// from the reference and, where the plan asks, two frames in a row agree.
    pub(super) async fn settle(&mut self) -> Result<Observation, ControlError> {
        use crate::frame::{FrameSignature, changed};
        let plan = self.settle.take();
        // Local patch: with the capture stream running, settle on its frames.
        if let Some(plan) = &plan
            && let Some(result) = self.settle_on_stream(plan.clone()).await
        {
            return result;
        }
        let request = self.capture_request.clone();
        let started = Instant::now();
        let mut frame = self.capture(request.clone()).await?;
        let Some(plan) = plan else {
            return Ok(frame);
        };
        let change_limit = plan.expect.change_limit(plan.limit);
        let limit = plan.expect.limit(plan.limit);
        let needs_stable = plan.expect.needs_stable();
        let reference_sig = FrameSignature::new(&plan.reference.frame);
        let mut sig = FrameSignature::new(&frame.frame);
        let mut moved = changed(&plan.reference, &reference_sig, &frame, &sig);
        let mut stable = false;
        let mut captures = 1;
        let mut checks = moved.then_some(0);
        // Local patch: a small animation in one place ends the wait sooner.
        let mut in_place = super::settle::InPlace::default();
        let mut animating = false;
        loop {
            let elapsed = started.elapsed();
            let limit = if animating {
                limit.min(super::settle::ANIMATION_LIMIT)
            } else {
                limit
            };
            let done = if moved {
                !needs_stable || stable || elapsed >= limit
            } else {
                elapsed >= change_limit
            };
            if done {
                break;
            }
            let until = if moved { limit } else { change_limit };
            let gap = super::settle::poll_gap(captures, checks).min(until.saturating_sub(elapsed));
            self.wait(async {
                tokio::time::sleep(gap).await;
                Ok::<_, ModelError>(())
            })
            .await?;
            let next = self.capture(request.clone()).await?;
            let next_sig = FrameSignature::new(&next.frame);
            if let Some(count) = checks.as_mut() {
                stable = !changed(&frame, &sig, &next, &next_sig);
                // Local patch: scrolling keeps its full bound; a scroll
                // animation repaints the same area by design.
                animating = !stable
                    && plan.expect == super::settle::Expect::Visible
                    && in_place.observe(sig.changed_cells(&next_sig));
                *count += 1;
            } else if changed(&plan.reference, &reference_sig, &next, &next_sig) {
                moved = true;
                checks = Some(0);
            }
            frame = next;
            sig = next_sig;
            captures += 1;
        }
        let settled = super::settle::Settled {
            changed: moved,
            still_changing: moved && needs_stable && !stable,
            waited: started.elapsed(),
            captures,
        };
        tracing::debug!(
            expect = ?plan.expect,
            changed = settled.changed,
            still_changing = settled.still_changing,
            animating,
            waited_ms = settled.waited.as_millis() as u64,
            captures,
            "post-action frame"
        );
        self.settled = Some(settled);
        Ok(frame)
    }

    /// Local patch: a long wait ends early once the screen has changed and
    /// then held still (see [`super::settle::WaitWatch`]); a screen that does
    /// not change, or never stops changing, gets the whole wait. Every wait in
    /// one day's runs was for a page to load (seven of 3 s, two of 3.5 s
    /// inside blocks), and pages often finished well before.
    async fn wait_for_screen(&mut self, until: Instant) -> Result<(), ControlError> {
        use crate::frame::{FrameSignature, changed};
        let started = Instant::now();
        let total = until.saturating_duration_since(started);
        let gap = super::settle::WaitWatch::gap(total);
        // The screen the model last saw, so a change since then counts.
        let mut previous = match self.last.clone() {
            Some(frame) => frame,
            None => self.capture_raw(self.capture_request.clone(), None).await?,
        };
        let mut previous_sig = FrameSignature::new(&previous.frame);
        let mut watch = super::settle::WaitWatch::default();
        loop {
            let now = Instant::now();
            if now >= until {
                break;
            }
            self.wait(async {
                tokio::time::sleep(gap.min(until - now)).await;
                Ok::<_, ModelError>(())
            })
            .await?;
            if Instant::now() >= until {
                break;
            }
            let next = self.capture_raw(self.capture_request.clone(), None).await?;
            let next_sig = FrameSignature::new(&next.frame);
            let moved = changed(&previous, &previous_sig, &next, &next_sig);
            if watch.observe(moved, started.elapsed()) {
                tracing::debug!(
                    asked_ms = total.as_millis() as u64,
                    waited_ms = started.elapsed().as_millis() as u64,
                    "wait ended once the screen held still"
                );
                self.last = Some(next);
                return Ok(());
            }
            previous = next;
            previous_sig = next_sig;
        }
        Ok(())
    }

    pub(super) async fn apply_now(
        &self,
        id: u64,
        primitive: Primitive,
    ) -> Result<Receipt, ControlError> {
        if self.ctx.cancellation_token.is_cancelled() {
            return Err(DesktopError::Cancelled.into());
        }
        if self
            .ctx
            .execution_mode
            .is_stricter_than(ExecutionMode::StepConfirm)
        {
            return Err(ControlError::InvalidRequest(
                "Desktop input disabled".into(),
            ));
        }
        self.wait(self.desktop.apply_paced(
            id,
            primitive,
            self.pacing,
            self.ctx.cancellation_token.clone(),
        ))
        .await
    }

    pub(super) fn record_pointer(
        &mut self,
        frame: &Observation,
        from: Option<NormPoint>,
        to: NormPoint,
    ) -> Result<(), DesktopError> {
        self.location = Some(Location::new(
            frame,
            from.map(|point| point.to_pixel(frame.bounds)).transpose()?,
            to.to_pixel(frame.bounds)?,
        )?);
        Ok(())
    }

    pub async fn apply(
        &mut self,
        frame: &Observation,
        primitive: Primitive,
    ) -> Result<Receipt, ControlError> {
        match primitive {
            Primitive::Move { point }
            | Primitive::Click { point, .. }
            | Primitive::Scroll { target: point, .. } => self.record_pointer(frame, None, point)?,
            Primitive::Drag { from, to, .. } => self.record_pointer(frame, Some(from), to)?,
            _ => {}
        }
        // Even a backend returning immediately must give pending takeover events
        // a chance to preempt the next primitive in a burst.
        tokio::task::yield_now().await;
        self.apply_now(frame.observation_id, primitive).await
    }

    /// Local patch: freehand drawing. Each stroke presses the left button at
    /// its first point, glides through the rest and releases at the last.
    /// The button is let go again if a stroke stops part way.
    async fn draw_strokes(
        &mut self,
        frame: &Observation,
        target: &str,
    ) -> Result<Receipt, ControlError> {
        let strokes = super::validation::strokes(target)?;
        // Each point is one glide of at most about 0.22 s, plus the holds at
        // each press and release; a step that cannot finish before its
        // deadline is refused before the button goes down.
        let points: usize = strokes.iter().map(Vec::len).sum();
        let needed = Duration::from_millis(230 * points as u64 + 250 * strokes.len() as u64);
        if Instant::now() + needed > self.ctx.deadline {
            return Err(ControlError::InvalidRequest(
                "These strokes take longer than one step allows; draw them in several calls".into(),
            ));
        }
        let started_at = Instant::now();
        let button = MouseButton::Left;
        let pause = |ms| async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            Ok::<_, ModelError>(())
        };
        for stroke in strokes {
            let mut points = stroke.into_iter();
            let Some(first) = points.next() else { continue };
            self.apply(frame, Primitive::Move { point: first }).await?;
            self.apply(frame, Primitive::Press { button }).await?;
            let drawn = async {
                // Apps such as Freeform ignore a drag that moves the instant
                // the button goes down.
                self.wait(pause(120)).await?;
                for point in points {
                    self.apply(frame, Primitive::Move { point }).await?;
                }
                self.wait(pause(80)).await
            }
            .await;
            let released = self.apply(frame, Primitive::Release { button }).await;
            drawn?;
            released?;
        }
        Ok(Receipt {
            observation_id: frame.observation_id,
            started_at,
            completed_at: Instant::now(),
        })
    }

    pub(super) async fn resolve(
        &self,
        update: &Update,
        frame: &Observation,
        source: Rect,
    ) -> Result<ResolvedAction, ControlError> {
        let step = match update {
            Update::Ready(Action::Move { target }) => {
                ResolvedStep::Move(self.locate(frame, source, target).await?)
            }
            Update::Ready(Action::Click {
                target,
                button,
                count,
            }) => ResolvedStep::Click {
                target: self.locate(frame, source, target).await?,
                button: *button,
                count: *count,
            },
            Update::Ready(Action::Scroll { target, delta }) => ResolvedStep::Scroll {
                target: self.locate(frame, source, target).await?,
                delta: *delta,
            },
            Update::Ready(Action::Drag { from, to }) => ResolvedStep::Drag {
                from: self.locate(frame, source, from).await?,
                to: self.locate(frame, source, to).await?,
            },
            Update::Ready(Action::Key { chord }) => ResolvedStep::Key {
                chord: chord.clone(),
            },
            Update::Ready(Action::Text(text)) => ResolvedStep::Text(text.clone()),
            Update::SemanticAction { intent, target, .. } => {
                match intent.to_ascii_lowercase().as_str() {
                    "open_url" => ResolvedStep::OpenUrl(target.clone()),
                    "launch_app" => ResolvedStep::LaunchApp(target.clone()),
                    "focus_window" => ResolvedStep::FocusWindow(target.clone()),
                    "clipboard_paste" if target.is_empty() => ResolvedStep::Key {
                        chord: self.desktop.paste_chord(),
                    },
                    "clipboard_paste" => ResolvedStep::Text(target.clone()),
                    // Local patch: scripted shortcuts and freehand strokes need
                    // no located target; the executor runs them from the
                    // update itself.
                    name if native::SCRIPT_INTENTS.contains(&name) || name == "draw_strokes" => {
                        ResolvedStep::Wait(Duration::ZERO)
                    }
                    name if name == "click" || gate::destructive(name) => ResolvedStep::Click {
                        target: self
                            .locate(frame, source, &Target::Query(target.clone()))
                            .await?,
                        button: MouseButton::Left,
                        count: 1,
                    },
                    _ => {
                        return Err(ControlError::InvalidRequest(
                            "Unsupported semantic action".into(),
                        ));
                    }
                }
            }
            // Local patch: an element step is shown on the element itself.
            Update::Ready(Action::Element {
                element: Some(element),
                action,
                ..
            }) => super::element::resolved(element, *action),
            Update::Block(_) => {
                return Err(ControlError::InvalidRequest(
                    "Action block resolution pending scheduler integration".into(),
                ));
            }
            _ => {
                return Err(ControlError::InvalidRequest(
                    "Unsupported desktop action".into(),
                ));
            }
        };
        Ok(ResolvedAction {
            observation_id: frame.observation_id,
            bounds: frame.bounds,
            step,
        })
    }

    async fn drive_fresh(
        &mut self,
        before: &mut Observation,
        goal: MotorGoal,
        pin: Option<&ResolvedAction>,
    ) -> Result<Result<(Receipt, Option<Rect>), String>, ControlError> {
        if self.continuous
            && motion::needs_continuous_samples(&goal)
            && before.captured_at.elapsed() >= motion::FRAME_PERIOD
        {
            let fresh = self.capture(self.capture_request.clone()).await?;
            if pin.is_some()
                && let Gate::Block(reason) = gate::recheck(before, &fresh)
            {
                return Ok(Err(reason));
            }
            *before = fresh;
        }
        if let Some(pin) = pin {
            let point = |(x, y)| NormPoint::from_pixel(before.bounds, x, y);
            let primitive = match pin.step {
                ResolvedStep::Move(target) => Primitive::Move {
                    point: point(target.point)?,
                },
                ResolvedStep::Click {
                    target,
                    button,
                    count,
                } => Primitive::Click {
                    point: point(target.point)?,
                    button,
                    count,
                },
                ResolvedStep::Scroll { target, delta } => Primitive::Scroll {
                    target: point(target.point)?,
                    delta,
                },
                ResolvedStep::Drag { from, to } => Primitive::Drag {
                    from: point(from.point)?,
                    to: point(to.point)?,
                    button: MouseButton::Left,
                },
                _ => return Ok(Err("Missing reviewed coordinates".into())),
            };
            let roi = match pin.step {
                ResolvedStep::Click { target, .. } | ResolvedStep::Scroll { target, .. } => {
                    motion::target_roi(before.bounds, target, None)
                }
                ResolvedStep::Drag { from, to } => {
                    motion::target_roi(before.bounds, from, Some(to))
                }
                _ => None,
            };
            let receipt = self.apply(before, primitive).await?;
            return Ok(Ok((receipt, roi)));
        }
        self.drive(before, goal).await.map(Ok)
    }

    pub async fn execute(
        &mut self,
        update: Update,
        instant: bool,
        pin: Option<&ResolvedAction>,
    ) -> Result<ResultMsg, ControlError> {
        telemetry::scope_motion(self.execute_inner(update, instant, pin)).await
    }

    async fn execute_inner(
        &mut self,
        update: Update,
        instant: bool,
        pin: Option<&ResolvedAction>,
    ) -> Result<ResultMsg, ControlError> {
        if self.ctx.cancellation_token.is_cancelled() {
            return Err(ModelError::Cancelled.into());
        }
        if let Update::Ready(Action::Wait(delay)) = update {
            let started_at = Instant::now();
            let until = started_at
                .checked_add(delay)
                .ok_or_else(|| ControlError::InvalidRequest("Invalid wait".into()))?;
            if delay >= super::settle::EARLY_WAIT_MIN && !instant {
                self.wait_for_screen(until).await?;
            } else {
                self.wait(async {
                    tokio::time::sleep_until(until).await;
                    Ok::<_, ModelError>(())
                })
                .await?;
            }
            let observation_id = self
                .last
                .as_ref()
                .map(|o| o.observation_id)
                .unwrap_or_default();
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                },
                None,
            ));
        }
        if matches!(update, Update::Ready(Action::Inspect { target: None })) {
            let started_at = Instant::now();
            let observation_id = self
                .capture(self.capture_request.clone())
                .await?
                .observation_id;
            return Ok(executed(
                Receipt {
                    observation_id,
                    started_at,
                    completed_at: Instant::now(),
                },
                None,
            ));
        }
        if gate::acts_on_desktop(&update) {
            let permitted = if pin.is_some() {
                ExecutionMode::StepConfirm
            } else {
                ExecutionMode::Standard
            };
            if self.ctx.execution_mode.is_stricter_than(permitted) {
                return Ok(ResultMsg::Failed(
                    "Desktop input not authorized in this mode".into(),
                ));
            }
        }
        let mut before = if instant && matches!(update, Update::Ready(Action::Key { .. })) {
            let fresh = if pin.is_some() {
                self.before().await?
            } else {
                self.capture(self.capture_request.clone()).await?
            };
            if !instant::is_browser(fresh.active_window.as_ref()) {
                return Ok(ResultMsg::Failed(
                    "Focused window is no longer a browser".into(),
                ));
            }
            fresh
        } else {
            self.before().await?
        };
        let id = before.observation_id;
        let started_at = Instant::now();
        let mut predicate = None;
        let mut grounded = false;
        let mut effect = String::new();
        let (receipt, target_roi) = match update {
            Update::SemanticAction {
                intent,
                target,
                expected_effect,
            } => {
                effect = expected_effect;
                match intent.to_ascii_lowercase().as_str() {
                    "clipboard_paste" => {
                        let primitive = if target.is_empty() {
                            Primitive::Key {
                                chord: self.desktop.paste_chord(),
                            }
                        } else {
                            Primitive::Text(target)
                        };
                        (self.apply(&before, primitive).await?, None)
                    }
                    "focus_window" if native::focused(&before, &target) => {
                        // Local patch: nothing happened, so no new frame is needed.
                        self.settle = None;
                        return Ok(ResultMsg::Verified(Evidence {
                            observation_id: id,
                            verdict: Verdict::Confirmed {
                                reason: "Window already focused".into(),
                            },
                            elapsed: started_at.elapsed(),
                        }));
                    }
                    name @ ("open_url" | "launch_app" | "focus_window") => {
                        self.wait(native::launch(name, &target)).await?;
                        if name == "focus_window" {
                            predicate = Some(OsPredicate::WindowTitleContains(target));
                        }
                        let receipt = Receipt {
                            observation_id: id,
                            started_at,
                            completed_at: Instant::now(),
                        };
                        (receipt, None)
                    }
                    "draw_strokes" => (self.draw_strokes(&before, &target).await?, None),
                    "watch_video" => {
                        // Local patch: watching changes nothing on screen. The
                        // run ends a little before the step deadline so its
                        // own clear message, not a timeout, comes back.
                        self.settle = None;
                        let app = before.active_window.as_ref().and_then(|w| w.app.clone());
                        let deadline = self
                            .ctx
                            .deadline
                            .checked_sub(Duration::from_secs(5))
                            .unwrap_or(self.ctx.deadline);
                        let outcome = self
                            .wait(async {
                                Ok::<_, ControlError>(
                                    crate::video::watch(&target, app.as_deref(), deadline).await,
                                )
                            })
                            .await?;
                        return Ok(match outcome {
                            Ok(text) => ResultMsg::Verified(Evidence {
                                observation_id: id,
                                verdict: Verdict::Confirmed { reason: text },
                                elapsed: started_at.elapsed(),
                            }),
                            Err(reason) => ResultMsg::Failed(reason),
                        });
                    }
                    name if native::SCRIPT_INTENTS.contains(&name) => {
                        if matches!(name, "read_url" | "read_screen") {
                            // Local patch: reading changes nothing on screen.
                            self.settle = None;
                        }
                        // Local patch: never put a "wants to control" prompt
                        // in front of the user mid-task.
                        if let Some(reason) = self.wait(async {
                            Ok::<_, ControlError>(super::automation::blocked(name, &target).await)
                        })
                        .await?
                        {
                            self.settle = None;
                            return Ok(ResultMsg::Failed(reason));
                        }
                        let (ok, output) = self.wait(native::script(name, &target)).await?;
                        tracing::debug!(intent = name, ok, chars = output.len(), "script finished");
                        return Ok(if ok {
                            ResultMsg::Verified(Evidence {
                                observation_id: id,
                                verdict: Verdict::Confirmed { reason: output },
                                elapsed: started_at.elapsed(),
                            })
                        } else {
                            ResultMsg::Failed(output)
                        });
                    }
                    name if name == "click" || gate::destructive(name) => {
                        let query = if target.trim().is_empty() {
                            intent
                        } else {
                            target
                        };
                        let goal = motion::goal(Action::Click {
                            target: Target::Query(query),
                            button: MouseButton::Left,
                            count: 1,
                        })?;
                        grounded = true;
                        match self.drive_fresh(&mut before, goal, pin).await? {
                            Ok(result) => result,
                            Err(reason) => return Ok(ResultMsg::Failed(reason)),
                        }
                    }
                    _ => return Ok(ResultMsg::Failed("Unsupported semantic action".into())),
                }
            }
            Update::Ready(Action::Key { chord }) => {
                (self.apply(&before, Primitive::Key { chord }).await?, None)
            }
            Update::Ready(Action::Text(text)) => {
                (self.apply(&before, Primitive::Text(text)).await?, None)
            }
            Update::Ready(Action::Scroll {
                target: Target::Point(target),
                delta,
            }) if instant && pin.is_none() => (
                self.apply(&before, Primitive::Scroll { target, delta })
                    .await?,
                None,
            ),
            // Local patch: a numbered element, checked again before acting.
            Update::Ready(Action::Element {
                action,
                text,
                element,
                ..
            }) => match self.element_step(&before, action, text, element).await? {
                Ok(receipt) => (receipt, None),
                Err(refused) => return Ok(refused),
            },
            Update::Ready(action) => {
                effect = match &action {
                    Action::Click { .. } => "The requested target was clicked.",
                    Action::Drag { .. } => "The item moved to its destination.",
                    Action::Scroll { .. } => "The target scrolled.",
                    _ => "",
                }
                .into();
                grounded = true;
                match self
                    .drive_fresh(&mut before, motion::goal(action)?, pin)
                    .await?
                {
                    Ok(result) => result,
                    Err(reason) => return Ok(ResultMsg::Failed(reason)),
                }
            }
            Update::Block(_) => {
                return Ok(ResultMsg::Failed(
                    "Action block execution pending scheduler integration".into(),
                ));
            }
            _ => return Ok(ResultMsg::Failed("Unsupported action".into())),
        };
        if instant || effect.is_empty() {
            let grounding =
                grounded.then(|| receipt.started_at.saturating_duration_since(started_at));
            return Ok(executed(receipt, grounding));
        }
        let after = match self.after(receipt).await {
            Ok(frame) => frame,
            Err(failure) => return Ok(failure),
        };
        let observation_id = after.observation_id;
        let check = Check {
            target_roi,
            before,
            after,
            expected_effect: effect,
            predicate,
            stop_condition: None,
        };
        let verdict = if let Some(OsPredicate::WindowTitleContains(target)) = &check.predicate
            && native::focused(&check.after, target)
        {
            Verdict::Confirmed {
                reason: "Window focused".into(),
            }
        } else {
            match self.wait(self.verify.assess(self.ctx.clone(), check)).await {
                Ok(verdict) => verdict,
                Err(error) => {
                    return Ok(ResultMsg::AppliedUnverified {
                        receipt,
                        reason: format!("Action executed. Verification failed: {error}"),
                    });
                }
            }
        };
        Ok(ResultMsg::Verified(Evidence {
            observation_id,
            verdict,
            elapsed: started_at.elapsed(),
        }))
    }
}

pub(super) fn executed(receipt: Receipt, grounding: Option<Duration>) -> ResultMsg {
    ResultMsg::Executed {
        timings: Timings {
            queued: Duration::ZERO,
            grounding,
            execution: receipt.completed_at.duration_since(receipt.started_at),
        },
        receipt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local patch: a step that never reports back (the logged launch that
    /// never returned) still ends by its limit, and the model is told.
    #[tokio::test(start_paused = true)]
    async fn a_step_that_never_reports_back_ends_in_time_and_the_model_is_told() {
        let limit = Instant::now() + Duration::from_secs(65);
        let never = std::future::pending::<Result<ResultMsg, ControlError>>();
        let result = bounded_step(never, limit).await;
        assert!(Instant::now() >= limit);
        assert!(matches!(result, Err(ControlError::Model(ModelError::DeadlineExceeded))));
        // A step the model asked for: its result says what happened.
        match timed_out_for_model(result, true) {
            Ok(ResultMsg::Failed(reason)) => assert_eq!(reason, STEP_TIMED_OUT),
            other => panic!("{other:?}"),
        }
        // Anything else keeps the error as it was.
        let local = timed_out_for_model(Err(ModelError::DeadlineExceeded.into()), false);
        assert!(matches!(local, Err(ControlError::Model(ModelError::DeadlineExceeded))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_that_reports_back_keeps_its_own_result() {
        let limit = Instant::now() + Duration::from_secs(65);
        let done = async { Ok(ResultMsg::Failed("no such app".into())) };
        let result = timed_out_for_model(bounded_step(done, limit).await, true);
        assert!(matches!(result, Ok(ResultMsg::Failed(reason)) if reason == "no such app"));
        let other = timed_out_for_model(Err(ControlError::InvalidRequest("bad".into())), true);
        assert!(matches!(other, Err(ControlError::InvalidRequest(_))));
    }
}
