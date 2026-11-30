//! The host side: the machine being accessed. It listens for controllers, asks its user to
//! accept or reject each connection, and only then runs tool calls and the terminal.
//!
//! Nothing runs before the person on the host clicks "Aceitar": until then the only
//! messages answered are `Hello` (with `Pending`) and the rejection.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Result};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::protocol::{read_frame, write_frame, HostInfo, Message, PROTOCOL_VERSION};
use crate::pty::Pty;
use crate::{discovery, identity, tools};

/// How long a connection request waits for the host's user before it is rejected.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub id: String,
    pub name: String,
    /// TCP port; 0 picks a free one (tests).
    pub port: u16,
    /// UDP port for LAN discovery; `None` disables it.
    pub discovery_port: Option<u16>,
    /// Where relative paths and commands start.
    pub root: PathBuf,
}

#[derive(Debug)]
pub enum HostEvent {
    Listening {
        port: u16,
    },
    /// Someone asked to connect; the UI must call `accept` or `reject`.
    Incoming(ConnectionRequest),
    /// The pending request went away (controller gave up, or the approval timed out).
    RequestWithdrawn {
        reason: String,
    },
    SessionStarted {
        client_name: String,
        peer: SocketAddr,
    },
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
    decision: oneshot::Sender<bool>,
}

impl ConnectionRequest {
    pub fn accept(self) {
        let _ = self.decision.send(true);
    }
    pub fn reject(self) {
        let _ = self.decision.send(false);
    }
}

enum HostCommand {
    EndSession,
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
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts the host on the current Tokio runtime.
pub fn start(config: HostConfig) -> (HostHandle, mpsc::UnboundedReceiver<HostEvent>) {
    let (events, events_rx) = mpsc::unbounded_channel();
    let (commands, commands_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        if let Err(e) = run(config, events.clone(), commands_rx).await {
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

async fn run(
    config: HostConfig,
    events: mpsc::UnboundedSender<HostEvent>,
    mut commands: mpsc::UnboundedReceiver<HostCommand>,
) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, config.port)).await?;
    let port = listener.local_addr()?.port();
    let _discovery = config.discovery_port.map(|dport| {
        let (id, events) = (config.id.clone(), events.clone());
        AbortOnDrop(tokio::spawn(async move {
            if let Err(e) = discovery::respond(id, port, dport).await {
                let _ = events.send(HostEvent::Error(format!(
                    "LAN discovery is off (UDP {dport}: {e}); others can still connect by address"
                )));
            }
        }))
    });
    let _ = events.send(HostEvent::Listening { port });

    let activity_ids = Arc::new(AtomicU64::new(1));
    // The connection being approved or in session, and how to end it.
    let mut current: Option<(AbortOnDrop, mpsc::UnboundedSender<()>)> = None;
    let busy = Arc::new(Mutex::new(false));

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, peer) = accepted?;
                let _ = stream.set_nodelay(true);
                let mut is_busy = busy.lock().unwrap();
                if *is_busy {
                    drop(is_busy);
                    tokio::spawn(refuse(stream, "o computador remoto já está em outra sessão".into()));
                    continue;
                }
                *is_busy = true;
                drop(is_busy);
                let (end_tx, end_rx) = mpsc::unbounded_channel();
                let (config, events, ids, busy) = (config.clone(), events.clone(), activity_ids.clone(), busy.clone());
                let task = tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, peer, &config, &events, end_rx, ids).await {
                        let _ = events.send(HostEvent::Error(format!("{peer}: {e:#}")));
                    }
                    *busy.lock().unwrap() = false;
                });
                current = Some((AbortOnDrop(task), end_tx));
            }
            command = commands.recv() => match command {
                Some(HostCommand::EndSession) => {
                    if let Some((_, end)) = &current {
                        let _ = end.send(());
                    }
                }
                None => return Ok(()),
            },
        }
    }
}

async fn refuse(mut stream: TcpStream, reason: String) {
    let _ = tokio::time::timeout(HELLO_TIMEOUT, async {
        let _ = read_frame(&mut stream).await;
        let _ = write_frame(&mut stream, &Message::Rejected { reason }).await;
    })
    .await;
}

async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    config: &HostConfig,
    events: &mpsc::UnboundedSender<HostEvent>,
    mut end: mpsc::UnboundedReceiver<()>,
    activity_ids: Arc<AtomicU64>,
) -> Result<()> {
    let (mut rd, mut wr) = stream.into_split();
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
    } else if identity::normalize_id(&target_id) != config.id {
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
        decision: decision_tx,
    }));
    let accepted = tokio::select! {
        d = decision_rx => d.unwrap_or(false),
        // The controller sends nothing while waiting; anything here means it left.
        _ = read_frame(&mut rd) => {
            let _ = events.send(HostEvent::RequestWithdrawn { reason: format!("{client_name} cancelou o pedido") });
            return Ok(());
        }
        _ = end.recv() => false,
        _ = tokio::time::sleep(APPROVAL_TIMEOUT) => {
            let _ = events.send(HostEvent::RequestWithdrawn { reason: "o pedido expirou sem resposta".into() });
            let _ = write_frame(&mut wr, &Message::Rejected { reason: "o pedido expirou sem resposta".into() }).await;
            return Ok(());
        }
    };
    if !accepted {
        write_frame(
            &mut wr,
            &Message::Rejected {
                reason: "o usuário remoto recusou a conexão".into(),
            },
        )
        .await?;
        return Ok(());
    }

    let host = HostInfo {
        id: config.id.clone(),
        name: config.name.clone(),
        os: identity::os_name(),
        root: config.root.display().to_string(),
        shell: tools::shell_name(),
    };
    write_frame(&mut wr, &Message::Accepted { host }).await?;
    let _ = events.send(HostEvent::SessionStarted { client_name, peer });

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
    let activity = |id: u64, text: String, state: ActivityState| {
        let _ = events.send(HostEvent::Activity(Activity { id, text, state }));
    };
    let reason = loop {
        tokio::select! {
            frame = read_frame(&mut rd) => match frame {
                Ok(Some(Message::Request { id, op })) => {
                    let activity_id = activity_ids.fetch_add(1, Ordering::Relaxed);
                    let summary = op.summary();
                    activity(activity_id, summary.clone(), ActivityState::Running);
                    let (root, out, events) = (config.root.clone(), out_tx.clone(), events.clone());
                    tokio::spawn(async move {
                        let outcome = tools::execute(op, &root).await;
                        let state = if outcome.ok { ActivityState::Done } else { ActivityState::Failed };
                        let _ = events.send(HostEvent::Activity(Activity { id: activity_id, text: summary, state }));
                        let _ = out.send(Message::Response { id, ok: outcome.ok, output: outcome.output });
                    });
                }
                Ok(Some(Message::PtyOpen { cols, rows })) => {
                    if pty.is_none() {
                        match Pty::spawn(cols, rows, &config.root, out_tx.clone()) {
                            Ok(p) => {
                                pty = Some(p);
                                activity(activity_ids.fetch_add(1, Ordering::Relaxed), "terminal interativo aberto".into(), ActivityState::Info);
                            }
                            Err(e) => {
                                let _ = out_tx.send(Message::PtyOutput { data: format!("\r\n[{e:#}]\r\n").into_bytes() });
                                let _ = out_tx.send(Message::PtyExit { code: None });
                            }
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
            _ = end.recv() => {
                let _ = out_tx.send(Message::Closed { reason: "o usuário remoto encerrou a sessão".into() });
                break "sessão encerrada por você".to_string();
            }
        }
    };
    drop(pty); // kills the shell
    drop(out_tx);
    // Let the goodbye (`Closed`) reach the controller; in-flight tool tasks hold senders, so
    // do not wait for them forever.
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    let _ = events.send(HostEvent::SessionEnded { reason });
    Ok(())
}
