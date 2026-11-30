//! The window: thread pane (Claude, or the home screen), editor pane (remote files and the
//! terminal), and the remote file tree, laid out like Delta. This module owns the state and
//! the bridge between the Tokio side (host, session, agent) and GPUI; `thread`, `editor` and
//! `tree` render the panes.

use gpui::{
    div, prelude::*, px, Animation, AnimationExt as _, AsyncWindowContext, Context, Entity, Focusable, FontWeight, SharedString,
    Subscription, Task, WeakEntity, Window,
};
use rcd_core::agent::{Agent, AgentConfig, AgentEvent};
use rcd_core::controller::{self, ConnectStatus, RemoteSession, SessionEvent};
use rcd_core::host::{self, Activity, ConnectionRequest, HostConfig, HostEvent, HostHandle};
use rcd_core::identity::{self, Identity};
use rcd_core::net::{NetConfig, NetStatus, Node, PathKind};
use rcd_core::protocol::{HostInfo, Op, DEFAULT_PORT, DISCOVERY_PORT};
use rcd_core::tools::Outcome;
use tokio::sync::mpsc;

use crate::editor::Tab;
use crate::icons::{icon, Icon};
use crate::menus::{ToggleEditor, ToggleFiles};
use crate::terminal_view::TerminalView;
use crate::text_field::{TextField, TextFieldEvent};
use crate::theme::{self, color};
use crate::thread::{Thread, ThreadItem};
use crate::tree::Tree;
use crate::ui::{enter, ENTER};

pub enum UpdateState {
    None,
    Available(rcd_core::update::Release),
    Installing(String),
    /// Installed; takes effect after a restart.
    Ready(String),
    Failed(String),
}

const UPDATE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

pub const MODELS: [&str; 3] = ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-4-5-20251001"];
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// `high`, what the proxy uses when no effort is sent.
pub const DEFAULT_EFFORT: usize = 2;
const HOST_LOG_LIMIT: usize = 500;

pub enum ConnectState {
    Idle {
        error: Option<String>,
    },
    Connecting {
        status: String,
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
}

enum AgentCommand {
    Prompt {
        text: String,
        model: String,
        effort: Option<String>,
    },
    Cancel,
}

/// Everything the Tokio side reports to the window.
enum Update {
    Host(HostEvent),
    Net(NetStatus),
    Agent(AgentEvent),
    TurnDone(Option<String>),
    Session(SessionEvent),
}

pub struct Workspace {
    pub rt: tokio::runtime::Handle,
    pub my_id: String,
    identity: Identity,
    /// This computer on the network (one UDP socket for everything). `None` if it could not
    /// start; `host_error` says why.
    node: Option<Node>,
    /// What the node knows about this network, for the status bar.
    pub net: NetStatus,
    /// What the system still has to allow (shown on the home screen).
    pub permission_issues: Vec<rcd_core::permissions::Issue>,
    /// Serving others; dropping it stops the host.
    host: Option<HostHandle>,
    pub incoming: Option<ConnectionRequest>,
    /// Who is controlling this machine right now.
    pub hosting: Option<String>,
    pub host_log: Vec<Activity>,
    pub host_error: Option<String>,

    pub id_field: Entity<TextField>,
    pub composer: Entity<TextField>,
    pub connect: ConnectState,
    pub model_ix: usize,
    pub effort_ix: usize,
    /// Where the Claude Code proxy listens, read once.
    pub proxy_url: String,
    pub id_copied: bool,
    pub _id_copied_reset: Option<Task<()>>,
    /// A left press on the title bar that a mouse move turns into a window drag (macOS).
    pub title_bar_pressed: bool,
    pub update: UpdateState,
    pub panels: crate::menus::Panels,
    pub menu: Option<crate::menus::OpenMenu>,
    pub menus: crate::menus::MenuState,
    _update_checks: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(rt: tokio::runtime::Handle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let id_field = cx.new(|cx| TextField::new("ID de 9 dígitos", false, cx).mono());
        let composer = cx.new(|cx| TextField::new("Peça algo ao Claude na máquina remota…", true, cx));
        let subscriptions = vec![
            cx.subscribe_in(&id_field, window, |this, _, ev, window, cx| {
                if matches!(ev, TextFieldEvent::Submit) {
                    this.start_connect(window, cx)
                }
            }),
            cx.subscribe_in(&composer, window, |this, _, ev, window, cx| {
                if matches!(ev, TextFieldEvent::Submit) {
                    this.send_prompt(window, cx)
                }
            }),
        ];

        // Without a writable config directory the ID still works, but changes on every start.
        let identity = identity::load_or_create().unwrap_or_else(|_| Identity::generate());
        let my_id = identity.id.clone();
        let config = AgentConfig::from_env();
        let model_ix = MODELS.iter().position(|m| *m == config.model).unwrap_or(0);
        let effort_ix = config
            .effort
            .as_deref()
            .and_then(|e| EFFORTS.iter().position(|x| *x == e))
            .unwrap_or(DEFAULT_EFFORT);
        let menus = crate::menus::MenuState::new(window, cx);

        let mut this = Self {
            rt,
            my_id,
            identity,
            node: None,
            net: NetStatus::default(),
            permission_issues: Vec::new(),
            host: None,
            incoming: None,
            hosting: None,
            host_log: Vec::new(),
            host_error: None,
            id_field,
            composer,
            connect: ConnectState::Idle { error: None },
            model_ix,
            effort_ix,
            proxy_url: config.base_url.clone(),
            id_copied: false,
            _id_copied_reset: None,
            title_bar_pressed: false,
            update: UpdateState::None,
            panels: Default::default(),
            menu: None,
            menus,
            _update_checks: None,
            _subscriptions: subscriptions,
        };
        this.start_host(window, cx);
        this.check_permissions(None, cx);
        this.start_update_checks(cx);
        this.id_field.update(cx, |f, _| f.focus(window));
        this
    }

    // ---------------------------------------------------------------------------------------
    // Tokio -> window

    /// Delivers every update from `rx` to this view, on the UI thread.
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
        // Terminal output only concerns the terminal view, which redraws itself.
        let terminal_only = matches!(update, Update::Session(SessionEvent::PtyOutput(_) | SessionEvent::PtyExit(_)));
        match update {
            Update::Host(ev) => self.on_host_event(ev, window),
            Update::Net(status) => self.net = status,
            Update::Agent(ev) => self.on_agent_event(ev, cx),
            Update::TurnDone(error) => {
                if let ConnectState::Connected(remote) = &mut self.connect {
                    remote.running = false;
                    if let Some(e) = error {
                        remote.thread.push(ThreadItem::Notice { text: e, error: true });
                    }
                }
                self.composer.update(cx, |f, _| f.focus(window));
            }
            Update::Session(ev) => self.on_session_event(ev, cx),
        }
        if !terminal_only {
            cx.notify();
        }
    }

    // ---------------------------------------------------------------------------------------
    // Self-update from GitHub Releases

    /// Release builds look for a newer release shortly after start and then every few hours.
    /// Development builds (`cargo run`) never replace themselves; `RCD_NO_UPDATE=1` turns it off.
    /// Asks the system for what the app needs (prompts appear now, not mid-session), after
    /// running `action` if given, and lists what is still missing. Off the UI thread: the
    /// system prompts block until answered.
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
                    _ => continue, // offline or rate-limited: try again later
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
    // Host side: this machine, which others access by its ID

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
                // A newer request replaces an unanswered one, which is refused.
                if let Some(old) = self.incoming.replace(req) {
                    old.reject();
                }
                window.activate_window();
            }
            HostEvent::RequestWithdrawn { reason } => {
                self.incoming = None;
                self.log_host(reason);
            }
            HostEvent::SessionStarted { client_name, peer, path } => {
                self.hosting = Some(format!("{client_name} ({})", path.label()));
                self.log_host(format!("{client_name} conectou de {} ({})", peer.ip().to_canonical(), path.label()));
            }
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

    pub fn decide_incoming(&mut self, accept: bool, cx: &mut Context<Self>) {
        if let Some(req) = self.incoming.take() {
            if accept {
                req.accept()
            } else {
                self.log_host(format!("pedido de {} recusado", req.client_name));
                req.reject()
            }
        }
        cx.notify();
    }

    pub fn end_hosting(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            host.end_session();
        }
        cx.notify();
    }

    // ---------------------------------------------------------------------------------------
    // Controller side: accessing another machine

    pub fn start_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.connect, ConnectState::Connecting { .. } | ConnectState::Connected(_)) {
            return;
        }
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
        let (status_tx, mut status_rx) = mpsc::unbounded_channel::<String>();
        let target = id.clone();
        let connecting = self.rt.spawn(async move {
            controller::connect(&node, &target, |s| {
                let _ = status_tx.send(match s {
                    ConnectStatus::Searching => {
                        format!("Procurando {} na rede local e na internet…", identity::format_id(&target))
                    }
                    ConnectStatus::Found { lan: true } => "Encontrado na rede local. Conectando…".into(),
                    ConnectStatus::Found { lan: false } => "Encontrado pela internet. Abrindo caminho direto…".into(),
                    ConnectStatus::Connecting(addr) => {
                        format!("Caminho aberto ({}). Conectando com segurança…", PathKind::of(addr, false).label())
                    }
                    ConnectStatus::WaitingForApproval { code } => {
                        format!("Aguardando a outra pessoa aceitar. Código de verificação: {code}. Ele deve ser o mesmo na tela dela.")
                    }
                });
            })
            .await
        });
        let attempt = connecting.abort_handle();
        let task = cx.spawn_in(window, async move |this: WeakEntity<Self>, cx: &mut AsyncWindowContext| {
            let status_pump = {
                let this = this.clone();
                let mut cx = cx.clone();
                async move {
                    while let Some(status) = status_rx.recv().await {
                        let _ = this.update(&mut cx, |this, cx| {
                            if let ConnectState::Connecting { status: s, .. } = &mut this.connect {
                                *s = status;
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
            attempt,
            _task: task,
        };
        cx.notify();
    }

    pub fn cancel_connect(&mut self, cx: &mut Context<Self>) {
        if let ConnectState::Connecting { attempt, .. } = &self.connect {
            attempt.abort();
        }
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
        let (agent_tx, agent_rx) = mpsc::unbounded_channel();
        let mut config = AgentConfig::from_env();
        config.model = MODELS[self.model_ix].into();
        config.effort = Some(EFFORTS[self.effort_ix].into());
        self.rt.spawn(agent_loop(Agent::new(config, &info), session.clone(), agent_rx, tx));
        self.pump(rx, window, cx);

        let mut remote = Box::new(Remote {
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
        });
        remote.thread.push(ThreadItem::Notice {
            text: format!(
                "Conectado a {} ({}). O Claude roda nesta máquina e trabalha em {} na máquina remota.",
                remote.info.name, remote.info.os, remote.info.root
            ),
            error: false,
        });
        let root = remote.info.root.clone();
        self.connect = ConnectState::Connected(remote);
        self.load_dir(root, cx);
        self.composer.update(cx, |f, _| f.focus(window));
    }

    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        if let ConnectState::Connected(remote) = &self.connect {
            let _ = remote.agent.send(AgentCommand::Cancel);
        }
        // Dropping the session (and the agent task's clone, when its loop ends) closes it.
        self.connect = ConnectState::Idle { error: None };
        cx.notify();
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

    /// Runs `op` on the host and hands the outcome to `done` on the UI thread.
    pub fn call_remote(&self, op: Op, cx: &mut Context<Self>, done: impl FnOnce(&mut Self, Outcome, &mut Context<Self>) + 'static) {
        let Some(remote) = self.remote() else { return };
        let session = remote.session.clone();
        let call = self.rt.spawn(async move { session.call(op).await });
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let outcome = match call.await {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => Outcome {
                    ok: false,
                    output: format!("{e:#}"),
                },
                Err(e) => Outcome {
                    ok: false,
                    output: e.to_string(),
                },
            };
            let _ = this.update(cx, |this, cx| {
                done(this, outcome, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn send_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text().trim().to_string();
        let (model, effort) = (MODELS[self.model_ix].to_string(), EFFORTS[self.effort_ix].to_string());
        let Some(remote) = self.remote_mut() else { return };
        if text.is_empty() || remote.running || remote.closed.is_some() {
            return;
        }
        remote.thread.push(ThreadItem::User(text.clone()));
        remote.thread.scroll_to_end();
        remote.running = true;
        let _ = remote.agent.send(AgentCommand::Prompt {
            text,
            model,
            effort: Some(effort),
        });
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
            AgentEvent::Thinking => {}
            AgentEvent::ToolStarted { id, name, input } => {
                // The proxy's own copies of compressed results live on this machine, not the host.
                if name == "read" {
                    open = input["path"]
                        .as_str()
                        .filter(|p| !p.contains(".claude-code-proxy"))
                        .map(String::from);
                }
                remote.thread.push(ThreadItem::Tool {
                    id,
                    name,
                    input,
                    state: crate::thread::ToolState::Running,
                    output: String::new(),
                });
            }
            AgentEvent::ToolFinished { id, ok, output } => {
                let found = remote.thread.rposition(|t| matches!(t, ThreadItem::Tool { id: i, .. } if *i == id));
                if let Some(ix) = found {
                    remote.thread.update(ix, |item| {
                        if let ThreadItem::Tool {
                            name,
                            input,
                            state,
                            output: out,
                            ..
                        } = item
                        {
                            *state = if ok {
                                crate::thread::ToolState::Done
                            } else {
                                crate::thread::ToolState::Failed
                            };
                            *out = output;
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
}

/// The host's working directory: the user's home.
fn directories_home() -> std::path::PathBuf {
    std::env::var_os("RCD_ROOT")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(std::path::PathBuf::from))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// Polls both futures to completion (GPUI's executor has no `join!`).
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

/// Owns the agent on the Tokio side: one turn at a time, cancellable.
async fn agent_loop(
    mut agent: Agent,
    session: RemoteSession,
    mut commands: mpsc::UnboundedReceiver<AgentCommand>,
    updates: mpsc::UnboundedSender<Update>,
) {
    while let Some(command) = commands.recv().await {
        let AgentCommand::Prompt { text, model, effort } = command else {
            continue;
        };
        agent.set_model(model, effort);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let forward = {
            let updates = updates.clone();
            tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    let _ = updates.send(Update::Agent(ev));
                }
            })
        };
        let error = tokio::select! {
            result = agent.run_turn(&text, &session, &tx) => result.err().map(|e| format!("{e:#}")),
            _ = async {
                loop {
                    match commands.recv().await {
                        Some(AgentCommand::Cancel) | None => break,
                        Some(_) => {}
                    }
                }
            } => Some("Interrompido.".to_string()),
        };
        drop(tx);
        let _ = forward.await; // every event of the turn before TurnDone
        if updates.send(Update::TurnDone(error)).is_err() {
            break;
        }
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

/// A muted icon + label control, like Delta's "Merge" and "Share".
pub fn header_button(id: &'static str, glyph: Icon, label: impl Into<SharedString>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(5.))
        .px(px(6.))
        .h(px(22.))
        .rounded(px(4.))
        .text_color(color(theme::MUTED))
        .hover(|s| s.bg(color(theme::HOVER)).text_color(color(theme::TEXT)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .cursor_pointer()
        .child(icon(glyph, color(theme::MUTED)))
        .child(label.into())
}

pub fn button(id: impl Into<gpui::ElementId>, label: impl Into<SharedString>, primary: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .px(px(14.))
        .h(px(30.))
        .rounded(px(6.))
        .text_size(theme::UI_TEXT)
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .when(primary, |d| {
            d.bg(color(theme::ACCENT))
                .text_color(color(0x1b1d22))
                .hover(|s| s.opacity(0.9))
                .active(|s| s.opacity(0.75))
        })
        .when(!primary, |d| {
            d.bg(color(theme::BAR))
                .border_1()
                .border_color(color(theme::BORDER))
                .text_color(color(theme::TEXT))
                .hover(|s| s.bg(color(theme::HOVER)))
                .active(|s| s.bg(color(theme::SELECTED)))
        })
        .child(label.into())
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title_bar = self.render_title_bar(window, cx);
        let body = if self.remote().is_some() {
            self.render_session(window, cx).into_any_element()
        } else {
            // Nothing remote to show yet: no empty editor or file tree, just the home screen.
            self.render_home(window, cx).into_any_element()
        };
        let status_bar = self.render_status_bar(cx);
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .key_context("Workspace")
            .on_action(cx.listener(|this, _: &ToggleEditor, _, cx| this.toggle_editor(cx)))
            .on_action(cx.listener(|this, _: &ToggleFiles, _, cx| this.toggle_files(cx)))
            .bg(color(theme::BG))
            .text_color(color(theme::TEXT))
            .font_family(theme::ui_font())
            .text_size(theme::UI_TEXT)
            .child(title_bar)
            .child(body)
            .child(status_bar)
            .when_some(self.incoming.as_ref(), |d, req| d.child(self.render_approval(req, cx)))
    }
}

impl Workspace {
    /// A session: the conversation, then the remote files (editor and tree) when shown.
    fn render_session(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let divider = || div().w(px(1.)).h_full().flex_none().bg(color(theme::BORDER));
        let (show_editor, show_files) = (self.panels.editor, self.panels.files);
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(self.render_thread_pane(window, cx))
            .when(show_editor, |d| {
                let editor = div().flex().flex_1().min_w_0().h_full().child(self.render_editor_pane(window, cx));
                d.child(divider())
                    .child(enter(editor, ("editor-pane", self.panels.editor_shown), 0.))
            })
            .when(show_files, |d| {
                // Slides in from the right edge: the pane keeps its width while its frame grows.
                let tree = div().flex().flex_none().h_full().overflow_hidden().child(self.render_tree_pane(cx));
                let tree = tree.with_animation(
                    ("files-pane", self.panels.files_shown),
                    Animation::new(ENTER).with_easing(gpui::ease_out_quint()),
                    |d, t| d.w(theme::TREE_WIDTH * t),
                );
                d.child(divider()).child(tree)
            })
    }

    fn render_approval(&self, req: &ConnectionRequest, cx: &mut Context<Self>) -> impl IntoElement {
        let root = directories_home().display().to_string();
        div()
            .id("approval-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::hsla(0., 0., 0., 0.55))
            .occlude()
            .child(enter(
                div()
                    .w(px(460.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .p(px(22.))
                    .rounded(px(10.))
                    .bg(color(theme::ELEVATED))
                    .border_1()
                    .border_color(color(theme::BORDER))
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(icon(Icon::Shield, color(theme::YELLOW)).size(px(18.)))
                            .child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).text_color(color(theme::TEXT_BRIGHT)).child("Pedido de acesso remoto")),
                    )
                    .child(div().text_size(px(14.)).text_color(color(theme::TEXT)).child(format!(
                        "{} ({}, {}) quer acessar este computador.",
                        req.client_name,
                        req.client_os,
                        req.path.label()
                    )))
                    .child(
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
                            .border_color(color(theme::BORDER))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(17.))
                                    .text_color(color(theme::MUTED))
                                    .child("Código de verificação. Só aceite se for o mesmo que aparece na tela da outra pessoa."),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(theme::code_family())
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(color(theme::TEXT_BRIGHT))
                                    .child(req.code.clone()),
                            ),
                    )
                    .child(div().text_size(px(13.)).line_height(px(19.)).text_color(color(theme::MUTED)).child(format!(
                        "Se aceitar, o Claude, rodando na máquina de {}, poderá ler e editar arquivos e executar comandos como seu usuário, a partir de {root}. \
                         Tudo aparece no registro de atividade, e você pode encerrar a sessão a qualquer momento.",
                        req.client_name
                    )))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .pt(px(4.))
                            .child(button("reject", "Recusar", false).on_click(cx.listener(|this, _, _, cx| this.decide_incoming(false, cx))))
                            .child(button("accept", "Aceitar", true).on_click(cx.listener(|this, _, _, cx| this.decide_incoming(true, cx)))),
                    ),
                ("approval", req.peer.port() as usize),
                10.,
            ))
    }
}
