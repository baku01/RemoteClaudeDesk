//! What Claude reads instead of pictures: the open windows, and the numbered elements of one
//! window taken from the platform's accessibility tree (`windows.rs`, `macos.rs`).
//!
//! Adapted from two MIT-licensed projects: which elements are kept and how a click point is
//! clipped to the window follow Windows-MCP (`src/windows_mcp/tree/service.py`); numbers that
//! survive between reads, so an answer can list only what changed, follow cua-driver
//! (`libs/cua-driver`, "since: latest").

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// Interactive elements listed per read; `query` narrows bigger windows.
pub const MAX_ELEMENTS: usize = 150;
/// Pieces of plain text listed per read.
pub const MAX_TEXTS: usize = 50;
/// New elements listed after actions before "and N more".
const MAX_CHANGES: usize = 40;
const MAX_NAME_CHARS: usize = 80;
const MAX_TEXT_CHARS: usize = 120;

/// A rectangle in screen units: physical pixels on Windows, points on macOS, the same units
/// the mouse uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    /// The overlap, if it has an area.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = (self.x + self.w).min(other.x + other.w);
        let bottom = (self.y + self.h).min(other.y + other.h);
        (right > x && bottom > y).then(|| Rect::new(x, y, right - x, bottom - y))
    }

    pub fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }
}

/// One element of a window, as the platform reports it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Node {
    /// Short lowercase role: "button", "edit", "checkbox", "text"...
    pub role: String,
    pub name: String,
    /// Current text of a field or selection of a list; never a password.
    pub value: Option<String>,
    pub bounds: Rect,
    /// Something to click or type into; `false` is text worth reading.
    pub interactive: bool,
    pub enabled: bool,
    pub focused: bool,
    pub checked: Option<bool>,
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    /// The window handle on Windows, the window number on macOS.
    pub id: u32,
    pub pid: u32,
    pub title: String,
    pub app: String,
    pub bounds: Rect,
    pub focused: bool,
    pub minimized: bool,
}

impl WindowInfo {
    pub fn label(&self) -> String {
        if self.title.is_empty() {
            self.app.clone()
        } else {
            format!("\"{}\" ({})", self.title, self.app)
        }
    }
}

/// The window whose title or app contains `wanted` (any case), or the focused one.
pub fn pick_window<'a>(windows: &'a [WindowInfo], wanted: Option<&str>) -> Option<&'a WindowInfo> {
    match wanted.map(str::to_lowercase) {
        Some(w) => windows
            .iter()
            .find(|win| win.title.to_lowercase().contains(&w))
            .or_else(|| windows.iter().find(|win| win.app.to_lowercase().contains(&w))),
        None => windows.iter().find(|w| w.focused).or_else(|| windows.iter().find(|w| !w.minimized)),
    }
}

/// One read of a window: what was listed, to tell what changed next time.
#[derive(Debug, Clone, Default)]
struct Seen {
    window: u32,
    elements: HashSet<u32>,
    texts: HashSet<u64>,
}

/// Numbers elements so the same element keeps its number from one read to the next, and
/// knows how to reach each element of the latest read.
#[derive(Default)]
pub struct Registry {
    numbers: HashMap<u64, u32>,
    next: u32,
    targets: HashMap<u32, Target>,
    last: Option<Seen>,
}

/// An element of the latest read: its index in the nodes the platform returned (to act on it
/// through accessibility), and its visible center (to click it with the mouse instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub index: usize,
    pub point: (i32, i32),
}

/// A window's elements after `Registry::read`: what Claude can act on, numbered.
pub struct Read {
    window: WindowInfo,
    /// Visible nodes, in the platform's (reading) order, with their numbers.
    items: Vec<(Option<u32>, Node)>,
    truncated: bool,
}

impl Registry {
    /// Numbers the visible elements of `window` and makes them the click targets.
    pub fn read(&mut self, window: &WindowInfo, nodes: Vec<Node>, truncated: bool) -> Read {
        self.targets.clear();
        let mut items = Vec::new();
        for (index, node) in nodes.into_iter().enumerate() {
            // Clipped to the window: an element scrolled out of view has nothing on screen to
            // click, and its center would land somewhere else (Windows-MCP does the same).
            let Some(visible) = node.bounds.intersect(&window.bounds) else {
                continue;
            };
            if node.name.trim().is_empty() && node.value.is_none() && !node.interactive {
                continue;
            }
            let number = node.interactive.then(|| {
                let next = &mut self.next;
                let number = *self.numbers.entry(key(&node, window)).or_insert_with(|| {
                    *next += 1;
                    *next
                });
                self.targets.insert(
                    number,
                    Target {
                        index,
                        point: visible.center(),
                    },
                );
                number
            });
            items.push((number, node));
        }
        Read {
            window: window.clone(),
            items,
            truncated,
        }
    }

    /// Element `number` of the latest read.
    pub fn target(&self, number: u32) -> Option<Target> {
        self.targets.get(&number).copied()
    }

    /// The whole read as text (narrowed by `query`), and remembers it as the latest.
    pub fn listing(&mut self, read: &Read, query: Option<&str>) -> String {
        let query = query.map(str::to_lowercase).filter(|q| !q.is_empty());
        let matches = |node: &Node| match &query {
            Some(q) => {
                node.name.to_lowercase().contains(q)
                    || node.role.contains(q.as_str())
                    || node.value.as_ref().is_some_and(|v| v.to_lowercase().contains(q))
            }
            None => true,
        };
        let mut out = format!("Elements of {}:\n", read.window.label());
        let (mut elements, mut texts, mut hidden) = (0, 0, 0);
        for (number, node) in read.items.iter().filter(|(_, n)| matches(n)) {
            let room = if number.is_some() {
                elements < MAX_ELEMENTS
            } else {
                texts < MAX_TEXTS
            };
            if !room {
                hidden += 1;
                continue;
            }
            if number.is_some() {
                elements += 1;
            } else {
                texts += 1;
            }
            out.push_str(&line(*number, node));
            out.push('\n');
        }
        if elements + texts == 0 {
            out.push_str(match query {
                Some(_) => "(nothing matches)\n",
                None => "(no readable elements: this window draws its own interface; take a screenshot)\n",
            });
        }
        if hidden > 0 || read.truncated {
            out.push_str(&format!("({hidden} more not listed; pass `query` to find one)\n"));
        }
        self.last = Some(seen(read));
        out
    }

    /// What changed since the latest listing, and remembers this read as the latest.
    pub fn changes(&mut self, read: &Read) -> String {
        let previous = self.last.take();
        let now = seen(read);
        let Some(previous) = previous.filter(|p| p.window == read.window.id) else {
            // Another window came to the front: everything in it is new.
            let mut out = format!("The focused window is now {}.\n", read.window.label());
            out.push_str(&self.listing(read, None));
            return out;
        };
        let mut new_lines = Vec::new();
        for (number, node) in &read.items {
            let is_new = match number {
                Some(n) => !previous.elements.contains(n),
                None => !previous.texts.contains(&text_key(node)),
            };
            if is_new {
                new_lines.push(line(*number, node));
            }
        }
        let gone = previous.elements.difference(&now.elements).count() + previous.texts.difference(&now.texts).count();
        self.last = Some(now);
        if new_lines.is_empty() && gone == 0 {
            return format!(
                "No change in the elements of {} (if you expected one, check with a screenshot).\n",
                read.window.label()
            );
        }
        let mut out = format!("{}: {} new or changed, {gone} gone.\n", read.window.label(), new_lines.len());
        let more = new_lines.len().saturating_sub(MAX_CHANGES);
        for l in new_lines.into_iter().take(MAX_CHANGES) {
            out.push_str(&l);
            out.push('\n');
        }
        if more > 0 {
            out.push_str(&format!("({more} more; call screen_state to see them)\n"));
        }
        out
    }
}

fn seen(read: &Read) -> Seen {
    Seen {
        window: read.window.id,
        elements: read.items.iter().filter_map(|(n, _)| *n).collect(),
        texts: read
            .items
            .iter()
            .filter(|(n, _)| n.is_none())
            .map(|(_, node)| text_key(node))
            .collect(),
    }
}

/// Identifies an element across reads: what it is and where it sits in its window, rounded
/// so a pixel of layout jitter does not renumber it. A changed name or value is a new element
/// on purpose: that is what Claude needs to see after acting.
fn key(node: &Node, window: &WindowInfo) -> u64 {
    let mut h = DefaultHasher::new();
    node.role.hash(&mut h);
    node.name.hash(&mut h);
    node.value.hash(&mut h);
    node.checked.hash(&mut h);
    node.enabled.hash(&mut h);
    let b = node.bounds;
    ((b.x - window.bounds.x) / 4, (b.y - window.bounds.y) / 4, b.w / 4, b.h / 4).hash(&mut h);
    h.finish()
}

fn text_key(node: &Node) -> u64 {
    let mut h = DefaultHasher::new();
    node.name.hash(&mut h);
    node.value.hash(&mut h);
    h.finish()
}

/// `[12] button "Next" disabled` or `text "Installing... 45%"`.
fn line(number: Option<u32>, node: &Node) -> String {
    let mut l = match number {
        Some(n) => format!("[{n}] {}", node.role),
        None => node.role.clone(),
    };
    let name_limit = if number.is_some() { MAX_NAME_CHARS } else { MAX_TEXT_CHARS };
    let name = node.name.trim();
    if !name.is_empty() {
        l.push_str(&format!(" \"{}\"", shorten(name, name_limit)));
    }
    if let Some(value) = node.value.as_deref().map(str::trim).filter(|v| !v.is_empty() && *v != name) {
        l.push_str(&format!(" = \"{}\"", shorten(value, MAX_NAME_CHARS)));
    }
    match node.checked {
        Some(true) => l.push_str(" checked"),
        Some(false) => l.push_str(" unchecked"),
        None => {}
    }
    if node.selected {
        l.push_str(" selected");
    }
    if node.focused {
        l.push_str(" focused");
    }
    if number.is_some() && !node.enabled {
        l.push_str(" disabled");
    }
    l
}

fn shorten(s: &str, max: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= max {
        one_line
    } else {
        format!("{}…", one_line.chars().take(max).collect::<String>())
    }
}

/// The windows Claude can read or bring to the front, focused first.
pub fn windows_text(windows: &[WindowInfo]) -> String {
    let mut out = String::from("Open windows (* = focused):\n");
    for w in windows {
        let mark = if w.focused { "*" } else { " " };
        let min = if w.minimized { " minimized" } else { "" };
        out.push_str(&format!("{mark} {}{min}\n", w.label()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window() -> WindowInfo {
        WindowInfo {
            id: 7,
            pid: 1,
            title: "Setup".into(),
            app: "setup.exe".into(),
            bounds: Rect::new(100, 100, 400, 300),
            focused: true,
            minimized: false,
        }
    }

    fn button(name: &str, x: i32, enabled: bool) -> Node {
        Node {
            role: "button".into(),
            name: name.into(),
            bounds: Rect::new(x, 350, 80, 30),
            interactive: true,
            enabled,
            ..Default::default()
        }
    }

    #[test]
    fn numbers_survive_reads_and_changes_list_only_what_is_new() {
        let mut reg = Registry::default();
        let w = window();
        let first = reg.read(&w, vec![button("Back", 120, true), button("Next", 300, false)], false);
        let listing = reg.listing(&first, None);
        assert!(listing.contains("[1] button \"Back\""), "{listing}");
        assert!(listing.contains("[2] button \"Next\" disabled"), "{listing}");

        // "Next" became enabled, a checkbox appeared; "Back" keeps its number.
        let mut checkbox = button("I accept", 120, true);
        checkbox.role = "checkbox".into();
        checkbox.bounds.y = 300;
        checkbox.checked = Some(true);
        let second = reg.read(&w, vec![button("Back", 121, true), button("Next", 300, true), checkbox], false);
        let changes = reg.changes(&second);
        assert!(!changes.contains("Back"), "{changes}");
        assert!(changes.contains("[3] button \"Next\""), "{changes}");
        assert!(changes.contains("[4] checkbox \"I accept\" checked"), "{changes}");
        assert!(changes.contains("2 new or changed, 1 gone"), "{changes}");
        assert_eq!(
            reg.target(1),
            Some(Target {
                index: 0,
                point: (161, 365)
            })
        );
        assert_eq!(reg.target(3).map(|t| t.index), Some(1));
        assert_eq!(reg.target(2), None, "the disabled Next is gone");

        let third = reg.read(&w, vec![button("Back", 121, true), button("Next", 300, true)], false);
        let _ = reg.changes(&third);
        let fourth = reg.read(&w, vec![button("Back", 121, true), button("Next", 300, true)], false);
        assert!(reg.changes(&fourth).starts_with("No change"));
    }

    #[test]
    fn elements_outside_the_window_are_not_targets() {
        let mut reg = Registry::default();
        let w = window();
        // Half outside: clicked in the visible half. Fully outside: not listed.
        let read = reg.read(&w, vec![button("Half", 460, true), button("Out", 900, true)], false);
        let listing = reg.listing(&read, None);
        assert!(!listing.contains("Out"), "{listing}");
        assert_eq!(reg.target(1).map(|t| t.point), Some((480, 365)));
    }

    #[test]
    fn query_narrows_and_another_window_is_listed_whole() {
        let mut reg = Registry::default();
        let w = window();
        let read = reg.read(&w, vec![button("Save", 120, true), button("Cancel", 300, true)], false);
        let listing = reg.listing(&read, Some("sav"));
        assert!(listing.contains("Save") && !listing.contains("Cancel"), "{listing}");

        let mut other = window();
        other.id = 8;
        other.title = "Done".into();
        let read = reg.read(&other, vec![button("Finish", 120, true)], false);
        let changes = reg.changes(&read);
        assert!(changes.starts_with("The focused window is now \"Done\""), "{changes}");
        assert!(changes.contains("Finish"), "{changes}");
    }

    #[test]
    fn picks_windows_by_title_app_or_focus() {
        let mut a = window();
        a.focused = false;
        let mut b = window();
        b.id = 2;
        b.title = "Book1 - Excel".into();
        b.app = "EXCEL.EXE".into();
        b.focused = true;
        let all = [a, b];
        assert_eq!(pick_window(&all, None).unwrap().id, 2);
        assert_eq!(pick_window(&all, Some("setup")).unwrap().id, 7);
        assert_eq!(pick_window(&all, Some("excel")).unwrap().id, 2);
        assert!(pick_window(&all, Some("word")).is_none());
    }
}
