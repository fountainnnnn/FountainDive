//! Local patch: numbered accessibility elements of the app in front.
//!
//! A backend that can read the accessibility tree builds an [`ElementTable`]
//! for the focused window (and any open menu, sheet, popover or dialog) within
//! a time budget. The table travels next to the screenshot it was built for,
//! so the model can act on "#12" instead of guessing coordinates. Before an
//! element action runs, the backend reads the element again and the control
//! layer refuses it when it is no longer the same one ([`stale_reason`]).
use std::{
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use image::RgbaImage;

use super::{NormPoint, Rect};

/// Backend-private identity of one element of a table it built.
pub type ElementHandle = u64;

/// What an element supports, read when the table is built.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ElementActions {
    pub press: bool,
    pub show_menu: bool,
    pub increment: bool,
    /// Its value can be written (text fields, sliders).
    pub settable_value: bool,
}

/// Where an element lives. Anything above the window is listed first, so the
/// model does not pick a same-named control hidden behind an open menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Menu,
    Popover,
    Sheet,
    Dialog,
    #[default]
    Window,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    /// 1-based number shown to the model.
    pub number: u32,
    pub handle: ElementHandle,
    /// Plain role, such as "button" or "text field".
    pub role: String,
    /// Title, description, placeholder or help text, trimmed.
    pub label: String,
    /// Current value where it helps (text, checkbox state). Never read for
    /// password fields.
    pub value: Option<String>,
    /// Virtual desktop pixels, like [`super::Observation::bounds`].
    pub frame: Rect,
    pub enabled: bool,
    pub focused: bool,
    /// A password field: its value is never read or written.
    pub secure: bool,
    pub actions: ElementActions,
    pub layer: Layer,
}

impl Default for Element {
    fn default() -> Self {
        Self {
            number: 0,
            handle: 0,
            role: String::new(),
            label: String::new(),
            value: None,
            frame: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            enabled: true,
            focused: false,
            secure: false,
            actions: ElementActions::default(),
            layer: Layer::Window,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ElementTable {
    pub app: String,
    pub window: String,
    pub elements: Vec<Element>,
    /// The walk stopped at the time budget or the element limit.
    pub partial: bool,
    pub built_in: Duration,
}

/// How far a walk may go before it returns what it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ElementLimits {
    pub budget: Duration,
    pub max_elements: usize,
    pub max_depth: usize,
}

impl Default for ElementLimits {
    fn default() -> Self {
        Self {
            budget: Duration::from_millis(150),
            max_elements: 150,
            max_depth: 40,
        }
    }
}

/// A native action on one element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ElementCall {
    Press,
    ShowMenu,
    Focus,
    SetValue(String),
}

/// What a native element action did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementCallOutcome {
    Done,
    /// The element does not support it; a pointer or keyboard fallback is safe.
    Unsupported,
    /// The app did not answer in time. The action may have happened, so it
    /// must not be repeated another way.
    Unconfirmed,
}

/// Lines of the table shown to the model at most.
pub const MAX_LINES: usize = 120;
/// Characters of the table shown to the model at most.
pub const MAX_CHARS: usize = 7000;
/// Fewer listed elements than this (canvas apps, games) is not worth the
/// tokens: the model is told to use coordinates instead.
pub const MIN_ELEMENTS: usize = 3;
const LABEL_CHARS: usize = 48;
const VALUE_CHARS: usize = 32;

/// Every element list starts with this, so an older one can be found and
/// replaced in a conversation.
pub const HEADER: &str = "Element list of the app in front";

impl Element {
    pub fn centre(&self) -> (i32, i32) {
        (
            self.frame.x + (self.frame.width / 2) as i32,
            self.frame.y + (self.frame.height / 2) as i32,
        )
    }

    /// `button "Send"`, for results, the send check and the review card.
    pub fn describe(&self) -> String {
        if self.label.is_empty() {
            self.role.clone()
        } else {
            format!("{} {:?}", self.role, clip(&self.label, LABEL_CHARS))
        }
    }

    /// The model's line: `#12 button "Send" (0.82,0.91)` plus state.
    fn line(&self, bounds: Rect) -> String {
        let mut line = format!("#{} {}", self.number, self.describe());
        if let Some(value) = self.value.as_deref().filter(|v| !v.is_empty()) {
            line.push_str(&format!(" value {:?}", clip(value, VALUE_CHARS)));
        }
        let (x, y) = self.centre();
        if let Ok(p) = NormPoint::from_pixel(bounds, x, y) {
            line.push_str(&format!(" ({:.2},{:.2})", p.x, p.y));
        }
        if !self.enabled {
            line.push_str(" disabled");
        }
        if self.focused {
            line.push_str(" focused");
        }
        match self.layer {
            Layer::Menu => line.push_str(" [open menu]"),
            Layer::Popover => line.push_str(" [popover]"),
            Layer::Sheet => line.push_str(" [sheet]"),
            Layer::Dialog => line.push_str(" [dialog]"),
            Layer::Window => {}
        }
        line
    }
}

impl ElementTable {
    pub fn get(&self, number: u32) -> Option<&Element> {
        self.elements.iter().find(|e| e.number == number)
    }

    /// Keep only the elements that fit in the text shown to the model, so a
    /// number the model never saw can never resolve.
    pub fn fit(&mut self, bounds: Rect) {
        let mut chars = 0;
        let mut keep = 0;
        for element in self.elements.iter().take(MAX_LINES) {
            chars += element.line(bounds).len() + 1;
            if chars > MAX_CHARS {
                break;
            }
            keep += 1;
        }
        if keep < self.elements.len() {
            self.elements.truncate(keep);
            self.partial = true;
        }
    }

    /// Whether the model is given numbers for this screen at all.
    pub fn usable(&self) -> bool {
        self.elements.len() >= MIN_ELEMENTS
    }

    /// The text that goes next to the screenshot. A table too small to be
    /// useful becomes one line telling the model to use coordinates.
    pub fn render(&self, bounds: Rect) -> String {
        let place = match (self.app.trim(), self.window.trim()) {
            ("", "") => String::new(),
            (app, "") => format!(" ({})", clip(app, 40)),
            ("", window) => format!(" (window {:?})", clip(window, 60)),
            (app, window) => format!(" ({}, window {:?})", clip(app, 40), clip(window, 60)),
        };
        if !self.usable() {
            return format!(
                "{HEADER}{place}: none (this screen exposes almost no controls); use coordinates."
            );
        }
        let mut text = format!(
            "{HEADER}{place}. Act on one with the element tool by its number; (x,y) is its centre as fractions of the screen:"
        );
        for element in self.elements.iter().take(MAX_LINES) {
            text.push('\n');
            text.push_str(&element.line(bounds));
        }
        if self.partial {
            text.push_str("\n(more controls exist but are not listed; use coordinates for those)");
        }
        text
    }
}

fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut cut: String = flat.chars().take(max - 1).collect();
        cut.push('…');
        cut
    }
}

/// Why a recorded element can no longer be acted on, or None when the live
/// element is still the same one: same role and label, roughly the same place
/// and size. `live` is None when the element is gone or its app or window is
/// no longer in front.
pub fn stale_reason(recorded: &Element, live: Option<&Element>) -> Option<String> {
    let name = format!("#{} ({})", recorded.number, recorded.describe());
    let Some(live) = live else {
        return Some(format!(
            "Not done: element {name} is gone or no longer in front. Look at the new screenshot and element list, then choose again."
        ));
    };
    if live.role != recorded.role || live.label != recorded.label {
        return Some(format!(
            "Not done: element {name} is now {}. Look at the new screenshot and element list, then choose again.",
            live.describe()
        ));
    }
    let (ax, ay) = recorded.centre();
    let (bx, by) = live.centre();
    let near = |a: i32, b: i32, size: u32| a.abs_diff(b) <= (size / 2).max(16);
    let similar = |a: u32, b: u32| a.abs_diff(b) <= (a / 2).max(16);
    if live.frame.width == 0
        || live.frame.height == 0
        || !near(ax, bx, recorded.frame.width)
        || !near(ay, by, recorded.frame.height)
        || !similar(recorded.frame.width, live.frame.width)
        || !similar(recorded.frame.height, live.frame.height)
    {
        return Some(format!(
            "Not done: element {name} moved since the list was made. Look at the new screenshot and element list, then choose again."
        ));
    }
    if !live.enabled {
        return Some(format!("Not done: element {name} is disabled."));
    }
    None
}

// Which screenshot a table belongs to. Tables ride along with the frame they
// were built for (the same allocation), without widening `Observation`.
static FRAMES: Mutex<Vec<(Weak<RgbaImage>, Arc<ElementTable>)>> = Mutex::new(Vec::new());
const FRAMES_KEPT: usize = 32;

/// Record the table built for this frame.
pub fn label(frame: &Arc<RgbaImage>, table: Arc<ElementTable>) {
    let mut frames = FRAMES.lock().unwrap();
    frames.retain(|(weak, _)| weak.strong_count() > 0 && !weak.ptr_eq(&Arc::downgrade(frame)));
    if frames.len() >= FRAMES_KEPT {
        frames.remove(0);
    }
    frames.push((Arc::downgrade(frame), table));
}

/// The table built for this frame, if any.
pub fn for_frame(frame: &Arc<RgbaImage>) -> Option<Arc<ElementTable>> {
    let weak = Arc::downgrade(frame);
    FRAMES
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|(w, _)| w.ptr_eq(&weak))
        .map(|(_, table)| table.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds() -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: 1001,
            height: 501,
        }
    }

    pub(crate) fn button(number: u32, label: &str, x: i32) -> Element {
        Element {
            number,
            handle: number.into(),
            role: "button".into(),
            label: label.into(),
            frame: Rect {
                x,
                y: 100,
                width: 80,
                height: 20,
            },
            enabled: true,
            actions: ElementActions {
                press: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn table(count: u32) -> ElementTable {
        ElementTable {
            app: "Mail".into(),
            window: "Inbox".into(),
            elements: (1..=count).map(|n| button(n, &format!("Button {n}"), 10)).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn lines_name_role_label_value_place_and_state() {
        let mut field = button(2, "To", 460);
        field.role = "text field".into();
        field.value = Some("ann@example.org".into());
        field.focused = true;
        field.layer = Layer::Sheet;
        let mut t = table(1);
        t.elements[0].label = "Send".into();
        t.elements[0].frame.x = 760;
        t.elements.push(field);
        t.elements.push(button(3, "", 0));
        t.elements[2].enabled = false;
        let text = t.render(bounds());
        let lines: Vec<_> = text.lines().collect();
        assert!(
            lines[0].starts_with("Element list of the app in front (Mail, window \"Inbox\")."),
            "{text}"
        );
        assert_eq!(lines[1], "#1 button \"Send\" (0.80,0.22)");
        assert_eq!(
            lines[2],
            "#2 text field \"To\" value \"ann@example.org\" (0.50,0.22) focused [sheet]"
        );
        assert_eq!(lines[3], "#3 button (0.04,0.22) disabled");
    }

    #[test]
    fn long_text_is_clipped_and_the_table_capped() {
        let mut t = table(400);
        t.elements[0].label = "x".repeat(200);
        t.fit(bounds());
        let text = t.render(bounds());
        assert!(t.elements.len() <= MAX_LINES, "{}", t.elements.len());
        assert!(t.partial);
        assert!(text.chars().count() <= MAX_CHARS + 400, "{}", text.len());
        assert!(text.lines().nth(1).unwrap().contains('…'));
        assert!(text.ends_with("use coordinates for those)"));
        // Every number that is shown resolves, and none beyond it.
        let last = t.elements.len() as u32;
        assert!(text.contains(&format!("\n#{last} ")));
        assert!(t.get(last + 1).is_none());
    }

    #[test]
    fn an_almost_empty_screen_gets_one_line_instead_of_a_table() {
        let t = table(2);
        assert!(!t.usable());
        assert_eq!(
            t.render(bounds()),
            "Element list of the app in front (Mail, window \"Inbox\"): none (this screen exposes almost no controls); use coordinates."
        );
    }

    #[test]
    fn staleness_needs_the_same_role_label_and_roughly_the_same_frame() {
        let recorded = button(4, "Send", 500);
        assert_eq!(stale_reason(&recorded, Some(&recorded)), None);
        let mut nudged = recorded.clone();
        nudged.frame.x += 6;
        assert_eq!(stale_reason(&recorded, Some(&nudged)), None);
        let mut moved = recorded.clone();
        moved.frame.y += 120;
        assert!(stale_reason(&recorded, Some(&moved)).unwrap().contains("moved"));
        let mut renamed = recorded.clone();
        renamed.label = "Delete".into();
        assert!(
            stale_reason(&recorded, Some(&renamed))
                .unwrap()
                .contains("is now button \"Delete\"")
        );
        assert!(stale_reason(&recorded, None).unwrap().contains("is gone"));
        let mut off = recorded.clone();
        off.enabled = false;
        assert!(stale_reason(&recorded, Some(&off)).unwrap().contains("disabled"));
    }

    #[test]
    fn tables_follow_their_own_frame_only() {
        let a = Arc::new(RgbaImage::new(2, 2));
        let b = Arc::new(RgbaImage::new(2, 2));
        label(&a, Arc::new(table(3)));
        assert_eq!(for_frame(&a).unwrap().elements.len(), 3);
        assert!(for_frame(&b).is_none());
        let clone = a.clone();
        assert!(for_frame(&clone).is_some());
    }
}
