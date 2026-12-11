// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.pm.PackageManager
import android.hardware.biometrics.BiometricManager
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyInfo
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.cert.Certificate
import java.security.spec.ECGenParameterSpec
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.ui.BiometricConfirmActivity
import org.andy.framework.varlink.AuthIdl
import org.andy.framework.varlink.AuthService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.VarlinkError

class AuthServiceImpl(private val svc: AndyFrameworkService) : AuthService {
    override fun confirm(params: AuthIdl.ConfirmParams, call: CallContext): AuthIdl.ConfirmReply {
        val result = BiometricConfirmActivity.request(
            context = svc,
            title = params.title,
            subtitle = params.subtitle ?: "",
            challenge = params.challenge,
        )
        return when (result) {
            is BiometricConfirmActivity.Result.Approved -> {
                svc.confirmations.record(result.signature, params.challenge)
                AuthIdl.ConfirmReply(
                    signature = result.signature,
                    publicKey = result.publicKey,
                )
            }
            is BiometricConfirmActivity.Result.Cancelled ->
                throw VarlinkError(AuthIdl.ERROR_CANCELLED)
            is BiometricConfirmActivity.Result.Unavailable ->
                throw VarlinkError(AuthIdl.ERROR_UNAVAILABLE)
        }
    }

    override fun getBiometrics(params: AuthIdl.GetBiometricsParams, call: CallContext): AuthIdl.GetBiometricsReply {
        val bm = svc.getSystemService(BiometricManager::class.java)
        val strongStatus = runCatching {
            bm?.canAuthenticate(BiometricManager.Authenticators.BIOMETRIC_STRONG)
        }.getOrNull() ?: BiometricManager.BIOMETRIC_ERROR_NO_HARDWARE
        val weakStatus = runCatching {
            bm?.canAuthenticate(BiometricManager.Authenticators.BIOMETRIC_WEAK)
        }.getOrNull() ?: BiometricManager.BIOMETRIC_ERROR_NO_HARDWARE

        val strong = strongStatus == BiometricManager.BIOMETRIC_SUCCESS
        var available = strong ||
            weakStatus == BiometricManager.BIOMETRIC_SUCCESS ||
            strongStatus == BiometricManager.BIOMETRIC_ERROR_NONE_ENROLLED ||
            weakStatus == BiometricManager.BIOMETRIC_ERROR_NONE_ENROLLED ||
            svc.packageManager.hasSystemFeature(PackageManager.FEATURE_FINGERPRINT)
        var enrolled = 0

        runCatching {
            val fmCls = Class.forName("android.hardware.fingerprint.FingerprintManager")
            val fm = svc.getSystemService(fmCls)
            if (fm != null) {
                val detected = (fmCls.getMethod("isHardwareDetected").invoke(fm) as? Boolean) ?: available
                available = available || detected
                val list = runCatching {
                    fmCls.getMethod("getEnrolledFingerprints").invoke(fm) as? List<*>
                }.getOrNull()
                if (list != null) {
                    enrolled = list.size
                } else {
                    val hasEnrolled = (fmCls.getMethod("hasEnrolledFingerprints").invoke(fm) as? Boolean) ?: false
                    if (hasEnrolled) enrolled = 1
                }
            }
        }
        if (enrolled == 0 && (strong || weakStatus == BiometricManager.BIOMETRIC_SUCCESS)) {
            enrolled = 1
        }

        return AuthIdl.GetBiometricsReply(
            AuthIdl.Biometrics(
                available = available,
                enrolled = enrolled.toLong(),
                strong = strong,
            ),
        )
    }

    override fun getAttestation(
        params: AuthIdl.GetAttestationParams,
        call: CallContext,
    ): AuthIdl.GetAttestationReply {
        val ks = runCatching {
            KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
        }.getOrElse {
            throw VarlinkError.unavailable("auth")
        }

        if (!ks.containsAlias(ATTESTATION_KEY_ALIAS)) {
            generateAttestationKey()
        }

        val entry = runCatching {
            ks.getEntry(ATTESTATION_KEY_ALIAS, null) as? KeyStore.PrivateKeyEntry
        }.getOrNull() ?: throw VarlinkError.unavailable("auth")

        val securityLevel = runCatching {
            val privateKey = entry.privateKey
            val factory = KeyFactory.getInstance(privateKey.algorithm, KEYSTORE_PROVIDER)
            val info = factory.getKeySpec(privateKey, KeyInfo::class.java)
            when (info.securityLevel) {
                KeyProperties.SECURITY_LEVEL_STRONGBOX -> AuthIdl.KeySecurityLevel.STRONGBOX
                KeyProperties.SECURITY_LEVEL_TRUSTED_ENVIRONMENT -> AuthIdl.KeySecurityLevel.TEE
                else -> AuthIdl.KeySecurityLevel.SOFTWARE
            }
        }.getOrDefault(AuthIdl.KeySecurityLevel.SOFTWARE)

        val chain = runCatching {
            ks.getCertificateChain(ATTESTATION_KEY_ALIAS)
        }.getOrNull() ?: emptyArray()

        return AuthIdl.GetAttestationReply(
            securityLevel = securityLevel,
            certificateChainPem = chain.map(::toPem),
        )
    }

    private fun generateAttestationKey() {
        val hasStrongBox = svc.packageManager.hasSystemFeature(PackageManager.FEATURE_STRONGBOX_KEYSTORE)
        if (hasStrongBox) {
            val strongBoxOk = runCatching {
                createKeyPair(strongBox = true, withChallenge = true)
            }.isSuccess
            if (strongBoxOk) return
        }
        val teeOk = runCatching {
            createKeyPair(strongBox = false, withChallenge = true)
        }.isSuccess
        if (teeOk) return

        runCatching {
            createKeyPair(strongBox = false, withChallenge = false)
        }.onFailure {
            throw VarlinkError.unavailable("auth")
        }
    }

    private fun createKeyPair(strongBox: Boolean, withChallenge: Boolean) {
        val kpg = KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, KEYSTORE_PROVIDER)
        val builder = KeyGenParameterSpec.Builder(ATTESTATION_KEY_ALIAS, KeyProperties.PURPOSE_SIGN)
            .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
            .setDigests(KeyProperties.DIGEST_SHA256)
        if (withChallenge) {
            builder.setAttestationChallenge(ATTESTATION_CHALLENGE.toByteArray(Charsets.UTF_8))
        }
        if (strongBox) {
            builder.setIsStrongBoxBacked(true)
        }
        kpg.initialize(builder.build())
        kpg.generateKeyPair()
    }

    private fun toPem(cert: Certificate): String {
        val b64 = Base64.encodeToString(cert.encoded, Base64.NO_WRAP)
        val body = b64.chunked(64).joinToString("\n")
        return "-----BEGIN CERTIFICATE-----\n$body\n-----END CERTIFICATE-----\n"
    }

    companion object {
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val ATTESTATION_KEY_ALIAS = "andy_attestation_ecdsa_p256"
        private const val ATTESTATION_CHALLENGE = "org.andy.Auth"
    }
}
