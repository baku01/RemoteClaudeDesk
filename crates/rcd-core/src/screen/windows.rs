//! Windows: elements from UI Automation.
//!
//! Which control types count and the visibility test follow Windows-MCP
//! (`src/windows_mcp/tree/config.py` and `tree/service.py`, MIT), with one change: disabled
//! controls are listed and marked, because "Next is disabled until you accept the terms" is
//! what Claude needs to know. Each level of the tree is fetched with one cached `FindAll`
//! (one call into the other process instead of one per property), under the element and time
//! budgets of MacosUseSDK's traversal (`AccessibilityTraversal.swift`, MIT).
//!
//! Elements are acted on through their patterns (select, toggle, invoke, expand) before the
//! mouse, as cua-driver does: it works on covered windows and leaves the pointer alone.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use uiautomation::core::{UICacheRequest, UICondition};
use uiautomation::patterns::{UIExpandCollapsePattern, UIInvokePattern, UISelectionItemPattern, UITogglePattern, UIWindowPattern};
use uiautomation::types::{ControlType, ExpandCollapseState, Handle, TreeScope, UIProperty, WindowVisualState};
use uiautomation::variants::Variant;
use uiautomation::{UIAutomation, UIElement};
use windows::Win32::Foundation::HWND;

use super::view::{Node, Rect, WindowInfo};
use super::{MAX_CHILDREN, MAX_VISITED, MAX_WALK_TIME};

/// How long to wait for `Invoke`. Classic Win32 buttons that open a modal dialog only return
/// once the dialog closes; the click has happened by then, so the session moves on.
const INVOKE_WAIT: Duration = Duration::from_secs(2);

/// Makes the calling thread per-monitor DPI aware: screen positions in physical pixels, the
/// same for UI Automation's rectangles, `xcap`'s screenshots and `SetCursorPos`. Called first
/// thing on the screen thread, so a screenshot and a click work before any window is read.
pub fn dpi_aware() {
    unsafe {
        let _ =
            windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub struct Tree {
    automation: UIAutomation,
    cache: UICacheRequest,
    condition: UICondition,
    /// The elements of the last read, in the order of the nodes it returned.
    last: Vec<UIElement>,
}

impl Tree {
    /// Runs on the screen thread, which is per-monitor DPI aware (`dpi_aware`), so rectangles
    /// come in the physical pixels the mouse and `xcap` use.
    pub fn new() -> Result<Self> {
        let automation = UIAutomation::new().context("starting UI Automation")?;
        let cache = automation.create_cache_request()?;
        for property in [
            UIProperty::Name,
            UIProperty::ControlType,
            UIProperty::BoundingRectangle,
            UIProperty::IsEnabled,
            UIProperty::IsOffscreen,
            UIProperty::HasKeyboardFocus,
            UIProperty::IsControlElement,
            UIProperty::IsPassword,
            UIProperty::ValueValue,
            UIProperty::ToggleToggleState,
            UIProperty::SelectionItemIsSelected,
        ] {
            cache.add_property(property)?;
        }
        // The control view: what screen readers show, without layout-only panes.
        let condition = automation.get_control_view_walker()?.get_condition()?;
        Ok(Self {
            automation,
            cache,
            condition,
            last: Vec::new(),
        })
    }

    fn element(&self, window: &WindowInfo) -> Result<UIElement> {
        let hwnd = HWND(window.id as usize as *mut _);
        self.automation
            .element_from_handle(Handle::from(hwnd))
            .with_context(|| format!("reading the window {}", window.label()))
    }

    /// The window's elements, breadth first (top of the window first), within the budgets.
    pub fn read(&mut self, window: &WindowInfo) -> Result<(Vec<Node>, bool)> {
        let root = self.element(window)?;
        self.last.clear();
        let started = Instant::now();
        let mut queue = VecDeque::from([root]);
        let (mut nodes, mut visited, mut truncated) = (Vec::new(), 0usize, false);
        while let Some(element) = queue.pop_front() {
            if visited >= MAX_VISITED || started.elapsed() > MAX_WALK_TIME {
                truncated = true;
                break;
            }
            let Ok(children) = element.find_all_build_cache(TreeScope::Children, &self.condition, &self.cache) else {
                continue;
            };
            for child in children.into_iter().take(MAX_CHILDREN) {
                visited += 1;
                if let Some(node) = node(&child) {
                    nodes.push(node);
                    self.last.push(child.clone());
                }
                queue.push_back(child);
            }
        }
        Ok((nodes, truncated))
    }

    /// Does what a single click on element `index` of the last read would, without the mouse.
    /// `Ok(false)` when the element offers no such action.
    pub fn press(&mut self, index: usize) -> Result<bool> {
        let Some(element) = self.last.get(index) else { return Ok(false) };
        // A click selects a list item or tab; `Invoke` on one would open it (a double click).
        if let Ok(p) = element.get_pattern::<UISelectionItemPattern>() {
            return Ok(p.select().is_ok());
        }
        if let Ok(p) = element.get_pattern::<UITogglePattern>() {
            return Ok(p.toggle().is_ok());
        }
        if let Ok(p) = element.get_pattern::<UIInvokePattern>() {
            return Ok(invoke(p));
        }
        if let Ok(p) = element.get_pattern::<UIExpandCollapsePattern>() {
            let done = match p.get_state() {
                Ok(ExpandCollapseState::Expanded) => p.collapse(),
                _ => p.expand(),
            };
            return Ok(done.is_ok());
        }
        // Text fields have no action; a click is a focus.
        if matches!(element.get_cached_control_type(), Ok(ControlType::Edit | ControlType::Document)) {
            return self.focus_element(index);
        }
        Ok(false)
    }

    /// Gives element `index` of the last read the keyboard focus (and its window the front).
    pub fn focus_element(&mut self, index: usize) -> Result<bool> {
        let Some(element) = self.last.get(index) else { return Ok(false) };
        Ok(element.set_focus().is_ok())
    }

    /// Brings the window to the front, through UI Automation (allowed where
    /// `SetForegroundWindow` from a background process is not).
    pub fn focus(&mut self, window: &WindowInfo) -> Result<()> {
        let element = self.element(window)?;
        // A minimized window takes the focus but stays on the taskbar.
        if window.minimized {
            if let Ok(p) = element.get_pattern::<UIWindowPattern>() {
                let _ = p.set_window_visual_state(WindowVisualState::Normal);
            }
        }
        element.set_focus().context("bringing the window to the front")?;
        std::thread::sleep(Duration::from_millis(200));
        Ok(())
    }
}

/// `Invoke` on a helper thread, given up on after `INVOKE_WAIT` (see there).
fn invoke(pattern: UIInvokePattern) -> bool {
    /// UI Automation objects live in the multithreaded apartment, where any thread of that
    /// apartment may use them; the helper joins it before touching the pattern.
    struct InApartment(UIInvokePattern);
    unsafe impl Send for InApartment {}
    impl InApartment {
        fn invoke(self) -> bool {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            self.0.invoke().is_ok()
        }
    }

    let pattern = InApartment(pattern);
    let (done, wait) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new().name("rcd-invoke".into()).spawn(move || {
        let _ = done.send(pattern.invoke());
    });
    if spawned.is_err() {
        return false;
    }
    match wait.recv_timeout(INVOKE_WAIT) {
        Ok(ok) => ok,
        // Still blocked inside the app: the click went through and opened something modal.
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => true,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => false,
    }
}

fn node(e: &UIElement) -> Option<Node> {
    let control_type = e.get_cached_control_type().ok()?;
    let (role, interactive) = role(control_type)?;
    let rect = e.get_cached_bounding_rectangle().ok()?;
    let bounds = Rect::new(rect.get_left(), rect.get_top(), rect.get_width(), rect.get_height());
    let offscreen = e.is_cached_offscreen().unwrap_or(false);
    let is_control = e.is_cached_control_element().unwrap_or(true);
    // Windows-MCP: off-screen only counts for edit fields, which UIA often misreports.
    if bounds.w <= 0 || bounds.h <= 0 || !is_control || (offscreen && control_type != ControlType::Edit) {
        return None;
    }
    let name = e.get_cached_name().unwrap_or_default();
    let password = e.is_cached_password().unwrap_or(false);
    let value = (!password)
        .then(|| string(e.get_cached_property_value(UIProperty::ValueValue).ok()?))
        .flatten()
        .filter(|v| !v.is_empty());
    let checked = matches!(control_type, ControlType::CheckBox | ControlType::RadioButton)
        .then(|| {
            let toggle = int(e.get_cached_property_value(UIProperty::ToggleToggleState).ok()?);
            let selected = boolean(e.get_cached_property_value(UIProperty::SelectionItemIsSelected).ok()?);
            toggle.map(|t| t == 1).or(selected)
        })
        .flatten();
    let selected = checked.is_none()
        && e.get_cached_property_value(UIProperty::SelectionItemIsSelected)
            .ok()
            .and_then(boolean)
            .unwrap_or(false);
    Some(Node {
        role: role.into(),
        name,
        value,
        bounds,
        interactive,
        enabled: e.is_cached_enabled().unwrap_or(true),
        focused: e
            .get_cached_property_value(UIProperty::HasKeyboardFocus)
            .ok()
            .and_then(boolean)
            .unwrap_or(false),
        checked,
        selected,
    })
}

/// Windows-MCP's `INTERACTIVE_CONTROL_TYPE_NAMES` (scroll bars left out: noise) plus the
/// document of an editor, and text as the only informative type.
fn role(t: ControlType) -> Option<(&'static str, bool)> {
    Some(match t {
        ControlType::Button => ("button", true),
        ControlType::SplitButton => ("split button", true),
        ControlType::Edit => ("edit", true),
        ControlType::Document => ("document", true),
        ControlType::CheckBox => ("checkbox", true),
        ControlType::RadioButton => ("radio", true),
        ControlType::ComboBox => ("combobox", true),
        ControlType::Hyperlink => ("link", true),
        ControlType::ListItem => ("list item", true),
        ControlType::MenuItem => ("menu item", true),
        ControlType::TabItem => ("tab", true),
        ControlType::TreeItem => ("tree item", true),
        ControlType::DataItem => ("cell", true),
        ControlType::HeaderItem => ("header", true),
        ControlType::Spinner => ("spinner", true),
        ControlType::Slider => ("slider", true),
        ControlType::Text => ("text", false),
        _ => return None,
    })
}

fn string(v: Variant) -> Option<String> {
    if v.is_null() {
        return None;
    }
    v.get_string().ok()
}

fn int(v: Variant) -> Option<i32> {
    if v.is_null() {
        return None;
    }
    TryInto::<i32>::try_into(v).ok()
}

fn boolean(v: Variant) -> Option<bool> {
    if v.is_null() {
        return None;
    }
    TryInto::<bool>::try_into(v).ok()
}
