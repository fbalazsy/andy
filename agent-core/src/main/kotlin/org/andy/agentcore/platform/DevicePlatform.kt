package org.andy.agentcore.platform

import kotlinx.serialization.Serializable
import org.andy.agentcore.payment.PayBySquare
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicInteger

@Serializable
data class DeviceStatus(
    val deviceCodename: String,
    val androidApi: Int,
    val adbEnabled: Boolean,
    val enabledAccessibilityServices: List<String>,
    val rootPresent: Boolean,
    val activeTheme: String,
    val tetheringActive: Boolean,
    val virtualDisplayIds: List<Int>,
)

@Serializable
data class AppFunctionInfo(
    val id: String,
    val packageName: String,
    val description: String,
    val schema: Map<String, String>,
)

@Serializable
data class UiWindowState(
    val displayId: Int,
    val foregroundPackage: String,
    val isFlagSecure: Boolean,
    val elements: List<UiElement>,
)

@Serializable
data class UiElement(
    val id: String,
    val text: String,
    val clickable: Boolean,
    val bounds: String,
)

@Serializable
data class NotificationItem(
    val id: String,
    val packageName: String,
    val title: String,
    val text: String,
)

@Serializable
data class ThemePalette(
    val name: String,
    val mode: String, // dark | light
    val accent: String,
    val background: String,
    val foreground: String,
)

@Serializable
data class ContactItem(
    val id: String,
    val name: String,
    val phone: String,
    val email: String = "",
)

@Serializable
data class CalendarEvent(
    val id: String,
    val title: String,
    val startIso: String,
    val endIso: String,
)

@Serializable
data class PaymentStageResult(
    val targetApp: String,
    val handoffMode: String,
    val payBySquareCode: String,
    val paymeUrl: String = "",
    val summary: String,
    val awaitingBiometricInBankApp: Boolean,
)

@Serializable
data class BatteryState(
    val percentage: Double,
    val state: Int, // UPower Device State: 1=Charging, 2=Discharging, 4=FullyCharged
    val isPresent: Boolean = true,
    val timeToEmpty: Long = 0L,
    val timeToFull: Long = 0L,
    val powerSupply: Boolean = true,
    val onBattery: Boolean = true,
)

@Serializable
data class WifiState(
    val enabled: Boolean,
    val connected: Boolean,
    val ssid: String,
    val signalStrength: Int, // 0..100
    val state: Int, // NM_STATE: 70=CONNECTED_GLOBAL, 30=DISCONNECTED, 20=ASLEEP
    val connectivity: Int, // NM_CONNECTIVITY: 4=FULL, 1=NONE
    val ipAddress: String = "",
)

@Serializable
data class BluetoothDeviceInfo(
    val address: String,
    val name: String,
    val paired: Boolean,
    val connected: Boolean,
    val batteryPercentage: Int = -1,
)

@Serializable
data class BluetoothState(
    val powered: Boolean,
    val name: String,
    val alias: String,
    val discovering: Boolean = false,
    val address: String = "02:00:00:00:00:01",
    val devices: List<BluetoothDeviceInfo> = emptyList(),
)

@Serializable
data class BrightnessState(
    val percent: Int, // 0..100
    val current: Int, // 0..max
    val max: Int = 255,
)

@Serializable
data class LaunchableApp(
    val packageName: String,
    val label: String,
    val iconName: String = "application-x-executable",
    val launchable: Boolean = true,
)

@Serializable
data class SystemSnapshot(
    val battery: BatteryState,
    val wifi: WifiState,
    val bluetooth: BluetoothState,
    val brightness: BrightnessState,
    val notifications: List<NotificationItem>,
    val apps: List<LaunchableApp>,
    val dnsServers: List<String>,
)

sealed interface DeviceEvent {
    val kind: String

    data class BatteryChanged(val battery: BatteryState) : DeviceEvent {
        override val kind: String = "battery_changed"
    }

    data class WifiChanged(val wifi: WifiState) : DeviceEvent {
        override val kind: String = "wifi_changed"
    }

    data class BluetoothChanged(val bluetooth: BluetoothState) : DeviceEvent {
        override val kind: String = "bluetooth_changed"
    }

    data class BrightnessChanged(val brightness: BrightnessState) : DeviceEvent {
        override val kind: String = "brightness_changed"
    }

    data class NotificationsChanged(val notifications: List<NotificationItem>) : DeviceEvent {
        override val kind: String = "notifications_changed"
    }

    data class AppsChanged(val apps: List<LaunchableApp>) : DeviceEvent {
        override val kind: String = "apps_changed"
    }

    data class DnsChanged(val dnsServers: List<String>) : DeviceEvent {
        override val kind: String = "dns_changed"
    }

    data class StatusChanged(val status: DeviceStatus) : DeviceEvent {
        override val kind: String = "status_changed"
    }
}

/**
 * Abstraction over AOSP Binder services (implemented via platform-signed system APIs on Android
 * and via InMemoryDevicePlatform for host JVM / CI verification).
 */
interface DevicePlatform {
    fun getStatus(): DeviceStatus
    fun listAppFunctions(): List<AppFunctionInfo>
    fun executeAppFunction(functionId: String, params: Map<String, String>): String
    fun getUiWindow(displayId: Int): UiWindowState
    fun injectUiAction(displayId: Int, action: String, target: String, text: String?): String
    fun launchOnVirtualDisplay(packageName: String): Int
    fun launchApp(packageName: String): String
    fun listPackages(): List<String>
    fun installPackage(apkPath: String, packageName: String): String
    fun deletePackage(packageName: String): String
    fun forceStopPackage(packageName: String): String
    fun getSetting(namespace: String, key: String): String?
    fun setSetting(namespace: String, key: String, value: String)
    fun applyThemeOverlay(palette: ThemePalette): String
    fun setWallpaper(imagePath: String): String
    fun getClipboard(): Pair<String, Boolean> // (content, isSensitive)
    fun setClipboard(content: String)
    fun setTethering(enabled: Boolean, mode: String): Boolean
    fun listNotifications(): List<NotificationItem>
    fun dismissNotification(id: String): Boolean
    fun postNotification(packageName: String, title: String, text: String): NotificationItem
    fun getSystemSnapshot(): SystemSnapshot
    fun setWifiEnabled(enabled: Boolean): WifiState
    fun setBluetoothPowered(powered: Boolean): BluetoothState
    fun setBrightnessPercent(percent: Int): BrightnessState
    fun addEventListener(listener: (DeviceEvent) -> Unit): AutoCloseable
    fun searchContacts(query: String): List<ContactItem>
    fun listCalendarEvents(): List<CalendarEvent>
    fun createCalendarEvent(title: String, startIso: String, endIso: String): CalendarEvent
    fun setAlarm(hour: Int, minute: Int, label: String): String
    fun controlMedia(command: String): String
    fun listWorkspaceFiles(dir: String): List<String>
    fun readWorkspaceFile(path: String): String
    fun writeWorkspaceFile(path: String, content: String): String
    fun stagePayBySquare(encoded: PayBySquare.EncodedPayBySquare, targetApp: String): PaymentStageResult
    fun sendSms(recipient: String, body: String): String
    fun placeCall(number: String): String
}

class InMemoryDevicePlatform(
    private val codename: String = "omandy-kvm",
) : DevicePlatform {
    private val packages = linkedSetOf(
        "org.andy.agentcore",
        "org.omandy.launcher",
        "org.andy.terminal",
        "com.android.settings",
        "com.example.bank",
        "com.example.bank.auth",
    )
    private val appLabels = mutableMapOf(
        "org.andy.agentcore" to ("Omandy AgentCore" to false),
        "org.omandy.launcher" to ("Omandy SurfaceHost" to false),
        "org.andy.terminal" to ("Omandy Terminal" to true),
        "com.android.settings" to ("Android Settings" to true),
        "com.example.bank" to ("Example Bank" to true),
        "com.example.bank.auth" to ("Example Bank Auth" to true),
    )
    private val settings = mutableMapOf(
        "global:adb_enabled" to "0",
        "global:development_settings_enabled" to "0",
        "system:screen_off_timeout" to "30000",
        "system:screen_brightness" to "191",
        "secure:andy_theme" to "tokyo-night",
    )
    private var activeTheme = "tokyo-night"
    private var activeWallpaper = "default"
    private var tetheringActive = false
    private var batteryState = BatteryState(
        percentage = 82.0,
        state = 2, // Discharging
        isPresent = true,
        timeToEmpty = 28800L,
        timeToFull = 0L,
        powerSupply = true,
        onBattery = true,
    )
    private var wifiState = WifiState(
        enabled = true,
        connected = true,
        ssid = "Omarchy-5G",
        signalStrength = 84,
        state = 70, // NM_STATE_CONNECTED_GLOBAL
        connectivity = 4, // NM_CONNECTIVITY_FULL
        ipAddress = "192.0.2.42",
    )
    private var bluetoothState = BluetoothState(
        powered = true,
        name = "omandy-$codename",
        alias = "omandy-$codename",
        discovering = false,
        address = "02:00:00:00:00:01",
        devices = listOf(
            BluetoothDeviceInfo(
                address = "02:00:00:00:00:02",
                name = "BT Earbuds",
                paired = true,
                connected = true,
                batteryPercentage = 90,
            ),
        ),
    )
    private var brightnessState = BrightnessState(
        percent = 75,
        current = 191,
        max = 255,
    )
    private val dnsServers = mutableListOf("1.1.1.1", "9.9.9.9")
    private val listeners = CopyOnWriteArrayList<(DeviceEvent) -> Unit>()
    private val nextNotificationSeq = AtomicInteger(3)
    private val contacts = mutableListOf(
        ContactItem("c1", "Alice", "+421900111222", "alice@home.local"),
        ContactItem("c2", "Uctovnicka", "+421900333444", "ucto@acme.sk"),
    )
    private val calendarEvents = mutableListOf(
        CalendarEvent("ev1", "Omandy P5 KVM gate", "2026-12-06T09:00:00+01:00", "2026-12-06T10:00:00+01:00"),
    )
    private val workspaceFiles = mutableMapOf(
        "/storage/emulated/0/Download/faktura-telekom.txt" to "IBAN: SK3112000000198742637541\nSuma: 142.50 EUR\nVS: 20261205\n",
    )
    private var clipboardText = ""
    private var clipboardSensitive = false
    private val virtualDisplays = mutableMapOf<Int, UiWindowState>()
    private var nextDisplayId = 10

    var mainWindow: UiWindowState = UiWindowState(
        displayId = 0,
        foregroundPackage = "org.omandy.launcher",
        isFlagSecure = false,
        elements = listOf(
            UiElement("cmd_bar", "Ask omandy...", clickable = true, bounds = "[32,120,1048,220]"),
            UiElement("mic_btn", "Dictate", clickable = true, bounds = "[960,120,1048,220]"),
        ),
    )

    val notifications = mutableListOf(
        NotificationItem("n1", "com.android.messaging", "Example Bank", "Autorizacny kod 849201 pre platbu"),
        NotificationItem("n2", "org.andy.terminal", "Build", "cargo test passed"),
    )

    private val appFunctions = listOf(
        AppFunctionInfo(
            id = "org.omandy.calendar/create_event",
            packageName = "org.omandy.calendar",
            description = "Create a local calendar event via Android 17 AppFunctionManager",
            schema = mapOf("title" to "string", "start_iso" to "string"),
        )
    )

    private fun emit(event: DeviceEvent) {
        for (listener in listeners) {
            runCatching { listener(event) }
        }
    }

    override fun addEventListener(listener: (DeviceEvent) -> Unit): AutoCloseable {
        listeners.add(listener)
        return AutoCloseable { listeners.remove(listener) }
    }

    fun setBatteryForTest(state: BatteryState) {
        synchronized(this) {
            batteryState = state
        }
        emit(DeviceEvent.BatteryChanged(state))
    }

    fun setDnsServersForTest(servers: List<String>) {
        val copy = synchronized(this) {
            dnsServers.clear()
            dnsServers.addAll(servers)
            dnsServers.toList()
        }
        emit(DeviceEvent.DnsChanged(copy))
    }

    fun setSensitiveClipboardForTest(secret: String) {
        clipboardText = secret
        clipboardSensitive = true
    }

    private fun currentLaunchableApps(): List<LaunchableApp> =
        packages.sorted().map { pkg ->
            val (label, launchable) = appLabels[pkg] ?: (pkg.substringAfterLast('.').replaceFirstChar { it.uppercase() } to true)
            LaunchableApp(
                packageName = pkg,
                label = label,
                iconName = "android",
                launchable = launchable,
            )
        }

    override fun getSystemSnapshot(): SystemSnapshot = synchronized(this) {
        SystemSnapshot(
            battery = batteryState,
            wifi = wifiState,
            bluetooth = bluetoothState,
            brightness = brightnessState,
            notifications = notifications.toList(),
            apps = currentLaunchableApps(),
            dnsServers = dnsServers.toList(),
        )
    }

    override fun setWifiEnabled(enabled: Boolean): WifiState {
        val next = synchronized(this) {
            wifiState = if (enabled) {
                wifiState.copy(
                    enabled = true,
                    connected = true,
                    ssid = wifiState.ssid.ifBlank { "Omarchy-5G" },
                    signalStrength = if (wifiState.signalStrength > 0) wifiState.signalStrength else 84,
                    state = 70,
                    connectivity = 4,
                    ipAddress = wifiState.ipAddress.ifBlank { "192.0.2.42" },
                )
            } else {
                wifiState.copy(
                    enabled = false,
                    connected = false,
                    ssid = "",
                    signalStrength = 0,
                    state = 20,
                    connectivity = 1,
                    ipAddress = "",
                )
            }
            wifiState
        }
        emit(DeviceEvent.WifiChanged(next))
        return next
    }

    override fun setBluetoothPowered(powered: Boolean): BluetoothState {
        val next = synchronized(this) {
            bluetoothState = bluetoothState.copy(
                powered = powered,
                discovering = if (powered) bluetoothState.discovering else false,
                devices = if (powered) {
                    bluetoothState.devices
                } else {
                    bluetoothState.devices.map { it.copy(connected = false) }
                },
            )
            bluetoothState
        }
        emit(DeviceEvent.BluetoothChanged(next))
        return next
    }

    override fun setBrightnessPercent(percent: Int): BrightnessState {
        val clamped = percent.coerceIn(0, 100)
        val raw = ((clamped * 255) + 50) / 100
        val next = synchronized(this) {
            brightnessState = BrightnessState(percent = clamped, current = raw, max = 255)
            settings["system:screen_brightness"] = raw.toString()
            brightnessState
        }
        emit(DeviceEvent.BrightnessChanged(next))
        return next
    }

    override fun launchApp(packageName: String): String {
        val exists = synchronized(this) { packages.contains(packageName) }
        require(exists) { "Package not installed: $packageName" }
        val status = synchronized(this) {
            mainWindow = UiWindowState(
                displayId = 0,
                foregroundPackage = packageName,
                isFlagSecure = packageName.startsWith("com.example.bank.") || packageName.startsWith("com.example.bank."),
                elements = listOf(UiElement("root", packageName, clickable = true, bounds = "[0,0,1080,2412]")),
            )
            getStatus()
        }
        emit(DeviceEvent.StatusChanged(status))
        return "Launched $packageName on display 0"
    }

    override fun getStatus(): DeviceStatus = DeviceStatus(
        deviceCodename = codename,
        androidApi = 37,
        adbEnabled = settings["global:adb_enabled"] == "1",
        enabledAccessibilityServices = emptyList(),
        rootPresent = false,
        activeTheme = activeTheme,
        tetheringActive = tetheringActive,
        virtualDisplayIds = virtualDisplays.keys.sorted(),
    )

    override fun listAppFunctions(): List<AppFunctionInfo> = appFunctions

    override fun executeAppFunction(functionId: String, params: Map<String, String>): String {
        val fn = appFunctions.firstOrNull { it.id == functionId }
            ?: throw IllegalArgumentException("Unknown AppFunction: $functionId")
        return "Executed ${fn.id} with $params"
    }

    override fun getUiWindow(displayId: Int): UiWindowState =
        if (displayId == 0) mainWindow
        else virtualDisplays[displayId] ?: throw IllegalArgumentException("Unknown displayId: $displayId")

    override fun injectUiAction(displayId: Int, action: String, target: String, text: String?): String {
        val win = getUiWindow(displayId)
        return "Injected $action on display=$displayId (${win.foregroundPackage}) target=$target text=${text ?: ""}"
    }

    override fun launchOnVirtualDisplay(packageName: String): Int {
        val (id, status) = synchronized(this) {
            val newId = nextDisplayId++
            virtualDisplays[newId] = UiWindowState(
                displayId = newId,
                foregroundPackage = packageName,
                isFlagSecure = false,
                elements = listOf(UiElement("root", packageName, clickable = true, bounds = "[0,0,1080,2400]")),
            )
            newId to getStatus()
        }
        emit(DeviceEvent.StatusChanged(status))
        return id
    }

    override fun listPackages(): List<String> = synchronized(this) { packages.sorted() }

    override fun installPackage(apkPath: String, packageName: String): String {
        val apps = synchronized(this) {
            packages.add(packageName)
            appLabels.putIfAbsent(packageName, packageName.substringAfterLast('.').replaceFirstChar { it.uppercase() } to true)
            currentLaunchableApps()
        }
        emit(DeviceEvent.AppsChanged(apps))
        return "Installed $packageName from $apkPath via PackageInstaller.Session"
    }

    override fun deletePackage(packageName: String): String {
        val apps = synchronized(this) {
            packages.remove(packageName)
            appLabels.remove(packageName)
            currentLaunchableApps()
        }
        emit(DeviceEvent.AppsChanged(apps))
        return "Deleted $packageName via PackageInstaller"
    }

    override fun forceStopPackage(packageName: String): String = "Force-stopped $packageName"

    override fun getSetting(namespace: String, key: String): String? = settings["$namespace:$key"]

    override fun setSetting(namespace: String, key: String, value: String) {
        settings["$namespace:$key"] = value
    }

    override fun applyThemeOverlay(palette: ThemePalette): String {
        val status = synchronized(this) {
            activeTheme = palette.name
            settings["secure:andy_theme"] = palette.name
            getStatus()
        }
        emit(DeviceEvent.StatusChanged(status))
        return "Committed FabricatedOverlay '${palette.name}' (mode=${palette.mode}, accent=${palette.accent})"
    }

    override fun setWallpaper(imagePath: String): String {
        activeWallpaper = imagePath
        return "Applied wallpaper from $imagePath via WallpaperManager"
    }

    override fun getClipboard(): Pair<String, Boolean> = clipboardText to clipboardSensitive

    override fun setClipboard(content: String) {
        clipboardText = content
        clipboardSensitive = false
    }

    override fun setTethering(enabled: Boolean, mode: String): Boolean {
        val status = synchronized(this) {
            tetheringActive = enabled
            getStatus()
        }
        emit(DeviceEvent.StatusChanged(status))
        return tetheringActive
    }

    override fun listNotifications(): List<NotificationItem> = synchronized(this) { notifications.toList() }

    override fun dismissNotification(id: String): Boolean {
        val (removed, snapshot) = synchronized(this) {
            val ok = notifications.removeIf { it.id == id }
            ok to notifications.toList()
        }
        if (removed) {
            emit(DeviceEvent.NotificationsChanged(snapshot))
        }
        return removed
    }

    override fun postNotification(packageName: String, title: String, text: String): NotificationItem {
        val item = NotificationItem(
            id = "n${nextNotificationSeq.getAndIncrement()}",
            packageName = packageName,
            title = title,
            text = text,
        )
        val snapshot = synchronized(this) {
            notifications.add(item)
            notifications.toList()
        }
        emit(DeviceEvent.NotificationsChanged(snapshot))
        return item
    }

    override fun searchContacts(query: String): List<ContactItem> {
        val q = query.trim().lowercase()
        return if (q.isEmpty()) contacts.toList()
        else contacts.filter { it.name.lowercase().contains(q) || it.phone.contains(q) || it.email.lowercase().contains(q) }
    }

    override fun listCalendarEvents(): List<CalendarEvent> = calendarEvents.toList()

    override fun createCalendarEvent(title: String, startIso: String, endIso: String): CalendarEvent {
        val ev = CalendarEvent("ev${calendarEvents.size + 1}", title, startIso, endIso)
        calendarEvents.add(ev)
        return ev
    }

    override fun setAlarm(hour: Int, minute: Int, label: String): String {
        require(hour in 0..23 && minute in 0..59) { "Invalid alarm time $hour:$minute" }
        return "Alarm set for %02d:%02d (%s)".format(hour, minute, label.ifBlank { "omandy" })
    }

    override fun controlMedia(command: String): String {
        require(command in setOf("play", "pause", "toggle", "next", "previous")) { "Unsupported media command: $command" }
        return "MediaSession dispatched '$command'"
    }

    override fun listWorkspaceFiles(dir: String): List<String> =
        workspaceFiles.keys.filter { it.startsWith(dir) }.sorted()

    override fun readWorkspaceFile(path: String): String {
        require(!path.startsWith("/data/user/")) { "Direct reads under /data/user/ are forbidden" }
        return workspaceFiles[path] ?: throw IllegalArgumentException("File not found: $path")
    }

    override fun writeWorkspaceFile(path: String, content: String): String {
        require(path.startsWith("/storage/emulated/0/")) { "Writes restricted to /storage/emulated/0/" }
        workspaceFiles[path] = content
        return "Wrote ${content.length} bytes to $path"
    }

    override fun stagePayBySquare(encoded: PayBySquare.EncodedPayBySquare, targetApp: String): PaymentStageResult {
        postNotification(
            packageName = "org.andy.agentcore",
            title = "Payment staged",
            text = "Confirm ${encoded.formattedAmount} in $targetApp with fingerprint",
        )
        return PaymentStageResult(
            targetApp = targetApp,
            handoffMode = "payme_deeplink_and_pay_by_square_staged",
            payBySquareCode = encoded.code,
            paymeUrl = encoded.paymeUrl,
            summary = encoded.summary,
            awaitingBiometricInBankApp = true,
        )
    }

    override fun sendSms(recipient: String, body: String): String =
        "Sent SMS to $recipient (${body.length} chars)"

    override fun placeCall(number: String): String =
        "Placed call to $number via TelecomManager"
}
