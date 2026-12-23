//! The agent loop. RemoteClaudeDesk is the *harness*: Claude runs on this machine, and every
//! tool it calls is executed on the remote host through the accepted session.
//!
//! Claude runs one of two ways:
//! - `Backend::ClaudeCode` (the default): the Claude Code CLI (`claude`), on the user's own
//!   Claude login. The CLI drives the conversation and calls our tools through an in-process
//!   MCP server; see `cli`.
//! - `Backend::Anthropic`: this loop calls the Messages API directly, billed per token to the
//!   user's API key. The request asks for automatic prompt caching (the whole history up to its
//!   newest block is cached, and each request reads the previous prefix at a tenth of the
//!   price), tool results are capped, old screenshots are dropped from the history, and the
//!   thinking summary is requested explicitly.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use futures_util::future::BoxFuture;
use futures_util::StreamExt as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::controller::RemoteSession;
use crate::protocol::{HostInfo, Image, Op};
use crate::tools::{self, Outcome};

pub mod cli;
pub mod models;

pub const ANTHROPIC_API_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
/// Opus 5.5's own default on the API; `high` makes Claude think more on every request, and
/// thinking is billed as output, the dearest token.
pub const DEFAULT_EFFORT: &str = "medium";
const MAX_TOKENS: u32 = 32_000;
/// Straight to the API, where every character is paid for and then re-read from cache on every
/// later request: about 12,000 tokens, close to Claude Code's own limits. The system prompt
/// (`system_prompt`) states this number.
const MAX_RESULT_CHARS_API: usize = 50_000;
/// Retries of an API request refused for load (429, 5xx, 529) before anything streamed.
const MAX_RETRIES: u32 = 3;
const SETTINGS_FILE: &str = "claude.json";
/// Screenshots kept whole in the history sent to the API; older ones become a note.
const KEEP_SCREENSHOTS: usize = 3;
/// Older screenshots go this many at a time. Each removal changes the history before the cache
/// point, so the rest is cached anew once; in batches that happens once every few screenshots
/// instead of on every one (as in Anthropic's computer-use demo, `loop.py`, MIT).
const PRUNE_BATCH: usize = 5;
const INTERRUPTED: &str = "[Request interrupted by user for tool use]";
const PRUNED_SCREENSHOT: &str = "[Older image removed to save tokens. Take a new screenshot or read the file again if you need to see it.]";

/// Where Claude runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// The Claude Code CLI (`claude`) on this machine, on the user's own Claude login. Settings
    /// from before it chose the local proxy it replaced.
    #[default]
    #[serde(alias = "proxy")]
    ClaudeCode,
    /// The Anthropic Messages API, billed per token to the user's API key.
    Anthropic,
}

/// The user's choice in the app, in `claude.json` in the config directory.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaudeSettings {
    #[serde(default)]
    pub backend: Backend,
    /// The Anthropic API key, kept in a file only this user can read and never sent anywhere
    /// but the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

impl ClaudeSettings {
    pub fn path() -> Result<PathBuf> {
        Ok(crate::identity::config_dir()?.join(SETTINGS_FILE))
    }

    /// The saved settings, or the defaults (the Claude Code CLI) when there are none.
    pub fn load() -> Self {
        Self::path()
            .ok()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_vec_pretty(self)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        // `mode` only applies to new files; an older one is narrowed too.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        std::io::Write::write_all(&mut file, &json)?;
        Ok(())
    }

    /// `sk-ant-…WXYZ`, to show which key is saved without showing it.
    pub fn key_hint(&self) -> Option<String> {
        let key = self.api_key.as_deref()?.trim();
        let chars: Vec<char> = key.chars().collect();
        if chars.len() < 12 {
            return Some("…".into());
        }
        let head: String = chars[..7].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        Some(format!("{head}…{tail}"))
    }
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub backend: Backend,
    /// Base URL of the API (`/v1/messages` is appended), or where the Claude Code CLI was found.
    pub base_url: String,
    /// The API key (`Backend::Anthropic`).
    pub api_key: Option<String>,
    pub model: String,
    /// low | medium | high | xhigh | max
    pub effort: Option<String>,
}

impl AgentConfig {
    /// The defaults and the environment only (see `from_settings`).
    pub fn from_env() -> Self {
        Self::from_settings(&ClaudeSettings::default())
    }

    /// The user's settings, overridden by the environment: `RCD_BACKEND` (`cli` or
    /// `anthropic`), `RCD_CLAUDE_PATH` (see `cli::locate`), `ANTHROPIC_API_KEY` (when no key is
    /// saved), `ANTHROPIC_BASE_URL`, `RCD_MODEL`, `RCD_EFFORT`.
    pub fn from_settings(settings: &ClaudeSettings) -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let backend = match var("RCD_BACKEND").as_deref().map(str::trim) {
            Some("anthropic" | "api") => Backend::Anthropic,
            Some("cli" | "claude" | "claude-code" | "claude_code") => Backend::ClaudeCode,
            _ => settings.backend,
        };
        let (base_url, api_key) = match backend {
            Backend::ClaudeCode => (cli::located().map_or_else(|| "claude".into(), |e| e.display()), None),
            Backend::Anthropic => (
                var("ANTHROPIC_BASE_URL").unwrap_or_else(|| ANTHROPIC_API_URL.into()),
                settings
                    .api_key
                    .clone()
                    .filter(|k| !k.trim().is_empty())
                    .or_else(|| var("ANTHROPIC_API_KEY")),
            ),
        };
        Self {
            backend,
            base_url,
            api_key: api_key.map(|k| k.trim().to_string()),
            model: var("RCD_MODEL").unwrap_or_else(|| DEFAULT_MODEL.into()),
            effort: Some(var("RCD_EFFORT").unwrap_or_else(|| DEFAULT_EFFORT.into())),
        }
    }

    fn max_result_chars(&self) -> usize {
        match self.backend {
            Backend::Anthropic => MAX_RESULT_CHARS_API,
            Backend::ClaudeCode => cli::MAX_RESULT_CHARS,
        }
    }

    /// For error messages.
    fn service(&self) -> &'static str {
        match self.backend {
            Backend::Anthropic => "a API da Anthropic",
            Backend::ClaudeCode => "o Claude Code CLI",
        }
    }
}

/// Models from before adaptive thinking: the API answers 400 to `thinking: adaptive` and, but
/// for Opus 4.5, to `output_config.effort`.
const PRE_ADAPTIVE: [&str; 7] = [
    "claude-3",
    "claude-haiku-4",
    "claude-sonnet-4-2",
    "claude-sonnet-4-5",
    "claude-opus-4-2",
    "claude-opus-4-1",
    "claude-opus-4-5",
];

fn adaptive_thinking(model: &str) -> bool {
    !PRE_ADAPTIVE.iter().any(|p| model.starts_with(p))
}

fn effort_supported(model: &str) -> bool {
    adaptive_thinking(model) || model.starts_with("claude-opus-4-5")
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
    /// Tokens of one request (one per tool round), as the API reported them.
    Usage(Usage),
}

/// What one request cost, in the API's terms. Input is split three ways: `input` at full price,
/// `cache_read` at a tenth, `cache_write` at 1.25 times.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

impl Usage {
    /// Every input token, cached or not.
    pub fn total_input(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.output += other.output;
    }

    /// Takes the fields present in a `usage` object (`message_start` has all of them,
    /// `message_delta` the running totals).
    fn merge(&mut self, usage: &Value) {
        let set = |field: &mut u64, key: &str| {
            if let Some(n) = usage[key].as_u64() {
                *field = n;
            }
        };
        set(&mut self.input, "input_tokens");
        set(&mut self.cache_read, "cache_read_input_tokens");
        set(&mut self.cache_write, "cache_creation_input_tokens");
        set(&mut self.output, "output_tokens");
    }
}

/// Whether Claude can be reached as configured, without spending tokens: the CLI is installed
/// and runs, or the API accepts the key (listing models is free).
pub async fn check(config: &AgentConfig) -> bool {
    match config.backend {
        Backend::ClaudeCode => cli::version().await.is_some(),
        Backend::Anthropic => {
            let Some(key) = &config.api_key else { return false };
            let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(5)).build() else {
                return false;
            };
            let url = format!("{}/v1/models?limit=1", config.base_url.trim_end_matches('/'));
            client
                .get(url)
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
        }
    }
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
    /// `Backend::ClaudeCode`: the running CLI, between turns.
    cli: Option<cli::Process>,
    /// `Backend::ClaudeCode`: the CLI's session holding this conversation.
    cli_session: Option<String>,
}

impl Agent {
    pub fn new(config: AgentConfig, host: &HostInfo) -> Self {
        Self {
            system: system_prompt(host),
            config,
            client: reqwest::Client::new(),
            tools: tool_definitions(host.screen),
            messages: Vec::new(),
            cli: None,
            cli_session: None,
        }
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// Model and effort can change between turns (the CLI is restarted with them, continuing
    /// its session).
    pub fn set_model(&mut self, model: String, effort: Option<String>) {
        self.config.model = model;
        self.config.effort = effort;
    }

    /// Starts a fresh conversation on the same remote host.
    pub fn clear_history(&mut self) {
        self.messages.clear();
        self.cli = None;
        self.cli_session = None;
    }

    /// The conversation so far, in the Messages API's terms (what `history` saves).
    pub fn messages(&self) -> &[Value] {
        &self.messages
    }

    /// Continues a saved conversation (see `history`). A tool round cut short when it was saved
    /// is answered as interrupted before the next prompt.
    pub fn restore(&mut self, messages: Vec<Value>) {
        self.messages = messages;
        self.cli = None;
        self.cli_session = None;
    }

    /// `Backend::ClaudeCode`: the CLI session that holds this conversation (saved with it, see
    /// `history`), so a reopened conversation continues there.
    pub fn cli_session(&self) -> Option<&str> {
        self.cli_session.as_deref()
    }

    /// After `restore`: the conversation's CLI session, if it had one.
    pub fn set_cli_session(&mut self, session: Option<String>) {
        if self.cli_session != session {
            self.cli = None;
        }
        self.cli_session = session;
    }

    /// One user prompt, with the images attached to it, through every tool round, until Claude
    /// ends its turn.
    ///
    /// Cancelling (dropping the future) is safe: `messages` only grows at points where the
    /// history is valid, and `close_dangling_tool_calls` repairs an interrupted tool round.
    pub async fn run_turn(
        &mut self,
        prompt: &str,
        images: &[Image],
        runner: &dyn ToolRunner,
        events: &UnboundedSender<AgentEvent>,
    ) -> Result<()> {
        if self.config.backend == Backend::ClaudeCode {
            return self.run_turn_cli(prompt, images, runner, events).await;
        }
        self.close_dangling_tool_calls();
        self.push_user_blocks(prompt_blocks(prompt, images));
        loop {
            self.prune_old_screenshots();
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
                let outcome = if name == "todo" {
                    todo(&input)
                } else {
                    run_tool(&name, &input, runner).await
                };
                let output = tools::truncate_middle(&outcome.output, self.config.max_result_chars());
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

    /// API only: all but the newest `KEEP_SCREENSHOTS` screenshots become a short note, in
    /// batches of `PRUNE_BATCH` (so the cached prefix changes rarely). The CLI manages its own
    /// context.
    fn prune_old_screenshots(&mut self) {
        if self.config.backend != Backend::Anthropic {
            return;
        }
        // (message, tool result, part) of every image, oldest first.
        let mut images = Vec::new();
        for (m, message) in self.messages.iter().enumerate().filter(|(_, m)| m["role"] == "user") {
            for (r, result) in message["content"].as_array().into_iter().flatten().enumerate() {
                for (p, part) in result["content"].as_array().into_iter().flatten().enumerate() {
                    if result["type"] == "tool_result" && part["type"] == "image" {
                        images.push((m, r, p));
                    }
                }
            }
        }
        let excess = images.len().saturating_sub(KEEP_SCREENSHOTS);
        for &(m, r, p) in &images[..excess - excess % PRUNE_BATCH] {
            self.messages[m]["content"][r]["content"][p] = json!({ "type": "text", "text": PRUNED_SCREENSHOT });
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
        // Claude Code's words, which the model knows.
        let results = ids
            .into_iter()
            .map(|id| json!({ "type": "tool_result", "tool_use_id": id, "is_error": true, "content": [{ "type": "text", "text": INTERRUPTED }] }))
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
        let model = self.config.model.as_str();
        if let Some(effort) = self.config.effort.as_ref().filter(|_| effort_supported(model)) {
            body["output_config"] = json!({ "effort": effort });
        }
        // Automatic caching: everything up to the newest block is cached, and the next request
        // (same system, tools and history, plus more) reads it at 10% of the price.
        body["cache_control"] = json!({ "type": "ephemeral" });
        // Claude 5 models think by default but hide it; ask for the summary the thread shows
        // (billed the same). Older Opus and Sonnet 4.x think only when asked.
        if adaptive_thinking(model) {
            body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
        }
        body
    }

    fn send(&self) -> reqwest::RequestBuilder {
        let url = format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'));
        let req = self
            .client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .json(&self.request_body());
        req.header("x-api-key", self.config.api_key.as_deref().unwrap_or_default())
    }

    /// One streamed request; returns the assistant content blocks and the stop reason.
    async fn request(&self, events: &UnboundedSender<AgentEvent>) -> Result<(Vec<Value>, String)> {
        if self.config.api_key.is_none() {
            bail!("falta a chave da API da Anthropic: informe-a na tela inicial (Claude → API da Anthropic)");
        }
        let service = self.config.service();
        let mut attempt = 0;
        let resp = loop {
            let resp = self.send().send().await.map_err(|e| anyhow!("falha ao chamar {service}: {e}"))?;
            let status = resp.status();
            if status.is_success() {
                break resp;
            }
            // Overloaded or rate limited: the API asks to come back shortly.
            if matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504 | 529) && attempt < MAX_RETRIES {
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                    .map(Duration::from_secs)
                    .unwrap_or(Duration::from_secs(2 << attempt))
                    .min(Duration::from_secs(30));
                attempt += 1;
                tokio::time::sleep(wait).await;
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(String::from))
                .unwrap_or(text);
            if status.as_u16() == 401 {
                bail!("a API da Anthropic recusou a chave (401): {message}");
            }
            bail!("{service} respondeu {status}: {message}");
        };

        let done = |turn: StreamedTurn| {
            if turn.usage != Usage::default() {
                let _ = events.send(AgentEvent::Usage(turn.usage));
            }
            turn.finish()
        };
        let mut turn = StreamedTurn::default();
        let mut parser = SseParser::default();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| anyhow!("a resposta de {service} foi interrompida: {e}"))?;
            for (event, data) in parser.push(&chunk) {
                if turn.apply(&event, &data, events)? {
                    return Ok(done(turn));
                }
            }
        }
        if turn.stop_reason.is_some() {
            return Ok(done(turn));
        }
        bail!("a resposta de {service} terminou antes do fim da mensagem")
    }
}

/// A prompt as user content: the images first, as the vision docs advise, then the text.
fn prompt_blocks(prompt: &str, images: &[Image]) -> Vec<Value> {
    let mut blocks: Vec<Value> = images
        .iter()
        .map(|image| json!({ "type": "image", "source": { "type": "base64", "media_type": image.media_type, "data": image.data } }))
        .collect();
    if !prompt.trim().is_empty() || blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": prompt }));
    }
    blocks
}

/// The `todo` tool runs here, not on the host: the list lives in the conversation, and its
/// result is what the user sees.
fn todo(input: &Value) -> Outcome {
    let Some(items) = input["items"].as_array() else {
        return Outcome::err("items must be a list of {content, status}");
    };
    let mut out = String::new();
    for item in items {
        let content = item["content"].as_str().unwrap_or_default().trim();
        if content.is_empty() {
            continue;
        }
        let mark = match item["status"].as_str() {
            Some("done") => "[x]",
            Some("in_progress") => "[>]",
            _ => "[ ]",
        };
        out.push_str(&format!("{mark} {content}\n"));
    }
    if out.is_empty() {
        out = "(empty list)".into();
    }
    Outcome::ok(out)
}

async fn run_tool(name: &str, input: &Value, runner: &dyn ToolRunner) -> Outcome {
    let op = match Op::from_tool_call(name, input) {
        Ok(op) => op,
        Err(e) => {
            return Outcome::err(format!("{e:#}"));
        }
    };
    match runner.run(op).await {
        Ok(outcome) => outcome,
        Err(e) => Outcome::err(format!("{e:#}")),
    }
}

/// Accumulates one streamed assistant message.
#[derive(Default)]
struct StreamedTurn {
    blocks: Vec<Option<Value>>,
    partial_json: Vec<String>,
    stop_reason: Option<String>,
    usage: Usage,
}

impl StreamedTurn {
    /// Returns true at `message_stop`.
    fn apply(&mut self, event: &str, data: &str, events: &UnboundedSender<AgentEvent>) -> Result<bool> {
        if data.is_empty() {
            return Ok(false);
        }
        let mut v: Value = serde_json::from_str(data).map_err(|e| anyhow!("evento SSE inválido ({event}): {e}"))?;
        if !v["type"].is_string() {
            v["type"] = json!(event);
        }
        self.apply_value(&v, events)
    }

    /// One already-parsed stream event (the CLI's `stream_event`s carry them as JSON).
    fn apply_value(&mut self, v: &Value, events: &UnboundedSender<AgentEvent>) -> Result<bool> {
        let kind = v["type"].as_str().unwrap_or_default();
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
            "message_start" => self.usage.merge(&v["message"]["usage"]),
            "message_delta" => {
                if let Some(reason) = v["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_string());
                }
                self.usage.merge(&v["usage"]);
            }
            "message_stop" => return Ok(true),
            "error" => bail!("{}", v["error"]["message"].as_str().unwrap_or("erro no stream")),
            _ => {} // ping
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
                // Encrypted thinking: the API wants it back untouched, like signed thinking.
                Some("redacted_thinking") => true,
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
                // ":" comments are keepalives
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
         Find things with grep and glob rather than reading or listing everything. Office files and images need \
         no other program: read shows images to you, Word and PDF as text; xlsx_read/xlsx_write and docx_write read and change workbooks \
         and documents in place.\n\n\
         The person chooses an access mode (read only, changes in the working directory, or full access) and the \
         remote computer enforces it. When a tool is refused because of it, do not look for a way around: say what \
         you need and ask them to change the mode.\n\n\
         Tool results over 50,000 characters are cut in the middle, and every result stays in the \
         conversation: read large files in parts (offset/limit) and filter command output (grep, Select-String, \
         head) instead of printing everything.\n\n\
         {powershell}Reply in the language the user writes in.{screen}",
        powershell = powershell_prompt(&host.shell),
        screen = if host.screen { SCREEN_PROMPT } else { "" },
        name = host.name,
        id = crate::identity::format_id(&host.id),
        os = host.os,
        root = host.root,
        shell = host.shell,
    )
}

/// How to write commands for a Windows host (`HostInfo::shell`; plain `powershell` from hosts
/// older than `powershell`, which run Windows PowerShell).
fn powershell_prompt(shell: &str) -> String {
    let shell = shell.to_lowercase();
    if !shell.contains("powershell") {
        return String::new();
    }
    let core = shell.contains("powershell 7");
    // By name in 5.1; PowerShell 7 dropped that name's meaning and takes a code page.
    let ansi = if core { "1252" } else { "Default" };
    let version = if core {
        ""
    } else {
        "- This is Windows PowerShell 5.1: `&&`, `||`, `??`, `?.` and `a ? b : c` are syntax errors there. Use `;` and \
         `if`, and check `$LASTEXITCODE` after a program.\n"
    };
    format!(
        "Writing PowerShell for this computer:\n\
         {version}\
         - The bash tool takes a whole script, of any length, as `command`. Do not save a .ps1 only to run it, and do \
         not wrap commands in `powershell -Command` or `-File`.\n\
         - To run a script file that is there already: `& '.\\folder\\name.ps1' -Param value`. A bare `name.ps1` is not \
         looked up in the current folder.\n\
         - Quote every path, in single quotes when it has no variable, and use -LiteralPath for names with [ ]. Use \
         `$env:USERPROFILE` and `[Environment]::GetFolderPath('Desktop')` instead of guessing a folder: Desktop and \
         Documents are often inside OneDrive, and their names may be translated.\n\
         - Read text files with the read tool, which recognizes their encoding. Get-Content assumes UTF-8 here: if \
         accents come out as `�`, the file is ANSI, so pass `-Encoding {ansi}`, also when writing it back.\n\
         - In double quotes write `${{name}}:` when a colon follows a variable. The escape character is the backtick, \
         not the backslash.\n\
         - After an error, read the line and column it names and fix that; do not resend the same script.\n\n"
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
    - To start a program, or open a file or URL in its program, use screen_act's open action, not bash: \
      it finds programs by their usual name (\"Excel\", \"Calculadora\") and waits for the window.\n\
    - Take a screenshot only when the elements do not show what you need (games, canvases, images, apps \
      that list nothing). Screenshots are costly; to read small text, zoom into a region of the last one \
      instead of taking another.\n\
    - Windows' administrator prompt (UAC) and the lock screen cannot be controlled: ask the remote owner \
      to click Yes or unlock, and wait.\n\
    - The owner may be using the computer too; do not fight for the mouse, and stop if asked.";

/// The tools offered to Claude: the screen ones only when the host allowed them. Names and
/// formats follow DeepSeek Harness's (see `tools.rs`).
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
                                { "type": "object", "description": "Move the pointer without clicking (to open hover menus or tooltips).", "properties": with_target(json!({
                                    "action": { "const": "move" }
                                })), "required": ["action"] },
                                { "type": "object", "description": "Open a program by name (Excel, Calculadora, Visual Studio Code), a file or folder path in its default program, or a URL; waits for the window and brings it to the front.", "properties": {
                                    "action": { "const": "open" },
                                    "target": { "type": "string" }
                                }, "required": ["action", "target"] },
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
            "description": "Read a file on the remote computer. Returns numbered lines (`N: text`). Without offset/limit it returns up to 2000 lines from the start; for large files, read a window with offset (1-based first line) and limit. Reading a directory lists it. Image files (PNG, JPEG, GIF, WebP, BMP, TIFF) come back as the image itself, which you see; large ones are scaled down, and the result says how to map coordinates back. Word (.docx) and PDF files come back as their text (headings as #, table rows as | a | b |, PDF pages marked); a workbook (.xlsx) as its sheets and first rows, as xlsx_read does.",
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
            "description": "Run a non-interactive shell command on the remote computer, in the working directory, and return its stdout, stderr and exit code. Uses the remote shell named in the system prompt (PowerShell on Windows). The command can be a whole multi-line script; it is run exactly as written, with no extra quoting or escaping needed.",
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
        },
        {
            "name": "grep",
            "description": "Search file contents on the remote computer with a regular expression. Returns `path:line: text` for each match, paths relative to `path`. Skips hidden files, binary files (so .xlsx, .docx and .pdf are not searched: use xlsx_read with query, or read) and what .gitignore excludes. Much cheaper than reading files to find something.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression (Rust syntax), or plain text with literal." },
                    "path": { "type": "string", "description": "Directory to search (default: the working directory)." },
                    "include": { "type": "string", "description": "Only files matching this glob, such as *.rs or src/**/*.ts." },
                    "literal": { "type": "boolean", "description": "Treat pattern as plain text." },
                    "ignore_case": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum matches (default 100)." }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "glob",
            "description": "Find files on the remote computer by name pattern, newest first. A pattern without / matches names in any folder (*.xlsx); with / it matches paths (src/**/*.rs). Skips hidden files and what .gitignore excludes.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string", "description": "Directory to search (default: the working directory)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum paths (default 200)." }
                },
                "required": ["pattern"]
            }
        },
        {
            "name": "xlsx_read",
            "description": "Read an Excel workbook (.xlsx, .xlsm) on the remote computer: its sheets with their used ranges, then the cells of a range, one line per row, each cell with its address (`B2: 31`; a formula as `C2: =B2*2 → 62`, with its last calculated value). Without range: the first 60 rows. With query: every cell containing that text, in all sheets or in `sheet`. Use the addresses to edit with xlsx_write.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "sheet": { "type": "string", "description": "Sheet name (default: the first)." },
                    "range": { "type": "string", "description": "A1 notation: A1:F40, B2, or whole columns A:C." },
                    "query": { "type": "string", "description": "Find the cells containing this text." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "xlsx_write",
            "description": "Set cells of an Excel workbook (.xlsx) on the remote computer and save it, keeping everything else (formatting, other sheets, charts). Creates the file, or the sheet, when missing. Values: text, numbers, true/false, formulas as \"=SUM(B2:B9)\" (prefer formulas to computed numbers so the sheet stays live), or null to clear. Formulas are calculated when the file is opened in Excel. If the workbook is open in Excel, close it first (or edit it on screen), or Excel may overwrite the change.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "sheet": { "type": "string", "description": "Sheet name (default: the first; created if missing)." },
                    "cells": { "type": "object", "description": "Address to value, such as {\"A1\": \"Total\", \"B1\": \"=SUM(B2:B9)\", \"C3\": 12.5, \"D4\": null}.", "additionalProperties": true }
                },
                "required": ["path", "cells"]
            }
        },
        {
            "name": "docx_write",
            "description": "Write a Word document (.docx) on the remote computer. create: a new file (never overwrites). append: add paragraphs at the end, in the document's own heading styles. replace: change text inside one paragraph, keeping the rest of the document (tables, images, formatting) untouched; read the document first and copy old_text exactly. In content, each line is a paragraph; # , ## , ### make headings and - makes a bullet.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "mode": { "enum": ["create", "append", "replace"] },
                    "content": { "type": "string", "description": "The paragraphs to write, or for replace the new text (one line)." },
                    "old_text": { "type": "string", "description": "For replace: text inside the one paragraph to change." }
                },
                "required": ["path", "mode", "content"]
            }
        },
        {
            "name": "todo",
            "description": "Keep a short checklist for a task with several steps, shown to the user. Send the whole list each time, with each item's status; mark an item in_progress before starting it and done right after. Skip it for simple one-step tasks.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": { "type": "string" },
                                "status": { "enum": ["pending", "in_progress", "done"] }
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["items"]
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(backend: Backend) -> Agent {
        let host = HostInfo {
            id: "123456789".into(),
            name: "pc".into(),
            os: "Windows".into(),
            root: "C:\\".into(),
            shell: "powershell".into(),
            screen: true,
        };
        let config = AgentConfig {
            backend,
            base_url: String::new(),
            api_key: None,
            model: DEFAULT_MODEL.into(),
            effort: None,
        };
        Agent::new(config, &host)
    }

    #[test]
    fn attached_images_come_before_the_prompt() {
        let image = Image {
            media_type: "image/jpeg".into(),
            data: "abc".into(),
        };
        let blocks = prompt_blocks("o que é isto?", std::slice::from_ref(&image));
        assert_eq!(
            blocks,
            [
                json!({ "type": "image", "source": { "type": "base64", "media_type": "image/jpeg", "data": "abc" } }),
                json!({ "type": "text", "text": "o que é isto?" }),
            ]
        );
        // An image alone is a prompt too; nothing at all is still a (blank) text.
        assert_eq!(prompt_blocks("  ", std::slice::from_ref(&image)).len(), 1);
        assert_eq!(prompt_blocks("", &[]), [json!({ "type": "text", "text": "" })]);
    }

    #[test]
    fn a_restored_conversation_continues_where_it_stopped() {
        let mut first = agent(Backend::Anthropic);
        first.push_user_blocks(prompt_blocks("oi", &[]));
        first
            .messages
            .push(json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "read", "input": {} }] }));
        let saved = first.messages().to_vec();

        let mut second = agent(Backend::Anthropic);
        second.restore(saved.clone());
        assert_eq!(second.messages(), saved.as_slice());
        // The tool call that never got its result is closed before the next prompt.
        second.close_dangling_tool_calls();
        assert_eq!(second.messages().last().unwrap()["content"][0]["tool_use_id"], "t1");
    }

    fn screenshot_round(agent: &mut Agent, n: usize) {
        let id = format!("toolu_{n}");
        agent
            .messages
            .push(json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": id, "name": "screenshot", "input": {} }] }));
        agent.messages.push(
            json!({ "role": "user", "content": [{ "type": "tool_result", "tool_use_id": id, "content": [
            { "type": "text", "text": "Screenshot" },
            { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": format!("img{n}") } },
        ] }] }),
        );
    }

    fn images(agent: &Agent) -> Vec<String> {
        agent
            .messages
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .flat_map(|r| r["content"].as_array().cloned().unwrap_or_default())
            .filter(|p| p["type"] == "image")
            .map(|p| p["source"]["data"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[test]
    fn old_screenshots_leave_the_api_history_in_batches() {
        let mut api = agent(Backend::Anthropic);
        for n in 0..7 {
            screenshot_round(&mut api, n);
        }
        api.prune_old_screenshots();
        assert_eq!(
            images(&api).len(),
            7,
            "below keep + batch nothing changes, so the cache keeps hitting"
        );
        screenshot_round(&mut api, 7);
        api.prune_old_screenshots();
        assert_eq!(images(&api), ["img5", "img6", "img7"]);
        let first = &api.messages[1]["content"][0]["content"];
        assert_eq!(first[0]["text"], "Screenshot", "the caption stays");
        assert_eq!(first[1], json!({ "type": "text", "text": PRUNED_SCREENSHOT }));

        // The CLI keeps its own context; what is saved here stays whole.
        let mut cli = agent(Backend::ClaudeCode);
        for n in 0..12 {
            screenshot_round(&mut cli, n);
        }
        cli.prune_old_screenshots();
        assert_eq!(images(&cli).len(), 12);
    }

    #[test]
    fn usage_comes_from_message_start_and_delta() {
        let mut turn = StreamedTurn::default();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let start = r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"cache_read_input_tokens":3000,"cache_creation_input_tokens":200,"output_tokens":1}}}"#;
        let delta = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":345}}"#;
        turn.apply("message_start", start, &tx).unwrap();
        turn.apply("message_delta", delta, &tx).unwrap();
        let expected = Usage {
            input: 12,
            cache_read: 3000,
            cache_write: 200,
            output: 345,
        };
        assert_eq!(turn.usage, expected);
        assert_eq!(turn.usage.total_input(), 3212);
    }

    #[test]
    fn windows_hosts_get_the_powershell_rules_of_their_version() {
        assert_eq!(powershell_prompt("/bin/zsh"), "");
        for old in ["powershell", "Windows PowerShell 5.1"] {
            assert!(powershell_prompt(old).contains("syntax errors there"), "{old}");
        }
        let new = powershell_prompt("PowerShell 7 (pwsh)");
        assert!(
            !new.contains("5.1") && new.contains("${name}:") && new.contains(r"'.\folder\name.ps1'"),
            "{new}"
        );
    }

    #[test]
    fn api_options_follow_what_each_model_accepts() {
        for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5", "claude-opus-4-7"] {
            assert!(adaptive_thinking(model) && effort_supported(model), "{model}");
        }
        assert!(!adaptive_thinking("claude-haiku-4-5-20251001") && !effort_supported("claude-haiku-4-5-20251001"));
        assert!(!adaptive_thinking("claude-opus-4-5-20251101") && effort_supported("claude-opus-4-5-20251101"));
    }

    #[test]
    fn saved_key_is_shown_by_its_ends_only() {
        let settings = ClaudeSettings {
            backend: Backend::Anthropic,
            api_key: Some("sk-ant-api03-SECRETSECRET-WXYZ".into()),
        };
        assert_eq!(settings.key_hint().as_deref(), Some("sk-ant-…WXYZ"));
        let json = serde_json::to_string(&settings).unwrap();
        assert_eq!(serde_json::from_str::<ClaudeSettings>(&json).unwrap(), settings);
        // An empty file means the CLI, and so does the local proxy it replaced.
        assert_eq!(serde_json::from_str::<ClaudeSettings>("{}").unwrap().backend, Backend::ClaudeCode);
        let old: ClaudeSettings = serde_json::from_str(r#"{"backend":"proxy","api_key":"k"}"#).unwrap();
        assert_eq!((old.backend, old.api_key.as_deref()), (Backend::ClaudeCode, Some("k")));
    }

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
