package org.andy.agentcore.broker

import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.encodeToJsonElement
import kotlinx.serialization.json.intOrNull
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import org.andy.agentcore.payment.PayBySquare
import org.andy.agentcore.platform.BatteryState
import org.andy.agentcore.platform.BluetoothState
import org.andy.agentcore.platform.BrightnessState
import org.andy.agentcore.platform.DeviceEvent
import org.andy.agentcore.platform.DevicePlatform
import org.andy.agentcore.platform.DeviceStatus
import org.andy.agentcore.platform.LaunchableApp
import org.andy.agentcore.platform.NotificationItem
import org.andy.agentcore.platform.SystemSnapshot
import org.andy.agentcore.platform.ThemePalette
import org.andy.agentcore.platform.WifiState
import org.andy.agentcore.policy.AuditLog
import org.andy.agentcore.policy.CapabilityTier
import org.andy.agentcore.policy.OtpRedactor
import org.andy.agentcore.policy.PolicyDecision
import org.andy.agentcore.policy.PolicyEngine
import org.andy.agentcore.policy.SignedApproval
import java.util.concurrent.atomic.AtomicLong

@Serializable
data class ToolDefinition(
    val name: String,
    val description: String,
    val tier: String,
    val inputSchema: JsonObject,
)

@Serializable
data class ToolResult(
    val ok: Boolean,
    val content: String,
    val data: JsonElement? = null,
    val requiresApproval: Boolean = false,
)

class CapabilityBroker(
    val platform: DevicePlatform,
    val policy: PolicyEngine = PolicyEngine(),
    val audit: AuditLog = AuditLog(),
) {
    private val json = Json {
        encodeDefaults = true
        ignoreUnknownKeys = true
    }
    private val eventSeq = AtomicLong(0)

    fun redactNotifications(items: List<NotificationItem>): List<NotificationItem> =
        items.map { n ->
            if (policy.guard.isProtected(n.packageName)) {
                n.copy(title = "[PROTECTED_APP]", text = "[REDACTED]")
            } else {
                n.copy(title = OtpRedactor.redact(n.title), text = OtpRedactor.redact(n.text))
            }
        }

    fun getRedactedSystemSnapshot(): SystemSnapshot {
        val raw = platform.getSystemSnapshot()
        return raw.copy(notifications = redactNotifications(raw.notifications))
    }

    fun encodeInitialStateNotification(): String {
        val snap = getRedactedSystemSnapshot()
        return json.encodeToString(
            buildJsonObject {
                put("jsonrpc", "2.0")
                put("method", "notifications/phone.state")
                put("params", json.encodeToJsonElement(SystemSnapshot.serializer(), snap))
            },
        )
    }

    fun subscribeEvents(onJsonLine: (String) -> Unit): AutoCloseable =
        platform.addEventListener { ev ->
            val seq = eventSeq.incrementAndGet()
            val payload: JsonElement = when (ev) {
                is DeviceEvent.BatteryChanged -> json.encodeToJsonElement(BatteryState.serializer(), ev.battery)
                is DeviceEvent.WifiChanged -> json.encodeToJsonElement(WifiState.serializer(), ev.wifi)
                is DeviceEvent.BluetoothChanged -> json.encodeToJsonElement(BluetoothState.serializer(), ev.bluetooth)
                is DeviceEvent.BrightnessChanged -> json.encodeToJsonElement(BrightnessState.serializer(), ev.brightness)
                is DeviceEvent.NotificationsChanged -> {
                    val safe = redactNotifications(ev.notifications)
                    json.encodeToJsonElement(safe)
                }
                is DeviceEvent.AppsChanged -> json.encodeToJsonElement(ev.apps)
                is DeviceEvent.DnsChanged -> json.encodeToJsonElement(ev.dnsServers)
                is DeviceEvent.StatusChanged -> json.encodeToJsonElement(DeviceStatus.serializer(), ev.status)
            }
            val line = json.encodeToString(
                buildJsonObject {
                    put("jsonrpc", "2.0")
                    put("method", "notifications/phone.event")
                    put("params", buildJsonObject {
                        put("kind", ev.kind)
                        put("seq", seq)
                        put("timestampMs", System.currentTimeMillis())
                        put("data", payload)
                    })
                },
            )
            onJsonLine(line)
        }

    private val cachedTools: List<ToolDefinition> by lazy {
        listOf(
            toolDef("phone.status", "Read OS, AVB, theme, tethering, and platform-integrity status (ADB=0, A11y=[])", "READ"),
            toolDef("phone.system.snapshot", "Read live system snapshot (battery, Wi-Fi, Bluetooth, brightness, OTP-redacted notifications, launchable apps, DNS)", "READ"),
            toolDef("phone.app.launch", "Launch an installed User 0 Android app on the primary display", "ACT", mapOf("package" to "string")),
            toolDef("phone.app_functions.list", "List native Android 16/17 @AppFunction tools exposed by installed apps", "READ"),
            toolDef("phone.app_functions.execute", "Invoke an Android AppFunction via AppFunctionManager", "ACT", mapOf("function_id" to "string")),
            toolDef("phone.ui.snapshot", "Read semantic UI hierarchy of a User 0 display (blocked on FLAG_SECURE & banking apps)", "READ", mapOf("display_id" to "integer")),
            toolDef("phone.ui.act", "Inject a realistic touch/text action on a non-protected User 0 display", "ACT", mapOf("display_id" to "integer", "action" to "string", "target" to "string")),
            toolDef("phone.vscreen.launch", "Launch an app on an isolated background VirtualDisplay without hijacking the main screen", "ACT", mapOf("package" to "string")),
            toolDef("phone.pkg.list", "List installed packages in User 0", "READ"),
            toolDef("phone.pkg.stop", "Force-stop a User 0 package", "ACT", mapOf("package" to "string")),
            toolDef("phone.pkg.install", "Silently install an APK via PackageInstaller (Tier 2 biometric approval required)", "PRIVILEGED", mapOf("apk_path" to "string", "package" to "string")),
            toolDef("phone.pkg.delete", "Uninstall a package via PackageInstaller (Tier 2 biometric approval required)", "PRIVILEGED", mapOf("package" to "string")),
            toolDef("phone.settings.get", "Read Android system/secure/global setting", "READ", mapOf("namespace" to "string", "key" to "string")),
            toolDef("phone.settings.set", "Write Android system/secure/global setting (cannot enable adb_enabled)", "ACT", mapOf("namespace" to "string", "key" to "string", "value" to "string")),
            toolDef("phone.wifi.set", "Enable or disable Wi-Fi radio via NETWORK_SETTINGS", "ACT", mapOf("enabled" to "boolean")),
            toolDef("phone.bt.set", "Enable or disable Bluetooth adapter via BLUETOOTH_PRIVILEGED", "ACT", mapOf("powered" to "boolean")),
            toolDef("phone.brightness.set", "Set display backlight brightness percentage (0..100)", "ACT", mapOf("percent" to "integer")),
            toolDef("phone.theme.apply", "Apply an Omarchy colors.toml palette live via FabricatedOverlay without reboot", "ACT", mapOf("name" to "string", "mode" to "string", "accent" to "string", "background" to "string", "foreground" to "string")),
            toolDef("phone.wallpaper.set", "Set phone wallpaper from Omarchy theme backgrounds/ via SET_WALLPAPER", "ACT", mapOf("image_path" to "string")),
            toolDef("phone.clipboard.get", "Read background clipboard via READ_CLIPBOARD_IN_BACKGROUND (blocks EXTRA_IS_SENSITIVE)", "READ"),
            toolDef("phone.clipboard.set", "Write clipboard content from Omarchy peer or agent", "ACT", mapOf("content" to "string")),
            toolDef("phone.tether.set", "Toggle Wi-Fi hotspot or USB tethering via TETHER_PRIVILEGED", "ACT", mapOf("enabled" to "boolean", "mode" to "string")),
            toolDef("phone.notifications.list", "List active User 0 notifications with automatic OTP/2FA redaction", "READ"),
            toolDef("phone.notifications.dismiss", "Dismiss an active User 0 notification by ID", "ACT", mapOf("id" to "string")),
            toolDef("phone.notifications.post", "Post a User 0 notification (redacted on broadcast; cannot spoof protected apps)", "ACT", mapOf("title" to "string", "text" to "string", "package" to "string")),
            toolDef("phone.contacts.search", "Search User 0 contacts by name/phone/email", "READ", mapOf("query" to "string")),
            toolDef("phone.calendar.list", "List upcoming User 0 calendar events", "READ"),
            toolDef("phone.calendar.create", "Create a User 0 calendar event", "ACT", mapOf("title" to "string", "start_iso" to "string", "end_iso" to "string")),
            toolDef("phone.alarm.set", "Set a local alarm", "ACT", mapOf("hour" to "integer", "minute" to "integer", "label" to "string")),
            toolDef("phone.media.control", "Control active media playback (play|pause|toggle|next|previous)", "ACT", mapOf("command" to "string")),
            toolDef("phone.files.list", "List files under /storage/emulated/0", "READ", mapOf("dir" to "string")),
            toolDef("phone.files.read", "Read a user file under /storage/emulated/0 (blocks /data/user/*)", "READ", mapOf("path" to "string")),
            toolDef("phone.files.write", "Write a user file under /storage/emulated/0", "ACT", mapOf("path" to "string", "content" to "string")),
            toolDef("phone.payment.stage_pay_by_square", "Validate IBAN, encode SBA PAY by square (SBA 1.1.0), and stage pre-filled payment in Example Bank awaiting user fingerprint", "ACT", mapOf("iban" to "string", "amount" to "string", "currency" to "string", "variable_symbol" to "string", "note" to "string", "beneficiary_name" to "string")),
            toolDef("phone.sms.send", "Send an SMS message (Tier 2 hardware biometric approval required)", "PRIVILEGED", mapOf("recipient" to "string", "body" to "string")),
            toolDef("phone.call.place", "Place a phone call via TelecomManager (Tier 2 hardware biometric approval required)", "PRIVILEGED", mapOf("number" to "string")),
            toolDef("phone.approval.request", "Request a single-use ECDSA challenge for a Tier 2 privileged action", "READ", mapOf("tool" to "string", "arguments" to "object", "summary" to "string")),
            toolDef("phone.audit.tail", "Return recent tamper-evident hash-chained audit log entries", "READ", mapOf("limit" to "integer")),
        )
    }

    fun listTools(): List<ToolDefinition> = cachedTools

    private fun toolDef(
        name: String,
        desc: String,
        tier: String,
        props: Map<String, String> = emptyMap(),
    ): ToolDefinition {
        val schema = buildJsonObject {
            put("type", "object")
            put("properties", buildJsonObject {
                for ((k, t) in props) {
                    put(k, buildJsonObject { put("type", t) })
                }
            })
        }
        return ToolDefinition(name, desc, tier, schema)
    }

    fun execute(
        tool: String,
        arguments: JsonObject,
        caller: String = "local",
        approval: SignedApproval? = null,
    ): ToolResult {
        val userId = arguments["user_id"]?.jsonPrimitive?.intOrNull ?: 0
        val displayId = arguments["display_id"]?.jsonPrimitive?.intOrNull ?: 0

        val windowForCheck = if (tool in setOf("phone.ui.snapshot", "phone.ui.act")) {
            runCatching { platform.getUiWindow(displayId) }.getOrNull()
        } else null

        val decision = policy.evaluate(
            tool = tool,
            targetUserId = userId,
            foregroundPackage = windowForCheck?.foregroundPackage,
            isFlagSecure = windowForCheck?.isFlagSecure ?: false,
        )

        when (decision) {
            is PolicyDecision.Deny -> {
                audit.record(caller, tool, CapabilityTier.DENY, "DENIED", decision.reason)
                return ToolResult(ok = false, content = decision.reason)
            }
            is PolicyDecision.RequireHardwareApproval -> {
                val canonical = canonicalArguments(arguments)
                if (!policy.approvalGate.verifyAndConsume(approval, tool, canonical)) {
                    audit.record(caller, tool, CapabilityTier.PRIVILEGED, "APPROVAL_REQUIRED", decision.reason)
                    return ToolResult(
                        ok = false,
                        content = "${decision.reason}. Request a challenge via phone.approval.request and confirm with hardware BiometricPrompt.",
                        requiresApproval = true,
                    )
                }
            }
            is PolicyDecision.Allow -> Unit
        }

        val tier = policy.tierFor(tool)
        return try {
            val result = dispatch(tool, arguments)
            audit.record(caller, tool, tier, if (result.ok) "OK" else "ERROR", result.content)
            result
        } catch (e: Exception) {
            val msg = e.message ?: e::class.simpleName.orEmpty()
            audit.record(caller, tool, tier, "ERROR", msg)
            ToolResult(ok = false, content = msg)
        }
    }

    private fun dispatch(tool: String, args: JsonObject): ToolResult = when (tool) {
        "phone.status" -> {
            val st = platform.getStatus()
            ToolResult(true, "Device ${st.deviceCodename} API ${st.androidApi} (adb=${st.adbEnabled}, a11y=${st.enabledAccessibilityServices.size})", json.encodeToJsonElement(DeviceStatus.serializer(), st))
        }
        "phone.system.snapshot" -> {
            val snap = getRedactedSystemSnapshot()
            ToolResult(true, "Snapshot battery=${snap.battery.percentage}% wifi=${snap.wifi.enabled} bt=${snap.bluetooth.powered} brightness=${snap.brightness.percent}%", json.encodeToJsonElement(SystemSnapshot.serializer(), snap))
        }
        "phone.app.launch" -> {
            val pkg = reqStr(args, "package")
            val msg = platform.launchApp(pkg)
            ToolResult(true, msg, buildJsonObject { put("package", pkg) })
        }
        "phone.app_functions.list" -> {
            val fns = platform.listAppFunctions()
            ToolResult(true, "${fns.size} AppFunctions available", json.encodeToJsonElement(fns))
        }
        "phone.app_functions.execute" -> {
            val id = reqStr(args, "function_id")
            val params = args["params"]?.jsonObject?.mapValues { it.value.jsonPrimitive.content } ?: emptyMap()
            val out = platform.executeAppFunction(id, params)
            ToolResult(true, out)
        }
        "phone.ui.snapshot" -> {
            val displayId = args["display_id"]?.jsonPrimitive?.intOrNull ?: 0
            val win = platform.getUiWindow(displayId)
            ToolResult(true, "Display $displayId foreground=${win.foregroundPackage} (${win.elements.size} elements)", json.encodeToJsonElement(win))
        }
        "phone.ui.act" -> {
            val displayId = args["display_id"]?.jsonPrimitive?.intOrNull ?: 0
            val action = reqStr(args, "action")
            val target = reqStr(args, "target")
            val text = args["text"]?.jsonPrimitive?.contentOrNull
            ToolResult(true, platform.injectUiAction(displayId, action, target, text))
        }
        "phone.vscreen.launch" -> {
            val pkg = reqStr(args, "package")
            if (policy.guard.isProtected(pkg)) {
                ToolResult(false, "Protected banking/credential package '$pkg' cannot run on hidden VirtualDisplay; use foreground payment staging")
            } else {
                val id = platform.launchOnVirtualDisplay(pkg)
                ToolResult(true, "Launched $pkg on background VirtualDisplay $id", buildJsonObject { put("display_id", id) })
            }
        }
        "phone.pkg.list" -> {
            val pkgs = platform.listPackages()
            ToolResult(true, "${pkgs.size} packages in User 0", json.encodeToJsonElement(pkgs))
        }
        "phone.pkg.stop" -> {
            val pkg = reqStr(args, "package")
            ToolResult(true, platform.forceStopPackage(pkg))
        }
        "phone.pkg.install" -> {
            val apk = reqStr(args, "apk_path")
            val pkg = reqStr(args, "package")
            ToolResult(true, platform.installPackage(apk, pkg))
        }
        "phone.pkg.delete" -> {
            val pkg = reqStr(args, "package")
            ToolResult(true, platform.deletePackage(pkg))
        }
        "phone.settings.get" -> {
            val ns = reqStr(args, "namespace")
            val key = reqStr(args, "key")
            val value = platform.getSetting(ns, key)
            ToolResult(true, "$ns:$key=${value ?: "<unset>"}", buildJsonObject { put("value", value ?: "") })
        }
        "phone.settings.set" -> {
            val ns = reqStr(args, "namespace")
            val key = reqStr(args, "key")
            val value = reqStr(args, "value")
            if (ns == "global" && key in setOf("adb_enabled", "development_settings_enabled") && value != "0") {
                ToolResult(false, "Hard invariant: enabling $key via agent is forbidden (platform security invariant)")
            } else {
                platform.setSetting(ns, key, value)
                ToolResult(true, "Set $ns:$key=$value")
            }
        }
        "phone.wifi.set" -> {
            val enabled = args["enabled"]?.jsonPrimitive?.booleanOrNull
                ?: throw IllegalArgumentException("Missing boolean 'enabled'")
            val next = platform.setWifiEnabled(enabled)
            ToolResult(true, "Wi-Fi enabled=${next.enabled} state=${next.state}", json.encodeToJsonElement(WifiState.serializer(), next))
        }
        "phone.bt.set" -> {
            val powered = args["powered"]?.jsonPrimitive?.booleanOrNull
                ?: args["enabled"]?.jsonPrimitive?.booleanOrNull
                ?: throw IllegalArgumentException("Missing boolean 'powered'")
            val next = platform.setBluetoothPowered(powered)
            ToolResult(true, "Bluetooth powered=${next.powered}", json.encodeToJsonElement(BluetoothState.serializer(), next))
        }
        "phone.brightness.set" -> {
            val percent = args["percent"]?.jsonPrimitive?.intOrNull
                ?: throw IllegalArgumentException("Missing int 'percent'")
            val next = platform.setBrightnessPercent(percent)
            ToolResult(true, "Brightness set to ${next.percent}% (${next.current}/${next.max})", json.encodeToJsonElement(BrightnessState.serializer(), next))
        }
        "phone.theme.apply" -> {
            val palette = ThemePalette(
                name = reqStr(args, "name"),
                mode = args["mode"]?.jsonPrimitive?.contentOrNull ?: "dark",
                accent = reqStr(args, "accent"),
                background = reqStr(args, "background"),
                foreground = reqStr(args, "foreground"),
            )
            ToolResult(true, platform.applyThemeOverlay(palette))
        }
        "phone.wallpaper.set" -> {
            val img = reqStr(args, "image_path")
            ToolResult(true, platform.setWallpaper(img))
        }
        "phone.contacts.search" -> {
            val q = args["query"]?.jsonPrimitive?.contentOrNull ?: ""
            val found = platform.searchContacts(q)
            ToolResult(true, "${found.size} contacts matched", json.encodeToJsonElement(found))
        }
        "phone.calendar.list" -> {
            val events = platform.listCalendarEvents()
            ToolResult(true, "${events.size} calendar events", json.encodeToJsonElement(events))
        }
        "phone.calendar.create" -> {
            val ev = platform.createCalendarEvent(reqStr(args, "title"), reqStr(args, "start_iso"), reqStr(args, "end_iso"))
            ToolResult(true, "Created calendar event '${ev.title}' (${ev.id})", json.encodeToJsonElement(ev))
        }
        "phone.alarm.set" -> {
            val h = args["hour"]?.jsonPrimitive?.intOrNull ?: throw IllegalArgumentException("Missing int 'hour'")
            val m = args["minute"]?.jsonPrimitive?.intOrNull ?: throw IllegalArgumentException("Missing int 'minute'")
            val label = args["label"]?.jsonPrimitive?.contentOrNull ?: ""
            ToolResult(true, platform.setAlarm(h, m, label))
        }
        "phone.media.control" -> {
            ToolResult(true, platform.controlMedia(reqStr(args, "command")))
        }
        "phone.files.list" -> {
            val dir = args["dir"]?.jsonPrimitive?.contentOrNull ?: "/storage/emulated/0/"
            val files = platform.listWorkspaceFiles(dir)
            ToolResult(true, "${files.size} files in $dir", json.encodeToJsonElement(files))
        }
        "phone.files.read" -> {
            val path = reqStr(args, "path")
            val text = platform.readWorkspaceFile(path)
            ToolResult(true, text, buildJsonObject { put("content", text) })
        }
        "phone.files.write" -> {
            val path = reqStr(args, "path")
            val content = reqStr(args, "content")
            ToolResult(true, platform.writeWorkspaceFile(path, content))
        }
        "phone.call.place" -> {
            ToolResult(true, platform.placeCall(reqStr(args, "number")))
        }
        "phone.clipboard.get" -> {
            val (content, sensitive) = platform.getClipboard()
            if (sensitive) {
                ToolResult(false, "Clipboard item is flagged EXTRA_IS_SENSITIVE (password/secret) and blocked from agent read")
            } else {
                val redacted = OtpRedactor.redact(content)
                ToolResult(true, redacted, buildJsonObject { put("content", redacted) })
            }
        }
        "phone.clipboard.set" -> {
            val content = reqStr(args, "content")
            platform.setClipboard(content)
            ToolResult(true, "Updated clipboard (${content.length} chars)")
        }
        "phone.tether.set" -> {
            val enabled = args["enabled"]?.jsonPrimitive?.booleanOrNull
                ?: throw IllegalArgumentException("Missing boolean 'enabled'")
            val mode = args["mode"]?.jsonPrimitive?.contentOrNull ?: "wifi"
            val state = platform.setTethering(enabled, mode)
            ToolResult(true, "Tethering ($mode) active=$state", buildJsonObject { put("active", state) })
        }
        "phone.notifications.list" -> {
            val items = redactNotifications(platform.listNotifications())
            ToolResult(true, "${items.size} notifications (OTP-redacted)", json.encodeToJsonElement(items))
        }
        "phone.notifications.dismiss" -> {
            val id = reqStr(args, "id")
            val dismissed = platform.dismissNotification(id)
            ToolResult(true, if (dismissed) "Dismissed notification $id" else "Notification $id not found", buildJsonObject { put("id", id); put("dismissed", dismissed) })
        }
        "phone.notifications.post" -> {
            val pkg = args["package"]?.jsonPrimitive?.contentOrNull?.takeIf { it.isNotBlank() } ?: "org.andy.agentcore"
            if (policy.guard.isProtected(pkg)) {
                ToolResult(false, "Refused to spoof notification for protected package '$pkg'")
            } else {
                val title = reqStr(args, "title")
                val text = reqStr(args, "text")
                val created = platform.postNotification(pkg, title, text)
                val safe = redactNotifications(listOf(created)).first()
                ToolResult(true, "Posted notification ${safe.id}", json.encodeToJsonElement(NotificationItem.serializer(), safe))
            }
        }
        "phone.payment.stage_pay_by_square" -> {
            val order = PayBySquare.PaymentOrder(
                iban = reqStr(args, "iban"),
                amount = reqStr(args, "amount"),
                currency = args["currency"]?.jsonPrimitive?.contentOrNull ?: "EUR",
                variableSymbol = args["variable_symbol"]?.jsonPrimitive?.contentOrNull ?: "",
                constantSymbol = args["constant_symbol"]?.jsonPrimitive?.contentOrNull ?: "",
                specificSymbol = args["specific_symbol"]?.jsonPrimitive?.contentOrNull ?: "",
                dueDate = args["due_date"]?.jsonPrimitive?.contentOrNull ?: "",
                note = args["note"]?.jsonPrimitive?.contentOrNull ?: "",
                beneficiaryName = args["beneficiary_name"]?.jsonPrimitive?.contentOrNull ?: "",
                bic = args["bic"]?.jsonPrimitive?.contentOrNull ?: "",
                invoiceId = args["invoice_id"]?.jsonPrimitive?.contentOrNull ?: "",
            )
            val targetApp = args["target_app"]?.jsonPrimitive?.contentOrNull ?: "com.example.bank"
            val encoded = PayBySquare.encode(order)
            val staged = platform.stagePayBySquare(encoded, targetApp)
            ToolResult(
                ok = true,
                content = "Staged PAY by square in $targetApp: ${staged.summary}. Confirm with physical fingerprint.",
                data = json.encodeToJsonElement(staged),
            )
        }
        "phone.sms.send" -> {
            val recipient = reqStr(args, "recipient")
            val body = reqStr(args, "body")
            ToolResult(true, platform.sendSms(recipient, body))
        }
        "phone.approval.request" -> {
            val targetTool = reqStr(args, "tool")
            val targetArgs = args["arguments"]?.jsonObject ?: JsonObject(emptyMap())
            val summary = args["summary"]?.jsonPrimitive?.contentOrNull ?: "Approve $targetTool"
            val ch = policy.approvalGate.issueChallenge(targetTool, canonicalArguments(targetArgs), summary)
            ToolResult(true, "Issued hardware approval challenge ${ch.challengeId} for $targetTool", json.encodeToJsonElement(ch))
        }
        "phone.audit.tail" -> {
            val limit = args["limit"]?.jsonPrimitive?.intOrNull ?: 25
            val tail = audit.tail(limit)
            ToolResult(true, "${tail.size} audit entries (chain_valid=${audit.verifyChain()})", json.encodeToJsonElement(tail))
        }
        else -> ToolResult(false, "Unhandled tool: $tool")
    }

    fun canonicalArguments(args: JsonObject): String {
        val sorted = args.entries
            .filter { it.key != "_approval" }
            .sortedBy { it.key }
            .associate { it.key to it.value }
        return json.encodeToString(JsonObject(sorted))
    }

    private fun reqStr(args: JsonObject, key: String): String =
        args[key]?.jsonPrimitive?.contentOrNull?.takeIf { it.isNotBlank() }
            ?: throw IllegalArgumentException("Missing required string parameter '$key'")
}
