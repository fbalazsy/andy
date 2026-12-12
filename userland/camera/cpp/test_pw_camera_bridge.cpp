#include "pw_camera_bridge.hpp"

#include <cstdlib>
#include <iostream>
#include <pipewire/pipewire.h>
#include <spa/param/video/format-utils.h>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            std::cerr << "CHECK FAILED at " << __FILE__ << ":" << __LINE__ << ": " #cond << "\n"; \
            std::exit(1);                                                                          \
        }                                                                                          \
    } while (0)

using namespace omandy::extensions::camera;

int main(int argc, char* argv[]) {
    pw_init(&argc, &argv);

    // 1. Producer creates a 640x480 NV12 triple-buffered shared memfd ring.
    PipeWireCameraBridge producer;
    CHECK(producer.create_ring(640, 480, PixelFormat::Nv12, 3));

    // 2. Consumer attaches to the shared FD (same path as SCM_RIGHTS handoff from Android Camera2).
    PipeWireCameraBridge consumer;
    CHECK(consumer.attach_ring_fd(producer.ring_fd()));

    // 3. Build and round-trip parse a real PipeWire SPA_PARAM_EnumFormat video pod.
    auto pod_bytes = consumer.build_spa_video_format_pod(30);
    CHECK(!pod_bytes.empty());
    struct spa_video_info_raw parsed{};
    const auto* pod = reinterpret_cast<const struct spa_pod*>(pod_bytes.data());
    CHECK(spa_format_video_raw_parse(pod, &parsed) >= 0);
    CHECK(parsed.format == SPA_VIDEO_FORMAT_NV12);
    CHECK(parsed.size.width == 640 && parsed.size.height == 480);
    CHECK(parsed.framerate.num == 30 && parsed.framerate.denom == 1);

    // 4. Push 5 synthetic NV12 frames and verify zero-corruption checksum-validated consumption.
    const size_t frame_sz = 640u * 480u * 3u / 2u;
    for (uint64_t i = 1; i <= 5; ++i) {
        std::vector<uint8_t> frame(frame_sz, static_cast<uint8_t>(i * 19));
        CHECK(producer.push_synthetic_frame(i * 33333333ULL, frame));

        DecodedFrame out{};
        CHECK(consumer.pop_frame(out));
        CHECK(out.seq == i);
        CHECK(out.width == 640 && out.height == 480);
        CHECK(out.format == PixelFormat::Nv12);
        CHECK(out.pixels.size() == frame_sz);
        CHECK(out.pixels[0] == static_cast<uint8_t>(i * 19));
        CHECK(out.pixels.back() == static_cast<uint8_t>(i * 19));
    }

    // 5. Optimized seqlock zero-copy 1080p NV12 benchmark (baseline checksum+copy vs zero-copy borrow)
    PipeWireCameraBridge prod_hd;
    CHECK(prod_hd.create_ring(1920, 1080, PixelFormat::Nv12, 3));
    PipeWireCameraBridge cons_hd;
    CHECK(cons_hd.attach_ring_fd(prod_hd.ring_fd()));
    const size_t hd_sz = 1920u * 1080u * 3u / 2u; // 3,110,400 bytes
    std::vector<uint8_t> hd_frame(hd_sz, 0x5Au);

    uint64_t zc_seen = 0;
    for (uint64_t i = 1; i <= 30; ++i) {
        hd_frame[0] = static_cast<uint8_t>(i);
        CHECK(prod_hd.push_frame_fast(i * 16666666ULL, hd_frame.data(), hd_frame.size()));
        CHECK(cons_hd.borrow_latest_frame_zero_copy([&](const FrameView& v) {
            CHECK(v.seq == i);
            CHECK(v.byte_len == hd_sz);
            CHECK(v.data[0] == static_cast<uint8_t>(i));
            zc_seen += 1;
        }));
    }
    CHECK(zc_seen == 30);

    pw_deinit();
    std::cout << "camera-bridge PipeWire C++ tests PASSED (libpipewire " << pw_get_library_version() << ")\n";
    return 0;
}
