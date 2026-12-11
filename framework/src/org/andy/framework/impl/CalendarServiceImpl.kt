// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import android.content.ContentValues
import android.provider.CalendarContract
import java.util.TimeZone
import org.andy.framework.service.AndyFrameworkService
import org.andy.framework.varlink.CalendarIdl
import org.andy.framework.varlink.CalendarService
import org.andy.framework.varlink.CallContext
import org.andy.framework.varlink.VarlinkError

class CalendarServiceImpl(private val svc: AndyFrameworkService) : CalendarService {
    override fun list(params: CalendarIdl.ListParams, call: CallContext): CalendarIdl.ListReply {
        val clauses = mutableListOf<String>()
        val args = mutableListOf<String>()
        params.fromUsec?.let { fromUsec ->
            clauses.add("${CalendarContract.Events.DTSTART} >= ?")
            args.add((fromUsec / 1000L).toString())
        }
        params.toUsec?.let { toUsec ->
            clauses.add("${CalendarContract.Events.DTSTART} <= ?")
            args.add((toUsec / 1000L).toString())
        }
        val selection = clauses.takeIf { it.isNotEmpty() }?.joinToString(" AND ")
        val selectionArgs = args.takeIf { it.isNotEmpty() }?.toTypedArray()
        val projection = arrayOf(
            CalendarContract.Events._ID,
            CalendarContract.Events.TITLE,
            CalendarContract.Events.DTSTART,
            CalendarContract.Events.DTEND,
            CalendarContract.Events.ALL_DAY,
            CalendarContract.Events.EVENT_LOCATION,
        )
        val events = mutableListOf<CalendarIdl.Event>()
        runCatching {
            svc.contentResolver.query(
                CalendarContract.Events.CONTENT_URI,
                projection,
                selection,
                selectionArgs,
                "${CalendarContract.Events.DTSTART} ASC",
            )?.use { c ->
                while (c.moveToNext() && events.size < MAX_LIST_RESULTS) {
                    val startMs = c.getLong(2)
                    val endMs = if (c.isNull(3)) startMs else c.getLong(3)
                    events.add(
                        CalendarIdl.Event(
                            id = c.getLong(0),
                            title = c.getString(1) ?: "",
                            startUsec = startMs * 1000L,
                            endUsec = endMs * 1000L,
                            allDay = c.getInt(4) != 0,
                            location = c.getString(5)?.takeIf { it.isNotBlank() },
                        ),
                    )
                }
            }
        }
        return CalendarIdl.ListReply(events = events)
    }

    override fun create(params: CalendarIdl.CreateParams, call: CallContext): CalendarIdl.CreateReply {
        val startMs = params.startUsec / 1000L
        val endMs = params.endUsec?.let { it / 1000L } ?: (startMs + DEFAULT_DURATION_MS)
        val values = ContentValues().apply {
            put(CalendarContract.Events.CALENDAR_ID, defaultCalendarId())
            put(CalendarContract.Events.TITLE, params.title)
            put(CalendarContract.Events.DTSTART, startMs)
            put(CalendarContract.Events.DTEND, endMs)
            put(CalendarContract.Events.EVENT_TIMEZONE, TimeZone.getDefault().id)
        }
        val uri = runCatching {
            svc.contentResolver.insert(CalendarContract.Events.CONTENT_URI, values)
        }.getOrNull() ?: throw VarlinkError.unavailable("calendar")
        val id = uri.lastPathSegment?.toLongOrNull() ?: 0L
        return CalendarIdl.CreateReply(id = id)
    }

    private fun defaultCalendarId(): Long {
        runCatching {
            svc.contentResolver.query(
                CalendarContract.Calendars.CONTENT_URI,
                arrayOf(CalendarContract.Calendars._ID),
                "${CalendarContract.Calendars.VISIBLE} = 1",
                null,
                "${CalendarContract.Calendars.IS_PRIMARY} DESC",
            )?.use { c ->
                if (c.moveToFirst()) return c.getLong(0)
            }
        }
        return 1L
    }

    companion object {
        private const val MAX_LIST_RESULTS = 200
        private const val DEFAULT_DURATION_MS = 3_600_000L
    }
}
