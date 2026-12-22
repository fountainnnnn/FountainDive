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
                AttemptError, Events, Records, Transport, invalid_response, output,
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
    /// Local patch: the model's own words, recorded without a model turn.
    fn assistant_text(&self, text: &str) -> Value {
        serde_json::json!({"role": "assistant", "content": text})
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
    /// Local patch: streamed dispatch. The tool calls received so far, in
    /// order; `None` when this protocol does not stream-dispatch.
    fn received<'r>(&self, _reply: &'r Self::Reply) -> Option<super::dispatch::Received<'r>> {
        None
    }
    /// Local patch: keep only the first `keep` calls, the last one with new
    /// arguments when given, so `finish` records exactly what ran.
    fn salvage(&self, _reply: &mut Self::Reply, _keep: usize, _arguments: Option<String>) {}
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
    /// Local patch: streamed dispatch. Notes for the model, sent with the
    /// next tool results, when part of its last reply did not run.
    notes: Vec<String>,
    /// Local patch: tools taken away for the rest of this turn after the
    /// model's calls to them kept being rejected (see `Rejections`).
    withheld: HashSet<String>,
}

/// Local patch: what to do after a reply whose tool calls were rejected.
#[derive(Debug, PartialEq, Eq)]
enum Rejection {
    /// Send the rejection back and let the model correct the call.
    Retry,
    /// Also take this tool away for the rest of the turn: the model keeps
    /// getting it wrong, and other tools can do the same work.
    Withhold(String),
    /// Too many rejected replies in one turn: end it in plain words.
    GiveUp,
}

/// Local patch: rejected replies within one model turn. A rejection used to
/// count against the transport retry budget, so the third one in a row ended
/// the task with the parser's message and paused it (a diagram task died
/// after 33 s because the model wrote `count_tap` for `count` three times).
/// A rejection now always goes back to the model as the tool's result; a
/// bundling tool that keeps failing is withheld so the model sends the same
/// steps one by one; and only a long run of rejections ends the turn, with
/// plain words for the user.
#[derive(Default)]
struct Rejections {
    replies: usize,
    streak: Option<(String, usize)>,
}

impl Rejections {
    /// Rejected replies in one turn before Dive gives up on it.
    const LIMIT: usize = 5;
    /// Rejected replies in a row naming the same tool before it is withheld.
    const WITHHOLD_AFTER: usize = 2;

    fn retried(&self) -> bool {
        self.replies > 0
    }

    /// Records a rejected reply; `failed` names the calls that were refused.
    fn record<'a>(&mut self, failed: impl IntoIterator<Item = &'a str>) -> Rejection {
        self.replies += 1;
        let failed: Vec<&str> = failed.into_iter().collect();
        let streak = match self.streak.take() {
            Some((tool, count)) if failed.contains(&tool.as_str()) => (tool, count + 1),
            _ => (failed.first().copied().unwrap_or_default().to_owned(), 1),
        };
        if self.replies >= Self::LIMIT {
            return Rejection::GiveUp;
        }
        if streak.1 >= Self::WITHHOLD_AFTER && tools::single_steps_instead(&streak.0).is_some() {
            return Rejection::Withhold(streak.0);
        }
        self.streak = Some(streak);
        Rejection::Retry
    }
}

/// Local patch: the names of the calls a rejected batch refused (the others
/// were only skipped alongside them).
fn refused<'a>(calls: &'a [Call], responses: &[Value]) -> Vec<&'a str> {
    calls
        .iter()
        .zip(responses)
        .filter(|(_, response)| response["status"] == "failed")
        .map(|(call, _)| call.name.as_str())
        .collect()
}

/// Local patch: refuse calls to a withheld tool, with a result that says so,
/// before the usual checks.
fn withheld_batch<'a>(
    withheld: &HashSet<String>,
    calls: impl Iterator<Item = &'a Call> + Clone,
) -> Option<tools::RejectedBatch> {
    if !calls.clone().any(|call| withheld.contains(&call.name)) {
        return None;
    }
    let reason = |name: &str| {
        ModelError::Protocol(format!(
            "{name} is off for now. Send its steps as separate tool calls, one tool call per step."
        ))
    };
    let responses = calls
        .clone()
        .map(|call| {
            let result: Result<(), tools::ToolError> = if withheld.contains(&call.name) {
                Err(reason(&call.name).into())
            } else {
                Ok(())
            };
            tools::feedback(&result)
        })
        .collect();
    let name = calls
        .map(|call| call.name.as_str())
        .find(|name| withheld.contains(*name))
        .unwrap_or_default();
    Some(tools::RejectedBatch {
        error: reason(name),
        responses,
    })
}

/// Local patch: the declared tools, less any withheld for this turn.
fn offered(tools: &mut Vec<Value>, withheld: &HashSet<String>) {
    tools.retain(|tool| !tool["name"].as_str().is_some_and(|name| withheld.contains(name)));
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
pub(super) fn append_user(codec: &impl Codec, turn: &mut Vec<Value>, text: &str) -> Result<(), ModelError> {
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
    /// The step ended the turn; the model's closing words, if it gave any.
    Finished(Option<String>),
}

/// Local patch: whether Dive itself confirmed that a step marked
/// finish_on_success did what it was for, so its closing words can stand
/// without another model turn: a script that exited successfully and printed
/// nothing, the launched app in front afterwards, a focused window, or every
/// step of a block done. Anything else goes back to the model.
fn verified_finish(
    call: &Call,
    result: &ResultMsg,
    effect: Option<&crate::control::ActionEffect>,
) -> bool {
    let Ok(args) = call.args() else {
        return false;
    };
    match call.name.as_str() {
        "semantic_action" => {
            let ResultMsg::Verified(Evidence { verdict, .. }) = result else {
                return false;
            };
            let intent = args["intent"].as_str().unwrap_or_default().to_ascii_lowercase();
            let target = args["target"].as_str().unwrap_or_default();
            match (intent.as_str(), verdict) {
                ("run_shell" | "applescript", Verdict::Confirmed { reason }) => {
                    reason.trim().is_empty()
                }
                // Local patch: a launch is confirmed by the app in front
                // afterwards, which Dive checks itself. The screen verifier says
                // "uncertain" when it is off or cannot tell, and that kept every
                // launch from finishing (two of two in the logs went back).
                // Only a verifier that saw it fail overrules the app in front.
                ("launch_app", Verdict::Confirmed { .. } | Verdict::Uncertain { .. }) => effect
                    .and_then(|effect| effect.front_app.as_deref())
                    .is_some_and(|front| crate::control::same_app(front, target)),
                ("focus_window", Verdict::Confirmed { .. }) => true,
                _ => false,
            }
        }
        "action_block" => {
            let planned = args["steps"].as_array().map_or(0, Vec::len);
            matches!(result, ResultMsg::Block(crate::control::BlockOutcome::Completed { completed_steps })
                if planned > 0 && *completed_steps == planned)
        }
        _ => false,
    }
}

fn closing_words(call: &Call) -> Option<String> {
    let args = call.args().ok()?;
    let text = args.get("closing")?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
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
            self.notes.clear();
            self.withheld.clear();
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
            )
            || (self.pending.len() == 1
                && self.finish_rule == FinishOnSuccess::OnVerified
                && verified_finish(next, result, effect));
        let closing = finish.then(|| closing_words(next)).flatten();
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
            if let Some(text) = &closing {
                self.messages.push(codec.assistant_text(text));
            }
            self.pending.clear();
            self.results.clear();
            self.finish_rule = FinishOnSuccess::Never;
            self.merged = None;
            self.completed = self.messages.len();
            if let Some(text) = &closing {
                tracing::debug!(chars = text.chars().count(), "step confirmed: closing words stand, no further turn");
            }
            return Ok(AfterTools::Finished(closing));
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

    #[allow(clippy::too_many_arguments)]
    async fn complete(
        &self,
        ctx: &Ctx,
        epoch: &HttpEpoch,
        withheld: &HashSet<String>,
        retry: bool,
        prior: &[Value],
        turn: &[Value],
        events: &Events<BrainEvent>,
    ) -> Result<Assistant, AttemptError> {
        let cfg = &self.config;
        let mut tools = declarations_for_mode(cfg.motor, epoch.mode(), cfg.blocks);
        offered(&mut tools, withheld);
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
        let mut rejections = Rejections::default();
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
                    &history.withheld,
                    rejections.retried() || transient > 0,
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
            match withheld_batch(&history.withheld, reply.calls.iter()).map_or_else(
                || {
                    history
                        .epoch
                        .batch(config.motor, reply.calls.iter(), C::CHAT, config.blocks)
                },
                Err,
            ) {
                Ok((updates, finish)) => break (reply.calls, updates, finish, reply.text),
                Err(batch) => {
                    if let Some(words) = self
                        .rejected(&mut history.withheld, &mut turn, &mut rejections, &reply.calls, batch, events)
                        .await?
                    {
                        break (Vec::new(), Vec::new(), FinishOnSuccess::Never, words);
                    }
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

    /// Local patch: a reply whose tool calls were refused. The refusal goes
    /// back to the model as those calls' results, in the same turn, and the
    /// model tries again. A bundling tool it keeps getting wrong is withheld
    /// with a note on sending the steps one by one. After `Rejections::LIMIT`
    /// refused replies the turn ends with plain words for the user, returned
    /// here, instead of an error that pauses the task.
    #[allow(clippy::too_many_arguments)]
    async fn rejected(
        &self,
        withheld: &mut HashSet<String>,
        turn: &mut Vec<Value>,
        rejections: &mut Rejections,
        calls: &[Call],
        batch: tools::RejectedBatch,
        events: &Events<BrainEvent>,
    ) -> Result<Option<String>, ModelError> {
        let verdict = rejections.record(refused(calls, &batch.responses));
        let answers = calls
            .iter()
            .zip(&batch.responses)
            .map(|(call, feedback)| self.codec.answer(call, feedback))
            .collect();
        turn.extend(self.codec.answers(answers));
        match verdict {
            Rejection::Retry => Ok(None),
            Rejection::Withhold(tool) => {
                tracing::warn!(%tool, "tool calls kept being rejected; withholding the tool for this turn");
                if let Some(note) = tools::single_steps_instead(&tool) {
                    append_user(&self.codec, turn, note)?;
                }
                withheld.insert(tool);
                Ok(None)
            }
            Rejection::GiveUp => {
                tracing::warn!(
                    replies = rejections.replies,
                    error = %batch.error,
                    "tool calls kept being rejected; ending the turn in plain words"
                );
                let words = crate::i18n::I18nCatalog::new(crate::i18n::ui_locale())
                    .text(crate::i18n::MsgKey::ReplyStepUnreadable)
                    .to_owned();
                // Chat transcripts take the engine's words as the assistant's;
                // other protocols get them on screen only.
                if C::CHAT {
                    turn.push(self.codec.assistant_text(&words));
                }
                events.emit(BrainEvent::TextDelta(words.clone())).await?;
                Ok(Some(words))
            }
        }
    }

    /// Local patch: one attempt with streamed dispatch. The reply is kept by
    /// the caller, so a timeout or error after a step was handed over still
    /// leaves what was received.
    #[allow(clippy::too_many_arguments)]
    async fn complete_streamed(
        &self,
        ctx: &Ctx,
        epoch: &HttpEpoch,
        withheld: &HashSet<String>,
        retry: bool,
        prior: &[Value],
        turn: &[Value],
        events: &Events<BrainEvent>,
        reply: &mut C::Reply,
        dispatch: &mut super::dispatch::Dispatch,
        scene: Scene,
        seq: &mut u64,
    ) -> Result<(bool, bool), AttemptError> {
        let cfg = &self.config;
        let mut tools = declarations_for_mode(cfg.motor, epoch.mode(), cfg.blocks);
        offered(&mut tools, withheld);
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
        *reply = C::Reply::default();
        let mut completed = false;
        loop {
            // The owner stopping the block being written ends the read: the
            // rest of the reply would not run anyway.
            let watch = dispatch.open_feed();
            let next = tokio::select! {
                biased;
                _ = async {
                    match &watch {
                        Some(feed) => feed.until_stopped().await,
                        None => std::future::pending().await,
                    }
                } => {
                    dispatch.stop.get_or_insert(super::dispatch::Stop::Owner);
                    break;
                }
                next = wire.next() => next,
            };
            let handed = dispatch.started();
            let Some(record) = next.map_err(|e| {
                if C::text(reply).is_empty() && !handed {
                    e
                } else {
                    e.non_retryable()
                }
            })?
            else {
                break;
            };
            if completed {
                continue;
            }
            let offset = C::text(reply).len();
            completed = self.codec.absorb(reply, record).map_err(|e| {
                if offset == 0 && !dispatch.started() {
                    e
                } else {
                    e.non_retryable()
                }
            })?;
            let delta = &C::text(reply)[offset..];
            if !delta.is_empty() {
                events.emit(BrainEvent::TextDelta(delta.into())).await?;
            }
            dispatch
                .scan(self.codec.received(reply), epoch, ctx, scene, seq, events)
                .await?;
            if completed && !self.codec.drain_usage() {
                break;
            }
        }
        Ok((completed, wire.records.done))
    }

    /// Local patch: `respond` with streamed dispatch. Until a step has been
    /// handed over it behaves exactly like `respond` (validation, retries);
    /// after that the request is never sent again and the transcript keeps
    /// what was actually handed over.
    async fn respond_streamed(
        &self,
        ctx: &Ctx,
        history: &mut Transcript,
        mut turn: Vec<Value>,
        scene: Scene,
        item: &BrainInput,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        use super::dispatch::{Dispatch, Stop, dropped_note, stopped_note};
        let config = &self.config;
        let mut prior = history.messages.as_slice();
        if let Some((last, rest)) = prior.split_last()
            && let Some(first) = turn.first_mut()
            && self.codec.merge_user(last, first)?
        {
            prior = rest;
        }
        let prior_len = prior.len();
        let mut rejections = Rejections::default();
        const BACKOFF_MS: [u64; 3] = [500, 2_000, 8_000];
        const ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let mut transient = 0usize;
        let mut reply = C::Reply::default();
        // Local patch: a withheld action_block is never dispatched early.
        let blocks = |withheld: &HashSet<String>| config.blocks && !withheld.contains("action_block");
        let mut dispatch = Dispatch::new(ctx, config.motor, C::CHAT, blocks(&history.withheld));
        let mut seq = history.seq;
        let mut note = None;
        let (calls, updates, finish_rule, text, handed) = loop {
            let attempt = tokio::time::timeout(
                ATTEMPT_TIMEOUT,
                self.complete_streamed(
                    ctx,
                    &history.epoch,
                    &history.withheld,
                    rejections.retried() || transient > 0,
                    prior,
                    &turn,
                    events,
                    &mut reply,
                    &mut dispatch,
                    scene,
                    &mut seq,
                ),
            )
            .await
            .unwrap_or_else(|_| {
                Err(AttemptError {
                    error: ModelError::Transport("model request timed out".into()),
                    limited: true,
                })
            });
            if !dispatch.started() {
                // Nothing was handed over: exactly as `respond`.
                let assistant = match attempt.and_then(|(completed, done)| {
                    Ok(self
                        .codec
                        .finish(std::mem::take(&mut reply), completed, done)?)
                }) {
                    Ok(assistant) => assistant,
                    Err(e) if e.limited && transient < BACKOFF_MS.len() => {
                        tracing::warn!(attempt = transient + 1, error = %e.error, "retrying the model request");
                        tokio::time::sleep(std::time::Duration::from_millis(BACKOFF_MS[transient])).await;
                        transient += 1;
                        dispatch = Dispatch::new(ctx, config.motor, C::CHAT, blocks(&history.withheld));
                        continue;
                    }
                    Err(e) => return Err(e.error),
                };
                let mut ids = HashSet::new();
                if assistant
                    .calls
                    .iter()
                    .any(|c| c.id.trim().is_empty() || !ids.insert(&c.id))
                {
                    return Err(invalid_response());
                }
                log_calls(&assistant);
                turn.extend(assistant.items);
                match withheld_batch(&history.withheld, assistant.calls.iter()).map_or_else(
                    || {
                        history
                            .epoch
                            .batch(config.motor, assistant.calls.iter(), C::CHAT, config.blocks)
                    },
                    Err,
                ) {
                    Ok((updates, finish)) => {
                        break (assistant.calls, updates, finish, assistant.text, 0);
                    }
                    Err(batch) => {
                        if let Some(words) = self
                            .rejected(&mut history.withheld, &mut turn, &mut rejections, &assistant.calls, batch, events)
                            .await?
                        {
                            break (Vec::new(), Vec::new(), FinishOnSuccess::Never, words, 0);
                        }
                        dispatch = Dispatch::new(ctx, config.motor, C::CHAT, blocks(&history.withheld));
                        continue;
                    }
                }
            }
            // Something has run, or is about to: never send this request again.
            let (finished, error) = match &attempt {
                Ok((completed, done)) => (*completed || *done, None),
                Err(e) => (false, Some(e.error.to_string())),
            };
            let (calls, broken) = match self.codec.received(&reply) {
                Some(received) => (
                    received
                        .calls
                        .iter()
                        .map(|call| Call {
                            id: call.id.to_owned(),
                            name: call.name.to_owned(),
                            arguments: call.arguments.to_owned(),
                            ..Default::default()
                        })
                        .collect::<Vec<_>>(),
                    received.broken,
                ),
                None => (Vec::new(), true),
            };
            if finished && error.is_none() && !broken && dispatch.stop.is_none() {
                let mut ids = HashSet::new();
                let distinct = calls
                    .iter()
                    .all(|c| !c.id.trim().is_empty() && ids.insert(&c.id));
                match history
                    .epoch
                    .batch(config.motor, calls.iter(), C::CHAT, config.blocks)
                {
                    Ok((updates, finish)) if distinct => {
                        let assistant = self.codec.finish(std::mem::take(&mut reply), true, true)?;
                        log_calls(&assistant);
                        turn.extend(assistant.items);
                        break (assistant.calls, updates, finish, assistant.text, dispatch.handed);
                    }
                    Ok(_) => dispatch.stop = Some(Stop::Invalid("Tool call ids were missing or repeated".into())),
                    Err(batch) => dispatch.stop = Some(Stop::Invalid(batch.error.to_string())),
                }
            }
            let why = error.or_else(|| {
                (broken || !finished).then(|| "the reply was cut off".to_owned())
            });
            let kept = dispatch.cut(calls.len(), why.clone());
            if dispatch.stop == Some(Stop::Owner) && kept.steps > 0 {
                note = Some(stopped_note(kept.steps));
            } else if kept.dropped > 0 {
                let reason = match &dispatch.stop {
                    Some(Stop::Owner) => "a step before them was stopped".to_owned(),
                    Some(Stop::Invalid(error)) => error.clone(),
                    None => why.clone().unwrap_or_else(|| "the reply ended early".into()),
                };
                note = Some(dropped_note(kept.keep, kept.dropped, &reason));
            }
            tracing::warn!(
                kept = kept.keep,
                dropped = kept.dropped,
                stop = ?dispatch.stop,
                error = ?why,
                "streamed reply ended early; keeping what was handed over"
            );
            self.codec.salvage(&mut reply, kept.keep, kept.arguments);
            let assistant = self.codec.finish(std::mem::take(&mut reply), true, true)?;
            log_calls(&assistant);
            turn.extend(assistant.items);
            let handed = assistant.calls.len();
            break (assistant.calls, Vec::new(), FinishOnSuccess::Never, assistant.text, handed);
        };
        if history.epoch.sending_image() || std::mem::take(&mut history.video_sent) {
            self.codec.prune_images(&mut turn);
        }
        if dispatch.started() {
            history.epoch.accepted_early();
        } else {
            history.epoch.accepted(events).await?;
        }
        history.seq = seq;
        history.epoch.stage(item, &text);
        history.scene = scene;
        if prior_len < history.completed && !calls.is_empty() {
            history.completed = prior_len;
            history.merged = history.messages.pop();
        }
        history.messages.truncate(prior_len);
        history.messages.extend(turn);
        history.pending = calls;
        history.finish_rule = finish_rule;
        history.results.clear();
        history.notes.extend(note);
        if history.pending.is_empty() {
            history.merged = None;
            history.completed = history.messages.len();
            history.epoch.commit_staged();
            history.epoch.finished(events).await?;
        } else {
            for (call, update) in history.pending.iter().zip(updates).skip(handed) {
                events
                    .emit(scene.event(ctx, &mut history.seq, call.id.clone(), update))
                    .await?;
            }
        }
        Ok(())
    }
}

/// Local diagnostic: which tool the model chose; typed text is not logged.
fn log_calls(reply: &Assistant) {
    for call in &reply.calls {
        let args = call.arguments.clone();
        let args = if call.name == "text" { "<text>".to_owned() } else { args.chars().take(200).collect() };
        tracing::debug!(tool = %call.name, %args, "model tool call");
    }
    if reply.calls.is_empty() {
        tracing::debug!(reply = %reply.text.chars().take(160).collect::<String>(), "model reply");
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
                            for note in std::mem::take(&mut history.notes) {
                                append_user(&client.codec, &mut answers, &note)?;
                            }
                            for text in std::mem::take(&mut history.interjections) {
                                append_user(&client.codec, &mut answers, &text)?;
                                history.epoch.heard(&text);
                            }
                            answers
                        }
                        AfterTools::Finished(closing) => {
                            screen = None;
                            after_finish = true;
                            // Local patch: the model's closing words, given with
                            // the step, are its reply.
                            if let Some(text) = &closing {
                                events.emit(BrainEvent::TextDelta(text.clone())).await?;
                            }
                            history.epoch.stage(&item, closing.as_deref().unwrap_or(""));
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
                    // Local patch: the element list built for this frame.
                    let list = super::elements::for_observation(&o);
                    let vision = &client.config.vision;
                    let image = media::jpeg(o.frame, vision.vision_max_edge).await?;
                    client
                        .codec
                        .attach_image(&mut turn, image, &vision.image_detail)?;
                    super::elements::attach(&client.codec, &mut history.messages, &mut turn, list)?;
                }
                if !history.video.is_empty() && !turn.is_empty() {
                    let frames = std::mem::take(&mut history.video);
                    let detail = &client.config.vision.image_detail;
                    attach_video(&client.codec, &mut turn, frames, detail)?;
                    history.video_sent = true;
                }
                let staged = spoken_turn.as_ref().unwrap_or(&item);
                // Local patch: streamed dispatch, where the owner switched it on.
                if crate::control::feed::allowed(&ctx.session_id)
                    && client.codec.received(&C::Reply::default()).is_some()
                {
                    client
                        .respond_streamed(&ctx, &mut history, turn, scene, staged, &events)
                        .await?;
                } else {
                    client
                        .respond(&ctx, &mut history, turn, scene, staged, &events)
                        .await?;
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str, name: &str, arguments: Value) -> Call {
        Call {
            id: id.into(),
            name: name.into(),
            arguments: arguments.to_string(),
            ..Default::default()
        }
    }

    /// Local patch: the log case. A block with an invented field, twice in a
    /// row, withholds action_block instead of ending the task; a further
    /// rejection is still retried; only the limit gives up.
    #[test]
    fn repeated_block_rejections_withhold_the_block_and_only_the_limit_gives_up() {
        let mut rejections = Rejections::default();
        assert_eq!(rejections.record(["action_block"]), Rejection::Retry);
        assert!(rejections.retried());
        assert_eq!(
            rejections.record(["action_block"]),
            Rejection::Withhold("action_block".into())
        );
        assert_eq!(rejections.record(["click"]), Rejection::Retry);
        assert_eq!(rejections.record(["click"]), Rejection::Retry, "click has no stand-in");
        assert_eq!(rejections.record(["click"]), Rejection::GiveUp);
    }

    #[test]
    fn a_different_tool_starts_a_new_streak() {
        let mut rejections = Rejections::default();
        assert_eq!(rejections.record(["action_block"]), Rejection::Retry);
        assert_eq!(rejections.record(["click"]), Rejection::Retry);
        assert_eq!(rejections.record(["action_block"]), Rejection::Retry);
        assert_eq!(
            rejections.record(["click", "action_block"]),
            Rejection::Withhold("action_block".into())
        );
    }

    #[test]
    fn a_bad_block_reports_the_block_as_refused_and_skips_its_siblings() {
        let calls = [
            call("a", "action_block", json!({"steps":[{"click":{"target":{"point":{"x":0.4,"y":0.6}},"count_tap":2}}]})),
            call("b", "wait", json!({"ms":1})),
        ];
        let Err(batch) = tools::batch(crate::models::brain::MotorMode::Direct, calls.iter(), true) else {
            panic!("an invented field is refused");
        };
        assert_eq!(refused(&calls, &batch.responses), ["action_block"]);
        assert_eq!(batch.responses[1]["status"], "skipped");
    }

    #[test]
    fn withheld_tools_are_neither_offered_nor_accepted() {
        let withheld: HashSet<String> = ["action_block".to_owned()].into();
        let mut offered_tools = declarations_for_mode(
            crate::models::brain::MotorMode::Direct,
            crate::control::ExecutionMode::default(),
            true,
        );
        assert!(offered_tools.iter().any(|tool| tool["name"] == "action_block"));
        offered(&mut offered_tools, &withheld);
        assert!(!offered_tools.iter().any(|tool| tool["name"] == "action_block"));
        assert!(offered_tools.iter().any(|tool| tool["name"] == "click"));

        let block = [call("a", "action_block", json!({"steps":[{"wait":{"ms":1}}]}))];
        let batch = withheld_batch(&withheld, block.iter()).expect("refused while withheld");
        assert_eq!(batch.responses[0]["status"], "failed");
        assert!(batch.responses[0]["error"].as_str().unwrap().contains("separate tool calls"));
        let click = [call("b", "click", json!({"target":{"point":{"x":0.5,"y":0.5}}}))];
        assert!(withheld_batch(&withheld, click.iter()).is_none());
        assert!(withheld_batch(&HashSet::new(), block.iter()).is_none());
    }

    #[test]
    fn a_new_turn_offers_withheld_tools_again() {
        let mut transcript = Transcript::default();
        transcript.withheld.insert("action_block".into());
        let codec = crate::models::brain::chat::Protocol::OpenAI {
            effort: None,
            disable_thinking: false,
        };
        transcript.enter(&codec, 1).unwrap();
        assert!(transcript.withheld.is_empty());
    }
}
