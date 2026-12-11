use andy_activity::audit_chain::{make_chained_entry, verify_audit_chain};
use andy_activity::dbus_service::{
    watch_status_json_stream, AgentActivityState, IndicatorServiceHandle, McpRpcClient, DBUS_NAME,
    DBUS_PATH,
};
use andy_activity::mcp_watcher::handle_stream_line;
use serde_json::{json, Value};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::RwLock;
use zbus::Connection;

struct PrivateDbus {
    child: Child,
    address: String,
}

impl Drop for PrivateDbus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_private_dbus(dir: &std::path::Path) -> PrivateDbus {
    let sock = dir.join("test-session-bus.sock");
    let addr = format!("unix:path={}", sock.display());
    let child = Command::new("dbus-daemon")
        .arg("--session")
        .arg("--nofork")
        .arg("--nopidfile")
        .arg(format!("--address={addr}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn private dbus-daemon");
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    PrivateDbus { child, address: addr }
}

#[test]
fn audit_hash_chain_verifies_valid_and_detects_tampering() {
    let e1 = make_chained_entry(1, "2026-12-06T12:00:00Z", "local", "phone.status", "READ", "OK", "ok", None);
    let e2 = make_chained_entry(
        2,
        "2026-12-06T12:00:02Z",
        "local",
        "phone.vscreen.launch",
        "ACT",
        "OK",
        "Launched org.osmand.plus on VD 101",
        Some(&e1.entry_hash),
    );
    let report = verify_audit_chain(&[e1.clone(), e2.clone()]);
    assert!(report.valid);
    assert_eq!(report.checked_entries, 2);

    // Tamper summary on entry 2 -> detected immediately!
    let mut bad_e2 = e2.clone();
    bad_e2.summary = "Tampered summary".into();
    let bad_report = verify_audit_chain(&[e1, bad_e2]);
    assert!(!bad_report.valid);
    assert_eq!(bad_report.broken_at_seq, Some(2));
}

#[tokio::test]
async fn live_dbus_agent_activity_lifecycle_audit_chain_and_one_tap_stop() {
    let dir = tempfile::Builder::new()
        .prefix("omd-ind-")
        .tempdir_in("/tmp")
        .unwrap();
    let bus = spawn_private_dbus(dir.path());

    // Mock OmandyAndyBridge AF_UNIX MCP server
    let mcp_sock = dir.path().join("mock-mcp.sock");
    let listener = UnixListener::bind(&mcp_sock).unwrap();
    let stop_called = Arc::new(AtomicBool::new(false));
    let stop_called_srv = stop_called.clone();

    let e1 = make_chained_entry(1, "2026-12-06T14:00:00Z", "local", "phone.status", "READ", "OK", "phone ready", None);
    let e2 = make_chained_entry(
        2,
        "2026-12-06T14:00:05Z",
        "local",
        "phone.vscreen.launch",
        "ACT",
        "OK",
        "Launched org.osmand.plus on VD 104",
        Some(&e1.entry_hash),
    );
    let audit_fixture = vec![e1, e2];

    let mcp_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let sc = stop_called_srv.clone();
            let fixture = audit_fixture.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let tool = req.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
                    let resp = match tool {
                        "phone.audit.tail" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "isError": false,
                                "content": [{"type": "text", "text": "2 audit entries"}],
                                "structuredContent": fixture
                            }
                        }),
                        "phone.vscreen.stop_all" | "phone.pkg.stop" => {
                            sc.store(true, Ordering::SeqCst);
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": false,
                                    "content": [{"type": "text", "text": "stopped"}]
                                }
                            })
                        }
                        _ => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "isError": false, "content": [] }
                        }),
                    };
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                    line.clear();
                }
            });
        }
    });

    // Server connection registers org.omandy.AgentActivity
    let srv_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let state = Arc::new(RwLock::new(AgentActivityState::default()));
    let handle = IndicatorServiceHandle::register(
        srv_conn,
        state.clone(),
        McpRpcClient::new(mcp_sock.clone()),
        true,
    )
    .await
    .expect("register org.omandy.AgentActivity");

    // Push a real MCP background VirtualDisplay event into the handler
    let push_line = json!({
        "jsonrpc": "2.0",
        "method": "notifications/phone.event",
        "params": {
            "kind": "agent_activity",
            "data": {
                "active": true,
                "app": "org.osmand.plus",
                "display_id": 104,
                "summary": "Agent browsing OsmAnd on VirtualDisplay 104",
                "task_count": 1
            }
        }
    })
    .to_string();
    assert!(handle_stream_line(&push_line, &state, &handle).await.unwrap());

    // Client connection queries org.omandy.AgentActivity over real dbus-daemon
    let cli_conn: Connection = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let proxy = zbus::Proxy::new(&cli_conn, DBUS_NAME, DBUS_PATH, DBUS_NAME)
        .await
        .unwrap();

    let active: bool = proxy.get_property("Active").await.unwrap();
    let app: String = proxy.get_property("ActiveApp").await.unwrap();
    let vd_id: i32 = proxy.get_property("VirtualDisplayId").await.unwrap();
    assert!(active);
    assert_eq!(app, "org.osmand.plus");
    assert_eq!(vd_id, 104);

    // RefreshAuditTail fetches entries from OmandyAndyBridge & verifies SHA-256 hash chain
    let tail_json: String = proxy.call("RefreshAuditTail", &(25u32,)).await.unwrap();
    assert!(tail_json.contains("phone.vscreen.launch"));
    let chain_valid: bool = proxy.get_property("AuditChainValid").await.unwrap();
    assert!(chain_valid);

    // 1-tap StopAllAgents clears active state & calls OmandyAndyBridge stop RPC
    let stopped: bool = proxy.call("StopAllAgents", &()).await.unwrap();
    assert!(stopped);
    assert!(stop_called.load(Ordering::SeqCst));
    let active_after: bool = proxy.get_property("Active").await.unwrap();
    let vd_after: i32 = proxy.get_property("VirtualDisplayId").await.unwrap();
    assert!(!active_after);
    assert_eq!(vd_after, -1);

    // Zero-fork native Rust watch_status_json_stream emits initial + live signal without spawning busctl!
    let cli_conn2: Connection = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut lines = Vec::new();
    let watch_task = tokio::spawn(async move {
        let mut out = Vec::new();
        let n = watch_status_json_stream(&cli_conn2, Some(2), |l| out.push(l))
            .await
            .unwrap();
        (n, out)
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let push_line2 = json!({
        "jsonrpc": "2.0",
        "method": "notifications/phone.event",
        "params": {
            "kind": "agent_activity",
            "data": {
                "active": true,
                "app": "org.mozilla.firefox",
                "display_id": 108,
                "summary": "Fetching invoice PDF",
                "task_count": 1
            }
        }
    })
    .to_string();
    assert!(handle_stream_line(&push_line2, &state, &handle).await.unwrap());
    let (count, streamed) = tokio::time::timeout(Duration::from_secs(2), watch_task)
        .await
        .expect("watch_status_json_stream timely wakeup")
        .unwrap();
    assert_eq!(count, 2);
    lines.extend(streamed);
    assert!(lines[1].contains("org.mozilla.firefox"));
    assert!(lines[1].contains("\"displayId\":108"));

    mcp_task.abort();
}
