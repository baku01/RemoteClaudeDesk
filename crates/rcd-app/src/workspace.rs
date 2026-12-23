//! The window: thread pane (Claude, or the home dashboard), editor pane (remote files and the
//! terminal), and the remote file tree, with resizable split panes. This module owns the state
//! and the bridge between the Tokio side (host, session, agent) and GPUI.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    actions, div, prelude::*, px, Animation, AnimationExt as _, AsyncWindowContext, ClipboardItem, Context, CursorStyle, Entity,
    FocusHandle, Focusable, FontWeight, MouseButton, MouseMoveEvent, Pixels, SharedString, Subscription, Task, WeakEntity, Window,
};
use rcd_core::agent::models::{self, ModelInfo};
use rcd_core::agent::{self, Agent, AgentConfig, AgentEvent, Backend, ClaudeSettings, Usage};
use rcd_core::controller::{self, ConnectStatus, RemoteSession, SessionEvent};
use rcd_core::history::{self, SessionMeta};
use rcd_core::host::{self, Activity, ConnectionRequest, HostConfig, HostEvent, HostHandle};
use rcd_core::identity::{self, recent_hosts, Identity};
use rcd_core::net::{NetConfig, NetStatus, Node, PathKind};
use rcd_core::protocol::{Access, HostInfo, Image, Op, DEFAULT_PORT, DISCOVERY_PORT};
use rcd_core::tools::Outcome;
use tokio::sync::mpsc;

use crate::editor::{EditorCloseFind, EditorCloseTab, EditorFind, FindState, Tab};
use crate::icons::{icon, Icon};
use crate::menus::{ToggleEditor, ToggleFiles};
use crate::selectable_text::TextSelection;
use crate::terminal_view::TerminalView;
use crate::text_field::{TextField, TextFieldEvent};
use crate::theme::{self, color};
use crate::thread::{Thread, ThreadItem, ToolState};
use crate::tree::Tree;
use crate::ui::{action_button, enter, icon_button, toast, tooltip, ButtonVariant, Ellipsis as _, ENTER};

actions!(workspace, [OpenTerminal]);

pub enum UpdateState {
    None,
    Available(rcd_core::update::Release),
    Installing(String),
    /// Installed; takes effect after a restart.
    Ready(String),
    Failed(String),
}

const UPDATE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// `medium`: the index of `agent::DEFAULT_EFFORT`.
pub const DEFAULT_EFFORT: usize = 1;

/// `models` with `id` among them.
fn with_model(mut models: Vec<ModelInfo>, id: &str) -> Vec<ModelInfo> {
    if !models.iter().any(|m| m.id == id) {
        models.insert(0, ModelInfo::unlisted(id));
    }
    models
}

const HOST_LOG_LIMIT: usize = 500;
const PROMPT_HISTORY_LIMIT: usize = 60;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResizeTarget {
    ThreadEditor,
    EditorTree,
}

struct ResizeDrag {
    target: ResizeTarget,
    start_x: Pixels,
    start_value: f32,
}

pub enum ConnectState {
    Idle {
        error: Option<String>,
    },
    Connecting {
        status: String,
        verification_code: Option<String>,
        /// The attempt on Tokio; aborting it closes the socket, which withdraws the request.
        attempt: tokio::task::AbortHandle,
        _task: Task<()>,
    },
    Connected(Box<Remote>),
}

/// An accepted session with a remote host.
pub struct Remote {
    pub session: RemoteSession,
    pub info: HostInfo,
    agent: mpsc::UnboundedSender<AgentCommand>,
    pub running: bool,
    pub thread: Thread,
    pub tree: Tree,
    pub tabs: Vec<Tab>,
    pub active_tab: Option<usize>,
    pub terminal: Option<Entity<TerminalView>>,
    /// Set when the host ended the session; the thread stays readable.
    pub closed: Option<String>,
    /// Tokens of the turn running now and of the whole conversation, from each request's
    /// `usage`; shown at the end of every turn.
    pub turn_usage: Usage,
    pub turn_requests: u32,
    pub conversation_usage: Usage,
    /// The saved conversation this one is (see `history`), once its first turn ended.
    pub session_id: Option<String>,
    /// Downloads and uploads from the file tree (see `transfers`); they stop with the session.
    pub transfers: Vec<crate::transfers::TransferView>,
}

enum AgentCommand {
    Prompt {
        text: String,
        /// Attached to the prompt, ready for the API (see `rcd_core::images`).
        images: Vec<Image>,
        model: String,
        effort: Option<String>,
    },
    Cancel,
    Reset,
    /// Continue a saved conversation.
    Restore {
        meta: SessionMeta,
        messages: Vec<serde_json::Value>,
    },
}

/// Everything the Tokio side reports to the window.
enum Update {
    Host(HostEvent),
    Net(NetStatus),
    Agent(AgentEvent),
    TurnDone(Option<String>),
    Session(SessionEvent),
    /// The conversation was saved after a turn, or could not be. Boxed: the largest variant.
    Saved(Box<Result<SessionMeta, String>>),
}

pub struct Workspace {
    pub rt: tokio::runtime::Handle,
    pub my_id: String,
    identity: Identity,
    node: Option<Node>,
    pub net: NetStatus,
    pub permission_issues: Vec<rcd_core::permissions::Issue>,
    host: Option<HostHandle>,
    pub incoming: Option<ConnectionRequest>,
    /// The approval dialog's "let Claude see and use the screen" box; off for every request.
    pub approve_screen: bool,
    pub hosting: Option<String>,
    /// The current session may see and use this computer's screen.
    pub hosting_screen: bool,
    pub host_log: Vec<Activity>,
    pub host_error: Option<String>,
    pub recent_hosts: Vec<recent_hosts::RecentHost>,
    /// Where Claude runs (the Claude Code CLI or the API) and the API key, as saved in
    /// `claude.json`.
    pub claude: ClaudeSettings,
    /// Whether that service answered the last check; `None` while checking.
    pub claude_online: Option<bool>,
    /// The Claude Code CLI's version, when the last check found it.
    pub claude_version: Option<String>,
    /// Ignores a check that finishes after the settings changed.
    claude_check: u64,
    pub api_key_field: Entity<TextField>,
    /// The key field is open although a key is saved ("Trocar").
    pub editing_api_key: bool,

    pub id_field: Entity<TextField>,
    pub composer: Entity<TextField>,
    pub tree_filter: Entity<TextField>,
    pub selection: Entity<TextSelection>,
    pub editor_focus: FocusHandle,
    pub find: FindState,
    pub connect: ConnectState,
    /// The models to choose from: what the service listed, or a fallback until it does.
    pub models: Vec<ModelInfo>,
    /// Why the service's list could not be had.
    pub models_error: Option<SharedString>,
    /// The chosen model's ID.
    pub model: String,
    /// The chosen effort; `effort` is the one in use.
    pub effort_ix: usize,
    /// What Claude may do on the host (the access menu); kept across sessions.
    pub access: Access,
    pub id_copied: bool,
    pub _id_copied_reset: Option<Task<()>>,
    pub title_bar_pressed: bool,
    pub update: UpdateState,
    pub panels: crate::menus::Panels,
    pub menu: Option<crate::menus::OpenMenu>,
    pub menus: crate::menus::MenuState,

    // Resizable split panes
    thread_ratio: f32,
    tree_width: f32,
    resize: Option<ResizeDrag>,

    // Composer prompt history
    prompt_history: Vec<String>,
    prompt_history_ix: Option<usize>,
    prompt_draft: String,

    // Micro-feedback toast & screenshot zoom lightbox
    pub toast: Option<(usize, SharedString, u32)>,
    toast_seq: usize,
    _toast_reset: Option<Task<()>>,
    pub lightbox: Option<(Arc<gpui::Image>, SharedString)>,

    // Saved conversations (see `sessions`)
    pub saved_sessions: Vec<SessionMeta>,
    pub show_all_sessions: bool,
    /// A saved conversation open for reading on the home screen.
    pub history_view: Option<crate::sessions::HistoryView>,
    /// (host ID, conversation) to continue once connected to that host.
    pub resume_after_connect: Option<(String, String)>,
    /// Images attached to the next prompt.
    pub attachments: Vec<crate::sessions::Attachment>,
    pub attaching: usize,

    // File transfers (see `transfers`)
    pub transfer_seq: u64,
    pub transfer_ticking: bool,

    _update_checks: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(rt: tokio::runtime::Handle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let id_field = cx.new(|cx| {
            TextField::new("000 000 000", false, cx)
                .mono()
                .only(|c| c.is_ascii_digit() || c == ' ' || c == '-')
        });
        let composer = cx.new(|cx| TextField::new("Peça algo ao Claude na máquina remota…", true, cx).accepts_images());
        let tree_filter = cx.new(|cx| TextField::new("Filtrar arquivos…", false, cx));
        let api_key_field = cx.new(|cx| TextField::new("sk-ant-…", false, cx).mono().masked());
        let selection = cx.new(TextSelection::new);
        let (find, find_sub) = FindState::new(window, cx);

        let subscriptions = vec![
            find_sub,
            cx.observe(&selection, |_, _, cx| cx.notify()),
            cx.subscribe_in(&id_field, window, |this, _, ev, window, cx| {
                if matches!(ev, TextFieldEvent::Submit) {
                    this.start_connect(window, cx);
                }
            }),
            cx.subscribe_in(&composer, window, |this, _, ev, window, cx| match ev {
                TextFieldEvent::Submit => this.send_prompt(window, cx),
                TextFieldEvent::HistoryPrev => this.composer_history(-1, cx),
                TextFieldEvent::HistoryNext => this.composer_history(1, cx),
                TextFieldEvent::Changed => {
                    this.prompt_history_ix = None;
                    cx.notify();
                }
                TextFieldEvent::PasteImage(image) => this.attach_clipboard_image(image.clone(), cx),
            }),
            cx.subscribe_in(&api_key_field, window, |this, _, ev, _, cx| match ev {
                TextFieldEvent::Submit => this.save_api_key(cx),
                TextFieldEvent::Changed => cx.notify(),
                _ => {}
            }),
            cx.subscribe_in(&tree_filter, window, |_, _, ev, _, cx| {
                if matches!(ev, TextFieldEvent::Changed) {
                    cx.notify();
                }
            }),
        ];

        let identity = identity::load_or_create().unwrap_or_else(|_| Identity::generate());
        let my_id = identity.id.clone();
        let claude = ClaudeSettings::load();
        let config = AgentConfig::from_settings(&claude);
        let effort_ix = config
            .effort
            .as_deref()
            .and_then(|e| EFFORTS.iter().position(|x| *x == e))
            .unwrap_or(DEFAULT_EFFORT);
        let menus = crate::menus::MenuState::new(window, cx);
        let recent_hosts = recent_hosts::load();

        let mut this = Self {
            rt,
            my_id,
            identity,
            node: None,
            net: NetStatus::default(),
            permission_issues: Vec::new(),
            host: None,
            incoming: None,
            approve_screen: false,
            hosting: None,
            hosting_screen: false,
            host_log: Vec::new(),
            host_error: None,
            recent_hosts,
            claude,
            claude_online: None,
            claude_version: None,
            claude_check: 0,
            api_key_field,
            editing_api_key: false,
            id_field,
            composer,
            tree_filter,
            selection,
            editor_focus: cx.focus_handle(),
            find,
            connect: ConnectState::Idle { error: None },
            models: with_model(models::fallback(), &config.model),
            models_error: None,
            model: config.model,
            effort_ix,
            access: Access::default(),
            id_copied: false,
            _id_copied_reset: None,
            title_bar_pressed: false,
            update: UpdateState::None,
            panels: Default::default(),
            menu: None,
            menus,
            thread_ratio: 0.48,
            tree_width: f32::from(theme::TREE_WIDTH),
            resize: None,
            prompt_history: Vec::new(),
            prompt_history_ix: None,
            prompt_draft: String::new(),
            toast: None,
            toast_seq: 0,
            _toast_reset: None,
            lightbox: None,
            saved_sessions: history::list(),
            show_all_sessions: false,
            history_view: None,
            resume_after_connect: None,
            attachments: Vec::new(),
            attaching: 0,
            transfer_seq: 0,
            transfer_ticking: false,
            _update_checks: None,
            _subscriptions: subscriptions,
        };
        this.start_host(window, cx);
        this.check_permissions(None, cx);
        this.check_claude_status(cx);
        this.start_update_checks(cx);
        this.id_field.update(cx, |f, _| f.focus(window));
        this
    }

    // ---------------------------------------------------------------------------------------
    // Tokio -> window

    fn pump(&self, mut rx: mpsc::UnboundedReceiver<Update>, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
            while let Some(update) = rx.recv().await {
                if this.update_in(cx, |this, window, cx| this.apply(update, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        let terminal_only = matches!(update, Update::Session(SessionEvent::PtyOutput(_) | SessionEvent::PtyExit(_)));
        match update {
            Update::Host(ev) => self.on_host_event(ev, window),
            Update::Net(status) => self.net = status,
            Update::Agent(ev) => self.on_agent_event(ev, cx),
            Update::TurnDone(error) => {
                if let ConnectState::Connected(remote) = &mut self.connect {
                    remote.running = false;
                    // Close any thinking block that was interrupted mid-stream.
                    if let Some(ix) = remote
                        .thread
                        .rposition(|i| matches!(i, ThreadItem::Thinking { finished: false, .. }))
                    {
                        remote.thread.update(ix, |item| {
                            if let ThreadItem::Thinking {
                                finished,
                                started_at,
                                duration,
                                ..
                            } = item
                            {
                                *finished = true;
                                *duration = Some(started_at.elapsed());
                            }
                        });
                    }
                    if let Some(e) = error {
                        remote.thread.push(ThreadItem::Notice { text: e, error: true });
                    }
                    if remote.turn_requests > 0 {
                        let line = crate::thread::usage_line(&remote.turn_usage, remote.turn_requests, &remote.conversation_usage);
                        remote.thread.push(ThreadItem::Usage(line));
                        remote.turn_requests = 0;
                    }
                }
                self.composer.update(cx, |f, _| f.focus(window));
            }
            Update::Session(ev) => self.on_session_event(ev, cx),
            Update::Saved(result) => self.on_saved(*result, cx),
        }
        if !terminal_only {
            cx.notify();
        }
    }

    // ---------------------------------------------------------------------------------------
    // Claude check, permissions & self-update

    /// The settings in effect: the saved ones, with environment overrides (`RCD_BACKEND`...).
    pub fn claude_config(&self) -> AgentConfig {
        AgentConfig::from_settings(&self.claude)
    }

    /// A fresh list from the service. The chosen model stays, unless the service does not have
    /// it; one asked for by `RCD_MODEL` stays anyway.
    fn set_models(&mut self, listed: anyhow::Result<Vec<ModelInfo>>) {
        match listed {
            Ok(mut listed) => {
                let env = std::env::var("RCD_MODEL").is_ok_and(|m| m == self.model);
                if env {
                    listed = with_model(listed, &self.model);
                } else if !listed.iter().any(|m| m.id == self.model) {
                    if let Some(model) = models::preferred(&listed) {
                        self.model.clone_from(&model.id);
                    }
                }
                self.models = listed;
                self.models_error = None;
            }
            Err(e) => self.models_error = Some(format!("{e:#}").into()),
        }
    }

    pub fn model_name(&self) -> SharedString {
        let known = self.models.iter().find(|m| m.id == self.model);
        known.map_or(&self.model, |m| &m.name).clone().into()
    }

    pub fn accepts_effort(&self, ix: usize) -> bool {
        let model = self.models.iter().find(|m| m.id == self.model);
        model.is_none_or(|m| m.accepts_effort(EFFORTS[ix]))
    }

    /// The effort in use, as an index into `EFFORTS`: the chosen one, or the nearest below (else
    /// above) that the model accepts.
    pub fn effort(&self) -> usize {
        let below = (0..=self.effort_ix).rev();
        let above = self.effort_ix + 1..EFFORTS.len();
        below.chain(above).find(|&ix| self.accepts_effort(ix)).unwrap_or(self.effort_ix)
    }

    /// Looks for the Claude Code CLI (and asks its version), or checks the API key against the
    /// API (free), and refreshes the list of models.
    pub fn check_claude_status(&mut self, cx: &mut Context<Self>) {
        self.claude_online = None;
        self.claude_check += 1;
        let seq = self.claude_check;
        let config = self.claude_config();
        let check = self.rt.spawn(async move {
            match config.backend {
                Backend::ClaudeCode => agent::cli::version().await,
                Backend::Anthropic => agent::check(&config).await.then(String::new),
            }
        });
        let config = self.claude_config();
        let listing = self.rt.spawn(async move { models::list(&config).await });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let Ok(listed) = listing.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.claude_check == seq {
                    this.set_models(listed);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let found = check.await.ok().flatten();
            let _ = this.update(cx, |this, cx| {
                if this.claude_check == seq {
                    this.claude_online = Some(found.is_some());
                    this.claude_version = found.filter(|v| !v.is_empty());
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Applies to the next connection; a session keeps the service it started with.
    pub fn set_backend(&mut self, backend: Backend, cx: &mut Context<Self>) {
        if self.claude.backend == backend {
            return;
        }
        self.claude.backend = backend;
        self.editing_api_key = false;
        let msg = match backend {
            Backend::ClaudeCode => "Usando o Claude Code CLI",
            Backend::Anthropic => "Usando API da Anthropic",
        };
        self.save_claude_settings(Some((msg, theme::ACCENT)), cx);
    }

    pub fn save_api_key(&mut self, cx: &mut Context<Self>) {
        let key = self.api_key_field.read(cx).text().trim().to_string();
        if key.is_empty() {
            return;
        }
        self.claude.api_key = Some(key);
        self.editing_api_key = false;
        self.api_key_field.update(cx, |f, cx| f.set_text("", cx));
        self.save_claude_settings(Some(("Chave da API salva", theme::GREEN)), cx);
    }

    pub fn remove_api_key(&mut self, cx: &mut Context<Self>) {
        self.claude.api_key = None;
        self.editing_api_key = false;
        self.save_claude_settings(Some(("Chave da API removida", theme::YELLOW)), cx);
    }

    pub fn edit_api_key(&mut self, editing: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_api_key = editing;
        self.api_key_field.update(cx, |f, cx| f.set_text("", cx));
        if editing {
            self.api_key_field.update(cx, |f, _| f.focus(window));
        }
        cx.notify();
    }

    fn save_claude_settings(&mut self, feedback: Option<(&'static str, u32)>, cx: &mut Context<Self>) {
        if let Err(e) = self.claude.save() {
            self.show_toast(format!("Não foi possível salvar: {e:#}"), theme::RED, cx);
        } else if let Some((msg, accent)) = feedback {
            self.show_toast(msg, accent, cx);
        }
        self.check_claude_status(cx);
    }

    pub fn check_permissions(&mut self, action: Option<rcd_core::permissions::Action>, cx: &mut Context<Self>) {
        let rt = self.rt.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let issues = rt
                .spawn_blocking(move || {
                    if let Some(action) = action {
                        let _ = rcd_core::permissions::run(action);
                    }
                    rcd_core::permissions::request_at_startup()
                })
                .await
                .unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.permission_issues = issues;
                cx.notify();
            });
        })
        .detach();
    }

    fn start_update_checks(&mut self, cx: &mut Context<Self>) {
        if cfg!(debug_assertions) || std::env::var_os("RCD_NO_UPDATE").is_some() {
            return;
        }
        let rt = self.rt.clone();
        self._update_checks = Some(cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let mut delay = std::time::Duration::from_secs(5);
            loop {
                cx.background_executor().timer(delay).await;
                delay = UPDATE_INTERVAL;
                let found = match rt.spawn(rcd_core::update::check()).await {
                    Ok(Ok(found)) => found,
                    _ => continue,
                };
                let Some(release) = found else { continue };
                let keep_going = this
                    .update(cx, |this, cx| {
                        if matches!(this.update, UpdateState::None | UpdateState::Failed(_)) {
                            this.update = UpdateState::Available(release);
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        }));
    }

    pub fn install_update(&mut self, cx: &mut Context<Self>) {
        let UpdateState::Available(release) = &self.update else { return };
        let release = release.clone();
        self.update = UpdateState::Installing(release.version.clone());
        let install = self
            .rt
            .spawn(async move { rcd_core::update::install(&release).await.map(|_| release.version) });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = install.await;
            let _ = this.update(cx, |this, cx| {
                this.update = match result {
                    Ok(Ok(version)) => UpdateState::Ready(version),
                    Ok(Err(e)) => UpdateState::Failed(format!("{e:#}")),
                    Err(e) => UpdateState::Failed(e.to_string()),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn restart_for_update(&mut self, cx: &mut Context<Self>) {
        match rcd_core::update::restart() {
            Ok(()) => cx.quit(),
            Err(e) => {
                self.update = UpdateState::Failed(format!("reinício: {e:#}"));
                cx.notify();
            }
        }
    }

    // ---------------------------------------------------------------------------------------
    // Host side

    fn start_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let port = std::env::var("RCD_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
        let _guard = self.rt.enter();
        let node = match Node::start(self.identity.clone(), NetConfig::public(port, DISCOVERY_PORT)) {
            Ok(node) => node,
            Err(e) => {
                self.host_error = Some(format!("A rede não pôde iniciar: {e:#}"));
                return;
            }
        };
        let config = HostConfig {
            name: identity::machine_name(),
            root: directories_home(),
        };
        let (handle, mut events) = host::start(config, node.clone());
        let mut status = node.status();
        let (tx, rx) = mpsc::unbounded_channel();
        let net_tx = tx.clone();
        self.rt.spawn(async move {
            while let Some(ev) = events.recv().await {
                if tx.send(Update::Host(ev)).is_err() {
                    break;
                }
            }
        });
        self.rt.spawn(async move {
            loop {
                let current = status.borrow_and_update().clone();
                if net_tx.send(Update::Net(current)).is_err() || status.changed().await.is_err() {
                    break;
                }
            }
        });
        self.pump(rx, window, cx);
        self.host = Some(handle);
        self.node = Some(node);
    }

    fn on_host_event(&mut self, ev: HostEvent, window: &mut Window) {
        match ev {
            HostEvent::Incoming(req) => {
                if let Some(old) = self.incoming.replace(req) {
                    old.reject();
                }
                self.approve_screen = false;
                window.activate_window();
            }
            HostEvent::RequestWithdrawn { reason } => {
                self.incoming = None;
                self.log_host(reason);
            }
            HostEvent::SessionStarted {
                client_name,
                peer,
                path,
                screen,
            } => {
                self.hosting = Some(format!("{client_name} ({})", path.label()));
                self.hosting_screen = screen;
                self.log_host(format!("{client_name} conectou de {} ({})", peer.ip().to_canonical(), path.label()));
                if screen {
                    self.log_host("o Claude pode ver a tela e usar o mouse e o teclado".into());
                }
            }
            HostEvent::ScreenStopped => self.hosting_screen = false,
            HostEvent::Activity(a) => {
                if let Some(existing) = self.host_log.iter_mut().rev().find(|x| x.id == a.id) {
                    *existing = a;
                } else {
                    self.host_log.push(a);
                    if self.host_log.len() > HOST_LOG_LIMIT {
                        self.host_log.remove(0);
                    }
                }
            }
            HostEvent::SessionEnded { reason } => {
                self.hosting = None;
                self.hosting_screen = false;
                self.log_host(reason);
            }
            HostEvent::Error(e) => self.host_error = Some(e),
        }
    }

    fn log_host(&mut self, text: String) {
        let id = self.host_log.last().map_or(0, |a| a.id) + 1_000_000;
        self.host_log.push(Activity {
            id,
            text,
            state: host::ActivityState::Info,
        });
    }

    pub fn clear_host_log(&mut self, cx: &mut Context<Self>) {
        self.host_log.clear();
        self.show_toast("Registro de atividade limpo", theme::ACCENT, cx);
    }

    pub fn show_toast(&mut self, message: impl Into<SharedString>, accent: u32, cx: &mut Context<Self>) {
        self.toast_seq += 1;
        let seq = self.toast_seq;
        self.toast = Some((seq, message.into(), accent));
        self._toast_reset = Some(cx.spawn(async move |this: WeakEntity<Self>, cx| {
            cx.background_executor().timer(Duration::from_millis(2100)).await;
            let _ = this.update(cx, |this, cx| {
                if this.toast.as_ref().is_some_and(|(id, _, _)| *id == seq) {
                    this.toast = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub fn copy_with_toast(&mut self, text: String, label: impl Into<SharedString>, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_toast(label, theme::GREEN, cx);
    }

    pub fn open_lightbox(&mut self, image: Arc<gpui::Image>, caption: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.lightbox = Some((image, caption.into()));
        cx.notify();
    }

    pub fn close_lightbox(&mut self, cx: &mut Context<Self>) {
        if self.lightbox.take().is_some() {
            cx.notify();
        }
    }

    pub fn decide_incoming(&mut self, accept: bool, cx: &mut Context<Self>) {
        if let Some(req) = self.incoming.take() {
            if accept {
                req.accept(self.approve_screen)
            } else {
                self.log_host(format!("pedido de {} recusado", req.client_name));
                req.reject()
            }
        }
        cx.notify();
    }

    /// Takes the screen back from Claude for the rest of the session.
    pub fn stop_screen_control(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.stop_screen();
        }
        self.show_toast("Controle da tela retirado", theme::YELLOW, cx);
    }

    pub fn end_hosting(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.end_session();
        }
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // Controller side

    pub fn connect_to_id(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.id_field.update(cx, |f, cx| f.set_text(identity::format_id(id), cx));
        self.start_connect(window, cx);
    }

    pub fn remove_recent_host(&mut self, id: &str, cx: &mut Context<Self>) {
        recent_hosts::remove(id);
        self.recent_hosts.retain(|h| h.id != id);
        cx.notify();
    }

    pub fn start_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.connect, ConnectState::Connecting { .. } | ConnectState::Connected(_)) {
            return;
        }
        // Set again by `resume_saved_session` right after this, for its own connection only.
        self.resume_after_connect = None;
        let id = identity::normalize_id(self.id_field.read(cx).text());
        if !identity::is_valid_id(&id) {
            self.connect = ConnectState::Idle {
                error: Some("Digite o ID de 9 dígitos mostrado no outro computador.".into()),
            };
            cx.notify();
            return;
        }
        if id == self.my_id {
            self.connect = ConnectState::Idle {
                error: Some("Esse é o ID deste computador.".into()),
            };
            cx.notify();
            return;
        }
        let Some(node) = self.node.clone() else {
            self.connect = ConnectState::Idle {
                error: self
                    .host_error
                    .clone()
                    .or_else(|| Some("A rede deste computador não iniciou.".into())),
            };
            cx.notify();
            return;
        };
        let (status_tx, mut status_rx) = mpsc::unbounded_channel::<(String, Option<String>)>();
        let target = id.clone();
        let connecting = self.rt.spawn(async move {
            controller::connect(&node, &target, |s| {
                let msg = match s {
                    ConnectStatus::Searching => (
                        format!("Procurando {} na rede local e na internet…", identity::format_id(&target)),
                        None,
                    ),
                    ConnectStatus::Found { lan: true } => ("Encontrado na rede local. Conectando…".into(), None),
                    ConnectStatus::Found { lan: false } => ("Encontrado pela internet. Abrindo caminho direto…".into(), None),
                    ConnectStatus::Connecting(addr) => (
                        format!("Caminho aberto ({}). Conectando com segurança…", PathKind::of(addr, false).label()),
                        None,
                    ),
                    ConnectStatus::WaitingForApproval { code } => ("Aguardando a outra pessoa aceitar o pedido…".into(), Some(code)),
                };
                let _ = status_tx.send(msg);
            })
            .await
        });
        let attempt = connecting.abort_handle();
        let task = cx.spawn_in(window, async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
            let status_pump = {
                let this = this.clone();
                let mut cx = cx.clone();
                async move {
                    while let Some((status, code)) = status_rx.recv().await {
                        let _ = this.update(&mut cx, |this, cx| {
                            if let ConnectState::Connecting {
                                status: s,
                                verification_code,
                                ..
                            } = &mut this.connect
                            {
                                *s = status;
                                *verification_code = code;
                                cx.notify();
                            }
                        });
                    }
                }
            };
            let (result, _) = join(connecting, status_pump).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok((session, info, events))) => this.connected(session, info, events, window, cx),
                    Ok(Err(e)) => {
                        this.connect = ConnectState::Idle {
                            error: Some(format!("{e:#}")),
                        }
                    }
                    Err(e) => {
                        this.connect = ConnectState::Idle {
                            error: Some(e.to_string()),
                        }
                    }
                }
                cx.notify();
            });
        });
        self.connect = ConnectState::Connecting {
            status: "Procurando…".into(),
            verification_code: None,
            attempt,
            _task: task,
        };
        cx.notify();
    }

    pub fn cancel_connect(&mut self, cx: &mut Context<Self>) {
        if let ConnectState::Connecting { attempt, .. } = &self.connect {
            attempt.abort();
        }
        self.resume_after_connect = None;
        self.connect = ConnectState::Idle { error: None };
        cx.notify();
    }

    fn connected(
        &mut self,
        session: RemoteSession,
        info: HostInfo,
        mut events: mpsc::UnboundedReceiver<SessionEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let session_tx = tx.clone();
        self.rt.spawn(async move {
            while let Some(ev) = events.recv().await {
                if session_tx.send(Update::Session(ev)).is_err() {
                    break;
                }
            }
        });
        session.set_access(self.access);
        let (agent_tx, agent_rx) = mpsc::unbounded_channel();
        let mut config = self.claude_config();
        config.model.clone_from(&self.model);
        config.effort = Some(EFFORTS[self.effort()].into());
        self.rt
            .spawn(agent_loop(Agent::new(config, &info), info.clone(), session.clone(), agent_rx, tx));
        self.pump(rx, window, cx);

        let remote = Box::new(Remote {
            session,
            tree: Tree::new(info.root.clone(), info.os == "Windows"),
            info,
            agent: agent_tx,
            running: false,
            thread: Thread::default(),
            tabs: Vec::new(),
            active_tab: None,
            terminal: None,
            closed: None,
            turn_usage: Usage::default(),
            turn_requests: 0,
            conversation_usage: Usage::default(),
            session_id: None,
            transfers: Vec::new(),
        });
        let root = remote.info.root.clone();
        self.connect = ConnectState::Connected(remote);
        self.history_view = None;
        if let Some((host_id, session)) = self.resume_after_connect.take() {
            self.restore_session(&host_id, &session, cx);
        }
        self.recent_hosts = recent_hosts::load();
        self.tree_filter.update(cx, |f, cx| f.set_text("", cx));
        self.find.open = false;
        self.find.matches.clear();
        self.load_dir(root, cx);
        self.check_claude_status(cx);
        self.composer.update(cx, |f, _| f.focus(window));
    }

    /// Continues saved conversation `id` in the session just opened, if it is with `host_id`
    /// (see `resume_saved_session`): the thread shows it again and the agent picks it up.
    fn restore_session(&mut self, host_id: &str, id: &str, cx: &mut Context<Self>) {
        let loaded = history::load(id);
        let Some(remote) = self.remote_mut() else { return };
        if remote.info.id != host_id {
            return;
        }
        match loaded {
            Ok((meta, messages)) => {
                remote.thread = Thread::from_transcript(history::transcript(&messages));
                remote.conversation_usage = meta.usage;
                remote.session_id = Some(meta.id.clone());
                let text = format!("Conversa retomada: {}", meta.title);
                let _ = remote.agent.send(AgentCommand::Restore { meta, messages });
                remote.thread.push(ThreadItem::Notice { text, error: false });
                remote.thread.scroll_to_end();
                self.show_toast("Conversa retomada", theme::GREEN, cx);
            }
            Err(e) => self.show_toast(format!("Não foi possível retomar a conversa: {e:#}"), theme::RED, cx),
        }
    }

    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        if let ConnectState::Connected(remote) = &self.connect {
            let _ = remote.agent.send(AgentCommand::Cancel);
        }
        self.find.open = false;
        self.find.matches.clear();
        self.selection.update(cx, |s, cx| s.clear(cx));
        self.connect = ConnectState::Idle { error: None };
        cx.notify();
    }

    pub fn new_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(remote) = self.remote_mut() else { return };
        if remote.running {
            let _ = remote.agent.send(AgentCommand::Cancel);
            remote.running = false;
        }
        let _ = remote.agent.send(AgentCommand::Reset);
        remote.thread.clear();
        remote.conversation_usage = Usage::default();
        remote.session_id = None;
        self.selection.update(cx, |s, cx| s.clear(cx));
        self.composer.update(cx, |f, _| f.focus(window));
        self.show_toast("Nova conversa iniciada", theme::ACCENT, cx);
    }

    pub fn remote(&self) -> Option<&Remote> {
        match &self.connect {
            ConnectState::Connected(r) => Some(r),
            _ => None,
        }
    }

    pub fn remote_mut(&mut self) -> Option<&mut Remote> {
        match &mut self.connect {
            ConnectState::Connected(r) => Some(r),
            _ => None,
        }
    }

    pub fn call_remote(&self, op: Op, cx: &mut Context<Self>, done: impl FnOnce(&mut Self, Outcome, &mut Context<Self>) + 'static) {
        let Some(remote) = self.remote() else { return };
        let session = remote.session.clone();
        let call = self.rt.spawn(async move { session.call(op).await });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = match call.await {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => Outcome::err(format!("{e:#}")),
                Err(e) => Outcome::err(e.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                done(this, outcome, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn composer_history(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.prompt_history.is_empty() {
            return;
        }
        let len = self.prompt_history.len();
        let next = match (self.prompt_history_ix, delta) {
            (None, -1) => {
                self.prompt_draft = self.composer.read(cx).text().to_string();
                Some(len - 1)
            }
            (None, _) => return,
            (Some(ix), -1) => Some(ix.saturating_sub(1)),
            (Some(ix), 1) if ix + 1 < len => Some(ix + 1),
            (Some(_), 1) => None,
            (cur, _) => cur,
        };
        let text = match next {
            Some(ix) => self.prompt_history[ix].clone(),
            None => self.prompt_draft.clone(),
        };
        self.composer.update(cx, |f, cx| f.set_text(text, cx));
        // Restore index after set_text emitted Changed.
        self.prompt_history_ix = next;
        cx.notify();
    }

    pub fn send_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text().trim().to_string();
        let (model, effort) = (self.model.clone(), EFFORTS[self.effort()].to_string());
        // Not while an attachment is still being prepared: it would go with the next prompt.
        let attaching = self.attaching > 0;
        let has_images = !self.attachments.is_empty();
        let Some(remote) = self.remote_mut() else { return };
        if (text.is_empty() && !has_images) || attaching || remote.running || remote.closed.is_some() {
            return;
        }
        let attachments = std::mem::take(&mut self.attachments);
        let Some(remote) = self.remote_mut() else { return };
        remote.thread.push(ThreadItem::User {
            text: text.clone(),
            images: attachments.iter().map(|a| a.preview.clone()).collect(),
        });
        remote.thread.scroll_to_end();
        remote.running = true;
        remote.turn_usage = Usage::default();
        remote.turn_requests = 0;
        let _ = remote.agent.send(AgentCommand::Prompt {
            text: text.clone(),
            images: attachments.into_iter().map(|a| a.image).collect(),
            model,
            effort: Some(effort),
        });
        if text.is_empty() {
            self.composer.update(cx, |f, _| f.focus(window));
            cx.notify();
            return;
        }
        if self.prompt_history.last().map(String::as_str) != Some(text.as_str()) {
            self.prompt_history.push(text);
            if self.prompt_history.len() > PROMPT_HISTORY_LIMIT {
                self.prompt_history.remove(0);
            }
        }
        self.prompt_history_ix = None;
        self.prompt_draft.clear();
        self.composer.update(cx, |f, cx| f.set_text("", cx));
        self.composer.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote() {
            if remote.running {
                let _ = remote.agent.send(AgentCommand::Cancel);
            }
        }
        cx.notify();
    }

    fn on_agent_event(&mut self, ev: AgentEvent, cx: &mut Context<Self>) {
        let mut open: Option<String> = None;
        let mut refresh_tree = false;
        let Some(remote) = self.remote_mut() else { return };
        match ev {
            AgentEvent::ThinkingStarted => {
                remote.thread.push(ThreadItem::Thinking {
                    text: String::new(),
                    finished: false,
                    collapsed: false,
                    started_at: Instant::now(),
                    duration: None,
                });
            }
            AgentEvent::ThinkingDelta(delta) => match remote.thread.last() {
                Some(ThreadItem::Thinking { finished: false, .. }) => {
                    let last = remote.thread.len() - 1;
                    remote.thread.update(last, |item| {
                        if let ThreadItem::Thinking { text, .. } = item {
                            text.push_str(&delta);
                        }
                    });
                }
                _ => {
                    remote.thread.push(ThreadItem::Thinking {
                        text: delta,
                        finished: false,
                        collapsed: false,
                        started_at: Instant::now(),
                        duration: None,
                    });
                }
            },
            AgentEvent::ThinkingFinished => {
                if let Some(ix) = remote
                    .thread
                    .rposition(|i| matches!(i, ThreadItem::Thinking { finished: false, .. }))
                {
                    remote.thread.update(ix, |item| {
                        if let ThreadItem::Thinking {
                            finished,
                            started_at,
                            duration,
                            ..
                        } = item
                        {
                            *finished = true;
                            *duration = Some(started_at.elapsed());
                        }
                    });
                }
            }
            AgentEvent::TextDelta(text) => match remote.thread.last() {
                Some(ThreadItem::Assistant(_)) => {
                    let last = remote.thread.len() - 1;
                    remote.thread.update(last, |item| {
                        if let ThreadItem::Assistant(s) = item {
                            s.push_str(&text);
                        }
                    });
                }
                _ => remote.thread.push(ThreadItem::Assistant(text)),
            },
            AgentEvent::ToolStarted { id, name, input } => {
                if name == "read" {
                    // Images show in the tool card, not as text in the editor.
                    let image = |p: &str| {
                        let ext = p.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
                        ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"].contains(&ext.as_str())
                    };
                    open = input["path"]
                        .as_str()
                        .filter(|p| !p.contains(".claude-code-proxy") && !image(p))
                        .map(String::from);
                }
                remote.thread.push(ThreadItem::Tool {
                    id,
                    name,
                    input,
                    state: ToolState::Running,
                    output: String::new(),
                    image: None,
                    expanded: false,
                });
            }
            AgentEvent::Usage(usage) => {
                remote.turn_usage.add(&usage);
                remote.conversation_usage.add(&usage);
                remote.turn_requests += 1;
            }
            AgentEvent::ToolFinished { id, ok, output, image } => {
                // Decoded once here, not on every frame.
                let picture = image.as_ref().and_then(crate::sessions::preview);
                let found = remote.thread.rposition(|t| matches!(t, ThreadItem::Tool { id: i, .. } if *i == id));
                if let Some(ix) = found {
                    remote.thread.update(ix, |item| {
                        if let ThreadItem::Tool {
                            name,
                            input,
                            state,
                            output: out,
                            image: shown,
                            ..
                        } = item
                        {
                            *state = if ok { ToolState::Done } else { ToolState::Failed };
                            *out = output;
                            *shown = picture;
                            if ok && (name == "edit" || name == "write") {
                                open = input["path"].as_str().map(String::from);
                                refresh_tree = true;
                            }
                            if name == "bash" {
                                refresh_tree = true;
                            }
                        }
                    });
                }
            }
        }
        if let Some(path) = open {
            self.open_file(&path, cx);
        }
        if refresh_tree {
            self.refresh_tree(cx);
        }
    }

    fn on_session_event(&mut self, ev: SessionEvent, cx: &mut Context<Self>) {
        let Some(remote) = self.remote_mut() else { return };
        match ev {
            SessionEvent::PtyOutput(data) => {
                if let Some(t) = &remote.terminal {
                    t.update(cx, |t, cx| t.feed(&data, cx));
                }
            }
            SessionEvent::PtyExit(code) => {
                if let Some(t) = &remote.terminal {
                    t.update(cx, |t, cx| t.exited(code, cx));
                }
            }
            SessionEvent::Closed(reason) => {
                remote.running = false;
                remote.thread.push(ThreadItem::Notice {
                    text: format!("Sessão encerrada: {reason}"),
                    error: true,
                });
                remote.closed = Some(reason);
            }
        }
    }

    pub fn open_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.panels.editor {
            self.panels.editor = true;
            self.panels.editor_shown += 1;
        }
        let Some(remote) = self.remote_mut() else { return };
        if remote.closed.is_some() {
            return;
        }
        let terminal = match &remote.terminal {
            Some(t) => t.clone(),
            None => {
                let session = remote.session.clone();
                let t = cx.new(|cx| TerminalView::new(session, cx));
                remote.terminal = Some(t.clone());
                t
            }
        };
        let ix = match remote.tabs.iter().position(|t| t.is_terminal()) {
            Some(ix) => ix,
            None => {
                remote.tabs.push(Tab::terminal());
                remote.tabs.len() - 1
            }
        };
        remote.active_tab = Some(ix);
        let focus = terminal.read(cx).focus_handle(cx);
        window.focus(&focus);
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // Resizable split panes

    fn on_resize_move(&mut self, ev: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = &self.resize else { return };
        let dx = f32::from(ev.position.x - drag.start_x);
        let viewport_w = f32::from(window.viewport_size().width).max(400.);
        match drag.target {
            ResizeTarget::ThreadEditor => {
                let tree_w = if self.panels.files { self.tree_width } else { 0. };
                let avail = (viewport_w - tree_w).max(320.);
                self.thread_ratio = (drag.start_value + dx / avail).clamp(0.25, 0.78);
            }
            ResizeTarget::EditorTree => {
                self.tree_width = (drag.start_value - dx).clamp(f32::from(theme::TREE_MIN_WIDTH), f32::from(theme::TREE_MAX_WIDTH));
            }
        }
        cx.notify();
    }
}

fn directories_home() -> std::path::PathBuf {
    std::env::var_os("RCD_ROOT")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(std::path::PathBuf::from))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

async fn join<A: std::future::Future, B: std::future::Future>(a: A, b: B) -> (A::Output, B::Output) {
    use std::pin::pin;
    use std::task::Poll;
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut ra = None;
    let mut rb = None;
    std::future::poll_fn(|cx| {
        if ra.is_none() {
            if let Poll::Ready(v) = a.as_mut().poll(cx) {
                ra = Some(v);
            }
        }
        if rb.is_none() {
            if let Poll::Ready(v) = b.as_mut().poll(cx) {
                rb = Some(v);
            }
        }
        if ra.is_some() && rb.is_some() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    (ra.unwrap(), rb.unwrap())
}

/// Runs the agent for one remote session, and saves the conversation after every turn (see
/// `history`), whatever way the turn ended.
async fn agent_loop(
    mut agent: Agent,
    info: HostInfo,
    session: RemoteSession,
    mut commands: mpsc::UnboundedReceiver<AgentCommand>,
    updates: mpsc::UnboundedSender<Update>,
) {
    // The saved conversation; `None` until the first prompt of a new one.
    let mut record: Option<SessionMeta> = None;
    while let Some(command) = commands.recv().await {
        match command {
            AgentCommand::Reset => {
                agent.clear_history();
                record = None;
                continue;
            }
            AgentCommand::Restore { meta, messages } => {
                agent.restore(messages);
                agent.set_cli_session(meta.cli_session.clone());
                record = Some(meta);
                continue;
            }
            AgentCommand::Cancel => continue,
            AgentCommand::Prompt {
                text,
                images,
                model,
                effort,
            } => {
                let meta = record.get_or_insert_with(|| SessionMeta::new(&info, &text, images.len(), &model));
                meta.model.clone_from(&model);
                agent.set_model(model, effort);
                let (tx, mut rx) = mpsc::unbounded_channel();
                let forward = {
                    let updates = updates.clone();
                    tokio::spawn(async move {
                        let mut usage = Usage::default();
                        while let Some(ev) = rx.recv().await {
                            if let AgentEvent::Usage(u) = &ev {
                                usage.add(u);
                            }
                            let _ = updates.send(Update::Agent(ev));
                        }
                        usage
                    })
                };
                let mut reset_after = false;
                let error = tokio::select! {
                    result = agent.run_turn(&text, &images, &session, &tx) => result.err().map(|e| format!("{e:#}")),
                    _ = async {
                        loop {
                            match commands.recv().await {
                                Some(AgentCommand::Cancel) | None => break,
                                Some(AgentCommand::Reset) => {
                                    reset_after = true;
                                    break;
                                }
                                Some(_) => {}
                            }
                        }
                    } => Some("Interrompido.".to_string()),
                };
                drop(tx);
                let usage = forward.await.unwrap_or_default();
                if let Some(meta) = record.as_mut() {
                    meta.turns += 1;
                    meta.usage.add(&usage);
                    meta.updated_at = history::now();
                    if let Some(id) = agent.cli_session() {
                        meta.cli_session = Some(id.to_string());
                    }
                    let saved = save_conversation(meta.clone(), agent.messages().to_vec()).await;
                    let _ = updates.send(Update::Saved(Box::new(saved)));
                }
                if reset_after {
                    agent.clear_history();
                    record = None;
                }
                if updates.send(Update::TurnDone(error)).is_err() {
                    break;
                }
            }
        }
    }
}

/// Off the async threads: a conversation with images is megabytes of JSON.
async fn save_conversation(meta: SessionMeta, messages: Vec<serde_json::Value>) -> Result<SessionMeta, String> {
    if messages.is_empty() {
        return Err("a conversa ainda não tem mensagens".into());
    }
    match tokio::task::spawn_blocking(move || history::save(&meta, &messages).map(|()| meta)).await {
        Ok(Ok(meta)) => Ok(meta),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(e) => Err(e.to_string()),
    }
}

// -------------------------------------------------------------------------------------------
// Shared chrome

pub fn bar() -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(theme::BAR_HEIGHT)
        .bg(color(theme::BAR))
        .border_b_1()
        .border_color(color(theme::BORDER))
        .text_size(theme::UI_TEXT)
}

pub fn header_button(id: &'static str, glyph: Icon, label: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .px(px(7.))
        .h(px(24.))
        .rounded(px(5.))
        .whitespace_nowrap()
        .text_color(color(theme::MUTED))
        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT_BRIGHT)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .cursor_pointer()
        .child(icon(glyph, color(theme::MUTED)))
        .child(label.into())
}

pub fn button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>, primary: bool) -> gpui::Stateful<gpui::Div> {
    action_button(
        id,
        None,
        label,
        if primary {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Secondary
        },
    )
    .px(px(14.))
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title_bar = self.render_title_bar(window, cx);
        let body = if self.remote().is_some() {
            self.render_session(window, cx).into_any_element()
        } else {
            self.render_home(window, cx).into_any_element()
        };
        let status_bar = self.render_status_bar(cx);
        let resizing = self.resize.is_some();

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .key_context("Workspace")
            .on_action(cx.listener(|this, _: &ToggleEditor, _, cx| this.toggle_editor(cx)))
            .on_action(cx.listener(|this, _: &ToggleFiles, _, cx| this.toggle_files(cx)))
            .on_action(cx.listener(|this, _: &OpenTerminal, window, cx| this.open_terminal(window, cx)))
            .on_action(cx.listener(|this, _: &EditorFind, window, cx| this.open_find(window, cx)))
            .on_action(cx.listener(|this, _: &EditorCloseFind, window, cx| {
                if this.lightbox.is_some() {
                    this.close_lightbox(cx);
                } else if this.incoming.is_some() {
                    this.decide_incoming(false, cx);
                } else if this.find.open {
                    this.close_find(window, cx);
                } else if this.menu.is_some() {
                    this.close_menu(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &EditorCloseTab, _, cx| this.close_active_tab(cx)))
            .when(resizing, |d| {
                d.cursor(CursorStyle::ResizeLeftRight)
                    .on_mouse_move(cx.listener(Self::on_resize_move))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.resize = None;
                            cx.notify();
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.resize = None;
                            cx.notify();
                        }),
                    )
            })
            .bg(color(theme::BG))
            .text_color(color(theme::TEXT))
            .font_family(theme::ui_font())
            .text_size(theme::UI_TEXT)
            .child(self.selection.clone())
            .child(title_bar)
            .child(body)
            .child(status_bar)
            .when_some(self.lightbox.as_ref(), |d, (img, cap)| {
                d.child(self.render_lightbox(img.clone(), cap.clone(), window, cx))
            })
            .when_some(self.incoming.as_ref(), |d, req| d.child(self.render_approval(req, cx)))
            .when_some(self.toast.as_ref(), |d, (id, msg, accent)| {
                d.child(
                    div()
                        .absolute()
                        .bottom(px(40.))
                        .right(px(16.))
                        .child(toast(*id, msg.clone(), *accent)),
                )
            })
    }
}

impl Workspace {
    fn render_resize_handle(&self, id: &'static str, target: ResizeTarget, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.resize.as_ref().is_some_and(|r| r.target == target);
        div()
            .id(id)
            .w(px(5.))
            .h_full()
            .flex()
            .flex_none()
            .justify_center()
            .cursor(CursorStyle::ResizeLeftRight)
            .group("split")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                    let start_value = match target {
                        ResizeTarget::ThreadEditor => this.thread_ratio,
                        ResizeTarget::EditorTree => this.tree_width,
                    };
                    this.resize = Some(ResizeDrag {
                        target,
                        start_x: ev.position.x,
                        start_value,
                    });
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(if active { 2. } else { 1. }))
                    .h_full()
                    .bg(color(if active { theme::ACCENT } else { theme::BORDER }))
                    .group_hover("split", |s| s.w(px(2.)).bg(color(theme::ACCENT))),
            )
    }

    /// A session: resizable thread, editor, and file tree panes.
    fn render_session(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (show_editor, show_files) = (self.panels.editor, self.panels.files);
        let viewport_w = f32::from(window.viewport_size().width).max(600.);
        let tree_w = if show_files { self.tree_width } else { 0. };
        let main_w = (viewport_w - tree_w).max(320.);
        let thread_w = if show_editor {
            Some(px((main_w * self.thread_ratio).clamp(280., (main_w - 260.).max(280.))))
        } else {
            None
        };

        let thread_pane = div()
            .flex()
            .h_full()
            .min_w_0()
            .map(|d| match thread_w {
                Some(w) => d.flex_none().w(w),
                None => d.flex_1(),
            })
            .child(self.render_thread_pane(window, cx));

        let tree_width = px(self.tree_width);
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(thread_pane)
            .when(show_editor, |d| {
                let editor = div().flex().flex_1().min_w_0().h_full().child(self.render_editor_pane(window, cx));
                d.child(self.render_resize_handle("split-thread-editor", ResizeTarget::ThreadEditor, cx))
                    .child(enter(editor, ("editor-pane", self.panels.editor_shown), 0.))
            })
            .when(show_files, |d| {
                let tree = div()
                    .flex()
                    .flex_none()
                    .h_full()
                    .overflow_hidden()
                    .child(self.render_tree_pane(tree_width, window, cx));
                let tree = tree.with_animation(
                    ("files-pane", self.panels.files_shown),
                    Animation::new(ENTER).with_easing(gpui::ease_out_quint()),
                    move |d, t| d.w(tree_width * t),
                );
                d.child(self.render_resize_handle("split-editor-tree", ResizeTarget::EditorTree, cx))
                    .child(tree)
            })
    }

    fn render_lightbox(&self, image: Arc<gpui::Image>, caption: SharedString, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let img_h = (window.viewport_size().height - px(140.)).clamp(px(200.), px(720.));
        div()
            .id("screenshot-lightbox")
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p(px(24.))
            .bg(gpui::hsla(0., 0., 0., 0.78))
            .occlude()
            .on_click(cx.listener(|this, _, _, cx| this.close_lightbox(cx)))
            .child(enter(
                div()
                    .id("lightbox-card")
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(px(1200.))
                    .max_h_full()
                    .rounded(px(10.))
                    .bg(color(theme::ELEVATED))
                    .border_1()
                    .border_color(color(theme::BORDER_STRONG))
                    .shadow_lg()
                    .overflow_hidden()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .h(px(38.))
                            .px(px(14.))
                            .bg(color(theme::BAR))
                            .border_b_1()
                            .border_color(color(theme::BORDER))
                            .child(
                                div()
                                    .flex()
                                    .flex_1()
                                    .items_center()
                                    .gap(px(8.))
                                    .min_w_0()
                                    .child(icon(Icon::Camera, color(theme::ACCENT)).size(px(14.)))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .ellipsis()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(color(theme::TEXT_BRIGHT))
                                            .child(caption),
                                    ),
                            )
                            .child(
                                icon_button("close-lightbox", Icon::Close, false)
                                    .tooltip(tooltip("Fechar visualização (Esc)"))
                                    .on_click(cx.listener(|this, _, _, cx| this.close_lightbox(cx))),
                            ),
                    )
                    .child(
                        div()
                            .p(px(12.))
                            .bg(color(0x16181d))
                            .child(gpui::img(image).w_full().h(img_h).object_fit(gpui::ObjectFit::Contain)),
                    ),
                "lightbox-enter",
                8.,
            ))
    }

    /// The approval dialog's opt-in for screen control, with what it allows.
    fn render_screen_option(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self.approve_screen;
        let missing_permission = on && !rcd_core::permissions::accessibility_allowed();
        div()
            .id("approve-screen")
            .flex()
            .items_start()
            .gap(px(10.))
            .px(px(12.))
            .py(px(11.))
            .rounded(px(8.))
            .bg(color(if on { theme::WARNING_BG } else { theme::BG }))
            .border_1()
            .border_color(color(if on { theme::YELLOW } else { theme::BORDER }))
            .cursor_pointer()
            .hover(|s| {
                s.border_color(color(if on { theme::YELLOW } else { theme::BORDER_STRONG }))
                    .bg(color(if on { theme::WARNING_BG } else { theme::HOVER }))
            })
            .active(|s| s.opacity(0.92))
            .on_click(cx.listener(|this, _, _, cx| {
                this.approve_screen = !this.approve_screen;
                cx.notify();
            }))
            .child(
                div()
                    .flex_none()
                    .mt(px(2.))
                    .size(px(16.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .border_1()
                    .border_color(color(if on { theme::YELLOW } else { theme::BORDER_STRONG }))
                    .when(on, |d| {
                        d.bg(color(theme::YELLOW)).child(icon(Icon::Check, color(0x1b1d22)).size(px(11.)))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(icon(Icon::Monitor, color(if on { theme::YELLOW } else { theme::MUTED })).size(px(13.)))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(color(theme::TEXT_BRIGHT))
                                    .child("Também permitir controlar a tela"),
                            ),
                    )
                    .child(div().text_size(px(12.)).line_height(px(17.)).text_color(color(theme::MUTED)).child(
                        "O Claude poderá ler as janelas, tirar capturas de tela e usar o mouse e o teclado. \
                         Você pode retirar isso a qualquer momento sem encerrar a sessão.",
                    ))
                    .when(missing_permission, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .mt(px(4.))
                                .px(px(10.))
                                .py(px(7.))
                                .rounded(px(6.))
                                .bg(color(theme::BG))
                                .border_1()
                                .border_color(color(theme::YELLOW))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.5))
                                        .line_height(px(16.))
                                        .text_color(color(theme::YELLOW))
                                        .child("Permissão de Acessibilidade ainda não concedida neste computador."),
                                )
                                .child(
                                    action_button("approval-grant-screen", None, "Permitir agora", ButtonVariant::Warning)
                                        .h(px(24.))
                                        .px(px(8.))
                                        .text_size(px(11.5))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.check_permissions(Some(rcd_core::permissions::Action::AllowScreenControl), cx);
                                        })),
                                ),
                        )
                    }),
            )
    }

    fn render_approval(&self, req: &ConnectionRequest, cx: &mut Context<Self>) -> impl IntoElement {
        let root = directories_home().display().to_string();
        // The body scrolls when the window is short; the decision buttons stay in a fixed
        // footer so they are always in view. A fixed width (not `w_full`) keeps every text
        // measured at its real width, so the card is as tall as its wrapped text.
        let body = div()
            .id("approval-body")
            .flex()
            .flex_col()
            .gap(px(14.))
            .min_h_0()
            .overflow_y_scroll()
            .px(px(22.))
            .pt(px(22.))
            .pb(px(16.))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .child(icon(Icon::Shield, color(theme::YELLOW)).size(px(18.)))
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child("Pedido de acesso remoto"),
                    ),
            )
            .child(div().flex_none().text_size(px(14.)).line_height(px(21.)).text_color(color(theme::TEXT)).child(format!(
                "{} ({}, {}) quer acessar este computador.",
                req.client_name,
                req.client_os,
                req.path.label()
            )))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .px(px(14.))
                    .py(px(12.))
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
                            .child("Código de verificação. Só aceite se for o mesmo exibido na tela da outra pessoa."),
                    )
                    .child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .font_family(theme::code_family())
                            .text_size(px(22.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child(req.code.clone()),
                    ),
            )
            .child(div().flex_none().text_size(px(13.)).line_height(px(19.)).text_color(color(theme::MUTED)).child(format!(
                "Se aceitar, o Claude, rodando na máquina de {}, poderá ler e editar arquivos e executar comandos como seu usuário, a partir de {root}. \
                 Tudo aparece no registro de atividade, e você pode encerrar a sessão a qualquer momento.",
                req.client_name
            )))
            .child(div().flex_none().child(self.render_screen_option(cx)));
        let footer = div()
            .flex()
            .flex_none()
            .justify_end()
            .gap(px(8.))
            .px(px(22.))
            .py(px(14.))
            .border_t_1()
            .border_color(color(theme::BORDER))
            .child(button("reject", "Recusar (Esc)", false).on_click(cx.listener(|this, _, _, cx| this.decide_incoming(false, cx))))
            .child(button("accept", "Aceitar acesso", true).on_click(cx.listener(|this, _, _, cx| this.decide_incoming(true, cx))));
        div()
            .id("approval-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(20.))
            .bg(gpui::hsla(0., 0., 0., 0.6))
            .occlude()
            .child(enter(
                div()
                    .id("approval-card")
                    .w(px(476.))
                    .max_w_full()
                    .max_h_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(px(12.))
                    .bg(color(theme::ELEVATED))
                    .border_1()
                    .border_color(color(theme::BORDER_STRONG))
                    .shadow_lg()
                    .child(body)
                    .child(footer),
                ("approval", req.peer.port() as usize),
                10.,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_menu_default_is_the_agents() {
        assert_eq!(EFFORTS[DEFAULT_EFFORT], agent::DEFAULT_EFFORT);
    }

    #[test]
    fn a_model_asked_for_is_always_listed() {
        let listed = with_model(models::fallback(), agent::DEFAULT_MODEL);
        assert_eq!(listed, models::fallback());
        let listed = with_model(listed, "claude-novo");
        assert_eq!(listed[0], ModelInfo::unlisted("claude-novo"));
    }
}
