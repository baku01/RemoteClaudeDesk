//! Host and controller as two real `net::Node`s on this machine (QUIC over UDP), found by LAN
//! discovery or through a local DHT, and the agent loop against a fake Messages endpoint that
//! speaks the Anthropic SSE format and a fake Claude Code CLI that speaks its stream-json.

use std::sync::Mutex;
use std::time::Duration;

use rcd_core::access::Access;
use rcd_core::agent::{Agent, AgentConfig, AgentEvent, Backend};
use rcd_core::controller::{self, ConnectStatus, RemoteSession, SessionEvent};
use rcd_core::host::{self, HostConfig, HostEvent};
use rcd_core::identity::{self, Identity};
use rcd_core::net::{self, rendezvous::Rendezvous, DhtMode, NetConfig, Node};
use rcd_core::protocol::{HostInfo, Op};
use rcd_core::transfer::{self, Progress};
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
        // RCD_E2E_NETLOG=<dir> keeps each side's network log there, for debugging a failure.
        log: std::env::var_os("RCD_E2E_NETLOG").map(|d| std::path::PathBuf::from(d).join(if host { "host.log" } else { "controller.log" })),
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
    events: mpsc::UnboundedReceiver<HostEvent>,
    accept: bool,
) -> (mpsc::UnboundedReceiver<HostEvent>, mpsc::UnboundedReceiver<String>) {
    decide_with(events, accept.then_some(false))
}

/// `Some(screen)` accepts, with or without screen control; `None` rejects.
fn decide_with(
    mut events: mpsc::UnboundedReceiver<HostEvent>,
    answer: Option<bool>,
) -> (mpsc::UnboundedReceiver<HostEvent>, mpsc::UnboundedReceiver<String>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let (code_tx, code_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            match ev {
                HostEvent::Incoming(req) => {
                    assert_eq!(req.client_name, identity::machine_name());
                    let _ = code_tx.send(req.code.clone());
                    match answer {
                        Some(screen) => req.accept(screen),
                        None => req.reject(),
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

/// Files both ways, each on a stream of its own: a folder (with an empty folder inside) and a
/// file up, then back down under names not taken yet; refusals and missing files are errors.
async fn exercise_transfers(session: &RemoteSession, info: &HostInfo, dir: &std::path::Path) {
    let no_parts = |root: &std::path::Path| {
        let left: Vec<_> = transfer::walk(root)
            .unwrap()
            .files
            .into_iter()
            .filter(|f| f.path.ends_with(".rcd-part"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    };
    let local = tempfile::tempdir().unwrap();
    let folder = local.path().join("pacote");
    std::fs::create_dir_all(folder.join("sub").join("vazia")).unwrap();
    let data: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(folder.join("sub").join("dados.bin"), &data).unwrap();
    std::fs::write(local.path().join("nota.txt"), "olá").unwrap();

    let progress = Progress::default();
    let sent = step(
        "upload",
        transfer::upload(session, &[folder.clone(), local.path().join("nota.txt")], &info.root, &progress),
    )
    .await
    .unwrap();
    assert_eq!(sent, 2);
    assert_eq!(progress.fraction(), 1.0);
    assert_eq!(std::fs::read(dir.join("pacote").join("sub").join("dados.bin")).unwrap(), data);
    assert!(dir.join("pacote").join("sub").join("vazia").is_dir());
    assert_eq!(std::fs::read_to_string(dir.join("nota.txt")).unwrap(), "olá");
    no_parts(dir);

    let back = tempfile::tempdir().unwrap();
    let progress = Progress::default();
    let got = step(
        "download a folder",
        transfer::download(session, &format!("{}/pacote", info.root), back.path(), &progress),
    )
    .await
    .unwrap();
    assert_eq!(got, back.path().join("pacote"));
    assert_eq!(std::fs::read(got.join("sub").join("dados.bin")).unwrap(), data);
    assert!(got.join("sub").join("vazia").is_dir());
    assert_eq!(progress.fraction(), 1.0);
    // A relative path is the session folder's; the second copy gets a new name.
    for expected in ["nota.txt", "nota (1).txt"] {
        let got = step(
            "download a file",
            transfer::download(session, "nota.txt", back.path(), &Progress::default()),
        )
        .await
        .unwrap();
        assert_eq!(got, back.path().join(expected));
        assert_eq!(std::fs::read_to_string(&got).unwrap(), "olá");
    }
    no_parts(back.path());

    // Read-only: the host refuses before any byte is sent.
    session.set_access(Access::ReadOnly);
    let refused = step(
        "upload refused",
        transfer::upload(session, &[local.path().join("nota.txt")], "outra", &Progress::default()),
    )
    .await;
    assert!(format!("{:#}", refused.unwrap_err()).contains(Access::ReadOnly.label()));
    assert!(!dir.join("outra").exists());
    session.set_access(Access::default());

    let missing = step(
        "download a missing file",
        transfer::download(session, "nao-existe.txt", back.path(), &Progress::default()),
    )
    .await;
    assert!(missing.is_err());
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

    exercise_transfers(&session, &info, dir).await;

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

/// A host already visited is reached at its last address, with no search at all: this is what
/// connects quickly to another subnet, where broadcasts do not arrive.
#[tokio::test]
async fn reconnects_to_the_last_known_address() {
    let dir = tempfile::tempdir().unwrap();
    let (pair, events) = lan_pair(dir.path());
    let (mut events, _codes) = decide(events, true);
    let first = step("first connect", connect(&pair.controller, &pair.id(), &Statuses::default()))
        .await
        .unwrap();
    assert!(!identity::known_addresses::load(&pair.id()).is_empty());
    drop(first);
    step("first session over", async {
        while !matches!(events.recv().await, Some(HostEvent::SessionEnded { .. }) | None) {}
    })
    .await;
    // The host takes the next session once the old connection is gone.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let blind = Node::start(Identity::generate(), config(false, None, DhtMode::Off, vec![])).unwrap();
    let statuses = Statuses::default();
    let (session, _info, _events) = step("reconnect", connect(&blind, &pair.id(), &statuses)).await.unwrap();
    assert_eq!(session.path(), net::PathKind::Lan);
    assert!(!statuses.lock().unwrap().iter().any(|s| matches!(s, ConnectStatus::Found { .. })));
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

/// A fake Messages endpoint: answers each /v1/messages with the next scripted SSE reply and
/// records the request bodies.
async fn fake_messages(replies: Vec<String>) -> (String, mpsc::UnboundedReceiver<Value>) {
    let (url, mut raw) = fake_api(replies.into_iter().map(|r| (200, r)).collect()).await;
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some((_, body)) = raw.recv().await {
            let _ = tx.send(body);
        }
    });
    (url, rx)
}

/// Answers each request with the next `(status, body)`, SSE when 200, and records the request
/// head (lowercased) and body.
async fn fake_api(replies: Vec<(u16, String)>) -> (String, mpsc::UnboundedReceiver<(String, Value)>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for (status, reply) in replies {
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
            let text = String::from_utf8_lossy(&buf).to_string();
            let request_head = text[..text.find("\r\n\r\n").unwrap()].to_ascii_lowercase();
            tx.send((request_head, serde_json::from_slice(&body).unwrap())).unwrap();
            let head = if status == 200 {
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_string()
            } else {
                format!(
                    "HTTP/1.1 {status} Busy\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                )
            };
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
    let (url, mut requests) = fake_messages(vec![tool_round, final_round]).await;

    let mut agent = Agent::new(
        AgentConfig {
            backend: Backend::Anthropic,
            base_url: url,
            api_key: Some("sk-ant-test".into()),
            model: "claude-opus-5-5".into(),
            effort: Some("high".into()),
        },
        &info,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.run_turn("troque dois por 2", &[], &session, &tx).await.unwrap();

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

    // What prompt caching needs: the same system and tools, the first request's history as an
    // exact prefix of the second, and the result tied to its call.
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

/// Straight to the API: the key in `x-api-key`, automatic caching, visible thinking, a retry
/// after an overload, and thinking blocks (signed and redacted) replayed untouched.
#[tokio::test]
async fn agent_calls_the_anthropic_api_directly() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "oi\n").unwrap();
    let (pair, events) = lan_pair(dir.path());
    let _events = decide(events, true);
    let (session, info, _session_events) = step("connect", connect(&pair.controller, &pair.id(), &Statuses::default()))
        .await
        .unwrap();

    let overloaded = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.to_string();
    let tool_round = sse(&[
        json!({"type": "message_start", "message": {"id": "m1", "role": "assistant", "content": []}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Ler o arquivo."}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig1"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "redacted_thinking", "data": "enc"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"path\": \"a.txt\"}"}}),
        json!({"type": "content_block_stop", "index": 2}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}),
        json!({"type": "message_stop"}),
    ]);
    let final_round = sse(&[
        json!({"type": "message_start", "message": {"id": "m2", "role": "assistant", "content": []}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Diz oi."}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
        json!({"type": "message_stop"}),
    ]);
    let (url, mut requests) = fake_api(vec![(529, overloaded), (200, tool_round), (200, final_round)]).await;

    let mut agent = Agent::new(
        AgentConfig {
            backend: Backend::Anthropic,
            base_url: url,
            api_key: Some("sk-ant-test".into()),
            model: "claude-opus-5-5".into(),
            effort: Some("medium".into()),
        },
        &info,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.run_turn("o que diz a.txt?", &[], &session, &tx).await.unwrap();
    let mut seen = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        seen.push(ev);
    }
    assert!(seen.contains(&AgentEvent::ThinkingDelta("Ler o arquivo.".into())), "{seen:?}");
    assert!(seen.contains(&AgentEvent::TextDelta("Diz oi.".into())), "{seen:?}");

    let (_, refused) = requests.recv().await.unwrap();
    let (head, first) = requests.recv().await.unwrap();
    let (_, second) = requests.recv().await.unwrap();
    assert_eq!(refused, first, "the retry resends the same request");
    assert!(head.contains("x-api-key: sk-ant-test"), "{head}");
    assert!(head.contains("anthropic-version: 2023-06-01"), "{head}");
    assert!(!head.contains("authorization:"), "{head}");
    assert_eq!(first["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(first["thinking"], json!({"type": "adaptive", "display": "summarized"}));
    assert_eq!(first["output_config"]["effort"], json!("medium"));
    let replayed = &second["messages"][1]["content"];
    assert_eq!(
        replayed[0],
        json!({"type": "thinking", "thinking": "Ler o arquivo.", "signature": "sig1"})
    );
    assert_eq!(replayed[1], json!({"type": "redacted_thinking", "data": "enc"}));
    assert_eq!(replayed[2]["type"], json!("tool_use"));
    assert_eq!(
        second["messages"][0], first["messages"][0],
        "history is append-only, so the cache keeps hitting"
    );

    // Haiku 4.5 rejects adaptive thinking and effort: neither is sent.
    let (url, mut requests) = fake_api(vec![(
        200,
        sse(&[
            json!({"type": "message_start", "message": {"id": "m3", "role": "assistant", "content": []}}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}),
            json!({"type": "message_stop"}),
        ]),
    )])
    .await;
    let mut haiku = Agent::new(
        AgentConfig {
            backend: Backend::Anthropic,
            base_url: url,
            api_key: Some("sk-ant-test".into()),
            model: "claude-haiku-4-5-20251001".into(),
            effort: Some("high".into()),
        },
        &info,
    );
    haiku.run_turn("oi", &[], &session, &tx).await.unwrap();
    let (_, body) = requests.recv().await.unwrap();
    assert!(body.get("thinking").is_none() && body.get("output_config").is_none(), "{body}");
    assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
}

/// Screen control is the host user's decision: refused in a session accepted without it, and
/// refused again as soon as they take it back. No screen op runs here before that, so the test
/// never touches the real screen.
#[tokio::test]
async fn screen_tools_need_the_hosts_permission_and_stop_when_taken_back() {
    use rcd_core::protocol::{Op, ScreenAction};
    let dir = tempfile::tempdir().unwrap();

    let (pair, events) = lan_pair(dir.path());
    let _events = decide(events, true);
    let (session, info, _session_events) = step("connect", connect(&pair.controller, &pair.id(), &Statuses::default()))
        .await
        .unwrap();
    assert!(!info.screen);
    for op in [
        Op::ScreenState { window: None, query: None },
        Op::ScreenAct {
            actions: vec![ScreenAction::Key { keys: "enter".into() }],
        },
    ] {
        let out = step("screen op", session.call(op)).await.unwrap();
        assert!(!out.ok && out.output.contains("did not allow"), "{}", out.output);
    }

    let (pair, events) = lan_pair(dir.path());
    let (mut host_events, _codes) = decide_with(events, Some(true));
    let (session, info, _session_events) = step("connect", connect(&pair.controller, &pair.id(), &Statuses::default()))
        .await
        .unwrap();
    assert!(info.screen);
    pair.host.stop_screen();
    step("screen stopped", async {
        while let Some(ev) = host_events.recv().await {
            if matches!(ev, HostEvent::ScreenStopped) {
                return;
            }
        }
        panic!("host events ended");
    })
    .await;
    let out = step(
        "screen act",
        session.call(Op::ScreenAct {
            actions: vec![ScreenAction::Wait { ms: 1 }],
        }),
    )
    .await
    .unwrap();
    assert!(!out.ok && out.output.contains("took back the screen"), "{}", out.output);
}

/// A stand-in for the Claude Code CLI: speaks its stream-json on stdin/stdout like `claude -p`
/// does, and logs what it was given to files beside itself.
#[cfg(unix)]
const FAKE_CLAUDE: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo spawn >> "$here/spawns.txt"
printf '%s\n' "$@" > "$here/args.txt"
read -r init; printf '%s\n' "$init" > "$here/init.txt"
read -r user; printf '%s\n' "$user" > "$here/user1.txt"
echo '{"type":"system","subtype":"init","session_id":"S1","tools":["mcp__rcd__edit"]}'
echo '{"type":"control_request","request_id":"c0","request":{"subtype":"mcp_message","server_name":"rcd","message":{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}}}'
read -r r; printf '%s\n' "$r" > "$here/initialize.txt"
echo '{"type":"control_request","request_id":"c1","request":{"subtype":"mcp_message","server_name":"rcd","message":{"jsonrpc":"2.0","method":"notifications/initialized"}}}'
read -r r
echo '{"type":"control_request","request_id":"c2","request":{"subtype":"mcp_message","server_name":"rcd","message":{"jsonrpc":"2.0","id":1,"method":"tools/list"}}}'
read -r r; printf '%s\n' "$r" > "$here/list.txt"
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"m1","usage":{"input_tokens":5,"cache_read_input_tokens":100,"output_tokens":1}}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Vou trocar."}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"mcp__rcd__edit","input":{}}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"notes.txt\",\"old_string\":\"dois\",\"new_string\":\"2\"}"}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":1}}'
echo '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"mcp__rcd__edit","input":{"path":"notes.txt","old_string":"dois","new_string":"2"}}]}}'
echo '{"type":"control_request","request_id":"c3","request":{"subtype":"mcp_message","server_name":"rcd","message":{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"edit","arguments":{"path":"notes.txt","old_string":"dois","new_string":"2"},"_meta":{"claudecode/toolUseId":"toolu_1"}}}}}'
read -r r; printf '%s\n' "$r" > "$here/call.txt"
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":40}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_stop"}}'
echo '{"type":"keep_alive"}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"id":"m2","usage":{"input_tokens":3,"output_tokens":1}}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Pronto."}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_stop","index":0}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}}'
echo '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_stop"}}'
echo '{"type":"result","subtype":"success","is_error":false,"session_id":"S1","result":"Pronto."}'
read -r user; printf '%s\n' "$user" > "$here/user2.txt"
echo '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"m3","role":"assistant","content":[{"type":"text","text":"Segunda."}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"session_id":"S1","result":"Segunda."}'
read -r user
echo '{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"S1","result":"Not logged in · Please run /login"}'
read -r rest
"#;

/// The Claude Code CLI backend: the process is started with our flags, our tools are served to
/// it over its MCP control messages and run on the remote host, its stream reaches the thread,
/// the history is saved under our tool names, the process is kept for the next turn, and its
/// errors come back in the user's terms.
#[cfg(unix)]
#[tokio::test]
async fn agent_drives_the_claude_code_cli() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), "linha um\nlinha dois\n").unwrap();
    let (pair, events) = lan_pair(dir.path());
    let _events = decide(events, true);
    let (session, info, _session_events) = step("connect", connect(&pair.controller, &pair.id(), &Statuses::default()))
        .await
        .unwrap();

    let fake = tempfile::tempdir().unwrap();
    let script = fake.path().join("claude");
    std::fs::write(&script, FAKE_CLAUDE).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("RCD_CLAUDE_PATH", &script);
    let log = |name: &str| std::fs::read_to_string(fake.path().join(name)).unwrap_or_default();
    let json_log = |name: &str| serde_json::from_str::<Value>(log(name).trim()).unwrap();

    let mut agent = Agent::new(
        AgentConfig {
            backend: Backend::ClaudeCode,
            base_url: String::new(),
            api_key: None,
            model: "claude-opus-5-5".into(),
            effort: Some("high".into()),
        },
        &info,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    step("first turn", agent.run_turn("troque dois por 2", &[], &session, &tx))
        .await
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        "linha um\nlinha 2\n"
    );
    let args = log("args.txt");
    for flag in [
        "-p",
        "--input-format",
        "stream-json",
        "--include-partial-messages",
        "--tools=",
        "--strict-mcp-config",
        "--setting-sources=",
        "--allowedTools=mcp__rcd__*",
        "--model=claude-opus-5-5",
        "--effort=high",
    ] {
        assert!(args.lines().any(|l| l == flag), "{flag} in {args}");
    }
    assert!(args.lines().any(|l| l.starts_with("--session-id=")), "{args}");
    let init = json_log("init.txt");
    assert_eq!(init["request"]["subtype"], "initialize");
    assert_eq!(init["request"]["sdkMcpServers"], json!(["rcd"]));
    assert!(init["request"]["systemPrompt"].as_str().unwrap().contains("test-host"));
    let user = json_log("user1.txt");
    assert_eq!(user["type"], "user");
    assert_eq!(user["message"]["content"][0]["text"], "troque dois por 2");
    assert_eq!(json_log("initialize.txt")["response"]["response"]["mcp_response"]["id"], 0);
    let list = json_log("list.txt");
    assert_eq!(list["response"]["request_id"], "c2");
    let tools = list["response"]["response"]["mcp_response"]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "edit" && t["inputSchema"].is_object()));
    let call = json_log("call.txt");
    assert_eq!(call["response"]["request_id"], "c3");
    let result = &call["response"]["response"]["mcp_response"];
    assert_eq!(result["id"], 2);
    assert_eq!(result["result"]["isError"], false);

    let mut seen = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        seen.push(ev);
    }
    assert!(seen.contains(&AgentEvent::ThinkingDelta("Vou trocar.".into())), "{seen:?}");
    assert!(
        seen.iter()
            .any(|e| matches!(e, AgentEvent::ToolStarted { id, name, .. } if id == "toolu_1" && name == "edit")),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|e| matches!(e, AgentEvent::ToolFinished { ok: true, .. })),
        "{seen:?}"
    );
    assert!(seen.contains(&AgentEvent::TextDelta("Pronto.".into())));
    let usage: Vec<_> = seen
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Usage(u) => Some(*u),
            _ => None,
        })
        .collect();
    assert_eq!(usage.len(), 2, "one per message: {seen:?}");
    assert_eq!((usage[0].cache_read, usage[0].output), (100, 40));

    // Saved like the API backend's history: our tool names, the result after its call.
    let m = agent.messages();
    assert_eq!(m.len(), 4, "{m:?}");
    assert_eq!(m[1]["content"][0]["type"], "thinking");
    assert_eq!(m[1]["content"][1]["name"], "edit");
    assert_eq!(m[2]["content"][0]["tool_use_id"], "toolu_1");
    assert_eq!(m[3]["content"][0]["text"], "Pronto.");
    assert_eq!(agent.cli_session(), Some("S1"));

    // The same process takes the next prompt; a message that was not streamed still shows.
    step("second turn", agent.run_turn("e agora?", &[], &session, &tx)).await.unwrap();
    assert_eq!(json_log("user2.txt")["message"]["content"][0]["text"], "e agora?");
    assert_eq!(log("spawns.txt").lines().count(), 1);
    assert_eq!(agent.messages().last().unwrap()["content"][0]["text"], "Segunda.");
    let mut seen = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        seen.push(ev);
    }
    assert!(seen.contains(&AgentEvent::TextDelta("Segunda.".into())), "{seen:?}");

    let error = step("third turn", agent.run_turn("mais", &[], &session, &tx))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("/login"), "{error}");
    std::env::remove_var("RCD_CLAUDE_PATH");
}
