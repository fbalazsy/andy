#pragma once

#include <array>
#include <cstdint>
#include <functional>
#include <memory>

#ifdef __ANDROID__
struct ANativeWindow;
#endif

namespace andy::surface {

struct DmabufPlane {
    int      fd       = -1;
    uint32_t offset   = 0;
    uint32_t stride   = 0;
    uint64_t modifier = 0;
};

struct DmabufDescriptor {
    uint32_t                   width      = 0;
    uint32_t                   height     = 0;
    uint32_t                   format     = 0;
    uint32_t                   flags      = 0;
    uint32_t                   num_planes = 0;
    std::array<DmabufPlane, 4> planes{};
};

struct ShmDescriptor {
    uint32_t    width  = 0;
    uint32_t    height = 0;
    uint32_t    stride = 0;
    uint32_t    format = 0;
    const void* data   = nullptr;
};

struct PresentFrameRequest {
    bool                                is_dmabuf                     = false;
    DmabufDescriptor                    dmabuf{};
    ShmDescriptor                       shm{};
    int                                 acquire_fence_fd              = -1;
    bool                                fullscreen_direct_passthrough = false;
    uint64_t                            frame_seq                     = 0;
    std::function<void(int release_fd)> on_release;
};

struct PresentationStats {
    uint64_t frames_presented          = 0;
    uint64_t dmabuf_frames             = 0;
    uint64_t shm_frames                = 0;
    uint64_t direct_passthrough_frames = 0;
    uint64_t fences_validated          = 0;
    uint64_t buffers_released          = 0;
    uint64_t import_failures           = 0;
};

class IPresentationBackend {
  public:
    virtual ~IPresentationBackend() = default;

    virtual bool              validate_dmabuf(const DmabufDescriptor& desc) = 0;
    virtual bool              present(const PresentFrameRequest& req)       = 0;
    virtual PresentationStats stats() const                                 = 0;
    virtual void              set_geometry(uint32_t width, uint32_t height, uint32_t refresh_mhz, float scale, uint32_t cutout_top_px) = 0;
    virtual void              on_dmabuf_destroyed(const DmabufDescriptor& /*desc*/) {}
};

std::unique_ptr<IPresentationBackend> create_host_presentation_backend();

#ifdef __ANDROID__
std::unique_ptr<IPresentationBackend> create_android_presentation_backend();
void                                  android_presentation_set_window(IPresentationBackend* backend, ::ANativeWindow* window);
#endif

} // namespace andy::surface
