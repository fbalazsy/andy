#include "presentation_backend.hpp"
#include "wayland_host.hpp"

#include <atomic>
#include <chrono>
#include <csignal>
#include <cstdlib>
#include <iostream>
#include <string>
#include <thread>

using namespace andy::surfacehost;

namespace {

std::atomic<bool> g_stop{false};

void on_signal(int) {
    g_stop.store(true, std::memory_order_release);
}

} // namespace

// Standalone host-side runner for AndySurfaceHost Wayland server.
// Used for local host verification against nested Wayland clients.
int main(int argc, char** argv) {
    WaylandHostConfig cfg{};
    cfg.socket_path      = "/tmp/andy-wayland-0";
    cfg.physical_width   = 1080;
    cfg.physical_height  = 2412;
    cfg.refresh_rate_mhz = 120000;
    cfg.logical_scale    = 2.25f;
    cfg.cutout_top_px    = 96;

    int max_duration_ms = 0;

    for (int i = 1; i < argc; ++i) {
        std::string arg = argv[i];
        if (arg == "--socket" && i + 1 < argc) {
            cfg.socket_path = argv[++i];
        } else if (arg == "--drm-node" && i + 1 < argc) {
            cfg.drm_render_node = argv[++i];
        } else if (arg == "--duration-ms" && i + 1 < argc) {
            max_duration_ms = std::atoi(argv[++i]);
        }
    }

    std::signal(SIGINT, on_signal);
    std::signal(SIGTERM, on_signal);

    WaylandHostServer server(cfg, create_host_presentation_backend());
    if (!server.start()) {
        std::cerr << "ERROR: failed to start WaylandHostServer on " << cfg.socket_path << "\n";
        return 1;
    }
    std::cout << "READY socket=" << cfg.socket_path << std::endl;

    const auto start_tp    = std::chrono::steady_clock::now();
    auto       last_vsync  = start_tp;
    const auto vsync_step  = std::chrono::microseconds(8333); // 120 Hz

    while (!g_stop.load(std::memory_order_acquire)) {
        server.dispatch_once(8);
        const auto now = std::chrono::steady_clock::now();
        if (server.has_pending_frame_callbacks() && (now - last_vsync) >= vsync_step) {
            const auto ns = std::chrono::duration_cast<std::chrono::nanoseconds>(now - start_tp).count();
            server.process_vsync_sync(static_cast<uint64_t>(ns));
            last_vsync = now;
        }
        if (max_duration_ms > 0) {
            const auto elapsed = std::chrono::duration_cast<std::chrono::milliseconds>(now - start_tp).count();
            if (elapsed >= max_duration_ms) {
                break;
            }
        }
    }

    const auto s = server.stats();
    std::cout << "STATS clients=" << s.clients_connected
              << " toplevels=" << s.xdg_toplevels_created
              << " frames=" << s.presentation.frames_presented
              << " dmabuf=" << s.presentation.dmabuf_frames
              << " shm=" << s.presentation.shm_frames
              << " passthrough=" << s.presentation.direct_passthrough_frames
              << " vsync=" << s.vsync_ticks
              << " callbacks=" << s.frame_callbacks_fired
              << std::endl;

    server.stop();
    return 0;
}
