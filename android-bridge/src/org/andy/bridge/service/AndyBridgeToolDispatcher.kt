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
 * MCP tool definitions and dispatch handlers for [AndyBridgeService].
 */
internal fun AndyBridgeService.buildToolList(): JSONArray {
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
        "phone.volume.adjust" to "Adjust or query Android audio volume (media/ring/call/notification/alarm; get/set/raise/lower/mute-toggle) and return full audio state",
        "phone.ringer.get" to "Read Android ringer mode (normal/vibrate/silent), vibration settings, and audio stream volumes",
        "phone.ringer.set" to "Set Android ringer mode (normal/vibrate/silent/cycle), ring/haptic vibration, or Do Not Disturb silence",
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
        "phone.biometric.approve" to "Prompt physical UDFPS BiometricPrompt and sign challenge in hardware KeyMint/TEE",
        "phone.location.get" to "Read Android GPS/Location enabled state",
        "phone.location.set" to "Toggle Android GPS/Location enabled state",
        "phone.nfc.get" to "Read Android hardware NFC adapter state",
        "phone.nfc.set" to "Toggle Android hardware NFC adapter enabled state",
        "phone.fingerprint.status" to "Read hardware fingerprint sensor availability and enrolled count",
        "phone.powersave.get" to "Read Android PowerManager battery saver state",
        "phone.powersave.set" to "Toggle Android PowerManager battery saver state",
        "phone.audit.tail" to "Read recent android-bridge audit log entries",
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

internal fun AndyBridgeService.resolveAllowedStorageFile(rawPath: String): File? {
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

internal fun AndyBridgeService.dispatchTool(caller: String, tool: String, args: JSONObject): JSONObject {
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
                val pkg = args.optString("package", "org.andy.bridge").ifBlank { "org.andy.bridge" }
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
                if (AndyBridgeService.PROTECTED_PREFIXES.any { pkg.startsWith(it) }) {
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
                    Log.w(AndyBridgeService.TAG, "TelecomManager.placeCall failed (${it.message}), falling back to ACTION_CALL")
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
                if (key.lowercase() in AndyBridgeService.FORBIDDEN_SETTINGS_KEYS) {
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
            "phone.volume.adjust" -> {
                val action = args.optString("action", "get").trim().lowercase()
                val streamArg = args.optString("stream", "auto").trim().lowercase()
                val am = getSystemService(AudioManager::class.java)
                    ?: return toolErr("AudioManager unavailable")
                val stream = resolveAudioStream(am, streamArg)
                when {
                    action == "raise" || action.startsWith("+") -> {
                        if (stream == AudioManager.STREAM_RING || (streamArg == "auto" && am.ringerMode == AudioManager.RINGER_MODE_SILENT)) {
                            applyRingerMode(am, AudioManager.RINGER_MODE_NORMAL)
                        }
                        if (am.isStreamMute(stream)) {
                            runCatching { am.adjustStreamVolume(stream, AudioManager.ADJUST_UNMUTE, 0) }
                        }
                        am.adjustStreamVolume(stream, AudioManager.ADJUST_RAISE, 0)
                    }
                    action == "lower" || action.startsWith("-") -> {
                        if (am.mode == AudioManager.MODE_RINGTONE && streamArg == "auto") {
                            runCatching { getSystemService(TelecomManager::class.java)?.silenceRinger() }
                        }
                        am.adjustStreamVolume(stream, AudioManager.ADJUST_LOWER, 0)
                    }
                    action == "mute-toggle" -> {
                        if (am.mode == AudioManager.MODE_RINGTONE && streamArg == "auto") {
                            runCatching { getSystemService(TelecomManager::class.java)?.silenceRinger() }
                        }
                        if (stream == AudioManager.STREAM_RING) {
                            val next = if (am.ringerMode == AudioManager.RINGER_MODE_NORMAL) {
                                AudioManager.RINGER_MODE_SILENT
                            } else {
                                AudioManager.RINGER_MODE_NORMAL
                            }
                            applyRingerMode(am, next)
                        } else {
                            am.adjustStreamVolume(stream, AudioManager.ADJUST_TOGGLE_MUTE, 0)
                        }
                    }
                    action == "mute" -> {
                        if (am.mode == AudioManager.MODE_RINGTONE && streamArg == "auto") {
                            runCatching { getSystemService(TelecomManager::class.java)?.silenceRinger() }
                        }
                        if (stream == AudioManager.STREAM_RING) {
                            applyRingerMode(am, AudioManager.RINGER_MODE_SILENT)
                        } else {
                            am.adjustStreamVolume(stream, AudioManager.ADJUST_MUTE, 0)
                        }
                    }
                    action == "unmute" -> {
                        if (stream == AudioManager.STREAM_RING) {
                            applyRingerMode(am, AudioManager.RINGER_MODE_NORMAL)
                        } else {
                            am.adjustStreamVolume(stream, AudioManager.ADJUST_UNMUTE, 0)
                        }
                    }
                    action == "set" -> {
                        val pctArg = args.optInt("percent", -1).coerceIn(0, 100)
                        setAudioStreamPercent(am, stream, pctArg)
                    }
                }
                val vol = buildAudioStateJson(am, stream)
                val pct = vol.optInt("percent", 0)
                val cur = vol.optInt("current", 0)
                val max = vol.optInt("max", 1)
                val muted = vol.optBoolean("muted", false)
                val sName = vol.optString("stream", "media")
                toolOk("Volume [$sName] $pct% ($cur/$max, muted=$muted, ringer=${vol.optString("ringerMode")})", vol)
            }
            "phone.ringer.get" -> {
                val am = getSystemService(AudioManager::class.java)
                    ?: return toolErr("AudioManager unavailable")
                val state = buildAudioStateJson(am, AudioManager.STREAM_RING)
                toolOk("Ringer=${state.optString("ringerMode")} ring=${state.optInt("ringPercent")}% call=${state.optInt("callPercent")}% vibrate=${state.optBoolean("vibrateOnRing")}", state)
            }
            "phone.ringer.set" -> {
                val am = getSystemService(AudioManager::class.java)
                    ?: return toolErr("AudioManager unavailable")
                val modeArg = args.optString("mode", "").trim().lowercase()
                val hasDnd = args.has("dnd")
                val dndWant = args.optBoolean("dnd", false)
                val targetMode: Int? = when (modeArg) {
                    "normal", "sound", "ring" -> AudioManager.RINGER_MODE_NORMAL
                    "vibrate", "vib" -> AudioManager.RINGER_MODE_VIBRATE
                    "silent", "mute", "off" -> AudioManager.RINGER_MODE_SILENT
                    "cycle" -> when (am.ringerMode) {
                        AudioManager.RINGER_MODE_NORMAL -> AudioManager.RINGER_MODE_VIBRATE
                        AudioManager.RINGER_MODE_VIBRATE -> AudioManager.RINGER_MODE_SILENT
                        else -> AudioManager.RINGER_MODE_NORMAL
                    }
                    "" -> if (hasDnd) {
                        if (dndWant) AudioManager.RINGER_MODE_SILENT else AudioManager.RINGER_MODE_NORMAL
                    } else null
                    else -> return toolErr("Unsupported ringer mode: $modeArg")
                }
                if (targetMode != null) {
                    applyRingerMode(am, targetMode)
                }
                if (args.has("vibrateOnRing")) {
                    setVibrationPreference("ring", args.optBoolean("vibrateOnRing", true))
                }
                if (args.has("haptics")) {
                    setVibrationPreference("haptics", args.optBoolean("haptics", true))
                }
                if (hasDnd) {
                    runCatching {
                        val nm = getSystemService(NotificationManager::class.java)
                        if (nm != null && nm.isNotificationPolicyAccessGranted) {
                            nm.setInterruptionFilter(
                                if (dndWant) NotificationManager.INTERRUPTION_FILTER_PRIORITY
                                else NotificationManager.INTERRUPTION_FILTER_ALL,
                            )
                        }
                    }
                }
                val state = buildAudioStateJson(am, AudioManager.STREAM_RING)
                toolOk("Ringer=${state.optString("ringerMode")} ring=${state.optInt("ringPercent")}% vibrate=${state.optBoolean("vibrateOnRing")}", state)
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

internal fun resolveAudioStream(am: AudioManager, streamArg: String): Int = when (streamArg) {
    "media", "music" -> AudioManager.STREAM_MUSIC
    "ring", "ringer" -> AudioManager.STREAM_RING
    "call", "voice", "voice_call" -> AudioManager.STREAM_VOICE_CALL
    "notification", "notif" -> AudioManager.STREAM_NOTIFICATION
    "alarm" -> AudioManager.STREAM_ALARM
    else -> when (am.mode) {
        AudioManager.MODE_RINGTONE -> AudioManager.STREAM_RING
        AudioManager.MODE_IN_CALL,
        AudioManager.MODE_IN_COMMUNICATION -> AudioManager.STREAM_VOICE_CALL
        else -> AudioManager.STREAM_MUSIC
    }
}

internal fun audioStreamName(stream: Int): String = when (stream) {
    AudioManager.STREAM_RING -> "ring"
    AudioManager.STREAM_VOICE_CALL -> "call"
    AudioManager.STREAM_NOTIFICATION -> "notification"
    AudioManager.STREAM_ALARM -> "alarm"
    else -> "media"
}

internal fun streamVolumePercent(am: AudioManager, stream: Int): Int {
    val cur = am.getStreamVolume(stream)
    val max = am.getStreamMaxVolume(stream).coerceAtLeast(1)
    if (stream == AudioManager.STREAM_RING && am.ringerMode != AudioManager.RINGER_MODE_NORMAL) return 0
    if (am.isStreamMute(stream) || cur <= 0) return 0
    return ((cur * 100) / max).coerceIn(0, 100)
}

internal fun AndyBridgeService.setAudioStreamPercent(am: AudioManager, stream: Int, percent: Int) {
    val pct = percent.coerceIn(0, 100)
    val min = runCatching { am.getStreamMinVolume(stream) }.getOrDefault(0).coerceAtLeast(0)
    val max = am.getStreamMaxVolume(stream).coerceAtLeast(1)
    if (stream == AudioManager.STREAM_RING) {
        if (pct == 0) {
            runCatching { am.setStreamVolume(AudioManager.STREAM_RING, 0, 0) }
            if (am.ringerMode == AudioManager.RINGER_MODE_NORMAL) {
                applyRingerMode(am, AudioManager.RINGER_MODE_VIBRATE)
            }
            return
        }
        if (am.ringerMode != AudioManager.RINGER_MODE_NORMAL) {
            applyRingerMode(am, AudioManager.RINGER_MODE_NORMAL)
        }
    }
    val span = (max - min).coerceAtLeast(1)
    val target = if (pct == 0 && min == 0) {
        0
    } else {
        (min + ((pct * span + 50) / 100)).coerceIn(min, max)
    }
    if (pct > 0) {
        if (am.isStreamMute(stream)) {
            runCatching { am.adjustStreamVolume(stream, AudioManager.ADJUST_UNMUTE, 0) }
        }
        if (stream == AudioManager.STREAM_MUSIC) {
            runCatching {
                val nm = getSystemService(android.app.NotificationManager::class.java)
                if (nm != null && nm.currentInterruptionFilter != android.app.NotificationManager.INTERRUPTION_FILTER_ALL) {
                    nm.setInterruptionFilter(android.app.NotificationManager.INTERRUPTION_FILTER_ALL)
                }
            }
        }
    }
    runCatching { am.setStreamVolume(stream, target, 0) }
}

internal fun AndyBridgeService.setVibrationPreference(kind: String, enabled: Boolean) {
    val flag = if (enabled) 1 else 0
    val intensity = if (enabled) 2 else 0
    when (kind) {
        "ring" -> {
            runCatching { Settings.System.putInt(contentResolver, "vibrate_when_ringing", flag) }
            runCatching { Settings.System.putInt(contentResolver, "ring_vibration_intensity", intensity) }
            runCatching { Settings.System.putInt(contentResolver, "notification_vibration_intensity", intensity) }
        }
        "haptics" -> {
            runCatching { Settings.System.putInt(contentResolver, Settings.System.HAPTIC_FEEDBACK_ENABLED, flag) }
            runCatching { Settings.System.putInt(contentResolver, "haptic_feedback_intensity", intensity) }
        }
    }
}

internal fun AndyBridgeService.applyRingerMode(am: AudioManager, targetMode: Int) {
    if (targetMode != AudioManager.RINGER_MODE_SILENT) {
        // Clear Android DND (zen_mode) so STREAM_RING, STREAM_NOTIFICATION, and STREAM_MUSIC
        // are not held muted by ZEN_MODE_IMPORTANT_INTERRUPTIONS.
        runCatching {
            val nm = getSystemService(android.app.NotificationManager::class.java)
            if (nm != null && nm.currentInterruptionFilter != android.app.NotificationManager.INTERRUPTION_FILTER_ALL) {
                nm.setInterruptionFilter(android.app.NotificationManager.INTERRUPTION_FILTER_ALL)
            }
        }
        runCatching { Settings.Global.putInt(contentResolver, "zen_mode", 0) }
    }
    runCatching { am.ringerMode = targetMode }
    if (am.ringerMode != targetMode) {
        runCatching {
            val m = am.javaClass.getMethod("setRingerModeInternal", Int::class.javaPrimitiveType)
            m.invoke(am, targetMode)
        }
    }
    when (targetMode) {
        AudioManager.RINGER_MODE_SILENT -> {
            setVibrationPreference("ring", false)
        }
        AudioManager.RINGER_MODE_VIBRATE -> {
            setVibrationPreference("ring", true)
        }
        AudioManager.RINGER_MODE_NORMAL -> {
            setVibrationPreference("ring", true)
            for (s in intArrayOf(
                AudioManager.STREAM_RING,
                AudioManager.STREAM_NOTIFICATION,
                AudioManager.STREAM_MUSIC,
            )) {
                if (am.isStreamMute(s)) {
                    runCatching { am.adjustStreamVolume(s, AudioManager.ADJUST_UNMUTE, 0) }
                }
            }
            if (am.getStreamVolume(AudioManager.STREAM_RING) <= 0) {
                val max = am.getStreamMaxVolume(AudioManager.STREAM_RING).coerceAtLeast(1)
                runCatching { am.setStreamVolume(AudioManager.STREAM_RING, (max / 2).coerceAtLeast(1), 0) }
            }
        }
    }
}

internal fun AndyBridgeService.buildAudioStateJson(am: AudioManager, activeStream: Int): JSONObject {
    val cur = am.getStreamVolume(activeStream)
    val max = am.getStreamMaxVolume(activeStream).coerceAtLeast(1)
    val ringerStr = when (am.ringerMode) {
        AudioManager.RINGER_MODE_SILENT -> "silent"
        AudioManager.RINGER_MODE_VIBRATE -> "vibrate"
        else -> "normal"
    }
    val pct = streamVolumePercent(am, activeStream)
    val muted = pct == 0 || am.isStreamMute(activeStream)
    val vibrateOnRing = runCatching {
        Settings.System.getInt(contentResolver, "vibrate_when_ringing", 1) != 0 &&
            Settings.System.getInt(contentResolver, "ring_vibration_intensity", 2) != 0
    }.getOrDefault(ringerStr != "silent")
    val haptics = runCatching {
        Settings.System.getInt(contentResolver, Settings.System.HAPTIC_FEEDBACK_ENABLED, 1) != 0
    }.getOrDefault(true)
    return JSONObject()
        .put("stream", audioStreamName(activeStream))
        .put("percent", pct)
        .put("muted", muted)
        .put("current", cur)
        .put("max", max)
        .put("mediaPercent", streamVolumePercent(am, AudioManager.STREAM_MUSIC))
        .put("ringPercent", streamVolumePercent(am, AudioManager.STREAM_RING))
        .put("callPercent", streamVolumePercent(am, AudioManager.STREAM_VOICE_CALL))
        .put("notificationPercent", streamVolumePercent(am, AudioManager.STREAM_NOTIFICATION))
        .put("alarmPercent", streamVolumePercent(am, AudioManager.STREAM_ALARM))
        .put("ringerMode", ringerStr)
        .put("vibrateOnRing", vibrateOnRing)
        .put("haptics", haptics)
        .put("inCall", am.mode == AudioManager.MODE_IN_CALL || am.mode == AudioManager.MODE_IN_COMMUNICATION)
        .put("ringing", am.mode == AudioManager.MODE_RINGTONE)
}

internal fun AndyBridgeService.toolOk(text: String, structured: Any?): JSONObject {
    val obj = JSONObject()
        .put("isError", false)
        .put("content", JSONArray().put(JSONObject().put("type", "text").put("text", text)))
    if (structured != null) obj.put("structuredContent", structured)
    return obj
}

internal fun AndyBridgeService.toolErr(msg: String): JSONObject =
    JSONObject()
        .put("isError", true)
        .put("content", JSONArray().put(JSONObject().put("type", "text").put("text", msg)))

