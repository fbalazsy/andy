//! org.freedesktop.UPower, org.andy.Display, net.hadess.SensorProxy and
//! org.freedesktop.login1.Session backlight/torch control, backed by
//! `org.andy.{Power,Display,Sensors,Camera}`.

use super::state::*;
use crate::framework::{dbus_error, Framework};
use andy_varlink::{camera, display, power, sensors};
use std::collections::HashMap;
use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

pub(crate) fn upower_charge_state(s: &power::ChargeState) -> u32 {
    match s {
        power::ChargeState::Unknown => 0,
        power::ChargeState::Charging => 1,
        power::ChargeState::Discharging => 2,
        power::ChargeState::Empty => 3,
        power::ChargeState::FullyCharged => 4,
        power::ChargeState::PendingCharge => 5,
        power::ChargeState::PendingDischarge => 6,
    }
}

pub(crate) struct UPowerRoot {
    pub(crate) state: SharedState,
}

#[interface(name = "org.freedesktop.UPower")]
impl UPowerRoot {
    #[zbus(property)]
    pub(crate) async fn on_battery(&self) -> bool {
        !self.state.read().await.battery.plugged_in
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
    pub(crate) state: SharedState,
}

#[interface(name = "org.freedesktop.UPower.Device")]
impl UPowerDisplayDevice {
    #[zbus(property, name = "Type")]
    pub(crate) async fn device_type(&self) -> u32 {
        2
    }

    #[zbus(property)]
    pub(crate) async fn percentage(&self) -> f64 {
        self.state.read().await.battery.percentage
    }

    #[zbus(property)]
    pub(crate) async fn state(&self) -> u32 {
        upower_charge_state(&self.state.read().await.battery.state)
    }

    #[zbus(property)]
    pub(crate) async fn is_present(&self) -> bool {
        self.state.read().await.battery.present
    }

    #[zbus(property)]
    pub(crate) async fn power_supply(&self) -> bool {
        true
    }

    #[zbus(property)]
    pub(crate) async fn time_to_empty(&self) -> i64 {
        self.state.read().await.battery.time_to_empty_sec
    }

    #[zbus(property)]
    pub(crate) async fn time_to_full(&self) -> i64 {
        self.state.read().await.battery.time_to_full_sec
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

pub(crate) fn power_profile_str(profile: power::PowerProfile) -> &'static str {
    match profile {
        power::PowerProfile::PowerSaver => "power-saver",
        power::PowerProfile::Balanced => "balanced",
        power::PowerProfile::Performance => "performance",
    }
}

pub(crate) fn parse_power_profile(profile: &str) -> Option<power::PowerProfile> {
    match profile {
        "power-saver" => Some(power::PowerProfile::PowerSaver),
        "balanced" => Some(power::PowerProfile::Balanced),
        "performance" => Some(power::PowerProfile::Performance),
        _ => None,
    }
}

fn profile_entry(name: &'static str) -> HashMap<String, OwnedValue> {
    let mut entry = HashMap::new();
    entry.insert(
        "Profile".into(),
        OwnedValue::try_from(ZValue::from(name)).expect("zvariant string"),
    );
    entry.insert(
        "Driver".into(),
        OwnedValue::try_from(ZValue::from("andy")).expect("zvariant string"),
    );
    entry
}

pub(crate) struct UPowerPowerProfiles {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl UPowerPowerProfiles {
    #[zbus(property)]
    pub(crate) async fn active_profile(&self) -> String {
        if let Ok(mut conn) = self.fw.connect().await {
            if let Ok(reply) = power::Power::new(&mut conn)
                .get_profile(power::GetProfileParams {})
                .await
            {
                self.state.write().await.power_profile = reply.profile;
                return power_profile_str(reply.profile).into();
            }
        }
        power_profile_str(self.state.read().await.power_profile).into()
    }

    #[zbus(property)]
    pub(crate) async fn set_active_profile(&self, profile: String) -> zbus::fdo::Result<()> {
        let parsed = parse_power_profile(&profile).ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs(format!("unsupported power profile '{profile}'"))
        })?;
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        power::Power::new(&mut conn)
            .set_profile(power::SetProfileParams { profile: parsed })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.power_profile = parsed;
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        vec![
            profile_entry("power-saver"),
            profile_entry("balanced"),
            profile_entry("performance"),
        ]
    }

    pub(crate) async fn hold_profile(
        &self,
        profile: String,
        reason: String,
        application_id: String,
    ) -> zbus::fdo::Result<u32> {
        if parse_power_profile(&profile).is_none() {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unsupported power profile '{profile}'"
            )));
        }
        let who = if application_id.is_empty() {
            "andyd".into()
        } else {
            application_id
        };
        let why = if reason.is_empty() {
            format!("hold power profile '{profile}'")
        } else {
            format!("{profile}: {reason}")
        };
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        let reply = power::Power::new(&mut conn)
            .inhibit(power::InhibitParams { who, why })
            .await
            .map_err(dbus_error)?;
        Ok(reply.cookie as u32)
    }

    pub(crate) async fn release_profile(&self, cookie: u32) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        power::Power::new(&mut conn)
            .uninhibit(power::UninhibitParams {
                cookie: i64::from(cookie),
            })
            .await
            .map_err(dbus_error)?;
        Ok(())
    }
}

pub(crate) struct AndyDisplay {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "org.andy.Display")]
impl AndyDisplay {
    #[zbus(property)]
    pub(crate) async fn percent(&self) -> u32 {
        self.state.read().await.brightness.percent.clamp(0, 100) as u32
    }

    #[zbus(property)]
    pub(crate) async fn set_percent(&self, percent: u32) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        let reply = display::Display::new(&mut conn)
            .set_brightness(display::SetBrightnessParams {
                percent: i64::from(percent.min(100)),
            })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.brightness = reply.brightness;
        Ok(())
    }

    #[zbus(property)]
    pub(crate) async fn current(&self) -> u32 {
        self.state.read().await.brightness.current.max(0) as u32
    }

    #[zbus(property)]
    pub(crate) async fn max(&self) -> u32 {
        self.state.read().await.brightness.max.max(1) as u32
    }

    pub(crate) async fn set_brightness_percent(
        &self,
        percent: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<u32> {
        self.set_percent(percent).await?;
        let _ = self.percent_changed(&emitter).await;
        let _ = self.current_changed(&emitter).await;
        Ok(self.percent().await)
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
        let tr = match transform & 3 {
            0 => display::Transform::Normal,
            1 => display::Transform::Rotate90,
            2 => display::Transform::Rotate180,
            _ => display::Transform::Rotate270,
        };
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        display::Display::new(&mut conn)
            .set_transform(display::SetTransformParams { transform: tr })
            .await
            .map_err(dbus_error)?;
        Ok(())
    }

    #[zbus(signal)]
    pub(crate) async fn orientation_hints_changed(
        emitter: &SignalEmitter<'_>,
        hints_json: &str,
    ) -> zbus::Result<()>;
}

pub(crate) struct HadessSensorProxy {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
}

#[interface(name = "net.hadess.SensorProxy")]
impl HadessSensorProxy {
    #[zbus(property)]
    pub(crate) async fn has_accelerometer(&self) -> bool {
        self.state.read().await.readings.has_accelerometer
    }

    #[zbus(property)]
    pub(crate) async fn accelerometer_orientation(&self) -> String {
        self.state.read().await.readings.orientation.clone()
    }

    #[zbus(property)]
    pub(crate) async fn accelerometer_tilt(&self) -> String {
        self.state.read().await.readings.tilt.clone()
    }

    #[zbus(property)]
    pub(crate) async fn has_ambient_light(&self) -> bool {
        self.state.read().await.readings.has_light
    }

    #[zbus(property)]
    pub(crate) async fn light_level_unit(&self) -> String {
        "lux".into()
    }

    #[zbus(property)]
    pub(crate) async fn light_level(&self) -> f64 {
        self.state.read().await.readings.light_lux.unwrap_or(0.0)
    }

    #[zbus(property)]
    pub(crate) async fn has_proximity(&self) -> bool {
        self.state.read().await.readings.has_proximity
    }

    #[zbus(property)]
    pub(crate) async fn proximity_near(&self) -> bool {
        self.state.read().await.readings.proximity_near.unwrap_or(false)
    }

    pub(crate) async fn claim_accelerometer(&self) -> zbus::fdo::Result<()> {
        {
            let mut g = self.state.write().await;
            g.accel_claims = g.accel_claims.saturating_add(1);
            if !g.readings.claimed.contains(&sensors::Sensor::Accelerometer) {
                g.readings.claimed.push(sensors::Sensor::Accelerometer);
            }
        }
        if let Ok(mut conn) = self.fw.connect().await {
            let _ = sensors::Sensors::new(&mut conn)
                .claim(sensors::ClaimParams {
                    sensor: sensors::Sensor::Accelerometer,
                })
                .await;
        }
        Ok(())
    }

    pub(crate) async fn release_accelerometer(&self) -> zbus::fdo::Result<()> {
        let should_release = {
            let mut g = self.state.write().await;
            g.accel_claims = g.accel_claims.saturating_sub(1);
            if g.accel_claims == 0 {
                g.readings.claimed.retain(|s| *s != sensors::Sensor::Accelerometer);
                true
            } else {
                false
            }
        };
        if should_release {
            if let Ok(mut conn) = self.fw.connect().await {
                let _ = sensors::Sensors::new(&mut conn)
                    .release(sensors::ReleaseParams {
                        sensor: sensors::Sensor::Accelerometer,
                    })
                    .await;
            }
        }
        Ok(())
    }

    pub(crate) async fn claim_light(&self) -> zbus::fdo::Result<()> {
        if let Ok(mut conn) = self.fw.connect().await {
            let _ = sensors::Sensors::new(&mut conn)
                .claim(sensors::ClaimParams {
                    sensor: sensors::Sensor::Light,
                })
                .await;
        }
        Ok(())
    }

    pub(crate) async fn release_light(&self) -> zbus::fdo::Result<()> {
        if let Ok(mut conn) = self.fw.connect().await {
            let _ = sensors::Sensors::new(&mut conn)
                .release(sensors::ReleaseParams {
                    sensor: sensors::Sensor::Light,
                })
                .await;
        }
        Ok(())
    }

    pub(crate) async fn claim_proximity(&self) -> zbus::fdo::Result<()> {
        if let Ok(mut conn) = self.fw.connect().await {
            let _ = sensors::Sensors::new(&mut conn)
                .claim(sensors::ClaimParams {
                    sensor: sensors::Sensor::Proximity,
                })
                .await;
        }
        Ok(())
    }

    pub(crate) async fn release_proximity(&self) -> zbus::fdo::Result<()> {
        if let Ok(mut conn) = self.fw.connect().await {
            let _ = sensors::Sensors::new(&mut conn)
                .release(sensors::ReleaseParams {
                    sensor: sensors::Sensor::Proximity,
                })
                .await;
        }
        Ok(())
    }
}

pub(crate) struct Login1SessionBacklight {
    pub(crate) state: SharedState,
    pub(crate) fw: Framework,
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
            let mut conn = self.fw.connect().await.map_err(dbus_error)?;
            camera::Camera::new(&mut conn)
                .set_torch(camera::SetTorchParams { enabled, level: None })
                .await
                .map_err(dbus_error)?;
            self.state.write().await.torch.enabled = enabled;
            return Ok(());
        }
        if subsystem != "backlight" {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unsupported subsystem '{subsystem}'"
            )));
        }
        let max = self.state.read().await.brightness.max.max(1) as u64;
        let pct = ((u64::from(brightness).min(max) * 100) + (max / 2)) / max;
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        let reply = display::Display::new(&mut conn)
            .set_brightness(display::SetBrightnessParams { percent: pct as i64 })
            .await
            .map_err(dbus_error)?;
        self.state.write().await.brightness = reply.brightness;
        if let Ok(iface) = obj_server.interface::<_, AndyDisplay>(PATH_DISPLAY).await {
            let emitter = iface.signal_emitter();
            let d = iface.get().await;
            let _ = d.percent_changed(emitter).await;
            let _ = d.current_changed(emitter).await;
        }
        Ok(())
    }
}

pub(crate) struct Login1Manager {
    pub(crate) fw: Framework,
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl Login1Manager {
    pub(crate) async fn power_off(&self, _interactive: bool) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        power::Power::new(&mut conn)
            .power_off(power::PowerOffParams {})
            .await
            .map_err(dbus_error)?;
        Ok(())
    }

    pub(crate) async fn reboot(&self, _interactive: bool) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        power::Power::new(&mut conn)
            .reboot(power::RebootParams {})
            .await
            .map_err(dbus_error)?;
        Ok(())
    }

    pub(crate) async fn suspend(&self, _interactive: bool) -> zbus::fdo::Result<()> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        let _ = display::Display::new(&mut conn)
            .set_power_state(display::SetPowerStateParams {
                state: display::PowerState::Off,
            })
            .await;
        Ok(())
    }

    pub(crate) async fn can_power_off(&self) -> &'static str {
        "yes"
    }

    pub(crate) async fn can_reboot(&self) -> &'static str {
        "yes"
    }

    pub(crate) async fn can_suspend(&self) -> &'static str {
        "yes"
    }

    pub(crate) async fn can_hibernate(&self) -> &'static str {
        "no"
    }

    pub(crate) async fn inhibit(
        &self,
        _what: String,
        who: String,
        why: String,
        _mode: String,
    ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
        let mut conn = self.fw.connect().await.map_err(dbus_error)?;
        let reply = power::Power::new(&mut conn)
            .inhibit(power::InhibitParams { who, why })
            .await
            .map_err(dbus_error)?;
        let cookie = reply.cookie;
        let (rx, tx) = tokio::net::UnixStream::pair()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let std_tx = tx
            .into_std()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let fw = self.fw.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1];
            let _ = tokio::io::AsyncReadExt::read(&mut { rx }, &mut buf).await;
            if let Ok(mut c) = fw.connect().await {
                let _ = power::Power::new(&mut c)
                    .uninhibit(power::UninhibitParams { cookie })
                    .await;
            }
        });
        Ok(zbus::zvariant::OwnedFd::from(std::os::fd::OwnedFd::from(std_tx)))
    }
}

pub(crate) struct HadessSensorProxyCompass {
    pub(crate) fw: Framework,
}

#[interface(name = "net.hadess.SensorProxy.Compass")]
impl HadessSensorProxyCompass {
    #[zbus(property)]
    pub(crate) async fn has_compass(&self) -> bool {
        true
    }

    #[zbus(property)]
    pub(crate) async fn compass_heading(&self) -> f64 {
        0.0
    }

    pub(crate) async fn claim_compass(&self) -> zbus::fdo::Result<()> {
        if let Ok(mut conn) = self.fw.connect().await {
            let _ = sensors::Sensors::new(&mut conn)
                .claim(sensors::ClaimParams {
                    sensor: sensors::Sensor::Compass,
                })
                .await;
        }
        Ok(())
    }

    pub(crate) async fn release_compass(&self) -> zbus::fdo::Result<()> {
        if let Ok(mut conn) = self.fw.connect().await {
            let _ = sensors::Sensors::new(&mut conn)
                .release(sensors::ReleaseParams {
                    sensor: sensors::Sensor::Compass,
                })
                .await;
        }
        Ok(())
    }
}
