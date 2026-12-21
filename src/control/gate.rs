//! Destructive proposals are held before any desktop input or native launch.
use super::*;
// Local patch: the intent name of freehand strokes.
use super::validation::DRAW_STROKES;

impl ControlConfig {
    /// Apply a more restrictive override before handing the configuration to
    /// the owner. No model update or client envelope can change this floor.
    pub fn restrict_execution_mode(&mut self, proposed: ExecutionMode) {
        if proposed.is_stricter_than(self.execution_mode) {
            self.execution_mode = proposed;
        }
    }
}

pub(super) const INEFFECTIVE_REASON: &str =
    "Paused after eight actions without screen or focus progress";

#[derive(Default)]
pub(super) struct ProgressGuard {
    ineffective: u8,
    pending: Option<Observation>,
}

pub(super) enum ActionProgress {
    Compared(bool),
    AwaitingCapture(Box<Observation>),
}

impl ProgressGuard {
    pub fn can_defer(&self) -> bool {
        self.ineffective < 2 && self.pending.is_none()
    }

    pub fn captured(&mut self, frame: &Observation) {
        if self
            .pending
            .as_ref()
            .is_some_and(|before| before.observation_id != frame.observation_id)
            && let Some(before) = self.pending.take()
        {
            // Only the first two samples may wait for the next capture.
            self.record(ActionProgress::Compared(progressed(&before, frame)));
        }
    }

    pub fn observe(&mut self, before: &Observation, after: &Observation) {
        if self.ineffective > 0 && progressed(before, after) {
            self.ineffective = 0;
        }
    }

    pub fn record(&mut self, sample: ActionProgress) -> bool {
        let progress = match sample {
            ActionProgress::Compared(value) => value,
            ActionProgress::AwaitingCapture(before) => {
                self.pending = Some(*before);
                return false;
            }
        };
        self.ineffective = if progress {
            0
        } else {
            self.ineffective.saturating_add(1)
        };
        // Local patch: was 3, which ended tasks while the model was still
        // trying other ways. Eight still stops a real loop.
        self.ineffective >= 8
    }
}

pub(super) fn progressed_for(is_move: bool, before: &Observation, after: &Observation) -> bool {
    if is_move
        && let (Some(prev), Some(next)) = (before.pointer, after.pointer)
        && (prev.point.x - next.point.x).hypot(prev.point.y - next.point.y) > 1e-3
    {
        return true;
    }
    progressed(before, after)
}

pub(super) fn progressed(before: &Observation, after: &Observation) -> bool {
    use crate::frame::FrameSignature;
    // Local patch: the rule now lives in frame::changed, shared with settling.
    crate::frame::changed(
        before,
        &FrameSignature::new(&before.frame),
        after,
        &FrameSignature::new(&after.frame),
    )
}

const REPEAT_ACTION_LIMIT: usize = 12; // local patch: was 4; "press Down five times" must work
const REPEAT_CLICK_TOLERANCE: f64 = 0.008 + 1e-9;

/// Local patch: identical attempts in a row that left the screen unchanged
/// before the next identical one is refused.
const UNCHANGED_REPEAT_LIMIT: usize = 2;

pub(super) const REPEAT_REASON: &str =
    "Repeated identical desktop action blocked. Inspect the screen or try a different approach.";
pub(super) const UNCHANGED_REPEAT_REASON: &str = "Blocked: this exact action already ran twice \
with no visible change. Look at the screen and try a different approach.";
const ALREADY_DONE_NOTE: &str = "This exact action also ran just before and that one changed the \
screen. If it was meant once, it already took effect: do not repeat it.";
const UNCHANGED_NOTE: &str = "The screen did not change after this action. Do not repeat it as \
is: look at the screen and try another way.";
const UNCHANGED_TWICE_NOTE: &str = "Same action twice with no visible change. A third identical \
attempt will be blocked; try a different approach.";

/// Admission verdict of the repeat guard for one model step.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Repeat {
    Allow,
    /// Allowed, but the identical previous action already changed the screen.
    AlreadyDone(&'static str),
    Block(&'static str),
}

#[derive(Default)]
pub(super) struct RepeatGuard {
    last: Option<Update>,
    streak: usize,
    /// Local patch: whether the last admitted action changed the screen.
    last_changed: Option<bool>,
    /// Identical attempts in a row with no visible change.
    unchanged: usize,
}

impl RepeatGuard {
    #[cfg(test)]
    pub(super) fn blocks(&mut self, update: &Update) -> bool {
        matches!(self.check(update), Repeat::Block(_))
    }

    /// Local patch: exact repeats of an action that changed nothing are
    /// refused on the third try. Repeats that keep changing the screen
    /// (pressing Down five times, scrolling) run up to the old limit of 12.
    pub(super) fn check(&mut self, update: &Update) -> Repeat {
        let same = self
            .last
            .as_ref()
            .is_some_and(|last| identical(last, update));
        if same {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 1;
            self.unchanged = 0;
            self.last_changed = None;
        }
        self.last = Some(update.clone());
        if self.streak >= REPEAT_ACTION_LIMIT {
            Repeat::Block(REPEAT_REASON)
        } else if same && self.unchanged >= UNCHANGED_REPEAT_LIMIT {
            Repeat::Block(UNCHANGED_REPEAT_REASON)
        } else if same && self.last_changed == Some(true) && !stepwise(update) {
            Repeat::AlreadyDone(ALREADY_DONE_NOTE)
        } else {
            Repeat::Allow
        }
    }

    /// Local patch: record what the admitted action did to the screen and
    /// return the note its result should carry, if any.
    pub(super) fn record(&mut self, changed: bool) -> Option<&'static str> {
        self.last_changed = Some(changed);
        if changed {
            self.unchanged = 0;
            return None;
        }
        self.unchanged = self.unchanged.saturating_add(1);
        Some(if self.unchanged >= UNCHANGED_REPEAT_LIMIT {
            UNCHANGED_TWICE_NOTE
        } else {
            UNCHANGED_NOTE
        })
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Local patch: actions that move one step at a time (arrow keys, Tab, Page
/// Down, Backspace, scrolling, pointer moves), which are meant to be repeated.
pub(super) fn stepwise(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Scroll { .. } | Action::Move { .. }) => true,
        Update::Ready(Action::Key { chord }) => chord.iter().all(|key| {
            let key: String = key
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect::<String>()
                .to_ascii_lowercase();
            matches!(
                key.as_str(),
                "up" | "down" | "left" | "right" | "arrowup" | "arrowdown" | "arrowleft"
                    | "arrowright" | "tab" | "pageup" | "pagedown" | "home" | "end"
                    | "backspace" | "delete" | "shift"
            )
        }),
        _ => false,
    }
}

fn identical(a: &Update, b: &Update) -> bool {
    match (a, b) {
        (
            Update::Ready(Action::Click {
                target: Target::Point(a),
                button: a_button,
                count: a_count,
            }),
            Update::Ready(Action::Click {
                target: Target::Point(b),
                button: b_button,
                count: b_count,
            }),
        ) => {
            a_button == b_button
                && a_count == b_count
                && (a.x - b.x).abs() <= REPEAT_CLICK_TOLERANCE
                && (a.y - b.y).abs() <= REPEAT_CLICK_TOLERANCE
        }
        _ => a == b,
    }
}

/// Local control verbs are never forwarded as remote prompts. Authority for
/// the memory store still comes exclusively from the stamped ingress origin.
pub(super) fn local_command(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let Some(verb) = words.next() else {
        return false;
    };
    match verb
        .trim_start_matches('/')
        .trim_end_matches(':')
        .to_ascii_lowercase()
        .as_str()
    {
        "remember" | "reset_session" | "resetsession" | "reset-session" | "reset_safety" => true,
        "reset" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("session") || s.eq_ignore_ascii_case("safety")),
        "write" | "append" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("memory.md")),
        _ => false,
    }
}

fn shell(text: &str) -> bool {
    shell_destroys(text, true)
}

/// Local patch: a run_shell or AppleScript step needs review for everything
/// but its removals, which the caller has shown lose nothing (see
/// overwrite::removes_only_new_paths).
pub(super) fn review_beyond_removal(update: &Update) -> bool {
    match update {
        Update::SemanticAction { intent, target, .. }
            if intent.eq_ignore_ascii_case("run_shell") =>
        {
            shell_destroys(target, false) || destructive(target)
        }
        _ => requires_review(update),
    }
}

fn shell_destroys(text: &str, removal: bool) -> bool {
    // Local patch: only commands that destroy data (files, disks, databases).
    let lower = text.to_ascii_lowercase();
    lower.contains("drop database")
        || lower.contains("drop table")
        || lower.contains("drop schema")
        || lower.contains("truncate table")
        || lower.contains("delete from")
        || lower.contains("flushall")
        || lower.contains("dropdatabase")
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .any(|word| {
                (removal && matches!(word, "rm" | "unlink"))
                    || matches!(
                        word,
                        "rmdir" | "shred" | "mkfs" | "dd" | "wipefs" | "diskpart" | "remove-item"
                    )
            })
}

pub(super) fn destructive(label: &str) -> bool {
    // Local patch: only sending and deleting ask for confirmation.
    if ["删除", "刪除", "清空", "发送", "發送", "削除", "送信", "삭제", "전송"]
        .iter()
        .any(|word| label.contains(word))
    {
        return true;
    }
    label
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() || matches!(c, '\u{3400}'..='\u{9fff}'))
        .any(|word| {
            matches!(
                word,
                "delete" | "eliminar" | "borrar" | "enviar" | "supprimer" | "envoyer" | "löschen"
                    | "senden" | "excluir" | "apagar" | "удалить" | "отправить" | "erase" | "send"
                    | "wipe" | "destroy" | "drop" | "filedelete" | "externalsend"
            )
        })
}

/// Whether an update acts on the desktop (moves or clicks the pointer, presses
/// keys, types, opens or focuses things) as opposed to looking at it, drawing on
/// the HUD or stopping. Matched exhaustively, so a new kind of update has to be
/// placed on one side or the other.
pub(super) fn acts_on_desktop(update: &Update) -> bool {
    match update {
        Update::SemanticAction { .. } | Update::Block(_) => true,
        Update::Ready(action) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
            | Action::Key { .. }
            | Action::Text(_)
            | Action::Element { .. } => true,
            Action::Inspect { .. }
            | Action::Wait(_)
            | Action::Stop
            | Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. }
            | Action::Clear => false,
        },
        Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_) | Update::SceneDelta { .. } => {
            false
        }
    }
}

/// Local patch: a new line in a document editor neither sends nor deletes
/// anything, so it needs no confirmation there. Return stays gated in every
/// other app, where it can send a message, submit a form or run a command.
/// Local patch: actions the send check looks at. Return or Enter (alone, as a
/// typed newline, or inside a block), and clicks.
pub(super) fn presses_return(update: &Update) -> bool {
    let key_return = |chord: &[String]| {
        chord
            .iter()
            .any(|key| matches!(key.to_ascii_lowercase().as_str(), "return" | "enter" | "kp_enter"))
    };
    match update {
        Update::Ready(Action::Key { chord }) => key_return(chord),
        Update::Ready(Action::Text(text)) => text.contains(['\r', '\n']),
        // Local patch: clipboard_paste with text types that text, so it is
        // judged like typed text (a multi-line paste into a spreadsheet asked
        // every time, whatever the app).
        Update::SemanticAction { intent, target, .. } if intent.eq_ignore_ascii_case("clipboard_paste") => {
            target.contains(['\r', '\n'])
        }
        // Local patch: text set into an element is judged like typed text.
        Update::Ready(Action::Element {
            text: Some(text), ..
        }) => text.contains(['\r', '\n']),
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| presses_return(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

pub(super) fn clicks(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Click { .. }) => true,
        // Local patch: pressing an element is a click for every check.
        Update::Ready(Action::Element { action, .. }) => action.clicks(),
        // Local patch: each freehand stroke presses and releases the button,
        // so it is a click for every check, the send check included.
        Update::SemanticAction { intent, .. } => {
            intent.eq_ignore_ascii_case("click") || intent.eq_ignore_ascii_case(DRAW_STROKES)
        }
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| clicks(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

pub(super) fn types_text(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Text(_)) => true,
        Update::Ready(Action::Element { text: Some(_), .. }) => true,
        Update::SemanticAction { intent, .. } => intent.eq_ignore_ascii_case("clipboard_paste"),
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| types_text(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

/// A plain-words description of the action for the send check.
pub(super) fn describe(update: &Update) -> String {
    let target = |t: &Target| match t {
        Target::Point(p) => format!(
            "at x={:.2}, y={:.2} (fractions of the screen width and height)",
            p.x, p.y
        ),
        Target::Query(q) => format!("on '{q}'"),
    };
    match update {
        Update::Ready(Action::Key { chord }) => format!("press {}", chord.join("+")),
        Update::Ready(Action::Text(text)) => {
            let shown: String = text.chars().take(80).collect();
            format!("type {shown:?}")
        }
        Update::Ready(Action::Click { target: t, count, .. }) => {
            format!("{} {}", if *count > 1 { "double-click" } else { "click" }, target(t))
        }
        // Local patch: freehand strokes, told as the presses and releases
        // they are.
        Update::SemanticAction { intent, .. } if intent.eq_ignore_ascii_case(DRAW_STROKES) => {
            let at = |p: NormPoint| format!("x={:.2}, y={:.2}", p.x, p.y);
            let ends = stroke_ends(update);
            let shown: Vec<_> = ends
                .iter()
                .take(10)
                .map(|(press, release)| match release {
                    Some(release) => format!("press at {} and release at {}", at(*press), at(*release)),
                    None => format!("press and release at {}", at(*press)),
                })
                .collect();
            format!(
                "draw {} stroke(s) with the mouse button held, each a press and a release (fractions of the screen width and height): {}",
                ends.len(),
                shown.join("; ")
            )
        }
        Update::SemanticAction { intent, target: t, .. } => format!("{intent} {t}"),
        // Local patch: the element's own role and label, e.g. press the
        // button "Send".
        Update::Ready(Action::Element { number, action, .. }) => super::element::describe(update)
            .unwrap_or_else(|| format!("{} element #{number}", action.name())),
        Update::Block(block) => block
            .steps()
            .iter()
            .map(|step| describe(&Update::Ready(step.clone().into())))
            .collect::<Vec<_>>()
            .join(", then "),
        _ => summary(update),
    }
}

pub(super) fn newline_in_editor(update: &Update, observation: &Observation) -> bool {
    // Local patch: name kept for the call site. True when Return here cannot
    // send a message or run a command, so it needs no confirmation.
    let plain_return = match update {
        Update::Ready(Action::Key { chord }) => chord.iter().any(|key| {
            matches!(key.to_ascii_lowercase().as_str(), "return" | "enter" | "kp_enter")
        }),
        Update::Ready(Action::Text(text)) => {
            !shell(text) && !text.contains(['\x08', '\x7f']) && text.contains(['\r', '\n'])
        }
        // Local patch: pasted text is typed text; a destructive word in it or
        // in its expected effect still asks.
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } if intent.eq_ignore_ascii_case("clipboard_paste") => {
            !shell(target)
                && !destructive(target)
                && !destructive(expected_effect)
                && !target.contains(['\x08', '\x7f'])
                && target.contains(['\r', '\n'])
        }
        // A block of steps whose only reviewable part is a Return or a
        // newline: judged the same way as a single Return.
        Update::Block(block) => block.steps().iter().all(|step| {
            let single = Update::Ready(step.clone().into());
            !requires_review(&single)
                || matches!(&single, Update::Ready(Action::Key { chord }) if chord.iter().any(|key| {
                    matches!(key.to_ascii_lowercase().as_str(), "return" | "enter" | "kp_enter")
                }))
                || matches!(&single, Update::Ready(Action::Text(text))
                    if !shell(text) && !text.contains(['\x08', '\x7f']))
        }),
        _ => false,
    };
    if !plain_return {
        return false;
    }
    // Local patch: if the app in front cannot be identified, Return may be
    // sending a message somewhere, so it asks (was: allowed, which let a
    // WhatsApp message go out unconfirmed).
    let Some(window) = observation.active_window.as_ref() else {
        return false;
    };
    // Local patch: macOS reports some app names with invisible marks (WhatsApp
    // is "\u{200E}WhatsApp"), which made the send check miss them. Strip
    // control and formatting characters before matching.
    let clean = |s: &str| {
        s.chars()
            .filter(|c| {
                !c.is_control()
                    && !matches!(*c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}')
            })
            .collect::<String>()
            .trim()
            .to_lowercase()
    };
    let app = clean(window.app.as_deref().unwrap_or_default());
    let title = clean(&window.title);
    // Local patch: AI assistants (Claude, ChatGPT, Codex) are tools Dive
    // drives, not people; prompting them needs no confirmation.
    const SENDING_APPS: [&str; 12] = [
        "messages", "mail", "slack", "discord", "whatsapp", "telegram", "signal",
        "microsoft teams", "teams", "outlook", "messenger", "wechat",
    ];
    const SENDING_PAGES: [&str; 12] = [
        "whatsapp", "messenger", "slack", "discord", "telegram", "gmail", "outlook",
        "linkedin", "instagram", "chat", "inbox", "direct",
    ];
    let browser = ["brave", "safari", "chrome", "firefox", "arc", "edge", "opera"]
        .iter()
        .any(|name| app.contains(name));
    let sends = SENDING_APPS.iter().any(|name| app == *name || app.starts_with(name) || app.contains(name))
        || (browser
            && !["chatgpt", "claude", "codex", "gemini"].iter().any(|ai| title.contains(ai))
            && SENDING_PAGES.iter().any(|name| title.contains(name)));
    !sends
}

/// Local patch: where each freehand stroke presses the button and, when
/// elsewhere, where it lets go. Empty for anything else or invalid strokes.
pub(super) fn stroke_ends(update: &Update) -> Vec<(NormPoint, Option<NormPoint>)> {
    let Update::SemanticAction { intent, target, .. } = update else {
        return Vec::new();
    };
    if !intent.eq_ignore_ascii_case(DRAW_STROKES) {
        return Vec::new();
    }
    super::validation::strokes(target)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|stroke| {
            let (first, last) = (*stroke.first()?, *stroke.last()?);
            Some((first, (last != first).then_some(last)))
        })
        .collect()
}

pub(super) fn single_backspace(update: &Update) -> bool {
    matches!(update, Update::Ready(Action::Key { chord }) if matches!(chord.as_slice(), [key] if key.eq_ignore_ascii_case("backspace")))
}

pub(super) fn editable(observation: &Observation) -> bool {
    observation
        .active_window
        .as_ref()
        .and_then(|window| window.editable)
        == Some(true)
}

fn has_control_key(text: &str) -> bool {
    text.contains(['\r', '\n', '\x08', '\x7f'])
}

/// Local patch (security review): every reason to ask except a new line.
/// A Return or a typed or pasted new line may be handed to the editor rule or
/// the send check; any other reason (shell text, a destructive word, a delete
/// key, a gated label) must still ask, whatever they decide.
pub(super) fn review_beyond_newline(update: &Update) -> bool {
    let edits = |text: &str| text.contains(['\x08', '\x7f']);
    match update {
        Update::Ready(Action::Key { chord }) => {
            let keys: Vec<String> = chord.iter().map(|k| k.to_ascii_lowercase()).collect();
            keys.iter().any(|k| k == "shift")
                && keys.iter().any(|k| matches!(k.as_str(), "cmd" | "meta" | "command"))
                && keys.iter().any(|k| matches!(k.as_str(), "delete" | "backspace"))
        }
        Update::Ready(Action::Text(text)) => shell(text) || edits(text),
        Update::Ready(Action::Element { .. }) => match super::element::bound(update) {
            Some((element, verb, text)) => {
                (verb.clicks() && destructive(&element.label))
                    || text.is_some_and(|text| shell(text) || edits(text))
            }
            None => true,
        },
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } if intent.eq_ignore_ascii_case("clipboard_paste") => {
            destructive(intent)
                || shell(target)
                || destructive(target)
                || destructive(expected_effect)
                || edits(target)
        }
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| review_beyond_newline(&Update::Ready(step.clone().into()))),
        _ => requires_review(update),
    }
}

/// Local patch (security review): what the send check is told about an
/// action. The first part names the kind of action in fixed words; text that
/// the model or a page controls (typed or pasted text, labels, targets) comes
/// back separately, to be passed as quoted, untrusted data.
pub(super) fn describe_for_judge(update: &Update) -> (String, Vec<String>) {
    let point = |p: &NormPoint| format!("at x={:.2}, y={:.2} (fractions of the screen width and height)", p.x, p.y);
    match update {
        Update::Ready(Action::Key { chord }) => {
            let keys: Vec<String> = chord
                .iter()
                .map(|k| k.chars().filter(|c| c.is_ascii_alphanumeric()).take(12).collect())
                .collect();
            (format!("press {}", keys.join("+")), Vec::new())
        }
        Update::Ready(Action::Text(text)) => (
            format!("type {} characters of text (the text is given below as data)", text.chars().count()),
            vec![text.clone()],
        ),
        Update::Ready(Action::Click { target, count, .. }) => {
            let verb = if *count > 1 { "double-click" } else { "click" };
            match target {
                Target::Point(p) => (format!("{verb} {}", point(p)), Vec::new()),
                Target::Query(q) => (format!("{verb} on a control whose label is given below as data"), vec![q.clone()]),
            }
        }
        Update::Ready(Action::Element { action, .. }) => (
            format!("{} an on-screen element described below as data", action.name()),
            vec![super::element::describe(update).unwrap_or_default()],
        ),
        Update::SemanticAction { intent, .. } if intent.eq_ignore_ascii_case(DRAW_STROKES) => {
            (describe(update), Vec::new())
        }
        Update::SemanticAction { intent, target, .. } if intent.eq_ignore_ascii_case("clipboard_paste") => (
            format!("paste {} characters of text (the text is given below as data)", target.chars().count()),
            vec![target.clone()],
        ),
        Update::SemanticAction { intent, target, .. } => {
            let known = ["run_shell", "applescript", "open_url", "launch_app", "focus_window", "read_url", "read_screen", "watch_video", "click"];
            let name = if known.contains(&intent.as_str()) { intent.as_str() } else { "a native action" };
            (format!("{name} with the target given below as data"), vec![target.clone()])
        }
        Update::Block(block) => {
            let mut lines = Vec::new();
            let mut data = Vec::new();
            for step in block.steps() {
                let (line, mut more) = describe_for_judge(&Update::Ready(step.clone().into()));
                lines.push(line);
                data.append(&mut more);
            }
            (lines.join(", then "), data)
        }
        _ => (summary(update).chars().filter(|c| c.is_ascii_alphanumeric() || *c == ' ').take(60).collect(), Vec::new()),
    }
}

pub(super) fn requires_review(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Key { chord }) => {
            let chord = chord.join("+").to_ascii_lowercase();
            let keys = chord
                .split(['+', ' '])
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            let command = keys.iter().any(|key| {
                matches!(
                    *key,
                    "ctrl" | "control" | "cmd" | "meta" | "command" | "super" | "win"
                )
            });
            // Local patch: only Return can send or run something; editing keys,
            // closing a window and quitting an app ask nothing. Return is then
            // narrowed to sending apps in newline_in_editor below. Emptying the
            // Trash (Shift+Cmd+Delete) still asks.
            let _ = command;
            keys.iter().any(|key| matches!(*key, "enter" | "return" | "kp_enter"))
                || (keys.contains(&"shift")
                    && keys.iter().any(|k| matches!(*k, "cmd" | "meta" | "command"))
                    && keys.iter().any(|k| matches!(*k, "delete" | "backspace")))
        }
        Update::Ready(Action::Text(text)) => shell(text) || has_control_key(text),
        // Local patch: an element is judged by its own label (Send, Delete),
        // exactly like a click on a control with that name; text set into it
        // like typed text. An element nobody resolved asks.
        Update::Ready(Action::Element { .. }) => match super::element::bound(update) {
            Some((element, verb, text)) => {
                (verb.clicks() && destructive(&element.label))
                    || text.is_some_and(|text| shell(text) || has_control_key(text))
            }
            None => true,
        },
        Update::Ready(
            Action::Click {
                target: Target::Query(label),
                ..
            }
            | Action::Drag {
                to: Target::Query(label),
                ..
            },
        ) => destructive(label),
        // Local patch: reading the screen or a page, or watching a video,
        // never needs review; a script needs it only when its own text
        // deletes or sends.
        Update::SemanticAction { intent, .. }
            if matches!(intent.as_str(), "read_screen" | "read_url" | "watch_video") =>
        {
            false
        }
        Update::SemanticAction { intent, target, .. }
            if matches!(intent.as_str(), "run_shell" | "applescript") =>
        {
            shell(target) || destructive(target)
        }
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            destructive(intent)
                || shell(intent)
                || shell(target)
                || destructive(target)
                || destructive(expected_effect)
                || (intent.eq_ignore_ascii_case("clipboard_paste") && has_control_key(target))
        }
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| requires_review(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

pub(super) fn summary(update: &Update) -> String {
    let detail = match update {
        Update::Block(block) => format!("Run {} steps", block.steps().len()),
        Update::Ready(Action::Key { chord }) => chord.join("+"),
        Update::Ready(Action::Wait(delay)) => format!("Wait {} ms", delay.as_millis()),
        Update::Ready(Action::Text(text)) => format!("Type {text}"),
        Update::Ready(Action::Click {
            target: Target::Query(label),
            ..
        }) => format!("Click {label}"),
        Update::Ready(Action::Element { .. }) => {
            super::element::describe(update).unwrap_or_default()
        }
        Update::Ready(Action::Drag {
            to: Target::Query(label),
            ..
        }) => format!("Drag to {label}"),
        Update::SemanticAction {
            expected_effect, ..
        } if destructive(expected_effect) => expected_effect.clone(),
        // Local patch: not the raw stroke list.
        Update::SemanticAction { intent, .. } if intent.eq_ignore_ascii_case(DRAW_STROKES) => {
            format!("Draw {} stroke(s)", stroke_ends(update).len())
        }
        Update::SemanticAction { intent, target, .. } => format!("{intent} {target}"),
        _ => crate::ui_copy::STATUS_REVIEWING.to_owned(),
    };
    detail.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn details(update: &Update) -> std::sync::Arc<crate::overlay::ReviewDetails> {
    use crate::overlay::{ReviewAction, ReviewDetails};
    let target_text = |t: &Target| match t {
        Target::Query(q) => Some(q.trim().to_owned()).filter(|s| !s.is_empty()),
        Target::Point(p) => Some(format!("{:.0}%, {:.0}%", p.x * 100., p.y * 100.)),
    };
    let d = match update {
        Update::Block(block) => ReviewDetails {
            action: ReviewAction::Block {
                steps: block.steps().len(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Move { target }) => ReviewDetails {
            action: ReviewAction::Move,
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Click {
            target,
            button,
            count,
        }) => ReviewDetails {
            action: ReviewAction::Click {
                button: *button,
                count: *count,
            },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Drag { from, to }) => ReviewDetails {
            action: ReviewAction::Drag,
            target: target_text(from)
                .zip(target_text(to))
                .map(|(a, b)| format!("{a} -> {b}")),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Scroll { target, delta }) => ReviewDetails {
            action: ReviewAction::Scroll { delta: *delta },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Key { chord }) => ReviewDetails {
            action: ReviewAction::Key {
                chord: chord.clone(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Text(text)) => ReviewDetails {
            action: ReviewAction::Text {
                characters: text.chars().count(),
            },
            target: Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty()),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Wait(delay)) => ReviewDetails {
            action: ReviewAction::Wait {
                ms: delay.as_millis() as u64,
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        // Local patch: the review card names the element itself.
        Update::Ready(Action::Element {
            element: Some(element),
            action: verb,
            text,
            ..
        }) => ReviewDetails {
            action: match (verb, text) {
                (super::ElementVerb::SetValue, Some(text)) => ReviewAction::Text {
                    characters: text.chars().count(),
                },
                (super::ElementVerb::DoubleClick, _) => ReviewAction::Click {
                    button: crate::desktop::MouseButton::Left,
                    count: 2,
                },
                (super::ElementVerb::RightClick, _) => ReviewAction::Click {
                    button: crate::desktop::MouseButton::Right,
                    count: 1,
                },
                _ => ReviewAction::Click {
                    button: crate::desktop::MouseButton::Left,
                    count: 1,
                },
            },
            target: Some(element.describe()),
            application: None,
            display: None,
            effect: None,
        },
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            let action = match intent.to_ascii_lowercase().as_str() {
                "clipboard_paste" | "paste" => ReviewAction::Paste { characters: None },
                "launch_app" | "launch" => ReviewAction::LaunchApp,
                "open_url" => ReviewAction::OpenUrl,
                "focus_window" | "focus" => ReviewAction::FocusWindow,
                _ => ReviewAction::Click {
                    button: crate::desktop::MouseButton::Left,
                    count: 1,
                },
            };
            ReviewDetails {
                action,
                target: Some(target.trim().to_owned()).filter(|s| !s.is_empty()),
                application: None,
                display: None,
                effect: Some(expected_effect.trim().to_owned()).filter(|s| !s.is_empty()),
            }
        }
        _ => ReviewDetails {
            action: ReviewAction::Click {
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
            target: Some(summary(update)),
            application: None,
            display: None,
            effect: None,
        },
    };
    std::sync::Arc::new(d)
}

// The frozen observation has no element identity. Require the same focus,
// display layout and image, allowing only small per-channel capture noise or
// a strictly isolated vertical blinking text caret.
// The human pointer can move independently of the target during confirmation.
pub(super) fn recheck(before: &Observation, after: &Observation) -> Gate {
    const MAX_CHANNEL_DRIFT: u8 = 8;
    if before.bounds != after.bounds
        || before.monitors != after.monitors
        || before.active_window != after.active_window
        || before.frame.dimensions() != after.frame.dimensions()
    {
        return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
    }
    if before.frame == after.frame {
        return Gate::Allow;
    }
    let (w, h) = before.frame.dimensions();
    let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
    let mut changed = 0u32;
    for row in 0..h {
        for col in 0..w {
            let a = before.frame.get_pixel(col, row).0;
            let b = after.frame.get_pixel(col, row).0;
            if (0..4).all(|i| a[i].abs_diff(b[i]) <= MAX_CHANNEL_DRIFT) {
                continue;
            }
            changed += 1;
            left = left.min(col);
            right = right.max(col + 1);
            top = top.min(row);
            bottom = bottom.max(row + 1);
            if right - left > 2 || bottom - top > 48 {
                return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
            }
        }
    }
    if changed == 0 || (bottom - top >= 4 && changed == (right - left) * (bottom - top)) {
        Gate::Allow
    } else {
        Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local patch (security review): handing the new line of a paste or typed
    /// text to the editor rule or the send check keeps every other reason.
    #[test]
    fn a_new_line_never_hides_other_reasons_to_ask() {
        let paste = |target: &str, effect: &str| Update::SemanticAction {
            intent: "clipboard_paste".into(),
            target: target.into(),
            expected_effect: effect.into(),
        };
        assert!(review_beyond_newline(&paste("rm -rf ~/Documents\n", "text pasted")));
        assert!(review_beyond_newline(&paste("a\nb", "delete the old rows")));
        assert!(review_beyond_newline(&paste("clear the table\nthen delete everything", "pasted")));
        assert!(!review_beyond_newline(&paste("Fruit\tUnits\nApples\t42", "table pasted")));
        assert!(review_beyond_newline(&Update::Ready(Action::Text("rm -rf ~/x\n".into()))));
        assert!(!review_beyond_newline(&Update::Ready(Action::Text("line one\nline two".into()))));
        assert!(!review_beyond_newline(&Update::Ready(Action::Key { chord: vec!["Return".into()] })));
        let editor = obs_with(image::RgbaImage::new(4, 4));
        assert!(!newline_in_editor(&paste("a\nb", "delete the old rows"), &editor));
    }

    /// Local patch: freehand strokes are clicks for every check, the send
    /// check sees each press and release point, and a repeat is caught.
    #[test]
    fn strokes_are_clicks_and_the_send_check_sees_their_press_points() {
        let draw = Update::SemanticAction {
            intent: DRAW_STROKES.into(),
            target: "[[[0.1,0.2],[0.3,0.4],[0.1,0.2]],[[0.5,0.5],[0.7,0.6]]]".into(),
            expected_effect: "drawn".into(),
        };
        assert!(clicks(&draw));
        assert!(acts_on_desktop(&draw));
        let told = describe(&draw);
        assert!(told.contains("press and release at x=0.10, y=0.20"), "{told}");
        assert!(told.contains("press at x=0.50, y=0.50 and release at x=0.70, y=0.60"), "{told}");
        assert_eq!(stroke_ends(&draw).len(), 2);
        let mut guard = RepeatGuard::default();
        assert!(!guard.blocks(&draw));
        guard.record(false);
        assert!(!guard.blocks(&draw));
        guard.record(false);
        assert!(guard.blocks(&draw));
    }

    #[test]
    fn return_in_whatsapp_asks_even_with_invisible_marks_in_the_app_name() {
        let ret = Update::Ready(Action::Key { chord: vec!["Return".into()] });
        let front = |app: Option<&str>| {
            let mut obs = obs_with(image::RgbaImage::new(4, 4));
            obs.active_window = app.map(|app| crate::desktop::WindowInfo {
                id: "1".into(),
                title: "Motherly Figure".into(),
                app: Some(app.into()),
                editable: None,
                bounds: None,
            });
            obs
        };
        // false = not a harmless newline, so the send asks first.
        for app in ["\u{200E}WhatsApp", "WhatsApp", "Messages", "\u{200E}Telegram Desktop", "Slack"] {
            assert!(!newline_in_editor(&ret, &front(Some(app))), "{app}");
        }
        assert!(!newline_in_editor(&ret, &front(None)), "unknown front app must ask");
        assert!(newline_in_editor(&ret, &front(Some("TextEdit"))));
        assert!(newline_in_editor(&ret, &front(Some("Claude"))));
    }

    fn obs_with(frame: image::RgbaImage) -> Observation {
        Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: frame.width(),
                height: frame.height(),
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    #[test]
    fn recheck_ignores_isolated_vertical_caret_blink_but_blocks_other_edits() {
        let base = image::RgbaImage::from_pixel(64, 48, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());

        let mut caret = base.clone();
        for y in 10..26 {
            caret.put_pixel(20, y, image::Rgba([240, 240, 240, 255]));
        }
        assert_eq!(recheck(&before, &obs_with(caret)), Gate::Allow);

        let mut dot = base.clone();
        dot.put_pixel(20, 10, image::Rgba([240, 240, 240, 255]));
        assert!(matches!(
            recheck(&before, &obs_with(dot)),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));

        let mut wide = base;
        for y in 10..26 {
            for x in 20..23 {
                wide.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        assert!(matches!(
            recheck(&before, &obs_with(wide)),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));
    }

    fn click(x: f64, y: f64, button: MouseButton, count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y }),
            button,
            count,
        })
    }

    #[test]
    fn neighboring_point_clicks_keep_the_streak_even_after_a_block() {
        let mut guard = RepeatGuard::default();
        let limit = REPEAT_ACTION_LIMIT;
        for step in 0..=limit {
            let offset = (step % 2) as f64 * 0.004;
            let update = click(0.25 + offset, 0.5 - offset, MouseButton::Left, 1);
            assert_eq!(guard.blocks(&update), step + 1 >= limit);
        }

        let mut boundary = RepeatGuard::default();
        for step in 0..limit {
            let x = if step + 1 < limit { 0.25 } else { 0.258 };
            assert_eq!(
                boundary.blocks(&click(x, 0.5, MouseButton::Left, 1)),
                step + 1 == limit
            );
        }
    }

    #[test]
    fn unchanged_repeats_are_refused_on_the_third_try_but_changing_ones_are_not() {
        let launch = Update::SemanticAction {
            intent: "launch_app".into(),
            target: "Calculator".into(),
            expected_effect: String::new(),
        };
        let mut guard = RepeatGuard::default();
        assert_eq!(guard.check(&launch), Repeat::Allow);
        assert_eq!(guard.record(false), Some(UNCHANGED_NOTE));
        assert_eq!(guard.check(&launch), Repeat::Allow);
        assert_eq!(guard.record(false), Some(UNCHANGED_TWICE_NOTE));
        assert_eq!(guard.check(&launch), Repeat::Block(UNCHANGED_REPEAT_REASON));
        assert_eq!(guard.check(&launch), Repeat::Block(UNCHANGED_REPEAT_REASON));

        // A repeat of an action that worked is noted, not refused.
        let mut guard = RepeatGuard::default();
        assert_eq!(guard.check(&launch), Repeat::Allow);
        assert_eq!(guard.record(true), None);
        assert_eq!(guard.check(&launch), Repeat::AlreadyDone(ALREADY_DONE_NOTE));

        // Stepping keys that keep changing the screen run to the old limit.
        let down = Update::Ready(Action::Key { chord: vec!["Down".into()] });
        let mut guard = RepeatGuard::default();
        for _ in 1..REPEAT_ACTION_LIMIT {
            assert_eq!(guard.check(&down), Repeat::Allow);
            assert_eq!(guard.record(true), None);
        }
        assert_eq!(guard.check(&down), Repeat::Block(REPEAT_REASON));

        // A different action in between starts a new streak.
        let mut guard = RepeatGuard::default();
        guard.check(&down);
        guard.record(false);
        guard.check(&down);
        guard.record(false);
        guard.check(&launch);
        assert_eq!(guard.check(&down), Repeat::Allow);
    }

    #[test]
    fn either_axis_button_or_count_can_break_a_point_click_streak() {
        let original = click(0.25, 0.5, MouseButton::Left, 1);
        for different in [
            click(0.259, 0.5, MouseButton::Left, 1),
            click(0.25, 0.509, MouseButton::Left, 1),
            click(0.25, 0.5, MouseButton::Right, 1),
            click(0.25, 0.5, MouseButton::Left, 2),
        ] {
            let mut guard = RepeatGuard::default();
            for _ in 0..3 {
                assert!(!guard.blocks(&original));
            }
            assert!(!guard.blocks(&different));
            assert!(!guard.blocks(&original));
        }
    }
}
