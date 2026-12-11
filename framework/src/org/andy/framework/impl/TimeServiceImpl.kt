// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.app.AlarmManager
import android.content.Intent
import android.provider.AlarmClock
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.TimeIdl
import org.andy.framework.varlink.TimeService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class TimeServiceImpl(private val svc: AndyFrameworkService) : TimeService {
    override fun setTime(params: TimeIdl.SetTimeParams, call: CallContext): TimeIdl.SetTimeReply {
        val am = svc.getSystemService(AlarmManager::class.java)
            ?: throw VarlinkError.unavailable("alarm")
        runCatching {
            am.setTime(params.usec / 1000L)
        }.onFailure { e ->
            throw VarlinkError.permissionDenied(e.message ?: "setTime failed")
        }
        return TimeIdl.SetTimeReply()
    }

    override fun setAlarm(params: TimeIdl.SetAlarmParams, call: CallContext): TimeIdl.SetAlarmReply {
        if (params.hour !in 0L..23L) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "hour"))
        }
        if (params.minute !in 0L..59L) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "minute"))
        }
        val intent = Intent(AlarmClock.ACTION_SET_ALARM).apply {
            putExtra(AlarmClock.EXTRA_HOUR, params.hour.toInt())
            putExtra(AlarmClock.EXTRA_MINUTES, params.minute.toInt())
            putExtra(AlarmClock.EXTRA_MESSAGE, params.label?.ifBlank { null } ?: "andy")
            putExtra(AlarmClock.EXTRA_SKIP_UI, true)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        if (!svc.launchActivity(intent)) {
            throw VarlinkError.unavailable("alarm_clock")
        }
        return TimeIdl.SetAlarmReply()
    }
}
