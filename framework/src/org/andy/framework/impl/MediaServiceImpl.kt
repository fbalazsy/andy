// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.media.MediaCodecList
import org.andy.framework.service.AndyDmabufBridge
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.MediaIdl
import org.andy.framework.varlink.MediaService

class MediaServiceImpl(@Suppress("unused") private val svc: AndyFrameworkService) : MediaService {
    override fun listCodecs(params: MediaIdl.ListCodecsParams, call: CallContext): MediaIdl.ListCodecsReply {
        val prefix = params.mimePrefix?.trim()?.lowercase()
        val hwOnly = params.hardwareOnly ?: false
        val list = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
        val out = ArrayList<MediaIdl.CodecInfo>()
        for (info in list) {
            if (info.isAlias) continue
            val hw = info.isHardwareAccelerated
            if (hwOnly && !hw) continue
            val direction = if (info.isEncoder) MediaIdl.CodecDirection.ENCODER else MediaIdl.CodecDirection.DECODER
            for (mime in info.supportedTypes) {
                if (prefix != null && prefix.isNotEmpty() && !mime.lowercase().startsWith(prefix)) continue
                val caps = runCatching { info.getCapabilitiesForType(mime) }.getOrNull()
                val vcaps = caps?.videoCapabilities
                val lowLatency = caps?.isFeatureSupported("low-latency") == true
                val maxW = vcaps?.supportedWidths?.upper ?: 0
                val maxH = vcaps?.supportedHeights?.upper ?: 0
                val maxFps = vcaps?.supportedFrameRates?.upper ?: 0
                out += MediaIdl.CodecInfo(
                    name = info.name,
                    mimeType = mime,
                    direction = direction,
                    hardwareAccelerated = hw,
                    lowLatency = lowLatency,
                    maxWidth = maxW.toLong(),
                    maxHeight = maxH.toLong(),
                    maxFps = maxFps.toLong(),
                )
            }
        }
        return MediaIdl.ListCodecsReply(codecs = out)
    }

    override fun probeDecoder(params: MediaIdl.ProbeDecoderParams, call: CallContext): MediaIdl.ProbeDecoderReply {
        val mime = params.mimeType.trim()
        val reqW = params.width.toInt().coerceAtLeast(1)
        val reqH = params.height.toInt().coerceAtLeast(1)
        val list = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
        var best: MediaIdl.DecoderProbe? = null
        for (info in list) {
            if (info.isAlias || info.isEncoder) continue
            if (!info.supportedTypes.any { it.equals(mime, ignoreCase = true) }) continue
            val caps = runCatching { info.getCapabilitiesForType(mime) }.getOrNull() ?: continue
            val vcaps = caps.videoCapabilities
            if (vcaps != null && !vcaps.isSizeSupported(reqW, reqH)) continue
            val candidate = MediaIdl.DecoderProbe(
                supported = true,
                codecName = info.name,
                hardwareAccelerated = info.isHardwareAccelerated,
                dmabufSupported = AndyDmabufBridge.isAvailable(),
                maxWidth = (vcaps?.supportedWidths?.upper ?: 0).toLong(),
                maxHeight = (vcaps?.supportedHeights?.upper ?: 0).toLong(),
                maxFps = (vcaps?.supportedFrameRates?.upper ?: 0).toLong(),
            )
            if (candidate.hardwareAccelerated) {
                return MediaIdl.ProbeDecoderReply(probe = candidate)
            }
            if (best == null) best = candidate
        }
        return MediaIdl.ProbeDecoderReply(
            probe = best ?: MediaIdl.DecoderProbe(
                supported = false,
                codecName = "",
                hardwareAccelerated = false,
                dmabufSupported = false,
                maxWidth = 0,
                maxHeight = 0,
                maxFps = 0,
            ),
        )
    }
}
