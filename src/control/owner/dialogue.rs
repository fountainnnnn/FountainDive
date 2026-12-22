//! A Brain stream stays open across tool calls. Both the initiating Brain and
//! a local confirmer can receive the final outcome of a reviewed action.
use futures::{FutureExt, stream};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
};
use tokio::sync::Notify;

use super::*;
use crate::frame::TransmittedObservations;
use crate::models::brain::history::PAUSED_WORDS_MARK;
use crate::models::{
    AddressabilityVerdict, OutputId, PlaybackKey, TurnAuthority,
    brain::{PromptEpoch, history::SessionMemory},
};

const DEFERRED_LIMIT: usize = 256;
const MAX_QUEUED_UPDATES: usize = 8;
const MAX_TOTAL_QUEUED: usize = 32;
const MAX_PENDING_FEEDBACK: usize = 64;
const MAX_PENDING_AUDIO: usize = 64;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ToolCall {
    pub command_id: String,
    pub origin: ProposalOrigin,
}

pub(super) struct Destination {
    pub origin: ProposalOrigin,
    pub caller: Option<Reply<ResultMsg>>,
    pub tool: Option<String>,
    pub grant: Option<GrantLease>,
    pub command_reply: Option<Reply<()>>,
    pub queued: Duration,
}

impl Destination {
    pub(super) fn new(origin: ProposalOrigin) -> Self {
        Self {
            origin,
            caller: None,
            tool: None,
            grant: None,
            command_reply: None,
            queued: Duration::ZERO,
        }
    }

    pub(super) fn active_tool(&self) -> Option<ToolCall> {
        self.tool.as_ref().map(|id| ToolCall {
            command_id: id.clone(),
            origin: self.origin.clone(),
        })
    }
}

pub(super) enum VoiceInput {
    Raw(Option<Result<SpeechEvent, ModelError>>),
    Decided {
        origin: ProposalOrigin,
        text: String,
        accepted: bool,
    },
    /// Local patch: the pre-filter's verdict on an utterance heard without
    /// the wake word while nothing was going on.
    Screened { text: String, trust: Trust },
}

/// Local patch: how sure the harness is that speech was meant for Dive. The
/// harness only uses this to label speech for the model and to decide which
/// speech may run a local shortcut; the model judges the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trust {
    /// Said with the wake word, or accepted by the configured decider.
    Addressed,
    /// No wake word; the pre-filter scored it as a request.
    Likely,
    /// No wake word and no clear evidence either way.
    Unsure,
    /// The pre-filter is confident this is not a request.
    NotForDive,
    /// Local patch: no wake word while other apps play sound (or just did):
    /// presumed to be that sound, so it starts and steers nothing.
    MediaPlaying,
    /// Local patch: a possibly misheard "Hey Dive" while other apps play
    /// sound, which the filter did not drop. Treated as unsure, and the turn
    /// it starts or reaches asks before every step that acts on the desktop.
    MediaWake,
}

/// Local patch: labels for speech heard without the wake word. They tell
/// the model how the words reached it; RULES says what to do with each.
const SAID_PROBABLY: &str =
    "[Said near the Mac without your name; it reads like an instruction to a computer assistant]";
/// Local patch: people nearby have been talking to each other.
const SAID_IN_CONVERSATION: &str = "[Said near the Mac without your name, during what sounds like a conversation between people; act if it is plainly an instruction or question for a computer assistant, skip it if it continues their talk]";
/// Local patch: how long not-for-Dive speech keeps the room "in
/// conversation", and how long a task for the user keeps them "talking to
/// Dive".
const ROOM_WINDOW: std::time::Duration = std::time::Duration::from_secs(40);
const ENGAGED_FOR: std::time::Duration = std::time::Duration::from_secs(30);
const SAID_MAYBE: &str =
    "[Said near the Mac without your name; it may be someone else, a video or music]";
const HEARD_NEARBY: &str = "[Heard near the Mac]";
/// Local patch: the model starts a reply with these to begin or end an
/// ongoing job over what it hears (live translation, captions, notes).
const LISTEN_ON: &str = "[listening on]";
const LISTEN_OFF: &str = "[listening off]";

pub(super) enum TurnWork {
    Dialogue(Result<BrainStep, String>),
    Playback(Result<(), AudioError>),
    Job(Box<Work>, Completion),
    Speech(VoiceInput),
}

pub(super) async fn next_work(
    dialogue: &mut Option<Dialogue>,
    playback: &mut Option<BoxFuture<'static, Result<(), AudioError>>>,
    job: &mut Option<Job>,
    speech: &mut Option<Microphone>,
    has_pending: bool,
    state: SessionState,
) -> TurnWork {
    let has_job = job.is_some();
    let busy = has_job || playback.is_some() || has_pending;
    let has_dialogue = dialogue.is_some();
    let can_read = has_dialogue;
    let (speech_ready, audio_sink) = {
        let active = dialogue.as_ref().filter(|brain| !brain.dormant);
        // Allow onset during a client capture, but keep PCM queued while
        // the waking prompt captures its own first frame.
        let ready = speech.is_some()
            && (has_pending
                || !has_job
                || active.is_some()
                || (has_dialogue && state == Listening));
        (
            ready,
            active
                .filter(|_| playback.is_some() && ready && !has_pending)
                .map(|brain| brain.input.clone()),
        )
    };
    let poll_dialogue = async {
        dialogue
            .as_mut()
            .unwrap()
            .next_event(has_job, has_pending, busy)
            .await
    };
    let poll_speech = async {
        let mic = speech.as_mut().unwrap();
        if has_pending {
            // A pending addressability request must never delay a local stop.
            mic.check = None;
        }
        mic.next_event(audio_sink).await
    };
    if busy {
        tokio::select! {
            biased;
            // Urgent withdrawals and errors must preempt busy work.
            event = poll_dialogue, if can_read => TurnWork::Dialogue(event),
            result = async { playback.as_mut().unwrap().await }, if playback.is_some() => {
                TurnWork::Playback(result)
            }
            (work, completion) = async { job.as_mut().unwrap().await }, if job.is_some() => {
                TurnWork::Job(Box::new(work), completion)
            }
            event = poll_speech, if speech_ready => TurnWork::Speech(event),
        }
    } else {
        tokio::select! {
            biased;
            // While idle, queued user speech wins over an ordinary Brain completion.
            event = poll_speech, if speech_ready => TurnWork::Speech(event),
            event = poll_dialogue, if can_read => TurnWork::Dialogue(event),
        }
    }
}

pub(super) enum BrainStep {
    Cancelled,
    Event(BrainEvent, ProposalOrigin),
    // Reserve the rejected call's place in the ordered response stream.
    Reject(Envelope, ProposalOrigin),
}

impl BrainStep {
    fn envelope(&self) -> Option<(&Envelope, u64)> {
        match self {
            Self::Event(BrainEvent::Update { envelope, .. }, origin)
            | Self::Reject(envelope, origin) => Some((envelope, origin.turn_id)),
            _ => None,
        }
    }
}

struct Playing {
    turn: u64,
    key: PlaybackKey,
    submitted: usize,
}

pub(super) struct Dialogue {
    playing: Option<Playing>,
    pub(super) frames: TransmittedObservations,
    epoch: Option<PromptEpoch>,
    memory_reload: Option<Arc<crate::config::EpochSnapshot>>,
    events: stream::Peekable<stream::Fuse<Output<BrainEvent>>>,
    deferred: VecDeque<BrainStep>,
    pending_feedback: VecDeque<BrainInput>,
    unread_feedback: Arc<AtomicUsize>,
    feedback_drained: Arc<Notify>,
    pending_audio: VecDeque<Vec<i16>>,
    finishing: u64,
    eof: bool,
    stream_generation: u64,
    opening_generation: u64,
    authority: TurnAuthority,
    execution_epoch: ExecutionEpoch,
    pub deadline: Option<Instant>,
    pub dormant: bool,
    /// Local patch: the model's output is held, unread, until the
    /// pre-filter decides the speech that started this turn was for Dive.
    pub(super) held: bool,
    /// What the model sent while held, in order; `None` is the stream's end.
    /// The stream is still read (that is what drives the request).
    held_back: VecDeque<Option<Result<BrainEvent, ModelError>>>,
    pub input: mpsc::Sender<BrainInput>,
    _cancel: tokio_util::sync::DropGuard,
    /// Local patch: the element lists that went with the screenshots sent
    /// to the model; an element number in a tool call refers to the list of
    /// the screenshot named in the call's envelope.
    pub(super) elements: super::super::element::ElementLists,
}

impl Dialogue {
    /// Local patch: hold or release the model's output, and tell the brain,
    /// which must not stream-dispatch steps while its output is held.
    pub(super) fn set_held(&mut self, held: bool) {
        self.held = held;
        super::super::feed::hold(&self.authority.session_id, held);
    }

    fn flush_memory(&mut self) {
        if let Some(epoch) = self.epoch
            && let Some(replacement) = self.memory_reload.take()
        {
            let rotation = crate::models::brain::EpochRotation {
                connection_id: epoch.connection_id,
                prompt_epoch: epoch.prompt_epoch,
                reason: crate::models::brain::history::EpochRotationReason::MemoryReloaded,
            };
            self.pending_feedback.push_back(BrainInput::FlushEpoch {
                rotation,
                replacement,
            });
            self.flush_input();
        }
    }

    fn origin(&self) -> ProposalOrigin {
        ProposalOrigin {
            epoch: self.execution_epoch,
            session_id: self.authority.session_id.clone(),
            generation_id: self.authority.generation_id,
            turn_id: self.authority.turn_id,
        }
    }

    fn bind_turn(&self, envelope: &mut Envelope, status: &ControlStatus) {
        // The stream keeps its opening Ctx across interruptions. Rebind only
        // that stream's updates, retaining any explicit frame/scene checks.
        if (envelope.generation_id == self.stream_generation
            || envelope.generation_id == self.opening_generation)
            && envelope.generation_id != status.generation_id
        {
            envelope.generation_id = status.generation_id;
            if envelope.observation_id.is_none() && envelope.scene_revision == 0 {
                envelope.scene_revision = status.scene_revision;
            }
        }
    }

    fn defer(&mut self, event: BrainEvent) -> Result<(), String> {
        if self.deferred.len() == DEFERRED_LIMIT {
            // Stopping reads here could hide a withdrawal behind a full queue.
            return Err(ModelError::Protocol(
                "Too many queued events while waiting for the desktop".into(),
            )
            .to_string());
        }
        if let BrainEvent::Update { envelope, update } = &event {
            let waiting = self
                .deferred
                .iter()
                .filter(|entry| entry.envelope().is_some());
            if waiting.clone().count() >= MAX_TOTAL_QUEUED {
                return Err("Too many queued updates".into());
            }
            if waiting
                .filter(|entry| matches!(entry, BrainStep::Event(..)))
                .count()
                >= MAX_QUEUED_UPDATES
            {
                if !matches!(update, Update::Begin(_) | Update::Delta(_)) {
                    self.deferred
                        .push_back(BrainStep::Reject(envelope.clone(), self.origin()));
                }
                return Ok(());
            }
        }
        self.deferred
            .push_back(BrainStep::Event(event, self.origin()));
        Ok(())
    }

    fn prune(&mut self, envelope: &Envelope) -> bool {
        let before = self.deferred.len();
        self.deferred.retain(|entry| {
            !entry.envelope().is_some_and(|(queued, _)| {
                queued.command_id == envelope.command_id
                    && (queued.session_id == envelope.session_id
                        && queued.generation_id == envelope.generation_id
                        && queued.scene_revision == envelope.scene_revision
                        && (queued.observation_id.is_none()
                            || envelope.observation_id.is_none()
                            || queued.observation_id == envelope.observation_id))
            })
        });
        self.deferred.len() < before
    }

    fn advance_finished_turns(&mut self) {
        for _ in 0..std::mem::take(&mut self.finishing) {
            self.authority.advance();
        }
    }

    fn end_stream(&mut self) -> BrainStep {
        self.eof = true;
        self.pending_audio.clear();
        BrainStep::Event(BrainEvent::Finished, self.origin())
    }

    pub async fn next_event(
        &mut self,
        has_job: bool,
        reviewing: bool,
        busy: bool,
    ) -> Result<BrainStep, String> {
        loop {
            let has_deferred_audio = self
                .deferred
                .iter()
                .any(|step| matches!(step, BrainStep::Event(BrainEvent::Audio(_), _)));
            let can_drain = !reviewing
                && ((!has_job && !self.deferred.is_empty())
                    || matches!(
                        self.deferred.front(),
                        Some(BrainStep::Event(BrainEvent::Audio(_), _))
                    ));
            // Give a self-waking transport another poll before dispatching a
            // queued action. A withdrawal may be waiting behind a cooperative yield.
            let released = (!self.held).then(|| self.held_back.pop_front()).flatten();
            let held_end = self.held_back.back().is_some_and(Option::is_none);
            let incoming = match released {
                Some(item) => item,
                None => tokio::select! {
                    biased;
                    event = self.events.next(), if !self.eof && !held_end => event,
                    _ = tokio::task::yield_now(), if can_drain && !self.held => {
                        if !tokio::task::coop::has_budget_remaining() {
                            continue;
                        }
                        return Ok(self.deferred.pop_front().unwrap());
                    }
                    else => return std::future::pending().await,
                },
            };
            // Local patch: a speculative turn's output waits for the verdict.
            if self.held {
                self.held_back.push_back(incoming);
                continue;
            }
            let Some(event) = incoming else {
                return Ok(self.end_stream());
            };
            let event = match event {
                Ok(event) => event,
                Err(ModelError::Cancelled) => return Ok(BrainStep::Cancelled),
                Err(error) => return Err(error.to_string()),
            };
            if self.dormant {
                match event {
                    BrainEvent::BarrierReady(_)
                    | BrainEvent::EpochStarted { .. }
                    | BrainEvent::FrameDelivery { .. }
                    | BrainEvent::Update {
                        update: Update::Ready(Action::Stop),
                        ..
                    } => {}
                    // No turn owns this call. Retire the adapter with its pending ID.
                    BrainEvent::Update { .. } => return Ok(self.end_stream()),
                    BrainEvent::Finished | BrainEvent::Interrupted => {
                        self.authority.advance();
                        continue;
                    }
                    _ => continue,
                }
            }
            match &event {
                BrainEvent::Interrupted
                | BrainEvent::EpochStarted { .. }
                | BrainEvent::BarrierReady(_)
                | BrainEvent::FrameDelivery { .. }
                | BrainEvent::Update {
                    update: Update::Cancelled(_),
                    ..
                }
                | BrainEvent::Finished
                | BrainEvent::ToolWithdrawn { .. } => {}
                _ => {
                    // Count empty turns too, keeping the old authority until
                    // the next turn starts so late withdrawals still match.
                    self.advance_finished_turns();
                    let defer = match event {
                        BrainEvent::Update {
                            update: Update::Ready(Action::Stop),
                            ..
                        } => reviewing,
                        BrainEvent::Update { .. } | BrainEvent::TextDelta(_) => {
                            busy || !self.deferred.is_empty()
                        }
                        BrainEvent::Audio(_) => reviewing || has_deferred_audio,
                        BrainEvent::Finished
                        | BrainEvent::EpochStarted { .. }
                        | BrainEvent::BarrierReady(_)
                        | BrainEvent::FrameDelivery { .. }
                        | BrainEvent::Interrupted
                        | BrainEvent::ToolWithdrawn { .. } => false,
                    };
                    if defer {
                        self.defer(event)?;
                        continue;
                    }
                }
            }
            return Ok(BrainStep::Event(event, self.origin()));
        }
    }

    pub fn backlogged(&self) -> Option<mpsc::Sender<BrainInput>> {
        (!self.eof && (!self.pending_feedback.is_empty() || !self.pending_audio.is_empty()))
            .then(|| self.input.clone())
    }

    pub fn feedback_wakeup(&self) -> Option<impl Future<Output = ()> + use<>> {
        if self.finishing == 0 || self.feedback_consumed() {
            return None;
        }
        let drained = self.feedback_drained.clone();
        let input = self.input.clone();
        Some(async move {
            tokio::select! {
                _ = drained.notified() => {}
                _ = input.closed() => {}
            }
        })
    }

    pub fn flush_input(&mut self) {
        while let Ok(slot) = self.input.try_reserve() {
            if let Some(item) = self.pending_feedback.pop_front() {
                if feedback(&item) {
                    self.unread_feedback.fetch_add(1, Ordering::Release);
                }
                slot.send(item);
            } else if let Some(pcm) = self.pending_audio.pop_front() {
                slot.send(BrainInput::Audio(pcm));
            } else {
                break;
            }
        }
        if self.input.is_closed() {
            self.pending_feedback.clear();
            self.pending_audio.clear();
        }
    }

    fn send_audio(&mut self, pcm: Vec<i16>) {
        if self.pending_audio.len() == MAX_PENDING_AUDIO {
            self.pending_audio.pop_front();
        }
        self.pending_audio.push_back(pcm);
        self.flush_input();
    }

    fn bind_generation(&mut self, generation: u64) {
        self.authority.generation_id = generation;
        self.opening_generation = generation;
    }

    fn connected(&self) -> bool {
        !self.eof && !self.input.is_closed()
    }

    fn enqueue(&mut self, input: BrainInput, latest: Option<&Observation>, revision: u64) {
        self.pending_feedback.push_back(input);
        if let Some(observation) = latest {
            self.note_elements(observation);
            self.frames.offer(observation, revision);
            self.pending_feedback.push_back(BrainInput::Observation {
                observation: observation.clone(),
                scene_revision: revision,
            });
        }
        self.flush_input();
    }

    /// Local patch: queue a fresh screen frame on its own (the live video
    /// feed), unless frames are already waiting to be sent.
    pub(super) fn push_frame(&mut self, observation: &Observation, revision: u64) {
        if self.dormant
            || self
                .pending_feedback
                .iter()
                .any(|item| matches!(item, BrainInput::Observation { .. }))
        {
            return;
        }
        self.note_elements(observation);
        self.frames.offer(observation, revision);
        self.pending_feedback.push_back(BrainInput::Observation {
            observation: observation.clone(),
            scene_revision: revision,
        });
        self.flush_input();
    }

    /// Local patch: remember the list (if any) that goes with this frame. A
    /// frame without one leaves the previous list in force, as the model's
    /// conversation does.
    fn note_elements(&mut self, observation: &Observation) {
        self.elements.offer(observation);
    }

    fn feedback_consumed(&self) -> bool {
        !self.connected() || self.unread_feedback.load(Ordering::Acquire) == 0
    }

    fn idle(&self) -> bool {
        self.deferred.is_empty()
            && (!self.connected() || self.pending_feedback.is_empty())
            && self.feedback_consumed()
    }

    // Idle speech has priority. If the previous stream is already finished,
    // apply the onset gate to this PCM instead of sending it to a retiring turn.
    fn finished_now(&mut self) -> bool {
        if self.dormant || self.held || !self.idle() {
            return false;
        }
        if self.finishing > 0 {
            return true;
        }
        match std::pin::Pin::new(&mut self.events).peek().now_or_never() {
            Some(None) => self.eof = true,
            Some(Some(Ok(BrainEvent::Finished))) => {
                let _ = self.events.next().now_or_never();
            }
            _ => return false,
        }
        true
    }
}

/// Local patch: the listening markers are for the harness, not the user.
fn without_markers(text: &str) -> String {
    text.replace(LISTEN_ON, "").replace(LISTEN_OFF, "").trim().to_owned()
}

/// Local patch: the part of a model reply that may be shown to the user.
/// None for an empty reply, the nothing-to-do marker, or a reply made only
/// of bracketed or parenthesised tags, HTML comments and symbols.
fn shown_reply(text: &str) -> Option<String> {
    let mut kept = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        kept.push_str(&rest[..start]);
        rest = rest[start..].find("-->").map_or("", |end| &rest[start + end + 3..]);
    }
    kept.push_str(rest);
    let text = without_markers(&kept.replace(crate::models::NOTHING_TO_DO, ""));
    let mut depth = 0u32;
    let says_something = text.chars().any(|c| match c {
        '[' | '(' => {
            depth += 1;
            false
        }
        ']' | ')' => {
            depth = depth.saturating_sub(1);
            false
        }
        c => depth == 0 && c.is_alphanumeric(),
    });
    says_something.then(|| plain_text(&text))
}

/// Local patch: the model's markdown as clean plain text for the HUD: no
/// emphasis markers, headings or code ticks; bullets become "•"; line breaks
/// kept, runs of blank lines folded to one.
fn plain_text(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        let indent = &line[..line.len() - line.trim_start().len()];
        let body = line.trim_start().trim_start_matches('#').trim_start();
        let body = match body.strip_prefix("- ").or_else(|| body.strip_prefix("* ")) {
            Some(rest) => format!("• {rest}"),
            None if line.trim_start().starts_with('#') => body.to_owned(),
            None => line.trim_start().to_owned(),
        };
        let body = body.replace("**", "").replace("__", "").replace('`', "");
        // A single * or _ around words is emphasis, not text.
        let body: String = body
            .split(' ')
            .map(|word| word.trim_matches('*').to_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let line = format!("{indent}{body}");
        if line.trim().is_empty() && lines.last().is_none_or(|l| l.trim().is_empty()) {
            continue;
        }
        lines.push(line);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Local patch: the pill has room for one short line of status.
const PILL_STATUS_CHARS: usize = 44;
/// Local patch: a finished reply longer than this, once a leading "Done" is
/// set aside, is an answer: it goes to the reply card, never into the pill.
const PILL_REPLY_CHARS: usize = 24;

/// Local patch: the pill's status from the model's words before an action:
/// their latest sentence, if anything is left once tags are dropped.
fn status_text(text: &str) -> Option<String> {
    let mut depth = 0u32;
    let line: String = shown_reply(text)?
        .chars()
        .filter(|&c| {
            match c {
                '[' => depth += 1,
                ']' => depth = depth.saturating_sub(1),
                _ => return depth == 0,
            }
            false
        })
        .collect();
    line.rsplit(['.', '!', '?', '\n'])
        .map(str::trim)
        .find(|part| part.chars().any(char::is_alphanumeric))
        .map(|part| part.chars().take(PILL_STATUS_CHARS).collect())
}

/// Local patch: where a finished reply is shown. The pill takes at most a
/// few words of status; answers, results and explanations go to the reply
/// card under it.
#[derive(Debug, PartialEq, Eq)]
enum ReplyRoute {
    Nothing,
    Pill(String),
    Card(String),
}

fn route_reply(reply: &str) -> ReplyRoute {
    let Some(text) = shown_reply(reply) else {
        return ReplyRoute::Nothing;
    };
    let rest = text
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .strip_prefix("Done")
        .unwrap_or(&text)
        .trim_matches(|c: char| !c.is_alphanumeric());
    if rest.chars().count() > PILL_REPLY_CHARS || text.contains('\n') {
        ReplyRoute::Card(text)
    } else {
        ReplyRoute::Pill(text)
    }
}

fn feedback(item: &BrainInput) -> bool {
    matches!(
        item,
        BrainInput::ToolResult { .. } | BrainInput::Observation { .. }
    )
}

// Strip only the command and its separator. The payload is an original ASR
// slice, including repeated spaces, case, punctuation and trailing whitespace.
fn dictation(text: &str) -> Option<&str> {
    let text = text.trim_start();
    let (verb, rest) = text.split_once(|c: char| c.is_whitespace() || matches!(c, ':' | '：'))?;
    // Local patch: only the explicit "dictate …" types words literally. A
    // colon after "type" depends on how whisper punctuated the sentence, so
    // "Type: in chat, hello" is an instruction for the model, like any other.
    if !["dictate", "听写"].iter().any(|v| verb.eq_ignore_ascii_case(v)) {
        return None;
    }
    let rest = if text[verb.len()..].starts_with([':', '：']) {
        rest.strip_prefix(' ').unwrap_or(rest)
    } else {
        rest
    };
    (!rest.is_empty()).then_some(rest)
}

/// Local patch: words compared across transcripts: case, punctuation and
/// spacing do not count.
/// Local patch: signs in the words themselves that speech was not said to
/// Dive, for its label. A transcript that starts mid-sentence (endpointing
/// cut into someone's talk: whisper capitalises a sentence it heard begin)
/// or that runs several sentences together (a stretch of conversation).
fn speech_evidence(text: &str) -> Vec<&'static str> {
    let mut notes = Vec::new();
    if text.chars().find(|c| c.is_alphabetic()).is_some_and(char::is_lowercase) {
        notes.push("it starts mid-sentence");
    }
    let ends = text
        .trim()
        .char_indices()
        .filter(|&(i, c)| {
            matches!(c, '.' | '?' | '!')
                && text.trim()[i + 1..].chars().next().is_none_or(char::is_whitespace)
        })
        .count();
    if ends >= 3 {
        notes.push("several sentences run together");
    }
    notes
}

/// Local patch: a label that leaves the model to judge who was spoken to.
fn cautious(words: &str) -> bool {
    words.starts_with(&SAID_MAYBE[..SAID_MAYBE.len() - 1])
        || words.starts_with(&SAID_IN_CONVERSATION[..SAID_IN_CONVERSATION.len() - 1])
}

fn speech_key(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Local patch: whisper writes non-speech as tags ("[Music]", "(typing)",
/// "*laughs*") and silence as punctuation. Only that structure is dropped
/// here; whether real words are for Dive is judged further on.
fn spoken_words(text: &str) -> bool {
    let mut depth = 0usize;
    let mut words = false;
    for c in text.chars() {
        match c {
            '[' | '(' | '（' | '【' => depth += 1,
            ']' | ')' | '）' | '】' => depth = depth.saturating_sub(1),
            '*' | '♪' | '♫' => {}
            c if depth == 0 && c.is_alphanumeric() => words = true,
            _ => {}
        }
    }
    words
}

/// Local patch: a small, explicit stop vocabulary that takes effect at once,
/// even mid-sentence on a partial transcript. It is a safety control: the
/// whole utterance must be the stop word (repeats allowed), so "stop the
/// music" or "wait for the page" go to the model like any other speech.
/// Local patch: "wait", "hold on" and "pause" suspend the task (the user
/// resumes it); "stop" ends it and keeps listening; "cancel" ends it paused.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StopWord {
    Stop,
    Wait,
    Cancel,
}

fn stop_word(text: &str) -> Option<StopWord> {
    let plain: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let mut words: Vec<&str> = plain.split_whitespace().collect();
    words.dedup();
    match words.join(" ").as_str() {
        "stop" | "stop it" | "stop that" | "emergency stop" | "停止" | "停" => Some(StopWord::Stop),
        "wait" | "hold on" | "pause" | "等等" | "等一下" => Some(StopWord::Wait),
        "cancel" | "取消" => Some(StopWord::Cancel),
        _ => None,
    }
}

struct RememberIntent<'a>(&'a str);

impl<'a> RememberIntent<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let mut parts = text
            .trim_start()
            .splitn(2, |c: char| c.is_whitespace() || c == ':');
        parts
            .next()?
            .trim_start_matches('/')
            .eq_ignore_ascii_case("remember")
            .then(|| Self(parts.next().unwrap_or_default().trim()))
    }

    async fn persist(
        &self,
        origin: CommandOrigin,
        config: &crate::config::MemoryConfig,
    ) -> Result<crate::config::MemorySnapshot, ControlError> {
        if !origin.can_remember() || !config.enabled || self.0.is_empty() {
            return Err(ControlError::InvalidRequest(
                "Remember requires enabled memory and explicit local text".into(),
            ));
        }
        let profile = config.profile.clone();
        let note = self.0.to_owned();
        tokio::task::spawn_blocking(move || {
            let root = crate::config::default_config_dir().ok_or(std::io::ErrorKind::NotFound)?;
            let store = crate::config::MemoryStore::new(root, &profile)?;
            let mut snapshot = store.load()?;
            if !snapshot.text.is_empty() && !snapshot.text.ends_with('\n') {
                snapshot.text.push('\n');
            }
            snapshot.text.push_str(&note);
            store.replace(snapshot.revision, &snapshot.text)
        })
        .await
        .map_err(|_| ControlError::InvalidRequest("Memory writer unavailable".into()))?
        .map_err(|e| ControlError::InvalidRequest(e.to_string()))
    }
}

/// Local patch: the one cheap pre-filter, used only for speech heard without
/// the wake word while Dive is not in an exchange with the user. A fast
/// decision model (Jev, about half a second) scores whether the speech asks
/// the assistant for something; only a confident "no" is dropped, to save a
/// brain call. It runs off the owner loop. A missing key, any failure, or
/// FOUNTAINDIVE_REQUEST_FILTER=off lets the speech through as unsure.
/// Local patch: with `task` (a task is running), the words must also be
/// about that task (see `mid_task_verdict`).
fn request_filter(
    text: String,
    conversation: String,
    in_room: bool,
    task: bool,
) -> BoxFuture<'static, (String, Trust)> {
    Box::pin(async move {
        let trust = if task {
            // Both questions in parallel: no added wait.
            let (request, about) = futures::join!(
                request_score(&text, &conversation),
                task_score(&text, &conversation)
            );
            let trust = mid_task_verdict(request, about, correction_cue(&text), in_room);
            if trust == Trust::NotForDive && request_verdict(request, in_room) != Trust::NotForDive {
                tracing::warn!(?request, ?about, "Speech during a task ignored: it is not about the task");
            }
            trust
        } else {
            request_verdict(request_score(&text, &conversation).await, in_room)
        };
        (text, trust)
    })
}

/// Local patch: the request check's score as a verdict.
fn request_verdict(p: Option<f64>, in_room: bool) -> Trust {
    // Measured 2026-12-20 on 20 phrases: real requests scored >= 0.50, filler
    // ("The", "Thank you.", "Bye.") 0.14-0.38 with conversation context.
    const DROP_BELOW: f64 = 0.40;
    const LIKELY_FROM: f64 = 0.5;
    // Local patch: while people nearby talk to each other the bar rises:
    // only speech that reads clearly as a request reaches the model, and
    // the model's label says it came during a conversation. The check
    // itself judges the words alone: told about the conversation, it
    // scored even plain commands ("Create a text file on my desktop…",
    // 0.13) as part of it, so the room state stays out of its question.
    let drop_below = if in_room { LIKELY_FROM } else { DROP_BELOW };
    match p {
        Some(p) if p < drop_below => Trust::NotForDive,
        Some(p) if p >= LIKELY_FROM => Trust::Likely,
        _ => Trust::Unsure,
    }
}

/// Local patch: speech heard while a task runs reaches the model only when
/// it plausibly concerns that task: a change, correction, addition, pause,
/// stop or question about it. Dialogue from a TV in the room ("I'm going to
/// go to the next one.", scored 0.78 and 0.69 as a request) was handed to
/// the model mid-task, which then owed it an answer and checked the task
/// again. A second question to the same check asks whether the words are
/// about the running task; when it gives no answer, a correction opening
/// ("no", "actually", "instead"...) or a clear request score passes. With no
/// score at all (check off or failed) the speech still goes through,
/// cautiously labelled, so a real correction is never lost. Whole-utterance
/// stop words are handled before this and always work.
fn mid_task_verdict(request: Option<f64>, about: Option<f64>, cue: bool, in_room: bool) -> Trust {
    const ABOUT_FROM: f64 = 0.5;
    const CLEAR_REQUEST: f64 = 0.85;
    let trust = request_verdict(request, in_room);
    if request.is_none() && about.is_none() {
        return trust;
    }
    // A clear command passes even when it is about something else: the user
    // may give a new request while a task runs.
    let clear = request.is_some_and(|p| p >= CLEAR_REQUEST);
    let passes = match about {
        Some(p) => p >= ABOUT_FROM || clear,
        None => cue || clear,
    };
    if passes { trust } else { Trust::NotForDive }
}

/// Local patch: words that open a correction of what is being done. Only a
/// fallback for when the task question gives no answer.
fn correction_cue(text: &str) -> bool {
    const OPENERS: [&str; 14] = [
        "no", "nope", "not", "don't", "dont", "stop", "wait", "hold", "cancel", "actually",
        "instead", "undo", "rather", "never",
    ];
    text.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’')
        .find(|word| !word.is_empty())
        .map(|word| word.to_lowercase().replace('’', "'"))
        .is_some_and(|word| OPENERS.contains(&word.as_str()))
}

/// Local patch: whether the pre-filter will give a real verdict (it is on,
/// with a key). Without one, speech goes out cautiously labelled, so there is
/// nothing to speculate on.
fn filter_will_score(text: &str) -> bool {
    match std::env::var("FOUNTAINDIVE_REQUEST_FILTER").as_deref() {
        Ok("off") => false,
        Ok("script") => text.contains('#'),
        _ => filter_key().is_some(),
    }
}

fn filter_key() -> Option<&'static String> {
    static KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let path = crate::config::default_config_dir()?.join("env");
        std::fs::read_to_string(path)
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("openrouter=").map(|k| k.trim().trim_matches(['\'', '"']).to_owned()))
    })
    .as_ref()
}

async fn request_score(text: &str, conversation: &str) -> Option<f64> {
    // Local patch: a scripted stand-in for tests, never a remote call. Words
    // tagged #drop or #pass get that verdict after a filter-like delay;
    // everything else gets no verdict at once, like "off".
    let scripted = || {
        if text.contains("#drop") {
            Some(0.0)
        } else if text.contains("#unsure") {
            Some(0.45)
        } else if text.contains("#mid") {
            Some(0.78)
        } else if text.contains("#pass") {
            Some(0.9)
        } else {
            None
        }
    };
    score(
        "request",
        "heard is speech picked up by the microphone of a computer that has a voice assistant. \
         Answer whether the speaker said it to the assistant, as an instruction or question for \
         the computer: about this computer, its screen, apps, files, the web, or a self-contained \
         thing to do or answer. Speech said to another person in the room or on a phone, talk \
         about shared plans, people or things ('did you see...', 'I think the meeting moved...'), \
         opinions, replies to someone else, sentence fragments, and audio from a video or song \
         are not, even when an assistant could act on them. conversation holds the latest \
         exchange between the user and the assistant, if any: a follow-up or correction to it is \
         said to the assistant.",
        text,
        conversation,
        scripted,
    )
    .await
}

/// Local patch: the second question while a task runs: are the words about
/// that task? Scripted stand-in: #ontask and #offtask.
async fn task_score(text: &str, conversation: &str) -> Option<f64> {
    let scripted = || {
        if text.contains("#offtask") {
            Some(0.0)
        } else if text.contains("#ontask") {
            Some(0.9)
        } else {
            None
        }
    };
    score(
        "task",
        TASK_QUESTION,
        text,
        conversation,
        scripted,
    )
    .await
}

/// Local patch: what the check is asked about speech heard during a task.
const TASK_QUESTION: &str = "heard is speech picked up by the microphone of a computer whose voice \
assistant is busy with a task for its user, or has paused it; conversation holds the latest exchange and, after \
'dive is working on:', that task. Answer whether the speaker is talking to the assistant about that \
task: changing, correcting, adding to, pausing, resuming or stopping it, or asking about it. Talk between people \
in the room or on a phone, dialogue from a TV, video or song, and remarks about what the speaker or \
someone else is doing are not, even when they sound like instructions, unless they clearly refer to \
the task.";

/// Local patch: one question to the request check (Jev). None when it is
/// off, has no key, or gives no answer.
async fn score(
    question: &str,
    instructions: &str,
    text: &str,
    conversation: &str,
    scripted: impl FnOnce() -> Option<f64>,
) -> Option<f64> {
    let setting = std::env::var_os("FOUNTAINDIVE_REQUEST_FILTER");
    if setting.as_ref().is_some_and(|v| v == "off") {
        return None;
    }
    if setting.as_ref().is_some_and(|v| v == "script") {
        let verdict = scripted()?;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        return Some(verdict);
    }
    let key = filter_key()?;
    let body = serde_json::json!({
        "model": "typesafe/jev-1.14",
        "state": {"heard": text, "conversation": conversation},
        "questions": {question: {"type": "noul", "instructions": instructions}}
    });
    let started = std::time::Instant::now();
    let reply = reqwest::Client::new()
        .post("https://openrouter.ai/api/v1/systemone")
        .bearer_auth(key)
        .json(&body)
        .timeout(std::time::Duration::from_millis(1500))
        .send()
        .await
        .ok()?;
    let value = reply.json::<serde_json::Value>().await.ok()?;
    let Some(p) = value["answers"][question]["noul"].as_f64() else {
        let error = value["error"]["message"].as_str().unwrap_or("no answer");
        tracing::warn!(error, question, "request check failed; letting the speech through");
        return None;
    };
    tracing::debug!(p, question, ms = started.elapsed().as_millis() as u64, "request check");
    Some(p)
}

/// Local patch: what the model is asked when it thinks a task is finished.
// Local patch: scoped to the current task (it went back to earlier, finished
// tasks and redid them).
// Local patch: a task whose last reply was a status or a [skip] to overheard
// speech ended without telling the user anything; the check now asks for it.
const TASK_CHECK: &str = "[task check, not from the user] This is the screen now. Is everything the \
user asked for in this task fully and correctly done, including anything they added or corrected while \
you worked? Only this task counts: requests from earlier in the conversation were separate tasks that are \
over; never check, redo or continue them, even if their results are no longer on screen or on disk. Judge \
the result, not the route: if you finished it in another app because the named app \
could not do it (and you say so), or within near-enough precision, that counts as done. If later words \
replaced the earlier request or moved on to something else, only the later words count: never go back to \
finish what the user dropped. Compare the result with each specific thing the request names (the kind of \
item, the place, the time, the format, how many): a result about something nearby does not count (for \
example reviews when prices were asked for, or this month when this week was). An answer to a request to \
search, look up or go online must come from a page read in this task. If anything is missing or wrong, \
fix it now with your tools. If it is all done and your last message to the user already gave the \
result, reply only: [skip]. If it did not (it was a status, or [skip] to something overheard), \
reply now with Done or the answer in one or two short sentences.";
const TASK_CHECK_ROUNDS: u8 = 2;
const ESCALATE_AFTER_STEPS: u32 = 80;

fn addressed<'a>(config: &ControlConfig, text: &'a str) -> Option<&'a str> {
    if !config.wake_enabled {
        return Some(text);
    }
    let wake_words: Vec<&str> = config
        .wake_words
        .iter()
        .map(|w| w.trim())
        .filter(|w| !w.is_empty())
        .collect();
    let end = wake_phrase_end(text, &wake_words)?;
    // The first-sentence cut is for a wake phrase found in the middle of
    // other speech. When the utterance starts with it, everything after it is
    // the user's command, however many sentences ("…open Notes. Then write a
    // list.").
    if word_spans(&text[..end]).len() <= 3 {
        return Some(text[end..].trim_start_matches(|c: char| !c.is_alphanumeric()));
    }
    Some(command_after(&text[end..]))
}

/// Local patch: greetings that can open a wake phrase ("hey dive").
const GREETINGS: [&str; 7] = ["hey", "hi", "hay", "hei", "okay", "ok", "yo"];

/// Word spans (byte ranges) of an utterance, split on anything that is not a
/// letter, digit or apostrophe, so "Hey-Dive," gives "Hey" and "Dive".
fn word_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = None;
    for (i, c) in text.char_indices() {
        let word = c.is_alphanumeric() || c == '\'';
        match (word, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                spans.push((s, i));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        spans.push((s, text.len()));
    }
    spans
}

/// Local patch: "Hey Dot, what's two plus two?" — the shape of a wake phrase
/// whose name whisper misheard beyond what `sounds_like` accepts. The
/// utterance must start with a greeting, then one short word (2–4 letters,
/// one vowel group) opening with d or t like the wake name, then a pause
/// (punctuation), then at least two more words. Such speech is not trusted
/// as said to Dive, but it is not discarded as media either: it goes to the
/// request filter like other speech without the wake word, without the
/// "Hey X,". Returns that command.
fn possible_wake(text: &str) -> Option<&str> {
    let spans = word_spans(text);
    let [(g0, g1), (w0, w1), (n0, _), _, ..] = spans[..] else {
        return None;
    };
    let greeting = text[g0..g1].to_lowercase();
    let word = text[w0..w1].to_lowercase();
    let vowels = |c: char| "aeiouy".contains(c);
    let groups = word
        .chars()
        .zip(std::iter::once(' ').chain(word.chars()))
        .filter(|&(c, prev)| vowels(c) && !vowels(prev))
        .count();
    let pause = text[w1..n0].chars().any(|c| ",.!?;:…-".contains(c));
    (GREETINGS.contains(&greeting.as_str())
        && text[..g0].trim().is_empty()
        && (2..=4).contains(&word.len())
        && word.chars().all(|c| c.is_ascii_lowercase())
        && matches!(word.chars().next(), Some('d' | 't'))
        && groups == 1
        && pause)
        .then(|| command_after(&text[w1..]))
}

/// Local patch: where the last wake phrase in the utterance ends. Whisper
/// often blends the user's "Hey Dive, …" with other voices into one final,
/// so the phrase is looked for anywhere, and it is often misheard ("Hey Tai"),
/// so besides the configured words a greeting followed by a word that sounds
/// like the wake name counts. A configured single word ("Dive, …") still
/// counts only at the start, where it cannot be an ordinary word in chatter.
fn wake_phrase_end(text: &str, wake_words: &[&str]) -> Option<usize> {
    let spans = word_spans(text);
    let words: Vec<String> = spans.iter().map(|&(a, b)| text[a..b].to_lowercase()).collect();
    let name = wake_words
        .first()
        .and_then(|w| w.split(|c: char| !c.is_alphanumeric()).rfind(|p| !p.is_empty()))
        .map(str::to_lowercase)
        .unwrap_or_else(|| "dive".into());
    let mut last = None;
    for i in 0..words.len() {
        // Configured wake words, word by word.
        for wake in wake_words {
            let parts: Vec<String> = wake
                .split(|c: char| !c.is_alphanumeric() && c != '\'')
                .filter(|p| !p.is_empty())
                .map(str::to_lowercase)
                .collect();
            if parts.is_empty() || (parts.len() == 1 && i > 0) || i + parts.len() > words.len() {
                continue;
            }
            if words[i..i + parts.len()] == parts[..] {
                last = Some(spans[i + parts.len() - 1].1);
            }
        }
        // A greeting, then a sound-alike of the name ("hey tai").
        if GREETINGS.contains(&words[i].as_str())
            && let Some(next) = words.get(i + 1)
            && sounds_like(next, &name)
        {
            last = Some(spans[i + 1].1);
        }
        // Run together ("heydive").
        if let Some(rest) = GREETINGS.iter().find_map(|g| words[i].strip_prefix(g))
            && sounds_like(rest, &name)
        {
            last = Some(spans[i].1);
        }
    }
    last
}

/// Local patch: does a short word sound like the wake name? The word and the
/// name are split into onset consonants, vowel and coda. The onsets must be
/// confusable stops (d, t, th all sound alike in fast speech), and then either
/// the vowel is in the name's "eye" family with no coda or a similar one
/// (die, tai, ty, dime, type), or the coda keeps the name's consonant
/// (dave, dove, diver, dives). Longer words are other names (David, Siri).
fn sounds_like(word: &str, name: &str) -> bool {
    fn split(word: &str) -> (&str, &str, &str) {
        let vowel = |(i, c): (usize, char)| "aeiou".contains(c) || (c == 'y' && i > 0);
        let start = word.char_indices().find(|&p| vowel(p)).map_or(word.len(), |(i, _)| i);
        let end = word[start..]
            .char_indices()
            .find(|&(i, c)| !vowel((start + i, c)))
            .map_or(word.len(), |(i, _)| start + i);
        (&word[..start], &word[start..end], &word[end..])
    }
    fn stop(onset: &str) -> bool {
        matches!(onset, "d" | "t" | "th" | "dh")
    }
    const EYE: [&str; 5] = ["i", "y", "ai", "ie", "ye"];
    if word == name {
        return true;
    }
    if !(2..=5).contains(&word.len()) || !word.chars().all(|c| c.is_ascii_lowercase()) {
        return false;
    }
    let (onset, vowel, coda) = split(word);
    let (name_onset, name_vowel, name_coda) = split(name);
    if !(stop(onset) && stop(name_onset)) || vowel.is_empty() {
        return false;
    }
    let eye = EYE.contains(&vowel) && EYE.contains(&name_vowel);
    let keeps_coda = name_coda.chars().next().is_some_and(|c| coda.starts_with(c))
        && matches!(&coda[1..], "" | "e" | "er" | "es" | "s" | "ers");
    (eye && matches!(coda, "" | "m" | "me" | "p" | "pe")) || (vowel.len() == 1 && keeps_coda)
}

/// Local patch: the command is what follows the wake phrase, up to the end
/// of that sentence: a blended transcript often goes on with other people's
/// words ("…what time is it in Tokyo? I think the meeting moved."). The cut is
/// at the first sentence end if at least two words precede it; otherwise the
/// rest is taken. Speech before the wake phrase was never the command.
fn command_after(rest: &str) -> &str {
    let rest = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
    let mut chars = rest.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if matches!(c, '.' | '?' | '!' | '。' | '？' | '！')
            && chars.peek().is_none_or(|&(_, next)| next.is_whitespace())
        {
            let sentence = &rest[..i + c.len_utf8()];
            if word_spans(sentence).len() >= 2 {
                return sentence;
            }
            break;
        }
    }
    rest
}

#[cfg(test)]
mod wake_phrase {
    use super::*;

    fn wake(text: &str) -> Option<String> {
        let config = ControlConfig {
            wake_enabled: true,
            wake_words: vec!["hey dive".into(), "dive".into()],
            ..Default::default()
        };
        addressed(&config, text).map(str::to_owned)
    }

    #[test]
    fn misheard_names_after_a_greeting_wake_and_other_names_do_not() {
        for name in [
            "dive", "di", "dai", "die", "dye", "dyve", "dave", "dove", "tai", "thai", "tie", "ty",
            "type", "dime", "diver", "dives",
        ] {
            assert_eq!(wake(&format!("Hey {name}, open Notes")).as_deref(), Some("open Notes"), "{name}");
        }
        for heard in ["hey-dive open Notes", "Heydive open Notes", "OK, Tai! open Notes"] {
            assert_eq!(wake(heard).as_deref(), Some("open Notes"), "{heard}");
        }
        for heard in [
            "hey guys open Notes",
            "hey there open Notes",
            "hey you open Notes",
            "hey siri open Notes",
            "hey mom open Notes",
            "hey David Attenborough is on",
            "okay then open Notes",
            "hi everyone open Notes",
            "we went for a dive last week",
        ] {
            assert_eq!(wake(heard), None, "{heard}");
        }
    }

    #[test]
    fn the_command_is_the_sentence_after_the_last_wake_phrase() {
        assert_eq!(
            wake(
                " So anyway I was telling him about the group he sent rather than the telling. Hey \
                 Tai, what time is it in Tokyo right now? I think the meeting moved to Thursday. \
                 Did you see the email?"
            )
            .as_deref(),
            Some("what time is it in Tokyo right now?")
        );
        assert_eq!(wake("Hey Dive, open Notes.").as_deref(), Some("open Notes."));
        assert_eq!(wake("Dive, click Save").as_deref(), Some("click Save"));
        assert_eq!(wake("hey dive stop. hey dive, open it now").as_deref(), Some("open it now"));
        assert_eq!(wake("Hey Dive, stop. And more").as_deref(), Some("stop. And more"));
        // The name alone: awake, with nothing to do yet.
        assert_eq!(wake("and then I said hey dive").as_deref(), Some(""));
        assert_eq!(wake("Hey, Dive.").as_deref(), Some(""));
    }
}

// A microphone owns at most one revision. A retraction, a different
// transcript or the next onset drops both the decision and its token.
struct AddressCheck {
    origin: ProposalOrigin,
    text: String,
    decision: BoxFuture<'static, bool>,
    accepted: Option<bool>,
    committed: bool,
    _cancel: tokio_util::sync::DropGuard,
}

pub(super) struct Microphone {
    // One recognizer may outlive a turn. Never rebind a late ASR final to
    // the generation that replaced its onset.
    started_in: Option<u64>,
    check: Option<AddressCheck>,
    /// Local patch: pre-filter verdicts in the order the speech was heard.
    screening: stream::FuturesOrdered<BoxFuture<'static, (String, Trust)>>,
    recent: SessionMemory,
    pub events: Output<SpeechEvent>,
    onset: SpeechOnset,
    _cancel: tokio_util::sync::DropGuard,
}

impl Microphone {
    pub(super) async fn next_event(
        &mut self,
        audio_sink: Option<mpsc::Sender<BrainInput>>,
    ) -> VoiceInput {
        if let Some(input) = audio_sink {
            // We are the only producer. Wait for space for this PCM
            // chunk plus the outstanding tool result and its frame, but do not
            // let a closed brain channel impersonate microphone EOF.
            let _ = input.reserve_many(3).await;
        }
        let screening = &mut self.screening;
        let screened = |(text, trust)| VoiceInput::Screened { text, trust };
        if let Some(check) = &mut self.check {
            if check.accepted.is_none() {
                tokio::select! {
                    biased;
                    Some(verdict) = screening.next(), if !screening.is_empty() => return screened(verdict),
                    accepted = &mut check.decision => check.accepted = Some(accepted),
                    event = self.events.next(), if !check.committed => return VoiceInput::Raw(event),
                }
            }
            if check.committed {
                let check = self.check.take().unwrap();
                return VoiceInput::Decided {
                    origin: check.origin,
                    text: check.text,
                    accepted: check.accepted == Some(true),
                };
            }
        }
        tokio::select! {
            biased;
            Some(verdict) = screening.next(), if !screening.is_empty() => screened(verdict),
            event = self.events.next() => VoiceInput::Raw(event),
        }
    }
}

impl Owner {
    pub(super) fn has_work(&self) -> bool {
        self.dialogue.is_some()
            || self.job.is_some()
            || self.playback.is_some()
            || self.speech.is_some()
    }

    fn deferred_withdrawn(&mut self) {
        if !self.command_acted {
            self.record_outcome(CommandOutcome::Cancelled);
        }
    }

    pub(super) fn apply_memory_snapshot(&mut self, snapshot: crate::config::MemorySnapshot) {
        if let Some(brain) = &mut self.dialogue {
            brain.memory_reload = Some(Arc::new(crate::config::EpochSnapshot {
                execution_mode: self.config.execution_mode,
                anchors: Default::default(),
                summary: self
                    .speech
                    .as_ref()
                    .map(|mic| mic.recent.summary())
                    .unwrap_or_default(),
                memory: Some(snapshot),
            }));
            brain.flush_memory();
        } else {
            self.pending_memory = Some(snapshot);
        }
    }

    /// Local patch: remember the request that begins a task, for the
    /// completion check. Later words reach the model as part of the same
    /// conversation, so nothing here joins or rewrites them.
    fn begin_task(&mut self, text: &str) {
        if RememberIntent::parse(text).is_some() || dictation(text).is_some() {
            return;
        }
        self.objective = Some((std::time::Instant::now(), text.trim().to_owned()));
        self.taken_over = false;
        self.task_steps = 0;
        self.typed_in_task = false;
        self.steered_in_task = false;
        self.last_step_sure = false;
        if crate::models::ESCALATED.swap(false, std::sync::atomic::Ordering::Relaxed) {
            tracing::info!("New task: back to the everyday model");
        }
    }

    /// Local patch: the latest lines of the exchange with the user, for the
    /// pre-filter, so a follow-up is judged against what came before it.
    fn remember_exchange(&mut self, line: String) {
        const KEEP: usize = 6;
        if self.exchange.len() == KEEP {
            self.exchange.pop_front();
        }
        self.exchange.push_back(line.chars().take(300).collect());
    }

    /// Local patch: a task the user asked for is running, so speech heard now
    /// is checked against it (`mid_task_verdict`); `filter_context` names
    /// the task for that check.
    fn task_under_way(&self) -> bool {
        // Local patch: a paused task counts too. TV dialogue ("I'm going to
        // go to the next one." at 0.65, " you" at 0.78 on the request check)
        // resumed a paused task twice; while a task waits, words must be
        // about it or read clearly as a request, as while it runs.
        (matches!(self.status.state, Running | Reviewing)
            || (self.status.state == Paused && self.suspended.is_some()))
            && !self.filler_turn
            && !self.quiet_check
            && self.objective.is_some()
    }

    /// Local patch: what the pre-filter is told about the exchange so far,
    /// so a follow-up ("the other one", "no, bigger") reads as a request.
    /// Speech the model did not act on is not part of it.
    fn filter_context(&self) -> String {
        let mut lines: Vec<String> = self.exchange.iter().cloned().collect();
        if (matches!(self.status.state, Running | Reviewing)
            || (self.status.state == Paused && self.suspended.is_some()))
            && !self.filler_turn
            && let Some((_, task)) = &self.objective
        {
            lines.push(format!("dive is working on: {task}"));
        }
        lines.join("\n")
    }

    /// Local patch: how heard words are put to the model.
    fn frame(&self, text: &str, trust: Trust) -> String {
        if trust == Trust::Addressed {
            return text.to_owned();
        }
        if self.interpreting {
            return format!("{HEARD_NEARBY} {text}");
        }
        let notes = speech_evidence(text);
        let base = if self.in_conversation() {
            SAID_IN_CONVERSATION
        } else if trust == Trust::Likely && notes.is_empty() {
            return format!("{SAID_PROBABLY} {text}");
        } else {
            SAID_MAYBE
        };
        if notes.is_empty() {
            return format!("{base} {text}");
        }
        format!("{}; {}] {text}", &base[..base.len() - 1], notes.join("; "))
    }

    /// Local patch: speech without the wake word that was not for Dive.
    fn room_missed(&mut self) {
        let now = std::time::Instant::now();
        self.room.retain(|at| now.duration_since(*at) < ROOM_WINDOW);
        self.room.push_back(now);
    }

    /// Local patch: the user is evidently talking to Dive: a task they asked
    /// for is under way or acted a moment ago.
    fn engaged(&self) -> bool {
        self.engaged_until
            .is_some_and(|until| std::time::Instant::now() < until)
            || (matches!(self.status.state, Running | Reviewing)
                && self.user_turn
                && !self.filler_turn)
    }

    /// Local patch: people near the Mac are talking to each other: recent
    /// speech without the wake word was not for Dive, at least twice, and
    /// the user is not in the middle of something with Dive. The bar for the
    /// next such speech rises, and the model is told.
    pub(super) fn in_conversation(&self) -> bool {
        !self.engaged()
            && self
                .room
                .iter()
                .filter(|at| at.elapsed() < ROOM_WINDOW)
                .count()
                >= 2
    }

    /// Local patch: a model turn is under way and can take a new user
    /// message without being cancelled.
    fn can_interject(&self) -> bool {
        // A duplex brain already hears the speech itself; its transcript
        // replaces the audio turn instead.
        matches!(self.status.state, Running | Reviewing)
            && !self.instant_turn
            && !self.models.capabilities.brain_audio_input
            && self
                .dialogue
                .as_ref()
                .is_some_and(|brain| !brain.dormant && brain.connected())
    }

    /// Local patch: the first request of a turn is still being prepared
    /// (its screenshot), so the model has not been asked yet.
    fn turn_opening(&self) -> bool {
        self.status.state == Running
            && !self.instant_turn
            && !self.models.capabilities.brain_audio_input
            && self.job.is_some()
            && self.dialogue.as_ref().is_none_or(|brain| brain.dormant)
    }

    /// Local patch: hand words to the running model as the next user message
    /// of the same conversation. Nothing is cancelled; the model gets them
    /// with the result of the step in flight and decides what they mean.
    fn interject(&mut self, text: String) {
        tracing::warn!("Speech during a task: passed to the model in the same conversation");
        let timeout = self.config.model_timeout;
        let brain = self.dialogue.as_mut().unwrap();
        if let Some(at) = brain.deadline {
            brain.deadline = Some(at.max(Instant::now() + timeout));
        }
        brain.pending_feedback.push_back(BrainInput::Text(text.clone()));
        brain.flush_input();
        self.interjected = true;
        self.owed.push(text);
        self.check_rounds = 0;
        self.steered_in_task = true;
    }

    /// Local patch: every utterance that may be for Dive ends here, whatever
    /// Dive is doing. Nothing is dropped for arriving at the wrong moment.
    async fn deliver(&mut self, text: String, trust: Trust) {
        // Local patch: muted means no turn, whatever is still in flight.
        if self.muted {
            tracing::warn!("Muted: heard speech starts nothing");
            return;
        }
        if trust == Trust::MediaPlaying {
            tracing::warn!("Ignored speech without the wake word: media playing");
            return;
        }
        // Local patch: only the wake word (or typed text, or a Confirm click)
        // marks words as surely the user's. Anything else starting or steering
        // the turn makes its sends ask first, prompts to AI apps included.
        self.overheard_turn = !(trust == Trust::Addressed && self.config.wake_enabled);
        // Local patch: whose words start this turn. The wake word (or no wake
        // word configured) quiets the room; speech without it counts as the
        // user's only when it reads like a request, cleanly, outside a
        // conversation between people.
        if trust == Trust::Addressed {
            self.room.clear();
        }
        // A possibly misheard wake phrase during media: the tag set when the
        // words were first classified travels with them here, whichever path
        // they took; it marks the turn they end up in, below (starting a
        // turn clears it first).
        let media_wake = trust == Trust::MediaWake;
        let trust = if media_wake { Trust::Unsure } else { trust };
        self.user_turn = trust == Trust::Addressed
            || (trust == Trust::Likely
                && !self.in_conversation()
                && speech_evidence(text.trim()).is_empty());
        // Dictation types the original ASR slice, so only the copies shown
        // to the model are trimmed.
        let said = text.trim().to_owned();
        if let Some(mic) = self.speech.as_mut() {
            mic.recent.append(format!("user: {said}"));
        }
        // Unsure speech joins the exchange only once the model acts on it.
        if matches!(trust, Trust::Addressed | Trust::Likely) && !self.speculating {
            self.remember_exchange(format!("user: {said}"));
        }
        // A turn that has just finished ends first, so these words start the
        // next turn instead of reaching a stream that is closing.
        if self.job.is_none()
            && self.playback.is_none()
            && let Some(brain) = &mut self.dialogue
            && brain.finished_now()
        {
            brain.finishing = brain.finishing.max(1);
            let _ = self.finish_if_idle().await;
        }
        let framed = self.frame(&said, trust);
        // A turn started by speech that may not have been for Dive, and not
        // yet acted on, is cheap to abandon: a clear request replaces it at
        // once instead of waiting behind it.
        let replace_filler = ((self.filler_turn && !self.command_acted && self.task_steps == 0)
            || self.quiet_check)
            && matches!(trust, Trust::Addressed | Trust::Likely)
            && self.status.state == Running;
        if replace_filler {
            tracing::warn!("A clear request replaces a turn started by unsure speech");
        } else if self.can_interject() {
            // Local patch (security review): once overheard words reach the
            // model the turn stays overheard, even if it answers them with
            // [skip]: a [skip] cannot be tied reliably to those words (it may
            // belong to a reply already under way), and asking too often is the
            // safe side.
            self.interject(framed);
            self.media_turn |= media_wake;
            return;
        } else if self.turn_opening() {
            tracing::info!("Speech while a request is being prepared: it follows that request");
            self.queued_speech.push(framed);
            self.media_turn |= media_wake;
            return;
        }
        // Local shortcuts run without the model only on speech that was
        // clearly meant for Dive.
        let local = matches!(trust, Trust::Addressed | Trust::Likely)
            && (RememberIntent::parse(&text).is_some()
                || dictation(&text).is_some()
                || (self.desktop.capabilities().capture && instant::parse(&text).is_some()));
        self.record_heard_prefix();
        // A speculative turn opens quietly whatever its label: nothing may
        // show before the pre-filter's verdict.
        let quiet = trust == Trust::Unsure || self.speculating;
        self.unsure_next = !local && quiet;
        if local || !matches!(self.status.state, Ready | Listening) || self.job.is_some() {
            let text = if local { text } else { framed };
            self.command(CommandOrigin::CommittedSpeech, text, None).await;
        } else {
            self.start_spoken_turn(framed);
        }
        self.unsure_next = false;
        self.filler_turn = !local && quiet && self.status.state == Running;
        self.media_turn |= media_wake;
    }

    /// Local patch: the heard words shown while the pre-filter decides.
    fn clear_heard(&mut self) {
        if self.has_partial {
            self.has_partial = false;
            self.feedback().send(HudCueKind::Partial(String::new()));
        }
    }

    /// Local patch: speech without the wake word, heard while idle, starts its
    /// turn at once, in parallel with the pre-filter: the screenshot and the
    /// model request go out while the filter decides. The turn opens with the
    /// idle look and the model's output is held unread, so nothing is shown
    /// or done before the verdict; a "not for Dive" verdict cancels it. In a
    /// noisy room (several drops in a row) it stops speculating until speech
    /// passes again, to bound the cost of requests that get thrown away.
    async fn speculate(&mut self, command: String) {
        const BACK_OFF_AFTER: u8 = 3;
        self.partial(command.clone());
        let local = RememberIntent::parse(&command).is_some()
            || dictation(&command).is_some()
            || (self.desktop.capabilities().capture && instant::parse(&command).is_some());
        if self.drops_in_a_row >= BACK_OFF_AFTER
            || !filter_will_score(&command)
            // Local patch: the speculative label presumes a clean request.
            || self.in_conversation()
            || !speech_evidence(&command).is_empty()
            || local
            || self.muted
            || self.ahead.is_some()
            || !matches!(self.status.state, Ready | Listening)
            || self.job.is_some()
            || (self.voice_grant.is_none() && self.authority.current_owner().is_some())
        {
            return;
        }
        let objective = self.objective.clone();
        // Sent with the label of a likely request, the common verdict; an
        // unsure verdict replaces it with a cautiously labelled request.
        self.speculating = true;
        self.deliver(command.clone(), Trust::Likely).await;
        self.speculating = false;
        if self.status.state == Running && self.filler_turn {
            tracing::debug!("speculative request started while the pre-filter decides");
            self.holding = true;
            if let Some(brain) = &mut self.dialogue
                && !brain.dormant
            {
                brain.set_held(true);
            }
            self.ahead = Some(command);
            self.ahead_final = true;
            self.ahead_named = false;
            self.ahead_verdict = None;
            self.objective_before = Some(objective);
        }
    }

    /// Local patch: speculation on the words so far. While the user is still
    /// speaking, a partial transcript that has held still for one interval
    /// (at least three words) starts a held model request for it, replacing
    /// an earlier one; without the wake word the pre-filter checks those
    /// words at the same time. Nothing the model sends is shown or run until
    /// the final transcript matches the words it was given and, without the
    /// wake word, the filter has passed them; then it takes effect at once.
    /// A final with other words cancels it and is sent as usual.
    async fn speculate_partial(&mut self, text: &str) {
        const MAX_PER_UTTERANCE: u8 = 3;
        const BACK_OFF_AFTER: u8 = 3;
        let (command, named) = match addressed(&self.config, text) {
            Some(rest) => (rest.to_owned(), true),
            None => (text.trim().to_owned(), false),
        };
        let key = speech_key(&command);
        let stable = self.draft_last.replace(key.clone()).as_ref() == Some(&key);
        let ours = self.holding && !self.ahead_final;
        let local = RememberIntent::parse(&command).is_some()
            || dictation(&command).is_some()
            || (self.desktop.capabilities().capture && instant::parse(&command).is_some());
        if !self.config.wake_enabled
            || !stable
            || key.split(' ').count() < 3
            || self.draft_requests >= MAX_PER_UTTERANCE
            || self.ahead.as_deref().map(speech_key) == Some(key.clone())
            || local
            || self.muted
            || self.interpreting
            || !(matches!(self.status.state, Ready | Listening) || ours)
            || (self.job.is_some() && !ours)
            || (!named
                && (!self.awake()
                    || self.media_playing()
                    || self.drops_in_a_row >= BACK_OFF_AFTER
                    || self.in_conversation()
                    || !speech_evidence(&command).is_empty()
                    || !filter_will_score(&command)))
            || (self.voice_grant.is_none() && self.authority.current_owner().is_some())
        {
            return;
        }
        if ours {
            self.cancel_speculation().await;
        }
        let objective = self.objective.clone();
        self.speculating = true;
        let trust = if named { Trust::Addressed } else { Trust::Likely };
        self.deliver(command.clone(), trust).await;
        self.speculating = false;
        self.follow_utterance();
        if self.status.state != Running || !self.filler_turn {
            return;
        }
        tracing::debug!(words = %key, "speculative request on a partial transcript");
        self.draft_requests += 1;
        self.holding = true;
        if let Some(brain) = &mut self.dialogue
            && !brain.dormant
        {
            brain.set_held(true);
        }
        self.ahead = Some(command.clone());
        self.ahead_final = false;
        self.ahead_named = named;
        self.ahead_verdict = None;
        self.objective_before = Some(objective);
        if !named {
            self.partial_screens.push(command.clone());
            let filter = request_filter(
                command,
                self.filter_context(),
                self.in_conversation(),
                self.task_under_way(),
            );
            if let Some(mic) = self.speech.as_mut() {
                mic.screening.push_back(filter);
            }
        }
    }

    /// Local patch: the rest of this utterance's transcripts belong to the
    /// current generation, even after a speculative turn was replaced.
    fn follow_utterance(&mut self) {
        let generation = self.status.generation_id;
        if let Some(mic) = self.speech.as_mut() {
            mic.started_in = Some(generation);
        }
    }

    /// Local patch: drop a held speculative turn without a trace.
    async fn cancel_speculation(&mut self) {
        let ours = std::mem::take(&mut self.holding);
        self.ahead = None;
        let objective = self.objective_before.take();
        if !ours {
            return;
        }
        tracing::debug!("speculative request cancelled");
        if let Some(objective) = objective {
            self.objective = objective;
        }
        let microphone = self.speech.take();
        let next = if microphone.is_some() { Listening } else { Ready };
        let _ = self.interrupt(next).await;
        if self.speech.is_none() {
            self.speech = microphone;
        }
        self.follow_utterance();
    }

    /// Local patch: let a held speculative turn take effect once its words
    /// are final and, without the wake word, the filter passed them.
    fn release_if_ready(&mut self) {
        if !self.holding
            || !self.ahead_final
            || !(self.ahead_named || self.ahead_verdict == Some(Trust::Likely))
        {
            return;
        }
        tracing::debug!("speculative request released");
        self.holding = false;
        self.ahead = None;
        self.objective_before = None;
        self.drops_in_a_row = 0;
        if let Some(brain) = &mut self.dialogue {
            brain.set_held(false);
        }
        if let Some((_, task)) = &self.objective {
            let line = format!("user: {task}");
            self.remember_exchange(line);
        }
    }

    /// Local patch: the final transcript of an utterance whose words were
    /// speculated on. Returns true when the final was handled here.
    async fn final_meets_draft(&mut self, command: &str, named: bool) -> bool {
        self.draft_last = None;
        self.draft_requests = 0;
        let key = speech_key(command);
        if self.holding && !self.ahead_final {
            if self.ahead.as_deref().map(speech_key) == Some(key.clone()) {
                self.ahead_final = true;
                self.clear_heard();
                self.release_if_ready();
                return true;
            }
            self.cancel_speculation().await;
        }
        // The filter already judged these exact words on a partial.
        if !named
            && let Some((words, trust)) = self.partial_verdict.take()
            && words == key
        {
            self.clear_heard();
            if trust == Trust::NotForDive {
                tracing::warn!("Ignored speech that was not for Dive");
                self.drops_in_a_row = self.drops_in_a_row.saturating_add(1);
                self.room_missed();
            } else {
                self.drops_in_a_row = 0;
                self.deliver(command.to_owned(), trust).await;
            }
            return true;
        }
        false
    }

    /// Local patch: the pre-filter's verdict on a speculative turn.
    async fn settle_speculation(&mut self, text: String, trust: Trust) {
        self.clear_heard();
        let ours = std::mem::take(&mut self.holding);
        let objective = self.objective_before.take();
        if trust != Trust::Likely {
            if trust == Trust::NotForDive {
                self.drops_in_a_row = self.drops_in_a_row.saturating_add(1);
                self.room_missed();
            } else {
                self.drops_in_a_row = 0;
            }
            if ours {
                tracing::warn!(?trust, "The speculative request was cancelled: its label no longer fits");
                if let Some(objective) = objective {
                    self.objective = objective;
                }
                let microphone = self.speech.take();
                let next = if microphone.is_some() { Listening } else { Ready };
                let _ = self.interrupt(next).await;
                if self.speech.is_none() {
                    self.speech = microphone;
                }
            }
            // Unsure: the model must see the cautious label, so the words go
            // out again as a fresh, cautiously labelled request.
            if trust != Trust::NotForDive && ours {
                self.deliver(text, trust).await;
            }
            return;
        }
        self.drops_in_a_row = 0;
        if ours {
            if let Some(brain) = &mut self.dialogue {
                brain.set_held(false);
            }
            if trust == Trust::Likely
                && let Some((_, task)) = &self.objective
            {
                let line = format!("user: {task}");
                self.remember_exchange(line);
            }
        }
    }

    fn start_spoken_turn(&mut self, text: String) {
        if self.acquire_voice_grant().is_err() {
            return;
        }
        if let Some(mic) = self.speech.as_mut() {
            mic.check = None;
        }
        self.begin_task(&text);
        self.repeats.reset();
        self.progress = gate::ProgressGuard::default();
        self.begin_turn();
        self.command_acted = false;
        self.command_origin = Some(CommandOrigin::CommittedSpeech);
        self.status.state = Running;
        // Local patch: see NEW_TASK_MARK.
        let text = if self.task_history {
            format!("{} {text}", crate::models::NEW_TASK_MARK)
        } else {
            text
        };
        self.task_history = true;
        self.prepare_brain(BrainInput::Text(text), None);
    }

    pub(super) async fn command(
        &mut self,
        origin: CommandOrigin,
        text: String,
        reply: Option<CommandReply>,
    ) {
        // Local patch: typed "wait", "pause", "stop" or "cancel" during a task
        // do what the same word said aloud does (they used to reach the model
        // as a new message, which cancelled the step and started a new turn).
        if !matches!(origin, CommandOrigin::CommittedSpeech | CommandOrigin::ProvisionalSpeech)
            && matches!(self.status.state, Running | Reviewing)
            && let Some(word) = stop_word(&text)
        {
            match word {
                StopWord::Wait => {
                    tracing::warn!("Pause cause: the user typed wait");
                    self.pause_why = Some(Some(super::session::Suspension::new(
                        "the user said to wait",
                        false,
                    )));
                    let _ = self.interrupt(Paused).await;
                }
                StopWord::Cancel => {
                    tracing::warn!("Pause cause: the user typed cancel");
                    self.pause_why = Some(None);
                    let _ = self.interrupt(Paused).await;
                }
                StopWord::Stop => {
                    tracing::warn!("Stop cause: the user typed stop");
                    let microphone = self.speech.take();
                    if self.interrupt(Listening).await.is_ok() {
                        self.speech = microphone;
                    }
                }
            }
            if let Some(reply) = reply {
                match reply {
                    CommandReply::Accepted(tx) => {
                        let _ = tx.send(Ok(()));
                    }
                    CommandReply::Terminal(tx) => {
                        let _ = tx.send(Ok(CommandOutcome::Cancelled));
                    }
                }
            }
            return;
        }
        // Local patch: words that arrive while a task runs or is paused add
        // to it: the request it began with is kept for the end-of-task check,
        // with the later words after it.
        // Local patch: only while a task runs. Words after a pause may be a
        // new request; joining them to the paused task's request made the
        // end-of-task check go back and redo the dropped task.
        // Local patch: a check running behind a shown answer is not a task
        // in progress: new words start a new task and cancel the check.
        let mid_task = matches!(self.status.state, Running | Reviewing) && !self.quiet_check;
        let earlier = mid_task.then(|| self.objective.clone()).flatten();
        // Local patch: a new instruction after a pause or stop is the user
        // handing control back, so start it instead of rejecting it.
        if matches!(self.status.state, Paused | Terminated) && self.require_monitor().is_ok() {
            tracing::info!(from = ?self.status.state, "New command resumes the session");
            let _ = self.resume().await;
        }
        let instant = if origin == CommandOrigin::CommittedSpeech
            && let Some(literal) = dictation(&text)
        {
            Some(Update::Ready(Action::Text(literal.into())))
        } else {
            self.desktop
                .capabilities()
                .capture
                .then(|| instant::parse(&text))
                .flatten()
        };
        let external_voice_grant = origin == CommandOrigin::CommittedSpeech
            && reply.is_some()
            && self.voice_grant.is_none()
            && self.authority.current_owner() == Some(GrantOwner::Voice);
        let error = if blocked(self.status.state) || !self.authority.is_active() {
            Some(ControlError::Blocked(self.status.state))
        } else if origin == CommandOrigin::CommittedSpeech
            && self.voice_grant.is_none()
            && !external_voice_grant
            && let Some(holder) = self.authority.current_owner()
        {
            Some(ControlError::Busy(holder))
        } else if !origin.can_remember() && gate::local_command(&text) {
            Some(ControlError::InvalidRequest(
                "Local command requires trusted input".into(),
            ))
        } else if text.trim().is_empty() {
            Some(ControlError::InvalidRequest("Empty command".into()))
        } else {
            instant.as_ref().and_then(|update| self.input_error(update))
        };
        if let Some(error) = error {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        self.begin_task(&text);
        if let Some((started, first)) = earlier
            && self.objective.is_some()
        {
            self.objective = Some((
                started,
                format!("{first}\" and then, while you worked: \"{}", text.trim()),
            ));
            self.steered_in_task = true;
        }
        if let Some(intent) = RememberIntent::parse(&text) {
            let temporary = origin == CommandOrigin::CommittedSpeech
                && self.voice_grant.is_none()
                && !external_voice_grant;
            if temporary && let Err(error) = self.acquire_voice_grant() {
                if let Some(reply) = reply {
                    reply.reject(error);
                }
                return;
            }
            let result = intent.persist(origin, &self.config.memory).await;
            if temporary {
                self.release_voice_grant();
            }
            match result {
                Ok(snapshot) => {
                    self.apply_memory_snapshot(snapshot);
                    self.overlay
                        .set_companion_outcome(CommandOutcome::Completed);
                    match reply {
                        Some(CommandReply::Accepted(tx)) => {
                            let _ = tx.send(Ok(()));
                        }
                        Some(CommandReply::Terminal(tx)) => {
                            let _ = tx.send(Ok(CommandOutcome::Completed));
                        }
                        None => {}
                    }
                }
                Err(error) => {
                    if let Some(reply) = reply {
                        reply.reject(error)
                    } else {
                        self.report_error(error)
                    }
                }
            }
            return;
        }
        let mut mic = self.speech.take();
        if let Some(microphone) = &mut mic {
            microphone.onset = SpeechOnset::default();
            microphone.check = None;
        }
        if matches!(self.status.state, Ready | Listening)
            && self.job.is_none()
            && self.dialogue.as_ref().is_some_and(|brain| brain.dormant)
        {
            self.partial(String::new());
            self.repeats.reset();
            self.progress = gate::ProgressGuard::default();
            self.status.state = Running;
        } else if let Err(error) = self.interrupt(Running).await {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        if origin == CommandOrigin::CommittedSpeech
            && !external_voice_grant
            && let Err(error) = self.acquire_voice_grant()
        {
            if let Some(reply) = reply {
                reply.reject(error);
            }
            return;
        }
        self.begin_turn();
        self.command_origin = Some(origin);
        // Local patch: typed or local commands are the user's own; spoken
        // ones keep what deliver decided.
        if !matches!(
            origin,
            CommandOrigin::CommittedSpeech | CommandOrigin::ProvisionalSpeech
        ) {
            self.overheard_turn = false;
            self.user_turn = true;
            self.room.clear();
        }
        self.command_acted = false;
        let reply = match reply {
            Some(CommandReply::Accepted(tx)) => Some(tx),
            Some(CommandReply::Terminal(tx)) => {
                self.terminal = Some((tx, CommandOutcome::Completed));
                None
            }
            None => None,
        };
        self.speech = mic;
        if self.speech.is_none() {
            self.listen();
        }
        let Some(update) = instant else {
            // Local patch: words said or typed while a task was paused are
            // part of the same conversation: the model sees the paused task
            // and decides whether they change it, add to it or replace it.
            let text = match self.suspended.take().filter(|s| !s.expired()) {
                Some(suspended) => {
                    let words = format!(
                        "{PAUSED_WORDS_MARK} (it stopped because {}; the user may have finished it, \
changed their mind or moved on). Continue that task only if these words say to; if they ask for \
something else, the paused task is dropped: do only what they ask and never go back to it] {text}",
                        suspended.reason
                    );
                    self.resumed_from = Some(suspended);
                    words
                }
                // Local patch: see NEW_TASK_MARK.
                None if !mid_task && self.task_history => {
                    format!("{} {text}", crate::models::NEW_TASK_MARK)
                }
                None => text,
            };
            self.task_history = true;
            self.prepare_brain(BrainInput::Text(text), reply);
            return;
        };
        self.hud_command = Some(Arc::from(text));
        self.submit_instant(update, reply).await;
    }

    pub(super) async fn submit_instant(&mut self, update: Update, reply: Option<Reply<()>>) {
        self.instant_turn = true;
        self.submit(
            Envelope {
                session_id: self.status.session_id.clone(),
                generation_id: self.status.generation_id,
                seq: self.status.next_seq,
                command_id: format!("instant-{}", self.status.next_seq),
                observation_id: self.local_observation_id(),
                scene_revision: self.status.scene_revision,
            },
            update,
            Destination {
                command_reply: reply,
                ..Destination::new(self.proposal_origin())
            },
        )
        .await;
    }

    pub(super) fn prepare_brain(&mut self, input: BrainInput, reply: Option<Reply<()>>) {
        // Local patch: the pill shows the request without its speech label.
        self.hud_command = match &input {
            BrainInput::Text(text) => {
                // Local patch: nor the new-task note.
                let text = text
                    .strip_prefix(crate::models::NEW_TASK_MARK)
                    .map_or(text.as_str(), str::trim_start);
                let shown = match text.trim_start().strip_prefix('[') {
                    Some(rest) => rest.split_once(']').map_or(text, |(_, rest)| rest),
                    None => text,
                };
                Some(Arc::from(shown.trim()))
            }
            _ => None,
        };
        // Local patch: a turn on unsure speech opens with the idle look and
        // no thinking cue; it shows only once the model acts.
        if self.unsure_next {
            self.filler_turn = true;
        }
        let quiet = self.filler_turn;
        // Local patch: a new request takes the last reply card away (a turn
        // on overheard speech does so only once it acts).
        if !quiet {
            self.dismiss_reply();
        }
        let mut work = self.work();
        let request = self.config.capture.clone();
        let scene = self.scene();
        let context = self.hud_context();
        let cues = self.feedback();
        self.active_command = None;
        let origin = self.proposal_origin();
        self.job = Some(Box::pin(async move {
            let result = async {
                work.wait(work.overlay.present_hud(scene, context)).await?;
                if !quiet {
                    cues.send(HudCueKind::Phase(HudPhase::Thinking));
                }
                if work.desktop.capabilities().capture {
                    // Local patch: a capture-stream frame when one is fresh.
                    work.capture_fresh(request).await?;
                    // Local patch: the first screenshot of a turn gets its
                    // element list too.
                    work.label_frame().await;
                }
                Ok(input)
            }
            .await;
            (work, Completion::Prompt(origin, reply, result))
        }));
    }

    fn stream_context(&self) -> Ctx {
        let mut ctx = self.context(CancellationToken::new());
        if self.models.capabilities.brain_audio_input || self.config.memory.enabled {
            // The transport takes a fixed Instant. For retained streams only the
            // owner can enforce the renewable turn deadline, so park that timer
            // beyond the session lifetime. Dropping either stream cancels it.
            ctx.deadline = Instant::now() + Duration::from_secs(u32::MAX.into());
        }
        ctx
    }

    pub(super) fn start_turn(&mut self, prompt: BrainInput) {
        if let Some(brain) = &mut self.dialogue
            && brain.dormant
            && brain.connected()
        {
            brain.dormant = false;
            brain.deadline = Some(Instant::now() + self.config.model_timeout);
            brain.bind_generation(self.status.generation_id);
        } else {
            self.dialogue = Some(self.open_brain());
        }
        // Local patch: a speculative turn's request goes out now, but what
        // the model sends back waits for the pre-filter's verdict. Set before
        // the request goes out, so a held turn never streams its steps.
        let holding = self.holding;
        self.dialogue.as_mut().unwrap().set_held(holding);
        self.dialogue.as_mut().unwrap().enqueue(
            prompt,
            self.last.as_ref(),
            self.status.scene_revision,
        );
        // Local patch: words heard while this request was being prepared
        // follow it as the next user messages.
        let queued = std::mem::take(&mut self.queued_speech);
        if !queued.is_empty() {
            let brain = self.dialogue.as_mut().unwrap();
            for text in queued {
                brain.pending_feedback.push_back(BrainInput::Text(text));
            }
            brain.flush_input();
            self.interjected = true;
        }
    }

    fn open_brain(&mut self) -> Dialogue {
        let (input, mut rx) = mpsc::channel(128);
        let unread_feedback = Arc::new(AtomicUsize::new(0));
        let feedback_drained = Arc::new(Notify::new());
        let mut ctx = self.stream_context();
        ctx.memory.snapshot = self.pending_memory.take();
        ctx.command_origin = self.command_origin;
        let authority = TurnAuthority::first(&ctx);
        let cancel = ctx.cancellation_token.clone().drop_guard();
        let deadline = Instant::now() + self.config.model_timeout;
        let unread = unread_feedback.clone();
        let drained = feedback_drained.clone();
        let inputs = stream::poll_fn(move |cx| {
            let item = rx.poll_recv(cx);
            if matches!(&item, Poll::Ready(Some(input)) if feedback(input))
                && unread.fetch_sub(1, Ordering::AcqRel) == 1
            {
                drained.notify_one();
            }
            item
        });
        // Local patch: whether this session's brain may stream-dispatch.
        super::super::feed::allow(&ctx.session_id, self.config.stream_dispatch);
        super::super::feed::hold(&ctx.session_id, false);
        let events = self.models.brain.open(ctx, inputs.boxed());
        Dialogue {
            playing: None,
            epoch: None,
            memory_reload: None,
            frames: TransmittedObservations::default(),
            input,
            events: events.fuse().peekable(),
            pending_feedback: VecDeque::new(),
            unread_feedback,
            feedback_drained,
            pending_audio: VecDeque::new(),
            finishing: 0,
            eof: false,
            deferred: VecDeque::new(),
            stream_generation: self.status.generation_id,
            opening_generation: self.status.generation_id,
            authority,
            execution_epoch: self.authority.epoch(),
            _cancel: cancel,
            deadline: Some(deadline),
            dormant: false,
            held: false,
            held_back: VecDeque::new(),
            elements: Default::default(),
        }
    }

    async fn stop_playback(&mut self) {
        self.audio_queue.clear();
        self.clear_playback();
        if let Some(audio) = &self.audio
            && let Err(error) = audio.flush_playback().await
        {
            self.report_error(error);
        }
    }

    fn record_heard_prefix(&mut self) {
        if let Some(playing) = self
            .dialogue
            .as_mut()
            .and_then(|brain| brain.playing.take())
            && let Some(audio) = &self.audio
        {
            audio.interrupted(crate::audio::heard_prefix(
                playing.key,
                playing.submitted,
                audio.playback_position(),
            ));
        }
    }

    async fn barge_in(&mut self) {
        self.record_heard_prefix();
        if let Some(pending) = &mut self.pending {
            if pending.withdraw(None) {
                self.record_outcome(CommandOutcome::Cancelled);
            }
            if let Some(brain) = &mut self.dialogue {
                brain.deferred.clear();
            }
            self.stop_playback().await;
            return;
        }
        if self.models.capabilities.brain_audio_input
            && let Some(mut brain) = self.dialogue.take()
        {
            // The opening PCM is already on this socket. Detach it during
            // cleanup so a drained job cannot reply to a withdrawn tool.
            let microphone = self.speech.take();
            brain.deferred.clear();
            brain.pending_feedback.clear();
            brain.frames = TransmittedObservations::default();
            // The old turn's frame is gone, but the retained connection still
            // requires delivery receipts. Legacy streams never start an epoch.
            if brain.epoch.is_some() {
                brain.frames.begin_epoch(None, self.status.scene_revision);
            }
            brain.finishing = 0;
            let voice = self.voice_grant.is_some();
            if self.interrupt(Running).await.is_ok() {
                if voice && let Err(error) = self.acquire_voice_grant() {
                    self.pause_with_error(error).await;
                    return;
                }
                self.begin_turn();
                brain.deadline = Some(Instant::now() + self.config.model_timeout);
                brain.authority.generation_id = self.status.generation_id;
                self.dialogue = Some(brain);
                self.speech = microphone;
                if let Err(error) = self.present().await {
                    self.pause_with_error(error).await;
                }
            }
            return;
        }
        self.interrupt_speech().await;
    }

    async fn interrupt_speech(&mut self) {
        tracing::warn!("Task cancelled: the microphone heard new sound while it was running");
        self.record_heard_prefix();
        // Local STT owns the start of the next utterance, even after closing
        // the previous HTTP brain.
        let microphone = self.speech.take();
        let state = if microphone.is_some() {
            Listening
        } else {
            Ready
        };
        if self.interrupt(state).await.is_ok() {
            self.speech = microphone;
        }
    }

    pub(super) fn respond(
        &mut self,
        mut reply: Destination,
        mut result: Result<ResultMsg, ControlError>,
    ) {
        if let Some(lease) = reply.grant.take() {
            self.authority.release(lease.id);
        }
        if reply.caller.is_none() && (self.instant_turn || reply.tool.is_some()) {
            match &result {
                Err(ControlError::Model(ModelError::Cancelled)) => {
                    self.record_outcome(CommandOutcome::Cancelled)
                }
                Ok(
                    ResultMsg::AppliedUnverified { .. }
                    | ResultMsg::Verified(Evidence {
                        verdict: Verdict::Uncertain { .. },
                        ..
                    }),
                ) => self.record_outcome(CommandOutcome::AppliedUnverified),
                Ok(ResultMsg::Planned { .. } | ResultMsg::Block(BlockOutcome::Planned { .. })) => {
                    self.record_outcome(CommandOutcome::Planned)
                }
                Ok(ResultMsg::Nack { .. }) if self.pending.is_some() => {}
                Ok(
                    ResultMsg::Verified(Evidence {
                        verdict: Verdict::Confirmed { .. },
                        ..
                    })
                    | ResultMsg::Executed { .. }
                    | ResultMsg::Block(BlockOutcome::Completed {
                        completed_steps: 1..,
                    }),
                ) => {
                    self.command_acted = true;
                    // Local patch: an unverified or failed step never counts.
                    self.last_step_sure = self.step_sure;
                }
                _ => self.record_outcome(CommandOutcome::Failed),
            }
            if !matches!(
                &result,
                Ok(ResultMsg::Verified(Evidence { verdict: Verdict::Confirmed { .. }, .. })
                    | ResultMsg::Executed { .. }
                    | ResultMsg::Block(BlockOutcome::Completed { completed_steps: 1.. }))
            ) {
                self.last_step_sure = false;
            }
            self.step_sure = false;
        }
        if let Ok(ResultMsg::Executed { timings, .. }) = &mut result {
            timings.queued = reply.queued;
        }
        // Local patch: what the step did to the screen travels with its result.
        let effect = if reply.tool.is_some() {
            self.step_effect.take()
        } else {
            None
        };
        if let (Some(command_id), Some(brain)) = (reply.tool, &mut self.dialogue)
            && brain.connected()
        {
            // Local patch: user words sent before this result travel with it.
            self.interjected = false;
            let result = match &result {
                Ok(msg) => msg.clone(),
                Err(error) => ResultMsg::Failed(error.to_string()),
            };
            brain.enqueue(
                BrainInput::ToolResult {
                    command_id,
                    result,
                    effect,
                },
                self.last.as_ref(),
                self.status.scene_revision,
            );
        }
        if let Some(caller) = reply.caller {
            let _ = caller.send(result);
        } else if reply.command_reply.is_some() || (self.instant_turn && self.pending.is_none()) {
            let outcome = result.and_then(|msg| match msg {
                ResultMsg::Failed(reason)
                | ResultMsg::AppliedUnverified { reason, .. }
                | ResultMsg::Block(BlockOutcome::Aborted { reason, .. }) => {
                    Err(ControlError::InvalidRequest(reason))
                }
                ResultMsg::Nack { reason, .. } if self.pending.is_none() => {
                    Err(ControlError::InvalidRequest(reason))
                }
                _ => Ok(()),
            });
            if let Some(caller) = reply.command_reply {
                let _ = caller.send(outcome);
            } else if let Err(error) = outcome {
                self.report_error(error);
            }
        }
    }

    async fn brain_error(&mut self, error: impl std::fmt::Display) {
        if let Some(pending) = &mut self.pending {
            pending.withdraw(None);
            self.record_outcome(CommandOutcome::Failed);
            self.dialogue = None;
            self.stop_playback().await;
            self.report_error(error);
        } else {
            self.pause_with_error(error).await;
        }
    }

    pub(super) async fn brain_event(&mut self, step: Result<BrainStep, String>) {
        // Local patch: the deadline is for a silent model, not for the whole
        // task. Every model step renews it, so long tasks are not cut off.
        // It never moves earlier: a step in flight may have pushed it past
        // its own deadline so that its result reaches the model first.
        if let Some(brain) = self.dialogue.as_mut()
            && let Some(at) = brain.deadline
        {
            brain.deadline = Some(at.max(Instant::now() + self.config.model_timeout));
        }
        let (event, origin) = match step {
            Ok(BrainStep::Cancelled) => {
                self.record_outcome(CommandOutcome::Cancelled);
                if let Some(pending) = &mut self.pending {
                    pending.withdraw(None);
                    self.dialogue = None;
                    self.stop_playback().await;
                } else {
                    tracing::warn!("Pause cause: model request was cancelled");
                    let _ = self
                        .interrupt_with(Paused, ModelError::Cancelled.into())
                        .await;
                }
                return;
            }
            Ok(BrainStep::Event(event, origin)) => {
                // Local patch: a task still going after many actions is stuck
                // for the cheap model; hand the rest to the stronger one.
                if matches!(event, BrainEvent::Update { .. }) {
                    // Local patch: the model acted, so it has taken up any
                    // words passed to it, and speech that started this turn
                    // was for Dive after all.
                    self.owed.clear();
                    self.resumed_from = None;
                    let was_quiet = std::mem::take(&mut self.filler_turn);
                    // Local patch: the check behind the answer found something
                    // to do: it shows as running from here.
                    let was_quiet_check = std::mem::take(&mut self.quiet_check);
                    if was_quiet && let Some((_, task)) = &self.objective {
                        let line = format!("user: {task}");
                        self.remember_exchange(line);
                    }
                    self.checking = false;
                    // Local patch: the model's words before this action are
                    // its status, shown as the action starts. Each step
                    // narrates afresh; the lines are never run together.
                    let status = status_text(&std::mem::take(&mut self.status_line));
                    if let Some(status) = &status {
                        self.hud_command = Some(Arc::from(status.as_str()));
                    }
                    // An action makes any reply on show out of date.
                    let dismissed = self.dismiss_reply();
                    if was_quiet || was_quiet_check || status.is_some() || dismissed {
                        let _ = self.present().await;
                    }
                    self.task_steps += 1;
                    if self.task_steps == ESCALATE_AFTER_STEPS
                        && let Some(stronger) = crate::models::escalation_model()
                        && !crate::models::ESCALATED.swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        tracing::warn!(
                            steps = self.task_steps,
                            model = %stronger,
                            "Escalating this task to the stronger model"
                        );
                    }
                }
                (event, origin)
            }
            Ok(BrainStep::Reject(envelope, origin)) => {
                self.respond(
                    Destination {
                        tool: Some(envelope.command_id),
                        ..Destination::new(origin)
                    },
                    Ok(self.nack("Too many queued updates")),
                );
                return;
            }
            Err(error) => {
                self.brain_error(error).await;
                return;
            }
        };
        if matches!(event, BrainEvent::Update { ref update, .. }
            if !matches!(update, Update::Cancelled(_) | Update::Ready(Action::Stop)))
            && self.spending_limit_reached()
        {
            self.pause_with_error("Session spending limit reached")
                .await;
            return;
        }
        // Local patch: text after the last tool call is the model's reply.
        if matches!(event, BrainEvent::Update { .. } | BrainEvent::Interrupted) {
            self.reply_buf.clear();
        }
        if matches!(event, BrainEvent::Finished) {
            tracing::debug!(chars = self.reply_buf.chars().count(), "reply text at finish");
                self.last_finish = Some(std::time::Instant::now());
        }
        if matches!(event, BrainEvent::Finished) {
            let reply = self.reply_buf.trim().to_owned();
            self.reply_buf.clear();
            self.said_something = shown_reply(&reply).is_some();
            // Each model response starts a fresh status line.
            self.status_line.clear();
            // Local patch: the model itself says when an ongoing job over
            // what it hears begins and ends.
            if reply.contains(LISTEN_OFF) {
                tracing::warn!("Listening job off");
                self.interpreting = false;
            } else if reply.contains(LISTEN_ON) {
                tracing::warn!("Listening job on: speech nearby goes to the model");
                self.interpreting = true;
            }
            // Local patch: the pill takes a few words, the card an answer;
            // a turn that has shown nothing yet answers on the card. A task
            // check repeats nothing already shown.
            let route = match route_reply(&reply) {
                ReplyRoute::Pill(text) if self.filler_turn => ReplyRoute::Card(text),
                ReplyRoute::Pill(_) if self.checking => ReplyRoute::Nothing,
                ReplyRoute::Card(text)
                    if self.checking
                        && self.shapes.iter().any(|shape| matches!(shape,
                            crate::overlay::OverlayShape::Label { text: shown, .. }
                                if shown.trim() == text.trim())) =>
                {
                    ReplyRoute::Nothing
                }
                route => route,
            };
            if let ReplyRoute::Pill(text) | ReplyRoute::Card(text) = &route {
                self.remember_exchange(format!("dive: {text}"));
            }
            match route {
                ReplyRoute::Nothing => {}
                ReplyRoute::Pill(text) => {
                    let shown: String = text.chars().take(PILL_STATUS_CHARS).collect();
                    self.hud_command = Some(Arc::from(shown));
                    let _ = self.present().await;
                }
                // Local patch: replies during a listening job (a translation,
                // a note) are shown like any other reply.
                ReplyRoute::Card(text) => {
                    let at = crate::desktop::NormPoint { x: 0.5, y: 0.12 };
                    self.shapes.retain(|shape| !matches!(shape, crate::overlay::OverlayShape::Label { at: p, .. } if (p.y - 0.12).abs() < 1e-6));
                    // The whole reply: the card wraps and sizes itself.
                    self.shapes.push(crate::overlay::OverlayShape::Label { at, text });
                    self.status.scene_revision += 1;
                    let _ = self.present().await;
                }
            }
        }
        match event {
            BrainEvent::FrameDelivery { epoch, delivery } => {
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch == Some(epoch) {
                    let revision = self.status.scene_revision;
                    let skipped = self.last.as_ref().filter(|frame| {
                        matches!(delivery, crate::frame::FrameDelivery::Unchanged { observation_id, .. }
                            if observation_id == frame.observation_id && brain.frames.visible_id(observation_id, revision).is_none())
                    });
                    brain.frames.acknowledge(delivery);
                    // Local patch: which element list reached the model.
                    brain.elements.delivered(delivery);
                    if let Some(frame) = skipped
                        && brain
                            .frames
                            .visible_id(frame.observation_id, revision)
                            .is_some()
                    {
                        // Count the actual RGBA payload suppressed before encoding.
                        self.bytes_avoided += frame.frame.as_raw().len() as u64;
                    }
                }
            }
            BrainEvent::EpochStarted {
                connection_id,
                prompt_epoch,
            } => {
                let brain = self.dialogue.as_mut().unwrap();
                let started = PromptEpoch {
                    connection_id,
                    prompt_epoch,
                };
                if brain.epoch != Some(started) {
                    brain
                        .frames
                        .begin_epoch(self.last.as_ref(), self.status.scene_revision);
                    brain.epoch = Some(started);
                    // Local patch: a new epoch may start from an empty
                    // history, without the old element list.
                    brain.elements.new_epoch();
                    brain.flush_memory();
                }
            }
            BrainEvent::BarrierReady(rotation) => {
                // The socket can revoke a grant without emitting a turn event.
                // Recheck each offer. An empty input queue excludes a queued grant.
                let brain = self.dialogue.as_mut().unwrap();
                if brain.epoch == Some(rotation.epoch())
                    && brain.idle()
                    && brain.pending_audio.is_empty()
                    && brain.input.capacity() == brain.input.max_capacity()
                    && self.job.is_none()
                    && self.pending.is_none()
                    && self.active_command.is_none()
                    && !self.has_partial
                    && self.playback.is_none()
                    && self.audio_queue.is_empty()
                    && !self.audio.as_ref().is_some_and(|audio| audio.is_playing())
                {
                    let _ = brain.input.try_send(BrainInput::RotateEpoch(rotation));
                }
            }
            BrainEvent::Update {
                mut envelope,
                update,
            } => {
                // Match the queued stream envelope before rebinding its generation.
                if matches!(update, Update::Cancelled(_))
                    && self
                        .dialogue
                        .as_mut()
                        .is_some_and(|brain| brain.prune(&envelope))
                {
                    self.deferred_withdrawn();
                    return;
                }
                if let Some(brain) = &self.dialogue {
                    brain.bind_turn(&mut envelope, &self.status);
                }
                if matches!(update, Update::Cancelled(_))
                    && let Some(pending) = &mut self.pending
                {
                    if pending.withdraw(Some(&envelope.command_id)) {
                        self.record_outcome(CommandOutcome::Cancelled);
                    }
                    return;
                }
                let tool = (!matches!(
                    update,
                    Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_)
                ))
                .then(|| envelope.command_id.clone());
                self.submit(
                    envelope,
                    update,
                    Destination {
                        tool,
                        ..Destination::new(origin)
                    },
                )
                .await;
            }
            BrainEvent::Audio(pcm) => {
                if self.audio.is_none() {
                    return;
                }
                let queued_samples: usize = self.audio_queue.iter().map(|(_, pcm)| pcm.len()).sum();
                if self.audio_queue.len() >= MAX_AUDIO_CHUNKS
                    || queued_samples.saturating_add(pcm.len()) > MAX_AUDIO_SAMPLES
                {
                    self.brain_error("Too many queued audio chunks").await;
                    return;
                }
                self.audio_queue.push_back((origin.turn_id, pcm));
                self.start_playback();
            }
            BrainEvent::Finished => {
                // Local patch: any check that ran behind the answer is over.
                self.quiet_check = false;
                // Local patch: the user said more after the model's last
                // request went out. The model answers those words next, in a
                // new turn of the same conversation; the task is not over.
                let live = self
                    .dialogue
                    .as_ref()
                    .is_some_and(|brain| !brain.dormant && brain.connected());
                // Nothing came from the model since those words were passed
                // on: whatever it was answering, it has not answered them.
                // Give them a fresh step of their own, with the full text,
                // rather than trusting that the stream will get to them.
                if live && !self.owed.is_empty() {
                    let owed = std::mem::take(&mut self.owed);
                    let unsure = owed.iter().all(|words| cautious(words));
                    let media = self.media_turn;
                    tracing::warn!("The turn ended without answering newer words: asking about them now");
                    self.unsure_next = unsure;
                    self.command(CommandOrigin::CommittedSpeech, owed.join("\n"), None)
                        .await;
                    self.unsure_next = false;
                    self.filler_turn = unsure && self.status.state == Running;
                    self.media_turn |= media;
                    return;
                }
                if self.interjected && live {
                    // The model's output since then belonged to its previous
                    // request; it answers the words next. Wait for that once.
                    self.interjected = false;
                    let timeout = self.config.model_timeout;
                    let brain = self.dialogue.as_mut().unwrap();
                    brain.deadline = Some(Instant::now() + timeout);
                    return;
                }
                // Local patch: the task loop. When the model says it is done
                // after acting, it gets a fresh screenshot and is asked to
                // check the result and fix anything missing or wrong.
                // Local patch: a further round only after the model changed
                // something in the previous one; looking and saying Done again
                // cost a whole model round trip for nothing.
                // Local patch: no check round when the last step's own result
                // already confirmed it (a script that succeeded, a change that
                // settled), the model told the user the result, and nobody
                // steered the task while it ran. A step with no visible
                // change, an unverified one, a [skip] or a correction keeps it.
                let confirmed = self.check_rounds == 0
                    && self.last_step_sure
                    && self.said_something
                    && !self.steered_in_task;
                if confirmed && self.command_acted {
                    tracing::debug!("task check skipped: the last step confirmed its effect");
                }
                if self.command_acted
                    && !confirmed
                    && (self.check_rounds == 0 || self.acted_since_check)
                    && !self.interpreting
                    // Local patch: after the user stepped in, they may have
                    // finished or moved on; never push the model to redo it.
                    && !self.taken_over
                    && self.check_rounds < TASK_CHECK_ROUNDS
                    && self.status.state == Running
                    && self.pending.is_none()
                    && self.dialogue.as_ref().is_some_and(|brain| !brain.dormant && brain.connected())
                {
                    self.check_rounds += 1;
                    self.command_acted = false;
                    self.acted_since_check = false;
                    self.checking = true;
                    tracing::debug!(round = self.check_rounds, "task check");
                    // Local patch: no 500 ms sleep here (it also held up the
                    // owner loop). The last action's frame was already taken
                    // after the screen settled, and the model has been
                    // thinking since.
                    let mut work = self.work();
                    let observation = work.capture_fresh(work.capture_request.clone()).await.ok();
                    if let Some(observation) = &observation {
                        self.last = Some(observation.clone());
                    }
                    let revision = self.status.scene_revision;
                    let brain = self.dialogue.as_mut().unwrap();
                    brain.deadline = Some(Instant::now() + self.config.model_timeout);
                    let check = match &self.objective {
                        Some((_, request)) => format!("{TASK_CHECK} The task began with: \"{request}\""),
                        None => TASK_CHECK.to_owned(),
                    };
                    let brain = self.dialogue.as_mut().unwrap();
                    brain.enqueue(BrainInput::Text(check), observation.as_ref(), revision);
                    // Local patch: the answer is already shown; the check runs
                    // behind it and shows only if it finds something to do.
                    self.quiet_check = true;
                    let _ = self.present().await;
                    return;
                }
                // Local patch: an overheard turn the model left alone is the
                // room talking; a task the user asked for keeps them engaged.
                if !self.holding {
                    if self.overheard_turn && self.task_steps == 0 && !self.said_something {
                        self.room_missed();
                    } else if self.user_turn && (self.task_steps > 0 || self.said_something) {
                        self.engaged_until = Some(std::time::Instant::now() + ENGAGED_FOR);
                    }
                }
                let brain = self.dialogue.as_mut().unwrap();
                if brain.dormant && brain.eof {
                    self.dialogue = None;
                } else {
                    brain.finishing += 1;
                }
            }
            BrainEvent::Interrupted => {
                let brain = self.dialogue.as_mut().unwrap();
                brain.advance_finished_turns();
                brain.authority.advance();
                self.barge_in().await;
            }
            BrainEvent::ToolWithdrawn {
                command_id,
                turn_id,
            } => {
                let Some(brain) = &mut self.dialogue else {
                    return;
                };
                let authority = &brain.authority;
                if authority.session_id != self.status.session_id
                    || authority.generation_id != self.status.generation_id
                {
                    return;
                }
                let tool = ToolCall {
                    command_id,
                    origin: ProposalOrigin { turn_id, ..origin },
                };
                if let Some(pending) = &mut self.pending
                    && pending.matches_withdrawal(&tool)
                {
                    pending.withdraw(None);
                    self.record_outcome(CommandOutcome::Cancelled);
                    return;
                }
                if self.active_command.as_ref() == Some(&tool) {
                    // Sibling calls in the same turn still need their own results.
                    brain.deferred.retain(|step| {
                        !step.envelope().is_some_and(|(e, queued_turn)| {
                            queued_turn == turn_id && e.command_id == tool.command_id
                        })
                    });
                    brain.deadline = Some(Instant::now() + self.config.model_timeout);
                    self.cancel_work();
                    self.audio_queue
                        .retain(|(chunk_turn, _)| *chunk_turn != turn_id);
                    let stop_audio = self.playing_turn == Some(turn_id);
                    if stop_audio {
                        self.clear_playback();
                    }
                    if self
                        .drain_cancelled(stop_audio, ModelError::Cancelled.into())
                        .await
                        .is_err()
                    {
                        tracing::warn!("Pause cause: could not drain a cancelled step");
                        let _ = self.interrupt(Paused).await;
                    } else {
                        self.start_playback();
                        self.feedback().send(HudCueKind::ActionFinished);
                    }
                    return;
                }
                let queued = brain.deferred.len();
                brain.deferred.retain(|step| {
                    !step.envelope().is_some_and(|(e, queued_turn)| {
                        queued_turn == turn_id
                            && e.command_id == tool.command_id
                            && e.session_id == authority.session_id
                            && (e.generation_id == authority.generation_id
                                || e.generation_id == brain.opening_generation
                                || e.generation_id == brain.stream_generation)
                    })
                });
                if brain.deferred.len() != queued {
                    self.deferred_withdrawn();
                }
            }
            BrainEvent::TextDelta(text) => {
                if !without_markers(&text).is_empty() {
                    self.owed.clear();
                }
                self.reply_buf.push_str(&text);
                // Local patch: the model's words are collected, not streamed
                // onto the pill: they become its status when the action they
                // describe starts, or its reply when the response finishes.
                self.status_line.push_str(&text);
                let _ = self.events.send(SessionEvent::Text(text));
            }
        }
    }

    pub(super) fn start_playback(&mut self) {
        if self.playback.is_none()
            && let Some((turn_id, pcm)) = self.audio_queue.pop_front()
            && let Some(audio) = self.audio.clone()
        {
            self.playing_turn = Some(turn_id);
            let brain = self.dialogue.as_mut().expect("queued brain audio");
            let epoch = brain.epoch.map(|e| e.prompt_epoch).unwrap_or_default();
            if brain
                .playing
                .as_ref()
                .is_none_or(|p| p.turn != turn_id || p.key.epoch != epoch)
            {
                static NEXT_OUTPUT: AtomicU64 = AtomicU64::new(1);
                brain.playing = Some(Playing {
                    turn: turn_id,
                    key: PlaybackKey {
                        epoch,
                        output_id: OutputId(NEXT_OUTPUT.fetch_add(1, Ordering::Relaxed)),
                    },
                    submitted: 0,
                });
            }
            let playing = brain.playing.as_mut().unwrap();
            playing.submitted += pcm.len();
            let key = playing.key;
            self.playback = Some(Box::pin(
                async move { audio.play_keyed_24k(key, pcm).await },
            ));
        }
    }

    pub(super) fn draining_audio(&self) -> bool {
        self.dialogue
            .as_ref()
            .is_some_and(|brain| brain.finishing > 0 && brain.idle())
            && self.job.is_none()
            && self.pending.is_none()
            && self.playback.is_none()
            && self.audio.as_ref().is_some_and(|audio| audio.is_playing())
    }

    pub(super) async fn finish_if_idle(&mut self) -> bool {
        if let Some(brain) = &self.dialogue
            && !brain.dormant
        {
            if brain.pending_feedback.len() > MAX_PENDING_FEEDBACK {
                self.brain_error("Too many pending responses").await;
                return false;
            }
            if brain.finishing == 0 || !brain.idle() {
                return false;
            }
        } else if self.turn.is_none() {
            return false;
        }
        if self.job.is_some() || self.pending.is_some() || self.playback.is_some() {
            return false;
        }
        if self.draining_audio() {
            return true;
        }
        // Standalone submissions keep the client's observation, work generation
        // and progress guard across calls, including a series of queued steps.
        if !self.instant_turn && self.dialogue.as_ref().is_none_or(|brain| brain.dormant) {
            self.settle_turn().await;
            return false;
        }
        // Keep the epoch channel available for local memory reloads between turns.
        if (self.models.capabilities.brain_audio_input || self.config.memory.enabled)
            && self
                .dialogue
                .as_ref()
                .is_some_and(|brain| brain.epoch.is_some() && brain.connected())
        {
            self.clear_turn();
            let brain = self.dialogue.as_mut().unwrap();
            brain.advance_finished_turns();
            brain.playing = None;
            brain.pending_audio.clear();
            brain.dormant = true;
            brain.deadline = None;
            brain.bind_generation(self.status.generation_id);
            self.progress = gate::ProgressGuard::default();
        } else if self.dialogue.is_some() {
            // The recognizer owns the next utterance, even as the old turn ends.
            let microphone = self.speech.take();
            self.retire_generation();
            self.speech = microphone;
        } else if self.instant_turn {
            self.status.generation_id += 1;
            self.repeats.reset();
            self.progress = gate::ProgressGuard::default();
            self.hud_command = None;
        }
        self.instant_turn = false;
        self.settle_turn().await;
        self.repause_unanswered().await;
        false
    }

    /// Local patch: words said while paused did not lead the model to act
    /// (it may have judged them not for it, or only answered a question), so
    /// the task it had paused stays paused instead of being forgotten.
    async fn repause_unanswered(&mut self) {
        if let Some(suspended) = self.resumed_from.take()
            && !suspended.expired()
            && matches!(self.status.state, Ready | Listening)
        {
            tracing::warn!("The paused task stays paused");
            let _ = self.interrupt(Paused).await;
            self.suspended = Some(suspended);
        }
    }
}

impl Owner {
    /// Local patch: awake means "Hey Dive" was said recently, or a task is
    /// under way; it then takes requests without the name.
    pub(super) fn awake(&self) -> bool {
        // Local patch: awake from launch until told to sleep (awake_until is
        // None only before the first sleep command, which sets `asleep`).
        !self.config.wake_enabled
            || matches!(self.status.state, Running | Reviewing)
            || !self.muted
            || self
                .awake_until
                .is_some_and(|until| std::time::Instant::now() <= until)
    }

    /// Local patch: other apps are playing sound, or stopped less than two
    /// seconds ago, and a wake word is configured: speech without it is then
    /// presumed to be that sound. Unknown (no detector, or macOS before 14.2)
    /// counts as not playing. Also the status flag for the pill ("Say 'Hey
    /// Dive' while media plays"). `FOUNTAINDIVE_MEDIA_GATE=off` (testing
    /// only) makes it always false; turns without the wake word still count
    /// as overheard for the send confirmation.
    pub(super) fn media_playing(&self) -> bool {
        const GRACE: std::time::Duration = std::time::Duration::from_secs(2);
        self.config.media_gate
            && self.config.wake_enabled
            && self
                .audio
                .as_ref()
                .and_then(|audio| audio.others_audible_at())
                .is_some_and(|at| at.elapsed() < GRACE)
    }

    /// Local patch: "go to sleep" is the spoken way to mute: the speech
    /// handler turns this request into the muted state.
    pub(super) fn sleep(&mut self) {
        self.interpreting = false;
        self.sleep_requested = true;
        self.awake_until = None;
        tracing::warn!("Asked to stop listening: muting");
    }

    /// What in this utterance is a request, if anything: everything after the
    /// wake word, or all of it while awake, and whether the wake word was
    /// said. Also handles going to sleep.
    fn heard(&mut self, text: &str) -> Option<(String, bool)> {
        // Local patch: listen around the clock; only an explicit "go to sleep"
        // (or closing the app) stops it.
        const AWAKE_FOR: std::time::Duration = std::time::Duration::from_secs(60 * 60 * 24 * 365);
        let wake = || Some(std::time::Instant::now() + AWAKE_FOR);
        if !self.config.wake_enabled {
            return Some((text.to_owned(), true));
        }
        if let Some(rest) = addressed(&self.config, text) {
            self.awake_until = wake();
            return Some((rest.to_owned(), true));
        }
        if !self.awake() {
            return None;
        }
        let plain: String = text
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || c.is_whitespace() || *c == '\'')
            .collect();
        let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        if matches!(
            plain.as_str(),
            "go to sleep" | "dive go to sleep" | "bye dive" | "goodbye dive" | "stop listening"
                | "dive stop listening"
        ) {
            self.sleep();
            return None;
        }
        self.awake_until = wake();
        Some((text.trim().to_owned(), false))
    }

    /// Local patch: open the model connection while idle, so the first spoken
    /// task does not wait for the realtime handshake (about two seconds).
    fn prewarm(&mut self) {
        if self.dialogue.is_none()
            && self.config.memory.enabled
            && std::env::var_os("FOUNTAINDIVE_NO_PREWARM").is_none()
        {
            let mut brain = self.open_brain();
            brain.dormant = true;
            brain.deadline = None;
            brain.bind_generation(self.status.generation_id);
            self.dialogue = Some(brain);
            tracing::debug!("prewarmed the model connection");
        }
    }

    pub(in crate::control) fn listen(&mut self) {
        self.prewarm();
        if self.muted {
            return;
        }
        let Some(audio) = self.audio.clone() else {
            return;
        };
        if !self.models.capabilities.speech_input {
            return;
        }
        let duplex = self.models.capabilities.brain_audio_input;
        let events = self.events.clone();
        // Local patch: every chunk of microphone audio proves the stream is
        // alive; the pill says "Listening" only while it keeps arriving.
        let level_at = self.mic_level_at.clone();
        self.mic_opened_at = Some(std::time::Instant::now());
        let pcm = audio
            .capture_16k()
            .inspect(move |chunk| {
                if let Err(error) = chunk {
                    tracing::warn!("Microphone stopped. {error}");
                    let _ = events.send(SessionEvent::Error(error.to_string()));
                }
            })
            .take_while(|chunk| futures::future::ready(chunk.is_ok()))
            .inspect({
                // Local diagnostic: microphone peak level about every 2 s.
                let mut samples = 0usize;
                let mut peak = 0i32;
                move |chunk| {
                    if let Ok(pcm) = chunk {
                        *level_at.lock().unwrap() = Some(std::time::Instant::now());
                        samples += pcm.len();
                        peak = peak.max(pcm.iter().map(|s| (*s as i32).abs()).max().unwrap_or(0));
                        if samples >= 32_000 {
                            tracing::debug!(peak, "microphone level");
                            samples = 0;
                            peak = 0;
                        }
                    }
                }
            })
            .filter_map(move |chunk| {
                // A duplex adapter distinguishes speaker echo from near-end speech.
                futures::future::ready(chunk.ok().filter(|_| duplex || !audio.is_playing()))
            })
            .boxed();
        let ctx = self.context(CancellationToken::new());
        self.speech = Some(Microphone {
            _cancel: ctx.cancellation_token.clone().drop_guard(),
            started_in: None,
            check: None,
            screening: stream::FuturesOrdered::new(),
            recent: SessionMemory::default(),
            onset: SpeechOnset::default(),
            events: crate::models::speech::open_controlled(
                self.models.speech.as_ref(),
                ctx,
                pcm,
                &self.config,
            ),
        });
        if self.status.state == Ready {
            self.status.state = Listening;
        }
    }

    pub(super) fn partial(&mut self, text: String) {
        // Local patch: a speculative turn keeps the live words on the pill.
        if (self.status.state != Listening && !self.holding)
            || (text.is_empty() && !self.has_partial)
        {
            return;
        }
        self.has_partial = !text.is_empty();
        self.feedback().send(HudCueKind::Partial(text));
    }

    fn check_address(&mut self, check_text: &str, command_text: String, committed: bool) {
        let token = CancellationToken::new();
        let mut ctx = self.context(token.clone());
        ctx.command_origin = Some(if committed {
            CommandOrigin::CommittedSpeech
        } else {
            CommandOrigin::ProvisionalSpeech
        });
        let origin = self.proposal_origin();
        let mic = self.speech.as_mut().unwrap();
        if command_text.trim().is_empty()
            || RememberIntent::parse(&command_text).is_some()
            || dictation(&command_text).is_some()
        {
            mic.check = None;
            return;
        }
        if let Some(check) = &mut mic.check
            && check.origin == origin
            && check.text == command_text
        {
            if committed && !check.committed {
                self.decider_calls_saved += 1;
            }
            check.committed = committed;
            return;
        }
        let deadline = ctx.deadline;
        let decision = self.models.decider.addressability_with_context(
            ctx,
            check_text.into(),
            mic.recent.recent_lines().to_vec(),
        );
        mic.check = Some(AddressCheck {
            origin,
            text: command_text,
            committed,
            accepted: None,
            _cancel: token.drop_guard(),
            decision: Box::pin(async move {
                matches!(
                    tokio::time::timeout_at(deadline, decision).await,
                    Ok(Ok(
                        AddressabilityVerdict::Command | AddressabilityVerdict::Uncertain
                    ))
                )
            }),
        });
    }

    pub(super) async fn speech_event(&mut self, input: VoiceInput) {
        let event = match input {
            VoiceInput::Raw(event) => {
                // Local patch: what the speech engine reports drives the
                // listening look (capturing speech, or failing); the owner
                // redraws it once the event has been handled.
                match &event {
                    Some(Ok(SpeechEvent::SpeechStarted)) => self.hearing = true,
                    Some(Ok(SpeechEvent::Partial(text))) if !text.is_empty() => {
                        self.hearing = true;
                        self.speech_failures = (0, None);
                    }
                    Some(Ok(SpeechEvent::Final(_))) => {
                        self.hearing = false;
                        self.speech_failures = (0, None);
                    }
                    Some(Ok(SpeechEvent::SpeechEnded)) => self.hearing = false,
                    Some(Err(_)) => {
                        self.hearing = false;
                        let (failures, since) = self.speech_failures;
                        self.speech_failures = (
                            failures.saturating_add(1),
                            since.or_else(|| Some(std::time::Instant::now())),
                        );
                    }
                    None => self.hearing = false,
                    _ => {}
                }
                event
            }
            VoiceInput::Decided {
                origin,
                text,
                accepted,
            } => {
                if !accepted
                    || !self.permits(&origin)
                    || self.status.state == Reviewing
                    || (self.voice_grant.is_none() && self.authority.current_owner().is_some())
                {
                    return;
                }
                self.deliver(text, Trust::Addressed).await;
                return;
            }
            VoiceInput::Screened { text, trust } => {
                // Local patch: a verdict on a partial transcript.
                if let Some(at) = self.partial_screens.iter().position(|t| *t == text) {
                    self.partial_screens.remove(at);
                    self.partial_verdict = Some((speech_key(&text), trust));
                    if self.holding && self.ahead.as_deref() == Some(text.as_str()) {
                        self.ahead_verdict = Some(trust);
                        if trust == Trust::Likely {
                            self.release_if_ready();
                        } else {
                            self.cancel_speculation().await;
                        }
                    }
                    return;
                }
                // Local patch: the verdict on speech whose turn already
                // started speculatively.
                if self.ahead.as_deref() == Some(text.as_str()) {
                    self.ahead = None;
                    self.settle_speculation(text, trust).await;
                    return;
                }
                if trust == Trust::NotForDive {
                    tracing::warn!("Ignored speech that was not for Dive");
                    self.drops_in_a_row = self.drops_in_a_row.saturating_add(1);
                    self.room_missed();
                    self.clear_heard();
                    return;
                }
                self.drops_in_a_row = 0;
                self.clear_heard();
                if self.voice_grant.is_none() && self.authority.current_owner().is_some() {
                    return;
                }
                self.deliver(text, trust).await;
                return;
            }
        };
        // Local patch: "stop" or "cancel" while a task is paused ends it.
        if self.status.state == Paused
            && self.suspended.is_some()
            && let Some(Ok(SpeechEvent::Partial(text) | SpeechEvent::Final(text))) = &event
            && matches!(
                stop_word(addressed(&self.config, text).filter(|s| !s.is_empty()).unwrap_or(text)),
                Some(StopWord::Stop | StopWord::Cancel)
            )
        {
            tracing::warn!("The paused task was stopped");
            self.suspended = None;
            if let Some(mic) = self.speech.as_mut() {
                mic.screening = stream::FuturesOrdered::new();
                mic.check = None;
            }
            return;
        }
        if matches!(self.status.state, Running | Reviewing)
            && let Some(Ok(speech)) = &event
        {
            if let SpeechEvent::Partial(text) | SpeechEvent::Final(text) = speech
                && let Some(next) = stop_word(
                    addressed(&self.config, text)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(text),
                )
            {
                // Local patch: stop at once and keep listening; "cancel"
                // pauses. Speech heard before the stop word is not acted on.
                if let Some(mic) = self.speech.as_mut() {
                    mic.screening = stream::FuturesOrdered::new();
                    mic.check = None;
                }
                if next == StopWord::Cancel {
                    tracing::warn!("Pause cause: heard the word cancel");
                    self.pause_why = Some(None);
                    let _ = self.interrupt(Paused).await;
                } else if next == StopWord::Wait {
                    tracing::warn!("Pause cause: the user said to wait");
                    self.pause_why = Some(Some(super::session::Suspension::new(
                        "the user said to wait",
                        false,
                    )));
                    let _ = self.interrupt(Paused).await;
                } else {
                    // Local patch: name the cause in the log; a stop used to
                    // leave no trace.
                    tracing::warn!(
                        partial = matches!(speech, SpeechEvent::Partial(_)),
                        "Stop cause: heard a stop word"
                    );
                    let microphone = self.speech.take();
                    if self.interrupt(Listening).await.is_ok() {
                        self.speech = microphone;
                    }
                }
                return;
            }
            if self.status.state == Reviewing
                && let Some(SpeechEvent::Final(text)) = event.as_ref().and_then(|e| e.as_ref().ok())
            {
                // Local patch: answer the confirmation out loud. With a wake
                // word configured, only a yes said with it confirms: anyone
                // nearby, or a video, can say "send it". Declining is safe and
                // needs no name.
                let named = addressed(&self.config, text).filter(|rest| !rest.is_empty());
                let plain: String = named
                    .unwrap_or(text)
                    .to_lowercase()
                    .chars()
                    .filter(|c| c.is_alphanumeric() || c.is_whitespace())
                    .collect();
                let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
                let yes = [
                    "yes", "yeah", "yep", "yup", "sure", "ok", "okay", "confirm", "confirmed",
                    "do it", "go ahead", "go for it", "yes please", "yes do it", "send it",
                    "approve", "approved", "allow", "proceed", "continue",
                ];
                let no = ["no", "nope", "dont", "don't", "do not", "no thanks", "deny", "skip"];
                let may_confirm = !self.config.wake_enabled || named.is_some();
                if let Some(id) = self.status.review_id {
                    if yes.contains(&plain.as_str()) && may_confirm {
                        tracing::warn!("Confirmed by voice");
                        self.activate_review(id, ReviewOrigin::Voice).await;
                        return;
                    }
                    if yes.contains(&plain.as_str()) {
                        tracing::warn!("A spoken yes without the wake word does not confirm");
                        return;
                    }
                    if no.contains(&plain.as_str()) {
                        tracing::warn!("Declined by voice");
                        // Cancelling retires the generation and drops the
                        // microphone; keep it so Dive goes on listening.
                        let microphone = self.speech.take();
                        let _ = self.cancel_review(id).await;
                        if self.speech.is_none() {
                            self.speech = microphone;
                        }
                        return;
                    }
                }
                // Anything else said during the review reaches the model
                // like other speech during a task (below). Without a wake
                // word the decider would only discard it during a review.
                if !self.config.wake_enabled {
                    if let Some(mic) = self.speech.as_mut() {
                        mic.check = None;
                    }
                    return;
                }
            } else if self.status.state == Reviewing {
                if let Some(mic) = self.speech.as_mut() {
                    mic.check = None;
                }
                return;
            }
        }
        let prompt = match event {
            Some(Ok(SpeechEvent::Partial(text))) => {
                let generation = self.status.generation_id;
                let mic = self.speech.as_mut().unwrap();
                if *mic.started_in.get_or_insert(generation) != generation {
                    return;
                }
                // Local patch: show the command without a spoken "Dive," in
                // front, whether or not Dive was already awake.
                let command = match addressed(&self.config, &text) {
                    Some(rest) => rest.to_owned(),
                    None if self.awake() => text.clone(),
                    None => String::new(),
                };
                // The decider only gates speech when no wake word is used.
                if !self.config.wake_enabled {
                    self.check_address(&text, command.clone(), false);
                }
                self.partial(command);
                self.speculate_partial(&text).await;
                return;
            }
            Some(Ok(SpeechEvent::Final(text))) => {
                tracing::warn!("Heard: {text:?}");
                self.partial(String::new());
                // Local patch: speech that began during the previous task is
                // still the user's next words; it is never dropped for that.
                self.speech.as_mut().unwrap().started_in = None;
                if !spoken_words(&text) {
                    tracing::debug!("dropped a transcript with no spoken words");
                    return;
                }
                let Some((command, named)) = self.heard(&text) else {
                    self.speech.as_mut().unwrap().check = None;
                    // Local patch: "stop listening" stops any task and mutes.
                    if std::mem::take(&mut self.sleep_requested) {
                        if matches!(self.status.state, Running | Reviewing | Paused) {
                            let _ = self.interrupt(Ready).await;
                        }
                        self.mute(true).await;
                    }
                    return;
                };
                if command.trim().is_empty() {
                    let _ = self.present().await;
                    self.speech.as_mut().unwrap().check = None;
                    return;
                }
                if !self.config.wake_enabled {
                    // Upstream: the configured decider gates speech, except
                    // for explicit local commands.
                    if RememberIntent::parse(&command).is_some() || dictation(&command).is_some() {
                        self.speech.as_mut().unwrap().check = None;
                        self.deliver(command, Trust::Addressed).await;
                    } else {
                        self.check_address(&text, command, true);
                    }
                    return;
                }
                self.speech.as_mut().unwrap().check = None;
                // Local patch: a possibly misheard wake phrase while other apps
                // play sound is classified here, once. Its words never release
                // a request started on a partial (or reuse a verdict on one):
                // any such request is cancelled and the words take the
                // media-wake path below.
                let media_wake = !named
                    && !self.interpreting
                    && self.media_playing()
                    && possible_wake(&text).is_some();
                if media_wake {
                    self.partial_verdict = None;
                    self.draft_last = None;
                    self.draft_requests = 0;
                    if self.holding && !self.ahead_final {
                        self.cancel_speculation().await;
                    }
                } else if self.final_meets_draft(&command, named).await {
                    return;
                }
                // Local patch: who is being addressed. With the wake word the
                // words are the user's. Without it, while Dive is working or
                // just after, or during a listening job, the words go to the
                // model labelled, at no extra model call. Otherwise the one
                // pre-filter screens out clear non-requests first, off the
                // owner loop.
                if named {
                    self.deliver(command, Trust::Addressed).await;
                } else if self.interpreting {
                    self.deliver(command, Trust::Unsure).await;
                } else if self.media_playing() && possible_wake(&text).is_none() {
                    self.deliver(command, Trust::MediaPlaying).await;
                } else {
                    // A probably misheard "Hey Dive," is left out of the words
                    // judged and sent; the speech stays untrusted.
                    // Whisper writes the words after "Hey X," in lower case;
                    // they still begin the user's sentence.
                    let command = possible_wake(&text).map_or(command, |rest| {
                        let mut chars = rest.chars();
                        chars.next().map_or_else(String::new, |first| {
                            first.to_uppercase().chain(chars).collect()
                        })
                    });
                    let filter = request_filter(
                        command.clone(),
                        self.filter_context(),
                        self.in_conversation(),
                        self.task_under_way(),
                    );
                    if media_wake {
                        // Local patch: with other apps playing sound, the
                        // Mac's own speakers are the likeliest source of a
                        // "Hey X, …": whatever the filter thinks (short of a
                        // drop), the words carry the media-wake tag: the model
                        // gets the cautious label, nothing starts before the
                        // verdict, and every desktop step of the turn asks.
                        let cautious = Box::pin(async move {
                            let (text, trust) = filter.await;
                            (text, if trust == Trust::NotForDive { trust } else { Trust::MediaWake })
                        });
                        self.speech.as_mut().unwrap().screening.push_back(cautious);
                    } else {
                        self.speech.as_mut().unwrap().screening.push_back(filter);
                        self.speculate(command).await;
                    }
                }
                return;
            }
            Some(Ok(SpeechEvent::SpeechEnded)) => {
                let mic = self.speech.as_mut().unwrap();
                mic.started_in = None;
                mic.check = None;
                self.partial(String::new());
                return;
            }
            Some(Ok(SpeechEvent::Audio(pcm)))
                if self.models.capabilities.brain_audio_input && !self.config.wake_enabled =>
            {
                if self.dialogue.as_ref().is_some_and(|brain| !brain.dormant)
                    && self.spending_limit_reached()
                {
                    self.pause_with_error("Session spending limit reached")
                        .await;
                    return;
                }
                let audio_playing = self.audio.as_ref().is_some_and(|audio| audio.is_playing());
                if self.job.is_none()
                    && self.playback.is_none()
                    && !audio_playing
                    && let Some(brain) = &mut self.dialogue
                    && brain.finished_now()
                {
                    brain.finishing = brain.finishing.max(1);
                    let _ = self.finish_if_idle().await;
                }
                if let Some(brain) = &mut self.dialogue
                    && !brain.dormant
                    && !brain.eof
                    && matches!(
                        self.authority.current_owner(),
                        None | Some(crate::control::GrantOwner::Voice)
                    )
                {
                    brain.send_audio(pcm);
                    return;
                }
                let gate = &mut self.speech.as_mut().unwrap().onset;
                if audio_playing {
                    *gate = SpeechOnset::default();
                    return;
                }
                let Some(onset) = gate.push(pcm) else {
                    return;
                };
                if self.voice_grant.is_none() && self.authority.current_owner().is_some() {
                    return;
                }
                self.partial(String::new());
                if self.job.is_some() || self.dialogue.as_ref().is_some_and(|brain| !brain.dormant)
                {
                    let microphone = self.speech.take();
                    if self.interrupt(Running).await.is_err() {
                        return;
                    }
                    self.speech = microphone;
                }
                if self.acquire_voice_grant().is_err() {
                    return;
                }
                self.begin_turn();
                BrainInput::Audio(onset)
            }
            Some(Ok(SpeechEvent::SpeechStarted)) => {
                // Local patch: a new utterance; one whose words were held
                // for a final that never came is dropped.
                self.draft_last = None;
                self.draft_requests = 0;
                if self.holding && !self.ahead_final {
                    self.cancel_speculation().await;
                }
                self.partial(String::new());
                self.speech.as_mut().unwrap().check = None;
                // Local patch: only a brain that takes the audio itself
                // (duplex) is barged in on by sound. Otherwise speech reaches
                // the running model as words, and the task is not cancelled
                // just because someone started talking.
                if self.status.state == Running
                    && !self.config.wake_enabled
                    && self.models.capabilities.brain_audio_input
                {
                    self.interrupt_speech().await;
                }
                if let Some(mic) = &mut self.speech {
                    mic.started_in = Some(self.status.generation_id);
                }
                return;
            }
            // Local patch: a dropped or timed-out transcription restarts the
            // microphone instead of ending listening for good.
            Some(Err(ModelError::DeadlineExceeded | ModelError::Transport(_))) => {
                if let Some(Err(error)) = &event {
                    tracing::warn!("Voice input hiccup, listening again: {error}");
                }
                self.partial(String::new());
                self.speech = None;
                self.listen();
                return;
            }
            None | Some(Err(_)) => {
                self.partial(String::new());
                if let Some(Err(error)) = event {
                    tracing::warn!("Voice input stopped. {error}");
                }
                self.speech = None;
                if self.status.state == Listening {
                    self.status.state = Ready;
                    let _ = self.present().await;
                }
                return;
            }
            _ => return,
        };
        self.command_acted = false;
        self.command_origin = None;
        // Local patch: raw audio to a duplex model carries no wake word.
        self.overheard_turn = true;
        self.status.state = Running;
        self.prepare_brain(prompt, None);
    }
}

/// Measure 10 ms windows across capture packets. Trigger after 100 ms of
/// voiced speech, allowing up to 100 ms between syllables, and keep the
/// preceding 300 ms of pre-roll.
struct SpeechOnset {
    recent: VecDeque<i16>,
    voiced: usize,
    active_span: usize,
    gap: usize,
    window: OnsetWindow,
    quiet: usize,
    quiet_energy: u64,
    last_voiced_rms: f64,
    floor: f64,
}

#[derive(Default)]
struct OnsetWindow {
    samples: usize,
    hits: usize,
    energy: u64,
}

impl OnsetWindow {
    fn rms(&self) -> f64 {
        (self.energy as f64 / self.samples as f64).sqrt()
    }

    fn voiced(&self, threshold: f64) -> bool {
        self.hits >= 2 && self.rms() >= threshold
    }
}

impl Default for SpeechOnset {
    fn default() -> Self {
        Self {
            recent: VecDeque::new(),
            voiced: 0,
            active_span: 0,
            gap: 0,
            window: OnsetWindow::default(),
            quiet: 0,
            quiet_energy: 0,
            last_voiced_rms: 0.,
            floor: Self::MIN_FLOOR,
        }
    }
}

impl SpeechOnset {
    const WINDOW: usize = 160;
    const ONSET: usize = 1_600;
    const PREROLL: usize = 4_800;
    const MAX_GAP: usize = 1_600;
    const MIN_FLOOR: f64 = 100.0;
    const MAX_FLOOR: f64 = 360.0;

    fn threshold(&self) -> f64 {
        2.8 * self.floor
    }

    fn reset_candidate(&mut self) {
        self.voiced = 0;
        self.active_span = 0;
        self.gap = 0;
        self.window = OnsetWindow::default();
        self.quiet = 0;
        self.quiet_energy = 0;
        self.last_voiced_rms = 0.;
    }

    fn background(&mut self, rms: f64) {
        if rms < self.threshold() {
            let alpha = if rms > self.floor { 0.08 } else { 0.12 };
            self.floor =
                (self.floor + alpha * (rms - self.floor)).clamp(Self::MIN_FLOOR, Self::MAX_FLOOR);
        }
        self.reset_candidate();
    }

    fn credit(&mut self, window: OnsetWindow) {
        self.voiced = (self.voiced + window.samples).min(Self::ONSET);
        self.gap = 0;
        if window.samples >= 2 {
            self.last_voiced_rms = window.rms();
        }
    }

    fn finish_window(&mut self, threshold: f64) {
        let window = std::mem::take(&mut self.window);
        if window.voiced(threshold) {
            self.credit(window);
        } else if self.voiced > 0 {
            self.gap += Self::WINDOW;
            if self.gap > Self::MAX_GAP {
                self.reset_candidate();
            }
        } else {
            self.background(window.rms());
        }
    }

    fn measure(&mut self, sample: i16) {
        let threshold = self.threshold();
        let amplitude = sample.unsigned_abs();
        let hit = f64::from(amplitude) >= threshold;
        if self.active_span == 0 && hit {
            self.window = OnsetWindow::default();
            self.active_span = 1;
        } else if self.active_span != 0 {
            self.active_span += 1;
        }
        self.window.samples += 1;
        self.window.hits += usize::from(hit);
        self.window.energy += u64::from(amplitude).pow(2);
        if self.window.samples == Self::WINDOW {
            self.finish_window(threshold);
        } else if self.voiced > 0
            && self.voiced + self.window.samples >= Self::ONSET
            && self.window.voiced(threshold)
        {
            self.voiced = Self::ONSET;
        }
    }

    fn close_tail(&mut self) {
        let window = std::mem::take(&mut self.window);
        let sustained = self.voiced > 0
            && self.gap == 0
            && window.samples == 1
            && window.hits == 1
            && window.rms() <= 4.0 * self.last_voiced_rms;
        // A single hit can continue a syllable, but cannot finish onset.
        if window.voiced(self.threshold()) || (sustained && self.voiced + 1 < Self::ONSET) {
            self.credit(window);
        } else if self.voiced == 0 {
            self.reset_candidate();
        } else {
            self.gap += window.samples;
        }
    }

    fn observe(&mut self, sample: i16) {
        // Hold a trailing valley apart until we know whether it spans 10 ms.
        let threshold = self.threshold();
        if self.active_span != 0 && f64::from(sample.unsigned_abs()) < threshold {
            self.quiet += 1;
            self.quiet_energy += u64::from(sample.unsigned_abs()).pow(2);
            if self.voiced == 0 && self.window.samples + self.quiet == Self::WINDOW {
                let combined_rms =
                    ((self.window.energy + self.quiet_energy) as f64 / Self::WINDOW as f64).sqrt();
                if self.window.hits < 2 || combined_rms < threshold {
                    self.background(combined_rms);
                    return;
                }
            }
            if self.quiet == Self::WINDOW && self.window.samples > 0 {
                self.close_tail();
            }
            if self.quiet >= Self::WINDOW && self.gap + self.quiet > Self::MAX_GAP {
                self.reset_candidate();
            }
            return;
        }
        let quiet = std::mem::take(&mut self.quiet);
        self.quiet_energy = 0;
        if self.voiced > 0 && quiet >= Self::WINDOW {
            self.gap += quiet;
            self.active_span += quiet;
        } else {
            // Short valleys belong in the RMS measurement, including those
            // split across packets. The original samples are in the pre-roll.
            for offset in (1..=quiet).rev() {
                self.measure(self.recent[self.recent.len() - 1 - offset]);
                if self.voiced == Self::ONSET {
                    return;
                }
            }
        }
        self.measure(sample);
    }

    fn push(&mut self, pcm: Vec<i16>) -> Option<Vec<i16>> {
        let mut samples = pcm.into_iter();
        while let Some(sample) = samples.next() {
            self.recent.push_back(sample);
            self.observe(sample);
            // Replaying a short valley can complete onset before the current
            // sample. Return its tail before trimming any more pre-roll.
            if self.voiced == Self::ONSET {
                self.reset_candidate();
                return Some(self.recent.drain(..).chain(samples).collect());
            }
            let keep = Self::PREROLL + self.active_span + self.quiet;
            if self.recent.len() > keep {
                self.recent.drain(..self.recent.len() - keep);
            }
        }
        None
    }
}

#[cfg(test)]
mod speech_onset {
    use super::SpeechOnset;

    const ONSET: usize = SpeechOnset::ONSET;
    const GAP: usize = SpeechOnset::MAX_GAP;
    const W: usize = SpeechOnset::WINDOW;
    const PREROLL: usize = SpeechOnset::PREROLL;

    #[test]
    fn slow_and_rapid_counting_words_trigger_the_gate() {
        // Recorded counting words credited 130-280 ms each, separated by
        // pauses longer than the old 40 ms limit.
        for word in [2_080, 2_400, 4_480] {
            for pause in [640, 7_200] {
                let mut gate = SpeechOnset::default();
                assert!(gate.push(vec![12; PREROLL]).is_none());
                let pcm = [vec![800; word], vec![0; pause]].concat();
                let captured = gate.push(pcm.clone()).expect("word should start a turn");
                assert!(captured.ends_with(&pcm), "{word} then {pause}");
            }
        }
    }

    #[test]
    fn words_shorter_than_the_old_gate_accumulate_across_a_natural_pause() {
        let mut gate = SpeechOnset::default();
        let pcm = [vec![600; ONSET / 2], vec![0; 800], vec![600; ONSET / 2]].concat();
        assert_eq!(gate.push(pcm.clone()), Some(pcm));
    }

    #[test]
    fn repeated_utterances_and_their_dips_do_not_raise_the_floor() {
        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![140; 16_000]).is_none());
        let floor = gate.floor;
        for _ in 0..4 {
            let utterance = [vec![600; ONSET / 2], vec![270; W * 4], vec![450; ONSET / 2]].concat();
            assert!(gate.push(utterance).is_some());
            assert_eq!(gate.floor, floor);
        }
    }

    #[test]
    fn quiet_syllables_keep_short_dips_without_counting_them_as_voice() {
        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![47; 5_127]).is_none());
        let utterance = [
            vec![450; 480],
            vec![80; 320],
            vec![600; 480],
            vec![55; 640],
            vec![500; ONSET - 480 - 480 - 1],
        ]
        .concat();
        for chunk in utterance.chunks(237) {
            assert!(gate.push(chunk.to_vec()).is_none());
        }
        let tail = vec![500, 17, 25];
        let pcm = gate.push(tail.clone()).expect("one onset of speech");
        assert_eq!(pcm, [vec![47; PREROLL], utterance, tail].concat());
    }

    #[test]
    fn a_valley_at_onset_preserves_the_full_pre_roll_and_packet_tail() {
        let mut gate = SpeechOnset::default();
        let pcm = [vec![7; PREROLL], vec![600; ONSET - 1], vec![0, 600, 19]].concat();
        let captured = gate.push(pcm.clone()).unwrap();
        assert_eq!(captured, pcm);
    }

    #[test]
    fn a_pause_longer_than_max_gap_breaks_the_run() {
        let mut gate = SpeechOnset::default();
        let candidate = ONSET - W;
        let pause = GAP + W + 1;
        assert!(gate.push(vec![20; PREROLL]).is_none());
        assert!(gate.push(vec![550; candidate]).is_none());
        assert!(gate.push(vec![20; pause]).is_none());
        assert_eq!(gate.voiced, 0);
        let fresh = vec![450; ONSET];
        let captured = gate.push(fresh.clone()).expect("a fresh run");
        assert_eq!(
            captured,
            [
                vec![20; PREROLL - candidate - pause],
                vec![550; candidate],
                vec![20; pause],
                fresh,
            ]
            .concat()
        );
    }

    #[test]
    fn a_mixed_window_neither_shortens_a_long_gap_nor_erases_a_quiet_syllable() {
        for level in [300, 4000] {
            for first in [640, 641, 720, 799] {
                let mut gate = SpeechOnset::default();
                let separated =
                    [vec![level; first], vec![0; GAP + W + 1], vec![level; first]].concat();
                assert!(
                    gate.push(separated).is_none(),
                    "{level}: {first} then long gap"
                );

                let mut gate = SpeechOnset::default();
                let needed = ONSET - first;
                let needed = needed + usize::from(needed % W == 1);
                let speech = [vec![level; first], vec![0; GAP], vec![level; needed]].concat();
                assert_eq!(
                    gate.push(speech.clone()),
                    Some(speech),
                    "{level}: {first} then max-gap quiet syllable"
                );
            }
        }
    }

    #[test]
    fn single_peaks_separated_by_a_pause_do_not_complete_onset() {
        for gap in [GAP / 2, GAP] {
            let mut gate = SpeechOnset::default();
            let pcm = [
                vec![600; ONSET - W],
                vec![0; W / 2],
                vec![600],
                vec![0; gap],
                vec![i16::MIN],
                vec![0; W - 1],
                vec![600],
            ]
            .concat();
            assert!(gate.push(pcm).is_none(), "{gap}");
        }
    }

    #[test]
    fn loud_partial_tail_is_retained_across_a_max_gap_pause() {
        for level in [4000, i16::MAX] {
            let mut gate = SpeechOnset::default();
            let pcm = [vec![level; ONSET - 1], vec![0; GAP], vec![level; 2]].concat();
            assert_eq!(gate.push(pcm.clone()), Some(pcm));
        }
    }

    #[test]
    fn quiet_gaps_at_max_gap_boundary_use_sample_boundaries() {
        for level in [300, 4000] {
            for first in [640, 641, 720, 799] {
                for gap in [GAP - 1, GAP, GAP + 1] {
                    let mut gate = SpeechOnset::default();
                    let needed = if gap <= GAP { ONSET - first } else { ONSET };
                    // With a one-sample remainder the last window needs a second hit.
                    let needed = needed + usize::from(needed % W == 1);
                    let pcm = [vec![level; first], vec![0; gap], vec![level; needed]].concat();
                    for chunk in pcm[..pcm.len() - 1].chunks(137) {
                        assert!(
                            gate.push(chunk.to_vec()).is_none(),
                            "{level}: {first} then {gap} quiet"
                        );
                    }
                    assert!(
                        gate.push(vec![level]).as_ref() == Some(&pcm),
                        "{level}: {first} then {gap} quiet"
                    );
                }
            }
        }
    }

    #[test]
    fn a_single_final_hit_cannot_trigger_on_the_following_silence() {
        let mut gate = SpeechOnset::default();
        let pcm = [vec![600; 799], vec![0; GAP], vec![600; 801]].concat();
        assert!(gate.push(pcm).is_none());
        assert_eq!((gate.voiced, gate.window.hits), (ONSET - 1, 1));
        assert!(gate.push(vec![0; W]).is_none());
    }

    #[test]
    fn opening_partial_window_preserves_the_exact_pause_length() {
        let mut gate = SpeechOnset::default();
        assert!(
            gate.push(
                [
                    vec![4000; W / 2],
                    vec![0; GAP + W + 1],
                    vec![4000; ONSET - W],
                ]
                .concat()
            )
            .is_none()
        );
        let mut gate = SpeechOnset::default();
        let pcm = [vec![4000; W / 2], vec![0; GAP], vec![4000; ONSET - W / 2]].concat();
        assert_eq!(gate.push(pcm.clone()), Some(pcm));
        let mut gate = SpeechOnset::default();
        assert!(
            gate.push([vec![4000; W / 2], vec![0; W / 2], vec![4000]].concat())
                .is_none()
        );
        assert_eq!((gate.voiced, gate.window.samples), (160, 1));
    }

    #[test]
    fn short_voiced_syllable_separates_two_max_gap_pauses() {
        let pcm = [
            vec![600; ONSET / 2],
            vec![0; GAP],
            vec![600; W / 2],
            vec![0; GAP],
            vec![600; ONSET - ONSET / 2 - W / 2],
        ]
        .concat();
        assert_eq!(SpeechOnset::default().push(pcm.clone()), Some(pcm));
    }

    #[test]
    fn isolated_spikes_do_not_extend_the_next_utterance() {
        // Even a full-scale impulse can exceed the RMS threshold on its own.
        for peak in [1_000, i16::MIN] {
            let mut gate = SpeechOnset::default();
            assert!(gate.push(vec![peak]).is_none());
            assert!(gate.push(vec![0; W - 1]).is_none());
            assert_eq!((gate.voiced, gate.active_span, gate.gap), (0, 0, 0));
            assert!(gate.push(vec![600; ONSET - 1]).is_none());
            assert!(gate.push(vec![600]).is_some());
        }
    }

    #[test]
    fn a_full_scale_impulse_cannot_complete_a_sustained_utterance() {
        for peak in [i16::MAX, i16::MIN] {
            for quiet in [W - 1, W, 2 * W, GAP - 1, GAP, GAP + 1] {
                let mut candidate = SpeechOnset::default();
                assert!(candidate.push(vec![600; ONSET - W]).is_none());
                assert!(candidate.push(vec![peak]).is_none());
                assert!(candidate.push(vec![0; quiet]).is_none());
                assert!(
                    candidate.push(vec![600; W - 1]).is_none(),
                    "{peak} then {quiet}"
                );
            }
        }
        let impulse = [vec![i16::MIN], vec![0; W - 1]].concat();
        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![600; ONSET - W]).is_none());
        assert!(gate.push(impulse.clone()).is_none());
        assert!(gate.push(vec![600; W - 1]).is_none());
        assert!(gate.push(vec![600]).is_some());

        let mut gate = SpeechOnset::default();
        assert!(gate.push(vec![600; ONSET - W]).is_none());
        assert!(gate.push(impulse.repeat(32)).is_none());
        assert!(gate.push(vec![600; ONSET - 1]).is_none());
        assert!(gate.push(vec![600]).is_some());
    }

    #[test]
    fn a_zero_crossing_at_a_window_edge_is_still_part_of_the_waveform() {
        let mut gate = SpeechOnset::default();
        let speech: Vec<_> = (0..ONSET)
            .map(|i| (600.0 * (std::f64::consts::TAU * i as f64 / 128.0).cos()) as i16)
            .collect();
        assert_eq!(gate.push(speech.clone()), Some(speech));
    }

    #[test]
    fn a_single_peak_during_a_dip_neither_counts_as_voice_nor_restarts_the_gap() {
        for offset in [0, 79, 159] {
            let mut gate = SpeechOnset::default();
            assert!(gate.push(vec![600; ONSET - W]).is_none());
            assert!(gate.push(vec![0; 800]).is_none());
            let mut impulse = vec![0; W];
            impulse[offset] = i16::MIN;
            assert!(gate.push(impulse).is_none());
            assert!(gate.push(vec![0; 800]).is_none());
            assert_eq!(gate.voiced, 0);
            assert!(gate.push(vec![600; ONSET - 1]).is_none());
            assert!(gate.push(vec![600]).is_some());
        }
    }

    #[test]
    fn steady_ambient_noise_and_a_step_up_stay_quiet() {
        let mut gate = SpeechOnset::default();
        // The peaks cross the instantaneous threshold, but each full window
        // measures about 188 RMS before the step and 501 RMS afterwards.
        for peak in [420, 1_120] {
            let noise = [peak, 0, 0, 0, 0, -peak, 0, 0, 0, 0].repeat(1_600);
            assert!(gate.push(noise).is_none());
        }
        assert_eq!(gate.floor, 360.0);
        assert!(gate.push(vec![1_100; ONSET]).is_some());
    }
}

#[cfg(test)]
mod reply_display {
    use super::{ReplyRoute, plain_text, route_reply, status_text};

    /// Local patch: replies that say nothing never reach the HUD.
    #[test]
    fn empty_marker_tag_and_comment_replies_are_nothing() {
        for reply in [
            "",
            " \n ",
            crate::models::NOTHING_TO_DO,
            "[Silent]",
            "[Silent][Silent]",
            "$[Silent][Silent]",
            "<!-- no tool call -->",
            "(no reply)",
            "[listening off]",
        ] {
            assert_eq!(route_reply(reply), ReplyRoute::Nothing, "{reply:?}");
            assert_eq!(status_text(reply), None, "{reply:?}");
        }
    }

    #[test]
    fn a_few_words_fit_the_pill_and_answers_go_to_the_card() {
        assert_eq!(route_reply("Done."), ReplyRoute::Pill("Done.".into()));
        assert_eq!(route_reply("<!-- x --> Done."), ReplyRoute::Pill("Done.".into()));
        let answer = "Done. Tomorrow has three meetings, none of them overlap.";
        assert_eq!(route_reply(answer), ReplyRoute::Card(answer.into()));
    }

    #[test]
    fn markdown_becomes_clean_text_with_line_breaks() {
        let reply = "**Tomorrow** has *three* meetings:\n\n\n1. Stand-up\n- `Design` review\n## Notes\nNone overlap.";
        let ReplyRoute::Card(text) = route_reply(reply) else {
            panic!("an answer goes to the card");
        };
        assert_eq!(
            text,
            "Tomorrow has three meetings:\n\n1. Stand-up\n• Design review\nNotes\nNone overlap."
        );
    }

    #[test]
    fn a_long_reply_reaches_the_card_whole() {
        let paragraph = "This paragraph explains one part of the answer in plain words. ".repeat(4);
        let reply = [paragraph.as_str(); 5].join("\n\n");
        assert!(reply.chars().count() >= 1_200);
        assert_eq!(route_reply(&reply), ReplyRoute::Card(plain_text(&reply)));
        let expected: Vec<&str> = reply.lines().map(str::trim_end).collect();
        assert_eq!(plain_text(&reply), expected.join("\n"));
    }

    #[test]
    fn the_status_is_the_latest_sentence_without_tags() {
        assert_eq!(status_text("Looking. Opening Freeform").as_deref(), Some("Opening Freeform"));
        assert_eq!(status_text("[Silent] Typing the title.").as_deref(), Some("Typing the title"));
    }
}

#[cfg(test)]
mod mid_task_speech {
    use super::{Trust, correction_cue, mid_task_verdict, request_verdict};

    /// Local patch: the logged case. TV dialogue scored 0.78 and 0.69 as a
    /// request and reached the model mid-task; it now has to be about the
    /// task as well.
    #[test]
    fn room_dialogue_during_a_task_is_kept_from_the_model() {
        let tv = "I'm going to go to the next one.";
        assert!(!correction_cue(tv));
        for p in [0.78, 0.69] {
            // The task question says it is not about the task.
            assert_eq!(mid_task_verdict(Some(p), Some(0.1), false, false), Trust::NotForDive);
            // The task question gave no answer: a mid score is not enough.
            assert_eq!(mid_task_verdict(Some(p), None, false, false), Trust::NotForDive);
            // Outside a task the request check alone decides, as before.
            assert_eq!(request_verdict(Some(p), false), Trust::Likely);
            // A clear command about something else is a new request and passes.
            assert_eq!(mid_task_verdict(Some(0.9), Some(0.1), false, false), Trust::Likely);
        }
    }

    #[test]
    fn corrections_and_task_talk_during_a_task_still_reach_the_model() {
        // About the task: passes with the request check's own label.
        assert_eq!(mid_task_verdict(Some(0.8), Some(0.9), false, false), Trust::Likely);
        assert_eq!(mid_task_verdict(Some(0.45), Some(0.9), false, false), Trust::Unsure);
        // No task answer: a correction opening or a clear request passes.
        for words in ["No, make it blue", "Actually, call it groceries", "don't save it", "Wait, not that one"] {
            assert!(correction_cue(words), "{words}");
            assert_eq!(mid_task_verdict(Some(0.7), None, true, false), Trust::Likely);
        }
        assert_eq!(mid_task_verdict(Some(0.9), None, false, false), Trust::Likely);
        // No check at all (off or failed): never deaf, cautiously labelled.
        assert_eq!(mid_task_verdict(None, None, false, false), Trust::Unsure);
        assert_eq!(mid_task_verdict(None, Some(0.9), false, false), Trust::Unsure);
        assert_eq!(mid_task_verdict(None, Some(0.1), false, false), Trust::NotForDive);
        // A confident "not a request" stays dropped.
        assert_eq!(mid_task_verdict(Some(0.2), Some(0.9), true, false), Trust::NotForDive);
    }

    #[test]
    fn correction_openers_are_whole_first_words() {
        for words in ["no", "Nope.", "NOT the red one", "Don’t close it", "stop scrolling", "instead use Pages"] {
            assert!(correction_cue(words), "{words}");
        }
        for words in ["Oh no, oh no.", "Nobody leaves.", "Notes is open", "I don't know.", "", "  ...  "] {
            assert!(!correction_cue(words), "{words}");
        }
    }
}
