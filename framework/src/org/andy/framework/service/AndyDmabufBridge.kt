package org.andy.framework.service

import android.hardware.HardwareBuffer
import android.os.ParcelFileDescriptor
import android.util.Log

/**
 * Zero-copy DMA-BUF extractor for [VirtualWindowManager].
 *
 * Calls `libandy_vd_dmabuf.so` (`AHardwareBuffer_getNativeHandle`) to duplicate the underlying
 * gralloc `dma_buf` file descriptor of an [ImageReader] [HardwareBuffer], allowing `andy-app-window`
 * to import the GPU buffer directly into the Wayland compositor via `zwp_linux_dmabuf_v1` with
 * zero CPU pixel copies and zero `glTexSubImage2D` uploads.
 */
object AndyDmabufBridge {
    private const val TAG = "AndyDmabufBridge"

    data class DmabufInfo(
        val pfd: ParcelFileDescriptor,
        val width: Int,
        val height: Int,
        val stridePixels: Int,
        val ahbFormat: Int,
    )

    data class YuvLayout(
        val yRowStride: Int,
        val uvOffsetBytes: Int,
        val uvRowStride: Int,
        val isNv21: Boolean,
    )

    @Volatile
    private var loaded: Boolean = false

    init {
        loaded = try {
            System.loadLibrary("andy_vd_dmabuf")
            Log.i(TAG, "Loaded libandy_vd_dmabuf.so (zero-copy VirtualDisplay DMA-BUF enabled)")
            true
        } catch (t: Throwable) {
            Log.w(TAG, "libandy_vd_dmabuf.so unavailable; falling back to wl_shm: ${t.message}")
            false
        }
    }

    fun isAvailable(): Boolean = loaded

    fun extract(hb: HardwareBuffer): DmabufInfo? {
        if (!loaded) return null
        val raw = runCatching { nativeExtractDmabuf(hb) }.getOrNull() ?: return null
        if (raw.isEmpty() || raw[0] < 0) return null
        val pfd = ParcelFileDescriptor.adoptFd(raw[0])
        if (raw.size < 5 || raw[1] <= 0 || raw[2] <= 0 || raw[3] <= 0) {
            runCatching { pfd.close() }
            return null
        }
        return DmabufInfo(
            pfd = pfd,
            width = raw[1],
            height = raw[2],
            stridePixels = raw[3],
            ahbFormat = raw[4],
        )
    }

    fun queryYuvLayout(hb: HardwareBuffer): YuvLayout? {
        if (!loaded) return null
        val raw = runCatching { nativeQueryYuvLayout(hb) }.getOrNull() ?: return null
        if (raw.size < 4 || raw[0] <= 0 || raw[1] <= 0 || raw[2] <= 0) return null
        return YuvLayout(
            yRowStride = raw[0],
            uvOffsetBytes = raw[1],
            uvRowStride = raw[2],
            isNv21 = raw[3] != 0,
        )
    }

    @JvmStatic
    private external fun nativeExtractDmabuf(hardwareBuffer: HardwareBuffer): IntArray?

    @JvmStatic
    private external fun nativeQueryYuvLayout(hardwareBuffer: HardwareBuffer): IntArray?
}
