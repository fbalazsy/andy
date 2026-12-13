// SPDX-License-Identifier: MIT
// Qualcomm KGSL / DRM-less container headless EGL + DMA-BUF + zwp_linux_dmabuf_v1 shim for Wayland
// compositors (`Hyprland` with `AQ_BACKENDS=wayland` + `CDMABufHeapAllocator` on `/dev/dma_heap/system`).
//
// Part of the DE/WM-agnostic `andy` core layer (`supervisor/gpu/kgsl_egl_shim.c`).
//
// Solves three platform constraints on Android Qualcomm KGSL (`/dev/kgsl-3d0`, no `/dev/dri/renderD*`):
//   1. `CHyprOpenGLImpl` calls `drmGetRenderDeviceNameFromFd(fd)`, `gbm_create_device(fd)`, and
//      `eglGetPlatformDisplayEXT(EGL_PLATFORM_GBM_KHR, gbm, attribs)` -> redirected cleanly to
//      `EGL_PLATFORM_SURFACELESS_MESA` on hardware Adreno Turnip+Zink (`ANDY_KGSL_ZINK=1`), with
//      automatic zero-JIT software fallback if hardware Vulkan is unavailable.
//   2. `CLinuxDMABufV1Protocol` queries `Aquamarine::CBackend::drmFD()` + `drmGetDeviceFromDevId()`
//      to advertise `zwp_linux_dmabuf_v1` to nested Wayland clients (`wayland-1`). By returning an
//      open `/dev/kgsl-3d0` descriptor and a primary-only `drmDevice` (`1 << DRM_NODE_PRIMARY`,
//      no `DRM_NODE_RENDER`), Hyprland skips GEM `drmPrimeFDToHandle` checks and keeps
//      `zwp_linux_dmabuf_v1` active so Vulkan Wayland clients (`QSG_RHI_BACKEND=vulkan`,
//      `GSK_RENDERER=vulkan`, Turnip KGSL `VK_KHR_wayland_surface`) render 100% on hardware GPU
//      and hand zero-copy KGSL DMA-BUFs directly to Hyprland's `eglCreateImageKHR`.
//   3. Fallback software `EGL_LINUX_DMA_BUF_EXT` FBO readback path if hardware Zink is disabled.
//
// Loaded strictly into the compositor (`Hyprland`) via `LD_PRELOAD` and immediately stripped from
// `environ` in the constructor so child Wayland clients never inherit `LD_PRELOAD`.

#define _GNU_SOURCE
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
#include <dlfcn.h>
#include <drm_fourcc.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/dma-buf.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <sys/utsname.h>
#include <stdarg.h>
#include <time.h>
#include <unistd.h>
#include <xf86drm.h>
#if defined(__aarch64__)
#include <arm_neon.h>
#endif

struct gbm_device;

#ifndef EGL_PLATFORM_GBM_KHR
#define EGL_PLATFORM_GBM_KHR 0x31D7
#endif

#ifndef EGL_PLATFORM_SURFACELESS_MESA
#define EGL_PLATFORM_SURFACELESS_MESA 0x31DD
#endif

#ifndef EGL_LINUX_DMA_BUF_EXT
#define EGL_LINUX_DMA_BUF_EXT 0x3270
#endif

#ifndef DRM_FORMAT_ABGR16161616F
#define DRM_FORMAT_ABGR16161616F fourcc_code('A', 'B', '4', 'H')
#endif

#define KGSL_DMABUF_IMG_MAGIC 0x4B47534C444D4131ULL // "KGSLDMA1"
#define MAX_TRACKED_SLOTS 64

typedef struct {
    uint64_t magic;
    int      fd;
    int      width;
    int      height;
    uint32_t fourcc;
    int      offset;
    int      pitch;
    void*    mapped_ptr;
    size_t   mapped_len;
} KgslSoftDmabufImage;

typedef struct {
    GLuint               id;
    KgslSoftDmabufImage* img;
} SlotBinding;

typedef struct {
    GLuint               fbo;
    KgslSoftDmabufImage* img;
    int                  dirty;
} FboBinding;

static uint64_t kKgslDummyGbmToken = 0x4B47534C45474C30ULL; // "KGSLEGL0"
static PFNEGLGETPLATFORMDISPLAYEXTPROC gRealGetPlatformDisplayEXT = NULL;
static PFNEGLCREATEIMAGEKHRPROC        gRealCreateImageKHR        = NULL;
static PFNEGLDESTROYIMAGEKHRPROC       gRealDestroyImageKHR       = NULL;
static PFNGLEGLIMAGETARGETRENDERBUFFERSTORAGEOESPROC gRealTargetRbo = NULL;
static PFNGLEGLIMAGETARGETTEXTURE2DOESPROC           gRealTargetTex = NULL;

static int          gUsingSoftDmabuf = 0;
static char         gExtStringBuf[4096];
static SlotBinding  gRboBindings[MAX_TRACKED_SLOTS];
static SlotBinding  gTexBindings[MAX_TRACKED_SLOTS];
static FboBinding   gFboBindings[MAX_TRACKED_SLOTS];
static GLuint       gCurrentDrawFbo = 0;

static pthread_once_t gKgslFdOnce = PTHREAD_ONCE_INIT;
static int            gKgslFd     = -1;
static dev_t          gKgslRdev   = 0;

static int is_hyprland_process(void) {
    return program_invocation_short_name != NULL &&
           strcmp(program_invocation_short_name, "Hyprland") == 0;
}

static void init_kgsl_fd_once(void) {
    int fd = open("/dev/kgsl-3d0", O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        struct stat st;
        if (fstat(fd, &st) == 0) {
            gKgslRdev = st.st_rdev;
        }
        gKgslFd = fd;
    }
}

static int get_kgsl_fd(void) {
    pthread_once(&gKgslFdOnce, init_kgsl_fd_once);
    return gKgslFd;
}

static int is_kgsl_or_null_fd(int fd) {
    if (fd < 0) return 1;
    (void)get_kgsl_fd();
    struct stat st;
    if (fstat(fd, &st) == 0 && S_ISCHR(st.st_mode)) {
        if (major(st.st_rdev) == 1 && minor(st.st_rdev) == 3) {
            return 1;
        }
        if (gKgslRdev != 0 && st.st_rdev == gKgslRdev) {
            return 1;
        }
    }
    return 0;
}

#define KGSL_FAKE_DRM_REVISION 0x4B47534Cu // "KGSL"

static drmDevicePtr alloc_kgsl_drm_device(int include_render_node) {
    drmDevicePtr dev = (drmDevicePtr)calloc(1, sizeof(drmDevice));
    if (!dev) return NULL;
    dev->nodes = (char**)calloc(DRM_NODE_MAX, sizeof(char*));
    if (!dev->nodes) {
        free(dev);
        return NULL;
    }
    dev->nodes[DRM_NODE_PRIMARY] = strdup("/dev/kgsl-3d0");
    if (!dev->nodes[DRM_NODE_PRIMARY]) {
        free(dev->nodes);
        free(dev);
        return NULL;
    }
    dev->available_nodes = (1 << DRM_NODE_PRIMARY);
    if (include_render_node) {
        dev->nodes[DRM_NODE_RENDER] = strdup("/dev/kgsl-3d0");
        if (!dev->nodes[DRM_NODE_RENDER]) {
            free(dev->nodes[DRM_NODE_PRIMARY]);
            free(dev->nodes);
            free(dev);
            return NULL;
        }
        dev->available_nodes |= (1 << DRM_NODE_RENDER);
    }
    dev->bustype = DRM_BUS_PLATFORM;
    // Tag fake drmDevice allocations without fixed-size global arrays (thread-safe & leak-free).
    dev->businfo.pci = (drmPciBusInfoPtr)(uintptr_t)KGSL_FAKE_DRM_REVISION;
    return dev;
}

static int is_fake_kgsl_drm_device(const drmDevice* dev) {
    return dev != NULL &&
           dev->bustype == DRM_BUS_PLATFORM &&
           (uintptr_t)dev->businfo.pci == (uintptr_t)KGSL_FAKE_DRM_REVISION;
}

int _ZN10Aquamarine8CBackend5drmFDEv(void* self) {
    static int (*real_fn)(void*) = NULL;
    if (!real_fn) {
        real_fn = (int (*)(void*))dlsym(RTLD_NEXT, "_ZN10Aquamarine8CBackend5drmFDEv");
    }
    int fd = real_fn ? real_fn(self) : -1;
    if (fd >= 0) {
        return fd;
    }
    int kfd = get_kgsl_fd();
    if (kfd >= 0) {
        static int logged = 0;
        if (!logged) {
            logged = 1;
            fprintf(stderr,
                    "[kgsl_egl_shim] CBackend::drmFD() -> /dev/kgsl-3d0 (fd=%d rdev=%u:%u) enabling zwp_linux_dmabuf_v1\n",
                    kfd, (unsigned)major(gKgslRdev), (unsigned)minor(gKgslRdev));
            fflush(stderr);
        }
        return kfd;
    }
    return -1;
}

int drmGetDeviceFromDevId(dev_t dev_id, uint32_t flags, drmDevicePtr* device) {
    (void)get_kgsl_fd();
    if (device && gKgslRdev != 0 && dev_id == gKgslRdev) {
        // Compositor (`Hyprland`) gets PRIMARY-only so CLinuxDMABufV1Protocol skips GEM prime
        // handle checks; Wayland clients get PRIMARY + RENDER so Mesa dri2_initialize_wayland_drm
        // + Zink + Kopper bind hardware Adreno Turnip Vulkan over zwp_linux_dmabuf_v1.
        drmDevicePtr dev = alloc_kgsl_drm_device(!is_hyprland_process());
        if (!dev) return -ENOMEM;
        *device = dev;
        return 0;
    }
    int (*real_fn)(dev_t, uint32_t, drmDevicePtr*) =
        (int (*)(dev_t, uint32_t, drmDevicePtr*))dlsym(RTLD_NEXT, "drmGetDeviceFromDevId");
    return real_fn ? real_fn(dev_id, flags, device) : -ENODEV;
}

int drmGetDevice2(int fd, uint32_t flags, drmDevicePtr* device) {
    if (device && fd >= 0 && is_kgsl_or_null_fd(fd) && get_kgsl_fd() >= 0) {
        drmDevicePtr dev = alloc_kgsl_drm_device(!is_hyprland_process());
        if (!dev) return -ENOMEM;
        *device = dev;
        return 0;
    }
    int (*real_fn)(int, uint32_t, drmDevicePtr*) =
        (int (*)(int, uint32_t, drmDevicePtr*))dlsym(RTLD_NEXT, "drmGetDevice2");
    return real_fn ? real_fn(fd, flags, device) : -ENODEV;
}

int drmGetDevice(int fd, drmDevicePtr* device) {
    return drmGetDevice2(fd, 0, device);
}

int drmGetDevices2(uint32_t flags, drmDevicePtr devices[], int max_devices) {
    int (*real_fn)(uint32_t, drmDevicePtr[], int) =
        (int (*)(uint32_t, drmDevicePtr[], int))dlsym(RTLD_NEXT, "drmGetDevices2");
    int count = real_fn ? real_fn(flags, devices, max_devices) : 0;
    if (count > 0) {
        return count;
    }
    if (!is_hyprland_process() && get_kgsl_fd() >= 0) {
        if (!devices) {
            return 1;
        }
        if (max_devices >= 1) {
            drmDevicePtr dev = alloc_kgsl_drm_device(1);
            if (!dev) return -ENOMEM;
            devices[0] = dev;
            return 1;
        }
        return 0;
    }
    return count;
}

int drmGetDevices(drmDevicePtr devices[], int max_devices) {
    return drmGetDevices2(0, devices, max_devices);
}

int drmDevicesEqual(drmDevicePtr a, drmDevicePtr b) {
    if (is_fake_kgsl_drm_device(a) && is_fake_kgsl_drm_device(b)) {
        return 1;
    }
    if (is_fake_kgsl_drm_device(a) || is_fake_kgsl_drm_device(b)) {
        return 0;
    }
    int (*real_fn)(drmDevicePtr, drmDevicePtr) =
        (int (*)(drmDevicePtr, drmDevicePtr))dlsym(RTLD_NEXT, "drmDevicesEqual");
    return real_fn ? real_fn(a, b) : 0;
}

int drmGetNodeTypeFromFd(int fd) {
    if (fd >= 0 && is_kgsl_or_null_fd(fd) && get_kgsl_fd() >= 0) {
        return is_hyprland_process() ? DRM_NODE_PRIMARY : DRM_NODE_RENDER;
    }
    int (*real_fn)(int) = (int (*)(int))dlsym(RTLD_NEXT, "drmGetNodeTypeFromFd");
    return real_fn ? real_fn(fd) : -1;
}

void drmFreeDevice(drmDevicePtr* device) {
    if (!device || !*device) {
        return;
    }
    if (is_fake_kgsl_drm_device(*device)) {
        drmDevicePtr dev = *device;
        if (dev->nodes) {
            for (int n = 0; n < DRM_NODE_MAX; ++n) {
                free(dev->nodes[n]);
            }
            free(dev->nodes);
        }
        free(dev);
        *device = NULL;
        return;
    }
    void (*real_fn)(drmDevicePtr*) =
        (void (*)(drmDevicePtr*))dlsym(RTLD_NEXT, "drmFreeDevice");
    if (real_fn) {
        real_fn(device);
    }
}

void drmFreeDevices(drmDevicePtr devices[], int count) {
    if (!devices || count <= 0) return;
    for (int i = 0; i < count; ++i) {
        drmFreeDevice(&devices[i]);
    }
}

char* drmGetDeviceNameFromFd2(int fd) {
    if (fd >= 0 && is_kgsl_or_null_fd(fd) && get_kgsl_fd() >= 0) {
        return strdup("/dev/kgsl-3d0");
    }
    char* (*real_fn)(int) = (char* (*)(int))dlsym(RTLD_NEXT, "drmGetDeviceNameFromFd2");
    return real_fn ? real_fn(fd) : NULL;
}

static int is_soft_dmabuf_image(const void* ptr) {
    if (!ptr) return 0;
    const KgslSoftDmabufImage* img = (const KgslSoftDmabufImage*)ptr;
    return img->magic == KGSL_DMABUF_IMG_MAGIC;
}

static void bind_slot(SlotBinding* table, GLuint id, KgslSoftDmabufImage* img) {
    if (id == 0) return;
    int free_idx = -1;
    for (int i = 0; i < MAX_TRACKED_SLOTS; ++i) {
        if (table[i].id == id) {
            table[i].img = img;
            return;
        }
        if (free_idx < 0 && table[i].id == 0) {
            free_idx = i;
        }
    }
    if (free_idx >= 0) {
        table[free_idx].id  = id;
        table[free_idx].img = img;
    }
}

static KgslSoftDmabufImage* lookup_slot(const SlotBinding* table, GLuint id) {
    if (id == 0) return NULL;
    for (int i = 0; i < MAX_TRACKED_SLOTS; ++i) {
        if (table[i].id == id) {
            return table[i].img;
        }
    }
    return NULL;
}

static void bind_fbo(GLuint fbo, KgslSoftDmabufImage* img) {
    if (fbo == 0) return;
    int free_idx = -1;
    for (int i = 0; i < MAX_TRACKED_SLOTS; ++i) {
        if (gFboBindings[i].fbo == fbo) {
            gFboBindings[i].img   = img;
            gFboBindings[i].dirty = (img != NULL);
            return;
        }
        if (free_idx < 0 && gFboBindings[i].fbo == 0) {
            free_idx = i;
        }
    }
    if (free_idx >= 0 && img != NULL) {
        gFboBindings[free_idx].fbo   = fbo;
        gFboBindings[free_idx].img   = img;
        gFboBindings[free_idx].dirty = 1;
    }
}

static FboBinding* lookup_fbo(GLuint fbo) {
    if (fbo == 0) return NULL;
    for (int i = 0; i < MAX_TRACKED_SLOTS; ++i) {
        if (gFboBindings[i].fbo == fbo) {
            return &gFboBindings[i];
        }
    }
    return NULL;
}

static void remove_image_refs(KgslSoftDmabufImage* img) {
    for (int i = 0; i < MAX_TRACKED_SLOTS; ++i) {
        if (gRboBindings[i].img == img) {
            gRboBindings[i].id  = 0;
            gRboBindings[i].img = NULL;
        }
        if (gTexBindings[i].img == img) {
            gTexBindings[i].id  = 0;
            gTexBindings[i].img = NULL;
        }
        if (gFboBindings[i].img == img) {
            gFboBindings[i].fbo   = 0;
            gFboBindings[i].img   = NULL;
            gFboBindings[i].dirty = 0;
        }
    }
}

static int needs_rb_swap(uint32_t fourcc) {
    // GL_RGBA reads [R, G, B, A] in memory order (DRM ABGR8888 / XBGR8888 on little-endian).
    // DRM ARGB8888 (`AR24`) and XRGB8888 (`XR24`) store [B, G, R, A/X] in memory order.
    return fourcc == DRM_FORMAT_XRGB8888 || fourcc == DRM_FORMAT_ARGB8888;
}

static void swizzle_rb_and_opaque_row(uint32_t* px, int count, int force_opaque) {
    int i = 0;
#if defined(__aarch64__)
    uint8_t* p8 = (uint8_t*)px;
    const uint8x16_t ff = vdupq_n_u8(0xFF);
    for (; i + 16 <= count; i += 16) {
        uint8x16x4_t rgba = vld4q_u8(p8 + (size_t)i * 4);
        uint8x16_t tmp = rgba.val[0];
        rgba.val[0] = rgba.val[2];
        rgba.val[2] = tmp;
        if (force_opaque) {
            rgba.val[3] = ff;
        }
        vst4q_u8(p8 + (size_t)i * 4, rgba);
    }
#endif
    for (; i < count; ++i) {
        uint32_t v = px[i];
        uint32_t r = v & 0x000000FFu;
        uint32_t b = (v >> 16) & 0x000000FFu;
        uint32_t g_a = v & 0xFF00FF00u;
        uint32_t out = g_a | (r << 16) | b;
        if (force_opaque) {
            out |= 0xFF000000u;
        }
        px[i] = out;
    }
}

static void sync_fbo_to_dmabuf(FboBinding* fb) {
    if (!fb || !fb->img || !fb->dirty || fb->img->fd < 0) {
        return;
    }
    KgslSoftDmabufImage* img = fb->img;
    if (img->width <= 0 || img->height <= 0 || img->pitch < img->width * 4) {
        return;
    }

    size_t map_len = (size_t)img->offset + (size_t)img->pitch * (size_t)img->height;
    if (!img->mapped_ptr || img->mapped_len < map_len) {
        if (img->mapped_ptr) {
            munmap(img->mapped_ptr, img->mapped_len);
            img->mapped_ptr = NULL;
            img->mapped_len = 0;
        }
        void* p = mmap(NULL, map_len, PROT_READ | PROT_WRITE, MAP_SHARED, img->fd, 0);
        if (p == MAP_FAILED) {
            return;
        }
        img->mapped_ptr = p;
        img->mapped_len = map_len;
    }

    struct dma_buf_sync sync_start = { .flags = DMA_BUF_SYNC_START | DMA_BUF_SYNC_WRITE };
    (void)ioctl(img->fd, DMA_BUF_IOCTL_SYNC, &sync_start);

    static void (*real_bind_fbo)(GLenum, GLuint) = NULL;
    static void (*real_pixel_store)(GLenum, GLint) = NULL;
    static void (*real_get_int)(GLenum, GLint*) = NULL;
    static void (*real_read_pixels)(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, void*) = NULL;
    if (!real_read_pixels) {
        real_bind_fbo = (void (*)(GLenum, GLuint))dlsym(RTLD_NEXT, "glBindFramebuffer");
        real_pixel_store = (void (*)(GLenum, GLint))dlsym(RTLD_NEXT, "glPixelStorei");
        real_get_int = (void (*)(GLenum, GLint*))dlsym(RTLD_NEXT, "glGetIntegerv");
        real_read_pixels = (void (*)(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, void*))dlsym(RTLD_NEXT, "glReadPixels");
    }

    if (real_bind_fbo && real_pixel_store && real_get_int && real_read_pixels) {
        GLint prev_read_fbo = 0;
        GLint prev_pack_align = 4;
        GLint prev_pack_row_len = 0;
        real_get_int(GL_READ_FRAMEBUFFER_BINDING, &prev_read_fbo);
        real_get_int(GL_PACK_ALIGNMENT, &prev_pack_align);
        real_get_int(GL_PACK_ROW_LENGTH, &prev_pack_row_len);

        real_bind_fbo(GL_READ_FRAMEBUFFER, fb->fbo);
        real_pixel_store(GL_PACK_ALIGNMENT, 4);

        uint8_t* dst = (uint8_t*)img->mapped_ptr + img->offset;
        if ((img->pitch % 4) == 0) {
            real_pixel_store(GL_PACK_ROW_LENGTH, img->pitch / 4);
            real_read_pixels(0, 0, img->width, img->height, GL_RGBA, GL_UNSIGNED_BYTE, dst);
        } else {
            real_pixel_store(GL_PACK_ROW_LENGTH, 0);
            for (int y = 0; y < img->height; ++y) {
                real_read_pixels(0, y, img->width, 1, GL_RGBA, GL_UNSIGNED_BYTE, dst + (size_t)y * (size_t)img->pitch);
            }
        }

        real_pixel_store(GL_PACK_ROW_LENGTH, prev_pack_row_len);
        real_pixel_store(GL_PACK_ALIGNMENT, prev_pack_align);
        real_bind_fbo(GL_READ_FRAMEBUFFER, (GLuint)prev_read_fbo);

        const int do_swap = needs_rb_swap(img->fourcc);
        const int opaque  = (img->fourcc == DRM_FORMAT_XRGB8888 || img->fourcc == DRM_FORMAT_XBGR8888);
        if (do_swap) {
            for (int y = 0; y < img->height; ++y) {
                swizzle_rb_and_opaque_row((uint32_t*)(dst + (size_t)y * (size_t)img->pitch), img->width, opaque);
            }
        }
    }

    struct dma_buf_sync sync_end = { .flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_WRITE };
    (void)ioctl(img->fd, DMA_BUF_IOCTL_SYNC, &sync_end);
    fb->dirty = 0;
}

char* drmGetRenderDeviceNameFromFd(int fd) {
    if (is_kgsl_or_null_fd(fd)) {
        return strdup(get_kgsl_fd() >= 0 ? "/dev/kgsl-3d0" : "/dev/null");
    }
    char* (*real_fn)(int) = (char* (*)(int))dlsym(RTLD_NEXT, "drmGetRenderDeviceNameFromFd");
    return real_fn ? real_fn(fd) : NULL;
}

struct gbm_device* gbm_create_device(int fd) {
    if (is_kgsl_or_null_fd(fd)) {
        return (struct gbm_device*)(void*)&kKgslDummyGbmToken;
    }
    struct gbm_device* (*real_fn)(int) =
        (struct gbm_device* (*)(int))dlsym(RTLD_NEXT, "gbm_create_device");
    return real_fn ? real_fn(fd) : NULL;
}

int gbm_device_get_fd(struct gbm_device* gbm) {
    if ((void*)gbm == (void*)&kKgslDummyGbmToken || gbm == NULL) {
        return -1;
    }
    int (*real_fn)(struct gbm_device*) =
        (int (*)(struct gbm_device*))dlsym(RTLD_NEXT, "gbm_device_get_fd");
    return real_fn ? real_fn(gbm) : -1;
}

void gbm_device_destroy(struct gbm_device* gbm) {
    if ((void*)gbm == (void*)&kKgslDummyGbmToken || gbm == NULL) {
        return;
    }
    void (*real_fn)(struct gbm_device*) =
        (void (*)(struct gbm_device*))dlsym(RTLD_NEXT, "gbm_device_destroy");
    if (real_fn) {
        real_fn(gbm);
    }
}

static EGLDisplay create_kgsl_surfaceless_display(void) {
    if (!gRealGetPlatformDisplayEXT) {
        __eglMustCastToProperFunctionPointerType (*real_gpa)(const char*) =
            (__eglMustCastToProperFunctionPointerType (*)(const char*))dlsym(RTLD_NEXT, "eglGetProcAddress");
        if (real_gpa) {
            gRealGetPlatformDisplayEXT = (PFNEGLGETPLATFORMDISPLAYEXTPROC)real_gpa("eglGetPlatformDisplayEXT");
        }
    }
    if (!gRealGetPlatformDisplayEXT) {
        return EGL_NO_DISPLAY;
    }

    const char* want_zink = getenv("ANDY_KGSL_ZINK");
    fprintf(stderr, "[kgsl_egl_shim] create_kgsl_surfaceless_display(ANDY_KGSL_ZINK=%s, GALLIUM_DRIVER=%s, VK_ICD=%s)\n",
            want_zink ? want_zink : "(null)",
            getenv("GALLIUM_DRIVER") ? getenv("GALLIUM_DRIVER") : "(null)",
            getenv("VK_ICD_FILENAMES") ? getenv("VK_ICD_FILENAMES") : "(null)");
    fflush(stderr);
    if (!want_zink || want_zink[0] != '0') {
        unsetenv("ANDY_KGSL_ZINK");
        const char* prev_sw = getenv("LIBGL_ALWAYS_SOFTWARE");
        const char* prev_ovr = getenv("MESA_LOADER_DRIVER_OVERRIDE");
        char saved_sw[64] = {0};
        char saved_ovr[64] = {0};
        int had_sw = 0;
        int had_ovr = 0;
        if (prev_sw && prev_sw[0] != '\0') {
            snprintf(saved_sw, sizeof(saved_sw), "%s", prev_sw);
            had_sw = 1;
        }
        if (prev_ovr && prev_ovr[0] != '\0') {
            snprintf(saved_ovr, sizeof(saved_ovr), "%s", prev_ovr);
            had_ovr = 1;
        }
        // Prevent VkLayer_MESA_device_select from connecting back to Hyprland's own WAYLAND_DISPLAY
        // (wayland-1) during eglInitialize(), which otherwise deadlocks the compositor main thread.
        setenv("NODEVICE_SELECT", "1", 1);
        setenv("VK_LOADER_LAYERS_DISABLE", "~implicit~", 1);
        unsetenv("LIBGL_ALWAYS_SOFTWARE");
        unsetenv("MESA_LOADER_DRIVER_OVERRIDE");
        setenv("GALLIUM_DRIVER", "zink", 1);
        EGLDisplay dpy = gRealGetPlatformDisplayEXT(
            EGL_PLATFORM_SURFACELESS_MESA,
            (void*)EGL_DEFAULT_DISPLAY,
            NULL
        );
        EGLint maj = 0;
        EGLint min = 0;
        if (dpy != EGL_NO_DISPLAY && eglInitialize(dpy, &maj, &min)) {
            gUsingSoftDmabuf = 0;
            // Restore DRM-less Wayland Zink+Kopper client env (LIBGL_ALWAYS_SOFTWARE=1 +
            // MESA_LOADER_DRIVER_OVERRIDE=zink, with GALLIUM_DRIVER unset) for child apps.
            unsetenv("GALLIUM_DRIVER");
            if (had_sw) {
                setenv("LIBGL_ALWAYS_SOFTWARE", saved_sw, 1);
            }
            if (had_ovr) {
                setenv("MESA_LOADER_DRIVER_OVERRIDE", saved_ovr, 1);
            }
            fprintf(stderr, "[kgsl_egl_shim] initialized hardware Zink+Turnip EGL %d.%d (gUsingSoftDmabuf=0, client_kopper=%s)\n",
                    maj, min, getenv("MESA_LOADER_DRIVER_OVERRIDE") ? getenv("MESA_LOADER_DRIVER_OVERRIDE") : "(default)");
            fflush(stderr);
            return dpy;
        }
        unsetenv("GALLIUM_DRIVER");
        if (had_sw) setenv("LIBGL_ALWAYS_SOFTWARE", saved_sw, 1);
        if (had_ovr) setenv("MESA_LOADER_DRIVER_OVERRIDE", saved_ovr, 1);
        fprintf(stderr, "[kgsl_egl_shim] Zink EGL init failed (dpy=%p err=0x%x), falling back to llvmpipe\n", dpy, (unsigned)eglGetError());
        fflush(stderr);
        if (dpy != EGL_NO_DISPLAY) {
            eglTerminate(dpy);
        }
    }

    gUsingSoftDmabuf = 1;
    setenv("LP_NUM_THREADS", "4", 0);
    const char* fallback_drv = getenv("GALLIUM_DRIVER");
    if (!fallback_drv || fallback_drv[0] == '\0' || strcmp(fallback_drv, "zink") == 0) {
        setenv("GALLIUM_DRIVER", "llvmpipe", 1);
    }
    return gRealGetPlatformDisplayEXT(
        EGL_PLATFORM_SURFACELESS_MESA,
        (void*)EGL_DEFAULT_DISPLAY,
        NULL
    );
}

static EGLDisplay EGLAPIENTRY andy_eglGetPlatformDisplayEXT(
    EGLenum platform,
    void* native_display,
    const EGLint* attrib_list
) {
    if (platform == EGL_PLATFORM_GBM_KHR && native_display == (void*)&kKgslDummyGbmToken) {
        return create_kgsl_surfaceless_display();
    }
    if (!gRealGetPlatformDisplayEXT) {
        __eglMustCastToProperFunctionPointerType (*real_gpa)(const char*) =
            (__eglMustCastToProperFunctionPointerType (*)(const char*))dlsym(RTLD_NEXT, "eglGetProcAddress");
        if (real_gpa) {
            gRealGetPlatformDisplayEXT = (PFNEGLGETPLATFORMDISPLAYEXTPROC)real_gpa("eglGetPlatformDisplayEXT");
        }
    }
    return gRealGetPlatformDisplayEXT
        ? gRealGetPlatformDisplayEXT(platform, native_display, attrib_list)
        : EGL_NO_DISPLAY;
}

EGLDisplay EGLAPIENTRY eglGetPlatformDisplay(
    EGLenum platform,
    void* native_display,
    const EGLAttrib* attrib_list
) {
    if (platform == EGL_PLATFORM_GBM_KHR && native_display == (void*)&kKgslDummyGbmToken) {
        return create_kgsl_surfaceless_display();
    }
    EGLDisplay (*real_fn)(EGLenum, void*, const EGLAttrib*) =
        (EGLDisplay (*)(EGLenum, void*, const EGLAttrib*))dlsym(RTLD_NEXT, "eglGetPlatformDisplay");
    return real_fn ? real_fn(platform, native_display, attrib_list) : EGL_NO_DISPLAY;
}

const char* EGLAPIENTRY eglQueryString(EGLDisplay dpy, EGLint name) {
    const char* (*real_fn)(EGLDisplay, EGLint) =
        (const char* (*)(EGLDisplay, EGLint))dlsym(RTLD_NEXT, "eglQueryString");
    const char* base = real_fn ? real_fn(dpy, name) : NULL;
    if (name == EGL_EXTENSIONS && dpy != EGL_NO_DISPLAY && base && gUsingSoftDmabuf) {
        if (!strstr(base, "EGL_EXT_image_dma_buf_import")) {
            size_t len = strlen(base);
            const char* extra = " EGL_KHR_image_base EGL_EXT_image_dma_buf_import EGL_EXT_image_dma_buf_import_modifiers";
            if (len + strlen(extra) + 1 < sizeof(gExtStringBuf)) {
                memcpy(gExtStringBuf, base, len);
                memcpy(gExtStringBuf + len, extra, strlen(extra) + 1);
                return gExtStringBuf;
            }
        }
    }
    return base;
}

static EGLBoolean EGLAPIENTRY andy_eglQueryDmaBufFormatsEXT(
    EGLDisplay dpy,
    EGLint max_formats,
    EGLint* formats,
    EGLint* num_formats
) {
    (void)dpy;
    static const EGLint kFormatsHw[5] = {
        (EGLint)DRM_FORMAT_XRGB8888,
        (EGLint)DRM_FORMAT_ARGB8888,
        (EGLint)DRM_FORMAT_XBGR8888,
        (EGLint)DRM_FORMAT_ABGR8888,
        (EGLint)DRM_FORMAT_ABGR16161616F,
    };
    const EGLint total = gUsingSoftDmabuf ? 4 : 5;
    if (!num_formats) return EGL_FALSE;
    if (max_formats == 0 || !formats) {
        *num_formats = total;
        return EGL_TRUE;
    }
    EGLint n = max_formats < total ? max_formats : total;
    for (EGLint i = 0; i < n; ++i) {
        formats[i] = kFormatsHw[i];
    }
    *num_formats = n;
    return EGL_TRUE;
}

static EGLBoolean EGLAPIENTRY andy_eglQueryDmaBufModifiersEXT(
    EGLDisplay dpy,
    EGLint format,
    EGLint max_modifiers,
    EGLuint64KHR* modifiers,
    EGLBoolean* external_only,
    EGLint* num_modifiers
) {
    (void)dpy;
    (void)format;
    if (!num_modifiers) return EGL_FALSE;
    if (max_modifiers == 0 || !modifiers) {
        *num_modifiers = 1;
        return EGL_TRUE;
    }
    modifiers[0] = DRM_FORMAT_MOD_LINEAR;
    if (external_only) {
        external_only[0] = EGL_FALSE;
    }
    *num_modifiers = 1;
    return EGL_TRUE;
}

static EGLImageKHR EGLAPIENTRY andy_eglCreateImageKHR(
    EGLDisplay dpy,
    EGLContext ctx,
    EGLenum target,
    EGLClientBuffer buffer,
    const EGLint* attrib_list
) {
    if (gRealCreateImageKHR) {
        EGLImageKHR native_img = gRealCreateImageKHR(dpy, ctx, target, buffer, attrib_list);
        if (native_img != EGL_NO_IMAGE_KHR) {
            static int logged_native = 0;
            if (!logged_native) {
                logged_native = 1;
                fprintf(stderr, "[kgsl_egl_shim] native eglCreateImageKHR succeeded (target=0x%x)\n", (unsigned)target);
                fflush(stderr);
            }
            return native_img;
        }
        static int logged_fail = 0;
        if (!logged_fail) {
            logged_fail = 1;
            fprintf(stderr, "[kgsl_egl_shim] native eglCreateImageKHR FAILED (target=0x%x err=0x%x), falling back to soft dmabuf\n", (unsigned)target, (unsigned)eglGetError());
            fflush(stderr);
        }
    }
    if (target == EGL_LINUX_DMA_BUF_EXT && attrib_list) {
        int      width  = 0;
        int      height = 0;
        uint32_t fourcc = 0;
        int      fd     = -1;
        int      offset = 0;
        int      pitch  = 0;
        for (int i = 0; attrib_list[i] != EGL_NONE; i += 2) {
            EGLint k = attrib_list[i];
            EGLint v = attrib_list[i + 1];
            switch (k) {
                case EGL_WIDTH:                      width  = (int)v; break;
                case EGL_HEIGHT:                     height = (int)v; break;
                case EGL_LINUX_DRM_FOURCC_EXT:       fourcc = (uint32_t)v; break;
                case EGL_DMA_BUF_PLANE0_FD_EXT:      fd     = (int)v; break;
                case EGL_DMA_BUF_PLANE0_OFFSET_EXT:  offset = (int)v; break;
                case EGL_DMA_BUF_PLANE0_PITCH_EXT:   pitch  = (int)v; break;
                default: break;
            }
        }
        if (width > 0 && height > 0 && fd >= 0 && pitch >= width * 4) {
            int dup_fd = dup(fd);
            if (dup_fd >= 0) {
                KgslSoftDmabufImage* img = (KgslSoftDmabufImage*)calloc(1, sizeof(KgslSoftDmabufImage));
                if (img) {
                    img->magic  = KGSL_DMABUF_IMG_MAGIC;
                    img->fd     = dup_fd;
                    img->width  = width;
                    img->height = height;
                    img->fourcc = fourcc;
                    img->offset = offset;
                    img->pitch  = pitch;
                    return (EGLImageKHR)img;
                }
                close(dup_fd);
            }
        }
        return EGL_NO_IMAGE_KHR;
    }
    return gRealCreateImageKHR ? gRealCreateImageKHR(dpy, ctx, target, buffer, attrib_list) : EGL_NO_IMAGE_KHR;
}

static EGLBoolean EGLAPIENTRY andy_eglDestroyImageKHR(EGLDisplay dpy, EGLImageKHR image) {
    if (is_soft_dmabuf_image(image)) {
        KgslSoftDmabufImage* img = (KgslSoftDmabufImage*)image;
        remove_image_refs(img);
        img->magic = 0;
        if (img->mapped_ptr) {
            munmap(img->mapped_ptr, img->mapped_len);
            img->mapped_ptr = NULL;
            img->mapped_len = 0;
        }
        if (img->fd >= 0) {
            close(img->fd);
        }
        free(img);
        return EGL_TRUE;
    }
    return gRealDestroyImageKHR ? gRealDestroyImageKHR(dpy, image) : EGL_FALSE;
}

static void GL_APIENTRY andy_glEGLImageTargetRenderbufferStorageOES(GLenum target, GLeglImageOES image) {
    if (is_soft_dmabuf_image(image)) {
        KgslSoftDmabufImage* img = (KgslSoftDmabufImage*)image;
        void (*real_get_int)(GLenum, GLint*) =
            (void (*)(GLenum, GLint*))dlsym(RTLD_NEXT, "glGetIntegerv");
        void (*real_rbo_storage)(GLenum, GLenum, GLsizei, GLsizei) =
            (void (*)(GLenum, GLenum, GLsizei, GLsizei))dlsym(RTLD_NEXT, "glRenderbufferStorage");
        GLint rbo = 0;
        if (real_get_int) {
            real_get_int(GL_RENDERBUFFER_BINDING, &rbo);
        }
        if (real_rbo_storage) {
            real_rbo_storage(target, GL_RGBA8, img->width, img->height);
        }
        bind_slot(gRboBindings, (GLuint)rbo, img);
        return;
    }
    if (gRealTargetRbo) {
        gRealTargetRbo(target, image);
    }
}

static void GL_APIENTRY andy_glEGLImageTargetTexture2DOES(GLenum target, GLeglImageOES image) {
    if (is_soft_dmabuf_image(image)) {
        KgslSoftDmabufImage* img = (KgslSoftDmabufImage*)image;
        void (*real_get_int)(GLenum, GLint*) =
            (void (*)(GLenum, GLint*))dlsym(RTLD_NEXT, "glGetIntegerv");
        void (*real_tex_img)(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, const void*) =
            (void (*)(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, const void*))dlsym(RTLD_NEXT, "glTexImage2D");
        GLint tex = 0;
        if (real_get_int) {
            real_get_int(GL_TEXTURE_BINDING_2D, &tex);
        }
        bind_slot(gTexBindings, (GLuint)tex, img);

        size_t map_len = (size_t)img->offset + (size_t)img->pitch * (size_t)img->height;
        void*  map_ptr = mmap(NULL, map_len, PROT_READ, MAP_SHARED, img->fd, 0);
        if (map_ptr != MAP_FAILED && real_tex_img) {
            struct dma_buf_sync sync_s = { .flags = DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ };
            (void)ioctl(img->fd, DMA_BUF_IOCTL_SYNC, &sync_s);
            size_t tight_bytes = (size_t)img->width * (size_t)img->height * 4u;
            uint8_t* tmp = (uint8_t*)malloc(tight_bytes);
            if (tmp) {
                const uint8_t* src = (const uint8_t*)map_ptr + img->offset;
                const int do_swap = needs_rb_swap(img->fourcc);
                const int opaque  = (img->fourcc == DRM_FORMAT_XRGB8888 || img->fourcc == DRM_FORMAT_XBGR8888);
                for (int y = 0; y < img->height; ++y) {
                    uint8_t* dst_row = tmp + (size_t)y * (size_t)img->width * 4u;
                    memcpy(dst_row, src + (size_t)y * (size_t)img->pitch, (size_t)img->width * 4u);
                    if (do_swap) {
                        swizzle_rb_and_opaque_row((uint32_t*)dst_row, img->width, opaque);
                    }
                }
                real_tex_img(target, 0, GL_RGBA, img->width, img->height, 0, GL_RGBA, GL_UNSIGNED_BYTE, tmp);
                free(tmp);
            }
            struct dma_buf_sync sync_e = { .flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ };
            (void)ioctl(img->fd, DMA_BUF_IOCTL_SYNC, &sync_e);
            munmap(map_ptr, map_len);
        } else if (real_tex_img) {
            real_tex_img(target, 0, GL_RGBA, img->width, img->height, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);
        }
        return;
    }
    if (gRealTargetTex) {
        gRealTargetTex(target, image);
    }
}

void GL_APIENTRY glFramebufferRenderbuffer(
    GLenum target,
    GLenum attachment,
    GLenum renderbuffertarget,
    GLuint renderbuffer
) {
    static void (*real_fn)(GLenum, GLenum, GLenum, GLuint) = NULL;
    if (!real_fn) {
        real_fn = (void (*)(GLenum, GLenum, GLenum, GLuint))dlsym(RTLD_NEXT, "glFramebufferRenderbuffer");
    }
    if (real_fn) {
        real_fn(target, attachment, renderbuffertarget, renderbuffer);
    }
    if (is_hyprland_process() && gUsingSoftDmabuf && attachment == GL_COLOR_ATTACHMENT0 && gCurrentDrawFbo != 0) {
        bind_fbo(gCurrentDrawFbo, lookup_slot(gRboBindings, renderbuffer));
    }
}

void GL_APIENTRY glFramebufferTexture2D(
    GLenum target,
    GLenum attachment,
    GLenum textarget,
    GLuint texture,
    GLint level
) {
    static void (*real_fn)(GLenum, GLenum, GLenum, GLuint, GLint) = NULL;
    if (!real_fn) {
        real_fn = (void (*)(GLenum, GLenum, GLenum, GLuint, GLint))dlsym(RTLD_NEXT, "glFramebufferTexture2D");
    }
    if (real_fn) {
        real_fn(target, attachment, textarget, texture, level);
    }
    if (is_hyprland_process() && gUsingSoftDmabuf && attachment == GL_COLOR_ATTACHMENT0 && gCurrentDrawFbo != 0) {
        bind_fbo(gCurrentDrawFbo, lookup_slot(gTexBindings, texture));
    }
}

void GL_APIENTRY glBindFramebuffer(GLenum target, GLuint framebuffer) {
    if (is_hyprland_process() && gUsingSoftDmabuf && (target == GL_FRAMEBUFFER || target == GL_DRAW_FRAMEBUFFER)) {
        if (gCurrentDrawFbo != 0 && gCurrentDrawFbo != framebuffer) {
            sync_fbo_to_dmabuf(lookup_fbo(gCurrentDrawFbo));
        }
        gCurrentDrawFbo = framebuffer;
        FboBinding* next_fb = lookup_fbo(framebuffer);
        if (next_fb) {
            next_fb->dirty = 1;
        }
    }
    static void (*real_fn)(GLenum, GLuint) = NULL;
    if (!real_fn) {
        real_fn = (void (*)(GLenum, GLuint))dlsym(RTLD_NEXT, "glBindFramebuffer");
    }
    if (real_fn) {
        real_fn(target, framebuffer);
    }
}

void GL_APIENTRY glFlush(void) {
    static void (*real_fn)(void) = NULL;
    if (!real_fn) {
        real_fn = (void (*)(void))dlsym(RTLD_NEXT, "glFlush");
    }
    if (real_fn) {
        real_fn();
    }
    if (!is_hyprland_process()) {
        return;
    }
    if (gUsingSoftDmabuf) {
        if (gCurrentDrawFbo != 0) {
            sync_fbo_to_dmabuf(lookup_fbo(gCurrentDrawFbo));
        }
    } else {
        // Hardware Turnip+Zink in Hyprland renders directly into /dev/dma_heap/system DMA-BUF FBOs.
        // Ensure GPU writes retire before wl_surface.commit hands the DMA-BUF to AndySurface.
        static void (*real_finish)(void) = NULL;
        if (!real_finish) {
            real_finish = (void (*)(void))dlsym(RTLD_NEXT, "glFinish");
        }
        if (real_finish) {
            real_finish();
        }
    }
}

void GL_APIENTRY glFinish(void) {
    static void (*real_fn)(void) = NULL;
    if (!real_fn) {
        real_fn = (void (*)(void))dlsym(RTLD_NEXT, "glFinish");
    }
    if (real_fn) {
        real_fn();
    }
    if (is_hyprland_process() && gUsingSoftDmabuf && gCurrentDrawFbo != 0) {
        sync_fbo_to_dmabuf(lookup_fbo(gCurrentDrawFbo));
    }
}

__eglMustCastToProperFunctionPointerType eglGetProcAddress(const char* procname) {
    static __eglMustCastToProperFunctionPointerType (*real_gpa)(const char*) = NULL;
    if (!real_gpa) {
        real_gpa = (__eglMustCastToProperFunctionPointerType (*)(const char*))dlsym(RTLD_NEXT, "eglGetProcAddress");
    }
    if (!real_gpa || !procname) {
        return NULL;
    }
    __eglMustCastToProperFunctionPointerType fn = real_gpa(procname);
    if (!is_hyprland_process()) {
        return fn;
    }
    if (strcmp(procname, "eglGetPlatformDisplayEXT") == 0) {
        if (fn) gRealGetPlatformDisplayEXT = (PFNEGLGETPLATFORMDISPLAYEXTPROC)fn;
        return (__eglMustCastToProperFunctionPointerType)andy_eglGetPlatformDisplayEXT;
    }
    if (strcmp(procname, "eglGetPlatformDisplay") == 0) {
        return (__eglMustCastToProperFunctionPointerType)eglGetPlatformDisplay;
    }
    if (strcmp(procname, "eglQueryString") == 0) {
        return (__eglMustCastToProperFunctionPointerType)eglQueryString;
    }
    if (strcmp(procname, "eglCreateImageKHR") == 0) {
        if (fn) gRealCreateImageKHR = (PFNEGLCREATEIMAGEKHRPROC)fn;
        return (__eglMustCastToProperFunctionPointerType)andy_eglCreateImageKHR;
    }
    if (strcmp(procname, "eglDestroyImageKHR") == 0) {
        if (fn) gRealDestroyImageKHR = (PFNEGLDESTROYIMAGEKHRPROC)fn;
        return (__eglMustCastToProperFunctionPointerType)andy_eglDestroyImageKHR;
    }
    if (strcmp(procname, "eglQueryDmaBufFormatsEXT") == 0) {
        return (__eglMustCastToProperFunctionPointerType)andy_eglQueryDmaBufFormatsEXT;
    }
    if (strcmp(procname, "eglQueryDmaBufModifiersEXT") == 0) {
        return (__eglMustCastToProperFunctionPointerType)andy_eglQueryDmaBufModifiersEXT;
    }
    if (strcmp(procname, "glEGLImageTargetRenderbufferStorageOES") == 0) {
        if (fn) gRealTargetRbo = (PFNGLEGLIMAGETARGETRENDERBUFFERSTORAGEOESPROC)fn;
        return (__eglMustCastToProperFunctionPointerType)andy_glEGLImageTargetRenderbufferStorageOES;
    }
    if (strcmp(procname, "glEGLImageTargetTexture2DOES") == 0) {
        if (fn) gRealTargetTex = (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)fn;
        return (__eglMustCastToProperFunctionPointerType)andy_glEGLImageTargetTexture2DOES;
    }
    if (strcmp(procname, "glFlush") == 0) {
        return (__eglMustCastToProperFunctionPointerType)glFlush;
    }
    if (strcmp(procname, "glFinish") == 0) {
        return (__eglMustCastToProperFunctionPointerType)glFinish;
    }
    return fn;
}

// ============================================================================
// 1. Qualcomm Android 12/13 5.10/5.15 msm_kgsl.ko Virtual-BO (VBO) Oops Guard
// 2. Multi-Window Single-VkDevice Multiplexer & Deferred Swapchain Retirement
// ============================================================================
// On Qualcomm GKI <= 5.15 (`msm_kgsl.ko`), `KGSL_MEMFLAGS_VBO` (1ULL << 34) +
// `IOCTL_KGSL_GPUMEM_BIND_RANGES` (0xc0200956) probed by Mesa 26+ Turnip for
// `has_sparse` / `has_lazy_bos` triggers an in-kernel Oops (`make_task_dead`
// SIGKILL) inside subsequent `IOCTL_KGSL_GPU_COMMAND` when lazy VSC/PVMEM VBOs
// bind or grow. Returning `ENOTTY` on VBO probes for kernels <= 5.15 instructs
// Turnip (`kgsl_is_virtual_bo_supported() -> false`) to use standard physical
// `IOCTL_KGSL_GPUMEM_ALLOC_ID` BOs with 100% hardware Adreno Vulkan 1.4 speed
// and zero kernel Oopses in both compositors (`Hyprland`) and clients.

#define ANDY_KGSL_MEMFLAGS_VBO                      (1ULL << 34)
#define ANDY_IOCTL_KGSL_DEVICE_WAITTIMESTAMP_CTXTID 0x400c0907UL
#define ANDY_IOCTL_KGSL_DRAWCTXT_CREATE             0xc0080913UL
#define ANDY_IOCTL_KGSL_DRAWCTXT_DESTROY            0x40040914UL
#define ANDY_IOCTL_KGSL_GPUMEM_FREE_ID              0xc0080935UL
#define ANDY_IOCTL_KGSL_GPUOBJ_ALLOC                0xc0300945UL
#define ANDY_IOCTL_KGSL_GPUOBJ_FREE                 0x40200946UL
#define ANDY_IOCTL_KGSL_GPU_COMMAND                 0xc040094aUL
#define ANDY_IOCTL_KGSL_GPUMEM_BIND_RANGES          0xc0200956UL

typedef struct {
    uint64_t     size;
    uint64_t     flags;
    uint64_t     va_len;
    uint64_t     mmapsize;
    unsigned int id;
    unsigned int metadata_len;
    uint64_t     metadata;
} AndyKgslGpuObjAlloc;

typedef struct {
    unsigned int context_id;
    unsigned int timestamp;
    unsigned int timeout;
} AndyKgslWaitTimestampCtxtId;

#define ANDY_DEFERRED_KGSL_FREE_RING 2048
#define ANDY_MAX_TRACKED_KGSL_CTXS   64

typedef struct {
    unsigned int context_id;
    unsigned int timestamp;
} AndyKgslCtxTs;

typedef struct {
    int           active;
    int           fd;
    unsigned long req;
    unsigned int  num_ctxs;
    AndyKgslCtxTs ctxs[16];
    uint64_t      freed_ns;
    uint8_t       raw[32];
} AndyDeferredKgslFree;

static pthread_mutex_t      gKgslFreeMutex   = PTHREAD_MUTEX_INITIALIZER;
static pthread_mutex_t      gKgslSubmitMutex = PTHREAD_MUTEX_INITIALIZER;
static AndyKgslCtxTs        gActiveKgslCtxs[ANDY_MAX_TRACKED_KGSL_CTXS];
static AndyDeferredKgslFree gDeferredKgslFrees[ANDY_DEFERRED_KGSL_FREE_RING];
static volatile int         gDeferredFreeCount = 0;
static __thread int          tLastKgslFd     = -1;
static __thread unsigned int tLastKgslCtxId  = 0;
static __thread unsigned int tLastKgslTs     = 0;

#define ANDY_QUARANTINED_CTXT_RING 64
static unsigned int gQuarantinedCtxIds[ANDY_QUARANTINED_CTXT_RING];
static int          gQuarantinedCtxFds[ANDY_QUARANTINED_CTXT_RING];
static int          gQuarantinedCtxHead = 0;

static int kgsl_debug_enabled(void) {
    static int cached = -1;
    if (cached < 0) {
        const char* env = getenv("ANDY_KGSL_DEBUG");
        cached = (env && env[0] == '1') ? 1 : 0;
    }
    return cached;
}

static int kgsl_defer_free_enabled(void) {
    static int cached = -1;
    if (cached < 0) {
        const char* env = getenv("ANDY_KGSL_DEFER_FREE");
        cached = (env && env[0] == '1') ? 1 : 0;
    }
    return cached;
}

static int kgsl_ctx_quarantine_disabled(void) {
    static int cached = -1;
    if (cached < 0) {
        const char* env = getenv("ANDY_NO_CTX_QUARANTINE");
        cached = (env && env[0] == '1') ? 1 : 0;
    }
    return cached;
}

static void kgsl_invalidate_closed_fd(int fd) {
    if (fd < 0) return;
    if (tLastKgslFd == fd) {
        tLastKgslFd    = -1;
        tLastKgslCtxId = 0;
        tLastKgslTs    = 0;
    }
    // Fast-path check without locking: only lock if fd could be in the quarantine ring.
    int found = 0;
    for (int i = 0; i < ANDY_QUARANTINED_CTXT_RING; ++i) {
        if (__atomic_load_n(&gQuarantinedCtxFds[i], __ATOMIC_RELAXED) == fd) {
            found = 1;
            break;
        }
    }
    if (!found) return;
    pthread_mutex_lock(&gKgslSubmitMutex);
    for (int i = 0; i < ANDY_QUARANTINED_CTXT_RING; ++i) {
        if (gQuarantinedCtxFds[i] == fd) {
            gQuarantinedCtxIds[i] = 0;
            gQuarantinedCtxFds[i] = -1;
        }
    }
    pthread_mutex_unlock(&gKgslSubmitMutex);
}

static void record_kgsl_ctx_ts_locked(unsigned int ctx_id, unsigned int ts) {
    if (ctx_id == 0 || ts == 0) return;
    int empty = -1;
    for (int i = 0; i < ANDY_MAX_TRACKED_KGSL_CTXS; ++i) {
        if (gActiveKgslCtxs[i].context_id == ctx_id) {
            gActiveKgslCtxs[i].timestamp = ts;
            return;
        }
        if (empty < 0 && gActiveKgslCtxs[i].context_id == 0) {
            empty = i;
        }
    }
    if (empty >= 0) {
        gActiveKgslCtxs[empty].context_id = ctx_id;
        gActiveKgslCtxs[empty].timestamp  = ts;
    }
}

static unsigned int snapshot_kgsl_ctx_ts_locked(AndyKgslCtxTs out[16]) {
    unsigned int n = 0;
    for (int i = 0; i < ANDY_MAX_TRACKED_KGSL_CTXS && n < 16; ++i) {
        if (gActiveKgslCtxs[i].context_id != 0 && gActiveKgslCtxs[i].timestamp != 0) {
            out[n++] = gActiveKgslCtxs[i];
        }
    }
    return n;
}

static uint64_t kgsl_monotonic_ns(void) {
    struct timespec ts = {0, 0};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void wait_and_free_kgsl_item(
    int (*real_ioctl)(int, unsigned long, void*),
    AndyDeferredKgslFree* item
) {
    for (unsigned int c = 0; c < item->num_ctxs; ++c) {
        if (item->ctxs[c].context_id != 0 && item->ctxs[c].timestamp != 0) {
            AndyKgslWaitTimestampCtxtId wait_req;
            wait_req.context_id = item->ctxs[c].context_id;
            wait_req.timestamp  = item->ctxs[c].timestamp;
            wait_req.timeout    = 200;
            (void)real_ioctl(item->fd, ANDY_IOCTL_KGSL_DEVICE_WAITTIMESTAMP_CTXTID, &wait_req);
        }
    }
    pthread_mutex_lock(&gKgslSubmitMutex);
    (void)real_ioctl(item->fd, item->req, item->raw);
    pthread_mutex_unlock(&gKgslSubmitMutex);
}

static void drain_deferred_kgsl_frees(
    int (*real_ioctl)(int, unsigned long, void*),
    int          force_all,
    unsigned int filter_ctx
) {
    if (!real_ioctl) {
        return;
    }
    if (!force_all && __atomic_load_n(&gDeferredFreeCount, __ATOMIC_RELAXED) <= 0) {
        return;
    }
    (void)filter_ctx;
    const uint64_t now_ns = force_all ? UINT64_MAX : kgsl_monotonic_ns();
    for (;;) {
        AndyDeferredKgslFree item;
        int found = 0;
        pthread_mutex_lock(&gKgslFreeMutex);
        for (int i = 0; i < ANDY_DEFERRED_KGSL_FREE_RING; ++i) {
            if (!gDeferredKgslFrees[i].active) {
                continue;
            }
            uint64_t age_ns = (now_ns >= gDeferredKgslFrees[i].freed_ns)
                ? (now_ns - gDeferredKgslFrees[i].freed_ns)
                : 0;
            if (force_all || age_ns >= 1500000000ULL) {
                item = gDeferredKgslFrees[i];
                gDeferredKgslFrees[i].active = 0;
                __atomic_sub_fetch(&gDeferredFreeCount, 1, __ATOMIC_RELAXED);
                found = 1;
                break;
            }
        }
        pthread_mutex_unlock(&gKgslFreeMutex);
        if (!found) {
            break;
        }
        wait_and_free_kgsl_item(real_ioctl, &item);
    }
}

static pthread_once_t gRealDlsymOnce = PTHREAD_ONCE_INIT;
static void* (*gRealLibcDlsym)(void*, const char*) = NULL;

static void init_real_dlsym_once(void) {
    gRealLibcDlsym = (void* (*)(void*, const char*))dlvsym(RTLD_NEXT, "dlsym", "GLIBC_2.34");
    if (!gRealLibcDlsym) {
        gRealLibcDlsym = (void* (*)(void*, const char*))dlvsym(RTLD_NEXT, "dlsym", "GLIBC_2.17");
    }
}

static void init_real_dlsym(void) {
    pthread_once(&gRealDlsymOnce, init_real_dlsym_once);
}

static int should_block_kgsl_vbo(void) {
    static int cached = -1;
    if (cached >= 0) {
        return cached;
    }
    const char* allow = getenv("ANDY_KGSL_ALLOW_VBO");
    if (allow && allow[0] == '1') {
        cached = 0;
        return 0;
    }
    // Always block KGSL lazy Virtual-BOs (VBO / BIND_RANGES) by default on `/dev/kgsl-3d0`
    // regardless of `uname()`, because container UTS namespaces may report synthetic 6.x
    // releases while running on a physical Qualcomm Android GKI 5.10/5.15 `msm_kgsl.ko` kernel.
    cached = 1;
    return 1;
}

int ioctl(int fd, unsigned long request, ...) {
    static int (*real_ioctl)(int, unsigned long, void*) = NULL;
    if (!real_ioctl) {
        init_real_dlsym();
        if (gRealLibcDlsym) {
            real_ioctl = (int (*)(int, unsigned long, void*))gRealLibcDlsym(RTLD_NEXT, "ioctl");
        }
    }
    va_list ap;
    va_start(ap, request);
    void* arg = va_arg(ap, void*);
    va_end(ap);

    if (fd >= 0 && should_block_kgsl_vbo()) {
        if (request == ANDY_IOCTL_KGSL_GPUMEM_BIND_RANGES) {
            errno = ENOTTY;
            return -1;
        }
        if (request == ANDY_IOCTL_KGSL_GPUOBJ_ALLOC && arg != NULL) {
            const AndyKgslGpuObjAlloc* req = (const AndyKgslGpuObjAlloc*)arg;
            if ((req->flags & ANDY_KGSL_MEMFLAGS_VBO) != 0) {
                errno = ENOTTY;
                return -1;
            }
        }
    }

    if (!real_ioctl) {
        return -1;
    }

    int kgsl_dbg_this = 0;
    if (fd >= 0 && ((request >> 8) & 0xff) == 0x09 && kgsl_debug_enabled()) {
        kgsl_dbg_this = 1;
        fprintf(stderr, "[kgsl-ioctl] ENTER req=0x%lx\n", request);
        fflush(stderr);
    }

    if (fd >= 0 && request == ANDY_IOCTL_KGSL_GPU_COMMAND && arg != NULL) {
        if (kgsl_dbg_this) {
            const uint32_t* w = (const uint32_t*)arg;
            uint64_t fl = ((uint64_t)w[1] << 32) | w[0];
            fprintf(stderr, "[kgsl-cmd] fl=0x%llx ncmd=%u nobj=%u nsync=%u ctx=%u ts=%u\n",
                    (unsigned long long)fl, w[5], w[9], w[13], w[14], w[15]);
            fflush(stderr);
        }
        pthread_mutex_lock(&gKgslSubmitMutex);
        int rc = real_ioctl(fd, request, arg);
        if (kgsl_dbg_this) {
            fprintf(stderr, "[kgsl-cmd] DONE rc=%d errno=%d\n", rc, rc < 0 ? errno : 0);
            fflush(stderr);
        }
        if (rc == 0) {
            const uint32_t* words = (const uint32_t*)arg;
            uint32_t ctx_id = words[14]; // offset 56: context_id
            uint32_t ts     = words[15]; // offset 60: timestamp
            if (ctx_id != 0 && ts != 0) {
                tLastKgslFd    = fd;
                tLastKgslCtxId = ctx_id;
                tLastKgslTs    = ts;
            }
            if (kgsl_defer_free_enabled()) {
                pthread_mutex_lock(&gKgslFreeMutex);
                record_kgsl_ctx_ts_locked(ctx_id, ts);
                pthread_mutex_unlock(&gKgslFreeMutex);
            }
        }
        pthread_mutex_unlock(&gKgslSubmitMutex);
        if (__atomic_load_n(&gDeferredFreeCount, __ATOMIC_RELAXED) > 0) {
            drain_deferred_kgsl_frees(real_ioctl, 0, 0);
        }
        return rc;
    }

    if (fd >= 0 && arg != NULL &&
        (request == ANDY_IOCTL_KGSL_GPUOBJ_FREE || request == ANDY_IOCTL_KGSL_GPUMEM_FREE_ID)) {
        if (!kgsl_defer_free_enabled()) {
            pthread_mutex_lock(&gKgslSubmitMutex);
            int rc = real_ioctl(fd, request, arg);
            pthread_mutex_unlock(&gKgslSubmitMutex);
            return rc;
        }
        const size_t copy_len = (request == ANDY_IOCTL_KGSL_GPUMEM_FREE_ID) ? 8 : 32;
        drain_deferred_kgsl_frees(real_ioctl, 0, 0);
        AndyDeferredKgslFree evicted;
        int has_evicted = 0;
        pthread_mutex_lock(&gKgslFreeMutex);
        AndyKgslCtxTs snap_ctxs[16];
        unsigned int num_snap = snapshot_kgsl_ctx_ts_locked(snap_ctxs);
        if (num_snap == 0) {
            pthread_mutex_unlock(&gKgslFreeMutex);
            pthread_mutex_lock(&gKgslSubmitMutex);
            int rc = real_ioctl(fd, request, arg);
            pthread_mutex_unlock(&gKgslSubmitMutex);
            return rc;
        }
        int slot = -1;
        int oldest = 0;
        uint64_t oldest_ns = UINT64_MAX;
        for (int i = 0; i < ANDY_DEFERRED_KGSL_FREE_RING; ++i) {
            if (!gDeferredKgslFrees[i].active) {
                slot = i;
                break;
            }
            if (gDeferredKgslFrees[i].freed_ns < oldest_ns) {
                oldest_ns = gDeferredKgslFrees[i].freed_ns;
                oldest = i;
            }
        }
        if (slot < 0) {
            evicted = gDeferredKgslFrees[oldest];
            has_evicted = 1;
            slot = oldest;
        } else {
            __atomic_add_fetch(&gDeferredFreeCount, 1, __ATOMIC_RELAXED);
        }
        gDeferredKgslFrees[slot].active   = 1;
        gDeferredKgslFrees[slot].fd       = fd;
        gDeferredKgslFrees[slot].req      = request;
        gDeferredKgslFrees[slot].num_ctxs = num_snap;
        memcpy(gDeferredKgslFrees[slot].ctxs, snap_ctxs, num_snap * sizeof(AndyKgslCtxTs));
        gDeferredKgslFrees[slot].freed_ns = kgsl_monotonic_ns();
        memset(gDeferredKgslFrees[slot].raw, 0, sizeof(gDeferredKgslFrees[slot].raw));
        memcpy(gDeferredKgslFrees[slot].raw, arg, copy_len);
        pthread_mutex_unlock(&gKgslFreeMutex);

        if (has_evicted) {
            wait_and_free_kgsl_item(real_ioctl, &evicted);
        }
        return 0;
    }

    if (fd >= 0 && request == ANDY_IOCTL_KGSL_DRAWCTXT_CREATE) {
        int rc = real_ioctl(fd, request, arg);
        if (kgsl_debug_enabled()) {
            unsigned int cid = arg ? ((const unsigned int*)arg)[1] : 0;
            fprintf(stderr, "[kgsl-dbg] DRAWCTXT_CREATE rc=%d cid=%u\n", rc, cid);
            fflush(stderr);
        }
        return rc;
    }

    if (fd >= 0 && request == ANDY_IOCTL_KGSL_DRAWCTXT_DESTROY && arg != NULL) {
        unsigned int ctx_id = *(const unsigned int*)arg;
        if (tLastKgslFd == fd && tLastKgslCtxId == ctx_id) {
            tLastKgslCtxId = 0;
            tLastKgslTs    = 0;
        }
        if (!kgsl_ctx_quarantine_disabled()) {
            pthread_mutex_lock(&gKgslSubmitMutex);
            unsigned int evict_ctx = gQuarantinedCtxIds[gQuarantinedCtxHead];
            int          evict_fd  = gQuarantinedCtxFds[gQuarantinedCtxHead];
            gQuarantinedCtxIds[gQuarantinedCtxHead] = ctx_id;
            gQuarantinedCtxFds[gQuarantinedCtxHead] = fd;
            gQuarantinedCtxHead = (gQuarantinedCtxHead + 1) % ANDY_QUARANTINED_CTXT_RING;
            if (evict_ctx != 0 && evict_fd >= 0) {
                (void)real_ioctl(evict_fd, request, &evict_ctx);
            }
            pthread_mutex_unlock(&gKgslSubmitMutex);
            return 0;
        }
        pthread_mutex_lock(&gKgslSubmitMutex);
        int rc = real_ioctl(fd, request, arg);
        pthread_mutex_unlock(&gKgslSubmitMutex);
        return rc;
    }

    // Serialize non-blocking KGSL pagetable & draw-context mutations across sibling QSGRenderThreads
    // sharing the same /dev/kgsl-3d0 VkInstance fd (never wrap blocking wait ioctls:
    // 0x06 WAITTIMESTAMP, 0x07 WAITTIMESTAMP_CTXTID, 0x5c TIMELINE_WAIT).
    if (fd >= 0 && ((request >> 8) & 0xff) == 0x09) {
        const unsigned int nr = (unsigned int)(request & 0xff);
        if (nr != 0x06 && nr != 0x07 && nr != 0x5c) {
            pthread_mutex_lock(&gKgslSubmitMutex);
            int rc = real_ioctl(fd, request, arg);
            pthread_mutex_unlock(&gKgslSubmitMutex);
            return rc;
        }
    }

    int rc = real_ioctl(fd, request, arg);
    if (kgsl_dbg_this) {
        fprintf(stderr, "[kgsl-ioctl] EXIT req=0x%lx rc=%d\n", request, rc);
        fflush(stderr);
    }
    return rc;
}

typedef void (*PFN_vkVoidFunction)(void);
typedef int32_t VkResult;
#define ANDY_VK_SUCCESS 0

typedef PFN_vkVoidFunction (*PFN_andy_vkGetInstanceProcAddr)(void* instance, const char* pName);
typedef PFN_vkVoidFunction (*PFN_andy_vkGetDeviceProcAddr)(void* device, const char* pName);
typedef VkResult (*PFN_andy_vkCreateDevice)(void* physicalDevice, const void* pCreateInfo, const void* pAllocator, void** pDevice);
typedef void (*PFN_andy_vkDestroyDevice)(void* device, const void* pAllocator);
typedef void (*PFN_andy_vkDestroyInstance)(void* instance, const void* pAllocator);
typedef VkResult (*PFN_andy_vkQueueSubmit)(void* queue, uint32_t submitCount, const void* pSubmits, uint64_t fence);
typedef VkResult (*PFN_andy_vkQueueSubmit2)(void* queue, uint32_t submitCount, const void* pSubmits, uint64_t fence);
typedef VkResult (*PFN_andy_vkQueuePresentKHR)(void* queue, const void* pPresentInfo);
typedef VkResult (*PFN_andy_vkQueueWaitIdle)(void* queue);
typedef VkResult (*PFN_andy_vkDeviceWaitIdle)(void* device);
typedef VkResult (*PFN_andy_vkAcquireNextImageKHR)(void* device, uint64_t swapchain, uint64_t timeout, uint64_t semaphore, uint64_t fence, uint32_t* pImageIndex);
typedef VkResult (*PFN_andy_vkAcquireNextImage2KHR)(void* device, const void* pAcquireInfo, uint32_t* pImageIndex);
typedef VkResult (*PFN_andy_vkCreateSwapchainKHR)(void* device, const void* pCreateInfo, const void* pAllocator, uint64_t* pSwapchain);
typedef void (*PFN_andy_vkDestroySwapchainKHR)(void* device, uint64_t swapchain, const void* pAllocator);

#define RETIRED_SWAPCHAIN_RING 16

typedef struct {
    void*       device;
    uint64_t    swapchain;
    uint64_t    retired_ns;
    uint64_t    retired_present_seq;
} RetiredSwapchain;

static pthread_mutex_t  gVkMuxMutex       = PTHREAD_RECURSIVE_MUTEX_INITIALIZER_NP;
static void*            gLastVkInstance   = NULL;
static void*            gSharedPhysDev    = NULL;
static void*            gSharedVkDevice   = NULL;
static int              gSharedVkRefCount = 0;
static uint64_t         gPresentSeq       = 0;
static RetiredSwapchain gRetiredRing[RETIRED_SWAPCHAIN_RING];

static PFN_andy_vkGetInstanceProcAddr  gRealVkGetInstanceProcAddr  = NULL;
static PFN_andy_vkGetDeviceProcAddr    gRealVkGetDeviceProcAddr    = NULL;
static PFN_andy_vkCreateDevice         gRealVkCreateDevice         = NULL;
static PFN_andy_vkDestroyDevice        gRealVkDestroyDevice        = NULL;
static PFN_andy_vkDestroyInstance      gRealVkDestroyInstance      = NULL;
static PFN_andy_vkQueueSubmit          gRealVkQueueSubmit          = NULL;
static PFN_andy_vkQueueSubmit2         gRealVkQueueSubmit2         = NULL;
static PFN_andy_vkQueueSubmit2         gRealVkQueueSubmit2KHR      = NULL;
static PFN_andy_vkQueuePresentKHR      gRealVkQueuePresentKHR      = NULL;
static PFN_andy_vkQueueWaitIdle        gRealVkQueueWaitIdle        = NULL;
static PFN_andy_vkDeviceWaitIdle       gRealVkDeviceWaitIdle       = NULL;
static PFN_andy_vkAcquireNextImageKHR  gRealVkAcquireNextImageKHR  = NULL;
static PFN_andy_vkAcquireNextImage2KHR gRealVkAcquireNextImage2KHR = NULL;
static PFN_andy_vkCreateSwapchainKHR   gRealVkCreateSwapchainKHR   = NULL;
static PFN_andy_vkDestroySwapchainKHR  gRealVkDestroySwapchainKHR  = NULL;

static uint64_t monotonic_now_ns(void) {
    struct timespec ts = {0, 0};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void drain_retired_swapchains_locked(int force_all) {
    if (!gRealVkDestroySwapchainKHR) {
        return;
    }
    const uint64_t now_ns = force_all ? UINT64_MAX : monotonic_now_ns();
    for (int i = 0; i < RETIRED_SWAPCHAIN_RING; ++i) {
        if (gRetiredRing[i].swapchain == 0) {
            continue;
        }
        int ready = force_all;
        if (!ready) {
            uint64_t age_ns = (now_ns >= gRetiredRing[i].retired_ns)
                ? (now_ns - gRetiredRing[i].retired_ns)
                : 0;
            uint64_t frames = (gPresentSeq >= gRetiredRing[i].retired_present_seq)
                ? (gPresentSeq - gRetiredRing[i].retired_present_seq)
                : 0;
            if (age_ns >= 1500000000ULL && frames >= 12) {
                ready = 1;
            }
        }
        if (ready) {
            gRealVkDestroySwapchainKHR(gRetiredRing[i].device, gRetiredRing[i].swapchain, NULL);
            memset(&gRetiredRing[i], 0, sizeof(gRetiredRing[i]));
        }
    }
}

static int should_share_vk_device(void) {
    if (is_hyprland_process()) {
        return 0;
    }
    const char* env = getenv("ANDY_VK_SHARE_DEVICE");
    if (!env || env[0] != '1') {
        return 0;
    }
    return get_kgsl_fd() >= 0;
}

static int should_sync_vk_present(void) {
    if (is_hyprland_process()) {
        return 0;
    }
    const char* env = getenv("ANDY_KGSL_SYNC_PRESENT");
    if (env && env[0] == '0') {
        return 0;
    }
    return get_kgsl_fd() >= 0;
}

static int should_wrap_vk_procs(void) {
    return should_share_vk_device() || should_sync_vk_present();
}

static PFN_vkVoidFunction andy_vkGetDeviceProcAddr(void* device, const char* pName);

static VkResult andy_vkCreateDevice(
    void*       physicalDevice,
    const void* pCreateInfo,
    const void* pAllocator,
    void**      pDevice
) {
    if (!pDevice || !gRealVkCreateDevice) {
        return -3; // VK_ERROR_INITIALIZATION_FAILED
    }
    pthread_mutex_lock(&gVkMuxMutex);
    if (gSharedVkDevice != NULL && gSharedPhysDev == physicalDevice) {
        gSharedVkRefCount++;
        *pDevice = gSharedVkDevice;
        const char* dbg = getenv("ANDY_KGSL_DEBUG");
        if (dbg && dbg[0] == '1') {
            fprintf(stderr, "[kgsl-dbg] vkCreateDevice SHARED ref=%d dev=%p\n", gSharedVkRefCount, gSharedVkDevice);
            fflush(stderr);
        }
        pthread_mutex_unlock(&gVkMuxMutex);
        return ANDY_VK_SUCCESS;
    }
    void* dev = NULL;
    VkResult res = gRealVkCreateDevice(physicalDevice, pCreateInfo, pAllocator, &dev);
    const char* dbg = getenv("ANDY_KGSL_DEBUG");
    if (dbg && dbg[0] == '1') {
        fprintf(stderr, "[kgsl-dbg] vkCreateDevice REAL res=%d dev=%p\n", (int)res, dev);
        fflush(stderr);
    }
    if (res == ANDY_VK_SUCCESS && dev != NULL && gSharedVkDevice == NULL) {
        gSharedPhysDev    = physicalDevice;
        gSharedVkDevice   = dev;
        // Pin refcount (+1 sentinel) so transient startup window teardown never triggers
        // IOCTL_KGSL_DRAWCTXT_DESTROY + immediate context_id reuse on Qualcomm 5.10 a6xx_hwsched.
        gSharedVkRefCount = 2;
        if (gRealVkGetInstanceProcAddr && !gRealVkGetDeviceProcAddr && gLastVkInstance != NULL) {
            gRealVkGetDeviceProcAddr =
                (PFN_andy_vkGetDeviceProcAddr)gRealVkGetInstanceProcAddr(gLastVkInstance, "vkGetDeviceProcAddr");
        }
        if (gRealVkGetDeviceProcAddr) {
            if (!gRealVkDestroyDevice)
                gRealVkDestroyDevice = (PFN_andy_vkDestroyDevice)gRealVkGetDeviceProcAddr(dev, "vkDestroyDevice");
            if (!gRealVkQueueSubmit)
                gRealVkQueueSubmit = (PFN_andy_vkQueueSubmit)gRealVkGetDeviceProcAddr(dev, "vkQueueSubmit");
            if (!gRealVkQueueSubmit2)
                gRealVkQueueSubmit2 = (PFN_andy_vkQueueSubmit2)gRealVkGetDeviceProcAddr(dev, "vkQueueSubmit2");
            if (!gRealVkQueueSubmit2KHR)
                gRealVkQueueSubmit2KHR = (PFN_andy_vkQueueSubmit2)gRealVkGetDeviceProcAddr(dev, "vkQueueSubmit2KHR");
            if (!gRealVkQueuePresentKHR)
                gRealVkQueuePresentKHR = (PFN_andy_vkQueuePresentKHR)gRealVkGetDeviceProcAddr(dev, "vkQueuePresentKHR");
            if (!gRealVkQueueWaitIdle)
                gRealVkQueueWaitIdle = (PFN_andy_vkQueueWaitIdle)gRealVkGetDeviceProcAddr(dev, "vkQueueWaitIdle");
            if (!gRealVkDeviceWaitIdle)
                gRealVkDeviceWaitIdle = (PFN_andy_vkDeviceWaitIdle)gRealVkGetDeviceProcAddr(dev, "vkDeviceWaitIdle");
            if (!gRealVkAcquireNextImageKHR)
                gRealVkAcquireNextImageKHR = (PFN_andy_vkAcquireNextImageKHR)gRealVkGetDeviceProcAddr(dev, "vkAcquireNextImageKHR");
            if (!gRealVkAcquireNextImage2KHR)
                gRealVkAcquireNextImage2KHR = (PFN_andy_vkAcquireNextImage2KHR)gRealVkGetDeviceProcAddr(dev, "vkAcquireNextImage2KHR");
            if (!gRealVkCreateSwapchainKHR)
                gRealVkCreateSwapchainKHR = (PFN_andy_vkCreateSwapchainKHR)gRealVkGetDeviceProcAddr(dev, "vkCreateSwapchainKHR");
            if (!gRealVkDestroySwapchainKHR)
                gRealVkDestroySwapchainKHR = (PFN_andy_vkDestroySwapchainKHR)gRealVkGetDeviceProcAddr(dev, "vkDestroySwapchainKHR");
        }
    }
    *pDevice = dev;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static void andy_vkDestroyDevice(void* device, const void* pAllocator) {
    if (!device) return;
    pthread_mutex_lock(&gVkMuxMutex);
    if (device == gSharedVkDevice) {
        if (gRealVkDeviceWaitIdle) {
            (void)gRealVkDeviceWaitIdle(device);
        }
        gSharedVkRefCount--;
        if (gSharedVkRefCount > 0) {
            pthread_mutex_unlock(&gVkMuxMutex);
            return;
        }
        drain_retired_swapchains_locked(1);
        gSharedVkDevice   = NULL;
        gSharedPhysDev    = NULL;
        gSharedVkRefCount = 0;
    }
    PFN_andy_vkDestroyDevice fn = gRealVkDestroyDevice;
    pthread_mutex_unlock(&gVkMuxMutex);
    if (fn) {
        fn(device, pAllocator);
    }
}

static void andy_vkDestroyInstance(void* instance, const void* pAllocator) {
    pthread_mutex_lock(&gVkMuxMutex);
    if (gSharedVkDevice != NULL && gSharedVkRefCount <= 0) {
        gSharedVkDevice = NULL;
        gSharedPhysDev  = NULL;
    }
    PFN_andy_vkDestroyInstance fn = gRealVkDestroyInstance;
    pthread_mutex_unlock(&gVkMuxMutex);
    if (fn) {
        fn(instance, pAllocator);
    }
}

static VkResult andy_vkQueueSubmit(void* queue, uint32_t submitCount, const void* pSubmits, uint64_t fence) {
    pthread_mutex_lock(&gVkMuxMutex);
    VkResult res = gRealVkQueueSubmit ? gRealVkQueueSubmit(queue, submitCount, pSubmits, fence) : -3;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static VkResult andy_vkQueueSubmit2(void* queue, uint32_t submitCount, const void* pSubmits, uint64_t fence) {
    pthread_mutex_lock(&gVkMuxMutex);
    VkResult res = gRealVkQueueSubmit2 ? gRealVkQueueSubmit2(queue, submitCount, pSubmits, fence) : -3;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static VkResult andy_vkQueueSubmit2KHR(void* queue, uint32_t submitCount, const void* pSubmits, uint64_t fence) {
    pthread_mutex_lock(&gVkMuxMutex);
    PFN_andy_vkQueueSubmit2 fn = gRealVkQueueSubmit2KHR ? gRealVkQueueSubmit2KHR : gRealVkQueueSubmit2;
    VkResult res = fn ? fn(queue, submitCount, pSubmits, fence) : -3;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static VkResult andy_vkQueuePresentKHR(void* queue, const void* pPresentInfo) {
    pthread_mutex_lock(&gVkMuxMutex);
    // KGSL DMA-BUFs carry no kernel dma_resv implicit fence across separate KGSL contexts
    // (client Turnip Vulkan -> compositor Hyprland). Retire client GPU writes before
    // wl_surface.commit so the compositor never samples a half-rasterized swapchain image
    // during rapid vertical scrolling.
    if (gRealVkQueueWaitIdle && !is_hyprland_process()) {
        (void)gRealVkQueueWaitIdle(queue);
    }
    VkResult res = gRealVkQueuePresentKHR ? gRealVkQueuePresentKHR(queue, pPresentInfo) : -3;
    gPresentSeq++;
    if (gPresentSeq <= 5) {
        const char* dbg = getenv("ANDY_KGSL_DEBUG");
        if (dbg && dbg[0] == '1') {
            fprintf(stderr, "[kgsl-dbg] vkQueuePresentKHR #%llu res=%d\n", (unsigned long long)gPresentSeq, (int)res);
            fflush(stderr);
        }
    }
    drain_retired_swapchains_locked(0);
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static VkResult andy_vkQueueWaitIdle(void* queue) {
    pthread_mutex_lock(&gVkMuxMutex);
    VkResult res = gRealVkQueueWaitIdle ? gRealVkQueueWaitIdle(queue) : ANDY_VK_SUCCESS;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static VkResult andy_vkDeviceWaitIdle(void* device) {
    pthread_mutex_lock(&gVkMuxMutex);
    VkResult res = gRealVkDeviceWaitIdle ? gRealVkDeviceWaitIdle(device) : ANDY_VK_SUCCESS;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static VkResult andy_vkAcquireNextImageKHR(
    void*     device,
    uint64_t  swapchain,
    uint64_t  timeout,
    uint64_t  semaphore,
    uint64_t  fence,
    uint32_t* pImageIndex
) {
    pthread_mutex_lock(&gVkMuxMutex);
    VkResult res = gRealVkAcquireNextImageKHR
        ? gRealVkAcquireNextImageKHR(device, swapchain, timeout, semaphore, fence, pImageIndex)
        : -3;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static VkResult andy_vkAcquireNextImage2KHR(
    void*       device,
    const void* pAcquireInfo,
    uint32_t*   pImageIndex
) {
    pthread_mutex_lock(&gVkMuxMutex);
    VkResult res = gRealVkAcquireNextImage2KHR
        ? gRealVkAcquireNextImage2KHR(device, pAcquireInfo, pImageIndex)
        : -3;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static VkResult andy_vkCreateSwapchainKHR(
    void*       device,
    const void* pCreateInfo,
    const void* pAllocator,
    uint64_t*   pSwapchain
) {
    pthread_mutex_lock(&gVkMuxMutex);
    if (gRealVkDeviceWaitIdle && device) {
        (void)gRealVkDeviceWaitIdle(device);
    }
    VkResult res = gRealVkCreateSwapchainKHR
        ? gRealVkCreateSwapchainKHR(device, pCreateInfo, pAllocator, pSwapchain)
        : -3;
    pthread_mutex_unlock(&gVkMuxMutex);
    return res;
}

static void andy_vkDestroySwapchainKHR(void* device, uint64_t swapchain, const void* pAllocator) {
    if (!swapchain) {
        return;
    }
    pthread_mutex_lock(&gVkMuxMutex);
    if (gRealVkDeviceWaitIdle && device) {
        (void)gRealVkDeviceWaitIdle(device);
    }
    if (gRealVkDestroySwapchainKHR) {
        gRealVkDestroySwapchainKHR(device, swapchain, pAllocator);
    }
    pthread_mutex_unlock(&gVkMuxMutex);
}

static PFN_vkVoidFunction wrap_vk_proc(const char* pName, PFN_vkVoidFunction fn) {
    if (!fn || !pName) return fn;
    if (strcmp(pName, "vkCreateDevice") == 0) {
        gRealVkCreateDevice = (PFN_andy_vkCreateDevice)fn;
        return (PFN_vkVoidFunction)andy_vkCreateDevice;
    }
    if (strcmp(pName, "vkDestroyDevice") == 0) {
        gRealVkDestroyDevice = (PFN_andy_vkDestroyDevice)fn;
        return (PFN_vkVoidFunction)andy_vkDestroyDevice;
    }
    if (strcmp(pName, "vkDestroyInstance") == 0) {
        gRealVkDestroyInstance = (PFN_andy_vkDestroyInstance)fn;
        return (PFN_vkVoidFunction)andy_vkDestroyInstance;
    }
    if (strcmp(pName, "vkGetDeviceProcAddr") == 0) {
        gRealVkGetDeviceProcAddr = (PFN_andy_vkGetDeviceProcAddr)fn;
        return (PFN_vkVoidFunction)andy_vkGetDeviceProcAddr;
    }
    if (strcmp(pName, "vkQueueSubmit") == 0) {
        gRealVkQueueSubmit = (PFN_andy_vkQueueSubmit)fn;
        return (PFN_vkVoidFunction)andy_vkQueueSubmit;
    }
    if (strcmp(pName, "vkQueueSubmit2") == 0) {
        gRealVkQueueSubmit2 = (PFN_andy_vkQueueSubmit2)fn;
        return (PFN_vkVoidFunction)andy_vkQueueSubmit2;
    }
    if (strcmp(pName, "vkQueueSubmit2KHR") == 0) {
        gRealVkQueueSubmit2KHR = (PFN_andy_vkQueueSubmit2)fn;
        return (PFN_vkVoidFunction)andy_vkQueueSubmit2KHR;
    }
    if (strcmp(pName, "vkQueuePresentKHR") == 0) {
        gRealVkQueuePresentKHR = (PFN_andy_vkQueuePresentKHR)fn;
        return (PFN_vkVoidFunction)andy_vkQueuePresentKHR;
    }
    if (strcmp(pName, "vkQueueWaitIdle") == 0) {
        gRealVkQueueWaitIdle = (PFN_andy_vkQueueWaitIdle)fn;
        return (PFN_vkVoidFunction)andy_vkQueueWaitIdle;
    }
    if (strcmp(pName, "vkDeviceWaitIdle") == 0) {
        gRealVkDeviceWaitIdle = (PFN_andy_vkDeviceWaitIdle)fn;
        return (PFN_vkVoidFunction)andy_vkDeviceWaitIdle;
    }
    if (strcmp(pName, "vkAcquireNextImageKHR") == 0) {
        gRealVkAcquireNextImageKHR = (PFN_andy_vkAcquireNextImageKHR)fn;
        return (PFN_vkVoidFunction)andy_vkAcquireNextImageKHR;
    }
    if (strcmp(pName, "vkAcquireNextImage2KHR") == 0) {
        gRealVkAcquireNextImage2KHR = (PFN_andy_vkAcquireNextImage2KHR)fn;
        return (PFN_vkVoidFunction)andy_vkAcquireNextImage2KHR;
    }
    if (strcmp(pName, "vkCreateSwapchainKHR") == 0) {
        gRealVkCreateSwapchainKHR = (PFN_andy_vkCreateSwapchainKHR)fn;
        return (PFN_vkVoidFunction)andy_vkCreateSwapchainKHR;
    }
    if (strcmp(pName, "vkDestroySwapchainKHR") == 0) {
        gRealVkDestroySwapchainKHR = (PFN_andy_vkDestroySwapchainKHR)fn;
        return (PFN_vkVoidFunction)andy_vkDestroySwapchainKHR;
    }
    return fn;
}

static VkResult andy_vkQueuePresentKHR_sync_only(void* queue, const void* pPresentInfo) {
    // Lightweight present-only GPU retirement when ANDY_VK_SHARE_DEVICE is off
    // (multi-device Vulkan clients like quickshell QSG_RENDER_LOOP=threaded AND
    // multi-threaded OpenGL/Zink+Kopper clients where a worker thread submits to
    // KGSL while the main/render thread calls vkQueuePresentKHR):
    // Wait exclusively on the presented VkQueue so all client GPU writes retire
    // before Mesa WSI sends `wl_surface.commit` (zero cross-window contention,
    // zero horizontal tearing across both Vulkan and Zink+Kopper apps).
    if (gRealVkQueueWaitIdle && queue) {
        (void)gRealVkQueueWaitIdle(queue);
    } else if (tLastKgslFd >= 0 && tLastKgslCtxId != 0 && tLastKgslTs != 0) {
        init_real_dlsym();
        static int (*real_ioctl_fn)(int, unsigned long, void*) = NULL;
        if (!real_ioctl_fn && gRealLibcDlsym) {
            real_ioctl_fn = (int (*)(int, unsigned long, void*))gRealLibcDlsym(RTLD_NEXT, "ioctl");
        }
        if (real_ioctl_fn) {
            AndyKgslWaitTimestampCtxtId wreq;
            wreq.context_id = tLastKgslCtxId;
            wreq.timestamp  = tLastKgslTs;
            wreq.timeout    = 50;
            if (real_ioctl_fn(tLastKgslFd, ANDY_IOCTL_KGSL_DEVICE_WAITTIMESTAMP_CTXTID, &wreq) == 0) {
                tLastKgslTs = 0;
            }
        }
    }
    return gRealVkQueuePresentKHR ? gRealVkQueuePresentKHR(queue, pPresentInfo) : -3;
}

static PFN_vkVoidFunction wrap_vk_proc_sync_only(void* device, const char* pName, PFN_vkVoidFunction fn) {
    if (!fn || !pName) return fn;
    if (strcmp(pName, "vkGetDeviceProcAddr") == 0) {
        gRealVkGetDeviceProcAddr = (PFN_andy_vkGetDeviceProcAddr)fn;
        return (PFN_vkVoidFunction)andy_vkGetDeviceProcAddr;
    }
    if (strcmp(pName, "vkQueueWaitIdle") == 0) {
        gRealVkQueueWaitIdle = (PFN_andy_vkQueueWaitIdle)fn;
        return fn;
    }
    if (strcmp(pName, "vkQueuePresentKHR") == 0) {
        gRealVkQueuePresentKHR = (PFN_andy_vkQueuePresentKHR)fn;
        if (!gRealVkQueueWaitIdle && device && gRealVkGetDeviceProcAddr) {
            gRealVkQueueWaitIdle = (PFN_andy_vkQueueWaitIdle)gRealVkGetDeviceProcAddr(device, "vkQueueWaitIdle");
        }
        return (PFN_vkVoidFunction)andy_vkQueuePresentKHR_sync_only;
    }
    return fn;
}

static PFN_vkVoidFunction andy_vkGetDeviceProcAddr(void* device, const char* pName) {
    if (!gRealVkGetDeviceProcAddr || !pName) return NULL;
    PFN_vkVoidFunction fn = gRealVkGetDeviceProcAddr(device, pName);
    if (should_share_vk_device()) return wrap_vk_proc(pName, fn);
    if (should_sync_vk_present()) return wrap_vk_proc_sync_only(device, pName, fn);
    return fn;
}

PFN_vkVoidFunction vkGetInstanceProcAddr(void* instance, const char* pName) {
    if (instance != NULL) {
        gLastVkInstance = instance;
    }
    init_real_dlsym();
    if (!gRealVkGetInstanceProcAddr && gRealLibcDlsym) {
        gRealVkGetInstanceProcAddr =
            (PFN_andy_vkGetInstanceProcAddr)gRealLibcDlsym(RTLD_NEXT, "vkGetInstanceProcAddr");
    }
    if (!gRealVkGetInstanceProcAddr || !pName) return NULL;
    if (strcmp(pName, "vkGetInstanceProcAddr") == 0) {
        return should_wrap_vk_procs()
            ? (PFN_vkVoidFunction)vkGetInstanceProcAddr
            : (PFN_vkVoidFunction)gRealVkGetInstanceProcAddr;
    }
    PFN_vkVoidFunction fn = gRealVkGetInstanceProcAddr(instance, pName);
    if (should_share_vk_device()) return wrap_vk_proc(pName, fn);
    if (should_sync_vk_present()) {
        if (!gRealVkQueueWaitIdle && instance && gRealVkGetInstanceProcAddr) {
            gRealVkQueueWaitIdle = (PFN_andy_vkQueueWaitIdle)gRealVkGetInstanceProcAddr(instance, "vkQueueWaitIdle");
        }
        return wrap_vk_proc_sync_only(NULL, pName, fn);
    }
    return fn;
}

#if defined(__GNUC__)
#pragma GCC diagnostic push
#pragma GCC diagnostic ignored "-Wnonnull-compare"
#endif
void* dlsym(void* handle, const char* symbol) {
    init_real_dlsym();
    if (!gRealLibcDlsym) {
        return NULL;
    }
    void* res = gRealLibcDlsym(handle, symbol);
    if (res && handle != RTLD_NEXT && symbol != NULL && strcmp(symbol, "vkGetInstanceProcAddr") == 0) {
        if (res != (void*)vkGetInstanceProcAddr) {
            gRealVkGetInstanceProcAddr = (PFN_andy_vkGetInstanceProcAddr)res;
        }
        if (should_wrap_vk_procs()) {
            return (void*)vkGetInstanceProcAddr;
        }
    }
    return res;
}
#if defined(__GNUC__)
#pragma GCC diagnostic pop
#endif

// ---------------------------------------------------------------------------
// Pre-Forked Subprocess Zygote for Multithreaded KGSL Clients (Linux <= 5.15)
// ---------------------------------------------------------------------------
// On Qualcomm GKI 5.10 (`msm_kgsl.ko`), `/dev/kgsl-3d0` mappings carry `VM_IO`
// (forbidding `madvise(MADV_DONTFORK)`). Spawning child processes from inside a
// multithreaded Vulkan client (`QProcess` / `forkfd` `clone(CLONE_VM | CLONE_VFORK
// | CLONE_PIDFD | SIGCHLD)` or `fork()` `dup_mmap()`) while sibling `QSGRenderThread`s
// concurrently map/unmap KGSL BOs and submit `IOCTL_KGSL_GPU_COMMAND` triggers a
// fatal kernel `SIGKILL` race on `exec_mmap()` / `kgsl_gpumem_vm_open()`.
//
// Forking a tiny single-threaded Zygote helper in `__attribute__((constructor))`
// before `main()` (0 threads, 0 `/dev/kgsl-3d0` FDs, 0 KGSL VMAs, `PR_SET_PDEATHSIG`)
// keeps 100% zero-copy `zwp_linux_dmabuf_v1` + threaded Adreno Turnip Vulkan 1.4
// active in the GUI process while executing every `QProcess::start` and
// `QProcess::startDetached` transparently with full stdio/cwd/env/pidfd semantics.

#include <dirent.h>
#include <poll.h>
#include <sched.h>
#include <setjmp.h>
#include <signal.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/wait.h>

#ifndef P_PIDFD
#define P_PIDFD 3
#endif

#ifndef CLONE_PIDFD
#define CLONE_PIDFD 0x00001000
#endif

#define ANDY_ZYGOTE_MAX_PAYLOAD (16u * 1024u * 1024u)
#define ANDY_ZYGOTE_MAX_ARGC    65536u

typedef struct {
    uint32_t magic;
    uint32_t payload_len;
    uint32_t argc;
    uint32_t envc;
    int32_t  fd_slot[4]; // stdin, stdout, stderr, dirfd -> index into SCM_RIGHTS array (-1 if unset)
    uint8_t  detached;
    uint8_t  use_path;
    uint8_t  has_sigmask;
    uint8_t  reserved;
    sigset_t sigmask;
} AndyZygoteReqHdr;

typedef struct {
    int32_t pid;
    int32_t exec_err;
} AndyZygoteRespHdr;

typedef struct {
    int32_t msg_pid;
    int32_t msg_code;
    int32_t msg_status;
} AndyZygoteExitMsg;

typedef struct {
    pid_t pid;
    int   status_sock;
} AndyZygoteChildSlot;

#define ANDY_ZYGOTE_MAGIC        0x415A5947u // "AZYG"
#define ANDY_MAX_ZYGOTE_CHILDREN 256

static int             gZygoteServerMode     = 0;
static int             gZygoteSock           = -1;
static pid_t           gZygotePid            = -1;
static int             gZygoteSigchldPipe[2] = {-1, -1};
static pthread_mutex_t gZygoteReqMutex       = PTHREAD_MUTEX_INITIALIZER;

typedef struct {
    int       active;
    int       detached_only;
    int       detached_ok;
    long long detached_pid;
    int       stdio_fd[3];
    int       dirfd;
    int       owned_dirfd;
    int       has_sigmask;
    sigset_t  sigmask;
    int       spawn_done;
    pid_t     child_pid;
    int       status_fd;
    int       fail_errno;
    sigjmp_buf jmp;
} AndyTlsSpawnCapture;

static __thread AndyTlsSpawnCapture gTlsCap;

typedef void (*AndySigHandlerFn)(int);

static pid_t (*gRealForkFn)(void) = NULL;
static int   (*gRealCloseFn)(int) = NULL;
static int   (*gRealExecveFn)(const char*, char* const[], char* const[]) = NULL;
static int   (*gRealExecvpFn)(const char*, char* const[]) = NULL;
static int   (*gRealDup2Fn)(int, int) = NULL;
static int   (*gRealDup3Fn)(int, int, int) = NULL;
static int   (*gRealFchdirFn)(int) = NULL;
static int   (*gRealChdirFn)(const char*) = NULL;
static int   (*gRealPthreadSigmaskFn)(int, const sigset_t*, sigset_t*) = NULL;
static int   (*gRealSigprocmaskFn)(int, const sigset_t*, sigset_t*) = NULL;
static int   (*gRealSigactionFn)(int, const struct sigaction*, struct sigaction*) = NULL;
static AndySigHandlerFn (*gRealSignalFn)(int, AndySigHandlerFn) = NULL;
static void  (*gRealUnderscoreExitFn)(int) = NULL;
static long  (*gRealSyscallFn)(long, long, long, long, long, long, long) = NULL;

static pthread_once_t gZygoteSymsOnce = PTHREAD_ONCE_INIT;

static void init_zygote_libc_syms_once(void) {
    init_real_dlsym();
    if (!gRealLibcDlsym) return;
    gRealForkFn           = (pid_t (*)(void))gRealLibcDlsym(RTLD_NEXT, "fork");
    gRealCloseFn          = (int (*)(int))gRealLibcDlsym(RTLD_NEXT, "close");
    gRealExecveFn         = (int (*)(const char*, char* const[], char* const[]))gRealLibcDlsym(RTLD_NEXT, "execve");
    gRealExecvpFn         = (int (*)(const char*, char* const[]))gRealLibcDlsym(RTLD_NEXT, "execvp");
    gRealDup2Fn           = (int (*)(int, int))gRealLibcDlsym(RTLD_NEXT, "dup2");
    gRealDup3Fn           = (int (*)(int, int, int))gRealLibcDlsym(RTLD_NEXT, "dup3");
    gRealFchdirFn         = (int (*)(int))gRealLibcDlsym(RTLD_NEXT, "fchdir");
    gRealChdirFn          = (int (*)(const char*))gRealLibcDlsym(RTLD_NEXT, "chdir");
    gRealPthreadSigmaskFn = (int (*)(int, const sigset_t*, sigset_t*))gRealLibcDlsym(RTLD_NEXT, "pthread_sigmask");
    gRealSigprocmaskFn    = (int (*)(int, const sigset_t*, sigset_t*))gRealLibcDlsym(RTLD_NEXT, "sigprocmask");
    gRealSigactionFn      = (int (*)(int, const struct sigaction*, struct sigaction*))gRealLibcDlsym(RTLD_NEXT, "sigaction");
    gRealSignalFn         = (AndySigHandlerFn (*)(int, AndySigHandlerFn))gRealLibcDlsym(RTLD_NEXT, "signal");
    gRealUnderscoreExitFn = (void (*)(int))gRealLibcDlsym(RTLD_NEXT, "_exit");
    gRealSyscallFn        = (long (*)(long, long, long, long, long, long, long))gRealLibcDlsym(RTLD_NEXT, "syscall");
}

static void init_zygote_libc_syms(void) {
    pthread_once(&gZygoteSymsOnce, init_zygote_libc_syms_once);
}

static int write_all_fd(int fd, const void* buf, size_t len) {
    const uint8_t* p = (const uint8_t*)buf;
    while (len > 0) {
        ssize_t n = write(fd, p, len);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        p += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

static int read_all_fd(int fd, void* buf, size_t len) {
    uint8_t* p = (uint8_t*)buf;
    while (len > 0) {
        ssize_t n = read(fd, p, len);
        if (n <= 0) {
            if (n < 0 && errno == EINTR) continue;
            return -1;
        }
        p += (size_t)n;
        len -= (size_t)n;
    }
    return 0;
}

static void zygote_sigchld_handler(int signo) {
    (void)signo;
    int saved = errno;
    uint8_t b = 1;
    if (gZygoteSigchldPipe[1] >= 0) {
        (void)write(gZygoteSigchldPipe[1], &b, 1);
    }
    errno = saved;
}

static void zygote_reap_children(AndyZygoteChildSlot* slots) {
    for (;;) {
        int wstatus = 0;
        pid_t wpid = waitpid(-1, &wstatus, WNOHANG);
        if (wpid <= 0) {
            break;
        }
        for (int i = 0; i < ANDY_MAX_ZYGOTE_CHILDREN; ++i) {
            if (slots[i].pid == wpid) {
                if (slots[i].status_sock >= 0) {
                    AndyZygoteExitMsg emsg;
                    emsg.msg_pid = (int32_t)wpid;
                    if (WIFEXITED(wstatus)) {
                        emsg.msg_code   = CLD_EXITED;
                        emsg.msg_status = WEXITSTATUS(wstatus);
                    } else if (WIFSIGNALED(wstatus)) {
                        emsg.msg_code   = WCOREDUMP(wstatus) ? CLD_DUMPED : CLD_KILLED;
                        emsg.msg_status = WTERMSIG(wstatus);
                    } else {
                        emsg.msg_code   = CLD_EXITED;
                        emsg.msg_status = 0;
                    }
                    (void)send(slots[i].status_sock, &emsg, sizeof(emsg), MSG_NOSIGNAL);
                    gRealCloseFn(slots[i].status_sock);
                }
                slots[i].pid         = 0;
                slots[i].status_sock = -1;
                break;
            }
        }
    }
}

__attribute__((noreturn)) static void andy_kgsl_zygote_loop(int sock_fd) {
    AndyZygoteChildSlot slots[ANDY_MAX_ZYGOTE_CHILDREN];
    for (int i = 0; i < ANDY_MAX_ZYGOTE_CHILDREN; ++i) {
        slots[i].pid         = 0;
        slots[i].status_sock = -1;
    }

    if (pipe2(gZygoteSigchldPipe, O_CLOEXEC | O_NONBLOCK) == 0) {
        struct sigaction sa;
        memset(&sa, 0, sizeof(sa));
        sa.sa_handler = zygote_sigchld_handler;
        sa.sa_flags   = SA_RESTART | SA_NOCLDSTOP;
        sigaction(SIGCHLD, &sa, NULL);
    }

    struct pollfd pfds[2];
    pfds[0].fd     = sock_fd;
    pfds[0].events = POLLIN;
    pfds[1].fd     = gZygoteSigchldPipe[0];
    pfds[1].events = POLLIN;

    for (;;) {
        int prc = poll(pfds, (gZygoteSigchldPipe[0] >= 0) ? 2 : 1, -1);
        if (prc < 0) {
            if (errno == EINTR) {
                zygote_reap_children(slots);
                continue;
            }
            break;
        }
        if (gZygoteSigchldPipe[0] >= 0 && (pfds[1].revents & POLLIN)) {
            uint8_t drain[64];
            while (read(gZygoteSigchldPipe[0], drain, sizeof(drain)) > 0) {}
            zygote_reap_children(slots);
        }
        if (pfds[0].revents & (POLLERR | POLLNVAL)) {
            break;
        }
        if (!(pfds[0].revents & (POLLIN | POLLHUP))) {
            continue;
        }

        AndyZygoteReqHdr hdr;
        struct iovec iov;
        iov.iov_base = &hdr;
        iov.iov_len  = sizeof(hdr);

        union {
            char buf[CMSG_SPACE(4 * sizeof(int))];
            struct cmsghdr align;
        } cmsg_u;
        memset(&cmsg_u, 0, sizeof(cmsg_u));

        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov        = &iov;
        msg.msg_iovlen     = 1;
        msg.msg_control    = cmsg_u.buf;
        msg.msg_controllen = sizeof(cmsg_u.buf);

        ssize_t nr;
        do {
            nr = recvmsg(sock_fd, &msg, MSG_CMSG_CLOEXEC);
        } while (nr < 0 && errno == EINTR);
        if (nr <= 0) {
            break;
        }
        if ((size_t)nr != sizeof(hdr) || hdr.magic != ANDY_ZYGOTE_MAGIC) {
            break;
        }

        int recv_fds[4] = {-1, -1, -1, -1};
        int num_recv_fds = 0;
        for (struct cmsghdr* cm = CMSG_FIRSTHDR(&msg); cm != NULL; cm = CMSG_NXTHDR(&msg, cm)) {
            if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS) {
                int count = (int)((cm->cmsg_len - CMSG_LEN(0)) / sizeof(int));
                const int* fdp = (const int*)CMSG_DATA(cm);
                for (int i = 0; i < count && num_recv_fds < 4; ++i) {
                    recv_fds[num_recv_fds++] = fdp[i];
                }
            }
        }

        if (hdr.payload_len > ANDY_ZYGOTE_MAX_PAYLOAD ||
            hdr.argc > ANDY_ZYGOTE_MAX_ARGC ||
            hdr.envc > ANDY_ZYGOTE_MAX_ARGC) {
            for (int i = 0; i < num_recv_fds; ++i) {
                if (recv_fds[i] >= 0) gRealCloseFn(recv_fds[i]);
            }
            break;
        }

        char* payload = (char*)malloc((size_t)hdr.payload_len + 1u);
        if (!payload || read_all_fd(sock_fd, payload, (size_t)hdr.payload_len) < 0) {
            free(payload);
            for (int i = 0; i < num_recv_fds; ++i) {
                if (recv_fds[i] >= 0) gRealCloseFn(recv_fds[i]);
            }
            break;
        }
        payload[hdr.payload_len] = '\0';

        char** argv = (char**)calloc((size_t)hdr.argc + 1u, sizeof(char*));
        char** envp = (char**)calloc((size_t)hdr.envc + 1u, sizeof(char*));
        if (!argv || !envp) {
            free(argv);
            free(envp);
            free(payload);
            for (int i = 0; i < num_recv_fds; ++i) {
                if (recv_fds[i] >= 0) gRealCloseFn(recv_fds[i]);
            }
            break;
        }
        const char* cur = payload;
        const char* end = payload + (size_t)hdr.payload_len;
        const char* pathname = cur;
        if (cur < end) {
            cur += strlen(cur) + 1;
        }
        for (uint32_t i = 0; i < hdr.argc && cur < end; ++i) {
            argv[i] = (char*)cur;
            cur += strlen(cur) + 1;
        }
        for (uint32_t i = 0; i < hdr.envc && cur < end; ++i) {
            envp[i] = (char*)cur;
            cur += strlen(cur) + 1;
        }

        int err_pipe[2] = {-1, -1};
        int status_sp[2] = {-1, -1};
        (void)pipe2(err_pipe, O_CLOEXEC);
        if (!hdr.detached) {
            (void)socketpair(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0, status_sp);
        }

        pid_t cpid = gRealForkFn();
        if (cpid == 0) {
            gRealCloseFn(sock_fd);
            if (err_pipe[0] >= 0) gRealCloseFn(err_pipe[0]);
            if (status_sp[0] >= 0) gRealCloseFn(status_sp[0]);
            if (status_sp[1] >= 0) gRealCloseFn(status_sp[1]);
            if (gZygoteSigchldPipe[0] >= 0) gRealCloseFn(gZygoteSigchldPipe[0]);
            if (gZygoteSigchldPipe[1] >= 0) gRealCloseFn(gZygoteSigchldPipe[1]);
            for (int i = 0; i < ANDY_MAX_ZYGOTE_CHILDREN; ++i) {
                if (slots[i].status_sock >= 0) {
                    gRealCloseFn(slots[i].status_sock);
                }
            }

            // Relocate any received FD that landed in 0..2 before dup2() onto stdin/stdout/stderr
            // so redirecting fd k never clobbers another received FD.
            for (int i = 0; i < num_recv_fds; ++i) {
                if (recv_fds[i] >= 0 && recv_fds[i] <= 2) {
                    int relocated = fcntl(recv_fds[i], F_DUPFD_CLOEXEC, 3);
                    if (relocated < 0) {
                        int e = errno;
                        (void)write(err_pipe[1], &e, sizeof(e));
                        gRealUnderscoreExitFn(127);
                    }
                    gRealCloseFn(recv_fds[i]);
                    recv_fds[i] = relocated;
                }
            }

            if (hdr.detached) {
                (void)setsid();
                int null_fd = open("/dev/null", O_RDWR);
                if (null_fd >= 0) {
                    for (int k = 0; k < 3; ++k) {
                        if (hdr.fd_slot[k] < 0) {
                            gRealDup2Fn(null_fd, k);
                        }
                    }
                    if (null_fd > 2) gRealCloseFn(null_fd);
                }
            } else {
                (void)prctl(PR_SET_PDEATHSIG, SIGTERM);
            }

            for (int k = 0; k < 3; ++k) {
                int sl = hdr.fd_slot[k];
                if (sl >= 0 && sl < num_recv_fds && recv_fds[sl] >= 0) {
                    if (gRealDup2Fn(recv_fds[sl], k) < 0) {
                        int e = errno;
                        (void)write(err_pipe[1], &e, sizeof(e));
                        gRealUnderscoreExitFn(127);
                    }
                }
            }

            if (hdr.fd_slot[3] >= 0 && hdr.fd_slot[3] < num_recv_fds && recv_fds[hdr.fd_slot[3]] >= 0) {
                if (gRealFchdirFn(recv_fds[hdr.fd_slot[3]]) < 0) {
                    int e = errno;
                    (void)write(err_pipe[1], &e, sizeof(e));
                    gRealUnderscoreExitFn(127);
                }
            }

            for (int i = 0; i < num_recv_fds; ++i) {
                if (recv_fds[i] > 2) {
                    gRealCloseFn(recv_fds[i]);
                }
            }

            struct sigaction dsa;
            memset(&dsa, 0, sizeof(dsa));
            dsa.sa_handler = SIG_DFL;
            const int reset_sigs[] = {SIGINT, SIGQUIT, SIGPIPE, SIGTERM, SIGCHLD, SIGALRM, SIGUSR1, SIGUSR2};
            for (size_t s = 0; s < sizeof(reset_sigs) / sizeof(reset_sigs[0]); ++s) {
                sigaction(reset_sigs[s], &dsa, NULL);
            }
            if (hdr.has_sigmask) {
                gRealPthreadSigmaskFn(SIG_SETMASK, &hdr.sigmask, NULL);
            } else {
                sigset_t empty;
                sigemptyset(&empty);
                gRealPthreadSigmaskFn(SIG_SETMASK, &empty, NULL);
            }

            if (hdr.use_path) {
                environ = envp;
                gRealExecvpFn(pathname, argv);
            } else {
                gRealExecveFn(pathname, argv, envp);
            }
            int e = errno ? errno : ENOENT;
            (void)write(err_pipe[1], &e, sizeof(e));
            gRealUnderscoreExitFn(127);
        }

        for (int i = 0; i < num_recv_fds; ++i) {
            if (recv_fds[i] >= 0) gRealCloseFn(recv_fds[i]);
        }
        if (err_pipe[1] >= 0) gRealCloseFn(err_pipe[1]);

        int exec_err = 0;
        if (cpid < 0) {
            exec_err = errno ? errno : EAGAIN;
        } else if (err_pipe[0] >= 0) {
            ssize_t en;
            do {
                en = read(err_pipe[0], &exec_err, sizeof(exec_err));
            } while (en < 0 && errno == EINTR);
            if (en != (ssize_t)sizeof(exec_err)) {
                exec_err = 0;
            }
        }
        if (err_pipe[0] >= 0) gRealCloseFn(err_pipe[0]);

        if (cpid > 0) {
            if (exec_err != 0) {
                int wst = 0;
                (void)waitpid(cpid, &wst, 0);
                if (!hdr.detached && status_sp[1] >= 0) {
                    AndyZygoteExitMsg emsg = {(int32_t)cpid, CLD_EXITED, 127};
                    (void)send(status_sp[1], &emsg, sizeof(emsg), MSG_NOSIGNAL);
                    gRealCloseFn(status_sp[1]);
                    status_sp[1] = -1;
                }
            } else if (!hdr.detached) {
                int placed = 0;
                zygote_reap_children(slots);
                for (int i = 0; i < ANDY_MAX_ZYGOTE_CHILDREN; ++i) {
                    if (slots[i].pid == 0) {
                        slots[i].pid         = cpid;
                        slots[i].status_sock = status_sp[1];
                        status_sp[1]         = -1;
                        placed               = 1;
                        break;
                    }
                }
                if (!placed && status_sp[1] >= 0) {
                    gRealCloseFn(status_sp[1]);
                    status_sp[1] = -1;
                }
                zygote_reap_children(slots);
            }
        }
        if (status_sp[1] >= 0) gRealCloseFn(status_sp[1]);

        AndyZygoteRespHdr resp;
        resp.pid      = (int32_t)cpid;
        resp.exec_err = exec_err;

        struct iovec riov;
        riov.iov_base = &resp;
        riov.iov_len  = sizeof(resp);

        union {
            char buf[CMSG_SPACE(sizeof(int))];
            struct cmsghdr align;
        } rcmsg_u;
        memset(&rcmsg_u, 0, sizeof(rcmsg_u));

        struct msghdr rmsg;
        memset(&rmsg, 0, sizeof(rmsg));
        rmsg.msg_iov    = &riov;
        rmsg.msg_iovlen = 1;
        if (!hdr.detached && status_sp[0] >= 0) {
            rmsg.msg_control    = rcmsg_u.buf;
            rmsg.msg_controllen = sizeof(rcmsg_u.buf);
            struct cmsghdr* rcm = CMSG_FIRSTHDR(&rmsg);
            rcm->cmsg_level     = SOL_SOCKET;
            rcm->cmsg_type      = SCM_RIGHTS;
            rcm->cmsg_len       = CMSG_LEN(sizeof(int));
            memcpy(CMSG_DATA(rcm), &status_sp[0], sizeof(int));
        }
        (void)sendmsg(sock_fd, &rmsg, MSG_NOSIGNAL);
        if (status_sp[0] >= 0) gRealCloseFn(status_sp[0]);

        free(argv);
        free(envp);
        free(payload);
    }
    gRealUnderscoreExitFn(0);
    __builtin_unreachable();
}

__attribute__((constructor)) static void andy_kgsl_zygote_init(void) {
    init_zygote_libc_syms();
    if (gZygoteServerMode || gZygoteSock >= 0 || !gRealForkFn || !gRealCloseFn || !gRealLibcDlsym) {
        return;
    }
    if (is_hyprland_process()) {
        return;
    }
    const char* dis = getenv("ANDY_NO_KGSL_ZYGOTE");
    if (dis && dis[0] == '1') {
        return;
    }
    if (access("/dev/kgsl-3d0", R_OK | W_OK) != 0) {
        return;
    }
    // Activate strictly in Qt6 processes (where `QProcess` / `forkfd` spawns subprocesses alongside QRhi Vulkan).
    if (!gRealLibcDlsym(RTLD_DEFAULT, "_ZN8QProcess4openE6QFlagsIN13QIODeviceBase12OpenModeFlagEE")) {
        return;
    }

    int sv[2] = {-1, -1};
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) < 0) {
        return;
    }
    pid_t zpid = gRealForkFn();
    if (zpid < 0) {
        gRealCloseFn(sv[0]);
        gRealCloseFn(sv[1]);
        return;
    }
    if (zpid == 0) {
        gZygoteServerMode = 1;
        gRealCloseFn(sv[0]);
        (void)prctl(PR_SET_PDEATHSIG, SIGKILL);
        if (getppid() == 1) {
            gRealUnderscoreExitFn(0);
        }
        (void)prctl(PR_SET_NAME, "andy-kgsl-zygo");
        int nfd = open("/dev/null", O_RDWR);
        if (nfd >= 0) {
            for (int k = 0; k < 3; ++k) {
                if (fcntl(k, F_GETFD) < 0) {
                    gRealDup2Fn(nfd, k);
                }
            }
            if (nfd > 2 && nfd != sv[1]) {
                gRealCloseFn(nfd);
            }
        }
        int keep_fd = sv[1];
        if (keep_fd <= 2) {
            int moved = fcntl(keep_fd, F_DUPFD_CLOEXEC, 3);
            if (moved >= 0) {
                gRealCloseFn(keep_fd);
                keep_fd = moved;
            }
        }
        int closed_via_range = 0;
#ifdef SYS_close_range
        if (gRealSyscallFn) {
            int ok_low = (keep_fd <= 3) ||
                         (gRealSyscallFn(SYS_close_range, 3, (long)(keep_fd - 1), 0, 0, 0, 0) == 0);
            int ok_high = (gRealSyscallFn(SYS_close_range, (long)(keep_fd + 1), (long)(~0U), 0, 0, 0, 0) == 0);
            if (ok_low && ok_high) {
                closed_via_range = 1;
            }
        }
#endif
        if (!closed_via_range) {
            DIR* d = opendir("/proc/self/fd");
            if (d) {
                int dfd = dirfd(d);
                struct dirent* ent;
                while ((ent = readdir(d)) != NULL) {
                    if (ent->d_name[0] == '.') continue;
                    char* endp = NULL;
                    long fd = strtol(ent->d_name, &endp, 10);
                    if (endp && *endp == '\0' && fd >= 3 && fd != keep_fd && fd != dfd) {
                        gRealCloseFn((int)fd);
                    }
                }
                closedir(d);
            } else {
                long max_fd = sysconf(_SC_OPEN_MAX);
                if (max_fd < 256 || max_fd > 65536) {
                    max_fd = 1024;
                }
                for (int fd = 3; fd < (int)max_fd; ++fd) {
                    if (fd != keep_fd) {
                        gRealCloseFn(fd);
                    }
                }
            }
        }
        andy_kgsl_zygote_loop(keep_fd);
    }
    gRealCloseFn(sv[1]);
    gZygoteSock = sv[0];
    gZygotePid  = zpid;
}

static int andy_zygote_request_spawn(const char* pathname, char* const argv[], char* const envp[], int use_path) {
    if (!pathname || gZygoteSock < 0) {
        return EAGAIN;
    }
    char* const empty_argv[] = {(char*)pathname, NULL};
    char* const* av = argv ? argv : empty_argv;
    char* const* ev = envp ? envp : environ;

    uint32_t argc = 0;
    uint32_t envc = 0;
    size_t   plen = strlen(pathname) + 1;
    while (av[argc]) {
        plen += strlen(av[argc]) + 1;
        argc++;
    }
    if (ev) {
        while (ev[envc]) {
            plen += strlen(ev[envc]) + 1;
            envc++;
        }
    }
    if (plen > ANDY_ZYGOTE_MAX_PAYLOAD || argc > ANDY_ZYGOTE_MAX_ARGC || envc > ANDY_ZYGOTE_MAX_ARGC) {
        return E2BIG;
    }

    char* payload = (char*)malloc(plen);
    if (!payload) {
        return ENOMEM;
    }
    char* dst = payload;
    size_t l = strlen(pathname) + 1;
    memcpy(dst, pathname, l);
    dst += l;
    for (uint32_t i = 0; i < argc; ++i) {
        l = strlen(av[i]) + 1;
        memcpy(dst, av[i], l);
        dst += l;
    }
    for (uint32_t i = 0; i < envc; ++i) {
        l = strlen(ev[i]) + 1;
        memcpy(dst, ev[i], l);
        dst += l;
    }

    AndyZygoteReqHdr hdr;
    memset(&hdr, 0, sizeof(hdr));
    hdr.magic       = ANDY_ZYGOTE_MAGIC;
    hdr.payload_len = (uint32_t)plen;
    hdr.argc        = argc;
    hdr.envc        = envc;
    hdr.detached    = (uint8_t)(gTlsCap.detached_only ? 1 : 0);
    hdr.use_path    = (uint8_t)(use_path ? 1 : 0);
    hdr.has_sigmask = (uint8_t)(gTlsCap.has_sigmask ? 1 : 0);
    if (gTlsCap.has_sigmask) {
        hdr.sigmask = gTlsCap.sigmask;
    }

    int raw_fds[4] = {gTlsCap.stdio_fd[0], gTlsCap.stdio_fd[1], gTlsCap.stdio_fd[2], gTlsCap.dirfd};
    int send_fds[4];
    int num_send_fds = 0;
    for (int k = 0; k < 4; ++k) {
        if (raw_fds[k] < 0) {
            hdr.fd_slot[k] = -1;
        } else {
            int existing = -1;
            for (int j = 0; j < num_send_fds; ++j) {
                if (send_fds[j] == raw_fds[k]) {
                    existing = j;
                    break;
                }
            }
            if (existing >= 0) {
                hdr.fd_slot[k] = existing;
            } else {
                hdr.fd_slot[k] = num_send_fds;
                send_fds[num_send_fds++] = raw_fds[k];
            }
        }
    }

    pthread_mutex_lock(&gZygoteReqMutex);

    struct iovec iov;
    iov.iov_base = &hdr;
    iov.iov_len  = sizeof(hdr);

    union {
        char buf[CMSG_SPACE(4 * sizeof(int))];
        struct cmsghdr align;
    } cmsg_u;
    memset(&cmsg_u, 0, sizeof(cmsg_u));

    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov    = &iov;
    msg.msg_iovlen = 1;
    if (num_send_fds > 0) {
        msg.msg_control    = cmsg_u.buf;
        msg.msg_controllen = CMSG_SPACE((size_t)num_send_fds * sizeof(int));
        struct cmsghdr* cm = CMSG_FIRSTHDR(&msg);
        cm->cmsg_level     = SOL_SOCKET;
        cm->cmsg_type      = SCM_RIGHTS;
        cm->cmsg_len       = CMSG_LEN((size_t)num_send_fds * sizeof(int));
        memcpy(CMSG_DATA(cm), send_fds, (size_t)num_send_fds * sizeof(int));
    }

    int io_err = 0;
    if (sendmsg(gZygoteSock, &msg, MSG_NOSIGNAL) != (ssize_t)sizeof(hdr) ||
        write_all_fd(gZygoteSock, payload, plen) < 0) {
        io_err = errno ? errno : EPIPE;
    }
    free(payload);

    if (io_err != 0) {
        pthread_mutex_unlock(&gZygoteReqMutex);
        return io_err;
    }

    AndyZygoteRespHdr resp = {-1, EIO};
    struct iovec riov;
    riov.iov_base = &resp;
    riov.iov_len  = sizeof(resp);

    union {
        char buf[CMSG_SPACE(sizeof(int))];
        struct cmsghdr align;
    } rcmsg_u;
    memset(&rcmsg_u, 0, sizeof(rcmsg_u));

    struct msghdr rmsg;
    memset(&rmsg, 0, sizeof(rmsg));
    rmsg.msg_iov        = &riov;
    rmsg.msg_iovlen     = 1;
    rmsg.msg_control    = rcmsg_u.buf;
    rmsg.msg_controllen = sizeof(rcmsg_u.buf);

    ssize_t rn;
    do {
        rn = recvmsg(gZygoteSock, &rmsg, MSG_CMSG_CLOEXEC);
    } while (rn < 0 && errno == EINTR);

    pthread_mutex_unlock(&gZygoteReqMutex);

    if (rn != (ssize_t)sizeof(resp)) {
        return EIO;
    }

    int status_fd = -1;
    for (struct cmsghdr* cm = CMSG_FIRSTHDR(&rmsg); cm != NULL; cm = CMSG_NXTHDR(&rmsg, cm)) {
        if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS &&
            cm->cmsg_len >= CMSG_LEN(sizeof(int))) {
            memcpy(&status_fd, CMSG_DATA(cm), sizeof(int));
        }
    }

    gTlsCap.spawn_done = 1;
    gTlsCap.child_pid  = (pid_t)resp.pid;
    gTlsCap.status_fd  = status_fd;
    if (gTlsCap.detached_only) {
        gTlsCap.detached_ok  = (resp.exec_err == 0 && resp.pid > 0) ? 1 : 0;
        gTlsCap.detached_pid = (resp.exec_err == 0 && resp.pid > 0) ? (long long)resp.pid : 0;
    }
    return resp.exec_err;
}

int dup2(int oldfd, int newfd) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        if (newfd >= 0 && newfd <= 2) {
            if (oldfd >= 0 && oldfd <= 2 && gTlsCap.stdio_fd[oldfd] >= 0) {
                gTlsCap.stdio_fd[newfd] = gTlsCap.stdio_fd[oldfd];
            } else {
                gTlsCap.stdio_fd[newfd] = oldfd;
            }
        }
        return newfd;
    }
    return gRealDup2Fn ? gRealDup2Fn(oldfd, newfd) : -1;
}

int dup3(int oldfd, int newfd, int flags) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        (void)flags;
        return dup2(oldfd, newfd);
    }
    return gRealDup3Fn ? gRealDup3Fn(oldfd, newfd, flags) : -1;
}

int close(int fd) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        return 0;
    }
    kgsl_invalidate_closed_fd(fd);
    return gRealCloseFn ? gRealCloseFn(fd) : -1;
}

int fchdir(int fd) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        struct stat st;
        if (fstat(fd, &st) < 0) {
            return -1;
        }
        if (!S_ISDIR(st.st_mode)) {
            errno = ENOTDIR;
            return -1;
        }
        gTlsCap.dirfd = fd;
        return 0;
    }
    return gRealFchdirFn ? gRealFchdirFn(fd) : -1;
}

int chdir(const char* path) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        int dfd = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
        if (dfd < 0) {
            return -1;
        }
        if (gTlsCap.owned_dirfd >= 0 && gRealCloseFn) {
            gRealCloseFn(gTlsCap.owned_dirfd);
        }
        gTlsCap.owned_dirfd = dfd;
        gTlsCap.dirfd       = dfd;
        return 0;
    }
    return gRealChdirFn ? gRealChdirFn(path) : -1;
}

int pthread_sigmask(int how, const sigset_t* set, sigset_t* oldset) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        if (set && how == SIG_SETMASK) {
            gTlsCap.sigmask     = *set;
            gTlsCap.has_sigmask = 1;
        }
        (void)oldset;
        return 0;
    }
    return gRealPthreadSigmaskFn ? gRealPthreadSigmaskFn(how, set, oldset) : ENOSYS;
}

// Shield the parent process's signal dispositions while capturing a `vfork()`/`clone(CLONE_VM)`
// child setup (e.g. `QProcessPrivate::execChild()` calling `sigaction(SIGPIPE, SIG_DFL)`).
// The real forked child inside `andy_kgsl_zygote_loop()` resets standard signals to `SIG_DFL`
// right before `execve()`.
int sigprocmask(int how, const sigset_t* set, sigset_t* oldset) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        if (set && how == SIG_SETMASK) {
            gTlsCap.sigmask     = *set;
            gTlsCap.has_sigmask = 1;
        }
        if (oldset && gRealSigprocmaskFn) {
            return gRealSigprocmaskFn(SIG_SETMASK, NULL, oldset);
        }
        return 0;
    }
    return gRealSigprocmaskFn ? gRealSigprocmaskFn(how, set, oldset) : -1;
}

int sigaction(int signum, const struct sigaction* act, struct sigaction* oldact) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        if (oldact && gRealSigactionFn) {
            return gRealSigactionFn(signum, NULL, oldact);
        }
        return 0;
    }
    return gRealSigactionFn ? gRealSigactionFn(signum, act, oldact) : -1;
}

AndySigHandlerFn signal(int signum, AndySigHandlerFn handler) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        struct sigaction oa;
        if (gRealSigactionFn && gRealSigactionFn(signum, NULL, &oa) == 0) {
            return oa.sa_handler;
        }
        return SIG_DFL;
    }
    return gRealSignalFn ? gRealSignalFn(signum, handler) : SIG_ERR;
}

static int handle_captured_exec(const char* path, char* const argv[], char* const envp[], int use_path) {
    int err = andy_zygote_request_spawn(path, argv, envp, use_path);
    if (gTlsCap.owned_dirfd >= 0 && gRealCloseFn) {
        gRealCloseFn(gTlsCap.owned_dirfd);
        gTlsCap.owned_dirfd = -1;
    }
    if (err == 0 || gTlsCap.detached_only) {
        siglongjmp(gTlsCap.jmp, 1);
    }
    errno = err;
    return -1;
}

int execve(const char* pathname, char* const argv[], char* const envp[]) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        return handle_captured_exec(pathname, argv, envp, 0);
    }
    return gRealExecveFn ? gRealExecveFn(pathname, argv, envp) : -1;
}

int execv(const char* pathname, char* const argv[]) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        return handle_captured_exec(pathname, argv, environ, 0);
    }
    return gRealExecveFn ? gRealExecveFn(pathname, argv, environ) : -1;
}

int execvp(const char* file, char* const argv[]) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        return handle_captured_exec(file, argv, environ, 1);
    }
    return gRealExecvpFn ? gRealExecvpFn(file, argv) : -1;
}

void _exit(int status) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gTlsCap.active) {
        siglongjmp(gTlsCap.jmp, 1);
    }
    if (gRealUnderscoreExitFn) {
        gRealUnderscoreExitFn(status);
    }
    __builtin_unreachable();
}

void _Exit(int status) {
    _exit(status);
}

int clone(int (*fn)(void*), void* stack, int flags, void* arg, ...) {
    init_zygote_libc_syms();
    static int (*real_clone)(int (*)(void*), void*, int, void*, void*, void*, void*) = NULL;
    if (!real_clone && gRealLibcDlsym) {
        real_clone = (int (*)(int (*)(void*), void*, int, void*, void*, void*, void*))
            gRealLibcDlsym(RTLD_NEXT, "clone");
    }
    va_list ap;
    va_start(ap, arg);
    void* ptid = va_arg(ap, void*);
    void* tls  = va_arg(ap, void*);
    void* ctid = va_arg(ap, void*);
    va_end(ap);

    if (!gZygoteServerMode && gZygoteSock >= 0 && fn != NULL &&
        (flags & CLONE_THREAD) == 0 && (flags & CLONE_VM) != 0) {
        const char* dbg = getenv("ANDY_KGSL_DEBUG");
        if (dbg && dbg[0] == '1') {
            fprintf(stderr, "[kgsl-dbg] clone() -> ZYGOTE flags=0x%x\n", flags);
            fflush(stderr);
        }
        gTlsCap.active      = 1;
        gTlsCap.stdio_fd[0] = -1;
        gTlsCap.stdio_fd[1] = -1;
        gTlsCap.stdio_fd[2] = -1;
        gTlsCap.dirfd       = -1;
        gTlsCap.owned_dirfd = -1;
        gTlsCap.has_sigmask = 0;
        gTlsCap.spawn_done  = 0;
        gTlsCap.child_pid   = -1;
        gTlsCap.status_fd   = -1;
        gTlsCap.fail_errno  = 0;

        if (sigsetjmp(gTlsCap.jmp, 0) == 0) {
            (void)fn(arg);
        }
        gTlsCap.active = 0;
        if (gTlsCap.owned_dirfd >= 0 && gRealCloseFn) {
            gRealCloseFn(gTlsCap.owned_dirfd);
            gTlsCap.owned_dirfd = -1;
        }

        if (gTlsCap.detached_only) {
            if (gTlsCap.status_fd >= 0 && gRealCloseFn) {
                gRealCloseFn(gTlsCap.status_fd);
            }
            errno = EAGAIN;
            return -1;
        }
        if (gTlsCap.spawn_done && gTlsCap.child_pid > 0) {
            if (ptid && (flags & CLONE_PIDFD)) {
                *(int*)ptid = gTlsCap.status_fd;
            } else if (gTlsCap.status_fd >= 0 && gRealCloseFn) {
                gRealCloseFn(gTlsCap.status_fd);
            }
            return (int)gTlsCap.child_pid;
        }
        if (gTlsCap.status_fd >= 0 && gRealCloseFn) {
            gRealCloseFn(gTlsCap.status_fd);
        }
        errno = gTlsCap.fail_errno ? gTlsCap.fail_errno : EAGAIN;
        return -1;
    }

    if (!gZygoteServerMode && gZygoteSock >= 0 && (flags & CLONE_THREAD) == 0) {
        const char* dbg = getenv("ANDY_KGSL_DEBUG");
        if (dbg && dbg[0] == '1') {
            fprintf(stderr, "[kgsl-dbg] clone() PASSTHROUGH flags=0x%x fn=%p\n", flags, (void*)fn);
            fflush(stderr);
        }
    }
    return real_clone ? real_clone(fn, stack, flags, arg, ptid, tls, ctid) : -1;
}

pid_t fork(void) {
    init_zygote_libc_syms();
    if (!gZygoteServerMode && gZygoteSock >= 0) {
        const char* dbg = getenv("ANDY_KGSL_DEBUG");
        if (dbg && dbg[0] == '1') {
            fprintf(stderr, "[kgsl-dbg] DIRECT fork() called while gZygoteSock=%d!\n", gZygoteSock);
            fflush(stderr);
        }
    }
    return gRealForkFn ? gRealForkFn() : -1;
}

long syscall(long number, ...) {
    init_zygote_libc_syms();
    va_list ap;
    va_start(ap, number);
    long a0 = va_arg(ap, long);
    long a1 = va_arg(ap, long);
    long a2 = va_arg(ap, long);
    long a3 = va_arg(ap, long);
    long a4 = va_arg(ap, long);
    long a5 = va_arg(ap, long);
    va_end(ap);

    if (!gZygoteServerMode && gTlsCap.active && number == SYS_rt_sigaction) {
        if (a2 != 0 && gRealSyscallFn) {
            return gRealSyscallFn(number, a0, 0, a2, a3, a4, a5);
        }
        return 0;
    }

    if (!gZygoteServerMode && gZygoteSock >= 0 && number == SYS_clone3) {
        const char* dbg = getenv("ANDY_KGSL_DEBUG");
        if (dbg && dbg[0] == '1') {
            fprintf(stderr, "[kgsl-dbg] syscall(SYS_clone3) -> ENOSYS (forcing clone() zygote)\n");
            fflush(stderr);
        }
        errno = ENOSYS;
        return -1;
    }

    if (!gZygoteServerMode && number == SYS_waitid && (int)a0 == P_PIDFD && (int)a1 >= 0) {
        int fd = (int)a1;
        struct stat st;
        if (fstat(fd, &st) == 0 && S_ISSOCK(st.st_mode)) {
            siginfo_t* infop   = (siginfo_t*)(uintptr_t)a2;
            int        options = (int)a3;
            void*      ru      = (void*)(uintptr_t)a4;
            int        rflags  = ((options & WNOWAIT) ? MSG_PEEK : 0) |
                                 ((options & WNOHANG) ? MSG_DONTWAIT : 0);
            AndyZygoteExitMsg emsg;
            ssize_t n;
            do {
                n = recv(fd, &emsg, sizeof(emsg), rflags);
            } while (n < 0 && errno == EINTR);

            if (n == (ssize_t)sizeof(emsg)) {
                if (infop) {
                    memset(infop, 0, sizeof(*infop));
                    infop->si_signo  = SIGCHLD;
                    infop->si_code   = emsg.msg_code;
                    infop->si_pid    = emsg.msg_pid;
                    infop->si_status = emsg.msg_status;
                }
                if (ru) {
                    memset(ru, 0, sizeof(struct rusage));
                }
                return 0;
            }
            if (n == 0) {
                errno = ECHILD;
                return -1;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                if (infop) {
                    memset(infop, 0, sizeof(*infop));
                }
                return 0;
            }
            return -1;
        }
    }
    return gRealSyscallFn ? gRealSyscallFn(number, a0, a1, a2, a3, a4, a5) : -1;
}

int _ZN8QProcess13startDetachedEPx(void* self, long long* pid_out) {
    init_zygote_libc_syms();
    static int (*real_start_detached)(void*, long long*) = NULL;
    static int (*real_qprocess_open)(void*, int)         = NULL;
    if (!real_start_detached && gRealLibcDlsym) {
        real_start_detached = (int (*)(void*, long long*))
            gRealLibcDlsym(RTLD_NEXT, "_ZN8QProcess13startDetachedEPx");
    }
    if (!gZygoteServerMode && gZygoteSock >= 0) {
        if (!real_qprocess_open && gRealLibcDlsym) {
            real_qprocess_open = (int (*)(void*, int))
                gRealLibcDlsym(RTLD_DEFAULT, "_ZN8QProcess4openE6QFlagsIN13QIODeviceBase12OpenModeFlagEE");
        }
        if (real_qprocess_open) {
            gTlsCap.detached_only = 1;
            gTlsCap.detached_ok   = 0;
            gTlsCap.detached_pid  = 0;
            (void)real_qprocess_open(self, 0);
            int       ok   = gTlsCap.detached_ok;
            long long dpid = gTlsCap.detached_pid;
            gTlsCap.detached_only = 0;
            gTlsCap.detached_ok   = 0;
            gTlsCap.detached_pid  = 0;
            if (ok && pid_out) {
                *pid_out = dpid;
            }
            return ok;
        }
    }
    return real_start_detached ? real_start_detached(self, pid_out) : 0;
}

// ---------------------------------------------------------------------------
// Qt 6 Single-QRhi Process-Wide Sharing for Basic Render Loop on Qualcomm KGSL
// ---------------------------------------------------------------------------
// On Qualcomm GKI 5.10 (`msm_kgsl.ko` + `a6xx_hwsched`), creating 15+ separate
// `QRhiVulkan` / `VkDevice` (`IOCTL_KGSL_DRAWCTXT_CREATE`) contexts in one multi-window
// Qt Quick shell (`quickshell`) exhausts/races GMU HFI context registration.
// When running on `/dev/kgsl-3d0` with `QSG_RENDER_LOOP=basic` (single GUI render thread),
// returning one shared `QRhi*` with `own = false` from `QSGRhiSupport::createRhi` lets
// Qt 6's native multi-swapchain `QRhiVulkan` drive every `QQuickWindow` / `PanelWindow`
// on ONE hardware Adreno Turnip `VkDevice` (`1` KGSL context, `0` `DRAWCTXT_DESTROY`,
// shared glyph/icon atlas & pipeline cache, 100% zero-copy `zwp_linux_dmabuf_v1`).

typedef struct {
    void*    rhi;
    uint64_t own;
} AndyQtRhiResult;

static void*           gSharedQtRhi      = NULL;
static pthread_mutex_t gSharedQtRhiMutex = PTHREAD_MUTEX_INITIALIZER;

static int should_share_qt_rhi(void) {
    if (gZygoteServerMode || is_hyprland_process()) {
        return 0;
    }
    const char* en = getenv("ANDY_SHARE_QTRHI");
    if (!en || en[0] != '1') {
        return 0;
    }
    const char* loop = getenv("QSG_RENDER_LOOP");
    if (!loop || strcmp(loop, "basic") != 0) {
        return 0;
    }
    return access("/dev/kgsl-3d0", R_OK | W_OK) == 0;
}

AndyQtRhiResult _ZN13QSGRhiSupport9createRhiEP12QQuickWindowP8QSurfaceb(
    void* self,
    void* window,
    void* surface,
    int   forcePreferSw
) {
    init_real_dlsym();
    typedef AndyQtRhiResult (*CreateRhiFn)(void*, void*, void*, int);
    static CreateRhiFn real_fn = NULL;
    if (!real_fn && gRealLibcDlsym) {
        real_fn = (CreateRhiFn)gRealLibcDlsym(
            RTLD_NEXT, "_ZN13QSGRhiSupport9createRhiEP12QQuickWindowP8QSurfaceb");
    }
    AndyQtRhiResult empty = {NULL, 0};
    if (!real_fn) {
        return empty;
    }
    if (!should_share_qt_rhi()) {
        return real_fn(self, window, surface, forcePreferSw);
    }
    pthread_mutex_lock(&gSharedQtRhiMutex);
    if (gSharedQtRhi != NULL) {
        AndyQtRhiResult shared = {gSharedQtRhi, 0};
        pthread_mutex_unlock(&gSharedQtRhiMutex);
        return shared;
    }
    AndyQtRhiResult created = real_fn(self, window, surface, forcePreferSw);
    if (created.rhi != NULL) {
        gSharedQtRhi = created.rhi;
        created.own  = 0;
    }
    pthread_mutex_unlock(&gSharedQtRhiMutex);
    return created;
}

void _ZN13QSGRhiSupport10destroyRhiEP4QRhiRK27QQuickGraphicsConfiguration(
    void*       self,
    void*       rhi,
    const void* config
) {
    init_real_dlsym();
    typedef void (*DestroyRhiFn)(void*, void*, const void*);
    static DestroyRhiFn real_fn = NULL;
    if (!real_fn && gRealLibcDlsym) {
        real_fn = (DestroyRhiFn)gRealLibcDlsym(
            RTLD_NEXT, "_ZN13QSGRhiSupport10destroyRhiEP4QRhiRK27QQuickGraphicsConfiguration");
    }
    if (rhi != NULL && should_share_qt_rhi()) {
        pthread_mutex_lock(&gSharedQtRhiMutex);
        int is_shared = (rhi == gSharedQtRhi);
        pthread_mutex_unlock(&gSharedQtRhiMutex);
        if (is_shared) {
            return;
        }
    }
    if (real_fn) {
        real_fn(self, rhi, config);
    }
}

// ---------------------------------------------------------------------------
// Wayland Nested-Backend Presentation Refresh-Interval Fix (WM-Agnostic)
// ---------------------------------------------------------------------------
// Nested Wayland compositor backends (e.g. Aquamarine CWaylandOutput) emit
// `wp_presentation_feedback.presented(..., refresh = 0, ...)` even when the
// compositor's own `wl_output.mode` advertises a fixed high refresh rate
// (e.g. 90/120/144 Hz). Toolkits such as GTK4 (`GdkFrameClockIdle`) keep their
// 60 Hz (16.67 ms) fallback whenever `refresh == 0`, while VSYNC callbacks
// arrive every 8.33 ms — causing `compute_smooth_frame_time` to alternate
// ~15.4 ms / ~1.3 ms frame intervals (visible vertical-scroll judder).
//
// Intercept `wl_resource_post_event` / `wl_resource_post_event_array` using
// only Wayland's ABI-frozen public interface descriptors (no link dependency
// on libwayland-server): learn the active `wl_output.mode` refresh period in
// nanoseconds and fill `wp_presentation_feedback.presented` when `refresh == 0`.

#define ANDY_WL_CLOSURE_MAX_ARGS 20

typedef struct {
    const char* name;
    const char* signature;
    const void* types;
} AndyWlMessage;

typedef struct {
    const char*          name;
    int                  version;
    int                  method_count;
    const AndyWlMessage* methods;
    int                  event_count;
    const AndyWlMessage* events;
} AndyWlInterface;

typedef union {
    int32_t     i;
    uint32_t    u;
    int32_t     f;
    const char* s;
    void*       o;
    uint32_t    n;
    void*       a;
    int32_t     h;
} AndyWlArgument;

typedef const AndyWlInterface* (*PFN_wl_resource_get_interface)(void* resource);
typedef void (*PFN_wl_resource_post_event_array)(void* resource, uint32_t opcode, AndyWlArgument* args);

static pthread_once_t                   gWlServerSymsOnce       = PTHREAD_ONCE_INIT;
static PFN_wl_resource_get_interface    gRealWlResGetInterface  = NULL;
static PFN_wl_resource_post_event_array gRealWlResPostEventArr  = NULL;
static uint32_t                         gWlOutputRefreshNs      = 0;

static void init_wl_server_syms_once(void) {
    init_real_dlsym();
    if (!gRealLibcDlsym) {
        return;
    }
    gRealWlResGetInterface = (PFN_wl_resource_get_interface)
        gRealLibcDlsym(RTLD_NEXT, "wl_resource_get_interface");
    gRealWlResPostEventArr = (PFN_wl_resource_post_event_array)
        gRealLibcDlsym(RTLD_NEXT, "wl_resource_post_event_array");
    const char* env_mhz = getenv("AQ_WL_REFRESH_MHZ");
    if (env_mhz && env_mhz[0] != '\0') {
        long mhz = strtol(env_mhz, NULL, 10);
        if (mhz >= 20000 && mhz <= 1000000) {
            __atomic_store_n(&gWlOutputRefreshNs, (uint32_t)(1000000000000ULL / (uint64_t)mhz), __ATOMIC_RELAXED);
        }
    }
}

static void init_wl_server_syms(void) {
    pthread_once(&gWlServerSymsOnce, init_wl_server_syms_once);
}

static void andy_patch_wl_event_args(const AndyWlInterface* iface, uint32_t opcode, AndyWlArgument* args) {
    if (!iface || !iface->name || !args) {
        return;
    }
    // wl_output::mode(uint flags, int width, int height, int refresh_mHz) -> opcode 1
    if (opcode == 1 && strcmp(iface->name, "wl_output") == 0) {
        uint32_t flags = args[0].u;
        int32_t  mhz   = args[3].i;
        if ((flags & 1u) != 0 && mhz >= 20000 && mhz <= 1000000) {
            uint32_t ns = (uint32_t)(1000000000000ULL / (uint64_t)mhz);
            __atomic_store_n(&gWlOutputRefreshNs, ns, __ATOMIC_RELAXED);
        }
        return;
    }
    // wp_presentation_feedback::presented(u tv_sec_hi, u tv_sec_lo, u tv_nsec, u refresh, u seq_hi, u seq_lo, u flags) -> opcode 1
    if (opcode == 1 && strcmp(iface->name, "wp_presentation_feedback") == 0) {
        if (args[3].u == 0) {
            uint32_t rns = __atomic_load_n(&gWlOutputRefreshNs, __ATOMIC_RELAXED);
            if (rns != 0) {
                args[3].u = rns;
            }
        }
    }
}

void wl_resource_post_event_array(void* resource, uint32_t opcode, AndyWlArgument* args) {
    init_wl_server_syms();
    if (!gRealWlResPostEventArr) {
        return;
    }
    if (resource && args && gRealWlResGetInterface) {
        const AndyWlInterface* iface = gRealWlResGetInterface(resource);
        if (iface && iface->name && opcode == 1 &&
            (strcmp(iface->name, "wl_output") == 0 ||
             strcmp(iface->name, "wp_presentation_feedback") == 0)) {
            AndyWlArgument copy[ANDY_WL_CLOSURE_MAX_ARGS];
            int count = (strcmp(iface->name, "wl_output") == 0) ? 4 : 7;
            memcpy(copy, args, (size_t)count * sizeof(AndyWlArgument));
            andy_patch_wl_event_args(iface, opcode, copy);
            gRealWlResPostEventArr(resource, opcode, copy);
            return;
        }
    }
    gRealWlResPostEventArr(resource, opcode, args);
}

void wl_resource_post_event(void* resource, uint32_t opcode, ...) {
    init_wl_server_syms();
    if (!gRealWlResPostEventArr || !gRealWlResGetInterface || !resource) {
        return;
    }
    const AndyWlInterface* iface = gRealWlResGetInterface(resource);
    if (!iface || !iface->events || opcode >= (uint32_t)iface->event_count) {
        return;
    }
    const char* sig = iface->events[opcode].signature;
    AndyWlArgument args[ANDY_WL_CLOSURE_MAX_ARGS];
    memset(args, 0, sizeof(args));

    va_list ap;
    va_start(ap, opcode);
    int n = 0;
    if (sig) {
        for (const char* p = sig; *p != '\0' && n < ANDY_WL_CLOSURE_MAX_ARGS; ++p) {
            switch (*p) {
                case 'i': args[n++].i = va_arg(ap, int32_t); break;
                case 'u': args[n++].u = va_arg(ap, uint32_t); break;
                case 'f': args[n++].f = va_arg(ap, int32_t); break;
                case 's': args[n++].s = va_arg(ap, const char*); break;
                case 'o': args[n++].o = va_arg(ap, void*); break;
                case 'n': args[n++].o = va_arg(ap, void*); break; // server-side new_id is struct wl_object*
                case 'a': args[n++].a = va_arg(ap, void*); break;
                case 'h': args[n++].h = va_arg(ap, int32_t); break;
                default: break; // leading version digits and '?' nullable prefix
            }
        }
    }
    va_end(ap);

    andy_patch_wl_event_args(iface, opcode, args);
    gRealWlResPostEventArr(resource, opcode, args);
}
