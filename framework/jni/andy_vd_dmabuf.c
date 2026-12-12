// SPDX-License-Identifier: MIT
// Zero-copy HardwareBuffer -> DMA-BUF fd extractor for VirtualWindowManager.
//
// Uses only standard public Android NDK APIs (API 29+):
//   - AHardwareBuffer_fromHardwareBuffer (libandroid.so)
//   - AHardwareBuffer_describe           (libnativewindow.so)
//   - AHardwareBuffer_getNativeHandle    (libnativewindow.so)
//   - fcntl(F_DUPFD_CLOEXEC)             (libc.so)

#include <fcntl.h>
#include <jni.h>
#include <stddef.h>
#include <stdint.h>
#include <unistd.h>

typedef struct AHardwareBuffer AHardwareBuffer;

typedef struct AHardwareBuffer_Desc {
    uint32_t width;
    uint32_t height;
    uint32_t layers;
    uint32_t format;
    uint64_t usage;
    uint32_t stride;
    uint32_t rfu0;
    uint64_t rfu1;
} AHardwareBuffer_Desc;

typedef struct native_handle {
    int version;
    int numFds;
    int numInts;
    int data[];
} native_handle_t;

extern AHardwareBuffer* AHardwareBuffer_fromHardwareBuffer(JNIEnv* env, jobject hardwareBuffer);
extern void AHardwareBuffer_describe(const AHardwareBuffer* buffer, AHardwareBuffer_Desc* outDesc);
extern const native_handle_t* AHardwareBuffer_getNativeHandle(const AHardwareBuffer* buffer);

JNIEXPORT jintArray JNICALL
Java_org_andy_framework_service_AndyDmabufBridge_nativeExtractDmabuf(
    JNIEnv* env,
    jclass cls,
    jobject hardwareBuffer
) {
    (void)cls;
    if (!env || !hardwareBuffer) return NULL;

    AHardwareBuffer* ahb = AHardwareBuffer_fromHardwareBuffer(env, hardwareBuffer);
    if (!ahb) return NULL;

    AHardwareBuffer_Desc desc = {0};
    AHardwareBuffer_describe(ahb, &desc);
    if (desc.width == 0 || desc.height == 0 || desc.stride == 0) return NULL;

    const native_handle_t* nh = AHardwareBuffer_getNativeHandle(ahb);
    if (!nh || nh->numFds < 1) return NULL;

    int raw_fd = nh->data[0];
    if (raw_fd < 0) return NULL;

    int dup_fd = fcntl(raw_fd, F_DUPFD_CLOEXEC, 0);
    if (dup_fd < 0) return NULL;

    jintArray arr = (*env)->NewIntArray(env, 5);
    if (!arr) {
        close(dup_fd);
        return NULL;
    }

    jint out[5] = {
        (jint)dup_fd,
        (jint)desc.width,
        (jint)desc.height,
        (jint)desc.stride,
        (jint)desc.format,
    };
    (*env)->SetIntArrayRegion(env, arr, 0, 5, out);
    return arr;
}
