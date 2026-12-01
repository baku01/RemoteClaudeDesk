//! Host and controller as two real `net::Node`s on this machine (QUIC over UDP), found by LAN
//! discovery or through a local DHT, and the agent loop against a fake proxy that speaks the
//! Anthropic Messages SSE format.

use std::sync::Mutex;
use std::time::Duration;

use rcd_core::agent::{Agent, AgentConfig, AgentEvent};
use rcd_core::controller::{self, ConnectStatus, RemoteSession, SessionEvent};
use rcd_core::host::{self, HostConfig, HostEvent};
use rcd_core::identity::{self, Identity};
use rcd_core::net::{self, rendezvous::Rendezvous, DhtMode, NetConfig, Node};
use rcd_core::protocol::{HostInfo, Op};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

/// Every step is bounded, so a regression fails with the step's name instead of hanging.
async fn step<T>(name: &str, fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(40), fut)
        .await
        .unwrap_or_else(|_| panic!("step timed out: {name}"))
}

/// Pinned host keys (`known_hosts.json`) go to a scratch directory, not the user's.
fn isolate_config() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("rcd-e2e-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("RCD_CONFIG_DIR", dir);
    });
}

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port()
}

fn config(host: bool, discovery_port: Option<u16>, dht: DhtMode, stun_servers: Vec<String>) -> NetConfig {
    NetConfig {
        port: 0,
        stun_servers,
        dht,
        port_mapping: false,
        discovery_port,
        host,
    }
}

struct Pair {
    host_node: Node,
    controller: Node,
    host: host::HostHandle,
}

impl Pair {
    fn id(&self) -> String {
        self.host_node.identity().id.clone()
    }
}

fn start_host(root: &std::path::Path, net: NetConfig) -> (Node, host::HostHandle, mpsc::UnboundedReceiver<HostEvent>) {
    let node = Node::start(Identity::generate(), net).unwrap();
    let (handle, events) = host::start(
        HostConfig {
            name: "test-host".into(),
            root: root.to_path_buf(),
        },
        node.clone(),
    );
    (node, handle, events)
}

/// Both on the "local network": found by broadcast discovery, no DHT.
fn lan_pair(root: &std::path::Path) -> (Pair, mpsc::UnboundedReceiver<HostEvent>) {
    isolate_config();
    let dport = free_udp_port();
    let (host_node, host, events) = start_host(root, config(true, Some(dport), DhtMode::Off, vec![]));
    let controller = Node::start(Identity::generate(), config(false, Some(dport), DhtMode::Off, vec![])).unwrap();
    (
        Pair {
            host_node,
            controller,
            host,
        },
        events,
    )
}

/// A stand-in STUN server: answers with the address each request came from.
async fn fake_stun() -> String {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            if let Some(txid) = net::stun::parse_binding_request(&buf[..n]) {
                let _ = socket.send_to(&net::stun::binding_response(&txid, from), from).await;
            }
        }
    });
    addr
}

/// Accepts (or rejects) the next connection request, like a click in the dialog, and reports
/// the verification code it showed.
fn decide(
    mut events: mpsc::UnboundedReceiver<HostEvent>,
    accept: bool,
) -> (mpsc::UnboundedReceiver<HostEvent>, mpsc::UnboundedReceiver<String>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (code_tx, code_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            match ev {
                HostEvent::Incoming(req) => {
                    assert_eq!(req.client_name, identity::machine_name());
                    let _ = code_tx.send(req.code.clone());
                    if accept {
                        req.accept(false)
                    } else {
                        req.reject()
                    }
                }
                other => {
                    let _ = tx.send(other);
                }
            }
        }
    });
    (rx, code_rx)
}

type Statuses = Mutex<Vec<ConnectStatus>>;

async fn connect(
    pair_controller: &Node,
    id: &str,
    statuses: &Statuses,
) -> anyhow::Result<(RemoteSession, HostInfo, mpsc::UnboundedReceiver<SessionEvent>)> {
    controller::connect(pair_controller, id, |s| statuses.lock().unwrap().push(s)).await
}

fn shown_code(statuses: &Statuses) -> Option<String> {
    statuses.lock().unwrap().iter().find_map(|s| match s {
        ConnectStatus::WaitingForApproval { code } => Some(code.clone()),
        _ => None,
    })
}

#[tokio::test]
async fn rejected_connection_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (pair, events) = lan_pair(dir.path());
    let (_rest, mut codes) = decide(events, false);
    let statuses = Statuses::default();
    let err = step("connect", connect(&pair.controller, &pair.host_node.identity().id, &statuses))
        .await
        .err()
        .expect("must be rejected");
    assert!(err.to_string().contains("recusou"), "{err}");
    // Both screens showed the same code.
    let host_code = codes.recv().await.unwrap();
    assert_eq!(shown_code(&statuses), Some(host_code));
}

#[tokio::test]
async fn unknown_id_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (pair, _events) = lan_pair(dir.path());
    let nobody = Identity::generate().id;
    let err = step("connect", connect(&pair.controller, &nobody, &Statuses::default()))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("rede local"), "{err}");
}

#[tokio::test]
async fn a_different_key_for_a_known_id_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (pair, events) = lan_pair(dir.path());
    // As if an earlier session had pinned another key for this ID.
    identity::known_hosts::remember(&pair.id(), &Identity::generate().public_key());
    let (mut events, _codes) = decide(events, true);
    let err = step("connect", connect(&pair.controller, &pair.id(), &Statuses::default()))
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("chave"), "{err}");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), events.recv()).await.is_err(),
        "the host never got to ask"
    );
}

async fn exercise_session(
    pair: Pair,
    dir: &std::path::Path,
    session: RemoteSession,
    info: HostInfo,
    mut session_events: mpsc::UnboundedReceiver<SessionEvent>,
    mut events: mpsc::UnboundedReceiver<HostEvent>,
) {
    assert_eq!(info.root, dir.display().to_string());
    assert_eq!(info.id, pair.id());
    assert!(matches!(
        step("session started", events.recv()).await,
        Some(HostEvent::SessionStarted { .. })
    ));

    let w = step(
        "write",
        session.call(Op::Write {
            path: "hello.txt".into(),
            content: "oi\n".into(),
        }),
    )
    .await
    .unwrap();
    assert!(w.ok, "{}", w.output);
    assert_eq!(std::fs::read_to_string(dir.join("hello.txt")).unwrap(), "oi\n");
    let cmd = if cfg!(windows) { "Get-Content hello.txt" } else { "cat hello.txt" };
    let b = step(
        "bash",
        session.call(Op::Bash {
            command: cmd.into(),
            timeout_ms: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(b.output.trim(), "oi");

    // Interactive terminal: type a command, see its output.
    session.pty_open(80, 24);
    // The shell computes 4002, so finding it proves the command ran (the echoed input only
    // contains "4000+2"). cmd.exe is the default shell on Windows.
    let command: &[u8] = if cfg!(windows) { b"set /a 4000+2\r" } else { b"echo $((4000+2))\r" };
    session.pty_input(command.to_vec());
    let mut seen = String::new();
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(ev) = session_events.recv().await {
            if let SessionEvent::PtyOutput(data) = ev {
                let text = String::from_utf8_lossy(&data);
                // Windows ConPTY asks for the cursor position on start and holds all output
                // until a terminal answers; the app's emulator does, this raw client must too.
                if text.contains("\x1b[6n") {
                    session.pty_input(b"\x1b[1;1R".to_vec());
                }
                seen.push_str(&text);
                if seen.contains("4002") {
                    return true;
                }
            }
        }
        false
    })
    .await;
    assert_eq!(found, Ok(true), "terminal output: {seen:?}");

    // The host's user ends the session: the controller is told why, and calls fail.
    pair.host.end_session();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match session_events.recv().await {
                Some(SessionEvent::Closed(reason)) => return reason,
                Some(_) => continue,
                None => return String::new(),
            }
        }
    })
    .await
    .unwrap();
    assert!(closed.contains("encerrou"), "{closed}");
    assert!(step("call after close", session.call(Op::List { path: ".".into() })).await.is_err());
}

#[tokio::test]
async fn lan_session_runs_tools_terminal_and_can_be_ended() {
    let dir = tempfile::tempdir().unwrap();
    let (pair, events) = lan_pair(dir.path());
    let (events, mut codes) = decide(events, true);
    let statuses = Statuses::default();
    let (session, info, session_events) = step("connect", connect(&pair.controller, &pair.id(), &statuses)).await.unwrap();
    assert_eq!(session.path(), net::PathKind::Lan);
    assert!(statuses.lock().unwrap().contains(&ConnectStatus::Found { lan: true }));
    assert_eq!(Some(codes.recv().await.unwrap()), shown_code(&statuses));
    assert_eq!(session.code(), shown_code(&statuses).unwrap());
    exercise_session(pair, dir.path(), session, info, session_events, events).await;
}

/// No broadcast discovery: the controller only has the ID, finds the host's record on a DHT
/// (a local testnet here, the BitTorrent DHT in the app), knocks, and both punch towards the
/// addresses STUN reported.
#[tokio::test]
async fn internet_session_found_through_the_dht() {
    isolate_config();
    let testnet = tokio::task::spawn_blocking(|| mainline::Testnet::builder(10).build().unwrap())
        .await
        .unwrap();
    let bootstrap = testnet.bootstrap.clone();
    let stun = vec![fake_stun().await];
    let dir = tempfile::tempdir().unwrap();
    let (host_node, host, events) = start_host(dir.path(), config(true, None, DhtMode::Bootstrap(bootstrap.clone()), stun.clone()));
    let controller = Node::start(
        Identity::generate(),
        config(false, None, DhtMode::Bootstrap(bootstrap.clone()), stun),
    )
    .unwrap();

    // The host is findable once its record is on the DHT.
    let mut status = host_node.status();
    step("host published", status.wait_for(|s| s.published)).await.unwrap();
    let published = status.borrow().clone();
    assert!(published.refreshed && published.public_v4.is_some(), "{published:?}");

    let pair = Pair {
        host_node,
        controller,
        host,
    };
    let (events, mut codes) = decide(events, true);
    let statuses = Statuses::default();
    let (session, info, session_events) = step("connect", connect(&pair.controller, &pair.id(), &statuses)).await.unwrap();
    assert!(statuses.lock().unwrap().contains(&ConnectStatus::Found { lan: false }));
    assert_eq!(Some(codes.recv().await.unwrap()), shown_code(&statuses));

    // The controller's knock is on the DHT, signed with its key.
    let observer = Rendezvous::start(Some(&bootstrap)).unwrap();
    // Publishing runs on its own and takes a moment; the session does not wait for it.
    let knock = step("knock", async {
        loop {
            if let Some(k) = observer.find_knock(&pair.id()).await {
                return k;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await;
    assert_eq!(knock.public_key(), Some(pair.controller.identity().public_key()));
    assert!(knock.nonce.is_some());

    exercise_session(pair, dir.path(), session, info, session_events, events).await;
    drop(testnet);
}

/// The host's half of hole punching: when a knock shows up on the DHT, the host starts sending
/// probes to the addresses in it (which is what opens the host's NAT for the controller).
#[tokio::test]
async fn host_punches_towards_a_knock() {
    isolate_config();
    let testnet = tokio::task::spawn_blocking(|| mainline::Testnet::builder(10).build().unwrap())
        .await
        .unwrap();
    let bootstrap = testnet.bootstrap.clone();
    let dir = tempfile::tempdir().unwrap();
    let (host_node, _host, _events) = start_host(dir.path(), config(true, None, DhtMode::Bootstrap(bootstrap.clone()), vec![]));

    // A "controller" that is only a UDP socket, knocking by hand.
    let listener = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let knocker = Identity::generate();
    let nonce = [0x5au8; 16];
    let mut knock = net::rendezvous::Record::new(&knocker, net::NatKind::Easy, None, vec![listener.local_addr().unwrap()]);
    knock.nonce = Some(nonce.iter().map(|b| format!("{b:02x}")).collect());
    let rv = Rendezvous::start(Some(&bootstrap)).unwrap();
    step(
        "knock",
        rv.publish(
            &host_node.identity().id,
            net::rendezvous::KNOCK_SALT,
            knock.encode(&knocker).unwrap(),
        ),
    )
    .await
    .unwrap();

    let mut buf = [0u8; 64];
    let (n, from) = step("probe from the host", listener.recv_from(&mut buf)).await.unwrap();
    assert_eq!(net::wire::decode(&buf[..n]), Some((net::wire::PROBE, nonce)));
    assert_eq!(
        from.port(),
        host_node.port(),
        "sent from the session socket, whose NAT mapping matters"
    );
    drop(testnet);
}

/// A fake proxy: answers each /v1/messages with the next scripted SSE reply and records the
/// request bodies.
async fn fake_proxy(replies: Vec<String>) -> (String, mpsc::UnboundedReceiver<Value>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for reply in replies {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let body = loop {
                let mut chunk = [0u8; 8192];
                let n = s.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(h) = text.find("\r\n\r\n") {
                    let len: usize = text[..h]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap();
                    if buf.len() >= h + 4 + len {
                        break buf[h + 4..h + 4 + len].to_vec();
                    }
                }
            };
            tx.send(serde_json::from_slice(&body).unwrap()).unwrap();
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            s.write_all(head.as_bytes()).await.unwrap();
            s.write_all(reply.as_bytes()).await.unwrap();
            s.shutdown().await.unwrap();
        }
    });
    (url, rx)
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {}\n\n: keepalive\n\n", e["type"].as_str().unwrap(), e))
        .collect()
}

#[tokio::test]
async fn agent_runs_claude_tool_calls_on_the_remote_host() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "linha um\nlinha dois\n").unwrap();
    let (pair, events) = lan_pair(dir.path());
    let _events = decide(events, true);
    let (session, info, _session_events) = step("connect", connect(&pair.controller, &pair.id(), &Statuses::default()))
        .await
        .unwrap();

    let tool_round = sse(&[
        json!({"type": "message_start", "message": {"id": "m1", "role": "assistant", "content": []}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Vou editar."}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "edit", "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"notes.txt\", \"old_str"}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "ing\": \"dois\", \"new_string\": \"2\"}"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}),
        json!({"type": "message_stop"}),
    ]);
    let final_round = sse(&[
        json!({"type": "message_start", "message": {"id": "m2", "role": "assistant", "content": []}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Pronto."}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        json!({"type": "message_stop"}),
    ]);
    let (url, mut requests) = fake_proxy(vec![tool_round, final_round]).await;

    let mut agent = Agent::new(
        AgentConfig {
            base_url: url,
            api_key: None,
            model: "claude-haiku-4-5-20251001".into(),
            effort: Some("high".into()),
        },
        &info,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.run_turn("troque dois por 2", &session, &tx).await.unwrap();

    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        "linha um\nlinha 2\n"
    );
    let mut seen = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        seen.push(ev);
    }
    assert!(
        seen.iter().any(|e| matches!(e, AgentEvent::ToolFinished { ok: true, .. })),
        "{seen:?}"
    );
    assert!(seen.contains(&AgentEvent::TextDelta("Pronto.".into())));

    // What the proxy needs to keep its live session: the same system and tools, the first
    // request's history as an exact prefix of the second, and the result tied to its call.
    let first = requests.recv().await.unwrap();
    let second = requests.recv().await.unwrap();
    assert_eq!(first["system"], second["system"]);
    assert_eq!(first["tools"], second["tools"]);
    assert_eq!(first["stream"], json!(true));
    assert_eq!(first["output_config"]["effort"], json!("high"));
    let (m1, m2) = (first["messages"].as_array().unwrap(), second["messages"].as_array().unwrap());
    assert_eq!(m1.len(), 1);
    assert_eq!(m2[0], m1[0]);
    assert_eq!(
        m2[1]["content"][1]["input"],
        json!({"path": "notes.txt", "old_string": "dois", "new_string": "2"})
    );
    assert_eq!(m2[2]["content"][0]["tool_use_id"], json!("toolu_1"));
    assert!(second["system"].as_str().unwrap().contains("test-host"));
}
