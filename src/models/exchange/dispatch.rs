//! Local patch: streamed dispatch on the model side (see `control::feed`).
//!
//! While a reply streams in, every tool call whose arguments are complete is
//! handed to the owner at once, and the steps of an `action_block` are handed
//! over one by one as each step's JSON object closes. Each step is checked
//! with the same rules as a whole reply before it is handed over. Once
//! anything has been handed over the request is never sent again, so nothing
//! can run twice; a reply that breaks off or turns invalid after that point
//! ends the block with a partial result instead.
use std::sync::Arc;

use serde_json::{Value, json};

use crate::{
    control::{
        ActionBlock, ActionBlockStep, ExecutionMode, Update,
        feed::{self, BlockFeed, Close, FeedWriter},
    },
    models::{
        BrainEvent, Ctx, ModelError,
        brain::{
            MotorMode,
            chat::Call,
            history::HttpEpoch,
            tools::Scene,
            transport::Events,
        },
    },
};

/// A tool call as received so far.
pub(in crate::models) struct Partial<'r> {
    pub id: &'r str,
    pub name: &'r str,
    pub arguments: &'r str,
}

/// What a codec has received so far. `broken` marks a reply that cannot be
/// recorded as it is (cut at the token limit, or a provider error inside it).
pub(in crate::models) struct Received<'r> {
    pub calls: Vec<Partial<'r>>,
    pub broken: bool,
}

/// Finds the complete objects of the top-level `"steps"` array in a call's
/// arguments while they are still being written. Fed the whole text each
/// time; it resumes where it stopped.
#[derive(Default)]
pub(in crate::models) struct StepScanner {
    pos: usize,
    depth: usize,
    in_string: bool,
    escape: bool,
    key: Vec<u8>,
    capturing: bool,
    value_of: Option<Vec<u8>>,
    in_steps: bool,
    item: Option<usize>,
}

impl StepScanner {
    pub fn scan(&mut self, text: &str) -> Vec<Value> {
        let bytes = text.as_bytes();
        let mut found = Vec::new();
        while self.pos < bytes.len() {
            let (i, c) = (self.pos, bytes[self.pos]);
            self.pos += 1;
            if self.in_string {
                if self.escape {
                    self.escape = false;
                } else if c == b'\\' {
                    self.escape = true;
                } else if c == b'"' {
                    self.in_string = false;
                    self.capturing = false;
                    continue;
                }
                if self.capturing {
                    self.key.push(c);
                }
                continue;
            }
            match c {
                b'"' => {
                    self.in_string = true;
                    if self.depth == 1 {
                        self.capturing = true;
                        self.key.clear();
                    }
                }
                b':' if self.depth == 1 => self.value_of = Some(self.key.clone()),
                b',' if self.depth == 1 => self.value_of = None,
                b'{' | b'[' => {
                    self.depth += 1;
                    if self.depth == 2 && c == b'[' && self.value_of.as_deref() == Some(b"steps") {
                        self.in_steps = true;
                    } else if self.in_steps && self.depth == 3 {
                        self.item = Some(i);
                    }
                }
                b'}' | b']' => {
                    if self.in_steps
                        && self.depth == 3
                        && let Some(start) = self.item.take()
                        && let Ok(value) = serde_json::from_str(&text[start..=i])
                    {
                        found.push(value);
                    }
                    self.depth = self.depth.saturating_sub(1);
                    if self.in_steps && self.depth == 1 {
                        self.in_steps = false;
                        self.value_of = None;
                    }
                }
                _ => {}
            }
        }
        found
    }
}

/// An `action_block` whose steps are being handed over.
struct Open {
    index: usize,
    scanner: StepScanner,
    /// The steps handed over, as written.
    steps: Vec<Value>,
    writer: Option<FeedWriter>,
}

/// Why the rest of a reply was not used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::models) enum Stop {
    /// The owner stopped the block (a step was refused, needs review or
    /// failed): the rest of the reply was not read.
    Owner,
    /// A step or call failed the checks.
    Invalid(String),
}

pub(in crate::models) struct Dispatch {
    session: String,
    motor: MotorMode,
    chat: bool,
    blocks: bool,
    /// Streamed dispatch was declined for this request (held, switched off
    /// or a non-standard mode when the first step was ready).
    declined: bool,
    /// Calls handed over in full (an open block is not counted).
    pub handed: usize,
    ids: Vec<String>,
    open: Option<Open>,
    pub stop: Option<Stop>,
    started: bool,
}

/// The transcript's view of a reply that was handed over while it streamed.
pub(in crate::models) struct Kept {
    /// Calls to keep, in order.
    pub keep: usize,
    /// New arguments for the last kept call (an open block, cut short).
    pub arguments: Option<String>,
    /// Calls that were received but did not run.
    pub dropped: usize,
    /// Steps of the cut block that were handed over.
    pub steps: usize,
}

impl Dispatch {
    pub fn new(ctx: &Ctx, motor: MotorMode, chat: bool, blocks: bool) -> Self {
        Self {
            session: ctx.session_id.clone(),
            motor,
            chat,
            blocks,
            declined: false,
            handed: 0,
            ids: Vec::new(),
            open: None,
            stop: None,
            started: false,
        }
    }

    /// Something has been handed to the owner: the request must not be sent again.
    pub fn started(&self) -> bool {
        self.started
    }

    /// The feed of the block being handed over, to notice the owner stopping it.
    pub fn open_feed(&self) -> Option<Arc<BlockFeed>> {
        self.open
            .as_ref()
            .and_then(|open| open.writer.as_ref())
            .map(|writer| writer.0.clone())
    }

    fn allowed(&mut self, epoch: &HttpEpoch) -> bool {
        if self.started {
            return true;
        }
        if self.declined
            || epoch.mode() != ExecutionMode::Standard
            || !feed::dispatchable(&self.session)
        {
            self.declined = true;
            return false;
        }
        true
    }

    async fn begin(
        &mut self,
        epoch: &HttpEpoch,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        if !self.started {
            self.started = true;
            for event in epoch.early_acceptance() {
                events.emit(event).await?;
            }
        }
        Ok(())
    }

    fn check(&self, epoch: &HttpEpoch, call: &Call) -> Result<Update, String> {
        epoch
            .batch(self.motor, std::iter::once(call), self.chat, self.blocks)
            .map(|(mut updates, _)| updates.remove(0))
            .map_err(|rejected| rejected.error.to_string())
    }

    fn check_step(&self, epoch: &HttpEpoch, step: &Value) -> Result<ActionBlockStep, String> {
        let call = Call {
            name: "action_block".into(),
            arguments: json!({"steps":[step]}).to_string(),
            ..Default::default()
        };
        match self.check(epoch, &call)? {
            Update::Block(block) => Ok(block.into_steps().remove(0)),
            _ => Err("Expected an action step".into()),
        }
    }

    fn halt(&mut self, stop: Stop) {
        if self.stop.is_none() {
            self.stop = Some(stop);
        }
    }

    /// Hand over whatever became complete since the last record.
    #[allow(clippy::too_many_arguments)]
    pub async fn scan(
        &mut self,
        received: Option<Received<'_>>,
        epoch: &HttpEpoch,
        ctx: &Ctx,
        scene: Scene,
        seq: &mut u64,
        events: &Events<BrainEvent>,
    ) -> Result<(), ModelError> {
        let Some(received) = received else {
            self.declined = true;
            return Ok(());
        };
        if self
            .open_feed()
            .is_some_and(|feed| feed.stopped())
        {
            self.halt(Stop::Owner);
        }
        while self.stop.is_none() && !self.declined {
            let Some(call) = received.calls.get(self.handed) else {
                return Ok(());
            };
            if call.id.trim().is_empty() || call.name.is_empty() {
                return Ok(());
            }
            let complete = serde_json::from_str::<Value>(call.arguments).is_ok_and(|v| v.is_object());
            if call.name == "action_block" {
                let open = self.open.get_or_insert_with(|| Open {
                    index: 0,
                    scanner: StepScanner::default(),
                    steps: Vec::new(),
                    writer: None,
                });
                open.index = self.handed;
                let found = open.scanner.scan(call.arguments);
                for step in found {
                    if self.stop.is_some() {
                        break;
                    }
                    let handed = self.open.as_ref().map_or(0, |open| open.steps.len());
                    if handed == ActionBlock::MAX_STEPS {
                        self.halt(Stop::Invalid(format!(
                            "The block had more than {} steps",
                            ActionBlock::MAX_STEPS
                        )));
                        break;
                    }
                    let parsed = match self.check_step(epoch, &step) {
                        Ok(parsed) => parsed,
                        Err(error) => {
                            self.halt(Stop::Invalid(format!("Step {} was not valid: {error}", handed + 1)));
                            break;
                        }
                    };
                    if handed == 0 && self.ids.iter().any(|id| id == call.id) {
                        self.halt(Stop::Invalid("Two tool calls had the same id".into()));
                        break;
                    }
                    if !self.allowed(epoch) {
                        return Ok(());
                    }
                    self.begin(epoch, events).await?;
                    let open = self.open.as_mut().unwrap();
                    if handed == 0 {
                        let feed = Arc::new(BlockFeed::default());
                        feed::register(&self.session, call.id, &feed);
                        open.writer = Some(FeedWriter(feed));
                        open.steps.push(step);
                        self.ids.push(call.id.to_owned());
                        let block = ActionBlock::new(vec![parsed]).map_err(|e| {
                            ModelError::Protocol(e.to_string())
                        })?;
                        events
                            .emit(scene.event(ctx, seq, call.id.to_owned(), Update::Block(block)))
                            .await?;
                    } else {
                        open.steps.push(step);
                        if let Some(writer) = &open.writer {
                            writer.0.push(parsed);
                        }
                    }
                }
                if self.stop.is_some() || !complete {
                    return Ok(());
                }
                // The whole call is here: check it as a whole, as before.
                let whole = Call {
                    id: call.id.to_owned(),
                    name: call.name.to_owned(),
                    arguments: call.arguments.to_owned(),
                    ..Default::default()
                };
                let steps = match self.check(epoch, &whole) {
                    Ok(Update::Block(block)) => block.into_steps(),
                    Ok(_) => {
                        self.halt(Stop::Invalid("Expected an action block".into()));
                        return Ok(());
                    }
                    Err(error) => {
                        self.halt(Stop::Invalid(error));
                        return Ok(());
                    }
                };
                let open = self.open.as_ref().unwrap();
                let handed = open.steps.len();
                // Local patch: steps written as one JSON text are found only
                // once the call is whole (the scanner sees a string). Nothing
                // has run yet, so the checked block goes over as one call.
                if handed == 0 {
                    self.open = None;
                    if self.ids.iter().any(|id| id == call.id) {
                        self.halt(Stop::Invalid("Two tool calls had the same id".into()));
                        return Ok(());
                    }
                    if !self.allowed(epoch) {
                        return Ok(());
                    }
                    let block = ActionBlock::new(steps)
                        .map_err(|e| ModelError::Protocol(e.to_string()))?;
                    self.begin(epoch, events).await?;
                    self.ids.push(call.id.to_owned());
                    events
                        .emit(scene.event(ctx, seq, call.id.to_owned(), Update::Block(block)))
                        .await?;
                    self.handed += 1;
                    continue;
                }
                let raw = serde_json::from_str::<Value>(call.arguments)
                    .ok()
                    .and_then(|v| v["steps"].as_array().cloned())
                    .unwrap_or_default();
                if handed == 0 || raw.len() != steps.len() || raw[..handed] != open.steps[..] {
                    self.halt(Stop::Invalid("The block changed while it was written".into()));
                    return Ok(());
                }
                let open = self.open.take().unwrap();
                if let Some(writer) = &open.writer {
                    for step in steps.into_iter().skip(handed) {
                        writer.0.push(step);
                    }
                    writer.0.close(Close::Complete);
                }
                self.handed += 1;
                continue;
            }
            if !complete {
                return Ok(());
            }
            if self.ids.iter().any(|id| id == call.id) {
                self.halt(Stop::Invalid("Two tool calls had the same id".into()));
                return Ok(());
            }
            let whole = Call {
                id: call.id.to_owned(),
                name: call.name.to_owned(),
                arguments: call.arguments.to_owned(),
                ..Default::default()
            };
            let update = match self.check(epoch, &whole) {
                Ok(update) => update,
                Err(error) => {
                    self.halt(Stop::Invalid(error));
                    return Ok(());
                }
            };
            if !self.allowed(epoch) {
                return Ok(());
            }
            self.begin(epoch, events).await?;
            self.ids.push(call.id.to_owned());
            events
                .emit(scene.event(ctx, seq, call.id.to_owned(), update))
                .await?;
            self.handed += 1;
        }
        Ok(())
    }

    /// The reply ended early, turned invalid or was stopped: close the open
    /// block with a partial result and say what the transcript keeps.
    pub fn cut(&mut self, received: usize, why: Option<String>) -> Kept {
        let mut kept = Kept {
            keep: self.handed,
            arguments: None,
            dropped: 0,
            steps: 0,
        };
        if let Some(mut open) = self.open.take()
            && !open.steps.is_empty()
        {
            let count = open.steps.len();
            let reason = match (&self.stop, &why) {
                (Some(Stop::Invalid(error)), _) => format!(
                    "The model's block was cut short after step {count}: {error}. The steps after it did not run."
                ),
                (_, Some(error)) => format!(
                    "The model's reply broke off after step {count} of this block ({error}). The steps after it were not received and did not run."
                ),
                _ => format!(
                    "The model's reply ended after step {count} of this block. The steps after it did not run."
                ),
            };
            if let Some(writer) = open.writer.take() {
                writer.0.close(Close::Cut(reason));
            }
            kept.keep = open.index + 1;
            kept.steps = count;
            kept.arguments = Some(json!({"steps":open.steps}).to_string());
        }
        kept.dropped = received.saturating_sub(kept.keep);
        kept
    }

}

/// The note added for the model when part of its reply did not run.
pub(in crate::models) fn dropped_note(kept: usize, dropped: usize, why: &str) -> String {
    format!(
        "[note, not from the user] Only the first {kept} tool call(s) of your last reply ran; the other {dropped} did not run ({why}). Look at the screen before continuing."
    )
}

/// The note added when the owner stopped a block while it was being written.
pub(in crate::models) fn stopped_note(steps: usize) -> String {
    format!(
        "[note, not from the user] Your last reply was not read to the end: a step of your action block was refused, failed or needed the user's confirmation, so the reply was not read past step {steps}, and nothing written after that runs. The tool result says which steps ran."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_are_found_as_each_object_closes() {
        let text = r#"{"steps":[{"type_text":{"text":"a}]\"{"}},{"press_key":{"chord":["Return"]}},{"wait":{"ms":5}}]}"#;
        let mut scanner = StepScanner::default();
        let mut seen = Vec::new();
        for end in 1..=text.len() {
            seen.extend(scanner.scan(&text[..end]));
        }
        assert_eq!(
            seen,
            [
                json!({"type_text":{"text":"a}]\"{"}}),
                json!({"press_key":{"chord":["Return"]}}),
                json!({"wait":{"ms":5}})
            ]
        );
    }

    #[test]
    fn only_the_top_level_steps_array_counts() {
        let text = r#"{"note":{"steps":[{"x":1}]},"steps":[{"wait":{"ms":1}}],"finish_on_success":false}"#;
        let mut scanner = StepScanner::default();
        assert_eq!(scanner.scan(text), [json!({"wait":{"ms":1}})]);
    }
}
