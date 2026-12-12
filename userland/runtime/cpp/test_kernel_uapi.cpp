#include <cerrno>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <iostream>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            std::cerr << "CHECK FAILED at " << __FILE__ << ":" << __LINE__ << ": " #cond << "\n"; \
            std::exit(1);                                                                          \
        }                                                                                          \
    } while (0)

struct SchedAttrUapi {
    uint32_t size;
    uint32_t sched_policy;
    uint64_t sched_flags;
    int32_t  sched_nice;
    uint32_t sched_priority;
    uint64_t sched_runtime;
    uint64_t sched_deadline;
    uint64_t sched_period;
    uint32_t sched_util_min;
    uint32_t sched_util_max;
};
static_assert(sizeof(SchedAttrUapi) == 56, "Linux 5.10+ sched_attr UAPI must be 56 bytes");

struct F2fsCompOptionUapi {
    uint8_t algorithm;
    uint8_t log_cluster_size;
};
static_assert(sizeof(F2fsCompOptionUapi) == 2, "Linux 5.10+ f2fs_comp_option UAPI must be 2 bytes");

struct DmaHeapAllocUapi {
    uint64_t len;
    uint32_t fd;
    uint32_t fd_flags;
    uint64_t heap_flags;
};
static_assert(sizeof(DmaHeapAllocUapi) == 24, "Linux 5.10+ dma_heap_allocation_data UAPI must be 24 bytes");

struct SyncMergeUapi {
    char     name[32];
    int32_t  fd2;
    int32_t  fence;
    uint32_t flags;
    uint32_t pad;
};
static_assert(sizeof(SyncMergeUapi) == 48, "Linux 5.10+ sync_merge_data UAPI must be 48 bytes");

int main() {
    // 1. Verify live SYS_sched_getattr syscall on the running ARM64 kernel.
    SchedAttrUapi attr{};
    attr.size = sizeof(attr);
    CHECK(syscall(SYS_sched_getattr, 0, &attr, sizeof(attr), 0u) == 0);
    CHECK(attr.size == 56);

    // 2. Verify MADV_HUGEPAGE (or clean EINVAL when host 16K-page kernel disables THP) + MADV_PAGEOUT.
    constexpr size_t kArenaBytes = 4u * 1024u * 1024u;
    void*            mem         = mmap(nullptr, kArenaBytes, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    CHECK(mem != MAP_FAILED);
    int thp_rc = madvise(mem, kArenaBytes, MADV_HUGEPAGE);
    CHECK(thp_rc == 0 || errno == EINVAL);
    std::memset(mem, 0x42, kArenaBytes);
    CHECK(static_cast<uint8_t*>(mem)[kArenaBytes - 1] == 0x42);
    CHECK(madvise(mem, kArenaBytes, MADV_PAGEOUT) == 0);
    CHECK(munmap(mem, kArenaBytes) == 0);

    std::cout << "fusion-kernel C++20 UAPI & live ARM64 syscall tests PASSED\n";
    return 0;
}
