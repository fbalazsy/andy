#pragma once

#include <atomic>
#include <cstdint>
#include <functional>
#include <string>
#include <vector>

#include <spa/param/video/format-utils.h>

namespace omandy::extensions::camera {

constexpr uint32_t kRingMagic       = 0x4F4D4341u; // "OMCA"
constexpr uint32_t kRingVersion     = 2u;
constexpr size_t   kHeaderSize      = 64u;
constexpr size_t   kSlotMetaSize    = 64u;
constexpr uint32_t kFlagHasChecksum = 1u << 0;

enum class PixelFormat : uint32_t {
    Nv12     = 1,
    Rgba8888 = 2,
};

struct alignas(64) RingHeader {
    uint32_t              magic;
    uint32_t              version;
    uint32_t              width;
    uint32_t              height;
    uint32_t              stride;
    uint32_t              format;
    uint32_t              slot_count;
    uint32_t              slot_payload_bytes;
    std::atomic<uint64_t> write_seq;
    std::atomic<uint64_t> read_seq;
    std::atomic<uint64_t> dropped_frames;
    uint64_t              reserved;
};

struct alignas(64) SlotMeta {
    std::atomic<uint64_t> seqlock;
    uint64_t              seq;
    uint64_t              pts_ns;
    uint32_t              byte_len;
    uint32_t              flags;
    uint64_t              checksum;
    uint64_t              pad[3];
};

struct DecodedFrame {
    uint64_t             seq    = 0;
    uint64_t             pts_ns = 0;
    uint32_t             width  = 0;
    uint32_t             height = 0;
    PixelFormat          format = PixelFormat::Nv12;
    std::vector<uint8_t> pixels;
};

struct FrameView {
    uint64_t       seq      = 0;
    uint64_t       pts_ns   = 0;
    uint32_t       width    = 0;
    uint32_t       height   = 0;
    PixelFormat    format   = PixelFormat::Nv12;
    const uint8_t* data     = nullptr;
    size_t         byte_len = 0;
};

uint64_t fnv1a_64(const uint8_t* data, size_t len);

/// PipeWire SPA video format helper & shared-ring consumer for Android Camera2 frames.
class PipeWireCameraBridge {
  public:
    PipeWireCameraBridge() = default;
    ~PipeWireCameraBridge();

    PipeWireCameraBridge(const PipeWireCameraBridge&)            = delete;
    PipeWireCameraBridge& operator=(const PipeWireCameraBridge&) = delete;

    bool create_ring(uint32_t width, uint32_t height, PixelFormat fmt, uint32_t slot_count);
    bool attach_ring_fd(int fd);

    /// Diagnostic checksum-verified copy path.
    bool push_synthetic_frame(uint64_t pts_ns, const std::vector<uint8_t>& pixels);
    bool pop_frame(DecodedFrame& out);

    /// Optimized seqlock zero-copy hot path (0 heap allocations, 0 consumer memcpy, O(1) torn-read check).
    bool push_frame_fast(uint64_t pts_ns, const uint8_t* pixels, size_t len);
    bool borrow_latest_frame_zero_copy(const std::function<void(const FrameView&)>& fn);

    std::vector<uint8_t> build_spa_video_format_pod(uint32_t fps) const;
    static enum spa_video_format to_spa_format(PixelFormat fmt);

    int               ring_fd() const { return fd_; }
    const RingHeader* header() const;

  private:
    size_t slot_stride() const;
    void   close_mapping();
    bool   push_internal(uint64_t pts_ns, const uint8_t* pixels, size_t len, bool with_checksum);

    int      fd_        = -1;
    uint8_t* mapped_    = nullptr;
    size_t   total_len_ = 0;
};

} // namespace omandy::extensions::camera
