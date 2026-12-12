// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.net.LocalSocket
import android.os.SystemClock
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import android.system.StructTimeval
import android.util.Log
import java.io.ByteArrayOutputStream
import org.andy.framework.service.Camera2StreamBridge
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.MediaCodecBridge
import org.andy.framework.service.VirtualWindowManager
import org.json.JSONObject

/**
 * Peeks incoming connections on the framework AF_UNIX socket for binary stream upgrades
 * (`app/stream` and `camera/stream`, newline-delimited JSON handshake) without consuming
 * bytes from normal NUL-delimited Varlink connections.
 */
object UpgradeSessions {
    private const val MAX_PEEK_BYTES = 8192
    private const val MAX_HEADER_BYTES = 65536
    private const val PEEK_TIMEOUT_MS = 2_000L

    fun handle(svc: AndyFrameworkService, client: LocalSocket): Boolean {
        val cred = runCatching { client.peerCredentials }.getOrNull()
        val uid = cred?.uid ?: -1
        val pid = cred?.pid ?: -1
        if (!svc.peerAllowed(uid)) {
            Log.w(AndyFrameworkService.TAG, "Refused connection from uid=$uid pid=$pid")
            runCatching { client.close() }
            return true
        }

        val fd = runCatching { client.fileDescriptor }.getOrNull() ?: return false
        val peekBuf = ByteArray(MAX_PEEK_BYTES)
        var peekLen = 0
        var nlIdx = -1
        runCatching {
            Os.setsockoptTimeval(fd, OsConstants.SOL_SOCKET, OsConstants.SO_RCVTIMEO, StructTimeval.fromMillis(PEEK_TIMEOUT_MS))
        }
        try {
            val deadlineMs = SystemClock.elapsedRealtime() + PEEK_TIMEOUT_MS
            var prevPeekLen = -1
            val pfd = StructPollfd().apply {
                this.fd = fd
                this.events = OsConstants.POLLIN.toShort()
            }
            val pfds = arrayOf(pfd)
            while (true) {
                val remMs = (deadlineMs - SystemClock.elapsedRealtime()).toInt()
                if (remMs <= 0) return false
                val prc = runCatching { Os.poll(pfds, remMs) }.getOrDefault(-1)
                if (prc <= 0) return false
                peekLen = runCatching {
                    Os.recvfrom(fd, peekBuf, 0, peekBuf.size, OsConstants.MSG_PEEK, null)
                }.getOrDefault(-1)
                if (peekLen <= 0) return false

                var nulIdx = -1
                nlIdx = -1
                for (i in 0 until peekLen) {
                    val b = peekBuf[i].toInt()
                    if (b == 0) {
                        nulIdx = i
                        break
                    }
                    if (b == '\n'.code) {
                        nlIdx = i
                        break
                    }
                }
                if (nulIdx >= 0) return false
                if (nlIdx >= 0) break
                // Normal Varlink messages do not carry a newline; stop early if this cannot be a stream upgrade.
                if (peekLen >= 64) {
                    val head = String(peekBuf, 0, peekLen, Charsets.UTF_8)
                    if (!head.contains("app/stream") && !head.contains("camera/stream") && !head.contains("media/decode") && !head.contains("jsonrpc")) {
                        return false
                    }
                }
                if (peekLen == prevPeekLen || peekLen >= peekBuf.size) return false
                prevPeekLen = peekLen
            }
        } finally {
            runCatching {
                Os.setsockoptTimeval(fd, OsConstants.SOL_SOCKET, OsConstants.SO_RCVTIMEO, StructTimeval.fromMillis(0L))
            }
        }
        if (nlIdx < 0) return false

        val line = String(peekBuf, 0, nlIdx, Charsets.UTF_8).trim()
        val firstJson = runCatching { JSONObject(line) }.getOrNull() ?: return false
        val method = firstJson.optString("method")
        if (method != "app/stream" && method != "camera/stream" && method != "media/decode") return false

        client.use { sock ->
            val rawIn = sock.inputStream
            val rawOut = sock.outputStream
            val consumed = ByteArrayOutputStream(nlIdx + 1)
            while (consumed.size() < MAX_HEADER_BYTES) {
                val b = rawIn.read()
                if (b < 0) return true
                if (b == '\n'.code) break
                consumed.write(b)
            }
            val req = runCatching { JSONObject(consumed.toString(Charsets.UTF_8.name()).trim()) }.getOrNull()
                ?: firstJson
            val params = req.optJSONObject("params") ?: JSONObject()
            svc.audit.append("uid=$uid pid=$pid", method, "accepted")

            when (method) {
                "app/stream" -> VirtualWindowManager.streamSession(
                    context = svc,
                    launchOnDisplay = svc::launchActivity,
                    params = params,
                    sock = sock,
                    rawIn = rawIn,
                    rawOut = rawOut,
                )
                "camera/stream" -> Camera2StreamBridge.streamSession(
                    context = svc,
                    params = params,
                    rawIn = rawIn,
                    rawOut = rawOut,
                    sock = sock,
                )
                "media/decode" -> MediaCodecBridge.decodeSession(
                    params = params,
                    sock = sock,
                    rawIn = rawIn,
                    rawOut = rawOut,
                )
            }
        }
        return true
    }
}
