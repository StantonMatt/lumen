package org.lumen

import android.app.Presentation
import android.app.UiAutomation.FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.graphics.ImageFormat
import android.hardware.display.DisplayManager
import android.hardware.display.DisplayManager.VIRTUAL_DISPLAY_FLAG_OWN_CONTENT_ONLY
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodec.BufferInfo
import android.media.MediaFormat
import android.os.ParcelFileDescriptor.AutoCloseInputStream
import android.os.SystemClock.uptimeMillis
import android.view.MotionEvent.ACTION_DOWN
import android.view.MotionEvent.ACTION_MOVE
import android.view.MotionEvent.ACTION_UP
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup.LayoutParams.MATCH_PARENT
import android.view.WindowManager
import android.view.WindowManager.LayoutParams
import android.view.WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN
import android.view.WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnectionWrapper
import android.widget.ArrayAdapter
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.LinearLayout.VERTICAL
import android.widget.ListView
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test
import java.nio.ByteBuffer
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit.SECONDS
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.abs
import kotlin.math.roundToInt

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

    // Remote input. The service's own window lies over everything, so no activity is needed.
    private val automation = runner.getUiAutomation(FLAG_DONT_SUPPRESS_ACCESSIBILITY_SERVICES)
    private fun shell(command: String) = AutoCloseInputStream(automation.executeShellCommand(command)).use { it.readBytes().decodeToString() }

    private fun until(what: String, ready: () -> Boolean) {
        val end = uptimeMillis() + 5000
        while (!ready()) { assertTrue(what, uptimeMillis() < end); Thread.sleep(10) }
    }

    private fun setting(name: String, value: String) = shell("settings " + if (value == "null") "delete secure $name" else "put secure $name $value")

    private fun <V : View> remote(make: (Context) -> V, test: (Control, V, Int, Int) -> Unit) {
        // Whoever runs this may use other services.
        val before = listOf("enabled_accessibility_services", "accessibility_enabled").associateWith { shell("settings get secure $it").trim() }
        setting("enabled_accessibility_services", listOf(before.values.first(), "${app.packageName}/org.lumen.Control").filter { it != "null" }.joinToString(":"))
        setting("accessibility_enabled", "1")
        until("Android starts the service") { Control.service != null }
        val control = Control.service!!
        val windows = control.getSystemService(WindowManager::class.java)
        lateinit var view: V
        runner.runOnMainSync {
            view = make(control)
            windows.addView(view, LayoutParams(LayoutParams.TYPE_ACCESSIBILITY_OVERLAY, FLAG_LAYOUT_IN_SCREEN or FLAG_LAYOUT_NO_LIMITS))
            view.requestFocus()
        }
        until("the window is in front") { view.hasWindowFocus() }
        control.active(true)
        val screen = windows.maximumWindowMetrics.bounds
        try { test(control, view, screen.width(), screen.height()) } finally {
            control.active(false)
            runner.runOnMainSync { windows.removeView(view) }
            before.forEach(::setting)
            until("the service is gone") { Control.service == null }
        }
    }

    @Test fun aRemoteMouseIsAFingerOnTheGlass() {
        val seen = LinkedBlockingQueue<Triple<Int, Int, Int>>()
        remote({ View(it).apply { setOnTouchListener { _, e -> seen.add(Triple(e.actionMasked, e.rawX.roundToInt(), e.rawY.roundToInt())) } } }) { control, _, w, h ->
            fun next() = seen.poll(2, SECONDS)
            assertEquals("moving without a button touches nothing", 0, control.input(1, 0x4000, 0x4000, 0))
            assertEquals("held, and a drag", 3, control.input(2, 0x4000, 0x8000, 0x101))
            assertEquals(Triple(ACTION_DOWN, (0x4000 * (w - 1) / 65535f).roundToInt(), (0x8000 * (h - 1) / 65535f).roundToInt()), next())
            for (i in 1..5) { control.input(1, 0x4000 + 0x800 * i, 0x8000, 0); Thread.sleep(20) }
            assertEquals(0, control.input(2, 0x6800, 0x8000, 1))
            var moves = 0
            var last = next()
            while (last.first == ACTION_MOVE) { moves++; last = next() }
            assertTrue("$moves moves", moves > 0)
            // Android moves the points between two pictures a little ahead, for a real finger as well. The end is right to a pixel.
            assertEquals(ACTION_UP, last.first)
            assertEquals(0x6800 * (w - 1) / 65535f, last.second.toFloat(), 1.5f)
            assertEquals(0x8000 * (h - 1) / 65535f, last.third.toFloat(), 1.5f)
            // The host's lease ran out: whatever is held lets go.
            control.input(2, 0x8000, 0x8000, 0x101)
            assertEquals(ACTION_DOWN, next().first)
            assertEquals(0, control.input(5, 0, 0, 0))
            assertEquals(ACTION_UP, next().first)
        }
    }

    @Test fun afterStopNothingMoreIsTapped() {
        val taps = AtomicInteger()
        remote({ View(it).apply { setOnTouchListener { _, e -> if (e.actionMasked == ACTION_DOWN) taps.incrementAndGet(); true } } }) { control, _, _, _ ->
            fun click() = listOf(0x101, 1).map { control.input(2, 0x8000, 0x8000, it) }
            fun keyboard(hidden: Boolean) = until("the phone's keyboard, hidden: $hidden") { (shell("settings get secure accessibility_soft_keyboard_mode").trim() == "1") == hidden }
            control.input(1, 0x8000, 0x8000, 0)
            keyboard(false)
            repeat(2000) { click() }
            var done = -1
            while (done != taps.get()) { done = taps.get(); Thread.sleep(300) }
            assertTrue("$done of 2000 clicks at once", done in 100..400)
            repeat(2000) { click() }
            until("the first ones arrive") { taps.get() > done + 3 }
            keyboard(true)
            control.active(false)
            keyboard(false)
            assertEquals("not even held", listOf(0, 0), click())
            Thread.sleep(100)
            val before = taps.get()
            Thread.sleep(500)
            assertEquals("taps after Stop", before, taps.get())
        }
    }

    /** A field whose app takes its time to answer. */
    private class SlowField(context: Context) : EditText(context) {
        override fun onCreateInputConnection(info: EditorInfo) = object : InputConnectionWrapper(super.onCreateInputConnection(info), false) {
            override fun getCursorCapsMode(mode: Int): Int { Thread.sleep(300); return super.getCursorCapsMode(mode) }
        }
    }

    @Test fun aClickThatWaitsForTextStaysAClickAndEndsWithItsSession() {
        val seen = LinkedBlockingQueue<Int>()
        remote({ SlowField(it).apply { setOnTouchListener { _, e -> seen.add(e.actionMasked) } } }) { control, field, _, _ ->
            fun type() = control.input(3, 'x'.code, 0, 2)
            for (end in listOf("Stop", "another viewer", "")) {
                control.active(true)
                field.post { field.text.clear() }
                until("the field is connected") { type(); Thread.sleep(50); field.text.isNotEmpty() }
                // Everything at once, as after a stall: the click moves by a hair, and then the mouse goes far away.
                type()
                for ((kind, x, c) in listOf(Triple(2, 0x4000, 0x101), Triple(1, 0x4010, 0), Triple(2, 0x4000, 1), Triple(1, 0xf000, 0))) control.input(kind, x, 0x8000, c)
                Thread.sleep(200)
                if (end != "") control.active(false)
                if (end == "another viewer") control.active(true)
                Thread.sleep(1500)
                assertEquals(end, if (end == "") listOf(ACTION_DOWN, ACTION_UP) else emptyList(), seen.toList())
            }
        }
    }

    @Test fun textStaysInTheFieldThatWasClickedBeforeIt() = remote({
        LinearLayout(it).apply { orientation = VERTICAL; weightSum = 4f; repeat(2) { addView(EditText(context).apply { isSingleLine = true }, LinearLayout.LayoutParams(MATCH_PARENT, 0, 1f)) } }
    }) { control, page, _, _ ->
        val fields = List(2) { page.getChildAt(it) as EditText }
        // Everything at once, as after a stall. The app itself is busy as well.
        runner.runOnMainSync { page.post { Thread.sleep(60) } }
        for (i in 0..7) {
            // Above the phone's keyboard, and far enough apart that nothing counts as a double click.
            for (c in listOf(0x101, 1)) control.input(2, if (i / 2 % 2 == 0) 0x4000 else 0xf000, if (i % 2 == 0) 0x2000 else 0x6000, c)
            control.input(3, '0'.code + i, 0, 2)
        }
        fun typed(first: String, second: String) {
            fun texts() = fields.map { it.text.toString() }
            for (i in 1..500) if (texts().sumOf { it.length } < first.length + second.length) Thread.sleep(20)
            assertEquals(listOf(first, second), texts())
        }
        typed("0246", "1357")
        // Tab and Enter lead to the next field as well.
        for (key in listOf(15, 28)) {
            runner.runOnMainSync { fields.forEach { it.text.clear() }; fields[0].requestFocus() }
            Thread.sleep(600)
            control.input(3, 'a'.code, 0, 2)
            for (down in 1 downTo 0) control.input(3, key, down, 0)
            for (c in "bcd") control.input(3, c.code, 0, 2)
            typed("a", "bcd")
        }
    }

    @Test fun textArrivesInOrderAndOnlyInAField() = remote({ EditText(it) }) { control, field, _, _ ->
        fun type(text: String) = text.codePoints().forEach { control.input(3, it and 0xffff, 0, 2 + (it shr 16)) }
        fun press(key: Int) { control.input(3, key, 1, 0); control.input(3, key, 0, 0) }
        fun shows(text: String) = until("$text, not ${field.text}") { field.text.toString() == text }
        until("the field is connected") { type("ñ"); Thread.sleep(50); field.text.isNotEmpty() }
        control.input(6, 30, 0, 0)
        type("Señor 😀")
        shows("Señor 😀")
        press(14)
        shows("Señor ")
        // Letters must not overtake Backspace.
        repeat(30) { type("x"); press(14); type("y") }
        // What no viewer sends must not hurt the app either.
        for ((a, c) in listOf(0xffff to 0xffff, 0xd800 to 2, 0 to 2, 7 to 2)) control.input(3, a, 0, c)
        shows("Señor " + "y".repeat(30))
        runner.runOnMainSync { field.visibility = View.GONE }
        Thread.sleep(300)
        type("lost")
        Thread.sleep(300)
        shows("Señor " + "y".repeat(30))
    }

    /** Android keeps a viewer's text out of no field, and its taps only off what [local] marks. This field isn't, so only the rules in [Control] are left. */
    @Test fun aViewerCantUseLumenItself() = remote({ EditText(it) }) { control, other, _, _ ->
        val touches = AtomicInteger()
        lateinit var field: EditText
        val lumen = runner.startActivitySync(Intent(app, Main::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        fun use() {
            control.input(3, 'x'.code, 0, 2)
            for (c in listOf(0x101, 1)) control.input(2, 0x8000, 0x8000, c)
        }
        try {
            runner.runOnMainSync {
                other.visibility = View.GONE
                field = EditText(lumen).apply { setOnTouchListener { _, _ -> touches.incrementAndGet(); false } }
                lumen.addContentView(field, LinearLayout.LayoutParams(MATCH_PARENT, MATCH_PARENT))
                field.requestFocus()
            }
            until("Lumen's field is connected") { field.hasWindowFocus() && control.inputMethod?.currentInputStarted == true }
            Thread.sleep(500)
            use()
            Thread.sleep(1500)
            assertEquals("letters and touches in Lumen", "" to 0, field.text.toString() to touches.get())
        } finally { runner.runOnMainSync { lumen.finish(); other.visibility = View.VISIBLE; other.requestFocus() } }
        until("afterwards other apps get them again") { use(); Thread.sleep(200); other.text.isNotEmpty() }
    }

    @Test fun aNotchScrollsAsFarAsAMouseOnThePhone() = remote({
        ListView(it).apply { adapter = ArrayAdapter(it, android.R.layout.simple_list_item_1, List(500) { row -> "Row $row" }); setSelection(200) }
    }) { control, list, _, _ ->
        fun place() = list.firstVisiblePosition * list.getChildAt(0).height - list.getChildAt(0).top
        until("the list is there") { list.childCount > 5 }
        val notch = ViewConfiguration.get(app).scaledVerticalScrollFactor.roundToInt()
        for ((turns, each) in listOf(1 to -120, 5 to -120, 5 to 120, 240 to -1)) {
            val before = place()
            control.input(1, 0x8000, 0x8000, 0)
            repeat(turns) { control.input(4, each and 0xffff, 0, 0); Thread.sleep(if (turns > 5) 4 else 40) }
            Thread.sleep(700)
            val asked = turns * -each / 120f * notch
            assertEquals("$turns times $each", asked, (place() - before).toFloat(), 0.03f * abs(asked) + 2)
        }
    }
}
