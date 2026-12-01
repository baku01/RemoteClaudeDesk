//! Self-update from this repository's GitHub Releases.
//!
//! Every release (see `.github/workflows/ci.yml`) carries, per platform, the bare
//! executable `remote-claude-desk-<target triple>[.exe]` and its `.sha256`. The app asks the
//! GitHub API for the latest release, and when its version is newer than the running one it
//! downloads that executable, checks the SHA-256, and swaps it for the running one
//! (`self_replace` handles Windows, where a running .exe cannot simply be overwritten). The
//! new version starts on the next launch, or right away through `restart`.
//!
//! On macOS the app installs the whole `.app` instead (`remote-claude-desk-<target>.app.zip`),
//! signed in CI with the release certificate. macOS grants Accessibility and Screen Recording
//! to that signature; an executable swapped into the bundle would need re-signing on this Mac,
//! which can only be ad hoc and would make every update a new app to those permissions.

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

/// macOS: the zipped, signed `.app` the updater installs whole.
pub fn bundle_asset_name() -> String {
    format!("remote-claude-desk-{TARGET}.app.zip")
}

#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: String,
    pub page: String,
    /// Not newer than the running version: installing it replaces an `.app` that an older
    /// updater left signed ad hoc (see `needs_reinstall`).
    pub reinstall: bool,
    binary_url: String,
    checksum_url: String,
    /// The `.app` and its checksum, when the release has one for this target.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    bundle: Option<(String, String)>,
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

/// The latest release if it is newer than this build and has an executable for this platform,
/// or, on macOS, the same version again when the installed `.app` has to be replaced whole.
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
    let reinstall = tokio::task::spawn_blocking(needs_reinstall).await.unwrap_or(false);
    Ok(select(release, reinstall))
}

/// macOS: whether the running `.app` is not intact with a certificate signature, i.e. an
/// older updater swapped its executable and it was re-signed ad hoc. Elsewhere never.
fn needs_reinstall() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::app_bundle().is_some_and(|bundle| !macos::release_signed(&bundle))
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// `reinstall`: take the latest release even if it is this version, as long as it has the
/// `.app` to replace the installed one with.
fn select(release: ApiRelease, reinstall: bool) -> Option<Release> {
    if release.draft || release.prerelease || parse_version(&release.tag_name).is_none() {
        return None;
    }
    let newer = is_newer(&release.tag_name, CURRENT_VERSION);
    let reinstall = !newer && reinstall && !is_newer(CURRENT_VERSION, &release.tag_name);
    if !newer && !reinstall {
        return None;
    }
    let name = asset_name();
    let bundle_name = bundle_asset_name();
    let find = |n: &str| release.assets.iter().find(|a| a.name == n).map(|a| a.browser_download_url.clone());
    let bundle = find(&bundle_name).zip(find(&format!("{bundle_name}.sha256")));
    if reinstall && bundle.is_none() {
        return None;
    }
    Some(Release {
        version: release.tag_name.trim_start_matches('v').to_string(),
        page: release.html_url.clone(),
        reinstall,
        binary_url: find(&name)?,
        checksum_url: find(&format!("{name}.sha256"))?,
        bundle,
    })
}

/// Downloads `url` and checks it against the SHA-256 in `checksum_url`.
async fn download(url: &str, checksum_url: &str) -> Result<Vec<u8>> {
    let client = client()?;
    let expected = client.get(checksum_url).send().await?.error_for_status()?.text().await?;
    let expected = expected
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("arquivo .sha256 vazio"))?
        .to_ascii_lowercase();
    let bytes = client.get(url).send().await?.error_for_status()?.bytes().await?;
    let actual = sha256_hex(&bytes);
    if actual != expected {
        bail!("o download não confere com o SHA-256 publicado (esperado {expected}, obtido {actual})");
    }
    Ok(bytes.to_vec())
}

/// Downloads, verifies and installs `release`: on macOS the whole `.app` when running from one
/// and the release has it, otherwise in place of the running executable.
pub async fn install(release: &Release) -> Result<()> {
    #[cfg(target_os = "macos")]
    if let (Some((url, checksum_url)), Some(bundle)) = (&release.bundle, macos::app_bundle()) {
        let zip = download(url, checksum_url).await?;
        return tokio::task::spawn_blocking(move || macos::install_bundle(&bundle, &zip)).await?;
    }

    let bytes = download(&release.binary_url, &release.checksum_url).await?;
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
    // Through LaunchServices: macOS then attributes the new process to the app itself, not to
    // this one, and checks the screen permissions against the new signature.
    #[cfg(target_os = "macos")]
    if let Some(bundle) = macos::app_bundle() {
        std::process::Command::new("open")
            .arg("-n")
            .arg(&bundle)
            .arg("--args")
            .args(std::env::args_os().skip(1))
            .spawn()?;
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn()?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub mod macos {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::{bail, Context as _, Result};

    /// The `.app` the running executable is in (`<Name>.app/Contents/MacOS/<exe>`), unless
    /// macOS runs it from a read-only translocated copy.
    pub fn app_bundle() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let macos_dir = exe.parent()?;
        let contents = macos_dir.parent()?;
        let bundle = contents.parent()?;
        let in_bundle = macos_dir.file_name()? == "MacOS" && contents.file_name()? == "Contents" && bundle.extension()? == "app";
        (in_bundle && !bundle.to_string_lossy().contains("/AppTranslocation/")).then(|| bundle.to_path_buf())
    }

    /// Intact and signed with a certificate (an ad-hoc signature names no authority): installed
    /// whole from a release, so nothing in it may change.
    pub fn release_signed(bundle: &Path) -> bool {
        let intact = Command::new("codesign")
            .args(["--verify", "--strict"])
            .arg(bundle)
            .output()
            .is_ok_and(|o| o.status.success());
        intact
            && Command::new("codesign")
                .args(["--display", "--verbose=2"])
                .arg(bundle)
                .output()
                .is_ok_and(|o| String::from_utf8_lossy(&o.stderr).lines().any(|l| l.starts_with("Authority=")))
    }

    /// Replaces `bundle/Contents` with the one in `zip`, a `ditto` archive of a whole `.app`.
    /// Staged inside the bundle, so the renames stay on one volume and only the bundle's own
    /// folder has to be writable. The running process keeps its (now unlinked) files.
    pub fn install_bundle(bundle: &Path, zip: &[u8]) -> Result<()> {
        let staging = bundle.join(format!(".update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        let result = swap_contents(bundle, &staging, zip);
        // Without Contents the previous one is still in the staging folder: keep it.
        if bundle.join("Contents").is_dir() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        // Finder and the Dock pick up the new icon and version.
        let _ = Command::new("touch").arg(bundle).status();
        result
    }

    fn swap_contents(bundle: &Path, staging: &Path, zip: &[u8]) -> Result<()> {
        std::fs::create_dir_all(staging).with_context(|| format!("criando {}", staging.display()))?;
        let archive = staging.join("app.zip");
        std::fs::write(&archive, zip).with_context(|| format!("gravando {}", archive.display()))?;
        let extracted = staging.join("app");
        run(Command::new("ditto").args(["-x", "-k"]).arg(&archive).arg(&extracted))?;
        let new_app = std::fs::read_dir(&extracted)?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .find(|path| path.extension().is_some_and(|ext| ext == "app"))
            .context("o arquivo baixado não contém um .app")?;
        run(Command::new("codesign").args(["--verify", "--strict"]).arg(&new_app)).context("a assinatura do app baixado não confere")?;

        let contents = bundle.join("Contents");
        let previous = staging.join("previous");
        std::fs::rename(&contents, &previous).context("não foi possível substituir o app (sem permissão de escrita nele?)")?;
        if let Err(e) = std::fs::rename(new_app.join("Contents"), &contents) {
            if std::fs::rename(&previous, &contents).is_err() {
                bail!("o app ficou incompleto; o conteúdo anterior está em {}: {e}", previous.display());
            }
            return Err(e).context("não foi possível instalar o app novo");
        }
        Ok(())
    }

    fn run(command: &mut Command) -> Result<()> {
        let program = command.get_program().to_string_lossy().into_owned();
        let output = command.output().with_context(|| format!("executando {program}"))?;
        if !output.status.success() {
            bail!("{program} falhou: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(())
    }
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
        let r = select(release("v99.0.0", &["other", &name, &format!("{name}.sha256")]), false).unwrap();
        assert_eq!(r.version, "99.0.0");
        assert_eq!(r.binary_url, format!("https://example/{name}"));
        assert!(!r.reinstall);
        assert_eq!(r.bundle, None);
        // No checksum, no update; not newer, no update.
        assert!(select(release("v99.0.0", &[&name]), false).is_none());
        assert!(select(release(CURRENT_VERSION, &[&name, &format!("{name}.sha256")]), false).is_none());
    }

    #[test]
    fn picks_the_app_bundle_and_reinstalls_only_with_one() {
        let name = asset_name();
        let app = bundle_asset_name();
        let all = [format!("{name}.sha256"), name, format!("{app}.sha256"), app.clone()];
        let all: Vec<&str> = all.iter().map(String::as_str).collect();

        let r = select(release("v99.0.0", &all), true).unwrap();
        assert!(!r.reinstall, "a newer release is an update, not a reinstall");
        assert_eq!(
            r.bundle,
            Some((format!("https://example/{app}"), format!("https://example/{app}.sha256")))
        );

        // The running version again, only to replace the .app, and only if there is one.
        let same = select(release(CURRENT_VERSION, &all), true).unwrap();
        assert!(same.reinstall);
        assert!(select(release(CURRENT_VERSION, &all), false).is_none());
        assert!(select(release(CURRENT_VERSION, &all[..2]), true).is_none());
        // Never an older one.
        assert!(select(release("v0.0.1", &all), true).is_none());
    }

    #[test]
    fn sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
