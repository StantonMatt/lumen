package org.lumen

import android.animation.ValueAnimator
import android.content.Context
import android.content.res.Configuration
import android.graphics.*
import android.os.SystemClock
import android.view.Gravity
import android.view.View
import android.view.animation.PathInterpolator
import android.widget.FrameLayout
import androidx.core.graphics.ColorUtils
import androidx.core.graphics.withSave
import androidx.core.view.doOnPreDraw
import kotlin.math.ceil
import kotlin.math.cos
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Lies over the session's page until there is a picture: the computer's landscape moves from its place in the [list] to where the
 * picture will be, and waits there. If that takes a while, the sun rises a little and sinks again. Taking this away ends everything at once.
 */
internal class Opening(context: Context, id: String, private var from: RectF?, private var corners: FloatArray, private val list: View?, private val dim: Boolean,
                       private val color: Int, private val around: (Int) -> Unit, private val cancel: View) : FrameLayout(context) {
    private val land = land(id)
    private val unit = resources.displayMetrics.density
    private val front = RenderNode("Front").apply { setUseCompositingLayer(true, null) } // Drawn once. After that it only moves.
    private var begun = SystemClock.uptimeMillis()
    private var sharp = 0f
    private var to = RectF()
    private val now = RectF()
    private val shape = Path()
    private var run: ValueAnimator? = null
    private var t = 0f
    private var gone = 0f // How far the list has faded.
    private var edge = color
    private val startX = list?.left ?: 0
    private val startY = list?.top ?: 0

    init {
        list?.apply { layoutParams = LayoutParams(width, height) }
        setWillNotDraw(false)
        isClickable = true // What lies below can't be used yet.
        addView(cancel, below(resources.configuration))
        step(if (from == null || !ValueAnimator.areAnimatorsEnabled()) 1f else 0f)
    }

    private fun below(config: Configuration) = LayoutParams(if (config.orientation == Configuration.ORIENTATION_LANDSCAPE) (180 * unit).toInt() else LayoutParams.MATCH_PARENT,
        LayoutParams.WRAP_CONTENT, Gravity.BOTTOM or Gravity.CENTER_HORIZONTAL).apply { (20 * unit).toInt().let { setMargins(it, 0, it, (16 * unit).toInt()) } }
    override fun onConfigurationChanged(config: Configuration) {
        super.onConfigurationChanged(config)
        cancel.layoutParams = below(config)
    }

    /** Where the picture will be. If the computer answers with another shape, the landscape goes on to there from where it is. */
    fun place(spot: Rect) {
        if (to == RectF(spot)) return
        to = RectF(spot)
        if (!now.isEmpty && ValueAnimator.areAnimatorsEnabled()) {
            from = RectF(now).apply { offset(this@Opening.left.toFloat(), this@Opening.top.toFloat()) }
            corners = FloatArray(8) { corners[it] * (1 - t) }
            t = 0f
            run?.cancel()
            run = null
        }
        val scale = ceil(40 * max(land.scale(to), from?.let(land::scale) ?: 0f)) / 40 // Whole pixels, or the edge would be see-through.
        if (scale > sharp) {
            sharp = scale
            front.setPosition(0, 0, (320 * scale).roundToInt(), (200 * scale).roundToInt())
            front.beginRecording().run { scale(scale, scale); land.front(this) }
            front.endRecording()
        }
        invalidate()
        if (t < 1 && run == null) run = ValueAnimator.ofFloat(0f, 1f).apply {
            duration = 240
            interpolator = PathInterpolator(.2f, .8f, .2f, 1f)
            addUpdateListener { step(it.animatedValue as Float) }
        }
        // The first time the session's page takes a while to draw. The movement begins once that's done.
        begin()
    }

    /** On its side the phone hides its bars now. The list stays where it was until it is gone. */
    override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) {
        super.onLayout(changed, left, top, right, bottom)
        list?.translationX = (startX - left).toFloat()
        list?.translationY = (startY - top).toFloat()
    }

    private var drawn = false
    private fun begin() {
        val run = run ?: return
        if (!drawn || run.isStarted) return
        run.start()
        if (gone > 0) return // The sun goes on where it is.
        begun = SystemClock.uptimeMillis()
        rise()
    }
    /** The sun, once the time for it has come. */
    private fun rise() = postInvalidateDelayed(601)

    private fun step(value: Float) {
        t = value
        gone = max(gone, min(1f, t * 1.4f)) // The list is out of the way a little sooner.
        list?.alpha = 1 - gone
        if (gone == 1f) list?.visibility = INVISIBLE // Also for a keyboard and a screen reader.
        cancel.alpha = gone
        edge = ColorUtils.blendARGB(color, AROUND, gone)
        around(edge)
        invalidate()
    }

    override fun onDraw(canvas: Canvas) {
        fun way(a: Float, b: Float) = a + (b - a) * t
        val start = from?.let { RectF(it.left - left, it.top - top, it.right - left, it.bottom - top) } ?: to
        now.set(way(start.left, to.left), way(start.top, to.top), way(start.right, to.right), way(start.bottom, to.bottom))
        // A quick connection stays still.
        val waited = SystemClock.uptimeMillis() - begun - 600
        val moving = waited > 0 && ValueAnimator.areAnimatorsEnabled()
        val up = if (moving) .5f - cos(waited % 3600 / 3600f * 2 * Math.PI.toFloat()) / 2 else 0f
        val glow = if (moving) min(1f, waited / 700f) * (.35f + .65f * up) else 0f
        // Where the phone's bars were, until the list is gone.
        if (list != null && gone < 1) canvas.withSave {
            clipOutRect(startX - left, startY - top, startX - left + list.width, startY - top + list.height)
            drawColor(edge)
        }
        canvas.withSave {
            shape.rewind()
            shape.addRoundRect(now, FloatArray(8) { corners[it] * (1 - t) }, Path.Direction.CW)
            clipPath(shape)
            withSave {
                land.fit(this, now)
                land.sky(this)
                land.sun(this, up, glow)
                scale(1 / sharp, 1 / sharp); drawRenderNode(front)
            }
            if (dim && gone < 1) drawColor(((1 - gone) * 0x29).toInt() shl 24)
        }
        if (moving) postInvalidateOnAnimation()
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        rise() // Earlier Android would forget it.
        doOnPreDraw { viewTreeObserver.registerFrameCommitCallback { post { drawn = true; begin() } } }
    }

    override fun onDetachedFromWindow() {
        super.onDetachedFromWindow()
        run?.cancel()
        run = null // Nor may it begin now.
        front.discardDisplayList()
    }

    companion object { const val AROUND = 0xff0a0f15.toInt() } // The session's own background.
}
