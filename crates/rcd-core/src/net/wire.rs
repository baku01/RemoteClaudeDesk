//! Probe packets that open NAT and firewall paths before QUIC runs over them.
//!
//! Layout: `0x3A 'R' 'C' 'D' kind nonce[16]`. The first byte has its two high bits clear, so it
//! can never be a QUIC packet (QUIC always sets 0x40, and we turn off fixed-bit greasing), and
//! `kind` is never 0x21, so bytes 4..8 never hold the STUN magic cookie.

pub const PROBE: u8 = 1;
pub const ACK: u8 = 2;
const MAGIC: [u8; 4] = [0x3A, b'R', b'C', b'D'];
pub const LEN: usize = 21;

pub type Nonce = [u8; 16];

pub fn encode(kind: u8, nonce: &Nonce) -> [u8; LEN] {
    let mut packet = [0u8; LEN];
    packet[..4].copy_from_slice(&MAGIC);
    packet[4] = kind;
    packet[5..].copy_from_slice(nonce);
    packet
}

pub fn decode(packet: &[u8]) -> Option<(u8, Nonce)> {
    if packet.len() != LEN || packet[..4] != MAGIC || !matches!(packet[4], PROBE | ACK) {
        return None;
    }
    Some((packet[4], packet[5..].try_into().ok()?))
}

/// Datagrams that are ours (STUN or probes) rather than QUIC.
pub fn is_side_channel(packet: &[u8]) -> bool {
    packet.first().is_some_and(|b| b & 0xC0 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_separation() {
        let nonce = [5u8; 16];
        let probe = encode(PROBE, &nonce);
        assert_eq!(decode(&probe), Some((PROBE, nonce)));
        assert!(is_side_channel(&probe));
        assert!(!super::super::stun::is_stun(&probe));
        assert!(decode(&probe[..20]).is_none());
        // QUIC long and short headers both set the fixed bit.
        assert!(!is_side_channel(&[0xc0, 1, 2]));
        assert!(!is_side_channel(&[0x40, 1, 2]));
    }
}
