// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.app.NotificationManager
import android.media.AudioAttributes
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.media.Ringtone
import android.media.RingtoneManager
import android.media.ToneGenerator
import android.os.VibrationAttributes
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.provider.Settings
import android.telecom.TelecomManager
import android.util.Log
import android.view.KeyEvent
import java.util.concurrent.atomic.AtomicBoolean
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.AndyInCallService
import org.andy.framework.service.ringer
import org.andy.framework.varlink.AudioIdl
import org.andy.framework.varlink.AudioService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.VarlinkError

class AudioServiceImpl(private val svc: AndyFrameworkService) : AudioService {
    val hub = EventHub<AudioIdl.MonitorReply>()

    private val focusLock = Any()
    private var heldFocusRequest: AudioFocusRequest? = null

    private val ringLock = Any()
    private val ringingActive = AtomicBoolean(false)
    private var activeRingtone: Ringtone? = null
    private var fallbackTone: ToneGenerator? = null
    private var ringVibrating: Boolean = false

    fun changed() = hub.publish { AudioIdl.MonitorReply(currentEvent()) }

    override fun getVolume(params: AudioIdl.GetVolumeParams, call: CallContext): AudioIdl.GetVolumeReply {
        val am = audioManager()
        val stream = resolveStream(am, params.stream)
        val pct = streamVolumePercent(am, stream)
        val muted = pct == 0 || am.isStreamMute(stream)
        return AudioIdl.GetVolumeReply(percent = pct.toLong(), muted = muted)
    }

    override fun setVolume(params: AudioIdl.SetVolumeParams, call: CallContext): AudioIdl.SetVolumeReply {
        val am = audioManager()
        val stream = resolveStream(am, params.stream)
        val autoStream = params.stream == null

        when {
            params.percent != null -> {
                if (autoStream && params.percent > 0 && am.ringerMode != AudioManager.RINGER_MODE_NORMAL) {
                    applyRingerMode(am, AudioManager.RINGER_MODE_NORMAL)
                }
                setStreamPercent(am, stream, params.percent.toInt())
            }
            params.step != null -> when (params.step) {
                AudioIdl.SetVolumeParamsStep.RAISE -> {
                    if (stream == AudioManager.STREAM_RING ||
                        (autoStream && am.ringerMode != AudioManager.RINGER_MODE_NORMAL)
                    ) {
                        applyRingerMode(am, AudioManager.RINGER_MODE_NORMAL)
                    }
                    if (am.isStreamMute(stream)) {
                        runCatching { am.adjustStreamVolume(stream, AudioManager.ADJUST_UNMUTE, 0) }
                    }
                    am.adjustStreamVolume(stream, AudioManager.ADJUST_RAISE, 0)
                }
                AudioIdl.SetVolumeParamsStep.LOWER -> {
                    if ((am.mode == AudioManager.MODE_RINGTONE || ringingActive.get()) && autoStream) {
                        setRingingInternal(false)
                        runCatching { svc.getSystemService(TelecomManager::class.java)?.silenceRinger() }
                    }
                    am.adjustStreamVolume(stream, AudioManager.ADJUST_LOWER, 0)
                }
                AudioIdl.SetVolumeParamsStep.TOGGLE_MUTE -> {
                    if ((am.mode == AudioManager.MODE_RINGTONE || ringingActive.get()) && autoStream) {
                        setRingingInternal(false)
                        runCatching { svc.getSystemService(TelecomManager::class.java)?.silenceRinger() }
                    }
                    if (stream == AudioManager.STREAM_RING) {
                        val next = if (am.ringerMode == AudioManager.RINGER_MODE_NORMAL) {
                            AudioManager.RINGER_MODE_SILENT
                        } else {
                            AudioManager.RINGER_MODE_NORMAL
                        }
                        applyRingerMode(am, next)
                    } else {
                        am.adjustStreamVolume(stream, AudioManager.ADJUST_TOGGLE_MUTE, 0)
                    }
                }
                AudioIdl.SetVolumeParamsStep.MUTE -> {
                    if ((am.mode == AudioManager.MODE_RINGTONE || ringingActive.get()) && autoStream) {
                        setRingingInternal(false)
                        runCatching { svc.getSystemService(TelecomManager::class.java)?.silenceRinger() }
                    }
                    if (stream == AudioManager.STREAM_RING) {
                        applyRingerMode(am, AudioManager.RINGER_MODE_SILENT)
                    } else {
                        am.adjustStreamVolume(stream, AudioManager.ADJUST_MUTE, 0)
                    }
                }
                AudioIdl.SetVolumeParamsStep.UNMUTE -> {
                    if (stream == AudioManager.STREAM_RING ||
                        (autoStream && am.ringerMode != AudioManager.RINGER_MODE_NORMAL)
                    ) {
                        applyRingerMode(am, AudioManager.RINGER_MODE_NORMAL)
                    } else {
                        am.adjustStreamVolume(stream, AudioManager.ADJUST_UNMUTE, 0)
                    }
                }
            }
        }

        val pct = streamVolumePercent(am, stream)
        // Mirror single-bar desktop volume adjustments onto STREAM_RING while in normal ringer mode
        // so raising volume from the session volume key/slider also controls loudspeaker ringtone level.
        if (autoStream &&
            stream == AudioManager.STREAM_MUSIC &&
            !ringingActive.get() &&
            am.mode == AudioManager.MODE_NORMAL &&
            am.ringerMode == AudioManager.RINGER_MODE_NORMAL &&
            pct > 0
        ) {
            syncRingStreamVolume(am, pct)
        }

        changed()
        val muted = pct == 0 || am.isStreamMute(stream)
        return AudioIdl.SetVolumeReply(percent = pct.toLong(), muted = muted)
    }

    override fun getRinger(params: AudioIdl.GetRingerParams, call: CallContext): AudioIdl.GetRingerReply =
        AudioIdl.GetRingerReply(svc.ringer())

    override fun setRinger(params: AudioIdl.SetRingerParams, call: CallContext): AudioIdl.SetRingerReply {
        val am = audioManager()
        val targetMode: Int? = when (params.mode) {
            AudioIdl.RingerMode.NORMAL -> AudioManager.RINGER_MODE_NORMAL
            AudioIdl.RingerMode.VIBRATE -> AudioManager.RINGER_MODE_VIBRATE
            AudioIdl.RingerMode.SILENT -> AudioManager.RINGER_MODE_SILENT
            null -> params.doNotDisturb?.let { dnd ->
                if (dnd) AudioManager.RINGER_MODE_SILENT else AudioManager.RINGER_MODE_NORMAL
            }
        }
        if (targetMode != null) {
            applyRingerMode(am, targetMode)
        }
        params.vibrateOnRing?.let { setVibrationPreference("ring", it) }
        params.haptics?.let { setVibrationPreference("haptics", it) }
        params.doNotDisturb?.let { dndWant ->
            runCatching {
                val nm = svc.getSystemService(NotificationManager::class.java)
                if (nm != null && nm.isNotificationPolicyAccessGranted) {
                    nm.setInterruptionFilter(
                        if (dndWant) NotificationManager.INTERRUPTION_FILTER_PRIORITY
                        else NotificationManager.INTERRUPTION_FILTER_ALL,
                    )
                }
            }
        }
        changed()
        return AudioIdl.SetRingerReply()
    }

    override fun sendMediaKey(params: AudioIdl.SendMediaKeyParams, call: CallContext): AudioIdl.SendMediaKeyReply {
        val am = audioManager()
        val keyCode = when (params.key) {
            AudioIdl.MediaKey.PLAY -> KeyEvent.KEYCODE_MEDIA_PLAY
            AudioIdl.MediaKey.PAUSE -> KeyEvent.KEYCODE_MEDIA_PAUSE
            AudioIdl.MediaKey.TOGGLE -> KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE
            AudioIdl.MediaKey.NEXT -> KeyEvent.KEYCODE_MEDIA_NEXT
            AudioIdl.MediaKey.PREVIOUS -> KeyEvent.KEYCODE_MEDIA_PREVIOUS
        }
        am.dispatchMediaKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, keyCode))
        am.dispatchMediaKeyEvent(KeyEvent(KeyEvent.ACTION_UP, keyCode))
        return AudioIdl.SendMediaKeyReply()
    }

    override fun listDevices(params: AudioIdl.ListDevicesParams, call: CallContext): AudioIdl.ListDevicesReply {
        val am = audioManager()
        val commDevId = runCatching { am.communicationDevice?.id }.getOrNull()
        val activeRoute = activeOutputRoute(am)
        val devices = am.getDevices(AudioManager.GET_DEVICES_ALL).mapNotNull { info ->
            val route = mapDeviceTypeToRoute(info.type) ?: return@mapNotNull null
            AudioIdl.AudioDevice(
                id = info.id.toLong(),
                name = info.productName?.toString()?.ifBlank { null } ?: route.wire,
                route = route,
                isSource = info.isSource,
                isSink = info.isSink,
                active = (commDevId != null && info.id == commDevId) || (info.isSink && route == activeRoute),
            )
        }
        return AudioIdl.ListDevicesReply(devices = devices)
    }

    override fun setOutputRoute(params: AudioIdl.SetOutputRouteParams, call: CallContext): AudioIdl.SetOutputRouteReply {
        val am = audioManager()
        val target = am.availableCommunicationDevices.firstOrNull {
            mapDeviceTypeToRoute(it.type) == params.route
        }
        if (target != null) {
            if (!am.setCommunicationDevice(target)) {
                throw VarlinkError.unavailable("audio:${params.route.wire}")
            }
        } else if (params.route == AudioIdl.OutputRoute.EARPIECE || params.route == AudioIdl.OutputRoute.SPEAKER) {
            am.clearCommunicationDevice()
        } else {
            throw VarlinkError.unavailable("audio:${params.route.wire}")
        }
        changed()
        return AudioIdl.SetOutputRouteReply()
    }

    override fun setMicMuted(params: AudioIdl.SetMicMutedParams, call: CallContext): AudioIdl.SetMicMutedReply {
        val am = audioManager()
        am.isMicrophoneMute = params.muted
        changed()
        return AudioIdl.SetMicMutedReply()
    }

    override fun requestFocus(params: AudioIdl.RequestFocusParams, call: CallContext): AudioIdl.RequestFocusReply {
        val am = audioManager()
        val (usage, contentType) = when (params.usage) {
            AudioIdl.Stream.MUSIC -> AudioAttributes.USAGE_MEDIA to AudioAttributes.CONTENT_TYPE_MUSIC
            AudioIdl.Stream.RING -> AudioAttributes.USAGE_NOTIFICATION_RINGTONE to AudioAttributes.CONTENT_TYPE_SONIFICATION
            AudioIdl.Stream.VOICE_CALL -> AudioAttributes.USAGE_VOICE_COMMUNICATION to AudioAttributes.CONTENT_TYPE_SPEECH
            AudioIdl.Stream.NOTIFICATION -> AudioAttributes.USAGE_NOTIFICATION to AudioAttributes.CONTENT_TYPE_SONIFICATION
            AudioIdl.Stream.ALARM -> AudioAttributes.USAGE_ALARM to AudioAttributes.CONTENT_TYPE_SONIFICATION
        }
        val attrs = AudioAttributes.Builder()
            .setUsage(usage)
            .setContentType(contentType)
            .build()
        val gain = if (params.duckable) {
            AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_MAY_DUCK
        } else {
            AudioManager.AUDIOFOCUS_GAIN
        }
        val req = AudioFocusRequest.Builder(gain)
            .setAudioAttributes(attrs)
            .setWillPauseWhenDucked(false)
            .setOnAudioFocusChangeListener { }
            .build()
        val granted = synchronized(focusLock) {
            heldFocusRequest?.let { prev -> runCatching { am.abandonAudioFocusRequest(prev) } }
            heldFocusRequest = null
            val rc = am.requestAudioFocus(req)
            if (rc == AudioManager.AUDIOFOCUS_REQUEST_GRANTED) {
                heldFocusRequest = req
                true
            } else {
                false
            }
        }
        return AudioIdl.RequestFocusReply(granted = granted)
    }

    override fun abandonFocus(params: AudioIdl.AbandonFocusParams, call: CallContext): AudioIdl.AbandonFocusReply {
        val am = audioManager()
        synchronized(focusLock) {
            heldFocusRequest?.let { prev -> runCatching { am.abandonAudioFocusRequest(prev) } }
            heldFocusRequest = null
        }
        return AudioIdl.AbandonFocusReply()
    }

    override fun setRinging(params: AudioIdl.SetRingingParams, call: CallContext): AudioIdl.SetRingingReply =
        AudioIdl.SetRingingReply(playing = setRingingInternal(params.active))

    /**
     * Plays or stops the Android system ringtone on the loudspeaker (`USAGE_NOTIFICATION_RINGTONE`)
     * plus repeating ring vibration according to the current Android ringer mode.
     */
    internal fun setRingingInternal(active: Boolean): Boolean {
        synchronized(ringLock) {
            if (!active) {
                stopRingLocked()
                Log.i(AndyFrameworkService.TAG, "SetRinging(false)")
                return false
            }
            val am = svc.getSystemService(AudioManager::class.java) ?: return false
            val mode = am.ringerMode
            if (mode == AudioManager.RINGER_MODE_SILENT) {
                stopRingLocked()
                Log.i(AndyFrameworkService.TAG, "SetRinging(true) skipped: ringerMode=SILENT")
                return false
            }
            stopRingLocked()
            if (mode == AudioManager.RINGER_MODE_NORMAL) {
                // Ensure no stale earpiece communication device traps the ringtone away from the speaker.
                if (am.mode != AudioManager.MODE_IN_CALL && am.mode != AudioManager.MODE_IN_COMMUNICATION) {
                    runCatching { am.clearCommunicationDevice() }
                }
                if (am.isStreamMute(AudioManager.STREAM_RING)) {
                    runCatching { am.adjustStreamVolume(AudioManager.STREAM_RING, AudioManager.ADJUST_UNMUTE, 0) }
                }
                if (am.getStreamVolume(AudioManager.STREAM_RING) <= 0) {
                    val fallbackPct = streamVolumePercent(am, AudioManager.STREAM_MUSIC).takeIf { it > 0 } ?: 70
                    syncRingStreamVolume(am, fallbackPct)
                }
            }
            if (AndyInCallService.hasAnyRingingCall()) {
                // With IN_CALL_SERVICE_RINGING=false, Android Telecom delegates the configured system
                // ringtone and vibration to SystemUI's RingtonePlayer (which holds media.player access).
                // Avoid playing a duplicate local tone here.
                Log.i(
                    AndyFrameworkService.TAG,
                    "SetRinging(true): Telecom owns ringtone (mode=$mode, ringVol=${am.getStreamVolume(AudioManager.STREAM_RING)})",
                )
                return true
            }
            var started = false
            if (mode == AudioManager.RINGER_MODE_NORMAL) {
                val attrs = AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
                    .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
                    .build()
                val candidateUris = listOfNotNull(
                    runCatching { RingtoneManager.getActualDefaultRingtoneUri(svc, RingtoneManager.TYPE_RINGTONE) }.getOrNull(),
                    runCatching { RingtoneManager.getDefaultUri(RingtoneManager.TYPE_RINGTONE) }.getOrNull(),
                    Settings.System.DEFAULT_RINGTONE_URI,
                    runCatching { RingtoneManager.getDefaultUri(RingtoneManager.TYPE_NOTIFICATION) }.getOrNull(),
                ).distinct()
                for (uri in candidateUris) {
                    val rt = runCatching { RingtoneManager.getRingtone(svc, uri) }.getOrNull() ?: continue
                    val ok = runCatching {
                        rt.audioAttributes = attrs
                        rt.isLooping = true
                        rt.play()
                        true
                    }.onFailure {
                        Log.w(AndyFrameworkService.TAG, "Ringtone play failed for $uri: ${it.message}")
                    }.getOrDefault(false)
                    if (ok) {
                        activeRingtone = rt
                        started = true
                        break
                    }
                }
                if (!started) {
                    // Fallback synthetic ringtone when a minimal system image lacks ringtone assets.
                    runCatching {
                        val tg = ToneGenerator(AudioManager.STREAM_RING, 100)
                        if (tg.startTone(ToneGenerator.TONE_SUP_RINGTONE)) {
                            fallbackTone = tg
                            started = true
                        } else {
                            tg.release()
                        }
                    }.onFailure {
                        Log.w(AndyFrameworkService.TAG, "Fallback ring ToneGenerator failed: ${it.message}")
                    }
                }
            }
            if (mode == AudioManager.RINGER_MODE_VIBRATE ||
                (mode == AudioManager.RINGER_MODE_NORMAL && svc.ringer().vibrateOnRing)
            ) {
                val vib = ringVibrator()
                if (vib != null && vib.hasVibrator()) {
                    runCatching {
                        val effect = VibrationEffect.createWaveform(longArrayOf(0L, 800L, 1000L), 0)
                        val vAttrs = VibrationAttributes.Builder()
                            .setUsage(VibrationAttributes.USAGE_RINGTONE)
                            .build()
                        vib.vibrate(effect, vAttrs)
                        ringVibrating = true
                        started = true
                    }.onFailure {
                        Log.w(AndyFrameworkService.TAG, "Ring vibration failed: ${it.message}")
                    }
                }
            }
            ringingActive.set(started)
            return started
        }
    }

    private fun stopRingLocked() {
        activeRingtone?.let { rt -> runCatching { rt.stop() } }
        activeRingtone = null
        fallbackTone?.let { tg ->
            runCatching { tg.stopTone() }
            runCatching { tg.release() }
        }
        fallbackTone = null
        if (ringVibrating) {
            runCatching { ringVibrator()?.cancel() }
            ringVibrating = false
        }
        ringingActive.set(false)
    }

    private fun ringVibrator(): Vibrator? =
        svc.getSystemService(VibratorManager::class.java)?.defaultVibrator

    private fun syncRingStreamVolume(am: AudioManager, percent: Int) {
        val pct = percent.coerceIn(1, 100)
        val min = runCatching { am.getStreamMinVolume(AudioManager.STREAM_RING) }.getOrDefault(0).coerceAtLeast(0)
        val max = am.getStreamMaxVolume(AudioManager.STREAM_RING).coerceAtLeast(1)
        val span = (max - min).coerceAtLeast(1)
        val target = (min + ((pct * span + 50) / 100)).coerceIn(maxOf(min, 1), max)
        if (am.isStreamMute(AudioManager.STREAM_RING)) {
            runCatching { am.adjustStreamVolume(AudioManager.STREAM_RING, AudioManager.ADJUST_UNMUTE, 0) }
        }
        runCatching { am.setStreamVolume(AudioManager.STREAM_RING, target, 0) }
    }

    override fun monitor(
        params: AudioIdl.MonitorParams,
        call: CallContext,
        emit: (AudioIdl.MonitorReply) -> Boolean,
    ) {
        hub.stream(
            initial = { AudioIdl.MonitorReply(currentEvent()) },
            emit = emit,
        )
    }

    private fun audioManager(): AudioManager =
        svc.getSystemService(AudioManager::class.java) ?: throw VarlinkError.unavailable("audio")

    private fun currentEvent(): AudioIdl.AudioEvent {
        val am = svc.getSystemService(AudioManager::class.java)
        val r = svc.ringer()
        return AudioIdl.AudioEvent(
            ringer = r.mode,
            doNotDisturb = r.doNotDisturb,
            dndFilter = currentDndFilter(),
            micMuted = runCatching { am?.isMicrophoneMute == true }.getOrDefault(false),
            activeOutput = activeOutputRoute(am),
        )
    }

    private fun currentDndFilter(): AudioIdl.DndFilter {
        val filter = runCatching {
            svc.getSystemService(NotificationManager::class.java)?.currentInterruptionFilter
        }.getOrNull()
        return when (filter) {
            NotificationManager.INTERRUPTION_FILTER_PRIORITY -> AudioIdl.DndFilter.PRIORITY
            NotificationManager.INTERRUPTION_FILTER_ALARMS -> AudioIdl.DndFilter.ALARMS
            NotificationManager.INTERRUPTION_FILTER_NONE -> AudioIdl.DndFilter.NONE
            else -> AudioIdl.DndFilter.ALL
        }
    }

    private fun activeOutputRoute(am: AudioManager?): AudioIdl.OutputRoute {
        if (am == null) return AudioIdl.OutputRoute.SPEAKER
        runCatching { am.communicationDevice }
            .getOrNull()
            ?.let { mapDeviceTypeToRoute(it.type) }
            ?.let { return it }
        val outputs = runCatching { am.getDevices(AudioManager.GET_DEVICES_OUTPUTS) }
            .getOrDefault(emptyArray())
        val priority = listOf(
            AudioIdl.OutputRoute.BLUETOOTH_BLE,
            AudioIdl.OutputRoute.BLUETOOTH_A2DP,
            AudioIdl.OutputRoute.BLUETOOTH_SCO,
            AudioIdl.OutputRoute.HEARING_AID,
            AudioIdl.OutputRoute.USB,
            AudioIdl.OutputRoute.WIRED_HEADSET,
            AudioIdl.OutputRoute.HDMI,
            AudioIdl.OutputRoute.SPEAKER,
            AudioIdl.OutputRoute.EARPIECE,
        )
        val available = outputs.mapNotNull { mapDeviceTypeToRoute(it.type) }.toSet()
        return priority.firstOrNull { it in available } ?: AudioIdl.OutputRoute.SPEAKER
    }

    private fun mapDeviceTypeToRoute(type: Int): AudioIdl.OutputRoute? = when (type) {
        AudioDeviceInfo.TYPE_BUILTIN_EARPIECE -> AudioIdl.OutputRoute.EARPIECE
        AudioDeviceInfo.TYPE_BUILTIN_SPEAKER,
        AudioDeviceInfo.TYPE_BUILTIN_SPEAKER_SAFE,
        AudioDeviceInfo.TYPE_BUILTIN_MIC -> AudioIdl.OutputRoute.SPEAKER
        AudioDeviceInfo.TYPE_WIRED_HEADSET,
        AudioDeviceInfo.TYPE_WIRED_HEADPHONES,
        AudioDeviceInfo.TYPE_LINE_ANALOG,
        AudioDeviceInfo.TYPE_LINE_DIGITAL,
        AudioDeviceInfo.TYPE_AUX_LINE -> AudioIdl.OutputRoute.WIRED_HEADSET
        AudioDeviceInfo.TYPE_USB_DEVICE,
        AudioDeviceInfo.TYPE_USB_ACCESSORY,
        AudioDeviceInfo.TYPE_USB_HEADSET -> AudioIdl.OutputRoute.USB
        AudioDeviceInfo.TYPE_BLUETOOTH_A2DP -> AudioIdl.OutputRoute.BLUETOOTH_A2DP
        AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> AudioIdl.OutputRoute.BLUETOOTH_SCO
        AudioDeviceInfo.TYPE_BLE_HEADSET,
        AudioDeviceInfo.TYPE_BLE_SPEAKER,
        AudioDeviceInfo.TYPE_BLE_BROADCAST -> AudioIdl.OutputRoute.BLUETOOTH_BLE
        AudioDeviceInfo.TYPE_HEARING_AID -> AudioIdl.OutputRoute.HEARING_AID
        AudioDeviceInfo.TYPE_HDMI,
        AudioDeviceInfo.TYPE_HDMI_ARC,
        AudioDeviceInfo.TYPE_HDMI_EARC -> AudioIdl.OutputRoute.HDMI
        else -> null
    }

    private fun resolveStream(am: AudioManager, stream: AudioIdl.Stream?): Int = when (stream) {
        AudioIdl.Stream.MUSIC -> AudioManager.STREAM_MUSIC
        AudioIdl.Stream.RING -> AudioManager.STREAM_RING
        AudioIdl.Stream.VOICE_CALL -> AudioManager.STREAM_VOICE_CALL
        AudioIdl.Stream.NOTIFICATION -> AudioManager.STREAM_NOTIFICATION
        AudioIdl.Stream.ALARM -> AudioManager.STREAM_ALARM
        null -> when {
            am.mode == AudioManager.MODE_RINGTONE || ringingActive.get() -> AudioManager.STREAM_RING
            am.mode == AudioManager.MODE_IN_CALL ||
                am.mode == AudioManager.MODE_IN_COMMUNICATION -> AudioManager.STREAM_VOICE_CALL
            else -> AudioManager.STREAM_MUSIC
        }
    }

    private fun streamVolumePercent(am: AudioManager, stream: Int): Int {
        val cur = am.getStreamVolume(stream)
        val max = am.getStreamMaxVolume(stream).coerceAtLeast(1)
        if (stream == AudioManager.STREAM_RING && am.ringerMode != AudioManager.RINGER_MODE_NORMAL) return 0
        if (am.isStreamMute(stream) || cur <= 0) return 0
        return ((cur * 100) / max).coerceIn(0, 100)
    }

    private fun setStreamPercent(am: AudioManager, stream: Int, percent: Int) {
        val pct = percent.coerceIn(0, 100)
        val min = runCatching { am.getStreamMinVolume(stream) }.getOrDefault(0).coerceAtLeast(0)
        val max = am.getStreamMaxVolume(stream).coerceAtLeast(1)
        if (stream == AudioManager.STREAM_RING) {
            if (pct == 0) {
                runCatching { am.setStreamVolume(AudioManager.STREAM_RING, 0, 0) }
                if (am.ringerMode == AudioManager.RINGER_MODE_NORMAL) {
                    applyRingerMode(am, AudioManager.RINGER_MODE_VIBRATE)
                }
                return
            }
            if (am.ringerMode != AudioManager.RINGER_MODE_NORMAL) {
                applyRingerMode(am, AudioManager.RINGER_MODE_NORMAL)
            }
        }
        val span = (max - min).coerceAtLeast(1)
        val target = if (pct == 0 && min == 0) {
            0
        } else {
            (min + ((pct * span + 50) / 100)).coerceIn(min, max)
        }
        if (pct > 0) {
            if (am.isStreamMute(stream)) {
                runCatching { am.adjustStreamVolume(stream, AudioManager.ADJUST_UNMUTE, 0) }
            }
            if (stream == AudioManager.STREAM_MUSIC) {
                runCatching {
                    val nm = svc.getSystemService(NotificationManager::class.java)
                    if (nm != null && nm.currentInterruptionFilter != NotificationManager.INTERRUPTION_FILTER_ALL) {
                        nm.setInterruptionFilter(NotificationManager.INTERRUPTION_FILTER_ALL)
                    }
                }
            }
        }
        runCatching { am.setStreamVolume(stream, target, 0) }
    }

    private fun setVibrationPreference(kind: String, enabled: Boolean) {
        val flag = if (enabled) 1 else 0
        val intensity = if (enabled) 2 else 0
        when (kind) {
            "ring" -> {
                runCatching { Settings.System.putInt(svc.contentResolver, "vibrate_when_ringing", flag) }
                runCatching { Settings.System.putInt(svc.contentResolver, "ring_vibration_intensity", intensity) }
                runCatching { Settings.System.putInt(svc.contentResolver, "notification_vibration_intensity", intensity) }
            }
            "haptics" -> {
                runCatching { Settings.System.putInt(svc.contentResolver, Settings.System.HAPTIC_FEEDBACK_ENABLED, flag) }
                runCatching { Settings.System.putInt(svc.contentResolver, "haptic_feedback_intensity", intensity) }
            }
        }
    }

    private fun applyRingerMode(am: AudioManager, targetMode: Int) {
        if (targetMode != AudioManager.RINGER_MODE_SILENT) {
            runCatching {
                val nm = svc.getSystemService(NotificationManager::class.java)
                if (nm != null && nm.currentInterruptionFilter != NotificationManager.INTERRUPTION_FILTER_ALL) {
                    nm.setInterruptionFilter(NotificationManager.INTERRUPTION_FILTER_ALL)
                }
            }
            runCatching { Settings.Global.putInt(svc.contentResolver, "zen_mode", 0) }
        }
        runCatching { am.ringerMode = targetMode }
        if (am.ringerMode != targetMode) {
            runCatching {
                am.javaClass.getMethod("setRingerModeInternal", Int::class.javaPrimitiveType)
                    .invoke(am, targetMode)
            }
        }
        when (targetMode) {
            AudioManager.RINGER_MODE_SILENT -> setVibrationPreference("ring", false)
            AudioManager.RINGER_MODE_VIBRATE -> setVibrationPreference("ring", true)
            AudioManager.RINGER_MODE_NORMAL -> {
                setVibrationPreference("ring", true)
                for (s in intArrayOf(
                    AudioManager.STREAM_RING,
                    AudioManager.STREAM_NOTIFICATION,
                    AudioManager.STREAM_MUSIC,
                )) {
                    if (am.isStreamMute(s)) {
                        runCatching { am.adjustStreamVolume(s, AudioManager.ADJUST_UNMUTE, 0) }
                    }
                }
                if (am.getStreamVolume(AudioManager.STREAM_RING) <= 0) {
                    val max = am.getStreamMaxVolume(AudioManager.STREAM_RING).coerceAtLeast(1)
                    runCatching { am.setStreamVolume(AudioManager.STREAM_RING, (max / 2).coerceAtLeast(1), 0) }
                }
            }
        }
    }
}
