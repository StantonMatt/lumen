package org.lumen

import android.media.MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency
import android.media.MediaCodecList
import android.media.MediaFormat
import android.media.MediaFormat.MIMETYPE_VIDEO_HEVC
import android.util.Log
import android.view.Choreographer
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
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
