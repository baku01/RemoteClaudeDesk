//! RemoteClaudeDesk core: everything except the window.
//!
//! - `host`: the machine being accessed (shows the ID, approves connections, runs tools).
//! - `controller`: the machine running Claude Code (connects by ID, holds the session).
//! - `agent`: the harness between Claude (the Claude Code CLI, or the API) and the remote session.
//! - `net`: finding a computer by ID and connecting to it directly (LAN, IPv6, hole punching).

pub mod access;
pub mod agent;
pub mod controller;
pub mod discovery;
pub mod history;
pub mod host;
pub mod identity;
pub mod images;
pub mod net;
pub mod office;
pub mod permissions;
pub mod powershell;
pub mod protocol;
pub mod pty;
pub mod screen;
pub mod search;
pub mod text;
pub mod tools;
pub mod transfer;
pub mod update;
