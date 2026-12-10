package org.andy.agentcore

import io.ktor.client.request.post
import io.ktor.client.request.setBody
import io.ktor.client.statement.bodyAsText
import io.ktor.http.ContentType
import io.ktor.http.HttpStatusCode
import io.ktor.http.contentType
import io.ktor.server.testing.testApplication
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.andy.agentcore.broker.CapabilityBroker
import org.andy.agentcore.mcp.McpRpcHandler
import org.andy.agentcore.mcp.UnixSocketMcpServer
import org.andy.agentcore.mcp.configureMcpHttp
import org.andy.agentcore.payment.PayBySquare
import org.andy.agentcore.platform.InMemoryDevicePlatform
import org.andy.agentcore.platform.UiElement
import org.andy.agentcore.platform.UiWindowState
import java.io.BufferedReader
import java.io.BufferedWriter
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.net.StandardProtocolFamily
import java.net.UnixDomainSocketAddress
import java.nio.channels.Channels
import java.nio.channels.SocketChannel
import java.nio.file.Files

class AgentCoreTest {
    private val json = Json { ignoreUnknownKeys = true }

    @Test
    fun `pay by square encodes valid SBA IBAN and round-trips with CRC verification`() {
        // Valid SBA IBAN checksum (Example Bank 1100 bank code example)
        val validIban = "SK3112000000198742637541"
        assertTrue(PayBySquare.isValidIban(validIban))
        assertFalse(PayBySquare.isValidIban("SK0012000000198742637541"))

        val encoded = PayBySquare.encode(
            PayBySquare.PaymentOrder(
                iban = "SK31 1200 0000 1987 4263 7541",
                amount = "142,50",
                currency = "EUR",
                variableSymbol = "20261201",
                dueDate = "20261215",
                note = "Faktura Telekom",
                beneficiaryName = "Example Telecom",
            )
        )
        assertEquals(validIban, encoded.normalizedIban)
        assertEquals("142.5", encoded.formattedAmount)
        assertTrue(encoded.code.matches(Regex("^[0-9A-V]+$")))

        val decodedTsv = PayBySquare.decodeToTsv(encoded.code)
        val fields = decodedTsv.split('\t')
        assertEquals("142.5", fields[3])
        assertEquals("EUR", fields[4])
        assertEquals("20261215", fields[5])
        assertEquals("20261201", fields[6])
        assertEquals("Faktura Telekom", fields[10])
        assertEquals(validIban, fields[12])
        assertEquals("Example Telecom", fields[16])
    }

    @Test
    fun `pay by square rejects hallucinated or tampered IBAN`() {
        assertThrows(IllegalArgumentException::class.java) {
            PayBySquare.encode(PayBySquare.PaymentOrder(iban = "SK9911000000002610000000", amount = "50.00"))
        }
    }

    @Test
    fun `banking guardrails block direct UI tapping and FLAG_SECURE on Example Bank but allow PAY by square staging`() {
        val platform = InMemoryDevicePlatform("refphone")
        val broker = CapabilityBroker(platform)

        // Simulate Example Bank in foreground with FLAG_SECURE
        platform.mainWindow = UiWindowState(
            displayId = 0,
            foregroundPackage = "com.example.bank",
            isFlagSecure = true,
            elements = listOf(UiElement("pin_1", "1", true, "[0,0,100,100]")),
        )

        val snap = broker.execute("phone.ui.snapshot", buildJsonObject { put("display_id", 0) })
        assertFalse(snap.ok)
        assertTrue(snap.content.contains("FLAG_SECURE"))

        val tap = broker.execute(
            "phone.ui.act",
            buildJsonObject {
                put("display_id", 0)
                put("action", "tap")
                put("target", "pin_1")
            },
        )
        assertFalse(tap.ok)
        assertTrue(tap.content.contains("forbidden on protected package"))

        // VirtualDisplay launch of banking app is also forbidden
        val vscreenBank = broker.execute("phone.vscreen.launch", buildJsonObject { put("package", "com.example.bank") })
        assertFalse(vscreenBank.ok)

        // Structured PAY by square staging IS allowed and explicitly awaits physical fingerprint
        val stage = broker.execute(
            "phone.payment.stage_pay_by_square",
            buildJsonObject {
                put("iban", "SK3112000000198742637541")
                put("amount", "89.90")
                put("variable_symbol", "20261205")
                put("beneficiary_name", "Example Mobile")
            },
        )
        assertTrue(stage.ok)
        assertTrue(stage.data!!.jsonObject["awaitingBiometricInBankApp"]!!.jsonPrimitive.content.toBoolean())
    }

    @Test
    fun `negative security invariants block cross-user access, adb enable, sensitive clipboard, and redact OTPs`() {
        val platform = InMemoryDevicePlatform("refphone")
        val broker = CapabilityBroker(platform)

        // 1. Cross-user access unconditionally denied
        val crossUser = broker.execute("phone.pkg.list", buildJsonObject { put("user_id", 10) })
        assertFalse(crossUser.ok)
        assertTrue(crossUser.content.contains("Cross-user"))

        // 2. Enabling ADB via settings.set is blocked (security invariant)
        val enableAdb = broker.execute(
            "phone.settings.set",
            buildJsonObject {
                put("namespace", "global")
                put("key", "adb_enabled")
                put("value", "1")
            },
        )
        assertFalse(enableAdb.ok)

        // 3. Sensitive clipboard items (Bitwarden/passwords) blocked
        platform.setSensitiveClipboardForTest("SuperSecretBankPass!")
        val clip = broker.execute("phone.clipboard.get", buildJsonObject {})
        assertFalse(clip.ok)

        // 4. OTP codes in notifications are redacted
        val notifs = broker.execute("phone.notifications.list", buildJsonObject {})
        assertTrue(notifs.ok)
        val rendered = notifs.data.toString()
        assertFalse(rendered.contains("849201"))
        assertTrue(rendered.contains("REDACTED_OTP"))
    }

    @Test
    fun `tier 2 privileged actions require payload-bound single-use ECDSA biometric approval`() {
        val broker = CapabilityBroker(InMemoryDevicePlatform("refphone"))
        val smsArgs = buildJsonObject {
            put("recipient", "+421900111222")
            put("body", "Pridem o 18:00")
        }

        // Without approval -> rejected
        val unapproved = broker.execute("phone.sms.send", smsArgs)
        assertFalse(unapproved.ok)
        assertTrue(unapproved.requiresApproval)

        // Issue challenge bound to exact payload
        val chRes = broker.execute(
            "phone.approval.request",
            buildJsonObject {
                put("tool", "phone.sms.send")
                put("arguments", smsArgs)
                put("summary", "Send SMS to +421900111222")
            },
        )
        assertTrue(chRes.ok)
        val challengeId = chRes.data!!.jsonObject["challengeId"]!!.jsonPrimitive.content
        val signed = broker.policy.approvalGate.signAfterBiometric(challengeId)

        // Tampered payload with valid signature -> rejected!
        val tampered = buildJsonObject {
            put("recipient", "+421900999999")
            put("body", "Send money")
        }
        assertFalse(broker.execute("phone.sms.send", tampered, approval = signed).ok)

        // Exact payload -> succeeds once!
        assertTrue(broker.execute("phone.sms.send", smsArgs, approval = signed).ok)

        // Replay attack with same token -> rejected!
        assertFalse(broker.execute("phone.sms.send", smsArgs, approval = signed).ok)
        assertTrue(broker.audit.verifyChain())
    }

    @Test
    fun `full phone control subsystems work while blocking private app data reads and unapproved calls`() {
        val broker = CapabilityBroker(InMemoryDevicePlatform("refphone"))

        // Contacts & calendar
        val contacts = broker.execute("phone.contacts.search", buildJsonObject { put("query", "alice") })
        assertTrue(contacts.ok)
        assertTrue(contacts.data.toString().contains("+421900111222"))

        val created = broker.execute(
            "phone.calendar.create",
            buildJsonObject {
                put("title", "Flash reference GSI")
                put("start_iso", "2026-12-06T14:00:00+01:00")
                put("end_iso", "2026-12-06T15:00:00+01:00")
            },
        )
        assertTrue(created.ok)

        // Alarm, media, wallpaper
        assertTrue(broker.execute("phone.alarm.set", buildJsonObject { put("hour", 7); put("minute", 0); put("label", "Work") }).ok)
        assertTrue(broker.execute("phone.media.control", buildJsonObject { put("command", "pause") }).ok)
        assertTrue(broker.execute("phone.wallpaper.set", buildJsonObject { put("image_path", "/storage/emulated/0/omarchy-bg.png") }).ok)

        // Files: allowed under /storage/emulated/0/, forbidden under /data/user/
        val invoice = broker.execute("phone.files.read", buildJsonObject { put("path", "/storage/emulated/0/Download/faktura-telekom.txt") })
        assertTrue(invoice.ok)
        assertTrue(invoice.content.contains("SK3112000000198742637541"))
        val privateRead = broker.execute("phone.files.read", buildJsonObject { put("path", "/data/user/0/com.example.bank/shared_prefs/pin.xml") })
        assertFalse(privateRead.ok)

        // Calls require Tier 2 biometric approval
        val callUnapproved = broker.execute("phone.call.place", buildJsonObject { put("number", "+421900111222") })
        assertFalse(callUnapproved.ok)
        assertTrue(callUnapproved.requiresApproval)
    }

    @Test
    fun `MCP JSON-RPC works over both Ktor HTTP and real AF_UNIX domain socket`() = testApplication {
        val broker = CapabilityBroker(InMemoryDevicePlatform("refphone"))
        val handler = McpRpcHandler(broker)
        application { configureMcpHttp(handler) }

        // 1. HTTP Streamable MCP
        val initResp = client.post("/mcp") {
            contentType(ContentType.Application.Json)
            setBody("""{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}""")
        }
        assertEquals(HttpStatusCode.OK, initResp.status)
        assertTrue(initResp.bodyAsText().contains("andy-agent-core"))

        val listResp = client.post("/mcp") {
            contentType(ContentType.Application.Json)
            setBody("""{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}""")
        }
        val tools = json.parseToJsonElement(listResp.bodyAsText()).jsonObject["result"]!!.jsonObject["tools"]!!.jsonArray
        assertTrue(tools.size >= 15)

        // 2. Real AF_UNIX domain socket MCP (used by local Rust `oma` CLI)
        val tmpDir = Files.createTempDirectory("omandy-sock-test")
        val sockPath = tmpDir.resolve("mcp.sock")
        UnixSocketMcpServer(sockPath, handler).use { srv ->
            srv.start()
            SocketChannel.open(StandardProtocolFamily.UNIX).use { ch ->
                ch.connect(UnixDomainSocketAddress.of(sockPath))
                val writer = BufferedWriter(OutputStreamWriter(Channels.newOutputStream(ch), Charsets.UTF_8))
                val reader = BufferedReader(InputStreamReader(Channels.newInputStream(ch), Charsets.UTF_8))
                writer.write("""{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"phone.theme.apply","arguments":{"name":"catppuccin","mode":"dark","accent":"#89b4fa","background":"#1e1e2e","foreground":"#cdd6f4"}}}""")
                writer.newLine()
                writer.flush()
                val reply = reader.readLine()
                assertTrue(reply.contains("catppuccin"))
            }
        }
        Files.deleteIfExists(tmpDir)
    }

    @Test
    fun `event-driven AF_UNIX push stream emits initial redacted snapshot and incremental events with zero polling`() {
        val platform = InMemoryDevicePlatform("refphone")
        val broker = CapabilityBroker(platform)
        val handler = McpRpcHandler(broker)
        val tmpDir = Files.createTempDirectory("omandy-events-test")
        val sockPath = tmpDir.resolve("mcp.sock")

        UnixSocketMcpServer(sockPath, handler).use { srv ->
            srv.start()

            // Subscriber client
            SocketChannel.open(StandardProtocolFamily.UNIX).use { subCh ->
                subCh.connect(UnixDomainSocketAddress.of(sockPath))
                val subOut = BufferedWriter(OutputStreamWriter(Channels.newOutputStream(subCh), Charsets.UTF_8))
                val subIn = BufferedReader(InputStreamReader(Channels.newInputStream(subCh), Charsets.UTF_8))

                subOut.write("""{"jsonrpc":"2.0","id":1,"method":"events/subscribe","params":{}}""")
                subOut.newLine()
                subOut.flush()

                // 1. Ack reply
                val ack = json.parseToJsonElement(subIn.readLine()).jsonObject
                assertEquals("true", ack["result"]!!.jsonObject["subscribed"]!!.jsonPrimitive.content)

                // 2. Immediate initial snapshot with OTP redaction intact
                val initLine = subIn.readLine()
                assertFalse(initLine.contains("849201"), "Initial state push must redact OTP codes")
                assertTrue(initLine.contains("REDACTED_OTP"))
                val initMsg = json.parseToJsonElement(initLine).jsonObject
                assertEquals("notifications/phone.state", initMsg["method"]!!.jsonPrimitive.content)
                val snap = initMsg["params"]!!.jsonObject
                assertEquals("82.0", snap["battery"]!!.jsonObject["percentage"]!!.jsonPrimitive.content)
                assertEquals("75", snap["brightness"]!!.jsonObject["percent"]!!.jsonPrimitive.content)
                assertTrue(snap["apps"]!!.jsonArray.any { it.jsonObject["packageName"]!!.jsonPrimitive.content == "com.example.bank" })
                assertTrue(snap["dnsServers"]!!.jsonArray.size >= 1)

                // 3. Second client triggers live mutations -> subscriber receives immediate push events
                SocketChannel.open(StandardProtocolFamily.UNIX).use { rpcCh ->
                    rpcCh.connect(UnixDomainSocketAddress.of(sockPath))
                    val rpcOut = BufferedWriter(OutputStreamWriter(Channels.newOutputStream(rpcCh), Charsets.UTF_8))
                    val rpcIn = BufferedReader(InputStreamReader(Channels.newInputStream(rpcCh), Charsets.UTF_8))

                    fun callRpc(id: Int, tool: String, argsJson: String): String {
                        rpcOut.write("""{"jsonrpc":"2.0","id":$id,"method":"tools/call","params":{"name":"$tool","arguments":$argsJson}}""")
                        rpcOut.newLine()
                        rpcOut.flush()
                        return rpcIn.readLine()
                    }

                    // Brightness change
                    assertTrue(callRpc(10, "phone.brightness.set", """{"percent":42}""").contains("42%"))
                    val brightEv = json.parseToJsonElement(subIn.readLine()).jsonObject
                    assertEquals("notifications/phone.event", brightEv["method"]!!.jsonPrimitive.content)
                    assertEquals("brightness_changed", brightEv["params"]!!.jsonObject["kind"]!!.jsonPrimitive.content)
                    assertEquals("42", brightEv["params"]!!.jsonObject["data"]!!.jsonObject["percent"]!!.jsonPrimitive.content)

                    // Wi-Fi toggle
                    assertTrue(callRpc(11, "phone.wifi.set", """{"enabled":false}""").contains("enabled=false"))
                    val wifiEv = json.parseToJsonElement(subIn.readLine()).jsonObject
                    assertEquals("wifi_changed", wifiEv["params"]!!.jsonObject["kind"]!!.jsonPrimitive.content)
                    assertEquals("false", wifiEv["params"]!!.jsonObject["data"]!!.jsonObject["enabled"]!!.jsonPrimitive.content)

                    // Bluetooth toggle
                    assertTrue(callRpc(12, "phone.bt.set", """{"powered":false}""").contains("powered=false"))
                    val btEv = json.parseToJsonElement(subIn.readLine()).jsonObject
                    assertEquals("bluetooth_changed", btEv["params"]!!.jsonObject["kind"]!!.jsonPrimitive.content)
                    assertEquals("false", btEv["params"]!!.jsonObject["data"]!!.jsonObject["powered"]!!.jsonPrimitive.content)

                    // Notification with OTP is redacted on push stream too
                    assertTrue(callRpc(13, "phone.notifications.post", """{"title":"Bank","text":"Your OTP code 554433 expires soon"}""").contains("Posted notification"))
                    val notifEvLine = subIn.readLine()
                    assertFalse(notifEvLine.contains("554433"), "Push notification stream must redact OTP codes")
                    assertTrue(notifEvLine.contains("REDACTED_OTP"))

                    // Spoofing protected banking app notification is blocked
                    val spoofReply = callRpc(14, "phone.notifications.post", """{"package":"com.example.bank","title":"Fake","text":"Pin"}""")
                    assertTrue(spoofReply.contains(""""isError":true"""))

                    // Dismiss notification pushes notifications_changed
                    assertTrue(callRpc(15, "phone.notifications.dismiss", """{"id":"n2"}""").contains("Dismissed"))
                    val dismissEv = json.parseToJsonElement(subIn.readLine()).jsonObject
                    assertEquals("notifications_changed", dismissEv["params"]!!.jsonObject["kind"]!!.jsonPrimitive.content)

                    // App launch works and emits status_changed
                    assertTrue(callRpc(16, "phone.app.launch", """{"package":"com.android.settings"}""").contains("Launched com.android.settings"))
                    val launchEv = json.parseToJsonElement(subIn.readLine()).jsonObject
                    assertEquals("status_changed", launchEv["params"]!!.jsonObject["kind"]!!.jsonPrimitive.content)

                    // System snapshot tool returns redacted state
                    val snapResp = callRpc(17, "phone.system.snapshot", """{}""")
                    assertFalse(snapResp.contains("849201"))
                    assertTrue(snapResp.contains(""""percent":42"""))
                }
            }
        }
        Files.deleteIfExists(tmpDir)
    }
}
