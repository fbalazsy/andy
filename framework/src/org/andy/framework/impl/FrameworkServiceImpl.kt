// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.FrameworkIdl
import org.andy.framework.varlink.FrameworkService
import org.andy.framework.varlink.VarlinkServer

class FrameworkServiceImpl(private val server: () -> VarlinkServer) : FrameworkService {
    override fun getInterfaces(params: FrameworkIdl.GetInterfacesParams, call: CallContext): FrameworkIdl.GetInterfacesReply =
        FrameworkIdl.GetInterfacesReply(server().interfaces())
}
