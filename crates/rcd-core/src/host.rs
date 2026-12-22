//! The host side: the machine being accessed. It listens for controllers, asks its user to
//! accept or reject each connection, and only then runs tool calls and the terminal.
//!
//! Nothing runs before the person on the host clicks "Aceitar": until then the only
//! messages answered are `Hello` (with `Pending`) and the rejection.
//!
//! Connections arrive through `net::Node` (QUIC, already authenticated with the controller's
//! key); this module only decides what happens on them.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::net::{self, Node, PathKind};
use crate::protocol::{read_frame, write_frame, HostInfo, Message, PROTOCOL_VERSION};
use crate::pty::Pty;
use crate::screen::Screen;
use crate::tools::Outcome;
use crate::{identity, tools, transfer};

/// How long a connection request waits for the host's user before it is rejected.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub name: String,
    /// Where relative paths and commands start.
    pub root: PathBuf,
}

#[derive(Debug)]
pub enum HostEvent {
    /// Someone asked to connect; the UI must call `accept` or `reject`.
    Incoming(ConnectionRequest),
    /// The pending request went away (controller gave up, or the approval timed out).
    RequestWithdrawn {
        reason: String,
    },
    SessionStarted {
        client_name: String,
        peer: SocketAddr,
        path: PathKind,
        /// The user allowed Claude to see and use the screen.
        screen: bool,
    },
    /// Screen control was switched off during the session (`HostHandle::stop_screen`).
    ScreenStopped,
    Activity(Activity),
    SessionEnded {
        reason: String,
    },
    Error(String),
}

#[derive(Debug, Clone)]
pub struct Activity {
    /// Same id for the start and the end of one operation.
    pub id: u64,
    pub text: String,
    pub state: ActivityState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityState {
    Running,
    Done,
    Failed,
    Info,
}

#[derive(Debug)]
pub struct ConnectionRequest {
    pub client_name: String,
    pub client_os: String,
    pub peer: SocketAddr,
    pub path: PathKind,
    /// Must match the code on the controller's screen; a different one means someone is in
    /// the middle.
    pub code: String,
    decision: oneshot::Sender<Decision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Reject,
    Accept { screen: bool },
}

impl ConnectionRequest {
    /// `screen`: also let Claude see the screen and use the mouse and keyboard.
    pub fn accept(self, screen: bool) {
        let _ = self.decision.send(Decision::Accept { screen });
    }
    pub fn reject(self) {
        let _ = self.decision.send(Decision::Reject);
    }
}

enum HostCommand {
    EndSession,
    StopScreen,
}

/// Controls a running host. Dropping it stops listening and ends any session.
pub struct HostHandle {
    commands: mpsc::UnboundedSender<HostCommand>,
    task: JoinHandle<()>,
}

impl HostHandle {
    pub fn end_session(&self) {
        let _ = self.commands.send(HostCommand::EndSession);
    }

    /// Takes back the screen for the rest of the session; a running batch of actions stops
    /// before its next step.
    pub fn stop_screen(&self) {
        let _ = self.commands.send(HostCommand::StopScreen);
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts serving `node`'s incoming connections on the current Tokio runtime.
pub fn start(config: HostConfig, node: Node) -> (HostHandle, mpsc::UnboundedReceiver<HostEvent>) {
    let (events, events_rx) = mpsc::unbounded_channel();
    let (commands, commands_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        if let Err(e) = run(config, node, events.clone(), commands_rx).await {
            let _ = events.send(HostEvent::Error(format!("{e:#}")));
        }
    });
    (HostHandle { commands, task }, events_rx)
}

/// The aborted host task drops these, which aborts the tasks it spawned.
struct AbortOnDrop(JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An accepted QUIC connection and its one stream, after the handshake.
struct Peer {
    conn: quinn::Connection,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
    key: [u8; 32],
}

impl Peer {
    async fn accept(incoming: quinn::Incoming) -> Result<Self> {
        let conn = tokio::time::timeout(HELLO_TIMEOUT, incoming)
            .await
            .context("handshake timed out")??;
        let key = net::tls::peer_key(&conn).context("the controller presented no key")?;
        let (send, recv) = tokio::time::timeout(HELLO_TIMEOUT, conn.accept_bi()).await.context("no stream")??;
        Ok(Self { conn, send, recv, key })
    }

    /// Lets the last messages reach the controller before the connection goes away (dropping
    /// a QUIC connection discards unsent data).
    async fn finish(mut self) {
        let _ = self.send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.conn.closed()).await;
    }
}

async fn run(
    config: HostConfig,
    node: Node,
    events: mpsc::UnboundedSender<HostEvent>,
    mut commands: mpsc::UnboundedReceiver<HostCommand>,
) -> Result<()> {
    let mut incoming = node.take_incoming().ok_or_else(|| anyhow!("the host is already running"))?;
    let id = node.identity().id.clone();
    let host_key = node.identity().public_key();

    let activity_ids = Arc::new(AtomicU64::new(1));
    // The connection being approved or in session, and where its commands go.
    let mut current: Option<(AbortOnDrop, mpsc::UnboundedSender<HostCommand>)> = None;
    let busy = Arc::new(Mutex::new(false));
    // A controller tries several paths at once and says hello on one, so a connection only counts
    // (and makes the host busy) once its stream opens; the others go away quietly.
    let (ready_tx, mut ready) = mpsc::unbounded_channel::<Peer>();
    let mut handshakes = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            next = incoming.recv() => {
                let Some(next) = next else { return Ok(()) };
                let (node, ready_tx) = (node.clone(), ready_tx.clone());
                handshakes.spawn(async move {
                    let from = next.remote_address();
                    match Peer::accept(next).await {
                        Ok(peer) => drop(ready_tx.send(peer)),
                        Err(e) => node.log(format_args!("incoming connection from {from} not used: {e:#}")),
                    }
                });
                while handshakes.try_join_next().is_some() {}
            }
            Some(next) = ready.recv() => {
                let mut is_busy = busy.lock().unwrap();
                if *is_busy {
                    drop(is_busy);
                    tokio::spawn(refuse(next, "o computador remoto já está em outra sessão".into()));
                    continue;
                }
                *is_busy = true;
                drop(is_busy);
                let (end_tx, end_rx) = mpsc::unbounded_channel();
                let (config, events, ids, busy, id) =
                    (config.clone(), events.clone(), activity_ids.clone(), busy.clone(), id.clone());
                let task = tokio::spawn(async move {
                    let peer = next.conn.remote_address();
                    if let Err(e) = handle_connection(next, &id, host_key, &config, &events, end_rx, ids).await {
                        let _ = events.send(HostEvent::Error(format!("{peer}: {e:#}")));
                    }
                    *busy.lock().unwrap() = false;
                });
                current = Some((AbortOnDrop(task), end_tx));
            }
            command = commands.recv() => match command {
                Some(command) => {
                    if let Some((_, session)) = &current {
                        let _ = session.send(command);
                    }
                }
                None => return Ok(()),
            },
        }
    }
}

async fn refuse(mut peer: Peer, reason: String) {
    let _ = tokio::time::timeout(HELLO_TIMEOUT, async {
        let _ = read_frame(&mut peer.recv).await;
        let _ = write_frame(&mut peer.send, &Message::Rejected { reason }).await;
    })
    .await;
    peer.finish().await;
}

async fn handle_connection(
    peer: Peer,
    id: &str,
    host_key: [u8; 32],
    config: &HostConfig,
    events: &mpsc::UnboundedSender<HostEvent>,
    end: mpsc::UnboundedReceiver<HostCommand>,
    activity_ids: Arc<AtomicU64>,
) -> Result<()> {
    let Peer { conn, send, recv, key } = peer;
    let result = session(&conn, send, recv, key, id, host_key, config, events, end, activity_ids).await;
    // The streams are finished (dropped); give the last messages time to arrive.
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
    result
}

#[allow(clippy::too_many_arguments)]
async fn session(
    conn: &quinn::Connection,
    mut wr: quinn::SendStream,
    mut rd: quinn::RecvStream,
    controller_key: [u8; 32],
    id: &str,
    host_key: [u8; 32],
    config: &HostConfig,
    events: &mpsc::UnboundedSender<HostEvent>,
    mut end: mpsc::UnboundedReceiver<HostCommand>,
    activity_ids: Arc<AtomicU64>,
) -> Result<()> {
    let peer = conn.remote_address();
    let path = PathKind::of(peer, false);
    let hello = match tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut rd)).await {
        Ok(Ok(Some(m))) => m,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) => return Err(e),
        Err(_) => bail!("no hello within {} s", HELLO_TIMEOUT.as_secs()),
    };
    let Message::Hello {
        version,
        target_id,
        client_name,
        client_os,
    } = hello
    else {
        bail!("expected hello");
    };
    let refusal = if version != PROTOCOL_VERSION {
        Some(format!("versão de protocolo incompatível ({version}, host usa {PROTOCOL_VERSION})"))
    } else if identity::normalize_id(&target_id) != id {
        Some("o ID não corresponde a este computador".to_string())
    } else {
        None
    };
    if let Some(reason) = refusal {
        write_frame(&mut wr, &Message::Rejected { reason }).await?;
        return Ok(());
    }

    write_frame(&mut wr, &Message::Pending).await?;
    let (decision_tx, decision_rx) = oneshot::channel();
    let _ = events.send(HostEvent::Incoming(ConnectionRequest {
        client_name: client_name.clone(),
        client_os,
        peer,
        path,
        code: identity::verification_code(&host_key, &controller_key),
        decision: decision_tx,
    }));
    let decision = tokio::select! {
        d = decision_rx => d.unwrap_or(Decision::Reject),
        // The controller sends nothing while waiting; anything here means it left.
        _ = read_frame(&mut rd) => {
            let _ = events.send(HostEvent::RequestWithdrawn { reason: format!("{client_name} cancelou o pedido") });
            return Ok(());
        }
        // Only `EndSession` exists while asking: the stop-screen button belongs to a session.
        _ = end.recv() => Decision::Reject,
        _ = tokio::time::sleep(APPROVAL_TIMEOUT) => {
            let _ = events.send(HostEvent::RequestWithdrawn { reason: "o pedido expirou sem resposta".into() });
            let _ = write_frame(&mut wr, &Message::Rejected { reason: "o pedido expirou sem resposta".into() }).await;
            return Ok(());
        }
    };
    let Decision::Accept { screen } = decision else {
        write_frame(
            &mut wr,
            &Message::Rejected {
                reason: "o usuário remoto recusou a conexão".into(),
            },
        )
        .await?;
        return Ok(());
    };

    let host = HostInfo {
        id: id.to_string(),
        name: config.name.clone(),
        os: identity::os_name(),
        root: config.root.display().to_string(),
        shell: tools::shell_name(),
        screen,
    };
    write_frame(&mut wr, &Message::Accepted { host }).await?;
    let _ = events.send(HostEvent::SessionStarted {
        client_name,
        peer,
        path,
        screen,
    });
    // Cleared by `HostHandle::stop_screen`; the screen thread checks it before every step.
    let screen_allowed = Arc::new(AtomicBool::new(screen));
    let screen = screen.then(|| Screen::start(screen_allowed.clone()));

    // From here on, responses and terminal output are written by one task, in order.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if write_frame(&mut wr, &msg).await.is_err() {
                break;
            }
        }
    });

    let mut pty: Option<Pty> = None;
    // File transfers, each on a stream the controller opens (see `transfer`); aborted when the
    // session ends, so nothing keeps arriving or leaving after "Encerrar".
    let mut transfers = tokio::task::JoinSet::new();
    let mut accepting = true;
    let activity = |id: u64, text: String, state: ActivityState| {
        let _ = events.send(HostEvent::Activity(Activity { id, text, state }));
    };
    let reason = loop {
        tokio::select! {
            frame = read_frame(&mut rd) => match frame {
                Ok(Some(Message::Request { id, op, access })) => {
                    let activity_id = activity_ids.fetch_add(1, Ordering::Relaxed);
                    let summary = op.summary();
                    activity(activity_id, summary.clone(), ActivityState::Running);
                    let (root, out, events) = (config.root.clone(), out_tx.clone(), events.clone());
                    let screen = screen.clone();
                    tokio::spawn(async move {
                        let outcome = if let Err(refusal) = crate::access::check(&op, access, &root) {
                            Outcome::err(refusal)
                        } else if op.is_screen() {
                            match screen {
                                Some(s) => s.run(op).await,
                                None => Outcome::err("the remote user did not allow screen control in this session"),
                            }
                        } else {
                            tools::execute(op, &root, access).await
                        };
                        let state = if outcome.ok { ActivityState::Done } else { ActivityState::Failed };
                        let _ = events.send(HostEvent::Activity(Activity { id: activity_id, text: summary, state }));
                        let _ = out.send(Message::Response {
                            id,
                            ok: outcome.ok,
                            output: outcome.output,
                            image: outcome.image,
                        });
                    });
                }
                Ok(Some(Message::PtyOpen { cols, rows })) => {
                    // Replace any previous (possibly exited) shell so the user can restart it.
                    pty = None;
                    match Pty::spawn(cols, rows, &config.root, out_tx.clone()) {
                        Ok(p) => {
                            pty = Some(p);
                            activity(
                                activity_ids.fetch_add(1, Ordering::Relaxed),
                                "terminal interativo aberto".into(),
                                ActivityState::Info,
                            );
                        }
                        Err(e) => {
                            let _ = out_tx.send(Message::PtyOutput {
                                data: format!("\r\n[{e:#}]\r\n").into_bytes(),
                            });
                            let _ = out_tx.send(Message::PtyExit { code: None });
                        }
                    }
                }
                Ok(Some(Message::PtyInput { data })) => {
                    if let Some(p) = &pty { p.write(data) }
                }
                Ok(Some(Message::PtyResize { cols, rows })) => {
                    if let Some(p) = &pty { p.resize(cols, rows) }
                }
                Ok(Some(_)) => {}
                Ok(None) => break "o controlador desconectou".to_string(),
                Err(e) => break format!("conexão perdida: {e:#}"),
            },
            stream = conn.accept_bi(), if accepting => match stream {
                Ok((send, recv)) => {
                    while transfers.try_join_next().is_some() {}
                    transfers.spawn(transfer_stream(send, recv, config.root.clone(), events.clone(), activity_ids.clone()));
                }
                // The connection is going away; the session stream reports why.
                Err(_) => accepting = false,
            },
            command = end.recv() => match command {
                Some(HostCommand::StopScreen) => {
                    if screen_allowed.swap(false, Ordering::SeqCst) {
                        let _ = events.send(HostEvent::ScreenStopped);
                        activity(
                            activity_ids.fetch_add(1, Ordering::Relaxed),
                            "controle da tela retirado".into(),
                            ActivityState::Info,
                        );
                    }
                }
                Some(HostCommand::EndSession) | None => {
                    let _ = out_tx.send(Message::Closed { reason: "o usuário remoto encerrou a sessão".into() });
                    break "sessão encerrada por você".to_string();
                }
            }
        }
    };
    drop(pty); // kills the shell
    transfers.abort_all();
    drop(out_tx);
    // Let the goodbye (`Closed`) reach the controller; in-flight tool tasks hold senders, so
    // do not wait for them forever.
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    let _ = events.send(HostEvent::SessionEnded { reason });
    Ok(())
}

/// One transfer stream: its request, answered and shown in the activity log.
async fn transfer_stream(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    root: PathBuf,
    events: mpsc::UnboundedSender<HostEvent>,
    activity_ids: Arc<AtomicU64>,
) {
    let Ok(Ok(request)) = tokio::time::timeout(HELLO_TIMEOUT, transfer::read_request(&mut recv)).await else {
        return;
    };
    let id = activity_ids.fetch_add(1, Ordering::Relaxed);
    let text = request.summary();
    let _ = events.send(HostEvent::Activity(Activity {
        id,
        text: text.clone(),
        state: ActivityState::Running,
    }));
    let result = transfer::serve(request, &mut recv, &mut send, &root).await;
    let _ = send.finish();
    let state = if result.is_ok() {
        ActivityState::Done
    } else {
        ActivityState::Failed
    };
    let _ = events.send(HostEvent::Activity(Activity { id, text, state }));
}
