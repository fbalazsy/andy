package org.andy.framework.service

import android.app.ActivityManager
import android.app.TaskStackListener
import android.content.Context
import android.content.Intent
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs
import kotlin.math.acos
import kotlin.math.atan2
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt
import kotlin.math.sqrt

/**
 * Device orientation and the orientation requested by Android apps shown in session windows.
 *
 * 1. Reads the gravity (or accelerometer) sensor only while at least one session client holds
 *    a claim (org.andy.Sensors.Claim) and the screen is on, and converts the vector into
 *    iio-sensor-proxy orientation and tilt names with the same hysteresis and a short debounce.
 *
 * 2. Registers a [TaskStackListener] with ActivityTaskManager so that the orientation an app
 *    declares in its manifest or requests with `Activity.setRequestedOrientation` is reported
 *    for its window.
 */
class OrientationTracker(
    private val context: Context,
    private val onPhysicalOrientationChanged: () -> Unit,
    private val onAppOrientationChanged: (pkg: String, hint: String) -> Unit,
) : SensorEventListener {

    companion object {
        private const val TAG = "AndyOrientation"
        @Volatile var activeInstance: OrientationTracker? = null
        // Android CDD standard on-change hardware orientation sensor (REPORTING_MODE_ON_CHANGE).
        // Offloaded to the sensor hub DSP: delivers zero events and zero AP wakeups while stationary.
        private const val TYPE_DEVICE_ORIENTATION = 27
        // Standard iio-sensor-proxy hysteresis thresholds (degrees) for continuous fallback sensors.
        private const val THRESHOLD_DEG = 35
        private const val SAME_AXIS_LIMIT_DEG = 50
        private const val DEBOUNCE_MS = 220L
        private const val ACCEL_LPF_ALPHA = 0.25f

        /** Maps an `ActivityInfo.SCREEN_ORIENTATION_*` constant to an orientation hint. */
        fun mapScreenOrientationToHint(screenOrientation: Int): String = when (screenOrientation) {
            ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE -> "landscape"
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE,
            ActivityInfo.SCREEN_ORIENTATION_USER_LANDSCAPE -> "sensor_landscape"
            ActivityInfo.SCREEN_ORIENTATION_REVERSE_LANDSCAPE -> "reverse_landscape"
            ActivityInfo.SCREEN_ORIENTATION_PORTRAIT,
            ActivityInfo.SCREEN_ORIENTATION_NOSENSOR -> "portrait"
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_PORTRAIT,
            ActivityInfo.SCREEN_ORIENTATION_USER_PORTRAIT -> "sensor_portrait"
            ActivityInfo.SCREEN_ORIENTATION_REVERSE_PORTRAIT -> "reverse_portrait"
            ActivityInfo.SCREEN_ORIENTATION_FULL_SENSOR -> "full_sensor"
            ActivityInfo.SCREEN_ORIENTATION_LOCKED -> "locked"
            else -> "auto"
        }

        fun isLandscapeHint(hint: String): Boolean =
            hint == "landscape" || hint == "sensor_landscape" || hint == "reverse_landscape"

        /**
         * Resolves the static `android:screenOrientation` declared on a package's launcher
         * Activity before the first VirtualDisplay frame is rendered.
         */
        fun resolveInitialOrientation(context: Context, launchIntent: Intent): Pair<Int, String> {
            val raw = runCatching {
                val ri = context.packageManager.resolveActivity(
                    launchIntent,
                    PackageManager.MATCH_DEFAULT_ONLY,
                )
                ri?.activityInfo?.screenOrientation ?: ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
            }.getOrDefault(ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED)
            return raw to mapScreenOrientationToHint(raw)
        }

        /**
         * iio-sensor-proxy orientation calculation.
         * Expects gravity vector in `iio-sensor-proxy` frame (`gx = -ax, gy = -ay, gz = -az`
         * relative to Android's `Sensor.TYPE_ACCELEROMETER` / `TYPE_GRAVITY` reaction vector):
         *   - Upright portrait (`ay = +g` -> `gy = -g`) -> `"normal"`
         *   - Natural landscape / camera left (`ax = +g` -> `gx = -g`) -> `"right-up"` (Wayland transform 3 = 270 CCW)
         *   - Reverse landscape / camera right (`ax = -g` -> `gx = +g`) -> `"left-up"` (Wayland transform 1 = 90 CCW)
         *   - Upside down (`ay = -g` -> `gy = +g`) -> `"bottom-up"` (Wayland transform 2 = 180)
         */
        fun computeOrientation(prev: String, gx: Float, gy: Float, gz: Float): String {
            val x = gx.toDouble()
            val y = gy.toDouble()
            val z = gz.toDouble()
            val portrait = Math.toDegrees(atan2(x, sqrt(y * y + z * z))).roundToInt()
            val landscape = Math.toDegrees(atan2(y, sqrt(x * x + z * z))).roundToInt()
            if (abs(portrait) > THRESHOLD_DEG && abs(landscape) > THRESHOLD_DEG) {
                return prev
            }
            if (abs(portrait) > THRESHOLD_DEG) {
                val ret = if (portrait > 0) "left-up" else "right-up"
                if ((prev == "left-up" || prev == "right-up") && abs(portrait) < SAME_AXIS_LIMIT_DEG) {
                    return prev
                }
                return ret
            }
            if (abs(landscape) > THRESHOLD_DEG) {
                val ret = if (landscape > 0) "bottom-up" else "normal"
                if ((prev == "bottom-up" || prev == "normal") && abs(landscape) < SAME_AXIS_LIMIT_DEG) {
                    return prev
                }
                return ret
            }
            return prev
        }

        fun computeTilt(gx: Float, gy: Float, gz: Float): String {
            val g = sqrt((gx * gx + gy * gy + gz * gz).toDouble())
            if (g < 1e-3) return "undefined"
            val cosA = max(-1.0, min(1.0, gz.toDouble() / g))
            val angle = Math.toDegrees(acos(cosA))
            return when {
                angle < 10.0 -> "face-down"
                angle > 170.0 -> "face-up"
                angle < 80.0 -> "tilted-down"
                angle > 100.0 -> "tilted-up"
                else -> "vertical"
            }
        }
    }

    private val sensorManager: SensorManager? = context.getSystemService(SensorManager::class.java)
    private val deviceOrientationSensor: Sensor? =
        sensorManager?.getDefaultSensor(TYPE_DEVICE_ORIENTATION)
            ?.takeIf { it.reportingMode == Sensor.REPORTING_MODE_ON_CHANGE }
    private val gravitySensor: Sensor? = if (deviceOrientationSensor != null) {
        null
    } else {
        sensorManager?.getDefaultSensor(Sensor.TYPE_GRAVITY)
            ?: sensorManager?.getDefaultSensor(Sensor.TYPE_ACCELEROMETER)
    }
    private val activeSensor: Sensor? = deviceOrientationSensor ?: gravitySensor
    private val isOnChangeOrientation: Boolean = deviceOrientationSensor != null
    private val isRawAccel: Boolean =
        gravitySensor != null && gravitySensor.type == Sensor.TYPE_ACCELEROMETER

    private val mainHandler = Handler(Looper.getMainLooper())
    private val claims = ConcurrentHashMap<String, Int>()
    private val screenAwake = AtomicBoolean(true)
    private val sensorRegistered = AtomicBoolean(false)
    private val sensorLock = Any()

    private var lpfInit = false
    private var lpfX = 0f
    private var lpfY = 9.81f
    private var lpfZ = 0f

    @Volatile private var currentOrientation: String = "normal"
    @Volatile private var currentTilt: String = "vertical"
    @Volatile private var pendingOrientation: String? = null
    private val commitOrientationRunnable = Runnable {
        val next = pendingOrientation ?: return@Runnable
        pendingOrientation = null
        if (next != currentOrientation) {
            currentOrientation = next
            Log.i(TAG, "Physical orientation changed -> $next (tilt=$currentTilt)")
            onPhysicalOrientationChanged()
        }
    }

    // Track per-package active hint and displayId <-> packageName mapping
    private val packageHints = ConcurrentHashMap<String, String>()
    private val taskIdToPackage = ConcurrentHashMap<Int, String>()
    private var taskStackListener: TaskStackListener? = null
    private val taskListenerRegistered = AtomicBoolean(false)

    val hasAccelerometer: Boolean
        get() = activeSensor != null

    val orientation: String get() = currentOrientation
    val tilt: String get() = currentTilt
    val claimed: Boolean get() = claims.isNotEmpty()

    fun start() {
        activeInstance = this
        registerTaskStackListener()
        updateSensorRegistration()
    }

    fun stop() {
        if (activeInstance === this) activeInstance = null
        mainHandler.removeCallbacks(commitOrientationRunnable)
        unregisterSensor()
        unregisterTaskStackListener()
        packageHints.clear()
        taskIdToPackage.clear()
    }

    fun setScreenAwake(awake: Boolean) {
        if (screenAwake.getAndSet(awake) != awake) {
            updateSensorRegistration()
        }
    }

    /** Takes one accelerometer claim for [caller]; claims are counted per caller. */
    fun claim(caller: String) {
        claims.merge(caller, 1, Int::plus)
        updateSensorRegistration()
    }

    /** Drops one claim of [caller]; returns false when [caller] held none. */
    fun release(caller: String): Boolean {
        var held = false
        claims.computeIfPresent(caller) { _, n -> held = true; if (n > 1) n - 1 else null }
        updateSensorRegistration()
        return held
    }

    fun notifySessionStarted(pkg: String, rawOrientation: Int) {
        val hint = mapScreenOrientationToHint(rawOrientation)
        val prev = packageHints.put(pkg, hint)
        if (prev != hint) {
            Log.i(TAG, "Initial orientation hint for $pkg -> $hint (raw=$rawOrientation)")
            onAppOrientationChanged(pkg, hint)
        }
    }

    fun notifySessionClosed(pkg: String) {
        val removed = packageHints.remove(pkg)
        taskIdToPackage.entries.removeIf { it.value == pkg }
        if (removed != null) {
            onAppOrientationChanged(pkg, "")
        }
    }

    /**
     * Queries the current top Activity orientation of a package running on [displayId];
     * catches orientation changes on activity transitions (splash screen to main activity)
     * that the task listener does not report.
     */
    fun refreshTaskOrientation(pkg: String, displayId: Int): Pair<Int, String>? {
        val info = findTaskForPackageOrDisplay(pkg, displayId) ?: return null
        val (taskId, raw) = info
        if (taskId > 0) taskIdToPackage[taskId] = pkg
        if (raw == Int.MIN_VALUE) return null
        val hint = mapScreenOrientationToHint(raw)
        val prev = packageHints.put(pkg, hint)
        if (prev != hint) {
            Log.i(TAG, "Refreshed orientation hint for $pkg (task=$taskId, display=$displayId) -> $hint (raw=$raw)")
            onAppOrientationChanged(pkg, hint)
        }
        return raw to hint
    }

    private fun updateSensorRegistration(): Unit = synchronized(sensorLock) {
        val sm = sensorManager ?: return@synchronized
        val sensor = activeSensor ?: return@synchronized
        val shouldRun = screenAwake.get() && claims.isNotEmpty()
        if (shouldRun && !sensorRegistered.get()) {
            lpfInit = false
            runCatching {
                if (isOnChangeOrientation) {
                    // On-change hardware sensor: 0 events / 0 AP wakeups while stationary.
                    sm.registerListener(this, sensor, SensorManager.SENSOR_DELAY_NORMAL, 0, mainHandler)
                } else {
                    // Continuous fallback: 333 ms sampling with 1 s hardware FIFO batching.
                    sm.registerListener(this, sensor, 333_000, 1_000_000, mainHandler)
                }
                sensorRegistered.set(true)
                Log.i(TAG, "Registered orientation sensor (${sensor.name}, onChange=$isOnChangeOrientation, claims=${claims.values.sum()})")
            }.onFailure {
                sensorRegistered.set(false)
                Log.w(TAG, "Failed to register orientation sensor: ${it.message}")
            }
        } else if (!shouldRun && sensorRegistered.get()) {
            runCatching { sm.unregisterListener(this) }
            sensorRegistered.set(false)
            mainHandler.removeCallbacks(commitOrientationRunnable)
            pendingOrientation = null
            Log.i(TAG, "Unregistered orientation sensor (awake=${screenAwake.get()}, claims=${claims.values.sum()})")
        }
    }

    private fun unregisterSensor() = synchronized(sensorLock) {
        if (sensorRegistered.getAndSet(false)) {
            runCatching { sensorManager?.unregisterListener(this) }
        }
    }

    override fun onSensorChanged(event: SensorEvent) {
        val v = event.values
        if (isOnChangeOrientation) {
            if (v.isEmpty()) return
            // Standard TYPE_DEVICE_ORIENTATION values:
            //   0 = portrait (ROTATION_0)          -> "normal"
            //   1 = landscape left-down (90 CCW)   -> "right-up"
            //   2 = upside-down (180)              -> "bottom-up"
            //   3 = landscape right-down (270 CCW) -> "left-up"
            //  -1 = unknown / flat on surface      -> ignore
            val next = when (v[0].roundToInt()) {
                0 -> "normal"
                1 -> "right-up"
                2 -> "bottom-up"
                3 -> "left-up"
                else -> return
            }
            if (next != currentOrientation) {
                currentOrientation = next
                Log.i(TAG, "Physical orientation changed (on-change) -> $next")
                onPhysicalOrientationChanged()
            }
            return
        }
        if (v.size < 3) return
        val ax: Float
        val ay: Float
        val az: Float
        if (isRawAccel) {
            if (!lpfInit) {
                lpfX = v[0]; lpfY = v[1]; lpfZ = v[2]
                lpfInit = true
            } else {
                lpfX += ACCEL_LPF_ALPHA * (v[0] - lpfX)
                lpfY += ACCEL_LPF_ALPHA * (v[1] - lpfY)
                lpfZ += ACCEL_LPF_ALPHA * (v[2] - lpfZ)
            }
            ax = lpfX; ay = lpfY; az = lpfZ
        } else {
            ax = v[0]; ay = v[1]; az = v[2]
        }

        // Convert Android reaction-acceleration (+g upward) to iio-sensor-proxy gravity frame (-g).
        val gx = -ax
        val gy = -ay
        val gz = -az

        val newTilt = computeTilt(gx, gy, gz)
        val tiltChanged = newTilt != currentTilt
        if (tiltChanged) {
            currentTilt = newTilt
        }

        val candidate = computeOrientation(currentOrientation, gx, gy, gz)
        if (candidate != currentOrientation) {
            if (candidate != pendingOrientation) {
                pendingOrientation = candidate
                mainHandler.removeCallbacks(commitOrientationRunnable)
                mainHandler.postDelayed(commitOrientationRunnable, DEBOUNCE_MS)
            }
        } else {
            pendingOrientation = null
            mainHandler.removeCallbacks(commitOrientationRunnable)
            if (tiltChanged) {
                onPhysicalOrientationChanged()
            }
        }
    }

    override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) = Unit

    private fun registerTaskStackListener() {
        if (taskListenerRegistered.get()) return
        runCatching {
            val listener = object : TaskStackListener() {
                override fun onActivityRequestedOrientationChanged(taskId: Int, requestedOrientation: Int) {
                    handleRequestedOrientation(taskId, requestedOrientation)
                }

                override fun onTaskMovedToFront(taskInfo: ActivityManager.RunningTaskInfo) {
                    handleTaskInfoUpdate(taskInfo)
                    val pkg = taskInfo.topActivity?.packageName ?: taskInfo.baseActivity?.packageName
                    if (!pkg.isNullOrEmpty()) {
                        val disp = runCatching {
                            taskInfo.javaClass.getField("displayId").getInt(taskInfo)
                        }.getOrDefault(-1)
                        if (disp == 0) {
                            VirtualWindowManager.reparentEscapedDisplay0Task(context, taskInfo.taskId, pkg)
                        }
                        VirtualWindowManager.onTaskEvent(pkg, removed = false)
                    }
                }

                override fun onTaskRemoved(taskId: Int) {
                    val pkg = taskIdToPackage.remove(taskId)
                    VirtualWindowManager.onTaskEvent(pkg, removed = true)
                }
            }
            val atmCls = Class.forName("android.app.ActivityTaskManager")
            val iAtm = atmCls.getMethod("getService").invoke(null) ?: return
            val ifaceCls = Class.forName("android.app.ITaskStackListener")
            iAtm.javaClass.getMethod("registerTaskStackListener", ifaceCls).invoke(iAtm, listener)
            taskStackListener = listener
            taskListenerRegistered.set(true)
            Log.i(TAG, "Registered TaskStackListener for requested app orientation")
        }.onFailure {
            Log.w(TAG, "TaskStackListener registration unavailable (${it.message}); using task queries only")
        }
    }

    private fun unregisterTaskStackListener() {
        val listener = taskStackListener ?: return
        taskStackListener = null
        if (!taskListenerRegistered.compareAndSet(true, false)) return
        runCatching {
            val atmCls = Class.forName("android.app.ActivityTaskManager")
            val iAtm = atmCls.getMethod("getService").invoke(null) ?: return
            val ifaceCls = Class.forName("android.app.ITaskStackListener")
            iAtm.javaClass.getMethod("unregisterTaskStackListener", ifaceCls).invoke(iAtm, listener)
        }
    }

    private fun handleRequestedOrientation(taskId: Int, requestedOrientation: Int) {
        val active = VirtualWindowManager.listActiveWindows()
        if (active.isEmpty()) return
        val pkg = taskIdToPackage[taskId] ?: resolvePackageForTaskId(taskId, active) ?: return
        if (!active.containsKey(pkg)) return
        taskIdToPackage[taskId] = pkg
        val hint = mapScreenOrientationToHint(requestedOrientation)
        val prev = packageHints.put(pkg, hint)
        if (prev != hint) {
            Log.i(TAG, "Dynamic setRequestedOrientation for $pkg (task=$taskId) -> $hint (raw=$requestedOrientation)")
            onAppOrientationChanged(pkg, hint)
        }
    }

    private fun handleTaskInfoUpdate(taskInfo: ActivityManager.RunningTaskInfo) {
        val active = VirtualWindowManager.listActiveWindows()
        if (active.isEmpty()) return
        val pkg = taskInfo.topActivity?.packageName ?: taskInfo.baseActivity?.packageName ?: return
        if (!active.containsKey(pkg)) return
        taskIdToPackage[taskInfo.taskId] = pkg
        val raw = extractScreenOrientation(taskInfo)
        if (raw == Int.MIN_VALUE) return
        val hint = mapScreenOrientationToHint(raw)
        val prev = packageHints.put(pkg, hint)
        if (prev != hint) {
            Log.i(TAG, "Task front orientation for $pkg (task=${taskInfo.taskId}) -> $hint (raw=$raw)")
            onAppOrientationChanged(pkg, hint)
        }
    }

    private fun resolvePackageForTaskId(taskId: Int, active: Map<String, Int>): String? {
        return runCatching {
            val am = context.getSystemService(ActivityManager::class.java) ?: return null
            @Suppress("DEPRECATION")
            val tasks = am.getRunningTasks(64) ?: return null
            for (t in tasks) {
                if (t.taskId != taskId) continue
                val topPkg = t.topActivity?.packageName ?: t.baseActivity?.packageName
                if (topPkg != null && active.containsKey(topPkg)) return topPkg
                val dispId = runCatching { t.javaClass.getField("displayId").getInt(t) }.getOrDefault(-1)
                if (dispId > 0) {
                    active.entries.firstOrNull { it.value == dispId }?.let { return it.key }
                }
            }
            null
        }.getOrNull()
    }

    private fun findTaskForPackageOrDisplay(pkg: String, displayId: Int): Pair<Int, Int>? {
        return runCatching {
            val am = context.getSystemService(ActivityManager::class.java) ?: return null
            @Suppress("DEPRECATION")
            val tasks = am.getRunningTasks(64) ?: return null
            for (t in tasks) {
                if (t.numActivities <= 0 || t.topActivity == null) continue
                val disp = runCatching { t.javaClass.getField("displayId").getInt(t) }.getOrDefault(-1)
                val topPkg = t.topActivity?.packageName
                val basePkg = t.baseActivity?.packageName
                if ((displayId > 0 && disp == displayId) || topPkg == pkg || basePkg == pkg) {
                    return t.taskId to extractScreenOrientation(t)
                }
            }
            null
        }.getOrNull()
    }

    private fun extractScreenOrientation(taskInfo: ActivityManager.RunningTaskInfo): Int {
        // 1. Android 12-17 TaskInfo.topActivityInfo (ActivityInfo with resolved screenOrientation)
        runCatching {
            val ai = taskInfo.javaClass.getField("topActivityInfo").get(taskInfo) as? ActivityInfo
            if (ai != null) return ai.screenOrientation
        }
        // 2. Fallback: look up topActivity component via PackageManager
        val comp = taskInfo.topActivity ?: return Int.MIN_VALUE
        return runCatching {
            context.packageManager.getActivityInfo(comp, 0).screenOrientation
        }.getOrDefault(Int.MIN_VALUE)
    }
}
