use andy_activity::audit_chain::{compute_entry_hash, AuditEntry};
use andy_activity::dbus_service::{DBUS_NAME as ACT_NAME, DBUS_PATH as ACT_PATH};
use andy_kernel::kernel_power::TIMER_SLACK_BACKGROUND_NS;
use andy_kernel::mesh_fabric::{DeviceRole, MeshClipboardEntry, PeerCapability, PeerNodeManifest};
use andy_kernel::mesh_transport::MeshPeerClient;
use andyd::daemon::{AndydConfig, AndydHandle};
use andyd::dbus_hub::{
    DaemonStats, BUS_NAME_DAEMON, PATH_DAEMON, PATH_MESH, PATH_POCKET_PC, PATH_THEME,
};
use ed25519_compact::{KeyPair, Seed};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::Mutex;
use zbus::connection::Builder;

struct PrivateDbus {
    child: Child,
    address: String,
    _dir: tempfile::TempDir,
}

impl PrivateDbus {
    fn start() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("andyd-bus-")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = dir.path().join("bus.sock");
        let address = format!("unix:path={}", sock.display());
        let child = Command::new("dbus-daemon")
            .args([
                "--session",
                "--nofork",
                &format!("--address={address}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon");
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(sock.exists(), "dbus-daemon socket did not appear");
        Self {
            child,
            address,
            _dir: dir,
        }
    }
}

impl Drop for PrivateDbus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn e2e_single_process_andyd_all_five_subsystems_and_live_mesh() {
    let bus = PrivateDbus::start();
    let mcp_dir = tempfile::Builder::new()
        .prefix("andyd-mcp-")
        .tempdir_in("/tmp")
        .unwrap();
    let mcp_sock = mcp_dir.path().join("mcp.sock");

    // 1. Start mock AndyAgentCore AF_UNIX MCP server
    let calls_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_srv = calls_log.clone();
    let listener = UnixListener::bind(&mcp_sock).unwrap();

    // Build a valid 2-entry SHA-256 audit chain
    let mut e1 = AuditEntry {
        seq: 1,
        timestamp: "2026-12-06T17:20:01Z".into(),
        caller: "andyd".into(),
        tool: "phone.app.launch".into(),
        tier: "TIER_1".into(),
        outcome: "ok".into(),
        summary: "launched Firefox".into(),
        prev_hash: "0".repeat(64),
        entry_hash: String::new(),
    };
    e1.entry_hash = compute_entry_hash(&e1);
    let mut e2 = AuditEntry {
        seq: 2,
        timestamp: "2026-12-06T17:20:05Z".into(),
        caller: "andyd".into(),
        tool: "phone.clipboard.get".into(),
        tier: "TIER_1".into(),
        outcome: "blocked_sensitive".into(),
        summary: "EXTRA_IS_SENSITIVE blocked".into(),
        prev_hash: e1.entry_hash.clone(),
        entry_hash: String::new(),
    };
    e2.entry_hash = compute_entry_hash(&e2);
    let audit_entries_json = serde_json::to_value(vec![e1, e2]).unwrap();

    let mcp_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = calls_srv.clone();
            let entries = audit_entries_json.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut br = BufReader::new(r);
                let mut line = String::new();
                if br.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let tool = req
                        .pointer("/params/name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    log.lock().await.push(tool.clone());
                    let resp = if tool == "phone.audit.tail" {
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": { "isError": false, "structuredContent": entries }
                        })
                    } else {
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": { "isError": false, "structuredContent": { "stopped": true } }
                        })
                    };
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                }
            });
        }
    });

    // 2. Generate ephemeral Ed25519 keypair for paired workstation an ARM64 Linux host
    let workstation_kp = KeyPair::from_seed(Seed::new([7u8; 32]));
    let mut auth_peers = HashMap::new();
    auth_peers.insert("workstation".to_string(), workstation_kp.pk);

    let mut cfg = AndydConfig::default_local("ref-phone");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.mcp_socket = mcp_sock.clone();
    cfg.authorized_peers = auth_peers;

    // 3. Boot ONE unified single-process `andyd`!
    let handle = AndydHandle::start(cfg).await.expect("start andyd");

    // 4. Connect live Ed25519 MeshPeerClient (`workstation`) directly to `andyd`'s mesh port
    let mut workstation_caps = BTreeSet::new();
    workstation_caps.insert(PeerCapability::ComputeBuild);
    workstation_caps.insert(PeerCapability::GpuVulkan);
    workstation_caps.insert(PeerCapability::DisplaySink);
    let workstation_manifest = PeerNodeManifest {
        node_id: "workstation".into(),
        role: DeviceRole::Desktop,
        arch: "aarch64".into(),
        cpu_cores: 14,
        ram_gb: 48,
        battery_percent: None,
        on_ac_power: true,
        idle_score: 0.95,
        tailscale_addr: "100.64.0.10".into(),
        capabilities: workstation_caps,
    };
    let mut peer_client =
        MeshPeerClient::connect(handle.mesh_addr(), workstation_manifest, &workstation_kp)
            .await
            .expect("Ed25519 peer connect");

    let (ok_normal, _) = peer_client
        .gossip_clipboard(MeshClipboardEntry {
            lamport_ts: 10,
            origin_node: "workstation".into(),
            mime_type: "text/plain;charset=utf-8".into(),
            sha256: "abc123".into(),
            payload_preview: "hello from workstation".into(),
            is_sensitive: false,
        })
        .await
        .unwrap();
    assert!(ok_normal);

    // Sensitive clipboard MUST be hard-blocked over live mesh!
    let (ok_sens, reason_sens) = peer_client
        .gossip_clipboard(MeshClipboardEntry {
            lamport_ts: 11,
            origin_node: "workstation".into(),
            mime_type: "text/plain;charset=utf-8".into(),
            sha256: "deadbeef".into(),
            payload_preview: "Bank OTP 482910".into(),
            is_sensitive: true,
        })
        .await
        .unwrap();
    assert!(!ok_sens);
    assert!(reason_sens.unwrap().contains("EXTRA_IS_SENSITIVE"));

    // 5. Connect external D-Bus client (simulating ANY Linux DE/shell) and exercise ALL 5 interfaces!
    let client_conn = Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // 5a. org.andy.Mesh — zero-IPC live view of MeshPeerServer state!
    let mesh_proxy = zbus::Proxy::new(&client_conn, "org.andy.Mesh", PATH_MESH, "org.andy.Mesh")
        .await
        .unwrap();
    let peer_count: u32 = mesh_proxy.get_property("PeerCount").await.unwrap();
    assert_eq!(peer_count, 2);
    let clip_head: String = mesh_proxy.get_property("ClipboardHeadJson").await.unwrap();
    assert!(clip_head.contains("hello from workstation"));
    let route_json: String = mesh_proxy.call("RouteWorkload", &("build",)).await.unwrap();
    let route_val: Value = serde_json::from_str(&route_json).unwrap();
    assert_eq!(route_val["node_id"], "workstation");

    // 5b. org.andy.Theme — live ricing-agnostic hot-swap (Omarchy -> generic XDG portal)
    let theme_proxy =
        zbus::Proxy::new(&client_conn, "org.andy.Theme", PATH_THEME, "org.andy.Theme")
            .await
            .unwrap();
    let omarchy_out: String = theme_proxy
        .call(
            "ApplyOmarchyColorsToml",
            &(
                "tokyo-night",
                "background = \"#1a1b26\"\nforeground = \"#c0caf5\"\naccent = \"#7aa2f7\"\n",
            ),
        )
        .await
        .unwrap();
    assert!(omarchy_out.contains("#7aa2f7"));
    let xdg_out: String = theme_proxy.call("ApplyXdgPortal", &(2u32,)).await.unwrap();
    assert!(xdg_out.contains("\"mode\":\"light\""));

    // 5c. org.andy.PocketPc — USB-C 4K + BT mouse turns internal OLED OFF (~1.5W saved)
    let dock_proxy = zbus::Proxy::new(
        &client_conn,
        "org.andy.PocketPc",
        PATH_POCKET_PC,
        "org.andy.PocketPc",
    )
    .await
    .unwrap();
    let plan_json: String = dock_proxy
        .call(
            "EvaluateDock",
            &(3840u32, 2160u32, 163u32, 60u32, true, 90u8, true, true, false, 100u64),
        )
        .await
        .unwrap();
    assert!(plan_json.contains("OffPowerSaving"));
    let mw_saved: u32 = dock_proxy
        .get_property("EstimatedOledMwSaved")
        .await
        .unwrap();
    assert_eq!(mw_saved, 1500);

    // 5d. org.andy.Activity — SHA-256 audit chain + 1-tap emergency StopAllAgents()
    let act_proxy = zbus::Proxy::new(&client_conn, ACT_NAME, ACT_PATH, ACT_NAME)
        .await
        .unwrap();
    let _: String = act_proxy.call("RefreshAuditTail", &(10u32,)).await.unwrap();
    let valid: bool = act_proxy.get_property("AuditChainValid").await.unwrap();
    assert!(valid);

    let _: () = act_proxy
        .call(
            "SetActivity",
            &(true, "com.example.shop", 101i32, "Checking order", 1u32),
        )
        .await
        .unwrap();
    let stopped: bool = act_proxy.call("StopAllAgents", &()).await.unwrap();
    assert!(stopped);
    let active_after: bool = act_proxy.get_property("Active").await.unwrap();
    assert!(!active_after);

    let recorded = calls_log.lock().await.clone();
    assert!(recorded.contains(&"phone.audit.tail".to_string()));
    assert!(recorded.contains(&"phone.pkg.stop".to_string()));
    assert!(recorded.contains(&"phone.vscreen.stop_all".to_string()));

    // 5e. org.andy.Daemon — live RSS, 50 ms timerslack & merged subsystem count!
    let daemon_proxy = zbus::Proxy::new(
        &client_conn,
        BUS_NAME_DAEMON,
        PATH_DAEMON,
        BUS_NAME_DAEMON,
    )
    .await
    .unwrap();
    let stats_json: String = daemon_proxy.call("GetStatsJson", &()).await.unwrap();
    let stats: DaemonStats = serde_json::from_str(&stats_json).unwrap();
    assert!(stats.single_process_merged);
    assert_eq!(stats.subsystems, 5);
    assert!(stats.vm_rss_kib > 0);
    assert_eq!(stats.timer_slack_ns, TIMER_SLACK_BACKGROUND_NS);

    handle.stop().await;
    mcp_task.abort();
}


#[tokio::test]
async fn e2e_fdo_networkmanager_wifi_and_login1_torch_bridge() {
    use zbus::zvariant::{OwnedObjectPath, Value as ZValue};

    let bus = PrivateDbus::start();
    let mcp_dir = tempfile::Builder::new()
        .prefix("andyd-fdo-mcp-")
        .tempdir_in("/tmp")
        .unwrap();
    let mcp_sock = mcp_dir.path().join("mcp.sock");

    #[derive(Clone)]
    struct MockState {
        wifi_enabled: bool,
        wifi_connected: bool,
        ssid: String,
        torch_on: bool,
        calls: Vec<(String, Value)>,
    }

    let state = Arc::new(Mutex::new(MockState {
        wifi_enabled: true,
        wifi_connected: true,
        ssid: "Example-5G".into(),
        torch_on: false,
        calls: Vec::new(),
    }));
    let state_srv = state.clone();
    let listener = UnixListener::bind(&mcp_sock).unwrap();

    let mcp_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = state_srv.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut br = BufReader::new(r);
                let mut line = String::new();
                while br.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let tool = req
                        .pointer("/params/name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let args = req
                        .pointer("/params/arguments")
                        .cloned()
                        .unwrap_or(json!({}));

                    let build_wifi = |s: &MockState| {
                        json!({
                            "enabled": s.wifi_enabled,
                            "connected": s.wifi_enabled && s.wifi_connected,
                            "ssid": if s.wifi_enabled && s.wifi_connected { s.ssid.clone() } else { String::new() },
                            "signalStrength": 88,
                            "state": if !s.wifi_enabled { 20 } else if s.wifi_connected { 70 } else { 30 },
                            "connectivity": if s.wifi_enabled && s.wifi_connected { 4 } else { 1 },
                            "ipAddress": "192.0.2.42",
                            "hwAddress": "02:00:00:00:00:01",
                            "networks": [
                                {
                                    "ssid": "Example-5G",
                                    "bssid": "02:00:00:00:00:10",
                                    "strength": 88,
                                    "frequency": 5180,
                                    "secured": true,
                                    "flags": 1,
                                    "wpaFlags": 0,
                                    "rsnFlags": 392,
                                    "connected": s.wifi_enabled && s.wifi_connected && s.ssid == "Example-5G",
                                    "known": true
                                },
                                {
                                    "ssid": "Guest-Open",
                                    "bssid": "02:00:00:00:00:11",
                                    "strength": 54,
                                    "frequency": 2437,
                                    "secured": false,
                                    "flags": 0,
                                    "wpaFlags": 0,
                                    "rsnFlags": 0,
                                    "connected": false,
                                    "known": false
                                }
                            ],
                            "savedNetworks": [
                                {
                                    "ssid": "Example-5G",
                                    "uuid": "11111111-2222-3333-4444-555555555555",
                                    "secured": true
                                }
                            ]
                        })
                    };

                    if method == "events/subscribe" {
                        let g = st.lock().await;
                        let snap_msg = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/phone.state",
                            "params": {
                                "battery": { "percentage": 91.0, "state": 2, "isPresent": true, "onBattery": true },
                                "wifi": build_wifi(&g),
                                "bluetooth": { "powered": true, "name": "RefPhone", "alias": "RefPhone", "devices": [] },
                                "brightness": { "percent": 71, "current": 180, "max": 255 },
                                "torch": { "available": true, "enabled": g.torch_on, "current": if g.torch_on { 1 } else { 0 }, "max": 1 },
                                "notifications": [],
                                "apps": [],
                                "dnsServers": ["1.1.1.1"]
                            }
                        });
                        drop(g);
                        let _ = w.write_all(format!("{snap_msg}\n").as_bytes()).await;
                        let _ = w.flush().await;
                        // Keep subscription stream open until test stops
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        break;
                    }

                    let mut g = st.lock().await;
                    g.calls.push((tool.clone(), args.clone()));

                    let sc = match tool.as_str() {
                        "phone.wifi.set" => {
                            g.wifi_enabled = args["enabled"].as_bool().unwrap_or(true);
                            build_wifi(&g)
                        }
                        "phone.wifi.scan" => build_wifi(&g),
                        "phone.wifi.connect" => {
                            g.wifi_enabled = true;
                            g.wifi_connected = true;
                            g.ssid = args["ssid"].as_str().unwrap_or("Example-5G").into();
                            build_wifi(&g)
                        }
                        "phone.wifi.disconnect" => {
                            g.wifi_connected = false;
                            build_wifi(&g)
                        }
                        "phone.torch.get" => json!({
                            "available": true, "enabled": g.torch_on, "current": if g.torch_on { 1 } else { 0 }, "max": 1
                        }),
                        "phone.torch.set" => {
                            g.torch_on = args["enabled"].as_bool().unwrap_or(false);
                            json!({ "available": true, "enabled": g.torch_on, "current": if g.torch_on { 1 } else { 0 }, "max": 1 })
                        }
                        _ => json!({ "ok": true }),
                    };
                    drop(g);
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "isError": false, "structuredContent": sc }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                    line.clear();
                }
            });
        }
    });

    let mut cfg = AndydConfig::default_local("ref-fdo");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.mcp_socket = mcp_sock.clone();
    cfg.enable_fdo_bridge = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd with fdo bridge");
    // Give initial snapshot poll a brief moment to populate dynamic AP & Settings paths
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;

    let client_conn = Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // 1. org.freedesktop.NetworkManager root + GetAllDevices + connectivity flags
    let nm = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager",
        "org.freedesktop.NetworkManager",
    )
    .await
    .unwrap();
    let devices: Vec<OwnedObjectPath> = nm.call("GetAllDevices", &()).await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].as_str(), "/org/freedesktop/NetworkManager/Devices/0");
    let wireless_enabled: bool = nm.get_property("WirelessEnabled").await.unwrap();
    assert!(wireless_enabled);
    let conn_check: bool = nm.get_property("ConnectivityCheckAvailable").await.unwrap();
    assert!(conn_check);

    // 2. org.freedesktop.NetworkManager.Device + Device.Wireless + dynamic AccessPoint
    let dev = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager/Devices/0",
        "org.freedesktop.NetworkManager.Device",
    )
    .await
    .unwrap();
    let iface: String = dev.get_property("Interface").await.unwrap();
    assert_eq!(iface, "wlan0");
    let dtype: u32 = dev.get_property("DeviceType").await.unwrap();
    assert_eq!(dtype, 2);
    let dev_state: u32 = dev.get_property("State").await.unwrap();
    assert_eq!(dev_state, 100);

    let wifi_dev = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager/Devices/0",
        "org.freedesktop.NetworkManager.Device.Wireless",
    )
    .await
    .unwrap();
    let empty_opts: HashMap<String, ZValue<'_>> = HashMap::new();
    let _: () = wifi_dev.call("RequestScan", &(empty_opts,)).await.unwrap();
    let aps: Vec<OwnedObjectPath> = wifi_dev.call("GetAllAccessPoints", &()).await.unwrap();
    assert_eq!(aps.len(), 2);

    let ap0 = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.NetworkManager",
        aps[0].as_str(),
        "org.freedesktop.NetworkManager.AccessPoint",
    )
    .await
    .unwrap();
    let ssid_bytes: Vec<u8> = ap0.get_property("Ssid").await.unwrap();
    assert_eq!(String::from_utf8(ssid_bytes).unwrap(), "Example-5G");
    let strength: u8 = ap0.get_property("Strength").await.unwrap();
    assert_eq!(strength, 88);

    // 3. Disconnect & reconnect via NetworkManager D-Bus methods
    let active_path: OwnedObjectPath = dev.get_property("ActiveConnection").await.unwrap();
    assert_eq!(active_path.as_str(), "/org/freedesktop/NetworkManager/ActiveConnection/0");
    let _: () = nm.call("DeactivateConnection", &(active_path,)).await.unwrap();
    let dev_state_after: u32 = dev.get_property("State").await.unwrap();
    assert_eq!(dev_state_after, 30);

    let settings = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager/Settings",
        "org.freedesktop.NetworkManager.Settings",
    )
    .await
    .unwrap();
    let saved_conns: Vec<OwnedObjectPath> = settings.call("ListConnections", &()).await.unwrap();
    assert_eq!(saved_conns.len(), 1);
    let _: OwnedObjectPath = nm
        .call(
            "ActivateConnection",
            &(saved_conns[0].clone(), devices[0].clone(), aps[0].clone()),
        )
        .await
        .unwrap();
    let dev_state_reconn: u32 = dev.get_property("State").await.unwrap();
    assert_eq!(dev_state_reconn, 100);

    // 4. org.freedesktop.login1.Session SetBrightness("leds", "white:torch", 1 | 0)
    let login1 = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1/session/auto",
        "org.freedesktop.login1.Session",
    )
    .await
    .unwrap();
    let _: () = login1
        .call("SetBrightness", &("leds", "white:torch", 1u32))
        .await
        .unwrap();
    assert!(state.lock().await.torch_on);
    let _: () = login1
        .call("SetBrightness", &("leds", "white:torch", 0u32))
        .await
        .unwrap();
    assert!(!state.lock().await.torch_on);

    // Verify all underlying MCP calls were routed cleanly
    let calls: Vec<String> = state.lock().await.calls.iter().map(|(k, _)| k.clone()).collect();
    assert!(calls.contains(&"phone.wifi.scan".to_string()));
    assert!(calls.contains(&"phone.wifi.disconnect".to_string()));
    assert!(calls.contains(&"phone.wifi.connect".to_string()));
    assert!(calls.contains(&"phone.torch.set".to_string()));

    // 5. Verify `andyd` does NOT squat on `org.freedesktop.Notifications` so the desktop shell
    //    (omamobile/Quickshell) can claim it cleanly, and that incoming Android notifications
    //    are forwarded as D-Bus client calls to `org.freedesktop.Notifications.Notify(...)`.
    let received_notifs: Arc<Mutex<Vec<(String, String, String)>>> =
        Arc::new(Mutex::new(Vec::new()));
    struct MockShellNotifServer {
        received: Arc<Mutex<Vec<(String, String, String)>>>,
        next_id: std::sync::atomic::AtomicU32,
    }
    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl MockShellNotifServer {
        #[allow(clippy::too_many_arguments)]
        async fn notify(
            &self,
            app_name: String,
            _replaces_id: u32,
            _app_icon: String,
            summary: String,
            body: String,
            _actions: Vec<String>,
            _hints: HashMap<String, ZValue<'_>>,
            _expire_timeout: i32,
        ) -> u32 {
            self.received.lock().await.push((app_name, summary, body));
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        }
        async fn close_notification(&self, _id: u32) {}
    }
    let shell_conn = Builder::address(bus.address.as_str())
        .unwrap()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .serve_at(
            "/org/freedesktop/Notifications",
            MockShellNotifServer {
                received: received_notifs.clone(),
                next_id: std::sync::atomic::AtomicU32::new(1),
            },
        )
        .unwrap()
        .build()
        .await
        .expect("desktop shell must cleanly claim org.freedesktop.Notifications");

    // Trigger Android notification forwarding directly through `process_mcp_event_line` on a
    // second handle connected to the same bus to verify Android -> omamobile delivery.
    let fdo_state = Arc::new(tokio::sync::RwLock::new(
        andyd::fdo_bridge::FdoBridgeState::default(),
    ));
    let fdo_conn = Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let fdo_handle = andyd::fdo_bridge::FdoBridgeHandle::register(
        fdo_conn,
        fdo_state.clone(),
        andyd::fdo_bridge::McpCaller::new(mcp_sock.clone()),
        false,
    )
    .await
    .unwrap();
    let ev_line = json!({
        "jsonrpc": "2.0",
        "method": "notifications/phone.event",
        "params": {
            "kind": "notifications_changed",
            "data": [{
                "id": "android-notif-1",
                "packageName": "com.example.bank.pay",
                "title": "Example Bank",
                "text": "Platba 12.50 EUR potvrdena"
            }]
        }
    })
    .to_string();
    let cfg_stream = andyd::fdo_bridge::FdoStreamConfig {
        mcp_socket: mcp_sock.clone(),
        applications_dir: None,
        linuxd_socket: None,
    };
    andyd::fdo_bridge::process_mcp_event_line(&ev_line, &fdo_state, &fdo_handle, &cfg_stream)
        .await
        .unwrap();
    let got = received_notifs.lock().await.clone();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, "Pay [Android]");
    assert_eq!(got[0].1, "Pay [Android] · Example Bank");
    assert_eq!(got[0].2, "Platba 12.50 EUR potvrdena");
    // Verify `org.freedesktop.NetworkManager` `WirelessEnabled` property write completes
    // cleanly without zbus interface self-deadlock and updates state immediately.
    let nm_proxy = zbus::Proxy::new(
        &client_conn,
        fdo_handle.connection.unique_name().unwrap().as_str(),
        "/org/freedesktop/NetworkManager",
        "org.freedesktop.NetworkManager",
    )
    .await
    .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        nm_proxy.set_property("WirelessEnabled", false),
    )
    .await
    .expect("set WirelessEnabled=false must not deadlock")
    .expect("set WirelessEnabled=false must succeed");
    let wl_off: bool = nm_proxy.get_property("WirelessEnabled").await.unwrap();
    assert!(!wl_off);

    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        nm_proxy.set_property("WirelessEnabled", true),
    )
    .await
    .expect("set WirelessEnabled=true must not deadlock")
    .expect("set WirelessEnabled=true must succeed");
    let wl_on: bool = nm_proxy.get_property("WirelessEnabled").await.unwrap();
    assert!(wl_on);

    drop(shell_conn);

    handle.stop().await;
    mcp_task.abort();
}

#[tokio::test]
async fn e2e_fdo_modemmanager1_voice_and_sms_bridge() {
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

    let bus = PrivateDbus::start();
    let mcp_dir = tempfile::Builder::new()
        .prefix("andyd-mm-mcp-")
        .tempdir_in("/tmp")
        .unwrap();
    let mcp_sock = mcp_dir.path().join("mcp.sock");

    let calls_log: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_srv = calls_log.clone();
    let listener = UnixListener::bind(&mcp_sock).unwrap();

    let mcp_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = calls_srv.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut br = BufReader::new(r);
                let mut line = String::new();
                while br.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let tool = req
                        .pointer("/params/name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let args = req
                        .pointer("/params/arguments")
                        .cloned()
                        .unwrap_or(json!({}));

                    if method == "events/subscribe" {
                        let ack = json!({"jsonrpc": "2.0", "id": id, "result": {"subscribed": true}});
                        let _ = w.write_all(format!("{ack}\n").as_bytes()).await;
                        let snap = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/phone.state",
                            "params": {
                                "battery": { "percentage": 88.0, "state": 2 },
                                "wifi": { "enabled": true, "connected": false, "ssid": "", "signalStrength": 0, "state": 30, "connectivity": 1 },
                                "bluetooth": { "powered": false, "name": "RefPhone", "alias": "RefPhone" },
                                "brightness": { "percent": 60, "current": 153, "max": 255 },
                                "modem": {
                                    "present": true,
                                    "simReady": true,
                                    "simAbsent": false,
                                    "registered": true,
                                    "dataConnected": true,
                                    "operatorName": "CarrierNet",
                                    "operatorCode": "00101",
                                    "tech": "LTE",
                                    "signalStrength": 75,
                                    "callState": "idle",
                                    "inCall": false
                                }
                            }
                        });
                        let _ = w.write_all(format!("{snap}\n").as_bytes()).await;
                        let _ = w.flush().await;
                        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                        break;
                    }

                    log.lock().await.push((tool.clone(), args.clone()));
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "isError": false, "structuredContent": { "ok": true } }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                    line.clear();
                }
            });
        }
    });

    let mut cfg = AndydConfig::default_local("ref-mm");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.mcp_socket = mcp_sock.clone();
    cfg.enable_fdo_bridge = true;
    let handle = AndydHandle::start(cfg).await.unwrap();

    let client_conn = Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // Wait for initial snapshot to populate ModemManager1 state = 11 (CONNECTED)
    let modem_proxy = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.ModemManager1",
        "/org/freedesktop/ModemManager1/Modem/0",
        "org.freedesktop.ModemManager1.Modem",
    )
    .await
    .unwrap();
    let mut mm_state: i32 = 0;
    for _ in 0..40 {
        mm_state = modem_proxy.get_property("State").await.unwrap_or(0);
        if mm_state == 11 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(mm_state, 11, "Modem should reach MM_MODEM_STATE_CONNECTED (11)");
    let (sig_pct, sig_recent): (u32, bool) = modem_proxy.get_property("SignalQuality").await.unwrap();
    assert_eq!((sig_pct, sig_recent), (75, true));
    let access_tech: u32 = modem_proxy.get_property("AccessTechnologies").await.unwrap();
    assert_eq!(access_tech, 1 << 14, "LTE access technology bit");

    // Verify ObjectManager at /org/freedesktop/ModemManager1 returns Modem/0 and SIM/0 (no BlueZ)
    let om_proxy = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.ModemManager1",
        "/org/freedesktop/ModemManager1",
        "org.freedesktop.DBus.ObjectManager",
    )
    .await
    .unwrap();
    let managed: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> =
        om_proxy.call("GetManagedObjects", &()).await.unwrap();
    let paths: Vec<String> = managed.keys().map(|k| k.as_str().to_string()).collect();
    assert!(paths.iter().any(|p| p == "/org/freedesktop/ModemManager1/Modem/0"));
    assert!(paths.iter().any(|p| p == "/org/freedesktop/ModemManager1/SIM/0"));
    assert!(!paths.iter().any(|p| p.contains("bluez")));

    // Verify Voice.CreateCall + Call.Start -> MCP phone.call.place + Call.Hangup -> phone.call.hangup
    let voice_proxy = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.ModemManager1",
        "/org/freedesktop/ModemManager1/Modem/0",
        "org.freedesktop.ModemManager1.Modem.Voice",
    )
    .await
    .unwrap();
    let mut call_props: HashMap<&str, ZValue<'_>> = HashMap::new();
    call_props.insert("number", ZValue::from("+421900000001"));
    let call_path: OwnedObjectPath = voice_proxy.call("CreateCall", &(call_props,)).await.unwrap();
    assert!(call_path.as_str().starts_with("/org/freedesktop/ModemManager1/Call/"));

    let call_proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(&client_conn)
        .destination("org.freedesktop.ModemManager1")
        .unwrap()
        .path(call_path.as_str())
        .unwrap()
        .interface("org.freedesktop.ModemManager1.Call")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let _: () = call_proxy.call("Start", &()).await.unwrap();
    let state_after_start: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(state_after_start, 1, "Call should transition to DIALING (1)");
    let _: () = call_proxy.call("Hangup", &()).await.unwrap();
    let state_after_hangup: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(state_after_hangup, 7, "Call should transition to TERMINATED (7)");

    // Verify Messaging.Create + Sms.Send -> MCP phone.sms.send
    let msg_proxy = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.ModemManager1",
        "/org/freedesktop/ModemManager1/Modem/0",
        "org.freedesktop.ModemManager1.Modem.Messaging",
    )
    .await
    .unwrap();
    let mut sms_props: HashMap<&str, ZValue<'_>> = HashMap::new();
    sms_props.insert("number", ZValue::from("+421900000001"));
    sms_props.insert("text", ZValue::from("Ahoj z omandy"));
    let sms_path: OwnedObjectPath = msg_proxy.call("Create", &(sms_props,)).await.unwrap();
    let sms_proxy = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.ModemManager1",
        sms_path.as_str(),
        "org.freedesktop.ModemManager1.Sms",
    )
    .await
    .unwrap();
    let _: () = sms_proxy.call("Send", &()).await.unwrap();
    let sms_state: u32 = sms_proxy.get_property("State").await.unwrap();
    assert_eq!(sms_state, 5, "SMS should transition to SENT (5)");

    let recorded = calls_log.lock().await.clone();
    assert!(recorded.iter().any(|(t, a)| t == "phone.call.place" && a["number"] == "+421900000001"));
    assert!(recorded.iter().any(|(t, _)| t == "phone.call.hangup"));
    assert!(recorded.iter().any(|(t, a)| t == "phone.sms.send" && a["text"] == "Ahoj z omandy"));

    // Verify org.mobian_project.CallAudio (callaudiod D-Bus contract for omaphone / GNOME Calls / Phosh)
    let call_audio_proxy = zbus::Proxy::new(
        &client_conn,
        "org.mobian_project.CallAudio",
        "/org/mobian_project/CallAudio",
        "org.mobian_project.CallAudio",
    )
    .await
    .unwrap();
    let ok_mode: bool = call_audio_proxy.call("SelectMode", &(1u32,)).await.unwrap();
    assert!(ok_mode);
    let ok_spk: bool = call_audio_proxy.call("EnableSpeaker", &(true,)).await.unwrap();
    assert!(ok_spk);
    let ok_mute: bool = call_audio_proxy.call("MuteMic", &(true,)).await.unwrap();
    assert!(ok_mute);
    let spk_state: u32 = call_audio_proxy.get_property("SpeakerState").await.unwrap();
    let mic_state: u32 = call_audio_proxy.get_property("MicState").await.unwrap();
    assert_eq!(spk_state, 1, "SpeakerState must be 1 when speaker enabled");
    assert_eq!(mic_state, 0, "MicState must be 0 when mic muted");
    let recorded2 = calls_log.lock().await.clone();
    assert!(recorded2.iter().any(|(t, a)| t == "phone.call.audio" && a["speaker"] == true));
    assert!(recorded2.iter().any(|(t, a)| t == "phone.call.audio" && a["muted"] == true));

    handle.stop().await;
    mcp_task.abort();
}

#[tokio::test]
async fn outgoing_call_survives_pre_handshake_idle_then_activates_and_ends() {
    use andyd::fdo_bridge::{
        process_mcp_event_line, FdoBridgeHandle, FdoBridgeState, FdoStreamConfig, McpCaller,
    };
    use tokio::sync::RwLock;
    use zbus::zvariant::{OwnedObjectPath, Value as ZValue};

    let bus = PrivateDbus::start();
    let tmp = tempfile::tempdir().unwrap();
    let mcp_sock = tmp.path().join("mcp-race.sock");
    let listener = tokio::net::UnixListener::bind(&mcp_sock).unwrap();

    let mcp_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap_or_default();
                    let id = req.get("id").cloned().unwrap_or(serde_json::json!(1));
                    let resp = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "isError": false, "structuredContent": { "ok": true } }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                    line.clear();
                }
            });
        }
    });

    let server_conn = Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let state = std::sync::Arc::new(RwLock::new(FdoBridgeState::default()));
    let fdo = FdoBridgeHandle::register(
        server_conn,
        state.clone(),
        McpCaller::new(mcp_sock.clone()),
        true,
    )
    .await
    .unwrap();
    let stream_cfg = FdoStreamConfig {
        mcp_socket: mcp_sock,
        applications_dir: None,
        linuxd_socket: None,
    };

    let client_conn = Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let voice_proxy = zbus::Proxy::new(
        &client_conn,
        "org.freedesktop.ModemManager1",
        "/org/freedesktop/ModemManager1/Modem/0",
        "org.freedesktop.ModemManager1.Modem.Voice",
    )
    .await
    .unwrap();
    let mut call_props: HashMap<&str, ZValue<'_>> = HashMap::new();
    call_props.insert("number", ZValue::from("+421900123456"));
    let call_path: OwnedObjectPath = voice_proxy.call("CreateCall", &(call_props,)).await.unwrap();
    let call_proxy: zbus::Proxy<'_> = zbus::proxy::Builder::new(&client_conn)
        .destination("org.freedesktop.ModemManager1")
        .unwrap()
        .path(call_path.as_str())
        .unwrap()
        .interface("org.freedesktop.ModemManager1.Call")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();

    // 1. Pre-Start idle snapshot must NOT kill UNKNOWN (0) call created by CreateCall
    let idle_ev = serde_json::json!({
        "method": "notifications/phone.event",
        "params": {
            "kind": "modem_changed",
            "data": { "present": true, "simReady": true, "registered": true, "callState": "idle", "inCall": false }
        }
    })
    .to_string();
    process_mcp_event_line(&idle_ev, &state, &fdo, &stream_cfg).await.unwrap();
    let st0: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(st0, 0, "Call before Start() must remain UNKNOWN (0)");

    // 2. Start() places outgoing call -> state = 1 (DIALING)
    let _: () = call_proxy.call("Start", &()).await.unwrap();
    let st1: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(st1, 1, "Call after Start() must be DIALING (1)");

    // 3. Asynchronous pre-InCallService-bind idle snapshot MUST NOT terminate DIALING call!
    process_mcp_event_line(&idle_ev, &state, &fdo, &stream_cfg).await.unwrap();
    let st_race: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(st_race, 1, "Outgoing DIALING call must survive pre-handshake idle snapshot");

    // 4. Telecom connects call -> state transitions to ACTIVE (4)
    let active_ev = serde_json::json!({
        "method": "notifications/phone.event",
        "params": {
            "kind": "modem_changed",
            "data": { "present": true, "simReady": true, "registered": true, "callState": "active", "inCall": true, "incomingNumber": "+421900123456" }
        }
    })
    .to_string();
    process_mcp_event_line(&active_ev, &state, &fdo, &stream_cfg).await.unwrap();
    let st_active: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(st_active, 4, "Call must transition to ACTIVE (4) so omaphone shows active call page");

    // 5. Remote hangs up -> idle snapshot now terminates the call cleanly (7)
    process_mcp_event_line(&idle_ev, &state, &fdo, &stream_cfg).await.unwrap();
    let st_end: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(st_end, 7, "Live call must transition to TERMINATED (7) when call ends");

    // 6. Agent deletes ended call (as omatel-agent does), then Android Telecom's 900 ms
    //    InCallTonePlayer disconnect-tone tail emits a trailing `active` event:
    //    MUST NOT resurrect a phantom active call!
    let _: () = voice_proxy.call("DeleteCall", &(call_path,)).await.unwrap();
    let calls_after_del: Vec<OwnedObjectPath> = voice_proxy.call("ListCalls", &()).await.unwrap();
    assert!(calls_after_del.is_empty());
    process_mcp_event_line(&active_ev, &state, &fdo, &stream_cfg).await.unwrap();
    let calls_after_tail: Vec<OwnedObjectPath> = voice_proxy.call("ListCalls", &()).await.unwrap();
    assert!(
        calls_after_tail.is_empty(),
        "Trailing post-hangup active event must NEVER resurrect a phantom call"
    );

    mcp_task.abort();
}

#[tokio::test]
async fn e2e_sensor_proxy_and_app_orientation_hints_bridge() {
    use andyd::fdo_bridge::{
        process_mcp_event_line, FdoBridgeHandle, FdoBridgeState, FdoStreamConfig, McpCaller,
    };
    let bus = PrivateDbus::start();
    let td = tempfile::tempdir().unwrap();
    let mcp_sock = td.path().join("mcp.sock");

    let claimed_counts = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<u64>::new()));
    let claimed_srv = claimed_counts.clone();
    let listener = UnixListener::bind(&mcp_sock).unwrap();
    let mcp_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let claimed_c = claimed_srv.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap_or_default();
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let tool = req
                        .pointer("/params/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if tool == "phone.sensor.claim" {
                        let cnt = req
                            .pointer("/params/arguments/count")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        claimed_c.lock().await.push(cnt);
                    }
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "isError": false, "structuredContent": { "ok": true } }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                    line.clear();
                }
            });
        }
    });

    let conn = Builder::address(bus.address.as_str()).unwrap().build().await.unwrap();
    let state = std::sync::Arc::new(tokio::sync::RwLock::new(FdoBridgeState::default()));
    let fdo = FdoBridgeHandle::register(conn.clone(), state.clone(), McpCaller::new(mcp_sock.clone()), true)
        .await
        .expect("register fdo bridge");
    let stream_cfg = FdoStreamConfig {
        mcp_socket: mcp_sock.clone(),
        applications_dir: None,
        linuxd_socket: None,
    };

    let client = Builder::address(bus.address.as_str()).unwrap().build().await.unwrap();
    let sensor = zbus::proxy::Builder::<zbus::Proxy<'_>>::new(&client)
        .destination("net.hadess.SensorProxy")
        .unwrap()
        .path("/net/hadess/SensorProxy")
        .unwrap()
        .interface("net.hadess.SensorProxy")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let has_accel: bool = sensor.get_property("HasAccelerometer").await.unwrap();
    assert!(has_accel);
    let ori0: String = sensor.get_property("AccelerometerOrientation").await.unwrap();
    assert_eq!(ori0, "normal");

    let _: () = sensor.call("ClaimAccelerometer", &()).await.unwrap();
    let _: () = sensor.call("ReleaseAccelerometer", &()).await.unwrap();
    assert_eq!(*claimed_counts.lock().await, vec![1, 0]);

    let ori_ev = json!({
        "method": "notifications/phone.event",
        "params": {
            "kind": "orientation_changed",
            "data": { "hasAccelerometer": true, "orientation": "right-up", "tilt": "vertical", "claimed": true }
        }
    })
    .to_string();
    process_mcp_event_line(&ori_ev, &state, &fdo, &stream_cfg).await.unwrap();
    let ori1: String = sensor.get_property("AccelerometerOrientation").await.unwrap();
    assert_eq!(ori1, "right-up");

    let display = zbus::Proxy::new(
        &client,
        "org.andy.Display",
        "/org/andy/Display",
        "org.andy.Display",
    )
    .await
    .unwrap();
    let game_ev = json!({
        "method": "notifications/phone.event",
        "params": {
            "kind": "app_orientation_changed",
            "data": { "package": "com.example.game", "appId": "andy-android-com.example.game", "hint": "sensor_landscape" }
        }
    })
    .to_string();
    process_mcp_event_line(&game_ev, &state, &fdo, &stream_cfg).await.unwrap();
    let hint: String = display
        .call("GetAppOrientationHint", &("andy-android-com.example.game",))
        .await
        .unwrap();
    assert_eq!(hint, "sensor_landscape");

    let close_ev = json!({
        "method": "notifications/phone.event",
        "params": {
            "kind": "app_orientation_changed",
            "data": { "package": "com.example.game", "appId": "andy-android-com.example.game", "hint": "" }
        }
    })
    .to_string();
    process_mcp_event_line(&close_ev, &state, &fdo, &stream_cfg).await.unwrap();
    let hint_after: String = display
        .call("GetAppOrientationHint", &("andy-android-com.example.game",))
        .await
        .unwrap();
    assert_eq!(hint_after, "auto");

    mcp_task.abort();
}

#[tokio::test]
async fn incoming_alphanumeric_sms_emits_mm1_added_and_deletes_cleanly() {
    use andyd::fdo_bridge::{
        process_mcp_event_line, FdoBridgeHandle, FdoBridgeState, FdoStreamConfig, McpCaller,
    };
    use std::time::Duration;
    use zbus::export::ordered_stream::OrderedStreamExt;
    use tokio::sync::RwLock;
    use zbus::zvariant::OwnedObjectPath;

    let bus = PrivateDbus::start();
    let tmp = tempfile::tempdir().unwrap();
    let mcp_sock = tmp.path().join("mcp-sms-rx.sock");
    let _listener = tokio::net::UnixListener::bind(&mcp_sock).unwrap();

    let server_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let state = Arc::new(RwLock::new(FdoBridgeState::default()));
    let mcp = McpCaller::new(mcp_sock.clone());
    let fdo = Arc::new(
        FdoBridgeHandle::register(server_conn, state.clone(), mcp, true)
            .await
            .unwrap(),
    );
    let stream_cfg = FdoStreamConfig {
        mcp_socket: mcp_sock,
        applications_dir: None,
        linuxd_socket: None,
    };

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let messaging = zbus::Proxy::new(
        &client,
        "org.freedesktop.ModemManager1",
        "/org/freedesktop/ModemManager1/Modem/0",
        "org.freedesktop.ModemManager1.Modem.Messaging",
    )
    .await
    .unwrap();
    let mut added_stream = messaging.receive_signal("Added").await.unwrap();

    let sms_ev = json!({
        "method": "notifications/phone.event",
        "params": {
            "kind": "sms_received",
            "data": {
                "number": "GitHub",
                "text": "Verification test message",
                "timestamp": "2026-12-10T16:55:00.000Z"
            }
        }
    })
    .to_string();
    process_mcp_event_line(&sms_ev, &state, &fdo, &stream_cfg)
        .await
        .unwrap();

    let sig = tokio::time::timeout(Duration::from_secs(3), added_stream.next())
        .await
        .expect("timed out waiting for Messaging.Added signal")
        .expect("Added signal stream closed");
    let (sms_path, received): (OwnedObjectPath, bool) = sig.body().deserialize().unwrap();
    assert!(received, "incoming SMS must emit Added(..., received=true)");
    assert!(sms_path.as_str().starts_with("/org/freedesktop/ModemManager1/SMS/"));

    let listed: Vec<OwnedObjectPath> = messaging.call("List", &()).await.unwrap();
    assert!(listed.contains(&sms_path));

    let sms = zbus::Proxy::new(
        &client,
        "org.freedesktop.ModemManager1",
        sms_path.as_str(),
        "org.freedesktop.ModemManager1.Sms",
    )
    .await
    .unwrap();
    let st: u32 = sms.get_property("State").await.unwrap();
    let pdu: u32 = sms.get_property("PduType").await.unwrap();
    let number: String = sms.get_property("Number").await.unwrap();
    let text: String = sms.get_property("Text").await.unwrap();
    let ts: String = sms.get_property("Timestamp").await.unwrap();
    assert_eq!(st, 3, "State must be MM_SMS_STATE_RECEIVED (3)");
    assert_eq!(pdu, 1, "PduType must be MM_SMS_PDU_TYPE_DELIVER (1)");
    assert_eq!(number, "GitHub");
    assert_eq!(text, "Verification test message");
    assert_eq!(ts, "2026-12-10T16:55:00.000Z");

    let _: () = messaging.call("Delete", &(sms_path.clone(),)).await.unwrap();
    let listed_after: Vec<OwnedObjectPath> = messaging.call("List", &()).await.unwrap();
    assert!(!listed_after.contains(&sms_path));
}

#[tokio::test]
async fn wifi_toggle_off_and_reconnect_reemits_access_point_added_and_state() {
    use andyd::fdo_bridge::{
        process_mcp_event_line, FdoBridgeHandle, FdoBridgeState, FdoStreamConfig, McpCaller,
        PATH_NM_ACTIVE_AP, PATH_NM_WIFI_DEV,
    };
    use std::time::Duration;
    use tokio::sync::RwLock;
    use zbus::export::ordered_stream::OrderedStreamExt;
    use zbus::zvariant::OwnedObjectPath;

    let bus = PrivateDbus::start();
    let tmp = tempfile::tempdir().unwrap();
    let mcp_sock = tmp.path().join("mcp-wifi-toggle.sock");
    let _listener = tokio::net::UnixListener::bind(&mcp_sock).unwrap();

    let server_conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let state = Arc::new(RwLock::new(FdoBridgeState::default()));
    let fdo = Arc::new(
        FdoBridgeHandle::register(server_conn, state.clone(), McpCaller::new(mcp_sock.clone()), true)
            .await
            .unwrap(),
    );
    let stream_cfg = FdoStreamConfig {
        mcp_socket: mcp_sock,
        applications_dir: None,
        linuxd_socket: None,
    };

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let wireless = zbus::Proxy::new(
        &client,
        "org.freedesktop.NetworkManager",
        PATH_NM_WIFI_DEV,
        "org.freedesktop.NetworkManager.Device.Wireless",
    )
    .await
    .unwrap();
    let mut added_stream = wireless.receive_signal("AccessPointAdded").await.unwrap();
    let mut removed_stream = wireless.receive_signal("AccessPointRemoved").await.unwrap();

    // 1. Connect to Wi-Fi -> AccessPoint/0 must be added and active
    let ev_on = json!({
        "method": "notifications/phone.event",
        "params": {
            "kind": "wifi_changed",
            "data": {
                "enabled": true,
                "connected": true,
                "ssid": "TestNet",
                "signalStrength": 82,
                "state": 70,
                "connectivity": 4
            }
        }
    })
    .to_string();
    process_mcp_event_line(&ev_on, &state, &fdo, &stream_cfg)
        .await
        .unwrap();
    let added1 = tokio::time::timeout(Duration::from_secs(3), added_stream.next())
        .await
        .expect("timed out waiting for initial AccessPointAdded")
        .unwrap();
    let p1: OwnedObjectPath = added1.body().deserialize().unwrap();
    assert_eq!(p1.as_str(), PATH_NM_ACTIVE_AP);

    // 2. Disable Wi-Fi -> AccessPoint/0 must be removed
    let ev_off = json!({
        "method": "notifications/phone.event",
        "params": {
            "kind": "wifi_changed",
            "data": {
                "enabled": false,
                "connected": false,
                "ssid": "",
                "signalStrength": 0,
                "state": 20,
                "connectivity": 1
            }
        }
    })
    .to_string();
    process_mcp_event_line(&ev_off, &state, &fdo, &stream_cfg)
        .await
        .unwrap();
    let removed = tokio::time::timeout(Duration::from_secs(3), removed_stream.next())
        .await
        .expect("timed out waiting for AccessPointRemoved")
        .unwrap();
    let pr: OwnedObjectPath = removed.body().deserialize().unwrap();
    assert_eq!(pr.as_str(), PATH_NM_ACTIVE_AP);

    // 3. Re-enable & reconnect Wi-Fi -> AccessPointAdded MUST fire again for AccessPoint/0!
    process_mcp_event_line(&ev_on, &state, &fdo, &stream_cfg)
        .await
        .unwrap();
    let added2 = tokio::time::timeout(Duration::from_secs(3), added_stream.next())
        .await
        .expect("timed out waiting for re-added AccessPointAdded after Wi-Fi toggle")
        .unwrap();
    let p2: OwnedObjectPath = added2.body().deserialize().unwrap();
    assert_eq!(p2.as_str(), PATH_NM_ACTIVE_AP);

    let ap = zbus::Proxy::new(
        &client,
        "org.freedesktop.NetworkManager",
        PATH_NM_ACTIVE_AP,
        "org.freedesktop.NetworkManager.AccessPoint",
    )
    .await
    .unwrap();
    let strength: u8 = ap.get_property("Strength").await.unwrap();
    assert_eq!(strength, 82);
}

#[test]
fn android_notification_display_clearly_identifies_app_and_android_vs_linux() {
    use andyd::fdo_bridge::{format_android_notification_display, LaunchableApp};

    let apps = vec![
        LaunchableApp {
            package_name: "com.whatsapp".into(),
            label: "WhatsApp".into(),
            icon_name: "andy-android-com.whatsapp".into(),
            launchable: true,
        },
        LaunchableApp {
            package_name: "com.facebook.orca".into(),
            label: "Messenger".into(),
            icon_name: "andy-android-com.facebook.orca".into(),
            launchable: true,
        },
    ];

    // Chat notification from an Android app: shows app label + [Android] + sender title.
    let (app, summary) =
        format_android_notification_display("com.whatsapp", "Alice", &apps);
    assert_eq!(app, "WhatsApp [Android]");
    assert_eq!(summary, "WhatsApp [Android] · Alice");

    // Summary notification whose title already equals app label: no duplicate "WhatsApp · WhatsApp".
    let (app2, summary2) =
        format_android_notification_display("com.whatsapp", "WhatsApp", &apps);
    assert_eq!(app2, "WhatsApp [Android]");
    assert_eq!(summary2, "WhatsApp [Android]");

    // Package with obscure suffix ("orca") resolves real label ("Messenger [Android]").
    let (app3, summary3) =
        format_android_notification_display("com.facebook.orca", "Bob", &apps);
    assert_eq!(app3, "Messenger [Android]");
    assert_eq!(summary3, "Messenger [Android] · Bob");

    // Headless Telecom backend notification routes to native Linux dialer (no [Android] badge).
    let (app4, summary4) = format_android_notification_display(
        "com.android.server.telecom",
        "2 missed voice calls",
        &apps,
    );
    assert_eq!(app4, "Phone");
    assert_eq!(summary4, "Phone · 2 missed voice calls");
}
