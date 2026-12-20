#![cfg(unix)]
#[path = "control_support.rs"]
pub mod support;

use fountaindive::{
    config::MemoryStore,
    control::{CommandOrigin, CommandOutcome, ExecutionMode, GrantOwner, SessionState},
    models::{
        BrainEvent, BrainInput, ConnectionId,
        brain::history::{EpochId, EpochRotationReason},
    },
};
use std::{sync::Arc, time::Duration};
use support::{Harness, config};

#[tokio::test]
async fn only_committed_local_memory_rotates_an_existing_epoch() {
    // Isolate the process-wide home directory without mutating the test runner.
    if std::env::var_os("FOUNTAINDIVE_MEMORY_TEST_HOME").is_none() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new(std::env::current_exe().unwrap())
                .env("HOME", root.path())
                .env("FOUNTAINDIVE_MEMORY_TEST_HOME", root.path())
                .arg("--exact")
                .arg("only_committed_local_memory_rotates_an_existing_epoch")
                .status()
                .unwrap()
                .success()
        );
        return;
    }
    assert_eq!(
        std::env::home_dir().unwrap().as_os_str(),
        std::env::var_os("FOUNTAINDIVE_MEMORY_TEST_HOME").unwrap()
    );
    let mut cfg = config();
    cfg.memory.enabled = true;
    let store = MemoryStore::new(
        std::env::home_dir().unwrap().join(".config/fountaindive"),
        &cfg.memory.profile,
    )
    .unwrap();
    let io = Arc::new(Harness::default());
    let control = io.start_with_config(cfg.clone()).await;
    for origin in [
        CommandOrigin::ProvisionalSpeech,
        CommandOrigin::Model,
        CommandOrigin::Mcp,
        CommandOrigin::Acp,
    ] {
        assert!(
            control
                .command_with_origin(origin, "remember untrusted".into())
                .await
                .is_err()
        );
    }
    assert!(!store.path().exists());
    control.command("first turn".into()).await.unwrap();
    let events = io.brains.lock().unwrap()[0].1.clone();
    events
        .unbounded_send(BrainEvent::EpochStarted {
            connection_id: ConnectionId(4),
            prompt_epoch: EpochId(7),
        })
        .unwrap();
    events
        .unbounded_send(BrainEvent::TextDelta("ready".into()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while io.brain_inputs.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    control
        .command("remember Keep  THIS.".into())
        .await
        .unwrap();
    assert_eq!(store.load().unwrap().text.trim(), "Keep  THIS.");
    let rotation = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(BrainInput::FlushEpoch {
                rotation,
                replacement,
            }) = io.brain_inputs.lock().unwrap().last()
            {
                assert_eq!(
                    replacement.memory.as_ref().unwrap().text.trim(),
                    "Keep  THIS."
                );
                break *rotation;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(rotation.reason, EpochRotationReason::MemoryReloaded);
    assert_eq!(rotation.prompt_epoch, EpochId(7));
    events.unbounded_send(BrainEvent::Finished).unwrap();
    events
        .unbounded_send(BrainEvent::BarrierReady(rotation))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !io
            .brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|input| matches!(input,BrainInput::RotateEpoch(r) if *r==rotation))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        control
            .command_with_origin(CommandOrigin::CommittedSpeech, "remember next".into())
            .await
            .unwrap(),
        CommandOutcome::Completed
    );
    assert_eq!(store.load().unwrap().text.trim(), "Keep  THIS.\nnext");
    control.stop().await.unwrap();

    use fountaindive::models::{ModelBundle, NoopDecider, SpeechEvent};
    let recorder = support::Recorder::listening(false);
    let io = &recorder.io;
    let cfg_dictate = cfg.clone();
    let control = fountaindive::control::start_control(
        cfg,
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    recorder
        .recognition
        .push(Ok(SpeechEvent::Partial("remember stale".into())));
    tokio::time::timeout(Duration::from_secs(2), async {
        while recorder.partials().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(store.load().unwrap().text.trim(), "Keep  THIS.\nnext");
    recorder
        .recognition
        .push(Ok(SpeechEvent::Final("remember actual".into())));
    // Wait for the final transcript to clear the partial, then synchronize
    // with the Owner after the durable write. Disk sync has no ASR deadline.
    tokio::time::timeout(Duration::from_secs(2), async {
        while recorder
            .partials()
            .last()
            .is_none_or(|text| !text.is_empty())
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    assert_eq!(status.state, SessionState::Listening);
    assert_eq!(status.grant_owner, None);
    assert_eq!(
        store.load().unwrap().text.trim(),
        "Keep  THIS.\nnext\nactual"
    );
    // Local patch: an idle connection is opened ahead of the first command, so
    // a brain may exist; the memory command itself must never reach it.
    assert!(!io.brain_inputs.lock().unwrap().iter().any(
        |input| matches!(input, BrainInput::Text(text) if text.to_lowercase().contains("remember"))
    ));
    control.stop().await.unwrap();
    // Local patch: speech within 20 s of earlier speech is joined into one
    // request, which would swallow the "dictate:" prefix. Dictate in a fresh
    // session so it is the first utterance in its window.
    let recorder = support::Recorder::listening(false);
    let io = &recorder.io;
    let control = fountaindive::control::start_control(
        cfg_dictate,
        io.clone(),
        recorder.clone(),
        Some(io.clone()),
        ModelBundle {
            speech: recorder.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    control
        .set_execution_mode(ExecutionMode::StepConfirm)
        .await
        .unwrap();
    recorder
        .recognition
        .push(Ok(SpeechEvent::Final("dictate: Hello".into())));
    tokio::time::timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Reviewing {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        control.acquire_grant(GrantOwner::Mcp, None).await.unwrap(),
        Err(GrantOwner::Voice)
    );
    io.confirm(control.status().await.unwrap().review_id.unwrap());
    tokio::time::timeout(Duration::from_secs(2), async {
        while control.status().await.unwrap().state != SessionState::Listening {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(control.status().await.unwrap().grant_owner, None);
    assert_eq!(
        io.applied.lock().unwrap().last().unwrap().1,
        fountaindive::desktop::Primitive::Text("Hello".into())
    );
    control.stop().await.unwrap();
}
