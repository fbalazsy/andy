// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.res.Resources
import android.hardware.display.DisplayManager
import android.os.PowerManager
import android.os.SystemClock
import android.provider.Settings
import android.util.DisplayMetrics
import android.view.Display
import android.view.RoundedCorner
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.brightness
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.DisplayIdl
import org.andy.framework.varlink.DisplayService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class DisplayServiceImpl(private val svc: AndyFrameworkService) : DisplayService {
    val hub = EventHub<DisplayIdl.MonitorReply>()

    fun brightnessChanged() {
        hub.publish { DisplayIdl.MonitorReply(DisplayIdl.Event(brightness = svc.brightness())) }
    }

    fun orientationChanged() {
        val ori = parseOrientation(svc.orientationBridge?.orientation)
        hub.publish { DisplayIdl.MonitorReply(DisplayIdl.Event(orientation = ori)) }
    }

    fun appOrientationChanged(pkg: String, hint: String) {
        val ori = mapAppHintToOrientation(hint)
        hub.publish {
            DisplayIdl.MonitorReply(
                DisplayIdl.Event(
                    appOrientation = DisplayIdl.AppOrientation(appId = pkg, orientation = ori),
                ),
            )
        }
    }

    override fun setBrightness(params: DisplayIdl.SetBrightnessParams, call: CallContext): DisplayIdl.SetBrightnessReply {
        val percent = params.percent.coerceIn(0L, 100L).toInt()
        val raw = ((percent * 255) + 50) / 100
        Settings.System.putInt(
            svc.contentResolver,
            Settings.System.SCREEN_BRIGHTNESS_MODE,
            Settings.System.SCREEN_BRIGHTNESS_MODE_MANUAL,
        )
        Settings.System.putInt(svc.contentResolver, Settings.System.SCREEN_BRIGHTNESS, raw)
        val b = DisplayIdl.Brightness(percent = percent.toLong(), current = raw.toLong(), max = 255L)
        hub.publish { DisplayIdl.MonitorReply(DisplayIdl.Event(brightness = b)) }
        return DisplayIdl.SetBrightnessReply(b)
    }

    override fun setTransform(params: DisplayIdl.SetTransformParams, call: CallContext): DisplayIdl.SetTransformReply {
        val tr = when (params.transform) {
            DisplayIdl.Transform.NORMAL -> 0
            DisplayIdl.Transform.ROTATE_90 -> 1
            DisplayIdl.Transform.ROTATE_180 -> 2
            DisplayIdl.Transform.ROTATE_270 -> 3
        }
        svc.setSurfaceTransform(tr)
        return DisplayIdl.SetTransformReply()
    }

    override fun monitor(params: DisplayIdl.MonitorParams, call: CallContext, emit: (DisplayIdl.MonitorReply) -> Boolean) {
        hub.stream(
            initial = {
                DisplayIdl.MonitorReply(
                    DisplayIdl.Event(
                        brightness = svc.brightness(),
                        orientation = parseOrientation(svc.orientationBridge?.orientation),
                    ),
                )
            },
            emit = emit,
        )
    }

    override fun getInfo(params: DisplayIdl.GetInfoParams, call: CallContext): DisplayIdl.GetInfoReply {
        val dm = svc.getSystemService(DisplayManager::class.java)
            ?: throw VarlinkError.unavailable("display")
        val displays = dm.displays.map { d ->
            val mode = d.mode
            val widthPx = (mode?.physicalWidth ?: svc.resources.displayMetrics.widthPixels).toLong()
            val heightPx = (mode?.physicalHeight ?: svc.resources.displayMetrics.heightPixels).toLong()
            val metrics = DisplayMetrics()
            @Suppress("DEPRECATION")
            runCatching { d.getRealMetrics(metrics) }
            val dpi = (if (metrics.densityDpi > 0) metrics.densityDpi else svc.resources.displayMetrics.densityDpi).toLong()
            val refreshRatesHz = runCatching {
                d.supportedModes
                    .filter { it.physicalWidth.toLong() == widthPx && it.physicalHeight.toLong() == heightPx }
                    .map { it.refreshRate.toDouble() }
                    .distinct()
                    .sorted()
            }.getOrDefault(emptyList()).ifEmpty { listOf((mode?.refreshRate ?: 60f).toDouble()) }
            val hdrSupported = runCatching {
                @Suppress("DEPRECATION")
                d.hdrCapabilities?.supportedHdrTypes?.isNotEmpty() == true
            }.getOrDefault(false)
            val wideColorGamut = runCatching { d.isWideColorGamut }.getOrDefault(false)
            val cutoutRects = runCatching {
                d.cutout?.boundingRects?.map { r ->
                    DisplayIdl.Rect(
                        left = r.left.toLong(),
                        top = r.top.toLong(),
                        right = r.right.toLong(),
                        bottom = r.bottom.toLong(),
                    )
                }.orEmpty()
            }.getOrDefault(emptyList())
            val type = runCatching { d.javaClass.getMethod("getType").invoke(d) as? Int }.getOrNull()
            val kind = when (type) {
                1 -> DisplayIdl.DisplayKind.INTERNAL
                2 -> DisplayIdl.DisplayKind.EXTERNAL
                3 -> DisplayIdl.DisplayKind.WIFI
                5 -> DisplayIdl.DisplayKind.VIRTUAL
                else -> if (d.displayId == Display.DEFAULT_DISPLAY) DisplayIdl.DisplayKind.INTERNAL else DisplayIdl.DisplayKind.EXTERNAL
            }
            var cornerTl = runCatching { d.getRoundedCorner(RoundedCorner.POSITION_TOP_LEFT)?.radius ?: 0 }.getOrDefault(0)
            var cornerTr = runCatching { d.getRoundedCorner(RoundedCorner.POSITION_TOP_RIGHT)?.radius ?: 0 }.getOrDefault(0)
            var cornerBl = runCatching { d.getRoundedCorner(RoundedCorner.POSITION_BOTTOM_LEFT)?.radius ?: 0 }.getOrDefault(0)
            var cornerBr = runCatching { d.getRoundedCorner(RoundedCorner.POSITION_BOTTOM_RIGHT)?.radius ?: 0 }.getOrDefault(0)
            if (kind == DisplayIdl.DisplayKind.INTERNAL && cornerTl == 0 && cornerTr == 0 && cornerBl == 0 && cornerBr == 0) {
                val res = Resources.getSystem()
                val baseR = readSystemDimenPx(res, "rounded_corner_radius")
                val topR = readSystemDimenPx(res, "rounded_corner_radius_top").takeIf { it > 0 } ?: baseR
                val botR = readSystemDimenPx(res, "rounded_corner_radius_bottom").takeIf { it > 0 } ?: baseR
                cornerTl = topR
                cornerTr = topR
                cornerBl = botR
                cornerBr = botR
            }
            val roundedCornerRadiusPx = maxOf(cornerTl, cornerTr, cornerBl, cornerBr).toLong()
            val powerState = when (d.state) {
                Display.STATE_ON, Display.STATE_ON_SUSPEND -> DisplayIdl.PowerState.ON
                Display.STATE_DOZE, Display.STATE_DOZE_SUSPEND -> DisplayIdl.PowerState.DOZE
                else -> DisplayIdl.PowerState.OFF
            }
            DisplayIdl.DisplayInfo(
                id = d.displayId.toLong(),
                kind = kind,
                widthPx = widthPx,
                heightPx = heightPx,
                dpi = dpi,
                refreshRatesHz = refreshRatesHz,
                hdrSupported = hdrSupported,
                wideColorGamut = wideColorGamut,
                cutoutRects = cutoutRects,
                roundedCornerRadiusPx = roundedCornerRadiusPx,
                roundedCornerTopLeftPx = cornerTl.toLong(),
                roundedCornerTopRightPx = cornerTr.toLong(),
                roundedCornerBottomLeftPx = cornerBl.toLong(),
                roundedCornerBottomRightPx = cornerBr.toLong(),
                powerState = powerState,
            )
        }
        return DisplayIdl.GetInfoReply(displays)
    }

    override fun setRefreshRate(params: DisplayIdl.SetRefreshRateParams, call: CallContext): DisplayIdl.SetRefreshRateReply {
        if (params.minHz < 0.0) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "minHz"))
        }
        if (params.peakHz < 0.0 || (params.peakHz > 0.0 && params.minHz > params.peakHz)) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "peakHz"))
        }
        Settings.System.putFloat(svc.contentResolver, "min_refresh_rate", params.minHz.toFloat())
        Settings.System.putFloat(svc.contentResolver, "peak_refresh_rate", params.peakHz.toFloat())
        return DisplayIdl.SetRefreshRateReply()
    }

    override fun setColorMode(params: DisplayIdl.SetColorModeParams, call: CallContext): DisplayIdl.SetColorModeReply {
        val modeInt = when (params.mode) {
            DisplayIdl.ColorMode.NATURAL -> 0
            DisplayIdl.ColorMode.BOOSTED -> 1
            DisplayIdl.ColorMode.SATURATED -> 2
            DisplayIdl.ColorMode.AUTOMATIC -> 3
        }
        val (cls, cdm) = colorDisplayManager() ?: throw VarlinkError.unavailable("color_display")
        runCatching {
            cls.getMethod("setColorMode", Int::class.javaPrimitiveType).invoke(cdm, modeInt)
        }.getOrElse { e ->
            throw VarlinkError.unavailable(e.message ?: "color_display")
        }
        return DisplayIdl.SetColorModeReply()
    }

    override fun setNightLight(params: DisplayIdl.SetNightLightParams, call: CallContext): DisplayIdl.SetNightLightReply {
        val pair = colorDisplayManager()
        if (pair != null) {
            val (cls, cdm) = pair
            runCatching {
                cls.getMethod("setNightDisplayActivated", Boolean::class.javaPrimitiveType)
                    .invoke(cdm, params.enabled)
                params.colorTemperatureK?.let { temp ->
                    val minK = runCatching {
                        cls.getMethod("getMinimumNightDisplayColorTemperature").invoke(cdm) as? Int
                    }.getOrNull() ?: 1000
                    val maxK = runCatching {
                        cls.getMethod("getMaximumNightDisplayColorTemperature").invoke(cdm) as? Int
                    }.getOrNull() ?: 10000
                    cls.getMethod("setNightDisplayColorTemperature", Int::class.javaPrimitiveType)
                        .invoke(cdm, temp.toInt().coerceIn(minK, maxK))
                }
            }.getOrElse { e ->
                throw VarlinkError.unavailable(e.message ?: "night_light")
            }
        } else {
            Settings.Secure.putInt(svc.contentResolver, "night_display_activated", if (params.enabled) 1 else 0)
            params.colorTemperatureK?.let { temp ->
                Settings.Secure.putInt(svc.contentResolver, "night_display_color_temperature", temp.toInt())
            }
        }
        return DisplayIdl.SetNightLightReply()
    }

    override fun setExtraDim(params: DisplayIdl.SetExtraDimParams, call: CallContext): DisplayIdl.SetExtraDimReply {
        val pair = colorDisplayManager()
        if (pair != null) {
            val (cls, cdm) = pair
            runCatching {
                cls.getMethod("setReduceBrightColorsActivated", Boolean::class.javaPrimitiveType)
                    .invoke(cdm, params.enabled)
                params.intensityPercent?.let { pct ->
                    cls.getMethod("setReduceBrightColorsStrength", Int::class.javaPrimitiveType)
                        .invoke(cdm, pct.toInt().coerceIn(0, 100))
                }
            }.getOrElse { e ->
                throw VarlinkError.unavailable(e.message ?: "extra_dim")
            }
        } else {
            Settings.Secure.putInt(svc.contentResolver, "reduce_bright_colors_activated", if (params.enabled) 1 else 0)
            params.intensityPercent?.let { pct ->
                Settings.Secure.putInt(svc.contentResolver, "reduce_bright_colors_level", pct.toInt().coerceIn(0, 100))
            }
        }
        return DisplayIdl.SetExtraDimReply()
    }

    override fun setAutoBrightness(params: DisplayIdl.SetAutoBrightnessParams, call: CallContext): DisplayIdl.SetAutoBrightnessReply {
        val mode = if (params.enabled) {
            Settings.System.SCREEN_BRIGHTNESS_MODE_AUTOMATIC
        } else {
            Settings.System.SCREEN_BRIGHTNESS_MODE_MANUAL
        }
        Settings.System.putInt(svc.contentResolver, Settings.System.SCREEN_BRIGHTNESS_MODE, mode)
        return DisplayIdl.SetAutoBrightnessReply()
    }

    override fun setPowerState(params: DisplayIdl.SetPowerStateParams, call: CallContext): DisplayIdl.SetPowerStateReply {
        val pm = svc.getSystemService(PowerManager::class.java)
            ?: throw VarlinkError.unavailable("power")
        val now = SystemClock.uptimeMillis()
        runCatching {
            when (params.state) {
                DisplayIdl.PowerState.ON -> {
                    runCatching {
                        pm.javaClass.getMethod(
                            "wakeUp",
                            Long::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                            String::class.java,
                        ).invoke(pm, now, 2 /* WAKE_REASON_APPLICATION */, "org.andy.Display")
                    }.recoverCatching {
                        pm.javaClass.getMethod("wakeUp", Long::class.javaPrimitiveType, String::class.java)
                            .invoke(pm, now, "org.andy.Display")
                    }.recoverCatching {
                        pm.javaClass.getMethod("wakeUp", Long::class.javaPrimitiveType).invoke(pm, now)
                    }.getOrThrow()
                }
                DisplayIdl.PowerState.DOZE -> {
                    runCatching {
                        pm.javaClass.getMethod("nap", Long::class.javaPrimitiveType).invoke(pm, now)
                    }.recoverCatching {
                        pm.javaClass.getMethod("goToSleep", Long::class.javaPrimitiveType).invoke(pm, now)
                    }.getOrThrow()
                }
                DisplayIdl.PowerState.OFF -> {
                    runCatching {
                        pm.javaClass.getMethod(
                            "goToSleep",
                            Long::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                            Int::class.javaPrimitiveType,
                        ).invoke(pm, now, 0 /* GO_TO_SLEEP_REASON_APPLICATION */, 0)
                    }.recoverCatching {
                        pm.javaClass.getMethod("goToSleep", Long::class.javaPrimitiveType).invoke(pm, now)
                    }.getOrThrow()
                }
            }
        }.getOrElse { e ->
            throw VarlinkError.unavailable(e.message ?: "power")
        }
        return DisplayIdl.SetPowerStateReply()
    }

    private fun readSystemDimenPx(res: Resources, name: String): Int = runCatching {
        val id = res.getIdentifier(name, "dimen", "android")
        if (id != 0) res.getDimensionPixelSize(id).coerceAtLeast(0) else 0
    }.getOrDefault(0)

    private fun colorDisplayManager(): Pair<Class<*>, Any>? = runCatching {
        val cls = Class.forName("android.hardware.display.ColorDisplayManager")
        val inst = svc.getSystemService(cls) ?: return null
        cls to inst
    }.getOrNull()

    private fun parseOrientation(raw: String?): DisplayIdl.Orientation = when (raw?.replace('-', '_')) {
        "normal" -> DisplayIdl.Orientation.NORMAL
        "bottom_up" -> DisplayIdl.Orientation.BOTTOM_UP
        "left_up" -> DisplayIdl.Orientation.LEFT_UP
        "right_up" -> DisplayIdl.Orientation.RIGHT_UP
        else -> DisplayIdl.Orientation.UNDEFINED
    }

    private fun mapAppHintToOrientation(hint: String): DisplayIdl.Orientation = when (hint) {
        "portrait", "sensor_portrait" -> DisplayIdl.Orientation.NORMAL
        "reverse_portrait" -> DisplayIdl.Orientation.BOTTOM_UP
        "landscape", "sensor_landscape" -> DisplayIdl.Orientation.RIGHT_UP
        "reverse_landscape" -> DisplayIdl.Orientation.LEFT_UP
        else -> DisplayIdl.Orientation.UNDEFINED
    }
}
