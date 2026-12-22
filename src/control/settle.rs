//! Local patch: take an action's result frame only after its effect had a
//! chance to appear. The model was looking too early: a screenshot taken a few
//! milliseconds after Cmd+Space, a launch or a script still showed the old
//! screen, so it concluded the action had failed and tried again.
//!
//! After an action the owner captures, compares with the screen just before
//! the action, and keeps capturing (bounded) until the screen has changed and
//! then stopped changing. A quick check that already shows a changed, stable
//! screen returns at once; nothing waits on a fixed timer.
use std::time::Duration;

use super::{Action, Update, gate, native};

/// Default upper bound for actions expected to change the screen.
pub(super) const DEFAULT_LIMIT: Duration = Duration::from_millis(1500);
/// Upper bound for typing and single keys, whose effect is drawn at once.
pub(super) const QUICK_LIMIT: Duration = Duration::from_millis(300);
/// A cached pre-action frame older than this is refreshed before an action
/// expected to change the screen, so unrelated changes since then (a clock,
/// a page that finished loading) do not count as the action's effect.
pub(super) const STALE_REFERENCE: Duration = Duration::from_millis(300);

/// Local patch: the upper bound once the only thing still moving is a small
/// animation in one place (a spinner, a blinking selection, a fading hint, a
/// playing thumbnail). Such a screen never holds still, so every action
/// that started one waited the full bound: 17 of 239 waits in one day's
/// runs, 28 s in all.
pub(super) const ANIMATION_LIMIT: Duration = Duration::from_millis(900);

/// Local patch: tells a small animation repeating in one place from a screen
/// that is still building up. It is fed the grid cells that differed between
/// each pair of consecutive frames once the action's effect has appeared
/// (`None` for a pair that did not differ). It reports an animation after
/// [`InPlace::REPEATS`] changes in a row that each cover at most
/// [`InPlace::MAX_SHARE`] of the screen and lie where the one before lay
/// (their boxes overlap by at least half of the smaller one). A load or a
/// window that is still opening changes in different or growing places, or
/// over a large area, and keeps the full bound.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct InPlace {
    last: Option<[usize; 4]>,
    repeats: u32,
}

impl InPlace {
    pub const REPEATS: u32 = 2;
    /// Largest share of the screen, in grid cells, an animation may cover.
    pub const MAX_SHARE: f64 = 0.10;

    /// Feed one pair's changed cells; true once the change is an animation
    /// in place.
    pub fn observe(&mut self, cells: Option<[usize; 4]>) -> bool {
        let area = |[l, t, r, b]: [usize; 4]| (r.saturating_sub(l) * b.saturating_sub(t)) as f64;
        let grid = (crate::frame::GRID_WIDTH * crate::frame::GRID_HEIGHT) as f64;
        let Some(now) = cells.filter(|c| area(*c) <= grid * Self::MAX_SHARE) else {
            *self = Self::default();
            return false;
        };
        let same_place = self.last.is_some_and(|before| {
            let overlap = [
                before[0].max(now[0]),
                before[1].max(now[1]),
                before[2].min(now[2]),
                before[3].min(now[3]),
            ];
            overlap[2] > overlap[0]
                && overlap[3] > overlap[1]
                && area(overlap) * 2.0 >= area(before).min(area(now))
        });
        self.repeats = if same_place { self.repeats + 1 } else { 1 };
        self.last = Some(now);
        self.repeats >= Self::REPEATS
    }
}

/// Local patch: waits at least this long end early once the screen has
/// changed and held still; shorter ones (a pause between steps) just sleep.
pub(super) const EARLY_WAIT_MIN: Duration = Duration::from_millis(1000);

/// Local patch: when a long wait may end. The model waits for something to
/// happen, nearly always a page or window to finish loading, so the wait
/// ends once the screen has changed (from the frame the model last saw) and
/// then shown no change for [`WaitWatch::QUIET`] over two looks in a row.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct WaitWatch {
    changed_at: Option<Duration>,
    quiet: u32,
}

impl WaitWatch {
    pub const QUIET: Duration = Duration::from_millis(500);

    /// Time between looks: at most eight captures in one wait, so the frames
    /// the model's steps refer to stay in the desktop's history.
    pub fn gap(total: Duration) -> Duration {
        (total / 8).max(Duration::from_millis(250))
    }

    /// `moved`: the newest frame differs from the one before it. `at`: time
    /// since the wait began. True when the wait can end.
    pub fn observe(&mut self, moved: bool, at: Duration) -> bool {
        if moved {
            self.changed_at = Some(at);
            self.quiet = 0;
            return false;
        }
        let Some(changed_at) = self.changed_at else {
            return false;
        };
        self.quiet += 1;
        self.quiet >= 2 && at.saturating_sub(changed_at) >= Self::QUIET
    }
}

/// How long to wait between captures while settling. Short at first, when most
/// effects land, then longer so a slow effect costs few captures (at most ten
/// in 1.5 s). `checks` counts captures since the screen began to change; the
/// first stability check follows almost at once (the capture itself takes
/// tens of milliseconds, so an animation still shows up as a difference).
pub(super) fn poll_gap(captures: u32, checks: Option<u32>) -> Duration {
    Duration::from_millis(match (checks, captures) {
        (Some(0), _) => 40,
        (Some(1..=2), _) => 100,
        (Some(_), _) => 250,
        (None, 0..=2) => 70,
        (None, 3..=4) => 120,
        (None, _) => 250,
    })
}

/// What an action is expected to do to the screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Expect {
    /// One capture, no waiting: waits, and scripts that only read or compute.
    Once,
    /// Typing and plain keys: return on the first changed frame, and give up
    /// quickly when nothing changes.
    Quick,
    /// Scrolling: give up quickly when nothing moves (the end of a page), but
    /// once it moves, let the scroll animation finish.
    Scroll,
    /// Clicks, shortcuts, Return, launches and UI scripts: wait for a change,
    /// then for two identical frames in a row.
    Visible,
}

impl Expect {
    /// The longest wait for the screen to start changing.
    pub(super) fn change_limit(self, configured: Duration) -> Duration {
        match self {
            Self::Once => Duration::ZERO,
            Self::Quick | Self::Scroll => configured.min(QUICK_LIMIT),
            Self::Visible => configured,
        }
    }

    /// The longest wait overall, including for the screen to stop changing.
    pub(super) fn limit(self, configured: Duration) -> Duration {
        match self {
            Self::Once => Duration::ZERO,
            Self::Quick => configured.min(QUICK_LIMIT),
            Self::Scroll | Self::Visible => configured,
        }
    }

    /// Whether a changed screen must also stop changing before it is used.
    pub(super) fn needs_stable(self) -> bool {
        matches!(self, Self::Scroll | Self::Visible)
    }
}

/// The plan handed to [`super::work::Work`] before an action runs.
#[derive(Clone)]
pub(super) struct Plan {
    pub expect: Expect,
    /// The configured upper bound; see [`Expect::limit`].
    pub limit: Duration,
    /// The screen just before the action.
    pub reference: crate::desktop::Observation,
}

/// What settling observed, read by the owner to describe the effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Settled {
    pub changed: bool,
    pub still_changing: bool,
    pub waited: Duration,
    pub captures: u32,
}

/// One model step's effect, handed from the job to the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StepEffect {
    pub changed: bool,
    pub still_changing: bool,
    pub front_app: Option<String>,
    /// False for scripts: their output, not the screen, says how they went.
    pub judged: bool,
}

fn modifier(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "cmd" | "command" | "meta" | "super" | "win" | "ctrl" | "control" | "alt" | "option"
    )
}

/// Local patch: shell commands that usually change what is on screen.
fn shell_touches_screen(script: &str) -> bool {
    script
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .any(|word| {
            matches!(
                word,
                "open" | "osascript" | "kill" | "killall" | "pkill" | "shortcuts" | "defaults"
            )
        })
}

pub(super) fn expect(update: &Update) -> Expect {
    match update {
        Update::Ready(action) => match action {
            Action::Click { .. } | Action::Drag { .. } => Expect::Visible,
            Action::Scroll { .. } => Expect::Scroll,
            Action::Key { chord } => {
                let opens = chord.iter().any(|key| {
                    modifier(key)
                        || matches!(
                            key.to_ascii_lowercase().as_str(),
                            "return" | "enter" | "kp_enter" | "escape" | "esc" | "space"
                        )
                });
                if opens { Expect::Visible } else { Expect::Quick }
            }
            Action::Text(text) if text.contains(['\n', '\r']) => Expect::Visible,
            Action::Text(_) | Action::Move { .. } => Expect::Quick,
            // Local patch: pressing an element acts like a click; focusing
            // it or setting its text is drawn at once.
            Action::Element { action, text, .. } => match (action, text) {
                (_, Some(text)) if text.contains(['\n', '\r']) => Expect::Visible,
                (super::ElementVerb::Focus | super::ElementVerb::SetValue, _) => Expect::Quick,
                _ => Expect::Visible,
            },
            _ => Expect::Once,
        },
        Update::SemanticAction { intent, target, .. } => {
            match intent.to_ascii_lowercase().as_str() {
                "run_shell" if shell_touches_screen(target) => Expect::Visible,
                "run_shell" | "read_url" | "read_screen" | "watch_video" => Expect::Once,
                "clipboard_paste" => Expect::Quick,
                name if native::SCRIPT_INTENTS.contains(&name) => Expect::Visible,
                // Local patch: freehand strokes change the canvas.
                "launch_app" | "focus_window" | "open_url" | "click" | "draw_strokes" => {
                    Expect::Visible
                }
                name if gate::destructive(name) => Expect::Visible,
                _ => Expect::Once,
            }
        }
        _ => Expect::Once,
    }
}

/// Local patch: scripts report their own exit status and output; a quiet
/// screen after one is not a sign that it failed.
pub(super) fn judged_by_screen(update: &Update) -> bool {
    !matches!(update, Update::SemanticAction { intent, .. }
        if native::SCRIPT_INTENTS.contains(&intent.to_ascii_lowercase().as_str()))
}

/// Local patch: actions whose purpose is to bring an app to the front.
pub(super) fn brings_app_forward(update: &Update) -> bool {
    matches!(update, Update::SemanticAction { intent, .. }
        if matches!(intent.to_ascii_lowercase().as_str(), "launch_app" | "focus_window" | "open_url"))
}

/// Pointer actions move the hover state with the pointer, so a fresh
/// reference cannot separate their own effect from the hover; keyboard and
/// native actions can.
pub(super) fn wants_fresh_reference(update: &Update) -> bool {
    !matches!(
        update,
        Update::Ready(
            Action::Click { .. }
                | Action::Drag { .. }
                | Action::Scroll { .. }
                | Action::Move { .. }
                // Local patch: an element step may fall back to a click.
                | Action::Element { .. }
        )
    ) && !matches!(update, Update::SemanticAction { intent, .. } if intent.eq_ignore_ascii_case("click"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(keys: &[&str]) -> Update {
        Update::Ready(Action::Key {
            chord: keys.iter().map(|k| (*k).into()).collect(),
        })
    }

    fn native(intent: &str, target: &str) -> Update {
        Update::SemanticAction {
            intent: intent.into(),
            target: target.into(),
            expected_effect: String::new(),
        }
    }

    /// Local patch: a small change repeating in one place is an animation; a
    /// large one, or one that moves or grows, is not.
    #[test]
    fn a_small_change_repeating_in_one_place_is_an_animation() {
        let spinner = Some([10, 10, 20, 20]);
        let mut watch = InPlace::default();
        assert!(!watch.observe(spinner));
        assert!(watch.observe(Some([11, 10, 21, 20])));
        assert!(watch.observe(spinner));
        // An unchanged pair or a big change starts over.
        assert!(!watch.observe(None));
        assert!(!watch.observe(spinner));
        assert!(!watch.observe(Some([0, 0, 200, 100])));
        assert!(!watch.observe(Some([0, 0, 200, 100])), "a large area is never an animation");
        // A change that moves elsewhere (a page filling in) is not one.
        let mut load = InPlace::default();
        assert!(!load.observe(Some([0, 0, 30, 10])));
        assert!(!load.observe(Some([0, 20, 30, 30])));
        assert!(!load.observe(Some([0, 40, 30, 50])));
        // Overlapping by less than half of the smaller box is not one place.
        let mut slide = InPlace::default();
        assert!(!slide.observe(Some([0, 0, 20, 20])));
        assert!(!slide.observe(Some([15, 0, 35, 20])));
        assert!(ANIMATION_LIMIT < DEFAULT_LIMIT);
    }

    /// Local patch: a long wait ends once the screen changed and then held
    /// still for two looks and at least QUIET; never without a change.
    #[test]
    fn a_wait_ends_after_a_change_and_a_quiet_spell() {
        let ms = Duration::from_millis;
        let mut watch = WaitWatch::default();
        assert!(!watch.observe(false, ms(250)));
        assert!(!watch.observe(false, ms(500)), "nothing changed yet");
        assert!(!watch.observe(true, ms(750)));
        assert!(!watch.observe(false, ms(1000)));
        assert!(watch.observe(false, ms(1250)));
        // A change in between starts the quiet spell over.
        let mut busy = WaitWatch::default();
        assert!(!busy.observe(true, ms(250)));
        assert!(!busy.observe(false, ms(500)));
        assert!(!busy.observe(true, ms(750)));
        assert!(!busy.observe(false, ms(1000)));
        assert!(busy.observe(false, ms(1250)));
        // Two quick looks are not enough without QUIET having passed.
        let mut quick = WaitWatch::default();
        assert!(!quick.observe(true, ms(100)));
        assert!(!quick.observe(false, ms(200)));
        assert!(!quick.observe(false, ms(300)));
        assert!(quick.observe(false, ms(600)));
        // At most eight looks in a wait, none closer than 250 ms.
        assert_eq!(WaitWatch::gap(ms(3000)), ms(375));
        assert_eq!(WaitWatch::gap(ms(1000)), ms(250));
        assert_eq!(EARLY_WAIT_MIN, ms(1000));
    }

    #[test]
    fn typing_and_plain_keys_stay_quick_and_shortcuts_wait_for_the_screen() {
        assert_eq!(expect(&Update::Ready(Action::Text("abc".into()))), Expect::Quick);
        assert_eq!(expect(&key(&["Down"])), Expect::Quick);
        assert_eq!(expect(&key(&["Backspace"])), Expect::Quick);
        assert_eq!(expect(&key(&["Cmd", "Space"])), Expect::Visible);
        assert_eq!(expect(&key(&["Return"])), Expect::Visible);
        assert_eq!(expect(&native("launch_app", "Calculator")), Expect::Visible);
        assert_eq!(expect(&native("applescript", "tell app \"X\" to quit")), Expect::Visible);
        assert_eq!(expect(&native("run_shell", "open -a Calculator")), Expect::Visible);
        assert_eq!(expect(&native("run_shell", "ls ~/Desktop")), Expect::Once);
        assert_eq!(expect(&native("read_url", "https://example.org")), Expect::Once);
        assert_eq!(expect(&Update::Ready(Action::Wait(Duration::ZERO))), Expect::Once);
        assert_eq!(Expect::Quick.limit(DEFAULT_LIMIT), QUICK_LIMIT);
        assert_eq!(Expect::Scroll.change_limit(DEFAULT_LIMIT), QUICK_LIMIT);
        assert_eq!(Expect::Scroll.limit(DEFAULT_LIMIT), DEFAULT_LIMIT);
        assert_eq!(Expect::Visible.limit(Duration::ZERO), Duration::ZERO);
    }
}
