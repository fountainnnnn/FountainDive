//! Local patch: actions on numbered accessibility elements.
//!
//! The model names an element by its number in the list that came with its
//! screenshot. The owner binds that number to the listed element before
//! admission, so the safety gate and the send check see the element's real
//! role and label ("button \"Send\""), never words chosen by the model. Just
//! before acting, the element is read again; if it is gone, renamed or has
//! moved, the step is refused and a fresh screenshot goes back to the model.
//! A native action that the element does not support falls back to a real
//! click (or typing) at its current centre.
use std::sync::Arc;

use super::*;
use crate::desktop::{
    Primitive,
    elements::{self, Element, ElementCall, ElementCallOutcome, ElementLimits, ElementTable},
};

/// Whether element lists are built at all. `FOUNTAINDIVE_ELEMENTS=off`
/// turns them off, for comparing runs with and without them.
pub(super) fn enabled() -> bool {
    !std::env::var("FOUNTAINDIVE_ELEMENTS")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"))
}

/// Fill in the listed element of an element step from the list the model saw.
pub(super) fn bind(update: &mut Update, table: Option<&ElementTable>) -> Result<(), String> {
    let Update::Ready(Action::Element {
        number, element, ..
    }) = update
    else {
        return Ok(());
    };
    let Some(table) = table.filter(|table| table.usable()) else {
        return Err(format!(
            "Not done: no element list goes with the current screen, so #{number} means nothing. Use coordinates."
        ));
    };
    let Some(found) = table.get(*number) else {
        return Err(format!(
            "Not done: the current element list has no #{number}. Pick a listed number or use coordinates."
        ));
    };
    *element = Some(Box::new(found.clone()));
    Ok(())
}

/// The bound element of an element step.
pub(super) fn bound(update: &Update) -> Option<(&Element, ElementVerb, Option<&str>)> {
    match update {
        Update::Ready(Action::Element {
            element: Some(element),
            action,
            text,
            ..
        }) => Some((element, *action, text.as_deref())),
        _ => None,
    }
}

/// Plain words for the send check and the review card:
/// `press the button "Send"`.
pub(super) fn describe(update: &Update) -> Option<String> {
    let (element, verb, text) = bound(update)?;
    Some(match (verb, text) {
        (ElementVerb::SetValue, Some(text)) => {
            let shown: String = text.chars().take(80).collect();
            format!("type {shown:?} into the {}", element.describe())
        }
        _ => format!("{} the {}", verb.name(), element.describe()),
    })
}

/// Roles that take typed text.
fn takes_text(element: &Element) -> bool {
    matches!(
        element.role.as_str(),
        "text field" | "search field" | "combo box" | "text area" | "date field"
    )
}

/// Where a review or dry run shows the step: the element itself.
pub(super) fn resolved(element: &Element, verb: ElementVerb) -> ResolvedStep {
    let target = ResolvedTarget {
        point: element.centre(),
        bounds: Some(element.frame),
    };
    let (button, count) = match verb {
        ElementVerb::DoubleClick => (MouseButton::Left, 2),
        ElementVerb::RightClick => (MouseButton::Right, 1),
        _ => (MouseButton::Left, 1),
    };
    ResolvedStep::Click {
        target,
        button,
        count,
    }
}

impl super::work::Work {
    /// Build the element list for the frame the model will see next, within
    /// the time budget. A desktop without accessibility, a hung app or a
    /// cancelled step leaves the frame without a list.
    pub(super) async fn label_frame(&self) {
        if !self.elements {
            return;
        }
        let Some(frame) = &self.last else {
            return;
        };
        if elements::for_frame(&frame.frame).is_some() {
            return;
        }
        let limits = ElementLimits::default();
        let started = Instant::now();
        let build = async {
            Ok::<_, ControlError>(
                tokio::time::timeout(
                    limits.budget + Duration::from_millis(100),
                    self.desktop.element_table(limits),
                )
                .await
                .ok()
                .flatten(),
            )
        };
        let Ok(Some(mut table)) = self.wait(build).await else {
            return;
        };
        let collected = table.elements.len();
        table.fit(frame.bounds);
        tracing::debug!(
            app = %table.app,
            collected,
            listed = table.elements.len(),
            partial = table.partial,
            walk_ms = table.built_in.as_millis() as u64,
            total_ms = started.elapsed().as_millis() as u64,
            "element list"
        );
        elements::label(&frame.frame, Arc::new(table));
    }

    /// Run one element step. `Err` carries a finished result that is not an
    /// executed action (a refusal).
    pub(super) async fn element_step(
        &mut self,
        before: &Observation,
        verb: ElementVerb,
        text: Option<String>,
        recorded: Option<Box<Element>>,
    ) -> Result<Result<Receipt, ResultMsg>, ControlError> {
        let Some(recorded) = recorded else {
            return Ok(Err(ResultMsg::Failed(
                "Not done: the element number was not resolved. Use a number from the current element list."
                    .into(),
            )));
        };
        if verb == ElementVerb::SetValue && text.as_deref().is_none_or(str::is_empty) {
            return Ok(Err(ResultMsg::Failed("set_value needs text".into())));
        }
        let live = self
            .wait(self.desktop.element_now((*recorded).clone()))
            .await?;
        if let Some(reason) = elements::stale_reason(&recorded, live.as_ref()) {
            // Nothing was done. Show the model the screen as it is now, with
            // a fresh list, so it can choose again.
            self.settle = None;
            self.capture(self.capture_request.clone()).await?;
            return Ok(Err(ResultMsg::Failed(reason)));
        }
        let live = live.expect("checked by stale_reason");
        let (x, y) = live.centre();
        let Ok(point) = NormPoint::from_pixel(before.bounds, x, y) else {
            return Ok(Err(ResultMsg::Failed(format!(
                "Not done: element #{} is outside the captured screen.",
                recorded.number
            ))));
        };
        if verb == ElementVerb::SetValue && !takes_text(&live) {
            return Ok(Err(ResultMsg::Failed(format!(
                "Not done: element #{} ({}) does not take text.",
                recorded.number,
                live.describe()
            ))));
        }
        self.record_pointer(before, None, point)?;
        let started_at = Instant::now();
        let native = match verb {
            ElementVerb::Press => Some(ElementCall::Press),
            ElementVerb::RightClick => Some(ElementCall::ShowMenu),
            ElementVerb::Focus => Some(ElementCall::Focus),
            ElementVerb::SetValue => Some(ElementCall::SetValue(text.clone().unwrap_or_default())),
            ElementVerb::DoubleClick => None,
        };
        let outcome = match native {
            Some(call) => {
                self.ready_for_input().await?;
                self.wait(self.desktop.element_call(live.clone(), call)).await?
            }
            None => ElementCallOutcome::Unsupported,
        };
        let id = before.observation_id;
        match outcome {
            // An unanswered action may still be happening: never repeat it
            // another way.
            ElementCallOutcome::Done | ElementCallOutcome::Unconfirmed => {
                tracing::debug!(?verb, ?outcome, role = %live.role, "element action");
                Ok(Ok(Receipt {
                    observation_id: id,
                    started_at,
                    completed_at: Instant::now(),
                }))
            }
            ElementCallOutcome::Unsupported => {
                tracing::debug!(?verb, role = %live.role, "element action by pointer");
                let click = |button, count| Primitive::Click {
                    point,
                    button,
                    count,
                };
                let receipt = match verb {
                    ElementVerb::Press | ElementVerb::Focus => {
                        self.apply(before, click(MouseButton::Left, 1)).await?
                    }
                    ElementVerb::DoubleClick => {
                        self.apply(before, click(MouseButton::Left, 2)).await?
                    }
                    ElementVerb::RightClick => {
                        self.apply(before, click(MouseButton::Right, 1)).await?
                    }
                    ElementVerb::SetValue => {
                        // Focus it (natively, else by clicking it), then type.
                        let focused = self
                            .wait(self.desktop.element_call(live.clone(), ElementCall::Focus))
                            .await?;
                        if focused == ElementCallOutcome::Unsupported {
                            self.apply(before, click(MouseButton::Left, 1)).await?;
                        }
                        self.apply(before, Primitive::Text(text.unwrap_or_default()))
                            .await?
                    }
                };
                Ok(Ok(Receipt {
                    started_at,
                    ..receipt
                }))
            }
        }
    }

    /// The checks a pointer or key primitive gets before it runs, plus the
    /// pause before a click that the pacing asks for, so a native action is
    /// held back exactly like a click: never in dry run or guide mode, never
    /// after a stop or a physical takeover.
    async fn ready_for_input(&self) -> Result<(), ControlError> {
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
        let hover = match self.pacing {
            ActionPacing::Calm => 300,
            ActionPacing::Standard => 24,
            ActionPacing::Fast => 4,
        };
        // Pending takeover events get their chance to cancel the step here.
        tokio::task::yield_now().await;
        self.wait(async {
            tokio::time::sleep(Duration::from_millis(hover)).await;
            Ok::<_, ModelError>(())
        })
        .await
    }
}
