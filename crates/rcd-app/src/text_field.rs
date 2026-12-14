//! A full-featured GPUI text field: platform IME (dead keys, accents, emoji), pixel-accurate
//! mouse cursor positioning, drag selection, double-click word selection, triple-click line
//! selection, Select All, Copy/Cut/Paste, Undo/Redo, word-level navigation/deletion, and
//! multi-line wrapping with Shift+Enter newlines.

use std::ops::Range;

use gpui::{
    actions, div, fill, point, prelude::*, px, size, App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, KeyBinding, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, SharedString, Size, Style, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, WrappedLine,
};

use crate::theme::{self, color};

actions!(
    text_field,
    [
        Backspace,
        Delete,
        DeleteWordBack,
        DeleteToLineStart,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        Home,
        End,
        SelectHome,
        SelectEnd,
        DocStart,
        DocEnd,
        SelectDocStart,
        SelectDocEnd,
        SelectAll,
        Submit,
        Newline,
        Paste,
        Copy,
        Cut,
        Undo,
        Redo,
    ]
);

const CONTEXT: &str = "TextField";
const UNDO_LIMIT: usize = 100;

pub fn bind_keys(cx: &mut App) {
    let mut bindings = vec![
        KeyBinding::new("backspace", Backspace, Some(CONTEXT)),
        KeyBinding::new("delete", Delete, Some(CONTEXT)),
        KeyBinding::new("left", Left, Some(CONTEXT)),
        KeyBinding::new("right", Right, Some(CONTEXT)),
        KeyBinding::new("up", Up, Some(CONTEXT)),
        KeyBinding::new("down", Down, Some(CONTEXT)),
        KeyBinding::new("shift-left", SelectLeft, Some(CONTEXT)),
        KeyBinding::new("shift-right", SelectRight, Some(CONTEXT)),
        KeyBinding::new("shift-up", SelectUp, Some(CONTEXT)),
        KeyBinding::new("shift-down", SelectDown, Some(CONTEXT)),
        KeyBinding::new("home", Home, Some(CONTEXT)),
        KeyBinding::new("end", End, Some(CONTEXT)),
        KeyBinding::new("shift-home", SelectHome, Some(CONTEXT)),
        KeyBinding::new("shift-end", SelectEnd, Some(CONTEXT)),
        KeyBinding::new("enter", Submit, Some(CONTEXT)),
        KeyBinding::new("shift-enter", Newline, Some(CONTEXT)),
        // Common clipboard & editing bindings across platforms
        KeyBinding::new("cmd-a", SelectAll, Some(CONTEXT)),
        KeyBinding::new("ctrl-a", SelectAll, Some(CONTEXT)),
        KeyBinding::new("cmd-c", Copy, Some(CONTEXT)),
        KeyBinding::new("ctrl-c", Copy, Some(CONTEXT)),
        KeyBinding::new("cmd-x", Cut, Some(CONTEXT)),
        KeyBinding::new("ctrl-x", Cut, Some(CONTEXT)),
        KeyBinding::new("cmd-v", Paste, Some(CONTEXT)),
        KeyBinding::new("ctrl-v", Paste, Some(CONTEXT)),
        KeyBinding::new("cmd-z", Undo, Some(CONTEXT)),
        KeyBinding::new("ctrl-z", Undo, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-z", Redo, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-z", Redo, Some(CONTEXT)),
        KeyBinding::new("ctrl-y", Redo, Some(CONTEXT)),
    ];
    if cfg!(target_os = "macos") {
        bindings.extend([
            KeyBinding::new("alt-left", WordLeft, Some(CONTEXT)),
            KeyBinding::new("alt-right", WordRight, Some(CONTEXT)),
            KeyBinding::new("alt-shift-left", SelectWordLeft, Some(CONTEXT)),
            KeyBinding::new("alt-shift-right", SelectWordRight, Some(CONTEXT)),
            KeyBinding::new("alt-backspace", DeleteWordBack, Some(CONTEXT)),
            KeyBinding::new("cmd-backspace", DeleteToLineStart, Some(CONTEXT)),
            KeyBinding::new("cmd-left", Home, Some(CONTEXT)),
            KeyBinding::new("cmd-right", End, Some(CONTEXT)),
            KeyBinding::new("cmd-shift-left", SelectHome, Some(CONTEXT)),
            KeyBinding::new("cmd-shift-right", SelectEnd, Some(CONTEXT)),
            KeyBinding::new("cmd-up", DocStart, Some(CONTEXT)),
            KeyBinding::new("cmd-down", DocEnd, Some(CONTEXT)),
            KeyBinding::new("cmd-shift-up", SelectDocStart, Some(CONTEXT)),
            KeyBinding::new("cmd-shift-down", SelectDocEnd, Some(CONTEXT)),
        ]);
    } else {
        bindings.extend([
            KeyBinding::new("ctrl-left", WordLeft, Some(CONTEXT)),
            KeyBinding::new("ctrl-right", WordRight, Some(CONTEXT)),
            KeyBinding::new("ctrl-shift-left", SelectWordLeft, Some(CONTEXT)),
            KeyBinding::new("ctrl-shift-right", SelectWordRight, Some(CONTEXT)),
            KeyBinding::new("ctrl-backspace", DeleteWordBack, Some(CONTEXT)),
            KeyBinding::new("ctrl-home", DocStart, Some(CONTEXT)),
            KeyBinding::new("ctrl-end", DocEnd, Some(CONTEXT)),
            KeyBinding::new("ctrl-shift-home", SelectDocStart, Some(CONTEXT)),
            KeyBinding::new("ctrl-shift-end", SelectDocEnd, Some(CONTEXT)),
        ]);
    }
    cx.bind_keys(bindings);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextFieldEvent {
    Submit,
    Changed,
    HistoryPrev,
    HistoryNext,
    /// Paste with an image and no text on the clipboard, in a field that takes images.
    PasteImage(gpui::Image),
}

#[derive(Clone)]
struct Snapshot {
    content: String,
    selected: Range<usize>,
    reversed: bool,
}

#[derive(Clone, Default)]
struct CachedLayout {
    lines: Vec<WrappedLine>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    scroll_x: Pixels,
}

pub struct TextField {
    focus: FocusHandle,
    content: String,
    /// Selected byte range (`start..end`, always `start <= end`). Empty range = caret only.
    selected: Range<usize>,
    /// True when the active cursor end is `selected.start` rather than `selected.end`.
    reversed: bool,
    /// Text being composed by the platform input method (shown underlined).
    marked: Option<Range<usize>>,
    placeholder: SharedString,
    multiline: bool,
    mono: bool,
    /// Shows `*` instead of the text and refuses copy and cut (API keys).
    masked: bool,
    /// Pasting an image emits `PasteImage` (the composer attaches it).
    accepts_images: bool,
    /// When set, typed and pasted characters it rejects are dropped (the ID field: digits).
    accept: Option<fn(char) -> bool>,
    /// Horizontal scroll offset for single-line fields.
    scroll_x: Pixels,
    /// Layout captured during the most recent paint, used for mouse hit-testing & vertical motion.
    layout: Option<CachedLayout>,
    is_selecting: bool,
    /// Selection anchor range used when dragging after double- or triple-click.
    drag_anchor: Option<Range<usize>>,
    drag_granularity: u8,
    undo_stack: Vec<Snapshot>,
    redo_stack: Vec<Snapshot>,
}

impl EventEmitter<TextFieldEvent> for TextField {}

impl Focusable for TextField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TextField {
    pub fn new(placeholder: impl Into<SharedString>, multiline: bool, cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            content: String::new(),
            selected: 0..0,
            reversed: false,
            marked: None,
            placeholder: placeholder.into(),
            multiline,
            mono: false,
            masked: false,
            accepts_images: false,
            accept: None,
            scroll_x: Pixels::ZERO,
            layout: None,
            is_selecting: false,
            drag_anchor: None,
            drag_granularity: 1,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }

    pub fn accepts_images(mut self) -> Self {
        self.accepts_images = true;
        self
    }

    /// Keeps only the characters `accept` allows from what is typed or pasted.
    pub fn only(mut self, accept: fn(char) -> bool) -> Self {
        self.accept = Some(accept);
        self
    }

    pub fn masked(mut self) -> Self {
        self.masked = true;
        self
    }

    /// The text as painted. Masked, every character becomes as many `*` as its UTF-8 bytes,
    /// so byte offsets (caret, selection, hit-testing) mean the same in both strings.
    fn shown(&self) -> SharedString {
        if self.masked {
            self.content.chars().map(|c| "*".repeat(c.len_utf8())).collect::<String>().into()
        } else {
            self.content.clone().into()
        }
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.content = text.into();
        let len = self.content.len();
        self.selected = len..len;
        self.reversed = false;
        self.marked = None;
        self.scroll_x = Pixels::ZERO;
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.emit(TextFieldEvent::Changed);
        cx.notify();
    }

    pub fn select_all_text(&mut self, cx: &mut Context<Self>) {
        self.selected = 0..self.content.len();
        self.reversed = false;
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window) {
        window.focus(&self.focus);
    }

    fn cursor_offset(&self) -> usize {
        if self.reversed {
            self.selected.start
        } else {
            self.selected.end
        }
    }

    fn anchor_offset(&self) -> usize {
        if self.reversed {
            self.selected.end
        } else {
            self.selected.start
        }
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(Snapshot {
            content: self.content.clone(),
            selected: self.selected.clone(),
            reversed: self.reversed,
        });
        if self.undo_stack.len() > UNDO_LIMIT {
            self.undo_stack.remove(0);
        }
        self.redo_stack.clear();
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = clamp_boundary(&self.content, offset);
        self.selected = offset..offset;
        self.reversed = false;
        self.marked = None;
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = clamp_boundary(&self.content, offset);
        let anchor = self.anchor_offset();
        if offset < anchor {
            self.selected = offset..anchor;
            self.reversed = true;
        } else {
            self.selected = anchor..offset;
            self.reversed = false;
        }
        cx.notify();
    }

    fn replace_range_internal(&mut self, range: Range<usize>, text: &str, record_undo: bool, cx: &mut Context<Self>) {
        let start = clamp_boundary(&self.content, range.start);
        let end = clamp_boundary(&self.content, range.end).max(start);
        let mut normalized = if self.multiline {
            text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            text.replace("\r\n", " ").replace(['\r', '\n'], " ")
        };
        if let Some(accept) = self.accept {
            normalized.retain(accept);
            // A rejected key press changes nothing, not even the selection it would replace.
            if !text.is_empty() && normalized.is_empty() {
                return;
            }
        }
        if start == end && normalized.is_empty() {
            return;
        }
        if record_undo {
            self.push_undo();
        }
        self.content.replace_range(start..end, &normalized);
        let caret = start + normalized.len();
        self.selected = caret..caret;
        self.reversed = false;
        self.marked = None;
        cx.emit(TextFieldEvent::Changed);
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // Actions

    fn backspace(&mut self, _: &Backspace, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected.is_empty() {
            self.replace_range_internal(self.selected.clone(), "", true, cx);
        } else {
            let cursor = self.cursor_offset();
            if cursor > 0 {
                let start = prev_char_boundary(&self.content, cursor);
                self.replace_range_internal(start..cursor, "", true, cx);
            }
        }
    }

    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected.is_empty() {
            self.replace_range_internal(self.selected.clone(), "", true, cx);
        } else {
            let cursor = self.cursor_offset();
            if cursor < self.content.len() {
                let end = next_char_boundary(&self.content, cursor);
                self.replace_range_internal(cursor..end, "", true, cx);
            }
        }
    }

    fn delete_word_back(&mut self, _: &DeleteWordBack, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected.is_empty() {
            self.replace_range_internal(self.selected.clone(), "", true, cx);
        } else {
            let cursor = self.cursor_offset();
            let start = prev_word_boundary(&self.content, cursor);
            self.replace_range_internal(start..cursor, "", true, cx);
        }
    }

    fn delete_to_line_start(&mut self, _: &DeleteToLineStart, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected.is_empty() {
            self.replace_range_internal(self.selected.clone(), "", true, cx);
        } else {
            let cursor = self.cursor_offset();
            let start = line_start(&self.content, cursor);
            self.replace_range_internal(start..cursor, "", true, cx);
        }
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            self.move_to(prev_char_boundary(&self.content, self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            self.move_to(next_char_boundary(&self.content, self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected.end, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(prev_char_boundary(&self.content, self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(next_char_boundary(&self.content, self.cursor_offset()), cx);
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        let from = if self.selected.is_empty() {
            self.cursor_offset()
        } else {
            self.selected.start
        };
        self.move_to(prev_word_boundary(&self.content, from), cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        let from = if self.selected.is_empty() {
            self.cursor_offset()
        } else {
            self.selected.end
        };
        self.move_to(next_word_boundary(&self.content, from), cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(prev_word_boundary(&self.content, self.cursor_offset()), cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(next_word_boundary(&self.content, self.cursor_offset()), cx);
    }

    fn vertical_target(&self, up: bool) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        if layout.lines.is_empty() {
            return None;
        }
        let cursor = self.cursor_offset();
        let pt = point_for_index(&layout.lines, layout.bounds, layout.line_height, cursor, layout.scroll_x);
        let lh = layout.line_height;
        if up {
            if pt.y <= layout.bounds.top() + lh * 0.5 {
                return None;
            }
            let target = point(pt.x, pt.y - lh * 0.5);
            Some(index_for_point(
                &layout.lines,
                self.content.len(),
                layout.bounds,
                lh,
                target,
                layout.scroll_x,
            ))
        } else {
            let total_h: Pixels = layout.lines.iter().fold(Pixels::ZERO, |acc, l| acc + l.size(lh).height);
            if pt.y + lh * 1.5 > layout.bounds.top() + total_h {
                return None;
            }
            let target = point(pt.x, pt.y + lh * 1.5);
            Some(index_for_point(
                &layout.lines,
                self.content.len(),
                layout.bounds,
                lh,
                target,
                layout.scroll_x,
            ))
        }
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        if !self.multiline {
            cx.emit(TextFieldEvent::HistoryPrev);
            return;
        }
        if let Some(target) = self.vertical_target(true) {
            self.move_to(target, cx);
        } else if self.selected.is_empty() && !self.content[..self.cursor_offset()].contains('\n') {
            cx.emit(TextFieldEvent::HistoryPrev);
        } else {
            self.move_to(0, cx);
        }
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if !self.multiline {
            cx.emit(TextFieldEvent::HistoryNext);
            return;
        }
        if let Some(target) = self.vertical_target(false) {
            self.move_to(target, cx);
        } else if self.selected.is_empty() && !self.content[self.cursor_offset()..].contains('\n') {
            cx.emit(TextFieldEvent::HistoryNext);
        } else {
            self.move_to(self.content.len(), cx);
        }
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        let target = self.vertical_target(true).unwrap_or(0);
        self.select_to(target, cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        let target = self.vertical_target(false).unwrap_or(self.content.len());
        self.select_to(target, cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(line_start(&self.content, self.cursor_offset()), cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(line_end(&self.content, self.cursor_offset()), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(line_start(&self.content, self.cursor_offset()), cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(line_end(&self.content, self.cursor_offset()), cx);
    }

    fn doc_start(&mut self, _: &DocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn doc_end(&mut self, _: &DocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_doc_start(&mut self, _: &SelectDocStart, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_doc_end(&mut self, _: &SelectDocEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.select_all_text(cx);
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextFieldEvent::Submit);
    }

    fn newline(&mut self, _: &Newline, _: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.replace_range_internal(self.selected.clone(), "\n", true, cx);
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else { return };
        if let Some(text) = item.text() {
            self.replace_range_internal(self.selected.clone(), &text, true, cx);
            return;
        }
        if !self.accepts_images {
            return;
        }
        let image = item.entries().iter().find_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(image.clone()),
            _ => None,
        });
        if let Some(image) = image {
            cx.emit(TextFieldEvent::PasteImage(image));
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected.is_empty() && !self.masked {
            cx.write_to_clipboard(ClipboardItem::new_string(self.content[self.selected.clone()].to_string()));
        }
    }

    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected.is_empty() && !self.masked {
            cx.write_to_clipboard(ClipboardItem::new_string(self.content[self.selected.clone()].to_string()));
            self.replace_range_internal(self.selected.clone(), "", true, cx);
        }
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(prev) = self.undo_stack.pop() {
            self.redo_stack.push(Snapshot {
                content: self.content.clone(),
                selected: self.selected.clone(),
                reversed: self.reversed,
            });
            self.content = prev.content;
            self.selected = prev.selected;
            self.reversed = prev.reversed;
            self.marked = None;
            cx.emit(TextFieldEvent::Changed);
            cx.notify();
        }
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(next) = self.redo_stack.pop() {
            self.undo_stack.push(Snapshot {
                content: self.content.clone(),
                selected: self.selected.clone(),
                reversed: self.reversed,
            });
            self.content = next.content;
            self.selected = next.selected;
            self.reversed = next.reversed;
            self.marked = None;
            cx.emit(TextFieldEvent::Changed);
            cx.notify();
        }
    }

    // ---------------------------------------------------------------------------------------
    // Mouse selection

    fn index_for_mouse_position(&self, pos: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let Some(layout) = &self.layout else {
            return self.content.len();
        };
        index_for_point(
            &layout.lines,
            self.content.len(),
            layout.bounds,
            layout.line_height,
            pos,
            layout.scroll_x,
        )
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus);
        let ix = self.index_for_mouse_position(event.position);
        self.is_selecting = true;
        self.marked = None;

        match event.click_count {
            0 | 1 => {
                self.drag_granularity = 1;
                self.drag_anchor = None;
                if event.modifiers.shift {
                    self.select_to(ix, cx);
                } else {
                    self.move_to(ix, cx);
                }
            }
            2 => {
                let range = word_range_at(&self.content, ix);
                self.drag_granularity = 2;
                self.drag_anchor = Some(range.clone());
                self.selected = range;
                self.reversed = false;
                cx.notify();
            }
            _ => {
                let range = if self.multiline {
                    line_range_at(&self.content, ix)
                } else {
                    0..self.content.len()
                };
                self.drag_granularity = 3;
                self.drag_anchor = Some(range.clone());
                self.selected = range;
                self.reversed = false;
                cx.notify();
            }
        }
        cx.stop_propagation();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.is_selecting {
            return;
        }
        let ix = self.index_for_mouse_position(event.position);
        match self.drag_granularity {
            2 => {
                if let Some(anchor) = &self.drag_anchor {
                    let word = word_range_at(&self.content, ix);
                    let start = anchor.start.min(word.start);
                    let end = anchor.end.max(word.end);
                    self.reversed = word.start < anchor.start;
                    self.selected = start..end;
                    cx.notify();
                }
            }
            3 => {
                if let Some(anchor) = &self.drag_anchor {
                    let line = if self.multiline {
                        line_range_at(&self.content, ix)
                    } else {
                        0..self.content.len()
                    };
                    let start = anchor.start.min(line.start);
                    let end = anchor.end.max(line.end);
                    self.reversed = line.start < anchor.start;
                    self.selected = start..end;
                    cx.notify();
                }
            }
            _ => self.select_to(ix, cx),
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
        self.drag_anchor = None;
        self.drag_granularity = 1;
    }

    // ---------------------------------------------------------------------------------------
    // UTF-16 helpers for IME

    fn to_utf16(&self, offset: usize) -> usize {
        self.content[..clamp_boundary(&self.content, offset)].encode_utf16().count()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        for (i, c) in self.content.char_indices() {
            if utf16 >= offset {
                return i;
            }
            utf16 += c.len_utf16();
        }
        self.content.len()
    }

    fn range_to_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.to_utf16(r.start)..self.to_utf16(r.end)
    }

    fn range_from_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(r.start)..self.offset_from_utf16(r.end)
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range);
        actual.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected),
            reversed: self.reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|r| self.range_to_utf16(r))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        let range = range
            .map(|r| self.range_from_utf16(&r))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selected.clone());
        self.replace_range_internal(range, text, true, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        new_selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range
            .map(|r| self.range_from_utf16(&r))
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selected.clone());
        let start = clamp_boundary(&self.content, range.start);
        let end = clamp_boundary(&self.content, range.end).max(start);
        self.content.replace_range(start..end, text);
        self.marked = (!text.is_empty()).then(|| start..start + text.len());
        self.selected = new_selected
            .as_ref()
            .map(|r| {
                let s = start + offset_from_utf16_in(text, r.start);
                let e = start + offset_from_utf16_in(text, r.end);
                s..e
            })
            .unwrap_or_else(|| start + text.len()..start + text.len());
        self.reversed = false;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        let p0 = point_for_index(&layout.lines, layout.bounds, layout.line_height, range.start, layout.scroll_x);
        let p1 = point_for_index(&layout.lines, layout.bounds, layout.line_height, range.end, layout.scroll_x);
        Some(Bounds::from_corners(
            p0,
            point(
                p1.x.max(p0.x + px(2.)),
                (p1.y + layout.line_height).min(bounds.bottom().max(p0.y + layout.line_height)),
            ),
        ))
    }

    fn character_index_for_point(&mut self, pt: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        let layout = self.layout.as_ref()?;
        if !layout.bounds.contains(&pt) {
            return None;
        }
        let ix = index_for_point(
            &layout.lines,
            self.content.len(),
            layout.bounds,
            layout.line_height,
            pt,
            layout.scroll_x,
        );
        Some(self.to_utf16(ix))
    }
}

// -------------------------------------------------------------------------------------------
// Custom GPUI Element for crisp caret, selection highlights, and wrapped text

struct TextFieldElement {
    field: Entity<TextField>,
}

struct FieldLayoutState {
    line_height: Pixels,
}

struct FieldPrepaintState {
    lines: Vec<WrappedLine>,
    line_height: Pixels,
    scroll_x: Pixels,
    selections: Vec<PaintQuad>,
    caret: Option<PaintQuad>,
}

impl IntoElement for TextFieldElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextFieldElement {
    type RequestLayoutState = FieldLayoutState;
    type PrepaintState = FieldPrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let field = self.field.read(cx);
        let multiline = field.multiline;
        let is_placeholder = field.content.is_empty();
        let display_text: SharedString = if is_placeholder { field.placeholder.clone() } else { field.shown() };
        let marked = if is_placeholder { None } else { field.marked.clone() };
        let text_style = window.text_style();
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let line_height = text_style.line_height.to_pixels(font_size.into(), window.rem_size());

        let base_color = if is_placeholder { color(theme::DIM) } else { text_style.color };
        let runs = build_runs(&display_text, text_style.font(), base_color, marked.as_ref());

        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();

        let layout_id = window.request_measured_layout(style, move |known, available, window, _| {
            let wrap_width = if multiline {
                known.width.or(match available.width {
                    gpui::AvailableSpace::Definite(w) => Some(w.max(px(1.))),
                    _ => None,
                })
            } else {
                None
            };
            let lines: Vec<WrappedLine> = window
                .text_system()
                .shape_text(display_text.clone(), font_size, &runs, wrap_width, None)
                .map(|v| v.into_iter().collect())
                .unwrap_or_default();
            let mut height = Pixels::ZERO;
            for l in &lines {
                height += l.size(line_height).height;
            }
            height = height.max(line_height);
            let width = known
                .width
                .or(match available.width {
                    gpui::AvailableSpace::Definite(w) => Some(w),
                    _ => None,
                })
                .unwrap_or(px(100.));
            Size { width, height }
        });

        (layout_id, FieldLayoutState { line_height })
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        // Re-shape if the measure callback ran lazily after request_layout (GPUI measures during layout phase).
        let field = self.field.read(cx);
        let multiline = field.multiline;
        let is_placeholder = field.content.is_empty();
        let selected = field.selected.clone();
        let cursor = field.cursor_offset();
        let focused = field.focus.is_focused(window);
        let mut scroll_x = field.scroll_x;

        let display_text: SharedString = if is_placeholder { field.placeholder.clone() } else { field.shown() };
        let marked = if is_placeholder { None } else { field.marked.clone() };
        let text_style = window.text_style();
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let line_height = state.line_height;
        let base_color = if is_placeholder { color(theme::DIM) } else { text_style.color };
        let runs = build_runs(&display_text, text_style.font(), base_color, marked.as_ref());
        let wrap_width = if multiline { Some(bounds.size.width.max(px(1.))) } else { None };

        let lines: Vec<WrappedLine> = window
            .text_system()
            .shape_text(display_text, font_size, &runs, wrap_width, None)
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();

        // Keep caret visible inside single-line fields via horizontal scroll.
        if !multiline && !is_placeholder {
            let caret_raw_x = point_for_index(&lines, bounds, line_height, cursor, Pixels::ZERO).x - bounds.left();
            let view_w = (bounds.size.width - px(4.)).max(px(1.));
            if caret_raw_x < scroll_x {
                scroll_x = (caret_raw_x - px(8.)).max(Pixels::ZERO);
            } else if caret_raw_x > scroll_x + view_w {
                scroll_x = caret_raw_x - view_w;
            }
            if lines.first().is_none_or(|l| l.width() <= view_w) {
                scroll_x = Pixels::ZERO;
            }
        } else {
            scroll_x = Pixels::ZERO;
        }

        let selections = if !is_placeholder && !selected.is_empty() {
            let sel_color = color(theme::SELECTION_BG).opacity(if focused { 0.85 } else { 0.45 });
            selection_rects(&lines, bounds, line_height, selected, scroll_x)
                .into_iter()
                .map(|r| fill(r, sel_color))
                .collect()
        } else {
            Vec::new()
        };

        let caret = if focused && (is_placeholder || field.selected.is_empty()) {
            let pt = if is_placeholder {
                bounds.origin
            } else {
                point_for_index(&lines, bounds, line_height, cursor, scroll_x)
            };
            Some(fill(
                Bounds::new(point(pt.x, pt.y + px(1.)), size(px(2.), (line_height - px(2.)).max(px(10.)))),
                color(theme::ACCENT),
            ))
        } else {
            None
        };

        FieldPrepaintState {
            lines,
            line_height,
            scroll_x,
            selections,
            caret,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.field.read(cx).focus.clone();
        window.handle_input(&focus, ElementInputHandler::new(bounds, self.field.clone()), cx);

        let line_height = prepaint.line_height;
        let scroll_x = prepaint.scroll_x;
        let selections = std::mem::take(&mut prepaint.selections);
        let caret = prepaint.caret.take();
        let lines = std::mem::take(&mut prepaint.lines);

        // Clipped to the field's width: a single-line field scrolls its text sideways, and what
        // scrolled out (a long masked key, say) must not be drawn over whatever is beside the field.
        // A few pixels of slack above and below keep glyphs that overhang the line box.
        let clip = Bounds::new(
            point(bounds.left(), bounds.top() - px(4.)),
            size(bounds.size.width, bounds.size.height + px(8.)),
        );
        window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
            window.paint_layer(bounds, |window| {
                for quad in selections {
                    window.paint_quad(quad);
                }
                let mut y = bounds.top();
                for line in &lines {
                    let origin = point(bounds.left() - scroll_x, y);
                    let _ = line.paint(origin, line_height, TextAlign::Left, Some(bounds), window, cx);
                    y += line.size(line_height).height;
                }
                if let Some(caret_quad) = caret {
                    window.paint_quad(caret_quad);
                }
            })
        });

        self.field.update(cx, |field, _| {
            field.scroll_x = scroll_x;
            field.layout = Some(CachedLayout {
                lines,
                bounds,
                line_height,
                scroll_x,
            });
        });
    }
}

impl Render for TextField {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(("text-field", cx.entity_id().as_u64() as usize))
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_back))
            .on_action(cx.listener(Self::delete_to_line_start))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::select_doc_start))
            .on_action(cx.listener(Self::select_doc_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .w_full()
            .cursor(CursorStyle::IBeam)
            .text_color(color(theme::TEXT))
            .when(self.mono, |d| d.font_family(theme::code_family()))
            .child(TextFieldElement { field: cx.entity() })
    }
}

// -------------------------------------------------------------------------------------------
// Shared text geometry & word/line boundary helpers (reused by SelectableText & Editor)

fn build_runs(text: &str, font: gpui::Font, text_color: gpui::Hsla, marked: Option<&Range<usize>>) -> Vec<TextRun> {
    let base = TextRun {
        len: text.len(),
        font,
        color: text_color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let Some(m) = marked else {
        return vec![base];
    };
    let start = clamp_boundary(text, m.start);
    let end = clamp_boundary(text, m.end).max(start);
    if start == end {
        return vec![base];
    }
    let mut runs = Vec::with_capacity(3);
    if start > 0 {
        runs.push(TextRun {
            len: start,
            ..base.clone()
        });
    }
    runs.push(TextRun {
        len: end - start,
        underline: Some(UnderlineStyle {
            thickness: px(1.),
            color: Some(text_color),
            wavy: false,
        }),
        ..base.clone()
    });
    if end < text.len() {
        runs.push(TextRun {
            len: text.len() - end,
            ..base
        });
    }
    runs
}

pub(crate) fn clamp_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

pub(crate) fn prev_char_boundary(text: &str, at: usize) -> usize {
    let at = clamp_boundary(text, at);
    text[..at].char_indices().next_back().map_or(0, |(i, _)| i)
}

pub(crate) fn next_char_boundary(text: &str, at: usize) -> usize {
    let at = clamp_boundary(text, at);
    text[at..].chars().next().map_or(at, |c| at + c.len_utf8())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Punct,
}

fn char_class(c: char) -> CharClass {
    if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else if c.is_whitespace() {
        CharClass::Space
    } else {
        CharClass::Punct
    }
}

/// Word range for double-click selection at byte `offset`.
pub(crate) fn word_range_at(text: &str, offset: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let mut at = clamp_boundary(text, offset);
    if at == text.len() {
        at = prev_char_boundary(text, at);
    }
    let Some(ch) = text[at..].chars().next() else {
        return at..at;
    };
    if ch == '\n' {
        return at..at + 1;
    }
    let cls = char_class(ch);
    let mut start = at;
    for (i, c) in text[..at].char_indices().rev() {
        if c == '\n' || char_class(c) != cls {
            break;
        }
        start = i;
    }
    let mut end = at + ch.len_utf8();
    for (rel, c) in text[end..].char_indices() {
        if c == '\n' || char_class(c) != cls {
            break;
        }
        end = at + ch.len_utf8() + rel + c.len_utf8();
    }
    start..end
}

pub(crate) fn line_start(text: &str, offset: usize) -> usize {
    let at = clamp_boundary(text, offset);
    text[..at].rfind('\n').map_or(0, |i| i + 1)
}

pub(crate) fn line_end(text: &str, offset: usize) -> usize {
    let at = clamp_boundary(text, offset);
    text[at..].find('\n').map_or(text.len(), |i| at + i)
}

pub(crate) fn line_range_at(text: &str, offset: usize) -> Range<usize> {
    let start = line_start(text, offset);
    let mut end = line_end(text, offset);
    if end < text.len() && text.as_bytes()[end] == b'\n' {
        end += 1;
    }
    start..end
}

pub(crate) fn prev_word_boundary(text: &str, offset: usize) -> usize {
    let mut at = clamp_boundary(text, offset);
    // Skip trailing whitespace / newlines first.
    while at > 0 {
        let prev = prev_char_boundary(text, at);
        let c = text[prev..at].chars().next().unwrap();
        if !c.is_whitespace() {
            break;
        }
        at = prev;
        if c == '\n' {
            return at;
        }
    }
    if at == 0 {
        return 0;
    }
    let first = prev_char_boundary(text, at);
    let cls = char_class(text[first..at].chars().next().unwrap());
    at = first;
    while at > 0 {
        let prev = prev_char_boundary(text, at);
        let c = text[prev..at].chars().next().unwrap();
        if char_class(c) != cls {
            break;
        }
        at = prev;
    }
    at
}

pub(crate) fn next_word_boundary(text: &str, offset: usize) -> usize {
    let mut at = clamp_boundary(text, offset);
    if at >= text.len() {
        return text.len();
    }
    let first_c = text[at..].chars().next().unwrap();
    let cls = char_class(first_c);
    while at < text.len() {
        let c = text[at..].chars().next().unwrap();
        if char_class(c) != cls {
            break;
        }
        at += c.len_utf8();
        if c == '\n' {
            return at;
        }
    }
    // Skip following horizontal spaces if we just crossed a word.
    if cls != CharClass::Space {
        while at < text.len() {
            let c = text[at..].chars().next().unwrap();
            if !c.is_whitespace() || c == '\n' {
                break;
            }
            at += c.len_utf8();
        }
    }
    at
}

fn offset_from_utf16_in(text: &str, utf16_target: usize) -> usize {
    let mut count = 0;
    for (i, c) in text.char_indices() {
        if count >= utf16_target {
            return i;
        }
        count += c.len_utf16();
    }
    text.len()
}

pub(crate) fn index_for_point(
    lines: &[WrappedLine],
    text_len: usize,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    pos: Point<Pixels>,
    scroll_x: Pixels,
) -> usize {
    if pos.y < bounds.top() {
        return 0;
    }
    let mut y = bounds.top();
    let mut line_start_ix = 0;
    for line in lines {
        let h = line.size(line_height).height;
        if pos.y <= y + h {
            let local = point(pos.x - bounds.left() + scroll_x, (pos.y - y).max(Pixels::ZERO));
            let in_line = match line.closest_index_for_position(local, line_height) {
                Ok(i) | Err(i) => i,
            };
            return (line_start_ix + in_line).min(text_len);
        }
        y += h;
        line_start_ix += line.len() + 1;
    }
    text_len
}

pub(crate) fn point_for_index(
    lines: &[WrappedLine],
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    index: usize,
    scroll_x: Pixels,
) -> Point<Pixels> {
    let mut y = bounds.top();
    let mut line_start_ix = 0;
    for line in lines {
        let line_end_ix = line_start_ix + line.len();
        if index <= line_end_ix {
            let local = line.position_for_index(index - line_start_ix, line_height).unwrap_or_default();
            return point(bounds.left() - scroll_x + local.x, y + local.y);
        }
        y += line.size(line_height).height;
        line_start_ix = line_end_ix + 1;
    }
    point(bounds.left() - scroll_x, y)
}

/// Computes visual selection highlight rectangles across hard and soft-wrapped lines.
pub(crate) fn selection_rects(
    lines: &[WrappedLine],
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    range: Range<usize>,
    scroll_x: Pixels,
) -> Vec<Bounds<Pixels>> {
    if range.start >= range.end {
        return Vec::new();
    }
    let mut rects = Vec::new();
    let mut y = bounds.top();
    let mut line_start_ix = 0;
    for line in lines {
        let line_len = line.len();
        let line_end_ix = line_start_ix + line_len;
        let line_with_nl_end = line_end_ix + 1;

        if range.end > line_start_ix && range.start < line_with_nl_end {
            // Collect visual sub-line byte ranges from wrap boundaries.
            let mut sub_start = 0usize;
            let mut sub_ranges: Vec<Range<usize>> = Vec::with_capacity(line.wrap_boundaries().len() + 1);
            for b in line.wrap_boundaries() {
                let run = &line.runs()[b.run_ix];
                let idx = run.glyphs[b.glyph_ix].index;
                sub_ranges.push(sub_start..idx);
                sub_start = idx;
            }
            sub_ranges.push(sub_start..line_len);

            let num_subs = sub_ranges.len();
            for (sub_ix, sub) in sub_ranges.into_iter().enumerate() {
                let abs_start = line_start_ix + sub.start;
                let abs_end = line_start_ix + sub.end;
                let is_last_sub = sub_ix + 1 == num_subs;
                let covers_nl = is_last_sub && range.end > line_end_ix && range.start <= line_end_ix;
                if range.end <= abs_start || (range.start >= abs_end && !covers_nl) {
                    continue;
                }
                let sel_s = range.start.max(abs_start) - line_start_ix;
                let sel_e = range.end.min(abs_end) - line_start_ix;
                let sub_y = y + line_height * sub_ix as f32;
                let x0 = x_within_subline(line, sub.start, sel_s);
                let mut x1 = x_within_subline(line, sub.start, sel_e);
                if covers_nl {
                    // Visually show the selected newline (or empty line) with a slight overhang.
                    x1 = (x1 + px(6.)).max(x0 + px(6.));
                }
                if x1 > x0 {
                    rects.push(Bounds::from_corners(
                        point(bounds.left() - scroll_x + x0, sub_y),
                        point(bounds.left() - scroll_x + x1, sub_y + line_height),
                    ));
                }
            }
        }
        y += line.size(line_height).height;
        line_start_ix = line_with_nl_end;
    }
    rects
}

fn x_within_subline(line: &WrappedLine, sub_start: usize, index: usize) -> Pixels {
    let start_x = line.unwrapped_layout.x_for_index(sub_start);
    let end_x = line.unwrapped_layout.x_for_index(index);
    (end_x - start_x).max(Pixels::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_selection_and_navigation_handle_unicode_and_punctuation() {
        let s = "olá mundo_123, café!";
        assert_eq!(&s[word_range_at(s, 0)], "olá");
        assert_eq!(&s[word_range_at(s, 2)], "olá");
        assert_eq!(&s[word_range_at(s, 4)], " ");
        assert_eq!(&s[word_range_at(s, 6)], "mundo_123");
        let comma = s.find(',').unwrap();
        assert_eq!(&s[word_range_at(s, comma)], ",");
        let cafe = s.find("café").unwrap();
        assert_eq!(&s[word_range_at(s, cafe + 1)], "café");
        assert_eq!(&s[word_range_at(s, s.len())], "!");

        assert_eq!(prev_word_boundary(s, s.len()), s.len() - 1);
        assert_eq!(prev_word_boundary(s, s.len() - 1), cafe);
        assert_eq!(next_word_boundary(s, 0), 5); // past "olá "
    }

    #[test]
    fn line_boundaries_work_across_newlines() {
        let s = "primeira\nsegunda\nterceira";
        assert_eq!(line_start(s, 4), 0);
        assert_eq!(line_end(s, 4), 8);
        assert_eq!(&s[line_range_at(s, 10)], "segunda\n");
        assert_eq!(&s[line_range_at(s, s.len())], "terceira");
    }
}
