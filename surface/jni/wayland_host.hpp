#pragma once

#include "presentation_backend.hpp"

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

struct wl_display;
struct wl_event_loop;
struct wl_event_source;
struct wl_global;

namespace andy::surface {

enum class TouchEventType : int32_t {
    Down   = 0,
    Up     = 1,
    Move   = 2,
    Cancel = 3,
};

struct TouchSample {
    TouchEventType type    = TouchEventType::Move;
    int32_t        id      = 0;
    uint32_t       time_ms = 0;
    float          x       = 0.0f;
    float          y       = 0.0f;
};

struct WaylandHostConfig {
    std::string socket_path      = "/run/andy/wayland-0";
    uint32_t    physical_width   = 1080;
    uint32_t    physical_height  = 2412;
    uint32_t    refresh_rate_mhz = 120000;
    float       logical_scale    = 2.25f;
    uint32_t    cutout_top_px    = 0;
    std::string drm_render_node; // Optional override for zwp_linux_dmabuf_feedback_v1 main_device
};

struct WaylandHostStats {
    uint64_t          clients_connected       = 0;
    uint64_t          xdg_toplevels_created   = 0;
    uint64_t          vsync_ticks             = 0;
    uint64_t          frame_callbacks_fired   = 0;
    uint64_t          touch_events_dispatched = 0;
    uint64_t          key_events_dispatched   = 0;
    bool              direct_passthrough      = false;
    PresentationStats presentation{};
};

class WaylandHostServer {
  public:
    WaylandHostServer(const WaylandHostConfig& config, std::unique_ptr<IPresentationBackend> backend);
    ~WaylandHostServer();

    WaylandHostServer(const WaylandHostServer&)            = delete;
    WaylandHostServer& operator=(const WaylandHostServer&) = delete;

    // Initializes wl_display, binds the Wayland socket, and registers globals.
    bool start();

    // Starts a dedicated background event loop thread (used by Android Activity / JNI).
    bool start_event_thread();

    // Stops background thread and tears down wl_display cleanly.
    void stop();

    // Single-threaded pump for deterministic unit tests and CLI runner.
    int dispatch_once(int timeout_ms);

    // Fires pending wl_surface.frame callbacks gated by Choreographer VSYNC.
    // Returns true if clients still have pending frame requests.
    bool on_vsync(uint64_t frame_time_ns);

    // Synchronous VSYNC processing when called directly on the Wayland loop thread.
    bool process_vsync_sync(uint64_t frame_time_ns);

    // Zero-GC touch batch injection (thread-safe; marshaled to Wayland loop).
    void inject_touch_batch(const TouchSample* samples, size_t count);

    // Hardware key injection (Linux evdev scancode or translated Android keycode).
    bool inject_key(uint32_t scancode, bool pressed, uint32_t time_ms);

    // Active state toggle (false during onPause() halts VSYNC callbacks).
    void set_active(bool active);

    // Updates physical geometry, logical scale, and punch-hole cutout inset.
    void update_geometry(uint32_t width, uint32_t height, uint32_t refresh_mhz, float scale, uint32_t cutout_top_px);

    // Callback invoked on the Wayland loop when a client commits a frame callback request.
    void set_frame_requested_callback(std::function<void()> cb);

    // Callback invoked on the Wayland loop whenever the active connected client count changes
    // (e.g., transitions to 0 when the nested compositor exits or crashes).
    void set_clients_changed_callback(std::function<void(uint64_t active_clients)> cb);

    // Optional lifecycle hooks invoked once when the background event thread starts and exits
    // (e.g., for attaching/detaching the thread to/from JavaVM once per thread lifetime).
    void set_event_thread_callbacks(std::function<void()> on_start, std::function<void()> on_exit);

    bool                  has_pending_frame_callbacks() const;
    bool                  is_direct_passthrough_active() const;
    WaylandHostStats      stats() const;
    IPresentationBackend* presentation_backend() const;
    const std::string&    socket_path() const;

    // Opaque pImpl forward-declared here so Wayland C callbacks in wayland_host.cpp can reference it.
    struct Impl;

  private:
    std::unique_ptr<Impl> impl_;
};

} // namespace andy::surface
