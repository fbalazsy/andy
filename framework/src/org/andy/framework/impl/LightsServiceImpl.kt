// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.hardware.lights.Light
import android.hardware.lights.LightState
import android.hardware.lights.LightsManager
import android.hardware.lights.LightsRequest
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.LightsIdl
import org.andy.framework.varlink.LightsService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

/** Implements `org.andy.Lights` on top of Android's [LightsManager]. */
class LightsServiceImpl(private val svc: AndyFrameworkService) : LightsService {

    private val sessionLock = Any()
    private var session: LightsManager.LightsSession? = null
    private val activeStates = LinkedHashMap<Int, LightState>()

    override fun listLights(params: LightsIdl.ListLightsParams, call: CallContext): LightsIdl.ListLightsReply {
        val lm = svc.getSystemService(LightsManager::class.java)
            ?: return LightsIdl.ListLightsReply(emptyList())
        val lights = runCatching { lm.lights }.getOrDefault(emptyList())
        return LightsIdl.ListLightsReply(lights = lights.map(::toIdlLight))
    }

    override fun setLight(params: LightsIdl.SetLightParams, call: CallContext): LightsIdl.SetLightReply {
        val lm = requireLightsManager()
        val lights = runCatching { lm.lights }.getOrDefault(emptyList())
        val target = lights.firstOrNull { it.id.toLong() == params.id }
            ?: throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "id"))

        val color = encodeColor(params.colorRgb, params.brightness)
        val state = LightState.Builder().setColor(color).build()

        applyStates(lm, lights, mapOf(target.id to state))
        return LightsIdl.SetLightReply()
    }

    override fun setZones(params: LightsIdl.SetZonesParams, call: CallContext): LightsIdl.SetZonesReply {
        val lm = requireLightsManager()
        val lights = runCatching { lm.lights }.getOrDefault(emptyList())
        val target = lights.firstOrNull { it.id.toLong() == params.id }
            ?: throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "id"))
        if (params.zones.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "zones"))
        }

        val updates = LinkedHashMap<Int, LightState>()
        if (params.zones.size == 1) {
            val level = params.zones[0].toInt().coerceIn(0, 255)
            updates[target.id] = LightState.Builder().setColor(brightnessToColor(level)).build()
        } else {
            val sameType = lights.filter { it.type == target.type }.sortedBy { it.id }
            val startIdx = sameType.indexOfFirst { it.id == target.id }.coerceAtLeast(0)
            if (sameType.size - startIdx >= params.zones.size) {
                for (i in params.zones.indices) {
                    val level = params.zones[i].toInt().coerceIn(0, 255)
                    val zoneLight = sameType[startIdx + i]
                    updates[zoneLight.id] = LightState.Builder().setColor(brightnessToColor(level)).build()
                }
            } else {
                val avg = params.zones.map { it.toInt().coerceIn(0, 255) }.average().toInt().coerceIn(0, 255)
                updates[target.id] = LightState.Builder().setColor(brightnessToColor(avg)).build()
            }
        }

        applyStates(lm, lights, updates)
        return LightsIdl.SetZonesReply()
    }

    private fun applyStates(lm: LightsManager, lights: List<Light>, updates: Map<Int, LightState>) {
        synchronized(sessionLock) {
            activeStates.putAll(updates)
            val s = session ?: runCatching { lm.openSession() }.getOrElse {
                throw VarlinkError.unavailable("lights")
            }.also { session = it }

            val byId = lights.associateBy { it.id }
            val req = LightsRequest.Builder()
            for ((lightId, state) in activeStates) {
                val light = byId[lightId] ?: continue
                req.addLight(light, state)
            }
            runCatching { s.requestLights(req.build()) }.onFailure {
                throw VarlinkError.unavailable("lights")
            }
        }
    }

    private fun requireLightsManager(): LightsManager =
        svc.getSystemService(LightsManager::class.java)
            ?: throw VarlinkError.unavailable("lights")

    private fun toIdlLight(light: Light): LightsIdl.Light = LightsIdl.Light(
        id = light.id.toLong(),
        name = light.name,
        kind = mapLightKind(light.type),
        brightnessControl = light.hasBrightnessControl(),
        rgbControl = light.hasRgbControl(),
        zoneCount = 1L,
    )

    private fun mapLightKind(type: Int): LightsIdl.LightKind = when (type) {
        LIGHT_TYPE_NOTIFICATIONS -> LightsIdl.LightKind.NOTIFICATION
        LIGHT_TYPE_BATTERY -> LightsIdl.LightKind.BATTERY
        LIGHT_TYPE_ATTENTION -> LightsIdl.LightKind.ATTENTION
        LIGHT_TYPE_KEYBOARD,
        Light.LIGHT_TYPE_INPUT,
        LIGHT_TYPE_KEYBOARD_BACKLIGHT -> LightsIdl.LightKind.KEYBOARD
        else -> LightsIdl.LightKind.ACCENT
    }

    private fun encodeColor(colorRgb: Long?, brightness: Long?): Int {
        if (colorRgb == null && brightness == null) return 0
        if (colorRgb == null) {
            return brightnessToColor(brightness!!.toInt().coerceIn(0, 255))
        }
        val rgb = colorRgb.toInt() and 0x00FFFFFF
        val alpha = brightness?.toInt()?.coerceIn(0, 255) ?: if (rgb == 0) 0 else 0xFF
        return (alpha shl 24) or rgb
    }

    private fun brightnessToColor(level: Int): Int {
        val v = level.coerceIn(0, 255)
        if (v == 0) return 0
        return (0xFF shl 24) or (v shl 16) or (v shl 8) or v
    }

    companion object {
        private const val LIGHT_TYPE_KEYBOARD = 1
        private const val LIGHT_TYPE_BATTERY = 3
        private const val LIGHT_TYPE_NOTIFICATIONS = 4
        private const val LIGHT_TYPE_ATTENTION = 5
        private const val LIGHT_TYPE_KEYBOARD_BACKLIGHT = 10003
    }
}
