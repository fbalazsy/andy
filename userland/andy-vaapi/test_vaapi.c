// SPDX-License-Identifier: MIT
// Unit test for `andy_drv_video.so`: verifies Varlink `org.andy.Media.ListCodecs`
// profile discovery and `media/decode` zero-copy `SCM_RIGHTS` DMA-BUF export.

#define _GNU_SOURCE
#include <assert.h>
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#include <va/va.h>
#include <va/va_backend.h>
#include <va/va_drmcommon.h>

static char g_sock_path[128];

static void* mock_framework_thread(void* arg) {
    int srv = *(int*)arg;
    /* Connection 1: Varlink org.andy.Media.ListCodecs */
    int c1 = accept(srv, NULL, NULL);
    assert(c1 >= 0);
    char buf[1024];
    ssize_t n = read(c1, buf, sizeof(buf) - 1);
    assert(n > 0);
    buf[n] = '\0';
    assert(strstr(buf, "org.andy.Media.ListCodecs") != NULL);
    static const char reply[] =
        "{\"parameters\":{\"codecs\":[{\"name\":\"c2.qti.avc.decoder\",\"mimeType\":\"video/avc\",\"direction\":\"decoder\",\"hardwareAccelerated\":true,\"lowLatency\":true,\"maxWidth\":3840,\"maxHeight\":2160,\"maxFps\":60},{\"name\":\"c2.qti.hevc.decoder\",\"mimeType\":\"video/hevc\",\"direction\":\"decoder\",\"hardwareAccelerated\":true,\"lowLatency\":true,\"maxWidth\":3840,\"maxHeight\":2160,\"maxFps\":60}]}}";
    assert(write(c1, reply, sizeof(reply)) == (ssize_t)sizeof(reply));
    close(c1);

    /* Connection 2: media/decode upgrade session */
    int c2 = accept(srv, NULL, NULL);
    assert(c2 >= 0);
    size_t pos = 0;
    while (pos + 1 < sizeof(buf)) {
        char ch = 0;
        if (read(c2, &ch, 1) <= 0 || ch == '\n') break;
        buf[pos++] = ch;
    }
    buf[pos] = '\0';
    assert(strstr(buf, "media/decode") != NULL);
    static const char ack[] = "{\"ok\":true,\"codec\":\"c2.qti.avc.decoder\",\"width\":1280,\"height\":720,\"dmabuf\":true}\n";
    assert(write(c2, ack, sizeof(ack) - 1) == (ssize_t)(sizeof(ack) - 1));

    /* Read AMDI packet */
    struct __attribute__((packed)) { uint32_t magic, len, flags; int64_t pts; } in_hdr;
    assert(read(c2, &in_hdr, sizeof(in_hdr)) == (ssize_t)sizeof(in_hdr));
    assert(in_hdr.magic == 0x49444D41U && in_hdr.len == 4U);
    uint8_t payload[4];
    assert(read(c2, payload, 4) == 4);

    /* Send AMDD zero-copy memfd/dmabuf frame via SCM_RIGHTS */
    int mfd = memfd_create("andy-vaapi-test", MFD_CLOEXEC);
    assert(mfd >= 0);
    assert(ftruncate(mfd, 1280 * 720 * 3 / 2) == 0);
    struct __attribute__((packed)) { uint32_t magic, w, h, stride, fmt; int64_t pts; } out_hdr = {
        0x44444D41U, 1280, 720, 1280, 35, in_hdr.pts
    };
    struct iovec iov = { .iov_base = &out_hdr, .iov_len = sizeof(out_hdr) };
    union { char cbuf[CMSG_SPACE(sizeof(int))]; struct cmsghdr align; } u;
    memset(&u, 0, sizeof(u));
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    msg.msg_control = u.cbuf;
    msg.msg_controllen = sizeof(u.cbuf);
    struct cmsghdr* cm = CMSG_FIRSTHDR(&msg);
    cm->cmsg_level = SOL_SOCKET;
    cm->cmsg_type = SCM_RIGHTS;
    cm->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cm), &mfd, sizeof(int));
    assert(sendmsg(c2, &msg, 0) == (ssize_t)sizeof(out_hdr));
    close(mfd);
    close(c2);
    return NULL;
}

int main(int argc, char** argv) {
    assert(argc >= 2);
    snprintf(g_sock_path, sizeof(g_sock_path), "/tmp/andy-vaapi-test-%d.sock", getpid());
    unlink(g_sock_path);
    int srv = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    assert(srv >= 0);
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", g_sock_path);
    assert(bind(srv, (struct sockaddr*)&addr, sizeof(addr)) == 0);
    assert(listen(srv, 4) == 0);
    setenv("ANDY_FRAMEWORK_SOCKET", g_sock_path, 1);

    pthread_t th;
    assert(pthread_create(&th, NULL, mock_framework_thread, &srv) == 0);

    void* handle = dlopen(argv[1], RTLD_NOW);
    assert(handle != NULL);
    typedef VAStatus (*InitFn)(VADriverContextP);
    InitFn init_fn = (InitFn)dlsym(handle, "__vaDriverInit_1_24");
    assert(init_fn != NULL);

    struct VADriverVTable vtable;
    memset(&vtable, 0, sizeof(vtable));
    struct VADriverContext ctx;
    memset(&ctx, 0, sizeof(ctx));
    ctx.vtable = &vtable;

    assert(init_fn(&ctx) == VA_STATUS_SUCCESS);

    VAProfile profiles[12];
    int nprof = 0;
    assert(vtable.vaQueryConfigProfiles(&ctx, profiles, &nprof) == VA_STATUS_SUCCESS);
    assert(nprof >= 5); /* H264 (3) + HEVC (2) */

    VAConfigID cfg = 0;
    assert(vtable.vaCreateConfig(&ctx, VAProfileH264High, VAEntrypointVLD, NULL, 0, &cfg) == VA_STATUS_SUCCESS);

    VASurfaceID surf = 0;
    assert(vtable.vaCreateSurfaces(&ctx, 1280, 720, VA_RT_FORMAT_YUV420, 1, &surf) == VA_STATUS_SUCCESS);

    VAContextID vctx = 0;
    assert(vtable.vaCreateContext(&ctx, cfg, 1280, 720, 0, &surf, 1, &vctx) == VA_STATUS_SUCCESS);

    uint8_t nal[4] = { 0x00, 0x00, 0x00, 0x01 };
    VABufferID buf = 0;
    assert(vtable.vaCreateBuffer(&ctx, vctx, VASliceDataBufferType, 4, 1, nal, &buf) == VA_STATUS_SUCCESS);
    assert(vtable.vaBeginPicture(&ctx, vctx, surf) == VA_STATUS_SUCCESS);
    assert(vtable.vaRenderPicture(&ctx, vctx, &buf, 1) == VA_STATUS_SUCCESS);
    assert(vtable.vaEndPicture(&ctx, vctx) == VA_STATUS_SUCCESS);

    VADRMPRIMESurfaceDescriptor desc;
    assert(vtable.vaExportSurfaceHandle(&ctx, surf, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2, 0, &desc) == VA_STATUS_SUCCESS);
    assert(desc.width == 1280 && desc.height == 720 && desc.num_objects == 1 && desc.objects[0].fd >= 0);
    close(desc.objects[0].fd);

    assert(vtable.vaDestroyBuffer(&ctx, buf) == VA_STATUS_SUCCESS);
    assert(vtable.vaDestroyContext(&ctx, vctx) == VA_STATUS_SUCCESS);
    assert(vtable.vaDestroySurfaces(&ctx, &surf, 1) == VA_STATUS_SUCCESS);
    assert(vtable.vaDestroyConfig(&ctx, cfg) == VA_STATUS_SUCCESS);
    assert(vtable.vaTerminate(&ctx) == VA_STATUS_SUCCESS);
    dlclose(handle);

    pthread_join(th, NULL);
    close(srv);
    unlink(g_sock_path);
    printf("PASS: andy_drv_video.so VA-API ListCodecs + zero-copy DRM_PRIME_2 DMA-BUF export\n");
    return 0;
}
