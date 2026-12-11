//! Zero-polling AF_UNIX MCP push stream subscriber updating `org.omandy.AgentActivity`.

use crate::audit_chain::{verify_audit_chain, AuditEntry};
use crate::dbus_service::{IndicatorServiceHandle, SharedActivityState};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;

pub async fn handle_stream_line(
    line: &str,
    state: &SharedActivityState,
    dbus: &IndicatorServiceHandle,
) -> Result<bool, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let msg: Value = serde_json::from_str(trimmed).map_err(|e| format!("parse event json: {e}"))?;
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return Ok(false);
    };
    if method != "notifications/phone.event" {
        return Ok(false);
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let kind = params.get("kind").and_then(Value::as_str).unwrap_or("");
    let data = params.get("data").cloned().unwrap_or(Value::Null);

    match kind {
        "agent_activity" | "vscreen_changed" => {
            let active = data.get("active").and_then(Value::as_bool).unwrap_or(false);
            let app = data
                .get("app")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let display_id = data
                .get("display_id")
                .and_then(Value::as_i64)
                .unwrap_or(-1) as i32;
            let summary = data
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or(if active { "Running background task" } else { "Idle" })
                .to_string();
            let task_count = data
                .get("task_count")
                .and_then(Value::as_u64)
                .unwrap_or(if active { 1 } else { 0 }) as u32;
            {
                let mut st = state.write().await;
                st.active = active;
                st.active_app = app.clone();
                st.virtual_display_id = display_id;
                st.status_summary = summary.clone();
                st.active_task_count = task_count;
            }
            dbus.notify_activity_update(active, &app, display_id, &summary)
                .await;
            Ok(true)
        }
        "audit_tail" => {
            let entries: Vec<AuditEntry> =
                serde_json::from_value(data).unwrap_or_default();
            let report = verify_audit_chain(&entries);
            let mut st = state.write().await;
            st.audit_chain_valid = report.valid;
            st.audit_entries = entries;
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub async fn run_mcp_watcher(
    mcp_socket: PathBuf,
    state: SharedActivityState,
    dbus: Arc<IndicatorServiceHandle>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_millis(250);
    let max_backoff = Duration::from_secs(10);

    loop {
        if *shutdown.borrow() {
            break;
        }
        if let Ok(mut stream) = UnixStream::connect(&mcp_socket).await {
            backoff = Duration::from_millis(250);
            let sub = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "events/subscribe",
                "params": {}
            });
            if stream.write_all(format!("{sub}\n").as_bytes()).await.is_ok()
                && stream.flush().await.is_ok()
            {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    tokio::select! {
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() { return; }
                        }
                        res = reader.read_line(&mut line) => {
                            match res {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let _ = handle_stream_line(&line, &state, &dbus).await;
                                }
                            }
                        }
                    }
                }
            }
        }
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(max_backoff);
    }
}
