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

pub(crate) struct BluezAdapter {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}
#[interface(name = "org.bluez.Adapter1")]
impl BluezAdapter {
    #[zbus(property)]
    pub(crate) async fn powered(&self) -> bool {
        self.state.read().await.snapshot.bluetooth.powered
    }
    #[zbus(property)]
    pub(crate) async fn set_powered(&self, powered: bool) -> zbus::fdo::Result<()> {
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
    pub(crate) async fn name(&self) -> String {
        self.state.read().await.snapshot.bluetooth.name.clone()
    }
    #[zbus(property)]
    pub(crate) async fn alias(&self) -> String {
        self.state.read().await.snapshot.bluetooth.alias.clone()
    }
    #[zbus(property)]
    pub(crate) async fn address(&self) -> String {
        self.state.read().await.snapshot.bluetooth.address.clone()
    }
    #[zbus(property)]
    pub(crate) async fn discovering(&self) -> bool {
        self.state.read().await.snapshot.bluetooth.discovering
    }
}

pub(crate) struct BluezDevice {
    pub(crate) address: String,
    pub(crate) state: SharedFdoState,
}
impl BluezDevice {
    pub(crate) async fn lookup(&self) -> Option<BluetoothDeviceInfo> {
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
    pub(crate) state: SharedFdoState,
}
#[interface(name = "org.bluez.Battery1")]
impl BluezBattery {
    #[zbus(property)]
    pub(crate) async fn percentage(&self) -> u8 {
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

