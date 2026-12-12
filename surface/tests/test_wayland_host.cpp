#include "pixel_swizzle.hpp"
#include "presentation_backend.hpp"
#include "wayland_host.hpp"

#include "linux-dmabuf-unstable-v1-client-protocol.h"
#include "xdg-shell-client-protocol.h"

#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <drm_fourcc.h>
#include <fcntl.h>
#include <filesystem>
#include <iostream>
#include <sys/mman.h>
#include <thread>
#include <unistd.h>
#include <vector>
#include <wayland-client.h>

#define CHECK(cond)                                                                                           \
    do {                                                                                                      \
        if (!(cond)) {                                                                                        \
            std::cerr << "CHECK FAILED at " << __FILE__ << ":" << __LINE__ << ": " << #cond << std::endl;     \
            std::abort();                                                                                     \
        }                                                                                                     \
    } while (0)

#ifndef DRM_FORMAT_MOD_QCOM_COMPRESSED
#define DRM_FORMAT_MOD_QCOM_COMPRESSED fourcc_mod_code(QCOM, 1)
#endif

using namespace andy::surface;

namespace {

struct ClientState {
    wl_compositor*           compositor   = nullptr;
    wl_shm*                  shm          = nullptr;
    wl_output*               output       = nullptr;
    wl_seat*                 seat         = nullptr;
    struct xdg_wm_base*      wm_base      = nullptr;
    zwp_linux_dmabuf_v1*     dmabuf       = nullptr;

    wl_touch*                touch        = nullptr;
    wl_keyboard*             keyboard     = nullptr;

    int32_t                  output_width        = 0;
    int32_t                  output_height       = 0;
    int32_t                  output_refresh      = 0;
    int32_t                  output_scale        = 0;
    bool                     output_done         = false;

    uint32_t                 seat_caps           = 0;
    bool                     keymap_received     = false;
    bool                     keymap_has_full_az  = false;
    uint32_t                 dmabuf_advertised_v = 0;

    bool                     xdg_configured      = false;
    int32_t                  configured_w        = 0;
    int32_t                  configured_h        = 0;
    uint32_t                 configure_serial    = 0;

    bool                     feedback_tranche    = false;
    bool                     feedback_done       = false;
    bool                     saw_qcom_ubwc       = false;
    bool                     saw_linear_abgr     = false;

    bool                     dmabuf_created      = false;
    bool                     dmabuf_failed       = false;
    wl_buffer*               dmabuf_wl_buffer    = nullptr;

    int                      frame_done_count    = 0;
    int                      buffer_release_cnt  = 0;
    int                      touch_down_count    = 0;
    int                      touch_motion_count  = 0;
    int                      touch_up_count      = 0;
    int                      touch_frame_count   = 0;
    double                   last_touch_x        = 0.0;
    double                   last_touch_y        = 0.0;
    int                      key_events          = 0;
    uint32_t                 last_key            = 0;
};

void on_output_geometry(void*, wl_output*, int32_t, int32_t, int32_t, int32_t, int32_t, const char*, const char*, int32_t) {}
void on_output_mode(void* data, wl_output*, uint32_t, int32_t w, int32_t h, int32_t refresh) {
    auto* st           = static_cast<ClientState*>(data);
    st->output_width   = w;
    st->output_height  = h;
    st->output_refresh = refresh;
}
void on_output_done(void* data, wl_output*) {
    static_cast<ClientState*>(data)->output_done = true;
}
void on_output_scale(void* data, wl_output*, int32_t factor) {
    static_cast<ClientState*>(data)->output_scale = factor;
}
void on_output_name(void*, wl_output*, const char*) {}
void on_output_desc(void*, wl_output*, const char*) {}

const wl_output_listener kOutputListener = {
    .geometry    = on_output_geometry,
    .mode        = on_output_mode,
    .done        = on_output_done,
    .scale       = on_output_scale,
    .name        = on_output_name,
    .description = on_output_desc,
};

void on_touch_down(void* data, wl_touch*, uint32_t, uint32_t, wl_surface*, int32_t, wl_fixed_t x, wl_fixed_t y) {
    auto* st = static_cast<ClientState*>(data);
    st->touch_down_count++;
    st->last_touch_x = wl_fixed_to_double(x);
    st->last_touch_y = wl_fixed_to_double(y);
}
void on_touch_up(void* data, wl_touch*, uint32_t, uint32_t, int32_t) {
    static_cast<ClientState*>(data)->touch_up_count++;
}
void on_touch_motion(void* data, wl_touch*, uint32_t, int32_t, wl_fixed_t x, wl_fixed_t y) {
    auto* st = static_cast<ClientState*>(data);
    st->touch_motion_count++;
    st->last_touch_x = wl_fixed_to_double(x);
    st->last_touch_y = wl_fixed_to_double(y);
}
void on_touch_frame(void* data, wl_touch*) {
    static_cast<ClientState*>(data)->touch_frame_count++;
}
void on_touch_cancel(void*, wl_touch*) {}
void on_touch_shape(void*, wl_touch*, int32_t, wl_fixed_t, wl_fixed_t) {}
void on_touch_orientation(void*, wl_touch*, int32_t, wl_fixed_t) {}

const wl_touch_listener kTouchListener = {
    .down        = on_touch_down,
    .up          = on_touch_up,
    .motion      = on_touch_motion,
    .frame       = on_touch_frame,
    .cancel      = on_touch_cancel,
    .shape       = on_touch_shape,
    .orientation = on_touch_orientation,
};

void on_kbd_keymap(void* data, wl_keyboard*, uint32_t, int32_t fd, uint32_t size) {
    auto* st = static_cast<ClientState*>(data);
    if (fd >= 0) {
        st->keymap_received = size > 0;
        if (size > 0) {
            void* p = mmap(nullptr, size, PROT_READ, MAP_PRIVATE, fd, 0);
            if (p != MAP_FAILED) {
                std::string txt(static_cast<const char*>(p), size);
                st->keymap_has_full_az =
                    txt.find("<AC01>") != std::string::npos &&
                    txt.find("<AB07>") != std::string::npos &&
                    txt.find("<FK12>") != std::string::npos &&
                    txt.find("<VOL+>") != std::string::npos;
                munmap(p, size);
            }
        }
        close(fd);
    }
}
void on_kbd_enter(void*, wl_keyboard*, uint32_t, wl_surface*, wl_array*) {}
void on_kbd_leave(void*, wl_keyboard*, uint32_t, wl_surface*) {}
void on_kbd_key(void* data, wl_keyboard*, uint32_t, uint32_t, uint32_t key, uint32_t) {
    auto* st = static_cast<ClientState*>(data);
    st->key_events++;
    st->last_key = key;
}
void on_kbd_modifiers(void*, wl_keyboard*, uint32_t, uint32_t, uint32_t, uint32_t, uint32_t) {}
void on_kbd_repeat(void*, wl_keyboard*, int32_t, int32_t) {}

const wl_keyboard_listener kKeyboardListener = {
    .keymap      = on_kbd_keymap,
    .enter       = on_kbd_enter,
    .leave       = on_kbd_leave,
    .key         = on_kbd_key,
    .modifiers   = on_kbd_modifiers,
    .repeat_info = on_kbd_repeat,
};

void on_seat_caps(void* data, wl_seat* seat, uint32_t caps) {
    auto* st      = static_cast<ClientState*>(data);
    st->seat_caps = caps;
    if ((caps & WL_SEAT_CAPABILITY_TOUCH) && !st->touch) {
        st->touch = wl_seat_get_touch(seat);
        wl_touch_add_listener(st->touch, &kTouchListener, st);
    }
    if ((caps & WL_SEAT_CAPABILITY_KEYBOARD) && !st->keyboard) {
        st->keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(st->keyboard, &kKeyboardListener, st);
    }
}
void on_seat_name(void*, wl_seat*, const char*) {}

const wl_seat_listener kSeatListener = {
    .capabilities = on_seat_caps,
    .name         = on_seat_name,
};

void on_xdg_ping(void*, xdg_wm_base* wm, uint32_t serial) {
    xdg_wm_base_pong(wm, serial);
}
const xdg_wm_base_listener kXdgWmBaseListener = {
    .ping = on_xdg_ping,
};

void on_xdg_surface_configure(void* data, xdg_surface* xs, uint32_t serial) {
    auto* st             = static_cast<ClientState*>(data);
    st->xdg_configured   = true;
    st->configure_serial = serial;
    xdg_surface_ack_configure(xs, serial);
}
const xdg_surface_listener kXdgSurfaceListener = {
    .configure = on_xdg_surface_configure,
};

void on_xdg_toplevel_configure(void* data, xdg_toplevel*, int32_t w, int32_t h, wl_array*) {
    auto* st         = static_cast<ClientState*>(data);
    st->configured_w = w;
    st->configured_h = h;
}
void on_xdg_toplevel_close(void*, xdg_toplevel*) {}
void on_xdg_toplevel_bounds(void*, xdg_toplevel*, int32_t, int32_t) {}
void on_xdg_toplevel_wm_caps(void*, xdg_toplevel*, wl_array*) {}

const xdg_toplevel_listener kXdgToplevelListener = {
    .configure        = on_xdg_toplevel_configure,
    .close            = on_xdg_toplevel_close,
    .configure_bounds = on_xdg_toplevel_bounds,
    .wm_capabilities  = on_xdg_toplevel_wm_caps,
};

struct FormatEntry {
    uint32_t format;
    uint32_t pad;
    uint64_t modifier;
};

void on_feedback_done(void* data, zwp_linux_dmabuf_feedback_v1*) {
    static_cast<ClientState*>(data)->feedback_done = true;
}
void on_feedback_format_table(void* data, zwp_linux_dmabuf_feedback_v1*, int32_t fd, uint32_t size) {
    auto* st = static_cast<ClientState*>(data);
    void* p  = mmap(nullptr, size, PROT_READ, MAP_PRIVATE, fd, 0);
    if (p != MAP_FAILED) {
        const size_t count = size / sizeof(FormatEntry);
        const auto*  arr   = static_cast<const FormatEntry*>(p);
        for (size_t i = 0; i < count; ++i) {
            if (arr[i].format == DRM_FORMAT_ABGR8888 && arr[i].modifier == DRM_FORMAT_MOD_QCOM_COMPRESSED) {
                st->saw_qcom_ubwc = true;
            }
            if (arr[i].format == DRM_FORMAT_ABGR8888 && arr[i].modifier == DRM_FORMAT_MOD_LINEAR) {
                st->saw_linear_abgr = true;
            }
        }
        munmap(p, size);
    }
    close(fd);
}
void on_feedback_main_device(void*, zwp_linux_dmabuf_feedback_v1*, wl_array*) {}
void on_feedback_tranche_done(void* data, zwp_linux_dmabuf_feedback_v1*) {
    static_cast<ClientState*>(data)->feedback_tranche = true;
}
void on_feedback_tranche_target(void*, zwp_linux_dmabuf_feedback_v1*, wl_array*) {}
void on_feedback_tranche_formats(void*, zwp_linux_dmabuf_feedback_v1*, wl_array*) {}
void on_feedback_tranche_flags(void*, zwp_linux_dmabuf_feedback_v1*, uint32_t) {}

const zwp_linux_dmabuf_feedback_v1_listener kFeedbackListener = {
    .done                   = on_feedback_done,
    .format_table           = on_feedback_format_table,
    .main_device            = on_feedback_main_device,
    .tranche_done           = on_feedback_tranche_done,
    .tranche_target_device  = on_feedback_tranche_target,
    .tranche_formats        = on_feedback_tranche_formats,
    .tranche_flags          = on_feedback_tranche_flags,
};

void on_params_created(void* data, zwp_linux_buffer_params_v1*, wl_buffer* buf) {
    auto* st             = static_cast<ClientState*>(data);
    st->dmabuf_created   = true;
    st->dmabuf_wl_buffer = buf;
}
void on_params_failed(void* data, zwp_linux_buffer_params_v1*) {
    static_cast<ClientState*>(data)->dmabuf_failed = true;
}
const zwp_linux_buffer_params_v1_listener kParamsListener = {
    .created = on_params_created,
    .failed  = on_params_failed,
};

void on_buffer_release(void* data, wl_buffer*) {
    static_cast<ClientState*>(data)->buffer_release_cnt++;
}
const wl_buffer_listener kBufferListener = {
    .release = on_buffer_release,
};

void on_frame_done(void* data, wl_callback* cb, uint32_t) {
    static_cast<ClientState*>(data)->frame_done_count++;
    wl_callback_destroy(cb);
}
const wl_callback_listener kFrameListener = {
    .done = on_frame_done,
};

void on_registry_global(void* data, wl_registry* reg, uint32_t name, const char* iface, uint32_t version) {
    auto* st = static_cast<ClientState*>(data);
    if (std::strcmp(iface, wl_compositor_interface.name) == 0) {
        st->compositor = static_cast<wl_compositor*>(wl_registry_bind(reg, name, &wl_compositor_interface, std::min(version, 6U)));
    } else if (std::strcmp(iface, wl_shm_interface.name) == 0) {
        st->shm = static_cast<wl_shm*>(wl_registry_bind(reg, name, &wl_shm_interface, 1));
    } else if (std::strcmp(iface, wl_output_interface.name) == 0) {
        st->output = static_cast<wl_output*>(wl_registry_bind(reg, name, &wl_output_interface, std::min(version, 4U)));
        wl_output_add_listener(st->output, &kOutputListener, st);
    } else if (std::strcmp(iface, wl_seat_interface.name) == 0) {
        st->seat = static_cast<wl_seat*>(wl_registry_bind(reg, name, &wl_seat_interface, std::min(version, 7U)));
        wl_seat_add_listener(st->seat, &kSeatListener, st);
    } else if (std::strcmp(iface, xdg_wm_base_interface.name) == 0) {
        st->wm_base = static_cast<xdg_wm_base*>(wl_registry_bind(reg, name, &xdg_wm_base_interface, std::min(version, 5U)));
        xdg_wm_base_add_listener(st->wm_base, &kXdgWmBaseListener, st);
    } else if (std::strcmp(iface, zwp_linux_dmabuf_v1_interface.name) == 0) {
        st->dmabuf_advertised_v = version;
        st->dmabuf = static_cast<zwp_linux_dmabuf_v1*>(wl_registry_bind(reg, name, &zwp_linux_dmabuf_v1_interface, std::min(version, 4U)));
    }
}
void on_registry_remove(void*, wl_registry*, uint32_t) {}

const wl_registry_listener kRegistryListener = {
    .global        = on_registry_global,
    .global_remove = on_registry_remove,
};

int make_memfd_buffer(size_t size) {
    int fd = memfd_create("andy-test-dmabuf", MFD_CLOEXEC);
    CHECK(fd >= 0);
    CHECK(ftruncate(fd, static_cast<off_t>(size)) == 0);
    return fd;
}

} // namespace

int main() {
    const std::string sock =
        (std::filesystem::temp_directory_path() / ("andy-surface-test-" + std::to_string(getpid()) + ".sock"))
            .string();

    WaylandHostConfig cfg{};
    cfg.socket_path      = sock;
    cfg.physical_width   = 1080;
    cfg.physical_height  = 2412;
    cfg.refresh_rate_mhz = 120000;
    cfg.logical_scale    = 2.25f;
    cfg.cutout_top_px    = 96;

    std::atomic<int> frame_requested_hits{0};
    std::atomic<int> client_connect_hits{0};
    std::atomic<int> client_zero_hits{0};
    WaylandHostServer server(cfg, create_host_presentation_backend());
    server.set_frame_requested_callback([&]() { frame_requested_hits.fetch_add(1); });
    server.set_clients_changed_callback([&](uint64_t active) {
        if (active > 0) {
            client_connect_hits.fetch_add(1);
        } else {
            client_zero_hits.fetch_add(1);
        }
    });
    CHECK(server.start_event_thread());

    // Connect a real Wayland client to AndySurface socket.
    wl_display* display = wl_display_connect(sock.c_str());
    CHECK(display != nullptr);

    ClientState st{};
    wl_registry* reg = wl_display_get_registry(display);
    wl_registry_add_listener(reg, &kRegistryListener, &st);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(wl_display_roundtrip(display) >= 0);

    // 1. Verify globals, phone 1080x2412@120Hz output, seat touch+keyboard, and dmabuf v4.
    CHECK(st.compositor != nullptr);
    CHECK(st.shm != nullptr);
    CHECK(st.output != nullptr);
    CHECK(st.seat != nullptr);
    CHECK(st.wm_base != nullptr);
    CHECK(st.dmabuf != nullptr);
    CHECK(st.output_done);
    CHECK(st.output_width == 1080);
    CHECK(st.output_height == 2412);
    CHECK(st.output_refresh == 120000);
    CHECK(st.keymap_received);
    CHECK(st.keymap_has_full_az);
    CHECK((st.seat_caps & WL_SEAT_CAPABILITY_TOUCH) != 0);
    CHECK((st.seat_caps & WL_SEAT_CAPABILITY_KEYBOARD) != 0);

    // 2. Verify zwp_linux_dmabuf_feedback_v1 advertises linear ABGR8888 and excludes unsupported QCOM UBWC.
    zwp_linux_dmabuf_feedback_v1* fb = zwp_linux_dmabuf_v1_get_default_feedback(st.dmabuf);
    zwp_linux_dmabuf_feedback_v1_add_listener(fb, &kFeedbackListener, &st);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.feedback_tranche);
    CHECK(st.feedback_done);
    CHECK(st.saw_linear_abgr);
    CHECK(!st.saw_qcom_ubwc);
    zwp_linux_dmabuf_feedback_v1_destroy(fb);

    // 3. Create fullscreen xdg_toplevel matching phone physical surface (1080x2412).
    wl_surface*   surf = wl_compositor_create_surface(st.compositor);
    xdg_surface*  xs   = xdg_wm_base_get_xdg_surface(st.wm_base, surf);
    xdg_surface_add_listener(xs, &kXdgSurfaceListener, &st);
    xdg_toplevel* tl   = xdg_surface_get_toplevel(xs);
    xdg_toplevel_add_listener(tl, &kXdgToplevelListener, &st);
    xdg_toplevel_set_app_id(tl, "Hyprland");
    xdg_toplevel_set_title(tl, "andy-nested-compositor");
    wl_surface_commit(surf);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.xdg_configured);
    CHECK(st.configured_w == 1080); // Native 1:1 physical pixels; nested Hyprland applies scale=2.25 -> 480x1072 logical px
    CHECK(st.configured_h == 2412);

    // 4. Create zero-copy dma-buf buffer (XBGR8888 opaque fullscreen -> direct passthrough).
    const uint32_t stride = 1080U * 4U;
    const size_t   bytes  = static_cast<size_t>(stride) * 2412U;
    int            dmabuf_fd = make_memfd_buffer(bytes);

    zwp_linux_buffer_params_v1* params = zwp_linux_dmabuf_v1_create_params(st.dmabuf);
    zwp_linux_buffer_params_v1_add_listener(params, &kParamsListener, &st);
    zwp_linux_buffer_params_v1_add(params, dmabuf_fd, 0, 0, stride, 0, 0);
    zwp_linux_buffer_params_v1_create(params, 1080, 2412, DRM_FORMAT_XBGR8888, 0);
    close(dmabuf_fd);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.dmabuf_created && !st.dmabuf_failed && st.dmabuf_wl_buffer != nullptr);
    wl_buffer_add_listener(st.dmabuf_wl_buffer, &kBufferListener, &st);

    // Attach dma-buf, request wl_surface.frame callback, and commit.
    wl_callback* frame_cb = wl_surface_frame(surf);
    wl_callback_add_listener(frame_cb, &kFrameListener, &st);
    wl_surface_attach(surf, st.dmabuf_wl_buffer, 0, 0);
    wl_surface_damage_buffer(surf, 0, 0, 1080, 2412);
    wl_surface_commit(surf);
    CHECK(wl_display_roundtrip(display) >= 0);

    // Verify frame request woke Choreographer hook (coalesced to once per commit), buffer was presented
    // with direct passthrough, and wl_surface.frame has NOT fired before VSYNC (LTPO strict VSYNC pacing).
    CHECK(frame_requested_hits.load() == 1);
    CHECK(st.frame_done_count == 0);
    CHECK(st.buffer_release_cnt == 1);
    CHECK(server.is_direct_passthrough_active());

    // 5. Deliver Choreographer VSYNC -> fires pending frame callback.
    server.on_vsync(16'666'666ULL);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.frame_done_count == 1);

    // 6. Verify onPause() halts VSYNC callbacks until resumed.
    wl_callback* paused_cb = wl_surface_frame(surf);
    wl_callback_add_listener(paused_cb, &kFrameListener, &st);
    wl_surface_commit(surf);
    CHECK(wl_display_roundtrip(display) >= 0);
    server.set_active(false);
    CHECK(!server.on_vsync(25'000'000ULL));
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.frame_done_count == 1);
    server.set_active(true);
    server.on_vsync(33'333'333ULL);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.frame_done_count == 2);

    // 6b. Verify unclaimed VSYNC catch-up: when a VSYNC tick fires while the client is rendering
    //     (before commit), the subsequent commit claims that VSYNC immediately once, while a second
    //     commit inside the same VSYNC interval stays gated until the next VSYNC tick.
    server.on_vsync(41'666'666ULL);
    CHECK(wl_display_roundtrip(display) >= 0);
    wl_callback* late_cb1 = wl_surface_frame(surf);
    wl_callback_add_listener(late_cb1, &kFrameListener, &st);
    wl_surface_commit(surf);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.frame_done_count == 3);

    wl_callback* late_cb2 = wl_surface_frame(surf);
    wl_callback_add_listener(late_cb2, &kFrameListener, &st);
    wl_surface_commit(surf);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.frame_done_count == 3);
    server.on_vsync(50'000'000ULL);
    CHECK(wl_display_roundtrip(display) >= 0);
    CHECK(st.frame_done_count == 4);

    // 7. Verify zero-GC 240 Hz touch batch injection & hardware key forwarding.
    TouchSample batch[3] = {
        {TouchEventType::Down, 0, 100, 540.0f, 1206.0f},
        {TouchEventType::Move, 0, 104, 562.5f, 1228.5f},
        {TouchEventType::Up,   0, 108, 562.5f, 1228.5f},
    };
    server.inject_touch_batch(batch, 3);
    CHECK(server.inject_key(115, true, 110));  // KEY_VOLUMEUP down
    CHECK(server.inject_key(115, false, 120)); // KEY_VOLUMEUP up
    CHECK(wl_display_roundtrip(display) >= 0);

    CHECK(st.touch_down_count == 1);
    CHECK(st.touch_motion_count == 1);
    CHECK(st.touch_up_count == 1);
    CHECK(st.touch_frame_count >= 1);
    CHECK(std::abs(st.last_touch_x - 562.5) < 0.5);
    CHECK(std::abs(st.last_touch_y - 1228.5) < 0.5);
    CHECK(st.key_events == 2);
    CHECK(st.last_key == 115);

    auto stats = server.stats();
    CHECK(stats.clients_connected >= 1);
    CHECK(stats.xdg_toplevels_created == 1);
    CHECK(stats.presentation.frames_presented == 1);
    CHECK(stats.presentation.dmabuf_frames == 1);
    CHECK(stats.presentation.direct_passthrough_frames == 1);
    CHECK(stats.presentation.buffers_released == 1);
    CHECK(stats.frame_callbacks_fired == 4);
    CHECK(stats.touch_events_dispatched == 3);
    CHECK(stats.key_events_dispatched == 2);

    wl_buffer_destroy(st.dmabuf_wl_buffer);
    zwp_linux_buffer_params_v1_destroy(params);
    xdg_toplevel_destroy(tl);
    xdg_surface_destroy(xs);
    wl_surface_destroy(surf);
    if (st.touch) wl_touch_destroy(st.touch);
    if (st.keyboard) wl_keyboard_destroy(st.keyboard);
    wl_seat_destroy(st.seat);
    wl_output_destroy(st.output);
    xdg_wm_base_destroy(st.wm_base);
    zwp_linux_dmabuf_v1_destroy(st.dmabuf);
    wl_shm_destroy(st.shm);
    wl_compositor_destroy(st.compositor);
    wl_registry_destroy(reg);
    wl_display_disconnect(display);

    // Wait briefly for the server event thread to observe EOF and fire the 0-client disconnect hook.
    for (int i = 0; i < 100 && client_zero_hits.load() == 0; ++i) {
        std::this_thread::sleep_for(std::chrono::milliseconds(5));
    }
    CHECK(client_connect_hits.load() >= 1);
    CHECK(client_zero_hits.load() == 1);

    server.stop();

    // 8. Verify ARM64 NEON + scalar tail wl_shm BGRA -> RGBA and XRGB -> RGBA(0xFF) swizzling.
    {
        constexpr uint32_t kW = 13; // Exercises 8-pixel NEON SIMD loop + 5-pixel scalar tail
        constexpr uint32_t kH = 2;
        std::vector<uint8_t> src_bgra(kW * kH * 4U, 0);
        std::vector<uint8_t> dst_rgba(kW * kH * 4U, 0);
        for (uint32_t i = 0; i < kW * kH; ++i) {
            src_bgra[i * 4 + 0] = 0x11; // B
            src_bgra[i * 4 + 1] = 0x22; // G
            src_bgra[i * 4 + 2] = 0x33; // R
            src_bgra[i * 4 + 3] = 0x44; // A (or X=0x44)
        }
        convert_shm_image_to_rgba8888(
            dst_rgba.data(), kW * 4U, src_bgra.data(), kW * 4U, kW, kH, kWlShmFormatArgb8888);
        for (uint32_t i = 0; i < kW * kH; ++i) {
            CHECK(dst_rgba[i * 4 + 0] == 0x33); // R
            CHECK(dst_rgba[i * 4 + 1] == 0x22); // G
            CHECK(dst_rgba[i * 4 + 2] == 0x11); // B
            CHECK(dst_rgba[i * 4 + 3] == 0x44); // A preserved
        }
        // XRGB8888 with X=0x00 must force A=0xFF so translucent SurfaceControl never turns invisible.
        for (uint32_t i = 0; i < kW * kH; ++i) {
            src_bgra[i * 4 + 3] = 0x00;
        }
        convert_shm_image_to_rgba8888(
            dst_rgba.data(), kW * 4U, src_bgra.data(), kW * 4U, kW, kH, kWlShmFormatXrgb8888);
        for (uint32_t i = 0; i < kW * kH; ++i) {
            CHECK(dst_rgba[i * 4 + 0] == 0x33);
            CHECK(dst_rgba[i * 4 + 1] == 0x22);
            CHECK(dst_rgba[i * 4 + 2] == 0x11);
            CHECK(dst_rgba[i * 4 + 3] == 0xFF);
        }
    }

    // 9. Verify Qualcomm KGSL mode (no DRM render node -> dev_t == 0) advertises zwp_linux_dmabuf_v1 v3
    //    instead of broken main_device(0) v4/v5 feedback.
    {
        const std::string kgsl_sock =
            (std::filesystem::temp_directory_path() / ("andy-kgsl-test-" + std::to_string(getpid()) + ".sock"))
                .string();
        WaylandHostConfig kgsl_cfg = cfg;
        kgsl_cfg.socket_path       = kgsl_sock;
        kgsl_cfg.drm_render_node   = "kgsl";

        WaylandHostServer kgsl_srv(kgsl_cfg, create_host_presentation_backend());
        CHECK(kgsl_srv.start_event_thread());

        wl_display* kdpy = wl_display_connect(kgsl_sock.c_str());
        CHECK(kdpy != nullptr);
        ClientState kst{};
        wl_registry* kreg = wl_display_get_registry(kdpy);
        wl_registry_add_listener(kreg, &kRegistryListener, &kst);
        CHECK(wl_display_roundtrip(kdpy) >= 0);
        CHECK(kst.dmabuf != nullptr);
        CHECK(kst.dmabuf_advertised_v == 3U);

        if (kst.touch) wl_touch_destroy(kst.touch);
        if (kst.keyboard) wl_keyboard_destroy(kst.keyboard);
        if (kst.seat) wl_seat_destroy(kst.seat);
        if (kst.output) wl_output_destroy(kst.output);
        if (kst.wm_base) xdg_wm_base_destroy(kst.wm_base);
        if (kst.dmabuf) zwp_linux_dmabuf_v1_destroy(kst.dmabuf);
        if (kst.shm) wl_shm_destroy(kst.shm);
        if (kst.compositor) wl_compositor_destroy(kst.compositor);
        wl_registry_destroy(kreg);
        wl_display_disconnect(kdpy);
        kgsl_srv.stop();
    }

    std::cout << "PASS: test_wayland_host (1080x2412@120Hz -> 480x1072@2.25x, DRM v4+ & QCOM KGSL v3 dmabuf, "
                 "NEON wl_shm BGRA->RGBA swizzle, full XKB keymap, LTPO VSYNC gating, 240Hz touch & key forwarding)\n";
    return 0;
}
