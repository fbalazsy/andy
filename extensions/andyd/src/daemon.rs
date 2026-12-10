//! Single-process lifecycle manager for `andyd`.

use crate::dbus_hub::{
    AndySharedState, DaemonInterface, MeshInterface, PocketPcInterface, ThemeInterface,
    BUS_NAME_DAEMON, PATH_DAEMON, PATH_MESH, PATH_POCKET_PC, PATH_THEME,
};
use crate::fdo_bridge::{
    run_mcp_event_stream, FdoBridgeHandle, FdoBridgeState, FdoStreamConfig, McpCaller,
};
use andy_activity::dbus_service::{
    AgentActivityState, IndicatorServiceHandle, McpRpcClient, SharedActivityState,
};
use andy_display::multi_output::MultiOutputManager;
use andy_kernel::hardware::HardwareCapabilities;
use andy_kernel::kernel_power::{set_timer_slack_ns, TIMER_SLACK_BACKGROUND_NS};
use andy_kernel::mesh_fabric::{DeviceRole, PeerCapability, PeerNodeManifest};
use andy_kernel::mesh_transport::MeshPeerServer;
use andy_kernel::theme_contract::ThemeTokens;
use ed25519_compact::PublicKey;
use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{watch, RwLock};
use tokio::task::JoinHandle;
use zbus::connection::Builder;
use zbus::Connection;

pub const DEFAULT_ANDY_MCP_SOCK: &str = "/run/andy/mcp.sock";
pub const LEGACY_OMANDY_MCP_SOCK: &str = "/run/omandy/mcp.sock";

/// Resolves the active `AndyAgentCore` / `OmandyAgentCore` MCP AF_UNIX socket path.
pub fn resolve_mcp_socket(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    let primary = PathBuf::from(DEFAULT_ANDY_MCP_SOCK);
    if primary.exists() {
        return primary;
    }
    let legacy = PathBuf::from(LEGACY_OMANDY_MCP_SOCK);
    if legacy.exists() {
        return legacy;
    }
    primary
}

pub struct AndydConfig {
    pub dbus_address: Option<String>,
    pub mcp_socket: PathBuf,
    pub mesh_bind_addr: String,
    pub local_manifest: PeerNodeManifest,
    pub authorized_peers: HashMap<String, PublicKey>,
    pub apply_power_profile: bool,
    /// Optional live Hyprland `(cmd_socket, event_socket2)` for zero-polling auto-docking & direct scanout.
    pub hypr_sockets: Option<(PathBuf, PathBuf)>,
    pub internal_display_connector: String,
    /// Export Freedesktop D-Bus (UPower, NM, BlueZ, Notifications, Display) + Android `.desktop` + linuxd DNS sync
    /// inside this same single process (eliminates any separate dbus-bridge daemon).
    pub enable_fdo_bridge: bool,
    pub applications_dir: Option<PathBuf>,
    pub linuxd_socket: Option<PathBuf>,
}

impl AndydConfig {
    pub fn default_local(node_id: &str) -> Self {
        let caps = HardwareCapabilities::discover_live();
        let mut peer_caps = BTreeSet::new();
        peer_caps.insert(PeerCapability::ComputeBuild);
        peer_caps.insert(PeerCapability::GpuVulkan);
        peer_caps.insert(PeerCapability::BankingTee);
        peer_caps.insert(PeerCapability::Camera2PipeWire);
        peer_caps.insert(PeerCapability::UsbCDockHost);

        Self {
            dbus_address: None,
            mcp_socket: resolve_mcp_socket(None),
            mesh_bind_addr: "127.0.0.1:0".into(),
            local_manifest: PeerNodeManifest {
                node_id: node_id.into(),
                role: DeviceRole::Phone,
                arch: std::env::consts::ARCH.into(),
                cpu_cores: caps.cpu_topology.total_cores.max(1),
                ram_gb: 12,
                battery_percent: Some(85),
                on_ac_power: false,
                idle_score: 0.9,
                tailscale_addr: "127.0.0.1".into(),
                capabilities: peer_caps,
            },
            authorized_peers: HashMap::new(),
            apply_power_profile: true,
            hypr_sockets: None,
            internal_display_connector: "DSI-1".into(),
            enable_fdo_bridge: false,
            applications_dir: None,
            linuxd_socket: None,
        }
    }
}

pub struct AndydHandle {
    connection: Connection,
    mesh_server: MeshPeerServer,
    activity_state: SharedActivityState,
    hypr_watcher: Option<JoinHandle<()>>,
    fdo_shutdown: Option<watch::Sender<bool>>,
    fdo_task: Option<JoinHandle<()>>,
}

impl AndydHandle {
    pub async fn start(cfg: AndydConfig) -> Result<Self, String> {
        if cfg.apply_power_profile {
            // Coalesce background daemon timers to 50 ms for deep SoC sleep.
            let _ = set_timer_slack_ns(TIMER_SLACK_BACKGROUND_NS);
        }

        // 1. Start live Ed25519 MeshPeerServer (owns the single Arc<RwLock<MeshFabric>>);
        //    gracefully fall back to local-only mode if Android SELinux blocks TCP server bind().
        let mesh_server = match MeshPeerServer::start(
            &cfg.mesh_bind_addr,
            cfg.local_manifest.clone(),
            cfg.authorized_peers,
        )
        .await
        {
            Ok(srv) => srv,
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(1)
                    || e.raw_os_error() == Some(13) =>
            {
                MeshPeerServer::new_local_only(cfg.local_manifest)
            }
            Err(e) => return Err(format!("start MeshPeerServer: {e}")),
        };
        let mesh_addr = mesh_server.addr();

        // 2. Open ONE shared D-Bus connection
        let connection = match &cfg.dbus_address {
            Some(addr) => Builder::address(addr.as_str())
                .map_err(|e| format!("dbus address '{addr}': {e}"))?
                .build()
                .await
                .map_err(|e| format!("connect dbus '{addr}': {e}"))?,
            None => Connection::session()
                .await
                .map_err(|e| format!("connect session dbus: {e}"))?,
        };

        // 3. Build single shared runtime state
        let hardware = HardwareCapabilities::discover_live();
        let shared = Arc::new(RwLock::new(AndySharedState {
            hardware,
            theme: ThemeTokens::default(),
            outputs: MultiOutputManager::new_default(),
            dock_plan: None,
            mesh_bind_addr: mesh_addr.to_string(),
            mcp_socket: cfg.mcp_socket.display().to_string(),
        }));
        let activity_state = Arc::new(RwLock::new(AgentActivityState::default()));

        // 4. Register ALL org.andy.* interfaces on the SAME connection & process!
        let _ind = IndicatorServiceHandle::register(
            connection.clone(),
            activity_state.clone(),
            McpRpcClient::new(cfg.mcp_socket.clone()),
            true,
        )
        .await?;

        let obj = connection.object_server();
        obj.at(PATH_DAEMON, DaemonInterface { state: shared.clone() })
            .await
            .map_err(|e| format!("register org.andy.Daemon: {e}"))?;
        obj.at(PATH_THEME, ThemeInterface { state: shared.clone() })
            .await
            .map_err(|e| format!("register org.andy.Theme: {e}"))?;
        obj.at(PATH_POCKET_PC, PocketPcInterface { state: shared.clone() })
            .await
            .map_err(|e| format!("register org.andy.PocketPc: {e}"))?;
        obj.at(
            PATH_MESH,
            MeshInterface {
                fabric: mesh_server.fabric(),
            },
        )
        .await
        .map_err(|e| format!("register org.andy.Mesh: {e}"))?;

        for bus_name in [
            BUS_NAME_DAEMON,
            "org.andy.Theme",
            "org.andy.PocketPc",
            "org.andy.Mesh",
        ] {
            connection
                .request_name(bus_name)
                .await
                .map_err(|e| format!("claim {bus_name}: {e}"))?;
        }

        let hypr_watcher: Option<JoinHandle<()>> = {
            let _ = (&cfg.hypr_sockets, &cfg.internal_display_connector);
            None
        };

        // 5b. Optional Freedesktop D-Bus bridge (UPower, NM, BlueZ, Notifications, Display)
        //     + Android `.desktop` sync + `andy-linuxd` DNS sync on the SAME connection & process!
        let (fdo_shutdown, fdo_task) = if cfg.enable_fdo_bridge {
            let fdo_state = Arc::new(RwLock::new(FdoBridgeState::default()));
            let fdo_handle = Arc::new(
                FdoBridgeHandle::register(
                    connection.clone(),
                    fdo_state.clone(),
                    McpCaller::new(cfg.mcp_socket.clone()),
                    true,
                )
                .await?,
            );
            let (tx, rx) = watch::channel(false);
            let stream_cfg = FdoStreamConfig {
                mcp_socket: cfg.mcp_socket.clone(),
                applications_dir: cfg.applications_dir.clone(),
                linuxd_socket: cfg.linuxd_socket.clone(),
            };
            let task = tokio::spawn(run_mcp_event_stream(stream_cfg, fdo_state, fdo_handle, rx));
            (Some(tx), Some(task))
        } else {
            (None, None)
        };

        Ok(Self {
            connection,
            mesh_server,
            activity_state,
            hypr_watcher,
            fdo_shutdown,
            fdo_task,
        })
    }

    pub fn mesh_addr(&self) -> SocketAddr {
        self.mesh_server.addr()
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn activity_state(&self) -> SharedActivityState {
        self.activity_state.clone()
    }

    pub async fn stop(self) {
        if let Some(tx) = self.fdo_shutdown {
            let _ = tx.send(true);
        }
        if let Some(t) = self.fdo_task {
            let _ = t.await;
        }
        if let Some(h) = self.hypr_watcher {
            h.abort();
        }
        self.mesh_server.stop().await;
    }
}
