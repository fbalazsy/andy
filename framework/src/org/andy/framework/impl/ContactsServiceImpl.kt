// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.provider.ContactsContract
import java.util.Locale
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.ContactsIdl
import org.andy.framework.varlink.ContactsService
import org.andy.framework.varlink.VarlinkError

class ContactsServiceImpl(private val svc: AndyFrameworkService) : ContactsService {
    private class Entry(
        val id: Long,
        var name: String,
        val phones: LinkedHashSet<String> = LinkedHashSet(),
        val emails: LinkedHashSet<String> = LinkedHashSet(),
    )

    override fun search(params: ContactsIdl.SearchParams, call: CallContext): ContactsIdl.SearchReply {
        val q = params.query.trim().lowercase(Locale.ROOT)
        val limit = (params.limit ?: 50L).coerceIn(1L, 500L).toInt()
        val entries = LinkedHashMap<Long, Entry>()

        try {
            val phoneProj = arrayOf(
                ContactsContract.CommonDataKinds.Phone.CONTACT_ID,
                ContactsContract.CommonDataKinds.Phone.DISPLAY_NAME,
                ContactsContract.CommonDataKinds.Phone.NUMBER,
            )
            svc.contentResolver.query(
                ContactsContract.CommonDataKinds.Phone.CONTENT_URI,
                phoneProj,
                null,
                null,
                "${ContactsContract.CommonDataKinds.Phone.DISPLAY_NAME} ASC",
            )?.use { c ->
                while (c.moveToNext()) {
                    val id = c.getLong(0)
                    val name = c.getString(1)?.trim().orEmpty()
                    val num = c.getString(2)?.trim().orEmpty()
                    val entry = entries.getOrPut(id) { Entry(id, name) }
                    if (entry.name.isEmpty() && name.isNotEmpty()) entry.name = name
                    if (num.isNotEmpty()) entry.phones.add(num)
                }
            }

            val emailProj = arrayOf(
                ContactsContract.CommonDataKinds.Email.CONTACT_ID,
                ContactsContract.CommonDataKinds.Email.DISPLAY_NAME,
                ContactsContract.CommonDataKinds.Email.ADDRESS,
            )
            svc.contentResolver.query(
                ContactsContract.CommonDataKinds.Email.CONTENT_URI,
                emailProj,
                null,
                null,
                "${ContactsContract.CommonDataKinds.Email.DISPLAY_NAME} ASC",
            )?.use { c ->
                while (c.moveToNext()) {
                    val id = c.getLong(0)
                    val name = c.getString(1)?.trim().orEmpty()
                    val addr = c.getString(2)?.trim().orEmpty()
                    val entry = entries.getOrPut(id) { Entry(id, name) }
                    if (entry.name.isEmpty() && name.isNotEmpty()) entry.name = name
                    if (addr.isNotEmpty()) entry.emails.add(addr)
                }
            }
        } catch (e: SecurityException) {
            throw VarlinkError.permissionDenied(e.message ?: "contacts permission denied")
        }

        val result = ArrayList<ContactsIdl.Contact>()
        for (e in entries.values) {
            if (result.size >= limit) break
            val matched = q.isEmpty() ||
                e.name.lowercase(Locale.ROOT).contains(q) ||
                e.phones.any { it.lowercase(Locale.ROOT).contains(q) } ||
                e.emails.any { it.lowercase(Locale.ROOT).contains(q) }
            if (matched) {
                result.add(
                    ContactsIdl.Contact(
                        id = e.id,
                        name = e.name,
                        phones = e.phones.toList(),
                        emails = e.emails.toList(),
                    ),
                )
            }
        }
        return ContactsIdl.SearchReply(result)
    }
}
