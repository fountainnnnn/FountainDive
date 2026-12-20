//! Local patch: actions on numbered accessibility elements.
//!
//! The model names an element by its number in the list that came with its
//! screenshot. The owner binds that number to the listed element before
//! admission, so the safety gate and the send check see the element's real
//! role and label ("button \"Send\""), never words chosen by the model. Just
//! before acting, the element is read again; if it is gone, renamed or has
//! moved, the step is refused and a fresh screenshot goes back to the model.
//! A native action that the element does not support falls back to a real
//! click (or typing) at its current centre, except focus: only a text-entry
//! element is clicked to focus it; any other element is refused, never
//! clicked. Every verb that can click or activate the element (press,
//! double-click, right-click, focus) passes the gate as a click on a control
//! with the element's label ([`ElementVerb::clicks`]).
use std::{collections::VecDeque, sync::Arc};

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

/// Local patch: which element list the model had for each screenshot it was
/// sent, so a number in a tool call is read in the list that went with the
/// screenshot the call refers to (its envelope's observation id), not in
/// whatever list is newest when the call arrives.
///
/// The model's conversation holds one list: the one that came with the last
/// screenshot that had a list. A screenshot without one leaves it in force.
/// Frames are recorded when they are offered to the model; with a brain that
/// acknowledges deliveries, a frame counts as seen only once it is delivered
/// (several offered frames can be folded into one request, and only the last
/// reaches the model). Without acknowledgements every offered frame is sent.
#[derive(Debug, Default)]
pub(super) struct ElementLists {
    /// Frames offered to the model, with the list built for each.
    offered: VecDeque<(u64, Option<Arc<ElementTable>>)>,
    /// The list the model holds now.
    held: Option<Arc<ElementTable>>,
    /// Frames the model saw, with the list it held when it saw each.
    seen: VecDeque<(u64, Option<Arc<ElementTable>>)>,
    acknowledged: bool,
}

/// Frames remembered on each side; a call older than this is refused.
const LISTS_KEPT: usize = 8;

fn remember(
    frames: &mut VecDeque<(u64, Option<Arc<ElementTable>>)>,
    id: u64,
    table: Option<Arc<ElementTable>>,
) {
    frames.retain(|(seen, _)| *seen != id);
    if frames.len() >= LISTS_KEPT {
        frames.pop_front();
    }
    frames.push_back((id, table));
}

impl ElementLists {
    /// A frame goes to the model, with its own list if one was built.
    pub(super) fn offer(&mut self, observation: &Observation) {
        self.offer_table(
            observation.observation_id,
            elements::for_frame(&observation.frame),
        );
    }

    fn offer_table(&mut self, id: u64, table: Option<Arc<ElementTable>>) {
        remember(&mut self.offered, id, table);
        if !self.acknowledged {
            self.deliver(id);
        }
    }

    /// The brain reports what reached the model.
    pub(super) fn delivered(&mut self, delivery: crate::frame::FrameDelivery) {
        self.acknowledged = true;
        match delivery {
            crate::frame::FrameDelivery::Sent(id) => self.deliver(id),
            // The same pixels again: the model's list is unchanged.
            crate::frame::FrameDelivery::Unchanged { observation_id, .. } => {
                remember(&mut self.seen, observation_id, self.held.clone())
            }
        }
    }

    /// A new conversation epoch may start from an empty history.
    pub(super) fn new_epoch(&mut self) {
        self.held = None;
    }

    fn deliver(&mut self, id: u64) {
        match self.offered.iter().rev().find(|(offered, _)| *offered == id) {
            Some((_, Some(own))) => self.held = Some(own.clone()),
            // No list of its own: the previous one stays in force.
            Some((_, None)) => {}
            // A frame nobody offered: what the model holds is unknown.
            None => self.held = None,
        }
        remember(&mut self.seen, id, self.held.clone());
    }

    /// The list the model had with screenshot `id`; `None` when that
    /// screenshot is unknown or too old.
    fn shown(&self, id: u64) -> Option<Option<&Arc<ElementTable>>> {
        self.seen
            .iter()
            .rev()
            .find(|(seen, _)| *seen == id)
            .map(|(_, table)| table.as_ref())
    }

    /// The newest list the model was given.
    pub(super) fn held(&self) -> Option<&Arc<ElementTable>> {
        self.held.as_ref()
    }
}

/// Fill in the listed element of an element step from the list that went
/// with the screenshot the call refers to (`observation`). `newer` are the
/// lists built since (the model's newest, the latest frame's); if any of them
/// shows a different element under that number, the screen changed after the
/// model chose it, and the step is refused so the model looks again.
pub(super) fn bind(
    update: &mut Update,
    lists: Option<&ElementLists>,
    observation: Option<u64>,
    newer: &[Arc<ElementTable>],
) -> Result<(), String> {
    let Update::Ready(Action::Element {
        number, element, ..
    }) = update
    else {
        return Ok(());
    };
    // Only this function fills it in, from a list the model was given.
    *element = None;
    let look_again ="Look at the new screenshot and element list, then choose again.";
    let shown = match (lists, observation) {
        (Some(lists), Some(id)) => match lists.shown(id) {
            Some(table) => table,
            None => {
                return Err(format!(
                    "Not done: #{number} refers to an element list that is out of date. {look_again}"
                ));
            }
        },
        _ => None,
    };
    let Some(table) = shown.filter(|table| table.usable()) else {
        return Err(format!(
            "Not done: no element list goes with the current screen, so #{number} means nothing. Use coordinates."
        ));
    };
    let Some(found) = table.get(*number) else {
        return Err(format!(
            "Not done: the current element list has no #{number}. Pick a listed number or use coordinates."
        ));
    };
    for list in newer.iter().filter(|list| !Arc::ptr_eq(list, table)) {
        let same = list
            .get(*number)
            .is_some_and(|now| elements::stale_reason(found, Some(now)).is_none());
        if !same {
            return Err(format!(
                "Not done: the element list changed after that screenshot, and #{number} is no longer the {} you saw. {look_again}",
                found.describe()
            ));
        }
    }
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
                    ElementVerb::Press => self.apply(before, click(MouseButton::Left, 1)).await?,
                    // Local patch: clicking to focus is safe only where a
                    // click puts the caret in a field. Anything else (a
                    // button, a menu item, a row) would be activated by the
                    // click, so it is refused instead.
                    ElementVerb::Focus if takes_text(&live) => {
                        self.apply(before, click(MouseButton::Left, 1)).await?
                    }
                    ElementVerb::Focus => {
                        return Ok(Err(ResultMsg::Failed(format!(
                            "Not done: element #{} ({}) cannot take keyboard focus, and it was not clicked. Use press to activate it.",
                            recorded.number,
                            live.describe()
                        ))));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::Rect;
    use crate::frame::FrameDelivery;

    fn element(number: u32, role: &str, label: &str, x: i32) -> Element {
        Element {
            number,
            handle: u64::from(number),
            role: role.into(),
            label: label.into(),
            frame: Rect {
                x,
                y: 100,
                width: 80,
                height: 20,
            },
            ..Default::default()
        }
    }

    fn list(labels: &[&str]) -> Arc<ElementTable> {
        Arc::new(ElementTable {
            elements: labels
                .iter()
                .zip(1..)
                .map(|(label, n)| element(n, "button", label, 100 * n as i32))
                .collect(),
            ..Default::default()
        })
    }

    fn press(number: u32) -> Update {
        Update::Ready(Action::Element {
            number,
            action: ElementVerb::Press,
            text: None,
            element: None,
        })
    }

    fn bound_label(update: &Update) -> String {
        bound(update).unwrap().0.label.clone()
    }

    #[test]
    fn a_number_is_read_in_the_list_of_the_screenshot_the_call_names() {
        let mut lists = ElementLists::default();
        let old = list(&["Open", "Archive", "Reply"]);
        let new = list(&["Open", "Archive", "Delete"]);
        lists.offer_table(1, Some(old.clone()));
        lists.offer_table(2, Some(new.clone()));
        let mut update = press(3);
        // Seen with frame 1; the newest list says something else under #3.
        let refused = bind(&mut update, Some(&lists), Some(1), std::slice::from_ref(&new)).unwrap_err();
        assert!(refused.contains("no longer the button \"Reply\""), "{refused}");
        assert!(refused.contains("choose again"), "{refused}");
        assert!(bound(&update).is_none());
        // The same number in the newer screenshot's own list is fine.
        bind(&mut update, Some(&lists), Some(2), &[new]).unwrap();
        assert_eq!(bound_label(&update), "Delete");
    }

    #[test]
    fn an_identical_newer_list_does_not_refuse_the_older_number() {
        let mut lists = ElementLists::default();
        lists.offer_table(1, Some(list(&["Open", "Archive", "Reply"])));
        let rebuilt = list(&["Open", "Archive", "Reply"]);
        lists.offer_table(2, Some(rebuilt.clone()));
        let mut update = press(2);
        bind(&mut update, Some(&lists), Some(1), &[rebuilt]).unwrap();
        assert_eq!(bound_label(&update), "Archive");
    }

    #[test]
    fn an_unknown_or_forgotten_screenshot_is_refused() {
        let mut lists = ElementLists::default();
        for id in 1..=(LISTS_KEPT as u64 + 1) {
            lists.offer_table(id, Some(list(&["Open", "Archive", "Reply"])));
        }
        for id in [1, 99] {
            let refused = bind(&mut press(1), Some(&lists), Some(id), &[]).unwrap_err();
            assert!(refused.contains("out of date"), "{refused}");
        }
        let refused = bind(&mut press(1), Some(&lists), None, &[]).unwrap_err();
        assert!(refused.contains("no element list"), "{refused}");
        let refused = bind(&mut press(1), None, Some(2), &[]).unwrap_err();
        assert!(refused.contains("no element list"), "{refused}");
    }

    #[test]
    fn a_frame_without_a_list_keeps_the_previous_list_in_force() {
        let mut lists = ElementLists::default();
        let first = list(&["Open", "Archive", "Reply"]);
        lists.offer_table(1, Some(first.clone()));
        lists.offer_table(2, None);
        let mut update = press(3);
        bind(&mut update, Some(&lists), Some(2), &[first]).unwrap();
        assert_eq!(bound_label(&update), "Reply");
    }

    #[test]
    fn with_acknowledgements_only_a_delivered_frame_changes_the_models_list() {
        let mut lists = ElementLists::default();
        let first = list(&["Open", "Archive", "Reply"]);
        lists.offer_table(1, Some(first.clone()));
        lists.delivered(FrameDelivery::Sent(1));
        // Frame 2 (with a new list) and frame 3 (without one) are folded
        // into one request: only frame 3 reaches the model, which keeps the
        // first list.
        lists.offer_table(2, Some(list(&["Open", "Archive", "Delete"])));
        lists.offer_table(3, None);
        lists.delivered(FrameDelivery::Sent(3));
        let mut update = press(3);
        bind(&mut update, Some(&lists), Some(3), &[]).unwrap();
        assert_eq!(bound_label(&update), "Reply");
        // Frame 2 never reached the model.
        let refused = bind(&mut press(3), Some(&lists), Some(2), &[]).unwrap_err();
        assert!(refused.contains("out of date"), "{refused}");
        // A delivered frame nobody offered: the model's list is unknown.
        lists.delivered(FrameDelivery::Sent(7));
        let refused = bind(&mut press(3), Some(&lists), Some(7), &[]).unwrap_err();
        assert!(refused.contains("no element list"), "{refused}");
        // A new epoch starts without a list.
        lists.offer_table(8, None);
        lists.new_epoch();
        lists.delivered(FrameDelivery::Sent(8));
        assert!(bind(&mut press(1), Some(&lists), Some(8), &[]).is_err());
    }

    #[test]
    fn every_verb_that_can_click_is_gated_by_the_elements_label() {
        let send = Arc::new(ElementTable {
            elements: vec![
                element(1, "button", "Send", 100),
                element(2, "text field", "To", 200),
                element(3, "menu item", "Delete", 300),
                element(4, "text field", "Delete note", 400),
            ],
            ..Default::default()
        });
        let mut lists = ElementLists::default();
        lists.offer_table(1, Some(send));
        let gated = |number, action, text: Option<&str>| {
            let mut update = Update::Ready(Action::Element {
                number,
                action,
                text: text.map(Into::into),
                element: None,
            });
            bind(&mut update, Some(&lists), Some(1), &[]).unwrap();
            super::super::gate::requires_review(&update)
        };
        for verb in [
            ElementVerb::Press,
            ElementVerb::Focus,
            ElementVerb::DoubleClick,
            ElementVerb::RightClick,
        ] {
            assert!(verb.clicks(), "{verb:?}");
            assert!(gated(1, verb, None), "{verb:?} on Send");
            assert!(gated(3, verb, None), "{verb:?} on a Delete menu item");
            assert!(!gated(2, verb, None), "{verb:?} on a plain field");
        }
        // Focusing a field whose label is destructive asks too.
        assert!(gated(4, ElementVerb::Focus, None));
        // Text set into a field is judged like typed text, not by the label.
        assert!(!ElementVerb::SetValue.clicks());
        assert!(!gated(2, ElementVerb::SetValue, Some("hello")));
        assert!(gated(2, ElementVerb::SetValue, Some("hello\n")));
        let mut submit = Update::Ready(Action::Element {
            number: 2,
            action: ElementVerb::SetValue,
            text: Some("hi\r".into()),
            element: None,
        });
        bind(&mut submit, Some(&lists), Some(1), &[]).unwrap();
        assert!(super::super::gate::presses_return(&submit));
        // An element nobody resolved always asks.
        assert!(super::super::gate::requires_review(&press(1)));
    }
}
