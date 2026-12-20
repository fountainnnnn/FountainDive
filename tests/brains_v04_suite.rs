#[path = "control_support.rs"]
pub mod support;

use fountaindive::{
    control::{Action, Envelope, ResultMsg, SessionState, Update},
    models::{BrainEvent, BrainInput, ModelCapabilities, TurnAuthority},
};
use std::{sync::Arc, time::Duration};
use support::{Harness, envelope};
use tokio::time::timeout;

async fn until(condition: impl Fn() -> bool) {
    timeout(Duration::from_secs(3), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn duplex() -> Arc<Harness> {
    Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            ..Default::default()
        },
        ..Default::default()
    })
}

#[tokio::test]
async fn stale_withdrawal_cannot_cancel_the_replacement_turn() {
    let io = duplex();
    let control = io.start().await;
    control.command("test".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    let initial = TurnAuthority::first(&ctx);
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    let status = timeout(Duration::from_secs(2), async {
        loop {
            let status = control.status().await.unwrap();
            if status.generation_id != initial.generation_id {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let active = envelope(&status);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: active.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until(|| io.trace.lock().unwrap().contains(&"holding")).await;
    let token = io.tokens.lock().unwrap()[0].clone();
    let withdraw = |turn_id| {
        brain
            .unbounded_send(BrainEvent::ToolWithdrawn {
                command_id: active.command_id.clone(),
                turn_id,
            })
            .unwrap()
    };
    withdraw(initial.turn_id);
    assert!(
        timeout(Duration::from_millis(50), token.cancelled())
            .await
            .is_err()
    );
    assert_eq!(
        control.status().await.unwrap().generation_id,
        status.generation_id
    );
    withdraw(initial.turn_id + 1);
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!ctx.cancellation_token.is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_active_withdrawal_preserves_the_next_turn_and_its_finish() {
    use fountaindive::desktop::Primitive;

    let io = duplex();
    let control = io.start().await;
    control.command("test".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    let status = control.status().await.unwrap();
    let update = |command: &str, text: &str, index: u64| BrainEvent::Update {
        envelope: Envelope {
            command_id: command.into(),
            seq: status.next_seq + index,
            ..envelope(&status)
        },
        update: Update::Ready(Action::Text(text.into())),
    };
    brain.unbounded_send(update("old", "slow", 0)).unwrap();
    until(|| io.trace.lock().unwrap().contains(&"holding")).await;
    let token = io.tokens.lock().unwrap()[0].clone();
    for event in [
        BrainEvent::Finished,
        update("new", "keep", 1),
        BrainEvent::Finished,
        BrainEvent::ToolWithdrawn {
            command_id: "old".into(),
            turn_id: TurnAuthority::first(&ctx).turn_id,
        },
    ] {
        brain.unbounded_send(event).unwrap();
    }
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Listening {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(io.applied.lock().unwrap().as_slice(), [(_, Primitive::Text(value))] if value == "keep")
    );
    assert!(!io.brain_inputs.lock().unwrap().iter().any(
        |input| matches!(input, BrainInput::ToolResult {command_id, ..} if command_id == "old")
    ));
}

#[tokio::test]
async fn typed_withdrawal_prunes_only_the_queued_call() {
    let io = duplex();
    let control = io.start().await;
    control.command("test".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    let turn_id = TurnAuthority::first(&ctx).turn_id;
    let status = control.status().await.unwrap();
    let gate = io.actuator.lock().await;
    for (i, name) in ["first", "discard", "last"].into_iter().enumerate() {
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: Envelope {
                    command_id: name.into(),
                    seq: status.next_seq + i as u64,
                    observation_id: None,
                    ..envelope(&status)
                },
                update: Update::Ready(Action::Text(name.into())),
            })
            .unwrap();
    }
    brain
        .unbounded_send(BrainEvent::ToolWithdrawn {
            command_id: "last".into(),
            turn_id: turn_id + 1,
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::ToolWithdrawn {
            command_id: "discard".into(),
            turn_id,
        })
        .unwrap();
    drop(gate);
    until(|| {
        io.brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|i| matches!(i,BrainInput::ToolResult{command_id,..} if command_id=="last"))
    })
    .await;
    let calls: Vec<_> = io
        .brain_inputs
        .lock()
        .unwrap()
        .iter()
        .filter_map(|i| match i {
            BrainInput::ToolResult { command_id, .. } => Some(command_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["first", "last"]);
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    assert_eq!(
        control.status().await.unwrap().generation_id,
        status.generation_id
    );
}

#[tokio::test]
async fn duplex_abort_pauses_and_tool_withdrawn_cancels_pending_review() {
    let io = duplex();
    let control = io.start().await;
    control.command("test".into()).await.unwrap();
    until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let status = control.status().await.unwrap();
    let active = envelope(&status);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: active.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until(|| io.trace.lock().unwrap().contains(&"holding")).await;
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: active,
            update: Update::Cancelled("abort".into()),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Local patch: resuming continues the paused task (a second stream); the
    // new command then replaces it with a third.
    control.resume().await.unwrap();
    control.command("review".into()).await.unwrap();
    until(|| io.brains.lock().unwrap().len() >= 3).await;
    let (ctx, brain2) = io.brains.lock().unwrap()[2].clone();
    let turn_id = TurnAuthority::first(&ctx).turn_id;
    let status2 = control.status().await.unwrap();
    let rev_env = envelope(&status2);
    brain2
        .unbounded_send(BrainEvent::Update {
            envelope: rev_env.clone(),
            update: Update::Ready(Action::Text("rm -rf old".into())),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Reviewing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let review_id = control.status().await.unwrap().review_id.unwrap();
    let mut outcomes = control.review_outcomes();
    brain2
        .unbounded_send(BrainEvent::ToolWithdrawn {
            command_id: rev_env.command_id,
            turn_id,
        })
        .unwrap();
    tokio::task::yield_now().await;
    io.confirm(review_id);
    let (_, res) = timeout(Duration::from_secs(2), outcomes.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(res, Ok(ResultMsg::Failed(r)) if r.contains("cancelled before confirmation")));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn withdrawal_uses_the_turn_that_submitted_the_review_before_admission() {
    for original in [true, false] {
        let io = duplex();
        let control = io.start().await;
        control.command("test".into()).await.unwrap();
        until(|| io.brain_inputs.lock().unwrap().len() >= 2).await;
        let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
        let turn_id = TurnAuthority::first(&ctx).turn_id;
        let origin = envelope(&control.status().await.unwrap());
        // The queued turn transition is read while admission is still in flight.
        for event in [
            BrainEvent::Update {
                envelope: origin.clone(),
                update: Update::Ready(Action::Text("rm -rf old".into())),
            },
            BrainEvent::Finished,
            BrainEvent::TextDelta("next turn".into()),
        ] {
            brain.unbounded_send(event).unwrap();
        }
        until(|| {
            io.scenes
                .lock()
                .unwrap()
                .iter()
                .any(|s| matches!(s.pill, fountaindive::overlay::PillState::Reviewing(_)))
        })
        .await;
        let id = io.last_review().review_id;
        let mut outcomes = control.review_outcomes();
        brain
            .unbounded_send(BrainEvent::ToolWithdrawn {
                command_id: origin.command_id,
                turn_id: if original { turn_id } else { turn_id + 1 },
            })
            .unwrap();
        tokio::task::yield_now().await;
        io.confirm(id);
        let (_, result) = timeout(Duration::from_secs(2), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
        if original {
            assert!(
                matches!(result, Ok(ResultMsg::Failed(r)) if r.contains("cancelled before confirmation"))
            );
        } else {
            assert!(matches!(result, Ok(ResultMsg::Executed { .. })));
        }
        assert_eq!(io.applied.lock().unwrap().len(), usize::from(!original));
    }
}
