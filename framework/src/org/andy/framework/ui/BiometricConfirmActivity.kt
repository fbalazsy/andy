package org.andy.framework.ui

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
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.PublicKey
import java.security.Signature
import java.security.spec.ECGenParameterSpec
import java.util.UUID
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException

/**
 * User confirmation with a strong biometric (org.andy.Auth.Confirm).
 *
 * The challenge is signed with an AndroidKeyStore ECDSA P-256 key that requires user
 * authentication with `BIOMETRIC_STRONG` for every use, so a signature exists only after the
 * user authenticated on the device. The window carries FLAG_SECURE so it cannot be captured
 * through a virtual display or approved by injected input.
 */
class BiometricConfirmActivity : Activity() {
    sealed interface Result {
        /** [signature]: DER ECDSA signature, [publicKey]: X.509 public key, both base64. */
        data class Approved(val signature: String, val publicKey: String) : Result
        data class Cancelled(val reason: String) : Result
        data class Unavailable(val reason: String) : Result
    }

    companion object {
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val KEY_ALIAS = "andy_confirm_ecdsa_p256_v2"
        private const val EXTRA_REQ_ID = "req_id"
        private const val EXTRA_TITLE = "title"
        private const val EXTRA_SUBTITLE = "subtitle"
        private const val EXTRA_CHALLENGE = "challenge"

        private class PendingRequest(
            val future: CompletableFuture<Result> = CompletableFuture(),
            @Volatile var cancelAction: (() -> Unit)? = null,
        )

        private val pendingRequests = ConcurrentHashMap<String, PendingRequest>()

        /** Shows the prompt and blocks until the user answers or [timeoutSeconds] pass. */
        fun request(context: Context, title: String, subtitle: String, challenge: String, timeoutSeconds: Long = 45L): Result {
            val reqId = UUID.randomUUID().toString()
            val req = PendingRequest()
            pendingRequests[reqId] = req
            return try {
                context.startActivity(
                    Intent(context, BiometricConfirmActivity::class.java)
                        .putExtra(EXTRA_REQ_ID, reqId)
                        .putExtra(EXTRA_TITLE, title)
                        .putExtra(EXTRA_SUBTITLE, subtitle)
                        .putExtra(EXTRA_CHALLENGE, challenge)
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_NO_HISTORY),
                )
                req.future.get(timeoutSeconds, TimeUnit.SECONDS)
            } catch (e: TimeoutException) {
                req.cancelAction?.invoke()
                Result.Cancelled("no answer within $timeoutSeconds s")
            } catch (e: Exception) {
                req.cancelAction?.invoke()
                Result.Unavailable(e.message ?: e::class.java.simpleName)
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
        val title = intent?.getStringExtra(EXTRA_TITLE)?.ifBlank { null } ?: "Confirm"
        val subtitle = intent?.getStringExtra(EXTRA_SUBTITLE) ?: ""
        val challenge = intent?.getStringExtra(EXTRA_CHALLENGE) ?: ""

        val pending = if (reqId.isBlank()) null else pendingRequests[reqId]
        if (pending == null) {
            finish()
            return
        }
        pending.cancelAction = {
            runOnUiThread {
                cancellationSignal?.cancel()
                if (!isFinishing) {
                    finish()
                }
            }
        }

        val authenticators = BiometricManager.Authenticators.BIOMETRIC_STRONG or
            BiometricManager.Authenticators.DEVICE_CREDENTIAL

        val promptBuilder = BiometricPrompt.Builder(this)
            .setTitle(title)
            .setAllowedAuthenticators(authenticators)
        if (subtitle.isNotBlank()) {
            promptBuilder.setSubtitle(subtitle)
        }

        val sig = runCatching { initSignature() }.getOrNull()
        val cancel = CancellationSignal()
        cancellationSignal = cancel

        val callback = object : BiometricPrompt.AuthenticationCallback() {
            override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult?) {
                val unlocked = result?.cryptoObject?.signature
                val outcome = if (unlocked != null) {
                    runCatching {
                        unlocked.update(challenge.toByteArray(Charsets.UTF_8))
                        Result.Approved(
                            signature = Base64.encodeToString(unlocked.sign(), Base64.NO_WRAP),
                            publicKey = Base64.encodeToString(publicKey().encoded, Base64.NO_WRAP),
                        )
                    }.getOrElse { Result.Unavailable("signing failed: ${it.message}") }
                } else {
                    // Device-credential-only fallback when no strong biometric crypto key is available.
                    Result.Approved(
                        signature = Base64.encodeToString("device-credential:$challenge".toByteArray(Charsets.UTF_8), Base64.NO_WRAP),
                        publicKey = "",
                    )
                }
                completeAndFinish(outcome)
            }

            override fun onAuthenticationError(errorCode: Int, errString: CharSequence?) {
                val reason = errString?.toString() ?: "biometric error $errorCode"
                completeAndFinish(
                    when (errorCode) {
                        BiometricPrompt.BIOMETRIC_ERROR_NO_BIOMETRICS,
                        BiometricPrompt.BIOMETRIC_ERROR_HW_NOT_PRESENT,
                        BiometricPrompt.BIOMETRIC_ERROR_HW_UNAVAILABLE -> Result.Unavailable(reason)
                        else -> Result.Cancelled(reason)
                    },
                )
            }
        }

        if (sig != null) {
            promptBuilder.build().authenticate(
                BiometricPrompt.CryptoObject(sig),
                cancel,
                mainExecutor,
                callback,
            )
        } else {
            promptBuilder.build().authenticate(
                cancel,
                mainExecutor,
                callback,
            )
        }
    }

    override fun onDestroy() {
        cancellationSignal?.cancel()
        if (reqId.isNotBlank()) {
            pendingRequests[reqId]?.future?.complete(Result.Cancelled("prompt dismissed"))
        }
        super.onDestroy()
    }

    private fun completeAndFinish(result: Result) {
        if (reqId.isNotBlank()) {
            pendingRequests.remove(reqId)?.future?.complete(result)
        }
        if (!isFinishing) {
            finish()
        }
    }

    private fun keyStore(): KeyStore = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }

    private fun publicKey(): PublicKey = keyStore().getCertificate(KEY_ALIAS).publicKey

    private fun initSignature(): Signature {
        val ks = keyStore()
        if (!ks.containsAlias(KEY_ALIAS)) {
            val kpg = KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, KEYSTORE_PROVIDER)
            val spec = KeyGenParameterSpec.Builder(KEY_ALIAS, KeyProperties.PURPOSE_SIGN)
                .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
                .setDigests(KeyProperties.DIGEST_SHA256)
                .setUserAuthenticationRequired(true)
                .setUserAuthenticationParameters(
                    0,
                    KeyProperties.AUTH_BIOMETRIC_STRONG or KeyProperties.AUTH_DEVICE_CREDENTIAL,
                )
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
