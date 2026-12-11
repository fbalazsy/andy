// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.app.WallpaperManager
import android.graphics.BitmapFactory
import android.provider.Settings
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.THEME_ACCENT_SETTING
import org.andy.framework.service.THEME_SETTING
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.ThemeIdl
import org.andy.framework.varlink.ThemeService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class ThemeServiceImpl(private val svc: AndyFrameworkService) : ThemeService {
    override fun setWallpaper(params: ThemeIdl.SetWallpaperParams, call: CallContext): ThemeIdl.SetWallpaperReply {
        val file = StorageServiceImpl.resolveAllowedFile(params.path)
            ?: throw VarlinkError.permissionDenied("path denied: ${params.path}")
        val bmp = BitmapFactory.decodeFile(file.path)
            ?: throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "path"))
        try {
            runCatching {
                WallpaperManager.getInstance(svc).setBitmap(bmp)
            }.onFailure { e ->
                throw VarlinkError.unavailable(e.message ?: "wallpaper failed")
            }
        } finally {
            bmp.recycle()
        }
        return ThemeIdl.SetWallpaperReply()
    }

    override fun apply(params: ThemeIdl.ApplyParams, call: CallContext): ThemeIdl.ApplyReply {
        runCatching {
            Settings.Secure.putString(svc.contentResolver, THEME_SETTING, params.name)
            params.accent?.let { Settings.Secure.putString(svc.contentResolver, THEME_ACCENT_SETTING, it) }
        }.onFailure { e ->
            throw VarlinkError.permissionDenied(e.message ?: "theme update failed")
        }
        return ThemeIdl.ApplyReply()
    }
}
