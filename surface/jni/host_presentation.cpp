#include "presentation_backend.hpp"

#include <atomic>
#include <cerrno>
#include <cstring>
#include <drm_fourcc.h>
#include <fcntl.h>
#include <linux/dma-buf.h>
#include <linux/sync_file.h>
#include <memory>
#include <mutex>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <unistd.h>

namespace andy::surface {

namespace {

bool is_supported_drm_format(uint32_t format) {
    switch (format) {
        case DRM_FORMAT_ABGR8888:
        case DRM_FORMAT_XBGR8888:
        case DRM_FORMAT_ARGB8888:
        case DRM_FORMAT_XRGB8888:
            return true;
        default:
            return false;
    }
}

bool validate_sync_fence_fd(int fence_fd) {
    if (fence_fd < 0) {
        return false;
    }
    struct sync_file_info info {};
    if (ioctl(fence_fd, SYNC_IOC_FILE_INFO, &info) == 0) {
        if (info.status == 0) {
            struct pollfd pfd {
                .fd      = fence_fd,
                .events  = POLLIN,
                .revents = 0,
            };
            (void)poll(&pfd, 1, 50);
        }
        return true;
    }
    struct stat st {};
    return fstat(fence_fd, &st) == 0;
}

class HostPresentationBackend final : public IPresentationBackend {
  public:
    bool validate_dmabuf(const DmabufDescriptor& desc) override {
        if (desc.width == 0 || desc.height == 0 || desc.num_planes != 1) {
            return false;
        }
        if (!is_supported_drm_format(desc.format)) {
            return false;
        }
        const auto& plane = desc.planes[0];
        if (plane.fd < 0) {
            return false;
        }
        if (plane.modifier != DRM_FORMAT_MOD_LINEAR && plane.modifier != DRM_FORMAT_MOD_INVALID) {
            return false;
        }
        const uint64_t min_stride = static_cast<uint64_t>(desc.width) * 4ULL;
        if (static_cast<uint64_t>(plane.stride) < min_stride) {
            return false;
        }
        struct stat st {};
        if (fstat(plane.fd, &st) != 0) {
            return false;
        }
        const uint64_t plane_bytes = static_cast<uint64_t>(plane.stride) * static_cast<uint64_t>(desc.height);
        if (desc.height > 0 && plane_bytes / desc.height != plane.stride) {
            return false;
        }
        const uint64_t required = static_cast<uint64_t>(plane.offset) + plane_bytes;
        if (required < plane_bytes) {
            return false;
        }
        if (st.st_size > 0 && static_cast<uint64_t>(st.st_size) < required) {
            return false;
        }
        return true;
    }

    bool present(const PresentFrameRequest& req) override {
        bool ok = false;

        if (req.is_dmabuf) {
            if (!validate_dmabuf(req.dmabuf)) {
                import_failures_.fetch_add(1, std::memory_order_relaxed);
                return false;
            }

            // Probe DMA_BUF_IOCTL_SYNC on plane 0 if backed by a real kernel dma-buf.
            // Regular memfds return ENOTTY/EINVAL which is fine for host offline tests.
            struct dma_buf_sync sync_start {
                .flags = DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
            };
            if (ioctl(req.dmabuf.planes[0].fd, DMA_BUF_IOCTL_SYNC, &sync_start) == 0) {
                struct dma_buf_sync sync_end {
                    .flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
                };
                (void)ioctl(req.dmabuf.planes[0].fd, DMA_BUF_IOCTL_SYNC, &sync_end);
            }

            dmabuf_frames_.fetch_add(1, std::memory_order_relaxed);
            ok = true;
        } else {
            if (req.shm.width == 0 || req.shm.height == 0 || req.shm.stride < req.shm.width * 4U) {
                import_failures_.fetch_add(1, std::memory_order_relaxed);
                return false;
            }
            shm_frames_.fetch_add(1, std::memory_order_relaxed);
            ok = true;
        }

        if (req.acquire_fence_fd >= 0) {
            if (validate_sync_fence_fd(req.acquire_fence_fd)) {
                fences_validated_.fetch_add(1, std::memory_order_relaxed);
            }
        }

        if (ok) {
            frames_presented_.fetch_add(1, std::memory_order_relaxed);
            if (req.fullscreen_direct_passthrough) {
                direct_passthrough_frames_.fetch_add(1, std::memory_order_relaxed);
            }
            if (req.on_release) {
                req.on_release(-1);
                buffers_released_.fetch_add(1, std::memory_order_relaxed);
            }
        }

        return ok;
    }

    PresentationStats stats() const override {
        PresentationStats s{};
        s.frames_presented          = frames_presented_.load(std::memory_order_relaxed);
        s.dmabuf_frames             = dmabuf_frames_.load(std::memory_order_relaxed);
        s.shm_frames                = shm_frames_.load(std::memory_order_relaxed);
        s.direct_passthrough_frames = direct_passthrough_frames_.load(std::memory_order_relaxed);
        s.fences_validated          = fences_validated_.load(std::memory_order_relaxed);
        s.buffers_released          = buffers_released_.load(std::memory_order_relaxed);
        s.import_failures           = import_failures_.load(std::memory_order_relaxed);
        return s;
    }

    void set_geometry(uint32_t width, uint32_t height, uint32_t refresh_mhz, float scale, uint32_t cutout_top_px) override {
        std::lock_guard<std::mutex> lock(geom_mutex_);
        width_         = width;
        height_        = height;
        refresh_mhz_   = refresh_mhz;
        scale_         = scale;
        cutout_top_px_ = cutout_top_px;
    }

  private:
    std::atomic<uint64_t> frames_presented_{0};
    std::atomic<uint64_t> dmabuf_frames_{0};
    std::atomic<uint64_t> shm_frames_{0};
    std::atomic<uint64_t> direct_passthrough_frames_{0};
    std::atomic<uint64_t> fences_validated_{0};
    std::atomic<uint64_t> buffers_released_{0};
    std::atomic<uint64_t> import_failures_{0};

    std::mutex geom_mutex_;
    uint32_t   width_         = 1080;
    uint32_t   height_        = 2412;
    uint32_t   refresh_mhz_   = 120000;
    float      scale_         = 2.25f;
    uint32_t   cutout_top_px_ = 0;
};

} // namespace

std::unique_ptr<IPresentationBackend> create_host_presentation_backend() {
    return std::make_unique<HostPresentationBackend>();
}

} // namespace andy::surface
