// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.app.ActivityManager
import android.app.ActivityOptions
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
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

            drawAndroidBadge(canvas, scale)

            val baos = ByteArrayOutputStream(8192)
            bmp.compress(Bitmap.CompressFormat.PNG, 100, baos)
            Base64.encodeToString(baos.toByteArray(), Base64.NO_WRAP)
        } finally {
            bmp.recycle()
        }
        return AppsIdl.GetIconReply(png = png)
    }

    private fun drawAndroidBadge(canvas: Canvas, scale: Float) {
        val cx = 148f * scale
        val cy = 148f * scale
        val ringPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.parseColor("#1F1F28")
            style = Paint.Style.FILL
        }
        val greenPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.parseColor("#3DDC84")
            style = Paint.Style.FILL
        }
        val whiteFill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.WHITE
            style = Paint.Style.FILL
        }
        val whiteStroke = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.WHITE
            style = Paint.Style.STROKE
            strokeWidth = 4.2f * scale
            strokeCap = Paint.Cap.ROUND
        }
        canvas.drawCircle(cx, cy, 40f * scale, ringPaint)
        canvas.drawCircle(cx, cy, 34f * scale, greenPaint)
        canvas.drawLine(cx - 8f * scale, cy - 8f * scale, cx - 15f * scale, cy - 19f * scale, whiteStroke)
        canvas.drawLine(cx + 8f * scale, cy - 8f * scale, cx + 15f * scale, cy - 19f * scale, whiteStroke)
        val dome = RectF(cx - 19f * scale, cy - 12f * scale, cx + 19f * scale, cy + 24f * scale)
        canvas.drawArc(dome, 180f, 180f, true, whiteFill)
        canvas.drawCircle(cx - 7.5f * scale, cy - 1f * scale, 2.7f * scale, greenPaint)
        canvas.drawCircle(cx + 7.5f * scale, cy - 1f * scale, 2.7f * scale, greenPaint)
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
        val targetPkg = requestedPkg ?: resolveTargetPackageForUri(intent)
        if (targetPkg != null) {
            intent.setPackage(targetPkg)
            val activeDisplay = VirtualWindowManager.activeDisplayId(targetPkg)
            if (activeDisplay != null) {
                val opts = ActivityOptions.makeBasic().setLaunchDisplayId(activeDisplay).toBundle()
                val ok = runCatching { svc.startActivity(intent, opts); true }.getOrDefault(false)
                if (ok) return AppsIdl.OpenUriReply(targetPkg)
            }
            // Queue the ACTION_VIEW intent so VirtualWindowManager delivers it directly when the
            // session window opens for `targetPkg`.
            VirtualWindowManager.queuePendingIntent(targetPkg, intent)
            return AppsIdl.OpenUriReply(targetPkg)
        }
        if (!svc.launchActivity(intent)) {
            throw VarlinkError(AppsIdl.ERROR_NOT_FOUND)
        }
        return AppsIdl.OpenUriReply(null)
    }

    private fun resolveTargetPackageForUri(intent: Intent): String? {
        val pm = svc.packageManager
        val candidates = runCatching {
            pm.queryIntentActivities(intent, PackageManager.MATCH_DEFAULT_ONLY)
        }.getOrDefault(emptyList())
        if (candidates.isEmpty()) return null
        val browserPkgs = setOf(
            "com.android.chrome",
            "org.mozilla.firefox",
            "org.chromium.webview_shell",
            "com.android.browser",
        )
        return candidates.firstOrNull { ri ->
            val p = ri.activityInfo?.packageName
            !p.isNullOrEmpty() && p != "android" && p != "org.andy.surface" && p != svc.packageName && p !in browserPkgs
        }?.activityInfo?.packageName
            ?: candidates.firstOrNull { ri ->
                val p = ri.activityInfo?.packageName
                !p.isNullOrEmpty() && p != "android" && p != "org.andy.surface" && p != svc.packageName
            }?.activityInfo?.packageName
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
