//! The collapsible panes (editor and file tree) and the status bar's popover menus (model and
//! thinking effort). A menu is driven by the mouse and the keyboard alike: arrows move one
//! shared highlight, Enter picks, Esc or a click elsewhere closes.

use std::time::{Duration, Instant};

use gpui::{actions, div, prelude::*, px, Context, Entity, FocusHandle, KeyDownEvent, Subscription, Window};

use crate::icons::{icon, Icon};
use crate::text_field::{TextField, TextFieldEvent};
use crate::theme::{self, color};
use crate::ui::{enter, menu_item, menu_title, popover};
use crate::workspace::{ConnectState, Workspace, DEFAULT_EFFORT, EFFORTS, MODELS};
use rcd_core::protocol::Access;

actions!(remote_claude_desk, [ToggleEditor, ToggleFiles]);

/// Which panes are showing. Each `*_shown` counts openings, so a pane's entrance animation
/// replays every time it comes back.
pub struct Panels {
    pub editor: bool,
    pub files: bool,
    pub editor_shown: usize,
    pub files_shown: usize,
}

impl Default for Panels {
    fn default() -> Self {
        Self {
            editor: true,
            files: true,
            editor_shown: 0,
            files_shown: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Menu {
    Model,
    Effort,
    Access,
}

pub struct OpenMenu {
    pub kind: Menu,
    /// Position in `menu_entries`, lit by hover and by the arrow keys.
    highlighted: usize,
    /// Keys the entrance animation of this opening.
    id: usize,
}

pub struct MenuState {
    focus: FocusHandle,
    model_filter: Entity<TextField>,
    openings: usize,
    /// A click outside closes the menu on mouse down; if that click was on the menu's own
    /// trigger, its click handler must not reopen it.
    dismissed: Option<(Menu, Instant)>,
    _subscriptions: Vec<Subscription>,
}

impl MenuState {
    pub fn new(window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        let model_filter = cx.new(|cx| TextField::new("Buscar modelo…", false, cx));
        let subscription = cx.subscribe_in(&model_filter, window, |this: &mut Workspace, _, ev, window, cx| match ev {
            TextFieldEvent::Changed => {
                if let Some(menu) = &mut this.menu {
                    menu.highlighted = 0;
                }
                cx.notify();
            }
            TextFieldEvent::Submit => this.menu_confirm(window, cx),
            TextFieldEvent::HistoryPrev => this.menu_move(-1, cx),
            TextFieldEvent::HistoryNext => this.menu_move(1, cx),
            TextFieldEvent::PasteImage(_) => {}
        });
        Self {
            focus: cx.focus_handle(),
            model_filter,
            openings: 0,
            dismissed: None,
            _subscriptions: vec![subscription],
        }
    }
}

impl Workspace {
    // ---------------------------------------------------------------------------------------
    // Panes

    pub fn toggle_editor(&mut self, cx: &mut Context<Self>) {
        self.panels.editor = !self.panels.editor;
        self.panels.editor_shown += self.panels.editor as usize;
        cx.notify();
    }

    pub fn toggle_files(&mut self, cx: &mut Context<Self>) {
        self.panels.files = !self.panels.files;
        self.panels.files_shown += self.panels.files as usize;
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // Menus

    /// The choices `kind` lists right now, as indices into `MODELS` or `EFFORTS`.
    fn menu_entries(&self, kind: Menu, cx: &Context<Self>) -> Vec<usize> {
        match kind {
            Menu::Model => {
                let filter = self.menus.model_filter.read(cx).text().trim().to_lowercase();
                (0..MODELS.len()).filter(|&i| MODELS[i].contains(filter.as_str())).collect()
            }
            // The default first, as Delta lists it.
            Menu::Effort => std::iter::once(DEFAULT_EFFORT)
                .chain((0..EFFORTS.len()).filter(|&i| i != DEFAULT_EFFORT))
                .collect(),
            Menu::Access => (0..Access::ALL.len()).collect(),
        }
    }

    fn current(&self, kind: Menu) -> usize {
        match kind {
            Menu::Model => self.model_ix,
            Menu::Effort => self.effort_ix,
            Menu::Access => Access::ALL.iter().position(|a| *a == self.access).unwrap_or(0),
        }
    }

    pub fn toggle_menu(&mut self, kind: Menu, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.as_ref().is_some_and(|m| m.kind == kind) {
            self.close_menu(window, cx);
            return;
        }
        if let Some((dismissed, at)) = self.menus.dismissed.take() {
            if dismissed == kind && at.elapsed() < Duration::from_millis(400) {
                return; // this click is the one that just closed it
            }
        }
        if kind == Menu::Model {
            self.menus.model_filter.update(cx, |f, cx| f.set_text("", cx));
        }
        let current = self.current(kind);
        let highlighted = self.menu_entries(kind, cx).iter().position(|&i| i == current).unwrap_or(0);
        self.menus.openings += 1;
        self.menu = Some(OpenMenu {
            kind,
            highlighted,
            id: self.menus.openings,
        });
        match kind {
            Menu::Model => self.menus.model_filter.update(cx, |f, _| f.focus(window)),
            Menu::Effort | Menu::Access => window.focus(&self.menus.focus),
        }
        cx.notify();
    }

    pub fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            // Back to where the user types next.
            let field = if matches!(self.connect, ConnectState::Connected(_)) {
                &self.composer
            } else {
                &self.id_field
            };
            field.update(cx, |f, _| f.focus(window));
            cx.notify();
        }
    }

    fn dismiss_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = &self.menu {
            self.menus.dismissed = Some((menu.kind, Instant::now()));
        }
        self.close_menu(window, cx);
    }

    fn menu_move(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(kind) = self.menu.as_ref().map(|m| m.kind) else { return };
        let len = self.menu_entries(kind, cx).len() as isize;
        if let Some(menu) = &mut self.menu {
            if len > 0 {
                menu.highlighted = (menu.highlighted as isize + delta).rem_euclid(len) as usize;
                cx.notify();
            }
        }
    }

    fn menu_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((kind, highlighted)) = self.menu.as_ref().map(|m| (m.kind, m.highlighted)) else {
            return;
        };
        if let Some(&choice) = self.menu_entries(kind, cx).get(highlighted) {
            self.choose(kind, choice, window, cx);
        }
    }

    fn choose(&mut self, kind: Menu, choice: usize, window: &mut Window, cx: &mut Context<Self>) {
        match kind {
            Menu::Model => self.model_ix = choice,
            Menu::Effort => self.effort_ix = choice,
            Menu::Access => {
                let next = Access::ALL[choice];
                let changed = self.access != next;
                self.access = next;
                // From the next tool call on, even in the middle of a turn.
                if let ConnectState::Connected(remote) = &self.connect {
                    remote.session.set_access(self.access);
                }
                if changed {
                    self.show_toast(format!("Modo de acesso: {}", self.access.label()), access_color(self.access), cx);
                }
            }
        }
        self.close_menu(window, cx);
    }

    fn on_menu_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self.menu.as_ref().map(|m| m.kind);
        match ev.keystroke.key.as_str() {
            "escape" => self.close_menu(window, cx),
            "up" => self.menu_move(-1, cx),
            "down" => self.menu_move(1, cx),
            // In the model menu Enter reaches the filter field first, which submits.
            "enter" if matches!(kind, Some(Menu::Effort | Menu::Access)) => self.menu_confirm(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The open menu's popover, if `kind` is the one open.
    pub fn render_menu(&self, kind: Menu, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let menu = self.menu.as_ref().filter(|m| m.kind == kind)?;
        let current = self.current(kind);
        let entries = self.menu_entries(kind, cx);
        let rows = entries.iter().enumerate().map(|(pos, &choice)| {
            let label = match kind {
                Menu::Model => div().child(MODELS[choice]),
                Menu::Effort => div().flex().gap(px(6.)).child(EFFORTS[choice]).when(choice == DEFAULT_EFFORT, |d| {
                    d.child(div().text_color(color(theme::MUTED)).child("(padrão)"))
                }),
                Menu::Access => {
                    let mode = Access::ALL[choice];
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(icon(access_icon(mode), color(access_color(mode))).size(px(13.)))
                        .child(mode.label())
                }
            };
            menu_item(("menu-item", pos), label, pos == menu.highlighted, choice == current)
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    if let Some(menu) = this.menu.as_mut().filter(|_| *hovered) {
                        if menu.highlighted != pos {
                            menu.highlighted = pos;
                            cx.notify();
                        }
                    }
                }))
                .on_click(cx.listener(move |this, _, window, cx| this.choose(kind, choice, window, cx)))
        });

        let model_provider = if self.claude_config().backend == rcd_core::agent::Backend::Anthropic {
            "Claude (API da Anthropic)"
        } else {
            "Claude (Claude Code CLI)"
        };
        let body = popover()
            .id("menu")
            .track_focus(&self.menus.focus)
            .on_key_down(cx.listener(Self::on_menu_key))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.dismiss_menu(window, cx)))
            .occlude()
            .map(|d| match kind {
                Menu::Model => d
                    .w(px(300.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .h(px(32.))
                            .px(px(8.))
                            .mb(px(4.))
                            .border_b_1()
                            .border_color(color(theme::BORDER))
                            .child(icon(Icon::Search, color(theme::DIM)).size(px(13.)))
                            .child(div().flex_1().min_w_0().overflow_hidden().child(self.menus.model_filter.clone())),
                    )
                    .child(menu_title(model_provider)),
                Menu::Effort => d.w(px(220.)).child(menu_title("Esforço de raciocínio")),
                Menu::Access => d.w(px(270.)).child(menu_title("Acesso do Claude")),
            })
            .children(rows)
            // What the highlighted mode means on this host (Windows cannot confine commands).
            .when(kind == Menu::Access, |d| {
                let os = match &self.connect {
                    ConnectState::Connected(remote) => remote.info.os.clone(),
                    _ => String::new(),
                };
                let shown = Access::ALL[entries.get(menu.highlighted).copied().unwrap_or(0)];
                d.child(
                    div()
                        .mt(px(4.))
                        .p(px(8.))
                        .rounded(px(5.))
                        .bg(color(theme::BG))
                        .border_1()
                        .border_color(color(theme::BORDER))
                        .flex()
                        .items_start()
                        .gap(px(7.))
                        .child(
                            div()
                                .pt(px(2.))
                                .child(icon(access_icon(shown), color(access_color(shown))).size(px(12.))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(11.5))
                                .line_height(px(16.))
                                .text_color(color(theme::MUTED))
                                .child(shown.description(&os)),
                        ),
                )
            })
            .when(entries.is_empty(), |d| {
                d.child(
                    div()
                        .px(px(8.))
                        .py(px(6.))
                        .text_color(color(theme::DIM))
                        .child("Nenhum modelo encontrado"),
                )
            });
        Some(enter(body, ("menu-enter", menu.id), 6.))
    }
}

/// The shields of the access menu, as harnesses draw them.
pub fn access_icon(access: Access) -> Icon {
    match access {
        Access::ReadOnly => Icon::Shield,
        Access::WorkspaceWrite => Icon::ShieldPen,
        Access::FullAccess => Icon::ShieldAlert,
    }
}

/// Semantic accent for each access mode.
pub fn access_color(access: Access) -> u32 {
    match access {
        Access::ReadOnly => theme::GREEN,
        Access::WorkspaceWrite => theme::ACCENT,
        Access::FullAccess => theme::YELLOW,
    }
}
