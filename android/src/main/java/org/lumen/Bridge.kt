package org.lumen

interface Callbacks {
    fun bind(fd: Int, protocol: Int): Int
    fun event(kind: Int, seq: Int, bytes: ByteArray): Int
}

object Native {
    init { System.loadLibrary("lumen_jni") }

    external fun start(op: Int, name: String, local: ByteArray, remote: ByteArray,
                       credentials: ByteArray, offer: ByteArray, callbacks: Callbacks): Long
    // Main thread owns active handles and serializes input and decoder feedback.
    external fun send(handle: Long, kind: Int, a: Int, b: Int, c: Int): Int
    external fun copy(handle: Long, text: ByteArray): Int
    external fun audio(handle: Long): Boolean
    external fun delays(handle: Long): DoubleArray
    // Transfer ownership to the shutdown executor after the last call on main.
    external fun stop(handle: Long)
}
