package org.lumen

import android.animation.ValueAnimator
import android.content.Context
import android.graphics.*
import android.graphics.drawable.Drawable
import android.view.Gravity
import android.view.View
import android.view.animation.PathInterpolator
import android.widget.FrameLayout
import android.widget.ImageView
import androidx.core.graphics.ColorUtils
import androidx.core.graphics.PathParser
import androidx.core.graphics.withSave
import androidx.core.view.doOnAttach
import androidx.core.view.doOnDetach
import kotlin.math.max
import kotlin.math.min

/**
 * The state of a computer shows in its little screen: its landscape, half of it while connecting, a person while somebody
 * uses it, nothing if it can't be opened, a plus if it's not paired yet.
 */
internal enum class Look { LIT, UNKNOWN, OFF, USED, WAITING, LOST, FOUND }
internal enum class Kind { DESKTOP, LAPTOP, PHONE }

/** Lumen's own colours, all in this one place: light, dark. Here is this phone, there the computer it controls. LINK is HERE as text. */
internal enum class Tone(private val light: Int, private val dark: Int) {
    HERE(0x1b5fda, 0x3b82ff), LINK(0x1b5fda, 0x79aaff), THERE(0x0c9a8a, 0x1cc8b4), NOTICE(0xbf7810, 0xf5b84b), STOP(0xc22f3d, 0xff8088), QUIET(0x6b778c, 0x9ba8c3);
    fun of(night: Boolean) = (if (night) dark else light) or Color.BLACK
}

/** One of the 24 landscapes in client/faces.h, 320 by 200. */
internal class Land(face: Int) {
    private val layers: List<Pair<Path, Int>>
    private val sun: Float
    private var halo: Shader? = null
    private val sky = Paint()
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
    init {
        val lines = Native.face(face).lines()
        val first = lines[0].split(' ')
        val colors = first.dropLast(1).map { it.toInt(16) or Color.BLACK }
        sun = first.last().toFloat()
        sky.shader = LinearGradient(0f, 0f, 0f, 144f, colors[0], colors[1], Shader.TileMode.CLAMP)
        layers = lines.drop(1).map { line ->
            val (color, alpha, path) = line.split(' ', limit = 3)
            PathParser.createPathFromPathData(path) to (colors[color.toInt()] and 0xffffff or (alpha.toInt() * 255 / 100 shl 24))
        }
    }
    /** Fills the area, cutting off what is too much but not the sun. */
    fun draw(canvas: Canvas, area: RectF) = canvas.withSave { fit(this, area); paint(this) }
    fun scale(area: RectF) = max(area.width() / 320, area.height() / 200)
    fun fit(canvas: Canvas, area: RectF) {
        val scale = scale(area)
        val half = area.width() / scale / 2
        canvas.translate(area.centerX() - max(half, min(sun, 320 - half)) * scale, area.centerY() - max(85f, area.height() / scale / 2) * scale)
        canvas.scale(scale, scale)
    }
    fun paint(canvas: Canvas) { sky(canvas); sun(canvas); front(canvas) }
    fun sky(canvas: Canvas) = canvas.drawRect(0f, 0f, 320f, 200f, sky)
    fun front(canvas: Canvas) { for ((path, color) in layers.drop(1)) canvas.drawPath(path, paint.also { it.color = color }) }
    /** Between the sky and the rest. It can stand higher ([up], 0 to 1) and glow. */
    fun sun(canvas: Canvas, up: Float = 0f, glow: Float = 0f) = canvas.withSave {
        val (path, color) = layers[0]
        translate(0f, -9 * up)
        if (glow > 0) {
            val round = RectF().also { path.computeBounds(it, true) }
            val halo = halo ?: RadialGradient(round.centerX(), round.centerY(), round.width() * 1.15f, color and 0xffffff or (0xbf shl 24), color and 0xffffff, Shader.TileMode.CLAMP).also { halo = it }
            paint.color = Color.BLACK
            paint.alpha = (255 * glow).toInt()
            paint.shader = halo
            drawCircle(round.centerX(), round.centerY(), round.width() * 1.15f, paint)
            paint.shader = null
        }
        drawPath(path, paint.also { it.color = color })
    }
}

private const val SHADE = 0x9e0b1222.toInt()
private val lands = HashMap<Int, Land>()
internal fun land(id: String) = Face.of(id).let { lands.getOrPut(it) { Land(it) } }

/** What this device calls itself. An open foldable is as large as a tablet. */
internal val Context.handheld get() = if (resources.configuration.smallestScreenWidthDp >= 600) "tablet" else "phone"

/** A device. The frame says whose it is: this one's ([here]) or another one's. [id]: the paired computer, which gives it its landscape. */
internal class Face(context: Context, val kind: Kind, private val look: Look, id: String?, here: Boolean, night: Boolean) : Drawable() {
    companion object {
        /** The same as lumen_face in client/src/lib.rs. The id is the digest of the computer's certificate. */
        fun of(id: String) = id.substring(0, 2).toInt(16) % 3 shl 3 or id.substring(2, 4).toInt(16) % 8
    }
    private val land = id?.let(::land)
    private val unit = context.resources.displayMetrics.density
    private val color = when (look) {
        Look.OFF, Look.UNKNOWN -> Tone.QUIET
        Look.USED -> Tone.NOTICE
        Look.LOST -> Tone.STOP
        else -> if (here) Tone.HERE else Tone.THERE
    }.of(night)
    /** The screen in it, in parts of 48 by 36. */
    val glass = when (kind) {
        Kind.DESKTOP -> RectF(4f, 3f, 44f, 27.5f)
        Kind.LAPTOP -> RectF(8.5f, 4f, 39.5f, 26f)
        Kind.PHONE -> RectF(15f, 2f, 33f, 34f)
    }
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply { strokeCap = Paint.Cap.ROUND }
    private val shape = Path().apply { addRoundRect(glass, 4.5f, 4.5f, Path.Direction.CW) }

    override fun getIntrinsicWidth() = (44 * unit).toInt()
    override fun getIntrinsicHeight() = (33 * unit).toInt()
    override fun draw(canvas: Canvas) = canvas.withSave {
        translate(bounds.left.toFloat(), bounds.top.toFloat())
        scale(bounds.width() / 48f, bounds.height() / 36f)
        paint.style = Paint.Style.FILL
        if (look != Look.OFF && look != Look.LOST && look != Look.FOUND) withSave {
            clipPath(shape)
            if (look == Look.WAITING) clipRect(glass.left, glass.centerY(), glass.right, glass.bottom)
            if (look == Look.UNKNOWN) saveLayerAlpha(glass, 102)
            if (land != null) land.draw(this, glass)
            else drawColor(if (look == Look.USED) this@Face.color else this@Face.color and 0xffffff or 0x29000000) // This phone, or a computer that is just being paired.
            if (look == Look.USED) {
                if (land != null) drawColor(SHADE)
                translate(0f, if (kind == Kind.PHONE) 4f else 0f)
                paint.color = Color.WHITE
                drawCircle(24f, 12f, 4.2f, paint)
                drawArc(16f, 16f, 32f, 32f, 180f, 180f, true, paint)
            }
        }
        paint.color = color
        paint.style = Paint.Style.STROKE
        paint.strokeWidth = 2.2f
        if (look == Look.LOST) paint.pathEffect = DashPathEffect(floatArrayOf(7f, 5f), 0f)
        drawPath(shape, paint)
        paint.pathEffect = null
        paint.strokeWidth = 2.6f
        if (look == Look.FOUND) {
            drawLine(glass.centerX() - 4.5f, glass.centerY(), glass.centerX() + 4.5f, glass.centerY(), paint)
            drawLine(glass.centerX(), glass.centerY() - 4.5f, glass.centerX(), glass.centerY() + 4.5f, paint)
        }
        if (kind == Kind.LAPTOP) drawLine(3.5f, 31f, 44.5f, 31f, paint)
        if (kind == Kind.DESKTOP) drawLine(17f, 33f, 31f, 33f, paint)
    }
    override fun setAlpha(alpha: Int) {}
    override fun setColorFilter(filter: ColorFilter?) {}
    @Deprecated("Android still asks for it") override fun getOpacity() = PixelFormat.TRANSLUCENT
}

/** The landscape of a computer across a card. Its light and the shade of "In use" fade over from [glow], how each one last was. */
internal class Scene(context: Context, kind: Kind, look: Look, id: String, asking: Boolean, night: Boolean, glow: MutableMap<String, Float>) : FrameLayout(context) {
    init {
        val land = land(id)
        val dark = "$id shade"
        var shade = glow[dark] ?: 0f
        val picture = object : View(context) {
            override fun onDraw(canvas: Canvas) = land.draw(canvas, RectF(0f, 0f, width.toFloat(), height.toFloat()))
        }.apply {
            setLayerType(LAYER_TYPE_HARDWARE, null) // Kept as a finished picture. A finger on the card would draw it anew each time.
            alpha = glow[id] ?: PALE
        }
        val veil = object : View(context) {
            override fun onDraw(canvas: Canvas) = canvas.drawColor(ColorUtils.blendARGB(if (night) (0x29 * picture.alpha).toInt() shl 24 else 0, SHADE, shade))
        }
        addView(picture)
        addView(veil)
        val light = picture.alpha
        val was = shade
        val next = when {
            asking -> max(light, PALE) // Until there is an answer it stays as it was.
            look == Look.OFF || look == Look.LOST -> 0f
            else -> if (look == Look.UNKNOWN) PALE else 1f
        }
        val shaded = if (look == Look.USED) 1f else if (asking) was else 0f
        if (light != next || was != shaded) doOnAttach {
            val fade = ValueAnimator.ofFloat(0f, 1f).setDuration(200)
            fade.interpolator = PathInterpolator(.2f, .8f, .2f, 1f)
            fade.addUpdateListener {
                val t = it.animatedValue as Float
                picture.alpha = light + (next - light) * t
                shade = was + (shaded - was) * t
                veil.invalidate()
                glow[id] = picture.alpha
                glow[dark] = shade
            }
            doOnDetach { fade.cancel() }
            fade.start()
        }
        val unit = resources.displayMetrics.density
        if (look == Look.OFF || look == Look.LOST || look == Look.USED) addView(ImageView(context).apply {
            setImageDrawable(Face(context, kind, look, id, here = false, night))
            scaleType = ImageView.ScaleType.FIT_XY
        }, LayoutParams((88 * unit).toInt(), (66 * unit).toInt(), Gravity.CENTER))
    }
    private companion object { const val PALE = .4f }
}
