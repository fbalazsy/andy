// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.pm.PackageManager
import android.location.Location
import android.location.LocationManager
import android.os.Process
import android.os.UserHandle
import android.provider.Settings
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.LocationIdl
import org.andy.framework.varlink.LocationService
import org.andy.framework.varlink.VarlinkError

/** Implements `org.andy.Location` on top of Android's [LocationManager]. */
class LocationServiceImpl(private val svc: AndyFrameworkService) : LocationService {

    override fun getState(params: LocationIdl.GetStateParams, call: CallContext): LocationIdl.GetStateReply {
        val lm = svc.getSystemService(LocationManager::class.java)
        val available = lm != null && (
            svc.packageManager.hasSystemFeature(PackageManager.FEATURE_LOCATION_GPS) ||
                svc.packageManager.hasSystemFeature(PackageManager.FEATURE_LOCATION)
            )
        val enabled = runCatching { lm?.isLocationEnabled == true }.getOrDefault(false)
        val gps = runCatching {
            lm?.isProviderEnabled(LocationManager.GPS_PROVIDER) == true
        }.getOrDefault(enabled)
        val fix = if (enabled && lm != null) lastKnownFix(lm) else null
        return LocationIdl.GetStateReply(
            LocationIdl.State(
                available = available,
                enabled = enabled,
                gps = gps,
                fix = fix,
            ),
        )
    }

    override fun setEnabled(params: LocationIdl.SetEnabledParams, call: CallContext): LocationIdl.SetEnabledReply {
        val lm = svc.getSystemService(LocationManager::class.java)
            ?: throw VarlinkError.unavailable("location")
        var applied = runCatching {
            lm.javaClass.getMethod(
                "setLocationEnabledForUser",
                Boolean::class.javaPrimitiveType,
                UserHandle::class.java,
            ).invoke(lm, params.enabled, Process.myUserHandle())
            true
        }.getOrDefault(false)
        if (!applied) {
            @Suppress("DEPRECATION")
            val mode = if (params.enabled) {
                Settings.Secure.LOCATION_MODE_HIGH_ACCURACY
            } else {
                Settings.Secure.LOCATION_MODE_OFF
            }
            @Suppress("DEPRECATION")
            applied = runCatching {
                Settings.Secure.putInt(svc.contentResolver, Settings.Secure.LOCATION_MODE, mode)
            }.getOrDefault(false)
        }
        if (!applied) throw VarlinkError.unavailable("location")
        return LocationIdl.SetEnabledReply()
    }

    private fun lastKnownFix(lm: LocationManager): LocationIdl.Fix? {
        val providers = runCatching { lm.getProviders(true) }.getOrNull()
            ?: listOf(
                LocationManager.FUSED_PROVIDER,
                LocationManager.GPS_PROVIDER,
                LocationManager.NETWORK_PROVIDER,
                LocationManager.PASSIVE_PROVIDER,
            )
        var best: Location? = null
        for (provider in providers) {
            val loc = runCatching { lm.getLastKnownLocation(provider) }.getOrNull() ?: continue
            if (best == null || loc.time > best.time) {
                best = loc
            }
        }
        val loc = best ?: return null
        return LocationIdl.Fix(
            latitude = loc.latitude,
            longitude = loc.longitude,
            accuracyM = loc.accuracy.toDouble(),
            altitudeM = if (loc.hasAltitude()) loc.altitude else null,
            timestampUsec = loc.time * 1000L,
        )
    }
}
