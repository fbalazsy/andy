// SPDX-License-Identifier: MIT
package org.andy.framework.impl

/** Masks one-time codes in notification text before it leaves Android. */
object Redaction {
    private val OTP_PATTERNS = listOf(
        Regex("""(?i)\b(otp|kod|kód|code|pin|overovac[ií]|autoriza[cč]n[yý]|heslo|password)\b[^\n]{0,24}\b([0-9]{4,8})\b"""),
        Regex("""(?i)\b([0-9]{4,8})\b[^\n]{0,20}\b(otp|kod|kód|code|verification|overovac)\b"""),
    )
    private val DIGITS = Regex("[0-9]{4,8}")

    const val MASK = "[REDACTED_OTP]"

    fun otp(text: String): String {
        var result = text
        for (re in OTP_PATTERNS) {
            result = re.replace(result) { m -> m.value.replace(DIGITS, MASK) }
        }
        return result
    }
}
