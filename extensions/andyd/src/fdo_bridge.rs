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

const MANAGED_PREFIX: &str = "andy-android-";
const MANAGED_MARKER: &str = "X-Andy-Managed=true";

fn default_true() -> bool {
    true
}
fn default_neg_one() -> i32 {
    -1
}
fn default_bt_addr() -> String {
    "00:00:00:00:00:00".into()
}
fn default_max_brightness() -> u32 {
    255
}
fn default_icon() -> String {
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

fn default_one() -> u32 {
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

fn default_orientation() -> String {
    "normal".into()
}

fn default_tilt() -> String {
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
        let raw_req = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        let mut stream = UnixStream::connect(&*self.socket_path)
            .await
            .map_err(|e| format!("connect {}: {e}", self.socket_path.display()))?;
        stream
            .write_all(format!("{raw_req}\n").as_bytes())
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
            return Err("EOF from AndyAgentCore MCP socket".into());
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

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DesktopSyncReport {
    pub written: usize,
    pub removed: usize,
    pub unchanged: usize,
}

pub fn is_valid_package_name(pkg: &str) -> bool {
    !pkg.is_empty()
        && pkg.contains('.')
        && !pkg.contains("..")
        && !pkg.starts_with('.')
        && !pkg.ends_with('.')
        && pkg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

fn sanitize_desktop_value(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\n' && c != '\r' && c != '\0')
        .collect::<String>()
        .trim()
        .to_string()
}

fn fallback_xdg_icon_for_android_package(pkg: &str) -> &'static str {
    match pkg {
        "com.android.camera2"  => "camera-photo",
        "com.android.dialer" | "com.google.android.dialer" => "call-start",
        "com.android.messaging" | "com.google.android.apps.messaging" => "mail-unread",
        "com.android.contacts" => "x-office-address-book",
        "com.android.settings" => "preferences-system",
        "com.android.documentsui" => "system-file-manager",
        "com.android.calculator2" => "accessories-calculator",
        "com.android.deskclock" => "preferences-system-time",
        "com.android.calendar"  => "x-office-calendar",
        _ => "application-x-executable",
    }
}

fn decode_base64_png(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    if out.len() >= 8 && &out[0..4] == b"\x89PNG" {
        Some(out)
    } else {
        None
    }
}

fn android_icons_dir(applications_dir: &Path) -> PathBuf {
    applications_dir
        .parent()
        .unwrap_or(applications_dir)
        .join("icons")
        .join("andy-android")
}

pub async fn hydrate_android_app_icons(
    applications_dir: &Path,
    apps: &[LaunchableApp],
    mcp: &McpCaller,
) {
    let icons_dir = android_icons_dir(applications_dir);
    let _ = fs::create_dir_all(&icons_dir);
    for app in apps {
        if !app.launchable || !is_valid_package_name(&app.package_name) {
            continue;
        }
        let png_path = icons_dir.join(format!("{MANAGED_PREFIX}{}.png", app.package_name));
        if png_path.is_file() && fs::metadata(&png_path).map(|m| m.len() > 64).unwrap_or(false) {
            continue;
        }
        if let Ok(res) = mcp
            .call_tool("phone.app.icon", json!({ "package": app.package_name }))
            .await
        {
            if let Some(b64) = res
                .pointer("/structuredContent/pngBase64")
                .and_then(Value::as_str)
            {
                if let Some(bytes) = decode_base64_png(b64) {
                    let tmp = icons_dir.join(format!(".{MANAGED_PREFIX}{}.png.tmp", app.package_name));
                    if fs::write(&tmp, &bytes).is_ok() {
                        let _ = fs::rename(&tmp, &png_path);
                    }
                }
            }
        }
    }
}

pub fn sync_android_desktop_entries(
    applications_dir: &Path,
    apps: &[LaunchableApp],
) -> Result<DesktopSyncReport, String> {
    fs::create_dir_all(applications_dir)
        .map_err(|e| format!("create {}: {e}", applications_dir.display()))?;
    let icons_dir = android_icons_dir(applications_dir);
    let mut report = DesktopSyncReport::default();
    let mut expected = HashSet::new();

    for app in apps {
        if !app.launchable || !is_valid_package_name(&app.package_name) {
            continue;
        }
        // Skip internal AOSP WebView test harness shell from polluting Linux app drawers.
        if app.package_name == "org.chromium.webview_shell" {
            continue;
        }
        let filename = format!("{MANAGED_PREFIX}{}.desktop", app.package_name);
        let label = sanitize_desktop_value(&app.label);
        let display_name = if label.is_empty() {
            app.package_name.clone()
        } else {
            label
        };
        let cached_png = icons_dir.join(format!("{MANAGED_PREFIX}{}.png", app.package_name));
        let icon = sanitize_desktop_value(&app.icon_name);
        let icon_name = if cached_png.is_file() {
            cached_png.to_string_lossy().into_owned()
        } else if icon.is_empty() || icon == "android" || icon.starts_with(MANAGED_PREFIX) {
            fallback_xdg_icon_for_android_package(&app.package_name).to_string()
        } else {
            icon
        };
        let wm_class = format!("{MANAGED_PREFIX}{}", app.package_name);
        let content = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={display_name}\n\
             Comment=Android application ({pkg}) via AndyAgentCore\n\
             Exec=andy launch {pkg}\n\
             Icon={icon_name}\n\
             Terminal=false\n\
             Categories=Android;Application;\n\
             StartupNotify=true\n\
             StartupWMClass={wm_class}\n\
             {MANAGED_MARKER}\n\
             X-Andy-Android-Package={pkg}\n",
            pkg = app.package_name
        );
        expected.insert(filename.clone());
        let target = applications_dir.join(&filename);
        if fs::read_to_string(&target).ok().as_deref() == Some(content.as_str()) {
            report.unchanged += 1;
            continue;
        }
        let tmp = applications_dir.join(format!(".{filename}.tmp"));
        fs::write(&tmp, content.as_bytes()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &target).map_err(|e| format!("rename {}: {e}", target.display()))?;
        report.written += 1;
    }

    for entry in fs::read_dir(applications_dir)
        .map_err(|e| format!("read_dir {}: {e}", applications_dir.display()))?
        .flatten()
    {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else { continue };
        if !name.starts_with(MANAGED_PREFIX) || !name.ends_with(".desktop") || expected.contains(name) {
            continue;
        }
        let path = entry.path();
        if let Ok(text) = fs::read_to_string(&path) {
            if text.lines().any(|l| l.trim() == MANAGED_MARKER) {
                let _ = fs::remove_file(&path);
                report.removed += 1;
            }
        }
    }
    Ok(report)
}

// ============================================================================
// Standard Freedesktop D-Bus Interfaces
// ============================================================================

struct UPowerRoot {
    state: SharedFdoState,
}
#[interface(name = "org.freedesktop.UPower")]
impl UPowerRoot {
    #[zbus(property)]
    async fn on_battery(&self) -> bool {
        self.state.read().await.snapshot.battery.on_battery
    }
    #[zbus(property)]
    async fn daemon_version(&self) -> String {
        "0.99.20-andy".into()
    }
    async fn get_display_device(&self) -> zbus::fdo::Result<OwnedObjectPath> {
        OwnedObjectPath::try_from(PATH_UPOWER_DISPLAY)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }
    async fn enumerate_devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        Ok(vec![self.get_display_device().await?])
    }
}

struct UPowerDisplayDevice {
    state: SharedFdoState,
}
#[interface(name = "org.freedesktop.UPower.Device")]
impl UPowerDisplayDevice {
    #[zbus(property, name = "Type")]
    async fn device_type(&self) -> u32 {
        2
    }
    #[zbus(property)]
    async fn percentage(&self) -> f64 {
        self.state.read().await.snapshot.battery.percentage
    }
    #[zbus(property)]
    async fn state(&self) -> u32 {
        self.state.read().await.snapshot.battery.state
    }
    #[zbus(property)]
    async fn is_present(&self) -> bool {
        self.state.read().await.snapshot.battery.is_present
    }
    #[zbus(property)]
    async fn power_supply(&self) -> bool {
        self.state.read().await.snapshot.battery.power_supply
    }
    #[zbus(property)]
    async fn time_to_empty(&self) -> i64 {
        self.state.read().await.snapshot.battery.time_to_empty
    }
    #[zbus(property)]
    async fn time_to_full(&self) -> i64 {
        self.state.read().await.snapshot.battery.time_to_full
    }
    #[zbus(property)]
    async fn native_path(&self) -> String {
        "andy-battery".into()
    }
    #[zbus(property)]
    async fn model(&self) -> String {
        "Andy Host Battery".into()
    }
}

fn nm_ap_object_path(idx: usize) -> String {
    format!("/org/freedesktop/NetworkManager/AccessPoint/{idx}")
}

fn nm_settings_conn_path(idx: usize) -> String {
    format!("/org/freedesktop/NetworkManager/Settings/{idx}")
}

fn effective_wifi_networks(w: &WifiState) -> Vec<WifiNetworkInfo> {
    if !w.networks.is_empty() {
        return w.networks.clone();
    }
    if w.connected && !w.ssid.is_empty() {
        return vec![WifiNetworkInfo {
            ssid: w.ssid.clone(),
            bssid: "00:00:00:00:00:00".into(),
            strength: w.signal_strength,
            frequency: 2412,
            secured: true,
            flags: 1,
            wpa_flags: 0,
            rsn_flags: 0x188,
            connected: true,
            known: true,
        }];
    }
    Vec::new()
}

fn effective_saved_networks(w: &WifiState) -> Vec<SavedWifiNetwork> {
    let mut out = w.saved_networks.clone();
    if w.connected && !w.ssid.is_empty() && !out.iter().any(|s| s.ssid == w.ssid) {
        out.push(SavedWifiNetwork {
            ssid: w.ssid.clone(),
            uuid: format!("0000andy-0000-4000-8000-{:012x}", w.ssid.len()),
            secured: true,
        });
    }
    out
}

fn active_ap_index(w: &WifiState) -> Option<usize> {
    if !w.connected || w.ssid.is_empty() {
        return None;
    }
    let nets = effective_wifi_networks(w);
    nets.iter()
        .position(|n| n.connected || n.ssid == w.ssid)
        .or(if !nets.is_empty() { Some(0) } else { None })
}

async fn emit_wifi_subdevice_signals(obj: &zbus::ObjectServer, skip_nm_device: bool) {
    if !skip_nm_device {
        if let Ok(iface) = obj.interface::<_, NmDevice>(PATH_NM_WIFI_DEV).await {
            let em = iface.signal_emitter();
            let d = iface.get().await;
            let (prev_state, new_state) = {
                let mut g = d.state.write().await;
                let w = &g.snapshot.wifi;
                let next = if !w.enabled {
                    20
                } else if w.connected {
                    100
                } else {
                    30
                };
                let prev = g.last_nm_dev_state;
                g.last_nm_dev_state = next;
                (prev, next)
            };
            let _ = d.state_changed(em).await;
            let _ = d.state_reason_changed(em).await;
            let _ = d.active_connection_changed(em).await;
            let _ = d.available_connections_changed(em).await;
            let _ = d.interface_flags_changed(em).await;
            if prev_state != new_state {
                let _ = NmDevice::device_state_changed(em, new_state, prev_state, 0).await;
            }
        }
    }
    if let Ok(iface) = obj.interface::<_, NmWirelessDevice>(PATH_NM_WIFI_DEV).await {
        let em = iface.signal_emitter();
        let wd = iface.get().await;
        let _ = wd.active_access_point_changed(em).await;
        let _ = wd.access_points_changed(em).await;
    }
    if let Ok(iface) = obj.interface::<_, NmActiveConnection>(PATH_NM_ACTIVE_CONN).await {
        let em = iface.signal_emitter();
        let ac = iface.get().await;
        let _ = ac.state_changed(em).await;
        let _ = ac.connection_changed(em).await;
        let _ = ac.specific_object_changed(em).await;
    }
}

async fn emit_wifi_nm_root_signals(obj: &zbus::ObjectServer) {
    if let Ok(iface) = obj.interface::<_, NetworkManagerRoot>(PATH_NM).await {
        let em = iface.signal_emitter();
        let nm = iface.get().await;
        let _ = nm.wireless_enabled_changed(em).await;
        let _ = nm.state_changed(em).await;
        let _ = nm.connectivity_changed(em).await;
        let _ = nm.primary_connection_changed(em).await;
        let _ = nm.active_connections_changed(em).await;
    }
}

async fn emit_wifi_state_signals(obj: &zbus::ObjectServer) {
    emit_wifi_nm_root_signals(obj).await;
    emit_wifi_subdevice_signals(obj, false).await;
}

struct NetworkManagerRoot {
    state: SharedFdoState,
    mcp: McpCaller,
}
impl NetworkManagerRoot {
    async fn emit_self_signals(&self, em: &SignalEmitter<'_>) {
        let _ = self.wireless_enabled_changed(em).await;
        let _ = self.state_changed(em).await;
        let _ = self.connectivity_changed(em).await;
        let _ = self.primary_connection_changed(em).await;
        let _ = self.active_connections_changed(em).await;
    }
}
#[interface(name = "org.freedesktop.NetworkManager")]
impl NetworkManagerRoot {
    #[zbus(property)]
    async fn wireless_enabled(&self) -> bool {
        self.state.read().await.snapshot.wifi.enabled
    }
    #[zbus(property)]
    async fn set_wireless_enabled(
        &self,
        enabled: bool,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let res = self
            .mcp
            .call_tool("phone.wifi.set", json!({ "enabled": enabled }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        let mut st = self.state.write().await;
        if let Some(sc) = res.get("structuredContent") {
            if let Ok(wifi) = serde_json::from_value(sc.clone()) {
                st.snapshot.wifi = wifi;
            }
        }
        // Apply requested radio state immediately and hold for 3s so async mid-transition
        // Android WifiManager broadcasts never bounce the D-Bus WirelessEnabled UI switch back.
        st.wifi_enabled_hold = Some((enabled, Instant::now() + Duration::from_secs(3)));
        st.snapshot.wifi.enabled = enabled;
        if !enabled {
            st.snapshot.wifi.connected = false;
            st.snapshot.wifi.state = 20;
            st.snapshot.wifi.connectivity = 1;
            st.snapshot.wifi.ssid.clear();
            st.snapshot.wifi.networks.clear();
        } else if st.snapshot.wifi.state < 30 {
            st.snapshot.wifi.state = 30;
        }
        drop(st);
        // Emit directly through `emitter` (never re-borrow `NetworkManagerRoot` via `obj`,
        // which would deadlock zbus's interface RwLock).
        self.emit_self_signals(&emitter).await;
        emit_wifi_subdevice_signals(obj, false).await;
        Ok(())
    }
    #[zbus(property)]
    async fn wireless_hardware_enabled(&self) -> bool {
        true
    }
    #[zbus(property)]
    async fn state(&self) -> u32 {
        self.state.read().await.snapshot.wifi.state
    }
    #[zbus(property)]
    async fn connectivity(&self) -> u32 {
        self.state.read().await.snapshot.wifi.connectivity
    }
    #[zbus(property)]
    async fn connectivity_check_available(&self) -> bool {
        true
    }
    #[zbus(property)]
    async fn connectivity_check_enabled(&self) -> bool {
        self.state.read().await.connectivity_check_enabled
    }
    #[zbus(property)]
    async fn set_connectivity_check_enabled(&self, enabled: bool) -> zbus::fdo::Result<()> {
        self.state.write().await.connectivity_check_enabled = enabled;
        Ok(())
    }
    #[zbus(property)]
    async fn primary_connection(&self) -> OwnedObjectPath {
        let p = if self.state.read().await.snapshot.wifi.connected {
            PATH_NM_ACTIVE_CONN
        } else {
            "/"
        };
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    async fn primary_connection_type(&self) -> String {
        if self.state.read().await.snapshot.wifi.connected {
            "802-11-wireless".into()
        } else {
            String::new()
        }
    }
    #[zbus(property)]
    async fn active_connections(&self) -> Vec<OwnedObjectPath> {
        if self.state.read().await.snapshot.wifi.connected {
            vec![OwnedObjectPath::try_from(PATH_NM_ACTIVE_CONN).unwrap()]
        } else {
            Vec::new()
        }
    }
    #[zbus(property)]
    async fn devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(PATH_NM_WIFI_DEV).unwrap()]
    }
    #[zbus(property)]
    async fn all_devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(PATH_NM_WIFI_DEV).unwrap()]
    }
    async fn get_devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        let dev = OwnedObjectPath::try_from(PATH_NM_WIFI_DEV)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        Ok(vec![dev])
    }
    async fn get_all_devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        self.get_devices().await
    }
    async fn check_connectivity(&self) -> u32 {
        self.state.read().await.snapshot.wifi.connectivity
    }
    async fn activate_connection(
        &self,
        connection: OwnedObjectPath,
        _device: OwnedObjectPath,
        specific_object: OwnedObjectPath,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let ssid = {
            let g = self.state.read().await;
            let nets = effective_wifi_networks(&g.snapshot.wifi);
            let saved = effective_saved_networks(&g.snapshot.wifi);
            let from_ap = specific_object
                .as_str()
                .strip_prefix("/org/freedesktop/NetworkManager/AccessPoint/")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|idx| nets.get(idx).map(|n| n.ssid.clone()));
            let from_conn = connection
                .as_str()
                .strip_prefix("/org/freedesktop/NetworkManager/Settings/")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|idx| saved.get(idx).map(|s| s.ssid.clone()));
            from_ap.or(from_conn)
        };
        if let Some(ssid) = ssid {
            let res = self
                .mcp
                .call_tool("phone.wifi.connect", json!({ "ssid": ssid }))
                .await
                .map_err(zbus::fdo::Error::Failed)?;
            if let Some(sc) = res.get("structuredContent") {
                if let Ok(wifi) = serde_json::from_value(sc.clone()) {
                    self.state.write().await.snapshot.wifi = wifi;
                }
            }
            self.emit_self_signals(&emitter).await;
            emit_wifi_subdevice_signals(obj, false).await;
        }
        OwnedObjectPath::try_from(PATH_NM_ACTIVE_CONN)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }
    async fn add_and_activate_connection(
        &self,
        settings: HashMap<String, HashMap<String, zbus::zvariant::OwnedValue>>,
        _device: OwnedObjectPath,
        specific_object: OwnedObjectPath,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<(OwnedObjectPath, OwnedObjectPath)> {
        let mut ssid = settings
            .get("802-11-wireless")
            .and_then(|sec| sec.get("ssid"))
            .and_then(|v| <Vec<u8>>::try_from(v.clone()).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|s| !s.is_empty());
        if ssid.is_none() {
            let g = self.state.read().await;
            let nets = effective_wifi_networks(&g.snapshot.wifi);
            ssid = specific_object
                .as_str()
                .strip_prefix("/org/freedesktop/NetworkManager/AccessPoint/")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|idx| nets.get(idx).map(|n| n.ssid.clone()));
        }
        let psk = settings
            .get("802-11-wireless-security")
            .and_then(|sec| sec.get("psk"))
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_default();
        let security = settings
            .get("802-11-wireless-security")
            .and_then(|sec| sec.get("key-mgmt"))
            .and_then(|v| String::try_from(v.clone()).ok())
            .unwrap_or_default();
        if let Some(ssid) = ssid {
            let res = self
                .mcp
                .call_tool(
                    "phone.wifi.connect",
                    json!({ "ssid": ssid, "psk": psk, "security": security }),
                )
                .await
                .map_err(zbus::fdo::Error::Failed)?;
            if let Some(sc) = res.get("structuredContent") {
                if let Ok(wifi) = serde_json::from_value(sc.clone()) {
                    self.state.write().await.snapshot.wifi = wifi;
                }
            }
            self.emit_self_signals(&emitter).await;
            emit_wifi_subdevice_signals(obj, false).await;
        }
        let conn_path = OwnedObjectPath::try_from(nm_settings_conn_path(0))
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let active_path = OwnedObjectPath::try_from(PATH_NM_ACTIVE_CONN)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        Ok((conn_path, active_path))
    }
    async fn deactivate_connection(
        &self,
        _active_connection: OwnedObjectPath,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let res = self
            .mcp
            .call_tool("phone.wifi.disconnect", json!({}))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        if let Some(sc) = res.get("structuredContent") {
            if let Ok(wifi) = serde_json::from_value(sc.clone()) {
                self.state.write().await.snapshot.wifi = wifi;
            }
        }
        self.emit_self_signals(&emitter).await;
        emit_wifi_subdevice_signals(obj, false).await;
        Ok(())
    }
    #[zbus(signal)]
    async fn device_added(emitter: &SignalEmitter<'_>, device_path: OwnedObjectPath) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn device_removed(emitter: &SignalEmitter<'_>, device_path: OwnedObjectPath) -> zbus::Result<()>;
}

struct NmDevice {
    state: SharedFdoState,
    mcp: McpCaller,
}
#[interface(name = "org.freedesktop.NetworkManager.Device")]
impl NmDevice {
    #[zbus(property)]
    async fn interface(&self) -> String {
        "wlan0".into()
    }
    #[zbus(property)]
    async fn device_type(&self) -> u32 {
        2
    }
    #[zbus(property)]
    async fn hw_address(&self) -> String {
        let addr = self.state.read().await.snapshot.wifi.hw_address.clone();
        if addr.is_empty() { "02:00:00:00:00:00".into() } else { addr }
    }
    #[zbus(property)]
    async fn managed(&self) -> bool {
        true
    }
    #[zbus(property)]
    async fn autoconnect(&self) -> bool {
        true
    }
    #[zbus(property)]
    async fn set_autoconnect(&self, _v: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }
    #[zbus(property)]
    async fn state(&self) -> u32 {
        let w = &self.state.read().await.snapshot.wifi;
        if !w.enabled {
            20
        } else if w.connected {
            100
        } else {
            30
        }
    }
    #[zbus(property)]
    async fn state_reason(&self) -> (u32, u32) {
        (self.state().await, 0)
    }
    #[zbus(property)]
    async fn interface_flags(&self) -> u32 {
        let w = &self.state.read().await.snapshot.wifi;
        if w.connected { 0x3 } else if w.enabled { 0x1 } else { 0x0 }
    }
    #[zbus(property)]
    async fn active_connection(&self) -> OwnedObjectPath {
        let p = if self.state.read().await.snapshot.wifi.connected {
            PATH_NM_ACTIVE_CONN
        } else {
            "/"
        };
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    async fn available_connections(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let saved = effective_saved_networks(&g.snapshot.wifi);
        (0..saved.len())
            .filter_map(|i| OwnedObjectPath::try_from(nm_settings_conn_path(i)).ok())
            .collect()
    }
    async fn disconnect(
        &self,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let res = self
            .mcp
            .call_tool("phone.wifi.disconnect", json!({}))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        if let Some(sc) = res.get("structuredContent") {
            if let Ok(wifi) = serde_json::from_value(sc.clone()) {
                self.state.write().await.snapshot.wifi = wifi;
            }
        }
        let _ = self.state_changed(&emitter).await;
        let _ = self.active_connection_changed(&emitter).await;
        let _ = self.available_connections_changed(&emitter).await;
        let _ = self.interface_flags_changed(&emitter).await;
        emit_wifi_nm_root_signals(obj).await;
        emit_wifi_subdevice_signals(obj, true).await;
        Ok(())
    }
    #[zbus(signal, name = "StateChanged")]
    async fn device_state_changed(emitter: &SignalEmitter<'_>, new_state: u32, old_state: u32, reason: u32) -> zbus::Result<()>;
}

struct NmWirelessDevice {
    state: SharedFdoState,
    mcp: McpCaller,
}
#[interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl NmWirelessDevice {
    #[zbus(property)]
    async fn active_access_point(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let p = active_ap_index(&g.snapshot.wifi)
            .map(nm_ap_object_path)
            .unwrap_or_else(|| "/".into());
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    async fn access_points(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let nets = effective_wifi_networks(&g.snapshot.wifi);
        (0..nets.len())
            .filter_map(|i| OwnedObjectPath::try_from(nm_ap_object_path(i)).ok())
            .collect()
    }
    #[zbus(property)]
    async fn last_scan(&self) -> i64 {
        self.state.read().await.last_wifi_scan_ms
    }
    #[zbus(property)]
    async fn wireless_capabilities(&self) -> u32 {
        0xFF
    }
    #[zbus(property)]
    async fn mode(&self) -> u32 {
        2
    }
    async fn get_access_points(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        Ok(self.access_points().await)
    }
    async fn get_all_access_points(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        Ok(self.access_points().await)
    }
    async fn request_scan(
        &self,
        _options: HashMap<String, ZValue<'_>>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let res = self
            .mcp
            .call_tool("phone.wifi.scan", json!({}))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        {
            let mut g = self.state.write().await;
            if let Some(sc) = res.get("structuredContent") {
                if let Ok(wifi) = serde_json::from_value(sc.clone()) {
                    g.snapshot.wifi = wifi;
                }
            }
            g.last_wifi_scan_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(1);
        }
        let _ = self.last_scan_changed(&emitter).await;
        Ok(())
    }
    #[zbus(signal)]
    async fn access_point_added(emitter: &SignalEmitter<'_>, access_point: OwnedObjectPath) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn access_point_removed(emitter: &SignalEmitter<'_>, access_point: OwnedObjectPath) -> zbus::Result<()>;
}

struct NmAccessPoint {
    index: usize,
    state: SharedFdoState,
}
impl NmAccessPoint {
    async fn entry(&self) -> Option<WifiNetworkInfo> {
        let g = self.state.read().await;
        effective_wifi_networks(&g.snapshot.wifi).into_iter().nth(self.index)
    }
}
#[interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl NmAccessPoint {
    #[zbus(property)]
    async fn ssid(&self) -> Vec<u8> {
        self.entry().await.map(|n| n.ssid.into_bytes()).unwrap_or_default()
    }
    #[zbus(property)]
    async fn strength(&self) -> u8 {
        self.entry().await.map(|n| n.strength).unwrap_or(0)
    }
    #[zbus(property)]
    async fn flags(&self) -> u32 {
        self.entry().await.map(|n| n.flags).unwrap_or(0)
    }
    #[zbus(property)]
    async fn wpa_flags(&self) -> u32 {
        self.entry().await.map(|n| n.wpa_flags).unwrap_or(0)
    }
    #[zbus(property)]
    async fn rsn_flags(&self) -> u32 {
        self.entry().await.map(|n| n.rsn_flags).unwrap_or(0)
    }
    #[zbus(property)]
    async fn frequency(&self) -> u32 {
        self.entry().await.map(|n| n.frequency.max(2412)).unwrap_or(2412)
    }
    #[zbus(property)]
    async fn hw_address(&self) -> String {
        self.entry()
            .await
            .map(|n| if n.bssid.is_empty() { "00:00:00:00:00:00".into() } else { n.bssid })
            .unwrap_or_else(|| "00:00:00:00:00:00".into())
    }
    #[zbus(property)]
    async fn mode(&self) -> u32 {
        2
    }
    #[zbus(property)]
    async fn max_bitrate(&self) -> u32 {
        866_000
    }
}

struct NmActiveConnection {
    state: SharedFdoState,
}
#[interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl NmActiveConnection {
    #[zbus(property)]
    async fn connection(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let saved = effective_saved_networks(&g.snapshot.wifi);
        let p = saved
            .iter()
            .position(|s| s.ssid == g.snapshot.wifi.ssid)
            .map(nm_settings_conn_path)
            .unwrap_or_else(|| "/".into());
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    async fn specific_object(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let p = active_ap_index(&g.snapshot.wifi)
            .map(nm_ap_object_path)
            .unwrap_or_else(|| "/".into());
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    async fn state(&self) -> u32 {
        if self.state.read().await.snapshot.wifi.connected { 2 } else { 4 }
    }
    #[zbus(property)]
    async fn id(&self) -> String {
        self.state.read().await.snapshot.wifi.ssid.clone()
    }
    #[zbus(property)]
    async fn uuid(&self) -> String {
        let g = self.state.read().await;
        let saved = effective_saved_networks(&g.snapshot.wifi);
        saved
            .iter()
            .find(|s| s.ssid == g.snapshot.wifi.ssid)
            .map(|s| s.uuid.clone())
            .unwrap_or_default()
    }
    #[zbus(property, name = "Type")]
    async fn conn_type(&self) -> String {
        "802-11-wireless".into()
    }
    #[zbus(property)]
    async fn devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(PATH_NM_WIFI_DEV).unwrap()]
    }
    #[zbus(signal, name = "StateChanged")]
    async fn active_state_changed(emitter: &SignalEmitter<'_>, state: u32, reason: u32) -> zbus::Result<()>;
}

struct NmSettings {
    state: SharedFdoState,
}
#[interface(name = "org.freedesktop.NetworkManager.Settings")]
impl NmSettings {
    #[zbus(property)]
    async fn connections(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let saved = effective_saved_networks(&g.snapshot.wifi);
        (0..saved.len())
            .filter_map(|i| OwnedObjectPath::try_from(nm_settings_conn_path(i)).ok())
            .collect()
    }
    async fn list_connections(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        Ok(self.connections().await)
    }
    #[zbus(signal)]
    async fn new_connection(emitter: &SignalEmitter<'_>, connection: OwnedObjectPath) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn connection_removed(emitter: &SignalEmitter<'_>, connection: OwnedObjectPath) -> zbus::Result<()>;
}

struct NmSettingsConnection {
    index: usize,
    state: SharedFdoState,
    mcp: McpCaller,
}
#[interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl NmSettingsConnection {
    async fn get_settings(
        &self,
    ) -> zbus::fdo::Result<HashMap<String, HashMap<String, zbus::zvariant::OwnedValue>>> {
        let saved = {
            let g = self.state.read().await;
            effective_saved_networks(&g.snapshot.wifi).into_iter().nth(self.index)
        };
        let mut out: HashMap<String, HashMap<String, zbus::zvariant::OwnedValue>> = HashMap::new();
        if let Some(s) = saved {
            let mut conn = HashMap::new();
            conn.insert("id".into(), zbus::zvariant::Value::from(s.ssid.clone()).try_into().unwrap());
            conn.insert("uuid".into(), zbus::zvariant::Value::from(s.uuid).try_into().unwrap());
            conn.insert("type".into(), zbus::zvariant::Value::from("802-11-wireless").try_into().unwrap());
            out.insert("connection".into(), conn);

            let mut wifi = HashMap::new();
            wifi.insert("ssid".into(), zbus::zvariant::Value::from(s.ssid.into_bytes()).try_into().unwrap());
            wifi.insert("mode".into(), zbus::zvariant::Value::from("infrastructure").try_into().unwrap());
            out.insert("802-11-wireless".into(), wifi);

            if s.secured {
                let mut sec = HashMap::new();
                sec.insert("key-mgmt".into(), zbus::zvariant::Value::from("wpa-psk").try_into().unwrap());
                out.insert("802-11-wireless-security".into(), sec);
            }
        }
        Ok(out)
    }
    async fn delete(&self) -> zbus::fdo::Result<()> {
        let saved = {
            let g = self.state.read().await;
            effective_saved_networks(&g.snapshot.wifi).into_iter().nth(self.index)
        };
        if let Some(s) = saved {
            let res = self
                .mcp
                .call_tool("phone.wifi.forget", json!({ "ssid": s.ssid, "uuid": s.uuid }))
                .await
                .map_err(zbus::fdo::Error::Failed)?;
            if let Some(sc) = res.get("structuredContent") {
                if let Ok(wifi) = serde_json::from_value(sc.clone()) {
                    self.state.write().await.snapshot.wifi = wifi;
                }
            }
        }
        Ok(())
    }
    async fn clear_secrets(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

struct BluezAdapter {
    state: SharedFdoState,
    mcp: McpCaller,
}
#[interface(name = "org.bluez.Adapter1")]
impl BluezAdapter {
    #[zbus(property)]
    async fn powered(&self) -> bool {
        self.state.read().await.snapshot.bluetooth.powered
    }
    #[zbus(property)]
    async fn set_powered(&self, powered: bool) -> zbus::fdo::Result<()> {
        let res = self
            .mcp
            .call_tool("phone.bt.set", json!({ "powered": powered }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        if let Some(sc) = res.get("structuredContent") {
            if let Ok(bt) = serde_json::from_value(sc.clone()) {
                self.state.write().await.snapshot.bluetooth = bt;
            }
        }
        Ok(())
    }
    #[zbus(property)]
    async fn name(&self) -> String {
        self.state.read().await.snapshot.bluetooth.name.clone()
    }
    #[zbus(property)]
    async fn alias(&self) -> String {
        self.state.read().await.snapshot.bluetooth.alias.clone()
    }
    #[zbus(property)]
    async fn address(&self) -> String {
        self.state.read().await.snapshot.bluetooth.address.clone()
    }
    #[zbus(property)]
    async fn discovering(&self) -> bool {
        self.state.read().await.snapshot.bluetooth.discovering
    }
}

struct BluezDevice {
    address: String,
    state: SharedFdoState,
}
impl BluezDevice {
    async fn lookup(&self) -> Option<BluetoothDeviceInfo> {
        self.state
            .read()
            .await
            .snapshot
            .bluetooth
            .devices
            .iter()
            .find(|d| d.address.eq_ignore_ascii_case(&self.address))
            .cloned()
    }
}
#[interface(name = "org.bluez.Device1")]
impl BluezDevice {
    #[zbus(property)]
    async fn address(&self) -> String {
        self.address.clone()
    }
    #[zbus(property)]
    async fn name(&self) -> String {
        self.lookup()
            .await
            .map(|d| d.name)
            .unwrap_or_else(|| self.address.clone())
    }
    #[zbus(property)]
    async fn alias(&self) -> String {
        self.name().await
    }
    #[zbus(property)]
    async fn paired(&self) -> bool {
        self.lookup().await.map(|d| d.paired).unwrap_or(false)
    }
    #[zbus(property)]
    async fn connected(&self) -> bool {
        self.lookup().await.map(|d| d.connected).unwrap_or(false)
    }
    #[zbus(property)]
    async fn adapter(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(PATH_BLUEZ_ADAPTER).unwrap()
    }
}

struct BluezBattery {
    address: String,
    state: SharedFdoState,
}
#[interface(name = "org.bluez.Battery1")]
impl BluezBattery {
    #[zbus(property)]
    async fn percentage(&self) -> u8 {
        self.state
            .read()
            .await
            .snapshot
            .bluetooth
            .devices
            .iter()
            .find(|d| d.address.eq_ignore_ascii_case(&self.address))
            .map(|d| d.battery_percentage.clamp(0, 100) as u8)
            .unwrap_or(0)
    }
}

fn bluez_device_object_path(address: &str) -> Option<String> {
    let clean: String = address
        .chars()
        .map(|c| if c.is_ascii_hexdigit() { c.to_ascii_uppercase() } else { '_' })
        .collect();
    if clean.is_empty() {
        None
    } else {
        Some(format!("{PATH_BLUEZ_ADAPTER}/dev_{clean}"))
    }
}

struct FreedesktopNotifications {
    state: SharedFdoState,
    mcp: McpCaller,
    next_id: Arc<AtomicU32>,
}
#[interface(name = "org.freedesktop.Notifications")]
impl FreedesktopNotifications {
    async fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "actions".into(), "persistence".into()]
    }
    async fn get_server_information(&self) -> (String, String, String, String) {
        ("andyd".into(), "andy".into(), env!("CARGO_PKG_VERSION").into(), "1.2".into())
    }
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, ZValue<'_>>,
        _expire_timeout: i32,
    ) -> zbus::fdo::Result<u32> {
        let pkg = if app_name.contains('.') {
            app_name
        } else if app_name.is_empty() {
            "org.andy.linux".into()
        } else {
            format!("org.andy.linux.{app_name}")
        };
        let res = self
            .mcp
            .call_tool(
                "phone.notifications.post",
                json!({ "package": pkg, "title": summary, "text": body }),
            )
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        let android_id = res
            .pointer("/structuredContent/id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let id = if replaces_id != 0 {
            replaces_id
        } else if let Some(aid) = android_id {
            self.state.write().await.register_notification(aid, &self.next_id)
        } else {
            self.next_id.fetch_add(1, Ordering::Relaxed)
        };
        Ok(id)
    }
    async fn close_notification(
        &self,
        id: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let aid = self.state.read().await.dbus_to_android_notif.get(&id).cloned();
        if let Some(aid) = aid {
            let _ = self
                .mcp
                .call_tool("phone.notifications.dismiss", json!({ "id": aid }))
                .await;
        }
        Self::notification_closed(&emitter, id, 3).await?;
        Ok(())
    }
    #[zbus(signal)]
    async fn notification_closed(emitter: &SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;
}

struct AndyNotificationsExt {
    state: SharedFdoState,
}
#[interface(name = "org.andy.Notifications")]
impl AndyNotificationsExt {
    #[zbus(property)]
    async fn active_json(&self) -> String {
        serde_json::to_string(&self.state.read().await.snapshot.notifications)
            .unwrap_or_else(|_| "[]".into())
    }
    #[zbus(property)]
    async fn unread_count(&self) -> u32 {
        self.state.read().await.snapshot.notifications.len() as u32
    }
    #[zbus(signal)]
    async fn notifications_updated(emitter: &SignalEmitter<'_>, json_payload: &str) -> zbus::Result<()>;
}

struct AndyDisplay {
    state: SharedFdoState,
    mcp: McpCaller,
}
#[interface(name = "org.andy.Display")]
impl AndyDisplay {
    #[zbus(property)]
    async fn percent(&self) -> u32 {
        self.state.read().await.snapshot.brightness.percent
    }
    #[zbus(property)]
    async fn set_percent(&self, percent: u32) -> zbus::fdo::Result<()> {
        let res = self
            .mcp
            .call_tool("phone.brightness.set", json!({ "percent": percent.min(100) }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        if let Some(sc) = res.get("structuredContent") {
            if let Ok(b) = serde_json::from_value(sc.clone()) {
                self.state.write().await.snapshot.brightness = b;
            }
        }
        Ok(())
    }
    #[zbus(property)]
    async fn current(&self) -> u32 {
        self.state.read().await.snapshot.brightness.current
    }
    #[zbus(property)]
    async fn max(&self) -> u32 {
        self.state.read().await.snapshot.brightness.max
    }
    async fn set_brightness_percent(
        &self,
        percent: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<u32> {
        self.set_percent(percent).await?;
        let _ = self.percent_changed(&emitter).await;
        let _ = self.current_changed(&emitter).await;
        Ok(self.state.read().await.snapshot.brightness.percent)
    }

    #[zbus(property)]
    async fn app_orientation_hints(&self) -> String {
        let g = self.state.read().await;
        serde_json::to_string(&g.app_orientation_hints).unwrap_or_else(|_| "{}".into())
    }

    async fn get_app_orientation_hint(&self, app_id: String) -> String {
        self.state
            .read()
            .await
            .app_orientation_hints
            .get(&app_id)
            .cloned()
            .unwrap_or_else(|| "auto".into())
    }

    async fn set_app_orientation_hint(
        &self,
        app_id: String,
        hint: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let payload = {
            let mut g = self.state.write().await;
            let trimmed = hint.trim().to_ascii_lowercase();
            if trimmed.is_empty() || trimmed == "auto" || trimmed == "unspecified" {
                g.app_orientation_hints.remove(&app_id);
            } else {
                g.app_orientation_hints.insert(app_id, trimmed);
            }
            serde_json::to_string(&g.app_orientation_hints).unwrap_or_else(|_| "{}".into())
        };
        let _ = self.app_orientation_hints_changed(&emitter).await;
        let _ = Self::orientation_hints_changed(&emitter, &payload).await;
        Ok(())
    }

    async fn clear_app_orientation_hint(
        &self,
        app_id: String,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let payload = {
            let mut g = self.state.write().await;
            g.app_orientation_hints.remove(&app_id);
            serde_json::to_string(&g.app_orientation_hints).unwrap_or_else(|_| "{}".into())
        };
        let _ = self.app_orientation_hints_changed(&emitter).await;
        let _ = Self::orientation_hints_changed(&emitter, &payload).await;
        Ok(())
    }

    async fn set_display_transform(&self, transform: u32) -> zbus::fdo::Result<()> {
        let tr = transform & 3;
        let _ = self
            .mcp
            .call_tool("phone.display.set_transform", json!({ "transform": tr }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        Ok(())
    }

    #[zbus(signal)]
    async fn orientation_hints_changed(
        emitter: &SignalEmitter<'_>,
        hints_json: &str,
    ) -> zbus::Result<()>;
}

struct HadessSensorProxy {
    state: SharedFdoState,
    mcp: McpCaller,
}
#[interface(name = "net.hadess.SensorProxy")]
impl HadessSensorProxy {
    #[zbus(property)]
    async fn has_accelerometer(&self) -> bool {
        self.state.read().await.snapshot.sensor.has_accelerometer
    }
    #[zbus(property)]
    async fn accelerometer_orientation(&self) -> String {
        self.state.read().await.snapshot.sensor.orientation.clone()
    }
    #[zbus(property)]
    async fn accelerometer_tilt(&self) -> String {
        self.state.read().await.snapshot.sensor.tilt.clone()
    }
    #[zbus(property)]
    async fn has_ambient_light(&self) -> bool {
        false
    }
    #[zbus(property)]
    async fn light_level_unit(&self) -> String {
        "lux".into()
    }
    #[zbus(property)]
    async fn light_level(&self) -> f64 {
        0.0
    }
    #[zbus(property)]
    async fn has_proximity(&self) -> bool {
        false
    }
    #[zbus(property)]
    async fn proximity_near(&self) -> bool {
        false
    }
    async fn claim_accelerometer(&self) -> zbus::fdo::Result<()> {
        let count = {
            let mut g = self.state.write().await;
            g.accel_claims = g.accel_claims.saturating_add(1);
            g.snapshot.sensor.claimed = true;
            g.accel_claims
        };
        let _ = self
            .mcp
            .call_tool("phone.sensor.claim", json!({ "sensor": "accelerometer", "count": count }))
            .await;
        Ok(())
    }
    async fn release_accelerometer(&self) -> zbus::fdo::Result<()> {
        let count = {
            let mut g = self.state.write().await;
            g.accel_claims = g.accel_claims.saturating_sub(1);
            g.snapshot.sensor.claimed = g.accel_claims > 0;
            g.accel_claims
        };
        let _ = self
            .mcp
            .call_tool("phone.sensor.claim", json!({ "sensor": "accelerometer", "count": count }))
            .await;
        Ok(())
    }
    async fn claim_light(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
    async fn release_light(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
    async fn claim_proximity(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
    async fn release_proximity(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

struct Login1SessionBacklight {
    state: SharedFdoState,
    mcp: McpCaller,
}
#[interface(name = "org.freedesktop.login1.Session")]
impl Login1SessionBacklight {
    async fn set_brightness(
        &self,
        subsystem: String,
        name: String,
        brightness: u32,
        #[zbus(object_server)] obj_server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        if subsystem == "leds" && (name.contains("torch") || name.contains("flash")) {
            let enabled = brightness > 0;
            let res = self
                .mcp
                .call_tool("phone.torch.set", json!({ "enabled": enabled }))
                .await
                .map_err(zbus::fdo::Error::Failed)?;
            if let Some(sc) = res.get("structuredContent") {
                if let Ok(t) = serde_json::from_value(sc.clone()) {
                    self.state.write().await.snapshot.torch = t;
                }
            }
            return Ok(());
        }
        if subsystem != "backlight" {
            return Err(zbus::fdo::Error::InvalidArgs(format!("unsupported subsystem '{subsystem}'")));
        }
        let max = self.state.read().await.snapshot.brightness.max.max(1);
        let pct = ((brightness.min(max) as u64 * 100) + (max as u64 / 2)) / (max as u64);
        let res = self
            .mcp
            .call_tool("phone.brightness.set", json!({ "percent": pct as u32 }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        if let Some(sc) = res.get("structuredContent") {
            if let Ok(b) = serde_json::from_value(sc.clone()) {
                self.state.write().await.snapshot.brightness = b;
            }
        }
        if let Ok(iface) = obj_server.interface::<_, AndyDisplay>(PATH_DISPLAY).await {
            let emitter = iface.signal_emitter();
            let d = iface.get().await;
            let _ = d.percent_changed(emitter).await;
            let _ = d.current_changed(emitter).await;
        }
        Ok(())
    }
}

// ============================================================================
// org.freedesktop.ModemManager1 (Modem, Modem3gpp, Simple, Voice, Messaging, Sim, Call, Sms)
// ============================================================================

fn mm_access_tech_bits(tech: &str) -> u32 {
    match tech.trim().to_ascii_uppercase().as_str() {
        "NR" | "5G" => 1 << 15,
        "LTE" | "LTE-CA" | "4G" => 1 << 14,
        "HSPA+" | "HSPAP" | "H+" => 1 << 9,
        "HSPA" | "HSDPA" | "HSUPA" | "H" => 1 << 8,
        "UMTS" | "3G" => 1 << 5,
        "EDGE" | "E" => 1 << 4,
        "GPRS" | "G" => 1 << 3,
        "GSM" | "2G" => 1 << 1,
        _ => 0,
    }
}

fn mm_modem_state(m: &ModemState) -> i32 {
    if m.sim_absent {
        return -1; // MM_MODEM_STATE_FAILED (reason: SIM_MISSING)
    }
    if m.registered {
        if m.data_connected {
            11 // MM_MODEM_STATE_CONNECTED
        } else {
            8 // MM_MODEM_STATE_REGISTERED
        }
    } else if m.sim_ready {
        7 // MM_MODEM_STATE_SEARCHING
    } else {
        6 // MM_MODEM_STATE_ENABLED
    }
}

fn owned_val<T: Into<ZValue<'static>>>(v: T) -> OwnedValue {
    OwnedValue::try_from(v.into()).expect("zvariant conversion")
}

fn extract_str_prop(props: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    let val = props.get(key)?;
    let zv: &ZValue<'_> = val;
    if let ZValue::Str(s) = zv {
        return Some(s.to_string());
    }
    None
}

struct MmRoot;

#[interface(name = "org.freedesktop.ModemManager1")]
impl MmRoot {
    #[zbus(property)]
    async fn version(&self) -> String {
        "1.24.2".into()
    }

    async fn scan_devices(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn set_logging(&self, _level: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn report_kernel_event(
        &self,
        _properties: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn inhibit_device(&self, _uid: String, _inhibit: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

struct MmModem {
    state: SharedFdoState,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem")]
impl MmModem {
    #[zbus(property)]
    async fn sim(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let p = if g.snapshot.modem.sim_absent { "/" } else { PATH_MM_SIM };
        OwnedObjectPath::try_from(p).unwrap()
    }

    #[zbus(property)]
    async fn sim_slots(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        if g.snapshot.modem.sim_absent {
            Vec::new()
        } else {
            vec![OwnedObjectPath::try_from(PATH_MM_SIM).unwrap()]
        }
    }

    #[zbus(property)]
    async fn primary_sim_slot(&self) -> u32 {
        1
    }

    #[zbus(property)]
    async fn bearers(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    #[zbus(property)]
    async fn supported_capabilities(&self) -> Vec<u32> {
        vec![0x4c] // GSM/UMTS | LTE | 5GNR
    }

    #[zbus(property)]
    async fn current_capabilities(&self) -> u32 {
        0x4c
    }

    #[zbus(property)]
    async fn max_bearers(&self) -> u32 {
        1
    }

    #[zbus(property)]
    async fn max_active_bearers(&self) -> u32 {
        1
    }

    #[zbus(property)]
    async fn max_active_multiplexed_bearers(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn manufacturer(&self) -> String {
        "Android".into()
    }

    #[zbus(property)]
    async fn model(&self) -> String {
        "A065".into()
    }

    #[zbus(property)]
    async fn revision(&self) -> String {
        "android-ril".into()
    }

    #[zbus(property)]
    async fn carrier_configuration(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn carrier_configuration_revision(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn hardware_revision(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn device_identifier(&self) -> String {
        "andy-modem-0".into()
    }

    #[zbus(property)]
    async fn device(&self) -> String {
        "/sys/devices/virtual/andy-modem0".into()
    }

    #[zbus(property)]
    async fn physdev(&self) -> String {
        "/sys/devices/virtual/andy-modem0".into()
    }

    #[zbus(property)]
    async fn drivers(&self) -> Vec<String> {
        vec!["andy-ril".into()]
    }

    #[zbus(property)]
    async fn plugin(&self) -> String {
        "andy".into()
    }

    #[zbus(property)]
    async fn primary_port(&self) -> String {
        "ril0".into()
    }

    #[zbus(property)]
    async fn ports(&self) -> Vec<(String, u32)> {
        vec![("ril0".into(), 1)]
    }

    #[zbus(property)]
    async fn equipment_identifier(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn unlock_required(&self) -> u32 {
        1 // MM_MODEM_LOCK_NONE
    }

    #[zbus(property)]
    async fn unlock_retries(&self) -> HashMap<u32, u32> {
        HashMap::new()
    }

    #[zbus(property)]
    async fn state(&self) -> i32 {
        let g = self.state.read().await;
        mm_modem_state(&g.snapshot.modem)
    }

    #[zbus(property)]
    async fn state_failed_reason(&self) -> u32 {
        let g = self.state.read().await;
        if g.snapshot.modem.sim_absent { 2 } else { 0 }
    }

    #[zbus(property)]
    async fn access_technologies(&self) -> u32 {
        let g = self.state.read().await;
        mm_access_tech_bits(&g.snapshot.modem.tech)
    }

    #[zbus(property)]
    async fn signal_quality(&self) -> (u32, bool) {
        let g = self.state.read().await;
        let m = &g.snapshot.modem;
        (m.signal_strength.min(100), m.registered)
    }

    #[zbus(property)]
    async fn own_numbers(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    async fn power_state(&self) -> u32 {
        let g = self.state.read().await;
        if g.snapshot.modem.sim_absent { 2 } else { 3 }
    }

    #[zbus(property)]
    async fn supported_modes(&self) -> Vec<(u32, u32)> {
        vec![(30, 0)] // 2G|3G|4G|5G
    }

    #[zbus(property)]
    async fn current_modes(&self) -> (u32, u32) {
        (30, 0)
    }

    #[zbus(property)]
    async fn supported_bands(&self) -> Vec<u32> {
        vec![0]
    }

    #[zbus(property)]
    async fn current_bands(&self) -> Vec<u32> {
        vec![0]
    }

    #[zbus(property)]
    async fn supported_ip_families(&self) -> u32 {
        7 // IPv4 | IPv6 | IPv4v6
    }

    async fn enable(&self, _enable: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn list_bearers(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    async fn reset(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn set_power_state(&self, _state: u32) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(signal, name = "StateChanged")]
    async fn state_changed_signal(
        emitter: &SignalEmitter<'_>,
        old: i32,
        new: i32,
        reason: u32,
    ) -> zbus::Result<()>;
}

struct MmModem3gpp {
    state: SharedFdoState,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Modem3gpp")]
impl MmModem3gpp {
    #[zbus(property)]
    async fn imei(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn registration_state(&self) -> u32 {
        let g = self.state.read().await;
        if g.snapshot.modem.registered { 1 } else { 0 } // HOME vs IDLE
    }

    #[zbus(property)]
    async fn network_rejection(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    #[zbus(property)]
    async fn operator_code(&self) -> String {
        self.state.read().await.snapshot.modem.operator_code.clone()
    }

    #[zbus(property)]
    async fn operator_name(&self) -> String {
        self.state.read().await.snapshot.modem.operator_name.clone()
    }

    #[zbus(property)]
    async fn enabled_facility_locks(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn subscription_state(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn eps_ue_mode_operation(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn pco(&self) -> Vec<(u32, bool, Vec<u8>)> {
        Vec::new()
    }

    #[zbus(property)]
    async fn initial_eps_bearer(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/").unwrap()
    }

    #[zbus(property)]
    async fn initial_eps_bearer_settings(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    #[zbus(property)]
    async fn packet_service_state(&self) -> u32 {
        let g = self.state.read().await;
        if g.snapshot.modem.registered { 2 } else { 0 }
    }

    #[zbus(property)]
    async fn nr5g_registration_settings(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    async fn register(&self, _operator_id: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn scan(&self) -> Vec<HashMap<String, OwnedValue>> {
        Vec::new()
    }
}

struct MmModemSimple {
    state: SharedFdoState,
    mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Simple")]
impl MmModemSimple {
    async fn get_status(&self) -> HashMap<String, OwnedValue> {
        let g = self.state.read().await;
        let m = &g.snapshot.modem;
        let mut map = HashMap::new();
        map.insert("state".into(), owned_val(mm_modem_state(m) as u32));
        map.insert(
            "signal-quality".into(),
            owned_val((m.signal_strength.min(100), m.registered)),
        );
        map.insert("access-technologies".into(), owned_val(mm_access_tech_bits(&m.tech)));
        map.insert(
            "m3gpp-registration-state".into(),
            owned_val(if m.registered { 1u32 } else { 0u32 }),
        );
        map.insert("m3gpp-operator-code".into(), owned_val(m.operator_code.clone()));
        map.insert("m3gpp-operator-name".into(), owned_val(m.operator_name.clone()));
        map
    }

    async fn connect(
        &self,
        _properties: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let _ = self.mcp.call_tool("phone.modem.data_set", json!({ "enabled": true })).await;
        Ok(OwnedObjectPath::try_from("/").unwrap())
    }

    async fn disconnect(&self, _bearer: OwnedObjectPath) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.modem.data_set", json!({ "enabled": false })).await;
        Ok(())
    }
}

struct MmSim {
    state: SharedFdoState,
}

#[interface(name = "org.freedesktop.ModemManager1.Sim")]
impl MmSim {
    #[zbus(property)]
    async fn active(&self) -> bool {
        let g = self.state.read().await;
        !g.snapshot.modem.sim_absent
    }

    #[zbus(property)]
    async fn sim_identifier(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn imsi(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn eid(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn operator_identifier(&self) -> String {
        self.state.read().await.snapshot.modem.operator_code.clone()
    }

    #[zbus(property)]
    async fn operator_name(&self) -> String {
        self.state.read().await.snapshot.modem.operator_name.clone()
    }

    #[zbus(property)]
    async fn emergency_numbers(&self) -> Vec<String> {
        vec!["112".into(), "911".into()]
    }

    #[zbus(property)]
    async fn preferred_networks(&self) -> Vec<(String, u32)> {
        Vec::new()
    }

    #[zbus(property)]
    async fn gid1(&self) -> Vec<u8> {
        Vec::new()
    }

    #[zbus(property)]
    async fn gid2(&self) -> Vec<u8> {
        Vec::new()
    }

    #[zbus(property)]
    async fn sim_type(&self) -> u32 {
        1 // PHYSICAL
    }

    #[zbus(property)]
    async fn esim_status(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn removability(&self) -> u32 {
        1 // REMOVABLE
    }
}

struct MmCall {
    id: u32,
    state: SharedFdoState,
    mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Call")]
impl MmCall {
    #[zbus(property)]
    async fn state(&self) -> i32 {
        self.state
            .read()
            .await
            .mm_calls
            .get(&self.id)
            .map(|c| c.state)
            .unwrap_or(7)
    }

    #[zbus(property)]
    async fn state_reason(&self) -> i32 {
        self.state
            .read()
            .await
            .mm_calls
            .get(&self.id)
            .map(|c| c.state_reason)
            .unwrap_or(0)
    }

    #[zbus(property)]
    async fn direction(&self) -> i32 {
        self.state
            .read()
            .await
            .mm_calls
            .get(&self.id)
            .map(|c| c.direction)
            .unwrap_or(2)
    }

    #[zbus(property)]
    async fn number(&self) -> String {
        self.state
            .read()
            .await
            .mm_calls
            .get(&self.id)
            .map(|c| c.number.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn multiparty(&self) -> bool {
        false
    }

    #[zbus(property)]
    async fn audio_port(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn audio_format(&self) -> HashMap<String, OwnedValue> {
        HashMap::new()
    }

    async fn start(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let (number, old_state) = {
            let g = self.state.read().await;
            let Some(rec) = g.mm_calls.get(&self.id) else {
                return Err(zbus::fdo::Error::Failed("Call no longer exists".into()));
            };
            (rec.number.clone(), rec.state)
        };
        self.mcp
            .call_tool("phone.call.place", json!({ "number": number }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        {
            let mut g = self.state.write().await;
            if let Some(rec) = g.mm_calls.get_mut(&self.id) {
                rec.state = 1; // DIALING
                rec.state_reason = 1; // OUTGOING_STARTED
                rec.created_at = Instant::now();
            }
        }
        let _ = self.state_changed(&em).await;
        let _ = self.state_reason_changed(&em).await;
        let _ = Self::state_changed_signal(&em, old_state, 1, 1).await;
        Ok(())
    }

    async fn accept(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        self.mcp
            .call_tool("phone.call.answer", json!({}))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        let old = {
            let mut g = self.state.write().await;
            g.last_call_ended_at = Some(Instant::now());
            if let Some(rec) = g.mm_calls.get_mut(&self.id) {
                let prev = rec.state;
                rec.state = 4; // ACTIVE
                rec.state_reason = 3; // ACCEPTED
                prev
            } else {
                0
            }
        };
        let _ = self.state_changed(&em).await;
        let _ = self.state_reason_changed(&em).await;
        let _ = Self::state_changed_signal(&em, old, 4, 3).await;
        Ok(())
    }

    async fn hangup(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.call.hangup", json!({})).await;
        let old = {
            let mut g = self.state.write().await;
            g.last_call_ended_at = Some(Instant::now());
            if let Some(rec) = g.mm_calls.get_mut(&self.id) {
                let prev = rec.state;
                rec.state = 7; // TERMINATED
                rec.state_reason = 4; // TERMINATED
                prev
            } else {
                0
            }
        };
        let _ = self.state_changed(&em).await;
        let _ = self.state_reason_changed(&em).await;
        let _ = Self::state_changed_signal(&em, old, 7, 4).await;
        Ok(())
    }

    async fn deflect(&self, _number: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn join_multiparty(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn leave_multiparty(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn send_dtmf(&self, _dtmf: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(signal, name = "StateChanged")]
    async fn state_changed_signal(
        emitter: &SignalEmitter<'_>,
        old: i32,
        new: i32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn dtmf_received(emitter: &SignalEmitter<'_>, dtmf: &str) -> zbus::Result<()>;
}

struct MmModemVoice {
    state: SharedFdoState,
    mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Voice")]
impl MmModemVoice {
    #[zbus(property)]
    async fn calls(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let mut ids: Vec<u32> = g.mm_calls.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| g.mm_calls.get(&id))
            .filter_map(|c| OwnedObjectPath::try_from(c.path.as_str()).ok())
            .collect()
    }

    #[zbus(property)]
    async fn emergency_only(&self) -> bool {
        let g = self.state.read().await;
        g.snapshot.modem.sim_absent
    }

    async fn list_calls(&self) -> Vec<OwnedObjectPath> {
        self.calls().await
    }

    async fn create_call(
        &self,
        properties: HashMap<String, OwnedValue>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let number = extract_str_prop(&properties, "number")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("Missing 'number' property".into()))?;
        let (id, path) = {
            let mut g = self.state.write().await;
            g.last_call_ended_at = None;
            g.next_mm_call_id += 1;
            let id = g.next_mm_call_id;
            let path = format!("/org/freedesktop/ModemManager1/Call/{id}");
            g.mm_calls.insert(
                id,
                MmCallRecord {
                    id,
                    path: path.clone(),
                    number,
                    direction: 2, // OUTGOING
                    state: 0,     // UNKNOWN until Start()
                    state_reason: 0,
                    created_at: Instant::now(),
                    seen_live_on_modem: false,
                },
            );
            (id, path)
        };
        let obj_path = OwnedObjectPath::try_from(path.as_str())
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        obj.at(
            path.as_str(),
            MmCall {
                id,
                state: self.state.clone(),
                mcp: self.mcp.clone(),
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let _ = self.calls_changed(&em).await;
        let _ = Self::call_added(&em, obj_path.clone()).await;
        Ok(obj_path)
    }

    async fn delete_call(
        &self,
        path: OwnedObjectPath,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let p = path.as_str().to_string();
        let removed = {
            let mut g = self.state.write().await;
            let found = g
                .mm_calls
                .iter()
                .find(|(_, c)| c.path == p)
                .map(|(k, _)| *k);
            if let Some(id) = found {
                g.mm_calls.remove(&id);
                true
            } else {
                false
            }
        };
        if removed {
            let _ = obj.remove::<MmCall, _>(p.as_str()).await;
            let _ = self.calls_changed(&em).await;
            let _ = Self::call_deleted(&em, path).await;
        }
        Ok(())
    }

    async fn hangup_all(
        &self,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.call.hangup", json!({})).await;
        let paths: Vec<(String, i32)> = {
            let mut g = self.state.write().await;
            g.last_call_ended_at = Some(Instant::now());
            let mut out = Vec::new();
            for rec in g.mm_calls.values_mut() {
                if rec.state != 7 {
                    let prev = rec.state;
                    rec.state = 7;
                    rec.state_reason = 4;
                    out.push((rec.path.clone(), prev));
                }
            }
            out
        };
        for (p, prev) in paths {
            if let Ok(iface) = obj.interface::<_, MmCall>(p.as_str()).await {
                let cem = iface.signal_emitter();
                let c = iface.get().await;
                let _ = c.state_changed(cem).await;
                let _ = MmCall::state_changed_signal(cem, prev, 7, 4).await;
            }
        }
        Ok(())
    }

    async fn hold_and_accept(&self) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.call.answer", json!({})).await;
        Ok(())
    }

    async fn hangup_and_accept(&self) -> zbus::fdo::Result<()> {
        let _ = self.mcp.call_tool("phone.call.answer", json!({})).await;
        Ok(())
    }

    async fn transfer(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn call_waiting_setup(&self, _enable: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }

    async fn call_waiting_query(&self) -> bool {
        false
    }

    #[zbus(signal)]
    async fn call_added(emitter: &SignalEmitter<'_>, path: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn call_deleted(emitter: &SignalEmitter<'_>, path: OwnedObjectPath) -> zbus::Result<()>;
}

struct MmSms {
    id: u32,
    state: SharedFdoState,
    mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Sms")]
impl MmSms {
    #[zbus(property)]
    async fn state(&self) -> u32 {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.state)
            .unwrap_or(0)
    }

    #[zbus(property)]
    async fn pdu_type(&self) -> u32 {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.pdu_type)
            .unwrap_or(2)
    }

    #[zbus(property)]
    async fn number(&self) -> String {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.number.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn text(&self) -> String {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.text.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn data(&self) -> Vec<u8> {
        Vec::new()
    }

    #[zbus(property, name = "SMSC")]
    async fn smsc(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn validity(&self) -> (u32, OwnedValue) {
        (0, owned_val(0u32))
    }

    #[zbus(property)]
    async fn class(&self) -> i32 {
        -1
    }

    #[zbus(property)]
    async fn teleservice_id(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn service_category(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn delivery_report_request(&self) -> bool {
        false
    }

    #[zbus(property)]
    async fn message_reference(&self) -> u32 {
        0
    }

    #[zbus(property)]
    async fn timestamp(&self) -> String {
        self.state
            .read()
            .await
            .mm_sms
            .get(&self.id)
            .map(|s| s.timestamp.clone())
            .unwrap_or_default()
    }

    #[zbus(property)]
    async fn discharge_timestamp(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    async fn delivery_state(&self) -> u32 {
        0x100
    }

    #[zbus(property)]
    async fn storage(&self) -> u32 {
        2 // ME
    }

    async fn send(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let (number, text) = {
            let g = self.state.read().await;
            let Some(rec) = g.mm_sms.get(&self.id) else {
                return Err(zbus::fdo::Error::Failed("SMS no longer exists".into()));
            };
            (rec.number.clone(), rec.text.clone())
        };
        {
            let mut g = self.state.write().await;
            if let Some(rec) = g.mm_sms.get_mut(&self.id) {
                rec.state = 4; // SENDING
            }
        }
        let _ = self.state_changed(&em).await;
        self.mcp
            .call_tool("phone.sms.send", json!({ "number": number, "text": text }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        {
            let mut g = self.state.write().await;
            if let Some(rec) = g.mm_sms.get_mut(&self.id) {
                rec.state = 5; // SENT
            }
        }
        let _ = self.state_changed(&em).await;
        Ok(())
    }

    async fn store(&self, _storage: u32) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

struct MmModemMessaging {
    state: SharedFdoState,
    mcp: McpCaller,
}

#[interface(name = "org.freedesktop.ModemManager1.Modem.Messaging")]
impl MmModemMessaging {
    #[zbus(property)]
    async fn messages(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let mut ids: Vec<u32> = g.mm_sms.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| g.mm_sms.get(&id))
            .filter_map(|s| OwnedObjectPath::try_from(s.path.as_str()).ok())
            .collect()
    }

    #[zbus(property)]
    async fn supported_storages(&self) -> Vec<u32> {
        vec![2] // ME
    }

    #[zbus(property)]
    async fn default_storage(&self) -> u32 {
        2
    }

    async fn list(&self) -> Vec<OwnedObjectPath> {
        self.messages().await
    }

    async fn create(
        &self,
        properties: HashMap<String, OwnedValue>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let number = extract_str_prop(&properties, "number")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("Missing 'number' property".into()))?;
        let text = extract_str_prop(&properties, "text").unwrap_or_default();
        let (id, path) = {
            let mut g = self.state.write().await;
            g.next_mm_sms_id += 1;
            let id = g.next_mm_sms_id;
            let path = format!("/org/freedesktop/ModemManager1/SMS/{id}");
            g.mm_sms.insert(
                id,
                MmSmsRecord {
                    id,
                    path: path.clone(),
                    number,
                    text,
                    state: 0,    // UNKNOWN until Send()
                    pdu_type: 2, // SUBMIT
                    timestamp: String::new(),
                },
            );
            (id, path)
        };
        let obj_path = OwnedObjectPath::try_from(path.as_str())
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        obj.at(
            path.as_str(),
            MmSms {
                id,
                state: self.state.clone(),
                mcp: self.mcp.clone(),
            },
        )
        .await
        .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let _ = self.messages_changed(&em).await;
        let _ = Self::added(&em, obj_path.clone(), false).await;
        Ok(obj_path)
    }

    async fn delete(
        &self,
        path: OwnedObjectPath,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let p = path.as_str().to_string();
        let removed = {
            let mut g = self.state.write().await;
            let found = g
                .mm_sms
                .iter()
                .find(|(_, s)| s.path == p)
                .map(|(k, _)| *k);
            if let Some(id) = found {
                g.mm_sms.remove(&id);
                true
            } else {
                false
            }
        };
        if removed {
            let _ = obj.remove::<MmSms, _>(p.as_str()).await;
            let _ = self.messages_changed(&em).await;
            let _ = Self::deleted(&em, path).await;
        }
        Ok(())
    }

    async fn set_default_storage(&self, _storage: u32) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(signal)]
    async fn added(
        emitter: &SignalEmitter<'_>,
        path: OwnedObjectPath,
        received: bool,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn deleted(emitter: &SignalEmitter<'_>, path: OwnedObjectPath) -> zbus::Result<()>;
}

struct CallAudioDaemon {
    state: SharedFdoState,
    mcp: McpCaller,
}

#[interface(name = "org.mobian_project.CallAudio")]
impl CallAudioDaemon {
    #[zbus(property)]
    async fn audio_mode(&self) -> u32 {
        self.state.read().await.call_audio_mode
    }

    #[zbus(property)]
    async fn speaker_state(&self) -> u32 {
        u32::from(self.state.read().await.call_speaker_enabled)
    }

    #[zbus(property)]
    async fn mic_state(&self) -> u32 {
        u32::from(!self.state.read().await.call_mic_muted)
    }

    async fn select_mode(
        &self,
        mode: u32,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        {
            let mut g = self.state.write().await;
            g.call_audio_mode = mode;
            if mode == 0 {
                g.call_speaker_enabled = false;
                g.call_mic_muted = false;
            }
        }
        if mode == 0 {
            let _ = self
                .mcp
                .call_tool("phone.call.audio", json!({ "speaker": false, "muted": false }))
                .await;
        }
        let _ = self.audio_mode_changed(&em).await;
        let _ = self.speaker_state_changed(&em).await;
        let _ = self.mic_state_changed(&em).await;
        Ok(true)
    }

    async fn enable_speaker(
        &self,
        enable: bool,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        let _ = self
            .mcp
            .call_tool("phone.call.audio", json!({ "speaker": enable }))
            .await;
        self.state.write().await.call_speaker_enabled = enable;
        let _ = self.speaker_state_changed(&em).await;
        Ok(true)
    }

    async fn mute_mic(
        &self,
        mute: bool,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<bool> {
        let _ = self
            .mcp
            .call_tool("phone.call.audio", json!({ "muted": mute }))
            .await;
        self.state.write().await.call_mic_muted = mute;
        let _ = self.mic_state_changed(&em).await;
        Ok(true)
    }
}

pub struct FdoBridgeHandle {
    pub connection: Connection,
    pub next_notif_id: Arc<AtomicU32>,
    state: SharedFdoState,
    mcp: McpCaller,
    registered_bt_paths: Mutex<HashSet<String>>,
    registered_ap_count: Mutex<usize>,
    registered_settings_count: Mutex<usize>,
    forwarded_android_notifs: Mutex<HashMap<String, u32>>,
}

impl FdoBridgeHandle {
    pub async fn register(
        connection: Connection,
        state: SharedFdoState,
        mcp: McpCaller,
        claim_names: bool,
    ) -> Result<Self, String> {
        let next_notif_id = Arc::new(AtomicU32::new(1));
        let obj = connection.object_server();

        obj.at(PATH_BLUEZ_ROOT, ObjectManager).await.map_err(|e| e.to_string())?;
        obj.at(PATH_UPOWER, UPowerRoot { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_UPOWER_DISPLAY, UPowerDisplayDevice { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM, NetworkManagerRoot { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM_SETTINGS, NmSettings { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM_WIFI_DEV, NmDevice { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM_WIFI_DEV, NmWirelessDevice { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM_ACTIVE_CONN, NmActiveConnection { state: state.clone() }).await.map_err(|e| e.to_string())?;
        let init_ap_len = effective_wifi_networks(&state.read().await.snapshot.wifi).len();
        for idx in 0..init_ap_len {
            let p = nm_ap_object_path(idx);
            obj.at(p.as_str(), NmAccessPoint { index: idx, state: state.clone() }).await.map_err(|e| e.to_string())?;
        }
        obj.at(PATH_BLUEZ_ADAPTER, BluezAdapter { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NOTIFICATIONS, FreedesktopNotifications { state: state.clone(), mcp: mcp.clone(), next_id: next_notif_id.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NOTIFICATIONS, AndyNotificationsExt { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_DISPLAY, AndyDisplay { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_LOGIN1_SESSION, Login1SessionBacklight { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM, ObjectManager).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM, MmRoot).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModem { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModem3gpp { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModemSimple { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModemVoice { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModemMessaging { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_SIM, MmSim { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_CALL_AUDIO, CallAudioDaemon { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_SENSOR_PROXY, HadessSensorProxy { state: state.clone(), mcp: mcp.clone() }).await.map_err(|e| e.to_string())?;

        if claim_names {
            // Do NOT claim `org.freedesktop.Notifications` here: the Linux desktop shell
            // (omamobile/Quickshell, mako, dunst, Plasma, Phosh) owns `org.freedesktop.Notifications`
            // natively so toasts, notification shade, unread badge and Glance lockscreen work
            // unmodified. `andyd` exports `org.andy.Notifications` for CLI/MCP inspection and
            // forwards incoming Android notifications AS A CLIENT to `org.freedesktop.Notifications`.
            for name in [
                "org.freedesktop.UPower",
                "org.freedesktop.NetworkManager",
                "org.freedesktop.ModemManager1",
                "org.mobian_project.CallAudio",
                "net.hadess.SensorProxy",
                "org.bluez",
                "org.andy.Notifications",
                "org.andy.Display",
                "org.freedesktop.login1",
            ] {
                let _ = connection.request_name(name).await;
            }
        }

        Ok(Self {
            connection,
            next_notif_id,
            state,
            mcp,
            registered_bt_paths: Mutex::new(HashSet::new()),
            registered_ap_count: Mutex::new(init_ap_len),
            registered_settings_count: Mutex::new(0),
            forwarded_android_notifs: Mutex::new(HashMap::new()),
        })
    }

    pub async fn emit_sensor(&self) {
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, HadessSensorProxy>(PATH_SENSOR_PROXY).await {
            let em = iface.signal_emitter();
            let s = iface.get().await;
            let _ = s.has_accelerometer_changed(em).await;
            let _ = s.accelerometer_orientation_changed(em).await;
            let _ = s.accelerometer_tilt_changed(em).await;
        }
    }

    pub async fn emit_orientation_hints(&self) {
        let payload = {
            let g = self.state.read().await;
            serde_json::to_string(&g.app_orientation_hints).unwrap_or_else(|_| "{}".into())
        };
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, AndyDisplay>(PATH_DISPLAY).await {
            let em = iface.signal_emitter();
            let d = iface.get().await;
            let _ = d.app_orientation_hints_changed(em).await;
            let _ = AndyDisplay::orientation_hints_changed(em, &payload).await;
        }
    }

    pub async fn emit_battery(&self) {
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, UPowerRoot>(PATH_UPOWER).await {
            let _ = iface.get().await.on_battery_changed(iface.signal_emitter()).await;
        }
        if let Ok(iface) = obj.interface::<_, UPowerDisplayDevice>(PATH_UPOWER_DISPLAY).await {
            let em = iface.signal_emitter();
            let d = iface.get().await;
            let _ = d.percentage_changed(em).await;
            let _ = d.state_changed(em).await;
        }
    }

    pub async fn emit_wifi(&self) {
        let obj = self.connection.object_server();
        let (ap_len, saved_len) = {
            let g = self.state.read().await;
            (
                effective_wifi_networks(&g.snapshot.wifi).len(),
                effective_saved_networks(&g.snapshot.wifi).len(),
            )
        };

        // Sync dynamic AccessPoint objects and emit AccessPointAdded / AccessPointRemoved.
        {
            let mut prev = self.registered_ap_count.lock().await;
            let wifi_iface = obj.interface::<_, NmWirelessDevice>(PATH_NM_WIFI_DEV).await.ok();
            if ap_len > *prev {
                for idx in *prev..ap_len {
                    let p = nm_ap_object_path(idx);
                    let _ = obj
                        .at(p.as_str(), NmAccessPoint { index: idx, state: self.state.clone() })
                        .await;
                    if let (Some(iface), Ok(op)) = (&wifi_iface, OwnedObjectPath::try_from(p)) {
                        let _ = NmWirelessDevice::access_point_added(iface.signal_emitter(), op).await;
                    }
                }
            } else if ap_len < *prev {
                for idx in (ap_len..*prev).rev() {
                    let p = nm_ap_object_path(idx);
                    let _ = obj.remove::<NmAccessPoint, _>(p.as_str()).await;
                    if let (Some(iface), Ok(op)) = (&wifi_iface, OwnedObjectPath::try_from(p)) {
                        let _ = NmWirelessDevice::access_point_removed(iface.signal_emitter(), op).await;
                    }
                }
            }
            *prev = ap_len;
        }

        // Sync dynamic Settings.Connection objects.
        {
            let mut prev_s = self.registered_settings_count.lock().await;
            let settings_iface = obj.interface::<_, NmSettings>(PATH_NM_SETTINGS).await.ok();
            if saved_len > *prev_s {
                for idx in *prev_s..saved_len {
                    let p = nm_settings_conn_path(idx);
                    let _ = obj
                        .at(
                            p.as_str(),
                            NmSettingsConnection {
                                index: idx,
                                state: self.state.clone(),
                                mcp: self.mcp.clone(),
                            },
                        )
                        .await;
                    if let (Some(iface), Ok(op)) = (&settings_iface, OwnedObjectPath::try_from(p)) {
                        let _ = NmSettings::new_connection(iface.signal_emitter(), op).await;
                    }
                }
            } else if saved_len < *prev_s {
                for idx in (saved_len..*prev_s).rev() {
                    let p = nm_settings_conn_path(idx);
                    let _ = obj.remove::<NmSettingsConnection, _>(p.as_str()).await;
                    if let (Some(iface), Ok(op)) = (&settings_iface, OwnedObjectPath::try_from(p)) {
                        let _ = NmSettings::connection_removed(iface.signal_emitter(), op).await;
                    }
                }
            }
            *prev_s = saved_len;
        }

        emit_wifi_state_signals(obj).await;
        for idx in 0..ap_len {
            let p = nm_ap_object_path(idx);
            if let Ok(iface) = obj.interface::<_, NmAccessPoint>(p.as_str()).await {
                let em = iface.signal_emitter();
                let ap = iface.get().await;
                let _ = ap.ssid_changed(em).await;
                let _ = ap.strength_changed(em).await;
                let _ = ap.flags_changed(em).await;
                let _ = ap.wpa_flags_changed(em).await;
                let _ = ap.rsn_flags_changed(em).await;
            }
        }
    }

    pub async fn emit_bluetooth(&self, state: &SharedFdoState) {
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, BluezAdapter>(PATH_BLUEZ_ADAPTER).await {
            let em = iface.signal_emitter();
            let a = iface.get().await;
            let _ = a.powered_changed(em).await;
            let _ = a.discovering_changed(em).await;
        }
        let devices = state.read().await.snapshot.bluetooth.devices.clone();
        let mut reg = self.registered_bt_paths.lock().await;
        let mut active = HashSet::new();
        for dev in &devices {
            let Some(path) = bluez_device_object_path(&dev.address) else { continue };
            active.insert(path.clone());
            if !reg.contains(&path) {
                let _ = obj.at(path.as_str(), BluezDevice { address: dev.address.clone(), state: state.clone() }).await;
                if dev.battery_percentage >= 0 {
                    let _ = obj.at(path.as_str(), BluezBattery { address: dev.address.clone(), state: state.clone() }).await;
                }
                reg.insert(path);
            }
        }
        let stale: Vec<String> = reg.iter().filter(|p| !active.contains(*p)).cloned().collect();
        for p in stale {
            let _ = obj.remove::<BluezDevice, _>(p.as_str()).await;
            let _ = obj.remove::<BluezBattery, _>(p.as_str()).await;
            reg.remove(&p);
        }
    }

    pub async fn emit_brightness(&self) {
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, AndyDisplay>(PATH_DISPLAY).await {
            let em = iface.signal_emitter();
            let d = iface.get().await;
            let _ = d.percent_changed(em).await;
            let _ = d.current_changed(em).await;
        }
    }

    pub async fn sync_modem_call_state(
        &self,
        state: &SharedFdoState,
        call_state: &str,
        incoming_number: &str,
    ) {
        let obj = self.connection.object_server();
        match call_state {
            "ringing-in" => {
                let new_call = {
                    let mut g = state.write().await;
                    g.last_call_ended_at = None;
                    let already_ringing = g
                        .mm_calls
                        .values()
                        .any(|c| c.state == 3 && c.direction == 1);
                    if already_ringing {
                        for rec in g.mm_calls.values_mut() {
                            if rec.state == 3 && rec.direction == 1 {
                                rec.seen_live_on_modem = true;
                            }
                        }
                        None
                    } else {
                        g.next_mm_call_id += 1;
                        let id = g.next_mm_call_id;
                        let path = format!("/org/freedesktop/ModemManager1/Call/{id}");
                        let number = if incoming_number.is_empty() {
                            "Unknown".to_string()
                        } else {
                            incoming_number.to_string()
                        };
                        g.mm_calls.insert(
                            id,
                            MmCallRecord {
                                id,
                                path: path.clone(),
                                number,
                                direction: 1, // INCOMING
                                state: 3,     // RINGING_IN
                                state_reason: 2, // INCOMING_NEW
                                created_at: Instant::now(),
                                seen_live_on_modem: true,
                            },
                        );
                        Some((id, path))
                    }
                };
                if let Some((id, path)) = new_call {
                    let _ = obj
                        .at(
                            path.as_str(),
                            MmCall {
                                id,
                                state: state.clone(),
                                mcp: self.mcp.clone(),
                            },
                        )
                        .await;
                    if let (Ok(iface), Ok(op)) = (
                        obj.interface::<_, MmModemVoice>(PATH_MM_MODEM).await,
                        OwnedObjectPath::try_from(path.as_str()),
                    ) {
                        let em = iface.signal_emitter();
                        let v = iface.get().await;
                        let _ = v.calls_changed(em).await;
                        let _ = MmModemVoice::call_added(em, op).await;
                    }
                }
            }
            "dialing" | "ringing-out" => {
                let target_state = if call_state == "ringing-out" { 2 } else { 1 };
                let (new_call, updates) = {
                    let mut g = state.write().await;
                    let mut updates = Vec::new();
                    let mut has_live = false;
                    for rec in g.mm_calls.values_mut() {
                        if rec.state != 7 {
                            has_live = true;
                            rec.seen_live_on_modem = true;
                            if rec.direction == 2 && (rec.state == 0 || (rec.state == 1 && target_state == 2)) {
                                let prev = rec.state;
                                rec.state = target_state;
                                rec.state_reason = 1; // OUTGOING_STARTED
                                updates.push((rec.path.clone(), prev, target_state, 1u32));
                            }
                        }
                    }
                    let cooling_down = g
                        .last_call_ended_at
                        .map(|t| t.elapsed() < Duration::from_secs(4))
                        .unwrap_or(false);
                    let created = if !has_live && !cooling_down {
                        g.next_mm_call_id += 1;
                        let id = g.next_mm_call_id;
                        let path = format!("/org/freedesktop/ModemManager1/Call/{id}");
                        let number = if incoming_number.is_empty() {
                            "Unknown".to_string()
                        } else {
                            incoming_number.to_string()
                        };
                        g.mm_calls.insert(
                            id,
                            MmCallRecord {
                                id,
                                path: path.clone(),
                                number,
                                direction: 2, // OUTGOING
                                state: target_state,
                                state_reason: 1,
                                created_at: Instant::now(),
                                seen_live_on_modem: true,
                            },
                        );
                        Some((id, path))
                    } else {
                        None
                    };
                    (created, updates)
                };
                if let Some((id, path)) = new_call {
                    let _ = obj
                        .at(
                            path.as_str(),
                            MmCall {
                                id,
                                state: state.clone(),
                                mcp: self.mcp.clone(),
                            },
                        )
                        .await;
                    if let (Ok(iface), Ok(op)) = (
                        obj.interface::<_, MmModemVoice>(PATH_MM_MODEM).await,
                        OwnedObjectPath::try_from(path.as_str()),
                    ) {
                        let em = iface.signal_emitter();
                        let v = iface.get().await;
                        let _ = v.calls_changed(em).await;
                        let _ = MmModemVoice::call_added(em, op).await;
                    }
                }
                for (p, prev, next, reason) in updates {
                    if let Ok(iface) = obj.interface::<_, MmCall>(p.as_str()).await {
                        let cem = iface.signal_emitter();
                        let c = iface.get().await;
                        let _ = c.state_changed(cem).await;
                        let _ = c.state_reason_changed(cem).await;
                        let _ = MmCall::state_changed_signal(cem, prev, next, reason).await;
                    }
                }
            }
            "active" | "held" => {
                let (target_state, target_reason) = if call_state == "held" {
                    (5, 0u32)
                } else {
                    (4, 3u32) // ACTIVE, ACCEPTED
                };
                let (new_call, updates) = {
                    let mut g = state.write().await;
                    let mut updates = Vec::new();
                    let mut has_live = false;
                    for rec in g.mm_calls.values_mut() {
                        if rec.state != 7 {
                            has_live = true;
                            rec.seen_live_on_modem = true;
                            if rec.state != target_state {
                                let prev = rec.state;
                                rec.state = target_state;
                                rec.state_reason = target_reason as i32;
                                updates.push((rec.path.clone(), prev, target_state, target_reason));
                            }
                        }
                    }
                    let cooling_down = g
                        .last_call_ended_at
                        .map(|t| t.elapsed() < Duration::from_secs(4))
                        .unwrap_or(false);
                    let created = if !has_live && !cooling_down {
                        g.next_mm_call_id += 1;
                        let id = g.next_mm_call_id;
                        let path = format!("/org/freedesktop/ModemManager1/Call/{id}");
                        let number = if incoming_number.is_empty() {
                            "Unknown".to_string()
                        } else {
                            incoming_number.to_string()
                        };
                        g.mm_calls.insert(
                            id,
                            MmCallRecord {
                                id,
                                path: path.clone(),
                                number,
                                direction: 2,
                                state: target_state,
                                state_reason: target_reason as i32,
                                created_at: Instant::now(),
                                seen_live_on_modem: true,
                            },
                        );
                        Some((id, path))
                    } else {
                        None
                    };
                    (created, updates)
                };
                if let Some((id, path)) = new_call {
                    let _ = obj
                        .at(
                            path.as_str(),
                            MmCall {
                                id,
                                state: state.clone(),
                                mcp: self.mcp.clone(),
                            },
                        )
                        .await;
                    if let (Ok(iface), Ok(op)) = (
                        obj.interface::<_, MmModemVoice>(PATH_MM_MODEM).await,
                        OwnedObjectPath::try_from(path.as_str()),
                    ) {
                        let em = iface.signal_emitter();
                        let v = iface.get().await;
                        let _ = v.calls_changed(em).await;
                        let _ = MmModemVoice::call_added(em, op).await;
                    }
                }
                for (p, prev, next, reason) in updates {
                    if let Ok(iface) = obj.interface::<_, MmCall>(p.as_str()).await {
                        let cem = iface.signal_emitter();
                        let c = iface.get().await;
                        let _ = c.state_changed(cem).await;
                        let _ = c.state_reason_changed(cem).await;
                        let _ = MmCall::state_changed_signal(cem, prev, next, reason).await;
                    }
                }
            }
            "idle" => {
                let ended: Vec<(String, i32)> = {
                    let mut g = state.write().await;
                    let mut out = Vec::new();
                    for rec in g.mm_calls.values_mut() {
                        if rec.state != 7
                            && rec.state != 0
                            && (rec.direction == 1
                                || rec.seen_live_on_modem
                                || rec.created_at.elapsed() >= Duration::from_secs(10))
                        {
                            let prev = rec.state;
                            rec.state = 7; // TERMINATED
                            rec.state_reason = 4;
                            out.push((rec.path.clone(), prev));
                        }
                    }
                    if !out.is_empty() {
                        g.last_call_ended_at = Some(Instant::now());
                    }
                    out
                };
                for (p, prev) in ended {
                    if let Ok(iface) = obj.interface::<_, MmCall>(p.as_str()).await {
                        let cem = iface.signal_emitter();
                        let c = iface.get().await;
                        let _ = c.state_changed(cem).await;
                        let _ = c.state_reason_changed(cem).await;
                        let _ = MmCall::state_changed_signal(cem, prev, 7, 4).await;
                    }
                }
            }
            _ => {}
        }
    }

    pub async fn deliver_incoming_sms(
        &self,
        state: &SharedFdoState,
        number: String,
        text: String,
        timestamp: String,
    ) {
        let obj = self.connection.object_server();
        let (id, path) = {
            let mut g = state.write().await;
            g.next_mm_sms_id += 1;
            let id = g.next_mm_sms_id;
            let path = format!("/org/freedesktop/ModemManager1/SMS/{id}");
            g.mm_sms.insert(
                id,
                MmSmsRecord {
                    id,
                    path: path.clone(),
                    number,
                    text,
                    pdu_type: 1, // DELIVER
                    state: 3,    // RECEIVED
                    timestamp,
                },
            );
            (id, path)
        };
        let _ = obj
            .at(
                path.as_str(),
                MmSms {
                    id,
                    state: state.clone(),
                    mcp: self.mcp.clone(),
                },
            )
            .await;
        if let (Ok(iface), Ok(op)) = (
            obj.interface::<_, MmModemMessaging>(PATH_MM_MODEM).await,
            OwnedObjectPath::try_from(path.as_str()),
        ) {
            let em = iface.signal_emitter();
            let m = iface.get().await;
            let _ = m.messages_changed(em).await;
            let _ = MmModemMessaging::added(em, op, true).await;
        }
    }

    pub async fn emit_modem(&self) {
        let obj = self.connection.object_server();
        let (prev_state, new_state) = {
            let mut g = self.state.write().await;
            let next = mm_modem_state(&g.snapshot.modem);
            let prev = g.last_mm_state;
            g.last_mm_state = next;
            (prev, next)
        };
        if let Ok(iface) = obj.interface::<_, MmModem>(PATH_MM_MODEM).await {
            let em = iface.signal_emitter();
            let m = iface.get().await;
            let _ = m.state_changed(em).await;
            let _ = m.state_failed_reason_changed(em).await;
            let _ = m.access_technologies_changed(em).await;
            let _ = m.signal_quality_changed(em).await;
            let _ = m.power_state_changed(em).await;
            let _ = m.sim_changed(em).await;
            if prev_state != new_state {
                let _ = MmModem::state_changed_signal(em, prev_state, new_state, 0).await;
            }
        }
        if let Ok(iface) = obj.interface::<_, MmModem3gpp>(PATH_MM_MODEM).await {
            let em = iface.signal_emitter();
            let gpp = iface.get().await;
            let _ = gpp.registration_state_changed(em).await;
            let _ = gpp.operator_code_changed(em).await;
            let _ = gpp.operator_name_changed(em).await;
            let _ = gpp.packet_service_state_changed(em).await;
        }
        if let Ok(iface) = obj.interface::<_, MmModemVoice>(PATH_MM_MODEM).await {
            let em = iface.signal_emitter();
            let v = iface.get().await;
            let _ = v.emergency_only_changed(em).await;
        }
        if let Ok(iface) = obj.interface::<_, MmSim>(PATH_MM_SIM).await {
            let em = iface.signal_emitter();
            let s = iface.get().await;
            let _ = s.active_changed(em).await;
            let _ = s.operator_identifier_changed(em).await;
            let _ = s.operator_name_changed(em).await;
        }
    }

    pub async fn emit_notifications(&self, closed_ids: &[u32], active_json: &str) {
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, FreedesktopNotifications>(PATH_NOTIFICATIONS).await {
            let em = iface.signal_emitter();
            for &id in closed_ids {
                let _ = FreedesktopNotifications::notification_closed(em, id, 2).await;
            }
        }
        if let Ok(iface) = obj.interface::<_, AndyNotificationsExt>(PATH_NOTIFICATIONS).await {
            let em = iface.signal_emitter();
            let ext = iface.get().await;
            let _ = ext.active_json_changed(em).await;
            let _ = ext.unread_count_changed(em).await;
            let _ = AndyNotificationsExt::notifications_updated(em, active_json).await;
        }
        self.forward_android_notifications().await;
    }

    /// Forward active Android notifications from `AndyAgentCore` as a D-Bus client to the
    /// running Linux desktop shell's `org.freedesktop.Notifications` server (e.g. omamobile
    /// Quickshell), and close shell notifications whose Android counterpart was dismissed.
    /// Returns `true` if any notification failed to deliver (e.g. desktop shell not yet on D-Bus)
    /// and a deferred retry should be armed; `false` when fully synced.
    pub async fn forward_android_notifications(&self) -> bool {
        let (items, apps) = {
            let guard = self.state.read().await;
            (
                guard.snapshot.notifications.clone(),
                guard.snapshot.apps.clone(),
            )
        };
        let active_ids: HashSet<String> = items.iter().map(|n| n.id.clone()).collect();

        let proxy = match zbus::Proxy::new(
            &self.connection,
            "org.freedesktop.Notifications",
            PATH_NOTIFICATIONS,
            "org.freedesktop.Notifications",
        )
        .await
        {
            Ok(p) => p,
            Err(_) => return !items.is_empty(),
        };

        let mut fwd = self.forwarded_android_notifs.lock().await;
        let mut needs_retry = false;

        // 1. Close notifications that are no longer active on Android.
        let removed: Vec<(String, u32)> = fwd
            .iter()
            .filter(|(aid, _)| !active_ids.contains(*aid))
            .map(|(aid, did)| (aid.clone(), *did))
            .collect();
        for (aid, shell_id) in removed {
            let _: Result<(), _> = proxy.call("CloseNotification", &(shell_id,)).await;
            fwd.remove(&aid);
        }

        // 2. Deliver newly-seen Android notifications to the desktop shell (skipping our own
        //    Linux-originated notifications to prevent echo loops).
        for item in &items {
            if fwd.contains_key(&item.id) || item.package_name.starts_with("org.andy.linux") {
                continue;
            }
            if item.title.trim().is_empty() && item.text.trim().is_empty() {
                continue;
            }
            let (app_name, summary) =
                format_android_notification_display(&item.package_name, &item.title, &apps);
            let desktop_id = format!("andy-android-{}", item.package_name);
            let app_icon = std::env::var_os("HOME")
                .map(|h| {
                    PathBuf::from(h)
                        .join(".local/share/icons")
                        .join(format!("{desktop_id}.png"))
                })
                .filter(|p| p.is_file())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| desktop_id.clone());
            let exec_argv = serde_json::to_string(&vec![
                "andy",
                "notifications",
                "open",
                item.id.as_str(),
                item.package_name.as_str(),
            ])
            .unwrap_or_default();
            let actions: Vec<String> = vec!["default".into(), "Open".into()];
            let mut hints: HashMap<String, ZValue<'_>> = HashMap::new();
            hints.insert("desktop-entry".into(), ZValue::from(desktop_id.clone()));
            if !exec_argv.is_empty() {
                hints.insert("omarchy-exec-argv".into(), ZValue::from(exec_argv));
            }
            let res: Result<u32, _> = proxy
                .call(
                    "Notify",
                    &(
                        app_name,
                        0u32,
                        app_icon,
                        summary,
                        item.text.clone(),
                        actions,
                        hints,
                        -1i32,
                    ),
                )
                .await;
            if let Ok(shell_id) = res {
                fwd.insert(item.id.clone(), shell_id);
            } else {
                needs_retry = true;
            }
        }
        needs_retry
    }
}

/// Format a forwarded Android notification's `(app_name, summary)` so every Linux
/// lockscreen and notification center clearly identifies BOTH the originating app
/// and whether it came from an Android app (`[Android]`) vs. native Linux telephony.
pub fn format_android_notification_display(
    package_name: &str,
    title: &str,
    apps: &[LaunchableApp],
) -> (String, String) {
    let trimmed_title = title.trim();
    match package_name {
        "com.android.server.telecom" | "com.android.phone" | "com.android.dialer" => {
            let summary = if trimmed_title.is_empty() || trimmed_title.eq_ignore_ascii_case("Phone")
            {
                "Phone".to_string()
            } else {
                format!("Phone · {trimmed_title}")
            };
            return ("Phone".to_string(), summary);
        }
        "com.android.messaging" | "com.android.mms" => {
            let summary =
                if trimmed_title.is_empty() || trimmed_title.eq_ignore_ascii_case("Messages") {
                    "Messages".to_string()
                } else {
                    format!("Messages · {trimmed_title}")
                };
            return ("Messages".to_string(), summary);
        }
        _ => {}
    }

    let app_label = apps
        .iter()
        .find(|a| a.package_name == package_name)
        .map(|a| a.label.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if package_name == "android" {
                "Android System".to_string()
            } else {
                let raw = package_name
                    .rsplit('.')
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(package_name);
                let mut chars = raw.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => package_name.to_string(),
                }
            }
        });

    let tagged_app = if app_label.eq_ignore_ascii_case("Android System") {
        "Android System".to_string()
    } else {
        format!("{app_label} [Android]")
    };
    let summary = if trimmed_title.is_empty() || trimmed_title.eq_ignore_ascii_case(&app_label) {
        tagged_app.clone()
    } else {
        format!("{tagged_app} · {trimmed_title}")
    };
    (tagged_app, summary)
}

#[derive(Debug, Clone)]
pub struct FdoStreamConfig {
    pub mcp_socket: PathBuf,
    pub applications_dir: Option<PathBuf>,
    pub linuxd_socket: Option<PathBuf>,
}

async fn forward_dns_to_linuxd(linuxd_socket: &Path, dns_servers: &[String]) {
    if dns_servers.is_empty() {
        return;
    }
    if let Ok(mut stream) = UnixStream::connect(linuxd_socket).await {
        let payload = json!({ "cmd": "dns_update", "servers": dns_servers });
        let _ = stream.write_all(format!("{payload}\n").as_bytes()).await;
        let _ = stream.flush().await;
    }
}

pub async fn process_mcp_event_line(
    line: &str,
    state: &SharedFdoState,
    dbus: &FdoBridgeHandle,
    cfg: &FdoStreamConfig,
) -> Result<(), String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let msg: Value = serde_json::from_str(trimmed).map_err(|e| format!("bad JSON: {e}"))?;
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return Ok(());
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "notifications/phone.state" => {
            let snap: SystemSnapshot = serde_json::from_value(params).map_err(|e| e.to_string())?;
            let apps = snap.apps.clone();
            let dns = snap.dns_servers.clone();
            let call_state = snap.modem.call_state.clone();
            let incoming_num = snap.modem.incoming_number.clone();
            let (closed, active_json) = {
                let mut g = state.write().await;
                let notifs = snap.notifications.clone();
                g.snapshot = snap;
                let c = g.sync_notifications(notifs, &dbus.next_notif_id);
                g.events_processed += 1;
                let j = serde_json::to_string(&g.snapshot.notifications).unwrap_or_else(|_| "[]".into());
                (c, j)
            };
            if let Some(dir) = &cfg.applications_dir {
                hydrate_android_app_icons(dir, &apps, &dbus.mcp).await;
                let _ = sync_android_desktop_entries(dir, &apps);
            }
            if let Some(sock) = &cfg.linuxd_socket {
                forward_dns_to_linuxd(sock, &dns).await;
            }
            dbus.emit_battery().await;
            dbus.emit_wifi().await;
            dbus.emit_bluetooth(state).await;
            dbus.emit_brightness().await;
            dbus.emit_sensor().await;
            dbus.sync_modem_call_state(state, &call_state, &incoming_num).await;
            dbus.emit_modem().await;
            dbus.emit_notifications(&closed, &active_json).await;
        }
        "notifications/phone.event" => {
            let Some(kind) = params.get("kind").and_then(Value::as_str) else {
                return Ok(());
            };
            let data = params.get("data").cloned().unwrap_or(Value::Null);
            match kind {
                "battery_changed" => {
                    if let Ok(b) = serde_json::from_value(data) {
                        let mut g = state.write().await;
                        g.snapshot.battery = b;
                        g.events_processed += 1;
                        drop(g);
                        dbus.emit_battery().await;
                    }
                }
                "wifi_changed" => {
                    if let Ok(mut w) = serde_json::from_value::<WifiState>(data) {
                        let mut g = state.write().await;
                        if let Some((held_enabled, until)) = g.wifi_enabled_hold {
                            if Instant::now() < until {
                                w.enabled = held_enabled;
                                if !held_enabled {
                                    w.connected = false;
                                    w.state = 20;
                                    w.connectivity = 1;
                                    w.ssid.clear();
                                    w.networks.clear();
                                } else if w.state < 30 {
                                    w.state = 30;
                                }
                            } else {
                                g.wifi_enabled_hold = None;
                            }
                        }
                        g.snapshot.wifi = w;
                        g.events_processed += 1;
                        drop(g);
                        dbus.emit_wifi().await;
                    }
                }
                "bluetooth_changed" => {
                    if let Ok(bt) = serde_json::from_value(data) {
                        let mut g = state.write().await;
                        g.snapshot.bluetooth = bt;
                        g.events_processed += 1;
                        drop(g);
                        dbus.emit_bluetooth(state).await;
                    }
                }
                "brightness_changed" => {
                    if let Ok(b) = serde_json::from_value(data) {
                        let mut g = state.write().await;
                        g.snapshot.brightness = b;
                        g.events_processed += 1;
                        drop(g);
                        dbus.emit_brightness().await;
                    }
                }
                "torch_changed" => {
                    if let Ok(t) = serde_json::from_value(data) {
                        let mut g = state.write().await;
                        g.snapshot.torch = t;
                        g.events_processed += 1;
                    }
                }
                "orientation_changed" => {
                    if let Ok(s) = serde_json::from_value::<SensorState>(data) {
                        {
                            let mut g = state.write().await;
                            g.snapshot.sensor = s;
                            g.events_processed += 1;
                        }
                        dbus.emit_sensor().await;
                    }
                }
                "app_orientation_changed" => {
                    let app_id = data
                        .get("appId")
                        .and_then(Value::as_str)
                        .map(|s| s.to_string())
                        .or_else(|| {
                            data.get("package")
                                .and_then(Value::as_str)
                                .map(|p| format!("andy-android-{p}"))
                        });
                    let hint = data
                        .get("hint")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if let Some(aid) = app_id {
                        {
                            let mut g = state.write().await;
                            if hint.is_empty() || hint == "auto" || hint == "unspecified" {
                                g.app_orientation_hints.remove(&aid);
                            } else {
                                g.app_orientation_hints.insert(aid, hint);
                            }
                            g.events_processed += 1;
                        }
                        dbus.emit_orientation_hints().await;
                    }
                }
                "modem_changed" => {
                    if let Ok(m) = serde_json::from_value::<ModemState>(data) {
                        let call_state = m.call_state.clone();
                        let incoming_num = m.incoming_number.clone();
                        {
                            let mut g = state.write().await;
                            g.snapshot.modem = m;
                            g.events_processed += 1;
                        }
                        dbus.sync_modem_call_state(state, &call_state, &incoming_num).await;
                        dbus.emit_modem().await;
                    }
                }
                "sms_received" => {
                    let number = data.get("number").and_then(Value::as_str).unwrap_or("").to_string();
                    let text = data.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                    let timestamp = data.get("timestamp").and_then(Value::as_str).unwrap_or("").to_string();
                    if !number.is_empty() || !text.is_empty() {
                        dbus.deliver_incoming_sms(state, number, text, timestamp).await;
                    }
                }
                "notifications_changed" => {
                    if let Ok(items) = serde_json::from_value(data) {
                        let (closed, active_json) = {
                            let mut g = state.write().await;
                            let c = g.sync_notifications(items, &dbus.next_notif_id);
                            g.events_processed += 1;
                            let j = serde_json::to_string(&g.snapshot.notifications).unwrap_or_else(|_| "[]".into());
                            (c, j)
                        };
                        dbus.emit_notifications(&closed, &active_json).await;
                    }
                }
                "apps_changed" => {
                    if let Ok(apps) = serde_json::from_value::<Vec<LaunchableApp>>(data) {
                        {
                            let mut g = state.write().await;
                            g.snapshot.apps = apps.clone();
                            g.events_processed += 1;
                        }
                        if let Some(dir) = &cfg.applications_dir {
                            let _ = sync_android_desktop_entries(dir, &apps);
                        }
                    }
                }
                "dns_changed" => {
                    if let Ok(dns) = serde_json::from_value::<Vec<String>>(data) {
                        {
                            let mut g = state.write().await;
                            g.snapshot.dns_servers = dns.clone();
                            g.events_processed += 1;
                        }
                        if let Some(sock) = &cfg.linuxd_socket {
                            forward_dns_to_linuxd(sock, &dns).await;
                        }
                    }
                }
                _ => {
                    state.write().await.events_processed += 1;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

pub async fn run_mcp_event_stream(
    cfg: FdoStreamConfig,
    state: SharedFdoState,
    dbus: Arc<FdoBridgeHandle>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_millis(250);
    let max_backoff = Duration::from_secs(10);
    loop {
        if *shutdown.borrow() {
            break;
        }
        if let Ok(mut stream) = UnixStream::connect(&cfg.mcp_socket).await {
            backoff = Duration::from_millis(250);
            let sub = json!({ "jsonrpc": "2.0", "id": 1, "method": "events/subscribe", "params": {} });
            if stream.write_all(format!("{sub}\n").as_bytes()).await.is_ok()
                && stream.flush().await.is_ok()
            {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                // Event-driven: only arm a 3s retry timer when initial boot notification delivery
                // failed because the desktop shell's org.freedesktop.Notifications is not yet up.
                let mut needs_notif_retry = dbus.forward_android_notifications().await;
                loop {
                    line.clear();
                    let retry_sleep = async {
                        if needs_notif_retry {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    };
                    tokio::select! {
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() { return; }
                        }
                        _ = retry_sleep => {
                            needs_notif_retry = dbus.forward_android_notifications().await;
                        }
                        r = reader.read_line(&mut line) => {
                            match r {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let _ = process_mcp_event_line(&line, &state, &dbus, &cfg).await;
                                    if line.contains("notifications_changed") {
                                        needs_notif_retry = dbus.forward_android_notifications().await;
                                    }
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
