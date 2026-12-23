package org.lumen

import android.graphics.ImageFormat
import android.hardware.HardwareBuffer
import android.hardware.SyncFence
import android.media.Image
import android.media.ImageReader
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.view.Choreographer
import android.view.Surface
import android.view.SurfaceControl
import android.view.SurfaceView
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ForkJoinPool

internal class Watching<T>(
    private var activity: Double,
    private val timing: () -> DoubleArray,
    private val drop: (T) -> Unit
) {
    private val frames = ArrayDeque<Pair<Double, T>>()
    private var measured = 0.0
    private var path = 0.0
    private var arrived = 0.0
    private var ticked = 0.0
    private var active = true
    val count get() = frames.size
    var watching = false
        private set
    var delay = 0.0
        private set
    var held = 0.0
        private set

    fun presented(time: Double, received: Double, held: Double) {
        if (time <= 0 || time < measured) return
        val sample = time - received - held
        path = if (time - measured < 0.15) 0.9 * path + 0.1 * sample else sample
        measured = time
    }

    fun target(now: Double): Double? {
        if (!active || now - activity < 3) return null
        val (audio, device) = timing()
        if (now - measured !in 0.0..0.15 || !(audio > 0 && audio <= 0.3 &&
            device > 0 && device <= 0.5 && path > 0 && path <= 0.1)) return 0.0
        return (audio + device - path).coerceIn(0.0, 0.3)
    }

    private fun reset() {
        watching = false
        delay = 0.0
    }

    fun idle(now: Double) = now - activity

    fun input(now: Double) {
        activity = now
        reset()
    }

    fun foreground(value: Boolean) {
        active = value
        if (!value) reset()
    }

    private fun stalled(now: Double) = now - arrived >= 1 || now - ticked >= 1

    fun append(now: Double, picture: T) {
        if (watching) {
            if (stalled(now)) reset()
        } else if ((target(now) ?: 0.0) > 0) {
            watching = true
            ticked = now
        }
        if (!watching) clear()
        if (count == 20) drop(frames.removeLast().second)
        frames.addLast(now to picture)
        arrived = now
    }

    fun tick(now: Double): T? {
        if (watching) {
            val goal = target(now)
            if (goal == null || stalled(now)) reset() else {
                val step = (now - ticked).coerceIn(0.0, 1.0 / 60) * 0.02
                ticked = now
                if (now - arrived < 0.1) delay += (goal - delay).coerceIn(-step, step)
            }
        }
        val index = frames.indexOfLast { it.first <= now - delay }
        if (index < 0) return null
        repeat(index) { drop(frames.removeFirst().second) }
        val (arrival, picture) = frames.removeFirst()
        held = if (watching) now - arrival else 0.0
        return picture
    }

    fun clear() {
        while (frames.isNotEmpty()) drop(frames.removeFirst().second)
    }
}

private fun now() = System.nanoTime() / 1e9
private const val FAST = 32767 // As fast as it can. On the S25+ 120 and 240 change nothing.

internal fun hardwareDecoder(format: MediaFormat,
    codecs: Array<MediaCodecInfo> = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos): MediaCodecInfo? {
    val hevc = MediaFormat.MIMETYPE_VIDEO_HEVC
    return codecs.asSequence()
        .filter { !it.isEncoder && it.isHardwareAccelerated && !it.isSoftwareOnly && hevc in it.supportedTypes }
        .filter { it.getCapabilitiesForType(hevc).isFormatSupported(format) }
        .maxByOrNull { it.getCapabilitiesForType(hevc).isFeatureSupported(FEATURE_LowLatency) }
}

class Video(
    view: SurfaceView, private val width: Int, private val height: Int, timing: () -> DoubleArray,
    private val decoded: (Int, Boolean) -> Unit, private val visible: () -> Unit,
    private val failed: (Int) -> Unit
) : MediaCodec.Callback(), Choreographer.FrameCallback {
    private class Picture(val image: Image, val received: Double)
    private val history = Watching<Picture>(now(), timing) { it.image.close() }
    // Pictures have a thread of their own. The main thread holds back messages while a redraw is pending, so a moving finger would delay them.
    private val thread = HandlerThread("Video", Process.THREAD_PRIORITY_URGENT_DISPLAY).apply { start() }
    private val own = Handler(thread.looper)
    private val clock by lazy { Choreographer.getInstance() }
    private val fences = ForkJoinPool.commonPool()
    private val pending = ConcurrentHashMap<Int, Double>()
    private val packets = ArrayDeque<Pair<Int, ByteArray>>()
    private val slots = ArrayDeque<Int>()
    private lateinit var codec: MediaCodec
    private lateinit var layer: SurfaceControl
    private lateinit var reader: ImageReader
    private var newest = 0u
    private var scheduled = false
    private var shown = false
    @Volatile private var closed = false
    var decoderEvidence = ""
        private set
    // Full clock saves 4 ms a picture, and a whole refresh of the display after a pause. It costs about 1 W, so it ends
    // ten seconds after the last touch or key.
    private var fast = true
    private val calm = object : Runnable {
        override fun run() = guard {
            val left = 10 - history.idle(now())
            if (left > 0) own.postDelayed(this, (left * 1000).toLong() + 1) else hurry(false)
        }
    }

    init {
        var failure = 14
        try {
            foreground(view.hasWindowFocus() && view.isShown)
            val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_HEVC, width, height)
            val decoder = hardwareDecoder(format)
            if (decoder == null) failure = 16
            checkNotNull(decoder)
            val advertised = decoder.getCapabilitiesForType(MediaFormat.MIMETYPE_VIDEO_HEVC).isFeatureSupported(FEATURE_LowLatency)
            decoderEvidence = decoder.name + if (advertised) " low-latency advertised" else " low-latency not advertised"
            format.setInteger(MediaFormat.KEY_PRIORITY, 0)
            format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            format.setInteger(MediaFormat.KEY_ALLOW_FRAME_DROP, 0)
            format.setInteger(MediaFormat.KEY_OPERATING_RATE, FAST)
            codec = MediaCodec.createByCodecName(decoder.name)
            val vendor = "vendor.qti-ext-dec-low-latency.enable"
            if (vendor in codec.supportedVendorParameters) format.setInteger(vendor, 1)
            check(view.surfaceControl.isValid)
            layer = SurfaceControl.Builder().setParent(view.surfaceControl).setName("Lumen").build()
            // Hold decoded images, never the codec's limited output slots.
            reader = ImageReader.newInstance(width, height, ImageFormat.PRIVATE, 24,
                HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE or HardwareBuffer.USAGE_COMPOSER_OVERLAY)
            reader.setOnImageAvailableListener({ guard { receive() } }, own)
            codec.setCallback(this, own)
            codec.configure(format, reader.surface, null, 0)
            codec.start()
            verify(codec.inputFormat)
            own.post(calm)
        } catch (_: Exception) {
            own.post { abort(failure) }
        }
    }

    @Synchronized fun submit(id: Int, bytes: ByteArray): Boolean {
        if (closed || pending.size >= 8 || bytes.isEmpty() || pending.putIfAbsent(id, now()) != null) return false
        own.post { guard { packets.addLast(id to bytes); feed() } }
        own.postDelayed({ if (pending.containsKey(id)) abort() }, 1000)
        return true
    }

    private fun feed() {
        while (slots.isNotEmpty() && packets.isNotEmpty()) {
            val slot = slots.removeFirst()
            val (id, bytes) = packets.removeFirst()
            codec.getInputBuffer(slot)!!.put(bytes)
            codec.queueInputBuffer(slot, 0, bytes.size, id.toUInt().toLong(), 0)
        }
    }

    override fun onInputBufferAvailable(codec: MediaCodec, index: Int) = guard {
        slots.addLast(index)
        feed()
    }

    override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) = guard {
        if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) codec.releaseOutputBuffer(index, false)
        else {
            val id = info.presentationTimeUs.toInt()
            check(pending.containsKey(id))
            if (info.size > 0) codec.releaseOutputBuffer(index, info.presentationTimeUs * 1000)
            else {
                codec.releaseOutputBuffer(index, false)
                pending.remove(id)
                decoded(id, false)
            }
        }
    }

    private fun verify(format: MediaFormat) {
        if (format.containsKey(MediaFormat.KEY_LOW_LATENCY) && format.getInteger(MediaFormat.KEY_LOW_LATENCY) != 1)
            decoderEvidence += " low-latency request ignored"
    }

    override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) = guard { verify(format) }

    override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) = abort()

    private fun receive() {
        val image = reader.acquireNextImage() ?: return
        val crop = image.cropRect
        check(crop.width() == width && crop.height() == height)
        val id = (image.timestamp / 1000).toInt()
        val received = checkNotNull(pending.remove(id))
        decoded(id, true)
        if (closed) return
        if (id.toUInt() <= newest) return image.close()
        newest = id.toUInt()
        history.append(now(), Picture(image, received))
        if (history.watching) schedule() else show()
    }

    private fun show() { history.tick(now())?.let { present(it, history.held) } }

    fun input() { own.post { guard {
        history.input(now())
        if (!fast) { hurry(true); own.postDelayed(calm, 10_000) }
    } } }
    fun foreground(active: Boolean) { own.post { history.foreground(active) } }

    private fun hurry(on: Boolean) {
        fast = on
        codec.setParameters(Bundle().apply { putInt(MediaFormat.KEY_OPERATING_RATE, if (on) FAST else 60) })
    }

    private fun schedule() {
        if (!scheduled) clock.postFrameCallback(this)
        scheduled = true
    }

    override fun doFrame(frameTimeNanos: Long) = guard {
        scheduled = false
        show()
        if (history.watching) schedule()
    }

    private fun present(picture: Picture, held: Double) {
        val image = picture.image
        val crop = image.cropRect
        SurfaceControl.Transaction().use { tx ->
            tx.setVisibility(layer, true).setLayer(layer, 1)
                .setCrop(layer, crop).setPosition(layer, -crop.left.toFloat(), -crop.top.toFloat())
                .setDataSpace(layer, image.dataSpace)
                .setFrameRate(layer, 120f, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
            image.hardwareBuffer!!.use { buffer ->
                image.fence.use { acquire ->
                    tx.setBuffer(layer, buffer, acquire) { release ->
                        fences.execute {
                            release?.use { if (it.isValid) it.awaitForever() }
                            own.post { if (!closed) image.close() }
                        }
                    }
                }
            }
            tx.addTransactionCompletedListener(fences) { stats ->
                if (stats.latchTimeNanos > 0) {
                    val time = stats.presentFence?.use {
                        if (it.isValid && it.awaitForever()) it.signalTime else null
                    } ?: SyncFence.SIGNAL_TIME_INVALID
                    own.post {
                        if (!closed) {
                            if (time > 0 && time != SyncFence.SIGNAL_TIME_PENDING)
                                history.presented(time / 1e9, picture.received, held)
                            if (!shown) {
                                shown = true
                                visible()
                            }
                        }
                    }
                }
            }
            tx.apply()
        }
    }

    private inline fun guard(work: () -> Unit) {
        if (!closed) try { work() } catch (_: Exception) { abort() }
    }

    private fun abort(reason: Int = 14) {
        if (closed) return
        closed = true
        failed(reason)
    }

    /** The last picture can stay on screen until [clear]. */
    fun close(keep: Boolean = false) {
        if (!thread.isAlive) return
        synchronized(this) { closed = true }
        own.removeCallbacksAndMessages(null)
        own.post {
            clock.removeFrameCallback(this)
            if (::codec.isInitialized) codec.release()
            history.clear()
            if (::reader.isInitialized) reader.close()
            thread.quit()
        }
        thread.join() // From here on nothing uses the layer or the session.
        if (!keep) clear()
        pending.keys.forEach { decoded(it, false) }
        pending.clear()
    }

    fun clear() {
        if (!::layer.isInitialized || !layer.isValid) return
        SurfaceControl.Transaction().use { it.reparent(layer, null).apply() }
        layer.release()
    }
}
