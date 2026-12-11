# Universal Multi-SoC Backends (`andy-universal`)

`andy-universal` extends `andy` beyond Qualcomm Snapdragon so unlockable ARM Mali (MediaTek Dimensity, Samsung Exynos, Pixel Tensor), PowerVR/Xclipse, and Android 15/16+ AVF/pKVM phones get hardware Vulkan acceleration with identical `/run/andy/*` runtime contracts.

---

## 4-Tier Auto-Discovery (`andy-universal gpu-env`)

1. **`VirtioGpuDrm` (`/dev/dri/renderD128` + `/dev/vsock`)** — Android AVF / pKVM Linux VM (Pixel 8–10+, modern pKVM flagships). Uses native Mesa `vulkan-virtio` DRM/GBM.
2. **`QualcommKgslTurnip` (`/dev/kgsl-3d0` + `/dev/dma_heap/system`)** — Qualcomm Snapdragon Adreno container mode. Uses native Mesa Turnip + Zink + `libandy_kgsl_egl.so`.
3. **`ClosedGpuVenusProxy` (`/dev/mali0`, `/dev/pvr_sync`, `/dev/galcore`)** — Closed-GPU container mode (Mali, Exynos, Dimensity, Tensor G1/G2). Runs `venus-gate` + `virgl_test_server --venus` on Android host; Linux uses unmodified Mesa `libvulkan_virtio.so`.
4. **`CpuLlvmPipeFallback`** — Multi-threaded ARM64 NEON `llvmpipe` fallback when no hardware driver is present.

---

## Backend A — Closed-GPU Hardware Vulkan Proxy (`venus-gate`)

On Mali/PowerVR/Xclipse phones, `/dev/mali0` uses proprietary ioctls unsupported by glibc Mesa, while Android's Bionic userland ships a full hardware Vulkan driver.

- **Zero-idle-RAM activation:** `venus-gate` listens on `/data/andy/run/venus.sock` with 0 child processes until the first authorized client connects, then lazily spawns `virgl_test_server --no-fork --multi-clients --venus --no-virgl` on an internal `0700` socket and reaps it on disconnect.
- **Access control:** Enforces `SO_PEERCRED` UID allowlist (`{0, 1000, 10500}`) plus SELinux MAC (`andy_venus.te`).
- **`SCM_RIGHTS` frame splitting:** Re-splits coalesced `af_unix` header bytes ahead of trailing 1-byte `vtest` `SCM_RIGHTS` FDs (`dma-buf` / `memfd` / `sync_file`) so Mesa `libvulkan_virtio.so` never loses ancillary descriptors.

---

## Backend B — AVF / pKVM `AF_VSOCK` `SCM_RIGHTS` Bridge (`vsock_bridge.rs`)

`andy-universal avf-config` generates an Android VirtualizationService `vm_config.json` (`virglrenderer` Venus, `virtio-fs`, `AF_VSOCK` port `7300`).

Because raw `AF_VSOCK` drops `SCM_RIGHTS` file descriptors (breaking Wayland `wl_shm` pools and `OMCA` camera rings), `vsock-host` and `vsock-guest` multiplex `/run/andy/{org.andy.Framework,org.andy.Supervisor,camera.sock,wayland-0,aaudio.sock}` over per-connection `AF_VSOCK` streams and materialize every `SCM_RIGHTS` FD on the far side as a real `MAP_SHARED` `memfd`:

- **4 KiB page-diffing:** Synchronizes only dirty pages before `wl_surface.commit` and at 2 ms cadence for active `OMCA` camera rings (payload pages first, page `0` seqlock header last with `Ordering::Release`).

---

## Verification

```bash
./backends/verify-universal-backends.sh
```

Runs Rust unit tests, executes a 4096-element SPIR-V Vulkan compute shader through `venus-gate` + Mesa `libvulkan_virtio.so` on real GPU hardware, and boots an ARM64 `/dev/kvm` + `vhost-vsock-pci` VM verifying cross-VM `org.andy.Framework`, `camera.sock` `OMCA`, and `wayland-0` `SCM_RIGHTS` transfers.
