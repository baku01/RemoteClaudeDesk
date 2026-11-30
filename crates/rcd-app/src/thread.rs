//! The left pane: Claude's thread when connected, the home screen (this machine's ID, its
//! activity, and the connect form) otherwise, with Delta's header and status bar.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, Hsla, SharedString, StyledText, Window};
use rcd_core::host::ActivityState;
use rcd_core::identity;
use serde_json::Value;

use crate::highlight::{highlight_text, Lang};
use crate::icons::{icon, Icon};
use crate::menus::Menu;
use crate::theme::{self, color};
use crate::ui::{enter, popover_above, spinner, status_item, tooltip};
use crate::workspace::{bar, button, header_button, ConnectState, UpdateState, Workspace, EFFORTS, MODELS};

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

impl Workspace {
    pub fn render_thread_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.render_thread_header(cx))
            .child(match &self.connect {
                ConnectState::Connected(_) => self.render_thread(window, cx).into_any_element(),
                _ => self.render_home(cx).into_any_element(),
            })
            .child(self.render_status_bar(cx))
    }

    fn render_thread_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let title: SharedString = match &self.connect {
            ConnectState::Connected(r) => r.title.clone().into(),
            ConnectState::Connecting { .. } => "Conectando…".into(),
            ConnectState::Idle { .. } => "RemoteClaudeDesk".into(),
        };
        let connected = matches!(self.connect, ConnectState::Connected(_));
        bar()
            // Room for the macOS traffic lights, which sit inside this bar.
            .pl(px(if cfg!(target_os = "macos") { 78. } else { 10. }))
            .pr(px(8.))
            .gap(px(8.))
            .child(div().flex_1().min_w_0().truncate().text_color(color(theme::TEXT)).child(title))
            .when(connected, |d| {
                d.child(
                    header_button("open-terminal", Icon::Terminal, "Terminal")
                        .on_click(cx.listener(|this, _, window, cx| this.open_terminal(window, cx))),
                )
                .child(header_button("disconnect", Icon::Unplug, "Desconectar").on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))))
            })
            .child(self.render_panel_toggles(cx))
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (machine, state): (String, String) = match &self.connect {
            ConnectState::Connected(r) if r.closed.is_some() => (r.info.name.clone(), "Encerrada".into()),
            ConnectState::Connected(r) if r.running => (r.info.name.clone(), "Executando".into()),
            ConnectState::Connected(r) => (r.info.name.clone(), "Pronto".into()),
            ConnectState::Connecting { .. } => (identity::machine_name(), "Conectando".into()),
            ConnectState::Idle { .. } => (identity::machine_name(), "Desconectado".into()),
        };
        let running = self.remote().is_some_and(|r| r.running);
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(theme::STATUS_HEIGHT)
            .px(px(10.))
            .gap(px(10.))
            .bg(color(theme::BG))
            .border_t_1()
            .border_color(color(theme::BORDER))
            .text_size(theme::UI_SMALL)
            .text_color(color(theme::MUTED))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(icon(Icon::Monitor, color(theme::MUTED)).size(px(13.)))
                    .child(div().text_color(color(theme::TEXT)).child(machine)),
            )
            .child(div().text_color(color(theme::DIM)).child(state))
            .when_some(self.hosting.as_ref(), |d, who| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_color(color(theme::YELLOW))
                        .child(icon(Icon::Shield, color(theme::YELLOW)).size(px(13.)))
                        .child(format!("{who} acessando este computador")),
                )
            })
            .child(div().flex_1())
            .child(self.render_update_status(cx))
            .when(running, |d| d.child(spinner("running", px(13.), theme::ACCENT)))
            .child(self.render_menu_trigger(Menu::Effort, Icon::Bulb, EFFORTS[self.effort_ix], "Esforço de raciocínio", cx))
            .child(self.render_menu_trigger(Menu::Model, Icon::Sparkle, MODELS[self.model_ix], "Modelo", cx))
            .child(
                // Only live while Claude works; otherwise a dim, inert glyph.
                div()
                    .id("stop")
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(22.))
                    .rounded(px(5.))
                    .when(running, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(color(theme::HOVER)))
                            .active(|s| s.bg(color(theme::SELECTED)))
                            .tooltip(tooltip("Parar o Claude"))
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                    })
                    .child(icon(Icon::Stop, color(if running { theme::RED } else { theme::DIM })).size(px(13.))),
            )
    }

    /// A status bar control that opens `kind`'s menu above it.
    fn render_menu_trigger(
        &self,
        kind: Menu,
        glyph: Icon,
        value: &'static str,
        hint: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = self.menu.as_ref().is_some_and(|m| m.kind == kind);
        let id = match kind {
            Menu::Model => "model",
            Menu::Effort => "effort",
        };
        div()
            .relative()
            .child(
                status_item(id, open)
                    .child(icon(glyph, color(if open { theme::TEXT } else { theme::MUTED })).size(px(13.)))
                    .child(value)
                    .child(icon(Icon::ChevronDown, color(theme::DIM)).size(px(11.)))
                    .when(!open, |d| d.tooltip(tooltip(hint)))
                    .on_click(cx.listener(move |this, _, window, cx| this.toggle_menu(kind, window, cx))),
            )
            .when_some(self.render_menu(kind, cx), |d, menu| d.child(popover_above(menu, true)))
    }

    fn render_update_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let item = |id: &'static str, text: String, c: u32| {
            status_item(id, false)
                .text_color(color(c))
                .child(icon(Icon::Refresh, color(c)).size(px(13.)))
                .child(text)
        };
        match &self.update {
            UpdateState::None => div().into_any_element(),
            UpdateState::Available(r) => item("update", format!("Atualizar para v{}", r.version), theme::ACCENT)
                .tooltip(tooltip("Baixar e instalar a nova versão"))
                .on_click(cx.listener(|this, _, _, cx| this.install_update(cx)))
                .into_any_element(),
            UpdateState::Installing(v) => div()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(spinner("update-spinner", px(13.), theme::MUTED))
                .child(format!("Baixando v{v}…"))
                .into_any_element(),
            UpdateState::Ready(v) => item("update", format!("Reiniciar para usar v{v}"), theme::GREEN)
                .on_click(cx.listener(|this, _, _, cx| this.restart_for_update(cx)))
                .into_any_element(),
            UpdateState::Failed(e) => item("update", format!("Falha na atualização: {e}"), theme::RED)
                .max_w(px(320.))
                .truncate()
                .into_any_element(),
        }
    }

    // ---------------------------------------------------------------------------------------
    // Home: this machine's ID and the connect form

    fn render_home(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let addresses = if self.host_addrs.is_empty() {
            "sem rede".to_string()
        } else {
            self.host_addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")
        };
        let port = self.host_port.map_or("—".into(), |p| p.to_string());
        let (connect_status, connect_error, connecting) = match &self.connect {
            ConnectState::Connecting { status, .. } => (Some(status.clone()), None, true),
            ConnectState::Idle { error } => (None, error.clone(), false),
            ConnectState::Connected(_) => (None, None, false),
        };

        div().id("home").flex_1().min_h_0().overflow_y_scroll().child(
            div()
                .flex()
                .flex_col()
                .gap(px(18.))
                .p(px(24.))
                .max_w(px(640.))
                // This machine
                .child(
                    card()
                        .child(section_title("Este computador"))
                        .child(div().text_size(px(12.)).text_color(color(theme::MUTED)).child("Seu ID"))
                        .child(
                            div()
                                .font_family(theme::code_family())
                                .text_size(px(30.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color(theme::TEXT_BRIGHT))
                                .child(identity::format_id(&self.my_id)),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(color(theme::MUTED))
                                .child(format!("Endereços: {addresses} · porta {port}")),
                        )
                        .child(match &self.hosting {
                            Some(who) => div()
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .child(dot(theme::YELLOW))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_color(color(theme::TEXT))
                                        .child(format!("{who} está acessando este computador")),
                                )
                                .child(
                                    button("end-hosting", "Encerrar sessão", false)
                                        .on_click(cx.listener(|this, _, _, cx| this.end_hosting(cx))),
                                )
                                .into_any_element(),
                            None => div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(dot(theme::GREEN))
                                .child(
                                    div()
                                        .text_color(color(theme::MUTED))
                                        .child("Aguardando conexões. Cada pedido precisa da sua aprovação."),
                                )
                                .into_any_element(),
                        })
                        .when_some(self.host_error.as_ref(), |d, e| {
                            d.child(div().text_size(px(12.)).text_color(color(theme::RED)).child(e.clone()))
                        }),
                )
                // Accessing another machine
                .child(
                    card()
                        .child(section_title("Acessar outro computador"))
                        .child(field("ID remoto", self.id_field.clone().into_any_element()))
                        .child(field("Endereço", self.addr_field.clone().into_any_element()))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .child(if connecting {
                                    button("cancel-connect", "Cancelar", false)
                                        .on_click(cx.listener(|this, _, _, cx| this.cancel_connect(cx)))
                                        .into_any_element()
                                } else {
                                    button("connect", "Conectar", true)
                                        .on_click(cx.listener(|this, _, window, cx| this.start_connect(window, cx)))
                                        .into_any_element()
                                })
                                .when_some(connect_status, |d, s| d.child(div().text_color(color(theme::MUTED)).child(s)))
                                .when_some(connect_error, |d, e| d.child(div().flex_1().text_color(color(theme::RED)).child(e))),
                        )
                        .child(div().text_size(px(12.)).text_color(color(theme::DIM)).child(format!(
                            "O Claude roda nesta máquina pelo proxy local ({}) e executa as ferramentas no computador remoto.",
                            rcd_core::agent::AgentConfig::from_env().base_url
                        ))),
                )
                // What others did on this machine
                .when(!self.host_log.is_empty(), |d| {
                    d.child(
                        card()
                            .child(section_title("Atividade neste computador"))
                            .children(self.host_log.iter().rev().take(200).map(|a| {
                                let (mark, c) = match a.state {
                                    ActivityState::Running => ("…", theme::ACCENT),
                                    ActivityState::Done => ("✓", theme::GREEN),
                                    ActivityState::Failed => ("✕", theme::RED),
                                    ActivityState::Info => ("•", theme::DIM),
                                };
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .text_size(px(12.))
                                    .child(div().w(px(12.)).text_color(color(c)).child(mark))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(theme::code_family())
                                            .text_color(color(theme::TEXT))
                                            .child(a.text.clone()),
                                    )
                            })),
                    )
                }),
        )
    }

    // ---------------------------------------------------------------------------------------
    // The conversation

    fn render_thread(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let remote = self.remote().expect("connected");
        let waiting = remote.running
            && !matches!(
                remote.thread.last(),
                Some(ThreadItem::Assistant(_))
                    | Some(ThreadItem::Tool {
                        state: ToolState::Running,
                        ..
                    })
            );
        let can_type = remote.closed.is_none();
        div()
            .id("thread")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.thread_scroll)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .px(px(20.))
                    .py(px(16.))
                    // Each item fades in once, when it first appears.
                    .children(
                        remote
                            .thread
                            .iter()
                            .enumerate()
                            .map(|(ix, item)| enter(div().child(render_item(item)), ("item", ix), 4.)),
                    )
                    .when(waiting, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .text_color(color(theme::DIM))
                                .italic()
                                .child(spinner("thinking", px(13.), theme::DIM))
                                .child("Pensando…"),
                        )
                    })
                    .when(can_type, |d| {
                        // The next message is written in place, at the end of the thread.
                        d.child(
                            div().flex().gap(px(12.)).pt(px(4.)).child(avatar()).child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .pt(px(2.))
                                    .text_size(theme::PROSE_TEXT)
                                    .line_height(px(23.))
                                    .child(self.composer.clone()),
                            ),
                        )
                    })
                    .child(div().h(px(40.))),
            )
            .on_click(cx.listener(|this, _, window, cx| {
                this.composer.update(cx, |f, _| f.focus(window));
            }))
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

fn card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(18.))
        .rounded(px(8.))
        .bg(color(theme::BAR))
        .border_1()
        .border_color(color(theme::BORDER))
}

fn section_title(text: &'static str) -> impl IntoElement {
    div()
        .text_size(px(13.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color(theme::TEXT_BRIGHT))
        .child(text)
}

fn field(label: &'static str, input: AnyElement) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .child(div().w(px(90.)).flex_none().text_color(color(theme::MUTED)).child(label))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h(px(32.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .bg(color(theme::BG))
                .border_1()
                .border_color(color(theme::BORDER))
                .text_size(px(14.))
                .child(input),
        )
}

fn dot(c: u32) -> impl IntoElement {
    div().size(px(8.)).flex_none().rounded_full().bg(color(c))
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
