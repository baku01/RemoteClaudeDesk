//! The meeting point: BitTorrent's Mainline DHT, millions of computers owned by nobody in
//! particular. Only a few hundred bytes of addresses go through it; sessions never do.
//!
//! Records are BEP 44 mutable items under a key pair derived from the ID, so anyone who knows
//! the ID can find (and write) them:
//! - salt `host`: the host's addresses, written by the host every few minutes.
//! - salt `knock`: "I want to connect, here are my addresses", written by a controller; the
//!   host reads it every few seconds and starts punching towards those addresses.
//!
//! Because the DHT key is public, each record is also signed by the writer's identity key,
//! and a host record only counts if that key hashes to the ID. A forged record is ignored;
//! the worst a stranger can do is overwrite a record (a denial of service for that ID).

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _, Result};
use base64::Engine as _;
use ed25519_dalek::{Signature, Signer as _, SigningKey, Verifier as _, VerifyingKey};
use futures_util::StreamExt as _;
use mainline::async_dht::AsyncDht;
use mainline::MutableItem;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::NatKind;
use crate::identity::{self, Identity};

pub const HOST_SALT: &[u8] = b"host";
pub const KNOCK_SALT: &[u8] = b"knock";
/// BEP 44 limit on a stored value.
const MAX_VALUE: usize = 1000;
/// At most this many addresses per record, to stay under `MAX_VALUE`.
pub const MAX_CANDIDATES: usize = 8;
/// A knock older than this is ignored, generous enough for clocks that are a bit off.
pub const KNOCK_MAX_AGE: Duration = Duration::from_secs(600);

/// How long after the first valid host record `find_host` waits for a newer one.
const SETTLE_TIME: Duration = Duration::from_millis(600);

/// The publicly derivable DHT key for an ID.
pub fn rendezvous_key(id: &str) -> SigningKey {
    let seed: [u8; 32] = Sha256::new().chain_update(b"rcd-rendezvous-v1").chain_update(id).finalize().into();
    SigningKey::from_bytes(&seed)
}

/// What a host or a controller tells the other through the DHT.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Record {
    /// Base64 of the writer's identity key.
    pub key: String,
    pub nat: NatKind,
    /// Public IPv4 as seen by STUN, needed by the other side to spray ports at a symmetric NAT.
    pub public_ip: Option<IpAddr>,
    pub candidates: Vec<SocketAddr>,
    /// Identifies one connection attempt (knocks only).
    #[serde(default)]
    pub nonce: Option<String>,
    /// Unix time in seconds.
    pub time: u64,
}

#[derive(Serialize, Deserialize)]
struct Signed {
    /// The `Record` as JSON, exactly as signed.
    body: String,
    sig: String,
}

impl Record {
    pub fn new(identity: &Identity, nat: NatKind, public_ip: Option<IpAddr>, mut candidates: Vec<SocketAddr>) -> Self {
        candidates.truncate(MAX_CANDIDATES);
        Self {
            key: base64::engine::general_purpose::STANDARD.encode(identity.public_key()),
            nat,
            public_ip,
            candidates,
            nonce: None,
            time: now_secs(),
        }
    }

    pub fn public_key(&self) -> Option<[u8; 32]> {
        base64::engine::general_purpose::STANDARD.decode(&self.key).ok()?.try_into().ok()
    }

    /// Whether `other` leads to the same places, whenever each was written.
    pub fn same_addresses(&self, other: &Self) -> bool {
        self.nat == other.nat && self.public_ip == other.public_ip && self.candidates == other.candidates
    }

    /// Signed by `identity`, ready to store.
    pub fn encode(&self, identity: &Identity) -> Result<Vec<u8>> {
        let body = serde_json::to_string(self)?;
        let sig = identity.key.sign(body.as_bytes());
        let bytes = serde_json::to_vec(&Signed {
            body,
            sig: base64::engine::general_purpose::STANDARD.encode(sig.to_bytes()),
        })?;
        if bytes.len() > MAX_VALUE {
            bail!("record too large for the DHT ({} bytes)", bytes.len());
        }
        Ok(bytes)
    }

    /// Checks the writer's signature; the caller decides whether that writer is acceptable.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let signed: Signed = serde_json::from_slice(bytes).ok()?;
        let record: Record = serde_json::from_str(&signed.body).ok()?;
        let key = VerifyingKey::from_bytes(&record.public_key()?).ok()?;
        let sig: [u8; 64] = base64::engine::general_purpose::STANDARD
            .decode(&signed.sig)
            .ok()?
            .try_into()
            .ok()?;
        key.verify(signed.body.as_bytes(), &Signature::from_bytes(&sig)).ok()?;
        Some(record)
    }

    /// A host record for `id`: signed by a key that hashes to `id`.
    pub fn decode_host(bytes: &[u8], id: &str) -> Option<Self> {
        Self::decode(bytes).filter(|r| r.public_key().is_some_and(|k| identity::id_for_key(&k) == id))
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// BEP 44 sequence numbers only need to grow; milliseconds do, even across restarts.
fn next_seq() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(1)
}

/// The DHT client. Starting it bootstraps in the background.
#[derive(Clone)]
pub struct Rendezvous {
    dht: AsyncDht,
}

impl Rendezvous {
    /// `bootstrap` overrides the public bootstrap nodes (tests use a local testnet).
    ///
    /// Always an ephemeral port. Without one, mainline first tries 0.0.0.0:6881, and Windows lets
    /// that wildcard bind succeed next to another socket's 127.0.0.1:6881 (a testnet node, a
    /// BitTorrent client): the more specific socket then gets every reply sent to us, and this
    /// client never hears the DHT.
    pub fn start(bootstrap: Option<&[String]>) -> Result<Self> {
        let mut builder = mainline::Dht::builder();
        builder.port(0);
        if let Some(nodes) = bootstrap {
            builder.bootstrap(nodes);
        }
        let dht = builder.build().context("starting the DHT client")?.as_async();
        Ok(Self { dht })
    }

    /// Whether the DHT answers. Bounded: on a network that drops UDP silently the underlying
    /// lookup can take very long, and callers only want a yes or no.
    pub async fn bootstrapped(&self) -> bool {
        tokio::time::timeout(Duration::from_secs(15), self.dht.bootstrapped())
            .await
            .unwrap_or(false)
    }

    pub async fn publish(&self, id: &str, salt: &[u8], value: Vec<u8>) -> Result<()> {
        let item = MutableItem::new(rendezvous_key(id), &value, next_seq(), Some(salt));
        self.dht.put_mutable(item, None).await.map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }

    /// Hands `each` every item the DHT returns, as it arrives, with its sequence number.
    async fn scan(&self, id: &str, salt: &[u8], mut each: impl FnMut(i64, &[u8])) {
        let key = rendezvous_key(id).verifying_key().to_bytes();
        let mut items = self.dht.get_mutable(&key, Some(salt), None);
        while let Some(item) = items.next().await {
            each(item.seq(), item.value());
        }
    }

    /// Finds the host's record without waiting for the whole lookup, which takes seconds longer
    /// than its first answers: `found` gets the newest record seen `SETTLE_TIME` after the first
    /// one, and again only if a newer one with other addresses turns up. A forged item with a
    /// higher sequence number does not hide a genuine one. Returns whether there was any.
    pub async fn find_host(&self, id: &str, mut found: impl FnMut(Record)) -> bool {
        let key = rendezvous_key(id).verifying_key().to_bytes();
        let mut items = self.dht.get_mutable(&key, Some(HOST_SALT), None);
        let mut best: Option<(i64, Record)> = None;
        let mut settled = None;
        let mut reported = false;
        loop {
            let next = match settled {
                Some(at) if !reported => tokio::time::timeout_at(at, items.next()).await,
                _ => Ok(items.next().await),
            };
            match next {
                Ok(Some(item)) => {
                    if best.as_ref().is_some_and(|(seq, _)| *seq >= item.seq()) {
                        continue;
                    }
                    let Some(record) = Record::decode_host(item.value(), id) else {
                        continue;
                    };
                    let moved = best.as_ref().is_none_or(|(_, b)| !b.same_addresses(&record));
                    if reported && moved {
                        found(record.clone());
                    }
                    best = Some((item.seq(), record));
                    settled.get_or_insert_with(|| tokio::time::Instant::now() + SETTLE_TIME);
                }
                Ok(None) => {
                    let any = best.is_some();
                    if let (Some((_, record)), false) = (best, reported) {
                        found(record);
                    }
                    return any;
                }
                Err(_) => {
                    reported = true;
                    if let Some((_, record)) = &best {
                        found(record.clone());
                    }
                }
            }
        }
    }

    /// Every valid knock on the DHT for `id`, as it arrives, old ones included.
    pub async fn knocks(&self, id: &str, mut each: impl FnMut(Record)) {
        self.scan(id, KNOCK_SALT, |_, bytes| {
            if let Some(record) = Record::decode(bytes) {
                each(record);
            }
        })
        .await;
    }

    /// The newest valid knock for `id`.
    pub async fn find_knock(&self, id: &str) -> Option<Record> {
        let mut best: Option<(i64, Record)> = None;
        self.scan(id, KNOCK_SALT, |seq, bytes| {
            if best.as_ref().is_none_or(|(newest, _)| seq > *newest) {
                if let Some(record) = Record::decode(bytes) {
                    best = Some((seq, record));
                }
            }
        })
        .await;
        best.map(|(_, r)| r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(identity: &Identity) -> Record {
        let candidates = vec![
            "[2804:14c:65a1:8000:1234:5678:9abc:def0]:47800".parse().unwrap(),
            "189.40.103.217:61234".parse().unwrap(),
            "100.64.12.34:47800".parse().unwrap(),
            "192.168.0.187:47800".parse().unwrap(),
            "[fd00::1234:5678:9abc:def0]:47800".parse().unwrap(),
            "10.0.0.5:47800".parse().unwrap(),
            "172.16.0.5:47800".parse().unwrap(),
            "[2804:14c:65a1:8000::1]:47800".parse().unwrap(),
            "1.1.1.1:1".parse().unwrap(),
        ];
        let mut r = Record::new(identity, NatKind::Easy, Some("189.40.103.217".parse().unwrap()), candidates);
        r.nonce = Some("00112233445566778899aabbccddeeff".into());
        r
    }

    #[test]
    fn signed_records_fit_and_verify() {
        let host = Identity::generate();
        let r = record(&host);
        assert_eq!(r.candidates.len(), MAX_CANDIDATES);
        let bytes = r.encode(&host).unwrap();
        assert!(bytes.len() <= MAX_VALUE, "{} bytes", bytes.len());
        assert_eq!(Record::decode(&bytes), Some(r.clone()));
        assert_eq!(Record::decode_host(&bytes, &host.id), Some(r));
    }

    #[test]
    fn forged_records_are_ignored() {
        let host = Identity::generate();
        let attacker = Identity::generate();

        // Signed by someone whose key does not hash to the ID.
        let forged = record(&attacker).encode(&attacker).unwrap();
        assert!(Record::decode(&forged).is_some());
        assert!(Record::decode_host(&forged, &host.id).is_none());

        // Claims the host's key, but the attacker signed it.
        let mut claim = record(&attacker);
        claim.key = base64::engine::general_purpose::STANDARD.encode(host.public_key());
        assert!(Record::decode(&claim.encode(&attacker).unwrap()).is_none());

        // Genuine, then altered on the way.
        let genuine = String::from_utf8(record(&host).encode(&host).unwrap()).unwrap();
        let altered = genuine.replace("189.40.103.217:61234", "6.6.6.6:61234");
        assert_ne!(genuine, altered);
        assert!(Record::decode(altered.as_bytes()).is_none());
    }

    #[test]
    fn rendezvous_key_is_per_id() {
        assert_eq!(rendezvous_key("482913075").to_bytes(), rendezvous_key("482913075").to_bytes());
        assert_ne!(rendezvous_key("482913075").to_bytes(), rendezvous_key("482913076").to_bytes());
    }
}
