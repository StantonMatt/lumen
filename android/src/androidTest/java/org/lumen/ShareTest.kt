package org.lumen

import android.app.Presentation
import android.content.Context
import android.graphics.Color
import android.graphics.ImageFormat
import android.hardware.display.DisplayManager
import android.hardware.display.DisplayManager.VIRTUAL_DISPLAY_FLAG_OWN_CONTENT_ONLY
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodec.BufferInfo
import android.media.MediaFormat
import android.view.View
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test
import java.nio.ByteBuffer
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit.SECONDS

class ShareTest {
    private val runner = InstrumentationRegistry.getInstrumentation()
    private val app: Context = runner.targetContext

    /** Takes pictures only when the test lets it, as a slow network would. */
    private class Slow : Viewer {
        val pictures = LinkedBlockingQueue<Pair<ByteArray, Boolean>>()
        val takes = Semaphore(0)
        @Volatile var key = true
        override fun budget() = 4_000_000 or if (key) Int.MIN_VALUE else 0
        override fun waiting(overdue: Boolean) = key
        override fun send(picture: ByteBuffer, key: Boolean): Boolean {
            pictures.add(ByteArray(picture.remaining()).also(picture::get) to key)
            if (key) this.key = false
            takes.acquire()
            return true
        }
        fun next() = pictures.poll(5, SECONDS)!!
    }

    private fun shared(test: (VirtualDisplay, View, Capture, Slow) -> Unit) {
        val display = app.getSystemService(DisplayManager::class.java)
            .createVirtualDisplay("test", 1080, 2340, 320, null, VIRTUAL_DISPLAY_FLAG_OWN_CONTENT_ONLY)!!
        val viewer = Slow()
        // The emulator's HEVC encoder stops at 512 pixels.
        val capture = Capture(display, 1080, 2340, viewer, MediaFormat.MIMETYPE_VIDEO_AVC) { fail("the capture gave up") }
        lateinit var page: View
        lateinit var window: Presentation
        runner.runOnMainSync {
            window = Presentation(app, display.display)
            page = View(window.context).apply { setBackgroundColor(Color.BLACK) }
            window.setContentView(page)
            window.show()
        }
        try { test(display, page, capture, viewer) } finally {
            viewer.takes.release(1000)
            capture.stop()
            runner.runOnMainSync { window.dismiss() }
            display.release()
        }
    }

    /** Brightness in the middle of the last of these pictures. */
    private fun brightness(width: Int, height: Int, pictures: List<ByteArray>): Int {
        val decoder = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        decoder.configure(MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height), null, null, 0)
        decoder.start()
        try {
            for ((i, p) in pictures.withIndex()) {
                val at = decoder.dequeueInputBuffer(5_000_000)
                decoder.getInputBuffer(at)!!.put(p)
                decoder.queueInputBuffer(at, 0, p.size, i * 16_000L, 0)
            }
            decoder.queueInputBuffer(decoder.dequeueInputBuffer(5_000_000), 0, 0, 0, MediaCodec.BUFFER_FLAG_END_OF_STREAM)
            var seen = -1
            val info = BufferInfo()
            while (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM == 0) {
                val at = decoder.dequeueOutputBuffer(info, 5_000_000)
                if (at < 0) { assertNotEquals(MediaCodec.INFO_TRY_AGAIN_LATER, at); continue }
                if (info.size > 0) decoder.getOutputImage(at)!!.use {
                    assertEquals(ImageFormat.YUV_420_888, it.format)
                    val row = it.planes[0]
                    seen = row.buffer.get(height / 2 * row.rowStride + width / 2 * row.pixelStride).toInt() and 255
                }
                decoder.releaseOutputBuffer(at, false)
            }
            return seen
        } finally { decoder.release() }
    }

    @Test fun afterASlowPictureComesTheNewestScreen() = shared { _, page, _, viewer ->
        val first = viewer.next()
        assertTrue("a viewer can start with it", first.second)
        // The network holds the first picture while the screen changes thirty times.
        for (i in 1..30) {
            runner.runOnMainSync { page.setBackgroundColor(Color.rgb(8 * i, 8 * i, 8 * i)) }
            Thread.sleep(20)
        }
        Thread.sleep(200)
        val waiting = viewer.pictures.size
        assertEquals("nothing piles up behind a slow picture", 0, waiting)
        viewer.takes.release()
        val second = viewer.next()
        val light = brightness(886, 1920, listOf(first.first, second.first))
        assertTrue("shows $light instead of the last change", light > 200)
    }

    @Test fun aStillScreenAnswersWithAKeyPicture() = shared { display, _, capture, viewer ->
        viewer.takes.release(1000)
        viewer.next()
        Thread.sleep(2000)
        viewer.pictures.clear()
        viewer.key = true
        val answer = generateSequence { viewer.next() }.first { it.second }
        assertTrue(brightness(886, 1920, listOf(answer.first)) >= 0)
        // The phone is turned: the first picture in the new shape is one to start with.
        viewer.pictures.clear()
        viewer.key = true
        capture.resize(2340, 1080)
        val turned = generateSequence { viewer.next() }.first { it.second }
        assertTrue(brightness(1920, 886, listOf(turned.first)) >= 0)
        assertEquals(1920, display.display.mode.physicalWidth)
    }
}
