// SPDX-License-Identifier: MIT
// Headless Wayland protocol regression test for `andy-app-window`:
// verifies that `FRAME_CTRL_MAGIC_LE` (`CTRL_KEEP_SCREEN_ON`) acquires and releases
// a standard Wayland `zwp_idle_inhibitor_v1` via `zwp_idle_inhibit_manager_v1`
// without leaks on pause or teardown.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <wayland-server.h>

#include "idle-inhibit-unstable-v1-server-protocol.h"
#include "xdg-shell-server-protocol.h"

#define FRAME_CTRL_MAGIC_LE 0x43444E41U
#define CTRL_KEEP_SCREEN_ON 1U

struct __attribute__((packed)) FrameHdr {
    uint32_t magic;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t len;
};

typedef struct {
    int created_total;
    int destroyed_total;
    int active_count;
} InhibitStats;

static InhibitStats g_stats = {0, 0, 0};

/* Minimal wl_compositor / wl_surface / wl_region */
static void region_destroy(struct wl_client* c, struct wl_resource* r) { (void)c; wl_resource_destroy(r); }
static void region_add(struct wl_client* c, struct wl_resource* r, int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c; (void)r; (void)x; (void)y; (void)w; (void)h;
}
static void region_sub(struct wl_client* c, struct wl_resource* r, int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c; (void)r; (void)x; (void)y; (void)w; (void)h;
}
static const struct wl_region_interface g_region_impl = {
    .destroy = region_destroy,
    .add = region_add,
    .subtract = region_sub,
};

static void surf_destroy(struct wl_client* c, struct wl_resource* r) { (void)c; wl_resource_destroy(r); }
static void surf_attach(struct wl_client* c, struct wl_resource* r, struct wl_resource* b, int32_t x, int32_t y) {
    (void)c; (void)r; (void)b; (void)x; (void)y;
}
static void surf_damage(struct wl_client* c, struct wl_resource* r, int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c; (void)r; (void)x; (void)y; (void)w; (void)h;
}
static void surf_frame(struct wl_client* c, struct wl_resource* r, uint32_t cb_id) {
    (void)r;
    struct wl_resource* cb = wl_resource_create(c, &wl_callback_interface, 1, cb_id);
    if (cb) {
        wl_callback_send_done(cb, 1);
        wl_resource_destroy(cb);
    }
}
static void surf_opaque(struct wl_client* c, struct wl_resource* r, struct wl_resource* reg) { (void)c; (void)r; (void)reg; }
static void surf_input(struct wl_client* c, struct wl_resource* r, struct wl_resource* reg) { (void)c; (void)r; (void)reg; }
static void surf_commit(struct wl_client* c, struct wl_resource* r) { (void)c; (void)r; }
static void surf_transform(struct wl_client* c, struct wl_resource* r, int32_t t) { (void)c; (void)r; (void)t; }
static void surf_scale(struct wl_client* c, struct wl_resource* r, int32_t s) { (void)c; (void)r; (void)s; }
static void surf_damage_buf(struct wl_client* c, struct wl_resource* r, int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c; (void)r; (void)x; (void)y; (void)w; (void)h;
}
static const struct wl_surface_interface g_surface_impl = {
    .destroy = surf_destroy,
    .attach = surf_attach,
    .damage = surf_damage,
    .frame = surf_frame,
    .set_opaque_region = surf_opaque,
    .set_input_region = surf_input,
    .commit = surf_commit,
    .set_buffer_transform = surf_transform,
    .set_buffer_scale = surf_scale,
    .damage_buffer = surf_damage_buf,
};

static void comp_create_surface(struct wl_client* c, struct wl_resource* r, uint32_t id) {
    struct wl_resource* sr = wl_resource_create(c, &wl_surface_interface, wl_resource_get_version(r), id);
    wl_resource_set_implementation(sr, &g_surface_impl, NULL, NULL);
}
static void comp_create_region(struct wl_client* c, struct wl_resource* r, uint32_t id) {
    struct wl_resource* rr = wl_resource_create(c, &wl_region_interface, wl_resource_get_version(r), id);
    wl_resource_set_implementation(rr, &g_region_impl, NULL, NULL);
}
static const struct wl_compositor_interface g_comp_impl = {
    .create_surface = comp_create_surface,
    .create_region = comp_create_region,
};
static void bind_compositor(struct wl_client* c, void* data, uint32_t ver, uint32_t id) {
    (void)data;
    struct wl_resource* r = wl_resource_create(c, &wl_compositor_interface, ver < 4 ? ver : 4, id);
    wl_resource_set_implementation(r, &g_comp_impl, NULL, NULL);
}

/* Minimal xdg_wm_base / xdg_surface / xdg_toplevel */
static void tl_destroy(struct wl_client* c, struct wl_resource* r) { (void)c; wl_resource_destroy(r); }
static void tl_set_parent(struct wl_client* c, struct wl_resource* r, struct wl_resource* p) { (void)c; (void)r; (void)p; }
static void tl_set_title(struct wl_client* c, struct wl_resource* r, const char* t) { (void)c; (void)r; (void)t; }
static void tl_set_app_id(struct wl_client* c, struct wl_resource* r, const char* a) { (void)c; (void)r; (void)a; }
static void tl_show_menu(struct wl_client* c, struct wl_resource* r, struct wl_resource* s, uint32_t se, int32_t x, int32_t y) {
    (void)c; (void)r; (void)s; (void)se; (void)x; (void)y;
}
static void tl_move(struct wl_client* c, struct wl_resource* r, struct wl_resource* s, uint32_t se) { (void)c; (void)r; (void)s; (void)se; }
static void tl_resize(struct wl_client* c, struct wl_resource* r, struct wl_resource* s, uint32_t se, uint32_t e) {
    (void)c; (void)r; (void)s; (void)se; (void)e;
}
static void tl_set_max(struct wl_client* c, struct wl_resource* r, int32_t w, int32_t h) { (void)c; (void)r; (void)w; (void)h; }
static void tl_set_min(struct wl_client* c, struct wl_resource* r, int32_t w, int32_t h) { (void)c; (void)r; (void)w; (void)h; }
static void tl_set_maximized(struct wl_client* c, struct wl_resource* r) { (void)c; (void)r; }
static void tl_unset_maximized(struct wl_client* c, struct wl_resource* r) { (void)c; (void)r; }
static void tl_set_fs(struct wl_client* c, struct wl_resource* r, struct wl_resource* o) { (void)c; (void)r; (void)o; }
static void tl_unset_fs(struct wl_client* c, struct wl_resource* r) { (void)c; (void)r; }
static void tl_set_minized(struct wl_client* c, struct wl_resource* r) { (void)c; (void)r; }
static const struct xdg_toplevel_interface g_tl_impl = {
    .destroy = tl_destroy,
    .set_parent = tl_set_parent,
    .set_title = tl_set_title,
    .set_app_id = tl_set_app_id,
    .show_window_menu = tl_show_menu,
    .move = tl_move,
    .resize = tl_resize,
    .set_max_size = tl_set_max,
    .set_min_size = tl_set_min,
    .set_maximized = tl_set_maximized,
    .unset_maximized = tl_unset_maximized,
    .set_fullscreen = tl_set_fs,
    .unset_fullscreen = tl_unset_fs,
    .set_minimized = tl_set_minized,
};

static void xs_destroy(struct wl_client* c, struct wl_resource* r) { (void)c; wl_resource_destroy(r); }
static void xs_get_tl(struct wl_client* c, struct wl_resource* r, uint32_t id) {
    struct wl_resource* tr = wl_resource_create(c, &xdg_toplevel_interface, 1, id);
    wl_resource_set_implementation(tr, &g_tl_impl, NULL, NULL);
    struct wl_array states;
    wl_array_init(&states);
    uint32_t* st = wl_array_add(&states, sizeof(uint32_t));
    *st = XDG_TOPLEVEL_STATE_ACTIVATED;
    xdg_toplevel_send_configure(tr, 480, 984, &states);
    wl_array_release(&states);
    xdg_surface_send_configure(r, 1);
}
static void xs_get_popup(struct wl_client* c, struct wl_resource* r, uint32_t id, struct wl_resource* p, struct wl_resource* pos) {
    (void)c; (void)r; (void)id; (void)p; (void)pos;
}
static void xs_set_geom(struct wl_client* c, struct wl_resource* r, int32_t x, int32_t y, int32_t w, int32_t h) {
    (void)c; (void)r; (void)x; (void)y; (void)w; (void)h;
}
static void xs_ack(struct wl_client* c, struct wl_resource* r, uint32_t s) { (void)c; (void)r; (void)s; }
static const struct xdg_surface_interface g_xs_impl = {
    .destroy = xs_destroy,
    .get_toplevel = xs_get_tl,
    .get_popup = xs_get_popup,
    .set_window_geometry = xs_set_geom,
    .ack_configure = xs_ack,
};

static void wm_destroy(struct wl_client* c, struct wl_resource* r) { (void)c; wl_resource_destroy(r); }
static void wm_create_pos(struct wl_client* c, struct wl_resource* r, uint32_t id) { (void)c; (void)r; (void)id; }
static void wm_get_xs(struct wl_client* c, struct wl_resource* r, uint32_t id, struct wl_resource* surf) {
    (void)r; (void)surf;
    struct wl_resource* xr = wl_resource_create(c, &xdg_surface_interface, 1, id);
    wl_resource_set_implementation(xr, &g_xs_impl, NULL, NULL);
}
static void wm_pong(struct wl_client* c, struct wl_resource* r, uint32_t s) { (void)c; (void)r; (void)s; }
static const struct xdg_wm_base_interface g_wm_impl = {
    .destroy = wm_destroy,
    .create_positioner = wm_create_pos,
    .get_xdg_surface = wm_get_xs,
    .pong = wm_pong,
};
static void bind_wm_base(struct wl_client* c, void* data, uint32_t ver, uint32_t id) {
    (void)data; (void)ver;
    struct wl_resource* r = wl_resource_create(c, &xdg_wm_base_interface, 1, id);
    wl_resource_set_implementation(r, &g_wm_impl, NULL, NULL);
}

/* zwp_idle_inhibit_manager_v1 / zwp_idle_inhibitor_v1 */
static void inh_on_resource_destroy(struct wl_resource* r) {
    (void)r;
    g_stats.destroyed_total++;
    g_stats.active_count--;
}
static void inh_destroy(struct wl_client* c, struct wl_resource* r) {
    (void)c;
    wl_resource_destroy(r);
}
static const struct zwp_idle_inhibitor_v1_interface g_inh_impl = {
    .destroy = inh_destroy,
};
static void inh_mgr_destroy(struct wl_client* c, struct wl_resource* r) { (void)c; wl_resource_destroy(r); }
static void inh_mgr_create(struct wl_client* c, struct wl_resource* r, uint32_t id, struct wl_resource* surf) {
    (void)r; (void)surf;
    struct wl_resource* ir = wl_resource_create(c, &zwp_idle_inhibitor_v1_interface, 1, id);
    wl_resource_set_implementation(ir, &g_inh_impl, NULL, inh_on_resource_destroy);
    g_stats.created_total++;
    g_stats.active_count++;
}
static const struct zwp_idle_inhibit_manager_v1_interface g_inh_mgr_impl = {
    .destroy = inh_mgr_destroy,
    .create_inhibitor = inh_mgr_create,
};
static void bind_idle_inhibit(struct wl_client* c, void* data, uint32_t ver, uint32_t id) {
    (void)data; (void)ver;
    struct wl_resource* r = wl_resource_create(c, &zwp_idle_inhibit_manager_v1_interface, 1, id);
    wl_resource_set_implementation(r, &g_inh_mgr_impl, NULL, NULL);
}

static bool pump_until(struct wl_display* dpy, bool (*cond)(void), int timeout_ms) {
    struct wl_event_loop* loop = wl_display_get_event_loop(dpy);
    int waited = 0;
    while (waited < timeout_ms) {
        wl_display_flush_clients(dpy);
        if (cond()) return true;
        wl_event_loop_dispatch(loop, 10);
        waited += 10;
    }
    wl_display_flush_clients(dpy);
    return cond();
}

static bool cond_active_1(void) { return g_stats.active_count == 1 && g_stats.created_total >= 1; }
static bool cond_active_0_destroyed_1(void) { return g_stats.active_count == 0 && g_stats.destroyed_total >= 1; }
static bool cond_active_1_created_2(void) { return g_stats.active_count == 1 && g_stats.created_total >= 2; }
static bool cond_active_0_destroyed_2(void) { return g_stats.active_count == 0 && g_stats.destroyed_total >= 2; }

static bool send_ctrl(int fd, uint32_t arg0) {
    struct FrameHdr hdr = {
        .magic = FRAME_CTRL_MAGIC_LE,
        .width = CTRL_KEEP_SCREEN_ON,
        .height = arg0,
        .stride = 0,
        .len = 0,
    };
    return write(fd, &hdr, sizeof(hdr)) == (ssize_t)sizeof(hdr);
}

int main(int argc, char** argv) {
    if (argc < 2) {
        fprintf(stderr, "Usage: %s <path/to/andy-app-window>\n", argv[0]);
        return 2;
    }
    const char* app_bin = argv[1];
    signal(SIGPIPE, SIG_IGN);

    char tmpdir[] = "/tmp/andy-idle-test-XXXXXX";
    if (!mkdtemp(tmpdir)) {
        perror("mkdtemp");
        return 1;
    }
    setenv("XDG_RUNTIME_DIR", tmpdir, 1);
    setenv("WAYLAND_DISPLAY", "wayland-test-0", 1);

    struct wl_display* dpy = wl_display_create();
    if (!dpy) return 1;
    if (wl_display_add_socket(dpy, "wayland-test-0") != 0) {
        fprintf(stderr, "wl_display_add_socket failed\n");
        return 1;
    }
    wl_display_init_shm(dpy);
    wl_display_add_shm_format(dpy, WL_SHM_FORMAT_XBGR8888);
    wl_global_create(dpy, &wl_compositor_interface, 4, NULL, bind_compositor);
    wl_global_create(dpy, &xdg_wm_base_interface, 1, NULL, bind_wm_base);
    wl_global_create(dpy, &zwp_idle_inhibit_manager_v1_interface, 1, NULL, bind_idle_inhibit);

    char fw_sock_path[96];
    snprintf(fw_sock_path, sizeof(fw_sock_path), "%s/org.andy.Framework", tmpdir);
    int srv_fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", fw_sock_path);
    if (bind(srv_fd, (struct sockaddr*)&addr, sizeof(addr)) != 0 || listen(srv_fd, 4) != 0) {
        perror("bind/listen framework sock");
        return 1;
    }
    int flags = fcntl(srv_fd, F_GETFL, 0);
    fcntl(srv_fd, F_SETFL, flags | O_NONBLOCK);

    pid_t child = fork();
    if (child == 0) {
        setenv("ANDY_FRAMEWORK_SOCKET", fw_sock_path, 1);
        setenv("ANDY_APP_WIN_STATS", "1", 1);
        execl(app_bin, app_bin, "com.example.video", (char*)NULL);
        _exit(127);
    }

    int client_fd = -1;
    struct wl_event_loop* loop = wl_display_get_event_loop(dpy);
    for (int i = 0; i < 300 && client_fd < 0; i++) {
        wl_display_flush_clients(dpy);
        wl_event_loop_dispatch(loop, 10);
        client_fd = accept(srv_fd, NULL, NULL);
    }
    if (client_fd < 0) {
        fprintf(stderr, "FAIL: andy-app-window never connected to mock framework socket\n");
        kill(child, SIGKILL);
        return 1;
    }

    /* Read app/stream handshake line and send ok ACK */
    char hs[512];
    ssize_t n = read(client_fd, hs, sizeof(hs) - 1);
    if (n <= 0) {
        fprintf(stderr, "FAIL: empty handshake\n");
        kill(child, SIGKILL);
        return 1;
    }
    hs[n] = '\0';
    if (!strstr(hs, "\"method\":\"app/stream\"")) {
        fprintf(stderr, "FAIL: unexpected handshake: %s\n", hs);
        kill(child, SIGKILL);
        return 1;
    }
    const char* ack = "{\"ok\":true,\"displayId\":9,\"width\":1080,\"height\":2214,\"dpi\":420,\"label\":\"Video\"}\n";
    if (write(client_fd, ack, strlen(ack)) != (ssize_t)strlen(ack)) {
        fprintf(stderr, "FAIL: write ack\n");
        kill(child, SIGKILL);
        return 1;
    }

    /* Initial state: no idle inhibitor held */
    for (int i = 0; i < 15; i++) {
        wl_display_flush_clients(dpy);
        wl_event_loop_dispatch(loop, 10);
    }
    if (g_stats.active_count != 0 || g_stats.created_total != 0) {
        fprintf(stderr, "FAIL: expected 0 inhibitors initially, got active=%d created=%d\n",
                g_stats.active_count, g_stats.created_total);
        kill(child, SIGKILL);
        return 1;
    }

    /* 1. Playback starts -> CTRL_KEEP_SCREEN_ON=1 -> creates zwp_idle_inhibitor_v1 */
    if (!send_ctrl(client_fd, 1) || !pump_until(dpy, cond_active_1, 2000)) {
        fprintf(stderr, "FAIL: inhibitor not acquired on CTRL_KEEP_SCREEN_ON=1 (active=%d created=%d)\n",
                g_stats.active_count, g_stats.created_total);
        kill(child, SIGKILL);
        return 1;
    }

    /* Duplicate CTRL_KEEP_SCREEN_ON=1 must be idempotent (still 1 inhibitor) */
    send_ctrl(client_fd, 1);
    for (int i = 0; i < 10; i++) {
        wl_display_flush_clients(dpy);
        wl_event_loop_dispatch(loop, 10);
    }
    if (g_stats.active_count != 1 || g_stats.created_total != 1) {
        fprintf(stderr, "FAIL: duplicate acquire leaked inhibitor (active=%d created=%d)\n",
                g_stats.active_count, g_stats.created_total);
        kill(child, SIGKILL);
        return 1;
    }

    /* 2. Playback pauses -> CTRL_KEEP_SCREEN_ON=0 -> destroys zwp_idle_inhibitor_v1 */
    if (!send_ctrl(client_fd, 0) || !pump_until(dpy, cond_active_0_destroyed_1, 2000)) {
        fprintf(stderr, "FAIL: inhibitor not destroyed on CTRL_KEEP_SCREEN_ON=0 (active=%d destroyed=%d)\n",
                g_stats.active_count, g_stats.destroyed_total);
        kill(child, SIGKILL);
        return 1;
    }

    /* 3. Playback resumes, then stream closes -> inhibitor cleaned up with zero leak */
    if (!send_ctrl(client_fd, 1) || !pump_until(dpy, cond_active_1_created_2, 2000)) {
        fprintf(stderr, "FAIL: second acquire failed (active=%d created=%d)\n",
                g_stats.active_count, g_stats.created_total);
        kill(child, SIGKILL);
        return 1;
    }
    close(client_fd);
    if (!pump_until(dpy, cond_active_0_destroyed_2, 2000)) {
        fprintf(stderr, "FAIL: inhibitor leaked on disconnect (active=%d destroyed=%d)\n",
                g_stats.active_count, g_stats.destroyed_total);
        kill(child, SIGKILL);
        return 1;
    }

    int status = 0;
    waitpid(child, &status, 0);
    close(srv_fd);
    wl_display_destroy(dpy);
    unlink(fw_sock_path);
    char wl_path[256];
    snprintf(wl_path, sizeof(wl_path), "%s/wayland-test-0", tmpdir);
    unlink(wl_path);
    snprintf(wl_path, sizeof(wl_path), "%s/wayland-test-0.lock", tmpdir);
    unlink(wl_path);
    snprintf(wl_path, sizeof(wl_path), "%s/andy-win-com.example.video.lock", tmpdir);
    unlink(wl_path);
    snprintf(wl_path, sizeof(wl_path), "%s/andy-win-com.example.video.stat", tmpdir);
    unlink(wl_path);
    rmdir(tmpdir);

    printf("PASS: andy-app-window idle-inhibit lifecycle (created=%d destroyed=%d active=%d)\n",
           g_stats.created_total, g_stats.destroyed_total, g_stats.active_count);
    return 0;
}
