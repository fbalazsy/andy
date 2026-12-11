//! org.bluez.Adapter1, org.bluez.Device1, org.bluez.Battery1, backed by
//! `org.andy.Bluetooth`.

use super::state::*;
use crate::framework::{dbus_error, Framework};
use andy_varlink::bluetooth::{self, Bluetooth, Device};
use zbus::interface;
use zbus::zvariant::OwnedObjectPath;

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
    pub(crate) async fn discovering(&self) -> bool {
        self.state.read().await.bluetooth.discovering
    }

    #[zbus(property)]
    pub(crate) async fn discoverable(&self) -> bool {
        self.state.read().await.bluetooth_discoverable
    }

    #[zbus(property)]
    pub(crate) async fn set_discoverable(&self, discoverable: bool) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .set_discoverable(bluetooth::SetDiscoverableParams {
                discoverable,
                timeout_sec: None,
            })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.bluetooth_discoverable = discoverable;
        Ok(())
    }

    pub(crate) async fn start_discovery(&self) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .set_discovery(bluetooth::SetDiscoveryParams { active: true })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.bluetooth.discovering = true;
        Ok(())
    }

    pub(crate) async fn stop_discovery(&self) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .set_discovery(bluetooth::SetDiscoveryParams { active: false })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.bluetooth.discovering = false;
        Ok(())
    }

    pub(crate) async fn remove_device(&self, device: OwnedObjectPath) -> zbus::fdo::Result<()> {
        let address = bluez_device_path_to_address(device.as_str()).ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs(format!("invalid BlueZ device path: {device}"))
        })?;
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .remove_device(bluetooth::RemoveDeviceParams {
                address: address.clone(),
            })
            .await
            .map_err(dbus_error)?;
        self.state
            .write()
            .await
            .bluetooth
            .devices
            .retain(|d| !d.address.eq_ignore_ascii_case(&address));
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
}

#[interface(name = "org.bluez.Device1")]
impl BluezDevice {
    #[zbus(property)]
    pub(crate) async fn address(&self) -> String {
        self.address.clone()
    }

    #[zbus(property)]
    pub(crate) async fn name(&self) -> String {
        self.lookup()
            .await
            .map(|d| d.name)
            .unwrap_or_else(|| self.address.clone())
    }

    #[zbus(property)]
    pub(crate) async fn alias(&self) -> String {
        self.name().await
    }

    #[zbus(property)]
    pub(crate) async fn paired(&self) -> bool {
        self.lookup().await.map(|d| d.paired).unwrap_or(false)
    }

    #[zbus(property)]
    pub(crate) async fn connected(&self) -> bool {
        self.lookup().await.map(|d| d.connected).unwrap_or(false)
    }

    #[zbus(property)]
    pub(crate) async fn adapter(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(PATH_BLUEZ_ADAPTER).unwrap()
    }

    pub(crate) async fn pair(&self) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .pair(bluetooth::PairParams {
                address: self.address.clone(),
            })
            .await
            .map_err(dbus_error)?;
        Ok(())
    }

    pub(crate) async fn cancel_pairing(&self) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .cancel_pairing(bluetooth::CancelPairingParams {
                address: self.address.clone(),
            })
            .await
            .map_err(dbus_error)?;
        Ok(())
    }

    pub(crate) async fn connect(&self) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .connect(bluetooth::ConnectParams {
                address: self.address.clone(),
                profile: None,
            })
            .await
            .map_err(dbus_error)?;
        Ok(())
    }

    pub(crate) async fn disconnect(&self) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        Bluetooth::new(&mut conn)
            .disconnect(bluetooth::DisconnectParams {
                address: self.address.clone(),
                profile: None,
            })
            .await
            .map_err(dbus_error)?;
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
