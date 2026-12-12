// SPDX-License-Identifier: MIT
package org.andy.framework.service

import android.graphics.ImageFormat
import android.hardware.HardwareBuffer
import android.media.Image
import android.media.ImageReader
import android.media.MediaCodec
import android.media.MediaCodecList
import android.media.MediaFormat
import android.net.LocalSocket
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import org.json.JSONObject
import java.io.DataInputStream
import java.io.EOFException
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Hardware-accelerated video decode bridge (`media/decode` upgrade session over `/run/andy/org.andy.Framework`).
 *
 * Accepts elementary bitstream packets (`AMDI`) from Linux VA-API / FFmpeg / `andy media decode` clients,
 * decodes them through Android's hardware `MediaCodec` into an `ImageReader` backed by `HardwareBuffer`,
 * and returns decoded frames either as zero-copy `SCM_RIGHTS` `dma_buf` descriptors (`AMDD`) via
 * [AndyDmabufBridge] or as packed NV12 frames (`AMDF`) when `dmabuf=false`.
 */
object MediaCodecBridge {
    private const val TAG = "MediaCodecBridge"

    private const val IN_MAGIC_LE = 0x49444D41      // 'A','M','D','I'
    private const val OUT_DMABUF_MAGIC_LE = 0x44444D41 // 'A','M','D','D'
    private const val OUT_NV12_MAGIC_LE = 0x46444D41   // 'A','M','D','F'
    private const val OUT_EOS_MAGIC_LE = 0x45444D41    // 'A','M','D','E'

    private const val MAX_PACKET_BYTES = 8 * 1024 * 1024

    fun pickHardwareDecoder(mimeType: String, width: Int, height: Int): String? {
        val list = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
        var fallback: String? = null
        for (info in list) {
            if (info.isAlias || info.isEncoder) continue
            if (!info.supportedTypes.any { it.equals(mimeType, ignoreCase = true) }) continue
            val caps = runCatching { info.getCapabilitiesForType(mimeType) }.getOrNull() ?: continue
            val vcaps = caps.videoCapabilities
            if (vcaps != null && width > 0 && height > 0 && !vcaps.isSizeSupported(width, height)) continue
            if (info.isHardwareAccelerated) {
                return info.name
            }
            if (fallback == null) {
                fallback = info.name
            }
        }
        return fallback
    }

    fun decodeSession(
        params: JSONObject,
        sock: LocalSocket,
        rawIn: InputStream,
        rawOut: OutputStream,
    ) {
        val mime = params.optString("mime", "video/avc").trim().ifEmpty { "video/avc" }
        val width = params.optInt("width", 1920).coerceIn(64, 8192)
        val height = params.optInt("height", 1080).coerceIn(64, 8192)
        val wantDmabuf = params.optBoolean("dmabuf", true) && AndyDmabufBridge.isAvailable()
        val reqCodec = params.optString("codec", "").trim()

        val writeLock = Any()
        fun writeAck(obj: JSONObject) {
            val bytes = (obj.toString() + "\n").toByteArray(Charsets.UTF_8)
            synchronized(writeLock) {
                rawOut.write(bytes)
                rawOut.flush()
            }
        }

        val codecName = reqCodec.ifEmpty { pickHardwareDecoder(mime, width, height) ?: "" }
        val codec = runCatching {
            if (codecName.isNotEmpty()) MediaCodec.createByCodecName(codecName)
            else MediaCodec.createDecoderByType(mime)
        }.getOrElse { e ->
            writeAck(JSONObject().put("ok", false).put("error", "MediaCodec create failed: ${e.message}"))
            return
        }

        val ht = HandlerThread("andy-mediacodec-out").apply { start() }
        val handler = Handler(ht.looper)
        val closed = AtomicBoolean(false)
        var reader: ImageReader? = null
        var drainThread: Thread? = null
        val outHdr = ByteBuffer.allocate(24).order(ByteOrder.LITTLE_ENDIAN)

        try {
            val imgReader = if (wantDmabuf) {
                ImageReader.newInstance(
                    width,
                    height,
                    ImageFormat.YUV_420_888,
                    4,
                    HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE or HardwareBuffer.USAGE_CPU_READ_OFTEN,
                )
            } else {
                ImageReader.newInstance(width, height, ImageFormat.YUV_420_888, 4)
            }
            reader = imgReader

            val format = MediaFormat.createVideoFormat(mime, width, height)
            format.setInteger(MediaFormat.KEY_COLOR_FORMAT, 0x7F420888) // COLOR_FormatYUV420Flexible
            codec.configure(format, imgReader.surface, null, 0)

            var nv12Scratch = ByteArray(0)
            imgReader.setOnImageAvailableListener({ r ->
                val img = runCatching { r.acquireNextImage() }.getOrNull() ?: return@setOnImageAvailableListener
                try {
                    if (closed.get()) return@setOnImageAvailableListener
                    val ptsUs = img.timestamp / 1000L
                    if (wantDmabuf) {
                        val dmabuf = img.hardwareBuffer?.use { hb -> AndyDmabufBridge.extract(hb) }
                        if (dmabuf != null) {
                            dmabuf.pfd.use { pfd ->
                                synchronized(writeLock) {
                                    outHdr.clear()
                                    outHdr.putInt(OUT_DMABUF_MAGIC_LE)
                                    outHdr.putInt(dmabuf.width)
                                    outHdr.putInt(dmabuf.height)
                                    outHdr.putInt(dmabuf.stridePixels)
                                    outHdr.putInt(dmabuf.ahbFormat)
                                    outHdr.putLong(ptsUs)
                                    sock.setFileDescriptorsForSend(arrayOf(pfd.fileDescriptor))
                                    try {
                                        rawOut.write(outHdr.array(), 0, 24)
                                        rawOut.flush()
                                    } finally {
                                        runCatching { sock.setFileDescriptorsForSend(null) }
                                    }
                                }
                            }
                            return@setOnImageAvailableListener
                        }
                    }
                    val w = img.width
                    val h = img.height
                    val need = w * h * 3 / 2
                    if (nv12Scratch.size < need) nv12Scratch = ByteArray(need)
                    yuv420ToNv12(img, nv12Scratch)
                    synchronized(writeLock) {
                        outHdr.clear()
                        outHdr.putInt(OUT_NV12_MAGIC_LE)
                        outHdr.putInt(w)
                        outHdr.putInt(h)
                        outHdr.putInt(w)
                        outHdr.putInt(need)
                        outHdr.putLong(ptsUs)
                        rawOut.write(outHdr.array(), 0, 24)
                        rawOut.write(nv12Scratch, 0, need)
                        rawOut.flush()
                    }
                } catch (_: Exception) {
                    closed.set(true)
                } finally {
                    img.close()
                }
            }, handler)

            codec.start()

            val resolvedName = runCatching { codec.name }.getOrDefault(codecName)
            writeAck(
                JSONObject()
                    .put("ok", true)
                    .put("codec", resolvedName)
                    .put("mime", mime)
                    .put("width", width)
                    .put("height", height)
                    .put("dmabuf", wantDmabuf),
            )
            Log.i(TAG, "Started HW decode session codec=$resolvedName mime=$mime ${width}x${height} dmabuf=$wantDmabuf")

            // Output drain thread releases decoded buffers to ImageReader.surface (render=true).
            // Blocks cleanly in dequeueOutputBuffer(-1) (zero polling); unblocked by EOS or codec.stop().
            val drainer = Thread({
                val info = MediaCodec.BufferInfo()
                while (!closed.get()) {
                    val outIdx = runCatching { codec.dequeueOutputBuffer(info, -1L) }.getOrDefault(-1)
                    if (outIdx >= 0) {
                        val doRender = info.size > 0
                        runCatching { codec.releaseOutputBuffer(outIdx, doRender) }
                        if ((info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) {
                            synchronized(writeLock) {
                                outHdr.clear()
                                outHdr.putInt(OUT_EOS_MAGIC_LE)
                                outHdr.putInt(0)
                                outHdr.putInt(0)
                                outHdr.putInt(0)
                                outHdr.putInt(0)
                                outHdr.putLong(0L)
                                runCatching {
                                    rawOut.write(outHdr.array(), 0, 24)
                                    rawOut.flush()
                                }
                            }
                            break
                        }
                    } else if (outIdx == MediaCodec.INFO_TRY_AGAIN_LATER) {
                        if (closed.get()) break
                    } else if (outIdx < 0 && outIdx != MediaCodec.INFO_OUTPUT_FORMAT_CHANGED && outIdx != MediaCodec.INFO_OUTPUT_BUFFERS_CHANGED) {
                        break
                    }
                }
            }, "andy-mediacodec-drain").apply { start() }
            drainThread = drainer

            // Input feeder loop: read 20-byte AMDI packets from Linux client
            val dis = DataInputStream(rawIn)
            val inHdr = ByteArray(20)
            val inHdrBuf = ByteBuffer.wrap(inHdr).order(ByteOrder.LITTLE_ENDIAN)
            var pktScratch = ByteArray(0)
            var sawEos = false
            while (!closed.get()) {
                try {
                    dis.readFully(inHdr)
                } catch (_: EOFException) {
                    break
                }
                inHdrBuf.clear()
                val magic = inHdrBuf.int
                val len = inHdrBuf.int
                val flags = inHdrBuf.int
                val ptsUs = inHdrBuf.long
                if (magic != IN_MAGIC_LE || len < 0 || len > MAX_PACKET_BYTES) {
                    Log.w(TAG, "Invalid AMDI header magic=0x${magic.toString(16)} len=$len")
                    break
                }
                if (len > 0) {
                    if (pktScratch.size < len) pktScratch = ByteArray(len)
                    dis.readFully(pktScratch, 0, len)
                }
                var queued = false
                while (!closed.get() && !queued) {
                    val inIdx = runCatching { codec.dequeueInputBuffer(-1L) }.getOrDefault(-1)
                    if (inIdx >= 0) {
                        val ib = codec.getInputBuffer(inIdx)
                        if (len > 0) {
                            if (ib == null) {
                                Log.w(TAG, "Null MediaCodec input buffer for packet len=$len; aborting")
                                closed.set(true)
                                break
                            }
                            ib.clear()
                            if (len > ib.remaining()) {
                                Log.w(TAG, "Packet len=$len exceeds MediaCodec input buffer capacity=${ib.remaining()}; rejecting")
                                codec.queueInputBuffer(inIdx, 0, 0, 0L, 0)
                                closed.set(true)
                                break
                            }
                            ib.put(pktScratch, 0, len)
                        }
                        codec.queueInputBuffer(inIdx, 0, len, ptsUs, flags)
                        queued = true
                    } else {
                        break
                    }
                }
                if ((flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) {
                    sawEos = true
                    break
                }
            }

            if (!sawEos) {
                closed.set(true)
                runCatching { codec.stop() }
            }
            runCatching { drainer.join(2000L) }
            if (drainer.isAlive) {
                closed.set(true)
                runCatching { codec.stop() }
                runCatching { drainer.interrupt() }
                runCatching { drainer.join(500L) }
            }
        } catch (e: Exception) {
            Log.w(TAG, "MediaCodec decode session ended: ${e.message}")
        } finally {
            closed.set(true)
            val drainer = drainThread
            if (drainer != null && drainer.isAlive) {
                runCatching { drainer.interrupt() }
                runCatching { drainer.join(500L) }
            }
            runCatching { codec.stop() }
            runCatching { codec.release() }
            runCatching { reader?.close() }
            runCatching { ht.quitSafely() }
            Log.i(TAG, "Closed HW decode session mime=$mime")
        }
    }

    private fun yuv420ToNv12(image: Image, out: ByteArray) {
        val w = image.width
        val h = image.height
        val yPlane = image.planes[0]
        val uPlane = image.planes[1]
        val vPlane = image.planes[2]
        val yBuf = yPlane.buffer
        val uBuf = uPlane.buffer
        val vBuf = vPlane.buffer
        val yRowStride = yPlane.rowStride
        val yPixStride = yPlane.pixelStride
        val uRowStride = uPlane.rowStride
        val uPixStride = uPlane.pixelStride
        val vRowStride = vPlane.rowStride
        val vPixStride = vPlane.pixelStride

        var dst = 0
        for (row in 0 until h) {
            val rowBase = row * yRowStride
            if (yPixStride == 1) {
                yBuf.position(rowBase)
                yBuf.get(out, dst, w)
                dst += w
            } else {
                for (col in 0 until w) {
                    out[dst++] = yBuf.get(rowBase + col * yPixStride)
                }
            }
        }
        val halfH = h / 2
        val halfW = w / 2
        for (row in 0 until halfH) {
            val uBase = row * uRowStride
            val vBase = row * vRowStride
            for (col in 0 until halfW) {
                out[dst++] = uBuf.get(uBase + col * uPixStride)
                out[dst++] = vBuf.get(vBase + col * vPixStride)
            }
        }
    }
}
