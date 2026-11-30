//! RemoteClaudeDesk core: everything except the window.
//!
//! - `host`: the machine being accessed (shows the ID, approves connections, runs tools).
//! - `controller`: the machine running Claude Code (connects by ID, holds the session).
//! - `agent`: the harness loop between the local Claude Code proxy and the remote session.

pub mod agent;
pub mod controller;
pub mod discovery;
pub mod host;
pub mod identity;
pub mod protocol;
pub mod pty;
pub mod tools;
pub mod update;
