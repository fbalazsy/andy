//! GPU backend selection, the Venus render server gate (`andy-venus`) and the AVF/pKVM bridge.
//!
//! Covers the two hardware tiers beyond Qualcomm Snapdragon KGSL (`refphone`):
//! 1. **Closed-GPU / ARM Mali Hardware Vulkan Proxy (`venus_gate`)**:
//!    Exposes Android host hardware Vulkan (`/dev/mali0` on Samsung Exynos, MediaTek Dimensity,
//!    Google Tensor G1/G2, PowerVR, Xclipse) into bare-metal Arch Linux (`CLONE_NEWNS`) via
//!    upstream `virglrenderer --venus` + Mesa `libvulkan_virtio.so` (`VN_DEBUG=vtest`) over an
//!    `SO_PEERCRED`-guarded, lazy-activated, `SCM_RIGHTS`-preserving `AF_UNIX` socket
//!    (`/data/andy/run/venus.sock`). Zero `libhybris`, zero kernel patches, zero Mesa forks.
//! 2. **Android AVF / pKVM Backend (`avf_vm` + `vsock_bridge`)**:
//!    Generates Android 16/17 VirtualizationService `vm_config.json` (`virtio-gpu` Venus +
//!    `virtio-fs` + `AF_VSOCK`) and bridges `/run/andy/{org.andy.Framework,org.andy.Supervisor,camera.sock,wayland-0}`
//!    across the hypervisor boundary with live 4 KiB page-diffing `MAP_SHARED` `memfd` +
//!    `SCM_RIGHTS` file-descriptor virtualization so `andyd`, `andy`, `PipeWire`,
//!    `PipelineHandlerAndy` (`libcamera`), and unmodified `omamobile` (`omacam`, `omamobile-shell`)
//!    run identically inside pKVM as inside `CLONE_NEWNS`.

#![allow(clippy::undocumented_unsafe_blocks)]

pub mod avf_vm;
pub mod gpu_selector;
pub mod venus_gate;
pub mod vsock_bridge;
