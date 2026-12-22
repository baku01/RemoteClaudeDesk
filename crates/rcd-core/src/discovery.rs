//! Finding a host by ID on the local network, the fastest of the ways `net` tries: the
//! controller broadcasts `RCD-DISCOVER <id>` over UDP and the host with that ID answers
//! `RCD-HERE <id> <session port> <key>`. The host's address is the source of the answer; the
//! key (base64) must hash to the ID, so a wrong answer is ignored.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::Result;
use base64::Engine as _;
use tokio::net::UdpSocket;

use crate::identity;

const DISCOVER: &str = "RCD-DISCOVER ";
const HERE: &str = "RCD-HERE ";

/// Binds the discovery port so that several copies of the app on one computer can all listen:
/// each gets the broadcasts, and only the one with the ID asked for answers.
fn bind_shared(port: u16) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    Ok(UdpSocket::from_std(socket.into())?)
}

/// Answers discovery for `id` until the task is dropped. `discovery_port` is normally
/// `DISCOVERY_PORT`; tests use another one.
pub async fn respond(id: String, key: [u8; 32], session_port: u16, discovery_port: u16) -> Result<()> {
    let socket = bind_shared(discovery_port)?;
    let answer = format!(
        "{HERE}{id} {session_port} {}",
        base64::engine::general_purpose::STANDARD.encode(key)
    );
    let mut buf = [0u8; 256];
    loop {
        // A broadcast that bounced back as "unreachable" errors on some systems; keep serving.
        let Ok((n, from)) = socket.recv_from(&mut buf).await else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        let Ok(text) = std::str::from_utf8(&buf[..n]) else { continue };
        if text.strip_prefix(DISCOVER).map(str::trim) == Some(id.as_str()) {
            let _ = socket.send_to(answer.as_bytes(), from).await;
        }
    }
}

/// Parses an `RCD-HERE` answer for `id`: the session port and the host's key, if the key
/// really belongs to `id`.
fn parse_here(text: &str, id: &str) -> Option<(u16, [u8; 32])> {
    let mut parts = text.strip_prefix(HERE)?.split_whitespace();
    if parts.next()? != id {
        return None;
    }
    let port = parts.next()?.parse::<u16>().ok()?;
    let key: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(parts.next()?)
        .ok()?
        .try_into()
        .ok()?;
    (identity::id_for_key(&key) == id).then_some((port, key))
}

/// Looks for the host with `id` on every local IPv4 network (and on this machine), for up to
/// `timeout`. Returns its session address and key.
pub async fn discover(id: &str, discovery_port: u16, timeout: Duration) -> Result<Option<(SocketAddr, [u8; 32])>> {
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
    // macOS answers "no route to host" (os error 65) to every send onto the network, while
    // loopback still works, when the app lacks the Local Network permission.
    let mut network_sends_failed_with_no_route = true;
    while tokio::time::Instant::now() < deadline {
        for t in &targets {
            let sent = socket.send_to(query.as_bytes(), t).await; // unreachable networks are fine
            if !t.ip().is_loopback() && !sent.as_ref().is_err_and(|e| e.raw_os_error() == Some(65)) {
                network_sends_failed_with_no_route = false;
            }
        }
        let round = tokio::time::Instant::now() + Duration::from_millis(400);
        while let Ok(received) = tokio::time::timeout_at(round.min(deadline), socket.recv_from(&mut buf)).await {
            // Windows reports an earlier send nobody listened to as an error here: keep listening
            // for the rest of the round instead of flooding the network with new ones.
            let Ok((n, from)) = received else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            };
            let Ok(text) = std::str::from_utf8(&buf[..n]) else { continue };
            if let Some((port, key)) = parse_here(text, id) {
                return Ok(Some((SocketAddr::new(from.ip(), port), key)));
            }
        }
    }
    if cfg!(target_os = "macos") && network_sends_failed_with_no_route {
        anyhow::bail!(LOCAL_NETWORK_BLOCKED);
    }
    Ok(None)
}

/// What to do when macOS blocks the local network for this app.
pub const LOCAL_NETWORK_BLOCKED: &str = "O macOS está bloqueando a rede local para o RemoteClaudeDesk. Abra Ajustes do \
     Sistema → Privacidade e Segurança → Rede Local, ative o RemoteClaudeDesk e tente de novo.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    #[test]
    fn answers_must_carry_the_ids_key() {
        let host = Identity::generate();
        let key = base64::engine::general_purpose::STANDARD.encode(host.public_key());
        let good = format!("{HERE}{} 47800 {key}", host.id);
        assert_eq!(parse_here(&good, &host.id), Some((47800, host.public_key())));

        let other = Identity::generate();
        let wrong_key = base64::engine::general_purpose::STANDARD.encode(other.public_key());
        assert_eq!(parse_here(&format!("{HERE}{} 47800 {wrong_key}", host.id), &host.id), None);
        assert_eq!(parse_here(&format!("{HERE}{} 47800", host.id), &host.id), None);
    }
}
