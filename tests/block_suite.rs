#[path = "control_support.rs"]
pub mod support;

use fountaindive::{
    control::*,
    desktop::*,
    models::{BrainEvent, BrainInput, ModelBundle, NoopDecider, brain::MotorMode},
    overlay::HudPresentation,
};
use futures::{future::BoxFuture, stream::BoxStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use support::{Harness, config, envelope};
use tokio_util::sync::CancellationToken;

fn text(value: &str) -> ActionBlockStep {
    ActionBlockStep::TypeText { text: value.into() }
}

async fn start(mode: ExecutionMode, enabled: bool) -> (Arc<Harness>, ControlHandle) {
    let io = Arc::new(Harness::default());
    let handle = io
        .start_with_config(ControlConfig {
            execution_mode: mode,
            action_block_enabled: enabled,
            ..config()
        })
        .await;
    (io, handle)
}

async fn submit(handle: &ControlHandle, steps: Vec<ActionBlockStep>) -> ResultMsg {
    handle
        .submit(
            envelope(&handle.status().await.unwrap()),
            Update::Block(ActionBlock::new(steps).unwrap()),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn bounded_opt_in_only() {
    for steps in [vec![], vec![text("a"); ActionBlock::MAX_STEPS + 1], vec![text("a"), text("")]] {
        assert!(ActionBlock::new(steps).is_err());
    }
    for (mode, enabled) in [
        (ExecutionMode::Standard, false),
        (ExecutionMode::Guide, true),
    ] {
        let (io, h) = start(mode, enabled).await;
        assert!(matches!(
            submit(&h, vec![text("a"); 3]).await,
            ResultMsg::Failed(_)
        ));
        assert!(io.applied.lock().unwrap().is_empty());
        assert_eq!(io.captures.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn dry_run_previews_without_actuation() {
    let (io, h) = start(ExecutionMode::DryRun, true).await;
    let click = |x| ActionBlockStep::Click {
        target: fountaindive::models::Target::Point(NormPoint { x, y: 0.5 }),
        button: MouseButton::Left,
        count: 1,
    };
    let steps = vec![click(0.), ActionBlockStep::Wait { ms: 60000 }, click(1.)];
    assert_eq!(
        submit(&h, steps).await,
        ResultMsg::Block(BlockOutcome::Planned { planned_steps: 3 })
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    let HudPresentation::DryRun(previews) = io.preview_surface.presentation() else {
        panic!("missing preview")
    };
    assert_eq!(
        previews
            .iter()
            .map(|p| p.step_index.unwrap().get())
            .collect::<Vec<_>>(),
        [1, 3]
    );
    assert!(matches!(
        previews[1].geometry,
        fountaindive::overlay::PreviewGeometry::Drag {
            from: (-20, _),
            to: (619, _)
        }
    ));
}

#[tokio::test]
async fn standard_executes_in_order() {
    let (io, h) = start(ExecutionMode::Standard, true).await;
    assert_eq!(
        submit(
            &h,
            vec![text("a"), ActionBlockStep::Wait { ms: 1 }, text("b")]
        )
        .await,
        ResultMsg::Block(BlockOutcome::Completed { completed_steps: 3 })
    );
    let applied = io.applied.lock().unwrap();
    assert!(
        matches!(&applied[..], [(_,Primitive::Text(a)),(_,Primitive::Text(b))] if a=="a" && b=="b")
    );
}

/// Local patch: a block holds 20 steps. Filling a five-row table took 16
/// (text, Tab, text...); at 10 it was refused and sent again in three parts.
/// Local patch: a desktop on which every input shows (typing does).
struct Drawing(Arc<Harness>);
impl DesktopBackend for Drawing {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.0.observe(request)
    }
    fn apply(
        &self,
        id: u64,
        p: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.0.pixel.fetch_add(13, Ordering::Relaxed);
        self.0.apply(id, p, token)
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.0.events()
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.0.release_all_inputs()
    }
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

#[tokio::test]
async fn a_sixteen_step_table_fill_runs_as_one_block() {
    let io = Arc::new(Harness::default());
    let h = start_control(
        ControlConfig {
            action_block_enabled: true,
            ..config()
        },
        Arc::new(Drawing(io.clone())),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            motor: io.clone(),
            speech: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    assert_eq!(ActionBlock::MAX_STEPS, 20);
    let steps: Vec<_> = (0..8)
        .flat_map(|row| {
            [
                text(&format!("cell {row}")),
                ActionBlockStep::PressKey { chord: vec!["Tab".into()] },
            ]
        })
        .collect();
    assert_eq!(steps.len(), 16);
    assert_eq!(
        submit(&h, steps).await,
        ResultMsg::Block(BlockOutcome::Completed { completed_steps: 16 })
    );
    let applied = io.applied.lock().unwrap();
    let typed: Vec<_> = applied
        .iter()
        .filter_map(|(_, p)| match p {
            Primitive::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(typed, (0..8).map(|row| format!("cell {row}")).collect::<Vec<_>>());
    assert_eq!(applied.len(), 16);
}

#[tokio::test]
async fn physical_review_only_authorizes_the_held_step() {
    for (mode, completed) in [
        (ExecutionMode::StepConfirm, 0),
        (ExecutionMode::Standard, 1),
    ] {
        let (io, h) = start(mode, true).await;
        let mut outcomes = h.review_outcomes();
        let message = submit(
            &h,
            vec![
                text("first"),
                // Local patch: Enter is no longer held outside sending apps;
                // emptying the Trash still is.
                ActionBlockStep::PressKey {
                    chord: vec!["Shift".into(), "Cmd".into(), "Delete".into()],
                },
                text("tail"),
            ],
        )
        .await;
        assert!(
            matches!(message,ResultMsg::Block(BlockOutcome::Aborted{completed_steps,planned_steps,state:SessionState::Reviewing,..}) if completed_steps==completed && planned_steps==3-completed)
        );
        assert_eq!(io.applied.lock().unwrap().len(), completed);
        io.confirm(io.last_review().review_id);
        let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(2), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Ok(ResultMsg::Executed { .. })));
        assert_eq!(io.applied.lock().unwrap().len(), completed + 1);
    }
}

#[tokio::test]
async fn escape_drains_the_current_step_and_reports_only_applied_input() {
    let (io, h) = start(ExecutionMode::Standard, true).await;
    let stop = async {
        while !io.trace.lock().unwrap().contains(&"holding") {
            tokio::task::yield_now().await;
        }
        io.physical(InputKind::Key {
            key: "Escape".into(),
            pressed: true,
        });
    };
    let (message, ()) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(
            submit(&h, vec![text("a"), text("slow"), text("tail")]),
            stop
        )
    })
    .await
    .unwrap();
    assert!(matches!(
        message,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 1,
            planned_steps: 2,
            state: SessionState::Paused,
            ..
        })
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

struct FaultDesktop(Arc<Harness>);
impl DesktopBackend for FaultDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.0.observe(request)
    }
    fn apply(
        &self,
        id: u64,
        p: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        match &p {
            Primitive::Text(t) if t == "fail" => {
                return Box::pin(async { Err(DesktopError::Backend("input failed".into())) });
            }
            Primitive::Text(t) if t == "unverified" => {
                self.0.fail_capture.store(true, Ordering::Relaxed)
            }
            _ => {}
        }
        self.0.apply(id, p, token)
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.0.events()
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.0.release_all_inputs()
    }
    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

#[tokio::test]
async fn abort_counts_input_that_landed_even_if_capture_failed() {
    for (fault, count) in [("fail", 1), ("unverified", 2)] {
        let io = Arc::new(Harness::default());
        let h = start_control(
            ControlConfig {
                action_block_enabled: true,
                ..config()
            },
            Arc::new(FaultDesktop(io.clone())),
            io.clone(),
            None,
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                motor: io.clone(),
                speech: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        let message = submit(&h, vec![text("a"), text(fault), text("tail")]).await;
        assert!(
            matches!(message,ResultMsg::Block(BlockOutcome::Aborted{completed_steps,planned_steps,..}) if completed_steps==count && planned_steps==3-count)
        );
        assert_eq!(io.applied.lock().unwrap().len(), count);
    }
}

#[test]
fn terse_proposals_are_complete_and_mode_checked() {
    let parse = |line: &str| ActionBlock::parse_terse(line, MotorMode::Grounded);
    assert_eq!(
        parse(r#"type text=" a ; b ""#).unwrap().steps(),
        &[text(" a ; b ")]
    );
    assert!(matches!(
        parse(r#"click target="Save as""#).unwrap().steps(),
        [ActionBlockStep::Click {
            button: MouseButton::Left,
            count: 1,
            ..
        }]
    ));
    assert!(
        matches!(parse(r#"key name="Enter""#).unwrap().steps(),[ActionBlockStep::PressKey{chord}] if chord==&["Enter"])
    );
    for line in [
        "",
        "type text=\"no end",
        "key name=\"\"",
        "click target=\"a\" junk",
        "key name=\"a\"\ntype text=\"b\"",
        "stop",
        r#"type text="ok"; key name="""#,
    ] {
        assert!(parse(line).is_err(), "{line}");
    }
    // Local patch: the block limit is 10 steps; one more is rejected.
    let too_many = vec![r#"key name="a""#; ActionBlock::MAX_STEPS + 1].join("; ");
    assert!(parse(&too_many).is_err(), "{too_many}");
    for line in [
        r#"click target="0.3,0.4""#,
        r#"click x=0.3 y=0.4"#,
        r#"click target="{\"point\":{\"x\":0,\"y\":1}}""#,
    ] {
        assert!(
            parse(line)
                .unwrap_err()
                .to_string()
                .contains("TARGET_MODE_MISMATCH"),
            "{line}"
        );
    }
}

#[tokio::test]
async fn eight_ineffective_actions_pause_even_across_blocks() {
    // Local patch: the ineffective-action limit is eight, not three.
    let (io, h) = start(ExecutionMode::Standard, true).await;
    submit(&h, vec![text("a"), text("b"), text("c")]).await;
    submit(&h, vec![text("d"), text("e"), text("f")]).await;
    let message = submit(&h, vec![text("g"), text("h"), text("tail")]).await;
    assert!(matches!(
        message,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 2,
            planned_steps: 1,
            state: SessionState::Paused,
            ..
        })
    ));
    assert_eq!(h.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(io.applied.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn progress_and_reset_session_break_the_streak() {
    let (io, h) = start(ExecutionMode::Standard, true).await;
    for i in 0..4 {
        if i == 1 {
            io.pixel.store(235, Ordering::Relaxed);
        }
        if i == 2 {
            io.window.store(2, Ordering::Relaxed);
        }
        if i == 3 {
            h.reset_session(SessionResetReason::UserRequested)
                .await
                .unwrap();
        }
        assert_eq!(
            submit(&h, vec![text("a"), text("b")]).await,
            ResultMsg::Block(BlockOutcome::Completed { completed_steps: 2 })
        );
        assert_eq!(h.status().await.unwrap().state, SessionState::Ready);
    }
    assert_eq!(io.applied.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn step_confirm_also_holds_a_leading_wait() {
    let (io, h) = start(ExecutionMode::StepConfirm, true).await;
    let message = submit(&h, vec![ActionBlockStep::Wait { ms: 1 }, text("tail")]).await;
    assert!(matches!(
        message,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 0,
            planned_steps: 2,
            state: SessionState::Reviewing,
            ..
        })
    ));
    let mut outcomes = h.review_outcomes();
    io.confirm(io.last_review().review_id);
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), outcomes.recv())
            .await
            .unwrap()
            .unwrap()
            .1,
        Ok(ResultMsg::Executed { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn brain_receives_block_counts_after_review_without_executing_the_tail() {
    let (io, h) = start(ExecutionMode::Standard, true).await;
    h.command("fill form".into()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while io.brain_inputs.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
        let envelope = envelope(&h.status().await.unwrap());
        let update = Update::Block(
            ActionBlock::parse_terse(
                r#"type text="first"; type text="rm -rf build"; type text="tail""#,
                MotorMode::Grounded,
            )
            .unwrap(),
        );
        io.brains
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .unbounded_send(BrainEvent::Update { envelope, update })
            .unwrap();
        while h.status().await.unwrap().state != SessionState::Reviewing {
            tokio::task::yield_now().await;
        }
        io.confirm(io.last_review().review_id);
        while io.brain_inputs.lock().unwrap().len() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[2],
        BrainInput::ToolResult {
            result: ResultMsg::Block(BlockOutcome::Aborted {
                completed_steps: 2,
                planned_steps: 1,
                ..
            }),
            ..
        }
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn standalone_clicks_count_and_new_focus_between_actions_resets_progress() {
    let (io, h) = start(ExecutionMode::Standard, false).await;
    // Local patch: eight ineffective clicks in a row pause (was three).
    for i in 0..10 {
        if i == 2 {
            io.window.store(9, Ordering::Relaxed);
            h.observe(CaptureRequest::default()).await.unwrap();
        }
        let header = envelope(&h.status().await.unwrap());
        assert!(matches!(
            h.submit(header, support::query_click("File")).await,
            Ok(ResultMsg::Verified(_))
        ));
        let expected = if i == 9 {
            SessionState::Paused
        } else {
            SessionState::Ready
        };
        assert_eq!(h.status().await.unwrap().state, expected);
    }
}

#[tokio::test]
async fn confirmed_keys_count_once_per_physical_approval() {
    let (io, h) = start(ExecutionMode::StepConfirm, true).await;
    let mut outcomes = h.review_outcomes();
    // Local patch: the eighth ineffective action pauses (was the third).
    for index in 1..=8 {
        submit(&h, vec![text("confirmed")]).await;
        io.confirm(io.last_review().review_id);
        let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(2), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Ok(ResultMsg::Executed { .. })));
        assert_eq!(io.applied.lock().unwrap().len(), index);
    }
    assert_eq!(h.status().await.unwrap().state, SessionState::Paused);
}

#[tokio::test]
async fn unconfirmed_step_aborts_block_after_counting_landed_click() {
    use fountaindive::models::{Check, Ctx, ModelError, Verdict, Verify};

    struct Verification(Verdict);
    impl Verify for Verification {
        fn assess(&self, _: Ctx, _: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
            Box::pin(futures::future::ready(Ok(self.0.clone())))
        }
    }

    for (verdict, expected) in [
        (
            Verdict::Contradicted {
                reason: "click missed".into(),
            },
            "click missed",
        ),
        (
            Verdict::Uncertain {
                reason: "unclear".into(),
            },
            "unclear",
        ),
    ] {
        let io = Arc::new(Harness::default());
        let h = start_control(
            ControlConfig {
                action_block_enabled: true,
                ..config()
            },
            io.clone(),
            io.clone(),
            None,
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                motor: io.clone(),
                speech: io.clone(),
                verify: Arc::new(Verification(verdict)),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        let click = ActionBlockStep::Click {
            target: fountaindive::models::Target::Query("Save".into()),
            button: MouseButton::Left,
            count: 1,
        };
        let outcome = submit(&h, vec![click, text("never")]).await;
        assert!(matches!(
            outcome,
            ResultMsg::Block(BlockOutcome::Aborted {
                completed_steps: 1,
                planned_steps: 1,
                reason,
                ..
            }) if reason == expected
        ));
        assert_eq!(io.applied.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn final_ineffective_block_step_reports_paused_instead_of_completed() {
    let (io, h) = start(ExecutionMode::Standard, true).await;
    submit(&h, vec![text("a"), text("b"), text("c")]).await;
    submit(&h, vec![text("d"), text("e")]).await;
    let outcome = submit(&h, vec![text("f"), text("g"), text("h")]).await;
    assert!(matches!(
        outcome,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 3,
            planned_steps: 0,
            state: SessionState::Paused,
            ..
        })
    ));
    assert_eq!(h.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(io.applied.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn brain_can_cancel_block_using_starting_observation_after_step_one() {
    let io = Arc::new(Harness::default());
    let h = io
        .start_with_config(ControlConfig {
            action_block_enabled: true,
            ..config()
        })
        .await;
    h.command("fill".into()).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while io.brain_inputs.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let start_status = h.status().await.unwrap();
    let start_env = envelope(&start_status);
    let tx = io.brains.lock().unwrap()[0].1.clone();
    let block = ActionBlock::new(vec![text("first"), ActionBlockStep::Wait { ms: 2000 }]).unwrap();
    tx.unbounded_send(BrainEvent::Update {
        envelope: start_env.clone(),
        update: Update::Block(block),
    })
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while h.status().await.unwrap().observation_id == start_status.observation_id {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut cancel_env = start_env;
    cancel_env.seq += 1;
    tx.unbounded_send(BrainEvent::Update {
        envelope: cancel_env,
        update: Update::Cancelled("abort block".into()),
    })
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while h.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
