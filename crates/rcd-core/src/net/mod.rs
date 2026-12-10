//! Direct connections by ID, without relays. Session traffic only ever flows between the two
//! computers; the DHT and STUN servers only see a few hundred bytes of addresses.
//!
//! One UDP socket per app carries QUIC (TLS 1.3 with the device keys) and the packets that
//! open the way. Connecting tries everything at once and keeps the first path that answers:
//!
//! 1. **Local network**: broadcast discovery (`discovery`), then QUIC straight to the host.
//! 2. **IPv6**: global IPv6 addresses go in the DHT record; probes from both sides get through
//!    the routers' firewalls.
//! 3. **IPv4 hole punching**: each side learns its public address from STUN and they meet in
//!    the DHT (`rendezvous`): the host publishes its addresses, the controller "knocks" with its
//!    own, and both probe each other at once (`punch`).
//! 4. **Router port mapping** (UPnP, PCP, NAT-PMP, `portmap`): the mapped address is one more
//!    candidate.
//! 5. **Birthday paradox** when one NAT is symmetric (`punch`). Both symmetric is reported
//!    as impossible rather than attempted.

pub mod netlog;
pub mod portmap;
pub mod punch;
pub mod rendezvous;
pub mod socket;
pub mod stun;
pub mod tls;
pub mod wire;

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::{JoinHandle, JoinSet};

use crate::discovery;
use crate::identity::{self, Identity};
use rendezvous::{Record, Rendezvous};
use socket::MuxSocket;
use wire::Nonce;

/// How long `connect` keeps trying before explaining why nothing answered.
pub const CONNECT_TIME: Duration = Duration::from_secs(30);
const HANDSHAKE_TIME: Duration = Duration::from_secs(10);
/// STUN refresh, which also keeps the NAT mapping of the shared socket alive (carrier NATs
/// forget idle UDP after ~30 s).
const REFRESH_EVERY: Duration = Duration::from_secs(25);
/// Host records are republished at least this often (BEP 44 items expire after ~2 h).
const REPUBLISH_EVERY: Duration = Duration::from_secs(10 * 60);
const KNOCK_POLL: Duration = Duration::from_secs(2);
const LAN_DISCOVERY_TIME: Duration = Duration::from_secs(2);

/// How this network's NAT behaves, as far as STUN can tell.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum NatKind {
    #[default]
    Unknown,
    /// A public address on this machine: no NAT.
    Open,
    /// Same public port for every destination: hole punching works.
    Easy,
    /// A new public port per destination: needs the birthday paradox.
    Symmetric,
    /// No STUN server answered: UDP to the internet looks blocked.
    Blocked,
}

impl NatKind {
    pub fn label(self) -> &'static str {
        match self {
            NatKind::Unknown => "NAT desconhecido",
            NatKind::Open => "sem NAT",
            NatKind::Easy => "NAT fácil",
            NatKind::Symmetric => "NAT simétrico",
            NatKind::Blocked => "UDP bloqueado",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DhtState {
    #[default]
    Off,
    Starting,
    Ready,
    Unreachable,
}

/// What this computer knows about its own connectivity, for the status bar.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetStatus {
    pub nat: NatKind,
    pub public_v4: Option<SocketAddr>,
    pub ipv6: bool,
    pub mapping: Option<portmap::Mapping>,
    pub dht: DhtState,
    /// The host record is on the DHT, so others can find this computer from anywhere.
    pub published: bool,
    pub candidates: Vec<SocketAddr>,
    /// STUN ran at least once.
    pub refreshed: bool,
}

/// How a session's packets travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Lan,
    Ipv6,
    Ipv4,
    /// Through a symmetric NAT, found by the birthday paradox.
    Ipv4Birthday,
}

impl PathKind {
    pub fn of(addr: SocketAddr, birthday: bool) -> Self {
        match addr.ip().to_canonical() {
            _ if birthday => PathKind::Ipv4Birthday,
            IpAddr::V4(v4) if v4.is_private() || v4.is_loopback() || v4.is_link_local() => PathKind::Lan,
            IpAddr::V6(v6) if v6.is_loopback() || is_ula(v6) || v6.is_unicast_link_local() => PathKind::Lan,
            IpAddr::V6(_) => PathKind::Ipv6,
            IpAddr::V4(_) => PathKind::Ipv4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PathKind::Lan => "rede local",
            PathKind::Ipv6 => "IPv6 direto",
            PathKind::Ipv4 => "IPv4 direto",
            PathKind::Ipv4Birthday => "IPv4 direto (NAT simétrico)",
        }
    }
}

fn is_ula(ip: std::net::Ipv6Addr) -> bool {
    ip.segments()[0] & 0xfe00 == 0xfc00
}

fn is_global_v6(ip: std::net::Ipv6Addr) -> bool {
    ip.segments()[0] & 0xe000 == 0x2000
}

/// The candidates worth probing from a computer with addresses `ours`. IPv6 needs one of ours
/// in the same scope: a global one for global addresses, one in the same /48 for unique local
/// ones (another site's are unreachable). Probing IPv6 without that is not just useless: macOS
/// holds those datagrams on VPN interfaces until the socket's send buffer fills.
fn routable(candidates: &[SocketAddr], ours: &[IpAddr]) -> Vec<SocketAddr> {
    let our_v6: Vec<std::net::Ipv6Addr> = ours
        .iter()
        .filter_map(|ip| match ip {
            IpAddr::V6(v6) => Some(*v6),
            IpAddr::V4(_) => None,
        })
        .collect();
    candidates
        .iter()
        .copied()
        .filter(|c| match c.ip().to_canonical() {
            IpAddr::V4(_) => true,
            IpAddr::V6(v6) if is_global_v6(v6) => our_v6.iter().any(|o| is_global_v6(*o)),
            IpAddr::V6(v6) if is_ula(v6) => our_v6.iter().any(|o| is_ula(*o) && o.segments()[..3] == v6.segments()[..3]),
            IpAddr::V6(_) => false,
        })
        .collect()
}

/// 100.64.0.0/10, the carrier NAT range: "public" on the router, private on the internet.
fn is_cgnat(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}

#[derive(Debug, Clone, PartialEq)]
pub enum DhtMode {
    Public,
    /// A private DHT (tests).
    Bootstrap(Vec<String>),
    Off,
}

#[derive(Debug, Clone)]
pub struct NetConfig {
    /// UDP port for sessions; taken by another program means any free port.
    pub port: u16,
    pub stun_servers: Vec<String>,
    pub dht: DhtMode,
    pub port_mapping: bool,
    /// Answer (as host) and send (as controller) LAN discovery on this UDP port.
    pub discovery_port: Option<u16>,
    /// Act as a host: publish this computer's addresses and watch for knocks.
    pub host: bool,
    /// Where `netlog` writes what the network layer does; `None` keeps no log.
    pub log: Option<PathBuf>,
}

impl NetConfig {
    pub fn public(port: u16, discovery_port: u16) -> Self {
        Self {
            port,
            stun_servers: stun::PUBLIC_SERVERS.iter().map(|s| s.to_string()).collect(),
            dht: DhtMode::Public,
            port_mapping: true,
            discovery_port: Some(discovery_port),
            host: true,
            log: identity::config_dir().ok().map(|d| d.join("net.log")),
        }
    }
}

/// Progress of `Node::connect`, for the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    Searching,
    Found { lan: bool },
    Connecting(SocketAddr),
}

/// An authenticated QUIC connection to the host.
pub struct Connected {
    pub conn: quinn::Connection,
    pub host_key: [u8; 32],
    pub path: PathKind,
    /// The extra socket's endpoint when the birthday paradox opened the path; the connection
    /// lives on it.
    pub endpoint: Option<quinn::Endpoint>,
}

/// Aborts the node's background tasks when the last `Node` handle goes away.
struct Tasks(Vec<JoinHandle<()>>);
impl Drop for Tasks {
    fn drop(&mut self) {
        self.0.iter().for_each(JoinHandle::abort);
    }
}

struct Inner {
    identity: Identity,
    config: NetConfig,
    socket: Arc<MuxSocket>,
    endpoint: quinn::Endpoint,
    port: u16,
    dual_stack: bool,
    status: watch::Sender<NetStatus>,
    refresh_now: Notify,
    rendezvous: Option<Rendezvous>,
    stun_waiters: Mutex<HashMap<stun::TransactionId, oneshot::Sender<SocketAddr>>>,
    /// Probes and acks for an attempt's nonce: "this address answered".
    path_waiters: Mutex<HashMap<Nonce, mpsc::UnboundedSender<SocketAddr>>>,
    incoming_tx: mpsc::UnboundedSender<quinn::Incoming>,
    incoming_rx: Mutex<Option<mpsc::UnboundedReceiver<quinn::Incoming>>>,
    log: netlog::NetLog,
}

/// `netlog!(inner, "...", args)`: one line in the network log.
macro_rules! netlog {
    ($inner:expr, $($arg:tt)*) => { $inner.log.write(format_args!($($arg)*)) };
}

/// This computer on the network. Cheap to clone; stops when the last clone drops.
#[derive(Clone)]
pub struct Node {
    inner: Arc<Inner>,
    _tasks: Arc<Tasks>,
}

impl Node {
    /// Binds the socket and starts the background work. Needs a Tokio runtime.
    pub fn start(identity: Identity, config: NetConfig) -> Result<Self> {
        let std_socket = socket::bind(config.port)
            .or_else(|_| socket::bind(0))
            .context("opening the UDP socket")?;
        let local = std_socket.local_addr()?;
        let (mux, side_rx) = MuxSocket::new(std_socket)?;
        let endpoint = quinn::Endpoint::new_with_abstract_socket(
            tls::endpoint_config(),
            Some(tls::server_config(&identity)?),
            mux.clone(),
            Arc::new(quinn::TokioRuntime),
        )?;
        let rendezvous = match &config.dht {
            DhtMode::Off => None,
            DhtMode::Public => Rendezvous::start(None).ok(),
            DhtMode::Bootstrap(nodes) => Rendezvous::start(Some(nodes)).ok(),
        };
        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let log = netlog::NetLog::open(config.log.as_deref());
        let status = NetStatus {
            dht: match (&config.dht, &rendezvous) {
                (DhtMode::Off, _) => DhtState::Off,
                (_, None) => DhtState::Unreachable,
                (_, Some(_)) => DhtState::Starting,
            },
            ..Default::default()
        };
        let inner = Arc::new(Inner {
            identity,
            config,
            socket: mux,
            endpoint,
            port: local.port(),
            dual_stack: local.is_ipv6(),
            status: watch::channel(status).0,
            refresh_now: Notify::new(),
            rendezvous,
            stun_waiters: Mutex::new(HashMap::new()),
            path_waiters: Mutex::new(HashMap::new()),
            incoming_tx,
            incoming_rx: Mutex::new(Some(incoming_rx)),
            log,
        });
        netlog!(
            inner,
            "start id={} version={} socket={local} dht={:?} host={}",
            inner.identity.id,
            env!("CARGO_PKG_VERSION"),
            inner.config.dht,
            inner.config.host
        );

        let mut tasks = vec![
            tokio::spawn(dispatch(inner.clone(), side_rx)),
            tokio::spawn(accept_loop(inner.clone())),
            tokio::spawn(maintain(inner.clone())),
        ];
        if inner.rendezvous.is_some() {
            tasks.push(tokio::spawn(watch_dht(inner.clone())));
        }
        if inner.config.port_mapping {
            tasks.push(tokio::spawn(keep_port_mapped(inner.clone())));
        }
        if inner.config.host {
            if inner.rendezvous.is_some() {
                tasks.push(tokio::spawn(watch_knocks(inner.clone())));
            }
            if let Some(dport) = inner.config.discovery_port {
                let (id, key, port) = (inner.identity.id.clone(), inner.identity.public_key(), inner.port);
                tasks.push(tokio::spawn(async move {
                    let _ = discovery::respond(id, key, port, dport).await;
                }));
            }
        }
        Ok(Self {
            inner,
            _tasks: Arc::new(Tasks(tasks)),
        })
    }

    pub fn identity(&self) -> &Identity {
        &self.inner.identity
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn status(&self) -> watch::Receiver<NetStatus> {
        self.inner.status.subscribe()
    }

    /// Incoming QUIC connections (the host takes this once).
    pub fn take_incoming(&self) -> Option<mpsc::UnboundedReceiver<quinn::Incoming>> {
        self.inner.incoming_rx.lock().unwrap().take()
    }

    /// Finds the host with `id` and opens a direct, authenticated QUIC connection to it.
    pub async fn connect(&self, id: &str, progress: impl Fn(Progress)) -> Result<Connected> {
        let inner = &self.inner;
        if !identity::is_valid_id(id) {
            bail!("ID inválido: são 9 dígitos.");
        }
        if id == inner.identity.id {
            bail!("Esse é o ID deste computador.");
        }
        progress(Progress::Searching);

        let nonce: Nonce = rand::random();
        let started = Instant::now();
        {
            let st = inner.status.borrow();
            netlog!(
                inner,
                "connect to={id} nonce={} our_nat={:?} our_public_v4={:?} our_candidates={:?}",
                netlog::short(&nonce),
                st.nat,
                st.public_v4,
                st.candidates
            );
        }
        let (path_tx, mut path_rx) = mpsc::unbounded_channel();
        inner.path_waiters.lock().unwrap().insert(nonce, path_tx);
        let _unregister = Unregister(inner.clone(), nonce);

        enum Found {
            Lan(SocketAddr, [u8; 32]),
            Dht(Box<Record>),
            Missing,
            /// macOS refused the LAN broadcast (no Local Network permission).
            LanBlocked,
        }
        let (found_tx, mut found_rx) = mpsc::unbounded_channel();
        let mut work = JoinSet::new();
        let mut sources = 0;
        if let Some(dport) = inner.config.discovery_port {
            sources += 1;
            let (id, tx) = (id.to_string(), found_tx.clone());
            work.spawn(async move {
                let _ = tx.send(match discovery::discover(&id, dport, LAN_DISCOVERY_TIME).await {
                    Ok(Some((addr, key))) => Found::Lan(addr, key),
                    Ok(None) => Found::Missing,
                    Err(e) if e.to_string() == discovery::LOCAL_NETWORK_BLOCKED => Found::LanBlocked,
                    Err(_) => Found::Missing,
                });
            });
        }
        if let Some(rv) = inner.rendezvous.clone() {
            sources += 1;
            let (id, tx) = (id.to_string(), found_tx.clone());
            work.spawn(async move {
                let found = rv.find_host(&id).await;
                let _ = tx.send(found.map_or(Found::Missing, |r| Found::Dht(Box::new(r))));
            });
        }
        drop(found_tx);

        let (opened_tx, mut opened_rx) = mpsc::unbounded_channel::<punch::Opened>();
        let deadline = tokio::time::Instant::now() + CONNECT_TIME;
        let mut host_key: Option<[u8; 32]> = None;
        let mut remote: Option<Record> = None;
        let mut missing = 0;
        let mut lan_blocked = false;
        let with_hint = |reason: String, lan_blocked: bool| {
            if lan_blocked {
                anyhow!("{reason}\n\n{}", discovery::LOCAL_NETWORK_BLOCKED)
            } else {
                anyhow!(reason)
            }
        };
        loop {
            tokio::select! {
                Some(found) = found_rx.recv() => match found {
                    Found::Lan(addr, key) => {
                        netlog!(inner, "connect nonce={} found on LAN at {addr} after {:.1}s", netlog::short(&nonce), started.elapsed().as_secs_f32());
                        host_key.get_or_insert(key);
                        progress(Progress::Found { lan: true });
                        work.spawn(punch::probe(inner.socket.clone(), vec![addr], nonce, punch::PUNCH_TIME));
                    }
                    Found::Dht(record) => {
                        netlog!(
                            inner,
                            "connect nonce={} host record from DHT after {:.1}s: nat={:?} public_ip={:?} candidates={:?} age={}s",
                            netlog::short(&nonce),
                            started.elapsed().as_secs_f32(),
                            record.nat,
                            record.public_ip,
                            record.candidates,
                            rendezvous::now_secs().abs_diff(record.time)
                        );
                        let Some(key) = record.public_key() else { continue };
                        host_key.get_or_insert(key);
                        progress(Progress::Found { lan: false });
                        inner.start_internet_attempt(id, &record, nonce, &mut work, opened_tx.clone()).await;
                        remote = Some(*record);
                    }
                    Found::Missing | Found::LanBlocked => {
                        netlog!(inner, "connect nonce={} one source found nothing (lan_blocked={}) after {:.1}s", netlog::short(&nonce), matches!(found, Found::LanBlocked), started.elapsed().as_secs_f32());
                        lan_blocked |= matches!(found, Found::LanBlocked);
                        missing += 1;
                        if missing == sources && host_key.is_none() {
                            let reason = inner.not_found_reason(id).await;
                            netlog!(inner, "connect nonce={} not found: {reason}", netlog::short(&nonce));
                            return Err(with_hint(reason, lan_blocked));
                        }
                    }
                },
                Some(from) = path_rx.recv() => {
                    netlog!(inner, "connect nonce={} path answered from {from} after {:.1}s", netlog::short(&nonce), started.elapsed().as_secs_f32());
                    if let Some(key) = host_key {
                        return inner.logged(nonce, inner.finish(id, key, from, None, &progress).await);
                    }
                }
                Some(opened) = opened_rx.recv() => {
                    netlog!(inner, "connect nonce={} birthday path answered from {} after {:.1}s", netlog::short(&nonce), opened.from, started.elapsed().as_secs_f32());
                    if let Some(key) = host_key {
                        return inner.logged(nonce, inner.finish(id, key, opened.from, opened.socket, &progress).await);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let reason = if host_key.is_none() {
                        inner.not_found_reason(id).await
                    } else {
                        inner.no_path_reason(remote.as_ref())
                    };
                    netlog!(inner, "connect nonce={} gave up after {:.1}s: {}", netlog::short(&nonce), started.elapsed().as_secs_f32(), reason.replace('\n', " "));
                    return Err(with_hint(reason, lan_blocked));
                }
            }
        }
    }
}

/// Removes an attempt's path waiter when the attempt ends, however it ends.
struct Unregister(Arc<Inner>, Nonce);
impl Drop for Unregister {
    fn drop(&mut self) {
        self.0.path_waiters.lock().unwrap().remove(&self.1);
    }
}

impl Inner {
    /// Logs how an attempt that found a path ended.
    fn logged(&self, nonce: Nonce, result: Result<Connected>) -> Result<Connected> {
        match &result {
            Ok(c) => netlog!(
                self,
                "connect nonce={} connected to {} ({:?})",
                netlog::short(&nonce),
                c.conn.remote_address(),
                c.path
            ),
            Err(e) => netlog!(self, "connect nonce={} secure connection failed: {e:#}", netlog::short(&nonce)),
        }
        result
    }

    fn nat(&self) -> NatKind {
        self.status.borrow().nat
    }

    /// Publishes the knock and starts every way of punching towards the host's addresses.
    async fn start_internet_attempt(
        self: &Arc<Self>,
        id: &str,
        host: &Record,
        nonce: Nonce,
        work: &mut JoinSet<()>,
        opened: mpsc::UnboundedSender<punch::Opened>,
    ) {
        if !self.status.borrow().refreshed {
            refresh(self).await;
        }
        if let Some(rv) = &self.rendezvous {
            let status = self.status.borrow().clone();
            let mut knock = Record::new(
                &self.identity,
                status.nat,
                status.public_v4.map(|a| a.ip()),
                status.candidates.clone(),
            );
            knock.nonce = Some(hex(&nonce));
            if let Ok(value) = knock.encode(&self.identity) {
                // Not part of `work`: a path that opens early (an open NAT, the LAN) ends the
                // attempt and aborts `work`, and a half-written knock helps nobody.
                let (rv, id, this) = (rv.clone(), id.to_string(), self.clone());
                tokio::spawn(async move {
                    let t = Instant::now();
                    let result = rv.publish(&id, rendezvous::KNOCK_SALT, value).await;
                    netlog!(
                        this,
                        "knock nonce={} published to the DHT in {:.1}s: {}",
                        netlog::short(&nonce),
                        t.elapsed().as_secs_f32(),
                        result.as_ref().map_or_else(|e| format!("error {e:#}"), |_| "ok".into())
                    );
                });
            }
        }
        self.punch_towards(host, nonce, work, Some(opened));
    }

    /// The punching both sides do once they know each other's record. `opened` receives paths
    /// found by our own extra sockets (controller as the hard side); the host's go straight to
    /// its incoming connections.
    fn punch_towards(
        self: &Arc<Self>,
        remote: &Record,
        nonce: Nonce,
        work: &mut JoinSet<()>,
        opened: Option<mpsc::UnboundedSender<punch::Opened>>,
    ) {
        let (ours, theirs) = (self.nat(), remote.nat);
        let our_ips = if self.dual_stack {
            local_ips()
        } else {
            local_ips().into_iter().filter(IpAddr::is_ipv4).collect()
        };
        let targets = routable(&remote.candidates, &our_ips);
        let spray = theirs == NatKind::Symmetric && ours != NatKind::Symmetric && remote.public_ip.is_some();
        let hard = ours == NatKind::Symmetric && theirs != NatKind::Symmetric && remote.public_ip.is_some();
        netlog!(
            self,
            "punch nonce={} ours={ours:?} theirs={theirs:?} probing {targets:?} for {}s{}{}",
            netlog::short(&nonce),
            punch::PUNCH_TIME.as_secs(),
            if spray {
                ", spraying their ports (birthday, easy side)"
            } else {
                ""
            },
            if hard {
                ", opening extra sockets (birthday, hard side)"
            } else {
                ""
            },
        );
        work.spawn(punch::probe(self.socket.clone(), targets, nonce, punch::PUNCH_TIME));
        let Some(their_ip) = remote.public_ip else { return };
        let their_public = remote.candidates.iter().copied().find(|c| c.ip() == their_ip);
        if theirs == NatKind::Symmetric && ours != NatKind::Symmetric {
            work.spawn(punch::spray(
                self.socket.clone(),
                their_ip,
                their_public.map(|a| a.port()),
                nonce,
                punch::SPRAY_RATE,
                punch::PUNCH_TIME,
            ));
        }
        if ours == NatKind::Symmetric && theirs != NatKind::Symmetric {
            let Some(target) = their_public else { return };
            let this = self.clone();
            work.spawn(async move {
                let Some(found) = punch::hard_side(target, nonce, punch::HARD_SOCKETS, punch::PUNCH_TIME).await else {
                    netlog!(
                        this,
                        "punch nonce={} hard side: nothing reached our extra sockets",
                        netlog::short(&nonce)
                    );
                    return;
                };
                netlog!(this, "punch nonce={} hard side: reached from {}", netlog::short(&nonce), found.from);
                match opened {
                    Some(tx) => {
                        let _ = tx.send(found);
                    }
                    None => this.serve_extra_socket(found).await,
                }
            });
        }
    }

    /// Host as the hard side: QUIC is served on the extra socket that the controller reached,
    /// for as long as a connection lives on it.
    async fn serve_extra_socket(&self, found: punch::Opened) {
        let Some(socket) = found.socket else { return };
        let Ok(server) = tls::server_config(&self.identity) else { return };
        let Ok(endpoint) = quinn::Endpoint::new(tls::endpoint_config(), Some(server), socket, Arc::new(quinn::TokioRuntime)) else {
            return;
        };
        if let Ok(Some(incoming)) = tokio::time::timeout(HANDSHAKE_TIME, endpoint.accept()).await {
            netlog!(
                self,
                "incoming QUIC connection on an extra socket from {}",
                incoming.remote_address()
            );
            let _ = self.incoming_tx.send(incoming);
            tokio::time::sleep(HANDSHAKE_TIME).await;
            while endpoint.open_connections() > 0 {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }

    async fn finish(
        &self,
        id: &str,
        host_key: [u8; 32],
        to: SocketAddr,
        extra_socket: Option<std::net::UdpSocket>,
        progress: &impl Fn(Progress),
    ) -> Result<Connected> {
        identity::known_hosts::check(id, &host_key).map_err(|e| anyhow!(e))?;
        progress(Progress::Connecting(to));
        let config = tls::client_config(&self.identity, host_key)?;
        let birthday = extra_socket.is_some();
        let endpoint = match extra_socket {
            Some(s) => Some(quinn::Endpoint::new(
                tls::endpoint_config(),
                None,
                s,
                Arc::new(quinn::TokioRuntime),
            )?),
            None => None,
        };
        let connecting = endpoint
            .as_ref()
            .unwrap_or(&self.endpoint)
            .connect_with(config, to, tls::SERVER_NAME)?;
        let conn = tokio::time::timeout(HANDSHAKE_TIME, connecting)
            .await
            .map_err(|_| anyhow!("O caminho até {to} abriu, mas a conexão segura não completou a tempo."))?
            .map_err(|e| match e {
                quinn::ConnectionError::TransportError(t) if t.to_string().contains("certificate") => anyhow!(
                    "O computador que respondeu não provou ser o dono do ID {}. A conexão foi bloqueada.",
                    identity::format_id(id)
                ),
                other => anyhow!("Falha na conexão segura com {to}: {other}"),
            })?;
        Ok(Connected {
            conn,
            host_key,
            path: PathKind::of(to, birthday),
            endpoint,
        })
    }

    async fn not_found_reason(&self, id: &str) -> String {
        let dht_works = match &self.rendezvous {
            Some(rv) => rv.bootstrapped().await,
            None => false,
        };
        if dht_works {
            format!(
                "Nenhum computador com o ID {} foi encontrado, nem na rede local nem pela internet. Confira o ID e \
                 se o RemoteClaudeDesk está aberto e com internet nele.",
                identity::format_id(id)
            )
        } else {
            format!(
                "O ID {} não está na rede local, e a busca pela internet não está disponível daqui: sem internet, \
                 ou esta rede bloqueia UDP.",
                identity::format_id(id)
            )
        }
    }

    fn no_path_reason(&self, remote: Option<&Record>) -> String {
        let ours = self.nat();
        let Some(remote) = remote else {
            return "O computador foi encontrado na rede local, mas não respondeu. Verifique se o firewall de lá \
                    permite o RemoteClaudeDesk (no Windows, em redes privadas)."
                .into();
        };
        let reason: String = match (ours, remote.nat) {
            (NatKind::Symmetric, NatKind::Symmetric) => {
                "Os dois computadores estão atrás de NAT simétrico, e IPv6 não está disponível nos dois lados: \
                 conexão direta impossível entre essas duas redes. Tente com um dos lados em outra rede (por \
                 exemplo, o 4G do celular)."
                    .into()
            }
            (NatKind::Blocked, _) => "Esta rede bloqueia UDP para a internet, e a conexão direta precisa dele.".into(),
            (_, NatKind::Blocked) => "A rede do outro computador bloqueia UDP para a internet, e a conexão direta precisa dele.".into(),
            _ => "O computador foi encontrado, mas nenhum caminho direto abriu em 30 s. Um firewall pode estar \
                  bloqueando UDP em um dos lados."
                .into(),
        };
        let status = self.status.borrow();
        let their_v6 = remote
            .candidates
            .iter()
            .any(|a| matches!(a.ip(), IpAddr::V6(v6) if is_global_v6(v6)));
        let log = self
            .log
            .path()
            .map(|p| format!("\nLog de rede (compare com o do outro computador): {}", p.display()))
            .unwrap_or_default();
        format!(
            "{reason}\n\nDiagnóstico: este computador: {}; o outro: {}.{log}",
            describe_side(ours, status.public_v4.map(|a| a.ip()), status.ipv6),
            describe_side(remote.nat, remote.public_ip, their_v6),
        )
    }

    /// Asks one STUN server, twice at most, what address our socket has.
    async fn stun(&self, server: SocketAddr) -> Option<SocketAddr> {
        for _ in 0..2 {
            let txid: stun::TransactionId = rand::random();
            let (tx, rx) = oneshot::channel();
            self.stun_waiters.lock().unwrap().insert(txid, tx);
            let _ = self.socket.send_raw(server, &stun::binding_request(&txid)).await;
            let answer = tokio::time::timeout(Duration::from_millis(800), rx).await;
            self.stun_waiters.lock().unwrap().remove(&txid);
            if let Ok(Ok(addr)) = answer {
                return Some(addr);
            }
        }
        None
    }
}

/// One side of a failed attempt, for the error message: what NAT, which public IPv4, IPv6 or not.
fn describe_side(nat: NatKind, public_ip: Option<IpAddr>, ipv6: bool) -> String {
    let ip = public_ip.map_or("IPv4 público desconhecido".to_string(), |ip| format!("IPv4 {ip}"));
    let v6 = if ipv6 { "com IPv6" } else { "sem IPv6" };
    format!("{}, {ip}, {v6}", nat.label())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_hex_nonce(s: &str) -> Option<Nonce> {
    if s.len() != 32 {
        return None;
    }
    let mut nonce = [0u8; 16];
    for (i, byte) in nonce.iter_mut().enumerate() {
        *byte = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(nonce)
}

/// Routes our datagrams: STUN answers to whoever asked, probes get an ack, and both probes
/// and acks tell a waiting attempt that a path is open.
async fn dispatch(inner: Arc<Inner>, mut side: socket::SideRx) {
    // First probe/ack per (sender, kind, nonce) is logged; a punch sends five per second.
    let mut logged: HashSet<(SocketAddr, u8, Nonce)> = HashSet::new();
    while let Some((bytes, from)) = side.recv().await {
        if let Some((txid, mapped)) = stun::parse_binding_response(&bytes) {
            if let Some(tx) = inner.stun_waiters.lock().unwrap().remove(&txid) {
                let _ = tx.send(socket::canonical(mapped));
            }
            continue;
        }
        let Some((kind, nonce)) = wire::decode(&bytes) else { continue };
        if logged.len() > 4096 {
            logged.clear();
        }
        if logged.insert((from, kind, nonce)) {
            let waiting = inner.path_waiters.lock().unwrap().contains_key(&nonce);
            netlog!(
                inner,
                "received {} nonce={} from {from}{}",
                if kind == wire::PROBE { "probe" } else { "ack" },
                netlog::short(&nonce),
                if waiting { " (our attempt)" } else { "" }
            );
        }
        if kind == wire::PROBE {
            let _ = inner.socket.send_raw(from, &wire::encode(wire::ACK, &nonce)).await;
        }
        if let Some(tx) = inner.path_waiters.lock().unwrap().get(&nonce) {
            let _ = tx.send(from);
        }
    }
}

async fn accept_loop(inner: Arc<Inner>) {
    while let Some(incoming) = inner.endpoint.accept().await {
        netlog!(inner, "incoming QUIC connection from {}", incoming.remote_address());
        let _ = inner.incoming_tx.send(incoming);
    }
}

/// Classifies the NAT from STUN answers: `(server, what it saw)`.
fn classify(answers: &[(IpAddr, SocketAddr)], local_ips: &[IpAddr], asked: bool) -> NatKind {
    let Some((_, first)) = answers.first() else {
        return if asked { NatKind::Blocked } else { NatKind::Unknown };
    };
    if local_ips.contains(&first.ip()) {
        return NatKind::Open;
    }
    let servers: HashSet<IpAddr> = answers.iter().map(|(s, _)| *s).collect();
    if servers.len() < 2 {
        return NatKind::Unknown;
    }
    if answers.iter().all(|(_, seen)| seen == first) {
        NatKind::Easy
    } else {
        NatKind::Symmetric
    }
}

/// Addresses the other side should try, best first, at most `rendezvous::MAX_CANDIDATES`.
fn gather_candidates(
    port: u16,
    dual_stack: bool,
    public_v4: Option<SocketAddr>,
    mapping: Option<portmap::Mapping>,
    local_ips: &[IpAddr],
) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    let v6 = local_ips.iter().filter_map(|ip| match ip {
        IpAddr::V6(v6) if dual_stack && is_global_v6(*v6) => Some(SocketAddr::new(*ip, port)),
        _ => None,
    });
    out.extend(v6.take(2));
    out.extend(public_v4);
    if let Some(m) = mapping {
        // NAT-PMP reports only the port: pair it with the address STUN saw.
        let ip = match m.external.ip() {
            IpAddr::V4(v4) if v4.is_unspecified() => public_v4.map(|a| a.ip()),
            IpAddr::V4(v4) if v4.is_private() || is_cgnat(v4) => None,
            other => Some(other),
        };
        out.extend(ip.map(|ip| SocketAddr::new(ip, m.external.port())));
    }
    let lan = local_ips.iter().filter_map(|ip| match ip {
        IpAddr::V4(v4) if v4.is_private() || is_cgnat(*v4) => Some(SocketAddr::new(*ip, port)),
        IpAddr::V6(v6) if dual_stack && is_ula(*v6) => Some(SocketAddr::new(*ip, port)),
        _ => None,
    });
    out.extend(lan.take(3));
    let mut seen = HashSet::new();
    out.retain(|a| seen.insert(*a));
    out.truncate(rendezvous::MAX_CANDIDATES);
    out
}

fn local_ips() -> Vec<IpAddr> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .map(|i| i.ip())
        .collect()
}

/// Runs STUN against the configured servers and updates the NAT kind and candidates.
async fn refresh(inner: &Arc<Inner>) {
    let mut servers: Vec<SocketAddr> = Vec::new();
    for name in &inner.config.stun_servers {
        if let Ok(Ok(addrs)) = tokio::time::timeout(Duration::from_secs(2), tokio::net::lookup_host(name)).await {
            if let Some(a) = addrs.into_iter().find(SocketAddr::is_ipv4) {
                if !servers.iter().any(|s| s.ip() == a.ip()) {
                    servers.push(a);
                }
            }
        }
    }
    let asks = servers
        .iter()
        .take(3)
        .map(|s| async move { inner.stun(*s).await.map(|seen| (s.ip(), seen)) });
    let answers: Vec<(IpAddr, SocketAddr)> = futures_util::future::join_all(asks)
        .await
        .into_iter()
        .flatten()
        .filter(|(_, seen)| seen.is_ipv4())
        .collect();

    let ips = local_ips();
    let nat = classify(&answers, &ips, !inner.config.stun_servers.is_empty());
    let public_v4 = answers.first().map(|(_, seen)| *seen);
    let before = inner.status.borrow().clone();
    inner.status.send_modify(|s| {
        s.nat = nat;
        s.public_v4 = public_v4;
        s.ipv6 = inner.dual_stack && ips.iter().any(|ip| matches!(ip, IpAddr::V6(v6) if is_global_v6(*v6)));
        s.candidates = gather_candidates(inner.port, inner.dual_stack, public_v4, s.mapping, &ips);
        s.refreshed = true;
    });
    let after = inner.status.borrow().clone();
    if !before.refreshed || before.nat != after.nat || before.public_v4 != after.public_v4 || before.candidates != after.candidates {
        netlog!(
            inner,
            "stun servers={servers:?} answers={answers:?} nat={:?} candidates={:?} mapping={:?}",
            after.nat,
            after.candidates,
            after.mapping
        );
    }
}

/// Keeps addresses fresh and, as a host, the DHT record current.
async fn maintain(inner: Arc<Inner>) {
    let mut published: Option<(Instant, Record)> = None;
    loop {
        refresh(&inner).await;
        if inner.config.host {
            if let Some(rv) = &inner.rendezvous {
                let status = inner.status.borrow().clone();
                let record = Record::new(&inner.identity, status.nat, status.public_v4.map(|a| a.ip()), status.candidates);
                let changed = published.as_ref().is_none_or(|(at, last)| {
                    at.elapsed() > REPUBLISH_EVERY
                        || last.candidates != record.candidates
                        || last.nat != record.nat
                        || last.public_ip != record.public_ip
                });
                if changed {
                    if let Ok(value) = record.encode(&inner.identity) {
                        let t = Instant::now();
                        let result = rv.publish(&inner.identity.id, rendezvous::HOST_SALT, value).await;
                        netlog!(
                            inner,
                            "host record published in {:.1}s: {}",
                            t.elapsed().as_secs_f32(),
                            result.as_ref().map_or_else(|e| format!("error {e:#}"), |_| "ok".into())
                        );
                        let ok = result.is_ok();
                        inner.status.send_modify(|s| s.published = ok || s.published);
                        if ok {
                            published = Some((Instant::now(), record));
                        }
                    }
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(REFRESH_EVERY) => {}
            _ = inner.refresh_now.notified() => {}
        }
    }
}

async fn watch_dht(inner: Arc<Inner>) {
    let Some(rv) = inner.rendezvous.clone() else { return };
    loop {
        let ok = rv.bootstrapped().await;
        let state = if ok { DhtState::Ready } else { DhtState::Unreachable };
        if inner.status.borrow().dht != state {
            netlog!(inner, "dht {state:?}");
            inner.status.send_modify(|s| s.dht = state);
            // Freshly online: publish now instead of at the next refresh.
            inner.refresh_now.notify_one();
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

async fn keep_port_mapped(inner: Arc<Inner>) {
    loop {
        let mapping = portmap::map(inner.port).await.ok();
        if inner.status.borrow().mapping != mapping {
            netlog!(inner, "router port mapping {mapping:?}");
            inner.status.send_modify(|s| s.mapping = mapping);
            inner.refresh_now.notify_one();
        }
        let wait = if mapping.is_some() {
            portmap::LEASE / 2
        } else {
            Duration::from_secs(10 * 60)
        };
        tokio::time::sleep(wait).await;
    }
}

/// Host: reads the knock record every few seconds and punches towards each new controller.
async fn watch_knocks(inner: Arc<Inner>) {
    let Some(rv) = inner.rendezvous.clone() else { return };
    let mut seen: HashSet<String> = HashSet::new();
    let mut punches = JoinSet::new();
    loop {
        let t = Instant::now();
        if let Some(knock) = rv.find_knock(&inner.identity.id).await {
            let age = rendezvous::now_secs().abs_diff(knock.time);
            let nonce = knock.nonce.as_deref().and_then(parse_hex_nonce);
            if let (Some(nonce), Some(text)) = (nonce, knock.nonce.clone()) {
                if seen.insert(text) {
                    let fresh = Duration::from_secs(age) < rendezvous::KNOCK_MAX_AGE;
                    netlog!(
                        inner,
                        "knock nonce={} read (lookup {:.1}s, written {age}s ago{}): nat={:?} public_ip={:?} candidates={:?}",
                        netlog::short(&nonce),
                        t.elapsed().as_secs_f32(),
                        if fresh { "" } else { ", too old: ignored" },
                        knock.nat,
                        knock.public_ip,
                        knock.candidates
                    );
                    if fresh {
                        inner.punch_towards(&knock, nonce, &mut punches, None);
                    }
                }
            }
        }
        while punches.try_join_next().is_some() {}
        tokio::time::sleep(KNOCK_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn nat_classification() {
        let local = [ip("192.168.0.5")];
        assert_eq!(classify(&[], &local, true), NatKind::Blocked);
        assert_eq!(classify(&[], &local, false), NatKind::Unknown);
        let easy = [
            (ip("74.125.250.129"), sa("189.40.3.7:5000")),
            (ip("162.159.207.0"), sa("189.40.3.7:5000")),
        ];
        assert_eq!(classify(&easy, &local, true), NatKind::Easy);
        let symmetric = [
            (ip("74.125.250.129"), sa("189.40.3.7:5000")),
            (ip("162.159.207.0"), sa("189.40.3.7:5017")),
        ];
        assert_eq!(classify(&symmetric, &local, true), NatKind::Symmetric);
        assert_eq!(classify(&easy[..1], &local, true), NatKind::Unknown);
        let open = [(ip("74.125.250.129"), sa("192.168.0.5:47800"))];
        assert_eq!(classify(&open, &local, true), NatKind::Open);
    }

    #[test]
    fn candidates_best_first() {
        let ips = [ip("192.168.0.5"), ip("2804:14c:65a1:8000::5"), ip("fe80::1"), ip("100.70.1.2")];
        let mapping = portmap::Mapping {
            protocol: portmap::Protocol::Upnp,
            external: sa("100.70.1.2:47800"),
        };
        let c = gather_candidates(47800, true, Some(sa("189.40.3.7:61000")), Some(mapping), &ips);
        assert_eq!(
            c,
            vec![
                sa("[2804:14c:65a1:8000::5]:47800"),
                sa("189.40.3.7:61000"),
                sa("192.168.0.5:47800"),
                sa("100.70.1.2:47800"),
            ],
            "a mapping on a carrier NAT address is useless from the internet"
        );
        // NAT-PMP: port only, paired with the STUN address.
        let natpmp = portmap::Mapping {
            protocol: portmap::Protocol::NatPmp,
            external: sa("0.0.0.0:47800"),
        };
        let c = gather_candidates(47800, false, Some(sa("189.40.3.7:61000")), Some(natpmp), &ips);
        assert_eq!(c[..2], [sa("189.40.3.7:61000"), sa("189.40.3.7:47800")]);
        assert!(!c.iter().any(|a| a.is_ipv6()), "no IPv6 candidates without a dual-stack socket");
    }

    #[test]
    fn routable_skips_ipv6_we_cannot_reach() {
        // The Starlink host's record, seen from an IPv4-only computer.
        let theirs = [
            sa("[2803:9810:4077:ed10:62be:57b4:1153:2055]:47800"),
            sa("179.238.115.127:13920"),
            sa("[fd00:3265:925d:10:3eca:fc63:c687:c699]:47800"),
            sa("192.168.1.49:47800"),
        ];
        let v4_only: Vec<IpAddr> = vec!["192.168.0.83".parse().unwrap(), "fe80::1".parse().unwrap()];
        assert_eq!(routable(&theirs, &v4_only), vec![theirs[1], theirs[3]]);
        let global: Vec<IpAddr> = vec!["2804:14c::1".parse().unwrap()];
        assert_eq!(routable(&theirs, &global), vec![theirs[0], theirs[1], theirs[3]]);
        let same_site: Vec<IpAddr> = vec!["fd00:3265:925d:20::5".parse().unwrap()];
        assert_eq!(routable(&theirs, &same_site), vec![theirs[1], theirs[2], theirs[3]]);
        let other_site: Vec<IpAddr> = vec!["fd12:3456:789a::5".parse().unwrap()];
        assert_eq!(routable(&theirs, &other_site), vec![theirs[1], theirs[3]]);
    }

    #[test]
    fn path_kinds() {
        assert_eq!(PathKind::of(sa("192.168.0.53:47800"), false), PathKind::Lan);
        assert_eq!(PathKind::of(sa("[::ffff:192.168.0.53]:47800"), false), PathKind::Lan);
        assert_eq!(PathKind::of(sa("[2804:14c::1]:47800"), false), PathKind::Ipv6);
        assert_eq!(PathKind::of(sa("189.40.3.7:47800"), false), PathKind::Ipv4);
        assert_eq!(PathKind::of(sa("189.40.3.7:47800"), true), PathKind::Ipv4Birthday);
    }

    #[test]
    fn nonce_hex_round_trip() {
        let nonce: Nonce = rand::random();
        assert_eq!(parse_hex_nonce(&hex(&nonce)), Some(nonce));
        assert_eq!(parse_hex_nonce("zz"), None);
    }
}
