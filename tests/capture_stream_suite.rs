//! Local patch: the capture stream (`FOUNTAINDIVE_CAPTURE_STREAM`) inside the
//! control owner: actions still settle and report, and the stream captures
//! nothing while the owner is idle.
#[path = "control_support.rs"]
pub mod support;

use std::{sync::atomic::Ordering, sync::Arc, time::Duration};

use fountaindive::control::{Action, ControlConfig, ResultMsg, Update};
use support::{Harness, config, envelope};

async fn key(stream: bool) -> (Arc<Harness>, ResultMsg, u64) {
    let io = Arc::new(Harness::default());
    let handle = io
        .start_with_config(ControlConfig {
            capture_stream: stream,
            settle_limit: Duration::from_millis(300),
            ..config()
        })
        .await;
    let before = io.captures.load(Ordering::Relaxed);
    let result = handle
        .submit(
            envelope(&handle.status().await.unwrap()),
            Update::Ready(Action::Key {
                chord: vec!["Down".into()],
            }),
        )
        .await
        .unwrap();
    let used = io.captures.load(Ordering::Relaxed) - before;
    (io, result, used)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_action_settles_on_the_stream_and_the_stream_pauses_when_idle() {
    let (_, off, off_captures) = key(false).await;
    let (io, on, on_captures) = key(true).await;
    eprintln!("MEASURE capture stream in owner: captures for one key step: off {off_captures}, on {on_captures}");
    assert!(matches!(off, ResultMsg::Executed { .. } | ResultMsg::Verified(_)), "{off:?}");
    assert_eq!(
        std::mem::discriminant(&on),
        std::mem::discriminant(&off),
        "the same kind of result with the stream on"
    );
    assert_eq!(io.applied.lock().unwrap().len(), 1);
    // Idle: no task running, nobody speaking. The stream takes nothing.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let idle = io.captures.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(io.captures.load(Ordering::Relaxed), idle);
}
