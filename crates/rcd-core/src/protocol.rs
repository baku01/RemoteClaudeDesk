//! Wire protocol between the controller (the machine running Claude Code) and the host (the
//! machine being accessed, which shows the ID and approves the connection).
//!
//! One QUIC stream per session (encrypted and authenticated by `net`), carrying one JSON
//! message per frame, each frame prefixed by its length as a big-endian u32.

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub use crate::access::Access;

/// 2: QUIC with device keys instead of plain TCP. 3: screen control (`Op::Screen*`, images in
/// responses, `HostInfo::screen`). 4: `open`/`move` screen actions, the access mode on every
/// request, search and Office ops. 5: file transfers on streams of their own (`transfer`).
pub const PROTOCOL_VERSION: u32 = 5;
/// UDP port for sessions (QUIC) and NAT traversal; any free port if it is taken.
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
        /// The mode the person controlling chose; the host enforces it (see `access`).
        access: Access,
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
        /// A screenshot, for the screen ops that return one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<Image>,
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
    /// The host's user allowed Claude to see the screen and use the mouse and keyboard.
    #[serde(default)]
    pub screen: bool,
}

/// An image in a tool result, as the Messages API takes it: base64 data and its media type.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Image {
    pub media_type: String,
    pub data: String,
}

impl Image {
    /// The encoded file (PNG), for showing it.
    pub fn bytes(&self) -> Option<Vec<u8>> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.decode(&self.data).ok()
    }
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
    /// Lines matching a regular expression, in files under `path` (.gitignore respected).
    Grep {
        pattern: String,
        #[serde(default = "dot")]
        path: String,
        /// Only files matching this glob, such as `*.rs` or `src/**/*.ts`.
        #[serde(default)]
        include: Option<String>,
        /// `pattern` is plain text, not a regular expression.
        #[serde(default)]
        literal: bool,
        #[serde(default)]
        ignore_case: bool,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Paths under `path` matching a glob such as `**/*.xlsx`.
    Glob {
        pattern: String,
        #[serde(default = "dot")]
        path: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// A workbook's sheets, a range of cells with their addresses and formulas, or the cells
    /// containing `query`.
    XlsxRead {
        path: String,
        #[serde(default)]
        sheet: Option<String>,
        /// A1 notation, such as `A1:F40`.
        #[serde(default)]
        range: Option<String>,
        #[serde(default)]
        query: Option<String>,
    },
    /// Sets cells by address (`"B2": 10`, `"C2": "=B2*2"`, `null` clears), creating the file
    /// or the sheet when missing; everything else in the workbook is kept.
    XlsxWrite {
        path: String,
        #[serde(default)]
        sheet: Option<String>,
        cells: std::collections::BTreeMap<String, serde_json::Value>,
    },
    /// Creates a Word document, appends to one, or replaces text in one paragraph.
    DocxWrite {
        path: String,
        mode: DocxMode,
        /// Paragraphs, one per line; `# `, `## `, `### ` make headings and `- ` bullets.
        content: String,
        /// For `replace`: text inside the one paragraph to change.
        #[serde(default)]
        old_text: Option<String>,
    },
    /// For the controller's file viewer, never offered to Claude: the file as it is.
    ReadRaw {
        path: String,
    },
    /// For the controller's file tree, never offered to Claude: JSON `[{"name", "dir"}]`.
    ListEntries {
        path: String,
    },
    /// The open windows and the numbered elements of one of them, as text.
    ScreenState {
        /// Part of the title of the window to read; the focused window by default.
        #[serde(default)]
        window: Option<String>,
        /// Only elements whose text or role contains this.
        #[serde(default)]
        query: Option<String>,
    },
    /// A downscaled picture of the screen, or `region` of the last one at full resolution.
    Screenshot {
        /// `[x1, y1, x2, y2]` in the last screenshot's coordinates.
        #[serde(default)]
        region: Option<[i32; 4]>,
    },
    /// Mouse and keyboard actions, in order; answers with what changed on screen.
    ScreenAct {
        actions: Vec<ScreenAction>,
    },
}

/// One step of `Op::ScreenAct`. A target is an element number from `ScreenState` or a point
/// `x`, `y` in the last screenshot.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ScreenAction {
    Click {
        #[serde(default)]
        element: Option<u32>,
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
        #[serde(default)]
        button: MouseButton,
        /// 2 for a double click.
        #[serde(default = "one")]
        clicks: u32,
    },
    /// Moves the pointer without clicking (hover menus, tooltips).
    Move {
        #[serde(default)]
        element: Option<u32>,
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
    },
    /// Opens a program by name ("Excel", "Calculadora"), a file or folder path with its
    /// default program, or a URL; waits for its window and brings it to the front.
    Open {
        target: String,
    },
    /// Types text; clicks `element` first when given.
    Type {
        text: String,
        #[serde(default)]
        element: Option<u32>,
    },
    /// A key or a combination such as `enter`, `ctrl+s`, `cmd+shift+t`.
    Key {
        keys: String,
    },
    Scroll {
        direction: ScrollDirection,
        #[serde(default = "three")]
        amount: i32,
        #[serde(default)]
        element: Option<u32>,
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
    },
    Drag {
        from: [i32; 2],
        to: [i32; 2],
    },
    /// Brings the window whose title contains `window` to the front.
    Focus {
        window: String,
    },
    Wait {
        ms: u64,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DocxMode {
    Create,
    Append,
    Replace,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

fn one() -> u32 {
    1
}

fn three() -> i32 {
    3
}

/// The ops Claude may call; the viewer-only ones are not tools.
pub const TOOL_NAMES: [&str; 13] = [
    "read",
    "write",
    "edit",
    "bash",
    "list",
    "grep",
    "glob",
    "xlsx_read",
    "xlsx_write",
    "docx_write",
    "screen_state",
    "screenshot",
    "screen_act",
];

impl Op {
    /// Sees or uses the host's screen: allowed only when its user said so.
    pub fn is_screen(&self) -> bool {
        matches!(self, Op::ScreenState { .. } | Op::Screenshot { .. } | Op::ScreenAct { .. })
    }
}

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
            Op::Grep { pattern, path, .. } => format!("grep \"{}\" em {path}", first_line(pattern)),
            Op::Glob { pattern, path, .. } => format!("glob {pattern} em {path}"),
            Op::XlsxRead { path, sheet, range, query } => {
                let mut s = format!("planilha {path}");
                if let Some(sheet) = sheet {
                    s.push_str(&format!(" [{sheet}]"));
                }
                if let Some(range) = range {
                    s.push_str(&format!(" {range}"));
                }
                if let Some(q) = query {
                    s.push_str(&format!(" procurou \"{q}\""));
                }
                s
            }
            Op::XlsxWrite { path, cells, .. } => format!("planilha {path}: {} célula(s)", cells.len()),
            Op::DocxWrite { path, mode, .. } => {
                let verb = match mode {
                    DocxMode::Create => "criou",
                    DocxMode::Append => "acrescentou em",
                    DocxMode::Replace => "substituiu texto em",
                };
                format!("documento: {verb} {path}")
            }
            Op::ReadRaw { path } => format!("open {path}"),
            Op::ListEntries { path } => format!("browse {path}"),
            Op::ScreenState { window, query } => match (window, query) {
                (Some(w), _) => format!("tela: leu a janela \"{w}\""),
                (None, Some(q)) => format!("tela: procurou \"{q}\""),
                (None, None) => "tela: leu a janela em foco".into(),
            },
            Op::Screenshot { region: None } => "tela: captura".into(),
            Op::Screenshot { region: Some(_) } => "tela: zoom numa região".into(),
            Op::ScreenAct { actions } => {
                let parts: Vec<String> = actions.iter().map(ScreenAction::summary).collect();
                format!("tela: {}", parts.join(", "))
            }
        }
    }
}

impl ScreenAction {
    /// Short Portuguese description, for the host's activity log.
    pub fn summary(&self) -> String {
        let target = |element: &Option<u32>, x: &Option<i32>, y: &Option<i32>| match (element, x, y) {
            (Some(e), _, _) => format!("[{e}]"),
            (None, Some(x), Some(y)) => format!("({x}, {y})"),
            _ => String::new(),
        };
        match self {
            ScreenAction::Click {
                element,
                x,
                y,
                button,
                clicks,
            } => {
                let verb = match (button, clicks) {
                    (MouseButton::Right, _) => "clique direito",
                    (_, 2) => "clique duplo",
                    _ => "clique",
                };
                format!("{verb} {}", target(element, x, y))
            }
            ScreenAction::Move { element, x, y } => format!("moveu o mouse para {}", target(element, x, y)),
            ScreenAction::Open { target } => format!("abriu \"{target}\""),
            ScreenAction::Type { text, .. } => {
                let shown: String = text.chars().take(30).collect();
                let more = if text.chars().count() > 30 { "…" } else { "" };
                format!("digitou \"{shown}{more}\"")
            }
            ScreenAction::Key { keys } => format!("tecla {keys}"),
            ScreenAction::Scroll {
                direction, element, x, y, ..
            } => format!("rolou {direction:?} {}", target(element, x, y)).to_lowercase(),
            ScreenAction::Drag { from, to } => format!("arrastou ({}, {}) → ({}, {})", from[0], from[1], to[0], to[1]),
            ScreenAction::Focus { window } => format!("trouxe \"{window}\" para a frente"),
            ScreenAction::Wait { ms } => format!("esperou {ms} ms"),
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
                access: Access::WorkspaceWrite,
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
