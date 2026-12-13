// SPDX-License-Identifier: MIT
// Native Wayland embedded window host for Android apps (`andy-app-window`).
//
// Part of the WM/DE-agnostic Layer 2 `andy` infrastructure substrate.
// Connects to the host Wayland compositor (Hyprland, Phosh, Plasma Mobile, Sway, Niri)
// as a first-class `xdg_toplevel` (`app_id = "andy-android-<pkg>"`) and streams the Android app's
// VirtualDisplay (`method: "app/stream"` over `/run/andy/org.andy.Framework`) with zero Android system bars,
// native top status bar, native bottom pill/back gesture, full App Switcher integration, and
// swipe-up close lifecycle.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/file.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include <xkbcommon/xkbcommon.h>

#include "fractional-scale-v1-client-protocol.h"
#include "linux-dmabuf-v1-client-protocol.h"
#include "text-input-unstable-v3-client-protocol.h"
#include "viewporter-client-protocol.h"
#include "xdg-shell-client-protocol.h"

#define FRAME_MAGIC_LE        0x46444E41U /* 'A','N','D','F' (framed fallback) */
#define FRAME_SHM_MAGIC_LE    0x53444E41U /* 'A','N','D','S' (20B header-only SharedMemory slot) */
#define FRAME_DMABUF_MAGIC_LE 0x44444E41U /* 'A','N','D','D' (20B header + 1 SCM_RIGHTS dma_buf fd) */
#define FRAME_IME_MAGIC_LE    0x4B444E41U /* 'A','N','D','K' (20B server->client IME state) */
#define INPUT_MAGIC_LE     0x49444E41U /* 'A','N','D','I' */

#define KIND_TOUCH          1
#define KIND_KEY            2
#define KIND_RESIZE         3
#define KIND_BACK           4
#define KIND_CLOSE          5
#define KIND_TEXT           6
#define KIND_DELETE         7
#define KIND_ACK_FRAME      8
#define KIND_FORWARD        9
#define KIND_ENTER          10
#define KIND_CONTEXT_ACTION 11
#define KIND_VISIBILITY     12

#define CTX_COPY       1
#define CTX_PASTE      2
#define CTX_CUT        3
#define CTX_SELECT_ALL 4

#define MAX_TOUCH_SLOTS 16

#define TOUCH_DOWN   0
#define TOUCH_MOVE   1
#define TOUCH_UP     2
#define TOUCH_CANCEL 3

struct __attribute__((packed)) FrameHdr {
    uint32_t magic;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t len;
};

struct __attribute__((packed)) InputPkt {
    uint32_t magic;
    uint32_t kind;
    int32_t  a;
    int32_t  b;
    float    x;
    float    y;
};

typedef struct {
    struct wl_buffer* buffer;
    void*             data;
    size_t            size;
    int               fd;
    uint32_t          w;
    uint32_t          h;
    uint32_t          stride;
    bool              busy;
} ShmBuf;

typedef struct {
    struct wl_buffer* buffer;
    ino_t             ino;
    uint32_t          w;
    uint32_t          h;
    uint32_t          stride;
    uint32_t          fmt;
    uint64_t          last_used;
    bool              busy;
} DmabufCacheSlot;

#define DMABUF_CACHE_SLOTS 8

typedef struct {
    char                      pkg[256];
    char                      app_id[300];
    char                      title[256];
    struct wl_display*        display;
    struct wl_registry*       registry;
    struct wl_compositor*     compositor;
    struct wl_shm*            shm;
    struct zwp_linux_dmabuf_v1* dmabuf;
    struct xdg_wm_base*       xdg_wm_base;
    struct wp_viewporter*     viewporter;
    struct wp_fractional_scale_manager_v1* frac_scale_mgr;
    struct wp_fractional_scale_v1*         frac_scale;
    struct wl_output*         output;
    struct zwp_text_input_manager_v3* text_input_mgr;
    struct zwp_text_input_v3*         text_input;
    struct wl_seat*           seat;
    struct wl_touch*          touch;
    struct wl_pointer*        pointer;
    struct wl_keyboard*       keyboard;
    struct wl_surface*        surface;
    struct xdg_surface*       xdg_surface;
    struct xdg_toplevel*      xdg_toplevel;
    struct wp_viewport*       viewport;

    /* Pending text-input-v3 state flushed on `done` + Android IME state */
    char*                     ti_pending_commit;
    uint32_t                  ti_pending_del_before;
    bool                      ti_focused;
    bool                      ti_enabled;
    bool                      osk_user_hidden;
    bool                      ime_wanted;
    uint32_t                  ime_purpose;
    uint32_t                  ime_hint;
    uint32_t                  ime_serial;
    uint32_t                  ime_applied_serial;
    bool                      ime_dirty;

    /* Full XKB keymap state for wtype, Wayland virtual-keyboard OSKs & physical keyboards */
    struct xkb_context*       xkb_ctx;
    struct xkb_keymap*        xkb_keymap;
    struct xkb_state*         xkb_state;

    /* Active touch slots so TOUCH_UP always carries exact lift coordinates and tap detection */
    struct {
        bool    active;
        int32_t id;
        float   down_x;
        float   down_y;
        float   x;
        float   y;
    } touch_slots[MAX_TOUCH_SLOTS];

    int32_t                   logical_w;
    int32_t                   logical_h;
    uint32_t                  last_buf_w;     /* dimensions of currently attached wl_buffer */
    uint32_t                  last_buf_h;
    double                    vp_src_w;       /* active wp_viewport source width in buffer px */
    double                    vp_src_h;       /* active wp_viewport source height in buffer px */
    double                    vp_dst_w;       /* active wp_viewport destination width in logical px */
    double                    vp_dst_h;       /* active wp_viewport destination height in logical px */
    bool                      viewport_dirty; /* configure updated viewport; commit if no frame staged */
    uint32_t                  scale_120;      /* wp_fractional_scale_v1 in 1/120ths (e.g. 270 = 2.25x) */
    uint32_t                  output_phys_w;  /* wl_output physical pixel width fallback */
    uint32_t                  output_phys_h;
    uint32_t                  output_int_scale;
    bool                      configured;
    bool                      activated;
    _Atomic bool              running;

    int                       mcp_fd;
    pthread_mutex_t           mcp_write_mu;
    int                       frame_efd;

    /* Staging buffer written by reader thread, consumed by Wayland thread */
    pthread_mutex_t           stage_mu;
    uint8_t*                  stage_pixels;
    size_t                    stage_cap;
    uint32_t                  stage_w;
    uint32_t                  stage_h;
    uint32_t                  stage_stride;
    int                       stage_shm_slot;
    bool                      stage_is_shm;
    int                       stage_dmabuf_fd;
    uint32_t                  stage_dmabuf_fmt;
    bool                      stage_is_dmabuf;
    bool                      stage_dirty;

    /* Zero-copy SharedMemory pool from AndyFramework */
    int                       remote_shm_fd;
    void*                     remote_shm_map;
    size_t                    remote_total_bytes;
    size_t                    remote_slot_bytes;
    struct wl_shm_pool*       remote_shm_pool;
    ShmBuf                    remote_bufs[2];

    /* Wayland frame callback for VSYNC pacing & 0%-CPU Home/background pause */
    struct wl_callback*       frame_cb;
    struct wl_callback*       vis_probe_cb;
    uint64_t                  suspend_deadline_ms;
    bool                      vd_suspended;

    /* Double-buffered Wayland wl_shm buffers (placeholder + non-SHM fallback) */
    ShmBuf                    bufs[2];
    int                       cur_buf;

    /* Zero-copy DMA-BUF wl_buffer cache keyed by kernel dmabuf inode (0 EGLImage churn/frame) */
    DmabufCacheSlot           dmabuf_cache[DMABUF_CACHE_SLOTS];
    uint64_t                  dmabuf_use_seq;
    uint64_t                  dmabuf_hits;
    uint64_t                  dmabuf_misses;

    /* Pointer emulation state (mouse/docked mode) */
    bool                      ptr_down;
    double                    ptr_x;
    double                    ptr_y;
    uint32_t                  vd_w;
    uint32_t                  vd_h;
    uint64_t                  last_resize_req_ms;
    uint32_t                  last_resize_req_w;
    uint32_t                  last_resize_req_h;
    uint32_t                  resize_req_retries;
    uint64_t                  frames_presented;
    char                      stat_path[512];
} AppWin;

static volatile sig_atomic_t g_stop = 0;
static volatile int          g_stop_efd = -1;

static void on_sig(int sig) {
    (void)sig;
    g_stop = 1;
    int efd = g_stop_efd;
    if (efd >= 0) {
        uint64_t one = 1;
        ssize_t ignored = write(efd, &one, sizeof(one));
        (void)ignored;
    }
}

static uint64_t monotonic_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) return 0;
    return (uint64_t)ts.tv_sec * 1000ULL + (uint64_t)(ts.tv_nsec / 1000000L);
}

static bool is_valid_pkg_name(const char* s) {
    if (!s || s[0] == '\0') return false;
    if (strstr(s, "..") != NULL) return false;
    size_t len = 0;
    for (const unsigned char* p = (const unsigned char*)s; *p != '\0'; ++p) {
        if (++len > 128U) return false;
        unsigned char c = *p;
        bool ok = (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') ||
                  (c >= '0' && c <= '9') || c == '.' || c == '_' || c == '-';
        if (!ok) return false;
    }
    return true;
}

static int run_hyprctl_quiet(char* const argv[]) {
    pid_t pid = fork();
    if (pid < 0) return -1;
    if (pid == 0) {
        int devnull = open("/dev/null", O_RDWR);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            dup2(devnull, STDOUT_FILENO);
            dup2(devnull, STDERR_FILENO);
            if (devnull > 2) close(devnull);
        }
        execvp("hyprctl", argv);
        _exit(127);
    }
    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) return -1;
    }
    return (WIFEXITED(status) && WEXITSTATUS(status) == 0) ? 0 : -1;
}

static bool write_all(int fd, const void* buf, size_t len) {
    const uint8_t* p = (const uint8_t*)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, p + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            return false;
        }
        if (n == 0) return false;
        off += (size_t)n;
    }
    return true;
}

static bool read_all(int fd, void* buf, size_t len) {
    uint8_t* p = (uint8_t*)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = read(fd, p + off, len - off);
        if (n < 0) {
            if (errno == EINTR) continue;
            return false;
        }
        if (n == 0) return false;
        off += (size_t)n;
    }
    return true;
}

static void send_input(AppWin* app, uint32_t kind, int32_t a, int32_t b, float x, float y) {
    if (app->mcp_fd < 0) return;
    struct InputPkt pkt = {
        .magic = INPUT_MAGIC_LE,
        .kind  = kind,
        .a     = a,
        .b     = b,
        .x     = x,
        .y     = y,
    };
    pthread_mutex_lock(&app->mcp_write_mu);
    if (!write_all(app->mcp_fd, &pkt, sizeof(pkt))) {
        atomic_store(&app->running, false);
    }
    pthread_mutex_unlock(&app->mcp_write_mu);
}

static void send_utf8_text(AppWin* app, const char* utf8) {
    if (!utf8 || !*utf8 || app->mcp_fd < 0) return;
    size_t len = strlen(utf8);
    if (len > 4096) len = 4096;
    struct InputPkt pkt = {
        .magic = INPUT_MAGIC_LE,
        .kind  = KIND_TEXT,
        .a     = (int32_t)len,
        .b     = 0,
        .x     = 0.0f,
        .y     = 0.0f,
    };
    pthread_mutex_lock(&app->mcp_write_mu);
    if (!write_all(app->mcp_fd, &pkt, sizeof(pkt)) || !write_all(app->mcp_fd, utf8, len)) {
        atomic_store(&app->running, false);
    }
    pthread_mutex_unlock(&app->mcp_write_mu);
}

static void map_coords(AppWin* app, double lx, double ly, float* ox, float* oy) {
    double dw = (app->vp_dst_w > 0.0) ? app->vp_dst_w
              : (app->logical_w > 0 ? (double)app->logical_w : 480.0);
    double dh = (app->vp_dst_h > 0.0) ? app->vp_dst_h
              : (app->logical_h > 0 ? (double)app->logical_h : 940.0);
    double sw = (app->vp_src_w > 0.0) ? app->vp_src_w
              : (app->last_buf_w > 0 ? (double)app->last_buf_w
              : (app->vd_w > 0 ? (double)app->vd_w : 720.0));
    double sh = (app->vp_src_h > 0.0) ? app->vp_src_h
              : (app->last_buf_h > 0 ? (double)app->last_buf_h
              : (app->vd_h > 0 ? (double)app->vd_h : 1410.0));
    double max_w = (app->last_buf_w > 0) ? (double)app->last_buf_w
                 : (app->vd_w > 0 ? (double)app->vd_w : sw);
    double max_h = (app->last_buf_h > 0) ? (double)app->last_buf_h
                 : (app->vd_h > 0 ? (double)app->vd_h : sh);
    double sx = (lx / dw) * sw;
    double sy = (ly / dh) * sh;
    if (sx < 0.0) sx = 0.0;
    if (sy < 0.0) sy = 0.0;
    if (sx > max_w - 1.0) sx = max_w - 1.0;
    if (sy > max_h - 1.0) sy = max_h - 1.0;
    *ox = (float)sx;
    *oy = (float)sy;
}

/*
 * Keep the Wayland surface strictly 1:1 aspect-accurate across OSK open/close and
 * rotation transitions so an in-flight buffer from the previous VirtualDisplay size
 * is never squished or zoomed while Android completes VirtualDisplay.resize().
 */
static void apply_viewport_aspect_safe(AppWin* app, uint32_t buf_w, uint32_t buf_h) {
    if (!app->viewport || app->logical_w <= 0 || app->logical_h <= 0) {
        return;
    }
    if (buf_w == 0 || buf_h == 0) {
        wp_viewport_set_source(
            app->viewport, wl_fixed_from_int(-1), wl_fixed_from_int(-1),
            wl_fixed_from_int(-1), wl_fixed_from_int(-1));
        wp_viewport_set_destination(app->viewport, app->logical_w, app->logical_h);
        app->vp_src_w = app->vd_w > 0 ? (double)app->vd_w : 0.0;
        app->vp_src_h = app->vd_h > 0 ? (double)app->vd_h : 0.0;
        app->vp_dst_w = (double)app->logical_w;
        app->vp_dst_h = (double)app->logical_h;
        return;
    }
    uint32_t expected_h = (uint32_t)(((uint64_t)buf_w * (uint64_t)app->logical_h +
                                      (uint64_t)(app->logical_w / 2)) / (uint64_t)app->logical_w);
    if (expected_h >= 64U && buf_h > expected_h + 4U) {
        /* Buffer is taller than the logical window (e.g. OSK just opened): crop the bottom
           edge 1:1 so the top toolbar, input field and video stay sharp and un-squished. */
        wp_viewport_set_source(
            app->viewport, 0, 0,
            wl_fixed_from_int((int32_t)buf_w), wl_fixed_from_int((int32_t)expected_h));
        wp_viewport_set_destination(app->viewport, app->logical_w, app->logical_h);
        app->vp_src_w = (double)buf_w;
        app->vp_src_h = (double)expected_h;
        app->vp_dst_w = (double)app->logical_w;
        app->vp_dst_h = (double)app->logical_h;
    } else if (expected_h > buf_h + 4U && buf_w >= 64U) {
        /* Buffer is shorter than the logical window (e.g. OSK just closed): never crop
           width (which would zoom and clip right-side buttons) and never stretch height;
           render the full buffer at 1:1 aspect until the resized frame arrives. */
        int32_t dst_h = (int32_t)(((uint64_t)buf_h * (uint64_t)app->logical_w +
                                   (uint64_t)(buf_w / 2U)) / (uint64_t)buf_w);
        if (dst_h < 1) dst_h = 1;
        if (dst_h > app->logical_h) dst_h = app->logical_h;
        wp_viewport_set_source(
            app->viewport, wl_fixed_from_int(-1), wl_fixed_from_int(-1),
            wl_fixed_from_int(-1), wl_fixed_from_int(-1));
        wp_viewport_set_destination(app->viewport, app->logical_w, dst_h);
        app->vp_src_w = (double)buf_w;
        app->vp_src_h = (double)buf_h;
        app->vp_dst_w = (double)app->logical_w;
        app->vp_dst_h = (double)dst_h;
    } else {
        wp_viewport_set_source(
            app->viewport, wl_fixed_from_int(-1), wl_fixed_from_int(-1),
            wl_fixed_from_int(-1), wl_fixed_from_int(-1));
        wp_viewport_set_destination(app->viewport, app->logical_w, app->logical_h);
        app->vp_src_w = (double)buf_w;
        app->vp_src_h = (double)buf_h;
        app->vp_dst_w = (double)app->logical_w;
        app->vp_dst_h = (double)app->logical_h;
    }
}

static void shmbuf_destroy(ShmBuf* b) {
    if (b->buffer) {
        wl_buffer_destroy(b->buffer);
        b->buffer = NULL;
    }
    if (b->data && b->data != MAP_FAILED) {
        munmap(b->data, b->size);
        b->data = NULL;
    }
    if (b->fd >= 0) {
        close(b->fd);
        b->fd = -1;
    }
    b->size = 0;
    b->w = 0;
    b->h = 0;
    b->stride = 0;
    b->busy = false;
}

static void buffer_release(void* data, struct wl_buffer* wl_buffer) {
    (void)wl_buffer;
    ShmBuf* b = (ShmBuf*)data;
    b->busy = false;
}

static const struct wl_buffer_listener buffer_listener = {
    .release = buffer_release,
};

static bool shmbuf_ensure(AppWin* app, ShmBuf* b, uint32_t w, uint32_t h, uint32_t stride) {
    size_t need = (size_t)stride * (size_t)h;
    if (b->buffer && b->w == w && b->h == h && b->stride == stride) {
        return true;
    }
    shmbuf_destroy(b);
    int fd = memfd_create("andy-app-shm", MFD_CLOEXEC);
    if (fd < 0) return false;
    if (ftruncate(fd, (off_t)need) < 0) {
        close(fd);
        return false;
    }
    void* data = mmap(NULL, need, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (data == MAP_FAILED) {
        close(fd);
        return false;
    }
    struct wl_shm_pool* pool = wl_shm_create_pool(app->shm, fd, (int32_t)need);
    /* Android PixelFormat.RGBA_8888 matches WL_SHM_FORMAT_XBGR8888 byte-for-byte on LE ARM64 */
    struct wl_buffer* buf = wl_shm_pool_create_buffer(
        pool, 0, (int32_t)w, (int32_t)h, (int32_t)stride, WL_SHM_FORMAT_XBGR8888);
    wl_shm_pool_destroy(pool);
    wl_buffer_add_listener(buf, &buffer_listener, b);
    b->buffer = buf;
    b->data   = data;
    b->size   = need;
    b->fd     = fd;
    b->w      = w;
    b->h      = h;
    b->stride = stride;
    b->busy   = false;
    return true;
}

static bool remote_shmbuf_ensure(AppWin* app, int slot, uint32_t w, uint32_t h, uint32_t stride) {
    if (!app->remote_shm_pool || slot < 0 || slot > 1) return false;
    size_t need = (size_t)stride * (size_t)h;
    if (need == 0 || need > app->remote_slot_bytes) return false;
    ShmBuf* b = &app->remote_bufs[slot];
    if (b->buffer && b->w == w && b->h == h && b->stride == stride) {
        return true;
    }
    if (b->buffer) {
        wl_buffer_destroy(b->buffer);
        b->buffer = NULL;
    }
    int32_t offset = (int32_t)((size_t)slot * app->remote_slot_bytes);
    struct wl_buffer* buf = wl_shm_pool_create_buffer(
        app->remote_shm_pool, offset, (int32_t)w, (int32_t)h, (int32_t)stride, WL_SHM_FORMAT_XBGR8888);
    if (!buf) return false;
    wl_buffer_add_listener(buf, &buffer_listener, b);
    b->buffer = buf;
    b->w      = w;
    b->h      = h;
    b->stride = stride;
    b->busy   = false;
    return true;
}

static bool present_staged_frame(AppWin* app);

static void resume_vd_if_suspended(AppWin* app) {
    app->suspend_deadline_ms = 0;
    if (app->vis_probe_cb) {
        wl_callback_destroy(app->vis_probe_cb);
        app->vis_probe_cb = NULL;
    }
    if (app->vd_suspended && app->mcp_fd >= 0) {
        app->vd_suspended = false;
        send_input(app, KIND_VISIBILITY, 1, 0, 0.0f, 0.0f);
        if (app->frame_cb) {
            wl_callback_destroy(app->frame_cb);
            app->frame_cb = NULL;
        }
        send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
        present_staged_frame(app);
    }
}

static void on_vis_probe_done(void* data, struct wl_callback* cb, uint32_t time) {
    (void)time;
    AppWin* app = (AppWin*)data;
    if (cb) wl_callback_destroy(cb);
    if (app->vis_probe_cb == cb) app->vis_probe_cb = NULL;
    /* Compositor presented our surface, so the window is visible on screen. */
    resume_vd_if_suspended(app);
}

static const struct wl_callback_listener vis_probe_listener = {
    .done = on_vis_probe_done,
};

static void start_visibility_probe(AppWin* app) {
    if (!app->surface || !app->configured || app->mcp_fd < 0 || app->vd_suspended) {
        return;
    }
    if (!app->vis_probe_cb && !app->frame_cb) {
        app->vis_probe_cb = wl_surface_frame(app->surface);
        if (app->vis_probe_cb) {
            wl_callback_add_listener(app->vis_probe_cb, &vis_probe_listener, app);
            wl_surface_commit(app->surface);
            wl_display_flush(app->display);
        }
    }
    if (app->suspend_deadline_ms == 0) {
        app->suspend_deadline_ms = monotonic_ms() + 1500ULL;
    }
}

static void on_frame_cb_done(void* data, struct wl_callback* cb, uint32_t time) {
    (void)time;
    AppWin* app = (AppWin*)data;
    if (cb) wl_callback_destroy(cb);
    if (app->frame_cb == cb) app->frame_cb = NULL;
    if (app->vd_suspended) {
        resume_vd_if_suspended(app);
        return;
    }
    if (!app->activated) {
        /* Still visible on screen while unfocused (e.g. behind a shade/menu): defer suspend. */
        app->suspend_deadline_ms = 0;
    }
    /* Compositor presented our previous frame: replenish 1 credit and present any queued frame */
    send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
    present_staged_frame(app);
}

static const struct wl_callback_listener frame_cb_listener = {
    .done = on_frame_cb_done,
};

static void write_frame_stat(AppWin* app, bool is_shm, const uint8_t* px, uint32_t w, uint32_t h, uint32_t stride) {
    if (!app->stat_path[0]) return;
    uint32_t non_black = 0;
    uint32_t unique_colors = 0;
    if (px && w >= 16 && h >= 16 && stride >= w * 4) {
        uint8_t seen[256];
        memset(seen, 0, sizeof(seen));
        /* Sample a 16x32 grid (512 pixels) across the inner [5%..95%] viewport so any
           FLAG_SECURE blackout (all 0,0,0) or solid placeholder (unique_colors == 1) is caught! */
        for (uint32_t gy = 0; gy < 32; ++gy) {
            uint32_t y = (h * (5 + (gy * 90) / 31)) / 100;
            if (y >= h) y = h - 1;
            const uint8_t* row = px + (size_t)y * (size_t)stride;
            for (uint32_t gx = 0; gx < 16; ++gx) {
                uint32_t x = (w * (5 + (gx * 90) / 15)) / 100;
                if (x >= w) x = w - 1;
                const uint8_t* p = row + (size_t)x * 4U;
                uint32_t r = p[0], g = p[1], b = p[2];
                if (r + g + b > 24U) {
                    non_black++;
                }
                uint8_t bucket = (uint8_t)(((r >> 5) << 5) | ((g >> 5) << 2) | (b >> 6));
                if (!seen[bucket]) {
                    seen[bucket] = 1;
                    unique_colors++;
                }
            }
        }
    }
    char tmp_path[540];
    snprintf(tmp_path, sizeof(tmp_path), "%s.tmp", app->stat_path);
    int fd = open(tmp_path, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0) return;
    char buf[320];
    int len = snprintf(
        buf, sizeof(buf),
        "frames=%llu\nshm=%d\nw=%u\nh=%u\nnon_black=%u\nunique_colors=%u\n",
        (unsigned long long)app->frames_presented,
        is_shm ? 1 : 0,
        app->vd_w,
        app->vd_h,
        non_black,
        unique_colors);
    if (len > 0) {
        (void)write_all(fd, buf, (size_t)len);
    }
    close(fd);
    rename(tmp_path, app->stat_path);
}

static void dmabuf_buf_release(void* data, struct wl_buffer* buf) {
    DmabufCacheSlot* slot = (DmabufCacheSlot*)data;
    if (slot) {
        slot->busy = false;
    } else {
        wl_buffer_destroy(buf);
    }
}
static const struct wl_buffer_listener dmabuf_buf_listener = {
    .release = dmabuf_buf_release,
};

static void update_opaque_region(AppWin* app) {
    if (!app->compositor || !app->surface) return;
    int32_t w = app->logical_w > 0 ? app->logical_w : 480;
    int32_t h = app->logical_h > 0 ? app->logical_h : 984;
    struct wl_region* region = wl_compositor_create_region(app->compositor);
    if (!region) return;
    wl_region_add(region, 0, 0, w, h);
    wl_surface_set_opaque_region(app->surface, region);
    wl_region_destroy(region);
}

static struct wl_buffer* dmabuf_cache_acquire(AppWin* app, int dmabuf_fd,
                                              uint32_t w, uint32_t h,
                                              uint32_t stride, uint32_t fmt) {
    /* Android VirtualDisplay RGBA_8888/BGRA_8888 frames are full-screen opaque apps;
       coerce alpha-enabled fourccs to opaque XBGR8888/XRGB8888 so the Wayland compositor
       never alpha-blends the desktop wallpaper through translucent Android window regions. */
    if (fmt == 0x34324241U) { /* DRM_FORMAT_ABGR8888 -> DRM_FORMAT_XBGR8888 */
        fmt = 0x34324258U;
    } else if (fmt == 0x34325241U) { /* DRM_FORMAT_ARGB8888 -> DRM_FORMAT_XRGB8888 */
        fmt = 0x34325258U;
    }
    struct stat st;
    ino_t ino = (fstat(dmabuf_fd, &st) == 0) ? st.st_ino : 0;
    app->dmabuf_use_seq++;

    if (ino != 0) {
        for (int i = 0; i < DMABUF_CACHE_SLOTS; i++) {
            DmabufCacheSlot* s = &app->dmabuf_cache[i];
            if (s->buffer && s->ino == ino && s->w == w && s->h == h &&
                s->stride == stride && s->fmt == fmt) {
                close(dmabuf_fd);
                s->last_used = app->dmabuf_use_seq;
                s->busy = true;
                app->dmabuf_hits++;
                return s->buffer;
            }
        }
    }

    struct zwp_linux_buffer_params_v1* params = zwp_linux_dmabuf_v1_create_params(app->dmabuf);
    zwp_linux_buffer_params_v1_add(params, dmabuf_fd, 0, 0, stride, 0, 0);
    struct wl_buffer* buf = zwp_linux_buffer_params_v1_create_immed(
        params, (int32_t)w, (int32_t)h, fmt, 0);
    zwp_linux_buffer_params_v1_destroy(params);
    close(dmabuf_fd);
    if (!buf) return NULL;
    app->dmabuf_misses++;

    if (ino != 0) {
        int pick = -1;
        uint64_t oldest = UINT64_MAX;
        for (int i = 0; i < DMABUF_CACHE_SLOTS; i++) {
            if (!app->dmabuf_cache[i].buffer) {
                pick = i;
                break;
            }
            if (!app->dmabuf_cache[i].busy && app->dmabuf_cache[i].last_used < oldest) {
                oldest = app->dmabuf_cache[i].last_used;
                pick = i;
            }
        }
        if (pick >= 0) {
            DmabufCacheSlot* s = &app->dmabuf_cache[pick];
            if (s->buffer) wl_buffer_destroy(s->buffer);
            s->buffer    = buf;
            s->ino       = ino;
            s->w         = w;
            s->h         = h;
            s->stride    = stride;
            s->fmt       = fmt;
            s->last_used = app->dmabuf_use_seq;
            s->busy      = true;
            wl_buffer_add_listener(buf, &dmabuf_buf_listener, s);
            return buf;
        }
    }

    wl_buffer_add_listener(buf, &dmabuf_buf_listener, NULL);
    return buf;
}

static bool present_staged_frame(AppWin* app) {
    if (!app->configured || !app->surface || !app->shm) return false;
    /* Wait for Wayland compositor VSYNC callback before committing next frame:
       when swiped Home / off-screen, frame_cb pauses and background CPU drops to 0.0%! */
    if (app->frame_cb != NULL) return false;

    pthread_mutex_lock(&app->stage_mu);
    if (!app->stage_dirty || app->stage_w == 0 || app->stage_h == 0) {
        pthread_mutex_unlock(&app->stage_mu);
        return false;
    }
    uint32_t w          = app->stage_w;
    uint32_t h          = app->stage_h;
    uint32_t stride     = app->stage_stride;
    bool     is_shm     = app->stage_is_shm;
    bool     is_dmabuf  = app->stage_is_dmabuf;
    int      dmabuf_fd  = app->stage_dmabuf_fd;
    uint32_t dmabuf_fmt = app->stage_dmabuf_fmt;
    int      slot       = app->stage_shm_slot;

    struct wl_buffer* attach_buf = NULL;
    const uint8_t*    stat_px    = NULL;
    if (is_dmabuf) {
        app->stage_dmabuf_fd = -1;
        app->stage_is_dmabuf = false;
        app->stage_dirty     = false;
        pthread_mutex_unlock(&app->stage_mu);

        if (!app->dmabuf || dmabuf_fd < 0) {
            if (dmabuf_fd >= 0) close(dmabuf_fd);
            send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
            return false;
        }
        attach_buf = dmabuf_cache_acquire(app, dmabuf_fd, w, h, stride, dmabuf_fmt);
        if (!attach_buf) {
            send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
            return false;
        }
    } else if (is_shm) {
        if (!remote_shmbuf_ensure(app, slot, w, h, stride)) {
            app->stage_dirty = false;
            pthread_mutex_unlock(&app->stage_mu);
            send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
            return false;
        }
        app->remote_bufs[slot].busy = true;
        attach_buf = app->remote_bufs[slot].buffer;
        if (app->remote_shm_map && app->remote_shm_map != MAP_FAILED) {
            stat_px = (const uint8_t*)app->remote_shm_map + ((size_t)slot * app->remote_slot_bytes);
        }
        app->stage_dirty = false;
        pthread_mutex_unlock(&app->stage_mu);
    } else {
        if (!app->stage_pixels) {
            pthread_mutex_unlock(&app->stage_mu);
            return false;
        }
        size_t bytes = (size_t)stride * (size_t)h;
        int idx = app->cur_buf;
        if (app->bufs[idx].busy) idx = 1 - idx;
        ShmBuf* b = &app->bufs[idx];
        if (!shmbuf_ensure(app, b, w, h, stride)) {
            app->stage_dirty = false;
            pthread_mutex_unlock(&app->stage_mu);
            send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
            return false;
        }
        memcpy(b->data, app->stage_pixels, bytes);
        app->stage_dirty = false;
        pthread_mutex_unlock(&app->stage_mu);
        b->busy      = true;
        app->cur_buf = 1 - idx;
        attach_buf   = b->buffer;
        stat_px      = (const uint8_t*)b->data;
    }

    app->last_buf_w = w;
    app->last_buf_h = h;
    apply_viewport_aspect_safe(app, w, h);
    app->viewport_dirty = false;
    /* If the incoming frame dimensions disagree with our requested VirtualDisplay size
       while focused, re-request KIND_RESIZE (throttled: 500 ms cooldown, max 3 retries/target)
       so Android relayouts to match 1:1 without flooding resize requests. */
    if (app->activated && app->mcp_fd >= 0 && app->vd_w >= 320U && app->vd_h >= 320U &&
        (w != app->vd_w || h != app->vd_h)) {
        uint64_t now_ms = monotonic_ms();
        if (app->last_resize_req_w != app->vd_w || app->last_resize_req_h != app->vd_h) {
            app->last_resize_req_w = app->vd_w;
            app->last_resize_req_h = app->vd_h;
            app->resize_req_retries = 0;
            app->last_resize_req_ms = 0;
        }
        if (app->resize_req_retries < 3U &&
            (app->last_resize_req_ms == 0 || now_ms - app->last_resize_req_ms >= 500ULL)) {
            app->last_resize_req_ms = now_ms;
            app->resize_req_retries++;
            send_input(app, KIND_RESIZE, (int32_t)app->vd_w, (int32_t)app->vd_h, 0.0f, 0.0f);
        }
    } else if (w == app->vd_w && h == app->vd_h) {
        app->resize_req_retries = 0;
    }
    app->frame_cb = wl_surface_frame(app->surface);
    wl_callback_add_listener(app->frame_cb, &frame_cb_listener, app);
    if (!app->activated && !app->vd_suspended && app->suspend_deadline_ms == 0) {
        app->suspend_deadline_ms = monotonic_ms() + 1500ULL;
    }
    wl_surface_attach(app->surface, attach_buf, 0, 0);
    wl_surface_damage_buffer(app->surface, 0, 0, (int32_t)w, (int32_t)h);
    wl_surface_commit(app->surface);
    wl_display_flush(app->display);

    app->frames_presented++;
    const char* stats_env = getenv("ANDY_APP_WIN_STATS");
    if (stats_env && stats_env[0] == '1' &&
        (app->frames_presented == 2 || app->frames_presented == 5 || (app->frames_presented % 300) == 0)) {
        write_frame_stat(app, is_shm, stat_px, w, h, stride);
    }
    return true;
}

static bool read_all_with_fd(int fd, void* buf, size_t len, int* out_fd) {
    if (out_fd) *out_fd = -1;
    uint8_t* p = (uint8_t*)buf;
    size_t got = 0;
    while (got < len) {
        struct iovec iov = { .iov_base = p + got, .iov_len = len - got };
        union {
            char cbuf[CMSG_SPACE(sizeof(int) * 2)];
            struct cmsghdr align;
        } u;
        memset(&u, 0, sizeof(u));
        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov        = &iov;
        msg.msg_iovlen     = 1;
        msg.msg_control    = u.cbuf;
        msg.msg_controllen = sizeof(u.cbuf);
        ssize_t n = recvmsg(fd, &msg, MSG_CMSG_CLOEXEC);
        if (n < 0) {
            if (errno == EINTR) continue;
            if (out_fd && *out_fd >= 0) { close(*out_fd); *out_fd = -1; }
            return false;
        }
        if (n == 0) {
            if (out_fd && *out_fd >= 0) { close(*out_fd); *out_fd = -1; }
            return false;
        }
        for (struct cmsghdr* cm = CMSG_FIRSTHDR(&msg); cm != NULL; cm = CMSG_NXTHDR(&msg, cm)) {
            if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS &&
                cm->cmsg_len >= CMSG_LEN(sizeof(int))) {
                int rfd = -1;
                memcpy(&rfd, CMSG_DATA(cm), sizeof(int));
                if (rfd >= 0) {
                    if (out_fd) {
                        if (*out_fd >= 0) close(*out_fd);
                        *out_fd = rfd;
                    } else {
                        close(rfd);
                    }
                }
            }
        }
        got += (size_t)n;
    }
    return true;
}

static void* frame_reader_thread(void* arg) {
    AppWin* app = (AppWin*)arg;
    struct FrameHdr hdr;
    uint8_t* tmp = NULL;
    size_t tmp_cap = 0;

    while (atomic_load(&app->running) && !g_stop) {
        int recv_fd = -1;
        if (!read_all_with_fd(app->mcp_fd, &hdr, sizeof(hdr), &recv_fd)) break;
        if (hdr.magic == FRAME_DMABUF_MAGIC_LE) {
            if (recv_fd < 0 || hdr.width == 0 || hdr.height == 0 || hdr.stride == 0) {
                if (recv_fd >= 0) close(recv_fd);
                /* b = -1 tells VirtualWindowManager to fall back cleanly to wl_shm */
                send_input(app, KIND_ACK_FRAME, 1, -1, 0.0f, 0.0f);
                continue;
            }
            bool coalesced = false;
            pthread_mutex_lock(&app->stage_mu);
            coalesced = app->stage_dirty;
            if (app->stage_dmabuf_fd >= 0) {
                close(app->stage_dmabuf_fd);
            }
            app->stage_w          = hdr.width;
            app->stage_h          = hdr.height;
            app->stage_stride     = hdr.stride;
            app->stage_dmabuf_fd  = recv_fd;
            app->stage_dmabuf_fmt = hdr.len;
            app->stage_is_dmabuf  = true;
            app->stage_is_shm     = false;
            app->stage_dirty      = true;
            pthread_mutex_unlock(&app->stage_mu);

            if (coalesced) {
                send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
            }
            uint64_t one = 1;
            ssize_t ignored = write(app->frame_efd, &one, sizeof(one));
            (void)ignored;
            continue;
        }
        if (recv_fd >= 0) {
            close(recv_fd);
            recv_fd = -1;
        }
        if (hdr.magic == FRAME_IME_MAGIC_LE) {
            pthread_mutex_lock(&app->stage_mu);
            app->ime_wanted  = (hdr.width != 0);
            app->ime_purpose = hdr.height;
            app->ime_hint    = hdr.stride;
            app->ime_serial  = hdr.len;
            app->ime_dirty   = true;
            pthread_mutex_unlock(&app->stage_mu);
            uint64_t one = 1;
            ssize_t ignored = write(app->frame_efd, &one, sizeof(one));
            (void)ignored;
            continue;
        }
        if (hdr.magic == FRAME_SHM_MAGIC_LE) {
            if (hdr.width == 0 || hdr.height == 0 || hdr.stride == 0 || hdr.len > 1) {
                break;
            }
            bool coalesced = false;
            pthread_mutex_lock(&app->stage_mu);
            coalesced          = app->stage_dirty;
            if (app->stage_dmabuf_fd >= 0) {
                close(app->stage_dmabuf_fd);
                app->stage_dmabuf_fd = -1;
            }
            app->stage_is_dmabuf = false;
            app->stage_w       = hdr.width;
            app->stage_h       = hdr.height;
            app->stage_stride  = hdr.stride;
            app->stage_shm_slot = (int)(hdr.len & 1U);
            app->stage_is_shm  = true;
            app->stage_dirty   = true;
            pthread_mutex_unlock(&app->stage_mu);

            if (coalesced) {
                /* Replaced an uncommitted staged frame: return its credit immediately */
                send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
            }
            uint64_t one = 1;
            ssize_t ignored = write(app->frame_efd, &one, sizeof(one));
            (void)ignored;
            continue;
        }
        if (hdr.magic != FRAME_MAGIC_LE || hdr.width == 0 || hdr.height == 0 ||
            hdr.len == 0 || hdr.len > 32 * 1024 * 1024) {
            break;
        }
        if (tmp_cap < hdr.len) {
            uint8_t* nt = (uint8_t*)realloc(tmp, hdr.len);
            if (!nt) break;
            tmp = nt;
            tmp_cap = hdr.len;
        }
        if (!read_all(app->mcp_fd, tmp, hdr.len)) break;

        bool coalesced = false;
        pthread_mutex_lock(&app->stage_mu);
        if (app->stage_cap < hdr.len) {
            uint8_t* ns = (uint8_t*)realloc(app->stage_pixels, hdr.len);
            if (!ns) {
                pthread_mutex_unlock(&app->stage_mu);
                break;
            }
            app->stage_pixels = ns;
            app->stage_cap = hdr.len;
        }
        coalesced          = app->stage_dirty;
        if (app->stage_dmabuf_fd >= 0) {
            close(app->stage_dmabuf_fd);
            app->stage_dmabuf_fd = -1;
        }
        app->stage_is_dmabuf = false;
        memcpy(app->stage_pixels, tmp, hdr.len);
        app->stage_w       = hdr.width;
        app->stage_h       = hdr.height;
        app->stage_stride  = hdr.stride;
        app->stage_is_shm  = false;
        app->stage_dirty   = true;
        pthread_mutex_unlock(&app->stage_mu);

        if (coalesced) {
            send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
        }
        uint64_t one = 1;
        ssize_t ignored = write(app->frame_efd, &one, sizeof(one));
        (void)ignored;
    }

    free(tmp);
    atomic_store(&app->running, false);
    uint64_t one = 1;
    ssize_t ignored = write(app->frame_efd, &one, sizeof(one));
    (void)ignored;
    return NULL;
}

/* Wayland Touch */
static void touch_slot_set(AppWin* app, int32_t id, float x, float y, bool is_down) {
    int free_idx = -1;
    for (int i = 0; i < MAX_TOUCH_SLOTS; ++i) {
        if (app->touch_slots[i].active && app->touch_slots[i].id == id) {
            app->touch_slots[i].x = x;
            app->touch_slots[i].y = y;
            if (is_down) {
                app->touch_slots[i].down_x = x;
                app->touch_slots[i].down_y = y;
            }
            return;
        }
        if (!app->touch_slots[i].active && free_idx < 0) free_idx = i;
    }
    if (free_idx >= 0) {
        app->touch_slots[free_idx].active = true;
        app->touch_slots[free_idx].id = id;
        app->touch_slots[free_idx].down_x = x;
        app->touch_slots[free_idx].down_y = y;
        app->touch_slots[free_idx].x = x;
        app->touch_slots[free_idx].y = y;
    }
}

static bool touch_slot_take(AppWin* app, int32_t id, float* ox, float* oy, bool* is_tap) {
    for (int i = 0; i < MAX_TOUCH_SLOTS; ++i) {
        if (app->touch_slots[i].active && app->touch_slots[i].id == id) {
            *ox = app->touch_slots[i].x;
            *oy = app->touch_slots[i].y;
            if (is_tap) {
                float dx = app->touch_slots[i].x - app->touch_slots[i].down_x;
                float dy = app->touch_slots[i].y - app->touch_slots[i].down_y;
                if (dx < 0.0f) dx = -dx;
                if (dy < 0.0f) dy = -dy;
                *is_tap = (dx < 48.0f && dy < 48.0f);
            }
            app->touch_slots[i].active = false;
            return true;
        }
    }
    *ox = 0.0f;
    *oy = 0.0f;
    if (is_tap) *is_tap = false;
    return false;
}

static void touch_down(void* data, struct wl_touch* t, uint32_t serial, uint32_t time,
                       struct wl_surface* surf, int32_t id, wl_fixed_t fx, wl_fixed_t fy) {
    (void)t; (void)serial; (void)time; (void)surf;
    AppWin* app = (AppWin*)data;
    float x, y;
    map_coords(app, wl_fixed_to_double(fx), wl_fixed_to_double(fy), &x, &y);
    touch_slot_set(app, id, x, y, true);
    send_input(app, KIND_TOUCH, TOUCH_DOWN, id, x, y);
}

static void sync_text_input(AppWin* app, bool force);

static void touch_up(void* data, struct wl_touch* t, uint32_t serial, uint32_t time, int32_t id) {
    (void)t; (void)serial; (void)time;
    AppWin* app = (AppWin*)data;
    float x = 0.0f, y = 0.0f;
    bool is_tap = false;
    touch_slot_take(app, id, &x, &y, &is_tap);
    send_input(app, KIND_TOUCH, TOUCH_UP, id, x, y);
    if (app->osk_user_hidden && app->ti_focused && is_tap) {
        pthread_mutex_lock(&app->stage_mu);
        bool wanted = app->ime_wanted;
        if (wanted) {
            app->ime_serial++;
            app->ime_dirty = true;
        }
        pthread_mutex_unlock(&app->stage_mu);
        if (wanted) {
            app->osk_user_hidden = false;
            sync_text_input(app, true);
        }
    }
}

static void touch_motion(void* data, struct wl_touch* t, uint32_t time, int32_t id,
                         wl_fixed_t fx, wl_fixed_t fy) {
    (void)t; (void)time;
    AppWin* app = (AppWin*)data;
    float x, y;
    map_coords(app, wl_fixed_to_double(fx), wl_fixed_to_double(fy), &x, &y);
    touch_slot_set(app, id, x, y, false);
    send_input(app, KIND_TOUCH, TOUCH_MOVE, id, x, y);
}

static void touch_frame(void* data, struct wl_touch* t) { (void)data; (void)t; }

static void touch_cancel(void* data, struct wl_touch* t) {
    (void)t;
    AppWin* app = (AppWin*)data;
    for (int i = 0; i < MAX_TOUCH_SLOTS; ++i) app->touch_slots[i].active = false;
    send_input(app, KIND_TOUCH, TOUCH_CANCEL, 0, 0.0f, 0.0f);
}

static void touch_shape(void* data, struct wl_touch* t, int32_t id, wl_fixed_t maj, wl_fixed_t min) {
    (void)data; (void)t; (void)id; (void)maj; (void)min;
}

static void touch_orientation(void* data, struct wl_touch* t, int32_t id, wl_fixed_t ori) {
    (void)data; (void)t; (void)id; (void)ori;
}

static const struct wl_touch_listener touch_listener = {
    .down        = touch_down,
    .up          = touch_up,
    .motion      = touch_motion,
    .frame       = touch_frame,
    .cancel      = touch_cancel,
    .shape       = touch_shape,
    .orientation = touch_orientation,
};

/* Wayland Pointer (mouse/docked fallback) */
static void ptr_enter(void* data, struct wl_pointer* p, uint32_t serial, struct wl_surface* s,
                      wl_fixed_t fx, wl_fixed_t fy) {
    (void)p; (void)serial; (void)s;
    AppWin* app = (AppWin*)data;
    app->ptr_x = wl_fixed_to_double(fx);
    app->ptr_y = wl_fixed_to_double(fy);
}
static void ptr_leave(void* data, struct wl_pointer* p, uint32_t serial, struct wl_surface* s) {
    (void)data; (void)p; (void)serial; (void)s;
}
static void ptr_motion(void* data, struct wl_pointer* p, uint32_t time, wl_fixed_t fx, wl_fixed_t fy) {
    (void)p; (void)time;
    AppWin* app = (AppWin*)data;
    app->ptr_x = wl_fixed_to_double(fx);
    app->ptr_y = wl_fixed_to_double(fy);
    if (app->ptr_down) {
        float x, y;
        map_coords(app, app->ptr_x, app->ptr_y, &x, &y);
        send_input(app, KIND_TOUCH, TOUCH_MOVE, 0, x, y);
    }
}
static void ptr_button(void* data, struct wl_pointer* p, uint32_t serial, uint32_t time,
                       uint32_t button, uint32_t state) {
    (void)p; (void)serial; (void)time;
    AppWin* app = (AppWin*)data;
    if (button == 0x110 /* BTN_LEFT */) {
        float x, y;
        map_coords(app, app->ptr_x, app->ptr_y, &x, &y);
        if (state == WL_POINTER_BUTTON_STATE_PRESSED) {
            app->ptr_down = true;
            send_input(app, KIND_TOUCH, TOUCH_DOWN, 0, x, y);
        } else {
            app->ptr_down = false;
            send_input(app, KIND_TOUCH, TOUCH_UP, 0, x, y);
        }
    } else if (button == 0x111 /* BTN_RIGHT */ && state == WL_POINTER_BUTTON_STATE_PRESSED) {
        send_input(app, KIND_BACK, 0, 0, 0.0f, 0.0f);
    }
}
static void ptr_axis(void* d, struct wl_pointer* p, uint32_t t, uint32_t a, wl_fixed_t v) {
    (void)d; (void)p; (void)t; (void)a; (void)v;
}
static void ptr_frame(void* d, struct wl_pointer* p) { (void)d; (void)p; }
static void ptr_axis_src(void* d, struct wl_pointer* p, uint32_t s) { (void)d; (void)p; (void)s; }
static void ptr_axis_stop(void* d, struct wl_pointer* p, uint32_t t, uint32_t a) { (void)d; (void)p; (void)t; (void)a; }
static void ptr_axis_disc(void* d, struct wl_pointer* p, uint32_t a, int32_t s) { (void)d; (void)p; (void)a; (void)s; }

static const struct wl_pointer_listener pointer_listener = {
    .enter         = ptr_enter,
    .leave         = ptr_leave,
    .motion        = ptr_motion,
    .button        = ptr_button,
    .axis          = ptr_axis,
    .frame         = ptr_frame,
    .axis_source   = ptr_axis_src,
    .axis_stop     = ptr_axis_stop,
    .axis_discrete = ptr_axis_disc,
};

/* Wayland Keyboard (full libxkbcommon decoding for virtual-keyboard OSKs, wtype, & physical keyboards) */
static void kb_keymap(void* data, struct wl_keyboard* k, uint32_t format, int32_t fd, uint32_t sz) {
    (void)k;
    AppWin* app = (AppWin*)data;
    if (fd < 0) return;
    if (format != WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1 || sz == 0 || !app->xkb_ctx) {
        close(fd);
        return;
    }
    char* map_str = (char*)mmap(NULL, sz, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    if (map_str == MAP_FAILED) return;

    struct xkb_keymap* km = xkb_keymap_new_from_string(
        app->xkb_ctx, map_str, XKB_KEYMAP_FORMAT_TEXT_V1, XKB_KEYMAP_COMPILE_NO_FLAGS);
    munmap(map_str, sz);
    if (!km) return;

    struct xkb_state* st = xkb_state_new(km);
    if (!st) {
        xkb_keymap_unref(km);
        return;
    }
    if (app->xkb_state) xkb_state_unref(app->xkb_state);
    if (app->xkb_keymap) xkb_keymap_unref(app->xkb_keymap);
    app->xkb_keymap = km;
    app->xkb_state  = st;
}
static void kb_enter(void* d, struct wl_keyboard* k, uint32_t s, struct wl_surface* sf, struct wl_array* keys) {
    (void)d; (void)k; (void)s; (void)sf; (void)keys;
}
static void kb_leave(void* d, struct wl_keyboard* k, uint32_t s, struct wl_surface* sf) {
    (void)d; (void)k; (void)s; (void)sf;
}
static void kb_key(void* data, struct wl_keyboard* k, uint32_t serial, uint32_t time,
                   uint32_t key, uint32_t state) {
    (void)k; (void)serial; (void)time;
    AppWin* app = (AppWin*)data;
    if (state != WL_KEYBOARD_KEY_STATE_PRESSED) {
        return;
    }
    if (app->xkb_state) {
        xkb_keycode_t xkb_kc = (xkb_keycode_t)(key + 8U);
        xkb_keysym_t sym = xkb_state_key_get_one_sym(app->xkb_state, xkb_kc);
        bool ctrl  = xkb_state_mod_name_is_active(app->xkb_state, XKB_MOD_NAME_CTRL,  XKB_STATE_MODS_EFFECTIVE) > 0;
        bool alt   = xkb_state_mod_name_is_active(app->xkb_state, XKB_MOD_NAME_ALT,   XKB_STATE_MODS_EFFECTIVE) > 0;
        bool shift = xkb_state_mod_name_is_active(app->xkb_state, XKB_MOD_NAME_SHIFT, XKB_STATE_MODS_EFFECTIVE) > 0;

        /* Navigation: back gesture (`wtype -k Escape`), XF86Back/Forward, Alt+Left/Right */
        if (sym == XKB_KEY_Escape || sym == XKB_KEY_XF86Back || (alt && sym == XKB_KEY_Left)) {
            send_input(app, KIND_BACK, 0, 0, 0.0f, 0.0f);
            return;
        }
        if (sym == XKB_KEY_XF86Forward || (alt && sym == XKB_KEY_Right)) {
            send_input(app, KIND_FORWARD, 0, 0, 0.0f, 0.0f);
            return;
        }
        /* Clipboard shortcuts (Ctrl+C/V/X/A, Shift+Insert, Ctrl+Insert, Shift+Delete, XF86Paste/Copy/Cut) */
        if (sym == XKB_KEY_XF86Paste || (shift && !ctrl && !alt && sym == XKB_KEY_Insert)) {
            send_input(app, KIND_CONTEXT_ACTION, CTX_PASTE, 0, 0, 0);
            return;
        }
        if (sym == XKB_KEY_XF86Copy || (ctrl && !shift && !alt && sym == XKB_KEY_Insert)) {
            send_input(app, KIND_CONTEXT_ACTION, CTX_COPY, 0, 0, 0);
            return;
        }
        if (sym == XKB_KEY_XF86Cut || (shift && !ctrl && !alt && sym == XKB_KEY_Delete)) {
            send_input(app, KIND_CONTEXT_ACTION, CTX_CUT, 0, 0, 0);
            return;
        }
        if (ctrl && !alt) {
            if (sym == XKB_KEY_c || sym == XKB_KEY_C) { send_input(app, KIND_CONTEXT_ACTION, CTX_COPY, 0, 0, 0); return; }
            if (sym == XKB_KEY_v || sym == XKB_KEY_V) { send_input(app, KIND_CONTEXT_ACTION, CTX_PASTE, 0, 0, 0); return; }
            if (sym == XKB_KEY_x || sym == XKB_KEY_X) { send_input(app, KIND_CONTEXT_ACTION, CTX_CUT, 0, 0, 0); return; }
            if (sym == XKB_KEY_a || sym == XKB_KEY_A) { send_input(app, KIND_CONTEXT_ACTION, CTX_SELECT_ALL, 0, 0, 0); return; }
        }
        /* Editing & cursor keys */
        if (sym == XKB_KEY_BackSpace) {
            send_input(app, KIND_DELETE, 1, 0, 0.0f, 0.0f);
            return;
        }
        if (sym == XKB_KEY_Return || sym == XKB_KEY_KP_Enter) {
            send_input(app, KIND_ENTER, 0, 0, 0.0f, 0.0f);
            return;
        }
        if (sym == XKB_KEY_Tab || sym == XKB_KEY_ISO_Left_Tab) {
            send_input(app, KIND_KEY, 0, 15, 0.0f, 0.0f);
            return;
        }
        if (sym == XKB_KEY_Up)     { send_input(app, KIND_KEY, 0, 103, 0, 0); return; }
        if (sym == XKB_KEY_Left)   { send_input(app, KIND_KEY, 0, 105, 0, 0); return; }
        if (sym == XKB_KEY_Right)  { send_input(app, KIND_KEY, 0, 106, 0, 0); return; }
        if (sym == XKB_KEY_Down)   { send_input(app, KIND_KEY, 0, 108, 0, 0); return; }
        if (sym == XKB_KEY_Home)   { send_input(app, KIND_KEY, 0, 102, 0, 0); return; }
        if (sym == XKB_KEY_End)    { send_input(app, KIND_KEY, 0, 107, 0, 0); return; }
        if (sym == XKB_KEY_Delete) { send_input(app, KIND_KEY, 0, 111, 0, 0); return; }

        /* Printable UTF-8 text (letters, digits, symbols, diacritics, dynamic wtype/virtual-keyboard keysyms) */
        if (!ctrl && !alt) {
            char utf8[64];
            int n = xkb_state_key_get_utf8(app->xkb_state, xkb_kc, utf8, sizeof(utf8));
            if (n > 0 && ((unsigned char)utf8[0] >= 0x20U)) {
                send_utf8_text(app, utf8);
                return;
            }
        }
        /* Ignore pure modifier / XF86 OSK control keys so they never inject stray Android events */
        return;
    }

    /* Fallback if compositor never sent a keymap */
    if (key == 1U || key == 158U) {
        send_input(app, KIND_BACK, 0, 0, 0.0f, 0.0f);
    } else if (key == 159U) {
        send_input(app, KIND_FORWARD, 0, 0, 0.0f, 0.0f);
    } else if (key == 14U) {
        send_input(app, KIND_DELETE, 1, 0, 0.0f, 0.0f);
    } else if (key == 28U) {
        send_input(app, KIND_ENTER, 0, 0, 0.0f, 0.0f);
    } else {
        send_input(app, KIND_KEY, 0, (int32_t)key, 0.0f, 0.0f);
    }
}
static void kb_mods(void* data, struct wl_keyboard* k, uint32_t s, uint32_t dep, uint32_t lat, uint32_t lck, uint32_t grp) {
    (void)k; (void)s;
    AppWin* app = (AppWin*)data;
    if (app->xkb_state) {
        xkb_state_update_mask(app->xkb_state, dep, lat, lck, 0, 0, grp);
    }
}
static void kb_repeat(void* d, struct wl_keyboard* k, int32_t r, int32_t dl) {
    (void)d; (void)k; (void)r; (void)dl;
}

static const struct wl_keyboard_listener keyboard_listener = {
    .keymap      = kb_keymap,
    .enter       = kb_enter,
    .leave       = kb_leave,
    .key         = kb_key,
    .modifiers   = kb_mods,
    .repeat_info = kb_repeat,
};

static void seat_caps(void* data, struct wl_seat* seat, uint32_t caps) {
    AppWin* app = (AppWin*)data;
    if ((caps & WL_SEAT_CAPABILITY_TOUCH) && !app->touch) {
        app->touch = wl_seat_get_touch(seat);
        wl_touch_add_listener(app->touch, &touch_listener, app);
    }
    if ((caps & WL_SEAT_CAPABILITY_POINTER) && !app->pointer) {
        app->pointer = wl_seat_get_pointer(seat);
        wl_pointer_add_listener(app->pointer, &pointer_listener, app);
    }
    if ((caps & WL_SEAT_CAPABILITY_KEYBOARD) && !app->keyboard) {
        app->keyboard = wl_seat_get_keyboard(seat);
        wl_keyboard_add_listener(app->keyboard, &keyboard_listener, app);
    }
}
static void seat_name(void* d, struct wl_seat* s, const char* name) { (void)d; (void)s; (void)name; }
static const struct wl_seat_listener seat_listener = {
    .capabilities = seat_caps,
    .name         = seat_name,
};

static void xdg_wm_base_ping(void* d, struct xdg_wm_base* base, uint32_t serial) {
    (void)d;
    xdg_wm_base_pong(base, serial);
}
static const struct xdg_wm_base_listener xdg_wm_base_listener = {
    .ping = xdg_wm_base_ping,
};

static void xdg_surface_configure(void* data, struct xdg_surface* xs, uint32_t serial) {
    AppWin* app = (AppWin*)data;
    xdg_surface_ack_configure(xs, serial);
    app->configured = true;
    bool presented = present_staged_frame(app);
    if (!presented && app->viewport_dirty && app->surface && app->last_buf_w > 0 && app->last_buf_h > 0) {
        app->viewport_dirty = false;
        wl_surface_commit(app->surface);
        wl_display_flush(app->display);
    }
}
static const struct xdg_surface_listener xdg_surface_listener = {
    .configure = xdg_surface_configure,
};

static void recompute_vd_size(AppWin* app, bool send_resize, bool force_scale) {
    int32_t lw = app->logical_w > 0 ? app->logical_w : 480;
    int32_t lh = app->logical_h > 0 ? app->logical_h : 984;
    uint32_t target_w = 0;
    uint32_t target_h = 0;

    if (app->scale_120 > 0) {
        /* Exact 1:1 physical pixel mapping via wp_fractional_scale_v1 (e.g. 480 * 270 / 120 = 1080) */
        target_w = (uint32_t)(((uint64_t)lw * (uint64_t)app->scale_120 + 60ULL) / 120ULL);
        target_h = (uint32_t)(((uint64_t)lh * (uint64_t)app->scale_120 + 60ULL) / 120ULL);
    } else if (app->output_phys_w > 0) {
        uint32_t phys_w = app->output_phys_w;
        uint32_t phys_h = app->output_phys_h > 0 ? app->output_phys_h : app->output_phys_w;
        uint32_t phys_short = phys_w < phys_h ? phys_w : phys_h;
        uint32_t phys_long  = phys_w > phys_h ? phys_w : phys_h;
        target_w = (lw > lh) ? phys_long : phys_short;
        target_h = (uint32_t)(((uint64_t)lh * (uint64_t)target_w + (uint64_t)(lw / 2)) / (uint64_t)lw);
    } else {
        uint32_t sc = app->output_int_scale > 0 ? app->output_int_scale : 2U;
        target_w = (uint32_t)lw * sc;
        target_h = (uint32_t)lh * sc;
    }

    target_w = (target_w + 1U) & ~1U;
    target_h = (target_h + 1U) & ~1U;
    if (target_w < 320U) target_w = 320U;
    if (target_w > 3200U) target_w = 3200U;
    if (target_h < 320U) target_h = 320U;
    if (target_h > 3200U) target_h = 3200U;

    if (target_w != app->vd_w || target_h != app->vd_h) {
        if (!send_resize || app->mcp_fd < 0) {
            /* Pre-handshake initial sizing: record exact dimensions for app/stream */
            app->vd_w = target_w;
            app->vd_h = target_h;
            return;
        }
        /* Post-handshake runtime resize:
         * 1. Ignore transient unfocused resizes EXCEPT when wp_fractional_scale_v1 delivers the
         *    exact monitor scale (force_scale=true) OR when the window height grows back by >= 200 px
         *    (e.g. OSK closed while focus briefly transitioned away, preventing a stuck shrunk display).
         * 2. Honor any real size change > 4 px so touch coordinates stay 1:1 aligned. */
        uint32_t dw = (target_w > app->vd_w) ? (target_w - app->vd_w) : (app->vd_w - target_w);
        uint32_t dh = (target_h > app->vd_h) ? (target_h - app->vd_h) : (app->vd_h - target_h);
        bool osk_reexpand = (dw == 0 && target_h > app->vd_h && (target_h - app->vd_h) >= 200U);
        if (!force_scale && !app->activated && !osk_reexpand) {
            return;
        }
        if (!force_scale && dw == 0 && dh <= 4U) {
            return;
        }
        /* Detect when the user explicitly tapped Hide on the Linux OSK while an Android
           EditText remains focused (window height jumps back up by >= 200 px). Immediately
           disable zwp_text_input_v3 so the compositor/OSK state stays synchronized and the next
           tap re-summons the OSK with a clean enable+commit. */
        if (osk_reexpand && app->ti_enabled) {
            app->osk_user_hidden = true;
            if (app->text_input) {
                zwp_text_input_v3_disable(app->text_input);
                zwp_text_input_v3_commit(app->text_input);
                app->ti_enabled = false;
                wl_display_flush(app->display);
            }
        } else if (dw == 0 && target_h < app->vd_h && (app->vd_h - target_h) >= 200U) {
            app->osk_user_hidden = false;
        }
        app->vd_w = target_w;
        app->vd_h = target_h;
        app->last_resize_req_w = target_w;
        app->last_resize_req_h = target_h;
        app->last_resize_req_ms = monotonic_ms();
        app->resize_req_retries = 0;
        send_input(app, KIND_RESIZE, (int32_t)target_w, (int32_t)target_h, 0.0f, 0.0f);
    }
}

static void frac_scale_preferred(void* data, struct wp_fractional_scale_v1* fs, uint32_t scale_120) {
    (void)fs;
    AppWin* app = (AppWin*)data;
    if (scale_120 >= 60U && scale_120 <= 600U && app->scale_120 != scale_120) {
        app->scale_120 = scale_120;
        recompute_vd_size(app, app->mcp_fd >= 0, true);
    }
}
static const struct wp_fractional_scale_v1_listener frac_scale_listener = {
    .preferred_scale = frac_scale_preferred,
};

static void out_geometry(void* d, struct wl_output* o, int32_t x, int32_t y, int32_t pw, int32_t ph,
                         int32_t sp, const char* mk, const char* md, int32_t tr) {
    (void)d; (void)o; (void)x; (void)y; (void)pw; (void)ph; (void)sp; (void)mk; (void)md; (void)tr;
}
static void out_mode(void* data, struct wl_output* o, uint32_t flags, int32_t w, int32_t h, int32_t r) {
    (void)o; (void)r;
    AppWin* app = (AppWin*)data;
    if ((flags & WL_OUTPUT_MODE_CURRENT) && w >= 320 && h >= 320) {
        app->output_phys_w = (uint32_t)w;
        app->output_phys_h = (uint32_t)h;
    }
}
static void out_done(void* d, struct wl_output* o) { (void)d; (void)o; }
static void out_scale(void* data, struct wl_output* o, int32_t factor) {
    (void)o;
    AppWin* app = (AppWin*)data;
    if (factor >= 1 && factor <= 6) {
        app->output_int_scale = (uint32_t)factor;
    }
}
static const struct wl_output_listener output_listener = {
    .geometry = out_geometry,
    .mode     = out_mode,
    .done     = out_done,
    .scale    = out_scale,
};

static void xdg_toplevel_configure(void* data, struct xdg_toplevel* tl, int32_t w, int32_t h,
                                   struct wl_array* states) {
    (void)tl;
    AppWin* app = (AppWin*)data;
    bool now_activated = false;
    if (states) {
        uint32_t* st;
        wl_array_for_each(st, states) {
            if (*st == XDG_TOPLEVEL_STATE_ACTIVATED) {
                now_activated = true;
            }
        }
    }
    bool became_active = (!app->activated && now_activated);
    bool lost_active   = (app->activated && !now_activated);
    app->activated = now_activated;

    if (now_activated) {
        resume_vd_if_suspended(app);
    }

    if (w > 0 && h > 0) {
        app->logical_w = w;
        /* Before first buffer commit, Hyprland sends full monitor height (1072) before subtracting
         * top/bottom bar exclusive zones (984 -> 2214 px); keep 984 pre-handshake so createVirtualDisplay
         * starts directly at 1080x2214 with zero launch-time resize churn. */
        if (app->mcp_fd >= 0 || now_activated || h <= 1000) {
            app->logical_h = h;
        }
        if (app->viewport) {
            apply_viewport_aspect_safe(app, app->last_buf_w, app->last_buf_h);
            app->viewport_dirty = true;
        }
        update_opaque_region(app);
        recompute_vd_size(app, app->mcp_fd >= 0, false);
    } else if (became_active) {
        recompute_vd_size(app, app->mcp_fd >= 0, false);
    }

    if (became_active && app->frame_cb) {
        /* Clear any stale frame callback parked while off-screen (Home) so resume is instantaneous */
        wl_callback_destroy(app->frame_cb);
        app->frame_cb = NULL;
        if (app->mcp_fd >= 0) {
            send_input(app, KIND_ACK_FRAME, 1, 0, 0.0f, 0.0f);
        }
        present_staged_frame(app);
    } else if (lost_active && app->mcp_fd >= 0) {
        start_visibility_probe(app);
    }
}
static void xdg_toplevel_close(void* data, struct xdg_toplevel* tl) {
    (void)tl;
    AppWin* app = (AppWin*)data;
    send_input(app, KIND_CLOSE, 0, 0, 0.0f, 0.0f);
    atomic_store(&app->running, false);
}
static const struct xdg_toplevel_listener xdg_toplevel_listener = {
    .configure = xdg_toplevel_configure,
    .close     = xdg_toplevel_close,
};

/* Wayland zwp_text_input_v3 (Linux Wayland OSK <-> Android AndyImeBridgeService) */
static void sync_text_input(AppWin* app, bool force) {
    if (!app->text_input) return;

    pthread_mutex_lock(&app->stage_mu);
    bool wanted     = app->ime_wanted;
    uint32_t purp   = app->ime_purpose;
    uint32_t hint   = app->ime_hint;
    uint32_t serial = app->ime_serial;
    bool dirty      = app->ime_dirty;
    app->ime_dirty  = false;
    pthread_mutex_unlock(&app->stage_mu);

    if (!app->ti_focused) {
        if (app->ti_enabled) {
            zwp_text_input_v3_disable(app->text_input);
            zwp_text_input_v3_commit(app->text_input);
            app->ti_enabled = false;
            wl_display_flush(app->display);
        }
        return;
    }

    if (!force && !dirty && serial == app->ime_applied_serial) {
        return;
    }
    app->ime_applied_serial = serial;

    if (wanted) {
        /* If text_input is already enabled (e.g. user tapped Hide on OSK and then tapped
           another or the same EditText), cycle disable+commit -> enable+commit so the
           Wayland compositor re-summons the on-screen keyboard reliably. */
        if (app->ti_enabled) {
            zwp_text_input_v3_disable(app->text_input);
            zwp_text_input_v3_commit(app->text_input);
        }
        zwp_text_input_v3_enable(app->text_input);
        zwp_text_input_v3_set_content_type(app->text_input, hint, purp);
        zwp_text_input_v3_commit(app->text_input);
        app->ti_enabled = true;
        app->osk_user_hidden = false;
    } else if (app->ti_enabled || force) {
        zwp_text_input_v3_disable(app->text_input);
        zwp_text_input_v3_commit(app->text_input);
        app->ti_enabled = false;
    }
    wl_display_flush(app->display);
}

static void ti_enter(void* data, struct zwp_text_input_v3* ti, struct wl_surface* surface) {
    (void)ti; (void)surface;
    AppWin* app = (AppWin*)data;
    app->ti_focused = true;
    sync_text_input(app, true);
}
static void ti_leave(void* data, struct zwp_text_input_v3* ti, struct wl_surface* surface) {
    (void)ti; (void)surface;
    AppWin* app = (AppWin*)data;
    app->ti_focused = false;
    if (app->ti_enabled && app->text_input) {
        zwp_text_input_v3_disable(app->text_input);
        zwp_text_input_v3_commit(app->text_input);
        app->ti_enabled = false;
    }
    free(app->ti_pending_commit);
    app->ti_pending_commit = NULL;
    app->ti_pending_del_before = 0;
}
static void ti_preedit(void* d, struct zwp_text_input_v3* ti, const char* text, int32_t cb, int32_t ce) {
    (void)d; (void)ti; (void)text; (void)cb; (void)ce;
}
static void ti_commit_string(void* data, struct zwp_text_input_v3* ti, const char* text) {
    (void)ti;
    AppWin* app = (AppWin*)data;
    free(app->ti_pending_commit);
    app->ti_pending_commit = text ? strdup(text) : NULL;
}
static void ti_delete_surrounding(void* data, struct zwp_text_input_v3* ti, uint32_t before, uint32_t after) {
    (void)ti; (void)after;
    AppWin* app = (AppWin*)data;
    app->ti_pending_del_before = before;
}
static void ti_done(void* data, struct zwp_text_input_v3* ti, uint32_t serial) {
    (void)ti; (void)serial;
    AppWin* app = (AppWin*)data;
    if (app->ti_pending_del_before > 0) {
        uint32_t cnt = app->ti_pending_del_before;
        if (cnt > 32) cnt = 32;
        send_input(app, KIND_DELETE, (int32_t)cnt, 0, 0.0f, 0.0f);
        app->ti_pending_del_before = 0;
    }
    if (app->ti_pending_commit) {
        send_utf8_text(app, app->ti_pending_commit);
        free(app->ti_pending_commit);
        app->ti_pending_commit = NULL;
    }
}
static const struct zwp_text_input_v3_listener text_input_listener = {
    .enter                   = ti_enter,
    .leave                   = ti_leave,
    .preedit_string          = ti_preedit,
    .commit_string           = ti_commit_string,
    .delete_surrounding_text = ti_delete_surrounding,
    .done                    = ti_done,
};

static void registry_global(void* data, struct wl_registry* reg, uint32_t id,
                            const char* iface, uint32_t version) {
    AppWin* app = (AppWin*)data;
    if (strcmp(iface, wl_compositor_interface.name) == 0) {
        app->compositor = wl_registry_bind(reg, id, &wl_compositor_interface, version < 4 ? version : 4);
    } else if (strcmp(iface, wl_shm_interface.name) == 0) {
        app->shm = wl_registry_bind(reg, id, &wl_shm_interface, 1);
    } else if (strcmp(iface, zwp_linux_dmabuf_v1_interface.name) == 0) {
        app->dmabuf = wl_registry_bind(reg, id, &zwp_linux_dmabuf_v1_interface, version < 4 ? version : 4);
    } else if (strcmp(iface, xdg_wm_base_interface.name) == 0) {
        app->xdg_wm_base = wl_registry_bind(reg, id, &xdg_wm_base_interface, 1);
        xdg_wm_base_add_listener(app->xdg_wm_base, &xdg_wm_base_listener, app);
    } else if (strcmp(iface, wp_viewporter_interface.name) == 0) {
        app->viewporter = wl_registry_bind(reg, id, &wp_viewporter_interface, 1);
    } else if (strcmp(iface, wp_fractional_scale_manager_v1_interface.name) == 0) {
        app->frac_scale_mgr = wl_registry_bind(reg, id, &wp_fractional_scale_manager_v1_interface, 1);
    } else if (strcmp(iface, wl_output_interface.name) == 0 && !app->output) {
        app->output = wl_registry_bind(reg, id, &wl_output_interface, version < 3 ? version : 3);
        wl_output_add_listener(app->output, &output_listener, app);
    } else if (strcmp(iface, zwp_text_input_manager_v3_interface.name) == 0) {
        app->text_input_mgr = wl_registry_bind(reg, id, &zwp_text_input_manager_v3_interface, 1);
    } else if (strcmp(iface, wl_seat_interface.name) == 0) {
        app->seat = wl_registry_bind(reg, id, &wl_seat_interface, version < 5 ? version : 5);
        wl_seat_add_listener(app->seat, &seat_listener, app);
    }
}
static void registry_remove(void* d, struct wl_registry* r, uint32_t id) { (void)d; (void)r; (void)id; }
static const struct wl_registry_listener registry_listener = {
    .global        = registry_global,
    .global_remove = registry_remove,
};

static int connect_mcp_socket(const char* sock_path) {
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", sock_path);
    if (connect(fd, (struct sockaddr*)&addr, sizeof(addr)) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static bool extract_json_u64(const char* json, const char* key, size_t* out) {
    char pat[64];
    snprintf(pat, sizeof(pat), "\"%s\":", key);
    const char* p = strstr(json, pat);
    if (!p) return false;
    p += strlen(pat);
    while (*p == ' ') p++;
    if (*p < '0' || *p > '9') return false;
    char* end = NULL;
    unsigned long long v = strtoull(p, &end, 10);
    if (end == p || v == 0) return false;
    *out = (size_t)v;
    return true;
}

static bool extract_json_string(const char* json, const char* key, char* out, size_t out_sz) {
    char pat[64];
    snprintf(pat, sizeof(pat), "\"%s\":\"", key);
    const char* p = strstr(json, pat);
    if (!p) return false;
    p += strlen(pat);
    size_t i = 0;
    while (*p && *p != '"' && i + 1 < out_sz) {
        if (*p == '\\' && *(p + 1)) p++;
        out[i++] = *p++;
    }
    out[i] = '\0';
    return i > 0;
}

int main(int argc, char** argv) {
    if (argc < 2 || argv[1][0] == '\0') {
        fprintf(stderr, "Usage: andy-app-window <android.package.name>\n");
        return 2;
    }
    if (!is_valid_pkg_name(argv[1])) {
        fprintf(stderr, "andy-app-window: invalid package name\n");
        return 2;
    }

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_sig;
    sigemptyset(&sa.sa_mask);
    sa.sa_flags = 0;
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);

    AppWin app;
    memset(&app, 0, sizeof(app));
    app.mcp_fd = -1;
    app.frame_efd = -1;
    app.remote_shm_fd = -1;
    app.stage_dmabuf_fd = -1;
    app.remote_bufs[0].fd = -1;
    app.remote_bufs[1].fd = -1;
    app.bufs[0].fd = -1;
    app.bufs[1].fd = -1;
    app.logical_w = 480;
    app.logical_h = 972;
    app.vd_w = 1080;
    app.vd_h = 2188;
    atomic_init(&app.running, true);
    app.xkb_ctx = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
    pthread_mutex_init(&app.mcp_write_mu, NULL);
    pthread_mutex_init(&app.stage_mu, NULL);

    snprintf(app.pkg, sizeof(app.pkg), "%s", argv[1]);
    snprintf(app.app_id, sizeof(app.app_id), "andy-android-%s", app.pkg);
    snprintf(app.title, sizeof(app.title), "%s", app.pkg);

    /* Single-instance lock: if already running in Hyprland, focus existing window and exit cleanly. */
    const char* rdir = getenv("XDG_RUNTIME_DIR");
    if (!rdir || !*rdir) rdir = "/tmp";
    char lock_path[512];
    snprintf(lock_path, sizeof(lock_path), "%s/andy-win-%s.lock", rdir, app.pkg);
    snprintf(app.stat_path, sizeof(app.stat_path), "%s/andy-win-%s.stat", rdir, app.pkg);
    int lock_fd = open(lock_path, O_CREAT | O_RDWR | O_CLOEXEC, 0600);
    if (lock_fd >= 0 && flock(lock_fd, LOCK_EX | LOCK_NB) < 0) {
        char lua_arg[384];
        char focus_arg[340];
        snprintf(lua_arg, sizeof(lua_arg), "hl.dsp.focus({ window = \"class:^%s$\" })", app.app_id);
        snprintf(focus_arg, sizeof(focus_arg), "class:^%s$", app.app_id);
        char* argv1[] = { "hyprctl", "dispatch", lua_arg, NULL };
        if (run_hyprctl_quiet(argv1) != 0) {
            char* argv2[] = { "hyprctl", "dispatch", "focuswindow", focus_arg, NULL };
            (void)run_hyprctl_quiet(argv2);
        }
        close(lock_fd);
        return 0;
    }

    app.display = wl_display_connect(NULL);
    if (!app.display) {
        fprintf(stderr, "andy-app-window: failed to connect to Wayland display\n");
        return 1;
    }
    app.registry = wl_display_get_registry(app.display);
    wl_registry_add_listener(app.registry, &registry_listener, &app);
    wl_display_roundtrip(app.display);

    if (!app.compositor || !app.shm || !app.xdg_wm_base) {
        fprintf(stderr, "andy-app-window: missing Wayland globals\n");
        return 1;
    }

    app.surface = wl_compositor_create_surface(app.compositor);
    if (app.text_input_mgr && app.seat) {
        app.text_input = zwp_text_input_manager_v3_get_text_input(app.text_input_mgr, app.seat);
        zwp_text_input_v3_add_listener(app.text_input, &text_input_listener, &app);
    }
    if (app.viewporter) {
        app.viewport = wp_viewporter_get_viewport(app.viewporter, app.surface);
    }
    if (app.frac_scale_mgr) {
        app.frac_scale = wp_fractional_scale_manager_v1_get_fractional_scale(app.frac_scale_mgr, app.surface);
        wp_fractional_scale_v1_add_listener(app.frac_scale, &frac_scale_listener, &app);
    }
    app.xdg_surface = xdg_wm_base_get_xdg_surface(app.xdg_wm_base, app.surface);
    xdg_surface_add_listener(app.xdg_surface, &xdg_surface_listener, &app);
    app.xdg_toplevel = xdg_surface_get_toplevel(app.xdg_surface);
    xdg_toplevel_add_listener(app.xdg_toplevel, &xdg_toplevel_listener, &app);
    xdg_toplevel_set_app_id(app.xdg_toplevel, app.app_id);
    xdg_toplevel_set_title(app.xdg_toplevel, app.title);
    wl_surface_commit(app.surface);
    wl_display_roundtrip(app.display);
    wl_display_roundtrip(app.display);
    update_opaque_region(&app);
    recompute_vd_size(&app, false, false);

    /* Connect to AndyFramework socket and start VirtualDisplay app/stream (dpi=0 -> native Display 0 DPI) */
    const char* mcp_sock = getenv("ANDY_FRAMEWORK_SOCKET");
    if (!mcp_sock || !*mcp_sock) mcp_sock = "/run/andy/org.andy.Framework";
    app.mcp_fd = connect_mcp_socket(mcp_sock);
    if (app.mcp_fd < 0) {
        fprintf(stderr, "andy-app-window: cannot connect to %s: %s\n", mcp_sock, strerror(errno));
        return 1;
    }

    char req[512];
    int req_len = snprintf(
        req, sizeof(req),
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"app/stream\",\"params\":{\"package\":\"%s\",\"width\":%u,\"height\":%u,\"dpi\":0,\"dmabuf\":%s}}\n",
        app.pkg, app.vd_w, app.vd_h, app.dmabuf ? "true" : "false");
    if (!write_all(app.mcp_fd, req, (size_t)req_len)) {
        fprintf(stderr, "andy-app-window: failed to send app/stream handshake\n");
        return 1;
    }

    char ack[1024];
    size_t ack_pos = 0;
    while (ack_pos + 1 < sizeof(ack)) {
        char c = 0;
        struct iovec iov = { .iov_base = &c, .iov_len = 1 };
        union {
            char buf[CMSG_SPACE(sizeof(int) * 2)];
            struct cmsghdr align;
        } cmsg_u;
        memset(&cmsg_u, 0, sizeof(cmsg_u));
        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov        = &iov;
        msg.msg_iovlen     = 1;
        msg.msg_control    = cmsg_u.buf;
        msg.msg_controllen = sizeof(cmsg_u.buf);

        ssize_t n = recvmsg(app.mcp_fd, &msg, MSG_CMSG_CLOEXEC);
        if (n < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (n == 0) break;
        for (struct cmsghdr* cm = CMSG_FIRSTHDR(&msg); cm != NULL; cm = CMSG_NXTHDR(&msg, cm)) {
            if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS &&
                cm->cmsg_len >= CMSG_LEN(sizeof(int))) {
                int rfd = -1;
                memcpy(&rfd, CMSG_DATA(cm), sizeof(int));
                if (rfd >= 0) {
                    if (app.remote_shm_fd >= 0) close(app.remote_shm_fd);
                    app.remote_shm_fd = rfd;
                }
            }
        }
        if (c == '\n') break;
        ack[ack_pos++] = c;
    }
    ack[ack_pos] = '\0';
    if (!strstr(ack, "\"ok\":true")) {
        fprintf(stderr, "andy-app-window: app/stream rejected: %s\n", ack);
        if (app.remote_shm_fd >= 0) close(app.remote_shm_fd);
        return 1;
    }
    if (extract_json_string(ack, "label", app.title, sizeof(app.title))) {
        xdg_toplevel_set_title(app.xdg_toplevel, app.title);
    }
    if (app.remote_shm_fd < 0) {
        char shm_path[256];
        if (extract_json_string(ack, "shmPath", shm_path, sizeof(shm_path)) &&
            strncmp(shm_path, "/run/andy/vd-", 13) == 0) {
            app.remote_shm_fd = open(shm_path, O_RDWR | O_CLOEXEC);
        }
    }
    if (app.remote_shm_fd >= 0) {
        size_t tot = 0, slot_sz = 0;
        struct stat st;
        if (extract_json_u64(ack, "shmTotalBytes", &tot) &&
            extract_json_u64(ack, "shmSlotBytes", &slot_sz) &&
            tot >= slot_sz * 2 && tot <= 128 * 1024 * 1024 &&
            fstat(app.remote_shm_fd, &st) == 0 && (size_t)st.st_size >= tot) {
            app.remote_total_bytes = tot;
            app.remote_slot_bytes  = slot_sz;
            app.remote_shm_pool    = wl_shm_create_pool(app.shm, app.remote_shm_fd, (int32_t)tot);
            if (app.remote_shm_pool) {
                void* mp = mmap(NULL, tot, PROT_READ, MAP_SHARED, app.remote_shm_fd, 0);
                if (mp != MAP_FAILED) {
                    app.remote_shm_map = mp;
                }
            }
        }
        if (!app.remote_shm_pool) {
            close(app.remote_shm_fd);
            app.remote_shm_fd = -1;
    app.stage_dmabuf_fd = -1;
        }
    }

    /* Paint an immediate dark Kanagawa placeholder frame so Hyprland maps the window instantly */
    if (shmbuf_ensure(&app, &app.bufs[0], 16, 16, 64)) {
        uint32_t* px = (uint32_t*)app.bufs[0].data;
        for (int i = 0; i < 16 * 16; ++i) px[i] = 0xFF281F1FU; /* #1F1F28 in XBGR8888 */
        if (app.viewport && app.logical_w > 0 && app.logical_h > 0) {
            wp_viewport_set_destination(app.viewport, app.logical_w, app.logical_h);
        }
        wl_surface_attach(app.surface, app.bufs[0].buffer, 0, 0);
        wl_surface_damage_buffer(app.surface, 0, 0, 16, 16);
        wl_surface_commit(app.surface);
        wl_display_flush(app.display);
    }

    app.frame_efd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    g_stop_efd = app.frame_efd;
    pthread_t reader_tid;
    pthread_create(&reader_tid, NULL, frame_reader_thread, &app);

    int wl_fd = wl_display_get_fd(app.display);
    while (atomic_load(&app.running) && !g_stop) {
        while (wl_display_prepare_read(app.display) != 0) {
            if (wl_display_dispatch_pending(app.display) < 0) {
                atomic_store(&app.running, false);
                break;
            }
        }
        if (!atomic_load(&app.running) || g_stop) {
            wl_display_cancel_read(app.display);
            break;
        }
        wl_display_flush(app.display);

        int poll_timeout_ms = -1;
        if (!app.activated && !app.vd_suspended && app.suspend_deadline_ms > 0) {
            uint64_t now_ms = monotonic_ms();
            if (now_ms >= app.suspend_deadline_ms) {
                app.vd_suspended = true;
                app.suspend_deadline_ms = 0;
                send_input(&app, KIND_VISIBILITY, 0, 0, 0.0f, 0.0f);
            } else {
                uint64_t rem = app.suspend_deadline_ms - now_ms;
                poll_timeout_ms = (rem > 5000ULL) ? 5000 : (int)rem;
            }
        }

        struct pollfd fds[2] = {
            { .fd = wl_fd,         .events = POLLIN },
            { .fd = app.frame_efd, .events = POLLIN },
        };
        int prc = poll(fds, 2, poll_timeout_ms);
        if (prc < 0) {
            wl_display_cancel_read(app.display);
            if (errno == EINTR) continue;
            break;
        }
        if (prc == 0) {
            wl_display_cancel_read(app.display);
            if (!app.activated && !app.vd_suspended && app.suspend_deadline_ms > 0 &&
                monotonic_ms() >= app.suspend_deadline_ms) {
                app.vd_suspended = true;
                app.suspend_deadline_ms = 0;
                send_input(&app, KIND_VISIBILITY, 0, 0, 0.0f, 0.0f);
            }
            continue;
        }
        if (fds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) {
            wl_display_cancel_read(app.display);
            atomic_store(&app.running, false);
            break;
        }
        if (fds[0].revents & POLLIN) {
            if (wl_display_read_events(app.display) < 0) {
                atomic_store(&app.running, false);
                break;
            }
            if (wl_display_dispatch_pending(app.display) < 0) {
                atomic_store(&app.running, false);
                break;
            }
        } else {
            wl_display_cancel_read(app.display);
        }
        if (fds[1].revents & POLLIN) {
            uint64_t cnt = 0;
            ssize_t ignored = read(app.frame_efd, &cnt, sizeof(cnt));
            (void)ignored;
            sync_text_input(&app, false);
            present_staged_frame(&app);
        }
    }

    send_input(&app, KIND_CLOSE, 0, 0, 0.0f, 0.0f);
    shutdown(app.mcp_fd, SHUT_RDWR);
    pthread_join(reader_tid, NULL);

    if (app.vis_probe_cb) wl_callback_destroy(app.vis_probe_cb);
    if (app.frame_cb) wl_callback_destroy(app.frame_cb);
    shmbuf_destroy(&app.remote_bufs[0]);
    shmbuf_destroy(&app.remote_bufs[1]);
    if (app.remote_shm_map && app.remote_shm_map != MAP_FAILED) {
        munmap(app.remote_shm_map, app.remote_total_bytes);
    }
    if (app.remote_shm_pool) wl_shm_pool_destroy(app.remote_shm_pool);
    for (int i = 0; i < DMABUF_CACHE_SLOTS; i++) {
        if (app.dmabuf_cache[i].buffer) {
            wl_buffer_destroy(app.dmabuf_cache[i].buffer);
            app.dmabuf_cache[i].buffer = NULL;
        }
    }
    if (app.remote_shm_fd >= 0) close(app.remote_shm_fd);
    if (app.stage_dmabuf_fd >= 0) close(app.stage_dmabuf_fd);
    if (app.dmabuf) zwp_linux_dmabuf_v1_destroy(app.dmabuf);
    shmbuf_destroy(&app.bufs[0]);
    shmbuf_destroy(&app.bufs[1]);
    free(app.stage_pixels);
    if (app.frame_efd >= 0) close(app.frame_efd);
    if (app.mcp_fd >= 0) close(app.mcp_fd);
    free(app.ti_pending_commit);
    if (app.xkb_state) xkb_state_unref(app.xkb_state);
    if (app.xkb_keymap) xkb_keymap_unref(app.xkb_keymap);
    if (app.xkb_ctx) xkb_context_unref(app.xkb_ctx);
    if (app.text_input) zwp_text_input_v3_destroy(app.text_input);
    if (app.text_input_mgr) zwp_text_input_manager_v3_destroy(app.text_input_mgr);
    if (app.frac_scale) wp_fractional_scale_v1_destroy(app.frac_scale);
    if (app.frac_scale_mgr) wp_fractional_scale_manager_v1_destroy(app.frac_scale_mgr);
    if (app.output) wl_output_destroy(app.output);
    if (app.viewport) wp_viewport_destroy(app.viewport);
    if (app.xdg_toplevel) xdg_toplevel_destroy(app.xdg_toplevel);
    if (app.xdg_surface) xdg_surface_destroy(app.xdg_surface);
    if (app.surface) wl_surface_destroy(app.surface);
    if (app.display) wl_display_disconnect(app.display);
    if (app.stat_path[0]) {
        unlink(app.stat_path);
    }
    if (lock_fd >= 0) {
        close(lock_fd);
    }
    return 0;
}
