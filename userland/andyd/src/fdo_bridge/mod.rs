//! Event-driven Freedesktop D-Bus bridge exposing Android hardware and system
//! state via standard Linux interfaces (UPower, NetworkManager, BlueZ,
//! ModemManager1, CallAudio, SensorProxy, Notifications, login1).

#![allow(unused_imports, dead_code)]

mod bluez;
mod desktop;
mod modem;
mod network;
mod notifications;
mod power_display;
mod types;

pub use desktop::*;
pub use types::*;

pub(crate) use bluez::*;
pub(crate) use modem::*;
pub(crate) use network::*;
pub(crate) use notifications::*;
pub(crate) use power_display::*;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use zbus::fdo::ObjectManager;
use zbus::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::watch;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value as ZValue};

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

    /// Forward active Android notifications from `AndyBridge` as a D-Bus client to the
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
