//! The controller side: connects to a host by ID, waits for its user to accept, then
//! multiplexes tool calls (request/response by id) and the interactive terminal over the one
//! connection.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};

use crate::protocol::{read_frame, write_frame, HostInfo, Message, Op, DISCOVERY_PORT, PROTOCOL_VERSION};
use crate::tools::Outcome;
use crate::{discovery, identity};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

/// Progress while connecting, for the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectStatus {
    Searching,
    Connecting(SocketAddr),
    WaitingForApproval,
}

/// What the host sends outside of request/response.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    PtyOutput(Vec<u8>),
    PtyExit(Option<u32>),
    Closed(String),
}

/// Where to find the host: by ID on the LAN, or at an address typed by hand.
pub async fn locate(id: &str, address: Option<&str>) -> Result<SocketAddr> {
    match address.map(str::trim).filter(|a| !a.is_empty()) {
        Some(addr) => discovery::resolve_address(addr).await,
        None => discovery::discover(id, DISCOVERY_PORT, DISCOVERY_TIMEOUT).await?.ok_or_else(|| {
            anyhow!(
                "nenhum computador com o ID {} respondeu na rede local; informe o endereço",
                identity::format_id(id)
            )
        }),
    }
}

/// Connects and waits until the host's user decides. Dropping the future cancels the request.
pub async fn connect(
    addr: SocketAddr,
    target_id: &str,
    on_status: impl Fn(ConnectStatus),
) -> Result<(RemoteSession, HostInfo, mpsc::UnboundedReceiver<SessionEvent>)> {
    on_status(ConnectStatus::Connecting(addr));
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| anyhow!("{addr} não respondeu"))?
        .with_context(|| format!("não foi possível conectar a {addr}"))?;
    let _ = stream.set_nodelay(true);
    let (mut rd, mut wr) = stream.into_split();
    write_frame(
        &mut wr,
        &Message::Hello {
            version: PROTOCOL_VERSION,
            target_id: target_id.to_string(),
            client_name: identity::machine_name(),
            client_os: identity::os_name(),
        },
    )
    .await?;

    let host = loop {
        match read_frame(&mut rd).await? {
            Some(Message::Pending) => on_status(ConnectStatus::WaitingForApproval),
            Some(Message::Accepted { host }) => break host,
            Some(Message::Rejected { reason }) => bail!("conexão recusada: {reason}"),
            Some(other) => bail!("resposta inesperada do host: {other:?}"),
            None => bail!("o host fechou a conexão"),
        }
    };

    let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
    tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if write_frame(&mut wr, &msg).await.is_err() {
                break;
            }
        }
    });
    let reader_pending = pending.clone();
    tokio::spawn(async move {
        let reason = loop {
            match read_frame(&mut rd).await {
                Ok(Some(Message::Response { id, ok, output })) => {
                    if let Some(tx) = reader_pending.lock().unwrap().as_mut().and_then(|p| p.remove(&id)) {
                        let _ = tx.send(Outcome { ok, output });
                    }
                }
                Ok(Some(Message::PtyOutput { data })) => {
                    let _ = events_tx.send(SessionEvent::PtyOutput(data));
                }
                Ok(Some(Message::PtyExit { code })) => {
                    let _ = events_tx.send(SessionEvent::PtyExit(code));
                }
                Ok(Some(Message::Closed { reason })) => break reason,
                Ok(Some(_)) => {}
                Ok(None) => break "o computador remoto fechou a conexão".into(),
                Err(e) => break format!("conexão perdida: {e:#}"),
            }
        };
        // Calls still waiting fail instead of hanging (their senders drop here), and later
        // calls fail at once.
        reader_pending.lock().unwrap().take();
        let _ = events_tx.send(SessionEvent::Closed(reason));
    });

    let session = RemoteSession {
        inner: Arc::new(Inner {
            out: out_tx,
            pending,
            next_id: AtomicU64::new(1),
        }),
    };
    Ok((session, host, events_rx))
}

/// Calls waiting for their response; `None` once the connection is closed.
type Pending = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Outcome>>>>>;

struct Inner {
    out: mpsc::UnboundedSender<Message>,
    pending: Pending,
    next_id: AtomicU64,
}

/// An accepted session. Cheap to clone; the connection closes when the last clone drops.
#[derive(Clone)]
pub struct RemoteSession {
    inner: Arc<Inner>,
}

impl RemoteSession {
    /// Runs `op` on the host.
    pub async fn call(&self, op: Op) -> Result<Outcome> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        match self.inner.pending.lock().unwrap().as_mut() {
            Some(pending) => pending.insert(id, tx),
            None => bail!("a sessão foi encerrada"),
        };
        if self.inner.out.send(Message::Request { id, op }).is_err() {
            bail!("a sessão foi encerrada");
        }
        rx.await.map_err(|_| anyhow!("a sessão foi encerrada antes da resposta"))
    }

    pub fn pty_open(&self, cols: u16, rows: u16) {
        let _ = self.inner.out.send(Message::PtyOpen { cols, rows });
    }

    pub fn pty_input(&self, data: Vec<u8>) {
        let _ = self.inner.out.send(Message::PtyInput { data });
    }

    pub fn pty_resize(&self, cols: u16, rows: u16) {
        let _ = self.inner.out.send(Message::PtyResize { cols, rows });
    }
}
