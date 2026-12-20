use super::*;

pub(super) fn changes(update: &Update) -> Option<Vec<OverlayShape>> {
    Some(match update {
        Update::SceneDelta { changes, .. } => changes.clone(),
        Update::Ready(Action::Clear) => vec![],
        Update::Ready(Action::Circle { center, radius_px }) => vec![OverlayShape::Circle {
            center: *center,
            radius_px: *radius_px,
        }],
        Update::Ready(Action::Box { bounds }) => vec![OverlayShape::Box { bounds: *bounds }],
        Update::Ready(Action::Arrow { from, to }) => vec![OverlayShape::Arrow {
            from: *from,
            to: *to,
        }],
        Update::Ready(Action::Label { at, text }) => vec![OverlayShape::Label {
            at: *at,
            text: text.clone(),
        }],
        _ => return None,
    })
}

pub(super) fn point(p: NormPoint) -> bool {
    (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)
}
