// SPDX-License-Identifier: MIT
package org.andy.framework.service

import android.app.ActivityOptions
import android.app.Notification
import android.content.Context
import android.os.Bundle
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import java.util.concurrent.ConcurrentHashMap
import org.andy.framework.varlink.NotificationsIdl

/**
 * Notification listener backing org.andy.Notifications: keeps the active
 * notifications of user 0 and fires their content and action intents into
 * the session window of the posting app.
 */
class AndyNotificationListenerService : NotificationListenerService() {
    /** One active notification as the framework stores it (before policy filtering). */
    data class Posted(
        val key: String,
        val pkg: String,
        val title: String,
        val text: String,
        val actions: List<String>,
        val postedMillis: Long,
        val urgency: NotificationsIdl.NotificationUrgency,
        val ongoing: Boolean,
    )

    enum class Outcome { OK, NOT_FOUND, NO_WINDOW, FAILED }

    companion object {
        private val SUPPRESSED_SYSTEM_CHANNELS = setOf("USB", "DEVELOPER_IMPORTANT", "DEVELOPER")
        private val SUPPRESSED_SYSTEM_TITLES = listOf(
            "USB debugging", "Charging this device via USB", "Wireless debugging", "USB file transfer", "USB tethering",
        )
        private val live = ConcurrentHashMap<String, StatusBarNotification>()
        @Volatile private var instance: AndyNotificationListenerService? = null
        @Volatile var onChanged: ((removedKey: String?) -> Unit)? = null

        /**
         * Notifications the session must not see twice or at all: the framework's own
         * (its foreground notice and notifications posted by the session), call notices of
         * the telephony stack (the session shows its own call UI from org.andy.Telephony)
         * and Android USB and debugging notices.
         */
        internal fun suppressed(ownPackage: String, sbn: StatusBarNotification): Boolean {
            val pkg = sbn.packageName ?: ""
            if (pkg == ownPackage) return true
            val n = sbn.notification ?: return false
            // Media playback transport notifications (e.g. Chrome HTML5 video, YouTube, music
            // players) are surfaced via media session controls rather than notification toasts
            // so they never cover browser toolbars or video controls during playback.
            if (n.category == Notification.CATEGORY_TRANSPORT ||
                n.extras?.containsKey(Notification.EXTRA_MEDIA_SESSION) == true
            ) {
                return true
            }
            val channel = n.channelId ?: ""
            if (pkg == "com.android.server.telecom" || pkg == "com.android.phone") {
                return n.category == Notification.CATEGORY_CALL ||
                    n.category == Notification.CATEGORY_MISSED_CALL ||
                    channel.contains("Telecom", ignoreCase = true) ||
                    channel.contains("Call", ignoreCase = true) ||
                    (sbn.tag ?: "").contains("MissedCall", ignoreCase = true)
            }
            if (pkg == "android" || pkg == "com.android.systemui") {
                if (channel in SUPPRESSED_SYSTEM_CHANNELS) return true
                val title = n.extras?.getCharSequence(Notification.EXTRA_TITLE)?.toString() ?: ""
                return SUPPRESSED_SYSTEM_TITLES.any { title.contains(it, ignoreCase = true) }
            }
            return false
        }

        fun snapshot(): List<Posted> = live.values.map(::toPosted).sortedBy { it.postedMillis }

        fun dismiss(key: String): Boolean {
            if (live.remove(key) == null) return false
            runCatching { instance?.cancelNotification(key) }
            onChanged?.invoke(key)
            return true
        }

        /**
         * Sends the content intent of [key] onto the session window of its app; Android
         * system notifications open in Settings. Never fires onto display 0, where it
         * would cover the session surface.
         */
        fun activate(context: Context, key: String): Outcome {
            val sbn = live[key] ?: return Outcome.NOT_FOUND
            val pkg = when (val p = sbn.packageName ?: "") {
                "android", "com.android.systemui" -> "com.android.settings"
                else -> p
            }
            val displayId = waitForWindow(pkg) ?: return Outcome.NO_WINDOW
            val pi = sbn.notification?.contentIntent ?: return Outcome.FAILED
            val sent = runCatching { pi.send(context, 0, null, null, null, null, launchOptions(displayId)); true }.getOrDefault(false)
            if (!sent) return Outcome.FAILED
            keepOnDisplay(context, pkg, displayId)
            if ((sbn.notification?.flags ?: 0) and Notification.FLAG_AUTO_CANCEL != 0) dismiss(key)
            return Outcome.OK
        }

        /** Invokes the action of [key] selected by its index or (case-insensitive) label. */
        fun invokeAction(context: Context, key: String, selector: String): Outcome {
            val sbn = live[key] ?: return Outcome.NOT_FOUND
            val actions = sbn.notification?.actions ?: emptyArray()
            val sel = selector.trim()
            fun label(a: Notification.Action) = a.title?.toString()?.trim() ?: ""
            val chosen = sel.toIntOrNull()?.let { actions.getOrNull(it) }
                ?: actions.firstOrNull { label(it).equals(sel, ignoreCase = true) }
                ?: actions.firstOrNull { label(it).contains(sel, ignoreCase = true) }
                ?: return Outcome.NOT_FOUND
            val pi = chosen.actionIntent ?: return Outcome.FAILED
            val pkg = sbn.packageName ?: ""
            val displayId = VirtualWindowManager.listActiveWindows()[pkg]?.takeIf { it > 0 }
            val sent = runCatching { pi.send(context, 0, null, null, null, null, launchOptions(displayId)); true }.getOrDefault(false)
            if (!sent) return Outcome.FAILED
            if (displayId != null) keepOnDisplay(context, pkg, displayId)
            return Outcome.OK
        }

        /** The window of an app opened for this notification may still be starting. */
        private fun waitForWindow(pkg: String): Int? =
            VirtualWindowManager.awaitActiveDisplayId(pkg, 2_000L)

        private fun launchOptions(displayId: Int?): Bundle = ActivityOptions.makeBasic().apply {
            if (displayId != null) launchDisplayId = displayId
            runCatching {
                ActivityOptions::class.java
                    .getMethod("setPendingIntentBackgroundActivityStartMode", Int::class.javaPrimitiveType)
                    .invoke(this, 1 /* MODE_BACKGROUND_ACTIVITY_START_ALLOWED */)
            }
        }.toBundle()

        /** Pulls tasks the intent started on display 0 back to [displayId] while they appear. */
        private fun keepOnDisplay(context: Context, pkg: String, displayId: Int) {
            VirtualWindowManager.scheduleKeepPackageTasksOnDisplay(context, pkg, displayId)
        }

        private fun toPosted(sbn: StatusBarNotification): Posted {
            val n = sbn.notification
            val extras = n?.extras
            @Suppress("DEPRECATION")
            val urgency = when {
                n?.category == Notification.CATEGORY_CALL || n?.category == Notification.CATEGORY_ALARM ||
                    (n?.priority ?: 0) >= Notification.PRIORITY_MAX -> NotificationsIdl.NotificationUrgency.CRITICAL
                (n?.priority ?: 0) <= Notification.PRIORITY_LOW -> NotificationsIdl.NotificationUrgency.LOW
                else -> NotificationsIdl.NotificationUrgency.NORMAL
            }
            return Posted(
                key = sbn.key,
                pkg = sbn.packageName ?: "",
                title = extras?.getCharSequence(Notification.EXTRA_TITLE)?.toString() ?: "",
                text = extras?.getCharSequence(Notification.EXTRA_TEXT)?.toString() ?: "",
                actions = (n?.actions ?: emptyArray()).mapNotNull { it.title?.toString()?.trim()?.takeIf(String::isNotEmpty) },
                postedMillis = sbn.postTime,
                urgency = urgency,
                ongoing = (n?.flags ?: 0) and Notification.FLAG_ONGOING_EVENT != 0,
            )
        }
    }

    override fun onListenerConnected() {
        super.onListenerConnected()
        instance = this
        live.clear()
        for (sbn in runCatching { activeNotifications }.getOrNull() ?: emptyArray()) {
            if (!suppressed(packageName, sbn)) live[sbn.key] = sbn
        }
        onChanged?.invoke(null)
    }

    override fun onListenerDisconnected() {
        if (instance === this) instance = null
        super.onListenerDisconnected()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        val item = sbn ?: return
        if (suppressed(packageName, item)) return
        live[item.key] = item
        onChanged?.invoke(null)
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        val item = sbn ?: return
        if (live.remove(item.key) != null) onChanged?.invoke(item.key)
    }
}
