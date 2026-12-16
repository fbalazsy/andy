// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothClass
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothProfile
import android.os.SystemClock
import java.time.Duration
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.BluetoothIdl
import org.andy.framework.varlink.BluetoothService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class BluetoothServiceImpl(private val svc: AndyFrameworkService) : BluetoothService {
    private data class DiscoveredEntry(
        val address: String,
        val name: String,
        val rssi: Int?,
        val deviceClass: Int?,
        val lastSeenMs: Long,
    )

    val hub = EventHub<BluetoothIdl.MonitorReply>()

    private val discovered = ConcurrentHashMap<String, DiscoveredEntry>()
    private val connectedAddresses = ConcurrentHashMap.newKeySet<String>()
    private val agentActive = AtomicBoolean(false)
    private val coalescedChangeScheduled = AtomicBoolean(false)

    private val pendingBonds = ConcurrentHashMap<String, CompletableFuture<Int>>()
    private val pendingConnects = ConcurrentHashMap<String, CompletableFuture<Boolean>>()
    private val pendingDisconnects = ConcurrentHashMap<String, CompletableFuture<Boolean>>()
    private val pendingRemovals = ConcurrentHashMap<String, CompletableFuture<Boolean>>()

    fun isAgentActive(): Boolean = agentActive.get()

    fun changed() = hub.publish { BluetoothIdl.MonitorReply(BluetoothIdl.Event(snapshotState())) }

    private fun scheduleCoalescedChanged() {
        if (!coalescedChangeScheduled.compareAndSet(false, true)) return
        svc.postDelayedEvent(RSSI_COALESCE_MS) {
            coalescedChangeScheduled.set(false)
            changed()
        }
    }

    fun onAdapterStateChanged(state: Int) {
        if (state == BluetoothAdapter.STATE_OFF || state == BluetoothAdapter.STATE_TURNING_OFF) {
            discovered.clear()
            connectedAddresses.clear()
            pendingBonds.values.forEach { it.complete(BOND_RESULT_FAILED) }
            pendingBonds.clear()
            pendingConnects.values.forEach { it.complete(false) }
            pendingConnects.clear()
            pendingDisconnects.values.forEach { it.complete(true) }
            pendingDisconnects.clear()
            pendingRemovals.values.forEach { it.complete(false) }
            pendingRemovals.clear()
        }
        changed()
    }

    fun onDeviceFound(
        device: BluetoothDevice,
        rssi: Short?,
        extraName: String?,
        extraClass: BluetoothClass?,
    ) {
        val addr = device.address?.trim()?.uppercase() ?: return
        if (!BluetoothAdapter.checkBluetoothAddress(addr)) return
        val devName = extraName?.trim()?.takeIf { it.isNotEmpty() }
            ?: runCatching { device.name }.getOrNull()?.trim()?.takeIf { it.isNotEmpty() }
        val devClass = extraClass?.deviceClass?.takeIf { it > 0 }
            ?: runCatching { device.bluetoothClass?.deviceClass }.getOrNull()?.takeIf { it > 0 }
        val rssiVal = rssi?.takeIf { it != Short.MIN_VALUE }?.toInt()
        val now = SystemClock.elapsedRealtime()
        val prev = discovered[addr]
        val mergedName = devName ?: prev?.name.orEmpty()
        val mergedClass = devClass ?: prev?.deviceClass
        val mergedRssi = rssiVal ?: prev?.rssi
        discovered[addr] = DiscoveredEntry(
            address = addr,
            name = mergedName,
            rssi = mergedRssi,
            deviceClass = mergedClass,
            lastSeenMs = now,
        )
        val structuralChange = prev == null ||
            (prev.name.isEmpty() && mergedName.isNotEmpty()) ||
            (prev.deviceClass == null && mergedClass != null)
        if (structuralChange) {
            changed()
        } else if (prev.rssi != mergedRssi) {
            scheduleCoalescedChanged()
        }
    }

    fun onDeviceNameChanged(device: BluetoothDevice, extraName: String?) {
        val addr = device.address?.trim()?.uppercase() ?: return
        val name = extraName?.trim()?.takeIf { it.isNotEmpty() }
            ?: runCatching { device.name }.getOrNull()?.trim()?.takeIf { it.isNotEmpty() }
            ?: return
        discovered.computeIfPresent(addr) { _, prev ->
            prev.copy(name = name, lastSeenMs = SystemClock.elapsedRealtime())
        }
        changed()
    }

    fun onBondStateChanged(device: BluetoothDevice, state: Int, prevState: Int) {
        val addr = device.address?.trim()?.uppercase() ?: return
        when (state) {
            BluetoothDevice.BOND_BONDED -> {
                pendingBonds.remove(addr)?.complete(BluetoothDevice.BOND_BONDED)
            }
            BluetoothDevice.BOND_NONE -> {
                if (prevState == BluetoothDevice.BOND_BONDING) {
                    pendingBonds.remove(addr)?.complete(BluetoothDevice.BOND_NONE)
                }
                pendingRemovals.remove(addr)?.complete(true)
            }
        }
        changed()
    }

    fun onConnectionChanged(device: BluetoothDevice?, connected: Boolean) {
        val addr = device?.address?.trim()?.uppercase()
        if (addr != null) {
            if (connected) {
                connectedAddresses.add(addr)
                pendingConnects.remove(addr)?.complete(true)
            } else {
                connectedAddresses.remove(addr)
                pendingDisconnects.remove(addr)?.complete(true)
            }
        }
        changed()
    }

    fun onPairingRequest(device: BluetoothDevice, variantCode: Int, passkey: Int) {
        val addr = device.address?.trim()?.uppercase() ?: return
        val variant = when (variantCode) {
            PAIRING_VARIANT_PIN, PAIRING_VARIANT_PIN_16_DIGITS -> BluetoothIdl.PairingVariant.PIN
            PAIRING_VARIANT_PASSKEY -> BluetoothIdl.PairingVariant.PASSKEY
            PAIRING_VARIANT_PASSKEY_CONFIRMATION -> BluetoothIdl.PairingVariant.CONFIRM
            PAIRING_VARIANT_CONSENT -> BluetoothIdl.PairingVariant.CONSENT
            PAIRING_VARIANT_DISPLAY_PASSKEY -> BluetoothIdl.PairingVariant.DISPLAY_PASSKEY
            PAIRING_VARIANT_DISPLAY_PIN -> BluetoothIdl.PairingVariant.DISPLAY_PIN
            else -> BluetoothIdl.PairingVariant.CONSENT
        }
        val keyOpt = if (passkey >= 0 && (
                variant == BluetoothIdl.PairingVariant.CONFIRM ||
                variant == BluetoothIdl.PairingVariant.DISPLAY_PASSKEY ||
                variant == BluetoothIdl.PairingVariant.DISPLAY_PIN
            )
        ) {
            passkey.toLong()
        } else {
            null
        }
        // Make sure the device is present in the state snapshot before the agent receives the prompt.
        discovered.putIfAbsent(
            addr,
            DiscoveredEntry(
                address = addr,
                name = runCatching { device.name }.getOrNull()?.trim().orEmpty(),
                rssi = null,
                deviceClass = runCatching { device.bluetoothClass?.deviceClass }.getOrNull()?.takeIf { it > 0 },
                lastSeenMs = SystemClock.elapsedRealtime(),
            ),
        )
        val req = BluetoothIdl.PairingRequest(address = addr, variant = variant, passkey = keyOpt)
        hub.publish {
            BluetoothIdl.MonitorReply(
                BluetoothIdl.Event(
                    state = snapshotState(),
                    pairingRequest = req,
                ),
            )
        }
    }

    fun snapshotState(): BluetoothIdl.State {
        val adapter = runCatching { svc.getSystemService(BluetoothManager::class.java)?.adapter }.getOrNull()
        val powered = runCatching { adapter?.isEnabled == true }.getOrDefault(false)
        val name = runCatching { adapter?.name }.getOrNull()?.takeIf { it.isNotBlank() } ?: "andy"
        if (!powered || adapter == null) {
            return BluetoothIdl.State(
                powered = false,
                name = name,
                address = BLUETOOTH_PUBLIC_ADDRESS,
                discovering = false,
                discoverable = false,
                devices = emptyList(),
            )
        }

        val now = SystemClock.elapsedRealtime()
        val bonded = runCatching { adapter.bondedDevices ?: emptySet() }.getOrDefault(emptySet())
        val bondedAddrs = HashSet<String>(bonded.size)
        val byAddress = LinkedHashMap<String, BluetoothIdl.Device>()

        for (dev in bonded) {
            val addr = dev.address?.trim()?.uppercase() ?: continue
            bondedAddrs.add(addr)
            val cached = discovered[addr]
            byAddress[addr] = buildDevice(dev, paired = true, cached = cached)
        }

        val staleKeys = ArrayList<String>()
        for ((addr, entry) in discovered) {
            if (addr in bondedAddrs) continue
            if (now - entry.lastSeenMs > DISCOVERED_TTL_MS) {
                staleKeys.add(addr)
                continue
            }
            val dev = runCatching { adapter.getRemoteDevice(addr) }.getOrNull()
            byAddress[addr] = if (dev != null) {
                buildDevice(dev, paired = false, cached = entry)
            } else {
                BluetoothIdl.Device(
                    address = addr,
                    name = entry.name,
                    alias = null,
                    paired = false,
                    connected = addr in connectedAddresses,
                    batteryPercent = null,
                    rssi = entry.rssi?.toLong(),
                    deviceClass = entry.deviceClass?.toLong(),
                    appearance = null,
                    uuids = null,
                )
            }
        }
        for (k in staleKeys) discovered.remove(k)

        val discoverable = runCatching {
            adapter.scanMode == BluetoothAdapter.SCAN_MODE_CONNECTABLE_DISCOVERABLE
        }.getOrDefault(false)

        return BluetoothIdl.State(
            powered = true,
            name = name,
            address = BLUETOOTH_PUBLIC_ADDRESS,
            discovering = runCatching { adapter.isDiscovering }.getOrDefault(false),
            discoverable = discoverable,
            devices = byAddress.values.toList(),
        )
    }

    private fun buildDevice(
        dev: BluetoothDevice,
        paired: Boolean,
        cached: DiscoveredEntry?,
    ): BluetoothIdl.Device {
        val addr = dev.address?.trim()?.uppercase().orEmpty()
        val rawName = runCatching { dev.name }.getOrNull()?.trim().orEmpty()
        val name = if (rawName.isNotEmpty()) rawName else cached?.name.orEmpty()
        val rawAlias = runCatching {
            dev.javaClass.getMethod("getAlias").invoke(dev) as? String
        }.getOrNull()?.trim()
        val alias = rawAlias?.takeIf { it.isNotEmpty() && it != name && !it.equals(addr, ignoreCase = true) }
        val connected = isDeviceConnected(dev, addr)
        val battery = deviceBatteryPercent(dev)
        val cod = runCatching { dev.bluetoothClass?.deviceClass }.getOrNull()?.takeIf { it > 0 }
            ?: cached?.deviceClass
        val uuids = runCatching { dev.uuids?.map { it.uuid.toString() } }.getOrNull()?.takeIf { it.isNotEmpty() }
        return BluetoothIdl.Device(
            address = addr,
            name = name,
            alias = alias,
            paired = paired,
            connected = connected,
            batteryPercent = battery,
            rssi = cached?.rssi?.toLong(),
            deviceClass = cod?.toLong(),
            appearance = null,
            uuids = uuids,
        )
    }

    private fun isDeviceConnected(dev: BluetoothDevice, addr: String): Boolean {
        val hidden = runCatching {
            dev.javaClass.getMethod("isConnected").invoke(dev) as? Boolean
        }.getOrNull()
        if (hidden != null) return hidden
        return addr in connectedAddresses
    }

    private fun deviceBatteryPercent(dev: BluetoothDevice): Long? {
        val level = runCatching {
            dev.javaClass.getMethod("getBatteryLevel").invoke(dev) as? Int
        }.getOrNull() ?: return null
        return if (level in 0..100) level.toLong() else null
    }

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
            initial = { BluetoothIdl.MonitorReply(BluetoothIdl.Event(snapshotState())) },
            emit = emit,
        )
    }

    override fun setDiscovery(
        params: BluetoothIdl.SetDiscoveryParams,
        call: CallContext,
    ): BluetoothIdl.SetDiscoveryReply {
        val a = adapter()
        if (params.active) {
            if (!a.isEnabled) throw VarlinkError(BluetoothIdl.ERROR_NOT_READY, JSONObject())
            if (!a.isDiscovering) a.startDiscovery()
        } else {
            if (a.isDiscovering) a.cancelDiscovery()
        }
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
        val a = adapter()
        if (!a.isEnabled) throw VarlinkError(BluetoothIdl.ERROR_NOT_READY, JSONObject())
        val dev = remoteDevice(a, params.address)
        val addr = dev.address.uppercase()
        if (dev.bondState == BluetoothDevice.BOND_BONDED) {
            changed()
            return BluetoothIdl.PairReply()
        }
        runCatching { if (a.isDiscovering) a.cancelDiscovery() }
        val waiter = CompletableFuture<Int>()
        pendingBonds[addr]?.complete(BOND_RESULT_CANCELED)
        pendingBonds[addr] = waiter
        try {
            val started = dev.bondState == BluetoothDevice.BOND_BONDING || dev.createBond()
            if (!started && dev.bondState == BluetoothDevice.BOND_NONE) {
                throw VarlinkError(BluetoothIdl.ERROR_PAIR_FAILED, JSONObject().put("reason", "createBond refused"))
            }
            if (dev.bondState == BluetoothDevice.BOND_BONDED) {
                changed()
                return BluetoothIdl.PairReply()
            }
            val result = try {
                waiter.get(BOND_TIMEOUT_SEC, TimeUnit.SECONDS)
            } catch (_: TimeoutException) {
                if (dev.bondState == BluetoothDevice.BOND_BONDED) {
                    BluetoothDevice.BOND_BONDED
                } else {
                    throw VarlinkError(BluetoothIdl.ERROR_AUTHENTICATION_TIMEOUT, JSONObject())
                }
            }
            when (result) {
                BluetoothDevice.BOND_BONDED -> {
                    changed()
                    return BluetoothIdl.PairReply()
                }
                BOND_RESULT_CANCELED -> {
                    throw VarlinkError(BluetoothIdl.ERROR_AUTHENTICATION_CANCELED, JSONObject())
                }
                else -> {
                    throw VarlinkError(BluetoothIdl.ERROR_PAIR_FAILED, JSONObject().put("reason", "bonding failed"))
                }
            }
        } finally {
            pendingBonds.remove(addr, waiter)
        }
    }

    override fun cancelPairing(
        params: BluetoothIdl.CancelPairingParams,
        call: CallContext,
    ): BluetoothIdl.CancelPairingReply {
        val dev = remoteDevice(adapter(), params.address)
        val addr = dev.address.uppercase()
        pendingBonds.remove(addr)?.complete(BOND_RESULT_CANCELED)
        runCatching { dev.javaClass.getMethod("cancelBondProcess").invoke(dev) }
        changed()
        return BluetoothIdl.CancelPairingReply()
    }

    override fun removeDevice(
        params: BluetoothIdl.RemoveDeviceParams,
        call: CallContext,
    ): BluetoothIdl.RemoveDeviceReply {
        val dev = remoteDevice(adapter(), params.address)
        val addr = dev.address.uppercase()
        discovered.remove(addr)
        connectedAddresses.remove(addr)
        if (dev.bondState != BluetoothDevice.BOND_NONE) {
            val waiter = CompletableFuture<Boolean>()
            pendingRemovals[addr] = waiter
            try {
                runCatching { dev.javaClass.getMethod("removeBond").invoke(dev) }
                runCatching { waiter.get(REMOVE_TIMEOUT_MS, TimeUnit.MILLISECONDS) }
            } finally {
                pendingRemovals.remove(addr, waiter)
            }
        }
        changed()
        return BluetoothIdl.RemoveDeviceReply()
    }

    override fun connect(params: BluetoothIdl.ConnectParams, call: CallContext): BluetoothIdl.ConnectReply {
        val a = adapter()
        if (!a.isEnabled) throw VarlinkError(BluetoothIdl.ERROR_NOT_READY, JSONObject())
        val dev = remoteDevice(a, params.address)
        val addr = dev.address.uppercase()
        if (isDeviceConnected(dev, addr)) {
            changed()
            return BluetoothIdl.ConnectReply()
        }
        runCatching { if (a.isDiscovering) a.cancelDiscovery() }
        val waiter = CompletableFuture<Boolean>()
        pendingConnects[addr] = waiter
        try {
            val profile = params.profile
            if (profile == null) {
                val allProfilesOk = invokeAllProfiles(a, dev, connect = true)
                val directOk = allProfilesOk || invokeDirectDeviceToggle(dev, connect = true)
                if (!directOk) {
                    for (p in BluetoothIdl.BtProfile.entries) {
                        toggleProfile(a, dev, profileConstant(p), connect = true)
                    }
                }
            } else {
                toggleProfile(a, dev, profileConstant(profile), connect = true)
            }
            if (isDeviceConnected(dev, addr)) {
                changed()
                return BluetoothIdl.ConnectReply()
            }
            val ok = runCatching { waiter.get(CONNECT_TIMEOUT_MS, TimeUnit.MILLISECONDS) }.getOrDefault(false)
            if (!ok && !isDeviceConnected(dev, addr)) {
                throw VarlinkError(
                    BluetoothIdl.ERROR_CONNECTION_FAILED,
                    JSONObject().put("reason", "br-connection-page-timeout"),
                )
            }
            changed()
            return BluetoothIdl.ConnectReply()
        } finally {
            pendingConnects.remove(addr, waiter)
        }
    }

    override fun disconnect(params: BluetoothIdl.DisconnectParams, call: CallContext): BluetoothIdl.DisconnectReply {
        val a = adapter()
        val dev = remoteDevice(a, params.address)
        val addr = dev.address.uppercase()
        val waiter = CompletableFuture<Boolean>()
        pendingDisconnects[addr] = waiter
        try {
            val profile = params.profile
            if (profile == null) {
                val allProfilesOk = invokeAllProfiles(a, dev, connect = false)
                val directOk = allProfilesOk || invokeDirectDeviceToggle(dev, connect = false)
                if (!directOk) {
                    for (p in BluetoothIdl.BtProfile.entries) {
                        toggleProfile(a, dev, profileConstant(p), connect = false)
                    }
                }
            } else {
                toggleProfile(a, dev, profileConstant(profile), connect = false)
            }
            if (isDeviceConnected(dev, addr)) {
                runCatching { waiter.get(DISCONNECT_TIMEOUT_MS, TimeUnit.MILLISECONDS) }
            }
            connectedAddresses.remove(addr)
            changed()
            return BluetoothIdl.DisconnectReply()
        } finally {
            pendingDisconnects.remove(addr, waiter)
        }
    }

    override fun setAlias(params: BluetoothIdl.SetAliasParams, call: CallContext): BluetoothIdl.SetAliasReply {
        val a = adapter()
        a.name = params.alias
        changed()
        return BluetoothIdl.SetAliasReply()
    }

    override fun setDeviceAlias(
        params: BluetoothIdl.SetDeviceAliasParams,
        call: CallContext,
    ): BluetoothIdl.SetDeviceAliasReply {
        val dev = remoteDevice(adapter(), params.address)
        runCatching {
            dev.javaClass.getMethod("setAlias", String::class.java).invoke(dev, params.alias)
        }
        changed()
        return BluetoothIdl.SetDeviceAliasReply()
    }

    override fun setAgentActive(
        params: BluetoothIdl.SetAgentActiveParams,
        call: CallContext,
    ): BluetoothIdl.SetAgentActiveReply {
        agentActive.set(params.active)
        return BluetoothIdl.SetAgentActiveReply()
    }

    override fun replyPairing(
        params: BluetoothIdl.ReplyPairingParams,
        call: CallContext,
    ): BluetoothIdl.ReplyPairingReply {
        val dev = remoteDevice(adapter(), params.address)
        if (!params.accept) {
            runCatching { dev.setPairingConfirmation(false) }
            runCatching { dev.javaClass.getMethod("cancelBondProcess").invoke(dev) }
            return BluetoothIdl.ReplyPairingReply()
        }
        when {
            params.pin != null -> {
                runCatching { dev.setPin(params.pin.toByteArray(Charsets.UTF_8)) }
            }
            params.passkey != null -> {
                val applied = runCatching {
                    dev.javaClass.getMethod("setPasskey", Int::class.javaPrimitiveType)
                        .invoke(dev, params.passkey.toInt()) as? Boolean
                }.getOrNull() ?: false
                if (!applied) {
                    val formatted = String.format("%06d", params.passkey.coerceIn(0L, 999999L))
                    runCatching { dev.setPin(formatted.toByteArray(Charsets.UTF_8)) }
                }
            }
            else -> {
                runCatching { dev.setPairingConfirmation(true) }
            }
        }
        return BluetoothIdl.ReplyPairingReply()
    }

    private fun invokeAllProfiles(adapter: BluetoothAdapter, device: BluetoothDevice, connect: Boolean): Boolean {
        val methodName = if (connect) "connectAllEnabledProfiles" else "disconnectAllEnabledProfiles"
        return runCatching {
            val res = adapter.javaClass.getMethod(methodName, BluetoothDevice::class.java).invoke(adapter, device)
            when (res) {
                is Int -> res == 0
                is Boolean -> res
                else -> true
            }
        }.getOrDefault(false)
    }

    private fun invokeDirectDeviceToggle(device: BluetoothDevice, connect: Boolean): Boolean {
        val methodName = if (connect) "connect" else "disconnect"
        return runCatching {
            val res = device.javaClass.getMethod(methodName).invoke(device)
            when (res) {
                is Int -> res == 0
                is Boolean -> res
                else -> true
            }
        }.getOrDefault(false)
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
        val timedOut = AtomicBoolean(false)
        val proxyRef = AtomicReference<BluetoothProfile?>(null)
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
        /** Locally administered placeholder; the adapter address is not exposed to the session. */
        private const val BLUETOOTH_PUBLIC_ADDRESS = "02:00:00:00:00:01"
        private const val PROFILE_HID_HOST = 4
        private const val PROFILE_PAN = 5
        private const val PROFILE_PROXY_TIMEOUT_MS = 3_000L
        private const val DISCOVERED_TTL_MS = 60_000L
        private const val RSSI_COALESCE_MS = 500L
        private const val BOND_TIMEOUT_SEC = 60L
        private const val CONNECT_TIMEOUT_MS = 15_000L
        private const val DISCONNECT_TIMEOUT_MS = 5_000L
        private const val REMOVE_TIMEOUT_MS = 3_000L
        private const val BOND_RESULT_CANCELED = -1
        private const val BOND_RESULT_FAILED = -2

        private const val PAIRING_VARIANT_PIN = 0
        private const val PAIRING_VARIANT_PASSKEY = 1
        private const val PAIRING_VARIANT_PASSKEY_CONFIRMATION = 2
        private const val PAIRING_VARIANT_CONSENT = 3
        private const val PAIRING_VARIANT_DISPLAY_PASSKEY = 4
        private const val PAIRING_VARIANT_DISPLAY_PIN = 5
        private const val PAIRING_VARIANT_PIN_16_DIGITS = 7
    }
}
