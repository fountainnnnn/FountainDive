//! Local patch: what the pill shows for model replies and overheard speech,
//! and the one muted state (pill icon, Stop while idle, Esc twice).
#[path = "control_support.rs"]
pub mod support;

use std::{sync::Arc, time::Duration};

use fountaindive::{
    control::*,
    desktop::{InputEvent, InputKind, InputSource, MouseButton, Rect},
    models::{
        BrainEvent, BrainInput, Ctx, Input, ModelBundle, ModelError, NoopDecider, Output, Speech,
        SpeechEvent,
    },
    overlay::{
        FakeOverlay, HearingFault, HudContext, HudCueKind, HudPhase, Overlay, OverlayEvent,
        OverlayShape, PillLayout, PillState, Scene,
    },
    audio::Pcm,
};
use futures::StreamExt;
use tokio::time::timeout;

use support::*;

/// The recorder's overlay with the harness's speech (a [3] packet is heard as
/// "draft", said without the wake word: unsure with the pre-filter off).
async fn start(rec: &Arc<Recorder>) -> ControlHandle {
    start_hearing(rec, rec.io.clone(), true).await
}

/// With the wake word on, heard words without it reach the model as unsure.
/// (The microphone then feeds only a local engine, which the fakes are not.)
async fn start_hearing(rec: &Arc<Recorder>, speech: Arc<dyn Speech>, wake: bool) -> ControlHandle {
    let config = ControlConfig {
        wake_enabled: wake,
        wake_words: vec!["dive".into()],
        ..config()
    };
    start_control(
        config,
        rec.io.clone(),
        rec.clone(),
        Some(rec.io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech,
            brain: rec.io.clone(),
            motor: rec.io.clone(),
            verify: rec.io.clone(),
            capabilities: rec.io.capabilities,
        },
    )
    .await
    .unwrap()
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    timeout(Duration::from_secs(6), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

async fn until_inputs(io: &Harness, count: usize) {
    until("brain input", || io.brain_inputs.lock().unwrap().len() >= count).await;
}

fn shown(rec: &Recorder) -> Vec<(Scene, HudContext)> {
    rec.shown.lock().unwrap().clone()
}

fn last_pill(rec: &Recorder) -> Option<PillState> {
    rec.shown.lock().unwrap().last().map(|(scene, _)| scene.pill.clone())
}

/// What the running pill displayed, in order (its status line).
fn pill_texts(rec: &Recorder) -> Vec<String> {
    shown(rec)
        .into_iter()
        .filter(|(scene, _)| scene.pill == PillState::Running)
        .filter_map(|(_, context)| context.command.map(|c| c.to_string()))
        .collect()
}

fn cards(rec: &Recorder) -> Vec<String> {
    shown(rec)
        .into_iter()
        .flat_map(|(scene, _)| scene.shapes)
        .filter_map(|shape| match shape {
            OverlayShape::Label { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

fn brain(io: &Harness) -> futures::channel::mpsc::UnboundedSender<BrainEvent> {
    io.brains.lock().unwrap().last().unwrap().1.clone()
}

async fn tool_call(io: &Harness, control: &ControlHandle) {
    let envelope = envelope(&control.status().await.unwrap());
    brain(io)
        .unbounded_send(BrainEvent::Update {
            envelope,
            update: Update::Ready(Action::Wait(Duration::from_millis(1))),
        })
        .unwrap();
}

fn say(io: &Harness, text: &str) {
    brain(io)
        .unbounded_send(BrainEvent::TextDelta(text.into()))
        .unwrap();
}

fn finish(io: &Harness) {
    brain(io).unbounded_send(BrainEvent::Finished).unwrap();
}

fn escape(io: &Harness) {
    io.physical(InputKind::Key {
        key: "Escape".into(),
        pressed: true,
    });
}

async fn typed_turn(rec: &Arc<Recorder>) -> ControlHandle {
    let control = start(rec).await;
    control.command("check the calendar".into()).await.unwrap();
    until_inputs(&rec.io, 2).await;
    control
}

#[tokio::test]
async fn marker_tag_and_comment_replies_show_nothing() {
    for reply in [
        "[skip]",
        "",
        "   ",
        "[Silent]",
        "$[Silent][Silent]",
        "<!-- no tool call -->",
        "(no reply needed)",
    ] {
        let rec = Recorder::listening(false);
        let control = typed_turn(&rec).await;
        let before = shown(&rec).len();
        say(&rec.io, reply);
        finish(&rec.io);
        until_state(&control, SessionState::Listening).await;
        let after: Vec<_> = shown(&rec).split_off(before);
        for (scene, context) in after {
            assert!(scene.shapes.is_empty(), "{reply:?} drew a card");
            let text = context.command.map(|c| c.to_string()).unwrap_or_default();
            assert!(
                text == "check the calendar" || text.is_empty(),
                "{reply:?} reached the pill as {text:?}"
            );
        }
    }
}

#[tokio::test]
async fn status_lines_replace_each_other_and_long_answers_go_to_the_card() {
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    let io = &rec.io;
    say(io, "Opening ");
    say(io, "Calendar");
    tool_call(io, &control).await;
    until_inputs(io, 4).await;
    // The same words again, as a second response would: never run together.
    say(io, "Opening Calendar");
    tool_call(io, &control).await;
    until_inputs(io, 6).await;
    say(io, "[Silent]");
    say(io, "Typing the title");
    tool_call(io, &control).await;
    until_inputs(io, 8).await;
    let answer = "Tomorrow has three meetings: stand-up at 9:30, design review at 11 and a 1:1 at 3.";
    say(io, answer);
    finish(io);
    until("the reply card", || !cards(&rec).is_empty()).await;
    let texts = pill_texts(&rec);
    assert!(texts.iter().any(|t| t == "Opening Calendar"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "Typing the title"), "{texts:?}");
    for text in &texts {
        assert!(!text.contains("CalendarOpening"), "appended: {text:?}");
        assert!(!text.contains('['), "tag on the pill: {text:?}");
        assert!(!text.contains("stand-up"), "an answer reached the pill: {text:?}");
    }
    assert_eq!(cards(&rec).last().unwrap(), answer);
}

#[tokio::test]
async fn a_final_done_is_shown_once_across_the_task_check() {
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    let io = &rec.io;
    tool_call(io, &control).await;
    until_inputs(io, 4).await;
    say(io, "Done.");
    finish(io);
    // The task check goes to the model with a fresh frame.
    until("the task check", || {
        io.brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|input| matches!(input, BrainInput::Text(text) if text.starts_with("[task check")))
    })
    .await;
    let check = io
        .brain_inputs
        .lock()
        .unwrap()
        .iter()
        .find_map(|input| match input {
            BrainInput::Text(text) if text.starts_with("[task check") => Some(text.clone()),
            _ => None,
        })
        .unwrap();
    assert!(check.contains("reply only: [skip]"), "{check}");
    // A model that still answers "Done." is not shown a second time.
    say(io, "Done.");
    finish(io);
    until_state(&control, SessionState::Listening).await;
    let done = pill_texts(&rec).iter().filter(|t| t.as_str() == "Done.").count();
    assert_eq!(done, 1, "{:?}", pill_texts(&rec));
    assert!(cards(&rec).is_empty());
}

#[tokio::test]
async fn an_unsure_turn_shows_nothing_until_the_model_acts() {
    let rec = Recorder::listening(false);
    let ears = Arc::new(Ears::default());
    let control = start_hearing(&rec, ears.clone(), true).await;
    let io = &rec.io;
    until("the speech engine", || !ears.0.lock().unwrap().is_empty()).await;
    ears.say(Ok(SpeechEvent::Final("draft".into())));
    until_inputs(io, 2).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    say(io, "Opening Drafts");
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        shown(&rec).iter().all(|(scene, _)| scene.pill != PillState::Running),
        "an unsure turn looked busy"
    );
    assert!(
        !rec.cues
            .lock()
            .unwrap()
            .iter()
            .any(|cue| matches!(cue.kind, HudCueKind::Phase(HudPhase::Thinking))),
        "an unsure turn showed a thinking cue"
    );
    // A single Esc in another app leaves it alone.
    escape(io);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Running);
    tool_call(io, &control).await;
    until("the running pill", || {
        shown(&rec).iter().any(|(scene, context)| {
            scene.pill == PillState::Running && context.command.as_deref() == Some("Opening Drafts")
        })
    })
    .await;
}

#[tokio::test]
async fn an_unsure_turn_that_decides_it_was_not_for_dive_leaves_no_trace() {
    let rec = Recorder::listening(false);
    let ears = Arc::new(Ears::default());
    let control = start_hearing(&rec, ears.clone(), true).await;
    let io = &rec.io;
    until("the speech engine", || !ears.0.lock().unwrap().is_empty()).await;
    ears.say(Ok(SpeechEvent::Final("draft".into())));
    until_inputs(io, 2).await;
    say(io, "[skip]");
    finish(io);
    until_state(&control, SessionState::Listening).await;
    assert!(shown(&rec).iter().all(|(scene, _)| scene.pill != PillState::Running));
    assert!(cards(&rec).is_empty());
}

#[tokio::test]
async fn the_pill_icon_toggles_mute_and_muted_speech_starts_no_turn() {
    let rec = Recorder::listening(false);
    let control = start(&rec).await;
    let io = &rec.io;
    until("the microphone", || !io.microphones.lock().unwrap().is_empty()).await;
    io.hud.push(OverlayEvent::MicClicked);
    until("the muted pill", || last_pill(&rec) == Some(PillState::Muted)).await;
    // The microphone is closed: nothing heard can start a turn.
    let mic = io.microphones.lock().unwrap()[0].clone();
    let _ = mic.unbounded_send(vec![3]);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(io.brain_inputs.lock().unwrap().is_empty());
    assert_ne!(control.status().await.unwrap().state, SessionState::Running);
    io.hud.push(OverlayEvent::MicClicked);
    until("listening again", || last_pill(&rec) == Some(PillState::Listening)).await;
    assert_eq!(io.microphones.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn idle_escape_twice_toggles_mute_and_once_does_nothing() {
    let rec = Recorder::listening(false);
    let control = start(&rec).await;
    let io = &rec.io;
    until("the microphone", || !io.microphones.lock().unwrap().is_empty()).await;
    let before = shown(&rec).len();
    escape(io);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(shown(&rec).len(), before, "a single idle Esc changed the pill");
    assert_eq!(control.status().await.unwrap().state, SessionState::Listening);
    escape(io);
    escape(io);
    until("the muted pill", || last_pill(&rec) == Some(PillState::Muted)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    escape(io);
    escape(io);
    until("listening again", || last_pill(&rec) == Some(PillState::Listening)).await;
}

#[tokio::test]
async fn stop_while_idle_mutes_and_stop_while_running_keeps_listening() {
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    rec.io.hud.push(OverlayEvent::StopClicked);
    until_state(&control, SessionState::Listening).await;
    assert_eq!(last_pill(&rec), Some(PillState::Listening));
    rec.io.hud.push(OverlayEvent::StopClicked);
    until("the muted pill", || last_pill(&rec) == Some(PillState::Muted)).await;
}

async fn until_state(control: &ControlHandle, state: SessionState) {
    timeout(Duration::from_secs(3), async {
        while control.status().await.unwrap().state != state {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("state transition timed out");
}

#[tokio::test]
async fn fake_overlay_clicks_on_the_icon_and_the_muted_pill_send_mic_clicked() {
    let host = Rect {
        x: 0,
        y: 0,
        width: 1512,
        height: 982,
    };
    let scene = |pill| Scene {
        revision: 1,
        bounds: host,
        shapes: vec![],
        pill,
    };
    let overlay = FakeOverlay::new();
    let mut events = overlay.events();
    for (pill, expect) in [
        (PillState::Listening, Some(OverlayEvent::MicClicked)),
        (PillState::Ready, Some(OverlayEvent::MicClicked)),
        (PillState::Muted, Some(OverlayEvent::MicClicked)),
        // The running pill has no icon there: its status text starts at the left.
        (PillState::Running, None),
    ] {
        overlay
            .present_hud(scene(pill.clone()), HudContext::default())
            .await
            .unwrap();
        let layout = PillLayout::new(&scene(pill.clone()), host);
        let orb = layout.orb;
        overlay.click(orb.x + orb.width as i32 / 2, orb.y + orb.height as i32 / 2);
        let got = timeout(Duration::from_millis(50), events.next())
            .await
            .ok()
            .flatten()
            .map(Result::unwrap);
        assert_eq!(got, expect, "{pill:?}");
        // Stop is still Stop in every live state.
        if let Some(stop) = layout.stop {
            overlay.click(
                stop.x + stop.width as i32 / 2,
                stop.y + stop.height as i32 / 2,
            );
            let got = timeout(Duration::from_millis(50), events.next()).await.unwrap();
            assert_eq!(got.unwrap().unwrap(), OverlayEvent::StopClicked, "{pill:?}");
        } else {
            assert_eq!(pill, PillState::Muted);
        }
    }
}

#[test]
fn the_muted_pill_is_small_and_quiet() {
    let host = Rect {
        x: 0,
        y: 0,
        width: 1512,
        height: 982,
    };
    let scene = |pill| Scene {
        revision: 1,
        bounds: host,
        shapes: vec![],
        pill,
    };
    let live = PillLayout::new(&scene(PillState::Listening), host);
    let muted = PillLayout::new(&scene(PillState::Muted), host);
    assert!(muted.bounds.width < live.bounds.width);
    assert!(muted.bounds.height < live.bounds.height);
    assert!(muted.stop.is_none() && muted.editor.is_none() && muted.resume.is_none());
}

/// A speech engine the test speaks for; each (re)opened stream is a new channel.
#[derive(Default)]
struct Ears(std::sync::Mutex<Vec<futures::channel::mpsc::UnboundedSender<Result<SpeechEvent, ModelError>>>>);

impl Ears {
    fn say(&self, event: Result<SpeechEvent, ModelError>) {
        self.0.lock().unwrap().last().unwrap().unbounded_send(event).unwrap();
    }
}

impl Speech for Ears {
    fn open(&self, _: Ctx, _: Input<Pcm>) -> Output<SpeechEvent> {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        self.0.lock().unwrap().push(tx);
        rx.boxed()
    }
}

#[tokio::test]
async fn listening_is_shown_only_while_microphone_audio_arrives() {
    let rec = Recorder::listening(false);
    let _control = start_hearing(&rec, rec.io.clone(), false).await;
    let io = &rec.io;
    until("the microphone", || !io.microphones.lock().unwrap().is_empty()).await;
    until("listening", || last_pill(&rec) == Some(PillState::Listening)).await;
    // No audio for more than three seconds: the pill says it cannot hear.
    until("the silent-mic state", || {
        last_pill(&rec) == Some(PillState::CantHear(HearingFault::Microphone))
    })
    .await;
    // Audio flows again: back to Listening by itself.
    let mic = io.microphones.lock().unwrap()[0].clone();
    for _ in 0..5 {
        mic.unbounded_send(vec![7; 160]).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    until("listening again", || last_pill(&rec) == Some(PillState::Listening)).await;
    // Muted is never shown as listening, however long it lasts.
    io.hud.push(OverlayEvent::MicClicked);
    until("the muted pill", || last_pill(&rec) == Some(PillState::Muted)).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(last_pill(&rec), Some(PillState::Muted));
}

#[tokio::test]
async fn repeated_failed_transcriptions_show_the_problem_until_one_succeeds() {
    let rec = Recorder::listening(false);
    let ears = Arc::new(Ears::default());
    let _control = start_hearing(&rec, ears.clone(), true).await;
    until("the speech engine", || !ears.0.lock().unwrap().is_empty()).await;
    until("listening", || last_pill(&rec) == Some(PillState::Listening)).await;
    ears.say(Ok(SpeechEvent::SpeechStarted));
    until("hearing", || last_pill(&rec) == Some(PillState::Hearing)).await;
    // One slow or failed transcription is not alarming: still Listening.
    ears.say(Err(ModelError::DeadlineExceeded));
    until("a new stream", || ears.0.lock().unwrap().len() == 2).await;
    until("listening after one failure", || last_pill(&rec) == Some(PillState::Listening)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(shown(&rec)
        .iter()
        .all(|(scene, _)| !matches!(scene.pill, PillState::CantHear(HearingFault::SpeechEngine))));
    // A second one in a row is a fault, and it stays until one succeeds.
    ears.say(Err(ModelError::DeadlineExceeded));
    until("the speech-engine fault", || {
        last_pill(&rec) == Some(PillState::CantHear(HearingFault::SpeechEngine))
    })
    .await;
    until("a third stream", || ears.0.lock().unwrap().len() == 3).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        last_pill(&rec),
        Some(PillState::CantHear(HearingFault::SpeechEngine))
    );
    ears.say(Ok(SpeechEvent::Partial("hel".into())));
    until("hearing again", || last_pill(&rec) == Some(PillState::Hearing)).await;
    ears.say(Ok(SpeechEvent::SpeechEnded));
    until("listening again", || last_pill(&rec) == Some(PillState::Listening)).await;
}

#[tokio::test]
async fn saying_stop_listening_mutes_like_the_pill_icon() {
    let rec = Recorder::listening(false);
    let ears = Arc::new(Ears::default());
    let control = start_hearing(&rec, ears.clone(), true).await;
    until("the speech engine", || !ears.0.lock().unwrap().is_empty()).await;
    ears.say(Ok(SpeechEvent::Final("stop listening".into())));
    until("the muted pill", || last_pill(&rec) == Some(PillState::Muted)).await;
    assert!(rec.io.brain_inputs.lock().unwrap().is_empty());
    // The microphone is closed: the engine's stream is gone.
    assert!(ears.0.lock().unwrap()[0].is_closed());
    // The same ways back: Option twice.
    for _ in 0..2 {
        rec.io.physical(InputKind::Key {
            key: "Option".into(),
            pressed: true,
        });
    }
    until("listening again", || last_pill(&rec) == Some(PillState::Listening)).await;
    assert_eq!(control.status().await.unwrap().state, SessionState::Listening);
}

fn click(io: &Harness, source: InputSource, on_overlay: bool) {
    io.input.push(InputEvent {
        server_time_ms: None,
        at: tokio::time::Instant::now(),
        source,
        kind: InputKind::Button {
            button: MouseButton::Left,
            pressed: true,
            on_overlay,
        },
    });
}

fn card_shown(rec: &Recorder) -> Option<String> {
    shown(rec).last().and_then(|(scene, _)| {
        scene.shapes.iter().find_map(|shape| match shape {
            OverlayShape::Label { text, .. } => Some(text.clone()),
            _ => None,
        })
    })
}

async fn answered(rec: &Arc<Recorder>, control: &ControlHandle, answer: &str) {
    say(&rec.io, answer);
    finish(&rec.io);
    until_state(control, SessionState::Listening).await;
    until("the reply card", || card_shown(rec).as_deref() == Some(answer)).await;
}

const ANSWER: &str = "Tomorrow has three meetings: stand-up at 9:30, review at 11 and a 1:1 at 3.";

/// Local patch: the reply card has no timer; only a physical click, a new
/// request or reply, or mute takes it away. Typing and Dive's own clicks don't.
#[tokio::test]
async fn the_reply_card_stays_until_a_physical_click() {
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    answered(&rec, &control, ANSWER).await;
    let io = &rec.io;
    // Typing elsewhere and Dive's own clicks leave it.
    io.physical(InputKind::Key {
        key: "Key".into(),
        pressed: true,
    });
    click(io, InputSource::Synthetic, false);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(card_shown(&rec).as_deref(), Some(ANSWER));
    // A physical click anywhere dismisses it.
    click(io, InputSource::Physical, false);
    until("the card gone", || card_shown(&rec).is_none()).await;
}

#[tokio::test]
async fn a_physical_click_on_the_hud_also_dismisses_the_card() {
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    answered(&rec, &control, ANSWER).await;
    click(&rec.io, InputSource::Physical, true);
    until("the card gone", || card_shown(&rec).is_none()).await;
}

#[tokio::test]
async fn a_new_request_or_reply_replaces_the_card_and_mute_removes_it() {
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    answered(&rec, &control, ANSWER).await;
    let inputs = rec.io.brain_inputs.lock().unwrap().len();
    control.command("and the day after?".into()).await.unwrap();
    until_inputs(&rec.io, inputs + 2).await;
    until("the old card gone", || card_shown(&rec).is_none()).await;
    let next = "The day after is free, apart from lunch with Sam at 12:30 in town.";
    answered(&rec, &control, next).await;
    let labels = shown(&rec).last().unwrap().0.shapes.len();
    assert_eq!(labels, 1);
    rec.io.hud.push(OverlayEvent::MicClicked);
    until("the muted pill", || last_pill(&rec) == Some(PillState::Muted)).await;
    assert_eq!(card_shown(&rec), None);
}

/// Local patch: a script that succeeded, followed by the model's answer,
/// ends the task at once: its own exit status already confirmed it, so no
/// end-of-task check round is spent.
#[tokio::test]
async fn a_confirmed_script_and_a_done_reply_skip_the_task_check() {
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    let io = &rec.io;
    let envelope = envelope(&control.status().await.unwrap());
    brain(io)
        .unbounded_send(BrainEvent::Update {
            envelope,
            update: Update::SemanticAction {
                intent: "run_shell".into(),
                target: "true".into(),
                expected_effect: "nothing".into(),
            },
        })
        .unwrap();
    until_inputs(io, 4).await;
    say(io, "Done.");
    finish(io);
    until_state(&control, SessionState::Listening).await;
    assert!(
        !io.brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|input| matches!(input, BrainInput::Text(text) if text.starts_with("[task check"))),
        "a check round ran"
    );
}

/// Local patch: the check still runs when the last step showed no visible
/// change, and when the model's last words were not an answer.
#[tokio::test]
async fn an_unconfirmed_step_or_a_skip_reply_keeps_the_task_check() {
    for reply in ["Done.", "[skip]"] {
        let rec = Recorder::listening(false);
        let control = typed_turn(&rec).await;
        let io = &rec.io;
        let envelope = envelope(&control.status().await.unwrap());
        let update = if reply == "[skip]" {
            Update::SemanticAction {
                intent: "run_shell".into(),
                target: "true".into(),
                expected_effect: "nothing".into(),
            }
        } else {
            // A wait changes nothing on screen.
            Update::Ready(Action::Wait(Duration::from_millis(1)))
        };
        brain(io)
            .unbounded_send(BrainEvent::Update { envelope, update })
            .unwrap();
        until_inputs(io, 4).await;
        say(io, reply);
        finish(io);
        until("the task check", || {
            io.brain_inputs
                .lock()
                .unwrap()
                .iter()
                .any(|input| matches!(input, BrainInput::Text(text) if text.starts_with("[task check")))
        })
        .await;
        control.stop().await.unwrap();
    }
}

/// Local patch: typing "wait" during a task pauses it, like saying it; the
/// word does not reach the model as a new message.
#[tokio::test]
async fn typed_wait_pauses_the_task_without_reaching_the_model() {
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    let io = &rec.io;
    control.command("wait".into()).await.unwrap();
    until_state(&control, SessionState::Paused).await;
    assert!(
        !io.brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|input| matches!(input, BrainInput::Text(text) if text.contains("wait"))),
        "the word reached the model"
    );
}

/// Local patch: a request that starts a new task after an earlier one says
/// so to the model; the first request and a correction typed mid-task do not.
#[tokio::test]
async fn a_new_request_after_a_finished_task_is_marked_as_new() {
    use fountaindive::models::NEW_TASK_MARK;
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    let io = &rec.io;
    // A correction while the first task runs.
    control.command("make it tomorrow instead".into()).await.unwrap();
    until("the correction", || io.raw_texts.lock().unwrap().len() >= 2).await;
    say(io, "Done.");
    finish(io);
    until_state(&control, SessionState::Listening).await;
    control.command("now open the weather".into()).await.unwrap();
    until("the new request", || io.raw_texts.lock().unwrap().len() >= 3).await;
    let raw = io.raw_texts.lock().unwrap().clone();
    assert!(!raw[0].starts_with(NEW_TASK_MARK), "{raw:?}");
    assert!(!raw[1].starts_with(NEW_TASK_MARK), "{raw:?}");
    let last = raw.iter().rev().find(|t| t.contains("open the weather")).unwrap();
    assert!(last.starts_with(NEW_TASK_MARK), "{raw:?}");
}

/// Local patch: the end-of-task check runs behind the answer. Dive looks
/// ready while it runs, a new request starts a new task (it does not join
/// the finished one), and a check that acts shows as running again.
#[tokio::test]
async fn the_task_check_runs_behind_the_answer() {
    use fountaindive::models::NEW_TASK_MARK;
    let is_check = |io: &Harness| {
        io.brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|input| matches!(input, BrainInput::Text(text) if text.starts_with("[task check")))
    };
    // A new request while the check runs.
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    let io = &rec.io;
    tool_call(io, &control).await;
    until_inputs(io, 4).await;
    say(io, "Done.");
    finish(io);
    until("the task check", || is_check(io)).await;
    until("the idle look", || {
        matches!(last_pill(&rec), Some(PillState::Listening | PillState::Ready | PillState::CantHear(_)))
    })
    .await;
    control.command("now open the weather".into()).await.unwrap();
    until("the new request", || {
        io.raw_texts.lock().unwrap().iter().any(|t| t.contains("open the weather"))
    })
    .await;
    let raw = io.raw_texts.lock().unwrap().clone();
    let last = raw.iter().rev().find(|t| t.contains("open the weather")).unwrap();
    assert!(last.starts_with(NEW_TASK_MARK), "{raw:?}");
    control.stop().await.unwrap();

    // A check that acts shows as running.
    let rec = Recorder::listening(false);
    let control = typed_turn(&rec).await;
    let io = &rec.io;
    tool_call(io, &control).await;
    until_inputs(io, 4).await;
    say(io, "Done.");
    finish(io);
    until("the task check", || is_check(io)).await;
    until("the idle look", || {
        matches!(last_pill(&rec), Some(PillState::Listening | PillState::Ready | PillState::CantHear(_)))
    })
    .await;
    tool_call(io, &control).await;
    until("the running look", || matches!(last_pill(&rec), Some(PillState::Running))).await;
    control.stop().await.unwrap();
}
