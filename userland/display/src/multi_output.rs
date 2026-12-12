//! Multi-`wl_output` USB-C 4K Desktop Mode manager for reference ARM64 phone.
//!
//! Coordinates internal OLED `DSI-1` (`1080x2412 @ 120Hz`, scale `2.25` -> `480x1072` logical)
//! and an external USB-C DisplayPort Alt-Mode monitor `DP-1` (e.g. `3840x2160 @ 60Hz`, scale `1.0`)
//! backed by Android's `Presentation` Activity on the secondary display.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputRole {
    InternalPhoneOled,
    ExternalUsbCDesktop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WlOutputDescriptor {
    pub name: String,
    pub android_display_id: i32,
    pub role: OutputRole,
    pub physical_width: u32,
    pub physical_height: u32,
    pub refresh_mhz: u32,
    pub scale: f32,
    pub cutout_top_px: u32,
    pub pos_x: i32,
    pub pos_y: i32,
    pub enabled: bool,
}

impl WlOutputDescriptor {
    /// Default internal reference ARM64 phone LTPO OLED configuration matching ADR 0009.
    pub fn pong_internal() -> Self {
        Self {
            name: "DSI-1".into(),
            android_display_id: 0,
            role: OutputRole::InternalPhoneOled,
            physical_width: 1080,
            physical_height: 2412,
            refresh_mhz: 120_000,
            scale: 2.25,
            cutout_top_px: 108,
            pos_x: 0,
            pos_y: 0,
            enabled: true,
        }
    }

    /// Standard 4K @ 60 Hz USB-C DisplayPort external monitor at 1.0x desktop scale.
    pub fn external_4k(android_display_id: i32, width: u32, height: u32, refresh_mhz: u32) -> Self {
        Self {
            name: format!("DP-{android_display_id}"),
            android_display_id,
            role: OutputRole::ExternalUsbCDesktop,
            physical_width: width,
            physical_height: height,
            refresh_mhz,
            scale: 1.0,
            cutout_top_px: 0,
            pos_x: 480, // Placed right of the phone's 480 px logical viewport
            pos_y: 0,
            enabled: true,
        }
    }

    pub fn logical_width(&self) -> u32 {
        ((self.physical_width as f32) / self.scale).round() as u32
    }

    pub fn logical_height(&self) -> u32 {
        ((self.physical_height as f32) / self.scale).round() as u32
    }

    /// Generates the exact `hyprctl keyword monitor` argument string for this output.
    pub fn hyprland_monitor_rule(&self) -> String {
        let hz = (self.refresh_mhz as f64) / 1000.0;
        format!(
            "{},{}x{}@{:.2},{}x{},{:.2}",
            self.name,
            self.physical_width,
            self.physical_height,
            hz,
            self.pos_x,
            self.pos_y,
            self.scale
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesktopModeState {
    PhoneOnly,
    ExtendedDesktop4K {
        external_output: String,
        external_display_id: i32,
    },
}

pub struct MultiOutputManager {
    outputs: BTreeMap<i32, WlOutputDescriptor>,
}

impl Default for MultiOutputManager {
    fn default() -> Self {
        Self::new_default()
    }
}

impl MultiOutputManager {
    pub fn new_default() -> Self {
        let mut outputs = BTreeMap::new();
        outputs.insert(0, WlOutputDescriptor::pong_internal());
        Self { outputs }
    }

    pub fn attach_external_display(
        &mut self,
        android_display_id: i32,
        width: u32,
        height: u32,
        refresh_mhz: u32,
    ) -> Result<WlOutputDescriptor, String> {
        if android_display_id <= 0 {
            return Err("external display_id must be > 0 (display 0 is internal OLED)".into());
        }
        if width < 640 || height < 480 || refresh_mhz < 24_000 {
            return Err("invalid external display mode".into());
        }
        let mut desc = WlOutputDescriptor::external_4k(android_display_id, width, height, refresh_mhz);
        if let Some(internal) = self.outputs.get(&0) {
            desc.pos_x = internal.logical_width() as i32;
        }
        self.outputs.insert(android_display_id, desc.clone());
        Ok(desc)
    }

    pub fn detach_external_display(&mut self, android_display_id: i32) -> Result<WlOutputDescriptor, String> {
        if android_display_id == 0 {
            return Err("cannot detach internal primary OLED display 0".into());
        }
        self.outputs
            .remove(&android_display_id)
            .ok_or_else(|| format!("unknown external display {android_display_id}"))
    }

    pub fn mode(&self) -> DesktopModeState {
        for o in self.outputs.values() {
            if o.role == OutputRole::ExternalUsbCDesktop && o.enabled {
                return DesktopModeState::ExtendedDesktop4K {
                    external_output: o.name.clone(),
                    external_display_id: o.android_display_id,
                };
            }
        }
        DesktopModeState::PhoneOnly
    }

    pub fn outputs(&self) -> Vec<&WlOutputDescriptor> {
        self.outputs.values().collect()
    }

    /// Emits ordered `hyprctl` commands to reconcile Hyprland's monitor layout on hotplug.
    pub fn hyprctl_reconcile_commands(&self) -> Vec<Vec<String>> {
        self.outputs
            .values()
            .map(|o| {
                vec![
                    "hyprctl".into(),
                    "keyword".into(),
                    "monitor".into(),
                    o.hyprland_monitor_rule(),
                ]
            })
            .collect()
    }
}
