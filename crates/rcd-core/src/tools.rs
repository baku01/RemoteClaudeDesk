//! The operations Claude runs on the host. Their output formats follow DeepSeek Harness's
//! tools, because the local Claude Code proxy recognizes them: a whole-file `read` in this
//! format is compressed into an outline with the original line numbers, repeated reads are
//! deduplicated, and `edit`/`write`/windowed reads always reach the model exactly.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;

use crate::protocol::{Image, Op};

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
pub async fn execute(op: Op, root: &Path) -> Outcome {
    match op {
        Op::Read { path, offset, limit } => read(&resolve(root, &path), offset, limit).await,
        Op::Write { path, content } => write(&resolve(root, &path), &content).await,
        Op::Edit {
            path,
            old_string,
            new_string,
            replace_all,
        } => edit(&resolve(root, &path), &old_string, &new_string, replace_all).await,
        Op::Bash { command, timeout_ms } => bash(&command, root, timeout_ms).await,
        Op::List { path } => list(&resolve(root, &path)).await,
        Op::ReadRaw { path } => read_raw(&resolve(root, &path)).await,
        Op::ListEntries { path } => list_entries(&resolve(root, &path)).await,
        Op::ScreenState { .. } | Op::Screenshot { .. } | Op::ScreenAct { .. } => {
            Outcome::err("screen control is not available in this session")
        }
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
        Ok(bytes) if bytes[..bytes.len().min(8192)].contains(&0) => Outcome::err(format!("{} is a binary file", path.display())),
        Ok(bytes) => Outcome::ok(String::from_utf8_lossy(&bytes).into_owned()),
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
    match tokio::fs::metadata(path).await {
        Ok(m) if m.is_dir() => return list(path).await,
        Ok(_) => {}
        Err(e) => return Outcome::err(format!("cannot read {}: {e}", path.display())),
    }
    let bytes = match tokio::fs::read(path).await {
        Ok(b) => b,
        Err(e) => return Outcome::err(format!("cannot read {}: {e}", path.display())),
    };
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Outcome::err(format!("{} is a binary file ({} bytes)", path.display(), bytes.len()));
    }
    let text = String::from_utf8_lossy(&bytes);
    // Lines are shown without their \r; `edit` maps LF snippets back onto CRLF files.
    let lines: Vec<&str> = text.lines().collect();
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
    Outcome::ok(out)
}

pub async fn write(path: &Path, content: &str) -> Outcome {
    if let Some(parent) = path.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            return Outcome::err(format!("cannot create {}: {e}", parent.display()));
        }
    }
    let existed = tokio::fs::metadata(path).await.is_ok();
    match tokio::fs::write(path, content).await {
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
    let text = match tokio::fs::read_to_string(path).await {
        Ok(t) => t,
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
    match tokio::fs::write(path, updated).await {
        Ok(()) => Outcome::ok(format!(
            "Edited {} ({} replacement{})",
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

/// The shell `bash` commands run in: the user's shell on macOS/Linux, PowerShell on Windows.
pub fn shell_name() -> String {
    if cfg!(windows) {
        "powershell".into()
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

fn shell_command(command: &str) -> tokio::process::Command {
    if cfg!(windows) {
        let mut c = tokio::process::Command::new("powershell.exe");
        c.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", command]);
        // The app has no console; without this every command would flash a console window.
        #[cfg(windows)]
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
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

pub async fn bash(command: &str, cwd: &Path, timeout_ms: Option<u64>) -> Outcome {
    let timeout = timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_BASH_TIMEOUT)
        .min(MAX_BASH_TIMEOUT);
    let mut cmd = shell_command(command);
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
            let mut text = String::from_utf8_lossy(&out).into_owned();
            if detached {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("[a program started by this command is still running; its later output is not captured]\n");
            }
            let err = String::from_utf8_lossy(&err);
            if !err.trim().is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("[stderr]\n");
                text.push_str(&err);
            }
            let code = status.code();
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
    async fn read_edit_write_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(
            execute(
                Op::Write {
                    path: "sub/a.txt".into(),
                    content: "one\ntwo\ntwo\n".into()
                },
                root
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
                root
            )
            .await
            .ok
        );
        assert_eq!(std::fs::read_to_string(root.join("sub/a.txt")).unwrap(), "one\n2\n2\n");

        let listing = execute(Op::List { path: ".".into() }, root).await;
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

    #[tokio::test]
    async fn bash_reports_exit_code_and_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = if cfg!(windows) {
            "Write-Output hi; Write-Error oops; exit 3"
        } else {
            "echo hi; echo oops >&2; exit 3"
        };
        let r = bash(cmd, dir.path(), None).await;
        assert!(!r.ok);
        assert!(r.output.starts_with("hi"), "{}", r.output);
        assert!(r.output.contains("[stderr]"), "{}", r.output);
        assert!(r.output.ends_with("[exit code 3]"), "{}", r.output);
    }

    /// A program left running holds the pipes; the command still ends when its shell does.
    #[cfg(unix)]
    #[tokio::test]
    async fn bash_returns_when_a_started_program_keeps_running() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let r = bash("sleep 30 & echo started", dir.path(), Some(20_000)).await;
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
        assert!(r.ok, "{}", r.output);
        assert!(r.output.starts_with("started"), "{}", r.output);
        assert!(r.output.contains("still running"), "{}", r.output);
    }
}
