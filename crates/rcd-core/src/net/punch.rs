//! Opening a direct path through NATs and firewalls.
//!
//! - `probe`: both sides send probes to each other's addresses at the same time. Each probe
//!   leaving a NAT tells it to let the other side's packets in; once both have sent, the
//!   next probe gets through. Works with IPv6, local networks and easy (endpoint-independent)
//!   NATs, carrier NATs included.
//! - The birthday paradox, when one side's NAT is symmetric (a new public port for every
//!   destination, so its address cannot be predicted): the symmetric ("hard") side opens
//!   `HARD_SOCKETS` sockets towards the other side, creating that many open ports on its NAT,
//!   while the easy side sprays probes at random ports of the hard side's IP. With 256 open
//!   ports, 174 random probes find one half the time and 1024 do 98% of the time
//!   (https://tailscale.com/blog/how-nat-traversal-works). At `SPRAY_RATE` that is about one
//!   and five seconds. Two symmetric NATs would need ~170 000 probes per side (~30 minutes),
//!   so that case is never attempted.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use rand::SeedableRng as _;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::socket::{canonical, MuxSocket};
use super::wire::{self, Nonce};

/// How long one attempt keeps punching.
pub const PUNCH_TIME: Duration = Duration::from_secs(20);
const PROBE_INTERVAL: Duration = Duration::from_millis(200);
pub const HARD_SOCKETS: usize = 256;
/// Probes per second while spraying; also what IDS-style rate limits on home routers tolerate.
pub const SPRAY_RATE: u32 = 200;

/// A path that answered: a probe or an ack with our nonce arrived from `from`.
#[derive(Debug)]
pub struct Opened {
    pub from: SocketAddr,
    /// Set when the path was opened by one of the hard side's extra sockets, which QUIC must
    /// then use instead of the main one.
    pub socket: Option<std::net::UdpSocket>,
}

/// Sends probes to every candidate from the main socket until `time` runs out.
pub async fn probe(socket: Arc<MuxSocket>, targets: Vec<SocketAddr>, nonce: Nonce, time: Duration) {
    let packet = wire::encode(wire::PROBE, &nonce);
    let deadline = tokio::time::Instant::now() + time;
    let mut tick = tokio::time::interval(PROBE_INTERVAL);
    while tokio::time::Instant::now() < deadline {
        tick.tick().await;
        for t in &targets {
            let _ = socket.send_raw(*t, &packet).await; // unreachable families are fine
        }
    }
}

/// Picks the next port to spray: half near the hard side's last seen port (carrier NATs often
/// hand out ports from one block per customer, and some allocate sequentially), half anywhere.
pub fn spray_port(seen_port: Option<u16>, rng: &mut impl rand::Rng) -> u16 {
    match seen_port {
        Some(p) if rng.random_bool(0.5) => {
            let offset = rng.random_range(-2048i32..=2048);
            (i32::from(p) + offset).clamp(1024, 65535) as u16
        }
        _ => rng.random_range(1024..=65535),
    }
}

/// Easy side of the birthday paradox: probes to random ports of the hard side's public addresses
/// from the main socket, so our NAT lets in whichever of its ports we hit. Some carriers and VPNs
/// leave through several addresses, one per destination, so each address seen gets its share;
/// with each comes the port it was seen with.
pub async fn spray(socket: Arc<MuxSocket>, targets: Vec<(IpAddr, Option<u16>)>, nonce: Nonce, rate: u32, time: Duration) {
    if targets.is_empty() {
        return;
    }
    let packet = wire::encode(wire::PROBE, &nonce);
    let deadline = tokio::time::Instant::now() + time;
    // Ten probes per tick keeps the timer cheap at hundreds per second.
    let mut tick = tokio::time::interval(Duration::from_secs(10) / rate.max(10));
    let mut rng = rand::rngs::StdRng::from_os_rng();
    while tokio::time::Instant::now() < deadline {
        tick.tick().await;
        for i in 0..10 {
            let (ip, seen_port) = targets[i % targets.len()];
            let port = spray_port(seen_port, &mut rng);
            let _ = socket.send_raw(SocketAddr::new(ip, port), &packet).await;
        }
    }
}

/// Hard side of the birthday paradox: `count` sockets, each probing `target` (which opens one
/// port on our symmetric NAT towards it) and listening. The first socket that hears a probe
/// or ack with our nonce answers it and is returned; the others close.
pub async fn hard_side(target: SocketAddr, nonce: Nonce, count: usize, time: Duration) -> Option<Opened> {
    #[cfg(target_os = "macos")]
    allow_many_sockets();
    let (found_tx, mut found_rx) = mpsc::unbounded_channel::<(UdpSocket, SocketAddr)>();
    let mut set = JoinSet::new();
    for _ in 0..count {
        let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else {
            break;
        };
        let found_tx = found_tx.clone();
        set.spawn(async move {
            let probe = wire::encode(wire::PROBE, &nonce);
            let ack = wire::encode(wire::ACK, &nonce);
            let mut buf = [0u8; 64];
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = tick.tick() => { let _ = socket.send_to(&probe, target).await; }
                    r = socket.recv_from(&mut buf) => {
                        let Ok((n, from)) = r else { continue };
                        if wire::decode(&buf[..n]).is_some_and(|(_, n)| n == nonce) {
                            let _ = socket.send_to(&ack, from).await;
                            let _ = found_tx.send((socket, canonical(from)));
                            return;
                        }
                    }
                }
            }
        });
    }
    drop(found_tx);
    let found = tokio::time::timeout(time, found_rx.recv()).await.ok().flatten();
    set.abort_all();
    let (socket, from) = found?;
    Some(Opened {
        from,
        socket: socket.into_std().ok(),
    })
}

/// macOS gives apps opened from Finder 256 file descriptors, which `HARD_SOCKETS` alone would use
/// up: fewer sockets would open, and nothing else in the app could open a file meanwhile.
#[cfg(target_os = "macos")]
fn allow_many_sockets() {
    #[repr(C)]
    struct RLimit {
        current: u64,
        max: u64,
    }
    extern "C" {
        fn getrlimit(resource: i32, limit: *mut RLimit) -> i32;
        fn setrlimit(resource: i32, limit: *const RLimit) -> i32;
    }
    const RLIMIT_NOFILE: i32 = 8;
    /// The most macOS accepts for a process by default (`OPEN_MAX`).
    const WANTED: u64 = 10_240;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut limit = RLimit { current: 0, max: 0 };
        // Best effort: if it fails, `hard_side` works with the sockets it gets.
        unsafe {
            if getrlimit(RLIMIT_NOFILE, &mut limit) == 0 && limit.current < WANTED {
                limit.current = WANTED.min(limit.max);
                setrlimit(RLIMIT_NOFILE, &limit);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spray_ports_stay_in_range() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        for seen in [None, Some(1030), Some(65530), Some(40000)] {
            for _ in 0..10_000 {
                let p = spray_port(seen, &mut rng);
                assert!(p >= 1024, "{p}");
            }
        }
    }

    /// The birthday paradox for real, on this machine: 256 sockets with ports chosen by the OS
    /// (as unpredictable to the sprayer as a symmetric NAT's), and an easy side spraying random
    /// ports of 127.0.0.1 until it hits one.
    #[tokio::test]
    async fn birthday_paradox_finds_a_port() {
        let (mux, mut side) = MuxSocket::new(super::super::socket::bind(0).unwrap()).unwrap();
        // As in `Node`: the QUIC endpoint is what reads the socket and fills `side`.
        let _endpoint = quinn::Endpoint::new_with_abstract_socket(
            super::super::tls::endpoint_config(),
            None,
            mux.clone(),
            Arc::new(quinn::TokioRuntime),
        )
        .unwrap();
        let easy_port = quinn::AsyncUdpSocket::local_addr(&*mux).unwrap().port();
        let nonce = [42u8; 16];
        let target = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), easy_port);
        let hard = tokio::spawn(hard_side(target, nonce, HARD_SOCKETS, Duration::from_secs(60)));
        // Faster than in real use: loopback drops nothing, and the test should be quick.
        let sprayer = tokio::spawn(spray(
            mux.clone(),
            vec![(Ipv4Addr::LOCALHOST.into(), None)],
            nonce,
            20_000,
            Duration::from_secs(60),
        ));
        let opened = tokio::time::timeout(Duration::from_secs(60), hard).await.expect("in time").unwrap();
        sprayer.abort();
        let opened = opened.expect("a sprayed probe reached one of the hard side's sockets");
        let socket = opened.socket.expect("the winning socket");
        // The easy side gets the ack from the winning socket's port.
        let winner = socket.local_addr().unwrap().port();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (bytes, from) = side.recv().await.unwrap();
                if wire::decode(&bytes) == Some((wire::ACK, nonce)) {
                    assert_eq!(from.port(), winner);
                    break;
                }
            }
        })
        .await
        .expect("the winning socket's ack reached the easy side");
    }
}
