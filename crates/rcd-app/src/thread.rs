//! The left pane: Claude's conversation thread with live streaming Thinking blocks, rich
//! selectable Markdown, interactive collapsible tool cards, connected welcome state, and an
//! integrated composer with model & reasoning effort controls.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    div, list, prelude::*, px, AnyElement, ClipboardItem, Context, Entity, Focusable, FontWeight, Hsla, ListAlignment, ListOffset,
    ListState, SharedString, WeakEntity, Window,
};
use rcd_core::identity;
use serde_json::Value;

use crate::highlight::Lang;
use crate::icons::{icon, Icon};
use crate::markdown::{highlighted_multiline, render_markdown};
use crate::menus::{access_color, access_icon, Menu};
use crate::selectable_text::{selection_key, SelectableText, TextSelection};
use crate::theme::{self, color};
use crate::ui::{badge, icon_button, popover_above, pulse_dot, spinner, tooltip, Ellipsis as _};
use crate::workspace::{bar, header_button, Workspace, EFFORTS};
use rcd_core::protocol::Access;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Done,
    Failed,
}

pub enum ThreadItem {
    User {
        text: String,
        /// Attached to the prompt.
        images: Vec<Arc<gpui::Image>>,
    },
    Thinking {
        text: String,
        finished: bool,
        collapsed: bool,
        started_at: Instant,
        duration: Option<Duration>,
    },
    Assistant(String),
    Tool {
        id: String,
        name: String,
        input: Value,
        state: ToolState,
        output: String,
        /// The image Claude was given (a screenshot, or an image file it read).
        image: Option<Arc<gpui::Image>>,
        expanded: bool,
    },
    Notice {
        text: String,
        error: bool,
    },
    /// Tokens spent by the turn that just ended (`usage_line`).
    Usage(String),
}

const PREVIEW_LINES: usize = 12;

/// The conversation and the virtualized list that displays it.
pub struct Thread {
    items: Vec<ThreadItem>,
    list: ListState,
}

impl Default for Thread {
    fn default() -> Self {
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

    /// Changes an item in place (streamed text/thinking, tool result, collapse toggle) and
    /// re-measures only that item.
    pub fn update(&mut self, ix: usize, f: impl FnOnce(&mut ThreadItem)) {
        if let Some(item) = self.items.get_mut(ix) {
            f(item);
            self.list.splice(ix..ix + 1, 1);
        }
    }

    pub fn clear(&mut self) {
        let len = self.items.len();
        self.items.clear();
        if len > 0 {
            self.list.splice(0..len, 0);
        }
    }

    pub fn rposition(&self, pred: impl Fn(&ThreadItem) -> bool) -> Option<usize> {
        self.items.iter().rposition(pred)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn has_conversation(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i, ThreadItem::User { .. } | ThreadItem::Assistant(_) | ThreadItem::Thinking { .. }))
    }

    pub fn item(&self, ix: usize) -> Option<&ThreadItem> {
        self.items.get(ix)
    }

    pub fn list_state(&self) -> ListState {
        self.list.clone()
    }

    /// A saved conversation as the thread showed it (see `history::transcript`): thinking
    /// collapsed, tool cards closed, a call that never got its result marked as interrupted.
    pub fn from_transcript(entries: Vec<rcd_core::history::Entry>) -> Self {
        use rcd_core::history::Entry;
        let mut thread = Self::default();
        for entry in entries {
            thread.push(match entry {
                Entry::User { text, images } => ThreadItem::User {
                    text,
                    images: images.iter().filter_map(crate::sessions::preview).collect(),
                },
                Entry::Thinking(text) => ThreadItem::Thinking {
                    text,
                    finished: true,
                    collapsed: true,
                    started_at: Instant::now(),
                    duration: None,
                },
                Entry::Assistant(text) => ThreadItem::Assistant(text),
                Entry::Tool { id, name, input, result } => {
                    let (state, output, image) = match result {
                        Some(r) => (
                            if r.ok { ToolState::Done } else { ToolState::Failed },
                            r.output,
                            r.image.as_ref().and_then(crate::sessions::preview),
                        ),
                        None => (ToolState::Failed, "Interrompido antes de terminar.".to_string(), None),
                    };
                    ThreadItem::Tool {
                        id,
                        name,
                        input,
                        state,
                        output,
                        image,
                        expanded: false,
                    }
                }
            });
        }
        thread
    }

    pub fn scroll_to_end(&self) {
        self.list.scroll_to(ListOffset {
            item_ix: self.items.len(),
            offset_in_item: px(0.),
        });
    }
}

impl Workspace {
    /// The thread on screen: the session's, or the saved conversation open on the home screen.
    fn shown_thread_mut(&mut self) -> Option<&mut Thread> {
        match &mut self.connect {
            crate::workspace::ConnectState::Connected(remote) => Some(&mut remote.thread),
            _ => self.history_view.as_mut().map(|v| &mut v.thread),
        }
    }

    pub fn toggle_thinking_collapsed(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(thread) = self.shown_thread_mut() {
            thread.update(ix, |item| {
                if let ThreadItem::Thinking { collapsed, .. } = item {
                    *collapsed = !*collapsed;
                }
            });
        }
        cx.notify();
    }

    pub fn toggle_tool_expanded(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(thread) = self.shown_thread_mut() {
            thread.update(ix, |item| {
                if let ThreadItem::Tool { expanded, .. } = item {
                    *expanded = !*expanded;
                }
            });
        }
        cx.notify();
    }

    /// The left pane: header, virtualized conversation (or welcome card), and composer.
    pub fn render_thread_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = div().flex().flex_col().flex_1().min_w_0().h_full().bg(color(theme::BG));
        let Some(remote) = self.remote() else { return pane };

        let has_conversation = remote.thread.has_conversation();
        let running = remote.running;
        let waiting = running
            && !matches!(
                remote.thread.last(),
                Some(ThreadItem::Assistant(_))
                    | Some(ThreadItem::Thinking { finished: false, .. })
                    | Some(ThreadItem::Tool {
                        state: ToolState::Running,
                        ..
                    })
            );

        let header = bar()
            .pl(px(14.))
            .pr(px(8.))
            .gap(px(8.))
            .child(icon(Icon::Sparkle, color(theme::ACCENT)).size(px(13.)))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color(theme::TEXT_BRIGHT))
                    .child("Conversa"),
            )
            .when(running, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(5.))
                        .px(px(6.))
                        .h(px(20.))
                        .rounded(px(4.))
                        .whitespace_nowrap()
                        .bg(color(theme::HOVER))
                        .text_size(px(11.))
                        .text_color(color(theme::ACCENT))
                        .child(spinner("thread-running", px(11.), theme::ACCENT))
                        .child("Em andamento"),
                )
            })
            .child(div().flex_1())
            .when(has_conversation, |d| {
                d.child(
                    icon_button("scroll-bottom", Icon::ArrowDown, false)
                        .tooltip(tooltip("Ir para a última mensagem"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(r) = this.remote() {
                                r.thread.scroll_to_end();
                            }
                            cx.notify();
                        })),
                )
                .child(
                    header_button("new-conversation", Icon::Plus, "Nova")
                        .tooltip(tooltip("Iniciar uma nova conversa nesta mesma máquina remota"))
                        .on_click(cx.listener(|this, _, window, cx| this.new_conversation(window, cx))),
                )
            });

        let body: AnyElement = if !has_conversation {
            self.render_thread_welcome(cx).into_any_element()
        } else {
            let this = cx.entity().downgrade();
            let selection = self.selection.clone();
            let items = list(remote.thread.list.clone(), move |ix, _, cx| {
                let Some(workspace) = this.upgrade() else {
                    return div().into_any_element();
                };
                let ws = workspace.read(cx);
                match ws.remote().and_then(|r| r.thread.items.get(ix)) {
                    Some(item) => div()
                        .px(px(18.))
                        .pt(px(if ix == 0 { 16. } else { 6. }))
                        .pb(px(8.))
                        .child(render_item(ix, item, &this, &selection))
                        .into_any_element(),
                    None => div().into_any_element(),
                }
            })
            .size_full();
            div().flex_1().min_h_0().child(items).into_any_element()
        };

        pane.child(header)
            .child(body)
            .when(waiting, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(20.))
                        .py(px(6.))
                        .text_size(theme::UI_SMALL)
                        .text_color(color(theme::MUTED))
                        .child(spinner("thinking-wait", px(13.), theme::ACCENT))
                        .child("Aguardando resposta do Claude…"),
                )
            })
            .child(self.render_composer(window, cx))
    }

    fn render_thread_welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(remote) = self.remote() else {
            return div().id("thread-welcome").flex_1();
        };
        let name = remote.info.name.clone();
        let os = remote.info.os.clone();
        let root = remote.info.root.clone();
        let path_label = remote.session.path().label().to_string();
        let code = remote.session.code().to_string();
        let screen = remote.info.screen;
        let closed = remote.closed.clone();

        let mut suggestions = vec![
            "Explorar a estrutura deste diretório e resumir o projeto",
            "Verificar o git status e as alterações recentes",
            "Listar os principais arquivos de configuração",
        ];
        if screen {
            suggestions.push("Ver quais janelas estão abertas na tela remota");
        }

        div().id("thread-welcome").flex_1().min_h_0().overflow_y_scroll().child(
            div()
                .flex()
                .flex_col()
                .gap(px(16.))
                .px(px(22.))
                .py(px(28.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .p(px(16.))
                        .rounded(px(10.))
                        .bg(color(theme::CARD))
                        .border_1()
                        .border_color(color(theme::BORDER))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(8.))
                                .child(div().size(px(8.)).rounded_full().bg(color(if closed.is_some() {
                                    theme::RED
                                } else {
                                    theme::GREEN
                                })))
                                .child(
                                    div()
                                        .min_w_0()
                                        .ellipsis()
                                        .text_size(px(15.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(color(theme::TEXT_BRIGHT))
                                        .child(format!("Conectado a {name}")),
                                )
                                .child(badge(None, format!("{os} · {path_label}"), theme::MUTED, theme::HOVER, None))
                                .when(screen, |d| {
                                    d.child(badge(
                                        Some(Icon::Monitor),
                                        "Controle de tela",
                                        theme::YELLOW,
                                        theme::WARNING_BG,
                                        Some(theme::YELLOW),
                                    ))
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(theme::UI_SMALL)
                                .text_color(color(theme::MUTED))
                                .child(icon(Icon::Folder, color(theme::DIM)).size(px(13.)))
                                .child(div().flex_1().font_family(theme::code_family()).min_w_0().ellipsis().child(root)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(11.5))
                                .text_color(color(theme::DIM))
                                .child(icon(Icon::Shield, color(theme::GREEN)).size(px(12.)))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(format!("Conexão direta criptografada · Código {code}")),
                                ),
                        ),
                )
                .when_some(closed, |d, reason| {
                    d.child(
                        div()
                            .p(px(12.))
                            .rounded(px(8.))
                            .bg(color(theme::REMOVED_BG))
                            .text_size(theme::UI_TEXT)
                            .text_color(color(theme::TEXT))
                            .child(format!("Sessão encerrada: {reason}")),
                    )
                })
                .when(remote.closed.is_none(), |d| {
                    d.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(theme::UI_SMALL)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(color(theme::MUTED))
                                    .child("Sugestões para começar"),
                            )
                            .children(suggestions.into_iter().enumerate().map(|(i, prompt)| {
                                div()
                                    .id(("starter-prompt", i))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .px(px(12.))
                                    .py(px(9.))
                                    .rounded(px(7.))
                                    .bg(color(theme::BAR))
                                    .border_1()
                                    .border_color(color(theme::BORDER))
                                    .cursor_pointer()
                                    .text_size(theme::UI_TEXT)
                                    .text_color(color(theme::TEXT))
                                    .hover(|s| {
                                        s.bg(color(theme::HOVER))
                                            .border_color(color(theme::BORDER_STRONG))
                                            .text_color(color(theme::TEXT_BRIGHT))
                                    })
                                    .active(|s| s.bg(color(theme::SELECTED)))
                                    .child(icon(Icon::Sparkle, color(theme::ACCENT)).size(px(13.)))
                                    .child(div().flex_1().min_w_0().child(prompt))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.composer.update(cx, |f, cx| f.set_text(prompt, cx));
                                        this.send_prompt(window, cx);
                                    }))
                            })),
                    )
                }),
        )
    }

    /// The message box docked under the thread, with integrated Model & Effort pickers.
    fn render_composer(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (running, closed) = self.remote().map_or((false, true), |r| (r.running, r.closed.is_some()));
        let focused = self.composer.focus_handle(cx).is_focused(window);
        let has_text = !self.composer.read(cx).text().trim().is_empty() || !self.attachments.is_empty();
        let has_text = has_text && self.attaching == 0;

        let action_enabled = running || (has_text && !closed);
        let action = if running {
            div()
                .id("stop")
                .bg(color(theme::RED))
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .active(|s| s.opacity(0.7))
                .tooltip(tooltip("Parar o Claude"))
                .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                .child(icon(Icon::Stop, color(theme::BG)).size(px(11.)))
        } else {
            div()
                .id("send")
                .bg(color(if action_enabled { theme::ACCENT } else { theme::HOVER }))
                .when(action_enabled, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .active(|s| s.opacity(0.7))
                        .tooltip(tooltip("Enviar mensagem (Enter)"))
                        .on_click(cx.listener(|this, _, window, cx| this.send_prompt(window, cx)))
                })
                .when(!action_enabled, |d| d.cursor_default())
                .child(icon(Icon::ArrowUp, color(if action_enabled { 0x1b1d22 } else { theme::DIM })).size(px(14.)))
        };

        div().flex_none().px(px(14.)).pt(px(6.)).pb(px(14.)).child(
            div()
                .id("composer")
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(10.))
                .rounded(px(10.))
                .bg(color(theme::ELEVATED))
                .border_1()
                .border_color(color(if focused { theme::FOCUS_BORDER } else { theme::BORDER }))
                .when(closed, |d| d.opacity(0.55))
                // Image files dropped from Finder or Explorer are attached to the prompt.
                .when(!closed, |d| {
                    d.drag_over::<gpui::ExternalPaths>(|style, _, _, _| style.border_color(color(theme::ACCENT)).bg(color(theme::HOVER)))
                        .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                            this.attach_paths(paths.paths().to_vec(), cx);
                        }))
                })
                .when_some(self.render_attachments(cx), |d, row| d.child(row))
                .child(
                    div()
                        .id("composer-scroll")
                        .w_full()
                        .min_h(px(28.))
                        .max_h(px(200.))
                        .overflow_y_scroll()
                        .cursor_text()
                        .text_size(theme::PROSE_TEXT)
                        .line_height(px(21.))
                        .on_click(cx.listener(|this, _, window, cx| this.composer.update(cx, |f, _| f.focus(window))))
                        .child(self.composer.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .pt(px(2.))
                        .child(
                            icon_button("composer-attach", Icon::Image, false)
                                .bg(color(theme::BAR))
                                .border_1()
                                .border_color(color(theme::BORDER))
                                .tooltip(tooltip("Anexar imagens (ou cole com ⌘V / Ctrl+V, ou arraste para cá)"))
                                .when(!closed, |d| d.on_click(cx.listener(|this, _, _, cx| this.pick_attachments(cx))))
                                .when(closed, |d| d.cursor_default()),
                        )
                        .child(self.render_composer_menu(Menu::Model, Icon::Sparkle, self.model_name(), "Modelo do Claude", cx))
                        .child(self.render_composer_menu(
                            Menu::Effort,
                            Icon::Bulb,
                            EFFORTS[self.effort()].into(),
                            "Esforço de raciocínio (thinking)",
                            cx,
                        ))
                        .child(self.render_composer_menu(
                            Menu::Access,
                            access_icon(self.access),
                            self.access.label().into(),
                            "O que o Claude pode fazer no computador remoto",
                            cx,
                        ))
                        .child(div().flex_1().min_w_0())
                        .child(
                            div()
                                .id("composer-newline-hint")
                                .flex_none()
                                .whitespace_nowrap()
                                .text_size(px(11.))
                                .text_color(color(theme::DIM))
                                .tooltip(tooltip("Shift+Enter para quebrar linha · Enter para enviar"))
                                .child("⇧↵ linha"),
                        )
                        .child(
                            action
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(26.))
                                .rounded(px(6.)),
                        ),
                ),
        )
    }

    fn render_composer_menu(
        &self,
        kind: Menu,
        glyph: Icon,
        value: SharedString,
        hint: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = self.menu.as_ref().is_some_and(|m| m.kind == kind);
        let id = match kind {
            Menu::Model => "composer-model",
            Menu::Effort => "composer-effort",
            Menu::Access => "composer-access",
        };
        let warn_access = kind == Menu::Access && self.access == Access::FullAccess;
        let icon_color = match kind {
            Menu::Access => access_color(self.access),
            _ if open => theme::ACCENT,
            _ => theme::MUTED,
        };
        let (bg, border, fg) = if open {
            (theme::HOVER_STRONG, theme::BORDER_STRONG, theme::TEXT_BRIGHT)
        } else if warn_access {
            (theme::WARNING_BG, theme::YELLOW, theme::YELLOW)
        } else {
            (theme::BAR, theme::BORDER, theme::MUTED)
        };
        div()
            .relative()
            .child(
                div()
                    .id(id)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.))
                    .h(px(24.))
                    .px(px(7.))
                    .rounded(px(5.))
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(color(fg))
                    .bg(color(bg))
                    .border_1()
                    .border_color(color(border))
                    .hover(|s| s.bg(color(theme::HOVER_STRONG)).text_color(color(theme::TEXT_BRIGHT)))
                    .active(|s| s.bg(color(theme::SELECTED)))
                    .when(!open, |d| d.tooltip(tooltip(hint)))
                    .child(icon(glyph, color(icon_color)).size(px(12.)))
                    .child(value)
                    .child(icon(Icon::ChevronDown, color(if warn_access { theme::YELLOW } else { theme::DIM })).size(px(10.)))
                    .on_click(cx.listener(move |this, _, window, cx| this.toggle_menu(kind, window, cx))),
            )
            .when_some(self.render_menu(kind, cx), |d, menu| d.child(popover_above(menu, false)))
    }
}

pub(crate) fn render_item(ix: usize, item: &ThreadItem, ws: &WeakEntity<Workspace>, selection: &Entity<TextSelection>) -> AnyElement {
    match item {
        ThreadItem::User { text, images } => render_user_message(ix, text, images, ws, selection),
        ThreadItem::Thinking {
            text,
            finished,
            collapsed,
            started_at,
            duration,
        } => render_thinking_block(ix, text, *finished, *collapsed, *started_at, *duration, ws, selection),
        ThreadItem::Assistant(text) => render_assistant_message(ix, text, ws, selection),
        ThreadItem::Notice { text, error } => render_notice(ix, text, *error, selection),
        // Right-aligned and as wide as its text, but never wider than the thread: in a narrow
        // pane the text wraps instead of running off the left edge.
        ThreadItem::Usage(text) => div()
            .flex()
            .justify_end()
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_start()
                    .gap(px(5.))
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .bg(color(theme::BAR))
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .text_size(px(11.))
                    .line_height(px(15.))
                    .text_color(color(theme::MUTED))
                    .child(
                        // As tall as the first line, so the icon stays beside it when the text wraps.
                        div()
                            .flex_none()
                            .h(px(15.))
                            .flex()
                            .items_center()
                            .child(icon(Icon::Sparkle, color(theme::DIM)).size(px(10.))),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .child(SelectableText::new(selection_key(("usage", ix)), text.clone(), selection.clone())),
                    ),
            )
            .into_any_element(),
        ThreadItem::Tool {
            name,
            input,
            state,
            output,
            image,
            expanded,
            ..
        } => render_tool(ix, name, input, *state, output, image.as_ref(), *expanded, ws, selection),
    }
}

fn render_user_message(
    ix: usize,
    text: &str,
    images: &[Arc<gpui::Image>],
    ws: &WeakEntity<Workspace>,
    selection: &Entity<TextSelection>,
) -> AnyElement {
    let copy_text = text.to_string();
    let sel_id = selection_key(("user", ix));
    let pictures = (!images.is_empty()).then(|| {
        div()
            .flex()
            .flex_wrap()
            .gap(px(6.))
            .children(images.iter().enumerate().map(|(n, picture)| {
                let ws = ws.clone();
                let pic = picture.clone();
                div()
                    .id(("user-image", ix * 64 + n))
                    .size(px(84.))
                    .rounded(px(6.))
                    .overflow_hidden()
                    .bg(color(0x16181d))
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .cursor_pointer()
                    .hover(|s| s.border_color(color(theme::ACCENT)))
                    .tooltip(tooltip("Clique para ampliar"))
                    .on_click(move |_, _, cx| {
                        let _ = ws.update(cx, |w, cx| w.open_lightbox(pic.clone(), "Imagem anexada", cx));
                    })
                    .child(gpui::img(picture.clone()).size_full().object_fit(gpui::ObjectFit::Cover))
            }))
    });
    div()
        .id(("user-msg", ix))
        .group("msg")
        .flex()
        .items_start()
        .gap(px(10.))
        .p(px(12.))
        .rounded(px(8.))
        .bg(color(theme::CARD))
        .border_1()
        .border_color(color(theme::BORDER))
        .child(avatar())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pt(px(1.))
                .text_size(theme::PROSE_TEXT)
                .line_height(px(22.))
                .text_color(color(theme::TEXT_BRIGHT))
                .flex()
                .flex_col()
                .gap(px(8.))
                .when_some(pictures, |d, p| d.child(p))
                .when(!text.is_empty(), |d| {
                    d.child(SelectableText::new(sel_id, text.to_string(), selection.clone()))
                }),
        )
        .when(!copy_text.is_empty(), |d| {
            d.child(copy_pill(("copy-user", ix), copy_text, "Mensagem copiada", ws))
        })
        .into_any_element()
}

fn render_assistant_message(ix: usize, text: &str, ws: &WeakEntity<Workspace>, selection: &Entity<TextSelection>) -> AnyElement {
    let copy_text = text.to_string();
    div()
        .id(("assistant-msg", ix))
        .group("msg")
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color(theme::MUTED))
                        .child(icon(Icon::Sparkle, color(theme::ACCENT)).size(px(12.)))
                        .child("Claude"),
                )
                .child(copy_pill(("copy-assistant", ix), copy_text, "Resposta copiada", ws)),
        )
        .child(render_markdown(ix, text, ws, selection))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_thinking_block(
    ix: usize,
    text: &str,
    finished: bool,
    collapsed: bool,
    started_at: Instant,
    duration: Option<Duration>,
    ws: &WeakEntity<Workspace>,
    selection: &Entity<TextSelection>,
) -> AnyElement {
    let elapsed = duration.unwrap_or_else(|| started_at.elapsed());
    let secs = elapsed.as_secs_f32();
    let label = if !finished {
        if secs >= 1.0 {
            format!("Pensando… ({:.0}s)", secs)
        } else {
            "Pensando…".to_string()
        }
    } else if secs >= 0.1 {
        format!("Pensamento · {:.1}s", secs)
    } else {
        "Pensamento".to_string()
    };

    let ws_toggle = ws.clone();
    let sel_id = selection_key(("thinking", ix));
    let copy_text = text.to_string();
    let trimmed = text.trim();
    let preview_line = trimmed.lines().next().unwrap_or("");
    let border_accent = if !finished { theme::PURPLE } else { theme::BORDER_STRONG };

    div()
        .id(("thinking-card", ix))
        .group("msg")
        .flex()
        .flex_col()
        .rounded(px(7.))
        .bg(color(theme::THINKING_BG))
        .border_1()
        .border_color(color(border_accent))
        .overflow_hidden()
        .child(
            div()
                .id(("thinking-header", ix))
                .flex()
                .items_center()
                .gap(px(7.))
                .px(px(10.))
                .py(px(7.))
                .cursor_pointer()
                .hover(|s| s.bg(color(theme::HOVER)))
                .child(icon(if collapsed { Icon::ChevronRight } else { Icon::ChevronDown }, color(theme::MUTED)).size(px(12.)))
                .child(if !finished {
                    spinner(("thinking-spin", ix), px(12.), theme::PURPLE).into_any_element()
                } else {
                    icon(Icon::Bulb, color(theme::PURPLE)).size(px(12.)).into_any_element()
                })
                .child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(color(if !finished { theme::TEXT_BRIGHT } else { theme::MUTED }))
                        .child(label),
                )
                .when(collapsed && !preview_line.is_empty(), |d| {
                    d.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .ellipsis()
                            .text_size(px(12.))
                            .italic()
                            .text_color(color(theme::DIM))
                            .child(preview_line.to_string()),
                    )
                })
                .when(!collapsed || preview_line.is_empty(), |d| d.child(div().flex_1()))
                .when(!trimmed.is_empty(), |d| {
                    d.child(copy_pill(("copy-thinking", ix), copy_text, "Pensamento copiado", ws))
                })
                .on_click(move |_, _, cx| {
                    let _ = ws_toggle.update(cx, |w, cx| w.toggle_thinking_collapsed(ix, cx));
                }),
        )
        .when(!collapsed, |d| {
            let body_text = if trimmed.is_empty() {
                if finished {
                    "(sem texto de pensamento retornado)".to_string()
                } else {
                    "Raciocinando…".to_string()
                }
            } else {
                trimmed.to_string()
            };
            d.child(
                div()
                    .px(px(12.))
                    .pt(px(2.))
                    .pb(px(10.))
                    .border_t_1()
                    .border_color(color(theme::BORDER))
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .italic()
                    .text_color(color(theme::MUTED))
                    .child(SelectableText::new(sel_id, body_text, selection.clone())),
            )
        })
        .into_any_element()
}

/// `Turno: 24,1 mil tokens de entrada (91% do cache), 1,2 mil de saída, 3 pedidos · Conversa: ...`.
/// Cache reads cost a tenth of other input, so the cached share is what tells a cheap turn.
pub fn usage_line(turn: &rcd_core::agent::Usage, requests: u32, conversation: &rcd_core::agent::Usage) -> String {
    let part = |u: &rcd_core::agent::Usage| {
        let input = u.total_input();
        let cached = (u.cache_read * 100)
            .checked_div(input)
            .map(|percent| format!(" ({percent}% do cache)"))
            .unwrap_or_default();
        format!("{} tokens de entrada{cached}, {} de saída", tokens(input), tokens(u.output))
    };
    let requests = if requests == 1 {
        "1 pedido".to_string()
    } else {
        format!("{requests} pedidos")
    };
    format!("Turno: {}, {requests} · Conversa: {}", part(turn), part(conversation))
}

/// `850`, `12,3 mil`, `1,2 mi`.
pub fn tokens(n: u64) -> String {
    let short = |value: f64, unit: &str| format!("{value:.1} {unit}").replace('.', ",");
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => short(n as f64 / 1e3, "mil"),
        _ => short(n as f64 / 1e6, "mi"),
    }
}

fn render_notice(ix: usize, text: &str, error: bool, selection: &Entity<TextSelection>) -> AnyElement {
    let sel_id = selection_key(("notice", ix));
    div()
        .flex()
        .items_start()
        .gap(px(8.))
        .px(px(10.))
        .py(px(8.))
        .rounded(px(6.))
        .bg(color(if error { theme::REMOVED_BG } else { theme::CARD }))
        .border_1()
        .border_color(color(if error { theme::RED } else { theme::BORDER }))
        .text_size(theme::UI_TEXT)
        .line_height(px(19.))
        .text_color(color(if error { theme::TEXT_BRIGHT } else { theme::MUTED }))
        .when(error, |d| {
            d.child(div().pt(px(2.)).child(icon(Icon::Close, color(theme::RED)).size(px(13.))))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(SelectableText::new(sel_id, text.to_string(), selection.clone())),
        )
        .into_any_element()
}

fn copy_pill(id: impl Into<gpui::ElementId>, text: String, toast_msg: &'static str, ws: &WeakEntity<Workspace>) -> impl IntoElement {
    let ws = ws.clone();
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.))
        .px(px(6.))
        .h(px(20.))
        .rounded(px(4.))
        .invisible()
        .group_hover("msg", |s| s.visible())
        .cursor_pointer()
        .text_size(px(11.))
        .text_color(color(theme::MUTED))
        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT_BRIGHT)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .tooltip(tooltip("Copiar texto"))
        .child(icon(Icon::Copy, color(theme::MUTED)).size(px(11.)))
        .child("Copiar")
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            if ws.update(cx, |w, cx| w.copy_with_toast(text.clone(), toast_msg, cx)).is_err() {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
            }
        })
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
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color(theme::TEXT_BRIGHT))
        .child(identity::machine_name().chars().next().unwrap_or('?').to_uppercase().to_string())
}

// -------------------------------------------------------------------------------------------
// Interactive Tool Cards

#[allow(clippy::too_many_arguments)]
fn render_tool(
    ix: usize,
    name: &str,
    input: &Value,
    state: ToolState,
    output: &str,
    image: Option<&Arc<gpui::Image>>,
    expanded: bool,
    ws: &WeakEntity<Workspace>,
    selection: &Entity<TextSelection>,
) -> AnyElement {
    let s = |k: &str| input[k].as_str().unwrap_or_default().to_string();
    let path = s("path");
    let lang = Lang::from_path(&path);

    let (badge_label, badge_icon, target, openable_path) = match name {
        "read" => {
            let range = match (input["offset"].as_u64(), input["limit"].as_u64()) {
                (Some(o), Some(l)) => format!("{path}:{o}-{}", o + l.saturating_sub(1)),
                (Some(o), None) => format!("{path}:{o}"),
                _ => path.clone(),
            };
            let openable = (!path.is_empty() && !path.contains(".claude-code-proxy")).then(|| path.clone());
            ("Ler", Some(Icon::File), range, openable)
        }
        "list" => (
            "Listar",
            Some(Icon::Folder),
            if path.is_empty() { ".".into() } else { path.clone() },
            None,
        ),
        "edit" => ("Editar", Some(Icon::File), path.clone(), (!path.is_empty()).then(|| path.clone())),
        "write" => ("Escrever", Some(Icon::File), path.clone(), (!path.is_empty()).then(|| path.clone())),
        "bash" => {
            let cmd = s("command");
            let first = cmd.lines().next().unwrap_or("").to_string();
            ("Comando", Some(Icon::Terminal), first, None)
        }
        "screen_state" | "screenshot" | "screen_act" => {
            let (label, glyph) = match name {
                "screen_state" => ("Tela", Icon::Monitor),
                "screenshot" => ("Captura", Icon::Camera),
                _ => ("Ação na tela", Icon::Cursor),
            };
            // The host's activity log line, without its "tela: " prefix.
            let what = rcd_core::protocol::Op::from_tool_call(name, input)
                .map(|op| op.summary().trim_start_matches("tela: ").to_string())
                .unwrap_or_else(|_| input.to_string());
            (label, Some(glyph), what, None)
        }
        "grep" => (
            "Buscar",
            Some(Icon::Search),
            format!("\"{}\" em {}", s("pattern"), or_dot(s("path"))),
            None,
        ),
        "glob" => (
            "Arquivos",
            Some(Icon::Search),
            format!("{} em {}", s("pattern"), or_dot(s("path"))),
            None,
        ),
        "xlsx_read" | "xlsx_write" => {
            let label = if name == "xlsx_read" { "Planilha" } else { "Editar planilha" };
            let what = rcd_core::protocol::Op::from_tool_call(name, input)
                .map(|op| op.summary().trim_start_matches("planilha ").to_string())
                .unwrap_or_else(|_| path.clone());
            // Binary files: the editor cannot show them.
            (label, Some(Icon::Table), what, None)
        }
        "docx_write" => ("Documento", Some(Icon::File), path.clone(), None),
        "todo" => {
            let items = input["items"].as_array().map_or(0, Vec::len);
            let done = input["items"]
                .as_array()
                .map_or(0, |a| a.iter().filter(|i| i["status"] == "done").count());
            ("Tarefas", Some(Icon::ListTodo), format!("{done} de {items} feitas"), None)
        }
        other => (other, None, input.to_string(), None),
    };

    let is_screen = matches!(name, "screen_state" | "screenshot" | "screen_act");
    let is_spreadsheet = matches!(name, "xlsx_read" | "xlsx_write");
    let is_search_or_doc = matches!(name, "grep" | "glob" | "docx_write");
    let is_todo = name == "todo";
    let todo_items_count = if is_todo {
        input["items"].as_array().map_or(0, Vec::len)
    } else {
        0
    };
    let shot_caption = format!("{badge_label} · {target}");

    let status_icon: AnyElement = match state {
        ToolState::Running => spinner(("tool-spin", ix), px(12.), theme::ACCENT).into_any_element(),
        ToolState::Done => icon(Icon::Check, color(theme::GREEN)).size(px(12.)).into_any_element(),
        ToolState::Failed => icon(Icon::Close, color(theme::RED)).size(px(12.)).into_any_element(),
    };
    let (badge_fg, badge_bg) = match state {
        ToolState::Failed => (theme::RED, theme::REMOVED_BG),
        ToolState::Running => (theme::ACCENT, theme::ACCENT_BG),
        ToolState::Done if is_screen => (theme::YELLOW, theme::WARNING_BG),
        ToolState::Done if is_spreadsheet => (theme::GREEN, theme::ADDED_BG),
        ToolState::Done if is_search_or_doc => (theme::ACCENT, theme::ACCENT_BG),
        ToolState::Done if is_todo => (theme::PURPLE, theme::THINKING_BG),
        ToolState::Done => (theme::TEXT, theme::HOVER),
    };

    let has_details = match name {
        "edit" | "write" | "bash" => true,
        "todo" => todo_items_count > 0,
        _ => !output.is_empty() || image.is_some(),
    };

    let chevron_open = if is_todo { !expanded } else { expanded };
    let ws_expand = ws.clone();
    let header = div()
        .id(("tool-hdr", ix))
        .flex()
        .items_center()
        .gap(px(6.))
        .px(px(10.))
        .py(px(6.))
        .when(has_details, |d| {
            d.cursor_pointer().hover(|s| s.bg(color(theme::HOVER))).on_click(move |_, _, cx| {
                let _ = ws_expand.update(cx, |w, cx| w.toggle_tool_expanded(ix, cx));
            })
        })
        .when(has_details, |d| {
            d.child(icon(if chevron_open { Icon::ChevronDown } else { Icon::ChevronRight }, color(theme::DIM)).size(px(11.)))
        })
        .child(status_icon)
        .child(badge(badge_icon, badge_label.to_string(), badge_fg, badge_bg, None))
        .child(match openable_path {
            Some(p) => {
                let ws_open = ws.clone();
                div()
                    .id(("tool-open", ix))
                    .flex_1()
                    .min_w_0()
                    .ellipsis()
                    .font_family(theme::code_family())
                    .text_size(px(12.5))
                    .text_color(color(theme::ACCENT))
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .tooltip(tooltip("Abrir arquivo no editor"))
                    .child(target)
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = ws_open.update(cx, |w, cx| w.open_file(&p, cx));
                    })
                    .into_any_element()
            }
            None => div()
                .flex_1()
                .min_w_0()
                .ellipsis()
                .font_family(theme::code_family())
                .text_size(px(12.5))
                .text_color(color(theme::MUTED))
                .child(target)
                .into_any_element(),
        });

    let mut card = div()
        .flex()
        .flex_col()
        .rounded(px(7.))
        .bg(color(theme::CARD))
        .border_1()
        .border_color(color(if state == ToolState::Failed { theme::RED } else { theme::BORDER }))
        .overflow_hidden()
        .child(header);

    // Body: edit/write/bash always show a compact preview (or full content when expanded);
    // todo shows its checklist directly (collapsible via the header);
    // read/list/search/office show their output when expanded or failed.
    let show_body = match name {
        "edit" | "write" | "bash" => true,
        "todo" => todo_items_count > 0 && !expanded,
        _ => expanded || (state == ToolState::Failed && !output.is_empty()),
    };

    if let Some(picture) = image {
        let ws_shot = ws.clone();
        let pic = picture.clone();
        card = card.child(
            div().p(px(8.)).border_t_1().border_color(color(theme::BORDER)).child(
                div()
                    .id(("tool-shot", ix))
                    .group("shot")
                    .relative()
                    .rounded(px(6.))
                    .bg(color(0x16181d))
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .overflow_hidden()
                    .cursor_pointer()
                    .hover(|s| s.border_color(color(theme::ACCENT)))
                    .tooltip(tooltip("Clique para ampliar a imagem em tela cheia"))
                    .on_click(move |_, _, cx| {
                        let _ = ws_shot.update(cx, |w, cx| w.open_lightbox(pic.clone(), shot_caption.clone(), cx));
                    })
                    .child(
                        gpui::img(picture.clone())
                            .w_full()
                            .h(px(if expanded { 460. } else { 240. }))
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .child(
                        div()
                            .absolute()
                            .bottom(px(8.))
                            .right(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .px(px(8.))
                            .h(px(24.))
                            .rounded(px(5.))
                            .bg(color(theme::ELEVATED))
                            .border_1()
                            .border_color(color(theme::BORDER_STRONG))
                            .shadow_md()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .invisible()
                            .group_hover("shot", |s| s.visible())
                            .child(icon(Icon::Maximize, color(theme::ACCENT)).size(px(11.)))
                            .child("Ampliar"),
                    ),
            ),
        );
    }

    if show_body {
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(8.))
            .border_t_1()
            .border_color(color(theme::BORDER));
        let limit = if expanded { usize::MAX } else { PREVIEW_LINES };

        match name {
            "edit" => {
                body = body.child(diff_block(
                    ix,
                    lang,
                    &s("old_string"),
                    &s("new_string"),
                    limit,
                    expanded,
                    ws,
                    selection,
                ));
            }
            "write" => {
                body = body.child(code_snippet(
                    ix,
                    0,
                    lang,
                    &s("content"),
                    Some(theme::ADDED_BG),
                    false,
                    limit,
                    expanded,
                    ws,
                    selection,
                ));
            }
            "bash" => {
                body = body.child(code_snippet(
                    ix,
                    0,
                    Lang::Shell,
                    &s("command"),
                    None,
                    true,
                    limit,
                    expanded,
                    ws,
                    selection,
                ));
                if !output.is_empty() {
                    body = body.child(output_block(ix, output, state == ToolState::Failed, limit, expanded, ws, selection));
                }
            }
            "todo" => {
                body = body.child(todo_checklist(ix, input, selection));
            }
            _ => {
                if !output.is_empty() {
                    body = body.child(output_block(ix, output, state == ToolState::Failed, limit, expanded, ws, selection));
                }
            }
        }
        if state == ToolState::Failed && !output.is_empty() && matches!(name, "edit" | "write") {
            body = body.child(output_block(ix, output, true, 6, expanded, ws, selection));
        }
        card = card.child(body);
    }

    card.into_any_element()
}

/// The first `keep` lines of `text` and how many lines follow them.
fn preview(text: &str, keep: usize) -> (&str, usize) {
    if keep == usize::MAX {
        return (text, 0);
    }
    let end = text.match_indices('\n').nth(keep.saturating_sub(1)).map_or(text.len(), |(i, _)| i);
    let (shown, rest) = text.split_at(end);
    let hidden = rest.strip_prefix('\n').map_or(0, |r| r.lines().count());
    (shown, hidden)
}

fn code_frame(bg: Hsla) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .rounded(px(5.))
        .bg(bg)
        .border_1()
        .border_color(color(theme::BORDER))
        .font_family(theme::code_family())
        .text_size(theme::CODE_TEXT)
        .line_height(theme::CODE_LINE)
        .overflow_hidden()
}

fn expand_footer(ix: usize, hidden: usize, expanded: bool, ws: &WeakEntity<Workspace>) -> AnyElement {
    let ws = ws.clone();
    let label = if expanded {
        "Recolher".to_string()
    } else {
        format!("Mostrar mais {hidden} linhas")
    };
    div()
        .id(("tool-more", ix))
        .flex()
        .items_center()
        .gap(px(4.))
        .px(px(10.))
        .py(px(4.))
        .border_t_1()
        .border_color(color(theme::BORDER))
        .cursor_pointer()
        .font_family(theme::ui_font())
        .text_size(px(11.5))
        .text_color(color(theme::ACCENT))
        .hover(|s| s.bg(color(theme::HOVER)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .child(label)
        .on_click(move |_, _, cx| {
            let _ = ws.update(cx, |w, cx| w.toggle_tool_expanded(ix, cx));
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn code_snippet(
    ix: usize,
    sub: usize,
    lang: Lang,
    text: &str,
    bg: Option<u32>,
    wrap: bool,
    keep: usize,
    expanded: bool,
    ws: &WeakEntity<Workspace>,
    selection: &Entity<TextSelection>,
) -> AnyElement {
    let (shown, hidden) = preview(text, keep);
    let (joined, hl) = highlighted_multiline(lang, shown);
    let sel_id = selection_key(("tool-code", ix, sub));
    let copy_text = text.to_string();
    let ws_copy = ws.clone();
    let code = SelectableText::new(sel_id, joined, selection.clone()).with_highlights(hl);
    // A command wraps, clear of the Copy button. Code keeps its lines and scrolls sideways;
    // there the button only shows on hover, so it never sits on top of the text for good.
    let mut frame = code_frame(color(bg.unwrap_or(theme::BG)))
        .relative()
        .group("tool-code")
        .child(
            div()
                .id(("tool-code-scroll", ix * 10 + sub))
                .pl(px(10.))
                .pr(px(if wrap { 76. } else { 10. }))
                .py(px(6.))
                .text_color(color(theme::TEXT))
                .map(|d| {
                    if wrap {
                        d.child(code)
                    } else {
                        d.overflow_x_scroll().child(code.nowrap())
                    }
                }),
        )
        .child(
            div()
                .id(("tool-copy", ix * 10 + sub))
                .absolute()
                .top(px(5.))
                .right(px(6.))
                .when(!wrap, |d| d.invisible().group_hover("tool-code", |s| s.visible()).shadow_md())
                .flex()
                .items_center()
                .gap(px(4.))
                .px(px(6.))
                .h(px(20.))
                .rounded(px(4.))
                .whitespace_nowrap()
                .bg(color(theme::BAR))
                .border_1()
                .border_color(color(theme::BORDER))
                .cursor_pointer()
                .font_family(theme::ui_font())
                .text_size(px(11.))
                .text_color(color(theme::MUTED))
                .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT_BRIGHT)))
                .active(|s| s.bg(color(theme::SELECTED)))
                .tooltip(tooltip("Copiar conteúdo"))
                .child(icon(Icon::Copy, color(theme::MUTED)).size(px(10.)))
                .child("Copiar")
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    if ws_copy
                        .update(cx, |w, cx| w.copy_with_toast(copy_text.clone(), "Conteúdo copiado", cx))
                        .is_err()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                    }
                }),
        );
    if hidden > 0 || (expanded && text.lines().count() > PREVIEW_LINES) {
        frame = frame.child(expand_footer(ix, hidden, expanded, ws));
    }
    frame.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn diff_block(
    ix: usize,
    lang: Lang,
    old: &str,
    new: &str,
    keep: usize,
    expanded: bool,
    ws: &WeakEntity<Workspace>,
    selection: &Entity<TextSelection>,
) -> AnyElement {
    let mut frame = code_frame(color(theme::BG));
    let mut hidden = 0usize;
    let total_lines = old.lines().count().max(new.lines().count());

    for (sub, (text, bg)) in [(old, theme::REMOVED_BG), (new, theme::ADDED_BG)].into_iter().enumerate() {
        let (shown, rest) = preview(text, keep);
        hidden += rest;
        if shown.is_empty() {
            continue;
        }
        let (joined, hl) = highlighted_multiline(lang, shown);
        let sel_id = selection_key(("tool-diff", ix, sub));
        frame = frame.child(
            div()
                .id(("tool-diff-scroll", ix * 10 + sub))
                .px(px(10.))
                .py(px(4.))
                .bg(color(bg))
                .overflow_x_scroll()
                .text_color(color(theme::TEXT))
                .child(SelectableText::new(sel_id, joined, selection.clone()).with_highlights(hl).nowrap()),
        );
    }
    if hidden > 0 || (expanded && total_lines > PREVIEW_LINES) {
        frame = frame.child(expand_footer(ix, hidden, expanded, ws));
    }
    frame.into_any_element()
}

fn output_block(
    ix: usize,
    output: &str,
    failed: bool,
    keep: usize,
    expanded: bool,
    ws: &WeakEntity<Workspace>,
    selection: &Entity<TextSelection>,
) -> AnyElement {
    let output = tidy_output(output);
    let output = output.as_str();
    let (shown, hidden) = preview(output, keep);
    let sel_id = selection_key(("tool-out", ix));
    let text_color = color(if failed { theme::RED } else { theme::MUTED });
    let mut frame = code_frame(color(theme::BG)).text_size(px(12.5)).line_height(px(18.)).child(
        div()
            .id(("tool-out-scroll", ix))
            .px(px(10.))
            .py(px(6.))
            .overflow_x_scroll()
            .text_color(text_color)
            .child(SelectableText::new(sel_id, shown.to_string(), selection.clone()).nowrap()),
    );
    if hidden > 0 || (expanded && output.lines().count() > PREVIEW_LINES) {
        frame = frame.child(expand_footer(ix, hidden, expanded, ws));
    }
    frame.into_any_element()
}

/// Command output as worth reading: without the blank lines shells print before and after it
/// (PowerShell's tables), and with runs of blank lines inside it shown as one.
fn tidy_output(output: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut blank_run = false;
    for line in output.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            if !lines.is_empty() && !blank_run {
                lines.push("");
            }
            blank_run = true;
        } else {
            lines.push(line);
            blank_run = false;
        }
    }
    while lines.last() == Some(&"") {
        lines.pop();
    }
    lines.join("\n")
}

fn todo_checklist(ix: usize, input: &Value, selection: &Entity<TextSelection>) -> AnyElement {
    let items = input["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let total = items.len().max(1);
    let done = items.iter().filter(|i| i["status"] == "done").count();
    let frac = done as f32 / total as f32;
    let all_done = done == items.len() && !items.is_empty();

    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .w_full()
                .h(px(4.))
                .rounded_full()
                .bg(color(theme::HOVER))
                .overflow_hidden()
                .child(div().h_full().w(gpui::relative(frac)).rounded_full().bg(color(if all_done {
                    theme::GREEN
                } else {
                    theme::ACCENT
                }))),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .children(items.iter().enumerate().map(|(row_ix, item)| {
                    let status = item["status"].as_str().unwrap_or("pending");
                    let text = item["content"].as_str().unwrap_or_default().to_string();
                    let sel_id = selection_key(("todo-row", ix, row_ix));
                    let marker: AnyElement = match status {
                        "done" => div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(px(14.))
                            .rounded_full()
                            .bg(color(theme::ADDED_BG))
                            .border_1()
                            .border_color(color(theme::GREEN))
                            .child(icon(Icon::Check, color(theme::GREEN)).size(px(9.)))
                            .into_any_element(),
                        "in_progress" => div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(px(14.))
                            .rounded_full()
                            .bg(color(theme::ACCENT_BG))
                            .border_1()
                            .border_color(color(theme::ACCENT))
                            .child(pulse_dot(("todo-live", ix * 100 + row_ix), px(6.), theme::ACCENT))
                            .into_any_element(),
                        _ => div()
                            .flex_none()
                            .size(px(14.))
                            .rounded_full()
                            .border_1()
                            .border_color(color(theme::DIM))
                            .into_any_element(),
                    };
                    div()
                        .flex()
                        .items_start()
                        .gap(px(8.))
                        .px(px(4.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .when(status == "in_progress", |d| d.bg(color(theme::BG)))
                        .child(div().pt(px(2.)).child(marker))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.5))
                                .line_height(px(18.))
                                .map(|d| match status {
                                    "done" => d.text_color(color(theme::MUTED)).line_through(),
                                    "in_progress" => d.text_color(color(theme::TEXT_BRIGHT)).font_weight(FontWeight::MEDIUM),
                                    _ => d.text_color(color(theme::TEXT)),
                                })
                                .child(SelectableText::new(sel_id, text, selection.clone())),
                        )
                        .when(status == "in_progress", |d| {
                            d.child(badge(None, "Em curso", theme::ACCENT, theme::ACCENT_BG, None))
                        })
                })),
        )
        .into_any_element()
}

fn or_dot(path: String) -> String {
    if path.is_empty() {
        ".".into()
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_line_reads_in_portuguese() {
        use rcd_core::agent::Usage;
        let turn = Usage {
            input: 1_200,
            cache_read: 21_800,
            cache_write: 1_100,
            output: 1_234,
        };
        let conversation = Usage {
            input: 4_000,
            cache_read: 50_000,
            cache_write: 4_400,
            output: 3_100,
        };
        assert_eq!(
            usage_line(&turn, 3, &conversation),
            "Turno: 24,1 mil tokens de entrada (90% do cache), 1,2 mil de saída, 3 pedidos · \
             Conversa: 58,4 mil tokens de entrada (85% do cache), 3,1 mil de saída"
        );
        assert_eq!(tokens(850), "850");
        assert_eq!(tokens(2_500_000), "2,5 mi");
    }

    #[test]
    fn tool_output_drops_blank_edges_and_repeated_blank_lines() {
        assert_eq!(
            tidy_output("\r\n\n  Id Name\r\n  -- ----\r\n\n\n\n  1 a  \n\n"),
            "  Id Name\n  -- ----\n\n  1 a"
        );
        assert_eq!(tidy_output(""), "");
        assert_eq!(tidy_output("\n\n"), "");
        assert_eq!(tidy_output("one"), "one");
    }

    #[test]
    fn preview_keeps_the_first_lines_and_counts_the_rest() {
        assert_eq!(preview("a\nb\nc", 2), ("a\nb", 1));
        assert_eq!(preview("a\nb\n", 2), ("a\nb", 0));
        assert_eq!(preview("a\nb", 5), ("a\nb", 0));
        assert_eq!(preview("", 3), ("", 0));
        assert_eq!(preview("a\nb\nc", usize::MAX), ("a\nb\nc", 0));
    }
}
