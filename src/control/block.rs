//! Bounded proposals. Each elementary step still needs its own admission decision.

use std::{ops::ControlFlow, time::Duration};

use serde::{Deserialize, Serialize};

use super::{Action, ControlError, ControlValidation, Reason, ResultMsg, SessionState};
use crate::{desktop::MouseButton, models::Target, overlay::PreviewGeometry};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Vec<ActionBlockStep>")]
pub struct ActionBlock(Vec<ActionBlockStep>);

impl ActionBlock {
    // Local patch: was 3. Known steps in one decision (a whole drawing
    // stroke set, a form) cut model round trips, the main cost per action.
    // Local patch: was 10. Filling a five-row table took 16 steps; the
    // block was refused and sent again in three parts (two extra turns).
    pub const MAX_STEPS: usize = 20;

    pub fn new(steps: Vec<ActionBlockStep>) -> Result<Self, ControlError> {
        let block = Self(steps);
        ControlValidation::action_block(&block)?;
        Ok(block)
    }

    pub fn steps(&self) -> &[ActionBlockStep] {
        &self.0
    }

    pub fn into_steps(self) -> Vec<ActionBlockStep> {
        self.0
    }
}

impl TryFrom<Vec<ActionBlockStep>> for ActionBlock {
    type Error = ControlError;

    fn try_from(steps: Vec<ActionBlockStep>) -> Result<Self, Self::Error> {
        Self::new(steps)
    }
}

fn default_mouse_button() -> MouseButton {
    MouseButton::Left
}

fn default_click_count() -> u8 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionBlockStep {
    Move {
        target: Target,
    },
    Click {
        target: Target,
        #[serde(default = "default_mouse_button")]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u8,
    },
    TypeText {
        text: String,
    },
    PressKey {
        chord: Vec<String>,
    },
    Scroll {
        target: Target,
        delta: i32,
    },
    Wait {
        ms: u64,
    },
    /// Local patch: drag from one point to another, so several shapes can be
    /// placed or joined in one model step.
    Drag {
        from: Target,
        to: Target,
    },
    /// Local patch: act on a numbered element; see [`Action::Element`].
    Element {
        number: u32,
        action: super::ElementVerb,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

impl From<ActionBlockStep> for Action {
    fn from(step: ActionBlockStep) -> Self {
        match step {
            ActionBlockStep::Move { target } => Self::Move { target },
            ActionBlockStep::Click {
                target,
                button,
                count,
            } => Self::Click {
                target,
                button,
                count,
            },
            ActionBlockStep::TypeText { text } => Self::Text(text),
            ActionBlockStep::PressKey { chord } => Self::Key { chord },
            ActionBlockStep::Scroll { target, delta } => Self::Scroll { target, delta },
            ActionBlockStep::Wait { ms } => Self::Wait(Duration::from_millis(ms)),
            ActionBlockStep::Drag { from, to } => Self::Drag { from, to },
            ActionBlockStep::Element {
                number,
                action,
                text,
            } => Self::Element {
                number,
                action,
                text,
                element: None,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum BlockOutcome {
    Planned {
        planned_steps: usize,
    },
    Completed {
        completed_steps: usize,
    },
    Aborted {
        completed_steps: usize,
        planned_steps: usize,
        state: SessionState,
        reason: Reason,
    },
}

/// The owner holds exactly one cursor while an elementary job is in flight.
/// Removing it discards the tail, including when a step enters review.
pub(super) struct BlockRun {
    remaining: std::collections::VecDeque<ActionBlockStep>,
    observation_id: Option<u64>,
    total: usize,
    completed: usize,
    previews: Vec<super::ConfirmPreview>,
    /// Local patch: streamed dispatch. The rest of the block is still being
    /// written by the model and arrives through this feed.
    feed: Option<super::feed::FeedReader>,
    closed: Option<super::feed::Close>,
    discarded: bool,
}

impl BlockRun {
    pub fn start(
        block: ActionBlock,
        observation_id: Option<u64>,
        feed: Option<super::feed::FeedReader>,
    ) -> (Self, super::Update) {
        let mut remaining: std::collections::VecDeque<_> = block.into_steps().into();
        let total = remaining.len();
        let first = remaining.pop_front().expect("validated nonempty block");
        (
            Self {
                remaining,
                observation_id,
                total,
                completed: 0,
                previews: Vec::new(),
                feed,
                closed: None,
                discarded: false,
            },
            super::Update::Ready(first.into()),
        )
    }

    /// Local patch: the feed to wait on when the received steps have all run
    /// and the model has not finished the block yet.
    pub fn feed(&self) -> Option<std::sync::Arc<super::feed::BlockFeed>> {
        self.feed.as_ref().map(|feed| feed.0.clone())
    }

    /// Local patch: move the steps that have arrived meanwhile into the run.
    fn pull(&mut self) {
        let Some(feed) = self.feed.as_ref().filter(|_| !self.discarded) else {
            return;
        };
        while self.closed.is_none()
            && let Some(next) = feed.0.try_next()
        {
            match next {
                super::feed::Fed::Step(step) => {
                    self.total += 1;
                    self.remaining.push_back(step);
                }
                super::feed::Fed::Closed(close) => self.closed = Some(close),
            }
        }
    }

    /// Local patch: what the block runner does with a step or close that
    /// arrived while it waited.
    pub fn fed(
        &mut self,
        fed: super::feed::Fed,
        state: SessionState,
    ) -> ControlFlow<ResultMsg, Option<super::Update>> {
        match fed {
            super::feed::Fed::Step(step) if !self.discarded => {
                self.total += 1;
                self.remaining.push_back(step);
            }
            super::feed::Fed::Step(_) => {}
            super::feed::Fed::Closed(close) => self.closed = Some(close),
        }
        self.after_step(state)
    }

    /// Local patch: the 1-based number of the step in flight.
    pub fn current_step(&self) -> usize {
        self.completed + 1
    }

    /// Local patch: no received step is waiting behind the one in flight.
    pub fn on_last_step(&self) -> bool {
        self.remaining.is_empty()
    }

    pub fn observation_id(&self) -> Option<u64> {
        self.observation_id
    }

    pub fn next(&mut self) -> Option<super::Update> {
        self.pull();
        self.remaining
            .pop_front()
            .map(|step| super::Update::Ready(step.into()))
    }

    pub fn preview(
        &mut self,
        preview: Option<super::ConfirmPreview>,
        monitors: &[crate::desktop::MonitorInfo],
    ) {
        if let Some(mut preview) = preview {
            // Draw a path between successive spatial steps without adding a
            // badge for the connector or renumbering intervening waits/keys.
            if let Some(last) = self.previews.last()
                && let PreviewGeometry::Target(target) = preview.geometry
            {
                let from = match last.geometry {
                    PreviewGeometry::Target(previous) => previous.point,
                    PreviewGeometry::Drag { to, .. } => to,
                };
                let to = target.point;
                if from != to
                    && (monitors.is_empty()
                        || monitors.iter().any(|m| {
                            m.bounds.contains(from.0, from.1) && m.bounds.contains(to.0, to.1)
                        }))
                {
                    preview.geometry = PreviewGeometry::Drag { from, to };
                }
            }
            preview.step_index = std::num::NonZeroUsize::new(self.total - self.remaining.len());
            self.previews.push(preview);
        }
    }

    pub fn take_previews(&mut self) -> Vec<super::ConfirmPreview> {
        std::mem::take(&mut self.previews)
    }

    pub fn discard_tail(&mut self) {
        self.pull();
        self.remaining = Default::default();
        self.discarded = true;
        if let Some(feed) = &self.feed {
            feed.0.stop();
        }
    }

    fn abort(&mut self, state: SessionState, reason: Reason) -> ResultMsg {
        // Local patch: count the streamed steps that arrived but will not
        // run, and stop the model's side from feeding more.
        self.pull();
        if let Some(feed) = &self.feed {
            feed.0.stop();
        }
        ResultMsg::Block(BlockOutcome::Aborted {
            completed_steps: self.completed,
            planned_steps: self.total - self.completed,
            state,
            reason,
        })
    }

    /// `Continue(None)` (streamed blocks only): every step received so far
    /// has run; wait on [`Self::feed`] for the next one.
    pub fn advance(
        &mut self,
        result: Result<ResultMsg, ControlError>,
        state: SessionState,
    ) -> ControlFlow<ResultMsg, Option<super::Update>> {
        match result {
            Ok(ResultMsg::Planned { .. }) => {
                return ControlFlow::Break(ResultMsg::Block(BlockOutcome::Planned {
                    planned_steps: self.total,
                }));
            }
            Ok(ResultMsg::Executed { .. }) => self.completed += 1,
            Ok(ResultMsg::Verified(evidence)) => {
                self.completed += 1;
                match evidence.verdict {
                    crate::models::Verdict::Confirmed { .. } => {}
                    crate::models::Verdict::Contradicted { reason }
                    | crate::models::Verdict::Uncertain { reason } => {
                        return ControlFlow::Break(self.abort(state, reason));
                    }
                }
            }
            Ok(ResultMsg::AppliedUnverified { reason, .. }) => {
                self.completed += 1;
                return ControlFlow::Break(self.abort(state, reason));
            }
            Ok(ResultMsg::Failed(reason) | ResultMsg::Nack { reason, .. }) => {
                return ControlFlow::Break(self.abort(state, reason));
            }
            Err(error) => return ControlFlow::Break(self.abort(state, error.to_string())),
            Ok(ResultMsg::Block(_)) => unreachable!("elementary step cannot return a block"),
        }
        self.after_step(state)
    }

    fn after_step(&mut self, state: SessionState) -> ControlFlow<ResultMsg, Option<super::Update>> {
        if state == SessionState::Paused {
            return ControlFlow::Break(self.abort(state, super::gate::INEFFECTIVE_REASON.into()));
        }
        if self.feed.is_some() && !self.discarded {
            // Local patch: a streamed block ends when the model's side closes
            // it, not when the steps received so far have run.
            if let Some(next) = self.next() {
                return ControlFlow::Continue(Some(next));
            }
            return match self.closed.clone() {
                None => ControlFlow::Continue(None),
                Some(super::feed::Close::Complete) => {
                    ControlFlow::Break(ResultMsg::Block(BlockOutcome::Completed {
                        completed_steps: self.completed,
                    }))
                }
                Some(super::feed::Close::Cut(reason)) => ControlFlow::Break(self.abort(state, reason)),
            };
        }
        if self.completed == self.total {
            return ControlFlow::Break(ResultMsg::Block(BlockOutcome::Completed {
                completed_steps: self.completed,
            }));
        }
        match self.next() {
            Some(next) => ControlFlow::Continue(Some(next)),
            None => {
                ControlFlow::Break(self.abort(state, "Remaining steps cancelled for review".into()))
            }
        }
    }
}

#[cfg(test)]
mod streamed {
    //! Local patch: a block whose steps arrive while the model writes them.
    use super::*;
    use crate::control::feed::{BlockFeed, Close, Fed, FeedReader};
    use std::sync::Arc;

    fn text(t: &str) -> ActionBlockStep {
        ActionBlockStep::TypeText { text: t.into() }
    }

    fn done() -> Result<ResultMsg, ControlError> {
        let now = tokio::time::Instant::now();
        Ok(ResultMsg::Executed {
            receipt: crate::desktop::Receipt {
                observation_id: 1,
                started_at: now,
                completed_at: now,
            },
            timings: crate::control::Timings {
                queued: Duration::ZERO,
                grounding: None,
                execution: Duration::ZERO,
            },
        })
    }

    fn start(feed: &Arc<BlockFeed>) -> BlockRun {
        let block = ActionBlock::new(vec![text("a")]).unwrap();
        BlockRun::start(block, Some(1), Some(FeedReader(feed.clone()))).0
    }

    #[test]
    fn waits_for_steps_and_ends_on_the_close() {
        let feed = Arc::new(BlockFeed::default());
        let mut run = start(&feed);
        assert_eq!(run.advance(done(), SessionState::Running), ControlFlow::Continue(None));
        let next = run.fed(Fed::Step(text("b")), SessionState::Running);
        assert_eq!(next, ControlFlow::Continue(Some(super::super::Update::Ready(super::super::Action::Text("b".into())))));
        feed.push(text("c"));
        assert!(matches!(run.advance(done(), SessionState::Running), ControlFlow::Continue(Some(_))));
        feed.close(Close::Complete);
        assert_eq!(
            run.advance(done(), SessionState::Running),
            ControlFlow::Break(ResultMsg::Block(BlockOutcome::Completed { completed_steps: 3 }))
        );
    }

    #[test]
    fn a_cut_or_failed_step_reports_what_ran_and_stops_the_writer() {
        let feed = Arc::new(BlockFeed::default());
        let mut run = start(&feed);
        assert_eq!(run.advance(done(), SessionState::Running), ControlFlow::Continue(None));
        let flow = run.fed(Fed::Closed(Close::Cut("broke off".into())), SessionState::Running);
        assert!(matches!(
            flow,
            ControlFlow::Break(ResultMsg::Block(BlockOutcome::Aborted { completed_steps: 1, planned_steps: 0, ref reason, .. })) if reason == "broke off"
        ));

        let feed = Arc::new(BlockFeed::default());
        let mut run = start(&feed);
        feed.push(text("b"));
        feed.push(text("c"));
        let flow = run.advance(Ok(ResultMsg::Failed("no".into())), SessionState::Running);
        assert!(matches!(
            flow,
            ControlFlow::Break(ResultMsg::Block(BlockOutcome::Aborted { completed_steps: 0, planned_steps: 3, .. }))
        ));
        assert!(feed.stopped(), "the model side stops writing");
    }

    #[test]
    fn a_review_discards_the_tail_and_later_steps_never_run() {
        let feed = Arc::new(BlockFeed::default());
        let mut run = start(&feed);
        run.discard_tail();
        assert!(feed.stopped());
        feed.push(text("late"));
        // The reviewed step ran; nothing else does.
        assert_eq!(
            run.advance(done(), SessionState::Running),
            ControlFlow::Break(ResultMsg::Block(BlockOutcome::Completed { completed_steps: 1 }))
        );
    }
}
