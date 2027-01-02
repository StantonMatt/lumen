package org.lumen

import android.content.Intent
import android.content.res.ColorStateList
import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.drawable.RippleDrawable
import android.os.SystemClock
import android.view.InputDevice.SOURCE_TOUCHSCREEN
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.MotionEvent.*
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityManager
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inspector.WindowInspector
import android.widget.LinearLayout
import android.widget.ListView
import android.widget.ScrollView
import android.widget.TextView
import androidx.test.platform.app.InstrumentationRegistry
import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test

/** The real list, with a stand-in for the desktop. */
class AppsTest {
    private val runner = InstrumentationRegistry.getInstrumentation()
    private val sent = mutableListOf<Pair<Int, Int>>()
    private lateinit var activity: Main
    private lateinit var apps: Apps

    /** Windows by id, all of program 1, on the right of two monitors. The first [here] ones are on the one in view. */
    private fun windows(ids: List<Int>, here: Int = 0) = ByteArrayOutputStream().also { DataOutputStream(it).run {
        fun text(s: String) { writeByte(s.length); writeBytes(s) }
        write(byteArrayOf(0, 2, 0)); writeShort(1); writeShort(1); text("Files")
        ids.forEachIndexed { i, id -> writeShort(id); writeShort(1); writeByte(if (i < here) 0 else 1); writeByte(0); text("Window $id") }
    } }.toByteArray()
    private val programs = byteArrayOf(0, 9, 1, 'X'.code.toByte())

    private fun views(v: View): List<View> = listOf(v) + if (v is ViewGroup) (0 until v.childCount).flatMap { views(v.getChildAt(it)) } else emptyList()
    private val shown get() = WindowInspector.getGlobalWindowViews().flatMap(::views).filter { it.isShown }
    private val list get() = shown.filterIsInstance<ListView>().single()
    private val texts get() = shown.filterIsInstance<TextView>()
    /** Where each window's title is on screen. */
    private val places get() = texts.filter { it.text.startsWith("Window") }.associate { it.text to IntArray(2).also(it::getLocationOnScreen)[1] }
    private fun click(text: String) { var v: View = texts.first { it.text == text }; while (!v.hasOnClickListeners()) v = v.parent as View; v.performClick() }

    private fun <T> main(block: () -> T): T { var out: T? = null; runner.runOnMainSync { out = block() }; runner.waitForIdleSync(); @Suppress("UNCHECKED_CAST") return out as T }
    private fun receive(kind: Int, bytes: ByteArray) = main { apps.receive(kind, bytes) }

    @Before fun open() {
        runner.uiAutomation // Accessibility is on, as with a screen reader.
        activity = runner.startActivitySync(Intent(runner.targetContext, Main::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) as Main
        apps = Apps(activity, 7, View(activity), { a, b -> sent += a to b }) { _, _, _ -> }
        main { apps.open() }
        receive(1, windows((1..40).toList()))
        while (!main { list.hasWindowFocus() }) Thread.sleep(20) // Else a key goes to the window behind.
    }
    /** After an outage: Files was chosen and closed, so whatever else that program shows stays where it is. */
    @Test fun onlyTheVeryWindowComesBack() {
        for ((title, expected) in listOf("Window 7" to listOf(5 to 0, 1 to 7), "Window 99" to listOf(5 to 0, 0 to 0))) {
            main { apps.close(); sent.clear(); apps.bring(Mark("Files", title.hashCode())) }
            receive(1, windows(listOf(3, 7)))
            assertEquals(title, expected, sent)
        }
        main { apps.close(); sent.clear(); apps.bring(Mark("Files", "Window 3".hashCode())) }
        receive(1, windows(listOf(3, 3))) // Two of them: neither is certain.
        assertEquals(listOf(5 to 0, 0 to 0), sent)
    }
    /** "Fill screen": which window comes. Each one: id, monitor, flags (1 minimized, 2 on another desktop, 4 active). */
    @Test fun theWindowInFrontFillsTheScreen() {
        for ((what, windows, expected) in listOf(
            Triple("the active one, not the first", listOf(Triple(3, 0, 0), Triple(7, 0, 4)), 7),
            Triple("none active: the one used last", listOf(Triple(2, 0, 1), Triple(3, 0, 0), Triple(7, 0, 0)), 3),
            Triple("active on the other monitor", listOf(Triple(7, 1, 4), Triple(3, 0, 0)), 3),
            Triple("only minimized or on another desktop", listOf(Triple(3, 0, 1), Triple(7, 0, 2)), null),
            Triple("none", emptyList(), null),
            Triple("locked", null, null))) {
            val waits = mutableListOf<Boolean>()
            main { apps.close(); sent.clear(); apps.filling = { waits += it }; apps.front() }
            until { shown.none { it is ListView } }
            receive(1, if (windows == null) byteArrayOf(1) else ByteArrayOutputStream().also { DataOutputStream(it).run {
                write(byteArrayOf(0, 2, 0)); writeShort(1); writeShort(1); writeByte(1); writeBytes("F")
                for ((id, monitor, flags) in windows) { writeShort(id); writeShort(1); writeByte(monitor); writeByte(flags); writeByte(1); writeBytes("W") }
            } }.toByteArray())
            assertEquals(what, listOf(5 to 0) + listOfNotNull(expected?.let { 1 to it }), sent.filter { it.first != 3 }) // 3 asks for an icon.
            if (expected == null) until { shown.any { it is TextView && it.text == "Open apps" } } // The list says why.
            else {
                receive(1, windows(listOf(9))) // A second list on its way changes nothing.
                receive(4, byteArrayOf(1, 0, expected.toByte(), 0))
                assertEquals(what, (listOf(5 to 0, 1 to expected) + (0 to 0)), sent)
                assertTrue(what, main { shown.none { it is ListView } })
            }
            assertEquals(what, listOf(true, false), waits)
        }
    }
    /** Over a slow link: the window is on its way, and somebody opens the list instead. */
    @Test fun theListOpensWhileAWindowIsStillOnItsWay() {
        for ((what, ask) in listOf<Pair<String, () -> Unit>>("fill screen" to { apps.front() }, "after an outage" to { apps.bring(Mark("Files", "Window 3".hashCode())) })) {
            var waits = false
            main { apps.close(); sent.clear(); apps.filling = { waits = it }; ask() }
            until { shown.none { it is ListView } }
            receive(1, windows(listOf(3), here = 1))
            main { apps.open() }
            assertEquals(what, listOf(5 to 0, 1 to 3, 0 to 0, 5 to 0), sent)
            assertFalse(what, waits)
            receive(4, byteArrayOf(1, 0, 3, 0)) // The answer to the one that has ended.
            receive(1, windows(listOf(3), here = 1))
            until { shown.any { it is ListView } }
            receive(4, byteArrayOf(1, 0, 3, 0))
            assertTrue(what, main { shown.any { it is ListView } })
        }
    }
    private fun until(done: () -> Boolean) { val end = android.os.SystemClock.uptimeMillis() + 5000; while (!main(done)) { assertTrue(android.os.SystemClock.uptimeMillis() < end); Thread.sleep(20) } }
    @After fun close() { if (::apps.isInitialized) main { apps.close() }; if (::activity.isInitialized) activity.finish() }

    /** A computer's card, against a plain one of Android's: the same touches count, only sooner. */
    @Test fun aCardActsOnTheSameTouchesAsAndroidDoes() {
        class Touch(val action: Int, val y: Float, val fingers: Int = 1, val after: Long = 0, val x: Float = 50f)
        val tap = listOf(Touch(ACTION_DOWN, 50f), Touch(ACTION_UP, 52f, after = 30))
        val cases = mapOf(
            "tap" to tap, "disabled" to tap, "long press" to listOf(tap[0], Touch(ACTION_UP, 50f, after = 800)),
            "scroll" to listOf(tap[0], Touch(ACTION_MOVE, 20f, after = 20), Touch(ACTION_MOVE, -150f, after = 20), Touch(ACTION_UP, -150f, after = 20)),
            "slid off" to listOf(tap[0], Touch(ACTION_MOVE, 50f, after = 200, x = 700f), Touch(ACTION_UP, 50f, x = 700f)),
            "two fingers" to listOf(tap[0], Touch(ACTION_POINTER_DOWN or (1 shl 8), 50f, 2, 30), Touch(ACTION_POINTER_UP or (1 shl 8), 50f, 2, 30), Touch(ACTION_UP, 50f, after = 30)),
            "screen reader" to emptyList())
        for ((name, touches) in cases) {
            val (plain, ours) = listOf(LinearLayout(activity), Box(activity)).map { card ->
                var clicks = 0
                main { card.apply {
                    foreground = RippleDrawable(ColorStateList.valueOf(Color.GRAY), null, null)
                    isEnabled = name != "disabled"
                    setOnClickListener { clicks++ }
                } }
                val page = main { ScrollView(activity).also { page ->
                    page.addView(LinearLayout(activity).apply { orientation = LinearLayout.VERTICAL; addView(card, 600, 300); addView(View(activity), 600, 9000) })
                    activity.setContentView(page)
                } }
                val down = SystemClock.uptimeMillis()
                for (t in touches) {
                    Thread.sleep(t.after)
                    runner.runOnMainSync {
                        val who = Array(t.fingers) { i -> MotionEvent.PointerProperties().apply { id = i } }
                        val where = Array(t.fingers) { i -> MotionEvent.PointerCoords().apply { x = t.x + 200 * i; y = t.y } }
                        page.dispatchTouchEvent(MotionEvent.obtain(down, SystemClock.uptimeMillis(), t.action, t.fingers, who, where, 0, 0, 1f, 1f, 0, 0, SOURCE_TOUCHSCREEN, 0))
                    }
                }
                if (name == "screen reader") main { card.performAccessibilityAction(AccessibilityNodeInfo.ACTION_CLICK, null) }
                val atOnce = clicks
                Thread.sleep(200)
                main { clicks to (if (card is Box) atOnce else clicks) }
            }
            assertEquals(name, plain.first, ours.first)
            assertEquals("$name, when the finger lifts", plain.first, ours.second)
            assertEquals(name, if (name in listOf("tap", "long press", "two fingers", "screen reader")) 1 else 0, ours.first)
        }
    }
    @Test fun rowsStayWhereTheyAreWhateverHappensAroundThem() {
        main { list.scrollListBy(1500) }
        val before = main { places }
        assertFalse("Window 1" in before)
        for (ids in listOf(listOf(50) + (1..40), (2..40).toList(), listOf(51, 52) + (3..40), (1..41).toList(), (1..40) - listOf(before.keys.elementAt(3).split(' ')[1].toInt()))) {
            receive(1, windows(ids))
            assertEquals("$ids", before, main { places })
        }
    }
    @Test fun rowsStayWhenASectionComesAboveTheFirst() {
        val before = main { places }
        receive(1, windows(listOf(50) + (1..40), here = 1))
        assertEquals(before, main { places })
    }
    @Test fun aKeyboardCanPickAWindow() {
        repeat(3) { runner.sendKeyDownUpSync(KeyEvent.KEYCODE_DPAD_DOWN) }
        val title = main { views(list.focusedChild).filterIsInstance<TextView>().first { it.text.startsWith("Window") }.text }
        receive(1, windows((1..40).toList())) // The desktop sends the list again whenever a title changes.
        runner.sendKeyDownUpSync(KeyEvent.KEYCODE_ENTER)
        assertEquals("Window ${sent.last().second}", title)
        assertEquals(1, sent.last().first)
    }
    @Test fun aChangeWaitsForTheNextScrollNotForTheEndOfThisOne() {
        val gone = main { places }.keys.elementAt(6)
        main { list.smoothScrollBy(200, 500) }
        receive(1, windows((1..40) - listOf(gone.split(' ')[1].toInt())))
        Thread.sleep(900)
        assertTrue(gone in main { places })
        main { list.smoothScrollBy(100, 100) }
        Thread.sleep(400)
        assertFalse(gone in main { places })
    }
    @Test fun escapeClosesTheListOnTheDesktopToo() {
        runner.sendKeyDownUpSync(KeyEvent.KEYCODE_ESCAPE)
        assertEquals(0 to 0, main { sent.last() }) // A dialog posts its cancellation.
        receive(1, windows(listOf(1)))
        assertTrue(main { places }.isEmpty())
    }
    @Test fun screenReadersCanUseEveryWindow() {
        assertTrue(activity.getSystemService(AccessibilityManager::class.java)!!.isEnabled)
        val rows = main { (0 until list.childCount).map { list.getChildAt(it) }.filter { it.isClickable }.map { it.createAccessibilityNodeInfo() } }
        assertTrue(rows.size > 5 && rows.all { it.isEnabled && it.isClickable })
    }
    @Test fun onlyIconsThatWereAskedForAreKept() {
        val png = ByteArrayOutputStream().also { Bitmap.createBitmap(8, 8, Bitmap.Config.ARGB_8888).compress(Bitmap.CompressFormat.PNG, 100, it) }.toByteArray()
        for (id in 1..100) receive(3, byteArrayOf(0, id.toByte()) + png)
        val icons = Apps::class.java.getDeclaredField("icons").apply { isAccessible = true }.get(apps) as Map<*, *>
        assertEquals(setOf(1), icons.filterValues { it != null }.keys)
    }
    @Test fun aTapWithoutAnAnswerBlocksNothingAndProgramsComeOnce() {
        main { click("Start an app"); click("Start an app") }
        assertEquals(1, sent.count { it.first == 4 })
        receive(2, programs)
        main { click("X") }
        assertEquals(2 to 9, sent.last())
        main { shown.first { it.contentDescription == "Back" }.performClick() }
        receive(2, programs)
        main { click("Start an app"); shown.first { it.contentDescription == "Search" }.performClick() }
        receive(2, programs)
        main { click("Window 1") }
        assertEquals(1 to 1, sent.last())
    }
}
