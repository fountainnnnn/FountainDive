//! Local patch: streamed dispatch (`FOUNTAINDIVE_STREAM_DISPATCH`) end to
//! end: a real Chat Completions brain, a fake server that streams its reply
//! over time, and the control owner on the in-memory desktop.
#[path = "control_support.rs"]
pub mod support;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use fountaindive::{
    config::{AppConfig, EnvFileStore},
    control::{ControlConfig, ControlHandle, SessionState, feed, start_control},
    desktop::Primitive,
    models::{
        Brain, BrainEvent, BrainInput, Ctx, ModelBundle, NoopDecider,
        routing::build_models_for_app,
    },
};
use futures::StreamExt;
use serde_json::{Value, json};
use support::{Harness, config};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::Instant,
};

const GAP: Duration = Duration::from_millis(150);

fn app(listener: &TcpListener) -> AppConfig {
    AppConfig::from_toml_str(&format!(
        r#"
        version=1
        [routing]
        speech="disabled"
        brain="fake"
        [providers.fake]
        kind="openai-compat"
        endpoint="http://{}/v1"
        model="fixture"
        [control]
        action_block_enabled=true
        "#,
        listener.local_addr().unwrap()
    ))
    .unwrap()
}

fn brain(listener: &TcpListener) -> Arc<dyn Brain> {
    let home = tempfile::tempdir().unwrap();
    build_models_for_app(&app(listener), &EnvFileStore::new(home.path().join("env")))
        .unwrap()
        .brain
}

struct Request {
    stream: TcpStream,
    body: Value,
}

impl Request {
    async fn read(listener: &TcpListener) -> Self {
        let mut stream = BufReader::new(listener.accept().await.unwrap().0);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(stream.read_line(&mut head).await.unwrap(), 0);
        }
        let size = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut body = vec![0; size];
        stream.read_exact(&mut body).await.unwrap();
        Self {
            stream: stream.into_inner(),
            body: serde_json::from_slice(&body).unwrap(),
        }
    }

    async fn send(&mut self, event: &Value) {
        let data = format!("data: {event}\n\n");
        let _ = self.stream.write_all(data.as_bytes()).await;
        let _ = self.stream.flush().await;
    }

    /// Stream a reply: the header and first chunk at once, then `pieces`
    /// one `GAP` apart. Returns when the first byte went out and when the
    /// last piece did.
    async fn stream(mut self, first: Value, pieces: Vec<Value>, end: End) -> (Instant, Instant) {
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n";
        self.stream.write_all(head.as_bytes()).await.unwrap();
        self.send(&first).await;
        let started = Instant::now();
        for piece in pieces {
            tokio::time::sleep(GAP).await;
            self.send(&piece).await;
        }
        let ended = Instant::now();
        match end {
            End::Finish => {
                self.send(&json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}))
                    .await;
                let _ = self.stream.write_all(b"data: [DONE]\n\n").await;
            }
            End::Break => {}
        }
        let _ = self.stream.shutdown().await;
        (started, ended)
    }

    async fn text(self, text: &str) {
        self.stream(
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":text},"finish_reason":null}]}),
            vec![json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})],
            End::Break,
        )
        .await;
    }
}

enum End {
    Finish,
    /// The connection drops mid-reply.
    Break,
}

fn opening(id: &str, name: &str) -> Value {
    json!({"choices":[{"index":0,"delta":{"role":"assistant","content":null,"tool_calls":[
        {"index":0,"id":id,"type":"function","function":{"name":name,"arguments":""}}]},"finish_reason":null}]})
}

fn opening_at(index: u64, id: &str, name: &str) -> Value {
    json!({"choices":[{"index":0,"delta":{"tool_calls":[
        {"index":index,"id":id,"type":"function","function":{"name":name,"arguments":""}}]},"finish_reason":null}]})
}

fn args(index: u64, text: &str) -> Value {
    json!({"choices":[{"index":0,"delta":{"tool_calls":[
        {"index":index,"function":{"arguments":text}}]},"finish_reason":null}]})
}

/// A 5-step block written over about 1.5 s: each step in two halves.
fn block_pieces(steps: &[Value]) -> Vec<Value> {
    let mut pieces = vec![args(0, "{\"steps\":[")];
    for (i, step) in steps.iter().enumerate() {
        let text = step.to_string();
        let (a, b) = text.split_at(text.len() / 2);
        pieces.push(args(0, a));
        let tail = if i + 1 == steps.len() { "]}" } else { "," };
        pieces.push(args(0, &format!("{b}{tail}")));
    }
    pieces
}

fn typed(letter: &str) -> Value {
    json!({"type_text":{"text":letter}})
}

fn letters() -> Vec<Value> {
    ["a", "b", "c", "d", "e"].into_iter().map(typed).collect()
}

async fn owner(listener: &TcpListener, stream_dispatch: bool) -> (Arc<Harness>, ControlHandle) {
    let home = tempfile::tempdir().unwrap();
    let models = build_models_for_app(&app(listener), &EnvFileStore::new(home.path().join("env")))
        .unwrap();
    let io = Arc::new(Harness::default());
    let handle = start_control(
        ControlConfig {
            action_block_enabled: true,
            stream_dispatch,
            capture_stream: false,
            ..config()
        },
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(NoopDecider),
            speech: io.clone(),
            brain: models.brain,
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    (io, handle)
}

fn typed_so_far(io: &Harness) -> Vec<String> {
    io.applied
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(_, p)| match p {
            Primitive::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

/// Record when the first action lands.
fn watch_first_action(io: &Arc<Harness>) -> Arc<Mutex<Option<Instant>>> {
    let first = Arc::new(Mutex::new(None));
    let (io, slot) = (io.clone(), first.clone());
    tokio::spawn(async move {
        loop {
            if !io.applied.lock().unwrap().is_empty() {
                *slot.lock().unwrap() = Some(Instant::now());
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    first
}

/// Answer every later request with a short reply; keep their bodies.
fn answer_the_rest(listener: TcpListener) -> Arc<Mutex<Vec<Value>>> {
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let kept = bodies.clone();
    tokio::spawn(async move {
        loop {
            let request = Request::read(&listener).await;
            kept.lock().unwrap().push(request.body.clone());
            request.text("Done.").await;
        }
    });
    bodies
}

async fn idle(handle: &ControlHandle) {
    for _ in 0..400 {
        let state = handle.status().await.unwrap().state;
        if matches!(state, SessionState::Ready | SessionState::Listening | SessionState::Paused) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the turn did not end");
}

/// The assistant tool calls and tool results of a follow-up request.
fn exchange(body: &Value) -> (Value, Vec<Value>) {
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|m| m["role"] == "assistant" && m["tool_calls"].is_array())
        .expect("assistant tool calls")
        .clone();
    let results = messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .cloned()
        .collect();
    (assistant, results)
}

struct Run {
    first_action_after_first_byte: Duration,
    stream_ended_after_first_byte: Duration,
    followup: Value,
}

async fn run_block(stream_dispatch: bool, steps: Vec<Value>, end: End) -> (Arc<Harness>, Run) {
    run_pieces(stream_dispatch, block_pieces(&steps), end).await
}

/// Local patch: stream an action_block call written as the given pieces.
async fn run_pieces(stream_dispatch: bool, pieces: Vec<Value>, end: End) -> (Arc<Harness>, Run) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (io, handle) = owner(&listener, stream_dispatch).await;
    let first = watch_first_action(&io);
    let server = tokio::spawn(async move {
        let request = Request::read(&listener).await;
        let times = request
            .stream(opening("blk", "action_block"), pieces, end)
            .await;
        (times, answer_the_rest(listener))
    });
    handle.command("type the letters".into()).await.unwrap();
    let ((started, ended), bodies) = server.await.unwrap();
    for _ in 0..500 {
        if !bodies.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    idle(&handle).await;
    let followup = bodies.lock().unwrap().first().cloned().expect("a follow-up request");
    let first = first.lock().unwrap().expect("an action ran");
    (
        io,
        Run {
            first_action_after_first_byte: first.saturating_duration_since(started),
            stream_ended_after_first_byte: ended - started,
            followup,
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streamed_steps_run_in_order_as_they_arrive_and_off_waits_for_the_whole_reply() {
    let (io_on, on) = run_block(true, letters(), End::Finish).await;
    let (io_off, off) = run_block(false, letters(), End::Finish).await;
    eprintln!(
        "MEASURE stream_dispatch: 5-step block streamed over {:?}; first byte to first action: on {:?}, off {:?}",
        on.stream_ended_after_first_byte,
        on.first_action_after_first_byte,
        off.first_action_after_first_byte
    );
    assert_eq!(typed_so_far(&io_on), ["a", "b", "c", "d", "e"]);
    assert_eq!(typed_so_far(&io_off), ["a", "b", "c", "d", "e"]);
    // On: the first step ran while the model was still writing the rest.
    assert!(on.first_action_after_first_byte < on.stream_ended_after_first_byte / 2);
    // Off: nothing ran before the reply was complete.
    assert!(off.first_action_after_first_byte >= off.stream_ended_after_first_byte);
    // The conversation records the same call and result either way.
    let (assistant_on, results_on) = exchange(&on.followup);
    let (assistant_off, results_off) = exchange(&off.followup);
    assert_eq!(assistant_on, assistant_off);
    assert_eq!(results_on, results_off);
    let call = &assistant_on["tool_calls"][0];
    assert_eq!(call["id"], "blk");
    let steps: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(steps["steps"].as_array().unwrap().len(), 5);
    assert_eq!(results_on.len(), 1);
    assert_eq!(results_on[0]["tool_call_id"], "blk");
    assert!(results_on[0]["content"].as_str().unwrap().contains("completed"));
}

/// Local patch: a block whose steps the model wrote as one JSON string
/// (`"steps":"[...]"`) runs whole, with streamed dispatch on or off. The
/// scanner finds no step while it streams, so the checked block goes over
/// once the call is complete. Before, it was refused and cost a model turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_whose_steps_are_json_text_runs_whole() {
    let arguments = json!({"steps": Value::Array(letters()).to_string()}).to_string();
    let (a, b) = arguments.split_at(arguments.len() / 2);
    for on in [true, false] {
        let (io, run) = run_pieces(on, vec![args(0, a), args(0, b)], End::Finish).await;
        assert_eq!(typed_so_far(&io), ["a", "b", "c", "d", "e"], "stream dispatch {on}");
        let (assistant, results) = exchange(&run.followup);
        assert_eq!(assistant["tool_calls"][0]["id"], "blk");
        assert_eq!(results.len(), 1);
        let content = results[0]["content"].as_str().unwrap();
        assert!(content.contains("completed"), "{content}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_that_breaks_off_after_a_step_ran_is_never_sent_again() {
    // Two steps arrive, then the connection drops.
    let mut pieces = block_pieces(&letters());
    pieces.truncate(5);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (io, handle) = owner(&listener, true).await;
    let server = tokio::spawn(async move {
        let request = Request::read(&listener).await;
        request.stream(opening("blk", "action_block"), pieces, End::Break).await;
        answer_the_rest(listener)
    });
    handle.command("type the letters".into()).await.unwrap();
    let bodies = server.await.unwrap();
    for _ in 0..500 {
        if !bodies.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    idle(&handle).await;
    assert_eq!(typed_so_far(&io), ["a", "b"], "each step ran exactly once");
    let followup = bodies.lock().unwrap().first().cloned().unwrap();
    let (assistant, results) = exchange(&followup);
    // A follow-up with the partial result, not a re-send of the request.
    let call = &assistant["tool_calls"][0];
    let steps: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(steps, json!({"steps":[typed("a"), typed("b")]}));
    assert_eq!(results.len(), 1);
    let content = results[0]["content"].as_str().unwrap();
    assert!(content.contains("aborted"), "{content}");
    assert!(content.contains("broke off after step 2"), "{content}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invalid_step_mid_stream_ends_the_block_with_what_ran() {
    let mut steps = letters();
    steps[2] = json!({"type_text":{"text":"c"},"press_key":{"chord":["x"]}});
    let (io, run) = run_block(true, steps, End::Finish).await;
    assert_eq!(typed_so_far(&io), ["a", "b"]);
    let (assistant, results) = exchange(&run.followup);
    let call = &assistant["tool_calls"][0];
    let steps: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(steps["steps"].as_array().unwrap().len(), 2);
    let content = results[0]["content"].as_str().unwrap();
    assert!(content.contains("Step 3 was not valid"), "{content}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_step_needing_review_stops_the_stream_and_later_steps_never_run() {
    let mut steps = letters();
    steps[2] = json!({"press_key":{"chord":["shift","cmd","delete"]}});
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (io, handle) = owner(&listener, true).await;
    let read_to_end = Arc::new(Mutex::new(None));
    let marker = read_to_end.clone();
    let server = tokio::spawn(async move {
        let request = Request::read(&listener).await;
        let times = request
            .stream(opening("blk", "action_block"), block_pieces(&steps), End::Finish)
            .await;
        *marker.lock().unwrap() = Some(times);
        answer_the_rest(listener)
    });
    handle.command("type and empty".into()).await.unwrap();
    // Wait for the confirmation card, then approve it.
    let mut review = None;
    for _ in 0..500 {
        let status = handle.status().await.unwrap();
        if status.state == SessionState::Reviewing {
            review = status.review_id;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let review = review.expect("the risky step asks first");
    assert_eq!(typed_so_far(&io), ["a", "b"]);
    io.confirm(review);
    let bodies = server.await.unwrap();
    for _ in 0..500 {
        if !bodies.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    idle(&handle).await;
    // d and e were never typed, even though the model wrote them.
    assert_eq!(typed_so_far(&io), ["a", "b"]);
    let applied = io.applied.lock().unwrap().len();
    assert_eq!(applied, 3, "a, b and the confirmed key");
    let followup = bodies.lock().unwrap().first().cloned().unwrap();
    let (assistant, results) = exchange(&followup);
    let call = &assistant["tool_calls"][0];
    let steps: Value = serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    let kept = steps["steps"].as_array().unwrap().len();
    assert!((3..5).contains(&kept), "kept {kept} steps");
    assert_eq!(results.len(), 1);
    let text = followup.to_string();
    assert!(text.contains("was not read to the end"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn separate_calls_start_as_each_one_is_complete() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (io, handle) = owner(&listener, true).await;
    let first = watch_first_action(&io);
    let server = tokio::spawn(async move {
        let request = Request::read(&listener).await;
        let mut pieces = vec![args(0, "{\"text\":"), args(0, "\"x\"}")];
        pieces.push(opening_at(1, "two", "text"));
        for _ in 0..6 {
            pieces.push(args(1, ""));
        }
        pieces.push(args(1, "{\"text\":\"y\"}"));
        let times = request.stream(opening("one", "text"), pieces, End::Finish).await;
        (times, answer_the_rest(listener))
    });
    handle.command("type x then y".into()).await.unwrap();
    let ((started, ended), bodies) = server.await.unwrap();
    for _ in 0..500 {
        if !bodies.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    idle(&handle).await;
    assert_eq!(typed_so_far(&io), ["x", "y"]);
    let first = first.lock().unwrap().unwrap();
    assert!(first.saturating_duration_since(started) < (ended - started) / 2);
    let followup = bodies.lock().unwrap().first().cloned().unwrap();
    let (assistant, results) = exchange(&followup);
    assert_eq!(assistant["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_call_id"], "one");
    assert_eq!(results[1]["tool_call_id"], "two");
}

fn context(session: &str) -> Ctx {
    Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: session.into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(30),
        cancellation_token: Default::default(),
    }
}

/// When the first `Update` came out of the brain, relative to the stream end.
async fn first_update_vs_end(session: &str, held: bool) -> (bool, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model = brain(&listener);
    feed::allow(session, true);
    feed::hold(session, held);
    let ended = Arc::new(Mutex::new(None));
    let mark = ended.clone();
    let server = tokio::spawn(async move {
        let request = Request::read(&listener).await;
        let (_, end) = request
            .stream(opening("blk", "action_block"), block_pieces(&letters()), End::Finish)
            .await;
        *mark.lock().unwrap() = Some(end);
    });
    let mut events = model.open(
        context(session),
        futures::stream::iter([BrainInput::Text("go".into())]).boxed(),
    );
    let mut first = None;
    let mut updates = 0;
    while let Some(event) = events.next().await {
        if let Ok(BrainEvent::Update { .. }) = event {
            updates += 1;
            first.get_or_insert(Instant::now());
        }
    }
    server.await.unwrap();
    let end = ended.lock().unwrap().unwrap();
    (first.unwrap() < end, updates)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_output_never_streams_and_released_output_does() {
    let (early, updates) = first_update_vs_end("stream-suite-held", true).await;
    assert!(!early, "a held reply hands nothing over before it is complete");
    assert_eq!(updates, 1);
    let (early, updates) = first_update_vs_end("stream-suite-released", false).await;
    assert!(early, "a released reply hands its first step over at once");
    assert_eq!(updates, 1, "later steps go through the block's feed");
}
