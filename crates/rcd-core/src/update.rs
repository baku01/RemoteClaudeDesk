//! Self-update from this repository's GitHub Releases.
//!
//! Every release (see `.github/workflows/ci.yml`) carries, per platform, the bare
//! executable `remote-claude-desk-<target triple>[.exe]` and its `.sha256`. The app asks the
//! GitHub API for the latest release, and when its version is newer than the running one it
//! downloads that executable, checks the SHA-256, and swaps it for the running one
//! (`self_replace` handles Windows, where a running .exe cannot simply be overwritten). The
//! new version starts on the next launch, or right away through `restart`.

use std::path::PathBuf;

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Deserialize;

/// The release this binary was built as. CI numbers each release from the previous tag and
/// passes it in `RCD_VERSION`; local builds report the workspace version.
pub const CURRENT_VERSION: &str = match option_env!("RCD_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};
/// Set by the build script from the compiler's target, e.g. `aarch64-apple-darwin`.
pub const TARGET: &str = env!("RCD_TARGET");

/// `owner/name` of the repository whose releases are followed. Release builds get it from
/// CI (`RCD_UPDATE_REPO`), so a fork updates from itself.
pub fn repository() -> &'static str {
    option_env!("RCD_UPDATE_REPO")
        .filter(|r| !r.is_empty())
        .unwrap_or("baku01/RemoteClaudeDesk")
}

/// The release asset this build updates from.
pub fn asset_name() -> String {
    format!("remote-claude-desk-{TARGET}{}", std::env::consts::EXE_SUFFIX)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub page: String,
    binary_url: String,
    checksum_url: String,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
}

/// `1.2.10` > `1.2.9`; a leading `v` and any `-pre`/`+build` suffix are ignored.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>());
    let major = parts.next()?.ok()?;
    let minor = parts.next().unwrap_or(Ok(0)).ok()?;
    let patch = parts.next().unwrap_or(Ok(0)).ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(format!("RemoteClaudeDesk/{CURRENT_VERSION}"))
        .timeout(std::time::Duration::from_secs(120))
        .build()?)
}

/// The latest release if it is newer than this build and has an executable for this platform.
pub async fn check() -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repository());
    let resp = client()?.get(&url).header("Accept", "application/vnd.github+json").send().await?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None); // no release published yet
    }
    if !resp.status().is_success() {
        bail!("GitHub respondeu {}", resp.status());
    }
    let release: ApiRelease = resp.json().await.context("resposta inesperada da API de releases")?;
    Ok(select(release))
}

fn select(release: ApiRelease) -> Option<Release> {
    if release.draft || release.prerelease || !is_newer(&release.tag_name, CURRENT_VERSION) {
        return None;
    }
    let name = asset_name();
    let find = |n: &str| release.assets.iter().find(|a| a.name == n).map(|a| a.browser_download_url.clone());
    Some(Release {
        version: release.tag_name.trim_start_matches('v').to_string(),
        page: release.html_url.clone(),
        binary_url: find(&name)?,
        checksum_url: find(&format!("{name}.sha256"))?,
    })
}

/// Downloads, verifies and installs `release` in place of the running executable.
pub async fn install(release: &Release) -> Result<()> {
    let client = client()?;
    let expected = client.get(&release.checksum_url).send().await?.error_for_status()?.text().await?;
    let expected = expected
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("arquivo .sha256 vazio"))?
        .to_ascii_lowercase();
    let bytes = client.get(&release.binary_url).send().await?.error_for_status()?.bytes().await?;
    let actual = sha256_hex(&bytes);
    if actual != expected {
        bail!("o download não confere com o SHA-256 publicado (esperado {expected}, obtido {actual})");
    }

    let staged = staging_path()?;
    tokio::fs::write(&staged, &bytes)
        .await
        .with_context(|| format!("gravando {}", staged.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).await?;
    }
    let result = tokio::task::spawn_blocking({
        let staged = staged.clone();
        move || self_replace::self_replace(&staged)
    })
    .await?;
    let _ = tokio::fs::remove_file(&staged).await;
    result.context("não foi possível substituir o executável (sem permissão de escrita na pasta do app?)")
}

/// Next to the executable, so the final rename stays on one volume.
fn staging_path() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or_else(|| anyhow!("executável sem pasta"))?;
    Ok(dir.join(format!(
        ".remote-claude-desk-update-{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    )))
}

/// Starts the (updated) executable again; the caller then quits.
pub fn restart() -> Result<()> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn()?;
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("1.2.10", "1.2.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("nightly", "0.1.0"));
        assert!(is_newer("v1", "0.9.9"));
    }

    fn release(tag: &str, names: &[&str]) -> ApiRelease {
        ApiRelease {
            tag_name: tag.into(),
            html_url: "https://example/release".into(),
            draft: false,
            prerelease: false,
            assets: names
                .iter()
                .map(|n| ApiAsset {
                    name: n.to_string(),
                    browser_download_url: format!("https://example/{n}"),
                })
                .collect(),
        }
    }

    #[test]
    fn picks_this_platforms_executable_and_checksum() {
        let name = asset_name();
        let r = select(release("v99.0.0", &["other", &name, &format!("{name}.sha256")])).unwrap();
        assert_eq!(r.version, "99.0.0");
        assert_eq!(r.binary_url, format!("https://example/{name}"));
        // No checksum, no update; not newer, no update.
        assert!(select(release("v99.0.0", &[&name])).is_none());
        assert!(select(release(CURRENT_VERSION, &[&name, &format!("{name}.sha256")])).is_none());
    }

    #[test]
    fn sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
