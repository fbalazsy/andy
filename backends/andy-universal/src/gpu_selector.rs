//! Universal phone-agnostic GPU & execution-mode auto-discovery for `andy`.
//!
//! Resolves the exact Vulkan/EGL/Wayland environment across all 4 Android device classes:
//! 1. **AVF / pKVM Guest (`VirtioGpuDrm`)**: `/dev/dri/renderD128` (`virtio-gpu` Venus/DRM).
//! 2. **Qualcomm Snapdragon (`QualcommKgslTurnip`)**: `/dev/kgsl-3d0` + Mesa Turnip (`freedreno`).
//! 3. **Closed ARM Mali / PowerVR / Xclipse (`ClosedGpuVenusProxy`)**: `/dev/mali0` (or any closed
//!    Android GPU without `/dev/dri/renderD128` or `/dev/kgsl-3d0`) forwarded from Android Bionic
//!    `libvulkan.so` through `andy-venus venus-gate` (`/run/andy/venus.sock`) into unmodified
//!    upstream Mesa `libvulkan_virtio.so` (`VN_DEBUG=vtest`, `GALLIUM_DRIVER=zink`).
//! 4. **CPU NEON Fallback (`CpuLlvmPipeFallback`)**: only when no GPU or Venus socket is present.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionBackend {
    /// GKI `5.10`+ persistent shared `CLONE_NEWNS` container (`andy-supervisor`).
    ContainerCloneNewns,
    /// Android 16/17 AVF / pKVM Linux VM (`virtio-gpu` + `AF_VSOCK` bridge).
    AvfPkvmVm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub enum UniversalGpuTier {
    /// Standard Linux DRM render node (AVF/pKVM `virtio-gpu` Venus or mainline DRM SoC).
    VirtioGpuDrm {
        render_node: String,
    },
    /// Qualcomm Snapdragon Adreno 6xx/7xx/8xx on stock GKI kernel via Mesa Turnip KGSL.
    QualcommKgslTurnip {
        kgsl_node: String,
        dma_heap: Option<String>,
        vulkan_icd: String,
    },
    /// Closed Android GPU (`/dev/mali0`, PowerVR, Xclipse) accelerated via host `virglrenderer --venus`
    /// over `SO_PEERCRED`-guarded `/run/andy/venus.sock` + upstream Mesa `libvulkan_virtio.so`.
    ClosedGpuVenusProxy {
        host_gpu_node: String,
        venus_socket: String,
        dma_heap: Option<String>,
        vulkan_icd: String,
    },
    /// Multi-threaded ARM64 NEON `llvmpipe` software rasterizer when no hardware Vulkan path exists.
    CpuLlvmPipeFallback {
        threads: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniversalBackendPlan {
    pub execution_backend: ExecutionBackend,
    pub gpu_tier: UniversalGpuTier,
    pub host_has_kvm: bool,
    pub guest_has_vsock: bool,
    pub requires_kgsl_egl_shim: bool,
}

#[derive(Debug, Clone)]
pub struct ProbePaths<'a> {
    pub dev_root: &'a Path,
    pub run_andy_dir: &'a Path,
    pub usr_root: &'a Path,
    pub prefer_avf_on_host: bool,
}

impl UniversalBackendPlan {
    /// Probes live filesystem roots without hardcoding any phone model or WM/DE.
    pub fn discover(paths: &ProbePaths<'_>) -> Self {
        let dev = paths.dev_root;
        let run = paths.run_andy_dir;
        let usr = paths.usr_root;

        let host_has_kvm = dev.join("kvm").exists();
        let guest_has_vsock = dev.join("vsock").exists();
        let has_render_d128 = dev.join("dri/renderD128").exists();
        let has_kgsl = dev.join("kgsl-3d0").exists();
        let venus_sock = run.join("venus.sock");

        let closed_gpu_node = ["mali0", "pvr_sync", "galcore", "nvhost-gpu"]
            .iter()
            .find(|n| dev.join(n).exists())
            .map(|n| format!("/dev/{n}"));

        let dma_heap = [
            "dma_heap/system",
            "dma_heap/qcom,system",
            "dma_heap/system-uncached",
        ]
        .iter()
        .find(|n| dev.join(n).exists())
        .map(|n| format!("/dev/{n}"));

        let virtio_icd = [
            "share/vulkan/icd.d/virtio_icd.aarch64.json",
            "share/vulkan/icd.d/virtio_icd.json",
        ]
        .iter()
        .find(|rel| usr.join(rel).exists())
        .map(|rel| format!("/usr/{rel}"))
        .unwrap_or_else(|| "/usr/share/vulkan/icd.d/virtio_icd.json".to_string());

        let freedreno_icd = [
            "share/vulkan/icd.d/freedreno_icd.aarch64.json",
            "share/vulkan/icd.d/freedreno_icd.json",
        ]
        .iter()
        .find(|rel| usr.join(rel).exists())
        .map(|rel| format!("/usr/{rel}"))
        .unwrap_or_else(|| "/usr/share/vulkan/icd.d/freedreno_icd.json".to_string());

        let execution_backend = if (has_render_d128 && guest_has_vsock && !has_kgsl)
            || (paths.prefer_avf_on_host && host_has_kvm)
        {
            ExecutionBackend::AvfPkvmVm
        } else {
            ExecutionBackend::ContainerCloneNewns
        };

        let (gpu_tier, requires_kgsl_egl_shim) = if has_render_d128 {
            (
                UniversalGpuTier::VirtioGpuDrm {
                    render_node: "/dev/dri/renderD128".into(),
                },
                false,
            )
        } else if has_kgsl {
            (
                UniversalGpuTier::QualcommKgslTurnip {
                    kgsl_node: "/dev/kgsl-3d0".into(),
                    dma_heap,
                    vulkan_icd: freedreno_icd,
                },
                true,
            )
        } else if closed_gpu_node.is_some() || venus_sock.exists() {
            (
                UniversalGpuTier::ClosedGpuVenusProxy {
                    host_gpu_node: closed_gpu_node.unwrap_or_else(|| "host-vulkan".into()),
                    venus_socket: "/run/andy/venus.sock".into(),
                    dma_heap,
                    vulkan_icd: virtio_icd,
                },
                // Surfaceless Zink + CDMABufHeapAllocator shim enables nested Wayland compositors
                // (Hyprland / wlroots) without /dev/dri/renderD128 on Mali phones identically to KGSL!
                true,
            )
        } else {
            let threads = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 6))
                .unwrap_or(4);
            (UniversalGpuTier::CpuLlvmPipeFallback { threads }, false)
        };

        Self {
            execution_backend,
            gpu_tier,
            host_has_kvm,
            guest_has_vsock,
            requires_kgsl_egl_shim,
        }
    }

    pub fn discover_live() -> Self {
        Self::discover(&ProbePaths {
            dev_root: Path::new("/dev"),
            run_andy_dir: Path::new("/run/andy"),
            usr_root: Path::new("/usr"),
            prefer_avf_on_host: false,
        })
    }

    /// Emits POSIX `export KEY="VALUE"` lines ready to be sourced by `/system_ext/bin/andy-session`.
    pub fn emit_shell_env(&self) -> String {
        let mut lines = Vec::new();
        match &self.gpu_tier {
            UniversalGpuTier::VirtioGpuDrm { render_node } => {
                lines.push("export ANDY_GPU_TIER=\"virtio_gpu_drm\"".to_string());
                lines.push(format!("export ANDY_DRM_RENDER_NODE=\"{render_node}\""));
                lines.push("export GSK_RENDERER=\"${ANDY_GSK_RENDERER:-vulkan}\"".to_string());
                lines.push("export QSG_RHI_BACKEND=\"${ANDY_QSG_RHI_BACKEND:-vulkan}\"".to_string());
            }
            UniversalGpuTier::QualcommKgslTurnip {
                dma_heap,
                vulkan_icd,
                ..
            } => {
                lines.push("export ANDY_GPU_TIER=\"qualcomm_kgsl_turnip\"".to_string());
                lines.push(format!("export VK_ICD_FILENAMES=\"{vulkan_icd}\""));
                lines.push("export NODEVICE_SELECT=\"1\"".to_string());
                lines.push("export VK_LOADER_LAYERS_DISABLE=\"~implicit~\"".to_string());
                lines.push("export TU_DEBUG=\"${TU_DEBUG:-noconform}\"".to_string());
                if let Some(heap) = dma_heap {
                    lines.push(format!("export AQ_DMABUF_HEAP=\"{heap}\""));
                }
                lines.push("export GSK_RENDERER=\"${ANDY_GSK_RENDERER:-vulkan}\"".to_string());
                lines.push("export QSG_RHI_BACKEND=\"${ANDY_QSG_RHI_BACKEND:-vulkan}\"".to_string());
                lines.push("export GALLIUM_DRIVER=\"${GALLIUM_DRIVER:-zink}\"".to_string());
            }
            UniversalGpuTier::ClosedGpuVenusProxy {
                venus_socket,
                dma_heap,
                vulkan_icd,
                ..
            } => {
                lines.push("export ANDY_GPU_TIER=\"closed_gpu_venus_proxy\"".to_string());
                lines.push(format!("export VK_ICD_FILENAMES=\"{vulkan_icd}\""));
                lines.push("export NODEVICE_SELECT=\"1\"".to_string());
                lines.push("export VK_LOADER_LAYERS_DISABLE=\"~implicit~\"".to_string());
                lines.push("export VN_DEBUG=\"vtest\"".to_string());
                lines.push(format!("export VTEST_SOCKET_NAME=\"{venus_socket}\""));
                if let Some(heap) = dma_heap {
                    lines.push(format!("export AQ_DMABUF_HEAP=\"{heap}\""));
                }
                lines.push("export GSK_RENDERER=\"${ANDY_GSK_RENDERER:-vulkan}\"".to_string());
                lines.push("export QSG_RHI_BACKEND=\"${ANDY_QSG_RHI_BACKEND:-vulkan}\"".to_string());
                lines.push("export GALLIUM_DRIVER=\"${GALLIUM_DRIVER:-zink}\"".to_string());
            }
            UniversalGpuTier::CpuLlvmPipeFallback { threads } => {
                lines.push("export ANDY_GPU_TIER=\"cpu_llvmpipe_fallback\"".to_string());
                lines.push("export GSK_RENDERER=\"${ANDY_GSK_RENDERER:-gl}\"".to_string());
                lines.push("export QSG_RHI_BACKEND=\"${ANDY_QSG_RHI_BACKEND:-opengl}\"".to_string());
                lines.push("export GALLIUM_DRIVER=\"${GALLIUM_DRIVER:-llvmpipe}\"".to_string());
                lines.push(format!("export LP_NUM_THREADS=\"${{LP_NUM_THREADS:-{threads}}}\""));
            }
        }
        if self.requires_kgsl_egl_shim {
            lines.push("export ANDY_USE_SURFACELESS_EGL_SHIM=\"1\"".to_string());
        } else {
            lines.push("export ANDY_USE_SURFACELESS_EGL_SHIM=\"0\"".to_string());
        }
        lines.push(String::new());
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_temp(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "andy-gpu-sel-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn selects_turnip_on_snapdragon_kgsl() {
        let root = make_temp("kgsl");
        let dev = root.join("dev");
        let run = root.join("run");
        let usr = root.join("usr");
        fs::create_dir_all(dev.join("dma_heap")).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(usr.join("share/vulkan/icd.d")).unwrap();
        fs::write(dev.join("kgsl-3d0"), b"").unwrap();
        fs::write(dev.join("dma_heap/system"), b"").unwrap();
        fs::write(usr.join("share/vulkan/icd.d/freedreno_icd.json"), b"{}").unwrap();

        let plan = UniversalBackendPlan::discover(&ProbePaths {
            dev_root: &dev,
            run_andy_dir: &run,
            usr_root: &usr,
            prefer_avf_on_host: false,
        });
        assert_eq!(plan.execution_backend, ExecutionBackend::ContainerCloneNewns);
        assert!(matches!(plan.gpu_tier, UniversalGpuTier::QualcommKgslTurnip { .. }));
        assert!(plan.requires_kgsl_egl_shim);
        let env = plan.emit_shell_env();
        assert!(env.contains("freedreno_icd.json"));
        assert!(env.contains("TU_DEBUG="));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn selects_venus_proxy_on_closed_arm_mali() {
        let root = make_temp("mali");
        let dev = root.join("dev");
        let run = root.join("run");
        let usr = root.join("usr");
        fs::create_dir_all(dev.join("dma_heap")).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(usr.join("share/vulkan/icd.d")).unwrap();
        fs::write(dev.join("mali0"), b"").unwrap();
        fs::write(dev.join("dma_heap/system"), b"").unwrap();
        fs::write(usr.join("share/vulkan/icd.d/virtio_icd.json"), b"{}").unwrap();

        let plan = UniversalBackendPlan::discover(&ProbePaths {
            dev_root: &dev,
            run_andy_dir: &run,
            usr_root: &usr,
            prefer_avf_on_host: false,
        });
        assert_eq!(plan.execution_backend, ExecutionBackend::ContainerCloneNewns);
        match &plan.gpu_tier {
            UniversalGpuTier::ClosedGpuVenusProxy {
                host_gpu_node,
                venus_socket,
                ..
            } => {
                assert_eq!(host_gpu_node, "/dev/mali0");
                assert_eq!(venus_socket, "/run/andy/venus.sock");
            }
            other => panic!("unexpected tier: {other:?}"),
        }
        assert!(plan.requires_kgsl_egl_shim);
        let env = plan.emit_shell_env();
        assert!(env.contains("VN_DEBUG=\"vtest\""));
        assert!(env.contains("VTEST_SOCKET_NAME=\"/run/andy/venus.sock\""));
        assert!(env.contains("GALLIUM_DRIVER=\"${GALLIUM_DRIVER:-zink}\""));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn selects_virtio_gpu_drm_inside_avf_pkvm_guest() {
        let root = make_temp("pkvm");
        let dev = root.join("dev");
        let run = root.join("run");
        let usr = root.join("usr");
        fs::create_dir_all(dev.join("dri")).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&usr).unwrap();
        fs::write(dev.join("dri/renderD128"), b"").unwrap();
        fs::write(dev.join("vsock"), b"").unwrap();

        let plan = UniversalBackendPlan::discover(&ProbePaths {
            dev_root: &dev,
            run_andy_dir: &run,
            usr_root: &usr,
            prefer_avf_on_host: false,
        });
        assert_eq!(plan.execution_backend, ExecutionBackend::AvfPkvmVm);
        assert!(matches!(plan.gpu_tier, UniversalGpuTier::VirtioGpuDrm { .. }));
        assert!(!plan.requires_kgsl_egl_shim);
        let _ = fs::remove_dir_all(&root);
    }
}
