#ifdef __ANDROID__

#include "pixel_swizzle.hpp"
#include "presentation_backend.hpp"

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <algorithm>
#include <android/hardware_buffer.h>
#include <android/log.h>
#include <android/native_window.h>
#include <array>
#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstring>
#if __has_include(<drm/drm_fourcc.h>)
#include <drm/drm_fourcc.h>
#else
#include <drm_fourcc.h>
#endif
#include <linux/dma-buf.h>
#ifndef DMA_BUF_IOCTL_EXPORT_SYNC_FILE
struct andy_dma_buf_export_sync_file {
    uint32_t flags;
    int32_t  fd;
};
#define ANDY_DMA_BUF_IOCTL_EXPORT_SYNC_FILE _IOWR(DMA_BUF_BASE, 2, struct andy_dma_buf_export_sync_file)
#endif
#include <memory>
#include <mutex>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>

#define VK_USE_PLATFORM_ANDROID_KHR 1
#include <vulkan/vulkan.h>

#ifndef EGL_LINUX_DMA_BUF_EXT
#define EGL_LINUX_DMA_BUF_EXT 0x3270
#define EGL_LINUX_DRM_FOURCC_EXT 0x3271
#define EGL_DMA_BUF_PLANE0_FD_EXT 0x3272
#define EGL_DMA_BUF_PLANE0_OFFSET_EXT 0x3273
#define EGL_DMA_BUF_PLANE0_PITCH_EXT 0x3274
#define EGL_DMA_BUF_PLANE1_FD_EXT 0x3275
#define EGL_DMA_BUF_PLANE1_OFFSET_EXT 0x3276
#define EGL_DMA_BUF_PLANE1_PITCH_EXT 0x3277
#define EGL_DMA_BUF_PLANE2_FD_EXT 0x3278
#define EGL_DMA_BUF_PLANE2_OFFSET_EXT 0x3279
#define EGL_DMA_BUF_PLANE2_PITCH_EXT 0x327A
#endif

#ifndef EGL_DMA_BUF_PLANE3_FD_EXT
#define EGL_DMA_BUF_PLANE3_FD_EXT 0x3440
#define EGL_DMA_BUF_PLANE3_OFFSET_EXT 0x3441
#define EGL_DMA_BUF_PLANE3_PITCH_EXT 0x3442
#define EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT 0x3443
#define EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT 0x3444
#define EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT 0x3445
#define EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT 0x3446
#define EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT 0x3447
#define EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT 0x3448
#define EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT 0x3449
#define EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT 0x344A
#endif

#ifndef EGL_SYNC_NATIVE_FENCE_ANDROID
#define EGL_SYNC_NATIVE_FENCE_ANDROID 0x3144
#define EGL_SYNC_NATIVE_FENCE_FD_ANDROID 0x3145
#define EGL_NO_NATIVE_FENCE_FD_ANDROID (-1)
#endif

#ifndef GL_TEXTURE_EXTERNAL_OES
#define GL_TEXTURE_EXTERNAL_OES 0x8D65
#endif

namespace andy::surface {

namespace {

constexpr const char* kLogTag = "AndySurface";

bool is_supported_drm_format(uint32_t drm_format) {
    switch (drm_format) {
        case DRM_FORMAT_ABGR8888:
        case DRM_FORMAT_XBGR8888:
        case DRM_FORMAT_ARGB8888:
        case DRM_FORMAT_XRGB8888:
            return true;
        default:
            return false;
    }
}

uint64_t steady_now_us() {
    using namespace std::chrono;
    return static_cast<uint64_t>(duration_cast<microseconds>(steady_clock::now().time_since_epoch()).count());
}

struct FrameTelemetry {
    static constexpr size_t kWindow = 120;
    std::array<uint32_t, kWindow> samples_us{};
    size_t   count         = 0;
    uint64_t window_start  = 0;
    uint64_t total_frames  = 0;
    uint64_t cache_hits    = 0;
    uint64_t cache_misses  = 0;

    void record(const char* path_name, uint32_t frame_us, bool cache_hit) {
        if (window_start == 0) {
            window_start = steady_now_us();
        }
        if (cache_hit) {
            cache_hits++;
        } else {
            cache_misses++;
        }
        samples_us[count % kWindow] = frame_us;
        count++;
        total_frames++;

        if (total_frames == 1 || (count >= kWindow && (total_frames % kWindow) == 0)) {
            const size_t n = std::min(count, kWindow);
            std::array<uint32_t, kWindow> sorted{};
            std::copy_n(samples_us.begin(), n, sorted.begin());
            std::sort(sorted.begin(), sorted.begin() + static_cast<std::ptrdiff_t>(n));

            uint64_t sum = 0;
            for (size_t i = 0; i < n; ++i) {
                sum += sorted[i];
            }
            const uint32_t avg_us = static_cast<uint32_t>(sum / n);
            const uint32_t p50_us = sorted[n / 2];
            const uint32_t p95_us = sorted[(n * 95) / 100];

            const uint64_t now        = steady_now_us();
            const uint64_t elapsed_us = now > window_start ? (now - window_start) : 1;
            const double   fps        = (static_cast<double>(n) * 1000000.0) / static_cast<double>(elapsed_us);
            window_start              = now;

            __android_log_print(
                ANDROID_LOG_INFO,
                kLogTag,
                "present_telemetry path=%s total=%llu fps=%.1f avg_us=%u p50_us=%u p95_us=%u cache_hits=%llu cache_misses=%llu",
                path_name,
                static_cast<unsigned long long>(total_frames),
                fps,
                avg_us,
                p50_us,
                p95_us,
                static_cast<unsigned long long>(cache_hits),
                static_cast<unsigned long long>(cache_misses));
        }
    }
};

// ============================================================================
// Primary Presenter: Zero-Copy Adreno 730 Hardware Vulkan Presenter
//
// Directly imports Linux `/dev/dma_heap/system` DMA-BUF FDs into Adreno 730
// via `VK_KHR_external_memory_fd` (`VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT`),
// caches the imported `VkImage`/`VkBuffer` + `VkDeviceMemory` across frames (0 us
// per cached frame), performs hardware `vkCmdBlitImage` (including free silicon
// BGRA<->RGBA swizzle) straight into the 120 Hz `ANativeWindow` `VkSwapchainKHR`,
// and also handles `wl_shm` buffers on the same single Vulkan producer so
// `ANativeWindow` never mixes Vulkan and EGL APIs.
// ============================================================================
struct ZeroCopyVulkanPresenter {
    static constexpr uint32_t kMaxInFlight     = 2;
    static constexpr size_t   kMaxDmabufCache  = 8;

    struct CachedDmabuf {
        ino_t          inode           = 0;
        uint32_t       width           = 0;
        uint32_t       height          = 0;
        uint32_t       drm_format      = 0;
        uint32_t       stride          = 0;
        uint32_t       offset          = 0;
        uint64_t       last_used       = 0;
        uint64_t       last_submit_seq = 0;
        bool           is_image        = false;
        VkImage        image           = VK_NULL_HANDLE;
        VkBuffer       buffer          = VK_NULL_HANDLE;
        VkDeviceMemory memory          = VK_NULL_HANDLE;
        VkFormat       vk_format       = VK_FORMAT_R8G8B8A8_UNORM;
        bool           layout_ready    = false;
    };

    struct FrameSlot {
        VkCommandBuffer cmd               = VK_NULL_HANDLE;
        VkSemaphore     image_available   = VK_NULL_HANDLE;
        VkSemaphore     acquire_sem       = VK_NULL_HANDLE;
        VkSemaphore     release_sem       = VK_NULL_HANDLE;
        VkFence         in_flight_fence   = VK_NULL_HANDLE;
        bool            fence_submitted   = false;
        bool            fence_needs_reset = false;
        uint64_t        submit_seq        = 0;

        // Per-slot staging resources so CPU memcpy / transfer commands never race with in-flight GPU work
        VkBuffer        shm_buf           = VK_NULL_HANDLE;
        VkDeviceMemory  shm_mem           = VK_NULL_HANDLE;
        void*           shm_mapped        = nullptr;
        size_t          shm_size          = 0;
        VkImage         staging_img       = VK_NULL_HANDLE;
        VkDeviceMemory  staging_img_mem   = VK_NULL_HANDLE;
        uint32_t        staging_w         = 0;
        uint32_t        staging_h         = 0;
        VkFormat        staging_img_fmt   = VK_FORMAT_UNDEFINED;
    };

    VkInstance       instance          = VK_NULL_HANDLE;
    VkPhysicalDevice phys_device       = VK_NULL_HANDLE;
    VkDevice         device            = VK_NULL_HANDLE;
    VkQueue          queue             = VK_NULL_HANDLE;
    uint32_t         queue_family      = 0;
    VkCommandPool    cmd_pool          = VK_NULL_HANDLE;
    VkPhysicalDeviceMemoryProperties mem_props{};

    PFN_vkGetMemoryFdPropertiesKHR pfn_get_mem_fd_props   = nullptr;
    PFN_vkImportSemaphoreFdKHR     pfn_import_sem_fd      = nullptr;
    PFN_vkGetSemaphoreFdKHR        pfn_get_sem_fd         = nullptr;
    bool                           has_ext_mem_fd         = false;
    bool                           has_ext_sem_fd         = false;
    bool                           linear_rgba_blit_src   = false;
    bool                           linear_bgra_blit_src   = false;

    VkSurfaceKHR             surface          = VK_NULL_HANDLE;
    VkSwapchainKHR           swapchain        = VK_NULL_HANDLE;
    VkExtent2D               swap_extent{0, 0};
    VkFormat                 swap_format      = VK_FORMAT_R8G8B8A8_UNORM;
    std::vector<VkImage>     swap_images;
    std::vector<VkSemaphore> render_finished_per_image;
    std::atomic<bool>        swapchain_dirty{false};

    std::array<FrameSlot, kMaxInFlight> slots{};
    uint32_t                            slot_idx             = 0;
    uint64_t                            use_seq              = 0;
    uint64_t                            submit_seq           = 0;
    uint64_t                            completed_submit_seq = 0;
    std::vector<CachedDmabuf>           dmabuf_cache;
    std::vector<CachedDmabuf>           retired_dmabufs;

    bool           init_attempted  = false;
    bool           usable          = false;
    FrameTelemetry telemetry{};

    static VkFormat drm_to_vk_format(uint32_t drm_format) {
        switch (drm_format) {
            case DRM_FORMAT_ARGB8888:
            case DRM_FORMAT_XRGB8888:
                return VK_FORMAT_B8G8R8A8_UNORM;
            case DRM_FORMAT_ABGR8888:
            case DRM_FORMAT_XBGR8888:
            default:
                return VK_FORMAT_R8G8B8A8_UNORM;
        }
    }

    static VkFormat shm_to_vk_format(uint32_t shm_format) {
        switch (shm_format) {
            case kWlShmFormatArgb8888:
            case kWlShmFormatXrgb8888:
                return VK_FORMAT_B8G8R8A8_UNORM;
            case kWlShmFormatAbgr8888:
            case kWlShmFormatXbgr8888:
            default:
                return VK_FORMAT_R8G8B8A8_UNORM;
        }
    }

    int32_t find_memory_type(uint32_t type_bits, VkMemoryPropertyFlags required_flags) const {
        for (uint32_t i = 0; i < mem_props.memoryTypeCount; ++i) {
            if ((type_bits & (1U << i)) &&
                (mem_props.memoryTypes[i].propertyFlags & required_flags) == required_flags) {
                return static_cast<int32_t>(i);
            }
        }
        return -1;
    }

    bool ensure_device() {
        if (init_attempted) {
            return usable;
        }
        init_attempted = true;

        VkApplicationInfo app{};
        app.sType            = VK_STRUCTURE_TYPE_APPLICATION_INFO;
        app.pApplicationName = "AndySurface";
        app.apiVersion       = VK_API_VERSION_1_1;

        const char* inst_exts[] = {
            VK_KHR_SURFACE_EXTENSION_NAME,
            VK_KHR_ANDROID_SURFACE_EXTENSION_NAME,
        };
        VkInstanceCreateInfo ici{};
        ici.sType                   = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
        ici.pApplicationInfo        = &app;
        ici.enabledExtensionCount   = 2;
        ici.ppEnabledExtensionNames = inst_exts;

        if (vkCreateInstance(&ici, nullptr, &instance) != VK_SUCCESS || instance == VK_NULL_HANDLE) {
            __android_log_print(ANDROID_LOG_WARN, kLogTag, "Vulkan: vkCreateInstance failed, falling back to EGL");
            return false;
        }

        uint32_t phys_count = 0;
        if (vkEnumeratePhysicalDevices(instance, &phys_count, nullptr) != VK_SUCCESS || phys_count == 0) {
            shutdown();
            return false;
        }
        std::vector<VkPhysicalDevice> phys_list(phys_count);
        vkEnumeratePhysicalDevices(instance, &phys_count, phys_list.data());
        phys_device = phys_list[0];

        VkPhysicalDeviceProperties props{};
        vkGetPhysicalDeviceProperties(phys_device, &props);
        vkGetPhysicalDeviceMemoryProperties(phys_device, &mem_props);

        uint32_t qf_count = 0;
        vkGetPhysicalDeviceQueueFamilyProperties(phys_device, &qf_count, nullptr);
        std::vector<VkQueueFamilyProperties> qfs(qf_count);
        vkGetPhysicalDeviceQueueFamilyProperties(phys_device, &qf_count, qfs.data());
        bool found_qf = false;
        for (uint32_t i = 0; i < qf_count; ++i) {
            // Vulkan 1.1 spec guarantees any VK_QUEUE_GRAPHICS_BIT family supports transfer ops,
            // even when drivers (such as Qualcomm Adreno) omit the redundant VK_QUEUE_TRANSFER_BIT flag.
            if ((qfs[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) != 0) {
                queue_family = i;
                found_qf     = true;
                break;
            }
        }
        if (!found_qf) {
            __android_log_print(ANDROID_LOG_WARN, kLogTag, "Vulkan: no graphics queue family found (count=%u)", qf_count);
            shutdown();
            init_attempted = true;
            return false;
        }

        uint32_t ext_count = 0;
        vkEnumerateDeviceExtensionProperties(phys_device, nullptr, &ext_count, nullptr);
        std::vector<VkExtensionProperties> exts(ext_count);
        vkEnumerateDeviceExtensionProperties(phys_device, nullptr, &ext_count, exts.data());

        bool has_swapchain = false;
        bool has_dmabuf    = false;
        for (const auto& e : exts) {
            if (std::strcmp(e.extensionName, VK_KHR_SWAPCHAIN_EXTENSION_NAME) == 0) has_swapchain = true;
            if (std::strcmp(e.extensionName, VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME) == 0) has_ext_mem_fd = true;
            if (std::strcmp(e.extensionName, VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME) == 0) has_dmabuf = true;
            if (std::strcmp(e.extensionName, VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME) == 0) has_ext_sem_fd = true;
        }
        if (!has_swapchain || !has_ext_mem_fd) {
            __android_log_print(
                ANDROID_LOG_WARN,
                kLogTag,
                "Vulkan: missing required extensions (swapchain=%d ext_mem_fd=%d)",
                has_swapchain,
                has_ext_mem_fd);
            shutdown();
            init_attempted = true;
            return false;
        }

        std::vector<const char*> dev_exts;
        dev_exts.push_back(VK_KHR_SWAPCHAIN_EXTENSION_NAME);
        dev_exts.push_back(VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME);
        if (has_dmabuf) dev_exts.push_back(VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME);
        if (has_ext_sem_fd) dev_exts.push_back(VK_KHR_EXTERNAL_SEMAPHORE_FD_EXTENSION_NAME);

        const float prio = 1.0f;
        VkDeviceQueueCreateInfo qci{};
        qci.sType            = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
        qci.queueFamilyIndex = queue_family;
        qci.queueCount       = 1;
        qci.pQueuePriorities = &prio;

        VkDeviceCreateInfo dci{};
        dci.sType                   = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
        dci.queueCreateInfoCount    = 1;
        dci.pQueueCreateInfos       = &qci;
        dci.enabledExtensionCount   = static_cast<uint32_t>(dev_exts.size());
        dci.ppEnabledExtensionNames = dev_exts.data();

        if (vkCreateDevice(phys_device, &dci, nullptr, &device) != VK_SUCCESS || device == VK_NULL_HANDLE) {
            __android_log_print(ANDROID_LOG_WARN, kLogTag, "Vulkan: vkCreateDevice failed");
            shutdown();
            init_attempted = true;
            return false;
        }
        vkGetDeviceQueue(device, queue_family, 0, &queue);

        pfn_get_mem_fd_props =
            reinterpret_cast<PFN_vkGetMemoryFdPropertiesKHR>(vkGetDeviceProcAddr(device, "vkGetMemoryFdPropertiesKHR"));
        pfn_import_sem_fd =
            reinterpret_cast<PFN_vkImportSemaphoreFdKHR>(vkGetDeviceProcAddr(device, "vkImportSemaphoreFdKHR"));
        pfn_get_sem_fd =
            reinterpret_cast<PFN_vkGetSemaphoreFdKHR>(vkGetDeviceProcAddr(device, "vkGetSemaphoreFdKHR"));
        if (!pfn_get_mem_fd_props) {
            __android_log_print(ANDROID_LOG_WARN, kLogTag, "Vulkan: missing vkGetMemoryFdPropertiesKHR");
            shutdown();
            init_attempted = true;
            return false;
        }

        VkFormatProperties fp_rgba{}, fp_bgra{};
        vkGetPhysicalDeviceFormatProperties(phys_device, VK_FORMAT_R8G8B8A8_UNORM, &fp_rgba);
        vkGetPhysicalDeviceFormatProperties(phys_device, VK_FORMAT_B8G8R8A8_UNORM, &fp_bgra);
        linear_rgba_blit_src = (fp_rgba.linearTilingFeatures & VK_FORMAT_FEATURE_BLIT_SRC_BIT) != 0;
        linear_bgra_blit_src = (fp_bgra.linearTilingFeatures & VK_FORMAT_FEATURE_BLIT_SRC_BIT) != 0;

        VkCommandPoolCreateInfo cpci{};
        cpci.sType            = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
        cpci.flags            = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT;
        cpci.queueFamilyIndex = queue_family;
        if (vkCreateCommandPool(device, &cpci, nullptr, &cmd_pool) != VK_SUCCESS) {
            shutdown();
            return false;
        }

        VkCommandBuffer cmds[kMaxInFlight]{};
        VkCommandBufferAllocateInfo cbai{};
        cbai.sType              = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        cbai.commandPool        = cmd_pool;
        cbai.level              = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
        cbai.commandBufferCount = kMaxInFlight;
        if (vkAllocateCommandBuffers(device, &cbai, cmds) != VK_SUCCESS) {
            shutdown();
            return false;
        }

        VkSemaphoreCreateInfo sci{};
        sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;

        VkExportSemaphoreCreateInfo esci{};
        esci.sType       = VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO;
        esci.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;

        VkSemaphoreCreateInfo rel_sci{};
        rel_sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
        rel_sci.pNext = &esci;

        VkFenceCreateInfo fci{};
        fci.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
        fci.flags = 0;

        for (uint32_t i = 0; i < kMaxInFlight; ++i) {
            slots[i].cmd = cmds[i];
            if (vkCreateSemaphore(device, &sci, nullptr, &slots[i].image_available) != VK_SUCCESS ||
                vkCreateFence(device, &fci, nullptr, &slots[i].in_flight_fence) != VK_SUCCESS) {
                shutdown();
                return false;
            }
            if (has_ext_sem_fd && pfn_import_sem_fd) {
                (void)vkCreateSemaphore(device, &sci, nullptr, &slots[i].acquire_sem);
            }
            if (has_ext_sem_fd && pfn_get_sem_fd) {
                (void)vkCreateSemaphore(device, &rel_sci, nullptr, &slots[i].release_sem);
            }
        }

        usable = true;
        __android_log_print(
            ANDROID_LOG_INFO,
            kLogTag,
            "Vulkan zero-copy presenter ready on %s (API %u.%u.%u, ext_mem_fd=%d sem_fd=%d linear_blit=%d/%d)",
            props.deviceName,
            VK_VERSION_MAJOR(props.apiVersion),
            VK_VERSION_MINOR(props.apiVersion),
            VK_VERSION_PATCH(props.apiVersion),
            has_ext_mem_fd,
            has_ext_sem_fd,
            linear_rgba_blit_src,
            linear_bgra_blit_src);
        return true;
    }

    void destroy_dmabuf_entry(CachedDmabuf& e) {
        if (device == VK_NULL_HANDLE) {
            return;
        }
        if (e.image != VK_NULL_HANDLE) {
            vkDestroyImage(device, e.image, nullptr);
            e.image = VK_NULL_HANDLE;
        }
        if (e.buffer != VK_NULL_HANDLE) {
            vkDestroyBuffer(device, e.buffer, nullptr);
            e.buffer = VK_NULL_HANDLE;
        }
        if (e.memory != VK_NULL_HANDLE) {
            vkFreeMemory(device, e.memory, nullptr);
            e.memory = VK_NULL_HANDLE;
        }
    }

    void mark_swapchain_dirty() {
        swapchain_dirty.store(true, std::memory_order_release);
    }

    void reap_retired_dmabufs() {
        auto it = retired_dmabufs.begin();
        while (it != retired_dmabufs.end()) {
            if (it->last_submit_seq <= completed_submit_seq) {
                destroy_dmabuf_entry(*it);
                it = retired_dmabufs.erase(it);
            } else {
                ++it;
            }
        }
    }

    bool wait_slot_fence(FrameSlot& slot) {
        if (!slot.fence_submitted) {
            return true;
        }
        if (vkWaitForFences(device, 1, &slot.in_flight_fence, VK_TRUE, UINT64_MAX) != VK_SUCCESS) {
            return false;
        }
        slot.fence_submitted   = false;
        slot.fence_needs_reset = true;
        if (slot.submit_seq > completed_submit_seq) {
            completed_submit_seq = slot.submit_seq;
        }
        reap_retired_dmabufs();
        return true;
    }

    void wait_all_in_flight_fences() {
        for (auto& s : slots) {
            if (s.fence_submitted && s.in_flight_fence != VK_NULL_HANDLE) {
                (void)wait_slot_fence(s);
            }
        }
    }

    void evict_dmabuf(const DmabufDescriptor& desc) {
        if (device == VK_NULL_HANDLE || desc.num_planes == 0 || desc.planes[0].fd < 0) {
            return;
        }
        struct stat st {};
        if (fstat(desc.planes[0].fd, &st) != 0) {
            return;
        }
        const uint32_t stride = desc.planes[0].stride;
        const uint32_t offset = desc.planes[0].offset;
        for (auto it = dmabuf_cache.begin(); it != dmabuf_cache.end();) {
            if (it->inode == st.st_ino && it->width == desc.width && it->height == desc.height &&
                it->drm_format == desc.format && it->stride == stride && it->offset == offset) {
                if (it->last_submit_seq <= completed_submit_seq) {
                    destroy_dmabuf_entry(*it);
                } else {
                    retired_dmabufs.push_back(*it);
                }
                it = dmabuf_cache.erase(it);
            } else {
                ++it;
            }
        }
        reap_retired_dmabufs();
    }

    void clear_dmabuf_cache() {
        for (auto& e : dmabuf_cache) {
            destroy_dmabuf_entry(e);
        }
        dmabuf_cache.clear();
        for (auto& e : retired_dmabufs) {
            destroy_dmabuf_entry(e);
        }
        retired_dmabufs.clear();
    }

    void destroy_slot_staging(FrameSlot& slot) {
        if (device == VK_NULL_HANDLE) {
            return;
        }
        if (slot.staging_img != VK_NULL_HANDLE) {
            vkDestroyImage(device, slot.staging_img, nullptr);
            slot.staging_img = VK_NULL_HANDLE;
        }
        if (slot.staging_img_mem != VK_NULL_HANDLE) {
            vkFreeMemory(device, slot.staging_img_mem, nullptr);
            slot.staging_img_mem = VK_NULL_HANDLE;
        }
        slot.staging_w       = 0;
        slot.staging_h       = 0;
        slot.staging_img_fmt = VK_FORMAT_UNDEFINED;

        if (slot.shm_mapped && slot.shm_mem != VK_NULL_HANDLE) {
            vkUnmapMemory(device, slot.shm_mem);
            slot.shm_mapped = nullptr;
        }
        if (slot.shm_buf != VK_NULL_HANDLE) {
            vkDestroyBuffer(device, slot.shm_buf, nullptr);
            slot.shm_buf = VK_NULL_HANDLE;
        }
        if (slot.shm_mem != VK_NULL_HANDLE) {
            vkFreeMemory(device, slot.shm_mem, nullptr);
            slot.shm_mem = VK_NULL_HANDLE;
        }
        slot.shm_size = 0;
    }

    void destroy_swapchain_only() {
        if (device != VK_NULL_HANDLE) {
            vkDeviceWaitIdle(device);
            for (auto& sem : render_finished_per_image) {
                if (sem != VK_NULL_HANDLE) {
                    vkDestroySemaphore(device, sem, nullptr);
                }
            }
            render_finished_per_image.clear();
            if (swapchain != VK_NULL_HANDLE) {
                vkDestroySwapchainKHR(device, swapchain, nullptr);
                swapchain = VK_NULL_HANDLE;
            }
        }
        swap_images.clear();
        swap_extent = {0, 0};
        swapchain_dirty.store(false, std::memory_order_release);
    }

    void destroy_window_surface() {
        destroy_swapchain_only();
        clear_dmabuf_cache();
        if (instance != VK_NULL_HANDLE && surface != VK_NULL_HANDLE) {
            vkDestroySurfaceKHR(instance, surface, nullptr);
            surface = VK_NULL_HANDLE;
        }
    }

    void shutdown() {
        destroy_window_surface();
        if (device != VK_NULL_HANDLE) {
            vkDeviceWaitIdle(device);
            for (auto& s : slots) {
                destroy_slot_staging(s);
                if (s.image_available != VK_NULL_HANDLE) vkDestroySemaphore(device, s.image_available, nullptr);
                if (s.acquire_sem != VK_NULL_HANDLE) vkDestroySemaphore(device, s.acquire_sem, nullptr);
                if (s.release_sem != VK_NULL_HANDLE) vkDestroySemaphore(device, s.release_sem, nullptr);
                if (s.in_flight_fence != VK_NULL_HANDLE) vkDestroyFence(device, s.in_flight_fence, nullptr);
                s = FrameSlot{};
            }
            if (cmd_pool != VK_NULL_HANDLE) {
                vkDestroyCommandPool(device, cmd_pool, nullptr);
                cmd_pool = VK_NULL_HANDLE;
            }
            vkDestroyDevice(device, nullptr);
            device = VK_NULL_HANDLE;
        }
        if (instance != VK_NULL_HANDLE) {
            vkDestroyInstance(instance, nullptr);
            instance = VK_NULL_HANDLE;
        }
        phys_device    = VK_NULL_HANDLE;
        queue          = VK_NULL_HANDLE;
        usable         = false;
        init_attempted = false;
    }

    bool ensure_swapchain(ANativeWindow* window) {
        if (!ensure_device() || !window) {
            return false;
        }
        if (surface == VK_NULL_HANDLE) {
            VkAndroidSurfaceCreateInfoKHR asci{};
            asci.sType  = VK_STRUCTURE_TYPE_ANDROID_SURFACE_CREATE_INFO_KHR;
            asci.window = window;
            if (vkCreateAndroidSurfaceKHR(instance, &asci, nullptr, &surface) != VK_SUCCESS) {
                __android_log_print(ANDROID_LOG_ERROR, kLogTag, "Vulkan: vkCreateAndroidSurfaceKHR failed");
                return false;
            }
        }
        if (swapchain != VK_NULL_HANDLE && swapchain_dirty.exchange(false, std::memory_order_acq_rel)) {
            destroy_swapchain_only();
        }
        if (swapchain != VK_NULL_HANDLE) {
            return true;
        }

        VkBool32 supported = VK_FALSE;
        if (vkGetPhysicalDeviceSurfaceSupportKHR(phys_device, queue_family, surface, &supported) != VK_SUCCESS ||
            supported != VK_TRUE) {
            return false;
        }

        VkSurfaceCapabilitiesKHR caps{};
        if (vkGetPhysicalDeviceSurfaceCapabilitiesKHR(phys_device, surface, &caps) != VK_SUCCESS) {
            return false;
        }

        VkExtent2D extent = caps.currentExtent;
        if (extent.width == 0xFFFFFFFFU || extent.width == 0 || extent.height == 0) {
            const int32_t w = ANativeWindow_getWidth(window);
            const int32_t h = ANativeWindow_getHeight(window);
            extent.width    = w > 0 ? static_cast<uint32_t>(w) : 1080U;
            extent.height   = h > 0 ? static_cast<uint32_t>(h) : 2412U;
        }
        extent.width  = std::clamp(extent.width, caps.minImageExtent.width, caps.maxImageExtent.width);
        extent.height = std::clamp(extent.height, caps.minImageExtent.height, caps.maxImageExtent.height);
        if (extent.width == 0 || extent.height == 0) {
            return false;
        }

        uint32_t fmt_count = 0;
        vkGetPhysicalDeviceSurfaceFormatsKHR(phys_device, surface, &fmt_count, nullptr);
        if (fmt_count == 0) {
            return false;
        }
        std::vector<VkSurfaceFormatKHR> fmts(fmt_count);
        vkGetPhysicalDeviceSurfaceFormatsKHR(phys_device, surface, &fmt_count, fmts.data());
        VkSurfaceFormatKHR chosen_fmt = fmts[0];
        for (const auto& f : fmts) {
            if (f.format == VK_FORMAT_R8G8B8A8_UNORM && f.colorSpace == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR) {
                chosen_fmt = f;
                break;
            }
        }

        uint32_t pm_count = 0;
        vkGetPhysicalDeviceSurfacePresentModesKHR(phys_device, surface, &pm_count, nullptr);
        std::vector<VkPresentModeKHR> pms(pm_count);
        if (pm_count > 0) {
            vkGetPhysicalDeviceSurfacePresentModesKHR(phys_device, surface, &pm_count, pms.data());
        }
        // Use FIFO for tear-free, uniform 120 Hz VSYNC frame pacing during vertical scrolling
        // (MAILBOX can drop/replace frames unevenly and cause visible micro-stutter).
        VkPresentModeKHR chosen_pm = VK_PRESENT_MODE_FIFO_KHR;
        (void)pms;

        uint32_t image_count = std::max(caps.minImageCount, 3U);
        if (caps.maxImageCount > 0 && image_count > caps.maxImageCount) {
            image_count = caps.maxImageCount;
        }

        VkCompositeAlphaFlagBitsKHR comp_alpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR;
        if (!(caps.supportedCompositeAlpha & VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR)) {
            comp_alpha = VK_COMPOSITE_ALPHA_INHERIT_BIT_KHR;
        }

        const VkSurfaceTransformFlagBitsKHR pre_transform =
            (caps.supportedTransforms & VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR)
                ? VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR
                : caps.currentTransform;

        VkSwapchainCreateInfoKHR swci{};
        swci.sType                 = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR;
        swci.surface               = surface;
        swci.minImageCount         = image_count;
        swci.imageFormat           = chosen_fmt.format;
        swci.imageColorSpace       = chosen_fmt.colorSpace;
        swci.imageExtent           = extent;
        swci.imageArrayLayers      = 1;
        swci.imageUsage            = VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        swci.imageSharingMode      = VK_SHARING_MODE_EXCLUSIVE;
        swci.preTransform          = pre_transform;
        swci.compositeAlpha        = comp_alpha;
        swci.presentMode           = chosen_pm;
        swci.clipped               = VK_TRUE;
        swci.oldSwapchain          = VK_NULL_HANDLE;

        if (vkCreateSwapchainKHR(device, &swci, nullptr, &swapchain) != VK_SUCCESS) {
            __android_log_print(ANDROID_LOG_ERROR, kLogTag, "Vulkan: vkCreateSwapchainKHR failed");
            return false;
        }

        uint32_t actual_imgs = 0;
        vkGetSwapchainImagesKHR(device, swapchain, &actual_imgs, nullptr);
        swap_images.resize(actual_imgs);
        vkGetSwapchainImagesKHR(device, swapchain, &actual_imgs, swap_images.data());

        render_finished_per_image.resize(actual_imgs, VK_NULL_HANDLE);
        VkSemaphoreCreateInfo sci{};
        sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
        for (uint32_t i = 0; i < actual_imgs; ++i) {
            if (vkCreateSemaphore(device, &sci, nullptr, &render_finished_per_image[i]) != VK_SUCCESS) {
                destroy_swapchain_only();
                return false;
            }
        }

        swap_extent = extent;
        swap_format = chosen_fmt.format;
        swapchain_dirty.store(false, std::memory_order_release);

        __android_log_print(
            ANDROID_LOG_INFO,
            kLogTag,
            "Vulkan swapchain created %ux%u imgs=%u fmt=%d mode=%d",
            swap_extent.width,
            swap_extent.height,
            actual_imgs,
            static_cast<int>(swap_format),
            static_cast<int>(chosen_pm));
        return true;
    }

    bool ensure_staging_image(FrameSlot& slot, uint32_t width, uint32_t height, VkFormat fmt) {
        if (slot.staging_img != VK_NULL_HANDLE && slot.staging_w == width && slot.staging_h == height &&
            slot.staging_img_fmt == fmt) {
            return true;
        }
        if (slot.staging_img != VK_NULL_HANDLE) {
            vkDestroyImage(device, slot.staging_img, nullptr);
            slot.staging_img = VK_NULL_HANDLE;
        }
        if (slot.staging_img_mem != VK_NULL_HANDLE) {
            vkFreeMemory(device, slot.staging_img_mem, nullptr);
            slot.staging_img_mem = VK_NULL_HANDLE;
        }
        slot.staging_w       = 0;
        slot.staging_h       = 0;
        slot.staging_img_fmt = VK_FORMAT_UNDEFINED;

        VkImageCreateInfo ici{};
        ici.sType         = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        ici.imageType     = VK_IMAGE_TYPE_2D;
        ici.format        = fmt;
        ici.extent        = {width, height, 1};
        ici.mipLevels     = 1;
        ici.arrayLayers   = 1;
        ici.samples       = VK_SAMPLE_COUNT_1_BIT;
        ici.tiling        = VK_IMAGE_TILING_OPTIMAL;
        ici.usage         = VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
        ici.sharingMode   = VK_SHARING_MODE_EXCLUSIVE;
        ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        if (vkCreateImage(device, &ici, nullptr, &slot.staging_img) != VK_SUCCESS) {
            return false;
        }
        VkMemoryRequirements req{};
        vkGetImageMemoryRequirements(device, slot.staging_img, &req);
        const int32_t mem_idx = find_memory_type(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (mem_idx < 0) {
            vkDestroyImage(device, slot.staging_img, nullptr);
            slot.staging_img = VK_NULL_HANDLE;
            return false;
        }
        VkMemoryAllocateInfo mai{};
        mai.sType           = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.allocationSize  = req.size;
        mai.memoryTypeIndex = static_cast<uint32_t>(mem_idx);
        if (vkAllocateMemory(device, &mai, nullptr, &slot.staging_img_mem) != VK_SUCCESS ||
            vkBindImageMemory(device, slot.staging_img, slot.staging_img_mem, 0) != VK_SUCCESS) {
            vkDestroyImage(device, slot.staging_img, nullptr);
            if (slot.staging_img_mem != VK_NULL_HANDLE) vkFreeMemory(device, slot.staging_img_mem, nullptr);
            slot.staging_img     = VK_NULL_HANDLE;
            slot.staging_img_mem = VK_NULL_HANDLE;
            return false;
        }
        slot.staging_w       = width;
        slot.staging_h       = height;
        slot.staging_img_fmt = fmt;
        return true;
    }

    bool ensure_shm_buffer(FrameSlot& slot, size_t required_bytes) {
        if (slot.shm_buf != VK_NULL_HANDLE && slot.shm_size >= required_bytes) {
            return true;
        }
        if (slot.shm_mapped && slot.shm_mem != VK_NULL_HANDLE) {
            vkUnmapMemory(device, slot.shm_mem);
            slot.shm_mapped = nullptr;
        }
        if (slot.shm_buf != VK_NULL_HANDLE) {
            vkDestroyBuffer(device, slot.shm_buf, nullptr);
            slot.shm_buf = VK_NULL_HANDLE;
        }
        if (slot.shm_mem != VK_NULL_HANDLE) {
            vkFreeMemory(device, slot.shm_mem, nullptr);
            slot.shm_mem = VK_NULL_HANDLE;
        }
        slot.shm_size = 0;

        VkBufferCreateInfo bci{};
        bci.sType       = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        bci.size        = required_bytes;
        bci.usage       = VK_BUFFER_USAGE_TRANSFER_SRC_BIT;
        bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (vkCreateBuffer(device, &bci, nullptr, &slot.shm_buf) != VK_SUCCESS) {
            return false;
        }
        VkMemoryRequirements req{};
        vkGetBufferMemoryRequirements(device, slot.shm_buf, &req);
        const int32_t mem_idx = find_memory_type(
            req.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        if (mem_idx < 0) {
            vkDestroyBuffer(device, slot.shm_buf, nullptr);
            slot.shm_buf = VK_NULL_HANDLE;
            return false;
        }
        VkMemoryAllocateInfo mai{};
        mai.sType           = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.allocationSize  = req.size;
        mai.memoryTypeIndex = static_cast<uint32_t>(mem_idx);
        if (vkAllocateMemory(device, &mai, nullptr, &slot.shm_mem) != VK_SUCCESS ||
            vkBindBufferMemory(device, slot.shm_buf, slot.shm_mem, 0) != VK_SUCCESS ||
            vkMapMemory(device, slot.shm_mem, 0, required_bytes, 0, &slot.shm_mapped) != VK_SUCCESS) {
            destroy_slot_staging(slot);
            return false;
        }
        slot.shm_size = required_bytes;
        return true;
    }

    CachedDmabuf* get_or_import_dmabuf(const DmabufDescriptor& desc, bool* out_cache_hit) {
        *out_cache_hit = false;
        if (desc.num_planes != 1 || desc.planes[0].fd < 0 || desc.width == 0 || desc.height == 0) {
            return nullptr;
        }
        const uint64_t mod = desc.planes[0].modifier;
        if (mod != DRM_FORMAT_MOD_LINEAR && mod != DRM_FORMAT_MOD_INVALID) {
            return nullptr;
        }
        struct stat st {};
        if (fstat(desc.planes[0].fd, &st) != 0) {
            return nullptr;
        }

        const uint32_t stride = desc.planes[0].stride;
        const uint32_t offset = desc.planes[0].offset;
        for (auto& e : dmabuf_cache) {
            if (e.inode == st.st_ino && e.width == desc.width && e.height == desc.height &&
                e.drm_format == desc.format && e.stride == stride && e.offset == offset) {
                e.last_used    = ++use_seq;
                *out_cache_hit = true;
                return &e;
            }
        }

        const VkFormat vk_fmt     = drm_to_vk_format(desc.format);
        const bool     can_img    = (vk_fmt == VK_FORMAT_B8G8R8A8_UNORM) ? linear_bgra_blit_src : linear_rgba_blit_src;
        const size_t   total_size = static_cast<size_t>(offset) + static_cast<size_t>(stride) * static_cast<size_t>(desc.height);

        VkMemoryFdPropertiesKHR fd_props{};
        fd_props.sType = VK_STRUCTURE_TYPE_MEMORY_FD_PROPERTIES_KHR;
        if (pfn_get_mem_fd_props(device, VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT, desc.planes[0].fd, &fd_props) !=
            VK_SUCCESS) {
            return nullptr;
        }

        CachedDmabuf entry{};
        entry.inode      = st.st_ino;
        entry.width      = desc.width;
        entry.height     = desc.height;
        entry.drm_format = desc.format;
        entry.stride     = stride;
        entry.offset     = offset;
        entry.vk_format  = vk_fmt;
        entry.last_used  = ++use_seq;

        // Try direct linear VkImage import first (matches Adreno 730 64-byte rowPitch -> 1-pass hardware vkCmdBlitImage!).
        if (can_img && offset == 0) {
            VkExternalMemoryImageCreateInfo ext_img{};
            ext_img.sType       = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO;
            ext_img.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;

            VkImageCreateInfo ici{};
            ici.sType         = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
            ici.pNext         = &ext_img;
            ici.imageType     = VK_IMAGE_TYPE_2D;
            ici.format        = vk_fmt;
            ici.extent        = {desc.width, desc.height, 1};
            ici.mipLevels     = 1;
            ici.arrayLayers   = 1;
            ici.samples       = VK_SAMPLE_COUNT_1_BIT;
            ici.tiling        = VK_IMAGE_TILING_LINEAR;
            ici.usage         = VK_IMAGE_USAGE_TRANSFER_SRC_BIT;
            ici.sharingMode   = VK_SHARING_MODE_EXCLUSIVE;
            ici.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;

            VkImage img = VK_NULL_HANDLE;
            if (vkCreateImage(device, &ici, nullptr, &img) == VK_SUCCESS) {
                VkImageSubresource sub{VK_IMAGE_ASPECT_COLOR_BIT, 0, 0};
                VkSubresourceLayout layout{};
                vkGetImageSubresourceLayout(device, img, &sub, &layout);
                VkMemoryRequirements req{};
                vkGetImageMemoryRequirements(device, img, &req);
                const uint32_t valid_bits = req.memoryTypeBits & fd_props.memoryTypeBits;

                if (layout.rowPitch == stride && layout.offset == 0 && total_size >= req.size && valid_bits != 0) {
                    uint32_t mem_idx = 0;
                    while (mem_idx < 32 && !(valid_bits & (1U << mem_idx))) {
                        mem_idx++;
                    }
                    int dup_fd = dup(desc.planes[0].fd);
                    if (dup_fd >= 0) {
                        VkImportMemoryFdInfoKHR imp{};
                        imp.sType      = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR;
                        imp.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
                        imp.fd         = dup_fd;

                        VkMemoryDedicatedAllocateInfo ded{};
                        ded.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO;
                        ded.pNext = &imp;
                        ded.image = img;

                        VkMemoryAllocateInfo mai{};
                        mai.sType           = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
                        mai.pNext           = &ded;
                        mai.allocationSize  = total_size;
                        mai.memoryTypeIndex = mem_idx;

                        VkDeviceMemory mem = VK_NULL_HANDLE;
                        if (vkAllocateMemory(device, &mai, nullptr, &mem) == VK_SUCCESS) {
                            if (vkBindImageMemory(device, img, mem, 0) == VK_SUCCESS) {
                                entry.is_image = true;
                                entry.image    = img;
                                entry.memory   = mem;
                            } else {
                                vkFreeMemory(device, mem, nullptr);
                            }
                        } else {
                            close(dup_fd);
                        }
                    }
                }
                if (!entry.is_image) {
                    vkDestroyImage(device, img, nullptr);
                }
            }
        }

        // Arbitrary-stride zero-copy VkBuffer fallback (still 0 CPU bytes touched!).
        if (!entry.is_image) {
            VkExternalMemoryBufferCreateInfo ext_buf{};
            ext_buf.sType       = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_BUFFER_CREATE_INFO;
            ext_buf.handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;

            VkBufferCreateInfo bci{};
            bci.sType       = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
            bci.pNext       = &ext_buf;
            bci.size        = total_size;
            bci.usage       = VK_BUFFER_USAGE_TRANSFER_SRC_BIT;
            bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;

            VkBuffer buf = VK_NULL_HANDLE;
            if (vkCreateBuffer(device, &bci, nullptr, &buf) != VK_SUCCESS) {
                return nullptr;
            }
            VkMemoryRequirements req{};
            vkGetBufferMemoryRequirements(device, buf, &req);
            const uint32_t valid_bits = req.memoryTypeBits & fd_props.memoryTypeBits;
            if (valid_bits == 0) {
                vkDestroyBuffer(device, buf, nullptr);
                return nullptr;
            }
            uint32_t mem_idx = 0;
            while (mem_idx < 32 && !(valid_bits & (1U << mem_idx))) {
                mem_idx++;
            }
            int dup_fd = dup(desc.planes[0].fd);
            if (dup_fd < 0) {
                vkDestroyBuffer(device, buf, nullptr);
                return nullptr;
            }
            VkImportMemoryFdInfoKHR imp{};
            imp.sType      = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR;
            imp.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
            imp.fd         = dup_fd;

            VkMemoryAllocateInfo mai{};
            mai.sType           = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
            mai.pNext           = &imp;
            mai.allocationSize  = std::max<size_t>(total_size, req.size);
            mai.memoryTypeIndex = mem_idx;

            VkDeviceMemory mem = VK_NULL_HANDLE;
            if (vkAllocateMemory(device, &mai, nullptr, &mem) != VK_SUCCESS) {
                close(dup_fd);
                vkDestroyBuffer(device, buf, nullptr);
                return nullptr;
            }
            if (vkBindBufferMemory(device, buf, mem, 0) != VK_SUCCESS) {
                vkFreeMemory(device, mem, nullptr);
                vkDestroyBuffer(device, buf, nullptr);
                return nullptr;
            }
            entry.is_image = false;
            entry.buffer   = buf;
            entry.memory   = mem;
        }

        if (dmabuf_cache.size() >= kMaxDmabufCache) {
            reap_retired_dmabufs();
            auto oldest = std::min_element(
                dmabuf_cache.begin(),
                dmabuf_cache.end(),
                [](const CachedDmabuf& a, const CachedDmabuf& b) { return a.last_used < b.last_used; });
            if (oldest->last_submit_seq <= completed_submit_seq) {
                destroy_dmabuf_entry(*oldest);
            } else {
                retired_dmabufs.push_back(*oldest);
                if (retired_dmabufs.size() > kMaxDmabufCache * 2) {
                    wait_all_in_flight_fences();
                }
            }
            *oldest = entry;
            return &(*oldest);
        }

        dmabuf_cache.push_back(entry);
        return &dmabuf_cache.back();
    }

    bool submit_and_present(
        ANativeWindow*                                      window,
        FrameSlot&                                          slot,
        int                                                 acquire_fence_fd,
        int*                                                out_release_fence_fd,
        const std::function<void(VkCommandBuffer, VkImage)>& record_copy) {
        if (!ensure_swapchain(window)) {
            return false;
        }
        if (!wait_slot_fence(slot)) {
            return false;
        }

        uint32_t img_idx = 0;
        VkResult acq     = vkAcquireNextImageKHR(
            device, swapchain, 100000000ULL, slot.image_available, VK_NULL_HANDLE, &img_idx);
        if (acq == VK_ERROR_OUT_OF_DATE_KHR) {
            destroy_swapchain_only();
            if (!ensure_swapchain(window)) {
                return false;
            }
            acq = vkAcquireNextImageKHR(
                device, swapchain, 100000000ULL, slot.image_available, VK_NULL_HANDLE, &img_idx);
        }
        if (acq != VK_SUCCESS && acq != VK_SUBOPTIMAL_KHR) {
            return false;
        }
        if (img_idx >= swap_images.size() || img_idx >= render_finished_per_image.size()) {
            return false;
        }
        const bool acq_suboptimal = (acq == VK_SUBOPTIMAL_KHR);

        vkResetCommandBuffer(slot.cmd, 0);

        VkCommandBufferBeginInfo bi{};
        bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
        bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        vkBeginCommandBuffer(slot.cmd, &bi);

        VkImageSubresourceRange rng{VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        VkImageMemoryBarrier to_dst{};
        to_dst.sType            = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        to_dst.oldLayout        = VK_IMAGE_LAYOUT_UNDEFINED;
        to_dst.newLayout        = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        to_dst.srcAccessMask    = 0;
        to_dst.dstAccessMask    = VK_ACCESS_TRANSFER_WRITE_BIT;
        to_dst.image            = swap_images[img_idx];
        to_dst.subresourceRange = rng;
        vkCmdPipelineBarrier(
            slot.cmd,
            VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
            0,
            0,
            nullptr,
            0,
            nullptr,
            1,
            &to_dst);

        record_copy(slot.cmd, swap_images[img_idx]);

        VkImageMemoryBarrier to_present{};
        to_present.sType            = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        to_present.oldLayout        = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        to_present.newLayout        = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
        to_present.srcAccessMask    = VK_ACCESS_TRANSFER_WRITE_BIT;
        to_present.dstAccessMask    = 0;
        to_present.image            = swap_images[img_idx];
        to_present.subresourceRange = rng;
        vkCmdPipelineBarrier(
            slot.cmd,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
            VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
            0,
            0,
            nullptr,
            0,
            nullptr,
            1,
            &to_present);

        vkEndCommandBuffer(slot.cmd);

        VkSemaphore          wait_sems[2]   = {slot.image_available, VK_NULL_HANDLE};
        VkPipelineStageFlags wait_stages[2] = {VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT};
        uint32_t             wait_count     = 1;

        if (acquire_fence_fd >= 0) {
            bool imported = false;
            if (has_ext_sem_fd && pfn_import_sem_fd && slot.acquire_sem != VK_NULL_HANDLE) {
                int dup_acq = dup(acquire_fence_fd);
                if (dup_acq >= 0) {
                    VkImportSemaphoreFdInfoKHR isfi{};
                    isfi.sType      = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR;
                    isfi.semaphore  = slot.acquire_sem;
                    isfi.flags      = VK_SEMAPHORE_IMPORT_TEMPORARY_BIT;
                    isfi.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
                    isfi.fd         = dup_acq;
                    if (pfn_import_sem_fd(device, &isfi) == VK_SUCCESS) {
                        wait_sems[wait_count++] = slot.acquire_sem;
                        imported                = true;
                    } else {
                        close(dup_acq);
                    }
                }
            }
            if (!imported) {
                struct pollfd pfd {
                    .fd = acquire_fence_fd, .events = POLLIN, .revents = 0
                };
                (void)poll(&pfd, 1, 32);
            }
        }

        const bool want_rel_sem =
            out_release_fence_fd != nullptr && has_ext_sem_fd && pfn_get_sem_fd != nullptr &&
            slot.release_sem != VK_NULL_HANDLE;
        VkSemaphore render_finished = render_finished_per_image[img_idx];
        VkSemaphore signal_sems[2]  = {render_finished, slot.release_sem};

        VkSubmitInfo si{};
        si.sType                = VK_STRUCTURE_TYPE_SUBMIT_INFO;
        si.waitSemaphoreCount   = wait_count;
        si.pWaitSemaphores      = wait_sems;
        si.pWaitDstStageMask    = wait_stages;
        si.commandBufferCount   = 1;
        si.pCommandBuffers      = &slot.cmd;
        si.signalSemaphoreCount = want_rel_sem ? 2U : 1U;
        si.pSignalSemaphores    = signal_sems;

        if (slot.fence_needs_reset) {
            if (vkResetFences(device, 1, &slot.in_flight_fence) != VK_SUCCESS) {
                mark_swapchain_dirty();
                return false;
            }
            slot.fence_needs_reset = false;
        }

        if (vkQueueSubmit(queue, 1, &si, slot.in_flight_fence) != VK_SUCCESS) {
            mark_swapchain_dirty();
            destroy_swapchain_only();
            return false;
        }
        slot.fence_submitted = true;
        slot.submit_seq      = ++submit_seq;
        slot_idx             = (slot_idx + 1) % kMaxInFlight;

        if (want_rel_sem) {
            VkSemaphoreGetFdInfoKHR sgfi{};
            sgfi.sType      = VK_STRUCTURE_TYPE_SEMAPHORE_GET_FD_INFO_KHR;
            sgfi.semaphore  = slot.release_sem;
            sgfi.handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
            int rel_fd      = -1;
            if (pfn_get_sem_fd(device, &sgfi, &rel_fd) == VK_SUCCESS) {
                *out_release_fence_fd = rel_fd;
            } else {
                // Failed SYNC_FD export may leave slot.release_sem in a signaled/unconsumed state;
                // wait for this submission's fence, then recreate the exportable semaphore.
                (void)wait_slot_fence(slot);
                vkDestroySemaphore(device, slot.release_sem, nullptr);
                slot.release_sem = VK_NULL_HANDLE;
                VkExportSemaphoreCreateInfo esci{};
                esci.sType       = VK_STRUCTURE_TYPE_EXPORT_SEMAPHORE_CREATE_INFO;
                esci.handleTypes = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT;
                VkSemaphoreCreateInfo rel_sci{};
                rel_sci.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
                rel_sci.pNext = &esci;
                (void)vkCreateSemaphore(device, &rel_sci, nullptr, &slot.release_sem);
            }
        }

        VkPresentInfoKHR pi{};
        pi.sType              = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR;
        pi.waitSemaphoreCount = 1;
        pi.pWaitSemaphores    = &render_finished;
        pi.swapchainCount     = 1;
        pi.pSwapchains        = &swapchain;
        pi.pImageIndices      = &img_idx;

        VkResult pres = vkQueuePresentKHR(queue, &pi);
        if (pres == VK_ERROR_OUT_OF_DATE_KHR || pres == VK_SUBOPTIMAL_KHR || acq_suboptimal) {
            destroy_swapchain_only();
        }
        return pres == VK_SUCCESS || pres == VK_SUBOPTIMAL_KHR || pres == VK_ERROR_OUT_OF_DATE_KHR;
    }

    bool present_dmabuf(
        ANativeWindow*          window,
        const DmabufDescriptor& desc,
        int                     acquire_fence_fd,
        int*                    out_release_fence_fd) {
        if (out_release_fence_fd) {
            *out_release_fence_fd = -1;
        }
        const uint64_t t0 = steady_now_us();
        if (!ensure_swapchain(window)) {
            return false;
        }
        FrameSlot& slot = slots[slot_idx];
        if (!wait_slot_fence(slot)) {
            return false;
        }

        bool          cache_hit = false;
        CachedDmabuf* entry     = get_or_import_dmabuf(desc, &cache_hit);
        if (!entry) {
            return false;
        }

        if (!entry->is_image) {
            if (!ensure_staging_image(slot, desc.width, desc.height, entry->vk_format)) {
                return false;
            }
        }

        int owned_acq_fd = -1;
        int eff_acq_fd   = acquire_fence_fd;
        if (eff_acq_fd < 0 && desc.num_planes > 0 && desc.planes[0].fd >= 0) {
#ifdef DMA_BUF_IOCTL_EXPORT_SYNC_FILE
            struct dma_buf_export_sync_file exp{};
            exp.flags = DMA_BUF_SYNC_READ;
            exp.fd    = -1;
            if (ioctl(desc.planes[0].fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &exp) == 0 && exp.fd >= 0) {
                owned_acq_fd = exp.fd;
                eff_acq_fd   = owned_acq_fd;
            }
#else
            struct andy_dma_buf_export_sync_file exp{};
            exp.flags = DMA_BUF_SYNC_READ;
            exp.fd    = -1;
            if (ioctl(desc.planes[0].fd, ANDY_DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &exp) == 0 && exp.fd >= 0) {
                owned_acq_fd = exp.fd;
                eff_acq_fd   = owned_acq_fd;
            }
#endif
        }

        const bool ok = submit_and_present(
            window,
            slot,
            eff_acq_fd,
            out_release_fence_fd,
            [this, &slot, entry, &desc](VkCommandBuffer cmd, VkImage dst_swap) {
                VkImageSubresourceRange rng{VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
                if (entry->is_image) {
                    // Acquire external DMA-BUF ownership so Adreno invalidates UCHE/L2 cache lines
                    // written by the external compositor (prevents horizontal stale-tile artifacts).
                    VkImageMemoryBarrier src_acq{};
                    src_acq.sType               = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
                    src_acq.oldLayout           = entry->layout_ready ? VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL : VK_IMAGE_LAYOUT_UNDEFINED;
                    src_acq.newLayout           = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
                    src_acq.srcAccessMask       = 0;
                    src_acq.dstAccessMask       = VK_ACCESS_TRANSFER_READ_BIT;
                    src_acq.srcQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
                    src_acq.dstQueueFamilyIndex = queue_family;
                    src_acq.image               = entry->image;
                    src_acq.subresourceRange    = rng;
                    vkCmdPipelineBarrier(
                        cmd,
                        VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        0,
                        0,
                        nullptr,
                        0,
                        nullptr,
                        1,
                        &src_acq);
                    entry->layout_ready = true;

                    VkImageBlit blit{};
                    blit.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                    blit.srcOffsets[0]  = {0, 0, 0};
                    blit.srcOffsets[1]  = {static_cast<int32_t>(desc.width), static_cast<int32_t>(desc.height), 1};
                    blit.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                    blit.dstOffsets[0]  = {0, 0, 0};
                    blit.dstOffsets[1]  = {static_cast<int32_t>(swap_extent.width), static_cast<int32_t>(swap_extent.height), 1};
                    vkCmdBlitImage(
                        cmd,
                        entry->image,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        dst_swap,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        1,
                        &blit,
                        VK_FILTER_NEAREST);

                    // Release ownership back to the external producer for the next frame cycle.
                    VkImageMemoryBarrier src_rel{};
                    src_rel.sType               = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
                    src_rel.oldLayout           = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
                    src_rel.newLayout           = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
                    src_rel.srcAccessMask       = VK_ACCESS_TRANSFER_READ_BIT;
                    src_rel.dstAccessMask       = 0;
                    src_rel.srcQueueFamilyIndex = queue_family;
                    src_rel.dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
                    src_rel.image               = entry->image;
                    src_rel.subresourceRange    = rng;
                    vkCmdPipelineBarrier(
                        cmd,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                        0,
                        0,
                        nullptr,
                        0,
                        nullptr,
                        1,
                        &src_rel);
                } else {
                    VkBufferMemoryBarrier buf_acq{};
                    buf_acq.sType               = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER;
                    buf_acq.srcAccessMask       = 0;
                    buf_acq.dstAccessMask       = VK_ACCESS_TRANSFER_READ_BIT;
                    buf_acq.srcQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
                    buf_acq.dstQueueFamilyIndex = queue_family;
                    buf_acq.buffer              = entry->buffer;
                    buf_acq.offset              = 0;
                    buf_acq.size                = VK_WHOLE_SIZE;

                    VkImageMemoryBarrier stg_dst{};
                    stg_dst.sType            = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
                    stg_dst.oldLayout        = VK_IMAGE_LAYOUT_UNDEFINED;
                    stg_dst.newLayout        = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
                    stg_dst.dstAccessMask    = VK_ACCESS_TRANSFER_WRITE_BIT;
                    stg_dst.image            = slot.staging_img;
                    stg_dst.subresourceRange = rng;
                    vkCmdPipelineBarrier(
                        cmd,
                        VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        0,
                        0,
                        nullptr,
                        1,
                        &buf_acq,
                        1,
                        &stg_dst);

                    VkBufferImageCopy reg{};
                    reg.bufferOffset      = entry->offset;
                    reg.bufferRowLength   = entry->stride / 4U;
                    reg.bufferImageHeight = desc.height;
                    reg.imageSubresource  = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                    reg.imageExtent       = {desc.width, desc.height, 1};
                    vkCmdCopyBufferToImage(cmd, entry->buffer, slot.staging_img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &reg);

                    VkBufferMemoryBarrier buf_rel{};
                    buf_rel.sType               = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER;
                    buf_rel.srcAccessMask       = VK_ACCESS_TRANSFER_READ_BIT;
                    buf_rel.dstAccessMask       = 0;
                    buf_rel.srcQueueFamilyIndex = queue_family;
                    buf_rel.dstQueueFamilyIndex = VK_QUEUE_FAMILY_EXTERNAL;
                    buf_rel.buffer              = entry->buffer;
                    buf_rel.offset              = 0;
                    buf_rel.size                = VK_WHOLE_SIZE;
                    vkCmdPipelineBarrier(
                        cmd,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                        0,
                        0,
                        nullptr,
                        1,
                        &buf_rel,
                        0,
                        nullptr);

                    VkImageMemoryBarrier stg_src{};
                    stg_src.sType            = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
                    stg_src.oldLayout        = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
                    stg_src.newLayout        = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
                    stg_src.srcAccessMask    = VK_ACCESS_TRANSFER_WRITE_BIT;
                    stg_src.dstAccessMask    = VK_ACCESS_TRANSFER_READ_BIT;
                    stg_src.image            = slot.staging_img;
                    stg_src.subresourceRange = rng;
                    vkCmdPipelineBarrier(
                        cmd,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        VK_PIPELINE_STAGE_TRANSFER_BIT,
                        0,
                        0,
                        nullptr,
                        0,
                        nullptr,
                        1,
                        &stg_src);

                    VkImageBlit blit{};
                    blit.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                    blit.srcOffsets[0]  = {0, 0, 0};
                    blit.srcOffsets[1]  = {static_cast<int32_t>(desc.width), static_cast<int32_t>(desc.height), 1};
                    blit.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                    blit.dstOffsets[0]  = {0, 0, 0};
                    blit.dstOffsets[1]  = {static_cast<int32_t>(swap_extent.width), static_cast<int32_t>(swap_extent.height), 1};
                    vkCmdBlitImage(
                        cmd,
                        slot.staging_img,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        dst_swap,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                        1,
                        &blit,
                        VK_FILTER_NEAREST);
                }
            });

        if (owned_acq_fd >= 0) {
            close(owned_acq_fd);
        }
        if (ok) {
            entry->last_submit_seq = slot.submit_seq;
            const uint32_t elapsed = static_cast<uint32_t>(steady_now_us() - t0);
            telemetry.record(entry->is_image ? "vk_dmabuf_zerocopy" : "vk_dmabuf_buf_zerocopy", elapsed, cache_hit);
        }
        return ok;
    }

    bool present_shm(
        ANativeWindow*       window,
        const ShmDescriptor& shm,
        int                  acquire_fence_fd,
        int*                 out_release_fence_fd) {
        if (out_release_fence_fd) {
            *out_release_fence_fd = -1;
        }
        if (!window || !shm.data || shm.width == 0 || shm.height == 0 || shm.width > (UINT32_MAX / 4U)) {
            return false;
        }
        const uint32_t tight_stride = shm.width * 4U;
        if (shm.stride < tight_stride) {
            return false;
        }
        const uint64_t total_bytes_u64 = static_cast<uint64_t>(tight_stride) * static_cast<uint64_t>(shm.height);
        const uint64_t src_bytes_u64   = static_cast<uint64_t>(shm.stride) * static_cast<uint64_t>(shm.height);
        if (total_bytes_u64 == 0 || total_bytes_u64 > SIZE_MAX || src_bytes_u64 > SIZE_MAX ||
            total_bytes_u64 / shm.height != tight_stride || src_bytes_u64 / shm.height != shm.stride) {
            return false;
        }
        if (!ensure_swapchain(window)) {
            return false;
        }
        FrameSlot& slot = slots[slot_idx];
        if (!wait_slot_fence(slot)) {
            return false;
        }

        const uint64_t t0          = steady_now_us();
        const size_t   total_bytes = static_cast<size_t>(total_bytes_u64);
        const VkFormat src_fmt     = shm_to_vk_format(shm.format);
        if (!ensure_shm_buffer(slot, total_bytes) || !ensure_staging_image(slot, shm.width, shm.height, src_fmt)) {
            return false;
        }

        // Zero CPU swizzle: copy raw rows into this slot's Vulkan staging buffer after its fence has completed;
        // Adreno 730 blit does BGRA->RGBA in hardware.
        if (shm.stride == tight_stride) {
            std::memcpy(slot.shm_mapped, shm.data, total_bytes);
        } else {
            auto*       dst = static_cast<uint8_t*>(slot.shm_mapped);
            const auto* src = static_cast<const uint8_t*>(shm.data);
            for (uint32_t y = 0; y < shm.height; ++y) {
                std::memcpy(dst + static_cast<size_t>(y) * tight_stride, src + static_cast<size_t>(y) * shm.stride, tight_stride);
            }
        }

        const bool ok = submit_and_present(
            window,
            slot,
            acquire_fence_fd,
            out_release_fence_fd,
            [this, &slot, &shm](VkCommandBuffer cmd, VkImage dst_swap) {
                VkImageSubresourceRange rng{VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
                VkImageMemoryBarrier stg_dst{};
                stg_dst.sType            = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
                stg_dst.oldLayout        = VK_IMAGE_LAYOUT_UNDEFINED;
                stg_dst.newLayout        = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
                stg_dst.dstAccessMask    = VK_ACCESS_TRANSFER_WRITE_BIT;
                stg_dst.image            = slot.staging_img;
                stg_dst.subresourceRange = rng;
                vkCmdPipelineBarrier(
                    cmd,
                    VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    0,
                    0,
                    nullptr,
                    0,
                    nullptr,
                    1,
                    &stg_dst);

                VkBufferImageCopy reg{};
                reg.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                reg.imageExtent      = {shm.width, shm.height, 1};
                vkCmdCopyBufferToImage(cmd, slot.shm_buf, slot.staging_img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &reg);

                VkImageMemoryBarrier stg_src{};
                stg_src.sType            = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
                stg_src.oldLayout        = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
                stg_src.newLayout        = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL;
                stg_src.srcAccessMask    = VK_ACCESS_TRANSFER_WRITE_BIT;
                stg_src.dstAccessMask    = VK_ACCESS_TRANSFER_READ_BIT;
                stg_src.image            = slot.staging_img;
                stg_src.subresourceRange = rng;
                vkCmdPipelineBarrier(
                    cmd,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    0,
                    0,
                    nullptr,
                    0,
                    nullptr,
                    1,
                    &stg_src);

                VkImageBlit blit{};
                blit.srcSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                blit.srcOffsets[0]  = {0, 0, 0};
                blit.srcOffsets[1]  = {static_cast<int32_t>(shm.width), static_cast<int32_t>(shm.height), 1};
                blit.dstSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
                blit.dstOffsets[0]  = {0, 0, 0};
                blit.dstOffsets[1]  = {static_cast<int32_t>(swap_extent.width), static_cast<int32_t>(swap_extent.height), 1};
                vkCmdBlitImage(
                    cmd,
                    slot.staging_img,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    dst_swap,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    1,
                    &blit,
                    VK_FILTER_NEAREST);
            });

        if (ok) {
            telemetry.record("vk_shm", static_cast<uint32_t>(steady_now_us() - t0), false);
        }
        return ok;
    }
};

// ============================================================================
// Secondary Fallback Presenter: EGL/GLES2 (used only if Vulkan unavailable)
// ============================================================================
struct UnifiedEglPresenter {
    PFNEGLCREATEIMAGEKHRPROC            create_image     = nullptr;
    PFNEGLDESTROYIMAGEKHRPROC           destroy_image    = nullptr;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC image_target_tex = nullptr;
    PFNEGLCREATESYNCKHRPROC             create_sync      = nullptr;
    PFNEGLDESTROYSYNCKHRPROC            destroy_sync     = nullptr;
    PFNEGLWAITSYNCKHRPROC               wait_sync        = nullptr;
    PFNEGLDUPNATIVEFENCEFDANDROIDPROC   dup_fence_fd     = nullptr;

    EGLDisplay display            = EGL_NO_DISPLAY;
    EGLConfig  config             = nullptr;
    EGLContext context            = EGL_NO_CONTEXT;
    EGLSurface surface            = EGL_NO_SURFACE;

    GLuint oes_program            = 0;
    GLuint ext_tex                = 0;
    GLint  oes_pos_loc            = -1;
    GLint  oes_uv_loc             = -1;
    GLint  oes_tex_loc            = -1;

    GLuint shm_program            = 0;
    GLuint shm_tex                = 0;
    GLint  shm_pos_loc            = -1;
    GLint  shm_uv_loc             = -1;
    GLint  shm_tex_loc            = -1;
    uint32_t shm_tex_w            = 0;
    uint32_t shm_tex_h            = 0;
    std::vector<uint8_t> shm_rgba_staging;

    bool has_dmabuf_ext           = false;
    bool has_modifiers_ext        = false;
    bool has_fence_sync_ext       = false;
    bool initialized              = false;

    static GLuint compile_shader(GLenum type, const char* src) {
        GLuint sh = glCreateShader(type);
        if (!sh) return 0;
        glShaderSource(sh, 1, &src, nullptr);
        glCompileShader(sh);
        GLint ok = 0;
        glGetShaderiv(sh, GL_COMPILE_STATUS, &ok);
        if (!ok) {
            glDeleteShader(sh);
            return 0;
        }
        return sh;
    }

    static GLuint link_program(const char* vert_src, const char* frag_src) {
        GLuint vs = compile_shader(GL_VERTEX_SHADER, vert_src);
        GLuint fs = compile_shader(GL_FRAGMENT_SHADER, frag_src);
        if (!vs || !fs) {
            if (vs) glDeleteShader(vs);
            if (fs) glDeleteShader(fs);
            return 0;
        }
        GLuint prog = glCreateProgram();
        glAttachShader(prog, vs);
        glAttachShader(prog, fs);
        glLinkProgram(prog);
        glDeleteShader(vs);
        glDeleteShader(fs);
        GLint linked = 0;
        glGetProgramiv(prog, GL_LINK_STATUS, &linked);
        if (!linked) {
            glDeleteProgram(prog);
            return 0;
        }
        return prog;
    }

    bool ensure_context() {
        if (initialized) return context != EGL_NO_CONTEXT;
        initialized = true;

        display = eglGetDisplay(EGL_DEFAULT_DISPLAY);
        if (display == EGL_NO_DISPLAY || !eglInitialize(display, nullptr, nullptr)) {
            display = EGL_NO_DISPLAY;
            return false;
        }
        const char* exts = eglQueryString(display, EGL_EXTENSIONS);
        if (exts) {
            has_dmabuf_ext     = std::strstr(exts, "EGL_EXT_image_dma_buf_import") != nullptr;
            has_modifiers_ext  = std::strstr(exts, "EGL_EXT_image_dma_buf_import_modifiers") != nullptr;
            has_fence_sync_ext = std::strstr(exts, "EGL_ANDROID_native_fence_sync") != nullptr;
        }
        create_image     = reinterpret_cast<PFNEGLCREATEIMAGEKHRPROC>(eglGetProcAddress("eglCreateImageKHR"));
        destroy_image    = reinterpret_cast<PFNEGLDESTROYIMAGEKHRPROC>(eglGetProcAddress("eglDestroyImageKHR"));
        image_target_tex = reinterpret_cast<PFNGLEGLIMAGETARGETTEXTURE2DOESPROC>(eglGetProcAddress("glEGLImageTargetTexture2DOES"));
        create_sync      = reinterpret_cast<PFNEGLCREATESYNCKHRPROC>(eglGetProcAddress("eglCreateSyncKHR"));
        destroy_sync     = reinterpret_cast<PFNEGLDESTROYSYNCKHRPROC>(eglGetProcAddress("eglDestroySyncKHR"));
        wait_sync        = reinterpret_cast<PFNEGLWAITSYNCKHRPROC>(eglGetProcAddress("eglWaitSyncKHR"));
        dup_fence_fd     = reinterpret_cast<PFNEGLDUPNATIVEFENCEFDANDROIDPROC>(eglGetProcAddress("eglDupNativeFenceFDANDROID"));
        if (!create_image || !destroy_image || !image_target_tex) has_dmabuf_ext = false;

        const EGLint cfg_attrs[] = {
            EGL_SURFACE_TYPE, EGL_WINDOW_BIT, EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8, EGL_NONE,
        };
        EGLint num_cfg = 0;
        if (!eglChooseConfig(display, cfg_attrs, &config, 1, &num_cfg) || num_cfg < 1) return false;

        const EGLint ctx_attrs[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
        context                  = eglCreateContext(display, config, EGL_NO_CONTEXT, ctx_attrs);
        return context != EGL_NO_CONTEXT;
    }

    bool ensure_window_surface(ANativeWindow* window) {
        if (!ensure_context()) return false;
        if (surface != EGL_NO_SURFACE) return true;
        ANativeWindow_setBuffersGeometry(window, 0, 0, AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM);
        surface = eglCreateWindowSurface(display, config, window, nullptr);
        if (surface == EGL_NO_SURFACE) return false;
        if (!eglMakeCurrent(display, surface, surface, context)) {
            destroy_window_surface();
            return false;
        }
        eglSwapInterval(display, 0);

        constexpr const char* kVert = R"(
            attribute vec2 aPos;
            attribute vec2 aUv;
            varying vec2 vUv;
            void main() { vUv = aUv; gl_Position = vec4(aPos, 0.0, 1.0); }
        )";
        if (oes_program == 0 && has_dmabuf_ext) {
            constexpr const char* kOesFrag = R"(
                #extension GL_OES_EGL_image_external : require
                precision mediump float;
                varying vec2 vUv;
                uniform samplerExternalOES uTex;
                void main() { gl_FragColor = texture2D(uTex, vUv); }
            )";
            oes_program = link_program(kVert, kOesFrag);
            if (oes_program != 0) {
                oes_pos_loc = glGetAttribLocation(oes_program, "aPos");
                oes_uv_loc  = glGetAttribLocation(oes_program, "aUv");
                oes_tex_loc = glGetUniformLocation(oes_program, "uTex");
                glGenTextures(1, &ext_tex);
                glBindTexture(GL_TEXTURE_EXTERNAL_OES, ext_tex);
                glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                glTexParameteri(GL_TEXTURE_EXTERNAL_OES, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            }
        }
        if (shm_program == 0) {
            constexpr const char* kShmFrag = R"(
                precision mediump float;
                varying vec2 vUv;
                uniform sampler2D uTex;
                void main() { gl_FragColor = texture2D(uTex, vUv); }
            )";
            shm_program = link_program(kVert, kShmFrag);
            if (shm_program == 0) {
                eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
                return false;
            }
            shm_pos_loc = glGetAttribLocation(shm_program, "aPos");
            shm_uv_loc  = glGetAttribLocation(shm_program, "aUv");
            shm_tex_loc = glGetUniformLocation(shm_program, "uTex");
            glGenTextures(1, &shm_tex);
            glBindTexture(GL_TEXTURE_2D, shm_tex);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        }
        eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        return true;
    }

    void destroy_window_surface() {
        if (display != EGL_NO_DISPLAY) {
            eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
            if (surface != EGL_NO_SURFACE) {
                eglDestroySurface(display, surface);
                surface = EGL_NO_SURFACE;
            }
        }
    }

    void shutdown() {
        destroy_window_surface();
        if (display != EGL_NO_DISPLAY) {
            if (context != EGL_NO_CONTEXT) {
                eglDestroyContext(display, context);
                context = EGL_NO_CONTEXT;
            }
            eglTerminate(display);
            display = EGL_NO_DISPLAY;
        }
        oes_program = 0;
        ext_tex     = 0;
        shm_program = 0;
        shm_tex     = 0;
        shm_tex_w   = 0;
        shm_tex_h   = 0;
        shm_rgba_staging.clear();
        initialized = false;
    }

    void draw_fullscreen_quad(GLint pos_loc, GLint uv_loc) {
        static constexpr GLfloat kQuadPos[8] = {-1.0f, -1.0f, 1.0f, -1.0f, -1.0f, 1.0f, 1.0f, 1.0f};
        static constexpr GLfloat kQuadUv[8]  = {0.0f, 1.0f, 1.0f, 1.0f, 0.0f, 0.0f, 1.0f, 0.0f};
        glEnableVertexAttribArray(static_cast<GLuint>(pos_loc));
        glEnableVertexAttribArray(static_cast<GLuint>(uv_loc));
        glVertexAttribPointer(static_cast<GLuint>(pos_loc), 2, GL_FLOAT, GL_FALSE, 0, kQuadPos);
        glVertexAttribPointer(static_cast<GLuint>(uv_loc), 2, GL_FLOAT, GL_FALSE, 0, kQuadUv);
        glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    }

    static uint32_t drm_to_shm_format(uint32_t drm_format) {
        switch (drm_format) {
            case DRM_FORMAT_ARGB8888: return kWlShmFormatArgb8888;
            case DRM_FORMAT_XRGB8888: return kWlShmFormatXrgb8888;
            case DRM_FORMAT_ABGR8888: return kWlShmFormatAbgr8888;
            case DRM_FORMAT_XBGR8888: return kWlShmFormatXbgr8888;
            default: return drm_format;
        }
    }

    bool present_dmabuf_via_mmap(ANativeWindow* window, const DmabufDescriptor& desc, int acquire_fence_fd, int* out_release_fence_fd) {
        if (desc.num_planes != 1 || desc.planes[0].fd < 0 || desc.width == 0 || desc.height == 0) return false;
        const uint32_t stride = desc.planes[0].stride;
        if (stride < desc.width * 4U) return false;
        const size_t offset  = static_cast<size_t>(desc.planes[0].offset);
        const size_t map_len = offset + static_cast<size_t>(stride) * static_cast<size_t>(desc.height);
        void*        mapped  = mmap(nullptr, map_len, PROT_READ, MAP_SHARED, desc.planes[0].fd, 0);
        if (mapped == MAP_FAILED) return false;
        struct dma_buf_sync sync_start {};
        sync_start.flags = DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ;
        (void)ioctl(desc.planes[0].fd, DMA_BUF_IOCTL_SYNC, &sync_start);
        ShmDescriptor shm{desc.width, desc.height, stride, drm_to_shm_format(desc.format), static_cast<const uint8_t*>(mapped) + offset};
        const bool    ok = present_shm(window, shm, acquire_fence_fd, out_release_fence_fd);
        struct dma_buf_sync sync_end {};
        sync_end.flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ;
        (void)ioctl(desc.planes[0].fd, DMA_BUF_IOCTL_SYNC, &sync_end);
        munmap(mapped, map_len);
        return ok;
    }

    bool present_dmabuf(ANativeWindow* window, const DmabufDescriptor& desc, int acquire_fence_fd, int* out_release_fence_fd) {
        if (out_release_fence_fd) *out_release_fence_fd = -1;
        if (!window || desc.num_planes == 0 || desc.num_planes > 4 || !ensure_window_surface(window)) return false;
        return present_dmabuf_via_mmap(window, desc, acquire_fence_fd, out_release_fence_fd);
    }

    bool present_shm(ANativeWindow* window, const ShmDescriptor& shm, int /*acquire_fence_fd*/, int* out_release_fence_fd) {
        if (out_release_fence_fd) *out_release_fence_fd = -1;
        if (!window || !shm.data || shm.width == 0 || shm.height == 0 || shm.width > (UINT32_MAX / 4U)) return false;
        const uint32_t tight_stride = shm.width * 4U;
        if (shm.stride < tight_stride) return false;
        const uint64_t total_bytes_u64 = static_cast<uint64_t>(tight_stride) * static_cast<uint64_t>(shm.height);
        if (total_bytes_u64 == 0 || total_bytes_u64 > SIZE_MAX || total_bytes_u64 / shm.height != tight_stride) return false;
        if (!ensure_window_surface(window) || shm_program == 0) return false;
        const size_t total_bytes = static_cast<size_t>(total_bytes_u64);
        if (shm_rgba_staging.size() < total_bytes) shm_rgba_staging.resize(total_bytes);
        convert_shm_image_to_rgba8888(shm_rgba_staging.data(), tight_stride, static_cast<const uint8_t*>(shm.data), shm.stride, shm.width, shm.height, shm.format);
        if (!eglMakeCurrent(display, surface, surface, context)) return false;
        EGLint surf_w = static_cast<EGLint>(shm.width), surf_h = static_cast<EGLint>(shm.height);
        eglQuerySurface(display, surface, EGL_WIDTH, &surf_w);
        eglQuerySurface(display, surface, EGL_HEIGHT, &surf_h);
        glViewport(0, 0, surf_w, surf_h);
        glDisable(GL_BLEND);
        glDisable(GL_DEPTH_TEST);
        glUseProgram(shm_program);
        glActiveTexture(GL_TEXTURE0);
        glBindTexture(GL_TEXTURE_2D, shm_tex);
        glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
        if (shm.width != shm_tex_w || shm.height != shm_tex_h) {
            glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, static_cast<GLsizei>(shm.width), static_cast<GLsizei>(shm.height), 0, GL_RGBA, GL_UNSIGNED_BYTE, shm_rgba_staging.data());
            shm_tex_w = shm.width;
            shm_tex_h = shm.height;
        } else {
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, static_cast<GLsizei>(shm.width), static_cast<GLsizei>(shm.height), GL_RGBA, GL_UNSIGNED_BYTE, shm_rgba_staging.data());
        }
        glUniform1i(shm_tex_loc, 0);
        draw_fullscreen_quad(shm_pos_loc, shm_uv_loc);
        const EGLBoolean swapped = eglSwapBuffers(display, surface);
        eglMakeCurrent(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        return swapped == EGL_TRUE;
    }
};

class AndroidPresentationBackend final : public IPresentationBackend {
  public:
    AndroidPresentationBackend() = default;

    ~AndroidPresentationBackend() override {
        set_native_window(nullptr);
        std::lock_guard<std::mutex> lock(window_mutex_);
        vk_.shutdown();
        egl_.shutdown();
    }

    void set_native_window(ANativeWindow* window) {
        std::lock_guard<std::mutex> lock(window_mutex_);
        if (window != nullptr && window == window_) {
            vk_.mark_swapchain_dirty();
            return;
        }
        vk_.destroy_window_surface();
        egl_.destroy_window_surface();
        if (window_) {
            ANativeWindow_release(window_);
            window_ = nullptr;
        }
        if (window) {
            ANativeWindow_acquire(window);
            window_ = window;
        }
    }

    void on_dmabuf_destroyed(const DmabufDescriptor& desc) override {
        std::lock_guard<std::mutex> lock(window_mutex_);
        vk_.evict_dmabuf(desc);
    }

    bool validate_dmabuf(const DmabufDescriptor& desc) override {
        if (desc.width == 0 || desc.height == 0 || desc.num_planes != 1) {
            return false;
        }
        if (!is_supported_drm_format(desc.format)) {
            return false;
        }
        const auto& plane = desc.planes[0];
        if (plane.fd < 0) {
            return false;
        }
        if (plane.modifier != DRM_FORMAT_MOD_LINEAR && plane.modifier != DRM_FORMAT_MOD_INVALID) {
            return false;
        }
        const uint64_t min_stride = static_cast<uint64_t>(desc.width) * 4ULL;
        if (static_cast<uint64_t>(plane.stride) < min_stride) {
            return false;
        }
        struct stat st {};
        if (fstat(plane.fd, &st) != 0) {
            return false;
        }
        const uint64_t plane_bytes = static_cast<uint64_t>(plane.stride) * static_cast<uint64_t>(desc.height);
        if (desc.height > 0 && plane_bytes / desc.height != plane.stride) {
            return false;
        }
        const uint64_t required = static_cast<uint64_t>(plane.offset) + plane_bytes;
        if (required < plane_bytes) {
            return false;
        }
        if (st.st_size <= 0 || static_cast<uint64_t>(st.st_size) < required) {
            return false;
        }
        return true;
    }

    bool present(const PresentFrameRequest& req) override {
        std::lock_guard<std::mutex> lock(window_mutex_);
        if (!window_) {
            if (req.on_release) {
                req.on_release(-1);
                buffers_released_.fetch_add(1, std::memory_order_relaxed);
            }
            return false;
        }

        if (req.acquire_fence_fd >= 0) {
            fences_validated_.fetch_add(1, std::memory_order_relaxed);
        }

        // Single graphics producer per ANativeWindow: prefer Zero-Copy Hardware Vulkan; fall back to EGL only if Vulkan init fails.
        const bool use_vk = vk_.ensure_device();

        int  release_fd = -1;
        bool ok         = false;
        if (req.is_dmabuf) {
            ok = use_vk
                     ? vk_.present_dmabuf(window_, req.dmabuf, req.acquire_fence_fd, &release_fd)
                     : egl_.present_dmabuf(window_, req.dmabuf, req.acquire_fence_fd, &release_fd);
            if (ok) {
                dmabuf_frames_.fetch_add(1, std::memory_order_relaxed);
            }
        } else {
            ok = use_vk
                     ? vk_.present_shm(window_, req.shm, req.acquire_fence_fd, &release_fd)
                     : egl_.present_shm(window_, req.shm, req.acquire_fence_fd, &release_fd);
            if (ok) {
                shm_frames_.fetch_add(1, std::memory_order_relaxed);
            }
        }

        if (!ok) {
            import_failures_.fetch_add(1, std::memory_order_relaxed);
            if (release_fd >= 0) {
                close(release_fd);
            }
            if (req.on_release) {
                req.on_release(-1);
                buffers_released_.fetch_add(1, std::memory_order_relaxed);
            }
            return false;
        }

        frames_presented_.fetch_add(1, std::memory_order_relaxed);
        if (req.fullscreen_direct_passthrough) {
            direct_passthrough_frames_.fetch_add(1, std::memory_order_relaxed);
        }
        if (req.on_release) {
            req.on_release(release_fd);
        } else if (release_fd >= 0) {
            close(release_fd);
        }
        buffers_released_.fetch_add(1, std::memory_order_relaxed);
        return true;
    }

    PresentationStats stats() const override {
        PresentationStats s{};
        s.frames_presented          = frames_presented_.load(std::memory_order_relaxed);
        s.dmabuf_frames             = dmabuf_frames_.load(std::memory_order_relaxed);
        s.shm_frames                = shm_frames_.load(std::memory_order_relaxed);
        s.direct_passthrough_frames = direct_passthrough_frames_.load(std::memory_order_relaxed);
        s.fences_validated          = fences_validated_.load(std::memory_order_relaxed);
        s.buffers_released          = buffers_released_.load(std::memory_order_relaxed);
        s.import_failures           = import_failures_.load(std::memory_order_relaxed);
        return s;
    }

    void set_geometry(uint32_t width, uint32_t height, uint32_t refresh_mhz, float scale, uint32_t cutout_top_px) override {
        width_         = width;
        height_        = height;
        refresh_mhz_   = refresh_mhz;
        scale_         = scale;
        cutout_top_px_ = cutout_top_px;
    }

  private:
    std::mutex              window_mutex_;
    ANativeWindow*          window_             = nullptr;
    ZeroCopyVulkanPresenter vk_;
    UnifiedEglPresenter     egl_;

    std::atomic<uint64_t> frames_presented_{0};
    std::atomic<uint64_t> dmabuf_frames_{0};
    std::atomic<uint64_t> shm_frames_{0};
    std::atomic<uint64_t> direct_passthrough_frames_{0};
    std::atomic<uint64_t> fences_validated_{0};
    std::atomic<uint64_t> buffers_released_{0};
    std::atomic<uint64_t> import_failures_{0};

    uint32_t width_         = 1080;
    uint32_t height_        = 2412;
    uint32_t refresh_mhz_   = 120000;
    float    scale_         = 2.25f;
    uint32_t cutout_top_px_ = 0;
};

} // namespace

std::unique_ptr<IPresentationBackend> create_android_presentation_backend() {
    return std::make_unique<AndroidPresentationBackend>();
}

void android_presentation_set_window(IPresentationBackend* backend, ANativeWindow* window) {
    auto* android_backend = static_cast<AndroidPresentationBackend*>(backend);
    if (android_backend) {
        android_backend->set_native_window(window);
    }
}

} // namespace andy::surface

#endif // __ANDROID__
