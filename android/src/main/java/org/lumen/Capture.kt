package org.lumen

import android.graphics.SurfaceTexture
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodec.*
import android.media.MediaCodecInfo
import android.media.MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
import android.media.MediaCodecList
import android.media.MediaFormat
import android.media.MediaFormat.*
import android.opengl.EGL14
import android.opengl.EGL14.*
import android.opengl.EGLConfig
import android.opengl.EGLContext
import android.opengl.EGLExt
import android.opengl.EGLSurface
import android.opengl.GLES11Ext.GL_TEXTURE_EXTERNAL_OES
import android.opengl.GLES20.*
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY
import android.os.SystemClock.uptimeMillis
import android.util.Size
import android.view.Surface
import java.nio.ByteBuffer
import java.nio.ByteOrder

/** The sender of one connected viewer. All calls come from the capture's own two threads. */
internal interface Viewer {
    /** Bits per second, the highest bit asks for a key picture. Zero: the viewer is gone. */
    fun budget(): Int
    /** Sends one picture and returns when the network has taken it. */
    fun send(picture: ByteBuffer, key: Boolean): Boolean
    /** Whether a key picture is due although the screen is still. */
    fun waiting(overdue: Boolean): Boolean
    /** The phone was turned. Until the viewer has seen a picture in the new shape, a click would land somewhere else. */
    fun turned() = Unit
    /** The user of this phone ends the session. */
    fun end() = Unit
    /** The last call. */
    fun close() = Unit
}

/** The long side at most 1920, whole pairs of pixels. Wider text isn't worth the encoder's extra time. */
internal fun fit(width: Int, height: Int): Size {
    val scale = minOf(1.0, 1920.0 / maxOf(width, height))
    fun even(n: Int) = 2 * maxOf(1, Math.round(n * scale / 2).toInt())
    return Size(even(width), even(height))
}

/**
 * From the shared screen to the encoder. Android draws every change into a texture. Only the newest one goes on, and only
 * when the sender is free: an encoder that is fed directly queues up old pictures on a slow network.
 */
internal class Capture(private val display: VirtualDisplay, width: Int, height: Int, private val viewer: Viewer,
                       private val type: String = MIMETYPE_VIDEO_HEVC, private val failed: (Capture) -> Unit) {
    private val draw = Handler(HandlerThread("capture", THREAD_PRIORITY_URGENT_DISPLAY).apply { start() }.looper)
    private val sender = Handler(HandlerThread("sender", THREAD_PRIORITY_URGENT_DISPLAY).apply { start() }.looper)
    private var size = fit(width, height)
    private lateinit var texture: SurfaceTexture
    private lateinit var source: Surface
    private lateinit var config: EGLConfig
    private lateinit var context: EGLContext
    private val egl = eglGetDisplay(EGL_DEFAULT_DISPLAY)
    private var target: EGLSurface = EGL_NO_SURFACE
    private var stopped = false
    private var codec: MediaCodec? = null
    private var input: Surface? = null
    private var program = 0
    private val id = IntArray(1)
    private val matrix = FloatArray(16)
    private var arrived = 0
    private var fresh = false
    private var drawn = 0L
    private var clock = 0L
    private var busy = false
    private var submitted = 0L
    private var repeats = 0
    @Volatile private var sending = false
    private var bitrate = 0
    private var retry = 0L
    private var probe = 0L
    private var answers = false

    init { on { prepare(); open(); refresh() } }

    private fun guard(work: () -> Unit) = try { work() } catch (_: Exception) { failed(this) }
    private fun on(work: () -> Unit) = draw.post { guard(work) }

    /** The phone was turned: another shape, another encoder, the same share. */
    fun resize(width: Int, height: Int) = on {
        val next = fit(width, height)
        if (next == size || codec == null) return@on
        size = next
        viewer.turned() // Again with the first new picture: an old one still under way may lift this.
        fresh = false // And nothing is drawn again before that. The last picture has the old shape.
        drawn = 0
        repeats = 0
        close()
        open()
    }

    /** The display outlives this capture, and the next one may take it at once. */
    fun stop() {
        synchronized(display) {
            stopped = true
            display.surface = null
        }
        draw.post {
            close()
            eglMakeCurrent(egl, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT)
            if (::context.isInitialized) eglDestroyContext(egl, context)
            if (::texture.isInitialized) { source.release(); texture.release() }
            sender.post { viewer.close(); sender.looper.quit() }
            draw.looper.quit()
        }
    }

    private fun prepare() {
        check(eglInitialize(egl, IntArray(1), 0, IntArray(1), 0))
        val found = arrayOfNulls<EGLConfig>(1)
        val wanted = intArrayOf(EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGLExt.EGL_RECORDABLE_ANDROID, 1, EGL_NONE)
        check(eglChooseConfig(egl, wanted, 0, found, 0, 1, IntArray(1), 0))
        config = found[0]!!
        context = eglCreateContext(egl, config, EGL_NO_CONTEXT, intArrayOf(EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE), 0)
    }

    private fun shaders() {
        program = glCreateProgram()
        for ((type, code) in listOf(
            GL_VERTEX_SHADER to "attribute vec4 p; uniform mat4 m; varying vec2 t; void main() { gl_Position = p; t = (m * vec4(p.xy * 0.5 + 0.5, 0.0, 1.0)).xy; }",
            GL_FRAGMENT_SHADER to "#extension GL_OES_EGL_image_external : require\nprecision mediump float; varying vec2 t; uniform samplerExternalOES s; void main() { gl_FragColor = texture2D(s, t); }")) {
            val shader = glCreateShader(type)
            glShaderSource(shader, code)
            glCompileShader(shader)
            glAttachShader(program, shader)
        }
        glBindAttribLocation(program, 0, "p")
        glLinkProgram(program)
        glUseProgram(program)
        val corners = ByteBuffer.allocateDirect(32).order(ByteOrder.nativeOrder()).asFloatBuffer()
        corners.put(floatArrayOf(-1f, -1f, 1f, -1f, -1f, 1f, 1f, 1f)).position(0)
        // The graphics chip needs its own copy. Nothing would keep this one alive between two pictures.
        glGenBuffers(1, id, 0)
        glBindBuffer(GL_ARRAY_BUFFER, id[0])
        glBufferData(GL_ARRAY_BUFFER, 32, corners, GL_STATIC_DRAW)
        glVertexAttribPointer(0, 2, GL_FLOAT, false, 0, 0)
        glEnableVertexAttribArray(0)
        glGenTextures(1, id, 0)
        glBindTexture(GL_TEXTURE_EXTERNAL_OES, id[0])
        for (filter in listOf(GL_TEXTURE_MIN_FILTER, GL_TEXTURE_MAG_FILTER)) glTexParameteri(GL_TEXTURE_EXTERNAL_OES, filter, GL_LINEAR)
        check(glGetError() == GL_NO_ERROR)
    }

    private fun open() {
        bitrate = viewer.budget() and Int.MAX_VALUE
        if (bitrate == 0) return
        val encoder = encoder()
        synchronized(this) { codec = encoder }
        encoder.setCallback(output(encoder), sender)
        encoder.configure(format(encoder), null, null, CONFIGURE_FLAG_ENCODE)
        input = encoder.createInputSurface()
        encoder.start()
        target = eglCreateWindowSurface(egl, config, input, intArrayOf(EGL_NONE), 0)
        check(eglMakeCurrent(egl, target, target, context))
        if (program == 0) shaders()
        // A new one for each shape. A late picture in the old shape has nowhere to go.
        val old = if (::texture.isInitialized) texture to source else null
        val next = SurfaceTexture(id[0])
        next.setOnFrameAvailableListener({ if (next === texture) guard { arrived++; fresh = true; submit() } }, draw)
        next.setDefaultBufferSize(size.width, size.height)
        texture = next
        source = Surface(next)
        arrived = 0
        synchronized(display) {
            if (!stopped) {
                display.resize(size.width, size.height, 320)
                display.surface = source
            }
        }
        old?.run { second.release(); first.release() }
        busy = false
    }

    private fun close() {
        synchronized(this) {
            codec?.run {
                try { stop() } catch (_: IllegalStateException) { } // It had failed before.
                release()
            }
            codec = null
        }
        if (target != EGL_NO_SURFACE) eglMakeCurrent(egl, EGL_NO_SURFACE, EGL_NO_SURFACE, context).also { eglDestroySurface(egl, target) }
        target = EGL_NO_SURFACE
        input?.release()
        input = null
    }

    private fun encoder(): MediaCodec {
        val able = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { it.isEncoder && type in it.supportedTypes }
        return createByCodecName((able.firstOrNull { it.isHardwareAccelerated } ?: able.first()).name)
    }

    private fun format(encoder: MediaCodec) = createVideoFormat(type, size.width, size.height).apply {
        setInteger(KEY_COLOR_FORMAT, COLOR_FormatSurface)
        // The screen's own sRGB values, as every viewer reads them. Unnamed, Android would choose by the picture's size.
        setInteger(KEY_COLOR_STANDARD, COLOR_STANDARD_BT709)
        setInteger(KEY_COLOR_RANGE, COLOR_RANGE_LIMITED)
        setInteger(KEY_COLOR_TRANSFER, COLOR_TRANSFER_SDR_VIDEO)
        setInteger(KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
        setInteger(KEY_BIT_RATE, bitrate)
        setInteger(KEY_FRAME_RATE, 60)
        setInteger(KEY_I_FRAME_INTERVAL, 3600)
        setInteger(KEY_MAX_B_FRAMES, 0)
        setInteger(KEY_LATENCY, 0)
        setInteger(KEY_PRIORITY, 0)
        // Finer than that nobody sees. A newly opened app is out after 21 instead of 29 ms, at 8 Mbit/s after 28 instead of 46.
        for (limit in listOf(KEY_VIDEO_QP_MIN, KEY_VIDEO_QP_I_MIN, KEY_VIDEO_QP_P_MIN)) setInteger(limit, 24)
        // Measured on a phone: p95 7.5 ms with both, over 10 without.
        val rates = encoder.codecInfo.getCapabilitiesForType(type).videoCapabilities!!.getSupportedFrameRatesFor(size.width, size.height)
        setInteger(KEY_OPERATING_RATE, rates.upper.toInt())
        if (LOW_LATENCY in encoder.supportedVendorParameters) setInteger(LOW_LATENCY, 1)
    }

    private fun output(from: MediaCodec) = object : MediaCodec.Callback() {
        private var sets = ByteArray(0)
        private var first = true
        override fun onInputBufferAvailable(c: MediaCodec, i: Int) = Unit
        override fun onOutputFormatChanged(c: MediaCodec, f: MediaFormat) = Unit
        override fun onError(c: MediaCodec, e: CodecException) = failed(this@Capture)
        override fun onOutputBufferAvailable(c: MediaCodec, i: Int, info: BufferInfo) {
            sending = true
            try {
                val key = info.flags and BUFFER_FLAG_KEY_FRAME != 0
                val picture = copy(c, i, info, key) ?: return
                if (first) viewer.turned()
                first = false
                // False: the viewer has left. The share goes on without pictures.
                if (viewer.send(picture, key)) on { if (codec === from) sent() }
            } catch (_: IllegalStateException) { // It failed. onError follows.
            } finally { sending = false }
        }

        /** A turn or the end can take the encoder away while the network has a picture, but not during the copy. */
        private fun copy(c: MediaCodec, i: Int, info: BufferInfo, key: Boolean): ByteBuffer? = synchronized(this@Capture) {
            if (codec !== from) return null
            val data = c.getOutputBuffer(i)!!
            var picture: ByteBuffer? = null
            if (info.flags and BUFFER_FLAG_CODEC_CONFIG != 0) sets = ByteArray(info.size).also(data::get)
            // Every key picture carries its parameter sets, so that a viewer can start with it.
            else picture = ByteBuffer.allocateDirect(info.size + if (key) sets.size else 0).apply {
                if (key) put(sets)
                put(data).flip()
            }
            c.releaseOutputBuffer(i, false)
            picture
        }
    }

    private fun sent() {
        busy = false
        // One question whether the last picture arrived, never a loop of them.
        if (!answers) probe = uptimeMillis() + 500
        submit()
    }

    private val last = Runnable { guard(::submit) }

    private fun submit(again: Boolean = false, answer: Boolean = false) {
        if (busy || !fresh && !again) return
        // A phone shows up to 120 pictures a second. Every other one is enough, but the last one always goes.
        if (!again && uptimeMillis() < submitted + 10) { draw.postDelayed(last, 10); return }
        val budget = viewer.budget()
        val encoder = codec ?: return
        if (budget == 0) return
        val change = Bundle()
        if (budget and Int.MAX_VALUE != bitrate) { bitrate = budget and Int.MAX_VALUE; change.putInt(PARAMETER_KEY_VIDEO_BITRATE, bitrate) }
        if (budget < 0) change.putInt(PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
        if (!change.isEmpty) encoder.setParameters(change)
        while (arrived > 0) { texture.updateTexImage(); arrived-- }
        if (fresh) repeats = 5
        fresh = false
        busy = true
        submitted = uptimeMillis()
        probe = 0
        answers = answer
        texture.getTransformMatrix(matrix)
        glUniformMatrix4fv(glGetUniformLocation(program, "m"), 1, false, matrix, 0)
        glViewport(0, 0, size.width, size.height)
        glDrawArrays(GL_TRIANGLE_STRIP, 0, 4)
        // The encoder's clock leaves out the gaps. It would give the picture after a gap more bits, which then takes longer to
        // send and makes the next gap longer: 26 to 34 pictures a second on one phone instead of 52.
        val now = System.nanoTime()
        clock += minOf(now - drawn, 1_000_000_000 / 60)
        drawn = now
        EGLExt.eglPresentationTimeANDROID(egl, target, clock)
        check(eglSwapBuffers(egl, target))
    }

    /**
     * Nothing changes on the screen, but the last picture is drawn again: as a key picture when a loss was reported,
     * and a few times to get sharper. Never by the encoder itself, its repeats would wait in front of the next change.
     */
    private fun refresh() {
        val now = uptimeMillis()
        // The encoder swallowed one. Not sooner: behind a slow encoder another one would only queue up.
        if (busy && !sending && now > submitted + 1000) { busy = false; submit() }
        if (!busy && drawn != 0L && now >= retry) {
            val overdue = probe in 1..now
            if (overdue) probe = 0
            if (viewer.waiting(overdue)) { retry = now + 100; submit(true, overdue) }
        }
        if (!busy && repeats > 0 && now >= submitted + 100) { repeats--; submit(true) }
        draw.postDelayed({ on(::refresh) }, 33)
    }

    private companion object { const val LOW_LATENCY = "vendor.qti-ext-enc-low-latency.enable" }
}
