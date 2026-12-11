// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.pm.PackageManager
import android.hardware.biometrics.BiometricManager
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
}
