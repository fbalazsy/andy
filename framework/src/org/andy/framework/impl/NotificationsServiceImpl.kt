// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.AndyNotificationListenerService
import org.andy.framework.service.notifications
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.NotificationsIdl
import org.andy.framework.varlink.NotificationsService
import org.andy.framework.varlink.Policy
import org.andy.framework.varlink.VarlinkError

/** Implements `org.andy.Notifications` using [AndyNotificationListenerService] and [NotificationManager]. */
class NotificationsServiceImpl(private val svc: AndyFrameworkService) : NotificationsService {

    companion object {
        private const val SESSION_CHANNEL_ID = "andy_session_notifications"
        private const val SESSION_KEY_PREFIX = "session:"
    }

    val hub = EventHub<NotificationsIdl.MonitorReply>()

    private val nextPostId = AtomicInteger(2000)
    private val postedIds = ConcurrentHashMap.newKeySet<Int>()

    fun changed(removedKey: String? = null) {
        hub.publish {
            NotificationsIdl.MonitorReply(
                NotificationsIdl.Event(
                    active = svc.notifications(),
                    removed = if (removedKey != null) listOf(removedKey) else emptyList(),
                ),
            )
        }
    }

    override fun list(params: NotificationsIdl.ListParams, call: CallContext): NotificationsIdl.ListReply =
        NotificationsIdl.ListReply(notifications = svc.notifications())

    override fun dismiss(params: NotificationsIdl.DismissParams, call: CallContext): NotificationsIdl.DismissReply {
        if (params.key.startsWith(SESSION_KEY_PREFIX)) {
            val id = params.key.removePrefix(SESSION_KEY_PREFIX).toIntOrNull()
            if (id != null && postedIds.remove(id)) {
                runCatching { svc.getSystemService(NotificationManager::class.java)?.cancel(id) }
                return NotificationsIdl.DismissReply()
            }
        }
        val dismissed = AndyNotificationListenerService.dismiss(params.key)
        if (!dismissed) throw VarlinkError(NotificationsIdl.ERROR_NOT_FOUND)
        return NotificationsIdl.DismissReply()
    }

    override fun activate(params: NotificationsIdl.ActivateParams, call: CallContext): NotificationsIdl.ActivateReply {
        return when (AndyNotificationListenerService.activate(svc, params.key)) {
            AndyNotificationListenerService.Outcome.OK -> NotificationsIdl.ActivateReply()
            AndyNotificationListenerService.Outcome.NOT_FOUND -> throw VarlinkError(NotificationsIdl.ERROR_NOT_FOUND)
            AndyNotificationListenerService.Outcome.NO_WINDOW,
            AndyNotificationListenerService.Outcome.FAILED -> throw VarlinkError.unavailable("notifications")
        }
    }

    override fun invokeAction(params: NotificationsIdl.InvokeActionParams, call: CallContext): NotificationsIdl.InvokeActionReply {
        return when (AndyNotificationListenerService.invokeAction(svc, params.key, params.action)) {
            AndyNotificationListenerService.Outcome.OK -> NotificationsIdl.InvokeActionReply()
            AndyNotificationListenerService.Outcome.NOT_FOUND -> throw VarlinkError(NotificationsIdl.ERROR_NOT_FOUND)
            AndyNotificationListenerService.Outcome.NO_WINDOW,
            AndyNotificationListenerService.Outcome.FAILED -> throw VarlinkError.unavailable("notifications")
        }
    }

    override fun post(params: NotificationsIdl.PostParams, call: CallContext): NotificationsIdl.PostReply {
        if (Policy.isProtected(params.appName)) {
            throw VarlinkError.protectedPackage(params.appName)
        }
        val nm = svc.getSystemService(NotificationManager::class.java)
            ?: throw VarlinkError.unavailable("notifications")
        ensureSessionChannel(nm)
        val id = nextPostId.getAndIncrement()
        val title = Redaction.otp(params.title)
        val body = Redaction.otp(params.body)
        val notification = Notification.Builder(svc, SESSION_CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setSubText(params.appName)
            .setContentTitle(title)
            .setContentText(body)
            .setAutoCancel(true)
            .build()
        runCatching { nm.notify(id, notification) }
            .onFailure { throw VarlinkError.unavailable("notifications") }
        postedIds.add(id)
        return NotificationsIdl.PostReply(key = "$SESSION_KEY_PREFIX$id")
    }

    override fun monitor(
        params: NotificationsIdl.MonitorParams,
        call: CallContext,
        emit: (NotificationsIdl.MonitorReply) -> Boolean,
    ) {
        hub.stream(
            initial = {
                NotificationsIdl.MonitorReply(
                    NotificationsIdl.Event(
                        active = svc.notifications(),
                        removed = emptyList(),
                    ),
                )
            },
            emit = emit,
        )
    }

    private fun ensureSessionChannel(nm: NotificationManager) {
        runCatching {
            nm.createNotificationChannel(
                NotificationChannel(
                    SESSION_CHANNEL_ID,
                    "Session notifications",
                    NotificationManager.IMPORTANCE_DEFAULT,
                ),
            )
        }
    }
}
