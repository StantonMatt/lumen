package org.lumen

import android.animation.ValueAnimator
import android.content.Context
import android.content.res.Configuration
import android.graphics.*
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.LayerDrawable
import android.graphics.drawable.ShapeDrawable
import android.graphics.drawable.shapes.PathShape
import android.hardware.HardwareBuffer
import android.media.ImageReader
import android.os.Handler
import android.os.SystemClock
import android.text.TextUtils
import android.util.TypedValue
import android.view.*
import android.view.MotionEvent.*
import android.view.accessibility.AccessibilityManager
import android.view.inputmethod.*
import android.widget.*
import androidx.core.graphics.PathParser
import java.nio.ByteBuffer
import kotlin.math.*

fun icon(context: Context, path: String, tint: Int, dp: Int = 24): Drawable =
    ShapeDrawable(PathShape(PathParser.createPathFromPathData(path), 24f, 24f)).apply {
        intrinsicWidth = (dp * context.resources.displayMetrics.density).roundToInt()
        intrinsicHeight = intrinsicWidth
        paint.apply { color = tint; style = Paint.Style.STROKE; strokeWidth = 1.8f; strokeCap = Paint.Cap.ROUND; strokeJoin = Paint.Join.ROUND }
    }

/** The touch area's dots, from its upper left corner. */
internal inline fun dots(width: Int, height: Int, unitPx: Float, draw: (Float, Float) -> Unit) {
    val step = (16*unitPx).roundToInt()
    for (x in (14*unitPx).roundToInt() until width step step) for (y in step until height-(8*unitPx).roundToInt() step step) draw(x.toFloat(),y.toFloat())
}

private const val HEAD = 72 // The title above the picture and the tools below it, in dp.
private const val BAR = 84
private enum class Stroke { STOP, TAP, MOVE, SELECT, DRAG, TWO, RIGHT, PAN, PINCH, H, V, EDGE }
class Stream(context: Context, private val send: (Int, Int, Int, Int) -> Unit, private val input: () -> Unit,
             disconnect: () -> Unit, lostSurface: () -> Unit, help: () -> Unit,
             private val paste: (String) -> Boolean = { false }) : FrameLayout(context) {
    private val unitPx = resources.displayMetrics.density
    private fun dp(n: Int) = (n * unitPx).roundToInt()
    private val land get() = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE
    // The zoomed surface extends past the viewport. Punch through only the clipped area.
    private val movie = SurfaceView(context).apply { setWillNotDraw(false) }
    private var closed = false
    private var active = false
    var shown = false
        private set
    private var focused = true
    private val allowed get() = active && focused
    private var pending: ((SurfaceView) -> Unit)? = null
    val surface get() = movie.takeIf { !closed && it.holder.surface.isValid }
    fun ready(action: (SurfaceView) -> Unit) { surface?.let(action) ?: run { if (!closed) pending = action } }
    private var w = 2560
    private var h = 1440
    // A picked window can stand in a part of the monitor that has the phone's shape. All in pixels of the monitor:
    @Volatile private var covered = Rect(0,0,w,h) // what the pictures show
    private var wanted = Rect(covered) // what the user should see
    private val view = RectF(covered) // what the free area shows now, before the user zooms
    private var goal = Rect(covered) // where that is going
    private var shape = Point() // for a picked window, 0 for the whole monitor
    val asked get() = shape.x > 0
    private var settled = true // No touches from the word about another view until it is on screen.
    val part get() = wanted.width() < w || wanted.height() < h
    private var rx = 1280f
    private var ry = 720f
    private val nx get() = (65535f * (rx - covered.left) / (covered.width() - 1)).roundToInt()
    private val ny get() = (65535f * (ry - covered.top) / (covered.height() - 1)).roundToInt()
    private val frame = Rect()
    val signY get() = (frame.top+dp(12)).toFloat()
    /** Little picture is left above the keys. */
    val tight get() = keys && pad.height() < dp(72)
    val noticeY get() = if (land || low) frame.top.toFloat() else if (part) (pad.bottom-dp(60)).toFloat() else (frame.bottom+dp(if (keys) 3 else 12)).toFloat()
    private var scale = 1f
    private var zoom = 1f
    private var savedZoom = 1f
    private val savedOrigin = PointF()
    private var ox = 0f
    private var oy = 0f
    private var keys = false
    private var own = true
    /** Whether a keyboard on screen is for this window. It can be for one in front of it, and for a moment after that one has closed. */
    val typing get() = keys || own

    private fun label(title: String, sp: Float = 14f) = TextView(context).apply {
        text = title; gravity = Gravity.CENTER; textSize = sp; setTextColor(0xffd9e3f2.toInt())
    }
    // The header has a fixed height, so its texts don't grow with the font size either.
    private fun TextView.fixed(dp: Float) = setTextSize(TypedValue.COMPLEX_UNIT_DIP,dp)
    private val host = label("").apply {
        isSingleLine = true; ellipsize = TextUtils.TruncateAt.END; setTextColor(0xfff2f6fc.toInt())
        typeface = Typeface.create(Typeface.DEFAULT,620,false); setShadowLayer(3*unitPx,0f,0f,Color.BLACK)
    }
    val mark = ImageView(context)
    /** Shown while the picture is live. */
    val state = label("Connected").apply {
        gravity = Gravity.CENTER_VERTICAL; visibility = INVISIBLE; setTextColor(0xff56dbac.toInt()); compoundDrawablePadding = dp(7); fixed(13f)
        setCompoundDrawablesWithIntrinsicBounds(android.graphics.drawable.GradientDrawable().apply {
            setColor(currentTextColor); cornerRadius = dp(4).toFloat(); setSize(dp(8),dp(8)) },null,null,null)
    }
    private val waits = label("Connecting…").apply { gravity = Gravity.CENTER_VERTICAL; visibility = INVISIBLE; fixed(13f) }
    private val quality = label("").apply { fixed(14f); setCompoundDrawablesWithIntrinsicBounds(icon(context,"M4 19v-2M9 19v-6M14 19V9M19 19V5",currentTextColor,16),null,null,null) }
    fun header(name: String, milliseconds: Int?) {
        host.text = name
        quality.visibility = if (milliseconds == null) INVISIBLE else VISIBLE
        quality.text = milliseconds?.let { " $it ms" } ?: ""
    }
    val tools = LinearLayout(context).apply { setBackgroundColor(0) } // A first background later on would ask for another layout.
    val row = LinearLayout(context).apply { setBackgroundColor(0xff161e28.toInt()) }
    private val mods = mutableSetOf<Int>()
    private val ime = WindowInsets.Type.ime()
    private val hide = Runnable {
        if (land && focused && !keys && !tools.hasFocus() && !context.getSystemService(AccessibilityManager::class.java)!!.isTouchExplorationEnabled)
            tools.visibility = GONE
    }
    private fun idle() { removeCallbacks(hide); if (!closed && land && spot == null) postDelayed(hide, 3500) }
    private fun tool(name: String, path: String, action: () -> Unit) = label(name, 13f).apply {
        includeFontPadding = false
        contentDescription = name
        isFocusable = true
        if (name == "Disconnect") setTextColor(0xffffafaa.toInt())
        setCompoundDrawablesWithIntrinsicBounds(null,icon(context,path,currentTextColor),null,null)
        compoundDrawablePadding = dp(6)
        setOnClickListener { input(); release(); action(); idle() }
        tools.addView(this, LinearLayout.LayoutParams(-1,-1,1f))
    }
    private var apps: (() -> Unit)? = null
    /** The desktop can list its windows. Older ones can't, and then there is no such tool. Null: it may, but hasn't said so yet. */
    fun offer(open: (() -> Unit)?) {
        apps = open
        if (tools.childCount == 4) addApps()
        tools.getChildAt(2).apply { isEnabled = open != null; alpha = if (isEnabled) 1f else .45f }
    }
    private fun addApps() {
        val path = "M4 3.5H15.3Q17.5 3.5 17.5 5.7V13.8Q17.5 16 15.3 16H4.2Q2 16 2 13.8V5.7Q2 3.5 4.2 3.5M2 7.5H17.5M6.5 19Q6.5 20.5 8.2 20.5H19.8Q22 20.5 22 18V9.8Q22 8.1 20.5 8.1"
        tool("Open apps",path) { windowInsetsController?.hide(ime); apps?.invoke() }.apply {
            tools.removeView(this); tools.addView(this,2)
            setTextColor(Tone.LINK.of(true)); typeface = Typeface.create(Typeface.DEFAULT,600,false)
            val tile = GradientDrawable().apply { setColor(0xff1e3d63.toInt()); cornerRadius = dp(13).toFloat() }
            setCompoundDrawablesWithIntrinsicBounds(null,LayerDrawable(arrayOf(tile,icon(context,path,currentTextColor))).apply {
                setLayerInset(0,-dp(13),-dp(6),-dp(13),-dp(6))
            },null,null)
        }
    }
    private val keyboard = tool("Keyboard","M3 5H21Q23 5 23 7V17Q23 19 21 19H3Q1 19 1 17V7Q1 5 3 5M6 9h.1m3 0h.1m3 0h.1m3 0h.1m3 0h.1M6 12h.1m3 0h.1m3 0h.1m3 0h.1m3 0h.1M8 15h8") {
        if (keys) back() else { this@Stream.requestFocus(); windowInsetsController?.show(ime) }
    }
    private var hint: Hint? = Hint(context,{ ms, paint -> pulse(ms,paint,1f) }) { removeView(it); hint = null }.takeUnless { it.done }
    private fun teach() {
        val free = pad.bottom-frame.bottom
        hint?.visibility = if (active && !land && !keys && zoom == 1f && free > dp(270)) VISIBLE else GONE
        hint?.place(0,frame.bottom,width,free)
    }
    private val plus = "M17 10a7 7 0 1 1-14 0a7 7 0 1 1 14 0M15 15l6 6M7 10h6M10 7v6"
    private val fit = "M8 4H4v4m12-4h4v4M4 16v4h4m8 0h4v-4M7 9h10v6H7z"
    private val magnify = tool("Zoom",plus) {
        if (part) leave() else { zoom = if (zoom > 1) 1f else 3f; viewport(true) }
    }
    /** The shape of the free area, whatever covers it right now. 540 pixels across the narrow side is the smallest text that is still easy to read. */
    private fun free(): Point {
        val all = context.getSystemService(WindowManager::class.java)!!.currentWindowMetrics
        val cutout = WindowInsets.Type.displayCutout()
        val no = all.windowInsets.getInsetsIgnoringVisibility(if (land) cutout else cutout or WindowInsets.Type.systemBars())
        val w = all.bounds.width()-no.left-no.right; val h = all.bounds.height()-no.top-no.bottom-if (land) 0 else dp(HEAD)+dp(BAR)
        val s = 540f/min(w,h)
        return Point((w*s).roundToInt() and -2,(h*s).roundToInt() and -2)
    }
    /** Ask for the picked window in that shape. */
    fun ask() { shape = free(); send(12,shape.x,shape.y,0) }
    /** The phone may have been turned. */
    fun turned() { if (asked && free() != shape) ask() }
    /** Back to the whole monitor. The window stays where it is. */
    private fun leave() {
        shape = Point()
        send(12,0,0,0)
        if (covered.width() == w && covered.height() == h) show(Rect(covered)) // Then the desktop has nothing to change.
    }
    /** What the user should see from now on. */
    fun show(part: Rect) {
        wanted = part; settled = covered == part
        if (!settled) release()
        steer(rx,ry); settle()
    }
    /** The first picture that shows something else comes on screen in the same refresh as the view for it. Called on the pictures' thread. */
    fun cover(part: Rect, picture: SurfaceControl.Transaction) {
        if (part == covered) return picture.use { it.apply() }
        context.mainExecutor.execute { picture.use {
            covered = part
            if (!part.contains(wanted)) release() // The word about it is still on its way. A scroll would count from the wrong corner.
            it.addTransactionCompletedListener(context.mainExecutor) { if (covered == wanted) settled = true }
            settle()
            val root = rootSurfaceControl
            if (root == null) it.apply() else { root.applyTransactionOnDraw(it); invalidate() }
        } }
    }
    private fun steer(x: Float, y: Float) {
        rx = x.coerceIn(wanted.left.toFloat(),wanted.right-1f); ry = y.coerceIn(wanted.top.toFloat(),wanted.bottom-1f)
    }
    private var glide: ValueAnimator? = null
    /** Zoom from what is on screen to what the user should see, once the pictures show it. */
    private fun settle() {
        if (closed || goal == wanted || !covered.contains(wanted)) return
        goal = wanted
        glide?.cancel()
        val from = RectF((frame.left-ox)/scale,(frame.top-oy)/scale,(frame.right-ox)/scale,(frame.bottom-oy)/scale); val to = RectF(wanted)
        zoom = 1f; savedZoom = 1f
        // The same factor in every step, so that the zoom looks even. The edges that stay the same don't move.
        fun size(a: Float, b: Float, t: Float) = a*(b/a).pow(t)
        fun edge(a: Float, b: Float, from: Float, to: Float, size: Float) = if (abs(from-to) < 1) b else b+(a-b)*(size-to)/(from-to)
        fun at(t: Float) {
            val w = size(from.width(),to.width(),t); val h = size(from.height(),to.height(),t)
            val l = edge(from.left,to.left,from.width(),to.width(),w); val top = edge(from.top,to.top,from.height(),to.height(),h)
            view.set(l,top,l+w,top+h); viewport(); teach()
        }
        fun RectF.holds(r: RectF) = RectF(this).apply { inset(-2f,-2f) }.contains(r)
        // Turned: neither lies in the other.
        if (!ValueAnimator.areAnimatorsEnabled() || !from.holds(to) && !RectF(covered).holds(from)) return at(1f)
        glide = ValueAnimator.ofFloat(0f,1f).apply { duration = 200; addUpdateListener { at(it.animatedFraction) }; start() }
    }
    init {
        isFocusableInTouchMode = true; isMotionEventSplittingEnabled = false
        setBackgroundColor(0xff0a0f15.toInt())
        addView(movie); hint?.let(::addView); addView(host); addView(mark); addView(state); addView(waits); addView(quality); addView(tools); addView(row)
        tool("Gestures","M21 12a9 9 0 1 1-18 0a9 9 0 1 1 18 0M9 9a3 3 0 1 1 4 3q-1 .4-1 2m0 3v.1") { windowInsetsController?.hide(ime); help() }
        tool("Disconnect","M12 2v10m-6-6a9 9 0 1 0 12 0",disconnect)
        // Ten keys, each as wide as a letter key on the phone's own keyboard. The labels don't grow with the font size.
        listOf("Esc","Tab","Super","Shift","Ctrl","Alt","←","↑","↓","→").forEachIndexed { i, name ->
            row.addView(label(name).apply {
                val code = intArrayOf(1,15,125,42,29,56,105,103,108,106)[i]
                setTextSize(TypedValue.COMPLEX_UNIT_DIP,if (i > 5) 15f else 13f)
                setOnClickListener {
                    if (allowed) {
                        input()
                        queue {
                            if (i in 2..5 && mods.add(code)) setBackgroundColor(0xff265285.toInt())
                            else {
                                mods.remove(code); setBackgroundColor(0)
                                if (i !in 3..5) press(code) // Super tapped twice is a key of its own and opens the launcher.
                            }
                        }
                    }
                }
            }, LinearLayout.LayoutParams(0,-1,1f))
        }
        movie.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) { point(); val action = pending; pending = null; action?.invoke(movie) }
            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}
            override fun surfaceDestroyed(holder: SurfaceHolder) { if (!closed) { hold(); lostSurface() }; pointer?.release(); pointer = null; redraws = 0 }
        })
    }
    /** Says where the picture will be, until there is one. */
    private var spot: ((Rect) -> Unit)? = null
    fun await(spot: (Rect) -> Unit) { this.spot = spot; waits.visibility = VISIBLE; tools.visibility = INVISIBLE }
    fun size(w: Int, h: Int) {
        if (width > 0 && w == this.w && h == this.h) return
        this.w = w; this.h = h; rx = w / 2f; ry = h / 2f
        covered = Rect(0,0,w,h); wanted = covered; goal = covered; view.set(covered)
        movie.holder.setFixedSize(w,h); requestLayout()
    }
    fun live() { if (!closed) { if (spot != null) { spot = null; waits.visibility = INVISIBLE; tools.visibility = VISIBLE }; active = true; shown = true; connected(); keepScreenOn = true; idle(); teach(); invalidate(); point() } }
    private var dimmed = false
    /** Whether the picture is old, because nothing arrives. */
    fun dim(on: Boolean) { if (dimmed != on) { dimmed = on; invalidate() } }
    fun connected() { state.visibility = if (active) VISIBLE else INVISIBLE }
    /** Keep the last picture without control while the connection comes back. */
    fun hold() { release(); active = false; settled = true; state.visibility = INVISIBLE; teach(); point() }
    fun close() {
        release(); active = false; point(); closed = true; keepScreenOn = false; pending = null
        removeCallbacks(hide); glide?.cancel(); windowInsetsController?.hide(ime)
    }
    fun back(): Boolean {
        if (keys) windowInsetsController?.hide(ime)
        else if (tools.visibility == GONE) { tools.visibility = VISIBLE; idle() } // Next to the swipe that does the same.
        else if (part) leave() else return false
        return true
    }
    private val pad = Rect()
    private fun View.place(l: Int, t: Int, w: Int, h: Int) {
        measure(MeasureSpec.makeMeasureSpec(w,MeasureSpec.EXACTLY),MeasureSpec.makeMeasureSpec(h,MeasureSpec.EXACTLY))
        layout(l,t,l+w,t+h)
    }
    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        val open = rootWindowInsets?.isVisible(ime) == true && typing
        val restoring = keys && !open
        val center = changed || keys != open
        if (center) {
            release()
            if (keys != open) {
                if (open) {
                    savedZoom = zoom; savedOrigin.set(ox,oy); if (!part) zoom = max(zoom, 3f)
                } else {
                    zoom = savedZoom; ox = savedOrigin.x; oy = savedOrigin.y
                }
                keys = open; keyboard.contentDescription = if (open) "Hide keys" else "Keyboard"
                keyboard.background = if (!open) null else android.graphics.drawable.GradientDrawable().apply {
                    setColor(0xff22436a.toInt()); cornerRadius = dp(14).toFloat()
                }
            }
            tools.visibility = if (spot == null) VISIBLE else INVISIBLE; idle()
        }
        rail = if (!land) 0 else if (keys) dp(64) else ((width - height * w / h) / 2).coerceIn(dp(74),dp(97))
        val side = if (tools.visibility == GONE) 0 else rail
        // Half a screen with a keyboard: the tools go, so that some of the picture stays.
        low = keys && !land && height < dp(HEAD+68+48+96)
        val bar = if (land || low) 0 else dp(if (keys) 68 else BAR)
        val head = if (land) 0 else dp(if (low) 24 else HEAD)
        val extra = if (!keys) 0 else dp(if (low) 36 else 48)
        val area = max(1,height - extra - bar - head)
        row.place(0,height-extra,width,extra)
        mark.place(dp(18),dp(17),dp(40),if (land || low) 0 else dp(30)); for (v in listOf(state,waits)) v.place(dp(69),dp(37),dp(120),if (land || low) 0 else dp(19))
        quality.place(width-dp(90),0,dp(74),head)
        tools.orientation = if (land) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL
        val count = if (land && keys) 4 else tools.childCount
        if (tools.childCount > 4) tools.getChildAt(2).visibility = if (count == 4) GONE else VISIBLE // No room beside the keyboard.
        for (i in 0 until tools.childCount) (tools.getChildAt(i) as TextView).apply {
            (layoutParams as LinearLayout.LayoutParams).apply { width = if (land) -1 else 0; height = if (land) 0 else -1 }
            val title = if (land && area < dp(260)) "" else contentDescription
            textSize = if (land) 12f else 13f
            if (!land && textSize > 72.5f/count*unitPx) setTextSize(TypedValue.COMPLEX_UNIT_DIP,72.5f/count) // So that the names fit side by side.
            if (text != title) text = title
            val content = dp(24) + if (title.isNullOrEmpty()) 0 else compoundDrawablePadding + lineHeight
            val inset = max(0, ((if (land) area / count else bar) - content) / 2)
            setPadding(0,inset,0,inset)
        }
        tools.place(if (land) width-side else 0,head+if (land) 0 else area,if (land) side else width,if (land) area else bar)
        pad.set(0,head,max(1,width-side),head+area)
        if (changed) turned()
        viewport(center && !restoring)
        teach()
    }
    private var rail = 0 // The width of the tools on the right, also while they are away. The picture would change its size otherwise.
    private var low = false
    private fun viewport(center: Boolean = false) {
        val wide = max(1,width - if (part) 0 else rail) // The tools lie over a picked window.
        val fits = wide/view.width()
        scale = (if (part && keys || low) fits else min(fits,pad.height()/view.height())) * zoom
        // Never empty, whatever part a desktop sends. The next zoom starts from here and divides by it.
        val fw = min(wide,max(1,(view.width()*scale).roundToInt()))
        val fh = max(1,min((view.height()*scale).roundToInt(),if (land || part || low || zoom == 1f) pad.height() else (pad.height() * .84f).toInt()))
        val top = if (land) pad.centerY()-fh/2 else pad.top
        val cutout = rootWindowInsets?.getInsets(WindowInsets.Type.displayCutout()) ?: Insets.NONE
        val left = ((width-fw+cutout.right-cutout.left)/2).coerceIn(0,wide-fw)
        frame.set(left,top,left+fw,top+fh)
        // On its side the name runs up the free margin, and stays on the edge of a zoomed picture.
        val above = land && top >= dp(28) // On a tablet there is room for it over the picture.
        host.rotation = if (land && !above) -90f else 0f
        host.gravity = if (land) Gravity.CENTER else Gravity.CENTER_VERTICAL
        host.fixed(if (above) 16f else if (land) 12f else if (low) 14f else 20f)
        host.visibility = if (land && part) INVISIBLE else VISIBLE // It would lie over the window's text.
        tools.setBackgroundColor(if (part) 0xe60a0f15.toInt() else 0)
        if (above) host.place(left,(top-dp(24))/2,fw,dp(24))
        else if (land) host.place(max(left/2,dp(10))-pad.height()/2,pad.centerY()-dp(9),pad.height(),dp(18))
        else if (low) host.place(dp(18),0,max(0,width-dp(120)),dp(24))
        else host.place(dp(69),dp(10),max(0,width-dp(165)),dp(28))
        if (center) { ox = frame.centerX()-rx*scale; oy = frame.centerY()-ry*scale }
        inside()
        val l = ox.roundToInt(); val t = oy.roundToInt()
        movie.place(l,t,(w*scale).roundToInt(),(h*scale).roundToInt())
        movie.clipBounds = Rect(frame.left-l,frame.top-t,frame.right-l,frame.bottom-t)
        val title = if (zoom > 1 || part) "Fit" else "Zoom"
        if (magnify.contentDescription != title) {
            magnify.contentDescription = title
            magnify.setCompoundDrawablesWithIntrinsicBounds(null,icon(context,if (title == "Fit") fit else plus,magnify.currentTextColor),null,null)
            teach()
        }
        spot?.invoke(frame)
        point(true)
        invalidate()
    }
    private fun inside() {
        val l = frame.left-view.left*scale; val t = frame.top-view.top*scale
        ox = ox.coerceIn(min(l,frame.right-view.right*scale),l)
        oy = oy.coerceIn(min(t,frame.bottom-view.bottom*scale),t)
    }

    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply { textAlign = Paint.Align.CENTER; textSize = dp(15).toFloat() }
    private val arrow = PathParser.createPathFromPathData("M0 0L16 13H9L13 20L9 22L5 14L0 19Z")
    private var bitmap: Bitmap? = null
    private var hx = 0
    private var hy = 0
    fun cursor(bytes: ByteArray) {
        bitmap = if (bytes.size < 8) null else ByteBuffer.wrap(bytes).run {
            val bw = short.toInt(); val bh = short.toInt(); hx = short.toInt(); hy = short.toInt()
            if (bw !in 1..256 || bh !in 1..256 || hx !in 0 until bw || hy !in 0 until bh || remaining() != bw*bh*4) return@run null
            Bitmap.createBitmap(bw,bh,Bitmap.Config.ARGB_8888).apply { copyPixelsFromBuffer(this@run) }
        }
        painted = 0f; point()
    }
    // The pointer is a small layer above the picture. It moves without a redraw of the app, so it is on screen a refresh sooner.
    private var pointer: SurfaceControl? = null
    private var painted = 0f
    private var redraws = 0 // Moves on their way with a redraw. A later one must not overtake them.
    private val hot = PointF()
    /** As large as on screen, so that nothing scales it. */
    private fun paintPointer(factor: Float): HardwareBuffer {
        val side = ceil(27*factor).toInt()
        return ImageReader.newInstance(side,side,PixelFormat.RGBA_8888,1,
            HardwareBuffer.USAGE_COMPOSER_OVERLAY or HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE or HardwareBuffer.USAGE_CPU_WRITE_RARELY).use { reader ->
            val canvas = reader.surface.lockCanvas(null)
            canvas.drawColor(0,PorterDuff.Mode.CLEAR)
            val bmp = bitmap
            if (bmp != null) {
                val ratio = factor*24/max(bmp.width,bmp.height)
                hot.set(hx*ratio,hy*ratio)
                canvas.scale(ratio,ratio); canvas.drawBitmap(bmp,0f,0f,null)
            } else {
                hot.set(2*factor,2*factor)
                canvas.translate(hot.x,hot.y); canvas.scale(factor,factor)
                paint.color = Color.BLACK; paint.style = Paint.Style.STROKE; paint.strokeWidth = 2f; canvas.drawPath(arrow,paint)
                paint.style = Paint.Style.FILL; paint.color = Color.WHITE; canvas.drawPath(arrow,paint)
            }
            reader.surface.unlockCanvasAndPost(canvas)
            reader.acquireNextImage().hardwareBuffer!!
        }
    }
    /** Its place in the picture. When the picture itself moves ([along]), both go with the next redraw. */
    private fun point(along: Boolean = false) {
        val parent = surface?.surfaceControl ?: return
        val layer = pointer ?: SurfaceControl.Builder().setParent(parent).setName("Pointer").build().also { pointer = it; painted = 0f }
        SurfaceControl.Transaction().use { tx ->
            val factor = unitPx * if (zoom > 1) 1.2f else 1f
            if (factor != painted) { paintPointer(factor).use { tx.setBuffer(layer,it) }; painted = factor }
            tx.setLayer(layer,3).setVisibility(layer,active).setScale(layer,1/scale,1/scale).setPosition(layer,rx-hot.x/scale,ry-hot.y/scale)
            val root = rootSurfaceControl
            if (root == null || !along && redraws == 0) return tx.apply()
            redraws++
            tx.addTransactionCommittedListener(context.mainExecutor) { if (pointer === layer) redraws-- }
            root.applyTransactionOnDraw(tx)
            invalidate()
        }
    }
    private var pulseAt: Long? = null
    private fun dragFeedback() {
        performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
        pulseAt = if (ValueAnimator.areAnimatorsEnabled()) SystemClock.uptimeMillis() else -520L
        invalidate()
    }
    private fun Canvas.pulse(ms: Long, paint: Paint = this@Stream.paint, unitPx: Float = this@Stream.unitPx): Boolean {
        if (ms !in 0 until 520L) return false
        for (delay in 0..110 step 110) {
            val k = (ms-delay)/410f
            if (k < 0 || k >= 1) continue
            val r = (4+32*(1-(1-k).pow(3)))*unitPx
            val alpha = (if (delay == 0) .75f else .4f)*(1-k)*(1-k*.3f)
            paint.color = 0xff4c9bff.toInt()
            paint.alpha = (255*alpha).roundToInt()
            paint.style = Paint.Style.STROKE
            paint.strokeWidth = (3.2f*(1-k)+.8f)*unitPx
            drawCircle(0f,0f,r,paint)
            paint.style = Paint.Style.FILL
            if (delay == 0) {
                paint.shader = RadialGradient(0f,0f,r,0x004c9bff,0xff4c9bff.toInt(),Shader.TileMode.CLAMP)
                paint.alpha = (255*alpha*.35f).roundToInt()
                drawCircle(0f,0f,r,paint)
                paint.shader = null
            }
        }
        return true
    }
    override fun dispatchDraw(canvas: Canvas) {
        if (active && !land) {
            paint.color = 0x445b83b8
            dots(width,pad.bottom-frame.bottom,unitPx) { x, y -> canvas.drawCircle(x,frame.bottom+y,unitPx,paint) }
        }
        super.dispatchDraw(canvas)
        // The empty surface would be a black hole beside the background.
        if (dimmed || spot != null) { paint.color = if (dimmed) 0x910c1014.toInt() else Opening.AROUND; paint.style = Paint.Style.FILL; canvas.drawRect(frame,paint) }
        if (!active) return
        val drag = stroke == Stroke.DRAG
        if (drag && !land && !part) {
            paint.color = Tone.LINK.of(true)
            canvas.drawText("Left button held",pad.exactCenterX(),(frame.bottom+pad.bottom)/2f+dp(5),paint)
        }
        if (drag || stroke == Stroke.TAP) pulseAt?.let { with(canvas) {
            save(); clipRect(frame); translate(ox+rx*scale,oy+ry*scale)
            if (pulse(SystemClock.uptimeMillis()-it)) postInvalidateOnAnimation()
            restore()
        } }
    }

    private fun key(code: Int, down: Boolean) = send(3,code,if (down) 1 else 0,0)
    private fun clearMods() { mods.clear(); for (i in 2..5) row.getChildAt(i).setBackgroundColor(0) }
    private fun press(code: Int, shifted: Boolean = false) {
        if (shifted) mods.add(42)
        mods.forEach { key(it,true) }; key(code,true); key(code,false)
        mods.forEach { key(it,false) }; clearMods()
    }
    private fun type(c: Int) {
        val plain = "1234567890-=\b\tqwertyuiop[]\n\u0000asdfghjkl;'`\u0000\\zxcvbnm,./"
        val upper = "!@#\$%^&*()_+\b\tQWERTYUIOP{}\n\u0000ASDFGHJKL:\"~\u0000|ZXCVBNM<>?"
        val i = if (c in 1..126) max(plain.indexOf(c.toChar()),upper.indexOf(c.toChar())) else -1
        if (c == ' '.code) press(57)
        else if (i >= 0) press(i+2,c != plain[i].code)
        else if (!Character.isISOControl(c)) {
            val typed = if (42 in mods) Character.toUpperCase(c) else c
            clearMods(); send(3,typed and 65535,0,2+(typed ushr 16))
        }
    }
    // The core holds 128 records and a character takes up to four. Long text goes in parts, and later keys wait behind it.
    private val waiting = ArrayDeque<() -> Unit>()
    private val drain = Runnable { drain() }
    private fun drain() {
        repeat(30) { (waiting.removeFirstOrNull() ?: return)() }
        if (waiting.isNotEmpty()) delayed.postDelayed(drain,20)
    }
    // Inlined, so with nothing waiting a key goes straight out.
    private inline fun queue(crossinline key: () -> Unit) { if (waiting.isEmpty()) key() else waiting.add { key() } }
    private fun queue(keys: List<() -> Unit>) { val idle = waiting.isEmpty(); waiting += keys; if (idle) drain() }
    private fun keys(text: CharSequence): List<() -> Unit> = text.codePoints().mapToObj { c -> { type(c) } }.toList()
    private fun type(text: CharSequence) = if (text.length == 1) queue { type(text[0].code) } else queue(keys(text))
    // The keyboard's own paste arrives as one text. Several lines or a long text go through the clipboard, else typed.
    private fun write(text: String) {
        if (text.length == 1 || text.length <= 30 && '\n' !in text) return type(text)
        queue(listOf { if (paste(text)) { clearMods(); send(6,47,0,0) } else waiting.addAll(0,keys(text)) })
    }
    override fun onCheckIsTextEditor() = true
    override fun onCreateInputConnection(info: EditorInfo): InputConnection {
        info.inputType = android.text.InputType.TYPE_NULL
        info.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
        return object : BaseInputConnection(this,false) {
            override fun commitText(text: CharSequence, pos: Int): Boolean {
                editable?.clear()
                if (!allowed || !keys) return false
                input()
                write(text.toString()); return true
            }
            override fun deleteSurroundingText(before: Int, after: Int) = before in 1..30 && after == 0 && commitText("\b".repeat(before),1)
        }
    }
    private val held = mutableSetOf<Int>()
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (!allowed || event.isSystem || tools.hasFocus()) return super.dispatchKeyEvent(event)
        input()
        if (event.scanCode in 1..127) {
            val down = event.action == KeyEvent.ACTION_DOWN
            if (if (down) event.repeatCount == 0 && held.add(event.scanCode) else held.remove(event.scanCode))
                event.scanCode.let { queue { key(it,down) } }
            return true
        }
        // A keyboard that composes ends with one event for the whole text.
        @Suppress("DEPRECATION") if (event.action == KeyEvent.ACTION_MULTIPLE) event.characters?.let { write(it); return true }
        if (event.action != KeyEvent.ACTION_DOWN || event.repeatCount != 0) return super.dispatchKeyEvent(event)
        val c = if (event.keyCode == KeyEvent.KEYCODE_DEL) '\b'.code else event.unicodeChar
        if (c > 0) type(Character.toString(c))
        return c > 0
    }

    private var stroke = Stroke.STOP
    private var finger = 0
    private val slop = ViewConfiguration.get(context).scaledTouchSlop
    private var px = 0f
    private var py = 0f
    private var span = 0f
    private var apart = 0f
    private var rest = 0f
    private var time = 0L
    private var onPad = false
    private var pan = false
    private var tapAt = -301L
    private var selectAt = 0L
    private val delayed = Handler(context.mainLooper)
    private val catchUp = PointF()
    private val select = Runnable {
        if (allowed && stroke == Stroke.SELECT) {
            input()
            stroke = Stroke.DRAG
            send(2,nx,ny,257)
            move(catchUp.x,catchUp.y)
            dragFeedback()
            postDelayed(travel,120)
        }
    }
    private val buzz = Runnable {
        if (stroke == Stroke.TAP) { bringPointer(); dragFeedback() }
    }
    private val travel = object : Runnable {
        override fun run() {
            if (stroke != Stroke.DRAG) return
            fun step(p: Float, end: Int) = when { p < dp(18) -> -2f; p > end-dp(18) -> 2f; else -> 0f }
            val dx = step(px,pad.right); val dy = step(py-pad.top,pad.height())
            if (dx != 0f || dy != 0f) { input(); move(dx,dy); postDelayed(this,20) }
        }
    }
    fun release() {
        tapAt = -301L; delayed.removeCallbacks(select)
        removeCallbacks(buzz); removeCallbacks(travel)
        val down = stroke == Stroke.DRAG || held.isNotEmpty() || waiting.isNotEmpty()
        waiting.clear(); delayed.removeCallbacks(drain)
        stroke = Stroke.STOP; held.clear(); clearMods(); invalidate()
        if (active && down) send(5,0,0,0)
    }
    override fun onWindowFocusChanged(focus: Boolean) {
        super.onWindowFocusChanged(focus)
        focused = focus
        if (!focus) own = windowVisibility != VISIBLE else if (rootWindowInsets?.isVisible(ime) != true) own = true
        if (focus) idle() else release()
    }
    override fun onApplyWindowInsets(insets: WindowInsets): WindowInsets {
        if (focused && !insets.isVisible(ime)) own = true
        if ((insets.isVisible(ime) && typing) != keys) requestLayout() // In the upper half of a split screen the keyboard changes no size.
        return super.onApplyWindowInsets(insets)
    }
    override fun onWindowVisibilityChanged(visibility: Int) {
        super.onWindowVisibilityChanged(visibility)
        if (visibility != VISIBLE) own = true // The other window closes with the app.
    }
    private val pointerVisible get() = zoom == 1f && !(part && keys || low) ||
        frame.contains(floor(ox+rx*scale).toInt(),floor(oy+ry*scale).toInt())
    private fun bringPointer(): Boolean {
        if (pointerVisible) return false
        steer((frame.exactCenterX()-ox)/scale,(frame.exactCenterY()-oy)/scale)
        send(1,nx,ny,0)
        point()
        return true
    }
    private fun move(dx: Float, dy: Float) {
        steer(rx+dx,ry+dy)
        send(1,nx,ny,0)
        val margin = min(dp(24),min(frame.width(),frame.height()) / 3).toFloat()
        val x = ox; val y = oy
        // Exactly 0 away from the edges. Rounding would redraw for nothing.
        ox += (ox+rx*scale).let { it.coerceIn(frame.left + margin,frame.right - margin) - it }
        oy += (oy+ry*scale).let { it.coerceIn(frame.top + margin,frame.bottom - margin) - it }
        inside()
        if (ox != x || oy != y) viewport() else point()
    }
    override fun dispatchTouchEvent(e: MotionEvent) = touch(e).also { hint?.finger(e.actionMasked) }
    private fun touch(e: MotionEvent): Boolean {
        val action = e.actionMasked
        // A drag follows the finger that started it, whatever other fingers do.
        val i = if (stroke == Stroke.DRAG) max(0,e.findPointerIndex(finger)) else 0
        val a = e.getX(i); val b = e.getY(i)
        if (action == ACTION_DOWN) {
            finger = e.getPointerId(0)
            removeCallbacks(hide)
            val nearby = e.eventTime-tapAt in 0L..300L && hypot(a-px,b-py) <= slop
            tapAt = -301L
            if (!nearby) selectAt = 0L
            if (active) input()
            if (!pad.contains(a.toInt(),b.toInt())) return super.dispatchTouchEvent(e)
            if (!allowed || !settled || !covered.contains(wanted)) return true
            requestUnbufferedDispatch(e); movie.requestUnbufferedDispatch(e)
            val edges = rootWindowInsets?.getInsets(WindowInsets.Type.systemGestures()) ?: Insets.NONE
            stroke = when {
                land && tools.visibility == GONE && a > width - edges.right - dp(28) -> Stroke.EDGE
                a < edges.left || a > width-edges.right || b < edges.top || b > height-edges.bottom -> Stroke.STOP
                else -> Stroke.TAP
            }
            px = a; py = b; time = e.eventTime
            pulseAt = null
            pan = zoom > 1 && !low && frame.contains(a.toInt(),b.toInt()) // The low picture has no strip beside it, so two fingers scroll there.
            if (stroke == Stroke.TAP && !nearby) postDelayed(buzz,400)
        }
        if (action == ACTION_UP || action == ACTION_CANCEL) {
            delayed.removeCallbacks(select); removeCallbacks(buzz); removeCallbacks(travel); idle()
        }
        if (action == ACTION_CANCEL) release()
        if (stroke == Stroke.STOP) return super.dispatchTouchEvent(e)
        if (action != ACTION_DOWN) input()
        if (stroke == Stroke.DRAG && (action == ACTION_POINTER_DOWN || action == ACTION_POINTER_UP)) {
            if (action == ACTION_POINTER_UP && e.actionIndex == i) {
                val next = if (i == 0) 1 else 0 // It carries on from where it is.
                finger = e.getPointerId(next); px = e.getX(next); py = e.getY(next)
            }
            return true
        }
        val heldLong = e.eventTime - e.downTime >= 400
        when {
            e.pointerCount > 2 && stroke != Stroke.DRAG -> release()
            action == ACTION_POINTER_DOWN -> {
                val x = e.getX(e.actionIndex); val y = e.getY(e.actionIndex)
                val edges = rootWindowInsets?.getInsets(WindowInsets.Type.systemGestures()) ?: Insets.NONE
                if (stroke != Stroke.TAP || heldLong || !pad.contains(x.toInt(),y.toInt()) ||
                    x < edges.left || x > width-edges.right || y < edges.top || y > height-edges.bottom ||
                    land && tools.visibility == GONE && x > width-edges.right-dp(28)) { release(); return true }
                pan = pan && frame.contains(x.toInt(),y.toInt())
                stroke = Stroke.TWO; rest = 0f
                px = (a+e.getX(1))/2; py = (b+e.getY(1))/2
                span = hypot(a-e.getX(1),b-e.getY(1)).coerceAtLeast(1f)
                apart = if (zoom == 1f) span else 0f // One pinch unzooms a window, the next one leaves it.
                onPad = !frame.contains(px.toInt(),py.toInt())
            }
            action == ACTION_POINTER_UP -> {
                px = e.getX(1-e.actionIndex); py = e.getY(1-e.actionIndex)
                stroke = if (stroke == Stroke.TWO) Stroke.RIGHT else Stroke.STOP
            }
            action == ACTION_UP -> {
                val click = if (stroke == Stroke.RIGHT) 3 else 1
                if (stroke == Stroke.DRAG) send(2,nx,ny,1)
                else if (!heldLong && (stroke == Stroke.RIGHT || stroke == Stroke.TAP) && !bringPointer()) {
                    send(2,nx,ny,click or 256); send(2,nx,ny,click)
                    if (click == 1) {
                        hint?.learn(Hint.TAP)
                        px = a; py = b; tapAt = e.eventTime
                        selectAt = SystemClock.uptimeMillis() + 500
                    }
                }
                stroke = Stroke.STOP; invalidate()
            }
            action != ACTION_MOVE -> return true
            stroke == Stroke.EDGE -> if (px-a > dp(24)) { tools.visibility = VISIBLE; stroke = Stroke.STOP }
            e.pointerCount == 2 && stroke != Stroke.DRAG -> {
                val cx = (a+e.getX(1))/2; val cy = (b+e.getY(1))/2
                val gap = hypot(a-e.getX(1),b-e.getY(1)).coerceAtLeast(1f)
                val dx = cx-px; val dy = cy-py
                if (stroke == Stroke.TWO) {
                    stroke = when {
                        abs(gap-span) >= slop -> Stroke.PINCH
                        hypot(dx,dy) < slop -> return true
                        pan -> Stroke.PAN
                        abs(dy) >= abs(dx) -> Stroke.V
                        else -> Stroke.H
                    }
                    if (stroke == Stroke.V || stroke == Stroke.H) bringPointer()
                }
                if (stroke == Stroke.PAN && abs(gap-span) >= 2*slop) {
                    stroke = Stroke.PINCH
                    span = gap
                }
                if (part && stroke == Stroke.PINCH && zoom == 1f && gap < apart*.8f) { stroke = Stroke.STOP; leave() }
                else if (stroke == Stroke.PINCH || stroke == Stroke.PAN) {
                    val next = if (stroke == Stroke.PAN) zoom else (zoom*(gap/span)).coerceIn(1f,4f)
                    val atPointer = onPad && pointerVisible
                    val ax = if (!onPad) px-ox else if (atPointer) rx*scale else frame.exactCenterX()-ox
                    val ay = if (!onPad) py-oy else if (atPointer) ry*scale else frame.exactCenterY()-oy
                    ox += dx + ax * (1-next/zoom)
                    oy += dy + ay * (1-next/zoom)
                    zoom = next; viewport()
                } else {
                    // Slow fingers move less than one unit per sample. Carry the rest over.
                    rest += (if (stroke == Stroke.V) dy else -dx)*4/unitPx
                    val step = rest.roundToInt(); rest -= step
                    if (step != 0) send(4,if (stroke == Stroke.V) step else 0,if (stroke == Stroke.H) step else 0,(nx shl 16) or ny)
                }
                px = cx; py = cy
                if (stroke != Stroke.PAN) span = gap
            }
            stroke == Stroke.RIGHT -> if (hypot(a-px,b-py) >= slop) stroke = Stroke.STOP
            else -> {
                val distance = hypot(a-px,b-py)
                val starting = stroke == Stroke.TAP
                if (starting) {
                    if (distance <= slop) return true
                    bringPointer()
                    stroke = when {
                        selectAt != 0L -> Stroke.SELECT
                        heldLong -> Stroke.DRAG
                        else -> Stroke.MOVE
                    }
                    if (stroke == Stroke.DRAG) { send(2,nx,ny,257); invalidate() }
                }
                val speed = distance / unitPx / max(1L,e.eventTime-time)
                val gain = min(2f/scale,1f/unitPx+speed/scale) * if (starting) 1f-slop/distance else 1f
                val dx = (a-px)*gain; val dy = (b-py)*gain
                if (stroke == Stroke.SELECT) {
                    if (starting) catchUp.set(0f,0f)
                    catchUp.offset(dx,dy)
                } else {
                    val x = rx; val y = ry
                    move(dx,dy)
                    if (rx != x || ry != y) hint?.moved(distance)
                }
                if (starting && stroke == Stroke.DRAG && pulseAt == null) dragFeedback()
                px = a; py = b; time = e.eventTime
                removeCallbacks(travel)
                if (starting && stroke == Stroke.SELECT) {
                    if (SystemClock.uptimeMillis() >= selectAt) select.run() else delayed.postAtTime(select,selectAt)
                } else if (stroke == Stroke.DRAG) postDelayed(travel,120)
            }
        }
        return true
    }
}
