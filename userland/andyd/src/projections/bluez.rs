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
    pub(crate) async fn address(&self) -> String {
        self.state.read().await.bluetooth.address.clone()
    }

    #[zbus(property)]
    pub(crate) async fn discovering(&self) -> bool {
        self.state.read().await.bluetooth.discovering
    }
}

pub(crate) struct BluezDevice {
    pub(crate) address: String,
    pub(crate) state: SharedState,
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
