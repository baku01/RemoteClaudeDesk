//! The operations Claude runs on the host. Their output formats follow DeepSeek Harness's
//! tools (numbered lines for `read`, exact snippets for `edit`), which Claude handles well.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;

use crate::powershell;
use crate::protocol::{Access, Image, Op};
use crate::text::{self, Encoding};

const DEFAULT_READ_LIMIT: usize = 2000;
const MAX_LINE_CHARS: usize = 2000;
const MAX_OUTPUT_CHARS: usize = 100_000;
const MAX_LIST_ENTRIES: usize = 1000;
const MAX_RAW_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_BASH_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_BASH_TIMEOUT: Duration = Duration::from_secs(600);
/// After the shell exits, how long its output pipes may stay open (see `bash`).
const DETACHED_GRACE: Duration = Duration::from_millis(500);

/// Result of an op: `ok == false` becomes an `is_error` tool result.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    pub output: String,
    /// Goes to Claude after `output` (screenshots).
    pub image: Option<Image>,
}

impl Outcome {
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            ok: true,
            output: output.into(),
            image: None,
        }
    }
    pub fn err(output: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: output.into(),
            image: None,
        }
    }
}

/// Runs `op` with relative paths resolved against `root`. Screen ops need the session's
/// `screen::Screen` and are answered by `host` instead.
/// Runs `op` if `access` allows it (see `access::check`).
pub async fn execute(op: Op, root: &Path, access: Access) -> Outcome {
    if let Err(refusal) = crate::access::check(&op, access, root) {
        return Outcome::err(refusal);
    }
    match op {
        Op::Read { path, offset, limit } => read(&resolve(root, &path), offset, limit).await,
        Op::Grep {
            pattern,
            path,
            include,
            literal,
            ignore_case,
            limit,
        } => {
            let dir = resolve(root, &path);
            blocking(move || {
                let q = crate::search::GrepQuery {
                    pattern: &pattern,
                    include: include.as_deref(),
                    literal,
                    ignore_case,
                    limit,
                };
                crate::search::grep(&dir, &q)
            })
            .await
        }
        Op::Glob { pattern, path, limit } => {
            let dir = resolve(root, &path);
            blocking(move || crate::search::glob(&dir, &pattern, limit)).await
        }
        Op::XlsxRead { path, sheet, range, query } => {
            let path = resolve(root, &path);
            blocking(move || crate::office::xlsx_read(&path, sheet.as_deref(), range.as_deref(), query.as_deref())).await
        }
        Op::XlsxWrite { path, sheet, cells } => {
            let path = resolve(root, &path);
            blocking(move || crate::office::xlsx_write(&path, sheet.as_deref(), &cells)).await
        }
        Op::DocxWrite {
            path,
            mode,
            content,
            old_text,
        } => {
            let path = resolve(root, &path);
            blocking(move || crate::office::docx_write(&path, mode, &content, old_text.as_deref())).await
        }
        Op::Write { path, content } => write(&resolve(root, &path), &content).await,
        Op::Edit {
            path,
            old_string,
            new_string,
            replace_all,
        } => edit(&resolve(root, &path), &old_string, &new_string, replace_all).await,
        Op::Bash { command, timeout_ms } => bash(&command, root, timeout_ms, access).await,
        Op::List { path } => list(&resolve(root, &path)).await,
        Op::ReadRaw { path } => read_raw(&resolve(root, &path)).await,
        Op::ListEntries { path } => list_entries(&resolve(root, &path)).await,
        Op::ScreenState { .. } | Op::Screenshot { .. } | Op::ScreenAct { .. } => {
            Outcome::err("screen control is not available in this session")
        }
    }
}

/// File work that blocks (parsing a workbook, walking a tree) off the async threads.
async fn blocking(work: impl FnOnce() -> anyhow::Result<String> + Send + 'static) -> Outcome {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(text)) => Outcome::ok(text),
        Ok(Err(e)) => Outcome::err(format!("{e:#}")),
        Err(e) => Outcome::err(format!("the operation failed: {e}")),
    }
}

pub async fn read_raw(path: &Path) -> Outcome {
    match tokio::fs::metadata(path).await {
        Ok(m) if m.is_dir() => return Outcome::err(format!("{} is a directory", path.display())),
        Ok(m) if m.len() > MAX_RAW_BYTES => return Outcome::err(format!("{} is too large to show ({} bytes)", path.display(), m.len())),
        Ok(_) => {}
        Err(e) => return Outcome::err(format!("cannot read {}: {e}", path.display())),
    }
    match tokio::fs::read(path).await {
        Ok(bytes) => match text::decode(bytes) {
            Some((text, _)) => Outcome::ok(text.strip_prefix('\u{feff}').unwrap_or(&text)),
            None => Outcome::err(format!("{} is a binary file", path.display())),
        },
        Err(e) => Outcome::err(format!("cannot read {}: {e}", path.display())),
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq)]
pub struct DirEntry {
    pub name: String,
    pub dir: bool,
}

pub async fn list_entries(path: &Path) -> Outcome {
    let mut dir = match tokio::fs::read_dir(path).await {
        Ok(d) => d,
        Err(e) => return Outcome::err(format!("cannot list {}: {e}", path.display())),
    };
    let mut entries = Vec::new();
    while let Ok(Some(entry)) = dir.next_entry().await {
        // Follows symlinks, so a linked directory opens like a directory.
        let dir = tokio::fs::metadata(entry.path()).await.map(|m| m.is_dir()).unwrap_or(false);
        entries.push(DirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            dir,
        });
    }
    entries.sort_by_key(|e| (!e.dir, e.name.to_lowercase()));
    entries.truncate(MAX_LIST_ENTRIES);
    Outcome::ok(serde_json::to_string(&entries).unwrap_or_default())
}

pub fn resolve(root: &Path, path: &str) -> PathBuf {
    let path = path.trim();
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = directories::BaseDirs::new() {
            return home.home_dir().join(rest);
        }
    }
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

pub async fn read(path: &Path, offset: Option<usize>, limit: Option<usize>) -> Outcome {
    let size = match tokio::fs::metadata(path).await {
        Ok(m) if m.is_dir() => return list(path).await,
        Ok(m) => m.len(),
        Err(e) => return Outcome::err(format!("cannot read {}: {e}", path.display())),
    };
    if is_image(path).await {
        return read_image(path, size).await;
    }
    let mislabeled = has_image_extension(path);
    // Workbooks, Word and PDF as text, paged like any file.
    let owned = path.to_path_buf();
    // A parser that panics (pdf-extract can, on malformed PDFs) is an error, not a plain-text file.
    let office = match tokio::task::spawn_blocking(move || crate::office::text_of(&owned)).await {
        Ok(office) => office,
        Err(e) => return Outcome::err(format!("cannot read the text of {}: {e}", path.display())),
    };
    let text: String = match office {
        Some(Ok(text)) => text,
        Some(Err(e)) => return Outcome::err(format!("{e:#}")),
        None => {
            let bytes = match tokio::fs::read(path).await {
                Ok(b) => b,
                Err(e) => return Outcome::err(format!("cannot read {}: {e}", path.display())),
            };
            let head = bytes[..bytes.len().min(8)].to_vec();
            match text::decode(bytes) {
                Some((text, _)) => text,
                None if mislabeled => return Outcome::err(format!("{}{}", path.display(), not_an_image(&head))),
                None => return Outcome::err(format!("{} is a binary file ({size} bytes)", path.display())),
            }
        }
    };
    // Lines are shown without their \r; `edit` maps LF snippets back onto CRLF files.
    // A byte order mark is invisible, and would end up in a copied snippet.
    let lines: Vec<&str> = text.strip_prefix('\u{feff}').unwrap_or(&text).lines().collect();
    let total = lines.len();
    let start = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(DEFAULT_READ_LIMIT).max(1);
    if start > total.max(1) {
        return Outcome::err(format!("offset {start} is past the end of {} ({total} lines)", path.display()));
    }
    let end = (start - 1 + limit).min(total);

    let mut out = format!("<path>{}</path>\n<type>file</type>\n<content>\n", path.display());
    for (i, line) in lines[start - 1..end].iter().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let shown: String = line.chars().take(MAX_LINE_CHARS).collect();
        out.push_str(&format!("{}: {shown}\n", start + i));
    }
    if end < total || start > 1 {
        out.push_str(&format!(
            "\n(Showing lines {start}-{end} of {total}. Use offset={} to continue.)\n</content>\n",
            end + 1
        ));
    } else {
        out.push_str(&format!("\n(End of file - total {total} lines)\n</content>\n"));
    }
    if mislabeled {
        out.push_str(&format!("\nNote: {}{}\n", path.display(), not_an_image(text.as_bytes())));
    }
    Outcome::ok(out)
}

/// A name that promises an image (Claude Code's check: then a file that is not one is
/// explained, not just called binary).
fn has_image_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"].contains(&e.to_ascii_lowercase().as_str()))
}

fn not_an_image(bytes: &[u8]) -> String {
    let head: Vec<String> = bytes.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!(
        " has an image extension but its content is not a PNG, JPEG, GIF, WebP, BMP or TIFF image (it starts with {}). \
         This usually means a download saved an error or login page instead of the image.",
        head.join(" ")
    )
}

/// Whether the file starts like an image `images` reads; the name does not matter.
async fn is_image(path: &Path) -> bool {
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return false;
    };
    let mut header = [0u8; 32];
    let mut filled = 0;
    while filled < header.len() {
        match file.read(&mut header[filled..]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => filled += n,
        }
    }
    crate::images::sniff(&header[..filled]).is_some()
}

/// An image file as Claude sees it: a line about it, and the image itself (see `images`).
async fn read_image(path: &Path, size: u64) -> Outcome {
    if size > crate::images::MAX_FILE_BYTES {
        return Outcome::err(format!(
            "{} is too large to read as an image ({}; the limit is {})",
            path.display(),
            crate::images::size_label(size as usize),
            crate::images::size_label(crate::images::MAX_FILE_BYTES as usize)
        ));
    }
    let bytes = match tokio::fs::read(path).await {
        Ok(b) => b,
        Err(e) => return Outcome::err(format!("cannot read {}: {e}", path.display())),
    };
    let label = path.display().to_string();
    // Decoding and re-encoding take a while for a large photo, and a malformed file may panic.
    match tokio::task::spawn_blocking(move || crate::images::prepare(&bytes)).await {
        Ok(Ok(prepared)) => Outcome {
            ok: true,
            output: prepared.describe(&label),
            image: Some(prepared.image),
        },
        Ok(Err(e)) => Outcome::err(format!("cannot read the image {label}: {e:#}")),
        Err(e) => Outcome::err(format!("cannot read the image {label}: {e}")),
    }
}

pub async fn write(path: &Path, content: &str) -> Outcome {
    if let Some(parent) = path.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            return Outcome::err(format!("cannot create {}: {e}", parent.display()));
        }
    }
    let existed = tokio::fs::metadata(path).await.is_ok();
    match tokio::fs::write(path, powershell::file_bytes(path, content).as_bytes()).await {
        Ok(()) => Outcome::ok(format!(
            "{} {} ({} bytes)",
            if existed { "Overwrote" } else { "Created" },
            path.display(),
            content.len()
        )),
        Err(e) => Outcome::err(format!("cannot write {}: {e}", path.display())),
    }
}

pub async fn edit(path: &Path, old: &str, new: &str, replace_all: bool) -> Outcome {
    if old.is_empty() {
        return Outcome::err("old_string is empty; use write to create a file");
    }
    if old == new {
        return Outcome::err("old_string and new_string are identical");
    }
    let (text, encoding) = match tokio::fs::read(path).await.map(text::decode) {
        Ok(Some(decoded)) => decoded,
        Ok(None) => return Outcome::err(format!("{} is a binary file", path.display())),
        Err(e) => return Outcome::err(format!("cannot read {}: {e}", path.display())),
    };
    // Files with CRLF endings: `read` showed them as LF, so match and write in CRLF.
    let (old, new) = if !text.contains(old) && text.contains("\r\n") && old.contains('\n') {
        (crlf(old), crlf(new))
    } else {
        (old.to_string(), new.to_string())
    };
    let count = text.matches(old.as_str()).count();
    if count == 0 {
        return Outcome::err(format!(
            "old_string not found in {}. Read the file again and copy the text exactly.",
            path.display()
        ));
    }
    if count > 1 && !replace_all {
        return Outcome::err(format!(
            "old_string occurs {count} times in {}. Include more surrounding context, or set replace_all.",
            path.display()
        ));
    }
    let updated = if replace_all {
        text.replace(&old, &new)
    } else {
        text.replacen(&old, &new, 1)
    };
    // Saved as it was, for the programs that read it; as UTF-8 only if the new text needs it.
    let (bytes, note) = match encoding {
        Encoding::Utf8 => (powershell::file_bytes(path, &updated).as_bytes().to_vec(), ""),
        _ => match text::encode(&updated, encoding) {
            Some(bytes) => (bytes, ""),
            None => (
                powershell::file_bytes(path, &updated).as_bytes().to_vec(),
                ". The file was in Windows-1252, which lacks a character of the new text, so it is now UTF-8",
            ),
        },
    };
    match tokio::fs::write(path, bytes).await {
        Ok(()) => Outcome::ok(format!(
            "Edited {} ({} replacement{}){note}",
            path.display(),
            if replace_all { count } else { 1 },
            if replace_all && count != 1 { "s" } else { "" }
        )),
        Err(e) => Outcome::err(format!("cannot write {}: {e}", path.display())),
    }
}

fn crlf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// The shell `bash` commands run in: the user's shell on macOS/Linux, PowerShell on Windows
/// (and which one).
pub fn shell_name() -> String {
    if cfg!(windows) {
        powershell::shell().name().into()
    } else {
        unix_shell()
    }
}

fn unix_shell() -> String {
    std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            "/bin/zsh".into()
        } else {
            "/bin/sh".into()
        }
    })
}

/// macOS's sandbox (Seatbelt, as Codex uses it): everything as usual except writing files, which
/// is limited to the terminal devices and, for `WorkspaceWrite`, the session folder and the
/// temporary folders. Later rules win, so the allows below override the deny.
const SEATBELT_PROFILE: &str = r#"(version 1)
(allow default)
(deny file-write*)
(allow file-write* (literal "/dev/null") (literal "/dev/zero") (regex #"^/dev/(tty|fd/|ptmx|ttys|dtracehelper)"))
"#;
const SEATBELT_WORKSPACE: &str = r#"(allow file-write* (subpath (param "ROOT")) (subpath (param "TMP")) (subpath "/private/tmp"))
"#;

/// The environment the user's login shell sets up (PATH from the profile, mainly), read once.
static LOGIN_ENV: std::sync::OnceLock<Option<Vec<(String, String)>>> = std::sync::OnceLock::new();

/// Runs the login shell once, unconfined (it is the user's own profile, not a command from
/// Claude), and keeps its environment; `None` if that fails, and commands then run with the
/// app's environment.
fn login_env() -> Option<Vec<(String, String)>> {
    const MARK: &str = "\0RCD-ENV\0";
    let mut child = std::process::Command::new(unix_shell())
        .args(["-lc", "printf '\\0RCD-ENV\\0'; env -0"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = Vec::new();
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        use std::io::Read as _;
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let started = std::time::Instant::now();
    while child.try_wait().ok()?.is_none() {
        if started.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = String::from_utf8_lossy(&reader.join().ok()?).into_owned();
    let (_, vars) = out.split_once(MARK)?;
    let env: Vec<(String, String)> = vars
        .split('\0')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    env.iter().any(|(k, _)| k == "PATH").then_some(env)
}

/// The login shell's environment (see `login_env`), read on first use. Blocks while the shell
/// runs (up to 10 s): call it off the async threads.
pub(crate) fn login_environment() -> Option<&'static [(String, String)]> {
    if cfg!(windows) {
        return None;
    }
    LOGIN_ENV.get_or_init(login_env).as_deref()
}

/// The command in the user's shell (macOS and Linux; for Windows see `powershell`).
fn shell_command(command: &str, cwd: &Path, access: Access) -> tokio::process::Command {
    if cfg!(target_os = "macos") && access < Access::FullAccess {
        let mut profile = SEATBELT_PROFILE.to_string();
        let mut c = tokio::process::Command::new("/usr/bin/sandbox-exec");
        if access == Access::WorkspaceWrite {
            profile.push_str(SEATBELT_WORKSPACE);
            let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
            // The user's temporary folder's parent also holds its caches (`.../C`).
            let tmp = real(&std::env::temp_dir());
            let tmp = tmp
                .parent()
                .filter(|p| p.starts_with("/private/var/folders"))
                .map_or(tmp.clone(), Path::to_path_buf);
            c.arg("-D").arg(format!("ROOT={}", real(cwd).display()));
            c.arg("-D").arg(format!("TMP={}", tmp.display()));
        }
        // Not a login shell: the profile ran once, outside (`login_env`), so whatever it writes
        // (pyenv's shims, history) does not fail into every command's output.
        c.arg("-p").arg(profile).arg(unix_shell()).args(["-c", command]);
        if let Some(env) = LOGIN_ENV.get().and_then(Option::as_ref) {
            c.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
        }
        c
    } else {
        // A login shell, so a host app started from the Dock/Finder still gets the user's PATH.
        let mut c = tokio::process::Command::new(unix_shell());
        c.args(["-lc", command]);
        c
    }
}

/// A pipe read to its end on its own task, so the reader can stop waiting and keep what came.
struct Drain {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    task: tokio::task::JoinHandle<()>,
}

fn drain(mut pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static) -> Drain {
    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = buf.clone();
    let task = tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut chunk).await {
            sink.lock().unwrap().extend_from_slice(&chunk[..n]);
        }
    });
    Drain { buf, task }
}

impl Drain {
    async fn finish(&mut self) -> Vec<u8> {
        let _ = (&mut self.task).await;
        self.partial()
    }

    fn partial(&self) -> Vec<u8> {
        self.buf.lock().unwrap().clone()
    }
}

impl Drop for Drain {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn bash(command: &str, cwd: &Path, timeout_ms: Option<u64>, access: Access) -> Outcome {
    let timeout = timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_BASH_TIMEOUT)
        .min(MAX_BASH_TIMEOUT);
    if cfg!(target_os = "macos") && access < Access::FullAccess && LOGIN_ENV.get().is_none() {
        let env = tokio::task::spawn_blocking(login_env).await.ok().flatten();
        let _ = LOGIN_ENV.set(env);
    }
    // Windows: the command as a script file, there until this returns or is dropped.
    let script = if cfg!(windows) {
        match powershell::Script::new(command) {
            Ok(script) => Some(script),
            Err(e) => return Outcome::err(format!("cannot save the command to run it: {e}")),
        }
    } else {
        None
    };
    let mut cmd = match &script {
        Some(script) => script.command(powershell::shell()),
        None => shell_command(command, cwd, access),
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::err(format!("cannot start {}: {e}", shell_name())),
    };
    let mut stdout = drain(child.stdout.take().unwrap());
    let mut stderr = drain(child.stderr.take().unwrap());
    let collect = async {
        let status = child.wait().await?;
        // A program the command left running (`app &`, a GUI program on Windows) inherited
        // the pipes and holds them open; the command itself is over, so stop listening.
        let finished = tokio::time::timeout(DETACHED_GRACE, async { (stdout.finish().await, stderr.finish().await) }).await;
        let (out, err, detached) = match finished {
            Ok((out, err)) => (out, err, false),
            Err(_) => (stdout.partial(), stderr.partial(), true),
        };
        Ok::<_, std::io::Error>((out, err, status, detached))
    };
    match tokio::time::timeout(timeout, collect).await {
        Err(_) => Outcome::err(format!("command timed out after {} s and was killed", timeout.as_secs())),
        Ok(Err(e)) => Outcome::err(format!("command failed: {e}")),
        Ok(Ok((out, err, status, detached))) => {
            let mut text = text::decode_output(&out);
            if detached {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("[a program started by this command is still running; its later output is not captured]\n");
            }
            let err = text::decode_output(&err);
            if !err.trim().is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("[stderr]\n");
                text.push_str(&err);
            }
            let code = script.as_ref().and_then(powershell::Script::exit_code).or(status.code());
            if code != Some(0) {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&match code {
                    Some(c) => format!("[exit code {c}]"),
                    None => "[terminated by a signal]".into(),
                });
            }
            if text.is_empty() {
                text = "(no output)".into();
            }
            Outcome {
                ok: code == Some(0),
                output: truncate_middle(&text, MAX_OUTPUT_CHARS),
                image: None,
            }
        }
    }
}

pub async fn list(path: &Path) -> Outcome {
    let mut dir = match tokio::fs::read_dir(path).await {
        Ok(d) => d,
        Err(e) => return Outcome::err(format!("cannot list {}: {e}", path.display())),
    };
    let mut entries = Vec::new();
    while let Ok(Some(entry)) = dir.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
        entries.push(if is_dir { format!("{name}/") } else { name });
    }
    entries.sort_by_key(|e| (!e.ends_with('/'), e.to_lowercase()));
    let total = entries.len();
    entries.truncate(MAX_LIST_ENTRIES);
    let mut out = format!("{}\n", path.display());
    for e in &entries {
        out.push_str("  ");
        out.push_str(e);
        out.push('\n');
    }
    if total > MAX_LIST_ENTRIES {
        out.push_str(&format!("({} more entries not shown)\n", total - MAX_LIST_ENTRIES));
    }
    if total == 0 {
        out.push_str("(empty)\n");
    }
    Outcome::ok(out)
}

/// Keeps the start and the end, where errors and summaries usually are.
pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let half = max_chars / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(count - half).collect();
    format!("{head}\n\n[... {} characters omitted ...]\n\n{tail}", count - 2 * half)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reading_an_image_gives_claude_the_image() {
        let dir = tempfile::tempdir().unwrap();
        // Recognized by its content, whatever the name says.
        let path = dir.path().join("picture.dat");
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(3, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&path, png.get_ref()).unwrap();

        let out = read(&path, None, None).await;
        assert!(out.ok, "{}", out.output);
        assert!(out.output.contains("PNG, 3x2"), "{}", out.output);
        let image = out.image.expect("the image itself");
        assert_eq!(image.media_type, "image/png");
        assert_eq!(image.bytes().unwrap(), *png.get_ref());

        // Not an image: read as text, without one.
        std::fs::write(&path, "plain text\n").unwrap();
        let out = read(&path, None, None).await;
        assert!(out.ok && out.image.is_none(), "{}", out.output);
    }

    #[tokio::test]
    async fn read_edit_write_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            execute(
                Op::Write {
                    path: "sub/a.txt".into(),
                    content: "one\ntwo\ntwo\n".into()
                },
                root,
                Access::FullAccess
            )
            .await
            .ok
        );

        let r = execute(
            Op::Read {
                path: "sub/a.txt".into(),
                offset: None,
                limit: None,
            },
            root,
            Access::FullAccess,
        )
        .await;
        assert!(r.ok);
        assert!(
            r.output
                .ends_with("<content>\n1: one\n2: two\n3: two\n\n(End of file - total 3 lines)\n</content>\n"),
            "{}",
            r.output
        );

        let window = execute(
            Op::Read {
                path: "sub/a.txt".into(),
                offset: Some(2),
                limit: Some(1),
            },
            root,
            Access::FullAccess,
        )
        .await;
        assert!(
            window
                .output
                .contains("2: two\n\n(Showing lines 2-2 of 3. Use offset=3 to continue.)"),
            "{}",
            window.output
        );

        let ambiguous = execute(
            Op::Edit {
                path: "sub/a.txt".into(),
                old_string: "two".into(),
                new_string: "2".into(),
                replace_all: false,
            },
            root,
            Access::FullAccess,
        )
        .await;
        assert!(!ambiguous.ok);
        assert!(
            execute(
                Op::Edit {
                    path: "sub/a.txt".into(),
                    old_string: "two".into(),
                    new_string: "2".into(),
                    replace_all: true
                },
                root,
                Access::FullAccess
            )
            .await
            .ok
        );
        assert_eq!(std::fs::read_to_string(root.join("sub/a.txt")).unwrap(), "one\n2\n2\n");

        let listing = execute(Op::List { path: ".".into() }, root, Access::FullAccess).await;
        assert!(listing.output.contains("  sub/\n"), "{}", listing.output);
    }

    #[tokio::test]
    async fn edit_crlf_file_with_lf_snippet() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("w.txt");
        std::fs::write(&file, "a\r\nb\r\nc\r\n").unwrap();
        let r = edit(&file, "a\nb", "a\nB", false).await;
        assert!(r.ok, "{}", r.output);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\r\nB\r\nc\r\n");
    }

    /// Files saved by old Windows programs: accents are read, and survive an edit.
    #[tokio::test]
    async fn ansi_files_are_read_and_edited_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("w.txt");
        std::fs::write(&file, b"a\xe7\xe3o \x97 um\r\n").unwrap();
        assert_eq!(read_raw(&file).await.output, "ação — um\r\n");
        assert!(read(&file, None, None).await.output.contains("1: ação — um\n"));
        let r = edit(&file, "um", "é", false).await;
        assert!(r.ok, "{}", r.output);
        assert_eq!(std::fs::read(&file).unwrap(), b"a\xe7\xe3o \x97 \xe9\r\n");
        let r = edit(&file, "é", "日本", false).await;
        assert!(r.output.contains("now UTF-8"), "{}", r.output);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "ação — 日本\r\n");
    }

    #[tokio::test]
    async fn bash_reports_exit_code_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = if cfg!(windows) {
            "Write-Output hi; Write-Error oops; exit 3"
        } else {
            "echo hi; echo oops >&2; exit 3"
        };
        let r = bash(cmd, dir.path(), None, Access::FullAccess).await;
        assert!(!r.ok);
        assert!(r.output.starts_with("hi"), "{}", r.output);
        assert!(r.output.contains("[stderr]"), "{}", r.output);
        assert!(r.output.ends_with("[exit code 3]"), "{}", r.output);
    }

    /// The sandbox keeps writes in the session folder, or blocks them all in read-only mode.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn bash_is_confined_on_macos() {
        let root = crate::access::test_dir();
        let outside = crate::access::test_dir();
        let target = outside.path().join("escaped.txt");
        let cmd = format!("echo in > inside.txt; echo out > '{}'; cat inside.txt", target.display());

        let r = bash(&cmd, root.path(), None, Access::WorkspaceWrite).await;
        assert!(root.path().join("inside.txt").exists(), "{}", r.output);
        assert!(!target.exists(), "wrote outside the folder: {}", r.output);
        assert!(r.output.contains("not permitted"), "{}", r.output);

        std::fs::remove_file(root.path().join("inside.txt")).unwrap();
        let r = bash(&cmd, root.path(), None, Access::ReadOnly).await;
        assert!(!root.path().join("inside.txt").exists(), "{}", r.output);
        let r = bash("ls", root.path(), None, Access::ReadOnly).await;
        assert!(r.ok, "reading still works: {}", r.output);

        let r = bash(&cmd, root.path(), None, Access::FullAccess).await;
        assert!(target.exists(), "{}", r.output);
    }

    /// A program left running holds the pipes; the command still ends when its shell does.
    #[cfg(unix)]
    #[tokio::test]
    async fn bash_returns_when_a_started_program_keeps_running() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let r = bash("sleep 30 & echo started", dir.path(), Some(20_000), Access::FullAccess).await;
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
        assert!(r.ok, "{}", r.output);
        assert!(r.output.starts_with("started"), "{}", r.output);
        assert!(r.output.contains("still running"), "{}", r.output);
    }
}
