// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.app.ActivityManager
import android.app.ActivityOptions
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Path as GfxPath
import android.graphics.RectF
import android.net.Uri
import android.util.Base64
import java.io.ByteArrayOutputStream
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.VirtualWindowManager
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
        val scale = size / 192f
        val bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        val png = try {
            val canvas = Canvas(bmp)
            val pad = 8f * scale
            val clipPath = GfxPath().apply {
                addRoundRect(
                    RectF(pad, pad, size - pad, size - pad),
                    38f * scale,
                    38f * scale,
                    GfxPath.Direction.CW,
                )
            }
            canvas.save()
            canvas.clipPath(clipPath)
            drawable.setBounds(pad.toInt(), pad.toInt(), (size - pad).toInt(), (size - pad).toInt())
            drawable.draw(canvas)
            canvas.restore()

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
        val requestedPkg = params.`package`?.trim()?.takeIf { it.isNotEmpty() }
        val intent = Intent(Intent.ACTION_VIEW).apply {
            if (mime != null) setDataAndType(uri, mime) else data = uri
            if (requestedPkg != null) setPackage(requestedPkg)
            addCategory(Intent.CATEGORY_BROWSABLE)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        val activeDisplay = requestedPkg?.let { VirtualWindowManager.activeDisplayId(it) }
        if (activeDisplay != null) {
            val opts = ActivityOptions.makeBasic().setLaunchDisplayId(activeDisplay).toBundle()
            if (runCatching { svc.startActivity(intent, opts); true }.getOrDefault(false)) {
                return AppsIdl.OpenUriReply(requestedPkg)
            }
        }
        if (!svc.launchActivity(intent)) {
            throw VarlinkError(AppsIdl.ERROR_NOT_FOUND)
        }
        val resolvedPkg = requestedPkg ?: runCatching {
            svc.packageManager.resolveActivity(intent, PackageManager.MATCH_DEFAULT_ONLY)
                ?.activityInfo?.packageName
                ?.takeIf { it.isNotEmpty() && it != "android" }
        }.getOrNull()
        return AppsIdl.OpenUriReply(resolvedPkg)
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
