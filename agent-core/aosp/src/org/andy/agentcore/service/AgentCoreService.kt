package org.andy.agentcore.service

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
import android.hardware.display.DisplayManager
import android.view.Display
import android.view.RoundedCorner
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
import org.andy.agentcore.ui.Tier2BiometricApprovalActivity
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
 * Platform-signed privileged system service (/system_ext/priv-app/AndyAgentCore).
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
class AgentCoreService : Service() {
    companion object {
        private const val TAG = "AndyAgentCore"
        const val SOCKET_NAME = "andy_mcp"
        const val UNIX_SOCKET_PATH = "/data/andy/run/mcp.sock"
        const val DEFAULT_ARCH_UID = 10500
        private val FORBIDDEN_SETTINGS_KEYS = setOf(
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
        private val PROTECTED_PREFIXES = setOf(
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
        private var activeService: AgentCoreService? = null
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
                            context.startForegroundService(Intent(context, AgentCoreService::class.java))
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

    private val executor = Executors.newCachedThreadPool()
    private val auditLog = CopyOnWriteArrayList<JSONObject>()
    private val subscribers = CopyOnWriteArrayList<EventSubscriber>()
    private val trackedNotifications = CopyOnWriteArrayList<JSONObject>()
    private val eventSeq = AtomicLong(0)
    private val localNotifSeq = AtomicInteger(1)
    @Volatile private var running = false
    private var localServer: LocalServerSocket? = null
    private var unixFilesystemServer: LocalServerSocket? = null
    private var audioBridge: AndyAudioFifoBridge? = null
    private var orientationBridge: AndyOrientationBridge? = null
    private var stateReceiver: BroadcastReceiver? = null
    private var packageReceiver: BroadcastReceiver? = null
    private var brightnessObserver: ContentObserver? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var wifiNetworkCallback: ConnectivityManager.NetworkCallback? = null
    private var telephonyCallback: TelephonyCallback? = null
    private var telephonyCallbackManager: TelephonyManager? = null
    private var torchCallback: CameraManager.TorchCallback? = null
    @Volatile private var activeWifiNetwork: Network? = null
    @Volatile private var lastWifiInfo: WifiInfo? = null
    @Volatile private var lastWifiValidated: Boolean = false
    @Volatile private var lastWifiIp: String = ""
    @Volatile private var lastSignalLevel: Int = -1
    @Volatile private var lastServiceState: ServiceState? = null
    @Volatile private var lastDisplayInfo: TelephonyDisplayInfo? = null
    @Volatile private var lastDataState: Int = TelephonyManager.DATA_UNKNOWN
    @Volatile private var torchCameraId: String? = null
    @Volatile private var torchEnabled: Boolean = false
    @Volatile private var torchAvailable: Boolean = false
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

    private fun setSurfaceHostDisplayTransform(transform: Int): Boolean {
        val tr = transform and 3
        lastDisplayTransform = tr
        val proxy = surfaceHostLauncher ?: return false
        return runCatching {
            proxy.send(Message.obtain(null, 3, tr, 0))
            true
        }.getOrDefault(false)
    }

    private fun launchActivitySafely(intent: Intent, options: Bundle? = null): Boolean {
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
        executor.execute { logSimSmsDiagnostics() }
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
        Log.i(TAG, "AgentCoreService started (unix=$UNIX_SOCKET_PATH, abstract=$SOCKET_NAME, audio=FIFO, SO_PEERCRED enforced)")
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
            val component = "org.andy.agentcore/org.andy.agentcore.service.AndyNotificationListenerService"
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
    }

    private fun hasSubscribers(): Boolean = subscribers.isNotEmpty()

    private fun enqueueSmsBroadcast(smsObj: JSONObject) {
        executor.execute {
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
        if (queued.isEmpty()) return
        executor.execute {
            for (smsObj in queued) {
                broadcastPhoneEvent("sms_received", smsObj)
            }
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
                                onIncomingSms(this@AgentCoreService, sender, body, tsMs)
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

    private fun discoverTorchCameraId(camMgr: CameraManager): String? {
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

    private fun buildSmsDiagJson(): JSONObject {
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

    private fun broadcastPhoneEvent(kind: String, data: Any) {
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

    private fun redactOtp(text: String): String {
        var result = text
        for (re in OTP_PATTERNS) {
            result = re.replace(result) { m ->
                m.value.replace(Regex("[0-9]{4,8}"), "[REDACTED_OTP]")
            }
        }
        return result
    }

    private fun isProtectedPackage(pkg: String?): Boolean {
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
                // Access is double-gated by SELinux MAC (andy_agent_sock_file) AND kernel SO_PEERCRED UID verification.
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
                    .put("serverInfo", JSONObject().put("name", "andy-agent-core").put("version", "0.3.0-aosp"))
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

    private fun buildToolList(): JSONArray {
        val names = listOf(
            "phone.status" to "Read OS, platform integrity (ADB=0, A11y=[]), build tags, and theme status",
            "phone.system.snapshot" to "Read live battery, Wi-Fi, Bluetooth, brightness, OTP-redacted notifications, launchable apps, and DNS",
            "phone.pkg.list" to "List installed User 0 packages",
            "phone.pkg.stop" to "Force-stop a non-protected User 0 package",
            "phone.app.launch" to "Launch any installed User 0 Android app",
            "phone.intent.send" to "Send a typed Android Intent (action, data URI, package, mime type)",
            "phone.settings.get" to "Read Android system/secure/global setting",
            "phone.settings.set" to "Write non-sensitive Android setting (blocks ADB, A11y, IME, notification listeners)",
            "phone.wifi.set" to "Enable or disable Wi-Fi radio via NETWORK_SETTINGS",
            "phone.wifi.scan" to "Trigger an active Wi-Fi scan and return visible/saved networks",
            "phone.wifi.connect" to "Connect to a Wi-Fi SSID (saved, open, or WPA2/WPA3 PSK) via privileged WifiManager",
            "phone.wifi.disconnect" to "Disconnect the active Wi-Fi connection",
            "phone.wifi.forget" to "Forget a saved Wi-Fi network by SSID or UUID",
            "phone.torch.get" to "Read rear camera flash LED torch availability and state",
            "phone.torch.set" to "Enable or disable rear camera flash LED torch via CameraManager",
            "phone.sensor.get" to "Read physical accelerometer orientation and tilt state",
            "phone.sensor.claim" to "Claim or release physical orientation sensor streaming for net.hadess.SensorProxy",
            "phone.camera.list" to "List physical Camera2 sensors and capabilities for libcamera PipelineHandlerAndy",
            "phone.camera.capture" to "Capture an upright hardware-ISP JPEG photo to DCIM/Camera",
            "phone.hardware.info" to "Read raw physical display geometry (resolution, refresh rate, cutout rects, rounded corners, status bar height) and physical Camera2 sensors",
            "phone.modem.status" to "Read cellular SIM, operator, signal, 5G/LTE tech, and active call state",
            "phone.modem.data_set" to "Enable or disable cellular mobile data via MODIFY_PHONE_STATE",
            "phone.modem.roaming_set" to "Enable or disable cellular data roaming",
            "phone.airplane.set" to "Enable or disable airplane mode across cellular, Wi-Fi, and Bluetooth radios",
            "phone.call.place" to "Place a voice call via Android TelecomManager",
            "phone.call.answer" to "Accept an incoming ringing call via Android TelecomManager",
            "phone.call.hangup" to "End the active or ringing call via Android TelecomManager",
            "phone.sms.send" to "Send an SMS message via Android SmsManager",
            "phone.sms.list" to "Read recent SMS messages from User 0 telephony provider",
            "phone.sms.diag" to "Read SMS role, IMS SMS support, SMSC, and SIM EF_SMS storage diagnostics",
            "phone.bt.set" to "Enable or disable Bluetooth adapter via BLUETOOTH_PRIVILEGED",
            "phone.tether.status" to "Read Wi-Fi hotspot / tethering active state and SoftAP credentials",
            "phone.tether.set" to "Enable or disable Wi-Fi/USB/Bluetooth tethering via TETHER_PRIVILEGED",
            "phone.brightness.set" to "Set display backlight brightness percentage (0..100)",
            "phone.volume.adjust" to "Adjust or query Android hardware audio volume (raise/lower/mute-toggle/get) and return percentage",
            "phone.display.set_transform" to "Synchronize nested Wayland display rotation transform (0..3) with SurfaceHost touch mapper",
            "phone.notifications.list" to "List active User 0 notifications with automatic OTP/2FA redaction",
            "phone.notifications.dismiss" to "Dismiss an active User 0 notification by ID",
            "phone.notifications.open" to "Open an active User 0 notification (fire contentIntent onto embedded VirtualDisplay)",
            "phone.notifications.action" to "Invoke an inline action button (e.g. Approve/Deny) on an active User 0 notification",
            "phone.notifications.post" to "Post a User 0 notification (OTP-redacted; blocks protected package spoofing)",
            "phone.clipboard.get" to "Read background clipboard via READ_CLIPBOARD_IN_BACKGROUND (blocks sensitive items)",
            "phone.clipboard.set" to "Write clipboard text from agent or peer",
            "phone.vscreen.type" to "Inject UTF-8 text into an active embedded VirtualDisplay (blocks protected packages)",
            "phone.contacts.search" to "Search User 0 contacts via ContactsContract",
            "phone.calendar.list" to "List upcoming User 0 calendar events",
            "phone.calendar.create" to "Create a User 0 calendar event",
            "phone.files.list" to "List files under /storage/emulated/0 (blocks /data/user/*)",
            "phone.files.read" to "Read file under /storage/emulated/0 (blocks /data/user/*)",
            "phone.files.write" to "Write file under /storage/emulated/0 (blocks /data/user/*)",
            "phone.alarm.set" to "Set an alarm via AlarmClock",
            "phone.media.control" to "Control media playback (play/pause/toggle/next/previous)",
            "phone.wallpaper.set" to "Apply wallpaper bitmap via WallpaperManager",
            "phone.theme.apply" to "Record and apply theme palette",
            "phone.payment.stage_pay_by_square" to "Stage SBA 1.1.0 payment via payme.sk deeplink into Example Bank for fingerprint confirm",
            "phone.biometric.approve" to "Prompt physical UDFPS BiometricPrompt and sign challenge in hardware KeyMint/TEE",
            "phone.location.get" to "Read Android GPS/Location enabled state",
            "phone.location.set" to "Toggle Android GPS/Location enabled state",
            "phone.nfc.get" to "Read Android hardware NFC adapter state",
            "phone.nfc.set" to "Toggle Android hardware NFC adapter enabled state",
            "phone.fingerprint.status" to "Read hardware fingerprint sensor availability and enrolled count",
            "phone.powersave.get" to "Read Android PowerManager battery saver state",
            "phone.powersave.set" to "Toggle Android PowerManager battery saver state",
            "phone.audit.tail" to "Read recent agent-core audit log entries",
        )
        val arr = JSONArray()
        for ((name, desc) in names) {
            arr.put(
                JSONObject()
                    .put("name", name)
                    .put("description", desc)
                    .put("inputSchema", JSONObject().put("type", "object"))
            )
        }
        return arr
    }

    private fun resolveAllowedStorageFile(rawPath: String): File? {
        if (rawPath.isBlank() || rawPath.contains('\u0000')) return null
        val canonical = runCatching { File(rawPath).canonicalFile }.getOrNull() ?: return null
        val allowedRoots = listOfNotNull(
            runCatching { File("/storage/emulated/0").canonicalPath }.getOrNull(),
            runCatching { File("/data/media/0").canonicalPath }.getOrNull(),
            "/storage/emulated/0",
            "/data/media/0",
        )
        val p = canonical.path
        val insideRoot = allowedRoots.any { root -> p == root || p.startsWith("$root/") }
        if (!insideRoot) return null
        // Never allow reading/writing Android/data or Android/obb app sandboxes via file tools.
        val rel = allowedRoots.firstOrNull { root -> p == root || p.startsWith("$root/") }
            ?.let { root -> p.removePrefix(root).trimStart('/') } ?: ""
        if (rel.startsWith("Android/data") || rel.startsWith("Android/obb")) return null
        return canonical
    }

    private fun dispatchTool(caller: String, tool: String, args: JSONObject): JSONObject {
        if (args.optInt("user_id", 0) != 0) {
            return toolErr("Cross-user access is unconditionally denied")
        }
        return try {
            when (tool) {
                "phone.status" -> {
                    val adb = Settings.Global.getInt(contentResolver, Settings.Global.ADB_ENABLED, 0) == 1
                    val a11y = Settings.Secure.getString(contentResolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES)
                        ?.split(":")?.filter { it.isNotBlank() } ?: emptyList()
                    val theme = Settings.Secure.getString(contentResolver, "andy_theme")
                        ?: Settings.Secure.getString(contentResolver, "omandy_theme")
                        ?: "default"
                    val structured = JSONObject()
                        .put("deviceCodename", Build.DEVICE)
                        .put("androidApi", Build.VERSION.SDK_INT)
                        .put("buildType", Build.TYPE)
                        .put("buildTags", Build.TAGS)
                        .put("adbEnabled", adb)
                        .put("enabledAccessibilityServices", JSONArray(a11y))
                        .put("rootPresent", false)
                        .put("activeTheme", theme)
                    toolOk("Device ${Build.DEVICE} API ${Build.VERSION.SDK_INT} (${Build.TYPE}/${Build.TAGS}, adb=$adb)", structured)
                }
                "phone.system.snapshot" -> {
                    val snap = buildSystemSnapshotJson()
                    toolOk("System snapshot ready", snap)
                }
                "phone.wifi.set" -> {
                    val enabled = args.getBoolean("enabled")
                    val wm = getSystemService(WifiManager::class.java)
                    @Suppress("DEPRECATION")
                    wm?.setWifiEnabled(enabled)
                    // Wait briefly for Android WifiService to commit the state change so callers
                    // immediately observe the post-toggle state rather than stale pre-toggle state.
                    var waitedMs = 0
                    while (wm != null && wm.isWifiEnabled != enabled && waitedMs < 600) {
                        runCatching { Thread.sleep(50) }
                        waitedMs += 50
                    }
                    val wifi = buildWifiJson().put("enabled", enabled)
                    if (!enabled) {
                        wifi.put("activeSsid", JSONObject.NULL)
                    }
                    broadcastPhoneEvent("wifi_changed", wifi)
                    toolOk("Wi-Fi enabled=$enabled", wifi)
                }
                "phone.wifi.scan" -> {
                    val wm = getSystemService(WifiManager::class.java)
                    @Suppress("DEPRECATION")
                    val started = runCatching { wm?.startScan() == true }.getOrDefault(false)
                    val wifi = buildWifiJson()
                    broadcastPhoneEvent("wifi_changed", wifi)
                    toolOk("Wi-Fi scan started=$started (${wifi.optJSONArray("networks")?.length() ?: 0} networks)", wifi)
                }
                "phone.wifi.connect" -> {
                    val ssid = args.getString("ssid").trim()
                    if (ssid.isEmpty()) return toolErr("Missing non-empty 'ssid'")
                    val psk = args.optString("psk", "")
                    val security = args.optString("security", "").lowercase()
                    val ok = connectWifiNetwork(ssid, psk, security)
                    val wifi = buildWifiJson()
                    broadcastPhoneEvent("wifi_changed", wifi)
                    if (ok) {
                        toolOk("Connecting to Wi-Fi '$ssid'", wifi)
                    } else {
                        toolErr("Failed to initiate Wi-Fi connection to '$ssid'")
                    }
                }
                "phone.wifi.disconnect" -> {
                    val wm = getSystemService(WifiManager::class.java)
                    @Suppress("DEPRECATION")
                    val ok = runCatching { wm?.disconnect() == true }.getOrDefault(false)
                    val wifi = buildWifiJson()
                    broadcastPhoneEvent("wifi_changed", wifi)
                    toolOk("Wi-Fi disconnected=$ok", wifi)
                }
                "phone.wifi.forget" -> {
                    val ssid = args.optString("ssid", "").trim()
                    val uuid = args.optString("uuid", "").trim()
                    val removed = forgetWifiNetwork(ssid, uuid)
                    val wifi = buildWifiJson()
                    broadcastPhoneEvent("wifi_changed", wifi)
                    toolOk("Forgot Wi-Fi (ssid='$ssid', uuid='$uuid', removed=$removed)", wifi)
                }
                "phone.torch.get" -> {
                    val torch = buildTorchJson()
                    toolOk("Torch available=${torch.optBoolean("available")} enabled=${torch.optBoolean("enabled")}", torch)
                }
                "phone.torch.set" -> {
                    val enabled = if (args.has("enabled")) args.getBoolean("enabled") else args.optInt("value", 0) > 0
                    val camMgr = getSystemService(CameraManager::class.java)
                        ?: return toolErr("CameraManager service unavailable")
                    val camId = torchCameraId ?: discoverTorchCameraId(camMgr)?.also {
                        torchCameraId = it
                        torchAvailable = true
                    } ?: return toolErr("No flash LED camera available")
                    camMgr.setTorchMode(camId, enabled)
                    torchEnabled = enabled
                    torchAvailable = true
                    val torch = buildTorchJson()
                    broadcastPhoneEvent("torch_changed", torch)
                    toolOk("Torch enabled=$enabled (camera=$camId)", torch)
                }
                "phone.sensor.get" -> {
                    val s = orientationBridge?.buildSensorJson() ?: JSONObject()
                        .put("hasAccelerometer", false)
                        .put("orientation", "normal")
                        .put("tilt", "vertical")
                        .put("claimed", false)
                    toolOk("Orientation=${s.optString("orientation")} tilt=${s.optString("tilt")}", s)
                }
                "phone.sensor.claim" -> {
                    val s = if (args.has("count")) {
                        orientationBridge?.setAccelerometerClaimCount(args.optInt("count", 0))
                    } else {
                        orientationBridge?.setAccelerometerClaimed(args.optBoolean("claimed", true))
                    } ?: JSONObject().put("hasAccelerometer", false)
                    broadcastPhoneEvent("orientation_changed", s)
                    toolOk("Sensor claimed=${s.optBoolean("claimed")} orientation=${s.optString("orientation")}", s)
                }
                "phone.camera.list" -> {
                    val cams = AndyCamera2Bridge.listCamerasJson(this)
                    toolOk("${cams.length()} physical Camera2 sensors", cams)
                }
                "phone.camera.capture" -> {
                    val res = AndyCamera2Bridge.captureStillJson(this, args)
                    toolOk("Captured ${res.optInt("width")}x${res.optInt("height")} photo -> ${res.optString("path")}", res)
                }
                "phone.hardware.info" -> {
                    val hw = buildHardwareInfoJson()
                    val disp = hw.optJSONObject("display")
                    val cams = hw.optJSONArray("cameras")
                    toolOk(
                        "${hw.optString("device")}: ${disp?.optInt("widthPx")}x${disp?.optInt("heightPx")}@${disp?.optInt("refreshHz")}Hz, ${cams?.length() ?: 0} cameras",
                        hw,
                    )
                }
                "phone.bt.set" -> {
                    val powered = if (args.has("powered")) args.getBoolean("powered") else args.getBoolean("enabled")
                    val adapter = getSystemService(BluetoothManager::class.java)?.adapter
                    @Suppress("DEPRECATION")
                    if (powered) adapter?.enable() else adapter?.disable()
                    val bt = buildBluetoothJson()
                    broadcastPhoneEvent("bluetooth_changed", bt)
                    toolOk("Bluetooth powered=$powered", bt)
                }
                "phone.tether.status" -> {
                    val payload = buildTetherJson()
                    toolOk("Tethering hotspot=${payload.optBoolean("hotspotEnabled")}", payload)
                }
                "phone.tether.set" -> {
                    val enabled = args.getBoolean("enabled")
                    val mode = args.optString("mode", "wifi").lowercase()
                    val tetherType = when (mode) {
                        "wifi", "hotspot" -> TetheringManager.TETHERING_WIFI
                        "usb" -> TetheringManager.TETHERING_USB
                        "bt", "bluetooth" -> TetheringManager.TETHERING_BLUETOOTH
                        else -> return toolErr("Unsupported tethering mode '$mode' (expected wifi, usb, or bluetooth)")
                    }
                    val tm = getSystemService(TetheringManager::class.java)
                        ?: return toolErr("TetheringManager service unavailable")
                    if (enabled) {
                        val latch = CountDownLatch(1)
                        var errCode: Int? = null
                        val req = TetheringManager.TetheringRequest.Builder(tetherType).build()
                        tm.startTethering(
                            req,
                            executor,
                            object : TetheringManager.StartTetheringCallback {
                                override fun onTetheringStarted() {
                                    latch.countDown()
                                }

                                override fun onTetheringFailed(error: Int) {
                                    errCode = error
                                    latch.countDown()
                                }
                            },
                        )
                        if (!latch.await(8, TimeUnit.SECONDS)) {
                            return toolErr("Timed out starting $mode tethering")
                        }
                        if (errCode != null) {
                            return toolErr("Failed to start $mode tethering (error=$errCode)")
                        }
                    } else {
                        tm.stopTethering(tetherType)
                    }
                    val payload = buildTetherJson().put("enabled", enabled).put("mode", mode)
                    executor.execute { broadcastPhoneEvent("wifi_changed", buildWifiJson()) }
                    toolOk("Tethering ($mode) enabled=$enabled", payload)
                }
                "phone.brightness.set" -> {
                    val percent = args.getInt("percent").coerceIn(0, 100)
                    val raw = ((percent * 255) + 50) / 100
                    Settings.System.putInt(
                        contentResolver,
                        Settings.System.SCREEN_BRIGHTNESS_MODE,
                        Settings.System.SCREEN_BRIGHTNESS_MODE_MANUAL,
                    )
                    Settings.System.putInt(contentResolver, Settings.System.SCREEN_BRIGHTNESS, raw)
                    val bright = JSONObject().put("percent", percent).put("current", raw).put("max", 255)
                    broadcastPhoneEvent("brightness_changed", bright)
                    toolOk("Brightness set to $percent% ($raw/255)", bright)
                }
                "phone.volume.adjust" -> {
                    val action = args.optString("action", "get").trim().lowercase()
                    val am = getSystemService(AudioManager::class.java)
                        ?: return toolErr("AudioManager unavailable")
                    val stream = when (am.mode) {
                        AudioManager.MODE_IN_CALL,
                        AudioManager.MODE_IN_COMMUNICATION -> AudioManager.STREAM_VOICE_CALL
                        else -> AudioManager.STREAM_MUSIC
                    }
                    when {
                        action == "raise" || action.startsWith("+") ->
                            am.adjustStreamVolume(stream, AudioManager.ADJUST_RAISE, 0)
                        action == "lower" || action.startsWith("-") ->
                            am.adjustStreamVolume(stream, AudioManager.ADJUST_LOWER, 0)
                        action == "mute-toggle" || action == "mute" ->
                            am.adjustStreamVolume(stream, AudioManager.ADJUST_TOGGLE_MUTE, 0)
                    }
                    val cur = am.getStreamVolume(stream)
                    val max = am.getStreamMaxVolume(stream).coerceAtLeast(1)
                    val muted = am.isStreamMute(stream) || cur == 0
                    val pct = if (muted) 0 else ((cur * 100) / max).coerceIn(0, 100)
                    val vol = JSONObject()
                        .put("percent", pct)
                        .put("muted", muted)
                        .put("current", cur)
                        .put("max", max)
                    toolOk("Volume $pct% ($cur/$max, muted=$muted)", vol)
                }
                "phone.display.set_transform" -> {
                    val transform = args.optInt("transform", 0) and 3
                    val delivered = setSurfaceHostDisplayTransform(transform)
                    toolOk(
                        "Display transform=$transform (delivered=$delivered)",
                        JSONObject().put("transform", transform).put("delivered", delivered),
                    )
                }
                "phone.notifications.list" -> {
                    val items = buildNotificationsJson()
                    toolOk("${items.length()} notifications (OTP-redacted)", items)
                }
                "phone.notifications.dismiss" -> {
                    val id = args.getString("id")
                    val removedLive = AndyNotificationListenerService.dismissByKeyOrId(id)
                    val removedLocal = trackedNotifications.removeIf { it.optString("id") == id }
                    runCatching {
                        id.toIntOrNull()?.let { numId ->
                            getSystemService(NotificationManager::class.java)?.cancel(numId)
                        }
                    }
                    val removed = removedLive || removedLocal
                    if (removedLocal) {
                        broadcastPhoneEvent("notifications_changed", buildNotificationsJson())
                    }
                    toolOk(
                        if (removed) "Dismissed notification $id" else "Dismissed notification $id (best-effort)",
                        JSONObject().put("id", id).put("dismissed", removed),
                    )
                }
                "phone.notifications.open" -> {
                    val id = args.getString("id")
                    val res = AndyNotificationListenerService.openByKeyOrId(this, id)
                    if (!res.optBoolean("ok", false)) {
                        return toolErr(res.optString("error", "open failed"))
                    }
                    toolOk("Opened notification $id (${res.optString("packageName")})", res)
                }
                "phone.notifications.action" -> {
                    val id = args.getString("id")
                    val action = args.optString("action", "0").ifBlank { "0" }
                    val res = AndyNotificationListenerService.invokeActionByKeyOrId(this, id, action)
                    if (!res.optBoolean("ok", false)) {
                        return toolErr(res.optString("error", "action failed"))
                    }
                    toolOk("Invoked notification action '${res.optString("invokedAction")}' on $id", res)
                }
                "phone.notifications.post" -> {
                    val pkg = args.optString("package", "org.andy.agentcore").ifBlank { "org.andy.agentcore" }
                    if (isProtectedPackage(pkg)) {
                        return toolErr("Refused to spoof notification for protected package '$pkg'")
                    }
                    val id = "n${localNotifSeq.getAndIncrement()}"
                    val title = redactOtp(args.getString("title"))
                    val text = redactOtp(args.getString("text"))
                    val item = JSONObject()
                        .put("id", id)
                        .put("packageName", pkg)
                        .put("title", title)
                        .put("text", text)
                    trackedNotifications.add(item)
                    broadcastPhoneEvent("notifications_changed", buildNotificationsJson())
                    toolOk("Posted notification $id", item)
                }
                "phone.pkg.list" -> {
                    val pkgs = packageManager.getInstalledApplications(PackageManager.ApplicationInfoFlags.of(0))
                        .map { it.packageName }.sorted()
                    toolOk("${pkgs.size} packages in User 0", JSONArray(pkgs))
                }
                "phone.pkg.stop" -> {
                    val pkg = args.getString("package")
                    if (PROTECTED_PREFIXES.any { pkg.startsWith(it) }) {
                        return toolErr("Refused to force-stop protected banking/credential package '$pkg'")
                    }
                    val am = getSystemService(ActivityManager::class.java)
                    ActivityManager::class.java
                        .getMethod("forceStopPackage", String::class.java)
                        .invoke(am, pkg)
                    toolOk("Force-stopped $pkg", null)
                }
                "phone.app.launch" -> {
                    val pkg = args.getString("package")
                    val intent = packageManager.getLaunchIntentForPackage(pkg)
                        ?: return toolErr("No launchable Activity for package '$pkg'")
                    val ok = launchActivitySafely(intent)
                    if (!ok) {
                        return toolErr("Failed to launch package '$pkg'")
                    }
                    toolOk("Launched $pkg", JSONObject().put("package", pkg).put("launched", true))
                }
                "phone.vscreen.type" -> {
                    val pkg = args.getString("package").trim()
                    if (isProtectedPackage(pkg)) {
                        return toolErr("Refused automated input into protected package '$pkg'")
                    }
                    val text = args.optString("text", "")
                    val ok = AndyVirtualWindowManager.typeTextOnPackageDisplay(this, pkg, text)
                    if (!ok) {
                        return toolErr("No active embedded VirtualDisplay for '$pkg'")
                    }
                    toolOk(
                        "Injected ${text.length} chars into VirtualDisplay for $pkg",
                        JSONObject().put("package", pkg).put("length", text.length),
                    )
                }
                "phone.app.icon" -> {
                    val pkg = args.getString("package").trim()
                    val pngB64 = renderAndroidBadgedIconBase64(pkg)
                        ?: return toolErr("Could not render icon for '$pkg'")
                    toolOk("Icon rendered for $pkg", JSONObject().put("package", pkg).put("pngBase64", pngB64))
                }
                "phone.intent.send" -> {
                    val action = args.optString("action", Intent.ACTION_VIEW)
                    val data = args.optString("data", "")
                    val pkg = args.optString("package", "")
                    val mime = args.optString("mime_type", "")
                    val intent = Intent(action).apply {
                        if (data.isNotEmpty() && mime.isNotEmpty()) setDataAndType(Uri.parse(data), mime)
                        else if (data.isNotEmpty()) setData(Uri.parse(data))
                        else if (mime.isNotEmpty()) type = mime
                        if (pkg.isNotEmpty()) setPackage(pkg)
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    launchActivitySafely(intent)
                    toolOk("Sent intent $action", JSONObject().put("action", action))
                }
                "phone.modem.status" -> {
                    val m = buildModemJson()
                    toolOk("modem simReady=${m.optBoolean("simReady")} op=${m.optString("operatorName")}", m)
                }
                "phone.modem.data_set" -> {
                    val enabled = args.getBoolean("enabled")
                    val tm = getSystemService(TelephonyManager::class.java)
                    val ok = runCatching {
                        if (tm != null) {
                            tm.javaClass.getMethod(
                                "setDataEnabledForReason",
                                Int::class.javaPrimitiveType,
                                Boolean::class.javaPrimitiveType,
                            ).invoke(tm, 0 /* DATA_ENABLED_REASON_USER */, enabled)
                            true
                        } else false
                    }.getOrElse {
                        runCatching {
                            tm?.javaClass?.getMethod("setDataEnabled", Boolean::class.javaPrimitiveType)
                                ?.invoke(tm, enabled)
                            Settings.Global.putInt(contentResolver, "mobile_data", if (enabled) 1 else 0)
                            true
                        }.getOrDefault(false)
                    }
                    runCatching { Settings.Global.putInt(contentResolver, "mobile_data", if (enabled) 1 else 0) }
                    val m = buildModemJson()
                    executor.execute { broadcastPhoneEvent("modem_changed", m) }
                    if (!ok) return toolErr("Failed to set mobile data enabled=$enabled")
                    toolOk("Mobile data enabled=$enabled", m)
                }
                "phone.modem.roaming_set" -> {
                    val enabled = args.getBoolean("enabled")
                    runCatching {
                        Settings.Global.putInt(contentResolver, Settings.Global.DATA_ROAMING, if (enabled) 1 else 0)
                    }
                    val m = buildModemJson()
                    executor.execute { broadcastPhoneEvent("modem_changed", m) }
                    toolOk("Data roaming enabled=$enabled", m)
                }
                "phone.airplane.set" -> {
                    val enabled = args.getBoolean("enabled")
                    val ok = runCatching {
                        val cm = getSystemService(ConnectivityManager::class.java)
                        if (cm != null) {
                            cm.javaClass.getMethod("setAirplaneMode", Boolean::class.javaPrimitiveType)
                                .invoke(cm, enabled)
                            true
                        } else false
                    }.getOrElse {
                        runCatching {
                            Settings.Global.putInt(contentResolver, Settings.Global.AIRPLANE_MODE_ON, if (enabled) 1 else 0)
                            sendBroadcast(Intent(Intent.ACTION_AIRPLANE_MODE_CHANGED).putExtra("state", enabled))
                            true
                        }.getOrDefault(false)
                    }
                    val m = buildModemJson()
                    executor.execute {
                        broadcastPhoneEvent("modem_changed", m)
                        broadcastPhoneEvent("wifi_changed", buildWifiJson())
                    }
                    if (!ok) return toolErr("Failed to set airplane mode enabled=$enabled")
                    toolOk("Airplane mode enabled=$enabled", JSONObject().put("enabled", enabled).put("modem", m))
                }
                "phone.sms.diag" -> {
                    val d = buildSmsDiagJson()
                    toolOk("sms diag icc=${d.optInt("iccMessageCount")}/${d.optInt("iccCapacity")}", d)
                }
                "phone.sms.list" -> {
                    val limit = args.optInt("limit", 30).coerceIn(1, 200)
                    val arr = JSONArray()
                    runCatching {
                        contentResolver.query(
                            Telephony.Sms.CONTENT_URI,
                            arrayOf("_id", "address", "body", "date", "type"),
                            null,
                            null,
                            "date DESC",
                        )?.use { cur ->
                            var n = 0
                            while (cur.moveToNext() && n < limit) {
                                arr.put(
                                    JSONObject()
                                        .put("id", cur.getString(0) ?: "")
                                        .put("number", cur.getString(1) ?: "")
                                        .put("text", cur.getString(2) ?: "")
                                        .put("timestamp", Instant.ofEpochMilli(cur.getLong(3)).toString())
                                        .put("incoming", cur.getInt(4) == Telephony.Sms.MESSAGE_TYPE_INBOX),
                                )
                                n++
                            }
                        }
                    }
                    toolOk("${arr.length()} SMS messages", arr)
                }
                "phone.call.place" -> {
                    val number = args.getString("number").trim()
                    if (number.isEmpty()) return toolErr("Missing phone number")
                    val uri = Uri.fromParts("tel", number, null)
                    val placed = runCatching {
                        val tm = getSystemService(TelecomManager::class.java)
                        if (tm != null) {
                            tm.placeCall(uri, Bundle())
                            true
                        } else {
                            false
                        }
                    }.getOrElse {
                        Log.w(TAG, "TelecomManager.placeCall failed (${it.message}), falling back to ACTION_CALL")
                        launchActivitySafely(Intent(Intent.ACTION_CALL, uri))
                    }
                    if (!placed) return toolErr("Could not place call")
                    AndyInCallService.markPendingOutgoingDial(number)
                    executor.execute { broadcastPhoneEvent("modem_changed", buildModemJson()) }
                    toolOk("Call placed", JSONObject().put("placed", true))
                }
                "phone.call.answer" -> {
                    val answeredInCall = AndyInCallService.answerRinging()
                    val answered = answeredInCall || runCatching {
                        val tm = getSystemService(TelecomManager::class.java)
                        @Suppress("DEPRECATION")
                        tm?.acceptRingingCall()
                        tm != null
                    }.getOrDefault(false)
                    executor.execute { broadcastPhoneEvent("modem_changed", buildModemJson()) }
                    toolOk("Call answered=$answered", JSONObject().put("answered", answered))
                }
                "phone.call.hangup" -> {
                    val endedInCall = AndyInCallService.hangupAll()
                    val ended = endedInCall || runCatching {
                        val tm = getSystemService(TelecomManager::class.java)
                        @Suppress("DEPRECATION")
                        tm?.endCall() == true
                    }.getOrDefault(false)
                    executor.execute { broadcastPhoneEvent("modem_changed", buildModemJson()) }
                    toolOk("Call ended=$ended", JSONObject().put("ended", ended))
                }
                "phone.call.audio" -> {
                    val speaker = args.optBoolean("speaker", false)
                    val muted = args.optBoolean("muted", false)
                    if (args.has("speaker")) AndyInCallService.setSpeakerphone(speaker)
                    if (args.has("muted")) AndyInCallService.setCallMuted(muted)
                    toolOk("Call audio updated", JSONObject().put("speaker", speaker).put("muted", muted))
                }
                "phone.call.dtmf" -> {
                    val digit = args.optString("digit", "").firstOrNull()
                        ?: return toolErr("Missing DTMF digit")
                    val ok = AndyInCallService.sendDtmf(digit)
                    toolOk("DTMF '$digit' sent=$ok", JSONObject().put("sent", ok))
                }
                "phone.sms.send" -> {
                    val number = args.getString("number").trim()
                    val text = args.getString("text")
                    if (number.isEmpty()) return toolErr("Missing destination number")
                    val baseMgr = getSystemService(SmsManager::class.java) ?: return toolErr("SmsManager unavailable")
                    val subId = SubscriptionManager.getDefaultSmsSubscriptionId()
                    val smsMgr = if (subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
                        baseMgr.createForSubscriptionId(subId)
                    } else {
                        baseMgr
                    }
                    val parts = smsMgr.divideMessage(text)
                    if (parts.size > 1) {
                        smsMgr.sendMultipartTextMessage(number, null, parts, null, null)
                    } else {
                        smsMgr.sendTextMessage(number, null, text, null, null)
                    }
                    runCatching {
                        val nowMs = System.currentTimeMillis()
                        val cv = ContentValues().apply {
                            put(Telephony.Sms.ADDRESS, number)
                            put(Telephony.Sms.BODY, text)
                            put(Telephony.Sms.DATE, nowMs)
                            put(Telephony.Sms.READ, 1)
                            put(Telephony.Sms.SEEN, 1)
                            put(Telephony.Sms.TYPE, Telephony.Sms.MESSAGE_TYPE_SENT)
                        }
                        contentResolver.insert(Telephony.Sms.Sent.CONTENT_URI, cv)
                    }
                    toolOk("SMS sent", JSONObject().put("sent", true))
                }
                "phone.settings.get" -> {
                    val ns = args.getString("namespace")
                    val key = args.getString("key")
                    val v = when (ns) {
                        "global" -> Settings.Global.getString(contentResolver, key)
                        "secure" -> Settings.Secure.getString(contentResolver, key)
                        else -> Settings.System.getString(contentResolver, key)
                    } ?: ""
                    toolOk("$ns:$key=$v", JSONObject().put("value", v))
                }
                "phone.settings.set" -> {
                    val ns = args.getString("namespace").lowercase()
                    val key = args.getString("key")
                    val value = args.getString("value")
                    if (key.lowercase() in FORBIDDEN_SETTINGS_KEYS) {
                        return toolErr("Hard security invariant: modifying '$key' via agent is forbidden")
                    }
                    when (ns) {
                        "global" -> Settings.Global.putString(contentResolver, key, value)
                        "secure" -> Settings.Secure.putString(contentResolver, key, value)
                        "system" -> Settings.System.putString(contentResolver, key, value)
                        else -> return toolErr("Invalid settings namespace '$ns' (expected global, secure, or system)")
                    }
                    toolOk("Set $ns:$key=$value", null)
                }
                "phone.clipboard.get" -> {
                    val cm = getSystemService(ClipboardManager::class.java)
                    val clip = cm.primaryClip
                    val sensitive = clip?.description?.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE, false) == true
                    if (sensitive) {
                        toolErr("Clipboard item flagged EXTRA_IS_SENSITIVE is blocked from agent read")
                    } else {
                        val txt = clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(this)?.toString() ?: ""
                        toolOk(txt, JSONObject().put("content", txt))
                    }
                }
                "phone.clipboard.set" -> {
                    val cm = getSystemService(ClipboardManager::class.java)
                    val content = args.getString("content")
                    cm.setPrimaryClip(ClipData.newPlainText("andy", content))
                    toolOk("Updated clipboard (${content.length} chars)", null)
                }
                "phone.contacts.search" -> {
                    val q = args.optString("query", "").trim().lowercase()
                    val arr = JSONArray()
                    val proj = arrayOf(
                        ContactsContract.CommonDataKinds.Phone.DISPLAY_NAME,
                        ContactsContract.CommonDataKinds.Phone.NUMBER
                    )
                    contentResolver.query(ContactsContract.CommonDataKinds.Phone.CONTENT_URI, proj, null, null, null)?.use { c ->
                        while (c.moveToNext() && arr.length() < 50) {
                            val name = c.getString(0) ?: ""
                            val num = c.getString(1) ?: ""
                            if (q.isEmpty() || name.lowercase().contains(q) || num.contains(q)) {
                                arr.put(JSONObject().put("name", name).put("phone", num))
                            }
                        }
                    }
                    toolOk("${arr.length()} contacts matched", arr)
                }
                "phone.calendar.list" -> {
                    val arr = JSONArray()
                    val proj = arrayOf(CalendarContract.Events._ID, CalendarContract.Events.TITLE, CalendarContract.Events.DTSTART)
                    contentResolver.query(CalendarContract.Events.CONTENT_URI, proj, null, null, "${CalendarContract.Events.DTSTART} DESC")?.use { c ->
                        while (c.moveToNext() && arr.length() < 30) {
                            arr.put(JSONObject().put("id", c.getLong(0)).put("title", c.getString(1) ?: "").put("dtstart", c.getLong(2)))
                        }
                    }
                    toolOk("${arr.length()} calendar events", arr)
                }
                "phone.calendar.create" -> {
                    val title = args.getString("title")
                    val startMs = args.optLong("start_ms", System.currentTimeMillis() + 3600_000L)
                    val endMs = args.optLong("end_ms", startMs + 3600_000L)
                    val cv = ContentValues().apply {
                        put(CalendarContract.Events.CALENDAR_ID, 1L)
                        put(CalendarContract.Events.TITLE, title)
                        put(CalendarContract.Events.DTSTART, startMs)
                        put(CalendarContract.Events.DTEND, endMs)
                        put(CalendarContract.Events.EVENT_TIMEZONE, "UTC")
                    }
                    val uri = contentResolver.insert(CalendarContract.Events.CONTENT_URI, cv)
                    toolOk("Created calendar event '$title'", JSONObject().put("uri", uri?.toString() ?: ""))
                }
                "phone.files.list" -> {
                    val path = args.optString("path", "/storage/emulated/0/")
                    val dir = resolveAllowedStorageFile(path) ?: return toolErr("Path denied: $path")
                    val list = dir.list()?.sorted() ?: emptyList()
                    toolOk("${list.size} entries in ${dir.path}", JSONArray(list))
                }
                "phone.files.read" -> {
                    val path = args.getString("path")
                    val file = resolveAllowedStorageFile(path) ?: return toolErr("Path denied: $path")
                    val txt = file.readText(Charsets.UTF_8)
                    toolOk(txt, JSONObject().put("content", txt))
                }
                "phone.files.write" -> {
                    val path = args.getString("path")
                    val content = args.getString("content")
                    val file = resolveAllowedStorageFile(path) ?: return toolErr("Path denied: $path")
                    file.parentFile?.mkdirs()
                    file.writeText(content, Charsets.UTF_8)
                    toolOk("Wrote ${content.length} bytes to ${file.path}", JSONObject().put("ok", true))
                }
                "phone.alarm.set" -> {
                    val hour = args.getInt("hour")
                    val minute = args.getInt("minute")
                    val label = args.optString("label", "andy")
                    val intent = Intent(AlarmClock.ACTION_SET_ALARM).apply {
                        putExtra(AlarmClock.EXTRA_HOUR, hour)
                        putExtra(AlarmClock.EXTRA_MINUTES, minute)
                        putExtra(AlarmClock.EXTRA_MESSAGE, label)
                        putExtra(AlarmClock.EXTRA_SKIP_UI, true)
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    launchActivitySafely(intent)
                    toolOk("Alarm set for %02d:%02d (%s)".format(hour, minute, label), null)
                }
                "phone.media.control" -> {
                    val cmd = args.getString("command")
                    val keyCode = when (cmd) {
                        "play" -> KeyEvent.KEYCODE_MEDIA_PLAY
                        "pause" -> KeyEvent.KEYCODE_MEDIA_PAUSE
                        "toggle" -> KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE
                        "next" -> KeyEvent.KEYCODE_MEDIA_NEXT
                        "previous" -> KeyEvent.KEYCODE_MEDIA_PREVIOUS
                        else -> return toolErr("Unsupported media command: $cmd")
                    }
                    val audio = getSystemService(AudioManager::class.java)
                    audio.dispatchMediaKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, keyCode))
                    audio.dispatchMediaKeyEvent(KeyEvent(KeyEvent.ACTION_UP, keyCode))
                    toolOk("Media dispatched '$cmd'", null)
                }
                "phone.wallpaper.set" -> {
                    val path = args.getString("path")
                    val file = resolveAllowedStorageFile(path) ?: return toolErr("Path denied: $path")
                    val bmp = BitmapFactory.decodeFile(file.path) ?: return toolErr("Invalid image: $path")
                    WallpaperManager.getInstance(this).setBitmap(bmp)
                    toolOk("Applied wallpaper from ${file.path}", null)
                }
                "phone.theme.apply" -> {
                    val name = args.getString("name")
                    val accent = args.optString("accent", "#89b4fa")
                    Settings.Secure.putString(contentResolver, "andy_theme", name)
                    Settings.Secure.putString(contentResolver, "andy_theme_accent", accent)
                    toolOk("Applied theme '$name' ($accent)", JSONObject().put("theme", name))
                }
                "phone.payment.stage_pay_by_square" -> {
                    val iban = args.getString("iban").replace("\\s+".toRegex(), "").uppercase()
                    val amount = args.getString("amount").trim().replace(',', '.')
                    val currency = args.optString("currency", "EUR").trim().uppercase()
                    val vs = args.optString("variable_symbol", "").trim()
                    val cs = args.optString("constant_symbol", "").trim()
                    val ss = args.optString("specific_symbol", "").trim()
                    val due = args.optString("due_date", "").trim()
                    val note = args.optString("note", "").trim()
                    val cn = args.optString("beneficiary_name", "").trim()
                    val targetApp = args.optString("target_app", "com.example.bank").ifBlank { "com.example.bank" }
                    val enc = { v: String -> URLEncoder.encode(v, "UTF-8") }
                    val params = mutableListOf("V=1", "IBAN=${enc(iban)}", "AM=${enc(amount)}", "CC=${enc(currency)}")
                    if (due.isNotEmpty()) params.add("DT=${enc(due)}")
                    if (vs.isNotEmpty() || ss.isNotEmpty() || cs.isNotEmpty()) {
                        params.add("PI=${enc("/VS$vs/SS$ss/KS$cs")}")
                    }
                    if (note.isNotEmpty()) params.add("MSG=${enc(note)}")
                    if (cn.isNotEmpty()) params.add("CN=${enc(cn)}")
                    val paymeUrl = "https://payme.sk/?" + params.joinToString("&")
                    val intent = Intent(Intent.ACTION_VIEW, Uri.parse(paymeUrl)).apply {
                        setPackage(targetApp)
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    val launched = launchActivitySafely(intent)
                    val structured = JSONObject()
                        .put("targetApp", targetApp)
                        .put("handoffMode", "payme_deeplink")
                        .put("paymeUrl", paymeUrl)
                        .put("launched", launched)
                        .put("awaitingBiometricInBankApp", true)
                    toolOk("Staged payment $amount $currency -> $iban in $targetApp (launched=$launched). Confirm with physical fingerprint.", structured)
                }
                "phone.biometric.approve" -> {
                    val title = args.optString("title", "Approve sensitive action")
                    val subtitle = args.optString("subtitle", "")
                    val challenge = args.getString("challenge")
                    val res = Tier2BiometricApprovalActivity.requestBiometricSignature(
                        this,
                        title = title,
                        subtitle = subtitle,
                        challenge = challenge,
                    )
                    if (!res.optBoolean("approved", false)) {
                        return toolErr(res.optString("error", "Biometric approval rejected"))
                    }
                    toolOk("Hardware biometric signature verified", res)
                }
                "phone.location.get" -> {
                    val lm = getSystemService(android.location.LocationManager::class.java)
                    val available = lm != null && (
                        packageManager.hasSystemFeature(PackageManager.FEATURE_LOCATION_GPS) ||
                            packageManager.hasSystemFeature(PackageManager.FEATURE_LOCATION)
                    )
                    val enabled = runCatching { lm?.isLocationEnabled == true }.getOrDefault(false)
                    val gpsOn = runCatching {
                        lm?.isProviderEnabled(android.location.LocationManager.GPS_PROVIDER) == true
                    }.getOrDefault(enabled)
                    val payload = JSONObject()
                        .put("available", available)
                        .put("enabled", enabled)
                        .put("gps", gpsOn)
                    toolOk("location=${if (enabled) "on" else "off"}", payload)
                }
                "phone.location.set" -> {
                    val want = args.optBoolean("enabled", true)
                    val lm = getSystemService(android.location.LocationManager::class.java)
                    var applied = false
                    if (lm != null) {
                        applied = runCatching {
                            val m = lm.javaClass.getMethod(
                                "setLocationEnabledForUser",
                                Boolean::class.javaPrimitiveType,
                                android.os.UserHandle::class.java,
                            )
                            m.invoke(lm, want, android.os.Process.myUserHandle())
                            true
                        }.getOrDefault(false)
                    }
                    if (!applied) {
                        @Suppress("DEPRECATION")
                        val mode = if (want) {
                            Settings.Secure.LOCATION_MODE_HIGH_ACCURACY
                        } else {
                            Settings.Secure.LOCATION_MODE_OFF
                        }
                        @Suppress("DEPRECATION")
                        applied = runCatching {
                            Settings.Secure.putInt(contentResolver, Settings.Secure.LOCATION_MODE, mode)
                        }.getOrDefault(false)
                    }
                    val nowEnabled = runCatching { lm?.isLocationEnabled == true }.getOrDefault(want)
                    toolOk(
                        "location=${if (nowEnabled) "on" else "off"}",
                        JSONObject().put("available", lm != null).put("enabled", nowEnabled).put("applied", applied),
                    )
                }
                "phone.nfc.get" -> {
                    val nfc = runCatching { android.nfc.NfcAdapter.getDefaultAdapter(this) }.getOrNull()
                    val available = nfc != null || packageManager.hasSystemFeature(PackageManager.FEATURE_NFC)
                    val enabled = runCatching { nfc?.isEnabled == true }.getOrDefault(false)
                    toolOk(
                        "nfc=${if (enabled) "on" else "off"}",
                        JSONObject().put("available", available).put("enabled", enabled),
                    )
                }
                "phone.nfc.set" -> {
                    val want = args.optBoolean("enabled", true)
                    val nfc = runCatching { android.nfc.NfcAdapter.getDefaultAdapter(this) }.getOrNull()
                    if (nfc == null) return toolErr("NFC adapter unavailable")
                    val ok = runCatching {
                        val m = nfc.javaClass.getMethod(if (want) "enable" else "disable")
                        (m.invoke(nfc) as? Boolean) ?: true
                    }.getOrDefault(false)
                    toolOk(
                        "nfc=${if (want) "on" else "off"}",
                        JSONObject().put("available", true).put("enabled", want).put("applied", ok),
                    )
                }
                "phone.fingerprint.status" -> {
                    val hasFeature = packageManager.hasSystemFeature(PackageManager.FEATURE_FINGERPRINT)
                    var detected = hasFeature
                    var count = 0
                    runCatching {
                        val fmCls = Class.forName("android.hardware.fingerprint.FingerprintManager")
                        val fm = getSystemService(fmCls)
                        if (fm != null) {
                            detected = (fmCls.getMethod("isHardwareDetected").invoke(fm) as? Boolean) ?: hasFeature
                            val list = runCatching {
                                fmCls.getMethod("getEnrolledFingerprints").invoke(fm) as? List<*>
                            }.getOrNull()
                            if (list != null) {
                                count = list.size
                            } else {
                                val hasEnrolled = (fmCls.getMethod("hasEnrolledFingerprints").invoke(fm) as? Boolean) ?: false
                                count = if (hasEnrolled) 1 else 0
                            }
                        }
                    }
                    toolOk(
                        "fingerprint available=$detected enrolled=$count",
                        JSONObject().put("available", detected).put("count", count),
                    )
                }
                "phone.powersave.get" -> {
                    val pm = getSystemService(android.os.PowerManager::class.java)
                    val on = runCatching { pm?.isPowerSaveMode == true }.getOrDefault(false)
                    toolOk(
                        "powersave=${if (on) "on" else "off"}",
                        JSONObject().put("available", pm != null).put("enabled", on),
                    )
                }
                "phone.powersave.set" -> {
                    val want = args.optBoolean("enabled", true)
                    val pm = getSystemService(android.os.PowerManager::class.java)
                    val ok = if (pm != null) {
                        runCatching {
                            val m = pm.javaClass.getMethod("setPowerSaveModeEnabled", Boolean::class.javaPrimitiveType)
                            (m.invoke(pm, want) as? Boolean) ?: true
                        }.getOrDefault(false)
                    } else {
                        false
                    }
                    val now = runCatching { pm?.isPowerSaveMode == true }.getOrDefault(want)
                    toolOk(
                        "powersave=${if (now) "on" else "off"}",
                        JSONObject().put("available", pm != null).put("enabled", now).put("applied", ok),
                    )
                }
                "phone.audit.tail" -> {
                    val limit = args.optInt("limit", 25).coerceIn(1, 256)
                    val slice = auditLog.takeLast(limit)
                    val arr = JSONArray()
                    slice.forEach { arr.put(it) }
                    toolOk("${slice.size} audit entries", arr)
                }
                else -> toolErr("Unsupported tool in AOSP core bridge: $tool ($caller)")
            }
        } catch (e: Exception) {
            toolErr(e.message ?: e::class.java.simpleName)
        }
    }

    private fun buildSystemSnapshotJson(): JSONObject =
        JSONObject()
            .put("battery", buildBatteryJson(null))
            .put("wifi", buildWifiJson())
            .put("bluetooth", buildBluetoothJson())
            .put("brightness", buildBrightnessJson())
            .put("torch", buildTorchJson())
            .put("modem", buildModemJson())
            .put("sensor", orientationBridge?.buildSensorJson() ?: JSONObject())
            .put("notifications", buildNotificationsJson())
            .put("apps", buildLaunchableAppsJson())
            .put("dnsServers", buildDnsJson(null))

    private fun buildTorchJson(): JSONObject {
        if (torchCameraId == null) {
            runCatching {
                val camMgr = getSystemService(CameraManager::class.java)
                if (camMgr != null) {
                    val id = discoverTorchCameraId(camMgr)
                    torchCameraId = id
                    torchAvailable = id != null
                }
            }
        }
        val avail = torchAvailable
        val on = avail && torchEnabled
        return JSONObject()
            .put("available", avail)
            .put("enabled", on)
            .put("current", if (on) 1 else 0)
            .put("max", 1)
    }

    private fun buildBatteryJson(stickyIntent: Intent?): JSONObject {
        val intent = stickyIntent ?: runCatching {
            registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
        }.getOrNull()
        val level = intent?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
        val scale = intent?.getIntExtra(BatteryManager.EXTRA_SCALE, 100) ?: 100
        val bm = getSystemService(BatteryManager::class.java)
        val pct = if (level >= 0 && scale > 0) (level * 100.0) / scale else {
            (bm?.getIntProperty(BatteryManager.BATTERY_PROPERTY_CAPACITY) ?: 0).toDouble()
        }
        val status = intent?.getIntExtra(BatteryManager.EXTRA_STATUS, BatteryManager.BATTERY_STATUS_UNKNOWN)
            ?: BatteryManager.BATTERY_STATUS_UNKNOWN
        val plugged = intent?.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) ?: 0
        val present = intent?.getBooleanExtra(BatteryManager.EXTRA_PRESENT, true) ?: true
        val upowerState = when (status) {
            BatteryManager.BATTERY_STATUS_CHARGING -> 1
            BatteryManager.BATTERY_STATUS_DISCHARGING, BatteryManager.BATTERY_STATUS_NOT_CHARGING -> 2
            BatteryManager.BATTERY_STATUS_FULL -> 4
            else -> 0
        }
        val chargeRemainingMs = runCatching { bm?.computeChargeTimeRemaining() ?: -1L }.getOrDefault(-1L)
        return JSONObject()
            .put("percentage", pct.coerceIn(0.0, 100.0))
            .put("state", upowerState)
            .put("isPresent", present)
            .put("timeToEmpty", 0L)
            .put("timeToFull", if (chargeRemainingMs > 0) chargeRemainingMs / 1000L else 0L)
            .put("powerSupply", true)
            .put("onBattery", plugged == 0)
    }

    private fun syntheticWifiUuid(ssid: String): String {
        val hex = ssid.toByteArray(Charsets.UTF_8)
            .fold(0xCBF29CE484222325UL) { h, b -> (h xor (b.toULong() and 0xFFUL)) * 0x100000001B3UL }
            .toString(16).padStart(16, '0')
        return "0000andy-${hex.substring(0, 4)}-4000-8000-${hex.substring(4, 16)}"
    }

    @Suppress("DEPRECATION")
    private fun queryConfiguredWifiNetworks(wm: WifiManager?): List<WifiConfiguration> {
        if (wm == null) return emptyList()
        val priv = runCatching {
            val m = wm.javaClass.getMethod("getPrivilegedConfiguredNetworks")
            @Suppress("UNCHECKED_CAST")
            (m.invoke(wm) as? List<WifiConfiguration>)
        }.getOrNull()
        if (priv != null) return priv
        return runCatching { wm.configuredNetworks ?: emptyList() }.getOrDefault(emptyList())
    }

    @Suppress("DEPRECATION")
    private fun connectWifiNetwork(ssid: String, psk: String, securityHint: String): Boolean {
        val wm = getSystemService(WifiManager::class.java) ?: return false
        if (!wm.isWifiEnabled) {
            runCatching { wm.setWifiEnabled(true) }
        }
        val existing = queryConfiguredWifiNetworks(wm).firstOrNull {
            it.SSID?.trim('"') == ssid
        }
        val cfg = if (existing != null && psk.isEmpty()) {
            existing
        } else {
            WifiConfiguration().apply {
                SSID = "\"$ssid\""
                if (psk.isNotEmpty()) {
                    preSharedKey = "\"$psk\""
                    if (securityHint == "wpa3" || securityHint == "sae") {
                        runCatching {
                            val m = WifiConfiguration::class.java.getMethod("setSecurityParams", Int::class.javaPrimitiveType)
                            m.invoke(this, 4) // SECURITY_TYPE_SAE
                        }.onFailure {
                            allowedKeyManagement.set(WifiConfiguration.KeyMgmt.WPA_PSK)
                        }
                    } else {
                        allowedKeyManagement.set(WifiConfiguration.KeyMgmt.WPA_PSK)
                    }
                } else {
                    allowedKeyManagement.set(WifiConfiguration.KeyMgmt.NONE)
                }
            }
        }
        // Prefer Android's privileged WifiManager.connect(WifiConfiguration, ActionListener) SystemApi.
        val systemConnectOk = runCatching {
            val listenerCls = Class.forName("android.net.wifi.WifiManager\$ActionListener")
            val connectMethod = wm.javaClass.getMethod("connect", WifiConfiguration::class.java, listenerCls)
            connectMethod.invoke(wm, cfg, null)
            true
        }.getOrDefault(false)
        if (systemConnectOk) return true

        val netId = if (existing != null && psk.isEmpty()) existing.networkId else wm.addNetwork(cfg)
        if (netId == -1) return false
        wm.enableNetwork(netId, true)
        return wm.reconnect()
    }

    @Suppress("DEPRECATION")
    private fun forgetWifiNetwork(ssid: String, uuid: String): Boolean {
        val wm = getSystemService(WifiManager::class.java) ?: return false
        val matches = queryConfiguredWifiNetworks(wm).filter { cfg ->
            val clean = cfg.SSID?.trim('"') ?: ""
            (ssid.isNotEmpty() && clean == ssid) || (uuid.isNotEmpty() && syntheticWifiUuid(clean) == uuid)
        }
        if (matches.isEmpty()) return false
        var any = false
        for (cfg in matches) {
            val forgotSys = runCatching {
                val listenerCls = Class.forName("android.net.wifi.WifiManager\$ActionListener")
                val forgetMethod = wm.javaClass.getMethod("forget", Int::class.javaPrimitiveType, listenerCls)
                forgetMethod.invoke(wm, cfg.networkId, null)
                true
            }.getOrDefault(false)
            if (forgotSys || runCatching { wm.removeNetwork(cfg.networkId) }.getOrDefault(false)) {
                any = true
            }
        }
        return any
    }

    @Suppress("DEPRECATION")
    private fun buildWifiJson(): JSONObject {
        val wm = getSystemService(WifiManager::class.java)
        val cm = getSystemService(ConnectivityManager::class.java)
        val enabled = wm?.isWifiEnabled == true
        val wifiNet = activeWifiNetwork ?: runCatching {
            cm?.allNetworks?.firstOrNull { net ->
                cm.getNetworkCapabilities(net)?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true
            }
        }.getOrNull()
        val wifiCaps = runCatching { wifiNet?.let { cm?.getNetworkCapabilities(it) } }.getOrNull()
        val liveInfo = (wifiCaps?.transportInfo as? WifiInfo) ?: lastWifiInfo
        val legacyInfo = runCatching { wm?.connectionInfo }.getOrNull()
        val info = liveInfo ?: legacyInfo
        val rawSsidCandidates = listOfNotNull(
            liveInfo?.ssid?.trim('"'),
            legacyInfo?.ssid?.trim('"'),
        ).firstOrNull { it.isNotBlank() && it != "<unknown ssid>" } ?: ""
        val hasWifiTransport = wifiCaps?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true
        val connected = enabled && (
            hasWifiTransport ||
                (info != null && info.networkId != -1 && rawSsidCandidates.isNotBlank())
            )
        val rssi = when {
            liveInfo != null && liveInfo.rssi in -126..0 -> liveInfo.rssi
            legacyInfo != null && legacyInfo.rssi in -126..0 -> legacyInfo.rssi
            else -> -127
        }
        val strength = if (connected && rssi in -126..0) {
            ((rssi + 100) * 2).coerceIn(1, 100)
        } else 0
        val validated = (wifiCaps?.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) == true) || lastWifiValidated
        val ipAddr = runCatching {
            val lp = wifiNet?.let { cm?.getLinkProperties(it) } ?: cm?.getLinkProperties(cm.activeNetwork)
            lp?.linkAddresses
                ?.firstOrNull { !it.address.isLoopbackAddress && it.address is java.net.Inet4Address }
                ?.address?.hostAddress ?: lastWifiIp
        }.getOrDefault(lastWifiIp)
        val rawSsid = rawSsidCandidates.ifBlank { if (connected) "Wi-Fi" else "" }
        val hwAddr = runCatching { info?.macAddress?.takeIf { it.isNotBlank() } ?: "02:00:00:00:00:00" }
            .getOrDefault("02:00:00:00:00:00")
        val nmState = when {
            !enabled -> 20
            connected -> 70
            else -> 30
        }
        val connectivity = when {
            !enabled || !connected -> 1
            validated -> 4
            else -> 3
        }

        val configured = queryConfiguredWifiNetworks(wm)
        val savedSsids = HashSet<String>()
        val savedArr = JSONArray()
        for (cfg in configured) {
            val s = cfg.SSID?.trim('"') ?: ""
            if (s.isBlank() || !savedSsids.add(s)) continue
            val secured = !cfg.allowedKeyManagement.get(WifiConfiguration.KeyMgmt.NONE)
            savedArr.put(
                JSONObject()
                    .put("ssid", s)
                    .put("uuid", syntheticWifiUuid(s))
                    .put("secured", secured),
            )
        }

        val bestBySsid = LinkedHashMap<String, JSONObject>()
        val scanResults = if (enabled) runCatching { wm?.scanResults ?: emptyList() }.getOrDefault(emptyList()) else emptyList()
        for (sr in scanResults) {
            val s = sr.SSID?.trim() ?: ""
            if (s.isBlank()) continue
            val sig = WifiManager.calculateSignalLevel(sr.level, 101).coerceIn(0, 100)
            val prev = bestBySsid[s]
            if (prev != null && prev.optInt("strength", 0) >= sig) continue
            val capStr = sr.capabilities ?: ""
            val isSae = capStr.contains("SAE", ignoreCase = true)
            val isWpa2 = capStr.contains("RSN", ignoreCase = true) || capStr.contains("WPA2", ignoreCase = true)
            val isWpa1 = capStr.contains("WPA-", ignoreCase = true)
            val isWep = capStr.contains("WEP", ignoreCase = true)
            val isOwe = capStr.contains("OWE", ignoreCase = true) && !isSae && !isWpa2 && !isWpa1
            val secured = isSae || isWpa2 || isWpa1 || isWep
            // Standard NM 802.11 AP flags: PRIVACY=0x1, PAIR_CCMP=0x8, GROUP_CCMP=0x80, KEY_MGMT_PSK=0x100, KEY_MGMT_SAE=0x400, KEY_MGMT_OWE=0x800
            val flags = if (secured || isOwe) 0x1 else 0x0
            val wpaFlags = if (isWpa1) 0x188 else 0x0
            val rsnFlags = when {
                isSae -> 0x588
                isWpa2 -> 0x188
                isOwe -> 0x888
                else -> 0x0
            }
            bestBySsid[s] = JSONObject()
                .put("ssid", s)
                .put("bssid", sr.BSSID ?: "00:00:00:00:00:00")
                .put("strength", sig)
                .put("frequency", sr.frequency)
                .put("secured", secured)
                .put("flags", flags)
                .put("wpaFlags", wpaFlags)
                .put("rsnFlags", rsnFlags)
                .put("connected", connected && s == rawSsid)
                .put("known", savedSsids.contains(s) || (connected && s == rawSsid))
        }
        if (connected && !bestBySsid.containsKey(rawSsid)) {
            bestBySsid[rawSsid] = JSONObject()
                .put("ssid", rawSsid)
                .put("bssid", info?.bssid ?: "00:00:00:00:00:00")
                .put("strength", strength)
                .put("frequency", info?.frequency ?: 2412)
                .put("secured", true)
                .put("flags", 0x1)
                .put("wpaFlags", 0x0)
                .put("rsnFlags", 0x188)
                .put("connected", true)
                .put("known", true)
        }
        val networksArr = JSONArray()
        bestBySsid.values
            .sortedWith(compareByDescending<JSONObject> { it.optBoolean("connected") }.thenByDescending { it.optInt("strength") })
            .forEach { networksArr.put(it) }

        val hotspotOn = isWifiHotspotActive(wm)
        return JSONObject()
            .put("enabled", enabled)
            .put("connected", connected)
            .put("hotspotEnabled", hotspotOn)
            .put("ssid", if (connected) rawSsid else "")
            .put("signalStrength", strength)
            .put("state", nmState)
            .put("connectivity", connectivity)
            .put("ipAddress", ipAddr)
            .put("hwAddress", hwAddr)
            .put("networks", networksArr)
            .put("savedNetworks", savedArr)
    }

    private fun isWifiHotspotActive(wm: WifiManager?): Boolean {
        val w = wm ?: getSystemService(WifiManager::class.java) ?: return false
        return runCatching {
            val st = w.javaClass.getMethod("getWifiApState").invoke(w) as? Int ?: 11
            st == 13 || st == 12 // WIFI_AP_STATE_ENABLED (13) or ENABLING (12)
        }.getOrDefault(false)
    }

    private fun buildTetherJson(): JSONObject {
        val wm = getSystemService(WifiManager::class.java)
        val hotspotOn = isWifiHotspotActive(wm)
        var apSsid = "omandy"
        runCatching {
            val cfg = wm?.javaClass?.getMethod("getSoftApConfiguration")?.invoke(wm)
            val s = cfg?.javaClass?.getMethod("getSsid")?.invoke(cfg) as? String
            if (!s.isNullOrBlank()) apSsid = s
        }
        return JSONObject()
            .put("hotspotEnabled", hotspotOn)
            .put("ssid", apSsid)
    }

    private fun buildBluetoothJson(): JSONObject {
        val adapter = runCatching { getSystemService(BluetoothManager::class.java)?.adapter }.getOrNull()
        val powered = runCatching { adapter?.isEnabled == true }.getOrDefault(false)
        val name = runCatching { adapter?.name ?: "andy" }.getOrDefault("andy")
        val discovering = runCatching { adapter?.isDiscovering == true }.getOrDefault(false)
        val devicesArr = JSONArray()
        val bonded = runCatching { adapter?.bondedDevices ?: emptySet() }.getOrDefault(emptySet())
        for (dev in bonded) {
            devicesArr.put(
                JSONObject()
                    .put("address", dev.address ?: "00:00:00:00:00:00")
                    .put("name", runCatching { dev.name }.getOrNull() ?: dev.address ?: "Bluetooth Device")
                    .put("paired", true)
                    .put("connected", false)
                    .put("batteryPercentage", -1),
            )
        }
        return JSONObject()
            .put("powered", powered)
            .put("name", name)
            .put("alias", name)
            .put("discovering", discovering)
            .put("address", "02:00:00:00:00:01")
            .put("devices", devicesArr)
    }

    private fun buildBrightnessJson(): JSONObject {
        val raw = runCatching {
            Settings.System.getInt(contentResolver, Settings.System.SCREEN_BRIGHTNESS, 191)
        }.getOrDefault(191).coerceIn(0, 255)
        val pct = ((raw * 100) + 127) / 255
        return JSONObject()
            .put("percent", pct.coerceIn(0, 100))
            .put("current", raw)
            .put("max", 255)
    }

    private fun buildNotificationsJson(): JSONArray {
        val arr = JSONArray()
        val combined = ArrayList<JSONObject>()
        combined.addAll(AndyNotificationListenerService.snapshotAll())
        combined.addAll(trackedNotifications)
        for (item in combined) {
            val pkg = item.optString("packageName", "")
            val actArr = item.optJSONArray("actions") ?: JSONArray()
            val safe = if (isProtectedPackage(pkg)) {
                val appLabel = runCatching {
                    val ai = packageManager.getApplicationInfo(pkg, 0)
                    packageManager.getApplicationLabel(ai)?.toString()
                }.getOrNull()?.ifBlank { pkg } ?: pkg
                JSONObject()
                    .put("id", item.optString("id"))
                    .put("packageName", pkg)
                    .put("title", appLabel)
                    .put("text", "Tap to open in $appLabel")
                    .put("actions", actArr)
            } else {
                JSONObject()
                    .put("id", item.optString("id"))
                    .put("packageName", pkg)
                    .put("title", redactOtp(item.optString("title")))
                    .put("text", redactOtp(item.optString("text")))
                    .put("actions", actArr)
            }
            arr.put(safe)
        }
        return arr
    }

    private fun renderAndroidBadgedIconBase64(pkg: String): String? = runCatching {
        val drawable = packageManager.getApplicationIcon(pkg)
        val size = 192
        val bmp = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        val canvas = Canvas(bmp)

        // Draw real app icon inside crisp rounded square (leaves clean room for bottom-right badge)
        val pad = 8f
        val clipPath = GfxPath().apply {
            addRoundRect(RectF(pad, pad, size - pad, size - pad), 38f, 38f, GfxPath.Direction.CW)
        }
        canvas.save()
        canvas.clipPath(clipPath)
        drawable.setBounds(pad.toInt(), pad.toInt(), (size - pad).toInt(), (size - pad).toInt())
        drawable.draw(canvas)
        canvas.restore()

        // Draw unmistakable green Android robot badge bubble in bottom-right corner
        val cx = 148f
        val cy = 148f
        val ringPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.parseColor("#1F1F28")
            style = Paint.Style.FILL
        }
        val greenPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.parseColor("#3DDC84")
            style = Paint.Style.FILL
        }
        val whiteFill = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.WHITE
            style = Paint.Style.FILL
        }
        val whiteStroke = Paint(Paint.ANTI_ALIAS_FLAG).apply {
            color = Color.WHITE
            style = Paint.Style.STROKE
            strokeWidth = 4.2f
            strokeCap = Paint.Cap.ROUND
        }
        canvas.drawCircle(cx, cy, 40f, ringPaint)
        canvas.drawCircle(cx, cy, 34f, greenPaint)
        // Android antennae
        canvas.drawLine(cx - 8f, cy - 8f, cx - 15f, cy - 19f, whiteStroke)
        canvas.drawLine(cx + 8f, cy - 8f, cx + 15f, cy - 19f, whiteStroke)
        // Android dome head (semi-circle)
        val dome = RectF(cx - 19f, cy - 12f, cx + 19f, cy + 24f)
        canvas.drawArc(dome, 180f, 180f, true, whiteFill)
        // Two tiny green eye dots inside white dome
        canvas.drawCircle(cx - 7.5f, cy - 1f, 2.7f, greenPaint)
        canvas.drawCircle(cx + 7.5f, cy - 1f, 2.7f, greenPaint)

        val baos = ByteArrayOutputStream(8192)
        bmp.compress(Bitmap.CompressFormat.PNG, 100, baos)
        bmp.recycle()
        Base64.encodeToString(baos.toByteArray(), Base64.NO_WRAP)
    }.getOrNull()

    private fun buildLaunchableAppsJson(): JSONArray {
        val arr = JSONArray()
        val seen = HashSet<String>()
        // Stock AOSP apps superseded by native omamobile Linux apps (avoid duplicates in drawer).
        val hiddenStockDuplicates = setOf(
            "org.andy.agentcore",
            "org.andy.surfacehost",
            "org.omandy.launcher",
            "org.omandy.surfacehost",
            "org.chromium.webview_shell",
            "com.android.dialer",
            "com.android.contacts",
            "com.android.camera2",
            "com.android.documentsui",
            "com.android.settings",
            "com.android.messaging",
            "com.android.deskclock",
            "com.android.calculator2",
            "com.android.gallery3d",
            "com.android.calendar",
            "com.android.camera2",
            "org.chromium.webview_shell",
            "com.android.music",
            "com.android.soundrecorder",
            "com.android.gallery3d",
        )
        val launcherIntent = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
        val resolved = runCatching {
            packageManager.queryIntentActivities(launcherIntent, PackageManager.ResolveInfoFlags.of(0))
        }.getOrDefault(emptyList())
        for (ri in resolved.sortedBy { it.activityInfo?.packageName ?: "" }) {
            val pkg = ri.activityInfo?.packageName ?: continue
            if (!seen.add(pkg)) continue
            if (pkg in hiddenStockDuplicates) {
                continue
            }
            val label = runCatching { ri.loadLabel(packageManager)?.toString() }.getOrNull()?.ifBlank { pkg } ?: pkg
            arr.put(
                JSONObject()
                    .put("packageName", pkg)
                    .put("label", label)
                    .put("iconName", "andy-android-$pkg")
                    .put("launchable", true),
            )
        }
        return arr
    }

    private fun buildModemJson(incomingNumber: String = ""): JSONObject {
        val baseTm = runCatching { getSystemService(TelephonyManager::class.java) }.getOrNull()
        val activeSubId = SubscriptionManager.getDefaultDataSubscriptionId()
            .takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
            ?: SubscriptionManager.getDefaultVoiceSubscriptionId()
                .takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
            ?: SubscriptionManager.getDefaultSmsSubscriptionId()
        val tm = if (baseTm != null && activeSubId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) {
            baseTm.createForSubscriptionId(activeSubId)
        } else {
            baseTm
        }
        val telecom = runCatching { getSystemService(TelecomManager::class.java) }.getOrNull()
        val simState = runCatching { tm?.simState ?: TelephonyManager.SIM_STATE_UNKNOWN }.getOrDefault(TelephonyManager.SIM_STATE_UNKNOWN)
        val simReady = simState == TelephonyManager.SIM_STATE_READY
        val simAbsent = simState == TelephonyManager.SIM_STATE_ABSENT
        val ss = lastServiceState ?: runCatching { tm?.serviceState }.getOrNull()
        val opName = runCatching {
            ss?.operatorAlphaLong?.takeIf { it.isNotBlank() }
                ?: tm?.networkOperatorName?.takeIf { it.isNotBlank() }
                ?: tm?.simOperatorName
                ?: ""
        }.getOrDefault("")
        val opCode = runCatching {
            ss?.operatorNumeric?.takeIf { it.isNotBlank() } ?: tm?.networkOperator ?: ""
        }.getOrDefault("")
        val disp = lastDisplayInfo
        val overrideType = disp?.overrideNetworkType ?: TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_NONE
        val netType = runCatching {
            val dispNet = disp?.networkType ?: TelephonyManager.NETWORK_TYPE_UNKNOWN
            if (dispNet != TelephonyManager.NETWORK_TYPE_UNKNOWN) {
                dispNet
            } else {
                val d = tm?.dataNetworkType ?: TelephonyManager.NETWORK_TYPE_UNKNOWN
                if (d != TelephonyManager.NETWORK_TYPE_UNKNOWN) d else (tm?.voiceNetworkType ?: TelephonyManager.NETWORK_TYPE_UNKNOWN)
            }
        }.getOrDefault(TelephonyManager.NETWORK_TYPE_UNKNOWN)
        val tech = when {
            overrideType == TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_NR_NSA ||
                overrideType == TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_NR_ADVANCED ||
                netType == TelephonyManager.NETWORK_TYPE_NR -> "NR"
            netType == TelephonyManager.NETWORK_TYPE_LTE ||
                overrideType == TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_LTE_CA ||
                overrideType == TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_LTE_ADVANCED_PRO -> "LTE"
            netType == TelephonyManager.NETWORK_TYPE_HSPAP -> "HSPA+"
            netType == TelephonyManager.NETWORK_TYPE_HSPA ||
                netType == TelephonyManager.NETWORK_TYPE_HSDPA ||
                netType == TelephonyManager.NETWORK_TYPE_HSUPA -> "HSPA"
            netType == TelephonyManager.NETWORK_TYPE_UMTS -> "UMTS"
            netType == TelephonyManager.NETWORK_TYPE_EDGE -> "EDGE"
            netType == TelephonyManager.NETWORK_TYPE_GPRS -> "GPRS"
            netType == TelephonyManager.NETWORK_TYPE_GSM -> "GSM"
            else -> if (simReady && opName.isNotEmpty()) "LTE" else ""
        }
        val level = runCatching {
            val live = tm?.signalStrength?.level
            when {
                live != null && live in 0..4 -> live
                lastSignalLevel in 0..4 -> lastSignalLevel
                else -> 0
            }
        }.getOrDefault(lastSignalLevel.coerceIn(0, 4))
        // Map Android's 0..4 signal levels cleanly above ModemManager / StatusModel 25.01% bar thresholds
        // so level 1..4 always show 1..4 filled bars rather than rounding down to 0 empty bars at 25%.
        val signalPct = if (!simReady) {
            0
        } else {
            when (level) {
                0 -> 0
                1 -> 35
                2 -> 60
                3 -> 85
                else -> 100
            }
        }
        val cm = runCatching { getSystemService(ConnectivityManager::class.java) }.getOrNull()
        val hasCellularNet = runCatching {
            cm?.allNetworks?.any { net ->
                cm.getNetworkCapabilities(net)?.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) == true
            } == true
        }.getOrDefault(false)
        val dataEnabled = runCatching { tm?.isDataEnabled == true }.getOrDefault(false) ||
            hasCellularNet ||
            lastDataState == TelephonyManager.DATA_CONNECTED
        val roamingAllowed = runCatching {
            Settings.Global.getInt(contentResolver, Settings.Global.DATA_ROAMING, 1) != 0
        }.getOrDefault(true)
        val roamingNow = ss?.roaming ?: runCatching { tm?.isNetworkRoaming == true }.getOrDefault(false)
        val airplaneMode = runCatching {
            Settings.Global.getInt(contentResolver, Settings.Global.AIRPLANE_MODE_ON, 0) != 0
        }.getOrDefault(false)
        val inService = ss?.state == ServiceState.STATE_IN_SERVICE
        val registered = !airplaneMode && simReady && (inService || opName.isNotEmpty() || opCode.isNotEmpty() || tech.isNotEmpty())
        val (icsState, icsNumber, icsHasCall) = AndyInCallService.currentCallSnapshot()
        val coolingDown = !icsHasCall && AndyInCallService.isInDisconnectCooldown()
        val callStateInt = if (coolingDown) {
            TelephonyManager.CALL_STATE_IDLE
        } else {
            runCatching {
                @Suppress("DEPRECATION")
                tm?.callState ?: TelephonyManager.CALL_STATE_IDLE
            }.getOrDefault(TelephonyManager.CALL_STATE_IDLE)
        }
        val inCall = if (coolingDown) {
            false
        } else {
            icsHasCall || runCatching { telecom?.isInCall == true }.getOrDefault(false) || callStateInt != TelephonyManager.CALL_STATE_IDLE
        }
        val callState = when {
            icsHasCall -> icsState
            callStateInt == TelephonyManager.CALL_STATE_RINGING -> "ringing-in"
            callStateInt == TelephonyManager.CALL_STATE_OFFHOOK || inCall -> "active"
            else -> "idle"
        }
        val effectiveNumber = incomingNumber.ifBlank { icsNumber }
        return JSONObject()
            .put("present", tm != null)
            .put("simReady", simReady)
            .put("simAbsent", simAbsent)
            .put("registered", registered)
            .put("dataEnabled", dataEnabled)
            .put("dataConnected", registered && dataEnabled)
            .put("roamingAllowed", roamingAllowed)
            .put("roamingNow", roamingNow)
            .put("airplaneMode", airplaneMode)
            .put("operatorName", opName)
            .put("operatorCode", opCode)
            .put("tech", tech)
            .put("signalStrength", signalPct)
            .put("callState", callState)
            .put("inCall", inCall)
            .put("incomingNumber", effectiveNumber)
    }

    private fun buildDnsJson(lp: LinkProperties?): JSONArray {
        val arr = JSONArray()
        val props = lp ?: runCatching {
            val cm = getSystemService(ConnectivityManager::class.java)
            cm?.getLinkProperties(cm.activeNetwork)
        }.getOrNull()
        for (addr in props?.dnsServers ?: emptyList()) {
            addr.hostAddress?.let { arr.put(it) }
        }
        return arr
    }

    private fun buildHardwareInfoJson(): JSONObject {
        val dm = getSystemService(DisplayManager::class.java)
        val display = dm?.getDisplay(Display.DEFAULT_DISPLAY)
        val mode = display?.mode
        val widthPx = mode?.physicalWidth ?: resources.displayMetrics.widthPixels
        val heightPx = mode?.physicalHeight ?: resources.displayMetrics.heightPixels
        val maxHz = runCatching {
            display?.supportedModes
                ?.filter { it.physicalWidth == widthPx && it.physicalHeight == heightPx }
                ?.maxOfOrNull { it.refreshRate }
                ?: mode?.refreshRate
                ?: 60f
        }.getOrDefault(mode?.refreshRate ?: 60f)

        val cutoutRects = JSONArray()
        var safeInsetTop = 0
        var safeInsetBottom = 0
        var safeInsetLeft = 0
        var safeInsetRight = 0
        runCatching {
            val cutout = display?.cutout
            if (cutout != null) {
                safeInsetTop = cutout.safeInsetTop
                safeInsetBottom = cutout.safeInsetBottom
                safeInsetLeft = cutout.safeInsetLeft
                safeInsetRight = cutout.safeInsetRight
                for (r in cutout.boundingRects) {
                    cutoutRects.put(
                        JSONObject()
                            .put("left", r.left)
                            .put("top", r.top)
                            .put("right", r.right)
                            .put("bottom", r.bottom),
                    )
                }
            }
        }

        val corners = JSONObject()
            .put("topLeft", runCatching { display?.getRoundedCorner(RoundedCorner.POSITION_TOP_LEFT)?.radius ?: 0 }.getOrDefault(0))
            .put("topRight", runCatching { display?.getRoundedCorner(RoundedCorner.POSITION_TOP_RIGHT)?.radius ?: 0 }.getOrDefault(0))
            .put("bottomLeft", runCatching { display?.getRoundedCorner(RoundedCorner.POSITION_BOTTOM_LEFT)?.radius ?: 0 }.getOrDefault(0))
            .put("bottomRight", runCatching { display?.getRoundedCorner(RoundedCorner.POSITION_BOTTOM_RIGHT)?.radius ?: 0 }.getOrDefault(0))

        val statusBarHeightPx = runCatching {
            val resId = resources.getIdentifier("status_bar_height", "dimen", "android")
            if (resId > 0) resources.getDimensionPixelSize(resId) else 0
        }.getOrDefault(0)

        val displayObj = JSONObject()
            .put("widthPx", widthPx)
            .put("heightPx", heightPx)
            .put("refreshHz", Math.round(maxHz))
            .put("statusBarHeightPx", statusBarHeightPx)
            .put("safeInsetTop", safeInsetTop)
            .put("safeInsetBottom", safeInsetBottom)
            .put("safeInsetLeft", safeInsetLeft)
            .put("safeInsetRight", safeInsetRight)
            .put("cutoutRects", cutoutRects)
            .put("cornerRadiusPx", corners)

        return JSONObject()
            .put("device", Build.DEVICE ?: "unknown")
            .put("display", displayObj)
            .put("cameras", AndyCamera2Bridge.listCamerasJson(this))
    }

    private fun toolOk(text: String, structured: Any?): JSONObject {
        val obj = JSONObject()
            .put("isError", false)
            .put("content", JSONArray().put(JSONObject().put("type", "text").put("text", text)))
        if (structured != null) obj.put("structuredContent", structured)
        return obj
    }

    private fun toolErr(msg: String): JSONObject =
        JSONObject()
            .put("isError", true)
            .put("content", JSONArray().put(JSONObject().put("type", "text").put("text", msg)))

    private fun okJson(id: Any, result: JSONObject): String =
        JSONObject().put("jsonrpc", "2.0").put("id", id).put("result", result).toString()

    private fun errJson(id: Any, code: Int, msg: String): String =
        JSONObject()
            .put("jsonrpc", "2.0")
            .put("id", id)
            .put("error", JSONObject().put("code", code).put("message", msg))
            .toString()
}
