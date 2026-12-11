#![allow(unused_imports, dead_code)]
use super::*;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use zbus::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value as ZValue};

pub(crate) fn nm_ap_object_path(idx: usize) -> String {
    format!("/org/freedesktop/NetworkManager/AccessPoint/{idx}")
}

pub(crate) fn nm_settings_conn_path(idx: usize) -> String {
    format!("/org/freedesktop/NetworkManager/Settings/{idx}")
}

pub(crate) fn effective_wifi_networks(w: &WifiState) -> Vec<WifiNetworkInfo> {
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

pub(crate) fn effective_saved_networks(w: &WifiState) -> Vec<SavedWifiNetwork> {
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

pub(crate) fn active_ap_index(w: &WifiState) -> Option<usize> {
    if !w.connected || w.ssid.is_empty() {
        return None;
    }
    let nets = effective_wifi_networks(w);
    nets.iter()
        .position(|n| n.connected || n.ssid == w.ssid)
        .or(if !nets.is_empty() { Some(0) } else { None })
}

pub(crate) async fn emit_wifi_subdevice_signals(obj: &zbus::ObjectServer, skip_nm_device: bool) {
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

pub(crate) async fn emit_wifi_nm_root_signals(obj: &zbus::ObjectServer) {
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

pub(crate) async fn emit_wifi_state_signals(obj: &zbus::ObjectServer) {
    emit_wifi_nm_root_signals(obj).await;
    emit_wifi_subdevice_signals(obj, false).await;
}

pub(crate) struct NetworkManagerRoot {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}
impl NetworkManagerRoot {
    pub(crate) async fn emit_self_signals(&self, em: &SignalEmitter<'_>) {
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
    pub(crate) async fn wireless_enabled(&self) -> bool {
        self.state.read().await.snapshot.wifi.enabled
    }
    #[zbus(property)]
    pub(crate) async fn set_wireless_enabled(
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
    pub(crate) async fn wireless_hardware_enabled(&self) -> bool {
        true
    }
    #[zbus(property)]
    pub(crate) async fn state(&self) -> u32 {
        self.state.read().await.snapshot.wifi.state
    }
    #[zbus(property)]
    pub(crate) async fn connectivity(&self) -> u32 {
        self.state.read().await.snapshot.wifi.connectivity
    }
    #[zbus(property)]
    pub(crate) async fn connectivity_check_available(&self) -> bool {
        true
    }
    #[zbus(property)]
    pub(crate) async fn connectivity_check_enabled(&self) -> bool {
        self.state.read().await.connectivity_check_enabled
    }
    #[zbus(property)]
    pub(crate) async fn set_connectivity_check_enabled(&self, enabled: bool) -> zbus::fdo::Result<()> {
        self.state.write().await.connectivity_check_enabled = enabled;
        Ok(())
    }
    #[zbus(property)]
    pub(crate) async fn primary_connection(&self) -> OwnedObjectPath {
        let p = if self.state.read().await.snapshot.wifi.connected {
            PATH_NM_ACTIVE_CONN
        } else {
            "/"
        };
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    pub(crate) async fn primary_connection_type(&self) -> String {
        if self.state.read().await.snapshot.wifi.connected {
            "802-11-wireless".into()
        } else {
            String::new()
        }
    }
    #[zbus(property)]
    pub(crate) async fn active_connections(&self) -> Vec<OwnedObjectPath> {
        if self.state.read().await.snapshot.wifi.connected {
            vec![OwnedObjectPath::try_from(PATH_NM_ACTIVE_CONN).unwrap()]
        } else {
            Vec::new()
        }
    }
    #[zbus(property)]
    pub(crate) async fn devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(PATH_NM_WIFI_DEV).unwrap()]
    }
    #[zbus(property)]
    pub(crate) async fn all_devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(PATH_NM_WIFI_DEV).unwrap()]
    }
    pub(crate) async fn get_devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        let dev = OwnedObjectPath::try_from(PATH_NM_WIFI_DEV)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        Ok(vec![dev])
    }
    pub(crate) async fn get_all_devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        self.get_devices().await
    }
    pub(crate) async fn check_connectivity(&self) -> u32 {
        self.state.read().await.snapshot.wifi.connectivity
    }
    pub(crate) async fn activate_connection(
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
    pub(crate) async fn add_and_activate_connection(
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
    pub(crate) async fn deactivate_connection(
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
    pub(crate) async fn device_added(emitter: &SignalEmitter<'_>, device_path: OwnedObjectPath) -> zbus::Result<()>;
    #[zbus(signal)]
    pub(crate) async fn device_removed(emitter: &SignalEmitter<'_>, device_path: OwnedObjectPath) -> zbus::Result<()>;
}

pub(crate) struct NmDevice {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}
#[interface(name = "org.freedesktop.NetworkManager.Device")]
impl NmDevice {
    #[zbus(property)]
    pub(crate) async fn interface(&self) -> String {
        "wlan0".into()
    }
    #[zbus(property)]
    pub(crate) async fn device_type(&self) -> u32 {
        2
    }
    #[zbus(property)]
    pub(crate) async fn hw_address(&self) -> String {
        let addr = self.state.read().await.snapshot.wifi.hw_address.clone();
        if addr.is_empty() { "02:00:00:00:00:00".into() } else { addr }
    }
    #[zbus(property)]
    pub(crate) async fn managed(&self) -> bool {
        true
    }
    #[zbus(property)]
    pub(crate) async fn autoconnect(&self) -> bool {
        true
    }
    #[zbus(property)]
    pub(crate) async fn set_autoconnect(&self, _v: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }
    #[zbus(property)]
    pub(crate) async fn state(&self) -> u32 {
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
    pub(crate) async fn state_reason(&self) -> (u32, u32) {
        (self.state().await, 0)
    }
    #[zbus(property)]
    pub(crate) async fn interface_flags(&self) -> u32 {
        let w = &self.state.read().await.snapshot.wifi;
        if w.connected { 0x3 } else if w.enabled { 0x1 } else { 0x0 }
    }
    #[zbus(property)]
    pub(crate) async fn active_connection(&self) -> OwnedObjectPath {
        let p = if self.state.read().await.snapshot.wifi.connected {
            PATH_NM_ACTIVE_CONN
        } else {
            "/"
        };
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    pub(crate) async fn available_connections(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let saved = effective_saved_networks(&g.snapshot.wifi);
        (0..saved.len())
            .filter_map(|i| OwnedObjectPath::try_from(nm_settings_conn_path(i)).ok())
            .collect()
    }
    pub(crate) async fn disconnect(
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
    pub(crate) async fn device_state_changed(emitter: &SignalEmitter<'_>, new_state: u32, old_state: u32, reason: u32) -> zbus::Result<()>;
}

pub(crate) struct NmWirelessDevice {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}
#[interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl NmWirelessDevice {
    #[zbus(property)]
    pub(crate) async fn active_access_point(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let p = active_ap_index(&g.snapshot.wifi)
            .map(nm_ap_object_path)
            .unwrap_or_else(|| "/".into());
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    pub(crate) async fn access_points(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let nets = effective_wifi_networks(&g.snapshot.wifi);
        (0..nets.len())
            .filter_map(|i| OwnedObjectPath::try_from(nm_ap_object_path(i)).ok())
            .collect()
    }
    #[zbus(property)]
    pub(crate) async fn last_scan(&self) -> i64 {
        self.state.read().await.last_wifi_scan_ms
    }
    #[zbus(property)]
    pub(crate) async fn wireless_capabilities(&self) -> u32 {
        0xFF
    }
    #[zbus(property)]
    pub(crate) async fn mode(&self) -> u32 {
        2
    }
    pub(crate) async fn get_access_points(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        Ok(self.access_points().await)
    }
    pub(crate) async fn get_all_access_points(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        Ok(self.access_points().await)
    }
    pub(crate) async fn request_scan(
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
    pub(crate) async fn access_point_added(emitter: &SignalEmitter<'_>, access_point: OwnedObjectPath) -> zbus::Result<()>;
    #[zbus(signal)]
    pub(crate) async fn access_point_removed(emitter: &SignalEmitter<'_>, access_point: OwnedObjectPath) -> zbus::Result<()>;
}

pub(crate) struct NmAccessPoint {
    pub(crate) index: usize,
    pub(crate) state: SharedFdoState,
}
impl NmAccessPoint {
    pub(crate) async fn entry(&self) -> Option<WifiNetworkInfo> {
        let g = self.state.read().await;
        effective_wifi_networks(&g.snapshot.wifi).into_iter().nth(self.index)
    }
}
#[interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl NmAccessPoint {
    #[zbus(property)]
    pub(crate) async fn ssid(&self) -> Vec<u8> {
        self.entry().await.map(|n| n.ssid.into_bytes()).unwrap_or_default()
    }
    #[zbus(property)]
    pub(crate) async fn strength(&self) -> u8 {
        self.entry().await.map(|n| n.strength).unwrap_or(0)
    }
    #[zbus(property)]
    pub(crate) async fn flags(&self) -> u32 {
        self.entry().await.map(|n| n.flags).unwrap_or(0)
    }
    #[zbus(property)]
    pub(crate) async fn wpa_flags(&self) -> u32 {
        self.entry().await.map(|n| n.wpa_flags).unwrap_or(0)
    }
    #[zbus(property)]
    pub(crate) async fn rsn_flags(&self) -> u32 {
        self.entry().await.map(|n| n.rsn_flags).unwrap_or(0)
    }
    #[zbus(property)]
    pub(crate) async fn frequency(&self) -> u32 {
        self.entry().await.map(|n| n.frequency.max(2412)).unwrap_or(2412)
    }
    #[zbus(property)]
    pub(crate) async fn hw_address(&self) -> String {
        self.entry()
            .await
            .map(|n| if n.bssid.is_empty() { "00:00:00:00:00:00".into() } else { n.bssid })
            .unwrap_or_else(|| "00:00:00:00:00:00".into())
    }
    #[zbus(property)]
    pub(crate) async fn mode(&self) -> u32 {
        2
    }
    #[zbus(property)]
    pub(crate) async fn max_bitrate(&self) -> u32 {
        866_000
    }
}

pub(crate) struct NmActiveConnection {
    pub(crate) state: SharedFdoState,
}
#[interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl NmActiveConnection {
    #[zbus(property)]
    pub(crate) async fn connection(&self) -> OwnedObjectPath {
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
    pub(crate) async fn specific_object(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let p = active_ap_index(&g.snapshot.wifi)
            .map(nm_ap_object_path)
            .unwrap_or_else(|| "/".into());
        OwnedObjectPath::try_from(p).unwrap()
    }
    #[zbus(property)]
    pub(crate) async fn state(&self) -> u32 {
        if self.state.read().await.snapshot.wifi.connected { 2 } else { 4 }
    }
    #[zbus(property)]
    pub(crate) async fn id(&self) -> String {
        self.state.read().await.snapshot.wifi.ssid.clone()
    }
    #[zbus(property)]
    pub(crate) async fn uuid(&self) -> String {
        let g = self.state.read().await;
        let saved = effective_saved_networks(&g.snapshot.wifi);
        saved
            .iter()
            .find(|s| s.ssid == g.snapshot.wifi.ssid)
            .map(|s| s.uuid.clone())
            .unwrap_or_default()
    }
    #[zbus(property, name = "Type")]
    pub(crate) async fn conn_type(&self) -> String {
        "802-11-wireless".into()
    }
    #[zbus(property)]
    pub(crate) async fn devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(PATH_NM_WIFI_DEV).unwrap()]
    }
    #[zbus(signal, name = "StateChanged")]
    pub(crate) async fn active_state_changed(emitter: &SignalEmitter<'_>, state: u32, reason: u32) -> zbus::Result<()>;
}

pub(crate) struct NmSettings {
    pub(crate) state: SharedFdoState,
}
#[interface(name = "org.freedesktop.NetworkManager.Settings")]
impl NmSettings {
    #[zbus(property)]
    pub(crate) async fn connections(&self) -> Vec<OwnedObjectPath> {
        let g = self.state.read().await;
        let saved = effective_saved_networks(&g.snapshot.wifi);
        (0..saved.len())
            .filter_map(|i| OwnedObjectPath::try_from(nm_settings_conn_path(i)).ok())
            .collect()
    }
    pub(crate) async fn list_connections(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        Ok(self.connections().await)
    }
    #[zbus(signal)]
    pub(crate) async fn new_connection(emitter: &SignalEmitter<'_>, connection: OwnedObjectPath) -> zbus::Result<()>;
    #[zbus(signal)]
    pub(crate) async fn connection_removed(emitter: &SignalEmitter<'_>, connection: OwnedObjectPath) -> zbus::Result<()>;
}

pub(crate) struct NmSettingsConnection {
    pub(crate) index: usize,
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}
#[interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl NmSettingsConnection {
    pub(crate) async fn get_settings(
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
    pub(crate) async fn delete(&self) -> zbus::fdo::Result<()> {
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
    pub(crate) async fn clear_secrets(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

