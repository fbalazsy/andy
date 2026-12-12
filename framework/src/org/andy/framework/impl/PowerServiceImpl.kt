// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.Intent
import android.os.PowerManager
import android.provider.Settings
import java.io.File
import java.lang.reflect.InvocationTargetException
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.abs
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.battery
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.PowerIdl
import org.andy.framework.varlink.PowerService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

/** Implements `org.andy.Power` on top of Android's [PowerManager], battery state and thermal sysfs. */
class PowerServiceImpl(private val svc: AndyFrameworkService) : PowerService {

    companion object {
        private const val THERMAL_SYSFS_DIR = "/sys/class/thermal"
        private val CHARGE_LIMIT_NODES = listOf(
            "/sys/class/power_supply/battery/charge_control_end_threshold",
            "/sys/class/power_supply/battery/charge_stop_level",
            "/sys/class/power_supply/battery/charge_control_limit",
        )
        private val REVERSE_WIRELESS_NODES = listOf(
            "/sys/class/power_supply/wireless/reverse_chg_mode",
            "/sys/class/power_supply/wireless/tx_mode",
            "/sys/class/power_supply/wireless/wls_reverse_chg",
            "/sys/class/power_supply/battery/reverse_chg_mode",
        )
    }

    val hub = EventHub<PowerIdl.MonitorReply>()

    @Volatile
    private var requestedProfile: PowerIdl.PowerProfile = PowerIdl.PowerProfile.BALANCED

    private val nextCookie = AtomicLong(1L)
    private val wakeLocks = ConcurrentHashMap<Long, PowerManager.WakeLock>()

    fun close() {
        for (wl in wakeLocks.values) {
            runCatching { if (wl.isHeld) wl.release() }
        }
        wakeLocks.clear()
    }

    fun batteryChanged(intent: Intent? = null) {
        hub.publish { PowerIdl.MonitorReply(PowerIdl.Event(battery = svc.battery(intent))) }
    }

    override fun getBattery(params: PowerIdl.GetBatteryParams, call: CallContext): PowerIdl.GetBatteryReply =
        PowerIdl.GetBatteryReply(battery = svc.battery())

    override fun getPowerSave(params: PowerIdl.GetPowerSaveParams, call: CallContext): PowerIdl.GetPowerSaveReply {
        val pm = svc.getSystemService(PowerManager::class.java)
            ?: throw VarlinkError.unavailable("power")
        val enabled = runCatching { pm.isPowerSaveMode }.getOrDefault(false)
        return PowerIdl.GetPowerSaveReply(enabled = enabled)
    }

    override fun setPowerSave(params: PowerIdl.SetPowerSaveParams, call: CallContext): PowerIdl.SetPowerSaveReply {
        val pm = svc.getSystemService(PowerManager::class.java)
            ?: throw VarlinkError.unavailable("power")
        val ok = setPowerSaveMode(pm, params.enabled)
        if (!ok) throw VarlinkError.unavailable("power")
        requestedProfile = if (params.enabled) {
            PowerIdl.PowerProfile.POWER_SAVER
        } else if (requestedProfile == PowerIdl.PowerProfile.POWER_SAVER) {
            PowerIdl.PowerProfile.BALANCED
        } else {
            requestedProfile
        }
        return PowerIdl.SetPowerSaveReply()
    }

    override fun monitor(
        params: PowerIdl.MonitorParams,
        call: CallContext,
        emit: (PowerIdl.MonitorReply) -> Boolean,
    ) {
        hub.stream(
            initial = { PowerIdl.MonitorReply(PowerIdl.Event(battery = svc.battery())) },
            emit = emit,
        )
    }

    override fun getProfile(params: PowerIdl.GetProfileParams, call: CallContext): PowerIdl.GetProfileReply {
        val pm = svc.getSystemService(PowerManager::class.java)
        val profile = when {
            runCatching { pm?.isPowerSaveMode == true }.getOrDefault(false) -> PowerIdl.PowerProfile.POWER_SAVER
            requestedProfile == PowerIdl.PowerProfile.PERFORMANCE -> PowerIdl.PowerProfile.PERFORMANCE
            else -> PowerIdl.PowerProfile.BALANCED
        }
        return PowerIdl.GetProfileReply(profile = profile)
    }

    override fun setProfile(params: PowerIdl.SetProfileParams, call: CallContext): PowerIdl.SetProfileReply {
        val pm = svc.getSystemService(PowerManager::class.java)
            ?: throw VarlinkError.unavailable("power")
        when (params.profile) {
            PowerIdl.PowerProfile.POWER_SAVER -> {
                if (!setPowerSaveMode(pm, true)) throw VarlinkError.unavailable("power")
                setFixedPerformanceMode(pm, false)
            }
            PowerIdl.PowerProfile.BALANCED -> {
                if (runCatching { pm.isPowerSaveMode }.getOrDefault(false)) {
                    if (!setPowerSaveMode(pm, false)) throw VarlinkError.unavailable("power")
                }
                setFixedPerformanceMode(pm, false)
            }
            PowerIdl.PowerProfile.PERFORMANCE -> {
                if (runCatching { pm.isPowerSaveMode }.getOrDefault(false)) {
                    if (!setPowerSaveMode(pm, false)) throw VarlinkError.unavailable("power")
                }
                setFixedPerformanceMode(pm, true)
            }
        }
        requestedProfile = params.profile
        return PowerIdl.SetProfileReply()
    }

    override fun getThermalState(params: PowerIdl.GetThermalStateParams, call: CallContext): PowerIdl.GetThermalStateReply {
        val pm = svc.getSystemService(PowerManager::class.java)
        val rawStatus = runCatching { pm?.currentThermalStatus ?: PowerManager.THERMAL_STATUS_NONE }
            .getOrDefault(PowerManager.THERMAL_STATUS_NONE)
        val overall = mapThermalStatus(rawStatus)
        val zones = readThermalZones(overall)
        return PowerIdl.GetThermalStateReply(
            PowerIdl.ThermalState(
                status = overall,
                zones = zones,
            ),
        )
    }

    override fun inhibit(params: PowerIdl.InhibitParams, call: CallContext): PowerIdl.InhibitReply {
        val pm = svc.getSystemService(PowerManager::class.java)
            ?: throw VarlinkError.unavailable("power")
        val who = params.who.trim().ifEmpty { "session" }.take(48)
        val wl = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "andy:inhibit:$who").apply {
            setReferenceCounted(false)
        }
        try {
            wl.acquire()
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "wake lock")
        }
        val cookie = nextCookie.getAndIncrement()
        wakeLocks[cookie] = wl
        return PowerIdl.InhibitReply(cookie = cookie)
    }

    override fun uninhibit(params: PowerIdl.UninhibitParams, call: CallContext): PowerIdl.UninhibitReply {
        val wl = wakeLocks.remove(params.cookie)
            ?: throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "cookie"))
        runCatching { if (wl.isHeld) wl.release() }
        return PowerIdl.UninhibitReply()
    }

    override fun setChargingLimit(
        params: PowerIdl.SetChargingLimitParams,
        call: CallContext,
    ): PowerIdl.SetChargingLimitReply {
        val limit = params.limitPercent
        if (limit < 0L || limit > 100L) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "limitPercent"))
        }
        val nodeValue = if (limit == 0L) "100" else limit.toString()
        if (!writeFirstWritableNode(CHARGE_LIMIT_NODES, nodeValue)) {
            throw VarlinkError.unavailable("charging_limit")
        }
        runCatching {
            Settings.Global.putInt(svc.contentResolver, "charging_limit_percent", limit.toInt())
        }
        return PowerIdl.SetChargingLimitReply()
    }

    override fun setReverseWireless(
        params: PowerIdl.SetReverseWirelessParams,
        call: CallContext,
    ): PowerIdl.SetReverseWirelessReply {
        val nodeValue = if (params.enabled) "1" else "0"
        if (!writeFirstWritableNode(REVERSE_WIRELESS_NODES, nodeValue)) {
            throw VarlinkError.unavailable("reverse_wireless")
        }
        runCatching {
            Settings.Global.putInt(
                svc.contentResolver,
                "reverse_wireless_charging_enabled",
                if (params.enabled) 1 else 0,
            )
        }
        return PowerIdl.SetReverseWirelessReply()
    }

    override fun reboot(params: PowerIdl.RebootParams, call: CallContext): PowerIdl.RebootReply {
        val pm = svc.getSystemService(PowerManager::class.java)
            ?: throw VarlinkError.unavailable("power")
        try {
            pm.reboot(null)
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "reboot")
        } catch (e: Exception) {
            throw VarlinkError.unavailable("power")
        }
        return PowerIdl.RebootReply()
    }

    override fun powerOff(params: PowerIdl.PowerOffParams, call: CallContext): PowerIdl.PowerOffReply {
        val pm = svc.getSystemService(PowerManager::class.java)
            ?: throw VarlinkError.unavailable("power")
        try {
            pm.javaClass.getMethod(
                "shutdown",
                Boolean::class.javaPrimitiveType,
                String::class.java,
                Boolean::class.javaPrimitiveType,
            ).invoke(pm, false, "userrequested", false)
        } catch (e: InvocationTargetException) {
            val cause = e.targetException
            if (cause is SecurityException) {
                throw VarlinkError.permissionDenied(cause.message ?: "shutdown")
            }
            throw VarlinkError.unavailable("power")
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "shutdown")
        } catch (e: Exception) {
            throw VarlinkError.unavailable("power")
        }
        return PowerIdl.PowerOffReply()
    }

    private fun writeFirstWritableNode(paths: List<String>, value: String): Boolean {
        for (path in paths) {
            val file = File(path)
            if (!file.exists() || !file.canWrite()) continue
            val ok = runCatching {
                file.writeText(value)
                true
            }.getOrDefault(false)
            if (ok) return true
        }
        return false
    }

    private fun setPowerSaveMode(pm: PowerManager, enabled: Boolean): Boolean = runCatching {
        val m = pm.javaClass.getMethod("setPowerSaveModeEnabled", Boolean::class.javaPrimitiveType)
        (m.invoke(pm, enabled) as? Boolean) ?: true
    }.getOrDefault(false)

    private fun setFixedPerformanceMode(pm: PowerManager, enabled: Boolean) {
        runCatching {
            val field = pm.javaClass.getDeclaredField("mService").apply { isAccessible = true }
            val service = field.get(pm) ?: return
            // Power HAL Mode.FIXED_PERFORMANCE = 3
            service.javaClass.getMethod("setPowerMode", Int::class.javaPrimitiveType, Boolean::class.javaPrimitiveType)
                .invoke(service, 3, enabled)
        }
    }

    private fun mapThermalStatus(status: Int): PowerIdl.ThermalStatus = when (status) {
        PowerManager.THERMAL_STATUS_NONE -> PowerIdl.ThermalStatus.NONE
        PowerManager.THERMAL_STATUS_LIGHT -> PowerIdl.ThermalStatus.LIGHT
        PowerManager.THERMAL_STATUS_MODERATE -> PowerIdl.ThermalStatus.MODERATE
        PowerManager.THERMAL_STATUS_SEVERE -> PowerIdl.ThermalStatus.SEVERE
        PowerManager.THERMAL_STATUS_CRITICAL -> PowerIdl.ThermalStatus.CRITICAL
        PowerManager.THERMAL_STATUS_EMERGENCY -> PowerIdl.ThermalStatus.EMERGENCY
        PowerManager.THERMAL_STATUS_SHUTDOWN -> PowerIdl.ThermalStatus.SHUTDOWN
        else -> PowerIdl.ThermalStatus.NONE
    }

    private fun readThermalZones(defaultStatus: PowerIdl.ThermalStatus): List<PowerIdl.ThermalZone> {
        val root = File(THERMAL_SYSFS_DIR)
        val dirs = runCatching {
            root.listFiles { f -> f.isDirectory && f.name.startsWith("thermal_zone") }
        }.getOrNull() ?: return emptyList()

        return dirs.sortedBy { it.name.removePrefix("thermal_zone").toIntOrNull() ?: Int.MAX_VALUE }
            .mapNotNull { dir ->
                val rawTemp = runCatching { File(dir, "temp").readText().trim().toLongOrNull() }.getOrNull()
                    ?: return@mapNotNull null
                val tempC = if (abs(rawTemp) > 1000L) rawTemp / 1000.0 else rawTemp.toDouble()
                if (tempC < -50.0 || tempC > 200.0) return@mapNotNull null
                val name = runCatching { File(dir, "type").readText().trim() }.getOrNull()
                    ?.takeIf { it.isNotEmpty() } ?: dir.name
                PowerIdl.ThermalZone(
                    name = name,
                    kind = classifyZoneKind(name),
                    temperatureCelsius = tempC,
                    status = defaultStatus,
                )
            }
    }

    private fun classifyZoneKind(name: String): String {
        val lower = name.lowercase()
        return when {
            "cpu" in lower || "cpuss" in lower || "aoss" in lower -> "cpu"
            "gpu" in lower || "gpuss" in lower -> "gpu"
            "batt" in lower || "chg" in lower || "bms" in lower -> "battery"
            "skin" in lower || "quiet" in lower || "xo-therm" in lower || "therm" in lower -> "skin"
            "modem" in lower || "mdm" in lower || "pa" in lower -> "modem"
            "npu" in lower || "nsp" in lower -> "npu"
            else -> "other"
        }
    }
}
