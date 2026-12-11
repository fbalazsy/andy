# Supported Devices & Hardware Limits

`andy` contains zero vendor blobs or OEM firmware. It runs on top of a phone's stock Android GKI kernel and `/vendor` HALs, which means it targets **~80% of modern ARM64 Android phones** — essentially any Project Treble / GKI Android 12–16+ device whose bootloader can be unlocked.

---

## Device Tiers

### Tier S — Unlockable + Custom Verified Boot Relock (`avb_custom_key`)
- **Verified reference device:** **Nothing Phone (2) (`pong`)** — Snapdragon 8+ Gen 1 (Adreno 730), 120 Hz Turnip Vulkan, VoLTE/SMS, 3 Camera2 lenses via `libcamera`, Android Wayland windows, relocked Yellow Verified Boot, and optical UDFPS KeyMint TEE.
- **Bring-up targets:** Google Pixel 6–10 series, Nothing Phone (1)/(2a), Fairphone 4/5, select OnePlus models supporting `avb_custom_key`.
- **Result:** Full Linux desktop, hardware GPU, calls, cameras, and strict finance / digital ID / MFA apps with hardware TEE biometrics.

### Tier A — Unlockable Bootloader (No Custom Relock)
- **Devices:** Xiaomi/POCO, Motorola, Sony Xperia, Asus Zenfone/ROG, Samsung Galaxy EU (Exynos) — across Qualcomm Snapdragon (Turnip KGSL) and ARM Mali / Dimensity / Exynos (`venus-gate` hardware Vulkan proxy).
- **Result:** Full Linux desktop, hardware GPU, calls, cameras, and standard Android & 2FA apps. Apps that strictly require a locked bootloader (`ro.boot.vbmeta.device_state=locked`) may warn or restrict features.

### Unsupported (~20% of the market)
- Phones with permanently locked bootloaders (US Verizon/AT&T carrier-locked models, Huawei, vivo), non-Treble legacy devices, or 32-bit ARMv7 devices.

---

## Hardware & Kernel Limits by Phone Family

These limits come from the phone's physical hardware or stock Android kernel, not from `andy`:

- **Docker / Podman / OCI containers:**
  - `andy-supervisor` runs on the stock `boot.img` so `/vendor` modules and hardware keep working with zero overhead.
  - Older stock GKI 5.10 kernels (such as `pong`'s factory kernel) disable `CONFIG_PID_NS` and `CONFIG_NET_NS`, so native Linux packages work at full speed while Docker/Podman require either a **Pixel 7–10 / Android 15+ AVF (pKVM) device** (runs a full guest Linux kernel via `/dev/kvm`) or a GKI kernel built with PID/network namespaces enabled.
- **Wired USB-C external monitor (DisplayPort Alt-Mode):**
  - Works on phones with USB-C 3.x DisplayPort pins (**Pixel 8–10, Fairphone 4/5, OnePlus 11–13, Sony Xperia 1/5, Asus ROG, Galaxy S Exynos**).
  - Phones wired with USB 2.0 only (**Nothing Phone (2) `pong`, Pixel 6/7**) have no physical video lanes on the USB-C port.
- **Custom Verified Boot relock:**
  - Only needed for Android apps that check bootloader lock state; `andy` itself runs identically on Tier S and Tier A devices.

---

## Checking Your Device (Read-Only)

Connect any Android phone via ADB and run `andy-probe` to inspect its SoC, GPU path (`/dev/kgsl-3d0`, `/dev/mali0`, `/dev/vsock`), Treble/VNDK layout, and Tier S vs Tier A relock support without modifying the phone:

```bash
python3 tools/andy-probe --adb
```

> **Flash Safety:** Never relock a bootloader unless `tools/andy-probe` confirms Tier S (`avb_custom_key` supported, `fastboot flashing get_unlock_ability == 1`) and you have verified an unlocked boot with your own signing keys first.
