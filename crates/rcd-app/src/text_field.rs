//! A text field that goes through the platform input method, so dead keys and accents
//! (´ + a = á) work, with a cursor, paste, and Enter to submit. Shift+Enter adds a line in
//! multi-line fields. No selection yet.

use std::ops::Range;

use gpui::{
    actions, canvas, div, prelude::*, px, App, Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, EventEmitter,
    FocusHandle, Focusable, HighlightStyle, KeyBinding, Pixels, SharedString, StyledText, UTF16Selection, UnderlineStyle, Window,
};

use crate::theme::{self, color};

actions!(
    text_field,
    [Backspace, Delete, Left, Right, Home, End, Submit, Newline, Paste, Copy]
);

const CONTEXT: &str = "TextField";
const CARET: &str = "▏";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some(CONTEXT)),
        KeyBinding::new("delete", Delete, Some(CONTEXT)),
        KeyBinding::new("left", Left, Some(CONTEXT)),
        KeyBinding::new("right", Right, Some(CONTEXT)),
        KeyBinding::new("home", Home, Some(CONTEXT)),
        KeyBinding::new("end", End, Some(CONTEXT)),
        KeyBinding::new("cmd-left", Home, Some(CONTEXT)),
        KeyBinding::new("cmd-right", End, Some(CONTEXT)),
        KeyBinding::new("enter", Submit, Some(CONTEXT)),
        KeyBinding::new("shift-enter", Newline, Some(CONTEXT)),
        KeyBinding::new("cmd-v", Paste, Some(CONTEXT)),
        KeyBinding::new("ctrl-v", Paste, Some(CONTEXT)),
        KeyBinding::new("cmd-c", Copy, Some(CONTEXT)),
    ]);
}

pub enum TextFieldEvent {
    Submit,
    Changed,
}

pub struct TextField {
    focus: FocusHandle,
    content: String,
    /// Byte offset of the cursor.
    cursor: usize,
    /// Text being composed by the input method (shown underlined).
    marked: Option<Range<usize>>,
    placeholder: SharedString,
    multiline: bool,
    mono: bool,
    last_bounds: Option<Bounds<Pixels>>,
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
            cursor: 0,
            marked: None,
            placeholder: placeholder.into(),
            multiline,
            mono: false,
            last_bounds: None,
        }
    }

    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }

    pub fn text(&self) -> &str {
        &self.content
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.content = text.into();
        self.cursor = self.content.len();
        self.marked = None;
        cx.emit(TextFieldEvent::Changed);
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window) {
        window.focus(&self.focus);
    }

    fn insert(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = if self.multiline {
            text.replace("\r\n", "\n")
        } else {
            text.replace(['\r', '\n'], " ")
        };
        self.content.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.marked = None;
        cx.emit(TextFieldEvent::Changed);
        cx.notify();
    }

    fn prev_boundary(&self, at: usize) -> usize {
        self.content[..at].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self, at: usize) -> usize {
        self.content[at..].chars().next().map_or(at, |c| at + c.len_utf8())
    }

    fn backspace(&mut self, _: &Backspace, _: &mut Window, cx: &mut Context<Self>) {
        if self.cursor > 0 {
            let start = self.prev_boundary(self.cursor);
            self.content.replace_range(start..self.cursor, "");
            self.cursor = start;
            cx.emit(TextFieldEvent::Changed);
            cx.notify();
        }
    }

    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        if self.cursor < self.content.len() {
            let end = self.next_boundary(self.cursor);
            self.content.replace_range(self.cursor..end, "");
            cx.emit(TextFieldEvent::Changed);
            cx.notify();
        }
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        self.cursor = self.prev_boundary(self.cursor);
        cx.notify();
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        self.cursor = self.next_boundary(self.cursor);
        cx.notify();
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.cursor = self.content[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        cx.notify();
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.cursor = self.content[self.cursor..]
            .find('\n')
            .map_or(self.content.len(), |i| self.cursor + i);
        cx.notify();
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextFieldEvent::Submit);
    }

    fn newline(&mut self, _: &Newline, _: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.insert("\n", cx);
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.insert(&text, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.content.clone()));
    }

    fn to_utf16(&self, offset: usize) -> usize {
        self.content[..offset.min(self.content.len())].encode_utf16().count()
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
        actual.replace(self.to_utf16(range.start)..self.to_utf16(range.end));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let at = self.to_utf16(self.cursor);
        Some(UTF16Selection {
            range: at..at,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|r| self.to_utf16(r.start)..self.to_utf16(r.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked = None;
    }

    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut Context<Self>) {
        let range = range
            .map(|r| self.range_from_utf16(&r))
            .or(self.marked.clone())
            .unwrap_or(self.cursor..self.cursor);
        self.content.replace_range(range.clone(), "");
        self.cursor = range.start;
        self.insert(text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range
            .map(|r| self.range_from_utf16(&r))
            .or(self.marked.clone())
            .unwrap_or(self.cursor..self.cursor);
        self.content.replace_range(range.clone(), text);
        self.marked = (!text.is_empty()).then(|| range.start..range.start + text.len());
        self.cursor = range.start + text.len();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // The candidate window opens under the field.
        Some(self.last_bounds.unwrap_or(bounds))
    }

    fn character_index_for_point(&mut self, _: gpui::Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.is_focused(window);
        let empty = self.content.is_empty();

        // The caret is a glyph inserted at the cursor, so it follows wrapping for free.
        let (text, highlights) = if empty {
            let mut text = String::new();
            let mut highlights = Vec::new();
            if focused {
                text.push_str(CARET);
                highlights.push((
                    0..CARET.len(),
                    HighlightStyle {
                        color: Some(color(theme::ACCENT)),
                        ..Default::default()
                    },
                ));
            }
            let start = text.len();
            text.push_str(&self.placeholder);
            highlights.push((
                start..text.len(),
                HighlightStyle {
                    color: Some(color(theme::DIM)),
                    ..Default::default()
                },
            ));
            (text, highlights)
        } else {
            let mut text = self.content.clone();
            let mut highlights = Vec::new();
            if let Some(m) = &self.marked {
                highlights.push((
                    m.clone(),
                    HighlightStyle {
                        underline: Some(UnderlineStyle {
                            thickness: px(1.),
                            color: Some(color(theme::TEXT)),
                            wavy: false,
                        }),
                        ..Default::default()
                    },
                ));
            }
            if focused {
                text.insert_str(self.cursor, CARET);
                for (r, _) in highlights.iter_mut() {
                    if r.start >= self.cursor {
                        *r = r.start + CARET.len()..r.end + CARET.len();
                    }
                }
                highlights.push((
                    self.cursor..self.cursor + CARET.len(),
                    HighlightStyle {
                        color: Some(color(theme::ACCENT)),
                        ..Default::default()
                    },
                ));
                highlights.sort_by_key(|(r, _)| r.start);
            }
            (text, highlights)
        };

        let entity = cx.entity();
        let focus = self.focus.clone();
        div()
            // Unique per field: several fields can share one parent.
            .id(("text-field", cx.entity_id().as_u64() as usize))
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::copy))
            .on_click(cx.listener(|this, _, window, cx| {
                this.focus(window);
                cx.notify();
            }))
            .relative()
            .w_full()
            .cursor_text()
            .text_color(color(theme::TEXT))
            .when(self.mono, |d| d.font_family(theme::code_family()))
            .when(!self.multiline, |d| d.whitespace_nowrap().overflow_hidden())
            .child(StyledText::new(text).with_highlights(highlights))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        entity.update(cx, |this, _| this.last_bounds = Some(bounds));
                        window.handle_input(&focus, ElementInputHandler::new(bounds, entity.clone()), cx);
                    },
                )
                .absolute()
                .size_full(),
            )
    }
}
