//! Event-driven D-Bus interface `org.omandy.AgentActivity` at `/org/omandy/AgentActivity`
//! consumed by `omamobile-shell` (`AgentIndicatorChip.qml` + `AgentAuditSheet.qml`).

use crate::audit_chain::{verify_audit_chain, AuditEntry};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::RwLock;
use zbus::object_server::SignalEmitter;
use zbus::{interface, Connection};

pub const DBUS_NAME: &str = "org.andy.Activity";
pub const DBUS_PATH: &str = "/org/andy/Activity";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentActivityState {
    pub active: bool,
    pub active_task_count: u32,
    pub active_app: String,
    pub virtual_display_id: i32,
    pub status_summary: String,
    pub audit_chain_valid: bool,
    pub audit_entries: Vec<AuditEntry>,
}

impl Default for AgentActivityState {
    fn default() -> Self {
        Self {
            active: false,
            active_task_count: 0,
            active_app: String::new(),
            virtual_display_id: -1,
            status_summary: "Idle".into(),
            audit_chain_valid: true,
            audit_entries: Vec::new(),
        }
    }
}

pub type SharedActivityState = Arc<RwLock<AgentActivityState>>;

#[derive(Clone)]
pub struct McpRpcClient {
    socket_path: PathBuf,
}

impl McpRpcClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub async fn call_tool(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|e| format!("connect {}: {e}", self.socket_path.display()))?;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        stream
            .write_all(format!("{req}\n").as_bytes())
            .await
            .map_err(|e| format!("write mcp: {e}"))?;
        stream.flush().await.map_err(|e| format!("flush mcp: {e}"))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("read mcp: {e}"))?;
        let parsed: Value =
            serde_json::from_str(line.trim()).map_err(|e| format!("parse mcp reply: {e}"))?;
        if let Some(err) = parsed.get("error") {
            return Err(format!("MCP error: {err}"));
        }
        parsed
            .get("result")
            .cloned()
            .ok_or_else(|| "missing result in MCP reply".into())
    }
}

pub struct AgentActivityInterface {
    state: SharedActivityState,
    mcp: McpRpcClient,
}

#[interface(name = "org.andy.Activity")]
impl AgentActivityInterface {
    #[zbus(property)]
    async fn active(&self) -> bool {
        self.state.read().await.active
    }

    #[zbus(property)]
    async fn active_task_count(&self) -> u32 {
        self.state.read().await.active_task_count
    }

    #[zbus(property)]
    async fn active_app(&self) -> String {
        self.state.read().await.active_app.clone()
    }

    #[zbus(property)]
    async fn virtual_display_id(&self) -> i32 {
        self.state.read().await.virtual_display_id
    }

    #[zbus(property)]
    async fn status_summary(&self) -> String {
        self.state.read().await.status_summary.clone()
    }

    #[zbus(property)]
    async fn audit_chain_valid(&self) -> bool {
        self.state.read().await.audit_chain_valid
    }

    #[zbus(property)]
    async fn audit_tail_json(&self) -> String {
        let entries = &self.state.read().await.audit_entries;
        serde_json::to_string(entries).unwrap_or_else(|_| "[]".into())
    }

    /// 1-tap emergency stop triggered from `omamobile-shell` top bar or audit sheet.
    /// Stops any active background `VirtualDisplay` app via `OmandyAndyBridge` and clears state.
    async fn stop_all_agents(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        let (active_app, display_id) = {
            let st = self.state.read().await;
            (st.active_app.clone(), st.virtual_display_id)
        };

        // Stop active background VirtualDisplay task in OmandyAndyBridge if one is running.
        if !active_app.is_empty() {
            let _ = self
                .mcp
                .call_tool("phone.pkg.stop", json!({ "package": active_app }))
                .await;
        }
        let _ = self
            .mcp
            .call_tool(
                "phone.vscreen.stop_all",
                json!({ "display_id": display_id }),
            )
            .await;

        {
            let mut st = self.state.write().await;
            st.active = false;
            st.active_task_count = 0;
            st.active_app.clear();
            st.virtual_display_id = -1;
            st.status_summary = "Stopped by user".into();
        }

        self.emit_all_properties(&emitter).await;
        let _ = Self::activity_changed(&emitter, false, "", -1, "Stopped by user").await;
        let _ = Self::emergency_stopped(&emitter, "User tapped 1-tap Agent Stop").await;
        Ok(true)
    }

    /// Refreshes audit log tail from `OmandyAndyBridge` and verifies the SHA-256 hash chain locally.
    async fn refresh_audit_tail(
        &self,
        limit: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<String> {
        let res = self
            .mcp
            .call_tool("phone.audit.tail", json!({ "limit": limit.clamp(1, 200) }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;

        let entries: Vec<AuditEntry> = res
            .get("structuredContent")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let report = verify_audit_chain(&entries);
        let serialized = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".into());
        {
            let mut st = self.state.write().await;
            st.audit_chain_valid = report.valid;
            st.audit_entries = entries;
        }
        let _ = self.audit_chain_valid_changed(&emitter).await;
        let _ = self.audit_tail_json_changed(&emitter).await;
        Ok(serialized)
    }

    /// Updates live agent background VirtualDisplay status (called by MCP push stream or hooks).
    async fn set_activity(
        &self,
        active: bool,
        app: String,
        display_id: i32,
        summary: String,
        task_count: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        {
            let mut st = self.state.write().await;
            st.active = active;
            st.active_app = app.clone();
            st.virtual_display_id = display_id;
            st.status_summary = summary.clone();
            st.active_task_count = task_count;
        }
        self.emit_all_properties(&emitter).await;
        let _ = Self::activity_changed(&emitter, active, &app, display_id, &summary).await;
        Ok(())
    }

    #[zbus(signal)]
    pub async fn activity_changed(
        emitter: &SignalEmitter<'_>,
        active: bool,
        app: &str,
        display_id: i32,
        summary: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn emergency_stopped(
        emitter: &SignalEmitter<'_>,
        reason: &str,
    ) -> zbus::Result<()>;
}

impl AgentActivityInterface {
    async fn emit_all_properties(&self, emitter: &SignalEmitter<'_>) {
        let _ = self.active_changed(emitter).await;
        let _ = self.active_task_count_changed(emitter).await;
        let _ = self.active_app_changed(emitter).await;
        let _ = self.virtual_display_id_changed(emitter).await;
        let _ = self.status_summary_changed(emitter).await;
    }
}

pub struct IndicatorServiceHandle {
    pub connection: Connection,
}

impl IndicatorServiceHandle {
    pub async fn register(
        connection: Connection,
        state: SharedActivityState,
        mcp: McpRpcClient,
        claim_name: bool,
    ) -> Result<Self, String> {
        connection
            .object_server()
            .at(DBUS_PATH, AgentActivityInterface { state, mcp })
            .await
            .map_err(|e| format!("register AgentActivityInterface: {e}"))?;
        if claim_name {
            connection
                .request_name(DBUS_NAME)
                .await
                .map_err(|e| format!("claim {DBUS_NAME}: {e}"))?;
        }
        Ok(Self { connection })
    }

    pub async fn notify_activity_update(
        &self,
        active: bool,
        app: &str,
        display_id: i32,
        summary: &str,
    ) {
        if let Ok(iface) = self
            .connection
            .object_server()
            .interface::<_, AgentActivityInterface>(DBUS_PATH)
            .await
        {
            let emitter = iface.signal_emitter();
            let obj = iface.get().await;
            obj.emit_all_properties(emitter).await;
            let _ =
                AgentActivityInterface::activity_changed(emitter, active, app, display_id, summary)
                    .await;
        }
    }
}

/// Zero-fork, zero-polling D-Bus JSON status stream for `omamobile-shell` (`Bar.qml`).
/// Replaces the 6x-`busctl`-fork shell watcher with a single persistent `zbus` signal stream.
pub async fn read_status_json_line(conn: &Connection) -> Result<String, String> {
    let proxy = zbus::Proxy::new(conn, DBUS_NAME, DBUS_PATH, DBUS_NAME)
        .await
        .map_err(|e| format!("create proxy: {e}"))?;
    let active: bool = proxy.get_property("Active").await.unwrap_or(false);
    let task_count: u32 = proxy.get_property("ActiveTaskCount").await.unwrap_or(0);
    let app: String = proxy.get_property("ActiveApp").await.unwrap_or_default();
    let display_id: i32 = proxy.get_property("VirtualDisplayId").await.unwrap_or(-1);
    let summary: String = proxy
        .get_property("StatusSummary")
        .await
        .unwrap_or_else(|_| "Idle".into());
    let chain_valid: bool = proxy.get_property("AuditChainValid").await.unwrap_or(true);
    let line = json!({
        "active": active,
        "taskCount": task_count,
        "app": app,
        "displayId": display_id,
        "summary": summary,
        "chainValid": chain_valid,
    });
    Ok(line.to_string())
}

/// Subscribes to `org.omandy.AgentActivity` signals over one persistent D-Bus socket and
/// invokes `on_line` for the initial snapshot and each state-change signal (0 forks, 0 polling).
pub async fn watch_status_json_stream<F>(
    conn: &Connection,
    mut max_events: Option<usize>,
    mut on_line: F,
) -> Result<usize, String>
where
    F: FnMut(String),
{
    use zbus::export::ordered_stream::OrderedStreamExt;

    let proxy = zbus::Proxy::new(conn, DBUS_NAME, DBUS_PATH, DBUS_NAME)
        .await
        .map_err(|e| format!("create proxy: {e}"))?;
    let mut act_stream = proxy
        .receive_signal("ActivityChanged")
        .await
        .map_err(|e| format!("subscribe ActivityChanged: {e}"))?;

    let initial = read_status_json_line(conn).await?;
    on_line(initial);
    let mut emitted = 1usize;
    if max_events == Some(1) {
        return Ok(emitted);
    }

    while let Some(_sig) = act_stream.next().await {
        let line = read_status_json_line(conn).await?;
        on_line(line);
        emitted += 1;
        if let Some(limit) = max_events.as_mut() {
            if emitted >= *limit {
                break;
            }
        }
    }
    Ok(emitted)
}
