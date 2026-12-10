package org.andy.agentcore.mcp

import io.ktor.http.ContentType
import io.ktor.http.HttpStatusCode
import io.ktor.server.application.Application
import io.ktor.server.cio.CIO
import io.ktor.server.engine.EmbeddedServer
import io.ktor.server.engine.embeddedServer
import io.ktor.server.request.receiveText
import io.ktor.server.response.respondText
import io.ktor.server.routing.get
import io.ktor.server.routing.post
import io.ktor.server.routing.routing
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonArray
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.contentOrNull
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import org.andy.agentcore.broker.CapabilityBroker
import org.andy.agentcore.policy.SignedApproval
import java.io.BufferedReader
import java.io.BufferedWriter
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.net.StandardProtocolFamily
import java.net.UnixDomainSocketAddress
import java.nio.channels.Channels
import java.nio.channels.ServerSocketChannel
import java.nio.channels.SocketChannel
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicInteger
import kotlin.concurrent.thread

/**
 * MCP (Model Context Protocol, 2025-03-26) JSON-RPC 2.0 server backed by CapabilityBroker.
 * Exposes identical JSON-RPC semantics over:
 *   1. AF_UNIX domain socket (for local `oma` CLI and on-phone ACP harnesses)
 *   2. Streamable HTTP via Ktor CIO (for paired Omarchy peers over Tailscale mTLS)
 */
class McpRpcHandler(private val broker: CapabilityBroker) {
    private val json = Json {
        ignoreUnknownKeys = true
        encodeDefaults = true
    }

    fun encodeInitialStateNotification(): String = broker.encodeInitialStateNotification()

    fun subscribeEvents(onJsonLine: (String) -> Unit): AutoCloseable = broker.subscribeEvents(onJsonLine)

    fun handleLine(
        rawJson: String,
        caller: String = "local",
        onSubscribe: ((replyLine: String) -> Unit)? = null,
    ): String? {
        val req = runCatching { json.parseToJsonElement(rawJson).jsonObject }.getOrElse {
            return errorResponse(JsonNull, -32700, "Parse error: ${it.message}")
        }
        val id = req["id"]
        val method = req["method"]?.jsonPrimitive?.contentOrNull
            ?: return errorResponse(id ?: JsonNull, -32600, "Missing method")
        val params = req["params"]?.jsonObject ?: JsonObject(emptyMap())

        // Notifications carry no `id` and expect no response.
        if (id == null && method.startsWith("notifications/")) return null

        return when (method) {
            "initialize" -> okResponse(
                id ?: JsonNull,
                buildJsonObject {
                    put("protocolVersion", "2025-03-26")
                    put("capabilities", buildJsonObject {
                        put("tools", buildJsonObject { put("listChanged", false) })
                        put("events", buildJsonObject { put("subscribe", true) })
                    })
                    put("serverInfo", buildJsonObject {
                        put("name", "andy-agent-core")
                        put("version", "0.2.0")
                    })
                },
            )
            "ping" -> okResponse(id ?: JsonNull, buildJsonObject {})
            "events/subscribe" -> {
                if (onSubscribe == null) {
                    errorResponse(id ?: JsonNull, -32000, "events/subscribe requires a streaming AF_UNIX connection")
                } else {
                    val reply = okResponse(
                        id ?: JsonNull,
                        buildJsonObject {
                            put("subscribed", true)
                            put("protocol", "andy-events-v1")
                        },
                    )
                    onSubscribe(reply)
                    null
                }
            }
            "tools/list" -> okResponse(
                id ?: JsonNull,
                buildJsonObject {
                    put("tools", buildJsonArray {
                        for (t in broker.listTools()) {
                            add(buildJsonObject {
                                put("name", t.name)
                                put("description", "[Tier ${t.tier}] ${t.description}")
                                put("inputSchema", t.inputSchema)
                            })
                        }
                    })
                },
            )
            "tools/call" -> {
                val toolName = params["name"]?.jsonPrimitive?.contentOrNull
                    ?: return errorResponse(id ?: JsonNull, -32602, "Missing params.name")
                val args = params["arguments"]?.jsonObject ?: JsonObject(emptyMap())
                val approval = args["_approval"]?.jsonObject?.let { obj ->
                    val cid = obj["challengeId"]?.jsonPrimitive?.contentOrNull
                    val sig = obj["signatureBase64"]?.jsonPrimitive?.contentOrNull
                    if (cid != null && sig != null) SignedApproval(cid, sig) else null
                }
                val res = broker.execute(toolName, args, caller = caller, approval = approval)
                okResponse(
                    id ?: JsonNull,
                    buildJsonObject {
                        put("isError", !res.ok)
                        put("requiresApproval", res.requiresApproval)
                        put("content", buildJsonArray {
                            add(buildJsonObject {
                                put("type", "text")
                                put("text", res.content)
                            })
                        })
                        if (res.data != null) {
                            put("structuredContent", res.data)
                        }
                    },
                )
            }
            else -> errorResponse(id ?: JsonNull, -32601, "Method not found: $method")
        }
    }

    private fun okResponse(id: JsonElement, result: JsonElement): String =
        json.encodeToString(
            buildJsonObject {
                put("jsonrpc", "2.0")
                put("id", id)
                put("result", result)
            },
        )

    private fun errorResponse(id: JsonElement, code: Int, message: String): String =
        json.encodeToString(
            buildJsonObject {
                put("jsonrpc", "2.0")
                put("id", id)
                put("error", buildJsonObject {
                    put("code", code)
                    put("message", message)
                })
            },
        )
}

/** Line-delimited JSON-RPC 2.0 server over an AF_UNIX domain socket. */
class UnixSocketMcpServer(
    private val socketPath: Path,
    private val handler: McpRpcHandler,
) : AutoCloseable {
    @Volatile
    private var running = false
    private var channel: ServerSocketChannel? = null
    private var acceptThread: Thread? = null
    private val activeClients = ConcurrentHashMap.newKeySet<SocketChannel>()
    private val clientSeq = AtomicInteger(0)
    private var clientExecutor: ExecutorService? = null

    fun start() {
        Files.deleteIfExists(socketPath)
        socketPath.parent?.let { Files.createDirectories(it) }
        val srv = ServerSocketChannel.open(StandardProtocolFamily.UNIX)
        srv.bind(UnixDomainSocketAddress.of(socketPath))
        channel = srv
        clientExecutor = Executors.newCachedThreadPool { r ->
            Thread(r, "omandy-unix-client-${clientSeq.incrementAndGet()}").apply { isDaemon = true }
        }
        running = true
        acceptThread = thread(name = "omandy-unix-mcp", isDaemon = true) {
            while (running) {
                val client = runCatching { srv.accept() }.getOrNull() ?: break
                activeClients.add(client)
                val pool = clientExecutor
                if (pool == null || pool.isShutdown) {
                    activeClients.remove(client)
                    runCatching { client.close() }
                    break
                }
                pool.execute {
                    var subscription: AutoCloseable? = null
                    try {
                        client.use { ch ->
                            val reader = BufferedReader(InputStreamReader(Channels.newInputStream(ch), Charsets.UTF_8))
                            val writer = BufferedWriter(OutputStreamWriter(Channels.newOutputStream(ch), Charsets.UTF_8))
                            val writerLock = Any()

                            fun writeLineLocked(line: String): Boolean = synchronized(writerLock) {
                                runCatching {
                                    writer.write(line)
                                    writer.newLine()
                                    writer.flush()
                                    true
                                }.getOrDefault(false)
                            }

                            try {
                                while (running) {
                                    val line = reader.readLine() ?: break
                                    if (line.isBlank()) continue
                                    val reply = handler.handleLine(
                                        rawJson = line,
                                        caller = "unix-socket",
                                        onSubscribe = { ackLine ->
                                            synchronized(writerLock) {
                                                subscription?.close()
                                                subscription = handler.subscribeEvents { eventLine ->
                                                    if (!writeLineLocked(eventLine)) {
                                                        runCatching { ch.close() }
                                                    }
                                                }
                                                writer.write(ackLine)
                                                writer.newLine()
                                                writer.write(handler.encodeInitialStateNotification())
                                                writer.newLine()
                                                writer.flush()
                                            }
                                        },
                                    )
                                    if (reply != null && !writeLineLocked(reply)) {
                                        break
                                    }
                                }
                            } finally {
                                runCatching { subscription?.close() }
                            }
                        }
                    } finally {
                        activeClients.remove(client)
                    }
                }
            }
        }
    }

    override fun close() {
        running = false
        runCatching { channel?.close() }
        for (ch in activeClients) {
            runCatching { ch.close() }
        }
        activeClients.clear()
        runCatching { clientExecutor?.shutdownNow() }
        clientExecutor = null
        runCatching { Files.deleteIfExists(socketPath) }
    }
}

fun Application.configureMcpHttp(handler: McpRpcHandler) {
    routing {
        get("/health") {
            call.respondText("""{"status":"ok","server":"andy-agent-core"}""", ContentType.Application.Json)
        }
        post("/mcp") {
            val body = call.receiveText()
            val caller = call.request.headers["X-Omandy-Peer"] ?: "http-peer"
            val reply = handler.handleLine(body, caller = caller)
            if (reply == null) {
                call.respondText("", status = HttpStatusCode.Accepted)
            } else {
                call.respondText(reply, ContentType.Application.Json, HttpStatusCode.OK)
            }
        }
    }
}

fun startHttpMcpServer(host: String, port: Int, handler: McpRpcHandler): EmbeddedServer<*, *> =
    embeddedServer(CIO, host = host, port = port) {
        configureMcpHttp(handler)
    }.start(wait = false)
