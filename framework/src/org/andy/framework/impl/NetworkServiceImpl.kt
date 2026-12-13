// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.TetheringManager
import android.net.wifi.WifiManager
import java.lang.reflect.InvocationTargetException
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.connectWifi
import org.andy.framework.service.dnsSearch
import org.andy.framework.service.dnsServers
import org.andy.framework.service.forgetWifi
import org.andy.framework.service.wifiHotspotActive
import org.andy.framework.service.wifiState
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.NetworkIdl
import org.andy.framework.varlink.NetworkService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

/** Implements `org.andy.Network` on top of Android's Wi-Fi, connectivity and tethering services. */
class NetworkServiceImpl(private val svc: AndyFrameworkService) : NetworkService {

    val hub = EventHub<NetworkIdl.MonitorReply>()

    @Volatile
    private var lastDns: Pair<List<String>, List<String>>? = null

    private val wifiStateWaiters = CopyOnWriteArrayList<Pair<Boolean, CountDownLatch>>()

    fun wifiChanged() {
        val wm = svc.getSystemService(WifiManager::class.java)
        val enabled = wm?.isWifiEnabled
        if (enabled != null && wifiStateWaiters.isNotEmpty()) {
            for (entry in wifiStateWaiters) {
                if (entry.first == enabled) {
                    entry.second.countDown()
                }
            }
        }
        hub.publish { NetworkIdl.MonitorReply(NetworkIdl.Event(wifi = svc.wifiState())) }
    }

    fun dnsChanged(lp: LinkProperties? = null) {
        val servers = svc.dnsServers(lp)
        val search = svc.dnsSearch(lp)
        val current = servers to search
        if (current != lastDns && svc.supervisor.setDns(servers, search)) {
            lastDns = current
        }
        hub.publish { NetworkIdl.MonitorReply(NetworkIdl.Event(dnsServers = servers)) }
    }

    internal fun ensureWifiEnabled() {
        val wm = svc.getSystemService(WifiManager::class.java) ?: return
        if (wm.isWifiEnabled) return
        val waiter = true to CountDownLatch(1)
        wifiStateWaiters.add(waiter)
        try {
            @Suppress("DEPRECATION")
            wm.setWifiEnabled(true)
            if (!wm.isWifiEnabled) {
                runCatching { waiter.second.await(2_500L, TimeUnit.MILLISECONDS) }
            }
        } finally {
            wifiStateWaiters.remove(waiter)
        }
    }

    override fun setWifiEnabled(params: NetworkIdl.SetWifiEnabledParams, call: CallContext): NetworkIdl.SetWifiEnabledReply {
        val wm = svc.getSystemService(WifiManager::class.java)
            ?: throw VarlinkError.unavailable("wifi")
        val waiter = params.enabled to CountDownLatch(1)
        wifiStateWaiters.add(waiter)
        try {
            @Suppress("DEPRECATION")
            wm.setWifiEnabled(params.enabled)
            if (wm.isWifiEnabled != params.enabled) {
                runCatching { waiter.second.await(2_500L, TimeUnit.MILLISECONDS) }
            }
        } finally {
            wifiStateWaiters.remove(waiter)
        }
        wifiChanged()
        return NetworkIdl.SetWifiEnabledReply()
    }

    override fun scan(params: NetworkIdl.ScanParams, call: CallContext): NetworkIdl.ScanReply {
        val wm = svc.getSystemService(WifiManager::class.java)
            ?: throw VarlinkError.unavailable("wifi")
        @Suppress("DEPRECATION")
        runCatching { wm.startScan() }
        val state = svc.wifiState()
        hub.publish { NetworkIdl.MonitorReply(NetworkIdl.Event(wifi = state)) }
        return NetworkIdl.ScanReply(accessPoints = state.accessPoints)
    }

    override fun connect(params: NetworkIdl.ConnectParams, call: CallContext): NetworkIdl.ConnectReply {
        val ssid = params.ssid.trim()
        if (ssid.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "ssid"))
        }
        if (svc.getSystemService(WifiManager::class.java) == null) {
            throw VarlinkError.unavailable("wifi")
        }
        val ok = svc.connectWifi(ssid, params.psk, params.security)
        wifiChanged()
        if (!ok) throw VarlinkError(NetworkIdl.ERROR_AUTHENTICATION_FAILED)
        return NetworkIdl.ConnectReply()
    }

    override fun disconnect(params: NetworkIdl.DisconnectParams, call: CallContext): NetworkIdl.DisconnectReply {
        val wm = svc.getSystemService(WifiManager::class.java)
            ?: throw VarlinkError.unavailable("wifi")
        @Suppress("DEPRECATION")
        runCatching { wm.disconnect() }
        wifiChanged()
        return NetworkIdl.DisconnectReply()
    }

    override fun forget(params: NetworkIdl.ForgetParams, call: CallContext): NetworkIdl.ForgetReply {
        val ssid = params.ssid.trim()
        if (ssid.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "ssid"))
        }
        if (svc.getSystemService(WifiManager::class.java) == null) {
            throw VarlinkError.unavailable("wifi")
        }
        val removed = svc.forgetWifi(ssid)
        wifiChanged()
        if (!removed) throw VarlinkError(NetworkIdl.ERROR_NOT_FOUND)
        return NetworkIdl.ForgetReply()
    }

    override fun getTethering(params: NetworkIdl.GetTetheringParams, call: CallContext): NetworkIdl.GetTetheringReply {
        val supported = mutableListOf<NetworkIdl.TetherMode>()
        if (svc.getSystemService(WifiManager::class.java) != null ||
            svc.packageManager.hasSystemFeature(PackageManager.FEATURE_WIFI)
        ) {
            supported.add(NetworkIdl.TetherMode.WIFI)
        }
        if (svc.getSystemService(TetheringManager::class.java) != null) {
            supported.add(NetworkIdl.TetherMode.USB)
        }
        if (svc.packageManager.hasSystemFeature(PackageManager.FEATURE_BLUETOOTH)) {
            supported.add(NetworkIdl.TetherMode.BLUETOOTH)
        }

        val enabled = mutableListOf<NetworkIdl.TetherMode>()
        if (svc.wifiHotspotActive()) {
            enabled.add(NetworkIdl.TetherMode.WIFI)
        }
        val tetheredIfaces = activeTetheredIfaces()
        if (tetheredIfaces.any { it.startsWith("usb") || it.startsWith("rndis") || it.startsWith("ncm") }) {
            enabled.add(NetworkIdl.TetherMode.USB)
        }
        if (tetheredIfaces.any { it.startsWith("bt-pan") || it.startsWith("bnep") }) {
            enabled.add(NetworkIdl.TetherMode.BLUETOOTH)
        }

        return NetworkIdl.GetTetheringReply(
            NetworkIdl.Tethering(
                enabled = enabled,
                supported = supported,
            ),
        )
    }

    override fun setTethering(params: NetworkIdl.SetTetheringParams, call: CallContext): NetworkIdl.SetTetheringReply {
        val tm = svc.getSystemService(TetheringManager::class.java)
            ?: throw VarlinkError.unavailable("tethering")
        val tetherType = when (params.mode) {
            NetworkIdl.TetherMode.WIFI -> TetheringManager.TETHERING_WIFI
            NetworkIdl.TetherMode.USB -> TetheringManager.TETHERING_USB
            NetworkIdl.TetherMode.BLUETOOTH -> TetheringManager.TETHERING_BLUETOOTH
        }
        if (params.enabled) {
            val latch = CountDownLatch(1)
            var errCode: Int? = null
            val req = TetheringManager.TetheringRequest.Builder(tetherType).build()
            tm.startTethering(
                req,
                svc.executor,
                object : TetheringManager.StartTetheringCallback {
                    override fun onTetheringStarted() {
                        latch.countDown()
                    }

                    override fun onTetheringFailed(error: Int) {
                        errCode = error
                        latch.countDown()
                    }
                },
            )
            if (!latch.await(8L, TimeUnit.SECONDS) || errCode != null) {
                throw VarlinkError.unavailable("tethering")
            }
        } else {
            tm.stopTethering(tetherType)
        }
        svc.executor.execute { wifiChanged() }
        return NetworkIdl.SetTetheringReply()
    }

    override fun monitor(
        params: NetworkIdl.MonitorParams,
        call: CallContext,
        emit: (NetworkIdl.MonitorReply) -> Boolean,
    ) {
        hub.stream(
            initial = {
                NetworkIdl.MonitorReply(
                    NetworkIdl.Event(
                        wifi = svc.wifiState(),
                        dnsServers = svc.dnsServers(),
                    ),
                )
            },
            emit = emit,
        )
    }

    override fun getHotspotConfig(
        params: NetworkIdl.GetHotspotConfigParams,
        call: CallContext,
    ): NetworkIdl.GetHotspotConfigReply {
        val wm = svc.getSystemService(WifiManager::class.java)
            ?: throw VarlinkError.unavailable("hotspot")
        val softAp = runCatching {
            wm.javaClass.getMethod("getSoftApConfiguration").invoke(wm)
        }.getOrNull() ?: throw VarlinkError.unavailable("hotspot")

        val ssid = readSoftApSsid(softAp)
        val passphrase = runCatching {
            softAp.javaClass.getMethod("getPassphrase").invoke(softAp) as? String
        }.getOrNull()
        val band = readSoftApBand(softAp)

        return NetworkIdl.GetHotspotConfigReply(
            NetworkIdl.HotspotConfig(
                ssid = ssid,
                passphrase = passphrase,
                band = band,
            ),
        )
    }

    override fun setHotspotConfig(
        params: NetworkIdl.SetHotspotConfigParams,
        call: CallContext,
    ): NetworkIdl.SetHotspotConfigReply {
        val ssid = params.config.ssid.trim()
        if (ssid.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "ssid"))
        }
        val wm = svc.getSystemService(WifiManager::class.java)
            ?: throw VarlinkError.unavailable("hotspot")

        val softApClass = runCatching {
            Class.forName("android.net.wifi.SoftApConfiguration")
        }.getOrNull() ?: throw VarlinkError.unavailable("hotspot")
        val builderClass = runCatching {
            Class.forName("android.net.wifi.SoftApConfiguration\$Builder")
        }.getOrNull() ?: throw VarlinkError.unavailable("hotspot")

        val existing = runCatching {
            wm.javaClass.getMethod("getSoftApConfiguration").invoke(wm)
        }.getOrNull()
        val builder = runCatching {
            if (existing != null) {
                builderClass.getConstructor(softApClass).newInstance(existing)
            } else {
                builderClass.getConstructor().newInstance()
            }
        }.getOrElse {
            runCatching { builderClass.getConstructor().newInstance() }.getOrNull()
                ?: throw VarlinkError.unavailable("hotspot")
        }

        applySoftApSsid(builder, builderClass, ssid)
        applySoftApPassphrase(builder, builderClass, params.config.passphrase, params.config.band)
        applySoftApBand(builder, builderClass, params.config.band)

        val built = try {
            builderClass.getMethod("build").invoke(builder)
        } catch (e: InvocationTargetException) {
            if (e.targetException is IllegalArgumentException) {
                throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "config"))
            }
            throw VarlinkError.unavailable("hotspot")
        } catch (_: Throwable) {
            throw VarlinkError.unavailable("hotspot")
        } ?: throw VarlinkError.unavailable("hotspot")

        val applied = runCatching {
            (wm.javaClass.getMethod("setSoftApConfiguration", softApClass).invoke(wm, built) as? Boolean) ?: true
        }.getOrDefault(false)
        if (!applied) throw VarlinkError.unavailable("hotspot")

        return NetworkIdl.SetHotspotConfigReply()
    }

    private fun readSoftApSsid(softAp: Any): String {
        val fromWifiSsid = runCatching {
            val wifiSsid = softAp.javaClass.getMethod("getWifiSsid").invoke(softAp) ?: return@runCatching null
            val bytes = wifiSsid.javaClass.getMethod("getBytes").invoke(wifiSsid) as? ByteArray ?: return@runCatching null
            String(bytes, Charsets.UTF_8)
        }.getOrNull()
        if (!fromWifiSsid.isNullOrEmpty()) return fromWifiSsid
        return runCatching {
            softAp.javaClass.getMethod("getSsid").invoke(softAp) as? String
        }.getOrNull().orEmpty()
    }

    private fun readSoftApBand(softAp: Any): NetworkIdl.HotspotConfigBand {
        val mask = runCatching {
            val bands = softAp.javaClass.getMethod("getBands").invoke(softAp) as? IntArray
            bands?.fold(0) { acc, b -> acc or b }
        }.getOrNull() ?: runCatching {
            softAp.javaClass.getMethod("getBand").invoke(softAp) as? Int
        }.getOrNull() ?: SOFT_AP_BAND_2GHZ

        return when {
            (mask and SOFT_AP_BAND_6GHZ) != 0 -> NetworkIdl.HotspotConfigBand.BAND_6GHZ
            (mask and SOFT_AP_BAND_5GHZ) != 0 -> NetworkIdl.HotspotConfigBand.BAND_5GHZ
            else -> NetworkIdl.HotspotConfigBand.BAND_2GHZ
        }
    }

    private fun applySoftApSsid(builder: Any, builderClass: Class<*>, ssid: String) {
        val appliedWifiSsid = runCatching {
            val wifiSsidClass = Class.forName("android.net.wifi.WifiSsid")
            val wifiSsid = wifiSsidClass.getMethod("fromBytes", ByteArray::class.java)
                .invoke(null, ssid.toByteArray(Charsets.UTF_8))
            builderClass.getMethod("setWifiSsid", wifiSsidClass).invoke(builder, wifiSsid)
            true
        }.getOrDefault(false)
        if (!appliedWifiSsid) {
            runCatching {
                builderClass.getMethod("setSsid", String::class.java).invoke(builder, ssid)
            }.onFailure {
                throw VarlinkError.unavailable("hotspot")
            }
        }
    }

    private fun applySoftApPassphrase(
        builder: Any,
        builderClass: Class<*>,
        passphrase: String?,
        band: NetworkIdl.HotspotConfigBand,
    ) {
        val method = runCatching {
            builderClass.getMethod("setPassphrase", String::class.java, Int::class.javaPrimitiveType)
        }.getOrNull() ?: throw VarlinkError.unavailable("hotspot")
        val security = when {
            passphrase.isNullOrEmpty() -> SOFT_AP_SECURITY_OPEN
            band == NetworkIdl.HotspotConfigBand.BAND_6GHZ -> SOFT_AP_SECURITY_WPA3_SAE
            else -> SOFT_AP_SECURITY_WPA2_PSK
        }
        val effectivePassphrase = if (passphrase.isNullOrEmpty()) null else passphrase
        try {
            method.invoke(builder, effectivePassphrase, security)
        } catch (e: InvocationTargetException) {
            if (e.targetException is IllegalArgumentException) {
                throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "passphrase"))
            }
            throw VarlinkError.unavailable("hotspot")
        } catch (_: Throwable) {
            throw VarlinkError.unavailable("hotspot")
        }
    }

    private fun applySoftApBand(builder: Any, builderClass: Class<*>, band: NetworkIdl.HotspotConfigBand) {
        val bandInt = when (band) {
            NetworkIdl.HotspotConfigBand.BAND_2GHZ -> SOFT_AP_BAND_2GHZ
            NetworkIdl.HotspotConfigBand.BAND_5GHZ -> SOFT_AP_BAND_5GHZ
            NetworkIdl.HotspotConfigBand.BAND_6GHZ -> SOFT_AP_BAND_6GHZ
        }
        val applied = runCatching {
            builderClass.getMethod("setBand", Int::class.javaPrimitiveType).invoke(builder, bandInt)
            true
        }.getOrDefault(false)
        if (!applied) {
            runCatching {
                builderClass.getMethod("setBands", IntArray::class.java).invoke(builder, intArrayOf(bandInt))
            }.onFailure {
                throw VarlinkError.unavailable("hotspot")
            }
        }
    }

    private fun activeTetheredIfaces(): List<String> {
        val cm = svc.getSystemService(ConnectivityManager::class.java) ?: return emptyList()
        return runCatching {
            val arr = cm.javaClass.getMethod("getTetheredIfaces").invoke(cm) as? Array<*>
            arr?.mapNotNull { it as? String } ?: emptyList()
        }.getOrDefault(emptyList())
    }

    companion object {
        private const val SOFT_AP_BAND_2GHZ = 1 shl 0
        private const val SOFT_AP_BAND_5GHZ = 1 shl 1
        private const val SOFT_AP_BAND_6GHZ = 1 shl 2
        private const val SOFT_AP_SECURITY_OPEN = 0
        private const val SOFT_AP_SECURITY_WPA2_PSK = 1
        private const val SOFT_AP_SECURITY_WPA3_SAE = 3
    }
}
