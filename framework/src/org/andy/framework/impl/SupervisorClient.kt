// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.util.Log
import java.io.IOException
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

/**
 * Blocking Varlink client for org.andy.Supervisor (spec/interfaces/org.andy.Supervisor.yaml).
 *
 * One connection per call: the calls are rare state notifications and the
 * supervisor may restart independently of the framework. Failures are logged
 * and reported as false; the caller decides whether to retry on the next change.
 */
class SupervisorClient(
    private val path: String = SOCKET,
    private val timeoutMillis: Int = 2_000,
) {
    fun setScreen(screenOn: Boolean): Boolean =
        call("SetScreen", JSONObject().put("screenOn", screenOn))

    fun setDns(servers: List<String>, search: List<String>): Boolean =
        call("SetDns", JSONObject().put("servers", JSONArray(servers)).put("search", JSONArray(search)))

    private fun call(member: String, parameters: JSONObject): Boolean {
        val method = "$INTERFACE.$member"
        return try {
            LocalSocket(LocalSocket.SOCKET_STREAM).use { s ->
                s.connect(LocalSocketAddress(path, LocalSocketAddress.Namespace.FILESYSTEM))
                s.soTimeout = timeoutMillis
                VarlinkWire.write(s.outputStream, JSONObject().put("method", method).put("parameters", parameters))
                val reply = VarlinkWire.read(s.inputStream) ?: throw IOException("connection closed")
                if (reply.has("error")) {
                    Log.w(TAG, "$method: ${reply.getString("error")} ${reply.optJSONObject("parameters") ?: ""}")
                    false
                } else {
                    true
                }
            }
        } catch (e: IOException) {
            Log.w(TAG, "$method: ${e.message}")
            false
        } catch (e: JSONException) {
            Log.w(TAG, "$method: malformed reply: ${e.message}")
            false
        }
    }

    companion object {
        private const val TAG = "AndyFramework"
        const val INTERFACE = "org.andy.Supervisor"
        const val SOCKET = "/data/andy/run/org.andy.Supervisor"
    }
}
