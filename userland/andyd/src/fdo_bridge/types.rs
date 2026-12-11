#![allow(unused_imports, dead_code)]
//! Freedesktop D-Bus bridge + Android `.desktop` launcher sync + `andy-linuxd` DNS sync,
//! folded directly into the single-process `andyd` daemon on ONE shared `zbus::Connection`.
//!
//! Exports standard Linux D-Bus interfaces (`org.freedesktop.UPower`, `org.freedesktop.NetworkManager`,
//! `org.bluez`, `org.freedesktop.Notifications`, `org.andy.Notifications`, `org.andy.Display`,
//! `org.freedesktop.login1.Session`) so ANY Linux Wayland shell/bar/DE works unmodified.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{watch, Mutex, RwLock};
use zbus::fdo::ObjectManager;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};
use zbus::{interface, Connection};

pub const PATH_UPOWER: &str = "/org/freedesktop/UPower";
pub const PATH_UPOWER_DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
pub const PATH_NM: &str = "/org/freedesktop/NetworkManager";
pub const PATH_NM_SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
pub const PATH_NM_WIFI_DEV: &str = "/org/freedesktop/NetworkManager/Devices/0";
pub const PATH_NM_ACTIVE_CONN: &str = "/org/freedesktop/NetworkManager/ActiveConnection/0";
pub const PATH_NM_ACTIVE_AP: &str = "/org/freedesktop/NetworkManager/AccessPoint/0";
pub const PATH_BLUEZ_ROOT: &str = "/";
pub const PATH_BLUEZ_ADAPTER: &str = "/org/bluez/hci0";
pub const PATH_NOTIFICATIONS: &str = "/org/freedesktop/Notifications";
pub const PATH_DISPLAY: &str = "/org/andy/Display";
pub const PATH_LOGIN1_SESSION: &str = "/org/freedesktop/login1/session/auto";
pub const PATH_MM: &str = "/org/freedesktop/ModemManager1";
pub const PATH_MM_MODEM: &str = "/org/freedesktop/ModemManager1/Modem/0";
pub const PATH_MM_SIM: &str = "/org/freedesktop/ModemManager1/SIM/0";
pub const PATH_CALL_AUDIO: &str = "/org/mobian_project/CallAudio";
pub const PATH_SENSOR_PROXY: &str = "/net/hadess/SensorProxy";

pub(crate) const MANAGED_PREFIX: &str = "andy-android-";
pub(crate) const MANAGED_MARKER: &str = "X-Andy-Managed=true";

pub(crate) fn default_true() -> bool {
    true
}
pub(crate) fn default_neg_one() -> i32 {
    -1
}
pub(crate) fn default_bt_addr() -> String {
    "00:00:00:00:00:00".into()
}
pub(crate) fn default_max_brightness() -> u32 {
    255
}
pub(crate) fn default_icon() -> String {
    "android".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BatteryState {
    pub percentage: f64,
    pub state: u32,
    #[serde(default = "default_true")]
    pub is_present: bool,
    #[serde(default)]
    pub time_to_empty: i64,
    #[serde(default)]
    pub time_to_full: i64,
    #[serde(default = "default_true")]
    pub power_supply: bool,
    #[serde(default = "default_true")]
    pub on_battery: bool,
}

impl Default for BatteryState {
    fn default() -> Self {
        Self {
            percentage: 100.0,
            state: 4,
            is_present: true,
            time_to_empty: 0,
            time_to_full: 0,
            power_supply: true,
            on_battery: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WifiNetworkInfo {
    pub ssid: String,
    #[serde(default)]
    pub bssid: String,
    #[serde(default)]
    pub strength: u8,
    #[serde(default)]
    pub frequency: u32,
    #[serde(default)]
    pub secured: bool,
    #[serde(default)]
    pub flags: u32,
    #[serde(default)]
    pub wpa_flags: u32,
    #[serde(default)]
    pub rsn_flags: u32,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub known: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SavedWifiNetwork {
    pub ssid: String,
    #[serde(default)]
    pub uuid: String,
    #[serde(default)]
    pub secured: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WifiState {
    pub enabled: bool,
    pub connected: bool,
    #[serde(default)]
    pub hotspot_enabled: bool,
    pub ssid: String,
    pub signal_strength: u8,
    pub state: u32,
    pub connectivity: u32,
    #[serde(default)]
    pub ip_address: String,
    #[serde(default)]
    pub hw_address: String,
    #[serde(default)]
    pub networks: Vec<WifiNetworkInfo>,
    #[serde(default)]
    pub saved_networks: Vec<SavedWifiNetwork>,
}

impl Default for WifiState {
    fn default() -> Self {
        Self {
            enabled: false,
            connected: false,
            hotspot_enabled: false,
            ssid: String::new(),
            signal_strength: 0,
            state: 20,
            connectivity: 1,
            ip_address: String::new(),
            hw_address: "02:00:00:00:00:00".into(),
            networks: Vec::new(),
            saved_networks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TorchState {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub current: u32,
    #[serde(default = "default_one")]
    pub max: u32,
}

pub(crate) fn default_one() -> u32 {
    1
}

impl Default for TorchState {
    fn default() -> Self {
        Self {
            available: false,
            enabled: false,
            current: 0,
            max: 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BluetoothDeviceInfo {
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    #[serde(default = "default_neg_one")]
    pub battery_percentage: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BluetoothState {
    pub powered: bool,
    pub name: String,
    pub alias: String,
    #[serde(default)]
    pub discovering: bool,
    #[serde(default = "default_bt_addr")]
    pub address: String,
    #[serde(default)]
    pub devices: Vec<BluetoothDeviceInfo>,
}

impl Default for BluetoothState {
    fn default() -> Self {
        Self {
            powered: false,
            name: "andy".into(),
            alias: "andy".into(),
            discovering: false,
            address: default_bt_addr(),
            devices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BrightnessState {
    pub percent: u32,
    pub current: u32,
    #[serde(default = "default_max_brightness")]
    pub max: u32,
}

impl Default for BrightnessState {
    fn default() -> Self {
        Self {
            percent: 75,
            current: 191,
            max: 255,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NotificationItem {
    pub id: String,
    pub package_name: String,
    pub title: String,
    pub text: String,
    #[serde(default)]
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LaunchableApp {
    pub package_name: String,
    pub label: String,
    #[serde(default = "default_icon")]
    pub icon_name: String,
    #[serde(default = "default_true")]
    pub launchable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModemState {
    #[serde(default = "default_true")]
    pub present: bool,
    #[serde(default)]
    pub sim_ready: bool,
    #[serde(default)]
    pub sim_absent: bool,
    #[serde(default)]
    pub registered: bool,
    #[serde(default)]
    pub data_enabled: bool,
    #[serde(default)]
    pub data_connected: bool,
    #[serde(default = "default_true")]
    pub roaming_allowed: bool,
    #[serde(default)]
    pub roaming_now: bool,
    #[serde(default)]
    pub airplane_mode: bool,
    #[serde(default)]
    pub operator_name: String,
    #[serde(default)]
    pub operator_code: String,
    #[serde(default)]
    pub tech: String,
    #[serde(default)]
    pub signal_strength: u32,
    #[serde(default)]
    pub call_state: String,
    #[serde(default)]
    pub in_call: bool,
    #[serde(default)]
    pub incoming_number: String,
}

impl Default for ModemState {
    fn default() -> Self {
        Self {
            present: true,
            sim_ready: false,
            sim_absent: false,
            registered: false,
            data_enabled: false,
            data_connected: false,
            roaming_allowed: true,
            roaming_now: false,
            airplane_mode: false,
            operator_name: String::new(),
            operator_code: String::new(),
            tech: String::new(),
            signal_strength: 0,
            call_state: "idle".into(),
            in_call: false,
            incoming_number: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MmCallRecord {
    pub id: u32,
    pub path: String,
    pub number: String,
    pub direction: i32,
    pub state: i32,
    pub state_reason: i32,
    pub created_at: Instant,
    pub seen_live_on_modem: bool,
}

#[derive(Debug, Clone)]
pub struct MmSmsRecord {
    pub id: u32,
    pub path: String,
    pub number: String,
    pub text: String,
    pub state: u32,
    pub pdu_type: u32,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SensorState {
    #[serde(default = "default_true")]
    pub has_accelerometer: bool,
    #[serde(default = "default_orientation")]
    pub orientation: String,
    #[serde(default = "default_tilt")]
    pub tilt: String,
    #[serde(default)]
    pub claimed: bool,
}

pub(crate) fn default_orientation() -> String {
    "normal".into()
}

pub(crate) fn default_tilt() -> String {
    "vertical".into()
}

impl Default for SensorState {
    fn default() -> Self {
        Self {
            has_accelerometer: true,
            orientation: default_orientation(),
            tilt: default_tilt(),
            claimed: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SystemSnapshot {
    pub battery: BatteryState,
    pub wifi: WifiState,
    pub bluetooth: BluetoothState,
    pub brightness: BrightnessState,
    #[serde(default)]
    pub torch: TorchState,
    #[serde(default)]
    pub modem: ModemState,
    #[serde(default)]
    pub sensor: SensorState,
    #[serde(default)]
    pub notifications: Vec<NotificationItem>,
    #[serde(default)]
    pub apps: Vec<LaunchableApp>,
    #[serde(default)]
    pub dns_servers: Vec<String>,
}

#[derive(Debug, Default)]
pub struct FdoBridgeState {
    pub snapshot: SystemSnapshot,
    pub dbus_to_android_notif: HashMap<u32, String>,
    pub android_to_dbus_notif: HashMap<String, u32>,
    pub events_processed: u64,
    pub connectivity_check_enabled: bool,
    pub last_wifi_scan_ms: i64,
    pub wifi_enabled_hold: Option<(bool, Instant)>,
    pub mm_calls: HashMap<u32, MmCallRecord>,
    pub mm_sms: HashMap<u32, MmSmsRecord>,
    pub next_mm_call_id: u32,
    pub next_mm_sms_id: u32,
    pub last_mm_state: i32,
    pub last_nm_dev_state: u32,
    pub last_call_ended_at: Option<Instant>,
    pub call_audio_mode: u32,
    pub call_speaker_enabled: bool,
    pub call_mic_muted: bool,
    pub accel_claims: u32,
    pub app_orientation_hints: HashMap<String, String>,
}

impl FdoBridgeState {
    pub fn sync_notifications(
        &mut self,
        items: Vec<NotificationItem>,
        next_dbus_id: &AtomicU32,
    ) -> Vec<u32> {
        let mut active_ids = HashSet::with_capacity(items.len());
        for item in &items {
            active_ids.insert(item.id.clone());
            if !self.android_to_dbus_notif.contains_key(&item.id) {
                let id = next_dbus_id.fetch_add(1, Ordering::Relaxed);
                self.android_to_dbus_notif.insert(item.id.clone(), id);
                self.dbus_to_android_notif.insert(id, item.id.clone());
            }
        }
        let mut closed = Vec::new();
        let stale: Vec<(String, u32)> = self
            .android_to_dbus_notif
            .iter()
            .filter(|(aid, _)| !active_ids.contains(*aid))
            .map(|(aid, did)| (aid.clone(), *did))
            .collect();
        for (aid, did) in stale {
            self.android_to_dbus_notif.remove(&aid);
            self.dbus_to_android_notif.remove(&did);
            closed.push(did);
        }
        self.snapshot.notifications = items;
        closed
    }

    pub fn register_notification(
        &mut self,
        android_id: String,
        next_dbus_id: &AtomicU32,
    ) -> u32 {
        if let Some(&existing) = self.android_to_dbus_notif.get(&android_id) {
            return existing;
        }
        let id = next_dbus_id.fetch_add(1, Ordering::Relaxed);
        self.android_to_dbus_notif.insert(android_id.clone(), id);
        self.dbus_to_android_notif.insert(id, android_id);
        id
    }
}

pub type SharedFdoState = Arc<RwLock<FdoBridgeState>>;

#[derive(Clone)]
pub struct McpCaller {
    socket_path: Arc<PathBuf>,
    next_id: Arc<AtomicU64>,
}

impl McpCaller {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path: Arc::new(socket_path),
            next_id: Arc::new(AtomicU64::new(100)),
        }
    }

    pub async fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool_name, "arguments": arguments }
        });
        let mut raw_req = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
        raw_req.push(b'\n');
        let mut stream = UnixStream::connect(&*self.socket_path)
            .await
            .map_err(|e| format!("connect {}: {e}", self.socket_path.display()))?;
        stream
            .write_all(&raw_req)
            .await
            .map_err(|e| format!("write mcp: {e}"))?;
        stream.flush().await.map_err(|e| format!("flush mcp: {e}"))?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("read mcp: {e}"))?;
        if n == 0 {
            return Err("EOF from AndyBridge MCP socket".into());
        }
        let parsed: Value =
            serde_json::from_str(&line).map_err(|e| format!("invalid MCP response: {e}"))?;
        if let Some(err) = parsed.get("error") {
            return Err(format!("MCP error: {err}"));
        }
        let result = parsed
            .get("result")
            .cloned()
            .ok_or_else(|| "missing result in MCP response".to_string())?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let msg = result
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("tool error");
            return Err(msg.to_string());
        }
        Ok(result)
    }
}

// ============================================================================
// Android .desktop launcher synchronization (`Exec=andy launch <pkg>`)
// ============================================================================


