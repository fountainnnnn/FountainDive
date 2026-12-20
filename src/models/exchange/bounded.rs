//! Bounded requests share admission, usage settlement and record framing.
//! HTTP brains also share one transcript, tool and retry lifecycle.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use futures::{FutureExt, StreamExt};
use reqwest::RequestBuilder;
use serde_json::Value;
use tokio::sync::{Mutex, MutexGuard};

use super::usage::{Billing, gemini_usage};
use crate::{
    config::ProviderCacheConfig,
    control::{Evidence, ResultMsg},
    models::{
        Brain, BrainEvent, BrainInput, Ctx, Input, ModelError, Output, ProfileConfig, Verdict,
        brain::{
            MotorMode, Usage, UsageMeter, Vision, anthropic,
            chat::Call,
            history::{HttpEpoch, declarations_for_mode},
            media, ollama,
            tools::{self, FinishOnSuccess, Scene},
            transport::{
                AttemptError, Events, Records, Recovery, Transport, invalid_response, output,
            },
        },
    },
};

pub(in crate::models) enum Reports<'a> {
    Cumulative(Option<&'a UsageMeter>),
    Gateway(Option<&'a UsageMeter>),
}

/// Provider counters are cumulative within one attempt. The last report
/// survives cancellation, invalid tools and rate-limited retries.
pub(in crate::models) struct BoundedWire<'a> {
    records: Records,
    billing: &'a Billing,
    _permit: Option<MutexGuard<'a, ()>>,
    reports: Reports<'a>,
    report: Value,
    anthropic: bool,
}

impl<'a> BoundedWire<'a> {
    pub(in crate::models) async fn start(
        ctx: &Ctx,
        billing: &'a Billing,
        reports: Reports<'a>,
        request: impl FnOnce() -> RequestBuilder,
    ) -> Result<Self, AttemptError> {
        let permit = billing.reserve_http().await?;
        ctx.check_budget()?;
        Ok(Self {
            records: Records::attempt(request()).await?,
            billing,
            _permit: permit,
            reports,
            report: Value::Null,
            anthropic: false,
        })
    }

    pub(in crate::models) async fn next(&mut self) -> Result<Option<Value>, AttemptError> {
        let Some(mut event) = self.records.next_attempt().await? else {
            return Ok(None);
        };
        if let Reports::Gateway(meter) = self.reports {
            self.billing.gateway_usage(meter, &event);
        } else if event.get("usageMetadata").is_some() {
            self.report = gemini_usage(&event["usageMetadata"]);
        } else if event.get("eval_count").is_some() || event.get("prompt_eval_count").is_some() {
            self.report = ollama::usage(&event);
        } else if event.pointer("/message/usage").is_some() || self.anthropic {
            self.anthropic = true;
            anthropic::read_usage(&mut self.report, &event);
        } else if event["response"]["usage"].is_object() {
            self.report = event["response"]["usage"].take();
        } else if event["usage"].is_object() {
            self.report = event["usage"].take();
        }
        Ok(Some(event))
    }
}

impl Drop for BoundedWire<'_> {
    fn drop(&mut self) {
        if self.report.is_object() {
            if self.anthropic {
                anthropic::usage(&mut self.report);
            }
            if let Reports::Cumulative(Some(meter)) = self.reports {
                meter.record(&self.report);
            }
            self.billing.settle_usage(&self.report);
        }
    }
}

pub(in crate::models) struct Assistant {
    pub text: String,
    pub calls: Vec<Call>,
    pub items: Vec<Value>,
}

pub(in crate::models) trait Codec: Clone + Send + Sync + 'static {
    type Reply: Default + Send;
    const CHAT: bool = false;
    fn drain_usage(&self) -> bool {
        true
    }

    fn user(&self, text: &str) -> Value;
    fn attach_image(
        &self,
        turn: &mut Vec<Value>,
        data: String,
        detail: &str,
    ) -> Result<(), ModelError>;
    fn prune_images(&self, turn: &mut [Value]);
    fn answer(&self, call: &Call, result: &Value) -> Value;
    fn answers(&self, items: Vec<Value>) -> Vec<Value> {
        items
    }
    fn merge_user(&self, _last: &Value, _next: &mut Value) -> Result<bool, ModelError> {
        Ok(false)
    }
    fn request(
        &self,
        config: &Settings,
        tools: Vec<Value>,
        epoch: &HttpEpoch,
        messages: &[Value],
        turn: &[Value],
    ) -> RequestBuilder;
    fn absorb(&self, reply: &mut Self::Reply, record: Value) -> Result<bool, AttemptError>;
    fn text(reply: &Self::Reply) -> &str;
    fn finish(
        &self,
        reply: Self::Reply,
        completed: bool,
        done: bool,
    ) -> Result<Assistant, ModelError>;
}

#[derive(Clone)]
pub(in crate::models) struct Settings {
    pub transport: Transport,
    pub model: Option<String>,
    pub motor: MotorMode,
    pub cache: ProviderCacheConfig,
    vision: Vision,
    blocks: bool,
    billing: Billing,
    usage: UsageMeter,
}

type Sessions = Mutex<HashMap<String, Arc<Mutex<Transcript>>>>;

#[derive(Clone)]
pub(in crate::models) struct Client<C> {
    config: Settings,
    codec: C,
    sessions: Arc<Sessions>,
}

#[derive(Default)]
struct Transcript {
    epoch: HttpEpoch,
    messages: Vec<Value>,
    pending: Vec<Call>,
    finish_rule: FinishOnSuccess,
    results: Vec<Value>,
    scene: Scene,
    seq: u64,
    generation: Option<u64>,
    completed: usize,
    merged: Option<Value>,
    /// Local patch: user messages that arrived while tool calls were still
    /// out. They ride along with the results of those calls.
    interjections: Vec<String>,
    /// Local patch: stills from a watch_video result, attached once to the
    /// next request and pruned with the screenshots after the reply.
    video: Vec<crate::video::Frame>,
    video_sent: bool,
}

/// Local patch: add watch_video stills to a turn, each labelled with its
/// time, in whatever shape the provider expects.
fn attach_video(
    codec: &impl Codec,
    turn: &mut Vec<Value>,
    frames: Vec<crate::video::Frame>,
    detail: &str,
) -> Result<(), ModelError> {
    append_user(
        codec,
        turn,
        &format!(
            "The {} stills watch_video took follow, in time order. They are frames of the video, not the screen.",
            frames.len()
        ),
    )?;
    for frame in frames {
        append_user(codec, turn, &format!("Video frame at {}", crate::video::clock(frame.at)))?;
        codec.attach_image(turn, frame.jpeg, detail)?;
    }
    Ok(())
}

/// Local patch: add a user message to a turn that may already end in tool
/// results, in whatever shape the provider expects (merged into the last
/// user message where the protocol needs alternating roles).
fn append_user(codec: &impl Codec, turn: &mut Vec<Value>, text: &str) -> Result<(), ModelError> {
    let mut message = codec.user(text);
    if let Some(last) = turn.last_mut() {
        if codec.merge_user(last, &mut message)? {
            *last = message;
            return Ok(());
        }
        if last["role"] == "user"
            && let (Some(parts), Some(more)) =
                (last["parts"].as_array().cloned(), message["parts"].as_array())
        {
            last["parts"] = Value::Array(parts.into_iter().chain(more.iter().cloned()).collect());
            return Ok(());
        }
    }
    turn.push(message);
    Ok(())
}

enum AfterTools {
    Pending,
    Respond(Vec<Value>),
    Finished,
}

impl Transcript {
    fn enter(&mut self, codec: &impl Codec, generation: u64) -> Result<(), ModelError> {
        if self.generation.is_some_and(|last| last > generation) {
            return Err(ModelError::Cancelled);
        }
        if self.generation != Some(generation) {
            if self.pending.is_empty() {
                self.messages.truncate(self.completed);
                if let Some(original) = self.merged.take() {
                    self.messages.push(original);
                    self.completed += 1;
                }
                self.epoch.abort_staged();
            } else {
                // Local patch: an interrupted turn stays in the conversation.
                // Dropping it erased the user's request and every step taken
                // for it, so the next utterance ("no, the other one") arrived
                // with no context. Never replay unanswered tools: close each
                // one with a notice instead, so the model knows it may not
                // have run.
                let notice = ResultMsg::Failed(
                    "Interrupted before this step reported back; look at the screen to see whether it happened."
                        .into(),
                );
                let mut answers = std::mem::take(&mut self.results);
                for call in &self.pending[answers.len()..] {
                    answers.push(codec.answer(call, &notice.wire_payload()));
                    self.epoch.stage(
                        &BrainInput::ToolResult {
                            command_id: call.id.clone(),
                            result: notice.clone(),
                            effect: None,
                        },
                        "",
                    );
                }
                let mut answers = codec.answers(answers);
                for text in std::mem::take(&mut self.interjections) {
                    append_user(codec, &mut answers, &text)?;
                    self.epoch.heard(&text);
                }
                self.messages.extend(answers);
                self.merged = None;
                self.completed = self.messages.len();
                self.epoch.commit_staged();
            }
            self.epoch.new_task();
            self.pending.clear();
            self.finish_rule = FinishOnSuccess::Never;
            self.results.clear();
            self.generation = Some(generation);
            self.scene = Scene::default();
            self.video.clear();
        }
        Ok(())
    }

    fn tool_results(
        &mut self,
        codec: &impl Codec,
        id: &str,
        result: &ResultMsg,
        effect: Option<&crate::control::ActionEffect>,
    ) -> Result<AfterTools, ModelError> {
        let next = self
            .pending
            .get(self.results.len())
            .filter(|call| call.id == id)
            .ok_or_else(|| ModelError::Protocol("Unexpected tool result".into()))?;
        let finish = self.pending.len() == 1
            && matches!(
                (self.finish_rule, result),
                (FinishOnSuccess::OnExecuted, ResultMsg::Executed { .. })
                    | (
                        FinishOnSuccess::OnConfirmed,
                        ResultMsg::Verified(Evidence {
                            verdict: Verdict::Confirmed { .. },
                            ..
                        })
                    )
            );
        let answer = codec.answer(next, &result.wire_payload_with(effect));
        if self.results.len() + 1 < self.pending.len() {
            self.results.push(answer);
            return Ok(AfterTools::Pending);
        }
        // Keep the final output staged until the server accepts it.
        let mut answers = self.results.clone();
        answers.push(answer);
        let answers = codec.answers(answers);
        if finish {
            self.messages.extend(answers);
            self.pending.clear();
            self.results.clear();
            self.finish_rule = FinishOnSuccess::Never;
            self.merged = None;
            self.completed = self.messages.len();
            return Ok(AfterTools::Finished);
        }
        Ok(AfterTools::Respond(answers))
    }
}

impl<C: Codec> Client<C> {
    pub(in crate::models) fn create(
        codec: C,
        transport: Transport,
        profile: &ProfileConfig,
        motor: MotorMode,
        vision: Vision,
    ) -> Result<Self, ModelError> {
        if transport.websocket() {
            return Err(ModelError::Config("Expected an HTTP model endpoint".into()));
        }
        Ok(Self {
            config: Settings {
                transport,
                model: profile.model_id(),
                motor,
                cache: profile.cache.clone().unwrap_or_default(),
                vision: vision.validate()?,
                blocks: false,
                billing: Billing::default(),
                usage: UsageMeter::default(),
            },
            codec,
            sessions: Arc::default(),
        })
    }

    pub(in crate::models) fn routed(mut self, billing: Billing, blocks: bool) -> Self {
        let config = &mut self.config;
        // A local engine without a model selector must stay unnamed even
        // when it speaks a protocol whose hosted preset has a default.
        if let Some(route) = billing.route() {
            config.model.clone_from(&route.model);
        }
        config.billing = billing;
        config.blocks = blocks;
        self
    }

    async fn complete(
        &self,
        ctx: &Ctx,
        epoch: &HttpEpoch,
        retry: bool,
        prior: &[Value],
        turn: &[Value],
        events: &Events<BrainEvent>,
    ) -> Result<Assistant, AttemptError> {
        let cfg = &self.config;
        let mut tools = declarations_for_mode(cfg.motor, epoch.mode(), cfg.blocks);
        if C::CHAT && epoch.mode() != crate::control::ExecutionMode::Guide {
            tools::allow_finish_on_success(&mut tools);
        }

        let mut wire = BoundedWire::start(
            ctx,
            &cfg.billing,
            Reports::Cumulative(Some(&cfg.usage)),
            || {
                if retry {
                    cfg.usage.record_retry();
                }
                epoch.count_upload(&cfg.usage);
                self.codec.request(cfg, tools, epoch, prior, turn)
            },
        )
        .await?;
        let mut reply = C::Reply::default();
        let mut completed = false;
        while let Some(record) = wire.next().await.map_err(|e| {
            if C::text(&reply).is_empty() {
                e
            } else {
                e.non_retryable()
            }
        })? {
            if completed {
                continue;
            }
            let offset = C::text(&reply).len();
            completed = self
                .codec
                .absorb(&mut reply, record)
                .map_err(|e| if offset == 0 { e } else { e.non_retryable() })?;
            let delta = &C::text(&reply)[offset..];
            if !delta.is_empty() {
                events.emit(BrainEvent::TextDelta(delta.into())).await?;
            }
            if completed && !self.codec.drain_usage() {
                break;
            }
        }
        Ok(self.codec.finish(reply, completed, wire.records.done)?)
    }

    async fn respond(
        &self,
        ctx: &Ctx,
        history: &mut Transcript,
        mut turn: Vec<Value>,
        scene: Scene,
        item: &BrainInput,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        let config = &self.config;
        let mut prior = history.messages.as_slice();
        if let Some((last, rest)) = prior.split_last()
            && let Some(first) = turn.first_mut()
            && self.codec.merge_user(last, first)?
        {
            prior = rest;
        }
        let prior_len = prior.len();
        let mut recovery = Recovery::default();
        // Local patch: transient failures (rate limit, timeout, server error,
        // dropped connection) retry with backoff instead of pausing the task.
        const BACKOFF_MS: [u64; 3] = [500, 2_000, 8_000];
        const ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let mut transient = 0usize;
        let (calls, updates, finish_rule, text) = loop {
            let attempt = tokio::time::timeout(
                ATTEMPT_TIMEOUT,
                self.complete(
                    ctx,
                    &history.epoch,
                    recovery.attempts() > 0 || transient > 0,
                    prior,
                    &turn,
                    events,
                ),
            )
            .await
            .unwrap_or_else(|_| {
                Err(AttemptError {
                    error: ModelError::Transport("model request timed out".into()),
                    limited: true,
                })
            });
            let reply = match attempt {
                Ok(reply) => reply,
                Err(e) if e.limited && transient < BACKOFF_MS.len() => {
                    tracing::warn!(attempt = transient + 1, error = %e.error, "retrying the model request");
                    tokio::time::sleep(std::time::Duration::from_millis(BACKOFF_MS[transient])).await;
                    transient += 1;
                    continue;
                }
                Err(e) => return Err(e.error),
            };
            let mut ids = HashSet::new();
            if reply
                .calls
                .iter()
                .any(|c| c.id.trim().is_empty() || !ids.insert(&c.id))
            {
                return Err(invalid_response());
            }
            for call in &reply.calls {
                // Local diagnostic: which tool the model chose; typed text is not logged.
                let args = call.arguments.clone();
                let args = if call.name == "text" { "<text>".to_owned() } else { args.chars().take(200).collect() };
                tracing::debug!(tool = %call.name, %args, "model tool call");
            }
            if reply.calls.is_empty() {
                tracing::debug!(reply = %reply.text.chars().take(160).collect::<String>(), "model reply");
            }
            turn.extend(reply.items);
            match history
                .epoch
                .batch(config.motor, reply.calls.iter(), C::CHAT, config.blocks)
            {
                Ok((updates, finish)) => break (reply.calls, updates, finish, reply.text),
                Err(batch) => {
                    recovery.retry(batch.error)?;
                    let answers = reply
                        .calls
                        .iter()
                        .zip(batch.responses)
                        .map(|(call, feedback)| self.codec.answer(call, &feedback))
                        .collect();
                    turn.extend(self.codec.answers(answers));
                }
            }
        };
        if history.epoch.sending_image() || std::mem::take(&mut history.video_sent) {
            self.codec.prune_images(&mut turn);
        }
        history.epoch.accepted(events).await?;
        history.epoch.stage(item, &text);
        history.scene = scene;
        // If a takeover aborts a turn merged with a previous user message,
        // preserve the last committed tool results.
        if prior_len < history.completed && !calls.is_empty() {
            history.completed = prior_len;
            history.merged = history.messages.pop();
        }
        history.messages.truncate(prior_len);
        history.messages.extend(turn);
        history.pending = calls;
        history.finish_rule = finish_rule;
        history.results.clear();
        if history.pending.is_empty() {
            history.merged = None;
            history.completed = history.messages.len();
            history.epoch.commit_staged();
            history.epoch.finished(events).await?;
        } else {
            for (call, update) in history.pending.iter().zip(updates) {
                events
                    .emit(scene.event(ctx, &mut history.seq, call.id.clone(), update))
                    .await?;
            }
        }
        Ok(())
    }
}

impl<C: Codec> Brain for Client<C> {
    fn retire_session<'a>(&'a self, session_id: &'a str) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            self.sessions.lock().await.remove(session_id);
        })
    }
    fn usage(&self) -> Usage {
        self.config.usage.snapshot()
    }

    fn open(&self, mut ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let client = self.clone();
        output(ctx.clone(), move |events| async move {
            let session = client
                .sessions
                .lock()
                .await
                .entry(ctx.session_id.clone())
                .or_default()
                .clone();
            let mut input = Box::pin(input.peekable());
            let mut screen = None;
            let mut after_finish = false;
            while let Some(item) = input.next().await {
                tokio::task::consume_budget().await;
                let mut history = session.lock().await;
                history.enter(&client.codec, ctx.generation_id)?;
                let idle = history.pending.is_empty();
                if let BrainInput::Text(text) = &item
                    && !idle
                {
                    // Local patch: the user spoke while tools are running.
                    // Keep the turn going and hand the words over together
                    // with the results, in the same conversation.
                    history.interjections.push(text.clone());
                    continue;
                }
                if history
                    .epoch
                    .prepare(&ctx, &item, idle, &client.config.usage, &events)
                    .await?
                {
                    history.messages.clear();
                    history.completed = 0;
                    history.scene = Scene::default();
                    if matches!(item, BrainInput::RotateEpoch(_)) {
                        screen = None;
                    }
                }
                ctx.memory.snapshot = None;
                let mut spoken_turn = None;
                let mut turn = match item {
                    BrainInput::FlushEpoch { .. } | BrainInput::RotateEpoch(_) => continue,
                    BrainInput::Observation {
                        observation,
                        scene_revision,
                    } => {
                        screen = Some((observation, scene_revision));
                        continue;
                    }
                    BrainInput::Text(ref text) => {
                        if !idle {
                            return Err(ModelError::Protocol("Missing tool results".into()));
                        }
                        vec![client.codec.user(text)]
                    }
                    BrainInput::ToolResult {
                        ref command_id,
                        ref result,
                        ref effect,
                    } => match {
                        // Local patch: keep a watch_video result's stills.
                        if let ResultMsg::Verified(Evidence {
                            verdict: Verdict::Confirmed { reason },
                            ..
                        }) = result
                            && let Some(frames) = crate::video::take(reason)
                        {
                            history.video.extend(frames);
                        }
                        history.tool_results(&client.codec, command_id, result, effect.as_ref())
                    }? {
                        AfterTools::Pending => {
                            history.epoch.stage(&item, "");
                            continue;
                        }
                        AfterTools::Respond(mut answers) => {
                            for text in std::mem::take(&mut history.interjections) {
                                append_user(&client.codec, &mut answers, &text)?;
                                history.epoch.heard(&text);
                            }
                            answers
                        }
                        AfterTools::Finished => {
                            screen = None;
                            after_finish = true;
                            history.epoch.stage(&item, "");
                            history.epoch.commit_staged();
                            let spoken = std::mem::take(&mut history.interjections);
                            if spoken.is_empty() {
                                history.epoch.finished(&events).await?;
                                continue;
                            }
                            // Local patch: the step finished the turn, but the
                            // user said more meanwhile: answer that now.
                            let mut turn = Vec::new();
                            for text in &spoken {
                                append_user(&client.codec, &mut turn, text)?;
                            }
                            spoken_turn = Some(BrainInput::Text(spoken.join("\n")));
                            turn
                        }
                    },
                    BrainInput::Audio(_) => {
                        return Err(ModelError::Config(
                            "Transcribe audio before sending it to a chat model".into(),
                        ));
                    }
                };
                let finished = std::mem::take(&mut after_finish);
                if screen.is_none() || history.pending.len() > 1 || finished || (!C::CHAT && !idle)
                {
                    for _ in 0..64 {
                        let Some(Some(BrainInput::Observation { .. })) =
                            input.as_mut().peek().now_or_never()
                        else {
                            break;
                        };
                        if let Some(BrainInput::Observation {
                            observation,
                            scene_revision,
                        }) = input.next().await
                        {
                            screen = Some((observation, scene_revision));
                        }
                    }
                }
                let mut scene = history.scene;
                if let Some((o, revision)) = screen.take() {
                    history.epoch.offer(&o, revision, &mut scene);
                    let vision = &client.config.vision;
                    let image = media::jpeg(o.frame, vision.vision_max_edge).await?;
                    client
                        .codec
                        .attach_image(&mut turn, image, &vision.image_detail)?;
                }
                if !history.video.is_empty() && !turn.is_empty() {
                    let frames = std::mem::take(&mut history.video);
                    let detail = &client.config.vision.image_detail;
                    attach_video(&client.codec, &mut turn, frames, detail)?;
                    history.video_sent = true;
                }
                let staged = spoken_turn.as_ref().unwrap_or(&item);
                client
                    .respond(&ctx, &mut history, turn, scene, staged, &events)
                    .await?;
            }
            Ok(())
        })
    }
}
