// SPDX-License-Identifier: MIT
// libomandy_thp_preload.so — Zero-overhead ARM64 LD_PRELOAD helper turning Android GKI's
// `transparent_hugepage=madvise` into automatic 2 MiB hugepages for large anonymous mappings
// (>= 2 MiB) in Arch Linux compositors, browsers, compilers, and local AI engines.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/mman.h>

static const size_t kThpThresholdBytes = 2u * 1024u * 1024u;

typedef void* (*mmap_fn_t)(void*, size_t, int, int, int, off_t);

void* mmap(void* addr, size_t length, int prot, int flags, int fd, off_t offset) {
    static mmap_fn_t real_mmap = NULL;
    if (!real_mmap) {
        real_mmap = (mmap_fn_t)dlsym(RTLD_NEXT, "mmap");
    }
    void* ptr = real_mmap(addr, length, prot, flags, fd, offset);
    if (ptr != MAP_FAILED && length >= kThpThresholdBytes && (flags & MAP_ANONYMOUS) &&
        (flags & MAP_PRIVATE) && (prot & PROT_WRITE)) {
        (void)madvise(ptr, length, MADV_HUGEPAGE);
    }
    return ptr;
}
