// SPDX-License-Identifier: MIT
package org.andy.framework.impl

import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.LinkedBlockingDeque

/**
 * Fan-out of state changes to the Varlink `Monitor` calls of one interface.
 *
 * Every subscriber owns a bounded queue that is drained on the subscriber's
 * own connection thread, so a slow client never blocks the Android callback
 * that publishes the change. When the queue is full the oldest change is
 * dropped; each event carries full state, so a dropped event loses nothing
 * that a later one does not repeat.
 */
class EventHub<T : Any>(private val capacity: Int = 64) {
    private class Subscriber(capacity: Int) {
        val queue = LinkedBlockingDeque<Any>(capacity)
    }

    private object Closed

    private val subscribers = CopyOnWriteArrayList<Subscriber>()

    val hasSubscribers: Boolean get() = subscribers.isNotEmpty()

    fun publish(event: T) {
        for (s in subscribers) offer(s, event)
    }

    /** Publishes the value of [build] only when somebody is listening. */
    fun publish(build: () -> T) {
        if (subscribers.isNotEmpty()) publish(build())
    }

    /**
     * Streams to one Monitor caller: [initial] first, then every published
     * change, until [emit] returns false (the client went away) or [close]
     * is called. [onSubscribed] runs once the initial reply went out.
     */
    fun stream(initial: () -> T, emit: (T) -> Boolean, onSubscribed: () -> Unit = {}) {
        val s = Subscriber(capacity)
        subscribers.add(s)
        try {
            if (!emit(initial())) return
            onSubscribed()
            while (true) {
                val e = s.queue.take()
                if (e === Closed) return
                @Suppress("UNCHECKED_CAST")
                if (!emit(e as T)) return
            }
        } finally {
            subscribers.remove(s)
        }
    }

    /** Ends every running stream. */
    fun close() {
        for (s in subscribers) {
            s.queue.clear()
            s.queue.offer(Closed)
        }
    }

    private fun offer(s: Subscriber, e: Any) {
        while (!s.queue.offerLast(e)) s.queue.pollFirst()
    }
}
