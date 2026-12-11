// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.ClipboardIdl
import org.andy.framework.varlink.ClipboardService
import org.andy.framework.varlink.VarlinkError

class ClipboardServiceImpl(private val svc: AndyFrameworkService) : ClipboardService {
    override fun get(params: ClipboardIdl.GetParams, call: CallContext): ClipboardIdl.GetReply {
        val cm = svc.getSystemService(ClipboardManager::class.java)
            ?: throw VarlinkError.unavailable("clipboard")
        val clip = cm.primaryClip ?: return ClipboardIdl.GetReply(text = null, mimeType = null)
        val desc = clip.description
        if (desc?.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE, false) == true) {
            throw VarlinkError.permissionDenied("clipboard item is marked sensitive")
        }
        if (clip.itemCount <= 0) {
            return ClipboardIdl.GetReply(text = null, mimeType = null)
        }
        val text = clip.getItemAt(0)?.coerceToText(svc)?.toString()
        val mimeType = if (desc != null && desc.mimeTypeCount > 0) desc.getMimeType(0) else null
        return ClipboardIdl.GetReply(text = text, mimeType = mimeType)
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
}
