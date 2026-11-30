//! The smallest useful part of STUN (RFC 5389): a Binding request, and reading the address the
//! server saw it come from. Public STUN servers only report addresses; they never carry
//! session traffic.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const MAGIC_COOKIE: u32 = 0x2112_A442;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
/// Pre-RFC 5389 servers used this code for XOR-MAPPED-ADDRESS.
const ATTR_XOR_MAPPED_ADDRESS_OLD: u16 = 0x8020;

/// Servers run by different companies, so two of them almost always have different IPs, which
/// is what telling an easy NAT from a symmetric one needs.
pub const PUBLIC_SERVERS: [&str; 4] = [
    "stun.l.google.com:19302",
    "stun.cloudflare.com:3478",
    "stun1.l.google.com:19302",
    "global.stun.twilio.com:3478",
];

pub type TransactionId = [u8; 12];

pub fn binding_request(txid: &TransactionId) -> [u8; 20] {
    let mut msg = [0u8; 20];
    msg[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    // Message length (attributes only) stays 0.
    msg[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
    msg[8..20].copy_from_slice(txid);
    msg
}

/// Whether a datagram is a STUN message (first two bits zero, magic cookie in place).
pub fn is_stun(packet: &[u8]) -> bool {
    packet.len() >= 20 && packet[0] & 0xC0 == 0 && packet[4..8] == MAGIC_COOKIE.to_be_bytes()
}

/// The transaction ID and mapped address of a Binding success response.
pub fn parse_binding_response(packet: &[u8]) -> Option<(TransactionId, SocketAddr)> {
    if !is_stun(packet) || u16::from_be_bytes([packet[0], packet[1]]) != BINDING_SUCCESS {
        return None;
    }
    let len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    let body = packet.get(20..20 + len)?;
    let txid: TransactionId = packet[8..20].try_into().ok()?;

    let mut plain = None;
    let mut rest = body;
    while rest.len() >= 4 {
        let kind = u16::from_be_bytes([rest[0], rest[1]]);
        let alen = u16::from_be_bytes([rest[2], rest[3]]) as usize;
        let value = rest.get(4..4 + alen)?;
        match kind {
            ATTR_XOR_MAPPED_ADDRESS | ATTR_XOR_MAPPED_ADDRESS_OLD => {
                if let Some(addr) = decode_address(value, Some(&txid)) {
                    return Some((txid, addr));
                }
            }
            ATTR_MAPPED_ADDRESS => plain = decode_address(value, None),
            _ => {}
        }
        // Attributes are padded to four bytes.
        rest = rest.get(4 + alen.div_ceil(4) * 4..).unwrap_or(&[]);
    }
    plain.map(|addr| (txid, addr))
}

fn decode_address(value: &[u8], xor_with: Option<&TransactionId>) -> Option<SocketAddr> {
    let family = *value.get(1)?;
    let mut port = u16::from_be_bytes([*value.get(2)?, *value.get(3)?]);
    let cookie = MAGIC_COOKIE.to_be_bytes();
    if xor_with.is_some() {
        port ^= (MAGIC_COOKIE >> 16) as u16;
    }
    let ip = match family {
        0x01 => {
            let mut b: [u8; 4] = value.get(4..8)?.try_into().ok()?;
            if xor_with.is_some() {
                b.iter_mut().zip(cookie).for_each(|(x, k)| *x ^= k);
            }
            IpAddr::V4(Ipv4Addr::from(b))
        }
        0x02 => {
            let mut b: [u8; 16] = value.get(4..20)?.try_into().ok()?;
            if let Some(txid) = xor_with {
                let key: Vec<u8> = cookie.iter().chain(txid.iter()).copied().collect();
                b.iter_mut().zip(key).for_each(|(x, k)| *x ^= k);
            }
            IpAddr::V6(Ipv6Addr::from(b))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// A Binding success response, for the tests' stand-in STUN server.
pub fn binding_response(txid: &TransactionId, mapped: SocketAddr) -> Vec<u8> {
    let cookie = MAGIC_COOKIE.to_be_bytes();
    let mut value = vec![0u8];
    let port = mapped.port() ^ (MAGIC_COOKIE >> 16) as u16;
    match mapped.ip() {
        IpAddr::V4(ip) => {
            value.push(0x01);
            value.extend_from_slice(&port.to_be_bytes());
            value.extend(ip.octets().iter().zip(cookie).map(|(x, k)| x ^ k));
        }
        IpAddr::V6(ip) => {
            value.push(0x02);
            value.extend_from_slice(&port.to_be_bytes());
            let key: Vec<u8> = cookie.iter().chain(txid.iter()).copied().collect();
            value.extend(ip.octets().iter().zip(key).map(|(x, k)| x ^ k));
        }
    }
    let mut msg = Vec::with_capacity(24 + value.len());
    msg.extend_from_slice(&BINDING_SUCCESS.to_be_bytes());
    msg.extend_from_slice(&((4 + value.len()) as u16).to_be_bytes());
    msg.extend_from_slice(&cookie);
    msg.extend_from_slice(txid);
    msg.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    msg.extend_from_slice(&(value.len() as u16).to_be_bytes());
    msg.extend_from_slice(&value);
    msg
}

/// The transaction ID of a Binding request, for the tests' stand-in STUN server.
pub fn parse_binding_request(packet: &[u8]) -> Option<TransactionId> {
    (is_stun(packet) && u16::from_be_bytes([packet[0], packet[1]]) == BINDING_REQUEST)
        .then(|| packet[8..20].try_into().ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_v4_and_v6() {
        let txid = [9u8; 12];
        let request = binding_request(&txid);
        assert!(is_stun(&request));
        assert_eq!(parse_binding_request(&request), Some(txid));
        for mapped in ["189.40.3.7:61234", "[2804:14c:65a1::1f]:47800"] {
            let mapped: SocketAddr = mapped.parse().unwrap();
            let response = binding_response(&txid, mapped);
            assert_eq!(parse_binding_response(&response), Some((txid, mapped)));
        }
    }

    /// A response written out byte by byte from RFC 5389 section 15.2, not by our encoder
    /// (XOR-MAPPED-ADDRESS 203.0.113.9:50000).
    #[test]
    fn parses_real_server_layout() {
        let txid = [0x11u8; 12];
        let mut packet = vec![0x01, 0x01, 0x00, 0x0c, 0x21, 0x12, 0xa4, 0x42];
        packet.extend_from_slice(&txid);
        // XOR-MAPPED-ADDRESS, length 8, family 1, port 50000 ^ 0x2112, ip ^ cookie.
        let port = 50000u16 ^ 0x2112;
        packet.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        packet.extend_from_slice(&port.to_be_bytes());
        packet.extend([203u8, 0, 113, 9].iter().zip(MAGIC_COOKIE.to_be_bytes()).map(|(x, k)| x ^ k));
        assert_eq!(parse_binding_response(&packet), Some((txid, "203.0.113.9:50000".parse().unwrap())));
    }

    #[test]
    fn rejects_quic_and_garbage() {
        // A QUIC long header always has 0x40 set.
        assert!(!is_stun(&[0xc3; 40]));
        assert!(parse_binding_response(&[0u8; 19]).is_none());
        let mut truncated = binding_response(&[1; 12], "1.2.3.4:5".parse().unwrap());
        truncated.truncate(26);
        assert!(parse_binding_response(&truncated).is_none());
    }
}
