//! The device identity: an Ed25519 key pair, generated once and kept in the user's config
//! directory, and the nine-digit ID shown to people ("Seu ID: 482 913 075"), which is derived
//! from the public key.
//!
//! Deriving the ID from the key is what makes "type the ID, nothing else" safe enough: when a
//! controller finds a key for an ID (on the DHT or the LAN), it checks that the key hashes to
//! that ID, and the QUIC handshake then proves the host holds the matching private key. A
//! nine-digit ID is only ~30 bits, so a determined attacker could grind a key for one ID; the
//! verification code (`verification_code`) shown on both screens catches that, and a known
//! key is pinned after the first session (`known_hosts`).

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use base64::Engine as _;
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Serialize, Deserialize, Debug, Clone)]
struct IdentityFile {
    /// Base64 of the 32-byte Ed25519 secret key. Older versions stored only a random `id`;
    /// such a file gets a key (and therefore a new ID) on first run.
    #[serde(default)]
    secret_key: Option<String>,
}

/// This device's key pair and the ID derived from it.
#[derive(Clone)]
pub struct Identity {
    pub key: SigningKey,
    pub id: String,
}

impl Identity {
    pub fn generate() -> Self {
        Self::from_secret(rand::random())
    }

    pub fn from_secret(secret: [u8; 32]) -> Self {
        let key = SigningKey::from_bytes(&secret);
        let id = id_for_key(&key.verifying_key().to_bytes());
        Self { key, id }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity").field("id", &self.id).finish_non_exhaustive()
    }
}

/// The nine-digit ID of a public key: never starts with 0, so it reads like a phone number.
pub fn id_for_key(public_key: &[u8; 32]) -> String {
    let digest = Sha256::new().chain_update(b"rcd-id-v1").chain_update(public_key).finalize();
    let n = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"));
    (100_000_000 + n % 900_000_000).to_string()
}

/// Six digits both people read aloud before accepting ("482 913"). Each side computes it from
/// the two keys of the connection as it sees them, so a machine in the middle, which has to use
/// its own key towards each side, shows different codes on the two screens.
pub fn verification_code(host_key: &[u8; 32], controller_key: &[u8; 32]) -> String {
    let digest = Sha256::new()
        .chain_update(b"rcd-sas-v1")
        .chain_update(host_key)
        .chain_update(controller_key)
        .finalize();
    let n = u32::from_be_bytes(digest[..4].try_into().expect("4 bytes")) % 1_000_000;
    let s = format!("{n:06}");
    format!("{} {}", &s[..3], &s[3..])
}

/// `RCD_CONFIG_DIR` overrides the platform config directory (tests, or two instances on one
/// machine). Otherwise: macOS `~/Library/Application Support/dev.RemoteClaudeDesk.RemoteClaudeDesk`,
/// Windows `%APPDATA%\RemoteClaudeDesk\RemoteClaudeDesk\config`.
pub fn config_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("RCD_CONFIG_DIR") {
        return Ok(PathBuf::from(dir));
    }
    directories::ProjectDirs::from("dev", "RemoteClaudeDesk", "RemoteClaudeDesk")
        .map(|d| d.config_dir().to_path_buf())
        .context("no home directory to keep the device ID in")
}

/// Loads this device's identity, creating it on first use.
pub fn load_or_create() -> Result<Identity> {
    let dir = config_dir()?;
    let path = dir.join("identity.json");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let secret = serde_json::from_str::<IdentityFile>(&text)
            .ok()
            .and_then(|f| f.secret_key)
            .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
        if let Some(secret) = secret {
            return Ok(Identity::from_secret(secret));
        }
    }
    let identity = Identity::generate();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = IdentityFile {
        secret_key: Some(base64::engine::general_purpose::STANDARD.encode(identity.key.to_bytes())),
    };
    write_private(&path, serde_json::to_string_pretty(&file)?.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
    Ok(identity)
}

/// Writes a file only this user can read (the secret key lives in it).
fn write_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(contents)
}

/// Held while reading or changing the files below, which every connection does.
static HOST_FILES: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_host_files() -> std::sync::MutexGuard<'static, ()> {
    HOST_FILES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Host keys this controller has already had an accepted session with, by ID. Since the ID
/// is derived from the key, a different key for a known ID means someone ground a colliding
/// key: the connection is refused instead of trusted.
pub mod known_hosts {
    use std::collections::BTreeMap;

    use anyhow::Result;
    use base64::Engine as _;

    fn path() -> Result<std::path::PathBuf> {
        Ok(super::config_dir()?.join("known_hosts.json"))
    }

    fn load() -> BTreeMap<String, String> {
        path()
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// `Ok(())` when the key is new for this ID or matches the pinned one.
    pub fn check(id: &str, key: &[u8; 32]) -> Result<(), String> {
        let _lock = super::lock_host_files();
        match load().get(id) {
            Some(pinned) if *pinned != base64::engine::general_purpose::STANDARD.encode(key) => Err(format!(
                "A chave do computador {} não é a mesma da última sessão. Isso indica alguém se passando por ele; \
                 a conexão foi bloqueada.",
                super::format_id(id)
            )),
            _ => Ok(()),
        }
    }

    /// The key of the last accepted session with this ID.
    pub fn pinned(id: &str) -> Option<[u8; 32]> {
        let _lock = super::lock_host_files();
        let key = load().remove(id)?;
        base64::engine::general_purpose::STANDARD.decode(key).ok()?.try_into().ok()
    }

    pub fn remember(id: &str, key: &[u8; 32]) {
        let _lock = super::lock_host_files();
        let mut all = load();
        all.insert(id.to_string(), base64::engine::general_purpose::STANDARD.encode(key));
        if let (Ok(path), Ok(text)) = (path(), serde_json::to_string_pretty(&all)) {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, text);
        }
    }
}

/// Where each host was in the last session, best address first. Tried at once on the next
/// connection, before any search answers; the host still has to prove its pinned key.
pub mod known_addresses {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;

    use anyhow::Result;

    fn path() -> Result<std::path::PathBuf> {
        Ok(super::config_dir()?.join("known_addresses.json"))
    }

    fn load_all() -> BTreeMap<String, Vec<SocketAddr>> {
        path()
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(all: &BTreeMap<String, Vec<SocketAddr>>) {
        if let (Ok(path), Ok(text)) = (path(), serde_json::to_string_pretty(all)) {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, text);
        }
    }

    pub fn load(id: &str) -> Vec<SocketAddr> {
        let _lock = super::lock_host_files();
        load_all().remove(id).unwrap_or_default()
    }

    pub fn remember(id: &str, addresses: &[SocketAddr]) {
        let _lock = super::lock_host_files();
        let mut all = load_all();
        all.insert(id.to_string(), addresses.to_vec());
        save(&all);
    }

    pub fn forget(id: &str) {
        let _lock = super::lock_host_files();
        let mut all = load_all();
        if all.remove(id).is_some() {
            save(&all);
        }
    }
}

/// Recently accessed computers, shown on the home screen for quick reconnect.
pub mod recent_hosts {
    use anyhow::Result;
    use serde::{Deserialize, Serialize};

    const MAX_RECENT: usize = 8;

    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
    pub struct RecentHost {
        pub id: String,
        pub name: String,
        pub os: String,
        pub last_connected: u64,
    }

    fn path() -> Result<std::path::PathBuf> {
        Ok(super::config_dir()?.join("recent_hosts.json"))
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    pub fn load() -> Vec<RecentHost> {
        let mut list: Vec<RecentHost> = path()
            .ok()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        list.sort_by_key(|b| std::cmp::Reverse(b.last_connected));
        list.truncate(MAX_RECENT);
        list
    }

    fn save(list: &[RecentHost]) {
        if let (Ok(path), Ok(text)) = (path(), serde_json::to_string_pretty(list)) {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, text);
        }
    }

    pub fn remember(id: &str, name: &str, os: &str) {
        let id = super::normalize_id(id);
        if !super::is_valid_id(&id) {
            return;
        }
        let mut list = load();
        list.retain(|h| h.id != id);
        list.insert(
            0,
            RecentHost {
                id,
                name: name.to_string(),
                os: os.to_string(),
                last_connected: now_secs(),
            },
        );
        list.truncate(MAX_RECENT);
        save(&list);
    }

    pub fn remove(id: &str) {
        let id = super::normalize_id(id);
        super::known_addresses::forget(&id);
        let mut list = load();
        let before = list.len();
        list.retain(|h| h.id != id);
        if list.len() != before {
            save(&list);
        }
    }
}

pub fn is_valid_id(id: &str) -> bool {
    id.len() == 9 && id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('0')
}

/// "482913075" -> "482 913 075".
pub fn format_id(id: &str) -> String {
    let digits: Vec<char> = id.chars().collect();
    digits.chunks(3).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join(" ")
}

/// Accepts what people type: "482 913 075", "482-913-075".
pub fn normalize_id(input: &str) -> String {
    input.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// Read once: the UI shows it on every frame, and a hostname change mid-run is not worth a
/// system call per frame.
pub fn machine_name() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| gethostname::gethostname().to_string_lossy().trim_end_matches(".local").to_string())
        .clone()
}

pub fn os_name() -> String {
    match std::env::consts::OS {
        "macos" => "macOS".into(),
        "windows" => "Windows".into(),
        "linux" => "Linux".into(),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        for _ in 0..100 {
            let identity = Identity::generate();
            assert!(is_valid_id(&identity.id), "{}", identity.id);
            assert_eq!(id_for_key(&identity.public_key()), identity.id);
        }
        // Same key, same ID, across runs and machines.
        assert_eq!(Identity::from_secret([7; 32]).id, Identity::from_secret([7; 32]).id);
        assert_eq!(format_id("482913075"), "482 913 075");
        assert_eq!(normalize_id(" 482-913 075 "), "482913075");
        assert!(!is_valid_id("012345678"));
    }

    #[test]
    fn verification_code_depends_on_both_keys() {
        let (a, b, c) = ([1; 32], [2; 32], [3; 32]);
        let code = verification_code(&a, &b);
        assert_eq!(code.len(), 7, "{code}");
        assert_eq!(code, verification_code(&a, &b));
        assert_ne!(code, verification_code(&a, &c));
        assert_ne!(code, verification_code(&c, &b));
    }
}
