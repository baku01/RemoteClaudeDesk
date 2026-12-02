//! Access modes, as in coding harnesses (Codex's read-only / workspace-write / full access).
//!
//! The person controlling picks the mode; every request carries it and the host enforces it,
//! because only the host can resolve paths on its own disk:
//! - `ReadOnly`: reading, searching and seeing the screen. No file changes, no screen actions;
//!   `bash` runs only where the OS can confine it (macOS sandbox, no writes at all).
//! - `WorkspaceWrite`: changes only inside the session folder (and the temporary folder).
//!   On macOS `bash` is confined the same way; Windows has no comparable sandbox, so there
//!   commands are not confined and the menu says so.
//! - `FullAccess`: everything.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::protocol::Op;
use crate::tools::resolve;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    FullAccess,
}

impl Access {
    pub const ALL: [Access; 3] = [Access::ReadOnly, Access::WorkspaceWrite, Access::FullAccess];

    /// The name in the menu.
    pub fn label(self) -> &'static str {
        match self {
            Access::ReadOnly => "Somente leitura",
            Access::WorkspaceWrite => "Escrita na pasta",
            Access::FullAccess => "Acesso total",
        }
    }

    /// One line under the name in the menu, for a host running `host_os`.
    pub fn description(self, host_os: &str) -> &'static str {
        let windows = host_os.to_lowercase().contains("windows");
        match (self, windows) {
            (Access::ReadOnly, false) => "Lê e pesquisa; comandos não alteram nada",
            (Access::ReadOnly, true) => "Lê e pesquisa; sem comandos nem alterações",
            (Access::WorkspaceWrite, false) => "Altera só a pasta da sessão, comandos inclusive",
            (Access::WorkspaceWrite, true) => "Arquivos só na pasta; no Windows, comandos não ficam presos",
            (Access::FullAccess, _) => "Arquivos, comandos e tela sem restrição",
        }
    }

    /// How Claude reads a refusal: the mode, and that only the person can change it.
    fn refusal(self, what: &str) -> String {
        format!(
            "{what} is not allowed in the current access mode, \"{}\". Do not try to get around it; if the \
             task needs it, ask the person to choose a broader mode in the access menu next to the \
             message box.",
            self.label()
        )
    }
}

/// Whether `op` may run under `access`, on a host whose session folder is `root`. `bash` is
/// let through where the OS can confine it (see `tools::bash`).
pub fn check(op: &Op, access: Access, root: &Path) -> Result<(), String> {
    match op {
        Op::Read { .. }
        | Op::List { .. }
        | Op::ReadRaw { .. }
        | Op::ListEntries { .. }
        | Op::Grep { .. }
        | Op::Glob { .. }
        | Op::XlsxRead { .. }
        | Op::ScreenState { .. }
        | Op::Screenshot { .. } => Ok(()),
        Op::Write { path, .. } | Op::Edit { path, .. } | Op::XlsxWrite { path, .. } | Op::DocxWrite { path, .. } => {
            writable(&resolve(root, path), access, root)
        }
        Op::Bash { .. } => match access {
            Access::ReadOnly if !cfg!(target_os = "macos") => {
                Err(access.refusal("Running commands (this computer has no sandbox to keep them read-only)"))
            }
            _ => Ok(()),
        },
        Op::ScreenAct { .. } => match access {
            Access::ReadOnly => Err(access.refusal("Using the mouse and keyboard")),
            _ => Ok(()),
        },
    }
}

fn writable(path: &Path, access: Access, root: &Path) -> Result<(), String> {
    match access {
        Access::FullAccess => Ok(()),
        Access::ReadOnly => Err(access.refusal(&format!("Changing {}", path.display()))),
        Access::WorkspaceWrite => {
            if writable_roots(root).iter().any(|r| inside(path, r)) {
                Ok(())
            } else {
                Err(access.refusal(&format!(
                    "Changing {}, which is outside the session folder {},",
                    path.display(),
                    root.display()
                )))
            }
        }
    }
}

/// Whether a file may be written at `path` (resolved) under `access`: the file tree's uploads.
pub fn may_write(path: &Path, access: Access, root: &Path) -> Result<(), String> {
    writable(path, access, root)
}

/// Where `WorkspaceWrite` may write: the session folder and the temporary folder, resolved.
pub fn writable_roots(root: &Path) -> Vec<PathBuf> {
    [root.to_path_buf(), std::env::temp_dir()]
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect()
}

/// Like `Path::exists`, except a trailing `..` only counts as existing if its parent exists too.
/// Windows collapses `missing\..` lexically before checking the filesystem, whereas POSIX fails.
fn exists_strict(path: &Path) -> bool {
    if matches!(path.components().next_back(), Some(std::path::Component::ParentDir)) {
        return path.parent().is_some_and(exists_strict) && path.exists();
    }
    path.exists()
}

/// Whether `path` (which may not exist yet) is inside `dir` (resolved), once links and `..`
/// are resolved through its nearest existing ancestor.
pub fn inside(path: &Path, dir: &Path) -> bool {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !exists_strict(&existing) {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_owned());
                existing = parent.to_path_buf();
            }
            _ => return false,
        }
    }
    // Resolving the existing part resolves its links and `..`; the rest came from `file_name`,
    // which is never `..` (a path ending in `..` has none, and fails above).
    let Ok(base) = existing.canonicalize() else { return false };
    base.starts_with(dir)
}

/// A folder for tests that must be outside the temporary folder (which `WorkspaceWrite` may
/// always write to): under the ignored `target/`.
#[cfg(test)]
pub(crate) fn test_dir() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-dirs");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_op(path: &str) -> Op {
        Op::Write {
            path: path.into(),
            content: String::new(),
        }
    }

    #[test]
    fn workspace_write_stays_in_the_folder() {
        let dir = crate::access::test_dir();
        let root = dir.path();
        std::fs::create_dir(root.join("sub")).unwrap();
        let ok = |p: &str| check(&write_op(p), Access::WorkspaceWrite, root);
        assert!(ok("a.txt").is_ok());
        assert!(ok("sub/new/deep.txt").is_ok());
        assert!(ok(&root.join("b.txt").display().to_string()).is_ok());
        assert!(ok("../escape.txt").is_err());
        assert!(ok("sub/../../escape.txt").is_err());
        assert!(ok("missing/../../escape.txt").is_err());
        assert!(ok("sub/../back-inside.txt").is_ok());
        assert!(
            ok("sub/new/../x.txt").is_err(),
            "a missing folder followed by .. cannot be resolved"
        );
        // A session folder named with `..` (this one is: crates/rcd-core/../../target/...).
        assert!(root.to_string_lossy().contains(".."));
        let home = directories::BaseDirs::new().unwrap().home_dir().join("rcd-never.txt");
        assert!(ok(&home.display().to_string()).is_err());
        assert!(check(&write_op("a.txt"), Access::ReadOnly, root)
            .unwrap_err()
            .contains("Somente leitura"));
        assert!(check(&write_op("../x"), Access::FullAccess, root).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_folder_is_outside() {
        let dir = crate::access::test_dir();
        let outside = crate::access::test_dir();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let r = check(&write_op("link/x.txt"), Access::WorkspaceWrite, dir.path());
        assert!(r.is_err(), "{r:?}");
    }

    #[test]
    fn reading_is_always_allowed() {
        let op = Op::Read {
            path: "/etc/hosts".into(),
            offset: None,
            limit: None,
        };
        assert!(check(&op, Access::ReadOnly, Path::new(".")).is_ok());
    }
}
