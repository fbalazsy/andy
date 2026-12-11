// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import java.io.ByteArrayOutputStream
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import org.json.JSONObject

/** Varlink message framing: one JSON object per message, terminated by a NUL byte. */
object VarlinkWire {
    private const val MAX_MESSAGE = 1 shl 20

    /** Reads one message; returns null at end of stream. */
    fun read(input: InputStream): JSONObject? {
        val buf = ByteArrayOutputStream()
        while (true) {
            val b = input.read()
            if (b < 0) return null
            if (b == 0) break
            if (buf.size() >= MAX_MESSAGE) throw IOException("message exceeds $MAX_MESSAGE bytes")
            buf.write(b)
        }
        return JSONObject(buf.toString(Charsets.UTF_8.name()))
    }

    fun write(out: OutputStream, msg: JSONObject) {
        out.write(msg.toString().toByteArray(Charsets.UTF_8))
        out.write(0)
        out.flush()
    }
}
