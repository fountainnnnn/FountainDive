//! Only complete function calls become control updates. No partial text or
//! provider-supplied sequence number can execute a desktop action.
use std::{sync::LazyLock, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{BrainEvent, Ctx, ModelError};
// Local patch: limits and the intent name of freehand strokes.
use crate::control::validation::{DRAW_STROKES, MAX_STROKE_POINTS, MAX_STROKES};
use crate::{
    control::{Action, ActionBlock, ControlError, ControlValidation, Envelope, Update},
    desktop::{MouseButton, NormPoint, Rect},
    models::Target,
    overlay::OverlayShape,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::models) enum FinishOnSuccess {
    #[default]
    Never,
    OnExecuted,
    OnConfirmed,
    /// Local patch: a script, launch, focus or action block whose outcome
    /// Dive itself can confirm (see `exchange::bounded::verified_finish`).
    OnVerified,
}

impl FinishOnSuccess {
    fn for_tool(name: &str) -> Self {
        match name {
            "annotate" | "circle" | "box" | "arrow" | "label" | "clear" | "key" | "text"
            | "move" | "element" => Self::OnExecuted,
            "click" | "drag" | "scroll" => Self::OnConfirmed,
            "semantic_action" | "action_block" => Self::OnVerified,
            _ => Self::Never,
        }
    }
}

pub(in crate::models) fn declarations(motor: super::MotorMode) -> Vec<Value> {
    let coordinate = json!({"type":"number", "minimum":0, "maximum":1});
    let point = json!({
        "type":"object",
        "description":"Fraction of the screen from top left (0,0) to bottom right (1,1). Use [0,1] on each axis, never pixels or [0,1000].",
        "properties":{"x":coordinate,"y":coordinate},"required":["x","y"]
    });
    let string = json!({"type":"string"});
    let guidance = match motor {
        super::MotorMode::Grounded => {
            r#"Provide an object with a short query naming only the visible control label (2-4 words, e.g. Issues tab, without surrounding landmarks). A grounding model locates the target. Use query only, never coordinates."#
        }
        super::MotorMode::Direct => {
            r#"Use {"point":{"x":0.75,"y":0.2}} with normalized screen coordinates for a clearly visible target. Text grounding is unavailable."#
        }
        super::MotorMode::Unspecified => {
            r#"Choose exactly one. Prefer {"point":{"x":0.75,"y":0.2}} for visible controls. Use {"query":"button label"} only with a grounding model."#
        }
    };
    let target = if motor == super::MotorMode::Direct {
        json!({
            "type":"object",
            "description":format!("{guidance} If the requested control is absent, obscured or ambiguous, explain that without acting. Never guess its position."),
            "properties":{"point":point},
            "required":["point"]
        })
    } else if motor == super::MotorMode::Grounded {
        json!({
            "type":"object",
            "description":format!("{guidance} If the requested control is absent, obscured or ambiguous, explain that without acting. Never guess its position."),
            "properties":{"query":string}, "required":["query"], "additionalProperties":false
        })
    } else {
        json!({
            "type":"object",
            "description":format!("{guidance} If the requested control is absent, obscured or ambiguous, explain that without acting. Never guess its position."),
            "properties":{"query":string,"point":point}
        })
    };
    // Local patch: a numbered element from the list next to the screenshot.
    let element = json!({
        "number":{"type":"integer","minimum":1,"description":"The element's number in the element list."},
        "action":{"type":"string","enum":["press","double_click","right_click","focus","set_value"]},
        "text":{"type":"string","description":"set_value only: the field's new text."}
    });
    let signed = json!({"type":"integer","minimum":i32::MIN,"maximum":i32::MAX});
    let size = json!({"type":"integer","minimum":1,"maximum":u32::MAX});
    let rect = json!({
        "type":"object",
        "properties":{
            "x":signed, "y":signed, "width":size, "height":size
        },
        "required":["x","y","width","height"]
    });
    let function = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"name":name,"description":description,"parameters":{
            "type":"object","properties":properties,"required":required
        }})
    };
    let drawing = |description: &str| {
        format!(
            "{description} Use at most one drawing tool call per turn. Use annotate for up to 16 shapes in one update."
        )
    };
    vec![
        function(
            "move",
            "Hover the pointer without clicking. Do not call move before click, drag, or scroll.",
            json!({"target":target}),
            &["target"],
        ),
        function(
            "click",
            "Move the pointer to a target and click it (defaults to one left click; no separate move call needed). After clicking, inspect the updated screenshot: if the requested change is now visible (even if verification reports uncertain), finish by replying briefly with no tool calls instead of clicking again.",
            json!({"target":target,
            "button":{"type":"string","enum":["left","middle","right"]},"count":{"type":"integer","minimum":1,"maximum":u8::MAX,"description":CLICK_COUNT}}),
            &["target"],
        ),
        function(
            "drag",
            // Local patch: moving versus resizing, the commonest drag miss.
            "Drag from one target to another. To move a shape, line or other item, start on its body or outline, away from the small handles at its corners, edge midpoints and line ends: a drag that starts on a handle resizes or reshapes it. After acting, inspect the updated screenshot before repeating.",
            json!({"from":target,"to":target}),
            &["from", "to"],
        ),
        function(
            "scroll",
            "Scroll in whole mouse-wheel ticks. Positive scrolls up, negative scrolls down. Use 3 ticks for a small scroll or 8 for approximately one page. Use 1 to 20 ticks in either direction. Never use pixel distances. Inspect the updated screenshot before repeating.",
            json!({"target":target,"delta":{"type":"integer","minimum":-20,"maximum":20}}),
            &["target", "delta"],
        ),
        function(
            "key",
            r#"Press a key chord. Supply separate key names, e.g. ["Ctrl","L"]."#,
            json!({"chord":{"type":"array","items":string}}),
            &["chord"],
        ),
        function("text", "Type text", json!({"text":string}), &["text"]),
        function(
            "inspect",
            "Take a zoomed close-up of a small target, only to make out tiny icons or controls. Never use it to read text: semantic_action read_screen returns all text on screen at once.",
            json!({"target":target}),
            &[],
        ),
        function(
            "wait",
            // Local patch: long waits end once the screen has settled.
            "Wait up to a whole number of milliseconds, for example for a page or window to load. A wait of 1000 ms or more ends early once the screen has changed and then held still, so ask for the longest it could need.",
            json!({"ms":{"type":"integer","minimum":0}}),
            &["ms"],
        ),
        function(
            "stop",
            "Shut down and exit the FountainDive assistant session immediately. Never call stop to complete a normal user request; finish by responding to the user with no tool calls instead.",
            json!({}),
            &[],
        ),
        function(
            "circle",
            &drawing("Draw a circle at a point in [0,1] with radius_px > 0."),
            json!({"center":point,"radius_px":{"type":"number","description":"Radius in pixels, greater than zero."}}),
            &["center", "radius_px"],
        ),
        function(
            "box",
            &drawing("Outline a rectangle in desktop pixels."),
            json!({"bounds":rect}),
            &["bounds"],
        ),
        function(
            "arrow",
            &drawing("Draw an arrow between points in [0,1]."),
            json!({"from":point,"to":point}),
            &["from", "to"],
        ),
        function(
            "label",
            &drawing("Place a text label at a point in [0,1]."),
            json!({"at":point,"text":string}),
            &["at", "text"],
        ),
        function(
            "annotate",
            "Draw up to 16 shapes in one update. Use at most one drawing tool call per turn. Points use [0,1], boxes use desktop pixels, and radius_px > 0.",
            json!({"shapes":{
                "type":"array",
                "description":"1 to 16 overlay shapes; each item supplies one of circle, box, arrow, or label.",
                "items":{"type":"object","properties":{
                    "circle":{"type":"object","properties":{
                        "center":point,"radius_px":{"type":"number"}
                    },"required":["center","radius_px"]},
                    "box":{"type":"object","properties":{"bounds":rect},"required":["bounds"]},
                    "arrow":{"type":"object","properties":{"from":point,"to":point},"required":["from","to"]},
                    "label":{"type":"object","properties":{"at":point,"text":string},"required":["at","text"]}
                }}
            }}),
            &["shapes"],
        ),
        function(
            "action_block",
            // Local patch: the limit follows ActionBlock::MAX_STEPS.
            &format!("When blocks are enabled, propose 1 to {} sequential steps. Use exactly one action per item. A review stops the sequence.", ActionBlock::MAX_STEPS),
            // Local patch: every step kind is a closed object with only its
            // declared fields, and a step has exactly one kind. The step
            // bodies used to be open objects, so nothing in the schema stopped
            // a model from inventing a field ("count_tap" for count) or
            // putting two kinds in one step; each such block was rejected.
            json!({"steps":{"type":"array","minItems":1,"maxItems":ActionBlock::MAX_STEPS,
                "items":{"type":"object","additionalProperties":false,"minProperties":1,"maxProperties":1,
                    "description":"One step: an object with exactly one key, the kind of step. Put a second action in a separate step.",
                    "properties":block_steps(&target, &element)}
            }}),
            &["steps"],
        ),
        function("clear", &drawing("Clear the annotations."), json!({}), &[]),
        function(
            "element",
            "Act on a control from the element list that comes with the screenshot, by its number. action: press (its own action, for buttons, checkboxes, tabs, links, menu items and rows; else a click at its centre), double_click, right_click (its menu), focus (keyboard focus), set_value (replace a text field's text with text). If the element moved or is gone, nothing happens and a new screenshot and list come back.",
            element,
            &["number", "action"],
        ),
        function(
            "semantic_action",
            "Request a native action: focus_window, launch_app, open_url, clipboard_paste, or a fast shortcut that needs no screen: run_shell (target is a zsh command; returns its output), applescript (target is AppleScript for Mac apps such as Notes, Finder, Calendar, Safari; returns its result), read_url (target is a URL, or \"URL @N\" to read on from character N; returns the page's main text with its place in the whole page, and the links in it to follow), read_screen (target empty; returns every line of text on the main screen with its x,y position, exactly as written, in any language), watch_video (target is a video URL or file path, or empty for the video in the browser tab or player in front; optional from/to in seconds pick a part; returns the transcript with times, and stills from the video follow as images). Use click or key to minimize or close a window.",
            json!({
                // Local patch: intent is one name from a fixed list. Models
                // wrote a description here instead ("Create folder on
                // Desktop"), which failed and cost a step every time.
                "intent":{"type":"string","enum":SEMANTIC_INTENTS,
                    "description":"Exactly one of these names, never a description of the step."},
                "target":{"type":"string","description":"Plain text such as a window title, application name, URL or paste content."},
                "expected_effect":{"type":"string","description":"Describe the expected change for verification."},
                // Local patch: optional part of the video for watch_video.
                "from":{"type":"number","description":"watch_video only: start of the part to watch, in seconds."},
                "to":{"type":"number","description":"watch_video only: end of the part to watch, in seconds."}
            }),
            &["intent", "target", "expected_effect"],
        ),
        // Local patch: freehand drawing. drag only makes one straight line
        // per model step, so a circle took a dozen round trips.
        function(
            "draw_strokes",
            "Draw by hand with the mouse in an app or web page, for drawing with its pen, brush, pencil or sketch tool (select that tool first). Each stroke presses the mouse button at its first point, moves through its points in order and releases at the last; give a whole figure in one call. Use enough points for curves (about 30 for a circle), at most 400 points in one call. Points are screen fractions. A stroke must move: to press one spot use click. Not for moving items or selecting text: use drag.",
            json!({
                "strokes":{"type":"array","minItems":1,"maxItems":MAX_STROKES,
                    "description":"Strokes in drawing order; each is a list of 2 or more points.",
                    "items":{"type":"array","minItems":2,"maxItems":MAX_STROKE_POINTS,"items":point}},
                "expected_effect":{"type":"string","description":"What should appear."}
            }),
            &["strokes"],
        ),
    ]
}

/// Local patch: how many clicks, described where the model reads it.
const CLICK_COUNT: &str = "Number of clicks: 2 for a double click. Default 1.";

/// Local patch: the step kinds of an action block, each a closed object.
fn block_steps(target: &Value, element: &Value) -> Value {
    let string = json!({"type":"string"});
    let step = |properties: Value, required: &[&str]| {
        json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
    };
    json!({
        "move":step(json!({"target":target}), &["target"]),
        "click":step(json!({"target":target,
            "button":{"type":"string","enum":["left","middle","right"]},
            "count":{"type":"integer","minimum":1,"maximum":255,"description":CLICK_COUNT}}), &["target"]),
        "type_text":step(json!({"text":string}), &["text"]),
        "press_key":step(json!({"chord":{"type":"array","items":string,"minItems":1,
            "description":"One key chord, e.g. [\"Command\",\"A\"]. Another key press is another step."}}), &["chord"]),
        "scroll":step(json!({"target":target,"delta":{"type":"integer","minimum":-20,"maximum":20}}), &["target","delta"]),
        "wait":step(json!({"ms":{"type":"integer","minimum":0}}), &["ms"]),
        // Local patch: drags in a block (placing or joining shapes).
        "drag":step(json!({"from":target,"to":target}), &["from","to"]),
        "element":step(element.clone(), &["number","action"])
    })
}

/// Local patch: the names semantic_action accepts.
const SEMANTIC_INTENTS: [&str; 9] = [
    "focus_window",
    "launch_app",
    "open_url",
    "clipboard_paste",
    "run_shell",
    "applescript",
    "read_url",
    "read_screen",
    "watch_video",
];

/// Local patch: when the model wrote a description instead of an intent
/// name, the target usually shows what it meant: AppleScript, a web address
/// or a shell command. None when the target does not say.
fn intent_from_target(description: &str, target: &str) -> Option<&'static str> {
    let target = target.trim();
    let lower = target.to_ascii_lowercase();
    if lower.starts_with("tell application") || lower.contains("\ntell application") {
        return Some("applescript");
    }
    if url::Url::parse(target)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
    {
        // A page is read when the step is about its text, else shown.
        let reads = ["read", "fetch", "text", "look", "get ", "check", "find"]
            .iter()
            .any(|word| description.contains(word));
        return Some(if reads { "read_url" } else { "open_url" });
    }
    let syntax = ["&&", "||", "|", ";", ">", "$(", "$HOME", "~/", "\n"]
        .iter()
        .any(|token| target.contains(token));
    let program = target
        .split_whitespace()
        .next()
        .filter(|_| target.contains(char::is_whitespace))
        .is_some_and(|word| {
            !word.contains('/')
                && ["/bin", "/usr/bin", "/usr/sbin", "/sbin", "/opt/homebrew/bin", "/usr/local/bin"]
                    .iter()
                    .any(|dir| std::path::Path::new(dir).join(word).is_file())
        });
    (syntax || program).then_some("run_shell")
}

pub(in crate::models) fn allow_finish_on_success(tools: &mut [Value]) {
    for tool in tools {
        if FinishOnSuccess::for_tool(tool["name"].as_str().unwrap_or_default())
            != FinishOnSuccess::Never
        {
            // Local patch: the closing words come with the step, so a step
            // Dive can confirm ends the task without another model turn.
            tool["parameters"]["properties"]["finish_on_success"] = json!({
                "type":"boolean",
                "description":"Set true on the step that completes the user's whole request, and put what you will tell the user afterwards in closing; what you learned in earlier steps can go in closing. If Dive confirms the step worked (a command or AppleScript that exited successfully and printed nothing, the launched app in front, the window focused, every step of a block done), it shows closing and the task ends with no further turn; otherwise the result comes back to you as usual. Dive checks a command by its exit status, so on this step leave out listings, cat or echo added only to check it: any output sends the result back to you. Never use it when your answer depends on what this step returns (read_url, read_screen, a command whose output you need)."
            });
            tool["parameters"]["properties"]["closing"] = json!({
                "type":"string",
                "description":"With finish_on_success: your final words to the user, written as if the step worked (for example \"Done — Chess is open.\")."
            });
        }
    }
}

// Gemini's Schema protobuf rejects additionalProperties.
pub(in crate::models) fn strip_additional_properties(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("additionalProperties");
            for child in map.values_mut() {
                strip_additional_properties(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_additional_properties(item);
            }
        }
        _ => {}
    }
}

const TARGET_ERROR: &str = r#"TARGET_MODE_MISMATCH: Use query only, e.g. {"query":"Save"}, for each target or drag endpoint. Omit coordinates."#;

const TARGET_MODE_MISMATCH: &str = "TARGET_MODE_MISMATCH";

pub(in crate::models) struct ToolError {
    pub error: ModelError,
    code: &'static str,
}

impl ToolError {
    pub(in crate::models) fn is_target_mismatch(&self) -> bool {
        self.code == TARGET_MODE_MISMATCH
    }
}

impl From<ModelError> for ToolError {
    fn from(error: ModelError) -> Self {
        Self {
            error,
            code: "INVALID_TOOL_ARGUMENTS",
        }
    }
}

pub(in crate::models) fn feedback<T>(result: &Result<T, ToolError>) -> Value {
    match result {
        Err(failure) => {
            json!({"status":"failed","code":failure.code,"error":failure.error.to_string()})
        }
        Ok(_) => {
            json!({"status":"skipped","error":"Skipped due to another invalid call. Retry the corrected batch."})
        }
    }
}

/// Local patch: tools that only bundle what other tools do one at a time.
/// When one keeps being rejected it is withheld for the rest of the turn,
/// and this note tells the model how to send the same work instead.
pub(in crate::models) fn single_steps_instead(name: &str) -> Option<&'static str> {
    match name {
        "action_block" => Some(
            "[from Dive, not the user] Your action_block could not be read twice in a row, so it is off for now. Send the same steps as separate tool calls, one tool call per step (click, key, text, drag, element, wait), in one reply if you like.",
        ),
        _ => None,
    }
}

pub(in crate::models) struct RejectedBatch {
    pub error: ModelError,
    pub responses: Vec<Value>,
}

/// Stage all calls in provider order. Even skipped siblings need a tool result.
pub(in crate::models) fn batch<'a>(
    motor: super::MotorMode,
    calls: impl Iterator<Item = &'a super::chat::Call>,
    chat: bool,
) -> Result<(Vec<Update>, FinishOnSuccess), RejectedBatch> {
    let results: Vec<_> = calls
        .map(|call| checked(motor, &call.name, call.args()?, chat))
        .collect();
    let mut finish = FinishOnSuccess::Never;
    let mut updates = Vec::with_capacity(results.len());
    if let Some(index) = results.iter().position(Result::is_err) {
        let responses = results.iter().map(feedback).collect();
        let mut results = results;
        let failure = results.swap_remove(index).unwrap_err();
        return Err(RejectedBatch {
            error: failure.error,
            responses,
        });
    }
    if let [Ok((_, rule))] = results.as_slice() {
        finish = *rule;
    }
    updates.extend(results.into_iter().flatten().map(|(update, _)| update));
    Ok((updates, finish))
}

fn serialized_coordinates(text: &str) -> bool {
    serde_json::from_str::<Value>(text.trim()).is_ok_and(|v| {
        v.as_object().is_some_and(|o| {
            o.contains_key("bounds")
                || o.contains_key("point")
                || o.contains_key("x")
                || o.contains_key("y")
        })
    })
}

fn valid_query_str(text: &str) -> bool {
    let trimmed = text.trim();
    let query = trimmed
        .get(..6)
        .filter(|prefix| prefix.eq_ignore_ascii_case("query:"))
        .map_or(trimmed, |prefix| {
            let _ = prefix;
            trimmed[6..].trim()
        });
    !query.is_empty() && !serialized_coordinates(query) && !coordinate_pair(query)
}

fn query_only(value: &Value) -> bool {
    value.as_str().is_some_and(valid_query_str)
        || (value.as_object().is_some_and(|o| o.len() == 1)
            && value["query"].as_str().is_some_and(valid_query_str))
}

fn check_block_mode(motor: super::MotorMode, steps: &Value) -> Result<(), ToolError> {
    let Some(steps) = steps.as_array() else {
        return Ok(());
    };
    for step in steps {
        for name in ["move", "click", "scroll", "drag"] {
            if let Some(args) = step.get(name) {
                check_mode(motor, name, args)?;
            }
        }
    }
    Ok(())
}

impl ActionBlock {
    /// Experimental opt-in decoder. Never run this on streamed text fragments.
    /// Each argument is a JSON string. Separate complete steps with semicolons.
    pub fn parse_terse(line: &str, motor: super::MotorMode) -> Result<Self, ModelError> {
        let syntax = || invalid("Expected a complete click, type or key proposal");
        if line.contains(['\r', '\n']) {
            return Err(syntax());
        }
        let mut rest = line.trim();
        let mut steps = Vec::new();
        loop {
            if steps.len() == Self::MAX_STEPS {
                return Err(invalid(format!("Expected 1 to {} steps", Self::MAX_STEPS)));
            }
            let (verb, arg) = rest.split_once(' ').ok_or_else(syntax)?;
            let (field, raw) = arg.trim_start().split_once('=').ok_or_else(syntax)?;
            let grounded = verb == "click" && motor == super::MotorMode::Grounded;
            if grounded
                && (matches!(field, "x" | "y" | "point" | "bounds")
                    || raw.starts_with(['{', '['])
                    || coordinate_pair(raw))
            {
                return Err(invalid(TARGET_ERROR));
            }
            let mut values = serde_json::Deserializer::from_str(raw).into_iter::<String>();
            let value = values.next().and_then(Result::ok).ok_or_else(syntax)?;
            let step = match (verb, field) {
                ("click", "target") => {
                    json!({"click":{"target":{"query":value},"button":"left","count":1}})
                }
                ("type", "text") => json!({"type_text":{"text":value}}),
                ("key", "name") => {
                    json!({"press_key":{"chord":value.split('+').map(str::trim).collect::<Vec<_>>()}})
                }
                _ => return Err(syntax()),
            };
            steps.push(step);
            rest = raw[values.byte_offset()..].trim_start();
            if rest.is_empty() {
                break;
            }
            rest = rest.strip_prefix(';').ok_or_else(syntax)?.trim_start();
        }
        let (Update::Block(block), _) =
            checked(motor, "action_block", json!({"steps":steps}), false)
                .map_err(|failure| failure.error)?
        else {
            unreachable!()
        };
        Ok(block)
    }
}

fn coordinate_pair(query: &str) -> bool {
    let mut parts = query
        .trim_matches([' ', '(', ')', '[', ']'])
        .split([',', ' '])
        .filter(|v| !v.is_empty());
    (0..2).all(|_| parts.next().is_some_and(|v| v.parse::<f64>().is_ok())) && parts.next().is_none()
}

fn check_mode(motor: super::MotorMode, name: &str, args: &Value) -> Result<(), ToolError> {
    if motor == super::MotorMode::Grounded {
        let valid = match name {
            "action_block" => {
                check_block_mode(motor, &args["steps"])?;
                true
            }
            "semantic_action" => !args["target"].as_str().is_some_and(serialized_coordinates),
            "drag" => {
                query_only(&args["from"])
                    && query_only(&args["to"])
                    && args.get("point").is_none()
                    && args.get("bounds").is_none()
                    && args.get("target").is_none()
            }
            "click" | "move" | "scroll" | "inspect" => {
                (name == "inspect" && args.is_object() && args["target"].is_null()
                    || query_only(&args["target"]))
                    && ["point", "bounds", "from", "to"]
                        .iter()
                        .all(|key| args.get(key).is_none())
            }
            _ => true,
        };
        if !valid {
            return Err(ToolError {
                error: invalid(TARGET_ERROR),
                code: TARGET_MODE_MISMATCH,
            });
        }
    }
    Ok(())
}

fn check_fields(name: &str, args: &Value, chat: bool) -> Result<(), ModelError> {
    // Top-level keys do not vary with motor mode.
    static SCHEMAS: LazyLock<Vec<Value>> =
        LazyLock::new(|| declarations(super::MotorMode::Unspecified));
    let schema = SCHEMAS
        .iter()
        .find(|tool| tool["name"] == name)
        .ok_or_else(|| invalid("Unknown desktop tool"))?;
    if args.as_object().is_some_and(|args| {
        args.keys().any(|key| {
            !(chat && (key == "finish_on_success" || key == "closing"))
                && schema["parameters"]["properties"].get(key).is_none()
        })
    }) {
        return Err(invalid(
            "Unexpected tool argument. Use only declared fields.",
        ));
    }
    Ok(())
}

/// A typed gateway action is externally tagged. Check the original fields
/// before serde can discard an extra coordinate next to a valid target.
pub(in crate::models) fn gateway_update(
    motor: super::MotorMode,
    value: Value,
) -> Result<Update, ToolError> {
    if let Some(steps) = value.get("block") {
        check_block_mode(motor, steps)?;
    }
    if let Some(args) = value.get("semantic_action") {
        check_mode(motor, "semantic_action", args)?;
    }
    if let Some(action) = value["ready"].as_object() {
        for (name, args) in action {
            check_mode(motor, name, args)?;
            // Typed text and wait carry a string and a Duration, respectively.
            if !matches!(name.as_str(), "text" | "wait") {
                check_fields(name, args, false)?;
            }
        }
    }
    validated(serde_json::from_value(value).map_err(|_| super::transport::invalid_response())?)
        .map_err(Into::into)
}

/// Local patch: a block whose steps came as JSON text (`"steps":"[{...}]"`,
/// or a step written as `"{\"click\":...}"`) is read as the array or object
/// that text holds. Models do this often: it was 4 of the 5 rejected calls in
/// one day's runs, each cost a model turn, and after a rejection the model
/// went back to one action per turn. Every step is still checked as before.
fn steps_from_text(mut args: Value) -> Value {
    let parsed = |text: &str| serde_json::from_str::<Value>(text.trim()).ok();
    if let Some(steps) = args
        .get("steps")
        .and_then(Value::as_str)
        .and_then(parsed)
        .filter(Value::is_array)
    {
        args["steps"] = steps;
    }
    if let Some(items) = args.get_mut("steps").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(step) = item.as_str().and_then(parsed).filter(Value::is_object) {
                *item = step;
            }
        }
    }
    args
}

/// Check the raw object before the permissive legacy target parser can discard fields.
pub(in crate::models) fn checked(
    motor: super::MotorMode,
    name: &str,
    args: Value,
    chat: bool,
) -> Result<(Update, FinishOnSuccess), ToolError> {
    // Local patch: steps sent as JSON text are read as the steps they hold.
    let args = if name == "action_block" {
        steps_from_text(args)
    } else {
        args
    };
    let validate = || -> Result<_, ToolError> {
        check_mode(motor, name, &args)?;
        let finish = match args.get("finish_on_success") {
            None | Some(Value::Null | Value::Bool(false)) => FinishOnSuccess::Never,
            Some(Value::Bool(true)) => FinishOnSuccess::for_tool(name),
            Some(_) => return Err(invalid("finish_on_success must be a boolean").into()),
        };
        if args.get("closing").is_some_and(|c| !c.is_string() && !c.is_null()) {
            return Err(invalid("closing must be a string").into());
        }
        let update = parse(name, &args).and_then(validated)?;
        check_fields(name, &args, chat)?;
        Ok((update, finish))
    };
    validate().inspect_err(|failure| warn_rejected(name, &args, &failure.error))
}

// Only declared field names and numbers in numeric fields are safe to show.
// The schema also bounds recursion and output size regardless of the payload.
fn sanitized(args: &Value, schema: &Value) -> Value {
    match args {
        Value::Object(fields) => {
            let mut summary = serde_json::Map::new();
            if let Some(properties) = schema["properties"].as_object() {
                for (key, property) in properties {
                    if let Some(value) = fields.get(key) {
                        summary.insert(key.clone(), sanitized(value, property));
                    }
                }
            }
            if fields.len() > summary.len() {
                summary.insert("extra_fields".into(), json!(fields.len() - summary.len()));
            }
            Value::Object(summary)
        }
        Value::Number(_) if matches!(schema["type"].as_str(), Some("number" | "integer")) => {
            args.clone()
        }
        Value::Number(_) => json!("<number>"),
        Value::String(_) => json!("<string>"),
        Value::Array(items) => json!({"items":items.len()}),
        Value::Bool(_) | Value::Null => args.clone(),
    }
}

pub(in crate::models) fn warn_rejected(name: &str, args: &Value, error: &ModelError) {
    let tool = declarations(super::MotorMode::Unspecified)
        .into_iter()
        .find(|tool| tool["name"] == name)
        .unwrap_or_default();
    tracing::warn!(
        tool = tool["name"].as_str().unwrap_or("<unknown>"),
        reason = %error,
        args = %sanitized(args, &tool["parameters"]),
        "Rejected desktop tool call"
    );
}

#[cfg(test)]
pub(in crate::models) fn update(name: &str, args: Value) -> Result<Update, ModelError> {
    checked(super::MotorMode::Unspecified, name, args, false)
        .map(|(update, _)| update)
        .map_err(|failure| failure.error)
}

fn invalid(message: impl Into<String>) -> ModelError {
    ModelError::Protocol(message.into())
}

// Live can encode an integer as 1.0. Never round fractional values or
// saturate a conversion. Keep native JSON integers at their full precision.
fn integer<T: TryFrom<i128>>(value: &Value, expected: &str) -> Result<T, ModelError> {
    value
        .as_number()
        .and_then(|n| {
            n.as_i128().or_else(|| {
                let f = n.as_f64()?;
                (f.fract() == 0.0 && f.abs() < (1u64 << 53) as f64).then_some(f as i128)
            })
        })
        .and_then(|n| T::try_from(n).ok())
        .ok_or_else(|| invalid(expected))
}

fn point(value: &Value, field: &str) -> Result<NormPoint, ModelError> {
    let axis = |key: &str| {
        value[key]
            .as_f64()
            .ok_or_else(|| invalid(format!("{field}.{key} must be a number in [0,1]")))
    };
    Ok(NormPoint {
        x: axis("x")?,
        y: axis("y")?,
    })
}

fn rect(value: &Value, field: &str) -> Result<Rect, ModelError> {
    Ok(Rect {
        x: integer(
            &value["x"],
            &format!("{field}.x must be a signed 32-bit pixel coordinate"),
        )?,
        y: integer(
            &value["y"],
            &format!("{field}.y must be a signed 32-bit pixel coordinate"),
        )?,
        width: integer(
            &value["width"],
            &format!("{field}.width must be a positive 32-bit integer in pixels"),
        )?,
        height: integer(
            &value["height"],
            &format!("{field}.height must be a positive 32-bit integer in pixels"),
        )?,
    })
}

fn overlay_shape(value: &Value, index: usize) -> Result<OverlayShape, ModelError> {
    let prefix = format!("shapes[{index}]");
    let Some(entries) = value.as_object().filter(|entries| entries.len() == 1) else {
        return Err(invalid(format!(
            "{prefix} must be an object specifying exactly one of circle, box, arrow or label"
        )));
    };
    let (kind, body) = entries.iter().next().expect("checked len == 1");
    let kind = match kind.as_str() {
        "circle" | "box" | "arrow" | "label" => kind.as_str(),
        _ => {
            return Err(invalid(format!(
                "{prefix} must specify one of circle, box, arrow or label"
            )));
        }
    };
    if !body.is_object() {
        return Err(invalid(format!("{prefix}.{kind} must be a JSON object")));
    }
    match kind {
        "circle" => Ok(OverlayShape::Circle {
            center: point(&body["center"], &format!("{prefix}.circle.center"))?,
            radius_px: body["radius_px"].as_f64().ok_or_else(|| {
                invalid(format!(
                    "{prefix}.circle.radius_px must be a positive number in pixels"
                ))
            })?,
        }),
        "box" => Ok(OverlayShape::Box {
            bounds: rect(&body["bounds"], &format!("{prefix}.box.bounds"))?,
        }),
        "arrow" => Ok(OverlayShape::Arrow {
            from: point(&body["from"], &format!("{prefix}.arrow.from"))?,
            to: point(&body["to"], &format!("{prefix}.arrow.to"))?,
        }),
        "label" => Ok(OverlayShape::Label {
            at: point(&body["at"], &format!("{prefix}.label.at"))?,
            text: body["text"]
                .as_str()
                .map(String::from)
                .ok_or_else(|| invalid(format!("{prefix}.label.text must be a string")))?,
        }),
        _ => Err(invalid(format!(
            "{prefix} must specify one of circle, box, arrow or label"
        ))),
    }
}

fn target(value: &Value, field: &str) -> Result<Target, ModelError> {
    if let Some(query) = value.as_str() {
        let trimmed = query.trim();
        let stripped = trimmed
            .get(..6)
            .filter(|prefix| prefix.eq_ignore_ascii_case("query:"))
            .map(|_| trimmed[6..].trim())
            .filter(|rest| !rest.is_empty());
        return Ok(Target::Query(stripped.unwrap_or(query).into()));
    }
    if let Some(fields) = value.as_object().filter(|fields| fields.len() == 1) {
        if let Some(query) = fields.get("query").and_then(Value::as_str) {
            return Ok(Target::Query(query.into()));
        }
        if let Some(p) = fields.get("point") {
            return point(p, &format!("{field}.point")).map(Target::Point);
        }
    }
    Err(invalid(format!(
        r#"{field} must contain exactly one of {{"query":"label"}} or {{"point":{{"x":0.5,"y":0.5}}}} with coordinates in [0,1]"#
    )))
}

/// Local patch: move `count` and `button` written inside a click's target out
/// to the click itself, unless the click already has its own.
fn hoist_click_fields(body: &mut serde_json::Map<String, Value>) {
    let Some(target) = body.get_mut("target").and_then(Value::as_object_mut) else {
        return;
    };
    let mut moved = Vec::new();
    for key in ["count", "button"] {
        if let Some(value) = target.remove(key) {
            moved.push((key, value));
        }
    }
    for (key, value) in moved {
        body.entry(key).or_insert(value);
    }
}

fn parse(name: &str, args: &Value) -> Result<Update, ModelError> {
    if !args.is_object() {
        return Err(invalid("Tool arguments must be a JSON object"));
    }
    let string = |key: &str| {
        args[key]
            .as_str()
            .map(String::from)
            .ok_or_else(|| invalid(format!("{key} must be a string")))
    };
    let action = match name {
        "action_block" => {
            let mut steps = args["steps"].clone();
            if let Some(items) = steps.as_array_mut() {
                for item in items {
                    let Some(map) = item.as_object_mut() else {
                        continue;
                    };
                    // Local patch: the same verb spellings as the element tool.
                    if let Some(body) = map.get_mut("element").and_then(Value::as_object_mut)
                        && let Some(verb) = body.get("action").and_then(Value::as_str)
                        && let Some(verb) = element_verb(verb)
                    {
                        body.insert("action".into(), serde_json::to_value(verb).unwrap_or_default());
                    }
                    for variant in ["move", "click", "scroll"] {
                        if let Some(body) = map.get_mut(variant).and_then(Value::as_object_mut)
                            && let Some(raw) = body.get("target")
                            && raw.is_string()
                            && let Ok(Target::Query(q)) = target(raw, "target")
                        {
                            body.insert("target".into(), json!({"query": q}));
                        }
                    }
                    // Local patch: a click's count or button written inside its
                    // target ({"target":{"point":..,"count":2}}) belongs to
                    // the click. Models do this often; the whole block was
                    // rejected and three rejections paused the task.
                    if let Some(body) = map.get_mut("click").and_then(Value::as_object_mut) {
                        hoist_click_fields(body);
                    }
                    // Local patch: the same for both ends of a drag step.
                    if let Some(body) = map.get_mut("drag").and_then(Value::as_object_mut) {
                        for end in ["from", "to"] {
                            if let Some(raw) = body.get(end)
                                && raw.is_string()
                                && let Ok(Target::Query(q)) = target(raw, end)
                            {
                                body.insert(end.into(), json!({"query": q}));
                            }
                        }
                    }
                }
            }
            // Local patch: say which step is wrong and how a step looks. The
            // bare "Expected 1 to 10 complete action steps" left the model
            // guessing; after two rejections it stopped using blocks for the
            // rest of a task and drew a diagram one action per turn.
            let detail = match &steps {
                Value::Array(items) if items.is_empty() || items.len() > ActionBlock::MAX_STEPS => {
                    format!("a block has 1 to {} steps, not {}", ActionBlock::MAX_STEPS, items.len())
                }
                Value::Array(items) => items
                    .iter()
                    .enumerate()
                    .find_map(|(n, item)| {
                        serde_json::from_value::<crate::control::ActionBlockStep>(item.clone())
                            .err()
                            .map(|error| format!("step {} is not a valid step ({error})", n + 1))
                    })
                    .unwrap_or_else(|| "the steps are not valid".into()),
                _ => "steps must be an array of step objects".into(),
            };
            return serde_json::from_value(steps).map(Update::Block).map_err(|_| {
                invalid(format!(
                    "Action block rejected: {detail}. Each step is an object with one key, for example \
                     {{\"click\":{{\"target\":{{\"point\":{{\"x\":0.5,\"y\":0.4}}}}}}}}, \
                     {{\"type_text\":{{\"text\":\"Plan\"}}}}, {{\"press_key\":{{\"chord\":[\"Return\"]}}}}, \
                     {{\"drag\":{{\"from\":{{\"point\":{{\"x\":0.3,\"y\":0.5}}}},\"to\":{{\"point\":{{\"x\":0.6,\"y\":0.5}}}}}}}}, \
                     {{\"wait\":{{\"ms\":300}}}} or {{\"element\":{{\"number\":4,\"action\":\"press\"}}}}. Fix that step and send the block again."
                ))
            });
        }
        "annotate" => {
            let shapes = match args.get("shapes") {
                Some(Value::Array(shapes)) if !shapes.is_empty() && shapes.len() <= 16 => shapes,
                _ => {
                    return Err(invalid(
                        "shapes must contain a non-empty array of 1 to 16 overlay shapes",
                    ));
                }
            };
            let changes = shapes
                .iter()
                .enumerate()
                .map(|(i, shape)| overlay_shape(shape, i))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Update::SceneDelta {
                base_revision: 0,
                changes,
            });
        }
        "semantic_action" => {
            // Local patch: accept spelling variants of the scripted shortcuts
            // ("read screen text", "run-shell") and a blank target for
            // read_screen, which needs none.
            let raw = args["intent"].as_str().unwrap_or_default().trim().to_ascii_lowercase();
            let words = raw.replace(['-', ' '], "_");
            let target_text = args["target"].as_str().unwrap_or_default();
            let intent = if SEMANTIC_INTENTS.contains(&words.as_str()) {
                words.clone()
            } else if raw.contains("watch") || words == "video" {
                "watch_video".to_owned()
            } else if raw.contains("read") && raw.contains("screen") {
                "read_screen".to_owned()
            } else if raw.contains("read") && raw.contains("url") {
                "read_url".to_owned()
            } else if let Some(intent) = intent_from_target(&raw, target_text) {
                // Local patch: a description in place of the name.
                intent.to_owned()
            } else if matches!(words.as_str(), "run_shell" | "shell" | "run_command" | "zsh" | "bash") {
                "run_shell".to_owned()
            } else if words.contains("applescript") || words == "osascript" {
                "applescript".to_owned()
            } else if raw.contains("url") || raw.contains("website") || raw.contains("link") {
                "open_url".to_owned()
            } else if raw.contains("focus") || raw.contains("switch to") || raw.contains("bring") {
                "focus_window".to_owned()
            } else if raw.contains("launch") || raw.starts_with("open") || raw.contains("start app") {
                "launch_app".to_owned()
            } else if raw.contains("paste") {
                "clipboard_paste".to_owned()
            } else {
                string("intent")?
            };
            // Local patch: watch_video takes an optional part in seconds.
            let seconds = |key: &str| match &args[key] {
                Value::Null => Ok(None),
                value => value
                    .as_f64()
                    .filter(|s| s.is_finite() && *s >= 0.0)
                    .map(Some)
                    .ok_or_else(|| invalid(format!("{key} must be a number of seconds, 0 or more"))),
            };
            let (from, to) = (seconds("from")?, seconds("to")?);
            if intent != "watch_video" && (from.is_some() || to.is_some()) {
                return Err(invalid("from and to apply only to watch_video"));
            }
            if let (Some(from), Some(to)) = (from, to)
                && to <= from
            {
                return Err(invalid("to must be later than from"));
            }
            let target = if intent == "watch_video" {
                crate::video::encode_target(args["target"].as_str().unwrap_or_default(), from, to)
            } else if intent == "read_screen" {
                args["target"]
                    .as_str()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .unwrap_or("screen")
                    .to_owned()
            } else {
                string("target")?
            };
            let expected_effect = args["expected_effect"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .map_or_else(|| string("expected_effect"), Ok)?;
            return Ok(Update::SemanticAction {
                intent,
                target,
                expected_effect,
            });
        }
        // Local patch: freehand strokes travel as a native step whose target
        // is the stroke list, checked here, as [[[x,y],...],...] fractions.
        "draw_strokes" => {
            let strokes = args["strokes"]
                .as_array()
                .filter(|s| (1..=MAX_STROKES).contains(&s.len()))
                .ok_or_else(|| invalid(format!("strokes must be a list of 1 to {MAX_STROKES} strokes")))?;
            let mut all = Vec::with_capacity(strokes.len());
            for (i, stroke) in strokes.iter().enumerate() {
                let points = stroke
                    .as_array()
                    .filter(|p| (2..=MAX_STROKE_POINTS).contains(&p.len()))
                    .ok_or_else(|| {
                        invalid(format!("strokes[{i}] must be a list of 2 to {MAX_STROKE_POINTS} points"))
                    })?;
                let mut line = Vec::with_capacity(points.len());
                for (j, p) in points.iter().enumerate() {
                    let p = point(p, &format!("strokes[{i}][{j}]"))?;
                    if !(0.0..=1.0).contains(&p.x) || !(0.0..=1.0).contains(&p.y) {
                        return Err(invalid(format!("strokes[{i}][{j}] must be in [0,1]")));
                    }
                    line.push([p.x, p.y]);
                }
                all.push(line);
            }
            let expected_effect = args["expected_effect"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("The strokes are drawn")
                .to_owned();
            return Ok(Update::SemanticAction {
                intent: DRAW_STROKES.to_owned(),
                target: serde_json::to_string(&all).unwrap_or_default(),
                expected_effect,
            });
        }
        "text" => Action::Text(string("text")?),
        "wait" => Action::Wait(Duration::from_millis(integer(
            &args["ms"],
            "ms must be a nonnegative integer in milliseconds",
        )?)),
        "stop" => Action::Stop,
        "clear" => Action::Clear,
        "element" => {
            let action = args["action"]
                .as_str()
                .and_then(element_verb)
                .ok_or_else(|| {
                    invalid("action must be press, double_click, right_click, focus or set_value")
                })?;
            Action::Element {
                number: integer(&args["number"], "number must be an element number, 1 or more")?,
                action,
                text: match &args["text"] {
                    Value::Null => None,
                    Value::String(text) => Some(text.clone()),
                    _ => return Err(invalid("text must be a string")),
                },
                element: None,
            }
        }
        "move" => Action::Move {
            target: target(&args["target"], "target")?,
        },
        "click" if args["target"].get("count").is_some() || args["target"].get("button").is_some() => {
            // Local patch: see hoist_click_fields.
            let mut fixed = args.clone();
            if let Some(body) = fixed.as_object_mut() {
                hoist_click_fields(body);
            }
            return parse(name, &fixed);
        }
        "click" => Action::Click {
            target: target(&args["target"], "target")?,
            button: match args.get("button") {
                None | Some(Value::Null) => MouseButton::Left,
                Some(value) => match value.as_str() {
                    Some("left") => MouseButton::Left,
                    Some("middle") => MouseButton::Middle,
                    Some("right") => MouseButton::Right,
                    _ => return Err(invalid("button must be left, middle or right")),
                },
            },
            count: match args.get("count") {
                None | Some(Value::Null) => 1,
                Some(n) => integer(n, "count must be an integer in [1,255]")?,
            },
        },
        "drag" => Action::Drag {
            from: target(&args["from"], "from")?,
            to: target(&args["to"], "to")?,
        },
        "scroll" => Action::Scroll {
            target: target(&args["target"], "target")?,
            delta: integer(&args["delta"], "delta must be a signed 32-bit integer")?,
        },
        "key" => Action::Key {
            chord: Vec::<String>::deserialize(&args["chord"]).map_err(|_| {
                invalid(r#"chord must be an array of key names, e.g. ["Ctrl","L"]"#)
            })?,
        },
        "inspect" => Action::Inspect {
            target: args
                .get("target")
                .filter(|v| !v.is_null())
                .map(|v| target(v, "target"))
                .transpose()?,
        },
        "circle" => Action::Circle {
            center: point(&args["center"], "center")?,
            radius_px: args["radius_px"]
                .as_f64()
                .ok_or_else(|| invalid("radius_px must be a positive number in pixels"))?,
        },
        "box" => Action::Box {
            bounds: rect(&args["bounds"], "bounds")?,
        },
        "arrow" => Action::Arrow {
            from: point(&args["from"], "from")?,
            to: point(&args["to"], "to")?,
        },
        "label" => Action::Label {
            at: point(&args["at"], "at")?,
            text: string("text")?,
        },
        _ => {
            return Err(invalid(
                "Unknown desktop tool. Use a declared function name.",
            ));
        }
    };
    Ok(Update::Ready(action))
}

/// Local patch: element actions, accepting common spellings.
fn element_verb(raw: &str) -> Option<crate::control::ElementVerb> {
    use crate::control::ElementVerb;
    let words: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    Some(match words.as_str() {
        "press" | "click" | "activate" | "tap" => ElementVerb::Press,
        "doubleclick" | "double" => ElementVerb::DoubleClick,
        "rightclick" | "showmenu" | "contextmenu" | "menu" => ElementVerb::RightClick,
        "focus" => ElementVerb::Focus,
        "setvalue" | "settext" | "type" | "typeinto" | "fill" => ElementVerb::SetValue,
        _ => return None,
    })
}

pub fn valid_point(p: NormPoint) -> bool {
    (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)
}

fn validated(update: Update) -> Result<Update, ModelError> {
    ControlValidation::update(&update).map_err(|error| match error {
        ControlError::InvalidRequest(reason) => invalid(reason),
        other => invalid(other.to_string()),
    })?;
    Ok(update)
}

#[derive(Default, Clone, Copy)]
pub(in crate::models) struct Scene {
    pub observation_id: Option<u64>,
    pub revision: u64,
}

impl Scene {
    pub fn event(
        self,
        ctx: &Ctx,
        seq: &mut u64,
        command_id: String,
        mut update: Update,
    ) -> BrainEvent {
        *seq += 1;
        if let Update::SceneDelta { base_revision, .. } = &mut update {
            *base_revision = self.revision;
        }
        BrainEvent::Update {
            envelope: Envelope {
                session_id: ctx.session_id.clone(),
                generation_id: ctx.generation_id,
                seq: *seq,
                command_id,
                observation_id: self.observation_id,
                scene_revision: self.revision,
            },
            update,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Local patch: the model invented `count_tap` and put two kinds in one
    /// step because the step bodies were open objects. Every step kind is
    /// now closed, a step has exactly one kind, and the schema still accepts
    /// what the parser accepts and refuses what it refuses.
    #[test]
    fn block_steps_are_closed_objects_with_exactly_one_kind() {
        for motor in [
            super::super::MotorMode::Direct,
            super::super::MotorMode::Grounded,
            super::super::MotorMode::Unspecified,
        ] {
            let tools = declarations(motor);
            let block = tools.iter().find(|tool| tool["name"] == "action_block").unwrap();
            let items = &block["parameters"]["properties"]["steps"]["items"];
            assert_eq!(items["additionalProperties"], false);
            assert_eq!(items["minProperties"], 1);
            assert_eq!(items["maxProperties"], 1);
            let kinds = items["properties"].as_object().unwrap();
            for kind in ["move", "click", "type_text", "press_key", "scroll", "wait", "drag", "element"] {
                let body = &kinds[kind];
                assert_eq!(body["type"], "object", "{kind}");
                assert_eq!(body["additionalProperties"], false, "{kind}");
                for required in body["required"].as_array().unwrap() {
                    assert!(body["properties"].get(required.as_str().unwrap()).is_some(), "{kind}");
                }
            }
            assert_eq!(kinds.len(), 8);
            assert!(kinds["click"]["properties"]["count"]["description"]
                .as_str()
                .unwrap()
                .contains("double click"));
        }
        // The parser keeps refusing an invented field: the schema closes the
        // door, the parser still checks every step.
        let bad = json!({"steps":[{"click":{"target":{"point":{"x":0.4,"y":0.6}},"count_tap":2}}]});
        let error = update("action_block", bad).err().unwrap().to_string();
        assert!(error.contains("count_tap") && error.contains("step 1"), "{error}");
        let two = json!({"steps":[{"click":{"target":{"point":{"x":0.4,"y":0.6}}},"press_key":{"chord":["Command","a"]}}]});
        assert!(update("action_block", two).is_err());
    }

    /// Local patch: the model wrote the steps as one JSON string (4 of the 5
    /// rejected calls in a day's runs) or a step as a string. Both are read
    /// as what they hold; each step is still checked, grounded mode still
    /// refuses coordinates, and text that is not steps is still refused.
    #[test]
    fn steps_written_as_json_text_are_read_as_steps() {
        let direct = super::super::MotorMode::Direct;
        let steps = json!([
            {"press_key":{"chord":["Command","D"]}},
            {"drag":{"from":{"point":{"x":0.308,"y":0.688}},"to":{"point":{"x":0.512,"y":0.69}}}}
        ]);
        let as_text = json!({"steps": steps.to_string()});
        let (Update::Block(block), _) = checked(direct, "action_block", as_text.clone(), true)
            .unwrap_or_else(|e| panic!("{}", e.error))
        else {
            panic!("expected a block");
        };
        let (Update::Block(plain), _) =
            checked(direct, "action_block", json!({"steps":steps}), true).ok().unwrap()
        else {
            panic!("expected a block");
        };
        assert_eq!(block, plain);
        // Padded text and steps written one by one as text.
        let padded = json!({"steps": format!("  {}\n", steps)});
        assert!(checked(direct, "action_block", padded, true).is_ok());
        let items = json!({"steps":[steps[0].to_string(), steps[1].clone()]});
        let (Update::Block(mixed), _) = checked(direct, "action_block", items, true).ok().unwrap()
        else {
            panic!("expected a block");
        };
        assert_eq!(mixed, plain);
        // Every step is still checked.
        let invented = json!({"steps": json!([{"click":{"target":{"point":{"x":0.4,"y":0.6}},"count_tap":2}}]).to_string()});
        let error = checked(direct, "action_block", invented, true).err().unwrap().error.to_string();
        assert!(error.contains("count_tap") && error.contains("step 1"), "{error}");
        assert!(
            checked(super::super::MotorMode::Grounded, "action_block", as_text, true)
                .err()
                .unwrap()
                .is_target_mismatch()
        );
        for bad in [json!({"steps":"click Save"}), json!({"steps":"{\"click\":{}}"}), json!({"steps":["oops"]})] {
            assert!(checked(direct, "action_block", bad.clone(), true).is_err(), "{bad}");
        }
    }

    /// Local patch: a block holds up to 20 steps (a five-row table took 16).
    #[test]
    fn a_block_holds_twenty_steps() {
        let typed = |n: usize| json!({"steps":(1..=n).map(|i| json!({"type_text":{"text":i.to_string()}})).collect::<Vec<_>>()});
        assert_eq!(ActionBlock::MAX_STEPS, 20);
        let (Update::Block(block), _) =
            checked(super::super::MotorMode::Direct, "action_block", typed(16), true).ok().unwrap()
        else {
            panic!("expected a block");
        };
        assert_eq!(block.steps().len(), 16);
        assert!(checked(super::super::MotorMode::Direct, "action_block", typed(20), true).is_ok());
        let error = checked(super::super::MotorMode::Direct, "action_block", typed(21), true)
            .err()
            .unwrap()
            .error
            .to_string();
        assert!(error.contains("1 to 20 steps, not 21"), "{error}");
        let block = declarations(super::super::MotorMode::Direct)
            .into_iter()
            .find(|tool| tool["name"] == "action_block")
            .unwrap();
        assert_eq!(block["parameters"]["properties"]["steps"]["maxItems"], 20);
        assert!(block["description"].as_str().unwrap().contains("1 to 20"));
    }

    #[test]
    fn only_bundling_tools_have_single_step_stand_ins() {
        assert!(single_steps_instead("action_block").is_some_and(|note| note.contains("separate tool calls")));
        for tool in ["click", "key", "text", "semantic_action", "element", "drag", "annotate"] {
            assert!(single_steps_instead(tool).is_none(), "{tool}");
        }
    }

    #[test]
    fn block_schema_and_gateway_enforce_the_same_grounded_targets() {
        let mode = super::super::MotorMode::Grounded;
        let steps = json!([{"wait":{"ms":1}},{"move":{"target":{"point":{"x":0.2,"y":0.4}}}}]);
        let args = json!({"steps":steps});
        assert!(
            checked(mode, "action_block", args.clone(), false)
                .unwrap_err()
                .is_target_mismatch()
        );
        assert!(
            gateway_update(mode, json!({"block":steps}))
                .unwrap_err()
                .is_target_mismatch()
        );
        assert!(matches!(update("action_block", args), Ok(Update::Block(_))));
        assert!(update("action_block", json!({"steps":steps,"extra":1})).is_err());
        assert!(
            update(
                "action_block",
                json!({"steps":[{"wait":{"ms":1,"extra":1}}]})
            )
            .is_err()
        );
    }

    #[test]
    fn element_calls_parse_alone_and_inside_blocks() {
        use crate::control::{ActionBlockStep, ElementVerb};
        assert_eq!(
            update("element", json!({"number":12,"action":"press"})).unwrap(),
            Update::Ready(Action::Element {
                number: 12,
                action: ElementVerb::Press,
                text: None,
                element: None,
            })
        );
        assert!(matches!(
            update("element", json!({"number":2,"action":"set_value","text":"ann"})).unwrap(),
            Update::Ready(Action::Element { action: ElementVerb::SetValue, text: Some(t), .. }) if t == "ann"
        ));
        for bad in [
            json!({"number":0,"action":"press"}),
            json!({"number":3,"action":"explode"}),
            json!({"number":3,"action":"set_value"}),
            json!({"number":3,"action":"press","text":"x"}),
            json!({"number":3,"action":"press","point":{"x":0.1,"y":0.2}}),
        ] {
            assert!(update("element", bad.clone()).is_err(), "{bad}");
        }
        // Grounded mode has no coordinates to object to.
        assert!(checked(super::super::MotorMode::Grounded, "element", json!({"number":1,"action":"focus"}), true).is_ok());
        let Update::Block(block) = update(
            "action_block",
            json!({"steps":[{"element":{"number":4,"action":"click"}},{"element":{"number":5,"action":"set_value","text":"hi"}}]}),
        )
        .unwrap() else {
            panic!("block");
        };
        assert_eq!(
            block.steps()[0],
            ActionBlockStep::Element { number: 4, action: ElementVerb::Press, text: None }
        );
        assert!(declarations(super::super::MotorMode::Direct).iter().any(|t| t["name"] == "element"));
    }

    /// Local patch: a description written in place of the intent name is read
    /// from the target's shape; exact names and app names are left alone.
    #[test]
    fn semantic_intent_descriptions_are_read_from_the_target() {
        let intent = |intent: &str, target: &str| match update(
            "semantic_action",
            json!({"intent":intent,"target":target,"expected_effect":"done"}),
        ) {
            Ok(Update::SemanticAction { intent, .. }) => intent,
            other => panic!("{other:?}"),
        };
        assert_eq!(intent("Create folder on Desktop", "mkdir -p \"$HOME/Desktop/x\""), "run_shell");
        assert_eq!(intent("Check desktop files", "ls -la ~/Desktop | grep x"), "run_shell");
        assert_eq!(intent("open image in Preview", "open -a Preview ~/Desktop/a.png"), "run_shell");
        assert_eq!(
            intent("Make a note", "tell application \"Notes\" to make new note"),
            "applescript"
        );
        assert_eq!(intent("Open Wikipedia in browser", "https://en.wikipedia.org"), "open_url");
        assert_eq!(
            intent("look up the height on Wikipedia", "https://en.wikipedia.org/wiki/X"),
            "read_url"
        );
        assert_eq!(intent("launch TextEdit app", "TextEdit"), "launch_app");
        assert_eq!(intent("run_shell", "TextEdit"), "run_shell");
        assert_eq!(intent("applescript", "https://example.com"), "applescript");
        assert_eq!(intent("watch the video", "https://example.com/v.mp4"), "watch_video");
        assert!(update(
            "semantic_action",
            json!({"intent":"Make it nicer","target":"Notes","expected_effect":"done"})
        )
        .is_ok_and(|u| matches!(u, Update::SemanticAction { intent, .. } if intent == "Make it nicer")));
    }

    /// Local patch: a click count or button written inside the target is
    /// taken as the click's own, in a block and in the click tool.
    #[test]
    fn click_fields_inside_the_target_are_moved_to_the_click() {
        let parsed = update(
            "action_block",
            json!({"steps":[{"click":{"target":{"point":{"x":0.46,"y":0.5},"count":2}}},{"type_text":{"text":"Plan"}}]}),
        )
        .unwrap();
        let Update::Block(block) = parsed else { panic!("{parsed:?}") };
        assert!(matches!(&block.steps()[0], crate::control::ActionBlockStep::Click { count: 2, .. }));
        let click = update("click", json!({"target":{"point":{"x":0.4,"y":0.5},"button":"right"}})).unwrap();
        assert!(matches!(click, Update::Ready(Action::Click { button: MouseButton::Right, count: 1, .. })));
    }

    /// Local patch: drags can be steps of an action block.
    #[test]
    fn action_blocks_carry_drag_steps() {
        let parsed = update(
            "action_block",
            json!({"steps":[
                {"press_key":{"chord":["Cmd","D"]}},
                {"drag":{"from":{"point":{"x":0.3,"y":0.5}},"to":{"point":{"x":0.6,"y":0.5}}}},
                {"drag":{"from":"Plan","to":"Build"}}
            ]}),
        )
        .unwrap();
        let Update::Block(block) = parsed else { panic!("{parsed:?}") };
        assert!(matches!(
            &block.steps()[1],
            crate::control::ActionBlockStep::Drag { from: Target::Point(_), to: Target::Point(_) }
        ));
        assert!(matches!(
            &block.steps()[2],
            crate::control::ActionBlockStep::Drag { from: Target::Query(a), to: Target::Query(b) } if a == "Plan" && b == "Build"
        ));
        assert!(update("action_block", json!({"steps":[{"drag":{"from":{"point":{"x":0.3,"y":0.5}}}}]})).is_err());
    }

    /// Local patch: strokes become one native step with checked points.
    #[test]
    fn draw_strokes_checks_points_and_keeps_the_stroke_order() {
        let ok = update(
            "draw_strokes",
            json!({"strokes":[[{"x":0.1,"y":0.2},{"x":0.3,"y":0.4}],[{"x":0.5,"y":0.5},{"x":0.6,"y":0.7},{"x":0.8,"y":0.9}]]}),
        )
        .unwrap();
        let Update::SemanticAction { intent, target, expected_effect } = ok else {
            panic!("{ok:?}")
        };
        assert_eq!(intent, "draw_strokes");
        assert_eq!(target, "[[[0.1,0.2],[0.3,0.4]],[[0.5,0.5],[0.6,0.7],[0.8,0.9]]]");
        assert!(!expected_effect.is_empty());
        for bad in [
            json!({"strokes":[]}),
            json!({"strokes":[[{"x":0.1,"y":0.2}]]}),
            json!({"strokes":[[{"x":0.1,"y":0.2},{"x":1.5,"y":0.2}]]}),
            json!({"strokes":[[[0.1,0.2],[0.3,0.4]]]}),
            json!({}),
            // A stroke that does not move is a click.
            json!({"strokes":[[{"x":0.5,"y":0.5},{"x":0.5,"y":0.5}]]}),
        ] {
            assert!(update("draw_strokes", bad.clone()).is_err(), "{bad}");
        }
        // Strokes are not an action_block step: a block cannot carry them past
        // the checks a single step gets.
        assert!(update(
            "action_block",
            json!({"steps":[{"draw_strokes":{"strokes":[[{"x":0.1,"y":0.2},{"x":0.3,"y":0.4}]]}}]})
        )
        .is_err());
    }

    #[test]
    fn annotate_requires_one_to_sixteen_shapes() {
        let shape = json!({"circle":{"center":{"x":0.5,"y":0.5},"radius_px":0.5}});
        for count in [0, 16, 17] {
            let args = json!({"shapes":vec![shape.clone(); count]});
            assert_eq!(update("annotate", args).is_ok(), count == 16, "{count}");
        }
        assert!(update("annotate", json!({})).is_err());
        assert!(update("annotate", json!({"shapes":shape})).is_err());
    }

    #[test]
    fn annotate_reuses_strict_field_parsers_and_reports_indexed_paths() {
        assert_eq!(
            update(
                "annotate",
                json!({"shapes":[
                    {"box":{"bounds":{"x":-5.0,"y":0,"width":8.0,"height":1}}}
                ]})
            )
            .unwrap(),
            Update::SceneDelta {
                base_revision: 0,
                changes: vec![OverlayShape::Box {
                    bounds: Rect {
                        x: -5,
                        y: 0,
                        width: 8,
                        height: 1,
                    },
                }],
            }
        );

        let err = update(
            "annotate",
            json!({"shapes":[{"circle":{"center":[0.5, 0.5],"radius_px":12}}]}),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("shapes[0].circle.center.x"),
            "{err}"
        );

        let err = update(
            "annotate",
            json!({"shapes":[
                {"label":{"at":{"x":0.1,"y":0.2},"text":"ok"}},
                {"circle":{"center":{"x":0.5,"y":0.5},"radius_px":null}}
            ]}),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("shapes[1].circle.radius_px"),
            "{err}"
        );

        let err = update(
            "annotate",
            json!({"shapes":[
                {"circle":{"center":{"x":0.5,"y":0.5},"radius_px":4},"clear":{}}
            ]}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("shapes[0]"), "{err}");

        let err = update("annotate", json!({"shapes":["bad"]})).unwrap_err();
        assert!(err.to_string().contains("shapes[0]"), "{err}");

        let err = update("annotate", json!({"shapes":[{"PRIVATE":null}]})).unwrap_err();
        assert!(
            err.to_string().contains("shapes[0]") && !err.to_string().contains("PRIVATE"),
            "{err}"
        );
    }

    #[test]
    fn grounded_mode_accepts_plain_string_labels_and_defaulted_action_block_clicks() {
        for (name, args) in [
            ("click", json!({"target":"COUNT"})),
            ("move", json!({"target":"query: NEXT"})),
            ("scroll", json!({"target":"List","delta":-3})),
            ("drag", json!({"from":"File","to":"Bin"})),
            (
                "action_block",
                json!({"steps":[
                    {"click":{"target":"COUNT"}},
                    {"click":{"target":{"query":"NEXT"}}},
                    {"type_text":{"text":"ok"}}
                ]}),
            ),
        ] {
            let parsed = checked(super::super::MotorMode::Grounded, name, args, true)
                .unwrap_or_else(|e| panic!("{name} failed: {}", e.error));
            if name == "action_block"
                && let (Update::Block(block), _) = parsed
            {
                assert_eq!(block.steps().len(), 3);
                assert!(matches!(
                    &block.steps()[0],
                    crate::control::ActionBlockStep::Click {
                        target: Target::Query(q),
                        button: MouseButton::Left,
                        count: 1,
                    } if q == "COUNT"
                ));
            }
        }

        for bad in [
            json!({"target":""}),
            json!({"target":"0.3,0.4"}),
            json!({"target":"query: 0.3,0.4"}),
            json!({"target":"{\"point\":{\"x\":0,\"y\":1}}"}),
            json!({"target":{"query":"Save","point":{"x":0,"y":1}}}),
        ] {
            let err = checked(super::super::MotorMode::Grounded, "click", bad, true)
                .expect_err("coordinates must fail TARGET_MODE_MISMATCH");
            assert!(err.is_target_mismatch(), "{}", err.error);
        }

        assert!(
            checked(
                super::super::MotorMode::Grounded,
                "action_block",
                json!({"steps":[{"click":{"target":"0.2,0.5"}}]}),
                true,
            )
            .is_err()
        );
        assert!(
            checked(
                super::super::MotorMode::Grounded,
                "action_block",
                // Local patch: the block limit is 20 steps; 21 is too many.
                json!({"steps":(1..=ActionBlock::MAX_STEPS + 1).map(|i| json!({"type_text":{"text":i.to_string()}})).collect::<Vec<_>>()}),
                true,
            )
            .is_err()
        );
    }
}
