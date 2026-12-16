//! Event-driven Freedesktop D-Bus projections exposing Android hardware and
//! system state via standard Linux interfaces (UPower, NetworkManager, BlueZ,
//! ModemManager1, CallAudio, SensorProxy, Notifications, login1), backed by
//! `org.andy.*` Varlink interfaces.

mod bluez;
mod desktop;
mod feedback;
mod modem;
mod network;
mod notifications;
mod power_display;
pub mod state;

pub use desktop::*;
pub use state::*;

pub(crate) use bluez::*;
pub(crate) use feedback::*;
pub(crate) use modem::*;
pub(crate) use network::*;
pub(crate) use notifications::*;
pub(crate) use power_display::*;

use crate::framework::{monitor, Framework};
use andy_varlink::{
    apps, audio, bluetooth, camera, display, network as vnet, notifications as vnotif, power,
    supervisor, telephony, Connection as VarlinkConn,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use zbus::fdo::ObjectManager;
use zbus::message::Type as MessageType;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, MessageStream};

#[derive(Clone, Debug, PartialEq, Eq)]
struct ForwardedNotif {
    nid: u32,
    app: String,
    title: String,
    body: String,
    posted_usec: i64,
    action_ids: Vec<String>,
}

pub struct ProjectionHandle {
    pub connection: Connection,
    pub next_notif_id: Arc<AtomicU32>,
    state: SharedState,
    fw: Framework,
    registered_bt_paths: Mutex<HashSet<String>>,
    registered_bt_battery_paths: Mutex<HashSet<String>>,
    registered_ap_count: Mutex<usize>,
    registered_settings_count: Mutex<usize>,
    forwarded_android_notifs: Mutex<HashMap<String, ForwardedNotif>>,
    applications_dir: Mutex<Option<PathBuf>>,
    seeded_initial_notifs: AtomicBool,
}

impl ProjectionHandle {
    pub async fn register(
        connection: Connection,
        state: SharedState,
        fw: Framework,
        claim_names: bool,
    ) -> Result<Self, String> {
        let next_notif_id = Arc::new(AtomicU32::new(1));
        let obj = connection.object_server();

        obj.at(PATH_BLUEZ_ROOT, ObjectManager).await.map_err(|e| e.to_string())?;
        obj.at(PATH_UPOWER, UPowerRoot { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_UPOWER_DISPLAY, UPowerDisplayDevice { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(
            PATH_POWER_PROFILES,
            UPowerPowerProfiles {
                state: state.clone(),
                fw: fw.clone(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        obj.at(
            PATH_FEEDBACK,
            FeedbackDaemon {
                state: state.clone(),
                fw: fw.clone(),
                next_id: Arc::new(AtomicU32::new(1)),
                active_events: Mutex::new(HashSet::new()),
                active_ring_ids: Mutex::new(HashSet::new()),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        obj.at(PATH_NM, NetworkManagerRoot { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM_SETTINGS, NmSettings { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM_WIFI_DEV, NmDevice { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM_WIFI_DEV, NmWirelessDevice { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_NM_ACTIVE_CONN, NmActiveConnection { state: state.clone() }).await.map_err(|e| e.to_string())?;

        let init_ap_len = effective_access_points(&state.read().await.wifi).len();
        for idx in 0..init_ap_len {
            let p = nm_ap_object_path(idx);
            obj.at(p.as_str(), NmAccessPoint { index: idx, state: state.clone() })
                .await
                .map_err(|e| e.to_string())?;
        }

        obj.at(
            PATH_BLUEZ_MANAGER,
            BluezAgentManager {
                state: state.clone(),
                fw: fw.clone(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        obj.at(PATH_BLUEZ_ADAPTER, BluezAdapter { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(
            PATH_NOTIFICATIONS,
            FreedesktopNotifications {
                state: state.clone(),
                fw: fw.clone(),
                next_id: next_notif_id.clone(),
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        obj.at(PATH_NOTIFICATIONS, AndyNotificationsExt { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_DISPLAY, AndyDisplay { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_LOGIN1, Login1Manager { fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_LOGIN1_SESSION, Login1SessionBacklight { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM, ObjectManager).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM, MmRoot).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModem { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModem3gpp { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModemSimple { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModemVoice { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_MODEM, MmModemMessaging { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_MM_SIM, MmSim { state: state.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_CALL_AUDIO, CallAudioDaemon { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_SENSOR_PROXY, HadessSensorProxy { state: state.clone(), fw: fw.clone() }).await.map_err(|e| e.to_string())?;
        obj.at(PATH_SENSOR_PROXY_COMPASS, HadessSensorProxyCompass { fw: fw.clone() }).await.map_err(|e| e.to_string())?;

        if claim_names {
            for name in [
                "org.freedesktop.UPower",
                "org.freedesktop.UPower.PowerProfiles",
                "org.freedesktop.NetworkManager",
                "org.bluez",
                "org.andy.Notifications",
                "org.andy.Display",
                "org.freedesktop.login1",
                "org.freedesktop.ModemManager1",
                "org.mobian_project.CallAudio",
                "net.hadess.SensorProxy",
                "org.sigxcpu.Feedback",
            ] {
                let _ = connection.request_name(name).await;
            }
        }

        let handle = Self {
            connection,
            next_notif_id,
            state,
            fw,
            registered_bt_paths: Mutex::new(HashSet::new()),
            registered_bt_battery_paths: Mutex::new(HashSet::new()),
            registered_ap_count: Mutex::new(init_ap_len),
            registered_settings_count: Mutex::new(0),
            forwarded_android_notifs: Mutex::new(HashMap::new()),
            applications_dir: Mutex::new(None),
            seeded_initial_notifs: AtomicBool::new(false),
        };
        handle.sync_bluetooth_devices(None).await;
        handle.sync_wifi_access_points().await;
        handle.sync_nm_saved_connections().await;
        Ok(handle)
    }

    pub async fn sync_feedback_profile(&self, mode: audio::RingerMode) {
        let next = ringer_mode_to_feedback_profile(mode);
        let changed = {
            let mut g = self.state.write().await;
            if g.feedback_profile == next {
                false
            } else {
                g.feedback_profile = next.to_string();
                true
            }
        };
        if changed {
            if let Ok(iface) = self
                .connection
                .object_server()
                .interface::<_, FeedbackDaemon>(PATH_FEEDBACK)
                .await
            {
                let _ = iface.get().await.profile_changed(iface.signal_emitter()).await;
            }
        }
    }

    pub async fn sync_wifi_access_points(&self) {
        let count = effective_access_points(&self.state.read().await.wifi).len();
        let mut prev = self.registered_ap_count.lock().await;
        let obj = self.connection.object_server();
        let wireless = obj.interface::<_, NmWirelessDevice>(PATH_NM_WIFI_DEV).await.ok();
        if count > *prev {
            for idx in *prev..count {
                let p = nm_ap_object_path(idx);
                if obj
                    .at(p.as_str(), NmAccessPoint { index: idx, state: self.state.clone() })
                    .await
                    .is_ok()
                {
                    if let (Some(ref w), Ok(op)) = (&wireless, OwnedObjectPath::try_from(p.as_str())) {
                        let _ = NmWirelessDevice::access_point_added(w.signal_emitter(), op).await;
                    }
                }
            }
        } else if count < *prev {
            for idx in count..*prev {
                let p = nm_ap_object_path(idx);
                let _ = obj.remove::<NmAccessPoint, _>(p.as_str()).await;
                if let (Some(ref w), Ok(op)) = (&wireless, OwnedObjectPath::try_from(p.as_str())) {
                    let _ = NmWirelessDevice::access_point_removed(w.signal_emitter(), op).await;
                }
            }
        }
        *prev = count;
        for idx in 0..count {
            let p = nm_ap_object_path(idx);
            if let Ok(iface) = obj.interface::<_, NmAccessPoint>(p.as_str()).await {
                let em = iface.signal_emitter();
                let ap = iface.get().await;
                let _ = ap.ssid_changed(em).await;
                let _ = ap.strength_changed(em).await;
                let _ = ap.frequency_changed(em).await;
                let _ = ap.hw_address_changed(em).await;
                let _ = ap.flags_changed(em).await;
                let _ = ap.wpa_flags_changed(em).await;
                let _ = ap.rsn_flags_changed(em).await;
            }
        }
    }

    pub async fn sync_nm_saved_connections(&self) {
        let count = effective_saved_networks(&self.state.read().await.wifi).len();
        let mut prev = self.registered_settings_count.lock().await;
        let obj = self.connection.object_server();
        let settings = obj.interface::<_, NmSettings>(PATH_NM_SETTINGS).await.ok();
        if count > *prev {
            for idx in *prev..count {
                let p = nm_settings_conn_path(idx);
                if obj
                    .at(
                        p.as_str(),
                        NmSettingsConnection {
                            index: idx,
                            state: self.state.clone(),
                            fw: self.fw.clone(),
                        },
                    )
                    .await
                    .is_ok()
                {
                    if let (Some(ref s), Ok(op)) = (&settings, OwnedObjectPath::try_from(p.as_str())) {
                        let _ = NmSettings::new_connection(s.signal_emitter(), op).await;
                    }
                }
            }
        } else if count < *prev {
            for idx in count..*prev {
                let p = nm_settings_conn_path(idx);
                let _ = obj.remove::<NmSettingsConnection, _>(p.as_str()).await;
                if let (Some(ref s), Ok(op)) = (&settings, OwnedObjectPath::try_from(p.as_str())) {
                    let _ = NmSettings::connection_removed(s.signal_emitter(), op).await;
                }
            }
        }
        if count != *prev {
            *prev = count;
            if let Some(ref s) = settings {
                let _ = s.get().await.connections_changed(s.signal_emitter()).await;
            }
        }
    }

    pub async fn sync_bluetooth_devices(&self, prev: Option<&bluetooth::State>) {
        let devices = self.state.read().await.bluetooth.devices.clone();
        let mut reg = self.registered_bt_paths.lock().await;
        let mut reg_batt = self.registered_bt_battery_paths.lock().await;
        let obj = self.connection.object_server();
        let mut want = HashSet::new();
        let mut want_batt = HashSet::new();

        for d in &devices {
            let Some(path) = bluez_device_object_path(&d.address) else {
                continue;
            };
            want.insert(path.clone());
            let already_on_bus = obj.interface::<_, BluezDevice>(path.as_str()).await.is_ok();
            let newly_added = if !already_on_bus {
                reg.insert(path.clone());
                let _ = obj
                    .at(
                        path.as_str(),
                        BluezDevice {
                            address: d.address.clone(),
                            state: self.state.clone(),
                            fw: self.fw.clone(),
                        },
                    )
                    .await;
                true
            } else {
                reg.insert(path.clone());
                false
            };

            let prev_dev = prev.and_then(|p| {
                p.devices
                    .iter()
                    .find(|o| o.address.eq_ignore_ascii_case(&d.address))
            });

            if d.battery_percent.is_some() {
                want_batt.insert(path.clone());
                let batt_on_bus = obj.interface::<_, BluezBattery>(path.as_str()).await.is_ok();
                if !batt_on_bus {
                    reg_batt.insert(path.clone());
                    let _ = obj
                        .at(
                            path.as_str(),
                            BluezBattery {
                                address: d.address.clone(),
                                state: self.state.clone(),
                            },
                        )
                        .await;
                } else {
                    reg_batt.insert(path.clone());
                    let prev_pct = prev_dev.and_then(|o| o.battery_percent);
                    if prev_pct != d.battery_percent {
                        if let Ok(iface) = obj.interface::<_, BluezBattery>(path.as_str()).await {
                            let _ = iface.get().await.percentage_changed(iface.signal_emitter()).await;
                        }
                    }
                }
            }

            if !newly_added {
                if let Ok(iface) = obj.interface::<_, BluezDevice>(path.as_str()).await {
                    let em = iface.signal_emitter();
                    let dev = iface.get().await;
                    let name_changed = prev_dev.map(|o| o.name != d.name).unwrap_or(true);
                    let alias_changed = prev_dev
                        .map(|o| o.alias != d.alias || o.name != d.name)
                        .unwrap_or(true);
                    let paired_changed = prev_dev.map(|o| o.paired != d.paired).unwrap_or(true);
                    let connected_changed = prev_dev.map(|o| o.connected != d.connected).unwrap_or(true);
                    let rssi_changed = prev_dev.map(|o| o.rssi != d.rssi).unwrap_or(true);
                    let class_changed = prev_dev.map(|o| o.device_class != d.device_class).unwrap_or(true);
                    let appearance_changed = prev_dev.map(|o| o.appearance != d.appearance).unwrap_or(true);
                    let uuids_changed = prev_dev.map(|o| o.uuids != d.uuids).unwrap_or(true);

                    let mut invalidated: Vec<&str> = Vec::new();
                    if name_changed {
                        if !d.name.trim().is_empty() {
                            let _ = dev.name_changed(em).await;
                        } else {
                            invalidated.push("Name");
                        }
                    }
                    if alias_changed {
                        let _ = dev.alias_changed(em).await;
                    }
                    if paired_changed {
                        let _ = dev.paired_changed(em).await;
                        let _ = dev.bonded_changed(em).await;
                        let _ = dev.trusted_changed(em).await;
                        let _ = dev.services_resolved_changed(em).await;
                    }
                    if connected_changed {
                        let _ = dev.connected_changed(em).await;
                        if !paired_changed {
                            let _ = dev.services_resolved_changed(em).await;
                        }
                    }
                    if rssi_changed {
                        if d.rssi.is_some() {
                            let _ = dev.r_s_s_i_changed(em).await;
                        } else {
                            invalidated.push("RSSI");
                        }
                    }
                    if class_changed {
                        if d.device_class.filter(|&c| c > 0).is_some() {
                            let _ = dev.class_changed(em).await;
                        } else {
                            invalidated.push("Class");
                        }
                    }
                    if appearance_changed {
                        if d.appearance.filter(|&a| a > 0).is_some() {
                            let _ = dev.appearance_changed(em).await;
                        } else {
                            invalidated.push("Appearance");
                        }
                    }
                    if class_changed || appearance_changed {
                        if bluez_icon_for_device(d).is_some() {
                            let _ = dev.icon_changed(em).await;
                        } else {
                            invalidated.push("Icon");
                        }
                    }
                    if uuids_changed {
                        let _ = dev.u_u_i_ds_changed(em).await;
                    }
                    if !invalidated.is_empty() {
                        let _ = zbus::fdo::Properties::properties_changed(
                            em,
                            zbus::names::InterfaceName::from_static_str_unchecked("org.bluez.Device1"),
                            HashMap::new(),
                            std::borrow::Cow::Owned(invalidated),
                        )
                        .await;
                    }
                }
            }
        }

        let stale_batt: Vec<String> = reg_batt.difference(&want_batt).cloned().collect();
        for p in stale_batt {
            let _ = obj.remove::<BluezBattery, _>(p.as_str()).await;
            reg_batt.remove(&p);
        }

        let stale: Vec<String> = reg.difference(&want).cloned().collect();
        for p in stale {
            let _ = obj.remove::<BluezDevice, _>(p.as_str()).await;
            let _ = obj.remove::<BluezBattery, _>(p.as_str()).await;
            reg.remove(&p);
            reg_batt.remove(&p);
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
            let _ = d.is_present_changed(em).await;
            let _ = d.time_to_empty_changed(em).await;
            let _ = d.time_to_full_changed(em).await;
        }
    }

    pub async fn emit_wifi(&self) {
        self.sync_wifi_access_points().await;
        self.sync_nm_saved_connections().await;
        let obj = self.connection.object_server();
        let new_dev_state = nm_device_state(&self.state.read().await.wifi);
        let old_dev_state = {
            let mut g = self.state.write().await;
            let old = g.last_nm_dev_state;
            g.last_nm_dev_state = new_dev_state;
            old
        };
        emit_wifi_state_signals(obj).await;
        if new_dev_state != old_dev_state {
            if let Ok(iface) = obj.interface::<_, NmDevice>(PATH_NM_WIFI_DEV).await {
                let _ = NmDevice::device_state_changed(
                    iface.signal_emitter(),
                    new_dev_state,
                    old_dev_state,
                    0,
                )
                .await;
            }
        }
    }

    pub async fn emit_bluetooth(&self, prev: Option<&bluetooth::State>) {
        self.sync_bluetooth_devices(prev).await;
        let cur = self.state.read().await.bluetooth.clone();
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, BluezAdapter>(PATH_BLUEZ_ADAPTER).await {
            let em = iface.signal_emitter();
            let a = iface.get().await;
            if prev.map(|p| p.powered != cur.powered).unwrap_or(true) {
                let _ = a.powered_changed(em).await;
            }
            if prev.map(|p| p.discovering != cur.discovering).unwrap_or(true) {
                let _ = a.discovering_changed(em).await;
            }
            if prev.map(|p| p.discoverable != cur.discoverable).unwrap_or(true) {
                let _ = a.discoverable_changed(em).await;
            }
            if prev.map(|p| p.name != cur.name).unwrap_or(true) {
                let _ = a.name_changed(em).await;
                let _ = a.alias_changed(em).await;
            }
        }
    }

    pub async fn emit_display(&self) {
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, AndyDisplay>(PATH_DISPLAY).await {
            let em = iface.signal_emitter();
            let d = iface.get().await;
            let _ = d.percent_changed(em).await;
            let _ = d.current_changed(em).await;
            let _ = d.max_changed(em).await;
        }
        if let Ok(iface) = obj.interface::<_, HadessSensorProxy>(PATH_SENSOR_PROXY).await {
            let em = iface.signal_emitter();
            let s = iface.get().await;
            let _ = s.has_accelerometer_changed(em).await;
            let _ = s.accelerometer_orientation_changed(em).await;
            let _ = s.accelerometer_tilt_changed(em).await;
        }
    }

    pub async fn emit_notifications(&self, closed_ids: &[u32]) {
        let obj = self.connection.object_server();
        if let Ok(iface) = obj.interface::<_, AndyNotificationsExt>(PATH_NOTIFICATIONS).await {
            let em = iface.signal_emitter();
            let ext = iface.get().await;
            let payload = ext.active_json().await;
            let _ = ext.active_json_changed(em).await;
            let _ = ext.unread_count_changed(em).await;
            let _ = AndyNotificationsExt::notifications_updated(em, &payload).await;
        }
        if !closed_ids.is_empty() {
            if let Ok(iface) = obj.interface::<_, FreedesktopNotifications>(PATH_NOTIFICATIONS).await {
                let em = iface.signal_emitter();
                for &id in closed_ids {
                    let _ = FreedesktopNotifications::notification_closed(em, id, 2).await;
                }
            }
        }
        self.forward_notifications_to_session_daemon().await;
    }

    async fn forward_notifications_to_session_daemon(&self) {
        let items = self.state.read().await.notifications.clone();
        let active_keys: HashSet<String> = items.iter().map(|n| n.key.clone()).collect();
        let proxy = match zbus::Proxy::new(
            &self.connection,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        {
            Ok(p) => p,
            Err(_) => return,
        };
        let apps_dir = self.applications_dir.lock().await.clone();
        let mut fwd = self.forwarded_android_notifs.lock().await;
        // Seed already-existing notifications on initial daemon startup so old Android
        // notifications do not flood the screen with stacked popup toasts on boot/reconnect,
        // while keeping their fingerprint so subsequent in-place updates still notify.
        if !self.seeded_initial_notifs.swap(true, Ordering::AcqRel) {
            for item in &items {
                fwd.insert(
                    item.key.clone(),
                    ForwardedNotif {
                        nid: 0,
                        app: item.app.clone(),
                        title: item.title.clone(),
                        body: item.body.clone(),
                        posted_usec: item.posted_usec,
                        action_ids: item.actions.iter().map(|a| a.key.clone()).collect(),
                    },
                );
            }
            return;
        }
        let stale: Vec<(String, u32)> = fwd
            .iter()
            .filter(|(k, _)| !active_keys.contains(*k))
            .map(|(k, v)| (k.clone(), v.nid))
            .collect();
        for (k, id) in stale {
            if id != 0 {
                let _ = proxy.call::<_, _, ()>("CloseNotification", &(id,)).await;
            }
            fwd.remove(&k);
        }
        for item in items {
            if item.app.starts_with(SESSION_APP) {
                continue;
            }
            let action_ids: Vec<String> = item.actions.iter().map(|a| a.key.clone()).collect();
            // Ongoing Android notifications (foreground services, downloads, media transport)
            // and empty group-summary placeholders (no title and no body) stay available in
            // org.andy.Notifications without popping blank toasts or ghost unread badges.
            if item.ongoing || (item.title.trim().is_empty() && item.body.trim().is_empty()) {
                fwd.insert(
                    item.key.clone(),
                    ForwardedNotif {
                        nid: 0,
                        app: item.app,
                        title: item.title,
                        body: item.body,
                        posted_usec: item.posted_usec,
                        action_ids,
                    },
                );
                continue;
            }
            let replaces_id = match fwd.get(&item.key) {
                Some(prev)
                    if prev.title == item.title
                        && prev.body == item.body
                        && prev.posted_usec == item.posted_usec
                        && prev.action_ids == action_ids =>
                {
                    continue;
                }
                Some(prev) => prev.nid,
                None => 0u32,
            };
            let app_name = if item.app_name.is_empty() {
                item.app.clone()
            } else {
                item.app_name.clone()
            };
            let app_icon = resolve_notification_icon(apps_dir.as_deref(), &item.app);
            let mut actions: Vec<String> = vec!["default".to_string(), "Open".to_string()];
            for act in &item.actions {
                let id = act.key.trim();
                let label = act.label.trim();
                if !id.is_empty() && !label.is_empty() && id != "default" {
                    actions.push(id.to_string());
                    actions.push(label.to_string());
                }
            }
            let action_refs: Vec<&str> = actions.iter().map(String::as_str).collect();
            let urgency_byte: u8 = match item.urgency {
                vnotif::NotificationUrgency::Low => 0,
                vnotif::NotificationUrgency::Normal => 1,
                vnotif::NotificationUrgency::Critical => 2,
            };
            let mut hints: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::new();
            hints.insert("urgency", zbus::zvariant::Value::U8(urgency_byte));
            let desktop_entry = if is_valid_package_name(&item.app) {
                Some(format!("{MANAGED_PREFIX}{}", item.app))
            } else {
                None
            };
            if let Some(ref de) = desktop_entry {
                hints.insert("desktop-entry", zbus::zvariant::Value::from(de.as_str()));
            }
            let expire_ms: i32 = match item.urgency {
                vnotif::NotificationUrgency::Critical => 0,
                _ => 5000,
            };
            if let Ok(nid) = proxy
                .call::<_, _, u32>(
                    "Notify",
                    &(
                        app_name.as_str(),
                        replaces_id,
                        app_icon.as_str(),
                        item.title.as_str(),
                        item.body.as_str(),
                        action_refs,
                        hints,
                        expire_ms,
                    ),
                )
                .await
            {
                fwd.insert(
                    item.key,
                    ForwardedNotif {
                        nid,
                        app: item.app,
                        title: item.title,
                        body: item.body,
                        posted_usec: item.posted_usec,
                        action_ids,
                    },
                );
            }
        }
    }

    async fn handle_session_notification_action(&self, nid: u32, action_key: &str) {
        if nid == 0 {
            return;
        }
        let target = {
            let fwd = self.forwarded_android_notifs.lock().await;
            fwd.iter()
                .find(|(_, v)| v.nid == nid)
                .map(|(k, v)| (k.clone(), v.app.clone()))
        };
        let Some((key, app)) = target else {
            return;
        };
        if action_key == "default" {
            let launch_pkg = match app.as_str() {
                "android" | "com.android.systemui" => "com.android.settings",
                other => other,
            };
            if is_valid_package_name(launch_pkg) {
                spawn_android_app_window(launch_pkg);
            }
            if let Ok(mut conn) = self.fw.connect().await {
                let _ = vnotif::Notifications::new(&mut conn)
                    .activate(vnotif::ActivateParams { key })
                    .await;
            }
        } else if let Ok(mut conn) = self.fw.connect().await {
            let _ = vnotif::Notifications::new(&mut conn)
                .invoke_action(vnotif::InvokeActionParams {
                    key,
                    action: action_key.to_string(),
                })
                .await;
        }
    }

    async fn handle_session_notification_closed(&self, nid: u32, reason: u32) {
        if nid == 0 || reason != 2 {
            // Only reason 2 ("dismissed by user") propagates back to Android.
            // Reason 1 (expired into history) keeps the Android notification alive;
            // reason 3 (closed by CloseNotification) originated from Android removal.
            return;
        }
        let key = {
            let mut fwd = self.forwarded_android_notifs.lock().await;
            let found = fwd
                .iter()
                .find(|(_, v)| v.nid == nid)
                .map(|(k, _)| k.clone());
            if let Some(ref k) = found {
                fwd.remove(k);
            }
            found
        };
        if let Some(key) = key {
            if let Ok(mut conn) = self.fw.connect().await {
                let _ = vnotif::Notifications::new(&mut conn)
                    .dismiss(vnotif::DismissParams { key })
                    .await;
            }
        }
    }

    pub async fn emit_modem(&self) {
        let obj = self.connection.object_server();
        let (new_state, calls) = {
            let g = self.state.read().await;
            (mm_modem_state(&g.modem), g.modem.calls.clone())
        };
        let old_state = {
            let mut g = self.state.write().await;
            let old = g.last_mm_state;
            g.last_mm_state = new_state;
            old
        };
        if let Ok(iface) = obj.interface::<_, MmModem>(PATH_MM_MODEM).await {
            let em = iface.signal_emitter();
            let m = iface.get().await;
            let _ = m.state_changed(em).await;
            let _ = m.signal_quality_changed(em).await;
            let _ = m.access_technologies_changed(em).await;
            let _ = m.own_numbers_changed(em).await;
            if new_state != old_state {
                let _ = MmModem::state_changed_signal(em, old_state, new_state, 0).await;
            }
        }
        if let Ok(iface) = obj.interface::<_, MmModem3gpp>(PATH_MM_MODEM).await {
            let em = iface.signal_emitter();
            let m = iface.get().await;
            let _ = m.registration_state_changed(em).await;
            let _ = m.operator_name_changed(em).await;
            let _ = m.operator_code_changed(em).await;
        }
        self.sync_modem_calls(&calls).await;
    }

    async fn sync_modem_calls(&self, calls: &[telephony::Call]) {
        let obj = self.connection.object_server();
        let voice_iface = obj.interface::<_, MmModemVoice>(PATH_MM_MODEM).await.ok();
        let mut active_ids = HashSet::new();

        for c in calls {
            let target_state = mm_call_state(c.state);
            let target_dir = mm_call_direction(c.direction);
            let existing = {
                let g = self.state.read().await;
                g.mm_calls
                    .iter()
                    .find(|(_, rec)| {
                        rec.call_id == Some(c.id)
                            || (rec.call_id.is_none()
                                && !c.number.is_empty()
                                && rec.number == c.number)
                    })
                    .map(|(&id, rec)| (id, rec.state, rec.path.clone()))
            };
            if let Some((local_id, old_state, path)) = existing {
                active_ids.insert(local_id);
                let reason = mm_call_state_reason(target_state);
                let number_updated = {
                    let mut g = self.state.write().await;
                    if let Some(rec) = g.mm_calls.get_mut(&local_id) {
                        rec.call_id = Some(c.id);
                        rec.state = target_state;
                        rec.state_reason = reason;
                        rec.direction = target_dir;
                        if !c.number.is_empty() && rec.number != c.number {
                            rec.number = c.number.clone();
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if old_state != target_state || number_updated {
                    if let Ok(ci) = obj.interface::<_, MmCall>(path.as_str()).await {
                        let em = ci.signal_emitter();
                        if number_updated {
                            let _ = ci.get().await.number_changed(em).await;
                        }
                        if old_state != target_state {
                            let _ = ci.get().await.state_changed(em).await;
                            let _ = ci.get().await.state_reason_changed(em).await;
                            let _ = MmCall::state_changed_signal(em, old_state, target_state, reason as u32).await;
                        }
                    }
                }
            } else {
                let reason = mm_call_state_reason(target_state);
                let (local_id, path) = {
                    let mut g = self.state.write().await;
                    let id = g.next_mm_call_id;
                    g.next_mm_call_id += 1;
                    let p = format!("/org/freedesktop/ModemManager1/Call/{id}");
                    g.mm_calls.insert(
                        id,
                        MmCallRecord {
                            path: p.clone(),
                            call_id: Some(c.id),
                            number: c.number.clone(),
                            direction: target_dir,
                            state: target_state,
                            state_reason: reason,
                            created_at: Instant::now(),
                            terminated_at: None,
                        },
                    );
                    (id, p)
                };
                active_ids.insert(local_id);
                let _ = obj
                    .at(
                        path.as_str(),
                        MmCall {
                            id: local_id,
                            state: self.state.clone(),
                            fw: self.fw.clone(),
                        },
                    )
                    .await;
                if let (Some(ref vi), Ok(op)) = (&voice_iface, OwnedObjectPath::try_from(path.as_str())) {
                    let _ = vi.get().await.calls_changed(vi.signal_emitter()).await;
                    let _ = MmModemVoice::call_added(vi.signal_emitter(), op).await;
                }
            }
        }

        let ended: Vec<(u32, i32, String)> = {
            let g = self.state.read().await;
            g.mm_calls
                .iter()
                .filter(|(id, rec)| !active_ids.contains(id) && rec.state != MM_CALL_TERMINATED)
                .map(|(&id, rec)| (id, rec.state, rec.path.clone()))
                .collect()
        };
        for (local_id, old_state, path) in ended {
            let reason = mm_call_state_reason(MM_CALL_TERMINATED);
            {
                let mut g = self.state.write().await;
                if let Some(rec) = g.mm_calls.get_mut(&local_id) {
                    rec.state = MM_CALL_TERMINATED;
                    rec.state_reason = reason;
                    rec.terminated_at = Some(Instant::now());
                }
            }
            if let Ok(ci) = obj.interface::<_, MmCall>(path.as_str()).await {
                let em = ci.signal_emitter();
                let _ = ci.get().await.state_changed(em).await;
                let _ = ci.get().await.state_reason_changed(em).await;
                let _ = MmCall::state_changed_signal(em, old_state, MM_CALL_TERMINATED, reason as u32).await;
            }
        }

        // Prune terminated call objects after 60 s if the client never called DeleteCall.
        const TERMINATED_CALL_TTL: Duration = Duration::from_secs(60);
        let expired: Vec<(u32, String)> = {
            let mut g = self.state.write().await;
            let mut out = Vec::new();
            g.mm_calls.retain(|&id, rec| {
                if rec.state == MM_CALL_TERMINATED {
                    let term = rec.terminated_at.get_or_insert_with(Instant::now);
                    if term.elapsed() >= TERMINATED_CALL_TTL {
                        out.push((id, rec.path.clone()));
                        return false;
                    }
                }
                true
            });
            out
        };
        if !expired.is_empty() {
            for (_, path) in &expired {
                let _ = obj.remove::<MmCall, _>(path.as_str()).await;
                if let (Some(ref vi), Ok(op)) = (&voice_iface, OwnedObjectPath::try_from(path.as_str())) {
                    let _ = MmModemVoice::call_deleted(vi.signal_emitter(), op).await;
                }
            }
            if let Some(ref vi) = voice_iface {
                let _ = vi.get().await.calls_changed(vi.signal_emitter()).await;
            }
        }
    }

    pub async fn ingest_incoming_sms(&self, number: String, text: String, timestamp: String) -> String {
        let (id, path) = {
            let mut g = self.state.write().await;
            let id = g.next_mm_sms_id;
            g.next_mm_sms_id += 1;
            let path = format!("/org/freedesktop/ModemManager1/SMS/{id}");
            g.mm_sms.insert(
                id,
                MmSmsRecord {
                    path: path.clone(),
                    number,
                    text,
                    state: 3,    // MM_SMS_STATE_RECEIVED
                    pdu_type: 1, // MM_SMS_PDU_TYPE_DELIVER
                    timestamp,
                },
            );
            (id, path)
        };
        let obj = self.connection.object_server();
        let _ = obj
            .at(
                path.as_str(),
                MmSms {
                    id,
                    state: self.state.clone(),
                    fw: self.fw.clone(),
                },
            )
            .await;
        if let Ok(mi) = obj.interface::<_, MmModemMessaging>(PATH_MM_MODEM).await {
            let em = mi.signal_emitter();
            let _ = mi.get().await.messages_changed(em).await;
            if let Ok(op) = OwnedObjectPath::try_from(path.as_str()) {
                let _ = MmModemMessaging::added(em, op, true).await;
            }
        }
        path
    }
}

#[derive(Clone, Debug)]
pub struct MonitorConfig {
    pub framework_socket: PathBuf,
    pub applications_dir: Option<PathBuf>,
    pub supervisor_socket: Option<PathBuf>,
}

async fn push_dns_to_supervisor(socket: &PathBuf, servers: Vec<String>) {
    if let Ok(mut conn) = VarlinkConn::connect(socket).await {
        let _ = supervisor::Supervisor::new(&mut conn)
            .set_dns(supervisor::SetDnsParams {
                servers,
                search: Vec::new(),
            })
            .await;
    }
}

fn resolve_notification_icon(applications_dir: Option<&std::path::Path>, pkg: &str) -> String {
    if let Some(dir) = applications_dir {
        if is_valid_package_name(pkg) {
            let png = android_icons_dir(dir).join(format!("{MANAGED_PREFIX}{pkg}.png"));
            if png.is_file() {
                return png.to_string_lossy().into_owned();
            }
        }
    }
    if is_valid_package_name(pkg) {
        fallback_xdg_icon_for_android_package(pkg).to_string()
    } else {
        String::new()
    }
}

fn spawn_android_app_window(pkg: &str) {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    for bin in ["/usr/local/bin/andy-app-window", "/system_ext/bin/andy-app-window"] {
        if std::path::Path::new(bin).is_file() {
            let _ = std::process::Command::new(bin)
                .arg(pkg)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            return;
        }
    }
}

async fn run_notification_feedback_listener(
    handle: Arc<ProjectionHandle>,
    mut shutdown: watch::Receiver<bool>,
) {
    let Ok(rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.Notifications")
        .and_then(|b| b.path("/org/freedesktop/Notifications"))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(mut stream) = MessageStream::for_match_rule(rule, &handle.connection, None).await else {
        return;
    };
    loop {
        let next_msg = std::future::poll_fn(|cx| {
            use zbus::export::futures_core::Stream;
            std::pin::Pin::new(&mut stream).poll_next(cx)
        });
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            item = next_msg => {
                let Some(Ok(msg)) = item else {
                    break;
                };
                let member = msg.header().member().map(|m| m.as_str().to_string());
                match member.as_deref() {
                    Some("ActionInvoked") => {
                        if let Ok((nid, action_key)) = msg.body().deserialize::<(u32, String)>() {
                            let h = handle.clone();
                            tokio::spawn(async move {
                                h.handle_session_notification_action(nid, &action_key).await;
                            });
                        }
                    }
                    Some("NotificationClosed") => {
                        if let Ok((nid, reason)) = msg.body().deserialize::<(u32, u32)>() {
                            let h = handle.clone();
                            tokio::spawn(async move {
                                h.handle_session_notification_closed(nid, reason).await;
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn run_bluez_agent_owner_watcher(
    handle: Arc<ProjectionHandle>,
    fw: Framework,
    mut shutdown: watch::Receiver<bool>,
) {
    let Ok(rule) = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.DBus")
        .and_then(|b| b.member("NameOwnerChanged"))
        .map(|b| b.build())
    else {
        return;
    };
    let Ok(mut stream) = MessageStream::for_match_rule(rule, &handle.connection, None).await else {
        return;
    };
    loop {
        let next_msg = std::future::poll_fn(|cx| {
            use zbus::export::futures_core::Stream;
            std::pin::Pin::new(&mut stream).poll_next(cx)
        });
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            item = next_msg => {
                let Some(Ok(msg)) = item else {
                    break;
                };
                if let Ok((name, _old_owner, new_owner)) = msg.body().deserialize::<(String, String, String)>() {
                    if !new_owner.is_empty() {
                        continue;
                    }
                    let cleared = {
                        let mut g = handle.state.write().await;
                        let matches = g
                            .bluetooth_agent
                            .as_ref()
                            .map(|a| a.sender == name)
                            .unwrap_or(false);
                        if matches {
                            g.bluetooth_agent = None;
                            g.bluetooth_pairable = false;
                            true
                        } else {
                            false
                        }
                    };
                    if cleared {
                        let obj = handle.connection.object_server();
                        if let Ok(iface) = obj.interface::<_, BluezAdapter>(PATH_BLUEZ_ADAPTER).await {
                            let _ = iface.get().await.pairable_changed(iface.signal_emitter()).await;
                        }
                        if let Ok(mut conn) = fw.connect().await {
                            let _ = bluetooth::Bluetooth::new(&mut conn)
                                .set_agent_active(bluetooth::SetAgentActiveParams { active: false })
                                .await;
                        }
                    }
                }
            }
        }
    }
}

async fn forward_bluez_pairing_request(
    connection: Connection,
    state: SharedState,
    fw: Framework,
    req: bluetooth::PairingRequest,
) {
    let Some(agent) = state.read().await.bluetooth_agent.clone() else {
        return;
    };
    let Some(dev_path_str) = bluez_device_object_path(&req.address) else {
        return;
    };
    let Ok(dev_path) = OwnedObjectPath::try_from(dev_path_str.as_str()) else {
        return;
    };
    let Ok(proxy) = zbus::Proxy::new(
        &connection,
        agent.sender.as_str(),
        agent.path.as_str(),
        "org.bluez.Agent1",
    )
    .await
    else {
        return;
    };

    let reply_params = match req.variant {
        bluetooth::PairingVariant::Confirm => {
            let passkey = req.passkey.unwrap_or(0).clamp(0, 999_999) as u32;
            let res: zbus::Result<()> = proxy.call("RequestConfirmation", &(dev_path, passkey)).await;
            Some(bluetooth::ReplyPairingParams {
                address: req.address.clone(),
                accept: res.is_ok(),
                pin: None,
                passkey: None,
            })
        }
        bluetooth::PairingVariant::Consent => {
            let res: zbus::Result<()> = proxy.call("RequestAuthorization", &(dev_path,)).await;
            Some(bluetooth::ReplyPairingParams {
                address: req.address.clone(),
                accept: res.is_ok(),
                pin: None,
                passkey: None,
            })
        }
        bluetooth::PairingVariant::Pin => {
            let res: zbus::Result<String> = proxy.call("RequestPinCode", &(dev_path,)).await;
            Some(match res {
                Ok(pin) => bluetooth::ReplyPairingParams {
                    address: req.address.clone(),
                    accept: true,
                    pin: Some(pin),
                    passkey: None,
                },
                Err(_) => bluetooth::ReplyPairingParams {
                    address: req.address.clone(),
                    accept: false,
                    pin: None,
                    passkey: None,
                },
            })
        }
        bluetooth::PairingVariant::Passkey => {
            let res: zbus::Result<u32> = proxy.call("RequestPasskey", &(dev_path,)).await;
            Some(match res {
                Ok(pk) => bluetooth::ReplyPairingParams {
                    address: req.address.clone(),
                    accept: true,
                    pin: None,
                    passkey: Some(i64::from(pk)),
                },
                Err(_) => bluetooth::ReplyPairingParams {
                    address: req.address.clone(),
                    accept: false,
                    pin: None,
                    passkey: None,
                },
            })
        }
        bluetooth::PairingVariant::DisplayPasskey => {
            let passkey = req.passkey.unwrap_or(0).clamp(0, 999_999) as u32;
            let _: zbus::Result<()> = proxy.call("DisplayPasskey", &(dev_path, passkey, 0u16)).await;
            None
        }
        bluetooth::PairingVariant::DisplayPin => {
            let pin = format!("{:06}", req.passkey.unwrap_or(0).clamp(0, 999_999));
            let _: zbus::Result<()> = proxy.call("DisplayPinCode", &(dev_path, pin)).await;
            None
        }
    };

    if let Some(params) = reply_params {
        if let Ok(mut conn) = fw.connect().await {
            let _ = bluetooth::Bluetooth::new(&mut conn).reply_pairing(params).await;
        }
    }
}

/// Spawns one Varlink `Monitor` task per `org.andy.*` interface and awaits
/// them all until `shutdown` turns true.
pub async fn run_monitors(
    cfg: MonitorConfig,
    state: SharedState,
    handle: Arc<ProjectionHandle>,
    shutdown: watch::Receiver<bool>,
) {
    *handle.applications_dir.lock().await = cfg.applications_dir.clone();
    let fw = Framework::new(cfg.framework_socket.clone());
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();

    // 0. Session org.freedesktop.Notifications ActionInvoked / NotificationClosed listener
    {
        let (h, sd) = (handle.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            run_notification_feedback_listener(h, sd).await;
        }));
    }

    // 0b. Watch NameOwnerChanged so a crashed/killed BlueZ Agent1 client is cleaned up immediately.
    {
        let (h, fw_agent, sd) = (handle.clone(), fw.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            run_bluez_agent_owner_watcher(h, fw_agent, sd).await;
        }));
    }

    // 1. org.andy.Power.Monitor
    {
        let (fw, st, h, sd) = (fw.clone(), state.clone(), handle.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            monitor::<power::MonitorReply, _>(fw, power::methods::MONITOR, sd, move |reply: power::MonitorReply| {
                let (st, h) = (st.clone(), h.clone());
                async move {
                    st.write().await.battery = reply.event.battery;
                    h.emit_battery().await;
                }
            })
            .await;
        }));
    }

    // 2. org.andy.Network.Monitor
    {
        let (fw, st, h, sd, sup) = (
            fw.clone(),
            state.clone(),
            handle.clone(),
            shutdown.clone(),
            cfg.supervisor_socket.clone(),
        );
        tasks.push(tokio::spawn(async move {
            monitor::<vnet::MonitorReply, _>(fw, vnet::methods::MONITOR, sd, move |reply: vnet::MonitorReply| {
                let (st, h, sup) = (st.clone(), h.clone(), sup.clone());
                async move {
                    let dns = {
                        let mut g = st.write().await;
                        if let Some(wifi) = reply.event.wifi {
                            apply_wifi(&mut g, wifi);
                        }
                        if let Some(servers) = reply.event.dns_servers {
                            if servers != g.dns_servers {
                                g.dns_servers = servers.clone();
                                Some(servers)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    };
                    h.emit_wifi().await;
                    if let (Some(sock), Some(servers)) = (sup, dns) {
                        push_dns_to_supervisor(&sock, servers).await;
                    }
                }
            })
            .await;
        }));
    }

    // 3. org.andy.Bluetooth.Monitor
    {
        let (fw, st, h, sd) = (fw.clone(), state.clone(), handle.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            let fw_pair = fw.clone();
            monitor::<bluetooth::MonitorReply, _>(fw, bluetooth::methods::MONITOR, sd, move |reply: bluetooth::MonitorReply| {
                let (st, h, fw_pair) = (st.clone(), h.clone(), fw_pair.clone());
                async move {
                    let prev = {
                        let mut g = st.write().await;
                        let prev = g.bluetooth.clone();
                        if let Some(disc) = reply.event.state.discoverable {
                            g.bluetooth_discoverable = disc;
                        }
                        g.bluetooth = reply.event.state;
                        prev
                    };
                    h.emit_bluetooth(Some(&prev)).await;
                    if let Some(req) = reply.event.pairing_request {
                        let (conn, st_p, fw_p) = (h.connection.clone(), st.clone(), fw_pair.clone());
                        tokio::spawn(async move {
                            forward_bluez_pairing_request(conn, st_p, fw_p, req).await;
                        });
                    }
                }
            })
            .await;
        }));
    }

    // 4. org.andy.Display.Monitor
    {
        let (fw, st, h, sd) = (fw.clone(), state.clone(), handle.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            monitor::<display::MonitorReply, _>(fw, display::methods::MONITOR, sd, move |reply: display::MonitorReply| {
                let (st, h) = (st.clone(), h.clone());
                async move {
                    let ev = reply.event;
                    let mut changed_hints: Option<String> = None;
                    {
                        let mut g = st.write().await;
                        if let Some(b) = ev.brightness {
                            g.brightness = b;
                        }
                        if let Some(ori) = ev.orientation {
                            g.orientation = ori;
                            g.readings.has_accelerometer = true;
                            g.readings.orientation = orientation_str(ori).into();
                        }
                        if let Some(app_ori) = ev.app_orientation {
                            let s = orientation_str(app_ori.orientation);
                            if s == "undefined" {
                                g.app_orientation_hints.remove(&app_ori.app_id);
                            } else {
                                g.app_orientation_hints.insert(app_ori.app_id, s.into());
                            }
                            changed_hints = Some(
                                serde_json::to_string(&g.app_orientation_hints)
                                    .unwrap_or_else(|_| "{}".into()),
                            );
                        }
                    }
                    h.emit_display().await;
                    if let Some(payload) = changed_hints {
                        if let Ok(iface) = h
                            .connection
                            .object_server()
                            .interface::<_, AndyDisplay>(PATH_DISPLAY)
                            .await
                        {
                            let em = iface.signal_emitter();
                            let _ = iface.get().await.app_orientation_hints_changed(em).await;
                            let _ = AndyDisplay::orientation_hints_changed(em, &payload).await;
                        }
                    }
                }
            })
            .await;
        }));
    }

    // 5. org.andy.Notifications.Monitor
    {
        let (fw, st, h, sd) = (fw.clone(), state.clone(), handle.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            monitor::<vnotif::MonitorReply, _>(fw, vnotif::methods::MONITOR, sd, move |reply: vnotif::MonitorReply| {
                let (st, h) = (st.clone(), h.clone());
                async move {
                    let closed = st.write().await.apply_notifications(reply.event, &h.next_notif_id);
                    h.emit_notifications(&closed).await;
                }
            })
            .await;
        }));
    }

    // 6. org.andy.Telephony.Monitor
    {
        let (fw, st, h, sd) = (fw.clone(), state.clone(), handle.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            monitor::<telephony::MonitorReply, _>(fw, telephony::methods::MONITOR, sd, move |reply: telephony::MonitorReply| {
                let (st, h) = (st.clone(), h.clone());
                async move {
                    let ev = reply.event;
                    if let Some(modem) = ev.modem {
                        st.write().await.modem = modem;
                        h.emit_modem().await;
                    }
                    if let Some(sms) = ev.sms {
                        let ts = sms.timestamp_usec.to_string();
                        let _ = h.ingest_incoming_sms(sms.number, sms.text, ts).await;
                    }
                }
            })
            .await;
        }));
    }

    // 7. org.andy.Apps.Monitor
    if let Some(apps_dir) = cfg.applications_dir.clone() {
        let (fw, st, sd) = (fw.clone(), state.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            let fw_inner = fw.clone();
            monitor::<apps::MonitorReply, _>(fw, apps::methods::MONITOR, sd, move |reply: apps::MonitorReply| {
                let (st, dir, fw_inner) = (st.clone(), apps_dir.clone(), fw_inner.clone());
                async move {
                    let list = reply.event.apps;
                    st.write().await.apps = list.clone();
                    hydrate_android_app_icons(&dir, &list, &fw_inner).await;
                    let dir_sync = dir.clone();
                    let list_sync = list.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = sync_android_desktop_entries(&dir_sync, &list_sync);
                    })
                    .await;
                }
            })
            .await;
        }));
    }

    // 8. org.andy.Camera.Monitor (torch state)
    {
        let (fw, st, sd) = (fw.clone(), state.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            monitor::<camera::MonitorReply, _>(fw, camera::methods::MONITOR, sd, move |reply: camera::MonitorReply| {
                let st = st.clone();
                async move {
                    st.write().await.torch = reply.event.torch;
                }
            })
            .await;
        }));
    }

    // 8b. org.andy.Audio.Monitor (sync Android ringer mode -> org.sigxcpu.Feedback.Profile)
    {
        let (fw, h, sd) = (fw.clone(), handle.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            monitor::<audio::MonitorReply, _>(fw, audio::methods::MONITOR, sd, move |reply: audio::MonitorReply| {
                let h = h.clone();
                async move {
                    h.sync_feedback_profile(reply.event.ringer).await;
                }
            })
            .await;
        }));
    }

    // 9. Bidirectional Android <-> Wayland clipboard bridge (event-driven, zero polling).
    //    `andyd` may start before the compositor creates `wayland-1`, so wait lazily for a
    //    compositor socket in XDG_RUNTIME_DIR before attaching `wl-copy` / `wl-paste --watch`.
    if std::env::var_os("XDG_RUNTIME_DIR").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let last_clip: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (fw_clip, mut sd_clip) = (fw.clone(), shutdown.clone());
        tasks.push(tokio::spawn(async move {
            let mut wl_display: Option<String> = discover_compositor_wayland_display();
            if wl_display.is_none() {
                // Event-driven inotify wait on XDG_RUNTIME_DIR (zero polling) until wayland-1+ appears.
                let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
                let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
                if inotify_fd >= 0 {
                    if let Some(dir) = runtime_dir {
                        if let Ok(cdir) = std::ffi::CString::new(dir.as_encoded_bytes()) {
                            let _ = unsafe {
                                libc::inotify_add_watch(
                                    inotify_fd,
                                    cdir.as_ptr(),
                                    libc::IN_CREATE | libc::IN_MOVED_TO,
                                )
                            };
                        }
                    }
                    // Re-check after adding watch so we never miss a socket created concurrently.
                    wl_display = discover_compositor_wayland_display();
                    if wl_display.is_none() {
                        if let Ok(afd) = tokio::io::unix::AsyncFd::new(inotify_fd) {
                            let mut evbuf = [0u8; 4096];
                            while !*sd_clip.borrow() {
                                let ready = tokio::select! {
                                    _ = sd_clip.changed() => break,
                                    r = afd.readable() => r,
                                };
                                match ready {
                                    Ok(mut guard) => {
                                        loop {
                                            let n = unsafe {
                                                libc::read(
                                                    inotify_fd,
                                                    evbuf.as_mut_ptr().cast(),
                                                    evbuf.len(),
                                                )
                                            };
                                            if n <= 0 {
                                                break;
                                            }
                                        }
                                        guard.clear_ready();
                                        if let Some(d) = discover_compositor_wayland_display() {
                                            wl_display = Some(d);
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                            let _ = afd.into_inner();
                        }
                    }
                    unsafe { libc::close(inotify_fd) };
                }
            }
            let Some(wl_display) = wl_display else { return };

            // 9a. Android -> Wayland (org.andy.Clipboard.Monitor -> wl-copy)
            let android_to_wl = {
                let (fw, sd, last, wl) = (fw_clip.clone(), sd_clip.clone(), last_clip.clone(), wl_display.clone());
                tokio::spawn(async move {
                    monitor::<andy_varlink::clipboard::MonitorReply, _>(
                        fw,
                        andy_varlink::clipboard::methods::MONITOR,
                        sd,
                        move |reply: andy_varlink::clipboard::MonitorReply| {
                            let (last, wl) = (last.clone(), wl.clone());
                            async move {
                                let Some(text) = reply.text else { return };
                                if text.is_empty() {
                                    return;
                                }
                                {
                                    let mut guard = last.lock().await;
                                    if guard.as_deref() == Some(text.as_str()) {
                                        return;
                                    }
                                    *guard = Some(text.clone());
                                }
                                let _ = tokio::task::spawn_blocking(move || {
                                    use std::io::Write;
                                    use std::process::{Command, Stdio};
                                    if let Ok(mut child) = Command::new("wl-copy")
                                        .env("WAYLAND_DISPLAY", &wl)
                                        .args(["--type", "text/plain;charset=utf-8"])
                                        .stdin(Stdio::piped())
                                        .stdout(Stdio::null())
                                        .stderr(Stdio::null())
                                        .spawn()
                                    {
                                        if let Some(mut stdin) = child.stdin.take() {
                                            let _ = stdin.write_all(text.as_bytes());
                                        }
                                        let _ = child.wait();
                                    }
                                })
                                .await;
                            }
                        },
                    )
                    .await;
                })
            };

            // 9b. Wayland -> Android (wl-paste --watch -> org.andy.Clipboard.Set)
            let wl_to_android = {
                let (fw, mut sd, last, wl) = (fw_clip.clone(), sd_clip.clone(), last_clip.clone(), wl_display.clone());
                tokio::spawn(async move {
                    use tokio::io::AsyncBufReadExt;
                    use tokio::process::Command;

                    let mut child = match Command::new("wl-paste")
                        .env("WAYLAND_DISPLAY", &wl)
                        .args([
                            "--no-newline",
                            "--type",
                            "text/plain",
                            "--watch",
                            "sh",
                            "-c",
                            "cat; printf '\\0'",
                        ])
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                    {
                        Ok(c) => c,
                        Err(_) => return,
                    };
                    let Some(stdout) = child.stdout.take() else { return };
                    let mut reader = tokio::io::BufReader::new(stdout);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        let read_res = tokio::select! {
                            _ = sd.changed() => break,
                            r = reader.read_until(0u8, &mut buf) => r,
                        };
                        match read_res {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if buf.last() == Some(&0) {
                                    buf.pop();
                                }
                                let Ok(text) = String::from_utf8(buf.clone()) else { continue };
                                if text.is_empty() {
                                    continue;
                                }
                                if wayland_clipboard_is_sensitive(&wl).await {
                                    continue;
                                }
                                {
                                    let mut guard = last.lock().await;
                                    if guard.as_deref() == Some(text.as_str()) {
                                        continue;
                                    }
                                    *guard = Some(text.clone());
                                }
                                if let Ok(mut conn) = fw.connect().await {
                                    let _ = conn
                                        .call::<_, serde_json::Value>(
                                            andy_varlink::clipboard::methods::SET,
                                            &andy_varlink::clipboard::SetParams {
                                                text,
                                                mime_type: Some("text/plain".to_string()),
                                            },
                                        )
                                        .await;
                                }
                            }
                        }
                    }
                    let _ = child.kill().await;
                })
            };

            let _ = tokio::join!(android_to_wl, wl_to_android);
        }));
    }

    for t in tasks {
        let _ = t.await;
    }
}

fn discover_compositor_wayland_display() -> Option<String> {
    if let Ok(wd) = std::env::var("WAYLAND_DISPLAY") {
        let trimmed = wd.trim();
        if !trimmed.is_empty() && trimmed != "wayland-0" {
            return Some(trimmed.to_string());
        }
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let mut best: Option<(u32, String)> = None;
    for ent in std::fs::read_dir(&runtime).ok()?.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if let Some(num_str) = name.strip_prefix("wayland-") {
            if let Ok(n) = num_str.parse::<u32>() {
                // Skip wayland-0 (the underlying display host); prefer the compositor's wayland-1+.
                if n >= 1 && !name.ends_with(".lock") {
                    if best.as_ref().map_or(true, |(bn, _)| n > *bn) {
                        best = Some((n, name));
                    }
                }
            }
        }
    }
    best.map(|(_, name)| name)
}

fn orientation_str(ori: display::Orientation) -> &'static str {
    match ori {
        display::Orientation::Undefined => "undefined",
        display::Orientation::Normal => "normal",
        display::Orientation::BottomUp => "bottom-up",
        display::Orientation::LeftUp => "left-up",
        display::Orientation::RightUp => "right-up",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardSensitivity {
    Safe,
    /// Sensitive MIME type directly present (e.g. KeePass, Bitwarden, Freedesktop Secret).
    Sensitive,
    /// `x-kde-passwordManagerHint` MIME type is present; caller must inspect its value
    /// and block when the trimmed value equals `"secret"` (case-insensitive).
    CheckKdeHint,
}

/// Evaluates `wl-paste --list-types` output to determine whether the current Wayland
/// clipboard selection belongs to a password manager or secret store.
pub fn classify_wayland_clipboard_types(mime_list: &str) -> ClipboardSensitivity {
    let mut saw_kde_hint = false;
    for raw in mime_list.lines() {
        let mime = raw.trim().to_ascii_lowercase();
        if mime.is_empty() {
            continue;
        }
        if mime == "application/x-keepass"
            || mime.starts_with("application/x-keepass")
            || mime == "application/x-bitwarden"
            || mime.starts_with("application/x-bitwarden")
            || mime == "org.freedesktop.secret"
            || mime.starts_with("org.freedesktop.secret.")
            || mime.starts_with("org.freedesktop.secret/")
        {
            return ClipboardSensitivity::Sensitive;
        }
        if mime == "x-kde-passwordmanagerhint" {
            saw_kde_hint = true;
        }
    }
    if saw_kde_hint {
        ClipboardSensitivity::CheckKdeHint
    } else {
        ClipboardSensitivity::Safe
    }
}

/// Returns `true` if a Wayland clipboard selection should be blocked from syncing to Android.
pub fn should_skip_wayland_clipboard_sync(mime_list: &str, kde_hint_value: Option<&str>) -> bool {
    match classify_wayland_clipboard_types(mime_list) {
        ClipboardSensitivity::Sensitive => true,
        ClipboardSensitivity::CheckKdeHint => kde_hint_value
            .map(|v| v.trim().eq_ignore_ascii_case("secret"))
            .unwrap_or(false),
        ClipboardSensitivity::Safe => false,
    }
}

async fn wayland_clipboard_is_sensitive(wl_display: &str) -> bool {
    use tokio::process::Command;

    let Ok(Ok(out)) = tokio::time::timeout(
        Duration::from_millis(500),
        Command::new("wl-paste")
            .env("WAYLAND_DISPLAY", wl_display)
            .arg("--list-types")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let mime_list = String::from_utf8_lossy(&out.stdout);
    match classify_wayland_clipboard_types(&mime_list) {
        ClipboardSensitivity::Sensitive => true,
        ClipboardSensitivity::Safe => false,
        ClipboardSensitivity::CheckKdeHint => {
            let hint_val = match tokio::time::timeout(
                Duration::from_millis(500),
                Command::new("wl-paste")
                    .env("WAYLAND_DISPLAY", wl_display)
                    .args(["--no-newline", "--type", "x-kde-passwordManagerHint"])
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .output(),
            )
            .await
            {
                Ok(Ok(o)) if o.status.success() => {
                    Some(String::from_utf8_lossy(&o.stdout).into_owned())
                }
                _ => None,
            };
            should_skip_wayland_clipboard_sync(&mime_list, hint_val.as_deref())
        }
    }
}

#[cfg(test)]
mod clipboard_filter_tests {
    use super::*;

    #[test]
    fn allows_regular_text_clips() {
        let mimes = "text/plain;charset=utf-8\ntext/plain\nUTF8_STRING\n";
        assert_eq!(classify_wayland_clipboard_types(mimes), ClipboardSensitivity::Safe);
        assert!(!should_skip_wayland_clipboard_sync(mimes, None));
    }

    #[test]
    fn blocks_password_manager_mime_types() {
        for mime in [
            "application/x-keepass",
            "application/x-keepassxc",
            "application/x-bitwarden",
            "org.freedesktop.secret",
            "org.freedesktop.secret.item",
        ] {
            let list = format!("text/plain;charset=utf-8\n{mime}\n");
            assert_eq!(
                classify_wayland_clipboard_types(&list),
                ClipboardSensitivity::Sensitive,
                "expected Sensitive for {mime}"
            );
            assert!(should_skip_wayland_clipboard_sync(&list, None));
        }
    }

    #[test]
    fn kde_password_manager_hint_blocks_only_when_secret() {
        let list = "text/plain;charset=utf-8\nx-kde-passwordManagerHint\n";
        assert_eq!(
            classify_wayland_clipboard_types(list),
            ClipboardSensitivity::CheckKdeHint
        );
        assert!(should_skip_wayland_clipboard_sync(list, Some("secret")));
        assert!(should_skip_wayland_clipboard_sync(list, Some(" SECRET\n")));
        assert!(!should_skip_wayland_clipboard_sync(list, Some("public")));
        assert!(!should_skip_wayland_clipboard_sync(list, Some("")));
        assert!(!should_skip_wayland_clipboard_sync(list, None));
    }
}
