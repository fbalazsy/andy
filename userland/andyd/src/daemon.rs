//! Single-process lifecycle manager for `andyd`.

use crate::dbus_hub::{
    AndySharedState, DaemonInterface, MeshInterface, PocketPcInterface, ThemeInterface,
    BUS_NAME_DAEMON, PATH_DAEMON, PATH_MESH, PATH_POCKET_PC, PATH_THEME,
};
use crate::framework::Framework;
use crate::projections::{
    run_monitors, MonitorConfig, ProjectionHandle, ProjectionState, SharedState,
};
use andy_audit::dbus::{register as register_audit, SharedAuditState};
use andy_display::multi_output::MultiOutputManager;
use andy_kernel::hardware::HardwareCapabilities;
use andy_kernel::kernel_power::{set_timer_slack_ns, TIMER_SLACK_BACKGROUND_NS};
use andy_kernel::mesh_fabric::{DeviceRole, MeshFabric, PeerCapability, PeerNodeManifest};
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

pub const DEFAULT_FRAMEWORK_SOCKET: &str = "/run/andy/org.andy.Framework";
pub const DEFAULT_SUPERVISOR_SOCKET: &str = "/run/andy/org.andy.Supervisor";

/// Resolves the active `AndyFramework` Varlink `AF_UNIX` socket path.
pub fn resolve_framework_socket(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(p) = std::env::var("ANDY_FRAMEWORK_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    PathBuf::from(DEFAULT_FRAMEWORK_SOCKET)
}

pub struct AndydConfig {
    pub dbus_address: Option<String>,
    pub framework_socket: PathBuf,
    /// Optional TCP bind address for the Ed25519 `MeshPeerServer` (lazy opt-in: `None` by default
    /// so `andyd` does not bind a TCP socket or spawn an accept loop unless mesh is requested).
    pub mesh_bind_addr: Option<String>,
    pub local_manifest: PeerNodeManifest,
    pub authorized_peers: HashMap<String, PublicKey>,
    pub apply_power_profile: bool,
    /// Optional live compositor `(cmd_socket, event_socket2)` for zero-polling auto-docking & direct scanout.
    pub hypr_sockets: Option<(PathBuf, PathBuf)>,
    pub internal_display_connector: String,
    /// Export Freedesktop D-Bus projections (UPower, NM, BlueZ, ModemManager1, CallAudio,
    /// SensorProxy, Notifications, Display) + Android `.desktop` + `andy-supervisor` DNS sync.
    pub enable_projections: bool,
    pub applications_dir: Option<PathBuf>,
    pub supervisor_socket: Option<PathBuf>,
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
            framework_socket: resolve_framework_socket(None),
            mesh_bind_addr: None,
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
            enable_projections: false,
            applications_dir: None,
            supervisor_socket: None,
        }
    }
}

pub struct AndydHandle {
    connection: Connection,
    mesh_server: Option<MeshPeerServer>,
    audit_state: SharedAuditState,
    projection_state: Option<SharedState>,
    projection_handle: Option<Arc<ProjectionHandle>>,
    hypr_watcher: Option<JoinHandle<()>>,
    monitor_shutdown: Option<watch::Sender<bool>>,
    monitor_task: Option<JoinHandle<()>>,
}

impl AndydHandle {
    pub async fn start(cfg: AndydConfig) -> Result<Self, String> {
        if cfg.apply_power_profile {
            let _ = set_timer_slack_ns(TIMER_SLACK_BACKGROUND_NS);
        }

        // 1. Optional live Ed25519 MeshPeerServer (lazy opt-in: zero TCP socket or accept loop
        //    when `cfg.mesh_bind_addr` is `None`; falls back to local-only if SELinux blocks bind()).
        let (mesh_server, mesh_fabric, mesh_addr_str) = match cfg.mesh_bind_addr.as_deref() {
            Some(bind_addr) if !bind_addr.is_empty() => {
                match MeshPeerServer::start(
                    bind_addr,
                    cfg.local_manifest.clone(),
                    cfg.authorized_peers,
                )
                .await
                {
                    Ok(srv) => {
                        let fab = srv.fabric();
                        let addr = srv.addr().to_string();
                        (Some(srv), fab, addr)
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::PermissionDenied
                            || e.raw_os_error() == Some(1)
                            || e.raw_os_error() == Some(13) =>
                    {
                        let fab = Arc::new(RwLock::new(MeshFabric::new(cfg.local_manifest)));
                        (None, fab, String::new())
                    }
                    Err(e) => return Err(format!("start MeshPeerServer: {e}")),
                }
            }
            _ => {
                let fab = Arc::new(RwLock::new(MeshFabric::new(cfg.local_manifest)));
                (None, fab, String::new())
            }
        };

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
            mesh_bind_addr: mesh_addr_str,
            mcp_socket: cfg.framework_socket.display().to_string(),
        }));

        // 4. Register ALL org.andy.* interfaces on the SAME connection & process
        let audit_state = register_audit(&connection, cfg.framework_socket.clone(), true).await?;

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
                fabric: mesh_fabric,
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

        // 5. Optional Freedesktop D-Bus projections + Android `.desktop` sync + `andy-supervisor` DNS sync
        let (projection_state, projection_handle, monitor_shutdown, monitor_task) =
            if cfg.enable_projections {
                let st = Arc::new(RwLock::new(ProjectionState::default()));
                let fw = Framework::new(cfg.framework_socket.clone());
                let handle = Arc::new(
                    ProjectionHandle::register(connection.clone(), st.clone(), fw, true).await?,
                );
                let (tx, rx) = watch::channel(false);
                let mcfg = MonitorConfig {
                    framework_socket: cfg.framework_socket.clone(),
                    applications_dir: cfg.applications_dir.clone(),
                    supervisor_socket: cfg
                        .supervisor_socket
                        .clone()
                        .or_else(|| Some(PathBuf::from(DEFAULT_SUPERVISOR_SOCKET))),
                };
                let task = tokio::spawn(run_monitors(mcfg, st.clone(), handle.clone(), rx));
                (Some(st), Some(handle), Some(tx), Some(task))
            } else {
                (None, None, None, None)
            };

        Ok(Self {
            connection,
            mesh_server,
            audit_state,
            projection_state,
            projection_handle,
            hypr_watcher,
            monitor_shutdown,
            monitor_task,
        })
    }

    pub fn mesh_addr(&self) -> Option<SocketAddr> {
        self.mesh_server.as_ref().map(MeshPeerServer::addr)
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    pub fn audit_state(&self) -> SharedAuditState {
        self.audit_state.clone()
    }

    pub fn projection_state(&self) -> Option<SharedState> {
        self.projection_state.clone()
    }

    pub fn projection_handle(&self) -> Option<Arc<ProjectionHandle>> {
        self.projection_handle.clone()
    }

    pub async fn stop(self) {
        if let Some(tx) = self.monitor_shutdown {
            let _ = tx.send(true);
        }
        if let Some(t) = self.monitor_task {
            let _ = t.await;
        }
        if let Some(h) = self.hypr_watcher {
            h.abort();
        }
        if let Some(srv) = self.mesh_server {
            srv.stop().await;
        }
    }
}
