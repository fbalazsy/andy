package org.andy.framework.service

import android.app.ActivityManager
import android.app.ActivityOptions
import android.companion.CompanionDeviceManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.PixelFormat
import android.hardware.HardwareBuffer
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.hardware.display.VirtualDisplayConfig
import android.hardware.input.InputManager
import android.hardware.input.VirtualTouchEvent
import android.hardware.input.VirtualTouchscreen
import android.media.ImageReader
import android.media.session.MediaController
import android.media.session.MediaSessionManager
import android.media.session.PlaybackState
import android.net.LocalSocket
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.PowerManager
import android.os.Process
import android.os.SystemClock
import android.system.Os
import android.util.Log
import android.view.InputDevice
import android.view.InputEvent
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import org.json.JSONObject
import java.io.BufferedOutputStream
import java.io.DataInputStream
import java.io.File
import java.io.InputStream
import java.io.OutputStream
import java.io.RandomAccessFile
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.MappedByteBuffer
import java.nio.channels.FileChannel
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * Android apps in session windows.
 *
 * Each app runs on its own [VirtualDisplay] with native Android local IME (`DISPLAY_IME_POLICY_LOCAL`)
 * and without Android system bars. Frames reach the session client (`andy-app-window`) through
 * double-buffered [SharedMemory] (a memfd passed with `SCM_RIGHTS` and mapped into a `wl_shm_pool`)
 * or as dma-buf, paced by frame credits that the client returns on `wl_surface.frame` (`KIND_ACK_FRAME`).
 * While the window is hidden no credits arrive and no frames are read back.
 */
object VirtualWindowManager {
    private const val TAG = "AndyVirtualWin"
    private const val FRAME_MAGIC_LE = 0x46444E41     // 'A','N','D','F' (fallback raw stream)
    private const val FRAME_SHM_MAGIC_LE = 0x53444E41 // 'A','N','D','S' (20B header-only SharedMemory slot)
    private const val FRAME_DMABUF_MAGIC_LE = 0x44444E41 // 'A','N','D','D' (20B header + 1 SCM_RIGHTS dma_buf fd)
    private const val FRAME_CTRL_MAGIC_LE = 0x43444E41 // 'A','N','D','C' (20B header-only stream control)
    private const val CTRL_KEEP_SCREEN_ON = 1         // arg0: 1 = inhibit idle/sleep, 0 = release
    private const val CTRL_IME_INSET = 2              // arg0: IME bottom inset in VD px, arg1: VD height px
    private const val DRM_FORMAT_ABGR8888 = 0x34324241 // 'A','B','2','4' (RGBA8888 little-endian)
    private const val DRM_FORMAT_XBGR8888 = 0x34324258 // 'X','B','2','4' (RGBX8888 little-endian)
    private const val INPUT_MAGIC_LE = 0x49444E41     // 'A','N','D','I'

    // Default fallback capacity; dynamically sized per session to max(Display0, requested) RGBA8888
    // including 256-byte Adreno GPU rowStride alignment (e.g. 1152*4 = 4608B stride at 1080x2412).
    private const val MIN_SHM_SLOT_BYTES = 1152 * 2412 * 4 // 11,114,496 bytes (~10.6 MiB per slot)
    private const val MAX_VD_WIDTH = 3200
    private const val MAX_VD_HEIGHT = 3200

    // Hidden DisplayManager VirtualDisplay flags (stable across Android 12-17)
    private const val VIRTUAL_DISPLAY_FLAG_SECURE = 1 shl 2
    private const val VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH = 1 shl 6
    private const val VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL = 1 shl 8
    private const val VIRTUAL_DISPLAY_FLAG_TRUSTED = 1 shl 10
    private const val VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP = 1 shl 11
    private const val VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED = 1 shl 12

    // WindowManager.DISPLAY_IME_POLICY_LOCAL = 0 (render native Android IME directly on the VirtualDisplay)
    private const val DISPLAY_IME_POLICY_LOCAL = 0

    // InputManager.INJECT_INPUT_EVENT_MODE_WAIT_FOR_FINISH = 2 (deterministic KeyEvent ordering)
    private const val INJECT_MODE_ASYNC = 0
    private const val INJECT_MODE_WAIT_FOR_FINISH = 2

    // Input packet kinds (Linux -> Android)
    private const val KIND_TOUCH = 1
    private const val KIND_KEY = 2
    private const val KIND_RESIZE = 3
    private const val KIND_BACK = 4
    private const val KIND_CLOSE = 5
    private const val KIND_ACK_FRAME = 8
    private const val KIND_FORWARD = 9
    private const val KIND_ENTER = 10
    private const val KIND_VISIBILITY = 12
    private const val KIND_FOCUS = 13

    // Touch actions
    private const val TOUCH_DOWN = 0
    private const val TOUCH_MOVE = 1
    private const val TOUCH_UP = 2
    private const val TOUCH_CANCEL = 3

    // Packages allowed to occupy Display 0 (the Linux Wayland host and Android SystemUI/framework).
    // Any other Activity task that lands on Display 0 while a VirtualDisplay session is active
    // (e.g. an Android app launching Chrome, Play Store, a picker, or another app with NEW_TASK)
    // is reparented onto the active VirtualDisplay so Android-to-Android navigation stays seamless.
    private val DISPLAY0_ALLOWED_PACKAGES = setOf(
        "org.andy.surface",
        "org.andy.framework",
        "com.android.systemui",
    )

    private val activePackages = ConcurrentHashMap<String, Int>()
    private val windowWaiters = ConcurrentHashMap<String, CopyOnWriteArrayList<CompletableFuture<Int>>>()
    private val activeTaskCallbacks = ConcurrentHashMap<String, (Boolean) -> Unit>()
    private val activeScreenListeners = ConcurrentHashMap<String, (Boolean) -> Unit>()
    private val imeActivePackages = ConcurrentHashMap.newKeySet<String>()
    @Volatile
    private var screenAwake: Boolean = true

    private fun updateSurfaceFocusableForIme() {
        AndyFrameworkService.active?.setSurfaceFocusable(imeActivePackages.isEmpty())
    }
    private val housekeepingExecutor = Executors.newSingleThreadScheduledExecutor { r ->
        Thread(r, "andy-vwin-housekeeping").apply { isDaemon = true }
    }

    @Volatile
    var lastFocusedPackage: String? = null

    fun hasActiveSession(pkg: String): Boolean = activePackages.containsKey(pkg)

    fun activeDisplayId(pkg: String): Int? = activePackages[pkg]

    /** Event-driven wait for a newly started session window (zero polling). */
    fun awaitActiveDisplayId(pkg: String, timeoutMs: Long): Int? {
        activePackages[pkg]?.takeIf { it > 0 }?.let { return it }
        val future = CompletableFuture<Int>()
        val list = windowWaiters.computeIfAbsent(pkg) { CopyOnWriteArrayList() }
        list.add(future)
        // Re-check after registering to close the put/subscribe race.
        activePackages[pkg]?.takeIf { it > 0 }?.let {
            list.remove(future)
            return it
        }
        return try {
            future.get(timeoutMs, TimeUnit.MILLISECONDS).takeIf { it > 0 }
        } catch (_: Exception) {
            null
        } finally {
            list.remove(future)
            if (list.isEmpty()) windowWaiters.remove(pkg, list)
        }
    }

    fun scheduleKeepPackageTasksOnDisplay(context: Context, pkg: String, displayId: Int) {
        if (pkg.isEmpty()) return
        for (delayMs in longArrayOf(80L, 250L, 600L)) {
            housekeepingExecutor.schedule(
                { keepPackageTasksOnDisplay(context, pkg, displayId) },
                delayMs,
                TimeUnit.MILLISECONDS,
            )
        }
    }

    private val userActivityMethod by lazy {
        runCatching {
            PowerManager::class.java.getMethod(
                "userActivity",
                Long::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
            )
        }.getOrNull()
    }

    private fun pokeUserActivity(context: Context) {
        val pm = context.getSystemService(PowerManager::class.java) ?: return
        if (!pm.isInteractive) return
        runCatching {
            userActivityMethod?.invoke(pm, SystemClock.uptimeMillis(), 0, 0)
        }
    }

    fun onTaskEvent(pkg: String?, removed: Boolean) {
        if (!pkg.isNullOrEmpty()) {
            activeTaskCallbacks[pkg]?.invoke(removed)
        } else if (removed) {
            for (cb in activeTaskCallbacks.values) {
                cb.invoke(true)
            }
        }
    }

    /**
     * Suspends every active VirtualDisplay (`vd.surface = null` -> `Display.STATE_OFF`) when the
     * physical display sleeps, releasing any per-display `SCREEN_BRIGHT_WAKE_LOCK` and pausing
     * background app rendering until both the physical display and the session window are visible.
     */
    fun setScreenAwake(awake: Boolean) {
        screenAwake = awake
        for (cb in activeScreenListeners.values) {
            runCatching { cb.invoke(awake) }
        }
    }
    private val virtualDeviceLock = Any()
    @Volatile
    private var sharedVirtualDevice: Any? = null
    @Volatile
    private var sharedVirtualDeviceId: Int? = null

    /**
     * Returns the deviceId of the shared local [VirtualDevice] (creating it lazily if needed).
     * Because the local VirtualDevice is configured with `LOCK_STATE_ALWAYS_UNLOCKED` and
     * `POLICY_TYPE_CLIPBOARD = DEVICE_POLICY_CUSTOM` (share host default clipboard), contexts
     * created with `Context.createDeviceContext(deviceId)` share the unified Android clipboard
     * with both Display 0 and embedded VirtualDisplay apps.
     */
    fun getSharedVirtualDeviceId(context: Context): Int? {
        sharedVirtualDeviceId?.let { return it }
        val vdev = ensureVirtualDevice(context) ?: return null
        val id = runCatching { vdev.javaClass.getMethod("getDeviceId").invoke(vdev) as? Int }.getOrNull()
        if (id != null && id > 0) {
            sharedVirtualDeviceId = id
            return id
        }
        return null
    }

    private fun ensureVirtualDevice(context: Context): Any? {
        sharedVirtualDevice?.let { return it }
        synchronized(virtualDeviceLock) {
            sharedVirtualDevice?.let { return it }
            return runCatching {
                val cdm = context.getSystemService(CompanionDeviceManager::class.java)
                val assocList = cdm?.myAssociations.orEmpty()
                val assoc = assocList.firstOrNull {
                    it.deviceProfile == "android.app.role.COMPANION_DEVICE_APP_STREAMING"
                } ?: assocList.firstOrNull()
                if (assoc == null) {
                    Log.w(TAG, "No CDM association found for VirtualDevice; using injectInputEvent fallback")
                    return null
                }
                val vdm = context.getSystemService("virtualdevice")
                if (vdm == null) {
                    Log.w(TAG, "VirtualDeviceManager service unavailable; using injectInputEvent fallback")
                    return null
                }
                val paramsBuilderCls = Class.forName("android.companion.virtual.VirtualDeviceParams\$Builder")
                val paramsCls = Class.forName("android.companion.virtual.VirtualDeviceParams")
                fun buildParams(alwaysUnlocked: Boolean, sharedClipboard: Boolean): Any {
                    val paramsBuilder = paramsBuilderCls.getConstructor().newInstance()
                    runCatching {
                        paramsBuilderCls.getMethod("setName", String::class.java)
                            .invoke(paramsBuilder, "andy-embedded")
                    }
                    if (sharedClipboard) {
                        // In AOSP ClipboardService, POLICY_TYPE_CLIPBOARD = DEVICE_POLICY_CUSTOM
                        // opts the VirtualDevice into sharing the default device clipboard instead
                        // of siloing it per virtual device.
                        runCatching {
                            val policyClipboard = paramsCls.getField("POLICY_TYPE_CLIPBOARD").getInt(null)
                            val policyCustom = paramsCls.getField("DEVICE_POLICY_CUSTOM").getInt(null)
                            paramsBuilderCls.getMethod(
                                "setDevicePolicy",
                                Int::class.javaPrimitiveType,
                                Int::class.javaPrimitiveType,
                            ).invoke(paramsBuilder, policyClipboard, policyCustom)
                        }
                    }
                    if (alwaysUnlocked) {
                        runCatching {
                            val lockAlwaysUnlocked = paramsCls.getField("LOCK_STATE_ALWAYS_UNLOCKED").getInt(null)
                            paramsBuilderCls.getMethod("setLockState", Int::class.javaPrimitiveType)
                                .invoke(paramsBuilder, lockAlwaysUnlocked)
                        }
                    }
                    return paramsBuilderCls.getMethod("build").invoke(paramsBuilder)
                }
                val createVdevMethod = vdm.javaClass.getMethod(
                    "createVirtualDevice",
                    Int::class.javaPrimitiveType,
                    paramsCls,
                )
                val vdev = runCatching {
                    createVdevMethod.invoke(vdm, assoc.id, buildParams(alwaysUnlocked = true, sharedClipboard = true))
                }.recoverCatching { err ->
                    Log.w(TAG, "createVirtualDevice(alwaysUnlocked+sharedClipboard) failed (${err.cause?.message ?: err.message}); retrying without custom clipboard policy")
                    createVdevMethod.invoke(vdm, assoc.id, buildParams(alwaysUnlocked = true, sharedClipboard = false))
                }.recoverCatching { err ->
                    Log.w(TAG, "createVirtualDevice(LOCK_STATE_ALWAYS_UNLOCKED) failed (${err.cause?.message ?: err.message}); retrying with default lock state")
                    createVdevMethod.invoke(vdm, assoc.id, buildParams(alwaysUnlocked = false, sharedClipboard = false))
                }.getOrThrow()
                sharedVirtualDevice = vdev
                runCatching { vdev.javaClass.getMethod("getDeviceId").invoke(vdev) as? Int }
                    .getOrNull()?.takeIf { it > 0 }?.let { sharedVirtualDeviceId = it }
                Log.i(TAG, "Created shared VirtualDevice (assocId=${assoc.id}, deviceId=${sharedVirtualDeviceId}) for kernel uinput VirtualTouchscreen & shared clipboard")
                vdev
            }.onFailure {
                Log.w(TAG, "createVirtualDevice failed (${it.cause?.message ?: it.message}); falling back to injectInputEvent")
            }.getOrNull()
        }
    }

    private fun createVirtualTouchscreen(
        vdev: Any,
        displayId: Int,
        width: Int,
        height: Int,
        safePkg: String,
    ): VirtualTouchscreen? {
        return runCatching {
            val builderCls = Class.forName("android.hardware.input.VirtualTouchscreenConfig\$Builder")
            val builder = builderCls.getConstructor(
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
            ).newInstance(width.coerceAtLeast(1), height.coerceAtLeast(1))
            builderCls.getMethod("setVendorId", Int::class.javaPrimitiveType).invoke(builder, 0x28bb)
            builderCls.getMethod("setProductId", Int::class.javaPrimitiveType).invoke(builder, 0x414e)
            builderCls.getMethod("setInputDeviceName", String::class.java)
                .invoke(builder, "andy-ts-$displayId-${safePkg.take(24)}")
            builderCls.getMethod("setAssociatedDisplayId", Int::class.javaPrimitiveType)
                .invoke(builder, displayId)
            val cfg = builderCls.getMethod("build").invoke(builder)
            val cfgCls = Class.forName("android.hardware.input.VirtualTouchscreenConfig")
            val vt = vdev.javaClass.getMethod("createVirtualTouchscreen", cfgCls).invoke(vdev, cfg) as VirtualTouchscreen
            Log.i(TAG, "Created uinput VirtualTouchscreen for displayId=$displayId (${width}x${height})")
            vt
        }.onFailure {
            Log.w(TAG, "createVirtualTouchscreen(displayId=$displayId) failed: ${it.cause?.message ?: it.message}")
        }.getOrNull()
    }

    private fun closeVirtualTouchscreen(vt: VirtualTouchscreen?) {
        if (vt == null) return
        runCatching { vt.close() }
    }

    private val powerHintMethod by lazy {
        runCatching {
            PowerManager::class.java.getMethod(
                "powerHint",
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
            )
        }.getOrNull()
    }

    private const val POWER_HINT_INTERACTION = 2
    private const val POWER_HINT_LAUNCH = 8
    @Volatile
    private var lastInteractionBoostMs: Long = 0L

    private fun sendPowerHint(pm: PowerManager?, hintId: Int, data: Int) {
        if (pm == null) return
        val m = powerHintMethod ?: return
        runCatching { m.invoke(pm, hintId, data) }
    }

    private fun boostInteraction(pm: PowerManager?, durationMs: Int = 250) {
        val now = SystemClock.uptimeMillis()
        if (now - lastInteractionBoostMs < 120L) return
        lastInteractionBoostMs = now
        sendPowerHint(pm, POWER_HINT_INTERACTION, durationMs)
    }

    private fun sendVirtualTouch(
        vt: VirtualTouchscreen,
        action: Int,
        pointerId: Int,
        x: Float,
        y: Float,
        curW: Int,
        curH: Int,
        tsW: Int,
        tsH: Int,
        pointers: LinkedHashMap<Int, Pair<Float, Float>>,
    ): Boolean {
        return runCatching {
            val scaleX = if (curW > 0 && tsW > 0) tsW.toFloat() / curW.toFloat() else 1f
            val scaleY = if (curH > 0 && tsH > 0) tsH.toFloat() / curH.toFloat() else 1f
            val sx = (x * scaleX).coerceIn(0f, (tsW - 1).coerceAtLeast(1).toFloat())
            val sy = (y * scaleY).coerceIn(0f, (tsH - 1).coerceAtLeast(1).toFloat())

            fun emitOne(pid: Int, vAction: Int, toolType: Int, px: Float, py: Float, pressure: Float) {
                val ev = VirtualTouchEvent.Builder()
                    .setPointerId(pid.coerceIn(0, 15))
                    .setToolType(toolType)
                    .setAction(vAction)
                    .setX(px)
                    .setY(py)
                    .setPressure(pressure)
                    .setMajorAxisSize(52f)
                    .build()
                vt.sendTouchEvent(ev)
            }

            when (action) {
                TOUCH_DOWN -> {
                    val prev = pointers.remove(pointerId)
                    if (prev != null) {
                        // Release any stale slot before a fresh DOWN so uinput never ignores the tap.
                        emitOne(pointerId, VirtualTouchEvent.ACTION_UP, VirtualTouchEvent.TOOL_TYPE_FINGER, prev.first, prev.second, 0f)
                    }
                    pointers[pointerId] = Pair(sx, sy)
                    emitOne(pointerId, VirtualTouchEvent.ACTION_DOWN, VirtualTouchEvent.TOOL_TYPE_FINGER, sx, sy, 148f)
                }
                TOUCH_MOVE -> {
                    if (!pointers.containsKey(pointerId)) return true
                    pointers[pointerId] = Pair(sx, sy)
                    emitOne(pointerId, VirtualTouchEvent.ACTION_MOVE, VirtualTouchEvent.TOOL_TYPE_FINGER, sx, sy, 148f)
                }
                TOUCH_UP -> {
                    val prev = pointers.remove(pointerId) ?: return true
                    val ux = if (x != 0f || y != 0f) sx else prev.first
                    val uy = if (x != 0f || y != 0f) sy else prev.second
                    emitOne(pointerId, VirtualTouchEvent.ACTION_UP, VirtualTouchEvent.TOOL_TYPE_FINGER, ux, uy, 0f)
                }
                else -> {
                    // VirtualTouchEvent requires TOOL_TYPE_PALM for ACTION_CANCEL
                    val snapshot = LinkedHashMap(pointers)
                    pointers.clear()
                    for ((pid, pos) in snapshot) {
                        emitOne(pid, VirtualTouchEvent.ACTION_CANCEL, VirtualTouchEvent.TOOL_TYPE_PALM, pos.first, pos.second, 0f)
                    }
                }
            }
            true
        }.onFailure {
            Log.w(TAG, "sendVirtualTouch failed: ${it.cause?.message ?: it.message}")
        }.getOrDefault(false)
    }

    private val injectInputMethod by lazy {
        runCatching {
            InputManager::class.java.getMethod(
                "injectInputEvent",
                InputEvent::class.java,
                Int::class.javaPrimitiveType,
            )
        }.getOrNull()
    }

    private val motionSetDisplayIdMethod by lazy {
        runCatching {
            MotionEvent::class.java.getMethod("setDisplayId", Int::class.javaPrimitiveType)
        }.getOrNull()
    }

    private val keySetDisplayIdMethod by lazy {
        runCatching {
            KeyEvent::class.java.getMethod("setDisplayId", Int::class.javaPrimitiveType)
        }.getOrNull()
    }

    fun listActiveWindows(): Map<String, Int> = HashMap(activePackages)

    fun typeTextOnPackageDisplay(context: Context, pkg: String, text: String): Boolean {
        val displayId = activePackages[pkg] ?: return false
        val im = context.getSystemService(InputManager::class.java) ?: return false
        injectUtf8Text(im, displayId, text)
        return true
    }

    fun streamSession(
        context: Context,
        launchOnDisplay: (Intent, Bundle?) -> Boolean,
        params: JSONObject,
        sock: LocalSocket,
        rawIn: InputStream,
        rawOut: OutputStream,
    ) {
        val pkg = params.optString("package", "").trim()
        if (pkg.isEmpty()) {
            writeJsonLine(rawOut, JSONObject().put("ok", false).put("error", "Missing package"))
            return
        }
        val launchIntent = context.packageManager.getLaunchIntentForPackage(pkg)
        if (launchIntent == null) {
            writeJsonLine(rawOut, JSONObject().put("ok", false).put("error", "No launchable Activity for $pkg"))
            return
        }
        val appLabel = runCatching {
            val ai = context.packageManager.getApplicationInfo(pkg, 0)
            context.packageManager.getApplicationLabel(ai)?.toString()
        }.getOrNull()?.ifBlank { pkg } ?: pkg

        val dm = context.getSystemService(DisplayManager::class.java)
        val im = context.getSystemService(InputManager::class.java)
        val pm = context.getSystemService(PowerManager::class.java)
        if (dm == null) {
            writeJsonLine(rawOut, JSONObject().put("ok", false).put("error", "DisplayManager unavailable"))
            return
        }
        sendPowerHint(pm, POWER_HINT_LAUNCH, 1500)

        // Match Display 0's native physical resolution, refresh rate & densityDpi by default
        // so embedded Android apps and 3D games render at 1:1 native OLED sharpness and full
        // native refresh rate (e.g. 120 Hz) with identical Resources.getSystem() density.
        val defaultDisplay = dm.getDisplay(android.view.Display.DEFAULT_DISPLAY)
        val defaultMetrics = android.util.DisplayMetrics()
        @Suppress("DEPRECATION")
        defaultDisplay?.getRealMetrics(defaultMetrics)
        val nativeW = if (defaultMetrics.widthPixels in 320..MAX_VD_WIDTH) defaultMetrics.widthPixels else 1080
        val nativeH = if (defaultMetrics.heightPixels in 320..MAX_VD_HEIGHT) defaultMetrics.heightPixels else 2412
        val nativeDpi = if (defaultMetrics.densityDpi in 120..640) defaultMetrics.densityDpi else 420
        val nativeRefreshHz = defaultDisplay?.supportedModes
            ?.map { it.refreshRate }
            ?.filter { it in 30f..240f }
            ?.maxOrNull()
            ?: defaultDisplay?.refreshRate?.takeIf { it in 30f..240f }
            ?: 120f

        var curW = params.optInt("width", nativeW).coerceIn(320, MAX_VD_WIDTH)
        var curH = params.optInt("height", nativeH).coerceIn(320, MAX_VD_HEIGHT)
        val (initRawOrient, initOrientHint) = OrientationTracker.resolveInitialOrientation(context, launchIntent)
        if (OrientationTracker.isLandscapeHint(initOrientHint) && curW < curH) {
            val tmp = curW
            curW = curH
            curH = tmp
        }
        val reqDpi = params.optInt("dpi", 0)
        val dpi = if (reqDpi <= 0) nativeDpi else reqDpi.coerceIn(120, 640)

        val shmSlotBytes = maxOf(
            MIN_SHM_SLOT_BYTES,
            maxOf(nativeW, curW) * maxOf(nativeH, curH) * 4,
        )
        val shmTotalBytes = shmSlotBytes * 2

        val handlerThread = HandlerThread("andy-vd-$pkg", Process.THREAD_PRIORITY_URGENT_DISPLAY).apply { start() }
        val handler = Handler(handlerThread.looper)

        var reader: ImageReader? = null
        val deferredReaders = ArrayList<ImageReader>()
        var vd: VirtualDisplay? = null
        var sessionDisplayId: Int? = null
        var sessionTaskCallback: ((Boolean) -> Unit)? = null
        var sessionScreenListener: ((Boolean) -> Unit)? = null
        var clientVisible = true
        var clientFocused = true
        var imeVisible = false
        var imeInsetPx = 0
        var lastSentImeInsetPx = -1
        var lastSentImeVdH = -1
        val mainHandler = Handler(android.os.Looper.getMainLooper())
        var imeProbeWm: android.view.WindowManager? = null
        var imeProbeView: android.view.View? = null
        val vdSurfaceAttached = AtomicBoolean(true)
        val defaultDisplayState = defaultDisplay?.state
        screenAwake = if (defaultDisplayState != null) {
            defaultDisplayState == android.view.Display.STATE_ON ||
                defaultDisplayState == android.view.Display.STATE_ON_SUSPEND
        } else {
            pm?.isInteractive ?: true
        }
        var vdevRef: Any? = null
        var vTouchRef: VirtualTouchscreen? = null
        var vTouchW = curW
        var vTouchH = curH
        var appliedW = curW
        var appliedH = curH
        val vTouchLock = Any()
        var shmFile: File? = null
        var shmRaf: RandomAccessFile? = null
        var shmMap: MappedByteBuffer? = null
        var clientShmPath: String? = null

        val alive = AtomicBoolean(true)
        val frameCredits = AtomicInteger(2)
        val pendingDirty = AtomicBoolean(false)
        var nextSlot = 0
        var videoWindowStartMs = SystemClock.uptimeMillis()
        var videoFrameCount = 0
        var consecutiveActiveVideoSecs = 0
        var mediaSessionPlaying = false
        var sustainedVideoPlaying = false
        var appliedKeepScreenOn = false
        var screenWakeLock: PowerManager.WakeLock? = null
        var mediaSessionManager: MediaSessionManager? = null
        var activeSessionsListener: MediaSessionManager.OnActiveSessionsChangedListener? = null
        val attachedControllers = ArrayList<Pair<MediaController, MediaController.Callback>>()
        val outLock = Any()
        val bufOut = BufferedOutputStream(rawOut, 64 * 1024)
        var rowBuf = ByteArray(0)
        var frameBuf: ByteArray? = null
        val hdrBuf = ByteBuffer.allocate(20).order(ByteOrder.LITTLE_ENDIAN)
        val safePkg = pkg.replace(Regex("[^A-Za-z0-9._-]"), "_")

        fun sendStreamControl(kind: Int, arg0: Int, arg1: Int = 0) {
            synchronized(outLock) {
                if (!alive.get()) return
                runCatching {
                    hdrBuf.clear()
                    hdrBuf.putInt(FRAME_CTRL_MAGIC_LE)
                    hdrBuf.putInt(kind)
                    hdrBuf.putInt(arg0)
                    hdrBuf.putInt(arg1)
                    hdrBuf.putInt(0)
                    bufOut.write(hdrBuf.array(), 0, 20)
                    bufOut.flush()
                }
            }
        }

        fun releaseScreenWakeLock() {
            runCatching {
                if (screenWakeLock?.isHeld == true) {
                    screenWakeLock?.release()
                }
            }
        }

        fun syncKeepScreenOn() {
            val want = alive.get() && clientVisible && screenAwake && vdSurfaceAttached.get() &&
                (mediaSessionPlaying || sustainedVideoPlaying)
            if (want == appliedKeepScreenOn) return
            appliedKeepScreenOn = want
            if (want) {
                if (pm != null) {
                    @Suppress("DEPRECATION")
                    val wl = screenWakeLock ?: pm.newWakeLock(
                        PowerManager.SCREEN_BRIGHT_WAKE_LOCK or PowerManager.ON_AFTER_RELEASE,
                        "andy:vd-video-$safePkg",
                    ).apply {
                        setReferenceCounted(false)
                        screenWakeLock = this
                    }
                    runCatching {
                        if (!wl.isHeld) wl.acquire(4 * 60 * 60 * 1000L)
                    }
                }
                pokeUserActivity(context)
            } else {
                releaseScreenWakeLock()
            }
            sendStreamControl(CTRL_KEEP_SCREEN_ON, if (want) 1 else 0)
            Log.i(TAG, "KeepScreenOn=$want for $pkg (media=$mediaSessionPlaying, video=$sustainedVideoPlaying)")
        }

        val videoStopRunnable = Runnable {
            if (!alive.get()) return@Runnable
            consecutiveActiveVideoSecs = 0
            videoFrameCount = 0
            if (sustainedVideoPlaying) {
                sustainedVideoPlaying = false
                syncKeepScreenOn()
            }
        }

        fun noteActiveVideoFrame() {
            if (!clientVisible || !screenAwake || !vdSurfaceAttached.get()) return
            val now = SystemClock.uptimeMillis()
            if (now - videoWindowStartMs >= 1000L) {
                if (videoFrameCount >= 12) {
                    consecutiveActiveVideoSecs += 1
                    if (consecutiveActiveVideoSecs >= 2 && !sustainedVideoPlaying) {
                        sustainedVideoPlaying = true
                        syncKeepScreenOn()
                    }
                    if (sustainedVideoPlaying) {
                        handler.removeCallbacks(videoStopRunnable)
                        handler.postDelayed(videoStopRunnable, 2_500L)
                    }
                } else {
                    consecutiveActiveVideoSecs = 0
                    if (sustainedVideoPlaying) {
                        handler.removeCallbacks(videoStopRunnable)
                        sustainedVideoPlaying = false
                        syncKeepScreenOn()
                    }
                }
                videoWindowStartMs = now
                videoFrameCount = 1
            } else {
                videoFrameCount += 1
            }
        }

        fun recomputeMediaSessionPlaying() {
            val playing = attachedControllers.any { (ctrl, _) ->
                ctrl.playbackState?.state == PlaybackState.STATE_PLAYING
            }
            if (playing != mediaSessionPlaying) {
                mediaSessionPlaying = playing
                syncKeepScreenOn()
            }
        }

        fun bindMediaControllers(controllers: List<MediaController>?) {
            for ((ctrl, cb) in attachedControllers) {
                runCatching { ctrl.unregisterCallback(cb) }
            }
            attachedControllers.clear()
            for (ctrl in controllers.orEmpty()) {
                if (ctrl.packageName != pkg) continue
                val cb = object : MediaController.Callback() {
                    override fun onPlaybackStateChanged(state: PlaybackState?) {
                        if (alive.get()) recomputeMediaSessionPlaying()
                    }

                    override fun onSessionDestroyed() {
                        if (alive.get()) recomputeMediaSessionPlaying()
                    }
                }
                runCatching {
                    ctrl.registerCallback(cb, handler)
                    attachedControllers.add(ctrl to cb)
                }
            }
            recomputeMediaSessionPlaying()
        }

        // Zero-copy GPU-to-GPU DMA-BUF path: enabled when client advertises zwp_linux_dmabuf_v1
        // and libandy_vd_dmabuf.so is loaded. Automatically degrades to single-memcpy wl_shm if
        // the host SELinux policy strips SCM_RIGHTS gralloc fds (client reports KIND_ACK_FRAME b=-1).
        val useDmabuf = AtomicBoolean(params.optBoolean("dmabuf", false) && AndyDmabufBridge.isAvailable())
        val retainedLock = Any()
        val retainedDmabufImages = ArrayDeque<android.media.Image>(3)
        fun releaseRetainedDmabuf(keepCount: Int) {
            synchronized(retainedLock) {
                while (retainedDmabufImages.size > keepCount) {
                    runCatching { retainedDmabufImages.removeFirst().close() }
                }
            }
        }

        // Allocate double-buffered regular shared backing file in `/data/andy/run` (`/run/andy` in Linux)
        // so `fstat(fd).st_size == SHM_TOTAL_BYTES` for Wayland `wl_shm_create_pool` (unlike `/dev/ashmem`
        // whose `st_size == 0` is rejected by `libwayland-server`) and with zero MLS `SCM_RIGHTS` FD barrier.
        var useShm = false
        if (!useDmabuf.get()) {
            runCatching {
                val f = File("/data/andy/run/vd-$safePkg.shm")
                if (f.exists()) f.delete()
                val raf = RandomAccessFile(f, "rw")
                raf.setLength(shmTotalBytes.toLong())
                Os.chmod(f.absolutePath, 438 /* 0666: libwayland-server shm_create_pool mmaps PROT_READ | PROT_WRITE */)
                val mapped = raf.channel.map(FileChannel.MapMode.READ_WRITE, 0L, shmTotalBytes.toLong())
                shmFile = f
                shmRaf = raf
                shmMap = mapped
                clientShmPath = "/run/andy/vd-$safePkg.shm"
                useShm = true
            }.onFailure {
                Log.w(TAG, "Shared file pool unavailable (${it.message}), using framed socket fallback")
                runCatching { shmRaf?.close() }
                runCatching { shmFile?.delete() }
                shmRaf = null
                shmFile = null
                shmMap = null
                clientShmPath = null
            }
        }

        fun syncImeState(forceSend: Boolean = false) {
            val wantImeActive = alive.get() && imeVisible && imeInsetPx > 0 &&
                clientVisible && clientFocused && screenAwake && vdSurfaceAttached.get()
            val changed = if (wantImeActive) {
                imeActivePackages.add(pkg)
            } else {
                imeActivePackages.remove(pkg)
            }
            if (changed) {
                updateSurfaceFocusableForIme()
                val did = sessionDisplayId
                if (wantImeActive && did != null) {
                    housekeepingExecutor.execute {
                        if (alive.get()) focusTaskOnDisplay(context, pkg, did)
                    }
                    housekeepingExecutor.schedule(
                        { if (alive.get()) focusTaskOnDisplay(context, pkg, did) },
                        80L,
                        TimeUnit.MILLISECONDS,
                    )
                }
            }
            val effectiveInset = if (wantImeActive) imeInsetPx else 0
            if (forceSend || effectiveInset != lastSentImeInsetPx || curH != lastSentImeVdH) {
                lastSentImeInsetPx = effectiveInset
                lastSentImeVdH = curH
                sendStreamControl(CTRL_IME_INSET, effectiveInset, curH)
            }
        }

        fun syncDisplaySurfaceState() {
            if (!alive.get()) return
            val wantOn = clientVisible && screenAwake
            if (wantOn && !vdSurfaceAttached.get()) {
                val ir = reader ?: return
                runCatching { vd?.surface = ir.surface }
                vdSurfaceAttached.set(true)
                frameCredits.set(2)
                pendingDirty.set(false)
                syncKeepScreenOn()
                syncImeState()
                Log.i(TAG, "Resumed VirtualDisplay id=$sessionDisplayId ($pkg)")
            } else if (!wantOn && vdSurfaceAttached.getAndSet(false)) {
                handler.removeCallbacks(videoStopRunnable)
                consecutiveActiveVideoSecs = 0
                sustainedVideoPlaying = false
                syncKeepScreenOn()
                syncImeState()
                runCatching { vd?.surface = null }
                releaseRetainedDmabuf(0)
                pendingDirty.set(false)
                Log.i(TAG, "Suspended VirtualDisplay id=$sessionDisplayId ($pkg) clientVisible=$clientVisible screenAwake=$screenAwake")
            }
        }

        fun drainLatestImage(ir: ImageReader) {
            if (!alive.get() || !vdSurfaceAttached.get()) return
            if (frameCredits.get() <= 0) {
                // Client Wayland surface is awaiting compositor VSYNC or minimized/off-screen (Home!):
                // mark dirty and do ZERO pixel readback / ZERO socket I/O until KIND_ACK_FRAME arrives!
                pendingDirty.set(true)
                if (frameCredits.get() <= 0) return
                pendingDirty.set(false)
            }
            val img = runCatching { ir.acquireLatestImage() }.getOrNull() ?: return
            var keepImage = false
            try {
                if (useDmabuf.get()) {
                    // Wait for the Android producer GPU acquire fence before exposing the DMA-BUF
                    // to the nested Wayland compositor (eliminates half-rendered tile artifacts).
                    runCatching {
                        val fence = img.fence
                        try {
                            if (fence.isValid) fence.await(java.time.Duration.ofMillis(50))
                        } finally {
                            fence.close()
                        }
                    }
                    val hb = runCatching { img.hardwareBuffer }.getOrNull()
                    if (hb != null) {
                        try {
                            val info = AndyDmabufBridge.extract(hb)
                            if (info != null) {
                                try {
                                    val drmFmt = if (info.ahbFormat == HardwareBuffer.RGBX_8888) {
                                        DRM_FORMAT_XBGR8888
                                    } else {
                                        DRM_FORMAT_ABGR8888
                                    }
                                    frameCredits.decrementAndGet()
                                    var sent = false
                                    synchronized(outLock) {
                                        if (alive.get()) {
                                            bufOut.flush()
                                            hdrBuf.clear()
                                            hdrBuf.putInt(FRAME_DMABUF_MAGIC_LE)
                                            hdrBuf.putInt(info.width)
                                            hdrBuf.putInt(info.height)
                                            hdrBuf.putInt(info.stridePixels * 4)
                                            hdrBuf.putInt(drmFmt)
                                            sock.setFileDescriptorsForSend(arrayOf(info.pfd.fileDescriptor))
                                            try {
                                                rawOut.write(hdrBuf.array(), 0, 20)
                                                rawOut.flush()
                                            } finally {
                                                runCatching { sock.setFileDescriptorsForSend(null) }
                                            }
                                            sent = true
                                        }
                                    }
                                    if (sent) {
                                        noteActiveVideoFrame()
                                        // Pin the 3 most recent in-flight/displayed Images in the 5-slot
                                        // BufferQueue so Android RenderThread cannot overwrite a buffer
                                        // that Hyprland / Adreno is still compositing at 120 Hz.
                                        keepImage = true
                                        synchronized(retainedLock) {
                                            retainedDmabufImages.addLast(img)
                                            while (retainedDmabufImages.size > 3) {
                                                runCatching { retainedDmabufImages.removeFirst().close() }
                                            }
                                        }
                                    }
                                    return
                                } finally {
                                    runCatching { info.pfd.close() }
                                }
                            }
                        } finally {
                            runCatching { hb.close() }
                        }
                    }
                }
                val w = img.width
                val h = img.height
                val plane = img.planes[0]
                val src = plane.buffer
                val pixelStride = plane.pixelStride
                val rowStride = plane.rowStride
                val tightRow = w * 4
                val tightBytes = tightRow * h
                if (pixelStride != 4 || tightBytes <= 0) return

                val mapped = shmMap
                val stridedBytes = rowStride * h
                val lastRowEnd = (h - 1) * rowStride + tightRow
                if (useShm && mapped != null && tightBytes <= shmSlotBytes) {
                    frameCredits.decrementAndGet()
                    val slot = nextSlot and 1
                    nextSlot = (nextSlot + 1) and 1
                    val baseOff = slot * shmSlotBytes
                    val outStride: Int
                    synchronized(outLock) {
                        if (!alive.get()) return
                        if (rowStride == tightRow) {
                            src.position(0)
                            src.limit(tightBytes)
                            mapped.position(baseOff)
                            mapped.put(src)
                            outStride = tightRow
                        } else if (stridedBytes <= shmSlotBytes && src.capacity() >= lastRowEnd) {
                            // Fast single-memcpy strided path: wl_shm_pool_create_buffer natively
                            // supports arbitrary rowStride, eliminating 2,188 Java per-row copies/frame.
                            val copyBytes = minOf(stridedBytes, src.capacity())
                            src.position(0)
                            src.limit(copyBytes)
                            mapped.position(baseOff)
                            mapped.put(src)
                            outStride = rowStride
                        } else {
                            if (rowBuf.size < tightRow) rowBuf = ByteArray(tightRow)
                            for (y in 0 until h) {
                                src.position(y * rowStride)
                                src.get(rowBuf, 0, tightRow)
                                mapped.position(baseOff + y * tightRow)
                                mapped.put(rowBuf, 0, tightRow)
                            }
                            outStride = tightRow
                        }
                        hdrBuf.clear()
                        hdrBuf.putInt(FRAME_SHM_MAGIC_LE)
                        hdrBuf.putInt(w)
                        hdrBuf.putInt(h)
                        hdrBuf.putInt(outStride)
                        hdrBuf.putInt(slot)
                        bufOut.write(hdrBuf.array(), 0, 20)
                        bufOut.flush()
                    }
                    noteActiveVideoFrame()
                } else {
                    frameCredits.decrementAndGet()
                    var fb = frameBuf
                    if (fb == null || fb.size < tightBytes) {
                        fb = ByteArray(tightBytes)
                        frameBuf = fb
                    }
                    if (rowStride == tightRow) {
                        src.position(0)
                        src.get(fb, 0, tightBytes)
                    } else {
                        var dstOff = 0
                        for (y in 0 until h) {
                            src.position(y * rowStride)
                            src.get(fb, dstOff, tightRow)
                            dstOff += tightRow
                        }
                    }
                    synchronized(outLock) {
                        if (!alive.get()) return
                        hdrBuf.clear()
                        hdrBuf.putInt(FRAME_MAGIC_LE)
                        hdrBuf.putInt(w)
                        hdrBuf.putInt(h)
                        hdrBuf.putInt(tightRow)
                        hdrBuf.putInt(tightBytes)
                        bufOut.write(hdrBuf.array(), 0, 20)
                        bufOut.write(fb, 0, tightBytes)
                        bufOut.flush()
                    }
                }
            } catch (_: java.io.IOException) {
                alive.set(false)
            } catch (e: Exception) {
                // Transient IllegalStateException during VirtualDisplay ImageReader resize swap is harmless.
                Log.d(TAG, "drainLatestImage transient error during swap: ${e.message}")
            } finally {
                if (!keepImage) {
                    runCatching { img.close() }
                }
            }
        }

        fun createReader(w: Int, h: Int): ImageReader {
            val ir = if (useDmabuf.get()) {
                // Pure GPU-only DMA-BUF usage (no CPU_READ_RARELY) allows GPU bandwidth compression
                // and avoids CPU cache coherency overhead; 5 slots allow pinning 3 in-flight/displayed
                // frames while Android RenderThread renders into slots 4-5 without tearing.
                ImageReader.newInstance(
                    w,
                    h,
                    PixelFormat.RGBA_8888,
                    5,
                    HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE or
                        HardwareBuffer.USAGE_GPU_COLOR_OUTPUT,
                )
            } else {
                ImageReader.newInstance(w, h, PixelFormat.RGBA_8888, 3)
            }
            return ir.apply {
                setOnImageAvailableListener({ r -> drainLatestImage(r) }, handler)
            }
        }

        fun buildVdConfig(flags: Int): VirtualDisplayConfig {
            val b = VirtualDisplayConfig.Builder("andy-win-$pkg", curW, curH, dpi)
                .setSurface(reader!!.surface)
                .setFlags(flags)
            runCatching {
                VirtualDisplayConfig.Builder::class.java
                    .getMethod("setRequestedRefreshRate", Float::class.javaPrimitiveType)
                    .invoke(b, nativeRefreshHz)
            }
            return b.build()
        }

        try {
            reader = createReader(curW, curH)
            val baseFlags = DisplayManager.VIRTUAL_DISPLAY_FLAG_PUBLIC or
                DisplayManager.VIRTUAL_DISPLAY_FLAG_OWN_CONTENT_ONLY
            // VirtualDevice displays automatically inherit VIRTUAL_DISPLAY_FLAG_DEVICE_DISPLAY_GROUP
            // and VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED from LOCK_STATE_ALWAYS_UNLOCKED.
            val vdevCandidateFlags = intArrayOf(
                baseFlags or VIRTUAL_DISPLAY_FLAG_TRUSTED or VIRTUAL_DISPLAY_FLAG_SECURE or VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH or VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL,
                baseFlags or VIRTUAL_DISPLAY_FLAG_TRUSTED or VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH or VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL,
                baseFlags or VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH or VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL,
                baseFlags,
            )
            // Fallback DisplayManager path (when no VirtualDevice is available) requests its own
            // always-unlocked display group so secondary-display KeyguardPresentation never occludes
            // embedded apps once the host session lockscreen has already authenticated the user.
            val dmCandidateFlags = intArrayOf(
                baseFlags or VIRTUAL_DISPLAY_FLAG_TRUSTED or VIRTUAL_DISPLAY_FLAG_SECURE or VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH or VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL or VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP or VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED,
                baseFlags or VIRTUAL_DISPLAY_FLAG_TRUSTED or VIRTUAL_DISPLAY_FLAG_SUPPORTS_TOUCH or VIRTUAL_DISPLAY_FLAG_DESTROY_CONTENT_ON_REMOVAL or VIRTUAL_DISPLAY_FLAG_OWN_DISPLAY_GROUP or VIRTUAL_DISPLAY_FLAG_ALWAYS_UNLOCKED,
                *vdevCandidateFlags,
            )
            var created: VirtualDisplay? = null
            var lastErr: Throwable? = null
            val vdev = ensureVirtualDevice(context)
            if (vdev != null) {
                for (flags in vdevCandidateFlags) {
                    created = runCatching {
                        val cfg = buildVdConfig(flags)
                        val createVdMethod = vdev.javaClass.getMethod(
                            "createVirtualDisplay",
                            VirtualDisplayConfig::class.java,
                            java.util.concurrent.Executor::class.java,
                            VirtualDisplay.Callback::class.java,
                        )
                        createVdMethod.invoke(vdev, cfg, null, null) as VirtualDisplay
                    }.onFailure { lastErr = it.cause ?: it }.getOrNull()
                    if (created != null) {
                        vdevRef = vdev
                        Log.i(TAG, "Created VirtualDevice display id=${created.display.displayId} for $pkg (${curW}x${curH}@${nativeRefreshHz}Hz ${dpi}dpi flags=0x${flags.toString(16)} dmabuf=${useDmabuf.get()})")
                        break
                    }
                }
            }
            if (created == null) {
                for (flags in dmCandidateFlags) {
                    created = runCatching {
                        dm.createVirtualDisplay(buildVdConfig(flags), handler, null)
                    }.recoverCatching {
                        dm.createVirtualDisplay(
                            "andy-win-$pkg",
                            curW,
                            curH,
                            dpi,
                            reader!!.surface,
                            flags,
                            null,
                            handler,
                        )
                    }.onFailure { lastErr = it }.getOrNull()
                    if (created != null) {
                        Log.i(TAG, "Created VirtualDisplay id=${created.display.displayId} for $pkg (${curW}x${curH}@${nativeRefreshHz}Hz ${dpi}dpi flags=0x${flags.toString(16)} dmabuf=${useDmabuf.get()})")
                        break
                    }
                }
            }
            if (created == null) {
                writeJsonLine(rawOut, JSONObject().put("ok", false).put("error", "createVirtualDisplay failed: ${lastErr?.message}"))
                return
            }
            vd = created
            val displayId = created.display.displayId
            sessionDisplayId = displayId
            if (vdevRef != null) {
                synchronized(vTouchLock) {
                    vTouchW = curW
                    vTouchH = curH
                    vTouchRef = createVirtualTouchscreen(vdevRef!!, displayId, vTouchW, vTouchH, safePkg)
                }
            }
            activePackages[pkg] = displayId
            windowWaiters.remove(pkg)?.forEach { it.complete(displayId) }
            lastFocusedPackage = pkg
            enableLocalImeOnDisplay(displayId)
            OrientationTracker.activeInstance?.notifySessionStarted(pkg, initRawOrient)

            // Attach a passive 1xMATCH_PARENT invisible overlay on this VirtualDisplay so
            // WindowInsets.Type.ime() changes are reported without polling:
            // - keeps Display 0's SurfaceActivity non-focusable while the embedded IME is visible
            //   so InputDispatcher never steals focus away from the typing app on every key tap;
            // - forwards CTRL_IME_INSET to `andy-app-window` so session edge-back strips stay
            //   clear of the IME's outer keys.
            mainHandler.post {
                if (!alive.get()) return@post
                runCatching {
                    val displayCtx = context.createDisplayContext(created.display)
                    val wm = displayCtx.getSystemService(android.view.WindowManager::class.java) ?: return@runCatching
                    var lastLoggedVis = false
                    var lastLoggedBottom = -1
                    val probe = android.view.View(displayCtx).apply {
                        alpha = 0f
                        setWillNotDraw(true)
                        setOnApplyWindowInsetsListener { _, insets ->
                            val vis = insets.isVisible(android.view.WindowInsets.Type.ime())
                            val bottom = if (vis) {
                                insets.getInsets(android.view.WindowInsets.Type.ime()).bottom.coerceAtLeast(0)
                            } else {
                                0
                            }
                            if (vis != lastLoggedVis || bottom != lastLoggedBottom) {
                                lastLoggedVis = vis
                                lastLoggedBottom = bottom
                                Log.i(TAG, "IME inset changed for $pkg (display=$displayId): vis=$vis bottom=$bottom")
                            }
                            handler.post {
                                if (!alive.get()) return@post
                                imeVisible = vis && bottom > 0
                                imeInsetPx = bottom
                                syncImeState()
                            }
                            insets
                        }
                    }
                    @Suppress("DEPRECATION")
                    val lp = android.view.WindowManager.LayoutParams(
                        1,
                        android.view.WindowManager.LayoutParams.MATCH_PARENT,
                        android.view.WindowManager.LayoutParams.TYPE_SYSTEM_OVERLAY,
                        android.view.WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                            android.view.WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
                            android.view.WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL or
                            android.view.WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN,
                        PixelFormat.TRANSLUCENT,
                    ).apply {
                        gravity = android.view.Gravity.START or android.view.Gravity.TOP
                        title = "andy-ime-probe-$displayId"
                        setFitInsetsTypes(0)
                        // TYPE_SYSTEM_OVERLAY sits above TYPE_INPUT_METHOD in z-order, so request
                        // the display's raw insets state to observe IME visibility and height.
                        runCatching {
                            android.view.WindowManager.LayoutParams::class.java
                                .getField("receiveInsetsIgnoringZOrder").setBoolean(this, true)
                        }.onFailure {
                            Log.w(TAG, "receiveInsetsIgnoringZOrder unavailable: ${it.message}")
                        }
                        runCatching {
                            val pf = android.view.WindowManager.LayoutParams::class.java.getField("privateFlags")
                            val trusted = android.view.WindowManager.LayoutParams::class.java
                                .getField("PRIVATE_FLAG_TRUSTED_OVERLAY").getInt(null)
                            pf.setInt(this, pf.getInt(this) or trusted)
                        }
                    }
                    wm.addView(probe, lp)
                    imeProbeWm = wm
                    imeProbeView = probe
                }.onFailure {
                    Log.w(TAG, "IME inset probe unavailable for $pkg (display=$displayId): ${it.message}")
                }
            }

            // Send handshake ACK (advertising `/run/andy/vd-<pkg>.shm` zero-copy `wl_shm_pool` backing file)
            val _unusedSock = sock
            synchronized(outLock) {
                val ackObj = JSONObject()
                    .put("ok", true)
                    .put("displayId", displayId)
                    .put("width", curW)
                    .put("height", curH)
                    .put("dpi", dpi)
                    .put("label", appLabel)
                val sp = clientShmPath
                if (useShm && sp != null) {
                    ackObj.put("shmPath", sp)
                    ackObj.put("shmTotalBytes", shmTotalBytes)
                    ackObj.put("shmSlotBytes", shmSlotBytes)
                }
                writeJsonLine(bufOut, ackObj)
            }

            // Remove any stale RecentTasks for `pkg` from previous VirtualDisplay sessions so
            // multi-instance apps (e.g. Chrome's 5-window hard cap) never accumulate ghost windows
            // across open/close cycles.
            removePackageRecentTasks(context, pkg)

            // Launch the Android Activity directly onto the VirtualDisplay via top-app proxy.
            // Never set FLAG_ACTIVITY_MULTIPLE_TASK: multi-instance apps like Chrome have a hard
            // 5-window cap and would spawn a new persistent window on every VirtualDisplay session.
            launchIntent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            val opts = ActivityOptions.makeBasic().setLaunchDisplayId(displayId).toBundle()
            val launched = launchOnDisplay(launchIntent, opts)
            Log.i(TAG, "Launched $pkg onto VirtualDisplay id=$displayId ok=$launched")
            housekeepingExecutor.schedule(
                { if (alive.get()) focusTaskOnDisplay(context, pkg, displayId) },
                120L,
                TimeUnit.MILLISECONDS,
            )

            // Guard multi-Activity splash -> main transitions: ensure tasks belonging to `pkg`
            // never escape onto Display 0 (keeping Linux desktop 100% focused on Display 0).
            // Runs on the background housekeeping executor so it never stalls the URGENT_DISPLAY
            // ImageReader frame pump.
            for (delayMs in longArrayOf(80L, 250L, 600L, 1200L, 2500L)) {
                housekeepingExecutor.schedule(
                    {
                        if (!alive.get()) return@schedule
                        keepPackageTasksOnDisplay(context, pkg, displayId)
                        OrientationTracker.activeInstance?.refreshTaskOrientation(pkg, displayId)
                    },
                    delayMs,
                    TimeUnit.MILLISECONDS,
                )
            }

            // Event-driven liveness & display-pinning: triggered strictly by TaskStackListener
            // (onTaskMovedToFront / onTaskRemoved) and KIND_BACK — ZERO periodic polling!
            val emptyTaskStrikes = AtomicInteger(0)
            var pendingLiveness: ScheduledFuture<*>? = null
            val livenessLock = Any()
            val livenessChecker = object : Runnable {
                override fun run() {
                    if (!alive.get()) return
                    keepPackageTasksOnDisplay(context, pkg, displayId)
                    OrientationTracker.activeInstance?.refreshTaskOrientation(pkg, displayId)
                    if (hasLiveTaskForSession(context, pkg, displayId)) {
                        emptyTaskStrikes.set(0)
                    } else if (emptyTaskStrikes.incrementAndGet() >= 2) {
                        Log.i(TAG, "All tasks finished for $pkg on VirtualDisplay id=$displayId; closing Wayland window")
                        alive.set(false)
                        runCatching { Os.shutdown(sock.fileDescriptor, android.system.OsConstants.SHUT_RDWR) }
                        runCatching { sock.close() }
                    } else {
                        synchronized(livenessLock) {
                            pendingLiveness = housekeepingExecutor.schedule(this, 350L, TimeUnit.MILLISECONDS)
                        }
                    }
                }
            }
            val taskCallback: (Boolean) -> Unit = { removed ->
                if (alive.get()) {
                    synchronized(livenessLock) {
                        pendingLiveness?.cancel(false)
                        pendingLiveness = housekeepingExecutor.schedule(
                            livenessChecker,
                            if (removed) 150L else 50L,
                            TimeUnit.MILLISECONDS,
                        )
                    }
                }
            }
            sessionTaskCallback = taskCallback
            activeTaskCallbacks[pkg] = taskCallback
            val screenListener: (Boolean) -> Unit = { _ ->
                if (alive.get()) {
                    handler.post { syncDisplaySurfaceState() }
                }
            }
            sessionScreenListener = screenListener
            activeScreenListeners[pkg] = screenListener
            if (!screenAwake) {
                handler.post { syncDisplaySurfaceState() }
            }
            // Event-driven media session tracking: inhibits both Android Display 0 timeout and
            // Wayland idle lock (`zwp_idle_inhibit_manager_v1`) while this visible app plays video,
            // releasing immediately on pause, finish, minimize, or screen-off (zero polling).
            handler.post {
                if (!alive.get()) return@post
                runCatching {
                    val msm = context.getSystemService(MediaSessionManager::class.java) ?: return@runCatching
                    val notifComp = ComponentName(context, AndyNotificationListenerService::class.java)
                    val listener = MediaSessionManager.OnActiveSessionsChangedListener { list ->
                        if (alive.get()) bindMediaControllers(list)
                    }
                    msm.addOnActiveSessionsChangedListener(listener, notifComp, handler)
                    mediaSessionManager = msm
                    activeSessionsListener = listener
                    bindMediaControllers(msm.getActiveSessions(notifComp))
                }.onFailure {
                    Log.d(TAG, "MediaSession idle-inhibit listener unavailable for $pkg: ${it.message}")
                }
            }

            val din = DataInputStream(rawIn)
            val pkt = ByteArray(24)
            val pktBuf = ByteBuffer.wrap(pkt).order(ByteOrder.LITTLE_ENDIAN)
            val pointers = LinkedHashMap<Int, Pair<Float, Float>>()
            val touchDeviceId = resolveTouchDeviceId()
            runCatching { android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY) }
            var downTimeMs = 0L

            while (alive.get()) {
                try {
                    din.readFully(pkt)
                } catch (_: Exception) {
                    break
                }
                pktBuf.rewind()
                val magic = pktBuf.int
                if (magic != INPUT_MAGIC_LE) break
                val kind = pktBuf.int
                val a = pktBuf.int
                val b = pktBuf.int
                val x = pktBuf.float
                val y = pktBuf.float

                when (kind) {
                    KIND_ACK_FRAME -> {
                        if (b == -1 && useDmabuf.compareAndSet(true, false)) {
                            Log.i(TAG, "Client reported DMA-BUF fd unavailable for $pkg; falling back cleanly to CPU-readable ImageReader")
                            val targetW = curW
                            val targetH = curH
                            handler.post {
                                if (!alive.get()) return@post
                                releaseRetainedDmabuf(0)
                                val oldReader = reader
                                val cpuReader = ImageReader.newInstance(targetW, targetH, PixelFormat.RGBA_8888, 3).apply {
                                    setOnImageAvailableListener({ r -> drainLatestImage(r) }, handler)
                                }
                                reader = cpuReader
                                runCatching { vd?.surface = cpuReader.surface }
                                if (oldReader != null) {
                                    deferredReaders.add(oldReader)
                                    handler.postDelayed({
                                        if (deferredReaders.remove(oldReader)) {
                                            runCatching { oldReader.close() }
                                        }
                                    }, 200L)
                                }
                            }
                        } else {
                            releaseRetainedDmabuf(1)
                        }
                        frameCredits.updateAndGet { minOf(it + 1, 2) }
                        if (pendingDirty.getAndSet(false)) {
                            val ir = reader
                            if (ir != null) {
                                handler.post { drainLatestImage(ir) }
                            }
                        }
                    }
                    KIND_TOUCH -> {
                        if (a == TOUCH_DOWN) {
                            val focusChanged = (lastFocusedPackage != pkg)
                            lastFocusedPackage = pkg
                            if (focusChanged) {
                                housekeepingExecutor.execute {
                                    if (alive.get()) focusTaskOnDisplay(context, pkg, displayId)
                                }
                            }
                        }
                        if (a == TOUCH_DOWN || a == TOUCH_MOVE) {
                            boostInteraction(pm, 250)
                        }
                        val handledByUinput = synchronized(vTouchLock) {
                            val vt = vTouchRef
                            vt != null && sendVirtualTouch(vt, a, b, x, y, appliedW, appliedH, vTouchW, vTouchH, pointers)
                        }
                        if (!handledByUinput && im != null) {
                            downTimeMs = injectTouch(im, displayId, touchDeviceId, a, b, x, y, pointers, downTimeMs)
                        }
                    }
                    KIND_KEY -> {
                        if (im != null) {
                            val keyCode = mapLinuxKeyToAndroid(b)
                            if (keyCode == KeyEvent.KEYCODE_BACK && a == 0) {
                                focusTaskOnDisplay(context, pkg, displayId)
                                injectKeyDownUp(im, displayId, KeyEvent.KEYCODE_BACK)
                                handler.removeCallbacks(livenessChecker)
                                handler.postDelayed(livenessChecker, 450L)
                            } else if (keyCode == KeyEvent.KEYCODE_FORWARD && a == 0) {
                                focusTaskOnDisplay(context, pkg, displayId)
                                injectKeyDownUp(im, displayId, KeyEvent.KEYCODE_FORWARD)
                            } else if (keyCode != KeyEvent.KEYCODE_BACK && keyCode != KeyEvent.KEYCODE_FORWARD) {
                                if (a == 0) {
                                    focusTaskOnDisplay(context, pkg, displayId)
                                    injectKeyDownUp(im, displayId, keyCode)
                                }
                            }
                        }
                    }
                    KIND_BACK -> {
                        if (im != null) {
                            focusTaskOnDisplay(context, pkg, displayId)
                            injectKeyDownUp(im, displayId, KeyEvent.KEYCODE_BACK)
                            handler.removeCallbacks(livenessChecker)
                            handler.postDelayed(livenessChecker, 450L)
                        }
                    }
                    KIND_FORWARD -> {
                        if (im != null) {
                            focusTaskOnDisplay(context, pkg, displayId)
                            injectKeyDownUp(im, displayId, KeyEvent.KEYCODE_FORWARD)
                        }
                    }
                    KIND_ENTER -> {
                        if (im != null) {
                            focusTaskOnDisplay(context, pkg, displayId)
                            injectKeyDownUp(im, displayId, KeyEvent.KEYCODE_ENTER)
                        }
                    }
                    KIND_RESIZE -> {
                        val nw = a.coerceIn(320, MAX_VD_WIDTH)
                        val nh = b.coerceIn(320, MAX_VD_HEIGHT)
                        if (nw != curW || nh != curH) {
                            curW = nw
                            curH = nh
                            val targetW = curW
                            val targetH = curH
                            handler.post {
                                if (!alive.get()) return@post
                                frameCredits.set(2)
                                pendingDirty.set(false)
                                val oldImages = synchronized(retainedLock) {
                                    val copy = ArrayList(retainedDmabufImages)
                                    retainedDmabufImages.clear()
                                    copy
                                }
                                val oldReader = reader
                                val newReader = createReader(targetW, targetH)
                                reader = newReader
                                runCatching {
                                    vd?.resize(targetW, targetH, dpi)
                                    if (vdSurfaceAttached.get()) {
                                        vd?.surface = newReader.surface
                                    }
                                }
                                synchronized(vTouchLock) {
                                    appliedW = targetW
                                    appliedH = targetH
                                }
                                syncImeState()
                                // Keep the existing uinput VirtualTouchscreen intact across resizes:
                                // closing & recreating it toggles CONFIG_TOUCHSCREEN, which causes
                                // Activities like WhatsApp RegisterPhone (configChanges=0xfb0) to
                                // destroy/recreate and dismiss the on-screen keyboard immediately on open.
                                // TouchInputMapper maps [0..vTouchW)x[0..vTouchH) linearly to the
                                // resized display, and sendVirtualTouch() scales (x,y) accordingly.
                                // Defer old ImageReader close so SurfaceFlinger finishes switching buffers cleanly.
                                if (oldReader != null || oldImages.isNotEmpty()) {
                                    if (oldReader != null) deferredReaders.add(oldReader)
                                    handler.postDelayed({
                                        oldImages.forEach { runCatching { it.close() } }
                                        if (oldReader != null && deferredReaders.remove(oldReader)) {
                                            runCatching { oldReader.close() }
                                        }
                                    }, 200L)
                                }
                                Log.i(TAG, "Resized VirtualDisplay id=$displayId ($pkg) -> ${targetW}x${targetH}@${dpi}dpi")
                            }
                        }
                    }
                    KIND_VISIBILITY -> {
                        val visible = (a != 0)
                        if (visible) {
                            lastFocusedPackage = pkg
                            housekeepingExecutor.execute {
                                if (alive.get()) focusTaskOnDisplay(context, pkg, displayId)
                            }
                        }
                        handler.post {
                            if (!alive.get()) return@post
                            if (clientVisible != visible) {
                                clientVisible = visible
                                syncDisplaySurfaceState()
                            }
                        }
                    }
                    KIND_FOCUS -> {
                        val focused = (a != 0)
                        if (focused) {
                            lastFocusedPackage = pkg
                        }
                        handler.post {
                            if (!alive.get()) return@post
                            if (clientFocused != focused) {
                                clientFocused = focused
                                syncImeState()
                            }
                        }
                    }
                    KIND_CLOSE -> {
                        Log.i(TAG, "Client requested close for $pkg (VirtualDisplay id=$displayId)")
                        break
                    }
                }
            }
        } finally {
            alive.set(false)
            if (imeActivePackages.remove(pkg)) {
                updateSurfaceFocusableForIme()
            }
            val probeLatch = CountDownLatch(1)
            val probePosted = mainHandler.post {
                runCatching {
                    val v = imeProbeView
                    if (v != null) imeProbeWm?.removeViewImmediate(v)
                }
                imeProbeView = null
                imeProbeWm = null
                probeLatch.countDown()
            }
            if (probePosted) {
                runCatching { probeLatch.await(1, TimeUnit.SECONDS) }
            }
            val removedOwnSession = sessionDisplayId?.let { activePackages.remove(pkg, it) } ?: false
            sessionTaskCallback?.let { activeTaskCallbacks.remove(pkg, it) }
            sessionScreenListener?.let { activeScreenListeners.remove(pkg, it) }
            if (removedOwnSession) {
                OrientationTracker.activeInstance?.notifySessionClosed(pkg)
                // Stop producing frames immediately, then remove tasks on this VirtualDisplay
                // BEFORE releasing it so WindowManager never reparents them to Display 0 and
                // any attached IME cleanly finishes its InputConnection while the display &
                // virtual touchscreen are still intact.
                handler.post {
                    runCatching { vd?.surface = null }
                }
                val dispId = sessionDisplayId
                if (dispId != null) {
                    removeTasksOnDisplay(context, dispId)
                    val waitDeadline = SystemClock.uptimeMillis() + 200L
                    while (SystemClock.uptimeMillis() < waitDeadline && hasLiveTaskOnDisplay(context, dispId)) {
                        runCatching { Thread.sleep(25L) }
                    }
                    runCatching { Thread.sleep(60L) }
                }
            }
            // Release the VirtualDisplay BEFORE closing the VirtualTouchscreen: closing uinput
            // first emits a CONFIG_TOUCHSCREEN (-touch) configuration change onto a dying display,
            // which causes active IMEs (e.g. LatinIME) to re-inflate on a removed display and crash.
            val teardownLatch = CountDownLatch(1)
            val posted = handler.post {
                handler.removeCallbacks(videoStopRunnable)
                activeSessionsListener?.let { l ->
                    runCatching { mediaSessionManager?.removeOnActiveSessionsChangedListener(l) }
                }
                activeSessionsListener = null
                mediaSessionManager = null
                for ((ctrl, cb) in attachedControllers) {
                    runCatching { ctrl.unregisterCallback(cb) }
                }
                attachedControllers.clear()
                releaseScreenWakeLock()
                runCatching { vd?.release() }
                vd = null
                releaseRetainedDmabuf(0)
                runCatching { reader?.close() }
                reader = null
                for (old in deferredReaders) {
                    runCatching { old.close() }
                }
                deferredReaders.clear()
                teardownLatch.countDown()
            }
            if (posted) {
                runCatching { teardownLatch.await(2, TimeUnit.SECONDS) }
            } else {
                releaseScreenWakeLock()
                runCatching { vd?.release() }
                releaseRetainedDmabuf(0)
                runCatching { reader?.close() }
            }
            synchronized(vTouchLock) {
                closeVirtualTouchscreen(vTouchRef)
                vTouchRef = null
            }
            runCatching { handlerThread.quitSafely() }
            runCatching { shmRaf?.close() }
            runCatching { shmFile?.delete() }
            shmMap = null
            Log.i(TAG, "Closed VirtualDisplay session for $pkg")
        }
    }

    /**
     * Cleanly finishes and removes only the Android task(s) hosted on [displayId] without
     * calling `forceStopPackage`, preserving background services, push listeners, audio, and downloads.
     */
    private fun removeTasksOnDisplay(context: Context, displayId: Int) {
        if (displayId <= 0) return
        runCatching {
            val atmCls = Class.forName("android.app.ActivityTaskManager")
            val iAtm = atmCls.getMethod("getService").invoke(null) ?: return
            val removeTask = iAtm.javaClass.getMethod("removeTask", Int::class.javaPrimitiveType)
            val taskIds = LinkedHashSet<Int>()

            val am = context.getSystemService(ActivityManager::class.java)
            @Suppress("DEPRECATION")
            val running = am?.getRunningTasks(64).orEmpty()
            for (t in running) {
                val curDisp = runCatching { t.javaClass.getField("displayId").getInt(t) }.getOrDefault(-1)
                if (curDisp == displayId && t.taskId > 0) {
                    taskIds.add(t.taskId)
                }
            }

            val slice = iAtm.javaClass.getMethod(
                "getRecentTasks",
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
            ).invoke(iAtm, 64, ActivityManager.RECENT_WITH_EXCLUDED, 0)
            val recent = slice?.javaClass?.getMethod("getList")?.invoke(slice) as? List<*> ?: emptyList<Any>()
            for (item in recent) {
                val r = item as? ActivityManager.RecentTaskInfo ?: continue
                val curDisp = runCatching { r.javaClass.getField("displayId").getInt(r) }.getOrDefault(-1)
                if (curDisp == displayId) {
                    val tid = if (r.persistentId > 0) r.persistentId else r.id
                    if (tid > 0) taskIds.add(tid)
                }
            }

            var removed = 0
            for (tid in taskIds) {
                if (runCatching { removeTask.invoke(iAtm, tid) as? Boolean }.getOrDefault(false) == true) {
                    removed++
                }
            }
            if (removed > 0) {
                Log.i(TAG, "Removed $removed task(s) on VirtualDisplay id=$displayId")
            }
        }.onFailure { e ->
            Log.w(TAG, "removeTasksOnDisplay($displayId) failed: ${e.cause?.message ?: e.message}")
        }
    }

    /**
     * Removes any stale Android RecentTasks belonging to [pkg] so multi-instance apps
     * (such as Chrome's 5-window cap) never leak ghost windows across VirtualDisplay sessions.
     */
    private fun removePackageRecentTasks(context: Context, pkg: String) {
        runCatching {
            val atmCls = Class.forName("android.app.ActivityTaskManager")
            val iAtm = atmCls.getMethod("getService").invoke(null) ?: return
            val removeTask = iAtm.javaClass.getMethod("removeTask", Int::class.javaPrimitiveType)
            val slice = iAtm.javaClass.getMethod(
                "getRecentTasks",
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
            ).invoke(iAtm, 64, ActivityManager.RECENT_WITH_EXCLUDED, 0)
            val list = slice?.javaClass?.getMethod("getList")?.invoke(slice) as? List<*> ?: return
            var removed = 0
            for (item in list) {
                val r = item as? ActivityManager.RecentTaskInfo ?: continue
                val basePkg = r.baseIntent?.component?.packageName
                    ?: r.baseIntent?.`package`
                    ?: r.origActivity?.packageName
                    ?: r.baseActivity?.packageName
                if (basePkg == pkg) {
                    val tid = if (r.persistentId > 0) r.persistentId else r.id
                    if (tid > 0 && runCatching { removeTask.invoke(iAtm, tid) as? Boolean }.getOrDefault(false) == true) {
                        removed++
                    }
                }
            }
            if (removed > 0) {
                Log.i(TAG, "Removed $removed stale RecentTask(s) for $pkg")
            }
        }.onFailure { e ->
            Log.w(TAG, "removePackageRecentTasks($pkg) failed: ${e.cause?.message ?: e.message}")
        }
    }

    /**
     * Event-driven reparenting called from `TaskStackListener.onTaskMovedToFront`: if an Android
     * app inside a VirtualDisplay launches another Android app with `FLAG_ACTIVITY_NEW_TASK`
     * (e.g. Chrome, Play Store, Contacts/Gallery/Camera picker, PDF viewer) and Android places it
     * on Display 0, move it immediately onto its own VirtualDisplay (if open) or the currently
     * focused Android VirtualDisplay, and keep `AndySurface` on Display 0.
     */
    internal fun reparentEscapedDisplay0Task(context: Context, taskId: Int, topPkg: String) {
        if (!screenAwake) return
        if (taskId <= 0 || topPkg.isEmpty() || topPkg in DISPLAY0_ALLOWED_PACKAGES) return
        if (activePackages.isEmpty()) return
        val targetDisplayId = activePackages[topPkg]
            ?: lastFocusedPackage?.let { activePackages[it] }
            ?: activePackages.values.firstOrNull()
            ?: return
        if (targetDisplayId <= 0) return
        housekeepingExecutor.execute {
            runCatching {
                val atmCls = Class.forName("android.app.ActivityTaskManager")
                val iAtm = atmCls.getMethod("getService").invoke(null) ?: return@execute
                iAtm.javaClass.getMethod(
                    "moveRootTaskToDisplay",
                    Int::class.javaPrimitiveType,
                    Int::class.javaPrimitiveType,
                ).invoke(iAtm, taskId, targetDisplayId)
                Log.i(TAG, "Reparented cross-app Display 0 task $taskId ($topPkg) -> VirtualDisplay $targetDisplayId")
                val home = Intent(Intent.ACTION_MAIN)
                    .addCategory(Intent.CATEGORY_HOME)
                    .setPackage("org.andy.surface")
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                runCatching { context.startActivity(home) }
            }.onFailure { e ->
                Log.w(TAG, "reparentEscapedDisplay0Task($taskId, $topPkg) failed: ${e.cause?.message ?: e.message}")
            }
        }
    }

    /**
     * Ensures that if an embedded package (or a cross-package Activity it launched with
     * `FLAG_ACTIVITY_NEW_TASK`) lands on Display 0, it is immediately moved onto the target
     * VirtualDisplay and `AndySurface` keeps Display 0.
     */
    internal fun keepPackageTasksOnDisplay(context: Context, pkg: String, targetDisplayId: Int) {
        if (!activePackages.containsKey(pkg)) return
        runCatching {
            val am = context.getSystemService(ActivityManager::class.java) ?: return
            @Suppress("DEPRECATION")
            val tasks = am.getRunningTasks(32) ?: return
            val atmCls = Class.forName("android.app.ActivityTaskManager")
            val iAtm = atmCls.getMethod("getService").invoke(null) ?: return
            var escaped = false
            for (t in tasks) {
                if (t.numActivities <= 0 || t.topActivity == null) continue
                val topPkg = t.topActivity?.packageName ?: t.baseActivity?.packageName ?: continue
                if (topPkg in DISPLAY0_ALLOWED_PACKAGES) continue
                val curDisp = runCatching {
                    t.javaClass.getField("displayId").getInt(t)
                }.getOrDefault(targetDisplayId)
                if (curDisp == 0 && targetDisplayId != 0) {
                    val destDisplayId = if (topPkg == pkg) {
                        targetDisplayId
                    } else {
                        activePackages[topPkg]
                            ?: if (lastFocusedPackage == pkg || activePackages.size == 1) targetDisplayId else null
                    }
                    if (destDisplayId != null && destDisplayId > 0) {
                        runCatching {
                            iAtm.javaClass.getMethod(
                                "moveRootTaskToDisplay",
                                Int::class.javaPrimitiveType,
                                Int::class.javaPrimitiveType,
                            ).invoke(iAtm, t.taskId, destDisplayId)
                            Log.i(TAG, "Moved escaped task ${t.taskId} ($topPkg) from Display 0 -> VirtualDisplay $destDisplayId")
                            escaped = true
                        }
                    }
                }
            }
            if (escaped) {
                val home = Intent(Intent.ACTION_MAIN)
                    .addCategory(Intent.CATEGORY_HOME)
                    .setPackage("org.andy.surface")
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                runCatching { context.startActivity(home) }
            }
        }
    }

    /**
     * Returns true if at least one live Activity task is still attached to [targetDisplayId].
     */
    private fun hasLiveTaskOnDisplay(context: Context, targetDisplayId: Int): Boolean {
        if (targetDisplayId <= 0) return false
        return runCatching {
            val am = context.getSystemService(ActivityManager::class.java) ?: return false
            @Suppress("DEPRECATION")
            val tasks = am.getRunningTasks(64) ?: return false
            for (t in tasks) {
                if (t.numActivities <= 0 || t.topActivity == null) continue
                val curDisp = runCatching { t.javaClass.getField("displayId").getInt(t) }.getOrDefault(-1)
                if (curDisp == targetDisplayId) return true
            }
            false
        }.getOrDefault(false)
    }

    /**
     * Returns true while at least one live Activity (`numActivities > 0 && topActivity != null`)
     * remains on [targetDisplayId] (including permission dialogs / child activities) or belongs to [pkg].
     */
    private fun hasLiveTaskForSession(context: Context, pkg: String, targetDisplayId: Int): Boolean {
        return runCatching {
            val am = context.getSystemService(ActivityManager::class.java) ?: return true
            @Suppress("DEPRECATION")
            val tasks = am.getRunningTasks(64) ?: return true
            // Fail-safe: SurfaceHostActivity is always a live task when REAL_GET_TASKS is granted;
            // an empty list means cross-package task visibility is unavailable, so never false-close.
            if (tasks.isEmpty()) return true
            for (t in tasks) {
                if (t.numActivities <= 0 || t.topActivity == null) continue
                val curDisp = runCatching {
                    t.javaClass.getField("displayId").getInt(t)
                }.getOrDefault(-1)
                if (curDisp == targetDisplayId && targetDisplayId > 0) {
                    return true
                }
                val topPkg = t.topActivity?.packageName
                val basePkg = t.baseActivity?.packageName
                if (topPkg == pkg || basePkg == pkg) {
                    return true
                }
            }
            false
        }.onFailure {
            Log.w(TAG, "hasLiveTaskForSession($pkg) failed: ${it.message}")
        }.getOrDefault(true)
    }

    private fun resolveTouchDeviceId(): Int {
        return runCatching {
            InputDevice.getDeviceIds().firstOrNull { id ->
                val dev = InputDevice.getDevice(id)
                dev != null && !dev.isVirtual &&
                    (dev.sources and InputDevice.SOURCE_TOUCHSCREEN) == InputDevice.SOURCE_TOUCHSCREEN
            } ?: InputDevice.getDeviceIds().firstOrNull { id ->
                val dev = InputDevice.getDevice(id)
                dev != null && (dev.sources and InputDevice.SOURCE_TOUCHSCREEN) == InputDevice.SOURCE_TOUCHSCREEN
            } ?: 0
        }.getOrDefault(0)
    }

    private fun injectTouch(
        im: InputManager,
        displayId: Int,
        touchDeviceId: Int,
        action: Int,
        pointerId: Int,
        x: Float,
        y: Float,
        pointers: LinkedHashMap<Int, Pair<Float, Float>>,
        prevDownTime: Long,
    ): Long {
        val now = SystemClock.uptimeMillis()
        var downTime = prevDownTime
        val maskedAction: Int
        val actionIndex: Int

        when (action) {
            TOUCH_DOWN -> {
                if (pointers.isEmpty()) downTime = now
                pointers[pointerId] = Pair(x, y)
                val idx = pointers.keys.indexOf(pointerId).coerceAtLeast(0)
                maskedAction = if (pointers.size == 1) {
                    MotionEvent.ACTION_DOWN
                } else {
                    MotionEvent.ACTION_POINTER_DOWN or (idx shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
                }
                actionIndex = idx
            }
            TOUCH_MOVE -> {
                if (!pointers.containsKey(pointerId)) return downTime
                pointers[pointerId] = Pair(x, y)
                maskedAction = MotionEvent.ACTION_MOVE
                actionIndex = 0
            }
            TOUCH_UP -> {
                val idx = pointers.keys.indexOf(pointerId)
                if (idx < 0) return downTime
                if (x != 0f || y != 0f) {
                    pointers[pointerId] = Pair(x, y)
                }
                maskedAction = if (pointers.size == 1) {
                    MotionEvent.ACTION_UP
                } else {
                    MotionEvent.ACTION_POINTER_UP or (idx shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
                }
                actionIndex = idx
            }
            else -> {
                if (pointers.isEmpty()) return downTime
                maskedAction = MotionEvent.ACTION_CANCEL
                actionIndex = 0
            }
        }

        val count = pointers.size
        if (count == 0) return downTime
        val props = Array(count) { i ->
            MotionEvent.PointerProperties().apply {
                id = pointers.keys.elementAt(i)
                toolType = MotionEvent.TOOL_TYPE_FINGER
            }
        }
        val coords = Array(count) { i ->
            val p = pointers.values.elementAt(i)
            val isLift = (action == TOUCH_UP || action == TOUCH_CANCEL)
            MotionEvent.PointerCoords().apply {
                this.x = p.first
                this.y = p.second
                // Populate realistic capacitive finger contact geometry rather than synthetic
                // (pressure=1.0, size=1.0, touchMajor/Minor=0.0) so strict touch-integrity checks
                // in apps (e.g. WhatsApp registration, banking apps) accept forwarded touches.
                pressure = if (isLift) 0f else 0.58f
                size = 0.04f
                touchMajor = 52f
                touchMinor = 46f
                toolMajor = 52f
                toolMinor = 46f
            }
        }
        val eventTime = if (action == TOUCH_UP && now <= downTime) downTime + 1L else now
        val ev = MotionEvent.obtain(
            downTime,
            eventTime,
            maskedAction,
            count,
            props,
            coords,
            0,
            0,
            1f,
            1f,
            touchDeviceId,
            0,
            InputDevice.SOURCE_TOUCHSCREEN,
            0,
        )
        runCatching {
            motionSetDisplayIdMethod?.invoke(ev, displayId)
            injectInputMethod?.invoke(im, ev, INJECT_MODE_ASYNC)
        }
        ev.recycle()

        if (action == TOUCH_UP) {
            pointers.remove(pointerId)
        } else if (action == TOUCH_CANCEL) {
            pointers.clear()
        }
        return downTime
    }

    private fun enableLocalImeOnDisplay(displayId: Int) {
        runCatching {
            val wmg = Class.forName("android.view.WindowManagerGlobal")
            val wm = wmg.getMethod("getWindowManagerService").invoke(null) ?: return
            wm.javaClass.getMethod(
                "setDisplayImePolicy",
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
            ).invoke(wm, displayId, DISPLAY_IME_POLICY_LOCAL)
            Log.i(TAG, "Set DISPLAY_IME_POLICY_LOCAL on VirtualDisplay id=$displayId")
        }.onFailure {
            Log.w(TAG, "setDisplayImePolicy($displayId, LOCAL) skipped: ${it.message}")
        }
    }

    /**
     * Ensures the active task on [displayId] has InputDispatcher focus right before injecting a
     * KeyEvent (Back / Forward / Enter / fallback keys), because touches on Display 0's
     * `SurfaceHostActivity` continuously reset `FocusedDisplayId = 0`.
     */
    private fun focusTaskOnDisplay(context: Context, pkg: String, displayId: Int) {
        if (displayId <= 0) return
        runCatching {
            val am = context.getSystemService(ActivityManager::class.java) ?: return
            @Suppress("DEPRECATION")
            val tasks = am.getRunningTasks(64) ?: return
            var targetTaskId = -1
            for (t in tasks) {
                if (t.numActivities <= 0 || t.topActivity == null) continue
                val curDisp = runCatching { t.javaClass.getField("displayId").getInt(t) }.getOrDefault(-1)
                if (curDisp == displayId) {
                    targetTaskId = t.taskId
                    break
                }
            }
            if (targetTaskId < 0) {
                for (t in tasks) {
                    if (t.numActivities <= 0 || t.topActivity == null) continue
                    val topPkg = t.topActivity?.packageName ?: t.baseActivity?.packageName
                    if (topPkg == pkg) {
                        targetTaskId = t.taskId
                        break
                    }
                }
            }
            if (targetTaskId < 0) return
            val atmCls = Class.forName("android.app.ActivityTaskManager")
            val iAtm = atmCls.getMethod("getService").invoke(null) ?: return
            val focused = runCatching {
                iAtm.javaClass.getMethod("setFocusedRootTask", Int::class.javaPrimitiveType)
                    .invoke(iAtm, targetTaskId)
                true
            }.getOrDefault(false)
            if (!focused) {
                runCatching {
                    iAtm.javaClass.getMethod("setFocusedTask", Int::class.javaPrimitiveType)
                        .invoke(iAtm, targetTaskId)
                }
            }
        }
    }

    private fun injectUtf8Text(im: InputManager, displayId: Int, text: String) {
        if (text.isEmpty()) return
        val kcm = runCatching { KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD) }.getOrNull()
        val now = SystemClock.uptimeMillis()
        for (ch in text) {
            if (ch == '\n' || ch == '\r') {
                injectKeyDownUp(im, displayId, KeyEvent.KEYCODE_ENTER)
                continue
            }
            val events = kcm?.getEvents(charArrayOf(ch))
            if (events != null && events.isNotEmpty()) {
                for (ev in events) {
                    runCatching {
                        keySetDisplayIdMethod?.invoke(ev, displayId)
                        injectInputMethod?.invoke(im, ev, INJECT_MODE_WAIT_FOR_FINISH)
                    }
                }
            } else {
                @Suppress("DEPRECATION")
                val multi = KeyEvent(now, ch.toString(), KeyCharacterMap.VIRTUAL_KEYBOARD, 0)
                runCatching {
                    keySetDisplayIdMethod?.invoke(multi, displayId)
                    injectInputMethod?.invoke(im, multi, INJECT_MODE_WAIT_FOR_FINISH)
                }
            }
        }
    }

    private fun injectKeyDownUp(im: InputManager, displayId: Int, keyCode: Int, metaState: Int = 0) {
        if (keyCode == KeyEvent.KEYCODE_UNKNOWN) return
        val downTime = SystemClock.uptimeMillis()
        val down = KeyEvent(
            downTime,
            downTime,
            KeyEvent.ACTION_DOWN,
            keyCode,
            0,
            metaState,
            KeyCharacterMap.VIRTUAL_KEYBOARD,
            0,
            KeyEvent.FLAG_FROM_SYSTEM,
            InputDevice.SOURCE_KEYBOARD,
        )
        val up = KeyEvent(
            downTime,
            downTime + 12L,
            KeyEvent.ACTION_UP,
            keyCode,
            0,
            metaState,
            KeyCharacterMap.VIRTUAL_KEYBOARD,
            0,
            KeyEvent.FLAG_FROM_SYSTEM,
            InputDevice.SOURCE_KEYBOARD,
        )
        runCatching {
            keySetDisplayIdMethod?.invoke(down, displayId)
            injectInputMethod?.invoke(im, down, INJECT_MODE_WAIT_FOR_FINISH)
            keySetDisplayIdMethod?.invoke(up, displayId)
            injectInputMethod?.invoke(im, up, INJECT_MODE_WAIT_FOR_FINISH)
        }
    }

    private fun mapLinuxKeyToAndroid(evdevCode: Int): Int = when (evdevCode) {
        1 -> KeyEvent.KEYCODE_BACK
        14 -> KeyEvent.KEYCODE_DEL
        15 -> KeyEvent.KEYCODE_TAB
        28 -> KeyEvent.KEYCODE_ENTER
        57 -> KeyEvent.KEYCODE_SPACE
        102 -> KeyEvent.KEYCODE_MOVE_HOME
        103 -> KeyEvent.KEYCODE_DPAD_UP
        105 -> KeyEvent.KEYCODE_DPAD_LEFT
        106 -> KeyEvent.KEYCODE_DPAD_RIGHT
        107 -> KeyEvent.KEYCODE_MOVE_END
        108 -> KeyEvent.KEYCODE_DPAD_DOWN
        111 -> KeyEvent.KEYCODE_FORWARD_DEL
        158 -> KeyEvent.KEYCODE_BACK
        159 -> KeyEvent.KEYCODE_FORWARD
        11 -> KeyEvent.KEYCODE_0
        2 -> KeyEvent.KEYCODE_1
        3 -> KeyEvent.KEYCODE_2
        4 -> KeyEvent.KEYCODE_3
        5 -> KeyEvent.KEYCODE_4
        6 -> KeyEvent.KEYCODE_5
        7 -> KeyEvent.KEYCODE_6
        8 -> KeyEvent.KEYCODE_7
        9 -> KeyEvent.KEYCODE_8
        10 -> KeyEvent.KEYCODE_9
        30 -> KeyEvent.KEYCODE_A
        48 -> KeyEvent.KEYCODE_B
        46 -> KeyEvent.KEYCODE_C
        32 -> KeyEvent.KEYCODE_D
        18 -> KeyEvent.KEYCODE_E
        33 -> KeyEvent.KEYCODE_F
        34 -> KeyEvent.KEYCODE_G
        35 -> KeyEvent.KEYCODE_H
        23 -> KeyEvent.KEYCODE_I
        36 -> KeyEvent.KEYCODE_J
        37 -> KeyEvent.KEYCODE_K
        38 -> KeyEvent.KEYCODE_L
        50 -> KeyEvent.KEYCODE_M
        49 -> KeyEvent.KEYCODE_N
        24 -> KeyEvent.KEYCODE_O
        25 -> KeyEvent.KEYCODE_P
        16 -> KeyEvent.KEYCODE_Q
        19 -> KeyEvent.KEYCODE_R
        31 -> KeyEvent.KEYCODE_S
        20 -> KeyEvent.KEYCODE_T
        22 -> KeyEvent.KEYCODE_U
        47 -> KeyEvent.KEYCODE_V
        17 -> KeyEvent.KEYCODE_W
        45 -> KeyEvent.KEYCODE_X
        21 -> KeyEvent.KEYCODE_Y
        44 -> KeyEvent.KEYCODE_Z
        12 -> KeyEvent.KEYCODE_MINUS
        13 -> KeyEvent.KEYCODE_EQUALS
        51 -> KeyEvent.KEYCODE_COMMA
        52 -> KeyEvent.KEYCODE_PERIOD
        53 -> KeyEvent.KEYCODE_SLASH
        39 -> KeyEvent.KEYCODE_SEMICOLON
        40 -> KeyEvent.KEYCODE_APOSTROPHE
        else -> KeyEvent.KEYCODE_UNKNOWN
    }

    private fun writeJsonLine(out: OutputStream, obj: JSONObject) {
        out.write((obj.toString() + "\n").toByteArray(Charsets.UTF_8))
        out.flush()
    }
}
