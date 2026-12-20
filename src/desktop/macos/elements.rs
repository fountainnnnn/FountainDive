//! Local patch: the accessibility element table of the app in front, and
//! native actions on its elements (AXPress, AXShowMenu, AXFocused, AXValue).
//!
//! Every read is an IPC round trip to the app, so the walk asks for several
//! attributes at once, skips subtrees that are scrolled out of view, stops at
//! controls (a button's own children are not listed) and returns what it has
//! when the time budget runs out. Each element carries a messaging timeout,
//! so a hung app costs at most one timeout past the budget.
use std::{
    collections::VecDeque,
    ffi::{CStr, c_char, c_void},
    sync::Mutex,
    time::Instant,
};

use core_graphics::display::{CGPoint, CGRect, CGSize};

use super::Screen;
use crate::desktop::{
    DesktopError, Rect,
    elements::{
        Element, ElementActions, ElementCall, ElementCallOutcome, ElementHandle, ElementLimits,
        ElementTable, Layer,
    },
};

type CFRef = *const c_void;

#[repr(C)]
struct CFArrayCallBacks {
    version: isize,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CFRange {
    location: isize,
    length: isize,
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> CFRef;
    fn AXUIElementCreateApplication(pid: i32) -> CFRef;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementGetPid(element: CFRef, pid: *mut i32) -> i32;
    fn AXUIElementCopyAttributeValue(element: CFRef, key: CFRef, value: *mut CFRef) -> i32;
    fn AXUIElementCopyMultipleAttributeValues(
        element: CFRef,
        keys: CFRef,
        options: u32,
        values: *mut CFRef,
    ) -> i32;
    fn AXUIElementCopyActionNames(element: CFRef, names: *mut CFRef) -> i32;
    fn AXUIElementPerformAction(element: CFRef, action: CFRef) -> i32;
    fn AXUIElementIsAttributeSettable(element: CFRef, key: CFRef, settable: *mut u8) -> i32;
    fn AXUIElementSetAttributeValue(element: CFRef, key: CFRef, value: CFRef) -> i32;
    fn AXUIElementSetMessagingTimeout(element: CFRef, timeout: f32) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetType(value: CFRef) -> u32;
    fn AXValueGetValue(value: CFRef, kind: u32, out: *mut c_void) -> u8;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: CFArrayCallBacks;
    static kCFBooleanTrue: CFRef;
    fn CFRetain(value: CFRef) -> CFRef;
    fn CFRelease(value: CFRef);
    fn CFEqual(a: CFRef, b: CFRef) -> u8;
    fn CFGetTypeID(value: CFRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithCString(allocator: CFRef, bytes: *const c_char, encoding: u32) -> CFRef;
    fn CFStringCreateWithBytes(
        allocator: CFRef,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external: u8,
    ) -> CFRef;
    fn CFStringGetLength(value: CFRef) -> isize;
    fn CFStringGetBytes(
        value: CFRef,
        range: CFRange,
        encoding: u32,
        loss: u8,
        external: u8,
        buffer: *mut u8,
        max: isize,
        used: *mut isize,
    ) -> isize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(array: CFRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFRef, index: isize) -> CFRef;
    fn CFArrayCreate(
        allocator: CFRef,
        values: *const CFRef,
        count: isize,
        callbacks: *const CFArrayCallBacks,
    ) -> CFRef;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(value: CFRef) -> u8;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(value: CFRef, kind: isize, out: *mut c_void) -> u8;
}

const UTF8: u32 = 0x0800_0100;
const AX_POINT: u32 = 1;
const AX_SIZE: u32 = 2;
const NUMBER_DOUBLE: isize = 13;
const INVALID_ELEMENT: i32 = -25202;
const CANNOT_COMPLETE: i32 = -25204;
/// Per read while walking: a hung app costs one of these, not the budget.
const READ_TIMEOUT_SECS: f32 = 0.1;
/// Per action: a button that opens a modal sheet can take a moment to answer.
const ACTION_TIMEOUT_SECS: f32 = 1.0;

/// An owned (retained) CoreFoundation or accessibility object.
struct Owned(CFRef);

// SAFETY: CoreFoundation objects are reference counted with atomic counts, and
// the accessibility API may be called from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Owned {
    /// Take ownership of a +1 reference; None for null.
    fn new(value: CFRef) -> Option<Self> {
        (!value.is_null()).then(|| Self(value))
    }

    /// Retain a borrowed reference.
    fn retain(value: CFRef) -> Option<Self> {
        (!value.is_null()).then(|| Self(unsafe { CFRetain(value) }))
    }

    fn string(text: &CStr) -> Self {
        Self(unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) })
    }
}

impl Clone for Owned {
    fn clone(&self) -> Self {
        Self(unsafe { CFRetain(self.0) })
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}

fn is(value: CFRef, type_id: usize) -> bool {
    !value.is_null() && unsafe { CFGetTypeID(value) } == type_id
}

/// The first 200 characters of a CFString.
fn text(value: CFRef) -> Option<String> {
    if !is(value, unsafe { CFStringGetTypeID() }) {
        return None;
    }
    let length = unsafe { CFStringGetLength(value) }.min(200);
    let mut buffer = vec![0u8; length as usize * 4];
    let mut used = 0;
    unsafe {
        CFStringGetBytes(
            value,
            CFRange {
                location: 0,
                length,
            },
            UTF8,
            b'?',
            0,
            buffer.as_mut_ptr(),
            buffer.len() as isize,
            &mut used,
        );
    }
    buffer.truncate(used.max(0) as usize);
    let text = String::from_utf8_lossy(&buffer).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn number(value: CFRef) -> Option<f64> {
    if is(value, unsafe { CFBooleanGetTypeID() }) {
        return Some(f64::from(unsafe { CFBooleanGetValue(value) }));
    }
    if !is(value, unsafe { CFNumberGetTypeID() }) {
        return None;
    }
    let mut out = 0f64;
    (unsafe { CFNumberGetValue(value, NUMBER_DOUBLE, (&raw mut out).cast()) } != 0).then_some(out)
}

fn flag(value: CFRef) -> Option<bool> {
    number(value).map(|n| n != 0.)
}

fn ax_struct<T: Default>(value: CFRef, kind: u32) -> Option<T> {
    if !is(value, unsafe { AXValueGetTypeID() }) || unsafe { AXValueGetType(value) } != kind {
        return None;
    }
    let mut out = T::default();
    (unsafe { AXValueGetValue(value, kind, (&raw mut out).cast()) } != 0).then_some(out)
}

fn point(value: CFRef) -> Option<CGPoint> {
    ax_struct::<CGPoint>(value, AX_POINT)
}

fn size(value: CFRef) -> Option<CGSize> {
    ax_struct::<CGSize>(value, AX_SIZE)
}

/// Attribute names, created once per walk or action.
struct Names {
    role: Owned,
    subrole: Owned,
    children: Owned,
    title: Owned,
    description: Owned,
    value: Owned,
    selected: Owned,
    focused_window: Owned,
    main_window: Owned,
    menu_bar: Owned,
    /// role, subrole, position, size, children
    shape: Owned,
    /// title, description, enabled, focused, placeholder, help
    detail: Owned,
}

fn array(values: &[&Owned]) -> Owned {
    let raw: Vec<CFRef> = values.iter().map(|v| v.0).collect();
    Owned(unsafe {
        CFArrayCreate(
            std::ptr::null(),
            raw.as_ptr(),
            raw.len() as isize,
            &raw const kCFTypeArrayCallBacks,
        )
    })
}

impl Names {
    fn new() -> Self {
        let role = Owned::string(c"AXRole");
        let subrole = Owned::string(c"AXSubrole");
        let children = Owned::string(c"AXChildren");
        let title = Owned::string(c"AXTitle");
        let description = Owned::string(c"AXDescription");
        let position = Owned::string(c"AXPosition");
        let size = Owned::string(c"AXSize");
        let enabled = Owned::string(c"AXEnabled");
        let focused = Owned::string(c"AXFocused");
        let placeholder = Owned::string(c"AXPlaceholderValue");
        let help = Owned::string(c"AXHelp");
        let shape = array(&[&role, &subrole, &position, &size, &children]);
        let detail = array(&[&title, &description, &enabled, &focused, &placeholder, &help]);
        Self {
            value: Owned::string(c"AXValue"),
            selected: Owned::string(c"AXSelected"),
            focused_window: Owned::string(c"AXFocusedWindow"),
            main_window: Owned::string(c"AXMainWindow"),
            menu_bar: Owned::string(c"AXMenuBar"),
            role,
            subrole,
            children,
            title,
            description,
            shape,
            detail,
        }
    }
}

fn attribute(element: CFRef, name: &Owned) -> Option<Owned> {
    let mut value = std::ptr::null();
    let status = unsafe { AXUIElementCopyAttributeValue(element, name.0, &mut value) };
    (status == 0).then(|| Owned::new(value)).flatten()
}

/// Several attributes in one round trip. Missing ones come back as AX error
/// values, which every reader here rejects.
fn attributes(element: CFRef, names: &Owned) -> Result<Owned, i32> {
    let mut values = std::ptr::null();
    let status =
        unsafe { AXUIElementCopyMultipleAttributeValues(element, names.0, 0, &mut values) };
    match Owned::new(values) {
        Some(values) if status == 0 => Ok(values),
        _ => Err(if status == 0 { INVALID_ELEMENT } else { status }),
    }
}

fn item(values: &Owned, index: isize) -> CFRef {
    if !is(values.0, unsafe { CFArrayGetTypeID() })
        || unsafe { CFArrayGetCount(values.0) } <= index
    {
        return std::ptr::null();
    }
    unsafe { CFArrayGetValueAtIndex(values.0, index) }
}

fn elements_of(array: CFRef) -> Vec<Owned> {
    if !is(array, unsafe { CFArrayGetTypeID() }) {
        return Vec::new();
    }
    let ax = unsafe { AXUIElementGetTypeID() };
    (0..unsafe { CFArrayGetCount(array) })
        .map(|i| unsafe { CFArrayGetValueAtIndex(array, i) })
        .filter(|v| is(*v, ax))
        .filter_map(Owned::retain)
        .collect()
}

fn with_timeout(element: &Owned, seconds: f32) -> &Owned {
    unsafe { AXUIElementSetMessagingTimeout(element.0, seconds) };
    element
}

/// The plain name of an actionable role, or None for containers and text.
fn role_name(role: &str, subrole: Option<&str>) -> Option<&'static str> {
    Some(match (role, subrole.unwrap_or_default()) {
        ("AXButton", "AXCloseButton") => "close button",
        ("AXButton", "AXMinimizeButton") => "minimize button",
        ("AXButton", "AXZoomButton" | "AXFullScreenButton") => "zoom button",
        ("AXButton", _) => "button",
        ("AXCheckBox", "AXSwitch") => "switch",
        ("AXCheckBox", _) => "checkbox",
        ("AXRadioButton", "AXTabButton") => "tab",
        ("AXRadioButton", _) => "radio button",
        ("AXPopUpButton", _) => "pop-up button",
        ("AXMenuButton", _) => "menu button",
        ("AXComboBox", _) => "combo box",
        ("AXTextField", "AXSearchField") => "search field",
        ("AXTextField", "AXSecureTextField") => "password field",
        ("AXTextField", _) => "text field",
        ("AXTextArea", _) => "text area",
        ("AXSlider", _) => "slider",
        ("AXIncrementor", _) => "stepper",
        ("AXLink", _) => "link",
        ("AXMenuItem", _) => "menu item",
        ("AXRow", _) => "row",
        ("AXDisclosureTriangle", _) => "disclosure triangle",
        ("AXColorWell", _) => "color well",
        ("AXDateField", _) => "date field",
        _ => return None,
    })
}

/// Controls whose own children are parts of them, never listed separately.
fn leaf(role: &str) -> bool {
    !matches!(role, "AXRow")
}

/// Subtrees that only repeat what is listed elsewhere or hold no controls.
fn skipped(role: &str) -> bool {
    matches!(
        role,
        "AXColumn" | "AXScrollBar" | "AXRuler" | "AXGrowArea" | "AXMenuBar" | "AXValueIndicator"
    )
}

fn intersects(a: &CGRect, b: &CGRect) -> bool {
    a.origin.x < b.origin.x + b.size.width
        && b.origin.x < a.origin.x + a.size.width
        && a.origin.y < b.origin.y + b.size.height
        && b.origin.y < a.origin.y + a.size.height
}

fn intersection(a: &CGRect, b: &CGRect) -> CGRect {
    let x = a.origin.x.max(b.origin.x);
    let y = a.origin.y.max(b.origin.y);
    let right = (a.origin.x + a.size.width).min(b.origin.x + b.size.width);
    let bottom = (a.origin.y + a.size.height).min(b.origin.y + b.size.height);
    CGRect::new(
        &CGPoint::new(x, y),
        &CGSize::new((right - x).max(0.), (bottom - y).max(0.)),
    )
}

fn pixels(screens: &[Screen], frame: &CGRect) -> Option<Rect> {
    let centre = CGPoint::new(
        frame.origin.x + frame.size.width / 2.,
        frame.origin.y + frame.size.height / 2.,
    );
    let screen = screens.iter().find(|s| s.points.contains(&centre))?;
    let (x, y) = screen.to_pixels(frame.origin);
    Some(Rect {
        x,
        y,
        width: (frame.size.width * screen.scale).round().max(1.) as u32,
        height: (frame.size.height * screen.scale).round().max(1.) as u32,
    })
}

/// One node's shape: what every visited element costs (one round trip).
struct Shape {
    role: String,
    subrole: Option<String>,
    frame: Option<CGRect>,
    children: Vec<Owned>,
}

fn shape(element: &Owned, names: &Names) -> Result<Shape, i32> {
    let values = attributes(with_timeout(element, READ_TIMEOUT_SECS).0, &names.shape)?;
    let frame = match (point(item(&values, 2)), size(item(&values, 3))) {
        (Some(origin), Some(size)) => Some(CGRect::new(&origin, &size)),
        _ => None,
    };
    Ok(Shape {
        role: text(item(&values, 0)).unwrap_or_default(),
        subrole: text(item(&values, 1)),
        frame,
        children: elements_of(item(&values, 4)),
    })
}

/// The first text inside a control whose own label is empty (a link or row
/// that shows its text in a child). Bounded to a few reads.
fn inner_text(
    element: &Owned,
    names: &Names,
    budget: &mut usize,
    deadline: Instant,
) -> Option<String> {
    let mut queue: VecDeque<Owned> = elements_of(attribute(element.0, &names.children)?.0).into();
    while let Some(child) = queue.pop_front() {
        if *budget == 0 || Instant::now() >= deadline {
            return None;
        }
        *budget -= 1;
        with_timeout(&child, READ_TIMEOUT_SECS);
        let role = attribute(child.0, &names.role).and_then(|r| text(r.0)).unwrap_or_default();
        let found = match role.as_str() {
            "AXStaticText" | "AXTextField" | "AXCell" => {
                attribute(child.0, &names.value).and_then(|v| text(v.0))
            }
            "AXImage" => attribute(child.0, &names.description).and_then(|v| text(v.0)),
            _ => None,
        }
        .or_else(|| attribute(child.0, &names.title).and_then(|v| text(v.0)));
        if found.is_some() {
            return found;
        }
        if let Some(children) = attribute(child.0, &names.children) {
            queue.extend(elements_of(children.0));
        }
    }
    None
}

/// Read one actionable element: label, value, state and actions.
fn read(
    element: &Owned,
    shape: &Shape,
    kind: &'static str,
    names: &Names,
    screens: &[Screen],
    deadline: Instant,
) -> Option<Element> {
    let frame = pixels(screens, shape.frame.as_ref()?)?;
    let values = attributes(element.0, &names.detail).ok()?;
    let secure = shape.subrole.as_deref() == Some("AXSecureTextField");
    let mut label = [0, 1, 4, 5]
        .into_iter()
        .find_map(|i| text(item(&values, i)))
        .unwrap_or_default();
    let textual = matches!(
        shape.role.as_str(),
        "AXTextField" | "AXComboBox" | "AXTextArea" | "AXDateField"
    );
    // Never read a password; never pull a whole document across for a label;
    // ask only where the value is shown.
    let shows_value = matches!(
        shape.role.as_str(),
        "AXCheckBox"
            | "AXRadioButton"
            | "AXSlider"
            | "AXIncrementor"
            | "AXTextField"
            | "AXComboBox"
            | "AXPopUpButton"
            | "AXDateField"
            | "AXMenuButton"
    );
    let raw_value = (!secure && shows_value)
        .then(|| attribute(element.0, &names.value))
        .flatten();
    let value = raw_value.as_ref().and_then(|v| match shape.role.as_str() {
        "AXCheckBox" | "AXRadioButton" => flag(v.0).map(|on| if on { "on" } else { "off" }.into()),
        "AXSlider" | "AXIncrementor" => number(v.0).map(|n| format!("{n}")),
        "AXTextField" | "AXComboBox" | "AXPopUpButton" | "AXDateField" | "AXMenuButton" => {
            text(v.0)
        }
        _ => None,
    });
    if label.is_empty() && matches!(shape.role.as_str(), "AXPopUpButton") {
        // A pop-up button shows its selection; that is its name on screen.
        label = value.clone().unwrap_or_default();
    }
    if label.is_empty() && !textual {
        let mut budget = 8;
        label = inner_text(element, names, &mut budget, deadline).unwrap_or_default();
    }
    let mut actions = ElementActions::default();
    let mut list = std::ptr::null();
    if unsafe { AXUIElementCopyActionNames(element.0, &mut list) } == 0
        && let Some(list) = Owned::new(list)
    {
        for i in 0..unsafe { CFArrayGetCount(list.0) } {
            match text(unsafe { CFArrayGetValueAtIndex(list.0, i) }).as_deref() {
                Some("AXPress" | "AXConfirm" | "AXPick") => actions.press = true,
                Some("AXShowMenu") => actions.show_menu = true,
                Some("AXIncrement" | "AXDecrement") => actions.increment = true,
                _ => {}
            }
        }
    }
    if (textual || shape.role == "AXSlider") && !secure {
        let mut settable = 0;
        actions.settable_value = unsafe {
            AXUIElementIsAttributeSettable(element.0, names.value.0, &mut settable)
        } == 0
            && settable != 0;
    }
    Some(Element {
        number: 0,
        handle: 0,
        role: kind.into(),
        label,
        value: value.filter(|_| !secure),
        frame,
        enabled: flag(item(&values, 2)).unwrap_or(true),
        focused: flag(item(&values, 3)).unwrap_or(false),
        secure,
        actions,
        layer: Layer::Window,
    })
}

struct Walk<'a> {
    names: Names,
    screens: &'a [Screen],
    deadline: Instant,
    limits: ElementLimits,
    found: Vec<(Element, Owned)>,
    partial: bool,
}

impl Walk<'_> {
    fn full(&mut self) -> bool {
        if self.found.len() >= self.limits.max_elements || Instant::now() >= self.deadline {
            self.partial = true;
        }
        self.partial
    }

    fn visit(
        &mut self,
        element: Owned,
        depth: usize,
        clip: Option<CGRect>,
        layer: Layer,
        listed: Option<(String, CGRect)>,
    ) {
        if self.full() || depth > self.limits.max_depth {
            return;
        }
        let Ok(node) = shape(&element, &self.names) else {
            return;
        };
        if skipped(&node.role) {
            return;
        }
        let layer = match node.role.as_str() {
            "AXMenu" => Layer::Menu,
            "AXPopover" => Layer::Popover,
            "AXSheet" => Layer::Sheet,
            _ => layer,
        };
        let on_screen = node.frame.as_ref().is_some_and(|frame| {
            frame.size.width > 1.
                && frame.size.height > 1.
                && clip.as_ref().is_none_or(|clip| intersects(frame, clip))
                && self.screens.iter().any(|s| intersects(frame, &s.points))
        });
        // A container with a known frame entirely out of view (scrolled away)
        // holds nothing visible.
        if !on_screen
            && let (Some(frame), Some(clip)) = (node.frame.as_ref(), clip.as_ref())
            && frame.size.width > 1.
            && frame.size.height > 1.
            && !intersects(frame, clip)
        {
            return;
        }
        let kind = role_name(&node.role, node.subrole.as_deref());
        let mut listed = listed;
        if let Some(kind) = kind
            && on_screen
            && let Some(mut found) =
                read(&element, &node, kind, &self.names, self.screens, self.deadline)
        {
            // A text field inside a row that only repeats the row's own name
            // is the same thing listed twice.
            let duplicate = listed.as_ref().is_some_and(|(label, frame)| {
                *label == found.label
                    && node
                        .frame
                        .as_ref()
                        .is_some_and(|inner| intersects(inner, frame))
            });
            if !duplicate {
                found.layer = layer;
                listed = Some((found.label.clone(), node.frame.unwrap_or(CGRect::default())));
                self.found.push((found, element.clone()));
            }
        }
        if kind.is_some_and(|_| leaf(&node.role)) {
            return;
        }
        let clip = match (&node.frame, node.role.as_str()) {
            (Some(frame), "AXScrollArea" | "AXWindow" | "AXSheet" | "AXPopover" | "AXWebArea") => {
                Some(clip.map_or(*frame, |clip| intersection(&clip, frame)))
            }
            _ => clip,
        };
        for child in node.children {
            if self.full() {
                return;
            }
            self.visit(child, depth + 1, clip, layer, listed.clone());
        }
    }
}

/// The pid of the app with keyboard focus.
fn focused_pid() -> Option<i32> {
    let system = Owned::new(unsafe { AXUIElementCreateSystemWide() })?;
    with_timeout(&system, READ_TIMEOUT_SECS);
    let app = attribute(system.0, &Owned::string(c"AXFocusedApplication"))?;
    if !is(app.0, unsafe { AXUIElementGetTypeID() }) {
        return None;
    }
    let mut pid = 0;
    (unsafe { AXUIElementGetPid(app.0, &mut pid) } == 0 && pid > 0).then_some(pid)
}

/// What the registry keeps per table, so an element can be read again and
/// acted on later by its handle.
struct Kept {
    table: u64,
    pid: i32,
    window: Option<Owned>,
    elements: Vec<Owned>,
}

struct Registry {
    next: u64,
    tables: VecDeque<Kept>,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    next: 1,
    tables: VecDeque::new(),
});
const TABLES_KEPT: usize = 4;
const INDEX_BITS: u32 = 20;

fn handle(table: u64, index: usize) -> ElementHandle {
    (table << INDEX_BITS) | index as u64
}

/// The element behind a handle, its app and window.
fn lookup(handle: ElementHandle) -> Option<(i32, Option<Owned>, Owned)> {
    let table = handle >> INDEX_BITS;
    let index = (handle & ((1 << INDEX_BITS) - 1)) as usize;
    let registry = REGISTRY.lock().unwrap();
    let kept = registry.tables.iter().find(|k| k.table == table)?;
    Some((kept.pid, kept.window.clone(), kept.elements.get(index)?.clone()))
}

/// The element table of the app in front.
pub(crate) fn table(screens: &[Screen], limits: ElementLimits) -> Option<ElementTable> {
    if unsafe { AXIsProcessTrusted() } == 0 {
        return None;
    }
    let pid = focused_pid()?;
    if pid == std::process::id() as i32 {
        return None;
    }
    table_for(pid, screens, limits)
}

/// The element table of one app's focused (or main) window, open menus first.
pub(crate) fn table_for(pid: i32, screens: &[Screen], limits: ElementLimits) -> Option<ElementTable> {
    let started = Instant::now();
    if unsafe { AXIsProcessTrusted() } == 0 {
        return None;
    }
    let names = Names::new();
    let app = Owned::new(unsafe { AXUIElementCreateApplication(pid) })?;
    with_timeout(&app, READ_TIMEOUT_SECS);
    let app_name = attribute(app.0, &names.title)
        .and_then(|t| text(t.0))
        .unwrap_or_default();
    let window = attribute(app.0, &names.focused_window)
        .or_else(|| attribute(app.0, &names.main_window))
        .filter(|w| is(w.0, unsafe { AXUIElementGetTypeID() }));
    let mut walk = Walk {
        names,
        screens,
        deadline: started + limits.budget,
        limits,
        found: Vec::new(),
        partial: false,
    };
    // Open context menus are children of the application; an open menu-bar
    // menu hangs under its selected menu-bar item. Looking for them may use
    // at most part of the budget, so the window is always walked.
    let menus_until = started + limits.budget * 2 / 5;
    let looking = || Instant::now() < menus_until;
    for child in attribute(app.0, &walk.names.children)
        .map(|c| elements_of(c.0))
        .unwrap_or_default()
    {
        if !looking() {
            break;
        }
        with_timeout(&child, READ_TIMEOUT_SECS);
        if attribute(child.0, &walk.names.role).and_then(|r| text(r.0)).as_deref() == Some("AXMenu") {
            walk.visit(child, 0, None, Layer::Menu, None);
        }
    }
    if looking()
        && let Some(bar) = attribute(app.0, &walk.names.menu_bar)
    {
        for item in attribute(with_timeout(&bar, READ_TIMEOUT_SECS).0, &walk.names.children)
            .map(|c| elements_of(c.0))
            .unwrap_or_default()
        {
            if !looking() {
                break;
            }
            with_timeout(&item, READ_TIMEOUT_SECS);
            if attribute(item.0, &walk.names.selected).is_some_and(|s| flag(s.0) == Some(true))
                && let Some(menus) = attribute(item.0, &walk.names.children)
            {
                for menu in elements_of(menus.0) {
                    walk.visit(menu, 0, None, Layer::Menu, None);
                }
            }
        }
    }
    let mut title = String::new();
    if let Some(window) = &window {
        with_timeout(window, READ_TIMEOUT_SECS);
        title = attribute(window.0, &walk.names.title)
            .and_then(|t| text(t.0))
            .unwrap_or_default();
        let dialog = attribute(window.0, &walk.names.subrole)
            .and_then(|s| text(s.0))
            .is_some_and(|s| matches!(s.as_str(), "AXDialog" | "AXSystemDialog"));
        let layer = if dialog { Layer::Dialog } else { Layer::Window };
        walk.visit(window.clone(), 0, None, layer, None);
    }
    let partial = walk.partial;
    let mut found = walk.found;
    found.sort_by_key(|(element, _)| element.layer);
    let mut registry = REGISTRY.lock().unwrap();
    let id = registry.next;
    registry.next += 1;
    let mut elements = Vec::with_capacity(found.len());
    let mut kept = Vec::with_capacity(found.len());
    for (index, (mut element, ax)) in found.into_iter().enumerate() {
        element.number = index as u32 + 1;
        element.handle = handle(id, index);
        elements.push(element);
        kept.push(ax);
    }
    if registry.tables.len() >= TABLES_KEPT {
        registry.tables.pop_front();
    }
    registry.tables.push_back(Kept {
        table: id,
        pid,
        window,
        elements: kept,
    });
    drop(registry);
    Some(ElementTable {
        app: app_name,
        window: title,
        elements,
        partial,
        built_in: started.elapsed(),
    })
}

/// The element as it is now, or None when it is gone or its app or window is
/// no longer the one in front.
pub(crate) fn now(screens: &[Screen], recorded: &Element) -> Result<Option<Element>, DesktopError> {
    let Some((pid, window, element)) = lookup(recorded.handle) else {
        return Ok(None);
    };
    if focused_pid() != Some(pid) {
        return Ok(None);
    }
    let names = Names::new();
    if recorded.layer != Layer::Menu
        && let Some(window) = &window
    {
        let app = Owned::new(unsafe { AXUIElementCreateApplication(pid) })
            .ok_or_else(|| DesktopError::Backend("accessibility".into()))?;
        with_timeout(&app, READ_TIMEOUT_SECS);
        let front = attribute(app.0, &names.focused_window)
            .or_else(|| attribute(app.0, &names.main_window));
        if !front.is_some_and(|front| unsafe { CFEqual(front.0, window.0) } != 0) {
            return Ok(None);
        }
    }
    let node = match shape(&element, &names) {
        Ok(node) => node,
        Err(_) => return Ok(None),
    };
    let Some(kind) = role_name(&node.role, node.subrole.as_deref()) else {
        return Ok(Some(Element {
            role: node.role,
            ..recorded.clone()
        }));
    };
    let deadline = Instant::now() + std::time::Duration::from_millis(300);
    Ok(read(&element, &node, kind, &names, screens, deadline).map(|live| Element {
        number: recorded.number,
        handle: recorded.handle,
        layer: recorded.layer,
        ..live
    }))
}

/// Run one native action. Errors that mean "not supported" let the caller
/// fall back to the pointer; a timeout does not, because the app may still
/// be carrying the action out.
pub(crate) fn call(element: &Element, call: &ElementCall) -> Result<ElementCallOutcome, DesktopError> {
    let Some((_, _, ax)) = lookup(element.handle) else {
        return Err(DesktopError::Unavailable("The element list is out of date".into()));
    };
    with_timeout(&ax, ACTION_TIMEOUT_SECS);
    let outcome = |status: i32| match status {
        0 => Ok(ElementCallOutcome::Done),
        CANNOT_COMPLETE => Ok(ElementCallOutcome::Unconfirmed),
        INVALID_ELEMENT => Err(DesktopError::Unavailable("The element is gone".into())),
        _ => Ok(ElementCallOutcome::Unsupported),
    };
    match call {
        ElementCall::Press | ElementCall::ShowMenu => {
            let (supported, name) = match call {
                ElementCall::Press => (element.actions.press, c"AXPress"),
                _ => (element.actions.show_menu, c"AXShowMenu"),
            };
            if !supported {
                return Ok(ElementCallOutcome::Unsupported);
            }
            outcome(unsafe { AXUIElementPerformAction(ax.0, Owned::string(name).0) })
        }
        ElementCall::Focus => {
            let name = Owned::string(c"AXFocused");
            let mut settable = 0;
            if unsafe { AXUIElementIsAttributeSettable(ax.0, name.0, &mut settable) } != 0
                || settable == 0
            {
                return Ok(ElementCallOutcome::Unsupported);
            }
            outcome(unsafe { AXUIElementSetAttributeValue(ax.0, name.0, kCFBooleanTrue) })
        }
        ElementCall::SetValue(value) => {
            // Same rule as typing: never into a password field or while the
            // system has secure input on.
            if element.secure || unsafe { IsSecureEventInputEnabled() } != 0 {
                return Err(DesktopError::Unavailable(
                    "Text entry blocked (password field or secure input)".into(),
                ));
            }
            if !element.actions.settable_value {
                return Ok(ElementCallOutcome::Unsupported);
            }
            let text = Owned::new(unsafe {
                CFStringCreateWithBytes(
                    std::ptr::null(),
                    value.as_ptr(),
                    value.len() as isize,
                    UTF8,
                    0,
                )
            })
            .ok_or_else(|| DesktopError::InvalidInput("text".into()))?;
            outcome(unsafe {
                AXUIElementSetAttributeValue(ax.0, Owned::string(c"AXValue").0, text.0)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only probe of real apps. Run with
    /// `cargo test --release --lib element_table_build_time -- --ignored --nocapture`
    /// and FOUNTAINDIVE_PROBE_APPS="Finder,Notes,Brave Browser" (default: those
    /// plus System Settings and Calculator). Nothing is clicked or typed.
    #[test]
    #[ignore = "reads the accessibility tree of running apps"]
    fn element_table_build_time() {
        let apps = std::env::var("FOUNTAINDIVE_PROBE_APPS").unwrap_or_else(|_| {
            "Finder,Notes,Brave Browser,System Settings,Calculator".into()
        });
        let screens = super::super::screens().expect("screens");
        if unsafe { AXIsProcessTrusted() } == 0 {
            println!(
                "This process has no Accessibility permission. Run the probe from a terminal app that has it (System Settings > Privacy & Security > Accessibility)."
            );
            return;
        }
        for app in apps.split(',').map(str::trim) {
            let pid = std::process::Command::new("/usr/bin/pgrep")
                .args(["-x", app])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|o| o.lines().next().and_then(|l| l.trim().parse::<i32>().ok()));
            let Some(pid) = pid else {
                println!("{app}: not running");
                continue;
            };
            for round in 0..3 {
                let started = Instant::now();
                let table = table_for(pid, &screens, ElementLimits::default());
                let elapsed = started.elapsed();
                let Some(mut table) = table else {
                    println!("{app}: no table");
                    break;
                };
                let bounds = screens
                    .iter()
                    .map(|s| s.pixels)
                    .reduce(|a, b| {
                        let x = a.x.min(b.x);
                        let y = a.y.min(b.y);
                        let right = (a.x + a.width as i32).max(b.x + b.width as i32);
                        let bottom = (a.y + a.height as i32).max(b.y + b.height as i32);
                        Rect { x, y, width: (right - x) as u32, height: (bottom - y) as u32 }
                    })
                    .unwrap();
                let collected = table.elements.len();
                table.fit(bounds);
                let text = table.render(bounds);
                println!(
                    "{app} round {round}: {:.1} ms, {collected} collected, {} listed, partial {}, {} chars, ~{} tokens",
                    elapsed.as_secs_f64() * 1000.,
                    table.elements.len(),
                    table.partial,
                    text.len(),
                    text.len() / 4
                );
                if round == 0 && std::env::var("FOUNTAINDIVE_PROBE_PRINT").is_ok() {
                    println!("{text}");
                }
            }
        }
    }
}
