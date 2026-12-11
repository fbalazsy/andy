package org.andy.bridge

import org.andy.bridge.broker.CapabilityBroker
import org.andy.bridge.mcp.McpRpcHandler
import org.andy.bridge.mcp.UnixSocketMcpServer
import org.andy.bridge.mcp.startHttpMcpServer
import org.andy.bridge.platform.InMemoryDevicePlatform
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
            println("android-bridge unix MCP listening at $path")
        }
    }
    val httpServer = if (httpPort > 0) {
        startHttpMcpServer(httpHost, httpPort, handler).also {
            println("android-bridge HTTP MCP listening at http://$httpHost:$httpPort/mcp")
        }
    } else null

    if (unixServer == null && httpServer == null) {
        println("Usage: android-bridge [--unix-socket /path/to/mcp.sock] [--http-host 127.0.0.1 --http-port 8443]")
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
