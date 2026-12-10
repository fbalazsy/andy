# Linux Userspace Patches

Patches applied inside the Linux rootfs container when running on stock Android
kernels:

- `aquamarine/0001-dmabuf-heap-allocator-kgsl.patch` — adds a
  `/dev/dma_heap/system` (`CDMABufHeapAllocator`) backend to Aquamarine so
  Wayland compositors such as Hyprland allocate zero-copy `zwp_linux_dmabuf_v1`
  buffers on Qualcomm GKI kernels without a `/dev/dri/card*` KMS node.
- `libcamera/0001-pipeline-andy-camera2-bridge.patch` — adds
  `PipelineHandlerAndy` to `libcamera`, bridging physical Android Camera2
  sensors (`/run/andy/camera.sock` + `MAP_SHARED` `memfd` ring) to standard
  `libcamera` applications (`omacam`, PipeWire, WebRTC).
