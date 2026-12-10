package org.andy.agentcore.payment

import kotlinx.serialization.Serializable
import org.tukaani.xz.LZMA2Options
import org.tukaani.xz.LZMAInputStream
import org.tukaani.xz.LZMAOutputStream
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.math.BigDecimal
import java.math.BigInteger
import java.net.URLEncoder
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.zip.CRC32

/**
 * SBA 1.1.0 PAY by square encoder & verifier.
 *
 * Wire format (SBA spec):
 *   1. Tab-separated UTF-8 payload with mandatory header fields & 1 payment order.
 *   2. 4-byte little-endian CRC32 prepended to UTF-8 payload bytes.
 *   3. Raw LZMA1 compression (lc=3, lp=0, pb=2, dictSize=128 KiB, no header/end-marker).
 *   4. 4-byte PAY by square header: [0x00, 0x00, uncompLenLo, uncompLenHi].
 *   5. RFC 4648 Base32hex (alphabet 0-9A-V, no '=' padding).
 */
object PayBySquare {
    private const val BASE32HEX = "0123456789ABCDEFGHIJKLMNOPQRSTUV"
    private const val LZMA_DICT_SIZE = 128 * 1024
    private const val LZMA_LC = 3
    private const val LZMA_LP = 0
    private const val LZMA_PB = 2

    @Serializable
    data class PaymentOrder(
        val iban: String,
        val amount: String,
        val currency: String = "EUR",
        val variableSymbol: String = "",
        val constantSymbol: String = "",
        val specificSymbol: String = "",
        val dueDate: String = "",          // YYYYMMDD
        val note: String = "",
        val beneficiaryName: String = "",
        val bic: String = "",
        val invoiceId: String = "",
    )

    @Serializable
    data class EncodedPayBySquare(
        val code: String,
        val paymeUrl: String,
        val normalizedIban: String,
        val formattedAmount: String,
        val currency: String,
        val summary: String,
    )

    fun normalizeIban(raw: String): String =
        raw.replace("\\s+".toRegex(), "").uppercase()

    /** ISO 13616 Mod-97-10 IBAN checksum verification. */
    fun isValidIban(raw: String): Boolean {
        val iban = normalizeIban(raw)
        if (iban.length !in 15..34) return false
        if (!iban.matches(Regex("^[A-Z]{2}[0-9]{2}[A-Z0-9]+$"))) return false
        val rearranged = iban.substring(4) + iban.substring(0, 4)
        val numeric = buildString(rearranged.length * 2) {
            for (c in rearranged) {
                if (c in 'A'..'Z') append(c - 'A' + 10) else append(c)
            }
        }
        return BigInteger(numeric).mod(BigInteger.valueOf(97)) == BigInteger.ONE
    }

    fun encode(order: PaymentOrder): EncodedPayBySquare {
        val iban = normalizeIban(order.iban)
        require(isValidIban(iban)) { "Invalid IBAN checksum or format: $iban" }

        val amountBd = order.amount.trim().replace(',', '.').toBigDecimalOrNull()
            ?: throw IllegalArgumentException("Invalid payment amount: ${order.amount}")
        require(amountBd > BigDecimal.ZERO) { "Payment amount must be positive: $amountBd" }
        val formattedAmount = amountBd.stripTrailingZeros().toPlainString()

        val currency = order.currency.trim().uppercase()
        require(currency.matches(Regex("^[A-Z]{3}$"))) { "Invalid ISO-4217 currency: $currency" }

        if (order.dueDate.isNotEmpty()) {
            require(order.dueDate.matches(Regex("^[0-9]{8}$"))) {
                "dueDate must be YYYYMMDD, got: ${order.dueDate}"
            }
        }
        for ((name, sym) in listOf(
            "variableSymbol" to order.variableSymbol,
            "constantSymbol" to order.constantSymbol,
            "specificSymbol" to order.specificSymbol,
        )) {
            if (sym.isNotEmpty()) {
                require(sym.matches(Regex("^[0-9]{1,10}$"))) { "$name must be 1..10 digits" }
            }
        }

        val clean = { s: String -> s.replace('\t', ' ').replace('\n', ' ').trim() }
        // SBA 1.1.0 tab-separated fields:
        // [0] InvoiceID, [1] PaymentsCount=1, [2] PaymentOptions=1 (payment order),
        // [3] Amount, [4] Currency, [5] DueDate, [6] VS, [7] CS, [8] SS,
        // [9] OriginatorsRefInfo, [10] Note, [11] BankAccountsCount=1,
        // [12] IBAN, [13] BIC, [14] StandingOrderExt=0, [15] DirectDebitExt=0,
        // [16] BeneficiaryName
        val tsv = listOf(
            clean(order.invoiceId),
            "1",
            "1",
            formattedAmount,
            currency,
            clean(order.dueDate),
            clean(order.variableSymbol),
            clean(order.constantSymbol),
            clean(order.specificSymbol),
            "",
            clean(order.note),
            "1",
            iban,
            clean(order.bic).uppercase(),
            "0",
            "0",
            clean(order.beneficiaryName),
        ).joinToString("\t")

        val payloadBytes = tsv.toByteArray(Charsets.UTF_8)
        val crc = CRC32().apply { update(payloadBytes) }.value.toInt()
        val withCrc = ByteArray(4 + payloadBytes.size)
        ByteBuffer.wrap(withCrc).order(ByteOrder.LITTLE_ENDIAN).putInt(crc)
        System.arraycopy(payloadBytes, 0, withCrc, 4, payloadBytes.size)

        require(withCrc.size <= 0xFFFF) { "PAY by square payload exceeds 64 KiB limit" }

        val lzmaOut = ByteArrayOutputStream()
        val lzmaOpts = LZMA2Options().apply {
            dictSize = LZMA_DICT_SIZE
            lc = LZMA_LC
            lp = LZMA_LP
            pb = LZMA_PB
        }
        LZMAOutputStream(lzmaOut, lzmaOpts, false).use { out ->
            out.write(withCrc)
        }
        val compressed = lzmaOut.toByteArray()

        val framed = ByteArray(4 + compressed.size)
        framed[0] = 0x00 // by square type 0 + version 0
        framed[1] = 0x00 // document type 0 + reserved 0
        framed[2] = (withCrc.size and 0xFF).toByte()
        framed[3] = ((withCrc.size ushr 8) and 0xFF).toByte()
        System.arraycopy(compressed, 0, framed, 4, compressed.size)

        val code = encodeBase32Hex(framed)
        val paymeUrl = buildPaymeUrl(order, iban, formattedAmount, currency)
        val summary = buildString {
            append("$formattedAmount $currency -> $iban")
            if (order.variableSymbol.isNotEmpty()) append(" (VS ${order.variableSymbol})")
            if (order.beneficiaryName.isNotEmpty()) append(" [${order.beneficiaryName}]")
        }
        return EncodedPayBySquare(
            code = code,
            paymeUrl = paymeUrl,
            normalizedIban = iban,
            formattedAmount = formattedAmount,
            currency = currency,
            summary = summary,
        )
    }

    /** Official SBA 1.1.0 payme.sk URL handled directly by configured banking payment activity. */
    fun buildPaymeUrl(order: PaymentOrder, normalizedIban: String, formattedAmount: String, currency: String): String {
        val enc = { v: String -> URLEncoder.encode(v.trim(), Charsets.UTF_8) }
        val params = mutableListOf(
            "V=1",
            "IBAN=${enc(normalizedIban)}",
            "AM=${enc(formattedAmount)}",
            "CC=${enc(currency)}",
        )
        if (order.dueDate.isNotBlank()) params.add("DT=${enc(order.dueDate)}")
        if (order.variableSymbol.isNotBlank() || order.constantSymbol.isNotBlank() || order.specificSymbol.isNotBlank()) {
            val pi = "/VS${order.variableSymbol.trim()}/SS${order.specificSymbol.trim()}/KS${order.constantSymbol.trim()}"
            params.add("PI=${enc(pi)}")
        }
        if (order.note.isNotBlank()) params.add("MSG=${enc(order.note)}")
        if (order.beneficiaryName.isNotBlank()) params.add("CN=${enc(order.beneficiaryName)}")
        return "https://payme.sk/?" + params.joinToString("&")
    }

    /** Decode & CRC-verify a PAY by square string back to its raw TSV payload. */
    fun decodeToTsv(code: String): String {
        val framed = decodeBase32Hex(code)
        require(framed.size > 4) { "PAY by square frame too short" }
        require(framed[0].toInt() == 0 && framed[1].toInt() == 0) {
            "Unsupported PAY by square header bytes"
        }
        val uncompSize = (framed[2].toInt() and 0xFF) or ((framed[3].toInt() and 0xFF) shl 8)
        val propByte = ((LZMA_PB * 5 + LZMA_LP) * 9 + LZMA_LC).toByte()
        val raw = LZMAInputStream(
            ByteArrayInputStream(framed, 4, framed.size - 4),
            uncompSize.toLong(),
            propByte,
            LZMA_DICT_SIZE,
        ).use { it.readBytes() }
        require(raw.size == uncompSize && raw.size >= 4) {
            "Decompressed PAY by square length mismatch: ${raw.size} != $uncompSize"
        }
        val expectedCrc = ByteBuffer.wrap(raw, 0, 4).order(ByteOrder.LITTLE_ENDIAN).int
        val payload = raw.copyOfRange(4, raw.size)
        val actualCrc = CRC32().apply { update(payload) }.value.toInt()
        require(expectedCrc == actualCrc) { "PAY by square CRC32 verification failed" }
        return payload.toString(Charsets.UTF_8)
    }

    internal fun encodeBase32Hex(data: ByteArray): String {
        val out = StringBuilder((data.size * 8 + 4) / 5)
        var buffer = 0
        var bitsLeft = 0
        for (b in data) {
            buffer = (buffer shl 8) or (b.toInt() and 0xFF)
            bitsLeft += 8
            while (bitsLeft >= 5) {
                bitsLeft -= 5
                out.append(BASE32HEX[(buffer ushr bitsLeft) and 0x1F])
            }
        }
        if (bitsLeft > 0) {
            out.append(BASE32HEX[(buffer shl (5 - bitsLeft)) and 0x1F])
        }
        return out.toString()
    }

    internal fun decodeBase32Hex(encoded: String): ByteArray {
        val out = ByteArrayOutputStream()
        var buffer = 0
        var bitsLeft = 0
        for (ch in encoded.trim().uppercase()) {
            if (ch == '=') break
            val v = BASE32HEX.indexOf(ch)
            require(v >= 0) { "Invalid Base32hex character: $ch" }
            buffer = (buffer shl 5) or v
            bitsLeft += 5
            if (bitsLeft >= 8) {
                bitsLeft -= 8
                out.write((buffer ushr bitsLeft) and 0xFF)
            }
        }
        return out.toByteArray()
    }
}
