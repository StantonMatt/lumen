package org.lumen

import android.content.Context
import android.graphics.*
import android.view.View
import androidx.core.graphics.*
import kotlin.math.*

private const val INK = 0xeef4ff
private const val TILE = 0x1b3857
private const val HOT = 0x8fbdff
private const val DIM = 0x4f7bad
private const val CARD = 0x28527e
private val still = floatArrayOf(.46f,.36f,.4f,.78f,.78f,.45f,.46f,.46f,.52f)

internal class Gesture(context: Context, val index: Int) : View(context) {
    var phase = still[index]
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply { strokeCap = Paint.Cap.ROUND; strokeJoin = Paint.Join.ROUND }
    private val path = Path()
    private val ground = LinearGradient(0f,0f,56f,80f,0xff1f4064.toInt(),0xff183350.toInt(),Shader.TileMode.CLAMP)
    private val skin = LinearGradient(0f,14f,0f,74f,intArrayOf(INK or Color.BLACK,0xffdfe9fa.toInt(),0xff7f9cc6.toInt()),
        floatArrayOf(0f,.35f,1f),Shader.TileMode.CLAMP)
    private fun ink(color: Int, w: Float = 0f, opacity: Float = 1f, fill: Shader? = null) = paint.apply {
        this.color = color or Color.BLACK
        style = if (w == 0f) Paint.Style.FILL else Paint.Style.STROKE
        strokeWidth = w; alpha = (255 * opacity).roundToInt(); shader = fill
    }
    private fun poly(points: FloatArray) = path.apply {
        rewind(); moveTo(points[0],points[1])
        for (i in 2 until points.size step 2) lineTo(points[i],points[i+1])
    }
    private fun Canvas.box(x: Float,y: Float,w: Float,h: Float,r: Float,color: Int,stroke: Float = 0f,a: Float = 1f) =
        drawRoundRect(x,y,x+w,y+h,r,r,ink(color,stroke,a))
    private inline fun Canvas.crop(x: Float,y: Float,w: Float,h: Float,r: Float,draw: Canvas.() -> Unit) = withSave {
        path.rewind(); path.addRoundRect(x,y,x+w,y+h,r,r,Path.Direction.CW); clipPath(path); draw()
    }
    private fun Canvas.cursor(x: Float,y: Float,s: Float = 1.1f) = withSave {
        translate(x,y); scale(s,s)
        poly(floatArrayOf(0f,0f,0f,15.5f,3.8f,12f,6.4f,17.8f,9f,16.6f,6.5f,11f,11.4f,10.6f)).close()
        drawPath(path,ink(TILE,4f)); drawPath(path,ink(INK))
    }
    private fun Canvas.picture(x: Float,y: Float,w: Float,h: Float) = crop(x,y,w,h,5f) {
        translate(x,y); drawColor(0xff28527e.toInt()); drawCircle(w*.27f,h*.32f,h*.13f,ink(HOT))
        drawPath(poly(floatArrayOf(0f,h,w*.36f,h*.52f,w*.52f,h*.74f,w*.72f,h*.36f,w,h*.8f,w,h)),ink(DIM))
    }
    private fun Canvas.hand(x: Float,y: Float,kind: Int = 1,down: Float = 1f,k: Float = 1f,
                            dx: Float = 0f,dy: Float = 0f,trail: Float = down,taps: FloatArray? = null,hold: Float = 0f) {
        val angle = when (kind) { 1 -> -.34f; 2 -> -.3f; else -> .1f }
        val o = if (kind == 3) 11f else 0f
        val index = if (kind == 3) floatArrayOf(2+8*k,5-7*k,8.5f+3.5f*k,19f,12.5f,36f) else floatArrayOf(0f,5f,0f,36f)
        val mid = if (kind == 2) floatArrayOf(11.3f,2.5f,11.2f,36f) else floatArrayOf(11+o,25.5f,11+o,38f)
        val thumb = if (kind == 3) floatArrayOf(10f,62f,-3-6*k,38+2*k,-7-14*k,13+11*k) else floatArrayOf(3f,63f,-9.5f,52f,-12.5f,41f)
        val tips = when (kind) { 1 -> listOf(index); 2 -> listOf(index,mid); else -> listOf(index,floatArrayOf(thumb[4],thumb[5],thumb[2],thumb[3])) }
        val c = cos(angle)*.9f; val s = sin(angle)*.9f
        val points = tips.map { (a,b) -> PointF(x+a*c-b*s,y+a*s+b*c) }
        if (hypot(dx,dy) >= 2f) for ((u,v) in points) {
            val gradient = LinearGradient(u-dx,v-dy,u,v,HOT,HOT or Color.BLACK,Shader.TileMode.CLAMP)
            drawLine(u-dx,v-dy,u,v,ink(HOT,9.5f,.85f*trail,gradient))
        }
        for ((u,v) in points) {
            drawCircle(u,v,10f,ink(HOT,0f,.42f*down))
            taps?.forEach { start ->
                val f = (phase-start)/.16f
                if (f>0 && f<1) drawCircle(u,v,7+12*f,ink(HOT,2.4f,1-f))
            }
            if (hold>0 && phase<.42f) drawArc(u-13,v-13,u+13,v+13,-90f,360*hold,false,ink(HOT,2.8f))
        }
        translate(x+3*(1-down),y+6*(1-down)); rotate(angle*180/PI.toFloat()); scale(.9f,.9f)
        val fingers = listOf(floatArrayOf(31+o,31f,30.4f+o,40f),floatArrayOf(21.4f+o,27f,21.2f+o,40f),mid,thumb,index)
        val widths = floatArrayOf(9f,10.4f,10.6f,10.4f,10.8f)
        for (edge in listOf(2.5f,0f)) {
            val fill = if (edge==0f) skin else null
            fingers.forEachIndexed { i, finger -> drawPath(poly(finger),ink(TILE,widths[i]+2*edge,1f,fill)) }
            drawRoundRect(-5.4f-edge+o,33-edge,35.4f+edge+o,97-edge,13f,13f,ink(TILE,fill=fill))
        }
        drawLines(floatArrayOf(5.8f+o,34f,5.8f+o,43f,16.4f+o,30f,16.4f+o,42f,26.3f+o,33f,26.3f+o,42f),ink(0x8ea9d0,1.3f))
        for (a in floatArrayOf(11f,21.3f,30.6f)) {
            if (kind==2 && a==11f) continue
            val r = if (a==30.6f) 4f else 5f
            drawArc(a+o-r,40.5f-r,a+o+r,40.5f+r,14.324f,151.352f,false,paint)
        }
        for ((a,b,u,v) in tips) {
            val d = hypot(u-a,v-b); val tx = (u-a)/d; val ty = (v-b)/d
            drawLine(a-tx*.7f,b-ty*.7f,a+tx*2.4f,b+ty*2.4f,ink(0xbccfec,5.6f))
        }
    }
    override fun onMeasure(w: Int,h: Int) = setMeasuredDimension(MeasureSpec.getSize(w), (MeasureSpec.getSize(w)*80f/112).roundToInt())
    override fun onDraw(canvas: Canvas) = with(canvas) {
        val t = phase
        fun at(a: Float,b: Float): Float {
            val x = ((t-a)/(b-a)).coerceIn(0f,1f)
            return x*x*(3-2*x)
        }
        val rest = 1-if (t<.5f) at(.44f,.5f) else at(.87f,.96f)
        val tap = at(.22f,.3f)*(1-at(.4f,.48f))
        val zoom = at(.14f,.44f)-at(.56f,.84f)
        val scale = width/112f
        translate(0f,(height-80*scale)/2); scale(scale,scale)
        drawRect(-1f,-1f,113f,81f,ink(TILE,fill=ground))
        withSave {
            when (index) {
                0 -> {
                    val k = at(.12f,.44f)-at(.56f,.88f); val motion = if (t<.5f) k else k-1
                    paint.pathEffect = DashPathEffect(floatArrayOf(.1f,5f),0f)
                    drawLine(19f,28f,19+30*k,28-8*k,ink(DIM,2.4f)); paint.pathEffect = null
                    cursor(16+30*k,17-8*k); hand(42+30*k,35-8*k,dx=30*motion,dy=-8*motion,trail=rest)
                }
                1 -> {
                    val on = at(.3f,.34f)*(1-at(.66f,.78f))>.5f
                    box(10f,12f,46f,20f,10f,if (on) HOT else CARD); box(20f,20.5f,18f,3f,1.5f,if (on) TILE else DIM)
                    cursor(39f,20f); hand(60f,34f,down=tap,taps=floatArrayOf(.3f,.36f))
                }
                2 -> {
                    val k = at(.32f,.42f)*(1-at(.82f,.92f))
                    if (k>0) withSave {
                        translate(20f,16f); scale(.8f+.2f*k,.8f+.2f*k)
                        box(0f,0f,38f,41f,5f,CARD,a=k); box(0f,0f,38f,41f,5f,DIM,1.4f,k)
                        box(4f,4f,30f,8.5f,2.5f,HOT,a=k)
                        floatArrayOf(20f,14f,18f).forEachIndexed { i,w -> box(8f,18+i*7.5f,w,2.8f,1.4f,DIM,a=k) }
                    }
                    cursor(11f,8f); hand(63f,33f,2,tap,taps=floatArrayOf(.3f))
                }
                3 -> {
                    val k = at(.38f,.76f); val sel = 50*k
                    val down = max(at(.08f,.12f)*(1-at(.16f,.2f)),at(.25f,.29f)*(1-at(.84f,.9f)))
                    if (sel>0) box(18f,17f,sel,13f,2.5f,0x4d8fe6)
                    floatArrayOf(64f,82f,30f).forEachIndexed { i,w -> box(10f,10f+i*12,w,3.4f,1.7f,DIM) }
                    if (sel>0) box(18f,22f,sel,3.4f,1.7f,INK)
                    drawLine(18+sel,15f,18+sel,32f,ink(INK,2.2f))
                    hand(36+34*k,36f,down=down,dx=34*k,taps=floatArrayOf(.11f,.28f))
                }
                4 -> {
                    val d = 30*at(.4f,.76f); val up = at(.34f,.4f)*(1-at(.84f,.9f))
                    val edge = if (up>.5f) HOT else DIM
                    if (up>0) box(10.5f,8.5f,38f,28f,6f,0x335a86,1.6f)
                    withSave {
                        translate(d,-2*up)
                        if (up>0) box(11f,11f,40f,30f,7f,0x06101e,a=.35f)
                        box(10f,8f,40f,29f,6f,CARD); box(10f,8f,40f,29f,6f,edge,1.8f)
                        crop(10f,8f,40f,29f,6f) { drawRect(10f,8f,50f,16f,ink(edge)) }
                        cursor(25f,14f,1f)
                    }
                    hand(42+d,40f,down=at(.06f,.12f)*(1-at(.84f,.9f)),dx=d,hold=((t-.12f)/.24f).coerceIn(0f,1f))
                }
                5 -> {
                    val k = at(.14f,.44f)-at(.54f,.84f); val d = -22*k
                    crop(10f,7f,42f,66f,6f) {
                        drawColor(0xff23486f.toInt())
                        intArrayOf(26,17,28,21,25,14,28,19,25,21,28).forEachIndexed { i,w ->
                            box(16f,14+i*9+d*1.3f,w.toFloat(),3.6f,1.8f,if (i==3) HOT else DIM)
                        }
                    }
                    box(47f,12+22*k,2.6f,18f,1.3f,HOT)
                    hand(62f,44+d,2,at(.05f,.11f)*(1-at(.88f,.94f)),dy=if (t<.5f) d else 22+d,trail=rest)
                }
                6 -> {
                    val w = 30+34*zoom; val h = w*.62f
                    picture(42-w/2,29-h/2,w,h); hand(64f,30f,3,k=zoom)
                }
                7 -> {
                    val d = -10+24*zoom
                    crop(10f,8f,62f,40f,6f) { picture(-9+d,2f,92f,52f) }
                    box(10f,8f,62f,40f,6f,HOT,1.8f)
                    hand(56+d,32f,3,k=.72f,dx=if (t<.5f) d+10 else d-14,trail=rest)
                }
                8 -> {
                    val k = at(.34f,.52f)
                    box(8f,8f,88f,52f,8f,0x23486f); box(8f,8f,88f,52f,8f,DIM,1.8f)
                    box(61f,12.5f,17f,9f,4.5f,if (k>0) HOT else CARD)
                    crop(9f,9f,86f,50f,7f) {
                        translate(0f,20*(1-k)); box(13f,41f,50f,14f,5f,HOT)
                        repeat(4) { drawCircle(20.5f+it*11.7f,48f,2.6f,ink(TILE)) }
                    }
                    hand(70f,19f,down=tap,taps=floatArrayOf(.3f))
                }
            }
        }
        if (index==3 || index==4 || index==8) drawRect(-1f,-1f,113f,81f,ink(TILE,0f,1-at(0f,.05f)+at(.92f,.98f),ground))
    }
}
