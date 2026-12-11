// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.provider.Settings
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicInteger
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.AndyImeBridgeService
import org.andy.framework.service.AndyVirtualWindowManager
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.InputIdl
import org.andy.framework.varlink.InputService
import org.andy.framework.varlink.Policy
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class InputServiceImpl(private val svc: AndyFrameworkService) : InputService {
    private data class VirtualInputDevice(
        val id: Int,
        val name: String,
        val kind: InputIdl.CreateDeviceParamsKind,
    )

    private val nextDeviceId = AtomicInteger(1)
    private val virtualDevices = ConcurrentHashMap<Int, VirtualInputDevice>()

    override fun typeText(params: InputIdl.TypeTextParams, call: CallContext): InputIdl.TypeTextReply {
        val pkg = params.`package`.trim()
        if (Policy.isProtected(pkg)) {
            throw VarlinkError.protectedPackage(pkg)
        }
        val ok = AndyImeBridgeService.commitUtf8(pkg, params.text) ||
            AndyVirtualWindowManager.typeTextOnPackageDisplay(svc, pkg, params.text)
        if (!ok) {
            throw VarlinkError.unavailable("no active input target for $pkg")
        }
        return InputIdl.TypeTextReply()
    }

    override fun createDevice(
        params: InputIdl.CreateDeviceParams,
        call: CallContext,
    ): InputIdl.CreateDeviceReply {
        val name = params.name.trim()
        if (name.isEmpty()) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "name"))
        }
        val id = nextDeviceId.getAndIncrement()
        virtualDevices[id] = VirtualInputDevice(id = id, name = name, kind = params.kind)
        return InputIdl.CreateDeviceReply(id = id.toLong())
    }

    override fun destroyDevice(
        params: InputIdl.DestroyDeviceParams,
        call: CallContext,
    ): InputIdl.DestroyDeviceReply {
        val id = params.id.toInt()
        if (params.id <= 0L || virtualDevices.remove(id) == null) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "id"))
        }
        return InputIdl.DestroyDeviceReply()
    }

    override fun setWakeGesture(params: InputIdl.SetWakeGestureParams, call: CallContext): InputIdl.SetWakeGestureReply {
        val key = when (params.gesture) {
            InputIdl.SetWakeGestureParamsGesture.SINGLE_TAP -> "doze_tap_gesture"
            InputIdl.SetWakeGestureParamsGesture.DOUBLE_TAP -> "doze_pulse_on_double_tap"
        }
        Settings.Secure.putInt(svc.contentResolver, key, if (params.enabled) 1 else 0)
        return InputIdl.SetWakeGestureReply()
    }
}
