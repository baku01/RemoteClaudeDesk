//! Wire protocol between the controller (the machine running Claude Code) and the host (the
//! machine being accessed, which shows the ID and approves the connection).
//!
//! Plain TCP, one JSON message per frame, each frame prefixed by its length as a big-endian
//! u32. There is no encryption yet: everything above `read_frame`/`write_frame` is independent
//! of the transport, so an encrypted framing layer can replace these two functions later.

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u32 = 1;
/// TCP port the host listens on for sessions.
pub const DEFAULT_PORT: u16 = 47800;
/// UDP port the host answers LAN discovery on ("who has ID X?").
pub const DISCOVERY_PORT: u16 = 47801;
/// Large enough for a whole file write; anything bigger is a protocol error.
const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    // controller -> host
    /// First message of every connection. `target_id` must be the host's ID, so typing an
    /// address by hand cannot reach the wrong machine.
    Hello {
        version: u32,
        target_id: String,
        client_name: String,
        client_os: String,
    },
    /// A tool call run on the host. Answered by `Response` with the same `id`.
    Request {
        id: u64,
        op: Op,
    },
    PtyOpen {
        cols: u16,
        rows: u16,
    },
    PtyInput {
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    PtyResize {
        cols: u16,
        rows: u16,
    },

    // host -> controller
    /// The host is showing the approval dialog.
    Pending,
    Accepted {
        host: HostInfo,
    },
    Rejected {
        reason: String,
    },
    Response {
        id: u64,
        ok: bool,
        output: String,
    },
    PtyOutput {
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    PtyExit {
        code: Option<u32>,
    },
    /// The host ended the session (its user clicked "Encerrar").
    Closed {
        reason: String,
    },
}

/// What the controller learns about the host once accepted; it goes into the agent's system
/// prompt so Claude knows which OS, shell and directory it is working in.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct HostInfo {
    pub id: String,
    pub name: String,
    pub os: String,
    pub root: String,
    pub shell: String,
}

/// Remote operations. Their names and fields match the tools offered to Claude
/// (see `agent::tool_definitions`), so a `tool_use` input maps onto an `Op` directly.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Read {
        path: String,
        #[serde(default)]
        offset: Option<usize>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Write {
        path: String,
        content: String,
    },
    Edit {
        path: String,
        old_string: String,
        new_string: String,
        #[serde(default)]
        replace_all: bool,
    },
    Bash {
        command: String,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    List {
        #[serde(default = "dot")]
        path: String,
    },
    /// For the controller's file viewer, never offered to Claude: the file as it is.
    ReadRaw {
        path: String,
    },
    /// For the controller's file tree, never offered to Claude: JSON `[{"name", "dir"}]`.
    ListEntries {
        path: String,
    },
}

/// The ops Claude may call; the viewer-only ones are not tools.
pub const TOOL_NAMES: [&str; 5] = ["read", "write", "edit", "bash", "list"];

fn dot() -> String {
    ".".into()
}

impl Op {
    /// Builds an op from a tool call: the tool name is the op tag, the input its fields.
    pub fn from_tool_call(name: &str, input: &serde_json::Value) -> Result<Op> {
        if !TOOL_NAMES.contains(&name) {
            bail!("unknown tool {name}");
        }
        let mut obj = match input {
            serde_json::Value::Object(map) => map.clone(),
            serde_json::Value::Null => Default::default(),
            other => bail!("tool input must be an object, got {other}"),
        };
        obj.insert("op".into(), serde_json::Value::String(name.into()));
        serde_json::from_value(serde_json::Value::Object(obj)).with_context(|| format!("invalid input for tool {name}"))
    }

    /// One line for activity logs on both sides.
    pub fn summary(&self) -> String {
        match self {
            Op::Read { path, offset, limit } => match (offset, limit) {
                (None, None) => format!("read {path}"),
                _ => format!(
                    "read {path} (offset {}, limit {})",
                    offset.map_or("-".into(), |v| v.to_string()),
                    limit.map_or("-".into(), |v| v.to_string())
                ),
            },
            Op::Write { path, content } => format!("write {path} ({} bytes)", content.len()),
            Op::Edit { path, .. } => format!("edit {path}"),
            Op::Bash { command, .. } => format!("$ {}", first_line(command)),
            Op::List { path } => format!("list {path}"),
            Op::ReadRaw { path } => format!("open {path}"),
            Op::ListEntries { path } => format!("browse {path}"),
        }
    }
}

fn first_line(s: &str) -> String {
    let mut lines = s.lines();
    let first = lines.next().unwrap_or("");
    let first: String = first.chars().take(160).collect();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, msg: &Message) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    if body.len() > MAX_FRAME {
        bail!("message too large ({} bytes)", body.len());
    }
    w.write_all(&(body.len() as u32).to_be_bytes()).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

/// Reads one message; `Ok(None)` on a clean end of stream between frames.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Message>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        bail!("frame too large ({len} bytes)");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.context("connection closed mid-frame")?;
    Ok(Some(serde_json::from_slice(&body).context("malformed message")?))
}

mod b64 {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(data: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(data))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(s)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip() {
        let msgs = vec![
            Message::Hello {
                version: PROTOCOL_VERSION,
                target_id: "123456789".into(),
                client_name: "mac".into(),
                client_os: "macos".into(),
            },
            Message::PtyInput { data: vec![0, 27, 255] },
            Message::Request {
                id: 7,
                op: Op::Edit {
                    path: "a.txt".into(),
                    old_string: "x".into(),
                    new_string: "y".into(),
                    replace_all: false,
                },
            },
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            write_frame(&mut buf, m).await.unwrap();
        }
        let mut r = buf.as_slice();
        for m in &msgs {
            assert_eq!(read_frame(&mut r).await.unwrap().as_ref(), Some(m));
        }
        assert_eq!(read_frame(&mut r).await.unwrap(), None);
    }

    #[test]
    fn op_from_tool_call() {
        let op = Op::from_tool_call("read", &serde_json::json!({"path": "src/main.rs", "limit": 20})).unwrap();
        assert_eq!(
            op,
            Op::Read {
                path: "src/main.rs".into(),
                offset: None,
                limit: Some(20)
            }
        );
        assert!(Op::from_tool_call("nope", &serde_json::json!({})).is_err());
        assert!(Op::from_tool_call("read_raw", &serde_json::json!({"path": "a"})).is_err());
        assert!(Op::from_tool_call("write", &serde_json::json!({"path": "a"})).is_err());
    }
}
