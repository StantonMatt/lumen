package org.lumen

interface Callbacks {
    fun bind(fd: Int, protocol: Int): Int
    fun event(kind: Int, seq: Int, bytes: ByteArray): Int
}

object Native {
    init { System.loadLibrary("lumen_jni") }

    external fun start(op: Int, name: String, local: ByteArray, remote: ByteArray,
                       credentials: ByteArray, offer: ByteArray, callbacks: Callbacks): Long
    // The main thread owns active handles and sends input. Decoder feedback comes from the picture thread, which ends before its handle does.
    external fun send(handle: Long, kind: Int, a: Int, b: Int, c: Int): Int
    external fun copy(handle: Long, text: ByteArray): Int
    external fun audio(handle: Long): Boolean
    external fun delays(handle: Long): DoubleArray
    /** A landscape from client/faces.h: six colours and the place of the sun, then a line for each layer with its colour, how much of it, and its path. */
    external fun face(face: Int): String
    // Transfer ownership to the shutdown executor after the last call on main.
    external fun stop(handle: Long)
}

/** Called on the host's worker, one at a time. */
interface HostCallbacks {
    fun bind(fd: Int, protocol: Int): Int
    fun event(kind: Int, seq: Int, bytes: ByteArray): Int
    fun connected(media: Long, node: ByteArray)
}

/** This phone as a host. */
object Host {
    init { System.loadLibrary("lumen_jni") }

    external fun start(local: ByteArray, tunnel: Int, width: Int, height: Int, input: Boolean,
                       key: ByteArray, grants: ByteArray, callbacks: HostCallbacks): Long
    external fun tunnel(handle: Long, index: Int): Boolean
    external fun shape(handle: Long, width: Int, height: Int, input: Boolean)
    external fun answer(handle: Long, request: Int, allow: Boolean)
    external fun remove(handle: Long, node: String): Boolean
    // Joins the worker. No callback after it returns, so never call it from one.
    external fun stop(handle: Long)

    // One viewer's media, from connected until release.
    external fun budget(media: Long): Int
    external fun waiting(media: Long, overdue: Boolean): Boolean
    external fun turned(media: Long)
    external fun send(media: Long, picture: java.nio.ByteBuffer, size: Int, key: Boolean): Boolean
    /** The user ends the session here. The viewer hears that and doesn't come back by itself. */
    external fun end(media: Long)
    external fun release(media: Long)
}
