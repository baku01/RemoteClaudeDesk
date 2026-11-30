//! Finding a host by ID on the local network, without a relay: the controller broadcasts
//! `RCD-DISCOVER <id>` over UDP and the host with that ID answers `RCD-HERE <id> <tcp port>`.
//! The host's address is the source of the answer. Outside the LAN (or where broadcast is
//! blocked), the controller types the address instead.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::Result;
use tokio::net::UdpSocket;

const DISCOVER: &str = "RCD-DISCOVER ";
const HERE: &str = "RCD-HERE ";

/// Answers discovery for `id` until the task is dropped. `discovery_port` is normally
/// `DISCOVERY_PORT`; tests use another one.
pub async fn respond(id: String, tcp_port: u16, discovery_port: u16) -> Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, discovery_port)).await?;
    let mut buf = [0u8; 256];
    loop {
        let (n, from) = socket.recv_from(&mut buf).await?;
        let Ok(text) = std::str::from_utf8(&buf[..n]) else { continue };
        if text.strip_prefix(DISCOVER).map(str::trim) == Some(id.as_str()) {
            let _ = socket.send_to(format!("{HERE}{id} {tcp_port}").as_bytes(), from).await;
        }
    }
}

/// Looks for the host with `id` on every local IPv4 network (and on this machine), for up to
/// `timeout`.
pub async fn discover(id: &str, discovery_port: u16, timeout: Duration) -> Result<Option<SocketAddr>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    let mut targets: Vec<SocketAddr> = vec![
        (Ipv4Addr::LOCALHOST, discovery_port).into(),
        (Ipv4Addr::BROADCAST, discovery_port).into(),
    ];
    // Subnet-directed broadcasts: macOS often refuses 255.255.255.255 on multi-homed machines.
    for iface in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v4) = iface.addr {
            if let Some(b) = v4.broadcast {
                targets.push((b, discovery_port).into());
            }
        }
    }

    let query = format!("{DISCOVER}{id}");
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 256];
    while tokio::time::Instant::now() < deadline {
        for t in &targets {
            let _ = socket.send_to(query.as_bytes(), t).await; // unreachable networks are fine
        }
        let round = tokio::time::Instant::now() + Duration::from_millis(400);
        while let Ok(Ok((n, from))) = tokio::time::timeout_at(round.min(deadline), socket.recv_from(&mut buf)).await {
            let Ok(text) = std::str::from_utf8(&buf[..n]) else { continue };
            let mut parts = text.strip_prefix(HERE).unwrap_or("").split_whitespace();
            if parts.next() == Some(id) {
                if let Some(port) = parts.next().and_then(|p| p.parse::<u16>().ok()) {
                    return Ok(Some(SocketAddr::new(from.ip(), port)));
                }
            }
        }
    }
    Ok(None)
}

/// The host's IPv4 addresses that others can type when discovery does not reach it.
pub fn local_addresses() -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .map(|i| i.ip())
        .filter(|ip| ip.is_ipv4())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// "192.168.0.10", "192.168.0.10:5000" or "host.local" -> socket address (port defaults to
/// `DEFAULT_PORT`).
pub async fn resolve_address(input: &str) -> Result<SocketAddr> {
    let input = input.trim();
    let with_port = if input.parse::<SocketAddr>().is_ok() || input.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
        input.to_string()
    } else {
        format!("{input}:{}", crate::protocol::DEFAULT_PORT)
    };
    let mut addrs = tokio::net::lookup_host(with_port.as_str()).await?;
    addrs.next().ok_or_else(|| anyhow::anyhow!("could not resolve {input}"))
}
