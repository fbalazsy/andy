// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.TetheringManager
import android.net.wifi.WifiManager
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

    fun wifiChanged() {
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

    override fun setWifiEnabled(params: NetworkIdl.SetWifiEnabledParams, call: CallContext): NetworkIdl.SetWifiEnabledReply {
        val wm = svc.getSystemService(WifiManager::class.java)
            ?: throw VarlinkError.unavailable("wifi")
        @Suppress("DEPRECATION")
        wm.setWifiEnabled(params.enabled)
        var waitedMs = 0
        while (wm.isWifiEnabled != params.enabled && waitedMs < 600) {
            runCatching { Thread.sleep(50L) }
            waitedMs += 50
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

    private fun activeTetheredIfaces(): List<String> {
        val cm = svc.getSystemService(ConnectivityManager::class.java) ?: return emptyList()
        return runCatching {
            val arr = cm.javaClass.getMethod("getTetheredIfaces").invoke(cm) as? Array<*>
            arr?.mapNotNull { it as? String } ?: emptyList()
        }.getOrDefault(emptyList())
    }
}
