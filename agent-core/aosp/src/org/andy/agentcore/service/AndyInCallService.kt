package org.andy.agentcore.service

import android.app.Activity
import android.content.Intent
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.telecom.Call
import android.telecom.CallAudioState
import android.telecom.InCallService
import android.telecom.VideoProfile
import android.util.Log
import java.util.concurrent.CopyOnWriteArrayList

/**
 * Headless Layer-2 `andy` InCallService (`android.app.role.DIALER`).
 *
 * Replaces stock Android's visual `com.android.dialer` (`InCallActivity`) so voice calls placed or
 * received from any Linux mobile dialer (`omaphone`, Phosh Calls, Plasma Dialer) via
 * `org.freedesktop.ModemManager1` NEVER pop up an Android call screen or Android system chrome on
 * Display 0.
 *
 * Manages real-time Telecom Call lifecycle, earpiece proximity screen-off wake lock, audio routing
 * (earpiece / speaker / Bluetooth), mute, and DTMF, broadcasting state transitions immediately to
 * `AgentCoreService` -> `andyd` -> `ModemManager1.Call`.
 */
class AndyInCallService : InCallService() {

    companion object {
        private const val TAG = "AndyInCall"

        @Volatile
        private var activeInstance: AndyInCallService? = null

        private val trackedCalls = CopyOnWriteArrayList<Call>()

        @Volatile
        var stateChangeListener: (() -> Unit)? = null

        @Volatile
        private var pendingDialNumber: String = ""

        @Volatile
        private var pendingDialUntilElapsedMs: Long = 0L

        @Volatile
        private var disconnectCooldownUntilElapsedMs: Long = 0L

        fun markPendingOutgoingDial(number: String) {
            disconnectCooldownUntilElapsedMs = 0L
            pendingDialNumber = number
            pendingDialUntilElapsedMs = SystemClock.elapsedRealtime() + 10_000L
        }

        fun clearPendingOutgoingDial() {
            pendingDialUntilElapsedMs = 0L
            pendingDialNumber = ""
        }

        fun markDisconnectCooldownIfNoLiveCalls() {
            val hasLive = trackedCalls.any {
                @Suppress("DEPRECATION")
                it.state != Call.STATE_DISCONNECTED && it.state != Call.STATE_DISCONNECTING
            }
            if (!hasLive) {
                clearPendingOutgoingDial()
                disconnectCooldownUntilElapsedMs = SystemClock.elapsedRealtime() + 4_000L
                Handler(Looper.getMainLooper()).postDelayed({
                    stateChangeListener?.invoke()
                }, 1_500L)
            }
        }

        fun isInDisconnectCooldown(): Boolean =
            SystemClock.elapsedRealtime() < disconnectCooldownUntilElapsedMs

        fun currentCallSnapshot(): Triple<String, String, Boolean> {
            val primary = trackedCalls.firstOrNull {
                @Suppress("DEPRECATION")
                it.state != Call.STATE_DISCONNECTED && it.state != Call.STATE_DISCONNECTING
            }
            if (primary == null) {
                if (SystemClock.elapsedRealtime() < pendingDialUntilElapsedMs) {
                    return Triple("dialing", pendingDialNumber, true)
                }
                return Triple("idle", "", false)
            }

            @Suppress("DEPRECATION")
            val st = when (primary.state) {
                Call.STATE_RINGING -> "ringing-in"
                Call.STATE_DIALING, Call.STATE_CONNECTING, Call.STATE_SELECT_PHONE_ACCOUNT -> "dialing"
                Call.STATE_HOLDING -> "held"
                Call.STATE_ACTIVE -> "active"
                else -> "active"
            }
            val num = primary.details?.handle?.schemeSpecificPart ?: pendingDialNumber
            return Triple(st, num, true)
        }

        fun answerRinging(): Boolean {
            for (c in trackedCalls) {
                @Suppress("DEPRECATION")
                if (c.state == Call.STATE_RINGING) {
                    runCatching { c.answer(VideoProfile.STATE_AUDIO_ONLY) }
                    return true
                }
            }
            return false
        }

        fun hangupAll(): Boolean {
            clearPendingOutgoingDial()
            disconnectCooldownUntilElapsedMs = SystemClock.elapsedRealtime() + 4_000L
            Handler(Looper.getMainLooper()).postDelayed({
                stateChangeListener?.invoke()
            }, 1_500L)
            var any = false
            for (c in trackedCalls) {
                @Suppress("DEPRECATION")
                val s = c.state
                if (s != Call.STATE_DISCONNECTED && s != Call.STATE_DISCONNECTING) {
                    runCatching {
                        if (s == Call.STATE_RINGING) {
                            c.reject(false, null)
                        } else {
                            c.disconnect()
                        }
                        any = true
                    }
                }
            }
            return any
        }

        fun setCallMuted(muted: Boolean): Boolean {
            val inst = activeInstance ?: return false
            runCatching { inst.setMuted(muted) }
            return true
        }

        fun setSpeakerphone(enabled: Boolean): Boolean {
            val inst = activeInstance ?: return false
            val route = if (enabled) CallAudioState.ROUTE_SPEAKER else CallAudioState.ROUTE_EARPIECE
            @Suppress("DEPRECATION")
            runCatching { inst.setAudioRoute(route) }
            return true
        }

        fun sendDtmf(digit: Char): Boolean {
            val primary = trackedCalls.firstOrNull {
                @Suppress("DEPRECATION")
                it.state == Call.STATE_ACTIVE
            } ?: return false
            return runCatching {
                primary.playDtmfTone(digit)
                Handler(Looper.getMainLooper()).postDelayed({
                    runCatching { primary.stopDtmfTone() }
                }, 140L)
                true
            }.getOrDefault(false)
        }
    }

    private var proximityLock: PowerManager.WakeLock? = null

    private val callCallback = object : Call.Callback() {
        override fun onStateChanged(call: Call, state: Int) {
            Log.i(TAG, "Call state changed -> $state")
            if (state == Call.STATE_DISCONNECTING || state == Call.STATE_DISCONNECTED) {
                markDisconnectCooldownIfNoLiveCalls()
            } else {
                disconnectCooldownUntilElapsedMs = 0L
            }
            updateProximityLock()
            stateChangeListener?.invoke()
        }

        override fun onDetailsChanged(call: Call, details: Call.Details?) {
            stateChangeListener?.invoke()
        }
    }

    override fun onCreate() {
        super.onCreate()
        activeInstance = this
    }

    override fun onDestroy() {
        releaseProximityLock()
        if (activeInstance === this) {
            activeInstance = null
        }
        super.onDestroy()
    }

    override fun onCallAdded(call: Call) {
        super.onCallAdded(call)
        clearPendingOutgoingDial()
        @Suppress("DEPRECATION")
        if (call.state != Call.STATE_DISCONNECTED && call.state != Call.STATE_DISCONNECTING) {
            disconnectCooldownUntilElapsedMs = 0L
        }
        if (!trackedCalls.contains(call)) {
            trackedCalls.add(call)
        }
        call.registerCallback(callCallback)
        @Suppress("DEPRECATION")
        Log.i(TAG, "Headless InCallService tracking call (state=${call.state}, zero Android UI)")
        updateProximityLock()
        stateChangeListener?.invoke()
    }

    override fun onCallRemoved(call: Call) {
        call.unregisterCallback(callCallback)
        trackedCalls.remove(call)
        markDisconnectCooldownIfNoLiveCalls()
        updateProximityLock()
        stateChangeListener?.invoke()
        super.onCallRemoved(call)
    }

    @Deprecated("Deprecated in Java")
    override fun onCallAudioStateChanged(audioState: CallAudioState?) {
        @Suppress("DEPRECATION")
        super.onCallAudioStateChanged(audioState)
        updateProximityLock(audioState)
    }

    private fun updateProximityLock(audioState: CallAudioState? = @Suppress("DEPRECATION") callAudioState) {
        val hasOffhook = trackedCalls.any {
            @Suppress("DEPRECATION")
            val s = it.state
            s == Call.STATE_DIALING || s == Call.STATE_CONNECTING || s == Call.STATE_ACTIVE
        }
        val onEarpiece = audioState == null || audioState.route == CallAudioState.ROUTE_EARPIECE
        if (hasOffhook && onEarpiece) {
            acquireProximityLock()
        } else {
            releaseProximityLock()
        }
    }

    private fun acquireProximityLock() {
        if (proximityLock?.isHeld == true) return
        val pm = getSystemService(PowerManager::class.java) ?: return
        if (!pm.isWakeLockLevelSupported(PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK)) return
        runCatching {
            val wl = proximityLock ?: pm.newWakeLock(
                PowerManager.PROXIMITY_SCREEN_OFF_WAKE_LOCK,
                "andy:incall-proximity",
            ).also { proximityLock = it }
            if (!wl.isHeld) wl.acquire(4 * 60 * 60 * 1000L)
        }
    }

    private fun releaseProximityLock() {
        runCatching {
            if (proximityLock?.isHeld == true) {
                proximityLock?.release()
            }
        }
    }
}

/**
 * Zero-UI (`Theme.NoDisplay`) `ACTION_DIAL` / `tel:` role-qualification stub so Android's
 * `RoleManager` grants `android.app.role.DIALER` to `org.andy.agentcore`.
 * Finishes immediately in `onCreate` without rendering any Android window or stealing focus.
 */
class AndyDialerBridgeActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val num = intent?.data?.takeIf { it.scheme.equals("tel", ignoreCase = true) }?.schemeSpecificPart
        if (!num.isNullOrBlank()) {
            Log.i("AndyInCall", "Intercepted tel: intent in NoDisplay stub (keeping Linux desktop focused)")
        }
        finish()
        @Suppress("DEPRECATION")
        overridePendingTransition(0, 0)
    }
}
