#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use fountaindive::{control::*, desktop::*, models::*, overlay::*};
use futures::future::BoxFuture;
use support::{Harness, Recorder, envelope, query_click as click};

async fn until(mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !done() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn accepted_editor_command_survives_annotations_and_retires_with_the_turn() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    control.begin_edit().await.unwrap();
    assert_eq!(hud.last().0.pill, PillState::Editing);
    hud.io
        .hud
        .push(OverlayEvent::SubmitCommand("check the inbox".into()));
    until(|| !hud.io.brains.lock().unwrap().is_empty()).await;
    let status = control.status().await.unwrap();
    let (scene, context) = hud.last();
    assert_eq!(scene.pill, PillState::Running);
    assert_eq!(context.command.as_deref(), Some("check the inbox"));
    assert_eq!(context.generation_id, status.generation_id);

    control
        .submit(
            envelope(&status),
            Update::Ready(Action::Circle {
                center: NormPoint { x: 0.1, y: 0.2 },
                radius_px: 10.,
            }),
        )
        .await
        .unwrap();
    let (scene, context) = hud.last();
    assert_eq!(scene.revision, status.scene_revision + 1);
    assert_eq!(scene.shapes.len(), 1);
    assert_eq!(context.command.as_deref(), Some("check the inbox"));
    hud.io.brains.lock().unwrap()[0]
        .1
        .unbounded_send(BrainEvent::Finished)
        .unwrap();
    until(|| hud.last().0.pill == PillState::Ready).await;
    assert!(hud.last().1.command.is_none());
}

#[tokio::test]
async fn partials_only_replace_listening_text_and_only_the_final_reaches_the_brain() {
    let hud = Recorder::listening(false);
    let control = hud.start().await;
    let listening = control.status().await.unwrap();
    for text in ["scroll down", "", "open in"] {
        hud.recognition.push(Ok(SpeechEvent::Partial(text.into())));
    }
    until(|| hud.partials().len() == 3).await;
    assert_eq!(hud.partials(), ["scroll down", "", "open in"]);
    assert_eq!(control.status().await.unwrap(), listening);
    // Local patch: the first words switch the pill to its "hearing you"
    // look, once; the partial text itself goes through cues.
    until(|| hud.shown.lock().unwrap().len() == 2).await;
    assert_eq!(hud.last().0.pill, PillState::Hearing);
    assert!(hud.io.brains.lock().unwrap().is_empty());
    assert!(hud.io.applied.lock().unwrap().is_empty());

    hud.recognition
        .push(Ok(SpeechEvent::Final("open inbox".into())));
    until(|| hud.io.brain_inputs.lock().unwrap().len() == 2).await;
    assert_eq!(hud.last().1.command.as_deref(), Some("open inbox"));
    assert_eq!(hud.last().0.pill, PillState::Running);
    hud.recognition
        .push(Ok(SpeechEvent::Partial("ignored".into())));
    hud.recognition
        .push(Err(ModelError::Unavailable("mic".into())));
    // The microphone is dropped only after both preceding events were handled.
    let mic = hud.microphone.lock().unwrap().clone().unwrap();
    tokio::time::timeout(Duration::from_secs(2), mic.cancelled())
        .await
        .unwrap();
    assert_eq!(hud.partials(), ["scroll down", "", "open in", ""]);
    let inputs = hud.io.brain_inputs.lock().unwrap();
    assert!(
        matches!(inputs.as_slice(), [BrainInput::Text(text), BrainInput::Observation {..}] if text == "open inbox")
    );
}

#[tokio::test]
async fn instant_browser_chord_is_acknowledged_once_and_the_command_retires() {
    let hud = Arc::new(Recorder::default());
    let desktop = Arc::new(FakeDesktop::new());
    desktop.set_active_window(Some(WindowInfo {
        editable: None,
        id: "1".into(),
        title: "Inbox".into(),
        app: Some("Firefox".into()),
        bounds: None,
    }));
    let control = hud.start_with(desktop.clone(), hud.io.clone()).await;
    control.command("next tab".into()).await.unwrap();
    assert_eq!(control.status().await.unwrap().state, SessionState::Ready);
    assert_eq!(
        desktop.recorded(),
        [Primitive::Key {
            chord: vec!["Ctrl".into(), "Tab".into()]
        }]
    );
    assert_eq!(desktop.observations().len(), 2);
    assert!(hud.io.brains.lock().unwrap().is_empty());
    assert!(hud.last().1.command.is_none());
    let cues = hud.cues.lock().unwrap();
    let badges: Vec<_> = cues
        .iter()
        .filter_map(|c| match &c.kind {
            HudCueKind::Shortcut(chord) => Some(chord.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(badges, ["Ctrl+Tab"]);
    assert!(cues.windows(2).all(|pair| pair[0].seq < pair[1].seq));
}

async fn submit(control: &ControlHandle, update: Update) -> Result<ResultMsg, ControlError> {
    control
        .submit(envelope(&control.status().await.unwrap()), update)
        .await
}

struct VerifyFailure;

impl Verify for VerifyFailure {
    fn assess(&self, _: Ctx, _: Check) -> BoxFuture<'static, Result<Verdict, ModelError>> {
        Box::pin(async { Err(ModelError::Transport("offline".into())) })
    }
}

#[tokio::test]
async fn click_on_a_downscaled_frame_ripples_once_even_when_verification_fails() {
    let hud = Arc::new(Recorder::default());
    let control = hud
        .start_with(hud.io.clone(), Arc::new(VerifyFailure))
        .await;
    let bounds = Rect {
        x: -20,
        y: 10,
        width: 30,
        height: 25,
    };
    *hud.io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Target {
        observation_id: 1,
        point: NormPoint { x: 0.01, y: 0.02 },
        bounds: Some(bounds),
    }]);
    let outcome = submit(&control, click("inbox")).await;
    assert!(matches!(
        outcome,
        Ok(ResultMsg::AppliedUnverified { ref reason, .. }) if reason.contains("offline")
    ));
    assert_eq!(hud.io.goals.lock().unwrap().len(), 1);
    assert_eq!(hud.io.applied.lock().unwrap().len(), 1);
    assert_eq!(
        hud.io.captures.load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    let cues = hud.cues.lock().unwrap();
    let ripples: Vec<_> = cues
        .iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Click { at } => Some(at),
            _ => None,
        })
        .collect();
    assert_eq!(ripples, [(-14, 20)]);
    assert!(cues.iter().any(|cue| matches!(cue.kind,
        HudCueKind::Target(target) if target.bounds == Some(bounds) && target.point == (-14, 20))));
    let phases: Vec<_> = cues
        .iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Phase(phase) => Some(phase),
            _ => None,
        })
        .collect();
    assert_eq!(
        phases,
        [HudPhase::Locating, HudPhase::Clicking, HudPhase::Checking]
    );
    assert!(matches!(
        cues.last().unwrap().kind,
        HudCueKind::ActionFinished
    ));
}

#[tokio::test]
async fn stale_desktop_rejects_the_primitive_without_an_impact_cue() {
    let hud = Arc::new(Recorder::default());
    let desktop = Arc::new(FakeDesktop::new());
    let control = hud.start_with(desktop.clone(), hud.io.clone()).await;
    let mut monitors = control
        .observe(CaptureRequest::default())
        .await
        .unwrap()
        .monitors;
    monitors[0].bounds.width -= 1;
    desktop.set_monitors(monitors).unwrap();
    assert!(matches!(
        submit(&control, click("inbox")).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    assert!(desktop.recorded().is_empty());
    let cues = hud.cues.lock().unwrap();
    assert!(
        cues.iter()
            .any(|c| matches!(c.kind, HudCueKind::Phase(HudPhase::Clicking)))
    );
    assert!(
        !cues
            .iter()
            .any(|c| matches!(c.kind, HudCueKind::Click { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn sample_edges_preserve_trajectory_timing_and_only_clicks_ripple() {
    let start = NormPoint { x: 0., y: 0. };
    let end = NormPoint { x: 1., y: 1. };
    for drag in [false, true] {
        let hud = Arc::new(Recorder {
            io: Arc::new(Harness {
                capabilities: ModelCapabilities {
                    continuous_motor: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        });
        let control = hud.start().await;
        let dest = if drag { end } else { start };
        let row = |point, left, ms| TimedPointerState {
            offset: Duration::from_millis(ms),
            state: PointerState {
                point,
                left,
                right: false,
                scroll: 0,
            },
        };
        *hud.io.motor_events.lock().unwrap() = Some(vec![MotorEvent::Samples {
            observation_id: 1,
            timed_pointer_states: vec![row(start, true, 0), row(dest, false, 75)],
        }]);
        let action = if drag {
            Update::Ready(Action::Drag {
                from: Target::Query("start".into()),
                to: Target::Query("end".into()),
            })
        } else {
            click("inbox")
        };
        let result = submit(&control, action).await.unwrap();
        assert!(
            matches!(result, ResultMsg::Verified(Evidence { observation_id: 2, elapsed, .. }) if elapsed == Duration::from_millis(75))
        );
        let button = MouseButton::Left;
        assert_eq!(
            *hud.io.applied.lock().unwrap(),
            [
                (1, Primitive::Move { point: start }),
                (1, Primitive::Press { button }),
                (1, Primitive::Move { point: dest }),
                (1, Primitive::Release { button }),
            ]
        );
        let cues = hud.cues.lock().unwrap();
        assert_eq!(
            cues.iter().any(|c| matches!(
                c.kind,
                HudCueKind::Drag {
                    from: (-20, 10),
                    to: (619, 489)
                }
            )),
            drag
        );
        assert_eq!(
            cues.iter()
                .filter(|c| matches!(c.kind, HudCueKind::Click { .. }))
                .count(),
            usize::from(!drag)
        );
        let phases: Vec<_> = cues
            .iter()
            .filter_map(|c| match c.kind {
                HudCueKind::Phase(phase) => Some(phase),
                _ => None,
            })
            .collect();
        let expected_act = if drag {
            HudPhase::Dragging
        } else {
            HudPhase::Clicking
        };
        assert!(phases.contains(&expected_act), "{phases:?}");
        assert_eq!(phases.last(), Some(&HudPhase::Checking), "{phases:?}");
    }
}

#[tokio::test]
async fn stop_preempts_action_feedback_and_rejects_stale_work() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    control.command("fill the form".into()).await.unwrap();
    let stale = envelope(&control.status().await.unwrap());
    let applying = control.clone();
    let pending =
        tokio::spawn(
            async move { submit(&applying, Update::Ready(Action::Text("slow".into()))).await },
        );
    until(|| hud.io.trace.lock().unwrap().contains(&"holding")).await;
    let before_stop = hud.cues.lock().unwrap().len();
    assert!(before_stop > 0);
    hud.io.trace.lock().unwrap().clear();
    control.stop().await.unwrap();
    {
        let log = hud.io.trace.lock().unwrap();
        assert_eq!(log.first(), Some(&"invalidate"));
        assert!(log.contains(&"release") && log.contains(&"flush"));
    }
    assert!(pending.await.unwrap().is_err());
    assert_eq!(hud.last().0.pill, PillState::Terminated);
    assert!(hud.last().1.command.is_none());
    assert!(matches!(
        control.submit(stale, click("inbox")).await.unwrap(),
        ResultMsg::Nack { .. }
    ));
    assert_eq!(hud.cues.lock().unwrap().len(), before_stop);
}

#[tokio::test]
async fn typing_and_printable_key_sequences_never_become_shortcut_badges() {
    let hud = Arc::new(Recorder::default());
    let control = hud.start().await;
    for action in [
        Action::Text("private text".into()),
        Action::Key {
            chord: vec!["a".into()],
        },
        Action::Key {
            chord: vec!["Shift".into(), "b".into()],
        },
        Action::Key {
            chord: vec!["Ctrl".into(), "c".into(), "d".into()],
        },
        Action::Key {
            chord: vec!["Ctrl".into(), "secret".into()],
        },
    ] {
        hud.io
            .pixel
            .fetch_add(37, std::sync::atomic::Ordering::Relaxed);
        let before = hud.cues.lock().unwrap().len();
        submit(&control, Update::Ready(action)).await.unwrap();
        let cues = hud.cues.lock().unwrap();
        assert!(matches!(
            &cues[before..],
            [
                HudCue {
                    kind: HudCueKind::Phase(HudPhase::Typing),
                    ..
                },
                HudCue {
                    kind: HudCueKind::ActionFinished,
                    ..
                },
            ]
        ));
    }
}

#[tokio::test]
async fn instant_speech_final_is_shown_once_and_clears_on_listening() {
    let hud = Recorder::listening(false);
    let _control = hud.start().await;
    hud.recognition
        .push(Ok(SpeechEvent::Partial("scroll".into())));
    hud.recognition
        .push(Ok(SpeechEvent::Final("scroll down".into())));
    until(|| {
        hud.io.applied.lock().unwrap().len() == 1
            && hud.shown.lock().unwrap().last().unwrap().0.pill == PillState::Listening
    })
    .await;
    assert!(hud.io.brains.lock().unwrap().is_empty());
    assert_eq!(hud.partials(), ["scroll", ""]);
    let shown = hud.shown.lock().unwrap();
    // Local patch: speech being captured has its own look first; the command
    // is then shown once while it runs and cleared when listening again.
    let running: Vec<_> = shown
        .iter()
        .enumerate()
        .filter(|(_, (scene, _))| scene.pill == PillState::Running)
        .collect();
    assert_eq!(running.len(), 1, "{shown:?}");
    let (at, (_, context)) = running[0];
    assert_eq!(context.command.as_deref(), Some("scroll down"));
    assert!(shown[..at].iter().any(|(scene, _)| scene.pill == PillState::Hearing));
    assert!(shown.last().unwrap().1.command.is_none());
}

#[tokio::test]
async fn duplex_onset_has_no_transcript_and_the_final_owns_the_next_generation() {
    let hud = Recorder::listening(true);
    let control = hud.start().await;
    hud.recognition
        .push(Ok(SpeechEvent::Audio(vec![2048; 4800])));
    until(|| !hud.io.brains.lock().unwrap().is_empty()).await;
    let (scene, onset) = hud.last();
    assert_eq!(scene.pill, PillState::Running);
    assert!(onset.command.is_none());
    hud.recognition
        .push(Ok(SpeechEvent::Final("check the inbox".into())));
    until(|| hud.io.brains.lock().unwrap().len() == 2).await;
    let (_, accepted) = hud.last();
    assert_eq!(accepted.command.as_deref(), Some("check the inbox"));
    assert!(accepted.generation_id > onset.generation_id);
    let cues = hud.cues.lock().unwrap().clone();
    assert_eq!(cues.last().unwrap().generation_id, accepted.generation_id);
    assert!(cues.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    control.stop().await.unwrap();
    assert!(hud.last().1.command.is_none());
}

#[tokio::test]
async fn stopping_clears_an_active_transcript_before_queued_partials_can_replace_it() {
    let hud = Recorder::listening(false);
    let control = hud.start().await;
    hud.recognition
        .push(Ok(SpeechEvent::Partial("inbox".into())));
    until(|| !hud.cues.lock().unwrap().is_empty()).await;
    for _ in 0..512 {
        hud.recognition
            .push(Ok(SpeechEvent::Partial("queued".into())));
    }
    control.stop().await.unwrap();
    assert_eq!(hud.last().0.pill, PillState::Terminated);
    assert_eq!(hud.partials(), ["inbox", ""]);
    assert!(hud.io.brains.lock().unwrap().is_empty());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn native_feedback_contention_does_not_starve_presentations() {
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, AtomicU64, Ordering},
    };
    const CHILD: &str = "FOUNTAINDIVE_XVFB_FEEDBACK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new("xvfb-run")
            .args(["-a", "-n", "152"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native_feedback_contention_does_not_starve_presentations",
            ])
            .env(CHILD, "1")
            .status();
        if matches!(&result,Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
            eprintln!("Skipping native feedback test because xvfb-run is unavailable.");
            return;
        }
        assert!(result.unwrap().success());
        return;
    }
    let overlay = NativeOverlay::new().unwrap();
    let frame = |pill| Scene {
        revision: 4,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 640,
            height: 480,
        },
        shapes: vec![],
        pill,
    };
    let context = |generation_id| HudContext {
        generation_id,
        ..Default::default()
    };
    overlay
        .present_hud(frame(PillState::Listening), context(1))
        .await
        .unwrap();
    let overlay = Arc::new(overlay);
    let start = Arc::new(Barrier::new(5));
    let done = Arc::new(AtomicBool::new(false));
    let count = Arc::new(AtomicU64::new(0));
    let mut producers = Vec::new();
    for _ in 0..4 {
        let (overlay, start, count, done) =
            (overlay.clone(), start.clone(), count.clone(), done.clone());
        producers.push(std::thread::spawn(move || {
            let send = || {
                let seq = count.fetch_add(1, Ordering::Relaxed);
                overlay.feedback(HudCue {
                    generation_id: 1,
                    seq,
                    at: tokio::time::Instant::now(),
                    kind: HudCueKind::Partial("live".into()),
                });
            };
            send();
            start.wait();
            while !done.load(Ordering::Acquire) {
                send();
            }
        }));
    }
    start.wait();
    let before = count.load(Ordering::Relaxed);
    let ack = tokio::time::timeout(
        Duration::from_secs(2),
        overlay.present_hud(frame(PillState::Terminated), context(2)),
    )
    .await;
    let during = count.load(Ordering::Relaxed);
    done.store(true, Ordering::Release);
    for producer in producers {
        producer.join().unwrap();
    }
    ack.expect("presentation starved by active feedback producers")
        .unwrap();
    assert!(
        during > before,
        "no feedback produced during the acknowledgement"
    );
    overlay.hide_for_capture().await.unwrap();
    overlay.restore_after_capture().await.unwrap();
}

#[tokio::test]
async fn trusted_preview_pins_ring_and_box_and_suppresses_model_marks() {
    let hud = FakeOverlay::new();
    let prompt = ReviewPrompt {
        review_id: 1,
        presentation_id: 9,
        details: fountaindive::overlay::ReviewDetails::from_summary("Save"),
        deadline: tokio::time::Instant::now() + Duration::from_secs(60),
    };
    let scene = Scene {
        revision: 1,
        bounds: Rect {
            x: -300,
            y: 30,
            width: 640,
            height: 400,
        },
        pill: PillState::Reviewing(prompt.clone()),
        shapes: vec![OverlayShape::Box {
            bounds: Rect {
                x: 100,
                y: 100,
                width: 100,
                height: 100,
            },
        }],
    };
    let preview = ConfirmPreview::target(HudTarget {
        point: (-200, 180),
        bounds: Some(Rect {
            x: -250,
            y: 130,
            width: 100,
            height: 100,
        }),
    });
    hud.present_hud(
        scene.clone(),
        HudContext {
            presentation: HudPresentation::Trusted(TrustedPresentation::DesktopReview {
                prompt,
                preview: Some(preview),
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let canvas = hud.render().unwrap().unwrap().canvas;
    for (x, y) in [(121, 150), (50, 150), (100, 100)] {
        let p = canvas.pixel(x, y).unwrap();
        assert_eq!(
            [p.red(), p.green(), p.blue(), p.alpha()],
            [167, 139, 250, 255]
        );
    }
    for (x, y) in [(100, 150), (400, 120)] {
        assert_eq!(canvas.pixel(x, y).unwrap().alpha(), 0);
    }
    hud.present(scene).await.unwrap();
    assert!(
        hud.render()
            .unwrap()
            .unwrap()
            .canvas
            .data()
            .iter()
            .all(|v| *v == 0)
    );
}

#[tokio::test]
async fn dry_run_draws_distinct_numbered_badges_and_a_label_without_confirm() {
    let hud = FakeOverlay::new();
    let scene = Scene {
        revision: 1,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 640,
            height: 400,
        },
        pill: PillState::Running,
        shapes: vec![],
    };
    let mut steps: Vec<_> = [100, 240, 380]
        .into_iter()
        .map(|x| {
            ConfirmPreview::target(HudTarget {
                point: (x, 200),
                bounds: None,
            })
        })
        .collect();
    for (step, ordinal) in steps.iter_mut().zip([1, 3, 4]) {
        step.step_index = std::num::NonZeroUsize::new(ordinal);
    }
    let mut drag = ConfirmPreview::drag((420, 300), (550, 300));
    drag.step_index = std::num::NonZeroUsize::new(6);
    drag.label = Some("Move".into());
    steps.push(drag);
    hud.present_dry_run(scene, HudContext::default(), steps)
        .await
        .unwrap();
    let HudPresentation::DryRun(actual) = hud.presentation() else {
        panic!()
    };
    assert_eq!(
        actual
            .iter()
            .map(|s| s.step_index.unwrap().get())
            .collect::<Vec<_>>(),
        [1, 3, 4, 6]
    );
    let frame = hud.render().unwrap().unwrap();
    let connector = (130..210)
        .filter(|&x| frame.canvas.pixel(x, 200).unwrap().red() > 80)
        .count();
    assert!((25..65).contains(&connector));
    assert!(frame.layout.confirm.is_none() && frame.layout.cancel.is_none());
    let canvas = frame.canvas;
    let mut digits = std::collections::HashSet::new();
    for x in [100, 240, 380] {
        assert_eq!(canvas.pixel(x + 21, 200).unwrap().red(), 167);
        let mut mask = vec![];
        for y in 145..175 {
            for col in x - 14..x + 14 {
                mask.push(canvas.pixel(col, y).unwrap().green() > 180);
            }
        }
        assert!(mask.contains(&true));
        assert!(digits.insert(mask));
    }
    assert!((246..274).any(|y| (550..590).any(|x| canvas.pixel(x, y).unwrap().green() > 180)));
    for (x, y) in [(480, 300), (536, 308), (571, 300)] {
        assert_eq!(canvas.pixel(x, y).unwrap().red(), 167);
    }
}

#[tokio::test]
async fn agent_permission_paints_only_offered_actions_and_dismisses_cleanly() {
    use fountaindive::daemon::{AgentPermissionDecision, AgentPermissionRequest, JobRef};
    use futures::{FutureExt, StreamExt};
    let hud = FakeOverlay::new();
    let mut events = hud.events();
    let scene = Scene {
        revision: 1,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 280,
            height: 400,
        },
        pill: PillState::Running,
        shapes: vec![],
    };
    let mut request = AgentPermissionRequest {
        job_ref: JobRef(uuid::Uuid::new_v4()),
        request_id: "req".into(),
        title: "Run tests".into(),
        allow_once: Some("once".into()),
        reject_once: None,
    };
    for presentation_id in [1, 2] {
        let card = TrustedPresentation::AgentPermission {
            presentation_id,
            uplink_name: "codex".into(),
            request: request.clone(),
        };
        hud.present_trusted(scene.clone(), HudContext::default(), card)
            .await
            .unwrap();
        assert!(
            hud.present_dry_run(scene.clone(), HudContext::default(), vec![])
                .await
                .is_err()
        );
        let frame = hud.render().unwrap().unwrap();
        let click_button = |r: Rect, decision| {
            let x = r.x + r.width as i32 / 2;
            let y = r.y + r.height as i32 / 2;
            // Local patch: surfaces are translucent (alpha ~235), buttons a little denser.
            assert!(frame.pill.pixel(x as u32, y as u32).unwrap().alpha() >= 235);
            hud.click(x, y);
            OverlayEvent::AgentPermissionDecided {
                presentation_id,
                decision,
            }
        };
        assert_eq!(frame.layout.confirm.is_some(), presentation_id == 1);
        if let Some(allow) = frame.layout.confirm {
            let expected = click_button(
                allow,
                AgentPermissionDecision::AllowOnce {
                    option_id: "once".into(),
                },
            );
            assert_eq!(
                events.next().now_or_never().unwrap().unwrap().unwrap(),
                expected
            );
        }
        let expected = click_button(
            frame.layout.cancel.unwrap(),
            AgentPermissionDecision::Cancelled,
        );
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            expected
        );
        hud.present(scene.clone()).await.unwrap();
        assert!(hud.active_trusted().is_none());
        request.allow_once = None;
    }
}

#[test]
fn overlay_edge_grip_tracks_all_six_docks_at_fractional_dpi() {
    use fountaindive::config::HudAnchor::*;
    let host = Rect {
        x: -1440,
        y: 60,
        width: 1440,
        height: 900,
    };
    for anchor in [
        TopLeft,
        MiddleLeft,
        BottomLeft,
        TopRight,
        MiddleRight,
        BottomRight,
    ] {
        for scale in [1., 1.5, 2.] {
            let open = companion::CompanionGeometry::docked(host, anchor, scale, 0.);
            assert_eq!(open.interactive_region, open.sprite_bounds);
            assert_eq!(open.surface_bounds.width, (96. * scale) as u32);
            assert_eq!(open.sprite_bounds.width, (56. * scale) as u32);
            let grip =
                companion::CompanionGeometry::docked(host, anchor, scale, 1.).interactive_region;
            assert_eq!(grip.width, (18. * scale) as u32);
            assert!(grip.x == host.x || grip.x + grip.width as i32 == 0);
            assert_eq!(grip.y, open.sprite_bounds.y);
        }
    }
}

fn companion_scene(pill: PillState) -> Scene {
    Scene {
        revision: 1,
        bounds: Rect {
            x: 0,
            y: 0,
            width: 960,
            height: 600,
        },
        shapes: vec![],
        pill,
    }
}

#[tokio::test(start_paused = true)]
async fn overlay_companion_opens_without_resume_and_yields_to_trusted_cards() {
    use fountaindive::{config::HudStyle, tray::TrayAvailability};
    use futures::{FutureExt, StreamExt};
    let overlay = FakeOverlay::with_options(HudOptions {
        style: HudStyle::Companion,
        ..Default::default()
    });
    let mut events = overlay.events();
    let mut actions = overlay.panel_actions();
    let paused = companion_scene(PillState::Paused);
    overlay
        .present_hud(paused.clone(), HudContext::default())
        .await
        .unwrap();
    overlay.set_hud_style(HudStyle::TrayOnly);
    overlay.set_tray_availability(TrayAvailability::Available);
    assert!(
        overlay
            .render()
            .unwrap()
            .unwrap()
            .pill
            .pixels()
            .iter()
            .all(|p| p.alpha() == 0)
    );
    overlay.set_tray_availability(TrayAvailability::Unavailable);
    let frame = overlay.render().unwrap().unwrap();
    assert_eq!(frame.pill.width(), 96);
    assert_eq!(
        frame.layout.hit_test(
            &PillState::Paused,
            48,
            48,
            tokio::time::Instant::now(),
            InputSource::Physical
        ),
        None
    );
    overlay.click(2, 2);
    assert!(!overlay.panel_open());
    overlay.click(48, 48);
    assert!(overlay.panel_open());
    assert!(events.next().now_or_never().is_none());
    assert!(actions.next().now_or_never().is_none());
    overlay.render().unwrap();
    gesture(&overlay, panel::PanelTarget::Action(PanelAction::Resume));
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::Resume))
    );
    assert!(!overlay.panel_open());
    for card in [
        TrustedPresentation::DesktopReview {
            prompt: ReviewPrompt {
                review_id: 8,
                presentation_id: 7,
                details: fountaindive::overlay::ReviewDetails::from_summary("Review"),
                deadline: tokio::time::Instant::now() + Duration::from_secs(60),
            },
            preview: None,
        },
        TrustedPresentation::AgentPermission {
            presentation_id: 9,
            uplink_name: "codex".into(),
            request: fountaindive::daemon::AgentPermissionRequest {
                job_ref: fountaindive::daemon::JobRef(uuid::Uuid::new_v4()),
                request_id: "request".into(),
                title: "Read".into(),
                allow_once: Some("yes".into()),
                reject_once: None,
            },
        },
    ] {
        overlay.click(48, 48);
        assert!(overlay.panel_open());
        overlay
            .present_trusted(paused.clone(), HudContext::default(), card)
            .await
            .unwrap();
        assert!(!overlay.panel_open());
        assert!(overlay.panel_targets().is_empty());
        assert!(actions.next().now_or_never().is_none());
        overlay
            .present_hud(paused.clone(), HudContext::default())
            .await
            .unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn overlay_done_requires_a_verified_completion_and_returns_to_still_idle() {
    let overlay = FakeOverlay::with_options(HudOptions {
        style: fountaindive::config::HudStyle::Companion,
        ..Default::default()
    });
    overlay
        .present_hud(companion_scene(PillState::Ready), HudContext::default())
        .await
        .unwrap();
    let frame = || overlay.render().unwrap().unwrap().pill;
    let idle = frame();
    let colors = |image: &tiny_skia::Pixmap, rgb: [u8; 3]| {
        image
            .pixels()
            .iter()
            .any(|p| [p.red(), p.green(), p.blue()] == rgb && p.alpha() == 255)
    };
    for rgb in [[217, 78, 40], [32, 34, 38], [20, 21, 24], [244, 241, 234]] {
        assert!(colors(&idle, rgb));
    }
    for outcome in [
        CommandOutcome::AppliedUnverified,
        CommandOutcome::Planned,
        CommandOutcome::Failed,
        CommandOutcome::Cancelled,
        CommandOutcome::Stopped,
    ] {
        overlay.set_companion_outcome(outcome);
        assert_eq!(frame().data(), idle.data());
    }
    overlay.set_companion_outcome(CommandOutcome::Completed);
    assert!(colors(&frame(), [125, 211, 252]));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(frame().data(), idle.data());
}

#[tokio::test(start_paused = true)]
async fn overlay_custom_art_cannot_change_trusted_decisions() {
    use companion::{SkinCatalog, SkinLoadOutcome};
    use futures::{FutureExt, StreamExt};
    let dir = tempfile::tempdir().unwrap();
    let mut pack = SkinCatalog::new(dir.path()).unwrap();
    let id = "reef".parse().unwrap();
    let manifest = pack.manifest_path(&id);
    std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    std::fs::write(&manifest, "[states]\nconfirm='avatar.png'").unwrap();
    image::RgbaImage::from_pixel(256, 256, image::Rgba([255, 0, 255, 255]))
        .save(manifest.with_file_name("avatar.png"))
        .unwrap();
    assert_eq!(pack.load(&id), SkinLoadOutcome::Selected);
    let custom = FakeOverlay::with_skin_catalog(pack);
    let builtin = FakeOverlay::new();
    let mut events = custom.events();
    let prompt = ReviewPrompt {
        review_id: 42,
        presentation_id: 41,
        details: fountaindive::overlay::ReviewDetails::from_summary("Review this action"),
        deadline: tokio::time::Instant::now() + Duration::from_secs(30),
    };
    for hud in [&builtin, &custom] {
        hud.present_trusted(
            companion_scene(PillState::Ready),
            HudContext::default(),
            TrustedPresentation::DesktopReview {
                prompt: prompt.clone(),
                preview: None,
            },
        )
        .await
        .unwrap();
    }
    let base = builtin.render().unwrap().unwrap();
    let frame = custom.render().unwrap().unwrap();
    assert!(base.pill.data() == frame.pill.data());
    assert!((15..46).any(|y| (18..66).any(|x| frame.pill.pixel(x, y).unwrap().green() > 190)));
    custom.click(40, 38);
    assert!(events.next().now_or_never().is_none());
    for (button, expected) in [
        (
            frame.layout.confirm,
            OverlayEvent::ConfirmClicked(ReviewActivation {
                review_id: 42,
                presentation_id: 41,
                verified_origin: true,
            }),
        ),
        (frame.layout.cancel, OverlayEvent::CancelClicked(42)),
        (frame.layout.stop, OverlayEvent::StopClicked),
    ] {
        let b = button.unwrap();
        custom.click(b.x + (b.width / 2) as i32, b.y + (b.height / 2) as i32);
        assert_eq!(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            expected
        );
    }
}

#[tokio::test(start_paused = true)]
async fn overlay_localized_decision_regions_scale_with_the_display() {
    use fountaindive::i18n::Locale;
    for scale in [1., 1.5, 2.] {
        let mut widths = std::collections::BTreeSet::new();
        for locale in Locale::ALL {
            let hud = FakeOverlay::with_options(HudOptions {
                scale: Some(scale),
                locale,
                ..Default::default()
            });
            let scene = companion_scene(PillState::Running);
            let card = TrustedPresentation::AgentPermission {
                presentation_id: 3,
                uplink_name: "codex".into(),
                request: fountaindive::daemon::AgentPermissionRequest {
                    job_ref: fountaindive::daemon::JobRef(uuid::Uuid::new_v4()),
                    request_id: "request".into(),
                    title: "保存当前文档 · Guardar el documento actual".into(),
                    allow_once: Some("once".into()),
                    reject_once: None,
                },
            };
            hud.present_trusted(scene, HudContext::default(), card)
                .await
                .unwrap();
            let layout = hud.render().unwrap().unwrap().layout;
            let allow = layout.confirm.unwrap();
            widths.insert(allow.width);
            let deny = layout.cancel.unwrap();
            assert!(
                deny.x + deny.width as i32 <= allow.x || deny.y + deny.height as i32 <= allow.y
            );
            for b in [allow, deny, layout.stop.unwrap()] {
                assert!(b.x >= 0 && b.x + b.width as i32 <= layout.bounds.width as i32);
                assert!(b.y >= 0 && b.y + b.height as i32 <= layout.bounds.height as i32);
            }
        }
        assert!(widths.len() > 1);
    }
}

#[tokio::test]
async fn live_pill_reflows_in_place_and_body_opens_without_editing() {
    use fountaindive::i18n::Locale;
    use futures::{FutureExt, StreamExt};
    let hud = FakeOverlay::new();
    let mut events = hud.events();
    hud.present_hud(companion_scene(PillState::Listening), HudContext::default())
        .await
        .unwrap();
    let initial = hud.render().unwrap().unwrap().pill;
    hud.set_locale(Locale::ZhCn);
    let frame = hud.render().unwrap().unwrap();
    assert!(
        initial.data() != frame.pill.data(),
        "live locale was ignored"
    );
    // Local patch: 44px pill plus 28px above it for the floating logo.
    assert_eq!(frame.pill.height(), 72);
    assert!(frame.pill.width() < 320);
    assert_eq!(frame.pill.pixel(0, 0).unwrap().alpha(), 0);
    // The logo floats in the top 28px; the pill's faint dark rim starts below
    // it (local patch: the light pill).
    let edge = frame.pill.pixel(100, 28).unwrap();
    assert_eq!(
        [edge.red(), edge.green(), edge.blue(), edge.alpha()],
        [2, 3, 6, 38]
    );
    let inside = frame.pill.pixel(32, 38).unwrap();
    assert_eq!(
        [inside.red(), inside.green(), inside.blue(), inside.alpha()],
        [250, 250, 250, 250]
    );
    hud.click(0, 0);
    assert!(!hud.panel_open());
    hud.click(44, 50);
    assert!(hud.panel_open());
    assert!(events.next().now_or_never().is_none());
    hud.click(44, 50);
    assert!(!hud.panel_open());
    let edit = frame.layout.editor.unwrap();
    hud.click(edit.x + 16, edit.y + 16);
    assert_eq!(
        events.next().now_or_never().unwrap().unwrap().unwrap(),
        OverlayEvent::BeginEdit
    );
}

fn gesture(overlay: &FakeOverlay, target: panel::PanelTarget) {
    let targets = overlay.panel_targets();
    let (r, _) = targets
        .iter()
        .find(|(_, t)| *t == target)
        .unwrap_or_else(|| panic!("missing {target:?}: {targets:?}"));
    overlay.click_panel(r.x + r.width as i32 / 2, r.y + r.height as i32 / 2);
}

#[tokio::test]
async fn pill_and_tray_navigate_the_same_picker_and_dispatch_one_exact_trace() {
    use fountaindive::i18n::Locale;
    use futures::{FutureExt, StreamExt};
    use panel::PanelTarget::{Action, Language};
    let hud = FakeOverlay::new();
    let mut actions = hud.panel_actions();
    let id = uuid::Uuid::new_v4();
    hud.present_hud(companion_scene(PillState::Listening), HudContext::default())
        .await
        .unwrap();
    hud.set_quick_panel(panel::QuickPanel {
        last_trace: Some((id, 105)),
        ..Default::default()
    });
    hud.click(21, 22);
    hud.render().unwrap();
    gesture(&hud, Language);
    assert!(actions.next().now_or_never().is_none());
    hud.render().unwrap();
    let stale = hud.panel_targets()[1].0;
    hud.set_locale(Locale::Ja);
    hud.click_panel(stale.x + 4, stale.y + 4);
    assert!(actions.next().now_or_never().is_none());
    hud.render().unwrap();
    gesture(&hud, Action(PanelAction::SetLocale(Locale::PtBr)));
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::SetLocale(Locale::PtBr)))
    );
    hud.set_locale(Locale::PtBr);
    hud.render().unwrap();
    gesture(
        &hud,
        Action(PanelAction::ReplayHistory {
            session_id: id,
            timestamp_ms: 105,
        }),
    );
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::ReplayHistory {
            session_id: id,
            timestamp_ms: 105
        }))
    );
    assert!(!hud.panel_open());
    hud.toggle_quick_panel();
    hud.render().unwrap();
    gesture(&hud, Action(PanelAction::ToggleMute));
    assert_eq!(
        actions.next().now_or_never(),
        Some(Some(PanelAction::ToggleMute))
    );
    assert!(actions.next().now_or_never().is_none());
}

#[tokio::test]
async fn standalone_pill_keeps_the_sheet_during_an_ordinary_refresh() {
    let hud = FakeOverlay::new();
    let ready = companion_scene(PillState::Ready);
    hud.present(ready.clone()).await.unwrap();
    hud.click(42, 22);
    hud.present(ready).await.unwrap();
    hud.render().unwrap();
    assert!(
        hud.panel_targets()
            .iter()
            .any(|(_, target)| *target == panel::PanelTarget::Action(PanelAction::Pause))
    );
    hud.toggle_quick_panel();
    assert!(hud.panel_targets().is_empty());
}
