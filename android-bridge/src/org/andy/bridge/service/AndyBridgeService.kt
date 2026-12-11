package org.andy.bridge.service

import android.Manifest
import android.app.ActivityManager
import android.app.AppOpsManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.app.WallpaperManager
import android.content.pm.ServiceInfo
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.database.ContentObserver
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Path as GfxPath
import android.graphics.RectF
import android.util.Base64
import java.io.ByteArrayOutputStream
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.media.AudioManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.LocalServerSocket
import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.TetheringManager
import android.net.Uri
import org.andy.bridge.ui.Tier2BiometricApprovalActivity
import android.net.wifi.WifiConfiguration
import android.net.wifi.WifiInfo
import android.net.wifi.WifiManager
import android.os.BatteryManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.os.Process
import android.telecom.TelecomManager
import android.telephony.ServiceState
import android.telephony.SignalStrength
import android.telephony.SmsManager
import android.telephony.SmsMessage
import android.telephony.SubscriptionManager
import android.telephony.TelephonyCallback
import android.telephony.TelephonyDisplayInfo
import android.telephony.TelephonyManager
import android.provider.AlarmClock
import android.provider.CalendarContract
import android.provider.ContactsContract
import android.provider.Settings
import android.provider.Telephony
import android.system.Os
import android.util.Log
import android.view.KeyEvent
import org.json.JSONArray
import org.json.JSONObject
import java.io.BufferedReader
import java.io.BufferedWriter
import java.io.File
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.net.URLEncoder
import java.nio.file.Files
import java.nio.file.Path
import java.time.Instant
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/**
 * Platform-signed privileged system service (/system_ext/priv-app/AndyBridge).
 * Pure AOSP 16/17 Kotlin implementation with ZERO third-party Maven dependencies so Soong builds cleanly.
 *
 * Unified CLI/MCP Capability Broker exposing Android Binder APIs strictly over AF_UNIX with
 * kernel SO_PEERCRED UID verification + SELinux MAC isolation (zero TCP/HTTP loopback surface):
 *   - Filesystem AF_UNIX LocalServerSocket ("/data/andy/run/mcp.sock")
 *   - Abstract AF_UNIX LocalServerSocket ("andy_mcp")
 *
 * Invariants:
 *   - Zero root/su, ADB_ENABLED stays 0, enabled AccessibilityServices stays empty.
 *   - Strictly User 0 (no INTERACT_ACROSS_USERS in privapp-permissions).
 *   - Sensitive banking/password packages guarded against raw UI scraping & OTP leaks.
 */
class AndyBridgeService : Service() {
    companion object {
        internal const val TAG = "AndyBridge"
        const val SOCKET_NAME = "andy_mcp"
        const val UNIX_SOCKET_PATH = "/data/andy/run/mcp.sock"
        const val DEFAULT_ARCH_UID = 10500
        internal val FORBIDDEN_SETTINGS_KEYS = setOf(
            "adb_enabled",
            "adb_wifi_enabled",
            "development_settings_enabled",
            "verifier_verify_adb_installs",
            "enabled_accessibility_services",
            "accessibility_enabled",
            "touch_exploration_enabled",
            "default_input_method",
            "enabled_input_methods",
            "enabled_notification_listeners",
            "install_non_market_apps",
            "device_provisioned",
        )
        internal val PROTECTED_PREFIXES = setOf(
            // SBA banking & payments
            "com.example.bank.",
            "com.example.bank.",
            "com.example.bank2.",
            "com.example.bank3.",
            "com.example.bank4.",
            "com.example.bank5.",
            "com.example.bank6.",
            "com.revolut.",
            "com.paypal.android.",
            "com.google.android.apps.walletnfcrel",
            // SBA eGov / eID / health insurance
            "com.example.egov",
            "com.example.eid.",
            "com.example.esign.",
            "com.example.health",
            // Enterprise MFA / MDM / Authenticator apps (incl. PingID prod. prefix)
            "prod.com.pingidentity.",
            "com.pingidentity.",
            "com.google.android.apps.authenticator2",
            "com.github.android",
            "com.microsoft.windowsintune.",
            "com.azure.authenticator",
            "com.okta.android.auth",
            "com.duosecurity.",
            "com.authy.authy",
            "com.beemdevelopment.aegis",
            "org.fedorahosted.freeotp",
            // Password managers & Android biometrics
            "com.bitwarden.",
            "com.x8bit.bitwarden",
            "com.kunzisoft.keepass",
            "com.onepassword.",
            "com.android.settings.biometrics",
        )
        private val OTP_PATTERNS = listOf(
            Regex("""(?i)\b(otp|kod|kód|code|pin|overovac[ií]|autoriza[cč]n[yý]|heslo|password)\b[^\n]{0,24}\b([0-9]{4,8})\b"""),
            Regex("""(?i)\b([0-9]{4,8})\b[^\n]{0,20}\b(otp|kod|kód|code|verification|overovac)\b"""),
        )

        @Volatile
        private var activeService: AndyBridgeService? = null
        private val smsLock = Any()
        private val pendingIncomingSms = ArrayDeque<JSONObject>()
        private val recentSmsDedupe = LinkedHashMap<String, Long>()

        fun onIncomingSms(context: Context, sender: String, body: String, timestampMs: Long) {
            if (sender.isBlank() && body.isBlank()) return
            val nowMs = System.currentTimeMillis()
            val effectiveTs = if (timestampMs > 0L) timestampMs else nowMs
            val key = "$sender\u0000$body"
            val smsObj: JSONObject
            synchronized(smsLock) {
                val it = recentSmsDedupe.entries.iterator()
                while (it.hasNext()) {
                    if (nowMs - it.next().value > 15_000L) it.remove()
                }
                val prev = recentSmsDedupe[key]
                if (prev != null && nowMs - prev <= 15_000L) {
                    return
                }
                recentSmsDedupe[key] = nowMs
                smsObj = JSONObject()
                    .put("number", sender)
                    .put("text", body)
                    .put("timestamp", Instant.ofEpochMilli(effectiveTs).toString())
                val svc = activeService
                if (svc == null || !svc.hasSubscribers()) {
                    if (pendingIncomingSms.size >= 64) pendingIncomingSms.removeFirst()
                    pendingIncomingSms.addLast(smsObj)
                    if (svc == null) {
                        runCatching {
                            context.startForegroundService(Intent(context, AndyBridgeService::class.java))
                        }
                    }
                    return
                }
            }
            activeService?.enqueueSmsBroadcast(smsObj)
        }
    }

    private class EventSubscriber(
        private val writer: BufferedWriter,
        private val writeLock: Any,
        private val onFailure: () -> Unit,
    ) {
        fun sendLine(line: String) {
            synchronized(writeLock) {
                try {
                    writer.write(line)
                    writer.newLine()
                    writer.flush()
                } catch (_: Exception) {
                    onFailure()
                }
            }
        }
    }

    internal val executor = Executors.newCachedThreadPool()
    internal val auditLog = CopyOnWriteArrayList<JSONObject>()
    private val subscribers = CopyOnWriteArrayList<EventSubscriber>()
    internal val trackedNotifications = CopyOnWriteArrayList<JSONObject>()
    private val eventSeq = AtomicLong(0)
    internal val localNotifSeq = AtomicInteger(1)
    @Volatile private var running = false
    private var localServer: LocalServerSocket? = null
    private var unixFilesystemServer: LocalServerSocket? = null
    private var audioBridge: AndyAudioFifoBridge? = null
    internal var orientationBridge: AndyOrientationBridge? = null
    private var stateReceiver: BroadcastReceiver? = null
    private var packageReceiver: BroadcastReceiver? = null
    private var brightnessObserver: ContentObserver? = null
    private var smsInboxObserver: ContentObserver? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var wifiNetworkCallback: ConnectivityManager.NetworkCallback? = null
    private var telephonyCallback: TelephonyCallback? = null
    private var telephonyCallbackManager: TelephonyManager? = null
    private var torchCallback: CameraManager.TorchCallback? = null
    @Volatile internal var activeWifiNetwork: Network? = null
    @Volatile internal var lastWifiInfo: WifiInfo? = null
    @Volatile internal var lastWifiValidated: Boolean = false
    @Volatile internal var lastWifiIp: String = ""
    @Volatile internal var lastSignalLevel: Int = -1
    @Volatile internal var lastServiceState: ServiceState? = null
    @Volatile internal var lastDisplayInfo: TelephonyDisplayInfo? = null
    @Volatile internal var lastDataState: Int = TelephonyManager.DATA_UNKNOWN
    @Volatile internal var torchCameraId: String? = null
    @Volatile internal var torchEnabled: Boolean = false
    @Volatile internal var torchAvailable: Boolean = false
    @Volatile private var surfaceHostLauncher: Messenger? = null
    @Volatile private var lastDisplayTransform: Int = 0
    private val serviceMessenger = Messenger(Handler(Looper.getMainLooper()) { msg ->
        if (msg.what == 1 && msg.replyTo != null) {
            surfaceHostLauncher = msg.replyTo
            Log.i(TAG, "Registered top-app launch proxy Messenger from AndySurfaceHost")
            val tr = lastDisplayTransform
            if (tr != 0) {
                runCatching { msg.replyTo.send(Message.obtain(null, 3, tr, 0)) }
            }
            true
        } else {
            false
        }
    })

    internal fun setSurfaceHostDisplayTransform(transform: Int): Boolean {
        val tr = transform and 3
        lastDisplayTransform = tr
        val proxy = surfaceHostLauncher ?: return false
        return runCatching {
            proxy.send(Message.obtain(null, 3, tr, 0))
            true
        }.getOrDefault(false)
    }

    internal fun launchActivitySafely(intent: Intent, options: Bundle? = null): Boolean {
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        val proxy = surfaceHostLauncher
        if (proxy != null) {
            val sent = runCatching {
                val msg = Message.obtain(null, 2).apply {
                    data = Bundle().apply {
                        putParcelable("intent", intent)
                        if (options != null) putBundle("options", options)
                    }
                }
                proxy.send(msg)
                true
            }.getOrDefault(false)
            if (sent) {
                return true
            }
            surfaceHostLauncher = null
        }
        return runCatching {
            if (options != null) {
                startActivity(intent, options)
            } else {
                startActivity(intent)
            }
            true
        }.onFailure {
            Log.w(TAG, "Direct startActivity failed for ${intent.`package` ?: intent.action}: ${it.message}")
        }.getOrDefault(false)
    }

    override fun onCreate() {
        super.onCreate()
        startForegroundBrokerNotification()
        running = true
        activeService = this
        ensurePhantomProcessKillerDisabled()
        ensureLinuxContainerNetworkingAllowed()
        ensureCameraRuntimePermissions()
        ensureNotificationListenerEnabled()
        ensureDefaultDialerRole()
        ensureDefaultSmsRole()
        // Clear any stale Android 15/16 implicit ZenRule (ZEN_MODE_NO_INTERRUPTIONS) on startup
        // so media/ring streams are never held muted across reboots.
        runCatching {
            val nm = getSystemService(NotificationManager::class.java)
            if (nm != null && nm.currentInterruptionFilter != NotificationManager.INTERRUPTION_FILTER_ALL) {
                nm.setInterruptionFilter(NotificationManager.INTERRUPTION_FILTER_ALL)
            }
        }
        executor.execute {
            runCatching { Thread.sleep(3000L) }
            signalModemUiReady()
            ensureCarrierSmsOver3gppFallback()
            logSimSmsDiagnostics()
        }
        AndyNotificationListenerService.onChangedCallback = {
            if (running) {
                executor.execute {
                    broadcastPhoneEvent("notifications_changed", buildNotificationsJson())
                }
            }
        }
        AndyInCallService.stateChangeListener = {
            if (running) {
                executor.execute {
                    broadcastPhoneEvent("modem_changed", buildModemJson())
                }
            }
        }
        audioBridge = AndyAudioFifoBridge(this).also { it.start() }
        orientationBridge = AndyOrientationBridge(
            context = this,
            onPhysicalOrientationChanged = { sensorJson ->
                if (running) {
                    executor.execute {
                        broadcastPhoneEvent("orientation_changed", sensorJson)
                    }
                }
            },
            onAppOrientationChanged = { pkg, hint, rawOrientation ->
                if (running) {
                    executor.execute {
                        broadcastPhoneEvent(
                            "app_orientation_changed",
                            JSONObject()
                                .put("package", pkg)
                                .put("appId", "andy-android-$pkg")
                                .put("hint", hint)
                                .put("rawOrientation", rawOrientation),
                        )
                    }
                }
            },
        ).also { it.start() }
        registerSystemObservers()
        executor.execute { runUnixFilesystemSocketServer() }
        executor.execute { runLocalSocketServer() }
        Log.i(TAG, "AndyBridgeService started (unix=$UNIX_SOCKET_PATH, abstract=$SOCKET_NAME, audio=FIFO, SO_PEERCRED enforced)")
    }

    private fun ensurePhantomProcessKillerDisabled() {
        runCatching {
            Settings.Global.putString(contentResolver, "settings_enable_monitor_phantom_procs", "false")
        }.onFailure {
            Log.w(TAG, "Could not disable settings_enable_monitor_phantom_procs: ${it.message}")
        }
        runCatching {
            val dc = Class.forName("android.provider.DeviceConfig")
            val setProp = dc.getMethod(
                "setProperty",
                String::class.java,
                String::class.java,
                String::class.java,
                Boolean::class.javaPrimitiveType,
            )
            setProp.invoke(null, "activity_manager", "max_phantom_processes", "2147483647", false)
            Log.i(TAG, "Disabled Android PhantomProcessList cap (max_phantom_processes=2147483647)")
        }.onFailure {
            Log.w(TAG, "Could not set DeviceConfig max_phantom_processes: ${it.message}")
        }
    }

    private fun ensureLinuxContainerNetworkingAllowed() {
        runCatching {
            val cm = getSystemService(ConnectivityManager::class.java) ?: return
            val setRule = cm.javaClass.getMethod(
                "setUidFirewallRule",
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
                Int::class.javaPrimitiveType,
            )
            // Allow Linux container UID (10500) across Android eBPF allowlist chains:
            // 1=DOZABLE, 3=POWERSAVE, 4=RESTRICTED (per-app network gate), 5=LOW_POWER_STANDBY, 6=BACKGROUND
            for (chain in intArrayOf(1, 3, 4, 5, 6)) {
                runCatching {
                    setRule.invoke(cm, chain, DEFAULT_ARCH_UID, 1) // 1 = FIREWALL_RULE_ALLOW
                }
            }
            Log.i(TAG, "Allowed Linux container UID $DEFAULT_ARCH_UID in eBPF firewall allowlist chains")
        }.onFailure {
            Log.w(TAG, "Could not configure eBPF UID firewall rules for $DEFAULT_ARCH_UID: ${it.message}")
        }
    }

    private fun ensureCameraRuntimePermissions() {
        val user = Process.myUserHandle()
        val pm = packageManager
        val grantMethod = runCatching {
            pm.javaClass.getMethod(
                "grantRuntimePermission",
                String::class.java,
                String::class.java,
                android.os.UserHandle::class.java,
            )
        }.getOrNull()
        for (pkg in listOf(packageName, "com.android.camera2")) {
            for (perm in listOf(
                Manifest.permission.CAMERA,
                Manifest.permission.RECORD_AUDIO,
                Manifest.permission.CALL_PHONE,
                Manifest.permission.READ_PHONE_STATE,
                Manifest.permission.SEND_SMS,
                Manifest.permission.RECEIVE_SMS,
                Manifest.permission.READ_SMS,
                Manifest.permission.RECEIVE_MMS,
                Manifest.permission.RECEIVE_WAP_PUSH,
                Manifest.permission.ANSWER_PHONE_CALLS,
                Manifest.permission.ACCESS_FINE_LOCATION,
                Manifest.permission.ACCESS_COARSE_LOCATION,
            )) {
                runCatching {
                    grantMethod?.invoke(pm, pkg, perm, user)
                }
            }
        }
        runCatching {
            val appOps = getSystemService(AppOpsManager::class.java)
            AppOpsManager::class.java
                .getMethod("setUidMode", String::class.java, Int::class.javaPrimitiveType, Int::class.javaPrimitiveType)
                .invoke(appOps, AppOpsManager.OPSTR_CAMERA, Process.myUid(), AppOpsManager.MODE_ALLOWED)
        }
    }

    private fun ensureNotificationListenerEnabled() {
        runCatching {
            val component = "org.andy.bridge/org.andy.bridge.service.AndyNotificationListenerService"
            val current = Settings.Secure.getString(contentResolver, "enabled_notification_listeners") ?: ""
            val entries = current.split(":").filter { it.isNotBlank() }.toMutableSet()
            if (entries.add(component)) {
                Settings.Secure.putString(
                    contentResolver,
                    "enabled_notification_listeners",
                    entries.joinToString(":"),
                )
            }
        }.onFailure {
            Log.w(TAG, "Could not auto-register AndyNotificationListenerService: ${it.message}")
        }
    }

    private fun ensureDefaultDialerRole() {
        runCatching {
            val rm = getSystemService(android.app.role.RoleManager::class.java)
            if (rm != null) {
                val addMethod = rm.javaClass.getMethod(
                    "addRoleHolderAsUser",
                    String::class.java,
                    String::class.java,
                    Int::class.javaPrimitiveType,
                    android.os.UserHandle::class.java,
                    java.util.concurrent.Executor::class.java,
                    java.util.function.Consumer::class.java,
                )
                val cb = java.util.function.Consumer<Boolean> { ok ->
                    Log.i(TAG, "Assigned ROLE_DIALER to $packageName (headless AndyInCallService): ok=$ok")
                }
                addMethod.invoke(rm, android.app.role.RoleManager.ROLE_DIALER, packageName, 0, Process.myUserHandle(), executor, cb)
            }
        }.onFailure {
            Log.w(TAG, "RoleManager ROLE_DIALER assignment fallback: ${it.message}")
        }
        runCatching {
            Settings.Secure.putString(contentResolver, "dialer_default_application", packageName)
        }
    }

    private fun ensureDefaultSmsRole() {
        runCatching {
            val rm = getSystemService(android.app.role.RoleManager::class.java)
            if (rm != null) {
                val addMethod = rm.javaClass.getMethod(
                    "addRoleHolderAsUser",
                    String::class.java,
                    String::class.java,
                    Int::class.javaPrimitiveType,
                    android.os.UserHandle::class.java,
                    java.util.concurrent.Executor::class.java,
                    java.util.function.Consumer::class.java,
                )
                val cb = java.util.function.Consumer<Boolean> { ok ->
                    Log.i(TAG, "Assigned ROLE_SMS to $packageName (headless AndySmsDeliverReceiver): ok=$ok")
                }
                addMethod.invoke(rm, android.app.role.RoleManager.ROLE_SMS, packageName, 0, Process.myUserHandle(), executor, cb)
            }
        }.onFailure {
            Log.w(TAG, "RoleManager ROLE_SMS assignment fallback: ${it.message}")
        }
        runCatching {
            Settings.Secure.putString(contentResolver, "sms_default_application", packageName)
        }
    }

    /**
     * Signal radio OEM hook tunnel (`QCRIL_EVT_HOOK_SET_ATEL_UI_STATUS = 0x8001A`, payload `1`)
     * on platforms that ship `com.qualcomm.qcrilmsgtunnel`. When modem power-on optimization is
     * enabled, the RIL buffers incoming MT SMS until the UI-ready hook is acknowledged.
     */
    private fun signalModemUiReady() {
        runCatching {
            val intent = android.content.Intent().apply {
                component = android.content.ComponentName(
                    "com.qualcomm.qcrilmsgtunnel",
                    "com.qualcomm.qcrilmsgtunnel.QcrilMsgTunnelService",
                )
            }
            if (packageManager.resolveService(intent, 0) == null) {
                return
            }
            val conn = object : android.content.ServiceConnection {
                override fun onServiceConnected(
                    name: android.content.ComponentName?,
                    service: android.os.IBinder?,
                ) {
                    if (service == null) return
                    executor.execute {
                        try {
                            val req = java.nio.ByteBuffer.allocate(17)
                                .order(java.nio.ByteOrder.LITTLE_ENDIAN)
                                .put("QOEMHOOK".toByteArray(Charsets.US_ASCII))
                                .putInt(0x0008001A)
                                .putInt(1)
                                .put(1.toByte())
                                .array()
                            val descriptor = "com.qualcomm.qcrilmsgtunnel.IQcrilMsgTunnel"
                            for (slot in 0..1) {
                                val data = android.os.Parcel.obtain()
                                val reply = android.os.Parcel.obtain()
                                try {
                                    data.writeInterfaceToken(descriptor)
                                    data.writeByteArray(req)
                                    data.writeInt(256)
                                    data.writeInt(slot)
                                    service.transact(android.os.IBinder.FIRST_CALL_TRANSACTION, data, reply, 0)
                                    reply.readException()
                                    val rc = reply.readInt()
                                    Log.i(TAG, "signalModemUiReady: slot=$slot SET_ATEL_UI_STATUS(1) rc=$rc")
                                } catch (t: Throwable) {
                                    Log.w(TAG, "signalModemUiReady: slot=$slot failed: ${t.message}")
                                } finally {
                                    data.recycle()
                                    reply.recycle()
                                }
                            }
                        } finally {
                            runCatching { unbindService(this) }
                        }
                    }
                }

                override fun onServiceDisconnected(name: android.content.ComponentName?) {}
            }
            bindService(intent, conn, android.content.Context.BIND_AUTO_CREATE)
        }.onFailure {
            Log.w(TAG, "signalModemUiReady skipped: ${it.message}")
        }
    }

    /**
     * On carriers where VoLTE is not carrier-provisioned (`carrier_volte_provisioned_bool=false`)
     * but the default CarrierConfig leaves `imssms.sms_over_ims_supported_bool=true`, IMS can
     * advertise SMS-over-IP (`+g.3gpp.smsip`) and stall incoming 3GPP SMS on the carrier SMSC.
     * Override `imssms.sms_over_ims_supported_bool=false` for that subscription so incoming SMS
     * route cleanly over 3GPP CS/SGs while keeping VoLTE voice intact.
     */
    private fun ensureCarrierSmsOver3gppFallback() {
        runCatching {
            val ccm = getSystemService(android.telephony.CarrierConfigManager::class.java) ?: return
            val subId = SubscriptionManager.getDefaultSmsSubscriptionId()
                .takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
                ?: SubscriptionManager.getDefaultVoiceSubscriptionId()
                .takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
                ?: return
            val cfg = ccm.getConfigForSubId(subId) ?: return
            val volteProvisioned = cfg.getBoolean("carrier_volte_provisioned_bool", false)
            val smsOverIms = cfg.getBoolean("imssms.sms_over_ims_supported_bool", false)
            if (!volteProvisioned && smsOverIms) {
                val override = android.os.PersistableBundle().apply {
                    putBoolean("imssms.sms_over_ims_supported_bool", false)
                }
                val m = ccm.javaClass.getMethod(
                    "overrideConfig",
                    Int::class.javaPrimitiveType,
                    android.os.PersistableBundle::class.java,
                    Boolean::class.javaPrimitiveType,
                )
                m.invoke(ccm, subId, override, true)
                Log.i(TAG, "Disabled unprovisioned SMS-over-IMS for subId=$subId (routing SMS over 3GPP CS/SGs)")
            }
        }.onFailure {
            Log.w(TAG, "ensureCarrierSmsOver3gppFallback skipped: ${it.message}")
        }
    }

    private fun hasSubscribers(): Boolean = subscribers.isNotEmpty()

    private fun enqueueSmsBroadcast(smsObj: JSONObject) {
        executor.execute {
            // Wake/unfreeze Linux container if screen is off so andyd + omatel-agent
            // receive incoming SMS immediately instead of waiting for next screen-on.
            runCatching {
                android.net.LocalSocket().use { sock ->
                    sock.connect(
                        android.net.LocalSocketAddress(
                            "/data/andy/run/linuxd.sock",
                            android.net.LocalSocketAddress.Namespace.FILESYSTEM,
                        ),
                    )
                    sock.outputStream.write("{\"cmd\":\"screen_on\"}\n".toByteArray())
                    sock.outputStream.flush()
                }
            }
            broadcastPhoneEvent("sms_received", smsObj)
        }
    }

    private fun flushPendingIncomingSms() {
        val queued = mutableListOf<JSONObject>()
        synchronized(smsLock) {
            while (pendingIncomingSms.isNotEmpty()) {
                queued.add(pendingIncomingSms.removeFirst())
            }
        }
        executor.execute {
            for (smsObj in queued) {
                broadcastPhoneEvent("sms_received", smsObj)
            }
            replayUnreadInboxSms()
        }
    }

    /**
     * Replays any unread rows in `content://sms/inbox` (`read=0`) to connected Linux
     * subscribers and marks them `read=1` once handed off, guaranteeing zero lost SMS
     * across process restarts, early boot, or alternate TelephonyProvider insertion paths.
     */
    private fun replayUnreadInboxSms() {
        if (!hasSubscribers()) return
        runCatching {
            val cols = arrayOf(
                Telephony.Sms._ID,
                Telephony.Sms.ADDRESS,
                Telephony.Sms.BODY,
                Telephony.Sms.DATE,
            )
            val idsToMark = mutableListOf<Long>()
            contentResolver.query(
                Telephony.Sms.Inbox.CONTENT_URI,
                cols,
                "${Telephony.Sms.READ} = 0",
                null,
                "${Telephony.Sms.DATE} ASC",
            )?.use { cur ->
                val idIdx = cur.getColumnIndexOrThrow(Telephony.Sms._ID)
                val addrIdx = cur.getColumnIndexOrThrow(Telephony.Sms.ADDRESS)
                val bodyIdx = cur.getColumnIndexOrThrow(Telephony.Sms.BODY)
                val dateIdx = cur.getColumnIndexOrThrow(Telephony.Sms.DATE)
                while (cur.moveToNext()) {
                    val rowId = cur.getLong(idIdx)
                    val sender = cur.getString(addrIdx)?.trim().orEmpty()
                    val body = cur.getString(bodyIdx).orEmpty()
                    val ts = cur.getLong(dateIdx)
                    if (sender.isNotEmpty() || body.isNotEmpty()) {
                        onIncomingSms(this, sender, body, ts)
                    }
                    idsToMark.add(rowId)
                }
            }
            for (rowId in idsToMark) {
                val cv = android.content.ContentValues().apply {
                    put(Telephony.Sms.READ, 1)
                    put(Telephony.Sms.SEEN, 1)
                }
                contentResolver.update(
                    Telephony.Sms.Inbox.CONTENT_URI,
                    cv,
                    "${Telephony.Sms._ID} = ?",
                    arrayOf(rowId.toString()),
                )
            }
        }.onFailure {
            Log.w(TAG, "replayUnreadInboxSms failed: ${it.message}")
        }
    }

    private fun startForegroundBrokerNotification() {
        runCatching {
            val channelId = "andy_agent_core"
            val nm = getSystemService(NotificationManager::class.java)
            nm?.createNotificationChannel(
                NotificationChannel(channelId, "Andy System Bridge", NotificationManager.IMPORTANCE_MIN).apply {
                    setShowBadge(false)
                },
            )
            val notif = Notification.Builder(this, channelId)
                .setContentTitle("Andy bridge active")
                .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
                .setOngoing(true)
                .build()
            val types = ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE or
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA or
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            runCatching {
                startForeground(1001, notif, types)
            }.onFailure {
                runCatching {
                    startForeground(
                        1001,
                        notif,
                        ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE or ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA,
                    )
                }.onFailure {
                    startForeground(1001, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
                }
            }
        }.onFailure {
            Log.w(TAG, "startForeground skipped: ${it.message}")
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startForegroundBrokerNotification()
        ensureLinuxContainerNetworkingAllowed()
        return START_STICKY
    }

    override fun onBind(intent: Intent?): IBinder = serviceMessenger.binder

    override fun onDestroy() {
        running = false
        if (activeService === this) activeService = null
        AndyNotificationListenerService.onChangedCallback = null
        runCatching { audioBridge?.stop() }
        audioBridge = null
        runCatching { orientationBridge?.stop() }
        orientationBridge = null
        unregisterSystemObservers()
        subscribers.clear()
        runCatching { unixFilesystemServer?.close() }
        runCatching { Files.deleteIfExists(Path.of(UNIX_SOCKET_PATH)) }
        runCatching { localServer?.close() }
        executor.shutdownNow()
        super.onDestroy()
    }

    private fun registerSystemObservers() {
        // 100% event-driven system state broadcasts (zero polling timers).
        val sysReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                val action = intent?.action ?: return
                executor.execute {
                    when (action) {
                        Intent.ACTION_SCREEN_OFF ->
                            orientationBridge?.setScreenAwake(false)
                        Intent.ACTION_SCREEN_ON ->
                            orientationBridge?.setScreenAwake(true)
                        Intent.ACTION_BATTERY_CHANGED ->
                            broadcastPhoneEvent("battery_changed", buildBatteryJson(intent))
                        WifiManager.WIFI_STATE_CHANGED_ACTION,
                        WifiManager.NETWORK_STATE_CHANGED_ACTION,
                        WifiManager.RSSI_CHANGED_ACTION,
                        WifiManager.SCAN_RESULTS_AVAILABLE_ACTION,
                        "android.net.wifi.WIFI_AP_STATE_CHANGED" ->
                            broadcastPhoneEvent("wifi_changed", buildWifiJson())
                        Intent.ACTION_AIRPLANE_MODE_CHANGED -> {
                            broadcastPhoneEvent("modem_changed", buildModemJson())
                            broadcastPhoneEvent("wifi_changed", buildWifiJson())
                        }
                        BluetoothAdapter.ACTION_STATE_CHANGED,
                        BluetoothAdapter.ACTION_DISCOVERY_STARTED,
                        BluetoothAdapter.ACTION_DISCOVERY_FINISHED,
                        BluetoothDevice.ACTION_BOND_STATE_CHANGED,
                        BluetoothDevice.ACTION_ACL_CONNECTED,
                        BluetoothDevice.ACTION_ACL_DISCONNECTED ->
                            broadcastPhoneEvent("bluetooth_changed", buildBluetoothJson())
                        TelephonyManager.ACTION_PHONE_STATE_CHANGED -> {
                            @Suppress("DEPRECATION")
                            val num = intent.getStringExtra(TelephonyManager.EXTRA_INCOMING_NUMBER) ?: ""
                            broadcastPhoneEvent("modem_changed", buildModemJson(num))
                        }
                        "android.intent.action.SIM_STATE_CHANGED",
                        "android.intent.action.ACTION_DEFAULT_DATA_SUBSCRIPTION_CHANGED",
                        SubscriptionManager.ACTION_DEFAULT_SUBSCRIPTION_CHANGED -> {
                            registerTelephonyObserver()
                            broadcastPhoneEvent("modem_changed", buildModemJson())
                        }
                        Telephony.Sms.Intents.SMS_RECEIVED_ACTION -> {
                            val msgs = runCatching { Telephony.Sms.Intents.getMessagesFromIntent(intent) }.getOrNull()
                            if (!msgs.isNullOrEmpty()) {
                                val sender = msgs.firstOrNull()?.originatingAddress?.trim() ?: ""
                                val body = msgs.joinToString("") { it.messageBody ?: "" }
                                val tsMs = msgs.firstOrNull()?.timestampMillis ?: System.currentTimeMillis()
                                onIncomingSms(this@AndyBridgeService, sender, body, tsMs)
                            }
                        }
                    }
                }
            }
        }
        val sysFilter = IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_SCREEN_ON)
            addAction(Intent.ACTION_BATTERY_CHANGED)
            addAction(WifiManager.WIFI_STATE_CHANGED_ACTION)
            addAction(WifiManager.NETWORK_STATE_CHANGED_ACTION)
            addAction(WifiManager.RSSI_CHANGED_ACTION)
            addAction(WifiManager.SCAN_RESULTS_AVAILABLE_ACTION)
            addAction("android.net.wifi.WIFI_AP_STATE_CHANGED")
            addAction(Intent.ACTION_AIRPLANE_MODE_CHANGED)
            addAction(BluetoothAdapter.ACTION_STATE_CHANGED)
            addAction(BluetoothAdapter.ACTION_DISCOVERY_STARTED)
            addAction(BluetoothAdapter.ACTION_DISCOVERY_FINISHED)
            addAction(BluetoothDevice.ACTION_BOND_STATE_CHANGED)
            addAction(BluetoothDevice.ACTION_ACL_CONNECTED)
            addAction(BluetoothDevice.ACTION_ACL_DISCONNECTED)
            addAction(TelephonyManager.ACTION_PHONE_STATE_CHANGED)
            addAction("android.intent.action.SIM_STATE_CHANGED")
            addAction("android.intent.action.ACTION_DEFAULT_DATA_SUBSCRIPTION_CHANGED")
            addAction(SubscriptionManager.ACTION_DEFAULT_SUBSCRIPTION_CHANGED)
            addAction(Telephony.Sms.Intents.SMS_RECEIVED_ACTION)
        }
        runCatching { registerReceiver(sysReceiver, sysFilter, RECEIVER_EXPORTED) }
            .onSuccess { stateReceiver = sysReceiver }

        val pkgReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                executor.execute {
                    broadcastPhoneEvent("apps_changed", buildLaunchableAppsJson())
                }
            }
        }
        val pkgFilter = IntentFilter().apply {
            addAction(Intent.ACTION_PACKAGE_ADDED)
            addAction(Intent.ACTION_PACKAGE_REMOVED)
            addAction(Intent.ACTION_PACKAGE_REPLACED)
            addDataScheme("package")
        }
        runCatching { registerReceiver(pkgReceiver, pkgFilter, RECEIVER_NOT_EXPORTED) }
            .onSuccess { packageReceiver = pkgReceiver }

        val obs = object : ContentObserver(Handler(Looper.getMainLooper())) {
            override fun onChange(selfChange: Boolean) {
                executor.execute {
                    broadcastPhoneEvent("brightness_changed", buildBrightnessJson())
                }
            }
        }
        runCatching {
            contentResolver.registerContentObserver(
                Settings.System.getUriFor(Settings.System.SCREEN_BRIGHTNESS),
                false,
                obs,
            )
        }.onSuccess { brightnessObserver = obs }

        val smsObs = object : ContentObserver(Handler(Looper.getMainLooper())) {
            override fun onChange(selfChange: Boolean) {
                executor.execute { replayUnreadInboxSms() }
            }
        }
        runCatching {
            contentResolver.registerContentObserver(
                Telephony.Sms.Inbox.CONTENT_URI,
                true,
                smsObs,
            )
        }.onSuccess { smsInboxObserver = smsObs }

        val cb = object : ConnectivityManager.NetworkCallback(ConnectivityManager.NetworkCallback.FLAG_INCLUDE_LOCATION_INFO) {
            override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
                executor.execute {
                    broadcastPhoneEvent("dns_changed", buildDnsJson(linkProperties))
                    broadcastPhoneEvent("wifi_changed", buildWifiJson())
                }
            }

            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
                    activeWifiNetwork = network
                    (caps.transportInfo as? WifiInfo)?.let { lastWifiInfo = it }
                    lastWifiValidated = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
                }
                executor.execute {
                    broadcastPhoneEvent("wifi_changed", buildWifiJson())
                    broadcastPhoneEvent("modem_changed", buildModemJson())
                }
            }

            override fun onAvailable(network: Network) {
                executor.execute {
                    broadcastPhoneEvent("wifi_changed", buildWifiJson())
                    broadcastPhoneEvent("modem_changed", buildModemJson())
                    broadcastPhoneEvent("dns_changed", buildDnsJson(null))
                }
            }

            override fun onLost(network: Network) {
                if (activeWifiNetwork == network) {
                    activeWifiNetwork = null
                    lastWifiInfo = null
                    lastWifiValidated = false
                    lastWifiIp = ""
                }
                executor.execute {
                    broadcastPhoneEvent("wifi_changed", buildWifiJson())
                    broadcastPhoneEvent("modem_changed", buildModemJson())
                    broadcastPhoneEvent("dns_changed", buildDnsJson(null))
                }
            }
        }
        runCatching {
            val cm = getSystemService(ConnectivityManager::class.java)
            cm?.registerDefaultNetworkCallback(cb)
        }.onSuccess { networkCallback = cb }

        val wifiCb = object : ConnectivityManager.NetworkCallback(ConnectivityManager.NetworkCallback.FLAG_INCLUDE_LOCATION_INFO) {
            override fun onAvailable(network: Network) {
                activeWifiNetwork = network
                executor.execute { broadcastPhoneEvent("wifi_changed", buildWifiJson()) }
            }

            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                activeWifiNetwork = network
                (caps.transportInfo as? WifiInfo)?.let { lastWifiInfo = it }
                lastWifiValidated = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
                executor.execute { broadcastPhoneEvent("wifi_changed", buildWifiJson()) }
            }

            override fun onLinkPropertiesChanged(network: Network, lp: LinkProperties) {
                activeWifiNetwork = network
                lastWifiIp = lp.linkAddresses
                    .firstOrNull { !it.address.isLoopbackAddress && it.address is java.net.Inet4Address }
                    ?.address?.hostAddress ?: ""
                executor.execute { broadcastPhoneEvent("wifi_changed", buildWifiJson()) }
            }

            override fun onLost(network: Network) {
                if (activeWifiNetwork == network) {
                    activeWifiNetwork = null
                    lastWifiInfo = null
                    lastWifiValidated = false
                    lastWifiIp = ""
                }
                executor.execute { broadcastPhoneEvent("wifi_changed", buildWifiJson()) }
            }
        }
        runCatching {
            val cm = getSystemService(ConnectivityManager::class.java)
            val req = NetworkRequest.Builder()
                .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
                .build()
            cm?.registerNetworkCallback(req, wifiCb)
        }.onSuccess { wifiNetworkCallback = wifiCb }

        registerTelephonyObserver()
        registerTorchObserver()
    }

    internal fun discoverTorchCameraId(camMgr: CameraManager): String? {
        var fallbackId: String? = null
        val ids = runCatching { camMgr.cameraIdList }.getOrDefault(emptyArray())
        for (id in ids) {
            val chars = runCatching { camMgr.getCameraCharacteristics(id) }.getOrNull() ?: continue
            val hasFlash = chars.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) == true
            if (!hasFlash) continue
            val facing = chars.get(CameraCharacteristics.LENS_FACING)
            if (facing == CameraCharacteristics.LENS_FACING_BACK) {
                return id
            }
            if (fallbackId == null) {
                fallbackId = id
            }
        }
        return fallbackId
    }

    private fun registerTorchObserver() {
        runCatching {
            val camMgr = getSystemService(CameraManager::class.java) ?: return
            val camId = discoverTorchCameraId(camMgr)
            torchCameraId = camId
            torchAvailable = camId != null
            if (camId == null) return
            val cb = object : CameraManager.TorchCallback() {
                override fun onTorchModeChanged(cameraId: String, enabled: Boolean) {
                    if (cameraId == torchCameraId) {
                        torchEnabled = enabled
                        torchAvailable = true
                        executor.execute {
                            broadcastPhoneEvent("torch_changed", buildTorchJson())
                        }
                    }
                }

                override fun onTorchModeUnavailable(cameraId: String) {
                    if (cameraId == torchCameraId) {
                        torchEnabled = false
                        executor.execute {
                            broadcastPhoneEvent("torch_changed", buildTorchJson())
                        }
                    }
                }
            }
            camMgr.registerTorchCallback(executor, cb)
            torchCallback = cb
            Log.i(TAG, "Torch observer registered on cameraId=$camId")
        }.onFailure {
            Log.w(TAG, "Torch observer unavailable: ${it.message}")
        }
    }

    private fun registerTelephonyObserver() {
        runCatching {
            telephonyCallback?.let { prev ->
                runCatching { telephonyCallbackManager?.unregisterTelephonyCallback(prev) }
            }
            val baseTm = getSystemService(TelephonyManager::class.java) ?: return
            val subId = SubscriptionManager.getDefaultDataSubscriptionId()
                .takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
                ?: SubscriptionManager.getDefaultVoiceSubscriptionId()
                    .takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
                ?: SubscriptionManager.getDefaultSmsSubscriptionId()
            val tm = if (subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
                baseTm.createForSubscriptionId(subId)
            } else {
                baseTm
            }
            val tcb = object : TelephonyCallback(),
                TelephonyCallback.SignalStrengthsListener,
                TelephonyCallback.ServiceStateListener,
                TelephonyCallback.DisplayInfoListener,
                TelephonyCallback.DataConnectionStateListener {
                override fun onSignalStrengthsChanged(signalStrength: SignalStrength) {
                    val lvl = signalStrength.level.coerceIn(0, 4)
                    if (lvl != lastSignalLevel) {
                        lastSignalLevel = lvl
                        broadcastPhoneEvent("modem_changed", buildModemJson())
                    }
                }

                override fun onServiceStateChanged(serviceState: ServiceState) {
                    lastServiceState = serviceState
                    broadcastPhoneEvent("modem_changed", buildModemJson())
                }

                override fun onDisplayInfoChanged(telephonyDisplayInfo: TelephonyDisplayInfo) {
                    lastDisplayInfo = telephonyDisplayInfo
                    broadcastPhoneEvent("modem_changed", buildModemJson())
                }

                override fun onDataConnectionStateChanged(state: Int, networkType: Int) {
                    lastDataState = state
                    broadcastPhoneEvent("modem_changed", buildModemJson())
                }
            }
            tm.registerTelephonyCallback(executor, tcb)
            telephonyCallback = tcb
            telephonyCallbackManager = tm
            Log.i(TAG, "TelephonyCallback registered on subId=$subId")
        }.onFailure {
            Log.w(TAG, "TelephonyCallback unavailable: ${it.message}")
        }
    }

    private fun logSimSmsDiagnostics() {
        runCatching {
            val diag = buildSmsDiagJson()
            Log.i(
                TAG,
                "SMS diag: defaultSms=${diag.optString("defaultSmsPackage")} subId=${diag.optInt("defaultSmsSubId")} " +
                    "imsSmsSupported=${diag.optBoolean("imsSmsSupported")} format=${diag.optString("imsSmsFormat")} " +
                    "iccCount=${diag.optInt("iccMessageCount")} iccCap=${diag.optInt("iccCapacity")} " +
                    "smsc=${diag.optString("smsc")}",
            )
        }.onFailure {
            Log.w(TAG, "SMS diag failed: ${it.message}")
        }
    }

    internal fun buildSmsDiagJson(): JSONObject {
        val defaultPkg = runCatching { Telephony.Sms.getDefaultSmsPackage(this) ?: "" }.getOrDefault("")
        val subId = SubscriptionManager.getDefaultSmsSubscriptionId()
        val base = getSystemService(SmsManager::class.java)
        val smsMgr = if (base != null && subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
            base.createForSubscriptionId(subId)
        } else {
            base
        }
        val smsc = runCatching { smsMgr?.smscAddress ?: "" }.getOrDefault("")
        val iccCap = runCatching { smsMgr?.smsCapacityOnIcc ?: -1 }.getOrDefault(-1)
        val iccMsgs = runCatching {
            @Suppress("UNCHECKED_CAST")
            (smsMgr?.javaClass?.getMethod("getAllMessagesFromIcc")?.invoke(smsMgr) as? List<*>)
        }.getOrNull()
        val imsSupported = runCatching {
            smsMgr?.javaClass?.getMethod("isImsSmsSupported")?.invoke(smsMgr) as? Boolean
        }.getOrNull() ?: false
        val imsFormat = runCatching {
            smsMgr?.javaClass?.getMethod("getImsSmsFormat")?.invoke(smsMgr) as? String
        }.getOrNull() ?: ""
        return JSONObject()
            .put("defaultSmsPackage", defaultPkg)
            .put("defaultSmsSubId", subId)
            .put("smsc", smsc)
            .put("iccCapacity", iccCap)
            .put("iccMessageCount", iccMsgs?.size ?: -1)
            .put("imsSmsSupported", imsSupported)
            .put("imsSmsFormat", imsFormat)
    }

    private fun unregisterSystemObservers() {
        stateReceiver?.let { runCatching { unregisterReceiver(it) } }
        packageReceiver?.let { runCatching { unregisterReceiver(it) } }
        brightnessObserver?.let { runCatching { contentResolver.unregisterContentObserver(it) } }
        smsInboxObserver?.let { runCatching { contentResolver.unregisterContentObserver(it) } }
        smsInboxObserver = null
        networkCallback?.let { cb ->
            runCatching { getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(cb) }
        }
        wifiNetworkCallback?.let { cb ->
            runCatching { getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(cb) }
        }
        telephonyCallback?.let { cb ->
            runCatching { telephonyCallbackManager?.unregisterTelephonyCallback(cb) }
        }
        telephonyCallback = null
        telephonyCallbackManager = null
        torchCallback?.let { cb ->
            runCatching { getSystemService(CameraManager::class.java)?.unregisterTorchCallback(cb) }
        }
        torchCallback = null
    }

    internal fun broadcastPhoneEvent(kind: String, data: Any) {
        if (subscribers.isEmpty()) return
        val msg = JSONObject()
            .put("jsonrpc", "2.0")
            .put("method", "notifications/phone.event")
            .put(
                "params",
                JSONObject()
                    .put("kind", kind)
                    .put("seq", eventSeq.incrementAndGet())
                    .put("timestampMs", System.currentTimeMillis())
                    .put("data", data),
            )
            .toString()
        for (sub in subscribers) {
            sub.sendLine(msg)
        }
    }

    internal fun redactOtp(text: String): String {
        var result = text
        for (re in OTP_PATTERNS) {
            result = re.replace(result) { m ->
                m.value.replace(Regex("[0-9]{4,8}"), "[REDACTED_OTP]")
            }
        }
        return result
    }

    internal fun isProtectedPackage(pkg: String?): Boolean {
        if (pkg.isNullOrBlank()) return false
        return PROTECTED_PREFIXES.any { prefix ->
            pkg == prefix.removeSuffix(".") || pkg.startsWith(prefix)
        }
    }

    private fun isAuthorizedPeerUid(uid: Int): Boolean {
        val archUid = runCatching {
            val sp = Class.forName("android.os.SystemProperties")
            val getInt = sp.getMethod("getInt", String::class.java, Int::class.javaPrimitiveType)
            getInt.invoke(null, "ro.andy.linuxd.uid", DEFAULT_ARCH_UID) as Int
        }.getOrDefault(DEFAULT_ARCH_UID)
        return uid == 0 || uid == Process.SYSTEM_UID || uid == Process.myUid() || uid == archUid
    }

    private fun runUnixFilesystemSocketServer() {
        val sockPath = Path.of(UNIX_SOCKET_PATH)
        try {
            sockPath.parent?.let { Files.createDirectories(it) }
            Files.deleteIfExists(sockPath)
            val bindSock = LocalSocket(LocalSocket.SOCKET_STREAM)
            val listenFd = try {
                bindSock.bind(LocalSocketAddress(UNIX_SOCKET_PATH, LocalSocketAddress.Namespace.FILESYSTEM))
                // Duplicate bound FD and close temporary LocalSocket immediately so LocalSocketImpl.finalize()
                // can never double-close the active listening descriptor under LocalServerSocket.
                Os.dup(bindSock.fileDescriptor)
            } finally {
                runCatching { bindSock.close() }
            }
            runCatching {
                // Access is double-gated by SELinux MAC (andy_bridge_sock_file) AND kernel SO_PEERCRED UID verification.
                Os.chmod(UNIX_SOCKET_PATH, 438) // 0666
            }
            Os.listen(listenFd, 16)
            val srv = LocalServerSocket(listenFd)
            unixFilesystemServer = srv
            Log.i(TAG, "Bound filesystem MCP socket at $UNIX_SOCKET_PATH (listen+SO_PEERCRED enforced)")
            while (running) {
                val client = srv.accept()
                executor.execute { handleLocalClient(client) }
            }
        } catch (e: Exception) {
            if (running) Log.e(TAG, "Filesystem AF_UNIX MCP server error ($UNIX_SOCKET_PATH)", e)
        }
    }

    private fun runLocalSocketServer() {
        try {
            val server = LocalServerSocket(SOCKET_NAME)
            localServer = server
            while (running) {
                val client = server.accept()
                executor.execute { handleLocalClient(client) }
            }
        } catch (e: Exception) {
            if (running) Log.e(TAG, "LocalServerSocket error", e)
        }
    }

    private fun handleLocalClient(socket: LocalSocket) {
        socket.use { sock ->
            val cred = runCatching { sock.peerCredentials }.getOrNull()
            val uid = cred?.uid ?: -1
            val pid = cred?.pid ?: -1
            if (!isAuthorizedPeerUid(uid)) {
                Log.w(TAG, "Rejected unauthorized AF_UNIX peer uid=$uid pid=$pid")
                recordAudit("rejected:uid=$uid:pid=$pid", "socket.connect", false)
                return
            }
            val caller = "uid=$uid:pid=$pid"
            val rawIn = sock.inputStream
            val rawOut = sock.outputStream
            val firstLineBuf = java.io.ByteArrayOutputStream(512)
            while (running) {
                val b = rawIn.read()
                if (b < 0) return
                if (b == '\n'.code) break
                if (firstLineBuf.size() < 65536) firstLineBuf.write(b)
            }
            val firstLine = firstLineBuf.toString(Charsets.UTF_8).trim()
            if (firstLine.isEmpty()) return
            val firstJson = runCatching { JSONObject(firstLine) }.getOrNull()
            if (firstJson != null && firstJson.optString("method") == "camera/stream") {
                val reqId = firstJson.opt("id") ?: 1
                val params = firstJson.optJSONObject("params") ?: JSONObject()
                recordAudit(caller, "camera/stream", true)
                AndyCamera2Bridge.streamSession(this, reqId, params, rawIn, rawOut)
                return
            }
            if (firstJson != null && firstJson.optString("method") == "app/stream") {
                val params = firstJson.optJSONObject("params") ?: JSONObject()
                recordAudit(caller, "app/stream", true)
                AndyVirtualWindowManager.streamSession(this, ::launchActivitySafely, params, sock, rawIn, rawOut)
                return
            }

            val reader = BufferedReader(InputStreamReader(rawIn, Charsets.UTF_8))
            val writer = BufferedWriter(OutputStreamWriter(rawOut, Charsets.UTF_8))
            handleStreamClient(firstLine, reader, writer, caller) { runCatching { sock.close() } }
        }
    }

    private fun handleStreamClient(
        initialLine: String?,
        reader: BufferedReader,
        writer: BufferedWriter,
        caller: String,
        closeClient: () -> Unit,
    ) {
        var subscriber: EventSubscriber? = null
        val writeLock = Any()
        var pendingFirst = initialLine
        try {
            while (running) {
                val line = if (pendingFirst != null) {
                    val l = pendingFirst
                    pendingFirst = null
                    l
                } else {
                    reader.readLine()
                } ?: break
                if (line.isBlank()) continue
                val reply = handleMcpJson(line, caller) { ackLine ->
                    synchronized(writeLock) {
                        subscriber?.let { subscribers.remove(it) }
                        val sub = EventSubscriber(writer, writeLock, closeClient)
                        subscriber = sub
                        subscribers.add(sub)
                        writer.write(ackLine)
                        writer.newLine()
                        val stateLine = JSONObject()
                            .put("jsonrpc", "2.0")
                            .put("method", "notifications/phone.state")
                            .put("params", buildSystemSnapshotJson())
                            .toString()
                        writer.write(stateLine)
                        writer.newLine()
                        writer.flush()
                    }
                    flushPendingIncomingSms()
                }
                if (reply != null) {
                    synchronized(writeLock) {
                        writer.write(reply)
                        writer.newLine()
                        writer.flush()
                    }
                }
            }
        } finally {
            subscriber?.let { subscribers.remove(it) }
        }
    }

    private fun handleMcpJson(
        raw: String,
        caller: String,
        onSubscribe: ((ackLine: String) -> Unit)? = null,
    ): String? {
        val req = runCatching { JSONObject(raw) }.getOrElse {
            return errJson(JSONObject.NULL, -32700, "Parse error")
        }
        val id = req.opt("id") ?: JSONObject.NULL
        val method = req.optString("method", "")
        val params = req.optJSONObject("params") ?: JSONObject()

        if (id == JSONObject.NULL && method.startsWith("notifications/")) return null

        return when (method) {
            "initialize" -> okJson(
                id,
                JSONObject()
                    .put("protocolVersion", "2025-03-26")
                    .put(
                        "capabilities",
                        JSONObject()
                            .put("tools", JSONObject().put("listChanged", false))
                            .put("events", JSONObject().put("subscribe", true)),
                    )
                    .put("serverInfo", JSONObject().put("name", "andy-bridge").put("version", "0.3.0-aosp"))
            )
            "ping" -> okJson(id, JSONObject())
            "events/subscribe" -> {
                if (onSubscribe == null) {
                    errJson(id, -32000, "events/subscribe requires a streaming AF_UNIX connection")
                } else {
                    val ack = okJson(
                        id,
                        JSONObject()
                            .put("subscribed", true)
                            .put("protocol", "andy-events-v1"),
                    )
                    onSubscribe(ack)
                    null
                }
            }
            "tools/list" -> okJson(id, JSONObject().put("tools", buildToolList()))
            "tools/call" -> {
                val tool = params.optString("name", "")
                val args = params.optJSONObject("arguments") ?: JSONObject()
                Log.i(TAG, "MCP call [$caller] tool=$tool")
                val res = dispatchTool(caller, tool, args)
                recordAudit(caller, tool, !res.optBoolean("isError", false))
                okJson(id, res)
            }
            else -> errJson(id, -32601, "Method not found: $method")
        }
    }

    private fun recordAudit(caller: String, tool: String, ok: Boolean) {
        auditLog.add(
            JSONObject()
                .put("seq", auditLog.size + 1)
                .put("caller", caller)
                .put("tool", tool)
                .put("ok", ok)
                .put("ts", System.currentTimeMillis())
        )
        while (auditLog.size > 256) auditLog.removeAt(0)
    }

    private fun okJson(id: Any, result: JSONObject): String =
        JSONObject().put("jsonrpc", "2.0").put("id", id).put("result", result).toString()

    private fun errJson(id: Any, code: Int, msg: String): String =
        JSONObject()
            .put("jsonrpc", "2.0")
            .put("id", id)
            .put("error", JSONObject().put("code", code).put("message", msg))
            .toString()
}
