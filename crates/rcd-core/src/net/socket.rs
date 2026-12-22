//! One UDP socket shared by QUIC and by our own packets (STUN and probes).
//!
//! NAT traversal only works if the probes leave from the same socket QUIC then uses: each
//! socket gets its own NAT mapping. Quinn reads the socket through `AsyncUdpSocket`, so this
//! wrapper sits in between and takes out datagrams whose first byte has the two high bits
//! clear (never QUIC, see `wire`), handing them to `side` instead.
//!
//! Sending must never wait on tokio's readiness alone. When a send hits a full buffer (macOS
//! holds datagrams to unroutable IPv6 addresses on VPN interfaces until it fills), tokio marks
//! the socket unwritable and waits for a kqueue event that may never come; from then on its
//! `try_send` fails without even asking the system, and every sender on the socket, QUIC
//! included, hangs for good. So a send tokio refuses is tried on the socket directly, and a
//! wait for room also ends on a short timer.

use std::fmt;
use std::future::Future as _;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use quinn::udp::{RecvMeta, Transmit, UdpSocketState};
use quinn::{AsyncUdpSocket, Runtime as _, UdpPoller};
use tokio::sync::mpsc;

use super::wire;

pub type SideRx = mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>;

/// The longest a sender waits for room before trying again, should the readiness event not come.
const SEND_RETRY: Duration = Duration::from_millis(10);
/// `send_raw` gives up on a datagram after this many full-buffer waits (at most ~100 ms):
/// probes and STUN repeat anyway.
const RAW_SEND_TRIES: u32 = 10;

pub struct MuxSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    /// The same socket, for sends that do not go through tokio's readiness.
    sender: std::net::UdpSocket,
    state: UdpSocketState,
    side: mpsc::UnboundedSender<(Vec<u8>, SocketAddr)>,
    dual_stack: bool,
}

impl fmt::Debug for MuxSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MuxSocket").field("local", &self.inner.local_addr().ok()).finish()
    }
}

/// Binds a dual-stack socket (`[::]:port`, which also carries IPv4) when the system has IPv6,
/// otherwise IPv4 only. Port 0 picks a free one.
pub fn bind(port: u16) -> io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let v6 = (|| {
        let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_only_v6(false)?;
        s.bind(&SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port).into())?;
        Ok::<_, io::Error>(s)
    })();
    let socket = match v6 {
        Ok(s) => s,
        Err(_) => {
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            s.bind(&SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), port).into())?;
            s
        }
    };
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

impl MuxSocket {
    /// Wraps `socket` (from `bind`) for quinn; our datagrams arrive on the returned receiver.
    pub fn new(socket: std::net::UdpSocket) -> io::Result<(Arc<Self>, SideRx)> {
        let dual_stack = socket.local_addr()?.is_ipv6();
        let sender = socket.try_clone()?;
        let state = UdpSocketState::new((&sender).into())?;
        let inner = quinn::TokioRuntime.wrap_udp_socket(socket)?;
        let (side, rx) = mpsc::unbounded_channel();
        Ok((
            Arc::new(Self {
                inner,
                sender,
                state,
                side,
                dual_stack,
            }),
            rx,
        ))
    }

    /// Sends one of our datagrams (STUN, probe) from the shared socket.
    pub async fn send_raw(&self, to: SocketAddr, contents: &[u8]) -> io::Result<()> {
        let destination = to_socket_family(to, self.dual_stack);
        let transmit = Transmit {
            destination,
            ecn: None,
            contents,
            segment_size: None,
            src_ip: None,
        };
        let mut poller = None::<Pin<Box<dyn UdpPoller>>>;
        let mut tries = 0;
        loop {
            match self.send(&transmit) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && tries < RAW_SEND_TRIES => {
                    tries += 1;
                    let p = poller.get_or_insert_with(|| self.poller());
                    std::future::poll_fn(|cx| p.as_mut().poll_writable(cx)).await?;
                }
                other => return other,
            }
        }
    }

    /// Through tokio first; if it refuses, straight to the system, which knows whether the buffer
    /// really is full. Other errors are dropped as UDP losses (quinn-udp logs them).
    fn send(&self, transmit: &Transmit) -> io::Result<()> {
        match self.inner.try_send(transmit) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.state.send((&self.sender).into(), transmit),
            other => other,
        }
    }

    fn poller(&self) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(WritableOrSoon {
            writable: self.inner.clone().create_io_poller(),
            retry: Box::pin(tokio::time::sleep(SEND_RETRY)),
        })
    }
}

/// A dual-stack socket sends to IPv4 peers through IPv4-mapped IPv6 addresses.
pub fn to_socket_family(addr: SocketAddr, dual_stack: bool) -> SocketAddr {
    match addr {
        SocketAddr::V4(v4) if dual_stack => SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port()),
        other => other,
    }
}

/// `::ffff:1.2.3.4` back to `1.2.3.4`, so addresses compare equal however they arrived.
pub fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

impl AsyncUdpSocket for MuxSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.send(transmit)
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        // One datagram at a time, so ours can be taken out without shuffling quinn's buffers.
        loop {
            let n = ready!(self.inner.poll_recv(cx, &mut bufs[..1], &mut meta[..1]))?;
            if n == 0 {
                return Poll::Ready(Ok(0));
            }
            let m = &meta[0];
            let data = &bufs[0][..m.len];
            // `stride < len` means the system joined several datagrams of one size from one sender
            // (Windows does it to a probe and an ack that arrive together).
            if wire::is_side_channel(data) {
                for datagram in data.chunks(m.stride.max(1)) {
                    let _ = self.side.send((datagram.to_vec(), canonical(m.addr)));
                }
                continue;
            }
            return Poll::Ready(Ok(1));
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// The wait after a full send buffer: tokio's readiness event, or `SEND_RETRY` if that does not
/// come first (see the module docs).
#[derive(Debug)]
struct WritableOrSoon {
    writable: Pin<Box<dyn UdpPoller>>,
    retry: Pin<Box<tokio::time::Sleep>>,
}

impl UdpPoller for WritableOrSoon {
    fn poll_writable(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let ready = match this.writable.as_mut().poll_writable(cx) {
            Poll::Ready(result) => result,
            Poll::Pending => {
                ready!(this.retry.as_mut().poll(cx));
                Ok(())
            }
        };
        this.retry.as_mut().reset(tokio::time::Instant::now() + SEND_RETRY);
        Poll::Ready(ready)
    }
}
