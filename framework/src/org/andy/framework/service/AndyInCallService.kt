package org.andy.framework.service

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
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.atomic.AtomicReference
import org.andy.framework.varlink.TelephonyIdl

/**
 * In-call service without UI, holding the dialer role (`android.app.role.DIALER`).
 *
 * Calls placed or answered from the session (org.andy.Telephony, projected onto ModemManager1)
 * do not bring up an Android call screen on display 0. The service tracks the Telecom calls,
 * holds the proximity wake lock while the earpiece is in use, and implements mute, audio
 * route and DTMF; every change is reported through [stateChangeListener].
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
        var incomingCallRingingListener: (() -> Unit)? = null

        @Volatile
        var ringingEndedListener: (() -> Unit)? = null

        @Volatile
        var fallbackIncomingNumber: (() -> String)? = null

        private data class PendingDial(
            val id: Long,
            val number: String,
            val untilElapsedMs: Long,
        )

        private const val MAX_DTMF_DIGITS = 32

        private val pendingDial = AtomicReference<PendingDial?>(null)

        private val nextCallId = AtomicLong(1)
        private val callIds = ConcurrentHashMap<Call, Long>()

        @Volatile
        private var disconnectCooldownUntilElapsedMs: Long = 0L

        /**
         * Records an outgoing call that Telecom has accepted but not yet handed to this
         * service; returns the call as the session sees it until the Telecom call appears,
         * which then keeps the same id.
         */
        fun markPendingOutgoingDial(number: String): TelephonyIdl.Call {
            disconnectCooldownUntilElapsedMs = 0L
            val id = nextCallId.getAndIncrement()
            val pending = PendingDial(id, number, SystemClock.elapsedRealtime() + 10_000L)
            pendingDial.set(pending)
            return TelephonyIdl.Call(id, number, TelephonyIdl.CallDirection.OUTGOING, TelephonyIdl.CallState.DIALING, null)
        }

        fun clearPendingOutgoingDial() {
            pendingDial.set(null)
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

        /** Live calls, plus the pending outgoing call while Telecom has not delivered it. */
        fun calls(): List<TelephonyIdl.Call> {
            val out = ArrayList<TelephonyIdl.Call>()
            for (c in trackedCalls) {
                @Suppress("DEPRECATION")
                val state = when (c.state) {
                    Call.STATE_RINGING -> TelephonyIdl.CallState.RINGING_IN
                    Call.STATE_NEW, Call.STATE_DIALING, Call.STATE_CONNECTING, Call.STATE_SELECT_PHONE_ACCOUNT,
                    Call.STATE_PULLING_CALL -> TelephonyIdl.CallState.DIALING
                    Call.STATE_ACTIVE -> TelephonyIdl.CallState.ACTIVE
                    Call.STATE_HOLDING -> TelephonyIdl.CallState.HELD
                    Call.STATE_DISCONNECTING, Call.STATE_DISCONNECTED -> continue
                    else -> TelephonyIdl.CallState.UNKNOWN
                }
                val details = c.details
                val incoming = details?.callDirection == Call.Details.DIRECTION_INCOMING ||
                    (state == TelephonyIdl.CallState.RINGING_IN &&
                        details?.callDirection != Call.Details.DIRECTION_OUTGOING)
                val connected = details?.connectTimeMillis ?: 0L
                val rawNumber = details?.handle?.schemeSpecificPart?.takeIf { it.isNotBlank() }
                    ?: details?.gatewayInfo?.originalAddress?.schemeSpecificPart?.takeIf { it.isNotBlank() }
                    ?: if (incoming) fallbackIncomingNumber?.invoke()?.takeIf { it.isNotBlank() } ?: "" else ""
                out.add(
                    TelephonyIdl.Call(
                        id = callIds[c] ?: 0L,
                        number = rawNumber,
                        direction = if (incoming) TelephonyIdl.CallDirection.INCOMING else TelephonyIdl.CallDirection.OUTGOING,
                        state = state,
                        startedUsec = if (connected > 0) connected * 1000 else null,
                    ),
                )
            }
            if (out.isEmpty()) {
                val pending = pendingDial.get()
                if (pending != null && SystemClock.elapsedRealtime() < pending.untilElapsedMs) {
                    out.add(TelephonyIdl.Call(pending.id, pending.number, TelephonyIdl.CallDirection.OUTGOING, TelephonyIdl.CallState.DIALING, null))
                }
            }
            return out
        }

        fun hasAnyRingingCall(): Boolean = trackedCalls.any {
            @Suppress("DEPRECATION")
            it.state == Call.STATE_RINGING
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

        /** Plays [digits] on the active call, 140 ms per tone; blocks the calling thread. */
        fun sendDtmf(digits: String): Boolean {
            val normalized = digits.uppercase(Locale.ROOT)
            if (normalized.isEmpty() || normalized.length > MAX_DTMF_DIGITS) return false
            if (!normalized.all { it in '0'..'9' || it == '*' || it == '#' || it in 'A'..'D' }) return false
            val primary = trackedCalls.firstOrNull {
                @Suppress("DEPRECATION")
                it.state == Call.STATE_ACTIVE
            } ?: return false
            for (d in normalized) {
                try {
                    primary.playDtmfTone(d)
                    Thread.sleep(140L)
                } finally {
                    runCatching { primary.stopDtmfTone() }
                }
                Thread.sleep(60L)
            }
            return true
        }

        fun holdCall(id: Long, held: Boolean): Boolean {
            val target = trackedCalls.firstOrNull { callIds[it] == id }
                ?: (if (id == 0L) {
                    trackedCalls.firstOrNull {
                        @Suppress("DEPRECATION")
                        val s = it.state
                        s == Call.STATE_ACTIVE || s == Call.STATE_HOLDING
                    }
                } else null)
                ?: return false
            return runCatching {
                if (held) target.hold() else target.unhold()
                true
            }.getOrDefault(false)
        }

        fun mergeCalls(id: Long): Boolean {
            val primary = trackedCalls.firstOrNull { callIds[it] == id }
                ?: trackedCalls.firstOrNull {
                    @Suppress("DEPRECATION")
                    it.state == Call.STATE_ACTIVE
                }
                ?: return false
            val other = primary.conferenceableCalls.firstOrNull()
                ?: trackedCalls.firstOrNull {
                    @Suppress("DEPRECATION")
                    it !== primary && (it.state == Call.STATE_HOLDING || it.state == Call.STATE_ACTIVE)
                }
            return runCatching {
                if (other != null) {
                    primary.conference(other)
                    true
                } else {
                    primary.mergeConference()
                    true
                }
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
            if (state == Call.STATE_RINGING) {
                incomingCallRingingListener?.invoke()
            } else if (!hasAnyRingingCall()) {
                ringingEndedListener?.invoke()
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
        val outgoing = call.details?.callDirection == Call.Details.DIRECTION_OUTGOING
        val pending = if (outgoing) pendingDial.getAndSet(null) else null
        callIds[call] = pending?.id ?: nextCallId.getAndIncrement()
        @Suppress("DEPRECATION")
        if (call.state != Call.STATE_DISCONNECTED && call.state != Call.STATE_DISCONNECTING) {
            disconnectCooldownUntilElapsedMs = 0L
        }
        if (!trackedCalls.contains(call)) {
            trackedCalls.add(call)
        }
        call.registerCallback(callCallback)
        @Suppress("DEPRECATION")
        val initialState = call.state
        Log.i(TAG, "Tracking call (state=$initialState)")
        if (initialState == Call.STATE_RINGING) {
            incomingCallRingingListener?.invoke()
        }
        updateProximityLock()
        stateChangeListener?.invoke()
    }

    override fun onCallRemoved(call: Call) {
        call.unregisterCallback(callCallback)
        trackedCalls.remove(call)
        callIds.remove(call)
        markDisconnectCooldownIfNoLiveCalls()
        if (!hasAnyRingingCall()) {
            ringingEndedListener?.invoke()
        }
        updateProximityLock()
        stateChangeListener?.invoke()
        super.onCallRemoved(call)
    }

    override fun onSilenceRinger() {
        super.onSilenceRinger()
        ringingEndedListener?.invoke()
    }

    private fun hasAnyRingingCall(): Boolean = Companion.hasAnyRingingCall()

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
 * `ACTION_DIAL` / `tel:` activity required for the dialer role. It has no UI
 * (`Theme.NoDisplay`) and finishes immediately; dialling happens in the session.
 */
class AndyDialerActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val num = intent?.data?.takeIf { it.scheme.equals("tel", ignoreCase = true) }?.schemeSpecificPart
        if (!num.isNullOrBlank()) {
            Log.i("AndyInCall", "Ignored tel: intent; calls are placed from the session")
        }
        finish()
        @Suppress("DEPRECATION")
        overridePendingTransition(0, 0)
    }
}
