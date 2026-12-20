//! Local patch: streamed dispatch. With `FOUNTAINDIVE_STREAM_DISPATCH=on` the
//! model's tool calls start running while the model is still writing them:
//! the brain hands each complete call to the owner at once, and the steps of
//! an `action_block` reach the owner's block runner through a [`BlockFeed`]
//! one at a time, as each step's JSON is complete.
//!
//! The owner publishes, per session, whether streamed dispatch is allowed
//! right now (the switch is on and the model's output is not held back for a
//! speculative turn). The brain reads that before it hands over its first
//! step; a held or switched-off session gets whole replies, as before.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use tokio::sync::Notify;

use super::ActionBlockStep;

/// The `FOUNTAINDIVE_STREAM_DISPATCH` switch, read once. Off unless set to
/// `on` (or `1`, `true`).
pub fn switch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_on("FOUNTAINDIVE_STREAM_DISPATCH"))
}

pub(crate) fn env_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "on" | "1" | "true" | "yes"
        )
    })
}

/// How an open block ended on the model's side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Close {
    /// The call's arguments are complete; every step has been fed.
    Complete,
    /// The reply stopped early or the rest was invalid; nothing more comes.
    Cut(String),
}

/// What the block runner gets next.
#[derive(Clone, Debug, PartialEq)]
pub enum Fed {
    Step(ActionBlockStep),
    Closed(Close),
}

#[derive(Default)]
struct State {
    steps: VecDeque<ActionBlockStep>,
    closed: Option<Close>,
    /// The owner stopped the block (a step was refused, needs review or
    /// failed, or the turn ended): the model's side stops reading.
    stopped: bool,
}

/// Steps of one `action_block` call, written by the brain while the model
/// streams and read by the owner's block runner.
#[derive(Default)]
pub struct BlockFeed {
    state: Mutex<State>,
    changed: Notify,
}

impl BlockFeed {
    pub fn push(&self, step: ActionBlockStep) {
        let mut state = self.state.lock().unwrap();
        if state.closed.is_none() {
            state.steps.push_back(step);
        }
        drop(state);
        self.changed.notify_waiters();
        self.changed.notify_one();
    }

    pub fn close(&self, close: Close) {
        let mut state = self.state.lock().unwrap();
        if state.closed.is_none() {
            state.closed = Some(close);
        }
        drop(state);
        self.changed.notify_waiters();
        self.changed.notify_one();
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed.is_some()
    }

    /// The owner gives up on the rest of the block.
    pub fn stop(&self) {
        self.state.lock().unwrap().stopped = true;
        self.changed.notify_waiters();
        self.changed.notify_one();
    }

    pub fn stopped(&self) -> bool {
        self.state.lock().unwrap().stopped
    }

    /// A step or the close, if one is ready.
    pub fn try_next(&self) -> Option<Fed> {
        let mut state = self.state.lock().unwrap();
        if let Some(step) = state.steps.pop_front() {
            return Some(Fed::Step(step));
        }
        state.closed.clone().map(Fed::Closed)
    }

    /// Steps already received but not taken.
    pub fn queued(&self) -> usize {
        self.state.lock().unwrap().steps.len()
    }

    /// Wait for the next step or the close.
    pub async fn next(&self) -> Fed {
        loop {
            let notified = self.changed.notified();
            if let Some(next) = self.try_next() {
                return next;
            }
            notified.await;
        }
    }

    /// Wait until the owner stops the block.
    pub async fn until_stopped(&self) {
        loop {
            let notified = self.changed.notified();
            if self.stopped() {
                return;
            }
            notified.await;
        }
    }
}

/// The brain's end of a feed. Dropping it without a close (the request
/// failed or was cancelled) closes the block as cut.
pub struct FeedWriter(pub Arc<BlockFeed>);

impl Drop for FeedWriter {
    fn drop(&mut self) {
        self.0.close(Close::Cut(
            "The model's reply ended before this block was complete".into(),
        ));
    }
}

/// The owner's end of a feed. Dropping it (the block ended or was replaced)
/// tells the brain to stop streaming it.
pub struct FeedReader(pub Arc<BlockFeed>);

impl Drop for FeedReader {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[derive(Clone, Copy, Default)]
struct Session {
    allowed: bool,
    held: bool,
}

#[derive(Default)]
struct Registry {
    sessions: HashMap<String, Session>,
    feeds: HashMap<(String, String), Weak<BlockFeed>>,
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

/// The owner says whether its session may stream-dispatch at all.
pub fn allow(session_id: &str, allowed: bool) {
    let mut registry = registry().lock().unwrap();
    // Bounded: an old session's entry is a few bytes; keep the latest ones.
    if registry.sessions.len() >= 64 && !registry.sessions.contains_key(session_id) {
        registry.sessions.clear();
    }
    registry
        .sessions
        .entry(session_id.to_owned())
        .or_default()
        .allowed = allowed;
}

/// The owner says whether its session's model output is held back.
pub fn hold(session_id: &str, held: bool) {
    if let Some(session) = registry().lock().unwrap().sessions.get_mut(session_id) {
        session.held = held;
    }
}

/// Whether the owner of this session has streamed dispatch switched on.
pub fn allowed(session_id: &str) -> bool {
    registry()
        .lock()
        .unwrap()
        .sessions
        .get(session_id)
        .is_some_and(|session| session.allowed)
}

/// Whether the brain may hand over a step of this session right now.
pub fn dispatchable(session_id: &str) -> bool {
    registry()
        .lock()
        .unwrap()
        .sessions
        .get(session_id)
        .is_some_and(|session| session.allowed && !session.held)
}

/// The brain registers a block's feed before it hands over the block's
/// first step, under the call's id.
pub fn register(session_id: &str, command_id: &str, feed: &Arc<BlockFeed>) {
    let mut registry = registry().lock().unwrap();
    registry.feeds.retain(|_, feed| feed.strong_count() > 0);
    registry.feeds.insert(
        (session_id.to_owned(), command_id.to_owned()),
        Arc::downgrade(feed),
    );
}

/// The owner takes the feed of a block it is starting, if it is streamed.
pub fn take(session_id: &str, command_id: &str) -> Option<FeedReader> {
    registry()
        .lock()
        .unwrap()
        .feeds
        .remove(&(session_id.to_owned(), command_id.to_owned()))
        .and_then(|feed| feed.upgrade())
        .map(FeedReader)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(ms: u64) -> ActionBlockStep {
        ActionBlockStep::Wait { ms }
    }

    #[tokio::test]
    async fn steps_arrive_in_order_and_the_close_follows_them() {
        let feed = Arc::new(BlockFeed::default());
        let writer = FeedWriter(feed.clone());
        let reader = feed.clone();
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            loop {
                match reader.next().await {
                    Fed::Step(step) => seen.push(step),
                    Fed::Closed(close) => return (seen, close),
                }
            }
        });
        writer.0.push(wait(1));
        tokio::task::yield_now().await;
        writer.0.push(wait(2));
        writer.0.close(Close::Complete);
        drop(writer);
        let (seen, close) = task.await.unwrap();
        assert_eq!(seen, [wait(1), wait(2)]);
        assert_eq!(close, Close::Complete);
    }

    #[test]
    fn a_dropped_writer_cuts_and_a_dropped_reader_stops() {
        let feed = Arc::new(BlockFeed::default());
        drop(FeedWriter(feed.clone()));
        assert!(matches!(feed.try_next(), Some(Fed::Closed(Close::Cut(_)))));
        feed.push(wait(1));
        assert_eq!(feed.queued(), 0, "nothing is accepted after the close");
        drop(FeedReader(feed.clone()));
        assert!(feed.stopped());
    }

    #[test]
    fn only_allowed_unheld_sessions_dispatch_and_feeds_are_taken_once() {
        assert!(!dispatchable("feed-test-unknown"));
        allow("feed-test", true);
        assert!(dispatchable("feed-test"));
        hold("feed-test", true);
        assert!(!dispatchable("feed-test"));
        hold("feed-test", false);
        allow("feed-test", false);
        assert!(!dispatchable("feed-test"));
        let feed = Arc::new(BlockFeed::default());
        register("feed-test", "call", &feed);
        assert!(take("feed-test", "other").is_none());
        assert!(take("feed-test", "call").is_some());
        assert!(take("feed-test", "call").is_none());
    }
}
