// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.os.Environment
import java.io.File
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.StorageIdl
import org.andy.framework.varlink.StorageService
import org.andy.framework.varlink.VarlinkError
import org.json.JSONObject

class StorageServiceImpl : StorageService {
    @Volatile
    var mountPoint: String? = null
        private set

    override fun mount(params: StorageIdl.MountParams, call: CallContext): StorageIdl.MountReply {
        val state = runCatching { Environment.getExternalStorageState() }.getOrNull()
        if (state != null && state != Environment.MEDIA_MOUNTED && state != Environment.MEDIA_MOUNTED_READ_ONLY) {
            throw VarlinkError.unavailable("storage")
        }
        val canonical = resolvePrimaryMountPoint()
            ?: throw VarlinkError.unavailable("storage")
        mountPoint = canonical.path
        return StorageIdl.MountReply()
    }

    @Suppress("OVERRIDE_DEPRECATION")
    override fun list(params: StorageIdl.ListParams, call: CallContext): StorageIdl.ListReply {
        val dir = resolveAllowedFile(params.path, allowRootDefault = true)
            ?: throw VarlinkError.permissionDenied("path denied: ${params.path}")
        if (!dir.exists() || !dir.isDirectory) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "path"))
        }
        val entries = dir.listFiles()
            ?.sortedBy { it.name }
            ?.map { f ->
                StorageIdl.Entry(
                    name = f.name,
                    directory = f.isDirectory,
                    size = if (f.isFile) f.length() else 0L,
                    modifiedUsec = f.lastModified() * 1000L,
                )
            }
            ?: emptyList()
        return StorageIdl.ListReply(entries = entries)
    }

    @Suppress("OVERRIDE_DEPRECATION")
    override fun read(params: StorageIdl.ReadParams, call: CallContext): StorageIdl.ReadReply {
        val file = resolveAllowedFile(params.path)
            ?: throw VarlinkError.permissionDenied("path denied: ${params.path}")
        if (!file.exists() || !file.isFile) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "path"))
        }
        if (file.length() > MAX_READ_BYTES) {
            throw VarlinkError("org.varlink.service.InvalidParameter", JSONObject().put("parameter", "path"))
        }
        val content = runCatching { file.readText(Charsets.UTF_8) }.getOrElse { e ->
            throw VarlinkError.unavailable(e.message ?: "read failed")
        }
        return StorageIdl.ReadReply(content = content)
    }

    @Suppress("OVERRIDE_DEPRECATION")
    override fun write(params: StorageIdl.WriteParams, call: CallContext): StorageIdl.WriteReply {
        val file = resolveAllowedFile(params.path)
            ?: throw VarlinkError.permissionDenied("path denied: ${params.path}")
        runCatching {
            file.parentFile?.mkdirs()
            file.writeText(params.content, Charsets.UTF_8)
        }.onFailure { e ->
            throw VarlinkError.unavailable(e.message ?: "write failed")
        }
        return StorageIdl.WriteReply()
    }

    companion object {
        private const val PRIMARY_ROOT = "/storage/emulated/0"
        private const val MAX_READ_BYTES = 768 * 1024L

        @Suppress("DEPRECATION")
        internal fun resolvePrimaryMountPoint(): File? {
            val candidates = listOfNotNull(
                runCatching { Environment.getExternalStorageDirectory() }.getOrNull(),
                File(PRIMARY_ROOT),
                File("/sdcard"),
            )
            for (candidate in candidates) {
                val canonical = runCatching { candidate.canonicalFile }.getOrNull() ?: continue
                if (canonical.exists() && canonical.isDirectory) {
                    return canonical
                }
            }
            return null
        }

        internal fun resolveAllowedFile(rawPath: String, allowRootDefault: Boolean = false): File? {
            if (rawPath.contains('\u0000')) return null
            val trimmed = rawPath.trim()
            val candidate = when {
                trimmed.isEmpty() || trimmed == "/" -> if (allowRootDefault) File(PRIMARY_ROOT) else return null
                trimmed.startsWith("/") -> File(trimmed)
                else -> File(PRIMARY_ROOT, trimmed)
            }
            val canonical = runCatching { candidate.canonicalFile }.getOrNull() ?: return null
            val allowedRoots = listOfNotNull(
                runCatching { File(PRIMARY_ROOT).canonicalPath }.getOrNull(),
                runCatching { File("/sdcard").canonicalPath }.getOrNull(),
                runCatching { File("/data/media/0").canonicalPath }.getOrNull(),
                PRIMARY_ROOT,
                "/sdcard",
                "/data/media/0",
            ).distinct()
            val p = canonical.path
            val matchedRoot = allowedRoots.firstOrNull { root -> p == root || p.startsWith("$root/") }
                ?: return null
            val rel = p.removePrefix(matchedRoot).trimStart('/')
            if (rel == "Android/data" || rel.startsWith("Android/data/") ||
                rel == "Android/obb" || rel.startsWith("Android/obb/")
            ) {
                return null
            }
            return canonical
        }
    }
}
