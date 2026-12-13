// SPDX-License-Identifier: MIT
package org.andy.framework.service

import android.app.NotificationManager
import android.bluetooth.BluetoothManager
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ApplicationInfo
import android.content.pm.PackageManager
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.hardware.display.DisplayManager
import android.media.AudioManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.NetworkCapabilities
import android.net.wifi.ScanResult
import android.net.wifi.WifiConfiguration
import android.net.wifi.WifiInfo
import android.net.wifi.WifiManager
import android.os.BatteryManager
import android.os.Build
import android.provider.Settings
import android.telecom.TelecomManager
import android.telephony.ServiceState
import android.telephony.SubscriptionManager
import android.telephony.TelephonyDisplayInfo
import android.telephony.TelephonyManager
import java.io.File
import org.andy.framework.impl.Redaction
import org.andy.framework.varlink.AppsIdl
import org.andy.framework.varlink.AudioIdl
import org.andy.framework.varlink.BluetoothIdl
import org.andy.framework.varlink.CameraIdl
import org.andy.framework.varlink.DisplayIdl
import org.andy.framework.varlink.NetworkIdl
import org.andy.framework.varlink.NotificationsIdl
import org.andy.framework.varlink.Policy
import org.andy.framework.varlink.PowerIdl
import org.andy.framework.varlink.SensorsIdl
import org.andy.framework.varlink.SystemIdl
import org.andy.framework.varlink.TelephonyIdl
import org.json.JSONArray
import org.json.JSONObject

/*
 * Readers that turn Android framework state into the org.andy types. They are
 * shared by the request methods, the Monitor streams and System.GetSnapshot.
 */

internal fun AndyFrameworkService.torch(): CameraIdl.Torch {
    val camMgr = getSystemService(CameraManager::class.java)
    val id = torchCameraId ?: camMgr?.let { discoverTorchCameraId(it) }?.also { torchCameraId = it }
    if (id == null || camMgr == null) return CameraIdl.Torch(available = false, enabled = false, level = 0, maxLevel = 0)
    val maxLevel = runCatching {
        camMgr.getCameraCharacteristics(id).get(CameraCharacteristics.FLASH_INFO_STRENGTH_MAXIMUM_LEVEL)
    }.getOrNull() ?: 1
    val enabled = torchEnabled
    val level = if (!enabled) 0 else if (maxLevel > 1) runCatching { camMgr.getTorchStrengthLevel(id) }.getOrDefault(maxLevel) else 1
    return CameraIdl.Torch(available = true, enabled = enabled, level = level.toLong(), maxLevel = maxLevel.toLong())
}

internal fun AndyFrameworkService.discoverTorchCameraId(camMgr: CameraManager): String? {
    var fallback: String? = null
    for (id in runCatching { camMgr.cameraIdList }.getOrDefault(emptyArray())) {
        val chars = runCatching { camMgr.getCameraCharacteristics(id) }.getOrNull() ?: continue
        if (chars.get(CameraCharacteristics.FLASH_INFO_AVAILABLE) != true) continue
        if (chars.get(CameraCharacteristics.LENS_FACING) == CameraCharacteristics.LENS_FACING_BACK) return id
        if (fallback == null) fallback = id
    }
    return fallback
}

internal fun AndyFrameworkService.battery(sticky: Intent? = null): PowerIdl.Battery {
    val intent = sticky ?: runCatching { registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED)) }.getOrNull()
    val bm = getSystemService(BatteryManager::class.java)
    val level = intent?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
    val scale = intent?.getIntExtra(BatteryManager.EXTRA_SCALE, 100) ?: 100
    val pct = if (level >= 0 && scale > 0) level * 100.0 / scale
    else (bm?.getIntProperty(BatteryManager.BATTERY_PROPERTY_CAPACITY) ?: 0).toDouble()
    val status = intent?.getIntExtra(BatteryManager.EXTRA_STATUS, BatteryManager.BATTERY_STATUS_UNKNOWN)
        ?: BatteryManager.BATTERY_STATUS_UNKNOWN
    val plugged = (intent?.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) ?: 0) != 0
    val state = when (status) {
        BatteryManager.BATTERY_STATUS_CHARGING -> PowerIdl.ChargeState.CHARGING
        BatteryManager.BATTERY_STATUS_DISCHARGING,
        BatteryManager.BATTERY_STATUS_NOT_CHARGING -> PowerIdl.ChargeState.DISCHARGING
        BatteryManager.BATTERY_STATUS_FULL -> PowerIdl.ChargeState.FULLY_CHARGED
        else -> PowerIdl.ChargeState.UNKNOWN
    }
    val toFullMs = runCatching { bm?.computeChargeTimeRemaining() ?: -1L }.getOrDefault(-1L)
    val tenthsC = intent?.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, Int.MIN_VALUE) ?: Int.MIN_VALUE
    val millivolt = intent?.getIntExtra(BatteryManager.EXTRA_VOLTAGE, -1) ?: -1
    return PowerIdl.Battery(
        present = intent?.getBooleanExtra(BatteryManager.EXTRA_PRESENT, true) ?: true,
        percentage = pct.coerceIn(0.0, 100.0),
        state = state,
        pluggedIn = plugged,
        timeToEmptySec = 0,
        timeToFullSec = if (toFullMs > 0) toFullMs / 1000 else 0,
        temperatureCelsius = if (tenthsC != Int.MIN_VALUE) tenthsC / 10.0 else null,
        voltage = if (millivolt > 0) millivolt / 1000.0 else null,
    )
}

@Suppress("DEPRECATION")
internal fun AndyFrameworkService.configuredWifiNetworks(wm: WifiManager?): List<WifiConfiguration> {
    if (wm == null) return emptyList()
    val privileged = runCatching {
        @Suppress("UNCHECKED_CAST")
        wm.javaClass.getMethod("getPrivilegedConfiguredNetworks").invoke(wm) as? List<WifiConfiguration>
    }.getOrNull()
    return privileged ?: runCatching { wm.configuredNetworks ?: emptyList() }.getOrDefault(emptyList())
}

/** Starts a connection; returns false when Android refused to start it. */
@Suppress("DEPRECATION")
internal fun AndyFrameworkService.connectWifi(ssid: String, psk: String?, security: NetworkIdl.Security?): Boolean {
    val wm = getSystemService(WifiManager::class.java) ?: return false
    if (!wm.isWifiEnabled) {
        network.ensureWifiEnabled()
    }
    val existing = configuredWifiNetworks(wm).firstOrNull { it.SSID?.trim('"') == ssid }
    val cfg = if (existing != null && psk.isNullOrEmpty()) existing else WifiConfiguration().apply {
        SSID = "\"$ssid\""
        when {
            psk.isNullOrEmpty() -> allowedKeyManagement.set(WifiConfiguration.KeyMgmt.NONE)
            security == NetworkIdl.Security.SAE -> {
                preSharedKey = "\"$psk\""
                runCatching {
                    WifiConfiguration::class.java.getMethod("setSecurityParams", Int::class.javaPrimitiveType)
                        .invoke(this, 4 /* WifiConfiguration.SECURITY_TYPE_SAE */)
                }.onFailure { allowedKeyManagement.set(WifiConfiguration.KeyMgmt.WPA_PSK) }
            }
            else -> {
                preSharedKey = "\"$psk\""
                allowedKeyManagement.set(WifiConfiguration.KeyMgmt.WPA_PSK)
            }
        }
    }
    val started = runCatching {
        val listener = Class.forName("android.net.wifi.WifiManager\$ActionListener")
        wm.javaClass.getMethod("connect", WifiConfiguration::class.java, listener).invoke(wm, cfg, null)
        true
    }.getOrDefault(false)
    if (started) return true
    val netId = if (existing != null && psk.isNullOrEmpty()) existing.networkId else wm.addNetwork(cfg)
    if (netId == -1) return false
    wm.enableNetwork(netId, true)
    return wm.reconnect()
}

/** Removes every saved network named [ssid]; returns false when none was saved. */
@Suppress("DEPRECATION")
internal fun AndyFrameworkService.forgetWifi(ssid: String): Boolean {
    val wm = getSystemService(WifiManager::class.java) ?: return false
    var removed = false
    for (cfg in configuredWifiNetworks(wm).filter { it.SSID?.trim('"') == ssid }) {
        val viaSystemApi = runCatching {
            val listener = Class.forName("android.net.wifi.WifiManager\$ActionListener")
            wm.javaClass.getMethod("forget", Int::class.javaPrimitiveType, listener).invoke(wm, cfg.networkId, null)
            true
        }.getOrDefault(false)
        if (viaSystemApi || runCatching { wm.removeNetwork(cfg.networkId) }.getOrDefault(false)) removed = true
    }
    return removed
}

internal fun securityOf(capabilities: String): NetworkIdl.Security {
    fun has(s: String) = capabilities.contains(s, ignoreCase = true)
    return when {
        has("SAE") -> NetworkIdl.Security.SAE
        has("EAP") -> NetworkIdl.Security.EAP
        has("PSK") || has("RSN") || has("WPA") -> NetworkIdl.Security.WPA_PSK
        has("WEP") -> NetworkIdl.Security.WEP
        has("OWE") -> NetworkIdl.Security.OWE
        else -> NetworkIdl.Security.OPEN
    }
}

@Suppress("DEPRECATION")
internal fun AndyFrameworkService.wifiState(): NetworkIdl.WifiState {
    val wm = getSystemService(WifiManager::class.java)
    val cm = getSystemService(ConnectivityManager::class.java)
    val enabled = wm?.isWifiEnabled == true
    val net = activeWifiNetwork ?: runCatching {
        cm?.allNetworks?.firstOrNull { cm.getNetworkCapabilities(it)?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true }
    }.getOrNull()
    val caps = runCatching { net?.let { cm?.getNetworkCapabilities(it) } }.getOrNull()
    val live = (caps?.transportInfo as? WifiInfo) ?: lastWifiInfo
    val legacy = runCatching { wm?.connectionInfo }.getOrNull()
    val info = live ?: legacy
    val ssid = listOfNotNull(live?.ssid?.trim('"'), legacy?.ssid?.trim('"'))
        .firstOrNull { it.isNotBlank() && it != WifiManager.UNKNOWN_SSID }
    val connected = enabled && (caps?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true ||
        (info != null && info.networkId != -1 && ssid != null))
    val ipv4 = runCatching {
        val lp = net?.let { cm?.getLinkProperties(it) }
        lp?.linkAddresses?.firstOrNull { !it.address.isLoopbackAddress && it.address is java.net.Inet4Address }
            ?.address?.hostAddress ?: lastWifiIp
    }.getOrDefault(lastWifiIp).takeIf { connected && it.isNotEmpty() }

    val saved = LinkedHashSet<String>()
    for (cfg in configuredWifiNetworks(wm)) cfg.SSID?.trim('"')?.takeIf { it.isNotBlank() }?.let { saved.add(it) }

    val best = LinkedHashMap<String, NetworkIdl.AccessPoint>()
    val results: List<ScanResult> = if (enabled) runCatching { wm?.scanResults ?: emptyList() }.getOrDefault(emptyList()) else emptyList()
    for (sr in results) {
        val name = sr.SSID?.trim().orEmpty()
        if (name.isEmpty()) continue
        val strength = WifiManager.calculateSignalLevel(sr.level, 101).coerceIn(0, 100).toLong()
        val prev = best[name]
        if (prev != null && prev.strength >= strength) continue
        best[name] = NetworkIdl.AccessPoint(
            ssid = name,
            bssid = sr.BSSID ?: "",
            frequencyMhz = sr.frequency.toLong(),
            strength = strength,
            security = securityOf(sr.capabilities.orEmpty()),
            saved = name in saved,
        )
    }
    if (connected && ssid != null && ssid !in best) {
        val rssi = info?.rssi ?: -127
        best[ssid] = NetworkIdl.AccessPoint(
            ssid = ssid,
            bssid = info?.bssid ?: "",
            frequencyMhz = (info?.frequency ?: 0).toLong(),
            strength = if (rssi in -126..0) ((rssi + 100) * 2).coerceIn(1, 100).toLong() else 0,
            security = NetworkIdl.Security.WPA_PSK,
            saved = true,
        )
    }
    return NetworkIdl.WifiState(
        enabled = enabled,
        connected = connected,
        ssid = if (connected) ssid else null,
        bssid = if (connected) info?.bssid else null,
        ipv4 = ipv4,
        accessPoints = best.values.sortedWith(compareByDescending<NetworkIdl.AccessPoint> { connected && it.ssid == ssid }.thenByDescending { it.strength }),
        saved = saved.toList(),
    )
}

internal fun AndyFrameworkService.wifiHotspotActive(): Boolean {
    val wm = getSystemService(WifiManager::class.java) ?: return false
    return runCatching {
        val st = wm.javaClass.getMethod("getWifiApState").invoke(wm) as? Int ?: 11
        st == 12 || st == 13 // WIFI_AP_STATE_ENABLING, WIFI_AP_STATE_ENABLED
    }.getOrDefault(false)
}

internal fun AndyFrameworkService.dnsServers(lp: LinkProperties? = null): List<String> =
    defaultLinkProperties(lp)?.dnsServers?.mapNotNull { it.hostAddress } ?: emptyList()

internal fun AndyFrameworkService.dnsSearch(lp: LinkProperties? = null): List<String> =
    defaultLinkProperties(lp)?.domains?.split(' ', ',')?.map { it.trim() }?.filter { it.isNotEmpty() } ?: emptyList()

private fun AndyFrameworkService.defaultLinkProperties(lp: LinkProperties?): LinkProperties? = lp ?: runCatching {
    val cm = getSystemService(ConnectivityManager::class.java)
    cm?.getLinkProperties(cm.activeNetwork)
}.getOrNull()

internal fun AndyFrameworkService.bluetoothState(): BluetoothIdl.State {
    val adapter = runCatching { getSystemService(BluetoothManager::class.java)?.adapter }.getOrNull()
    val name = runCatching { adapter?.name }.getOrNull() ?: "andy"
    val devices = runCatching { adapter?.bondedDevices ?: emptySet() }.getOrDefault(emptySet()).map { dev ->
        BluetoothIdl.Device(
            address = dev.address ?: "",
            name = runCatching { dev.name }.getOrNull() ?: dev.address ?: "",
            paired = true,
            connected = false,
            batteryPercent = null,
        )
    }
    return BluetoothIdl.State(
        powered = runCatching { adapter?.isEnabled == true }.getOrDefault(false),
        name = name,
        address = BLUETOOTH_PUBLIC_ADDRESS,
        discovering = runCatching { adapter?.isDiscovering == true }.getOrDefault(false),
        devices = devices,
    )
}

/** Locally administered placeholder; the adapter address is not exposed to the session. */
private const val BLUETOOTH_PUBLIC_ADDRESS = "02:00:00:00:00:01"

internal fun AndyFrameworkService.brightness(): DisplayIdl.Brightness {
    val raw = runCatching { Settings.System.getInt(contentResolver, Settings.System.SCREEN_BRIGHTNESS, 191) }
        .getOrDefault(191).coerceIn(0, 255)
    return DisplayIdl.Brightness(percent = ((raw * 100 + 127) / 255).toLong(), current = raw.toLong(), max = 255)
}

internal fun AndyFrameworkService.notifications(): List<NotificationsIdl.Notification> =
    AndyNotificationListenerService.snapshot().map { n ->
        if (Policy.isProtected(n.pkg)) {
            val label = appLabel(n.pkg)
            NotificationsIdl.Notification(
                key = n.key, app = n.pkg, appName = label, title = label, body = "",
                postedUsec = n.postedMillis * 1000, urgency = n.urgency, actions = emptyList(), ongoing = n.ongoing,
            )
        } else {
            NotificationsIdl.Notification(
                key = n.key, app = n.pkg, appName = appLabel(n.pkg),
                title = Redaction.otp(n.title), body = Redaction.otp(n.text),
                postedUsec = n.postedMillis * 1000, urgency = n.urgency,
                actions = n.actions.mapIndexed { i, label -> NotificationsIdl.Action(i.toString(), label) },
                ongoing = n.ongoing,
            )
        }
    }

internal fun AndyFrameworkService.appLabel(pkg: String): String = runCatching {
    packageManager.getApplicationLabel(packageManager.getApplicationInfo(pkg, 0)).toString()
}.getOrNull()?.ifBlank { null } ?: pkg

internal fun AndyFrameworkService.apps(): List<AppsIdl.App> {
    val pm = packageManager
    val launchable = runCatching {
        pm.queryIntentActivities(Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER), PackageManager.ResolveInfoFlags.of(0))
            .mapNotNull { it.activityInfo?.packageName }.toSet()
    }.getOrDefault(emptySet())
    // Dynamically discover custom browsable URI schemes declared in each launchable app's
    // AndroidManifest `<intent-filter>` (ACTION_VIEW + CATEGORY_BROWSABLE) via the standard
    // binary AXML parser so Linux XDG desktop entries route deep links with zero hardcoded lists.
    val linuxOwnedSchemes = setOf(
        "http", "https", "file", "content", "mailto",
        "tel", "sms", "smsto", "mms", "about", "javascript", "data",
    )
    val androidNs = "http://schemas.android.com/apk/res/android"
    val schemesByPkg = HashMap<String, List<String>>()
    for (pkg in launchable) {
        val found = java.util.TreeSet<String>()
        runCatching {
            val pkgCtx = createPackageContext(pkg, 0)
            pkgCtx.assets.openXmlResourceParser("AndroidManifest.xml").use { xml ->
                var inFilter = false
                var hasView = false
                var hasBrowsable = false
                val filterSchemes = ArrayList<String>()
                var ev = xml.eventType
                while (ev != org.xmlpull.v1.XmlPullParser.END_DOCUMENT) {
                    when (ev) {
                        org.xmlpull.v1.XmlPullParser.START_TAG -> when (xml.name) {
                            "intent-filter" -> {
                                inFilter = true
                                hasView = false
                                hasBrowsable = false
                                filterSchemes.clear()
                            }
                            "action" -> if (inFilter) {
                                val name = xml.getAttributeValue(androidNs, "name")
                                if (name == Intent.ACTION_VIEW) hasView = true
                            }
                            "category" -> if (inFilter) {
                                val name = xml.getAttributeValue(androidNs, "name")
                                if (name == Intent.CATEGORY_BROWSABLE) hasBrowsable = true
                            }
                            "data" -> if (inFilter) {
                                val resId = xml.getAttributeResourceValue(androidNs, "scheme", 0)
                                val rawScheme = if (resId != 0) {
                                    runCatching { pkgCtx.resources.getString(resId) }.getOrNull()
                                } else {
                                    xml.getAttributeValue(androidNs, "scheme")
                                }
                                val s = rawScheme?.trim()?.lowercase()
                                if (!s.isNullOrEmpty()
                                    && s !in linuxOwnedSchemes
                                    && s[0].isLetter()
                                    && s.all { c -> c.isLetterOrDigit() || c == '+' || c == '-' || c == '.' }
                                ) {
                                    filterSchemes.add(s)
                                }
                            }
                        }
                        org.xmlpull.v1.XmlPullParser.END_TAG -> if (xml.name == "intent-filter") {
                            if (inFilter && hasView && hasBrowsable) {
                                found.addAll(filterSchemes)
                            }
                            inFilter = false
                        }
                    }
                    ev = xml.next()
                }
            }
        }
        if (found.isNotEmpty()) schemesByPkg[pkg] = found.toList()
    }
    return pm.getInstalledApplications(PackageManager.ApplicationInfoFlags.of(0))
        .sortedBy { it.packageName }
        .map { ai ->
            AppsIdl.App(
                `package` = ai.packageName,
                label = runCatching { pm.getApplicationLabel(ai).toString() }.getOrNull()?.ifBlank { null } ?: ai.packageName,
                launchable = ai.packageName in launchable,
                system = ai.flags and ApplicationInfo.FLAG_SYSTEM != 0,
                versionName = runCatching {
                    pm.getPackageInfo(ai.packageName, PackageManager.PackageInfoFlags.of(0)).versionName
                }.getOrNull() ?: "",
                schemes = schemesByPkg[ai.packageName]?.toList()?.takeIf { it.isNotEmpty() },
            )
        }
}

private fun AndyFrameworkService.activeTelephony(): TelephonyManager? {
    val base = runCatching { getSystemService(TelephonyManager::class.java) }.getOrNull() ?: return null
    val sub = activeSubscriptionId()
    return if (sub != SubscriptionManager.INVALID_SUBSCRIPTION_ID) base.createForSubscriptionId(sub) else base
}

internal fun activeSubscriptionId(): Int =
    SubscriptionManager.getDefaultDataSubscriptionId().takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
        ?: SubscriptionManager.getDefaultVoiceSubscriptionId().takeIf { it != SubscriptionManager.INVALID_SUBSCRIPTION_ID }
        ?: SubscriptionManager.getDefaultSmsSubscriptionId()

private fun accessTechnology(networkType: Int, override: Int): String = when {
    override == TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_NR_NSA ||
        override == TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_NR_ADVANCED ||
        networkType == TelephonyManager.NETWORK_TYPE_NR -> "NR"
    networkType == TelephonyManager.NETWORK_TYPE_LTE ||
        override == TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_LTE_CA ||
        override == TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_LTE_ADVANCED_PRO -> "LTE"
    networkType == TelephonyManager.NETWORK_TYPE_HSPAP -> "HSPA+"
    networkType == TelephonyManager.NETWORK_TYPE_HSPA ||
        networkType == TelephonyManager.NETWORK_TYPE_HSDPA ||
        networkType == TelephonyManager.NETWORK_TYPE_HSUPA -> "HSPA"
    networkType == TelephonyManager.NETWORK_TYPE_UMTS -> "UMTS"
    networkType == TelephonyManager.NETWORK_TYPE_EDGE -> "EDGE"
    networkType == TelephonyManager.NETWORK_TYPE_GPRS -> "GPRS"
    networkType == TelephonyManager.NETWORK_TYPE_GSM -> "GSM"
    else -> ""
}

internal fun AndyFrameworkService.modemState(): TelephonyIdl.ModemState {
    val tm = activeTelephony()
    val simReady = runCatching { tm?.simState == TelephonyManager.SIM_STATE_READY }.getOrDefault(false)
    val ss = runCatching { tm?.serviceState }.getOrNull() ?: lastServiceState
    val opName = runCatching {
        ss?.operatorAlphaLong?.takeIf { it.isNotBlank() } ?: tm?.networkOperatorName?.takeIf { it.isNotBlank() } ?: tm?.simOperatorName
    }.getOrNull() ?: ""
    val opCode = runCatching { ss?.operatorNumeric?.takeIf { it.isNotBlank() } ?: tm?.networkOperator }.getOrNull() ?: ""
    val display = lastDisplayInfo
    val netType = display?.networkType?.takeIf { it != TelephonyManager.NETWORK_TYPE_UNKNOWN }
        ?: runCatching { tm?.dataNetworkType?.takeIf { it != TelephonyManager.NETWORK_TYPE_UNKNOWN } ?: tm?.voiceNetworkType }.getOrNull()
        ?: TelephonyManager.NETWORK_TYPE_UNKNOWN
    val liveLevel = runCatching { tm?.signalStrength?.level }.getOrNull()?.takeIf { it in 0..4 }
    val level = liveLevel ?: lastSignalLevel.takeIf { it in 0..4 } ?: 0
    // User mobile-data preference ONLY (never OR with IMS/VoLTE TRANSPORT_CELLULAR bearer or
    // stale lastDataState, which caused the Mobile Data toggle to bounce back ON after disabling).
    val rawUserMobileData = runCatching {
        tm?.javaClass?.getMethod("isDataEnabledForReason", Int::class.javaPrimitiveType)
            ?.invoke(tm, 0 /* DATA_ENABLED_REASON_USER */) as? Boolean
    }.getOrNull()
        ?: runCatching { tm?.isDataEnabled }.getOrNull()
        ?: runCatching { Settings.Global.getInt(contentResolver, "mobile_data", 0) != 0 }.getOrDefault(false)
    val mobileData = telephony.resolveMobileData(rawUserMobileData)
    val roamingAllowed = runCatching { Settings.Global.getInt(contentResolver, Settings.Global.DATA_ROAMING, 1) != 0 }.getOrDefault(true)
    val airplane = runCatching { Settings.Global.getInt(contentResolver, Settings.Global.AIRPLANE_MODE_ON, 0) != 0 }.getOrDefault(false)
    val voiceReg = ss?.state ?: ServiceState.STATE_OUT_OF_SERVICE
    val dataReg = runCatching {
        ss?.javaClass?.getMethod("getDataRegState")?.invoke(ss) as? Int
    }.getOrNull() ?: ServiceState.STATE_OUT_OF_SERVICE
    val inService = voiceReg == ServiceState.STATE_IN_SERVICE || dataReg == ServiceState.STATE_IN_SERVICE
    val isRoaming = ss?.roaming == true || runCatching {
        ss?.javaClass?.getMethod("getDataRoaming")?.invoke(ss) as? Boolean == true
    }.getOrDefault(false)
    val registration = when {
        airplane || !simReady -> TelephonyIdl.RegistrationState.IDLE
        inService -> if (isRoaming) TelephonyIdl.RegistrationState.ROAMING else TelephonyIdl.RegistrationState.HOME
        ss == null -> if (opCode.isNotBlank() && netType != TelephonyManager.NETWORK_TYPE_UNKNOWN) {
            TelephonyIdl.RegistrationState.HOME
        } else {
            TelephonyIdl.RegistrationState.UNKNOWN
        }
        voiceReg == ServiceState.STATE_EMERGENCY_ONLY -> TelephonyIdl.RegistrationState.DENIED
        voiceReg == ServiceState.STATE_OUT_OF_SERVICE -> TelephonyIdl.RegistrationState.SEARCHING
        else -> TelephonyIdl.RegistrationState.IDLE
    }
    val registered = registration == TelephonyIdl.RegistrationState.HOME ||
        registration == TelephonyIdl.RegistrationState.ROAMING
    // Android reports 0..4 bars; while registered and callable, keep >= 20% (1 bar) so transient
    // 5G/LTE level=0 readings never display "no service" while calls still work.
    val quality = if (!simReady || airplane || !registered) 0 else when (level) {
        0 -> 20
        1 -> 40
        2 -> 60
        3 -> 85
        else -> 100
    }
    val sub = activeSubscriptionId()
    val ownNumber = runCatching {
        getSystemService(SubscriptionManager::class.java)?.getPhoneNumber(sub)?.takeIf { it.isNotBlank() }
    }.getOrNull()
    val imei = runCatching { tm?.imei?.takeIf { it.isNotBlank() } }.getOrNull()
    return TelephonyIdl.ModemState(
        present = tm != null,
        simReady = simReady,
        operatorName = opName,
        operatorCode = opCode,
        registration = registration,
        accessTechnology = accessTechnology(netType, display?.overrideNetworkType ?: TelephonyDisplayInfo.OVERRIDE_NETWORK_TYPE_NONE),
        signalQuality = quality.toLong(),
        mobileData = mobileData,
        dataRoaming = roamingAllowed,
        airplaneMode = airplane,
        ownNumber = ownNumber,
        imei = imei,
        calls = calls(tm),
    )
}

/**
 * Calls tracked by [AndyInCallService]. While that service is not bound (no
 * dialer role yet), a call reported only by TelephonyManager appears as id 0.
 */
private fun AndyFrameworkService.calls(tm: TelephonyManager?): List<TelephonyIdl.Call> {
    val tracked = AndyInCallService.calls()
    if (tracked.isNotEmpty() || AndyInCallService.isInDisconnectCooldown()) return tracked
    @Suppress("DEPRECATION")
    val legacy = runCatching { tm?.callState }.getOrNull() ?: TelephonyManager.CALL_STATE_IDLE
    val inCall = legacy != TelephonyManager.CALL_STATE_IDLE ||
        runCatching { getSystemService(TelecomManager::class.java)?.isInCall == true }.getOrDefault(false)
    if (!inCall) return emptyList()
    val ringing = legacy == TelephonyManager.CALL_STATE_RINGING
    return listOf(
        TelephonyIdl.Call(
            id = 0,
            number = lastIncomingNumber,
            direction = if (ringing) TelephonyIdl.CallDirection.INCOMING else TelephonyIdl.CallDirection.OUTGOING,
            state = if (ringing) TelephonyIdl.CallState.RINGING_IN else TelephonyIdl.CallState.ACTIVE,
            startedUsec = null,
        ),
    )
}

internal fun AndyFrameworkService.hardware(): SystemIdl.Hardware {
    val dm = getSystemService(DisplayManager::class.java)
    val displays = dm?.displays?.map { d ->
        val m = d.mode
        "${d.displayId}:${m.physicalWidth}x${m.physicalHeight}@${Math.round(m.refreshRate)}"
    } ?: emptyList()
    val cameras = runCatching { getSystemService(CameraManager::class.java)?.cameraIdList?.size ?: 0 }.getOrDefault(0)
    return SystemIdl.Hardware(
        manufacturer = Build.MANUFACTURER ?: "",
        model = Build.MODEL ?: "",
        device = Build.DEVICE ?: "",
        soc = Build.SOC_MODEL ?: "",
        abis = Build.SUPPORTED_ABIS.toList(),
        sdk = Build.VERSION.SDK_INT.toLong(),
        displays = displays,
        cameras = cameras.toLong(),
        features = packageManager.systemAvailableFeatures.mapNotNull { it.name }.sorted(),
    )
}

internal fun AndyFrameworkService.security(): SystemIdl.Security = SystemIdl.Security(
    buildType = Build.TYPE ?: "",
    buildTags = Build.TAGS ?: "",
    verifiedBoot = systemProperty("ro.boot.verifiedbootstate"),
    adbEnabled = Settings.Global.getInt(contentResolver, Settings.Global.ADB_ENABLED, 0) == 1,
    accessibilityServices = Settings.Secure.getString(contentResolver, Settings.Secure.ENABLED_ACCESSIBILITY_SERVICES)
        ?.split(':')?.filter { it.isNotBlank() } ?: emptyList(),
    suPresent = SU_PATHS.any { File(it).exists() },
)

private val SU_PATHS = listOf("/system/bin/su", "/system/xbin/su", "/system_ext/bin/su", "/vendor/bin/su", "/sbin/su")

internal fun systemProperty(name: String, default: String = ""): String = runCatching {
    Class.forName("android.os.SystemProperties").getMethod("get", String::class.java, String::class.java)
        .invoke(null, name, default) as String
}.getOrDefault(default)

/** State of every interface in one object (org.andy.System.GetSnapshot). */
internal fun AndyFrameworkService.snapshot(): JSONObject = JSONObject()
    .put("battery", battery().toJson())
    .put("wifi", wifiState().toJson())
    .put("dnsServers", JSONArray(dnsServers()))
    .put("bluetooth", bluetoothState().toJson())
    .put("brightness", brightness().toJson())
    .put("torch", torch().toJson())
    .put("modem", modemState().toJson())
    .put("sensors", sensorReadings().toJson())
    .put("notifications", JSONArray(notifications().map { it.toJson() }))
    .put("apps", JSONArray(apps().map { it.toJson() }))
    .put("ringer", ringer().toJson())
    .put("theme", Settings.Secure.getString(contentResolver, THEME_SETTING) ?: JSONObject.NULL)

internal fun AndyFrameworkService.doNotDisturb(): Boolean = runCatching {
    getSystemService(NotificationManager::class.java)?.currentInterruptionFilter.let {
        it != null && it != NotificationManager.INTERRUPTION_FILTER_ALL && it != NotificationManager.INTERRUPTION_FILTER_UNKNOWN
    }
}.getOrDefault(false)

/** Settings.Secure key holding the active theme name (spec/naming.yaml identifiers.settings). */
internal const val THEME_SETTING = "andy_theme"
internal const val THEME_ACCENT_SETTING = "andy_theme_accent"

internal fun AndyFrameworkService.ringer(): AudioIdl.Ringer {
    val am = getSystemService(AudioManager::class.java)
    val mode = when (am?.ringerMode) {
        AudioManager.RINGER_MODE_SILENT -> AudioIdl.RingerMode.SILENT
        AudioManager.RINGER_MODE_VIBRATE -> AudioIdl.RingerMode.VIBRATE
        else -> AudioIdl.RingerMode.NORMAL
    }
    val vibrateOnRing = runCatching {
        Settings.System.getInt(contentResolver, "vibrate_when_ringing", 1) != 0 &&
            Settings.System.getInt(contentResolver, "ring_vibration_intensity", 2) != 0
    }.getOrDefault(mode != AudioIdl.RingerMode.SILENT)
    val haptics = runCatching {
        Settings.System.getInt(contentResolver, Settings.System.HAPTIC_FEEDBACK_ENABLED, 1) != 0
    }.getOrDefault(true)
    return AudioIdl.Ringer(mode = mode, doNotDisturb = doNotDisturb(), vibrateOnRing = vibrateOnRing, haptics = haptics)
}

internal fun AndyFrameworkService.sensorReadings(): SensorsIdl.Readings {
    val o = orientationBridge
    return SensorsIdl.Readings(
        hasAccelerometer = o?.hasAccelerometer == true,
        orientation = o?.orientation ?: "undefined",
        tilt = o?.tilt ?: "undefined",
        hasLight = false,
        lightLux = null,
        hasProximity = false,
        proximityNear = null,
        claimed = if (o?.claimed == true) listOf(SensorsIdl.Sensor.ACCELEROMETER) else emptyList(),
    )
}
