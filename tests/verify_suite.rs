#[path = "models_motor_fixtures.rs"]
pub mod fixture;

use fountaindive::{
    bench,
    desktop::{
        Capabilities, CaptureRequest, DesktopBackend, DesktopError, InputEvent, Observation,
        Primitive, Receipt, WindowInfo,
    },
    models::{
        Brain, BrainEvent, BrainInput, Check, Ctx, Input, ModelBundle, ModelCapabilities,
        ModelError, NoopDecider, OsPredicate, Output, Pcm, Speech, SpeechEvent, Verdict, motor,
        verify,
    },
};
use futures::{
    FutureExt, StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio_util::sync::CancellationToken;

use base64::{Engine, engine::general_purpose::STANDARD};
use fixture::{ctx, observation, profile};
use serde_json::{Value, json};

fn check(predicate: Option<OsPredicate>) -> Check {
    Check {
        target_roi: None,
        before: observation(31),
        after: observation(32),
        expected_effect: "Did the folder change to Downloads?".into(),
        stop_condition: Some("Is the download complete?".into()),
        predicate,
    }
}

fn window(id: &str, title: &str) -> WindowInfo {
    WindowInfo {
        editable: None,
        id: id.into(),
        title: title.into(),
        app: Some("Files".into()),
        bounds: None,
    }
}

#[tokio::test]
async fn os_predicates_short_circuit_without_network_and_require_real_evidence() {
    for adapter in ["os", "os_then_vlx"] {
        let verifier =
            verify::build(&profile(adapter, Some("http://127.0.0.1:1".into())), None).unwrap();
        let mut focus = check(Some(OsPredicate::FocusChanged));
        focus.before.active_window = Some(window("one", "Files"));
        focus.after.active_window = Some(window("two", "Downloads"));
        assert!(matches!(
            verifier.assess(ctx(), focus.clone()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        focus.after.active_window = focus.before.active_window.clone();
        assert!(matches!(
            verifier.assess(ctx(), focus.clone()).await.unwrap(),
            Verdict::Contradicted { .. }
        ));
        focus.after.active_window.as_mut().unwrap().app = Some("Editor".into());
        assert!(matches!(
            verifier.assess(ctx(), focus.clone()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        focus.predicate = Some(OsPredicate::WindowTitleContains("FILES".into()));
        assert!(matches!(
            verifier.assess(ctx(), focus.clone()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        focus.predicate = Some(OsPredicate::WindowTitleContains("Calculator".into()));
        assert!(matches!(
            verifier.assess(ctx(), focus).await.unwrap(),
            Verdict::Contradicted { .. }
        ));

        for actual_digest in [1234567, 7654321] {
            let clip = check(Some(OsPredicate::ClipboardMatches {
                expected_digest: 1234567,
                actual_digest,
            }));
            let result = verifier.assess(ctx(), clip).await.unwrap();
            assert_eq!(
                matches!(result, Verdict::Confirmed { .. }),
                actual_digest == 1234567
            );
            assert_eq!(
                matches!(result, Verdict::Contradicted { .. }),
                actual_digest != 1234567
            );
            assert!(!format!("{result:?}").contains("1234567"));
        }
    }
    let verifier = verify::build(&profile("os", None), None).unwrap();
    for predicate in [
        None,
        Some(OsPredicate::FocusChanged),
        Some(OsPredicate::WindowTitleContains("".into())),
    ] {
        assert!(matches!(
            verifier.assess(ctx(), check(predicate)).await.unwrap(),
            Verdict::Uncertain { .. }
        ));
    }
}

#[tokio::test]
async fn pixel_change_hashes_only_the_requested_desktop_roi_and_requires_stable_geometry() {
    let roi = fountaindive::desktop::Rect {
        x: -150,
        y: 70,
        width: 101,
        height: 61,
    };
    let verifier = verify::build_with_roi(&profile("os", None), None, roi).unwrap();
    let mut pixels = check(None);
    pixels.target_roi = Some(pixels.before.bounds);
    Arc::make_mut(&mut pixels.after.frame).put_pixel(24, 10, image::Rgba([255; 4]));
    assert!(matches!(
        verifier.assess(ctx(), pixels.clone()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    Arc::make_mut(&mut pixels.after.frame).put_pixel(25, 10, image::Rgba([255; 4]));
    assert!(matches!(
        verifier.assess(ctx(), pixels.clone()).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    pixels.after.bounds.x += 1;
    assert!(matches!(
        verifier.assess(ctx(), pixels).await.unwrap(),
        Verdict::Uncertain { .. }
    ));
}

fn systemone(effect: f64, stop: f64) -> Value {
    json!({
        "answers": {
            "effect":{"type":"noul","noul":effect},
            "stop":{"type":"noul","noul":stop}
        },
        "usage":{"latency_ms":4.125}
    })
}

#[tokio::test]
async fn unchanged_auto_roi_sends_both_full_frames_but_a_changed_target_resolves_locally() {
    for adapter in ["os", "systemone", "os_then_vlx", "cloud-verify"] {
        let responses = match adapter {
            "os" => vec![],
            "cloud-verify" => vec![json!({"verdict":"confirmed","reason":"Folder visible"})],
            _ => vec![systemone(0.95, 0.3)],
        };
        let (url, requests) = fixture::http([responses.clone(), responses].concat()).await;
        let mut config = profile(adapter, Some(url));
        config.model = Some("vision".into());
        let verifier = verify::build(&config, None).unwrap();
        let mut input = check(None);
        input.target_roi = Some(fountaindive::desktop::Rect {
            x: -150,
            y: 70,
            width: 101,
            height: 61,
        });
        // Only a distant 7x12 status indicator changes after the click.
        image::imageops::replace(
            Arc::make_mut(&mut input.after.frame),
            &image::RgbaImage::from_pixel(7, 12, image::Rgba([255; 4])),
            92,
            37,
        );
        let unchanged = verifier.assess(ctx(), input.clone()).await.unwrap();
        if adapter == "os" {
            assert!(matches!(unchanged,Verdict::Uncertain{reason} if reason.contains("outside")));
        } else {
            assert!(matches!(unchanged, Verdict::Confirmed { .. }));
        }
        let expected = [input.before.frame.clone(), input.after.frame.clone()];
        Arc::make_mut(&mut input.after.frame).put_pixel(25, 10, image::Rgba([255; 4]));
        assert!(
            matches!(
                verifier.assess(ctx(), input.clone()).await.unwrap(),
                Verdict::Confirmed { .. }
            ),
            "{adapter}"
        );
        input.after.bounds.x += 1;
        let verdict = verifier.assess(ctx(), input).await.unwrap();
        if adapter == "os" {
            assert!(matches!(verdict, Verdict::Uncertain { .. }));
        } else {
            assert!(matches!(verdict, Verdict::Confirmed { .. }), "{adapter}");
        }
        let requests = requests.await.unwrap();
        if adapter == "os" {
            assert!(requests.is_empty());
            continue;
        }
        assert_eq!(requests.len(), 2);
        let body = &requests[0].body;
        let images = if adapter == "cloud-verify" {
            let content = &body["messages"][0]["content"];
            [
                &content[1]["image_url"]["url"],
                &content[2]["image_url"]["url"],
            ]
        } else {
            assert!(
                requests[0]
                    .headers
                    .starts_with("POST /v1/systemone HTTP/1.1")
            );
            [&body["before"], &body["after"]]
        };
        for (data, frame) in images.into_iter().zip(expected) {
            let png = STANDARD
                .decode(
                    data.as_str()
                        .unwrap()
                        .strip_prefix("data:image/png;base64,")
                        .unwrap(),
                )
                .unwrap();
            assert_eq!(image::load_from_memory(&png).unwrap().to_rgba8(), *frame);
        }
    }
}

#[tokio::test]
async fn aggregate_verifies_the_effective_roi_locally_and_forwards_it_only_when_uncertain() {
    use fountaindive::models::routing::{RoutingConfig, build_models};

    let roi = fountaindive::desktop::Rect {
        x: -150,
        y: 70,
        width: 101,
        height: 61,
    };
    for verify_roi in [None, Some(roi)] {
        let count = if verify_roi.is_some() { 1 } else { 2 };
        let (url, requests) = fixture::http(vec![
            json!({"confirmed":{"reason":"Folder visible"}});
            count
        ])
        .await;
        let mut gateway = profile("aggregate", Some(url));
        gateway.api_key_env = Some("CARGO_PKG_NAME".into());
        let mut config = RoutingConfig {
            verify_roi,
            ..Default::default()
        };
        config.routing.verify = "gateway".into();
        config.profiles.insert("gateway".into(), gateway);
        let verifier = build_models(&config).unwrap().verify;
        let mut input = check(None);
        input.target_roi = Some(if verify_roi.is_some() {
            input.before.bounds
        } else {
            roi
        });
        Arc::make_mut(&mut input.after.frame).put_pixel(24, 10, image::Rgba([255; 4]));
        let first = verifier.assess(ctx(), input.clone()).await.unwrap();
        if verify_roi.is_some() {
            assert!(matches!(first, Verdict::Contradicted { .. }));
        } else {
            assert_eq!(
                first,
                Verdict::Confirmed {
                    reason: "Folder visible".into()
                }
            );
        }
        Arc::make_mut(&mut input.after.frame).put_pixel(25, 10, image::Rgba([255; 4]));
        assert!(matches!(
            verifier.assess(ctx(), input.clone()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        input.after.bounds.x += 1;
        assert_eq!(
            verifier.assess(ctx(), input).await.unwrap(),
            Verdict::Confirmed {
                reason: "Folder visible".into()
            }
        );
        let requests = requests.await.unwrap();
        assert_eq!(requests.len(), count);
        assert!(requests[0].headers.starts_with("POST /verify HTTP/1.1"));
        assert_eq!(requests[0].body["input"]["target_roi"], json!(roi));
    }
}

#[tokio::test]
async fn hybrid_falls_back_to_systemone_with_ordered_screens_and_separate_stop_evidence() {
    let (url, requests) = fixture::http(vec![
        systemone(0.95, 0.25),
        systemone(0.05, 0.91),
        systemone(0.5, 0.5),
    ])
    .await;
    let verifier = verify::build(&profile("os_then_vlx", Some(url)), None).unwrap();
    let mut effect = check(Some(OsPredicate::FocusChanged));
    Arc::make_mut(&mut effect.after.frame).put_pixel(1, 1, image::Rgba([255; 4]));
    let result = verifier.assess(ctx(), effect.clone()).await.unwrap();
    let Verdict::Confirmed { reason } = result else {
        panic!("expected verified effect")
    };
    for value in ["0.95", "0.25", "4.125"] {
        assert!(reason.contains(value));
    }
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Uncertain { .. }
    ));

    let requests = requests.await.unwrap();
    let request = &requests[0];
    assert!(request.headers.starts_with("POST /v1/systemone HTTP/1.1"));
    let body = &request.body;
    assert!(body["state"].is_object());
    assert_eq!(body["questions"]["effect"]["noul"], effect.expected_effect);
    assert_eq!(
        body["questions"]["stop"]["noul"],
        effect.stop_condition.unwrap()
    );
    assert_eq!(body.as_object().unwrap().len(), 4);
    for (field, obs) in [("before", effect.before), ("after", effect.after)] {
        let data = body[field].as_str().unwrap();
        let png = STANDARD
            .decode(data.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        assert_eq!(
            image::load_from_memory(&png).unwrap().into_rgba8(),
            *obs.frame
        );
    }
}

#[tokio::test]
async fn cloud_verifier_requires_a_structured_verdict_and_keeps_clipboard_digests_local() {
    let (url, requests) = fixture::http(vec![
        json!({"choices":[{"message":{"content":r#"{"verdict":"confirmed","reason":"Folder visible"}"#}}]}),
        json!({"verdict":"contradicted","reason":"Still on desktop"}),
        json!({"verdict":"uncertain","reason":"Window is obscured"}),
        json!({"verdict":"probably","reason":"Maybe"}),
    ]).await;
    let mut config = profile("cloud-verify", Some(format!("{url}/v1/chat/completions")));
    config.model = Some("vision".into());
    let verifier = verify::build(&config, Some("test-token")).unwrap();
    let input = check(Some(OsPredicate::ClipboardMatches {
        expected_digest: 123456789123456,
        actual_digest: 123456789123457,
    }));
    assert_eq!(
        verifier.assess(ctx(), input).await.unwrap(),
        Verdict::Confirmed {
            reason: "Folder visible".into()
        }
    );
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Uncertain { .. }
    ));
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await,
        Err(ModelError::Protocol(_))
    ));
    let requests = requests.await.unwrap();
    assert!(
        requests[0]
            .headers
            .to_lowercase()
            .contains("authorization: bearer test-token")
    );
    let body = &requests[0].body;
    assert!(!body.to_string().contains("12345678912345"));
    assert_eq!(body["model"], "vision");
    let content = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 3);
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(content[2]["type"], "image_url");
}

#[tokio::test]
async fn systemone_rejects_invalid_probabilities_and_negative_latency() {
    let mut invalid_latency = systemone(1., 1.);
    invalid_latency["usage"]["latency_ms"] = json!(-5);
    let (url, requests) = fixture::http(vec![
        systemone(1.1, 0.),
        systemone(1., -0.1),
        invalid_latency,
        json!({}),
    ])
    .await;
    let verifier = verify::build(&profile("systemone", Some(format!("{url}/v1"))), None).unwrap();
    for _ in 0..4 {
        assert!(matches!(
            verifier.assess(ctx(), check(None)).await,
            Err(ModelError::Protocol(_))
        ));
    }
    assert_eq!(requests.await.unwrap().len(), 4);
}

#[tokio::test]
async fn cancelled_or_expired_checks_never_publish_even_a_local_confirmation() {
    for adapter in ["systemone", "os", "os_then_vlx", "cloud-verify"] {
        let verifier =
            verify::build(&profile(adapter, Some("http://127.0.0.1:1".into())), None).unwrap();
        let input = check(Some(OsPredicate::ClipboardMatches {
            expected_digest: 3,
            actual_digest: 3,
        }));
        let cancelled = ctx();
        cancelled.cancellation_token.cancel();
        assert!(matches!(
            verifier.assess(cancelled, input.clone()).await,
            Err(ModelError::Cancelled)
        ));
        let mut expired = ctx();
        expired.deadline = tokio::time::Instant::now();
        assert!(matches!(
            verifier.assess(expired, input).await,
            Err(ModelError::DeadlineExceeded)
        ));
    }
}

#[derive(Default)]
struct TestDesktop(AtomicU64);

impl DesktopBackend for TestDesktop {
    fn observe(&self, _: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        async move {
            let id = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            let mut obs = observation(id);
            obs.active_window = Some(window("editor", "Docs"));
            Ok(obs)
        }
        .boxed()
    }
    fn apply(
        &self,
        _: u64,
        _: Primitive,
        _: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        panic!("an offline benchmark cannot actuate the desktop")
    }
    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        stream::empty().boxed()
    }
    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        async { Ok(()) }.boxed()
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            capture: true,
            ..Default::default()
        }
    }
}

struct Disabled;
impl Speech for Disabled {
    fn open(&self, _: Ctx, _: Input<Pcm>) -> Output<SpeechEvent> {
        stream::empty().boxed()
    }
}
impl Brain for Disabled {
    fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
        stream::empty().boxed()
    }
}

fn offline() -> ModelBundle {
    ModelBundle {
        decider: Arc::new(NoopDecider),
        speech: Arc::new(Disabled),
        brain: Arc::new(Disabled),
        motor: motor::build(&profile("direct", None), None).unwrap(),
        verify: verify::build(&profile("os", None), None).unwrap(),
        capabilities: ModelCapabilities::default(),
    }
}

fn read_samples(output: &Path) -> Vec<Value> {
    std::fs::read_to_string(output.join("samples.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn summary(output: &Path) -> Vec<Value> {
    serde_json::from_slice(&std::fs::read(output.join("summary.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn bench_writes_per_call_samples_and_matching_summaries_without_stub_timings() {
    let tmp = tempfile::tempdir().unwrap();
    let output = tmp.path().join("reports");
    let desktop = TestDesktop::default();
    bench::run_benchmarks(&output, &desktop, &offline(), None)
        .await
        .unwrap();
    let samples = read_samples(&output);
    let captures: Vec<_> = samples
        .iter()
        .filter(|s| s["metric"] == "capture")
        .collect();
    assert!(captures.len() > 1);
    assert_eq!(captures.len() as u64, desktop.0.load(Ordering::SeqCst));
    let mut times: Vec<_> = captures
        .iter()
        .map(|s| s["latency_ms"].as_f64().unwrap())
        .collect();
    times.sort_by(f64::total_cmp);
    let summaries = summary(&output);
    let capture = summaries.iter().find(|s| s["metric"] == "capture").unwrap();
    assert_eq!(capture["passed"], times.len());
    let os = summaries
        .iter()
        .find(|s| s["metric"] == "verify_os")
        .unwrap();
    assert_eq!(os["contradicted"], captures.len() - 1);
    assert_eq!(os["confirmed"], 0);
    assert_eq!(os["uncertain"], 0);
    assert_eq!(capture["p50_ms"], times[times.len().div_ceil(2) - 1]);
    assert_eq!(
        capture["p95_ms"],
        times[(times.len() * 95).div_ceil(100) - 1]
    );
    assert!(
        samples
            .iter()
            .any(|s| s["metric"] == "verify_os" && s["latency_ms"].is_number())
    );
    for metric in ["brain_ttft", "vla_step", "grounding", "os_gui_20"] {
        let row = samples.iter().find(|s| s["metric"] == metric).unwrap();
        assert_eq!(row["status"], "skipped");
        assert!(row["latency_ms"].is_null());
    }
    let mut csv = csv::Reader::from_path(output.join("summary.csv")).unwrap();
    assert!(csv.headers().unwrap().iter().any(|h| h == "p95_ms"));
    let records = csv.records().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(records.len(), summaries.len());
}

struct StreamingBrain;

impl Brain for StreamingBrain {
    fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
        stream::iter([
            Ok(BrainEvent::TextDelta(String::new())),
            Ok(BrainEvent::TextDelta("ready".into())),
        ])
        .chain(stream::pending())
        .boxed()
    }
}

#[tokio::test]
async fn bench_measures_real_grounder_error_systemone_usage_and_first_text_without_waiting_for_eof()
{
    let (ground_url, grounding) = fixture::http(vec![
        json!({"point":[0.25,0.2]}),
        json!({"point":[0.5,0.5]}),
        json!({"point":[0.25,0.8]}),
    ])
    .await;
    let (verify_url, verification) = fixture::http(vec![systemone(0.8, 0.1); 3]).await;
    let mut bundle = offline();
    let mut config = profile("openai-grounding", Some(ground_url));
    config.model = Some("LFM3-VL-2B".into());
    bundle.motor = motor::build(&config, None).unwrap();
    bundle.verify = verify::build(&profile("os_then_vlx", Some(verify_url)), None).unwrap();
    bundle.capabilities.visual_verification = true;
    bundle.brain = Arc::new(StreamingBrain);
    let tmp = tempfile::tempdir().unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        bench::run_benchmarks(tmp.path(), &TestDesktop::default(), &bundle, None),
    )
    .await
    .unwrap()
    .unwrap();
    let summaries = summary(tmp.path());
    let ground = summaries
        .iter()
        .find(|s| s["metric"] == "grounding")
        .unwrap();
    assert_eq!(ground["profile"], "LFM3-VL-2B");
    assert_eq!(ground["passed"], 2);
    assert_eq!(ground["failed"], 1);
    assert_eq!(ground["accuracy"], 2. / 3.);
    let samples = read_samples(tmp.path());
    let missed = samples
        .iter()
        .find(|s| s["metric"] == "grounding" && s["status"] == "failed")
        .unwrap();
    assert_eq!(missed["error_px"], 100.);
    let vlx = samples
        .iter()
        .find(|s| s["metric"] == "verify_systemone")
        .unwrap();
    assert_eq!(vlx["server_latency_ms"], 4.125);
    let visual_summary = summaries
        .iter()
        .find(|s| s["metric"] == "verify_systemone")
        .unwrap();
    assert_eq!(visual_summary["server_p50_ms"], 4.125);
    assert_eq!(visual_summary["confirmed"], 3);
    assert!(vlx["latency_ms"].is_number());
    assert!(
        samples
            .iter()
            .any(|s| s["metric"] == "brain_ttft" && s["latency_ms"].is_number())
    );
    assert_eq!(verification.await.unwrap().len(), 3);
    let requests = grounding.await.unwrap();
    let content = &requests[0].body["messages"][0]["content"];
    let data = content[1]["image_url"]["url"].as_str().unwrap();
    let png = STANDARD
        .decode(data.strip_prefix("data:image/png;base64,").unwrap())
        .unwrap();
    let frame = image::load_from_memory(&png).unwrap().into_rgba8();
    assert_eq!(frame.get_pixel(25, 10).0, [255, 0, 255, 255]);
}

#[tokio::test]
async fn vla_bench_separates_handshake_wire_step_and_server_cache_evidence() {
    use fixture::ws;
    let desktop = Arc::new(TestDesktop::default());
    let captures = desktop.clone();
    let (tcp, url) = ws::listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, sid) = ws::begin(tcp).await;
        let count_at_handshake = captures.0.load(Ordering::SeqCst);
        for id in 0..20 {
            let obs = ws::ack(&mut socket, &sid).await;
            assert_eq!(obs["frame_id"], id);
            if obs["request"] == true {
                let mut packet = ws::actions(&obs, "none");
                if id != 16 {
                    packet["old_frame_id"] = json!(if id < 6 { id } else { id - 6 });
                    packet["cache"] = json!({
                        "global_hit":id == 4 || id == 8,
                        "fovea_hit":id == 4 || id == 12,
                        "frame_hits":if id == 0 { 1 } else { 2 },
                        "frame_misses":if id == 0 { 1 } else { 0 },
                    });
                }
                ws::send(&mut socket, packet).await;
            }
        }
        ws::end(&mut socket, &sid).await;
        count_at_handshake
    });
    let mut bundle = offline();
    bundle.motor = motor::build(&profile("vla-msgpack", Some(url)), None).unwrap();
    bundle.capabilities.continuous_motor = true;
    let tmp = tempfile::tempdir().unwrap();
    bench::run_benchmarks(tmp.path(), &*desktop, &bundle, None)
        .await
        .unwrap();
    let samples = read_samples(tmp.path());
    let steps: Vec<_> = samples
        .iter()
        .filter(|s| s["metric"] == "vla_step")
        .collect();
    assert_eq!(steps.len(), 5);
    assert!(
        samples
            .iter()
            .any(|s| s["metric"] == "vla_handshake" && s["latency_ms"].is_number())
    );
    for (step, cache) in steps
        .iter()
        .zip(["cold", "exact", "global_only", "fovea_only"])
    {
        assert_eq!(step["cache"], cache);
        assert_eq!(step["inference_ms"], 12.5);
        assert!(step["latency_ms"].is_number());
    }
    assert_eq!(steps[1]["observation_id"], 5);
    assert_eq!(
        steps[1]["worker_cache"],
        json!({
            "frame_hits":2, "frame_misses":0, "global_hit":true, "fovea_hit":true
        })
    );
    assert_eq!(steps[2]["old_frame_id"], 2);
    assert!(steps[4]["old_frame_id"].is_null());
    assert!(steps[4]["cache"].is_null());
    let summary = summary(tmp.path());
    assert!(
        summary
            .iter()
            .any(|s| s["metric"] == "vla_step" && s["cache"] == "exact" && s["p95_ms"].is_number())
    );
    assert!(
        server.await.unwrap() < 20,
        "VLA should begin while captures are still arriving"
    );
}

#[tokio::test]
async fn named_grounder_comparison_reuses_a_real_frame_and_keeps_results_separate() {
    let (a_url, a_requests) = fixture::http(vec![json!({"point":[0.0,0.5]})]).await;
    let (b_url, b_requests) = fixture::http(vec![json!({"point":[0.01,0.5]})]).await;
    let a = motor::build(&profile("openai-grounding", Some(a_url)), None).unwrap();
    let b = motor::build(&profile("openai-grounding", Some(b_url)), None).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let options = bench::BenchOptions {
        grounders: &[("one", &*a), ("two", &*b)],
        targets: &[bench::GroundingCase {
            query: "Left edge".into(),
            expected: fountaindive::desktop::NormPoint { x: 0., y: 0.5 },
            tolerance_px: 1.,
        }],
    };
    bench::run_benchmarks_with(
        tmp.path(),
        &TestDesktop::default(),
        &offline(),
        None,
        options,
    )
    .await
    .unwrap();
    let a_request = &a_requests.await.unwrap()[0].body;
    let b_request = &b_requests.await.unwrap()[0].body;
    assert_eq!(a_request["messages"], b_request["messages"]);
    let rows = summary(tmp.path());
    let first = rows.iter().find(|s| s["profile"] == "one").unwrap();
    assert_eq!(first["accuracy"], 1.);
    let second = rows.iter().find(|s| s["profile"] == "two").unwrap();
    assert_eq!(second["accuracy"], 0.);
    assert_eq!(second["mean_error_px"], 2.);
}

#[tokio::test]
async fn invalid_ground_truth_is_rejected_before_capturing_or_writing_reports() {
    let tmp = tempfile::tempdir().unwrap();
    let desktop = TestDesktop::default();
    let bad = bench::GroundingCase {
        query: "Line".into(),
        expected: fountaindive::desktop::NormPoint { x: 1., y: 0.2 },
        tolerance_px: f64::NAN,
    };
    let options = bench::BenchOptions {
        targets: &[bad],
        ..Default::default()
    };
    let result = bench::run_benchmarks_with(tmp.path(), &desktop, &offline(), None, options).await;
    assert!(matches!(
        result,
        Err(bench::BenchError::Model(ModelError::Config(_)))
    ));
    assert_eq!(desktop.0.load(Ordering::SeqCst), 0);
    assert!(!tmp.path().join("summary.csv").exists());
}

#[tokio::test]
async fn protocol_errors_are_counted_but_cannot_supply_a_latency_or_an_accuracy() {
    let (url, server) = fixture::http(vec![json!({"choices":[]}); 3]).await;
    let mut bundle = offline();
    bundle.motor = motor::build(&profile("openai-grounding", Some(url)), None).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    bench::run_benchmarks(tmp.path(), &TestDesktop::default(), &bundle, None)
        .await
        .unwrap();
    server.await.unwrap();
    let rows = summary(tmp.path());
    let result = rows.iter().find(|s| s["metric"] == "grounding").unwrap();
    assert_eq!(result["failed"], 3);
    assert_eq!(result["count"], 0);
    assert!(result["p50_ms"].is_null() && result["accuracy"].is_null());
}

#[tokio::test]
async fn cancelling_systemone_while_waiting_for_a_response_stops_the_request() {
    use tokio::{
        net::TcpListener,
        time::{Duration, timeout},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1/systemone", listener.local_addr().unwrap());
    let verifier = verify::build(&profile("systemone", Some(endpoint)), None).unwrap();
    let context = ctx();
    let cancel = context.cancellation_token.clone();
    let task = tokio::spawn(verifier.assess(context, check(None)));
    let (mut socket, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let request = fixture::request(&mut socket).await;
    assert!(request.headers.starts_with("POST /v1/systemone HTTP/1.1"));
    cancel.cancel();
    assert!(matches!(
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap(),
        Err(ModelError::Cancelled)
    ));
}

#[test]
fn frame_gate_compares_against_the_acknowledged_scene() {
    use fountaindive::{
        desktop::{MonitorInfo, Rect},
        frame::{FrameGate, FrameReason},
    };
    let mut gate = FrameGate::default();
    let mut first = observation(1);
    first.bounds = Rect {
        x: -400,
        y: 20,
        width: 1024,
        height: 640,
    };
    first.frame = Arc::new(image::RgbaImage::new(512, 320));
    first.active_window = Some(window("1", "old"));
    assert_eq!(gate.observe(&first).reason, FrameReason::Initial);
    gate.mark_sent(1);
    let mut next = first.clone();
    next.observation_id = 2;
    Arc::make_mut(&mut next.frame).put_pixel(21, 11, image::Rgba([255; 4]));
    let changed = gate.observe(&next);
    assert_eq!(changed.reason, FrameReason::ContentChanged);
    assert!(changed.send_frame);
    assert_eq!(
        changed.dirty_rect,
        Some(Rect {
            x: -360,
            y: 40,
            width: 4,
            height: 4
        })
    );
    assert_eq!(gate.observe(&next), changed);
    let same = gate.observe(&first);
    assert_eq!(same.reason, FrameReason::Unchanged);
    assert!(!same.send_frame);
    assert_eq!(same.dirty_rect, None);
    next.frame = first.frame.clone();
    next.active_window = Some(window("2", "new"));
    let focus = gate.observe(&next);
    assert_eq!(focus.reason, FrameReason::FocusChanged);
    assert!(focus.os_delta.focus_changed && focus.os_delta.title_changed);
    assert_eq!(focus.dirty_rect, None);
    gate.mark_sent(2);
    next.monitors.push(MonitorInfo {
        id: "left".into(),
        bounds: next.bounds,
        scale_factor: 1.,
        primary: true,
        work_area: None,
    });
    assert_eq!(gate.observe(&next).reason, FrameReason::MonitorChanged);
    next.monitors.clear();
    next.bounds.x += 1;
    assert_eq!(gate.observe(&next).reason, FrameReason::GeometryChanged);
}

#[tokio::test]
async fn cloud_roi_resolves_caret_jitter_and_transitions_locally() {
    use fountaindive::frame::{FrameGate, RoiComparison};
    let mut input = check(None);
    let roi = input.before.bounds;
    let gate = FrameGate::default();
    let mut config = profile("cloud-verify", Some("http://127.0.0.1:1/v1".into()));
    config.model = Some("vision".into());
    let verifier = verify::build_with_roi(&config, None, roi).unwrap();
    let compare = |c: &Check| gate.compare_roi(&c.before, &c.after, roi);
    for p in Arc::make_mut(&mut input.after.frame).pixels_mut() {
        p[0] += 2;
    }
    assert_eq!(compare(&input), RoiComparison::Unchanged);
    for y in 10..26 {
        Arc::make_mut(&mut input.after.frame).put_pixel(10, y, image::Rgba([255; 4]));
    }
    assert_eq!(compare(&input), RoiComparison::CursorFlickerOnly);
    assert!(matches!(
        verifier.assess(ctx(), input.clone()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    for x in 11..35 {
        Arc::make_mut(&mut input.after.frame).put_pixel(x, 12, image::Rgba([255; 4]));
    }
    assert_eq!(compare(&input), RoiComparison::MeaningfulChange);
    assert!(matches!(
        verifier.assess(ctx(), input.clone()).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    input.predicate = Some(OsPredicate::ClipboardMatches {
        expected_digest: 1,
        actual_digest: 2,
    });
    assert!(matches!(
        verifier.assess(ctx(), input.clone()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert_eq!(
        gate.compare_roi(
            &input.before,
            &input.after,
            fountaindive::desktop::Rect {
                x: roi.x - 1,
                ..roi
            }
        ),
        RoiComparison::Inconclusive
    );
    input.after.frame = Arc::new(image::RgbaImage::new(100, 50));
    assert_eq!(compare(&input), RoiComparison::Inconclusive);
}

#[test]
fn dirty_bounds_cover_the_source_bin_on_a_scaled_capture() {
    use fountaindive::frame::{FrameGate, FrameSignature};
    let mut obs = observation(1);
    obs.bounds.width = 600;
    obs.bounds.height = 320;
    obs.frame = Arc::new(image::RgbaImage::new(300, 160));
    let mut gate = FrameGate::default();
    gate.observe(&obs);
    gate.mark_sent(1);
    obs.observation_id = 2;
    Arc::make_mut(&mut obs.frame).put_pixel(3, 0, image::Rgba([255; 4]));
    let signature = FrameSignature::new(&obs.frame);
    assert_eq!(signature.luma[3], 255);
    assert_eq!(
        signature.digest,
        xxhash_rust::xxh3::xxh3_64(signature.luma.as_slice())
    );
    let dirty = gate.observe(&obs).dirty_rect.unwrap();
    assert_eq!((dirty.x, dirty.width), (-194, 2));
}

#[tokio::test]
async fn decider_backends_bound_history_validate_indices_and_fail_closed_on_risk() {
    use fountaindive::{
        control::{Action, Update},
        models::{
            AddressabilityVerdict, RerankInput, RerankVerdict, RiskEscalation, RiskInput, decider,
        },
    };
    for (adapter, path) in [
        ("sglang-omni", "/v1/chat/completions"),
        ("ollama", "/api/chat"),
        ("vlx", "/v1/decider"),
    ] {
        let replies = [
            json!({"verdict":"command"}),
            json!({"verdict":"selected","index":2}),
            json!({"verdict":"uncertain"}),
        ];
        let (url, requests) = fixture::http(
            replies
                .into_iter()
                .map(|reply| match adapter {
                    "ollama" => json!({"message":{"content":reply.to_string()}}),
                    "sglang-omni" => json!({"choices":[{"message":{"content":reply.to_string()}}]}),
                    _ => reply,
                })
                .collect(),
        )
        .await;
        let mut cfg = profile(adapter, Some(url));
        cfg.model = Some("short".into());
        let remote = decider::build(&cfg, None).unwrap();
        let mut lines = vec!["discard".into(); 4];
        lines.extend(vec!["界".repeat(300); 8]);
        assert_eq!(
            remote
                .addressability_with_context(ctx(), "that one?".into(), lines)
                .await
                .unwrap(),
            AddressabilityVerdict::Command
        );
        let input = RerankInput {
            query: "item".into(),
            candidates: vec!["A".into(), "B".into()],
            frame: Some(observation(1).frame),
        };
        assert_eq!(
            remote.rerank_candidates(ctx(), input).await.unwrap(),
            RerankVerdict::Uncertain
        );
        assert_eq!(
            remote
                .risk_escalation(
                    ctx(),
                    RiskInput {
                        update: Update::Ready(Action::Stop),
                        frame: None
                    }
                )
                .await
                .unwrap(),
            RiskEscalation::Review
        );
        let req = requests.await.unwrap();
        assert!(req[0].headers.starts_with(&format!("POST {path} HTTP")));
        let body = req[0].body.to_string();
        assert!(!body.contains("discard"));
        assert_eq!(body.matches('界').count(), 2000);
        assert!(!body.contains("base64,"));
        let image = &req[1].body;
        match adapter {
            "ollama" => {
                assert_eq!(image["format"], "json");
                assert!(
                    image["messages"][0]["images"][0]
                        .as_str()
                        .unwrap()
                        .starts_with("iVBOR")
                );
            }
            "vlx" => assert_eq!(image["images"].as_array().unwrap().len(), 1),
            _ => assert_eq!(image["messages"][0]["content"][1]["type"], "image_url"),
        }
    }
}

#[tokio::test]
async fn injected_decider_receives_frames_only_after_local_evidence_runs_out() {
    use fountaindive::models::LocalDecider;
    let verifier = verify::build_with_decider(Arc::new(LocalDecider::default()), None);
    let input = check(Some(OsPredicate::ClipboardMatches {
        expected_digest: 1,
        actual_digest: 1,
    }));
    assert!(matches!(
        verifier.assess(ctx(), input).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    assert!(matches!(
        verifier.assess(ctx(), check(None)).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
}

#[tokio::test]
async fn composite_decider_only_sends_ambiguous_evidence_and_never_relaxes_review() {
    use fountaindive::{
        control::{Action, Update},
        models::{
            RerankInput, RerankVerdict, RiskEscalation, RiskInput, VerifyFramesInput, decider,
        },
    };
    let (url, requests) = fixture::http(vec![
        json!({"verdict":"selected","index":1}),
        systemone(0.8, 0.1),
        json!({"verdict":"allow"}),
    ])
    .await;
    let cfg = profile("systemone", Some(format!("{url}/v1/systemone")));
    let d = decider::composite::build(&cfg, None, vec![]).unwrap();
    let risk = |text: &str| RiskInput {
        update: Update::Ready(Action::Text(text.into())),
        frame: None,
    };
    // Local patch: typed text is never risky by itself; a click on a deleting
    // label is, and the local decider answers it without asking the model.
    let delete_click = RiskInput {
        update: Update::Ready(Action::Click {
            target: fountaindive::models::Target::Query("delete all".into()),
            button: fountaindive::desktop::MouseButton::Left,
            count: 1,
        }),
        frame: None,
    };
    assert_eq!(
        d.risk_escalation(ctx(), delete_click).await.unwrap(),
        RiskEscalation::Review
    );
    let mut list = RerankInput {
        query: "Open".into(),
        candidates: vec!["Open".into(), "Open file".into()],
        frame: None,
    };
    assert_eq!(
        d.rerank_candidates(ctx(), list.clone()).await.unwrap(),
        RerankVerdict::Selected { index: 0 }
    );
    list.query = "first document".into();
    assert_eq!(
        d.rerank_candidates(ctx(), list).await.unwrap(),
        RerankVerdict::Selected { index: 1 }
    );
    let mut pair = VerifyFramesInput {
        before: observation(1).frame,
        after: observation(2).frame,
        expected_effect: "changed".into(),
        stop_condition: None,
    };
    assert!(matches!(
        d.verify_frames(ctx(), pair.clone()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    Arc::make_mut(&mut pair.after).put_pixel(3, 2, image::Rgba([250; 4]));
    assert!(matches!(
        d.verify_frames(ctx(), pair).await.unwrap(),
        Verdict::Confirmed { .. }
    ));
    assert_eq!(
        d.risk_escalation(ctx(), risk("hello")).await.unwrap(),
        RiskEscalation::Allow
    );
    let requests = requests.await.unwrap();
    assert_eq!(requests[0].body["mode"], "rerank");
    assert!(requests[1].headers.starts_with("POST /v1/systemone "));
    assert_eq!(requests[2].body["mode"], "risk_escalation");
    assert_eq!(
        d.risk_escalation(ctx(), risk("hello")).await.unwrap(),
        RiskEscalation::Review
    );
}

#[tokio::test]
async fn paid_decider_rejects_exhausted_budget_cancellation_and_oversized_input_before_connecting()
{
    use fountaindive::models::{BudgetGuard, decider};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let d = decider::build(
        &profile(
            "openai-compat",
            Some(format!("http://{}", listener.local_addr().unwrap())),
        ),
        Some("token"),
    )
    .unwrap();
    let mut exhausted = ctx();
    exhausted.budget = Some(BudgetGuard::new(|| true));
    assert!(matches!(
        d.addressability(exhausted, "hello".into()).await,
        Err(ModelError::Unavailable(_))
    ));
    let cancelled = ctx();
    cancelled.cancellation_token.cancel();
    assert!(matches!(
        d.addressability(cancelled, "hello".into()).await,
        Err(ModelError::Cancelled)
    ));
    assert!(matches!(
        d.addressability(ctx(), "a".repeat(4001)).await,
        Err(ModelError::Config(_))
    ));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}
