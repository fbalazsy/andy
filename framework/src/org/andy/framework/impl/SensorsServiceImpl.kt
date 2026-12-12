// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.hardware.Sensor
import android.hardware.SensorEvent
import android.hardware.SensorEventListener
import android.hardware.SensorManager
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.LinkedBlockingDeque
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.sensorReadings
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.SensorsIdl
import org.andy.framework.varlink.SensorsService
import org.andy.framework.varlink.VarlinkError

/** Implements `org.andy.Sensors` using [AndyFrameworkService.orientationBridge] and [SensorManager]. */
class SensorsServiceImpl(private val svc: AndyFrameworkService) : SensorsService {

    private val lightClaims = ConcurrentHashMap<String, Int>()
    private val proximityClaims = ConcurrentHashMap<String, Int>()
    private val compassClaims = ConcurrentHashMap<String, Int>()

    @Volatile
    private var lightLux: Double? = null

    @Volatile
    private var proximityNear: Boolean? = null

    private val lock = Any()
    private var screenAwake = true
    private var lightRegistered = false
    private var proximityRegistered = false

    /** Unregisters claimed light/proximity listeners during screen-off to avoid waking the sensor hub. */
    fun setScreenAwake(awake: Boolean) {
        synchronized(lock) {
            if (screenAwake == awake) return
            screenAwake = awake
            val sm = svc.getSystemService(SensorManager::class.java) ?: return
            if (!awake) {
                if (lightRegistered) {
                    runCatching { sm.unregisterListener(lightListener) }
                    lightRegistered = false
                }
                if (proximityRegistered) {
                    runCatching { sm.unregisterListener(proximityListener) }
                    proximityRegistered = false
                }
            } else {
                if (lightClaims.isNotEmpty() && !lightRegistered) {
                    sm.getDefaultSensor(Sensor.TYPE_LIGHT)?.let { s ->
                        runCatching {
                            sm.registerListener(lightListener, s, SensorManager.SENSOR_DELAY_NORMAL)
                            lightRegistered = true
                        }
                    }
                }
                if (proximityClaims.isNotEmpty() && !proximityRegistered) {
                    sm.getDefaultSensor(Sensor.TYPE_PROXIMITY)?.let { s ->
                        runCatching {
                            sm.registerListener(proximityListener, s, SensorManager.SENSOR_DELAY_NORMAL)
                            proximityRegistered = true
                        }
                    }
                }
            }
        }
    }

    fun close() {
        synchronized(lock) {
            val sm = svc.getSystemService(SensorManager::class.java)
            if (lightRegistered) {
                runCatching { sm?.unregisterListener(lightListener) }
                lightRegistered = false
            }
            if (proximityRegistered) {
                runCatching { sm?.unregisterListener(proximityListener) }
                proximityRegistered = false
            }
            lightClaims.clear()
            proximityClaims.clear()
            compassClaims.clear()
        }
    }

    private val lightListener = object : SensorEventListener {
        override fun onSensorChanged(event: SensorEvent) {
            if (event.values.isNotEmpty()) {
                lightLux = event.values[0].toDouble()
            }
        }

        override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) = Unit
    }

    private val proximityListener = object : SensorEventListener {
        override fun onSensorChanged(event: SensorEvent) {
            if (event.values.isNotEmpty()) {
                val maxRange = event.sensor?.maximumRange ?: 5f
                proximityNear = event.values[0] < maxRange
            }
        }

        override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) = Unit
    }

    override fun getReadings(params: SensorsIdl.GetReadingsParams, call: CallContext): SensorsIdl.GetReadingsReply {
        val base = svc.sensorReadings()
        val sm = svc.getSystemService(SensorManager::class.java)
        val hasLight = sm?.getDefaultSensor(Sensor.TYPE_LIGHT) != null
        val hasProximity = sm?.getDefaultSensor(Sensor.TYPE_PROXIMITY) != null
        val claimed = LinkedHashSet<SensorsIdl.Sensor>(base.claimed)
        if (lightClaims.isNotEmpty()) claimed.add(SensorsIdl.Sensor.LIGHT)
        if (proximityClaims.isNotEmpty()) claimed.add(SensorsIdl.Sensor.PROXIMITY)
        if (compassClaims.isNotEmpty()) claimed.add(SensorsIdl.Sensor.COMPASS)

        return SensorsIdl.GetReadingsReply(
            base.copy(
                hasLight = hasLight,
                lightLux = if (hasLight) lightLux else null,
                hasProximity = hasProximity,
                proximityNear = if (hasProximity) proximityNear else null,
                claimed = claimed.toList(),
            ),
        )
    }

    override fun claim(params: SensorsIdl.ClaimParams, call: CallContext): SensorsIdl.ClaimReply {
        val caller = "uid=${call.uid}"
        when (params.sensor) {
            SensorsIdl.Sensor.ACCELEROMETER -> {
                val bridge = svc.orientationBridge ?: throw VarlinkError.unavailable("accelerometer")
                if (!bridge.hasAccelerometer) throw VarlinkError.unavailable("accelerometer")
                bridge.claim(caller)
            }
            SensorsIdl.Sensor.LIGHT -> {
                val sm = svc.getSystemService(SensorManager::class.java)
                    ?: throw VarlinkError.unavailable("light")
                val sensor = sm.getDefaultSensor(Sensor.TYPE_LIGHT)
                    ?: throw VarlinkError.unavailable("light")
                synchronized(lock) {
                    lightClaims.merge(caller, 1, Int::plus)
                    if (screenAwake && !lightRegistered) {
                        runCatching {
                            sm.registerListener(lightListener, sensor, SensorManager.SENSOR_DELAY_NORMAL)
                            lightRegistered = true
                        }.onFailure {
                            decrementClaim(lightClaims, caller)
                            throw VarlinkError.unavailable("light")
                        }
                    }
                }
            }
            SensorsIdl.Sensor.PROXIMITY -> {
                val sm = svc.getSystemService(SensorManager::class.java)
                    ?: throw VarlinkError.unavailable("proximity")
                val sensor = sm.getDefaultSensor(Sensor.TYPE_PROXIMITY)
                    ?: throw VarlinkError.unavailable("proximity")
                synchronized(lock) {
                    proximityClaims.merge(caller, 1, Int::plus)
                    if (screenAwake && !proximityRegistered) {
                        runCatching {
                            sm.registerListener(proximityListener, sensor, SensorManager.SENSOR_DELAY_NORMAL)
                            proximityRegistered = true
                        }.onFailure {
                            decrementClaim(proximityClaims, caller)
                            throw VarlinkError.unavailable("proximity")
                        }
                    }
                }
            }
            SensorsIdl.Sensor.COMPASS -> {
                val sm = svc.getSystemService(SensorManager::class.java)
                    ?: throw VarlinkError.unavailable("compass")
                if (sm.getDefaultSensor(Sensor.TYPE_MAGNETIC_FIELD) == null) {
                    throw VarlinkError.unavailable("compass")
                }
                compassClaims.merge(caller, 1, Int::plus)
            }
        }
        return SensorsIdl.ClaimReply()
    }

    override fun release(params: SensorsIdl.ReleaseParams, call: CallContext): SensorsIdl.ReleaseReply {
        val caller = "uid=${call.uid}"
        when (params.sensor) {
            SensorsIdl.Sensor.ACCELEROMETER -> {
                svc.orientationBridge?.release(caller)
            }
            SensorsIdl.Sensor.LIGHT -> {
                synchronized(lock) {
                    decrementClaim(lightClaims, caller)
                    if (lightClaims.isEmpty() && lightRegistered) {
                        runCatching { svc.getSystemService(SensorManager::class.java)?.unregisterListener(lightListener) }
                        lightRegistered = false
                    }
                }
            }
            SensorsIdl.Sensor.PROXIMITY -> {
                synchronized(lock) {
                    decrementClaim(proximityClaims, caller)
                    if (proximityClaims.isEmpty() && proximityRegistered) {
                        runCatching { svc.getSystemService(SensorManager::class.java)?.unregisterListener(proximityListener) }
                        proximityRegistered = false
                    }
                }
            }
            SensorsIdl.Sensor.COMPASS -> {
                decrementClaim(compassClaims, caller)
            }
        }
        return SensorsIdl.ReleaseReply()
    }

    override fun listSensors(
        params: SensorsIdl.ListSensorsParams,
        call: CallContext,
    ): SensorsIdl.ListSensorsReply {
        val sm = svc.getSystemService(SensorManager::class.java)
            ?: return SensorsIdl.ListSensorsReply(emptyList())
        val sensors = sm.getSensorList(Sensor.TYPE_ALL).mapNotNull { s ->
            val mapped = androidTypeToSensor(s.type) ?: return@mapNotNull null
            SensorsIdl.SensorInfo(
                sensor = mapped,
                name = s.name ?: "",
                vendor = s.vendor ?: "",
                minDelayUs = s.minDelay.toLong(),
                maxRange = s.maximumRange.toDouble(),
                wakeup = s.isWakeUpSensor,
            )
        }
        return SensorsIdl.ListSensorsReply(sensors)
    }

    override fun monitor(
        params: SensorsIdl.MonitorParams,
        call: CallContext,
        emit: (SensorsIdl.MonitorReply) -> Boolean,
    ) {
        val sm = svc.getSystemService(SensorManager::class.java)
            ?: throw VarlinkError.unavailable(params.sensor.wire)
        val androidSensor = sm.getDefaultSensor(sensorToAndroidType(params.sensor))
            ?: throw VarlinkError.unavailable(params.sensor.wire)
        val periodUs = params.samplingPeriodUs
            ?.coerceIn(0L, Int.MAX_VALUE.toLong())
            ?.toInt()
            ?: SensorManager.SENSOR_DELAY_NORMAL
        val queue = LinkedBlockingDeque<SensorsIdl.Sample>(64)
        val listener = object : SensorEventListener {
            override fun onSensorChanged(event: SensorEvent) {
                val sample = SensorsIdl.Sample(
                    sensor = params.sensor,
                    timestampNs = event.timestamp,
                    values = event.values.map { it.toDouble() },
                    accuracy = event.accuracy.toLong(),
                )
                while (!queue.offerLast(sample)) {
                    queue.pollFirst()
                }
            }

            override fun onAccuracyChanged(sensor: Sensor?, accuracy: Int) = Unit
        }
        val registered = runCatching {
            sm.registerListener(listener, androidSensor, periodUs)
        }.getOrDefault(false)
        if (!registered) {
            throw VarlinkError.unavailable(params.sensor.wire)
        }
        try {
            while (true) {
                val sample = try {
                    queue.take()
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                    return
                }
                if (!emit(SensorsIdl.MonitorReply(sample))) return
            }
        } finally {
            runCatching { sm.unregisterListener(listener) }
        }
    }

    private fun androidTypeToSensor(type: Int): SensorsIdl.Sensor? = when (type) {
        Sensor.TYPE_ACCELEROMETER -> SensorsIdl.Sensor.ACCELEROMETER
        Sensor.TYPE_LIGHT -> SensorsIdl.Sensor.LIGHT
        Sensor.TYPE_PROXIMITY -> SensorsIdl.Sensor.PROXIMITY
        Sensor.TYPE_MAGNETIC_FIELD -> SensorsIdl.Sensor.COMPASS
        else -> null
    }

    private fun sensorToAndroidType(sensor: SensorsIdl.Sensor): Int = when (sensor) {
        SensorsIdl.Sensor.ACCELEROMETER -> Sensor.TYPE_ACCELEROMETER
        SensorsIdl.Sensor.LIGHT -> Sensor.TYPE_LIGHT
        SensorsIdl.Sensor.PROXIMITY -> Sensor.TYPE_PROXIMITY
        SensorsIdl.Sensor.COMPASS -> Sensor.TYPE_MAGNETIC_FIELD
    }

    private fun decrementClaim(map: ConcurrentHashMap<String, Int>, caller: String) {
        map.computeIfPresent(caller) { _, count -> if (count > 1) count - 1 else null }
    }
}
