// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.HapticsIdl
import org.andy.framework.varlink.HapticsService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class HapticsServiceImpl(private val svc: AndyFrameworkService) : HapticsService {
    override fun getCapabilities(
        params: HapticsIdl.GetCapabilitiesParams,
        call: CallContext,
    ): HapticsIdl.GetCapabilitiesReply {
        val v = vibrator()
        val hasVibrator = v?.hasVibrator() == true
        val hasAmplitude = v?.hasAmplitudeControl() == true
        val supported = if (!hasVibrator || v == null) {
            emptyList()
        } else {
            val all = HapticsIdl.Effect.entries
            val ids = IntArray(all.size) { effectId(all[it]) }
            val result = runCatching { v.areEffectsSupported(*ids) }.getOrNull()
            if (result != null && result.size == all.size) {
                all.filterIndexed { i, _ -> result[i] == Vibrator.VIBRATION_EFFECT_SUPPORT_YES }
            } else {
                listOf(
                    HapticsIdl.Effect.CLICK,
                    HapticsIdl.Effect.DOUBLE_CLICK,
                    HapticsIdl.Effect.TICK,
                    HapticsIdl.Effect.HEAVY_CLICK,
                )
            }
        }
        return HapticsIdl.GetCapabilitiesReply(
            HapticsIdl.Capabilities(
                hasVibrator = hasVibrator,
                hasAmplitudeControl = hasAmplitude,
                supportedEffects = supported,
            ),
        )
    }

    override fun vibrate(params: HapticsIdl.VibrateParams, call: CallContext): HapticsIdl.VibrateReply {
        val v = requireVibrator()
        val durationMs = params.durationMs.coerceAtLeast(1L)
        val amplitude = params.amplitude?.toInt()?.coerceIn(1, 255) ?: VibrationEffect.DEFAULT_AMPLITUDE
        v.vibrate(VibrationEffect.createOneShot(durationMs, amplitude))
        return HapticsIdl.VibrateReply()
    }

    override fun playEffect(params: HapticsIdl.PlayEffectParams, call: CallContext): HapticsIdl.PlayEffectReply {
        val v = requireVibrator()
        v.vibrate(VibrationEffect.createPredefined(effectId(params.effect)))
        return HapticsIdl.PlayEffectReply()
    }

    override fun playWaveform(
        params: HapticsIdl.PlayWaveformParams,
        call: CallContext,
    ): HapticsIdl.PlayWaveformReply {
        val v = requireVibrator()
        if (params.timingsMs.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "timingsMs"))
        }
        val timings = LongArray(params.timingsMs.size) { params.timingsMs[it].coerceAtLeast(0L) }
        val repeat = params.repeatIndex?.toInt() ?: -1
        if (repeat < -1 || repeat >= timings.size) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "repeatIndex"))
        }
        val amplitudes = params.amplitudes
        val effect = if (amplitudes != null) {
            if (amplitudes.size != timings.size) {
                throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "amplitudes"))
            }
            val amps = IntArray(amplitudes.size) { amplitudes[it].toInt().coerceIn(0, 255) }
            VibrationEffect.createWaveform(timings, amps, repeat)
        } else {
            VibrationEffect.createWaveform(timings, repeat)
        }
        v.vibrate(effect)
        return HapticsIdl.PlayWaveformReply()
    }

    override fun cancel(params: HapticsIdl.CancelParams, call: CallContext): HapticsIdl.CancelReply {
        vibrator()?.cancel()
        return HapticsIdl.CancelReply()
    }

    private fun vibrator(): Vibrator? =
        svc.getSystemService(VibratorManager::class.java)?.defaultVibrator

    private fun requireVibrator(): Vibrator {
        val v = vibrator()
        if (v == null || !v.hasVibrator()) throw VarlinkError.unavailable("haptics")
        return v
    }

    private fun effectId(effect: HapticsIdl.Effect): Int = when (effect) {
        HapticsIdl.Effect.CLICK -> VibrationEffect.EFFECT_CLICK
        HapticsIdl.Effect.DOUBLE_CLICK -> VibrationEffect.EFFECT_DOUBLE_CLICK
        HapticsIdl.Effect.TICK -> VibrationEffect.EFFECT_TICK
        HapticsIdl.Effect.HEAVY_CLICK -> VibrationEffect.EFFECT_HEAVY_CLICK
        HapticsIdl.Effect.THUD -> EFFECT_THUD
        HapticsIdl.Effect.POP -> EFFECT_POP
    }

    companion object {
        private const val EFFECT_THUD = 3
        private const val EFFECT_POP = 4
    }
}
