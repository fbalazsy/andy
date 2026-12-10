package org.andy.agentcore.ui

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.hardware.biometrics.BiometricManager
import android.hardware.biometrics.BiometricPrompt
import android.os.Bundle
import android.os.CancellationSignal
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import android.view.WindowManager
import org.json.JSONObject
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.util.UUID
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit

/**
 * Hardware-backed Tier 2 BiometricPrompt approval Activity backed by Qualcomm KeyMint / StrongBox.
 *
 * Security invariants:
 *   - Window carries FLAG_SECURE so screenshots / VirtualDisplay / synthetic INJECT_EVENTS cannot self-approve.
 *   - Uses an AndroidKeyStore ECDSA P-256 signing key with `setUserAuthenticationRequired(true)` and
 *     `BIOMETRIC_STRONG` so the cryptographic signature can ONLY be produced inside TEE after physical
 *     optical UDFPS fingerprint authentication.
 */
class Tier2BiometricApprovalActivity : Activity() {
    companion object {
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val KEY_ALIAS = "andy_tier2_biometric_ecdsa_p256"
        private const val EXTRA_REQ_ID = "req_id"
        private const val EXTRA_TITLE = "title"
        private const val EXTRA_SUBTITLE = "subtitle"
        private const val EXTRA_CHALLENGE = "challenge"

        private val pendingRequests = ConcurrentHashMap<String, CompletableFuture<JSONObject>>()

        fun requestBiometricSignature(
            context: Context,
            title: String,
            subtitle: String,
            challenge: String,
            timeoutSeconds: Long = 45L,
        ): JSONObject {
            val reqId = UUID.randomUUID().toString()
            val future = CompletableFuture<JSONObject>()
            pendingRequests[reqId] = future
            try {
                val intent = Intent(context, Tier2BiometricApprovalActivity::class.java).apply {
                    putExtra(EXTRA_REQ_ID, reqId)
                    putExtra(EXTRA_TITLE, title)
                    putExtra(EXTRA_SUBTITLE, subtitle)
                    putExtra(EXTRA_CHALLENGE, challenge)
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_HISTORY)
                }
                context.startActivity(intent)
                return future.get(timeoutSeconds, TimeUnit.SECONDS)
            } catch (e: Exception) {
                return JSONObject()
                    .put("approved", false)
                    .put("error", e.message ?: e::class.java.simpleName)
            } finally {
                pendingRequests.remove(reqId)
            }
        }
    }

    private var reqId: String = ""
    private var cancellationSignal: CancellationSignal? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)

        reqId = intent?.getStringExtra(EXTRA_REQ_ID) ?: ""
        val title = intent?.getStringExtra(EXTRA_TITLE)?.ifBlank { "Approve sensitive action" }
            ?: "Approve sensitive action"
        val subtitle = intent?.getStringExtra(EXTRA_SUBTITLE) ?: ""
        val challenge = intent?.getStringExtra(EXTRA_CHALLENGE) ?: ""

        if (reqId.isBlank() || !pendingRequests.containsKey(reqId)) {
            finish()
            return
        }

        val sig = runCatching { initHardwareBoundSignature() }.getOrElse { err ->
            completeAndFinish(
                JSONObject()
                    .put("approved", false)
                    .put("error", "Hardware biometric keystore unavailable: ${err.message}"),
            )
            return
        }

        val cancel = CancellationSignal()
        cancellationSignal = cancel

        val promptBuilder = BiometricPrompt.Builder(this)
            .setTitle(title)
            .setAllowedAuthenticators(BiometricManager.Authenticators.BIOMETRIC_STRONG)
            .setNegativeButton("Cancel", mainExecutor) { _, _ ->
                completeAndFinish(
                    JSONObject()
                        .put("approved", false)
                        .put("error", "Cancelled by user"),
                )
            }
        if (subtitle.isNotBlank()) {
            promptBuilder.setSubtitle(subtitle)
        }

        promptBuilder.build().authenticate(
            BiometricPrompt.CryptoObject(sig),
            cancel,
            mainExecutor,
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult?) {
                    val unlockedSig = result?.cryptoObject?.signature
                    if (unlockedSig == null) {
                        completeAndFinish(
                            JSONObject()
                                .put("approved", false)
                                .put("error", "Missing unlocked TEE CryptoObject signature"),
                        )
                        return
                    }
                    runCatching {
                        unlockedSig.update(challenge.toByteArray(Charsets.UTF_8))
                        val derBytes = unlockedSig.sign()
                        JSONObject()
                            .put("approved", true)
                            .put("algorithm", "SHA256withECDSA")
                            .put("keyAlias", KEY_ALIAS)
                            .put("challenge", challenge)
                            .put("signatureBase64", Base64.encodeToString(derBytes, Base64.NO_WRAP))
                    }.onSuccess { payload ->
                        completeAndFinish(payload)
                    }.onFailure { e ->
                        completeAndFinish(
                            JSONObject()
                                .put("approved", false)
                                .put("error", "TEE signing failed: ${e.message}"),
                        )
                    }
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence?) {
                    completeAndFinish(
                        JSONObject()
                            .put("approved", false)
                            .put("errorCode", errorCode)
                            .put("error", errString?.toString() ?: "Biometric error $errorCode"),
                    )
                }
            },
        )
    }

    override fun onDestroy() {
        cancellationSignal?.cancel()
        if (reqId.isNotBlank()) {
            pendingRequests[reqId]?.complete(
                JSONObject()
                    .put("approved", false)
                    .put("error", "Approval prompt dismissed"),
            )
        }
        super.onDestroy()
    }

    private fun completeAndFinish(result: JSONObject) {
        if (reqId.isNotBlank()) {
            pendingRequests.remove(reqId)?.complete(result)
        }
        if (!isFinishing) {
            finish()
        }
    }

    private fun initHardwareBoundSignature(): Signature {
        val ks = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
        if (!ks.containsAlias(KEY_ALIAS)) {
            val kpg = KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, KEYSTORE_PROVIDER)
            val spec = KeyGenParameterSpec.Builder(KEY_ALIAS, KeyProperties.PURPOSE_SIGN)
                .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
                .setDigests(KeyProperties.DIGEST_SHA256)
                .setUserAuthenticationRequired(true)
                .setInvalidatedByBiometricEnrollment(true)
                .build()
            kpg.initialize(spec)
            kpg.generateKeyPair()
        }
        val entry = ks.getEntry(KEY_ALIAS, null) as KeyStore.PrivateKeyEntry
        return Signature.getInstance("SHA256withECDSA").apply {
            initSign(entry.privateKey)
        }
    }
}
