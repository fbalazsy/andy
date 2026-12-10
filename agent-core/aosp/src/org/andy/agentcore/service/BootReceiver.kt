package org.andy.agentcore.service

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.util.Log

/**
 * Starts AgentCoreService automatically in User 0 once boot completes.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        if (intent?.action == Intent.ACTION_BOOT_COMPLETED) {
            Log.i("AndyAgentCore", "BOOT_COMPLETED received; starting AgentCoreService in foreground")
            context.startForegroundService(Intent(context, AgentCoreService::class.java))
        }
    }
}
