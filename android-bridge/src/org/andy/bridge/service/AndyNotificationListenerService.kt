package org.andy.bridge.service

import android.app.ActivityOptions
import android.app.Notification
import android.content.Context
import android.os.Handler
import android.os.Looper
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.ConcurrentHashMap

/**
 * Live User 0 system notification listener feeding OTP/banking-redacted Android notifications,
 * click-through `contentIntent` redirection, and action-button invocation directly into
 * `AndyBridgeService` -> `andyd` -> `org.freedesktop.Notifications` inside Linux.
 */
class AndyNotificationListenerService : NotificationListenerService() {
    companion object {
        private const val BROKER_ONGOING_ID = 1001
        private val SUPPRESSED_SYSTEM_CHANNELS = setOf(
            "USB",
            "DEVELOPER_IMPORTANT",
            "DEVELOPER",
        )
        private val liveNotifications = ConcurrentHashMap<String, JSONObject>()

        /**
         * Suppresses low-level Android bring-up/developer/USB ongoing banners that clutter
         * the Linux lockscreen and notification shade (e.g. "USB debugging connected",
         * "Charging this device via USB", "Wireless debugging connected").
         */
        internal fun shouldSuppressSystemNoise(sbn: StatusBarNotification): Boolean {
            val pkg = sbn.packageName ?: ""
            if ((pkg == "org.andy.bridge" || pkg == "org.andy.agentcore") && sbn.id == BROKER_ONGOING_ID) {
                return true
            }
            // Native Linux telephony stack (ModemManager1 + omatel-agent + omamobile.call + omaphone)
            // already surfaces incoming calls, active call controls, and missed call notifications.
            // Suppress duplicate Android Telecom/Phone call banners so only one native UI appears.
            if (pkg == "com.android.server.telecom" || pkg == "com.android.phone") {
                val notif = sbn.notification
                val ch = notif?.channelId ?: ""
                val tag = sbn.tag ?: ""
                if (notif?.category == Notification.CATEGORY_CALL ||
                    notif?.category == Notification.CATEGORY_MISSED_CALL ||
                    ch.contains("Telecom", ignoreCase = true) ||
                    ch.contains("Call", ignoreCase = true) ||
                    tag.contains("MissedCall", ignoreCase = true)
                ) {
                    return true
                }
            }
            if (pkg == "android" || pkg == "com.android.systemui") {
                val notif = sbn.notification
                val ch = notif?.channelId ?: ""
                if (ch in SUPPRESSED_SYSTEM_CHANNELS) {
                    return true
                }
                val title = notif?.extras?.getCharSequence(Notification.EXTRA_TITLE)?.toString() ?: ""
                if (title.contains("USB debugging", ignoreCase = true) ||
                    title.contains("Charging this device via USB", ignoreCase = true) ||
                    title.contains("Wireless debugging", ignoreCase = true) ||
                    title.contains("USB file transfer", ignoreCase = true) ||
                    title.contains("USB tethering", ignoreCase = true)
                ) {
                    return true
                }
            }
            return false
        }
        private val liveSbns = ConcurrentHashMap<String, StatusBarNotification>()
        private val mainHandler = Handler(Looper.getMainLooper())
        @Volatile private var instance: AndyNotificationListenerService? = null
        @Volatile var onChangedCallback: (() -> Unit)? = null

        fun snapshotAll(): List<JSONObject> =
            liveNotifications.values.sortedBy { it.optLong("postTime", 0L) }

        private fun resolveKey(keyOrId: String): String? = when {
            liveNotifications.containsKey(keyOrId) -> keyOrId
            liveSbns.containsKey(keyOrId) -> keyOrId
            else -> liveNotifications.entries.firstOrNull {
                it.value.optString("id") == keyOrId || it.value.optInt("numericId", -1).toString() == keyOrId
            }?.key
        }

        fun dismissByKeyOrId(keyOrId: String): Boolean {
            val svc = instance
            val matchedKey = resolveKey(keyOrId)
            if (matchedKey != null) {
                liveNotifications.remove(matchedKey)
                liveSbns.remove(matchedKey)
                runCatching { svc?.cancelNotification(matchedKey) }
                onChangedCallback?.invoke()
                return true
            }
            return false
        }

        /**
         * Fires the notification's primary `contentIntent` onto the package's embedded
         * VirtualDisplay (when active), redirecting notification taps inside `omamobile`
         * straight to the exact target Activity of the Android app (e.g. PingID approval screen).
         */
        fun openByKeyOrId(context: Context, keyOrId: String): JSONObject {
            val matchedKey = resolveKey(keyOrId)
                ?: return JSONObject().put("ok", false).put("error", "Notification not found: $keyOrId")
            val sbn = liveSbns[matchedKey]
                ?: return JSONObject().put("ok", false).put("error", "Live StatusBarNotification unavailable: $matchedKey")
            val pkg = sbn.packageName ?: ""
            val effectivePkg = when (pkg) {
                "android", "com.android.systemui" -> "com.android.settings"
                else -> pkg
            }
            var targetDisplayId = AndyVirtualWindowManager.listActiveWindows()[effectivePkg]
            if (targetDisplayId == null || targetDisplayId <= 0) {
                // Brief bounded wait if andy-app-window was just launched for this notification.
                for (i in 0 until 8) {
                    runCatching { Thread.sleep(50L) }
                    targetDisplayId = AndyVirtualWindowManager.listActiveWindows()[effectivePkg]
                    if (targetDisplayId != null && targetDisplayId > 0) break
                }
            }
            if (targetDisplayId == null || targetDisplayId <= 0) {
                // Never fire PendingIntent onto Display 0 (would cover AndySurfaceHost).
                return JSONObject()
                    .put("ok", false)
                    .put("id", matchedKey)
                    .put("packageName", effectivePkg)
                    .put("error", "No embedded VirtualDisplay active for $effectivePkg")
            }
            val opts = ActivityOptions.makeBasic().apply {
                launchDisplayId = targetDisplayId
                runCatching {
                    ActivityOptions::class.java
                        .getMethod("setPendingIntentBackgroundActivityStartMode", Int::class.javaPrimitiveType)
                        .invoke(this, 1 /* MODE_BACKGROUND_ACTIVITY_START_ALLOWED */)
                }
            }.toBundle()

            val pi = sbn.notification?.contentIntent
            var sentContentIntent = false
            if (pi != null) {
                sentContentIntent = runCatching {
                    pi.send(context, 0, null, null, null, null, opts)
                    true
                }.getOrDefault(false)
            }
            if (effectivePkg.isNotEmpty()) {
                for (delayMs in longArrayOf(80L, 250L, 600L)) {
                    mainHandler.postDelayed({
                        AndyVirtualWindowManager.keepPackageTasksOnDisplay(context, effectivePkg, targetDisplayId)
                    }, delayMs)
                }
            }
            if ((sbn.notification?.flags ?: 0) and Notification.FLAG_AUTO_CANCEL != 0) {
                dismissByKeyOrId(matchedKey)
            }
            return JSONObject()
                .put("ok", true)
                .put("id", matchedKey)
                .put("packageName", pkg)
                .put("displayId", targetDisplayId ?: 0)
                .put("contentIntentSent", sentContentIntent)
        }

        /**
         * Triggers an inline Android notification action button (e.g. "Approve" / "Allow" / "Deny",
         * selected by case-insensitive title match or 0-based index) via its `PendingIntent`.
         */
        fun invokeActionByKeyOrId(context: Context, keyOrId: String, actionSelector: String): JSONObject {
            val matchedKey = resolveKey(keyOrId)
                ?: return JSONObject().put("ok", false).put("error", "Notification not found: $keyOrId")
            val sbn = liveSbns[matchedKey]
                ?: return JSONObject().put("ok", false).put("error", "Live StatusBarNotification unavailable: $matchedKey")
            val actions = sbn.notification?.actions ?: emptyArray()
            if (actions.isEmpty()) {
                return JSONObject().put("ok", false).put("error", "Notification has no inline actions")
            }
            val sel = actionSelector.trim()
            val idx = sel.toIntOrNull()
            val chosen = when {
                idx != null && idx in actions.indices -> actions[idx]
                else -> actions.firstOrNull { act ->
                    val t = act.title?.toString()?.trim() ?: ""
                    t.equals(sel, ignoreCase = true) || t.contains(sel, ignoreCase = true)
                }
            } ?: return JSONObject()
                .put("ok", false)
                .put("error", "Action '$sel' not found among ${actions.map { it.title?.toString() ?: "" }}")

            val pkg = sbn.packageName ?: ""
            val targetDisplayId = AndyVirtualWindowManager.listActiveWindows()[pkg]
            val opts = ActivityOptions.makeBasic().apply {
                if (targetDisplayId != null && targetDisplayId > 0) {
                    launchDisplayId = targetDisplayId
                }
                runCatching {
                    ActivityOptions::class.java
                        .getMethod("setPendingIntentBackgroundActivityStartMode", Int::class.javaPrimitiveType)
                        .invoke(this, 1 /* MODE_BACKGROUND_ACTIVITY_START_ALLOWED */)
                }
            }.toBundle()

            val pi = chosen.actionIntent
                ?: return JSONObject().put("ok", false).put("error", "Action '${chosen.title}' has null PendingIntent")
            return runCatching {
                pi.send(context, 0, null, null, null, null, opts)
                if (targetDisplayId != null && targetDisplayId > 0 && pkg.isNotEmpty()) {
                    for (delayMs in longArrayOf(80L, 250L, 600L)) {
                        mainHandler.postDelayed({
                            AndyVirtualWindowManager.keepPackageTasksOnDisplay(context, pkg, targetDisplayId)
                        }, delayMs)
                    }
                }
                JSONObject()
                    .put("ok", true)
                    .put("id", matchedKey)
                    .put("packageName", pkg)
                    .put("invokedAction", chosen.title?.toString() ?: sel)
            }.getOrElse { err ->
                JSONObject().put("ok", false).put("error", "PendingIntent.send failed: ${err.message}")
            }
        }
    }

    override fun onListenerConnected() {
        super.onListenerConnected()
        instance = this
        refreshActiveNotifications()
    }

    override fun onListenerDisconnected() {
        if (instance === this) {
            instance = null
        }
        super.onListenerDisconnected()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        val item = sbn ?: return
        if (shouldSuppressSystemNoise(item)) {
            return
        }
        liveSbns[item.key] = item
        liveNotifications[item.key] = toJson(item)
        onChangedCallback?.invoke()
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        val item = sbn ?: return
        liveSbns.remove(item.key)
        if (liveNotifications.remove(item.key) != null) {
            onChangedCallback?.invoke()
        }
    }

    private fun refreshActiveNotifications() {
        val current = runCatching { activeNotifications }.getOrNull() ?: return
        liveNotifications.clear()
        liveSbns.clear()
        for (sbn in current) {
            if (shouldSuppressSystemNoise(sbn)) continue
            liveSbns[sbn.key] = sbn
            liveNotifications[sbn.key] = toJson(sbn)
        }
        onChangedCallback?.invoke()
    }

    private fun toJson(sbn: StatusBarNotification): JSONObject {
        val extras = sbn.notification?.extras
        val title = extras?.getCharSequence(Notification.EXTRA_TITLE)?.toString() ?: ""
        val text = extras?.getCharSequence(Notification.EXTRA_TEXT)?.toString() ?: ""
        val actArr = JSONArray()
        for (act in (sbn.notification?.actions ?: emptyArray())) {
            val lbl = act.title?.toString()?.trim() ?: ""
            if (lbl.isNotEmpty()) actArr.put(lbl)
        }
        return JSONObject()
            .put("id", sbn.key)
            .put("numericId", sbn.id)
            .put("packageName", sbn.packageName ?: "")
            .put("title", title)
            .put("text", text)
            .put("actions", actArr)
            .put("hasContentIntent", sbn.notification?.contentIntent != null)
            .put("postTime", sbn.postTime)
    }
}
