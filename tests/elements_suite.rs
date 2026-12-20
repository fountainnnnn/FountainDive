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
    frame::FrameDelivery,
    models::{
        BrainEvent, BrainInput, ConnectionId,
        brain::{PromptEpoch, history::EpochId},
    },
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

fn send_to_brain(io: &Harness, event: BrainEvent) {
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(event)
        .unwrap();
}

async fn until_reviewing(control: &ControlHandle) -> u64 {
    timeout(Duration::from_secs(3), async {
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
    .expect("review")
}

/// A model turn in a messaging app on a screen whose app exposes `listed`.
async fn messages_turn(listed: Vec<Element>) -> (Arc<Harness>, ControlHandle) {
    let io = Arc::new(Harness::default());
    *io.front_app.lock().unwrap() = Some("Messages".into());
    *io.elements.lock().unwrap() = listed;
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    (io, control)
}

/// Local patch (security fix): focus could fall back to a real click, but was
/// not gated as one, so `focus` on "Send" clicked it unconfirmed. Focus is now
/// judged like a click on a control with that label, and a control that
/// cannot take focus natively is refused, never clicked.
#[tokio::test]
async fn focus_on_a_send_button_asks_first_and_never_clicks_it() {
    let (io, control) = messages_turn(app()).await;
    io.focus_unsupported
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let offset = io.brain_inputs.lock().unwrap().len();
    send_to_brain(
        &io,
        BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: act(3, ElementVerb::Focus, None),
        },
    );
    let id = until_reviewing(&control).await;
    assert_eq!(io.last_review().details.target.as_deref(), Some("button \"Send\""));
    assert!(io.element_calls.lock().unwrap().is_empty(), "nothing done before the answer");
    assert!(io.applied.lock().unwrap().is_empty());
    // Even confirmed, a button that cannot take focus is not clicked.
    io.confirm(id);
    until_inputs(&io, offset + 1).await;
    let inputs = io.brain_inputs.lock().unwrap();
    assert!(
        matches!(&inputs[offset], BrainInput::ToolResult { result: ResultMsg::Failed(reason), .. }
            if reason.contains("cannot take keyboard focus") && reason.contains("not clicked")),
        "{:?}",
        inputs[offset]
    );
    assert_eq!(*io.element_calls.lock().unwrap(), [(103, ElementCall::Focus)]);
    assert!(io.applied.lock().unwrap().is_empty(), "no pointer input");
}

#[tokio::test]
async fn focus_on_a_control_that_cannot_take_focus_is_refused_without_a_click() {
    let (io, control) = turn(app()).await;
    io.focus_unsupported
        .store(true, std::sync::atomic::Ordering::Relaxed);
    for (number, handle) in [(1, 101), (4, 104)] {
        let (result, _) = tool(&io, &control, act(number, ElementVerb::Focus, None)).await;
        assert!(
            matches!(&result, ResultMsg::Failed(reason) if reason.contains("cannot take keyboard focus")),
            "{result:?}"
        );
        assert_eq!(io.element_calls.lock().unwrap().last(), Some(&(handle, ElementCall::Focus)));
    }
    assert!(io.applied.lock().unwrap().is_empty(), "nothing was clicked");
}

#[tokio::test]
async fn focus_on_a_text_field_works_natively_or_by_clicking_it() {
    let (io, control) = turn(app()).await;
    let (result, _) = tool(&io, &control, act(2, ElementVerb::Focus, None)).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    assert_eq!(*io.element_calls.lock().unwrap(), [(102, ElementCall::Focus)]);
    assert!(io.applied.lock().unwrap().is_empty());

    // Without native focus, a field is clicked: that only places the caret.
    io.focus_unsupported
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (result, _) = tool(&io, &control, act(2, ElementVerb::Focus, None)).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    let applied = io.applied.lock().unwrap();
    let [(_, Primitive::Click { point, button, count })] = applied.as_slice() else {
        panic!("expected one click, got {applied:?}");
    };
    let want = centre(140, 50);
    assert!((point.x - want.x).abs() < 1e-9 && (point.y - want.y).abs() < 1e-9, "{point:?}");
    assert_eq!((*button, *count), (MouseButton::Left, 1));
}

#[tokio::test]
async fn double_and_right_clicks_on_a_delete_control_ask_first() {
    let mut listed = app();
    listed.push(element(5, "menu item", "Delete", 200, 200));
    for (verb, button, count) in [
        (ElementVerb::DoubleClick, MouseButton::Left, 2),
        (ElementVerb::RightClick, MouseButton::Right, 1),
    ] {
        let (io, control) = turn(listed.clone()).await;
        send_to_brain(
            &io,
            BrainEvent::Update {
                envelope: envelope(&control.status().await.unwrap()),
                update: act(5, verb, None),
            },
        );
        let id = until_reviewing(&control).await;
        let review = io.last_review();
        assert_eq!(review.details.target.as_deref(), Some("menu item \"Delete\""));
        assert!(
            matches!(review.details.action, fountaindive::overlay::ReviewAction::Click { button: b, count: c } if b == button && c == count),
            "{:?}",
            review.details.action
        );
        assert!(io.element_calls.lock().unwrap().is_empty(), "{verb:?}");
        assert!(io.applied.lock().unwrap().is_empty(), "{verb:?}");
        control.cancel_review(id).await.ok();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(io.element_calls.lock().unwrap().is_empty(), "{verb:?} after a refusal");
        assert!(io.applied.lock().unwrap().is_empty(), "{verb:?} after a refusal");
    }
}

/// The brain reports that the turn's first screenshot reached the model, as
/// the real adapters do. Returns its observation id.
async fn delivered(io: &Harness, control: &ControlHandle) -> u64 {
    let epoch = PromptEpoch {
        connection_id: ConnectionId(1),
        prompt_epoch: EpochId(1),
    };
    let seen = control.status().await.unwrap().observation_id.unwrap();
    send_to_brain(
        io,
        BrainEvent::EpochStarted {
            connection_id: epoch.connection_id,
            prompt_epoch: epoch.prompt_epoch,
        },
    );
    send_to_brain(
        io,
        BrainEvent::FrameDelivery {
            epoch,
            delivery: FrameDelivery::Sent(seen),
        },
    );
    seen
}

/// A second call from the same model reply, naming the screenshot `seen`.
async fn tool_seen(
    io: &Harness,
    control: &ControlHandle,
    seen: u64,
    update: Update,
) -> ResultMsg {
    let offset = io.brain_inputs.lock().unwrap().len();
    let mut envelope = envelope(&control.status().await.unwrap());
    envelope.observation_id = Some(seen);
    send_to_brain(io, BrainEvent::Update { envelope, update });
    until_inputs(io, offset + 1).await;
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { result, .. } = &inputs[offset] else {
        panic!("expected a tool result, got {:?}", inputs[offset]);
    };
    result.clone()
}

/// Local patch (security fix): a number is read in the list that went with
/// the screenshot the model was looking at. Here one reply holds two calls
/// for the same screenshot; the first changes the app, so #3 is a different
/// control by the time the second runs. It is refused, not pressed.
#[tokio::test]
async fn a_number_from_a_list_that_changed_since_the_models_screenshot_is_refused() {
    let (io, control) = turn(app()).await;
    let seen = delivered(&io, &control).await;
    // After the first press the app shows "Archive" where "Send" was.
    io.elements.lock().unwrap()[2] = element(3, "button", "Archive", 400, 300);
    let (result, frame) = tool(&io, &control, press(1)).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    assert_eq!(listed_with(&frame).unwrap().get(3).unwrap().label, "Archive");
    let result = tool_seen(&io, &control, seen, press(3)).await;
    assert!(
        matches!(&result, ResultMsg::Failed(reason)
            if reason.contains("no longer the button \"Send\"") && reason.contains("choose again")),
        "{result:?}"
    );
    assert_eq!(*io.element_calls.lock().unwrap(), [(101, ElementCall::Press)]);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_number_from_the_models_screenshot_still_counts_when_a_newer_list_is_identical() {
    let (io, control) = turn(app()).await;
    let seen = delivered(&io, &control).await;
    let (result, frame) = tool(&io, &control, press(1)).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    assert!(listed_with(&frame).is_some(), "a newer list was built");
    let result = tool_seen(&io, &control, seen, press(4)).await;
    assert!(matches!(result, ResultMsg::Executed { .. }), "{result:?}");
    assert_eq!(
        *io.element_calls.lock().unwrap(),
        [(101, ElementCall::Press), (104, ElementCall::Press)]
    );
}

/// Local patch: a sign-in dialog (a password field in the window in front)
/// is the user's: on the user's own typed request every step in it still
/// waits for the user's Confirm click.
#[tokio::test]
async fn steps_in_a_sign_in_dialog_wait_for_the_users_confirmation() {
    let mut password = element(2, "text field", "Password", 100, 80);
    password.secure = true;
    let (io, control) = turn(vec![
        element(1, "text field", "Email", 100, 40),
        password,
        element(3, "button", "Sign In", 100, 120),
    ])
    .await;
    send_to_brain(
        &io,
        BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: press(3),
        },
    );
    let id = until_reviewing(&control).await;
    assert!(io.element_calls.lock().unwrap().is_empty(), "acted before the user confirmed");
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

/// Local patch: in a sign-in dialog a shell command can type into it or
/// dismiss it, so on the user's own request it waits for the Confirm click
/// like any other step there.
#[tokio::test]
async fn a_shell_command_with_a_sign_in_dialog_in_front_waits_for_confirmation() {
    let mut password = element(2, "text field", "Password", 100, 80);
    password.secure = true;
    let (io, control) = turn(vec![element(1, "text field", "Email", 100, 40), password]).await;
    send_to_brain(
        &io,
        BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::SemanticAction {
                intent: "run_shell".into(),
                target: "true".into(),
                expected_effect: "Done".into(),
            },
        },
    );
    until_reviewing(&control).await;
    assert!(io.applied.lock().unwrap().is_empty());
}
