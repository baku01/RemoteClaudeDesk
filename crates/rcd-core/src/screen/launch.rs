//! Opening programs, files and addresses the way the user would: through the system's
//! launcher (LaunchServices on macOS, the shell on Windows), so the program is detached from
//! this app, gets its normal window and keeps running after the session.
//!
//! `bash` is the wrong road for this: a program started from a command inherits its output
//! pipes, and on Windows a GUI program started from PowerShell without `Start-Process` is a
//! child of the session's shell.

use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context as _, Result};

/// LaunchServices and `Start-Process` return once the program is started, not when it is ready.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);

/// What `target` names.
#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    Address,
    Path(std::path::PathBuf),
    Program,
}

pub fn kind(target: &str) -> Kind {
    let lower = target.to_ascii_lowercase();
    if lower.contains("://") || lower.starts_with("mailto:") {
        return Kind::Address;
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    let path = match (target.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => std::path::Path::new(&home).join(rest),
        _ => target.into(),
    };
    if path.exists() {
        Kind::Path(path)
    } else {
        Kind::Program
    }
}

/// Starts `target`; answers how it was found ("Calculator (Start menu)").
pub fn open(target: &str) -> Result<String> {
    let target = target.trim();
    if target.is_empty() {
        bail!("say what to open: a program name, a path or a URL");
    }
    platform_open(target, kind(target))
}

#[cfg(target_os = "macos")]
fn platform_open(target: &str, kind: Kind) -> Result<String> {
    match kind {
        Kind::Address => run(Command::new("open").arg(target)).map(|_| target.to_string()),
        Kind::Path(path) => run(Command::new("open").arg(&path)).map(|_| path.display().to_string()),
        Kind::Program => {
            if run(Command::new("open").args(["-a", target])).is_ok() {
                return Ok(target.to_string());
            }
            // Not an exact app name ("calculadora", "vs code"): ask Spotlight, which knows the
            // localized names too. The name goes inside a query string, so only its letters.
            let name: String = target.chars().filter(|c| c.is_alphanumeric() || *c == ' ').collect();
            let query = format!(
                "kMDItemContentType == 'com.apple.application-bundle' && \
                 (kMDItemDisplayName == '*{name}*'cd || kMDItemFSName == '*{name}*'cd)"
            );
            let found = run(Command::new("mdfind").arg(query))?;
            // The shortest name is the closest match ("Excel" over "Excel Helper").
            let app = found
                .lines()
                .filter(|l| l.ends_with(".app") && !l.contains(".app/"))
                .min_by_key(|l| l.rsplit('/').next().map_or(usize::MAX, str::len))
                .ok_or_else(|| anyhow::anyhow!("no program, file or address called \"{target}\""))?;
            run(Command::new("open").arg(app))?;
            Ok(app.rsplit('/').next().unwrap_or(app).trim_end_matches(".app").to_string())
        }
    }
}

/// PowerShell, with the target in an environment variable so no quoting can break the script.
/// `Start-Process` covers paths, URLs and programs on the PATH or in App Paths ("excel",
/// "winword"); the Start menu covers the rest, including Store apps ("Calculadora").
#[cfg(windows)]
fn platform_open(target: &str, _kind: Kind) -> Result<String> {
    use std::os::windows::process::CommandExt as _;
    const SCRIPT: &str = r#"
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false } catch {}
$t = $env:RCD_OPEN
try { Start-Process -FilePath $t -ErrorAction Stop; $t; exit 0 } catch {}
$app = Get-StartApps | Where-Object { $_.Name -like "*$t*" } | Sort-Object { $_.Name.Length } | Select-Object -First 1
if ($app) { Start-Process ("shell:AppsFolder\" + $app.AppID); "$($app.Name) (Start menu)"; exit 0 }
[Console]::Error.WriteLine("no program, file or address called `"$t`""); exit 1
"#;
    let mut command = Command::new("powershell.exe");
    command
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("RCD_OPEN", target)
        .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    run(&mut command).map(|out| out.lines().last().unwrap_or(target).trim().to_string())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn platform_open(target: &str, _kind: Kind) -> Result<String> {
    run(Command::new("xdg-open").arg(target)).map(|_| target.to_string())
}

/// Runs a launcher to its end, giving up after `LAUNCH_TIMEOUT`. Its standard output and error
/// go to files, not pipes: a started program that inherited a pipe would hold it open.
fn run(command: &mut Command) -> Result<String> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!("rcd-open-{}-{n}", std::process::id()));
    let (out_path, err_path) = (base.with_extension("out"), base.with_extension("err"));
    let _cleanup = Cleanup([out_path.clone(), err_path.clone()]);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(std::fs::File::create(&out_path)?)
        .stderr(std::fs::File::create(&err_path)?)
        .spawn()
        .context("starting the system launcher")?;
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > LAUNCH_TIMEOUT {
            let _ = child.kill();
            bail!("the system launcher did not answer in {} s", LAUNCH_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let read = |p: &std::path::Path| {
        let mut s = String::new();
        let _ = std::fs::File::open(p).and_then(|mut f| f.read_to_string(&mut s));
        s
    };
    if status.success() {
        Ok(read(&out_path))
    } else {
        let err = read(&err_path);
        bail!("{}", err.trim().lines().last().unwrap_or("the system launcher failed"))
    }
}

struct Cleanup([std::path::PathBuf; 2]);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_addresses_paths_and_programs_apart() {
        assert_eq!(kind("https://example.com"), Kind::Address);
        assert_eq!(kind("mailto:a@b.c"), Kind::Address);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("planilha.xlsx");
        std::fs::write(&file, b"").unwrap();
        assert_eq!(kind(file.to_str().unwrap()), Kind::Path(file.clone()));
        assert_eq!(kind("Calculadora"), Kind::Program);
    }
}
