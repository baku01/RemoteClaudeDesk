//! Files copied between the two computers at the person's request (the file tree's "Baixar"
//! and "Enviar"), not Claude's.
//!
//! Every file travels on a QUIC stream of its own, opened by the controller once the session
//! is accepted: the session's stream (Claude's tools, the terminal) never waits behind a large
//! file, the bytes go as they are (no base64, no JSON), and QUIC's flow control paces them.
//! A stream carries one exchange:
//! - `List`: what a path holds (a file, or a folder's files and folders), for a download.
//! - `Download`: `Ready { size }`, then exactly `size` bytes.
//! - `Upload`: `Ready` (or `Failed`, before any byte is sent), the bytes, then `Done`.
//! - `MakeDir`: `Done`, so empty folders arrive too.
//!
//! Uploads obey the session's access mode, like Claude's writes; downloads are reads. Both
//! sides write to a hidden file next to the target and rename it over the target at the end,
//! so a cancelled or broken transfer never leaves half a file under the real name.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context as _, Result};
use futures_util::TryStreamExt as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::access::Access;
use crate::controller::RemoteSession;
use crate::tools::resolve;

/// Folder listings are the only large messages.
const MAX_MESSAGE: usize = 32 * 1024 * 1024;
/// A folder with more is refused rather than half copied.
const MAX_ENTRIES: usize = 100_000;
const CHUNK: usize = 256 * 1024;
/// Files in flight at once in a folder: hides the round trip per file over the internet.
const PARALLEL: usize = 4;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    List { path: String },
    Download { path: String },
    Upload { path: String, size: u64, access: Access },
    MakeDir { path: String, access: Access },
}

impl Request {
    /// The line in the host's activity log.
    pub fn summary(&self) -> String {
        match self {
            Request::List { path } => format!("listando para download: {path}"),
            Request::Download { path } => format!("arquivo baixado pelo outro computador: {path}"),
            Request::Upload { path, size, .. } => format!("arquivo recebido: {path} ({})", crate::images::size_label(*size as usize)),
            Request::MakeDir { path, .. } => format!("pasta recebida: {path}"),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Listing(Listing),
    Ready { size: u64 },
    Done,
    Failed { reason: String },
}

/// What a path holds.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Listing {
    /// The path is a folder; otherwise `files` has the file itself, with an empty path.
    pub dir: bool,
    /// Relative to the listed folder, names separated by `/`.
    pub files: Vec<Item>,
    /// Every folder inside, relative the same way, parents first.
    pub dirs: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Item {
    pub path: String,
    pub size: u64,
}

impl Listing {
    pub fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// How far a transfer is. Shared with the window, which redraws from it.
#[derive(Debug, Default)]
pub struct Progress {
    pub bytes: AtomicU64,
    pub total: AtomicU64,
    pub files: AtomicU64,
    pub files_total: AtomicU64,
}

impl Progress {
    fn begin(&self, listing: &Listing) {
        self.total.store(listing.bytes(), Ordering::Relaxed);
        self.files_total.store(listing.files.len() as u64, Ordering::Relaxed);
    }

    /// Done so far, from 0 to 1.
    pub fn fraction(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            let files = self.files_total.load(Ordering::Relaxed);
            return if files == 0 {
                0.0
            } else {
                self.files.load(Ordering::Relaxed) as f32 / files as f32
            };
        }
        (self.bytes.load(Ordering::Relaxed) as f64 / total as f64).min(1.0) as f32
    }
}

// -------------------------------------------------------------------------------------------
// Messages: a big-endian u32 length, then JSON (as `protocol`'s frames).

async fn send_message<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, message: &T) -> Result<()> {
    let body = serde_json::to_vec(message)?;
    if body.len() > MAX_MESSAGE {
        bail!("mensagem grande demais ({} bytes)", body.len());
    }
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

async fn read_message<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.context("a transferência foi interrompida")?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_MESSAGE {
        bail!("mensagem grande demais ({len} bytes)");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.context("a transferência foi interrompida")?;
    serde_json::from_slice(&body).context("mensagem de transferência inválida")
}

/// Exactly `size` bytes from `r` to `w`; fewer is an error (the other side stopped).
async fn copy_exact<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    r: &mut R,
    w: &mut W,
    size: u64,
    progress: Option<&Progress>,
) -> Result<()> {
    let mut buf = vec![0u8; CHUNK];
    let mut left = size;
    while left > 0 {
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = r.read(&mut buf[..want]).await?;
        if n == 0 {
            bail!("a transferência parou em {} de {} bytes", size - left, size);
        }
        w.write_all(&buf[..n]).await?;
        left -= n as u64;
        if let Some(p) = progress {
            p.bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
    w.flush().await?;
    Ok(())
}

// -------------------------------------------------------------------------------------------
// Both sides

/// The files and folders under `root`, relative with `/`. Links to folders are not followed (no
/// loops); links to files are copied as the file. Names that are not UTF-8 are skipped.
pub fn walk(root: &Path) -> Result<Listing> {
    let mut listing = Listing {
        dir: true,
        ..Listing::default()
    };
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .with_context(|| format!("não foi possível listar {}", dir.display()))?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for entry in entries {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let Ok(kind) = entry.file_type() else { continue };
            let meta = if kind.is_symlink() {
                match std::fs::metadata(entry.path()) {
                    Ok(m) if m.is_file() => m,
                    _ => continue,
                }
            } else if kind.is_dir() {
                listing.dirs.push(child.clone());
                subdirs.push((entry.path(), child));
                continue;
            } else {
                match entry.metadata() {
                    Ok(m) if m.is_file() => m,
                    _ => continue,
                }
            };
            listing.files.push(Item {
                path: child,
                size: meta.len(),
            });
            if listing.files.len() + listing.dirs.len() > MAX_ENTRIES {
                bail!("a pasta tem mais de {MAX_ENTRIES} itens");
            }
        }
        // Reversed, so the stack visits them in name order.
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(listing)
}

/// A relative path that came from the other computer, as a path under the local folder: plain
/// names only, so it can never point outside it. (On Windows `\` and `:` would make a name a
/// path or a drive; elsewhere they are ordinary characters.)
fn safe_relative(rel: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        let special = part.contains('\0') || (cfg!(windows) && part.contains(['\\', ':']));
        if part.is_empty() || part == "." || part == ".." || special {
            bail!("nome inválido vindo do outro computador: {rel:?}");
        }
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        bail!("nome vazio vindo do outro computador");
    }
    Ok(out)
}

/// The last name in a path of either OS, fit to be a file name here.
pub fn file_name_of(path: &str) -> String {
    let name = path
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .chars()
        .filter(|c| !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'))
        .collect::<String>();
    let name = name.trim().trim_end_matches('.').to_string();
    if name.is_empty() || name == ".." {
        "download".into()
    } else {
        name
    }
}

/// `into/name`, or `name (1).ext`, `name (2).ext`… if that is taken.
pub fn unique_path(into: &Path, name: &str) -> PathBuf {
    let first = into.join(name);
    if !first.exists() {
        return first;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    (1..10_000)
        .map(|n| into.join(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

/// Where downloads go: this user's Downloads folder (as a browser), or the home folder's.
pub fn downloads_dir() -> PathBuf {
    match directories::UserDirs::new() {
        Some(dirs) => dirs
            .download_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| dirs.home_dir().join("Downloads")),
        None => std::env::temp_dir(),
    }
}

/// A path on the other computer joined with a relative path from a listing.
fn remote_join(dir: &str, rel: &str) -> String {
    format!("{}/{rel}", dir.trim_end_matches(['/', '\\']))
}

/// A hidden file next to `target` that becomes it on `commit`, or goes away if dropped first.
struct PartFile {
    path: PathBuf,
    done: bool,
}

impl PartFile {
    fn next_to(target: &Path) -> Self {
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let path = target.with_file_name(format!(".{name}.{:08x}.rcd-part", rand::random::<u32>()));
        Self { path, done: false }
    }

    fn commit(mut self, target: &Path) -> std::io::Result<()> {
        std::fs::rename(&self.path, target)?;
        self.done = true;
        Ok(())
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

// -------------------------------------------------------------------------------------------
// Host

/// The request a new stream opens with.
pub async fn read_request<R: AsyncRead + Unpin>(recv: &mut R) -> Result<Request> {
    read_message(recv).await
}

/// Answers `request` on its stream; the outcome is also the activity's.
pub async fn serve<R, W>(request: Request, recv: &mut R, send: &mut W, root: &Path) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let result = match request {
        Request::List { path } => list_here(&resolve(root, &path)).await.map(Reply::Listing),
        Request::Download { path } => return send_file(&resolve(root, &path), send).await,
        Request::Upload { path, size, access } => return receive_file(&resolve(root, &path), size, access, root, recv, send).await,
        Request::MakeDir { path, access } => make_dir(&resolve(root, &path), access, root).map(|()| Reply::Done),
    };
    match result {
        Ok(reply) => send_message(send, &reply).await,
        Err(e) => {
            let reason = format!("{e:#}");
            let _ = send_message(send, &Reply::Failed { reason: reason.clone() }).await;
            bail!(reason)
        }
    }
}

async fn list_here(path: &Path) -> Result<Listing> {
    let meta = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("{} não foi encontrado", path.display()))?;
    if meta.is_file() {
        return Ok(Listing {
            dir: false,
            files: vec![Item {
                path: String::new(),
                size: meta.len(),
            }],
            dirs: Vec::new(),
        });
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || walk(&path)).await?
}

async fn send_file<W: AsyncWrite + Unpin>(path: &Path, send: &mut W) -> Result<()> {
    let opened = async {
        let file = tokio::fs::File::open(path)
            .await
            .with_context(|| format!("não foi possível abrir {}", path.display()))?;
        let meta = file.metadata().await?;
        if !meta.is_file() {
            bail!("{} não é um arquivo", path.display());
        }
        Ok((file, meta.len()))
    };
    let (mut file, size) = match opened.await {
        Ok(v) => v,
        Err(e) => {
            let _ = send_message(send, &Reply::Failed { reason: format!("{e:#}") }).await;
            return Err(e);
        }
    };
    send_message(send, &Reply::Ready { size }).await?;
    copy_exact(&mut file, send, size, None).await
}

fn make_dir(path: &Path, access: Access, root: &Path) -> Result<()> {
    may_write(path, access, root)?;
    std::fs::create_dir_all(path).with_context(|| format!("não foi possível criar {}", path.display()))
}

fn may_write(path: &Path, access: Access, root: &Path) -> Result<()> {
    if crate::access::may_write(path, access, root).is_err() {
        bail!(
            "o modo de acesso \"{}\" não permite gravar em {}; escolha outro modo no menu ao lado da caixa de mensagem",
            access.label(),
            path.display()
        );
    }
    Ok(())
}

async fn receive_file<R, W>(target: &Path, size: u64, access: Access, root: &Path, recv: &mut R, send: &mut W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let prepared = async {
        may_write(target, access, root)?;
        if target.is_dir() {
            bail!("já existe uma pasta em {}", target.display());
        }
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("não foi possível criar {}", parent.display()))?;
        }
        let part = PartFile::next_to(target);
        let file = tokio::fs::File::create(&part.path)
            .await
            .with_context(|| format!("não foi possível gravar em {}", target.display()))?;
        Ok((part, file))
    };
    let (part, mut file) = match prepared.await {
        Ok(v) => v,
        Err(e) => {
            let _ = send_message(send, &Reply::Failed { reason: format!("{e:#}") }).await;
            return Err(e);
        }
    };
    send_message(send, &Reply::Ready { size }).await?;
    let written = async {
        copy_exact(recv, &mut file, size, None).await?;
        file.sync_all().await?;
        drop(file);
        // Replacing a file keeps its permissions (an executable stays executable).
        if let Ok(meta) = std::fs::metadata(target) {
            let _ = std::fs::set_permissions(&part.path, meta.permissions());
        }
        part.commit(target)
            .with_context(|| format!("não foi possível gravar em {}", target.display()))
    };
    match written.await {
        Ok(()) => send_message(send, &Reply::Done).await,
        Err(e) => {
            let _ = send_message(send, &Reply::Failed { reason: format!("{e:#}") }).await;
            Err(e)
        }
    }
}

// -------------------------------------------------------------------------------------------
// Controller

async fn exchange(session: &RemoteSession, request: &Request) -> Result<(quinn::SendStream, quinn::RecvStream, Reply)> {
    let (mut send, mut recv) = session.open_stream().await?;
    send_message(&mut send, request).await?;
    let reply = read_message(&mut recv).await?;
    if let Reply::Failed { reason } = reply {
        bail!(reason);
    }
    Ok((send, recv, reply))
}

/// What `path` on the host holds.
pub async fn list(session: &RemoteSession, path: &str) -> Result<Listing> {
    match exchange(session, &Request::List { path: path.into() }).await?.2 {
        Reply::Listing(listing) => Ok(listing),
        other => bail!("resposta inesperada do outro computador: {other:?}"),
    }
}

/// Copies `remote` (a file or a folder on the host) into the folder `into` here, under a name
/// not taken there yet, and returns that path. A folder that fails halfway keeps what arrived.
pub async fn download(session: &RemoteSession, remote: &str, into: &Path, progress: &Progress) -> Result<PathBuf> {
    let listing = list(session, remote).await?;
    progress.begin(&listing);
    tokio::fs::create_dir_all(into)
        .await
        .with_context(|| format!("não foi possível criar {}", into.display()))?;
    let dest = unique_path(into, &file_name_of(remote));
    if !listing.dir {
        fetch(session, remote, &dest, progress).await?;
        return Ok(dest);
    }
    tokio::fs::create_dir_all(&dest)
        .await
        .with_context(|| format!("não foi possível criar {}", dest.display()))?;
    for dir in &listing.dirs {
        let local = dest.join(safe_relative(dir)?);
        tokio::fs::create_dir_all(&local)
            .await
            .with_context(|| format!("não foi possível criar {}", local.display()))?;
    }
    let jobs = listing
        .files
        .iter()
        .map(|f| Ok::<_, anyhow::Error>((remote_join(remote, &f.path), dest.join(safe_relative(&f.path)?))))
        .collect::<Result<Vec<_>>>()?;
    futures_util::stream::iter(jobs.into_iter().map(Ok::<_, anyhow::Error>))
        .try_for_each_concurrent(PARALLEL, |(from, to)| async move { fetch(session, &from, &to, progress).await })
        .await?;
    Ok(dest)
}

async fn fetch(session: &RemoteSession, remote: &str, dest: &Path, progress: &Progress) -> Result<()> {
    let (mut send, mut recv, reply) = exchange(session, &Request::Download { path: remote.into() }).await?;
    let _ = send.finish();
    let Reply::Ready { size } = reply else {
        bail!("resposta inesperada do outro computador: {reply:?}");
    };
    let part = PartFile::next_to(dest);
    let mut file = tokio::fs::File::create(&part.path)
        .await
        .with_context(|| format!("não foi possível gravar {}", dest.display()))?;
    copy_exact(&mut recv, &mut file, size, Some(progress))
        .await
        .with_context(|| remote.to_string())?;
    file.sync_all().await?;
    drop(file);
    part.commit(dest)
        .with_context(|| format!("não foi possível gravar {}", dest.display()))?;
    progress.files.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// Copies `locals` (files and folders here) into the folder `remote_dir` on the host, under the
/// session's access mode. Existing files with the same name are replaced. Returns how many
/// files were sent.
pub async fn upload(session: &RemoteSession, locals: &[PathBuf], remote_dir: &str, progress: &Progress) -> Result<u64> {
    let access = session.access();
    // (local file, remote path) for every file, and the remote folders to make first.
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut all = Listing::default();
    for local in locals {
        let name = local
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| format!("o nome de {} não é UTF-8", local.display()))?
            .to_string();
        let target = remote_join(remote_dir, &name);
        let meta = tokio::fs::metadata(local)
            .await
            .with_context(|| format!("não foi possível ler {}", local.display()))?;
        if meta.is_dir() {
            let root = local.clone();
            let listing = tokio::task::spawn_blocking(move || walk(&root)).await??;
            dirs.push(target.clone());
            dirs.extend(listing.dirs.iter().map(|d| remote_join(&target, d)));
            for f in listing.files {
                let from = f.path.split('/').fold(local.clone(), |p, name| p.join(name));
                files.push((from, remote_join(&target, &f.path), f.size));
                all.files.push(f);
            }
        } else {
            files.push((local.clone(), target, meta.len()));
            all.files.push(Item {
                path: name,
                size: meta.len(),
            });
        }
    }
    progress.begin(&all);
    for dir in dirs {
        exchange(session, &Request::MakeDir { path: dir, access }).await?;
    }
    let count = files.len() as u64;
    futures_util::stream::iter(files.into_iter().map(Ok::<_, anyhow::Error>))
        .try_for_each_concurrent(PARALLEL, |(from, to, size)| async move {
            put(session, &from, &to, size, access, progress).await
        })
        .await?;
    Ok(count)
}

async fn put(session: &RemoteSession, local: &Path, remote: &str, size: u64, access: Access, progress: &Progress) -> Result<()> {
    let mut file = tokio::fs::File::open(local)
        .await
        .with_context(|| format!("não foi possível ler {}", local.display()))?;
    // The size now, in case the file changed since it was listed.
    let size = file.metadata().await.map(|m| m.len()).unwrap_or(size);
    let request = Request::Upload {
        path: remote.into(),
        size,
        access,
    };
    let (mut send, mut recv, _) = exchange(session, &request).await?;
    copy_exact(&mut file, &mut send, size, Some(progress))
        .await
        .with_context(|| local.display().to_string())?;
    let _ = send.finish();
    match read_message(&mut recv).await? {
        Reply::Done => {
            progress.files.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        Reply::Failed { reason } => bail!(reason),
        other => bail!("resposta inesperada do outro computador: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_the_other_side_stay_inside() {
        assert_eq!(safe_relative("a/b.txt").unwrap(), Path::new("a").join("b.txt"));
        for bad in ["", "../x", "a/../b", "/abs", "a//b", "./a", "a\0b"] {
            assert!(safe_relative(bad).is_err(), "{bad:?}");
        }
        if cfg!(windows) {
            assert!(safe_relative("C:/x").is_err());
            assert!(safe_relative("a\\..\\..\\b").is_err());
        }
        assert_eq!(file_name_of("/home/u/notes.md"), "notes.md");
        assert_eq!(file_name_of("C:\\Users\\u\\Docs\\"), "Docs");
        assert_eq!(file_name_of("C:\\"), "C");
        assert_eq!(file_name_of("/"), "download");
        assert_eq!(file_name_of("a/.."), "download");
        assert_eq!(remote_join("C:\\work\\", "a/b"), "C:\\work/a/b");
        assert_eq!(remote_join("/", "a"), "/a");
    }

    #[test]
    fn taken_names_get_a_number() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(unique_path(dir.path(), "a.txt"), dir.path().join("a.txt"));
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        assert_eq!(unique_path(dir.path(), "a.txt"), dir.path().join("a (1).txt"));
        std::fs::write(dir.path().join("a (1).txt"), "").unwrap();
        assert_eq!(unique_path(dir.path(), "a.txt"), dir.path().join("a (2).txt"));
        std::fs::create_dir(dir.path().join("pasta")).unwrap();
        assert_eq!(unique_path(dir.path(), "pasta"), dir.path().join("pasta (1)"));
        std::fs::write(dir.path().join(".env"), "").unwrap();
        assert_eq!(unique_path(dir.path(), ".env"), dir.path().join(".env (1)"));
    }

    #[test]
    fn walks_files_and_folders_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("b/inner")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join("a.txt"), "12345").unwrap();
        std::fs::write(root.join("b/inner/c.bin"), [0u8; 3]).unwrap();
        let listing = walk(root).unwrap();
        assert!(listing.dir);
        // Every folder after its parent.
        assert_eq!(listing.dirs, ["b", "empty", "b/inner"]);
        assert_eq!(
            listing.files,
            [
                Item {
                    path: "a.txt".into(),
                    size: 5
                },
                Item {
                    path: "b/inner/c.bin".into(),
                    size: 3
                }
            ]
        );
        assert_eq!(listing.bytes(), 8);
    }

    #[test]
    fn a_dropped_part_file_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.txt");
        let part = PartFile::next_to(&target);
        std::fs::write(&part.path, "half").unwrap();
        let path = part.path.clone();
        drop(part);
        assert!(!path.exists());
        let part = PartFile::next_to(&target);
        std::fs::write(&part.path, "all").unwrap();
        part.commit(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "all");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn messages_and_exact_copies() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        send_message(&mut a, &Request::List { path: "x".into() }).await.unwrap();
        assert_eq!(read_request(&mut b).await.unwrap(), Request::List { path: "x".into() });

        let progress = Progress::default();
        progress.total.store(10, Ordering::Relaxed);
        let mut out = Vec::new();
        copy_exact(&mut &b"0123456789extra"[..], &mut out, 10, Some(&progress))
            .await
            .unwrap();
        assert_eq!(out, b"0123456789");
        assert_eq!(progress.fraction(), 1.0);
        // The other side stopped early.
        assert!(copy_exact(&mut &b"0123"[..], &mut Vec::new(), 10, None).await.is_err());
    }
}
