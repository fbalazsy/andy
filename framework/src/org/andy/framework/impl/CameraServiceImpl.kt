// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import org.andy.framework.service.AndyCamera2Bridge
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.discoverTorchCameraId
import org.andy.framework.service.torch
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.CameraIdl
import org.andy.framework.varlink.CameraService
import org.andy.framework.varlink.VarlinkError

class CameraServiceImpl(private val svc: AndyFrameworkService) : CameraService {
    val hub = EventHub<CameraIdl.MonitorReply>()

    fun torchChanged() {
        hub.publish { CameraIdl.MonitorReply(CameraIdl.Event(svc.torch())) }
    }

    override fun list(params: CameraIdl.ListParams, call: CallContext): CameraIdl.ListReply {
        val raw = AndyCamera2Bridge.listCamerasJson(svc)
        val cameras = ArrayList<CameraIdl.CameraInfo>(raw.length())
        for (i in 0 until raw.length()) {
            val item = raw.getJSONObject(i)
            val facing = when (item.optString("facing")) {
                "front" -> CameraIdl.Facing.FRONT
                "external" -> CameraIdl.Facing.EXTERNAL
                else -> CameraIdl.Facing.BACK
            }
            cameras.add(
                CameraIdl.CameraInfo(
                    id = item.getString("id"),
                    facing = facing,
                    role = item.optString("role", "main"),
                    sensorOrientation = item.optLong("sensorOrientation", 90L),
                    maxWidth = item.optLong("maxWidth", 0L),
                    maxHeight = item.optLong("maxHeight", 0L),
                ),
            )
        }
        return CameraIdl.ListReply(cameras)
    }

    override fun capture(params: CameraIdl.CaptureParams, call: CallContext): CameraIdl.CaptureReply {
        val lens = params.camera?.trim()?.ifEmpty { null } ?: "back"
        val file = runCatching { AndyCamera2Bridge.captureStill(svc, lens) }
            .getOrElse { throw VarlinkError.unavailable(it.message ?: "camera") }
        return CameraIdl.CaptureReply(path = file.absolutePath)
    }

    override fun getTorch(params: CameraIdl.GetTorchParams, call: CallContext): CameraIdl.GetTorchReply =
        CameraIdl.GetTorchReply(svc.torch())

    override fun setTorch(params: CameraIdl.SetTorchParams, call: CallContext): CameraIdl.SetTorchReply {
        val camMgr = svc.getSystemService(CameraManager::class.java)
            ?: throw VarlinkError.unavailable("camera")
        val id = svc.torchCameraId ?: svc.discoverTorchCameraId(camMgr)?.also { svc.torchCameraId = it }
            ?: throw VarlinkError.unavailable("torch")
        val maxLevel = runCatching {
            camMgr.getCameraCharacteristics(id).get(CameraCharacteristics.FLASH_INFO_STRENGTH_MAXIMUM_LEVEL)
        }.getOrNull() ?: 1
        runCatching {
            if (params.enabled && params.level != null && maxLevel > 1) {
                val clamped = params.level.toInt().coerceIn(1, maxLevel)
                runCatching { camMgr.turnOnTorchWithStrengthLevel(id, clamped) }
                    .onFailure { camMgr.setTorchMode(id, true) }
            } else {
                camMgr.setTorchMode(id, params.enabled)
            }
        }.getOrElse { e ->
            throw VarlinkError.unavailable(e.message ?: "torch")
        }
        svc.torchEnabled = params.enabled
        torchChanged()
        return CameraIdl.SetTorchReply()
    }

    override fun monitor(params: CameraIdl.MonitorParams, call: CallContext, emit: (CameraIdl.MonitorReply) -> Boolean) {
        hub.stream({ CameraIdl.MonitorReply(CameraIdl.Event(svc.torch())) }, emit)
    }
}
