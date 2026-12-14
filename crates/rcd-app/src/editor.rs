//! The middle pane: remote file viewer (with syntax highlighting, multi-line mouse/keyboard
//! text selection, Cmd/Ctrl+A, Cmd/Ctrl+C, Find-in-File Cmd/Ctrl+F, and copy actions) plus the
//! interactive remote terminal.

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    actions, div, fill, point, prelude::*, px, size, uniform_list, App, Bounds, Context, CursorStyle, DispatchPhase, Element, ElementId,
    Entity, Focusable, FontWeight, GlobalElementId, HighlightStyle, Hitbox, HitboxBehavior, KeyBinding, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollStrategy, SharedString, Style, TextRun, UniformListScrollHandle,
    WeakEntity, Window,
};
use rcd_core::protocol::Op;

use crate::highlight::{highlight_text, HighlightedLine, Lang};
use crate::icons::{icon, Icon};
use crate::selectable_text::compute_runs;
use crate::text_field::{clamp_boundary, word_range_at, TextField, TextFieldEvent};
use crate::theme::{self, color};
use crate::ui::{icon_button, shortcut, spinner, tooltip, Ellipsis as _};
use crate::workspace::{bar, button, Workspace};

actions!(editor, [EditorSelectAll, EditorCopy, EditorFind, EditorCloseFind, EditorCloseTab]);

const CONTEXT: &str = "Editor";

pub fn bind_keys(cx: &mut App) {
    let mut bindings = vec![
        KeyBinding::new("cmd-a", EditorSelectAll, Some(CONTEXT)),
        KeyBinding::new("ctrl-a", EditorSelectAll, Some(CONTEXT)),
        KeyBinding::new("cmd-c", EditorCopy, Some(CONTEXT)),
        KeyBinding::new("ctrl-c", EditorCopy, Some(CONTEXT)),
        KeyBinding::new("escape", EditorCloseFind, Some("Workspace")),
    ];
    if cfg!(target_os = "macos") {
        bindings.extend([
            KeyBinding::new("cmd-f", EditorFind, Some("Workspace")),
            KeyBinding::new("cmd-w", EditorCloseTab, Some("Workspace")),
        ]);
    } else {
        bindings.extend([
            KeyBinding::new("ctrl-f", EditorFind, Some("Workspace")),
            KeyBinding::new("ctrl-w", EditorCloseTab, Some("Workspace")),
        ]);
    }
    cx.bind_keys(bindings);
}

type Lines = Arc<Vec<HighlightedLine>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CodePos {
    pub line: usize,
    pub col: usize,
}

pub struct Tab {
    /// Absolute path on the host (empty for the terminal).
    pub path: String,
    pub title: String,
    kind: TabKind,
}

enum TabKind {
    File(FileView),
    Terminal,
}

pub struct FileView {
    lines: Lines,
    raw_text: Arc<String>,
    loading: bool,
    error: Option<String>,
    pub active_line: Option<usize>,
    pub active_col: usize,
    selection: Option<(CodePos, CodePos)>,
    dragging: bool,
    drag_granularity: u8,
    drag_anchor: Option<(CodePos, CodePos)>,
    scroll: UniformListScrollHandle,
}

impl FileView {
    fn ordered_selection(&self) -> Option<(CodePos, CodePos)> {
        let (a, b) = self.selection?;
        if a == b {
            return None;
        }
        if a <= b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.ordered_selection()?;
        if self.lines.is_empty() {
            return None;
        }
        let mut out = String::new();
        for ix in start.line..=end.line.min(self.lines.len().saturating_sub(1)) {
            if ix > start.line {
                out.push('\n');
            }
            let text = &self.lines[ix].0;
            let s = if ix == start.line { clamp_boundary(text, start.col) } else { 0 };
            let e = if ix == end.line {
                clamp_boundary(text, end.col).max(s)
            } else {
                text.len()
            };
            out.push_str(&text[s..e]);
        }
        (!out.is_empty()).then_some(out)
    }
}

pub struct FindState {
    pub open: bool,
    pub field: Entity<TextField>,
    pub case_sensitive: bool,
    pub matches: Vec<(usize, Range<usize>)>,
    pub current: usize,
}

impl FindState {
    pub fn new(window: &mut Window, cx: &mut Context<Workspace>) -> (Self, gpui::Subscription) {
        let field = cx.new(|cx| TextField::new("Buscar no arquivo…", false, cx));
        let sub = cx.subscribe_in(&field, window, |this: &mut Workspace, _, ev, _, cx| match ev {
            TextFieldEvent::Changed => this.recompute_find_matches(true, cx),
            TextFieldEvent::Submit => this.find_step(1, cx),
            _ => {}
        });
        (
            Self {
                open: false,
                field,
                case_sensitive: false,
                matches: Vec::new(),
                current: 0,
            },
            sub,
        )
    }
}

impl Tab {
    pub fn terminal() -> Self {
        Self {
            path: String::new(),
            title: "Terminal".into(),
            kind: TabKind::Terminal,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self.kind, TabKind::Terminal)
    }

    fn file(path: String) -> Self {
        let title = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_string();
        Self {
            path,
            title,
            kind: TabKind::File(FileView {
                lines: Arc::new(Vec::new()),
                raw_text: Arc::new(String::new()),
                loading: true,
                error: None,
                active_line: None,
                active_col: 0,
                selection: None,
                dragging: false,
                drag_granularity: 1,
                drag_anchor: None,
                scroll: UniformListScrollHandle::new(),
            }),
        }
    }
}

impl Workspace {
    /// Opens (or refreshes) a remote file in a tab, reveals the editor pane, and makes it active.
    pub fn open_file(&mut self, path: &str, cx: &mut Context<Self>) {
        if !self.panels.editor {
            self.panels.editor = true;
            self.panels.editor_shown += 1;
        }
        let Some(remote) = self.remote_mut() else { return };
        let abs = remote.tree.absolute(path);
        let ix = match remote.tabs.iter().position(|t| t.path == abs) {
            Some(ix) => ix,
            None => {
                remote.tabs.push(Tab::file(abs.clone()));
                remote.tabs.len() - 1
            }
        };
        remote.active_tab = Some(ix);
        remote.tree.selected = Some(abs.clone());
        self.load_file(abs, cx);
        cx.notify();
    }

    fn load_file(&mut self, path: String, cx: &mut Context<Self>) {
        let target = path.clone();
        self.with_file(&target, |f| {
            f.loading = true;
        });
        self.call_remote(Op::ReadRaw { path }, cx, move |this, outcome, cx| {
            if !outcome.ok {
                this.with_file(&target, |f| {
                    f.loading = false;
                    f.error = Some(outcome.output);
                });
                return;
            }
            let lang = Lang::from_path(&target);
            let text = outcome.output;
            let raw = Arc::new(text.clone());
            let highlighting = cx.background_spawn(async move { highlight_text(lang, &text) });
            cx.spawn(async move |this, cx| {
                let lines = Arc::new(highlighting.await);
                let _ = this.update(cx, |this, cx| {
                    this.with_file(&target, |f| {
                        f.lines = lines;
                        f.raw_text = raw;
                        f.loading = false;
                        f.error = None;
                        f.selection = None;
                    });
                    if this.find.open {
                        this.recompute_find_matches(false, cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        });
    }

    fn with_file(&mut self, path: &str, f: impl FnOnce(&mut FileView)) {
        if let Some(remote) = self.remote_mut() {
            if let Some(Tab {
                kind: TabKind::File(view), ..
            }) = remote.tabs.iter_mut().find(|t| t.path == path)
            {
                f(view);
            }
        }
    }

    fn active_file(&self) -> Option<&FileView> {
        let remote = self.remote()?;
        let ix = remote.active_tab?;
        match remote.tabs.get(ix)? {
            Tab {
                kind: TabKind::File(view), ..
            } => Some(view),
            _ => None,
        }
    }

    fn active_file_mut(&mut self) -> Option<&mut FileView> {
        let remote = self.remote_mut()?;
        let ix = remote.active_tab?;
        match remote.tabs.get_mut(ix)? {
            Tab {
                kind: TabKind::File(view), ..
            } => Some(view),
            _ => None,
        }
    }

    pub fn active_editor_cursor(&self) -> Option<(usize, usize)> {
        let f = self.active_file()?;
        Some((f.active_line? + 1, f.active_col + 1))
    }

    fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            remote.active_tab = Some(ix);
            if let Some(tab) = remote.tabs.get(ix) {
                if tab.is_terminal() {
                    if let Some(t) = remote.terminal.clone() {
                        let focus = t.read(cx).focus_handle(cx);
                        window.focus(&focus);
                    }
                } else {
                    remote.tree.selected = Some(tab.path.clone());
                }
            }
        }
        if self.find.open {
            self.recompute_find_matches(false, cx);
        }
        cx.notify();
    }

    pub fn close_active_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(ix) = self.remote().and_then(|r| r.active_tab) {
            self.close_tab(ix, cx);
        }
    }

    fn close_tab(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            if ix < remote.tabs.len() {
                remote.tabs.remove(ix);
                remote.active_tab = match remote.active_tab {
                    _ if remote.tabs.is_empty() => None,
                    Some(a) if a > ix => Some(a - 1),
                    Some(a) => Some(a.min(remote.tabs.len() - 1)),
                    None => None,
                };
            }
        }
        if self.find.open {
            self.recompute_find_matches(false, cx);
        }
        cx.notify();
    }

    fn reload_active(&mut self, cx: &mut Context<Self>) {
        let path = self
            .remote()
            .and_then(|r| r.active_tab.and_then(|i| r.tabs.get(i)))
            .filter(|t| !t.is_terminal())
            .map(|t| t.path.clone());
        if let Some(path) = path {
            self.load_file(path, cx);
        }
    }

    // ---------------------------------------------------------------------------------------
    // Find in file

    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_file().is_none() {
            return;
        }
        if !self.panels.editor {
            self.panels.editor = true;
            self.panels.editor_shown += 1;
        }
        self.find.open = true;
        self.recompute_find_matches(false, cx);
        self.find.field.update(cx, |f, cx| {
            f.focus(window);
            f.select_all_text(cx);
        });
        cx.notify();
    }

    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.open {
            self.find.open = false;
            self.find.matches.clear();
            self.find.current = 0;
            window.focus(&self.editor_focus);
            cx.notify();
        }
    }

    pub fn toggle_find_case(&mut self, cx: &mut Context<Self>) {
        self.find.case_sensitive = !self.find.case_sensitive;
        self.recompute_find_matches(true, cx);
    }

    pub fn recompute_find_matches(&mut self, jump: bool, cx: &mut Context<Self>) {
        let query = self.find.field.read(cx).text().to_string();
        let case = self.find.case_sensitive;
        let matches = match self.active_file() {
            Some(file) if !query.is_empty() => find_in_lines(&file.lines, &query, case),
            _ => Vec::new(),
        };
        self.find.matches = matches;
        if self.find.matches.is_empty() {
            self.find.current = 0;
        } else {
            self.find.current = self.find.current.min(self.find.matches.len() - 1);
            if jump {
                self.scroll_to_current_match();
            }
        }
        cx.notify();
    }

    pub fn find_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.find.matches.len();
        if len == 0 {
            return;
        }
        self.find.current = (self.find.current as isize + delta).rem_euclid(len as isize) as usize;
        self.scroll_to_current_match();
        cx.notify();
    }

    fn scroll_to_current_match(&mut self) {
        let Some(&(line_ix, ref range)) = self.find.matches.get(self.find.current) else {
            return;
        };
        let range = range.clone();
        if let Some(file) = self.active_file_mut() {
            file.active_line = Some(line_ix);
            file.active_col = range.start;
            file.scroll.scroll_to_item(line_ix, ScrollStrategy::Center);
        }
    }

    // ---------------------------------------------------------------------------------------
    // Editor selection & clipboard

    pub fn editor_select_all(&mut self, cx: &mut Context<Self>) {
        if let Some(file) = self.active_file_mut() {
            if let Some((last_text, _)) = file.lines.last() {
                let last_line = file.lines.len() - 1;
                file.selection = Some((
                    CodePos { line: 0, col: 0 },
                    CodePos {
                        line: last_line,
                        col: last_text.len(),
                    },
                ));
                cx.notify();
            }
        }
    }

    pub fn editor_copy(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.active_file().and_then(|f| f.selected_text()) {
            self.copy_with_toast(text, "Seleção copiada", cx);
        }
    }

    fn editor_mouse_down(&mut self, pos: CodePos, click_count: usize, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.editor_focus);
        if let Some(file) = self.active_file_mut() {
            let line_text = file.lines.get(pos.line).map(|(s, _)| s.as_str()).unwrap_or("");
            let col = clamp_boundary(line_text, pos.col);
            let pos = CodePos { line: pos.line, col };
            file.active_line = Some(pos.line);
            file.active_col = pos.col;
            file.dragging = true;

            match click_count {
                0 | 1 => {
                    file.drag_granularity = 1;
                    file.drag_anchor = None;
                    if shift {
                        let anchor = file.selection.map_or(pos, |(a, _)| a);
                        file.selection = Some((anchor, pos));
                    } else {
                        file.selection = Some((pos, pos));
                    }
                }
                2 => {
                    let wr = word_range_at(line_text, col);
                    let a = CodePos {
                        line: pos.line,
                        col: wr.start,
                    };
                    let b = CodePos {
                        line: pos.line,
                        col: wr.end,
                    };
                    file.drag_granularity = 2;
                    file.drag_anchor = Some((a, b));
                    file.selection = Some((a, b));
                }
                _ => {
                    let a = CodePos { line: pos.line, col: 0 };
                    let b = CodePos {
                        line: pos.line,
                        col: line_text.len(),
                    };
                    file.drag_granularity = 3;
                    file.drag_anchor = Some((a, b));
                    file.selection = Some((a, b));
                }
            }
            cx.notify();
        }
    }

    fn editor_mouse_move(&mut self, pos: CodePos, cx: &mut Context<Self>) {
        if let Some(file) = self.active_file_mut() {
            if !file.dragging {
                return;
            }
            let line_text = file.lines.get(pos.line).map(|(s, _)| s.as_str()).unwrap_or("");
            let col = clamp_boundary(line_text, pos.col);
            let pos = CodePos { line: pos.line, col };
            file.active_line = Some(pos.line);
            file.active_col = pos.col;

            match file.drag_granularity {
                2 => {
                    if let Some((a0, a1)) = file.drag_anchor {
                        let wr = word_range_at(line_text, col);
                        let w0 = CodePos {
                            line: pos.line,
                            col: wr.start,
                        };
                        let w1 = CodePos {
                            line: pos.line,
                            col: wr.end,
                        };
                        file.selection = Some((a0.min(w0), a1.max(w1)));
                    }
                }
                3 => {
                    if let Some((a0, a1)) = file.drag_anchor {
                        let l0 = CodePos { line: pos.line, col: 0 };
                        let l1 = CodePos {
                            line: pos.line,
                            col: line_text.len(),
                        };
                        file.selection = Some((a0.min(l0), a1.max(l1)));
                    }
                }
                _ => {
                    let anchor = file.selection.map_or(pos, |(a, _)| a);
                    file.selection = Some((anchor, pos));
                }
            }
            cx.notify();
        }
    }

    fn editor_mouse_up(&mut self) {
        if let Some(file) = self.active_file_mut() {
            file.dragging = false;
            file.drag_anchor = None;
            file.drag_granularity = 1;
        }
    }

    // ---------------------------------------------------------------------------------------
    // Rendering

    pub fn render_editor_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = div()
            .id("editor-pane-root")
            .key_context(CONTEXT)
            .track_focus(&self.editor_focus)
            .on_action(cx.listener(|this, _: &EditorSelectAll, _, cx| this.editor_select_all(cx)))
            .on_action(cx.listener(|this, _: &EditorCopy, _, cx| this.editor_copy(cx)))
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(color(theme::BG));
        let Some(remote) = self.remote() else { return pane };
        let active = remote.active_tab;

        let tabs = remote.tabs.iter().enumerate().map(|(ix, tab)| {
            let is_active = Some(ix) == active;
            let tip = if tab.is_terminal() {
                "Terminal interativo remoto".to_string()
            } else {
                tab.path.clone()
            };
            div()
                .id(("tab", ix))
                .group("tab")
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .h_full()
                .pl(px(12.))
                .pr(px(6.))
                .border_r_1()
                .border_color(color(theme::BORDER))
                .cursor_pointer()
                .tooltip(tooltip(tip))
                .when(is_active, |d| {
                    d.bg(color(theme::BG))
                        .text_color(color(theme::TEXT_BRIGHT))
                        .child(div().absolute().top_0().left_0().right_0().h(px(2.)).bg(color(theme::ACCENT)))
                })
                .when(!is_active, |d| {
                    d.text_color(color(theme::MUTED))
                        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT)))
                })
                .child(
                    icon(
                        if tab.is_terminal() { Icon::Terminal } else { Icon::File },
                        color(if is_active { theme::ACCENT } else { theme::MUTED }),
                    )
                    .size(px(13.)),
                )
                .child(div().max_w(px(180.)).ellipsis().child(tab.title.clone()))
                .child(
                    div()
                        .id(("close-tab", ix))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(18.))
                        .rounded(px(4.))
                        .when(!is_active, |d| d.invisible().group_hover("tab", |s| s.visible()))
                        .hover(|s| s.bg(color(theme::HOVER_STRONG)))
                        .child(icon(Icon::Close, color(theme::MUTED)).size(px(11.)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_tab(ix, cx);
                        })),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_tab(ix, cx);
                    }),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.activate_tab(ix, window, cx)))
        });

        let tab_bar = bar().child(
            div()
                .id("tabs-scroll")
                .flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_x_scroll()
                .children(tabs),
        );

        let body = match active.and_then(|ix| remote.tabs.get(ix)) {
            None => self.render_editor_empty(cx).into_any_element(),
            Some(Tab {
                kind: TabKind::Terminal, ..
            }) => match &remote.terminal {
                Some(t) => div().flex_1().min_h_0().child(t.clone()).into_any_element(),
                None => self.render_editor_empty(cx).into_any_element(),
            },
            Some(
                tab @ Tab {
                    kind: TabKind::File(view), ..
                },
            ) => {
                let relative = remote.tree.relative(&tab.path);
                let full_path = tab.path.clone();
                let copy_content = view.raw_text.clone();
                let line_count = view.lines.len();
                let loading = view.loading;
                let find_open = self.find.open;
                let find_matches = if find_open { self.find.matches.clone() } else { Vec::new() };
                let find_current = self.find.current;

                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(theme::BAR_HEIGHT)
                            .px(px(12.))
                            .gap(px(6.))
                            .border_b_1()
                            .border_color(color(theme::BORDER))
                            .text_size(theme::UI_SMALL)
                            .text_color(color(theme::MUTED))
                            .child(
                                div()
                                    .id("breadcrumb-path")
                                    .flex_1()
                                    .min_w_0()
                                    .ellipsis()
                                    .font_family(theme::code_family())
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(color(theme::TEXT_BRIGHT)))
                                    .tooltip(tooltip(format!("Copiar caminho: {full_path}")))
                                    .child(relative)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_with_toast(full_path.clone(), "Caminho copiado", cx);
                                    })),
                            )
                            .when(loading, |d| {
                                d.child(spinner("file-loading", px(12.), theme::ACCENT))
                                    .child(div().text_color(color(theme::DIM)).child("carregando…"))
                            })
                            .when(!loading && line_count > 0, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .text_color(color(theme::DIM))
                                        .child(format!("{line_count} linhas")),
                                )
                            })
                            .child(
                                icon_button("editor-copy-all", Icon::Copy, false)
                                    .tooltip(tooltip("Copiar arquivo inteiro"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_with_toast((*copy_content).clone(), "Arquivo copiado", cx);
                                    })),
                            )
                            .child(
                                icon_button("editor-find", Icon::Search, find_open)
                                    .tooltip(tooltip(format!(
                                        "Buscar no arquivo  {}",
                                        if cfg!(target_os = "macos") { "⌘F" } else { "Ctrl+F" }
                                    )))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if this.find.open {
                                            this.close_find(window, cx);
                                        } else {
                                            this.open_find(window, cx);
                                        }
                                    })),
                            )
                            .child(
                                icon_button("editor-reload", Icon::Refresh, false)
                                    .tooltip(tooltip("Recarregar da máquina remota"))
                                    .on_click(cx.listener(|this, _, _, cx| this.reload_active(cx))),
                            ),
                    )
                    .when(find_open, |d| d.child(self.render_find_bar(window, cx)))
                    .child(match &view.error {
                        Some(e) => empty_box("Não foi possível abrir o arquivo", e).into_any_element(),
                        None => code_view(view, find_matches, find_current, cx).into_any_element(),
                    })
                    .into_any_element()
            }
        };
        pane.child(tab_bar).child(body)
    }

    fn render_find_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let total = self.find.matches.len();
        let query_empty = self.find.field.read(cx).text().is_empty();
        let counter = if query_empty {
            String::new()
        } else if total == 0 {
            "Sem resultados".to_string()
        } else {
            format!("{} de {}", self.find.current + 1, total)
        };
        let focused = self.find.field.focus_handle(cx).is_focused(window);
        let case = self.find.case_sensitive;

        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(px(36.))
            .px(px(12.))
            .overflow_hidden()
            .bg(color(theme::BAR))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(
                div()
                    .id("find-input-box")
                    .flex()
                    .flex_1()
                    .items_center()
                    .gap(px(6.))
                    .min_w(px(100.))
                    .max_w(px(260.))
                    .overflow_hidden()
                    .h(px(26.))
                    .px(px(8.))
                    .rounded(px(5.))
                    .bg(color(theme::BG))
                    .border_1()
                    .border_color(color(if focused { theme::FOCUS_BORDER } else { theme::BORDER }))
                    .cursor_text()
                    .on_click(cx.listener(|this, _, window, cx| this.find.field.update(cx, |f, _| f.focus(window))))
                    .child(icon(Icon::Search, color(theme::DIM)).size(px(12.)))
                    .child(div().flex_1().min_w_0().overflow_hidden().child(self.find.field.clone())),
            )
            .child(
                div()
                    .id("find-case")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .h(px(24.))
                    .px(px(6.))
                    .rounded(px(5.))
                    .border_1()
                    .cursor_pointer()
                    .font_family(theme::code_family())
                    .text_size(px(11.5))
                    .when(case, |d| {
                        d.bg(color(theme::HOVER_STRONG))
                            .border_color(color(theme::ACCENT))
                            .text_color(color(theme::ACCENT))
                    })
                    .when(!case, |d| {
                        d.border_color(color(theme::BORDER))
                            .text_color(color(theme::MUTED))
                            .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT)))
                    })
                    .active(|s| s.bg(color(theme::SELECTED)))
                    .tooltip(tooltip("Diferenciar maiúsculas/minúsculas"))
                    .child("Aa")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_find_case(cx))),
            )
            .when(!counter.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .px(px(4.))
                        .text_size(px(12.))
                        .text_color(color(if total == 0 { theme::RED } else { theme::MUTED }))
                        .child(counter),
                )
            })
            .child(
                icon_button("find-prev", Icon::ChevronUp, false)
                    .tooltip(tooltip("Ocorrência anterior"))
                    .on_click(cx.listener(|this, _, _, cx| this.find_step(-1, cx))),
            )
            .child(
                icon_button("find-next", Icon::ChevronDown, false)
                    .tooltip(tooltip("Próxima ocorrência (Enter)"))
                    .on_click(cx.listener(|this, _, _, cx| this.find_step(1, cx))),
            )
            .child(div().flex_1().min_w_0())
            .child(
                icon_button("find-close", Icon::Close, false)
                    .tooltip(tooltip("Fechar busca (Esc)"))
                    .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
            )
    }

    fn render_editor_empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let closed = self.remote().is_some_and(|r| r.closed.is_some());
        div()
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .px(px(32.))
            .child(icon(Icon::Code, color(theme::DIM)).size(px(28.)))
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color(theme::TEXT))
                    .child("Nenhum arquivo aberto"),
            )
            .child(
                div()
                    .max_w(px(340.))
                    .text_center()
                    .text_size(theme::UI_SMALL)
                    .line_height(px(18.))
                    .text_color(color(theme::MUTED))
                    .child("Os arquivos que o Claude ler ou editar aparecem aqui automaticamente. Você também pode abrir qualquer arquivo pela árvore à direita."),
            )
            .when(!closed, |d| {
                d.child(
                    div().pt(px(4.)).child(
                        button("empty-open-terminal", "Abrir terminal remoto", false)
                            .on_click(cx.listener(|this, _, window, cx| this.open_terminal(window, cx))),
                    ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .pt(px(8.))
                    .text_size(px(11.5))
                    .text_color(color(theme::DIM))
                    .child(format!("Editor {}", shortcut("e")))
                    .child("·")
                    .child(format!("Arquivos {}", shortcut("b")))
                    .child("·")
                    .child(format!(
                        "Buscar {}",
                        if cfg!(target_os = "macos") { "⌘F" } else { "Ctrl+F" }
                    )),
            )
    }
}

// -------------------------------------------------------------------------------------------
// Custom selectable code line element inside `uniform_list`

struct CodeLineElement {
    line_ix: usize,
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    selection: Option<Range<usize>>,
    select_to_end_bg: bool,
    ws: WeakEntity<Workspace>,
}

struct CodeLinePrepaint {
    shaped: gpui::ShapedLine,
    hitbox: Hitbox,
    sel_quad: Option<gpui::PaintQuad>,
}

impl IntoElement for CodeLineElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for CodeLineElement {
    type RequestLayoutState = ();
    type PrepaintState = CodeLinePrepaint;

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
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = theme::CODE_LINE.into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        let text_style = window.text_style();
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let runs: Vec<TextRun> = if self.text.is_empty() {
            Vec::new()
        } else {
            compute_runs(&self.text, &text_style, &self.highlights)
        };
        let shaped = window.text_system().shape_line(self.text.clone(), font_size, &runs, None);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

        let sel_quad = self.selection.as_ref().and_then(|r| {
            let x0 = shaped.x_for_index(r.start);
            let mut x1 = shaped.x_for_index(r.end);
            if self.select_to_end_bg {
                x1 = (x1 + px(8.)).max(x0 + px(8.));
            }
            (x1 > x0).then(|| {
                fill(
                    Bounds::new(point(bounds.left() + x0, bounds.top()), size(x1 - x0, theme::CODE_LINE)),
                    color(theme::SELECTION_BG).opacity(0.8),
                )
            })
        });

        CodeLinePrepaint { shaped, hitbox, sel_quad }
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

        let shaped = std::mem::take(&mut prepaint.shaped);
        let _ = shaped.paint_background(bounds.origin, theme::CODE_LINE, window, cx);
        if let Some(quad) = prepaint.sel_quad.take() {
            window.paint_quad(quad);
        }
        let _ = shaped.paint(bounds.origin, theme::CODE_LINE, window, cx);

        let line_ix = self.line_ix;
        let shaped = std::rc::Rc::new(shaped);
        {
            let ws = self.ws.clone();
            let hitbox = hitbox.clone();
            let shaped = shaped.clone();
            window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left && hitbox.is_hovered(window) {
                    let col = shaped.closest_index_for_x((ev.position.x - bounds.left()).max(Pixels::ZERO));
                    let _ = ws.update(cx, |w, cx| {
                        w.editor_mouse_down(CodePos { line: line_ix, col }, ev.click_count, ev.modifiers.shift, window, cx);
                    });
                    cx.stop_propagation();
                }
            });
        }
        {
            let ws = self.ws.clone();
            let hitbox = hitbox.clone();
            let shaped = shaped.clone();
            window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    let col = shaped.closest_index_for_x((ev.position.x - bounds.left()).max(Pixels::ZERO));
                    let _ = ws.update(cx, |w, cx| {
                        w.editor_mouse_move(CodePos { line: line_ix, col }, cx);
                    });
                }
            });
        }
        {
            let ws = self.ws.clone();
            window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left {
                    let _ = ws.update(cx, |w, _| w.editor_mouse_up());
                }
            });
        }
    }
}

fn code_view(
    view: &FileView,
    find_matches: Vec<(usize, Range<usize>)>,
    find_current: usize,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let lines = view.lines.clone();
    let active = view.active_line;
    let selection = view.ordered_selection();
    let this = cx.entity().downgrade();
    let digits = lines.len().max(1).to_string().len().max(2);
    let gutter = theme::GUTTER.max(px(18. + 8.5 * digits as f32));

    let current_match = find_matches.get(find_current).cloned();
    let matches_arc = Arc::new(find_matches);

    uniform_list("code", lines.len(), move |range, _, _| {
        range
            .map(|ix| {
                let (text, spans) = &lines[ix];
                let is_active = active == Some(ix);
                let line_sel = selection.and_then(|(s, e)| {
                    if ix < s.line || ix > e.line {
                        return None;
                    }
                    let cs = if ix == s.line { s.col.min(text.len()) } else { 0 };
                    let ce = if ix == e.line { e.col.min(text.len()) } else { text.len() };
                    Some(cs..ce)
                });
                let select_to_end_bg = selection.is_some_and(|(s, e)| ix >= s.line && ix < e.line);

                let highlights = merge_line_highlights(
                    text.len(),
                    spans,
                    &matches_arc,
                    ix,
                    current_match.as_ref().filter(|(l, _)| *l == ix).map(|(_, r)| r),
                );

                let this_gutter = this.clone();
                div()
                    .id(ix)
                    .flex()
                    .w_full()
                    .h(theme::CODE_LINE)
                    .items_center()
                    .when(is_active, |d| d.bg(color(theme::ACTIVE_LINE)))
                    .child(
                        div()
                            .id(("gutter", ix))
                            .flex_none()
                            .w(gutter)
                            .h_full()
                            .pr(px(12.))
                            .flex()
                            .items_center()
                            .justify_end()
                            .cursor_pointer()
                            .text_color(color(if is_active { theme::LINE_NUMBER_ACTIVE } else { theme::LINE_NUMBER }))
                            .child(SharedString::from((ix + 1).to_string()))
                            .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                                // Clicking the line number selects the full line.
                                let _ = this_gutter.update(cx, |w, cx| {
                                    w.editor_mouse_down(CodePos { line: ix, col: 0 }, 3, ev.modifiers.shift, window, cx);
                                });
                            }),
                    )
                    .child(div().flex_1().min_w_0().overflow_hidden().child(CodeLineElement {
                        line_ix: ix,
                        text: SharedString::from(text.clone()),
                        highlights,
                        selection: line_sel,
                        select_to_end_bg,
                        ws: this.clone(),
                    }))
            })
            .collect()
    })
    .track_scroll(view.scroll.clone())
    .flex_1()
    .min_h_0()
    .font_family(theme::code_family())
    .text_size(theme::CODE_TEXT)
    .line_height(theme::CODE_LINE)
    .text_color(color(theme::TEXT))
}

fn find_in_lines(lines: &[HighlightedLine], query: &str, case_sensitive: bool) -> Vec<(usize, Range<usize>)> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if case_sensitive {
        for (ix, (line, _)) in lines.iter().enumerate() {
            for (pos, m) in line.match_indices(query) {
                out.push((ix, pos..pos + m.len()));
            }
        }
    } else {
        let needle = query.to_lowercase();
        for (ix, (line, _)) in lines.iter().enumerate() {
            let hay = line.to_lowercase();
            // Only map byte ranges safely when case folding preserved length.
            if hay.len() == line.len() {
                for (pos, m) in hay.match_indices(&needle) {
                    if line.is_char_boundary(pos) && line.is_char_boundary(pos + m.len()) {
                        out.push((ix, pos..pos + m.len()));
                    }
                }
            } else {
                // Unicode fallback: char-by-char sliding match.
                let needle_chars: Vec<char> = needle.chars().collect();
                let line_chars: Vec<(usize, char)> = line.char_indices().collect();
                if needle_chars.len() <= line_chars.len() {
                    let mut i = 0;
                    while i + needle_chars.len() <= line_chars.len() {
                        let ok = line_chars[i..i + needle_chars.len()]
                            .iter()
                            .zip(needle_chars.iter())
                            .all(|((_, lc), nc)| lc.to_lowercase().eq(std::iter::once(*nc)));
                        if ok {
                            let start = line_chars[i].0;
                            let end = line_chars.get(i + needle_chars.len()).map_or(line.len(), |(p, _)| *p);
                            out.push((ix, start..end));
                            i += needle_chars.len();
                        } else {
                            i += 1;
                        }
                    }
                }
            }
        }
    }
    out
}

/// Merges syntax-color spans with find-in-file match background highlights into sorted,
/// non-overlapping `(Range<usize>, HighlightStyle)` spans.
fn merge_line_highlights(
    line_len: usize,
    syntax: &[(Range<usize>, u32)],
    all_matches: &[(usize, Range<usize>)],
    line_ix: usize,
    active_match: Option<&Range<usize>>,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let line_matches: Vec<&Range<usize>> = all_matches.iter().filter(|(l, _)| *l == line_ix).map(|(_, r)| r).collect();
    if line_matches.is_empty() {
        return syntax
            .iter()
            .map(|(r, c)| {
                (
                    r.clone(),
                    HighlightStyle {
                        color: Some(color(*c)),
                        ..Default::default()
                    },
                )
            })
            .collect();
    }

    let mut cuts = Vec::with_capacity(syntax.len() * 2 + line_matches.len() * 2 + 2);
    cuts.push(0);
    cuts.push(line_len);
    for (r, _) in syntax {
        cuts.push(r.start.min(line_len));
        cuts.push(r.end.min(line_len));
    }
    for r in &line_matches {
        cuts.push(r.start.min(line_len));
        cuts.push(r.end.min(line_len));
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut out = Vec::new();
    for pair in cuts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if a >= b {
            continue;
        }
        let fg = syntax.iter().find(|(r, _)| r.start <= a && b <= r.end).map(|(_, c)| color(*c));
        let bg = if active_match.is_some_and(|r| r.start <= a && b <= r.end) {
            Some(color(theme::MATCH_ACTIVE_BG))
        } else if line_matches.iter().any(|r| r.start <= a && b <= r.end) {
            Some(color(theme::MATCH_BG))
        } else {
            None
        };
        if fg.is_some() || bg.is_some() {
            out.push((
                a..b,
                HighlightStyle {
                    color: fg,
                    background_color: bg,
                    ..Default::default()
                },
            ));
        }
    }
    out
}

fn empty_box(title: &str, hint: &str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .px(px(30.))
        .child(
            div()
                .max_w(px(420.))
                .text_center()
                .text_size(px(14.))
                .text_color(color(theme::MUTED))
                .child(title.to_string()),
        )
        .child(
            div()
                .max_w(px(420.))
                .text_center()
                .text_size(px(12.))
                .line_height(px(17.))
                .text_color(color(theme::DIM))
                .child(hint.to_string()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_in_lines_supports_case_insensitive_and_sensitive() {
        let lines = vec![("Hello World hello".into(), vec![]), ("Olá café CAFÉ".into(), vec![])];
        assert_eq!(find_in_lines(&lines, "hello", false), vec![(0, 0..5), (0, 12..17)]);
        assert_eq!(find_in_lines(&lines, "hello", true), vec![(0, 12..17)]);
        assert_eq!(find_in_lines(&lines, "café", false).len(), 2);
    }
}
