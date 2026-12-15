package org.andy.framework.service

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageFormat
import android.graphics.Matrix
import android.graphics.Rect
import android.graphics.YuvImage
import android.hardware.HardwareBuffer
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CameraMetadata
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.CaptureResult
import android.hardware.camera2.TotalCaptureResult
import android.hardware.camera2.params.MeteringRectangle
import android.media.Image
import android.media.ImageReader
import android.net.LocalSocket
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.util.Range
import android.util.Size
import org.json.JSONArray
import org.json.JSONObject
import java.io.BufferedOutputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.abs

/**
 * Camera2 access for org.andy.Camera and the libcamera `PipelineHandlerAndy`.
 *
 *   1. [listCamerasJson]: physical cameras with lens data, active array, libcamera rotation
 *      (counter-clockwise), autofocus capability and output sizes.
 *   2. [captureStill]: one JPEG still from the ISP, rotated upright.
 *   3. [streamSession]: frame stream on an upgraded framework connection: viewfinder frames
 *      (`TEMPLATE_PREVIEW`, `YUV_420_888`) or full-resolution stills (`TEMPLATE_STILL_CAPTURE`,
 *      JPEG, for widths above 1920), with per-request controls (AF mode, trigger and windows,
 *      exposure value, AE enable, manual exposure time and gain) read from the same connection.
 */
object Camera2StreamBridge {
    private const val TAG = "Camera2StreamBridge"
    private const val FRAME_MAGIC_LE = 0x4D414341 // 'A', 'C', 'A', 'M' in little-endian (JPEG)
    private const val FRAME_DMABUF_MAGIC_LE = 0x4D444341 // 'A', 'C', 'D', 'M' in little-endian (zero-copy HardwareBuffer DMA-BUF)
    private const val FRAME_DMABUF_V2_MAGIC_LE = 0x32444341 // 'A', 'C', 'D', '2' in little-endian (DMA-BUF with explicit YUV plane offsets)

    private data class LatestMeta(
        val exposureUs: Int = 10_000,
        val analogueGain: Float = 1.0f,
        val afState: Int = 0,
        val aeState: Int = 2,
    )

    private data class LiveControls(
        val afMode: Int = 2, // 0=Manual, 1=Auto, 2=Continuous
        val afWindow: IntArray? = null, // [x, y, w, h] in activeArray coords
        val lensPosition: Float? = null, // diopters
        val aeEnable: Boolean = true,
        val ev: Float = 0.0f,
        val exposureUs: Int? = null,
        val analogueGain: Float? = null,
    )

    fun listCamerasJson(context: Context): JSONArray {
        val out = JSONArray()
        val camMgr = context.getSystemService(CameraManager::class.java) ?: return out
        val ids = runCatching { camMgr.cameraIdList }.getOrDefault(emptyArray())

        // Count standalone physical cameras so we can skip redundant logical multi-camera wrappers.
        val physicalIds = ArrayList<String>()
        for (id in ids) {
            val chars = runCatching { camMgr.getCameraCharacteristics(id) }.getOrNull() ?: continue
            val caps = chars.get(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES) ?: IntArray(0)
            val isLogical = caps.contains(CameraCharacteristics.REQUEST_AVAILABLE_CAPABILITIES_LOGICAL_MULTI_CAMERA)
            if (!isLogical) {
                physicalIds.add(id)
            }
        }
        val targetIds = if (physicalIds.size >= 2) physicalIds else ids.toList()

        for (id in targetIds) {
            val chars = runCatching { camMgr.getCameraCharacteristics(id) }.getOrNull() ?: continue
            val facingEnum = chars.get(CameraCharacteristics.LENS_FACING) ?: CameraCharacteristics.LENS_FACING_BACK
            val facing = when (facingEnum) {
                CameraCharacteristics.LENS_FACING_FRONT -> "front"
                CameraCharacteristics.LENS_FACING_BACK -> "back"
                else -> "external"
            }
            val sensorOrientation = (chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 90).rem(360)
            // libcamera defines Rotation as counter-clockwise degrees (clients rotate (360 - rot) % 360 CW).
            val libcameraRotation = (360 - sensorOrientation) % 360

            val focalMm = chars.get(CameraCharacteristics.LENS_INFO_AVAILABLE_FOCAL_LENGTHS)
                ?.firstOrNull()?.toDouble() ?: 5.0
            val aperture = chars.get(CameraCharacteristics.LENS_INFO_AVAILABLE_APERTURES)
                ?.firstOrNull()?.toDouble() ?: 2.0
            val minFocusDist = chars.get(CameraCharacteristics.LENS_INFO_MINIMUM_FOCUS_DISTANCE) ?: 0f
            val afModes = chars.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES) ?: IntArray(0)
            val hasAf = minFocusDist > 0.01f && (
                afModes.contains(CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE) ||
                    afModes.contains(CameraMetadata.CONTROL_AF_MODE_AUTO)
                )

            val activeRect = chars.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE)
                ?: Rect(0, 0, 1920, 1440)
            val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            val jpegSizes = map?.getOutputSizes(ImageFormat.JPEG)?.toList().orEmpty()
            val yuvSizes = map?.getOutputSizes(ImageFormat.YUV_420_888)?.toList().orEmpty()
            val allSizes = (jpegSizes + yuvSizes)
                .distinctBy { "${it.width}x${it.height}" }
                .sortedByDescending { it.width.toLong() * it.height.toLong() }

            val maxW = allSizes.firstOrNull()?.width ?: activeRect.width()
            val maxH = allSizes.firstOrNull()?.height ?: activeRect.height()

            val modesArr = JSONArray()
            for (sz in allSizes.take(24)) {
                if (sz.width >= 320 && sz.height >= 240) {
                    modesArr.put(JSONArray().put(sz.width).put(sz.height))
                }
            }

            val roleLabel = when {
                facing == "front" -> "Front"
                focalMm < 3.0 -> "Ultrawide"
                focalMm > 9.0 -> "Telephoto"
                else -> "Main"
            }
            val modelName = "Andy Camera2 $roleLabel ($id)"

            out.put(
                JSONObject()
                    .put("id", id)
                    .put("libcameraId", "/andy/camera/$id")
                    .put("model", modelName)
                    .put("role", roleLabel.lowercase(Locale.ROOT))
                    .put("facing", facing)
                    .put("sensorOrientation", sensorOrientation)
                    .put("libcameraRotation", libcameraRotation)
                    .put("focalLengthMm", focalMm)
                    .put("aperture", aperture)
                    .put("autofocus", hasAf)
                    .put("maxWidth", maxW)
                    .put("maxHeight", maxH)
                    .put(
                        "activeArray",
                        JSONArray()
                            .put(activeRect.left)
                            .put(activeRect.top)
                            .put(activeRect.width())
                            .put(activeRect.height()),
                    )
                    .put("modes", modesArr),
            )
        }
        return out
    }

    private fun resolveCameraIdForLens(context: Context, lens: String): String {
        val list = listCamerasJson(context)
        val clean = lens.trim().lowercase(Locale.ROOT)
        for (i in 0 until list.length()) {
            val item = list.getJSONObject(i)
            if (item.optString("id") == clean || item.optString("libcameraId") == lens.trim()) {
                return item.getString("id")
            }
        }
        for (i in 0 until list.length()) {
            val item = list.getJSONObject(i)
            val role = item.optString("role")
            val facing = item.optString("facing")
            val match = when (clean) {
                "front", "selfie" -> facing == "front"
                "wide", "ultrawide", "uw" -> role == "ultrawide"
                "tele", "telephoto" -> role == "telephoto"
                else -> facing == "back" && role == "main"
            }
            if (match) return item.getString("id")
        }
        return if (list.length() > 0) list.getJSONObject(0).getString("id") else "0"
    }

    private fun chooseBestSize(chars: CameraCharacteristics, format: Int, reqW: Int, reqH: Int): Size {
        val map = chars.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
        val sizes = map?.getOutputSizes(format)?.toList()
            ?.filter { it.width >= 320 && it.height >= 240 }
            .orEmpty()
        if (sizes.isEmpty()) return Size(reqW.coerceAtLeast(640), reqH.coerceAtLeast(480))
        sizes.firstOrNull { it.width == reqW && it.height == reqH }?.let { return it }

        val targetAspect = reqW.toDouble() / reqH.toDouble().coerceAtLeast(1.0)
        return sizes.minByOrNull { sz ->
            val aspect = sz.width.toDouble() / sz.height.toDouble()
            val aspectPenalty = abs(aspect - targetAspect) * 4000.0
            val dimPenalty = abs(sz.width - reqW).toDouble() + abs(sz.height - reqH).toDouble()
            aspectPenalty + dimPenalty
        } ?: sizes.first()
    }

    /** Captures one JPEG with the camera selected by [lens] (id, libcamera id or role) and returns the file. */
    fun captureStill(context: Context, lens: String): File {
        val camMgr = context.getSystemService(CameraManager::class.java)
            ?: throw IllegalStateException("CameraManager unavailable")
        val camId = resolveCameraIdForLens(context, lens)
        val chars = camMgr.getCameraCharacteristics(camId)
        val sensorOrientation = (chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 90).rem(360)
        val facing = chars.get(CameraCharacteristics.LENS_FACING) ?: CameraCharacteristics.LENS_FACING_BACK
        val chosen = chooseBestSize(chars, ImageFormat.JPEG, 4096, 3072)
        val stamp = SimpleDateFormat("yyyyMMdd_HHmmss", Locale.US).format(Date())
        val outFile = File("/storage/emulated/0/DCIM/Camera/IMG_${stamp}_$camId.jpg")
        outFile.parentFile?.mkdirs()

        val ht = HandlerThread("andy-cam2-still-$camId").apply { start() }
        val handler = Handler(ht.looper)
        val timedOut = AtomicBoolean(false)
        var openedCam: CameraDevice? = null
        var prevReader: ImageReader? = null
        var reader: ImageReader? = null
        var session: CameraCaptureSession? = null
        try {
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

            // Warm up 3A on a lightweight preview stream for ~350ms, then fire full-res JPEG snapshot.
            val prevSize = chooseBestSize(chars, ImageFormat.YUV_420_888, 1280, 960)
            val previewReader = ImageReader.newInstance(prevSize.width, prevSize.height, ImageFormat.YUV_420_888, 2)
            prevReader = previewReader
            previewReader.setOnImageAvailableListener({ r -> runCatching { r.acquireLatestImage()?.close() } }, handler)

            val jpgReader = ImageReader.newInstance(chosen.width, chosen.height, ImageFormat.JPEG, 2)
            reader = jpgReader
            val jpgLatch = CountDownLatch(1)
            var jpegBytes: ByteArray? = null
            jpgReader.setOnImageAvailableListener({ r ->
                val img = runCatching { r.acquireLatestImage() }.getOrNull() ?: return@setOnImageAvailableListener
                try {
                    val buf = img.planes[0].buffer
                    val arr = ByteArray(buf.remaining())
                    buf.get(arr)
                    jpegBytes = arr
                    jpgLatch.countDown()
                } finally {
                    img.close()
                }
            }, handler)

            val sessLatch = CountDownLatch(1)
            @Suppress("DEPRECATION")
            cam.createCaptureSession(
                listOf(previewReader.surface, jpgReader.surface),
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
                throw IllegalStateException("Camera $camId session configure failed")
            }
            val prevReq = cam.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW).apply {
                addTarget(previewReader.surface)
                set(CaptureRequest.CONTROL_MODE, CameraMetadata.CONTROL_MODE_AUTO)
                set(CaptureRequest.CONTROL_AF_MODE, CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE)
                set(CaptureRequest.CONTROL_AE_MODE, CameraMetadata.CONTROL_AE_MODE_ON)
                set(CaptureRequest.CONTROL_AWB_MODE, CameraMetadata.CONTROL_AWB_MODE_AUTO)
            }
            val convergeLatch = CountDownLatch(1)
            val prevCallback = object : CameraCaptureSession.CaptureCallback() {
                private var frames = 0
                override fun onCaptureCompleted(
                    session: CameraCaptureSession,
                    request: CaptureRequest,
                    result: android.hardware.camera2.TotalCaptureResult,
                ) {
                    frames++
                    val ae = result.get(android.hardware.camera2.CaptureResult.CONTROL_AE_STATE)
                    val converged = ae == null ||
                        ae == CameraMetadata.CONTROL_AE_STATE_CONVERGED ||
                        ae == CameraMetadata.CONTROL_AE_STATE_FLASH_REQUIRED ||
                        ae == CameraMetadata.CONTROL_AE_STATE_LOCKED
                    if (frames >= 3 && converged) {
                        convergeLatch.countDown()
                    }
                }
            }
            session!!.setRepeatingRequest(prevReq.build(), prevCallback, handler)
            convergeLatch.await(380L, TimeUnit.MILLISECONDS)

            val stillReq = cam.createCaptureRequest(CameraDevice.TEMPLATE_STILL_CAPTURE).apply {
                addTarget(jpgReader.surface)
                set(CaptureRequest.CONTROL_MODE, CameraMetadata.CONTROL_MODE_AUTO)
                set(CaptureRequest.CONTROL_AF_MODE, CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE)
                set(CaptureRequest.CONTROL_AE_MODE, CameraMetadata.CONTROL_AE_MODE_ON)
                set(CaptureRequest.CONTROL_AWB_MODE, CameraMetadata.CONTROL_AWB_MODE_AUTO)
                set(CaptureRequest.JPEG_QUALITY, 94.toByte())
            }
            session!!.capture(stillReq.build(), null, handler)
            val got = jpgLatch.await(5, TimeUnit.SECONDS)
            if (!got || jpegBytes == null) {
                throw IllegalStateException("Timed out waiting for JPEG frame from camera $camId")
            }

            // Rotate upright so saved DCIM file has standard Orientation=1 upright pixels.
            val uprightBytes = rotateJpegUprightIfNeeded(
                jpegBytes!!,
                sensorOrientation,
                mirror = facing == CameraCharacteristics.LENS_FACING_FRONT,
            )
            FileOutputStream(outFile).use { it.write(uprightBytes) }
            return outFile
        } finally {
            timedOut.set(true)
            runCatching { session?.close() }
            runCatching { prevReader?.close() }
            runCatching { reader?.close() }
            runCatching { openedCam?.close() }
            runCatching { ht.quitSafely() }
        }
    }

    private fun rotateJpegUprightIfNeeded(rawJpeg: ByteArray, rotationDeg: Int, mirror: Boolean): ByteArray {
        val rot = ((rotationDeg % 360) + 360) % 360
        if (rot == 0 && !mirror) return rawJpeg
        val bmp = BitmapFactory.decodeByteArray(rawJpeg, 0, rawJpeg.size) ?: return rawJpeg
        val m = Matrix()
        if (rot != 0) m.postRotate(rot.toFloat())
        if (mirror) m.postScale(-1f, 1f)
        val transformed = Bitmap.createBitmap(bmp, 0, 0, bmp.width, bmp.height, m, true)
        if (transformed !== bmp) bmp.recycle()
        val baos = ByteArrayOutputStream(rawJpeg.size)
        transformed.compress(Bitmap.CompressFormat.JPEG, 94, baos)
        transformed.recycle()
        return baos.toByteArray()
    }

    /**
     * Frame stream for the libcamera `PipelineHandlerAndy` on an upgraded connection.
     * Writes one JSON status line, then `[40-byte ACAM LE header][frame bytes]` records until
     * the client closes the socket, while reading newline-delimited JSON control updates.
     */
    fun streamSession(
        context: Context,
        params: JSONObject,
        rawIn: InputStream,
        rawOut: OutputStream,
        sock: LocalSocket? = null,
    ) {
        val out = BufferedOutputStream(rawOut, 262_144)
        val writeLock = Any()
        val camMgr = context.getSystemService(CameraManager::class.java)
        if (camMgr == null) {
            writeJsonLine(out, writeLock, JSONObject().put("ok", false).put("error", "CameraManager unavailable"))
            return
        }

        val rawCam = params.optString("cameraId", "0").removePrefix("/andy/camera/")
        val camId = resolveCameraIdForLens(context, rawCam)
        val chars = runCatching { camMgr.getCameraCharacteristics(camId) }.getOrElse { e ->
            writeJsonLine(out, writeLock, JSONObject().put("ok", false).put("error", e.message ?: "bad camera"))
            return
        }

        val reqW = params.optInt("width", 1920).coerceIn(320, 8192)
        val reqH = params.optInt("height", 1440).coerceIn(240, 6144)
        val fps = params.optInt("fps", 30).coerceIn(5, 60)
        // Use fast real-time YUV_420_888 viewfinder pipeline up to 1920px wide, and hardware-ISP
        // TEMPLATE_STILL_CAPTURE JPEG pipeline when a client reconfigures into full-res still mode (>1920px).
        val isHighResStill = reqW > 1920 || reqH > 1920
        val imgFormat = if (isHighResStill) ImageFormat.JPEG else ImageFormat.YUV_420_888
        val useDmabuf = params.optBoolean("dmabuf", false) && !isHighResStill && sock != null && AndyDmabufBridge.isAvailable()
        val chosen = chooseBestSize(chars, imgFormat, reqW, reqH)
        val sensorOrientation = (chars.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 90).rem(360)
        val activeRect = chars.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE) ?: Rect(0, 0, chosen.width, chosen.height)
        val evRange: Range<Int> = chars.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE) ?: Range(0, 0)
        val evStep: Float = chars.get(CameraCharacteristics.CONTROL_AE_COMPENSATION_STEP)?.toFloat() ?: 0.333333f
        val isoRange: Range<Int> = chars.get(CameraCharacteristics.SENSOR_INFO_SENSITIVITY_RANGE) ?: Range(50, 3200)
        val expNsRange: Range<Long> = chars.get(CameraCharacteristics.SENSOR_INFO_EXPOSURE_TIME_RANGE) ?: Range(100_000L, 200_000_000L)
        val afModes = chars.get(CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES) ?: IntArray(0)
        val maxAfRegions = chars.get(CameraCharacteristics.CONTROL_MAX_REGIONS_AF) ?: 0
        val maxAeRegions = chars.get(CameraCharacteristics.CONTROL_MAX_REGIONS_AE) ?: 0

        val ht = HandlerThread("andy-libcam-$camId").apply { start() }
        val handler = Handler(ht.looper)
        val closed = AtomicBoolean(false)
        val latestMeta = AtomicReference(LatestMeta())
        val liveControls = AtomicReference(LiveControls())
        var nv21Scratch = ByteArray(0)
        val jpegBaos = ByteArrayOutputStream(262_144)
        val headerBuf = ByteBuffer.allocate(48).order(ByteOrder.LITTLE_ENDIAN)
        var cachedYuvLayout: AndyDmabufBridge.YuvLayout? = null
        var queriedYuvLayout = false

        var openedCam: CameraDevice? = null
        var reader: ImageReader? = null
        var activeSession: CameraCaptureSession? = null

        fun buildCaptureRequest(cam: CameraDevice, surface: android.view.Surface, triggerAf: Boolean): CaptureRequest {
            val ctrl = liveControls.get()
            val tpl = if (isHighResStill) CameraDevice.TEMPLATE_STILL_CAPTURE else CameraDevice.TEMPLATE_PREVIEW
            val b = cam.createCaptureRequest(tpl)
            b.addTarget(surface)
            if (isHighResStill) {
                b.set(CaptureRequest.JPEG_QUALITY, 94.toByte())
            } else {
                val fpsRanges = chars.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES).orEmpty()
                val bestRange = fpsRanges
                    .filter { it.upper <= fps + 2 }
                    .maxWithOrNull(compareBy<Range<Int>> { it.upper }.thenBy { it.lower })
                if (bestRange != null) {
                    b.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, bestRange)
                }
            }

            // AF mode & windows
            val wantAf = when (ctrl.afMode) {
                0 -> CameraMetadata.CONTROL_AF_MODE_OFF
                1 -> CameraMetadata.CONTROL_AF_MODE_AUTO
                else -> if (isHighResStill) CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE else CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE
            }
            if (afModes.contains(wantAf)) {
                b.set(CaptureRequest.CONTROL_AF_MODE, wantAf)
            } else if (afModes.contains(CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE)) {
                b.set(CaptureRequest.CONTROL_AF_MODE, CameraMetadata.CONTROL_AF_MODE_CONTINUOUS_PICTURE)
            }
            if (ctrl.afMode == 0 && ctrl.lensPosition != null) {
                b.set(CaptureRequest.LENS_FOCUS_DISTANCE, ctrl.lensPosition.coerceAtLeast(0f))
            }
            if (ctrl.afWindow != null && ctrl.afWindow.size == 4) {
                val wx = (activeRect.left + ctrl.afWindow[0]).coerceIn(activeRect.left, activeRect.right - 2)
                val wy = (activeRect.top + ctrl.afWindow[1]).coerceIn(activeRect.top, activeRect.bottom - 2)
                val ww = ctrl.afWindow[2].coerceIn(2, activeRect.right - wx)
                val wh = ctrl.afWindow[3].coerceIn(2, activeRect.bottom - wy)
                val mr = arrayOf(MeteringRectangle(wx, wy, ww, wh, MeteringRectangle.METERING_WEIGHT_MAX - 1))
                if (maxAfRegions > 0) b.set(CaptureRequest.CONTROL_AF_REGIONS, mr)
                if (maxAeRegions > 0) b.set(CaptureRequest.CONTROL_AE_REGIONS, mr)
            }
            if (triggerAf) {
                b.set(CaptureRequest.CONTROL_AF_TRIGGER, CameraMetadata.CONTROL_AF_TRIGGER_START)
            }

            // AE / manual exposure
            if (ctrl.exposureUs != null || ctrl.analogueGain != null) {
                b.set(CaptureRequest.CONTROL_AE_MODE, CameraMetadata.CONTROL_AE_MODE_OFF)
                val expNs = ((ctrl.exposureUs ?: latestMeta.get().exposureUs).toLong() * 1000L)
                    .coerceIn(expNsRange.lower, expNsRange.upper)
                val iso = (((ctrl.analogueGain ?: latestMeta.get().analogueGain) * 50f).toInt())
                    .coerceIn(isoRange.lower, isoRange.upper)
                b.set(CaptureRequest.SENSOR_EXPOSURE_TIME, expNs)
                b.set(CaptureRequest.SENSOR_SENSITIVITY, iso)
            } else {
                b.set(CaptureRequest.CONTROL_AE_MODE, CameraMetadata.CONTROL_AE_MODE_ON)
                b.set(CaptureRequest.CONTROL_AE_LOCK, !ctrl.aeEnable)
                if (evStep > 0.001f && evRange.upper > evRange.lower) {
                    val steps = (ctrl.ev / evStep).toInt().coerceIn(evRange.lower, evRange.upper)
                    b.set(CaptureRequest.CONTROL_AE_EXPOSURE_COMPENSATION, steps)
                }
            }
            b.set(CaptureRequest.CONTROL_AWB_MODE, CameraMetadata.CONTROL_AWB_MODE_AUTO)
            return b.build()
        }

        val captureCallback = object : CameraCaptureSession.CaptureCallback() {
            override fun onCaptureCompleted(
                session: CameraCaptureSession,
                request: CaptureRequest,
                result: TotalCaptureResult,
            ) {
                val expUs = ((result.get(CaptureResult.SENSOR_EXPOSURE_TIME) ?: 10_000_000L) / 1000L).toInt().coerceAtLeast(1)
                val iso = (result.get(CaptureResult.SENSOR_SENSITIVITY) ?: 100).coerceAtLeast(1)
                val af = when (result.get(CaptureResult.CONTROL_AF_STATE)) {
                    CaptureResult.CONTROL_AF_STATE_ACTIVE_SCAN,
                    CaptureResult.CONTROL_AF_STATE_PASSIVE_SCAN -> 1
                    CaptureResult.CONTROL_AF_STATE_FOCUSED_LOCKED,
                    CaptureResult.CONTROL_AF_STATE_PASSIVE_FOCUSED -> 2
                    CaptureResult.CONTROL_AF_STATE_NOT_FOCUSED_LOCKED,
                    CaptureResult.CONTROL_AF_STATE_PASSIVE_UNFOCUSED -> 3
                    else -> 0
                }
                val ae = when (result.get(CaptureResult.CONTROL_AE_STATE)) {
                    CaptureResult.CONTROL_AE_STATE_SEARCHING,
                    CaptureResult.CONTROL_AE_STATE_PRECAPTURE -> 1
                    CaptureResult.CONTROL_AE_STATE_CONVERGED,
                    CaptureResult.CONTROL_AE_STATE_LOCKED,
                    CaptureResult.CONTROL_AE_STATE_FLASH_REQUIRED -> 2
                    else -> 0
                }
                latestMeta.set(LatestMeta(expUs, iso / 50.0f, af, ae))
            }
        }

        try {
            val openLatch = CountDownLatch(1)
            var openErr: String? = null
            camMgr.openCamera(
                camId,
                object : CameraDevice.StateCallback() {
                    override fun onOpened(camera: CameraDevice) {
                        if (closed.get()) {
                            runCatching { camera.close() }
                        } else {
                            openedCam = camera
                        }
                        openLatch.countDown()
                    }
                    override fun onDisconnected(camera: CameraDevice) {
                        openErr = "Camera $camId disconnected"
                        closed.set(true)
                        camera.close()
                        openLatch.countDown()
                    }
                    override fun onError(camera: CameraDevice, error: Int) {
                        openErr = "Camera $camId error=$error"
                        closed.set(true)
                        camera.close()
                        openLatch.countDown()
                    }
                },
                handler,
            )
            if (!openLatch.await(5, TimeUnit.SECONDS) || openedCam == null) {
                closed.set(true)
                writeJsonLine(out, writeLock, JSONObject().put("ok", false).put("error", openErr ?: "open timeout"))
                return
            }
            val cam = openedCam!!
            val imgReader = if (useDmabuf) {
                ImageReader.newInstance(
                    chosen.width,
                    chosen.height,
                    imgFormat,
                    4,
                    HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE or HardwareBuffer.USAGE_CPU_READ_OFTEN,
                )
            } else {
                ImageReader.newInstance(chosen.width, chosen.height, imgFormat, if (isHighResStill) 2 else 3)
            }
            reader = imgReader

            imgReader.setOnImageAvailableListener({ r ->
                val img = runCatching { r.acquireLatestImage() }.getOrNull() ?: return@setOnImageAvailableListener
                try {
                    if (closed.get()) return@setOnImageAvailableListener
                    val tsNs = img.timestamp
                    val w = img.width
                    val h = img.height
                    val meta = latestMeta.get()
                    if (useDmabuf && sock != null) {
                        val dmabuf = img.hardwareBuffer?.use { hb ->
                            if (!queriedYuvLayout) {
                                queriedYuvLayout = true
                                cachedYuvLayout = AndyDmabufBridge.queryYuvLayout(hb)
                                cachedYuvLayout?.let { lay ->
                                    Log.i(
                                        TAG,
                                        "Camera $camId DMA-BUF YUV layout: yStride=${lay.yRowStride} uvOffset=${lay.uvOffsetBytes} uvStride=${lay.uvRowStride} nv21=${lay.isNv21}",
                                    )
                                }
                            }
                            AndyDmabufBridge.extract(hb)
                        }
                        if (dmabuf != null) {
                            val layout = cachedYuvLayout
                            dmabuf.pfd.use { pfd ->
                                synchronized(writeLock) {
                                    out.flush()
                                    headerBuf.clear()
                                    if (layout != null) {
                                        headerBuf.putInt(FRAME_DMABUF_V2_MAGIC_LE)
                                        headerBuf.putInt(layout.yRowStride)
                                        headerBuf.putInt(dmabuf.width)
                                        headerBuf.putInt(dmabuf.height)
                                        headerBuf.putLong(tsNs)
                                        headerBuf.putInt(meta.exposureUs)
                                        headerBuf.putFloat(meta.analogueGain)
                                        headerBuf.putInt(meta.afState)
                                        headerBuf.putInt(meta.aeState)
                                        headerBuf.putInt(layout.uvOffsetBytes)
                                        val flags = ((layout.uvRowStride and 0xFFFF) shl 16) or (if (layout.isNv21) 1 else 0)
                                        headerBuf.putInt(flags)
                                        sock.setFileDescriptorsForSend(arrayOf(pfd.fileDescriptor))
                                        try {
                                            rawOut.write(headerBuf.array(), 0, 48)
                                            rawOut.flush()
                                        } finally {
                                            runCatching { sock.setFileDescriptorsForSend(null) }
                                        }
                                    } else {
                                        headerBuf.putInt(FRAME_DMABUF_MAGIC_LE)
                                        headerBuf.putInt(dmabuf.stridePixels)
                                        headerBuf.putInt(dmabuf.width)
                                        headerBuf.putInt(dmabuf.height)
                                        headerBuf.putLong(tsNs)
                                        headerBuf.putInt(meta.exposureUs)
                                        headerBuf.putFloat(meta.analogueGain)
                                        headerBuf.putInt(meta.afState)
                                        headerBuf.putInt(meta.aeState)
                                        sock.setFileDescriptorsForSend(arrayOf(pfd.fileDescriptor))
                                        try {
                                            rawOut.write(headerBuf.array(), 0, 40)
                                            rawOut.flush()
                                        } finally {
                                            runCatching { sock.setFileDescriptorsForSend(null) }
                                        }
                                    }
                                }
                            }
                            return@setOnImageAvailableListener
                        }
                    }
                    val jpegData: ByteArray
                    val jpegLen: Int
                    if (img.format == ImageFormat.JPEG) {
                        val buf = img.planes[0].buffer
                        jpegLen = buf.remaining()
                        jpegData = ByteArray(jpegLen)
                        buf.get(jpegData)
                    } else {
                        val needed = w * h * 3 / 2
                        if (nv21Scratch.size < needed) {
                            nv21Scratch = ByteArray(needed)
                        }
                        yuv420ToNv21(img, nv21Scratch)
                        jpegBaos.reset()
                        YuvImage(nv21Scratch, ImageFormat.NV21, w, h, null)
                            .compressToJpeg(Rect(0, 0, w, h), 85, jpegBaos)
                        jpegData = jpegBaos.toByteArray()
                        jpegLen = jpegData.size
                    }
                    synchronized(writeLock) {
                        headerBuf.clear()
                        headerBuf.putInt(FRAME_MAGIC_LE)
                        headerBuf.putInt(jpegLen)
                        headerBuf.putInt(w)
                        headerBuf.putInt(h)
                        headerBuf.putLong(tsNs)
                        headerBuf.putInt(meta.exposureUs)
                        headerBuf.putFloat(meta.analogueGain)
                        headerBuf.putInt(meta.afState)
                        headerBuf.putInt(meta.aeState)
                        out.write(headerBuf.array(), 0, 40)
                        out.write(jpegData, 0, jpegLen)
                        out.flush()
                    }
                } catch (_: Exception) {
                    closed.set(true)
                } finally {
                    img.close()
                }
            }, handler)

            val sessLatch = CountDownLatch(1)
            @Suppress("DEPRECATION")
            cam.createCaptureSession(
                listOf(imgReader.surface),
                object : CameraCaptureSession.StateCallback() {
                    override fun onConfigured(s: CameraCaptureSession) {
                        if (closed.get()) {
                            runCatching { s.close() }
                        } else {
                            activeSession = s
                        }
                        sessLatch.countDown()
                    }
                    override fun onConfigureFailed(s: CameraCaptureSession) {
                        sessLatch.countDown()
                    }
                },
                handler,
            )
            if (!sessLatch.await(5, TimeUnit.SECONDS) || activeSession == null) {
                closed.set(true)
                writeJsonLine(out, writeLock, JSONObject().put("ok", false).put("error", "configure failed"))
                return
            }

            // Send JSON handshake before first binary ACAM/ACDM frame packet.
            writeJsonLine(
                out,
                writeLock,
                JSONObject()
                    .put("ok", true)
                    .put("cameraId", camId)
                    .put("width", chosen.width)
                    .put("height", chosen.height)
                    .put("dmabuf", useDmabuf)
                    .put("libcameraRotation", (360 - sensorOrientation) % 360),
            )
            Log.i(TAG, "Streaming Camera2 id=$camId ${chosen.width}x${chosen.height} dmabuf=$useDmabuf still=$isHighResStill")

            activeSession!!.setRepeatingRequest(
                buildCaptureRequest(cam, imgReader.surface, triggerAf = false),
                captureCallback,
                handler,
            )
            Log.i(TAG, "Streaming Camera2 id=$camId ${chosen.width}x${chosen.height} still=$isHighResStill")

            // Block reading live control lines from client until client closes the AF_UNIX stream.
            val lineBuf = ByteArrayOutputStream(512)
            while (!closed.get()) {
                val b = rawIn.read()
                if (b < 0) break
                if (b == '\n'.code) {
                    val line = lineBuf.toString(Charsets.UTF_8).trim()
                    lineBuf.reset()
                    if (line.isNotEmpty()) {
                        val trigger = applyControlJson(line, liveControls)
                        val sess = activeSession
                        if (sess != null && !closed.get()) {
                            handler.post {
                                runCatching {
                                    sess.setRepeatingRequest(
                                        buildCaptureRequest(cam, imgReader.surface, triggerAf = false),
                                        captureCallback,
                                        handler,
                                    )
                                    if (trigger) {
                                        sess.capture(
                                            buildCaptureRequest(cam, imgReader.surface, triggerAf = true),
                                            captureCallback,
                                            handler,
                                        )
                                    }
                                }
                            }
                        }
                    }
                } else if (lineBuf.size() < 4096) {
                    lineBuf.write(b)
                }
            }
        } catch (e: Exception) {
            Log.w(TAG, "Camera2 stream ended ($camId): ${e.message}")
        } finally {
            closed.set(true)
            val stopLatch = CountDownLatch(1)
            handler.post {
                runCatching { activeSession?.stopRepeating() }
                runCatching { activeSession?.close() }
                runCatching { reader?.close() }
                runCatching { openedCam?.close() }
                stopLatch.countDown()
            }
            runCatching { stopLatch.await(1500, TimeUnit.MILLISECONDS) }
            runCatching { ht.quitSafely() }
            Log.i(TAG, "Closed Camera2 stream id=$camId")
        }
    }

    private fun applyControlJson(line: String, ref: AtomicReference<LiveControls>): Boolean {
        val obj = runCatching { JSONObject(line) }.getOrNull() ?: return false
        var cur = ref.get()
        var triggerAf = false
        if (obj.has("afMode")) {
            cur = cur.copy(afMode = obj.optInt("afMode", cur.afMode))
        }
        if (obj.optInt("afTrigger", 0) == 1) {
            triggerAf = true
        }
        if (obj.has("afWindow")) {
            val arr = obj.optJSONArray("afWindow")
            if (arr != null && arr.length() == 4) {
                cur = cur.copy(afWindow = intArrayOf(arr.optInt(0), arr.optInt(1), arr.optInt(2), arr.optInt(3)))
            }
        }
        if (obj.has("lensPosition")) {
            cur = cur.copy(lensPosition = if (obj.isNull("lensPosition")) null else obj.optDouble("lensPosition").toFloat())
        }
        if (obj.has("aeEnable")) {
            cur = cur.copy(aeEnable = obj.optBoolean("aeEnable", true))
        }
        if (obj.has("ev")) {
            cur = cur.copy(ev = obj.optDouble("ev", 0.0).toFloat())
        }
        if (obj.has("manualExposure") && !obj.optBoolean("manualExposure", true)) {
            cur = cur.copy(exposureUs = null, analogueGain = null)
        } else {
            if (obj.has("exposureUs")) {
                cur = cur.copy(exposureUs = if (obj.isNull("exposureUs")) null else obj.optInt("exposureUs"))
            }
            if (obj.has("analogueGain")) {
                cur = cur.copy(analogueGain = if (obj.isNull("analogueGain")) null else obj.optDouble("analogueGain").toFloat())
            }
        }
        ref.set(cur)
        return triggerAf
    }

    private fun writeJsonLine(out: OutputStream, lock: Any, obj: JSONObject) {
        synchronized(lock) {
            out.write((obj.toString() + "\n").toByteArray(Charsets.UTF_8))
            out.flush()
        }
    }

    private fun yuv420ToNv21(image: Image, dst: ByteArray) {
        val w = image.width
        val h = image.height
        val yPlane = image.planes[0]
        val uPlane = image.planes[1]
        val vPlane = image.planes[2]

        val yBuf = yPlane.buffer
        val yRowStride = yPlane.rowStride
        if (yRowStride == w) {
            yBuf.position(0)
            yBuf.get(dst, 0, w * h)
        } else {
            for (row in 0 until h) {
                yBuf.position(row * yRowStride)
                yBuf.get(dst, row * w, w)
            }
        }

        val uBuf = uPlane.buffer
        val vBuf = vPlane.buffer
        val uRowStride = uPlane.rowStride
        val vRowStride = vPlane.rowStride
        val uPixStride = uPlane.pixelStride
        val vPixStride = vPlane.pixelStride

        uBuf.position(0)
        val uBytes = ByteArray(uBuf.remaining())
        uBuf.get(uBytes)

        vBuf.position(0)
        val vBytes = ByteArray(vBuf.remaining())
        vBuf.get(vBytes)

        val cw = w / 2
        val ch = h / 2
        var outIdx = w * h
        for (row in 0 until ch) {
            val vBase = row * vRowStride
            val uBase = row * uRowStride
            for (col in 0 until cw) {
                dst[outIdx++] = vBytes[vBase + col * vPixStride]
                dst[outIdx++] = uBytes[uBase + col * uPixStride]
            }
        }
    }
}
