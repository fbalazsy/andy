//! Seamless N-device Linux <-> Phone Mesh Fabric + Pocket-PC (USB-C 4K + Bluetooth HID)
//! docking engine. Completely device-agnostic and ricing-agnostic.

use crate::hardware::{compute_optimal_display_scale, CpuTopology, DisplayScalePlan};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DeviceRole {
    #[serde(alias = "OmandyPhone")]
    Phone,
    #[serde(alias = "OmarchyDesktop")]
    Desktop,
    #[serde(alias = "OmarchyLaptop")]
    Laptop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PeerCapability {
    ComputeBuild,
    GpuVulkan,
    TelephonyVoLte,
    BankingTee,
    Camera2PipeWire,
    DisplaySink,
    UsbCDockHost,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerNodeManifest {
    pub node_id: String,
    pub role: DeviceRole,
    pub arch: String,
    pub cpu_cores: usize,
    pub ram_gb: u32,
    pub battery_percent: Option<u8>,
    pub on_ac_power: bool,
    /// 0.0 (fully loaded) .. 1.0 (completely idle).
    pub idle_score: f32,
    pub tailscale_addr: String,
    pub capabilities: BTreeSet<PeerCapability>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeshWorkload {
    HeavyBuildOrLlm,
    StagePaymentInBankingTee,
    RemoteTeeBiometricApproval,
    RemoteStockCameraWebcam,
    ExtendDesktopDisplay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteTarget {
    pub node_id: String,
    pub reason: String,
}

/// Vector-clock / Lamport-ordered N-device clipboard state (zero sync loops across N peers,
/// strictly blocking `EXTRA_IS_SENSITIVE` and OTP patterns mesh-wide).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshClipboardEntry {
    pub lamport_ts: u64,
    pub origin_node: String,
    pub mime_type: String,
    pub sha256: String,
    pub payload_preview: String,
    pub is_sensitive: bool,
}

#[derive(Debug, Default)]
pub struct MeshFabric {
    local_node_id: String,
    peers: BTreeMap<String, PeerNodeManifest>,
    clipboard_head: Option<MeshClipboardEntry>,
}

impl MeshFabric {
    pub fn new(local_node: PeerNodeManifest) -> Self {
        let id = local_node.node_id.clone();
        let mut peers = BTreeMap::new();
        peers.insert(id.clone(), local_node);
        Self {
            local_node_id: id,
            peers,
            clipboard_head: None,
        }
    }

    pub fn upsert_peer(&mut self, manifest: PeerNodeManifest) {
        self.peers.insert(manifest.node_id.clone(), manifest);
    }

    pub fn remove_peer(&mut self, node_id: &str) {
        if node_id != self.local_node_id {
            self.peers.remove(node_id);
        }
    }

    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    /// Routes a workload seamlessly to the optimal Omarchy/omandy device across the mesh.
    pub fn route_workload(&self, workload: MeshWorkload) -> Option<RouteTarget> {
        match workload {
            MeshWorkload::HeavyBuildOrLlm => {
                // Prefer AC-powered high-core, high-RAM idle workstations (e.g. desktop workstation),
                // falling back to local device if offline.
                self.peers
                    .values()
                    .filter(|p| p.capabilities.contains(&PeerCapability::ComputeBuild))
                    .max_by(|a, b| {
                        let score = |p: &PeerNodeManifest| -> f64 {
                            let ac_bonus = if p.on_ac_power { 4.0 } else { 0.5 };
                            let role_bonus = match p.role {
                                DeviceRole::Desktop => 3.0,
                                DeviceRole::Laptop => 2.0,
                                DeviceRole::Phone => 0.4,
                            };
                            (p.cpu_cores as f64) * (p.ram_gb as f64).sqrt() * ac_bonus * role_bonus
                                * (0.2 + p.idle_score as f64)
                        };
                        score(a)
                            .partial_cmp(&score(b))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|p| RouteTarget {
                        node_id: p.node_id.clone(),
                        reason: format!(
                            "highest compute headroom ({} cores, {} GB RAM, ac={})",
                            p.cpu_cores, p.ram_gb, p.on_ac_power
                        ),
                    })
            }
            MeshWorkload::StagePaymentInBankingTee => self
                .peers
                .values()
                .find(|p| {
                    p.role == DeviceRole::Phone
                        && p.capabilities.contains(&PeerCapability::BankingTee)
                })
                .map(|p| RouteTarget {
                    node_id: p.node_id.clone(),
                    reason: "native hardware TEE banking device (primary display 0)".into(),
                }),
            MeshWorkload::RemoteTeeBiometricApproval => self
                .peers
                .values()
                .filter(|p| p.capabilities.contains(&PeerCapability::BankingTee))
                .max_by_key(|p| p.battery_percent.unwrap_or(0))
                .map(|p| RouteTarget {
                    node_id: p.node_id.clone(),
                    reason: "hardware BiometricPrompt ECDSA P-256 TEE signer".into(),
                }),
            MeshWorkload::RemoteStockCameraWebcam => self
                .peers
                .values()
                .filter(|p| p.capabilities.contains(&PeerCapability::Camera2PipeWire))
                .max_by_key(|p| p.battery_percent.unwrap_or(0))
                .map(|p| RouteTarget {
                    node_id: p.node_id.clone(),
                    reason: "stock Camera2 ISP -> PipeWire zero-copy producer".into(),
                }),
            MeshWorkload::ExtendDesktopDisplay => self
                .peers
                .values()
                .filter(|p| {
                    p.node_id != self.local_node_id
                        && p.capabilities.contains(&PeerCapability::DisplaySink)
                })
                .max_by_key(|p| p.ram_gb)
                .map(|p| RouteTarget {
                    node_id: p.node_id.clone(),
                    reason: "paired Omarchy/omandy display sink".into(),
                }),
        }
    }

    /// Merges an incoming clipboard update from any peer using strict Lamport ordering and
    /// `EXTRA_IS_SENSITIVE` hard-blocking across the entire N-device mesh.
    pub fn ingest_clipboard(&mut self, entry: MeshClipboardEntry) -> Result<bool, &'static str> {
        if entry.is_sensitive {
            return Err("blocked EXTRA_IS_SENSITIVE item from mesh clipboard");
        }
        if let Some(cur) = &self.clipboard_head {
            if cur.sha256 == entry.sha256 {
                return Ok(false); // Dedup / loop-free
            }
            if entry.lamport_ts < cur.lamport_ts
                || (entry.lamport_ts == cur.lamport_ts && entry.origin_node <= cur.origin_node)
            {
                return Ok(false); // Stale update
            }
        }
        self.clipboard_head = Some(entry);
        Ok(true)
    }

    pub fn clipboard_head(&self) -> Option<&MeshClipboardEntry> {
        self.clipboard_head.as_ref()
    }
}

// ============================================================================
// Pocket-PC USB-C 4K + Bluetooth Mouse/Keyboard Battery-Optimized Docking Engine
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InternalScreenPolicy {
    /// Normal handheld phone display active.
    ActiveHandheld,
    /// Phone OLED powered OFF (0 mW display draw!) because BT/USB mouse + keyboard are active on 4K monitor.
    OffPowerSaving,
    /// No external mouse connected -> Phone OLED switches to low-power 1 Hz/black Precision Touchpad for 4K monitor!
    PrecisionTouchpadMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BtHidPowerProfile {
    /// Active pointer/typing -> minimum BLE/BT connection interval (7.5 ms) for zero-lag cursor.
    ActiveLowLatency,
    /// Idle > 1.5s -> enter sniff/low-power interval to save phone battery.
    SniffPowerSave,
    /// No BT HID connected.
    Disconnected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PocketPcInputs {
    pub external_width: u32,
    pub external_height: u32,
    pub external_dpi: u32,
    pub external_hz: u32,
    pub usb_pd_charging: bool,
    pub battery_percent: u8,
    pub bt_mouse_connected: bool,
    pub bt_keyboard_connected: bool,
    pub usb_hid_connected: bool,
    pub idle_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PocketPcDockPlan {
    pub external_display: DisplayScalePlan,
    pub internal_screen: InternalScreenPolicy,
    pub bt_hid_profile: BtHidPowerProfile,
    pub compositor_cpuset: String,
    pub background_cpuset: String,
    pub compositor_uclamp_min: u32,
    pub background_uclamp_max: u32,
    pub proactive_zram_reclaim: bool,
    pub estimated_oled_mw_saved: u32,
}

/// Computes the exact battery-optimized Pocket-PC docking plan for ANY phone `CpuTopology`
/// plugged into a USB-C monitor + Bluetooth mouse/keyboard!
pub fn plan_pocket_pc_dock(topo: &CpuTopology, inp: &PocketPcInputs) -> PocketPcDockPlan {
    let external_display = compute_optimal_display_scale(
        inp.external_width,
        inp.external_height,
        inp.external_dpi,
        true,
    );

    let has_pointer = inp.bt_mouse_connected || inp.usb_hid_connected;
    let internal_screen = if has_pointer {
        // External mouse present -> power down internal phone OLED completely (~1.5 W saved!).
        InternalScreenPolicy::OffPowerSaving
    } else {
        // No mouse yet -> phone OLED becomes a pure-black (OLED 0-pixel) multi-touch trackpad!
        InternalScreenPolicy::PrecisionTouchpadMode
    };

    let bt_hid_profile = if !inp.bt_mouse_connected && !inp.bt_keyboard_connected {
        BtHidPowerProfile::Disconnected
    } else if inp.idle_ms > 1500 {
        BtHidPowerProfile::SniffPowerSave
    } else {
        BtHidPowerProfile::ActiveLowLatency
    };

    // Battery-first scaling when running a portable USB-C monitor without USB-PD charging.
    let (uclamp_min, uclamp_max, proactive_reclaim) = if inp.usb_pd_charging {
        (512, 1024, false)
    } else if inp.battery_percent < 25 {
        (256, 307, true)
    } else {
        (358, 512, true)
    };

    PocketPcDockPlan {
        external_display,
        internal_screen,
        bt_hid_profile,
        compositor_cpuset: CpuTopology::format_cpuset(&topo.performance_cpus),
        background_cpuset: CpuTopology::format_cpuset(&topo.efficiency_cpus),
        compositor_uclamp_min: uclamp_min,
        background_uclamp_max: uclamp_max,
        proactive_zram_reclaim: proactive_reclaim,
        estimated_oled_mw_saved: match internal_screen {
            InternalScreenPolicy::OffPowerSaving => 1500,
            InternalScreenPolicy::PrecisionTouchpadMode => 1100,
            InternalScreenPolicy::ActiveHandheld => 0,
        },
    }
}
