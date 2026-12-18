package org.andy.surface

import android.app.Activity
import android.app.AlertDialog
import android.app.KeyguardManager
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.ServiceConnection
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.graphics.Color
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.os.Build
import android.os.Bundle
import android.os.PerformanceHintManager
import android.os.PowerManager
import android.os.Process
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import android.view.Choreographer
import android.view.Display
import android.view.DisplayCutout
import android.view.Gravity
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.Button
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.InputStream
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.roundToInt
import org.json.JSONException
import org.json.JSONObject

/**
 * Fullscreen HOME Activity hosting the zero-copy Wayland server for
 * the bare-metal Arch Linux ARM desktop session (WM/DE-agnostic).
 *
 * Design invariants:
 * - Zero Java/Kotlin per-event allocations in the 240 Hz touch hot path.
 * - Choreographer VSYNC callbacks run strictly on demand while resumed so
 *   LTPO panels drop cleanly to 1 Hz on static frames and sleep in onPause().
 * - Android IME is permanently suppressed (Linux OSK owns Linux text input).
 * - Lifecycle transitions are reported to org.andy.Supervisor
 *   (/data/andy/run/org.andy.Supervisor) for the top-app cpuset/uclamp handoff
 *   and the screen-off cgroup freeze.
 */
class SurfaceActivity : Activity(), SurfaceHolder.Callback, Choreographer.FrameCallback {

    companion object {
        private const val TAG = "AndySurface"
        private const val DEFAULT_LOGICAL_WIDTH_PX = 480f
        // Runtime directory (spec/naming.yaml), bind mounted at /run/andy in the session.
        private const val WAYLAND_SOCKET_PATH = "/data/andy/run/wayland-0"
        private const val SUPERVISOR_SOCKET_PATH = "/data/andy/run/org.andy.Supervisor"
        private const val SUPERVISOR_INTERFACE = "org.andy.Supervisor"
        private const val SUPERVISOR_TIMEOUT_MS = 5_000
        private const val MAX_REPLY_BYTES = 1 shl 20
        private const val FRAMEWORK_PACKAGE = "org.andy.framework"
        private const val FRAMEWORK_SERVICE = "org.andy.framework.service.AndyFrameworkService"
        private const val SESSION_PROGRAM = "/usr/local/bin/andy-session"
        private const val DEFAULT_TARGET_FRAME_NS = 8_333_333L // 120 Hz
        private const val VSYNC_COAST_NS = 250_000_000L // Keep 120 Hz Choreographer armed 250 ms across touch/flings, then idle to 1 Hz LTPO
        private const val IDLE_REFRESH_HZ = 60f
        private const val IDLE_REFRESH_DROP_MS = 2_500L
        private const val MSG_REGISTER_LAUNCHER = 1
        private const val MSG_LAUNCH_INTENT = 2
        private const val MSG_SET_DISPLAY_TRANSFORM = 3
        private const val MSG_SET_FOCUSABLE = 4

        // Pre-allocated touch batch limits (up to 10 pointers x 32 historical samples)
        private const val MAX_BATCH_SAMPLES = 320

        // Event type constants shared with surface_jni.cpp
        private const val TOUCH_TYPE_DOWN = 0
        private const val TOUCH_TYPE_UP = 1
        private const val TOUCH_TYPE_MOVE = 2
        private const val TOUCH_TYPE_CANCEL = 3

        init {
            System.loadLibrary("andy_surface")
        }
    }

    private lateinit var surfaceView: SurfaceView
    private lateinit var fallbackOverlay: LinearLayout
    private lateinit var statusTextView: TextView
    private lateinit var choreographer: Choreographer
    private val supervisorExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "andy-supervisor-ctl").apply { isDaemon = true }
    }

    private var nativeHandle: Long = 0L
    @Volatile private var isResumed: Boolean = false
    private val vsyncScheduled = AtomicBoolean(false)
    private val screenOffLocking = AtomicBoolean(false)
    private val screenStateSeq = AtomicInteger(0)
    private val waylandClientActive = AtomicBoolean(false)
    private val freshWaylandSocket = AtomicBoolean(true)
    private val mainHandler = Handler(Looper.getMainLooper())
    private val fallbackRevealRunnable = Runnable {
        if (!waylandClientActive.get() && ::fallbackOverlay.isInitialized) {
            fallbackOverlay.visibility = View.VISIBLE
        }
    }
    private var adpfSession: PerformanceHintManager.Session? = null
    private var lastFrameStartNanos: Long = 0L
    @Volatile private var vsyncCoastUntilNanos: Long = 0L
    @Volatile private var displayTransform: Int = 0
    private var frameworkBound: Boolean = false
    private val launchProxyMessenger = Messenger(Handler(Looper.getMainLooper()) { msg ->
        when (msg.what) {
            MSG_LAUNCH_INTENT -> {
                val target = runCatching {
                    msg.data?.classLoader = Intent::class.java.classLoader
                    msg.data?.getParcelable("intent", Intent::class.java)
                }.getOrNull()
                val options = runCatching { msg.data?.getBundle("options") }.getOrNull()
                if (target != null) {
                    target.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    runCatching {
                        if (options != null) {
                            startActivity(target, options)
                        } else {
                            startActivity(target)
                        }
                        Log.i(TAG, "Launched Activity via top-app proxy: ${target.`package` ?: target.action} (hasOpts=${options != null})")
                    }.onFailure {
                        Log.w(TAG, "Top-app proxy startActivity failed: ${it.message}")
                    }
                }
                true
            }
            MSG_SET_DISPLAY_TRANSFORM -> {
                val tr = msg.arg1 and 3
                if (displayTransform != tr) {
                    displayTransform = tr
                    Log.i(TAG, "Updated nested Wayland touch displayTransform=$tr")
                }
                true
            }
            MSG_SET_FOCUSABLE -> {
                setWindowFocusable(msg.arg1 != 0)
                true
            }
            else -> false
        }
    })
    private val frameworkConnection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, service: IBinder?) {
            Log.i(TAG, "Bound AndyFramework with BIND_INCLUDE_CAPABILITIES (camera/microphone while top-app)")
            if (service != null) {
                runCatching {
                    val reg = Message.obtain(null, MSG_REGISTER_LAUNCHER).apply {
                        replyTo = launchProxyMessenger
                    }
                    Messenger(service).send(reg)
                }.onFailure {
                    Log.w(TAG, "Failed to register top-app launch proxy: ${it.message}")
                }
            }
        }

        override fun onServiceDisconnected(name: ComponentName?) {
            frameworkBound = false
        }
    }

    private fun bindFrameworkCapabilities() {
        val intent = Intent().setComponent(
            ComponentName(FRAMEWORK_PACKAGE, FRAMEWORK_SERVICE),
        )
        runCatching {
            startForegroundService(intent)
        }
        if (!frameworkBound) {
            val flags = Context.BIND_AUTO_CREATE or Context.BIND_IMPORTANT or Context.BIND_INCLUDE_CAPABILITIES
            frameworkBound = runCatching { bindService(intent, frameworkConnection, flags) }.getOrDefault(false)
        }
    }

    private fun unbindFrameworkCapabilities() {
        if (frameworkBound) {
            runCatching { unbindService(frameworkConnection) }
            frameworkBound = false
        }
    }

    // Display geometry cached for JNI and touch coordinate normalization
    private var physWidth: Int = 1080
    private var physHeight: Int = 2412
    private var refreshRateMhz: Int = 120_000
    private var peakRefreshHz: Float = 120f
    @Volatile private var displayInIdleRefresh: Boolean = false
    @Volatile private var idleDropDeadlineMs: Long = 0L
    private val idleDropArmed = AtomicBoolean(false)
    private val wakeVsyncPosted = AtomicBoolean(false)
    private val idleRefreshDropRunnable: Runnable = object : Runnable {
        override fun run() {
            idleDropArmed.set(false)
            if (!isResumed || peakRefreshHz <= 65f) return
            val remaining = idleDropDeadlineMs - android.os.SystemClock.uptimeMillis()
            if (remaining > 16L) {
                if (idleDropArmed.compareAndSet(false, true)) {
                    mainHandler.postDelayed(this, remaining)
                }
                return
            }
            if (!displayInIdleRefresh) {
                displayInIdleRefresh = true
                applySurfaceRefreshRate(surfaceView.holder.surface, IDLE_REFRESH_HZ)
            }
        }
    }
    private val wakeVsyncRunnable = Runnable {
        wakeVsyncPosted.set(false)
        if (isResumed) {
            boostDisplayRefresh()
            scheduleIdleRefreshDrop()
        }
        scheduleVsyncIfNeeded()
    }
    private var logicalScale: Float = 2.25f
    private var cutoutTopPx: Int = 0

    // Pre-allocated primitive arrays for zero-GC 240 Hz touch batch forwarding
    private val touchTypes = IntArray(MAX_BATCH_SAMPLES)
    private val touchIds = IntArray(MAX_BATCH_SAMPLES)
    private val touchTimesMs = IntArray(MAX_BATCH_SAMPLES)
    private val touchXs = FloatArray(MAX_BATCH_SAMPLES)
    private val touchYs = FloatArray(MAX_BATCH_SAMPLES)

    private val defaultDisplayOn = AtomicBoolean(true)
    private var defaultDisplayListener: DisplayManager.DisplayListener? = null

    private fun isDefaultDisplayOn(): Boolean {
        val dm = getSystemService(DisplayManager::class.java)
        val state = dm?.getDisplay(Display.DEFAULT_DISPLAY)?.state
        if (state != null) {
            return state == Display.STATE_ON || state == Display.STATE_ON_SUSPEND
        }
        val pm = getSystemService(PowerManager::class.java)
        return pm == null || pm.isInteractive
    }

    /**
     * Tracks Display 0 power state directly via DisplayManager.DisplayListener as well as
     * ACTION_SCREEN_OFF/ON. When an embedded VirtualDisplay uses OWN_DISPLAY_GROUP, Android's
     * global PowerManager wakefulness stays Awake while Display 0 sleeps, suppressing
     * ACTION_SCREEN_OFF/ON broadcasts and keeping pm.isInteractive true.
     */
    private fun handleDefaultDisplayPowerChanged(displayOn: Boolean) {
        if (!defaultDisplayOn.compareAndSet(!displayOn, displayOn)) {
            return
        }
        if (!displayOn) {
            val seq = screenStateSeq.incrementAndGet()
            runOnUiThread { setWindowFocusable(true) }
            sendTouchCancel()
            screenOffLocking.set(true)
            callSupervisor(
                "SetScreen",
                JSONObject().put("screenOn", false),
                shouldRun = { screenStateSeq.get() == seq && !isDefaultDisplayOn() },
            ) { _, _ ->
                if (screenStateSeq.get() != seq) return@callSupervisor
                screenOffLocking.set(false)
                runOnUiThread {
                    if (screenStateSeq.get() == seq && !isResumed) {
                        stopVsync()
                        if (nativeHandle != 0L) {
                            nativeSetActive(nativeHandle, false)
                        }
                    }
                }
            }
        } else {
            screenStateSeq.incrementAndGet()
            screenOffLocking.set(false)
            sendTouchCancel()
            dismissAndroidKeyguardIfShowing()
            setScreen(true)
            if (isResumed) {
                if (nativeHandle != 0L) {
                    nativeSetActive(nativeHandle, true)
                }
                setFocus(true)
                scheduleVsyncIfNeeded()
            }
        }
    }

    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                Intent.ACTION_SCREEN_OFF -> handleDefaultDisplayPowerChanged(false)
                Intent.ACTION_SCREEN_ON -> handleDefaultDisplayPowerChanged(true)
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        runCatching {
            android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY)
        }
        requestedOrientation = android.content.pm.ActivityInfo.SCREEN_ORIENTATION_PORTRAIT
        configureWindowEdgeToEdge()
        setAndroidStatusBarDisabled(true)

        window.decorView.defaultFocusHighlightEnabled = false

        choreographer = Choreographer.getInstance()
        surfaceView = SurfaceView(this).apply {
            isFocusable = true
            isFocusableInTouchMode = true
            defaultFocusHighlightEnabled = false
            keepScreenOn = false
            holder.setFormat(PixelFormat.RGBA_8888)
            holder.addCallback(this@SurfaceActivity)
            setOnApplyWindowInsetsListener { view, insets ->
                updateCutoutFromInsets(insets)
                if (insets.isVisible(WindowInsets.Type.statusBars()) || insets.isVisible(WindowInsets.Type.navigationBars())) {
                    view.post { applyImmersiveSystemBars() }
                }
                view.onApplyWindowInsets(insets)
            }
            setOnTouchListener { _, event ->
                // Use Android's default Choreographer VSYNC-aligned 120 Hz resampled MotionEvents
                // (instead of 240 Hz unbuffered bursts that flood Wayland clients & cause scroll jitter).
                dispatchTouchBatch(event)
                true
            }
        }

        val root = FrameLayout(this).apply {
            setBackgroundColor(Color.BLACK)
            defaultFocusHighlightEnabled = false
        }
        root.addView(
            surfaceView,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
            ),
        )
        // Keep recovery overlay hidden during normal boot so the screen transitions cleanly
        // from boot animation straight into the Linux Wayland lockscreen; reveal only if the
        // compositor fails to attach within 15 s or disconnects later.
        fallbackOverlay = buildFallbackOverlay().apply {
            visibility = View.GONE
        }
        root.addView(
            fallbackOverlay,
            FrameLayout.LayoutParams(
                FrameLayout.LayoutParams.MATCH_PARENT,
                FrameLayout.LayoutParams.MATCH_PARENT,
            ),
        )
        mainHandler.postDelayed(fallbackRevealRunnable, 15_000L)

        setContentView(root)
        updateDisplayGeometry()
        applyImmersiveSystemBars()

        val filter = IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_SCREEN_ON)
        }
        registerReceiver(screenReceiver, filter, RECEIVER_NOT_EXPORTED)

        defaultDisplayOn.set(isDefaultDisplayOn())
        val dm = getSystemService(DisplayManager::class.java)
        if (dm != null) {
            val listener = object : DisplayManager.DisplayListener {
                override fun onDisplayAdded(displayId: Int) {}
                override fun onDisplayRemoved(displayId: Int) {}
                override fun onDisplayChanged(displayId: Int) {
                    if (displayId == Display.DEFAULT_DISPLAY) {
                        handleDefaultDisplayPowerChanged(isDefaultDisplayOn())
                    }
                }
            }
            dm.registerDisplayListener(listener, mainHandler)
            defaultDisplayListener = listener
        }

        nativeHandle = nativeCreate(
            WAYLAND_SOCKET_PATH,
            physWidth,
            physHeight,
            refreshRateMhz,
            logicalScale,
            cutoutTopPx,
        )
        if (nativeHandle == 0L) {
            Log.e(TAG, "Failed to initialize native WaylandHostServer at $WAYLAND_SOCKET_PATH")
        }
    }

    override fun onResume() {
        super.onResume()
        isResumed = true
        displayInIdleRefresh = false
        idleDropArmed.set(false)
        mainHandler.removeCallbacks(idleRefreshDropRunnable)
        screenStateSeq.incrementAndGet()
        screenOffLocking.set(false)
        setWindowFocusable(true)
        sendTouchCancel()
        dismissAndroidKeyguardIfShowing()
        setAndroidStatusBarDisabled(true)
        applyImmersiveSystemBars()
        updateDisplayGeometry()
        if (::surfaceView.isInitialized) {
            applyHighRefreshSurfaceRate(surfaceView.holder.surface)
        }
        openAdpfSession()
        bindFrameworkCapabilities()
        setScreen(true)
        setFocus(true)
        if (nativeHandle != 0L) {
            if (freshWaylandSocket.compareAndSet(true, false)) {
                displayTransform = 0
            }
            ensureLinuxSession()
            nativeSetActive(nativeHandle, true)
            scheduleVsyncIfNeeded()
        }
    }

    override fun onPause() {
        isResumed = false
        setWindowFocusable(true)
        sendTouchCancel()
        val turningScreenOff = !isDefaultDisplayOn() ||
            (getSystemService(PowerManager::class.java)?.isInteractive == false)
        if (turningScreenOff) {
            // Keep VSYNC briefly alive while ACTION_SCREEN_OFF lets the session shell commit its
            // ext-session-lock-v1 lockscreen frame before cgroup freeze.
            screenOffLocking.set(true)
        } else {
            // Release StatusBar disable and camera/mic top-app capabilities when another Android Activity takes focus.
            unbindFrameworkCapabilities()
            setAndroidStatusBarDisabled(false)
            stopVsync()
            if (nativeHandle != 0L) {
                nativeSetActive(nativeHandle, false)
            }
        }
        closeAdpfSession()
        setFocus(false)
        idleDropArmed.set(false)
        wakeVsyncPosted.set(false)
        mainHandler.removeCallbacks(idleRefreshDropRunnable)
        mainHandler.removeCallbacks(wakeVsyncRunnable)
        super.onPause()
    }

    override fun onDestroy() {
        setWindowFocusable(true)
        unbindFrameworkCapabilities()
        setAndroidStatusBarDisabled(false)
        stopVsync()
        closeAdpfSession()
        defaultDisplayListener?.let { listener ->
            runCatching { getSystemService(DisplayManager::class.java)?.unregisterDisplayListener(listener) }
        }
        defaultDisplayListener = null
        try {
            unregisterReceiver(screenReceiver)
        } catch (_: IllegalArgumentException) {
            // Receiver already unregistered.
        }
        if (nativeHandle != 0L) {
            nativeDestroy(nativeHandle)
            nativeHandle = 0L
        }
        supervisorExecutor.shutdownNow()
        super.onDestroy()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            dismissAndroidKeyguardIfShowing()
            setAndroidStatusBarDisabled(true)
            applyImmersiveSystemBars()
            if (isResumed && nativeHandle != 0L) {
                nativeSetActive(nativeHandle, true)
                scheduleVsyncIfNeeded()
            }
        }
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        updateDisplayGeometry()
        applyHighRefreshSurfaceRate(holder.surface)
        if (nativeHandle != 0L) {
            nativeOnSurfaceCreated(nativeHandle, holder.surface, physWidth, physHeight)
            scheduleVsyncIfNeeded()
        }
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        if (width > 0 && height > 0) {
            physWidth = width
            physHeight = height
            logicalScale = computeLogicalScale(physWidth)
            updateDisplayGeometry()
            applyImmersiveSystemBars()
            applyHighRefreshSurfaceRate(holder.surface)
            if (nativeHandle != 0L) {
                nativeOnSurfaceChanged(
                    nativeHandle,
                    holder.surface,
                    physWidth,
                    physHeight,
                    refreshRateMhz,
                    logicalScale,
                    cutoutTopPx,
                )
            }
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        stopVsync()
        if (nativeHandle != 0L) {
            nativeOnSurfaceDestroyed(nativeHandle)
        }
    }

    override fun doFrame(frameTimeNanos: Long) {
        vsyncScheduled.set(false)
        if ((!isResumed && !screenOffLocking.get()) || nativeHandle == 0L) {
            return
        }

        val workStart = System.nanoTime()
        lastFrameStartNanos = workStart
        val needsMoreFrames = nativeOnVsync(nativeHandle, frameTimeNanos)

        // Keep Choreographer continuously armed at 120 Hz during active touch/scroll/flings
        // (eliminating per-frame disarm/runOnUiThread jitter), then drop cleanly to 1 Hz LTPO once static.
        val keepTicking = needsMoreFrames || (System.nanoTime() < vsyncCoastUntilNanos)
        if (needsMoreFrames) {
            // Postpone the 120->60 Hz idle drop while inertial flings or animations are still rendering
            // so SurfaceFlinger never initiates a display mode change mid-scroll.
            boostDisplayRefresh()
            scheduleIdleRefreshDrop()
        }
        if (keepTicking && (isResumed || screenOffLocking.get())) {
            scheduleVsyncIfNeeded()
        }
    }

    /**
     * Called from the native Wayland server thread whenever a client attaches a
     * wl_surface.frame callback while the Activity is resumed.
     */
    @Suppress("unused")
    fun onNativeFrameRequested() {
        vsyncCoastUntilNanos = System.nanoTime() + VSYNC_COAST_NS
        if (waylandClientActive.compareAndSet(false, true)) {
            mainHandler.removeCallbacks(fallbackRevealRunnable)
            // Re-promote newly spawned compositor + shell children into Android top-app (all 8 cores).
            setFocus(true)
            runOnUiThread {
                fallbackOverlay.visibility = View.GONE
            }
        }
        if (isResumed || screenOffLocking.get()) {
            if ((displayInIdleRefresh || !vsyncScheduled.get()) && wakeVsyncPosted.compareAndSet(false, true)) {
                mainHandler.post(wakeVsyncRunnable)
            }
        }
    }

    /**
     * Called from the native Wayland server thread when all connected Wayland
     * clients have disconnected (e.g. compositor exit or crash) so the user is
     * never trapped on a blank black surface.
     */
    @Suppress("unused")
    fun onNativeAllClientsDisconnected() {
        if (waylandClientActive.compareAndSet(true, false)) {
            runOnUiThread {
                statusTextView.text =
                    "Linux Wayland compositor disconnected.\nTap Start Linux Session below."
                fallbackOverlay.visibility = View.VISIBLE
            }
        }
    }

    private fun buildFallbackOverlay(): LinearLayout {
        val pad = (24 * resources.displayMetrics.density).roundToInt()
        statusTextView = TextView(this).apply {
            text = "Waiting for Linux Wayland compositor (/data/andy/arch).\nAndroid apps & Settings remain fully accessible below."
            textSize = 14f
            setTextColor(Color.parseColor("#A6B0C3"))
            gravity = Gravity.CENTER
            setPadding(0, pad / 2, 0, pad)
        }
        return LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            gravity = Gravity.CENTER
            setBackgroundColor(Color.parseColor("#111318"))
            setPadding(pad, pad, pad, pad)

            addView(
                TextView(context).apply {
                    text = "andy"
                    textSize = 28f
                    setTextColor(Color.WHITE)
                    gravity = Gravity.CENTER
                },
            )
            addView(statusTextView)
            addView(
                Button(context).apply {
                    text = "Android Apps"
                    setOnClickListener { showAndroidAppPicker() }
                },
            )
            addView(
                Button(context).apply {
                    text = "Android Settings"
                    setOnClickListener {
                        runCatching { startActivity(Intent(Settings.ACTION_SETTINGS)) }
                    }
                },
            )
            addView(
                Button(context).apply {
                    text = "Start Linux Session"
                    setOnClickListener { ensureLinuxSession() }
                },
            )
        }
    }

    private fun showAndroidAppPicker() {
        val intent = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
        val apps = packageManager.queryIntentActivities(intent, 0)
            .filter { it.activityInfo.packageName != packageName }
            .sortedBy { it.loadLabel(packageManager).toString().lowercase() }
        val labels = apps.map { it.loadLabel(packageManager).toString() }.toTypedArray()
        AlertDialog.Builder(this)
            .setTitle("Android Apps")
            .setItems(labels) { _, which ->
                val info = apps[which].activityInfo
                val launch = packageManager.getLaunchIntentForPackage(info.packageName)
                if (launch != null) {
                    launch.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    runCatching { startActivity(launch) }
                }
            }
            .setNegativeButton("Close", null)
            .show()
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (nativeHandle != 0L) {
            val action = event.action
            if (action == KeyEvent.ACTION_DOWN || action == KeyEvent.ACTION_UP) {
                val handled = nativeOnKeyEvent(
                    nativeHandle,
                    event.scanCode,
                    event.keyCode,
                    action == KeyEvent.ACTION_DOWN,
                    event.eventTime.toInt(),
                )
                if (handled) {
                    return true
                }
            }
        }
        return super.dispatchKeyEvent(event)
    }

    private fun mapTouchX(rawX: Float, rawY: Float): Float {
        val w = physWidth.toFloat()
        val h = physHeight.toFloat()
        if (w <= 0f || h <= 0f) return rawX
        val mapped = when (displayTransform) {
            1 -> (1f - rawY / h) * w
            2 -> w - rawX
            3 -> (rawY / h) * w
            else -> rawX
        }
        return mapped.coerceIn(0f, w)
    }

    private fun mapTouchY(rawX: Float, rawY: Float): Float {
        val w = physWidth.toFloat()
        val h = physHeight.toFloat()
        if (w <= 0f || h <= 0f) return rawY
        val mapped = when (displayTransform) {
            1 -> (rawX / w) * h
            2 -> h - rawY
            3 -> (1f - rawX / w) * h
            else -> rawY
        }
        return mapped.coerceIn(0f, h)
    }

    private fun dispatchTouchBatch(event: MotionEvent) {
        val handle = nativeHandle
        if (handle == 0L) return

        val actionMasked = event.actionMasked
        when (actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN, MotionEvent.ACTION_MOVE -> {
                boostDisplayRefresh()
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                scheduleIdleRefreshDrop()
            }
        }
        var count = 0

        when (actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                val idx = event.actionIndex
                val rx = event.getX(idx)
                val ry = event.getY(idx)
                touchTypes[0] = TOUCH_TYPE_DOWN
                touchIds[0] = event.getPointerId(idx)
                touchTimesMs[0] = event.eventTime.toInt()
                touchXs[0] = mapTouchX(rx, ry)
                touchYs[0] = mapTouchY(rx, ry)
                count = 1
            }

            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                val idx = event.actionIndex
                val rx = event.getX(idx)
                val ry = event.getY(idx)
                touchTypes[0] = TOUCH_TYPE_UP
                touchIds[0] = event.getPointerId(idx)
                touchTimesMs[0] = event.eventTime.toInt()
                touchXs[0] = mapTouchX(rx, ry)
                touchYs[0] = mapTouchY(rx, ry)
                count = 1
            }

            MotionEvent.ACTION_MOVE -> {
                // Deliver one VSYNC-aligned pointer sample per MotionEvent instead of replaying
                // 3-4 redundant historical bursts that cause micro-stutter in nested Wayland scrolling.
                val pointerCount = event.pointerCount
                val nowTime = event.eventTime.toInt()
                var p = 0
                while (p < pointerCount && count < MAX_BATCH_SAMPLES) {
                    val rx = event.getX(p)
                    val ry = event.getY(p)
                    touchTypes[count] = TOUCH_TYPE_MOVE
                    touchIds[count] = event.getPointerId(p)
                    touchTimesMs[count] = nowTime
                    touchXs[count] = mapTouchX(rx, ry)
                    touchYs[count] = mapTouchY(rx, ry)
                    count++
                    p++
                }
            }

            MotionEvent.ACTION_CANCEL -> {
                sendTouchCancel(event.eventTime.toInt())
                return
            }
        }

        if (count > 0) {
            vsyncCoastUntilNanos = System.nanoTime() + VSYNC_COAST_NS
            nativeOnTouchBatch(
                handle,
                count,
                touchTypes,
                touchIds,
                touchTimesMs,
                touchXs,
                touchYs,
            )
            scheduleVsyncIfNeeded()
        }
    }

    private fun sendTouchCancel(eventTimeMs: Int = android.os.SystemClock.uptimeMillis().toInt()) {
        val handle = nativeHandle
        if (handle == 0L) return
        touchTypes[0] = TOUCH_TYPE_CANCEL
        touchIds[0] = -1
        touchTimesMs[0] = eventTimeMs
        touchXs[0] = 0f
        touchYs[0] = 0f
        nativeOnTouchBatch(handle, 1, touchTypes, touchIds, touchTimesMs, touchXs, touchYs)
    }

    private fun setWindowFocusable(focusable: Boolean) {
        if (!focusable && !isResumed) return
        val currentlyNotFocusable = (window.attributes.flags and WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE) != 0
        if (focusable && currentlyNotFocusable) {
            window.clearFlags(WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE)
            Log.d(TAG, "Restored Display 0 window focusability")
        } else if (!focusable && !currentlyNotFocusable) {
            window.addFlags(WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE)
            Log.d(TAG, "Deferred Display 0 window focusability while embedded IME is active")
        }
    }

    private fun configureWindowEdgeToEdge() {
        setShowWhenLocked(true)
        setTurnScreenOn(true)
        dismissAndroidKeyguardIfShowing()
        window.addFlags(WindowManager.LayoutParams.FLAG_ALT_FOCUSABLE_IM)
        window.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_HIDDEN)
        window.setDecorFitsSystemWindows(false)
        window.attributes = window.attributes.apply {
            layoutInDisplayCutoutMode =
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
        }
    }

    private fun dismissAndroidKeyguardIfShowing() {
        runCatching {
            val km = getSystemService(KeyguardManager::class.java) ?: return
            // Only dismiss a non-secure (Swipe) keyguard automatically; when the user has
            // configured a secure Android screen lock, calling requestDismissKeyguard() on every
            // wake pops the Android bouncer on top of the Wayland session lockscreen, whereas
            // setShowWhenLocked(true) already keeps SurfaceActivity visible without double prompts.
            if (km.isKeyguardLocked && !km.isKeyguardSecure) {
                km.requestDismissKeyguard(this, null)
            }
        }
    }

    private fun setAndroidStatusBarDisabled(disabled: Boolean) {
        runCatching {
            val sbm = getSystemService("statusbar") ?: return
            // StatusBarManager @SystemApi disable() / disable2() flags hold a persistent IBinder token
            // owned by this privileged platform Activity so SystemUI NEVER pulls down Android's
            // notification shade or status bar when swiping from the top edge of the Wayland session.
            val flags1 = if (disabled) {
                0x00010000 or // DISABLE_EXPAND
                    0x00020000 or // DISABLE_NOTIFICATION_ICONS
                    0x00040000 or // DISABLE_NOTIFICATION_ALERTS
                    0x00100000 or // DISABLE_SYSTEM_INFO
                    0x00800000    // DISABLE_CLOCK
            } else {
                0
            }
            val flags2 = if (disabled) {
                0x00000001 or // DISABLE2_QUICK_SETTINGS
                    0x00000004    // DISABLE2_NOTIFICATION_SHADE
            } else {
                0
            }
            sbm.javaClass.getMethod("disable", Int::class.javaPrimitiveType).invoke(sbm, flags1)
            runCatching {
                sbm.javaClass.getMethod("disable2", Int::class.javaPrimitiveType).invoke(sbm, flags2)
            }
            Log.i(TAG, "StatusBarManager.disable($disabled) applied (flags1=0x${flags1.toString(16)}, flags2=0x${flags2.toString(16)})")
        }.onFailure {
            val reason = it.cause?.let { c -> "${c.javaClass.simpleName}: ${c.message}" } ?: "${it.javaClass.simpleName}: ${it.message}"
            Log.w(TAG, "StatusBarManager.disable($disabled) failed: $reason")
        }
    }

    private fun applyImmersiveSystemBars() {
        val controller = window.insetsController ?: return
        controller.hide(WindowInsets.Type.statusBars() or WindowInsets.Type.navigationBars())
        // Exclude BOTH top (200 px) and bottom (220 px) edges on SurfaceView and DecorView so neither
        // top-edge QuickSettings swipes nor bottom-edge Home/Switcher swipes ever trigger Android's
        // SystemGesturesPointerEventListener transient StatusBar drop-down or MotionEvent.ACTION_CANCEL.
        controller.systemBarsBehavior =
            WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        if (::surfaceView.isInitialized && physWidth > 0 && physHeight > 0) {
            // Exclude all 4 physical edges so portrait AND rotated landscape swipes (top-bar pull-down,
            // bottom home pill, side back edges) are delivered 100% exclusively to the Linux Wayland compositor.
            val exclusions = listOf(
                android.graphics.Rect(0, 0, physWidth, 200),
                android.graphics.Rect(0, (physHeight - 220).coerceAtLeast(0), physWidth, physHeight),
                android.graphics.Rect(0, 0, 120, physHeight),
                android.graphics.Rect((physWidth - 120).coerceAtLeast(0), 0, physWidth, physHeight),
            )
            surfaceView.systemGestureExclusionRects = exclusions
            window.decorView.systemGestureExclusionRects = exclusions
        }
    }

    private fun updateCutoutFromInsets(insets: WindowInsets) {
        val cutout: DisplayCutout? = insets.displayCutout
        val top = cutout?.safeInsetTop ?: 0
        if (top != cutoutTopPx) {
            cutoutTopPx = top
            if (nativeHandle != 0L) {
                nativeUpdateGeometry(
                    nativeHandle,
                    physWidth,
                    physHeight,
                    refreshRateMhz,
                    logicalScale,
                    cutoutTopPx,
                )
            }
        }
    }

    private fun boostDisplayRefresh() {
        idleDropDeadlineMs = android.os.SystemClock.uptimeMillis() + IDLE_REFRESH_DROP_MS
        if (displayInIdleRefresh) {
            displayInIdleRefresh = false
            if (::surfaceView.isInitialized) {
                applySurfaceRefreshRate(surfaceView.holder.surface, peakRefreshHz)
            }
        }
    }

    private fun scheduleIdleRefreshDrop() {
        if (peakRefreshHz <= 65f) return
        idleDropDeadlineMs = android.os.SystemClock.uptimeMillis() + IDLE_REFRESH_DROP_MS
        if (idleDropArmed.compareAndSet(false, true)) {
            mainHandler.postDelayed(idleRefreshDropRunnable, IDLE_REFRESH_DROP_MS)
        }
    }

    private fun applyHighRefreshSurfaceRate(surface: Surface) {
        displayInIdleRefresh = false
        applySurfaceRefreshRate(surface, peakRefreshHz)
        scheduleIdleRefreshDrop()
    }

    private fun applySurfaceRefreshRate(surface: Surface, hz: Float) {
        if (!surface.isValid) return
        val targetHz = hz.coerceAtLeast(60f)
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                surface.setFrameRate(
                    targetHz,
                    Surface.FRAME_RATE_COMPATIBILITY_DEFAULT,
                    Surface.CHANGE_FRAME_RATE_ONLY_IF_SEAMLESS,
                )
            } else if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                surface.setFrameRate(targetHz, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
            }
        }
        runCatching {
            val attrs = window.attributes
            if (attrs.preferredDisplayModeId != 0 || attrs.preferredRefreshRate != targetHz) {
                // Leave preferredDisplayModeId=0 so DisplayModeDirector allows seamless VRR drops
                // between peak (e.g. 120 Hz) and idle (60 Hz) without locking the panel permanently.
                attrs.preferredDisplayModeId = 0
                attrs.preferredRefreshRate = targetHz
                window.attributes = attrs
            }
        }
    }

    private fun updateDisplayGeometry() {
        val bounds = windowManager.currentWindowMetrics.bounds
        if (bounds.width() > 0 && bounds.height() > 0) {
            physWidth = bounds.width()
            physHeight = bounds.height()
        }
        logicalScale = computeLogicalScale(physWidth)

        val displayRef = display
        if (displayRef != null) {
            val modes = displayRef.supportedModes
            val peakMode = modes
                .filter { it.physicalWidth == physWidth && it.physicalHeight == physHeight }
                .maxByOrNull { it.refreshRate }
                ?: modes.maxByOrNull { it.refreshRate }
                ?: displayRef.mode
            val hz = peakMode.refreshRate
            if (hz > 0f) {
                peakRefreshHz = hz.coerceAtLeast(60f)
                refreshRateMhz = (hz * 1000f).roundToInt()
            }
            val targetHz = if (displayInIdleRefresh && peakRefreshHz > 65f) IDLE_REFRESH_HZ else peakRefreshHz
            val attrs = window.attributes
            if (attrs.preferredDisplayModeId != 0 || attrs.preferredRefreshRate != targetHz) {
                attrs.preferredDisplayModeId = 0
                attrs.preferredRefreshRate = targetHz
                window.attributes = attrs
            }
        }

        val cutout = windowManager.currentWindowMetrics.windowInsets.displayCutout
        if (cutout != null) {
            cutoutTopPx = cutout.safeInsetTop
        }
    }

    private fun computeLogicalScale(physicalWidthPx: Int): Float {
        // Logical scale from ro.andy.display.logical_width, else a 480 px wide viewport.
        if (physicalWidthPx <= 0) return 2.25f
        val targetWidth = readLogicalWidthProperty() ?: DEFAULT_LOGICAL_WIDTH_PX
        return (physicalWidthPx.toFloat() / targetWidth).coerceIn(1.0f, 4.0f)
    }

    private fun readLogicalWidthProperty(): Float? = runCatching {
        val cls = Class.forName("android.os.SystemProperties")
        val get = cls.getMethod("get", String::class.java, String::class.java)
        val raw = get.invoke(null, "ro.andy.display.logical_width", "") as? String
        raw?.toFloatOrNull()?.takeIf { it >= 320f }
    }.getOrNull()

    private fun scheduleVsyncIfNeeded() {
        if (!isResumed && !screenOffLocking.get()) return
        if (vsyncScheduled.compareAndSet(false, true)) {
            choreographer.postFrameCallback(this)
        }
    }

    private fun stopVsync() {
        if (vsyncScheduled.getAndSet(false)) {
            choreographer.removeFrameCallback(this)
        }
    }

    private fun openAdpfSession() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return
        if (adpfSession != null) return
        val mgr = getSystemService(PerformanceHintManager::class.java) ?: return
        val targetNs = if (refreshRateMhz > 0) {
            1_000_000_000_000L / refreshRateMhz.toLong()
        } else {
            DEFAULT_TARGET_FRAME_NS
        }
        try {
            val tids = intArrayOf(Process.myTid())
            adpfSession = mgr.createHintSession(tids, targetNs)
        } catch (e: Exception) {
            Log.w(TAG, "ADPF hint session unavailable: ${e.message}")
        }
    }

    private fun closeAdpfSession() {
        try {
            adpfSession?.close()
        } catch (_: Exception) {
            // Ignore cleanup failure.
        }
        adpfSession = null
    }

    private fun setFocus(focused: Boolean) {
        callSupervisor("SetFocus", JSONObject().put("focused", focused))
    }

    private fun setScreen(screenOn: Boolean) {
        callSupervisor("SetScreen", JSONObject().put("screenOn", screenOn))
    }

    /**
     * Starts the session unless it is running against the current Wayland socket.
     * The supervisor replaces an instance that was started against a previous socket.
     */
    private fun ensureLinuxSession() {
        val spec = JSONObject()
            .put("program", SESSION_PROGRAM)
            .put("class", "gui")
            .put("name", "andy-session")
        callSupervisor("EnsureSession", JSONObject().put("spec", spec)) { ok, detail ->
            if (!ok && !waylandClientActive.get()) {
                updateFallbackStatus("Linux session not started: $detail")
            }
        }
    }

    private fun updateFallbackStatus(message: String) {
        runOnUiThread {
            if (::statusTextView.isInitialized) {
                statusTextView.text = message
            }
        }
    }

    /**
     * One Varlink call to org.andy.Supervisor on a fresh connection. [onReply] receives
     * success and, on failure, the error name with its parameters or the I/O error.
     */
    private fun callSupervisor(
        member: String,
        parameters: JSONObject,
        shouldRun: (() -> Boolean)? = null,
        onReply: ((Boolean, String) -> Unit)? = null,
    ) {
        val method = "$SUPERVISOR_INTERFACE.$member"
        if (supervisorExecutor.isShutdown) {
            onReply?.invoke(false, "executor shut down")
            return
        }
        runCatching {
            supervisorExecutor.execute {
                if (shouldRun != null && !shouldRun()) {
                    onReply?.invoke(false, "cancelled")
                    return@execute
                }
                try {
                    LocalSocket(LocalSocket.SOCKET_STREAM).use { socket ->
                        socket.connect(LocalSocketAddress(SUPERVISOR_SOCKET_PATH, LocalSocketAddress.Namespace.FILESYSTEM))
                        val deadlineMs = SystemClock.elapsedRealtime() + SUPERVISOR_TIMEOUT_MS
                        socket.soTimeout = SUPERVISOR_TIMEOUT_MS
                        val out = socket.outputStream
                        val payload = JSONObject().put("method", method).put("parameters", parameters).toString().toByteArray(Charsets.UTF_8)
                        val frame = ByteArray(payload.size + 1)
                        System.arraycopy(payload, 0, frame, 0, payload.size)
                        out.write(frame)
                        out.flush()
                        val reply = readVarlinkMessage(socket, deadlineMs) ?: throw IOException("connection closed")
                        if (reply.has("error")) {
                            val detail = "${reply.getString("error")} ${reply.optJSONObject("parameters") ?: ""}".trim()
                            Log.w(TAG, "$method: $detail")
                            onReply?.invoke(false, detail)
                        } else {
                            onReply?.invoke(true, "")
                        }
                    }
                } catch (e: IOException) {
                    Log.d(TAG, "$method: ${e.message}")
                    onReply?.invoke(false, e.message ?: "I/O error")
                } catch (e: JSONException) {
                    Log.w(TAG, "$method: malformed reply: ${e.message}")
                    onReply?.invoke(false, "malformed reply")
                }
            }
        }.onFailure {
            Log.d(TAG, "$method: executor rejected: ${it.message}")
            onReply?.invoke(false, it.message ?: "executor rejected")
        }
    }

    private fun readVarlinkMessage(socket: LocalSocket, deadlineMs: Long): JSONObject? {
        val input: InputStream = socket.inputStream
        val chunk = ByteArray(4096)
        var accum: ByteArrayOutputStream? = null
        while (true) {
            val remainingMs = deadlineMs - SystemClock.elapsedRealtime()
            if (remainingMs <= 0L) {
                throw IOException("timed out reading reply")
            }
            socket.soTimeout = remainingMs.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
            val n = input.read(chunk)
            if (n < 0) {
                if (accum != null && accum.size() > 0) {
                    throw IOException("truncated reply")
                }
                return null
            }
            var nul = -1
            for (i in 0 until n) {
                if (chunk[i] == 0.toByte()) {
                    nul = i
                    break
                }
            }
            if (nul >= 0) {
                val json = if (accum == null) {
                    if (nul > MAX_REPLY_BYTES) throw IOException("reply exceeds $MAX_REPLY_BYTES bytes")
                    String(chunk, 0, nul, Charsets.UTF_8)
                } else {
                    if (accum.size() + nul > MAX_REPLY_BYTES) throw IOException("reply exceeds $MAX_REPLY_BYTES bytes")
                    if (nul > 0) accum.write(chunk, 0, nul)
                    accum.toString(Charsets.UTF_8.name())
                }
                return JSONObject(json)
            }
            if (n > 0) {
                val out = accum ?: ByteArrayOutputStream(minOf(MAX_REPLY_BYTES, maxOf(n * 2, 1024))).also { accum = it }
                if (out.size() + n > MAX_REPLY_BYTES) throw IOException("reply exceeds $MAX_REPLY_BYTES bytes")
                out.write(chunk, 0, n)
            }
        }
    }

    // Native JNI interface implemented in jni/surface_jni.cpp
    private external fun nativeCreate(
        socketPath: String,
        width: Int,
        height: Int,
        refreshRateMhz: Int,
        logicalScale: Float,
        cutoutTopPx: Int,
    ): Long

    private external fun nativeDestroy(handle: Long)
    private external fun nativeSetActive(handle: Long, active: Boolean)
    private external fun nativeOnSurfaceCreated(handle: Long, surface: Surface, width: Int, height: Int)
    private external fun nativeOnSurfaceChanged(
        handle: Long,
        surface: Surface,
        width: Int,
        height: Int,
        refreshRateMhz: Int,
        logicalScale: Float,
        cutoutTopPx: Int,
    )
    private external fun nativeOnSurfaceDestroyed(handle: Long)
    private external fun nativeUpdateGeometry(
        handle: Long,
        width: Int,
        height: Int,
        refreshRateMhz: Int,
        logicalScale: Float,
        cutoutTopPx: Int,
    )
    private external fun nativeOnVsync(handle: Long, frameTimeNanos: Long): Boolean
    private external fun nativeOnTouchBatch(
        handle: Long,
        count: Int,
        types: IntArray,
        ids: IntArray,
        timesMs: IntArray,
        xs: FloatArray,
        ys: FloatArray,
    )
    private external fun nativeOnKeyEvent(
        handle: Long,
        scanCode: Int,
        keyCode: Int,
        pressed: Boolean,
        timeMs: Int,
    ): Boolean
}
