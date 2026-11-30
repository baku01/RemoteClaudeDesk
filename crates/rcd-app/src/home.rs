//! The home screen, shown while not connected: this computer's ID (what the other person
//! types), the form to reach another computer by its ID, and what others did here.

use std::time::Duration;

use gpui::{div, prelude::*, px, AnyElement, ClipboardItem, Context, Focusable, FontWeight, Window};
use rcd_core::host::ActivityState;
use rcd_core::identity;

use crate::icons::{icon, Icon};
use crate::theme::{self, color};
use crate::ui::{spinner, tooltip};
use crate::workspace::{button, header_button, ConnectState, Workspace};

impl Workspace {
    pub fn copy_id(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.my_id.clone()));
        self.id_copied = true;
        // The button says "Copiado" for a moment, then goes back.
        self._id_copied_reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1600)).await;
            let _ = this.update(cx, |this, cx| {
                this.id_copied = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn render_home(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().id("home").flex_1().min_h_0().overflow_y_scroll().child(
            div().flex().justify_center().px(px(24.)).py(px(40.)).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .w_full()
                    .max_w(px(560.))
                    .when(!self.permission_issues.is_empty(), |d| d.child(self.render_permissions(cx)))
                    .child(self.render_this_computer(cx))
                    .child(self.render_connect_form(window, cx))
                    .when(!self.host_log.is_empty(), |d| d.child(self.render_activity())),
            ),
        )
    }

    /// What the system still has to allow, each with the button that fixes it.
    fn render_permissions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        card()
            .border_color(color(theme::YELLOW))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_title("Permissões pendentes"))
                    .child(
                        header_button("recheck-permissions", Icon::Refresh, "Verificar de novo")
                            .on_click(cx.listener(|this, _, _, cx| this.check_permissions(None, cx))),
                    ),
            )
            .children(self.permission_issues.iter().enumerate().map(|(i, issue)| {
                div()
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .child(div().pt(px(6.)).child(dot(theme::YELLOW)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .flex_1()
                            .min_w_0()
                            .child(div().text_color(color(theme::TEXT_BRIGHT)).child(issue.title.clone()))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(17.))
                                    .text_color(color(theme::MUTED))
                                    .child(issue.detail.clone()),
                            ),
                    )
                    .when_some(issue.action, |d, action| {
                        d.child(
                            button(("permission-action", i), action.label(), true)
                                .flex_none()
                                .on_click(cx.listener(move |this, _, _, cx| this.check_permissions(Some(action), cx))),
                        )
                    })
            }))
    }

    fn render_this_computer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let copied = self.id_copied;
        card()
            .child(section_title("Este computador"))
            .child(hint("Passe este ID para quem vai acessar este computador."))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .pt(px(2.))
                    .child(
                        div()
                            .font_family(theme::code_family())
                            .text_size(px(32.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child(identity::format_id(&self.my_id)),
                    )
                    .child(
                        header_button(
                            "copy-id",
                            if copied { Icon::Check } else { Icon::Copy },
                            if copied { "Copiado" } else { "Copiar" },
                        )
                        .when(copied, |d| d.text_color(color(theme::GREEN)))
                        .tooltip(tooltip("Copiar o ID"))
                        .on_click(cx.listener(|this, _, _, cx| this.copy_id(cx))),
                    ),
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
                    .child(button("end-hosting", "Encerrar acesso", false).on_click(cx.listener(|this, _, _, cx| this.end_hosting(cx))))
                    .into_any_element(),
                None => div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(dot(theme::GREEN))
                    .child(
                        div()
                            .text_color(color(theme::MUTED))
                            .child("Pronto. Cada pedido de acesso precisa da sua aprovação."),
                    )
                    .into_any_element(),
            })
            .when_some(self.host_error.as_ref(), |d, e| d.child(error_line(e.clone())))
    }

    fn render_connect_form(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (status, error, connecting) = match &self.connect {
            ConnectState::Connecting { status, .. } => (Some(status.clone()), None, true),
            ConnectState::Idle { error } => (None, error.clone(), false),
            ConnectState::Connected(_) => (None, None, false),
        };
        let focused = self.id_field.focus_handle(cx).is_focused(window);
        card()
            .child(section_title("Acessar outro computador"))
            .child(hint(
                "Digite o ID que aparece no outro computador. A pessoa de lá precisa aceitar o pedido.",
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("id-input")
                            .flex()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .h(px(36.))
                            .px(px(12.))
                            .rounded(px(6.))
                            .bg(color(theme::BG))
                            .border_1()
                            .border_color(color(if focused { theme::FOCUS_BORDER } else { theme::BORDER }))
                            .cursor_text()
                            .text_size(px(15.))
                            .on_click(cx.listener(|this, _, window, cx| this.id_field.update(cx, |f, _| f.focus(window))))
                            .child(self.id_field.clone()),
                    )
                    .child(if connecting {
                        button("cancel-connect", "Cancelar", false)
                            .h(px(36.))
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_connect(cx)))
                    } else {
                        button("connect", "Conectar", true)
                            .h(px(36.))
                            .on_click(cx.listener(|this, _, window, cx| this.start_connect(window, cx)))
                    }),
            )
            .when_some(status, |d, s| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_color(color(theme::MUTED))
                        .child(spinner("connecting", px(13.), theme::ACCENT))
                        .child(s),
                )
            })
            .when_some(error, |d, e| d.child(error_line(e)))
            .child(div().pt(px(2.)).text_size(px(12.)).text_color(color(theme::DIM)).child(format!(
                "O Claude roda neste computador, pelo proxy local ({}), e trabalha no computador remoto.",
                self.proxy_url
            )))
    }

    fn render_activity(&self) -> impl IntoElement {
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
                    .child(div().w(px(12.)).flex_none().text_color(color(c)).child(mark))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(theme::code_family())
                            .text_color(color(theme::TEXT))
                            .child(a.text.clone()),
                    )
            }))
    }
}

fn card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(20.))
        .rounded(px(10.))
        .bg(color(theme::BAR))
        .border_1()
        .border_color(color(theme::BORDER))
}

fn section_title(text: &'static str) -> impl IntoElement {
    div()
        .text_size(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(color(theme::TEXT_BRIGHT))
        .child(text)
}

fn hint(text: &'static str) -> impl IntoElement {
    div().text_size(px(13.)).text_color(color(theme::MUTED)).child(text)
}

/// An error under the control it belongs to, wrapping instead of running off the card.
fn error_line(text: String) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(8.))
        .p(px(10.))
        .rounded(px(6.))
        .bg(color(theme::REMOVED_BG))
        .text_size(px(13.))
        .line_height(px(19.))
        .text_color(color(theme::TEXT))
        .child(div().pt(px(2.)).child(icon(Icon::Close, color(theme::RED)).size(px(13.))))
        .child(div().flex_1().min_w_0().child(text))
        .into_any_element()
}

fn dot(c: u32) -> impl IntoElement {
    div().size(px(8.)).flex_none().rounded_full().bg(color(c))
}
