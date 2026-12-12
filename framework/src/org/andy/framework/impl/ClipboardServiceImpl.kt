// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.os.Handler
import android.os.Looper
import java.util.concurrent.LinkedBlockingQueue
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.ClipboardIdl
import org.andy.framework.varlink.ClipboardService
import org.andy.framework.varlink.VarlinkError

class ClipboardServiceImpl(private val svc: AndyFrameworkService) : ClipboardService {
    private val mainHandler = Handler(Looper.getMainLooper())

    private fun readCurrent(cm: ClipboardManager): Pair<String?, String?>? {
        val clip = cm.primaryClip ?: return null to null
        val desc = clip.description
        if (desc?.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE, false) == true) {
            return null
        }
        if (clip.itemCount <= 0) return null to null
        val text = clip.getItemAt(0)?.coerceToText(svc)?.toString()
        val mimeType = if (desc != null && desc.mimeTypeCount > 0) desc.getMimeType(0) else null
        return text to mimeType
    }

    override fun get(params: ClipboardIdl.GetParams, call: CallContext): ClipboardIdl.GetReply {
        val cm = svc.getSystemService(ClipboardManager::class.java)
            ?: throw VarlinkError.unavailable("clipboard")
        val cur = readCurrent(cm)
            ?: throw VarlinkError.permissionDenied("clipboard item is marked sensitive")
        return ClipboardIdl.GetReply(text = cur.first, mimeType = cur.second)
    }

    override fun set(params: ClipboardIdl.SetParams, call: CallContext): ClipboardIdl.SetReply {
        val cm = svc.getSystemService(ClipboardManager::class.java)
            ?: throw VarlinkError.unavailable("clipboard")
        val mime = params.mimeType?.trim()?.ifEmpty { null }
        val clip = when (mime) {
            null, ClipDescription.MIMETYPE_TEXT_PLAIN -> ClipData.newPlainText("andy", params.text)
            ClipDescription.MIMETYPE_TEXT_HTML -> ClipData.newHtmlText("andy", params.text, params.text)
            else -> ClipData(ClipDescription("andy", arrayOf(mime)), ClipData.Item(params.text))
        }
        cm.setPrimaryClip(clip)
        return ClipboardIdl.SetReply()
    }

    override fun monitor(
        params: ClipboardIdl.MonitorParams,
        call: CallContext,
        reply: (ClipboardIdl.MonitorReply, Boolean) -> Boolean,
    ) {
        val cm = svc.getSystemService(ClipboardManager::class.java)
            ?: throw VarlinkError.unavailable("clipboard")
        val queue = LinkedBlockingQueue<Pair<String?, String?>>(8)
        val listener = ClipboardManager.OnPrimaryClipChangedListener {
            val cur = runCatching { readCurrent(cm) }.getOrNull() ?: return@OnPrimaryClipChangedListener
            if (!queue.offer(cur)) {
                queue.poll()
                queue.offer(cur)
            }
        }
        val regLatch = java.util.concurrent.CountDownLatch(1)
        mainHandler.post {
            runCatching { cm.addPrimaryClipChangedListener(listener) }
            regLatch.countDown()
        }
        regLatch.await()
        try {
            val initial = runCatching { readCurrent(cm) }.getOrNull()
            if (initial != null && !initial.first.isNullOrEmpty()) {
                if (!reply(ClipboardIdl.MonitorReply(text = initial.first, mimeType = initial.second), true)) {
                    return
                }
            }
            while (!Thread.currentThread().isInterrupted) {
                val item = queue.take()
                if (!reply(ClipboardIdl.MonitorReply(text = item.first, mimeType = item.second), true)) {
                    return
                }
            }
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        } finally {
            mainHandler.post { runCatching { cm.removePrimaryClipChangedListener(listener) } }
        }
    }
}
