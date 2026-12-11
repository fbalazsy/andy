#include "pw_camera_bridge.hpp"

#include <algorithm>
#include <cstring>
#include <pipewire/pipewire.h>
#include <spa/pod/builder.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

namespace omandy::extensions::camera {

namespace {

size_t align_up(size_t v, size_t align) {
    return (v + align - 1u) & ~(align - 1u);
}

size_t frame_bytes_for(uint32_t w, uint32_t h, PixelFormat fmt) {
    const size_t W = w;
    const size_t H = h;
    switch (fmt) {
    case PixelFormat::Nv12:
        return (W * H * 3u) / 2u;
    case PixelFormat::Rgba8888:
        return W * H * 4u;
    }
    return 0;
}

} // namespace

uint64_t fnv1a_64(const uint8_t* data, size_t len) {
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < len; ++i) {
        h ^= static_cast<uint64_t>(data[i]);
        h *= 0x0100000001b3ULL;
    }
    return h;
}

PipeWireCameraBridge::~PipeWireCameraBridge() {
    close_mapping();
}

void PipeWireCameraBridge::close_mapping() {
    if (mapped_ != nullptr && total_len_ > 0) {
        munmap(mapped_, total_len_);
        mapped_    = nullptr;
        total_len_ = 0;
    }
    if (fd_ >= 0) {
        close(fd_);
        fd_ = -1;
    }
}

bool PipeWireCameraBridge::create_ring(
    uint32_t width, uint32_t height, PixelFormat fmt, uint32_t slot_count) {
    close_mapping();
    if (width == 0 || height == 0 || slot_count < 2 || slot_count > 16) {
        return false;
    }
    const size_t payload_bytes = frame_bytes_for(width, height, fmt);
    const size_t stride_bytes  = align_up(kSlotMetaSize + payload_bytes, 64u);
    const size_t total         = kHeaderSize + stride_bytes * slot_count;

    int fd = memfd_create("omandy-pw-camera", MFD_CLOEXEC);
    if (fd < 0) {
        return false;
    }
    if (ftruncate(fd, static_cast<off_t>(total)) != 0) {
        close(fd);
        return false;
    }
    void* mem = mmap(nullptr, total, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (mem == MAP_FAILED) {
        close(fd);
        return false;
    }

    fd_        = fd;
    mapped_    = static_cast<uint8_t*>(mem);
    total_len_ = total;

    auto* hdr               = reinterpret_cast<RingHeader*>(mapped_);
    hdr->magic              = kRingMagic;
    hdr->version            = kRingVersion;
    hdr->width              = width;
    hdr->height             = height;
    hdr->stride             = (fmt == PixelFormat::Nv12) ? width : width * 4u;
    hdr->format             = static_cast<uint32_t>(fmt);
    hdr->slot_count         = slot_count;
    hdr->slot_payload_bytes = static_cast<uint32_t>(payload_bytes);
    hdr->write_seq.store(0, std::memory_order_relaxed);
    hdr->read_seq.store(0, std::memory_order_relaxed);
    hdr->dropped_frames.store(0, std::memory_order_relaxed);
    hdr->reserved = 0;

    for (uint32_t i = 0; i < slot_count; ++i) {
        std::memset(mapped_ + kHeaderSize + i * stride_bytes, 0, kSlotMetaSize);
    }
    return true;
}

bool PipeWireCameraBridge::attach_ring_fd(int fd) {
    close_mapping();
    if (fd < 0) {
        return false;
    }
    int dup_fd = dup(fd);
    if (dup_fd < 0) {
        return false;
    }
    struct stat st{};
    if (fstat(dup_fd, &st) != 0 || static_cast<size_t>(st.st_size) < kHeaderSize) {
        close(dup_fd);
        return false;
    }
    const size_t len = static_cast<size_t>(st.st_size);
    void*        mem = mmap(nullptr, len, PROT_READ | PROT_WRITE, MAP_SHARED, dup_fd, 0);
    if (mem == MAP_FAILED) {
        close(dup_fd);
        return false;
    }
    auto* hdr = reinterpret_cast<RingHeader*>(mem);
    if (hdr->magic != kRingMagic || hdr->version != kRingVersion) {
        munmap(mem, len);
        close(dup_fd);
        return false;
    }
    fd_        = dup_fd;
    mapped_    = static_cast<uint8_t*>(mem);
    total_len_ = len;
    return true;
}

const RingHeader* PipeWireCameraBridge::header() const {
    if (mapped_ == nullptr) {
        return nullptr;
    }
    return reinterpret_cast<const RingHeader*>(mapped_);
}

size_t PipeWireCameraBridge::slot_stride() const {
    const auto* hdr = header();
    if (!hdr) {
        return 0;
    }
    return align_up(kSlotMetaSize + hdr->slot_payload_bytes, 64u);
}

bool PipeWireCameraBridge::push_internal(
    uint64_t pts_ns, const uint8_t* pixels, size_t len, bool with_checksum) {
    auto* hdr = reinterpret_cast<RingHeader*>(mapped_);
    if (!hdr || len > hdr->slot_payload_bytes) {
        return false;
    }
    const uint64_t prev_write = hdr->write_seq.load(std::memory_order_relaxed);
    const uint64_t read_seq   = hdr->read_seq.load(std::memory_order_acquire);
    if (prev_write >= read_seq && (prev_write - read_seq) >= hdr->slot_count) {
        hdr->dropped_frames.fetch_add(1, std::memory_order_relaxed);
    }

    const uint64_t next_seq    = prev_write + 1;
    const size_t   slot_idx    = static_cast<size_t>((next_seq - 1) % hdr->slot_count);
    const size_t   slot_offset = kHeaderSize + slot_idx * slot_stride();
    auto*          meta        = reinterpret_cast<SlotMeta*>(mapped_ + slot_offset);

    const uint64_t s   = meta->seqlock.load(std::memory_order_relaxed);
    const uint64_t odd = (s + 1u) | 1u;
    meta->seqlock.store(odd, std::memory_order_release);
    std::atomic_thread_fence(std::memory_order_release);

    std::memcpy(mapped_ + slot_offset + kSlotMetaSize, pixels, len);
    meta->seq      = next_seq;
    meta->pts_ns   = pts_ns;
    meta->byte_len = static_cast<uint32_t>(len);
    meta->flags    = with_checksum ? kFlagHasChecksum : 0u;
    meta->checksum = with_checksum ? fnv1a_64(pixels, len) : 0ULL;

    meta->seqlock.store(odd + 1u, std::memory_order_release);
    hdr->write_seq.store(next_seq, std::memory_order_release);
    return true;
}

bool PipeWireCameraBridge::push_synthetic_frame(
    uint64_t pts_ns, const std::vector<uint8_t>& pixels) {
    return push_internal(pts_ns, pixels.data(), pixels.size(), true);
}

bool PipeWireCameraBridge::push_frame_fast(uint64_t pts_ns, const uint8_t* pixels, size_t len) {
    return push_internal(pts_ns, pixels, len, false);
}

bool PipeWireCameraBridge::borrow_latest_frame_zero_copy(
    const std::function<void(const FrameView&)>& fn) {
    auto* hdr = reinterpret_cast<RingHeader*>(mapped_);
    if (!hdr) {
        return false;
    }
    for (int attempt = 0; attempt < 4; ++attempt) {
        const uint64_t write_seq = hdr->write_seq.load(std::memory_order_acquire);
        const uint64_t read_seq  = hdr->read_seq.load(std::memory_order_relaxed);
        if (write_seq <= read_seq) {
            return false;
        }
        const uint64_t target_seq =
            ((write_seq - read_seq) >= hdr->slot_count) ? write_seq : (read_seq + 1);
        const size_t slot_idx    = static_cast<size_t>((target_seq - 1) % hdr->slot_count);
        const size_t slot_offset = kHeaderSize + slot_idx * slot_stride();
        const auto*  meta        = reinterpret_cast<const SlotMeta*>(mapped_ + slot_offset);

        const uint64_t s1 = meta->seqlock.load(std::memory_order_acquire);
        if ((s1 & 1u) != 0u) {
            continue;
        }
        FrameView view{};
        view.seq      = meta->seq;
        view.pts_ns   = meta->pts_ns;
        view.width    = hdr->width;
        view.height   = hdr->height;
        view.format   = static_cast<PixelFormat>(hdr->format);
        view.data     = mapped_ + slot_offset + kSlotMetaSize;
        view.byte_len = std::min<size_t>(meta->byte_len, hdr->slot_payload_bytes);
        fn(view);

        std::atomic_thread_fence(std::memory_order_acquire);
        if (meta->seqlock.load(std::memory_order_acquire) == s1) {
            hdr->read_seq.store(view.seq, std::memory_order_release);
            return true;
        }
    }
    return false;
}

bool PipeWireCameraBridge::pop_frame(DecodedFrame& out) {
    auto* hdr = reinterpret_cast<RingHeader*>(mapped_);
    if (!hdr) {
        return false;
    }
    const uint64_t write_seq = hdr->write_seq.load(std::memory_order_acquire);
    const uint64_t read_seq  = hdr->read_seq.load(std::memory_order_relaxed);
    if (write_seq <= read_seq) {
        return false;
    }
    const uint64_t target_seq =
        ((write_seq - read_seq) >= hdr->slot_count) ? write_seq : (read_seq + 1);
    const size_t slot_idx    = static_cast<size_t>((target_seq - 1) % hdr->slot_count);
    const size_t slot_offset = kHeaderSize + slot_idx * slot_stride();
    const auto*  meta        = reinterpret_cast<const SlotMeta*>(mapped_ + slot_offset);

    const uint64_t s1 = meta->seqlock.load(std::memory_order_acquire);
    if ((s1 & 1u) != 0u) {
        return false;
    }
    const size_t len = std::min<size_t>(meta->byte_len, hdr->slot_payload_bytes);
    out.pixels.resize(len);
    std::memcpy(out.pixels.data(), mapped_ + slot_offset + kSlotMetaSize, len);
    const uint64_t seq      = meta->seq;
    const uint64_t pts_ns   = meta->pts_ns;
    const uint32_t flags    = meta->flags;
    const uint64_t checksum = meta->checksum;
    std::atomic_thread_fence(std::memory_order_acquire);
    if (meta->seqlock.load(std::memory_order_acquire) != s1) {
        return false;
    }
    if ((flags & kFlagHasChecksum) != 0u && fnv1a_64(out.pixels.data(), len) != checksum) {
        return false;
    }

    hdr->read_seq.store(seq, std::memory_order_release);
    out.seq    = seq;
    out.pts_ns = pts_ns;
    out.width  = hdr->width;
    out.height = hdr->height;
    out.format = static_cast<PixelFormat>(hdr->format);
    return true;
}

enum spa_video_format PipeWireCameraBridge::to_spa_format(PixelFormat fmt) {
    switch (fmt) {
    case PixelFormat::Nv12:
        return SPA_VIDEO_FORMAT_NV12;
    case PixelFormat::Rgba8888:
        return SPA_VIDEO_FORMAT_RGBA;
    }
    return SPA_VIDEO_FORMAT_UNKNOWN;
}

std::vector<uint8_t> PipeWireCameraBridge::build_spa_video_format_pod(uint32_t fps) const {
    const auto* hdr = header();
    if (!hdr) {
        return {};
    }
    uint8_t                buffer[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buffer, sizeof(buffer));

    struct spa_video_info_raw info{};
    info.format          = to_spa_format(static_cast<PixelFormat>(hdr->format));
    info.size.width      = hdr->width;
    info.size.height     = hdr->height;
    info.framerate.num   = fps;
    info.framerate.denom = 1;

    const struct spa_pod* pod = spa_format_video_raw_build(&b, SPA_PARAM_EnumFormat, &info);
    if (!pod) {
        return {};
    }
    const size_t sz = SPA_POD_SIZE(pod);
    std::vector<uint8_t> out(sz);
    std::memcpy(out.data(), pod, sz);
    return out;
}

} // namespace omandy::extensions::camera
