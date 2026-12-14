//! Saved conversations, to read again and to continue later.
//!
//! One folder per conversation under `<config dir>/sessions/<id>/`, as Claude Code keeps one
//! file per session under `~/.claude/projects/`:
//! - `session.json`: what the list shows (title, remote computer, dates, turns, tokens).
//! - `messages.json`: the conversation in the Messages API's terms, which is both what the
//!   agent continues from and what the thread is rebuilt from (`transcript`).
//!
//! Saved after every turn, by writing a new file and renaming it over the old one, so a crash
//! never leaves half a file. Only this user can read them: they hold whatever was said and read.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::Usage;
use crate::protocol::{HostInfo, Image};

const DIR: &str = "sessions";
const META_FILE: &str = "session.json";
const MESSAGES_FILE: &str = "messages.json";
/// Longer first prompts are cut, as a title.
const TITLE_CHARS: usize = 80;

/// What the list of saved conversations shows.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SessionMeta {
    pub id: String,
    /// The first prompt, on one line.
    pub title: String,
    pub host_id: String,
    pub host_name: String,
    pub host_os: String,
    /// The host's working directory then.
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub model: String,
    /// Seconds since the Unix epoch.
    pub created_at: u64,
    pub updated_at: u64,
    /// Prompts sent.
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub usage: Usage,
    /// The Claude Code CLI's session holding this conversation (`Backend::ClaudeCode`), so it
    /// continues there when reopened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_session: Option<String>,
}

impl SessionMeta {
    /// A new conversation with `host`, titled after its first prompt.
    pub fn new(host: &HostInfo, first_prompt: &str, images: usize, model: &str) -> Self {
        let now = now();
        Self {
            id: new_id(now),
            title: title_from(first_prompt, images),
            host_id: host.id.clone(),
            host_name: host.name.clone(),
            host_os: host.os.clone(),
            root: host.root.clone(),
            model: model.into(),
            created_at: now,
            updated_at: now,
            turns: 0,
            usage: Usage::default(),
            cli_session: None,
        }
    }
}

pub fn dir() -> Result<PathBuf> {
    Ok(crate::identity::config_dir()?.join(DIR))
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Sorts by creation time, and two conversations started in the same second still differ.
fn new_id(now: u64) -> String {
    format!("{now:010x}-{:08x}", rand::random::<u32>())
}

/// The first line of `prompt` with its spaces collapsed, cut to `TITLE_CHARS`.
pub fn title_from(prompt: &str, images: usize) -> String {
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return match images {
            0 => "Conversa sem título".into(),
            1 => "Imagem".into(),
            n => format!("{n} imagens"),
        };
    }
    if line.chars().count() <= TITLE_CHARS {
        return line;
    }
    let cut: String = line.chars().take(TITLE_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// Only ids `new_id` makes, so an id from a file can never point outside `dir`.
fn checked(id: &str) -> Result<&str> {
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        bail!("identificador de conversa inválido: {id:?}");
    }
    Ok(id)
}

pub fn save(meta: &SessionMeta, messages: &[Value]) -> Result<()> {
    save_in(&dir()?, meta, messages)
}

pub fn save_in(root: &Path, meta: &SessionMeta, messages: &[Value]) -> Result<()> {
    let folder = root.join(checked(&meta.id)?);
    create_private_dir(root)?;
    create_private_dir(&folder)?;
    // Messages first: a listed conversation always has them.
    write_private(&folder.join(MESSAGES_FILE), &serde_json::to_vec(messages)?)?;
    write_private(&folder.join(META_FILE), &serde_json::to_vec_pretty(meta)?)?;
    Ok(())
}

/// Every saved conversation, the most recently used first. Unreadable ones are skipped.
pub fn list() -> Vec<SessionMeta> {
    dir().map(|d| list_in(&d)).unwrap_or_default()
}

pub fn list_in(root: &Path) -> Vec<SessionMeta> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut sessions: Vec<SessionMeta> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| std::fs::read(entry.path().join(META_FILE)).ok())
        .filter_map(|bytes| serde_json::from_slice::<SessionMeta>(&bytes).ok())
        .filter(|meta| checked(&meta.id).is_ok())
        .collect();
    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| b.id.cmp(&a.id)));
    sessions
}

pub fn load(id: &str) -> Result<(SessionMeta, Vec<Value>)> {
    load_in(&dir()?, id)
}

pub fn load_in(root: &Path, id: &str) -> Result<(SessionMeta, Vec<Value>)> {
    let folder = root.join(checked(id)?);
    let meta = std::fs::read(folder.join(META_FILE)).context("a conversa não foi encontrada")?;
    let meta: SessionMeta = serde_json::from_slice(&meta).context("o resumo da conversa está corrompido")?;
    let messages = std::fs::read(folder.join(MESSAGES_FILE)).context("as mensagens da conversa não foram encontradas")?;
    let messages: Vec<Value> = serde_json::from_slice(&messages).context("as mensagens da conversa estão corrompidas")?;
    Ok((meta, messages))
}

pub fn delete(id: &str) -> Result<()> {
    delete_in(&dir()?, id)
}

pub fn delete_in(root: &Path, id: &str) -> Result<()> {
    let folder = root.join(checked(id)?);
    match std::fs::remove_dir_all(&folder) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("apagando {}", folder.display())),
        _ => Ok(()),
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("criando {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Through a temporary file renamed over `path`: readers see the old file or the new one.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).with_context(|| format!("gravando {}", tmp.display()))?;
    std::io::Write::write_all(&mut file, bytes).with_context(|| format!("gravando {}", tmp.display()))?;
    file.sync_all().ok();
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("gravando {}", path.display()))?;
    Ok(())
}

/// One thing the thread shows, rebuilt from the saved messages.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    User {
        text: String,
        images: Vec<Image>,
    },
    Thinking(String),
    Assistant(String),
    Tool {
        id: String,
        name: String,
        input: Value,
        /// `None` when the call never got its result (the turn was interrupted).
        result: Option<ToolResult>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub ok: bool,
    pub output: String,
    pub image: Option<Image>,
}

/// The conversation as the thread showed it: prompts with their images, thinking, replies, and
/// tool calls with their results.
pub fn transcript(messages: &[Value]) -> Vec<Entry> {
    let mut entries = Vec::new();
    for message in messages {
        let blocks = message["content"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| match message["content"].as_str() {
                Some(text) => vec![serde_json::json!({ "type": "text", "text": text })],
                None => Vec::new(),
            });
        if message["role"] == "assistant" {
            for block in &blocks {
                match block["type"].as_str() {
                    Some("thinking") => {
                        let text = block["thinking"].as_str().unwrap_or_default();
                        if !text.trim().is_empty() {
                            entries.push(Entry::Thinking(text.into()));
                        }
                    }
                    Some("text") => {
                        let text = block["text"].as_str().unwrap_or_default();
                        if text.trim().is_empty() {
                            continue;
                        }
                        // Streamed text after a tool call is one reply, as the thread showed it.
                        match entries.last_mut() {
                            Some(Entry::Assistant(previous)) => previous.push_str(text),
                            _ => entries.push(Entry::Assistant(text.into())),
                        }
                    }
                    Some("tool_use") => entries.push(Entry::Tool {
                        id: block["id"].as_str().unwrap_or_default().into(),
                        name: block["name"].as_str().unwrap_or_default().into(),
                        input: block["input"].clone(),
                        result: None,
                    }),
                    _ => {}
                }
            }
            continue;
        }
        // A user message: tool results, and a prompt (with images) after them.
        let mut text = String::new();
        let mut images = Vec::new();
        for block in &blocks {
            match block["type"].as_str() {
                Some("tool_result") => {
                    let id = block["tool_use_id"].as_str().unwrap_or_default();
                    let result = tool_result(block);
                    if let Some(Entry::Tool { result: slot, .. }) =
                        entries.iter_mut().rev().find(|e| matches!(e, Entry::Tool { id: i, .. } if i == id))
                    {
                        *slot = Some(result);
                    }
                }
                Some("text") => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(block["text"].as_str().unwrap_or_default());
                }
                Some("image") => images.extend(image_of(block)),
                _ => {}
            }
        }
        if !text.trim().is_empty() || !images.is_empty() {
            entries.push(Entry::User { text, images });
        }
    }
    entries
}

fn tool_result(block: &Value) -> ToolResult {
    let mut output = String::new();
    let mut image = None;
    match &block["content"] {
        Value::String(text) => output.push_str(text),
        Value::Array(parts) => {
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => {
                        if !output.is_empty() {
                            output.push('\n');
                        }
                        output.push_str(part["text"].as_str().unwrap_or_default());
                    }
                    Some("image") if image.is_none() => image = image_of(part),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    ToolResult {
        ok: block["is_error"] != true,
        output,
        image,
    }
}

fn image_of(block: &Value) -> Option<Image> {
    let source = &block["source"];
    (source["type"] == "base64").then(|| Image {
        media_type: source["media_type"].as_str().unwrap_or("image/png").into(),
        data: source["data"].as_str().unwrap_or_default().into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn host() -> HostInfo {
        HostInfo {
            id: "123456789".into(),
            name: "pc".into(),
            os: "Windows".into(),
            root: "C:\\work".into(),
            shell: "powershell".into(),
            screen: false,
        }
    }

    #[test]
    fn titles_are_the_first_line_cut_short() {
        assert_eq!(title_from("\n  corrija   o build\nno Windows", 0), "corrija o build");
        let long = "a".repeat(200);
        let title = title_from(&long, 0);
        assert_eq!(title.chars().count(), TITLE_CHARS);
        assert!(title.ends_with('…'));
        assert_eq!(title_from("   ", 1), "Imagem");
        assert_eq!(title_from("", 3), "3 imagens");
        assert_eq!(title_from("", 0), "Conversa sem título");
    }

    #[test]
    fn saves_lists_loads_and_deletes() {
        let root = tempfile::tempdir().unwrap();
        let mut older = SessionMeta::new(&host(), "primeira", 0, "claude-opus-5-5");
        older.updated_at = 100;
        let mut newer = SessionMeta::new(&host(), "segunda", 0, "claude-opus-5-5");
        newer.updated_at = 200;
        let messages = vec![json!({ "role": "user", "content": [{ "type": "text", "text": "segunda" }] })];
        save_in(root.path(), &older, &[]).unwrap();
        save_in(root.path(), &newer, &messages).unwrap();
        // Junk next to them is ignored.
        std::fs::create_dir_all(root.path().join("junk")).unwrap();
        std::fs::write(root.path().join("junk").join(META_FILE), "{not json").unwrap();

        let listed = list_in(root.path());
        assert_eq!(listed.iter().map(|m| m.title.as_str()).collect::<Vec<_>>(), ["segunda", "primeira"]);
        let (meta, loaded) = load_in(root.path(), &newer.id).unwrap();
        assert_eq!((meta, loaded), (newer.clone(), messages));

        // Saving again replaces, never duplicates.
        newer.turns = 2;
        save_in(root.path(), &newer, &[]).unwrap();
        assert_eq!(list_in(root.path()).len(), 2);
        assert_eq!(load_in(root.path(), &newer.id).unwrap().0.turns, 2);

        delete_in(root.path(), &older.id).unwrap();
        delete_in(root.path(), &older.id).unwrap();
        assert_eq!(list_in(root.path()).len(), 1);
    }

    #[test]
    fn ids_cannot_leave_the_folder() {
        let root = tempfile::tempdir().unwrap();
        for id in ["", "../x", "a/b", "..", "abc def", "C:\\x"] {
            assert!(load_in(root.path(), id).is_err(), "{id:?}");
            assert!(delete_in(root.path(), id).is_err(), "{id:?}");
        }
        let mut meta = SessionMeta::new(&host(), "x", 0, "m");
        meta.id = "../escape".into();
        assert!(save_in(root.path(), &meta, &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_this_user_can_read_them() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let meta = SessionMeta::new(&host(), "x", 0, "m");
        save_in(root.path(), &meta, &[]).unwrap();
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(root.path().join(&meta.id)), 0o700);
        assert_eq!(mode(root.path().join(&meta.id).join(MESSAGES_FILE)), 0o600);
        assert_eq!(mode(root.path().join(&meta.id).join(META_FILE)), 0o600);
    }

    #[test]
    fn the_transcript_is_what_the_thread_showed() {
        let png = json!({ "type": "base64", "media_type": "image/png", "data": "iVBOR" });
        let messages = vec![
            json!({ "role": "user", "content": [
                { "type": "image", "source": png },
                { "type": "text", "text": "o que tem aqui?" },
            ] }),
            json!({ "role": "assistant", "content": [
                { "type": "thinking", "thinking": "vou ler", "signature": "s" },
                { "type": "text", "text": "Vou ver." },
                { "type": "tool_use", "id": "t1", "name": "read", "input": { "path": "a.png" } },
                { "type": "tool_use", "id": "t2", "name": "bash", "input": { "command": "false" } },
            ] }),
            json!({ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "t1", "content": [
                    { "type": "text", "text": "Image a.png: PNG, 2x2, 70 bytes." },
                    { "type": "image", "source": png },
                ] },
                { "type": "tool_result", "tool_use_id": "t2", "is_error": true, "content": "exit 1" },
            ] }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "Um quadrado." }] }),
        ];
        let image = Image {
            media_type: "image/png".into(),
            data: "iVBOR".into(),
        };
        assert_eq!(
            transcript(&messages),
            [
                Entry::User {
                    text: "o que tem aqui?".into(),
                    images: vec![image.clone()],
                },
                Entry::Thinking("vou ler".into()),
                Entry::Assistant("Vou ver.".into()),
                Entry::Tool {
                    id: "t1".into(),
                    name: "read".into(),
                    input: json!({ "path": "a.png" }),
                    result: Some(ToolResult {
                        ok: true,
                        output: "Image a.png: PNG, 2x2, 70 bytes.".into(),
                        image: Some(image),
                    }),
                },
                Entry::Tool {
                    id: "t2".into(),
                    name: "bash".into(),
                    input: json!({ "command": "false" }),
                    result: Some(ToolResult {
                        ok: false,
                        output: "exit 1".into(),
                        image: None,
                    }),
                },
                Entry::Assistant("Um quadrado.".into()),
            ]
        );
    }
}
