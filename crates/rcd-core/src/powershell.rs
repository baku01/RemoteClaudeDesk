//! Running Claude's commands on Windows hosts.
//!
//! A command is a whole script, however long, and is run the way the GitHub Actions runner runs
//! a `run:` step (MIT, `ScriptHandler.cs`): its text goes to a file, never through the command
//! line, so no quoting can change it. A fixed `BOOTSTRAP` then:
//! - switches output to UTF-8, as Codex does (Apache-2.0, `powershell.rs`): in the console's own
//!   code page `Área de Trabalho` came back garbled, and Claude then used that wrong path;
//! - widens the console, whose 80 to 120 columns cut long paths in tables with `...`;
//! - parses the script with PowerShell's own parser and, on a syntax error, reports every line
//!   and column without running any of it (half a script is worse than none);
//! - runs it, and leaves the real exit code of the last program for us (`-Command` alone turns
//!   every failure into 1).
//!
//! PowerShell 7 is used when installed. Windows PowerShell 5.1, which every Windows has, reads a
//! `.ps1` without a byte order mark in the ANSI code page: accents break, and a dash (`—`) even
//! becomes a closing quote. So script files Claude writes get the mark (see `file_bytes`).

use std::borrow::Cow;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tokio::process::Command;

const BOM: &str = "\u{feff}";
const SCRIPT_VAR: &str = "RCD_SCRIPT";

/// Goes on the command line, so it has no double quotes. It calls `exit` only when nothing was
/// printed: `exit` drops tables PowerShell has not formatted yet.
const BOOTSTRAP: &str = r"
$ProgressPreference = 'SilentlyContinue'
$__rcdFile = $env:RCD_SCRIPT
Remove-Item Env:RCD_SCRIPT
if ($ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') {
  Invoke-Expression (Get-Content -LiteralPath $__rcdFile -Raw -Encoding UTF8)
} else {
  $OutputEncoding = New-Object System.Text.UTF8Encoding $false
  try { [Console]::OutputEncoding = $OutputEncoding } catch { }
  try {
    $__rcdSize = $Host.UI.RawUI.BufferSize
    if ($__rcdSize.Width -lt 240) { $__rcdSize.Width = 240; $Host.UI.RawUI.BufferSize = $__rcdSize }
  } catch { }
  if ($PSVersionTable.PSVersion.Major -lt 6) {
    foreach ($__rcdName in 'Out-File', 'Set-Content', 'Add-Content', 'Get-Content') {
      $PSDefaultParameterValues[$__rcdName + ':Encoding'] = 'utf8'
    }
  } elseif ($PSStyle) {
    $PSStyle.OutputRendering = 'PlainText'
  }
  $__rcdCode = [IO.File]::ReadAllText($__rcdFile, [Text.Encoding]::UTF8)
  $__rcdTokens = $null
  $__rcdErrors = $null
  $__rcdAst = [Management.Automation.Language.Parser]::ParseInput($__rcdCode, [ref]$__rcdTokens, [ref]$__rcdErrors)
  if ($__rcdErrors.Count -gt 0) {
    [Console]::Error.WriteLine(('The script has syntax errors and was NOT run (PowerShell {0}):' -f $PSVersionTable.PSVersion))
    $__rcdLines = $__rcdCode -split '\r?\n'
    foreach ($__rcdError in $__rcdErrors) {
      $__rcdAt = $__rcdError.Extent
      [Console]::Error.WriteLine(('line {0}, column {1}: {2}' -f $__rcdAt.StartLineNumber, $__rcdAt.StartColumnNumber, $__rcdError.Message))
      [Console]::Error.WriteLine('    ' + $__rcdLines[$__rcdAt.StartLineNumber - 1])
    }
    exit 1
  }
  $global:__rcdOk = $true
  $global:LASTEXITCODE = 0
  if ($__rcdAst.EndBlock -and $__rcdAst.EndBlock.Unnamed) {
    $__rcdCode += [Environment]::NewLine + '$global:__rcdOk = $?'
  }
  . ([ScriptBlock]::Create($__rcdCode))
  $__rcdExit = 0
  if (-not $global:__rcdOk) {
    $__rcdExit = $global:LASTEXITCODE
    if ($__rcdExit -eq 0) {
      $__rcdExit = 1
      if ($Error.Count -gt 0 -and $Error[0].FullyQualifiedErrorId -like 'NativeCommandError*') { $__rcdExit = 0 }
    }
  }
  [IO.File]::WriteAllText($__rcdFile + '.exit', [string]$__rcdExit)
}
";

/// Which PowerShell runs the commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    program: PathBuf,
    /// PowerShell 7 (`pwsh`), not Windows PowerShell 5.1.
    core: bool,
}

impl Shell {
    fn windows() -> Self {
        Self {
            program: "powershell.exe".into(),
            core: false,
        }
    }

    /// Told to Claude (`HostInfo::shell`), which writes for that version.
    pub fn name(&self) -> &'static str {
        if self.core {
            "PowerShell 7 (pwsh)"
        } else {
            "Windows PowerShell 5.1"
        }
    }
}

/// PowerShell 7 if it is installed (in the PATH or its installer's folder), else Windows
/// PowerShell. Looked up once.
pub fn shell() -> &'static Shell {
    static SHELL: OnceLock<Shell> = OnceLock::new();
    SHELL.get_or_init(|| find_pwsh().map_or_else(Shell::windows, |program| Shell { program, core: true }))
}

fn find_pwsh() -> Option<PathBuf> {
    let installed = ["ProgramW6432", "ProgramFiles"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|dir| PathBuf::from(dir).join("PowerShell").join("7"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    installed
        .chain(std::env::split_paths(&path))
        .map(|dir| dir.join("pwsh.exe"))
        .find(|p| p.is_file())
}

/// A command in its temporary file, which goes away with this.
pub struct Script {
    path: PathBuf,
}

impl Script {
    pub fn new(command: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("rcd-{:032x}.ps1", rand::random::<u128>()));
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        let script = Self { path };
        file.write_all(with_bom(command).as_bytes())?;
        Ok(script)
    }

    pub fn command(&self, shell: &Shell) -> Command {
        let mut c = Command::new(&shell.program);
        // The policy is for this process and what it starts: Windows' default refuses every
        // .ps1 file, the ones Claude has just written included.
        c.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            BOOTSTRAP,
        ])
        .env(SCRIPT_VAR, &self.path)
        // PowerShell 7 colors its errors even in a pipe.
        .env("TERM", "dumb")
        // Python writes to a pipe in the ANSI code page otherwise.
        .env("PYTHONIOENCODING", "utf-8");
        // The app has no console; without this every command would flash a console window.
        #[cfg(windows)]
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c
    }

    /// The exit code of a script that ran to its end; `None` if it called `exit`, threw or was
    /// not run, and the process's own code is the answer.
    pub fn exit_code(&self) -> Option<i32> {
        std::fs::read_to_string(self.exit_path()).ok()?.trim().parse().ok()
    }

    fn exit_path(&self) -> PathBuf {
        let mut path = self.path.clone().into_os_string();
        path.push(".exit");
        path.into()
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.exit_path());
    }
}

fn with_bom(text: &str) -> Cow<'_, str> {
    if text.starts_with(BOM) {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("{BOM}{text}"))
    }
}

/// What to save for a file with this text: PowerShell files on Windows start with a byte order
/// mark, everything else is saved as it is.
pub fn file_bytes<'a>(path: &Path, text: &'a str) -> Cow<'a, str> {
    if cfg!(windows) && is_script(path) {
        with_bom(text)
    } else {
        Cow::Borrowed(text)
    }
}

fn is_script(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["ps1", "psm1", "psd1"].contains(&e.to_ascii_lowercase().as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_marked_once_and_cleaned_up() {
        assert!(is_script(Path::new("a/B.PS1")) && !is_script(Path::new("a/ps1")) && !is_script(Path::new("a.bat")));
        assert_eq!(with_bom("x"), "\u{feff}x");
        assert_eq!(with_bom("\u{feff}x"), "\u{feff}x");
        // It travels as one argument; a double quote would depend on escaping.
        assert!(!BOOTSTRAP.contains('"'));

        let script = Script::new("Write-Output 'olá'").unwrap();
        let path = script.path.clone();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "\u{feff}Write-Output 'olá'");
        assert_eq!(script.exit_code(), None);
        std::fs::write(script.exit_path(), "3").unwrap();
        assert_eq!(script.exit_code(), Some(3));
        let exit = script.exit_path();
        drop(script);
        assert!(!path.exists() && !exit.exists());
    }

    #[cfg(windows)]
    mod on_windows {
        use super::*;

        struct Ran {
            out: String,
            err: String,
            code: Option<i32>,
        }

        /// In Windows PowerShell, and in PowerShell 7 when it is there.
        async fn each_shell(command: &str, cwd: &Path, check: impl Fn(&Ran, &str)) {
            let mut shells = vec![Shell::windows()];
            shells.extend(find_pwsh().map(|program| Shell { program, core: true }));
            for shell in shells {
                let script = Script::new(command).unwrap();
                let out = script
                    .command(&shell)
                    .current_dir(cwd)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .await
                    .unwrap();
                let ran = Ran {
                    out: String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
                    err: String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n"),
                    code: script.exit_code().or(out.status.code()),
                };
                let context = format!("{}: {:?}\nout: {}\nerr: {}", shell.name(), ran.code, ran.out, ran.err);
                check(&ran, &context);
            }
        }

        #[tokio::test]
        async fn any_text_arrives_as_written() {
            let dir = tempfile::tempdir().unwrap();
            let command = "$n = 'João'\n$t = @\"\nÁrea \"de\" Trabalho — $n\n\"@\nWrite-Output $t\ncmd /c \"echo ação\"\n# fim";
            each_shell(command, dir.path(), |r, context| {
                assert_eq!(r.out, "Área \"de\" Trabalho — João\nação\n", "{context}");
                assert_eq!(r.code, Some(0), "{context}");
            })
            .await;
        }

        #[tokio::test]
        async fn a_syntax_error_runs_nothing() {
            let dir = tempfile::tempdir().unwrap();
            each_shell(
                "Set-Content ran.txt x\nif ($true) {\n  Write-Output 'a'\n",
                dir.path(),
                |r, context| {
                    assert_eq!(r.code, Some(1), "{context}");
                    assert!(r.err.contains("NOT run") && r.err.contains("line 2, column"), "{context}");
                    assert!(!dir.path().join("ran.txt").exists(), "{context}");
                },
            )
            .await;
        }

        #[tokio::test]
        async fn exit_codes_are_the_real_ones() {
            let dir = tempfile::tempdir().unwrap();
            for (command, code) in [
                ("cmd /c exit 7", 7),
                ("cmd /c exit 7; Write-Output ok", 0),
                ("exit 5", 5),
                ("throw 'x'", 1),
                ("Get-Item nao-existe.txt", 1),
                ("param($a = 1)\nWrite-Output $a", 0),
            ] {
                each_shell(command, dir.path(), |r, context| {
                    assert_eq!(r.code, Some(code), "{command}\n{context}");
                    assert!(!r.err.contains('\u{1b}'), "{command}\n{context}");
                })
                .await;
            }
        }

        #[tokio::test]
        async fn tables_keep_long_paths() {
            let dir = tempfile::tempdir().unwrap();
            let name = "n".repeat(120);
            let command = format!("[pscustomobject]@{{ Path = '{name}'; Size = 1 }} | Format-Table -AutoSize");
            each_shell(&command, dir.path(), |r, context| assert!(r.out.contains(&name), "{context}")).await;
        }

        /// A script file Claude wrote, with what used to break it in Windows PowerShell.
        #[tokio::test]
        async fn written_script_files_run() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("meu script.ps1");
            let written = crate::tools::write(&path, "param($Nome)\nWrite-Output \"Olá — $Nome\"\n").await;
            assert!(written.ok, "{}", written.output);
            each_shell("& '.\\meu script.ps1' -Nome 'José'", dir.path(), |r, context| {
                assert_eq!(r.out, "Olá — José\n", "{context}");
                assert_eq!(r.code, Some(0), "{context}");
            })
            .await;
        }
    }
}
