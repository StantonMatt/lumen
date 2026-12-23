package org.lumen

import android.animation.ValueAnimator
import android.content.Context
import android.graphics.*
import android.os.SystemClock
import android.view.MotionEvent.*
import android.view.View
import androidx.core.graphics.PathParser
import kotlin.math.*

/**
 * Shows on the touch area how to move the pointer and how to click, until each has worked once on this phone.
 * Sizes are in dp. One round takes [ROUND], and times are fractions of it: the drag from .1 to .4, the tap at .6.
 */
internal class Hint(context: Context, private val pulse: Canvas.(Long, Paint) -> Unit, private val learned: (Hint) -> Unit) : View(context) {
    companion object { const val DRAG = 1; const val TAP = 2; const val ROUND = 4300f }
    private val once = context.getSharedPreferences("once", Context.MODE_PRIVATE)
    private var known = once.getInt("hint", 0)
    val done get() = known == DRAG or TAP
    private val unit = resources.displayMetrics.density
    private var began = 0L
    private var far = 0f
    private var held = false

    fun learn(what: Int) {
        if (known and what != 0) return
        known = known or what
        once.edit().putInt("hint", known).apply()
    }
    /** The finger went this far and the pointer with it. */
    fun moved(distance: Float) { far += distance; if (far > 60*unit) learn(DRAG) }

    /** Faint and still under a finger, so that it costs nothing then. */
    fun finger(action: Int) {
        if (action == ACTION_DOWN) { held = true; far = 0f; animate().cancel(); alpha = .12f }
        if (action != ACTION_UP && action != ACTION_CANCEL) return
        held = false
        if (done) animate().alpha(0f).setDuration(400).withEndAction { learned(this) }
        else { began = 0; animate().alpha(1f).setDuration(300); invalidate() }
    }
    override fun onVisibilityAggregated(visible: Boolean) { super.onVisibilityAggregated(visible); began = 0 }
    override fun hasOverlappingRendering() = false

    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        textAlign = Paint.Align.CENTER; textSize = 16f; typeface = Typeface.create(Typeface.DEFAULT,500,false); strokeJoin = Paint.Join.ROUND
    }
    private val arrow = PathParser.createPathFromPathData("M0 0L0 15.5L3.8 12L6.4 17.8L9 16.6L6.5 11L11.4 10.6Z")
    private fun ease(t: Float, from: Float, to: Float): Float { val x = ((t-from)/(to-from)).coerceIn(0f,1f); return x*x*(3-2*x) }
    // The finger's way at time t, from the middle. The pointer above it goes the same way.
    private fun way(t: Float) = ease(t,.1f,.4f).let { PointF(112*it-62,34-46*it+8.8f*sin(2*PI.toFloat()*it)) }

    override fun onDraw(canvas: Canvas) = with(canvas) {
        val now = SystemClock.uptimeMillis()
        if (began == 0L) began = now
        val dragging = known and DRAG == 0; val tapping = known and TAP == 0
        val from = if (dragging) 0f else .47f; val to = if (tapping) 1f else .52f
        val moves = ValueAnimator.areAnimatorsEnabled()
        val t = if (moves) from + (now-began) % (ROUND*(to-from)) / ROUND else if (tapping) .62f else .3f
        val show = ease(t,from,from+.045f)*(1-ease(t,to-.05f,to-.005f))
        val at = way(t); val wave = (t-.6f)*ROUND/1000
        val cx = width/2f; val cy = height/2f+6*unit

        // The dots light up behind the finger, and in a ring around the tap.
        val trail = if (dragging) (0..10).filter { t-it*.02f in .07f.. .43f }.map { way(t-it*.02f) to 1-it/11f } else emptyList()
        dots(width,height,unit) { i, j ->
            val x = (i-cx)/unit; val y = (j-cy)/unit
            var v = 0f
            for ((p, strength) in trail) v = max(v,exp(-((x-p.x).pow(2)+(y-p.y).pow(2))/460)*strength)
            if (wave > 0 && wave < .75f) v = max(v,exp(-(hypot(x-at.x,y-at.y)-125*wave).pow(2)/170)*(1-wave/.75f))
            v *= show
            if (v > .02f) {
                paint.color = Color.argb(v,(91+99*v)/255,(131+87*v)/255,(184+71*v)/255)
                drawCircle(i,j,(1+2*v)*unit,paint)
            }
        }
        translate(cx,cy); scale(unit,unit)
        // One line at a time. The only one left stays where it is.
        val drag = if (tapping) ease(t,0f,.025f)*(1-ease(t,.45f,.475f)) else 1f
        val tap = if (dragging) ease(t,.475f,.5f)*(1-ease(t,.975f,1f)) else 1f
        for ((text, strength) in listOf("Drag to move" to if (dragging) drag else 0f,"Tap to click" to if (tapping) tap else 0f)) {
            paint.color = 0xffe6eefb.toInt(); paint.alpha = (255*strength).roundToInt()
            drawText(text,0f,122-(paint.ascent()+paint.descent())/2,paint)
        }
        translate(at.x,at.y)
        val down = max(ease(t,.05f,.1f)*(1-ease(t,.41f,.46f)),ease(t,.55f,.6f)*(1-ease(t,.66f,.73f)))
        if (down > .01f) {
            val r = 45-15*down
            paint.shader = RadialGradient(0f,0f,r,intArrayOf(0xf2ffffff.toInt(),0xccd6e7ff.toInt(),0x528fbdff,0x008fbdff),floatArrayOf(0f,.28f,.55f,1f),Shader.TileMode.CLAMP)
            paint.alpha = (255*down*show).roundToInt()
            drawCircle(0f,0f,r,paint); paint.shader = null
        }
        translate(16f,-96f)
        save(); scale(1.45f,1.45f)
        paint.color = 0xff06101e.toInt(); paint.alpha = (255*show).roundToInt(); paint.style = Paint.Style.STROKE; paint.strokeWidth = 2.6f; drawPath(arrow,paint)
        paint.color = Color.WHITE; paint.alpha = (255*show).roundToInt(); paint.style = Paint.Style.FILL; drawPath(arrow,paint)
        restore()
        pulse((wave*1000).toLong(),paint)
        if (moves && !held) postInvalidateOnAnimation()
    }
}
