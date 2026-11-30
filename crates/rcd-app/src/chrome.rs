//! The window chrome: the title bar on top and the status bar at the bottom.
//!
//! The window is created with a transparent title bar (`appears_transparent`), so the app
//! draws its own. On macOS the system still draws the traffic lights; on Windows GPUI hides the
//! whole caption, so minimize/maximize/close are drawn here, and each is tagged with a
//! `WindowControlArea` that GPUI reports to Windows' hit test (HTMINBUTTON etc.), which then
//! behaves like the native buttons, snap layouts included.
//!
//! GPUI answers that hit test with the first control area under the mouse, *including* areas
//! of elements behind the pointer's target. Every interactive element in the bar therefore
//! occludes (`occlude()`), or Windows would read a click on it as a drag of the window.

use gpui::{div, prelude::*, px, Context, MouseButton, SharedString, Window, WindowControlArea};

use crate::icons::{icon, Icon};
use crate::menus::Menu;
use crate::theme::{self, color};
use crate::ui::{popover_above, shortcut, spinner, status_item, tooltip};
use crate::workspace::{header_button, ConnectState, UpdateState, Workspace, EFFORTS, MODELS};

/// Room for the traffic lights, which macOS draws over the start of the bar.
const TRAFFIC_LIGHTS: f32 = 80.;

impl Workspace {
    pub fn render_title_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, detail, dot): (SharedString, Option<String>, Option<u32>) = match &self.connect {
            ConnectState::Connected(r) => (
                r.info.name.clone().into(),
                Some(format!(
                    "ID {} · {}",
                    rcd_core::identity::format_id(&r.info.id),
                    r.session.path().label()
                )),
                Some(if r.closed.is_some() { theme::RED } else { theme::GREEN }),
            ),
            ConnectState::Connecting { .. } => ("Conectando…".into(), None, Some(theme::YELLOW)),
            ConnectState::Idle { .. } => ("RemoteClaudeDesk".into(), None, None),
        };
        let connected = self.remote().is_some();

        div()
            .id("title-bar")
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(theme::TITLE_BAR_HEIGHT)
            .bg(color(theme::BAR))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .window_control_area(WindowControlArea::Drag)
            // On Windows the Drag area is enough. macOS needs the app to start the move and to
            // zoom on double click, like any title bar.
            .when(cfg!(target_os = "macos"), |bar| {
                bar.on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, _| this.title_bar_pressed = true))
                    .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.title_bar_pressed = false))
                    .on_mouse_down_out(cx.listener(|this, _, _, _| this.title_bar_pressed = false))
                    .on_mouse_move(cx.listener(|this, _, window, _| {
                        if std::mem::take(&mut this.title_bar_pressed) {
                            window.start_window_move();
                        }
                    }))
                    .on_click(|event, window, _| {
                        if event.click_count() == 2 {
                            window.titlebar_double_click();
                        }
                    })
            })
            .pl(px(if cfg!(target_os = "macos") { TRAFFIC_LIGHTS } else { 12. }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(8.))
                    .when_some(dot, |d, c| d.child(div().size(px(7.)).flex_none().rounded_full().bg(color(c))))
                    .child(div().min_w_0().truncate().text_color(color(theme::TEXT_BRIGHT)).child(title))
                    .when_some(detail, |d, text| {
                        d.child(div().flex_none().text_color(color(theme::DIM)).child(text))
                    }),
            )
            .when(connected, |bar| bar.child(self.render_session_controls(cx)))
            .when(cfg!(target_os = "windows"), |bar| bar.child(windows_caption_buttons(window)))
            .when(!cfg!(target_os = "windows"), |bar| bar.pr(px(8.)))
    }

    /// What a session offers: its terminal, leaving it, and which panes show.
    fn render_session_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let closed = self.remote().is_some_and(|r| r.closed.is_some());
        let (editor, files) = (self.panels.editor, self.panels.files);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .pr(px(4.))
            .occlude()
            .when(!closed, |d| {
                d.child(
                    header_button("open-terminal", Icon::Terminal, "Terminal")
                        .tooltip(tooltip("Abrir o terminal da máquina remota"))
                        .on_click(cx.listener(|this, _, window, cx| this.open_terminal(window, cx))),
                )
            })
            .child(
                header_button("disconnect", Icon::Unplug, if closed { "Fechar" } else { "Desconectar" })
                    .tooltip(tooltip("Encerrar o acesso a este computador"))
                    .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
            )
            .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(color(theme::BORDER)))
            .child(
                pane_toggle("toggle-editor", Icon::Code, "Editor", editor)
                    .tooltip(tooltip(format!(
                        "{} os arquivos abertos e o terminal  {}",
                        if editor { "Ocultar" } else { "Mostrar" },
                        shortcut("e")
                    )))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_editor(cx))),
            )
            .child(
                pane_toggle("toggle-files", Icon::Panel, "Arquivos", files)
                    .tooltip(tooltip(format!(
                        "{} a árvore de arquivos remotos  {}",
                        if files { "Ocultar" } else { "Mostrar" },
                        shortcut("b")
                    )))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_files(cx))),
            )
    }

    // ---------------------------------------------------------------------------------------
    // Status bar

    pub fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (machine, state): (String, &str) = match &self.connect {
            ConnectState::Connected(r) if r.closed.is_some() => (r.info.name.clone(), "Sessão encerrada"),
            ConnectState::Connected(r) if r.running => (r.info.name.clone(), "Claude trabalhando"),
            ConnectState::Connected(r) => (r.info.name.clone(), "Conectado"),
            ConnectState::Connecting { .. } => (rcd_core::identity::machine_name(), "Conectando"),
            ConnectState::Idle { .. } => (rcd_core::identity::machine_name(), "Este computador"),
        };
        let connected = self.remote().is_some();
        let running = self.remote().is_some_and(|r| r.running);
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(theme::STATUS_HEIGHT)
            .px(px(10.))
            .gap(px(8.))
            .bg(color(theme::BAR))
            .border_t_1()
            .border_color(color(theme::BORDER))
            .text_size(theme::UI_SMALL)
            .text_color(color(theme::MUTED))
            .child(icon(Icon::Monitor, color(theme::MUTED)).size(px(13.)))
            .child(div().text_color(color(theme::TEXT)).child(machine))
            .child(div().text_color(color(theme::DIM)).child(state))
            .when_some(self.hosting.as_ref(), |d, who| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .ml(px(6.))
                        .text_color(color(theme::YELLOW))
                        .child(icon(Icon::Shield, color(theme::YELLOW)).size(px(13.)))
                        .child(format!("{who} está acessando este computador")),
                )
            })
            .child(div().flex_1())
            .child(self.render_network_status())
            .child(self.render_update_status(cx))
            .when(running, |d| d.child(spinner("running", px(13.), theme::ACCENT)))
            // Model and effort apply to the conversation, so they show with one.
            .when(connected, |d| {
                d.child(self.render_menu_trigger(Menu::Effort, Icon::Bulb, EFFORTS[self.effort_ix], "Esforço de raciocínio", cx))
                    .child(self.render_menu_trigger(Menu::Model, Icon::Sparkle, MODELS[self.model_ix], "Modelo", cx))
            })
    }

    /// Whether others can reach this computer by its ID, and how. Hover explains.
    fn render_network_status(&self) -> impl IntoElement {
        use rcd_core::net::{DhtState, NatKind};
        let net = &self.net;
        let (dot, label) = match (net.dht, net.published, net.nat) {
            (_, _, NatKind::Blocked) => (theme::RED, "Internet: UDP bloqueado"),
            (DhtState::Ready, true, _) => (theme::GREEN, "Encontrável pela internet"),
            (DhtState::Starting, _, _) | (DhtState::Ready, false, _) => (theme::YELLOW, "Conectando à internet…"),
            _ if !net.refreshed => (theme::YELLOW, "Verificando a rede…"),
            _ => (theme::YELLOW, "Só rede local"),
        };
        let mut details = vec![net.nat.label().to_string()];
        if net.ipv6 {
            details.push("IPv6".into());
        }
        if let Some(m) = net.mapping {
            details.push(format!("porta aberta via {}", m.protocol.label()));
        }
        let tip = format!(
            "{label}. Rede deste computador: {}.\nConexões são sempre diretas entre os dois computadores, sem servidor no meio.",
            details.join(", ")
        );
        div()
            .id("network-status")
            .flex()
            .items_center()
            .gap(px(5.))
            .px(px(6.))
            .h(px(22.))
            .rounded(px(5.))
            .hover(|s| s.bg(color(theme::HOVER)))
            .tooltip(tooltip(tip))
            .child(div().size(px(7.)).rounded_full().bg(color(dot)))
            .child(label)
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
        let item = |text: String, c: u32| {
            status_item("update", false)
                .text_color(color(c))
                .child(icon(Icon::Refresh, color(c)).size(px(13.)))
                .child(text)
        };
        match &self.update {
            UpdateState::None => div().into_any_element(),
            UpdateState::Available(r) => item(format!("Atualizar para v{}", r.version), theme::ACCENT)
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
            UpdateState::Ready(v) => item(format!("Reiniciar para usar v{v}"), theme::GREEN)
                .on_click(cx.listener(|this, _, _, cx| this.restart_for_update(cx)))
                .into_any_element(),
            UpdateState::Failed(e) => div()
                .max_w(px(320.))
                .truncate()
                .text_color(color(theme::RED))
                .child(format!("Falha na atualização: {e}"))
                .into_any_element(),
        }
    }
}

/// A labeled on/off button for a pane: lit while the pane shows.
fn pane_toggle(id: &'static str, glyph: Icon, label: &'static str, on: bool) -> gpui::Stateful<gpui::Div> {
    let fg = if on { theme::TEXT_BRIGHT } else { theme::MUTED };
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(5.))
        .h(px(24.))
        .px(px(7.))
        .rounded(px(5.))
        .cursor_pointer()
        .text_color(color(fg))
        .when(on, |d| d.bg(color(theme::HOVER)))
        .hover(|s| s.bg(color(theme::HOVER_STRONG)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .child(icon(glyph, color(fg)).size(px(13.)))
        .child(label)
}

/// Minimize, maximize (or restore) and close, drawn with the system's own icon font.
fn windows_caption_buttons(window: &Window) -> impl IntoElement {
    let button = |id: &'static str, glyph: &'static str, area: WindowControlArea, close: bool| {
        let (hover_bg, hover_fg) = if close {
            (0xc42b1c, 0xffffff)
        } else {
            (theme::HOVER_STRONG, theme::TEXT_BRIGHT)
        };
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .w(px(46.))
            .h_full()
            .occlude()
            .text_color(color(theme::TEXT))
            .hover(move |s| s.bg(color(hover_bg)).text_color(color(hover_fg)))
            .active(move |s| s.bg(color(hover_bg)).opacity(0.8))
            .window_control_area(area)
            .child(glyph)
    };
    div()
        .flex()
        .flex_none()
        .h_full()
        .font_family(theme::caption_font())
        .text_size(px(10.))
        .child(button("minimize", "\u{e921}", WindowControlArea::Min, false))
        .child(if window.is_maximized() {
            button("restore", "\u{e923}", WindowControlArea::Max, false)
        } else {
            button("maximize", "\u{e922}", WindowControlArea::Max, false)
        })
        .child(button("close", "\u{e8bb}", WindowControlArea::Close, true))
}
