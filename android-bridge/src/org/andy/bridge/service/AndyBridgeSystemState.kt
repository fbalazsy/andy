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
 * System state snapshot builders (battery, Wi-Fi, Bluetooth, modem, notifications, apps)
 * for [AndyBridgeService].
 */
internal fun AndyBridgeService.buildSystemSnapshotJson(): JSONObject =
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

internal fun AndyBridgeService.buildTorchJson(): JSONObject {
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

internal fun AndyBridgeService.buildBatteryJson(stickyIntent: Intent?): JSONObject {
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

internal fun AndyBridgeService.syntheticWifiUuid(ssid: String): String {
    val hex = ssid.toByteArray(Charsets.UTF_8)
        .fold(0xCBF29CE484222325UL) { h, b -> (h xor (b.toULong() and 0xFFUL)) * 0x100000001B3UL }
        .toString(16).padStart(16, '0')
    return "0000andy-${hex.substring(0, 4)}-4000-8000-${hex.substring(4, 16)}"
}

@Suppress("DEPRECATION")
internal fun AndyBridgeService.queryConfiguredWifiNetworks(wm: WifiManager?): List<WifiConfiguration> {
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
internal fun AndyBridgeService.connectWifiNetwork(ssid: String, psk: String, securityHint: String): Boolean {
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
internal fun AndyBridgeService.forgetWifiNetwork(ssid: String, uuid: String): Boolean {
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
internal fun AndyBridgeService.buildWifiJson(): JSONObject {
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

internal fun AndyBridgeService.isWifiHotspotActive(wm: WifiManager?): Boolean {
    val w = wm ?: getSystemService(WifiManager::class.java) ?: return false
    return runCatching {
        val st = w.javaClass.getMethod("getWifiApState").invoke(w) as? Int ?: 11
        st == 13 || st == 12 // WIFI_AP_STATE_ENABLED (13) or ENABLING (12)
    }.getOrDefault(false)
}

internal fun AndyBridgeService.buildTetherJson(): JSONObject {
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

internal fun AndyBridgeService.buildBluetoothJson(): JSONObject {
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

internal fun AndyBridgeService.buildBrightnessJson(): JSONObject {
    val raw = runCatching {
        Settings.System.getInt(contentResolver, Settings.System.SCREEN_BRIGHTNESS, 191)
    }.getOrDefault(191).coerceIn(0, 255)
    val pct = ((raw * 100) + 127) / 255
    return JSONObject()
        .put("percent", pct.coerceIn(0, 100))
        .put("current", raw)
        .put("max", 255)
}

internal fun AndyBridgeService.buildNotificationsJson(): JSONArray {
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

internal fun AndyBridgeService.renderAndroidBadgedIconBase64(pkg: String): String? = runCatching {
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

internal fun AndyBridgeService.buildLaunchableAppsJson(): JSONArray {
    val arr = JSONArray()
    val seen = HashSet<String>()
    // Stock AOSP apps superseded by native omamobile Linux apps (avoid duplicates in drawer).
    val hiddenStockDuplicates = setOf(
        "org.andy.bridge",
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

internal fun AndyBridgeService.buildModemJson(incomingNumber: String = ""): JSONObject {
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

internal fun AndyBridgeService.buildDnsJson(lp: LinkProperties?): JSONArray {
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

internal fun AndyBridgeService.buildHardwareInfoJson(): JSONObject {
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

