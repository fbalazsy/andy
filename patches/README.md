# Linux Userspace Patches

Patches applied inside the Linux rootfs container or Android tree when running on stock Android
kernels:

- `aosp/frameworks-native-blast-epoll-pwait2-fallback.patch` — falls back from
  `epoll_pwait2` to `epoll_pwait` on `ENOSYS` in `BLASTBufferQueue` so newer
  Android `frameworks/native` builds run cleanly on GKI 5.10 kernels.
- `aosp/frameworks-base-local-virtualdevice-secure.patch` — delegates
  `TrustManagerService.isDeviceSecure()` to the host's real lock-screen state
  for the local platform-signed `org.andy.framework` `VirtualDevice` (while
  keeping external virtual devices insecure) and suppresses the remote
  app-streaming authentication toast in `VirtualDeviceManagerService`.
- `aosp/frameworks-base-local-virtualdisplay-ime-focus.patch` — allows trusted
  secondary displays configured with `DISPLAY_IME_POLICY_LOCAL` to validate IME
  focus against their own `DisplayContent` when `Display.DEFAULT_DISPLAY` holds
  top focus (preventing `INVALID_DISPLAY_ID` cancellations during embedded app
  activity transitions and soft-input requests).
- `aquamarine/0001-dmabuf-heap-allocator-kgsl.patch` — adds a
  `/dev/dma_heap/system` (`CDMABufHeapAllocator`) backend to Aquamarine so
  Wayland compositors such as Hyprland allocate zero-copy `zwp_linux_dmabuf_v1`
  buffers on Qualcomm GKI kernels without a `/dev/dri/card*` KMS node.
- `libcamera/0001-pipeline-andy-camera2-bridge.patch` — adds
  `PipelineHandlerAndy` to `libcamera`, bridging physical Android Camera2
  sensors (`/run/andy/camera.sock` + `MAP_SHARED` `memfd` ring) to standard
  `libcamera` applications (`cam`, `qcam`, PipeWire, WebRTC).
- `mesa/0001-venus-wsi-low-latency-vtest.patch` — adds `ANDY_WSI_SAME_GPU`
  override in Wayland WSI (avoiding redundant 10 MB PRIME linear blits on
  vtest/non-DRM hosts where `fd == -1`), caps `vn_relax()` backoff at `50 µs`,
  and raises `VN_RING_IDLE_TIMEOUT_NS` to `50 ms` so active 60–120 Hz animations
  keep the Venus ring warm while remaining 0% CPU when idle.
- `virglrenderer/0001-venus-ring-relax-cap-50us.patch` — caps `vkr_ring_relax()`
  exponential sleep at `50 µs` on the Venus render server side to prevent
  multi-millisecond ring wake jitter.
