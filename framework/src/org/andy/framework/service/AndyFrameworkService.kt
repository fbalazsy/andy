// SPDX-License-Identifier: MIT
package org.andy.framework.service

import android.Manifest
import android.app.AppOpsManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.bluetooth.BluetoothA2dp
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothClass
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothHeadset
import android.bluetooth.BluetoothProfile
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.database.ContentObserver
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
import android.net.wifi.WifiInfo
import android.net.wifi.WifiManager
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.Looper
import android.os.Message
import android.os.Messenger
import android.os.PersistableBundle
import android.os.PowerManager
import android.os.Process
import android.os.SystemClock
import android.provider.Settings
import android.provider.Telephony
import android.system.Os
import android.telephony.CarrierConfigManager
import android.telephony.ServiceState
import android.telephony.SignalStrength
import android.telephony.SubscriptionManager
import android.telephony.TelephonyCallback
import android.telephony.TelephonyDisplayInfo
import android.telephony.TelephonyManager
import android.util.Log
import java.io.File
import java.util.concurrent.SynchronousQueue
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import org.andy.framework.impl.AppsServiceImpl
import org.andy.framework.impl.AudioServiceImpl
import org.andy.framework.impl.AuditLog
import org.andy.framework.impl.AuthServiceImpl
import org.andy.framework.impl.BluetoothServiceImpl
import org.andy.framework.impl.CalendarServiceImpl
import org.andy.framework.impl.CameraServiceImpl
import org.andy.framework.impl.ClipboardServiceImpl
import org.andy.framework.impl.Confirmations
import org.andy.framework.impl.ContactsServiceImpl
import org.andy.framework.impl.DisplayServiceImpl
import org.andy.framework.impl.FrameworkServiceImpl
import org.andy.framework.impl.HapticsServiceImpl
import org.andy.framework.impl.InputServiceImpl
import org.andy.framework.impl.LightsServiceImpl
import org.andy.framework.impl.LocationServiceImpl
import org.andy.framework.impl.MediaServiceImpl
import org.andy.framework.impl.NetworkServiceImpl
import org.andy.framework.impl.NfcServiceImpl
import org.andy.framework.impl.NotificationsServiceImpl
import org.andy.framework.impl.PowerServiceImpl
import org.andy.framework.impl.SensorsServiceImpl
import org.andy.framework.impl.SettingsServiceImpl
import org.andy.framework.impl.StorageServiceImpl
import org.andy.framework.impl.SupervisorClient
import org.andy.framework.impl.SystemServiceImpl
import org.andy.framework.impl.TelephonyServiceImpl
import org.andy.framework.impl.ThemeServiceImpl
import org.andy.framework.impl.TimeServiceImpl
import org.andy.framework.impl.UpgradeSessions
import org.andy.framework.impl.UsbServiceImpl
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.ServerPolicy
import org.andy.framework.varlink.Services
import org.andy.framework.varlink.TelephonyIdl
import org.andy.framework.varlink.VarlinkServer

/**
 * The framework component (spec/naming.yaml `framework`): a platform-signed foreground
 * service in user 0 that serves every org.andy Varlink interface on
 * `/data/andy/run/org.andy.Framework`.
 *
 * Peers are authenticated with SO_PEERCRED (root, this app and the session uid) and the
 * socket is labelled `andy_framework_socket`. Every accepted call is appended to the
 * [AuditLog] before it runs. The service also observes Android state for the Monitor
 * streams and reports screen wake-ups and resolver changes to org.andy.Supervisor.
 */
class AndyFrameworkService : Service() {
    companion object {
        internal const val TAG = "AndyFramework"
        const val SOCKET_PATH = "/data/andy/run/org.andy.Framework"
        private const val SOCKET_MODE = 438 // 0666; peer UID enforced by SELinux + SO_PEERCRED
        /** uid of the session user unless `ro.andy.session.uid` says otherwise. */
        const val DEFAULT_SESSION_UID = 10500
        private const val FOREGROUND_ID = 1001
        private const val SMS_DEDUPE_MILLIS = 15_000L

        @Volatile
        internal var active: AndyFrameworkService? = null
        private val smsLock = Any()
        private val pendingSms = ArrayDeque<TelephonyIdl.Sms>()
        private val recentSms = LinkedHashMap<String, Long>()

        /**
         * Reports an incoming message to the session. Messages arriving while no session
         * client monitors org.andy.Telephony are queued (64 at most) and delivered to the
         * next Monitor call; the same message seen twice within 15 s (SMS_DELIVER and
         * SMS_RECEIVED, inbox observer) is reported once.
         */
        fun onIncomingSms(context: Context, sender: String, body: String, timestampMillis: Long) {
            if (sender.isBlank() && body.isBlank()) return
            val now = System.currentTimeMillis()
            val sms = TelephonyIdl.Sms(
                id = 0,
                number = sender,
                text = body,
                timestampUsec = (if (timestampMillis > 0) timestampMillis else now) * 1000,
                incoming = true,
            )
            val svc: AndyFrameworkService?
            synchronized(smsLock) {
                recentSms.entries.removeIf { now - it.value > SMS_DEDUPE_MILLIS }
                val key = "$sender\u0000$body"
                if (recentSms.containsKey(key)) return
                recentSms[key] = now
                svc = active
                if (svc == null || !svc.telephony.hasSubscribers) {
                    if (pendingSms.size >= 64) pendingSms.removeFirst()
                    pendingSms.addLast(sms)
                    if (svc == null) runCatching { context.startForegroundService(Intent(context, AndyFrameworkService::class.java)) }
                    return
                }
            }
            val s = svc ?: return
            s.executor.execute {
                // `andy/background` (hosting `andyd`) stays unfrozen during screen-off; publish
                // directly without thawing `andy/gui` or waking the panel in-pocket.
                s.telephony.publishSms(sms)
            }
        }
    }

    internal val executor = ThreadPoolExecutor(
        4,
        64,
        60L,
        TimeUnit.SECONDS,
        SynchronousQueue(),
        { r -> Thread(r, "andy-framework").apply { isDaemon = true } },
        ThreadPoolExecutor.AbortPolicy(),
    ).apply { allowCoreThreadTimeOut(true) }
    internal val audit = AuditLog()
    internal val confirmations = Confirmations()
    internal val supervisor = SupervisorClient()

    internal lateinit var apps: AppsServiceImpl
    internal lateinit var audio: AudioServiceImpl
    internal lateinit var bluetooth: BluetoothServiceImpl
    internal lateinit var camera: CameraServiceImpl
    internal lateinit var display: DisplayServiceImpl
    internal lateinit var network: NetworkServiceImpl
    internal lateinit var nfc: NfcServiceImpl
    internal lateinit var notifications: NotificationsServiceImpl
    internal lateinit var power: PowerServiceImpl
    internal lateinit var sensors: SensorsServiceImpl
    internal lateinit var telephony: TelephonyServiceImpl
    internal lateinit var usb: UsbServiceImpl
    private lateinit var server: VarlinkServer
    private lateinit var eventThread: HandlerThread
    private lateinit var eventHandler: Handler

    private fun postEvent(task: () -> Unit) {
        if (!running) return
        if (::eventHandler.isInitialized) {
            eventHandler.post {
                if (running) runCatching(task).onFailure { Log.w(TAG, "Event handler error: ${it.message}") }
            }
        }
    }

    internal fun postDelayedEvent(delayMs: Long, task: () -> Unit) {
        if (!running) return
        if (::eventHandler.isInitialized) {
            eventHandler.postDelayed({
                if (running) runCatching(task).onFailure { Log.w(TAG, "Delayed event error: ${it.message}") }
            }, delayMs)
        }
    }

    @Volatile private var running = false
    private var listener: LocalServerSocket? = null
    private var audioBridge: AudioFifoBridge? = null
    internal var orientationBridge: OrientationTracker? = null
    private var stateReceiver: BroadcastReceiver? = null
    private var btPairingReceiver: BroadcastReceiver? = null
    private var packageReceiver: BroadcastReceiver? = null
    private var brightnessObserver: ContentObserver? = null
    private var mobileDataObserver: ContentObserver? = null
    private var smsInboxObserver: ContentObserver? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private var wifiNetworkCallback: ConnectivityManager.NetworkCallback? = null
    private var telephonyCallback: TelephonyCallback? = null
    private var telephonyCallbackManager: TelephonyManager? = null
    private var torchCallback: CameraManager.TorchCallback? = null
    private var defaultDisplayListener: android.hardware.display.DisplayManager.DisplayListener? = null
    @Volatile
    private var lastDefaultDisplayAwake: Boolean = true

    private fun handleDefaultDisplayAwake(awake: Boolean) {
        if (lastDefaultDisplayAwake == awake) return
        lastDefaultDisplayAwake = awake
        orientationBridge?.setScreenAwake(awake)
        sensors.setScreenAwake(awake)
        VirtualWindowManager.setScreenAwake(awake)
        if (awake) {
            val cm = getSystemService(ConnectivityManager::class.java)
            cm?.activeNetwork?.let { net ->
                val lp = cm.getLinkProperties(net)
                forwardDns(lp)
                network.dnsChanged(lp)
            }
            allowSessionNetworking()
        }
    }
    @Volatile private var lastIncomingWakeMs: Long = 0L
    @Volatile private var lastDns: Pair<List<String>, List<String>>? = null

    @Volatile internal var activeWifiNetwork: Network? = null
    @Volatile internal var lastWifiInfo: WifiInfo? = null
    @Volatile internal var lastWifiIp: String = ""
    @Volatile internal var lastSignalLevel: Int = -1
    @Volatile internal var lastServiceState: ServiceState? = null
    @Volatile internal var lastDisplayInfo: TelephonyDisplayInfo? = null
    @Volatile internal var lastDataState: Int = TelephonyManager.DATA_UNKNOWN
    @Volatile internal var lastIncomingNumber: String = ""
    @Volatile internal var torchCameraId: String? = null
    @Volatile internal var torchEnabled: Boolean = false

    /*
     * The surface app binds this service and registers a Messenger (what = 1) through which
     * activities are started as its top-app (what = 2, data: "intent", "options") and the
     * session output transform is set (what = 3, arg1 = 0..3).
     */
    @Volatile private var surfaceLauncher: Messenger? = null
    @Volatile private var lastDisplayTransform: Int = 0
    @Volatile private var lastSurfaceFocusable: Boolean = true
    private val serviceMessenger = Messenger(Handler(Looper.getMainLooper()) { msg ->
        if (msg.what == 1 && msg.replyTo != null) {
            surfaceLauncher = msg.replyTo
            Log.i(TAG, "Surface registered its launcher")
            val tr = lastDisplayTransform
            if (tr != 0) runCatching { msg.replyTo.send(Message.obtain(null, 3, tr, 0)) }
            if (!lastSurfaceFocusable) {
                runCatching { msg.replyTo.send(Message.obtain(null, 4, 0, 0)) }
            }
            true
        } else {
            false
        }
    })

    /** Sets Display 0 surface focusability; false while an embedded VirtualDisplay IME is active. */
    internal fun setSurfaceFocusable(focusable: Boolean): Boolean {
        lastSurfaceFocusable = focusable
        val proxy = surfaceLauncher ?: return false
        return runCatching {
            proxy.send(Message.obtain(null, 4, if (focusable) 1 else 0, 0))
            true
        }.getOrDefault(false)
    }

    /** Sets the session output transform (0..3, quarter turns); false when the surface is not bound. */
    internal fun setSurfaceTransform(transform: Int): Boolean {
        val tr = transform and 3
        lastDisplayTransform = tr
        val proxy = surfaceLauncher ?: return false
        return runCatching { proxy.send(Message.obtain(null, 3, tr, 0)); true }.getOrDefault(false)
    }

    /** Starts [intent] through the surface (so it may use its top-app state), else directly. */
    internal fun launchActivity(intent: Intent, options: Bundle? = null): Boolean {
        intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        surfaceLauncher?.let { proxy ->
            val sent = runCatching {
                proxy.send(Message.obtain(null, 2).apply {
                    data = Bundle().apply {
                        putParcelable("intent", intent)
                        if (options != null) putBundle("options", options)
                    }
                })
                true
            }.getOrDefault(false)
            if (sent) return true
            surfaceLauncher = null
        }
        return runCatching {
            if (options != null) startActivity(intent, options) else startActivity(intent)
            true
        }.onFailure {
            Log.w(TAG, "startActivity failed for ${intent.`package` ?: intent.action}: ${it.message}")
        }.getOrDefault(false)
    }

    override fun onCreate() {
        super.onCreate()
        startForegroundNotice()
        running = true

        eventThread = HandlerThread("andy-framework-events").apply { start() }
        eventHandler = Handler(eventThread.looper)

        val services = Services(
            apps = AppsServiceImpl(this).also { apps = it },
            audio = AudioServiceImpl(this).also { audio = it },
            auth = AuthServiceImpl(this),
            bluetooth = BluetoothServiceImpl(this).also { bluetooth = it },
            calendar = CalendarServiceImpl(this),
            camera = CameraServiceImpl(this).also { camera = it },
            clipboard = ClipboardServiceImpl(this),
            contacts = ContactsServiceImpl(this),
            display = DisplayServiceImpl(this).also { display = it },
            framework = FrameworkServiceImpl { server },
            haptics = HapticsServiceImpl(this),
            input = InputServiceImpl(this),
            lights = LightsServiceImpl(this),
            location = LocationServiceImpl(this),
            media = MediaServiceImpl(this),
            network = NetworkServiceImpl(this).also { network = it },
            nfc = NfcServiceImpl(this).also { nfc = it },
            notifications = NotificationsServiceImpl(this).also { notifications = it },
            power = PowerServiceImpl(this).also { power = it },
            sensors = SensorsServiceImpl(this).also { sensors = it },
            settings = SettingsServiceImpl(this),
            storage = StorageServiceImpl(),
            system = SystemServiceImpl(this),
            telephony = TelephonyServiceImpl(this).also { telephony = it },
            theme = ThemeServiceImpl(this),
            time = TimeServiceImpl(this),
            usb = UsbServiceImpl(this).also { usb = it },
        )
        server = VarlinkServer(policy, services)
        active = this

        // Bind /data/andy/run/org.andy.Framework immediately so Linux `andyd` connects with zero backoff.
        Thread({ serve() }, "andy-framework-accept").apply { isDaemon = true }.start()
        Log.i(TAG, "Serving org.andy interfaces on $SOCKET_PATH")

        AndyNotificationListenerService.onChanged = { removedKey -> postEvent { notifications.changed(removedKey) } }
        AndyInCallService.stateChangeListener = { postEvent { telephony.modemChanged() } }
        AndyInCallService.incomingCallRingingListener = { postEvent { wakeForIncomingCall() } }
        AndyInCallService.ringingEndedListener = { postEvent { audio.setRingingInternal(false) } }
        AndyInCallService.fallbackIncomingNumber = { lastIncomingNumber }
        audioBridge = AudioFifoBridge(this).also { it.start() }
        orientationBridge = OrientationTracker(
            context = this,
            onPhysicalOrientationChanged = { postEvent { display.orientationChanged() } },
            onAppOrientationChanged = { pkg, hint -> postEvent { display.appOrientationChanged(pkg, hint) } },
        ).also { it.start() }
        registerObservers()

        // Run one-time/idempotent Android provisioning off the main thread (never blocks socket bind).
        executor.execute {
            allowPhantomProcesses()
            disableDoubleTapPowerCamera()
            allowSessionNetworking()
            grantRuntimePermissions()
            enableNotificationListener()
            takeRoleIfUnset(android.app.role.RoleManager.ROLE_DIALER, "dialer_default_application")
            takeRoleIfUnset(android.app.role.RoleManager.ROLE_SMS, "sms_default_application")
        }
        android.os.Handler(android.os.Looper.getMainLooper()).postDelayed({
            if (running) {
                executor.execute {
                    routeSmsOver3gppWithoutVolte()
                    signalModemUiReady()
                }
            }
        }, 2500L)
    }

    private val policy = object : ServerPolicy {
        private val sessionUid = systemProperty("ro.andy.session.uid").toIntOrNull() ?: DEFAULT_SESSION_UID

        override fun peerAllowed(uid: Int): Boolean {
            val ok = uid == 0 || uid == Process.myUid() || uid == sessionUid
            if (!ok) {
                Log.w(TAG, "Refused peer uid=$uid")
                audit.append("uid=$uid", "connect", "refused")
            }
            return ok
        }

        // org.andy.Auth.Confirm carries `authorization: confirm` because it is the confirmation:
        // the user answers the biometric prompt it shows.
        override fun confirmationValid(token: String?, method: String): Boolean =
            method == "org.andy.Auth.Confirm" || confirmations.consume(token, method)

        override fun audit(call: CallContext) {
            audit.append("uid=${call.uid} pid=${call.pid}", call.method, "accepted")
        }
    }

    internal fun peerAllowed(uid: Int): Boolean = policy.peerAllowed(uid)

    private fun serve() {
        try {
            File(SOCKET_PATH).parentFile?.mkdirs()
            File(SOCKET_PATH).delete()
            val bindSock = LocalSocket(LocalSocket.SOCKET_STREAM)
            val fd = try {
                bindSock.bind(LocalSocketAddress(SOCKET_PATH, LocalSocketAddress.Namespace.FILESYSTEM))
                // Keep a duplicate and close the binding LocalSocket at once, so its finalizer
                // can never close the descriptor LocalServerSocket listens on.
                Os.dup(bindSock.fileDescriptor)
            } finally {
                runCatching { bindSock.close() }
            }
            Os.chmod(SOCKET_PATH, SOCKET_MODE)
            Os.listen(fd, 16)
            val srv = LocalServerSocket(fd)
            listener = srv
            while (running) {
                val client = srv.accept()
                val cred = runCatching { client.peerCredentials }.getOrNull()
                val uid = cred?.uid ?: -1
                if (!peerAllowed(uid)) {
                    runCatching { client.close() }
                    continue
                }
                try {
                    executor.execute {
                        if (!UpgradeSessions.handle(this, client)) server.serve(client)
                    }
                } catch (_: RejectedExecutionException) {
                    Log.w(TAG, "Framework executor saturated; closing incoming client uid=$uid")
                    runCatching { client.close() }
                }
            }
        } catch (e: Exception) {
            if (running) Log.e(TAG, "Varlink listener on $SOCKET_PATH failed", e)
        }
    }

    private fun allowPhantomProcesses() {
        runCatching {
            Settings.Global.putString(contentResolver, "settings_enable_monitor_phantom_procs", "false")
        }.onFailure { Log.w(TAG, "settings_enable_monitor_phantom_procs: ${it.message}") }
        runCatching {
            Class.forName("android.provider.DeviceConfig")
                .getMethod("setProperty", String::class.java, String::class.java, String::class.java, Boolean::class.javaPrimitiveType)
                .invoke(null, "activity_manager", "max_phantom_processes", Int.MAX_VALUE.toString(), false)
        }.onFailure { Log.w(TAG, "max_phantom_processes: ${it.message}") }
    }

    /**
     * Disables Android's double-tap-power camera shortcut (`SecureCameraActivity`) so rapid
     * power presses while waking the Linux session never spawn an invisible Android camera
     * activity behind `SurfaceActivity` or onto an embedded VirtualDisplay.
     */
    private fun disableDoubleTapPowerCamera() {
        for ((key, value) in listOf(
            "camera_double_tap_power_gesture_disabled" to "1",
            "double_tap_power_button_gesture_enabled" to "0",
            "double_tap_power_button_gesture" to "0",
        )) {
            runCatching {
                Settings.Secure.putString(contentResolver, key, value)
            }.onFailure { Log.w(TAG, "Settings.Secure.$key: ${it.message}") }
        }
    }

    /**
     * Signal radio OEM hook tunnel (`QCRIL_EVT_HOOK_SET_ATEL_UI_STATUS = 0x8001A`, payload `1`)
     * on platforms that ship `com.qualcomm.qcrilmsgtunnel`. When modem power-on optimization is
     * enabled, the RIL buffers incoming MT SMS until the UI-ready hook is acknowledged.
     */
    private fun signalModemUiReady() {
        runCatching {
            val intent = Intent().apply {
                component = android.content.ComponentName(
                    "com.qualcomm.qcrilmsgtunnel",
                    "com.qualcomm.qcrilmsgtunnel.QcrilMsgTunnelService",
                )
            }
            if (packageManager.resolveService(intent, 0) == null) return
            val conn = object : android.content.ServiceConnection {
                override fun onServiceConnected(
                    name: android.content.ComponentName?,
                    service: IBinder?,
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
                                    service.transact(IBinder.FIRST_CALL_TRANSACTION, data, reply, 0)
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
            bindService(intent, conn, Context.BIND_AUTO_CREATE)
        }.onFailure {
            Log.w(TAG, "signalModemUiReady skipped: ${it.message}")
        }
    }

    /** Allows the session uid through the eBPF firewall chains that gate background apps. */
    private fun allowSessionNetworking() {
        val uid = systemProperty("ro.andy.session.uid").toIntOrNull() ?: DEFAULT_SESSION_UID
        runCatching {
            val cm = getSystemService(ConnectivityManager::class.java) ?: return
            val setRule = cm.javaClass.getMethod(
                "setUidFirewallRule", Int::class.javaPrimitiveType, Int::class.javaPrimitiveType, Int::class.javaPrimitiveType,
            )
            // Chains: 1 DOZABLE, 3 POWERSAVE, 4 RESTRICTED, 5 LOW_POWER_STANDBY, 6 BACKGROUND; rule 1 = ALLOW.
            for (chain in intArrayOf(1, 3, 4, 5, 6)) runCatching { setRule.invoke(cm, chain, uid, 1) }
        }.onFailure { Log.w(TAG, "Firewall rules for uid $uid: ${it.message}") }
    }

    private fun grantRuntimePermissions() {
        val pm = packageManager
        val grant = runCatching {
            pm.javaClass.getMethod("grantRuntimePermission", String::class.java, String::class.java, android.os.UserHandle::class.java)
        }.getOrNull() ?: return
        // Order matters on Android 12+: ACCESS_COARSE_LOCATION must precede ACCESS_FINE_LOCATION.
        val perms = listOf(
            Manifest.permission.CAMERA,
            Manifest.permission.RECORD_AUDIO,
            Manifest.permission.CALL_PHONE,
            Manifest.permission.READ_PHONE_STATE,
            Manifest.permission.READ_CALL_LOG,
            Manifest.permission.SEND_SMS,
            Manifest.permission.RECEIVE_SMS,
            Manifest.permission.READ_SMS,
            Manifest.permission.RECEIVE_MMS,
            Manifest.permission.RECEIVE_WAP_PUSH,
            Manifest.permission.ANSWER_PHONE_CALLS,
            Manifest.permission.ACCESS_COARSE_LOCATION,
            Manifest.permission.ACCESS_FINE_LOCATION,
            Manifest.permission.BLUETOOTH_CONNECT,
            Manifest.permission.BLUETOOTH_SCAN,
            Manifest.permission.BLUETOOTH_ADVERTISE,
            Manifest.permission.POST_NOTIFICATIONS,
            Manifest.permission.READ_CONTACTS,
        )
        val user = Process.myUserHandle()
        for (perm in perms) {
            if (checkSelfPermission(perm) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
                runCatching { grant.invoke(pm, packageName, perm, user) }
            }
        }
        runCatching {
            AppOpsManager::class.java
                .getMethod("setUidMode", String::class.java, Int::class.javaPrimitiveType, Int::class.javaPrimitiveType)
                .invoke(getSystemService(AppOpsManager::class.java), AppOpsManager.OPSTR_CAMERA, Process.myUid(), AppOpsManager.MODE_ALLOWED)
        }
        // Applied after user 0 CE unlock (unlike init.rc boot_completed triggers) so Power+VolUp
        // cannot silently trap STREAM_RING in RINGER_MODE_VIBRATE behind the session UI.
        runCatching {
            if (Settings.Secure.getInt(contentResolver, "volume_hush_gesture", 0) != 0) {
                Settings.Secure.putInt(contentResolver, "volume_hush_gesture", 0)
            }
        }
    }

    private fun enableNotificationListener() {
        runCatching {
            val component = ComponentName(this, AndyNotificationListenerService::class.java).flattenToString()
            val current = Settings.Secure.getString(contentResolver, "enabled_notification_listeners") ?: ""
            val entries = current.split(":").filter { it.isNotBlank() }.toMutableSet()
            if (entries.add(component)) {
                Settings.Secure.putString(contentResolver, "enabled_notification_listeners", entries.joinToString(":"))
            }
        }.onFailure { Log.w(TAG, "Notification listener registration: ${it.message}") }
    }

    /** Claims [role] only when no app currently holds it, preserving user-selected defaults across restarts. */
    private fun takeRoleIfUnset(role: String, legacySetting: String) {
        val currentLegacy = runCatching {
            Settings.Secure.getString(contentResolver, legacySetting)?.trim()
        }.getOrNull()
        if (!currentLegacy.isNullOrEmpty()) return
        val rm = getSystemService(android.app.role.RoleManager::class.java) ?: return
        val currentHolders = runCatching {
            @Suppress("UNCHECKED_CAST")
            rm.javaClass.getMethod("getRoleHolders", String::class.java)
                .invoke(rm, role) as? List<String>
        }.recoverCatching {
            @Suppress("UNCHECKED_CAST")
            rm.javaClass.getMethod("getRoleHoldersAsUser", String::class.java, android.os.UserHandle::class.java)
                .invoke(rm, role, Process.myUserHandle()) as? List<String>
        }.getOrNull() ?: return
        if (currentHolders.any { it.isNotBlank() }) return
        runCatching {
            rm.javaClass.getMethod(
                "addRoleHolderAsUser", String::class.java, String::class.java, Int::class.javaPrimitiveType,
                android.os.UserHandle::class.java, java.util.concurrent.Executor::class.java, java.util.function.Consumer::class.java,
            ).invoke(rm, role, packageName, 0, Process.myUserHandle(), executor,
                java.util.function.Consumer<Boolean> { ok -> Log.i(TAG, "$role assigned: $ok") })
        }.onFailure { Log.w(TAG, "$role: ${it.message}") }
        runCatching { Settings.Secure.putString(contentResolver, legacySetting, packageName) }
    }

    /**
     * Where VoLTE is not provisioned by the carrier but the default carrier config still
     * enables SMS over IMS, IMS can register for SMS over IP and incoming 3GPP messages stall
     * at the SMSC. Disable SMS over IMS for that subscription; voice is unaffected.
     */
    private fun routeSmsOver3gppWithoutVolte() {
        runCatching {
            val ccm = getSystemService(CarrierConfigManager::class.java) ?: return
            val subId = SubscriptionManager.getDefaultSmsSubscriptionId().takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
                ?: SubscriptionManager.getDefaultVoiceSubscriptionId().takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
                ?: return
            val cfg = ccm.getConfigForSubId(subId) ?: return
            if (!cfg.getBoolean("carrier_volte_provisioned_bool", false) && cfg.getBoolean("imssms.sms_over_ims_supported_bool", false)) {
                val override = PersistableBundle().apply { putBoolean("imssms.sms_over_ims_supported_bool", false) }
                ccm.javaClass.getMethod("overrideConfig", Int::class.javaPrimitiveType, PersistableBundle::class.java, Boolean::class.javaPrimitiveType)
                    .invoke(ccm, subId, override, true)
                Log.i(TAG, "SMS over IMS disabled for subId=$subId (VoLTE not provisioned)")
            }
        }.onFailure { Log.w(TAG, "SMS over IMS check skipped: ${it.message}") }
    }

    /** Delivers queued messages and unread inbox rows to a new Telephony monitor. */
    internal fun flushPendingSms() {
        val queued = synchronized(smsLock) { pendingSms.toList().also { pendingSms.clear() } }
        for (sms in queued) telephony.publishSms(sms)
        replayUnreadInbox()
    }

    /**
     * Reports unread inbox rows (`read = 0`) to the session and marks them read, so a
     * message stored while no session client listened (early boot, process restart,
     * another insertion path) is still delivered once.
     */
    private fun replayUnreadInbox() {
        if (!telephony.hasSubscribers) return
        runCatching {
            val ids = mutableListOf<Long>()
            contentResolver.query(
                Telephony.Sms.Inbox.CONTENT_URI,
                arrayOf(Telephony.Sms._ID, Telephony.Sms.ADDRESS, Telephony.Sms.BODY, Telephony.Sms.DATE),
                "${Telephony.Sms.READ} = 0", null, "${Telephony.Sms.DATE} ASC",
            )?.use { c ->
                while (c.moveToNext()) {
                    val sender = c.getString(1)?.trim().orEmpty()
                    val body = c.getString(2).orEmpty()
                    if (sender.isNotEmpty() || body.isNotEmpty()) onIncomingSms(this, sender, body, c.getLong(3))
                    ids.add(c.getLong(0))
                }
            }
            val read = android.content.ContentValues().apply {
                put(Telephony.Sms.READ, 1)
                put(Telephony.Sms.SEEN, 1)
            }
            for (id in ids) {
                contentResolver.update(Telephony.Sms.Inbox.CONTENT_URI, read, "${Telephony.Sms._ID} = ?", arrayOf(id.toString()))
            }
        }.onFailure { Log.w(TAG, "Inbox replay failed: ${it.message}") }
    }

    private fun startForegroundNotice() {
        runCatching {
            val channelId = "andy_framework"
            getSystemService(NotificationManager::class.java)?.createNotificationChannel(
                NotificationChannel(channelId, "andy framework", NotificationManager.IMPORTANCE_MIN).apply { setShowBadge(false) },
            )
            val notice = Notification.Builder(this, channelId)
                .setContentTitle("andy framework running")
                .setSmallIcon(android.R.drawable.stat_notify_sync_noanim)
                .setOngoing(true)
                .build()
            val special = ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
            val camera = ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
            val mic = ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
            // Camera and microphone types are refused while no top-app holds the capability.
            runCatching { startForeground(FOREGROUND_ID, notice, special or camera or mic) }
                .recoverCatching { startForeground(FOREGROUND_ID, notice, special or camera) }
                .recoverCatching { startForeground(FOREGROUND_ID, notice, special) }
                .getOrThrow()
        }.onFailure { Log.w(TAG, "startForeground: ${it.message}") }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startForegroundNotice()
        allowSessionNetworking()
        return START_STICKY
    }

    override fun onBind(intent: Intent?): IBinder = serviceMessenger.binder

    override fun onDestroy() {
        running = false
        if (active === this) active = null
        AndyNotificationListenerService.onChanged = null
        AndyInCallService.stateChangeListener = null
        AndyInCallService.incomingCallRingingListener = null
        AndyInCallService.ringingEndedListener = null
        AndyInCallService.fallbackIncomingNumber = null
        runCatching { audio.setRingingInternal(false) }
        runCatching { audioBridge?.stop() }
        audioBridge = null
        runCatching { orientationBridge?.stop() }
        orientationBridge = null
        unregisterObservers()
        runCatching { listener?.close() }
        File(SOCKET_PATH).delete()
        runCatching { camera.close() }
        runCatching { sensors.close() }
        runCatching { power.close() }
        for (hub in listOf(apps.hub, audio.hub, bluetooth.hub, camera.hub, display.hub, network.hub, nfc.hub, notifications.hub, power.hub, telephony.hub, usb.hub)) {
            hub.close()
        }
        runCatching { server.shutdown() }
        runCatching { if (::eventThread.isInitialized) eventThread.quitSafely() }
        executor.shutdownNow()
        super.onDestroy()
    }

    /**
     * Wakes Display 0 and synchronously thaws `andy/gui` when an incoming call begins ringing so
     * the session's incoming-call UI is thawed before `telephony.modemChanged()` is published and
     * renders immediately over the lockscreen even from deep sleep or while a VirtualDisplay keeps
     * global `PowerManager.isInteractive` true.
     */
    internal fun wakeForIncomingCall() {
        val dm = getSystemService(android.hardware.display.DisplayManager::class.java)
        val d0State = dm?.getDisplay(android.view.Display.DEFAULT_DISPLAY)?.state
        val d0Asleep = d0State != null &&
            d0State != android.view.Display.STATE_ON &&
            d0State != android.view.Display.STATE_ON_SUSPEND
        val pm = getSystemService(PowerManager::class.java)
        if (pm != null && (!pm.isInteractive || d0Asleep)) {
            val woke = runCatching {
                PowerManager::class.java.getMethod(
                    "wakeUp",
                    Long::class.javaPrimitiveType,
                    Int::class.javaPrimitiveType,
                    String::class.java,
                ).invoke(pm, SystemClock.uptimeMillis(), 2 /* WAKE_REASON_APPLICATION */, "andy:incoming-call")
                true
            }.getOrDefault(false)
            if (!woke) {
                runCatching {
                    @Suppress("DEPRECATION")
                    val wl = pm.newWakeLock(
                        PowerManager.SCREEN_BRIGHT_WAKE_LOCK or PowerManager.ACQUIRE_CAUSES_WAKEUP,
                        "andy:incoming-call-wake",
                    )
                    wl.acquire(3_000L)
                }
            }
        }
        val now = SystemClock.uptimeMillis()
        if (d0Asleep || !lastDefaultDisplayAwake || now - lastIncomingWakeMs > 1_500L) {
            lastIncomingWakeMs = now
            supervisor.setScreen(true)
        }
    }

    /** Forwards the resolver configuration of the default network to the supervisor when it changed. */
    private fun forwardDns(lp: LinkProperties?) {
        val dns = dnsServers(lp) to dnsSearch(lp)
        if (dns == lastDns) return
        if (supervisor.setDns(dns.first, dns.second)) lastDns = dns
    }

    private fun registerObservers() {
        val sysReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                val action = intent?.action ?: return
                postEvent {
                    when (action) {
                        Intent.ACTION_SCREEN_OFF -> handleDefaultDisplayAwake(false)
                        Intent.ACTION_SCREEN_ON -> handleDefaultDisplayAwake(true)
                        PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED,
                        PowerManager.ACTION_POWER_SAVE_MODE_CHANGED -> allowSessionNetworking()
                        Intent.ACTION_BATTERY_CHANGED -> power.batteryChanged(intent)
                        WifiManager.WIFI_STATE_CHANGED_ACTION,
                        WifiManager.NETWORK_STATE_CHANGED_ACTION,
                        WifiManager.RSSI_CHANGED_ACTION,
                        WifiManager.SCAN_RESULTS_AVAILABLE_ACTION,
                        WIFI_AP_STATE_CHANGED -> network.wifiChanged()
                        Intent.ACTION_AIRPLANE_MODE_CHANGED -> {
                            telephony.modemChanged()
                            network.wifiChanged()
                        }
                        BluetoothAdapter.ACTION_STATE_CHANGED -> {
                            val st = intent.getIntExtra(BluetoothAdapter.EXTRA_STATE, BluetoothAdapter.ERROR)
                            bluetooth.onAdapterStateChanged(st)
                        }
                        BluetoothAdapter.ACTION_DISCOVERY_STARTED,
                        BluetoothAdapter.ACTION_DISCOVERY_FINISHED,
                        BluetoothAdapter.ACTION_SCAN_MODE_CHANGED,
                        BT_ACTION_BATTERY_LEVEL_CHANGED,
                        BT_ACTION_ALIAS_CHANGED -> bluetooth.changed()
                        BluetoothDevice.ACTION_FOUND -> {
                            val dev = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
                            if (dev != null) {
                                val rssi = if (intent.hasExtra(BluetoothDevice.EXTRA_RSSI)) {
                                    intent.getShortExtra(BluetoothDevice.EXTRA_RSSI, Short.MIN_VALUE)
                                } else {
                                    null
                                }
                                val name = intent.getStringExtra(BluetoothDevice.EXTRA_NAME)
                                val cls = intent.getParcelableExtra(BluetoothDevice.EXTRA_CLASS, BluetoothClass::class.java)
                                bluetooth.onDeviceFound(dev, rssi, name, cls)
                            }
                        }
                        BluetoothDevice.ACTION_NAME_CHANGED -> {
                            val dev = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
                            if (dev != null) {
                                bluetooth.onDeviceNameChanged(dev, intent.getStringExtra(BluetoothDevice.EXTRA_NAME))
                            }
                        }
                        BluetoothDevice.ACTION_BOND_STATE_CHANGED -> {
                            val dev = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
                            if (dev != null) {
                                val st = intent.getIntExtra(BluetoothDevice.EXTRA_BOND_STATE, BluetoothDevice.BOND_NONE)
                                val prev = intent.getIntExtra(BluetoothDevice.EXTRA_PREVIOUS_BOND_STATE, BluetoothDevice.BOND_NONE)
                                bluetooth.onBondStateChanged(dev, st, prev)
                            } else {
                                bluetooth.changed()
                            }
                        }
                        BluetoothDevice.ACTION_ACL_CONNECTED -> {
                            val dev = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
                            bluetooth.onConnectionChanged(dev, connected = true)
                        }
                        BluetoothDevice.ACTION_ACL_DISCONNECTED -> {
                            val dev = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
                            bluetooth.onConnectionChanged(dev, connected = false)
                        }
                        BluetoothAdapter.ACTION_CONNECTION_STATE_CHANGED -> {
                            val dev = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
                            val st = intent.getIntExtra(BluetoothAdapter.EXTRA_CONNECTION_STATE, BluetoothAdapter.STATE_DISCONNECTED)
                            when (st) {
                                BluetoothAdapter.STATE_CONNECTED -> bluetooth.onConnectionChanged(dev, connected = true)
                                BluetoothAdapter.STATE_DISCONNECTED -> bluetooth.onConnectionChanged(dev, connected = false)
                                else -> bluetooth.changed()
                            }
                        }
                        BluetoothA2dp.ACTION_CONNECTION_STATE_CHANGED,
                        BluetoothHeadset.ACTION_CONNECTION_STATE_CHANGED,
                        BT_ACTION_LE_AUDIO_CONNECTION_STATE_CHANGED -> {
                            val dev = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
                            val st = intent.getIntExtra(BluetoothProfile.EXTRA_STATE, BluetoothProfile.STATE_DISCONNECTED)
                            when (st) {
                                BluetoothProfile.STATE_CONNECTED -> bluetooth.onConnectionChanged(dev, connected = true)
                                BluetoothProfile.STATE_DISCONNECTED -> bluetooth.onConnectionChanged(dev, connected = false)
                                else -> bluetooth.changed()
                            }
                        }
                        AudioManager.RINGER_MODE_CHANGED_ACTION,
                        NotificationManager.ACTION_INTERRUPTION_FILTER_CHANGED -> audio.changed()
                        TelephonyManager.ACTION_PHONE_STATE_CHANGED -> {
                            @Suppress("DEPRECATION")
                            intent.getStringExtra(TelephonyManager.EXTRA_INCOMING_NUMBER)
                                ?.takeIf { it.isNotBlank() }
                                ?.let { lastIncomingNumber = it }
                            when (intent.getStringExtra(TelephonyManager.EXTRA_STATE)) {
                                TelephonyManager.EXTRA_STATE_RINGING -> wakeForIncomingCall()
                                TelephonyManager.EXTRA_STATE_IDLE -> {
                                    lastIncomingNumber = ""
                                    audio.setRingingInternal(false)
                                }
                                TelephonyManager.EXTRA_STATE_OFFHOOK -> audio.setRingingInternal(false)
                            }
                            telephony.modemChanged()
                        }
                        SIM_STATE_CHANGED,
                        DEFAULT_DATA_SUBSCRIPTION_CHANGED,
                        SubscriptionManager.ACTION_DEFAULT_SUBSCRIPTION_CHANGED -> {
                            registerTelephonyCallback()
                            telephony.modemChanged()
                        }
                        Telephony.Sms.Intents.SMS_RECEIVED_ACTION -> {
                            val msgs = runCatching { Telephony.Sms.Intents.getMessagesFromIntent(intent) }.getOrNull()
                            if (!msgs.isNullOrEmpty()) {
                                onIncomingSms(
                                    this@AndyFrameworkService,
                                    msgs.first().originatingAddress?.trim().orEmpty(),
                                    msgs.joinToString("") { it.messageBody.orEmpty() },
                                    msgs.first().timestampMillis,
                                )
                            }
                        }
                    }
                }
            }
        }
        val sysFilter = IntentFilter().apply {
            for (a in listOf(
                Intent.ACTION_SCREEN_OFF, Intent.ACTION_SCREEN_ON, Intent.ACTION_BATTERY_CHANGED,
                PowerManager.ACTION_DEVICE_IDLE_MODE_CHANGED, PowerManager.ACTION_POWER_SAVE_MODE_CHANGED,
                WifiManager.WIFI_STATE_CHANGED_ACTION, WifiManager.NETWORK_STATE_CHANGED_ACTION, WifiManager.RSSI_CHANGED_ACTION,
                WifiManager.SCAN_RESULTS_AVAILABLE_ACTION, WIFI_AP_STATE_CHANGED, Intent.ACTION_AIRPLANE_MODE_CHANGED,
                BluetoothAdapter.ACTION_STATE_CHANGED, BluetoothAdapter.ACTION_DISCOVERY_STARTED, BluetoothAdapter.ACTION_DISCOVERY_FINISHED,
                BluetoothAdapter.ACTION_SCAN_MODE_CHANGED, BluetoothAdapter.ACTION_CONNECTION_STATE_CHANGED,
                BluetoothDevice.ACTION_FOUND, BluetoothDevice.ACTION_NAME_CHANGED,
                BluetoothDevice.ACTION_BOND_STATE_CHANGED, BluetoothDevice.ACTION_ACL_CONNECTED, BluetoothDevice.ACTION_ACL_DISCONNECTED,
                BT_ACTION_BATTERY_LEVEL_CHANGED, BT_ACTION_ALIAS_CHANGED,
                BluetoothA2dp.ACTION_CONNECTION_STATE_CHANGED, BluetoothHeadset.ACTION_CONNECTION_STATE_CHANGED,
                BT_ACTION_LE_AUDIO_CONNECTION_STATE_CHANGED,
                AudioManager.RINGER_MODE_CHANGED_ACTION,
                NotificationManager.ACTION_INTERRUPTION_FILTER_CHANGED,
                TelephonyManager.ACTION_PHONE_STATE_CHANGED, SIM_STATE_CHANGED, DEFAULT_DATA_SUBSCRIPTION_CHANGED,
                SubscriptionManager.ACTION_DEFAULT_SUBSCRIPTION_CHANGED, Telephony.Sms.Intents.SMS_RECEIVED_ACTION,
            )) addAction(a)
        }
        runCatching { registerReceiver(sysReceiver, sysFilter, RECEIVER_EXPORTED) }.onSuccess { stateReceiver = sysReceiver }

        val pairingReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                if (intent?.action != BluetoothDevice.ACTION_PAIRING_REQUEST) return
                if (!bluetooth.isAgentActive()) return
                val dev = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java) ?: return
                val variant = intent.getIntExtra(BluetoothDevice.EXTRA_PAIRING_VARIANT, -1)
                val passkey = intent.getIntExtra(BluetoothDevice.EXTRA_PAIRING_KEY, -1)
                runCatching { abortBroadcast() }
                postEvent { bluetooth.onPairingRequest(dev, variant, passkey) }
            }
        }
        val pairingFilter = IntentFilter(BluetoothDevice.ACTION_PAIRING_REQUEST).apply {
            priority = 1000
        }
        runCatching { registerReceiver(pairingReceiver, pairingFilter, RECEIVER_EXPORTED) }
            .onSuccess { btPairingReceiver = pairingReceiver }

        // Watch Display 0 power state directly because OWN_DISPLAY_GROUP VirtualDisplays keep
        // global PowerManager wakefulness Awake and suppress ACTION_SCREEN_OFF/ON broadcasts.
        runCatching {
            val dm = getSystemService(android.hardware.display.DisplayManager::class.java) ?: return@runCatching
            val initState = dm.getDisplay(android.view.Display.DEFAULT_DISPLAY)?.state
            lastDefaultDisplayAwake = initState == null ||
                initState == android.view.Display.STATE_ON ||
                initState == android.view.Display.STATE_ON_SUSPEND
            val dl = object : android.hardware.display.DisplayManager.DisplayListener {
                override fun onDisplayAdded(displayId: Int) {}
                override fun onDisplayRemoved(displayId: Int) {}
                override fun onDisplayChanged(displayId: Int) {
                    if (displayId != android.view.Display.DEFAULT_DISPLAY) return
                    val st = dm.getDisplay(android.view.Display.DEFAULT_DISPLAY)?.state ?: return
                    val awake = st == android.view.Display.STATE_ON || st == android.view.Display.STATE_ON_SUSPEND
                    postEvent { handleDefaultDisplayAwake(awake) }
                }
            }
            dm.registerDisplayListener(dl, eventHandler)
            defaultDisplayListener = dl
        }.onFailure { Log.w(TAG, "DisplayListener unavailable: ${it.message}") }

        val pkgReceiver = object : BroadcastReceiver() {
            override fun onReceive(context: Context?, intent: Intent?) {
                postEvent { apps.changed() }
            }
        }
        val pkgFilter = IntentFilter().apply {
            addAction(Intent.ACTION_PACKAGE_ADDED)
            addAction(Intent.ACTION_PACKAGE_REMOVED)
            addAction(Intent.ACTION_PACKAGE_REPLACED)
            addDataScheme("package")
        }
        runCatching { registerReceiver(pkgReceiver, pkgFilter, RECEIVER_NOT_EXPORTED) }.onSuccess { packageReceiver = pkgReceiver }

        val brightnessObs = object : ContentObserver(eventHandler) {
            override fun onChange(selfChange: Boolean) {
                postEvent { display.brightnessChanged() }
            }
        }
        runCatching {
            contentResolver.registerContentObserver(Settings.System.getUriFor(Settings.System.SCREEN_BRIGHTNESS), false, brightnessObs)
        }.onSuccess { brightnessObserver = brightnessObs }

        val mobileDataObs = object : ContentObserver(eventHandler) {
            override fun onChange(selfChange: Boolean) {
                postEvent { telephony.modemChanged() }
            }
        }
        runCatching {
            contentResolver.registerContentObserver(Settings.Global.getUriFor("mobile_data"), true, mobileDataObs)
        }.onSuccess { mobileDataObserver = mobileDataObs }

        val inboxObs = object : ContentObserver(eventHandler) {
            override fun onChange(selfChange: Boolean) {
                postEvent { replayUnreadInbox() }
            }
        }
        runCatching { contentResolver.registerContentObserver(Telephony.Sms.Inbox.CONTENT_URI, true, inboxObs) }
            .onSuccess { smsInboxObserver = inboxObs }

        val cm = getSystemService(ConnectivityManager::class.java)
        val defaultCb = object : ConnectivityManager.NetworkCallback(ConnectivityManager.NetworkCallback.FLAG_INCLUDE_LOCATION_INFO) {
            override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
                postEvent {
                    forwardDns(linkProperties)
                    this@AndyFrameworkService.network.dnsChanged(linkProperties)
                    this@AndyFrameworkService.network.wifiChanged()
                }
            }

            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
                    activeWifiNetwork = network
                    (caps.transportInfo as? WifiInfo)?.let { lastWifiInfo = it }
                }
                postEvent {
                    this@AndyFrameworkService.network.wifiChanged()
                    telephony.modemChanged()
                }
            }

            override fun onAvailable(network: Network) {
                postEvent {
                    val lp = cm?.getLinkProperties(network)
                    if (lp != null) {
                        forwardDns(lp)
                        this@AndyFrameworkService.network.dnsChanged(lp)
                    }
                    this@AndyFrameworkService.network.wifiChanged()
                    telephony.modemChanged()
                }
            }

            override fun onLost(network: Network) {
                forgetWifiNetwork(network)
                postEvent {
                    this@AndyFrameworkService.network.wifiChanged()
                    telephony.modemChanged()
                    val active = cm?.activeNetwork
                    if (active == null) {
                        forwardDns(null)
                        this@AndyFrameworkService.network.dnsChanged(null)
                    } else {
                        val lp = cm.getLinkProperties(active)
                        forwardDns(lp)
                        this@AndyFrameworkService.network.dnsChanged(lp)
                    }
                }
            }
        }
        runCatching { cm?.registerDefaultNetworkCallback(defaultCb) }.onSuccess { networkCallback = defaultCb }

        val wifiCb = object : ConnectivityManager.NetworkCallback(ConnectivityManager.NetworkCallback.FLAG_INCLUDE_LOCATION_INFO) {
            override fun onAvailable(network: Network) {
                activeWifiNetwork = network
                postEvent { this@AndyFrameworkService.network.wifiChanged() }
            }

            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                activeWifiNetwork = network
                (caps.transportInfo as? WifiInfo)?.let { lastWifiInfo = it }
                postEvent { this@AndyFrameworkService.network.wifiChanged() }
            }

            override fun onLinkPropertiesChanged(network: Network, lp: LinkProperties) {
                activeWifiNetwork = network
                lastWifiIp = lp.linkAddresses
                    .firstOrNull { !it.address.isLoopbackAddress && it.address is java.net.Inet4Address }
                    ?.address?.hostAddress ?: ""
                postEvent { this@AndyFrameworkService.network.wifiChanged() }
            }

            override fun onLost(network: Network) {
                forgetWifiNetwork(network)
                postEvent { this@AndyFrameworkService.network.wifiChanged() }
            }
        }
        runCatching {
            cm?.registerNetworkCallback(NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_WIFI).build(), wifiCb)
        }.onSuccess { wifiNetworkCallback = wifiCb }

        registerTelephonyCallback()
        registerTorchCallback()
        postEvent { forwardDns(null) }
    }

    private fun forgetWifiNetwork(network: Network) {
        if (activeWifiNetwork == network) {
            activeWifiNetwork = null
            lastWifiInfo = null
            lastWifiIp = ""
        }
    }

    private fun registerTorchCallback() {
        runCatching {
            val camMgr = getSystemService(CameraManager::class.java) ?: return
            val id = discoverTorchCameraId(camMgr) ?: return
            torchCameraId = id
            val cb = object : CameraManager.TorchCallback() {
                override fun onTorchModeChanged(cameraId: String, enabled: Boolean) {
                    if (cameraId != torchCameraId) return
                    torchEnabled = enabled
                    executor.execute { camera.torchChanged() }
                }

                override fun onTorchModeUnavailable(cameraId: String) {
                    if (cameraId != torchCameraId) return
                    torchEnabled = false
                    executor.execute { camera.torchChanged() }
                }

                override fun onTorchStrengthLevelChanged(cameraId: String, newStrengthLevel: Int) {
                    if (cameraId == torchCameraId) executor.execute { camera.torchChanged() }
                }
            }
            camMgr.registerTorchCallback(executor, cb)
            torchCallback = cb
        }.onFailure { Log.w(TAG, "Torch callback unavailable: ${it.message}") }
    }

    private fun registerTelephonyCallback() {
        runCatching {
            telephonyCallback?.let { prev -> runCatching { telephonyCallbackManager?.unregisterTelephonyCallback(prev) } }
            val base = getSystemService(TelephonyManager::class.java) ?: return
            val subId = activeSubscriptionId()
            val tm = if (subId != SubscriptionManager.INVALID_SUBSCRIPTION_ID) base.createForSubscriptionId(subId) else base
            runCatching { lastServiceState = tm.serviceState }
            runCatching { tm.signalStrength?.level?.takeIf { it in 0..4 }?.let { lastSignalLevel = it } }
            val cb = object : TelephonyCallback(),
                TelephonyCallback.SignalStrengthsListener,
                TelephonyCallback.ServiceStateListener,
                TelephonyCallback.DisplayInfoListener,
                TelephonyCallback.DataConnectionStateListener,
                TelephonyCallback.UserMobileDataStateListener {
                override fun onSignalStrengthsChanged(signalStrength: SignalStrength) {
                    val level = signalStrength.level.coerceIn(0, 4)
                    if (level != lastSignalLevel) {
                        lastSignalLevel = level
                        telephony.modemChanged()
                    }
                }

                override fun onServiceStateChanged(serviceState: ServiceState) {
                    lastServiceState = serviceState
                    telephony.modemChanged()
                }

                override fun onDisplayInfoChanged(telephonyDisplayInfo: TelephonyDisplayInfo) {
                    lastDisplayInfo = telephonyDisplayInfo
                    telephony.modemChanged()
                }

                override fun onDataConnectionStateChanged(state: Int, networkType: Int) {
                    lastDataState = state
                    telephony.modemChanged()
                }

                override fun onUserMobileDataStateChanged(enabled: Boolean) {
                    telephony.modemChanged()
                }
            }
            tm.registerTelephonyCallback(executor, cb)
            telephonyCallback = cb
            telephonyCallbackManager = tm
        }.onFailure { Log.w(TAG, "TelephonyCallback unavailable: ${it.message}") }
    }

    private fun unregisterObservers() {
        stateReceiver?.let { runCatching { unregisterReceiver(it) } }
        btPairingReceiver?.let { runCatching { unregisterReceiver(it) } }
        packageReceiver?.let { runCatching { unregisterReceiver(it) } }
        brightnessObserver?.let { runCatching { contentResolver.unregisterContentObserver(it) } }
        mobileDataObserver?.let { runCatching { contentResolver.unregisterContentObserver(it) } }
        smsInboxObserver?.let { runCatching { contentResolver.unregisterContentObserver(it) } }
        val cm = getSystemService(ConnectivityManager::class.java)
        networkCallback?.let { runCatching { cm?.unregisterNetworkCallback(it) } }
        wifiNetworkCallback?.let { runCatching { cm?.unregisterNetworkCallback(it) } }
        telephonyCallback?.let { runCatching { telephonyCallbackManager?.unregisterTelephonyCallback(it) } }
        torchCallback?.let { runCatching { getSystemService(CameraManager::class.java)?.unregisterTorchCallback(it) } }
        defaultDisplayListener?.let { runCatching { getSystemService(android.hardware.display.DisplayManager::class.java)?.unregisterDisplayListener(it) } }
        stateReceiver = null
        btPairingReceiver = null
        packageReceiver = null
        brightnessObserver = null
        mobileDataObserver = null
        smsInboxObserver = null
        networkCallback = null
        wifiNetworkCallback = null
        telephonyCallback = null
        telephonyCallbackManager = null
        torchCallback = null
        defaultDisplayListener = null
    }
}

private const val WIFI_AP_STATE_CHANGED = "android.net.wifi.WIFI_AP_STATE_CHANGED"
private const val SIM_STATE_CHANGED = "android.intent.action.SIM_STATE_CHANGED"
private const val DEFAULT_DATA_SUBSCRIPTION_CHANGED = "android.intent.action.ACTION_DEFAULT_DATA_SUBSCRIPTION_CHANGED"
private const val BT_ACTION_BATTERY_LEVEL_CHANGED = "android.bluetooth.device.action.BATTERY_LEVEL_CHANGED"
private const val BT_ACTION_ALIAS_CHANGED = "android.bluetooth.device.action.ALIAS_CHANGED"
private const val BT_ACTION_LE_AUDIO_CONNECTION_STATE_CHANGED = "android.bluetooth.action.LE_AUDIO_CONNECTION_STATE_CHANGED"
