//! Local patch: the element list next to the screenshot.
//!
//! The conversation holds at most one list: the latest. A new list replaces
//! the older one in the history (screenshots are pruned the same way), and a
//! list identical to the one the model already has is not sent again, so a
//! step that changed nothing costs no extra tokens.
use serde_json::Value;

use super::bounded::{Codec, append_user};
use crate::desktop::{Observation, elements};
use crate::models::ModelError;

const OMITTED: &str = "[earlier element list omitted]";

/// The list built for this observation's frame, as text, and whether it
/// lists anything.
pub(super) fn for_observation(observation: &Observation) -> Option<(String, bool)> {
    elements::for_frame(&observation.frame)
        .map(|table| (table.render(observation.bounds), table.usable()))
}

/// Add the list to the turn, replacing any older list in the history.
pub(super) fn attach(
    codec: &impl Codec,
    history: &mut [Value],
    turn: &mut Vec<Value>,
    list: Option<(String, bool)>,
) -> Result<(), ModelError> {
    let Some((text, usable)) = list else {
        return Ok(());
    };
    match latest(history) {
        Some(previous) if previous == text => return Ok(()),
        // Nothing listed and nothing to take back: say nothing.
        None if !usable => return Ok(()),
        _ => {}
    }
    for message in history.iter_mut() {
        omit(message);
    }
    append_user(codec, turn, &text)
}

/// The last list in the conversation.
fn latest(history: &[Value]) -> Option<String> {
    fn find(value: &Value, out: &mut Option<String>) {
        match value {
            Value::String(text) if text.starts_with(elements::HEADER) => {
                *out = Some(text.clone())
            }
            Value::Array(items) => items.iter().for_each(|item| find(item, out)),
            Value::Object(map) => map.values().for_each(|item| find(item, out)),
            _ => {}
        }
    }
    history.iter().rev().find_map(|message| {
        let mut out = None;
        find(message, &mut out);
        out
    })
}

fn omit(value: &mut Value) {
    match value {
        Value::String(text) if text.starts_with(elements::HEADER) => *text = OMITTED.into(),
        Value::Array(items) => items.iter_mut().for_each(omit),
        Value::Object(map) => map.values_mut().for_each(omit),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(n: u32) -> String {
        format!("{}. Act on one:\n#1 button \"Go {n}\" (0.10,0.20)", elements::HEADER)
    }

    fn turn_text(turn: &[Value]) -> String {
        serde_json::to_string(turn).unwrap()
    }

    #[test]
    fn a_new_list_replaces_the_old_one_and_an_unchanged_one_is_not_resent() {
        let codec = crate::models::brain::chat::Protocol::OpenAI { effort: None, disable_thinking: false };
        let mut history = vec![json!({"role":"user","content":[{"type":"text","text":list(1)}]})];
        let mut turn = vec![json!({"role":"user","content":"look"})];
        attach(&codec, &mut history, &mut turn, Some((list(1), true))).unwrap();
        assert_eq!(turn.len(), 1, "unchanged list is not sent again");
        assert!(turn_text(&history).contains("Go 1"));

        attach(&codec, &mut history, &mut turn, Some((list(2), true))).unwrap();
        assert!(!turn_text(&history).contains("Go 1"));
        assert!(turn_text(&history).contains(OMITTED));
        assert!(turn_text(&turn).contains("Go 2"));
    }

    #[test]
    fn an_empty_list_is_sent_only_to_take_back_an_older_one() {
        let codec = crate::models::brain::chat::Protocol::OpenAI { effort: None, disable_thinking: false };
        let none = format!("{}: none; use coordinates.", elements::HEADER);
        let mut history = vec![json!({"role":"user","content":"hello"})];
        let mut turn = vec![json!({"role":"user","content":"look"})];
        attach(&codec, &mut history, &mut turn, Some((none.clone(), false))).unwrap();
        assert!(!turn_text(&turn).contains(elements::HEADER), "nothing to take back");

        history.push(json!({"role":"user","content":list(3)}));
        attach(&codec, &mut history, &mut turn, Some((none, false))).unwrap();
        assert!(!turn_text(&history).contains("Go 3"));
        assert!(turn_text(&turn).contains("none; use coordinates"));
        attach(&codec, &mut history, &mut turn, None).unwrap();
    }
}
