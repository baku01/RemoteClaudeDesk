//! The paths an attempt has found, and when each gets its QUIC handshake.
//!
//! Hearing from an address is not proof that it works. An ack answers a probe of ours, so packets
//! go both ways. A probe from the host only shows that its packets reach us; ours may still be
//! lost (a firewall or VPN on the way that lets only one direction through), so it waits a
//! little for a better path. Handshakes overlap instead of following one another: one that is
//! getting nowhere takes seconds to time out, and the next path must not wait for that.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::time::Instant;

use super::punch::Opened;

/// The head start of paths that work both ways over one only heard from.
const UNVERIFIED_WAIT: Duration = Duration::from_secs(1);
/// The time a handshake has to itself before the next path's starts too.
const STAGGER: Duration = Duration::from_millis(700);

/// One of an attempt's packets arrived from `from`.
#[derive(Debug, Clone, Copy)]
pub struct Heard {
    pub from: SocketAddr,
    /// It was an ack: our packets get there too.
    pub verified: bool,
}

#[derive(Default)]
pub struct Paths {
    /// Paths to try, and from when on.
    waiting: Vec<(Opened, Instant)>,
    trying: HashSet<SocketAddr>,
    last_start: Option<Instant>,
}

impl Paths {
    /// Whether nothing is waiting for its handshake.
    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    pub fn heard(&mut self, heard: Heard, now: Instant) {
        if self.trying.contains(&heard.from) {
            return;
        }
        let ready_at = if heard.verified { now } else { now + UNVERIFIED_WAIT };
        let known = self.waiting.iter_mut().find(|(p, _)| p.from == heard.from && p.socket.is_none());
        match known {
            Some((_, at)) => *at = ready_at.min(*at),
            None => self.waiting.push((
                Opened {
                    from: heard.from,
                    socket: None,
                },
                ready_at,
            )),
        }
    }

    /// A path found by an extra socket.
    pub fn opened(&mut self, path: Opened, now: Instant) {
        self.waiting.push((path, now));
    }

    /// When `start` should be called next.
    pub fn next_start(&self) -> Option<Instant> {
        let ready = self.waiting.iter().map(|(_, at)| *at).min()?;
        Some(match self.last_start {
            Some(last) if !self.trying.is_empty() => ready.max(last + STAGGER),
            _ => ready,
        })
    }

    /// Takes the path whose turn it is.
    pub fn start(&mut self, now: Instant) -> Option<Opened> {
        let next = (0..self.waiting.len()).min_by_key(|i| self.waiting[*i].1)?;
        let (path, _) = self.waiting.remove(next);
        self.trying.insert(path.from);
        self.last_start = Some(now);
        Some(path)
    }

    /// The handshake with `to` failed; if it is heard from again, it gets another try.
    pub fn failed(&mut self, to: SocketAddr) {
        self.trying.remove(&to);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(addr: &str, verified: bool) -> Heard {
        Heard {
            from: addr.parse().unwrap(),
            verified,
        }
    }

    #[test]
    fn a_path_that_works_both_ways_goes_first() {
        let now = Instant::now();
        let mut paths = Paths::default();
        assert!(paths.next_start().is_none());
        paths.heard(heard("192.168.0.24:47800", false), now);
        assert_eq!(paths.next_start(), Some(now + UNVERIFIED_WAIT));
        paths.heard(heard("170.0.26.233:47800", true), now);
        assert_eq!(paths.next_start(), Some(now));
        assert_eq!(paths.start(now).unwrap().from, "170.0.26.233:47800".parse().unwrap());
        // The other one is still tried, if the first takes long.
        assert_eq!(paths.next_start(), Some(now + UNVERIFIED_WAIT));
    }

    #[test]
    fn an_ack_ends_the_wait_and_repeats_change_nothing() {
        let now = Instant::now();
        let later = now + Duration::from_millis(200);
        let mut paths = Paths::default();
        paths.heard(heard("192.168.0.24:47800", false), now);
        paths.heard(heard("192.168.0.24:47800", false), later);
        assert_eq!(paths.next_start(), Some(now + UNVERIFIED_WAIT));
        paths.heard(heard("192.168.0.24:47800", true), later);
        assert_eq!(paths.next_start(), Some(later));
        assert!(paths.start(later).is_some());
        assert!(paths.is_empty());
        // Being tried: more packets from it do not queue it again, a failure lets them.
        paths.heard(heard("192.168.0.24:47800", true), later);
        assert!(paths.is_empty());
        paths.failed("192.168.0.24:47800".parse().unwrap());
        paths.heard(heard("192.168.0.24:47800", true), later);
        assert!(!paths.is_empty());
    }

    #[test]
    fn a_stuck_handshake_does_not_hold_the_next_path() {
        let now = Instant::now();
        let mut paths = Paths::default();
        paths.heard(heard("192.168.0.24:47800", true), now);
        paths.start(now);
        paths.heard(heard("170.0.26.233:47800", true), now);
        assert_eq!(paths.next_start(), Some(now + STAGGER));
        paths.failed("192.168.0.24:47800".parse().unwrap());
        assert_eq!(paths.next_start(), Some(now), "nothing in the way any more");
    }
}
