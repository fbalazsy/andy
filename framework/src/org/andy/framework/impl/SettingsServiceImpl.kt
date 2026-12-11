// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.provider.Settings
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.Policy
import org.andy.framework.varlink.SettingsIdl
import org.andy.framework.varlink.SettingsService
import org.andy.framework.varlink.VarlinkError

class SettingsServiceImpl(private val svc: AndyFrameworkService) : SettingsService {
    override fun get(params: SettingsIdl.GetParams, call: CallContext): SettingsIdl.GetReply {
        val value = runCatching {
            when (params.namespace) {
                SettingsIdl.Namespace.GLOBAL -> Settings.Global.getString(svc.contentResolver, params.key)
                SettingsIdl.Namespace.SECURE -> Settings.Secure.getString(svc.contentResolver, params.key)
                SettingsIdl.Namespace.SYSTEM -> Settings.System.getString(svc.contentResolver, params.key)
            }
        }.getOrElse { e ->
            throw VarlinkError.permissionDenied(e.message ?: "settings read failed")
        }
        return SettingsIdl.GetReply(value = value)
    }

    override fun set(params: SettingsIdl.SetParams, call: CallContext): SettingsIdl.SetReply {
        if (params.key.lowercase() in Policy.FORBIDDEN_SETTINGS) {
            throw VarlinkError(SettingsIdl.ERROR_FORBIDDEN)
        }
        runCatching {
            when (params.namespace) {
                SettingsIdl.Namespace.GLOBAL -> Settings.Global.putString(svc.contentResolver, params.key, params.value)
                SettingsIdl.Namespace.SECURE -> Settings.Secure.putString(svc.contentResolver, params.key, params.value)
                SettingsIdl.Namespace.SYSTEM -> Settings.System.putString(svc.contentResolver, params.key, params.value)
            }
        }.onFailure { e ->
            throw VarlinkError.permissionDenied(e.message ?: "settings write failed")
        }
        return SettingsIdl.SetReply()
    }
}
