package org.andy.framework.service

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log

/** Starts [AndyFrameworkService] in user 0 once boot completes. */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        if (intent?.action == Intent.ACTION_BOOT_COMPLETED) {
            Log.i(AndyFrameworkService.TAG, "BOOT_COMPLETED: starting framework service")
            context.startForegroundService(Intent(context, AndyFrameworkService::class.java))
        }
    }
}
