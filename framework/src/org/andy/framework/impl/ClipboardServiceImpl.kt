// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.Handler
import android.os.Looper
import java.util.concurrent.CountDownLatch
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.VirtualWindowManager
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.ClipboardIdl
import org.andy.framework.varlink.ClipboardService
import org.andy.framework.varlink.VarlinkError

class ClipboardServiceImpl(private val svc: AndyFrameworkService) : ClipboardService {
    private val mainHandler = Handler(Looper.getMainLooper())
    private val cachedManager = AtomicReference<Pair<Int, ClipboardManager>?>(null)

    private fun clipboardManager(): ClipboardManager? {
        val devId = VirtualWindowManager.getSharedVirtualDeviceId(svc) ?: 0
        cachedManager.get()?.let { (cachedDevId, cm) ->
            if (cachedDevId == devId) return cm
        }
        val ref = AtomicReference<ClipboardManager?>(null)
        val latch = CountDownLatch(1)
        val resolve = {
            val ctx: Context = if (devId > 0) {
                runCatching {
                    Context::class.java
                        .getMethod("createDeviceContext", Int::class.javaPrimitiveType)
                        .invoke(svc, devId) as? Context
                }.getOrNull() ?: svc
            } else {
                svc
            }
            val cm = runCatching { ctx.getSystemService(ClipboardManager::class.java) }.getOrNull()
                ?: svc.getSystemService(ClipboardManager::class.java)
            if (cm != null) {
                cachedManager.set(devId to cm)
            }
            ref.set(cm)
            latch.countDown()
        }
        if (Looper.myLooper() == Looper.getMainLooper()) {
            resolve()
        } else {
            mainHandler.post(resolve)
            latch.await(2, TimeUnit.SECONDS)
        }
        return ref.get() ?: svc.getSystemService(ClipboardManager::class.java)
    }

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
        val cm = clipboardManager()
            ?: throw VarlinkError.unavailable("clipboard")
        val cur = readCurrent(cm)
            ?: throw VarlinkError.permissionDenied("clipboard item is marked sensitive")
        return ClipboardIdl.GetReply(text = cur.first, mimeType = cur.second)
    }

    override fun set(params: ClipboardIdl.SetParams, call: CallContext): ClipboardIdl.SetReply {
        val cm = clipboardManager()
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
        emit: (ClipboardIdl.MonitorReply) -> Boolean,
    ) {
        val cm = clipboardManager()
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
                if (!emit(ClipboardIdl.MonitorReply(text = initial.first, mimeType = initial.second))) {
                    return
                }
            }
            while (!Thread.currentThread().isInterrupted) {
                val item = queue.take()
                if (!emit(ClipboardIdl.MonitorReply(text = item.first, mimeType = item.second))) {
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
