//! Local Pill, companion and panel input only. Wayland pointer events cannot
//! establish the physical origin required for trusted confirmation.
use super::{InputShape, Rect, UiInput, display::State, surface::Role};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    backend::ObjectId,
    protocol::{wl_pointer, wl_seat},
};

#[derive(Default)]
pub(super) struct Pointer {
    device: Option<wl_pointer::WlPointer>,
    focus: Option<ObjectId>,
    position: (f64, f64),
    held: bool,
    pub pending: Vec<(ObjectId, (f64, f64), Action)>,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Motion,
    Drag,
    Scroll(i32),
    Press,
    Release,
    Leave,
}

impl Pointer {
    fn push(&mut self, action: Action) {
        if let Some(id) = &self.focus {
            self.pending.push((id.clone(), self.position, action));
        }
    }
    fn leave(&mut self) {
        self.push(Action::Leave);
        self.focus = None;
        self.held = false;
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            let pointer = &mut state.pointer;
            if caps.contains(wl_seat::Capability::Pointer) {
                pointer
                    .device
                    .get_or_insert_with(|| seat.get_pointer(qh, ()));
            } else if let Some(device) = pointer.device.take() {
                pointer.leave();
                if device.version() >= 3 {
                    device.release();
                }
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        device: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_pointer::Event::*;
        let p = &mut state.pointer;
        if p.device.as_ref() != Some(device) {
            return;
        }
        match event {
            Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                p.focus = Some(surface.id());
                p.position = (surface_x, surface_y);
                p.push(Action::Motion);
            }
            Motion {
                surface_x,
                surface_y,
                ..
            } => {
                p.position = (surface_x, surface_y);
                p.push(if p.held { Action::Drag } else { Action::Motion });
            }
            Leave { surface, .. } if p.focus.as_ref() == Some(&surface.id()) => p.leave(),
            Axis {
                axis: WEnum::Value(wl_pointer::Axis::VerticalScroll),
                value,
                ..
            } if value != 0. => p.push(Action::Scroll(value.signum() as i32)),
            Button {
                button: 0x110, // Linux BTN_LEFT
                state: WEnum::Value(button),
                ..
            } => {
                p.held = button == wl_pointer::ButtonState::Pressed;
                p.push(if p.held {
                    Action::Press
                } else {
                    Action::Release
                });
            }
            _ => {}
        }
    }
}

pub(super) fn translate(
    role: Role,
    bounds: Rect,
    logical: Rect,
    input: InputShape,
    (x, y): (f64, f64),
    action: Action,
) -> Option<UiInput> {
    let x = (x * bounds.width as f64 / logical.width as f64).floor() as i32;
    let y = (y * bounds.height as f64 / logical.height as f64).floor() as i32;
    let inside = input.contains(x, y);
    if !inside && matches!(action, Action::Press | Action::Scroll(_)) {
        return None;
    }
    match role {
        Role::Canvas => None,
        Role::Pill => matches!(action, Action::Press).then_some(UiInput::PillClick(x, y)),
        Role::Panel => Some(match action {
            Action::Press => UiInput::PanelClick(x, y),
            Action::Scroll(rows) => UiInput::PanelScroll(rows),
            Action::Motion => UiInput::PanelHover(inside.then_some((x, y))),
            Action::Leave => UiInput::PanelHover(None),
            Action::Drag => UiInput::PanelDrag(x, y, false),
            Action::Release => UiInput::PanelDrag(x, y, true),
        }),
        Role::Companion => {
            let (x, y) = (bounds.x + x, bounds.y + y);
            Some(match action {
                Action::Motion | Action::Drag => UiInput::Motion(x, y),
                Action::Scroll(_) => return None,
                Action::Press => UiInput::Press(x, y),
                Action::Release => UiInput::Release(x, y),
                Action::Leave => UiInput::Leave,
            })
        }
    }
}
