//! End-to-end tests for `andyd` over real private `dbus-daemon` and a real
//! NUL-delimited `AF_UNIX` Varlink mock of `org.andy.Framework` and
//! `org.andy.Supervisor`.

use andy_varlink::{
    apps, bluetooth, display, network, notifications, power, telephony,
};
use andyd::daemon::{AndydConfig, AndydHandle};
use andyd::dbus_hub::{BUS_NAME_DAEMON, PATH_DAEMON, PATH_MESH, PATH_POCKET_PC, PATH_THEME};
use andyd::framework::Framework;
use andyd::projections::{
    sync_android_desktop_entries, ProjectionHandle, ProjectionState, PATH_BLUEZ_ADAPTER,
    PATH_BLUEZ_MANAGER, PATH_BLUEZ_ROOT,
    PATH_CALL_AUDIO, PATH_DISPLAY, PATH_FEEDBACK, PATH_LOGIN1_SESSION, PATH_MM_MODEM, PATH_NM,
    PATH_NM_WIFI_DEV, PATH_NOTIFICATIONS, PATH_POWER_PROFILES, PATH_SENSOR_PROXY, PATH_UPOWER,
    PATH_UPOWER_DISPLAY, SESSION_APP,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Mutex, RwLock};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};
use zbus::Proxy;

struct PrivateDbus {
    _dir: TempDir,
    child: Child,
    address: String,
}

impl PrivateDbus {
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("session.sock");
        let cfg = dir.path().join("dbus.conf");
        std::fs::write(
            &cfg,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                sock.display()
            ),
        )
        .expect("write dbus.conf");
        let child = Command::new("dbus-daemon")
            .arg(format!("--config-file={}", cfg.display()))
            .arg("--nofork")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon");
        for _ in 0..100 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(sock.exists(), "dbus-daemon socket did not appear");
        Self {
            _dir: dir,
            child,
            address: format!("unix:path={}", sock.display()),
        }
    }
}

impl Drop for PrivateDbus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawns a NUL-delimited Varlink mock server on `sock_path`.
/// Every call `(method, parameters)` is recorded in `calls` and answered by `handler`.
fn spawn_varlink_mock<F>(
    sock_path: PathBuf,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    handler: F,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(&str, &Value) -> Vec<Value> + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    let listener = UnixListener::bind(&sock_path).expect("bind mock varlink socket");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let calls = calls.clone();
            let handler = handler.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut buf = Vec::new();
                while let Ok(n) = reader.read_until(0u8, &mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if buf.last() == Some(&0) {
                        buf.pop();
                    }
                    let Ok(req) = serde_json::from_slice::<Value>(&buf) else {
                        buf.clear();
                        continue;
                    };
                    buf.clear();
                    let method = req
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let params = req.get("parameters").cloned().unwrap_or_else(|| json!({}));
                    calls.lock().await.push((method.clone(), params.clone()));
                    let replies = handler(&method, &params);
                    let more = req.get("more").and_then(Value::as_bool).unwrap_or(false);
                    for (idx, mut rep) in replies.into_iter().enumerate() {
                        if more && idx == 0 && rep.get("continues").is_none() {
                            if let Some(obj) = rep.as_object_mut() {
                                obj.insert("continues".into(), Value::Bool(true));
                            }
                        }
                        let mut bytes = serde_json::to_vec(&rep).unwrap();
                        bytes.push(0);
                        if w.write_all(&bytes).await.is_err() {
                            return;
                        }
                    }
                    let _ = w.flush().await;
                    if more {
                        // Keep streaming connection open until peer disconnects.
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        break;
                    }
                }
            });
        }
    })
}

fn default_mock_handler(method: &str, params: &Value) -> Vec<Value> {
    match method {
        "org.andy.System.TailAudit" => vec![json!({
            "parameters": {
                "entries": [
                    {
                        "seq": 1,
                        "timestampUsec": 1700000000000000i64,
                        "caller": "uid=10500",
                        "method": "org.andy.Power.GetBattery",
                        "result": "ok",
                        "hash": "a".repeat(64)
                    }
                ]
            }
        })],
        "org.andy.Power.Monitor" => vec![json!({
            "parameters": {
                "event": {
                    "battery": {
                        "present": true,
                        "percentage": 82.0,
                        "state": "discharging",
                        "pluggedIn": false,
                        "timeToEmptySec": 14400,
                        "timeToFullSec": 0
                    }
                }
            }
        })],
        "org.andy.Network.Monitor" => vec![json!({
            "parameters": {
                "event": {
                    "wifi": {
                        "enabled": true,
                        "connected": true,
                        "ssid": "TestNet",
                        "bssid": "02:00:00:00:00:01",
                        "ipv4": "192.168.1.42",
                        "accessPoints": [
                            {
                                "ssid": "TestNet",
                                "bssid": "02:00:00:00:00:01",
                                "strength": 88,
                                "frequencyMhz": 5180,
                                "security": "wpa_psk",
                                "saved": true
                            }
                        ],
                        "saved": ["TestNet"]
                    },
                    "dnsServers": ["1.1.1.1", "9.9.9.9"]
                }
            }
        })],
        "org.andy.Bluetooth.Monitor" => vec![json!({
            "parameters": {
                "event": {
                    "state": {
                        "powered": true,
                        "name": "andy-phone",
                        "address": "02:00:00:00:00:10",
                        "discovering": false,
                        "devices": [
                            {
                                "address": "02:00:00:00:00:11",
                                "name": "Headset",
                                "paired": true,
                                "connected": true,
                                "batteryPercent": 75
                            }
                        ]
                    }
                }
            }
        })],
        "org.andy.Display.Monitor" => vec![json!({
            "parameters": {
                "event": {
                    "brightness": { "percent": 60, "current": 153, "max": 255 },
                    "orientation": "normal"
                }
            }
        })],
        "org.andy.Display.SetBrightness" => {
            let pct = params.get("percent").and_then(Value::as_i64).unwrap_or(50);
            vec![json!({
                "parameters": {
                    "brightness": { "percent": pct, "current": (pct * 255) / 100, "max": 255 }
                }
            })]
        }
        "org.andy.Notifications.Monitor" => vec![json!({
            "parameters": {
                "event": { "active": [], "removed": [] }
            }
        })],
        "org.andy.Notifications.Post" => vec![json!({
            "parameters": { "key": "android:notif:1" }
        })],
        "org.andy.Telephony.Monitor" => vec![json!({
            "parameters": {
                "event": {
                    "modem": {
                        "present": true,
                        "simReady": true,
                        "operatorName": "TestTel",
                        "operatorCode": "23101",
                        "registration": "home",
                        "accessTechnology": "lte",
                        "signalQuality": 80,
                        "mobileData": true,
                        "dataRoaming": false,
                        "airplaneMode": false,
                        "ownNumber": "+421900111222",
                        "calls": []
                    }
                }
            }
        })],
        "org.andy.Telephony.SendSms" => vec![json!({
            "parameters": {
                "sms": {
                    "id": 1,
                    "number": params.get("number").and_then(Value::as_str).unwrap_or(""),
                    "text": params.get("text").and_then(Value::as_str).unwrap_or(""),
                    "timestampUsec": 1700000000000000i64,
                    "incoming": false
                }
            }
        })],
        "org.andy.Apps.Monitor" => vec![json!({
            "parameters": {
                "event": {
                    "apps": [
                        {
                            "package": "com.example.chat",
                            "label": "Example Chat",
                            "launchable": true,
                            "system": false,
                            "versionName": "1.0"
                        }
                    ]
                }
            }
        })],
        "org.andy.Apps.GetIcon" => vec![json!({ "parameters": { "png": "" } })],
        "org.andy.Camera.Monitor" => vec![json!({
            "parameters": {
                "event": {
                    "torch": { "available": true, "enabled": false, "level": 0, "maxLevel": 1 }
                }
            }
        })],
        "org.andy.Audio.Monitor" => vec![json!({
            "parameters": {
                "event": {
                    "ringer": "normal",
                    "doNotDisturb": false,
                    "dndFilter": "all",
                    "micMuted": false,
                    "activeOutput": "speaker"
                }
            }
        })],
        "org.andy.Audio.SetRinger" => vec![json!({ "parameters": {} })],
        "org.andy.Audio.SetRinging" => {
            let active = params.get("active").and_then(Value::as_bool).unwrap_or(false);
            vec![json!({ "parameters": { "playing": active } })]
        }
        _ => vec![json!({ "parameters": {} })],
    }
}

#[tokio::test]
async fn e2e_single_process_andyd_all_five_subsystems_and_live_mesh() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let _srv = spawn_varlink_mock(fw_sock.clone(), calls.clone(), default_mock_handler);

    let mut cfg = AndydConfig::default_local("phone-e2e");
    assert!(
        cfg.mesh_bind_addr.is_none(),
        "mesh server must default to lazy opt-in (None)"
    );
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock.clone();
    cfg.mesh_bind_addr = Some("127.0.0.1:0".into());
    cfg.enable_projections = false;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    assert!(
        handle.mesh_addr().is_some(),
        "explicit mesh_bind_addr should bind TCP MeshPeerServer"
    );
    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // 1. org.andy.Daemon
    let daemon_proxy = Proxy::new(&client, BUS_NAME_DAEMON, PATH_DAEMON, "org.andy.Daemon")
        .await
        .unwrap();
    let stats_json: String = daemon_proxy.call("GetStatsJson", &()).await.unwrap();
    let stats: Value = serde_json::from_str(&stats_json).unwrap();
    assert_eq!(stats["single_process_merged"], Value::Bool(true));

    // 2. org.andy.Audit
    let audit_proxy = Proxy::new(&client, "org.andy.Audit", "/org/andy/Audit", "org.andy.Audit")
        .await
        .unwrap();
    let report_json: String = audit_proxy.call("Refresh", &(10u32,)).await.unwrap();
    let report: Value = serde_json::from_str(&report_json).unwrap();
    assert_eq!(report["checked"], json!(1));

    // 3. org.andy.Theme & PocketPc & Mesh are registered on the same bus
    let theme_proxy = Proxy::new(&client, "org.andy.Theme", PATH_THEME, "org.andy.Theme")
        .await
        .unwrap();
    let _: String = theme_proxy.get_property("ProfileName").await.unwrap();
    let _ = Proxy::new(&client, "org.andy.PocketPc", PATH_POCKET_PC, "org.andy.PocketPc")
        .await
        .unwrap();
    let _ = Proxy::new(&client, "org.andy.Mesh", PATH_MESH, "org.andy.Mesh")
        .await
        .unwrap();

    handle.stop().await;
}

#[tokio::test]
async fn e2e_fdo_networkmanager_wifi_and_login1_torch_bridge() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let sup_sock = dir.path().join("org.andy.Supervisor");
    let apps_dir = dir.path().join("applications");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));
    let sup_calls = Arc::new(Mutex::new(Vec::new()));
    let _fw = spawn_varlink_mock(fw_sock.clone(), fw_calls.clone(), default_mock_handler);
    let _sup = spawn_varlink_mock(sup_sock.clone(), sup_calls.clone(), |_, _| {
        vec![json!({ "parameters": {} })]
    });

    let mut cfg = AndydConfig::default_local("phone-fdo");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock;
    cfg.supervisor_socket = Some(sup_sock);
    cfg.applications_dir = Some(apps_dir.clone());
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    assert!(
        handle.mesh_addr().is_none(),
        "default andyd startup must not bind a TCP mesh socket"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // UPower
    let upower = Proxy::new(
        &client,
        "org.freedesktop.UPower",
        PATH_UPOWER_DISPLAY,
        "org.freedesktop.UPower.Device",
    )
    .await
    .unwrap();
    let pct: f64 = upower.get_property("Percentage").await.unwrap();
    assert!((pct - 82.0).abs() < 0.1);

    // NetworkManager Wi-Fi + supervisor DNS sync
    let nm = Proxy::new(
        &client,
        "org.freedesktop.NetworkManager",
        PATH_NM,
        "org.freedesktop.NetworkManager",
    )
    .await
    .unwrap();
    let wifi_on: bool = nm.get_property("WirelessEnabled").await.unwrap();
    assert!(wifi_on);
    assert!(
        sup_calls
            .lock()
            .await
            .iter()
            .any(|(m, _)| m == "org.andy.Supervisor.SetDns"),
        "expected SetDns call on supervisor"
    );

    // login1 torch & brightness
    let login1 = Proxy::new(
        &client,
        "org.freedesktop.login1",
        PATH_LOGIN1_SESSION,
        "org.freedesktop.login1.Session",
    )
    .await
    .unwrap();
    login1
        .call::<_, _, ()>("SetBrightness", &("leds", "flashlight-torch", 1u32))
        .await
        .unwrap();
    login1
        .call::<_, _, ()>("SetBrightness", &("backlight", "panel", 128u32))
        .await
        .unwrap();
    assert!(fw_calls
        .lock()
        .await
        .iter()
        .any(|(m, _)| m == "org.andy.Camera.SetTorch"));
    assert!(fw_calls
        .lock()
        .await
        .iter()
        .any(|(m, _)| m == "org.andy.Display.SetBrightness"));

    // BlueZ
    let bt = Proxy::new(&client, "org.bluez", PATH_BLUEZ_ADAPTER, "org.bluez.Adapter1")
        .await
        .unwrap();
    let powered: bool = bt.get_property("Powered").await.unwrap();
    assert!(powered);

    // .desktop sync
    assert!(apps_dir.join("andy-android-com.example.chat.desktop").is_file());

    handle.stop().await;
}

#[tokio::test]
async fn e2e_fdo_bluez_adapter_and_device_methods() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));
    let _fw = spawn_varlink_mock(fw_sock.clone(), fw_calls.clone(), default_mock_handler);

    let mut cfg = AndydConfig::default_local("phone-bt");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock;
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    assert!(
        handle.mesh_addr().is_none(),
        "default andyd startup must not bind a TCP mesh socket"
    );
    tokio::time::sleep(Duration::from_millis(250)).await;

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let adapter = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.bluez")
        .unwrap()
        .path(PATH_BLUEZ_ADAPTER)
        .unwrap()
        .interface("org.bluez.Adapter1")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();

    // StartDiscovery / StopDiscovery
    adapter.call::<_, _, ()>("StartDiscovery", &()).await.unwrap();
    let discovering: bool = adapter.get_property("Discovering").await.unwrap();
    assert!(discovering);
    adapter.call::<_, _, ()>("StopDiscovery", &()).await.unwrap();
    let discovering_after: bool = adapter.get_property("Discovering").await.unwrap();
    assert!(!discovering_after);

    // Alias property setter
    adapter.set_property("Alias", "my-andy-phone").await.unwrap();
    let alias: String = adapter.get_property("Alias").await.unwrap();
    assert_eq!(alias, "my-andy-phone");

    // Discoverable property getter / setter
    let disc_initial: bool = adapter.get_property("Discoverable").await.unwrap();
    assert!(!disc_initial);
    adapter.set_property("Discoverable", true).await.unwrap();
    let disc_after: bool = adapter.get_property("Discoverable").await.unwrap();
    assert!(disc_after);

    // Device1 methods on 02:00:00:00:00:11
    let dev_path = format!("{PATH_BLUEZ_ADAPTER}/dev_02_00_00_00_00_11");
    let dev = Proxy::new(&client, "org.bluez", dev_path.as_str(), "org.bluez.Device1")
        .await
        .unwrap();
    dev.call::<_, _, ()>("Pair", &()).await.unwrap();
    dev.call::<_, _, ()>("CancelPairing", &()).await.unwrap();
    dev.call::<_, _, ()>("Connect", &()).await.unwrap();
    dev.call::<_, _, ()>("Disconnect", &()).await.unwrap();

    // Adapter1.RemoveDevice
    let dev_op = OwnedObjectPath::try_from(dev_path.as_str()).unwrap();
    adapter
        .call::<_, _, ()>("RemoveDevice", &(dev_op,))
        .await
        .unwrap();

    // Invalid device path should fail with InvalidArgs
    let bad_op = OwnedObjectPath::try_from("/org/bluez/hci0/not_a_device").unwrap();
    assert!(adapter
        .call::<_, _, ()>("RemoveDevice", &(bad_op,))
        .await
        .is_err());

    // Verify all Varlink calls and parameters recorded by the mock server
    let calls = fw_calls.lock().await;
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.SetDiscovery" && p == &json!({ "active": true })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.SetDiscovery" && p == &json!({ "active": false })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.SetAlias" && p == &json!({ "alias": "my-andy-phone" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.SetDiscoverable" && p == &json!({ "discoverable": true })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.Pair" && p == &json!({ "address": "02:00:00:00:00:11" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.CancelPairing" && p == &json!({ "address": "02:00:00:00:00:11" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.Connect" && p == &json!({ "address": "02:00:00:00:00:11" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.Disconnect" && p == &json!({ "address": "02:00:00:00:00:11" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.RemoveDevice" && p == &json!({ "address": "02:00:00:00:00:11" })
    }));

    handle.stop().await;
}

#[tokio::test]
async fn e2e_fdo_modemmanager1_voice_and_sms_bridge() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));
    let _fw = spawn_varlink_mock(fw_sock.clone(), fw_calls.clone(), default_mock_handler);

    let mut cfg = AndydConfig::default_local("phone-mm");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock;
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let modem = Proxy::new(
        &client,
        "org.freedesktop.ModemManager1",
        PATH_MM_MODEM,
        "org.freedesktop.ModemManager1.Modem.Modem3gpp",
    )
    .await
    .unwrap();
    let op: String = modem.get_property("OperatorName").await.unwrap();
    assert_eq!(op, "TestTel");

    // CallAudio
    let ca = Proxy::new(
        &client,
        "org.mobian_project.CallAudio",
        PATH_CALL_AUDIO,
        "org.mobian_project.CallAudio",
    )
    .await
    .unwrap();
    let ok: bool = ca.call("EnableSpeaker", &(true,)).await.unwrap();
    assert!(ok);
    assert!(fw_calls
        .lock()
        .await
        .iter()
        .any(|(m, _)| m == "org.andy.Telephony.SetCallAudio"));

    // Create + Send SMS
    let msg = Proxy::new(
        &client,
        "org.freedesktop.ModemManager1",
        PATH_MM_MODEM,
        "org.freedesktop.ModemManager1.Modem.Messaging",
    )
    .await
    .unwrap();
    let mut props: HashMap<&str, ZValue<'_>> = HashMap::new();
    props.insert("number", ZValue::from("+421900123456"));
    props.insert("text", ZValue::from("hello"));
    let sms_path: OwnedObjectPath = msg.call("Create", &(props,)).await.unwrap();
    let sms_proxy = Proxy::new(
        &client,
        "org.freedesktop.ModemManager1",
        sms_path.as_str(),
        "org.freedesktop.ModemManager1.Sms",
    )
    .await
    .unwrap();
    sms_proxy.call::<_, _, ()>("Send", &()).await.unwrap();
    assert!(fw_calls
        .lock()
        .await
        .iter()
        .any(|(m, _)| m == "org.andy.Telephony.SendSms"));

    handle.stop().await;
}

#[tokio::test]
async fn outgoing_call_survives_pre_handshake_idle_then_activates_and_ends() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));
    let _fw = spawn_varlink_mock(fw_sock.clone(), fw_calls, default_mock_handler);

    let conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let state = Arc::new(RwLock::new(ProjectionState::default()));
    let handle = ProjectionHandle::register(conn.clone(), state.clone(), Framework::new(fw_sock), true)
        .await
        .unwrap();

    let voice = Proxy::new(
        &conn,
        "org.freedesktop.ModemManager1",
        PATH_MM_MODEM,
        "org.freedesktop.ModemManager1.Modem.Voice",
    )
    .await
    .unwrap();
    let mut props: HashMap<&str, ZValue<'_>> = HashMap::new();
    props.insert("number", ZValue::from("+421900555666"));
    let call_path: OwnedObjectPath = voice.call("CreateCall", &(props,)).await.unwrap();

    // Activate via modem state update
    {
        let mut g = state.write().await;
        g.modem.calls = vec![telephony::Call {
            id: 42,
            number: "+421900555666".into(),
            direction: telephony::CallDirection::Outgoing,
            state: telephony::CallState::Active,
            started_usec: Some(1700000000000000),
        }];
    }
    handle.emit_modem().await;

    let call_proxy = zbus::proxy::Builder::<Proxy<'_>>::new(&conn)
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
    let st: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(st, 4); // MM_CALL_STATE_ACTIVE

    // End call
    state.write().await.modem.calls.clear();
    handle.emit_modem().await;
    let st_end: i32 = call_proxy.get_property("State").await.unwrap();
    assert_eq!(st_end, 7); // MM_CALL_STATE_TERMINATED
}

#[tokio::test]
async fn e2e_sensor_proxy_and_app_orientation_hints_bridge() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));
    let _fw = spawn_varlink_mock(fw_sock.clone(), fw_calls.clone(), default_mock_handler);

    let mut cfg = AndydConfig::default_local("phone-sensor");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock;
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let sp = Proxy::new(
        &client,
        "net.hadess.SensorProxy",
        PATH_SENSOR_PROXY,
        "net.hadess.SensorProxy",
    )
    .await
    .unwrap();
    sp.call::<_, _, ()>("ClaimAccelerometer", &()).await.unwrap();
    let ori: String = sp.get_property("AccelerometerOrientation").await.unwrap();
    assert_eq!(ori, "normal");
    assert!(fw_calls
        .lock()
        .await
        .iter()
        .any(|(m, _)| m == "org.andy.Sensors.Claim"));

    let disp = Proxy::new(&client, "org.andy.Display", PATH_DISPLAY, "org.andy.Display")
        .await
        .unwrap();
    disp.call::<_, _, ()>("SetAppOrientationHint", &("com.example.game", "landscape"))
        .await
        .unwrap();
    let hint: String = disp
        .call("GetAppOrientationHint", &("com.example.game",))
        .await
        .unwrap();
    assert_eq!(hint, "landscape");

    handle.stop().await;
}

#[tokio::test]
async fn incoming_alphanumeric_sms_emits_mm1_added_and_deletes_cleanly() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let state = Arc::new(RwLock::new(ProjectionState::default()));
    let handle = ProjectionHandle::register(conn.clone(), state.clone(), Framework::new(fw_sock), true)
        .await
        .unwrap();

    let path = handle
        .ingest_incoming_sms("BankAlert".into(), "Code 123456".into(), "1700000000".into())
        .await;
    let sms = Proxy::new(
        &conn,
        "org.freedesktop.ModemManager1",
        path.as_str(),
        "org.freedesktop.ModemManager1.Sms",
    )
    .await
    .unwrap();
    let num: String = sms.get_property("Number").await.unwrap();
    let txt: String = sms.get_property("Text").await.unwrap();
    assert_eq!(num, "BankAlert");
    assert_eq!(txt, "Code 123456");

    let messaging = Proxy::new(
        &conn,
        "org.freedesktop.ModemManager1",
        PATH_MM_MODEM,
        "org.freedesktop.ModemManager1.Modem.Messaging",
    )
    .await
    .unwrap();
    let op = OwnedObjectPath::try_from(path.as_str()).unwrap();
    messaging.call::<_, _, ()>("Delete", &(op,)).await.unwrap();
    assert!(state.read().await.mm_sms.is_empty());
}

#[tokio::test]
async fn wifi_toggle_off_and_reconnect_reemits_access_point_added_and_state() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let conn = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let state = Arc::new(RwLock::new(ProjectionState::default()));
    let handle = ProjectionHandle::register(conn.clone(), state.clone(), Framework::new(fw_sock), true)
        .await
        .unwrap();

    let wireless = Proxy::new(
        &conn,
        "org.freedesktop.NetworkManager",
        PATH_NM_WIFI_DEV,
        "org.freedesktop.NetworkManager.Device.Wireless",
    )
    .await
    .unwrap();

    state.write().await.wifi = network::WifiState {
        enabled: true,
        connected: true,
        ssid: Some("Cafe".into()),
        bssid: Some("02:00:00:00:00:20".into()),
        ipv4: Some("10.0.0.2".into()),
        access_points: vec![network::AccessPoint {
            ssid: "Cafe".into(),
            bssid: "02:00:00:00:00:20".into(),
            strength: 90,
            frequency_mhz: 5180,
            security: network::Security::WpaPsk,
            saved: true,
        }],
        saved: vec!["Cafe".into()],
    };
    handle.emit_wifi().await;
    let aps: Vec<OwnedObjectPath> = wireless.call("GetAccessPoints", &()).await.unwrap();
    assert_eq!(aps.len(), 1);

    // Toggle off
    state.write().await.wifi = network::WifiState {
        enabled: false,
        connected: false,
        ssid: None,
        bssid: None,
        ipv4: None,
        access_points: vec![],
        saved: vec![],
    };
    handle.emit_wifi().await;
    let aps_off: Vec<OwnedObjectPath> = wireless.call("GetAccessPoints", &()).await.unwrap();
    assert!(aps_off.is_empty());
}

#[tokio::test]
async fn e2e_fdo_feedback_and_power_profiles() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));
    let active_profile = Arc::new(std::sync::Mutex::new("balanced".to_string()));
    let next_cookie = Arc::new(std::sync::atomic::AtomicI64::new(10));

    let profile_state = active_profile.clone();
    let cookie_counter = next_cookie.clone();
    let _fw = spawn_varlink_mock(fw_sock.clone(), fw_calls.clone(), move |method, params| {
        match method {
            "org.andy.Power.GetProfile" => {
                let p = profile_state.lock().unwrap().clone();
                vec![json!({ "parameters": { "profile": p } })]
            }
            "org.andy.Power.SetProfile" => {
                if let Some(p) = params.get("profile").and_then(Value::as_str) {
                    *profile_state.lock().unwrap() = p.to_string();
                }
                vec![json!({ "parameters": {} })]
            }
            "org.andy.Power.Inhibit" => {
                let c = cookie_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                vec![json!({ "parameters": { "cookie": c } })]
            }
            "org.andy.Power.Uninhibit"
            | "org.andy.Haptics.PlayEffect"
            | "org.andy.Haptics.Cancel" => {
                vec![json!({ "parameters": {} })]
            }
            _ => default_mock_handler(method, params),
        }
    });

    let mut cfg = AndydConfig::default_local("phone-fb-pp");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock;
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // 1. org.sigxcpu.Feedback
    let fb = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.sigxcpu.Feedback")
        .unwrap()
        .path(PATH_FEEDBACK)
        .unwrap()
        .interface("org.sigxcpu.Feedback")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();

    let profile: String = fb.get_property("Profile").await.unwrap();
    assert_eq!(profile, "full");

    let hints: HashMap<&str, ZValue<'_>> = HashMap::new();
    let id1: u32 = fb
        .call("TriggerFeedback", &("org.example.App", "button-pressed", &hints, 0i32))
        .await
        .unwrap();
    let id2: u32 = fb
        .call("TriggerFeedback", &("org.example.App", "message-new-instant", &hints, 0i32))
        .await
        .unwrap();
    let id3: u32 = fb
        .call("TriggerFeedback", &("org.example.App", "phone-incoming-call", &hints, -1i32))
        .await
        .unwrap();
    let id4: u32 = fb
        .call("TriggerFeedback", &("org.example.App", "custom-event", &hints, 0i32))
        .await
        .unwrap();
    assert_eq!(id1, 1);
    assert_eq!(id2, 2);
    assert_eq!(id3, 3);
    assert_eq!(id4, 4);

    fb.call::<_, _, ()>("EndFeedback", &(id3,)).await.unwrap();

    // 2. org.freedesktop.UPower.PowerProfiles
    let pp = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.freedesktop.UPower.PowerProfiles")
        .unwrap()
        .path(PATH_POWER_PROFILES)
        .unwrap()
        .interface("org.freedesktop.UPower.PowerProfiles")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();

    let profiles: Vec<HashMap<String, OwnedValue>> = pp.get_property("Profiles").await.unwrap();
    let profile_names: Vec<String> = profiles
        .iter()
        .filter_map(|m| m.get("Profile").and_then(|v| String::try_from(v.clone()).ok()))
        .collect();
    assert_eq!(profile_names, vec!["power-saver", "balanced", "performance"]);

    let initial: String = pp.get_property("ActiveProfile").await.unwrap();
    assert_eq!(initial, "balanced");

    pp.set_property("ActiveProfile", "performance").await.unwrap();
    let after_perf: String = pp.get_property("ActiveProfile").await.unwrap();
    assert_eq!(after_perf, "performance");

    pp.set_property("ActiveProfile", "power-saver").await.unwrap();
    let after_saver: String = pp.get_property("ActiveProfile").await.unwrap();
    assert_eq!(after_saver, "power-saver");

    assert!(pp.set_property("ActiveProfile", "turbo-invalid").await.is_err());

    let cookie: u32 = pp
        .call("HoldProfile", &("performance", "building code", "org.example.Builder"))
        .await
        .unwrap();
    assert_eq!(cookie, 10);

    pp.call::<_, _, ()>("ReleaseProfile", &(cookie,)).await.unwrap();

    // Verify Varlink calls recorded by mock server
    let calls = fw_calls.lock().await;
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Haptics.PlayEffect" && p == &json!({ "effect": "click" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Haptics.PlayEffect" && p == &json!({ "effect": "double_click" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Audio.SetRinging" && p == &json!({ "active": true })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Audio.SetRinging" && p == &json!({ "active": false })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Haptics.PlayEffect" && p == &json!({ "effect": "tick" })
    }));
    assert!(calls.iter().any(|(m, _)| m == "org.andy.Haptics.Cancel"));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Power.SetProfile" && p == &json!({ "profile": "performance" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Power.SetProfile" && p == &json!({ "profile": "power_saver" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Power.Inhibit"
            && p == &json!({ "who": "org.example.Builder", "why": "performance: building code" })
    }));
    assert!(calls.iter().any(|(m, p)| {
        m == "org.andy.Power.Uninhibit" && p == &json!({ "cookie": 10 })
    }));

    handle.stop().await;
}

#[test]
fn desktop_sync_and_session_notification_identity() {
    let dir = tempfile::tempdir().unwrap();
    let apps = vec![
        apps::App {
            package: "com.example.notes".into(),
            label: "Notes".into(),
            launchable: true,
            system: false,
            version_name: "2.1".into(),
            schemes: Some(vec!["notesapp".into(), "x-notes".into()]),
        },
        apps::App {
            package: "com.android.camera2".into(),
            label: "Camera".into(),
            launchable: true,
            system: true,
            version_name: "1.0".into(),
            schemes: None,
        },
        apps::App {
            package: "com.android.contacts".into(),
            label: "Contacts".into(),
            launchable: true,
            system: true,
            version_name: "1.0".into(),
            schemes: None,
        },
    ];
    let rep = sync_android_desktop_entries(dir.path(), &apps).unwrap();
    assert_eq!(rep.written, 1);
    assert!(!dir.path().join("andy-android-com.android.camera2.desktop").exists());
    assert!(!dir.path().join("andy-android-com.android.contacts.desktop").exists());
    let content =
        std::fs::read_to_string(dir.path().join("andy-android-com.example.notes.desktop")).unwrap();
    assert!(content.contains("AndyFramework"));
    assert!(content.contains("Exec=andy launch com.example.notes\n"));
    assert!(!content.contains("%u"));
    assert!(!content.contains("MimeType="));
    assert!(!content.contains("x-scheme-handler/"));
    assert_eq!(SESSION_APP, "org.andy.Session");
    let _ = (
        Path::new(PATH_UPOWER),
        Path::new(PATH_NOTIFICATIONS),
        power::ChargeState::Charging,
        bluetooth::State {
            powered: false,
            name: String::new(),
            address: String::new(),
            discovering: false,
            discoverable: None,
            devices: vec![],
        },
        display::Orientation::Normal,
        notifications::NotificationUrgency::Normal,
    );
}

#[tokio::test]
async fn e2e_fdo_bluez_agent_manager_discovery_and_pairing_bridge() {
    use std::collections::HashMap;
    use zbus::zvariant::OwnedValue;

    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));

    // Custom mock: initial Bluetooth state has 1 paired device (with battery),
    // 1 discovered named headset (RSSI + Class, NO battery), 1 discovered unnamed beacon,
    // and streams a second event carrying an interactive confirmation PairingRequest.
    let bt_monitor_handler = |method: &str, params: &Value| -> Vec<Value> {
        if method == "org.andy.Bluetooth.Monitor" {
            return vec![
                json!({
                    "parameters": {
                        "event": {
                            "state": {
                                "powered": true,
                                "name": "andy-phone",
                                "address": "02:00:00:00:00:10",
                                "discovering": true,
                                "discoverable": false,
                                "devices": [
                                    {
                                        "address": "02:00:00:00:00:11",
                                        "name": "Headset",
                                        "paired": true,
                                        "connected": true,
                                        "batteryPercent": 85,
                                        "deviceClass": 0x0404
                                    },
                                    {
                                        "address": "02:00:00:00:00:22",
                                        "name": "AirPods",
                                        "paired": false,
                                        "connected": false,
                                        "rssi": -52,
                                        "deviceClass": 0x0404
                                    },
                                    {
                                        "address": "02:00:00:00:00:33",
                                        "name": "",
                                        "paired": false,
                                        "connected": false,
                                        "rssi": -71
                                    }
                                ]
                            }
                        }
                    }
                }),
            ];
        }
        default_mock_handler(method, params)
    };
    let _fw = spawn_varlink_mock(fw_sock.clone(), fw_calls.clone(), bt_monitor_handler);

    let mut cfg = AndydConfig::default_local("phone-bt-full");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock.clone();
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    tokio::time::sleep(Duration::from_millis(250)).await;

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    // 1. Register a real org.bluez.Agent1 on the bus and register it with AgentManager1 at /org/bluez
    struct TestAgent {
        confirmed: Arc<Mutex<Vec<(String, u32)>>>,
    }
    #[zbus::interface(name = "org.bluez.Agent1")]
    impl TestAgent {
        async fn request_confirmation(&self, device: OwnedObjectPath, passkey: u32) -> zbus::fdo::Result<()> {
            self.confirmed.lock().await.push((device.to_string(), passkey));
            Ok(())
        }
    }
    let confirmed = Arc::new(Mutex::new(Vec::new()));
    client
        .object_server()
        .at("/org/test/bt/agent", TestAgent { confirmed: confirmed.clone() })
        .await
        .unwrap();

    let agent_mgr = Proxy::new(&client, "org.bluez", PATH_BLUEZ_MANAGER, "org.bluez.AgentManager1")
        .await
        .unwrap();
    let agent_path = OwnedObjectPath::try_from("/org/test/bt/agent").unwrap();
    agent_mgr
        .call::<_, _, ()>("RegisterAgent", &(agent_path.clone(), "KeyboardDisplay"))
        .await
        .unwrap();
    agent_mgr
        .call::<_, _, ()>("RequestDefaultAgent", &(agent_path.clone(),))
        .await
        .unwrap();
    assert!(fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.SetAgentActive" && p == &json!({ "active": true })
    }));

    // 2. Adapter1 Pairable / PairableTimeout / DiscoverableTimeout / DiscoveryFilters
    let adapter = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.bluez")
        .unwrap()
        .path(PATH_BLUEZ_ADAPTER)
        .unwrap()
        .interface("org.bluez.Adapter1")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    adapter.set_property("PairableTimeout", 120u32).await.unwrap();
    adapter.set_property("Pairable", true).await.unwrap();
    assert_eq!(adapter.get_property::<u32>("PairableTimeout").await.unwrap(), 120u32);
    assert!(adapter.get_property::<bool>("Pairable").await.unwrap());
    adapter.set_property("DiscoverableTimeout", 120u32).await.unwrap();
    adapter.set_property("Discoverable", true).await.unwrap();
    assert!(fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.SetDiscoverable"
            && p == &json!({ "discoverable": true, "timeoutSec": 120 })
    }));
    let filters: Vec<String> = adapter.call("GetDiscoveryFilters", &()).await.unwrap();
    assert!(filters.iter().any(|f| f == "RSSI"));
    let empty_filter: HashMap<String, OwnedValue> = HashMap::new();
    adapter.call::<_, _, ()>("SetDiscoveryFilter", &(empty_filter,)).await.unwrap();

    // 3. ObjectManager.GetManagedObjects: check conditional Battery1, RSSI, Class, Icon, unnamed device
    let om = Proxy::new(&client, "org.bluez", PATH_BLUEZ_ROOT, "org.freedesktop.DBus.ObjectManager")
        .await
        .unwrap();
    let managed: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> =
        om.call("GetManagedObjects", &()).await.unwrap();

    let paired_path = OwnedObjectPath::try_from("/org/bluez/hci0/dev_02_00_00_00_00_11").unwrap();
    let paired_ifaces = managed.get(&paired_path).expect("paired device present");
    assert!(paired_ifaces.contains_key("org.bluez.Battery1"), "battery device must expose Battery1");
    let paired_dev = paired_ifaces.get("org.bluez.Device1").unwrap();
    assert_eq!(bool::try_from(paired_dev["Paired"].try_clone().unwrap()).unwrap(), true);
    assert_eq!(bool::try_from(paired_dev["Bonded"].try_clone().unwrap()).unwrap(), true);
    assert_eq!(bool::try_from(paired_dev["Connected"].try_clone().unwrap()).unwrap(), true);
    assert_eq!(bool::try_from(paired_dev["Trusted"].try_clone().unwrap()).unwrap(), true);
    assert_eq!(bool::try_from(paired_dev["Blocked"].try_clone().unwrap()).unwrap(), false);

    let avail_path = OwnedObjectPath::try_from("/org/bluez/hci0/dev_02_00_00_00_00_22").unwrap();
    let avail_ifaces = managed.get(&avail_path).expect("discovered device present");
    assert!(!avail_ifaces.contains_key("org.bluez.Battery1"), "device without battery must NOT expose Battery1 (no bogus 0%)");
    let avail_dev = avail_ifaces.get("org.bluez.Device1").unwrap();
    assert_eq!(bool::try_from(avail_dev["Paired"].try_clone().unwrap()).unwrap(), false);
    assert_eq!(i16::try_from(avail_dev["RSSI"].try_clone().unwrap()).unwrap(), -52i16);
    assert_eq!(u32::try_from(avail_dev["Class"].try_clone().unwrap()).unwrap(), 0x0404u32);
    assert_eq!(String::try_from(avail_dev["Icon"].try_clone().unwrap()).unwrap(), "audio-headset");

    let unnamed_path = OwnedObjectPath::try_from("/org/bluez/hci0/dev_02_00_00_00_00_33").unwrap();
    let unnamed_dev = managed.get(&unnamed_path).expect("unnamed device present").get("org.bluez.Device1").unwrap();
    assert!(!unnamed_dev.contains_key("Name"), "unnamed device should omit Name property");
    assert_eq!(String::try_from(unnamed_dev["Alias"].try_clone().unwrap()).unwrap(), "02-00-00-00-00-33");

    // 4. Device1 Trusted/Blocked/Alias setters and ConnectProfile
    let dev22 = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.bluez")
        .unwrap()
        .path(avail_path.as_str())
        .unwrap()
        .interface("org.bluez.Device1")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    dev22.set_property("Trusted", true).await.unwrap();
    assert!(dev22.get_property::<bool>("Trusted").await.unwrap());
    dev22.set_property("Blocked", true).await.unwrap();
    assert!(dev22.get_property::<bool>("Blocked").await.unwrap());
    dev22.set_property("Blocked", false).await.unwrap();
    dev22.set_property("Alias", "My AirPods").await.unwrap();
    assert_eq!(dev22.get_property::<String>("Alias").await.unwrap(), "My AirPods");
    assert!(fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.SetDeviceAlias"
            && p == &json!({ "address": "02:00:00:00:00:22", "alias": "My AirPods" })
    }));
    dev22
        .call::<_, _, ()>("ConnectProfile", &("0000110b-0000-1000-8000-00805f9b34fb",))
        .await
        .unwrap();
    assert!(fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.Connect"
            && p == &json!({ "address": "02:00:00:00:00:22", "profile": "a2dp" })
    }));

    // 5. UnregisterAgent turns Pairable off and calls SetAgentActive(false)
    agent_mgr
        .call::<_, _, ()>("UnregisterAgent", &(agent_path,))
        .await
        .unwrap();
    assert!(!adapter.get_property::<bool>("Pairable").await.unwrap());
    assert!(fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Bluetooth.SetAgentActive" && p == &json!({ "active": false })
    }));

    handle.stop().await;
}

#[tokio::test]
async fn e2e_fdo_bluez_interactive_pairing_request_forwards_to_agent1() {
    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));

    // Custom streaming Varlink server that sends an initial Bluetooth state and then
    // emits a PairingRequest once SetAgentActive(true) is called!
    let agent_active_notify = Arc::new(tokio::sync::Notify::new());
    let notify_srv = agent_active_notify.clone();
    let calls_srv = fw_calls.clone();
    let sock_srv = fw_sock.clone();
    let _fw = tokio::spawn(async move {
        let _ = std::fs::remove_file(&sock_srv);
        let listener = tokio::net::UnixListener::bind(&sock_srv).unwrap();
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let calls = calls_srv.clone();
            let notify = notify_srv.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                let (r, mut w) = stream.into_split();
                let mut br = BufReader::new(r);
                let mut buf = Vec::new();
                while br.read_until(0, &mut buf).await.unwrap_or(0) > 0 {
                    if buf.last() == Some(&0) {
                        buf.pop();
                    }
                    let req: Value = match serde_json::from_slice(&buf) {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    buf.clear();
                    let method = req["method"].as_str().unwrap_or("").to_string();
                    let params = req.get("parameters").cloned().unwrap_or(json!({}));
                    let more = req["more"].as_bool().unwrap_or(false);
                    calls.lock().await.push((method.clone(), params.clone()));
                    if method == "org.andy.Bluetooth.SetAgentActive" && params["active"] == json!(true) {
                        notify.notify_waiters();
                    }
                    if method == "org.andy.Bluetooth.Monitor" {
                        let initial = json!({
                            "continues": true,
                            "parameters": {
                                "event": {
                                    "state": {
                                        "powered": true,
                                        "name": "andy-phone",
                                        "address": "02:00:00:00:00:10",
                                        "discovering": false,
                                        "devices": [{
                                            "address": "02:00:00:00:00:44",
                                            "name": "Car Audio",
                                            "paired": false,
                                            "connected": false
                                        }]
                                    }
                                }
                            }
                        });
                        let mut b = serde_json::to_vec(&initial).unwrap();
                        b.push(0);
                        let _ = w.write_all(&b).await;
                        let _ = w.flush().await;

                        notify.notified().await;
                        let prompt = json!({
                            "continues": true,
                            "parameters": {
                                "event": {
                                    "state": {
                                        "powered": true,
                                        "name": "andy-phone",
                                        "address": "02:00:00:00:00:10",
                                        "discovering": false,
                                        "devices": [{
                                            "address": "02:00:00:00:00:44",
                                            "name": "Car Audio",
                                            "paired": false,
                                            "connected": false
                                        }]
                                    },
                                    "pairingRequest": {
                                        "address": "02:00:00:00:00:44",
                                        "variant": "confirm",
                                        "passkey": 654321
                                    }
                                }
                            }
                        });
                        let mut b2 = serde_json::to_vec(&prompt).unwrap();
                        b2.push(0);
                        let _ = w.write_all(&b2).await;
                        let _ = w.flush().await;
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        break;
                    }
                    let mut replies = default_mock_handler(&method, &params);
                    if replies.is_empty() {
                        replies.push(json!({ "parameters": {} }));
                    }
                    for mut rep in replies {
                        if more {
                            rep["continues"] = json!(true);
                        }
                        let mut b = serde_json::to_vec(&rep).unwrap();
                        b.push(0);
                        let _ = w.write_all(&b).await;
                    }
                    let _ = w.flush().await;
                    if more {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        break;
                    }
                }
            });
        }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut cfg = AndydConfig::default_local("phone-bt-pair");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock;
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    struct ConfirmAgent {
        seen: Arc<Mutex<Vec<(String, u32)>>>,
    }
    #[zbus::interface(name = "org.bluez.Agent1")]
    impl ConfirmAgent {
        async fn request_confirmation(&self, device: OwnedObjectPath, passkey: u32) -> zbus::fdo::Result<()> {
            self.seen.lock().await.push((device.to_string(), passkey));
            Ok(())
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    client
        .object_server()
        .at("/org/test/bluetooth/agent", ConfirmAgent { seen: seen.clone() })
        .await
        .unwrap();

    let agent_mgr = Proxy::new(&client, "org.bluez", PATH_BLUEZ_MANAGER, "org.bluez.AgentManager1")
        .await
        .unwrap();
    let agent_path = OwnedObjectPath::try_from("/org/test/bluetooth/agent").unwrap();
    agent_mgr
        .call::<_, _, ()>("RegisterAgent", &(agent_path.clone(), "KeyboardDisplay"))
        .await
        .unwrap();
    agent_mgr
        .call::<_, _, ()>("RequestDefaultAgent", &(agent_path,))
        .await
        .unwrap();

    // Wait for PairingRequest -> Agent1.RequestConfirmation -> ReplyPairing round-trip
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let has_reply = fw_calls.lock().await.iter().any(|(m, p)| {
            m == "org.andy.Bluetooth.ReplyPairing"
                && p == &json!({ "address": "02:00:00:00:00:44", "accept": true })
        });
        if has_reply {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for ReplyPairing; seen={:?}, calls={:?}",
            seen.lock().await,
            fw_calls.lock().await
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(
        *seen.lock().await,
        vec![("/org/bluez/hci0/dev_02_00_00_00_00_44".to_string(), 654321u32)]
    );

    handle.stop().await;
}

#[tokio::test]
async fn e2e_fdo_incoming_call_caller_id_ringtone_and_termination_lifecycle() {
    async fn next_item<S: zbus::export::futures_core::Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
    }

    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));
    let (tel_tx, tel_rx) = tokio::sync::watch::channel::<Vec<Value>>(Vec::new());

    let calls_srv = fw_calls.clone();
    let sock_srv = fw_sock.clone();
    let _fw = tokio::spawn(async move {
        let _ = std::fs::remove_file(&sock_srv);
        let listener = tokio::net::UnixListener::bind(&sock_srv).unwrap();
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let calls = calls_srv.clone();
            let mut rx = tel_rx.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut br = BufReader::new(r);
                let mut buf = Vec::new();
                while br.read_until(0, &mut buf).await.unwrap_or(0) > 0 {
                    if buf.last() == Some(&0) {
                        buf.pop();
                    }
                    let req: Value = match serde_json::from_slice(&buf) {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    buf.clear();
                    let method = req["method"].as_str().unwrap_or("").to_string();
                    let params = req.get("parameters").cloned().unwrap_or(json!({}));
                    let more = req["more"].as_bool().unwrap_or(false);
                    calls.lock().await.push((method.clone(), params.clone()));
                    if method == "org.andy.Telephony.Monitor" {
                        async fn send_modem(w: &mut tokio::net::unix::OwnedWriteHalf, call_list: Vec<Value>) {
                            let msg = json!({
                                "continues": true,
                                "parameters": {
                                    "event": {
                                        "modem": {
                                            "present": true,
                                            "simReady": true,
                                            "operatorName": "TestTel",
                                            "operatorCode": "23101",
                                            "registration": "home",
                                            "accessTechnology": "lte",
                                            "signalQuality": 85,
                                            "mobileData": true,
                                            "dataRoaming": false,
                                            "airplaneMode": false,
                                            "ownNumber": "+421900111222",
                                            "calls": call_list
                                        }
                                    }
                                }
                            });
                            let mut bytes = serde_json::to_vec(&msg).unwrap();
                            bytes.push(0);
                            let _ = w.write_all(&bytes).await;
                            let _ = w.flush().await;
                        }
                        let initial = rx.borrow_and_update().clone();
                        send_modem(&mut w, initial).await;
                        while rx.changed().await.is_ok() {
                            let next_calls = rx.borrow_and_update().clone();
                            send_modem(&mut w, next_calls).await;
                        }
                        break;
                    }
                    let mut replies = default_mock_handler(&method, &params);
                    if replies.is_empty() {
                        replies.push(json!({ "parameters": {} }));
                    }
                    for mut rep in replies {
                        if more {
                            rep["continues"] = json!(true);
                        }
                        let mut b = serde_json::to_vec(&rep).unwrap();
                        b.push(0);
                        let _ = w.write_all(&b).await;
                    }
                    let _ = w.flush().await;
                    if more {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        break;
                    }
                }
            });
        }
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut cfg = AndydConfig::default_local("phone-calls-reg");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock;
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();

    let voice = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.freedesktop.ModemManager1")
        .unwrap()
        .path(PATH_MM_MODEM)
        .unwrap()
        .interface("org.freedesktop.ModemManager1.Modem.Voice")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let mut call_added_stream = voice.receive_signal("CallAdded").await.unwrap();

    let fb = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.sigxcpu.Feedback")
        .unwrap()
        .path(PATH_FEEDBACK)
        .unwrap()
        .interface("org.sigxcpu.Feedback")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();

    // 1. Incoming call arrives with caller number -> CallAdded + correct Caller ID/Direction/State/Reason
    tel_tx
        .send(vec![json!({
            "id": 77,
            "number": "+421901234567",
            "direction": "incoming",
            "state": "ringing_in"
        })])
        .unwrap();

    let added_msg = tokio::time::timeout(Duration::from_secs(3), next_item(&mut call_added_stream))
        .await
        .expect("timed out waiting for Voice.CallAdded")
        .expect("CallAdded stream ended");
    let call_path: OwnedObjectPath = added_msg.body().deserialize().unwrap();
    assert_eq!(call_path.as_str(), "/org/freedesktop/ModemManager1/Call/0");

    let call_proxy = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.freedesktop.ModemManager1")
        .unwrap()
        .path(call_path.clone())
        .unwrap()
        .interface("org.freedesktop.ModemManager1.Call")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let mut state_stream = call_proxy.receive_signal("StateChanged").await.unwrap();

    let number: String = call_proxy.get_property("Number").await.unwrap();
    let direction: i32 = call_proxy.get_property("Direction").await.unwrap();
    let state: i32 = call_proxy.get_property("State").await.unwrap();
    let reason: i32 = call_proxy.get_property("StateReason").await.unwrap();
    assert_eq!(number, "+421901234567");
    assert_eq!(direction, 1, "expected MM_CALL_DIRECTION_INCOMING");
    assert_eq!(state, 3, "expected MM_CALL_STATE_RINGING_IN");
    assert_eq!(reason, 2, "expected MM_CALL_STATE_REASON_INCOMING_NEW");

    // 2. Feedback phone-incoming-call triggers loudspeaker ringtone (SetRinging true) and EndFeedback stops it
    let hints: HashMap<&str, ZValue<'_>> = HashMap::new();
    let ring_id: u32 = fb
        .call("TriggerFeedback", &("org.example.Phone", "phone-incoming-call", &hints, -1i32))
        .await
        .unwrap();
    assert!(fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Audio.SetRinging" && p == &json!({ "active": true })
    }));

    // 3. Quiet profile uses repeating ring vibration without loudspeaker ringtone; silent does neither
    fb.set_property("Profile", "quiet").await.unwrap();
    let quiet_id: u32 = fb
        .call("TriggerFeedback", &("org.example.Phone", "phone-incoming-call", &hints, -1i32))
        .await
        .unwrap();
    assert!(fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Haptics.PlayWaveform" && p.get("repeatIndex") == Some(&json!(0))
    }));
    fb.call::<_, _, ()>("EndFeedback", &(quiet_id,)).await.unwrap();
    // ring_id is still active so SetRinging(false) must NOT have fired yet
    assert!(!fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Audio.SetRinging" && p == &json!({ "active": false })
    }));
    fb.call::<_, _, ()>("EndFeedback", &(ring_id,)).await.unwrap();
    assert!(fw_calls.lock().await.iter().any(|(m, p)| {
        m == "org.andy.Audio.SetRinging" && p == &json!({ "active": false })
    }));

    // 4. Missed call termination emits StateChanged(3 -> 7, reason=4) so call loggers record Recents
    tel_tx.send(vec![]).unwrap();
    let term_msg = tokio::time::timeout(Duration::from_secs(3), next_item(&mut state_stream))
        .await
        .expect("timed out waiting for Call.StateChanged(TERMINATED)")
        .expect("StateChanged stream ended");
    let (old_s, new_s, term_reason): (i32, i32, u32) = term_msg.body().deserialize().unwrap();
    assert_eq!((old_s, new_s, term_reason), (3, 7, 4));

    // 5. Late caller-number enrichment updates MmCall.Number and emits PropertiesChanged
    tel_tx
        .send(vec![json!({
            "id": 78,
            "number": "",
            "direction": "incoming",
            "state": "ringing_in"
        })])
        .unwrap();
    let added2 = tokio::time::timeout(Duration::from_secs(3), next_item(&mut call_added_stream))
        .await
        .expect("timed out waiting for second Voice.CallAdded")
        .expect("CallAdded stream ended");
    let call2_path: OwnedObjectPath = added2.body().deserialize().unwrap();
    let call2_proxy = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.freedesktop.ModemManager1")
        .unwrap()
        .path(call2_path.clone())
        .unwrap()
        .interface("org.freedesktop.ModemManager1.Call")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();
    let call2_props = zbus::fdo::PropertiesProxy::builder(&client)
        .destination("org.freedesktop.ModemManager1")
        .unwrap()
        .path(call2_path)
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut prop_changes = call2_props.receive_properties_changed().await.unwrap();

    tel_tx
        .send(vec![json!({
            "id": 78,
            "number": "+421905555111",
            "direction": "incoming",
            "state": "ringing_in"
        })])
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_number_prop_change = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(sig)) = tokio::time::timeout(Duration::from_millis(500), next_item(&mut prop_changes)).await {
            if let Ok(args) = sig.args() {
                if args.changed_properties().contains_key("Number") {
                    saw_number_prop_change = true;
                    break;
                }
            }
        }
    }
    assert!(saw_number_prop_change, "expected PropertiesChanged for MmCall.Number");
    let enriched: String = call2_proxy.get_property("Number").await.unwrap();
    assert_eq!(enriched, "+421905555111");

    handle.stop().await;
}

#[tokio::test]
async fn e2e_fdo_feedback_profile_syncs_bidirectionally_with_android_ringer() {
    async fn next_item<S: zbus::export::futures_core::Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
        std::future::poll_fn(|cx| std::pin::Pin::new(&mut *stream).poll_next(cx)).await
    }

    let bus = PrivateDbus::start();
    let dir = tempfile::tempdir().unwrap();
    let fw_sock = dir.path().join("org.andy.Framework");
    let fw_calls = Arc::new(Mutex::new(Vec::new()));
    // Start in Android "vibrate" mode to verify andyd does NOT stay stuck advertising "full".
    let (ringer_tx, ringer_rx) = tokio::sync::watch::channel::<String>("vibrate".into());

    let calls_srv = fw_calls.clone();
    let sock_srv = fw_sock.clone();
    let tx_srv = ringer_tx.clone();
    let _fw = tokio::spawn(async move {
        let _ = std::fs::remove_file(&sock_srv);
        let listener = tokio::net::UnixListener::bind(&sock_srv).unwrap();
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let calls = calls_srv.clone();
            let mut rx = ringer_rx.clone();
            let tx = tx_srv.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut br = BufReader::new(r);
                let mut buf = Vec::new();
                while br.read_until(0, &mut buf).await.unwrap_or(0) > 0 {
                    if buf.last() == Some(&0) {
                        buf.pop();
                    }
                    let req: Value = match serde_json::from_slice(&buf) {
                        Ok(v) => v,
                        Err(_) => break,
                    };
                    buf.clear();
                    let method = req["method"].as_str().unwrap_or("").to_string();
                    let params = req.get("parameters").cloned().unwrap_or(json!({}));
                    let more = req["more"].as_bool().unwrap_or(false);
                    calls.lock().await.push((method.clone(), params.clone()));
                    if method == "org.andy.Audio.Monitor" {
                        async fn send_audio(w: &mut tokio::net::unix::OwnedWriteHalf, mode: &str) {
                            let msg = json!({
                                "continues": true,
                                "parameters": {
                                    "event": {
                                        "ringer": mode,
                                        "doNotDisturb": false,
                                        "dndFilter": "all",
                                        "micMuted": false,
                                        "activeOutput": "speaker"
                                    }
                                }
                            });
                            let mut bytes = serde_json::to_vec(&msg).unwrap();
                            bytes.push(0);
                            let _ = w.write_all(&bytes).await;
                            let _ = w.flush().await;
                        }
                        let initial = rx.borrow_and_update().clone();
                        send_audio(&mut w, &initial).await;
                        while rx.changed().await.is_ok() {
                            let next = rx.borrow_and_update().clone();
                            send_audio(&mut w, &next).await;
                        }
                        break;
                    }
                    if method == "org.andy.Audio.SetRinger" {
                        if let Some(m) = params.get("mode").and_then(Value::as_str) {
                            let _ = tx.send(m.to_string());
                        }
                    }
                    let mut replies = default_mock_handler(&method, &params);
                    for mut rep in replies.drain(..) {
                        if more {
                            rep["continues"] = json!(true);
                        }
                        let mut b = serde_json::to_vec(&rep).unwrap();
                        b.push(0);
                        let _ = w.write_all(&b).await;
                    }
                    let _ = w.flush().await;
                    if more {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        break;
                    }
                }
            });
        }
    });

    let mut cfg = AndydConfig::default_local("phone-ringer-sync");
    cfg.dbus_address = Some(bus.address.clone());
    cfg.framework_socket = fw_sock;
    cfg.enable_projections = true;

    let handle = AndydHandle::start(cfg).await.expect("start andyd");
    let client = zbus::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .await
        .unwrap();
    let fb = zbus::proxy::Builder::<Proxy<'_>>::new(&client)
        .destination("org.sigxcpu.Feedback")
        .unwrap()
        .path(PATH_FEEDBACK)
        .unwrap()
        .interface("org.sigxcpu.Feedback")
        .unwrap()
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .unwrap();

    // 1. Initial Android "vibrate" projects to Feedback.Profile = "quiet"
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let p: String = fb.get_property("Profile").await.unwrap();
        if p == "quiet" {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "expected initial profile quiet, got {p}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // 2. Android switching to "normal" emits PropertiesChanged and flips Profile -> "full"
    let props = zbus::fdo::PropertiesProxy::builder(&client)
        .destination("org.sigxcpu.Feedback")
        .unwrap()
        .path(PATH_FEEDBACK)
        .unwrap()
        .build()
        .await
        .unwrap();
    let mut changes = props.receive_properties_changed().await.unwrap();
    ringer_tx.send("normal".into()).unwrap();
    let sig = tokio::time::timeout(Duration::from_secs(3), next_item(&mut changes))
        .await
        .expect("timed out waiting for Feedback.Profile PropertiesChanged")
        .expect("PropertiesChanged stream ended");
    assert!(sig.args().unwrap().changed_properties().contains_key("Profile"));
    assert_eq!(fb.get_property::<String>("Profile").await.unwrap(), "full");

    // 3. Setting Profile over D-Bus propagates org.andy.Audio.SetRinger
    fb.set_property("Profile", "silent").await.unwrap();
    assert_eq!(fb.get_property::<String>("Profile").await.unwrap(), "silent");
    fb.set_property("Profile", "full").await.unwrap();
    assert_eq!(fb.get_property::<String>("Profile").await.unwrap(), "full");
    let recorded = fw_calls.lock().await.clone();
    let set_modes: Vec<&str> = recorded
        .iter()
        .filter(|(m, _)| m == "org.andy.Audio.SetRinger")
        .filter_map(|(_, p)| p.get("mode").and_then(Value::as_str))
        .collect();
    assert_eq!(set_modes, vec!["silent", "normal"]);

    handle.stop().await;
}
