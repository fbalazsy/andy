package org.andy.bridge.policy

import kotlinx.serialization.Serializable
import kotlinx.serialization.encodeToString
import kotlinx.serialization.json.Json
import java.security.KeyPair
import java.security.KeyPairGenerator
import java.security.MessageDigest
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.time.Instant
import java.util.Base64
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap

enum class CapabilityTier {
    READ,        // Tier 0: auto-allow
    ACT,         // Tier 1: auto-allow + audit log
    PRIVILEGED,  // Tier 2: requires TEE / BiometricPrompt ECDSA challenge approval
    DENY,        // Hard-blocked
}

/**
 * Redacts OTP/2FA codes, banking authorization strings, and secrets before
 * notifications or logs are returned to an agent or written to the audit log.
 */
object OtpRedactor {
    private val otpPatterns = listOf(
        Regex("""(?i)\b(otp|kod|kód|code|pin|overovac[ií]|autoriza[cč]n[yý]|heslo|password)\b[^\n]{0,24}\b([0-9]{4,8})\b"""),
        Regex("""(?i)\b([0-9]{4,8})\b[^\n]{0,20}\b(otp|kod|kód|code|verification|overovac)\b"""),
    )

    fun redact(text: String): String {
        var result = text
        for (re in otpPatterns) {
            result = re.replace(result) { m ->
                m.value.replace(Regex("[0-9]{4,8}"), "[REDACTED_OTP]")
            }
        }
        return result
    }
}

/**
 * App-scoped guardrails for banking & credential apps in User 0.
 * Prevents naive bot tapping, FLAG_SECURE bypass attempts, OTP leaks, and PIN entry,
 * while permitting structured PAY by square staging (finalized by user fingerprint).
 */
class SensitivePackageGuard(
    val protectedPrefixes: Set<String> = DEFAULT_PROTECTED_PREFIXES,
) {
    companion object {
        val DEFAULT_PROTECTED_PREFIXES = setOf(
            "com.example.bank.",
            "com.example.bank.",
            "com.example.egov",
            "com.example.eid.",
            "com.example.esign.",
            "com.pingidentity.",
            "prod.com.pingidentity.",
            "com.google.android.apps.authenticator2",
            "com.google.android.apps.walletnfcrel",
            "com.paypal.android.",
            "com.microsoft.windowsintune.",
            "com.github.android",
            "com.azure.authenticator",
            "com.okta.android.auth",
            "com.duosecurity.duomobile",
            "com.beemdevelopment.aegis",
            "org.fedorahosted.freeotp",
            "com.bitwarden.",
            "com.x8bit.bitwarden",
            "com.kunzisoft.keepass",
            "com.onepassword.",
            "com.android.settings.biometrics",
        )
    }

    fun isProtected(packageName: String?): Boolean {
        if (packageName.isNullOrBlank()) return false
        return protectedPrefixes.any { prefix ->
            packageName == prefix.removeSuffix(".") || packageName.startsWith(prefix)
        }
    }

    fun checkUiActionAllowed(foregroundPackage: String?, action: String, isFlagSecure: Boolean): PolicyDecision {
        if (isFlagSecure && action in setOf("ui.screenshot", "ui.snapshot", "ui.stream")) {
            return PolicyDecision.Deny("Blocked by FLAG_SECURE invariant on window ($foregroundPackage)")
        }
        if (isProtected(foregroundPackage)) {
            return PolicyDecision.Deny(
                "Direct '$action' is forbidden on protected package '$foregroundPackage'; " +
                    "use structured payment.stage_pay_by_square + physical fingerprint"
            )
        }
        return PolicyDecision.Allow(CapabilityTier.ACT)
    }
}

sealed interface PolicyDecision {
    data class Allow(val tier: CapabilityTier) : PolicyDecision
    data class RequireHardwareApproval(val reason: String) : PolicyDecision
    data class Deny(val reason: String) : PolicyDecision
}

@Serializable
data class ApprovalChallenge(
    val challengeId: String,
    val tool: String,
    val payloadSha256: String,
    val humanSummary: String,
    val expiresAtEpochSec: Long,
)

@Serializable
data class SignedApproval(
    val challengeId: String,
    val signatureBase64: String,
)

/**
 * Anti-self-approval gate for Tier 2 (PRIVILEGED) operations.
 *
 * On Android hardware, the private ECDSA P-256 key lives inside StrongBox/TEE Keystore
 * with `setUserAuthenticationRequired(true)` and can only sign via system BiometricPrompt
 * `CryptoObject` (which rejects synthetic INJECT_EVENTS touches).
 */
class HardwareApprovalGate(
    private val keyPair: KeyPair = generateEphemeralTestKeyPair(),
    private val clock: () -> Instant = { Instant.now() },
    private val ttlSeconds: Long = 90,
) {
    private val pending = ConcurrentHashMap<String, ApprovalChallenge>()

    companion object {
        fun generateEphemeralTestKeyPair(): KeyPair {
            val kpg = KeyPairGenerator.getInstance("EC")
            kpg.initialize(ECGenParameterSpec("secp256r1"))
            return kpg.generateKeyPair()
        }

        fun sha256Hex(canonicalPayload: String): String {
            val digest = MessageDigest.getInstance("SHA-256").digest(canonicalPayload.toByteArray(Charsets.UTF_8))
            return digest.joinToString("") { "%02x".format(it) }
        }
    }

    fun issueChallenge(tool: String, canonicalPayload: String, humanSummary: String): ApprovalChallenge {
        val ch = ApprovalChallenge(
            challengeId = UUID.randomUUID().toString(),
            tool = tool,
            payloadSha256 = sha256Hex(canonicalPayload),
            humanSummary = humanSummary,
            expiresAtEpochSec = clock().epochSecond + ttlSeconds,
        )
        pending[ch.challengeId] = ch
        return ch
    }

    /** Simulates hardware TEE signing after physical BiometricPrompt confirmation. */
    fun signAfterBiometric(challengeId: String): SignedApproval {
        val ch = pending[challengeId] ?: throw IllegalArgumentException("Unknown challenge: $challengeId")
        val msg = signingTranscript(ch)
        val sig = Signature.getInstance("SHA256withECDSA").apply {
            initSign(keyPair.private)
            update(msg)
        }.sign()
        return SignedApproval(challengeId, Base64.getEncoder().encodeToString(sig))
    }

    /** Single-use verification binding the signature to the exact tool & payload hash. */
    fun verifyAndConsume(approval: SignedApproval?, tool: String, canonicalPayload: String): Boolean {
        if (approval == null) return false
        val ch = pending[approval.challengeId] ?: return false
        if (clock().epochSecond > ch.expiresAtEpochSec) {
            pending.remove(approval.challengeId)
            return false
        }
        if (ch.tool != tool || ch.payloadSha256 != sha256Hex(canonicalPayload)) {
            return false
        }
        val sigBytes = runCatching { Base64.getDecoder().decode(approval.signatureBase64) }.getOrNull()
            ?: return false
        val ok = runCatching {
            Signature.getInstance("SHA256withECDSA").apply {
                initVerify(keyPair.public)
                update(signingTranscript(ch))
            }.verify(sigBytes)
        }.getOrDefault(false)
        if (ok) {
            pending.remove(approval.challengeId)
        }
        return ok
    }

    private fun signingTranscript(ch: ApprovalChallenge): ByteArray =
        "omandy-tier2|${ch.challengeId}|${ch.tool}|${ch.payloadSha256}|${ch.expiresAtEpochSec}"
            .toByteArray(Charsets.UTF_8)
}

@Serializable
data class AuditEntry(
    val seq: Long,
    val timestamp: String,
    val caller: String,
    val tool: String,
    val tier: String,
    val outcome: String,
    val summary: String,
    val prevHash: String,
    val entryHash: String,
)

class AuditLog {
    private val entries = mutableListOf<AuditEntry>()
    private val json = Json { encodeDefaults = true }

    @Synchronized
    fun record(caller: String, tool: String, tier: CapabilityTier, outcome: String, summary: String): AuditEntry {
        val seq = entries.size.toLong() + 1L
        val prevHash = entries.lastOrNull()?.entryHash ?: "0".repeat(64)
        val redactedSummary = OtpRedactor.redact(summary)
        val ts = Instant.now().toString()
        val material = "$seq|$ts|$caller|$tool|${tier.name}|$outcome|$redactedSummary|$prevHash"
        val hash = HardwareApprovalGate.sha256Hex(material)
        val entry = AuditEntry(seq, ts, caller, tool, tier.name, outcome, redactedSummary, prevHash, hash)
        entries.add(entry)
        return entry
    }

    @Synchronized
    fun tail(limit: Int = 50): List<AuditEntry> = entries.takeLast(limit.coerceIn(1, 500))

    @Synchronized
    fun verifyChain(): Boolean {
        var prev = "0".repeat(64)
        for (e in entries) {
            if (e.prevHash != prev) return false
            val material = "${e.seq}|${e.timestamp}|${e.caller}|${e.tool}|${e.tier}|${e.outcome}|${e.summary}|${e.prevHash}"
            if (HardwareApprovalGate.sha256Hex(material) != e.entryHash) return false
            prev = e.entryHash
        }
        return true
    }

    @Synchronized
    fun toJsonLines(): String = entries.joinToString("\n") { json.encodeToString(it) }
}

class PolicyEngine(
    val guard: SensitivePackageGuard = SensitivePackageGuard(),
    val approvalGate: HardwareApprovalGate = HardwareApprovalGate(),
) {
    private val toolTiers: Map<String, CapabilityTier> = mapOf(
        // Tier 0: READ
        "phone.status" to CapabilityTier.READ,
        "phone.system.snapshot" to CapabilityTier.READ,
        "phone.app_functions.list" to CapabilityTier.READ,
        "phone.pkg.list" to CapabilityTier.READ,
        "phone.settings.get" to CapabilityTier.READ,
        "phone.clipboard.get" to CapabilityTier.READ,
        "phone.notifications.list" to CapabilityTier.READ,
        "phone.contacts.search" to CapabilityTier.READ,
        "phone.calendar.list" to CapabilityTier.READ,
        "phone.files.list" to CapabilityTier.READ,
        "phone.files.read" to CapabilityTier.READ,
        "phone.ui.snapshot" to CapabilityTier.READ,
        "phone.audit.tail" to CapabilityTier.READ,
        "phone.approval.request" to CapabilityTier.READ,

        // Tier 1: ACT
        "phone.app.launch" to CapabilityTier.ACT,
        "phone.app_functions.execute" to CapabilityTier.ACT,
        "phone.ui.act" to CapabilityTier.ACT,
        "phone.vscreen.launch" to CapabilityTier.ACT,
        "phone.settings.set" to CapabilityTier.ACT,
        "phone.wifi.set" to CapabilityTier.ACT,
        "phone.bt.set" to CapabilityTier.ACT,
        "phone.brightness.set" to CapabilityTier.ACT,
        "phone.notifications.dismiss" to CapabilityTier.ACT,
        "phone.notifications.post" to CapabilityTier.ACT,
        "phone.theme.apply" to CapabilityTier.ACT,
        "phone.wallpaper.set" to CapabilityTier.ACT,
        "phone.clipboard.set" to CapabilityTier.ACT,
        "phone.tether.set" to CapabilityTier.ACT,
        "phone.pkg.stop" to CapabilityTier.ACT,
        "phone.calendar.create" to CapabilityTier.ACT,
        "phone.alarm.set" to CapabilityTier.ACT,
        "phone.media.control" to CapabilityTier.ACT,
        "phone.files.write" to CapabilityTier.ACT,
        // Payment staging opens the pre-filled payment order; user fingerprint authorizes the transfer in the bank app.
        "phone.payment.stage_pay_by_square" to CapabilityTier.ACT,

        // Tier 2: PRIVILEGED (hardware-biometric ECDSA approval required)
        "phone.pkg.install" to CapabilityTier.PRIVILEGED,
        "phone.pkg.delete" to CapabilityTier.PRIVILEGED,
        "phone.sms.send" to CapabilityTier.PRIVILEGED,
        "phone.call.place" to CapabilityTier.PRIVILEGED,
        "phone.peer.enroll" to CapabilityTier.PRIVILEGED,
        "phone.ota.apply" to CapabilityTier.PRIVILEGED,
    )

    fun tierFor(tool: String): CapabilityTier = toolTiers[tool] ?: CapabilityTier.DENY

    fun evaluate(
        tool: String,
        targetUserId: Int = 0,
        foregroundPackage: String? = null,
        isFlagSecure: Boolean = false,
    ): PolicyDecision {
        // Hard invariant: android-bridge never crosses user boundaries (no INTERACT_ACROSS_USERS).
        if (targetUserId != 0) {
            return PolicyDecision.Deny("Cross-user access (userId=$targetUserId) is unconditionally denied")
        }
        val tier = tierFor(tool)
        if (tier == CapabilityTier.DENY) {
            return PolicyDecision.Deny("Unknown or forbidden tool: $tool")
        }
        if (tool in setOf("phone.ui.snapshot", "phone.ui.act")) {
            val uiCheck = guard.checkUiActionAllowed(foregroundPackage, tool.removePrefix("phone."), isFlagSecure)
            if (uiCheck is PolicyDecision.Deny) return uiCheck
        }
        return when (tier) {
            CapabilityTier.READ, CapabilityTier.ACT -> PolicyDecision.Allow(tier)
            CapabilityTier.PRIVILEGED -> PolicyDecision.RequireHardwareApproval(
                "Tool '$tool' is Tier 2 (PRIVILEGED) and requires hardware biometric ECDSA approval"
            )
            CapabilityTier.DENY -> PolicyDecision.Deny("Forbidden")
        }
    }
}
