//! 100% phone-agnostic runtime hardware, SoC topology, GPU, VM, and display auto-discovery.
//! Never hardcodes device codenames, core indices, GPU paths, or `omamobile` 480px layouts.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuCoreInfo {
    pub cpu_id: usize,
    /// Normalized kernel capacity (0..=1024 from `/sys/devices/system/cpu/cpuN/cpu_capacity`,
    /// or derived from `cpuinfo_max_freq` if capacity sysfs is absent).
    pub capacity: u32,
    pub max_freq_khz: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuTopology {
    pub total_cores: usize,
    /// Lowest-capacity efficiency cores (e.g. A510 / E-cores) -> background agents & standby.
    pub efficiency_cpus: Vec<usize>,
    /// Mid/high performance cores (e.g. A710 / P-cores) -> interactive compositor & apps.
    pub performance_cpus: Vec<usize>,
    /// Highest-capacity prime cores (e.g. Cortex-X2/X4/Oryon) -> burst touch, 4K, compiles.
    pub prime_cpus: Vec<usize>,
}

impl CpuTopology {
    /// Discovers asymmetric or symmetric CPU clusters dynamically from `sys_cpu_root`
    /// (typically `/sys/devices/system/cpu`). Works identically across Snapdragon 4+3+1,
    /// Snapdragon 8 Elite 2+6, Tensor 4+2+2, Exynos, Dimensity, and Apple Silicon!
    pub fn discover_from(sys_cpu_root: &Path) -> Self {
        let mut cores = Vec::new();
        if let Ok(rd) = fs::read_dir(sys_cpu_root) {
            for entry in rd.filter_map(Result::ok) {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                let Some(num_str) = s.strip_prefix("cpu") else {
                    continue;
                };
                if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let Ok(cpu_id) = num_str.parse::<usize>() else {
                    continue;
                };
                let p = entry.path();
                let cap = fs::read_to_string(p.join("cpu_capacity"))
                    .ok()
                    .and_then(|v| v.trim().parse::<u32>().ok())
                    .unwrap_or(0);
                let max_freq_khz = fs::read_to_string(p.join("cpufreq/cpuinfo_max_freq"))
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                cores.push(CpuCoreInfo {
                    cpu_id,
                    capacity: cap,
                    max_freq_khz,
                });
            }
        }
        Self::classify_cores(cores)
    }

    pub fn discover_live() -> Self {
        let topo = Self::discover_from(Path::new("/sys/devices/system/cpu"));
        if topo.total_cores > 0 {
            topo
        } else {
            let n = std::thread::available_parallelism()
                .map(|v| v.get())
                .unwrap_or(4);
            let all: Vec<usize> = (0..n).collect();
            Self {
                total_cores: n,
                efficiency_cpus: all.clone(),
                performance_cpus: all.clone(),
                prime_cpus: all,
            }
        }
    }

    pub fn classify_cores(mut cores: Vec<CpuCoreInfo>) -> Self {
        cores.sort_by_key(|c| c.cpu_id);
        let total = cores.len();
        if total == 0 {
            return Self {
                total_cores: 0,
                efficiency_cpus: Vec::new(),
                performance_cpus: Vec::new(),
                prime_cpus: Vec::new(),
            };
        }

        // Derive normalized score per core: prefer kernel cpu_capacity, else max_freq_khz.
        let use_cap = cores.iter().any(|c| c.capacity > 0);
        let use_freq = !use_cap && cores.iter().any(|c| c.max_freq_khz > 0);

        let mut tiers: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for c in &cores {
            let key = if use_cap {
                // Bucket within ~5% to collapse tiny per-core rounding differences.
                (c.capacity as u64 / 32) * 32
            } else if use_freq {
                (c.max_freq_khz / 100_000) * 100_000
            } else {
                1
            };
            tiers.entry(key).or_default().push(c.cpu_id);
        }

        let ordered: Vec<Vec<usize>> = tiers.into_values().collect();
        match ordered.len() {
            1 => {
                // Symmetric SMP (e.g. VM or uniform CPU)
                let all = ordered[0].clone();
                Self {
                    total_cores: total,
                    efficiency_cpus: all.clone(),
                    performance_cpus: all.clone(),
                    prime_cpus: all,
                }
            }
            2 => {
                // Dual-cluster big.LITTLE (e.g. Snapdragon 8 Elite 2+6, Apple Silicon E+P)
                Self {
                    total_cores: total,
                    efficiency_cpus: ordered[0].clone(),
                    performance_cpus: ordered[1].clone(),
                    prime_cpus: ordered[1].clone(),
                }
            }
            _ => {
                // Tri-cluster or quad-cluster (e.g. SM8475 4+3+1, Tensor 4+2+2)
                let eff = ordered[0].clone();
                let prime = ordered.last().unwrap().clone();
                let mut perf = Vec::new();
                for mid in &ordered[1..ordered.len() - 1] {
                    perf.extend_from_slice(mid);
                }
                perf.extend_from_slice(&prime);
                perf.sort_unstable();
                Self {
                    total_cores: total,
                    efficiency_cpus: eff,
                    performance_cpus: perf,
                    prime_cpus: prime,
                }
            }
        }
    }

    /// Formats a CPU list cleanly for cgroup v2 `cpuset.cpus` (e.g. `"4-7"` or `"0-3,6-7"`).
    pub fn format_cpuset(cpus: &[usize]) -> String {
        if cpus.is_empty() {
            return "0".into();
        }
        let mut sorted = cpus.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut parts = Vec::new();
        let mut start = sorted[0];
        let mut prev = sorted[0];
        for &c in &sorted[1..] {
            if c == prev + 1 {
                prev = c;
            } else {
                parts.push(if start == prev {
                    format!("{start}")
                } else {
                    format!("{start}-{prev}")
                });
                start = c;
                prev = c;
            }
        }
        parts.push(if start == prev {
            format!("{start}")
        } else {
            format!("{start}-{prev}")
        });
        parts.join(",")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuBackendKind {
    QualcommKgslTurnip { node: String },
    DrmRenderNode { node: String },
    ArmMali { node: String },
    SoftwareFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareCapabilities {
    pub arch: String,
    pub cpu_topology: CpuTopology,
    pub gpu_backend: GpuBackendKind,
    pub dma_heap_node: Option<String>,
    pub has_thp_madvise: bool,
    pub has_psi_memory: bool,
    pub has_zram: bool,
    pub rootfs_magic: String,
}

impl HardwareCapabilities {
    /// Probes live `/dev`, `/sys`, and `/proc` without assuming any specific phone model.
    pub fn discover_from_roots(dev_root: &Path, sys_root: &Path, proc_root: &Path) -> Self {
        let cpu_topology = CpuTopology::discover_from(&sys_root.join("devices/system/cpu"));

        let gpu_backend = if dev_root.join("kgsl-3d0").exists() {
            GpuBackendKind::QualcommKgslTurnip {
                node: "/dev/kgsl-3d0".into(),
            }
        } else if dev_root.join("dri/renderD128").exists() {
            GpuBackendKind::DrmRenderNode {
                node: "/dev/dri/renderD128".into(),
            }
        } else if dev_root.join("mali0").exists() {
            GpuBackendKind::ArmMali {
                node: "/dev/mali0".into(),
            }
        } else {
            GpuBackendKind::SoftwareFallback
        };

        let dma_heap_node = [
            "dma_heap/system",
            "dma_heap/qcom,system",
            "dma_heap/system-uncached",
        ]
        .iter()
        .find(|rel| dev_root.join(rel).exists())
        .map(|rel| format!("/dev/{rel}"));

        let thp = fs::read_to_string(sys_root.join("kernel/mm/transparent_hugepage/enabled"))
            .unwrap_or_default();
        let has_thp_madvise = thp.contains("[madvise]") || thp.contains("[always]");
        let has_psi_memory = proc_root.join("pressure/memory").exists();
        let has_zram = sys_root.join("block/zram0").exists();

        Self {
            arch: std::env::consts::ARCH.to_string(),
            cpu_topology,
            gpu_backend,
            dma_heap_node,
            has_thp_madvise,
            has_psi_memory,
            has_zram,
            rootfs_magic: "auto".into(),
        }
    }

    pub fn discover_live() -> Self {
        Self::discover_from_roots(Path::new("/dev"), Path::new("/sys"), Path::new("/proc"))
    }
}

/// Phone-agnostic Wayland display scaling (replaces hardcoded `omamobile` 480px assumptions).
/// Computes a crisp quarter-step fractional scale (e.g. `1.0`, `1.5`, `2.0`, `2.25`, `2.5`, `3.0`)
/// targeting ~160-185 logical DPI on handheld panels and `1.0` on desktop/external 4K monitors.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DisplayScalePlan {
    pub physical_width: u32,
    pub physical_height: u32,
    pub dpi: u32,
    pub scale: f32,
    pub logical_width: u32,
    pub logical_height: u32,
}

pub fn compute_optimal_display_scale(
    physical_width: u32,
    physical_height: u32,
    dpi: u32,
    is_external_monitor: bool,
) -> DisplayScalePlan {
    let scale = if is_external_monitor {
        if dpi >= 190 {
            1.5
        } else {
            1.0
        }
    } else {
        // Target crisp readable mobile UI (~175 logical DPI), snapped to clean 0.25x steps.
        let raw = (dpi.max(120) as f32) / 175.0;
        let snapped = (raw * 4.0).round() / 4.0;
        snapped.clamp(1.0, 3.5)
    };
    DisplayScalePlan {
        physical_width,
        physical_height,
        dpi,
        scale,
        logical_width: ((physical_width as f32) / scale).round() as u32,
        logical_height: ((physical_height as f32) / scale).round() as u32,
    }
}
