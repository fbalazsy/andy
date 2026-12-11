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

pub(crate) struct UPowerRoot {
    pub(crate) state: SharedFdoState,
}
#[interface(name = "org.freedesktop.UPower")]
impl UPowerRoot {
    #[zbus(property)]
    pub(crate) async fn on_battery(&self) -> bool {
        self.state.read().await.snapshot.battery.on_battery
    }
    #[zbus(property)]
    pub(crate) async fn daemon_version(&self) -> String {
        "0.99.20-andy".into()
    }
    pub(crate) async fn get_display_device(&self) -> zbus::fdo::Result<OwnedObjectPath> {
        OwnedObjectPath::try_from(PATH_UPOWER_DISPLAY)
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }
    pub(crate) async fn enumerate_devices(&self) -> zbus::fdo::Result<Vec<OwnedObjectPath>> {
        Ok(vec![self.get_display_device().await?])
    }
}

pub(crate) struct UPowerDisplayDevice {
    pub(crate) state: SharedFdoState,
}
#[interface(name = "org.freedesktop.UPower.Device")]
impl UPowerDisplayDevice {
    #[zbus(property, name = "Type")]
    pub(crate) async fn device_type(&self) -> u32 {
        2
    }
    #[zbus(property)]
    pub(crate) async fn percentage(&self) -> f64 {
        self.state.read().await.snapshot.battery.percentage
    }
    #[zbus(property)]
    pub(crate) async fn state(&self) -> u32 {
        self.state.read().await.snapshot.battery.state
    }
    #[zbus(property)]
    pub(crate) async fn is_present(&self) -> bool {
        self.state.read().await.snapshot.battery.is_present
    }
    #[zbus(property)]
    pub(crate) async fn power_supply(&self) -> bool {
        self.state.read().await.snapshot.battery.power_supply
    }
    #[zbus(property)]
    pub(crate) async fn time_to_empty(&self) -> i64 {
        self.state.read().await.snapshot.battery.time_to_empty
    }
    #[zbus(property)]
    pub(crate) async fn time_to_full(&self) -> i64 {
        self.state.read().await.snapshot.battery.time_to_full
    }
    #[zbus(property)]
    pub(crate) async fn native_path(&self) -> String {
        "andy-battery".into()
    }
    #[zbus(property)]
    pub(crate) async fn model(&self) -> String {
        "Andy Host Battery".into()
    }
}

pub(crate) struct AndyDisplay {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}
#[interface(name = "org.andy.Display")]
impl AndyDisplay {
    #[zbus(property)]
    pub(crate) async fn percent(&self) -> u32 {
        self.state.read().await.snapshot.brightness.percent
    }
    #[zbus(property)]
    pub(crate) async fn set_percent(&self, percent: u32) -> zbus::fdo::Result<()> {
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
    pub(crate) async fn current(&self) -> u32 {
        self.state.read().await.snapshot.brightness.current
    }
    #[zbus(property)]
    pub(crate) async fn max(&self) -> u32 {
        self.state.read().await.snapshot.brightness.max
    }
    pub(crate) async fn set_brightness_percent(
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
    pub(crate) async fn app_orientation_hints(&self) -> String {
        let g = self.state.read().await;
        serde_json::to_string(&g.app_orientation_hints).unwrap_or_else(|_| "{}".into())
    }

    pub(crate) async fn get_app_orientation_hint(&self, app_id: String) -> String {
        self.state
            .read()
            .await
            .app_orientation_hints
            .get(&app_id)
            .cloned()
            .unwrap_or_else(|| "auto".into())
    }

    pub(crate) async fn set_app_orientation_hint(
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

    pub(crate) async fn clear_app_orientation_hint(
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

    pub(crate) async fn set_display_transform(&self, transform: u32) -> zbus::fdo::Result<()> {
        let tr = transform & 3;
        let _ = self
            .mcp
            .call_tool("phone.display.set_transform", json!({ "transform": tr }))
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        Ok(())
    }

    #[zbus(signal)]
    pub(crate) async fn orientation_hints_changed(
        emitter: &SignalEmitter<'_>,
        hints_json: &str,
    ) -> zbus::Result<()>;
}

pub(crate) struct HadessSensorProxy {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}
#[interface(name = "net.hadess.SensorProxy")]
impl HadessSensorProxy {
    #[zbus(property)]
    pub(crate) async fn has_accelerometer(&self) -> bool {
        self.state.read().await.snapshot.sensor.has_accelerometer
    }
    #[zbus(property)]
    pub(crate) async fn accelerometer_orientation(&self) -> String {
        self.state.read().await.snapshot.sensor.orientation.clone()
    }
    #[zbus(property)]
    pub(crate) async fn accelerometer_tilt(&self) -> String {
        self.state.read().await.snapshot.sensor.tilt.clone()
    }
    #[zbus(property)]
    pub(crate) async fn has_ambient_light(&self) -> bool {
        false
    }
    #[zbus(property)]
    pub(crate) async fn light_level_unit(&self) -> String {
        "lux".into()
    }
    #[zbus(property)]
    pub(crate) async fn light_level(&self) -> f64 {
        0.0
    }
    #[zbus(property)]
    pub(crate) async fn has_proximity(&self) -> bool {
        false
    }
    #[zbus(property)]
    pub(crate) async fn proximity_near(&self) -> bool {
        false
    }
    pub(crate) async fn claim_accelerometer(&self) -> zbus::fdo::Result<()> {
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
    pub(crate) async fn release_accelerometer(&self) -> zbus::fdo::Result<()> {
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
    pub(crate) async fn claim_light(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
    pub(crate) async fn release_light(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
    pub(crate) async fn claim_proximity(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
    pub(crate) async fn release_proximity(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

pub(crate) struct Login1SessionBacklight {
    pub(crate) state: SharedFdoState,
    pub(crate) mcp: McpCaller,
}
#[interface(name = "org.freedesktop.login1.Session")]
impl Login1SessionBacklight {
    pub(crate) async fn set_brightness(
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

