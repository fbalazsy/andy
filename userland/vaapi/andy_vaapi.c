// SPDX-License-Identifier: MIT
// Linux VA-API driver (`andy_drv_video.so`, LIBVA_DRIVER_NAME=andy) bridging
// VA-API 1.x video decode calls to Android hardware MediaCodec over
// `/run/andy/org.andy.Framework` (`org.andy.Media.ListCodecs` + `media/decode`
// upgrade session with zero-copy `SCM_RIGHTS` DMA-BUF export).

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdbool.h>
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

#define ANDY_MEDIA_IN_MAGIC_LE     0x49444D41U /* 'A','M','D','I' */
#define ANDY_MEDIA_DMABUF_MAGIC_LE 0x44444D41U /* 'A','M','D','D' */
#define ANDY_MEDIA_NV12_MAGIC_LE   0x46444D41U /* 'A','M','D','F' */
#define ANDY_MEDIA_EOS_MAGIC_LE    0x45444D41U /* 'A','M','D','E' */

#define DRM_FORMAT_NV12 0x3231564EU /* 'N','V','1','2' */
#ifndef DRM_FORMAT_R8
#define DRM_FORMAT_R8   0x20203852U /* 'R','8',' ',' ' */
#endif
#ifndef DRM_FORMAT_GR88
#define DRM_FORMAT_GR88 0x38385247U /* 'G','R','8','8' */
#endif
#define MAX_CONFIGS  32
#define MAX_SURFACES 64
#define MAX_CONTEXTS 16
#define MAX_BUFFERS  128
#define MAX_PROFILES 12

typedef struct {
    bool      used;
    VAProfile profile;
    VAEntrypoint entrypoint;
} AndyVaConfig;

typedef struct {
    bool     used;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint32_t fourcc;
    int      dmabuf_fd;
    uint8_t* nv12_data;
    size_t   nv12_size;
} AndyVaSurface;

typedef struct {
    bool       used;
    VAConfigID config_id;
    uint32_t   width;
    uint32_t   height;
    int        stream_fd;
    bool       dmabuf_active;
    VASurfaceID current_target;
    uint64_t   frame_pts_us;
} AndyVaContext;

typedef struct {
    bool         used;
    VABufferType type;
    uint32_t     size;
    uint32_t     num_elements;
    uint8_t*     data;
} AndyVaBuffer;

typedef struct {
    pthread_mutex_t mu;
    char            sock_path[256];
    VAProfile       profiles[MAX_PROFILES];
    int             num_profiles;
    AndyVaConfig    configs[MAX_CONFIGS];
    AndyVaSurface   surfaces[MAX_SURFACES];
    AndyVaContext   contexts[MAX_CONTEXTS];
    AndyVaBuffer    buffers[MAX_BUFFERS];
} AndyVaDrv;

static const char* profile_to_mime(VAProfile p) {
    switch (p) {
        case VAProfileH264ConstrainedBaseline:
        case VAProfileH264Main:
        case VAProfileH264High:
            return "video/avc";
        case VAProfileHEVCMain:
        case VAProfileHEVCMain10:
            return "video/hevc";
        case VAProfileVP9Profile0:
        case VAProfileVP9Profile2:
            return "video/x-vnd.on2.vp9";
        case VAProfileAV1Profile0:
            return "video/av01";
        default:
            return NULL;
    }
}

static int connect_framework(const char* sock_path) {
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return -1;
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, sock_path, sizeof(addr.sun_path) - 1);
    if (connect(fd, (struct sockaddr*)&addr, sizeof(addr)) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static bool write_all(int fd, const void* buf, size_t len) {
    const uint8_t* p = (const uint8_t*)buf;
    while (len > 0) {
        ssize_t n = send(fd, p, len, MSG_NOSIGNAL);
        if (n < 0) {
            if (errno == EINTR) continue;
            return false;
        }
        if (n == 0) return false;
        p += (size_t)n;
        len -= (size_t)n;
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
        msg.msg_iov = &iov;
        msg.msg_iovlen = 1;
        msg.msg_control = u.cbuf;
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
                if (out_fd && *out_fd < 0) {
                    *out_fd = rfd;
                } else if (rfd >= 0) {
                    close(rfd);
                }
            }
        }
        got += (size_t)n;
    }
    return true;
}

static void add_profile_unique(AndyVaDrv* drv, VAProfile p) {
    if (drv->num_profiles >= MAX_PROFILES) return;
    for (int i = 0; i < drv->num_profiles; i++) {
        if (drv->profiles[i] == p) return;
    }
    drv->profiles[drv->num_profiles++] = p;
}

/* Query org.andy.Media.ListCodecs over NUL-delimited Varlink to discover HW decoders. */
static void probe_framework_profiles(AndyVaDrv* drv) {
    drv->num_profiles = 0;
    int fd = connect_framework(drv->sock_path);
    if (fd >= 0) {
        static const char req[] =
            "{\"method\":\"org.andy.Media.ListCodecs\",\"parameters\":{\"mimePrefix\":\"video/\",\"hardwareOnly\":true}}";
        if (write_all(fd, req, sizeof(req))) { /* includes NUL terminator */
            char resp[32768];
            size_t pos = 0;
            while (pos + 1 < sizeof(resp)) {
                ssize_t n = read(fd, resp + pos, sizeof(resp) - 1 - pos);
                if (n < 0) {
                    if (errno == EINTR) continue;
                    break;
                }
                if (n == 0) break;
                pos += (size_t)n;
                if (memchr(resp, '\0', pos) != NULL) break;
            }
            resp[pos] = '\0';
            if (strstr(resp, "video/avc") != NULL) {
                add_profile_unique(drv, VAProfileH264ConstrainedBaseline);
                add_profile_unique(drv, VAProfileH264Main);
                add_profile_unique(drv, VAProfileH264High);
            }
            if (strstr(resp, "video/hevc") != NULL) {
                add_profile_unique(drv, VAProfileHEVCMain);
                add_profile_unique(drv, VAProfileHEVCMain10);
            }
            if (strstr(resp, "video/x-vnd.on2.vp9") != NULL) {
                add_profile_unique(drv, VAProfileVP9Profile0);
            }
            if (strstr(resp, "video/av01") != NULL) {
                add_profile_unique(drv, VAProfileAV1Profile0);
            }
        }
        close(fd);
    }
    if (drv->num_profiles == 0) {
        add_profile_unique(drv, VAProfileH264Main);
        add_profile_unique(drv, VAProfileH264High);
        add_profile_unique(drv, VAProfileHEVCMain);
        add_profile_unique(drv, VAProfileVP9Profile0);
    }
}

static int open_decode_session(const char* sock_path, const char* mime, uint32_t w, uint32_t h, bool* out_dmabuf) {
    int fd = connect_framework(sock_path);
    if (fd < 0) return -1;
    char req[512];
    int n = snprintf(
        req, sizeof(req),
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"media/decode\",\"params\":{\"mime\":\"%s\",\"width\":%u,\"height\":%u,\"dmabuf\":true}}\n",
        mime, w, h);
    if (n <= 0 || !write_all(fd, req, (size_t)n)) {
        close(fd);
        return -1;
    }
    char ack[1024];
    size_t pos = 0;
    while (pos + 1 < sizeof(ack)) {
        char c = 0;
        ssize_t r = read(fd, &c, 1);
        if (r < 0) {
            if (errno == EINTR) continue;
            close(fd);
            return -1;
        }
        if (r == 0) { close(fd); return -1; }
        if (c == '\n') break;
        ack[pos++] = c;
    }
    ack[pos] = '\0';
    if (strstr(ack, "\"ok\":true") == NULL) {
        close(fd);
        return -1;
    }
    if (out_dmabuf) {
        *out_dmabuf = (strstr(ack, "\"dmabuf\":true") != NULL);
    }
    return fd;
}

static VAStatus andy_QueryConfigProfiles(VADriverContextP ctx, VAProfile* profile_list, int* num_profiles) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    pthread_mutex_lock(&drv->mu);
    for (int i = 0; i < drv->num_profiles; i++) {
        profile_list[i] = drv->profiles[i];
    }
    *num_profiles = drv->num_profiles;
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_QueryConfigEntrypoints(VADriverContextP ctx, VAProfile profile,
                                            VAEntrypoint* entrypoint_list, int* num_entrypoints) {
    (void)ctx;
    if (!profile_to_mime(profile)) {
        *num_entrypoints = 0;
        return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
    }
    entrypoint_list[0] = VAEntrypointVLD;
    *num_entrypoints = 1;
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_GetConfigAttributes(VADriverContextP ctx, VAProfile profile, VAEntrypoint entrypoint,
                                         VAConfigAttrib* attrib_list, int num_attribs) {
    (void)ctx; (void)profile; (void)entrypoint;
    for (int i = 0; i < num_attribs; i++) {
        if (attrib_list[i].type == VAConfigAttribRTFormat) {
            attrib_list[i].value = VA_RT_FORMAT_YUV420;
        } else {
            attrib_list[i].value = VA_ATTRIB_NOT_SUPPORTED;
        }
    }
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_CreateConfig(VADriverContextP ctx, VAProfile profile, VAEntrypoint entrypoint,
                                  VAConfigAttrib* attrib_list, int num_attribs, VAConfigID* config_id) {
    (void)attrib_list; (void)num_attribs;
    if (!profile_to_mime(profile)) return VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
    if (entrypoint != VAEntrypointVLD) return VA_STATUS_ERROR_UNSUPPORTED_ENTRYPOINT;
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    pthread_mutex_lock(&drv->mu);
    for (int i = 0; i < MAX_CONFIGS; i++) {
        if (!drv->configs[i].used) {
            drv->configs[i].used = true;
            drv->configs[i].profile = profile;
            drv->configs[i].entrypoint = entrypoint;
            *config_id = (VAConfigID)(i + 1);
            pthread_mutex_unlock(&drv->mu);
            return VA_STATUS_SUCCESS;
        }
    }
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_ERROR_ALLOCATION_FAILED;
}

static VAStatus andy_DestroyConfig(VADriverContextP ctx, VAConfigID config_id) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)config_id - 1;
    if (idx < 0 || idx >= MAX_CONFIGS) return VA_STATUS_ERROR_INVALID_CONFIG;
    pthread_mutex_lock(&drv->mu);
    drv->configs[idx].used = false;
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_QueryConfigAttributes(VADriverContextP ctx, VAConfigID config_id, VAProfile* profile,
                                           VAEntrypoint* entrypoint, VAConfigAttrib* attrib_list, int* num_attribs) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)config_id - 1;
    if (idx < 0 || idx >= MAX_CONFIGS) return VA_STATUS_ERROR_INVALID_CONFIG;
    pthread_mutex_lock(&drv->mu);
    if (!drv->configs[idx].used) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_INVALID_CONFIG;
    }
    *profile = drv->configs[idx].profile;
    *entrypoint = drv->configs[idx].entrypoint;
    attrib_list[0].type = VAConfigAttribRTFormat;
    attrib_list[0].value = VA_RT_FORMAT_YUV420;
    *num_attribs = 1;
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_CreateSurfaces2(VADriverContextP ctx, unsigned int format, unsigned int width,
                                     unsigned int height, VASurfaceID* surfaces, unsigned int num_surfaces,
                                     VASurfaceAttrib* attrib_list, unsigned int num_attribs) {
    (void)format; (void)attrib_list; (void)num_attribs;
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    pthread_mutex_lock(&drv->mu);
    unsigned int created = 0;
    for (int i = 0; i < MAX_SURFACES && created < num_surfaces; i++) {
        if (!drv->surfaces[i].used) {
            drv->surfaces[i].used = true;
            drv->surfaces[i].width = width;
            drv->surfaces[i].height = height;
            drv->surfaces[i].stride = width;
            drv->surfaces[i].fourcc = DRM_FORMAT_NV12;
            drv->surfaces[i].dmabuf_fd = -1;
            drv->surfaces[i].nv12_data = NULL;
            drv->surfaces[i].nv12_size = 0;
            surfaces[created++] = (VASurfaceID)(i + 1);
        }
    }
    if (created < num_surfaces) {
        for (unsigned int k = 0; k < created; k++) {
            int sidx = (int)surfaces[k] - 1;
            if (sidx >= 0 && sidx < MAX_SURFACES) {
                drv->surfaces[sidx].used = false;
            }
            surfaces[k] = VA_INVALID_SURFACE;
        }
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_ALLOCATION_FAILED;
    }
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_CreateSurfaces(VADriverContextP ctx, int width, int height, int format,
                                    int num_surfaces, VASurfaceID* surfaces) {
    return andy_CreateSurfaces2(ctx, (unsigned int)format, (unsigned int)width, (unsigned int)height,
                                surfaces, (unsigned int)num_surfaces, NULL, 0);
}

static VAStatus andy_DestroySurfaces(VADriverContextP ctx, VASurfaceID* surface_list, int num_surfaces) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    pthread_mutex_lock(&drv->mu);
    for (int n = 0; n < num_surfaces; n++) {
        int idx = (int)surface_list[n] - 1;
        if (idx >= 0 && idx < MAX_SURFACES && drv->surfaces[idx].used) {
            if (drv->surfaces[idx].dmabuf_fd >= 0) close(drv->surfaces[idx].dmabuf_fd);
            free(drv->surfaces[idx].nv12_data);
            memset(&drv->surfaces[idx], 0, sizeof(AndyVaSurface));
            drv->surfaces[idx].dmabuf_fd = -1;
        }
    }
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_CreateContext(VADriverContextP ctx, VAConfigID config_id, int picture_width,
                                   int picture_height, int flag, VASurfaceID* render_targets,
                                   int num_render_targets, VAContextID* context) {
    (void)flag; (void)render_targets; (void)num_render_targets;
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int cidx = (int)config_id - 1;
    if (cidx < 0 || cidx >= MAX_CONFIGS) return VA_STATUS_ERROR_INVALID_CONFIG;
    pthread_mutex_lock(&drv->mu);
    if (!drv->configs[cidx].used) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_INVALID_CONFIG;
    }
    const char* mime = profile_to_mime(drv->configs[cidx].profile);
    int slot = -1;
    for (int i = 0; i < MAX_CONTEXTS; i++) {
        if (!drv->contexts[i].used) { slot = i; break; }
    }
    if (slot < 0 || !mime) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_ALLOCATION_FAILED;
    }
    // Reserve slot and copy sock_path under lock, then perform blocking IPC outside drv->mu.
    char sock_copy[sizeof(drv->sock_path)];
    snprintf(sock_copy, sizeof(sock_copy), "%s", drv->sock_path);
    drv->contexts[slot].used = true;
    drv->contexts[slot].stream_fd = -1;
    pthread_mutex_unlock(&drv->mu);

    bool dmabuf = false;
    int sfd = open_decode_session(sock_copy, mime, (uint32_t)picture_width, (uint32_t)picture_height, &dmabuf);

    pthread_mutex_lock(&drv->mu);
    if (sfd < 0) {
        drv->contexts[slot].used = false;
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_OPERATION_FAILED;
    }
    drv->contexts[slot].config_id = config_id;
    drv->contexts[slot].width = (uint32_t)picture_width;
    drv->contexts[slot].height = (uint32_t)picture_height;
    drv->contexts[slot].stream_fd = sfd;
    drv->contexts[slot].dmabuf_active = dmabuf;
    drv->contexts[slot].current_target = VA_INVALID_SURFACE;
    drv->contexts[slot].frame_pts_us = 0;
    *context = (VAContextID)(slot + 1);
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_DestroyContext(VADriverContextP ctx, VAContextID context) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)context - 1;
    if (idx < 0 || idx >= MAX_CONTEXTS) return VA_STATUS_ERROR_INVALID_CONTEXT;
    pthread_mutex_lock(&drv->mu);
    if (drv->contexts[idx].used) {
        if (drv->contexts[idx].stream_fd >= 0) close(drv->contexts[idx].stream_fd);
        drv->contexts[idx].used = false;
        drv->contexts[idx].stream_fd = -1;
    }
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_CreateBuffer(VADriverContextP ctx, VAContextID context, VABufferType type,
                                  unsigned int size, unsigned int num_elements, void* data, VABufferID* buf_id) {
    (void)context;
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    size_t total = (size_t)size * (size_t)num_elements;
    uint8_t* copy = (uint8_t*)malloc(total > 0 ? total : 1);
    if (!copy) return VA_STATUS_ERROR_ALLOCATION_FAILED;
    if (data && total > 0) memcpy(copy, data, total);
    pthread_mutex_lock(&drv->mu);
    for (int i = 0; i < MAX_BUFFERS; i++) {
        if (!drv->buffers[i].used) {
            drv->buffers[i].used = true;
            drv->buffers[i].type = type;
            drv->buffers[i].size = size;
            drv->buffers[i].num_elements = num_elements;
            drv->buffers[i].data = copy;
            *buf_id = (VABufferID)(i + 1);
            pthread_mutex_unlock(&drv->mu);
            return VA_STATUS_SUCCESS;
        }
    }
    pthread_mutex_unlock(&drv->mu);
    free(copy);
    return VA_STATUS_ERROR_ALLOCATION_FAILED;
}

static VAStatus andy_MapBuffer(VADriverContextP ctx, VABufferID buf_id, void** pbuf) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)buf_id - 1;
    if (idx < 0 || idx >= MAX_BUFFERS) return VA_STATUS_ERROR_INVALID_BUFFER;
    pthread_mutex_lock(&drv->mu);
    if (!drv->buffers[idx].used) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_INVALID_BUFFER;
    }
    *pbuf = drv->buffers[idx].data;
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_UnmapBuffer(VADriverContextP ctx, VABufferID buf_id) {
    (void)ctx; (void)buf_id;
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_DestroyBuffer(VADriverContextP ctx, VABufferID buffer_id) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)buffer_id - 1;
    if (idx < 0 || idx >= MAX_BUFFERS) return VA_STATUS_ERROR_INVALID_BUFFER;
    pthread_mutex_lock(&drv->mu);
    if (drv->buffers[idx].used) {
        free(drv->buffers[idx].data);
        memset(&drv->buffers[idx], 0, sizeof(AndyVaBuffer));
    }
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_BeginPicture(VADriverContextP ctx, VAContextID context, VASurfaceID render_target) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)context - 1;
    if (idx < 0 || idx >= MAX_CONTEXTS) return VA_STATUS_ERROR_INVALID_CONTEXT;
    pthread_mutex_lock(&drv->mu);
    if (!drv->contexts[idx].used) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_INVALID_CONTEXT;
    }
    drv->contexts[idx].current_target = render_target;
    pthread_mutex_unlock(&drv->mu);
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_RenderPicture(VADriverContextP ctx, VAContextID context, VABufferID* buffers, int num_buffers) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)context - 1;
    if (idx < 0 || idx >= MAX_CONTEXTS) return VA_STATUS_ERROR_INVALID_CONTEXT;

    pthread_mutex_lock(&drv->mu);
    if (!drv->contexts[idx].used || drv->contexts[idx].stream_fd < 0) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_INVALID_CONTEXT;
    }
    int io_fd = fcntl(drv->contexts[idx].stream_fd, F_DUPFD_CLOEXEC, 0);
    pthread_mutex_unlock(&drv->mu);
    if (io_fd < 0) return VA_STATUS_ERROR_OPERATION_FAILED;

    VAStatus st = VA_STATUS_SUCCESS;
    for (int i = 0; i < num_buffers; i++) {
        int bidx = (int)buffers[i] - 1;
        if (bidx < 0 || bidx >= MAX_BUFFERS) continue;

        uint32_t len = 0;
        uint64_t pts_us = 0;
        uint8_t* payload = NULL;

        pthread_mutex_lock(&drv->mu);
        if (!drv->contexts[idx].used) {
            pthread_mutex_unlock(&drv->mu);
            st = VA_STATUS_ERROR_INVALID_CONTEXT;
            break;
        }
        if (!drv->buffers[bidx].used || drv->buffers[bidx].type != VASliceDataBufferType) {
            pthread_mutex_unlock(&drv->mu);
            continue;
        }
        AndyVaBuffer* b = &drv->buffers[bidx];
        len = b->size * b->num_elements;
        pts_us = drv->contexts[idx].frame_pts_us;
        drv->contexts[idx].frame_pts_us += 16667ULL;
        if (len > 0) {
            payload = (uint8_t*)malloc(len);
            if (!payload) {
                pthread_mutex_unlock(&drv->mu);
                st = VA_STATUS_ERROR_ALLOCATION_FAILED;
                break;
            }
            memcpy(payload, b->data, len);
        }
        pthread_mutex_unlock(&drv->mu);

        struct __attribute__((packed)) {
            uint32_t magic;
            uint32_t len;
            uint32_t flags;
            int64_t  pts_us;
        } hdr = { ANDY_MEDIA_IN_MAGIC_LE, len, 0, (int64_t)pts_us };
        bool ok = write_all(io_fd, &hdr, sizeof(hdr)) && (len == 0 || write_all(io_fd, payload, len));
        free(payload);
        if (!ok) {
            st = VA_STATUS_ERROR_OPERATION_FAILED;
            break;
        }
    }
    close(io_fd);
    return st;
}

static VAStatus andy_EndPicture(VADriverContextP ctx, VAContextID context) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)context - 1;
    if (idx < 0 || idx >= MAX_CONTEXTS) return VA_STATUS_ERROR_INVALID_CONTEXT;

    pthread_mutex_lock(&drv->mu);
    if (!drv->contexts[idx].used || drv->contexts[idx].stream_fd < 0) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_INVALID_CONTEXT;
    }
    int sidx = (int)drv->contexts[idx].current_target - 1;
    if (sidx < 0 || sidx >= MAX_SURFACES || !drv->surfaces[sidx].used) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_INVALID_SURFACE;
    }
    int io_fd = fcntl(drv->contexts[idx].stream_fd, F_DUPFD_CLOEXEC, 0);
    pthread_mutex_unlock(&drv->mu);
    if (io_fd < 0) return VA_STATUS_ERROR_OPERATION_FAILED;

    struct __attribute__((packed)) {
        uint32_t magic;
        uint32_t w;
        uint32_t h;
        uint32_t stride;
        uint32_t extra;
        int64_t  pts_us;
    } out_hdr;
    int dmabuf_fd = -1;
    if (!read_all_with_fd(io_fd, &out_hdr, sizeof(out_hdr), &dmabuf_fd)) {
        close(io_fd);
        return VA_STATUS_ERROR_OPERATION_FAILED;
    }

    if (out_hdr.magic == ANDY_MEDIA_DMABUF_MAGIC_LE && dmabuf_fd >= 0) {
        close(io_fd);
        pthread_mutex_lock(&drv->mu);
        if (!drv->surfaces[sidx].used) {
            pthread_mutex_unlock(&drv->mu);
            close(dmabuf_fd);
            return VA_STATUS_ERROR_INVALID_SURFACE;
        }
        AndyVaSurface* s = &drv->surfaces[sidx];
        if (s->dmabuf_fd >= 0) close(s->dmabuf_fd);
        s->dmabuf_fd = dmabuf_fd;
        s->width = out_hdr.w;
        s->height = out_hdr.h;
        s->stride = out_hdr.stride;
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_SUCCESS;
    }
    if (dmabuf_fd >= 0) close(dmabuf_fd);

    if (out_hdr.magic == ANDY_MEDIA_NV12_MAGIC_LE && out_hdr.extra > 0 && out_hdr.extra <= 64U * 1024U * 1024U) {
        uint8_t* buf = (uint8_t*)malloc(out_hdr.extra);
        if (!buf) {
            close(io_fd);
            return VA_STATUS_ERROR_ALLOCATION_FAILED;
        }
        if (!read_all_with_fd(io_fd, buf, out_hdr.extra, NULL)) {
            free(buf);
            close(io_fd);
            return VA_STATUS_ERROR_OPERATION_FAILED;
        }
        close(io_fd);
        pthread_mutex_lock(&drv->mu);
        if (!drv->surfaces[sidx].used) {
            pthread_mutex_unlock(&drv->mu);
            free(buf);
            return VA_STATUS_ERROR_INVALID_SURFACE;
        }
        AndyVaSurface* s = &drv->surfaces[sidx];
        if (s->dmabuf_fd >= 0) {
            close(s->dmabuf_fd);
            s->dmabuf_fd = -1;
        }
        free(s->nv12_data);
        s->nv12_data = buf;
        s->nv12_size = out_hdr.extra;
        s->width = out_hdr.w;
        s->height = out_hdr.h;
        s->stride = out_hdr.stride;
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_SUCCESS;
    }
    close(io_fd);
    return (out_hdr.magic == ANDY_MEDIA_EOS_MAGIC_LE) ? VA_STATUS_SUCCESS : VA_STATUS_ERROR_OPERATION_FAILED;
}

static VAStatus andy_SyncSurface(VADriverContextP ctx, VASurfaceID render_target) {
    (void)ctx; (void)render_target;
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_QuerySurfaceStatus(VADriverContextP ctx, VASurfaceID render_target, VASurfaceStatus* status) {
    (void)ctx; (void)render_target;
    *status = VASurfaceReady;
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_ExportSurfaceHandle(VADriverContextP ctx, VASurfaceID surface_id, uint32_t mem_type,
                                         uint32_t flags, void* descriptor) {
    if (mem_type != VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2) {
        return VA_STATUS_ERROR_UNSUPPORTED_MEMORY_TYPE;
    }
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    int idx = (int)surface_id - 1;
    if (idx < 0 || idx >= MAX_SURFACES) return VA_STATUS_ERROR_INVALID_SURFACE;

    pthread_mutex_lock(&drv->mu);
    if (!drv->surfaces[idx].used) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_INVALID_SURFACE;
    }
    AndyVaSurface* s = &drv->surfaces[idx];
    if (s->dmabuf_fd < 0) {
        pthread_mutex_unlock(&drv->mu);
        return VA_STATUS_ERROR_OPERATION_FAILED;
    }
    int dup_fd = fcntl(s->dmabuf_fd, F_DUPFD_CLOEXEC, 0);
    uint32_t width = s->width;
    uint32_t height = s->height;
    uint32_t stride = s->stride;
    pthread_mutex_unlock(&drv->mu);
    if (dup_fd < 0) return VA_STATUS_ERROR_OPERATION_FAILED;

    VADRMPRIMESurfaceDescriptor* desc = (VADRMPRIMESurfaceDescriptor*)descriptor;
    memset(desc, 0, sizeof(*desc));
    desc->fourcc = VA_FOURCC_NV12;
    desc->width = width;
    desc->height = height;
    desc->num_objects = 1;
    desc->objects[0].fd = dup_fd;
    desc->objects[0].size = stride * height * 3 / 2;
    desc->objects[0].drm_format_modifier = 0;
    if (flags & VA_EXPORT_SURFACE_COMPOSED_LAYERS) {
        desc->num_layers = 1;
        desc->layers[0].drm_format = DRM_FORMAT_NV12;
        desc->layers[0].num_planes = 2;
        desc->layers[0].object_index[0] = 0;
        desc->layers[0].offset[0] = 0;
        desc->layers[0].pitch[0] = stride;
        desc->layers[0].object_index[1] = 0;
        desc->layers[0].offset[1] = stride * height;
        desc->layers[0].pitch[1] = stride;
    } else {
        desc->num_layers = 2;
        desc->layers[0].drm_format = DRM_FORMAT_R8;
        desc->layers[0].num_planes = 1;
        desc->layers[0].object_index[0] = 0;
        desc->layers[0].offset[0] = 0;
        desc->layers[0].pitch[0] = stride;
        desc->layers[1].drm_format = DRM_FORMAT_GR88;
        desc->layers[1].num_planes = 1;
        desc->layers[1].object_index[0] = 0;
        desc->layers[1].offset[0] = stride * height;
        desc->layers[1].pitch[0] = stride;
    }
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_QuerySurfaceAttributes(VADriverContextP ctx, VAConfigID config,
                                            VASurfaceAttrib* attrib_list, unsigned int* num_attribs) {
    (void)ctx; (void)config;
    if (!attrib_list) {
        *num_attribs = 2;
        return VA_STATUS_SUCCESS;
    }
    if (*num_attribs >= 1) {
        attrib_list[0].type = VASurfaceAttribPixelFormat;
        attrib_list[0].flags = VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE;
        attrib_list[0].value.type = VAGenericValueTypeInteger;
        attrib_list[0].value.value.i = VA_FOURCC_NV12;
    }
    if (*num_attribs >= 2) {
        attrib_list[1].type = VASurfaceAttribMemoryType;
        attrib_list[1].flags = VA_SURFACE_ATTRIB_GETTABLE | VA_SURFACE_ATTRIB_SETTABLE;
        attrib_list[1].value.type = VAGenericValueTypeInteger;
        attrib_list[1].value.value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2;
    }
    *num_attribs = 2;
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_QueryImageFormats(VADriverContextP ctx, VAImageFormat* format_list, int* num_formats) {
    (void)ctx;
    memset(&format_list[0], 0, sizeof(VAImageFormat));
    format_list[0].fourcc = VA_FOURCC_NV12;
    format_list[0].byte_order = VA_LSB_FIRST;
    format_list[0].bits_per_pixel = 12;
    *num_formats = 1;
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_Terminate(VADriverContextP ctx) {
    AndyVaDrv* drv = (AndyVaDrv*)ctx->pDriverData;
    if (!drv) return VA_STATUS_SUCCESS;
    for (int i = 0; i < MAX_CONTEXTS; i++) {
        if (drv->contexts[i].used && drv->contexts[i].stream_fd >= 0) close(drv->contexts[i].stream_fd);
    }
    for (int i = 0; i < MAX_SURFACES; i++) {
        if (drv->surfaces[i].used) {
            if (drv->surfaces[i].dmabuf_fd >= 0) close(drv->surfaces[i].dmabuf_fd);
            free(drv->surfaces[i].nv12_data);
        }
    }
    for (int i = 0; i < MAX_BUFFERS; i++) {
        if (drv->buffers[i].used) free(drv->buffers[i].data);
    }
    pthread_mutex_destroy(&drv->mu);
    free(drv);
    ctx->pDriverData = NULL;
    return VA_STATUS_SUCCESS;
}

static VAStatus andy_va_init_common(VADriverContextP ctx) {
    AndyVaDrv* drv = (AndyVaDrv*)calloc(1, sizeof(AndyVaDrv));
    if (!drv) return VA_STATUS_ERROR_ALLOCATION_FAILED;
    pthread_mutex_init(&drv->mu, NULL);
    for (int i = 0; i < MAX_SURFACES; i++) drv->surfaces[i].dmabuf_fd = -1;
    for (int i = 0; i < MAX_CONTEXTS; i++) drv->contexts[i].stream_fd = -1;
    const char* env_sock = getenv("ANDY_FRAMEWORK_SOCKET");
    strncpy(drv->sock_path, (env_sock && *env_sock) ? env_sock : "/run/andy/org.andy.Framework",
            sizeof(drv->sock_path) - 1);
    probe_framework_profiles(drv);

    ctx->version_major = VA_MAJOR_VERSION;
    ctx->version_minor = VA_MINOR_VERSION;
    ctx->max_profiles = MAX_PROFILES;
    ctx->max_entrypoints = 2;
    ctx->max_attributes = 8;
    ctx->max_image_formats = 2;
    ctx->max_subpic_formats = 1;
    ctx->max_display_attributes = 1;
    ctx->str_vendor = "andy VA-API MediaCodec bridge";
    ctx->pDriverData = drv;

    struct VADriverVTable* v = ctx->vtable;
    v->vaTerminate             = andy_Terminate;
    v->vaQueryConfigProfiles   = andy_QueryConfigProfiles;
    v->vaQueryConfigEntrypoints = andy_QueryConfigEntrypoints;
    v->vaGetConfigAttributes   = andy_GetConfigAttributes;
    v->vaCreateConfig          = andy_CreateConfig;
    v->vaDestroyConfig         = andy_DestroyConfig;
    v->vaQueryConfigAttributes = andy_QueryConfigAttributes;
    v->vaCreateSurfaces        = andy_CreateSurfaces;
    v->vaCreateSurfaces2       = andy_CreateSurfaces2;
    v->vaDestroySurfaces       = andy_DestroySurfaces;
    v->vaCreateContext         = andy_CreateContext;
    v->vaDestroyContext        = andy_DestroyContext;
    v->vaCreateBuffer          = andy_CreateBuffer;
    v->vaMapBuffer             = andy_MapBuffer;
    v->vaUnmapBuffer           = andy_UnmapBuffer;
    v->vaDestroyBuffer         = andy_DestroyBuffer;
    v->vaBeginPicture          = andy_BeginPicture;
    v->vaRenderPicture         = andy_RenderPicture;
    v->vaEndPicture            = andy_EndPicture;
    v->vaSyncSurface           = andy_SyncSurface;
    v->vaQuerySurfaceStatus    = andy_QuerySurfaceStatus;
    v->vaQuerySurfaceAttributes = andy_QuerySurfaceAttributes;
    v->vaQueryImageFormats     = andy_QueryImageFormats;
    v->vaExportSurfaceHandle   = andy_ExportSurfaceHandle;
    return VA_STATUS_SUCCESS;
}

#define DEFINE_VA_INIT(maj, min) \
    __attribute__((visibility("default"))) \
    VAStatus __vaDriverInit_##maj##_##min(VADriverContextP ctx) { return andy_va_init_common(ctx); }

DEFINE_VA_INIT(1, 0)
DEFINE_VA_INIT(1, 20)
DEFINE_VA_INIT(1, 22)
DEFINE_VA_INIT(1, 23)
DEFINE_VA_INIT(1, 24)
