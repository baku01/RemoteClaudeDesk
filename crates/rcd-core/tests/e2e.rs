//! Host and controller over real TCP on localhost, and the agent loop against a fake proxy that
//! speaks the Anthropic Messages SSE format.

use std::time::Duration;

use rcd_core::agent::{Agent, AgentConfig, AgentEvent};
use rcd_core::controller::{self, ConnectStatus, SessionEvent};
use rcd_core::host::{self, HostConfig, HostEvent};
use rcd_core::protocol::Op;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const ID: &str = "482913075";

/// Every step is bounded, so a regression fails with the step's name instead of hanging.
async fn step<T>(name: &str, fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .unwrap_or_else(|_| panic!("step timed out: {name}"))
}

async fn start_host(root: &std::path::Path) -> (host::HostHandle, mpsc::UnboundedReceiver<HostEvent>, u16) {
    let (handle, mut events) = host::start(HostConfig {
        id: ID.into(),
        name: "test-host".into(),
        port: 0,
        discovery_port: None,
        root: root.to_path_buf(),
    });
    let port = match events.recv().await {
        Some(HostEvent::Listening { port }) => port,
        other => panic!("unexpected {other:?}"),
    };
    (handle, events, port)
}

/// Accepts (or rejects) the next connection request, like a click in the dialog.
fn decide(mut events: mpsc::UnboundedReceiver<HostEvent>, accept: bool) -> mpsc::UnboundedReceiver<HostEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            match ev {
                HostEvent::Incoming(req) => {
                    assert_eq!(req.client_name, rcd_core::identity::machine_name());
                    if accept {
                        req.accept()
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
    rx
}

#[tokio::test]
async fn rejected_connection_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (_host, events, port) = start_host(dir.path()).await;
    let _rest = decide(events, false);
    let statuses = std::sync::Mutex::new(Vec::new());
    let err = controller::connect(([127, 0, 0, 1], port).into(), ID, |s| statuses.lock().unwrap().push(s))
        .await
        .err()
        .expect("must be rejected");
    assert!(err.to_string().contains("recusou"), "{err}");
    assert!(statuses.lock().unwrap().contains(&ConnectStatus::WaitingForApproval));
}

#[tokio::test]
async fn wrong_id_is_refused_before_asking() {
    let dir = tempfile::tempdir().unwrap();
    let (_host, mut events, port) = start_host(dir.path()).await;
    let err = controller::connect(([127, 0, 0, 1], port).into(), "111111111", |_| {})
        .await
        .err()
        .unwrap();
    assert!(err.to_string().contains("ID"), "{err}");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), events.recv()).await.is_err(),
        "no dialog for a wrong ID"
    );
}

#[tokio::test]
async fn accepted_session_runs_tools_terminal_and_can_be_ended() {
    let dir = tempfile::tempdir().unwrap();
    let (host, events, port) = start_host(dir.path()).await;
    let mut events = decide(events, true);
    let (session, info, mut session_events) = step("connect", controller::connect(([127, 0, 0, 1], port).into(), ID, |_| {}))
        .await
        .unwrap();
    assert_eq!(info.root, dir.path().display().to_string());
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
    assert_eq!(std::fs::read_to_string(dir.path().join("hello.txt")).unwrap(), "oi\n");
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
    host.end_session();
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
    let (_host, events, port) = start_host(dir.path()).await;
    let _events = decide(events, true);
    let (session, info, _session_events) = controller::connect(([127, 0, 0, 1], port).into(), ID, |_| {}).await.unwrap();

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
