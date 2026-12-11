// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.service.hardware
import org.andy.framework.service.security
import org.andy.framework.service.snapshot
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.SystemIdl
import org.andy.framework.varlink.SystemService

class SystemServiceImpl(private val svc: AndyFrameworkService) : SystemService {
    override fun getHardware(params: SystemIdl.GetHardwareParams, call: CallContext): SystemIdl.GetHardwareReply =
        SystemIdl.GetHardwareReply(hardware = svc.hardware())

    override fun getSecurity(params: SystemIdl.GetSecurityParams, call: CallContext): SystemIdl.GetSecurityReply =
        SystemIdl.GetSecurityReply(security = svc.security())

    override fun getSnapshot(params: SystemIdl.GetSnapshotParams, call: CallContext): SystemIdl.GetSnapshotReply =
        SystemIdl.GetSnapshotReply(snapshot = svc.snapshot())

    override fun tailAudit(params: SystemIdl.TailAuditParams, call: CallContext): SystemIdl.TailAuditReply {
        val limit = (params.limit ?: 50L).coerceIn(1L, 256L).toInt()
        return SystemIdl.TailAuditReply(entries = svc.audit.tail(limit))
    }
}
