//! The controller side: connects to a host by ID (see `net`), waits for its user to accept,
//! then multiplexes tool calls (request/response by id) and the interactive terminal over one
//! QUIC stream.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use tokio::sync::{mpsc, oneshot};

use crate::identity;
use crate::net::{Node, PathKind, Progress};
use crate::protocol::{read_frame, write_frame, Access, HostInfo, Message, Op, PROTOCOL_VERSION};
use crate::tools::Outcome;

/// Progress while connecting, for the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectStatus {
    Searching,
    Found {
        lan: bool,
    },
    Connecting(SocketAddr),
    /// The host shows the approval dialog with the same `code`.
    WaitingForApproval {
        code: String,
    },
}

/// What the host sends outside of request/response.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    PtyOutput(Vec<u8>),
    PtyExit(Option<u32>),
    Closed(String),
}

/// Finds the host by ID, connects directly and waits until its user decides. Dropping the
/// future cancels the request.
pub async fn connect(
    node: &Node,
    target_id: &str,
    on_status: impl Fn(ConnectStatus),
) -> Result<(RemoteSession, HostInfo, mpsc::UnboundedReceiver<SessionEvent>)> {
    let connected = node
        .connect(target_id, |p| {
            on_status(match p {
                Progress::Searching => ConnectStatus::Searching,
                Progress::Found { lan } => ConnectStatus::Found { lan },
                Progress::Connecting(addr) => ConnectStatus::Connecting(addr),
            })
        })
        .await?;
    let code = identity::verification_code(&connected.host_key, &node.identity().public_key());
    let (mut wr, mut rd) = connected.conn.open_bi().await.map_err(|e| anyhow!("conexão perdida: {e}"))?;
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
            Some(Message::Pending) => on_status(ConnectStatus::WaitingForApproval { code: code.clone() }),
            Some(Message::Accepted { host }) => {
                identity::known_hosts::remember(target_id, &connected.host_key);
                identity::known_addresses::remember(target_id, &connected.addresses);
                identity::recent_hosts::remember(&host.id, &host.name, &host.os);
                break host;
            }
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
                Ok(Some(Message::Response { id, ok, output, image })) => {
                    if let Some(tx) = reader_pending.lock().unwrap().as_mut().and_then(|p| p.remove(&id)) {
                        let _ = tx.send(Outcome { ok, output, image });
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
            path: connected.path,
            code,
            access: Mutex::new(Access::default()),
            conn: connected.conn,
            _endpoint: connected.endpoint,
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
    path: PathKind,
    code: String,
    /// What Claude may do on the host; sent with every request and enforced there.
    access: Mutex<Access>,
    conn: quinn::Connection,
    /// Keeps the birthday-paradox socket's endpoint (if that is the path) alive.
    _endpoint: Option<quinn::Endpoint>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"bye");
    }
}

/// An accepted session. Cheap to clone; the connection closes when the last clone drops.
#[derive(Clone)]
pub struct RemoteSession {
    inner: Arc<Inner>,
}

impl RemoteSession {
    /// How the session's packets travel (LAN, IPv6, IPv4...).
    pub fn path(&self) -> PathKind {
        self.inner.path
    }

    /// The verification code both screens showed while connecting.
    pub fn code(&self) -> &str {
        &self.inner.code
    }

    /// The access mode for the next requests; takes effect from the next tool call.
    pub fn set_access(&self, access: Access) {
        *self.inner.access.lock().unwrap() = access;
    }

    pub fn access(&self) -> Access {
        *self.inner.access.lock().unwrap()
    }

    /// Runs `op` on the host, under the current access mode.
    pub async fn call(&self, op: Op) -> Result<Outcome> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        match self.inner.pending.lock().unwrap().as_mut() {
            Some(pending) => pending.insert(id, tx),
            None => bail!("a sessão foi encerrada"),
        };
        if self
            .inner
            .out
            .send(Message::Request {
                id,
                op,
                access: self.access(),
            })
            .is_err()
        {
            bail!("a sessão foi encerrada");
        }
        rx.await.map_err(|_| anyhow!("a sessão foi encerrada antes da resposta"))
    }

    /// A new stream on the session's connection, for one file transfer (see `transfer`).
    pub async fn open_stream(&self) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        if self.inner.pending.lock().unwrap().is_none() {
            bail!("a sessão foi encerrada");
        }
        self.inner.conn.open_bi().await.map_err(|e| anyhow!("conexão perdida: {e}"))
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
