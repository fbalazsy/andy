// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import java.util.concurrent.ConcurrentHashMap

/**
 * Confirmation tokens for `authorization: confirm` methods.
 *
 * org.andy.Auth.Confirm records the signature it produced together with the
 * challenge the user approved. A later call presents that signature as its
 * `_confirmation` parameter. A token is accepted once, within [ttlMillis],
 * and only for the method named by the challenge: the challenge is either the
 * fully qualified method name or starts with the method name followed by a
 * newline (the rest is caller data shown in the prompt).
 */
class Confirmations(private val ttlMillis: Long = 90_000, private val clock: () -> Long = System::currentTimeMillis) {
    private class Grant(val challenge: String, val expires: Long)

    private val grants = ConcurrentHashMap<String, Grant>()

    fun record(token: String, challenge: String) {
        val now = clock()
        grants.values.removeIf { it.expires < now }
        grants[token] = Grant(challenge, now + ttlMillis)
    }

    fun consume(token: String?, method: String): Boolean {
        if (token == null) return false
        val g = grants.remove(token) ?: return false
        if (g.expires < clock()) return false
        return g.challenge == method || g.challenge.startsWith("$method\n")
    }
}
