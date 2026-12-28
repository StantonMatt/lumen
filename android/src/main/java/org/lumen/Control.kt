package org.lumen

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.AccessibilityServiceInfo.FLAG_INPUT_METHOD_EDITOR
import android.accessibilityservice.GestureDescription
import android.accessibilityservice.GestureDescription.StrokeDescription
import android.accessibilityservice.InputMethod
import android.accessibilityservice.InputMethod.AccessibilityInputConnection
import android.app.KeyguardManager
import android.graphics.Path
import android.os.Handler
import android.os.HandlerThread
import android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY
import android.os.SystemClock.uptimeMillis
import android.util.Log
import android.view.KeyEvent
import android.view.KeyEvent.*
import android.view.ViewConfiguration
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.EditorInfo.*
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit.MILLISECONDS
import kotlin.math.abs
import kotlin.math.roundToInt
import kotlin.math.sign

private const val TICK = 8L

/** A finger that scrolls by walking to its goal. A swipe would throw a list a different distance every time. */
internal class Wheel(private val start: Int, private val range: IntRange, private val slop: Int, by: Int,
                     val vertical: Boolean = true, val cross: Float = 0f) {
    var at = start
        private set
    var side = 0
        private set
    private var goal = by + by.sign * slop
    private var rest = 0

    fun turn(by: Int) { goal += by; rest = 0 }

    /** One tick later. False when the finger has to leave the glass. */
    fun walk(): Boolean {
        // Whole pixels, because Android rounds. Never past the edge.
        val step = ((goal + goal.sign) / 2).coerceIn(range.first - at, range.last - at)
        at += step
        goal -= step
        rest = if (step != 0) 0 else rest + 1
        // Android refuses a stroke that goes nowhere, and a list takes a sudden stop for a throw.
        side = if (step != 0) 0 else 1 - side
        return rest < 14
    }

    /** At the edge the finger starts again where it began. False when nothing is left to scroll. */
    fun again(): Boolean {
        val left = goal != 0
        goal += goal.sign * slop
        at = start
        rest = 0
        return left
    }
}

// evdev codes as they arrive, Android's codes as they leave.
private val KEYS = mapOf(
    1 to KEYCODE_ESCAPE, 14 to KEYCODE_DEL, 15 to KEYCODE_TAB, 28 to KEYCODE_ENTER, 96 to KEYCODE_ENTER,
    102 to KEYCODE_MOVE_HOME, 103 to KEYCODE_DPAD_UP, 104 to KEYCODE_PAGE_UP, 105 to KEYCODE_DPAD_LEFT,
    106 to KEYCODE_DPAD_RIGHT, 107 to KEYCODE_MOVE_END, 108 to KEYCODE_DPAD_DOWN, 109 to KEYCODE_PAGE_DOWN,
    111 to KEYCODE_FORWARD_DEL)
private val MODIFIERS = mapOf(42 to META_SHIFT_ON, 54 to META_SHIFT_ON, 29 to META_CTRL_ON, 97 to META_CTRL_ON)
private val EDITS = mapOf(
    30 to android.R.id.selectAll, 44 to android.R.id.undo, 45 to android.R.id.cut, 46 to android.R.id.copy, 47 to android.R.id.paste)
private val ACTIONS = mapOf(
    158 to AccessibilityService.GLOBAL_ACTION_BACK, 172 to AccessibilityService.GLOBAL_ACTION_HOME,
    580 to AccessibilityService.GLOBAL_ACTION_RECENTS)

/** Input from the paired viewer while this phone is shared. Asks Android for no events and reads nothing on the screen. */
class Control : AccessibilityService() {
    companion object {
        /** Null while the user hasn't allowed control in Android's settings. */
        @Volatile var service: Control? = null
            private set
    }

    private class Job(val text: Boolean, val leaves: Boolean = false, val run: () -> Unit)

    private val hand by lazy { Handler(HandlerThread("hand", THREAD_PRIORITY_URGENT_DISPLAY).apply { start() }.looper) }
    private val keyguard by lazy { getSystemService(KeyguardManager::class.java) }
    // Under the service's lock.
    private val jobs = ArrayDeque<Job>()
    private var button = false
    private var modifiers = 0
    private var hidden = false
    @Volatile private var on = false
    @Volatile private var ended = 0 // Sessions so far.
    @Volatile private var held = 0
    @Volatile private var started = 0L
    @Volatile private var advances = false
    @Volatile private var goal = 0f to 0f
    // Only on the hand's thread.
    private var mine = 0 // The session of the job at hand.
    private var stroke: StrokeDescription? = null
    private var x = 0f
    private var y = 0f
    private var moved = false
    private var wheel: Wheel? = null
    private var part = 0f
    private var next = 0L
    private var lifted = 0L
    private var typed = false

    override fun onServiceConnected() {
        // If the phone itself died in the middle, its keyboard is still hidden. Android stores only a change.
        softKeyboardController.run { setShowMode(SHOW_MODE_HIDDEN); setShowMode(SHOW_MODE_AUTO) }
        service = this
        Share.current?.controls()
    }
    override fun onUnbind(intent: android.content.Intent?) = false.also {
        service = null
        Share.current?.controls()
    }
    override fun onDestroy() { hand.looper.quit() }
    override fun onAccessibilityEvent(event: AccessibilityEvent?) = Unit
    override fun onInterrupt() = Unit
    /** Only when a field connects and whether Enter leads to the next one, never what is in it. */
    override fun onCreateInputMethod() = object : InputMethod(this) {
        override fun onStartInput(field: EditorInfo, again: Boolean) {
            advances = field.imeOptions and (IME_MASK_ACTION or IME_FLAG_NO_ENTER_ACTION) == IME_ACTION_NEXT
            started = uptimeMillis()
        }
    }

    /** Input and the keyboard connection exist only while a viewer is connected. What still waits then never happens. */
    @Synchronized fun active(on: Boolean) {
        if (this.on == on) return
        this.on = on
        if (!on) { ended++; jobs.clear(); input(5, 0, 0, 0); keyboard(true) }
        // Null when the user has just taken the permission away.
        serviceInfo?.let {
            it.flags = if (on) it.flags or FLAG_INPUT_METHOD_EDITOR else it.flags and FLAG_INPUT_METHOD_EDITOR.inv()
            serviceInfo = it
        }
    }

    /** One record as the host receives it. Returns whether something is held (1) and whether it is a drag (2). */
    @Synchronized fun input(kind: Int, a: Int, b: Int, c: Int): Int {
        if (kind == 5) {
            up()
            modifiers = 0
            release()
            if (jobs.lastOrNull() !== rest) queue(rest)
        } else if (on) when (kind) {
            1 -> { goal = place(a, b); if (button) follow() }
            2 -> {
                goal = place(a, b)
                val (px, py) = goal
                val down = c and 0x100 != 0
                when (c and 0xff) {
                    1 -> if (down) button = later { if (taken()) { stop(); if (!Main.front) press(px, py) } } || button else if (button) {
                        up()
                        queue(Job(false) { move(px, py); lift(); lifted = uptimeMillis() })
                    }
                    3 -> if (down) act(GLOBAL_ACTION_BACK)
                }
            }
            3 -> key(a, b != 0, c)
            4 -> if (!button) goal.let { at -> later { scroll(at, a.toShort().toInt(), b.toShort().toInt()) } }
            6 -> EDITS[a]?.let { type { performContextMenuAction(if (a == 44 && b != 0) android.R.id.redo else it) } }
        }
        return (if (button || held != 0) 1 else 0) or (if (button) 2 else 0)
    }

    /** No motion still waits, or it would pull the finger to wherever the mouse is by then. */
    private fun up() { button = false; hand.removeCallbacks(follower) }

    // Clicks, keys and text happen one after the other, in the order they came. Otherwise the end of a password could
    // land in the next field.
    private fun queue(job: Job) = jobs.add(job) && hand.post(worker)

    /** A viewer can send faster than the phone can tap. False when too much is waiting. */
    @Synchronized private fun later(text: Boolean = false, leaves: Boolean = false, run: () -> Unit): Boolean {
        if (!on || jobs.size >= 300) return false
        keyboard(false)
        return queue(Job(text, leaves, run))
    }

    /**
     * The phone's own keyboard would cover half of the picture. It stays away from a viewer's first click or key until control
     * ends. If this service is switched off or killed, Android brings it back.
     */
    private fun keyboard(shown: Boolean) {
        if (hidden != shown) return
        hidden = !shown
        softKeyboardController.setShowMode(if (shown) SHOW_MODE_AUTO else SHOW_MODE_HIDDEN)
    }

    private val rest = Job(false) { stop(); lift() }
    private val worker = Runnable {
        val job = synchronized(this) { mine = ended; jobs.removeFirstOrNull() } ?: return@Runnable
        // On a locked phone everything lets go, and nothing else happens. A viewer mustn't use Lumen itself either, only leave it.
        if (keyguard.isKeyguardLocked || Main.front && !job.leaves) rest.run() else job.run()
    }

    private fun act(action: Int) = later(leaves = true) { if (taken()) { performGlobalAction(action); lifted = uptimeMillis() } }

    private fun place(a: Int, b: Int) = getSystemService(WindowManager::class.java).maximumWindowMetrics.bounds.run {
        a * (width() - 1) / 65535f to b * (height() - 1) / 65535f
    }

    // The gesture side. Every position goes out at once as a continued stroke of 1 ms.
    private fun path() = Path().apply { moveTo(x, y) }

    private fun send(s: StrokeDescription, done: CountDownLatch? = null) {
        val sent = dispatchGesture(GestureDescription.Builder().addStroke(s).build(), object : GestureResultCallback() {
            override fun onCompleted(g: GestureDescription?) { done?.countDown() }
            override fun onCancelled(g: GestureDescription?) { done?.countDown() }
        }, null)
        stroke = s.takeIf { sent && it.willContinue() }
    }

    private fun press(px: Float, py: Float) {
        x = px
        y = py
        moved = false
        send(StrokeDescription(path(), 0, 1, true))
    }

    private fun move(px: Float, py: Float) {
        val s = stroke ?: return
        if (px.roundToInt() == x.roundToInt() && py.roundToInt() == y.roundToInt()) return
        moved = true
        val way = path().apply { lineTo(px, py) }
        x = px
        y = py
        send(s.continueStroke(way, 0, 1, true))
    }

    /** A new finger cuts off a stroke that is still running, so wait until this one is up. */
    private fun lift() {
        // Android runs ahead of a moving finger and would let go there. One pixel aside and back makes the end exact.
        if (moved) { val end = x; move(if (x < 1) x + 1 else x - 1, y); move(end, y) }
        val done = CountDownLatch(1)
        send((stroke ?: return).continueStroke(path(), 0, 1, false), done)
        done.await(50, MILLISECONDS)
    }

    // A fast mouse sends more positions than strokes fit in. Only the newest counts.
    private val follower = Runnable { next = uptimeMillis() + 4; goal.let { (px, py) -> if (wheel == null) move(px, py) } }
    private fun follow() { if (!hand.hasCallbacks(follower)) hand.postAtTime(follower, maxOf(next, uptimeMillis())) }

    private val walker = object : Runnable {
        override fun run() {
            val w = wheel ?: return
            if (w.walk()) point(w)
            else {
                lift()
                if (!w.again() || keyguard.isKeyguardLocked || Main.front) { wheel = null; return }
                next = uptimeMillis()
                point(w, true)
            }
            next += TICK
            hand.postAtTime(this, next)
        }
    }

    private fun point(w: Wheel, fresh: Boolean = false) {
        val aside = w.cross + w.side
        val (px, py) = if (w.vertical) aside to w.at.toFloat() else w.at.toFloat() to aside
        if (fresh) press(px, py) else move(px, py)
    }

    private fun scroll(at: Pair<Float, Float>, up: Int, right: Int) {
        val vertical = abs(up) >= abs(right)
        val look = ViewConfiguration.get(this)
        // As far as Android itself scrolls for a notch of a mouse plugged into the phone.
        part += if (vertical) up / 120f * look.scaledVerticalScrollFactor else -right / 120f * look.scaledHorizontalScrollFactor
        val by = part.toInt()
        part -= by // A slow trackpad sends less than a pixel at a time.
        if (by == 0) return
        wheel?.let { if (vertical == it.vertical) it.turn(by); return }
        val size = getSystemService(WindowManager::class.java).maximumWindowMetrics.bounds.run { if (vertical) height() else width() }
        val start = (if (vertical) at.second else at.first).roundToInt().coerceIn(size * 15 / 100, size * 85 / 100)
        val cross = if (vertical) at.first else at.second
        wheel = Wheel(start, size * 2 / 100..size * 98 / 100, look.scaledTouchSlop, by, vertical, cross).also { point(it, true) }
        next = uptimeMillis() + TICK
        hand.postAtTime(walker, next)
    }

    private fun stop() {
        hand.removeCallbacks(walker)
        if (wheel != null) lift()
        wheel = null
    }

    // The keyboard side. Text goes into the field that has the focus, or nowhere. Never while Lumen can be seen, because
    // Android keeps taps out of its fields, but not text.
    private fun field() = if (mine == ended && Main.shown == null) inputMethod?.currentInputConnection else null
    private fun type(send: AccessibilityInputConnection.() -> Unit) = later(true) {
        if (focused()) { typed = true; field()?.send() }
    }

    /** A click must not overtake the text before it. It would close the field, and the text would be lost. False when its session is over. */
    private fun taken(): Boolean { if (typed) through(); return mine == ended }

    /** Whether the app is through with everything before. Two answers prove it, because it takes one thing after the other. */
    private fun through(): Boolean {
        typed = false
        repeat(2) {
            val start = uptimeMillis()
            field()?.getCursorCapsMode(0)
            // Android waits two seconds. The app hangs, and text for it must neither hold up the next click nor land elsewhere.
            if (uptimeMillis() > start + 1900) {
                Log.i("Lumen", "The app didn't answer, so waiting text is dropped")
                synchronized(this) { jobs.removeAll { it.text } }
                return false
            }
        }
        return true
    }

    /** After a click or Tab the app may move the focus, and the new field takes a moment. Text must not land in the old one. */
    private fun focused(): Boolean {
        if (lifted == 0L) return true
        if (!through()) return false
        // Half a second without a new field: the old one was meant.
        while (mine == ended && uptimeMillis() < lifted + if (started > lifted) 100 else 500) Thread.sleep(5)
        if (mine != ended) return false
        if (started <= lifted) Log.i("Lumen", "No new field after half a second")
        lifted = 0
        return true
    }

    private fun press(key: Int, meta: Int) = type {
        val now = uptimeMillis()
        val moves = key == KEYCODE_TAB || key == KEYCODE_ENTER && advances // To the next field, as a click can.
        for (action in listOf(KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP)) sendKeyEvent(KeyEvent(now, now, action, key, 0, meta))
        through() // Text after a key would overtake it.
        if (moves) lifted = now
    }

    private val repeater = object : Runnable {
        override fun run() { if (held != 0) { press(held, modifiers); hand.postDelayed(this, 50) } }
    }
    private fun release() { held = 0; hand.removeCallbacks(repeater) }

    private fun key(code: Int, down: Boolean, c: Int) {
        if (c >= 2) {
            val letter = (c - 2 shl 16) or code
            if (Character.isDefined(letter) && !Character.isISOControl(letter) && letter !in 0xd800..0xdfff) type { commitText(String(Character.toChars(letter)), 1, null) }
            return
        }
        if (c == 1) return // Caps Lock is already in the characters.
        MODIFIERS[code]?.let { modifiers = if (down) modifiers or it else modifiers and it.inv(); return }
        ACTIONS[code]?.let { if (down) act(it); return }
        val key = KEYS[code] ?: return
        if (!down) { if (held == key) release(); return }
        release()
        if (!press(key, modifiers)) return
        held = key
        hand.postDelayed(repeater, 400)
    }
}
