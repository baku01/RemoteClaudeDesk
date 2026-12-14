//! The home screen, shown while not connected: a clear 2-column dashboard separating
//! "Receber acesso (Este computador)" from "Acessar outro computador", with selectable ID,
//! recent computers, live verification code card, Claude readiness, and bounded activity log.

use std::time::Duration;

use gpui::{div, prelude::*, px, AnyElement, ClipboardItem, Context, Focusable, FontWeight, Window};
use rcd_core::host::ActivityState;
use rcd_core::identity;

use crate::icons::{icon, Icon};
use crate::selectable_text::{selection_key, SelectableText};
use crate::theme::{self, color};
use crate::ui::{action_button, badge, icon_button, pulse_dot, spinner, tooltip, ButtonVariant, Ellipsis as _};
use crate::workspace::{button, header_button, ConnectState, Workspace, EFFORTS, MODELS};
use rcd_core::agent::Backend;

impl Workspace {
    pub fn copy_id(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.my_id.clone()));
        self.id_copied = true;
        self.show_toast("ID copiado para a área de transferência", theme::GREEN, cx);
        self._id_copied_reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(1600)).await;
            let _ = this.update(cx, |this, cx| {
                this.id_copied = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn render_home(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.history_view.is_some() {
            return self.render_history_view(cx);
        }
        let narrow = window.viewport_size().width < px(860.);
        div()
            .id("home")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div().flex().justify_center().px(px(28.)).py(px(28.)).child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(18.))
                        .w_full()
                        .max_w(px(1020.))
                        .child(self.render_home_header())
                        .when_some(self.hosting.clone(), |d, who| d.child(self.render_hosting_banner(who, cx)))
                        .when(!self.permission_issues.is_empty(), |d| d.child(self.render_permissions(cx)))
                        .child(
                            div()
                                .flex()
                                .when(narrow, |d| d.flex_col())
                                .gap(px(18.))
                                .items_start()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(16.))
                                        .flex_1()
                                        .min_w_0()
                                        .when(narrow, |d| d.w_full())
                                        .child(self.render_this_computer(cx))
                                        .when(!self.saved_sessions.is_empty(), |d| d.child(self.render_saved_sessions(cx)))
                                        .when(!self.host_log.is_empty(), |d| d.child(self.render_activity(cx))),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(16.))
                                        .flex_1()
                                        .min_w_0()
                                        .when(narrow, |d| d.w_full())
                                        // Whether Claude answers decides whether connecting is any use,
                                        // so it sits right under the form, above the fold.
                                        .child(self.render_connect_form(window, cx))
                                        .child(self.render_claude_card(window, cx))
                                        .when(!self.recent_hosts.is_empty(), |d| d.child(self.render_recent_hosts(cx))),
                                ),
                        ),
                ),
            )
            .into_any_element()
    }

    fn render_home_header(&self) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap(px(14.))
            .pb(px(4.))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(42.))
                    .rounded(px(10.))
                    .bg(color(0x16181d))
                    .border_1()
                    .border_color(color(theme::BORDER_STRONG))
                    .child(icon(Icon::Logo, color(theme::TEXT_BRIGHT)).size(px(24.))),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child("RemoteClaudeDesk"),
                    )
                    .child(
                        div()
                            .text_size(theme::UI_TEXT)
                            .text_color(color(theme::MUTED))
                            .child("Acesso remoto direto por ID para o Claude Code trabalhar em outro computador."),
                    ),
            )
    }

    fn render_hosting_banner(&self, who: String, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(12.))
            .px(px(16.))
            .py(px(12.))
            .rounded(px(10.))
            .bg(color(theme::WARNING_BG))
            .border_1()
            .border_color(color(theme::YELLOW))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .when(self.hosting_screen, |d| {
                        d.child(pulse_dot("host-screen-pulse", px(8.), theme::YELLOW))
                    })
                    .child(icon(Icon::Shield, color(theme::YELLOW)).size(px(18.))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(220.))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(color(theme::TEXT_BRIGHT))
                                    .child(format!("{who} está acessando este computador")),
                            )
                            .when(self.hosting_screen, |d| {
                                d.child(badge(
                                    Some(Icon::Monitor),
                                    "Controle de tela ativo",
                                    theme::YELLOW,
                                    theme::BG,
                                    Some(theme::YELLOW),
                                ))
                            }),
                    )
                    .child(
                        div()
                            .text_size(theme::UI_SMALL)
                            .text_color(color(if self.hosting_screen { theme::YELLOW } else { theme::MUTED }))
                            .child(if self.hosting_screen {
                                "O Claude pode ver esta tela e usar o mouse e o teclado. Todas as ações aparecem no registro abaixo."
                            } else {
                                "Todas as ações aparecem ao vivo no registro de atividade abaixo."
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .when(self.hosting_screen, |d| {
                        d.child(
                            action_button(
                                "banner-stop-screen",
                                Some(Icon::Stop),
                                "Retirar controle da tela",
                                ButtonVariant::Warning,
                            )
                            .tooltip(tooltip(
                                "Impedir que o Claude veja ou controle a tela, mantendo a sessão de arquivos",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.stop_screen_control(cx))),
                        )
                    })
                    .child(
                        action_button("banner-end-hosting", Some(Icon::Unplug), "Encerrar acesso", ButtonVariant::Danger)
                            .tooltip(tooltip("Desconectar imediatamente quem está acessando este computador"))
                            .on_click(cx.listener(|this, _, _, cx| this.end_hosting(cx))),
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
                    .flex_wrap()
                    .items_center()
                    .gap(px(12.))
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(7.))
                    .bg(color(theme::BG))
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .child(dot(theme::YELLOW))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .flex_1()
                            .min_w(px(200.))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(color(theme::TEXT_BRIGHT))
                                    .child(issue.title.clone()),
                            )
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
        let formatted_id = identity::format_id(&self.my_id);
        let id_sel_key = selection_key(("home-id", &self.my_id));
        card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(section_title("Receber acesso"))
                    .child(
                        div()
                            .max_w(px(180.))
                            .ellipsis()
                            .px(px(7.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(color(theme::BG))
                            .border_1()
                            .border_color(color(theme::BORDER))
                            .text_size(px(11.))
                            .text_color(color(theme::MUTED))
                            .child(identity::machine_name()),
                    ),
            )
            .child(hint("Passe este ID para quem vai acessar este computador:"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .px(px(14.))
                    .py(px(12.))
                    .rounded(px(8.))
                    .bg(color(theme::BG))
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .child(
                        div()
                            .min_w_0()
                            .font_family(theme::code_family())
                            .text_size(px(26.))
                            .line_height(px(32.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child(SelectableText::new(id_sel_key, formatted_id, self.selection.clone()).nowrap()),
                    )
                    .child(
                        button("copy-id", if copied { "Copiado ✓" } else { "Copiar ID" }, false)
                            .when(copied, |d| d.border_color(color(theme::GREEN)).text_color(color(theme::GREEN)))
                            .tooltip(tooltip("Copiar o ID para a área de transferência"))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_id(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(dot(if self.host_error.is_some() {
                        theme::RED
                    } else if self.hosting.is_some() {
                        theme::YELLOW
                    } else {
                        theme::GREEN
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(theme::UI_SMALL)
                            .text_color(color(theme::MUTED))
                            .child(if self.hosting.is_some() {
                                "Sessão remota ativa neste computador."
                            } else {
                                "Pronto para receber conexões. Toda solicitação exige sua aprovação."
                            }),
                    ),
            )
            .when_some(self.host_error.as_ref(), |d, e| d.child(error_line(e.clone())))
    }

    fn render_connect_form(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (status, code, error, connecting) = match &self.connect {
            ConnectState::Connecting {
                status, verification_code, ..
            } => (Some(status.clone()), verification_code.clone(), None, true),
            ConnectState::Idle { error } => (None, None, error.clone(), false),
            ConnectState::Connected(_) => (None, None, None, false),
        };
        let focused = self.id_field.focus_handle(cx).is_focused(window);
        card()
            .child(section_title("Acessar outro computador"))
            .child(hint(
                "Digite o ID de 9 dígitos exibido no outro computador. A pessoa de lá precisará aprovar.",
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
                            .overflow_hidden()
                            .h(px(38.))
                            .px(px(12.))
                            .rounded(px(6.))
                            .bg(color(theme::BG))
                            .border_1()
                            .border_color(color(if focused { theme::FOCUS_BORDER } else { theme::BORDER }))
                            .cursor_text()
                            .text_size(px(15.))
                            .line_height(px(22.))
                            .on_click(cx.listener(|this, _, window, cx| this.id_field.update(cx, |f, _| f.focus(window))))
                            .child(self.id_field.clone()),
                    )
                    .child(if connecting {
                        button("cancel-connect", "Cancelar", false)
                            .h(px(38.))
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_connect(cx)))
                    } else {
                        button("connect", "Conectar", true)
                            .h(px(38.))
                            .on_click(cx.listener(|this, _, window, cx| this.start_connect(window, cx)))
                    }),
            )
            .when_some(status, |d, s| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(theme::UI_SMALL)
                        .text_color(color(theme::TEXT))
                        .child(spinner("connecting", px(13.), theme::ACCENT))
                        .child(div().flex_1().min_w_0().child(s)),
                )
            })
            .when_some(code, |d, verify| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(8.))
                        .bg(color(theme::BG))
                        .border_1()
                        .border_color(color(theme::ACCENT))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.))
                                .line_height(px(17.))
                                .text_color(color(theme::MUTED))
                                .child("Código de verificação — confirme que é idêntico na tela do outro computador:"),
                        )
                        .child(
                            div()
                                .flex_none()
                                .font_family(theme::code_family())
                                .text_size(px(20.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color(theme::TEXT_BRIGHT))
                                .child(verify),
                        ),
                )
            })
            .when_some(error, |d, e| d.child(error_line(e)))
    }

    fn render_recent_hosts(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connecting = matches!(self.connect, ConnectState::Connecting { .. });
        card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(icon(Icon::Clock, color(theme::MUTED)).size(px(14.)))
                    .child(section_title("Computadores recentes")),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .children(self.recent_hosts.iter().enumerate().map(|(i, host)| {
                        let id_connect = host.id.clone();
                        let id_remove = host.id.clone();
                        div()
                            .id(("recent-host", i))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(7.))
                            .bg(color(theme::BG))
                            .border_1()
                            .border_color(color(theme::BORDER))
                            .when(!connecting, |d| {
                                d.cursor_pointer()
                                    .hover(|s| s.bg(color(theme::HOVER)).border_color(color(theme::BORDER_STRONG)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.connect_to_id(&id_connect, window, cx);
                                    }))
                            })
                            .child(icon(Icon::Monitor, color(theme::ACCENT)).size(px(15.)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .ellipsis()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(color(theme::TEXT_BRIGHT))
                                                    .child(host.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .text_size(px(11.))
                                                    .text_color(color(theme::DIM))
                                                    .child(host.os.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .font_family(theme::code_family())
                                            .text_size(px(12.))
                                            .text_color(color(theme::MUTED))
                                            .child(identity::format_id(&host.id)),
                                    ),
                            )
                            .child(
                                icon_button(("remove-recent", i), Icon::Close, false)
                                    .tooltip(tooltip("Remover dos recentes"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.remove_recent_host(&id_remove, cx);
                                    })),
                            )
                    })),
            )
    }

    /// Where Claude runs: the Claude Code CLI on this computer (the user's Claude login) or the
    /// Anthropic API (per-token billing on the user's key), and whether it is ready.
    fn render_claude_card(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let config = self.claude_config();
        let api = config.backend == Backend::Anthropic;
        let has_key = config.api_key.is_some();
        let (dot_color, status_text): (_, gpui::SharedString) = match (api, has_key, self.claude_online) {
            (true, false, _) => (theme::YELLOW, "API da Anthropic: falta a chave".into()),
            (_, _, None) => (
                theme::YELLOW,
                if api {
                    "Verificando a chave…"
                } else {
                    "Procurando o Claude Code…"
                }
                .into(),
            ),
            (false, _, Some(true)) => (
                theme::GREEN,
                match &self.claude_version {
                    Some(v) => format!("Claude Code {v} pronto").into(),
                    None => "Claude Code pronto".into(),
                },
            ),
            (false, _, Some(false)) => (theme::RED, "Claude Code não encontrado".into()),
            (true, _, Some(true)) => (theme::GREEN, "API da Anthropic: chave aceita".into()),
            (true, _, Some(false)) => (theme::RED, "API da Anthropic: chave recusada ou sem conexão".into()),
        };
        // `RCD_BACKEND` in the environment wins over the buttons.
        let forced = config.backend != self.claude.backend;
        let checking = self.claude_online.is_none() && (!api || has_key);
        let choice = |id: &'static str, glyph: Icon, label: &'static str, backend: Backend, cx: &mut Context<Self>| {
            let on = config.backend == backend;
            div()
                .id(id)
                .flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .h(px(28.))
                .px(px(8.))
                .rounded(px(5.))
                .cursor_pointer()
                .text_size(theme::UI_SMALL)
                .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .when(on, |d| {
                    d.bg(color(theme::ELEVATED))
                        .border_1()
                        .border_color(color(theme::BORDER_STRONG))
                        .text_color(color(theme::TEXT_BRIGHT))
                })
                .when(!on, |d| {
                    d.text_color(color(theme::MUTED))
                        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT)))
                        .active(|s| s.bg(color(theme::SELECTED)))
                })
                .tooltip(tooltip(label))
                .child(icon(glyph, color(if on { theme::ACCENT } else { theme::MUTED })).size(px(12.)))
                .child(div().min_w_0().ellipsis().child(label))
                .on_click(cx.listener(move |this, _, _, cx| this.set_backend(backend, cx)))
        };
        card()
            .gap(px(10.))
            .py(px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(px(8.))
                            .child(if checking {
                                spinner("claude-check", px(12.), theme::ACCENT).into_any_element()
                            } else {
                                dot(dot_color).into_any_element()
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .ellipsis()
                                    .text_size(theme::UI_TEXT)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(color(theme::TEXT_BRIGHT))
                                    .child(status_text),
                            ),
                    )
                    .child(
                        icon_button("recheck-claude", Icon::Refresh, false)
                            .tooltip(tooltip(if api { "Testar a chave novamente" } else { "Procurar o Claude Code novamente" }))
                            .on_click(cx.listener(|this, _, _, cx| this.check_claude_status(cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(3.))
                    .p(px(3.))
                    .rounded(px(7.))
                    .bg(color(theme::BG))
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .child(choice("backend-cli", Icon::Terminal, "Claude Code CLI", Backend::ClaudeCode, cx))
                    .child(choice("backend-api", Icon::Key, "API da Anthropic", Backend::Anthropic, cx)),
            )
            .when(forced, |d| {
                d.child(hint("Escolhido pela variável de ambiente RCD_BACKEND, que prevalece sobre estes botões."))
            })
            .when(api, |d| d.child(self.render_api_key(window, cx)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(12.))
                    .text_color(color(theme::MUTED))
                    .child(div().min_w_0().ellipsis().font_family(theme::code_family()).child(config.base_url.clone()))
                    .child("·")
                    .child(div().min_w_0().ellipsis().child(format!("{} ({})", MODELS[self.model_ix], EFFORTS[self.effort_ix]))),
            )
            .child(hint(if api {
                "Cobrado por token na sua conta da Anthropic. O histórico vai com cache automático (relido a 10% do preço), resultados grandes são cortados em ~12 mil tokens e só as 3 capturas de tela mais recentes ficam na conversa."
            } else {
                "Usa o Claude Code instalado neste computador, com a sua conta do Claude. As ferramentas locais dele ficam desligadas: o Claude só age no computador remoto."
            }))
            .when(!api && self.claude_online == Some(false), |d| {
                d.child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .text_color(color(theme::DIM))
                        .child("Para controlar outro computador, instale o Claude Code (claude.com/claude-code) e entre na sua conta rodando `claude` num terminal, ou use a API da Anthropic. Para apenas receber acesso, nenhum dos dois é necessário."),
                )
            })
    }

    /// The saved key (only its ends), or the masked field to enter one.
    fn render_api_key(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let (Some(hint_text), false) = (self.claude.key_hint(), self.editing_api_key) {
            return div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(7.))
                .bg(color(theme::BG))
                .border_1()
                .border_color(color(theme::BORDER))
                .child(icon(Icon::Key, color(theme::GREEN)).size(px(13.)))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_none()
                                .whitespace_nowrap()
                                .text_size(theme::UI_SMALL)
                                .text_color(color(theme::MUTED))
                                .child("Chave salva"),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .ellipsis()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(color(theme::BAR))
                                .border_1()
                                .border_color(color(theme::BORDER))
                                .font_family(theme::code_family())
                                .text_size(px(11.5))
                                .text_color(color(theme::TEXT_BRIGHT))
                                .child(hint_text),
                        ),
                )
                .child(
                    button("api-key-change", "Trocar", false)
                        .h(px(26.))
                        .px(px(10.))
                        .text_size(theme::UI_SMALL)
                        .on_click(cx.listener(|this, _, window, cx| this.edit_api_key(true, window, cx))),
                )
                .child(
                    icon_button("api-key-remove", Icon::Trash, false)
                        .tooltip(tooltip("Remover a chave salva"))
                        .hover(|s| s.bg(color(theme::REMOVED_BG)))
                        .on_click(cx.listener(|this, _, _, cx| this.remove_api_key(cx))),
                )
                .into_any_element();
        }
        let focused = self.api_key_field.focus_handle(cx).is_focused(window);
        let typed = !self.api_key_field.read(cx).text().trim().is_empty();
        let env_key = self.claude.api_key.is_none() && self.claude_config().api_key.is_some();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("api-key-input")
                            .flex()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(px(6.))
                            .bg(color(theme::BG))
                            .border_1()
                            .border_color(color(if focused { theme::FOCUS_BORDER } else { theme::BORDER }))
                            .cursor_text()
                            .text_size(theme::UI_TEXT)
                            .on_click(cx.listener(|this, _, window, cx| this.api_key_field.update(cx, |f, _| f.focus(window))))
                            .child(self.api_key_field.clone()),
                    )
                    .child(
                        button("api-key-save", "Salvar", typed)
                            .h(px(32.))
                            .when(!typed, |b| b.opacity(0.45).cursor_default())
                            .when(typed, |b| b.on_click(cx.listener(|this, _, _, cx| this.save_api_key(cx)))),
                    )
                    .when(self.editing_api_key, |d| {
                        d.child(
                            button("api-key-cancel", "Cancelar", false)
                                .h(px(32.))
                                .on_click(cx.listener(|this, _, window, cx| this.edit_api_key(false, window, cx))),
                        )
                    }),
            )
            .child(hint(if env_key {
                "Usando ANTHROPIC_API_KEY do ambiente. Uma chave salva aqui passa a valer no lugar dela."
            } else {
                "Crie uma chave em console.anthropic.com. Ela fica só neste computador, num arquivo que só o seu usuário lê."
            }))
            .into_any_element()
    }

    fn render_activity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.host_log.len();
        card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(section_title("Atividade neste computador"))
                            .child(
                                div()
                                    .px(px(6.))
                                    .py(px(1.))
                                    .rounded(px(4.))
                                    .bg(color(theme::BG))
                                    .text_size(px(11.))
                                    .text_color(color(theme::MUTED))
                                    .child(count.to_string()),
                            ),
                    )
                    .child(
                        icon_button("clear-activity", Icon::Trash, false)
                            .tooltip(tooltip("Limpar registro de atividade"))
                            .on_click(cx.listener(|this, _, _, cx| this.clear_host_log(cx))),
                    ),
            )
            .child(
                div()
                    .id("activity-scroll")
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .max_h(px(260.))
                    .overflow_y_scroll()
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
                            .line_height(px(18.))
                            .child(div().w(px(12.)).flex_none().text_color(color(c)).child(mark))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .ellipsis()
                                    .font_family(theme::code_family())
                                    .text_color(color(theme::TEXT))
                                    .child(a.text.clone()),
                            )
                    })),
            )
    }
}

fn card() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(18.))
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
    div()
        .text_size(theme::UI_SMALL)
        .line_height(px(18.))
        .text_color(color(theme::MUTED))
        .child(text)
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
        .border_1()
        .border_color(color(theme::RED))
        .text_size(theme::UI_TEXT)
        .line_height(px(19.))
        .text_color(color(theme::TEXT_BRIGHT))
        .child(div().pt(px(2.)).child(icon(Icon::Close, color(theme::RED)).size(px(13.))))
        .child(div().flex_1().min_w_0().child(text))
        .into_any_element()
}

fn dot(c: u32) -> impl IntoElement {
    div().size(px(8.)).flex_none().rounded_full().bg(color(c))
}
