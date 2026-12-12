// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.util.Log
import java.io.IOException
import org.andy.framework.varlink.VarlinkReader
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

/**
 * Blocking Varlink client for org.andy.Supervisor (spec/interfaces/org.andy.Supervisor.yaml).
 *
 * One connection per call with bounded transient retry so early-boot races
 * before the supervisor finishes session bring-up do not drop DNS or screen
 * state updates.
 */
class SupervisorClient(
    private val path: String = SOCKET,
    private val timeoutMillis: Int = 5_000,
) {
    fun setScreen(screenOn: Boolean): Boolean =
        call("SetScreen", JSONObject().put("screenOn", screenOn))

    fun setDns(servers: List<String>, search: List<String>): Boolean {
        val cleanServers = servers.map { it.trim() }.filter { it.isNotEmpty() }
        val cleanSearch = search.map { it.trim() }.filter { it.isNotEmpty() }
        if (cleanServers.isEmpty()) return true
        return call("SetDns", JSONObject().put("servers", JSONArray(cleanServers)).put("search", JSONArray(cleanSearch)))
    }

    private fun call(member: String, parameters: JSONObject): Boolean {
        val method = "$INTERFACE.$member"
        var lastError: String? = null
        for (attempt in 0 until MAX_ATTEMPTS) {
            try {
                LocalSocket(LocalSocket.SOCKET_STREAM).use { s ->
                    s.connect(LocalSocketAddress(path, LocalSocketAddress.Namespace.FILESYSTEM))
                    s.soTimeout = timeoutMillis
                    VarlinkReader.write(s.outputStream, JSONObject().put("method", method).put("parameters", parameters))
                    val reply = VarlinkReader(s.inputStream).read() ?: throw IOException("connection closed")
                    return if (reply.has("error")) {
                        Log.w(TAG, "$method: ${reply.getString("error")} ${reply.optJSONObject("parameters") ?: ""}")
                        false
                    } else {
                        true
                    }
                }
            } catch (e: IOException) {
                lastError = e.message
                if (attempt + 1 < MAX_ATTEMPTS) {
                    runCatching { Thread.sleep(RETRY_BACKOFF_MS[attempt]) }
                }
            } catch (e: JSONException) {
                Log.w(TAG, "$method: malformed reply: ${e.message}")
                return false
            }
        }
        Log.w(TAG, "$method: $lastError")
        return false
    }

    companion object {
        private const val TAG = "AndyFramework"
        private const val MAX_ATTEMPTS = 3
        private val RETRY_BACKOFF_MS = longArrayOf(150L, 400L)
        const val INTERFACE = "org.andy.Supervisor"
        const val SOCKET = "/data/andy/run/org.andy.Supervisor"
    }
}
