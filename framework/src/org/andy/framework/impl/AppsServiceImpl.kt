// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.app.ActivityManager
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Canvas
import android.net.Uri
import android.util.Base64
import java.io.ByteArrayOutputStream
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.apps
import org.andy.framework.varlink.AppsIdl
import org.andy.framework.varlink.AppsService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.Policy
import org.andy.framework.varlink.VarlinkError

class AppsServiceImpl(private val svc: AndyFrameworkService) : AppsService {
    val hub = EventHub<AppsIdl.MonitorReply>()

    fun changed() = hub.publish { AppsIdl.MonitorReply(AppsIdl.Event(svc.apps())) }

    override fun list(params: AppsIdl.ListParams, call: CallContext): AppsIdl.ListReply =
        AppsIdl.ListReply(svc.apps())

    override fun launch(params: AppsIdl.LaunchParams, call: CallContext): AppsIdl.LaunchReply {
        val pkg = params.`package`.trim()
        val intent = svc.packageManager.getLaunchIntentForPackage(pkg)
            ?: throw VarlinkError(AppsIdl.ERROR_NOT_FOUND)
        if (!svc.launchActivity(intent)) {
            throw VarlinkError(AppsIdl.ERROR_NOT_FOUND)
        }
        return AppsIdl.LaunchReply()
    }

    override fun stop(params: AppsIdl.StopParams, call: CallContext): AppsIdl.StopReply {
        val pkg = params.`package`.trim()
        if (Policy.isProtected(pkg)) {
            throw VarlinkError(AppsIdl.ERROR_PROTECTED)
        }
        runCatching { svc.packageManager.getApplicationInfo(pkg, 0) }.getOrNull()
            ?: throw VarlinkError(AppsIdl.ERROR_NOT_FOUND)
        val am = svc.getSystemService(ActivityManager::class.java)
            ?: throw VarlinkError.unavailable("activity")
        runCatching {
            ActivityManager::class.java
                .getMethod("forceStopPackage", String::class.java)
                .invoke(am, pkg)
        }.getOrElse { throw VarlinkError.unavailable("activity") }
        return AppsIdl.StopReply()
    }

    override fun getIcon(params: AppsIdl.GetIconParams, call: CallContext): AppsIdl.GetIconReply {
        val pkg = params.`package`.trim()
        val drawable = runCatching { svc.packageManager.getApplicationIcon(pkg) }.getOrNull()
            ?: throw VarlinkError(AppsIdl.ERROR_NOT_FOUND)
        val size = (params.size?.toInt() ?: DEFAULT_ICON_SIZE).coerceIn(16, 512)
        val bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        val png = try {
            val canvas = Canvas(bmp)
            drawable.setBounds(0, 0, size, size)
            drawable.draw(canvas)
            val baos = ByteArrayOutputStream(8192)
            bmp.compress(Bitmap.CompressFormat.PNG, 100, baos)
            Base64.encodeToString(baos.toByteArray(), Base64.NO_WRAP)
        } finally {
            bmp.recycle()
        }
        return AppsIdl.GetIconReply(png = png)
    }

    override fun openUri(params: AppsIdl.OpenUriParams, call: CallContext): AppsIdl.OpenUriReply {
        val uriText = params.uri.trim()
        if (uriText.isEmpty()) throw VarlinkError(AppsIdl.ERROR_NOT_FOUND)
        val uri = Uri.parse(uriText)
        val mime = params.mimeType?.trim()?.takeIf { it.isNotEmpty() }
        val pkg = params.`package`?.trim()?.takeIf { it.isNotEmpty() }
        val intent = Intent(Intent.ACTION_VIEW).apply {
            if (mime != null) setDataAndType(uri, mime) else data = uri
            if (pkg != null) setPackage(pkg)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        if (!svc.launchActivity(intent)) {
            throw VarlinkError(AppsIdl.ERROR_NOT_FOUND)
        }
        return AppsIdl.OpenUriReply()
    }

    override fun monitor(
        params: AppsIdl.MonitorParams,
        call: CallContext,
        emit: (AppsIdl.MonitorReply) -> Boolean,
    ) {
        hub.stream(
            initial = { AppsIdl.MonitorReply(AppsIdl.Event(svc.apps())) },
            emit = emit,
        )
    }

    companion object {
        private const val DEFAULT_ICON_SIZE = 192
    }
}
