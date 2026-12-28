package org.lumen

import android.content.Context
import android.graphics.*
import android.graphics.drawable.Drawable
import androidx.core.graphics.ColorUtils
import androidx.core.graphics.PathParser
import androidx.core.graphics.withSave
import kotlin.math.max
import kotlin.math.min

/**
 * The state of a computer shows in its little screen: its landscape, half of it while connecting, a person while somebody
 * uses it, nothing if it can't be opened.
 */
internal enum class Look { LIT, UNKNOWN, OFF, USED, WAITING, LOST }
internal enum class Kind { DESKTOP, LAPTOP, PHONE }

/** Lumen's own colours, all in this one place: light, dark. Here is this phone, there the computer it controls. */
internal enum class Tone(private val light: Int, private val dark: Int) {
    HERE(0x1b5fda, 0x6ba1ff), THERE(0x12b3a2, 0x2dd4bf), NOTICE(0xc97f12, 0xf5b84b), STOP(0xc22f3d, 0xff8088), QUIET(0x6b778c, 0x9ba8c3);
    fun of(night: Boolean) = (if (night) dark else light) or Color.BLACK
}

/** One of the 24 landscapes in client/faces.h, 320 by 200. */
private class Land(face: Int) {
    private val layers: List<Pair<Path, Int>>
    private val sun: Float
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
    fun draw(canvas: Canvas, area: RectF) = canvas.withSave {
        val scale = max(area.width() / 320, area.height() / 200)
        val half = area.width() / scale / 2
        translate(area.centerX() - max(half, min(sun, 320 - half)) * scale, area.centerY() - 100 * scale)
        scale(scale, scale)
        drawRect(0f, 0f, 320f, 200f, sky)
        for ((path, color) in layers) drawPath(path, paint.also { it.color = color })
    }
}

/** A device. The frame says whose it is: this one's ([here]) or another one's. [id]: the paired computer, which gives it its landscape. */
internal class Face(context: Context, private val kind: Kind, private val look: Look, id: String?, here: Boolean, night: Boolean) : Drawable() {
    companion object {
        private val lands = HashMap<Int, Land>()
        /** The same as lumen_face in client/src/lib.rs. The id is the digest of the computer's certificate. */
        fun of(id: String) = id.substring(0, 2).toInt(16) % 3 shl 3 or id.substring(2, 4).toInt(16) % 8
    }
    private val land = id?.let(::of)?.let { lands.getOrPut(it) { Land(it) } }
    private val unit = context.resources.displayMetrics.density
    private val color = when (look) {
        Look.OFF, Look.UNKNOWN -> Tone.QUIET
        Look.USED -> Tone.NOTICE
        Look.LOST -> Tone.STOP
        else -> if (here) Tone.HERE else Tone.THERE
    }.of(night)
    private val glass = when (kind) {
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
        if (look != Look.OFF && look != Look.LOST) withSave {
            clipPath(shape)
            if (look == Look.WAITING) clipRect(glass.left, glass.centerY(), glass.right, glass.bottom)
            if (look == Look.UNKNOWN) saveLayerAlpha(glass, 102)
            if (land != null) land.draw(this, glass) else drawRect(glass, Paint().apply { // Not paired yet.
                shader = LinearGradient(glass.left, glass.top, glass.right, glass.bottom, ColorUtils.blendARGB(this@Face.color, Color.WHITE, .25f), this@Face.color, Shader.TileMode.CLAMP)
            })
            if (look == Look.USED) {
                if (land != null) drawColor(0x9e0b1222.toInt())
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
        if (kind == Kind.LAPTOP) drawLine(3.5f, 31f, 44.5f, 31f, paint)
        if (kind == Kind.DESKTOP) drawLine(17f, 33f, 31f, 33f, paint)
    }
    override fun setAlpha(alpha: Int) {}
    override fun setColorFilter(filter: ColorFilter?) {}
    @Deprecated("Android still asks for it") override fun getOpacity() = PixelFormat.TRANSLUCENT
}
