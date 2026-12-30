package org.lumen

import android.content.Intent
import android.graphics.Rect
import android.media.MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency
import android.media.MediaCodecList
import android.media.MediaFormat
import android.media.MediaFormat.MIMETYPE_VIDEO_HEVC
import android.os.SystemClock.uptimeMillis
import android.util.Base64
import android.util.Log
import android.view.Choreographer
import android.view.SurfaceView
import android.view.ViewGroup
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CompletableFuture
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeUnit.MILLISECONDS
import java.util.concurrent.TimeUnit.SECONDS
import org.junit.Test

class WatchingTest {
    @Test fun preferAdvertisedHardwareAndRejectSoftwareOnly() {
        val format = MediaFormat.createVideoFormat(MIMETYPE_VIDEO_HEVC, 320, 180)
        val codecs = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
        val software = codecs.filter { it.isSoftwareOnly || !it.isHardwareAccelerated }
        check(hardwareDecoder(format, software.toTypedArray()) == null)
        val eligible = codecs.filter {
            !it.isEncoder && it !in software && MIMETYPE_VIDEO_HEVC in it.supportedTypes &&
                it.getCapabilitiesForType(MIMETYPE_VIDEO_HEVC).isFormatSupported(format)
        }
        fun lowLatency(codec: android.media.MediaCodecInfo) =
            codec.getCapabilitiesForType(MIMETYPE_VIDEO_HEVC).isFeatureSupported(FEATURE_LowLatency)
        val selected = hardwareDecoder(format, codecs)
        if (eligible.isEmpty()) return check(selected == null)
        check(selected in eligible && lowLatency(checkNotNull(selected)) == eligible.any(::lowLatency))
        for (device in eligible) check(hardwareDecoder(format, (software + device).toTypedArray()) == device)
        Log.i("Watching", "selected=${selected!!.name} advertised=${lowLatency(selected)} software-only rejected")
    }

    /** One red picture of 320 by 180. */
    private val red = Base64.decode("AAAAAUABDAH//wFgAAADAJAAAAMAAAMAPJKAkAAAAAFCAQEBYAAAAwCQAAADAAADADygCggLn3lkqSTK8BaAgAAAAwCAAAAeBAAAAAFEAcFxoxIAAAEoAa8LWWaI+xL/+IS+RQN7+cPjp0od6KIRY8qqOFYFUKkt+uCTAAADAE4AAFcAAAMAAAMAAC9g", Base64.DEFAULT)

    /** The decoder starts on the pictures' own thread, so meanwhile anything can happen to the page. */
    @Test fun aSessionCanEndOrFailWhileItsDecoderStarts() {
        val runner = InstrumentationRegistry.getInstrumentation()
        val activity = runner.startActivitySync(Intent(runner.targetContext, Main::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        fun main(block: () -> Unit) = runner.runOnMainSync(block)
        fun until(what: String, ready: () -> Boolean) {
            val end = uptimeMillis() + 15_000
            while (!ready()) { check(uptimeMillis() < end) { what }; Thread.sleep(5) }
        }
        fun threads() = Thread.getAllStackTraces().keys.count { it.name == "Video" }
        lateinit var view: SurfaceView
        fun page() {
            main { view = SurfaceView(activity); activity.setContentView(view) }
            until("no surface") { view.holder.surface.isValid }
        }
        val failures = LinkedBlockingQueue<Int>()
        val shown = LinkedBlockingQueue<Unit>()
        fun video(w: Int = 320, h: Int = 180) = Video(view, w, h, { doubleArrayOf(0.0, 0.0) }, { Rect(0, 0, w, h) }, { _, tx -> tx.apply() }, { _, _ -> },
            { shown.add(Unit) }, { failures.add(it) })
        try {
            page()
            // Closed at once, in the middle and just after.
            for (wait in listOf(0L, 1, 3, 10, 30, 100, 300)) {
                lateinit var video: Video
                main { video = video(); check(video.submit(1, red)) }
                Thread.sleep(wait)
                main { video.close() }
                check(failures.isEmpty()) { "$wait: ${failures.peek()}" }
            }
            // The surface goes first.
            for (wait in listOf(0L, 3, 30)) {
                lateinit var video: Video
                main { video = video() }
                Thread.sleep(wait)
                main { (view.parent as ViewGroup).removeView(view) }
                until("the surface stays") { !view.holder.surface.isValid }
                main { video.close() }
                page()
            }
            failures.clear() // It may have noticed the loss itself. The session is over either way.
            // No decoder for this, and no surface at all: one message each.
            for ((reason, make) in listOf(16 to { video(64_000, 64_000) }, 14 to { view = SurfaceView(activity); video() })) {
                lateinit var video: Video
                main { video = make() }
                check(failures.poll(15, SECONDS) == reason)
                Thread.sleep(200)
                check(failures.isEmpty())
                main { video.close() }
            }
            // After all that a session works, and takes a picture in the same moment it begins.
            page()
            shown.clear()
            lateinit var video: Video
            main { video = video(); check(video.submit(1, red)) }
            for (i in 2..200) if (shown.poll(50, MILLISECONDS) != null) break else video.submit(i, red)
            check(failures.isEmpty()) { "${failures.peek()}" }
            main { video.close() }
            until("a thread is left") { threads() == 0 }
        } finally { activity.finish() }
    }

    @Test fun realVsyncSwitchesToSyncThenInputRestoresNewest() {
        for (codec in MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos) {
            if (codec.isEncoder || MIMETYPE_VIDEO_HEVC !in codec.supportedTypes) continue
            val caps = codec.getCapabilitiesForType(MIMETYPE_VIDEO_HEVC)
            Log.i("Watching", "${codec.name} advertised low latency=${caps.isFeatureSupported(FEATURE_LowLatency)}")
        }
        val result = CompletableFuture<Unit>()
        InstrumentationRegistry.getInstrumentation().runOnMainSync {
            val clock = Choreographer.getInstance()
            var dropped = 0
            val queue = Watching<Int>(0.0, { doubleArrayOf(0.06, 0.14) }) { dropped++ }
            var epoch = 0L
            var latest = 0
            var resume = false
            clock.postFrameCallback(object : Choreographer.FrameCallback {
                override fun doFrame(frameTimeNanos: Long) {
                    if (result.isDone) return
                    try {
                        if (epoch == 0L) epoch = frameTimeNanos
                        val now = (frameTimeNanos - epoch) / 1e9
                        queue.presented(now, now - 0.01, 0.0)
                        queue.append(now, ++latest)
                        queue.append(now, ++latest)
                        val presented = queue.tick(now)
                        Log.i("Watching", "synthetic decoded=${latest-1},$latest selected=$presented depth=${queue.count} drops=$dropped")
                        if (resume || now < 3) {
                            check(!queue.watching && presented == latest && queue.count == 0)
                            if (resume) {
                                check(queue.delay == 0.0 && dropped > 0)
                                result.complete(Unit)
                                return
                            }
                        } else {
                            check(queue.watching)
                            if (presented != null && presented < latest) {
                                check(queue.held >= queue.delay && queue.count > 0)
                                queue.input(now)
                                resume = true
                            }
                        }
                        clock.postFrameCallback(this)
                    } catch (e: Throwable) { result.completeExceptionally(e) }
                }
            })
        }
        try { result.get(8, TimeUnit.SECONDS) } finally { result.cancel(false) }
    }
}
