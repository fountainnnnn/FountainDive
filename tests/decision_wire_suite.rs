#[path = "models_motor_fixtures.rs"]
pub mod fixture;

use std::{sync::Arc, time::Duration};

use fountaindive::{
    config::{AppConfig, EnvFileStore},
    control::{Action, Update},
    desktop::MouseButton,
    models::{
        AddressabilityVerdict, Catalog, ModelBundle, ModelError, MotorEvent, MotorGoal,
        RerankInput, RerankVerdict, RiskEscalation, RiskInput, RoutePlan, SessionMeter, Target,
        Verdict, VerifyFramesInput, decider,
    },
};
use fixture::{ctx, observation, profile};
use futures::{StreamExt, TryStreamExt, stream};
use serde_json::json;
use tokio::{io::AsyncWriteExt, net::TcpListener, time::Instant};

fn routes(
    endpoint: &str,
    provider: &str,
    extra_routes: &str,
    meter: Option<SessionMeter>,
) -> Result<ModelBundle, ModelError> {
    let app = AppConfig::from_toml_str(&format!(
        "version=1\n[providers.check]\nendpoint='{endpoint}'\napi_key_env='CARGO_PKG_NAME'\n{provider}\n[routing]\ndecide='check'\n{extra_routes}"
    ))?;
    let dir = tempfile::tempdir().unwrap();
    let store = EnvFileStore::new(dir.path().join("keys"));
    RoutePlan::resolve(&app, &Catalog::builtin())?.bind(&app, &store, meter)
}

fn pair() -> VerifyFramesInput {
    let before = observation(1).frame;
    let mut after = before.clone();
    Arc::make_mut(&mut after).put_pixel(96, 46, image::Rgba([255; 4]));
    VerifyFramesInput {
        before,
        after,
        expected_effect: "Build status changed".into(),
        stop_condition: Some("Build finished".into()),
    }
}

fn candidates() -> RerankInput {
    RerankInput {
        query: "current workspace".into(),
        candidates: vec!["First".into(), "Second".into()],
        frame: Some(observation(1).frame),
    }
}

fn click(query: &str) -> RiskInput {
    RiskInput {
        update: Update::Ready(Action::Click {
            target: Target::Query(query.into()),
            button: MouseButton::Left,
            count: 1,
        }),
        frame: None,
    }
}

#[tokio::test]
async fn opencode_jev_keeps_prefix_and_named_text_without_uploading_frames() {
    for (base, path, model) in [
        (
            "/inference/go/systemone/v1/",
            "/inference/go/systemone/v1/systemone",
            "jev-1.14",
        ),
        (
            "/inference/systemone/v1/systemone",
            "/inference/systemone/v1/systemone",
            "jev-1.13-free",
        ),
        ("/zen/v1", "/zen/v1/systemone", "jev-1.13-free"),
    ] {
        let (url,requests) = fixture::http(vec![
            json!({"model":model,"answers":{"command":{"type":"noul","noul":0.99}},
                "usage":{"input_tokens":354,"output_tokens":61,"cost":0,"opencode":{"billing_source":"go"}}}),
            json!({"model":model,"answers":{"review":{"type":"noul","noul":0.23}}}),
        ]).await;
        let d = routes(
            &format!("{url}{base}"),
            &format!("kind='opencode'\nmodel='{model}'"),
            "",
            None,
        )
        .unwrap()
        .decider;
        assert_eq!(
            d.addressability_with_context(ctx(), "that one?".into(), vec!["file menu".into()])
                .await
                .unwrap(),
            AddressabilityVerdict::Command
        );
        let risk = RiskInput {
            update: Update::Ready(Action::Text("hello".into())),
            frame: Some(observation(1).frame),
        };
        assert_eq!(
            d.risk_escalation(ctx(), risk).await.unwrap(),
            RiskEscalation::Review
        );
        assert_eq!(
            d.rerank_candidates(ctx(), candidates()).await.unwrap(),
            RerankVerdict::Uncertain
        );
        assert!(matches!(
            d.verify_frames(ctx(), pair()).await,
            Err(ModelError::Config(_))
        ));
        let captured = requests.await.unwrap();
        for request in &captured {
            assert!(request.headers.starts_with(&format!("POST {path} HTTP")));
            assert!(
                request
                    .headers
                    .to_lowercase()
                    .contains("authorization: bearer fountaindive")
            );
            assert_eq!(request.body["model"], model);
            assert!(request.body.get("images").is_none());
            assert!(request.body.get("mode").is_none());
        }
        assert_eq!(
            captured[0].body["state"],
            json!({"transcript":"that one?","recent_lines":["file menu"]})
        );
        assert_eq!(captured[0].body["questions"]["command"]["type"], "noul");
        assert_eq!(captured[1].body["questions"]["review"]["type"], "noul");
    }
}

#[tokio::test]
async fn systemone_uses_ordered_images_and_typed_questions_without_guessing_candidates() {
    let (url,requests)=fixture::http(vec![
        json!({"answers":{"effect":{"type":"noul","noul":0.9},"stop":{"type":"noul","noul":0.1}}}),
        json!({"answers":{"candidate":{"type":"choice","choice":"candidate_1","confidence":1,"probabilities":{"candidate_0":0,"candidate_1":1}}}}),
        json!({"answers":{"candidate":{"type":"choice","choice":"candidate_2","confidence":1}}}),
        json!({"answers":{"candidate":{"type":"choice","choice":"candidate_1","confidence":0.5}}}),
        json!({"answers":{"candidate":{"type":"choice","choice":"candidate_1","confidence":1,"probabilities":{"candidate_0":1,"candidate_1":1}}}}),
        json!({"answers":{"candidate":{"type":"score","score":0.23,"confidence":0.54,"probabilities":{"0":0.77,"1":0.23}}}}),
        json!({"answers":{"command":{"type":"noul","noul":1.1}}}),
        json!({"answers":{"review":{"type":"noul","noul":-0.2}}}),
    ]).await;
    let d = routes(
        &url,
        "kind='seppia'\nprotocol='systemone'\nmodel='local'",
        "",
        None,
    )
    .unwrap()
    .decider;
    let result = d.verify_frames(ctx(), pair()).await.unwrap();
    assert!(
        matches!(result,Verdict::Confirmed{reason} if reason.contains("0.9") && reason.contains("0.1"))
    );
    assert_eq!(
        d.rerank_candidates(ctx(), candidates()).await.unwrap(),
        RerankVerdict::Selected { index: 1 }
    );
    for _ in 0..3 {
        assert_eq!(
            d.rerank_candidates(ctx(), candidates()).await.unwrap(),
            RerankVerdict::Uncertain
        );
    }
    let mut one = candidates();
    one.candidates.pop();
    assert_eq!(
        d.rerank_candidates(ctx(), one).await.unwrap(),
        RerankVerdict::Uncertain
    );
    assert!(matches!(
        d.addressability(ctx(), "that one?".into()).await,
        Err(ModelError::Protocol(_))
    ));
    assert_eq!(
        d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
        RiskEscalation::Review
    );
    let requests = requests.await.unwrap();
    assert!(requests[0].headers.starts_with("POST /v1/systemone HTTP"));
    let body = &requests[0].body;
    assert_eq!(body["state"]["stop_condition"], "Build finished");
    assert_eq!(body["questions"]["effect"]["type"], "noul");
    assert_eq!(body["questions"]["stop"]["type"], "noul");
    assert_eq!(body["images"].as_array().unwrap().len(), 2);
    assert_eq!(body["images"][0], requests[1].body["images"][0]);
    assert_ne!(body["images"][0], body["images"][1]);
    assert!(
        body["images"][0]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    let choice = &requests[1].body["questions"]["candidate"];
    assert_eq!(choice["type"], "choice");
    assert_eq!(
        choice["criteria"],
        json!({"candidate_0":"First","candidate_1":"Second"})
    );
    let score = &requests[5].body["questions"]["candidate"];
    assert_eq!(score["type"], "score");
    assert_eq!(score["criteria"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn openai_decisions_matches_names_across_reordered_arrays_and_rejects_duplicates() {
    let (url,requests)=fixture::http(vec![
        json!({"answers":[{"name":"command","type":"predicate","probability":0.5}]}),
        json!({"answers":[{"name":"review","type":"predicate","probability":0.2}]}),
        json!({"answers":[{"name":"stop","type":"predicate","probability":0.99},{"name":"effect","type":"predicate","probability":0.05}]}),
        json!({"answers":[{"name":"candidate","type":"choice","choice":"candidate_0","confidence":0.91,
            "probabilities":[{"value":"candidate_1","probability":0.09},{"value":"candidate_0","probability":0.91}]}]}),
        json!({"answers":[{"name":"candidate","type":"score","score":0.92}]}),
        json!({"answers":[{"name":"review","type":"predicate","probability":1},{"name":"review","type":"predicate","probability":0}]}),
        json!({"answers":[{"name":"review","type":"refusal"}]}),
    ]).await;
    let d = routes(
        &format!("{url}/proxy/v1/decisions/"),
        "kind='openai-decisions'\nmodel='gpt-6-luna'",
        "",
        None,
    )
    .unwrap()
    .decider;
    assert_eq!(
        d.addressability(ctx(), "that one?".into()).await.unwrap(),
        AddressabilityVerdict::Uncertain
    );
    assert_eq!(
        d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
        RiskEscalation::Allow
    );
    assert!(matches!(
        d.verify_frames(ctx(), pair()).await.unwrap(),
        Verdict::Contradicted { .. }
    ));
    assert_eq!(
        d.rerank_candidates(ctx(), candidates()).await.unwrap(),
        RerankVerdict::Selected { index: 0 }
    );
    let mut one = candidates();
    one.candidates.pop();
    assert_eq!(
        d.rerank_candidates(ctx(), one).await.unwrap(),
        RerankVerdict::Selected { index: 0 }
    );
    for _ in 0..2 {
        assert_eq!(
            d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
            RiskEscalation::Review
        );
    }
    let requests = requests.await.unwrap();
    assert!(
        requests[0]
            .headers
            .starts_with("POST /proxy/v1/decisions HTTP")
    );
    assert_eq!(requests[0].body["questions"][0]["type"], "predicate");
    assert_eq!(requests[1].body["questions"][0]["name"], "review");
    let body = &requests[2].body;
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(body["questions"][0]["name"], "effect");
    assert_eq!(body["questions"][1]["name"], "stop");
    let content = &body["input"][0]["content"];
    assert_eq!(content[0]["type"], "input_text");
    assert_eq!(content[1]["type"], "input_image");
    assert_eq!(content[2]["type"], "input_image");
    assert_ne!(content[1]["image_url"], content[2]["image_url"]);
    assert_eq!(
        requests[3].body["questions"][0]["choices"][1],
        json!({"value":"candidate_1","description":"Second"})
    );
    assert_eq!(
        requests[4].body["questions"][0]["levels"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn implicit_systemone_keeps_both_legacy_endpoints() {
    for kind in ["vlx", "os_then_vlx", "systemone"] {
        let (url,requests)=fixture::http(vec![
            json!({"verdict":"allow","reason":"Only navigating"}),
            json!({"answers":{"effect":{"type":"noul","noul":0.8},"stop":{"type":"noul","noul":0.1}},"usage":{"latency_ms":2}})
        ]).await;
        let d = routes(
            &format!("{url}/v1/systemone"),
            &format!("kind='{kind}'"),
            "",
            None,
        )
        .unwrap()
        .decider;
        assert_eq!(
            d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
            RiskEscalation::Allow
        );
        assert!(matches!(
            d.verify_frames(ctx(), pair()).await.unwrap(),
            Verdict::Confirmed { .. }
        ));
        let requests = requests.await.unwrap();
        assert!(requests[0].headers.starts_with("POST /v1/decider HTTP"));
        assert_eq!(requests[0].body["mode"], "risk_escalation");
        assert!(requests[1].headers.starts_with("POST /v1/systemone HTTP"));
        assert_eq!(
            requests[1].body["questions"]["effect"]["noul"],
            "Build status changed"
        );
        assert!(requests[1].body.get("images").is_none());
    }
}

#[tokio::test]
async fn generative_routes_accept_rationales_and_use_their_own_image_and_auth_format() {
    let verdict = r#"{"verdict":"allow","reason":"Only navigating"}"#;
    let chat = json!({"choices":[{"message":{"content":verdict}}]});
    for (kind, base, path, reply) in [
        ("sglang-omni", "/v1", "/v1/chat/completions", chat.clone()),
        ("deepseek-chat", "", "/chat/completions", chat),
        (
            "ollama",
            "/api/",
            "/api/chat",
            json!({"message":{"content":verdict}}),
        ),
        (
            "anthropic",
            "/v1",
            "/v1/messages",
            json!({"content":[{"type":"text","text":verdict}]}),
        ),
        (
            "openai-responses",
            "/v1",
            "/v1/responses",
            json!({"status":"completed","output":[
            {"type":"reasoning"},{"type":"message","content":[{"type":"output_text","text":verdict}]}]}),
        ),
        (
            "gemini-http",
            "/v1beta",
            "/v1beta/models/local:generateContent",
            json!({"candidates":[{"content":{"parts":[{"thought":true,"text":"reasoning"},{"text":verdict}]}}]}),
        ),
    ] {
        let (url, requests) = fixture::http(vec![reply]).await;
        let models = routes(
            &format!("{url}{base}"),
            &format!("kind='{kind}'\nmodel='local'"),
            "",
            None,
        )
        .unwrap();
        let risk = RiskInput {
            frame: Some(pair().after),
            ..click("Downloads")
        };
        assert_eq!(
            models.decider.risk_escalation(ctx(), risk).await.unwrap(),
            RiskEscalation::Allow,
            "{kind}"
        );
        let request = &requests.await.unwrap()[0];
        assert!(
            request.headers.starts_with(&format!("POST {path} HTTP")),
            "{kind}"
        );
        let headers = request.headers.to_lowercase();
        let auth = match kind {
            "anthropic" => "x-api-key: fountaindive",
            "gemini-http" => "x-goog-api-key: fountaindive",
            _ => "authorization: bearer fountaindive",
        };
        assert!(headers.contains(auth));
        let body = &request.body;
        let image = match kind {
            "anthropic" => {
                assert!(headers.contains("anthropic-version: 2023-06-01"));
                &body["messages"][0]["content"][1]["source"]["data"]
            }
            "gemini-http" => &body["contents"][0]["parts"][1]["inlineData"]["data"],
            "openai-responses" => &body["input"][0]["content"][1]["image_url"],
            "ollama" => &body["messages"][0]["images"][0],
            _ => {
                if kind == "deepseek-chat" {
                    assert_eq!(body["thinking"]["type"], "disabled");
                    assert!(body.get("chat_template_kwargs").is_none());
                } else {
                    assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
                }
                &body["messages"][0]["content"][1]["image_url"]["url"]
            }
        };
        let prefix = if matches!(kind, "gemini-http" | "anthropic" | "ollama") {
            "iVBOR"
        } else {
            "data:image/png;base64,iVBOR"
        };
        assert!(image.as_str().unwrap().starts_with(prefix), "{kind}");
    }
}

#[tokio::test]
async fn decision_and_grounding_share_the_cap_and_chat_settings() {
    let (url,requests)=fixture::http(vec![
        json!({"choices":[{"message":{"content":"{\"verdict\":\"ignore\"}"}}],"usage":{"prompt_tokens":2}}),
        json!({"choices":[{"message":{"content":"{\"point\":[0.3,0.5]}"}}],"usage":{"prompt_tokens":2}}),
    ]).await;
    let meter = SessionMeter::new(Some(10));
    let bundle = routes(
        &url,
        "kind='openai-compat'\nmodel='gpt-4o'\nthinking=false\ncache={ id_slot=3 }",
        "motor='check'",
        Some(meter.clone()),
    )
    .unwrap();
    assert_eq!(
        bundle
            .decider
            .addressability(ctx(), "that one?".into())
            .await
            .unwrap(),
        AddressabilityVerdict::Ignore
    );
    assert_eq!(meter.known_micro_usd(), 5);
    let mut run = bundle.motor.run(
        ctx(),
        MotorGoal::Locate {
            query: Target::Query("Downloads".into()),
        },
        stream::iter([observation(1)]).boxed(),
    );
    assert!(matches!(
        run.try_next().await.unwrap(),
        Some(MotorEvent::Target { .. })
    ));
    assert_eq!(meter.known_micro_usd(), 10);
    assert!(
        matches!(bundle.decider.addressability(ctx(),"that one?".into()).await,Err(ModelError::Unavailable(reason)) if reason.contains("spending limit"))
    );
    for request in requests.await.unwrap() {
        assert_eq!(request.body["model"], "gpt-4o");
        assert_eq!(
            request.body["chat_template_kwargs"]["enable_thinking"],
            false
        );
        assert_eq!(request.body["id_slot"], 3);
        assert_eq!(request.body["cache_prompt"], true);
    }
}

#[tokio::test]
async fn remote_risk_failures_require_review_and_preserve_cancellation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut profile = profile(
        "openai-compat",
        Some(format!("http://{}", listener.local_addr().unwrap())),
    );
    profile.thinking = Some(true);
    let d = decider::composite::build(&profile, None, vec![]).unwrap();
    let server = tokio::spawn(async move {
        for (status, body) in [
            ("503 Unavailable", ""),
            ("401 Unauthorized", ""),
            ("200 OK", "{\"verdict\":\"unknown\"}"),
            ("200 OK", ""),
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = fixture::request(&mut socket).await;
            assert!(request.body.get("chat_template_kwargs").is_none());
            assert!(!request.body.to_string().contains("Delete"));
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    assert_eq!(
        d.risk_escalation(ctx(), click("Delete account"))
            .await
            .unwrap(),
        RiskEscalation::Review
    );
    let cancelled = ctx();
    cancelled.cancellation_token.cancel();
    assert!(matches!(
        d.risk_escalation(cancelled, click("Downloads")).await,
        Err(ModelError::Cancelled)
    ));
    let mut expired = ctx();
    expired.deadline = Instant::now() - Duration::from_millis(1);
    assert!(matches!(
        d.risk_escalation(expired, click("Downloads")).await,
        Err(ModelError::DeadlineExceeded)
    ));
    for _ in 0..4 {
        assert_eq!(
            d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
            RiskEscalation::Review
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn incomplete_or_rejected_decisions_never_allow_but_still_settle_reported_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let meter = SessionMeter::new(Some(10));
    let d = routes(
        &url,
        "kind='openai-compat'\nmodel='gpt-4o'",
        "",
        Some(meter.clone()),
    )
    .unwrap()
    .decider;
    let server = tokio::spawn(async move {
        for status in ["200 OK", "400 Bad Request"] {
            let (mut socket, _) = listener.accept().await.unwrap();
            fixture::request(&mut socket).await;
            let body = json!({
                "choices":[{"finish_reason":"length","message":{"content":{"verdict":"allow"}}}],
                "usage":{"prompt_tokens":2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    for spent in [5, 10] {
        assert_eq!(
            d.risk_escalation(ctx(), click("Downloads")).await.unwrap(),
            RiskEscalation::Review
        );
        assert_eq!(meter.known_micro_usd(), spent);
    }
    server.await.unwrap();
}

#[test]
fn generic_decisions_require_a_model_and_visual_routes_reject_text_only_jev() {
    let url = "http://127.0.0.1:1/v1";
    for config in ["kind='opencode'", "kind='openai-decisions'"] {
        assert!(
            matches!(routes(url,config,"",None),Err(ModelError::Config(reason)) if reason.contains("model"))
        );
    }
    assert!(matches!(
        routes(
            url,
            "kind='opencode'\nmodel='jev-1.14'",
            "verify='check'",
            None
        ),
        Err(ModelError::Config(_))
    ));
}
