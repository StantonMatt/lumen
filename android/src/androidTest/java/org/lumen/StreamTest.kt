package org.lumen

import android.content.res.Configuration
import android.graphics.Rect
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.MotionEvent.*
import android.view.SurfaceControl
import android.view.SurfaceView
import android.view.View
import androidx.test.platform.app.InstrumentationRegistry
import kotlin.math.roundToInt
import org.junit.Assert.*
import org.junit.Test

class StreamTest {
    private val runner = InstrumentationRegistry.getInstrumentation()
    private val commands = mutableListOf<List<Int>>()
    private val leftDown = mutableListOf<Long>()
    private val kinds get() = commands.map { it.first() }
    private lateinit var stream: Stream
    private var touched = false
    private var downTime = 0L

    private fun start(land: Boolean = false, width: Int = 2560, height: Int = 1440, paste: (String) -> Boolean = { false }) {
        val context = runner.targetContext.createConfigurationContext(Configuration().apply {
            orientation = if (land) Configuration.ORIENTATION_LANDSCAPE else Configuration.ORIENTATION_PORTRAIT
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
            fun fit() = ArrayList<View>().also { stream.findViewsWithText(it,"Fit",View.FIND_VIEWS_WITH_CONTENT_DESCRIPTION) }.single().performClick()
            pinch(100,60); pinch(100,140,40); pinch(100,200); pinch(200,80,60)
            assertFalse(stream.back())
            val filled = picture.width
            pinch(100,200)
            assertTrue(picture.width > filled)
            fit()
            assertEquals(filled,picture.width)
            assertTrue(commands.isEmpty())
            fit()
            assertEquals(listOf(listOf(12,0,0,0)),commands)
        }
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
    @Test fun zoomedPicturePansBeforePinching() = runner.runOnMainSync {
        for ((zoomed, y, pinch) in listOf(Triple(true,200,false), Triple(true,710,false),
            Triple(false,200,false), Triple(true,200,true))) {
            start(); stream.live()
            val picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
            if (zoomed) ArrayList<View>().also {
                stream.findViewsWithText(it,"Zoom",View.FIND_VIEWS_WITH_CONTENT_DESCRIPTION)
            }.single().performClick()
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
        touch(ACTION_POINTER_DOWN,20,100,second=810)
        touch(ACTION_POINTER_UP,40,100,second=810)
        touch(ACTION_UP,60,100)
        assertTrue(commands.isEmpty())
        val rail = ArrayList<View>().also { stream.findViewsWithText(it,"Keyboard",View.FIND_VIEWS_WITH_CONTENT_DESCRIPTION) }.single().parent as View
        val picture = (0 until stream.childCount).map { stream.getChildAt(it) }.filterIsInstance<SurfaceView>().single()
        touch(ACTION_DOWN,100,200); touch(ACTION_POINTER_DOWN,120,200,second=300)
        touch(ACTION_MOVE,140,150,second=450)
        touch(ACTION_POINTER_UP,160,150,second=450); touch(ACTION_UP,180,150)
        val left = picture.left
        rail.visibility = View.GONE
        stream.measure(View.MeasureSpec.makeMeasureSpec(stream.width,View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(stream.height,View.MeasureSpec.EXACTLY))
        stream.layout(0,0,stream.width,stream.height)
        assertEquals(left,picture.left)
        tap(850)
        assertEquals(View.GONE,rail.visibility)
        touch(ACTION_DOWN,0,850); touch(ACTION_MOVE,40,755); touch(ACTION_UP,50,755)
        assertTrue(commands.isEmpty())
        assertEquals(View.VISIBLE,rail.visibility)
        stream.close()
    }
}
