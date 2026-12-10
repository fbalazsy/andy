package org.andy.agentcore

import org.andy.agentcore.broker.CapabilityBroker
import org.andy.agentcore.mcp.McpRpcHandler
import org.andy.agentcore.mcp.UnixSocketMcpServer
import org.andy.agentcore.mcp.startHttpMcpServer
import org.andy.agentcore.platform.InMemoryDevicePlatform
import java.nio.file.Path
import java.util.concurrent.CountDownLatch

fun main(args: Array<String>) {
    var socketPath: String? = null
    var httpHost = "127.0.0.1"
    var httpPort = 0
    var codename = "omandy-kvm"

    var i = 0
    while (i < args.size) {
        when (args[i]) {
            "--unix-socket" -> socketPath = args[++i]
            "--http-host" -> httpHost = args[++i]
            "--http-port" -> httpPort = args[++i].toInt()
            "--codename" -> codename = args[++i]
        }
        i++
    }

    val broker = CapabilityBroker(InMemoryDevicePlatform(codename))
    val handler = McpRpcHandler(broker)

    val unixServer = socketPath?.let { path ->
        UnixSocketMcpServer(Path.of(path), handler).also {
            it.start()
            println("agent-core unix MCP listening at $path")
        }
    }
    val httpServer = if (httpPort > 0) {
        startHttpMcpServer(httpHost, httpPort, handler).also {
            println("agent-core HTTP MCP listening at http://$httpHost:$httpPort/mcp")
        }
    } else null

    if (unixServer == null && httpServer == null) {
        println("Usage: agent-core [--unix-socket /path/to/mcp.sock] [--http-host 127.0.0.1 --http-port 8443]")
        return
    }

    val latch = CountDownLatch(1)
    Runtime.getRuntime().addShutdownHook(Thread {
        unixServer?.close()
        httpServer?.stop(200, 500)
        latch.countDown()
    })
    latch.await()
}
