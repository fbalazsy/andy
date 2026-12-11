//! Unified D-Bus object server exporting `org.andy.{Daemon,Theme,PocketPc,Mesh}` alongside
//! `org.andy.Activity` on ONE shared `zbus::Connection`.

use andy_display::multi_output::MultiOutputManager;
use andy_kernel::hardware::HardwareCapabilities;
use andy_kernel::kernel_power::{get_timer_slack_ns, read_self_wakeup_stats};
use andy_kernel::mesh_fabric::{
    plan_pocket_pc_dock, InternalScreenPolicy, MeshClipboardEntry, MeshFabric, MeshWorkload,
    PocketPcDockPlan, PocketPcInputs,
};
use andy_kernel::theme_contract::ThemeTokens;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::RwLock;
use zbus::interface;
use zbus::object_server::SignalEmitter;

pub const BUS_NAME_DAEMON: &str = "org.andy.Daemon";
pub const PATH_DAEMON: &str = "/org/andy/Daemon";
pub const PATH_THEME: &str = "/org/andy/Theme";
pub const PATH_POCKET_PC: &str = "/org/andy/PocketPc";
pub const PATH_MESH: &str = "/org/andy/Mesh";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStats {
    pub pid: u32,
    pub vm_rss_kib: u64,
    pub voluntary_ctxt_switches: u64,
    pub nonvoluntary_ctxt_switches: u64,
    pub timer_slack_ns: u64,
    pub subsystems: u32,
    pub single_process_merged: bool,
}

pub struct AndySharedState {
    pub hardware: HardwareCapabilities,
    pub theme: ThemeTokens,
    pub outputs: MultiOutputManager,
    pub dock_plan: Option<PocketPcDockPlan>,
    pub mesh_bind_addr: String,
    pub mcp_socket: String,
}

pub type SharedDaemonState = Arc<RwLock<AndySharedState>>;

// ============================================================================
// 1. org.andy.Daemon — live RSS, wakeup, timer slack & hardware topology
// ============================================================================

pub struct DaemonInterface {
    pub state: SharedDaemonState,
}

#[interface(name = "org.andy.Daemon")]
impl DaemonInterface {
    #[zbus(property)]
    async fn version(&self) -> String {
        format!("andyd {}", env!("CARGO_PKG_VERSION"))
    }

    #[zbus(property)]
    async fn hardware_json(&self) -> String {
        let st = self.state.read().await;
        serde_json::to_string(&st.hardware).unwrap_or_else(|_| "{}".into())
    }

    #[zbus(property)]
    async fn mesh_address(&self) -> String {
        self.state.read().await.mesh_bind_addr.clone()
    }

    async fn get_stats_json(&self) -> String {
        let wk = read_self_wakeup_stats().ok();
        let slack = get_timer_slack_ns().unwrap_or(0);
        let stats = DaemonStats {
            pid: wk.map(|w| w.pid).unwrap_or_else(std::process::id),
            vm_rss_kib: wk.map(|w| w.vm_rss_kib).unwrap_or(0),
            voluntary_ctxt_switches: wk.map(|w| w.voluntary_ctxt_switches).unwrap_or(0),
            nonvoluntary_ctxt_switches: wk.map(|w| w.nonvoluntary_ctxt_switches).unwrap_or(0),
            timer_slack_ns: slack,
            subsystems: 5, // Daemon + Activity + Theme + PocketPc + Mesh
            single_process_merged: true,
        };
        serde_json::to_string(&stats).unwrap_or_else(|_| "{}".into())
    }
}

// ============================================================================
// 2. org.andy.Theme — ricing-agnostic live semantic theme bus
// ============================================================================

pub struct ThemeInterface {
    pub state: SharedDaemonState,
}

#[interface(name = "org.andy.Theme")]
impl ThemeInterface {
    #[zbus(property)]
    async fn profile_name(&self) -> String {
        self.state.read().await.theme.profile_name.clone()
    }

    #[zbus(property)]
    async fn tokens_json(&self) -> String {
        let t = &self.state.read().await.theme;
        serde_json::to_string(t).unwrap_or_else(|_| "{}".into())
    }

    async fn apply_omarchy_colors_toml(
        &self,
        profile_name: String,
        toml_text: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> String {
        let tokens = ThemeTokens::from_omarchy_colors_toml(&profile_name, &toml_text);
        let out = serde_json::to_string(&tokens).unwrap_or_else(|_| "{}".into());
        self.state.write().await.theme = tokens;
        let _ = self.profile_name_changed(&emitter).await;
        let _ = self.tokens_json_changed(&emitter).await;
        let _ = Self::theme_changed(&emitter, &profile_name, &out).await;
        out
    }

    async fn apply_xdg_portal(
        &self,
        color_scheme: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> String {
        let tokens = ThemeTokens::from_xdg_portal(color_scheme, None);
        let name = tokens.profile_name.clone();
        let out = serde_json::to_string(&tokens).unwrap_or_else(|_| "{}".into());
        self.state.write().await.theme = tokens;
        let _ = self.profile_name_changed(&emitter).await;
        let _ = self.tokens_json_changed(&emitter).await;
        let _ = Self::theme_changed(&emitter, &name, &out).await;
        out
    }

    #[zbus(signal)]
    pub async fn theme_changed(
        emitter: &SignalEmitter<'_>,
        profile_name: &str,
        tokens_json: &str,
    ) -> zbus::Result<()>;
}

// ============================================================================
// 3. org.andy.PocketPc — USB-C 4K + BT HID battery-optimized docking controller
// ============================================================================

pub struct PocketPcInterface {
    pub state: SharedDaemonState,
}

#[interface(name = "org.andy.PocketPc")]
impl PocketPcInterface {
    #[zbus(property)]
    async fn docked(&self) -> bool {
        self.state.read().await.dock_plan.is_some()
    }

    #[zbus(property)]
    async fn internal_screen_policy(&self) -> String {
        match self.state.read().await.dock_plan.as_ref().map(|p| p.internal_screen) {
            Some(InternalScreenPolicy::OffPowerSaving) => "OffPowerSaving".into(),
            Some(InternalScreenPolicy::PrecisionTouchpadMode) => "PrecisionTouchpadMode".into(),
            _ => "ActiveHandheld".into(),
        }
    }

    #[zbus(property)]
    async fn estimated_oled_mw_saved(&self) -> u32 {
        self.state
            .read()
            .await
            .dock_plan
            .as_ref()
            .map(|p| p.estimated_oled_mw_saved)
            .unwrap_or(0)
    }

    #[allow(clippy::too_many_arguments)]
    async fn evaluate_dock(
        &self,
        external_width: u32,
        external_height: u32,
        external_dpi: u32,
        external_hz: u32,
        usb_pd_charging: bool,
        battery_percent: u8,
        bt_mouse_connected: bool,
        bt_keyboard_connected: bool,
        usb_hid_connected: bool,
        idle_ms: u64,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> String {
        let plan = {
            let mut st = self.state.write().await;
            let _ = st.outputs.attach_external_display(
                2,
                external_width,
                external_height,
                external_hz * 1000,
            );
            let p = plan_pocket_pc_dock(
                &st.hardware.cpu_topology,
                &PocketPcInputs {
                    external_width,
                    external_height,
                    external_dpi,
                    external_hz,
                    usb_pd_charging,
                    battery_percent,
                    bt_mouse_connected,
                    bt_keyboard_connected,
                    usb_hid_connected,
                    idle_ms,
                },
            );
            st.dock_plan = Some(p.clone());
            p
        };
        let out = serde_json::to_string(&plan).unwrap_or_else(|_| "{}".into());
        let _ = self.docked_changed(&emitter).await;
        let _ = self.internal_screen_policy_changed(&emitter).await;
        let _ = self.estimated_oled_mw_saved_changed(&emitter).await;
        let _ = Self::dock_plan_changed(&emitter, &out).await;
        out
    }

    async fn undock(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> bool {
        {
            let mut st = self.state.write().await;
            let _ = st.outputs.detach_external_display(2);
            st.dock_plan = None;
        }
        let _ = self.docked_changed(&emitter).await;
        let _ = self.internal_screen_policy_changed(&emitter).await;
        let _ = self.estimated_oled_mw_saved_changed(&emitter).await;
        true
    }

    #[zbus(signal)]
    pub async fn dock_plan_changed(
        emitter: &SignalEmitter<'_>,
        plan_json: &str,
    ) -> zbus::Result<()>;
}

// ============================================================================
// 4. org.andy.Mesh — zero-IPC view directly over live MeshPeerServer's MeshFabric
// ============================================================================

pub struct MeshInterface {
    pub fabric: Arc<RwLock<MeshFabric>>,
}

#[interface(name = "org.andy.Mesh")]
impl MeshInterface {
    #[zbus(property)]
    async fn peer_count(&self) -> u32 {
        self.fabric.read().await.peer_count() as u32
    }

    #[zbus(property)]
    async fn clipboard_head_json(&self) -> String {
        match self.fabric.read().await.clipboard_head() {
            Some(entry) => serde_json::to_string(entry).unwrap_or_else(|_| "null".into()),
            None => "null".into(),
        }
    }

    async fn route_workload(&self, workload: String) -> String {
        let w = match workload.as_str() {
            "build" => Some(MeshWorkload::HeavyBuildOrLlm),
            "payment" => Some(MeshWorkload::StagePaymentInBankingTee),
            "tee" => Some(MeshWorkload::RemoteTeeBiometricApproval),
            "camera" => Some(MeshWorkload::RemoteStockCameraWebcam),
            "display" => Some(MeshWorkload::ExtendDesktopDisplay),
            _ => None,
        };
        let fab = self.fabric.read().await;
        match w.and_then(|wl| fab.route_workload(wl)) {
            Some(t) => json!({ "node_id": t.node_id, "reason": t.reason }).to_string(),
            None => json!({ "node_id": null, "reason": "no eligible peer" }).to_string(),
        }
    }

    async fn ingest_clipboard(
        &self,
        lamport_ts: u64,
        origin_node: String,
        mime_type: String,
        sha256: String,
        payload_preview: String,
        is_sensitive: bool,
    ) -> String {
        let entry = MeshClipboardEntry {
            lamport_ts,
            origin_node,
            mime_type,
            sha256,
            payload_preview,
            is_sensitive,
        };
        match self.fabric.write().await.ingest_clipboard(entry) {
            Ok(accepted) => json!({ "accepted": accepted }).to_string(),
            Err(reason) => json!({ "accepted": false, "blocked_reason": reason }).to_string(),
        }
    }
}
