//! Projection state: the latest org.andy values (spec types) plus the
//! bookkeeping each freedesktop projection needs on top of them.

use andy_varlink::{apps, bluetooth, camera, display, network, notifications, power, sensors, telephony};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

pub const PATH_UPOWER: &str = "/org/freedesktop/UPower";
pub const PATH_UPOWER_DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
pub const PATH_POWER_PROFILES: &str = "/org/freedesktop/UPower/PowerProfiles";
pub const PATH_FEEDBACK: &str = "/org/sigxcpu/Feedback";
pub const PATH_NM: &str = "/org/freedesktop/NetworkManager";
pub const PATH_NM_SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
pub const PATH_NM_WIFI_DEV: &str = "/org/freedesktop/NetworkManager/Devices/0";
pub const PATH_NM_ACTIVE_CONN: &str = "/org/freedesktop/NetworkManager/ActiveConnection/0";
pub const PATH_NM_ACTIVE_AP: &str = "/org/freedesktop/NetworkManager/AccessPoint/0";
pub const PATH_BLUEZ_ROOT: &str = "/";
pub const PATH_BLUEZ_MANAGER: &str = "/org/bluez";
pub const PATH_BLUEZ_ADAPTER: &str = "/org/bluez/hci0";
pub const PATH_NOTIFICATIONS: &str = "/org/freedesktop/Notifications";
pub const PATH_DISPLAY: &str = "/org/andy/Display";
pub const PATH_LOGIN1: &str = "/org/freedesktop/login1";
pub const PATH_LOGIN1_SESSION: &str = "/org/freedesktop/login1/session/auto";
pub const PATH_MM: &str = "/org/freedesktop/ModemManager1";
pub const PATH_MM_MODEM: &str = "/org/freedesktop/ModemManager1/Modem/0";
pub const PATH_MM_SIM: &str = "/org/freedesktop/ModemManager1/SIM/0";
pub const PATH_CALL_AUDIO: &str = "/org/mobian_project/CallAudio";
pub const PATH_SENSOR_PROXY: &str = "/net/hadess/SensorProxy";
pub const PATH_SENSOR_PROXY_COMPASS: &str = "/net/hadess/SensorProxy/Compass";

/// Sender identity of notifications posted by session programs (spec/naming.yaml).
pub const SESSION_APP: &str = "org.andy.Session";

/// One `org.freedesktop.ModemManager1.Call` object.
#[derive(Debug, Clone)]
pub struct MmCallRecord {
    pub path: String,
    /// `org.andy.Telephony.Call.id` once the framework knows the call.
    pub call_id: Option<i64>,
    pub number: String,
    /// MMCallDirection
    pub direction: i32,
    /// MMCallState
    pub state: i32,
    /// MMCallStateReason
    pub state_reason: i32,
    pub created_at: Instant,
    pub terminated_at: Option<Instant>,
}

/// One `org.freedesktop.ModemManager1.Sms` object.
#[derive(Debug, Clone)]
pub struct MmSmsRecord {
    pub path: String,
    pub number: String,
    pub text: String,
    /// MMSmsState
    pub state: u32,
    /// MMSmsPduType
    pub pdu_type: u32,
    /// ISO 8601
    pub timestamp: String,
}

/// Registered `org.bluez.Agent1` client tracked by `org.bluez.AgentManager1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluezAgentRecord {
    pub sender: String,
    pub path: String,
    pub capability: String,
}

#[derive(Debug)]
pub struct ProjectionState {
    pub battery: power::Battery,
    pub power_profile: power::PowerProfile,
    pub feedback_profile: String,
    pub wifi: network::WifiState,
    pub dns_servers: Vec<String>,
    pub bluetooth: bluetooth::State,
    pub bluetooth_discoverable: bool,
    pub bluetooth_discoverable_timeout: Option<u32>,
    pub bluetooth_pairable: bool,
    pub bluetooth_pairable_timeout: u32,
    pub bluetooth_agent: Option<BluezAgentRecord>,
    pub bluetooth_trusted: HashMap<String, bool>,
    pub bluetooth_blocked: HashMap<String, bool>,
    pub brightness: display::Brightness,
    pub orientation: display::Orientation,
    pub readings: sensors::Readings,
    pub torch: camera::Torch,
    pub modem: telephony::ModemState,
    pub notifications: Vec<notifications::Notification>,
    pub apps: Vec<apps::App>,

    pub dbus_to_android_notif: HashMap<u32, String>,
    pub android_to_dbus_notif: HashMap<String, u32>,
    pub connectivity_check_enabled: bool,
    pub last_wifi_scan_ms: i64,
    /// Requested radio state held against stale events while Android toggles the radio.
    pub wifi_enabled_hold: Option<(bool, Instant)>,
    pub mm_calls: HashMap<u32, MmCallRecord>,
    pub mm_sms: HashMap<u32, MmSmsRecord>,
    pub next_mm_call_id: u32,
    pub next_mm_sms_id: u32,
    pub last_mm_state: i32,
    pub last_nm_dev_state: u32,
    pub call_audio_mode: u32,
    pub call_speaker_enabled: bool,
    pub call_mic_muted: bool,
    pub accel_claims: u32,
    /// Window class -> Android screen orientation request (`landscape`, `portrait`, ...).
    pub app_orientation_hints: HashMap<String, String>,
}

impl Default for ProjectionState {
    fn default() -> Self {
        Self {
            battery: power::Battery {
                present: false,
                percentage: 0.0,
                state: power::ChargeState::Unknown,
                plugged_in: false,
                time_to_empty_sec: 0,
                time_to_full_sec: 0,
                temperature_celsius: None,
                voltage: None,
            },
            power_profile: power::PowerProfile::Balanced,
            feedback_profile: "full".into(),
            wifi: network::WifiState {
                enabled: false,
                connected: false,
                ssid: None,
                bssid: None,
                ipv4: None,
                access_points: Vec::new(),
                saved: Vec::new(),
            },
            dns_servers: Vec::new(),
            bluetooth: bluetooth::State {
                powered: false,
                name: String::new(),
                address: "00:00:00:00:00:00".into(),
                discovering: false,
                discoverable: None,
                devices: Vec::new(),
            },
            bluetooth_discoverable: false,
            bluetooth_discoverable_timeout: None,
            bluetooth_pairable: false,
            bluetooth_pairable_timeout: 0,
            bluetooth_agent: None,
            bluetooth_trusted: HashMap::new(),
            bluetooth_blocked: HashMap::new(),
            brightness: display::Brightness { percent: 0, current: 0, max: 255 },
            orientation: display::Orientation::Undefined,
            readings: sensors::Readings {
                has_accelerometer: false,
                orientation: "undefined".into(),
                tilt: "vertical".into(),
                has_light: false,
                light_lux: None,
                has_proximity: false,
                proximity_near: None,
                claimed: Vec::new(),
            },
            torch: camera::Torch { available: false, enabled: false, level: 0, max_level: 1 },
            modem: telephony::ModemState {
                present: false,
                sim_ready: false,
                operator_name: String::new(),
                operator_code: String::new(),
                registration: telephony::RegistrationState::Unknown,
                access_technology: String::new(),
                signal_quality: 0,
                mobile_data: false,
                data_roaming: false,
                airplane_mode: false,
                own_number: None,
                imei: None,
                calls: Vec::new(),
            },
            notifications: Vec::new(),
            apps: Vec::new(),
            dbus_to_android_notif: HashMap::new(),
            android_to_dbus_notif: HashMap::new(),
            connectivity_check_enabled: false,
            last_wifi_scan_ms: 0,
            wifi_enabled_hold: None,
            mm_calls: HashMap::new(),
            mm_sms: HashMap::new(),
            next_mm_call_id: 0,
            next_mm_sms_id: 0,
            last_mm_state: 0,
            last_nm_dev_state: 0,
            call_audio_mode: 0,
            call_speaker_enabled: false,
            call_mic_muted: false,
            accel_claims: 0,
            app_orientation_hints: HashMap::new(),
        }
    }
}

impl ProjectionState {
    /// Applies an `org.andy.Notifications` event and returns the D-Bus ids of
    /// notifications that disappeared.
    pub fn apply_notifications(&mut self, event: notifications::Event, next_dbus_id: &AtomicU32) -> Vec<u32> {
        for n in event.active {
            match self.notifications.iter_mut().find(|o| o.key == n.key) {
                Some(slot) => *slot = n,
                None => {
                    self.register_notification(n.key.clone(), next_dbus_id);
                    self.notifications.push(n);
                }
            }
        }
        let mut closed = Vec::new();
        for key in event.removed {
            self.notifications.retain(|n| n.key != key);
            if let Some(id) = self.android_to_dbus_notif.remove(&key) {
                self.dbus_to_android_notif.remove(&id);
                closed.push(id);
            }
        }
        closed
    }

    pub fn register_notification(&mut self, key: String, next_dbus_id: &AtomicU32) -> u32 {
        if let Some(&id) = self.android_to_dbus_notif.get(&key) {
            return id;
        }
        let id = next_dbus_id.fetch_add(1, Ordering::Relaxed);
        self.android_to_dbus_notif.insert(key.clone(), id);
        self.dbus_to_android_notif.insert(id, key);
        id
    }
}

pub type SharedState = Arc<RwLock<ProjectionState>>;
