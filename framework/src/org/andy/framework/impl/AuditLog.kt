// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import java.security.MessageDigest
import org.andy.framework.varlink.SystemIdl

/**
 * In-memory, hash-chained log of the calls the framework accepted or refused
 * (org.andy.System.TailAudit).
 *
 * Every entry carries `hash = sha256("seq|timestampUsec|caller|method|result|prev")`
 * in lower-case hex, where `prev` is the hash of the preceding entry and 64
 * zeros for the first entry since start-up. A reader holding a contiguous run
 * of entries can therefore detect removal or modification of any entry after
 * the first one it holds. The newest [capacity] entries are kept.
 */
class AuditLog(private val capacity: Int = 256, private val clockUsec: () -> Long = { System.currentTimeMillis() * 1000 }) {
    private val entries = ArrayDeque<SystemIdl.AuditEntry>()
    private var seq = 0L
    private var lastHash = GENESIS

    @Synchronized
    fun append(caller: String, method: String, result: String): SystemIdl.AuditEntry {
        seq++
        val ts = clockUsec()
        val hash = sha256Hex("$seq|$ts|$caller|$method|$result|$lastHash")
        val e = SystemIdl.AuditEntry(seq, ts, caller, method, result, hash)
        lastHash = hash
        entries.addLast(e)
        while (entries.size > capacity) entries.removeFirst()
        return e
    }

    @Synchronized
    fun tail(limit: Int): List<SystemIdl.AuditEntry> = entries.toList().takeLast(limit.coerceIn(1, capacity))

    companion object {
        val GENESIS: String = "0".repeat(64)

        fun sha256Hex(s: String): String =
            MessageDigest.getInstance("SHA-256").digest(s.toByteArray(Charsets.UTF_8))
                .joinToString("") { "%02x".format(it) }
    }
}
