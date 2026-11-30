//! The middle pane: tabs for the remote files Claude reads or changes (and those opened from
//! the tree), read-only with highlighting, plus the remote terminal.

use std::sync::Arc;

use gpui::{
    div, prelude::*, px, uniform_list, Context, Focusable, HighlightStyle, SharedString, StyledText, UniformListScrollHandle, Window,
};
use rcd_core::protocol::Op;

use crate::highlight::{highlight_text, HighlightedLine, Lang};
use crate::icons::{icon, Icon};
use crate::theme::{self, color};
use crate::workspace::{bar, Workspace};

type Lines = Arc<Vec<HighlightedLine>>;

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

struct FileView {
    lines: Lines,
    loading: bool,
    error: Option<String>,
    active_line: Option<usize>,
    scroll: UniformListScrollHandle,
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
                loading: true,
                error: None,
                active_line: None,
                scroll: UniformListScrollHandle::new(),
            }),
        }
    }
}

impl Workspace {
    /// Opens (or refreshes) a remote file in a tab and makes it active.
    pub fn open_file(&mut self, path: &str, cx: &mut Context<Self>) {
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
            let highlighting = cx.background_spawn(async move { highlight_text(lang, &text) });
            cx.spawn(async move |this, cx| {
                let lines = Arc::new(highlighting.await);
                let _ = this.update(cx, |this, cx| {
                    this.with_file(&target, |f| {
                        f.lines = lines;
                        f.loading = false;
                        f.error = None;
                    });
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
        cx.notify();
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

    pub fn render_editor_pane(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = div().flex().flex_col().flex_1().min_w_0().h_full().bg(color(theme::BG));
        let Some(remote) = self.remote() else {
            return pane.child(bar()).child(empty(
                "Nenhum arquivo aberto",
                "Conecte-se a um computador para ver os arquivos que o Claude lê e edita.",
            ));
        };
        let active = remote.active_tab;
        let tabs = remote.tabs.iter().enumerate().map(|(ix, tab)| {
            let is_active = Some(ix) == active;
            div()
                .id(("tab", ix))
                .group("tab")
                .flex()
                .items_center()
                .gap(px(6.))
                .h_full()
                .pl(px(14.))
                .pr(px(8.))
                .cursor_pointer()
                .when(is_active, |d| d.bg(color(theme::BG)).text_color(color(theme::TEXT_BRIGHT)))
                .when(!is_active, |d| {
                    d.text_color(color(theme::MUTED)).hover(|s| s.text_color(color(theme::TEXT)))
                })
                .when(tab.is_terminal(), |d| {
                    d.child(icon(Icon::Terminal, color(theme::MUTED)).size(px(13.)))
                })
                .child(tab.title.clone())
                .child(
                    div()
                        .id(("close-tab", ix))
                        .rounded(px(3.))
                        .invisible()
                        .group_hover("tab", |s| s.visible())
                        .hover(|s| s.bg(color(theme::HOVER)))
                        .child(icon(Icon::Close, color(theme::DIM)).size(px(12.)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_tab(ix, cx);
                        })),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.activate_tab(ix, window, cx)))
        });
        let tab_bar = bar()
            .child(div().flex().h_full().min_w_0().overflow_hidden().children(tabs))
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .pr(px(10.))
                    .child(icon(Icon::Panel, color(theme::DIM))),
            );

        let body = match active.and_then(|ix| remote.tabs.get(ix)) {
            None => empty(
                "Nenhum arquivo aberto",
                "Os arquivos que o Claude ler ou editar aparecem aqui. Abra outros pela árvore à direita.",
            )
            .into_any_element(),
            Some(Tab {
                kind: TabKind::Terminal, ..
            }) => match &remote.terminal {
                Some(t) => div().flex_1().min_h_0().child(t.clone()).into_any_element(),
                None => empty("Terminal", "").into_any_element(),
            },
            Some(
                tab @ Tab {
                    kind: TabKind::File(view), ..
                },
            ) => {
                let relative = remote.tree.relative(&tab.path);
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
                            .gap(px(8.))
                            .text_size(theme::UI_TEXT)
                            .text_color(color(theme::MUTED))
                            .child(div().flex_1().min_w_0().truncate().child(relative))
                            .when(view.loading, |d| d.child(div().text_color(color(theme::DIM)).child("carregando…")))
                            .child(icon(Icon::Search, color(theme::DIM)))
                            .child(
                                div()
                                    .id("reload")
                                    .cursor_pointer()
                                    .child(icon(Icon::Refresh, color(theme::DIM)))
                                    .on_click(cx.listener(|this, _, _, cx| this.reload_active(cx))),
                            ),
                    )
                    .child(match &view.error {
                        Some(e) => empty("Não foi possível abrir", e).into_any_element(),
                        None => code_view(view, cx).into_any_element(),
                    })
                    .into_any_element()
            }
        };
        pane.child(tab_bar).child(body)
    }

    fn set_active_line(&mut self, line: usize, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote_mut() {
            if let Some(Tab {
                kind: TabKind::File(view), ..
            }) = remote.active_tab.and_then(|i| remote.tabs.get_mut(i))
            {
                view.active_line = Some(line);
            }
        }
        cx.notify();
    }
}

fn code_view(view: &FileView, cx: &mut Context<Workspace>) -> impl IntoElement {
    let lines = view.lines.clone();
    let active = view.active_line;
    let this = cx.entity().downgrade();
    let digits = lines.len().max(1).to_string().len().max(2);
    let gutter = theme::GUTTER.max(px(16. + 9. * digits as f32));
    uniform_list("code", lines.len(), move |range, _, _| {
        range
            .map(|ix| {
                let (text, spans) = &lines[ix];
                let is_active = active == Some(ix);
                let this = this.clone();
                div()
                    .id(ix)
                    .flex()
                    .w_full()
                    .h(theme::CODE_LINE)
                    .items_center()
                    .when(is_active, |d| d.bg(color(theme::ACTIVE_LINE)))
                    .child(
                        div()
                            .flex_none()
                            .w(gutter)
                            .pr(px(12.))
                            .flex()
                            .justify_end()
                            .text_color(color(if is_active { theme::LINE_NUMBER_ACTIVE } else { theme::LINE_NUMBER }))
                            .child(SharedString::from((ix + 1).to_string())),
                    )
                    .child(
                        div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child(
                            StyledText::new(if text.is_empty() { " ".to_string() } else { text.clone() }).with_highlights(
                                spans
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
                                    .collect::<Vec<_>>(),
                            ),
                        ),
                    )
                    .on_click(move |_, _, cx| {
                        let _ = this.update(cx, |w, cx| w.set_active_line(ix, cx));
                    })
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

fn empty(title: &str, hint: &str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .px(px(30.))
        .child(div().text_size(px(14.)).text_color(color(theme::MUTED)).child(title.to_string()))
        .child(div().text_size(px(12.)).text_color(color(theme::DIM)).child(hint.to_string()))
}
