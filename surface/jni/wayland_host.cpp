#include "wayland_host.hpp"
#ifdef __ANDROID__
#include <android/log.h>
#endif

#include "linux-dmabuf-unstable-v1-server-protocol.h"
#include "xdg-shell-server-protocol.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <cerrno>
#include <cmath>
#include <cstring>
#include <deque>
#if __has_include(<drm/drm_fourcc.h>)
#include <drm/drm_fourcc.h>
#else
#include <drm_fourcc.h>
#endif
#include <fcntl.h>
#include <functional>
#include <linux/input-event-codes.h>
#include <list>
#include <mutex>
#include <poll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/resource.h>
#include <unistd.h>
#include <vector>
#include <wayland-server.h>

namespace andy::surface {

namespace {

constexpr uint32_t kCompositorVersion    = 6;
constexpr uint32_t kSubcompositorVersion = 1;
constexpr uint32_t kOutputVersion        = 4;
constexpr uint32_t kSeatVersion          = 9;
constexpr uint32_t kXdgWmBaseVersion     = 6;
constexpr uint32_t kLinuxDmabufVersion   = 5;

// Complete Linux evdev + pc+us XKB v1 keymap covering full alphanumeric, punctuation,
// function keys, navigation, modifiers, and hardware volume/power keys for USB-C/BT keyboards
// and all nested Wayland/X11 sessions (KWin, Sway, Phosh, Xwayland, Hyprland).
constexpr const char kMinimalXkbKeymap[] = R"XKB(xkb_keymap {
xkb_keycodes "evdev" {
    minimum = 8;
    maximum = 255;
    <ESC>  = 9;
    <AE01> = 10;  <AE02> = 11;  <AE03> = 12;  <AE04> = 13;
    <AE05> = 14;  <AE06> = 15;  <AE07> = 16;  <AE08> = 17;
    <AE09> = 18;  <AE10> = 19;  <AE11> = 20;  <AE12> = 21;
    <BKSP> = 22;  <TAB>  = 23;
    <AD01> = 24;  <AD02> = 25;  <AD03> = 26;  <AD04> = 27;  <AD05> = 28;
    <AD06> = 29;  <AD07> = 30;  <AD08> = 31;  <AD09> = 32;  <AD10> = 33;
    <AD11> = 34;  <AD12> = 35;  <RTRN> = 36;  <LCTL> = 37;
    <AC01> = 38;  <AC02> = 39;  <AC03> = 40;  <AC04> = 41;  <AC05> = 42;
    <AC06> = 43;  <AC07> = 44;  <AC08> = 45;  <AC09> = 46;  <AC10> = 47;
    <AC11> = 48;  <TLDE> = 49;  <LFSH> = 50;  <BKSL> = 51;
    <AB01> = 52;  <AB02> = 53;  <AB03> = 54;  <AB04> = 55;  <AB05> = 56;
    <AB06> = 57;  <AB07> = 58;  <AB08> = 59;  <AB09> = 60;  <AB10> = 61;
    <RTSH> = 62;  <LALT> = 64;  <SPCE> = 65;  <CAPS> = 66;
    <FK01> = 67;  <FK02> = 68;  <FK03> = 69;  <FK04> = 70;
    <FK05> = 71;  <FK06> = 72;  <FK07> = 73;  <FK08> = 74;
    <FK09> = 75;  <FK10> = 76;  <FK11> = 95;  <FK12> = 96;
    <RCTL> = 105; <RALT> = 108;
    <HOME> = 110; <UP>   = 111; <PGUP> = 112; <LEFT> = 113;
    <RGHT> = 114; <END>  = 115; <DOWN> = 116; <PGDN> = 117;
    <INS>  = 118; <DELE> = 119;
    <MUTE> = 121; <VOL-> = 122; <VOL+> = 123; <POWR> = 124;
    <LWIN> = 133; <RWIN> = 134;
};
xkb_types "complete" {
    virtual_modifiers NumLock,Alt,LevelThree,Super;
    type "ONE_LEVEL" {
        modifiers= none;
        level_name[Level1]= "Any";
    };
    type "TWO_LEVEL" {
        modifiers= Shift;
        map[Shift]= Level2;
        level_name[Level1]= "Base";
        level_name[Level2]= "Shift";
    };
    type "ALPHABETIC" {
        modifiers= Shift+Lock;
        map[Shift]= Level2;
        map[Lock]= Level2;
        level_name[Level1]= "Base";
        level_name[Level2]= "Caps";
    };
};
xkb_compatibility "complete" {
    interpret Any+AnyOf(all) { action= SetMods(modifiers=modMapMods,clearLocks); };
    interpret Caps_Lock+AnyOf(all) { action= LockMods(modifiers=Lock); };
};
xkb_symbols "pc+us" {
    name[group1]= "English (US)";
    key <ESC>  { [ Escape ] };
    key <TLDE> { [ grave, asciitilde ] };
    key <AE01> { [ 1, exclam ] };
    key <AE02> { [ 2, at ] };
    key <AE03> { [ 3, numbersign ] };
    key <AE04> { [ 4, dollar ] };
    key <AE05> { [ 5, percent ] };
    key <AE06> { [ 6, asciicircum ] };
    key <AE07> { [ 7, ampersand ] };
    key <AE08> { [ 8, asterisk ] };
    key <AE09> { [ 9, parenleft ] };
    key <AE10> { [ 0, parenright ] };
    key <AE11> { [ minus, underscore ] };
    key <AE12> { [ equal, plus ] };
    key <BKSP> { [ BackSpace ] };
    key <TAB>  { [ Tab, ISO_Left_Tab ] };
    key <AD01> { [ q, Q ] };
    key <AD02> { [ w, W ] };
    key <AD03> { [ e, E ] };
    key <AD04> { [ r, R ] };
    key <AD05> { [ t, T ] };
    key <AD06> { [ y, Y ] };
    key <AD07> { [ u, U ] };
    key <AD08> { [ i, I ] };
    key <AD09> { [ o, O ] };
    key <AD10> { [ p, P ] };
    key <AD11> { [ bracketleft, braceleft ] };
    key <AD12> { [ bracketright, braceright ] };
    key <RTRN> { [ Return ] };
    key <CAPS> { [ Caps_Lock ] };
    key <AC01> { [ a, A ] };
    key <AC02> { [ s, S ] };
    key <AC03> { [ d, D ] };
    key <AC04> { [ f, F ] };
    key <AC05> { [ g, G ] };
    key <AC06> { [ h, H ] };
    key <AC07> { [ j, J ] };
    key <AC08> { [ k, K ] };
    key <AC09> { [ l, L ] };
    key <AC10> { [ semicolon, colon ] };
    key <AC11> { [ apostrophe, quotedbl ] };
    key <BKSL> { [ backslash, bar ] };
    key <AB01> { [ z, Z ] };
    key <AB02> { [ x, X ] };
    key <AB03> { [ c, C ] };
    key <AB04> { [ v, V ] };
    key <AB05> { [ b, B ] };
    key <AB06> { [ n, N ] };
    key <AB07> { [ m, M ] };
    key <AB08> { [ comma, less ] };
    key <AB09> { [ period, greater ] };
    key <AB10> { [ slash, question ] };
    key <SPCE> { [ space ] };
    key <FK01> { [ F1 ] };  key <FK02> { [ F2 ] };  key <FK03> { [ F3 ] };  key <FK04> { [ F4 ] };
    key <FK05> { [ F5 ] };  key <FK06> { [ F6 ] };  key <FK07> { [ F7 ] };  key <FK08> { [ F8 ] };
    key <FK09> { [ F9 ] };  key <FK10> { [ F10 ] }; key <FK11> { [ F11 ] }; key <FK12> { [ F12 ] };
    key <HOME> { [ Home ] };      key <END>  { [ End ] };
    key <PGUP> { [ Prior ] };     key <PGDN> { [ Next ] };
    key <INS>  { [ Insert ] };    key <DELE> { [ Delete ] };
    key <UP>   { [ Up ] };        key <DOWN> { [ Down ] };
    key <LEFT> { [ Left ] };      key <RGHT> { [ Right ] };
    key <MUTE> { [ XF86AudioMute ] };
    key <VOL-> { [ XF86AudioLowerVolume ] };
    key <VOL+> { [ XF86AudioRaiseVolume ] };
    key <POWR> { [ XF86PowerOff ] };
    key <LCTL> { [ Control_L ] }; key <RCTL> { [ Control_R ] };
    key <LFSH> { [ Shift_L ] };   key <RTSH> { [ Shift_R ] };
    key <LALT> { [ Alt_L ] };     key <RALT> { [ Alt_R ] };
    key <LWIN> { [ Super_L ] };   key <RWIN> { [ Super_R ] };
    modifier_map Shift   { <LFSH>, <RTSH> };
    modifier_map Lock    { <CAPS> };
    modifier_map Control { <LCTL>, <RCTL> };
    modifier_map Mod1    { <LALT>, <RALT> };
    modifier_map Mod4    { <LWIN>, <RWIN> };
};
};
)XKB";

struct FormatModifierPair {
    uint32_t format;
    uint32_t pad;
    uint64_t modifier;
};
static_assert(sizeof(FormatModifierPair) == 16, "zwp_linux_dmabuf_feedback_v1 format_table entry must be 16 bytes");

constexpr std::array<FormatModifierPair, 8> kSupportedDmabufFormats = {{
    {DRM_FORMAT_ABGR8888, 0, DRM_FORMAT_MOD_LINEAR},
    {DRM_FORMAT_ABGR8888, 0, DRM_FORMAT_MOD_INVALID},
    {DRM_FORMAT_XBGR8888, 0, DRM_FORMAT_MOD_LINEAR},
    {DRM_FORMAT_XBGR8888, 0, DRM_FORMAT_MOD_INVALID},
    {DRM_FORMAT_ARGB8888, 0, DRM_FORMAT_MOD_LINEAR},
    {DRM_FORMAT_ARGB8888, 0, DRM_FORMAT_MOD_INVALID},
    {DRM_FORMAT_XRGB8888, 0, DRM_FORMAT_MOD_LINEAR},
    {DRM_FORMAT_XRGB8888, 0, DRM_FORMAT_MOD_INVALID},
}};

bool is_opaque_drm_format(uint32_t format) {
    return format == DRM_FORMAT_XBGR8888 || format == DRM_FORMAT_XRGB8888;
}

bool is_opaque_shm_format(uint32_t format) {
    return format == WL_SHM_FORMAT_XRGB8888 || format == WL_SHM_FORMAT_XBGR8888;
}

int create_sealed_memfd(const char* name, const void* data, size_t size) {
    int fd = memfd_create(name, MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) {
        fd = memfd_create(name, MFD_CLOEXEC);
        if (fd < 0) {
            return -1;
        }
    }
    if (ftruncate(fd, static_cast<off_t>(size)) != 0) {
        close(fd);
        return -1;
    }
    size_t written = 0;
    const auto* ptr = static_cast<const uint8_t*>(data);
    while (written < size) {
        ssize_t n = write(fd, ptr + written, size - written);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            close(fd);
            return -1;
        }
        written += static_cast<size_t>(n);
    }
    (void)lseek(fd, 0, SEEK_SET);
    (void)fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL);

    // Re-open via `/proc/self/fd/<fd>` as strictly `O_RDONLY | O_CLOEXEC` so the passed
    // `struct file` carries only `FMODE_READ` (zero `FMODE_WRITE`). Android SELinux
    // `selinux_file_receive()` checks `file_to_av(file)` on `SCM_RIGHTS` delivery and rejects
    // `O_RDWR` `appdomain_tmpfs` FDs when the receiver only holds `{ getattr map read }`.
    char proc_path[64];
    snprintf(proc_path, sizeof(proc_path), "/proc/self/fd/%d", fd);
    int ro_fd = open(proc_path, O_RDONLY | O_CLOEXEC);
    if (ro_fd >= 0) {
        close(fd);
        return ro_fd;
    }
    return fd;
}

dev_t resolve_drm_dev_id(const std::string& override_path) {
    if (override_path == "none" || override_path == "kgsl") {
        return 0;
    }
    auto stat_dev = [](const char* path) -> dev_t {
        struct stat st {};
        if (path && path[0] != '\0' && stat(path, &st) == 0 && S_ISCHR(st.st_mode)) {
            return st.st_rdev;
        }
        return 0;
    };

    if (!override_path.empty()) {
        return stat_dev(override_path.c_str());
    }
    if (dev_t d = stat_dev("/dev/dri/renderD128"); d != 0) {
        return d;
    }
    if (dev_t d = stat_dev("/dev/dri/card0"); d != 0) {
        return d;
    }
    return 0;
}

struct DmabufBuffer;
struct Surface;
struct Region;
struct XdgSurface;
struct XdgToplevel;
struct FrameCallbackEntry;
struct Subsurface;

struct DmabufParams {
    WaylandHostServer::Impl* host = nullptr;
    DmabufDescriptor         desc{};
    std::array<bool, 4>      plane_set{false, false, false, false};
    bool                     used = false;

    ~DmabufParams() {
        for (auto& p : desc.planes) {
            if (p.fd >= 0) {
                close(p.fd);
                p.fd = -1;
            }
        }
    }
};

struct DmabufBuffer {
    WaylandHostServer::Impl* host     = nullptr;
    wl_resource*             resource = nullptr;
    DmabufDescriptor         desc{};

    ~DmabufBuffer() {
        for (auto& p : desc.planes) {
            if (p.fd >= 0) {
                close(p.fd);
                p.fd = -1;
            }
        }
    }
};

struct Region {
    int32_t x      = 0;
    int32_t y      = 0;
    int32_t width  = 0;
    int32_t height = 0;
    bool    valid  = false;
};

struct FrameCallbackEntry {
    wl_resource* resource = nullptr;
    Surface*     surface  = nullptr;
    wl_listener  destroy_listener{};
};

struct Subsurface {
    wl_resource* resource = nullptr;
    Surface*     surface  = nullptr;
    Surface*     parent   = nullptr;
    int32_t      x        = 0;
    int32_t      y        = 0;
    bool         sync     = true;
};

struct Surface {
    WaylandHostServer::Impl* host     = nullptr;
    wl_resource*             resource = nullptr;

    // Pending double-buffered state
    wl_resource*                     pending_buffer     = nullptr;
    wl_listener                      pending_buf_listen{};
    bool                             pending_buf_hooked = false;
    bool                             pending_buffer_set = false;
    bool                             pending_opaque_set = false;
    Region                           pending_opaque{};
    int32_t                          pending_scale      = 1;
    std::vector<FrameCallbackEntry*> pending_callbacks;

    // Committed state
    bool                             mapped             = false;
    bool                             is_cursor_surface  = false;
    bool                             is_subsurface      = false;
    uint32_t                         subsurface_count   = 0;
    uint32_t                         width              = 0;
    uint32_t                         height             = 0;
    uint32_t                         committed_format   = 0;
    bool                             committed_is_dmabuf = false;
    bool                             opaque_region_full = false;
    int32_t                          buffer_scale       = 1;
    std::vector<FrameCallbackEntry*> active_callbacks;

    XdgSurface*                      xdg_surface        = nullptr;
    Subsurface*                      subsurface         = nullptr;

    void clear_pending_buffer();
    void clear_callbacks(std::vector<FrameCallbackEntry*>& list);
};

struct XdgSurface {
    WaylandHostServer::Impl* host               = nullptr;
    wl_resource*             resource           = nullptr;
    Surface*                 surface            = nullptr;
    XdgToplevel*             toplevel           = nullptr;
    bool                     initial_configured = false;
    uint32_t                 last_configure_serial = 0;
    uint32_t                 acked_serial          = 0;
};

struct XdgToplevel {
    WaylandHostServer::Impl* host        = nullptr;
    wl_resource*             resource    = nullptr;
    XdgSurface*              xdg_surface = nullptr;
    std::string              title;
    std::string              app_id;
    bool                     fullscreen  = true;
};

struct PendingCommand {
    enum class Kind {
        Vsync,
        TouchBatch,
        Key,
        Geometry,
        BufferRelease,
        Stop,
    };

    Kind                     kind          = Kind::Vsync;
    uint64_t                 frame_time_ns = 0;
    std::vector<TouchSample> touches;
    uint32_t                 scancode      = 0;
    bool                     pressed       = false;
    uint32_t                 time_ms       = 0;
    uint32_t                 width         = 0;
    uint32_t                 height        = 0;
    uint32_t                 refresh_mhz   = 0;
    float                    scale         = 1.0f;
    uint32_t                 cutout_top_px = 0;
    std::function<void()>    release_fn;
};

struct ReleaseBridge {
    std::mutex               mu;
    WaylandHostServer::Impl* host = nullptr;
};

struct PendingFenceRelease {
    WaylandHostServer::Impl* host     = nullptr;
    wl_event_source*         source   = nullptr;
    int                      fence_fd = -1;
    std::function<void()>    on_ready;
};

} // namespace

struct WaylandHostServer::Impl {
    WaylandHostConfig                     config;
    std::unique_ptr<IPresentationBackend> backend;

    wl_display*                           display          = nullptr;
    wl_event_loop*                        event_loop       = nullptr;
    wl_event_source*                      wakeup_source    = nullptr;
    int                                   wakeup_fd        = -1;
    int                                   listen_fd        = -1;
    bool                                  owns_socket_file = false;

    wl_global*                            compositor_global    = nullptr;
    wl_global*                            subcompositor_global = nullptr;
    wl_global*                            output_global        = nullptr;
    wl_global*                            seat_global          = nullptr;
    wl_global*                            xdg_wm_base_global   = nullptr;
    wl_global*                            dmabuf_global        = nullptr;

    wl_listener                           client_created_listener{};

    std::vector<Surface*>                 surfaces;
    std::vector<wl_resource*>             output_resources;
    std::vector<wl_resource*>             seat_resources;
    std::vector<wl_resource*>             touch_resources;
    std::vector<wl_resource*>             keyboard_resources;
    std::vector<wl_resource*>             pointer_resources;

    Surface*                              focused_surface   = nullptr;
    Surface*                              keyboard_entered  = nullptr;
    Surface*                              touch_target      = nullptr;
    std::vector<int32_t>                  active_touch_ids;
    uint32_t                              mods_depressed    = 0;
    uint32_t                              mods_locked       = 0;
    uint64_t                              last_vsync_ns     = 0;
    uint64_t                              last_vsync_mono_ns = 0;
    uint64_t                              last_fired_vsync_ns = 0;

    std::atomic<bool>                     active{true};
    std::atomic<bool>                     running{false};
    std::atomic<bool>                     direct_passthrough{false};
    std::atomic<uint64_t>                 pending_frame_callbacks{0};
    std::atomic<uint64_t>                 clients_connected{0};
    std::atomic<uint64_t>                 active_clients{0};
    std::atomic<uint64_t>                 xdg_toplevels_created{0};
    std::atomic<uint64_t>                 vsync_ticks{0};
    std::atomic<uint64_t>                 frame_callbacks_fired{0};
    std::atomic<uint64_t>                 touch_events_dispatched{0};
    std::atomic<uint64_t>                 key_events_dispatched{0};
    uint64_t                              frame_seq{0};

    std::mutex                            cmd_mutex;
    std::deque<PendingCommand>            cmd_queue;
    std::mutex                            cb_mutex;
    std::function<void()>                 on_frame_requested_cb;
    std::function<void(uint64_t)>         on_clients_changed_cb;
    std::function<void()>                 on_event_thread_start_cb;
    std::function<void()>                 on_event_thread_exit_cb;

    std::thread                           event_thread;
    std::atomic<bool>                     event_thread_running{false};
    std::thread::id                       event_thread_id{};
    std::shared_ptr<ReleaseBridge>        release_bridge{new ReleaseBridge()};
    std::vector<PendingFenceRelease*>     pending_fences;

    void notify_wakeup() {
        if (wakeup_fd >= 0) {
            uint64_t one = 1;
            ssize_t  rc  = write(wakeup_fd, &one, sizeof(one));
            (void)rc;
        }
    }

    void enqueue_command(PendingCommand&& cmd) {
        {
            std::lock_guard<std::mutex> lock(cmd_mutex);
            cmd_queue.push_back(std::move(cmd));
        }
        notify_wakeup();
    }

    void notify_frame_requested() {
        std::function<void()> cb;
        {
            std::lock_guard<std::mutex> lock(cb_mutex);
            cb = on_frame_requested_cb;
        }
        if (cb) {
            cb();
        }
    }

    void notify_clients_changed(uint64_t remaining) {
        std::function<void(uint64_t)> cb;
        {
            std::lock_guard<std::mutex> lock(cb_mutex);
            cb = on_clients_changed_cb;
        }
        if (cb && running.load(std::memory_order_acquire)) {
            cb(remaining);
        }
    }

    void recompute_pending_callbacks() {
        uint64_t total = 0;
        for (const auto* s : surfaces) {
            total += s->active_callbacks.size();
        }
        pending_frame_callbacks.store(total, std::memory_order_release);
    }

    void recompute_focus_and_passthrough() {
        Surface* top_toplevel      = nullptr;
        uint32_t mapped_toplevels  = 0;
        uint32_t mapped_subsurfaces = 0;

        for (auto* s : surfaces) {
            if (!s->mapped || s->is_cursor_surface) {
                continue;
            }
            if (s->is_subsurface) {
                mapped_subsurfaces++;
            } else if (s->xdg_surface && s->xdg_surface->toplevel) {
                mapped_toplevels++;
                top_toplevel = s;
            }
        }

        if (top_toplevel) {
            focused_surface = top_toplevel;
        } else if (focused_surface && !focused_surface->mapped) {
            focused_surface = nullptr;
        }

        if (keyboard_entered && keyboard_entered != focused_surface && keyboard_entered->resource && display) {
            wl_client*     prev_client  = wl_resource_get_client(keyboard_entered->resource);
            const uint32_t leave_serial = wl_display_next_serial(display);
            for (auto* res : keyboard_resources) {
                if (wl_resource_get_client(res) == prev_client) {
                    wl_keyboard_send_leave(res, leave_serial, keyboard_entered->resource);
                }
            }
            keyboard_entered = nullptr;
        }

        bool passthrough = false;
        if (mapped_toplevels == 1 && mapped_subsurfaces == 0 && top_toplevel != nullptr &&
            top_toplevel->subsurface_count == 0) {
            const bool covers_output =
                top_toplevel->width >= config.physical_width &&
                top_toplevel->height >= config.physical_height;
            const bool format_opaque = top_toplevel->committed_is_dmabuf
                                           ? is_opaque_drm_format(top_toplevel->committed_format)
                                           : is_opaque_shm_format(top_toplevel->committed_format);
            const bool is_opaque = format_opaque || top_toplevel->opaque_region_full;
            passthrough          = covers_output && is_opaque;
        }
        direct_passthrough.store(passthrough, std::memory_order_release);
    }

    void send_toplevel_configure(XdgToplevel* toplevel) {
        if (!toplevel || !toplevel->xdg_surface) {
            return;
        }
        wl_array states{};
        wl_array_init(&states);
        if (auto* st = static_cast<uint32_t*>(wl_array_add(&states, sizeof(uint32_t)))) {
            *st = XDG_TOPLEVEL_STATE_FULLSCREEN;
        }
        if (auto* st = static_cast<uint32_t*>(wl_array_add(&states, sizeof(uint32_t)))) {
            *st = XDG_TOPLEVEL_STATE_ACTIVATED;
        }

        const int32_t w = static_cast<int32_t>(config.physical_width);
        const int32_t h = static_cast<int32_t>(config.physical_height);
        xdg_toplevel_send_configure(toplevel->resource, w, h, &states);
        wl_array_release(&states);

        const uint32_t serial                   = wl_display_next_serial(display);
        toplevel->xdg_surface->last_configure_serial = serial;
        toplevel->xdg_surface->initial_configured    = true;
        xdg_surface_send_configure(toplevel->xdg_surface->resource, serial);
    }

    void send_dmabuf_feedback(wl_resource* feedback_res) {
        const size_t table_bytes = kSupportedDmabufFormats.size() * sizeof(FormatModifierPair);
        int table_fd = create_sealed_memfd(
            "andy-dmabuf-table", kSupportedDmabufFormats.data(), table_bytes);
        if (table_fd >= 0) {
            zwp_linux_dmabuf_feedback_v1_send_format_table(
                feedback_res, table_fd, static_cast<uint32_t>(table_bytes));
            close(table_fd);
        }

        const dev_t dev_id = resolve_drm_dev_id(config.drm_render_node);
        wl_array    dev_arr{};
        wl_array_init(&dev_arr);
        if (auto* dst = wl_array_add(&dev_arr, sizeof(dev_t))) {
            std::memcpy(dst, &dev_id, sizeof(dev_t));
        }

        zwp_linux_dmabuf_feedback_v1_send_main_device(feedback_res, &dev_arr);
        zwp_linux_dmabuf_feedback_v1_send_tranche_target_device(feedback_res, &dev_arr);
        zwp_linux_dmabuf_feedback_v1_send_tranche_flags(
            feedback_res, ZWP_LINUX_DMABUF_FEEDBACK_V1_TRANCHE_FLAGS_SCANOUT);

        wl_array indices{};
        wl_array_init(&indices);
        for (uint16_t i = 0; i < kSupportedDmabufFormats.size(); ++i) {
            if (auto* slot = static_cast<uint16_t*>(wl_array_add(&indices, sizeof(uint16_t)))) {
                *slot = i;
            }
        }
        zwp_linux_dmabuf_feedback_v1_send_tranche_formats(feedback_res, &indices);
        zwp_linux_dmabuf_feedback_v1_send_tranche_done(feedback_res);
        zwp_linux_dmabuf_feedback_v1_send_done(feedback_res);

        wl_array_release(&indices);
        wl_array_release(&dev_arr);
    }

    bool process_vsync_on_loop(uint64_t frame_time_ns) {
        vsync_ticks.fetch_add(1, std::memory_order_relaxed);
        last_vsync_ns = frame_time_ns;
        {
            struct timespec ts {};
            clock_gettime(CLOCK_MONOTONIC, &ts);
            last_vsync_mono_ns = static_cast<uint64_t>(ts.tv_sec) * 1000000000ULL + static_cast<uint64_t>(ts.tv_nsec);
        }
        if (!active.load(std::memory_order_acquire)) {
            return false;
        }

        const uint32_t time_ms = static_cast<uint32_t>(frame_time_ns / 1000000ULL);
        bool fired_any = false;
        for (auto* s : surfaces) {
            if (s->active_callbacks.empty()) {
                continue;
            }
            auto callbacks = std::move(s->active_callbacks);
            s->active_callbacks.clear();
            for (auto* entry : callbacks) {
                if (!entry || !entry->resource) {
                    continue;
                }
                wl_list_remove(&entry->destroy_listener.link);
                wl_callback_send_done(entry->resource, time_ms);
                wl_resource_set_user_data(entry->resource, nullptr);
                wl_resource_destroy(entry->resource);
                delete entry;
                frame_callbacks_fired.fetch_add(1, std::memory_order_relaxed);
                fired_any = true;
            }
        }
        if (fired_any) {
            last_fired_vsync_ns = frame_time_ns;
        }

        recompute_pending_callbacks();
        if (display) {
            wl_display_flush_clients(display);
        }
        return pending_frame_callbacks.load(std::memory_order_acquire) > 0;
    }

    void process_touch_batch_on_loop(const TouchSample* samples, size_t count) {
        if (!samples || count == 0 || touch_resources.empty()) {
            return;
        }
        auto resolve_surface = [&]() -> Surface* {
            if (focused_surface) {
                return focused_surface;
            }
            for (auto* s : surfaces) {
                if (s->mapped && !s->is_cursor_surface) {
                    return s;
                }
            }
            return nullptr;
        };

        Surface* target = touch_target ? touch_target : resolve_surface();
        if (!target) {
            return;
        }

        wl_client* target_client = wl_resource_get_client(target->resource);
        uint32_t   last_time_ms  = samples[0].time_ms;
        bool       frame_pending = false;

        auto flush_touch_frame = [&]() {
            if (!frame_pending) {
                return;
            }
            for (auto* res : touch_resources) {
                if (wl_resource_get_client(res) == target_client) {
                    wl_touch_send_frame(res);
                }
            }
            frame_pending = false;
        };

        for (size_t i = 0; i < count; ++i) {
            const auto& ev = samples[i];
            if (ev.type == TouchEventType::Down && active_touch_ids.empty()) {
                Surface* next_target = resolve_surface();
                if (!next_target) {
                    continue;
                }
                if (next_target != target) {
                    flush_touch_frame();
                    target        = next_target;
                    target_client = wl_resource_get_client(target->resource);
                }
                touch_target = target;
            }

            if (frame_pending && ev.time_ms != last_time_ms) {
                flush_touch_frame();
            }
            last_time_ms = ev.time_ms;

            const double     inv_scale = 1.0 / static_cast<double>(std::max(1, target->buffer_scale));
            const wl_fixed_t fx        = wl_fixed_from_double(static_cast<double>(ev.x) * inv_scale);
            const wl_fixed_t fy        = wl_fixed_from_double(static_cast<double>(ev.y) * inv_scale);

            for (auto* res : touch_resources) {
                if (wl_resource_get_client(res) != target_client) {
                    continue;
                }
                switch (ev.type) {
                    case TouchEventType::Down: {
                        const uint32_t serial = wl_display_next_serial(display);
                        wl_touch_send_down(res, serial, ev.time_ms, target->resource, ev.id, fx, fy);
                        frame_pending = true;
                        break;
                    }
                    case TouchEventType::Move: {
                        wl_touch_send_motion(res, ev.time_ms, ev.id, fx, fy);
                        frame_pending = true;
                        break;
                    }
                    case TouchEventType::Up: {
                        const uint32_t serial = wl_display_next_serial(display);
                        wl_touch_send_up(res, serial, ev.time_ms, ev.id);
                        frame_pending = true;
                        break;
                    }
                    case TouchEventType::Cancel: {
                        wl_touch_send_cancel(res);
                        frame_pending = false;
                        break;
                    }
                }
            }

            switch (ev.type) {
                case TouchEventType::Down:
                    if (std::find(active_touch_ids.begin(), active_touch_ids.end(), ev.id) == active_touch_ids.end()) {
                        active_touch_ids.push_back(ev.id);
                    }
                    touch_target = target;
                    break;
                case TouchEventType::Up:
                    active_touch_ids.erase(
                        std::remove(active_touch_ids.begin(), active_touch_ids.end(), ev.id),
                        active_touch_ids.end());
                    if (active_touch_ids.empty()) {
                        touch_target = nullptr;
                    }
                    break;
                case TouchEventType::Cancel:
                    active_touch_ids.clear();
                    touch_target = nullptr;
                    break;
                case TouchEventType::Move:
                    break;
            }
            touch_events_dispatched.fetch_add(1, std::memory_order_relaxed);
        }

        flush_touch_frame();
        if (display) {
            wl_display_flush_clients(display);
        }
    }

    void process_key_on_loop(uint32_t scancode, bool pressed, uint32_t time_ms) {
        if (keyboard_resources.empty()) {
            return;
        }
        Surface* target = focused_surface;
        if (!target) {
            for (auto* s : surfaces) {
                if (s->mapped && !s->is_cursor_surface) {
                    target = s;
                    break;
                }
            }
        }
        if (!target) {
            return;
        }

        wl_client* target_client = wl_resource_get_client(target->resource);
        if (keyboard_entered != target) {
            if (keyboard_entered && keyboard_entered->resource) {
                wl_client*     prev_client  = wl_resource_get_client(keyboard_entered->resource);
                const uint32_t leave_serial = wl_display_next_serial(display);
                for (auto* res : keyboard_resources) {
                    if (wl_resource_get_client(res) == prev_client) {
                        wl_keyboard_send_leave(res, leave_serial, keyboard_entered->resource);
                    }
                }
            }
            wl_array keys{};
            wl_array_init(&keys);
            const uint32_t enter_serial = wl_display_next_serial(display);
            const uint32_t mods_serial  = wl_display_next_serial(display);
            for (auto* res : keyboard_resources) {
                if (wl_resource_get_client(res) == target_client) {
                    wl_keyboard_send_enter(res, enter_serial, target->resource, &keys);
                    wl_keyboard_send_modifiers(res, mods_serial, mods_depressed, 0, mods_locked, 0);
                }
            }
            wl_array_release(&keys);
            keyboard_entered = target;
        }

        const uint32_t serial = wl_display_next_serial(display);
        const uint32_t state  = pressed ? WL_KEYBOARD_KEY_STATE_PRESSED : WL_KEYBOARD_KEY_STATE_RELEASED;
        for (auto* res : keyboard_resources) {
            if (wl_resource_get_client(res) == target_client) {
                wl_keyboard_send_key(res, serial, time_ms, scancode, state);
            }
        }

        const uint32_t prev_depressed = mods_depressed;
        const uint32_t prev_locked    = mods_locked;
        uint32_t       mod_bit        = 0;
        switch (scancode) {
            case KEY_LEFTSHIFT:
            case KEY_RIGHTSHIFT: mod_bit = 1U << 0; break;
            case KEY_CAPSLOCK:
                if (pressed) {
                    mods_locked ^= (1U << 1);
                }
                break;
            case KEY_LEFTCTRL:
            case KEY_RIGHTCTRL: mod_bit = 1U << 2; break;
            case KEY_LEFTALT:
            case KEY_RIGHTALT: mod_bit = 1U << 3; break;
            case KEY_LEFTMETA:
            case KEY_RIGHTMETA: mod_bit = 1U << 6; break;
            default: break;
        }
        if (mod_bit != 0) {
            if (pressed) {
                mods_depressed |= mod_bit;
            } else {
                mods_depressed &= ~mod_bit;
            }
        }
        if (mods_depressed != prev_depressed || mods_locked != prev_locked) {
            const uint32_t mods_serial = wl_display_next_serial(display);
            for (auto* res : keyboard_resources) {
                if (wl_resource_get_client(res) == target_client) {
                    wl_keyboard_send_modifiers(res, mods_serial, mods_depressed, 0, mods_locked, 0);
                }
            }
        }

        key_events_dispatched.fetch_add(1, std::memory_order_relaxed);
        if (display) {
            wl_display_flush_clients(display);
        }
    }

    void process_geometry_on_loop(uint32_t width, uint32_t height, uint32_t refresh_mhz, float scale, uint32_t cutout_top_px) {
        config.physical_width   = width;
        config.physical_height  = height;
        config.refresh_rate_mhz = refresh_mhz;
        config.logical_scale    = scale;
        config.cutout_top_px    = cutout_top_px;
        if (backend) {
            backend->set_geometry(width, height, refresh_mhz, scale, cutout_top_px);
        }

        for (auto* out_res : output_resources) {
            wl_output_send_mode(
                out_res,
                WL_OUTPUT_MODE_CURRENT | WL_OUTPUT_MODE_PREFERRED,
                static_cast<int32_t>(width),
                static_cast<int32_t>(height),
                static_cast<int32_t>(refresh_mhz));
            if (wl_resource_get_version(out_res) >= WL_OUTPUT_SCALE_SINCE_VERSION) {
                wl_output_send_scale(out_res, std::max(1, static_cast<int32_t>(std::floor(scale))));
            }
            if (wl_resource_get_version(out_res) >= WL_OUTPUT_DONE_SINCE_VERSION) {
                wl_output_send_done(out_res);
            }
        }

        for (auto* s : surfaces) {
            if (s->xdg_surface && s->xdg_surface->toplevel) {
                send_toplevel_configure(s->xdg_surface->toplevel);
            }
        }
        recompute_focus_and_passthrough();
        if (display) {
            wl_display_flush_clients(display);
        }
    }

    void drain_commands() {
        std::deque<PendingCommand> local;
        {
            std::lock_guard<std::mutex> lock(cmd_mutex);
            local.swap(cmd_queue);
        }
        // Deliver queued TouchBatch / Key / Geometry / BufferRelease commands BEFORE Vsync
        // ticks in the same batch so the compositor always receives the latest VSYNC-resampled
        // touch position before wl_callback.done wakes the next frame render (eliminates
        // 0 -> 2x dy touch/VSYNC phase jitter when Choreographer.doFrame races InputEvent).
        uint64_t pending_vsync_ns = 0;
        bool     has_vsync        = false;
        for (auto& cmd : local) {
            switch (cmd.kind) {
                case PendingCommand::Kind::Vsync:
                    pending_vsync_ns = cmd.frame_time_ns;
                    has_vsync        = true;
                    break;
                case PendingCommand::Kind::TouchBatch:
                    process_touch_batch_on_loop(cmd.touches.data(), cmd.touches.size());
                    break;
                case PendingCommand::Kind::Key:
                    process_key_on_loop(cmd.scancode, cmd.pressed, cmd.time_ms);
                    break;
                case PendingCommand::Kind::Geometry:
                    process_geometry_on_loop(cmd.width, cmd.height, cmd.refresh_mhz, cmd.scale, cmd.cutout_top_px);
                    break;
                case PendingCommand::Kind::BufferRelease:
                    if (cmd.release_fn) {
                        cmd.release_fn();
                    }
                    break;
                case PendingCommand::Kind::Stop:
                    running.store(false, std::memory_order_release);
                    break;
            }
        }
        if (has_vsync) {
            (void)process_vsync_on_loop(pending_vsync_ns);
        }
    }
};

namespace {

void on_pending_buffer_destroyed(wl_listener* listener, void* /*data*/) {
    Surface* s = wl_container_of(listener, s, pending_buf_listen);
    if (!s) {
        return;
    }
    s->pending_buffer     = nullptr;
    s->pending_buf_hooked = false;
}

void Surface::clear_pending_buffer() {
    if (pending_buf_hooked) {
        wl_list_remove(&pending_buf_listen.link);
        pending_buf_hooked = false;
    }
    pending_buffer = nullptr;
}

void on_frame_callback_destroyed(wl_listener* listener, void* /*data*/) {
    FrameCallbackEntry* entry = wl_container_of(listener, entry, destroy_listener);
    if (!entry) {
        return;
    }
    if (entry->surface) {
        auto erase_from = [&](std::vector<FrameCallbackEntry*>& vec) {
            vec.erase(std::remove(vec.begin(), vec.end(), entry), vec.end());
        };
        erase_from(entry->surface->pending_callbacks);
        erase_from(entry->surface->active_callbacks);
        if (entry->surface->host) {
            entry->surface->host->recompute_pending_callbacks();
        }
    }
    delete entry;
}

void Surface::clear_callbacks(std::vector<FrameCallbackEntry*>& list) {
    auto copy = std::move(list);
    list.clear();
    for (auto* entry : copy) {
        if (!entry) {
            continue;
        }
        wl_list_remove(&entry->destroy_listener.link);
        if (entry->resource) {
            wl_resource_set_user_data(entry->resource, nullptr);
        }
        delete entry;
    }
}

struct ClientDestroyHook {
    WaylandHostServer::Impl* host = nullptr;
    wl_listener              destroy_listener{};
};

void on_client_destroyed(wl_listener* listener, void* /*data*/) {
    ClientDestroyHook* hook = wl_container_of(listener, hook, destroy_listener);
    if (!hook) {
        return;
    }
    WaylandHostServer::Impl* host = hook->host;
    wl_list_remove(&hook->destroy_listener.link);
    delete hook;
    if (host) {
        const uint64_t prev = host->active_clients.fetch_sub(1, std::memory_order_acq_rel);
        const uint64_t remaining = prev > 0 ? (prev - 1) : 0;
        host->notify_clients_changed(remaining);
    }
}

void on_client_created(wl_listener* listener, void* data) {
    WaylandHostServer::Impl* host = wl_container_of(listener, host, client_created_listener);
    if (!host) {
        return;
    }
    host->clients_connected.fetch_add(1, std::memory_order_relaxed);
    const uint64_t count = host->active_clients.fetch_add(1, std::memory_order_acq_rel) + 1;
    if (auto* client = static_cast<wl_client*>(data)) {
        const int client_fd = wl_client_get_fd(client);
        if (client_fd >= 0) {
            constexpr int kWaylandSockBuf = 4 * 1024 * 1024;
            (void)setsockopt(client_fd, SOL_SOCKET, SO_SNDBUF, &kWaylandSockBuf, sizeof(kWaylandSockBuf));
            (void)setsockopt(client_fd, SOL_SOCKET, SO_RCVBUF, &kWaylandSockBuf, sizeof(kWaylandSockBuf));
        }
        auto* hook = new ClientDestroyHook{};
        hook->host = host;
        hook->destroy_listener.notify = on_client_destroyed;
        wl_client_add_destroy_listener(client, &hook->destroy_listener);
    }
    host->notify_clients_changed(count);
}

int on_release_fence_readable(int /*fd*/, uint32_t /*mask*/, void* data) {
    auto* item = static_cast<PendingFenceRelease*>(data);
    if (!item) {
        return 0;
    }
    auto* host = item->host;
    if (item->source) {
        wl_event_source_remove(item->source);
        item->source = nullptr;
    }
    if (item->fence_fd >= 0) {
        close(item->fence_fd);
        item->fence_fd = -1;
    }
    if (host) {
        auto& vec = host->pending_fences;
        vec.erase(std::remove(vec.begin(), vec.end(), item), vec.end());
    }
    if (item->on_ready) {
        item->on_ready();
    }
    if (host && host->display) {
        wl_display_flush_clients(host->display);
    }
    delete item;
    return 0;
}

int on_wakeup_fd_readable(int fd, uint32_t /*mask*/, void* data) {
    uint64_t val = 0;
    while (read(fd, &val, sizeof(val)) > 0) {
    }
    auto* host = static_cast<WaylandHostServer::Impl*>(data);
    if (host) {
        host->drain_commands();
        if (host->display) {
            wl_display_flush_clients(host->display);
        }
    }
    return 0;
}

// ============================================================================
// wl_region
// ============================================================================
void region_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

void region_add(wl_client* /*client*/, wl_resource* resource, int32_t x, int32_t y, int32_t width, int32_t height) {
    auto* r = static_cast<Region*>(wl_resource_get_user_data(resource));
    if (!r || width <= 0 || height <= 0) {
        return;
    }
    if (!r->valid) {
        r->x      = x;
        r->y      = y;
        r->width  = width;
        r->height = height;
        r->valid  = true;
    } else {
        const int32_t x1 = std::min(r->x, x);
        const int32_t y1 = std::min(r->y, y);
        const int32_t x2 = std::max(r->x + r->width, x + width);
        const int32_t y2 = std::max(r->y + r->height, y + height);
        r->x             = x1;
        r->y             = y1;
        r->width         = x2 - x1;
        r->height        = y2 - y1;
    }
}

void region_subtract(wl_client* /*client*/, wl_resource* resource, int32_t /*x*/, int32_t /*y*/, int32_t /*width*/, int32_t /*height*/) {
    auto* r = static_cast<Region*>(wl_resource_get_user_data(resource));
    if (r) {
        r->valid  = false;
        r->width  = 0;
        r->height = 0;
    }
}

constexpr struct wl_region_interface kRegionImpl = {
    .destroy  = region_destroy,
    .add      = region_add,
    .subtract = region_subtract,
};

void region_resource_destroy(wl_resource* resource) {
    delete static_cast<Region*>(wl_resource_get_user_data(resource));
}

// ============================================================================
// wl_buffer (for dmabuf buffers)
// ============================================================================
void dmabuf_wl_buffer_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

constexpr struct wl_buffer_interface kDmabufBufferImpl = {
    .destroy = dmabuf_wl_buffer_destroy,
};

void dmabuf_wl_buffer_resource_destroy(wl_resource* resource) {
    auto* buf = static_cast<DmabufBuffer*>(wl_resource_get_user_data(resource));
    if (buf) {
        if (buf->host && buf->host->backend) {
            buf->host->backend->on_dmabuf_destroyed(buf->desc);
        }
        delete buf;
    }
}

bool is_dmabuf_buffer_resource(wl_resource* resource) {
    return resource && wl_resource_instance_of(resource, &wl_buffer_interface, &kDmabufBufferImpl);
}

// ============================================================================
// wl_surface
// ============================================================================
void surface_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

void surface_attach(wl_client* /*client*/, wl_resource* resource, wl_resource* buffer, int32_t /*x*/, int32_t /*y*/) {
    auto* s = static_cast<Surface*>(wl_resource_get_user_data(resource));
    if (!s) {
        return;
    }
    s->clear_pending_buffer();
    s->pending_buffer     = buffer;
    s->pending_buffer_set = true;
    if (buffer) {
        s->pending_buf_listen.notify = on_pending_buffer_destroyed;
        wl_resource_add_destroy_listener(buffer, &s->pending_buf_listen);
        s->pending_buf_hooked = true;
    }
}

void surface_damage(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*x*/, int32_t /*y*/, int32_t /*width*/, int32_t /*height*/) {}

void surface_frame(wl_client* client, wl_resource* resource, uint32_t callback_id) {
    auto* s = static_cast<Surface*>(wl_resource_get_user_data(resource));
    if (!s) {
        return;
    }
    wl_resource* cb_res = wl_resource_create(client, &wl_callback_interface, 1, callback_id);
    if (!cb_res) {
        wl_client_post_no_memory(client);
        return;
    }
    auto* entry                  = new FrameCallbackEntry();
    entry->resource              = cb_res;
    entry->surface               = s;
    entry->destroy_listener.notify = on_frame_callback_destroyed;
    wl_resource_set_user_data(cb_res, entry);
    wl_resource_add_destroy_listener(cb_res, &entry->destroy_listener);
    s->pending_callbacks.push_back(entry);
}

void surface_set_opaque_region(wl_client* /*client*/, wl_resource* resource, wl_resource* region_res) {
    auto* s = static_cast<Surface*>(wl_resource_get_user_data(resource));
    if (!s) {
        return;
    }
    s->pending_opaque_set = true;
    if (region_res) {
        const auto* r     = static_cast<Region*>(wl_resource_get_user_data(region_res));
        s->pending_opaque = r ? *r : Region{};
    } else {
        s->pending_opaque = Region{};
    }
}

void surface_set_input_region(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*region_res*/) {}

void surface_commit(wl_client* /*client*/, wl_resource* resource) {
    auto* s = static_cast<Surface*>(wl_resource_get_user_data(resource));
    if (!s || !s->host) {
        return;
    }
    auto* host = s->host;

    s->buffer_scale = std::max(1, s->pending_scale);
    bool frame_requested = false;

    // Move pending frame callbacks to active VSYNC-gated list, or fire immediately if a VSYNC
    // tick just elapsed while the nested compositor was finishing this frame (eliminating the
    // 1-VSYNC phase-beat drop where commits landing slightly past Choreographer.doFrame would
    // otherwise wait an extra full refresh period).
    if (!s->pending_callbacks.empty()) {
        uint64_t mono_now_ns = 0;
        {
            struct timespec ts {};
            clock_gettime(CLOCK_MONOTONIC, &ts);
            mono_now_ns = static_cast<uint64_t>(ts.tv_sec) * 1000000000ULL + static_cast<uint64_t>(ts.tv_nsec);
        }
        const uint64_t refresh_mhz = host->config.refresh_rate_mhz > 0 ? host->config.refresh_rate_mhz : 120000ULL;
        const uint64_t period_ns   = 1000000000000ULL / refresh_mhz;
        const bool vsync_is_fresh  =
            host->last_vsync_mono_ns > 0 &&
            mono_now_ns >= host->last_vsync_mono_ns &&
            (mono_now_ns - host->last_vsync_mono_ns) < period_ns;
        const bool catchup_unclaimed_vsync =
            host->active.load(std::memory_order_acquire) &&
            host->last_vsync_ns > 0 &&
            host->last_vsync_ns != host->last_fired_vsync_ns &&
            vsync_is_fresh;
        if (catchup_unclaimed_vsync) {
            const uint32_t time_ms = static_cast<uint32_t>(host->last_vsync_ns / 1000000ULL);
            auto callbacks = std::move(s->pending_callbacks);
            s->pending_callbacks.clear();
            for (auto* entry : callbacks) {
                if (!entry || !entry->resource) {
                    continue;
                }
                wl_list_remove(&entry->destroy_listener.link);
                wl_callback_send_done(entry->resource, time_ms);
                wl_resource_set_user_data(entry->resource, nullptr);
                wl_resource_destroy(entry->resource);
                delete entry;
                host->frame_callbacks_fired.fetch_add(1, std::memory_order_relaxed);
            }
            host->last_fired_vsync_ns = host->last_vsync_ns;
            host->recompute_pending_callbacks();
            if (host->display) {
                wl_display_flush_clients(host->display);
            }
            frame_requested = true;
        } else {
            for (auto* cb : s->pending_callbacks) {
                s->active_callbacks.push_back(cb);
            }
            s->pending_callbacks.clear();
            host->recompute_pending_callbacks();
            frame_requested = true;
        }
    }

    // Initial xdg_toplevel commit (before first configure, no non-null buffer attached;
    // clients like Aquamarine explicitly call wl_surface.attach(nil, 0, 0) before commit).
    if (s->xdg_surface && s->xdg_surface->toplevel && !s->xdg_surface->initial_configured &&
        (!s->pending_buffer_set || s->pending_buffer == nullptr)) {
        s->pending_buffer_set = false;
        host->send_toplevel_configure(s->xdg_surface->toplevel);
        wl_display_flush_clients(host->display);
        if (frame_requested) {
            host->notify_frame_requested();
        }
        return;
    }

    if (s->pending_buffer_set) {
        wl_resource* buf      = s->pending_buffer;
        s->pending_buffer_set = false;
        s->clear_pending_buffer();

        if (!buf) {
            s->mapped = false;
            s->width  = 0;
            s->height = 0;
            host->recompute_focus_and_passthrough();
            if (frame_requested) {
                host->notify_frame_requested();
            }
            return;
        }

        PresentFrameRequest req{};
        req.frame_seq = ++host->frame_seq;

        bool valid_buf = false;
        if (is_dmabuf_buffer_resource(buf)) {
            auto* dmabuf = static_cast<DmabufBuffer*>(wl_resource_get_user_data(buf));
            if (dmabuf) {
                s->width               = dmabuf->desc.width;
                s->height              = dmabuf->desc.height;
                s->committed_format    = dmabuf->desc.format;
                s->committed_is_dmabuf = true;
                req.is_dmabuf          = true;
                req.dmabuf             = dmabuf->desc;
                valid_buf              = true;
            }
        } else if (wl_shm_buffer* shm = wl_shm_buffer_get(buf)) {
            wl_shm_buffer_begin_access(shm);
            s->width               = static_cast<uint32_t>(wl_shm_buffer_get_width(shm));
            s->height              = static_cast<uint32_t>(wl_shm_buffer_get_height(shm));
            s->committed_format    = wl_shm_buffer_get_format(shm);
            s->committed_is_dmabuf = false;
            req.is_dmabuf          = false;
            req.shm.width          = s->width;
            req.shm.height         = s->height;
            req.shm.stride         = static_cast<uint32_t>(wl_shm_buffer_get_stride(shm));
            req.shm.format         = s->committed_format;
            req.shm.data           = wl_shm_buffer_get_data(shm);
            valid_buf              = true;
        }

        if (s->pending_opaque_set) {
            s->opaque_region_full =
                s->pending_opaque.valid && s->pending_opaque.x <= 0 && s->pending_opaque.y <= 0 &&
                static_cast<uint32_t>(s->pending_opaque.width) >= s->width &&
                static_cast<uint32_t>(s->pending_opaque.height) >= s->height;
            s->pending_opaque_set = false;
        }

        if (valid_buf) {
            s->mapped = true;
            host->recompute_focus_and_passthrough();
            host->notify_frame_requested();
            frame_requested                   = false;
            req.fullscreen_direct_passthrough = host->direct_passthrough.load(std::memory_order_acquire);

            // Track buffer resource liveness for safe release delivery.
            auto alive = std::make_shared<bool>(true);
            struct BufAliveHook {
                wl_listener           listener{};
                std::shared_ptr<bool> flag;
            };
            auto* hook            = new BufAliveHook();
            hook->flag            = alive;
            hook->listener.notify = [](wl_listener* l, void* /*d*/) {
                BufAliveHook* h = wl_container_of(l, h, listener);
                if (h) {
                    *h->flag = false;
                    delete h;
                }
            };
            wl_resource_add_destroy_listener(buf, &hook->listener);

            auto bridge    = host->release_bridge;
            req.on_release = [bridge, buf, alive, hook](int release_fd) {
                auto send_wl_release = [buf, alive, hook]() {
                    if (*alive) {
                        wl_list_remove(&hook->listener.link);
                        delete hook;
                        wl_buffer_send_release(buf);
                    }
                };

                std::lock_guard<std::mutex> lock(bridge->mu);
                auto* h = bridge->host;
                if (!h) {
                    if (release_fd >= 0) {
                        close(release_fd);
                    }
                    return;
                }

                auto arm_or_release_on_loop = [h, release_fd, send_wl_release]() mutable {
                    if (release_fd >= 0) {
                        struct pollfd pfd {
                            .fd = release_fd, .events = POLLIN, .revents = 0
                        };
                        if (poll(&pfd, 1, 0) == 0 && h->event_loop != nullptr) {
                            auto* item     = new PendingFenceRelease();
                            item->host     = h;
                            item->fence_fd = release_fd;
                            item->on_ready = std::move(send_wl_release);
                            item->source   = wl_event_loop_add_fd(
                                h->event_loop,
                                release_fd,
                                WL_EVENT_READABLE,
                                on_release_fence_readable,
                                item);
                            if (item->source) {
                                h->pending_fences.push_back(item);
                                return;
                            }
                            delete item;
                        }
                        close(release_fd);
                    }
                    send_wl_release();
                };

                if (h->event_thread_running.load(std::memory_order_acquire) &&
                    std::this_thread::get_id() != h->event_thread_id) {
                    PendingCommand cmd{};
                    cmd.kind       = PendingCommand::Kind::BufferRelease;
                    cmd.release_fn = std::move(arm_or_release_on_loop);
                    h->enqueue_command(std::move(cmd));
                } else {
                    arm_or_release_on_loop();
                }
            };

            if (host->backend) {
                if (!s->is_cursor_surface) {
#ifdef __ANDROID__
                    static uint64_t s_commit_log = 0;
                    if (++s_commit_log <= 3) {
                        __android_log_print(
                            ANDROID_LOG_INFO,
                            "AndySurface",
                            "wl_surface.commit #%llu is_dmabuf=%d %ux%u fmt=0x%x",
                            static_cast<unsigned long long>(s_commit_log),
                            req.is_dmabuf ? 1 : 0,
                            s->width,
                            s->height,
                            s->committed_format);
                    }
#endif
                    (void)host->backend->present(req);
                } else {
                    req.on_release(-1);
                }
            } else {
                req.on_release(-1);
            }

            if (!req.is_dmabuf) {
                if (wl_shm_buffer* shm = wl_shm_buffer_get(buf)) {
                    wl_shm_buffer_end_access(shm);
                }
            }
        }
    } else if (s->pending_opaque_set) {
        s->opaque_region_full =
            s->pending_opaque.valid && s->pending_opaque.x <= 0 && s->pending_opaque.y <= 0 &&
            static_cast<uint32_t>(s->pending_opaque.width) >= s->width &&
            static_cast<uint32_t>(s->pending_opaque.height) >= s->height;
        s->pending_opaque_set = false;
        host->recompute_focus_and_passthrough();
    }

    if (frame_requested) {
        host->notify_frame_requested();
    }
}

void surface_set_buffer_transform(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*transform*/) {}

void surface_set_buffer_scale(wl_client* /*client*/, wl_resource* resource, int32_t scale) {
    auto* s = static_cast<Surface*>(wl_resource_get_user_data(resource));
    if (s && scale > 0) {
        s->pending_scale = scale;
    }
}

void surface_damage_buffer(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*x*/, int32_t /*y*/, int32_t /*width*/, int32_t /*height*/) {}

void surface_offset(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*x*/, int32_t /*y*/) {}

constexpr struct wl_surface_interface kSurfaceImpl = {
    .destroy              = surface_destroy,
    .attach               = surface_attach,
    .damage               = surface_damage,
    .frame                = surface_frame,
    .set_opaque_region    = surface_set_opaque_region,
    .set_input_region     = surface_set_input_region,
    .commit               = surface_commit,
    .set_buffer_transform = surface_set_buffer_transform,
    .set_buffer_scale     = surface_set_buffer_scale,
    .damage_buffer        = surface_damage_buffer,
    .offset               = surface_offset,
#ifdef WL_SURFACE_GET_RELEASE_SINCE_VERSION
    .get_release          = nullptr,
#endif
};

void surface_resource_destroy(wl_resource* resource) {
    auto* s = static_cast<Surface*>(wl_resource_get_user_data(resource));
    if (!s) {
        return;
    }
    s->clear_pending_buffer();
    s->clear_callbacks(s->pending_callbacks);
    s->clear_callbacks(s->active_callbacks);

    if (s->xdg_surface) {
        s->xdg_surface->surface = nullptr;
    }
    if (s->subsurface) {
        if (s->subsurface->parent && s->subsurface->parent->subsurface_count > 0) {
            s->subsurface->parent->subsurface_count--;
        }
        s->subsurface->surface = nullptr;
    }

    if (s->host) {
        auto& vec = s->host->surfaces;
        vec.erase(std::remove(vec.begin(), vec.end(), s), vec.end());
        if (s->host->focused_surface == s) {
            s->host->focused_surface = nullptr;
        }
        if (s->host->keyboard_entered == s) {
            s->host->keyboard_entered = nullptr;
        }
        if (s->host->touch_target == s) {
            s->host->touch_target = nullptr;
            s->host->active_touch_ids.clear();
        }
        s->host->recompute_pending_callbacks();
        s->host->recompute_focus_and_passthrough();
    }
    delete s;
}

// ============================================================================
// wl_compositor
// ============================================================================
void compositor_create_surface(wl_client* client, wl_resource* resource, uint32_t id) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    wl_resource* surf_res = wl_resource_create(client, &wl_surface_interface, wl_resource_get_version(resource), id);
    if (!surf_res) {
        wl_client_post_no_memory(client);
        return;
    }
    auto* s     = new Surface();
    s->host     = host;
    s->resource = surf_res;
    wl_resource_set_implementation(surf_res, &kSurfaceImpl, s, surface_resource_destroy);
    host->surfaces.push_back(s);
}

void compositor_create_region(wl_client* client, wl_resource* resource, uint32_t id) {
    wl_resource* reg_res = wl_resource_create(client, &wl_region_interface, wl_resource_get_version(resource), id);
    if (!reg_res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(reg_res, &kRegionImpl, new Region(), region_resource_destroy);
}

constexpr struct wl_compositor_interface kCompositorImpl = {
    .create_surface = compositor_create_surface,
    .create_region  = compositor_create_region,
#ifdef WL_COMPOSITOR_RELEASE_SINCE_VERSION
    .release        = nullptr,
#endif
};

void bind_compositor(wl_client* client, void* data, uint32_t version, uint32_t id) {
    const uint32_t ver = std::min(version, kCompositorVersion);
    wl_resource*   res = wl_resource_create(client, &wl_compositor_interface, ver, id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kCompositorImpl, data, nullptr);
}

// ============================================================================
// wl_subcompositor / wl_subsurface
// ============================================================================
void subsurface_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

void subsurface_set_position(wl_client* /*client*/, wl_resource* resource, int32_t x, int32_t y) {
    auto* sub = static_cast<Subsurface*>(wl_resource_get_user_data(resource));
    if (sub) {
        sub->x = x;
        sub->y = y;
    }
}

void subsurface_place_above(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*sibling*/) {}
void subsurface_place_below(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*sibling*/) {}

void subsurface_set_sync(wl_client* /*client*/, wl_resource* resource) {
    auto* sub = static_cast<Subsurface*>(wl_resource_get_user_data(resource));
    if (sub) {
        sub->sync = true;
    }
}

void subsurface_set_desync(wl_client* /*client*/, wl_resource* resource) {
    auto* sub = static_cast<Subsurface*>(wl_resource_get_user_data(resource));
    if (sub) {
        sub->sync = false;
    }
}

constexpr struct wl_subsurface_interface kSubsurfaceImpl = {
    .destroy     = subsurface_destroy,
    .set_position = subsurface_set_position,
    .place_above = subsurface_place_above,
    .place_below = subsurface_place_below,
    .set_sync    = subsurface_set_sync,
    .set_desync  = subsurface_set_desync,
};

void subsurface_resource_destroy(wl_resource* resource) {
    auto* sub = static_cast<Subsurface*>(wl_resource_get_user_data(resource));
    if (!sub) {
        return;
    }
    WaylandHostServer::Impl* host = nullptr;
    if (sub->parent) {
        if (sub->parent->subsurface_count > 0) {
            sub->parent->subsurface_count--;
        }
        host = sub->parent->host;
    }
    if (sub->surface) {
        sub->surface->is_subsurface = false;
        sub->surface->subsurface    = nullptr;
        if (!host) {
            host = sub->surface->host;
        }
    }
    delete sub;
    if (host) {
        host->recompute_focus_and_passthrough();
    }
}

void subcompositor_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

void subcompositor_get_subsurface(wl_client* client, wl_resource* /*resource*/, uint32_t id, wl_resource* surface_res, wl_resource* parent_res) {
    auto* surf   = static_cast<Surface*>(wl_resource_get_user_data(surface_res));
    auto* parent = static_cast<Surface*>(wl_resource_get_user_data(parent_res));
    if (!surf || !parent) {
        return;
    }
    wl_resource* res = wl_resource_create(client, &wl_subsurface_interface, 1, id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    auto* sub           = new Subsurface();
    sub->resource       = res;
    sub->surface        = surf;
    sub->parent         = parent;
    surf->is_subsurface = true;
    surf->subsurface    = sub;
    parent->subsurface_count++;
    wl_resource_set_implementation(res, &kSubsurfaceImpl, sub, subsurface_resource_destroy);
    if (parent->host) {
        parent->host->recompute_focus_and_passthrough();
    }
}

constexpr struct wl_subcompositor_interface kSubcompositorImpl = {
    .destroy        = subcompositor_destroy,
    .get_subsurface = subcompositor_get_subsurface,
};

void bind_subcompositor(wl_client* client, void* data, uint32_t version, uint32_t id) {
    const uint32_t ver = std::min(version, kSubcompositorVersion);
    wl_resource*   res = wl_resource_create(client, &wl_subcompositor_interface, ver, id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kSubcompositorImpl, data, nullptr);
}

// ============================================================================
// wl_output
// ============================================================================
void output_release(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

constexpr struct wl_output_interface kOutputImpl = {
    .release = output_release,
};

void output_resource_destroy(wl_resource* resource) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    if (host) {
        auto& vec = host->output_resources;
        vec.erase(std::remove(vec.begin(), vec.end(), resource), vec.end());
    }
}

void bind_output(wl_client* client, void* data, uint32_t version, uint32_t id) {
    auto*          host = static_cast<WaylandHostServer::Impl*>(data);
    const uint32_t ver  = std::min(version, kOutputVersion);
    wl_resource*   res  = wl_resource_create(client, &wl_output_interface, ver, id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kOutputImpl, host, output_resource_destroy);
    host->output_resources.push_back(res);

    // Physical dimensions for a 6.7" 1080x2412 panel (~70x156 mm)
    wl_output_send_geometry(
        res,
        0,
        0,
        70,
        156,
        WL_OUTPUT_SUBPIXEL_UNKNOWN,
        "Andy",
        "AndySurface",
        WL_OUTPUT_TRANSFORM_NORMAL);

    wl_output_send_mode(
        res,
        WL_OUTPUT_MODE_CURRENT | WL_OUTPUT_MODE_PREFERRED,
        static_cast<int32_t>(host->config.physical_width),
        static_cast<int32_t>(host->config.physical_height),
        static_cast<int32_t>(host->config.refresh_rate_mhz));

    if (ver >= WL_OUTPUT_SCALE_SINCE_VERSION) {
        wl_output_send_scale(res, std::max(1, static_cast<int32_t>(std::floor(host->config.logical_scale))));
    }
    if (ver >= WL_OUTPUT_NAME_SINCE_VERSION) {
        wl_output_send_name(res, "ANDY-1");
    }
    if (ver >= WL_OUTPUT_DESCRIPTION_SINCE_VERSION) {
        char desc[128];
        std::snprintf(
            desc,
            sizeof(desc),
            "AndySurface %ux%u@%.0fHz scale=%.2f cutout_top=%u",
            host->config.physical_width,
            host->config.physical_height,
            static_cast<double>(host->config.refresh_rate_mhz) / 1000.0,
            static_cast<double>(host->config.logical_scale),
            host->config.cutout_top_px);
        wl_output_send_description(res, desc);
    }
    if (ver >= WL_OUTPUT_DONE_SINCE_VERSION) {
        wl_output_send_done(res);
    }
}

// ============================================================================
// wl_seat (wl_touch, wl_keyboard, wl_pointer)
// ============================================================================
void touch_release(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

constexpr struct wl_touch_interface kTouchImpl = {
    .release = touch_release,
};

void touch_resource_destroy(wl_resource* resource) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    if (host) {
        auto& vec = host->touch_resources;
        vec.erase(std::remove(vec.begin(), vec.end(), resource), vec.end());
    }
}

void keyboard_release(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

constexpr struct wl_keyboard_interface kKeyboardImpl = {
    .release = keyboard_release,
};

void keyboard_resource_destroy(wl_resource* resource) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    if (host) {
        auto& vec = host->keyboard_resources;
        vec.erase(std::remove(vec.begin(), vec.end(), resource), vec.end());
    }
}

void pointer_set_cursor(wl_client* /*client*/, wl_resource* /*resource*/, uint32_t /*serial*/, wl_resource* surface_res, int32_t /*hotspot_x*/, int32_t /*hotspot_y*/) {
    if (surface_res) {
        auto* s = static_cast<Surface*>(wl_resource_get_user_data(surface_res));
        if (s) {
            s->is_cursor_surface = true;
            if (s->host) {
                s->host->recompute_focus_and_passthrough();
            }
        }
    }
}

void pointer_release(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

constexpr struct wl_pointer_interface kPointerImpl = {
    .set_cursor = pointer_set_cursor,
    .release    = pointer_release,
};

void pointer_resource_destroy(wl_resource* resource) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    if (host) {
        auto& vec = host->pointer_resources;
        vec.erase(std::remove(vec.begin(), vec.end(), resource), vec.end());
    }
}

void seat_get_pointer(wl_client* client, wl_resource* resource, uint32_t id) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    wl_resource* res = wl_resource_create(client, &wl_pointer_interface, wl_resource_get_version(resource), id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kPointerImpl, host, pointer_resource_destroy);
    host->pointer_resources.push_back(res);
}

void seat_get_keyboard(wl_client* client, wl_resource* resource, uint32_t id) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    const uint32_t ver = wl_resource_get_version(resource);
    wl_resource*   res = wl_resource_create(client, &wl_keyboard_interface, ver, id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kKeyboardImpl, host, keyboard_resource_destroy);
    host->keyboard_resources.push_back(res);

    const size_t keymap_len = sizeof(kMinimalXkbKeymap);
    int fd = create_sealed_memfd("andy-xkb", kMinimalXkbKeymap, keymap_len);
    if (fd >= 0) {
        wl_keyboard_send_keymap(res, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, fd, static_cast<uint32_t>(keymap_len));
        close(fd);
    }
    if (ver >= WL_KEYBOARD_REPEAT_INFO_SINCE_VERSION) {
        wl_keyboard_send_repeat_info(res, 25, 400);
    }
}

void seat_get_touch(wl_client* client, wl_resource* resource, uint32_t id) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    wl_resource* res = wl_resource_create(client, &wl_touch_interface, wl_resource_get_version(resource), id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kTouchImpl, host, touch_resource_destroy);
    host->touch_resources.push_back(res);
}

void seat_release(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

constexpr struct wl_seat_interface kSeatImpl = {
    .get_pointer  = seat_get_pointer,
    .get_keyboard = seat_get_keyboard,
    .get_touch    = seat_get_touch,
    .release      = seat_release,
};

void seat_resource_destroy(wl_resource* resource) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    if (host) {
        auto& vec = host->seat_resources;
        vec.erase(std::remove(vec.begin(), vec.end(), resource), vec.end());
    }
}

void bind_seat(wl_client* client, void* data, uint32_t version, uint32_t id) {
    auto*          host = static_cast<WaylandHostServer::Impl*>(data);
    const uint32_t ver  = std::min(version, kSeatVersion);
    wl_resource*   res  = wl_resource_create(client, &wl_seat_interface, ver, id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kSeatImpl, host, seat_resource_destroy);
    host->seat_resources.push_back(res);

    wl_seat_send_capabilities(
        res,
        WL_SEAT_CAPABILITY_TOUCH | WL_SEAT_CAPABILITY_KEYBOARD | WL_SEAT_CAPABILITY_POINTER);
    if (ver >= WL_SEAT_NAME_SINCE_VERSION) {
        wl_seat_send_name(res, "andy-seat");
    }
}

// ============================================================================
// xdg_wm_base / xdg_positioner / xdg_surface / xdg_toplevel / xdg_popup
// ============================================================================
void positioner_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}
void positioner_set_size(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*w*/, int32_t /*h*/) {}
void positioner_set_anchor_rect(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*x*/, int32_t /*y*/, int32_t /*w*/, int32_t /*h*/) {}
void positioner_set_anchor(wl_client* /*client*/, wl_resource* /*resource*/, uint32_t /*anchor*/) {}
void positioner_set_gravity(wl_client* /*client*/, wl_resource* /*resource*/, uint32_t /*gravity*/) {}
void positioner_set_constraint_adjustment(wl_client* /*client*/, wl_resource* /*resource*/, uint32_t /*adj*/) {}
void positioner_set_offset(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*x*/, int32_t /*y*/) {}
void positioner_set_reactive(wl_client* /*client*/, wl_resource* /*resource*/) {}
void positioner_set_parent_size(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*w*/, int32_t /*h*/) {}
void positioner_set_parent_configure(wl_client* /*client*/, wl_resource* /*resource*/, uint32_t /*serial*/) {}

constexpr struct xdg_positioner_interface kXdgPositionerImpl = {
    .destroy                   = positioner_destroy,
    .set_size                  = positioner_set_size,
    .set_anchor_rect           = positioner_set_anchor_rect,
    .set_anchor                = positioner_set_anchor,
    .set_gravity               = positioner_set_gravity,
    .set_constraint_adjustment = positioner_set_constraint_adjustment,
    .set_offset                = positioner_set_offset,
    .set_reactive              = positioner_set_reactive,
    .set_parent_size           = positioner_set_parent_size,
    .set_parent_configure      = positioner_set_parent_configure,
};

void popup_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}
void popup_grab(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*seat*/, uint32_t /*serial*/) {}
void popup_reposition(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*positioner*/, uint32_t /*token*/) {}

constexpr struct xdg_popup_interface kXdgPopupImpl = {
    .destroy    = popup_destroy,
    .grab       = popup_grab,
    .reposition = popup_reposition,
};

void toplevel_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}
void toplevel_set_parent(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*parent*/) {}

void toplevel_set_title(wl_client* /*client*/, wl_resource* resource, const char* title) {
    auto* tl = static_cast<XdgToplevel*>(wl_resource_get_user_data(resource));
    if (tl && title) {
        tl->title = title;
    }
}

void toplevel_set_app_id(wl_client* /*client*/, wl_resource* resource, const char* app_id) {
    auto* tl = static_cast<XdgToplevel*>(wl_resource_get_user_data(resource));
    if (tl && app_id) {
        tl->app_id = app_id;
    }
}

void toplevel_show_window_menu(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*seat*/, uint32_t /*serial*/, int32_t /*x*/, int32_t /*y*/) {}
void toplevel_move(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*seat*/, uint32_t /*serial*/) {}
void toplevel_resize(wl_client* /*client*/, wl_resource* /*resource*/, wl_resource* /*seat*/, uint32_t /*serial*/, uint32_t /*edges*/) {}
void toplevel_set_max_size(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*w*/, int32_t /*h*/) {}
void toplevel_set_min_size(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*w*/, int32_t /*h*/) {}
void toplevel_set_maximized(wl_client* /*client*/, wl_resource* /*resource*/) {}
void toplevel_unset_maximized(wl_client* /*client*/, wl_resource* /*resource*/) {}

void toplevel_set_fullscreen(wl_client* /*client*/, wl_resource* resource, wl_resource* /*output*/) {
    auto* tl = static_cast<XdgToplevel*>(wl_resource_get_user_data(resource));
    if (tl && tl->host) {
        tl->fullscreen = true;
        if (tl->xdg_surface && tl->xdg_surface->initial_configured) {
            tl->host->send_toplevel_configure(tl);
        }
    }
}

void toplevel_unset_fullscreen(wl_client* /*client*/, wl_resource* resource) {
    auto* tl = static_cast<XdgToplevel*>(wl_resource_get_user_data(resource));
    if (tl && tl->host) {
        tl->fullscreen = false;
        if (tl->xdg_surface && tl->xdg_surface->initial_configured) {
            tl->host->send_toplevel_configure(tl);
        }
    }
}

void toplevel_set_minimized(wl_client* /*client*/, wl_resource* /*resource*/) {}

constexpr struct xdg_toplevel_interface kXdgToplevelImpl = {
    .destroy          = toplevel_destroy,
    .set_parent       = toplevel_set_parent,
    .set_title        = toplevel_set_title,
    .set_app_id       = toplevel_set_app_id,
    .show_window_menu = toplevel_show_window_menu,
    .move             = toplevel_move,
    .resize           = toplevel_resize,
    .set_max_size     = toplevel_set_max_size,
    .set_min_size     = toplevel_set_min_size,
    .set_maximized    = toplevel_set_maximized,
    .unset_maximized  = toplevel_unset_maximized,
    .set_fullscreen   = toplevel_set_fullscreen,
    .unset_fullscreen = toplevel_unset_fullscreen,
    .set_minimized    = toplevel_set_minimized,
};

void toplevel_resource_destroy(wl_resource* resource) {
    auto* tl = static_cast<XdgToplevel*>(wl_resource_get_user_data(resource));
    if (!tl) {
        return;
    }
    if (tl->xdg_surface) {
        tl->xdg_surface->toplevel = nullptr;
    }
    if (tl->host) {
        tl->host->recompute_focus_and_passthrough();
    }
    delete tl;
}

void xdg_surface_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

void xdg_surface_get_toplevel(wl_client* client, wl_resource* resource, uint32_t id) {
    auto* xdg_surf = static_cast<XdgSurface*>(wl_resource_get_user_data(resource));
    if (!xdg_surf || !xdg_surf->host) {
        return;
    }
    wl_resource* res = wl_resource_create(client, &xdg_toplevel_interface, wl_resource_get_version(resource), id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    auto* tl           = new XdgToplevel();
    tl->host           = xdg_surf->host;
    tl->resource       = res;
    tl->xdg_surface    = xdg_surf;
    xdg_surf->toplevel = tl;
    wl_resource_set_implementation(res, &kXdgToplevelImpl, tl, toplevel_resource_destroy);
    xdg_surf->host->xdg_toplevels_created.fetch_add(1, std::memory_order_relaxed);
}

void xdg_surface_get_popup(wl_client* client, wl_resource* resource, uint32_t id, wl_resource* /*parent*/, wl_resource* /*positioner*/) {
    wl_resource* res = wl_resource_create(client, &xdg_popup_interface, wl_resource_get_version(resource), id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kXdgPopupImpl, nullptr, nullptr);
}

void xdg_surface_set_window_geometry(wl_client* /*client*/, wl_resource* /*resource*/, int32_t /*x*/, int32_t /*y*/, int32_t /*w*/, int32_t /*h*/) {}

void xdg_surface_ack_configure(wl_client* /*client*/, wl_resource* resource, uint32_t serial) {
    auto* xdg_surf = static_cast<XdgSurface*>(wl_resource_get_user_data(resource));
    if (xdg_surf) {
        xdg_surf->acked_serial = serial;
    }
}

constexpr struct xdg_surface_interface kXdgSurfaceImpl = {
    .destroy             = xdg_surface_destroy,
    .get_toplevel        = xdg_surface_get_toplevel,
    .get_popup           = xdg_surface_get_popup,
    .set_window_geometry = xdg_surface_set_window_geometry,
    .ack_configure       = xdg_surface_ack_configure,
};

void xdg_surface_resource_destroy(wl_resource* resource) {
    auto* xdg_surf = static_cast<XdgSurface*>(wl_resource_get_user_data(resource));
    if (!xdg_surf) {
        return;
    }
    if (xdg_surf->surface) {
        xdg_surf->surface->xdg_surface = nullptr;
    }
    if (xdg_surf->toplevel) {
        xdg_surf->toplevel->xdg_surface = nullptr;
    }
    delete xdg_surf;
}

void xdg_wm_base_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

void xdg_wm_base_create_positioner(wl_client* client, wl_resource* resource, uint32_t id) {
    wl_resource* res = wl_resource_create(client, &xdg_positioner_interface, wl_resource_get_version(resource), id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kXdgPositionerImpl, nullptr, nullptr);
}

void xdg_wm_base_get_xdg_surface(wl_client* client, wl_resource* resource, uint32_t id, wl_resource* surface_res) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    auto* surf = static_cast<Surface*>(wl_resource_get_user_data(surface_res));
    if (!host || !surf) {
        return;
    }
    wl_resource* res = wl_resource_create(client, &xdg_surface_interface, wl_resource_get_version(resource), id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    auto* xdg_surf    = new XdgSurface();
    xdg_surf->host    = host;
    xdg_surf->resource = res;
    xdg_surf->surface = surf;
    surf->xdg_surface = xdg_surf;
    wl_resource_set_implementation(res, &kXdgSurfaceImpl, xdg_surf, xdg_surface_resource_destroy);
}

void xdg_wm_base_pong(wl_client* /*client*/, wl_resource* /*resource*/, uint32_t /*serial*/) {}

constexpr struct xdg_wm_base_interface kXdgWmBaseImpl = {
    .destroy           = xdg_wm_base_destroy,
    .create_positioner = xdg_wm_base_create_positioner,
    .get_xdg_surface   = xdg_wm_base_get_xdg_surface,
    .pong              = xdg_wm_base_pong,
};

void bind_xdg_wm_base(wl_client* client, void* data, uint32_t version, uint32_t id) {
    const uint32_t ver = std::min(version, kXdgWmBaseVersion);
    wl_resource*   res = wl_resource_create(client, &xdg_wm_base_interface, ver, id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kXdgWmBaseImpl, data, nullptr);
}

// ============================================================================
// zwp_linux_dmabuf_v1 / zwp_linux_buffer_params_v1 / zwp_linux_dmabuf_feedback_v1
// ============================================================================
void dmabuf_feedback_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

constexpr struct zwp_linux_dmabuf_feedback_v1_interface kDmabufFeedbackImpl = {
    .destroy = dmabuf_feedback_destroy,
};

void dmabuf_params_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

void dmabuf_params_add(wl_client* /*client*/,
                       wl_resource* resource,
                       int32_t      fd,
                       uint32_t     plane_idx,
                       uint32_t     offset,
                       uint32_t     stride,
                       uint32_t     modifier_hi,
                       uint32_t     modifier_lo) {
    auto* params = static_cast<DmabufParams*>(wl_resource_get_user_data(resource));
    if (!params) {
        close(fd);
        return;
    }
    if (params->used) {
        close(fd);
        wl_resource_post_error(resource, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_ALREADY_USED, "params already used");
        return;
    }
    if (plane_idx >= 4) {
        close(fd);
        wl_resource_post_error(resource, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_PLANE_IDX, "plane_idx out of range");
        return;
    }
    if (params->plane_set[plane_idx]) {
        close(fd);
        wl_resource_post_error(resource, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_PLANE_SET, "plane already set");
        return;
    }

    const uint64_t mod               = (static_cast<uint64_t>(modifier_hi) << 32) | static_cast<uint64_t>(modifier_lo);
    params->desc.planes[plane_idx]   = DmabufPlane{fd, offset, stride, mod};
    params->plane_set[plane_idx]     = true;
    params->desc.num_planes          = std::max(params->desc.num_planes, plane_idx + 1);
}

void dmabuf_params_create_common(wl_client*   client,
                                 wl_resource* resource,
                                 uint32_t     buffer_id,
                                 int32_t      width,
                                 int32_t      height,
                                 uint32_t     format,
                                 uint32_t     flags,
                                 bool         immed) {
    auto* params = static_cast<DmabufParams*>(wl_resource_get_user_data(resource));
    if (!params || !params->host) {
        return;
    }
    if (params->used) {
        wl_resource_post_error(resource, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_ALREADY_USED, "params already used");
        return;
    }
    params->used = true;

    if (width <= 0 || height <= 0) {
        wl_resource_post_error(resource, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_INVALID_DIMENSIONS, "invalid dimensions");
        return;
    }
    if (params->desc.num_planes == 0) {
        wl_resource_post_error(resource, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_INCOMPLETE, "no planes added");
        return;
    }
    for (uint32_t i = 0; i < params->desc.num_planes; ++i) {
        if (!params->plane_set[i]) {
            wl_resource_post_error(resource, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_INCOMPLETE, "non-contiguous planes");
            return;
        }
    }

    params->desc.width  = static_cast<uint32_t>(width);
    params->desc.height = static_cast<uint32_t>(height);
    params->desc.format = format;
    params->desc.flags  = flags;

    const bool ok = params->host->backend ? params->host->backend->validate_dmabuf(params->desc) : true;
    if (!ok) {
        if (immed) {
            wl_resource_post_error(resource, ZWP_LINUX_BUFFER_PARAMS_V1_ERROR_INVALID_WL_BUFFER, "dmabuf import failed");
        } else {
            zwp_linux_buffer_params_v1_send_failed(resource);
        }
        return;
    }

    wl_resource* buf_res = wl_resource_create(client, &wl_buffer_interface, 1, buffer_id);
    if (!buf_res) {
        wl_client_post_no_memory(client);
        return;
    }

    auto* buf     = new DmabufBuffer();
    buf->host     = params->host;
    buf->resource = buf_res;
    buf->desc     = params->desc;
    // Transfer FD ownership from params to DmabufBuffer
    for (auto& p : params->desc.planes) {
        p.fd = -1;
    }
    wl_resource_set_implementation(buf_res, &kDmabufBufferImpl, buf, dmabuf_wl_buffer_resource_destroy);

    if (!immed) {
        zwp_linux_buffer_params_v1_send_created(resource, buf_res);
    }
}

void dmabuf_params_create(wl_client* client, wl_resource* resource, int32_t width, int32_t height, uint32_t format, uint32_t flags) {
    dmabuf_params_create_common(client, resource, 0, width, height, format, flags, false);
}

void dmabuf_params_create_immed(wl_client* client, wl_resource* resource, uint32_t buffer_id, int32_t width, int32_t height, uint32_t format, uint32_t flags) {
    dmabuf_params_create_common(client, resource, buffer_id, width, height, format, flags, true);
}

constexpr struct zwp_linux_buffer_params_v1_interface kDmabufParamsImpl = {
    .destroy      = dmabuf_params_destroy,
    .add          = dmabuf_params_add,
    .create       = dmabuf_params_create,
    .create_immed = dmabuf_params_create_immed,
    .set_sampling_device = nullptr,
};

void dmabuf_params_resource_destroy(wl_resource* resource) {
    delete static_cast<DmabufParams*>(wl_resource_get_user_data(resource));
}

void dmabuf_destroy(wl_client* /*client*/, wl_resource* resource) {
    wl_resource_destroy(resource);
}

void dmabuf_create_params(wl_client* client, wl_resource* resource, uint32_t params_id) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    wl_resource* res = wl_resource_create(
        client, &zwp_linux_buffer_params_v1_interface, wl_resource_get_version(resource), params_id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    auto* params = new DmabufParams();
    params->host = host;
    wl_resource_set_implementation(res, &kDmabufParamsImpl, params, dmabuf_params_resource_destroy);
}

void dmabuf_get_default_feedback(wl_client* client, wl_resource* resource, uint32_t id) {
    auto* host = static_cast<WaylandHostServer::Impl*>(wl_resource_get_user_data(resource));
    wl_resource* res = wl_resource_create(
        client, &zwp_linux_dmabuf_feedback_v1_interface, wl_resource_get_version(resource), id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kDmabufFeedbackImpl, nullptr, nullptr);
    host->send_dmabuf_feedback(res);
}

void dmabuf_get_surface_feedback(wl_client* client, wl_resource* resource, uint32_t id, wl_resource* /*surface*/) {
    dmabuf_get_default_feedback(client, resource, id);
}

constexpr struct zwp_linux_dmabuf_v1_interface kDmabufImpl = {
    .destroy              = dmabuf_destroy,
    .create_params        = dmabuf_create_params,
    .get_default_feedback = dmabuf_get_default_feedback,
    .get_surface_feedback = dmabuf_get_surface_feedback,
};

void bind_dmabuf(wl_client* client, void* data, uint32_t version, uint32_t id) {
    auto*          host = static_cast<WaylandHostServer::Impl*>(data);
    const uint32_t ver  = std::min(version, kLinuxDmabufVersion);
    wl_resource*   res  = wl_resource_create(client, &zwp_linux_dmabuf_v1_interface, ver, id);
    if (!res) {
        wl_client_post_no_memory(client);
        return;
    }
    wl_resource_set_implementation(res, &kDmabufImpl, host, nullptr);

    // Per linux-dmabuf-v1 spec, deprecated format/modifier events are sent only for v1..v3.
    if (ver < 4) {
        uint32_t last_fmt = 0;
        for (const auto& entry : kSupportedDmabufFormats) {
            if (entry.format != last_fmt) {
                zwp_linux_dmabuf_v1_send_format(res, entry.format);
                last_fmt = entry.format;
            }
            if (ver >= 3) {
                const uint32_t hi = static_cast<uint32_t>(entry.modifier >> 32);
                const uint32_t lo = static_cast<uint32_t>(entry.modifier & 0xffffffffULL);
                zwp_linux_dmabuf_v1_send_modifier(res, entry.format, hi, lo);
            }
        }
    }
}

int bind_unix_socket(const std::string& path) {
    if (path.empty() || path.size() >= sizeof(sockaddr_un::sun_path)) {
        return -1;
    }
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) {
        return -1;
    }
    constexpr int kWaylandSockBuf = 4 * 1024 * 1024;
    (void)setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &kWaylandSockBuf, sizeof(kWaylandSockBuf));
    (void)setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &kWaylandSockBuf, sizeof(kWaylandSockBuf));
    unlink(path.c_str());

    sockaddr_un addr{};
    addr.sun_family = AF_UNIX;
    std::memcpy(addr.sun_path, path.c_str(), path.size() + 1);

    if (bind(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0) {
        close(fd);
        return -1;
    }
    // Access is gated strictly by SELinux MAC (andy_surface_socket: neverallow untrusted_app).
    (void)chmod(path.c_str(), 0666);
    if (listen(fd, 32) != 0) {
        unlink(path.c_str());
        close(fd);
        return -1;
    }
    return fd;
}

} // namespace

WaylandHostServer::WaylandHostServer(const WaylandHostConfig& config, std::unique_ptr<IPresentationBackend> backend)
    : impl_(std::make_unique<Impl>()) {
    impl_->config  = config;
    impl_->backend = std::move(backend);
    if (impl_->backend) {
        impl_->backend->set_geometry(
            config.physical_width,
            config.physical_height,
            config.refresh_rate_mhz,
            config.logical_scale,
            config.cutout_top_px);
    }
}

WaylandHostServer::~WaylandHostServer() {
    stop();
}

bool WaylandHostServer::start() {
    if (impl_->display) {
        return true;
    }

    impl_->display = wl_display_create();
    if (!impl_->display) {
        return false;
    }
    impl_->event_loop = wl_display_get_event_loop(impl_->display);

    if (impl_->config.socket_path.find('/') != std::string::npos) {
        impl_->listen_fd = bind_unix_socket(impl_->config.socket_path);
        if (impl_->listen_fd < 0) {
            stop();
            return false;
        }
        impl_->owns_socket_file = true;
        if (wl_display_add_socket_fd(impl_->display, impl_->listen_fd) != 0) {
            close(impl_->listen_fd);
            impl_->listen_fd = -1;
            stop();
            return false;
        }
    } else {
        if (wl_display_add_socket(impl_->display, impl_->config.socket_path.c_str()) != 0) {
            stop();
            return false;
        }
    }

    impl_->wakeup_fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    if (impl_->wakeup_fd < 0) {
        stop();
        return false;
    }
    impl_->wakeup_source = wl_event_loop_add_fd(
        impl_->event_loop, impl_->wakeup_fd, WL_EVENT_READABLE, on_wakeup_fd_readable, impl_.get());
    if (!impl_->wakeup_source) {
        stop();
        return false;
    }

    impl_->client_created_listener.notify = on_client_created;
    wl_display_add_client_created_listener(impl_->display, &impl_->client_created_listener);

    if (wl_display_init_shm(impl_->display) != 0) {
        stop();
        return false;
    }
    wl_display_add_shm_format(impl_->display, WL_SHM_FORMAT_ABGR8888);
    wl_display_add_shm_format(impl_->display, WL_SHM_FORMAT_XBGR8888);

    impl_->compositor_global = wl_global_create(
        impl_->display, &wl_compositor_interface, std::min<uint32_t>(kCompositorVersion, wl_compositor_interface.version), impl_.get(), bind_compositor);
    impl_->subcompositor_global = wl_global_create(
        impl_->display, &wl_subcompositor_interface, std::min<uint32_t>(kSubcompositorVersion, wl_subcompositor_interface.version), impl_.get(), bind_subcompositor);
    impl_->output_global = wl_global_create(
        impl_->display, &wl_output_interface, std::min<uint32_t>(kOutputVersion, wl_output_interface.version), impl_.get(), bind_output);
    impl_->seat_global = wl_global_create(
        impl_->display, &wl_seat_interface, std::min<uint32_t>(kSeatVersion, wl_seat_interface.version), impl_.get(), bind_seat);
    impl_->xdg_wm_base_global = wl_global_create(
        impl_->display, &xdg_wm_base_interface, std::min<uint32_t>(kXdgWmBaseVersion, xdg_wm_base_interface.version), impl_.get(), bind_xdg_wm_base);
    // On Qualcomm KGSL devices (no /dev/dri/renderD128 DRM render node -> dev_id == 0),
    // advertise zwp_linux_dmabuf_v1 v3 (format/modifier events) rather than v4/v5 feedback,
    // because Mesa EGL & wlroots abort hardware initialization if main_device is dev_t(0).
    const uint32_t dmabuf_max_ver =
        resolve_drm_dev_id(impl_->config.drm_render_node) != 0 ? kLinuxDmabufVersion : 3U;
    impl_->dmabuf_global = wl_global_create(
        impl_->display,
        &zwp_linux_dmabuf_v1_interface,
        std::min<uint32_t>(dmabuf_max_ver, zwp_linux_dmabuf_v1_interface.version),
        impl_.get(),
        bind_dmabuf);

    if (!impl_->compositor_global || !impl_->subcompositor_global || !impl_->output_global ||
        !impl_->seat_global || !impl_->xdg_wm_base_global || !impl_->dmabuf_global) {
        stop();
        return false;
    }

    {
        std::lock_guard<std::mutex> lock(impl_->release_bridge->mu);
        impl_->release_bridge->host = impl_.get();
    }
    impl_->running.store(true, std::memory_order_release);
    return true;
}

bool WaylandHostServer::start_event_thread() {
    if (!impl_->display && !start()) {
        return false;
    }
    if (impl_->event_thread_running.exchange(true)) {
        return true;
    }
    {
        std::lock_guard<std::mutex> lock(impl_->release_bridge->mu);
        impl_->event_thread = std::thread([this]() {
            struct ThreadExitGuard {
                WaylandHostServer::Impl* impl = nullptr;
                ~ThreadExitGuard() {
                    if (!impl) {
                        return;
                    }
                    std::function<void()> exit_cb;
                    {
                        std::lock_guard<std::mutex> cb_lock(impl->cb_mutex);
                        exit_cb = impl->on_event_thread_exit_cb;
                    }
                    if (exit_cb) {
                        exit_cb();
                    }
                    {
                        std::lock_guard<std::mutex> bridge_lock(impl->release_bridge->mu);
                        impl->event_thread_id = std::thread::id{};
                    }
                    impl->event_thread_running.store(false, std::memory_order_release);
                }
            } exit_guard{impl_.get()};

            {
                std::function<void()> start_cb;
                {
                    std::lock_guard<std::mutex> cb_lock(impl_->cb_mutex);
                    start_cb = impl_->on_event_thread_start_cb;
                }
                if (start_cb) {
                    start_cb();
                }
            }
            // Run native Wayland + Vulkan zero-copy presenter loop at Android URGENT_DISPLAY priority (-8)
            // with tight 100 us timer slack (epoll still blocks with -1 for zero idle wakeups).
            (void)setpriority(PRIO_PROCESS, 0, -8);
            (void)prctl(PR_SET_TIMERSLACK, 100000UL, 0, 0, 0);
            while (impl_->running.load(std::memory_order_acquire)) {
                impl_->drain_commands();
                wl_display_flush_clients(impl_->display);
                int rc = wl_event_loop_dispatch(impl_->event_loop, -1);
                if (rc < 0 && errno != EINTR) {
                    break;
                }
            }
        });
        impl_->event_thread_id = impl_->event_thread.get_id();
    }
    return true;
}

void WaylandHostServer::stop() {
    {
        std::lock_guard<std::mutex> lock(impl_->release_bridge->mu);
        impl_->release_bridge->host = nullptr;
    }
    impl_->running.store(false, std::memory_order_release);
    if (impl_->event_thread.joinable()) {
        PendingCommand stop_cmd{};
        stop_cmd.kind = PendingCommand::Kind::Stop;
        impl_->enqueue_command(std::move(stop_cmd));
        impl_->event_thread.join();
    }
    for (auto* item : impl_->pending_fences) {
        if (!item) {
            continue;
        }
        if (item->source) {
            wl_event_source_remove(item->source);
        }
        if (item->fence_fd >= 0) {
            close(item->fence_fd);
        }
        delete item;
    }
    impl_->pending_fences.clear();

    if (impl_->wakeup_source) {
        wl_event_source_remove(impl_->wakeup_source);
        impl_->wakeup_source = nullptr;
    }
    if (impl_->wakeup_fd >= 0) {
        close(impl_->wakeup_fd);
        impl_->wakeup_fd = -1;
    }
    if (impl_->display) {
        wl_display_destroy_clients(impl_->display);
        wl_display_destroy(impl_->display);
        impl_->display    = nullptr;
        impl_->event_loop = nullptr;
    }
    impl_->active_clients.store(0, std::memory_order_release);
    impl_->compositor_global    = nullptr;
    impl_->subcompositor_global = nullptr;
    impl_->output_global        = nullptr;
    impl_->seat_global          = nullptr;
    impl_->xdg_wm_base_global   = nullptr;
    impl_->dmabuf_global        = nullptr;

    if (impl_->owns_socket_file && !impl_->config.socket_path.empty()) {
        unlink(impl_->config.socket_path.c_str());
        impl_->owns_socket_file = false;
    }
    impl_->listen_fd = -1;
}

int WaylandHostServer::dispatch_once(int timeout_ms) {
    if (!impl_->display || !impl_->event_loop) {
        return -1;
    }
    impl_->drain_commands();
    wl_display_flush_clients(impl_->display);
    int rc = wl_event_loop_dispatch(impl_->event_loop, timeout_ms);
    wl_display_flush_clients(impl_->display);
    return rc;
}

bool WaylandHostServer::on_vsync(uint64_t frame_time_ns) {
    if (!impl_->active.load(std::memory_order_acquire)) {
        return false;
    }
    if (impl_->event_thread_running.load(std::memory_order_acquire)) {
        PendingCommand cmd{};
        cmd.kind          = PendingCommand::Kind::Vsync;
        cmd.frame_time_ns = frame_time_ns;
        impl_->enqueue_command(std::move(cmd));
        return impl_->pending_frame_callbacks.load(std::memory_order_acquire) > 0;
    }
    return process_vsync_sync(frame_time_ns);
}

bool WaylandHostServer::process_vsync_sync(uint64_t frame_time_ns) {
    return impl_->process_vsync_on_loop(frame_time_ns);
}

void WaylandHostServer::inject_touch_batch(const TouchSample* samples, size_t count) {
    if (!samples || count == 0) {
        return;
    }
    if (impl_->event_thread_running.load(std::memory_order_acquire)) {
        PendingCommand cmd{};
        cmd.kind = PendingCommand::Kind::TouchBatch;
        cmd.touches.assign(samples, samples + count);
        impl_->enqueue_command(std::move(cmd));
    } else {
        impl_->process_touch_batch_on_loop(samples, count);
    }
}

bool WaylandHostServer::inject_key(uint32_t scancode, bool pressed, uint32_t time_ms) {
    if (impl_->event_thread_running.load(std::memory_order_acquire)) {
        PendingCommand cmd{};
        cmd.kind     = PendingCommand::Kind::Key;
        cmd.scancode = scancode;
        cmd.pressed  = pressed;
        cmd.time_ms  = time_ms;
        impl_->enqueue_command(std::move(cmd));
        return true;
    }
    impl_->process_key_on_loop(scancode, pressed, time_ms);
    return true;
}

void WaylandHostServer::set_active(bool active) {
    impl_->active.store(active, std::memory_order_release);
}

void WaylandHostServer::update_geometry(uint32_t width, uint32_t height, uint32_t refresh_mhz, float scale, uint32_t cutout_top_px) {
    if (impl_->event_thread_running.load(std::memory_order_acquire)) {
        PendingCommand cmd{};
        cmd.kind          = PendingCommand::Kind::Geometry;
        cmd.width         = width;
        cmd.height        = height;
        cmd.refresh_mhz   = refresh_mhz;
        cmd.scale         = scale;
        cmd.cutout_top_px = cutout_top_px;
        impl_->enqueue_command(std::move(cmd));
    } else {
        impl_->process_geometry_on_loop(width, height, refresh_mhz, scale, cutout_top_px);
    }
}

void WaylandHostServer::set_frame_requested_callback(std::function<void()> cb) {
    std::lock_guard<std::mutex> lock(impl_->cb_mutex);
    impl_->on_frame_requested_cb = std::move(cb);
}

void WaylandHostServer::set_clients_changed_callback(std::function<void(uint64_t active_clients)> cb) {
    std::lock_guard<std::mutex> lock(impl_->cb_mutex);
    impl_->on_clients_changed_cb = std::move(cb);
}

void WaylandHostServer::set_event_thread_callbacks(std::function<void()> on_start, std::function<void()> on_exit) {
    std::lock_guard<std::mutex> lock(impl_->cb_mutex);
    impl_->on_event_thread_start_cb = std::move(on_start);
    impl_->on_event_thread_exit_cb  = std::move(on_exit);
}

bool WaylandHostServer::has_pending_frame_callbacks() const {
    return impl_->pending_frame_callbacks.load(std::memory_order_acquire) > 0;
}

bool WaylandHostServer::is_direct_passthrough_active() const {
    return impl_->direct_passthrough.load(std::memory_order_acquire);
}

WaylandHostStats WaylandHostServer::stats() const {
    WaylandHostStats s{};
    s.clients_connected       = impl_->clients_connected.load(std::memory_order_relaxed);
    s.xdg_toplevels_created   = impl_->xdg_toplevels_created.load(std::memory_order_relaxed);
    s.vsync_ticks             = impl_->vsync_ticks.load(std::memory_order_relaxed);
    s.frame_callbacks_fired   = impl_->frame_callbacks_fired.load(std::memory_order_relaxed);
    s.touch_events_dispatched = impl_->touch_events_dispatched.load(std::memory_order_relaxed);
    s.key_events_dispatched   = impl_->key_events_dispatched.load(std::memory_order_relaxed);
    s.direct_passthrough      = impl_->direct_passthrough.load(std::memory_order_acquire);
    if (impl_->backend) {
        s.presentation = impl_->backend->stats();
    }
    return s;
}

IPresentationBackend* WaylandHostServer::presentation_backend() const {
    return impl_->backend.get();
}

const std::string& WaylandHostServer::socket_path() const {
    return impl_->config.socket_path;
}

} // namespace andy::surface
