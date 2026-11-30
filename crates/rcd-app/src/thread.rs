//! The left pane: Claude's thread when connected, the home screen (this machine's ID, its
//! activity, and the connect form) otherwise, with Delta's header and status bar.

use gpui::{div, list, prelude::*, px, AnyElement, Context, Focusable, Hsla, ListAlignment, ListOffset, ListState, StyledText, Window};
use rcd_core::identity;
use serde_json::Value;

use crate::highlight::{highlight_text, Lang};
use crate::icons::{icon, Icon};
use crate::theme::{self, color};
use crate::ui::{spinner, tooltip};
use crate::workspace::Workspace;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Done,
    Failed,
}

pub enum ThreadItem {
    User(String),
    Assistant(String),
    Tool {
        id: String,
        name: String,
        input: Value,
        state: ToolState,
        output: String,
    },
    Notice {
        text: String,
        error: bool,
    },
}

const PREVIEW_LINES: usize = 14;

/// The conversation and the list that shows it. Every change goes through here, so the list
/// re-measures exactly the items that changed, and only the visible ones are ever laid out:
/// a frame costs the same with ten messages or a thousand.
pub struct Thread {
    items: Vec<ThreadItem>,
    list: ListState,
}

impl Default for Thread {
    fn default() -> Self {
        // Bottom: a chat log. While scrolled to the end it stays pinned to the newest item;
        // scrolled up, it stays put.
        Self {
            items: Vec::new(),
            list: ListState::new(0, ListAlignment::Bottom, px(800.)),
        }
    }
}

impl Thread {
    pub fn last(&self) -> Option<&ThreadItem> {
        self.items.last()
    }

    pub fn push(&mut self, item: ThreadItem) {
        let ix = self.items.len();
        self.items.push(item);
        self.list.splice(ix..ix, 1);
    }

    /// Changes an item in place (streamed text, a tool's result) and has it measured again.
    pub fn update(&mut self, ix: usize, f: impl FnOnce(&mut ThreadItem)) {
        if let Some(item) = self.items.get_mut(ix) {
            f(item);
            self.list.splice(ix..ix + 1, 1);
        }
    }

    /// The last item matching `pred`.
    pub fn rposition(&self, pred: impl Fn(&ThreadItem) -> bool) -> Option<usize> {
        self.items.iter().rposition(pred)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Jumps to the newest item (after the user sends something).
    pub fn scroll_to_end(&self) {
        self.list.scroll_to(ListOffset {
            item_ix: self.items.len(),
            offset_in_item: px(0.),
        });
    }
}

impl Workspace {
    /// The conversation with the remote machine: the thread, then where the next message is
    /// written.
    pub fn render_thread_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = div().flex().flex_col().flex_1().min_w_0().h_full();
        let Some(remote) = self.remote() else { return pane };
        let waiting = remote.running
            && !matches!(
                remote.thread.last(),
                Some(ThreadItem::Assistant(_))
                    | Some(ThreadItem::Tool {
                        state: ToolState::Running,
                        ..
                    })
            );
        // The list asks for items while laying out, after this render, so it reads them
        // through a handle rather than borrowing `self`.
        let this = cx.entity().downgrade();
        let items = list(remote.thread.list.clone(), move |ix, _, cx| {
            let Some(workspace) = this.upgrade() else {
                return div().into_any_element();
            };
            let workspace = workspace.read(cx);
            match workspace.remote().and_then(|r| r.thread.items.get(ix)) {
                Some(item) => div()
                    .px(px(20.))
                    .pt(px(if ix == 0 { 18. } else { 8. }))
                    .pb(px(8.))
                    .child(render_item(item))
                    .into_any_element(),
                None => div().into_any_element(),
            }
        })
        .size_full();
        pane.child(div().flex_1().min_h_0().child(items))
            .when(waiting, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(20.))
                        .pb(px(6.))
                        .text_color(color(theme::DIM))
                        .child(spinner("thinking", px(13.), theme::DIM))
                        .child("Pensando…"),
                )
            })
            .child(self.render_composer(window, cx))
    }

    /// The message box, docked under the thread. Its button sends, or stops Claude mid-turn.
    fn render_composer(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (running, closed) = self.remote().map_or((false, true), |r| (r.running, r.closed.is_some()));
        let focused = self.composer.focus_handle(cx).is_focused(window);
        let has_text = !self.composer.read(cx).text().trim().is_empty();
        let action = if running {
            div()
                .id("stop")
                .bg(color(theme::RED))
                .hover(|s| s.opacity(0.85))
                .tooltip(tooltip("Parar o Claude"))
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                .child(icon(Icon::Stop, color(theme::BG)).size(px(12.)))
        } else {
            div()
                .id("send")
                .bg(color(if has_text { theme::ACCENT } else { theme::HOVER }))
                .when(has_text, |d| {
                    d.hover(|s| s.opacity(0.85))
                        .tooltip(tooltip("Enviar (Enter)"))
                        .on_click(cx.listener(|this, _, window, cx| this.send_prompt(window, cx)))
                })
                .child(icon(Icon::ArrowUp, color(if has_text { theme::BG } else { theme::DIM })).size(px(14.)))
        };
        div().flex_none().px(px(14.)).pt(px(4.)).pb(px(14.)).child(
            div()
                .id("composer")
                .flex()
                .items_end()
                .gap(px(8.))
                .p(px(10.))
                .rounded(px(8.))
                .bg(color(theme::ELEVATED))
                .border_1()
                .border_color(color(if focused { theme::FOCUS_BORDER } else { theme::BORDER }))
                .cursor_text()
                .when(closed, |d| d.opacity(0.5))
                .on_click(cx.listener(|this, _, window, cx| this.composer.update(cx, |f, _| f.focus(window))))
                .child(
                    div()
                        .id("composer-scroll")
                        .flex_1()
                        .min_w_0()
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .text_size(theme::PROSE_TEXT)
                        .line_height(px(22.))
                        .child(self.composer.clone()),
                )
                .child(
                    action
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(px(28.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .active(|s| s.opacity(0.7)),
                ),
        )
    }
}

fn render_item(item: &ThreadItem) -> AnyElement {
    match item {
        ThreadItem::User(text) => div()
            .flex()
            .gap(px(12.))
            .child(avatar())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pt(px(2.))
                    .text_size(theme::PROSE_TEXT)
                    .line_height(px(23.))
                    .text_color(color(theme::TEXT_BRIGHT))
                    .child(text.clone()),
            )
            .into_any_element(),
        ThreadItem::Assistant(text) => render_markdown(text),
        ThreadItem::Notice { text, error } => div()
            .text_size(px(13.))
            .text_color(color(if *error { theme::RED } else { theme::MUTED }))
            .child(text.clone())
            .into_any_element(),
        ThreadItem::Tool {
            name,
            input,
            state,
            output,
            ..
        } => render_tool(name, input, *state, output),
    }
}

fn avatar() -> impl IntoElement {
    div()
        .flex_none()
        .size(px(24.))
        .rounded_full()
        .bg(color(0x3b4048))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.))
        .text_color(color(theme::TEXT_BRIGHT))
        .child(identity::machine_name().chars().next().unwrap_or('?').to_uppercase().to_string())
}

/// Paragraphs and ``` code fences; enough for Claude's replies.
fn render_markdown(text: &str) -> AnyElement {
    let mut blocks: Vec<AnyElement> = Vec::new();
    let mut prose = String::new();
    let mut code: Option<(Lang, String)> = None;
    let flush_prose = |prose: &mut String, blocks: &mut Vec<AnyElement>| {
        let p = prose.trim_matches('\n');
        if !p.is_empty() {
            blocks.push(
                div()
                    .text_size(theme::PROSE_TEXT)
                    .line_height(px(24.))
                    .text_color(color(theme::TEXT))
                    .child(p.to_string())
                    .into_any_element(),
            );
        }
        prose.clear();
    };
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        match &mut code {
            Some((lang, body)) => {
                if trimmed.starts_with("```") {
                    blocks.push(code_block(*lang, body.trim_end_matches('\n'), None));
                    code = None;
                } else {
                    body.push_str(line);
                }
            }
            None if trimmed.starts_with("```") => {
                flush_prose(&mut prose, &mut blocks);
                code = Some((Lang::from_fence(trimmed.trim_start_matches('`')), String::new()));
            }
            None => prose.push_str(line),
        }
    }
    if let Some((lang, body)) = code {
        blocks.push(code_block(lang, body.trim_end_matches('\n'), None));
    }
    flush_prose(&mut prose, &mut blocks);
    div().flex().flex_col().gap(px(10.)).children(blocks).into_any_element()
}

fn tool_label(verb: &str, target: &str, state: ToolState) -> gpui::Div {
    let verb_color = match state {
        ToolState::Failed => theme::RED,
        _ => theme::DIM,
    };
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .text_size(px(14.))
        .child(div().text_color(color(verb_color)).child(verb.to_string()))
        .child(div().min_w_0().truncate().text_color(color(theme::MUTED)).child(target.to_string()))
        .when(state == ToolState::Running, |d| {
            d.child(div().text_color(color(theme::ACCENT)).child("…"))
        })
}

fn render_tool(name: &str, input: &Value, state: ToolState, output: &str) -> AnyElement {
    let s = |k: &str| input[k].as_str().unwrap_or_default().to_string();
    let path = s("path");
    let lang = Lang::from_path(&path);
    let mut col = div().flex().flex_col().gap(px(6.));
    match name {
        "read" => {
            let range = match (input["offset"].as_u64(), input["limit"].as_u64()) {
                (Some(o), Some(l)) => format!("{path}:{o}-{}", o + l.saturating_sub(1)),
                (Some(o), None) => format!("{path}:{o}"),
                _ => path,
            };
            col = col.child(tool_label("Read", &range, state));
        }
        "list" => col = col.child(tool_label("List", if path.is_empty() { "." } else { &path }, state)),
        "edit" => {
            col = col
                .child(tool_label("Edit", &path, state))
                .child(diff_block(lang, &s("old_string"), &s("new_string")));
        }
        "write" => {
            col = col
                .child(tool_label("Write", &path, state))
                .child(code_block(lang, &s("content"), Some(theme::ADDED_BG)));
        }
        "bash" => {
            col = col
                .child(tool_label("Run", "", state))
                .child(code_block(Lang::Shell, &s("command"), None));
            if !output.is_empty() {
                col = col.child(output_block(output, state == ToolState::Failed));
            }
            return col.into_any_element();
        }
        other => col = col.child(tool_label(other, &input.to_string(), state)),
    }
    if state == ToolState::Failed && !output.is_empty() {
        col = col.child(div().text_size(px(13.)).text_color(color(theme::RED)).child(first_lines(output, 4)));
    }
    col.into_any_element()
}

/// The first `keep` lines of `text` and how many lines follow them. Thread items render on
/// every frame (hover, streaming), so they only highlight and lay out what they show: a write
/// of a large file costs its first lines, not the whole file.
fn preview(text: &str, keep: usize) -> (&str, usize) {
    let end = text.match_indices('\n').nth(keep.saturating_sub(1)).map_or(text.len(), |(i, _)| i);
    let (shown, rest) = text.split_at(end);
    let hidden = rest.strip_prefix('\n').map_or(0, |r| r.lines().count());
    (shown, hidden)
}

fn first_lines(text: &str, n: usize) -> String {
    match preview(text, n) {
        (shown, 0) => shown.to_string(),
        (shown, hidden) => format!("{shown}\n… mais {hidden} linhas"),
    }
}

fn styled_line(line: &str, spans: &[(std::ops::Range<usize>, u32)]) -> StyledText {
    StyledText::new(if line.is_empty() { " ".to_string() } else { line.to_string() }).with_highlights(
        spans
            .iter()
            .map(|(r, c)| {
                (
                    r.clone(),
                    gpui::HighlightStyle {
                        color: Some(color(*c)),
                        ..Default::default()
                    },
                )
            })
            .collect::<Vec<_>>(),
    )
}

fn code_frame(bg: Hsla) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .py(px(6.))
        .rounded(px(6.))
        .bg(bg)
        .border_1()
        .border_color(color(theme::BORDER))
        .font_family(theme::code_family())
        .text_size(theme::CODE_TEXT)
        .line_height(theme::CODE_LINE)
        .overflow_hidden()
}

/// A highlighted snippet, cut after PREVIEW_LINES lines.
fn code_block(lang: Lang, text: &str, bg: Option<u32>) -> AnyElement {
    let (shown, hidden) = preview(text, PREVIEW_LINES);
    let mut frame = code_frame(color(bg.unwrap_or(theme::BAR)));
    for (line, spans) in highlight_text(lang, shown).iter() {
        frame = frame.child(div().px(px(10.)).whitespace_nowrap().child(styled_line(line, spans)));
    }
    if hidden > 0 {
        frame = frame.child(
            div()
                .px(px(10.))
                .text_color(color(theme::DIM))
                .child(format!("… mais {hidden} linhas")),
        );
    }
    frame.into_any_element()
}

/// Removed lines on red, added lines on green, like Delta's edit cards.
fn diff_block(lang: Lang, old: &str, new: &str) -> AnyElement {
    let mut frame = code_frame(color(theme::BG)).py(px(0.));
    let mut hidden = 0;
    for (text, bg) in [(old, theme::REMOVED_BG), (new, theme::ADDED_BG)] {
        let (shown, rest) = preview(text, PREVIEW_LINES);
        hidden += rest;
        for (line, spans) in highlight_text(lang, shown).iter() {
            frame = frame.child(div().px(px(10.)).bg(color(bg)).whitespace_nowrap().child(styled_line(line, spans)));
        }
    }
    if hidden > 0 {
        frame = frame.child(
            div()
                .px(px(10.))
                .text_color(color(theme::DIM))
                .child(format!("… mais {hidden} linhas")),
        );
    }
    frame.into_any_element()
}

fn output_block(output: &str, failed: bool) -> AnyElement {
    let mut frame = code_frame(color(theme::BG)).text_size(px(13.)).line_height(px(19.));
    let (shown, hidden) = preview(output, 12);
    let text_color = color(if failed { theme::RED } else { theme::MUTED });
    for line in shown.lines() {
        frame = frame.child(
            div()
                .px(px(10.))
                .whitespace_nowrap()
                .text_color(text_color)
                .child(if line.is_empty() { " ".to_string() } else { line.to_string() }),
        );
    }
    if hidden > 0 {
        frame = frame.child(
            div()
                .px(px(10.))
                .text_color(color(theme::DIM))
                .child(format!("… mais {hidden} linhas")),
        );
    }
    frame.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_keeps_the_first_lines_and_counts_the_rest() {
        assert_eq!(preview("a\nb\nc", 2), ("a\nb", 1));
        assert_eq!(preview("a\nb\n", 2), ("a\nb", 0));
        assert_eq!(preview("a\nb", 5), ("a\nb", 0));
        assert_eq!(preview("", 3), ("", 0));
        let big: String = (0..10_000).map(|i| format!("line {i}\n")).collect();
        assert_eq!(
            preview(&big, 14),
            (big.split_at(big.match_indices('\n').nth(13).unwrap().0).0, 10_000 - 14)
        );
        assert_eq!(first_lines("x\ny\nz", 1), "x\n… mais 2 linhas");
    }
}
