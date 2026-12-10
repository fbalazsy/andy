#pragma once

#include <cstddef>
#include <cstdint>
#include <cstring>

#if defined(__aarch64__)
#include <arm_neon.h>
#endif

namespace andy::surfacehost {

// Wayland wl_shm format constants (little-endian 32-bit words in memory):
// - WL_SHM_FORMAT_ARGB8888 (0): bytes [B, G, R, A]
// - WL_SHM_FORMAT_XRGB8888 (1): bytes [B, G, R, X]
// - WL_SHM_FORMAT_ABGR8888 ('AB24' = 0x34324241): bytes [R, G, B, A]
// - WL_SHM_FORMAT_XBGR8888 ('XB24' = 0x34324258): bytes [R, G, B, X]
constexpr uint32_t kWlShmFormatArgb8888 = 0U;
constexpr uint32_t kWlShmFormatXrgb8888 = 1U;
constexpr uint32_t kWlShmFormatAbgr8888 = 0x34324241U;
constexpr uint32_t kWlShmFormatXbgr8888 = 0x34324258U;

inline void convert_shm_row_to_rgba8888(
    uint8_t*       dst,
    const uint8_t* src,
    uint32_t       width,
    uint32_t       shm_format) {
    if (shm_format == kWlShmFormatAbgr8888) {
        std::memcpy(dst, src, static_cast<size_t>(width) * 4U);
        return;
    }

    uint32_t x = 0;
    if (shm_format == kWlShmFormatArgb8888 || shm_format == kWlShmFormatXrgb8888) {
        const bool force_opaque = (shm_format == kWlShmFormatXrgb8888);
#if defined(__aarch64__)
        for (; x + 8 <= width; x += 8) {
            uint8x8x4_t bgra = vld4_u8(src + static_cast<size_t>(x) * 4U);
            uint8x8x4_t rgba;
            rgba.val[0] = bgra.val[2]; // R
            rgba.val[1] = bgra.val[1]; // G
            rgba.val[2] = bgra.val[0]; // B
            rgba.val[3] = force_opaque ? vdup_n_u8(0xFF) : bgra.val[3];
            vst4_u8(dst + static_cast<size_t>(x) * 4U, rgba);
        }
#endif
        for (; x < width; ++x) {
            const size_t off = static_cast<size_t>(x) * 4U;
            const uint8_t b  = src[off + 0];
            const uint8_t g  = src[off + 1];
            const uint8_t r  = src[off + 2];
            const uint8_t a  = force_opaque ? 0xFFU : src[off + 3];
            dst[off + 0]     = r;
            dst[off + 1]     = g;
            dst[off + 2]     = b;
            dst[off + 3]     = a;
        }
        return;
    }

    if (shm_format == kWlShmFormatXbgr8888) {
#if defined(__aarch64__)
        for (; x + 8 <= width; x += 8) {
            uint8x8x4_t rgbx = vld4_u8(src + static_cast<size_t>(x) * 4U);
            rgbx.val[3]      = vdup_n_u8(0xFF);
            vst4_u8(dst + static_cast<size_t>(x) * 4U, rgbx);
        }
#endif
        for (; x < width; ++x) {
            const size_t off = static_cast<size_t>(x) * 4U;
            dst[off + 0]     = src[off + 0];
            dst[off + 1]     = src[off + 1];
            dst[off + 2]     = src[off + 2];
            dst[off + 3]     = 0xFFU;
        }
        return;
    }

    // Fallback for any other 32-bit format: direct copy.
    std::memcpy(dst, src, static_cast<size_t>(width) * 4U);
}

inline void convert_shm_image_to_rgba8888(
    uint8_t*       dst,
    uint32_t       dst_stride_bytes,
    const uint8_t* src,
    uint32_t       src_stride_bytes,
    uint32_t       width,
    uint32_t       height,
    uint32_t       shm_format) {
    if (shm_format == kWlShmFormatAbgr8888 && dst_stride_bytes == src_stride_bytes &&
        dst_stride_bytes == width * 4U) {
        std::memcpy(dst, src, static_cast<size_t>(dst_stride_bytes) * height);
        return;
    }
    for (uint32_t y = 0; y < height; ++y) {
        convert_shm_row_to_rgba8888(
            dst + static_cast<size_t>(y) * dst_stride_bytes,
            src + static_cast<size_t>(y) * src_stride_bytes,
            width,
            shm_format);
    }
}

} // namespace andy::surfacehost
