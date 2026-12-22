//! Argument checks only. Admission and desktop state belong to the owner.

use super::{Action, ActionBlock, ControlError, Update};
use crate::{
    desktop::{NormPoint, Rect},
    models::Target,
    overlay::OverlayShape,
};

pub struct ControlValidation;

/// Local patch: the native step that draws freehand strokes. Its target is
/// the stroke list as JSON, `[[[x,y],...],...]` in screen fractions.
pub const DRAW_STROKES: &str = "draw_strokes";
/// Local patch: bounds on one draw_strokes step. Each point is one glide of
/// at most about 0.22 s, so the point budget keeps a step well inside the
/// step deadline.
pub const MAX_STROKES: usize = 40;
pub const MAX_STROKE_POINTS: usize = 200;
pub const MAX_TOTAL_POINTS: usize = 400;
/// Local patch: a stroke shorter than this (in screen fractions, along its
/// path) is a press and release in one place: a click, not a drawing.
pub const MIN_STROKE_TRAVEL: f64 = 0.01;

/// Local patch: parse and check a draw_strokes target. Every stroke needs two
/// or more distinct points and real travel; a stroke that does not move is a
/// click and is refused with a message saying so.
pub fn strokes(target: &str) -> Result<Vec<Vec<NormPoint>>, ControlError> {
    let raw: Vec<Vec<[f64; 2]>> = serde_json::from_str(target).map_err(|_| {
        ControlError::InvalidRequest("strokes must be a list of strokes of [x,y] points".into())
    })?;
    require(
        (1..=MAX_STROKES).contains(&raw.len()),
        "strokes must hold 1 to 40 strokes",
    )?;
    require(
        raw.iter().map(Vec::len).sum::<usize>() <= MAX_TOTAL_POINTS,
        "strokes may hold at most 400 points in one step; split the drawing into several calls",
    )?;
    let mut out = Vec::with_capacity(raw.len());
    for (i, stroke) in raw.into_iter().enumerate() {
        require(
            (2..=MAX_STROKE_POINTS).contains(&stroke.len()),
            "each stroke must hold 2 to 200 points",
        )?;
        let mut points: Vec<NormPoint> = Vec::with_capacity(stroke.len());
        for [x, y] in stroke {
            if !(x.is_finite() && y.is_finite() && (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)) {
                return Err(ControlError::InvalidRequest(format!(
                    "strokes[{i}] has a point outside [0,1]"
                )));
            }
            if points.last().is_none_or(|p| p.x != x || p.y != y) {
                points.push(NormPoint { x, y });
            }
        }
        let travel: f64 = points
            .windows(2)
            .map(|w| (w[1].x - w[0].x).hypot(w[1].y - w[0].y))
            .sum();
        if points.len() < 2 || travel < MIN_STROKE_TRAVEL {
            return Err(ControlError::InvalidRequest(format!(
                "strokes[{i}] does not move: a press and release in one place is a click. Use the click tool for that, not draw_strokes"
            )));
        }
        out.push(points);
    }
    Ok(out)
}

impl ControlValidation {
    pub fn model_timeout_secs(value: Option<u64>) -> Result<(), ControlError> {
        if let Some(seconds) = value {
            Self::model_timeout(std::time::Duration::from_secs(seconds))?;
        }
        Ok(())
    }

    pub(super) fn model_timeout(timeout: std::time::Duration) -> Result<(), ControlError> {
        require(!timeout.is_zero(), "model_timeout_secs must be positive")
    }

    pub(super) fn normalize(update: &mut Update) {
        match update {
            Update::Ready(Action::Key { chord }) => {
                for key in chord {
                    if key == "\x08" {
                        *key = "Backspace".into();
                    }
                }
            }
            Update::Ready(Action::Text(text)) if text == "\x08" => {
                *update = Update::Ready(Action::Key {
                    chord: vec!["Backspace".into()],
                });
            }
            _ => {}
        }
    }

    pub fn update(update: &Update) -> Result<(), ControlError> {
        match update {
            Update::Begin(_) => Ok(()),
            Update::Delta(text) | Update::Cancelled(text) => nonblank(text),
            Update::Ready(action) => Self::action(action),
            Update::Block(block) => Self::action_block(block),
            Update::SemanticAction {
                intent,
                target,
                expected_effect,
            } => {
                require(
                    !intent.trim().is_empty(),
                    "intent must be a nonblank string",
                )?;
                if !intent.eq_ignore_ascii_case("clipboard_paste") {
                    require(
                        !target.trim().is_empty(),
                        "target must be a nonblank string",
                    )?;
                }
                require(
                    !expected_effect.trim().is_empty(),
                    "expected_effect must describe the expected change",
                )?;
                // Local patch: freehand strokes are checked wherever they
                // come from (model, MCP, gateway), not only by the tool.
                if intent.eq_ignore_ascii_case(DRAW_STROKES) {
                    strokes(target)?;
                }
                Ok(())
            }
            Update::SceneDelta { changes, .. } => {
                require(changes.len() <= 16, "Expected at most 16 shapes")?;
                changes.iter().enumerate().try_for_each(|(i, shape)| {
                    Self::shape(shape).map_err(|error| match error {
                        ControlError::InvalidRequest(reason) => {
                            ControlError::InvalidRequest(format!("shapes[{i}].{reason}"))
                        }
                        other => other,
                    })
                })
            }
        }
    }

    pub(super) fn shape(shape: &OverlayShape) -> Result<(), ControlError> {
        match shape {
            OverlayShape::Circle { center, radius_px } => circle(*center, *radius_px),
            OverlayShape::Box { bounds } => rectangle(*bounds),
            OverlayShape::Arrow { from, to } => arrow(*from, *to),
            OverlayShape::Label { at, text } => label(*at, text),
        }
    }

    pub fn action(action: &Action) -> Result<(), ControlError> {
        match action {
            Action::Move { target }
            | Action::Inspect {
                target: Some(target),
            } => check_target("target", target),
            Action::Click { target, count, .. } => {
                check_target("target", target)?;
                require(*count > 0, "Click count must be in [1,255]")
            }
            Action::Drag { from, to } => {
                check_target("from", from)?;
                check_target("to", to)
            }
            Action::Scroll { target, delta } => {
                check_target("target", target)?;
                require(
                    *delta != 0 && (-20..=20).contains(delta),
                    "scroll.delta must be a nonzero integer in [-20,20]",
                )
            }
            Action::Key { chord } => {
                require(!chord.is_empty(), "Empty key chord")?;
                require(
                    chord.iter().all(|key| !key.trim().is_empty()),
                    "chord must contain nonblank key names",
                )
            }
            Action::Text(text) => require(!text.is_empty(), "Text must not be empty"),
            Action::Circle { center, radius_px } => circle(*center, *radius_px),
            Action::Box { bounds } => rectangle(*bounds),
            Action::Arrow { from, to } => arrow(*from, *to),
            Action::Label { at, text } => label(*at, text),
            Action::Wait(delay) => require(
                tokio::time::Instant::now().checked_add(*delay).is_some(),
                "Invalid wait",
            ),
            Action::Inspect { target: None } | Action::Stop | Action::Clear => Ok(()),
            // Local patch: numbered elements.
            Action::Element {
                number,
                action,
                text,
                ..
            } => {
                require(*number > 0, "element must be a listed number, 1 or more")?;
                match (action, text) {
                    (super::ElementVerb::SetValue, Some(text)) => {
                        require(!text.is_empty(), "set_value needs text")
                    }
                    (super::ElementVerb::SetValue, None) => {
                        Err(ControlError::InvalidRequest("set_value needs text".into()))
                    }
                    (_, Some(_)) => Err(ControlError::InvalidRequest(
                        "text applies only to set_value".into(),
                    )),
                    (_, None) => Ok(()),
                }
            }
        }
    }

    pub fn action_block(block: &ActionBlock) -> Result<(), ControlError> {
        require(
            (1..=ActionBlock::MAX_STEPS).contains(&block.steps().len()),
            // Local patch: the limit is ActionBlock::MAX_STEPS.
            &format!("Expected 1 to {} steps", ActionBlock::MAX_STEPS),
        )?;
        block
            .steps()
            .iter()
            .try_for_each(|step| Self::action(&step.clone().into()))
    }
}

fn require(valid: bool, message: &str) -> Result<(), ControlError> {
    if valid {
        Ok(())
    } else {
        Err(ControlError::InvalidRequest(message.into()))
    }
}

fn nonblank(text: &str) -> Result<(), ControlError> {
    require(!text.trim().is_empty(), "Expected nonblank text")
}

fn check_target(field: &str, target: &Target) -> Result<(), ControlError> {
    match target {
        Target::Point(p) => point(&format!("{field}.point"), *p),
        Target::Query(query) => require(
            !query.trim().is_empty(),
            &format!("{field}.query must be a nonblank string"),
        ),
    }
}

fn point(field: &str, p: NormPoint) -> Result<(), ControlError> {
    if super::canvas::point(p) {
        return Ok(());
    }
    let axis = if (0.0..=1.0).contains(&p.x) { "y" } else { "x" };
    Err(ControlError::InvalidRequest(format!(
        "{field}.{axis} must be in [0,1]. Express x and y as fractions of screen width and height."
    )))
}

fn circle(center: NormPoint, radius: f64) -> Result<(), ControlError> {
    point("circle.center", center)?;
    require(
        radius.is_finite() && radius > 0.0,
        "circle.radius_px must be positive",
    )
}

fn rectangle(bounds: Rect) -> Result<(), ControlError> {
    require(
        bounds.width > 0 && bounds.height > 0,
        "box.bounds.width and height must be positive",
    )
}

fn arrow(from: NormPoint, to: NormPoint) -> Result<(), ControlError> {
    point("arrow.from", from)?;
    point("arrow.to", to)
}

fn label(at: NormPoint, text: &str) -> Result<(), ControlError> {
    point("label.at", at)?;
    nonblank(text)
}
