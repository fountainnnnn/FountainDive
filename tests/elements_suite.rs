//! Local patch: acting on numbered accessibility elements, on a fake desktop
//! whose "app" exposes a list of elements.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use fountaindive::{
    control::*,
    desktop::{
        MouseButton, NormPoint, Primitive, Rect,
        elements::{self, Element, ElementActions, ElementCall},
    },
    models::{BrainEvent, BrainInput},
    overlay::PillState,
};
use tokio::time::timeout;

use support::*;

/// The fake desktop's frame spans x -20..620, y 10..490.
fn element(number: u32, role: &str, label: &str, x: i32, y: i32) -> Element {
    Element {
        number,
        handle: 100 + u64::from(number),
        role: role.into(),
        label: label.into(),
        frame: Rect {
            x,
            y,
            width: 80,
            height: 20,
        },
        enabled: true,
        actions: ElementActions {
            press: role == "button",
            settable_value: role == "text field",
            ..Default::default()
        },
        ..Default::default()
    }
}

fn app() -> Vec<Element> {
    vec![
        element(1, "button", "Open", 0, 40),
        element(2, "text field", "To", 100, 40),
        element(3, "button", "Send", 400, 300),
        element(4, "row", "Shopping list", 0, 120),
    ]
}

fn press(number: u32) -> Update {
    act(number, ElementVerb::Press, None)
}

fn act(number: u32, action: ElementVerb, text: Option<&str>) -> Update {
    Update::Ready(Action::Element {
        number,
        action,
        text: text.map(Into::into),
        element: None,
    })
}

async fn until_inputs(io: &Harness, count: usize) {
    timeout(Duration::from_secs(3), async {
        while io.brain_inputs.lock().unwrap().len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let inputs = io.brain_inputs.lock().unwrap();
        panic!("brain input timed out: {} of {count}: {inputs:?}", inputs.len())
    });
}

/// A model turn on a screen whose app exposes `listed`.
async fn turn(listed: Vec<Element>) -> (Arc<Harness>, ControlHandle) {
    let io = Arc::new(Harness::default());
    *io.elements.lock().unwrap() = listed;
    let control = io
        .start_with_config(ControlConfig {
            action_block_enabled: true,
            ..config()
        })
        .await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    (io, control)
}

/// Send one tool call from the model; return its result and the frame that
/// came back with it.
async fn tool(io: &Harness, control: &ControlHandle, update: Update) -> (ResultMsg, BrainInput) {
    let offset = io.brain_inputs.lock().unwrap().len();
    let envelope = envelope(&control.status().await.unwrap());
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    until_inputs(io, offset + 2).await;
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { result, .. } = &inputs[offset] else {
        panic!("expected a tool result, got {:?}", inputs[offset]);
    };
    (result.clone(), inputs[offset + 1].clone())
}

fn listed_with(input: &BrainInput) -> Option<Arc<elements::ElementTable>> {
    match input {
        BrainInput::Observation { observation, .. } => elements::for_frame(&observation.frame),
        _ => None,
    }
}

fn centre(x: i32, y: i32) -> NormPoint {
    NormPoint {
        x: f64::from(x + 20) / 639.,
        y: f64::from(y - 10) / 479.,
    }
}

#[tokio::test]
async fn the_first_screenshot_of_a_turn_carries_the_element_list() {
    let (io, _control) = turn(app()).await;
    let inputs = io.brain_inputs.lock().unwrap();
    let table = listed_with(&inputs[1]).expect("list for the turn's screenshot");
    assert_eq!(table.elements.len(), 4);
    assert_eq!(table.get(3).unwrap().label, "Send");
}

#[tokio::test]
async fn pressing_by_number_uses_the_elements_own_action() {
    let (io, control) = turn(app()).await;
    let (result, frame) = tool(&io, &control, press(1)).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    assert_eq!(*io.element_calls.lock().unwrap(), [(101, ElementCall::Press)]);
    assert!(io.applied.lock().unwrap().is_empty(), "no pointer input");
    // The frame that goes back has its own list.
    assert!(listed_with(&frame).is_some());
}

#[tokio::test]
async fn an_element_without_a_native_press_is_clicked_at_its_centre() {
    let (io, control) = turn(app()).await;
    let (result, _) = tool(&io, &control, press(4)).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    assert_eq!(*io.element_calls.lock().unwrap(), [(104, ElementCall::Press)]);
    let applied = io.applied.lock().unwrap();
    let [(_, Primitive::Click { point, button, count })] = applied.as_slice() else {
        panic!("expected one click, got {applied:?}");
    };
    let want = centre(40, 130);
    assert!((point.x - want.x).abs() < 1e-9 && (point.y - want.y).abs() < 1e-9, "{point:?}");
    assert_eq!((*button, *count), (MouseButton::Left, 1));
}

#[tokio::test]
async fn set_value_writes_the_field_and_falls_back_to_focus_and_typing() {
    let (io, control) = turn(app()).await;
    let (result, _) = tool(&io, &control, act(2, ElementVerb::SetValue, Some("ann"))).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    assert_eq!(
        *io.element_calls.lock().unwrap(),
        [(102, ElementCall::SetValue("ann".into()))]
    );
    assert!(io.applied.lock().unwrap().is_empty());

    // A field whose value cannot be written is focused and typed into.
    io.element_calls.lock().unwrap().clear();
    io.elements.lock().unwrap()[1].actions.settable_value = false;
    let (_, _) = tool(&io, &control, press(1)).await; // refresh the list
    let (result, _) = tool(&io, &control, act(2, ElementVerb::SetValue, Some("bo"))).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    assert!(
        io.element_calls.lock().unwrap().ends_with(&[
            (102, ElementCall::SetValue("bo".into())),
            (102, ElementCall::Focus)
        ])
    );
    assert!(matches!(
        io.applied.lock().unwrap().last(),
        Some((_, Primitive::Text(text))) if text == "bo"
    ));

    // Text only ever goes into something that takes text.
    let (result, _) = tool(&io, &control, act(1, ElementVerb::SetValue, Some("x"))).await;
    assert!(
        matches!(&result, ResultMsg::Failed(reason) if reason.contains("does not take text")),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_moved_or_vanished_element_is_refused_and_a_new_list_goes_back() {
    let (io, control) = turn(app()).await;
    // The button moved after the model saw the list.
    io.elements.lock().unwrap()[0].frame.y += 200;
    let (result, frame) = tool(&io, &control, press(1)).await;
    assert!(
        matches!(&result, ResultMsg::Failed(reason)
            if reason.contains("#1 (button \"Open\") moved") && reason.contains("choose again")),
        "{result:?}"
    );
    assert!(io.element_calls.lock().unwrap().is_empty());
    assert!(io.applied.lock().unwrap().is_empty());
    let fresh = listed_with(&frame).expect("a fresh list with the new screenshot");
    assert_eq!(fresh.get(1).unwrap().frame.y, 240);

    // Gone entirely.
    io.elements.lock().unwrap().retain(|e| e.number != 4);
    let (result, _) = tool(&io, &control, press(4)).await;
    assert!(
        matches!(&result, ResultMsg::Failed(reason) if reason.contains("is gone")),
        "{result:?}"
    );
    // A number that was never listed.
    let (result, _) = tool(&io, &control, press(9)).await;
    assert!(
        matches!(&result, ResultMsg::Failed(reason) if reason.contains("has no #9")),
        "{result:?}"
    );
    assert!(io.element_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pressing_a_send_element_asks_first_like_clicking_send() {
    let io = Arc::new(Harness::default());
    *io.front_app.lock().unwrap() = Some("Messages".into());
    *io.elements.lock().unwrap() = app();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let envelope = envelope(&control.status().await.unwrap());
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(BrainEvent::Update {
            envelope,
            update: press(3),
        })
        .unwrap();
    let id = timeout(Duration::from_secs(3), async {
        loop {
            let status = control.status().await.unwrap();
            if status.state == SessionState::Reviewing
                && let Some(id) = status.review_id
            {
                return id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("review");
    let prompt = io.last_review();
    assert_eq!(prompt.details.target.as_deref(), Some("button \"Send\""));
    assert!(io.element_calls.lock().unwrap().is_empty(), "nothing sent yet");
    assert!(matches!(io.scenes.lock().unwrap().last().unwrap().pill, PillState::Reviewing(_)));
    io.confirm(id);
    timeout(Duration::from_secs(3), async {
        while io.element_calls.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pressed after confirmation");
    assert_eq!(*io.element_calls.lock().unwrap(), [(103, ElementCall::Press)]);
}

#[tokio::test]
async fn element_steps_run_inside_an_action_block() {
    let (io, control) = turn(app()).await;
    let block = ActionBlock::new(vec![
        ActionBlockStep::Element {
            number: 2,
            action: ElementVerb::SetValue,
            text: Some("ann".into()),
        },
        ActionBlockStep::PressKey {
            chord: vec!["Tab".into()],
        },
        ActionBlockStep::Element {
            number: 1,
            action: ElementVerb::Press,
            text: None,
        },
    ])
    .unwrap();
    let (result, frame) = tool(&io, &control, Update::Block(block)).await;
    assert!(
        matches!(result, ResultMsg::Block(BlockOutcome::Completed { completed_steps: 3 })),
        "{result:?}"
    );
    assert_eq!(
        *io.element_calls.lock().unwrap(),
        [(102, ElementCall::SetValue("ann".into())), (101, ElementCall::Press)]
    );
    assert!(listed_with(&frame).is_some(), "the block's last frame has a list");
}

#[tokio::test]
async fn a_send_element_inside_a_block_still_asks() {
    let (io, control) = turn(app()).await;
    let block = ActionBlock::new(vec![
        ActionBlockStep::Element {
            number: 2,
            action: ElementVerb::SetValue,
            text: Some("hi".into()),
        },
        ActionBlockStep::Element {
            number: 3,
            action: ElementVerb::Press,
            text: None,
        },
    ])
    .unwrap();
    let envelope = envelope(&control.status().await.unwrap());
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(BrainEvent::Update {
            envelope,
            update: Update::Block(block),
        })
        .unwrap();
    timeout(Duration::from_secs(3), async {
        while control.status().await.unwrap().state != SessionState::Reviewing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("review before the send");
    assert_eq!(
        *io.element_calls.lock().unwrap(),
        [(102, ElementCall::SetValue("hi".into()))],
        "the field was filled, the send waits"
    );
    assert_eq!(io.last_review().details.target.as_deref(), Some("button \"Send\""));
}

#[tokio::test]
async fn repeats_that_change_nothing_are_refused_on_the_third_try() {
    let (io, control) = turn(app()).await;
    for _ in 0..2 {
        let (result, _) = tool(&io, &control, press(1)).await;
        assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    }
    let (result, _) = tool(&io, &control, press(1)).await;
    assert!(
        matches!(&result, ResultMsg::Nack { reason, .. } if reason.contains("already ran twice")),
        "{result:?}"
    );
    assert_eq!(io.element_calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn without_a_usable_list_numbers_mean_nothing() {
    // No accessibility at all: the screenshot has no list.
    let (io, control) = turn(Vec::new()).await;
    assert!(listed_with(&io.brain_inputs.lock().unwrap()[1]).is_none());
    let (result, _) = tool(&io, &control, press(1)).await;
    assert!(
        matches!(&result, ResultMsg::Failed(reason) if reason.contains("no element list")),
        "{result:?}"
    );
    // Too few controls to be worth a list (a canvas app).
    let (io, control) = turn(app().into_iter().take(2).collect()).await;
    let table = listed_with(&io.brain_inputs.lock().unwrap()[1]).unwrap();
    assert!(!table.usable());
    let (result, _) = tool(&io, &control, press(1)).await;
    assert!(
        matches!(&result, ResultMsg::Failed(reason) if reason.contains("no element list")),
        "{result:?}"
    );
    assert!(io.element_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_physical_takeover_stops_element_steps() {
    let (io, control) = turn(app()).await;
    let (result, _) = tool(&io, &control, press(1)).await;
    assert!(matches!(result, ResultMsg::Executed { .. }));
    // The user grabs the keyboard after the agent has acted.
    io.physical(fountaindive::desktop::InputKind::Key {
        key: "a".into(),
        pressed: true,
    });
    timeout(Duration::from_secs(3), async {
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("takeover pauses");
    let result = control
        .submit(envelope(&control.status().await.unwrap()), press(1))
        .await;
    assert!(
        matches!(result, Err(ControlError::Blocked(SessionState::Paused))),
        "{result:?}"
    );
    assert_eq!(io.element_calls.lock().unwrap().len(), 1);
}
