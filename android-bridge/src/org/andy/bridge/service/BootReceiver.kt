package org.andy.bridge.service

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log

/**
 * Starts AndyBridgeService automatically in User 0 once boot completes.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        if (intent?.action == Intent.ACTION_BOOT_COMPLETED) {
            Log.i("AndyBridge", "BOOT_COMPLETED received; starting AndyBridgeService in foreground")
            context.startForegroundService(Intent(context, AndyBridgeService::class.java))
        }
    }
}
