//! End-to-end check against the real Claude: a host on localhost (auto-accepted) in a temporary
//! directory, and two prompts that make Claude write and read a file there and then recall it.
//!
//!     cargo run -p rcd-core --example claude_smoke [model]
//!
//! Uses the Claude Code CLI (`claude`, logged in), or the API with `RCD_BACKEND=anthropic` and
//! `ANTHROPIC_API_KEY`, so it spends a little of the subscription or the key.

use rcd_core::agent::{Agent, AgentConfig, AgentEvent};
use rcd_core::controller;
use rcd_core::host::{self, HostConfig, HostEvent};
use rcd_core::identity::Identity;
use rcd_core::net::{DhtMode, NetConfig, Node};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    // Two nodes on this machine, found by LAN discovery on a spare port.
    let dport = std::net::UdpSocket::bind("0.0.0.0:0")?.local_addr()?.port();
    let net = |host| NetConfig {
        port: 0,
        stun_servers: vec![],
        dht: DhtMode::Off,
        port_mapping: false,
        discovery_port: Some(dport),
        host,
        log: None,
    };
    let host_node = Node::start(Identity::generate(), net(true))?;
    let controller_node = Node::start(Identity::generate(), net(false))?;
    let (_host, mut host_events) = host::start(
        HostConfig {
            name: "smoke-host".into(),
            root: dir.path().to_path_buf(),
        },
        host_node.clone(),
    );
    tokio::spawn(async move {
        while let Some(ev) = host_events.recv().await {
            match ev {
                HostEvent::Incoming(req) => req.accept(false),
                HostEvent::Activity(a) => eprintln!("[host] {:?} {}", a.state, a.text),
                other => eprintln!("[host] {other:?}"),
            }
        }
    });

    let (session, info, _events) =
        controller::connect(&controller_node, &host_node.identity().id, |s| eprintln!("[controller] {s:?}")).await?;
    let mut config = AgentConfig::from_env();
    config.model = std::env::args().nth(1).unwrap_or_else(|| "claude-haiku-5-5".into());
    config.effort = None;
    let mut agent = Agent::new(config, &info);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let printer = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::TextDelta(t) => eprint!("{t}"),
                AgentEvent::ThinkingStarted => eprint!("\n[thinking] "),
                AgentEvent::ThinkingDelta(t) => eprint!("{t}"),
                AgentEvent::ThinkingFinished => eprintln!("\n[/thinking]"),
                AgentEvent::ToolStarted { name, input, .. } => eprintln!("\n[tool] {name} {input}"),
                AgentEvent::ToolFinished { ok, output, .. } => eprintln!("[result ok={ok}] {}", output.lines().next().unwrap_or("")),
                AgentEvent::Usage(u) => eprintln!(
                    "\n[usage] input={} cache_read={} cache_write={} output={}",
                    u.input, u.cache_read, u.cache_write, u.output
                ),
            }
        }
    });
    agent
        .run_turn(
            "Use the write tool to create smoke.txt containing exactly the line `rcd ok`, then use the read tool on it, then reply with one short sentence.",
            &[],
            &session,
            &tx,
        )
        .await?;
    // The same conversation continues (the CLI keeps it in its session).
    agent
        .run_turn(
            "What exact line did you write in smoke.txt? Answer with the line only.",
            &[],
            &session,
            &tx,
        )
        .await?;
    drop(tx);
    printer.await?;
    let content = std::fs::read_to_string(dir.path().join("smoke.txt"))?;
    eprintln!("\n\nsmoke.txt on the host: {content:?}");
    anyhow::ensure!(content.trim() == "rcd ok", "unexpected file content");
    eprintln!("OK");
    Ok(())
}
