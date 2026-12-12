// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.MeteringRectangle
import android.media.MediaRecorder
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Range
import android.view.Surface
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import org.andy.framework.service.Camera2StreamBridge
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.discoverTorchCameraId
import org.andy.framework.service.torch
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.CameraIdl
import org.andy.framework.varlink.CameraService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class CameraServiceImpl(private val svc: AndyFrameworkService) : CameraService {
    val hub = EventHub<CameraIdl.MonitorReply>()

    private data class ActiveStream(
        val streamId: Long,
        val cameraId: String,
        val width: Int,
        val height: Int,
        val fps: Int,
        val format: String,
        val ringPath: String,
    )

    private data class AfMeteringRequest(
        val x: Double,
        val y: Double,
        val timestampMs: Long,
    )

    private data class ActiveRecording(
        val recordingId: Long,
        val cameraId: String,
        val outputFile: File,
        val startedAtMs: Long,
        val recorder: MediaRecorder,
        val surface: Surface,
        val cameraDevice: CameraDevice,
        val session: CameraCaptureSession,
        val characteristics: CameraCharacteristics,
        val handlerThread: HandlerThread,
        val handler: Handler,
    )

    private val nextStreamId = AtomicInteger(0)
    private val nextRecordingId = AtomicInteger(0)
    private val activeStreams = ConcurrentHashMap<Long, ActiveStream>()
    private val controlsByCamera = ConcurrentHashMap<String, CameraIdl.CameraControls>()
    private val afRequests = ConcurrentHashMap<String, AfMeteringRequest>()
    private val activeRecordings = ConcurrentHashMap<Long, ActiveRecording>()

    fun torchChanged() {
        hub.publish { CameraIdl.MonitorReply(CameraIdl.Event(svc.torch())) }
    }

    fun close() {
        val ids = activeRecordings.keys.toList()
        for (id in ids) {
            val rec = activeRecordings.remove(id) ?: continue
            val stopLatch = CountDownLatch(1)
            val posted = rec.handler.post {
                runCatching { rec.session.stopRepeating() }
                runCatching { rec.session.close() }
                runCatching { rec.cameraDevice.close() }
                stopLatch.countDown()
            }
            if (posted) {
                runCatching { stopLatch.await(1500, TimeUnit.MILLISECONDS) }
            } else {
                runCatching { rec.session.close() }
                runCatching { rec.cameraDevice.close() }
            }
            runCatching { rec.recorder.stop() }
            runCatching { rec.recorder.reset() }
            runCatching { rec.recorder.release() }
            runCatching { rec.handlerThread.quitSafely() }
        }
        activeStreams.clear()
        controlsByCamera.clear()
        afRequests.clear()
    }

    override fun list(params: CameraIdl.ListParams, call: CallContext): CameraIdl.ListReply {
        val raw = Camera2StreamBridge.listCamerasJson(svc)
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
        val file = runCatching { Camera2StreamBridge.captureStill(svc, lens) }
            .getOrElse { throw VarlinkError.unavailable(it.message ?: "camera") }
        return CameraIdl.CaptureReply(path = file.absolutePath)
    }

    override fun getTorch(params: CameraIdl.GetTorchParams, call: CallContext): CameraIdl.GetTorchReply =
        CameraIdl.GetTorchReply(svc.torch())

    override fun setTorch(params: CameraIdl.SetTorchParams, call: CallContext): CameraIdl.SetTorchReply {
        val camMgr = cameraManager()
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

    override fun openStream(params: CameraIdl.OpenStreamParams, call: CallContext): CameraIdl.OpenStreamReply {
        val camMgr = cameraManager()
        val camId = requireCameraId(camMgr, params.camera)
        if (params.width <= 0L || params.width > 8192L) {
            throw invalidParameter("width")
        }
        if (params.height <= 0L || params.height > 8192L) {
            throw invalidParameter("height")
        }
        if (params.fps <= 0L || params.fps > 240L) {
            throw invalidParameter("fps")
        }
        val format = params.format.trim()
        if (format.isEmpty()) {
            throw invalidParameter("format")
        }

        // Verify the camera is accessible through Camera2 and Camera2StreamBridge.
        runCatching {
            camMgr.getCameraCharacteristics(camId)
            Camera2StreamBridge.listCamerasJson(svc)
        }.getOrElse { e ->
            throw VarlinkError.unavailable(e.message ?: "camera")
        }

        val id = nextStreamId.incrementAndGet()
        val streamId = id.toLong()
        val ringPath = "/run/andy/camera-${params.camera}-$id.shm"
        activeStreams[streamId] = ActiveStream(
            streamId = streamId,
            cameraId = camId,
            width = params.width.toInt(),
            height = params.height.toInt(),
            fps = params.fps.toInt(),
            format = format,
            ringPath = ringPath,
        )
        return CameraIdl.OpenStreamReply(streamId = streamId, ringPath = ringPath)
    }

    override fun setControls(params: CameraIdl.SetControlsParams, call: CallContext): CameraIdl.SetControlsReply {
        val camMgr = cameraManager()
        val camId = requireCameraId(camMgr, params.camera)
        val merged = controlsByCamera.compute(camId) { _, prev ->
            if (prev == null) {
                params.controls
            } else {
                CameraIdl.CameraControls(
                    zoomRatio = params.controls.zoomRatio ?: prev.zoomRatio,
                    exposureCompensation = params.controls.exposureCompensation ?: prev.exposureCompensation,
                    iso = params.controls.iso ?: prev.iso,
                    exposureTimeNs = params.controls.exposureTimeNs ?: prev.exposureTimeNs,
                    flashMode = params.controls.flashMode ?: prev.flashMode,
                    stabilization = params.controls.stabilization ?: prev.stabilization,
                )
            }
        } ?: params.controls

        val af = afRequests[camId]
        for (rec in activeRecordings.values) {
            if (rec.cameraId != camId) continue
            rec.handler.post {
                runCatching {
                    val req = buildRecordingRequest(
                        device = rec.cameraDevice,
                        surface = rec.surface,
                        chars = rec.characteristics,
                        fps = null,
                        controls = merged,
                        af = af,
                        triggerAf = false,
                    )
                    rec.session.setRepeatingRequest(req, null, rec.handler)
                }
            }
        }
        return CameraIdl.SetControlsReply()
    }

    override fun triggerAf(params: CameraIdl.TriggerAfParams, call: CallContext): CameraIdl.TriggerAfReply {
        val camMgr = cameraManager()
        val camId = requireCameraId(camMgr, params.camera)
        if (params.x.isNaN()) throw invalidParameter("x")
        if (params.y.isNaN()) throw invalidParameter("y")

        val clampedX = params.x.coerceIn(0.0, 1.0)
        val clampedY = params.y.coerceIn(0.0, 1.0)
        val request = AfMeteringRequest(
            x = clampedX,
            y = clampedY,
            timestampMs = SystemClock.elapsedRealtime(),
        )
        afRequests[camId] = request

        val controls = controlsByCamera[camId]
        for (rec in activeRecordings.values) {
            if (rec.cameraId != camId) continue
            rec.handler.post {
                runCatching {
                    val repeating = buildRecordingRequest(
                        device = rec.cameraDevice,
                        surface = rec.surface,
                        chars = rec.characteristics,
                        fps = null,
                        controls = controls,
                        af = request,
                        triggerAf = false,
                    )
                    rec.session.setRepeatingRequest(repeating, null, rec.handler)
                    val trigger = buildRecordingRequest(
                        device = rec.cameraDevice,
                        surface = rec.surface,
                        chars = rec.characteristics,
                        fps = null,
                        controls = controls,
                        af = request,
                        triggerAf = true,
                    )
                    rec.session.capture(trigger, null, rec.handler)
                }
            }
        }
        return CameraIdl.TriggerAfReply()
    }

    override fun startRecording(
        params: CameraIdl.StartRecordingParams,
        call: CallContext,
    ): CameraIdl.StartRecordingReply {
        val camMgr = cameraManager()
        val camId = requireCameraId(camMgr, params.camera)
        if (params.width <= 0L || params.width > 8192L) throw invalidParameter("width")
        if (params.height <= 0L || params.height > 8192L) throw invalidParameter("height")
        if (params.fps <= 0L || params.fps > 240L) throw invalidParameter("fps")

        val outFile = StorageServiceImpl.resolveAllowedFile(params.path)
            ?: throw VarlinkError.permissionDenied("path denied: ${params.path}")
        outFile.parentFile?.mkdirs()

        val width = params.width.toInt()
        val height = params.height.toInt()
        val fps = params.fps.toInt()
        val chars = runCatching { camMgr.getCameraCharacteristics(camId) }.getOrElse { e ->
            throw VarlinkError.unavailable(e.message ?: "camera")
        }
        val sensorOrientation = (chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 90).rem(360)

        val recId = nextRecordingId.incrementAndGet()
        val ht = HandlerThread("andy-cam2-rec-$recId").apply { start() }
        val handler = Handler(ht.looper)
        val timedOut = AtomicBoolean(false)
        var recorder: MediaRecorder? = null
        var openedCam: CameraDevice? = null
        var session: CameraCaptureSession? = null

        try {
            val mr = MediaRecorder(svc)
            recorder = mr
            mr.setAudioSource(MediaRecorder.AudioSource.CAMCORDER)
            mr.setVideoSource(MediaRecorder.VideoSource.SURFACE)
            mr.setOutputFormat(MediaRecorder.OutputFormat.MPEG_4)
            mr.setOutputFile(outFile.absolutePath)
            mr.setVideoEncoder(MediaRecorder.VideoEncoder.H264)
            mr.setAudioEncoder(MediaRecorder.AudioEncoder.AAC)
            mr.setVideoSize(width, height)
            mr.setVideoFrameRate(fps)
            val bitrate = (width.toLong() * height.toLong() * fps.toLong() / 4L)
                .coerceIn(2_000_000L, 40_000_000L)
                .toInt()
            mr.setVideoEncodingBitRate(bitrate)
            mr.setAudioEncodingBitRate(128_000)
            mr.setAudioSamplingRate(48_000)
            mr.setOrientationHint(sensorOrientation)
            mr.prepare()
            val surface = mr.surface

            val openLatch = CountDownLatch(1)
            var openErr: String? = null
            camMgr.openCamera(
                camId,
                object : CameraDevice.StateCallback() {
                    override fun onOpened(camera: CameraDevice) {
                        if (timedOut.get()) {
                            runCatching { camera.close() }
                        } else {
                            openedCam = camera
                        }
                        openLatch.countDown()
                    }

                    override fun onDisconnected(camera: CameraDevice) {
                        openErr = "Camera $camId disconnected"
                        camera.close()
                        openLatch.countDown()
                    }

                    override fun onError(camera: CameraDevice, error: Int) {
                        openErr = "Camera $camId open error=$error"
                        camera.close()
                        openLatch.countDown()
                    }
                },
                handler,
            )
            if (!openLatch.await(5, TimeUnit.SECONDS) || openedCam == null) {
                timedOut.set(true)
                throw IllegalStateException(openErr ?: "Timed out opening camera $camId")
            }
            val cam = openedCam!!

            val sessLatch = CountDownLatch(1)
            @Suppress("DEPRECATION")
            cam.createCaptureSession(
                listOf(surface),
                object : CameraCaptureSession.StateCallback() {
                    override fun onConfigured(s: CameraCaptureSession) {
                        if (timedOut.get()) {
                            runCatching { s.close() }
                        } else {
                            session = s
                        }
                        sessLatch.countDown()
                    }

                    override fun onConfigureFailed(s: CameraCaptureSession) {
                        sessLatch.countDown()
                    }
                },
                handler,
            )
            if (!sessLatch.await(5, TimeUnit.SECONDS) || session == null) {
                timedOut.set(true)
                throw IllegalStateException("Camera $camId recording session configure failed")
            }
            val activeSession = session!!

            val req = buildRecordingRequest(
                device = cam,
                surface = surface,
                chars = chars,
                fps = fps,
                controls = controlsByCamera[camId],
                af = afRequests[camId],
                triggerAf = false,
            )
            activeSession.setRepeatingRequest(req, null, handler)
            mr.start()

            val idLong = recId.toLong()
            activeRecordings[idLong] = ActiveRecording(
                recordingId = idLong,
                cameraId = camId,
                outputFile = outFile,
                startedAtMs = SystemClock.elapsedRealtime(),
                recorder = mr,
                surface = surface,
                cameraDevice = cam,
                session = activeSession,
                characteristics = chars,
                handlerThread = ht,
                handler = handler,
            )
            return CameraIdl.StartRecordingReply(recordingId = idLong)
        } catch (e: VarlinkError) {
            timedOut.set(true)
            cleanupFailedRecording(session, openedCam, recorder, ht, outFile)
            throw e
        } catch (e: Exception) {
            timedOut.set(true)
            cleanupFailedRecording(session, openedCam, recorder, ht, outFile)
            throw VarlinkError.unavailable(e.message ?: "recording")
        }
    }

    override fun stopRecording(
        params: CameraIdl.StopRecordingParams,
        call: CallContext,
    ): CameraIdl.StopRecordingReply {
        val rec = activeRecordings.remove(params.recordingId)
            ?: throw invalidParameter("recordingId")

        val durationMs = (SystemClock.elapsedRealtime() - rec.startedAtMs).coerceAtLeast(0L)
        val stopLatch = CountDownLatch(1)
        rec.handler.post {
            runCatching { rec.session.stopRepeating() }
            runCatching { rec.session.close() }
            runCatching { rec.cameraDevice.close() }
            stopLatch.countDown()
        }
        runCatching { stopLatch.await(1500, TimeUnit.MILLISECONDS) }
        runCatching { rec.recorder.stop() }
        runCatching { rec.recorder.reset() }
        runCatching { rec.recorder.release() }
        runCatching { rec.handlerThread.quitSafely() }

        return CameraIdl.StopRecordingReply(
            path = rec.outputFile.absolutePath,
            durationMs = durationMs,
        )
    }

    private fun cameraManager(): CameraManager =
        svc.getSystemService(CameraManager::class.java) ?: throw VarlinkError.unavailable("camera")

    private fun requireCameraId(camMgr: CameraManager, rawCamera: String): String {
        val camId = rawCamera.trim()
        val ids = runCatching { camMgr.cameraIdList }.getOrElse { e ->
            throw VarlinkError.unavailable(e.message ?: "camera")
        }
        if (camId.isEmpty() || camId !in ids) {
            throw invalidParameter("camera")
        }
        return camId
    }

    private fun invalidParameter(name: String): VarlinkError =
        VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", name))

    private fun cleanupFailedRecording(
        session: CameraCaptureSession?,
        cameraDevice: CameraDevice?,
        recorder: MediaRecorder?,
        handlerThread: HandlerThread,
        outFile: File,
    ) {
        runCatching { session?.stopRepeating() }
        runCatching { session?.close() }
        runCatching { cameraDevice?.close() }
        runCatching { recorder?.reset() }
        runCatching { recorder?.release() }
        runCatching { handlerThread.quitSafely() }
        if (outFile.exists() && outFile.length() == 0L) {
            runCatching { outFile.delete() }
        }
    }

    private fun buildRecordingRequest(
        device: CameraDevice,
        surface: Surface,
        chars: CameraCharacteristics,
        fps: Int?,
        controls: CameraIdl.CameraControls?,
        af: AfMeteringRequest?,
        triggerAf: Boolean,
    ): CaptureRequest {
        val b = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
        b.addTarget(surface)
        b.set(CaptureRequest.CONTROL_MODE, CameraMetadata.CONTROL_MODE_AUTO)
        b.set(CaptureRequest.CONTROL_AWB_MODE, CameraMetadata.CONTROL_AWB_MODE_AUTO)

        if (fps != null) {
            val fpsRanges = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES).orEmpty()
            val bestRange = fpsRanges
                .filter { it.upper <= fps + 2 }
                .maxWithOrNull(compareBy<Range<Int>> { it.upper }.thenBy { it.lower })
            if (bestRange != null) {
                b.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, bestRange)
            }
        }

        val afModes = chars.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES) ?: IntArray(0)
        if (triggerAf) {
            if (afModes.contains(CameraMetadata.CONTROL_AF_MODE_AUTO)) {
                b.set(CaptureRequest.CONTROL_AF_MODE, CameraMetadata.CONTROL_AF_MODE_AUTO)
            }
            b.set(CaptureRequest.CONTROL_AF_TRIGGER, CameraMetadata.CONTROL_AF_TRIGGER_START)
        } else if (afModes.contains(CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_VIDEO)) {
            b.set(CaptureRequest.CONTROL_AF_MODE, CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_VIDEO)
        } else if (afModes.contains(CameraMetadata.CONTROL_AF_MODE_AUTO)) {
            b.set(CaptureRequest.CONTROL_AF_MODE, CameraMetadata.CONTROL_AF_MODE_AUTO)
        }

        if (af != null) {
            val activeRect = chars.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE)
            if (activeRect != null && activeRect.width() > 2 && activeRect.height() > 2) {
                val boxW = (activeRect.width() / 10).coerceAtLeast(2)
                val boxH = (activeRect.height() / 10).coerceAtLeast(2)
                val cx = activeRect.left + (af.x * activeRect.width()).toInt()
                val cy = activeRect.top + (af.y * activeRect.height()).toInt()
                val left = (cx - boxW / 2).coerceIn(activeRect.left, activeRect.right - boxW)
                val top = (cy - boxH / 2).coerceIn(activeRect.top, activeRect.bottom - boxH)
                val region = arrayOf(
                    MeteringRectangle(left, top, boxW, boxH, MeteringRectangle.METERING_WEIGHT_MAX - 1),
                )
                if ((chars.get(CameraCharacteristics.CONTROL_MAX_REGIONS_AF) ?: 0) > 0) {
                    b.set(CaptureRequest.CONTROL_AF_REGIONS, region)
                }
                if ((chars.get(CameraCharacteristics.CONTROL_MAX_REGIONS_AE) ?: 0) > 0) {
                    b.set(CaptureRequest.CONTROL_AE_REGIONS, region)
                }
            }
        }

        if (controls != null) {
            controls.zoomRatio?.let { ratio ->
                val zoomRange = chars.get(CameraCharacteristics.CONTROL_ZOOM_RATIO_RANGE)
                val clamped = if (zoomRange != null) {
                    ratio.toFloat().coerceIn(zoomRange.lower, zoomRange.upper)
                } else {
                    ratio.toFloat().coerceAtLeast(1.0f)
                }
                b.set(CaptureRequest.CONTROL_ZOOM_RATIO, clamped)
            }

            if (controls.iso != null || controls.exposureTimeNs != null) {
                b.set(CaptureRequest.CONTROL_AE_MODE, CameraMetadata.CONTROL_AE_MODE_OFF)
                controls.iso?.let { iso ->
                    val isoRange = chars.get(CameraCharacteristics.SENSOR_INFO_SENSITIVITY_RANGE)
                        ?: Range(50, 3200)
                    b.set(
                        CaptureRequest.SENSOR_SENSITIVITY,
                        iso.toInt().coerceIn(isoRange.lower, isoRange.upper),
                    )
                }
                controls.exposureTimeNs?.let { expNs ->
                    val expRange = chars.get(CameraCharacteristics.SENSOR_INFO_EXPOSURE_TIME_RANGE)
                        ?: Range(100_000L, 200_000_000L)
                    b.set(
                        CaptureRequest.SENSOR_EXPOSURE_TIME,
                        expNs.coerceIn(expRange.lower, expRange.upper),
                    )
                }
            } else {
                val aeMode = if (controls.flashMode == CameraIdl.CameraControlsFlashMode.AUTO) {
                    CameraMetadata.CONTROL_AE_MODE_ON_AUTO_FLASH
                } else {
                    CameraMetadata.CONTROL_AE_MODE_ON
                }
                b.set(CaptureRequest.CONTROL_AE_MODE, aeMode)
                controls.exposureCompensation?.let { ev ->
                    val evRange = chars.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE)
                    if (evRange != null && evRange.upper > evRange.lower) {
                        b.set(
                            CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION,
                            ev.toInt().coerceIn(evRange.lower, evRange.upper),
                        )
                    }
                }
            }

            controls.flashMode?.let { mode ->
                val flashValue = when (mode) {
                    CameraIdl.CameraControlsFlashMode.OFF,
                    CameraIdl.CameraControlsFlashMode.AUTO -> CameraMetadata.FLASH_MODE_OFF
                    CameraIdl.CameraControlsFlashMode.SINGLE -> CameraMetadata.FLASH_MODE_SINGLE
                    CameraIdl.CameraControlsFlashMode.TORCH -> CameraMetadata.FLASH_MODE_TORCH
                }
                b.set(CaptureRequest.FLASH_MODE, flashValue)
            }

            controls.stabilization?.let { enable ->
                val oisModes = chars.get(CameraCharacteristics.LENS_INFO_AVAILABLE_OPTICAL_STABILIZATION)
                    ?: IntArray(0)
                val eisModes = chars.get(CameraCharacteristics.CONTROL_AVAILABLE_VIDEO_STABILIZATION_MODES)
                    ?: IntArray(0)
                if (enable) {
                    if (oisModes.contains(CameraMetadata.LENS_OPTICAL_STABILIZATION_MODE_ON)) {
                        b.set(
                            CaptureRequest.LENS_OPTICAL_STABILIZATION_MODE,
                            CameraMetadata.LENS_OPTICAL_STABILIZATION_MODE_ON,
                        )
                    }
                    if (eisModes.contains(CameraMetadata.CONTROL_VIDEO_STABILIZATION_MODE_ON)) {
                        b.set(
                            CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE,
                            CameraMetadata.CONTROL_VIDEO_STABILIZATION_MODE_ON,
                        )
                    }
                } else {
                    if (oisModes.contains(CameraMetadata.LENS_OPTICAL_STABILIZATION_MODE_OFF)) {
                        b.set(
                            CaptureRequest.LENS_OPTICAL_STABILIZATION_MODE,
                            CameraMetadata.LENS_OPTICAL_STABILIZATION_MODE_OFF,
                        )
                    }
                    if (eisModes.contains(CameraMetadata.CONTROL_VIDEO_STABILIZATION_MODE_OFF)) {
                        b.set(
                            CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE,
                            CameraMetadata.CONTROL_VIDEO_STABILIZATION_MODE_OFF,
                        )
                    }
                }
            }
        } else {
            b.set(CaptureRequest.CONTROL_AE_MODE, CameraMetadata.CONTROL_AE_MODE_ON)
        }

        return b.build()
    }
}
