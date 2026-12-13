//! org.freedesktop.NetworkManager (Wi-Fi device, access points, saved
//! connections), backed by `org.andy.Network`.

use super::state::*;
use crate::framework::{dbus_error, Framework};
use andy_varlink::network::{self, AccessPoint, Network, Security, WifiState};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

/// MAC address reported for the Wi-Fi device; Android does not expose the real one.
const WIFI_HW_ADDRESS: &str = "02:00:00:00:00:00";
const NM_SETTING_WIRELESS: &str = "802-11-wireless";
const NM_SETTING_WIRELESS_SECURITY: &str = "802-11-wireless-security";

pub(crate) fn nm_ap_object_path(idx: usize) -> String {
    format!("/org/freedesktop/NetworkManager/AccessPoint/{idx}")
}

pub(crate) fn nm_settings_conn_path(idx: usize) -> String {
    format!("/org/freedesktop/NetworkManager/Settings/{idx}")
}

/// Stable connection UUID derived from the SSID (RFC 4122 layout, version 5 bits).
pub fn connection_uuid(ssid: &str) -> String {
    let d = Sha256::digest(ssid.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&d[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// NM AP flags, WPA flags and RSN flags (NM80211ApFlags / NM80211ApSecurityFlags).
pub(crate) fn nm_security_flags(sec: Security) -> (u32, u32, u32) {
    const PAIR_CCMP: u32 = 0x8;
    const GROUP_CCMP: u32 = 0x80;
    match sec {
        Security::Open => (0, 0, 0),
        Security::Wep => (1, 0, 0),
        Security::WpaPsk => (1, 0, PAIR_CCMP | GROUP_CCMP | 0x100),
        Security::Eap => (1, 0, PAIR_CCMP | GROUP_CCMP | 0x200),
        Security::Sae => (1, 0, PAIR_CCMP | GROUP_CCMP | 0x400),
        Security::Owe => (0, 0, PAIR_CCMP | GROUP_CCMP | 0x800),
    }
}

/// `802-11-wireless-security.key-mgmt` for a security type.
fn key_mgmt(sec: Security) -> Option<&'static str> {
    match sec {
        Security::Open => None,
        Security::Wep => Some("none"),
        Security::WpaPsk => Some("wpa-psk"),
        Security::Eap => Some("wpa-eap"),
        Security::Sae => Some("sae"),
        Security::Owe => Some("owe"),
    }
}

fn security_from_key_mgmt(key_mgmt: &str) -> Option<Security> {
    match key_mgmt {
        "wpa-psk" => Some(Security::WpaPsk),
        "sae" => Some(Security::Sae),
        "wpa-eap" => Some(Security::Eap),
        "owe" => Some(Security::Owe),
        "none" => Some(Security::Wep),
        _ => None,
    }
}

fn active_ssid(w: &WifiState) -> Option<&str> {
    w.ssid.as_deref().filter(|s| w.connected && !s.is_empty())
}

/// Scan results; while connected without results, the current network alone.
pub(crate) fn effective_access_points(w: &WifiState) -> Vec<AccessPoint> {
    if !w.access_points.is_empty() {
        return w.access_points.clone();
    }
    match active_ssid(w) {
        Some(ssid) => vec![AccessPoint {
            ssid: ssid.to_string(),
            bssid: w.bssid.clone().unwrap_or_else(|| "00:00:00:00:00:00".into()),
            frequency_mhz: 2412,
            strength: 0,
            security: Security::WpaPsk,
            saved: true,
        }],
        None => Vec::new(),
    }
}

/// Saved networks, including the connected one.
pub(crate) fn effective_saved_networks(w: &WifiState) -> Vec<String> {
    let mut out = w.saved.clone();
    if let Some(ssid) = active_ssid(w) {
        if !out.iter().any(|s| s == ssid) {
            out.push(ssid.to_string());
        }
    }
    out
}

pub(crate) fn active_ap_index(w: &WifiState) -> Option<usize> {
    let ssid = active_ssid(w)?;
    let aps = effective_access_points(w);
    aps.iter().position(|a| a.ssid == ssid).or(if aps.is_empty() { None } else { Some(0) })
}

/// NMDeviceState
pub(crate) fn nm_device_state(w: &WifiState) -> u32 {
    if !w.enabled {
        20 // UNAVAILABLE
    } else if w.connected {
        100 // ACTIVATED
    } else {
        30 // DISCONNECTED
    }
}

/// NMState and NMConnectivityState, counting mobile data as connectivity too.
pub(crate) fn nm_state(g: &ProjectionState) -> (u32, u32) {
    let cellular = g.modem.mobile_data
        && matches!(g.modem.registration, andy_varlink::telephony::RegistrationState::Home | andy_varlink::telephony::RegistrationState::Roaming);
    if g.wifi.connected || cellular {
        (70, 4) // CONNECTED_GLOBAL, FULL
    } else {
        (20, 1) // DISCONNECTED, NONE
    }
}

/// Applies an `org.andy.Network` Wi-Fi state, honouring a pending radio toggle.
pub(crate) fn apply_wifi(g: &mut ProjectionState, mut w: WifiState) {
    if let Some((held, until)) = g.wifi_enabled_hold {
        if Instant::now() < until {
            w.enabled = held;
            if !held {
                w.connected = false;
                w.ssid = None;
                w.access_points.clear();
            }
        } else {
            g.wifi_enabled_hold = None;
        }
    }
    g.wifi = w;
}

pub(crate) async fn emit_wifi_subdevice_signals(obj: &zbus::ObjectServer, skip_nm_device: bool) {
    if !skip_nm_device {
        if let Ok(iface) = obj.interface::<_, NmDevice>(PATH_NM_WIFI_DEV).await {
            let em = iface.signal_emitter();
            let d = iface.get().await;
            let (prev_state, new_state) = {
                let mut g = d.state.write().await;
                let next = nm_device_state(&g.wifi);
                (std::mem::replace(&mut g.last_nm_dev_state, next), next)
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
        let _ = ac.id_changed(em).await;
        let _ = ac.uuid_changed(em).await;
    }
}

pub(crate) async fn emit_wifi_nm_root_signals(obj: &zbus::ObjectServer) {
    if let Ok(iface) = obj.interface::<_, NetworkManagerRoot>(PATH_NM).await {
        iface.get().await.emit_self_signals(iface.signal_emitter()).await;
    }
}

pub(crate) async fn emit_wifi_state_signals(obj: &zbus::ObjectServer) {
    emit_wifi_nm_root_signals(obj).await;
    emit_wifi_subdevice_signals(obj, false).await;
}

pub(crate) struct NetworkManagerRoot {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

impl NetworkManagerRoot {
    pub(crate) async fn emit_self_signals(&self, em: &SignalEmitter<'_>) {
        let _ = self.wireless_enabled_changed(em).await;
        let _ = self.state_changed(em).await;
        let _ = self.connectivity_changed(em).await;
        let _ = self.primary_connection_changed(em).await;
        let _ = self.primary_connection_type_changed(em).await;
        let _ = self.active_connections_changed(em).await;
    }

    async fn connect_wifi(&self, ssid: String, psk: Option<String>, security: Option<Security>) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Network::new(&mut c)
            .connect(network::ConnectParams { ssid, psk, security })
            .await
            .map_err(dbus_error)?;
        Ok(())
    }

    async fn ap_ssid(&self, specific_object: &OwnedObjectPath) -> Option<String> {
        let idx = specific_object
            .as_str()
            .strip_prefix("/org/freedesktop/NetworkManager/AccessPoint/")?
            .parse::<usize>()
            .ok()?;
        effective_access_points(&self.state.read().await.wifi).get(idx).map(|a| a.ssid.clone())
    }
}

fn wifi_settings_str(settings: &HashMap<String, HashMap<String, OwnedValue>>, section: &str, key: &str) -> Option<String> {
    settings
        .get(section)
        .and_then(|s| s.get(key))
        .and_then(|v| String::try_from(v.clone()).ok())
        .filter(|s| !s.is_empty())
}

#[interface(name = "org.freedesktop.NetworkManager")]
impl NetworkManagerRoot {
    #[zbus(property)]
    pub(crate) async fn wireless_enabled(&self) -> bool {
        self.state.read().await.wifi.enabled
    }

    #[zbus(property)]
    pub(crate) async fn set_wireless_enabled(
        &self,
        enabled: bool,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Network::new(&mut c)
            .set_wifi_enabled(network::SetWifiEnabledParams { enabled })
            .await
            .map_err(dbus_error)?;
        {
            // Hold the requested state for 3 s so that broadcasts sent while
            // Android toggles the radio do not bounce the switch back.
            let mut g = self.state.write().await;
            g.wifi_enabled_hold = Some((enabled, Instant::now() + Duration::from_secs(3)));
            let w = g.wifi.clone();
            apply_wifi(&mut g, w);
        }
        // Emit through `emitter`: re-borrowing this interface via `obj` would deadlock.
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
        nm_state(&*self.state.read().await).0
    }

    #[zbus(property)]
    pub(crate) async fn connectivity(&self) -> u32 {
        nm_state(&*self.state.read().await).1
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
        let p = if self.state.read().await.wifi.connected { PATH_NM_ACTIVE_CONN } else { "/" };
        OwnedObjectPath::try_from(p).unwrap()
    }

    #[zbus(property)]
    pub(crate) async fn primary_connection_type(&self) -> String {
        if self.state.read().await.wifi.connected { NM_SETTING_WIRELESS.into() } else { String::new() }
    }

    #[zbus(property)]
    pub(crate) async fn active_connections(&self) -> Vec<OwnedObjectPath> {
        if self.state.read().await.wifi.connected {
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
        self.devices().await
    }

    pub(crate) async fn get_devices(&self) -> Vec<OwnedObjectPath> {
        self.devices().await
    }

    pub(crate) async fn get_all_devices(&self) -> Vec<OwnedObjectPath> {
        self.devices().await
    }

    pub(crate) async fn check_connectivity(&self) -> u32 {
        nm_state(&*self.state.read().await).1
    }

    pub(crate) async fn activate_connection(
        &self,
        connection: OwnedObjectPath,
        _device: OwnedObjectPath,
        specific_object: OwnedObjectPath,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let from_conn = {
            let g = self.state.read().await;
            connection
                .as_str()
                .strip_prefix("/org/freedesktop/NetworkManager/Settings/")
                .and_then(|s| s.parse::<usize>().ok())
                .and_then(|idx| effective_saved_networks(&g.wifi).get(idx).cloned())
        };
        let ssid = match self.ap_ssid(&specific_object).await.or(from_conn) {
            Some(s) => s,
            None => return Err(zbus::fdo::Error::UnknownObject("no such connection or access point".into())),
        };
        self.connect_wifi(ssid, None, None).await?;
        Ok(OwnedObjectPath::try_from(PATH_NM_ACTIVE_CONN).unwrap())
    }

    pub(crate) async fn add_and_activate_connection(
        &self,
        settings: HashMap<String, HashMap<String, OwnedValue>>,
        _device: OwnedObjectPath,
        specific_object: OwnedObjectPath,
    ) -> zbus::fdo::Result<(OwnedObjectPath, OwnedObjectPath)> {
        let from_settings = settings
            .get(NM_SETTING_WIRELESS)
            .and_then(|sec| sec.get("ssid"))
            .and_then(|v| <Vec<u8>>::try_from(v.clone()).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|s| !s.is_empty());
        let ssid = match from_settings {
            Some(s) => s,
            None => self
                .ap_ssid(&specific_object)
                .await
                .ok_or_else(|| zbus::fdo::Error::InvalidArgs("no SSID and no access point given".into()))?,
        };
        let psk = wifi_settings_str(&settings, NM_SETTING_WIRELESS_SECURITY, "psk");
        let security = wifi_settings_str(&settings, NM_SETTING_WIRELESS_SECURITY, "key-mgmt")
            .as_deref()
            .and_then(security_from_key_mgmt);
        let idx = {
            let g = self.state.read().await;
            let saved = effective_saved_networks(&g.wifi);
            saved.iter().position(|s| *s == ssid).unwrap_or(saved.len())
        };
        self.connect_wifi(ssid, psk, security).await?;
        Ok((
            OwnedObjectPath::try_from(nm_settings_conn_path(idx)).unwrap(),
            OwnedObjectPath::try_from(PATH_NM_ACTIVE_CONN).unwrap(),
        ))
    }

    pub(crate) async fn deactivate_connection(&self, _active_connection: OwnedObjectPath) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Network::new(&mut c).disconnect(network::DisconnectParams {}).await.map_err(dbus_error)?;
        Ok(())
    }

    #[zbus(signal)]
    pub(crate) async fn device_added(emitter: &SignalEmitter<'_>, device_path: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn device_removed(emitter: &SignalEmitter<'_>, device_path: OwnedObjectPath) -> zbus::Result<()>;
}

pub(crate) struct NmDevice {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "org.freedesktop.NetworkManager.Device")]
impl NmDevice {
    #[zbus(property)]
    pub(crate) async fn interface(&self) -> String {
        "wlan0".into()
    }

    #[zbus(property)]
    pub(crate) async fn device_type(&self) -> u32 {
        2 // WIFI
    }

    #[zbus(property)]
    pub(crate) async fn hw_address(&self) -> String {
        WIFI_HW_ADDRESS.into()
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
        nm_device_state(&self.state.read().await.wifi)
    }

    #[zbus(property)]
    pub(crate) async fn state_reason(&self) -> (u32, u32) {
        (self.state().await, 0)
    }

    #[zbus(property)]
    pub(crate) async fn interface_flags(&self) -> u32 {
        let w = &self.state.read().await.wifi;
        if w.connected {
            0x3 // UP | LOWER_UP
        } else if w.enabled {
            0x1
        } else {
            0x0
        }
    }

    #[zbus(property)]
    pub(crate) async fn active_connection(&self) -> OwnedObjectPath {
        let p = if self.state.read().await.wifi.connected { PATH_NM_ACTIVE_CONN } else { "/" };
        OwnedObjectPath::try_from(p).unwrap()
    }

    #[zbus(property)]
    pub(crate) async fn available_connections(&self) -> Vec<OwnedObjectPath> {
        let n = effective_saved_networks(&self.state.read().await.wifi).len();
        (0..n).filter_map(|i| OwnedObjectPath::try_from(nm_settings_conn_path(i)).ok()).collect()
    }

    pub(crate) async fn disconnect(&self) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Network::new(&mut c).disconnect(network::DisconnectParams {}).await.map_err(dbus_error)?;
        Ok(())
    }

    #[zbus(signal, name = "StateChanged")]
    pub(crate) async fn device_state_changed(emitter: &SignalEmitter<'_>, new_state: u32, old_state: u32, reason: u32) -> zbus::Result<()>;
}

pub(crate) struct NmWirelessDevice {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl NmWirelessDevice {
    #[zbus(property)]
    pub(crate) async fn active_access_point(&self) -> OwnedObjectPath {
        let p = active_ap_index(&self.state.read().await.wifi).map(nm_ap_object_path).unwrap_or_else(|| "/".into());
        OwnedObjectPath::try_from(p).unwrap()
    }

    #[zbus(property)]
    pub(crate) async fn access_points(&self) -> Vec<OwnedObjectPath> {
        let n = effective_access_points(&self.state.read().await.wifi).len();
        (0..n).filter_map(|i| OwnedObjectPath::try_from(nm_ap_object_path(i)).ok()).collect()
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
        2 // INFRA
    }

    pub(crate) async fn get_access_points(&self) -> Vec<OwnedObjectPath> {
        self.access_points().await
    }

    pub(crate) async fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
        self.access_points().await
    }

    pub(crate) async fn request_scan(
        &self,
        _options: HashMap<String, ZValue<'_>>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        let reply = Network::new(&mut c).scan(network::ScanParams {}).await.map_err(dbus_error)?;
        let want = {
            let mut g = self.state.write().await;
            g.wifi.access_points = reply.access_points;
            g.last_wifi_scan_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(1);
            effective_access_points(&g.wifi).len()
        };
        for idx in 0..want {
            let p = nm_ap_object_path(idx);
            if obj.interface::<_, NmAccessPoint>(p.as_str()).await.is_err()
                && obj.at(p.as_str(), NmAccessPoint { index: idx, state: self.state.clone() }).await.unwrap_or(false)
            {
                if let Ok(op) = OwnedObjectPath::try_from(p.as_str()) {
                    let _ = NmWirelessDevice::access_point_added(&emitter, op).await;
                }
            }
        }
        let _ = self.access_points_changed(&emitter).await;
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
    pub(crate) state: SharedState,
}

impl NmAccessPoint {
    async fn entry(&self) -> Option<AccessPoint> {
        effective_access_points(&self.state.read().await.wifi).into_iter().nth(self.index)
    }

    async fn flags_triplet(&self) -> (u32, u32, u32) {
        self.entry().await.map(|a| nm_security_flags(a.security)).unwrap_or_default()
    }
}

#[interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl NmAccessPoint {
    #[zbus(property)]
    pub(crate) async fn ssid(&self) -> Vec<u8> {
        self.entry().await.map(|a| a.ssid.into_bytes()).unwrap_or_default()
    }

    #[zbus(property)]
    pub(crate) async fn strength(&self) -> u8 {
        self.entry().await.map(|a| a.strength.clamp(0, 100) as u8).unwrap_or(0)
    }

    #[zbus(property)]
    pub(crate) async fn flags(&self) -> u32 {
        self.flags_triplet().await.0
    }

    #[zbus(property)]
    pub(crate) async fn wpa_flags(&self) -> u32 {
        self.flags_triplet().await.1
    }

    #[zbus(property)]
    pub(crate) async fn rsn_flags(&self) -> u32 {
        self.flags_triplet().await.2
    }

    #[zbus(property)]
    pub(crate) async fn frequency(&self) -> u32 {
        self.entry().await.map(|a| a.frequency_mhz.max(2412) as u32).unwrap_or(2412)
    }

    #[zbus(property)]
    pub(crate) async fn hw_address(&self) -> String {
        self.entry()
            .await
            .map(|a| a.bssid)
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| "00:00:00:00:00:00".into())
    }

    #[zbus(property)]
    pub(crate) async fn mode(&self) -> u32 {
        2 // INFRA
    }

    #[zbus(property)]
    pub(crate) async fn max_bitrate(&self) -> u32 {
        866_000
    }
}

pub(crate) struct NmActiveConnection {
    pub(crate) state: SharedState,
}

#[interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl NmActiveConnection {
    #[zbus(property)]
    pub(crate) async fn connection(&self) -> OwnedObjectPath {
        let g = self.state.read().await;
        let p = active_ssid(&g.wifi)
            .and_then(|ssid| effective_saved_networks(&g.wifi).iter().position(|s| s == ssid))
            .map(nm_settings_conn_path)
            .unwrap_or_else(|| "/".into());
        OwnedObjectPath::try_from(p).unwrap()
    }

    #[zbus(property)]
    pub(crate) async fn specific_object(&self) -> OwnedObjectPath {
        let p = active_ap_index(&self.state.read().await.wifi).map(nm_ap_object_path).unwrap_or_else(|| "/".into());
        OwnedObjectPath::try_from(p).unwrap()
    }

    #[zbus(property)]
    pub(crate) async fn state(&self) -> u32 {
        if self.state.read().await.wifi.connected { 2 } else { 4 } // ACTIVATED, DEACTIVATED
    }

    #[zbus(property)]
    pub(crate) async fn id(&self) -> String {
        active_ssid(&self.state.read().await.wifi).unwrap_or_default().to_string()
    }

    #[zbus(property)]
    pub(crate) async fn uuid(&self) -> String {
        active_ssid(&self.state.read().await.wifi).map(connection_uuid).unwrap_or_default()
    }

    #[zbus(property, name = "Type")]
    pub(crate) async fn conn_type(&self) -> String {
        NM_SETTING_WIRELESS.into()
    }

    #[zbus(property)]
    pub(crate) async fn devices(&self) -> Vec<OwnedObjectPath> {
        vec![OwnedObjectPath::try_from(PATH_NM_WIFI_DEV).unwrap()]
    }

    #[zbus(signal, name = "StateChanged")]
    pub(crate) async fn active_state_changed(emitter: &SignalEmitter<'_>, state: u32, reason: u32) -> zbus::Result<()>;
}

pub(crate) struct NmSettings {
    pub(crate) state: SharedState,
}

#[interface(name = "org.freedesktop.NetworkManager.Settings")]
impl NmSettings {
    #[zbus(property)]
    pub(crate) async fn connections(&self) -> Vec<OwnedObjectPath> {
        let n = effective_saved_networks(&self.state.read().await.wifi).len();
        (0..n).filter_map(|i| OwnedObjectPath::try_from(nm_settings_conn_path(i)).ok()).collect()
    }

    pub(crate) async fn list_connections(&self) -> Vec<OwnedObjectPath> {
        self.connections().await
    }

    #[zbus(signal)]
    pub(crate) async fn new_connection(emitter: &SignalEmitter<'_>, connection: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    pub(crate) async fn connection_removed(emitter: &SignalEmitter<'_>, connection: OwnedObjectPath) -> zbus::Result<()>;
}

pub(crate) struct NmSettingsConnection {
    pub(crate) index: usize,
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

fn ov(v: impl Into<ZValue<'static>>) -> OwnedValue {
    OwnedValue::try_from(v.into()).expect("plain value")
}

#[interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl NmSettingsConnection {
    pub(crate) async fn get_settings(&self) -> HashMap<String, HashMap<String, OwnedValue>> {
        let (ssid, security) = {
            let g = self.state.read().await;
            let Some(ssid) = effective_saved_networks(&g.wifi).into_iter().nth(self.index) else {
                return HashMap::new();
            };
            // Saved networks out of range are assumed to use WPA-PSK.
            let sec = g.wifi.access_points.iter().find(|a| a.ssid == ssid).map_or(Security::WpaPsk, |a| a.security);
            (ssid, sec)
        };
        let mut out = HashMap::new();
        out.insert(
            "connection".to_string(),
            HashMap::from([
                ("id".to_string(), ov(ssid.clone())),
                ("uuid".to_string(), ov(connection_uuid(&ssid))),
                ("type".to_string(), ov(NM_SETTING_WIRELESS)),
            ]),
        );
        out.insert(
            NM_SETTING_WIRELESS.to_string(),
            HashMap::from([("ssid".to_string(), ov(ssid.into_bytes())), ("mode".to_string(), ov("infrastructure"))]),
        );
        if let Some(km) = key_mgmt(security) {
            out.insert(NM_SETTING_WIRELESS_SECURITY.to_string(), HashMap::from([("key-mgmt".to_string(), ov(km))]));
        }
        out
    }

    pub(crate) async fn delete(&self) -> zbus::fdo::Result<()> {
        let ssid = effective_saved_networks(&self.state.read().await.wifi)
            .into_iter()
            .nth(self.index)
            .ok_or_else(|| zbus::fdo::Error::UnknownObject("connection no longer exists".into()))?;
        let mut c = self.fw.connect().await.map_err(dbus_error)?;
        Network::new(&mut c).forget(network::ForgetParams { ssid }).await.map_err(dbus_error)?;
        Ok(())
    }

    pub(crate) async fn clear_secrets(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
}
