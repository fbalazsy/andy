// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.hardware.usb.UsbManager
import android.hardware.usb.UsbPort
import android.hardware.usb.UsbPortStatus
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.UsbIdl
import org.andy.framework.varlink.UsbService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

/** Implements `org.andy.Usb` on top of Android's [UsbManager] and [UsbPort]. */
class UsbServiceImpl(private val svc: AndyFrameworkService) : UsbService {

    val hub = EventHub<UsbIdl.MonitorReply>()

    fun changed() {
        hub.publish { UsbIdl.MonitorReply(currentEvent()) }
    }

    override fun getPorts(params: UsbIdl.GetPortsParams, call: CallContext): UsbIdl.GetPortsReply =
        UsbIdl.GetPortsReply(ports = readPorts())

    override fun setPortRole(params: UsbIdl.SetPortRoleParams, call: CallContext): UsbIdl.SetPortRoleReply {
        val um = svc.getSystemService(UsbManager::class.java)
            ?: throw VarlinkError.unavailable("usb")
        val port = runCatching { um.ports }.getOrDefault(emptyList())
            .firstOrNull { it.id == params.portId }
            ?: throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "portId"))

        val status = runCatching { port.status }.getOrNull()
        val powerRole = params.powerRole?.let(::toAndroidPowerRole)
            ?: status?.currentPowerRole
            ?: UsbPortStatus.POWER_ROLE_NONE
        val dataRole = params.dataRole?.let(::toAndroidDataRole)
            ?: status?.currentDataRole
            ?: UsbPortStatus.DATA_ROLE_NONE

        runCatching { port.setRoles(powerRole, dataRole) }.onFailure { err ->
            if (err is IllegalArgumentException) {
                throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "role"))
            }
            throw VarlinkError.unavailable("usb")
        }
        changed()
        return UsbIdl.SetPortRoleReply()
    }

    override fun getGadgetFunctions(
        params: UsbIdl.GetGadgetFunctionsParams,
        call: CallContext,
    ): UsbIdl.GetGadgetFunctionsReply =
        UsbIdl.GetGadgetFunctionsReply(functions = readGadgetFunctions())

    override fun setGadgetFunctions(
        params: UsbIdl.SetGadgetFunctionsParams,
        call: CallContext,
    ): UsbIdl.SetGadgetFunctionsReply {
        val um = svc.getSystemService(UsbManager::class.java)
            ?: throw VarlinkError.unavailable("usb")
        val mask = functionsToMask(params.functions)
        runCatching {
            val method = um.javaClass.getMethod("setCurrentFunctions", Long::class.javaPrimitiveType)
            method.invoke(um, mask)
        }.onFailure {
            throw VarlinkError.unavailable("usb")
        }
        changed()
        return UsbIdl.SetGadgetFunctionsReply()
    }

    override fun monitor(
        params: UsbIdl.MonitorParams,
        call: CallContext,
        emit: (UsbIdl.MonitorReply) -> Boolean,
    ) {
        hub.stream(
            initial = { UsbIdl.MonitorReply(currentEvent()) },
            emit = emit,
        )
    }

    private fun currentEvent(): UsbIdl.Event = UsbIdl.Event(
        ports = readPorts(),
        functions = readGadgetFunctions(),
    )

    private fun readPorts(): List<UsbIdl.Port> {
        val um = svc.getSystemService(UsbManager::class.java) ?: return emptyList()
        val ports = runCatching { um.ports }.getOrDefault(emptyList())
        return ports.map(::toPort)
    }

    private fun toPort(port: UsbPort): UsbIdl.Port {
        val status = runCatching { port.status }.getOrNull()
        val connected = status?.isConnected == true
        val dataRole = mapDataRole(status?.currentDataRole)
        val powerRole = mapPowerRole(status?.currentPowerRole)
        val moisture = status?.contaminantDetectionStatus == UsbPortStatus.CONTAMINANT_DETECTION_DETECTED
        val dpAltMode = hasDisplayPortAltMode(status)
        return UsbIdl.Port(
            id = port.id,
            connected = connected,
            dataRole = dataRole,
            powerRole = powerRole,
            moistureDetected = moisture,
            displayPortAltMode = dpAltMode,
        )
    }

    private fun hasDisplayPortAltMode(status: UsbPortStatus?): Boolean {
        if (status == null) return false
        return runCatching {
            val info = status.javaClass.getMethod("getDisplayPortAltModeInfo").invoke(status)
                ?: return false
            val cls = info.javaClass
            val linkStatus = (cls.getMethod("getLinkTrainingStatus").invoke(info) as? Int) ?: 0
            val partnerStatus = (cls.getMethod("getPartnerSinkStatus").invoke(info) as? Int) ?: 0
            val lanes = (cls.getMethod("getNumLanes").invoke(info) as? Int) ?: 0
            linkStatus == DP_LINK_TRAINING_SUCCESS ||
                partnerStatus == DP_ALT_MODE_ENABLED ||
                lanes > 0
        }.getOrDefault(false)
    }

    private fun readGadgetFunctions(): List<UsbIdl.GadgetFunction> {
        val um = svc.getSystemService(UsbManager::class.java)
            ?: return listOf(UsbIdl.GadgetFunction.NONE)
        val mask = runCatching {
            val method = um.javaClass.getMethod("getCurrentFunctions")
            (method.invoke(um) as? Long) ?: 0L
        }.getOrDefault(0L)
        return maskToFunctions(mask)
    }

    private fun maskToFunctions(mask: Long): List<UsbIdl.GadgetFunction> {
        if (mask == 0L) return listOf(UsbIdl.GadgetFunction.NONE)
        val list = ArrayList<UsbIdl.GadgetFunction>()
        if ((mask and FUNC_MTP) != 0L) list.add(UsbIdl.GadgetFunction.MTP)
        if ((mask and FUNC_PTP) != 0L) list.add(UsbIdl.GadgetFunction.PTP)
        if ((mask and FUNC_RNDIS) != 0L) list.add(UsbIdl.GadgetFunction.RNDIS)
        if ((mask and FUNC_NCM) != 0L) list.add(UsbIdl.GadgetFunction.NCM)
        if ((mask and FUNC_MIDI) != 0L) list.add(UsbIdl.GadgetFunction.MIDI)
        if ((mask and FUNC_UVC) != 0L) list.add(UsbIdl.GadgetFunction.UVC)
        return if (list.isEmpty()) listOf(UsbIdl.GadgetFunction.NONE) else list
    }

    private fun functionsToMask(functions: List<UsbIdl.GadgetFunction>): Long {
        var mask = 0L
        for (fn in functions) {
            mask = mask or when (fn) {
                UsbIdl.GadgetFunction.NONE -> 0L
                UsbIdl.GadgetFunction.MTP -> FUNC_MTP
                UsbIdl.GadgetFunction.PTP -> FUNC_PTP
                UsbIdl.GadgetFunction.RNDIS -> FUNC_RNDIS
                UsbIdl.GadgetFunction.NCM -> FUNC_NCM
                UsbIdl.GadgetFunction.MIDI -> FUNC_MIDI
                UsbIdl.GadgetFunction.UVC -> FUNC_UVC
            }
        }
        return mask
    }

    private fun mapDataRole(role: Int?): UsbIdl.DataRole = when (role) {
        UsbPortStatus.DATA_ROLE_HOST -> UsbIdl.DataRole.HOST
        UsbPortStatus.DATA_ROLE_DEVICE -> UsbIdl.DataRole.DEVICE
        else -> UsbIdl.DataRole.NONE
    }

    private fun mapPowerRole(role: Int?): UsbIdl.PowerRole = when (role) {
        UsbPortStatus.POWER_ROLE_SOURCE -> UsbIdl.PowerRole.SOURCE
        UsbPortStatus.POWER_ROLE_SINK -> UsbIdl.PowerRole.SINK
        else -> UsbIdl.PowerRole.NONE
    }

    private fun toAndroidDataRole(role: UsbIdl.DataRole): Int = when (role) {
        UsbIdl.DataRole.NONE -> UsbPortStatus.DATA_ROLE_NONE
        UsbIdl.DataRole.HOST -> UsbPortStatus.DATA_ROLE_HOST
        UsbIdl.DataRole.DEVICE -> UsbPortStatus.DATA_ROLE_DEVICE
    }

    private fun toAndroidPowerRole(role: UsbIdl.PowerRole): Int = when (role) {
        UsbIdl.PowerRole.NONE -> UsbPortStatus.POWER_ROLE_NONE
        UsbIdl.PowerRole.SOURCE -> UsbPortStatus.POWER_ROLE_SOURCE
        UsbIdl.PowerRole.SINK -> UsbPortStatus.POWER_ROLE_SINK
    }

    companion object {
        private const val DP_LINK_TRAINING_SUCCESS = 1
        private const val DP_ALT_MODE_ENABLED = 3

        private val FUNC_MTP: Long = usbFunctionMask("FUNCTION_MTP", 1L shl 2)
        private val FUNC_PTP: Long = usbFunctionMask("FUNCTION_PTP", 1L shl 4)
        private val FUNC_RNDIS: Long = usbFunctionMask("FUNCTION_RNDIS", 1L shl 5)
        private val FUNC_MIDI: Long = usbFunctionMask("FUNCTION_MIDI", 1L shl 3)
        private val FUNC_UVC: Long = usbFunctionMask("FUNCTION_UVC", 1L shl 7)
        private val FUNC_NCM: Long = usbFunctionMask("FUNCTION_NCM", 1L shl 10)

        private fun usbFunctionMask(name: String, fallback: Long): Long = runCatching {
            UsbManager::class.java.getField(name).getLong(null)
        }.getOrDefault(fallback)
    }
}
