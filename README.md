# andy

![andy banner](assets/andy-banner.png)

**WM/DE-agnostic Linux-on-Android hardware, Wayland, D-Bus, and capability driver substrate.**

> **Looking for Omarchy on Android?**  
> The user-facing desktop profile and rootfs builder live in **[github.com/fbalazsy/omandy](https://github.com/fbalazsy/omandy)**.

`andy` runs an unprivileged bare-metal ARM64 Linux userspace (`CLONE_NEWNS` + `pivot_root` on `/data/andy/arch`, or an Android 15/16+ AVF/pKVM guest over `AF_VSOCK`) directly atop a phone's stock GKI kernel, unmodified `/vendor` HALs, and hardware KeyMint TEE — exporting standard Linux and Freedesktop APIs to **any unmodified Wayland compositor** (`Hyprland`, `Sway`, `Phosh`, `Plasma Mobile`, `Niri`, `Weston`).

Because modern Android 12–16+ phones share ARM64 Project Treble and GKI, `andy` targets **~80% of the modern Android ecosystem** (any unlockable device across Snapdragon, Mali/Dimensity/Exynos, and Pixel Tensor) rather than a single mainline board port. See **[docs/supported-devices.md](docs/supported-devices.md)** for device tiers and hardware/kernel limits (AVF/Docker, USB-C DP Alt-Mode, `avb_custom_key` relock).

---

## Subsystem Contracts

| Subsystem | Host → Linux Transport | Standard Linux Interface |
|---|---|---|
| **Container & EAS** | `andy-supervisor` (`CLONE_NEWNS` + `pivot_root`, `top-app` `uclamp`, `cgroup.freeze=1`) | Standard ARM64 FHS userspace (`UID 10500`), zero `su` |
| **120 Hz Display & Touch** | `AndySurface` (`libwayland-server`, `/dev/dma_heap/system` → `VkImage`, 240 Hz touch) | `zwp_linux_dmabuf_v1`, `xdg_shell`, `wl_seat` (`~750 µs` p50 @ 120 Hz) |
| **Capability Broker** | `AndyFramework` (`AF_UNIX` `/run/andy/org.andy.Framework`, `SO_PEERCRED` + SELinux MAC) | Varlink (`org.andy.*`) + event stream; KeyMint TEE ECDSA P-256 confirmation |
| **System & Telephony D-Bus** | Single-threaded static musl `andyd` (0 polling timers) + headless `ROLE_DIALER` | `UPower`, `NetworkManager`, `BlueZ`, `ModemManager1`, `CallAudio`, `SensorProxy`, `login1`, `Notifications` |
| **Android App Windows** | `VirtualWindowManager` (120 Hz `VirtualDisplay` + `uinput` `VirtualTouchscreen` + local Android IME → zero-copy `DMA-BUF`) | `andy-app-window` (`xdg_toplevel`, VSYNC backpressure) |
| **Camera2, Video & Audio** | `Camera2StreamBridge` (`ACDM` `DMA-BUF`), `MediaCodecBridge` & `AudioFifoBridge` | `libcamera` (`PipelineHandlerAndy`), `VA-API` (`andy_drv_video.so`) & `PipeWire` ↔ `AAudio` |
| **Biometric Auth** | `BiometricConfirmActivity` (KeyMint TEE / UDFPS) | `pam_andy.so` (`/etc/pam.d/andy-auth`) + `org.freedesktop.secrets` |
| **Multi-SoC GPU / pKVM** | `andy-venus` (`Turnip KGSL`, `venus-gate` Mali proxy, AVF `AF_VSOCK` `SCM_RIGHTS`) | Native Vulkan/OpenGL across Snapdragon, Mali, Exynos, Dimensity & Tensor |

Deep dives: [docs/architecture.md](docs/architecture.md) · [docs/gpu-backends.md](docs/gpu-backends.md) · [docs/security-model.md](docs/security-model.md) · [docs/supported-devices.md](docs/supported-devices.md) · [docs/spec/index.rst](docs/spec/index.rst)

---

## Repository Layout

```text
spec/             Single-source YAML specifications (naming, org.andy.* Varlink interfaces, D-Bus projections, syscall/POSIX/ioctl bindings)
framework/        Platform-signed capability broker (`AndyFramework`), VirtualDisplay/IME/Camera2/MediaCodec/AAudio/Telephony services, SELinux policy
surface/          C++20 / NDK Vulkan 120 Hz Wayland server (`AndySurface`: zwp_linux_dmabuf_v1, xdg-shell, wl_touch)
supervisor/       CLONE_NEWNS + pivot_root supervisor (`andy-supervisor`), PAM module (`pam_andy.so`), KGSL EGL/Vulkan shim
venus/            Multi-SoC GPU backend (`andy-venus`: 4-tier GPU selector, `venus-gate` Mali proxy, AVF AF_VSOCK SCM_RIGHTS bridge)
userland/         Linux session userland (`andyd` D-Bus daemon, `andy` CLI, `app-window`, `vaapi`, `camera`, `display`, `share`, `audit`, `auth`, `ota`, `snapshot`, `runtime`)
session/          WM/DE-agnostic `andy-session` launcher (Hyprland, Sway, Phosh, Plasma Mobile, Niri, Weston)
patches/          Upstream userland patches (Aquamarine `/dev/dma_heap/system` allocator, libcamera `PipelineHandlerAndy`)
build/            AOSP / LineageOS `system_ext` product fragment (`build/andy.mk`)
signing/          AVB custom-key signing (`andy-avb`) and Tier-S fail-closed fastboot installer (`andy-flash`)
tools/            Spec generator/checker (`andy-spec`), hardware probe (`andy-probe`), separation & repository hygiene gates
docs/             Architecture, GPU backends, device classes, security model, and generated specification reference (`docs/spec/`)
```

---

## Building, Probing & Verification

```bash
# Probe any ADB-connected Android phone (read-only)
python3 tools/andy-probe --adb

# Spec, separation & hygiene gates
./tools/andy-spec check
./tools/test-profile-separation.sh
./tools/pr-check

# Host test suites
cargo test --manifest-path supervisor/Cargo.toml
cargo test --manifest-path venus/Cargo.toml
./userland/test.sh
cmake -S surface -B surface/build -GNinja && ninja -C surface/build && ctest --test-dir surface/build --output-on-failure

# ARM64 hardware GPU + /dev/kvm vhost-vsock integration suite
./venus/verify.sh
```

Include `build/andy.mk` in your AOSP/LineageOS device product makefile to install the `system_ext` substrate. At runtime, `andy-session` defaults to `ANDY_PROFILE=generic` (`/etc/andy/session.conf` or `~/.config/andy/session.conf`):

```ini
ANDY_PROFILE=generic
ANDY_SESSION=sway          # sway | hyprland | phosh | plasma-mobile | niri | weston
```

For the pre-tuned **Omarchy / [omamobile](https://github.com/derekross/omamobile)** desktop profile (`ANDY_PROFILE=omamobile`), use **[github.com/fbalazsy/omandy](https://github.com/fbalazsy/omandy)**.

---

## License

MIT — see [LICENSE](LICENSE).
