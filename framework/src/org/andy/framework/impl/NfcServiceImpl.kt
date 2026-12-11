// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.pm.PackageManager
import android.nfc.NfcAdapter
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.NfcIdl
import org.andy.framework.varlink.NfcService
import org.andy.framework.varlink.VarlinkError

/** Implements `org.andy.Nfc` on top of Android's [NfcAdapter]. */
class NfcServiceImpl(private val svc: AndyFrameworkService) : NfcService {

    override fun getState(params: NfcIdl.GetStateParams, call: CallContext): NfcIdl.GetStateReply {
        val nfc = runCatching { NfcAdapter.getDefaultAdapter(svc) }.getOrNull()
        val available = nfc != null || svc.packageManager.hasSystemFeature(PackageManager.FEATURE_NFC)
        val enabled = runCatching { nfc?.isEnabled == true }.getOrDefault(false)
        return NfcIdl.GetStateReply(available = available, enabled = enabled)
    }

    override fun setEnabled(params: NfcIdl.SetEnabledParams, call: CallContext): NfcIdl.SetEnabledReply {
        val nfc = runCatching { NfcAdapter.getDefaultAdapter(svc) }.getOrNull()
            ?: throw VarlinkError.unavailable("nfc")
        val ok = runCatching {
            val method = nfc.javaClass.getMethod(if (params.enabled) "enable" else "disable")
            (method.invoke(nfc) as? Boolean) ?: true
        }.getOrDefault(false)
        if (!ok) throw VarlinkError.unavailable("nfc")
        return NfcIdl.SetEnabledReply()
    }
}
