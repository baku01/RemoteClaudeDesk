//! macOS: elements from the Accessibility API (`AXUIElement`), the tree VoiceOver reads.
//!
//! Follows MacosUseSDK's traversal (`Sources/MacosUseSDK/AccessibilityTraversal.swift`, MIT):
//! breadth first from the window, at most 200 children per element, an element and a time
//! budget, and the same roles treated as layout rather than controls. Each element's
//! attributes come in one `AXUIElementCopyMultipleAttributeValues` call, and a one-second
//! messaging timeout keeps a hung app from hanging the session.
//!
//! Clicks on an element are its `AXPress` action before the mouse, as cua-driver does: it
//! works on covered windows and leaves the pointer alone.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFGetTypeID, CFType, CFTypeID, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};

use super::view::{Node, Rect, WindowInfo};
use super::{MAX_CHILDREN, MAX_VISITED, MAX_WALK_TIME};

type AXUIElementRef = CFTypeRef;
type AXError = i32;
const AX_SUCCESS: AXError = 0;
const AX_VALUE_CG_POINT: u32 = 1;
const AX_VALUE_CG_SIZE: u32 = 2;
/// `kAXCopyMultipleAttributeOptionStopOnError` unset: missing attributes come back as errors
/// in their slot instead of failing the whole call.
const AX_COPY_MULTIPLE_OPTIONS: u32 = 0;

#[repr(C)]
#[derive(Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

const ON_SCREEN_ONLY: u32 = 1 << 0;
const EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
    fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut CGRect) -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementCopyAttributeValue(element: AXUIElementRef, attribute: CFStringRef, value: *mut CFTypeRef) -> AXError;
    fn AXUIElementCopyMultipleAttributeValues(
        element: AXUIElementRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> AXError;
    fn AXUIElementCopyAttributeValues(
        element: AXUIElementRef,
        attribute: CFStringRef,
        index: isize,
        max_values: isize,
        values: *mut CFArrayRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(element: AXUIElementRef, attribute: CFStringRef, value: CFTypeRef) -> AXError;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, seconds: f32) -> AXError;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> bool;
}

/// Attributes read for every element, in this order.
const ATTRIBUTES: [&str; 9] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXValue",
    "AXPosition",
    "AXSize",
    "AXEnabled",
    "AXFocused",
];

/// MacosUseSDK's `nonInteractableRoles`: layout, not controls. Their text, if any, is listed
/// as text.
const LAYOUT_ROLES: [&str; 14] = [
    "AXGroup",
    "AXStaticText",
    "AXUnknown",
    "AXSeparator",
    "AXHeading",
    "AXLayoutArea",
    "AXHelpTag",
    "AXGrowArea",
    "AXOutline",
    "AXScrollArea",
    "AXSplitGroup",
    "AXSplitter",
    "AXToolbar",
    "AXDisclosureTriangle",
];

/// Containers whose own entry would only repeat their children.
const SKIPPED_ROLES: [&str; 6] = ["AXWindow", "AXApplication", "AXList", "AXTable", "AXRow", "AXColumn"];

/// An owned `AXUIElementRef`.
#[derive(Clone)]
struct Element(CFType);

impl Element {
    fn application(pid: u32) -> Option<Self> {
        let raw = unsafe { AXUIElementCreateApplication(pid as i32) };
        (!raw.is_null()).then(|| Self(unsafe { CFType::wrap_under_create_rule(raw) }))
    }

    fn raw(&self) -> AXUIElementRef {
        self.0.as_CFTypeRef()
    }

    fn attribute(&self, name: &str) -> Option<CFType> {
        let name = CFString::new(name);
        let mut value: CFTypeRef = std::ptr::null();
        let err = unsafe { AXUIElementCopyAttributeValue(self.raw(), name.as_concrete_TypeRef(), &mut value) };
        (err == AX_SUCCESS && !value.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(value) })
    }

    fn elements(&self, name: &str, max: usize) -> Vec<Element> {
        let name = CFString::new(name);
        let mut array: CFArrayRef = std::ptr::null();
        let err = unsafe { AXUIElementCopyAttributeValues(self.raw(), name.as_concrete_TypeRef(), 0, max as isize, &mut array) };
        if err != AX_SUCCESS || array.is_null() {
            return Vec::new();
        }
        let array: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(array) };
        array.iter().filter_map(|v| as_element(&v)).collect()
    }

    fn set(&self, name: &str, value: &CFType) -> bool {
        let name = CFString::new(name);
        unsafe { AXUIElementSetAttributeValue(self.raw(), name.as_concrete_TypeRef(), value.as_CFTypeRef()) == AX_SUCCESS }
    }

    fn perform(&self, action: &str) -> bool {
        let action = CFString::new(action);
        unsafe { AXUIElementPerformAction(self.raw(), action.as_concrete_TypeRef()) == AX_SUCCESS }
    }
}

/// The on-screen app windows, front to back; the first is the focused one.
///
/// Not `xcap::Window::all`: it drops windows without a title, and macOS gives other apps'
/// titles only to apps with Screen Recording permission, which reading windows does not need.
/// Everything else comes without permission; titles are read through Accessibility instead.
/// RemoteClaudeDesk's own windows are left out, so Claude never reads or clicks them.
pub fn windows() -> Result<Vec<WindowInfo>> {
    let raw = unsafe { CGWindowListCopyWindowInfo(ON_SCREEN_ONLY | EXCLUDE_DESKTOP_ELEMENTS, 0) };
    if raw.is_null() {
        bail!("macOS did not list the windows");
    }
    let list: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(raw) };
    let own = std::process::id();
    // Any AX call from an untrusted app makes macOS show its "control this computer" prompt,
    // so without the permission titles are left empty instead.
    let trusted = crate::permissions::accessibility_allowed();
    let mut ax_windows: HashMap<u32, Vec<(String, Rect)>> = HashMap::new();
    let mut out = Vec::new();
    for item in list.iter() {
        let Some(dict) = item.downcast::<CFDictionary>() else { continue };
        let get = |key: &str| {
            let key = CFString::new(key);
            dict.find(key.as_CFTypeRef())
                .map(|v| unsafe { CFType::wrap_under_get_rule(*v as CFTypeRef) })
        };
        // Layer 0 holds app windows; menus, the Dock and the menu bar sit above it.
        if get("kCGWindowLayer").and_then(|v| number(&v)) != Some(0) {
            continue;
        }
        let (Some(pid), Some(id)) = (
            get("kCGWindowOwnerPID").and_then(|v| number(&v)),
            get("kCGWindowNumber").and_then(|v| number(&v)),
        ) else {
            continue;
        };
        let pid = pid as u32;
        if pid == own {
            continue;
        }
        let mut rect = CGRect::default();
        let Some(bounds) = get("kCGWindowBounds") else { continue };
        if !unsafe { CGRectMakeWithDictionaryRepresentation(bounds.as_CFTypeRef() as CFDictionaryRef, &mut rect) } {
            continue;
        }
        let bounds = Rect::new(
            rect.origin.x as i32,
            rect.origin.y as i32,
            rect.size.width as i32,
            rect.size.height as i32,
        );
        let title = get("kCGWindowName")
            .and_then(|v| string(&v))
            .filter(|t| !t.is_empty())
            .or_else(|| {
                if !trusted {
                    return None;
                }
                let windows = ax_windows.entry(pid).or_insert_with(|| app_windows(pid));
                windows.iter().find(|(_, r)| same_place(r, &bounds)).map(|(t, _)| t.clone())
            })
            .unwrap_or_default();
        out.push(WindowInfo {
            id: id as u32,
            pid,
            title,
            app: get("kCGWindowOwnerName").and_then(|v| string(&v)).unwrap_or_default(),
            bounds,
            focused: out.is_empty(),
            // Minimized windows are not on screen, so not listed.
            minimized: false,
        });
    }
    Ok(out)
}

/// Title and frame of each window of app `pid`, through Accessibility (empty without it).
fn app_windows(pid: u32) -> Vec<(String, Rect)> {
    let Some(app) = Element::application(pid) else { return Vec::new() };
    unsafe { AXUIElementSetMessagingTimeout(app.raw(), 0.5) };
    app.elements("AXWindows", 50)
        .iter()
        .filter_map(|w| Some((w.attribute("AXTitle").and_then(|t| string(&t)).unwrap_or_default(), frame(w)?)))
        .collect()
}

fn frame(element: &Element) -> Option<Rect> {
    let p = element.attribute("AXPosition").and_then(|v| point(&v))?;
    let s = element.attribute("AXSize").and_then(|v| size(&v))?;
    Some(Rect::new(p.x as i32, p.y as i32, s.width as i32, s.height as i32))
}

/// The window server and Accessibility round frames differently.
fn same_place(a: &Rect, b: &Rect) -> bool {
    (a.x - b.x).abs() <= 2 && (a.y - b.y).abs() <= 2 && (a.w - b.w).abs() <= 2 && (a.h - b.h).abs() <= 2
}

fn as_element(value: &CFType) -> Option<Element> {
    (value.type_of() == unsafe { AXUIElementGetTypeID() }).then(|| Element(value.clone()))
}

pub struct Tree {
    attributes: CFArray<CFString>,
    /// The app and the elements of the last read, in the order of the nodes it returned.
    last_app: Option<Element>,
    last: Vec<Element>,
    /// Apps already asked for their full tree (see `read`).
    woken: std::collections::HashSet<u32>,
}

impl Tree {
    pub fn new() -> Result<Self> {
        if !crate::permissions::accessibility_allowed() {
            bail!(
                "this Mac has not given RemoteClaudeDesk the Accessibility permission (System Settings → \
                 Privacy & Security → Accessibility); without it windows cannot be read or controlled"
            );
        }
        let names: Vec<CFString> = ATTRIBUTES.iter().map(|a| CFString::new(a)).collect();
        Ok(Self {
            attributes: CFArray::from_CFTypes(&names),
            last_app: None,
            last: Vec::new(),
            woken: Default::default(),
        })
    }

    /// The app's window matching `window` (by title), or its focused one.
    fn window(&self, window: &WindowInfo) -> Result<(Element, Element)> {
        let app = Element::application(window.pid).ok_or_else(|| anyhow!("cannot reach {}", window.label()))?;
        unsafe { AXUIElementSetMessagingTimeout(app.raw(), 1.0) };
        let windows = app.elements("AXWindows", 50);
        // The same frame first (two windows can share a title), then the title.
        let by_frame = windows
            .iter()
            .position(|w| frame(w).is_some_and(|r| same_place(&r, &window.bounds)));
        let by_title = by_frame.or_else(|| {
            windows.iter().position(|w| {
                !window.title.is_empty() && w.attribute("AXTitle").and_then(|t| string(&t)).as_deref() == Some(window.title.as_str())
            })
        });
        let chosen = match by_title {
            Some(i) => windows.into_iter().nth(i),
            None => app.attribute("AXFocusedWindow").as_ref().and_then(as_element),
        };
        let chosen = chosen.ok_or_else(|| anyhow!("{} has no window the Accessibility API can see", window.label()))?;
        Ok((app, chosen))
    }

    /// Electron and Chromium apps (VS Code, Slack, Teams, Discord, Chrome, WhatsApp) build their
    /// accessibility tree only for assistive apps that ask, through `AXManualAccessibility`, as
    /// Vimac and Hammerspoon do; otherwise their windows list next to nothing. The tree fills
    /// in shortly after, so the first read of such an app waits and reads again.
    /// (`AXEnhancedUserInterface` would do it too, but it slows down window animations.)
    pub fn read(&mut self, window: &WindowInfo) -> Result<(Vec<Node>, bool)> {
        let first_time = self.woken.insert(window.pid);
        if first_time {
            if let Some(app) = Element::application(window.pid) {
                if app.set("AXManualAccessibility", &CFBoolean::true_value().as_CFType()) {
                    let (nodes, truncated) = self.walk(window)?;
                    if nodes.len() > 10 {
                        return Ok((nodes, truncated));
                    }
                    std::thread::sleep(Duration::from_millis(600));
                }
            }
        }
        self.walk(window)
    }

    fn walk(&mut self, window: &WindowInfo) -> Result<(Vec<Node>, bool)> {
        let (app, root) = self.window(window)?;
        self.last_app = Some(app);
        self.last.clear();
        let started = Instant::now();
        let mut queue = VecDeque::from([root]);
        let (mut nodes, mut visited, mut truncated) = (Vec::new(), 0usize, false);
        while let Some(element) = queue.pop_front() {
            if visited >= MAX_VISITED || started.elapsed() > MAX_WALK_TIME {
                truncated = true;
                break;
            }
            visited += 1;
            if let Some(node) = self.node(&element) {
                nodes.push(node);
                self.last.push(element.clone());
            }
            queue.extend(element.elements("AXChildren", MAX_CHILDREN));
        }
        Ok((nodes, truncated))
    }

    fn node(&self, element: &Element) -> Option<Node> {
        let mut values: CFArrayRef = std::ptr::null();
        let err = unsafe {
            AXUIElementCopyMultipleAttributeValues(
                element.raw(),
                self.attributes.as_concrete_TypeRef(),
                AX_COPY_MULTIPLE_OPTIONS,
                &mut values,
            )
        };
        if err != AX_SUCCESS || values.is_null() {
            return None;
        }
        let values: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(values) };
        let get = |i: usize| values.get(i as isize).map(|v| v.clone());
        let role = get(0).and_then(|v| string(&v))?;
        if SKIPPED_ROLES.contains(&role.as_str()) {
            return None;
        }
        let subrole = get(1).and_then(|v| string(&v)).unwrap_or_default();
        let title = get(2).and_then(|v| string(&v)).unwrap_or_default();
        let description = get(3).and_then(|v| string(&v)).unwrap_or_default();
        let raw_value = get(4);
        let position = get(5).and_then(|v| point(&v))?;
        let size = get(6).and_then(|v| size(&v))?;
        if size.width <= 0.0 || size.height <= 0.0 {
            return None;
        }
        let enabled = get(7).and_then(|v| boolean(&v)).unwrap_or(true);
        let focused = get(8).and_then(|v| boolean(&v)).unwrap_or(false);

        let interactive = !LAYOUT_ROLES.contains(&role.as_str());
        let is_toggle =
            matches!(role.as_str(), "AXCheckBox" | "AXRadioButton" | "AXSwitch") || subrole == "AXSwitch" || subrole == "AXToggle";
        let secure = subrole == "AXSecureTextField";
        let text_value = raw_value.as_ref().and_then(string);
        let checked = is_toggle.then(|| raw_value.as_ref().and_then(number)).flatten().map(|n| n != 0);
        // A label's text is its value; a control's name is its title or description.
        let name = [
            title,
            description,
            if interactive {
                String::new()
            } else {
                text_value.clone().unwrap_or_default()
            },
        ]
        .into_iter()
        .find(|s| !s.trim().is_empty())
        .unwrap_or_default();
        let value = (interactive && !secure && !is_toggle).then_some(text_value).flatten();
        Some(Node {
            role: role_name(&role, &subrole),
            name,
            value,
            bounds: Rect::new(position.x as i32, position.y as i32, size.width as i32, size.height as i32),
            interactive,
            enabled,
            focused,
            checked,
            selected: false,
        })
    }

    /// Does what a single click on element `index` of the last read would, without the mouse.
    /// `Ok(false)` when the element offers no such action.
    pub fn press(&mut self, index: usize) -> Result<bool> {
        let Some(element) = self.last.get(index) else { return Ok(false) };
        if element.perform("AXPress") {
            return Ok(true);
        }
        // Text fields have no action; a click is a focus.
        let role = element.attribute("AXRole").and_then(|r| string(&r)).unwrap_or_default();
        if matches!(role.as_str(), "AXTextField" | "AXTextArea" | "AXComboBox") {
            return self.focus_element(index);
        }
        Ok(false)
    }

    /// Gives element `index` of the last read the keyboard focus, with its app in front so
    /// typing reaches it.
    pub fn focus_element(&mut self, index: usize) -> Result<bool> {
        let Some(element) = self.last.get(index) else { return Ok(false) };
        if let Some(app) = &self.last_app {
            app.set("AXFrontmost", &CFBoolean::true_value().as_CFType());
        }
        Ok(element.set("AXFocused", &CFBoolean::true_value().as_CFType()))
    }

    /// Makes the app frontmost and raises the window.
    pub fn focus(&mut self, window: &WindowInfo) -> Result<()> {
        let (app, win) = self.window(window)?;
        app.set("AXFrontmost", &CFBoolean::true_value().as_CFType());
        if window.minimized {
            win.set("AXMinimized", &CFBoolean::false_value().as_CFType());
        }
        win.perform("AXRaise");
        std::thread::sleep(Duration::from_millis(250));
        Ok(())
    }
}

fn role_name(role: &str, subrole: &str) -> String {
    let name = match (role, subrole) {
        ("AXTextField", "AXSearchField") => "search field",
        ("AXTextField", _) | ("AXTextArea", _) | ("AXComboBox", _) => "edit",
        ("AXButton", _) => "button",
        ("AXCheckBox", "AXSwitch") | ("AXCheckBox", "AXToggle") => "switch",
        ("AXCheckBox", _) => "checkbox",
        ("AXRadioButton", "AXTabButton") => "tab",
        ("AXRadioButton", _) => "radio",
        ("AXPopUpButton", _) => "popup",
        ("AXMenuButton", _) => "menu button",
        ("AXMenuItem", _) | ("AXMenuBarItem", _) => "menu item",
        ("AXLink", _) => "link",
        ("AXCell", _) => "cell",
        ("AXSlider", _) => "slider",
        ("AXIncrementor", _) => "spinner",
        ("AXStaticText", _) | ("AXHeading", _) => "text",
        ("AXImage", _) => "image",
        _ => "",
    };
    if name.is_empty() {
        role.trim_start_matches("AX").to_lowercase()
    } else {
        name.to_string()
    }
}

fn string(value: &CFType) -> Option<String> {
    value.downcast::<CFString>().map(|s| s.to_string())
}

fn number(value: &CFType) -> Option<i64> {
    value.downcast::<CFNumber>().and_then(|n| n.to_i64())
}

fn boolean(value: &CFType) -> Option<bool> {
    value.downcast::<CFBoolean>().map(bool::from)
}

fn ax_value<T: Default>(value: &CFType, kind: u32) -> Option<T> {
    if unsafe { CFGetTypeID(value.as_CFTypeRef()) } != unsafe { AXValueGetTypeID() } {
        return None;
    }
    let mut out = T::default();
    unsafe { AXValueGetValue(value.as_CFTypeRef(), kind, &mut out as *mut T as *mut c_void) }.then_some(out)
}

fn point(value: &CFType) -> Option<CGPoint> {
    ax_value(value, AX_VALUE_CG_POINT)
}

fn size(value: &CFType) -> Option<CGSize> {
    ax_value(value, AX_VALUE_CG_SIZE)
}
