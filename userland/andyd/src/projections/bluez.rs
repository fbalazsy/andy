//! `org.bluez.AgentManager1`, `org.bluez.Adapter1`, `org.bluez.Device1`, and
//! `org.bluez.Battery1`, backed by `org.andy.Bluetooth`.

use super::state::*;
use crate::framework::{dbus_error, Framework};
use andy_varlink::bluetooth::{self, Bluetooth, BtProfile, Device};
use std::collections::HashMap;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{interface, DBusError};

const ADAPTER_CLASS_SMARTPHONE: u32 = 0x5a020c;
const ADAPTER_MODALIAS: &str = "usb:v1D6Bp0246d0553";
const ADAPTER_UUIDS: &[&str] = &[
    "0000110a-0000-1000-8000-00805f9b34fb", // Audio Source (A2DP)
    "0000110c-0000-1000-8000-00805f9b34fb", // A/V Remote Control Target (AVRCP)
    "0000111f-0000-1000-8000-00805f9b34fb", // Handsfree Audio Gateway (HFP)
    "00001800-0000-1000-8000-00805f9b34fb", // Generic Access
    "00001801-0000-1000-8000-00805f9b34fb", // Generic Attribute
];

#[derive(DBusError, Debug)]
#[zbus(prefix = "org.bluez.Error")]
pub(crate) enum BluezError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    NotReady(String),
    AlreadyExists(String),
    DoesNotExist(String),
    InvalidArguments(String),
    AuthenticationCanceled(String),
    AuthenticationTimeout(String),
    ConnectionAttemptFailed(String),
}

pub(crate) fn bluez_error(e: andy_varlink::Error) -> BluezError {
    match e {
        andy_varlink::Error::Call { name, parameters } => {
            let reason = parameters
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or(&name)
                .to_string();
            match name.as_str() {
                bluetooth::errors::NOT_READY => BluezError::NotReady("Resource Not Ready".into()),
                bluetooth::errors::ALREADY_PAIRED => BluezError::AlreadyExists("Already Exists".into()),
                bluetooth::errors::AUTHENTICATION_CANCELED => {
                    BluezError::AuthenticationCanceled("Authentication Canceled".into())
                }
                bluetooth::errors::AUTHENTICATION_TIMEOUT => {
                    BluezError::AuthenticationTimeout("Authentication Timeout".into())
                }
                bluetooth::errors::CONNECTION_FAILED => BluezError::ConnectionAttemptFailed(reason),
                _ => BluezError::Failed(reason),
            }
        }
        other => BluezError::Failed(other.to_string()),
    }
}

pub(crate) struct BluezAgentManager {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

impl BluezAgentManager {
    async fn set_framework_agent_active(&self, active: bool) {
        if let Ok(mut conn) = self.fw.connect().await {
            let _ = Bluetooth::new(&mut conn)
                .set_agent_active(bluetooth::SetAgentActiveParams { active })
                .await;
        }
    }
}

#[interface(name = "org.bluez.AgentManager1")]
impl BluezAgentManager {
    pub(crate) async fn register_agent(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        agent: OwnedObjectPath,
        capability: String,
    ) -> Result<(), BluezError> {
        let sender = header
            .sender()
            .map(|s| s.to_string())
            .unwrap_or_default();
        self.state.write().await.bluetooth_agent = Some(BluezAgentRecord {
            sender,
            path: agent.to_string(),
            capability,
        });
        self.set_framework_agent_active(true).await;
        Ok(())
    }

    pub(crate) async fn unregister_agent(
        &self,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        agent: OwnedObjectPath,
    ) -> Result<(), BluezError> {
        let path_str = agent.as_str();
        let removed = {
            let mut g = self.state.write().await;
            let matches = g
                .bluetooth_agent
                .as_ref()
                .map(|a| a.path == path_str)
                .unwrap_or(false);
            if matches {
                g.bluetooth_agent = None;
                g.bluetooth_pairable = false;
                true
            } else {
                false
            }
        };
        if !removed {
            return Err(BluezError::DoesNotExist(format!("agent not registered: {agent}")));
        }
        if let Ok(iface) = obj.interface::<_, BluezAdapter>(PATH_BLUEZ_ADAPTER).await {
            let _ = iface.get().await.pairable_changed(iface.signal_emitter()).await;
        }
        self.set_framework_agent_active(false).await;
        Ok(())
    }

    pub(crate) async fn request_default_agent(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        agent: OwnedObjectPath,
    ) -> Result<(), BluezError> {
        let sender = header
            .sender()
            .map(|s| s.to_string())
            .unwrap_or_default();
        let path_str = agent.to_string();
        {
            let mut g = self.state.write().await;
            match g.bluetooth_agent.as_mut() {
                Some(rec) => {
                    rec.sender = sender;
                    rec.path = path_str;
                }
                None => {
                    g.bluetooth_agent = Some(BluezAgentRecord {
                        sender,
                        path: path_str,
                        capability: "KeyboardDisplay".into(),
                    });
                }
            }
        }
        self.set_framework_agent_active(true).await;
        Ok(())
    }
}

pub(crate) struct BluezAdapter {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "org.bluez.Adapter1")]
impl BluezAdapter {
    #[zbus(property)]
    pub(crate) async fn powered(&self) -> bool {
        self.state.read().await.bluetooth.powered
    }

    #[zbus(property)]
    pub(crate) async fn set_powered(&self, powered: bool) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .set_powered(bluetooth::SetPoweredParams { powered })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.bluetooth.powered = powered;
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn name(&self) -> String {
        self.state.read().await.bluetooth.name.clone()
    }

    #[zbus(property)]
    pub(crate) async fn alias(&self) -> String {
        self.state.read().await.bluetooth.name.clone()
    }

    #[zbus(property)]
    pub(crate) async fn set_alias(&self, alias: String) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .set_alias(bluetooth::SetAliasParams { alias: alias.clone() })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.bluetooth.name = alias;
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn address(&self) -> String {
        self.state.read().await.bluetooth.address.clone()
    }

    #[zbus(property)]
    pub(crate) async fn address_type(&self) -> String {
        "public".into()
    }

    #[zbus(property)]
    pub(crate) async fn class(&self) -> u32 {
        ADAPTER_CLASS_SMARTPHONE
    }

    #[zbus(property)]
    pub(crate) async fn modalias(&self) -> String {
        ADAPTER_MODALIAS.into()
    }

    #[zbus(property)]
    pub(crate) async fn roles(&self) -> Vec<String> {
        vec!["central".into(), "peripheral".into()]
    }

    #[zbus(property, name = "UUIDs")]
    pub(crate) async fn uuids(&self) -> Vec<String> {
        ADAPTER_UUIDS.iter().map(|s| (*s).to_string()).collect()
    }

    #[zbus(property)]
    pub(crate) async fn discovering(&self) -> bool {
        self.state.read().await.bluetooth.discovering
    }

    #[zbus(property)]
    pub(crate) async fn discoverable(&self) -> bool {
        let g = self.state.read().await;
        g.bluetooth.discoverable.unwrap_or(g.bluetooth_discoverable)
    }

    #[zbus(property)]
    pub(crate) async fn set_discoverable(&self, discoverable: bool) -> zbus::fdo::Result<()> {
        let timeout_sec = if discoverable {
            self.state
                .read()
                .await
                .bluetooth_discoverable_timeout
                .map(i64::from)
        } else {
            None
        };
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .set_discoverable(bluetooth::SetDiscoverableParams {
                discoverable,
                timeout_sec,
            })
            .await
            .map_err(dbus_error)?;
        let mut g = self.state.write().await;
        g.bluetooth_discoverable = discoverable;
        g.bluetooth.discoverable = Some(discoverable);
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn discoverable_timeout(&self) -> u32 {
        self.state
            .read()
            .await
            .bluetooth_discoverable_timeout
            .unwrap_or(180)
    }

    #[zbus(property)]
    pub(crate) async fn set_discoverable_timeout(&self, timeout: u32) -> zbus::fdo::Result<()> {
        self.state.write().await.bluetooth_discoverable_timeout = Some(timeout);
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn pairable(&self) -> bool {
        self.state.read().await.bluetooth_pairable
    }

    #[zbus(property)]
    pub(crate) async fn set_pairable(&self, pairable: bool) -> zbus::fdo::Result<()> {
        self.state.write().await.bluetooth_pairable = pairable;
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn pairable_timeout(&self) -> u32 {
        self.state.read().await.bluetooth_pairable_timeout
    }

    #[zbus(property)]
    pub(crate) async fn set_pairable_timeout(&self, timeout: u32) -> zbus::fdo::Result<()> {
        self.state.write().await.bluetooth_pairable_timeout = timeout;
        Ok(())
    }

    pub(crate) async fn start_discovery(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> Result<(), BluezError> {
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .set_discovery(bluetooth::SetDiscoveryParams { active: true })
            .await
            .map_err(bluez_error)?;
        self.state.write().await.bluetooth.discovering = true;
        let _ = self.discovering_changed(&em).await;
        Ok(())
    }

    pub(crate) async fn stop_discovery(
        &self,
        #[zbus(signal_emitter)] em: SignalEmitter<'_>,
    ) -> Result<(), BluezError> {
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .set_discovery(bluetooth::SetDiscoveryParams { active: false })
            .await
            .map_err(bluez_error)?;
        self.state.write().await.bluetooth.discovering = false;
        let _ = self.discovering_changed(&em).await;
        Ok(())
    }

    pub(crate) async fn set_discovery_filter(
        &self,
        _properties: HashMap<String, OwnedValue>,
    ) -> Result<(), BluezError> {
        Ok(())
    }

    pub(crate) async fn get_discovery_filters(&self) -> Vec<String> {
        vec![
            "UUIDs".into(),
            "RSSI".into(),
            "Pathloss".into(),
            "Transport".into(),
            "DuplicateData".into(),
            "Discoverable".into(),
            "Pattern".into(),
        ]
    }

    pub(crate) async fn remove_device(
        &self,
        #[zbus(object_server)] obj: &zbus::ObjectServer,
        device: OwnedObjectPath,
    ) -> Result<(), BluezError> {
        let address = bluez_device_path_to_address(device.as_str()).ok_or_else(|| {
            BluezError::InvalidArguments(format!("invalid BlueZ device path: {device}"))
        })?;
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .remove_device(bluetooth::RemoveDeviceParams {
                address: address.clone(),
            })
            .await
            .map_err(bluez_error)?;
        {
            let mut g = self.state.write().await;
            g.bluetooth
                .devices
                .retain(|d| !d.address.eq_ignore_ascii_case(&address));
            g.bluetooth_trusted.remove(&address);
            g.bluetooth_blocked.remove(&address);
        }
        let _ = obj.remove::<BluezDevice, _>(device.as_str()).await;
        let _ = obj.remove::<BluezBattery, _>(device.as_str()).await;
        Ok(())
    }
}

pub(crate) struct BluezDevice {
    pub(crate) address: String,
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

impl BluezDevice {
    pub(crate) async fn lookup(&self) -> Option<Device> {
        self.state
            .read()
            .await
            .bluetooth
            .devices
            .iter()
            .find(|d| d.address.eq_ignore_ascii_case(&self.address))
            .cloned()
    }

    fn normalized_addr(&self) -> String {
        self.address.to_ascii_uppercase()
    }
}

#[interface(name = "org.bluez.Device1")]
impl BluezDevice {
    #[zbus(property)]
    pub(crate) async fn address(&self) -> String {
        self.address.clone()
    }

    #[zbus(property)]
    pub(crate) async fn address_type(&self) -> String {
        "public".into()
    }

    #[zbus(property)]
    pub(crate) async fn name(&self) -> zbus::fdo::Result<String> {
        match self.lookup().await.map(|d| d.name) {
            Some(n) if !n.trim().is_empty() => Ok(n),
            _ => Err(zbus::fdo::Error::UnknownProperty("Name".into())),
        }
    }

    #[zbus(property)]
    pub(crate) async fn alias(&self) -> String {
        if let Some(d) = self.lookup().await {
            if let Some(alias) = d.alias {
                if !alias.trim().is_empty() {
                    return alias;
                }
            }
            if !d.name.trim().is_empty() {
                return d.name;
            }
        }
        self.address.replace(':', "-")
    }

    #[zbus(property)]
    pub(crate) async fn set_alias(&self, alias: String) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .set_device_alias(bluetooth::SetDeviceAliasParams {
                address: self.address.clone(),
                alias: alias.clone(),
            })
            .await
            .map_err(dbus_error)?;
        let mut g = self.state.write().await;
        if let Some(dev) = g
            .bluetooth
            .devices
            .iter_mut()
            .find(|d| d.address.eq_ignore_ascii_case(&self.address))
        {
            dev.alias = Some(alias);
        }
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn paired(&self) -> bool {
        self.lookup().await.map(|d| d.paired).unwrap_or(false)
    }

    #[zbus(property)]
    pub(crate) async fn bonded(&self) -> bool {
        self.lookup().await.map(|d| d.paired).unwrap_or(false)
    }

    #[zbus(property)]
    pub(crate) async fn connected(&self) -> bool {
        self.lookup().await.map(|d| d.connected).unwrap_or(false)
    }

    #[zbus(property)]
    pub(crate) async fn trusted(&self) -> bool {
        let g = self.state.read().await;
        if let Some(&v) = g.bluetooth_trusted.get(&self.normalized_addr()) {
            return v;
        }
        g.bluetooth
            .devices
            .iter()
            .find(|d| d.address.eq_ignore_ascii_case(&self.address))
            .map(|d| d.paired)
            .unwrap_or(false)
    }

    #[zbus(property)]
    pub(crate) async fn set_trusted(&self, trusted: bool) -> zbus::fdo::Result<()> {
        self.state
            .write()
            .await
            .bluetooth_trusted
            .insert(self.normalized_addr(), trusted);
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn blocked(&self) -> bool {
        self.state
            .read()
            .await
            .bluetooth_blocked
            .get(&self.normalized_addr())
            .copied()
            .unwrap_or(false)
    }

    #[zbus(property)]
    pub(crate) async fn set_blocked(&self, blocked: bool) -> zbus::fdo::Result<()> {
        self.state
            .write()
            .await
            .bluetooth_blocked
            .insert(self.normalized_addr(), blocked);
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn wake_allowed(&self) -> bool {
        false
    }

    #[zbus(property)]
    pub(crate) async fn set_wake_allowed(&self, _allowed: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn legacy_pairing(&self) -> bool {
        false
    }

    #[zbus(property)]
    pub(crate) async fn services_resolved(&self) -> bool {
        self.lookup()
            .await
            .map(|d| d.paired || d.connected)
            .unwrap_or(false)
    }

    #[zbus(property)]
    pub(crate) async fn adapter(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(PATH_BLUEZ_ADAPTER).unwrap()
    }

    #[zbus(property, name = "RSSI")]
    pub(crate) async fn rssi(&self) -> zbus::fdo::Result<i16> {
        match self.lookup().await.and_then(|d| d.rssi) {
            Some(r) => Ok(r.clamp(i16::MIN as i64, i16::MAX as i64) as i16),
            None => Err(zbus::fdo::Error::UnknownProperty("RSSI".into())),
        }
    }

    #[zbus(property)]
    pub(crate) async fn class(&self) -> zbus::fdo::Result<u32> {
        match self.lookup().await.and_then(|d| d.device_class) {
            Some(c) if c > 0 => Ok(c as u32),
            _ => Err(zbus::fdo::Error::UnknownProperty("Class".into())),
        }
    }

    #[zbus(property)]
    pub(crate) async fn appearance(&self) -> zbus::fdo::Result<u16> {
        match self.lookup().await.and_then(|d| d.appearance) {
            Some(a) if a > 0 => Ok(a as u16),
            _ => Err(zbus::fdo::Error::UnknownProperty("Appearance".into())),
        }
    }

    #[zbus(property)]
    pub(crate) async fn icon(&self) -> zbus::fdo::Result<String> {
        match self.lookup().await.and_then(|d| bluez_icon_for_device(&d)) {
            Some(icon) => Ok(icon.into()),
            None => Err(zbus::fdo::Error::UnknownProperty("Icon".into())),
        }
    }

    #[zbus(property, name = "UUIDs")]
    pub(crate) async fn uuids(&self) -> Vec<String> {
        self.lookup()
            .await
            .and_then(|d| d.uuids)
            .unwrap_or_default()
    }

    pub(crate) async fn pair(&self) -> Result<(), BluezError> {
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .pair(bluetooth::PairParams {
                address: self.address.clone(),
            })
            .await
            .map_err(bluez_error)?;
        Ok(())
    }

    pub(crate) async fn cancel_pairing(&self) -> Result<(), BluezError> {
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .cancel_pairing(bluetooth::CancelPairingParams {
                address: self.address.clone(),
            })
            .await
            .map_err(bluez_error)?;
        Ok(())
    }

    pub(crate) async fn connect(&self) -> Result<(), BluezError> {
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .connect(bluetooth::ConnectParams {
                address: self.address.clone(),
                profile: None,
            })
            .await
            .map_err(bluez_error)?;
        Ok(())
    }

    pub(crate) async fn disconnect(&self) -> Result<(), BluezError> {
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .disconnect(bluetooth::DisconnectParams {
                address: self.address.clone(),
                profile: None,
            })
            .await
            .map_err(bluez_error)?;
        Ok(())
    }

    pub(crate) async fn connect_profile(&self, uuid: String) -> Result<(), BluezError> {
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .connect(bluetooth::ConnectParams {
                address: self.address.clone(),
                profile: bt_profile_from_uuid(&uuid),
            })
            .await
            .map_err(bluez_error)?;
        Ok(())
    }

    pub(crate) async fn disconnect_profile(&self, uuid: String) -> Result<(), BluezError> {
        let mut conn = self.fw.connect().await.map_err(bluez_error)?;
        Bluetooth::new(&mut conn)
            .disconnect(bluetooth::DisconnectParams {
                address: self.address.clone(),
                profile: bt_profile_from_uuid(&uuid),
            })
            .await
            .map_err(bluez_error)?;
        Ok(())
    }
}

pub(crate) struct BluezBattery {
    pub(crate) address: String,
    pub(crate) state: SharedState,
}

#[interface(name = "org.bluez.Battery1")]
impl BluezBattery {
    #[zbus(property)]
    pub(crate) async fn percentage(&self) -> u8 {
        self.state
            .read()
            .await
            .bluetooth
            .devices
            .iter()
            .find(|d| d.address.eq_ignore_ascii_case(&self.address))
            .and_then(|d| d.battery_percent)
            .map(|p| p.clamp(0, 100) as u8)
            .unwrap_or(0)
    }
}

pub(crate) fn bluez_icon_for_device(d: &Device) -> Option<&'static str> {
    if let Some(app) = d.appearance.filter(|&a| a > 0) {
        let category = (app >> 6) & 0x3ff;
        let sub = app & 0x3f;
        match category {
            1 => return Some("phone"),
            2 => return Some("computer"),
            3 => return Some("watch"),
            15 => match sub {
                1 => return Some("input-keyboard"),
                2 => return Some("input-mouse"),
                3 | 4 => return Some("input-gaming"),
                _ => {}
            },
            33 => return Some("audio-card"),
            37 => return Some("audio-headphones"),
            _ => {}
        }
    }
    if let Some(cls) = d.device_class.filter(|&c| c > 0) {
        let major = (cls >> 8) & 0x1f;
        let minor = (cls >> 2) & 0x3f;
        return match major {
            1 => Some("computer"),
            2 => Some("phone"),
            4 => match minor {
                1 | 2 => Some("audio-headset"),
                6 => Some("audio-headphones"),
                _ => Some("audio-card"),
            },
            5 => {
                let peripheral = (cls >> 6) & 0x3;
                let kind = minor & 0x0f;
                if kind == 1 || kind == 2 {
                    Some("input-gaming")
                } else if peripheral == 1 || peripheral == 3 {
                    Some("input-keyboard")
                } else if peripheral == 2 {
                    Some("input-mouse")
                } else {
                    None
                }
            }
            7 if minor == 1 => Some("watch"),
            _ => None,
        };
    }
    None
}

pub(crate) fn bt_profile_from_uuid(uuid: &str) -> Option<BtProfile> {
    let lower = uuid.trim().to_ascii_lowercase();
    if lower.starts_with("0000110a") || lower.starts_with("0000110b") || lower.starts_with("0000110d") {
        Some(BtProfile::A2dp)
    } else if lower.starts_with("0000111e") || lower.starts_with("0000111f") || lower.starts_with("00001108") {
        Some(BtProfile::Hfp)
    } else if lower.starts_with("00001124") || lower.starts_with("00001812") {
        Some(BtProfile::Hid)
    } else if lower.starts_with("00001115") || lower.starts_with("00001116") || lower.starts_with("00001117") {
        Some(BtProfile::Pan)
    } else if lower.starts_with("0000184e") || lower.starts_with("00001853") {
        Some(BtProfile::LeAudio)
    } else {
        None
    }
}

pub(crate) fn bluez_device_object_path(address: &str) -> Option<String> {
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

pub(crate) fn bluez_device_path_to_address(path: &str) -> Option<String> {
    let prefix = format!("{PATH_BLUEZ_ADAPTER}/dev_");
    let tail = path.strip_prefix(&prefix)?;
    let parts: Vec<&str> = tail.split('_').collect();
    if parts.len() != 6
        || parts
            .iter()
            .any(|p| p.len() != 2 || !p.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return None;
    }
    Some(parts.join(":").to_ascii_uppercase())
}
