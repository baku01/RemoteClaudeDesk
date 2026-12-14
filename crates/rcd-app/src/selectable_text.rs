//! Read-only text that supports native mouse selection (click-drag, double-click word,
//! triple-click line/block), Cmd/Ctrl+A select all, and Cmd/Ctrl+C copy — without creating
//! a GPUI entity per message so virtualized lists stay fast.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use gpui::{
    actions, div, fill, point, prelude::*, px, App, Bounds, ClipboardItem, Context, CursorStyle, DispatchPhase, Element, ElementId, Entity,
    FocusHandle, Focusable, GlobalElementId, HighlightStyle, Hitbox, HitboxBehavior, KeyBinding, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, SharedString, Size, Style, TextAlign, TextRun, TextStyle, Window, WrappedLine,
};

use crate::text_field::{clamp_boundary, index_for_point, line_range_at, selection_rects, word_range_at};
use crate::theme::{self, color};

actions!(selectable_text, [CopySelection, SelectAllBlock, ClearSelection]);

const CONTEXT: &str = "SelectableText";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-c", CopySelection, Some(CONTEXT)),
        KeyBinding::new("ctrl-c", CopySelection, Some(CONTEXT)),
        KeyBinding::new("cmd-a", SelectAllBlock, Some(CONTEXT)),
        KeyBinding::new("ctrl-a", SelectAllBlock, Some(CONTEXT)),
        KeyBinding::new("escape", ClearSelection, Some(CONTEXT)),
    ]);
}

/// Shared selection state across all read-only `SelectableText` blocks in a window.
/// Rendered as a zero-size focusable anchor inside `Workspace` so keyboard shortcuts
/// (`Cmd/Ctrl+C`, `Cmd/Ctrl+A`, `Esc`) route cleanly without colliding with `TextField`.
pub struct TextSelection {
    focus: FocusHandle,
    active_id: Option<u64>,
    text: SharedString,
    anchor: usize,
    range: Range<usize>,
    dragging: bool,
    granularity: u8,
    drag_anchor: Option<Range<usize>>,
}

impl Focusable for TextSelection {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TextSelection {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            active_id: None,
            text: SharedString::default(),
            anchor: 0,
            range: 0..0,
            dragging: false,
            granularity: 1,
            drag_anchor: None,
        }
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.active_id.is_some() || !self.range.is_empty() {
            self.active_id = None;
            self.range = 0..0;
            self.dragging = false;
            self.drag_anchor = None;
            cx.notify();
        }
    }

    pub fn selected_text(&self) -> Option<&str> {
        if self.range.is_empty() {
            return None;
        }
        let s = clamp_boundary(&self.text, self.range.start);
        let e = clamp_boundary(&self.text, self.range.end).max(s);
        (e > s).then(|| &self.text[s..e])
    }

    fn copy_action(&mut self, _: &CopySelection, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(sel) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(sel.to_string()));
        }
    }

    fn select_all_action(&mut self, _: &SelectAllBlock, _: &mut Window, cx: &mut Context<Self>) {
        if self.active_id.is_some() && !self.text.is_empty() {
            self.anchor = 0;
            self.range = 0..self.text.len();
            cx.notify();
        }
    }

    fn clear_action(&mut self, _: &ClearSelection, _: &mut Window, cx: &mut Context<Self>) {
        self.clear(cx);
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_drag(
        &mut self,
        id: u64,
        text: SharedString,
        ix: usize,
        click_count: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus);
        let same = self.active_id == Some(id);
        self.active_id = Some(id);
        self.text = text;
        let ix = clamp_boundary(&self.text, ix);
        self.dragging = true;

        match click_count {
            0 | 1 => {
                self.granularity = 1;
                self.drag_anchor = None;
                if shift && same {
                    let a = clamp_boundary(&self.text, self.anchor);
                    self.range = a.min(ix)..a.max(ix);
                } else {
                    self.anchor = ix;
                    self.range = ix..ix;
                }
            }
            2 => {
                let r = word_range_at(&self.text, ix);
                self.granularity = 2;
                self.drag_anchor = Some(r.clone());
                self.anchor = r.start;
                self.range = r;
            }
            _ => {
                let r = if self.text.contains('\n') {
                    line_range_at(&self.text, ix)
                } else {
                    0..self.text.len()
                };
                self.granularity = 3;
                self.drag_anchor = Some(r.clone());
                self.anchor = r.start;
                self.range = r;
            }
        }
        cx.notify();
    }

    fn update_drag(&mut self, id: u64, ix: usize, cx: &mut Context<Self>) {
        if !self.dragging || self.active_id != Some(id) {
            return;
        }
        let ix = clamp_boundary(&self.text, ix);
        let new_range = match self.granularity {
            2 => {
                if let Some(a) = &self.drag_anchor {
                    let w = word_range_at(&self.text, ix);
                    a.start.min(w.start)..a.end.max(w.end)
                } else {
                    self.anchor.min(ix)..self.anchor.max(ix)
                }
            }
            3 => {
                if let Some(a) = &self.drag_anchor {
                    let l = if self.text.contains('\n') {
                        line_range_at(&self.text, ix)
                    } else {
                        0..self.text.len()
                    };
                    a.start.min(l.start)..a.end.max(l.end)
                } else {
                    0..self.text.len()
                }
            }
            _ => self.anchor.min(ix)..self.anchor.max(ix),
        };
        if new_range != self.range {
            self.range = new_range;
            cx.notify();
        }
    }

    fn end_drag(&mut self, id: u64) {
        if self.active_id == Some(id) {
            self.dragging = false;
            self.drag_anchor = None;
            self.granularity = 1;
        }
    }
}

impl Render for TextSelection {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("text-selection-anchor")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::copy_action))
            .on_action(cx.listener(Self::select_all_action))
            .on_action(cx.listener(Self::clear_action))
            .size_0()
    }
}

/// Stable hash key for a selectable block.
pub fn selection_key(parts: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

/// A read-only text element with full mouse selection, double/triple-click, and highlighting.
pub struct SelectableText {
    id: u64,
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    selection: Entity<TextSelection>,
    wrap: bool,
}

impl SelectableText {
    pub fn new(id: u64, text: impl Into<SharedString>, selection: Entity<TextSelection>) -> Self {
        Self {
            id,
            text: text.into(),
            highlights: Vec::new(),
            selection,
            wrap: true,
        }
    }

    pub fn with_highlights(mut self, highlights: Vec<(Range<usize>, HighlightStyle)>) -> Self {
        self.highlights = highlights;
        self
    }

    pub fn nowrap(mut self) -> Self {
        self.wrap = false;
        self
    }
}

impl IntoElement for SelectableText {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

pub struct SelectableLayoutState {
    line_height: Pixels,
    runs: Vec<TextRun>,
    font_size: Pixels,
}

pub struct SelectablePrepaintState {
    lines: Vec<WrappedLine>,
    line_height: Pixels,
    hitbox: Hitbox,
    selections: Vec<PaintQuad>,
}

impl Element for SelectableText {
    type RequestLayoutState = SelectableLayoutState;
    type PrepaintState = SelectablePrepaintState;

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
        _: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text_style = window.text_style();
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let line_height = text_style.line_height.to_pixels(font_size.into(), window.rem_size());
        let runs = compute_runs(&self.text, &text_style, &self.highlights);

        let text = self.text.clone();
        let runs_for_measure = runs.clone();
        let wrap = self.wrap;

        let layout_id = window.request_measured_layout(Style::default(), move |known, available, window, _| {
            let wrap_width = if wrap {
                known.width.or(match available.width {
                    gpui::AvailableSpace::Definite(w) => Some(w.max(px(1.))),
                    _ => None,
                })
            } else {
                None
            };
            let lines: Vec<WrappedLine> = window
                .text_system()
                .shape_text(text.clone(), font_size, &runs_for_measure, wrap_width, None)
                .map(|v| v.into_iter().collect())
                .unwrap_or_default();
            let mut size: Size<Pixels> = Size::default();
            for l in &lines {
                let ls = l.size(line_height);
                size.height += ls.height;
                size.width = size.width.max(ls.width).ceil();
            }
            size.height = size.height.max(line_height);
            size
        });

        (
            layout_id,
            SelectableLayoutState {
                line_height,
                runs,
                font_size,
            },
        )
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
        let wrap_width = if self.wrap { Some(bounds.size.width.max(px(1.))) } else { None };
        let lines: Vec<WrappedLine> = window
            .text_system()
            .shape_text(self.text.clone(), state.font_size, &state.runs, wrap_width, None)
            .map(|v| v.into_iter().collect())
            .unwrap_or_default();
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

        let sel = self.selection.read(cx);
        let selections = if sel.active_id == Some(self.id) && !sel.range.is_empty() {
            let sel_color = color(theme::SELECTION_BG).opacity(0.8);
            selection_rects(&lines, bounds, state.line_height, sel.range.clone(), Pixels::ZERO)
                .into_iter()
                .map(|r| fill(r, sel_color))
                .collect()
        } else {
            Vec::new()
        };

        SelectablePrepaintState {
            lines,
            line_height: state.line_height,
            hitbox,
            selections,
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
        let hitbox = prepaint.hitbox.clone();
        window.set_cursor_style(CursorStyle::IBeam, &hitbox);

        let line_height = prepaint.line_height;
        let lines = std::mem::take(&mut prepaint.lines);
        let selections = std::mem::take(&mut prepaint.selections);

        // 1. Background decorations (inline code chips, etc.)
        let mut y = bounds.top();
        for line in &lines {
            let _ = line.paint_background(point(bounds.left(), y), line_height, TextAlign::Left, Some(bounds), window, cx);
            y += line.size(line_height).height;
        }
        // 2. Selection highlights
        for quad in selections {
            window.paint_quad(quad);
        }
        // 3. Foreground glyphs
        let mut y = bounds.top();
        for line in &lines {
            let _ = line.paint(point(bounds.left(), y), line_height, TextAlign::Left, Some(bounds), window, cx);
            y += line.size(line_height).height;
        }

        // 4. Mouse event listeners for selection
        let id = self.id;
        let text = self.text.clone();
        let text_len = text.len();
        let lines_rc = std::rc::Rc::new(lines);

        {
            let selection = self.selection.clone();
            let hitbox = hitbox.clone();
            let lines_rc = lines_rc.clone();
            let text = text.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Left && hitbox.is_hovered(window) {
                    let ix = index_for_point(&lines_rc, text_len, bounds, line_height, event.position, Pixels::ZERO);
                    selection.update(cx, |s, cx| {
                        s.begin_drag(id, text.clone(), ix, event.click_count, event.modifiers.shift, window, cx);
                    });
                    cx.stop_propagation();
                }
            });
        }
        {
            let selection = self.selection.clone();
            let lines_rc = lines_rc.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble {
                    let is_my_drag = {
                        let s = selection.read(cx);
                        s.dragging && s.active_id == Some(id)
                    };
                    if is_my_drag {
                        let ix = index_for_point(&lines_rc, text_len, bounds, line_height, event.position, Pixels::ZERO);
                        selection.update(cx, |s, cx| s.update_drag(id, ix, cx));
                    }
                }
            });
        }
        {
            let selection = self.selection.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                    let is_my_drag = {
                        let s = selection.read(cx);
                        s.dragging && s.active_id == Some(id)
                    };
                    if is_my_drag {
                        selection.update(cx, |s, _| s.end_drag(id));
                    }
                }
            });
        }
    }
}

/// Converts sorted/non-overlapping `(Range<usize>, HighlightStyle)` spans into GPUI `TextRun`s.
pub(crate) fn compute_runs(text: &str, default_style: &TextStyle, highlights: &[(Range<usize>, HighlightStyle)]) -> Vec<TextRun> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut runs = Vec::new();
    let mut ix = 0;
    for (range, hl) in highlights {
        let start = clamp_boundary(text, range.start).max(ix);
        let end = clamp_boundary(text, range.end).max(start);
        if ix < start {
            runs.push(default_style.clone().to_run(start - ix));
        }
        if end > start {
            let mut style = default_style.clone().highlight(*hl);
            // Markdown's inline `code` (marked by its chip background) is set in the code font.
            if hl.background_color == Some(color(theme::INLINE_CODE_BG)) {
                style.font_family = theme::code_family();
            }
            runs.push(style.to_run(end - start));
            ix = end;
        }
    }
    if ix < text.len() {
        runs.push(default_style.clone().to_run(text.len() - ix));
    }
    runs
}
