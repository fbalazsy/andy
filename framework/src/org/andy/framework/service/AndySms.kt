package org.andy.framework.service

import android.app.Activity
import android.app.Service
import android.content.BroadcastReceiver
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.os.IBinder
import android.provider.Telephony
import android.telephony.SmsManager
import android.telephony.SubscriptionManager
import android.util.Log

/**
 * Components of the SMS role (`android.app.role.SMS`), without UI.
 *
 * Incoming messages are stored in `content://sms/inbox` and reported to the
 * session through org.andy.Telephony.Monitor, which andyd projects onto
 * ModemManager1.Modem.Messaging.
 */
class AndySmsDeliverReceiver : BroadcastReceiver() {
    companion object {
        private const val TAG = "AndySms"
    }

    override fun onReceive(context: Context?, intent: Intent?) {
        val ctx = context ?: return
        val action = intent?.action ?: return
        if (action != Telephony.Sms.Intents.SMS_DELIVER_ACTION &&
            action != Telephony.Sms.Intents.SMS_RECEIVED_ACTION
        ) {
            return
        }
        val msgs = runCatching { Telephony.Sms.Intents.getMessagesFromIntent(intent) }.getOrNull()
        if (msgs.isNullOrEmpty()) return

        val sender = msgs.firstOrNull()?.originatingAddress?.trim().orEmpty()
        val body = msgs.joinToString("") { it.messageBody.orEmpty() }
        val sentTs = msgs.firstOrNull()?.timestampMillis ?: 0L
        val nowMs = System.currentTimeMillis()
        val effectiveTs = if (sentTs > 0L) sentTs else nowMs

        if (action == Telephony.Sms.Intents.SMS_DELIVER_ACTION) {
            runCatching {
                val cv = ContentValues().apply {
                    put(Telephony.Sms.ADDRESS, sender)
                    put(Telephony.Sms.BODY, body)
                    put(Telephony.Sms.DATE, nowMs)
                    put(Telephony.Sms.DATE_SENT, effectiveTs)
                    put(Telephony.Sms.READ, 0)
                    put(Telephony.Sms.SEEN, 0)
                    put(Telephony.Sms.TYPE, Telephony.Sms.MESSAGE_TYPE_INBOX)
                }
                ctx.contentResolver.insert(Telephony.Sms.Inbox.CONTENT_URI, cv)
            }.onFailure {
                Log.w(TAG, "Could not persist incoming SMS to TelephonyProvider: ${it.message}")
            }
        }

        Log.i(TAG, "Incoming SMS via $action (len=${body.length})")
        AndyFrameworkService.onIncomingSms(ctx, sender, body, effectiveTs)
    }
}

class AndyMmsDeliverReceiver : BroadcastReceiver() {
    companion object {
        private const val TAG = "AndySms"
    }

    override fun onReceive(context: Context?, intent: Intent?) {
        if (intent?.action == Telephony.Sms.Intents.WAP_PUSH_DELIVER_ACTION) {
            Log.i(TAG, "Received WAP_PUSH_DELIVER (type=${intent.type ?: "unknown"})")
        }
    }
}

class AndyRespondViaMessageService : Service() {
    companion object {
        private const val TAG = "AndySms"
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == "android.intent.action.RESPOND_VIA_MESSAGE") {
            val number = intent.data?.schemeSpecificPart?.trim().orEmpty()
            val text = intent.getStringExtra(Intent.EXTRA_TEXT).orEmpty()
            if (number.isNotEmpty() && text.isNotEmpty()) {
                runCatching {
                    val base = getSystemService(SmsManager::class.java)
                    val subId = SubscriptionManager.getDefaultSmsSubscriptionId()
                    val smsMgr = if (base != null && subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
                        base.createForSubscriptionId(subId)
                    } else {
                        base
                    }
                    if (smsMgr != null) {
                        val parts = smsMgr.divideMessage(text)
                        if (parts.size > 1) {
                            smsMgr.sendMultipartTextMessage(number, null, parts, null, null)
                        } else {
                            smsMgr.sendTextMessage(number, null, text, null, null)
                        }
                        Log.i(TAG, "Sent RESPOND_VIA_MESSAGE SMS (len=${text.length})")
                    }
                }.onFailure {
                    Log.w(TAG, "RESPOND_VIA_MESSAGE send failed: ${it.message}")
                }
            }
        }
        stopSelf(startId)
        return START_NOT_STICKY
    }
}

/**
 * `ACTION_SENDTO` activity required for the SMS role. It has no UI
 * (`Theme.NoDisplay`) and finishes immediately; messages are written in the session.
 */
class AndySmsActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        finish()
    }
}
