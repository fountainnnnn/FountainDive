#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use fountaindive::{
    audio::{AudioBackend, AudioError, Pcm},
    control::*,
    desktop::{
        Capabilities, CaptureRequest, DesktopBackend, DesktopError, InputEvent, InputKind,
        InputSource, MouseButton, NormPoint, Observation, PointerState, Primitive, Receipt, Rect,
    },
    models::{
        BrainEvent, BrainInput, Ctx, Input, ModelBundle, ModelCapabilities, ModelError, MotorEvent,
        MotorGoal, MotorStatus, NoopDecider, Output, ProfileConfig, Target, TimedPointerState,
        Verdict, verify,
    },
    overlay::{HudCueKind, OverlayEvent, OverlayShape, PillState},
    ui_copy::ERR_DRIFT_CANCELLED,
};
use futures::{Stream, StreamExt, future::BoxFuture, stream::BoxStream};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout};

use support::*;

fn withdraw(command_id: impl Into<String>) -> BrainEvent {
    BrainEvent::ToolWithdrawn {
        command_id: command_id.into(),
        turn_id: 1,
    }
}

#[tokio::test]
async fn stale_generation_or_scene_is_rejected_without_side_effects() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let status = control.status().await.unwrap();
    let trace = io.trace.lock().unwrap().clone();
    let mut generation = envelope(&status);
    generation.generation_id += 1;
    let mut scene = envelope(&status);
    scene.scene_revision += 1;
    for (header, update) in [
        (generation, Update::Ready(Action::Text("stale".into()))),
        (scene, Update::Ready(Action::Clear)),
        (
            envelope(&status),
            Update::SceneDelta {
                base_revision: status.scene_revision + 1,
                changes: vec![],
            },
        ),
    ] {
        let result = control.submit(header, update).await.unwrap();
        assert!(
            matches!(result, ResultMsg::Nack { current_generation, current_revision, .. }
            if current_generation == status.generation_id && current_revision == status.scene_revision)
        );
    }
    assert_eq!(control.status().await.unwrap(), status);
    assert_eq!(*io.trace.lock().unwrap(), trace);
}

#[tokio::test]
async fn capture_excludes_the_hud_and_restores_even_after_a_backend_error() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let frame = control.observe(CaptureRequest::default()).await.unwrap();
    let result = control
        .observe(CaptureRequest {
            monitor_id: Some("missing".into()),
            max_size: None,
        })
        .await;
    assert!(matches!(
        result,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(
        control.status().await.unwrap().observation_id,
        Some(frame.observation_id)
    );
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["hide", "observe", "restore", "hide", "observe", "restore"])
    );
}

// A single voiced packet larger than the onset gate (300 ms at 16 kHz).
// Once awake the dialogue receives raw PCM of any size.
fn voiced_onset() -> Pcm {
    vec![2_048; 4_800]
}

fn duplex_harness() -> Arc<Harness> {
    Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            brain_audio_input: true,
            ..Default::default()
        },
        ..Default::default()
    })
}

async fn dormant_control() -> (Arc<Harness>, ControlHandle) {
    use fountaindive::models::{ConnectionId, brain::history::EpochId};
    let io = duplex_harness();
    let control = io.start().await;
    control
        .command("describe the display".into())
        .await
        .unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: ConnectionId(1),
            prompt_epoch: EpochId(1),
        })
        .unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Listening).await;
    (io, control)
}

#[tokio::test]
async fn instant_commands_accept_client_captures_during_dormancy() {
    for command in ["scroll down", "clear"] {
        let (io, control) = dormant_control().await;
        let before = control.status().await.unwrap();
        let frame = control.observe(CaptureRequest::default()).await.unwrap();
        assert_ne!(before.observation_id, Some(frame.observation_id));
        control.command(command.into()).await.unwrap();
        until_state(&control, SessionState::Listening).await;
        if command == "scroll down" {
            assert!(matches!(
                io.applied.lock().unwrap().as_slice(),
                [(_, Primitive::Scroll { delta: -3, .. })]
            ));
        } else {
            assert!(control.status().await.unwrap().scene_revision > before.scene_revision);
        }
        assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn dormant_wake_drains_hidden_capture_before_presenting_the_next_turn() {
    for voice in [false, true] {
        let (io, control) = dormant_control().await;

        io.trace.lock().unwrap().clear();
        io.stall_capture.store(true, Ordering::Relaxed);
        let observer = control.clone();
        let capture =
            tokio::spawn(async move { observer.observe(CaptureRequest::default()).await });
        until_logged(&io, "capturing").await;
        io.stall_capture.store(false, Ordering::Relaxed);
        if voice {
            io.microphones.lock().unwrap()[0]
                .unbounded_send(voiced_onset())
                .unwrap();
        } else {
            control.command("describe again".into()).await.unwrap();
        }
        let result = timeout(Duration::from_secs(2), capture)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            result,
            Err(ControlError::Model(ModelError::Cancelled))
        ));
        until_inputs(&io, 4).await;
        assert_eq!(io.microphones.lock().unwrap().len(), 1);
        assert_eq!(
            matches!(io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(_)),
            voice
        );
        let trace = io.trace.lock().unwrap();
        let hud: Vec<_> = trace
            .iter()
            .copied()
            .filter(|event| matches!(*event, "hide" | "restore" | "present"))
            .collect();
        assert_eq!(hud, ["hide", "restore", "present", "hide", "restore"]);
    }
}

#[tokio::test]
async fn capture_errors_reach_the_console_before_prompt_and_review_pauses() {
    for phase in ["voice", "command", "confirmation"] {
        let io = duplex_harness();
        let control = io.start().await;
        let mut events = control.events().await.unwrap();
        let fail_capture = || io.fail_capture.store(true, Ordering::Relaxed);
        let result = match phase {
            "voice" => {
                fail_capture();
                io.microphones.lock().unwrap()[0]
                    .unbounded_send(voiced_onset())
                    .unwrap();
                None
            }
            "command" => {
                fail_capture();
                control.command("go".into()).await.err()
            }
            _ => {
                let id = review(&control, delete()).await;
                fail_capture();
                click_confirm(&io, &control, id)
                    .await
                    .err()
                    .map(|error| Arc::try_unwrap(error).unwrap())
            }
        };
        if phase != "voice" {
            assert!(matches!(
                result,
                Some(ControlError::Desktop(DesktopError::Unavailable(_)))
            ));
        }
        until_state(&control, SessionState::Paused).await;
        let mut errors = Vec::new();
        loop {
            match events.try_recv().unwrap() {
                SessionEvent::State(SessionState::Paused) => break,
                SessionEvent::Error(error) => errors.push(error),
                _ => {}
            }
        }
        assert_eq!(errors, ["Desktop unavailable: missing monitor"], "{phase}");
        assert!(io.applied.lock().unwrap().is_empty());
        assert!(io.brains.lock().unwrap().is_empty());
    }
}

/// A review proposal whose frame cannot be captured is reported on the console
/// and pauses the session, like the other capture failures above.
#[tokio::test]
async fn a_capture_error_while_proposing_a_review_reports_and_pauses() {
    let io = duplex_harness();
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    io.fail_capture.store(true, Ordering::Relaxed);
    let result = submit(&control, delete()).await.err();
    assert!(matches!(
        result,
        Some(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    until_state(&control, SessionState::Paused).await;
    let mut errors = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Error(error) = event {
            errors.push(error);
        }
    }
    assert_eq!(errors, ["Desktop unavailable: missing monitor"]);
    assert!(io.applied.lock().unwrap().is_empty());
}

fn semantic(intent: &str, target: &str) -> Update {
    Update::SemanticAction {
        intent: intent.into(),
        target: target.into(),
        expected_effect: "Done".into(),
    }
}

async fn submit(control: &ControlHandle, update: Update) -> Result<ResultMsg, ControlError> {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
}

#[tokio::test]
async fn native_focus_and_paste_bypass_motor_and_use_the_source_observation() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(&control, semantic("focus_window", "Editor"))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)));
    let id = control.status().await.unwrap().observation_id.unwrap();
    let result = submit(&control, semantic("clipboard_paste", "hello"))
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(id, Primitive::Text("hello".into()))]
    );
    let trace = io.trace.lock().unwrap();
    assert!(!trace.contains(&"motor"));
    assert!(trace.contains(&"verify"));
}

/// A desktop that can be captured but not driven, such as native Wayland for
/// now, has no physical-takeover monitoring and no HUD. Nothing may reach the
/// desktop from it: not input, and not the launchers behind semantic actions.
#[tokio::test]
async fn a_capture_only_desktop_can_be_watched_but_never_driven() {
    let io = Arc::new(Harness::default());
    io.capture_only.store(true, Ordering::Relaxed);
    let control = io.start().await;
    control.observe(CaptureRequest::default()).await.unwrap();
    let before = control.status().await.unwrap();
    let query = || Target::Query("OK".into());
    let point = NormPoint { x: 0.5, y: 0.5 };
    let acting = [
        Update::Ready(Action::Move { target: query() }),
        Update::Ready(Action::Click {
            target: query(),
            button: MouseButton::Left,
            count: 1,
        }),
        Update::Ready(Action::Drag {
            from: query(),
            to: query(),
        }),
        Update::Ready(Action::Scroll {
            target: query(),
            delta: 3,
        }),
        Update::Ready(Action::Key {
            chord: vec!["Ctrl".into(), "a".into()],
        }),
        Update::Ready(Action::Text("hello".into())),
        // Each of these would start a process or send input.
        semantic("open_url", "fountaindive-test://never"),
        semantic("launch_app", "fountaindive-no-such-app"),
        semantic("focus_window", "Editor"),
        semantic("clipboard_paste", "hello"),
        semantic("click", "OK"),
        // Even one that would otherwise be held for review first.
        Update::SemanticAction {
            intent: "click".into(),
            target: "OK".into(),
            expected_effect: "Submit payment".into(),
        },
    ];
    for update in acting {
        let result = submit(&control, update.clone()).await;
        assert!(
            matches!(&result, Err(ControlError::Desktop(DesktopError::Unavailable(m)))
                if m.contains("not available")),
            "{update:?} -> {result:?}"
        );
    }
    let after = control.status().await.unwrap();
    assert_eq!(
        (after.state, after.next_seq),
        (before.state, before.next_seq)
    );
    assert!(io.applied.lock().unwrap().is_empty() && io.goals.lock().unwrap().is_empty());
    assert!(!matches!(
        io.scenes
            .lock()
            .unwrap()
            .last()
            .map(|scene| scene.pill.clone()),
        Some(PillState::Reviewing(_))
    ));

    // Looking, drawing and stopping stay available.
    let drawn = submit(
        &control,
        Update::Ready(Action::Circle {
            center: point,
            radius_px: 10.0,
        }),
    )
    .await;
    assert!(drawn.is_ok(), "{drawn:?}");
    let waited = submit(
        &control,
        Update::Ready(Action::Wait(Duration::from_millis(1))),
    )
    .await;
    assert!(waited.is_ok(), "{waited:?}");
    control.observe(CaptureRequest::default()).await.unwrap();
    let stopped = submit(&control, Update::Ready(Action::Stop)).await;
    assert!(stopped.is_ok(), "{stopped:?}");
}

/// The same updates are not refused where input is available.
#[tokio::test]
async fn the_capture_only_check_leaves_a_driveable_desktop_alone() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for update in [
        semantic("clipboard_paste", "hello"),
        Update::Ready(Action::Text("typed".into())),
    ] {
        let result = submit(&control, update).await;
        assert!(result.is_ok(), "{result:?}");
    }
    assert_eq!(io.applied.lock().unwrap().len(), 2);
}

async fn until_state(control: &ControlHandle, state: SessionState) -> ControlStatus {
    timeout(Duration::from_secs(2), async {
        loop {
            let status = control.status().await.unwrap();
            if status.state == state {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("state transition timed out")
}

async fn until_logged(io: &Harness, entry: &str) {
    timeout(Duration::from_secs(2), async {
        while !io.trace.lock().unwrap().contains(&entry) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event timed out")
}

#[tokio::test]
async fn only_physical_motion_over_the_deadband_cancels_even_a_blocked_actuator() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    engage(&io, &control).await;
    let circle = Update::Ready(Action::Circle {
        center: NormPoint { x: 0.5, y: 0.25 },
        radius_px: 8.,
    });
    brain_submit(&io, &control, circle).await;
    let before = control.status().await.unwrap();
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    queue_brain_update(&io, &control, Update::Ready(Action::Text("slow".into()))).await;
    until_logged(&io, "holding").await;
    io.input.push(InputEvent {
        server_time_ms: None,
        source: InputSource::Synthetic,
        at: Instant::now(),
        kind: InputKind::Motion { dx: 300., dy: 300. },
    });
    io.physical(InputKind::Motion { dx: 6., dy: 0. });
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    io.physical(InputKind::Motion { dx: 5., dy: 5. });
    let paused = until_state(&control, SessionState::Paused).await;
    assert!(paused.generation_id > before.generation_id);
    assert!(paused.scene_revision > before.scene_revision);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(matches!(
        control
            .submit(envelope(&before), Update::Ready(Action::Clear))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

fn key(key: &str) -> InputKind {
    InputKind::Key {
        key: key.into(),
        pressed: true,
    }
}

#[tokio::test(start_paused = true)]
async fn double_escape_ignores_synthetic_keys_and_escapes_outside_the_window() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    // Local patch: Esc pauses only a task that is acting; an idle Dive ignores it.
    io.physical(key("Escape"));
    // The owner's double-Esc window is 1 s (DOUBLE_ESCAPE_WINDOW), not the config field.
    tokio::time::advance(Duration::from_millis(1001)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert!(events.try_recv().is_err());
    let active = control.clone();
    let pending = tokio::spawn(async move {
        submit(&active, Update::Ready(Action::Text("slow".into()))).await
    });
    until_logged(&io, "holding").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    io.input.push(InputEvent {
        server_time_ms: None,
        kind: key("Escape"),
        source: InputSource::Synthetic,
        at: Instant::now(),
    });
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    io.physical(key("Escape"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(pending.await.unwrap().is_err());
    while !matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Paused))
    ) {}
    // Local patch: the second Esc stops the task but keeps the app open.
    io.physical(key("Escape"));
    until_state(&control, SessionState::Ready).await;
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Ready))
    ));
    assert!(io.trace.lock().unwrap().contains(&"flush"));
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.applied.lock().unwrap().is_empty());
    io.hud.push(OverlayEvent::StopClicked);
    until_state(&control, SessionState::Ready).await;
    assert_ne!(control.status().await.unwrap().state, SessionState::Terminated);
}

/// Esc twice stops the task but the app stays open and listening, so the next
/// command must run (the brief's "does not quit" rule).
#[tokio::test(start_paused = true)]
async fn a_command_runs_after_double_escape_stops_a_paused_task() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let active = control.clone();
    let pending = tokio::spawn(async move {
        submit(&active, Update::Ready(Action::Text("slow".into()))).await
    });
    until_logged(&io, "holding").await;
    io.physical(key("Escape"));
    until_state(&control, SessionState::Paused).await;
    assert!(pending.await.unwrap().is_err());
    io.physical(key("Escape"));
    until_state(&control, SessionState::Ready).await;
    control.command("describe the display".into()).await.unwrap();
    until_inputs(&io, 2).await;
}

#[tokio::test]
async fn cancelling_pill_edit_pauses_and_discards_late_submission() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::CancelEdit);
    until_state(&control, SessionState::Paused).await;
    io.hud.push(OverlayEvent::ResumeClicked);
    until_state(&control, SessionState::Ready).await;
    io.hud.push(OverlayEvent::SubmitCommand("stale".into()));
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert!(io.brains.lock().unwrap().is_empty());
}

#[tokio::test]
async fn begin_edit_releases_before_focus_and_locks_execution_until_submit_or_resume() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    assert_eq!(
        io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Editing
    );
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["release", "flush", "present"])
    );
    assert!(matches!(
        submit(&control, Update::Ready(Action::Clear)).await,
        Err(ControlError::Blocked(SessionState::Editing))
    ));
    io.hud.push(OverlayEvent::ResumeClicked);
    until_state(&control, SessionState::Ready).await;
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    // Local patch: typing is a takeover only once the agent has acted this turn.
    io.physical(key("a"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
}

// Empty the Trash: still a permanent delete, so it is reviewed.
fn delete() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Shift".into(), "Cmd".into(), "Delete".into()],
    })
}

async fn review(control: &ControlHandle, update: Update) -> u64 {
    let result = submit(control, update).await.unwrap();
    assert!(matches!(result, ResultMsg::Nack { .. }));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Reviewing);
    status.review_id.unwrap()
}

#[tokio::test]
async fn review_frees_the_pointer_before_showing_the_prompt_and_requires_the_matching_id() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, delete()).await;
    assert!(io.applied.lock().unwrap().is_empty());
    {
        let trace = io.trace.lock().unwrap();
        let released = trace.iter().position(|entry| *entry == "release").unwrap();
        let prompt = trace.iter().rposition(|entry| *entry == "present").unwrap();
        assert!(released < prompt);
    }
    assert!(matches!(&io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Reviewing(prompt) if prompt.review_id == id && prompt.deadline > Instant::now()));
    // The user must be able to reach Confirm with the pointer.
    io.physical(InputKind::Motion {
        dx: 260.,
        dy: -380.,
    });
    io.physical(InputKind::Button {
        button: MouseButton::Left,
        pressed: true,
        on_overlay: true,
    });
    assert_eq!(control.status().await.unwrap().review_id, Some(id));
    io.confirm(id + 1);
    assert!(control.resume().await.is_err());
    assert!(matches!(
        submit(&control, Update::Ready(Action::Clear)).await,
        Err(ControlError::Blocked(SessionState::Reviewing))
    ));
    assert!(io.applied.lock().unwrap().is_empty());
    io.confirm(id);
    until_logged(&io, "apply").await;
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Ready);
    assert_eq!(after.review_id, None);
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            // Admission captures once to judge the focused app, then the review.
            3,
            Primitive::Key {
                chord: vec!["Shift".into(), "Cmd".into(), "Delete".into()]
            }
        )]
    );
    io.confirm(id);
    control.status().await.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn changing_the_focus_or_target_pixels_blocks_confirm_and_discards_the_proposal() {
    for focus_changed in [true, false] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let id = review(&control, delete()).await;
        if focus_changed {
            io.window.store(2, Ordering::Relaxed);
        } else {
            io.pixel.store(255, Ordering::Relaxed);
        }
        let result = click_confirm(&io, &control, id).await.unwrap();
        assert_eq!(result, ResultMsg::Failed(ERR_DRIFT_CANCELLED.into()));
        let paused = control.status().await.unwrap();
        assert_eq!(paused.state, SessionState::Paused);
        assert_eq!(paused.review_id, None);
        control.resume().await.unwrap();
        assert!(click_confirm(&io, &control, id).await.is_err());
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_does_not_execute_and_late_confirmation_cannot_revive_review() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(
        &control,
        Update::Ready(Action::Text("sudo rm -rf dir".into())),
    )
    .await;
    tokio::time::advance(config().review_timeout - Duration::from_millis(1)).await;
    assert_eq!(control.status().await.unwrap().review_id, Some(id));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(click_confirm(&io, &control, id).await.is_err());
    io.confirm(id);
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(control.status().await.unwrap().review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_paths_discard_reviews_including_clicks_outside_the_hud() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for event in 0..5 {
        let id = review(&control, delete()).await;
        match event {
            0 => control.cancel_review(id).await.unwrap(),
            1 => io.hud.push(OverlayEvent::CancelClicked(id)),
            2 => io.physical(InputKind::Button {
                button: MouseButton::Left,
                pressed: true,
                on_overlay: false,
            }),
            3 => io.physical(InputKind::Scroll { delta: 1 }),
            _ => io.physical(key("Escape")),
        }
        let status = until_state(&control, SessionState::Paused).await;
        assert_eq!(status.review_id, None);
        control.resume().await.unwrap();
        assert!(click_confirm(&io, &control, id).await.is_err());
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn destructive_intents_labels_shell_commands_and_chords_only_allow_locate_before_approval() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    for update in [
        semantic("Send", "draft"),
        semantic("delete_file", "archive"),
        semantic("clipboard_paste", "mkfs.ext4 /dev/example"),
        Update::Ready(Action::Text("dd if=example of=target".into())),
        delete(),
        Update::Ready(Action::Click {
            target: Target::Query("Send email".into()),
            button: MouseButton::Left,
            count: 1,
        }),
    ] {
        let id = review(&control, update).await;
        control.cancel_review(id).await.unwrap();
        control.resume().await.unwrap();
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(
        io.goals
            .lock()
            .unwrap()
            .iter()
            .all(|g| matches!(g, MotorGoal::Locate { .. }))
    );
    // Local patch: only sends and permanent deletes are reviewed. Everything
    // else, including payment-looking words and Ctrl+Backspace, just runs.
    for update in [
        semantic("Submit", "form"),
        semantic("Purchase", "order"),
        semantic("grant_permission", "share"),
        Update::Ready(Action::Text("chmod 777 file".into())),
        Update::Ready(Action::Key {
            chord: vec!["CTRL".into(), "Backspace".into()],
        }),
    ] {
        let result = submit(&control, update.clone()).await.unwrap();
        assert!(!matches!(result, ResultMsg::Nack { .. }), "{update:?}");
        assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    }
}

#[tokio::test]
async fn emergency_stop_preempts_confirmation_capture_and_restores_the_overlay() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, delete()).await;
    io.stall_capture.store(true, Ordering::Relaxed);
    io.confirm(id);
    until_logged(&io, "capturing").await;
    io.hud.push(OverlayEvent::StopClicked);
    // Local patch: Stop ends the task but keeps the app open (Ready, not Terminated).
    let stopped = until_state(&control, SessionState::Ready).await;
    assert_eq!(stopped.review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
    let trace = io.trace.lock().unwrap();
    // Admission now captures once to judge the focused app, so one more than before.
    assert_eq!(trace.iter().filter(|x| **x == "hide").count(), 3);
    assert_eq!(trace.iter().filter(|x| **x == "restore").count(), 3);
}

#[tokio::test]
async fn destructive_query_waits_for_confirmation_and_uses_the_rechecked_frame() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    control.command("send my draft".into()).await.unwrap();
    let accepted = control.status().await.unwrap();
    hud.cues.lock().unwrap().clear();
    let result = submit(&control, query_click("Send message")).await.unwrap();
    assert!(matches!(result, ResultMsg::Nack { .. }));
    let (scene, context) = hud.last();
    let PillState::Reviewing(review) = scene.pill else {
        panic!("missing local review")
    };
    assert_eq!(context.command.as_deref(), Some("send my draft"));
    assert!(context.review_target().is_some());
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert!(hud.io.applied.lock().unwrap().is_empty());
    assert!(hud.cues.lock().unwrap().is_empty());

    let result = click_confirm(&hud.io, &control, review.review_id)
        .await
        .unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)));
    assert_eq!(hud.last().0.pill, PillState::Running);
    assert_eq!(hud.last().1.command.as_deref(), Some("send my draft"));
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert!(matches!(
        hud.io.applied.lock().unwrap().as_slice(),
        [(4, Primitive::Click { .. })]
    ));
    let cues = hud.cues.lock().unwrap();
    assert!(
        cues.iter()
            .all(|c| c.generation_id == accepted.generation_id)
    );
    assert!(cues.iter().any(|c| matches!(c.kind, HudCueKind::Target(_))));
    assert!(
        cues.iter()
            .any(|c| matches!(c.kind, HudCueKind::Click { at: (140, 369) }))
    );
}

#[tokio::test]
async fn cancelling_during_review_recheck_cannot_leak_action_cues() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    submit(&control, query_click("Delete")).await.unwrap();
    let review = control.status().await.unwrap();
    let id = review.review_id.unwrap();
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert!(hud.last().1.review_target().is_some());
    assert!(hud.io.applied.lock().unwrap().is_empty());
    hud.io
        .stall_capture
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let mut pending = control.review_outcomes();
    hud.io.confirm(id);
    until_logged(&hud.io, "capturing").await;
    control.cancel_review(id).await.unwrap();
    let (attempt, result) = pending.recv().await.unwrap();
    assert_eq!(attempt, id);
    assert!(result.is_err());
    assert_eq!(hud.last().0.pill, PillState::Paused);
    assert!(hud.last().1.command.is_none());
    assert!(hud.last().1.generation_id > review.generation_id);
    assert!(click_confirm(&hud.io, &control, id).await.is_err());
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert!(hud.io.applied.lock().unwrap().is_empty());
    assert!(hud.cues.lock().unwrap().is_empty());
}

#[tokio::test]
async fn confirmed_semantic_send_is_grounded_once_then_verified_against_the_fresh_frame() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, semantic("send", "Send message")).await;
    let result = click_confirm(&io, &control, id).await.unwrap();
    assert!(matches!(
        result,
        ResultMsg::Verified(Evidence {
            observation_id: 4,
            verdict: Verdict::Confirmed { .. },
            ..
        })
    ));
    let applied = io.applied.lock().unwrap();
    let [
        (
            3,
            Primitive::Click {
                point,
                button: MouseButton::Left,
                count: 1,
            },
        ),
    ] = applied.as_slice()
    else {
        panic!("unexpected input {applied:?}")
    };
    assert_eq!(
        point
            .to_pixel(io.checks.lock().unwrap()[0].before.bounds)
            .unwrap(),
        (140, 369)
    );
    assert_eq!(
        *io.goals.lock().unwrap(),
        [MotorGoal::Locate {
            query: Target::Query("Send message".into())
        }]
    );
    let checks = io.checks.lock().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].before.observation_id, 3);
    assert_eq!(checks[0].after.observation_id, 4);
    assert_eq!(checks[0].expected_effect, "Done");
    assert_eq!(
        checks[0].target_roi,
        Some(Rect {
            x: 60,
            y: 309,
            width: 160,
            height: 120
        })
    );
}

#[tokio::test]
async fn grounded_click_confirms_a_change_inside_its_box_without_a_visual_worker() {
    let io = Arc::new(Harness::default());
    let profile: ProfileConfig =
        toml::from_str("adapter='systemone'\nendpoint='http://127.0.0.1:1'").unwrap();
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: verify::build(&profile, None).unwrap(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let before = control.observe(CaptureRequest::default()).await.unwrap();
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: before.observation_id,
            point: NormPoint { x: 0.7, y: 0.5 },
            bounds: Some(Rect {
                x: 290,
                y: 240,
                width: 140,
                height: 30,
            }),
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    // The changed pixel at (31, 23) lies inside the target box, over 80
    // desktop pixels left of the click on this downscaled capture.
    io.pixel.store(255, Ordering::Relaxed);
    let result = submit(&control, query_click("Downloads")).await.unwrap();
    assert!(
        matches!(
            result,
            ResultMsg::Verified(Evidence {
                verdict: Verdict::Confirmed { .. },
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn drag_verifies_both_target_boxes_clipped_to_the_captured_display() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.observe(CaptureRequest::default()).await.unwrap();
    let target = |point, bounds| MotorEvent::Target {
        observation_id: before.observation_id,
        point,
        bounds: Some(bounds),
    };
    *io.motor_events.lock().unwrap() = Some(vec![
        target(
            NormPoint { x: 0., y: 0. },
            Rect {
                x: -40,
                y: 0,
                width: 70,
                height: 60,
            },
        ),
        target(
            NormPoint { x: 0.5, y: 0.5 },
            Rect {
                x: 260,
                y: 220,
                width: 60,
                height: 80,
            },
        ),
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let action = Action::Drag {
        from: Target::Query("handle".into()),
        to: Target::Query("panel".into()),
    };
    let result = submit(&control, Update::Ready(action)).await.unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: -20,
            y: 10,
            width: 340,
            height: 290
        })
    );
}

#[tokio::test]
async fn confirmed_drag_verifies_the_full_union_of_both_pinned_boxes() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::StepConfirm,
            ..config()
        })
        .await;
    let drag = Update::Ready(Action::Drag {
        from: Target::Query(r#"{"bounds":{"x":10,"y":310,"width":81,"height":51}}"#.into()),
        to: Target::Query(r#"{"bounds":{"x":300,"y":60,"width":121,"height":81}}"#.into()),
    });
    let id = review(&control, drag).await;
    let result = click_confirm(&io, &control, id).await.unwrap();
    assert!(matches!(result, ResultMsg::Verified(_)), "{result:?}");
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: 10,
            y: 60,
            width: 411,
            height: 301,
        })
    );
}

#[tokio::test]
async fn stale_motor_observation_cannot_inject_into_a_different_frame() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: 77,
            point: NormPoint { x: 0., y: 0. },
            bounds: None,
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    let result = submit(
        &control,
        Update::Ready(Action::Move {
            target: Target::Query("icon".into()),
        }),
    )
    .await;
    assert!(matches!(result, Ok(ResultMsg::Nack { .. })));
    assert!(io.applied.lock().unwrap().is_empty());
}

fn samples() -> Vec<MotorEvent> {
    let row = |ms, x, left, scroll| TimedPointerState {
        offset: Duration::from_millis(ms),
        state: PointerState {
            point: NormPoint { x, y: 0.5 },
            left,
            right: false,
            scroll,
        },
    };
    vec![
        MotorEvent::Samples {
            observation_id: 1,
            timed_pointer_states: vec![row(0, 0.2, true, 0), row(500, 0.9, false, 3)],
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]
}

async fn trajectory() -> (
    Arc<Harness>,
    ControlHandle,
    tokio::task::JoinHandle<Result<ResultMsg, ControlError>>,
) {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        motor_events: std::sync::Mutex::new(Some(samples())),
        ..Default::default()
    });
    let control = io.start().await;
    let active = control.clone();
    let pending = tokio::spawn(async move {
        submit(
            &active,
            Update::Ready(Action::Drag {
                from: Target::Query("handle".into()),
                to: Target::Query("panel".into()),
            }),
        )
        .await
    });
    timeout(Duration::from_secs(1), async {
        while io.applied.lock().unwrap().len() < 2 {
            assert!(
                !pending.is_finished(),
                "trajectory ended before button down"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (io, control, pending)
}

#[tokio::test(start_paused = true)]
async fn timed_trajectory_applies_button_edges_and_scroll_once_at_capture_offsets() {
    let (io, _control, pending) = trajectory().await;
    tokio::time::advance(Duration::from_millis(499)).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(matches!(
        pending.await.unwrap().unwrap(),
        ResultMsg::Verified(_)
    ));
    let end = NormPoint { x: 0.9, y: 0.5 };
    assert_eq!(
        io.checks.lock().unwrap()[0].target_roi,
        Some(Rect {
            x: 108,
            y: 250,
            width: 448,
            height: 1
        })
    );
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (
                1,
                Primitive::Move {
                    point: NormPoint { x: 0.2, y: 0.5 }
                }
            ),
            (
                1,
                Primitive::Press {
                    button: MouseButton::Left
                }
            ),
            (1, Primitive::Move { point: end }),
            (
                1,
                Primitive::Release {
                    button: MouseButton::Left
                }
            ),
            (
                1,
                Primitive::Scroll {
                    target: end,
                    delta: 3
                }
            ),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn physical_takeover_drops_remaining_motor_rows_during_held_drag() {
    // Local patch: physical input is a takeover only once the agent has acted in
    // this turn, so the drag is proposed by the model after an earlier action.
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        motor_events: std::sync::Mutex::new(Some(samples())),
        ..Default::default()
    });
    let control = io.start().await;
    engage(&io, &control).await;
    // The motor's rows name the frame the model last saw.
    let seen = control.status().await.unwrap().observation_id.unwrap();
    let rows = samples()
        .into_iter()
        .map(|event| match event {
            MotorEvent::Samples {
                timed_pointer_states,
                ..
            } => MotorEvent::Samples {
                observation_id: seen,
                timed_pointer_states,
            },
            other => other,
        })
        .collect();
    *io.motor_events.lock().unwrap() = Some(rows);
    queue_brain_update(
        &io,
        &control,
        Update::Ready(Action::Drag {
            from: Target::Query("handle".into()),
            to: Target::Query("panel".into()),
        }),
    )
    .await;
    timeout(Duration::from_secs(1), async {
        while io.applied.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    io.physical(InputKind::Motion { dx: -10., dy: 0. });
    until_state(&control, SessionState::Paused).await;
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(
        io.tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token.is_cancelled())
    );
    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(io.applied.lock().unwrap().len(), 2);
    assert!(!io.trace.lock().unwrap().contains(&"verify"));
}

async fn until_inputs(io: &Harness, count: usize) {
    timeout(Duration::from_secs(2), async {
        while io.brain_inputs.lock().unwrap().len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("brain input timed out");
}

async fn queue_brain_update(io: &Harness, control: &ControlHandle, update: Update) -> String {
    let envelope = envelope(&control.status().await.unwrap());
    let command_id = envelope.command_id.clone();
    io.brains
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .1
        .unbounded_send(BrainEvent::Update { envelope, update })
        .unwrap();
    command_id
}

async fn brain_submit(io: &Harness, control: &ControlHandle, update: Update) -> ResultMsg {
    let offset = io.brain_inputs.lock().unwrap().len();
    let id = queue_brain_update(io, control, update).await;
    until_inputs(io, offset + 2).await;
    let status = control.status().await.unwrap();
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { command_id, result, .. } = &inputs[offset] else {
        panic!("expected Brain tool result");
    };
    assert_eq!(command_id, &id);
    assert!(matches!(&inputs[offset + 1],
        BrainInput::Observation { observation, scene_revision }
        if Some(observation.observation_id) == status.observation_id
            && *scene_revision == status.scene_revision));
    result.clone()
}

/// Start a model turn and let the agent act once. Local patch: physical input
/// only counts as a takeover after the agent has acted in the current turn.
async fn engage(io: &Harness, control: &ControlHandle) {
    control.command("go".into()).await.unwrap();
    until_inputs(io, 2).await;
    // Clear needs no timer, so this also works with the clock paused.
    assert!(matches!(
        brain_submit(io, control, Update::Ready(Action::Clear)).await,
        ResultMsg::Executed { .. }
    ));
}

fn repeat_nack(status: &ControlStatus) -> ResultMsg {
    ResultMsg::Nack {
        reason: "Repeated identical desktop action blocked. Inspect the screen or try a different approach.".into(),
        current_generation: status.generation_id,
        current_revision: status.scene_revision,
    }
}

#[tokio::test]
async fn brain_waits_can_repeat_without_injecting_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("wait".into()).await.unwrap();
    until_inputs(&io, 2).await;
    for _ in 0..6 {
        let update = Update::Ready(Action::Wait(Duration::from_millis(1)));
        assert!(matches!(
            brain_submit(&io, &control, update).await,
            ResultMsg::Executed { .. }
        ));
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
}

struct AdvancingDesktop(Arc<Harness>);

impl DesktopBackend for AdvancingDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.0.observe(request)
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let inner = self.0.clone();
        Box::pin(async move {
            let receipt = inner.apply(id, primitive, token).await?;
            inner.pixel.fetch_add(37, Ordering::Relaxed);
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.0.as_ref())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.0.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

async fn start_responsive(io: &Arc<Harness>) -> ControlHandle {
    start_control(
        config(),
        Arc::new(AdvancingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn twelfth_brain_click_or_text_is_blocked_and_a_different_action_can_execute() {
    // Local patch: an identical action is blocked after 12 repeats (was 4).
    const LIMIT: usize = 12;
    let clicks: Vec<_> = (0..LIMIT)
        .map(|step| {
            Update::Ready(Action::Click {
                target: Target::Point(NormPoint {
                    x: 0.25 + 0.001 * step as f64,
                    y: 0.5,
                }),
                button: MouseButton::Left,
                count: 1,
            })
        })
        .collect();
    let texts: Vec<_> = (0..LIMIT)
        .map(|_| Update::Ready(Action::Text("repeat".into())))
        .collect();
    for mut updates in [clicks, texts] {
        let last = updates.pop().unwrap();
        let io = Arc::new(Harness::default());
        let control = start_responsive(&io).await;
        control.command("repeat".into()).await.unwrap();
        until_inputs(&io, 2).await;
        for (index, update) in updates.into_iter().enumerate() {
            assert!(matches!(
                brain_submit(&io, &control, update).await,
                ResultMsg::Executed { .. } | ResultMsg::Verified(_)
            ));
            assert_eq!(io.applied.lock().unwrap().len(), index + 1);
        }
        for action in [Action::Inspect { target: None }, Action::Clear] {
            assert!(matches!(
                brain_submit(&io, &control, Update::Ready(action)).await,
                ResultMsg::Executed { .. }
            ));
        }
        let invalid = Update::Ready(Action::Key { chord: vec![] });
        assert_eq!(
            brain_submit(&io, &control, invalid).await,
            ResultMsg::Failed("Empty key chord".into())
        );
        let before = control.status().await.unwrap();
        assert_eq!(
            brain_submit(&io, &control, last).await,
            repeat_nack(&before)
        );
        assert_eq!(io.applied.lock().unwrap().len(), LIMIT - 1);
        let after = control.status().await.unwrap();
        assert_eq!(after.state, SessionState::Running);
        assert_eq!(after.generation_id, before.generation_id);
        assert_eq!(after.observation_id, before.observation_id);

        let different = Update::Ready(Action::Text("different".into()));
        assert!(matches!(
            brain_submit(&io, &control, different).await,
            ResultMsg::Executed { .. }
        ));
        assert_eq!(io.applied.lock().unwrap().len(), LIMIT);
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    }
}

#[tokio::test]
async fn a_new_command_gets_its_own_repeat_streak() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let update = Update::Ready(Action::Text("repeat".into()));
    for command in ["first", "second"] {
        let inputs = io.brain_inputs.lock().unwrap().len();
        let before = control.status().await.unwrap().generation_id;
        control.command(command.into()).await.unwrap();
        until_inputs(&io, inputs + 2).await;
        assert!(control.status().await.unwrap().generation_id > before);
        for _ in 0..3 {
            assert!(matches!(
                brain_submit(&io, &control, update.clone()).await,
                ResultMsg::Executed { .. }
            ));
        }
    }
    assert_eq!(io.applied.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn direct_desktop_submissions_are_exempt_from_the_repeat_guard() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    for _ in 0..6 {
        assert!(matches!(
            submit(&control, Update::Ready(Action::Text("repeat".into()))).await,
            Ok(ResultMsg::Executed { .. })
        ));
    }
    assert_eq!(io.applied.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn each_physically_confirmed_brain_action_counts_once() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    control.command("review each action".into()).await.unwrap();
    until_inputs(&io, 2).await;
    // Local patch: the repeat guard blocks the 12th identical action (was the 4th).
    for applied in 0..11 {
        io.trace.lock().unwrap().clear();
        let command_id = queue_brain_update(&io, &control, delete()).await;
        until_logged(&io, "present").await;
        let reviewing = control.status().await.unwrap();
        assert_eq!(reviewing.state, SessionState::Reviewing);
        assert_eq!(io.applied.lock().unwrap().len(), applied);
        io.confirm(reviewing.review_id.unwrap());
        let result_index = 2 + applied * 2;
        until_inputs(&io, result_index + 2).await;
        assert!(matches!(&io.brain_inputs.lock().unwrap()[result_index],
            BrainInput::ToolResult { command_id: id, result: ResultMsg::Executed { .. }, .. }
            if id == &command_id));
    }
    let before = control.status().await.unwrap();
    assert_eq!(
        brain_submit(&io, &control, delete()).await,
        repeat_nack(&before)
    );
    assert_eq!(io.applied.lock().unwrap().len(), 11);
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert_eq!(after.review_id, None);
}

#[tokio::test]
async fn new_command_fences_old_brain_and_tool_result_returns_to_active_stream() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let old = control.status().await.unwrap();
    let first = io.brains.lock().unwrap()[0].0.clone();
    assert_eq!(old.generation_id, first.generation_id);
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    assert!(first.cancellation_token.is_cancelled());
    io.hud.push(OverlayEvent::SubmitCommand("second".into()));
    until_inputs(&io, 4).await;
    let current = control.status().await.unwrap();
    assert!(current.generation_id > old.generation_id);
    assert_eq!(current.state, SessionState::Running);
    assert!(matches!(io.brain_inputs.lock().unwrap().as_slice(),
        [BrainInput::Text(a), BrainInput::Observation { .. }, BrainInput::Text(b),
         BrainInput::Observation { observation, scene_revision }]
        if a == "first" && b == "second" && Some(observation.observation_id) == current.observation_id
        && *scene_revision == current.scene_revision));
    let (ctx, events) = io.brains.lock().unwrap()[1].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&old),
            update: Update::Ready(Action::Text("stale".into())),
        })
        .unwrap();
    until_inputs(&io, 5).await;
    assert!(matches!(
        io.brain_inputs.lock().unwrap()[4],
        BrainInput::ToolResult {
            result: ResultMsg::Nack { .. },
            ..
        }
    ));
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&current),
            update: Update::Ready(Action::Text("written".into())),
        })
        .unwrap();
    until_logged(&io, "apply").await;
    timeout(Duration::from_secs(2), async {
        while !io.brain_inputs.lock().unwrap().iter().any(|i| {
            matches!(
                i,
                BrainInput::ToolResult {
                    result: ResultMsg::Executed { .. },
                    ..
                }
            )
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    events.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    io.physical(key("Space"));
    until_state(&control, SessionState::Paused).await;
    assert!(ctx.cancellation_token.is_cancelled());
}

#[tokio::test]
async fn final_speech_starts_brain_and_review_returns_only_the_confirmed_tool_result() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![1]).unwrap();
    mic.unbounded_send(vec![2]).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "draft")
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    events
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: delete(),
        })
        .unwrap();
    let waiting = until_state(&control, SessionState::Reviewing).await;
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
    click_confirm(&io, &control, waiting.review_id.unwrap())
        .await
        .unwrap();
    until_inputs(&io, 3).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[2],
        BrainInput::ToolResult { command_id, result: ResultMsg::Executed { .. }, .. } if command_id == &header.command_id));
    control.stop().await.unwrap();
    assert!(
        io.speech_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|token| token.is_cancelled())
    );
}

#[tokio::test]
async fn duplex_speech_forwards_pcm_and_barge_in_flushes_playback() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    mic.unbounded_send(vec![7, 6]).unwrap();
    until_inputs(&io, 3).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(pcm) if pcm == &[7, 6])
    );
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Audio(vec![4])).unwrap();
    until_logged(&io, "play").await;
    io.trace.lock().unwrap().clear();
    mic.unbounded_send(vec![1]).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(ctx.cancellation_token.is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"flush"));
    // The same recognizer that noticed speech owns the start of this utterance.
    mic.unbounded_send(vec![2]).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 5).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[3], BrainInput::Text(s) if s == "draft"));
    control.stop().await.unwrap();
    assert!(
        io.speech_tokens
            .lock()
            .unwrap()
            .iter()
            .all(|t| t.is_cancelled())
    );
}

#[tokio::test]
async fn brain_barge_in_keeps_both_halves_of_the_utterance_on_one_dialogue() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    // Local patch: physical input is a takeover only once the agent has acted.
    brain_submit(&io, &control, Update::Ready(Action::Clear)).await;
    let before = control.status().await.unwrap();
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![4])).unwrap();
    until_logged(&io, "play").await;
    // The server hears the start of the utterance before reporting interruption.
    mic.unbounded_send(vec![6]).unwrap();
    until_inputs(&io, 5).await;
    io.trace.lock().unwrap().clear();
    let mut events = control.events().await.unwrap();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    until_logged(&io, "flush").await;
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Running);
    assert!(events.try_recv().is_err());
    assert!(!ctx.cancellation_token.is_cancelled());
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.observation_id, None);
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    mic.unbounded_send(vec![7]).unwrap();
    until_inputs(&io, 6).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(matches!(&io.brain_inputs.lock().unwrap()[4..],
        [BrainInput::Audio(first), BrainInput::Audio(rest)] if first == &[6] && rest == &[7]));
    assert!(matches!(
        control
            .submit(
                envelope(&before),
                Update::Ready(Action::Text("late".into()))
            )
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
    io.physical(key("Key"));
    until_state(&control, SessionState::Paused).await;
    assert!(ctx.cancellation_token.is_cancelled());
    // Local patch: a pause keeps listening, so the user can say what next.
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

#[tokio::test]
async fn brain_barge_in_without_a_microphone_returns_to_ready() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("first".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
    io.trace.lock().unwrap().clear();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    until_logged(&io, "flush").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert!(ctx.cancellation_token.is_cancelled());
    control.command("next".into()).await.unwrap();
    until_inputs(&io, 4).await;
}

#[tokio::test(start_paused = true)]
async fn live_interruption_or_tool_cancellation_preempts_a_blocked_action() {
    for cancel_tool in [false, true] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("go".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
        let envelope = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: envelope.clone(),
                update: Update::Ready(Action::Text("slow".into())),
            })
            .unwrap();
        until_logged(&io, "holding").await;
        let token = io.tokens.lock().unwrap()[0].clone();
        let mut events = control.events().await.unwrap();
        brain
            .unbounded_send(BrainEvent::TextDelta("queued text".into()))
            .unwrap();
        brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: Envelope {
                    command_id: "queued".into(),
                    seq: envelope.seq + 1,
                    ..envelope.clone()
                },
                update: Update::Ready(Action::Text("sibling".into())),
            })
            .unwrap();
        brain
            .unbounded_send(if cancel_tool {
                withdraw(envelope.command_id)
            } else {
                BrainEvent::Interrupted
            })
            .unwrap();
        timeout(Duration::from_secs(1), token.cancelled())
            .await
            .unwrap();
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        assert!(!ctx.cancellation_token.is_cancelled());
        if cancel_tool {
            until_inputs(&io, 4).await;
            assert!(
                matches!(events.try_recv(), Ok(SessionEvent::Text(text)) if text == "queued text")
            );
            assert!(matches!(&io.brain_inputs.lock().unwrap()[2],
                BrainInput::ToolResult {command_id, ..} if command_id == "queued"));
            assert!(matches!(io.applied.lock().unwrap().as_slice(),
                [(_, Primitive::Text(text))] if text == "sibling"));
        } else {
            assert!(!io.trace.lock().unwrap().contains(&"play"));
            assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
            assert!(io.applied.lock().unwrap().is_empty());
        }
        assert!(events.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn ordinary_brain_events_resume_in_order_after_a_busy_job() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let mut events = control.events().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    queue_brain_update(
        &io,
        &control,
        Update::Ready(Action::Wait(Duration::from_secs(1))),
    )
    .await;
    for text in ["one", "two", "three"] {
        brain
            .unbounded_send(BrainEvent::TextDelta(text.into()))
            .unwrap();
    }
    tokio::task::yield_now().await;
    assert!(events.try_recv().is_err());
    tokio::time::advance(Duration::from_secs(1)).await;
    for expected in ["one", "two", "three"] {
        assert!(matches!(events.recv().await, Ok(SessionEvent::Text(s)) if s == expected));
    }
}

#[tokio::test(start_paused = true)]
async fn an_overfull_queue_cannot_hide_a_withdrawal_and_allow_confirmation() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    queue_brain_update(&io, &control, delete()).await;
    let waiting = until_state(&control, SessionState::Reviewing).await;
    let mut events = control.events().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    for _ in 0..257 {
        brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    }
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    assert!(
        matches!(events.recv().await, Ok(SessionEvent::Error(error)) if error.contains("queued events"))
    );
    // Remote brain failures must never dismiss a pending human review.
    assert_eq!(control.status().await.unwrap(), waiting);
    assert_eq!(
        click_confirm(&io, &control, waiting.review_id.unwrap())
            .await
            .unwrap(),
        ResultMsg::Failed("Tool call cancelled before confirmation".into())
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn ordinary_brain_cancellation_still_pauses_an_audio_capable_gateway() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    queue_brain_update(&io, &control, Update::Cancelled("abort".into())).await;
    until_state(&control, SessionState::Paused).await;
    assert!(
        io.brains.lock().unwrap()[0]
            .0
            .cancellation_token
            .is_cancelled()
    );
}

#[tokio::test]
async fn withdrawn_brain_tool_stays_in_review_but_cannot_be_confirmed() {
    for (interrupted, simultaneous_confirm) in [(false, false), (true, false), (false, true)] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("go".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let (ctx, brain) = io.brains.lock().unwrap()[0].clone();
        let header = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: header.clone(),
                update: delete(),
            })
            .unwrap();
        let waiting = until_state(&control, SessionState::Reviewing).await;
        brain
            .unbounded_send(BrainEvent::TextDelta("queued".into()))
            .unwrap();
        brain
            .unbounded_send(if interrupted {
                BrainEvent::Interrupted
            } else {
                withdraw(header.command_id)
            })
            .unwrap();
        if !simultaneous_confirm {
            tokio::task::yield_now().await;
            assert_eq!(control.status().await.unwrap(), waiting);
            assert!(!ctx.cancellation_token.is_cancelled());
        }
        assert_eq!(
            click_confirm(&io, &control, waiting.review_id.unwrap())
                .await
                .unwrap(),
            ResultMsg::Failed("Tool call cancelled before confirmation".into())
        );
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        assert!(io.applied.lock().unwrap().is_empty());
        assert!(ctx.cancellation_token.is_cancelled());
    }
}

#[tokio::test]
async fn unrelated_tool_cancellation_cannot_withdraw_a_local_or_different_review() {
    for local in [false, true] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("go".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let id = if local {
            review(&control, delete()).await
        } else {
            queue_brain_update(&io, &control, delete()).await;
            until_state(&control, SessionState::Reviewing)
                .await
                .review_id
                .unwrap()
        };
        let (_, brain) = io.brains.lock().unwrap()[0].clone();
        let queued = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: queued.clone(),
                update: Update::Ready(Action::Text("withdrawn".into())),
            })
            .unwrap();
        brain.unbounded_send(withdraw(queued.command_id)).unwrap();
        if local {
            brain.unbounded_send(BrainEvent::Interrupted).unwrap();
        }
        assert!(matches!(
            click_confirm(&io, &control, id).await,
            Ok(ResultMsg::Executed { .. })
        ));
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        assert_eq!(
            io.brain_inputs.lock().unwrap().len(),
            if local { 2 } else { 4 }
        );
    }
}

struct StalledAudio {
    io: Arc<Harness>,
    capture: Events<Result<Pcm, AudioError>>,
    fail_flush: bool,
}

impl AudioBackend for StalledAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        Box::pin(self.capture.stream())
    }
    fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.io.log("play");
        Box::pin(std::future::pending())
    }
    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async {
            self.io.log("flushing");
            tokio::time::sleep(Duration::from_millis(100)).await;
            if self.fail_flush {
                return Err(AudioError::Playback("device lost".into()));
            }
            Ok(())
        })
    }
    fn is_playing(&self) -> bool {
        false
    }
}

async fn with_stalled_audio(
    io: &Arc<Harness>,
    fail_flush: bool,
) -> (ControlHandle, Arc<StalledAudio>) {
    let audio = Arc::new(StalledAudio {
        io: io.clone(),
        capture: Events::default(),
        fail_flush,
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    (control, audio)
}

#[tokio::test(start_paused = true)]
async fn physical_input_during_local_speech_cleanup_still_takes_over() {
    for kind in [
        key("Key"),
        InputKind::Motion { dx: 10., dy: 0. },
        InputKind::Button {
            button: MouseButton::Left,
            pressed: true,
            on_overlay: false,
        },
        InputKind::Scroll { delta: 1 },
    ] {
        // Local patch: only a brain that takes the audio itself is barged in
        // on by the sound of speech; with a separate recognizer the words
        // reach the running model instead. The cleanup under test is the
        // duplex barge-in.
        let io = Arc::new(Harness {
            capabilities: ModelCapabilities {
                speech_input: true,
                brain_audio_input: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let (control, audio) = with_stalled_audio(&io, false).await;
        audio.capture.push(Ok(vec![3]));
        until_inputs(&io, 2).await;
        // Local patch: physical input is a takeover only once the agent has acted.
        brain_submit(&io, &control, Update::Ready(Action::Clear)).await;
        audio.capture.push(Ok(vec![1]));
        until_logged(&io, "flushing").await;
        tokio::time::advance(Duration::from_millis(50)).await;
        io.physical(kind);
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
        assert!(
            io.brains.lock().unwrap()[0]
                .0
                .cancellation_token
                .is_cancelled()
        );
        // Local patch: a pause keeps listening, so the user can say what next.
        assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    }
}

#[tokio::test]
async fn microphone_capture_errors_reach_subscribers_but_normal_eof_is_quiet() {
    let io = duplex_harness();
    let (control, audio) = with_stalled_audio(&io, false).await;
    let mut events = control.events().await.unwrap();
    audio
        .capture
        .push(Err(AudioError::Capture("device lost".into())));
    until_state(&control, SessionState::Ready).await;
    assert!(
        matches!(events.try_recv(), Ok(SessionEvent::Error(s)) if s == "Audio capture failed: device lost")
    );
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Ready))
    ));
    assert!(events.try_recv().is_err());

    let io = duplex_harness();
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    io.microphones.lock().unwrap().clear();
    until_state(&control, SessionState::Ready).await;
    assert!(matches!(
        events.try_recv(),
        Ok(SessionEvent::State(SessionState::Ready))
    ));
    assert!(events.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn failed_flush_during_barge_in_reports_the_backend_error_and_stays_paused() {
    let io = duplex_harness();
    let (control, audio) = with_stalled_audio(&io, true).await;
    audio.capture.push(Ok(voiced_onset()));
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    let mut events = control.events().await.unwrap();
    brain.unbounded_send(BrainEvent::Audio(vec![43])).unwrap();
    brain
        .unbounded_send(BrainEvent::TextDelta("stale".into()))
        .unwrap();
    brain.unbounded_send(BrainEvent::Interrupted).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), events.recv()).await.unwrap().unwrap(),
        SessionEvent::Error(error) if error == "Audio playback failed: device lost"
    ));
    assert!(matches!(
        events.recv().await,
        Ok(SessionEvent::State(SessionState::Paused))
    ));
    assert!(io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn continuous_motor_supplies_fresh_frames_after_a_slow_reader_drains_the_queue() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            continuous_motor: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let update = Update::Ready(Action::Move {
        target: Target::Query("icon".into()),
    });
    let result = timeout(Duration::from_secs(1), submit(&control, update))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(result, ResultMsg::Executed { .. }));
    assert_eq!(
        *io.applied.lock().unwrap(),
        [(
            3,
            Primitive::Move {
                point: NormPoint { x: 0.4, y: 0.5 }
            }
        )]
    );
}

#[tokio::test]
async fn stop_takes_effect_even_if_the_review_window_never_finishes_drawing() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.stall_prompt.store(true, Ordering::Relaxed);
    let active = control.clone();
    let proposal = tokio::spawn(async move { submit(&active, delete()).await });
    until_logged(&io, "drawing").await;
    assert!(io.trace.lock().unwrap().contains(&"release"));
    io.hud.push(OverlayEvent::StopClicked);
    // Local patch: Stop ends the task but keeps the app open (Ready, not Terminated).
    let result = timeout(Duration::from_secs(2), proposal)
        .await
        .expect("stop timed out")
        .unwrap();
    assert!(result.is_err());
    let stopped = control.status().await.unwrap();
    assert_eq!(stopped.state, SessionState::Ready);
    assert_eq!(stopped.review_id, None);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn start_subscribes_to_both_sources_before_returning_the_handle() {
    let io = Arc::new(Harness::default());
    let _control = io.start().await;
    let trace = io.trace.lock().unwrap();
    assert!(trace.contains(&"monitor") && trace.contains(&"hud"));
}

#[tokio::test(start_paused = true)]
async fn deadline_cancels_a_stalled_backend_and_releases_held_inputs() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(&control, Update::Ready(Action::Text("slow".into()))).await;
    assert!(matches!(
        result,
        Err(ControlError::Model(ModelError::DeadlineExceeded))
    ));
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.trace.lock().unwrap().contains(&"release"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_wait_action_cannot_outlive_the_action_deadline() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let result = submit(
        &control,
        Update::Ready(Action::Wait(Duration::from_secs(120))),
    )
    .await;
    assert!(matches!(
        result,
        Err(ControlError::Model(ModelError::DeadlineExceeded))
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn keyboard_takeover_preempts_a_stalled_canvas_update() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    engage(&io, &control).await;
    io.stall_canvas.store(true, Ordering::Relaxed);
    queue_brain_update(
        &io,
        &control,
        Update::Ready(Action::Label {
            at: NormPoint { x: 0.5, y: 0.4 },
            text: "here".into(),
        }),
    )
    .await;
    until_logged(&io, "canvas").await;
    io.physical(key("a"));
    until_state(&control, SessionState::Paused).await;
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
}

#[tokio::test]
async fn finishing_a_voice_turn_retires_its_generation_before_the_next_utterance() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![3])
        .unwrap();
    until_inputs(&io, 2).await;
    let first = control.status().await.unwrap();
    let (old, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Finished).unwrap();
    let idle = until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(old.cancellation_token.is_cancelled());
    assert!(idle.generation_id > first.generation_id);
    io.microphones
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .unbounded_send(vec![3])
        .unwrap();
    until_inputs(&io, 4).await;
    let mut stale = envelope(&first);
    stale.observation_id = None;
    assert!(matches!(
        control
            .submit(stale, Update::Ready(Action::Text("old".into())))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_command_supersedes_in_flight_and_queued_work_from_other_handles() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let first = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&first, Update::Ready(Action::Text("slow".into()))).await },
        );
    until_logged(&io, "holding").await;
    let header = envelope(&control.status().await.unwrap());
    let queued = control.submit(header, Update::Ready(Action::Text("queued".into())));
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());
    control.command("replace both".into()).await.unwrap();
    let status = control.status().await.unwrap();
    assert!(matches!(
        pending.await.unwrap(),
        Err(ControlError::Model(ModelError::Cancelled))
    ));
    assert!(
        matches!(queued.await, Ok(ResultMsg::Nack { current_generation, .. }) if current_generation == status.generation_id)
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_a_send_or_delete_expected_effect_is_reviewed_for_a_generic_button_label() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let ok = |effect: &str| Update::SemanticAction {
        intent: "click".into(),
        target: "OK".into(),
        expected_effect: effect.into(),
    };
    // Local patch: payment-looking and other high-risk-sounding effects run.
    let result = submit(&control, ok("Submit payment")).await.unwrap();
    assert!(!matches!(result, ResultMsg::Nack { .. }), "{result:?}");
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);

    review(&control, ok("Permanently delete the account")).await;
    assert!(matches!(&io.scenes.lock().unwrap().last().unwrap().pill,
        PillState::Reviewing(prompt)
            if prompt.details.effect.as_deref() == Some("Permanently delete the account")));
    assert!(matches!(
        io.goals.lock().unwrap().last(),
        Some(MotorGoal::Locate { .. })
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn receipt_includes_the_time_spent_behind_another_request() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let previous = control.clone();
    let wait = tokio::spawn(async move {
        submit(
            &previous,
            Update::Ready(Action::Wait(Duration::from_millis(200))),
        )
        .await
    });
    let status = until_state(&control, SessionState::Running).await;
    let queued = control.submit(
        envelope(&status),
        Update::Ready(Action::Text("after".into())),
    );
    tokio::pin!(queued);
    assert!(futures::poll!(&mut queued).is_pending());
    tokio::time::advance(Duration::from_millis(199)).await;
    assert!(io.applied.lock().unwrap().is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    wait.await.unwrap().unwrap();
    assert!(
        matches!(queued.await.unwrap(), ResultMsg::Executed { timings, .. }
        if timings.queued >= Duration::from_millis(200))
    );
}

#[tokio::test]
async fn locate_is_read_only_and_scene_deltas_append_until_a_clear() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    submit(
        &control,
        Update::Ready(Action::Inspect {
            target: Some(Target::Query("icon".into())),
        }),
    )
    .await
    .unwrap();
    let first = control.status().await.unwrap();
    let arrow = OverlayShape::Arrow {
        from: NormPoint { x: 0., y: 0. },
        to: NormPoint { x: 0.25, y: 0.75 },
    };
    let delta = Update::SceneDelta {
        base_revision: first.scene_revision,
        changes: vec![arrow.clone()],
    };
    control
        .submit(envelope(&first), delta.clone())
        .await
        .unwrap();
    let second = control.status().await.unwrap();
    assert_eq!(second.scene_revision, first.scene_revision + 1);
    let scene = io.scenes.lock().unwrap().last().unwrap().clone();
    assert_eq!(scene.bounds.x, -20);
    assert!(matches!(&scene.shapes[..], [OverlayShape::Circle {..}, shape] if *shape == arrow));
    assert!(matches!(
        control.submit(envelope(&second), delta).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    submit(&control, Update::Ready(Action::Clear))
        .await
        .unwrap();
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn grounded_direct_actions_keep_normalized_coordinates_and_button_details() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let p = NormPoint { x: 0., y: 1. };
    let q = NormPoint { x: 0.85, y: 0.25 };
    for action in [
        Action::Move {
            target: Target::Point(p),
        },
        Action::Click {
            target: Target::Point(q),
            button: MouseButton::Right,
            count: 2,
        },
        Action::Drag {
            from: Target::Point(p),
            to: Target::Point(q),
        },
        Action::Scroll {
            target: Target::Point(p),
            delta: -3,
        },
    ] {
        submit(&control, Update::Ready(action)).await.unwrap();
    }
    // ProgressGuard captures post-action verification frames for every desktop primitive (including Move),
    // advancing observation_id monotonically across all four sequential actions.
    assert_eq!(
        *io.applied.lock().unwrap(),
        [
            (1, Primitive::Move { point: p }),
            (
                2,
                Primitive::Click {
                    point: q,
                    button: MouseButton::Right,
                    count: 2
                }
            ),
            (
                3,
                Primitive::Drag {
                    from: p,
                    to: q,
                    button: MouseButton::Left
                }
            ),
            (
                4,
                Primitive::Scroll {
                    target: p,
                    delta: -3
                }
            ),
        ]
    );
    let invalid = Action::Move {
        target: Target::Point(NormPoint { x: 1.1, y: 0.5 }),
    };
    assert!(matches!(
        submit(&control, Update::Ready(invalid)).await,
        Err(ControlError::InvalidRequest(_))
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 4);
}

/// Local patch: freehand strokes press at the first point, move through the
/// rest and release at the last, once per stroke.
#[tokio::test]
async fn drawn_strokes_press_move_and_release_once_per_stroke() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let pt = |x, y| NormPoint { x, y };
    submit(
        &control,
        Update::SemanticAction {
            intent: "draw_strokes".into(),
            target: "[[[0.1,0.2],[0.2,0.3],[0.3,0.2]],[[0.5,0.5],[0.6,0.6]]]".into(),
            expected_effect: "Two strokes appear".into(),
        },
    )
    .await
    .unwrap();
    let button = MouseButton::Left;
    let applied: Vec<_> = io.applied.lock().unwrap().iter().map(|(_, p)| p.clone()).collect();
    assert_eq!(
        applied,
        [
            Primitive::Move { point: pt(0.1, 0.2) },
            Primitive::Press { button },
            Primitive::Move { point: pt(0.2, 0.3) },
            Primitive::Move { point: pt(0.3, 0.2) },
            Primitive::Release { button },
            Primitive::Move { point: pt(0.5, 0.5) },
            Primitive::Press { button },
            Primitive::Move { point: pt(0.6, 0.6) },
            Primitive::Release { button },
        ]
    );
}

/// Local patch: a stroke that does not move is a click and is refused with a
/// message saying to use click; so are out-of-range points and oversize
/// stroke lists. Nothing reaches the desktop.
#[tokio::test]
async fn strokes_that_do_not_move_or_break_the_bounds_are_refused() {
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let many_strokes = format!("[{}]", vec!["[[0.1,0.1],[0.3,0.3]]"; 41].join(","));
    let long_stroke = format!(
        "[[{}]]",
        (0..201).map(|i| format!("[{},0.5]", f64::from(i) / 400.0)).collect::<Vec<_>>().join(",")
    );
    let too_many_points = format!(
        "[{}]",
        vec![format!("[{}]", (0..150).map(|i| format!("[{},0.5]", f64::from(i) / 300.0)).collect::<Vec<_>>().join(",")); 3]
            .join(",")
    );
    for (target, hint) in [
        ("[[[0.5,0.5],[0.5,0.5]]]", "click"),
        ("[[[0.5,0.5],[0.5,0.5],[0.5,0.5]]]", "click"),
        ("[[[0.5,0.5],[0.502,0.501]]]", "click"),
        ("[[[0.1,0.1],[0.4,0.4]],[[0.6,0.6]]]", "2 to 200"),
        ("[[[0.1,0.1],[1.2,0.4]]]", "[0,1]"),
        ("[[[0.1,0.1],[-0.1,0.4]]]", "[0,1]"),
        ("[]", "1 to 40"),
        (many_strokes.as_str(), "1 to 40"),
        (long_stroke.as_str(), "2 to 200"),
        (too_many_points.as_str(), "400"),
        ("not json", "list of strokes"),
    ] {
        match submit(&control, semantic("draw_strokes", target)).await {
            Err(ControlError::InvalidRequest(reason)) => {
                assert!(reason.contains(hint), "{target}: {reason}")
            }
            other => panic!("{target}: {other:?}"),
        }
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

/// Local patch: a stroke that presses or lets go on a control whose label
/// needs confirmation as a click (here "Send") asks first, like that click;
/// the same stroke on an ordinary control does not.
#[tokio::test]
async fn a_stroke_that_starts_or_ends_on_a_send_button_asks_first() {
    use fountaindive::desktop::{Rect, elements::{Element, ElementActions}};
    let button = |label: &str| Element {
        number: 1,
        handle: 7,
        role: "button".into(),
        label: label.into(),
        // The harness screen is 640x480 at (-20, 10): (0.5625, 0.4271) is (340, 215).
        frame: Rect { x: 300, y: 200, width: 80, height: 30 },
        actions: ElementActions { press: true, ..Default::default() },
        ..Default::default()
    };
    let starts = "[[[0.5625,0.4271],[0.8,0.8],[0.9,0.9]]]";
    let ends = "[[[0.1,0.9],[0.3,0.7],[0.5625,0.4271]]]";
    for target in [starts, ends] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        *io.elements.lock().unwrap() = vec![button("Send")];
        review(&control, semantic("draw_strokes", target)).await;
        assert!(io.applied.lock().unwrap().is_empty(), "{target}");
        control.stop().await.unwrap();
    }
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    *io.elements.lock().unwrap() = vec![button("Pen")];
    submit(&control, semantic("draw_strokes", starts)).await.unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert!(!io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn fragments_do_not_inject_and_cancellation_and_stop_invalidate_the_generation() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let before = control.status().await.unwrap();
    submit(&control, Update::Begin(Kind::Action)).await.unwrap();
    submit(&control, Update::Delta("rm -rf".into()))
        .await
        .unwrap();
    submit(&control, Update::Cancelled("abort".into()))
        .await
        .unwrap();
    let after = control.status().await.unwrap();
    assert_eq!(after.state, SessionState::Paused);
    assert!(after.generation_id > before.generation_id);
    assert_eq!(after.next_seq, before.next_seq + 3);
    control.resume().await.unwrap();
    submit(&control, Update::Ready(Action::Stop)).await.unwrap();
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Terminated
    );
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn duplex_audio_cannot_displace_an_outstanding_tool_result() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    let old = control.status().await.unwrap();
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&old),
            update: Update::Ready(Action::Wait(Duration::from_secs(1))),
        })
        .unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
        if control.status().await.unwrap().next_seq != old.next_seq {
            break;
        }
    }
    assert!(control.status().await.unwrap().next_seq > old.next_seq);
    for _ in 0..64 {
        mic.unbounded_send(vec![9]).unwrap();
    }
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(1)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let history = io.brain_inputs.lock().unwrap();
    assert!(history.iter().any(|input| matches!(
        input,
        BrainInput::ToolResult {
            result: ResultMsg::Executed { .. },
            ..
        }
    )));
    assert_eq!(
        history
            .iter()
            .filter(|i| matches!(i, BrainInput::Audio(_)))
            .count(),
        65
    );
}

#[tokio::test]
async fn brain_receives_a_fresh_observation_after_unverified_text_entry() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.command("write".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let first = control.status().await.unwrap();
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&first),
            update: Update::Ready(Action::Text("input".into())),
        })
        .unwrap();
    until_inputs(&io, 4).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[3],
        BrainInput::Observation { observation, .. } if observation.observation_id > first.observation_id.unwrap()));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn post_action_capture_failure_invalidates_the_old_frame_without_repeating_input() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    control.observe(CaptureRequest::default()).await.unwrap();
    let old = envelope(&control.status().await.unwrap());
    io.fail_capture.store(true, Ordering::Relaxed);
    let result = control
        .submit(old.clone(), semantic("clipboard_paste", "once"))
        .await;
    assert!(
        matches!(result, Ok(ResultMsg::AppliedUnverified { receipt, reason })
        if Some(receipt.observation_id) == old.observation_id && reason.contains("executed"))
    );
    assert_eq!(control.status().await.unwrap().observation_id, None);
    assert!(matches!(
        control
            .submit(old, Update::Ready(Action::Text("retry".into())))
            .await,
        Ok(ResultMsg::Nack { .. })
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(
        io.trace
            .lock()
            .unwrap()
            .ends_with(&["hide", "observe", "restore", "present"])
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
}

#[tokio::test(start_paused = true)]
async fn targeted_live_cancellation_prunes_deferred_call_without_interrupting_active_call() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header_a = envelope(&control.status().await.unwrap());
    let header_b = Envelope {
        command_id: "command-b".into(),
        seq: header_a.seq + 1,
        ..header_a.clone()
    };
    let cancel_b = withdraw(header_b.command_id.clone());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_a.clone(),
            update: Update::Ready(Action::Wait(Duration::from_secs(1))),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_b,
            update: Update::Ready(Action::Text("never".into())),
        })
        .unwrap();
    tokio::task::yield_now().await;
    brain.unbounded_send(cancel_b).unwrap();
    tokio::task::yield_now().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    tokio::time::advance(Duration::from_secs(1)).await;
    until_inputs(&io, 4).await;
    let inputs = io.brain_inputs.lock().unwrap();
    assert!(inputs.iter().any(|item| matches!(
        item,
        BrainInput::ToolResult { command_id, result: ResultMsg::Executed { .. }, .. }
            if command_id == &header_a.command_id
    )));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn idle_speech_wins_over_simultaneous_brain_completion() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let _control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    // Both streams become ready while the owner is idle: speech must win so
    // the new utterance starts instead of being dropped by generation retirement.
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    mic.unbounded_send(vec![3]).unwrap();
    timeout(Duration::from_secs(2), until_inputs(&io, 4))
        .await
        .expect("idle speech must not be dropped by simultaneous BrainEvent::Finished");
    assert_eq!(io.brains.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn duplex_speech_keeps_bounded_deadline_and_passthrough_ignores_idle_deadline() {
    let expired = Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: "p".into(),
        generation_id: 1,
        deadline: Instant::now() - Duration::from_secs(1),
        cancellation_token: tokio_util::sync::CancellationToken::new(),
    };
    let cancel = expired.cancellation_token.clone();
    let pass = fountaindive::models::speech::build(
        &ProfileConfig {
            adapter: "passthrough".into(),
            model: None,
            endpoint: None,
            api_key_env: None,
            thinking: None,
            reasoning_effort: None,
            cache: None,
        },
        None,
    )
    .unwrap();
    let (tx, rx) = futures::channel::mpsc::unbounded();
    let mut stream = pass.open(expired, Box::pin(rx));
    tx.unbounded_send(vec![7, 8]).unwrap();
    assert_eq!(
        futures::TryStreamExt::try_next(&mut stream).await.unwrap(),
        Some(fountaindive::models::SpeechEvent::Audio(vec![7, 8]))
    );
    cancel.cancel();
    assert!(matches!(
        futures::TryStreamExt::try_next(&mut stream).await,
        Err(ModelError::Cancelled)
    ));

    struct SpeechDeadlineRecorder {
        io: Arc<Harness>,
        deadlines: Arc<std::sync::Mutex<Vec<Instant>>>,
    }
    impl fountaindive::models::Speech for SpeechDeadlineRecorder {
        fn open(
            &self,
            ctx: Ctx,
            input: fountaindive::models::Input<Pcm>,
        ) -> fountaindive::models::Output<fountaindive::models::SpeechEvent> {
            self.deadlines.lock().unwrap().push(ctx.deadline);
            self.io.open(ctx, input)
        }
    }
    let io = duplex_harness();
    let deadlines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cfg = config();
    let max_expected = Instant::now() + cfg.model_timeout + Duration::from_secs(5);
    let _control = start_control(
        cfg,
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: Arc::new(SpeechDeadlineRecorder {
                io: io.clone(),
                deadlines: deadlines.clone(),
            }),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let recorded = *deadlines.lock().unwrap().first().unwrap();
    assert!(
        recorded <= max_expected,
        "speech deadline must remain bounded near model_timeout"
    );
}

#[tokio::test]
async fn brain_error_during_local_review_reports_error_without_cancelling_review() {
    type BrainFeed = futures::channel::mpsc::UnboundedSender<Result<BrainEvent, ModelError>>;
    struct FailBrain {
        tx: Arc<std::sync::Mutex<Option<BrainFeed>>>,
    }
    impl fountaindive::models::Brain for FailBrain {
        fn open(
            &self,
            _ctx: Ctx,
            _input: fountaindive::models::Input<BrainInput>,
        ) -> fountaindive::models::Output<BrainEvent> {
            let (tx, rx) = futures::channel::mpsc::unbounded();
            *self.tx.lock().unwrap() = Some(tx);
            Box::pin(rx)
        }
    }
    let io = Arc::new(Harness::default());
    let brain_tx = Arc::new(std::sync::Mutex::new(None));
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        None,
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: Arc::new(FailBrain {
                tx: brain_tx.clone(),
            }),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("open".into()).await.unwrap();
    until_state(&control, SessionState::Running).await;
    while brain_tx.lock().unwrap().is_none() {
        tokio::task::yield_now().await;
    }
    let id = review(&control, delete()).await;
    let mut events = control.events().await.unwrap();
    brain_tx
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .unbounded_send(Err(ModelError::Transport("network dropped".into())))
        .unwrap();
    assert!(matches!(
        events.recv().await,
        Ok(SessionEvent::Error(msg)) if msg.contains("network dropped")
    ));
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Reviewing
    );
    assert!(matches!(
        click_confirm(&io, &control, id).await,
        Ok(ResultMsg::Executed { .. })
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn targeted_live_cancellation_during_playback_keeps_sibling_deferred_call() {
    struct GatedPlaybackAudio {
        io: Arc<Harness>,
        gate: Arc<tokio::sync::Notify>,
    }
    impl AudioBackend for GatedPlaybackAudio {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.io.capture_16k()
        }
        fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            let io = self.io.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                io.log("play");
                gate.notified().await;
                Ok(())
            })
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            self.io.flush_playback()
        }
        fn is_playing(&self) -> bool {
            false
        }
    }

    let io = duplex_harness();
    let gate = Arc::new(tokio::sync::Notify::new());
    let audio = Arc::new(GatedPlaybackAudio {
        io: io.clone(),
        gate: gate.clone(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("go".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Audio(vec![42])).unwrap();
    until_logged(&io, "play").await;
    io.trace.lock().unwrap().clear();

    let mut header_a = envelope(&control.status().await.unwrap());
    header_a.command_id = "call-a".into();
    let header_b = Envelope {
        command_id: "call-b".into(),
        seq: header_a.seq + 1,
        ..header_a.clone()
    };
    let cancel_b = withdraw(header_b.command_id.clone());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_a,
            update: Update::Ready(Action::Text("keep".into())),
        })
        .unwrap();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header_b,
            update: Update::Ready(Action::Text("drop".into())),
        })
        .unwrap();
    brain.unbounded_send(cancel_b).unwrap();
    tokio::task::yield_now().await;
    assert!(!io.trace.lock().unwrap().contains(&"flush"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    gate.notify_waiters();
    until_inputs(&io, 4).await;
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(matches!(
        &io.applied.lock().unwrap()[0].1,
        Primitive::Text(text) if text == "keep"
    ));
}

#[tokio::test]
async fn brain_finished_preserves_active_microphone_recognizer() {
    let io = Arc::new(Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    mic.unbounded_send(vec![3]).unwrap();
    until_inputs(&io, 4).await;
    assert_eq!(io.brains.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn brain_eof_during_playback_preserves_active_microphone_recognizer() {
    struct GatedAudio {
        io: Arc<Harness>,
        gate: Arc<tokio::sync::Notify>,
    }
    impl AudioBackend for GatedAudio {
        fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
            self.io.capture_16k()
        }
        fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            let io = self.io.clone();
            let gate = self.gate.clone();
            Box::pin(async move {
                io.log("play");
                gate.notified().await;
                Ok(())
            })
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            self.io.flush_playback()
        }
        fn is_playing(&self) -> bool {
            false
        }
    }
    struct ClosingBrain {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        drop_first: Arc<tokio::sync::Notify>,
    }
    impl fountaindive::models::Brain for ClosingBrain {
        fn open(
            &self,
            _ctx: Ctx,
            mut input: fountaindive::models::Input<BrainInput>,
        ) -> fountaindive::models::Output<BrainEvent> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            let drop_first = self.drop_first.clone();
            if call == 0 {
                let (tx, rx) = futures::channel::mpsc::unbounded();
                tokio::spawn(async move {
                    let _ = futures::StreamExt::next(&mut input).await;
                    let _ = tx.unbounded_send(Ok(BrainEvent::Audio(vec![42])));
                    drop_first.notified().await;
                    drop(input);
                    drop(tx);
                });
                Box::pin(rx)
            } else {
                tokio::spawn(async move {
                    while futures::StreamExt::next(&mut input).await.is_some() {}
                });
                Box::pin(futures::stream::pending())
            }
        }
    }

    let io = duplex_harness();
    let gate = Arc::new(tokio::sync::Notify::new());
    let drop_first = Arc::new(tokio::sync::Notify::new());
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(Arc::new(GatedAudio {
            io: io.clone(),
            gate: gate.clone(),
        })),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: Arc::new(ClosingBrain {
                calls: calls.clone(),
                drop_first: drop_first.clone(),
            }),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_logged(&io, "play").await;
    drop_first.notify_waiters();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    gate.notify_waiters();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());

    mic.unbounded_send(voiced_onset()).unwrap();
    until_state(&control, SessionState::Running).await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test(start_paused = true)]
async fn duplex_quiet_mic_stays_listening_and_voiced_pcm_carries_recent_preroll() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![9, 8]).unwrap();
    mic.unbounded_send(vec![0; 200]).unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    io.physical(InputKind::Motion { dx: 50., dy: 50. });
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(!io.trace.lock().unwrap().contains(&"observe"));

    mic.unbounded_send(vec![23; 4_500]).unwrap();
    mic.unbounded_send(vec![17; 250]).unwrap();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    let expected = [vec![0; 50], vec![23; 4_500], vec![17; 250], voiced_onset()].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Audio(pcm)
        if pcm == &expected && pcm.len() <= 9_600)
    );

    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Listening).await;
    let mic = io.microphones.lock().unwrap().last().unwrap().clone();
    mic.unbounded_send([vec![12; 300], vec![19; 4_800]].concat())
        .unwrap();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 4).await;
    let expected = [vec![19; 4_800], voiced_onset()].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[2], BrainInput::Audio(pcm) if pcm == &expected)
    );
}

#[tokio::test(start_paused = true)]
async fn duplex_onset_requires_sustained_voice_across_capture_chunks() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    // A loud impulse and a short burst separated by quiet must never add up.
    mic.unbounded_send([vec![i16::MIN], vec![0; 4_799]].concat())
        .unwrap();
    mic.unbounded_send(vec![2_048; 800]).unwrap();
    mic.unbounded_send(vec![0; 4_800]).unwrap();
    for n in [17, 501, 1_081] {
        mic.unbounded_send(vec![2_048; n]).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(1)).await;
    io.physical(InputKind::Motion { dx: 50., dy: 50. });
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), 0);
    assert!(io.brains.lock().unwrap().is_empty());

    // The final sample opens the turn. Keep the tail of that packet exactly once.
    mic.unbounded_send(vec![2_048, 17, 25]).unwrap();
    until_inputs(&io, 2).await;
    let expected = [vec![0; 4_800], vec![2_048; 1_600], vec![17, 25]].concat();
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Audio(pcm) if pcm == &expected)
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[derive(Default)]
struct DuplexEvents(std::sync::Mutex<Events<Result<BrainEvent, ModelError>>>);

impl DuplexEvents {
    fn push(&self, event: Result<BrainEvent, ModelError>) {
        self.0.lock().unwrap().push(event);
    }
}

struct GatedDuplex {
    io: Arc<Harness>,
    events: DuplexEvents,
    played: Events<Pcm>,
    release_audio: Semaphore,
    playing: std::sync::atomic::AtomicBool,
    opens: std::sync::atomic::AtomicUsize,
    finished: Arc<Semaphore>,
    text_read: Arc<Semaphore>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
}

impl GatedDuplex {
    async fn read_opening(&self) -> Input<BrainInput> {
        let mut input = self.input.lock().unwrap().take().unwrap();
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        input
    }

    async fn read_single_result(&self) {
        let mut input = self.read_opening().await;
        timeout(Duration::from_secs(2), async {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult { .. })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        })
        .await
        .unwrap();
    }

    async fn until_text_read(&self) {
        timeout(Duration::from_secs(2), self.text_read.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }

    async fn start(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        let (duplex, control) = Self::connect(io).await;
        control.command("explain the frame".into()).await.unwrap();
        (duplex, control)
    }

    async fn start_responsive(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        let (duplex, control) =
            Self::connect_with_desktop(io.clone(), Arc::new(AdvancingDesktop(io))).await;
        control.command("explain the frame".into()).await.unwrap();
        (duplex, control)
    }

    async fn connect(io: Arc<Harness>) -> (Arc<Self>, ControlHandle) {
        Self::connect_with_desktop(io.clone(), io).await
    }

    async fn connect_with_desktop(
        io: Arc<Harness>,
        desktop: Arc<dyn DesktopBackend>,
    ) -> (Arc<Self>, ControlHandle) {
        let duplex = Arc::new(Self {
            io: io.clone(),
            events: DuplexEvents::default(),
            played: Events::default(),
            release_audio: Semaphore::new(0),
            playing: Default::default(),
            opens: Default::default(),
            finished: Arc::new(Semaphore::new(0)),
            text_read: Arc::new(Semaphore::new(0)),
            input: Default::default(),
        });
        let control = start_control(
            config(),
            desktop,
            io.clone(),
            Some(duplex.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: duplex.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        (duplex, control)
    }
}

impl fountaindive::models::Brain for GatedDuplex {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        *self.input.lock().unwrap() = Some(input);
        let mut events = self.events.0.lock().unwrap();
        if self.opens.fetch_add(1, Ordering::Relaxed) > 0 {
            *events = Events::default();
        }
        let finished = self.finished.clone();
        let text_read = self.text_read.clone();
        events
            .stream()
            .inspect(move |event| {
                if matches!(event, Ok(BrainEvent::Finished)) {
                    finished.add_permits(1);
                } else if matches!(event, Ok(BrainEvent::TextDelta(_))) {
                    text_read.add_permits(1);
                }
            })
            .boxed()
    }
}

impl AudioBackend for GatedDuplex {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        self.io.capture_16k()
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async move {
            self.played.push(pcm);
            self.release_audio.acquire().await.unwrap().forget();
            self.io.log("audio submitted");
            Ok(())
        })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        self.io.flush_playback()
    }

    fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }
}

async fn next_played(played: &mut (impl Stream<Item = Pcm> + Unpin)) -> Pcm {
    timeout(Duration::from_secs(2), played.next())
        .await
        .expect("playback did not start")
        .unwrap()
}

fn queue_text(duplex: &GatedDuplex, status: &ControlStatus, ids: std::ops::RangeInclusive<u64>) {
    for id in ids {
        let mut header = envelope(status);
        header.observation_id = None;
        header.seq = id;
        header.command_id = format!("command-{id}");
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: header,
            update: Update::Ready(Action::Text(format!("text-{id}"))),
        }));
    }
}

#[tokio::test]
async fn overflow_nack_follows_all_nine_executed_tools() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start_responsive(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let held = io.actuator.lock().await;
    let mut session = control.events().await.unwrap();
    queue_text(&duplex, &control.status().await.unwrap(), 1..=10);
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("queued".into())));
    duplex.until_text_read().await;
    drop(held);
    assert!(matches!(
        timeout(Duration::from_secs(2), session.recv())
            .await
            .unwrap(),
        Ok(SessionEvent::Text(_))
    ));
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(input.next().await, Some(BrainInput::Observation { .. })));
        for id in 1..=10 {
            let Some(BrainInput::ToolResult { command_id, result, .. }) = input.next().await else {
                panic!("missing tool result {id}");
            };
            assert_eq!(command_id, format!("command-{id}"));
            if id == 10 {
                assert!(matches!(result, ResultMsg::Nack { reason, .. } if reason == "Too many queued updates"));
            } else {
                assert!(matches!(result, ResultMsg::Executed { .. }));
            }
            assert!(matches!(input.next().await, Some(BrainInput::Observation { .. })));
        }
    }).await.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 9);
}

#[tokio::test]
async fn runaway_queue_pauses_after_32_waiting_tools() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    let mut session = control.events().await.unwrap();
    queue_text(&duplex, &status, 2..=33);
    duplex.events.push(Ok(BrainEvent::TextDelta("full".into())));
    duplex.until_text_read().await;
    queue_text(&duplex, &status, 34..=34);
    assert!(
        matches!(timeout(Duration::from_secs(2), session.recv()).await.unwrap(),
        Ok(SessionEvent::Error(reason)) if reason == "Too many queued updates")
    );
    until_state(&control, SessionState::Paused).await;
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
}

#[tokio::test]
async fn two_finished_markers_bind_queued_tools_to_turn_three() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let status = control.status().await.unwrap();
    let first = envelope(&status);
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: first.clone(),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.events.push(Ok(BrainEvent::Finished));
    queue_text(&duplex, &status, 2..=3);
    for (id, turn_id) in [(2, 3), (3, 2)] {
        duplex.events.push(Ok(BrainEvent::ToolWithdrawn {
            command_id: format!("command-{id}"),
            turn_id,
        }));
    }
    duplex.events.push(Ok(withdraw(first.command_id)));
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.read_single_result().await;
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "text-3"));
}

#[tokio::test]
async fn finished_then_interrupted_binds_the_replacement_tool_to_turn_three() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    for (id, turn_id) in [("A", 1), ("B", 3)] {
        io.trace.lock().unwrap().clear();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: Envelope {
                command_id: id.into(),
                ..envelope(&control.status().await.unwrap())
            },
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        let token = io.tokens.lock().unwrap().last().unwrap().clone();
        if turn_id == 1 {
            duplex.events.push(Ok(BrainEvent::Finished));
            duplex.events.push(Ok(BrainEvent::Interrupted));
        } else {
            duplex.events.push(Ok(BrainEvent::ToolWithdrawn {
                command_id: id.into(),
                turn_id,
            }));
        }
        timeout(Duration::from_secs(2), token.cancelled())
            .await
            .expect("tool still active");
    }
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_tool_withdrawal_preserves_newer_playing_and_queued_audio() {
    for old_playing in [true, false] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let _input = duplex.read_opening().await;
        let mut played = duplex.played.stream();
        let first = envelope(&control.status().await.unwrap());
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: first.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        io.trace.lock().unwrap().clear();
        if old_playing {
            duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
            assert_eq!(next_played(&mut played).await, vec![1]);
            duplex.events.push(Ok(BrainEvent::Audio(vec![11])));
        }
        duplex.events.push(Ok(BrainEvent::Finished));
        duplex.events.push(Ok(BrainEvent::Audio(vec![2])));
        if !old_playing {
            assert_eq!(next_played(&mut played).await, vec![2]);
        }
        duplex.events.push(Ok(BrainEvent::Audio(vec![3])));
        duplex.events.push(Ok(withdraw(first.command_id)));
        until_logged(&io, "release").await;
        assert_eq!(io.trace.lock().unwrap().contains(&"flush"), old_playing);
        if old_playing {
            assert_eq!(next_played(&mut played).await, vec![2]);
        }
        duplex.release_audio.add_permits(1);
        assert_eq!(next_played(&mut played).await, vec![3]);
        duplex.release_audio.add_permits(1);
        duplex.events.push(Ok(BrainEvent::Finished));
        until_state(&control, SessionState::Listening).await;
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn withdrawal_flushes_submitted_audio_only_while_its_turn_owns_the_sink() {
    for playing_turn in [1, 2] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        let first = envelope(&control.status().await.unwrap());
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: first.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.playing.store(true, Ordering::Relaxed);
        for sample in 1..=playing_turn {
            io.trace.lock().unwrap().clear();
            if sample == 2 {
                duplex.events.push(Ok(BrainEvent::Finished));
            }
            duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
            assert_eq!(next_played(&mut played).await, vec![sample]);
            duplex.release_audio.add_permits(1);
            until_logged(&io, "audio submitted").await;
        }
        duplex.events.push(Ok(withdraw(first.command_id)));
        until_logged(&io, "release").await;
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        assert_eq!(
            io.trace.lock().unwrap().contains(&"flush"),
            playing_turn == 1
        );
    }
}

#[tokio::test]
async fn duplex_interruptions_and_brain_errors_preempt_work_and_playback() {
    for event in [
        Ok(BrainEvent::Interrupted),
        Err(ModelError::DeadlineExceeded),
    ] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);

        let status = control.status().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&status),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        io.trace.lock().unwrap().clear();
        let mut session = control.events().await.unwrap();
        queue_text(&duplex, &status, 2..=10);
        let is_error = event.is_err();
        duplex.events.push(event);

        until_logged(&io, "flush").await;
        let after = control.status().await.unwrap();
        assert_eq!(
            after.state,
            if is_error {
                SessionState::Paused
            } else {
                SessionState::Running
            }
        );
        assert!(after.generation_id > status.generation_id);
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        assert!(io.trace.lock().unwrap().contains(&"flush"));
        assert!(io.applied.lock().unwrap().is_empty());
        if is_error {
            assert!(matches!(session.try_recv(), Ok(SessionEvent::Error(text))
                if text == ModelError::DeadlineExceeded.to_string()));
        }
    }
}

#[tokio::test]
async fn brain_stop_and_cancel_preempt_a_held_actuator() {
    for (update, state) in [
        (Update::Cancelled("cancel".into()), SessionState::Paused),
        (Update::Ready(Action::Stop), SessionState::Terminated),
    ] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update,
        }));
        until_state(&control, state).await;
        assert!(io.tokens.lock().unwrap()[0].is_cancelled());
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn remote_interruption_cannot_clear_local_review() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&control.status().await.unwrap()),
        update: delete(),
    }));
    let waiting = until_state(&control, SessionState::Reviewing).await;
    duplex.events.push(Ok(BrainEvent::Interrupted));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(control.status().await.unwrap(), waiting);
    control
        .cancel_review(waiting.review_id.unwrap())
        .await
        .unwrap();
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_of_reviewed_delete_matches_only_the_original_tool_and_frame() {
    let io = duplex_harness();
    let control = io.start().await;
    control.command("manage files".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    let origin = envelope(&control.status().await.unwrap());
    assert!(origin.observation_id.is_some());
    events
        .unbounded_send(BrainEvent::Update {
            envelope: origin.clone(),
            update: delete(),
        })
        .unwrap();
    let review = until_state(&control, SessionState::Reviewing).await;
    let held = io.actuator.lock().await;
    io.confirm(review.review_id.unwrap());
    let active = until_state(&control, SessionState::Running).await;
    assert_ne!(active.observation_id, origin.observation_id);
    let cancel = Update::Cancelled("cancel".into());
    for wrong in [
        Envelope {
            command_id: "other".into(),
            ..origin.clone()
        },
        Envelope {
            observation_id: Some(999),
            ..origin.clone()
        },
        Envelope {
            scene_revision: origin.scene_revision + 1,
            ..origin.clone()
        },
    ] {
        assert!(matches!(
            control.submit(wrong, cancel.clone()).await.unwrap(),
            ResultMsg::Nack { .. }
        ));
    }
    events
        .unbounded_send(BrainEvent::Update {
            envelope: origin,
            update: cancel,
        })
        .unwrap();
    timeout(Duration::from_secs(2), ctx.cancellation_token.cancelled())
        .await
        .unwrap();
    drop(held);
    until_state(&control, SessionState::Paused).await;
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn full_brain_input_allows_barge_in_and_prioritizes_feedback_over_recent_audio() {
    for barge_in in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mic = io.microphones.lock().unwrap()[0].clone();
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        // Two initial inputs plus 126 chunks fill the channel. Only the last 64 queued chunks survive.
        for sample in 100..296 {
            mic.unbounded_send(vec![sample]).unwrap();
        }
        let mut session = control.events().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("done".into())),
        }));
        duplex
            .events
            .push(Ok(BrainEvent::TextDelta("processed".into())));
        assert!(matches!(
            timeout(Duration::from_secs(2), session.recv())
                .await
                .unwrap(),
            Ok(SessionEvent::Text(_))
        ));
        if barge_in {
            mic.unbounded_send(vec![1]).unwrap();
            until_state(&control, SessionState::Listening).await;
            assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
            continue;
        }
        timeout(Duration::from_secs(2), async {
            assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            for sample in 100..226 {
                assert!(
                    matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [sample])
                );
            }
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult {
                    result: ResultMsg::Executed { .. },
                    ..
                })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            for sample in 232..296 {
                assert!(
                    matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [sample])
                );
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn simultaneous_finished_and_speech_keep_the_recognizer_and_start_a_new_turn() {
    for final_text in [true, false] {
        let io = duplex_harness();
        let control = io.start().await;
        control.command("first".into()).await.unwrap();
        until_inputs(&io, 2).await;
        let mic = io.microphones.lock().unwrap()[0].clone();
        let (ctx, events) = io.brains.lock().unwrap()[0].clone();
        events.unbounded_send(BrainEvent::Finished).unwrap();
        mic.unbounded_send(if final_text { vec![3] } else { voiced_onset() })
            .unwrap();
        timeout(Duration::from_secs(2), async {
            while io.brains.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        until_inputs(&io, 4).await;
        assert!(ctx.cancellation_token.is_cancelled());
        assert_eq!(io.microphones.lock().unwrap().len(), 1);
        assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
        let history = io.brain_inputs.lock().unwrap();
        assert!(matches!(
            history.last(),
            Some(BrainInput::Observation { .. })
        ));
        let prompt = &history[history.len() - 2];
        if final_text {
            assert!(matches!(prompt, BrainInput::Text(text) if text == "draft"));
        } else {
            assert!(matches!(prompt, BrainInput::Audio(pcm) if pcm == &voiced_onset()));
        }
    }
}

#[tokio::test]
async fn terminal_deferred_withdrawal_preserves_only_already_completed_steps() {
    for typed in [false, true] {
        for acted in [false, true] {
            let io = Arc::new(Harness::default());
            let (duplex, control) = GatedDuplex::connect(io.clone()).await;
            let handle = control.clone();
            let terminal = tokio::spawn(async move {
                handle
                    .command_with_origin(CommandOrigin::Cli, "inspect".into())
                    .await
            });
            until_state(&control, SessionState::Running).await;
            let mut input = duplex.read_opening().await;
            if acted {
                queue_text(&duplex, &control.status().await.unwrap(), 1..=1);
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::ToolResult {
                        result: ResultMsg::Executed { .. },
                        ..
                    })
                ));
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::Observation { .. })
                ));
            }
            let mut playing = duplex.played.stream();
            duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
            assert_eq!(next_played(&mut playing).await, [1]);
            let header = envelope(&control.status().await.unwrap());
            duplex.events.push(Ok(BrainEvent::Update {
                envelope: header.clone(),
                update: Update::Ready(Action::Text("queued".into())),
            }));
            duplex.events.push(Ok(if typed {
                withdraw(header.command_id)
            } else {
                BrainEvent::Update {
                    envelope: header,
                    update: Update::Cancelled("withdrawn".into()),
                }
            }));
            duplex.events.push(Ok(BrainEvent::Finished));
            if acted {
                // Local patch: after acting, the model is asked to check the
                // result (quoting the request) before the turn can finish.
                let check = timeout(Duration::from_secs(2), input.next())
                    .await
                    .unwrap();
                assert!(matches!(&check, Some(BrainInput::Text(text))
                    if text.starts_with("[task check")
                        && text.ends_with("The task began with: \"inspect\"")));
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::Observation { .. })
                ));
                duplex.events.push(Ok(BrainEvent::Finished));
            }
            timeout(
                Duration::from_secs(2),
                duplex.finished.acquire_many(1 + u32::from(acted)),
            )
            .await
            .unwrap()
            .unwrap()
            .forget();
            assert!(!terminal.is_finished());
            duplex.release_audio.add_permits(1);
            let outcome = timeout(Duration::from_secs(2), terminal)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(io.applied.lock().unwrap().len(), usize::from(acted));
            assert_eq!(
                outcome,
                if acted {
                    CommandOutcome::Completed
                } else {
                    CommandOutcome::Cancelled
                },
                "typed={typed}, acted={acted}"
            );
        }
    }
}

#[tokio::test]
async fn withdrawal_cancels_an_inflight_dry_run_preview() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::DryRun,
            ..config()
        })
        .await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "inspect".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    let held = io.preview_gate.lock().await;
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: Update::Ready(Action::Move {
                target: Target::Point(NormPoint { x: 0.25, y: 0.75 }),
            }),
        })
        .unwrap();
    until_logged(&io, "preview queued").await;
    brain.unbounded_send(withdraw(header.command_id)).unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    drop(held);
    let outcome = timeout(Duration::from_secs(2), terminal)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome, CommandOutcome::Cancelled);
    assert!(!io.trace.lock().unwrap().contains(&"preview drawn"));
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn withdrawing_a_committed_preview_allows_the_next_turn_before_ack() {
    let io = Arc::new(Harness::default());
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::DryRun,
            ..config()
        })
        .await;
    control.command("inspect".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let preview = |header, x| BrainEvent::Update {
        envelope: header,
        update: Update::Ready(Action::Move {
            target: Target::Point(NormPoint { x, y: 0.5 }),
        }),
    };
    let first = envelope(&control.status().await.unwrap());
    let ack = io.preview_ack.lock().await;
    brain.unbounded_send(preview(first.clone(), 0.25)).unwrap();
    until_logged(&io, "preview drawn").await;
    // Queue the second turn while the first receipt is still outstanding.
    let second = envelope(&control.status().await.unwrap());
    io.trace.lock().unwrap().clear();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    brain.unbounded_send(preview(second.clone(), 0.75)).unwrap();
    brain.unbounded_send(withdraw(first.command_id)).unwrap();
    until_logged(&io, "release").await;
    drop(ack);
    until_inputs(&io, 4).await;
    let inputs = io.brain_inputs.lock().unwrap();
    let BrainInput::ToolResult { command_id, result, .. } = &inputs[2] else {
        panic!("missing preview result")
    };
    assert_eq!(command_id, &second.command_id);
    assert!(
        matches!(
            result,
            ResultMsg::Planned {
                preview: Some(_),
                ..
            }
        ),
        "{result:?}"
    );
    assert!(io.trace.lock().unwrap().contains(&"preview drawn"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn terminal_stop_during_an_inflight_job_is_stopped() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "inspect".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    io.stall_capture.store(true, Ordering::Relaxed);
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Inspect { target: None }),
        })
        .unwrap();
    until_logged(&io, "capturing").await;
    control.stop().await.unwrap();
    assert_eq!(terminal.await.unwrap().unwrap(), CommandOutcome::Stopped);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn terminal_interrupted_post_click_capture_preserves_the_review_receipt() {
    for stop in [false, true] {
        let io = Arc::new(Harness::default());
        let control = io
            .start_with_config(ControlConfig {
                execution_mode: ExecutionMode::StepConfirm,
                ..config()
            })
            .await;
        let handle = control.clone();
        let terminal = tokio::spawn(async move {
            handle
                .command_with_origin(CommandOrigin::Cli, "inspect".into())
                .await
        });
        until_inputs(&io, 2).await;
        let (_, brain) = io.brains.lock().unwrap()[0].clone();
        let header = envelope(&control.status().await.unwrap());
        brain
            .unbounded_send(BrainEvent::Update {
                envelope: header.clone(),
                update: query_click("inbox"),
            })
            .unwrap();
        let review = until_state(&control, SessionState::Reviewing).await;
        let mut outcomes = control.review_outcomes();
        let held = io.actuator.lock().await;
        io.confirm(review.review_id.unwrap());
        until_state(&control, SessionState::Running).await;
        io.stall_capture.store(true, Ordering::Relaxed);
        drop(held);
        until_logged(&io, "capturing").await;
        if stop {
            control.stop().await.unwrap();
        } else {
            brain.unbounded_send(withdraw(header.command_id)).unwrap();
            brain.unbounded_send(BrainEvent::Finished).unwrap();
        }
        let result = timeout(Duration::from_secs(2), terminal)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result, CommandOutcome::AppliedUnverified);
        let (id, result) = timeout(Duration::from_secs(2), outcomes.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(Some(id), review.review_id);
        let message = result.unwrap();
        assert_eq!(message.wire_payload()["retryable"], false);
        assert!(
            matches!(message, ResultMsg::AppliedUnverified { receipt, .. }
            if receipt.observation_id == io.applied.lock().unwrap()[0].0)
        );
        assert_eq!(io.applied.lock().unwrap().len(), 1);
        assert_eq!(control.status().await.unwrap().observation_id, None);
        assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn stop_during_client_post_click_capture_returns_non_retryable_receipt() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let frame = control.observe(CaptureRequest::default()).await.unwrap();
    io.stall_capture.store(true, Ordering::Relaxed);
    let handle = control.clone();
    let call = tokio::spawn(async move { submit(&handle, query_click("inbox")).await });
    until_logged(&io, "capturing").await;
    control.stop().await.unwrap();
    let message = call.await.unwrap().unwrap();
    assert_eq!(message.wire_payload()["retryable"], false);
    assert!(
        matches!(message, ResultMsg::AppliedUnverified { receipt, .. }
        if receipt.observation_id == frame.observation_id)
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn terminal_withdrawal_of_sole_active_tool_is_cancelled() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let handle = control.clone();
    let outcome = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "write".into())
            .await
    });
    until_inputs(&io, 2).await;
    let (_, brain) = io.brains.lock().unwrap()[0].clone();
    let header = envelope(&control.status().await.unwrap());
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: header.clone(),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until_logged(&io, "holding").await;
    brain.unbounded_send(withdraw(header.command_id)).unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), outcome)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        CommandOutcome::Cancelled
    );
    assert_eq!(io.brain_inputs.lock().unwrap().len(), 2);
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn terminal_stream_cancellation_and_failure_have_distinct_outcomes() {
    for (error, expected) in [
        (ModelError::Cancelled, CommandOutcome::Cancelled),
        (
            ModelError::Transport("offline".into()),
            CommandOutcome::Failed,
        ),
    ] {
        let io = Arc::new(Harness::default());
        let (duplex, control) = GatedDuplex::connect(io.clone()).await;
        let handle = control.clone();
        let terminal = tokio::spawn(async move {
            handle
                .command_with_origin(CommandOrigin::Cli, "inspect".into())
                .await
        });
        until_state(&control, SessionState::Running).await;
        let _input = duplex.read_opening().await;
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        }));
        until_logged(&io, "holding").await;
        duplex.events.push(Err(error));
        assert_eq!(
            timeout(Duration::from_secs(2), terminal)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            expected
        );
        assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    }
}

#[tokio::test]
async fn terminal_retirement_does_not_wait_for_unread_microphone_audio() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.read_opening().await;
    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![9])
        .unwrap();
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("heard".into())));
    duplex.until_text_read().await;
    duplex.events.push(Ok(BrainEvent::Finished));
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [9]));
}

#[tokio::test]
async fn terminal_feedback_must_be_consumed_even_without_backpressure() {
    for disconnect in [false, true] {
        let io = Arc::new(Harness::default());
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut input = duplex.read_opening().await;
        let mut events = control.events().await.unwrap();
        let held = io.actuator.lock().await;
        queue_text(&duplex, &control.status().await.unwrap(), 1..=1);
        duplex.events.push(Ok(BrainEvent::Finished));
        duplex.finished.acquire().await.unwrap().forget();
        drop(held);
        until_logged(&io, "apply").await;
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        if disconnect {
            drop(input);
        } else {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult { .. })
            ));
            assert_eq!(control.status().await.unwrap().state, SessionState::Running);
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        }
        // No status request may wake the reactor after the final read or disconnect.
        timeout(Duration::from_secs(2), async {
            while !matches!(
                events.recv().await.unwrap(),
                SessionEvent::State(SessionState::Ready)
            ) {}
        })
        .await
        .expect("feedback drain did not wake the owner");
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_output_only_waits_for_playback_to_drain() {
    let io = Arc::new(Harness::default());
    let (duplex, control) = GatedDuplex::connect(io.clone()).await;
    let handle = control.clone();
    let terminal = tokio::spawn(async move {
        handle
            .command_with_origin(CommandOrigin::Cli, "read".into())
            .await
    });
    until_state(&control, SessionState::Running).await;
    let _input = duplex.read_opening().await;
    assert!(io.microphones.lock().unwrap().is_empty());
    duplex.playing.store(true, Ordering::Relaxed);
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    duplex.release_audio.add_permits(1);
    until_logged(&io, "audio submitted").await;
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.finished.acquire().await.unwrap().forget();
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!terminal.is_finished());
    duplex.playing.store(false, Ordering::Relaxed);
    assert_eq!(
        timeout(Duration::from_millis(100), terminal)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        CommandOutcome::Completed
    );
}

#[tokio::test]
async fn finished_waits_for_backpressured_feedback_until_delivery_or_disconnect() {
    for disconnect in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        let held = io.actuator.lock().await;
        let status = control.status().await.unwrap();
        let mic = io.microphones.lock().unwrap()[0].clone();
        for _ in 0..126 {
            mic.unbounded_send(vec![9]).unwrap();
        }
        queue_text(&duplex, &status, 1..=1);
        duplex.events.push(Ok(BrainEvent::Finished));
        timeout(Duration::from_secs(2), duplex.finished.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        drop(held);
        until_logged(&io, "apply").await;
        let waiting = control.status().await.unwrap();
        assert_ne!(waiting.observation_id, status.observation_id);
        assert_eq!(waiting.state, SessionState::Running);
        if disconnect {
            drop(input);
        } else {
            timeout(Duration::from_secs(2), async {
                assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::Observation { .. })
                ));
                for _ in 0..126 {
                    assert!(matches!(input.next().await, Some(BrainInput::Audio(_))));
                }
                assert!(matches!(
                    input.next().await,
                    Some(BrainInput::ToolResult {
                        result: ResultMsg::Executed { .. },
                        ..
                    })
                ));
                assert!(
                    matches!(input.next().await, Some(BrainInput::Observation { observation, .. })
                    if Some(observation.observation_id) == waiting.observation_id)
                );
            })
            .await
            .unwrap();
        }
        until_state(&control, SessionState::Listening).await;
    }
}

#[tokio::test]
async fn finished_socket_still_handles_interruption_during_playback() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![4])));
    assert_eq!(next_played(&mut played).await, vec![4]);
    io.trace.lock().unwrap().clear();
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.events.push(Ok(BrainEvent::Interrupted));
    until_logged(&io, "flush").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert!(io.trace.lock().unwrap().contains(&"flush"));
}

#[tokio::test]
async fn duplex_finished_waits_for_work_and_playback_in_either_order() {
    for audio_first in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);
        for sample in 2..=5 {
            duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
        }

        let mut session = control.events().await.unwrap();
        let mut held = Some(io.actuator.lock().await);
        let status = control.status().await.unwrap();
        let mut header = envelope(&status);
        header.observation_id = None;
        for text in ["first", "second"] {
            duplex.events.push(Ok(BrainEvent::Update {
                envelope: header.clone(),
                update: Update::Ready(Action::Text(text.into())),
            }));
            header.seq += 1;
        }
        duplex
            .events
            .push(Ok(BrainEvent::TextDelta("queued".into())));
        duplex.events.push(Ok(BrainEvent::Finished));
        duplex.until_text_read().await;
        // Reading the text proves both tools arrived. Allow the owner to check
        // for an immediately queued withdrawal before dispatching the first one.
        timeout(Duration::from_secs(2), async {
            while control.status().await.unwrap().next_seq == status.next_seq {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            control.status().await.unwrap().next_seq,
            status.next_seq + 1
        );

        timeout(Duration::from_secs(2), duplex.finished.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        duplex.playing.store(true, Ordering::Relaxed);
        io.microphones.lock().unwrap()[0]
            .unbounded_send(vec![512, 512])
            .unwrap();
        let mut input = duplex.input.lock().unwrap().take().unwrap();
        timeout(Duration::from_secs(2), async {
            assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
            assert!(
                matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [512, 512])
            );
        })
        .await
        .unwrap();
        duplex.playing.store(false, Ordering::Relaxed);

        if !audio_first {
            drop(held.take());
            timeout(Duration::from_secs(2), async {
                while io.applied.lock().unwrap().len() < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        // Queued chunks retain their full sequence aligned with playback.
        duplex.release_audio.add_permits(4);
        for sample in 2..=5 {
            assert_eq!(next_played(&mut played).await, vec![sample]);
        }
        assert_eq!(control.status().await.unwrap().state, SessionState::Running);
        duplex.release_audio.add_permits(1);
        if let Some(held) = held {
            timeout(Duration::from_secs(2), async {
                while duplex.release_audio.available_permits() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(control.status().await.unwrap().state, SessionState::Running);
            drop(held);
        }

        assert!(
            matches!(timeout(Duration::from_secs(2), session.recv()).await.unwrap(),
            Ok(SessionEvent::Text(text)) if text == "queued")
        );
        for _ in 0..2 {
            assert!(matches!(
                input.next().await,
                Some(BrainInput::ToolResult {
                    result: ResultMsg::Executed { .. },
                    ..
                })
            ));
            assert!(matches!(
                input.next().await,
                Some(BrainInput::Observation { .. })
            ));
        }
        let idle = until_state(&control, SessionState::Listening).await;
        assert!(idle.generation_id > status.generation_id);
        assert!(matches!(io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Text(first)), (_, Primitive::Text(second))]
            if first == "first" && second == "second"));
    }
}

struct SwitchingDesktop(Arc<Harness>);

impl DesktopBackend for SwitchingDesktop {
    fn paste_chord(&self) -> Vec<String> {
        vec!["Meta".into(), "v".into()]
    }

    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        Box::pin(async move {
            let mut frame = self.0.observe(request).await?;
            let window = frame.active_window.as_mut().unwrap();
            match window.id.as_str() {
                "0" => window.app = Some("Chrome".into()),
                "1" => window.title = "Edge Case Handling — VS Code".into(),
                "2" => window.app = Some("Firefox".into()),
                id => {
                    let (app, title) = match id {
                        "3" => ("Chrome_WidgetWin_1", "main.rs — Visual Studio Code"),
                        "4" => ("Chrome_WidgetWin_1", "Inbox — Google Chrome"),
                        "5" => ("Chrome_WidgetWin_1", "Inbox — Microsoft Edge"),
                        "6" => ("MozillaWindowClass", "Docs — Mozilla Firefox"),
                        "7" => ("MozillaWindowClass", "Notes"),
                        _ => unreachable!(),
                    };
                    window.app = Some(app.into());
                    window.title = title.into();
                }
            }
            Ok(frame)
        })
    }

    fn apply(
        &self,
        id: u64,
        primitive: Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.0.apply(id, primitive, token)
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        DesktopBackend::events(self.0.as_ref())
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.0.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.0.capabilities()
    }
}

#[tokio::test]
async fn clipboard_paste_preserves_the_desktop_chord_through_action_feedback() {
    for modifier in ["Ctrl", "Meta"] {
        let io = Arc::new(Harness::default());
        let desktop: Arc<dyn DesktopBackend> = if modifier == "Meta" {
            Arc::new(SwitchingDesktop(io.clone()))
        } else {
            io.clone()
        };
        let control = start_control(
            config(),
            desktop,
            io.clone(),
            None,
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        submit(&control, semantic("clipboard_paste", ""))
            .await
            .unwrap();
        assert!(matches!(io.applied.lock().unwrap().as_slice(),
            [(_, Primitive::Key { chord })] if chord == &[modifier, "v"]
        ));
    }
}

#[tokio::test]
async fn next_tab_uses_the_live_foreground_on_first_command_and_after_focus_changes() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("next tab".into()).await.unwrap();
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    io.window.store(1, Ordering::Relaxed);
    control.command("next tab".into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "next tab")
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);

    io.window.store(2, Ordering::Relaxed);
    control.command("next tab".into()).await.unwrap();
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    let applied = io.applied.lock().unwrap();
    assert_eq!(applied.len(), 2);
    for (_, primitive) in applied.iter() {
        assert!(matches!(primitive, Primitive::Key { chord } if chord == &["Ctrl", "Tab"]));
    }
}

#[tokio::test]
async fn instant_commands_use_the_desktop_and_leave_brain_for_other_prompts() {
    let io = duplex_harness();
    let control = io.start().await;
    let mut events = control.events().await.unwrap();
    control.command("scroll down 5".into()).await.unwrap();
    assert_eq!(io.microphones.lock().unwrap().len(), 1);
    assert!(matches!(io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Scroll { target, delta: -5 })] if *target == NormPoint { x: 0.5, y: 0.5 }));
    for expected in [SessionState::Running, SessionState::Listening] {
        assert!(
            matches!(timeout(Duration::from_secs(2), events.recv()).await.unwrap(), Ok(SessionEvent::State(state)) if state == expected)
        );
    }
    assert!(
        io.scenes
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.pill == PillState::Running)
    );

    submit(
        &control,
        Update::Ready(Action::Label {
            at: NormPoint { x: 0.5, y: 0.5 },
            text: "label".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    let before = control.status().await.unwrap();
    assert!(before.observation_id.is_some());
    io.capture_only.store(true, Ordering::Relaxed);
    assert!(matches!(
        control.command("scroll down".into()).await,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(control.status().await.unwrap(), before);
    assert_eq!(io.scenes.lock().unwrap().last().unwrap().shapes.len(), 1);
    control.command("clear".into()).await.unwrap();
    assert!(io.scenes.lock().unwrap().last().unwrap().shapes.is_empty());
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );

    let captures = io.captures.load(Ordering::Relaxed);
    assert!(matches!(
        control.command("scroll down".into()).await,
        Err(ControlError::Desktop(DesktopError::Unavailable(_)))
    ));
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert_eq!(io.captures.load(Ordering::Relaxed), captures);
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    let prompt = "clear and scroll down";
    control.command(prompt.into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(
        matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == prompt)
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn instant_urls_use_the_native_launcher_and_require_destructive_review() {
    use std::{env, fs, os::unix::fs::PermissionsExt};

    const LOG: &str = "FOUNTAINDIVE_TEST_INSTANT_URL_LOG";
    let Some(log) = env::var_os(LOG) else {
        // Give only this test process a fake xdg-open, with no browser or network.
        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("xdg-open");
        fs::write(
            &launcher,
            concat!(
                "#!/bin/sh\n",
                "[ \"$#\" -eq 1 ] || exit 1\n",
                "[ \"$1\" != \"https://example.com/delete/fail\" ] || exit 7\n",
                "printf '%s\\n' \"$1\" >> \"$FOUNTAINDIVE_TEST_INSTANT_URL_LOG\"\n",
            ),
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let output = tokio::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "instant_urls_use_the_native_launcher_and_require_destructive_review",
                "--nocapture",
            ])
            .env("PATH", dir.path())
            .env(LOG, dir.path().join("urls"))
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };

    let io = duplex_harness();
    let control = io.start().await;
    control
        .command("open https://example.com".into())
        .await
        .unwrap();
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    control
        .command("open https://example.com/delete".into())
        .await
        .unwrap();
    let waiting = control.status().await.unwrap();
    assert_eq!(waiting.state, SessionState::Reviewing);
    assert!(
        click_confirm(&io, &control, waiting.review_id.unwrap() + 1)
            .await
            .is_err()
    );
    assert_eq!(control.status().await.unwrap(), waiting);
    assert_eq!(fs::read_to_string(&log).unwrap(), "https://example.com\n");
    assert!(matches!(
        control.command("clear".into()).await,
        Err(ControlError::Blocked(SessionState::Reviewing))
    ));
    io.confirm(waiting.review_id.unwrap());
    until_state(&control, SessionState::Listening).await;
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "https://example.com\nhttps://example.com/delete\n"
    );
    control
        .command("open https://example.com/delete/fail".into())
        .await
        .unwrap();
    let waiting = control.status().await.unwrap();
    let mut events = control.events().await.unwrap();
    io.confirm(waiting.review_id.unwrap());
    timeout(Duration::from_secs(2), async {
        let mut failed = false;
        loop {
            match events.recv().await.unwrap() {
                SessionEvent::Error(message) => {
                    assert!(message.contains("open_url failed"), "{message}");
                    failed = true;
                }
                SessionEvent::State(SessionState::Listening) => {
                    assert!(failed);
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    // A matching id does not authorize a different foreground window.
    control
        .command("open https://example.com/pay".into())
        .await
        .unwrap();
    let review = control.status().await.unwrap().review_id.unwrap();
    io.window.store(1, Ordering::Relaxed);
    assert_eq!(
        click_confirm(&io, &control, review).await.unwrap(),
        ResultMsg::Failed(ERR_DRIFT_CANCELLED.into())
    );
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(
        fs::read_to_string(&log).unwrap(),
        "https://example.com\nhttps://example.com/delete\n"
    );
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn closing_brain_input_does_not_suppress_interruption_during_a_held_job() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let mic = io.microphones.lock().unwrap()[0].clone();
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: Update::Ready(Action::Text("slow".into())),
    }));
    until_logged(&io, "holding").await;
    mic.unbounded_send(vec![9]).unwrap();
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [9]));
    })
    .await
    .unwrap();
    for _ in 0..140 {
        mic.unbounded_send(vec![9]).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(input);
    tokio::time::sleep(Duration::from_millis(10)).await;
    mic.unbounded_send(vec![2_048]).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!io.tokens.lock().unwrap()[0].is_cancelled());

    io.trace.lock().unwrap().clear();
    duplex.events.push(Ok(BrainEvent::Interrupted));
    until_logged(&io, "flush").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(duplex.opens.load(Ordering::Relaxed), 1);
    assert!(io.tokens.lock().unwrap()[0].is_cancelled());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn trailing_silence_after_voiced_pcm_does_not_restart_a_finished_dialogue() {
    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    mic.unbounded_send(vec![2_048]).unwrap();
    mic.unbounded_send(vec![0; 4_800]).unwrap();
    until_inputs(&io, 4).await;
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    events.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Listening).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelling_a_queued_or_stale_other_tool_leaves_the_confirmed_action_running() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let mut origin = envelope(&control.status().await.unwrap());
    origin.command_id = "tool-a".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: origin.clone(),
        update: delete(),
    }));
    let review = until_state(&control, SessionState::Reviewing).await;
    let held = io.actuator.lock().await;
    io.confirm(review.review_id.unwrap());
    until_state(&control, SessionState::Running).await;

    let mut queued = origin.clone();
    queued.seq += 1;
    queued.command_id = "tool-b".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: queued.clone(),
        update: Update::Ready(Action::Text("after-b".into())),
    }));
    // Stale cancellation of an unqueued tool C must also avoid interrupting A or sending a ToolResult.
    duplex.events.push(Ok(withdraw("tool-c")));
    duplex.events.push(Ok(withdraw(queued.command_id)));
    duplex
        .events
        .push(Ok(BrainEvent::TextDelta("still-running".into())));
    let mut session = control.events().await.unwrap();
    duplex.until_text_read().await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    drop(held);
    duplex.events.push(Ok(BrainEvent::Finished));
    assert!(
        matches!(timeout(Duration::from_secs(2), session.recv()).await.unwrap(), Ok(SessionEvent::Text(text)) if text == "still-running")
    );

    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult {
                command_id,
                result: ResultMsg::Executed { .. }, ..
            }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Key { .. })]
    ));
}

#[tokio::test]
async fn cancelling_a_fragmented_queued_tool_after_finished_drops_all_fragments_and_retires() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&control.status().await.unwrap());
    first.command_id = "tool-a".into();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: first.clone(),
        update: Update::Ready(Action::Text("keep".into())),
    }));

    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;
    for update in [
        Update::Begin(Kind::Action),
        Update::Delta("partial".into()),
        Update::Ready(Action::Text("never".into())),
    ] {
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: second.clone(),
            update,
        }));
    }
    duplex.events.push(Ok(BrainEvent::Finished));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    duplex.events.push(Ok(withdraw(second.command_id)));
    tokio::time::sleep(Duration::from_millis(10)).await;
    drop(held);

    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

#[tokio::test(start_paused = true)]
async fn cancelling_the_last_deferred_live_call_after_job_completion_finishes_the_turn() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    let mut session = control.events().await.unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    queue_text(&duplex, &status, 1..=2);
    duplex.events.push(Ok(BrainEvent::Finished));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    io.trace.lock().unwrap().clear();
    drop(held);
    assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
    assert!(matches!(
        input.next().await,
        Some(BrainInput::Observation { .. })
    ));
    assert!(
        matches!(input.next().await, Some(BrainInput::ToolResult { command_id, .. }) if command_id == "command-1")
    );
    duplex.events.push(Ok(withdraw("command-2")));
    assert!(matches!(
        input.next().await,
        Some(BrainInput::Observation { .. })
    ));
    // No status poll or extra brain event should be needed to retire the turn.
    assert!(matches!(
        timeout(Duration::from_secs(2), session.recv())
            .await
            .unwrap(),
        Ok(SessionEvent::State(SessionState::Listening))
    ));
    assert!(!io.trace.lock().unwrap().contains(&"flush"));
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    assert!(!io.speech_tokens.lock().unwrap()[0].is_cancelled());
}

struct WakingBrain {
    events: Events<Result<BrainEvent, ModelError>>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
    phase: Arc<std::sync::atomic::AtomicU8>,
    ordinary_polls: Arc<std::sync::atomic::AtomicUsize>,
    cancel: Arc<std::sync::Mutex<Option<BrainEvent>>>,
}

impl fountaindive::models::Brain for WakingBrain {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        *self.input.lock().unwrap() = Some(input);
        let mut rx = self.events.stream();
        let phase = self.phase.clone();
        let ordinary_polls = self.ordinary_polls.clone();
        let cancel = self.cancel.clone();
        futures::stream::poll_fn(move |cx| {
            use futures::StreamExt as _;
            use std::task::Poll;
            if let Poll::Ready(item) = rx.poll_next_unpin(cx) {
                ordinary_polls.store(0, Ordering::SeqCst);
                return Poll::Ready(item);
            }
            if phase
                .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if phase
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Poll::Ready(Some(Ok(cancel.lock().unwrap().take().expect("withdrawal"))));
            }
            if phase
                .compare_exchange(3, 4, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Poll::Ready(Some(Ok(BrainEvent::Finished)));
            }
            ordinary_polls.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        })
        .boxed()
    }
}

#[tokio::test]
async fn ready_cancellation_beats_draining_a_queued_tool_when_active_job_completes() {
    let io = duplex_harness();
    let phase = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let ordinary_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let brain = Arc::new(WakingBrain {
        events: Events::default(),
        input: Default::default(),
        phase: phase.clone(),
        ordinary_polls: ordinary_polls.clone(),
        cancel: Default::default(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: brain.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    control.command("explain the frame".into()).await.unwrap();
    let mut input = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(rx) = brain.input.lock().unwrap().take() {
                break rx;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&status);
    first.command_id = "tool-a".into();
    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;

    brain.events.push(Ok(BrainEvent::Update {
        envelope: first,
        update: Update::Ready(Action::Text("keep".into())),
    }));
    brain.events.push(Ok(BrainEvent::Update {
        envelope: second.clone(),
        update: Update::Ready(Action::Text("never".into())),
    }));
    timeout(Duration::from_secs(2), async {
        while ordinary_polls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // Trigger wake+Pending on first poll after `tool-a` completes, then withdraw tool-b on the next poll.
    *brain.cancel.lock().unwrap() = Some(withdraw(second.command_id));
    phase.store(1, Ordering::SeqCst);
    drop(held);
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(input.next().await.is_none());
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;

    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

struct CoopBrain {
    tx: tokio::sync::mpsc::Sender<Result<BrainEvent, ModelError>>,
    rx: std::sync::Mutex<Option<tokio::sync::mpsc::Receiver<Result<BrainEvent, ModelError>>>>,
    input: std::sync::Mutex<Option<Input<BrainInput>>>,
    phase: Arc<std::sync::atomic::AtomicU8>,
    cancel: Arc<std::sync::Mutex<Option<BrainEvent>>>,
    budget_exhausted: Arc<std::sync::atomic::AtomicBool>,
}

impl fountaindive::models::Brain for CoopBrain {
    fn open(&self, _: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        use futures::{FutureExt as _, stream};
        use std::task::Poll;

        *self.input.lock().unwrap() = Some(input);
        let rx = self.rx.lock().unwrap().take().unwrap();
        let tx = self.tx.clone();
        let phase = self.phase.clone();
        let cancel = self.cancel.clone();
        let budget_exhausted = self.budget_exhausted.clone();
        let (btx, mut brx) = tokio::sync::mpsc::channel(256);
        for _ in 0..256 {
            btx.try_send(()).unwrap();
        }
        let driver = async move {
            std::future::poll_fn(|cx| {
                if phase
                    .compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    tx.try_send(Ok(cancel.lock().unwrap().take().expect("withdrawal")))
                        .unwrap();
                    tx.try_send(Ok(BrainEvent::Finished)).unwrap();
                    while tokio::task::coop::has_budget_remaining() {
                        match brx.poll_recv(cx) {
                            Poll::Ready(Some(())) => {}
                            Poll::Ready(None) | Poll::Pending => break,
                        }
                    }
                    budget_exhausted
                        .store(!tokio::task::coop::has_budget_remaining(), Ordering::SeqCst);
                }
                Poll::<()>::Pending
            })
            .await
        }
        .fuse()
        .boxed();

        stream::unfold(Some((rx, driver)), |state| async move {
            let (mut rx, mut driver) = state?;
            let item = tokio::select! {
                biased;
                item = rx.recv() => item,
                () = &mut driver => rx.recv().await,
            };
            item.map(|value| (value, Some((rx, driver))))
        })
        .boxed()
    }
}

#[tokio::test]
async fn exhausted_coop_budget_cancellation_still_beats_draining_a_queued_tool() {
    let io = duplex_harness();
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let phase = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let budget_exhausted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let brain = Arc::new(CoopBrain {
        tx: tx.clone(),
        rx: std::sync::Mutex::new(Some(rx)),
        input: Default::default(),
        phase: phase.clone(),
        cancel: Default::default(),
        budget_exhausted: budget_exhausted.clone(),
    });
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: brain.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    control.command("explain the frame".into()).await.unwrap();
    let mut input = timeout(Duration::from_secs(2), async {
        loop {
            if let Some(rx) = brain.input.lock().unwrap().take() {
                break rx;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    let held = io.actuator.lock().await;
    let mut first = envelope(&status);
    first.command_id = "tool-a".into();
    let mut second = first.clone();
    second.seq += 1;
    second.command_id = "tool-b".into();
    second.observation_id = None;

    tx.send(Ok(BrainEvent::Update {
        envelope: first,
        update: Update::Ready(Action::Text("keep".into())),
    }))
    .await
    .unwrap();
    tx.send(Ok(BrainEvent::Update {
        envelope: second.clone(),
        update: Update::Ready(Action::Text("never".into())),
    }))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    *brain.cancel.lock().unwrap() = Some(withdraw(second.command_id));
    phase.store(1, Ordering::SeqCst);
    drop(held);
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::ToolResult { command_id, .. }) if command_id == "tool-a"
        ));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(input.next().await.is_none());
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Listening).await;

    assert!(budget_exhausted.load(Ordering::SeqCst));
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "keep"
    ));
}

#[tokio::test]
async fn excess_unconsumed_tool_feedback_emits_error_and_pauses() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start_responsive(io.clone()).await;
    let _input = duplex.input.lock().unwrap().take().unwrap();
    let mut session = control.events().await.unwrap();
    let base = control.status().await.unwrap();
    timeout(Duration::from_secs(4), async {
        for seq in 1..=96 {
            if control.status().await.unwrap().state == SessionState::Paused {
                break;
            }
            let mut header = envelope(&base);
            header.observation_id = None;
            header.seq = seq;
            header.command_id = format!("cmd-{seq}");
            duplex.events.push(Ok(BrainEvent::Update {
                envelope: header,
                update: Update::Ready(Action::Text(format!("t-{seq}"))),
            }));
            while io.applied.lock().unwrap().len() < seq as usize
                && control.status().await.unwrap().state != SessionState::Paused
            {
                tokio::task::yield_now().await;
            }
        }
        loop {
            match session.recv().await.unwrap() {
                SessionEvent::Error(reason) => {
                    assert_eq!(reason, "Too many pending responses");
                    break;
                }
                _ => continue,
            }
        }
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Paused).await;
}

#[tokio::test]
async fn instant_tab_switch_invalidates_stale_pre_tab_observation() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control.command("next tab".into()).await.unwrap();
    assert_eq!(control.status().await.unwrap().observation_id, None);
    let mut next = envelope(&control.status().await.unwrap());
    next.observation_id = Some(1);
    assert!(matches!(
        control
            .submit(next, Update::Ready(Action::Text("x".into())))
            .await
            .unwrap(),
        ResultMsg::Nack { reason, .. } if reason == "Stale observation"
    ));
}

#[tokio::test(start_paused = true)]
async fn ambient_noise_adapts_speech_onset_floor_and_real_speech_opens_brain() {
    let ambient: Vec<i16> = (0..320)
        .map(|i| {
            let t = std::f64::consts::TAU * i as f64 / 320.0;
            (207.0 * (3.0 * t).cos() + 143.0 * (7.0 * t).cos() + 91.0 * (31.0 * t).cos()).round()
                as i16
        })
        .collect();
    let cold_ambient: Vec<i16> = ambient
        .iter()
        .map(|&s| (f32::from(s) * 2.65).round() as i16)
        .collect();
    let speech: Vec<i16> = (0..4_800)
        .map(|i| (4_417.0 * (std::f64::consts::TAU * i as f64 / 80.0).cos()).round() as i16)
        .collect();

    let io = duplex_harness();
    let control = io.start().await;
    let mic = io.microphones.lock().unwrap()[0].clone();
    for _ in 0..200 {
        mic.unbounded_send(ambient.clone()).unwrap();
    }
    for _ in 0..100 {
        mic.unbounded_send(cold_ambient.clone()).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Listening
    );
    assert!(io.brains.lock().unwrap().is_empty());

    mic.unbounded_send(speech).unwrap();
    until_inputs(&io, 2).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert_eq!(io.brains.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn interrupted_or_failed_brain_during_review_flushes_playback_while_preserving_review() {
    for fail in [false, true] {
        let io = duplex_harness();
        let (duplex, control) = GatedDuplex::start(io.clone()).await;
        let mut played = duplex.played.stream();
        duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
        assert_eq!(next_played(&mut played).await, vec![1]);
        duplex.events.push(Ok(BrainEvent::Audio(vec![2])));

        let status = control.status().await.unwrap();
        duplex.events.push(Ok(BrainEvent::Update {
            envelope: envelope(&status),
            update: delete(),
        }));
        let review = until_state(&control, SessionState::Reviewing).await;

        io.trace.lock().unwrap().clear();
        if fail {
            duplex.events.push(Err(ModelError::Protocol("boom".into())));
        } else {
            duplex.events.push(Ok(BrainEvent::Interrupted));
        }
        until_logged(&io, "flush").await;
        duplex.release_audio.add_permits(4);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            control.status().await.unwrap().state,
            SessionState::Reviewing
        );
        assert!(played.try_recv().is_err());

        io.confirm(review.review_id.unwrap());
        until_state(&control, SessionState::Paused).await;
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn dialogue_stays_alive_for_barge_in_while_audio_is_playing_after_finished() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    duplex.playing.store(true, Ordering::Relaxed);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::Finished));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send(vec![2_048, 7]).unwrap();
    let mut input = duplex.input.lock().unwrap().take().unwrap();
    timeout(Duration::from_secs(2), async {
        assert!(matches!(input.next().await, Some(BrainInput::Text(_))));
        assert!(matches!(
            input.next().await,
            Some(BrainInput::Observation { .. })
        ));
        assert!(matches!(input.next().await, Some(BrainInput::Audio(pcm)) if pcm == [2_048, 7]));
    })
    .await
    .unwrap();

    let mut events = control.events().await.unwrap();
    duplex.playing.store(false, Ordering::Relaxed);
    timeout(Duration::from_secs(2), async {
        while !matches!(
            events.recv().await,
            Ok(SessionEvent::State(SessionState::Listening))
        ) {}
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn excessive_queued_audio_fails_turn_and_flushes_playback() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut events = control.events().await.unwrap();
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    for sample in 2..=514 {
        duplex.events.push(Ok(BrainEvent::Audio(vec![sample])));
    }
    timeout(Duration::from_secs(2), async {
        while !matches!(
            events.recv().await,
            Ok(SessionEvent::Error(reason)) if reason == "Too many queued audio chunks"
        ) {}
    })
    .await
    .unwrap();
    until_state(&control, SessionState::Paused).await;
    assert!(io.trace.lock().unwrap().contains(&"flush"));
}

#[tokio::test]
async fn first_voiced_packets_after_playback_drain_are_not_lost_to_retiring_dialogue() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let _input = duplex.read_opening().await;
    let mut played = duplex.played.stream();
    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    assert_eq!(next_played(&mut played).await, vec![1]);

    duplex.playing.store(true, Ordering::Relaxed);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::Finished));
    timeout(Duration::from_secs(2), duplex.finished.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);

    duplex.playing.store(false, Ordering::Relaxed);
    let mic = io.microphones.lock().unwrap()[0].clone();
    for _ in 0..15 {
        mic.unbounded_send(vec![2_048; 320]).unwrap();
    }
    timeout(Duration::from_secs(2), async {
        while duplex.opens.load(Ordering::Relaxed) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let mut input2 = duplex.input.lock().unwrap().take().unwrap();
    let opening = timeout(Duration::from_secs(2), async {
        let mut samples = 0;
        while let Some(item) = input2.next().await {
            if let BrainInput::Audio(pcm) = item {
                samples += pcm.len();
                if samples >= 15 * 320 {
                    return samples;
                }
            }
        }
        panic!("second turn closed without opening audio");
    })
    .await
    .unwrap();
    assert_eq!(opening, 15 * 320);
}

#[tokio::test]
async fn instant_tab_switch_rechecks_live_focus_before_sending_key() {
    struct FocusShiftDesktop {
        io: Arc<Harness>,
        observes: std::sync::atomic::AtomicUsize,
    }

    impl DesktopBackend for FocusShiftDesktop {
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            Box::pin(async move {
                let n = self.observes.fetch_add(1, Ordering::Relaxed);
                let mut frame = self.io.observe(request).await?;
                let window = frame.active_window.as_mut().unwrap();
                if n == 0 {
                    window.app = Some("Chrome".into());
                } else {
                    window.app = Some("Code".into());
                    window.title = "main.rs — Visual Studio Code".into();
                }
                Ok(frame)
            })
        }

        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: tokio_util::sync::CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            self.io.apply(id, primitive, token)
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            DesktopBackend::events(self.io.as_ref())
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.io.release_all_inputs()
        }

        fn capabilities(&self) -> Capabilities {
            self.io.capabilities()
        }
    }

    let io = duplex_harness();
    let desktop = Arc::new(FocusShiftDesktop {
        io: io.clone(),
        observes: Default::default(),
    });
    let control = start_control(
        config(),
        desktop.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let err = control.command("next tab".into()).await.unwrap_err();
    assert!(
        matches!(err, ControlError::InvalidRequest(reason) if reason == "Focused window is no longer a browser")
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(desktop.observes.load(Ordering::Relaxed) >= 2);

    desktop.observes.store(0, Ordering::Relaxed);
    let err = control.command("select all".into()).await.unwrap_err();
    assert!(
        matches!(err, ControlError::InvalidRequest(reason) if reason == "Focused window is no longer a browser")
    );
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.brains.lock().unwrap().is_empty());
}

#[tokio::test]
async fn voice_tab_switch_from_listening_retires_generation() {
    struct NextTabSpeech;

    impl fountaindive::models::Speech for NextTabSpeech {
        fn open(&self, _ctx: Ctx, input: Input<Pcm>) -> Output<fountaindive::models::SpeechEvent> {
            input
                .map(|_| Ok(fountaindive::models::SpeechEvent::Final("next tab".into())))
                .boxed()
        }
    }

    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: Arc::new(NextTabSpeech),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    let before = control.status().await.unwrap();
    let mut stale = envelope(&before);
    stale.observation_id = None;

    io.microphones.lock().unwrap()[0]
        .unbounded_send(vec![9])
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty()
            || control.status().await.unwrap().state != SessionState::Listening
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let after = control.status().await.unwrap();
    assert!(after.generation_id > before.generation_id);
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Key { chord })] if chord == &["Ctrl", "Tab"]
    ));
    assert!(matches!(
        control
            .submit(stale, Update::Ready(Action::Text("x".into())))
            .await
            .unwrap(),
        ResultMsg::Nack { reason, .. } if reason == "Stale session or generation"
    ));
}

#[tokio::test]
async fn review_deferred_audio_stays_fifo_when_new_audio_arrives_during_confirmed_job() {
    let io = duplex_harness();
    let (duplex, control) = GatedDuplex::start(io.clone()).await;
    let mut played = duplex.played.stream();
    let status = control.status().await.unwrap();
    duplex.events.push(Ok(BrainEvent::Update {
        envelope: envelope(&status),
        update: delete(),
    }));
    let review = until_state(&control, SessionState::Reviewing).await;

    duplex.events.push(Ok(BrainEvent::Audio(vec![1])));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(played.try_recv().is_err());

    let held = io.actuator.lock().await;
    io.confirm(review.review_id.unwrap());
    until_state(&control, SessionState::Running).await;

    duplex.events.push(Ok(BrainEvent::Audio(vec![2])));
    assert_eq!(next_played(&mut played).await, vec![1]);
    duplex.release_audio.add_permits(1);
    assert_eq!(next_played(&mut played).await, vec![2]);

    drop(held);
    duplex.release_audio.add_permits(1);
    duplex.events.push(Ok(BrainEvent::Finished));
    duplex.read_single_result().await;
    until_state(&control, SessionState::Listening).await;
}

#[tokio::test]
async fn browser_shortcuts_use_platform_chords_locally_only_when_driveable() {
    let io = duplex_harness();
    let control = start_control(
        config(),
        Arc::new(SwitchingDesktop(io.clone())),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            brain: io.clone(),
            speech: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mac = cfg!(target_os = "macos");
    let modifier = if mac { "Cmd" } else { "Ctrl" };
    let cases: &[(&[&str], [&str; 2])] = &[
        (&["select all", "全选"], [modifier, "a"]),
        (
            &["reload", "refresh", "刷新", "刷新页面", "重新加载"],
            [modifier, "r"],
        ),
        (
            &["back", "go back", "后退", "返回上一页"],
            if mac { ["Cmd", "["] } else { ["Alt", "Left"] },
        ),
        (
            &["forward", "go forward", "前进"],
            if mac { ["Cmd", "]"] } else { ["Alt", "Right"] },
        ),
        (&["find", "查找", "页内查找"], [modifier, "f"]),
    ];
    for &(phrases, expected) in cases {
        for &phrase in phrases {
            control.command(phrase.into()).await.unwrap();
            let applied = std::mem::take(&mut *io.applied.lock().unwrap());
            assert!(
                matches!(applied.as_slice(),[(_, Primitive::Key {chord})] if chord==&expected),
                "{phrase}: {applied:?}"
            );
        }
    }
    assert!(io.brains.lock().unwrap().is_empty());
    assert!(io.goals.lock().unwrap().is_empty());
    assert!(io.checks.lock().unwrap().is_empty());

    // Without injection capability the owner keeps the ordinary prompt path.
    io.capture_only.store(true, Ordering::Relaxed);
    control.command("reload".into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[0],BrainInput::Text(text) if text=="reload"));
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn windows_browser_classes_require_a_browser_title_for_local_shortcuts() {
    for (id, browser) in [(3, false), (4, true), (5, true), (6, true), (7, false)] {
        let io = duplex_harness();
        io.window.store(id, Ordering::Relaxed);
        let control = start_control(
            config(),
            Arc::new(SwitchingDesktop(io.clone())),
            io.clone(),
            Some(io.clone()),
            ModelBundle {
                decider: Arc::new(NoopDecider),
                brain: io.clone(),
                speech: io.clone(),
                motor: io.clone(),
                verify: io.clone(),
                capabilities: io.capabilities,
            },
        )
        .await
        .unwrap();
        control.command("next tab".into()).await.unwrap();
        if browser {
            assert!(
                matches!(io.applied.lock().unwrap().as_slice(), [(_, Primitive::Key { chord })] if chord == &["Ctrl","Tab"])
            );
            assert!(io.brains.lock().unwrap().is_empty());
        } else {
            until_inputs(&io, 2).await;
            assert!(io.applied.lock().unwrap().is_empty());
            assert!(
                matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(text) if text == "next tab")
            );
        }
    }
}

async fn click_confirm(
    io: &support::Harness,
    control: &ControlHandle,
    id: u64,
) -> Result<ResultMsg, Arc<fountaindive::control::ControlError>> {
    let mut outcomes = control.review_outcomes();
    io.confirm(id);
    let (attempt, result) = tokio::time::timeout(Duration::from_secs(3), outcomes.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attempt, id);
    result
}

#[tokio::test]
async fn dry_run_locates_and_returns_the_numbered_hud_preview_without_actuating() {
    use fountaindive::overlay::HudPresentation;
    let io = Arc::new(Harness::default());
    io.capture_only.store(true, Ordering::Relaxed);
    let control = io
        .start_with_config(ControlConfig {
            execution_mode: ExecutionMode::DryRun,
            ..config()
        })
        .await;
    let result = submit(&control, query_click("Send")).await.unwrap();
    let ResultMsg::Planned {
        observation_id: 1,
        preview: Some(preview),
    } = result
    else {
        panic!("{result:?}")
    };
    assert_eq!(preview.step_index.unwrap().get(), 1);
    assert_eq!(
        io.preview_surface.presentation(),
        HudPresentation::DryRun(vec![preview])
    );
    assert!(matches!(
        io.goals.lock().unwrap().as_slice(),
        [MotorGoal::Locate { .. }]
    ));
    let drag = Update::Ready(Action::Drag {
        from: Target::Query("handle".into()),
        to: Target::Query("folder".into()),
    });
    assert!(matches!(
        submit(&control, drag).await,
        Ok(ResultMsg::Planned {
            preview: Some(_),
            ..
        })
    ));
    assert_eq!(io.goals.lock().unwrap().len(), 3);
    for update in [
        semantic("launch_app", "never-launch"),
        semantic("clipboard_paste", "hello"),
        delete(),
    ] {
        assert!(matches!(
            submit(&control, update).await,
            Ok(ResultMsg::Planned { preview: None, .. })
        ));
        assert_eq!(
            io.preview_surface.presentation(),
            HudPresentation::DryRun(vec![])
        );
    }
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(control.status().await.unwrap().review_id.is_none());
}

#[tokio::test]
async fn changed_pixels_or_invalid_locations_cannot_authorize_a_query() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let id = review(&control, query_click("Delete")).await;
    io.pixel.store(200, Ordering::Relaxed);
    assert_eq!(
        click_confirm(&io, &control, id).await.unwrap(),
        ResultMsg::Failed(ERR_DRIFT_CANCELLED.into())
    );
    assert_eq!(io.goals.lock().unwrap().len(), 1);
    control.resume().await.unwrap();
    *io.motor_events.lock().unwrap() = Some(vec![
        MotorEvent::Target {
            observation_id: 5,
            point: NormPoint { x: 1.1, y: 0.5 },
            bounds: None,
        },
        MotorEvent::Finished {
            status: MotorStatus::Completed,
        },
    ]);
    assert!(matches!(
        submit(&control, query_click("Send")).await,
        Err(ControlError::Model(ModelError::Protocol(_)))
    ));
    assert!(control.status().await.unwrap().review_id.is_none());
    assert!(io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn review_listens_for_early_stop_and_a_spoken_confirmation_needs_a_final_result() {
    use fountaindive::models::SpeechEvent::*;
    // Local patch: a spoken stop ends the task but keeps the app listening.
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    review(&control, delete()).await;
    recorder.recognition.push(Ok(Partial("confirm".into())));
    recorder.recognition.push(Ok(Partial("stop".into())));
    until_state(&control, SessionState::Listening).await;
    assert!(recorder.io.applied.lock().unwrap().is_empty());
    assert!(recorder.io.brains.lock().unwrap().is_empty());
}

/// Local patch: the user may confirm out loud, on a final result only.
#[tokio::test]
async fn a_final_spoken_yes_confirms_a_review() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    review(&control, delete()).await;
    recorder.recognition.push(Ok(Partial("confirm".into())));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Reviewing);
    recorder.recognition.push(Ok(Final("confirm".into())));
    until_logged(&recorder.io, "apply").await;
    assert_eq!(recorder.io.applied.lock().unwrap().len(), 1);
}

/// Local patch: the user may decline out loud; the review is cancelled.
#[tokio::test]
async fn a_final_spoken_no_cancels_a_review() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    review(&control, delete()).await;
    recorder.recognition.push(Ok(Final("no".into())));
    until_state(&control, SessionState::Paused).await;
    assert!(recorder.io.applied.lock().unwrap().is_empty());
}

#[tokio::test]
async fn wake_filters_pcm_and_background_before_provisional_and_committed_commands() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(true);
    let io = &recorder.io;
    let control = start_control(
        ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..config()
        },
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder.recognition.push(Ok(Audio(voiced_onset())));
    recorder
        .recognition
        .push(Ok(Final("Diver in the room".into())));
    // Local patch: speech without the wake word is no longer dropped by a
    // word list. It reaches the model labelled as possibly not addressed,
    // and the harness does nothing with it itself.
    until_inputs(io, 2).await;
    assert!(matches!(&io.brain_inputs.lock().unwrap()[0], BrainInput::Text(t)
        if t.starts_with("[Said near the Mac without your name; it may be") && t.ends_with("Diver in the room")));
    assert!(io.applied.lock().unwrap().is_empty());
    // The model decides it was not for it and says nothing.
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    recorder.recognition.push(Ok(Partial("Dive, draft".into())));
    timeout(Duration::from_secs(1), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    recorder.recognition.push(Ok(Final("Dive, draft".into())));
    until_inputs(io, 4).await;
    // Local patch: heard words stay on the pill while the filter decides.
    assert_eq!(recorder.partials(), ["Diver in the room", "", "draft", ""]);
    assert!(matches!(&io.brain_inputs.lock().unwrap()[2],BrainInput::Text(t) if t=="draft"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    recorder.recognition.push(Ok(Partial("Dive, stop".into())));
    // Local patch: a spoken stop ends the task but keeps the app listening.
    until_state(&control, SessionState::Listening).await;
}

#[tokio::test]
async fn dictated_text_is_sliced_only_from_committed_asr() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    recorder
        .recognition
        .push(Ok(Partial("type delete this".into())));
    // Local patch: only the explicit "dictate" form types words literally;
    // "type: …" depends on whisper's punctuation and goes to the model.
    recorder
        .recognition
        .push(Ok(Final("Dictate: MiXeD  字！  ".into())));
    timeout(Duration::from_secs(2), async {
        while recorder.io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(recorder.io.applied.lock().unwrap().as_slice(),[(_,Primitive::Text(t))] if t=="MiXeD  字！  ")
    );
    assert!(recorder.io.brains.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

#[test]
fn heard_prefix_requires_matching_playback_evidence() {
    use fountaindive::{
        audio::{MockAudio, PlaybackPosition, heard_prefix},
        models::{OutputId, PlaybackKey, PlaybackPrecision::*, brain::history::EpochId},
    };
    let audio = MockAudio::new();
    let key = PlaybackKey {
        epoch: EpochId(1),
        output_id: OutputId(2),
    };
    let prefix = || heard_prefix(key, 4800, audio.playback_position());
    assert_eq!(prefix().precision, Unknown);
    for precision in [Confirmed, Estimated] {
        audio.set_playback_position(Some(PlaybackPosition {
            key,
            samples: 1200,
            precision,
        }));
        assert_eq!(prefix().samples, 1200);
        assert_eq!(prefix().precision, precision);
    }
    audio.set_playback_position(Some(PlaybackPosition {
        key: PlaybackKey {
            epoch: EpochId(2),
            ..key
        },
        samples: 1200,
        precision: Confirmed,
    }));
    assert_eq!(prefix().precision, Unknown);
    assert_eq!(prefix().samples, 0);
}

#[tokio::test]
async fn barge_in_samples_the_active_output_before_flushing() {
    use fountaindive::{
        audio::{MockAudio, PlaybackPosition},
        models::PlaybackPrecision::*,
    };
    let io = duplex_harness();
    let audio = Arc::new(MockAudio::new());
    let control = start_control(
        config(),
        io.clone(),
        io.clone(),
        Some(audio.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    audio.push_capture(voiced_onset()).unwrap();
    until_inputs(&io, 2).await;
    let brain = io.brains.lock().unwrap()[0].1.clone();
    for precision in [Confirmed, Estimated, Unknown] {
        brain
            .unbounded_send(BrainEvent::Audio(vec![7; 4800]))
            .unwrap();
        let key = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(key) = audio.playback_key() {
                    break key;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        audio.set_playback_position((precision != Unknown).then_some(PlaybackPosition {
            key,
            samples: 1200,
            precision,
        }));
        brain.unbounded_send(BrainEvent::Interrupted).unwrap();
        timeout(Duration::from_secs(2), async {
            while audio.is_playing() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            audio.heard_prefix(),
            Some(PlaybackPosition {
                key,
                samples: if precision == Unknown { 0 } else { 1200 },
                precision
            })
        );
    }
    control.stop().await.unwrap();
}

#[tokio::test]
async fn resumed_speech_cancels_a_pending_decision_and_ignore_never_opens_brain() {
    use fountaindive::models::{SpeechEvent::*, decider::*};
    type Request = (Ctx, String, Vec<String>);
    struct Decisions(tokio::sync::mpsc::UnboundedSender<Request>);
    impl Decider for Decisions {
        fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
            panic!("missing context")
        }
        fn addressability_with_context(
            &self,
            ctx: Ctx,
            text: String,
            recent: Vec<String>,
        ) -> Decision<AddressabilityVerdict> {
            let stalled = text == "stale";
            let ignore = text == "background";
            self.0.send((ctx, text, recent)).unwrap();
            Box::pin(async move {
                if stalled {
                    std::future::pending().await
                } else if ignore {
                    Ok(AddressabilityVerdict::Ignore)
                } else {
                    Ok(AddressabilityVerdict::Command)
                }
            })
        }
        fn verify_frames(&self, ctx: Ctx, input: VerifyFramesInput) -> Decision<Verdict> {
            NoopDecider.verify_frames(ctx, input)
        }
        fn risk_escalation(&self, ctx: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
            NoopDecider.risk_escalation(ctx, input)
        }
        fn rerank_candidates(&self, ctx: Ctx, input: RerankInput) -> Decision<RerankVerdict> {
            NoopDecider.rerank_candidates(ctx, input)
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = start_control(
        config(),
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(Decisions(tx)),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder.recognition.push(Ok(Partial("stale".into())));
    let (stale, _, _) = rx.recv().await.unwrap();
    recorder.recognition.push(Ok(Partial(String::new())));
    timeout(Duration::from_secs(1), stale.cancellation_token.cancelled())
        .await
        .unwrap();
    recorder.recognition.push(Ok(Partial("first".into())));
    recorder.recognition.push(Ok(Final("first".into())));
    until_inputs(io, 2).await;
    assert_eq!(rx.recv().await.unwrap().1, "first");
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    recorder.recognition.push(Ok(Final("background".into())));
    let (_, text, recent) = rx.recv().await.unwrap();
    assert_eq!(text, "background");
    assert_eq!(recent, ["user: first"]);
    recorder.recognition.push(Ok(Partial("next".into())));
    assert_eq!(rx.recv().await.unwrap().1, "next");
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn replaced_utterance_cannot_commit_after_a_local_command() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let control = recorder.start().await;
    recorder.recognition.push(Ok(SpeechStarted));
    recorder.recognition.push(Ok(Partial("type stale".into())));
    timeout(Duration::from_secs(2), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control.command("new turn".into()).await.unwrap();
    until_inputs(&recorder.io, 2).await;
    recorder.recognition.push(Ok(Final("type stale".into())));
    recorder.recognition.push(Ok(SpeechEnded));
    recorder.recognition.push(Err(ModelError::Cancelled));
    let token = recorder.microphone.lock().unwrap().clone().unwrap();
    timeout(Duration::from_secs(2), token.cancelled())
        .await
        .unwrap();
    assert!(recorder.io.applied.lock().unwrap().is_empty());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    // Local patch: the words are no longer thrown away because another
    // command started while they were said; they reach the running model as
    // the next message, and nothing runs locally.
    assert!(spoken(&recorder.io).iter().any(|text| text == "type stale"));
    assert_eq!(recorder.io.brains.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

#[tokio::test]
async fn wake_words_with_local_decider_do_not_drop_stripped_command() {
    use fountaindive::models::{LocalDecider, SpeechEvent::*};
    let recorder = Recorder::listening(true);
    let io = &recorder.io;
    let control = start_control(
        ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..config()
        },
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(LocalDecider {
                wake_words: vec!["Dive".into()],
            }),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder
        .recognition
        .push(Ok(Partial("Dive, click Save".into())));
    recorder
        .recognition
        .push(Ok(Final("Dive, click Save".into())));
    until_inputs(io, 2).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[0],
        BrainInput::Text(text) if text == "click Save"
    ));
    recorder.recognition.push(Ok(Final("取消".into())));
    until_state(&control, SessionState::Paused).await;
}

#[tokio::test]
async fn hud_editing_remember_returns_to_active_state() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.hud.push(OverlayEvent::BeginEdit);
    until_state(&control, SessionState::Editing).await;
    io.hud.push(OverlayEvent::SubmitCommand("remember ".into()));
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state == SessionState::Editing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_refuses_confirmation_gated_actions_outside_mcp() {
    use fountaindive::{overlay::NoopOverlay, ui_copy::ERR_REVIEW_UNAVAILABLE};

    let io = Arc::new(Harness::default());
    let control = io
        .start_with_overlay(
            ControlConfig {
                action_block_enabled: true,
                ..config()
            },
            Arc::new(NoopOverlay::new()),
        )
        .await;

    // Direct non-MCP submission fails fast before entering Reviewing.
    let direct = submit(&control, delete()).await.unwrap();
    assert_eq!(direct, ResultMsg::Failed(ERR_REVIEW_UNAVAILABLE.into()));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(status.review_id.is_none());

    // Action block containing a destructive step aborts cleanly with the same error.
    let block = ActionBlock::new(vec![ActionBlockStep::PressKey {
        chord: vec!["Shift".into(), "Cmd".into(), "Delete".into()],
    }])
    .unwrap();
    let block_result = submit(&control, Update::Block(block)).await.unwrap();
    assert!(matches!(
        block_result,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 0,
            planned_steps: 1,
            state: SessionState::Ready,
            ref reason,
        }) if reason == ERR_REVIEW_UNAVAILABLE
    ));
    assert!(control.status().await.unwrap().review_id.is_none());

    // Non-MCP Brain turn tool call also receives Failed instead of entering Reviewing.
    control.command("remove it".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let offset = io.brain_inputs.lock().unwrap().len();
    let id = queue_brain_update(&io, &control, delete()).await;
    until_inputs(&io, offset + 1).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[offset],
        BrainInput::ToolResult {
            command_id,
            result: ResultMsg::Failed(reason), ..
        } if command_id == &id && reason == ERR_REVIEW_UNAVAILABLE
    ));
    let status = control.status().await.unwrap();
    assert_ne!(status.state, SessionState::Reviewing);
    assert!(status.review_id.is_none());
    assert!(io.applied.lock().unwrap().is_empty());

    // Subsequent safe action still executes normally.
    let safe = submit(&control, Update::Ready(Action::Text("safe".into())))
        .await
        .unwrap();
    assert!(matches!(safe, ResultMsg::Executed { .. }));
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "safe"
    ));
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_step_confirm_refuses_safe_action_without_entering_reviewing() {
    use fountaindive::{overlay::NoopOverlay, ui_copy::ERR_REVIEW_UNAVAILABLE};

    let io = Arc::new(Harness::default());
    let control = io
        .start_with_overlay(
            ControlConfig {
                execution_mode: ExecutionMode::StepConfirm,
                ..config()
            },
            Arc::new(NoopOverlay::new()),
        )
        .await;
    let mut events = control.events().await.unwrap();

    let result = submit(&control, Update::Ready(Action::Text("safe".into())))
        .await
        .unwrap();
    assert_eq!(result, ResultMsg::Failed(ERR_REVIEW_UNAVAILABLE.into()));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(status.review_id.is_none());
    assert!(io.applied.lock().unwrap().is_empty());
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(
            event,
            SessionEvent::State(SessionState::Reviewing)
        ));
    }
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_mixed_action_block_aborts_on_destructive_step_without_reviewing() {
    use fountaindive::{overlay::NoopOverlay, ui_copy::ERR_REVIEW_UNAVAILABLE};

    let io = Arc::new(Harness::default());
    let control = io
        .start_with_overlay(
            ControlConfig {
                action_block_enabled: true,
                ..config()
            },
            Arc::new(NoopOverlay::new()),
        )
        .await;
    let mut events = control.events().await.unwrap();

    let block = ActionBlock::new(vec![
        ActionBlockStep::TypeText {
            text: "first".into(),
        },
        ActionBlockStep::PressKey {
            chord: vec!["Shift".into(), "Cmd".into(), "Delete".into()],
        },
        ActionBlockStep::TypeText {
            text: "tail".into(),
        },
    ])
    .unwrap();
    let result = submit(&control, Update::Block(block)).await.unwrap();
    assert!(matches!(
        result,
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: 1,
            planned_steps: 2,
            state,
            ref reason,
        }) if state != SessionState::Reviewing && reason == ERR_REVIEW_UNAVAILABLE
    ));
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Text(text))] if text == "first"
    ));
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Ready);
    assert!(status.review_id.is_none());
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(
            event,
            SessionEvent::State(SessionState::Reviewing)
        ));
    }
    control.stop().await.unwrap();
}

#[tokio::test]
async fn noop_overlay_refusal_does_not_leave_stale_review_observation() {
    use fountaindive::{desktop::FakeDesktop, overlay::NoopOverlay, ui_copy::ERR_REVIEW_UNAVAILABLE};

    let io = Arc::new(Harness::default());
    let desktop = Arc::new(FakeDesktop::new());
    let control = start_control(
        config(),
        desktop.clone(),
        Arc::new(NoopOverlay::new()),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();

    control.command("edit".into()).await.unwrap();
    until_inputs(&io, 2).await;
    let refused_obs = control.status().await.unwrap().observation_id;
    assert_eq!(refused_obs, Some(1));

    // FakeDesktop has no active window; judging the delete chord captures frame 2 before refusal.
    let offset = io.brain_inputs.lock().unwrap().len();
    let backspace_id = queue_brain_update(
        &io,
        &control,
        delete(),
    )
    .await;
    until_inputs(&io, offset + 2).await;
    assert!(matches!(
        &io.brain_inputs.lock().unwrap()[offset],
        BrainInput::ToolResult {
            command_id,
            result: ResultMsg::Failed(reason), ..
        } if command_id == &backspace_id && reason == ERR_REVIEW_UNAVAILABLE
    ));
    let after_refusal = control.status().await.unwrap();
    assert_ne!(after_refusal.observation_id, refused_obs);
    assert!(desktop.recorded().is_empty());

    // Action::Wait bypasses admission, keeping review_observation untouched if it had leaked.
    let wait_envelope = envelope(&after_refusal);
    let brain = io.brains.lock().unwrap().last().unwrap().1.clone();
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: wait_envelope.clone(),
            update: Update::Ready(Action::Wait(Duration::from_secs(60))),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().next_seq <= wait_envelope.seq {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let stale_cancel = Envelope {
        observation_id: refused_obs,
        ..wait_envelope
    };
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: stale_cancel.clone(),
            update: Update::Cancelled("cancel".into()),
        })
        .unwrap();
    assert!(matches!(
        control
            .submit(stale_cancel, Update::Cancelled("cancel".into()))
            .await
            .unwrap(),
        ResultMsg::Nack { ref reason, .. } if reason == "Stale observation"
    ));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

/// Local patch: a session with a wake word configured, as the app runs.
async fn wake_control(recorder: &Arc<Recorder>) -> ControlHandle {
    let io = &recorder.io;
    start_control(
        ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..config()
        },
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap()
}

fn spoken(io: &Harness) -> Vec<String> {
    io.brain_inputs
        .lock()
        .unwrap()
        .iter()
        .filter_map(|input| match input {
            BrainInput::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

async fn until_spoken(io: &Harness, words: &str) -> String {
    timeout(Duration::from_secs(2), async {
        loop {
            if let Some(text) = spoken(io).into_iter().rev().find(|t| t.contains(words)) {
                break text;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("speech never reached the model")
}

const OVERHEARD: &str = "[Said near the Mac without your name; it may be";

/// Local patch: speech during a task is a new message in the same
/// conversation. The step in flight keeps running, the model's stream is not
/// cancelled or replaced, and the model decides what the words mean.
#[tokio::test]
async fn speech_during_a_task_reaches_the_running_model_without_cancelling_it() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder
        .recognition
        .push(Ok(Final("Dive, open my notes".into())));
    until_inputs(io, 2).await;
    assert_eq!(spoken(io), ["open my notes"]);
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until_logged(io, "holding").await;

    recorder
        .recognition
        .push(Ok(Final("No, make it a new note.".into())));
    let heard = until_spoken(io, "No, make it a new note.").await;
    assert!(heard.starts_with(OVERHEARD), "{heard}");
    recorder
        .recognition
        .push(Ok(Final("Dive, call it groceries".into())));
    assert_eq!(until_spoken(io, "groceries").await, "call it groceries");

    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert!(!ctx.cancellation_token.is_cancelled());
    assert!(io.tokens.lock().unwrap().iter().all(|t| !t.is_cancelled()));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

/// Local patch: during a task, speech must be about the task to reach the
/// model. Room dialogue that reads like a request ("I'm going to go to the
/// next one.") is kept out, and the step in flight is not touched; a
/// correction of the task still gets through.
#[tokio::test]
async fn room_dialogue_during_a_task_stays_out_but_a_correction_gets_through() {
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder
        .recognition
        .push(Ok(fountaindive::models::SpeechEvent::Final("Dive, draw a red box".into())));
    until_inputs(io, 2).await;
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until_logged(io, "holding").await;

    recorder.recognition.push(Ok(fountaindive::models::SpeechEvent::Final(
        "I'm going to go to the next one. #mid #offtask".into(),
    )));
    recorder.recognition.push(Ok(fountaindive::models::SpeechEvent::Final(
        "No, make it blue. #pass #ontask".into(),
    )));
    until_spoken(io, "make it blue").await;
    assert!(
        !spoken(io).iter().any(|text| text.contains("next one")),
        "{:?}",
        spoken(io)
    );
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert!(!ctx.cancellation_token.is_cancelled());
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

/// Local patch: while a task is paused, room dialogue that reads like a
/// request does not resume it; words about the task do.
#[tokio::test]
async fn room_dialogue_does_not_resume_a_paused_task_but_words_about_it_do() {
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder
        .recognition
        .push(Ok(fountaindive::models::SpeechEvent::Final("Dive, draw a red box".into())));
    until_inputs(io, 2).await;
    let (_, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until_logged(io, "holding").await;
    recorder
        .recognition
        .push(Ok(fountaindive::models::SpeechEvent::Final("Wait.".into())));
    until_state(&control, SessionState::Paused).await;

    recorder.recognition.push(Ok(fountaindive::models::SpeechEvent::Final(
        "I'm going to go to the next one. #mid #offtask".into(),
    )));
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert!(
        !spoken(io).iter().any(|text| text.contains("next one")),
        "{:?}",
        spoken(io)
    );

    recorder.recognition.push(Ok(fountaindive::models::SpeechEvent::Final(
        "Okay, carry on with the box. #mid #ontask".into(),
    )));
    until_spoken(io, "carry on with the box").await;
    control.stop().await.unwrap();
}

/// Local patch: room speech heard while a typed task's first model request
/// is still out, and judged not for Dive, never ends, cancels or replaces
/// that request: the model's reply still arrives and the task ends on it.
/// Checked with and without a prewarmed model connection (memory on), and
/// with the speech starting before or after the typed command.
#[tokio::test]
async fn ignored_speech_before_the_first_model_reply_keeps_the_typed_task() {
    for memory in [false, true] {
        for early in [false, true] {
            typed_task_with_room_speech(memory, early).await;
        }
    }
}

async fn typed_task_with_room_speech(memory: bool, early: bool) {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let mut config = ControlConfig {
        wake_enabled: true,
        wake_words: vec!["Dive".into()],
        ..config()
    };
    config.memory.enabled = memory;
    let control = start_control(
        config,
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let mut events = control.events().await.unwrap();
    if early {
        recorder.recognition.push(Ok(SpeechStarted));
        recorder.recognition.push(Ok(Partial("which fortunate".into())));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    control
        .command("search the web for CS courses and write a note".into())
        .await
        .unwrap();
    if early {
        recorder
            .recognition
            .push(Ok(Final(" which fortunate is #drop #offtask\n".into())));
        recorder.recognition.push(Ok(SpeechEnded));
    }
    until_inputs(io, 2).await;
    let (ctx, brain) = io.brains.lock().unwrap().last().unwrap().clone();
    // The model has not answered yet; a video in the room speaks.
    if !early {
        recorder.recognition.push(Ok(SpeechStarted));
        recorder
            .recognition
            .push(Ok(Final(" which fortunate is #drop #offtask\n".into())));
        recorder.recognition.push(Ok(SpeechEnded));
    }
    // The scripted request check answers after about 300 ms.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        !spoken(io).iter().any(|text| text.contains("fortunate")),
        "{:?}",
        spoken(io)
    );
    assert!(!ctx.cancellation_token.is_cancelled(), "the model request was cancelled");
    assert_eq!(io.brains.lock().unwrap().len(), 1, "the model request was replaced");
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    // The first reply arrives and ends the task as usual.
    brain
        .unbounded_send(BrainEvent::TextDelta("Here are the courses.".into()))
        .unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    let reply = timeout(Duration::from_secs(2), async {
        let mut text = String::new();
        loop {
            match events.recv().await.unwrap() {
                SessionEvent::Text(delta) => text.push_str(&delta),
                SessionEvent::State(SessionState::Listening) if !text.is_empty() => break text,
                _ => {}
            }
        }
    })
    .await
    .expect("the task never replied");
    assert!(reply.contains("Here are the courses."), "{reply}");
    control.stop().await.unwrap();
}

/// Local patch: words are never lost for arriving at the wrong moment: when
/// they began during the previous task, when another command took over while
/// they were said, or when the model finished just after they were passed on.
#[tokio::test]
async fn an_utterance_that_overlaps_the_end_of_a_task_is_not_lost() {
    use fountaindive::models::SpeechEvent::*;
    // Began while the previous task was finishing, ended after it.
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder
        .recognition
        .push(Ok(Final("Dive, open WhatsApp".into())));
    until_inputs(io, 2).await;
    recorder.recognition.push(Ok(SpeechStarted));
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    recorder
        .recognition
        .push(Ok(Final("Open Brave Browser.".into())));
    let heard = until_spoken(io, "Open Brave Browser.").await;
    assert!(heard.starts_with(OVERHEARD), "{heard}");
    // The follow-up continues the same conversation with the model.
    let brains = io.brains.lock().unwrap();
    assert_eq!(brains.len(), 2);
    assert_eq!(brains[0].0.session_id, brains[1].0.session_id);
    drop(brains);
    control.stop().await.unwrap();

    // Began during one task; another command took over before it ended.
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder.recognition.push(Ok(SpeechStarted));
    recorder
        .recognition
        .push(Ok(Partial("Open Brave".into())));
    timeout(Duration::from_secs(2), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control.command("tidy the desktop".into()).await.unwrap();
    until_inputs(io, 2).await;
    recorder
        .recognition
        .push(Ok(Final("Open Brave Browser.".into())));
    until_spoken(io, "Open Brave Browser.").await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);

    // Passed on just before the model finished: the model owes it an answer,
    // so the task does not end on that Finished.
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

/// Local patch: the stop words take effect at once, on a partial transcript,
/// and cancel the step in flight. Longer speech that merely starts with one
/// is passed to the model like any other speech.
#[tokio::test]
async fn stop_words_interrupt_a_running_task_immediately() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder
        .recognition
        .push(Ok(Final("Dive, write the report".into())));
    until_inputs(io, 2).await;
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("slow".into())),
        })
        .unwrap();
    until_logged(io, "holding").await;
    recorder
        .recognition
        .push(Ok(Final("Stop the music please".into())));
    until_spoken(io, "Stop the music please").await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    assert!(!ctx.cancellation_token.is_cancelled());

    // Local patch: "wait" suspends the task (resumed by the user); "stop"
    // would end it. Either way the step in flight is cancelled at once.
    recorder.recognition.push(Ok(Partial("Wait!".into())));
    until_state(&control, SessionState::Paused).await;
    assert!(ctx.cancellation_token.is_cancelled());
    assert!(io.tokens.lock().unwrap().iter().all(|t| t.is_cancelled()));
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

/// Local patch: speech without the wake word, heard while nothing is going
/// on, is passed to the model labelled as possibly not addressed. The harness
/// itself never acts on it, not even through a local shortcut; the same words
/// said with the wake word do run the shortcut.
#[tokio::test]
async fn overheard_speech_is_labelled_for_the_model_and_never_run_by_the_harness() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder.recognition.push(Ok(Final("(soft music)".into())));
    recorder.recognition.push(Ok(Final("[BLANK_AUDIO]".into())));
    recorder.recognition.push(Ok(Final("scroll down".into())));
    until_inputs(io, 2).await;
    assert_eq!(spoken(io).len(), 1, "non-speech tags never reach the model");
    let heard = spoken(io).remove(0);
    assert!(heard.starts_with(OVERHEARD) && heard.ends_with("scroll down"), "{heard}");
    assert!(io.applied.lock().unwrap().is_empty());
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    assert!(io.applied.lock().unwrap().is_empty());

    recorder
        .recognition
        .push(Ok(Final("Dive, scroll down".into())));
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        io.applied.lock().unwrap().as_slice(),
        [(_, Primitive::Scroll { .. })]
    ));
    assert_eq!(spoken(io).len(), 1);
    control.stop().await.unwrap();
}

/// Local patch: a turn started by speech that may not have been for Dive
/// ("so", a stray word from room noise) must never swallow a real command
/// said while it is in flight. If the filler turn ends without answering the
/// command, the command gets a fresh step of its own with its full text.
#[tokio::test]
async fn a_command_said_during_a_filler_turn_runs_after_the_filler_turn_ends_empty() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder.recognition.push(Ok(Final(" so".into())));
    until_inputs(io, 2).await;
    let (filler, events) = io.brains.lock().unwrap()[0].clone();
    recorder
        .recognition
        .push(Ok(Final("open my notes and start a shopping list".into())));
    until_spoken(io, "shopping list").await;
    // The filler turn ends with an empty reply and nothing done.
    events.unbounded_send(BrainEvent::Finished).unwrap();
    timeout(Duration::from_secs(2), async {
        while io.brains.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the command got no step of its own");
    assert!(filler.cancellation_token.is_cancelled());
    until_inputs(io, 5).await;
    let command = spoken(io).pop().unwrap();
    assert!(command.ends_with("open my notes and start a shopping list"), "{command}");
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    // The model acts on it in the new step.
    let (_, events) = io.brains.lock().unwrap()[1].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("milk".into())),
        })
        .unwrap();
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(io.applied.lock().unwrap().as_slice(), [(_, Primitive::Text(t))] if t == "milk"));
    // Answered words are not asked about again: this turn ends normally.
    events.unbounded_send(BrainEvent::Finished).unwrap();
    until_state(&control, SessionState::Running).await;
    control.stop().await.unwrap();
}

/// Local patch: a clear request (here with the wake word) replaces a turn
/// started by unsure speech at once, instead of waiting behind it.
#[tokio::test]
async fn a_clear_request_replaces_a_filler_turn_at_once() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder.recognition.push(Ok(Final("Thank you.".into())));
    until_inputs(io, 2).await;
    let (filler, _events) = io.brains.lock().unwrap()[0].clone();
    recorder
        .recognition
        .push(Ok(Final("Dive, open the calendar".into())));
    until_spoken(io, "open the calendar").await;
    assert!(filler.cancellation_token.is_cancelled());
    let brains = io.brains.lock().unwrap();
    assert_eq!(brains.len(), 2);
    assert_eq!(brains[0].0.session_id, brains[1].0.session_id);
    drop(brains);
    assert_eq!(spoken(io).last().unwrap(), "open the calendar");
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

const RESUME_NOTE: &str = "[resumed, not from the user]";

/// Local patch: start a model task and let it act once, so the user's own
/// input counts as a takeover. Returns the task's brain stream.
async fn running_task(io: &Arc<Harness>, control: &ControlHandle) -> Ctx {
    control.command("write the report".into()).await.unwrap();
    until_inputs(io, 2).await;
    brain_submit(io, control, Update::Ready(Action::Clear)).await;
    io.brains.lock().unwrap()[0].0.clone()
}

fn take_over(io: &Harness) {
    io.physical(InputKind::Button {
        button: MouseButton::Left,
        pressed: true,
        on_overlay: false,
    });
}

async fn until_brains(io: &Harness, count: usize) {
    timeout(Duration::from_secs(3), async {
        while io.brains.lock().unwrap().len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("no new model turn");
}

/// Local patch: a pause suspends the task. Return continues the same task in
/// the same conversation, told why it stopped, instead of forgetting it.
#[tokio::test]
async fn return_after_a_takeover_continues_the_same_task_with_a_pause_note() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let first = running_task(&io, &control).await;
    take_over(&io);
    until_state(&control, SessionState::Paused).await;
    assert!(first.cancellation_token.is_cancelled());
    io.physical(key("Return"));
    until_brains(&io, 2).await;
    let note = until_spoken(&io, RESUME_NOTE).await;
    assert!(note.contains("took over the mouse or keyboard"), "{note}");
    assert!(note.contains("never start over"), "{note}");
    let brains = io.brains.lock().unwrap();
    assert_eq!(brains[1].0.session_id, first.session_id);
    drop(brains);
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    // The note says the user may have moved on, and to look first.
    assert!(note.contains("Look at the screen first"), "{note}");
    assert!(note.contains("moved on") && note.contains("reply with nothing"), "{note}");
    // The first request is still the first thing the conversation holds.
    assert_eq!(spoken(&io)[0], "write the report");
    // After a takeover the completion check does not push the model to redo
    // work the user may have finished or abandoned.
    brain_submit(&io, &control, Update::Ready(Action::Clear)).await;
    io.brains.lock().unwrap()[1]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Ready).await;
    assert!(!spoken(&io).iter().any(|t| t.starts_with("[task check")));
    control.stop().await.unwrap();
}

/// Local patch: a brief takeover needs no manual resume. While the user keeps
/// using the mouse the task stays paused; once they stop, it resumes.
#[tokio::test]
async fn a_takeover_pause_resumes_by_itself_once_the_user_is_idle() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    running_task(&io, &control).await;
    take_over(&io);
    until_state(&control, SessionState::Paused).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    io.physical(InputKind::Motion { dx: 30., dy: 0. });
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    timeout(Duration::from_secs(4), async {
        while io.brains.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("did not resume after the user went idle");
    assert!(until_spoken(&io, RESUME_NOTE).await.contains("took over"));
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    control.stop().await.unwrap();
}

/// Local patch: Esc is a deliberate pause: it never resumes by itself, but
/// Return continues the task.
#[tokio::test]
async fn an_escape_pause_waits_for_return_and_then_continues_the_task() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    running_task(&io, &control).await;
    io.physical(key("Escape"));
    until_state(&control, SessionState::Paused).await;
    tokio::time::sleep(Duration::from_millis(4_800)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    io.physical(key("Return"));
    until_brains(&io, 2).await;
    assert!(until_spoken(&io, RESUME_NOTE).await.contains("pressed Escape"));
    control.stop().await.unwrap();
}

/// Local patch: a new instruction while paused reaches the model together
/// with the paused task, which it may continue, change or replace.
#[tokio::test]
async fn a_new_command_while_paused_reaches_the_model_with_the_paused_task() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let first = running_task(&io, &control).await;
    take_over(&io);
    until_state(&control, SessionState::Paused).await;
    control.command("make the title blue".into()).await.unwrap();
    until_brains(&io, 2).await;
    let words = until_spoken(&io, "make the title blue").await;
    assert!(words.starts_with("[said while the task was paused"), "{words}");
    assert!(words.contains("took over the mouse or keyboard"), "{words}");
    assert_eq!(io.brains.lock().unwrap()[1].0.session_id, first.session_id);
    assert!(!spoken(&io).iter().any(|t| t.starts_with(RESUME_NOTE)));
    control.stop().await.unwrap();
}

/// Local patch: stopping ends the task for good; resuming afterwards does
/// not bring it back.
#[tokio::test]
async fn stop_ends_a_paused_task_and_resume_does_not_revive_it() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    running_task(&io, &control).await;
    take_over(&io);
    until_state(&control, SessionState::Paused).await;
    io.hud.push(OverlayEvent::StopClicked);
    timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state == SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control.resume().await.unwrap();
    tokio::time::sleep(Duration::from_millis(4_800)).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert!(!spoken(&io).iter().any(|t| t.starts_with(RESUME_NOTE)));
    control.stop().await.unwrap();
}

/// Local patch: after a takeover, if the user is now working in another
/// window, the task stays paused and quiet instead of resuming over them,
/// and it expires if they never come back to it.
#[tokio::test(start_paused = true)]
async fn a_takeover_into_another_window_does_not_resume_and_the_task_expires() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    running_task(&io, &control).await;
    take_over(&io);
    until_state(&control, SessionState::Paused).await;
    // The user switched to another window and works there.
    io.window.store(9, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    // Long after, a resume no longer revives the expired task.
    tokio::time::sleep(Duration::from_secs(130)).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    io.physical(key("Return"));
    until_state(&control, SessionState::Ready).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert!(!spoken(&io).iter().any(|t| t.starts_with(RESUME_NOTE)));
    control.stop().await.unwrap();
}

/// Local patch: a listener with the wake word "Dive" configured.
async fn wake_listener() -> (Arc<Recorder>, ControlHandle) {
    wake_listener_with(ControlConfig {
        wake_enabled: true,
        wake_words: vec!["Dive".into()],
        ..config()
    })
    .await
}

async fn wake_listener_with(config: ControlConfig) -> (Arc<Recorder>, ControlHandle) {
    let recorder = Recorder::listening(false);
    let io = recorder.io.clone();
    let control = start_control(
        config,
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    (recorder, control)
}

fn said(io: &Harness) -> Vec<String> {
    io.brain_inputs
        .lock()
        .unwrap()
        .iter()
        .filter_map(|input| match input {
            BrainInput::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn press_return() -> Update {
    Update::Ready(Action::Key {
        chord: vec!["Return".into()],
    })
}

/// Local patch: while the Mac plays a video, its "Send it." is not the user;
/// "Dive, ..." still is.
#[tokio::test]
async fn speech_without_the_wake_word_starts_nothing_while_media_plays() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, _control) = wake_listener().await;
    let io = &recorder.io;
    io.media(true, Duration::ZERO);
    recorder.recognition.push(Ok(Final("Send it.".into())));
    recorder
        .recognition
        .push(Ok(Final("Dive, what is on screen".into())));
    until_inputs(io, 2).await;
    assert_eq!(said(io), ["what is on screen"]);
    assert!(io.applied.lock().unwrap().is_empty());
}

/// Local patch: FOUNTAINDIVE_MEDIA_GATE=off (a testing switch for spoken
/// tests played through the Mac's own speakers) lets speech without the wake
/// word through while media plays. The turn still counts as overheard, so
/// its sends ask first.
#[tokio::test]
async fn with_the_media_gate_off_speech_without_the_wake_word_counts_while_media_plays() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener_with(ControlConfig {
        wake_enabled: true,
        wake_words: vec!["Dive".into()],
        media_gate: false,
        ..config()
    })
    .await;
    let io = &recorder.io;
    *io.front_app.lock().unwrap() = Some("Claude".into());
    io.media(true, Duration::ZERO);
    recorder.recognition.push(Ok(Final("Send it.".into())));
    until_inputs(io, 2).await;
    let said = said(io);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("[Said near the Mac without your name") && said[0].ends_with("Send it."));
    // Return in an AI assistant asks on an overheard turn, as with the gate on.
    queue_brain_update(io, &control, press_return()).await;
    until_state(&control, SessionState::Reviewing).await;
    assert!(io.applied.lock().unwrap().is_empty());
}

/// Local patch: two seconds after other apps fall silent, speech without the
/// wake word is considered again.
#[tokio::test]
async fn speech_without_the_wake_word_counts_again_after_media_stops() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    io.media(false, Duration::from_millis(500));
    recorder.recognition.push(Ok(Final("Send it.".into())));
    recorder.recognition.push(Ok(Final("Dive, hello".into())));
    until_inputs(io, 2).await;
    assert_eq!(said(io), ["hello"]);
    io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    io.media(false, Duration::from_millis(2500));
    recorder.recognition.push(Ok(Final("Send it.".into())));
    until_inputs(io, 4).await;
    let said = said(io);
    assert_eq!(said.len(), 2);
    assert!(said[1].starts_with("[Said near the Mac without your name") && said[1].ends_with("Send it."));
}

/// Local patch: a turn started by words heard without the wake word may not
/// press Return in an AI assistant without asking; the user's own turns may.
#[tokio::test]
async fn return_in_an_ai_assistant_asks_only_on_overheard_turns() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    *io.front_app.lock().unwrap() = Some("Claude".into());
    recorder.recognition.push(Ok(Final("Send it.".into())));
    until_inputs(io, 2).await;
    queue_brain_update(io, &control, press_return()).await;
    let status = until_state(&control, SessionState::Reviewing).await;
    assert!(io.applied.lock().unwrap().is_empty());
    control.cancel_review(status.review_id.unwrap()).await.ok();
    let _ = control.stop().await;

    // Wake word: hands-free prompting of AI apps still works.
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    *io.front_app.lock().unwrap() = Some("Claude".into());
    recorder.recognition.push(Ok(Final("Dive, send it".into())));
    until_inputs(io, 2).await;
    assert!(matches!(
        brain_submit(io, &control, press_return()).await,
        ResultMsg::Executed { .. }
    ));
    assert_eq!(io.applied.lock().unwrap().len(), 1);

    // Typed command: the same.
    let io = Arc::new(Harness::default());
    *io.front_app.lock().unwrap() = Some("Claude".into());
    let control = io.start().await;
    control.command("send it".into()).await.unwrap();
    until_inputs(&io, 2).await;
    assert!(matches!(
        brain_submit(&io, &control, press_return()).await,
        ResultMsg::Executed { .. }
    ));
}

/// Local patch: while media plays, overheard words do not reach a running
/// task, but "stop" still stops it.
#[tokio::test]
async fn stop_still_stops_a_task_while_media_plays() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    control.command("go".into()).await.unwrap();
    until_inputs(io, 2).await;
    io.media(true, Duration::ZERO);
    recorder.recognition.push(Ok(Final("Send it.".into())));
    recorder.recognition.push(Ok(Partial("stop".into())));
    until_state(&control, SessionState::Listening).await;
    assert!(!said(io).iter().any(|text| text.contains("Send it")));
}

fn thinking_shown(recorder: &Recorder) -> bool {
    recorder
        .cues
        .lock()
        .unwrap()
        .iter()
        .any(|cue| matches!(cue.kind, HudCueKind::Phase(fountaindive::overlay::HudPhase::Thinking)))
}

fn running_pill_shown(io: &Harness) -> bool {
    io.scenes
        .lock()
        .unwrap()
        .iter()
        .any(|scene| scene.pill == PillState::Running)
}

/// Local patch: speech without the wake word starts its model request at once,
/// in parallel with the pre-filter. When the filter drops it, the request is
/// cancelled before anything it returned is shown or done.
#[tokio::test]
async fn a_dropped_utterance_cancels_its_speculative_request_without_a_trace() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder.recognition.push(Ok(Final("So #drop".into())));
    // The request is out before the verdict (the scripted filter takes 300 ms).
    until_inputs(io, 2).await;
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("typed".into())),
        })
        .unwrap();
    timeout(Duration::from_secs(2), ctx.cancellation_token.cancelled())
        .await
        .expect("the speculative request was not cancelled");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(!thinking_shown(&recorder));
    assert!(!running_pill_shown(io));
    assert_eq!(control.status().await.unwrap().state, SessionState::Listening);
    control.stop().await.unwrap();
}

/// Local patch: when the filter passes the speech, the request already in
/// flight carries on (no second request), but nothing the model asked for
/// runs before the verdict.
#[tokio::test]
async fn a_passing_utterance_keeps_its_request_and_acts_only_after_the_verdict() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder
        .recognition
        .push(Ok(Final("Type hello in the chat #pass".into())));
    until_inputs(io, 2).await;
    let (ctx, events) = io.brains.lock().unwrap()[0].clone();
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("hello".into())),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(io.applied.lock().unwrap().is_empty(), "acted before the verdict");
    // Local patch: the request carries the label of a likely request, which
    // the model is told to act on.
    let heard = spoken(io).remove(0);
    assert!(heard.starts_with(LIKELY_LABEL), "{heard}");
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the passed request never acted");
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert!(!ctx.cancellation_token.is_cancelled());
    control.stop().await.unwrap();
}

/// Local patch: in a noisy room speech waits for the filter again instead
/// of paying for requests that get thrown away: after two drops the room
/// counts as in conversation and speculation stops; the wake word quiets the
/// room and turns it back on.
#[tokio::test]
async fn speculation_stops_while_people_nearby_talk_and_resumes_after_the_wake_word() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    for round in 1..=2 {
        recorder.recognition.push(Ok(Final(format!("The #drop {round}"))));
        until_brains(io, round).await;
        let ctx = io.brains.lock().unwrap()[round - 1].0.clone();
        timeout(Duration::from_secs(2), ctx.cancellation_token.cancelled())
            .await
            .unwrap();
        until_state(&control, SessionState::Listening).await;
    }
    recorder.recognition.push(Ok(Final("Bye #drop".into())));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(io.brains.lock().unwrap().len(), 2, "kept speculating in a noisy room");
    recorder
        .recognition
        .push(Ok(Final("Open the calendar #pass".into())));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(io.brains.lock().unwrap().len(), 2, "did not wait for the filter");
    until_brains(io, 3).await;
    io.brains.lock().unwrap()[2]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    recorder
        .recognition
        .push(Ok(Final("Dive, what time is it".into())));
    until_brains(io, 4).await;
    io.brains.lock().unwrap()[3]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until_state(&control, SessionState::Listening).await;
    recorder.recognition.push(Ok(Final("So #drop".into())));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(io.brains.lock().unwrap().len(), 5, "speculation did not resume");
    control.stop().await.unwrap();
}

/// Local patch: the model must see the label that matches the verdict. A
/// speculative request goes out labelled as likely; an unsure verdict
/// cancels it and sends the words again with the cautious label.
#[tokio::test]
async fn an_unsure_verdict_replaces_the_speculative_request_with_a_cautious_one() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    recorder
        .recognition
        .push(Ok(Final("Maybe the notes #unsure".into())));
    until_inputs(io, 2).await;
    let (first, events) = io.brains.lock().unwrap()[0].clone();
    assert!(spoken(io)[0].starts_with(LIKELY_LABEL));
    events
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Text("early".into())),
        })
        .unwrap();
    timeout(Duration::from_secs(2), first.cancellation_token.cancelled())
        .await
        .expect("the likely-labelled request was not replaced");
    until_brains(io, 2).await;
    let again = until_spoken(io, "Maybe the notes #unsure").await;
    assert!(again.starts_with(OVERHEARD), "{again}");
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

/// Local patch: the user's "Hey Dive, …" blended by the recognizer with other
/// voices: the misheard wake phrase is found mid-utterance and only the
/// sentence after it becomes the command, so the chatter is never acted on.
#[tokio::test]
async fn a_wake_phrase_inside_blended_speech_yields_only_the_users_sentence() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let _control = wake_control(&recorder).await;
    recorder.recognition.push(Ok(Final(
        " So anyway I was telling him about the group he sent rather than the telling. Hey Tai, \
         what time is it in Tokyo right now? I think the meeting moved to Thursday. Did you see \
         the email?"
            .into(),
    )));
    until_inputs(io, 2).await;
    assert_eq!(spoken(io), ["what time is it in Tokyo right now?"]);
}

async fn push_partials(recorder: &Recorder, partials: &[&str]) {
    use fountaindive::models::SpeechEvent::*;
    for text in partials {
        recorder.recognition.push(Ok(Partial((*text).into())));
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn queue_brain_text(io: &Harness, brain: usize, status: &ControlStatus, text: &str) {
    io.brains.lock().unwrap()[brain]
        .1
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(status),
            update: Update::Ready(Action::Text(text.into())),
        })
        .unwrap();
}

async fn until_applied(io: &Harness) {
    timeout(Duration::from_secs(2), async {
        while io.applied.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("nothing was applied");
}

/// Local patch: the model starts on the words so far while the user is still
/// speaking. Each settled partial replaces the previous held request; the
/// final transcript releases the matching one, with no new request, and only
/// then does its action run.
#[tokio::test]
async fn partial_transcripts_start_a_held_request_that_the_matching_final_releases() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    push_partials(&recorder, &["Dive open", "Dive open the notes", "Dive open the notes"]).await;
    until_brains(io, 1).await;
    push_partials(&recorder, &["Dive open the notes app", "Dive open the notes app"]).await;
    until_brains(io, 2).await;
    let first = io.brains.lock().unwrap()[0].0.clone();
    assert!(first.cancellation_token.is_cancelled());
    until_inputs(io, 4).await;
    queue_brain_text(io, 1, &control.status().await.unwrap(), "notes");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(io.applied.lock().unwrap().is_empty(), "acted on a partial");
    assert!(!thinking_shown(&recorder));
    recorder
        .recognition
        .push(Ok(Final("Dive, open the Notes app.".into())));
    until_applied(io).await;
    assert_eq!(io.brains.lock().unwrap().len(), 2, "a new request was sent at the final");
    assert!(!io.brains.lock().unwrap()[1].0.cancellation_token.is_cancelled());
    assert_eq!(spoken(io), ["open the notes", "open the notes app"]);
    control.stop().await.unwrap();
}

/// Local patch: a final with other words than the held request cancels it
/// and goes out as usual; at most three held requests per utterance.
#[tokio::test]
async fn a_changed_final_replaces_the_held_request_and_requests_are_capped() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    push_partials(
        &recorder,
        &[
            "Dive open the notes",
            "Dive open the notes",
            "Dive open the notes no",
            "Dive open the notes no",
            "Dive open the notes no wait",
            "Dive open the notes no wait",
            "Dive open the notes no wait open",
            "Dive open the notes no wait open",
        ],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(io.brains.lock().unwrap().len(), 3, "more than three held requests");
    queue_brain_text(io, 2, &control.status().await.unwrap(), "held");
    recorder.recognition.push(Ok(Final(
        "Dive, open the notes no wait, open the calendar.".into(),
    )));
    until_brains(io, 4).await;
    assert!(io.brains.lock().unwrap()[2].0.cancellation_token.is_cancelled());
    assert_eq!(spoken(io).last().unwrap(), "open the notes no wait, open the calendar.");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

/// Local patch: without the wake word the held request also needs the
/// filter's verdict: a pass with a matching final releases it once both are
/// in; a drop cancels it, and the final with the same words is dropped too,
/// with nothing shown or done.
#[tokio::test]
async fn partial_speculation_without_the_wake_word_waits_for_the_filter() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    push_partials(&recorder, &["Open the notes #pass", "Open the notes #pass"]).await;
    until_inputs(io, 2).await;
    queue_brain_text(io, 0, &control.status().await.unwrap(), "notes");
    recorder
        .recognition
        .push(Ok(Final("Open the notes #pass.".into())));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(io.applied.lock().unwrap().is_empty(), "acted before the verdict");
    until_applied(io).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    control.stop().await.unwrap();

    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    push_partials(&recorder, &["So the meeting #drop", "So the meeting #drop"]).await;
    until_inputs(io, 2).await;
    queue_brain_text(io, 0, &control.status().await.unwrap(), "chatter");
    let (ctx, _) = io.brains.lock().unwrap()[0].clone();
    timeout(Duration::from_secs(2), ctx.cancellation_token.cancelled())
        .await
        .expect("the dropped request was not cancelled");
    recorder
        .recognition
        .push(Ok(Final("So the meeting #drop.".into())));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(io.brains.lock().unwrap().len(), 1);
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(!thinking_shown(&recorder));
    assert!(!running_pill_shown(io));
    assert_eq!(control.status().await.unwrap().state, SessionState::Listening);
    control.stop().await.unwrap();
}

/// Local patch: a wake phrase misheard past recognition ("Hey, Dot.") is not
/// dropped as media: the words after it reach the request filter and then
/// the model, still untrusted, so a send in that turn asks first.
#[tokio::test]
async fn a_possible_wake_phrase_reaches_the_filter_while_media_plays_but_stays_untrusted() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    *io.front_app.lock().unwrap() = Some("Claude".into());
    io.media(true, Duration::ZERO);
    recorder
        .recognition
        .push(Ok(Final("Hey, Dot. What's two plus two?".into())));
    until_inputs(io, 2).await;
    let heard = said(io);
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(
        heard[0].starts_with("[Said near the Mac without your name") && heard[0].ends_with("] What's two plus two?"),
        "{heard:?}"
    );
    queue_brain_update(io, &control, press_return()).await;
    until_state(&control, SessionState::Reviewing).await;
    assert!(io.applied.lock().unwrap().is_empty());
}

/// Local patch: when the filter passes the words after a possible wake
/// phrase, they reach the model labelled as the user's likely request.
#[tokio::test]
async fn a_possible_wake_phrase_passed_by_the_filter_reaches_the_model() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, _control) = wake_listener().await;
    let io = &recorder.io;
    io.media(true, Duration::ZERO);
    recorder
        .recognition
        .push(Ok(Final("Hey dog, what's ten times ten #pass?".into())));
    until_inputs(io, 2).await;
    let heard = said(io);
    // Local patch: during media the label stays cautious whatever the filter
    // scored, and shell commands in that turn ask first.
    assert!(
        heard[0].starts_with(OVERHEARD) && heard[0].ends_with("] What's ten times ten #pass?"),
        "{heard:?}"
    );
    queue_brain_update(io, &_control, semantic("run_shell", "true")).await;
    until_state(&_control, SessionState::Reviewing).await;
    assert!(io.applied.lock().unwrap().is_empty());
}

/// Local patch: greetings to people keep the media rule, and muting closes
/// the recognizer, so a possible wake phrase cannot unmute Dive.
#[tokio::test]
async fn greetings_to_people_stay_ignored_while_media_plays_and_mute_holds() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    io.media(true, Duration::ZERO);
    for heard in [
        "Hey guys, look at this",
        "Hey mom, dinner's ready",
        "Hey there, how are you",
        "Hey Siri, set a timer",
        "Hey David, come here",
    ] {
        recorder.recognition.push(Ok(Final(heard.into())));
    }
    recorder
        .recognition
        .push(Ok(Final("Dive, what is on screen".into())));
    until_inputs(io, 2).await;
    assert_eq!(said(io), ["what is on screen"]);
    // Muted, the recognizer is closed, so no speech (a possible wake phrase
    // included) can unmute Dive; only the wake word path is ever trusted.
    control.set_muted(true).await.unwrap();
    let token = recorder.microphone.lock().unwrap().clone().unwrap();
    timeout(Duration::from_secs(2), token.cancelled()).await.unwrap();
    control.stop().await.unwrap();
}

/// Local patch: the label of speech without the wake word that reads like a
/// request: evidence, not a verdict.
const LIKELY_LABEL: &str =
    "[Said near the Mac without your name; it reads like an instruction to a computer assistant]";
const CONVERSATION_LABEL: &str =
    "[Said near the Mac without your name, during what sounds like a conversation between people";

fn last_brain(io: &Harness) -> futures::channel::mpsc::UnboundedSender<BrainEvent> {
    io.brains.lock().unwrap().last().unwrap().1.clone()
}

/// Local patch: speech the filter dropped twice in a short while means
/// people nearby are talking to each other. The bar rises (an unsure score
/// is dropped) and what still reaches the model says so. The wake word quiets
/// the room again.
#[tokio::test]
async fn people_talking_nearby_raise_the_bar_until_the_user_addresses_dive() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, _control) = wake_listener().await;
    let io = &recorder.io;
    for line in ["so the plan for friday #drop", "and the tickets are booked #drop"] {
        recorder.recognition.push(Ok(Final(line.into())));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(io.brains.lock().unwrap().is_empty());
    // A borderline score that would reach the model in a quiet room.
    recorder
        .recognition
        .push(Ok(Final("Maybe the calendar #unsure".into())));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(io.brains.lock().unwrap().is_empty(), "the bar did not rise");
    recorder
        .recognition
        .push(Ok(Final("Shall we order the pizza now?".into())));
    let heard = until_spoken(io, "pizza").await;
    assert!(heard.starts_with(CONVERSATION_LABEL), "{heard}");
    last_brain(io).unbounded_send(BrainEvent::Finished).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    recorder
        .recognition
        .push(Ok(Final("Dive, what time is it".into())));
    until_spoken(io, "what time is it").await;
    last_brain(io).unbounded_send(BrainEvent::Finished).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    recorder
        .recognition
        .push(Ok(Final("Shall we order the curry now?".into())));
    let heard = until_spoken(io, "curry").await;
    assert!(heard.starts_with(OVERHEARD), "{heard}");
}

/// Local patch: the label says what the words show: a clean request, or one
/// that starts mid-sentence (endpointing cut into someone's talk).
#[tokio::test]
async fn the_label_states_the_evidence_in_the_words() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, _control) = wake_listener().await;
    let io = &recorder.io;
    recorder
        .recognition
        .push(Ok(Final("open the calendar #pass".into())));
    let heard = until_spoken(io, "open the calendar").await;
    assert!(
        heard.starts_with(
            "[Said near the Mac without your name; it may be someone else, a video or music; it starts mid-sentence]"
        ),
        "{heard}"
    );
}

/// Local patch: right after Dive did something the user asked for, the user
/// is talking to Dive: a follow-up without the wake word keeps its plain
/// label even if other speech was dropped meanwhile.
#[tokio::test]
async fn a_follow_up_after_a_task_for_the_user_is_not_treated_as_room_talk() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    recorder
        .recognition
        .push(Ok(Final("Dive, write shopping in this note".into())));
    until_inputs(io, 2).await;
    queue_brain_update(io, &control, Update::Ready(Action::Text("Shopping".into()))).await;
    for _ in 0..2 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        last_brain(io).unbounded_send(BrainEvent::Finished).unwrap();
    }
    until_state(&control, SessionState::Listening).await;
    for line in ["so the plan for friday #drop", "and the tickets are booked #drop"] {
        recorder.recognition.push(Ok(Final(line.into())));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    recorder
        .recognition
        .push(Ok(Final("Now make it bold #pass.".into())));
    let heard = until_spoken(io, "make it bold").await;
    assert!(heard.starts_with(LIKELY_LABEL), "{heard}");
}

fn sign_in_dialog() -> Vec<fountaindive::desktop::elements::Element> {
    use fountaindive::desktop::{
        Rect,
        elements::{Element, ElementActions},
    };
    let field = |number: u32, role: &str, label: &str, secure: bool| Element {
        number,
        handle: 100 + u64::from(number),
        role: role.into(),
        label: label.into(),
        frame: Rect { x: 100, y: 100 + 30 * number as i32, width: 80, height: 20 },
        secure,
        actions: ElementActions { press: role == "button", ..Default::default() },
        ..Default::default()
    };
    vec![
        field(1, "text field", "Email", false),
        field(2, "text field", "Password", true),
        field(3, "button", "Sign In", false),
    ]
}

/// An overheard turn (speech without the wake word) with the dialog in
/// front, or appearing only after the screenshot the model saw (`late`).
async fn overheard_turn_at_sign_in(late: bool) -> (Arc<Recorder>, ControlHandle) {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener_with(ControlConfig {
        wake_enabled: true,
        wake_words: vec!["Dive".into()],
        action_block_enabled: true,
        ..config()
    })
    .await;
    let io = &recorder.io;
    if !late {
        *io.elements.lock().unwrap() = sign_in_dialog();
    }
    recorder
        .recognition
        .push(Ok(Final("Sign in to the account".into())));
    until_inputs(io, 2).await;
    if late {
        *io.elements.lock().unwrap() = sign_in_dialog();
    }
    (recorder, control)
}

async fn until_refused_as_the_users(io: &Harness) {
    timeout(Duration::from_secs(3), async {
        while !io.brain_inputs.lock().unwrap().iter().any(|input| matches!(input,
            BrainInput::ToolResult { result: ResultMsg::Failed(reason), .. }
            | BrainInput::ToolResult {
                result: ResultMsg::Block(BlockOutcome::Aborted { completed_steps: 0, reason, .. }),
                ..
            } if reason.contains("the user's")))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("not refused: {:?}", io.brain_inputs.lock().unwrap()));
}

/// Local patch: a sign-in dialog (a password field in the window in front)
/// is the user's. On overheard speech nothing that could act on it runs:
/// element presses, keys, drags, action-block steps, shell commands and
/// AppleScript are all refused, even when the dialog appeared after the
/// screenshot the model saw.
#[tokio::test]
async fn every_desktop_input_is_refused_in_a_sign_in_dialog_on_overheard_speech() {
    let point = |x: f64| Target::Point(NormPoint { x, y: 0.5 });
    let updates = [
        Update::Ready(Action::Element {
            number: 3,
            action: ElementVerb::Press,
            text: None,
            element: None,
        }),
        Update::Ready(Action::Key { chord: vec!["Return".into()] }),
        Update::Ready(Action::Drag { from: point(0.2), to: point(0.6) }),
        Update::Block(
            ActionBlock::new(vec![ActionBlockStep::PressKey { chord: vec!["Tab".into()] }]).unwrap(),
        ),
        semantic("run_shell", "osascript -e 'tell application \"System Events\" to keystroke return'"),
        semantic("applescript", "tell application \"System Events\" to keystroke return"),
        // Local patch: freehand strokes press the button like a click.
        semantic("draw_strokes", "[[[0.2,0.5],[0.4,0.6],[0.6,0.5]]]"),
    ];
    for (n, update) in updates.into_iter().enumerate() {
        let (recorder, control) = overheard_turn_at_sign_in(n % 2 == 1).await;
        let io = &recorder.io;
        queue_brain_update(io, &control, update.clone()).await;
        until_refused_as_the_users(io).await;
        assert!(io.element_calls.lock().unwrap().is_empty(), "{update:?}");
        assert!(io.applied.lock().unwrap().is_empty(), "{update:?}");
        assert_ne!(control.status().await.unwrap().state, SessionState::Reviewing, "{update:?}");
        control.stop().await.unwrap();
    }
}

/// Local patch: a turn started by a possibly misheard wake phrase while other
/// apps play sound asks before every step that acts on the desktop: opening
/// an app, typing, clicking, each action-block step. Looking stays free.
#[tokio::test]
async fn every_desktop_step_asks_in_a_turn_started_by_a_possible_wake_during_media() {
    use fountaindive::models::SpeechEvent::*;
    let steps = [
        semantic("launch_app", "Calendar"),
        Update::Ready(Action::Text("hello".into())),
        query_click("Today"),
        Update::Block(
            ActionBlock::new(vec![ActionBlockStep::PressKey { chord: vec!["Tab".into()] }]).unwrap(),
        ),
        // Local patch: freehand strokes act on the desktop too.
        semantic("draw_strokes", "[[[0.2,0.5],[0.4,0.6],[0.6,0.5]]]"),
    ];
    for step in steps {
        let (recorder, control) = wake_listener_with(ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            action_block_enabled: true,
            ..config()
        })
        .await;
        let io = &recorder.io;
        io.media(true, Duration::ZERO);
        recorder
            .recognition
            .push(Ok(Final("Hey, Dot. Open the calendar please.".into())));
        until_inputs(io, 2).await;
        queue_brain_update(io, &control, step.clone()).await;
        until_state(&control, SessionState::Reviewing).await;
        assert!(io.applied.lock().unwrap().is_empty(), "{step:?}");
        control.stop().await.unwrap();
    }
}

/// Local patch: a request started on a partial transcript before other apps
/// began playing sound is not released by a final that is a possibly
/// misheard wake phrase during media: it is cancelled, and the words start a
/// cautious turn whose steps ask. During media, such partials start nothing.
#[tokio::test]
async fn a_possible_wake_during_media_never_rides_on_partial_speculation() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    push_partials(&recorder, &["Hey Dot open the calendar #pass", "Hey Dot open the calendar #pass"]).await;
    until_brains(io, 1).await;
    let held = io.brains.lock().unwrap()[0].0.clone();
    io.media(true, Duration::ZERO);
    recorder
        .recognition
        .push(Ok(Final("Hey Dot, open the calendar #pass.".into())));
    timeout(Duration::from_secs(2), held.cancellation_token.cancelled())
        .await
        .expect("the held request was released");
    until_brains(io, 2).await;
    let heard = until_spoken(io, "calendar #pass.").await;
    assert!(heard.starts_with(OVERHEARD), "{heard}");
    queue_brain_update(io, &control, semantic("launch_app", "Calendar")).await;
    until_state(&control, SessionState::Reviewing).await;
    control.stop().await.unwrap();

    // While media plays, the same partials start no request at all.
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    io.media(true, Duration::ZERO);
    push_partials(&recorder, &["Hey Dot open the calendar #pass", "Hey Dot open the calendar #pass"]).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(io.brains.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

/// Local patch: a possibly misheard wake phrase during media delivered into a
/// task the user started with the wake word: the steps already taken stand,
/// and every desktop step after that delivery asks.
#[tokio::test]
async fn a_possible_wake_during_media_makes_later_steps_of_a_users_task_ask() {
    use fountaindive::models::SpeechEvent::*;
    let (recorder, control) = wake_listener().await;
    let io = &recorder.io;
    recorder
        .recognition
        .push(Ok(Final("Dive, write the report".into())));
    until_inputs(io, 2).await;
    brain_submit(io, &control, Update::Ready(Action::Text("first".into()))).await;
    assert_eq!(io.applied.lock().unwrap().len(), 1, "the user's own step ran");
    io.media(true, Duration::ZERO);
    recorder
        .recognition
        .push(Ok(Final("Hey, Dot. Delete the second paragraph.".into())));
    let heard = until_spoken(io, "Delete the second paragraph.").await;
    assert!(heard.starts_with(OVERHEARD), "{heard}");
    queue_brain_update(io, &control, Update::Ready(Action::Text("second".into()))).await;
    until_state(&control, SessionState::Reviewing).await;
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    control.stop().await.unwrap();
}

/// Local patch: a shell command that would replace a file that already
/// holds data asks like a delete; writing a new file does not.
#[tokio::test]
async fn shell_commands_that_replace_existing_files_ask_first() {
    let dir = std::env::temp_dir().join(format!("fd-overwrite-suite-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let kept = dir.join("kept.txt");
    std::fs::write(&kept, "the user's notes").unwrap();
    let path = |name: &str| dir.join(name).display().to_string();
    for command in [
        format!("echo hi > '{}'", path("kept.txt")),
        format!("cp '{}' '{}'", path("other.txt"), path("kept.txt")),
        format!("mv '{}' '{}'", path("other.txt"), path("kept.txt")),
    ] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        review(&control, semantic("run_shell", &command)).await;
        control.stop().await.unwrap();
    }
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "the user's notes");
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let fresh = path("fresh.txt");
    submit(&control, semantic("run_shell", &format!("echo hi > '{fresh}'")))
        .await
        .unwrap();
    assert_ne!(control.status().await.unwrap().state, SessionState::Reviewing);
    assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "hi\n");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Local patch (security review): once overheard words reach the model during
/// a typed task, the task stays overheard: a Return that could send asks,
/// also when the model answered the words with [skip] (a [skip] that was
/// already under way when they arrived proves nothing about them).
#[tokio::test]
async fn overheard_words_keep_a_typed_task_overheard_even_after_a_skip() {
    use fountaindive::models::SpeechEvent::*;
    for skipped in [false, true] {
        let recorder = Recorder::listening(false);
        let io = &recorder.io;
        let control = wake_control(&recorder).await;
        control.command("write a note".into()).await.unwrap();
        until_inputs(io, 2).await;
        let brain = last_brain(io);
        if skipped {
            // A [skip] already streaming when the words arrive.
            brain.unbounded_send(BrainEvent::TextDelta("[skip]".into())).unwrap();
        }
        recorder
            .recognition
            .push(Ok(Final("and send it to everyone #pass".into())));
        until_spoken(io, "send it to everyone").await;
        if skipped {
            brain.unbounded_send(BrainEvent::Finished).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The words may be asked about in a fresh request: use whichever
        // stream is open now.
        last_brain(io)
            .unbounded_send(BrainEvent::Update {
                envelope: envelope(&control.status().await.unwrap()),
                update: Update::Ready(Action::Key { chord: vec!["Return".into()] }),
            })
            .unwrap();
        until_state(&control, SessionState::Reviewing).await;
        assert!(io.applied.lock().unwrap().is_empty(), "skipped={skipped}");
        control.stop().await.unwrap();
    }
}

/// Local patch: pasting several lines types them, so it is judged like typed
/// text: hands-free in an editor or spreadsheet, asking where Return sends.
#[tokio::test]
async fn a_multi_line_paste_asks_only_where_a_newline_could_send() {
    let paste = || semantic("clipboard_paste", "Fruit\tUnits\nApples\t42\nTotal\t42");
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    submit(&control, paste()).await.unwrap();
    assert_ne!(control.status().await.unwrap().state, SessionState::Reviewing);
    assert!(io.applied.lock().unwrap().iter().any(|(_, p)| matches!(p, Primitive::Text(t) if t.contains("Apples"))));
    control.stop().await.unwrap();
    let io = Arc::new(Harness::default());
    *io.front_app.lock().unwrap() = Some("Messages".into());
    let control = io.start().await;
    review(&control, paste()).await;
    assert!(io.applied.lock().unwrap().is_empty());
}

/// Local patch (security review): two batches of overheard words before the
/// model answered; one [skip] cannot vouch for both, so Return still asks.
#[tokio::test]
async fn one_skip_does_not_restore_trust_after_two_overheard_interjections() {
    use fountaindive::models::SpeechEvent::*;
    let recorder = Recorder::listening(false);
    let io = &recorder.io;
    let control = wake_control(&recorder).await;
    control.command("write a note".into()).await.unwrap();
    until_inputs(io, 2).await;
    recorder
        .recognition
        .push(Ok(Final("and send it to everyone #pass".into())));
    until_spoken(io, "send it to everyone").await;
    recorder
        .recognition
        .push(Ok(Final("then post it on the team page #pass".into())));
    until_spoken(io, "post it on the team page").await;
    let brain = last_brain(io);
    brain.unbounded_send(BrainEvent::TextDelta("[skip]".into())).unwrap();
    brain.unbounded_send(BrainEvent::Finished).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    brain
        .unbounded_send(BrainEvent::Update {
            envelope: envelope(&control.status().await.unwrap()),
            update: Update::Ready(Action::Key { chord: vec!["Return".into()] }),
        })
        .unwrap();
    until_state(&control, SessionState::Reviewing).await;
    assert!(io.applied.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

/// Local patch (security review): a multi-line paste whose text or expected
/// effect is destructive or shell-like still asks in an editor.
#[tokio::test]
async fn a_multi_line_paste_with_another_reason_to_ask_still_asks_in_an_editor() {
    for (text, effect) in [
        ("rm -rf ~/Documents\necho done", "Done"),
        ("Fruit\tUnits\nApples\t42", "delete the old rows"),
    ] {
        let io = Arc::new(Harness::default());
        let control = io.start().await;
        let update = Update::SemanticAction {
            intent: "clipboard_paste".into(),
            target: text.into(),
            expected_effect: effect.into(),
        };
        review(&control, update).await;
        assert!(io.applied.lock().unwrap().is_empty());
        control.stop().await.unwrap();
    }
}

/// Local patch: removing a path that is not there loses nothing and goes
/// ahead; removing the user's existing file still asks.
#[tokio::test]
async fn removing_only_absent_paths_needs_no_confirmation() {
    let dir = std::env::temp_dir().join(format!("fd-remove-suite-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let kept = dir.join("kept.txt");
    std::fs::write(&kept, "the user's notes").unwrap();
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    review(&control, semantic("run_shell", &format!("rm -f '{}'", kept.display()))).await;
    control.stop().await.unwrap();
    assert!(kept.exists());
    let io = Arc::new(Harness::default());
    let control = start_responsive(&io).await;
    let absent = dir.join("absent.fileloc");
    submit(&control, semantic("run_shell", &format!("rm -f '{}'; echo done", absent.display())))
        .await
        .unwrap();
    assert_ne!(control.status().await.unwrap().state, SessionState::Reviewing);
    assert!(kept.exists());
    let _ = std::fs::remove_dir_all(&dir);
}
