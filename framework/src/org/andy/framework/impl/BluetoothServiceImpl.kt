// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothProfile
import java.time.Duration
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.bluetoothState
import org.andy.framework.varlink.BluetoothIdl
import org.andy.framework.varlink.BluetoothService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class BluetoothServiceImpl(private val svc: AndyFrameworkService) : BluetoothService {
    val hub = EventHub<BluetoothIdl.MonitorReply>()

    fun changed() = hub.publish { BluetoothIdl.MonitorReply(BluetoothIdl.Event(svc.bluetoothState())) }

    @Suppress("DEPRECATION")
    override fun setPowered(params: BluetoothIdl.SetPoweredParams, call: CallContext): BluetoothIdl.SetPoweredReply {
        val a = adapter()
        if (params.powered) a.enable() else a.disable()
        changed()
        return BluetoothIdl.SetPoweredReply()
    }

    override fun monitor(
        params: BluetoothIdl.MonitorParams,
        call: CallContext,
        emit: (BluetoothIdl.MonitorReply) -> Boolean,
    ) {
        hub.stream(
            initial = { BluetoothIdl.MonitorReply(BluetoothIdl.Event(svc.bluetoothState())) },
            emit = emit,
        )
    }

    override fun setDiscovery(
        params: BluetoothIdl.SetDiscoveryParams,
        call: CallContext,
    ): BluetoothIdl.SetDiscoveryReply {
        val a = adapter()
        if (params.active) a.startDiscovery() else a.cancelDiscovery()
        changed()
        return BluetoothIdl.SetDiscoveryReply()
    }

    override fun setDiscoverable(
        params: BluetoothIdl.SetDiscoverableParams,
        call: CallContext,
    ): BluetoothIdl.SetDiscoverableReply {
        val a = adapter()
        val mode = if (params.discoverable) {
            BluetoothAdapter.SCAN_MODE_CONNECTABLE_DISCOVERABLE
        } else {
            BluetoothAdapter.SCAN_MODE_CONNECTABLE
        }
        val timeoutSec = params.timeoutSec?.coerceAtLeast(0L)
        if (params.discoverable && timeoutSec != null) {
            runCatching {
                a.javaClass.getMethod("setDiscoverableTimeout", Duration::class.java)
                    .invoke(a, Duration.ofSeconds(timeoutSec))
            }
        }
        val applied = runCatching {
            a.javaClass.getMethod("setScanMode", Int::class.javaPrimitiveType)
                .invoke(a, mode)
            true
        }.getOrDefault(false)
        if (!applied) {
            runCatching {
                a.javaClass.getMethod("setScanMode", Int::class.javaPrimitiveType, Long::class.javaPrimitiveType)
                    .invoke(a, mode, (timeoutSec ?: 120L) * 1000L)
            }
        }
        changed()
        return BluetoothIdl.SetDiscoverableReply()
    }

    override fun pair(params: BluetoothIdl.PairParams, call: CallContext): BluetoothIdl.PairReply {
        val dev = remoteDevice(adapter(), params.address)
        dev.createBond()
        changed()
        return BluetoothIdl.PairReply()
    }

    override fun cancelPairing(
        params: BluetoothIdl.CancelPairingParams,
        call: CallContext,
    ): BluetoothIdl.CancelPairingReply {
        val dev = remoteDevice(adapter(), params.address)
        runCatching { dev.javaClass.getMethod("cancelBondProcess").invoke(dev) }
        changed()
        return BluetoothIdl.CancelPairingReply()
    }

    override fun removeDevice(
        params: BluetoothIdl.RemoveDeviceParams,
        call: CallContext,
    ): BluetoothIdl.RemoveDeviceReply {
        val dev = remoteDevice(adapter(), params.address)
        runCatching { dev.javaClass.getMethod("removeBond").invoke(dev) }
        changed()
        return BluetoothIdl.RemoveDeviceReply()
    }

    override fun connect(params: BluetoothIdl.ConnectParams, call: CallContext): BluetoothIdl.ConnectReply {
        val a = adapter()
        val dev = remoteDevice(a, params.address)
        val profile = params.profile
        if (profile == null) {
            val direct = runCatching {
                dev.javaClass.getMethod("connect").invoke(dev)
                true
            }.getOrDefault(false)
            if (!direct) {
                for (p in BluetoothIdl.BtProfile.entries) {
                    toggleProfile(a, dev, profileConstant(p), connect = true)
                }
            }
        } else {
            toggleProfile(a, dev, profileConstant(profile), connect = true)
        }
        changed()
        return BluetoothIdl.ConnectReply()
    }

    override fun disconnect(params: BluetoothIdl.DisconnectParams, call: CallContext): BluetoothIdl.DisconnectReply {
        val a = adapter()
        val dev = remoteDevice(a, params.address)
        val profile = params.profile
        if (profile == null) {
            val direct = runCatching {
                dev.javaClass.getMethod("disconnect").invoke(dev)
                true
            }.getOrDefault(false)
            if (!direct) {
                for (p in BluetoothIdl.BtProfile.entries) {
                    toggleProfile(a, dev, profileConstant(p), connect = false)
                }
            }
        } else {
            toggleProfile(a, dev, profileConstant(profile), connect = false)
        }
        changed()
        return BluetoothIdl.DisconnectReply()
    }

    override fun setAlias(params: BluetoothIdl.SetAliasParams, call: CallContext): BluetoothIdl.SetAliasReply {
        val a = adapter()
        a.name = params.alias
        changed()
        return BluetoothIdl.SetAliasReply()
    }

    private fun adapter(): BluetoothAdapter =
        svc.getSystemService(BluetoothManager::class.java)?.adapter
            ?: throw VarlinkError.unavailable("bluetooth")

    private fun remoteDevice(adapter: BluetoothAdapter, address: String): BluetoothDevice {
        val norm = address.trim().uppercase()
        if (!BluetoothAdapter.checkBluetoothAddress(norm)) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "address"))
        }
        return adapter.getRemoteDevice(norm)
    }

    private fun profileConstant(profile: BluetoothIdl.BtProfile): Int = when (profile) {
        BluetoothIdl.BtProfile.A2DP -> BluetoothProfile.A2DP
        BluetoothIdl.BtProfile.HFP -> BluetoothProfile.HEADSET
        BluetoothIdl.BtProfile.HID -> PROFILE_HID_HOST
        BluetoothIdl.BtProfile.PAN -> PROFILE_PAN
        BluetoothIdl.BtProfile.LE_AUDIO -> BluetoothProfile.LE_AUDIO
    }

    private fun toggleProfile(adapter: BluetoothAdapter, device: BluetoothDevice, profileId: Int, connect: Boolean) {
        val latch = CountDownLatch(1)
        val timedOut = java.util.concurrent.atomic.AtomicBoolean(false)
        val proxyRef = java.util.concurrent.atomic.AtomicReference<BluetoothProfile?>(null)
        val listener = object : BluetoothProfile.ServiceListener {
            override fun onServiceConnected(profile: Int, proxy: BluetoothProfile) {
                if (timedOut.get()) {
                    runCatching { adapter.closeProfileProxy(profileId, proxy) }
                    return
                }
                proxyRef.set(proxy)
                latch.countDown()
            }

            override fun onServiceDisconnected(profile: Int) {}
        }
        val bound = runCatching { adapter.getProfileProxy(svc, listener, profileId) }.getOrDefault(false)
        if (!bound) return
        try {
            if (!latch.await(PROFILE_PROXY_TIMEOUT_MS, TimeUnit.MILLISECONDS)) {
                timedOut.set(true)
                return
            }
            val proxy = proxyRef.get() ?: return
            val methodName = if (connect) "connect" else "disconnect"
            runCatching {
                proxy.javaClass.getMethod(methodName, BluetoothDevice::class.java).invoke(proxy, device)
            }
        } finally {
            timedOut.set(true)
            proxyRef.getAndSet(null)?.let { runCatching { adapter.closeProfileProxy(profileId, it) } }
        }
    }

    companion object {
        private const val PROFILE_HID_HOST = 4
        private const val PROFILE_PAN = 5
        private const val PROFILE_PROXY_TIMEOUT_MS = 3_000L
    }
}
