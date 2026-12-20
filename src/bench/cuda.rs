//! Run one ignored test at a time against the corresponding loopback worker.
//! Only fixture images are used. No desktop backend or input actuator is opened.
use super::*;
use crate::{
    desktop::{PointerState, Rect},
    models::routing::{RoutingConfig, build_models},
};
use futures::TryStreamExt;

fn local_models(motor: &str, verify: &str) -> ModelBundle {
    let config = RoutingConfig::from_toml_str(&format!(
        r#"
        [routing]
        speech = "disabled"
        brain = "disabled"
        motor = "{motor}"
        verify = "{verify}"
        [profiles.dexter]
        adapter = "vla-msgpack"
        [profiles.vlx]
        adapter = "systemone"
    "#
    ))
    .unwrap();
    build_models(&config).unwrap()
}

fn fixture(state: &str, id: u64) -> Observation {
    let file = format!("engine/vlx/tests/fixtures/replace-{state}.png");
    let frame = image::open(file).unwrap().into_rgba8();
    Observation {
        observation_id: id,
        captured_at: tokio::time::Instant::now(),
        bounds: Rect {
            x: 0,
            y: 0,
            width: frame.width(),
            height: frame.height(),
        },
        frame: frame.into(),
        monitors: vec![],
        active_window: None,
        pointer: Some(PointerState {
            point: NormPoint { x: 0.36, y: 0.76 },
            left: false,
            right: false,
            scroll: 0,
        }),
    }
}

#[tokio::test]
#[ignore = "start the Dexter CUDA worker alone on port 8765"]
async fn dexter_cache_round_trip() {
    let models = local_models("dexter", "os");
    let image = fixture("open", 1);
    for _ in 0..5 {
        let first = image.clone();
        let frames = (0..=4).map(move |n| Observation {
            observation_id: n + 1,
            captured_at: first.captured_at + Duration::from_secs_f64(n as f64 / 30.),
            ..first.clone()
        });
        let goal = MotorGoal::Move {
            query: Target::Query("the Close button in the Replace dialog".into()),
        };
        let (result, elapsed, trace) = model_call(async |ctx| {
            models
                .motor
                .run(ctx, goal, stream::iter(frames).boxed())
                .try_collect::<Vec<_>>()
                .await
        })
        .await;
        let events = result.unwrap();
        println!(
            "handshake_ms={:.3} session_ms={:.3}",
            ms(trace.handshake.unwrap()),
            ms(elapsed)
        );
        for (step, event) in trace.steps.iter().zip(&events) {
            let cache = step.cache.expect("worker cache telemetry");
            println!(
                "obs={} old={:?} read={} first={} rtt_ms={:.3} inference_ms={:.3} status={} cache={}",
                step.observation_id,
                step.old_frame_id,
                step.frame_id,
                step.first_frame_id,
                ms(step.elapsed),
                step.inference_ms,
                step.status,
                json!(cache)
            );
            assert!(
                matches!(event, MotorEvent::Samples { observation_id, timed_pointer_states }
                if *observation_id == step.observation_id && timed_pointer_states.len() == 4)
            );
            assert_eq!(step.first_frame_id, step.frame_id + 2);
            assert!(step.inference_ms > 0.);
        }
        assert!(matches!(
            events.last(),
            Some(MotorEvent::Finished {
                status: MotorStatus::Completed
            })
        ));
        assert_eq!(trace.steps.len(), 2);
        for (i, step) in trace.steps.iter().enumerate() {
            assert_eq!(step.frame_id, i as u64 * 4);
            assert_eq!(step.old_frame_id, Some(step.frame_id));
            let cache = step.cache.unwrap();
            assert_eq!((cache.global_hit, cache.fovea_hit), (i == 1, i == 1));
            assert_eq!(
                (cache.frame_hits, cache.frame_misses),
                (Some(1 + i as u64), Some(1 - i as u64))
            );
        }
    }
}

#[tokio::test]
#[ignore = "start the VLX CUDA worker alone on port 8000"]
async fn systemone_dialog_round_trip() {
    let models = local_models("direct", "vlx");
    let before = fixture("open", 1);
    for (state, confirmed) in [("closed", true), ("open", false)] {
        let after = fixture(state, 2);
        for _ in 0..6 {
            let check = Check {
                target_roi: None,
                before: before.clone(),
                after: after.clone(),
                expected_effect: "Did the Replace dialog disappear between the two screenshots?".into(),
                stop_condition: Some("In the second screenshot, is the editor unobstructed with no Replace dialog visible?".into()),
                predicate: None,
            };
            let (result, elapsed, trace) =
                model_call(async |ctx| models.verify.assess(ctx, check).await).await;
            let verdict = result.unwrap();
            let server = trace.server_latency_ms.expect("usage.latency_ms");
            println!(
                "after={state} rtt_ms={:.3} server_ms={server:.3} {verdict:?}",
                ms(elapsed)
            );
            assert!(server > 0.);
            assert!(matches!(
                (verdict, confirmed),
                (Verdict::Confirmed { .. }, true) | (Verdict::Contradicted { .. }, false)
            ));
        }
    }
}
