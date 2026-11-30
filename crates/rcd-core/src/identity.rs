//! The device ID shown to the person on the host side ("Seu ID: 482 913 075"). Generated once
//! and kept in the user's config directory, so it survives restarts like an AnyDesk ID.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
struct IdentityFile {
    id: String,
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

/// Loads the device ID, creating it on first use.
pub fn load_or_create_id() -> Result<String> {
    let dir = config_dir()?;
    let path = dir.join("identity.json");
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(file) = serde_json::from_str::<IdentityFile>(&text) {
            if is_valid_id(&file.id) {
                return Ok(file.id);
            }
        }
    }
    let id = generate_id();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    std::fs::write(&path, serde_json::to_string_pretty(&IdentityFile { id: id.clone() })?)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(id)
}

/// Nine digits, never starting with 0, so it reads and dictates like a phone number.
pub fn generate_id() -> String {
    rand::random_range(100_000_000u32..1_000_000_000u32).to_string()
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
            assert!(is_valid_id(&generate_id()));
        }
        assert_eq!(format_id("482913075"), "482 913 075");
        assert_eq!(normalize_id(" 482-913 075 "), "482913075");
        assert!(!is_valid_id("012345678"));
    }
}
