package org.lumen

import android.animation.ValueAnimator
import android.app.Activity
import android.content.Context
import android.content.res.Configuration
import android.graphics.*
import android.graphics.drawable.ColorDrawable
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.InsetDrawable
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
import android.view.animation.PathInterpolator
import android.view.inputmethod.*
import android.widget.*
import androidx.core.graphics.PathParser
import androidx.core.graphics.withSave
import androidx.core.text.buildSpannedString
import androidx.core.text.color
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

private const val LINE = 32 // The line with the name beside the camera, at least, in dp.
private const val REACH = 48 // From the edge of the screen, for a finger on its button.
private const val PANEL = 76 // The buttons over the picture.
private const val ROUND = 18f // Its corners.
private const val ROW = 0xff161e28.toInt()
private val LIVE = 0xff56dbac.toInt()
private val WAITS = 0xfff5b84b.toInt()
private enum class Border { SIDE, TOP, BOTTOM }
private enum class Stroke { STOP, BORDER, TAP, MOVE, SELECT, DRAG, TWO, RIGHT, PAN, PINCH, H, V, EDGE }
class Stream(context: Context, private val send: (Int, Int, Int, Int) -> Unit, private val input: () -> Unit,
             disconnect: () -> Unit, lostSurface: () -> Unit, help: () -> Unit,
             private val paste: (String) -> Boolean = { false }) : FrameLayout(context) {
    private val unitPx = resources.displayMetrics.density
    private fun dp(n: Int) = (n * unitPx).roundToInt()
    private val land get() = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE
    /** A phone on its side: the line runs up the camera's edge. On a tablet it is always at the top. */
    private val side get() = land && resources.configuration.smallestScreenWidthDp < 600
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
    val noticeY get() = if (land || low) frame.top.toFloat() else if (part || full) (pad.bottom-dp(if (out) 60+PANEL+8 else 60)).toFloat() else (frame.bottom+dp(if (keys) 3 else 12)).toFloat()
    /** Where the buttons or the keys begin. */
    val floor get() = if (out && tools.orientation == LinearLayout.HORIZONTAL) tools.top else row.top
    /** The buttons come or go, and a notice above them has another place. */
    var rearranged = {}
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
        fixed(14f); isSingleLine = true; ellipsize = TextUtils.TruncateAt.END; setTextColor(0xfff2f6fc.toInt())
        typeface = Typeface.create(Typeface.DEFAULT,620,false); setShadowLayer(3*unitPx,0f,0f,Color.BLACK)
    }
    val mark = ImageView(context)
    private val quality = label("").apply { fixed(14f); isSingleLine = true }
    fun header(name: String, milliseconds: Int?) {
        ping = milliseconds
        tell()
        if (path.first() != name) { path = listOf(name); showPath() }
    }
    private var path = listOf("")
    /** What that computer shows in front itself, by its own word: names, one per line. They come after the one that is verified. */
    fun way(names: String) { path = path.take(1)+names.split('\n').filter { it.isNotEmpty() }; showPath() }
    /** Where it doesn't fit, the ones in the middle go first. The one that is verified never goes, and the last one stays readable, because the keys go there. */
    private fun showPath() {
        val paint = host.paint; val room = host.width.toFloat()
        fun wide(s: String) = paint.measureText(s)
        fun cut(s: String, room: Float) = TextUtils.ellipsize(s,paint,max(0f,room),TextUtils.TruncateAt.MIDDLE).toString()
        val whole = path.joinToString(" › "); val first = path.first(); val last = path.last()
        val between = if (path.size > 2) " … " else " › "
        val text = if (room <= 1f || path.size == 1) first else listOf(whole,"$first › … › $last".takeIf { path.size > 2 },first+between+last).firstOrNull { it != null && wide(it) <= room }
            ?: (cut(first,max(room-wide(between+last),min(wide(first),6*wide("n"))))+between).let { it+cut(last,room-wide(it)) }
        if (host.text.toString() != text) host.text = text
        host.contentDescription = whole
    }
    private var ping: Int? = null
    /** The dot is green while the picture is live. */
    private fun tell() {
        val waits = spot != null
        val text = if (waits) "Connecting…" else ping?.let { "$it ms" } ?: ""
        val word = waits && (quality.width == 0 || quality.paint.measureText("Connecting") <= quality.width) // Whole, or only the dot.
        quality.text = if (word) "Connecting" else buildSpannedString {
            color(if (live) LIVE else WAITS) { append(if (waits) "●" else "●  ") }
            if (live) append(text) else if (!waits) color(Color.TRANSPARENT) { append(text) } // An old number, but it keeps the dot in its place.
        }
        quality.contentDescription = if (waits) text else if (!live) "Reconnecting" else listOf("Connected",text).filter { it.isNotEmpty() }.joinToString()
    }
    private var live = false
    private val panel = GradientDrawable().apply { setColor(0xff121a24.toInt()); cornerRadius = ROUND*unitPx; setStroke(dp(1),0xff2b3848.toInt()) }
    /** The buttons. They lie over the picture, so nothing moves when they come and go. */
    val tools = LinearLayout(context).apply {
        background = panel
        visibility = INVISIBLE; isClickable = true
    }
    private val once = context.getSharedPreferences("once",Context.MODE_PRIVATE)
    private var out = false
    /** Below the whole monitor upright they cover nothing, and stay there as the user left them. In half a screen the keys leave no room for that. */
    private val covers get() = part || side || full || keys && !land && pad.height() < dp(2*(PANEL+8))
    /** Upright the picture has grown to where they are. */
    private val full get() = zoom > 1 && !land && !keys && frame.height() > pad.height()-dp(PANEL+16)
    private val toggle = ImageView(context).apply {
        contentDescription = "Buttons"; scaleType = ImageView.ScaleType.CENTER; isFocusable = true
        setOnClickListener { if (spot == null) { input(); release(); show(!out); if (!covers) once.edit().putBoolean("buttons",out).apply() } }
    }
    private fun face(on: Boolean) {
        val pill = GradientDrawable().apply { setColor(if (on) 0xff265285.toInt() else 0xff1a2532.toInt()); cornerRadius = dp(13).toFloat(); if (side) setSize(dp(26),dp(44)) else setSize(dp(44),dp(26)) }
        toggle.setImageDrawable(LayerDrawable(arrayOf(pill,icon(context,"M5 3.5H19Q21 3.5 21 5.5V18.5Q21 20.5 19 20.5H5Q3 20.5 3 18.5V5.5Q3 3.5 5 3.5M7 16.5H17",if (on) Color.WHITE else 0xffd9e3f2.toInt(),18))).apply {
            setLayerGravity(1,Gravity.CENTER)
        })
        toggle.stateDescription = if (on) "Shown" else "Hidden"
    }
    private val leaving = Runnable { show(false) }
    private fun show(on: Boolean) {
        removeCallbacks(leaving)
        if (out == on) return
        out = on
        face(on); teach(); rearranged()
        val away = if (inRow) 0f else dp(PANEL+16).toFloat() // In the keys' row they only fade.
        val x = if (tools.orientation == LinearLayout.VERTICAL) (if (mirrored) -away else away) else 0f; val y = if (x == 0f) away else 0f
        tools.animate().cancel()
        if (on) { tools.visibility = VISIBLE; tools.translationX = x; tools.translationY = y; tools.alpha = 0f }
        tools.animate().translationX(if (on) 0f else x).translationY(if (on) 0f else y).alpha(if (on) 1f else 0f).setDuration(if (inRow) 120 else 200)
            .setInterpolator(PathInterpolator(.2f,.8f,.2f,1f)).withEndAction { if (!out) tools.visibility = INVISIBLE }
    }
    /** What they cover has changed: another view, or the phone was turned. */
    private fun settleTools() {
        val now = covers
        // The very first window that fills the phone: they stay for a moment, to show where they go.
        val first = part && !once.getBoolean("window",false)
        if (spot != null || !shown || now == covering && !first) return
        covering = now
        show(first || !now && once.getBoolean("buttons",true))
        if (first) { once.edit().putBoolean("window",true).apply(); postDelayed(leaving,2000) }
    }
    private var covering: Boolean? = null
    val row = LinearLayout(context).apply { setBackgroundColor(ROW) }
    private val mods = mutableSetOf<Int>()
    private val ime = WindowInsets.Type.ime()
    private fun tool(name: String, path: String, action: () -> Unit) = label(name, 11.5f).apply {
        includeFontPadding = false
        contentDescription = name
        isFocusable = true
        if (name == "Disconnect") setTextColor(0xffffafaa.toInt())
        tag = path
        compoundDrawablePadding = dp(6); ellipsize = TextUtils.TruncateAt.END; setLineSpacing(0f,.92f)
        setOnClickListener { input(); release(); removeCallbacks(leaving); action(); if (covers && this !== magnify && !filling) show(false) }
        tools.addView(this, LinearLayout.LayoutParams(-1,-1,1f))
    }
    private var apps: (() -> Unit)? = null
    /** The desktop can list its windows. Older ones can't, and then there is no such tool. Null: it may, but hasn't said so yet. */
    fun offer(open: (() -> Unit)?) {
        apps = open
        list.visibility = VISIBLE
        list.isEnabled = open != null; list.alpha = if (list.isEnabled) 1f else .45f
    }
    private val list by lazy {
        val path = "M4 3.5H15.3Q17.5 3.5 17.5 5.7V13.8Q17.5 16 15.3 16H4.2Q2 16 2 13.8V5.7Q2 3.5 4.2 3.5M2 7.5H17.5M6.5 19Q6.5 20.5 8.2 20.5H19.8Q22 20.5 22 18V9.8Q22 8.1 20.5 8.1"
        tool("Open apps",path) { windowInsetsController?.hide(ime); apps?.invoke() }.apply {
            visibility = GONE
            setTextColor(Tone.LINK.of(true)); typeface = Typeface.create(Typeface.DEFAULT,600,false)
        }
    }
    private fun patch(color: Int, radius: Int) = GradientDrawable().apply { setColor(color); cornerRadius = dp(radius).toFloat() }
    /** Over the picture the names stand below their icons. In the keys' row, [wide] each, beside them and all in the same patch,
     *  or not at all where even smaller letters don't fit. */
    private fun TextView.dress(wide: Int) {
        val on = this === keyboard && keys || this === whole && slow; val open = text == "Open apps"
        val art = icon(context,tag as String,currentTextColor)
        if (inRow) {
            background = InsetDrawable(patch(if (on) 0xff265285.toInt() else if (open) 0xff1e3d63.toInt() else 0xff212c3a.toInt(),10),dp(3),dp(4),dp(3),dp(4))
            art.setBounds(0,0,dp(20),dp(20)); setCompoundDrawables(art,null,null,null)
            textSize = 11.5f
            val beside = dp(20)+compoundDrawablePadding; val fits = (wide-beside-dp(18))/paint.measureText(text.toString())
            if (fits < 1) setTextSize(TypedValue.COMPLEX_UNIT_PX,if (fits < .75f) 0f else textSize*fits)
            setPadding((wide-if (fits < .75f) dp(20) else beside+paint.measureText(text.toString()).toInt())/2,0,0,0)
            gravity = Gravity.CENTER_VERTICAL; maxLines = 1
        } else {
            background = if (on) patch(0xff22436a.toInt(),14) else null
            setCompoundDrawablesWithIntrinsicBounds(null,if (!open) art else LayerDrawable(arrayOf(patch(0xff1e3d63.toInt(),13),art)).apply {
                setLayerInset(0,-dp(13),-dp(6),-dp(13),-dp(6))
            },null,null)
            gravity = Gravity.CENTER_HORIZONTAL; maxLines = 2
        }
    }
    private val keyboard: TextView = tool("Keyboard","M3 5H21Q23 5 23 7V17Q23 19 21 19H3Q1 19 1 17V7Q1 5 3 5M6 9h.1m3 0h.1m3 0h.1m3 0h.1m3 0h.1M6 12h.1m3 0h.1m3 0h.1m3 0h.1m3 0h.1M8 15h8") {
        if (keys) back() else { this@Stream.requestFocus(); windowInsetsController?.show(ime) }
    }
    private var hint: Hint? = Hint(context,{ ms, paint -> pulse(ms,paint,1f) }) { removeView(it); hint = null }.takeUnless { it.done }
    private fun teach() {
        val free = pad.bottom-frame.bottom-if (out) dp(PANEL+16) else 0
        hint?.visibility = if (active && !land && !keys && zoom == 1f && free > dp(270)) VISIBLE else GONE
        hint?.place(0,frame.bottom,width,free)
    }
    private val plus = "M17 10a7 7 0 1 1-14 0a7 7 0 1 1 14 0M15 15l6 6M7 10h6M10 7v6"
    private val fit = "M8 4H4v4m12-4h4v4M4 16v4h4m8 0h4v-4M7 9h10v6H7z"
    private val magnify: TextView = tool("Zoom",plus) {
        zoom = if (zoom > 1) 1f else if (keys) near else tall
        if (keys) savedZoom = zoom // It lasts, also when the keyboard goes.
        viewport(true)
    }
    /** Upright the whole monitor fills the height, and one slides along it. Three times where that is hardly more than it is anyway. */
    private val tall get() = (pad.height()/view.height()/min(pad.width()/view.width(),pad.height()/view.height())).takeIf { !land && !part && it >= 1.5f } ?: 3f
    private var fill: (() -> Unit)? = null
    /** Whether the desktop can show one window in the phone's shape. [fill]: does that with the one in front, null until this connection can. */
    fun fills(can: Boolean, fill: (() -> Unit)?) {
        this.fill = fill
        whole.visibility = if (can || part) VISIBLE else GONE
        swap()
    }
    private var swapped = 0L
    /** One place for the way to the window in front and the way back, so that nothing moves. */
    private val whole by lazy {
        tool("Fill screen","") {
            // The second tap on what was there before must not lead back.
            if (!filling && SystemClock.uptimeMillis()-swapped > 500) { if (part) leave() else fill?.invoke() }
        }
    }
    private var filling = false
    private var slow = false
    private val waits = Runnable { slow = filling; whole.dress(whole.width) }
    /** The desktop is asked for its window in front, or has answered. If that takes a while the button shows that it was pressed. */
    fun filling(on: Boolean) {
        val done = filling && !on
        filling = on
        removeCallbacks(waits)
        if (on) postDelayed(waits,300) else if (slow) waits.run()
        if (done && covers && !part) show(false) // The list has come instead, or a word why not.
    }
    private fun swap() = whole.run {
        isEnabled = part || fill != null; alpha = if (isEnabled) 1f else .45f
        val name = if (part) "Desktop" else "Fill screen"
        if (contentDescription == name && tag != "") return@run
        if (tag != "") swapped = SystemClock.uptimeMillis()
        contentDescription = name; text = name
        tag = if (part) "M4 4.5H20Q22 4.5 22 6.5V14.5Q22 16.5 20 16.5H4Q2 16.5 2 14.5V6.5Q2 4.5 4 4.5M8.5 20.5H15.5"
            else "M7 3.5H17Q19 3.5 19 5.5V18.5Q19 20.5 17 20.5H7Q5 20.5 5 18.5V5.5Q5 3.5 7 3.5M12 7V17M9.5 9.5L12 7L14.5 9.5M9.5 14.5L12 17L14.5 14.5"
        setTextColor(if (part) 0xff5fe0cf.toInt() else 0xffd9e3f2.toInt())
        dress(width)
        if (part && covers) show(false) // The window is there.
    }
    /** The shape of the free area, whatever covers it right now. 540 pixels across the narrow side is the smallest text that is still easy to read. */
    private fun free(): Point {
        val all = context.getSystemService(WindowManager::class.java)!!.currentWindowMetrics
        // On its side Android's bars go, except in half a screen.
        val bars = if (land && (context as? Activity)?.isInMultiWindowMode != true) 0 else WindowInsets.Type.systemBars()
        val no = all.windowInsets.getInsetsIgnoringVisibility(if (side) bars else bars or WindowInsets.Type.displayCutout())
        val line = line(all.windowInsets)
        val w = all.bounds.width()-no.left-no.right-if (side) line else 0
        val h = all.bounds.height()-no.bottom-above-if (side) 0 else line
        val s = 540f/min(w,h)
        return Point((w*s).roundToInt() and -2,(h*s).roundToInt() and -2)
    }
    /** Ask for the picked window in that shape. */
    fun ask() { shape = free(); send(12,shape.x,shape.y,0) }
    /** The phone may have been turned. */
    fun turned() { if (asked && free() != shape) ask() }
    /** Back to the whole monitor. Only a button leads here, because two fingers or Back did it by accident. The window stays where it is. */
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
    /** Android's own line, where it stays above us whatever we ask for: in half a screen. */
    private val above get() = IntArray(2).also(::getLocationInWindow)[1]
    /** How high the line with the name is, or how wide. Android's own line makes room for it. */
    private fun line(insets: WindowInsets?): Int {
        if (above > 0 && !side) return dp(LINE)
        val camera = insets?.getInsetsIgnoringVisibility(if (side) WindowInsets.Type.displayCutout() else WindowInsets.Type.displayCutout() or WindowInsets.Type.statusBars())
        return max(dp(LINE),if (camera == null) 0 else if (side) max(camera.left,camera.right) else camera.top)
    }
    private fun steer(x: Float, y: Float) {
        rx = x.coerceIn(wanted.left.toFloat(),wanted.right-1f); ry = y.coerceIn(wanted.top.toFloat(),wanted.bottom-1f)
    }
    private var glide: ValueAnimator? = null
    /** Zoom from what is on screen to what the user should see, once the pictures show it. */
    private fun settle() {
        if (closed || goal == wanted || !covered.contains(wanted)) return
        goal = wanted
        stay(); moved = false
        if (part) whole.visibility = VISIBLE
        swap()
        settleTools()
        glide?.cancel(); spring?.cancel(); spring = null; strain = 1f
        val from = RectF((frame.left-ox)/scale,(frame.top-oy)/scale,(frame.right-ox)/scale,(frame.bottom-oy)/scale); val to = RectF(wanted)
        zoom = 1f; savedZoom = 1f
        if (low) { view.set(to); if (!part) zoom = near; viewport(true); return teach() } // Still typing in a strip: to the pointer, as near as before.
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
        glide = ValueAnimator.ofFloat(0f,1f).apply { duration = 200; interpolator = PathInterpolator(.2f,.8f,.2f,1f); addUpdateListener { at(it.animatedFraction) }; start() }
    }
    init {
        isFocusableInTouchMode = true; isMotionEventSplittingEnabled = false
        setBackgroundColor(0xff0a0f15.toInt())
        addView(movie); hint?.let(::addView); addView(host); addView(mark); addView(quality); addView(toggle); addView(row); addView(tools)
        face(false)
        for (button in listOf(list,whole)) button.visibility = GONE // In this order.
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
    fun await(spot: (Rect) -> Unit) { this.spot = spot; tell() }
    fun size(w: Int, h: Int) {
        if (width > 0 && w == this.w && h == this.h) return
        this.w = w; this.h = h; rx = w / 2f; ry = h / 2f
        covered = Rect(0,0,w,h); wanted = covered; goal = covered; view.set(covered)
        movie.holder.setFixedSize(w,h); requestLayout()
    }
    fun live() { if (!closed) { if (keys) send(15,1,0,0); spot = null; active = true; shown = true; connected(); keepScreenOn = true; settleTools(); teach(); invalidate(); point() } }
    private var dimmed = false
    private var dark = 0f
    private var darkens: ValueAnimator? = null
    /** Whether the picture is old, because nothing arrives. A new one is there at once. */
    fun dim(on: Boolean) {
        if (dimmed == on) return
        dimmed = on
        darkens?.cancel()
        if (on) darkens = ValueAnimator.ofFloat(0f,1f).apply {
            duration = 200; interpolator = PathInterpolator(.2f,.8f,.2f,1f)
            addUpdateListener { dark = it.animatedValue as Float; invalidate() }; start()
        } else invalidate()
    }
    fun connected(on: Boolean = active) { live = on; tell() }
    /** Keep the last picture without control while the connection comes back. */
    fun hold() { release(); active = false; settled = true; connected(); teach(); point() }
    fun close() {
        release(); active = false; point(); closed = true; keepScreenOn = false; pending = null
        stay(); glide?.cancel(); spring?.cancel(); windowInsetsController?.hide(ime)
    }
    fun back(): Boolean {
        if (keys) windowInsetsController?.hide(ime)
        else if (out && covers) show(false)
        else return false
        return true
    }
    private val pad = Rect()
    private fun View.place(l: Int, t: Int, w: Int, h: Int) {
        measure(MeasureSpec.makeMeasureSpec(w,MeasureSpec.EXACTLY),MeasureSpec.makeMeasureSpec(h,MeasureSpec.EXACTLY))
        layout(l,t,l+w,t+h)
    }
    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        val open = rootWindowInsets?.isVisible(ime) == true && typing
        val restoring = keys && !open; val stayed = keys && open
        val center = changed || keys != open
        if (center) {
            release()
            if (keys != open) {
                if (open) {
                    savedZoom = zoom; savedOrigin.set(ox,oy); if (!part) zoom = max(zoom, near)
                } else {
                    zoom = savedZoom; ox = savedOrigin.x; oy = savedOrigin.y
                }
                stay(); moved = false; send(15,if (open) 1 else 0,0,0)
                keys = open; keyboard.contentDescription = if (open) "Hide keys" else "Keyboard"
            }
        }
        val line = line(rootWindowInsets)
        // Half a screen or a phone on its side with a keyboard: as much of the picture as there is room for.
        low = keys && (side || !land && height < dp(LINE+48+96))
        if (stayed && !part && zoom == usual) zoom = near // Turned while typing. One chosen by hand stays.
        usual = near
        if (inRow != low) {
            inRow = low
            tools.background = if (inRow) ColorDrawable(ROW) else panel
            tools.animate().cancel() // What was still on its way belongs to the other place.
            tools.translationX = 0f; tools.translationY = 0f; tools.alpha = 1f; tools.visibility = if (out) VISIBLE else INVISIBLE
        }
        val head = if (side) 0 else line
        val extra = if (!keys) 0 else dp(if (low) 36 else 48)
        val area = max(1,height - extra - head)
        val camera = rootWindowInsets?.displayCutout
        mirrored = side && (camera?.safeInsetRight ?: 0) > (camera?.safeInsetLeft ?: 0)
        row.place(0,height-extra,width,extra)
        pad.set(if (side && !mirrored) line else 0,head,max(1,if (mirrored) width-line else width),head+area)
        title(line,if (side) area else width,if (!side) camera?.boundingRectTop?.takeIf { above == 0 } else (if (mirrored) camera?.boundingRectRight else camera?.boundingRectLeft)?.let { Rect(it).apply { offset(0,-above) } })
        // Below each other on a phone on its side, unless a keyboard leaves no room for that.
        val flat = !side || area < dp(300)
        tools.orientation = if (flat) LinearLayout.HORIZONTAL else LinearLayout.VERTICAL
        val across = if (inRow) width else if (flat) min(pad.width()-dp(16),dp(480)) else dp(86); val high = if (inRow) extra else if (flat) min(dp(PANEL),area-dp(16)) else area-dp(16)
        val count = (0 until tools.childCount).count { tools.getChildAt(it).visibility != GONE }
        val ends = if (flat && !inRow) dp(6) else 0; val room = if (flat) (across-2*ends)/count else across
        tools.setPadding(ends,0,ends,0)
        for (i in 0 until tools.childCount) (tools.getChildAt(i) as TextView).apply {
            (layoutParams as LinearLayout.LayoutParams).apply { width = if (flat) 0 else -1; height = if (flat) -1 else 0 }
            textSize = 11.5f
            if (textSize > room/5.3f) setTextSize(TypedValue.COMPLEX_UNIT_PX,room/5.3f) // So that the names fit side by side.
            setPadding(0,if (flat) dp(14) else max(0,(high/count-dp(24)-compoundDrawablePadding-lineHeight)/2),0,0)
            dress(room)
        }
        if (inRow) tools.place(0,height-extra,width,extra) else tools.place(if (flat) pad.left+(pad.width()-across)/2 else if (mirrored) dp(8) else width-dp(8)-across,if (flat) pad.bottom-dp(8)-high else pad.top+dp(8),across,high)
        if (changed) turned()
        viewport(center && !restoring)
        if (restoring && !pointerVisible) viewport(true) // It moved on while typing.
        teach()
    }
    private var low = false
    private var inRow = false // The buttons take the place of the keys' row, so they never cover what one types.
    private var usual = 3f
    /** Three times the whole monitor, as upright. On its side the letters get the same size, whatever is left of the height. */
    private val near get() = if (side) 3f*resources.displayMetrics.run { min(widthPixels,heightPixels) }/max(1,width) else 3f
    private var mirrored = false // The camera is on the right.
    private val reach = Rect() // Where a tap is meant for the button in the line.
    /** Picture and name before the camera, behind it the button for the others, and the state at the end. [length]: of the line, [hole]: the camera. */
    private fun title(line: Int, length: Int, hole: Rect?) {
        if ((toggle.drawable.intrinsicHeight > toggle.drawable.intrinsicWidth) != side) face(out)
        val tight = length < dp(220) // Above a keyboard on a phone on its side only the button has room.
        val at = if (hole == null || hole.isEmpty) IntRange(length/2,length/2) else if (side) hole.top..hole.bottom else hole.left..hole.right
        val middle = (at.first+at.last)/2 in length/3..length*2/3 // Other phones have it in a corner.
        val from = if (middle || at.last > length/2) 0 else at.last; val to = if (middle || at.first < length/2) length else min(length,at.first)
        val wide = dp(60)
        val button = min(length-wide,if (!middle) to-dp(if (tight) 8 else 92)-wide else if (at.first == at.last) (from+to-wide)/2 else at.last) // The name gets the room.
        val before = if (middle) min(at.first,button) else button
        val x = if (mirrored) width-line else 0
        for (v in listOf(mark,host,quality)) v.visibility = if (tight) INVISIBLE else VISIBLE
        if (side) {
            mark.place(x+(line-dp(25))/2,from+dp(24),dp(25),dp(19)) // Clear of the screen's round corner.
            up(host,x,from+dp(51),line,before-from-dp(59),Gravity.END)
            toggle.place(x,button,line,wide)
            up(quality,x,button+wide,line,to-dp(20)-button-wide,Gravity.START)
            reach.set(if (mirrored) width-dp(REACH) else 0,button,if (mirrored) width else dp(REACH),button+wide)
        } else {
            mark.place(from+dp(20),(line-dp(19))/2,dp(25),dp(19))
            host.rotation = 0f; quality.rotation = 0f
            host.gravity = Gravity.CENTER_VERTICAL or Gravity.START; quality.gravity = Gravity.CENTER_VERTICAL or Gravity.END
            host.place(from+dp(53),0,max(1,before-from-dp(59)),line)
            toggle.place(button,0,wide,line)
            quality.place(button+wide,0,max(1,to-dp(20)-button-wide),line)
            reach.set(button,0,button+wide,dp(REACH))
        }
        if (spot != null) tell()
        if (path.size > 1) showPath() // For the room there is now.
    }
    /** Text that runs upwards. Without any width each new value would lay out the whole screen. */
    private fun up(v: TextView, x: Int, y: Int, w: Int, length: Int, gravity: Int) {
        val h = max(1,length)
        v.rotation = -90f; v.gravity = Gravity.CENTER_VERTICAL or gravity
        v.place(x+(w-h)/2,y+(h-w)/2,h,w)
    }
    /** How far two fingers have closed beyond "fills the phone", 1 if not at all. A picked window gives way by 6 % at most, and springs back. */
    private var strain = 1f
    private val give get() = 1f-.06f*(1f-exp(4f*(strain-1f)))
    private var spring: ValueAnimator? = null
    private fun relax() {
        if (strain == 1f || spring != null) return
        spring = ValueAnimator.ofFloat(strain,1f).apply {
            duration = 180; interpolator = android.view.animation.DecelerateInterpolator()
            addUpdateListener { strain = it.animatedValue as Float; if (strain == 1f) spring = null; viewport() }; start()
        }
    }
    private fun viewport(center: Boolean = false) {
        val wide = max(1,pad.width())
        val fits = wide/view.width()
        scale = (if (part && keys || low) fits else min(fits,pad.height()/view.height())) * zoom * give
        // Never empty, whatever part a desktop sends. The next zoom starts from here and divides by it.
        val fw = min(wide,max(1,(view.width()*scale).roundToInt()))
        val fh = max(1,min((view.height()*scale).roundToInt(),if (land || part || low || !keys || zoom == 1f) pad.height() else max(pad.height()/2,(pad.height()*.84f).toInt()-dp(PANEL+16))))
        val top = if (land) pad.centerY()-fh/2 else pad.top+(fh/give-fh).roundToInt()/2
        val left = pad.left+(wide-fw)/2
        frame.set(left,top,left+fw,top+fh)
        if (center) { ox = frame.centerX()-rx*scale; oy = frame.centerY()-ry*scale }
        inside()
        val l = ox.roundToInt(); val t = oy.roundToInt()
        movie.place(l,t,(w*scale).roundToInt(),(h*scale).roundToInt())
        movie.clipBounds = Rect(frame.left-l,frame.top-t,frame.right-l,frame.bottom-t)
        val title = if (zoom > 1) "Fit" else "Zoom"
        if (magnify.contentDescription != title) {
            magnify.contentDescription = title; magnify.text = title
            magnify.tag = if (title == "Fit") fit else plus
            magnify.dress(magnify.width)
            teach()
        }
        settleTools()
        spot?.invoke(frame)
        point(true)
        invalidate()
    }
    private fun inside() {
        val l = frame.left-view.left*scale; val t = frame.top-view.top*scale
        ox = ox.coerceIn(min(l,frame.right-view.right*scale),l)
        oy = oy.coerceIn(min(t,frame.bottom-view.bottom*scale),t)
    }

    private var touching = false // A finger is on the screen.
    private var moved = false // Somebody has moved the picture by hand. It stays there until the text is in view again.
    private var slid = 0L
    private var slide: ValueAnimator? = null
    private var caret: PointF? = null
    private val follow = Runnable { caret?.let(::follow) }
    /** Where one types, on the monitor. The picture follows while the keyboard is open. */
    fun typed(x: Int, y: Int) { caret = PointF(x.toFloat(),y.toFloat()); follow.run() }
    /** Only when the text leaves the middle, so that the picture rests while one types a line, and at most twice a second. */
    private fun follow(at: PointF) {
        removeCallbacks(follow)
        if (!keys || !allowed || touching || !settled || goal != wanted) return
        val x = ox+at.x*scale-frame.left; val y = oy+at.y*scale-frame.top; val w = frame.width(); val h = frame.height()
        if (moved && (x < 0 || x > w || y < 0 || y > h)) return
        moved = false
        val rest = slid+500-SystemClock.uptimeMillis()
        if (rest > 0) { postDelayed(follow,rest); return }
        val fromX = ox; val fromY = oy
        if (x < .08f*w) ox += .15f*w-x else if (x > .88f*w) ox += .6f*w-x
        if (y < .2f*h || y > .8f*h) oy += .4f*h-y
        inside()
        val toX = ox; val toY = oy; ox = fromX; oy = fromY
        if (hypot(toX-ox,toY-oy) < 1f) return
        slid = SystemClock.uptimeMillis()
        slide = ValueAnimator.ofFloat(0f,1f).apply {
            duration = 200; interpolator = PathInterpolator(.2f,.8f,.2f,1f)
            addUpdateListener { val t = it.animatedValue as Float; ox = fromX+(toX-fromX)*t; oy = fromY+(toY-fromY)*t; viewport() }; start()
        }
    }
    private fun stay() { slide?.cancel(); caret = null; removeCallbacks(follow) }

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
        if (dimmed || spot != null) { paint.color = if (dimmed) (0x91*dark).roundToInt() shl 24 or 0x0c1014 else Opening.AROUND; paint.style = Paint.Style.FILL
            canvas.withSave {
                if (out) clipOutPath(Path().apply { tools.run { addRoundRect(left.toFloat(),top.toFloat(),right.toFloat(),bottom.toFloat(),ROUND*unitPx,ROUND*unitPx,Path.Direction.CW) } })
                drawRect(frame,paint)
            } } // "Disconnect" still works.
        if (!active) return
        val drag = stroke == Stroke.DRAG
        if (drag && !land && !part && !full) {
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
        if (!allowed || event.isSystem || tools.hasFocus() || toggle.hasFocus()) return super.dispatchKeyEvent(event)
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
    private var border: Border? = null // Android's, where the finger came down.
    private var finger = 0
    private val slop = ViewConfiguration.get(context).scaledTouchSlop
    private var px = 0f
    private var py = 0f
    private var span = 0f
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
            val dx = step(px-pad.left,pad.width()); val dy = step(py-pad.top,pad.height())
            if (dx != 0f || dy != 0f) { input(); move(dx,dy); postDelayed(this,20) }
        }
    }
    fun release() {
        relax(); tapAt = -301L; delayed.removeCallbacks(select)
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
        if (!focus) release()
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
        if (ox != x || oy != y) { moved = true; viewport() } else point()
    }
    private val gestures get() = rootWindowInsets?.getInsets(WindowInsets.Type.systemGestures()) ?: Insets.NONE
    /** Where Android's own swipes begin in its window. This view can end before that, above a keyboard or beside Android's bars. */
    private fun border(x: Float, y: Float): Border? {
        val at = IntArray(2).also(::getLocationInWindow); val left = x+at[0]; val top = y+at[1]
        return gestures.run { when {
            top > rootView.height-bottom -> Border.BOTTOM
            left < this.left || left > rootView.width-right -> Border.SIDE
            top < this.top -> Border.TOP
            else -> null
        } }
    }
    override fun dispatchTouchEvent(e: MotionEvent) = touch(e).also {
        if (!it && e.actionMasked == ACTION_DOWN) touching = false // Nothing here takes this finger, so nobody says when it goes.
        hint?.finger(e.actionMasked)
    }
    private fun touch(e: MotionEvent): Boolean {
        val action = e.actionMasked
        // A drag follows the finger that started it, whatever other fingers do.
        val i = if (stroke == Stroke.DRAG) max(0,e.findPointerIndex(finger)) else 0
        val a = e.getX(i); val b = e.getY(i)
        touching = action != ACTION_UP && action != ACTION_CANCEL
        if (action == ACTION_DOWN) {
            stay()
            finger = e.getPointerId(0)
            val nearby = e.eventTime-tapAt in 0L..300L && hypot(a-px,b-py) <= slop
            tapAt = -301L
            if (!nearby) selectAt = 0L
            if (active) input()
            if (!pad.contains(a.toInt(),b.toInt()) || out && a.toInt() in tools.left until tools.right && b.toInt() in tools.top until tools.bottom) return super.dispatchTouchEvent(e)
            border = border(a,b)
            if (out && covers && border == null && !reach.contains(a.toInt(),b.toInt())) show(false) // They lay in the way. The finger means what is below.
            if (!allowed || !settled || !covered.contains(wanted)) return true
            requestUnbufferedDispatch(e); movie.requestUnbufferedDispatch(e)
            stroke = when {
                side && !out && !mirrored && a > width - gestures.right - dp(28) -> Stroke.EDGE.also { border = border ?: Border.SIDE }
                border != null -> Stroke.BORDER
                else -> Stroke.TAP
            }
            px = a; py = b; time = e.eventTime
            pulseAt = null
            pan = zoom > 1 && !low && frame.contains(a.toInt(),b.toInt()) // The low picture has no strip beside it, so two fingers scroll there.
            if (stroke == Stroke.TAP && !nearby) postDelayed(buzz,400)
        }
        if (action == ACTION_UP || action == ACTION_CANCEL) {
            delayed.removeCallbacks(select); removeCallbacks(buzz); removeCallbacks(travel)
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
        // Where Android's own swipes begin, only those into the picture are its. A tap clicks, and a finger along the edge moves the
        // pointer. Along the bottom it would change the app. Decided once, where the finger leaves its place.
        if (action == ACTION_MOVE && (stroke == Stroke.BORDER || stroke == Stroke.EDGE) && border != null && hypot(a-px,b-py) > slop) {
            val across = abs(a-px); val down = abs(b-py)
            if (border == Border.SIDE && down > 2*across || border == Border.TOP && across > 2*down) {
                if (out && covers) show(false)
                stroke = Stroke.TAP
            } else if (stroke == Stroke.BORDER) stroke = Stroke.STOP
            else border = null
        }
        when {
            e.pointerCount > 2 && stroke != Stroke.DRAG -> release()
            action == ACTION_POINTER_DOWN -> {
                val x = e.getX(e.actionIndex); val y = e.getY(e.actionIndex)
                // At the border, too: with a second finger Android gives up its own swipe.
                if (stroke != Stroke.TAP && stroke != Stroke.BORDER && stroke != Stroke.EDGE || heldLong || !pad.contains(x.toInt(),y.toInt())) { release(); return true }
                pan = pan && frame.contains(x.toInt(),y.toInt())
                stroke = Stroke.TWO; rest = 0f
                spring?.end() // Each gesture starts at "fills the phone".
                px = (a+e.getX(1))/2; py = (b+e.getY(1))/2
                span = hypot(a-e.getX(1),b-e.getY(1)).coerceAtLeast(1f)
                onPad = !frame.contains(px.toInt(),py.toInt())
            }
            action == ACTION_POINTER_UP -> {
                relax()
                px = e.getX(1-e.actionIndex); py = e.getY(1-e.actionIndex)
                stroke = if (stroke == Stroke.TWO) Stroke.RIGHT else Stroke.STOP
            }
            action == ACTION_UP -> {
                val click = if (stroke == Stroke.RIGHT) 3 else 1
                val tapped = stroke == Stroke.TAP || stroke == Stroke.BORDER || stroke == Stroke.EDGE && border != null
                if (stroke == Stroke.DRAG) send(2,nx,ny,1)
                else if (tapped && !heldLong && reach.contains(px.toInt(),py.toInt())) toggle.performClick() // Only a tap. Everything else there belongs to the picture.
                else if (!heldLong && (stroke == Stroke.RIGHT || tapped) && !bringPointer()) {
                    if (out && covers) show(false) // At the border they are still there.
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
            stroke == Stroke.BORDER || stroke == Stroke.STOP -> return true
            stroke == Stroke.EDGE -> if (px-a > dp(24)) { release(); show(true) } // No Ctrl stays armed under the row that covers it.
            e.pointerCount == 2 && stroke != Stroke.DRAG -> {
                val cx = (a+e.getX(1))/2; val cy = (b+e.getY(1))/2
                val gap = hypot(a-e.getX(1),b-e.getY(1)).coerceAtLeast(1f)
                val dx = cx-px; val dy = cy-py
                if (stroke == Stroke.TWO) {
                    stroke = when {
                        abs(gap-span) >= slop -> Stroke.PINCH
                        hypot(dx,dy) < slop -> return true
                        // Where the picture fills the height exactly, it can't go up or down. Then that scrolls, as below it.
                        pan && (abs(dx) > abs(dy) || view.height()*scale > frame.height()+1) -> Stroke.PAN
                        abs(dy) >= abs(dx) -> Stroke.V
                        else -> Stroke.H
                    }
                    if (stroke == Stroke.V || stroke == Stroke.H) bringPointer()
                }
                if (stroke == Stroke.PAN && abs(gap-span) >= 2*slop) {
                    stroke = Stroke.PINCH
                    span = gap
                }
                if (stroke == Stroke.PINCH || stroke == Stroke.PAN) {
                    val all = zoom*strain*(gap/span)
                    val next = if (stroke == Stroke.PAN) zoom else all.coerceIn(1f,maxOf(4f,tall,zoom))
                    if (part && stroke == Stroke.PINCH && ValueAnimator.areAnimatorsEnabled()) {
                        if (strain > .9f && all <= .9f) performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
                        strain = min(all,1f)
                    }
                    val atPointer = onPad && pointerVisible
                    val ax = if (!onPad) px-ox else if (atPointer) rx*scale else frame.exactCenterX()-ox
                    val ay = if (!onPad) py-oy else if (atPointer) ry*scale else frame.exactCenterY()-oy
                    ox += dx + ax * (1-next/zoom)
                    oy += dy + ay * (1-next/zoom)
                    zoom = next; moved = true; viewport()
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
