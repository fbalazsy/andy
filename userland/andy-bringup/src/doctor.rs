//! Instant (< 5 ms) lightweight bringup doctor (`andy doctor`).
//!
//! Probes hardware topology, kernel 5.10+ features, runtime sockets, GPU/DMA-BUF nodes,
//! and compositor binaries so bringing up `refphone` OR any new ARM64 phone is effortless.

use andy_kernel::hardware::{GpuBackendKind, HardwareCapabilities};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckItem {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BringupDoctorReport {
    pub arch: String,
    pub cpu_cores: usize,
    pub efficiency_cpus: Vec<usize>,
    pub performance_cpus: Vec<usize>,
    pub checks: Vec<CheckItem>,
    pub ready_for_headless_bringup: bool,
    pub ready_for_hyprland_gui: bool,
}

fn find_in_path(bin: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand.display().to_string());
        }
    }
    None
}

pub fn run_bringup_doctor() -> BringupDoctorReport {
    let caps = HardwareCapabilities::discover_live();
    let mut checks = Vec::new();

    // 1. GPU & DMA-BUF heap
    let has_hw_gpu = !matches!(caps.gpu_backend, GpuBackendKind::SoftwareFallback);
    checks.push(CheckItem {
        name: "gpu_node".into(),
        ok: has_hw_gpu,
        detail: format!("{:?}", caps.gpu_backend),
    });
    checks.push(CheckItem {
        name: "dma_heap".into(),
        ok: caps.dma_heap_node.is_some(),
        detail: caps
            .dma_heap_node
            .clone()
            .unwrap_or_else(|| "not present (host/non-Android kernel)".into()),
    });

    // 2. Kernel 5.10+ bringup primitives
    checks.push(CheckItem {
        name: "cgroup_v2".into(),
        ok: Path::new("/sys/fs/cgroup/cgroup.controllers").exists(),
        detail: if Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
            "cgroup v2 active".into()
        } else {
            "cgroup v2 not mounted".into()
        },
    });
    checks.push(CheckItem {
        name: "kernel_psi".into(),
        ok: Path::new("/proc/pressure/memory").exists(),
        detail: if Path::new("/proc/pressure/memory").exists() {
            "/proc/pressure/memory available (zero-polling epoll PSI)".into()
        } else {
            "PSI unavailable".into()
        },
    });

    // 3. Android host bridge sockets (andy canonical or omandy legacy)
    let mcp = ["/run/andy/mcp.sock", "/run/omandy/mcp.sock"]
        .into_iter()
        .find(|p| Path::new(p).exists());
    checks.push(CheckItem {
        name: "agent_core_mcp_socket".into(),
        ok: mcp.is_some(),
        detail: mcp
            .map(|p| format!("live at {p}"))
            .unwrap_or_else(|| "not running yet (expected on Android host)".into()),
    });

    let wl = ["/run/andy/wayland-0", "/run/omandy/wayland-0"]
        .into_iter()
        .find(|p| Path::new(p).exists());
    checks.push(CheckItem {
        name: "nested_wayland_host".into(),
        ok: wl.is_some(),
        detail: wl
            .map(|p| format!("live at {p}"))
            .unwrap_or_else(|| "not running yet (SurfaceHost / andy-wayhost)".into()),
    });

    // 4. Essential lightweight binaries (zero Python required!)
    let mut has_dbus = false;
    let mut has_hypr = false;
    for bin in ["dbus-daemon", "Hyprland", "pipewire", "foot", "fuzzel"] {
        let found = find_in_path(bin);
        if bin == "dbus-daemon" {
            has_dbus = found.is_some();
        }
        if bin == "Hyprland" {
            has_hypr = found.is_some();
        }
        checks.push(CheckItem {
            name: format!("bin:{bin}"),
            ok: found.is_some(),
            detail: found.unwrap_or_else(|| "not installed".into()),
        });
    }

    BringupDoctorReport {
        arch: std::env::consts::ARCH.into(),
        cpu_cores: caps.cpu_topology.total_cores,
        efficiency_cpus: caps.cpu_topology.efficiency_cpus,
        performance_cpus: caps.cpu_topology.performance_cpus,
        checks,
        ready_for_headless_bringup: has_dbus,
        ready_for_hyprland_gui: has_dbus && has_hypr && has_hw_gpu,
    }
}
