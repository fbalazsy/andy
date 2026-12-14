# Architecture Overview

`andy` runs an unmodified bare-metal ARM64 Linux userspace directly on a phone's stock GKI kernel and `/vendor` HALs, exposing every hardware block through standard Linux and Freedesktop interfaces.

---

## Core Design

1. **Unmodified hardware foundation:** The phone boots its stock GKI kernel, stock `/vendor` partition (modem/RIL/IMS, Camera2 ISP, audio DSP, display/touch), and hardware KeyMint TEE.
2. **Bare-metal Linux userspace (`andy-supervisor`):** Creates a persistent `CLONE_NEWNS` + `pivot_root` namespace rooted at `/data/andy/arch` with `top-app` EAS `uclamp` scheduling and automatic `cgroup.freeze=1` on screen-off. Zero hypervisor overhead on KGSL hosts; zero `su`.
3. **Standard Linux APIs only:** No forked GUI apps. Any Wayland compositor (`Hyprland`, `Sway`, `Phosh`, `Plasma Mobile`, `Niri`, `Weston`) works unmodified.

---

## Subsystems

### Display & Input (`AndySurface`)
- Fullscreen `HOME` Activity on Display `0` hosting a native C++20/Vulkan `libwayland-server` (`/run/andy/wayland-0`).
- Linux compositors connect via `AQ_BACKENDS=wayland` / `WLR_BACKENDS=wayland` and present zero-copy `zwp_linux_dmabuf_v1` buffers (`/dev/dma_heap/system` → `AHardwareBuffer` / `VkImage`) at **120 Hz** (`~750 µs` p50 frame latency).
- Unbuffered 240 Hz touch coalescing maps to `wl_touch`; Android system bars are hidden (`0 px` inset) so edge gestures belong to the Linux compositor.

### D-Bus Hardware & Telephony (`andyd` + `AndyFramework`)
- Static ARM64 musl `andyd` (single-threaded Tokio, single `zbus` connection, zero polling timers) subscribes to `AndyFramework` over `SO_PEERCRED`-authenticated `AF_UNIX` Varlink (`/run/andy/org.andy.Framework`).
- Exports `UPower`, `NetworkManager`, `BlueZ`, `ModemManager1`, `CallAudio`, `SensorProxy`, `login1.Session`, and `Notifications`.
- Headless `AndyInCallService` holds `ROLE_DIALER` so Android does not draw duplicate call UI over Linux dialers.

### Embedded Android Windows (`andy-app-window`)
- `andyd` generates `.desktop` entries (`Exec=andy launch <pkg>`) for User 0 Android apps.
- `andy-app-window` (`userland/app-window/`) opens a native Wayland `xdg_toplevel` backed by a 1:1 physical-pixel, native-refresh-rate (120 Hz) Android `VirtualDisplay` (`flags=0x54d`) streaming zero-copy GPU `DMA-BUF` frames (`zwp_linux_dmabuf_v1`, `wl_shm` fallback) with `wl_surface.frame` VSYNC backpressure (`0%` CPU when occluded).
- Multi-touch (`uinput` `VirtualTouchscreen`), native local Android IME (`DISPLAY_IME_POLICY_LOCAL`), orientation, and task lifecycle stay synchronized with the compositor.

### Camera2 (`libcamera`), Video (`VA-API`) & Audio (`PipeWire`)
- While `AndySurface` is focused, it binds `AndyFramework` with `BIND_INCLUDE_CAPABILITIES` so `PipelineHandlerAndy` streams physical Camera2 lenses (`ACDM` zero-copy `HardwareBuffer` `DMA-BUF`) into standard `libcamera` apps, yielding automatically if an Android app opens the camera.
- `andy_drv_video.so` (`userland/vaapi/`) bridges Linux VA-API hardware video decoding to Android `MediaCodec` (`AMDD` zero-copy `DMA-BUF`).
- `AudioFifoBridge` bridges `PipeWire` PCM streams to Android `AAudio`/`AudioTrack` with VoLTE `AudioFocus` arbitration.

### Multi-SoC GPU & AVF/pKVM (`andy-venus`)
- Selects native Turnip KGSL (Snapdragon), `venus-gate` hardware Vulkan proxy (ARM Mali/Exynos/Dimensity/Tensor), or AVF/pKVM `AF_VSOCK` `SCM_RIGHTS` virtualization automatically. See [gpu-backends.md](gpu-backends.md).
