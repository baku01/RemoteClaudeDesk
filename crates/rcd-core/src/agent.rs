//! The agent loop. RemoteClaudeDesk is the *harness* of the local Claude Code proxy
//! (PluginClaudeCodeHarness `proxy.mjs`, an Anthropic Messages endpoint on 127.0.0.1:8788):
//! Claude Code runs on this machine, under the user's own login, and every tool it calls is
//! executed on the remote host through the accepted session.
//!
//! What the proxy expects from a harness, and why this module does it:
//! - The full history is resent on every request, byte-for-byte as before; the proxy matches it
//!   to its live Claude Code session (prompt cache) by fingerprint. So `messages` is only ever
//!   appended to, and the system prompt and tool list never change within a conversation.
//! - `stop_reason: "tool_use"` means: run the tools, send the results in the next request. The
//!   proxy's handler stays blocked until then.
//! - Large results come back compressed with a pointer to the original under
//!   `~/.claude-code-proxy/originals/` on *this* machine; a `read` of that path is served
//!   locally instead of on the host.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Result};
use futures_util::future::BoxFuture;
use futures_util::StreamExt as _;
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::controller::RemoteSession;
use crate::protocol::{HostInfo, Op};
use crate::tools::{self, Outcome};

pub const DEFAULT_PROXY_URL: &str = "http://127.0.0.1:8788";
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const DEFAULT_EFFORT: &str = "high";
const MAX_TOKENS: u32 = 32_000;
const MAX_RESULT_CHARS: usize = 200_000;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Base URL of the proxy; `/v1/messages` is appended.
    pub base_url: String,
    /// Only needed when the proxy sets `CLAUDE_PROXY_TOKEN`.
    pub api_key: Option<String>,
    pub model: String,
    /// low | medium | high | xhigh | max
    pub effort: Option<String>,
}

impl AgentConfig {
    /// `RCD_PROXY_URL`, `RCD_PROXY_TOKEN`, `RCD_MODEL`, `RCD_EFFORT`.
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        Self {
            base_url: var("RCD_PROXY_URL").unwrap_or_else(|| DEFAULT_PROXY_URL.into()),
            api_key: var("RCD_PROXY_TOKEN"),
            model: var("RCD_MODEL").unwrap_or_else(|| DEFAULT_MODEL.into()),
            effort: Some(var("RCD_EFFORT").unwrap_or_else(|| DEFAULT_EFFORT.into())),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    TextDelta(String),
    /// Claude started a thinking block.
    ThinkingStarted,
    /// A streamed chunk of Claude's thinking text.
    ThinkingDelta(String),
    /// Claude finished the current thinking block.
    ThinkingFinished,
    ToolStarted {
        id: String,
        name: String,
        input: Value,
    },
    ToolFinished {
        id: String,
        ok: bool,
        output: String,
        /// The screenshot Claude was given, if any.
        image: Option<crate::protocol::Image>,
    },
}

/// Lightweight check whether the local Claude Code proxy is reachable.
pub async fn check_proxy(base_url: &str) -> bool {
    let url = format!("{}/", base_url.trim_end_matches('/'));
    let Ok(client) = reqwest::Client::builder().timeout(std::time::Duration::from_millis(1500)).build() else {
        return false;
    };
    // Any HTTP response (even 404/401/405) proves the proxy server is listening.
    client.get(url).send().await.is_ok()
}

/// Runs remote operations; implemented by `RemoteSession`, and by fakes in tests.
pub trait ToolRunner: Send + Sync {
    fn run(&self, op: Op) -> BoxFuture<'_, Result<Outcome>>;
}

impl ToolRunner for RemoteSession {
    fn run(&self, op: Op) -> BoxFuture<'_, Result<Outcome>> {
        Box::pin(self.call(op))
    }
}

pub struct Agent {
    config: AgentConfig,
    client: reqwest::Client,
    system: String,
    tools: Value,
    messages: Vec<Value>,
}

impl Agent {
    pub fn new(config: AgentConfig, host: &HostInfo) -> Self {
        Self {
            config,
            client: reqwest::Client::new(),
            system: system_prompt(host),
            tools: tool_definitions(host.screen),
            messages: Vec::new(),
        }
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// Model and effort can change between turns; the proxy then continues or rebuilds its
    /// session as it sees fit.
    pub fn set_model(&mut self, model: String, effort: Option<String>) {
        self.config.model = model;
        self.config.effort = effort;
    }

    /// Starts a fresh conversation on the same remote host.
    pub fn clear_history(&mut self) {
        self.messages.clear();
    }

    /// One user prompt, through every tool round, until Claude ends its turn.
    ///
    /// Cancelling (dropping the future) is safe: `messages` only grows at points where the
    /// history is valid, and `close_dangling_tool_calls` repairs an interrupted tool round.
    pub async fn run_turn(&mut self, prompt: &str, runner: &dyn ToolRunner, events: &UnboundedSender<AgentEvent>) -> Result<()> {
        self.close_dangling_tool_calls();
        self.push_user_blocks(vec![json!({ "type": "text", "text": prompt })]);
        loop {
            let (content, stop_reason) = self.request(events).await?;
            let calls: Vec<(String, String, Value)> = content
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| {
                    (
                        b["id"].as_str().unwrap_or_default().to_string(),
                        b["name"].as_str().unwrap_or_default().to_string(),
                        b["input"].clone(),
                    )
                })
                .collect();
            if !content.is_empty() {
                self.messages.push(json!({ "role": "assistant", "content": content }));
            }
            if stop_reason != "tool_use" || calls.is_empty() {
                return Ok(());
            }

            let mut results = Vec::with_capacity(calls.len());
            for (id, name, input) in calls {
                let _ = events.send(AgentEvent::ToolStarted {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                });
                let outcome = run_tool(&name, &input, runner).await;
                let output = tools::truncate_middle(&outcome.output, MAX_RESULT_CHARS);
                let _ = events.send(AgentEvent::ToolFinished {
                    id: id.clone(),
                    ok: outcome.ok,
                    output: output.clone(),
                    image: outcome.image.clone(),
                });
                let mut content = vec![json!({ "type": "text", "text": output })];
                if let Some(image) = outcome.image {
                    content.push(json!({
                        "type": "image",
                        "source": { "type": "base64", "media_type": image.media_type, "data": image.data },
                    }));
                }
                let mut result = json!({ "type": "tool_result", "tool_use_id": id, "content": content });
                if !outcome.ok {
                    result["is_error"] = json!(true);
                }
                results.push(result);
            }
            self.push_user_blocks(results);
        }
    }

    /// After a cancelled tool round the history ends with `tool_use` blocks that have no
    /// results, which no Messages endpoint accepts; answer them as interrupted.
    fn close_dangling_tool_calls(&mut self) {
        let Some(last) = self.messages.last() else { return };
        if last["role"] != "assistant" {
            return;
        }
        let ids: Vec<String> = last["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "tool_use")
            .filter_map(|b| b["id"].as_str().map(String::from))
            .collect();
        if ids.is_empty() {
            return;
        }
        let results = ids
            .into_iter()
            .map(|id| json!({ "type": "tool_result", "tool_use_id": id, "is_error": true, "content": [{ "type": "text", "text": "Interrupted by the user before it ran." }] }))
            .collect();
        self.push_user_blocks(results);
    }

    /// Appends to the trailing user message if there is one (a prompt after a cancelled
    /// request), so roles keep alternating.
    fn push_user_blocks(&mut self, blocks: Vec<Value>) {
        if let Some(last) = self.messages.last_mut() {
            if last["role"] == "user" {
                if let Some(content) = last["content"].as_array_mut() {
                    content.extend(blocks);
                    return;
                }
            }
        }
        self.messages.push(json!({ "role": "user", "content": blocks }));
    }

    fn request_body(&self) -> Value {
        let mut body = json!({
            "model": self.config.model,
            "max_tokens": MAX_TOKENS,
            "stream": true,
            "system": self.system,
            "tools": self.tools,
            "messages": self.messages,
        });
        if let Some(effort) = &self.config.effort {
            body["output_config"] = json!({ "effort": effort });
        }
        body
    }

    /// One streamed request; returns the assistant content blocks and the stop reason.
    async fn request(&self, events: &UnboundedSender<AgentEvent>) -> Result<(Vec<Value>, String)> {
        let url = format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'));
        let mut req = self
            .client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .header("x-api-key", self.config.api_key.as_deref().unwrap_or("local"))
            .json(&self.request_body());
        if let Some(key) = &self.config.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req.send().await.map_err(|e| {
            if e.is_connect() {
                anyhow!(
                    "o proxy do Claude Code não está rodando em {} (inicie com `npm start` no PluginClaudeCodeHarness)",
                    self.config.base_url
                )
            } else {
                anyhow!("falha ao chamar o proxy: {e}")
            }
        })?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(String::from))
                .unwrap_or(text);
            bail!("proxy respondeu {status}: {message}");
        }

        let mut turn = StreamedTurn::default();
        let mut parser = SseParser::default();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| anyhow!("a resposta do proxy foi interrompida: {e}"))?;
            for (event, data) in parser.push(&chunk) {
                if turn.apply(&event, &data, events)? {
                    return Ok(turn.finish());
                }
            }
        }
        if turn.stop_reason.is_some() {
            return Ok(turn.finish());
        }
        bail!("a resposta do proxy terminou antes do fim da mensagem")
    }
}

async fn run_tool(name: &str, input: &Value, runner: &dyn ToolRunner) -> Outcome {
    let op = match Op::from_tool_call(name, input) {
        Ok(op) => op,
        Err(e) => {
            return Outcome::err(format!("{e:#}"));
        }
    };
    if let Op::Read { path, offset, limit } = &op {
        if let Some(local) = local_proxy_original(path) {
            return tools::read(&local, *offset, *limit).await;
        }
    }
    match runner.run(op).await {
        Ok(outcome) => outcome,
        Err(e) => Outcome::err(format!("{e:#}")),
    }
}

/// The proxy's copies of compressed results live on this machine, not on the host.
fn local_proxy_original(path: &str) -> Option<PathBuf> {
    let normalized = path.replace('\\', "/");
    if !normalized.contains("/.claude-code-proxy/originals/") && !normalized.starts_with("~/.claude-code-proxy/originals/") {
        return None;
    }
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    let rel = normalized.split(".claude-code-proxy/originals/").nth(1)?;
    let dir = std::env::var_os("CLAUDE_PROXY_CCR_DB")
        .map(|db| Path::new(&db).parent().unwrap_or(Path::new(".")).join("originals"))
        .unwrap_or_else(|| home.join(".claude-code-proxy").join("originals"));
    // Only plain file names inside that directory.
    if rel.contains('/') || rel.contains("..") {
        return None;
    }
    Some(dir.join(rel))
}

/// Accumulates one streamed assistant message.
#[derive(Default)]
struct StreamedTurn {
    blocks: Vec<Option<Value>>,
    partial_json: Vec<String>,
    stop_reason: Option<String>,
}

impl StreamedTurn {
    /// Returns true at `message_stop`.
    fn apply(&mut self, event: &str, data: &str, events: &UnboundedSender<AgentEvent>) -> Result<bool> {
        if data.is_empty() {
            return Ok(false);
        }
        let v: Value = serde_json::from_str(data).map_err(|e| anyhow!("evento SSE inválido ({event}): {e}"))?;
        let kind = v["type"].as_str().unwrap_or(event);
        match kind {
            "content_block_start" => {
                let index = v["index"].as_u64().unwrap_or(0) as usize;
                if self.blocks.len() <= index {
                    self.blocks.resize(index + 1, None);
                    self.partial_json.resize(index + 1, String::new());
                }
                let block = v["content_block"].clone();
                if block["type"] == "thinking" {
                    let _ = events.send(AgentEvent::ThinkingStarted);
                    if let Some(initial) = block["thinking"].as_str().filter(|s| !s.is_empty()) {
                        let _ = events.send(AgentEvent::ThinkingDelta(initial.to_string()));
                    }
                }
                self.blocks[index] = Some(block);
            }
            "content_block_delta" => {
                let index = v["index"].as_u64().unwrap_or(0) as usize;
                let delta = &v["delta"];
                let Some(Some(block)) = self.blocks.get_mut(index) else {
                    return Ok(false);
                };
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        let text = delta["text"].as_str().unwrap_or_default();
                        append(block, "text", text);
                        let _ = events.send(AgentEvent::TextDelta(text.to_string()));
                    }
                    Some("input_json_delta") => self.partial_json[index].push_str(delta["partial_json"].as_str().unwrap_or_default()),
                    Some("thinking_delta") => {
                        let text = delta["thinking"].as_str().unwrap_or_default();
                        append(block, "thinking", text);
                        if !text.is_empty() {
                            let _ = events.send(AgentEvent::ThinkingDelta(text.to_string()));
                        }
                    }
                    Some("signature_delta") => block["signature"] = delta["signature"].clone(),
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = v["index"].as_u64().unwrap_or(0) as usize;
                if let Some(Some(block)) = self.blocks.get_mut(index) {
                    if block["type"] == "thinking" {
                        let _ = events.send(AgentEvent::ThinkingFinished);
                    } else if block["type"] == "tool_use" {
                        let raw = self.partial_json[index].trim();
                        if !raw.is_empty() {
                            block["input"] = serde_json::from_str(raw).map_err(|e| anyhow!("entrada de ferramenta inválida: {e}"))?;
                        } else if !block["input"].is_object() {
                            block["input"] = json!({});
                        }
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = v["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_string());
                }
            }
            "message_stop" => return Ok(true),
            "error" => bail!("{}", v["error"]["message"].as_str().unwrap_or(data)),
            _ => {} // message_start, ping
        }
        Ok(false)
    }

    fn finish(self) -> (Vec<Value>, String) {
        let content = self
            .blocks
            .into_iter()
            .flatten()
            .filter(|b| match b["type"].as_str() {
                Some("text") => !b["text"].as_str().unwrap_or_default().is_empty(),
                // Thinking is only replayable with its signature.
                Some("thinking") => b["signature"].as_str().is_some_and(|s| !s.is_empty()),
                Some("tool_use") => true,
                _ => false,
            })
            .collect();
        (content, self.stop_reason.unwrap_or_else(|| "end_turn".into()))
    }
}

fn append(block: &mut Value, field: &str, text: &str) {
    let current = block[field].as_str().unwrap_or_default().to_string();
    block[field] = Value::String(current + text);
}

/// Splits a byte stream into server-sent events. Bytes are buffered until a blank line, so a
/// UTF-8 sequence split across chunks is never decoded in halves.
#[derive(Default)]
struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    fn push(&mut self, chunk: &[u8]) -> Vec<(String, String)> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((end, sep)) = find_blank_line(&self.buf) {
            let raw: Vec<u8> = self.buf.drain(..end + sep).collect();
            let text = String::from_utf8_lossy(&raw[..end]);
            let mut event = String::new();
            let mut data = Vec::new();
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("event:") {
                    event = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("data:") {
                    data.push(v.strip_prefix(' ').unwrap_or(v).to_string());
                }
                // ":" comments are the proxy's keepalives
            }
            if !event.is_empty() || !data.is_empty() {
                out.push((event, data.join("\n")));
            }
        }
        out
    }
}

fn find_blank_line(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        if buf[i..].starts_with(b"\n\n") {
            return Some((i, 2));
        }
        if buf[i..].starts_with(b"\r\n\r\n") {
            return Some((i, 4));
        }
    }
    None
}

pub fn system_prompt(host: &HostInfo) -> String {
    format!(
        "You are Claude, working through RemoteClaudeDesk. You run on the user's machine, but every tool you have \
         acts on a REMOTE computer that its owner has allowed you to use:\n\n\
         - Remote computer: {name} (ID {id})\n\
         - Operating system: {os}\n\
         - Working directory: {root}\n\
         - Shell used by the bash tool: {shell}\n\n\
         Relative paths resolve against the working directory. Each bash call is a fresh process that starts in the \
         working directory; `cd` and environment changes do not persist between calls. Write commands for the remote \
         operating system and shell above, not for the user's machine.\n\n\
         Read a file before editing it, and prefer `edit` with an exact snippet over rewriting whole files. Interactive \
         programs (editors, pagers, prompts) cannot be driven through bash; use non-interactive flags. Everything you do \
         is shown live to the remote computer's owner, who can end the session at any time.\n\n\
         Files under ~/.claude-code-proxy/originals/ are on the user's machine, not the remote one: open them only with \
         the read tool.\n\n\
         Reply in the language the user writes in.{screen}",
        screen = if host.screen { SCREEN_PROMPT } else { "" },
        name = host.name,
        id = crate::identity::format_id(&host.id),
        os = host.os,
        root = host.root,
        shell = host.shell,
    )
}

/// Added when the host allowed screen control. Text first keeps it cheap: an element list is a
/// few hundred tokens, a screenshot about 1,300, and every one stays in the conversation.
const SCREEN_PROMPT: &str = "\n\n\
    The remote computer's owner also allowed you to see its screen and use its mouse and keyboard, for \
    programs that have no command line. Prefer bash when a command can do the job. For windows:\n\
    - Start with screen_state: it lists the open windows and the numbered elements of the focused one, as \
      text. Act on elements by number with screen_act, and batch the steps of one form into one call.\n\
    - screen_act answers with what changed, so you rarely need to read the window again.\n\
    - Take a screenshot only when the elements do not show what you need (games, canvases, images, apps \
      that list nothing). Screenshots are costly; to read small text, zoom into a region of the last one \
      instead of taking another.\n\
    - Windows' administrator prompt (UAC) and the lock screen cannot be controlled: ask the remote owner \
      to click Yes or unlock, and wait.\n\
    - The owner may be using the computer too; do not fight for the mouse, and stop if asked.";

/// The tools offered to Claude: the screen ones only when the host allowed them. Names and
/// formats follow DeepSeek Harness's, which the proxy knows how to compress (see `tools.rs`).
pub fn tool_definitions(screen: bool) -> Value {
    let mut tools = file_tool_definitions();
    if screen {
        if let (Some(all), Value::Array(more)) = (tools.as_array_mut(), screen_tool_definitions()) {
            all.extend(more);
        }
    }
    tools
}

/// The screen tools; their inputs map onto `Op::ScreenState`, `Op::Screenshot` and
/// `Op::ScreenAct` (`protocol::ScreenAction`).
fn screen_tool_definitions() -> Value {
    let target = json!({
        "element": { "type": "integer", "description": "Element number from the latest screen_state." },
        "x": { "type": "integer", "description": "x in the last screenshot (with y), when there is no element." },
        "y": { "type": "integer" }
    });
    let with_target = |extra: Value| {
        let mut props = target.clone();
        if let (Some(p), Value::Object(e)) = (props.as_object_mut(), extra) {
            p.extend(e);
        }
        props
    };
    json!([
        {
            "name": "screen_state",
            "description": "List the open windows on the remote computer and the numbered elements (buttons, fields, checkboxes, menu items, text) of the focused window or of `window`. Cheap text; use it before acting. Numbers stay the same while an element is unchanged.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "window": { "type": "string", "description": "Part of the title or app name of the window to read (default: the focused one). Reading does not bring it to the front." },
                    "query": { "type": "string", "description": "Only list elements whose name, role or value contains this." }
                }
            }
        },
        {
            "name": "screenshot",
            "description": "Picture of the remote screen (the one with the focused window), at most 1280x800. Costs about 1,300 tokens: use only when screen_state does not show what you need. With `region`, returns that part of the last screenshot at full resolution, to read small text cheaply.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "region": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4, "description": "[x1, y1, x2, y2] in the last screenshot." }
                }
            }
        },
        {
            "name": "screen_act",
            "description": "Act on the remote screen: the actions run in order, then it answers with the elements that changed in the focused window. Batch the steps of a form into one call. Targets are element numbers from screen_state (clicked through accessibility, so covered windows work and the pointer stays put), or x/y in the last screenshot (real mouse).",
            "input_schema": {
                "type": "object",
                "properties": {
                    "actions": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "anyOf": [
                                { "type": "object", "description": "Click an element or point.", "properties": with_target(json!({
                                    "action": { "const": "click" },
                                    "button": { "enum": ["left", "right", "middle"] },
                                    "clicks": { "type": "integer", "minimum": 1, "maximum": 3, "description": "2 for a double click." }
                                })), "required": ["action"] },
                                { "type": "object", "description": "Type text (newlines press Enter); clicks `element` first when given.", "properties": {
                                    "action": { "const": "type" },
                                    "text": { "type": "string" },
                                    "element": { "type": "integer" }
                                }, "required": ["action", "text"] },
                                { "type": "object", "description": "Press a key or combination: enter, tab, esc, ctrl+s, alt+f4, cmd+space (cmd/win = Command on macOS, Windows key on Windows).", "properties": {
                                    "action": { "const": "key" },
                                    "keys": { "type": "string" }
                                }, "required": ["action", "keys"] },
                                { "type": "object", "description": "Scroll, over an element or point if given.", "properties": with_target(json!({
                                    "action": { "const": "scroll" },
                                    "direction": { "enum": ["up", "down", "left", "right"] },
                                    "amount": { "type": "integer", "minimum": 1, "maximum": 30, "description": "Wheel notches (default 3)." }
                                })), "required": ["action", "direction"] },
                                { "type": "object", "description": "Drag with the left button between two points of the last screenshot.", "properties": {
                                    "action": { "const": "drag" },
                                    "from": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                                    "to": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 }
                                }, "required": ["action", "from", "to"] },
                                { "type": "object", "description": "Bring the window whose title or app contains `window` to the front.", "properties": {
                                    "action": { "const": "focus" },
                                    "window": { "type": "string" }
                                }, "required": ["action", "window"] },
                                { "type": "object", "description": "Wait for the interface (installers, loading), at most 10000 ms.", "properties": {
                                    "action": { "const": "wait" },
                                    "ms": { "type": "integer", "minimum": 1, "maximum": 10000 }
                                }, "required": ["action", "ms"] }
                            ]
                        }
                    }
                },
                "required": ["actions"]
            }
        }
    ])
}

fn file_tool_definitions() -> Value {
    json!([
        {
            "name": "read",
            "description": "Read a text file on the remote computer. Returns numbered lines (`N: text`). Without offset/limit it returns up to 2000 lines from the start; for large files, read a window with offset (1-based first line) and limit. Reading a directory lists it.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "offset": { "type": "integer", "minimum": 1, "description": "First line to read (1-based)." },
                    "limit": { "type": "integer", "minimum": 1, "description": "Number of lines to read." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "write",
            "description": "Create or overwrite a file on the remote computer with the given content. Parent directories are created. Prefer edit for changes to existing files.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "content": { "type": "string", "description": "The complete new file content." }
                },
                "required": ["path", "content"]
            }
        },
        {
            "name": "edit",
            "description": "Replace an exact snippet in a file on the remote computer. old_string must match the file exactly (without the `N: ` line-number prefixes shown by read) and occur once, unless replace_all is true.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the working directory." },
                    "old_string": { "type": "string", "description": "Exact text to replace." },
                    "new_string": { "type": "string", "description": "Replacement text." },
                    "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of exactly one." }
                },
                "required": ["path", "old_string", "new_string"]
            }
        },
        {
            "name": "bash",
            "description": "Run a non-interactive shell command on the remote computer, in the working directory, and return its stdout, stderr and exit code. Uses the remote shell named in the system prompt (PowerShell on Windows).",
            "input_schema": {
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The command to run." },
                    "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 600000, "description": "Kill the command after this long (default 120000)." }
                },
                "required": ["command"]
            }
        },
        {
            "name": "list",
            "description": "List a directory on the remote computer. Directories end with /.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory path, absolute or relative to the working directory (default: the working directory)." }
                }
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_split_chunks_and_keepalives() {
        let mut p = SseParser::default();
        let all =
            "event: ping\ndata: {\"type\":\"ping\"}\n\n: keepalive\n\nevent: content_block_delta\ndata: {\"text\":\"olá\"}\n\n".as_bytes();
        let mut got = Vec::new();
        for chunk in all.chunks(5) {
            got.extend(p.push(chunk));
        }
        assert_eq!(
            got,
            vec![
                ("ping".to_string(), "{\"type\":\"ping\"}".to_string()),
                ("content_block_delta".to_string(), "{\"text\":\"olá\"}".to_string()),
            ]
        );
    }

    #[test]
    fn originals_are_read_locally() {
        assert!(local_proxy_original("/Users/x/.claude-code-proxy/originals/abc.txt").is_some());
        assert!(local_proxy_original("~/.claude-code-proxy/originals/abc.txt").is_some());
        assert!(local_proxy_original("~/.claude-code-proxy/originals/../secret").is_none());
        assert!(local_proxy_original("src/main.rs").is_none());
    }

    #[test]
    fn streamed_turn_emits_thinking_deltas() {
        let mut turn = StreamedTurn::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let events = [
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Analisando "}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"o arquivo."}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig123"}}"#,
            ),
            ("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Feito."}}"#,
            ),
            ("content_block_stop", r#"{"type":"content_block_stop","index":1}"#),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ];
        for (ev, data) in events {
            turn.apply(ev, data, &tx).unwrap();
        }
        let mut got = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            got.push(ev);
        }
        assert_eq!(
            got,
            vec![
                AgentEvent::ThinkingStarted,
                AgentEvent::ThinkingDelta("Analisando ".into()),
                AgentEvent::ThinkingDelta("o arquivo.".into()),
                AgentEvent::ThinkingFinished,
                AgentEvent::TextDelta("Feito.".into()),
            ]
        );
        let (blocks, _) = turn.finish();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["thinking"], "Analisando o arquivo.");
        assert_eq!(blocks[0]["signature"], "sig123");
    }
}
