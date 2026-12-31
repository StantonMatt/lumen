package org.lumen

import android.content.Intent
import android.content.res.Configuration
import android.graphics.Rect
import android.os.SystemClock
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.MotionEvent.*
import android.view.SurfaceControl
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import androidx.test.platform.app.InstrumentationRegistry
import kotlin.math.roundToInt
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test

class StreamTest {
    private val runner = InstrumentationRegistry.getInstrumentation()
    private val commands = mutableListOf<List<Int>>()
    private val leftDown = mutableListOf<Long>()
    private val kinds get() = commands.map { it.first() }
    private lateinit var stream: Stream
    private var touched = false
    private var downTime = 0L

    private fun start(land: Boolean = false, width: Int = 2560, height: Int = 1440, narrow: Int = 0, paste: (String) -> Boolean = { false }) {
        val context = runner.targetContext.createConfigurationContext(Configuration().apply {
            orientation = if (land) Configuration.ORIENTATION_LANDSCAPE else Configuration.ORIENTATION_PORTRAIT
            if (narrow > 0) smallestScreenWidthDp = narrow
        })
        stream = Stream(context,{ k,a,b,c ->
            assertTrue(touched)
            if (k == 2 && c == 257) leftDown.add(android.os.SystemClock.uptimeMillis())
            commands += listOf(k,a,b,c)
        },{ touched = true },{ fail() },{ fail() },{ fail() },paste)
        stream.size(width,height)
        val d = context.resources.displayMetrics.density
        val w = ((if (land) 860 else 412)*d).toInt()
        val h = ((if (land) 412 else 860)*d).toInt()
        stream.measure(View.MeasureSpec.makeMeasureSpec(w,View.MeasureSpec.EXACTLY),View.MeasureSpec.makeMeasureSpec(h,View.MeasureSpec.EXACTLY))
        stream.layout(0,0,w,h)
    }
    private fun find(name: String) = ArrayList<View>().also { stream.findViewsWithText(it,name,View.FIND_VIEWS_WITH_CONTENT_DESCRIPTION) }.first { it.contentDescription == name }
    private fun touch(action: Int, time: Long, x: Int, y: Int = 200, second: Int? = null, offsetPx: Float = 0f, lifted: Int = 1, id: Int = 0) {
        val points = listOfNotNull(x, second)
        val scale = stream.resources.displayMetrics.density
        val props = Array(points.size) { MotionEvent.PointerProperties().apply { this.id = it+id; toolType = TOOL_TYPE_FINGER } }
        val coords = Array(points.size) { MotionEvent.PointerCoords().apply { this.x = points[it]*scale + offsetPx; this.y = y*scale } }
        val code = if (action == ACTION_POINTER_DOWN || action == ACTION_POINTER_UP) action or (lifted shl ACTION_POINTER_INDEX_SHIFT) else action
        if (action == ACTION_DOWN) downTime = time
        val event = MotionEvent.obtain(downTime,time,code,points.size,props,coords,0,0,1f,1f,0,0,0,0)
        try { stream.dispatchTouchEvent(event) } finally { event.recycle() }
    }
    private fun tap(x: Int, duration: Long = 70) {
        touch(ACTION_DOWN,0,x); touch(ACTION_UP,duration,x)
    }
    @Test fun admissionAndRelativeMotion() = runner.runOnMainSync {
        start()
        assertFalse(stream.keepScreenOn)
        tap(100); assertTrue(commands.isEmpty())
        stream.live()
        assertTrue(stream.keepScreenOn)
        tap(110,420); assertTrue(commands.isEmpty())
        tap(100); tap(220)
        assertEquals(listOf(257,1,257,1),commands.map { it.last() })
        assertEquals(commands[0],commands[2])
        commands.clear()
        touch(ACTION_DOWN,0,100,500)
        repeat(5) { i ->
            touched = false
            touch(ACTION_MOVE,i*4L+4,130+i*60,500)
            assertEquals(i+1,commands.size)
            assertEquals(1,kinds.last())
        }
        assertEquals(65535,commands.last()[1])
        touch(ACTION_UP,32,370,500)
        assertEquals(5,commands.size)
        stream.close()
        assertFalse(stream.keepScreenOn)
    }
    @Test fun hintGoesOnceAClickAndADragHaveWorked() = runner.runOnMainSync {
        val once = runner.targetContext.getSharedPreferences("once",0)
        once.edit().remove("hint").commit()
        fun drag(to: Int) { touch(ACTION_DOWN,0,100,500); touch(ACTION_MOVE,10,to,500); touch(ACTION_UP,20,to,500) }
        fun hints() = (0 until stream.childCount).map(stream::getChildAt).filterIsInstance<Hint>()
        start(); stream.live()
        assertEquals(View.VISIBLE,hints().single().visibility)
        tap(100,420); drag(140) // Held too long, moved too little.
        assertEquals(0,once.getInt("hint",0))
        tap(100)
        assertEquals(Hint.TAP,once.getInt("hint",0))
        start(); stream.live(); assertEquals(1,hints().size)
        drag(200)
        start(); assertTrue(hints().isEmpty())
    }
    @Test fun tapThenDrag() {
        val pending = mutableListOf<Stream>()
        runner.runOnMainSync {
            for ((delay, x, next) in listOf(Triple(300L,102,"lift"),Triple(120L,100,"cancel"),
                Triple(120L,100,"focus"),Triple(120L,100,"finger"),Triple(301L,100,"move"),
                Triple(180L,125,"move"),Triple(180L,100,"slop"),Triple(300L,100,"tap"),Triple(300L,102,"select"))) {
                start(); stream.live(); tap(100)
                assertEquals(listOf(257,1),commands.map { it.last() })
                val at = 70 + delay
                touch(ACTION_DOWN,at,x)
                if (next == "slop") touch(ACTION_MOVE,at+10,x,offsetPx=android.view.ViewConfiguration.get(stream.context).scaledTouchSlop.toFloat())
                else if (next != "tap") touch(ACTION_MOVE,at+10,x+22)
                when (next) {
                    "cancel" -> touch(ACTION_CANCEL,at+20,x+22)
                    "focus" -> stream.onWindowFocusChanged(false)
                    "finger" -> touch(ACTION_POINTER_DOWN,at+20,x+22,second=200)
                    "select" -> touch(ACTION_MOVE,at+20,x+60)
                    else -> touch(ACTION_UP,at+20,if (next == "tap") x else x+22)
                }
                when (next) {
                    "tap","slop" -> assertEquals(listOf(257,1,257,1),commands.map { it.last() })
                    "move" -> assertEquals(listOf(2,2,1),kinds)
                    else -> assertEquals(listOf(2,2),kinds)
                }
                if (next != "select") { pending.add(stream); commands.clear() }
            }
        }
        android.os.SystemClock.sleep(550)
        runner.runOnMainSync {
            assertEquals(listOf(2,2,2,1),kinds)
            assertTrue(leftDown.last() - leftDown[leftDown.lastIndex-1] >= 500)
            assertEquals(commands.first(),commands[2])
            assertTrue(commands[3][1] > commands[2][1])
            touch(ACTION_UP,650,162)
            assertEquals(listOf(2,commands[3][1],commands[3][2],1),commands.last())
            stream.close(); pending.forEach { it.close() }
        }
    }
    @Test fun cancelDragAndReleaseHeldKey() = runner.runOnMainSync {
        start(); stream.live()
        touch(ACTION_DOWN,0,120); touch(ACTION_MOVE,420,140)
        assertEquals(257,commands.first().last())
        touch(ACTION_UP,460,140)
        assertEquals(listOf(2,1,2),kinds)
        touch(ACTION_DOWN,0,120); stream.release(); touch(ACTION_UP,80,120)
        assertEquals(3,commands.size)
        touch(ACTION_DOWN,0,100); touch(ACTION_MOVE,420,150); touch(ACTION_CANCEL,450,150)
        assertEquals(listOf(2,1,5),kinds.takeLast(3))
        commands.clear()
        stream.dispatchKeyEvent(KeyEvent(0,0,KeyEvent.ACTION_DOWN,KeyEvent.KEYCODE_CTRL_LEFT,0,0,1,29))
        stream.close()
        assertEquals(listOf(3,29,1,0),commands.first())
        assertEquals(5,kinds.last())
    }
    @Test fun aWindowThatFillsThePhone() {
        val part = Rect(2020,574,2560,1440)
        runner.runOnMainSync {
            start(); stream.live()
            touch(ACTION_DOWN,0,100); touch(ACTION_MOVE,420,140)
            commands.clear()
            stream.show(part)
            touch(ACTION_MOVE,440,200); touch(ACTION_UP,460,200); tap(100)
            assertEquals(listOf(5),kinds) // The button is let go, and nothing more until the window is on screen.
            stream.cover(part,SurfaceControl.Transaction())
        }
        for (i in 0..100) { if (kinds.size > 1) break; android.os.SystemClock.sleep(20); runner.runOnMainSync { tap(100) } }
        android.os.SystemClock.sleep(400) // The zoom.
        runner.runOnMainSync {
            // From the middle of the monitor the pointer went to the window's left edge. Positions count from its corner.
            assertEquals(listOf(2,0,((720-574)*65535f/865).roundToInt(),257),commands[1])
            // Two fingers from one distance to the next, in dp. No pinch leaves the window, and Back doesn't either.
            fun pinch(vararg gaps: Int) {
                touch(ACTION_DOWN,0,100); touch(ACTION_POINTER_DOWN,20,100,second=100+gaps[0])
                for (gap in gaps) touch(ACTION_MOVE,40,100,second=100+gap)
                touch(ACTION_POINTER_UP,60,100,second=100+gaps.last()); touch(ACTION_UP,70,100)
            }
            commands.clear()
            val picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
            val filled = picture.width
            pinch(100,60); pinch(100,140,40); pinch(100,200); pinch(200,80,60)
            assertFalse(stream.back())
            pinch(100,200)
            assertTrue(picture.width > filled)
            find("Fit").performClick()
            assertEquals(filled,picture.width)
            assertTrue(commands.isEmpty())
            assertTrue(find("Zoom").isEnabled) // It leaves nothing.
            find("Desktop").performClick()
            assertEquals(listOf(listOf(12,0,0,0)),commands)
        }
    }
    @Test fun aWindowThatFillsThePhoneGivesWayALittle() {
        val part = Rect(2020,574,2560,1440)
        lateinit var picture: SurfaceView
        val seen = Rect()
        fun wait(done: () -> Boolean) { for (i in 0..100) { var ok = false; runner.runOnMainSync { ok = done() }; if (ok) return; android.os.SystemClock.sleep(20) }; fail() }
        fun clip() = Rect(picture.clipBounds).apply { offset(picture.left,picture.top) }
        runner.runOnMainSync {
            start(); stream.live(); stream.show(part); stream.cover(part,SurfaceControl.Transaction())
            picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
        }
        wait { tap(100); kinds.isNotEmpty() }
        android.os.SystemClock.sleep(400) // The zoom.
        runner.runOnMainSync {
            seen.set(clip()); commands.clear()
            touch(ACTION_DOWN,0,100); touch(ACTION_POINTER_DOWN,20,100,second=300)
            var last = seen.width()
            for (gap in listOf(180,140,80,20,2)) {
                touch(ACTION_MOVE,40,100,second=100+gap)
                val now = clip()
                // With animations switched off it just stops.
                if (!android.animation.ValueAnimator.areAnimatorsEnabled()) assertEquals(seen,now)
                else assertTrue("$gap: $now of $seen",now.width() < last && now.width() >= seen.width()*.94f-1)
                assertEquals(seen.exactCenterX(),now.exactCenterX(),1f); assertEquals(seen.exactCenterY(),now.exactCenterY(),1f)
                last = now.width()
            }
            touch(ACTION_MOVE,50,100,second=300) // The same way back, before anything grows.
            assertEquals(seen.width(),clip().width())
            touch(ACTION_MOVE,55,100,second=150); touch(ACTION_POINTER_UP,60,100,second=150); touch(ACTION_UP,70,100)
        }
        wait { clip() == seen }
        assertTrue(commands.isEmpty())
        runner.runOnMainSync { stream.close() }
    }
    @Test fun aPartOnePixelHighDoesNoHarm() {
        runner.runOnMainSync { start(width=5120,height=2880); stream.live() }
        val picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
        for ((part, visible) in listOf(Rect(0,2879,5120,2880) to 1,Rect(0,0,5120,2880) to picture.height)) {
            runner.runOnMainSync { stream.show(part) }
            android.os.SystemClock.sleep(600) // The zoom.
            assertEquals(visible,picture.clipBounds.height())
        }
    }
    @Test fun virtualKeysPreserveLinuxModifierGaps() = runner.runOnMainSync {
        start(); stream.live()
        for ((key, scan) in listOf(KeyEvent.KEYCODE_A to 30, KeyEvent.KEYCODE_S to 31,
            KeyEvent.KEYCODE_BACKSLASH to 43, KeyEvent.KEYCODE_Z to 44, KeyEvent.KEYCODE_SLASH to 53)) {
            commands.clear()
            stream.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN, key))
            assertEquals(listOf(listOf(3, scan, 1, 0), listOf(3, scan, 0, 0)), commands)
        }
        stream.close()
    }
    @Test fun secondFingerKeepsTheDrag() = runner.runOnMainSync {
        start(); stream.live()
        touch(ACTION_DOWN,0,120); touch(ACTION_MOVE,420,140)
        val held = commands.toList()
        touch(ACTION_POINTER_DOWN,450,140,second=300)
        assertEquals(held,commands)
        touch(ACTION_MOVE,460,150,second=330)
        assertEquals(listOf(257,0,0),commands.map { it.last() })
        // The first finger lifts, the second goes on without a jump.
        touch(ACTION_POINTER_UP,470,150,second=330,lifted=0)
        val before = commands.last()
        touch(ACTION_MOVE,480,331,id=1)
        assertEquals(1,commands.last().first())
        assertTrue(commands.last()[1]-before[1] in 1..900)
        touch(ACTION_UP,490,331,id=1)
        assertEquals(listOf(2,commands[commands.size-2][1],commands[commands.size-2][2],1),commands.last())
        assertTrue(kinds.none { it == 4 || it == 5 })
        stream.close()
    }
    @Test fun modifiersApplyToOneKey() = runner.runOnMainSync {
        start(); stream.live()
        fun tapKeys(vararg names: String) = names.forEach { name ->
            ArrayList<View>().also { stream.findViewsWithText(it,name,View.FIND_VIEWS_WITH_TEXT) }.single().performClick()
        }
        fun type(text: String) = @Suppress("DEPRECATION") stream.dispatchKeyEvent(KeyEvent(0,text,0,0))
        fun sent() = commands.map { it[1] to it[2] }.also { commands.clear() }
        fun chord(vararg codes: Int) = codes.map { it to 1 } + (codes.last() to 0) + codes.dropLast(1).map { it to 0 }
        touched = true
        tapKeys("Super"); type("ee"); assertEquals(chord(125,18)+chord(18),sent())
        tapKeys("Super","Super"); assertEquals(chord(125),sent())
        tapKeys("Shift","→","→"); assertEquals(chord(42,106)+chord(106),sent())
        tapKeys("Shift"); type("ñ"); assertEquals(listOf(listOf(3,0xd1,0,2)),commands); commands.clear()
        tapKeys("Shift","Shift"); type("a"); assertEquals(chord(30),sent())
        stream.close()
    }
    /** The buttons cover the row, so nobody would see that Ctrl still waits for the next letter. */
    @Test fun theSwipeForTheButtonsLetsCtrlGo() = runner.runOnMainSync {
        start(true,narrow=412); stream.live()
        stream.row.getChildAt(4).performClick()
        touch(ACTION_DOWN,0,850); touch(ACTION_MOVE,20,810); touch(ACTION_UP,40,810)
        assertEquals("Shown",find("Buttons").stateDescription)
        commands.clear()
        @Suppress("DEPRECATION") stream.dispatchKeyEvent(KeyEvent(0,"c",0,0))
        assertEquals(listOf(listOf(3,46,1,0),listOf(3,46,0,0)),commands)
    }
    @Test fun charactersOutsideTheUsLayoutGoWhole() = runner.runOnMainSync {
        start(); stream.live()
        fun key(code: Int, down: Int) = listOf(3,code,down,0)
        @Suppress("DEPRECATION") stream.dispatchKeyEvent(KeyEvent(0,"añ😀B",0,0))
        assertEquals(listOf(key(30,1),key(30,0),listOf(3,0xf1,0,2),listOf(3,0xf600,0,3),
            key(42,1),key(48,1),key(48,0),key(42,0)),commands)
        stream.close()
    }
    @Test fun laterKeysWaitBehindLongText() {
        fun type(c: Char) = stream.dispatchKeyEvent(KeyEvent(KeyEvent.ACTION_DOWN,KeyEvent.keyCodeFromString(when (c) {
            ' ' -> "SPACE"; '\n' -> "ENTER"; else -> c.uppercase() })))
        fun long() = @Suppress("DEPRECATION") stream.dispatchKeyEvent(KeyEvent(0,"a".repeat(100),0,0))
        fun down() = commands.filter { it[2] == 1 }.map { it[1] }
        runner.runOnMainSync {
            start { text -> (text == "x\ny").also { if (it) commands += listOf(7,0,0,0) } }; stream.live()
            long(); type(' '); type('\n')
            @Suppress("DEPRECATION") stream.dispatchKeyEvent(KeyEvent(0,"x\ny",0,0))
            ArrayList<View>().also { stream.findViewsWithText(it,"→",View.FIND_VIEWS_WITH_TEXT) }.single().performClick()
            assertEquals(List(29) { 30 },down()) // Looking at the clipboard took one turn.
        }
        android.os.SystemClock.sleep(400)
        runner.runOnMainSync {
            assertEquals(List(100) { 30 }+57+28+106,down())
            assertEquals(listOf(listOf(3,28,0,0),listOf(7,0,0,0),listOf(6,47,0,0),listOf(3,106,1,0)),commands.takeLast(5).dropLast(1))
            type('b')
            assertEquals(48,down().last())
            commands.clear(); long(); stream.release()
        }
        android.os.SystemClock.sleep(100)
        runner.runOnMainSync { assertEquals(29,down().size); assertEquals(5,kinds.last()); stream.close() }
    }
    @Test fun twoFingerLock() = runner.runOnMainSync {
        start(); stream.live()
        fun begin() { touch(ACTION_DOWN,0,100); touch(ACTION_POINTER_DOWN,20,100,second=150) }
        fun end() { touch(ACTION_POINTER_UP,80,100,second=150); touch(ACTION_UP,90,100) }
        begin(); end()
        assertEquals(listOf(259,3),commands.map { it.last() })
        commands.clear()
        begin(); touch(ACTION_MOVE,40,120,second=170); touch(ACTION_MOVE,60,130,second=270); end()
        assertEquals(listOf(4,4),kinds)
        assertTrue(commands.all { it[1] == 0 && it[2] < 0 })
        commands.clear()
        begin(); touch(ACTION_MOVE,50,100,y=240,second=150); end()
        assertEquals(4,kinds.single())
        assertTrue(commands.single()[1] > 0 && commands.single()[2] == 0)
        commands.clear()
        val picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
        val initial = picture.width
        begin(); touch(ACTION_MOVE,40,100,second=350)
        assertTrue(kotlin.math.abs(initial*4-picture.width) <= 4)
        val offset = picture.left
        touch(ACTION_MOVE,60,130,second=380); end()
        assertTrue(picture.left > offset)
        assertTrue(commands.isEmpty())
        val panned = picture.left
        touch(ACTION_DOWN,100,100)
        assertEquals(panned,picture.left)
        assertTrue(commands.isEmpty())
        touch(ACTION_UP,150,100)
        assertEquals(listOf(1),kinds)
        assertEquals(panned,picture.left)
        tap(100)
        assertEquals(listOf(1,2,2),kinds)
        assertEquals(listOf(257,1),commands.takeLast(2).map { it.last() })
        stream.close()
    }
    @Test fun slowScrollAddsUp() = runner.runOnMainSync {
        start(); stream.live()
        val dp = stream.resources.displayMetrics.density
        touch(ACTION_DOWN,0,100); touch(ACTION_POINTER_DOWN,20,100,second=150); touch(ACTION_MOVE,40,120,second=170)
        commands.clear()
        // One second at 240 samples a second and 24 dp, about 4 mm: 0.4 units a sample, 96 in all.
        for (i in 1..240) touch(ACTION_MOVE,40+i*1000L/240,120,second=170,offsetPx=i*.1f*dp)
        assertTrue(commands.all { it[0] == 4 && it[1] == 0 && it[2] < 0 })
        assertEquals(-96f,commands.sumOf { it[2] }.toFloat(),1f)
        stream.close()
    }
    /** Upright "Zoom" lets the whole monitor fill the height, whatever its shape, and the buttons go. */
    @Test fun theDesktopFillsTheHeight() = runner.runOnMainSync {
        runner.targetContext.getSharedPreferences("once",0).edit().remove("buttons").commit()
        for ((width, height) in listOf(2560 to 1440, 3440 to 1440, 1920 to 1200, 5120 to 1440)) {
            start(width = width,height = height); stream.live()
            val picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
            fun seen() = Rect(picture.clipBounds).apply { offset(picture.left,picture.top) }
            val fits = seen()
            assertEquals("Shown",find("Buttons").stateDescription)
            find("Zoom").performClick()
            assertEquals("$width x $height",Rect(0,fits.top,stream.width,stream.height),seen())
            assertEquals(stream.height-fits.top.toFloat(),picture.height.toFloat(),2f)
            assertEquals("Hidden",find("Buttons").stateDescription)
            commands.clear()
            // Two fingers: sideways along the desktop, up and down as with a wheel.
            fun two(x: Int, y: Int) { val left = picture.left
                touch(ACTION_DOWN,0,150,400); touch(ACTION_POINTER_DOWN,10,150,400,second=250); for (i in 1..4) touch(ACTION_MOVE,20L+10*i,150+x*i,400+y*i,second=250+x*i)
                touch(ACTION_POINTER_UP,70,150+4*x,400+4*y,second=250+4*x); touch(ACTION_UP,80,150+4*x,400+4*y); if (x != 0) assertTrue(picture.left > left) }
            two(20,0); assertTrue("$commands",commands.isEmpty()); two(0,-20); assertEquals(setOf(4),kinds.toSet())
            // At a slant it is what it was when the fingers left their place, however they go on.
            val left = picture.left; commands.clear()
            touch(ACTION_DOWN,0,150,400); touch(ACTION_POINTER_DOWN,10,150,400,second=250)
            for ((x, y) in listOf(8 to 25,40 to 32,90 to 36)) touch(ACTION_MOVE,20,150-x,400-y,second=250-x)
            touch(ACTION_POINTER_UP,70,60,364,second=160); touch(ACTION_UP,80,60,364)
            assertEquals(left,picture.left); assertEquals(setOf(4),kinds.toSet())
            find("Fit").performClick()
            assertEquals(fits,seen()); assertEquals("Shown",find("Buttons").stateDescription)
            stream.close()
            // Turned with it, on a wide monitor it is nearer than two fingers get there. They take it from where it is.
            fun zoom() = Stream::class.java.getDeclaredField("zoom").apply { isAccessible = true }
            val tall = (stream.height-fits.top)/fits.height().toFloat()
            start(true,width = width,height = height); stream.live(); zoom().setFloat(stream,tall)
            touch(ACTION_DOWN,0,300); touch(ACTION_POINTER_DOWN,10,300,second=400); for (gap in listOf(120,140,160)) touch(ACTION_MOVE,20,300,second=300+gap)
            touch(ACTION_POINTER_UP,30,300,second=460); touch(ACTION_UP,40,300)
            assertTrue("$width x $height: $tall, then ${zoom().getFloat(stream)}",zoom().getFloat(stream) >= tall-.01f)
            stream.close()
        }
    }
    @Test fun oneButtonLeadsToTheWindowAndBack() {
        var asked = 0
        runner.runOnMainSync {
            start(); stream.live(); stream.fills(true) { asked++; stream.filling(true) }
            find("Fill screen").performClick(); find("Fill screen").performClick()
            assertEquals(1,asked)
            stream.show(Rect(400,0,900,1000)); stream.cover(Rect(400,0,900,1000),SurfaceControl.Transaction()); stream.filling(false)
        }
        until("no window") { (0 until stream.tools.childCount).any { stream.tools.getChildAt(it).contentDescription == "Desktop" } }
        runner.runOnMainSync { commands.clear(); touched = true; find("Desktop").performClick(); assertTrue(commands.isEmpty()) } // The second tap of a quick two.
        Thread.sleep(600)
        runner.runOnMainSync { find("Desktop").performClick(); assertEquals(listOf(listOf(12,0,0,0)),commands); stream.close() }
    }
    @Test fun zoomedPicturePansBeforePinching() = runner.runOnMainSync {
        for ((zoomed, y, pinch) in listOf(Triple(true,200,false), Triple(true,710,false),
            Triple(false,200,false), Triple(true,200,true))) {
            start(); stream.live()
            val picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
            // By two fingers so far that there is still room below the picture.
            if (zoomed) Stream::class.java.run {
                getDeclaredField("zoom").apply { isAccessible = true }.setFloat(stream,2.5f)
                getDeclaredMethod("viewport",Boolean::class.java).apply { isAccessible = true }.invoke(stream,true)
            }
            fun begin(at: Int = y) { touch(ACTION_DOWN,0,100,at); touch(ACTION_POINTER_DOWN,20,100,at,200) }
            fun end(at: Int = y) { touch(ACTION_POINTER_UP,100,100,at,200); touch(ACTION_UP,110,100,at) }
            begin(); end()
            assertEquals(listOf(259,3),commands.map { it.last() })
            commands.clear()
            begin()
            val width = picture.width
            val left = picture.left
            touch(ACTION_MOVE,40,132,y,232)
            touch(ACTION_MOVE,55,145,y,248)
            assertEquals(width,picture.width)
            if (zoomed && y == 200) {
                assertTrue(picture.left > left)
                if (pinch) {
                    touch(ACTION_MOVE,70,150,y,262)
                    assertEquals(width,picture.width)
                    touch(ACTION_MOVE,80,155,y,274)
                    assertEquals(width,picture.width)
                    touch(ACTION_MOVE,90,160,y,290)
                    assertTrue(picture.width > width)
                } else {
                    touch(ACTION_MOVE,85,310,y,410)
                    end()
                    val panned = picture.left
                    assertTrue(panned+width/2 > stream.width)
                    begin()
                    assertEquals(panned,picture.left)
                    touch(ACTION_MOVE,40,132,y,232)
                    assertTrue(picture.left > panned)
                }
                assertTrue(commands.isEmpty())
            } else {
                assertEquals(listOf(4,4),kinds)
                assertEquals(left,picture.left)
            }
            end()
            if (zoomed && y == 200 && !pinch) {
                val center = stream.width/2f
                val anchor = (center-picture.left)/picture.width
                begin(710); touch(ACTION_MOVE,40,80,710,220); end(710)
                assertEquals(center,picture.left+anchor*picture.width,2f)
                val panned = picture.left
                touch(ACTION_DOWN,150,110); touch(ACTION_MOVE,180,127); touch(ACTION_UP,190,127)
                assertEquals(panned,picture.left)
                assertTrue(kinds.all { it == 1 })
                val x = panned + commands.first()[1]*picture.width/65535f
                assertEquals(stream.width/2f,x,2f)
                commands.clear()
                touch(ACTION_DOWN,0,310); touch(ACTION_POINTER_DOWN,20,310,y,410)
                touch(ACTION_MOVE,50,20,y,120); end()
                val returned = picture.left
                assertTrue(commands.isEmpty())
                begin(); end()
                assertEquals(listOf(1),kinds)
                assertEquals(returned,picture.left)
                begin(); end()
                assertEquals(listOf(259,3),commands.takeLast(2).map { it.last() })
            }
            stream.close(); commands.clear()
        }
    }
    @Test fun revealStaysLocal() = runner.runOnMainSync {
        start(true); stream.live()
        touch(ACTION_DOWN,0,100)
        touch(ACTION_POINTER_DOWN,20,100,second=845)
        touch(ACTION_POINTER_UP,40,100,second=845)
        touch(ACTION_UP,60,100)
        assertEquals(listOf(259,3),commands.map { it.last() }) // Two fingers mean the same there as in the middle.
        commands.clear()
        // First a little inwards and then down: neither the pointer nor a held button.
        touch(ACTION_DOWN,0,845,200); touch(ACTION_MOVE,150,830,203); touch(ACTION_MOVE,450,825,300); touch(ACTION_UP,460,825,300)
        assertTrue(commands.isEmpty())
        touch(ACTION_DOWN,0,850); touch(ACTION_MOVE,40,755); touch(ACTION_UP,50,755)
        assertTrue(commands.isEmpty())
        assertEquals("Shown",find("Buttons").stateDescription)
        assertTrue(stream.back())
        assertEquals("Hidden",find("Buttons").stateDescription)
        assertFalse(stream.back())
        stream.close()
    }
    @Test fun theNameThatIsVerifiedComesFirstAndTheLastOneStays() = runner.runOnMainSync {
        start(); stream.live(); stream.header("studio",18)
        val long = "m".repeat(63)
        for ((names, shown) in listOf("" to "studio", "macbook" to "studio › macbook", "$long\nden" to "studio › … › den", "" to "studio")) {
            stream.way(names)
            val line = find((listOf("studio")+names.split('\n').filter { it.isNotEmpty() }).joinToString(" › ")) as android.widget.TextView
            assertEquals(shown,line.text.toString())
        }
        stream.way(long)
        val line = find("studio › $long") as android.widget.TextView
        assertTrue(line.text.toString(),line.text.startsWith("studio › m") && '…' in line.text && line.paint.measureText(line.text.toString()) <= line.width)
        stream.way("macbook")
        stream.hold() // Another app is in front for a moment. The computer doesn't say it again afterwards.
        assertEquals("studio › macbook",line.text.toString())
        stream.header("den",18) // Another computer: nothing of the last one stays.
        assertEquals("den",line.text.toString())
        stream.close()
    }
    @Test fun buttonsLieOverThePictureAndMoveNothing() {
        val once = runner.targetContext.getSharedPreferences("once",android.content.Context.MODE_PRIVATE)
        runner.runOnMainSync {
            start(true); stream.live()
            val picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
            fun place() = listOf(picture.left,picture.top,picture.right,picture.bottom)
            val before = place()
            val toggle = find("Buttons")
            assertEquals("Hidden",toggle.stateDescription)
            // Beside the line a tap still means the button. Anything else there belongs to the picture.
            val y = (toggle.top+toggle.height/2)/stream.resources.displayMetrics.density
            touch(ACTION_DOWN,0,40,y.toInt()); touch(ACTION_UP,70,40,y.toInt())
            assertEquals("Shown",toggle.stateDescription)
            assertTrue(commands.isEmpty())
            assertEquals(before,place())
            // A finger on the picture puts them away and does there what it always does.
            touch(ACTION_DOWN,100,300,100)
            assertEquals("Hidden",toggle.stateDescription)
            touch(ACTION_UP,170,300,100)
            assertEquals(listOf(257,1),commands.map { it.last() })
            commands.clear()
            touch(ACTION_DOWN,1000,40,y.toInt()); touch(ACTION_MOVE,1020,90,y.toInt()); touch(ACTION_UP,1040,90,y.toInt())
            assertTrue(kinds.isNotEmpty() && kinds.all { it == 1 })
            assertEquals("Hidden",toggle.stateDescription)
            stream.close(); commands.clear()
            // Below the whole monitor they stay as they were left, also the next time.
            once.edit().remove("buttons").commit()
            start(); stream.live()
            assertEquals("Shown",find("Buttons").stateDescription)
            tap(100)
            assertEquals("Shown",find("Buttons").stateDescription)
            find("Buttons").performClick()
            stream.close()
            start(); stream.live()
            assertEquals("Hidden",find("Buttons").stateDescription)
            find("Buttons").performClick()
            stream.close()
        }
    }
    @Test fun aNewValueLaysOutNothingBesideTheKeysOnItsSide() = runner.runOnMainSync {
        start(true); stream.header("studio",8)
        val d = stream.resources.displayMetrics.density
        stream.measure(View.MeasureSpec.makeMeasureSpec(stream.width,View.MeasureSpec.EXACTLY),View.MeasureSpec.makeMeasureSpec((150*d).toInt(),View.MeasureSpec.EXACTLY))
        stream.layout(0,0,stream.width,(150*d).toInt())
        assertFalse(stream.isLayoutRequested)
        for (ms in listOf(9,18,128)) stream.header("studio",ms)
        assertFalse(stream.isLayoutRequested)
        // Wherever the camera is, the button stays on what is left of the line.
        val title = Stream::class.java.getDeclaredMethod("title",Int::class.java,Int::class.java,Rect::class.java).apply { isAccessible = true }
        for (hole in listOf(20..50,60..90,183..201,350..380)) {
            title.invoke(stream,(32*d).toInt(),(150*d).toInt(),Rect(0,(hole.first*d).toInt(),(32*d).toInt(),(hole.last*d).toInt()))
            val button = find("Buttons")
            assertTrue("$hole",button.top >= 0 && button.bottom <= 150*d)
        }
        stream.close()
    }
    @Test fun aTabletOnItsSideAsksForItsWholeScreen() = runner.runOnMainSync {
        start(true,narrow = 800); stream.live(); touched = true
        val all = stream.context.getSystemService(android.view.WindowManager::class.java)!!.currentWindowMetrics
        val no = all.windowInsets.getInsetsIgnoringVisibility(WindowInsets.Type.displayCutout())
        val line = maxOf((32*stream.resources.displayMetrics.density).roundToInt(),all.windowInsets.getInsetsIgnoringVisibility(WindowInsets.Type.displayCutout() or WindowInsets.Type.statusBars()).top)
        stream.ask()
        val (_, x, y) = commands.single()
        assertEquals((all.bounds.height()-no.bottom-line).toFloat()/(all.bounds.width()-no.left-no.right),y.toFloat()/x,.01f)
        stream.close()
    }
    private lateinit var app: Main
    private fun field(name: String) = Main::class.java.getDeclaredField(name).apply { isAccessible = true }
    private fun <T> main(block: () -> T): T { var out: T? = null; runner.runOnMainSync { out = block() }; @Suppress("UNCHECKED_CAST") return out as T }
    private fun until(what: String, ready: () -> Boolean) { val end = SystemClock.uptimeMillis()+10_000; while (!main(ready)) { assertTrue(what,SystemClock.uptimeMillis() < end); Thread.sleep(20) } }
    private fun buttons() = find("Buttons").stateDescription
    private fun see(part: Rect) { stream.show(part); stream.cover(part,SurfaceControl.Transaction()) }
    /** A session in the app's real window, for what Android itself adds: Back, notices, the keyboard. It shows a picked window. */
    private fun inTheApp(test: () -> Unit) {
        app = runner.startActivitySync(Intent(runner.targetContext,Main::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) as Main
        try {
            until("no start page") { field("editing").getBoolean(app) || field("listed").getBoolean(app) }
            main {
                val call = Class.forName("org.lumen.Main\$Call").declaredConstructors.first { it.parameterCount == 5 }.apply { isAccessible = true }
                    .newInstance(app,3,"studio",Device("00000a","studio",false),false)
                field("call").set(app,call)
                call.javaClass.getMethod("open").invoke(call)
                stream = field("stream").get(app) as Stream
            }
            until("no page") { stream.width > 0 && stream.surface != null }
            main { stream.live(); (field("root").get(app) as ViewGroup).removeView(field("opening").get(app) as View)
                Main::class.java.getDeclaredMethod("bars").apply { isAccessible = true }.invoke(app); see(Rect(400,0,900,1000)) }
            until("no window") { stream.part && buttons() == "Hidden" && app.hasWindowFocus() }
            Thread.sleep(600) // Android's line fades.
            test()
        } finally { app.finish() }
    }
    @Test fun theListStaysAndKeepsWhatItKnowsButNotFromLongAgo() {
        app = runner.startActivitySync(Intent(runner.targetContext,Main::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) as Main
        val share = Share::class.java.getDeclaredField("current").apply { isAccessible = true }
        try {
            until("no start page") { field("editing").getBoolean(app) || field("listed").getBoolean(app) }
            main {
                fun views(v: View): List<View> = listOf(v)+if (v is ViewGroup) (0 until v.childCount).flatMap { views(v.getChildAt(it)) } else emptyList()
                fun rows() = views(field("cover").get(app) as View).filter { it.tag == "status" }.map { (it as android.widget.TextView).text.toString() }.take(2)
                fun home() { Main::class.java.getDeclaredMethod("home",String::class.java,String::class.java).apply { isAccessible = true }.invoke(app,null,null) }
                field("devices").set(app,listOf(Device("00000a","studio",false),Device("01020b","workstation",false)))
                @Suppress("UNCHECKED_CAST") (field("states").get(app) as MutableMap<String,Int>).putAll(listOf("00000a" to 0,"01020b" to 2))
                val known = listOf("Ready","No answer")
                home()
                val page = field("cover").get(app)
                assertEquals(known,rows())
                home()
                assertSame("nothing has changed",page,field("cover").get(app))
                share.set(null,Share())
                home()
                assertNotSame("sharing is on",page,field("cover").get(app))
                assertEquals(known,rows())
                share.set(null,null)
                for ((gone,expected) in listOf(1_000 to known,61_000 to listOf("Checking…","Checking…"))) {
                    runner.callActivityOnStop(app)
                    field("left").setLong(app,SystemClock.elapsedRealtime()-gone)
                    runner.callActivityOnStart(app)
                    assertEquals("back after $gone ms",expected,rows())
                }
            }
        } finally { share.set(null,null); app.finish() }
    }
    /** The new pairing has the id of the old one. */
    @Test fun aBlockedComputerPairedAgainOpens() {
        val grant = java.nio.ByteBuffer.allocate(15).putInt(1).put(1).putInt(1).put(4).putInt(1).put(9).array()
        val id = java.util.HexFormat.of().formatHex(java.security.MessageDigest.getInstance("SHA-256").digest(byteArrayOf(9)))
        val vault = Vault(runner.targetContext)
        fun pair() { vault.stage("blocked-test",id,grant); vault.commit(id,grant) }
        app = runner.startActivitySync(Intent(runner.targetContext,Main::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)) as Main
        fun home(forget: String?, open: String?) { Main::class.java.getDeclaredMethod("home",String::class.java,String::class.java).apply { isAccessible = true }.invoke(app,forget,open) }
        @Suppress("UNCHECKED_CAST") fun known() = (field("devices").get(app) as List<Device>).any { it.id == id }
        try {
            until("no start page") { field("editing").getBoolean(app) || field("listed").getBoolean(app) }
            pair(); main { home(null,null) }
            until("not in the list") { known() }
            @Suppress("UNCHECKED_CAST") main { (field("states").get(app) as MutableMap<String,Int>)[id] = 4; home(id,null) }
            assertFalse("a forgotten one can still be tapped",main { known() })
            until("not forgotten") { vault.all().none { it.id == id } }
            pair(); main { home(null,id) }
            // Without a network the attempt ends at once, and its reason stands in the list.
            until("nothing opens") { field("stream").get(app) != null || (field("banner").get(app) as Triple<*,*,*>).first != null }
            assertNull("its menu opens",main { field("dialog").get(app) })
        } finally { app.finish(); runCatching { vault.forget(id) } }
    }
    @Test fun aLostConnectionTakesTheWayOnWithIt() = inTheApp {
        fun name() = main { (Stream::class.java.getDeclaredField("host").apply { isAccessible = true }.get(stream) as android.widget.TextView).contentDescription }
        main { stream.way("macbook") }
        assertEquals("studio › macbook",name())
        main { val call = field("call").get(app)!!; call.javaClass.getMethod("failed",Int::class.java).apply { isAccessible = true }.invoke(call,2) }
        assertEquals("studio",name())
    }
    @Test fun afterAnOutageTheRowSaysHowTheComputerIsAndOnlyAShownWindowIsRemembered() {
        for (closed in listOf(false,true)) inTheApp {
            val whole = java.nio.ByteBuffer.allocate(8).putShort(0).putShort(0).putShort(2560).putShort(1440).array()
            main {
                field("devices").set(app,listOf(Device("00000a","studio",false)))
                field("mark").set(app,Mark("Files",7)); field("lostAt").setLong(app,1)
                val call = field("call").get(app)!!
                call.javaClass.getMethod("event",Int::class.java,Int::class.java,ByteArray::class.java).invoke(call,21,0,if (closed) whole else byteArrayOf(1,-112,0,0,1,-12,3,-24))
            }
            until("the window") { stream.part != closed }
            main { val call = field("call").get(app)!!; call.javaClass.getMethod("failed",Int::class.java).apply { isAccessible = true }.invoke(call,2) }
            fun shown(text: String) = ArrayList<View>().also { app.window.decorView.findViewsWithText(it,text,View.FIND_VIEWS_WITH_TEXT) }.isNotEmpty()
            assertTrue(main { shown("The connection to studio was lost.") && !shown("Ready") })
            assertEquals(!closed,main { (field("lost").get(app) as Pair<*,*>).second != null })
        }
    }
    /** Between a word from the computer and the page that shows it, a tap still means the old page. */
    @Test fun theDigitsCountOnlyOnAPageThatShowsThatTheComputerAsks() = inTheApp {
        val type = Class.forName("org.lumen.Main\$Call")
        val call = main {
            type.declaredConstructors.first { it.parameterCount == 5 }.apply { isAccessible = true }.newInstance(app,1,"studio",null,false).also { call ->
                field("call").set(app,call)
                type.getDeclaredField("comparison").apply { isAccessible = true }.set(call,Comparison())
                Main::class.java.declaredMethods.first { it.name == "pairing" && it.parameterCount == 3 }.apply { isAccessible = true }.invoke(app,call,"Compare","123456")
            }
        }
        fun event(kind: Int, seq: Int) = type.getMethod("event",Int::class.java,Int::class.java,ByteArray::class.java).invoke(call,kind,seq,byteArrayOf()) as Int
        fun tapped(): Int {
            val page = (field("dialog").get(app) as android.app.Dialog).window!!.decorView
            ArrayList<View>().also { page.findViewsWithText(it,"Codes match",View.FIND_VIEWS_WITH_TEXT) }.single().run { if (isEnabled) performClick() }
            return event(16,0)
        }
        until("the first tap") { tapped() == 1 }
        main { event(25,1); assertEquals(0,event(16,0)); assertEquals(0,tapped()); event(25,0); assertEquals(0,tapped()) }
        main { assertEquals(0,tapped()) } // Shown, but not long enough to be meant.
        until("it can be confirmed again") { tapped() == 1 }
    }
    @Test fun aNoticeMakesRoomForTheButtons() = inTheApp {
        main { Main::class.java.declaredMethods.first { it.name == "say" && it.parameterCount == 3 }.apply { isAccessible = true }.invoke(app,"Copied",60_000L,{}) }
        val notice = main { field("notice").get(app) as View }
        until("no notice") { notice.height > 0 }
        main { find("Buttons").performClick() }
        until("it covers them") { stream.tools.translationY == 0f && notice.translationY+notice.height <= stream.tools.top }
    }
    @Test fun backPutsTheButtonsAwayBeforeItAsks() = inTheApp {
        assumeTrue(main { stream.rootWindowInsets.getInsets(WindowInsets.Type.systemGestures()).left } > 0)
        fun question() = field("dialog").get(app) as android.app.Dialog?
        val (w, h) = main { app.window.decorView.run { width to height } }
        fun swipe() = shell("input swipe 2 ${h/2} ${w/2} ${h/2} 150")
        main { find("Buttons").performClick() }
        swipe(); until("they stay") { buttons() == "Hidden" }
        Thread.sleep(500); assertNull(main(::question))
        swipe(); until("no question") { question() != null }
    }
    private fun shell(command: String) = android.os.ParcelFileDescriptor.AutoCloseInputStream(runner.uiAutomation.executeShellCommand(command)).use { it.readBytes() }
    /** Real fingers. Android's swipe from the top begins on more than its own line, and the button reaches into that. */
    @Test fun aTapBelowTheLineIsTheButtonsAndASwipeAndroids() = inTheApp {
        val button = main { find("Buttons") }; val d = stream.resources.displayMetrics.density
        val x = main { val at = IntArray(2); button.getLocationOnScreen(at); at[0]+button.width/2 }
        for (y in listOf(20,32,38,44,47)) {
            val before = main(::buttons)
            shell("input tap $x ${(y*d).toInt()}")
            until("a tap at $y dp") { buttons() != before }
        }
        fun line() = runner.uiAutomation.takeScreenshot()!!.let { android.graphics.Bitmap.createBitmap(it,0,0,it.width,button.height) }
        Thread.sleep(500)
        val before = main(::buttons); val ours = line()
        for (y in listOf(2,20,40)) {
            shell("input swipe $x ${(y*d).toInt()} $x ${(300*d).toInt()} 200")
            assertEquals("a swipe from $y dp",before,main(::buttons))
            if (y > 2) continue
            Thread.sleep(400); assertFalse("Android's line stays away",line().sameAs(ours))
            val end = SystemClock.uptimeMillis()+15_000
            while (!line().sameAs(ours)) { assertTrue("Android's line stays",SystemClock.uptimeMillis() < end); Thread.sleep(200) }
        }
    }
    /** Wherever the picture is, a tap clicks and a finger along the edge moves the pointer. A swipe into it is Android's and does nothing here. */
    @Test fun theEdgesOfThePictureBelongToIt() = inTheApp {
        @Suppress("UNCHECKED_CAST") fun <T> get(name: String): T = Stream::class.java.getDeclaredField(name).apply { isAccessible = true }.get(stream) as T
        val d = stream.resources.displayMetrics.density; val own = main { stream.rootWindowInsets.getInsets(WindowInsets.Type.systemGestures()) }
        assumeTrue(own.left > 0 && own.top > 0)
        val pad = Rect(get<Rect>("pad")).apply { val at = main { IntArray(2).also(stream::getLocationOnScreen) }; offset(at[0],at[1]) }
        val far = (90*d).toInt(); val y = pad.centerY(); val x = pad.width()*3/4; val near = (4*d).toInt()
        fun point() = get<Float>("rx") to get<Float>("ry")
        for ((what, at, along) in listOf(Triple("left",pad.left+near to y,0 to far),Triple("right",pad.right-near to y,0 to -far),
            Triple("top",x to pad.top+near,-far to 0),Triple("bottom",x to pad.bottom-near,null))) {
            val (a, b) = at
            Thread.sleep(400); val before = get<Long>("tapAt")
            shell("input tap $a $b"); until("a tap at the $what") { get<Long>("tapAt") > before }
            if (along == null) continue // A swipe there can change the app.
            Thread.sleep(400); val was = point(); val tapped = get<Long>("tapAt")
            shell("input swipe $a $b ${a+along.first} ${b+along.second} 250")
            assertNotEquals("along the $what",was,point())
            assertTrue("no click at the $what",get<Long>("tapAt") <= tapped)
        }
        val was = point()
        for (i in 1..4) if (main { field("dialog").get(app) } == null) { // Android's Back. On a busy machine it can miss one.
            Thread.sleep(1000); shell("input swipe ${pad.left+near} $y ${pad.centerX()} $y 150"); Thread.sleep(1000)
        }
        until("Android has it") { field("dialog").get(app) != null }
        assertEquals(was,point()); assertEquals(-301L,get<Long>("tapAt")); assertEquals("STOP",get<Any>("stroke").toString())
    }
    @Test fun fromAWindowToTheDesktopOneTypesOnAsLarge() = inTheApp {
        fun get(name: String) = Stream::class.java.getDeclaredField(name).apply { isAccessible = true }.get(stream)
        app.requestedOrientation = android.content.pm.ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE
        until("not on its side") { stream.width > stream.height }
        main { find("Buttons").performClick(); find("Keyboard").performClick() }
        until("no keyboard") { get("low") == true }
        main { find("Buttons").performClick(); find("Desktop").performClick(); see(Rect(0,0,2560,1440)) }
        until("no whole monitor") { !stream.part && get("goal") == Rect(0,0,2560,1440) }
        val (zoom, usual) = main { get("zoom") as Float to get("usual") as Float }
        assertTrue("$usual",usual > 1); assertEquals(usual,zoom)
        fun pointer(on: String) = main {
            val frame = get("frame") as Rect
            val x = get("ox") as Float+get("rx") as Float*get("scale") as Float; val y = get("oy") as Float+get("ry") as Float*get("scale") as Float
            assertTrue("$on: $x $y outside $frame",frame.contains(x.toInt(),y.toInt()))
        }
        pointer("desktop")
        main { see(Rect(0,0,2400,1100)) } // A window comes by itself. Its strip shows the pointer, too.
        until("no window") { stream.part && get("goal") == Rect(0,0,2400,1100) }
        Thread.sleep(400) // Whatever moves has arrived.
        pointer("window")
    }
    @Test fun theFullHeightOutlastsTheKeyboardButNotAWindow() = inTheApp {
        fun get(name: String) = Stream::class.java.getDeclaredField(name).apply { isAccessible = true }.get(stream)
        val whole = Rect(0,0,2560,1440)
        fun settled(part: Rect) { until("no $part") { get("goal") == part }; Thread.sleep(400) } // With the movement.
        main { see(whole) }; settled(whole)
        val fits = main { Rect(get("frame") as Rect) }
        main { find("Zoom").performClick() }
        val (tall, zoom) = main { Rect(get("frame") as Rect) to get("zoom") as Float }
        assertTrue("$tall $fits",tall.height() > fits.height()*2)
        for (moved in listOf(0f,900f)) {
            main { find("Keyboard").performClick() }; until("no keyboard") { get("keys") == true }
            main { Stream::class.java.getDeclaredMethod("move",Float::class.java,Float::class.java).apply { isAccessible = true }.invoke(stream,moved,0f); stream.back() }
            until("the keyboard stays") { get("keys") == false }
            main {
                assertEquals(tall,get("frame")); assertEquals(zoom,get("zoom")); assertEquals("Hidden",buttons())
                val x = get("ox") as Float+get("rx") as Float*get("scale") as Float
                assertTrue("pointer at $x after $moved",x >= tall.left && x < tall.right)
            }
        }
        val part = Rect(400,0,900,1000)
        main { see(part) }; settled(part); main { assertEquals(1f,get("zoom")) }
        main { see(whole) }; settled(whole)
        main { assertEquals(1f,get("zoom")); assertEquals(fits,get("frame")) }
    }
    @Test fun thePictureFollowsWhereOneTypesButNeverUnderAFinger() = inTheApp {
        fun <T> get(name: String): T = Stream::class.java.getDeclaredField(name).apply { isAccessible = true }.get(stream).let { @Suppress("UNCHECKED_CAST") (it as T) }
        fun at() = main { get<Float>("ox") to get<Float>("oy") }
        fun seen(x: Int, y: Int) = get<Rect>("frame").contains((get<Float>("ox")+x*get<Float>("scale")).toInt(),(get<Float>("oy")+y*get<Float>("scale")).toInt())
        fun typed(x: Int, y: Int) { main { stream.typed(x,y) }; Thread.sleep(800) } // It may have to wait, and then it moves.
        fun move(dx: Float, dy: Float) = main { Stream::class.java.getDeclaredMethod("move",Float::class.java,Float::class.java).apply { isAccessible = true }.invoke(stream,dx,dy) }
        main { see(Rect(0,0,2560,1440)) }; until("no whole monitor") { get<Rect>("goal") == Rect(0,0,2560,1440) }; Thread.sleep(400)
        val fits = at(); typed(100,1400); assertEquals("without a keyboard",fits,at())
        main { if (buttons() == "Hidden") find("Buttons").performClick(); find("Keyboard").performClick() }
        until("no keyboard") { get("keys") }; Thread.sleep(800)
        val still = at()
        val (x, y) = main { val f = get<Rect>("frame"); val s = get<Float>("scale"); ((f.centerX()-still.first)/s).toInt() to ((f.centerY()-still.second)/s).toInt() }
        typed(x,y); assertEquals("in the middle",still,at())
        typed(100,1400); assertTrue("at the lower left",main { seen(100,1400) })
        val first = get<Long>("slid")
        main { stream.typed(2500,40); stream.typed(100,1400); stream.typed(2500,40) }; Thread.sleep(800)
        assertTrue("at the upper right",main { seen(2500,40) })
        val second = get<Long>("slid"); assertTrue("${second-first} ms apart",second-first >= 500)
        main { stream.typed(100,1400) }; Thread.sleep(50); val soon = get<Long>("slid"); Thread.sleep(800); assertTrue(soon == second || soon-second >= 500)
        val now = SystemClock.uptimeMillis(); val before = at()
        main { touch(ACTION_DOWN,now,200,150) }; typed(2500,40); assertEquals("under a finger",before,at())
        main { touch(ACTION_UP,now+900,200,150) }
        main { touch(ACTION_DOWN,now+1000,100,20) } // On the name. Nothing takes it, so Android never says that the finger has gone.
        typed(2500,40); assertTrue("after a touch that nothing took",main { seen(2500,40) }); typed(100,1400)
        move(3000f,-2000f); val hand = at(); assertNotEquals(before,hand)
        typed(100,1400); assertEquals("after a move by hand",hand,at())
        typed(2500,40); typed(100,1400); assertTrue("once it was in view again",main { seen(100,1400) })
        move(3000f,-2000f); main { see(Rect(0,0,2400,1400)) }; until("no other window") { get<Rect>("goal") == Rect(0,0,2400,1400) }; Thread.sleep(400)
        typed(100,1300); assertTrue("in another window",main { seen(100,1300) })
    }
    @Test fun keysInHalfAScreenPutTheButtonsAway() = inTheApp {
        main {
            see(Rect(0,0,2560,1440))
            stream.layoutParams = android.widget.FrameLayout.LayoutParams(-1,(230*stream.resources.displayMetrics.density).toInt())
        }
        until("no whole monitor") { !stream.part }
        if (main(::buttons) == "Hidden") main { find("Buttons").performClick() }
        main { find("Keyboard").performClick() }
        until("they cover the picture") { stream.rootWindowInsets.isVisible(WindowInsets.Type.ime()) && buttons() == "Hidden" }
        main { stream.back() }
        until("they don't come back") { buttons() == "Shown" }
    }
}
