package org.lumen

import android.app.Dialog
import android.content.Context
import android.content.res.Configuration
import android.graphics.*
import android.graphics.drawable.*
import android.text.InputType
import android.text.TextUtils
import android.text.style.ImageSpan
import android.view.*
import android.view.Gravity.*
import android.view.MotionEvent.*
import android.view.ViewGroup.LayoutParams.*
import android.view.inputmethod.EditorInfo
import android.widget.*
import androidx.core.graphics.drawable.toDrawable
import androidx.core.text.buildSpannedString
import androidx.core.text.inSpans
import androidx.core.view.isVisible
import androidx.core.widget.doAfterTextChanged
import java.nio.ByteBuffer
import java.text.Normalizer
import kotlin.math.max

private const val FG = 0xfff2f6fc.toInt()
private const val DIM = 0xffb0bccb.toInt()
private val BLUE = Tone.LINK.of(true)
private const val GREEN = 0xff56dbac.toInt()
private const val AMBER = 0xffffb84d.toInt()
private const val RED = 0xffffb0ab.toInt()
private const val PANEL = 0xff19212c.toInt()
private const val SOFT = 0xff283344.toInt()
private const val PRESSED = 0xff203f63.toInt()

private class Program(val id: Int, val name: String)
private class Window(val id: Int, val program: Program, val monitor: Int, private val flags: Int, val title: String) {
    val minimized get() = flags and 1 != 0
    val elsewhere get() = flags and 2 != 0
    val active get() = flags and 4 != 0
    val waits get() = flags and 8 != 0
    val mark get() = Mark(program.name, title.hashCode())
}
/** [place]: the monitor counted from the left, or one of these. */
private class Section(val place: Int, val windows: List<Window>)
private const val HERE = -1
private const val ELSEWHERE = 256

private val marks = Regex("\\p{M}+")
/** Without case, accents and full width, so "cancion" finds "Canción". */
internal fun plain(text: String) = Normalizer.normalize(text, Normalizer.Form.NFKD).replace(marks, "").lowercase()

/** Whether the rows on screen, [count] of [old] from [first] on, keep their places when [next] comes. */
internal fun stays(old: List<Long>, first: Int, count: Int, next: List<Long>): Boolean {
    val visible = old.drop(first).take(count)
    val at = next.indexOf(visible.firstOrNull() ?: return true)
    return at >= 0 && next.drop(at).take(count) == visible && (count < old.size || next.size == count)
}

/** A window the phone showed, to find it again after the connection broke. Of the title only a number stays. */
data class Mark(val program: String, val title: Int)

/**
 * "Open apps": the desktop's windows by where they are. A tap brings one to the screen the phone shows.
 * Titles are private. Only the open [Sheet] holds them, and nothing here may log, save or pass them on.
 */
class Apps(private val context: Context, private val offer: Int, private val stream: View, private val send: (Int, Int) -> Unit,
           private val say: (String, Drawable?, Drawable?) -> Unit) {
    private val unit = context.resources.displayMetrics.density
    private val Int.dp get() = (this * unit + .5f).toInt()
    private val icons = HashMap<Int, Bitmap?>() // By program, as long as the list is open. Null while on its way.
    private var wanted = false
    private var sheet: Sheet? = null
    var chosen: (Mark?) -> Unit = {}
    var filling: (Boolean) -> Unit = {}
    private var seeking: ((List<Window>) -> Window?)? = null // From the list on the way, without a sheet.
    private var quiet = false // The answer needs no sheet.
    private var silent = false // Nor a word if there's nothing.

    private fun ask(quiet: Boolean, silent: Boolean = false, seeking: ((List<Window>) -> Window?)? = null) {
        if (wanted && this.quiet) close() // Else the desktop would answer that one, and this one never.
        this.quiet = quiet; this.silent = silent; this.seeking = seeking
        wanted = true
        send(5, 0)
    }
    /** The sheet comes with the first list, so it has its size from the start. */
    fun open() = ask(quiet = false)
    fun bring(mark: Mark) = ask(quiet = true, silent = true) { all -> all.singleOrNull { it.mark == mark } }
    /** The window in front on the monitor in view, or the one used last there. The list is in that order. Without one, or on a locked desktop, the sheet says so. */
    fun front() { ask(quiet = true) { all -> all.filter { it.monitor == at && !it.minimized && !it.elsewhere }.run { find { it.active } ?: firstOrNull() } }; filling(true) }
    private var at = 0

    fun close() {
        if (wanted) send(0, 0)
        wanted = false
        filling(false)
        sheet?.dismiss()
        sheet = null
        icons.clear()
    }

    fun receive(kind: Int, bytes: ByteArray) {
        if (!wanted) return
        val data = ByteBuffer.wrap(bytes)
        fun byte() = data.get().toInt() and 255
        fun id() = data.getShort().toInt() and 65535
        fun text() = ByteArray(byte()).also { data.get(it) }.decodeToString()
        when (kind) {
            0 -> { close(); if (!silent) say("Open apps isn’t available right now", null, null) }
            1 -> {
                val now = byte() and 1 != 0
                val screens = if (now) 0 else byte()
                at = if (now) 0 else byte()
                val programs = List(if (now) 0 else id()) { Program(id(), text()) }.associateBy { it.id }
                val all = buildList { while (data.hasRemaining()) add(Window(id(), programs.getValue(id()), byte(), byte(), text())) }
                if (quiet) {
                    val one = (seeking ?: return)(all)
                    seeking = null
                    if (one != null) { chosen(one.mark); return send(1, one.id) }
                    if (silent) return close()
                    quiet = false
                    filling(false)
                }
                (sheet ?: Sheet().also { sheet = it }).apply {
                    val before = locked
                    locked = now
                    monitors = screens
                    seen = at
                    windows = all
                    if (isShowing && locked == before) refresh() else { home(); show() }
                }
            }
            2 -> sheet?.start(buildList { while (data.hasRemaining()) add(Program(id(), text())) })
            3 -> { val id = id(); if (id in icons && icons[id] == null) sheet?.icon(id, BitmapFactory.decodeByteArray(bytes, 2, bytes.size - 2)) }
            4 -> if (!quiet) sheet?.result(byte(), id(), byte()) else {
                byte(); id()
                val code = byte()
                close()
                if (code >= 2 && !silent) say(if (code == 2) "Already closed" else "Couldn’t move", null, null)
            }
        }
    }

    private fun tile(color: Int, radius: Int) = GradientDrawable().apply { setColor(color); cornerRadius = radius * unit }
    private fun press(radius: Int) = StateListDrawable().apply {
        for (state in listOf(android.R.attr.state_pressed, android.R.attr.state_activated)) addState(intArrayOf(state), tile(PRESSED, radius))
    }
    private fun label(sp: Float, color: Int, weight: Int = 400, lines: Int = 1) = TextView(context).apply {
        textSize = sp; setTextColor(color); typeface = Typeface.create(Typeface.DEFAULT, weight, false)
        maxLines = lines; ellipsize = TextUtils.TruncateAt.END
    }
    private fun View.speak(on: Boolean) { accessibilityLiveRegion = if (on) View.ACCESSIBILITY_LIVE_REGION_POLITE else View.ACCESSIBILITY_LIVE_REGION_NONE }
    private fun TextView.before(drawable: Drawable?, gap: Int) {
        compoundDrawablePadding = gap.dp; setCompoundDrawablesWithIntrinsicBounds(drawable, null, null, null)
    }
    private fun draw(w: Int, h: Int, content: Canvas.(Paint) -> Unit) = Bitmap.createBitmap(w.dp, h.dp, Bitmap.Config.ARGB_8888).also {
        Canvas(it).apply { scale(unit, unit) }.content(Paint(Paint.ANTI_ALIAS_FLAG))
    }
    private fun box(vararg views: View, vertical: Boolean = false) = LinearLayout(context).apply {
        orientation = if (vertical) LinearLayout.VERTICAL else LinearLayout.HORIZONTAL; gravity = CENTER_VERTICAL
        for (v in views) addView(v)
    }
    private fun <T : View> T.sized(w: Int, h: Int, weight: Float = 0f) = apply { layoutParams = LinearLayout.LayoutParams(w, h, weight) }

    private inner class Sheet : Dialog(context, android.R.style.Theme_Material_NoActionBar) {
        var locked = false
        var monitors = 0
        var seen = 0
        var windows = emptyList<Window>()
        private var programs: List<Program>? = null // What can be started, while that is on screen.
        private var query: String? = null
        private var tapped: Pair<Int, Int>? = null // The request and its id.
        private var problem: String? = null // Why it was refused. Null while waiting.
        private var items = emptyList<Any>()
        private var held = false
        private var asked = false // For the programs that can be started.
        private val land get() = context.resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE
        private val columns = (5.3f / context.resources.configuration.fontScale).toInt().coerceIn(2, 4)

        private val open = View.AccessibilityDelegate()
        private val rows = object : BaseAdapter() {
            override fun getCount() = items.size
            override fun getItem(i: Int) = items[i]
            override fun getItemId(i: Int) = key(items[i])
            override fun hasStableIds() = true
            override fun getViewTypeCount() = 3
            override fun getItemViewType(i: Int) = when (items[i]) { is Section -> 0; is Window -> 1; else -> 2 }
            override fun isEnabled(i: Int) = false // The rows take their own taps.
            override fun getView(i: Int, old: View?, parent: ViewGroup): View = when (val item = items[i]) {
                is Section -> (old as TextView? ?: label(13.5f, BLUE, 650)).apply { title(item, i == 0) }
                is Window -> (old as Row? ?: Row()).apply { bind(item) }
                else -> (old as Line? ?: Line()).apply { bind(item as List<*>) }
            }.apply { accessibilityDelegate = open } // The list's own one tells screen readers that they can't be tapped.
        }

        private fun button(name: String, path: String, action: () -> Unit) = ImageView(context).sized(48.dp, 48.dp).apply {
            contentDescription = name; scaleType = ImageView.ScaleType.CENTER; background = press(24)
            setImageDrawable(icon(context, path, FG, 23)); setOnClickListener { action() }
        }
        private val glass = "M17.7 10.5a7.2 7.2 0 1 1-14.4 0a7.2 7.2 0 1 1 14.4 0M16 16l5 5"
        private val cross = "M5.5 5.5l13 13M18.5 5.5l-13 13"
        private val arrow = button("Back", "M21 12H4M12 20L4 12L12 4") { back() }
        private val title = label(23f, FG, 670).sized(0, WRAP_CONTENT, 1f).apply { isAccessibilityHeading = true; setPadding(4.dp, 0, 0, 0) }
        private val search = button("Search", glass) { asked = false; query = ""; mode() }
        private val leave = button("Close", cross, ::close)
        private val field = EditText(context).sized(0, 48.dp, 1f).apply {
            contentDescription = "Search"; background = null; textSize = 16f; setTextColor(FG); setPadding(14.dp, 0, 0, 0)
            isSingleLine = true; isSaveEnabled = false; importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            imeOptions = EditorInfo.IME_ACTION_DONE or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or EditorInfo.IME_FLAG_NO_FULLSCREEN
            setTextCursorDrawable(tile(BLUE, 1).apply { setSize(2.dp, 20.dp) })
            before(icon(context, glass, DIM, 20), 10)
            doAfterTextChanged { if (query != null) { query = it.toString(); refresh(true); list.setSelection(0) } }
        }
        private val find = box(field, button("Clear", cross) { if (field.length() > 0) field.text = null else back() })
            .sized(0, WRAP_CONTENT, 1f).apply { background = tile(SOFT, 16) }
        private val head = box(arrow, title, find, search, leave)
        private val list = ListView(context).sized(MATCH_PARENT, 0, 1f).apply {
            itemsCanFocus = true; divider = null; clipToPadding = false; scrollBarStyle = View.SCROLLBARS_OUTSIDE_OVERLAY; setPadding(10.dp, 0, 10.dp, 6.dp)
            adapter = rows
            setOnScrollListener(object : AbsListView.OnScrollListener {
                override fun onScrollStateChanged(view: AbsListView, state: Int) { if (held && state != AbsListView.OnScrollListener.SCROLL_STATE_IDLE) view.post { refresh(true) } } // Not in the middle of a scroll step.
                override fun onScroll(view: AbsListView, first: Int, visible: Int, total: Int) {}
            })
        }
        private val nothing = label(16f, DIM).sized(MATCH_PARENT, 0, 1f).apply { gravity = CENTER; minHeight = 104.dp }
        private val start = box(label(15.5f, BLUE, 620).apply { text = "Start an app"; before(icon(context, "M4 12H20M12 4V20", BLUE, 21), 7) })
            .sized(MATCH_PARENT, WRAP_CONTENT).apply {
                gravity = CENTER; minimumHeight = 48.dp; background = LayerDrawable(arrayOf(tile(SOFT, 15), press(15)))
                (layoutParams as LinearLayout.LayoutParams).setMargins(18.dp, 9.dp, 18.dp, 14.dp)
                setOnClickListener { if (!asked) { asked = true; send(4, 0) } }
            }
        /** Pull it down to close it, by its head or by a list that is at its top. */
        private val body = object : LinearLayout(context) {
            private var from = 0f
            private val slop = ViewConfiguration.get(context).scaledTouchSlop
            override fun onInterceptTouchEvent(e: MotionEvent): Boolean {
                if (e.actionMasked == ACTION_DOWN) from = e.rawY
                return !land && e.actionMasked == ACTION_MOVE && e.rawY - from > slop && !list.canScrollVertically(-1)
            }
            override fun onTouchEvent(e: MotionEvent): Boolean {
                val pulled = if (land) 0f else max(0f, e.rawY - from - slop)
                val far = pulled > 96.dp || pulled > (e.eventTime - e.downTime) * unit / 2 // Or quickly.
                if (e.actionMasked == ACTION_MOVE) translationY = pulled
                else if (e.actionMasked == ACTION_UP && far) close()
                else if (e.actionMasked != ACTION_DOWN) animate().translationY(0f)
                return true
            }
        }.apply {
            orientation = LinearLayout.VERTICAL
            addView(View(context).sized(MATCH_PARENT, 13.dp).apply {
                background = LayerDrawable(arrayOf(tile(0x6bb0bccb, 2))).apply { setLayerSize(0, 38.dp, 4.dp); setLayerGravity(0, BOTTOM or CENTER_HORIZONTAL) }
            })
            for (v in listOf(head, list, nothing, start)) addView(v)
        }

        init {
            setOnCancelListener { close() } // Esc on a keyboard.
            list.emptyView = nothing
            setContentView(FrameLayout(context).apply {
                addView(body); local()
                importantForContentCapture = View.IMPORTANT_FOR_CONTENT_CAPTURE_NO_EXCLUDE_DESCENDANTS
                setOnClickListener { close() }
                isFocusable = false; importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                setOnApplyWindowInsetsListener { _, insets -> place(insets); WindowInsets.CONSUMED }
            })
            window!!.apply {
                setBackgroundDrawableResource(android.R.color.transparent)
                setDecorFitsSystemWindows(false)
                setWindowAnimations(android.R.style.Animation_InputMethod)
                addFlags(WindowManager.LayoutParams.FLAG_DIM_BEHIND)
                setDimAmount(.31f)
            }
        }
        private val turned = View.OnLayoutChangeListener { _, left, _, right, _, was, _, end, _ -> if (right - left != end - was) body.requestApplyInsets() }
        override fun onStart() {
            super.onStart()
            onBackInvokedDispatcher.registerOnBackInvokedCallback(0) { back() }
            stream.addOnLayoutChangeListener(turned)
        }
        override fun onStop() { stream.removeOnLayoutChangeListener(turned); query = null; field.text = null; super.onStop() }

        private fun place(insets: WindowInsets) {
            val safe = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
            val keys = insets.getInsets(WindowInsets.Type.ime()).bottom
            window!!.insetsController!!.apply {
                systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
                hide(if (land) WindowInsets.Type.systemBars() else WindowInsets.Type.statusBars())
            }
            body.layoutParams = if (land) FrameLayout.LayoutParams(412.dp, MATCH_PARENT, RIGHT).apply { rightMargin = safe.right }
                else FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT, BOTTOM).apply { topMargin = max(safe.top, 32.dp) + 8.dp }
            body.setPadding(0, 0, 0, max(safe.bottom, keys))
            body.background = tile(PANEL, 0).apply { cornerRadii = FloatArray(8) { if (if (land) it !in 2..5 else it < 4) 27 * unit else 0f } }
            body.getChildAt(0).isVisible = !land
            head.setPadding(if (arrow.isVisible) 6.dp else 17.dp, if (land) 6.dp else 1.dp, if (find.isVisible) 18.dp else 10.dp, 0)
            start.isVisible = keys == 0 && programs == null && !locked && offer and 2 != 0
        }

        private fun back() {
            if (query != null) query = null else if (programs != null) programs = null else return close()
            mode()
        }
        fun home() { query = null; programs = null; asked = false; mode() }
        fun start(all: List<Program>) { if (asked) { asked = false; programs = all; mode() } }

        /** After a step inside the sheet. */
        private fun mode() {
            val looking = query != null
            tapped = null; problem = null
            arrow.isVisible = looking || programs != null
            find.isVisible = looking
            for (v in listOf(title, search, leave)) v.isVisible = !looking
            title.text = if (programs == null) "Open apps" else "Start an app"
            body.minimumHeight = if (looking) 9999.dp else 0 // The field stays where it is, whatever is found.
            refresh(true)
            list.setSelection(0)
            if (looking) { field.requestFocus(); field.windowInsetsController?.show(WindowInsets.Type.ime()) }
            else { field.text = null; field.windowInsetsController?.hide(WindowInsets.Type.ime()) }
            body.requestApplyInsets()
        }

        private fun key(item: Any) = when (item) {
            is Section -> -2L - item.place
            is Window -> item.id.toLong()
            else -> 65536L + ((item as List<*>).first() as Program).id
        }

        /** What is on screen never moves by itself. A change that would move it, or any during a search, waits until the user moves the list. */
        fun refresh(moving: Boolean = false) {
            val words = plain(query ?: "").split(' ')
            fun found(text: String) = plain(text).let { t -> words.all { it in t } }
            val next: List<Any> = programs?.filter { found(it.name) }?.chunked(columns) ?: windows.filter { found(it.title + " " + it.program.name) }
                .groupBy { if (it.elsewhere) ELSEWHERE else if (it.monitor == seen) HERE else it.monitor }.toSortedMap()
                .flatMap { (place, group) -> listOf(Section(place, group)) + group }
            val before = items.map(::key); val after = next.map(::key)
            held = !moving && !locked && (query != null || !stays(before, list.firstVisiblePosition, list.childCount, after))
            if (held) return
            items = next
            search.isVisible = query == null && !locked
            nothing.text = if (locked) "The desktop is locked" else if (query != null) "No matches" else "No open apps"
            rows.notifyDataSetChanged()
            // The list keeps a position, not a row. Follow the row a keyboard has chosen, or the first one on screen that is still there.
            for (i in (0 until list.childCount).sortedByDescending { list.getChildAt(it).hasFocus() }) {
                val at = after.indexOf(before.getOrNull(list.firstVisiblePosition + i) ?: break)
                if (at >= 0) return list.setSelectionFromTop(at, list.getChildAt(i).top - list.paddingTop)
            }
        }

        private fun tap(request: Int, id: Int) {
            if (tapped != null && problem == null) return
            tapped = request to id; problem = null; asked = false
            rows.notifyDataSetChanged()
            send(request, id)
        }
        fun result(request: Int, id: Int, code: Int) {
            if (tapped != request to id) return
            val program = if (request == 1) windows.find { it.id == id }?.program else programs?.find { it.id == id }
            if (code < 2) {
                chosen(if (request == 1) windows.find { it.id == id }?.mark else null)
                val picture = program?.let { icons[it.id] ?: letter(it) }
                close()
                if (code == 0 && picture != null) say("${program.name} ${if (request == 1) "moved here" else "started"}",
                    Bitmap.createScaledBitmap(picture, 25.dp, 25.dp, true).toDrawable(context.resources),
                    icon(context, "M3 13L9 19L21 5.5", GREEN, 18))
            } else {
                problem = if (request == 2) "Couldn’t start" else if (code == 2) "Already closed" else "Couldn’t move"
                rows.notifyDataSetChanged()
            }
        }

        private fun letter(p: Program) = draw(45, 45) { paint ->
            paint.color = SOFT; drawRoundRect(0f, 0f, 45f, 45f, 11f, 11f, paint)
            paint.color = FG; paint.textSize = 23f; paint.textAlign = Paint.Align.CENTER; paint.typeface = Typeface.DEFAULT_BOLD
            drawText(p.name.take(1).uppercase(), 22.5f, 31f, paint)
        }
        private fun picture(size: Int) = ImageView(context).sized(size.dp, size.dp)
        private fun ImageView.show(p: Program) {
            if (p.id !in icons) {
                if (icons.size >= 700) icons.clear() // More than the desktop can offer at once.
                icons[p.id] = if (offer and 4 == 0) letter(p) else null.also { send(3, p.id) }
            }
            setImageBitmap(icons[p.id])
        }
        /** A program without an icon gets its first letter. */
        fun icon(id: Int, picture: Bitmap?) {
            val program = windows.map { it.program }.plus(programs.orEmpty()).find { it.id == id }
            icons[id] = picture ?: letter(program ?: return)
            rows.notifyDataSetChanged()
        }

        private fun TextView.title(section: Section, first: Boolean) {
            val color = if (section.place == HERE) GREEN else BLUE
            val name = when (section.place) { HERE -> "Here"; ELSEWHERE -> "Other desktop"; 0 -> "Left monitor"; monitors - 1 -> "Right monitor"; else -> "Center monitor" }
            val waits = section.windows.any { it.waits }
            text = buildSpannedString {
                append(name)
                if (waits) { append("  "); inSpans(ImageSpan(tile(AMBER, 4).apply { setBounds(0, 0, 8.dp, 8.dp) }, ImageSpan.ALIGN_CENTER)) { append(" ") } }
            }
            contentDescription = if (waits) "$name, wants attention" else name
            isAccessibilityHeading = true
            setTextColor(color)
            gravity = CENTER_VERTICAL; minHeight = 38.dp; setPadding(11.dp, 6.dp, 11.dp, 0) // The same for the first one, or rows would move when one comes above it.
            background = if (first) null else LayerDrawable(arrayOf(ColorDrawable(0x21e4efff))).apply {
                setLayerHeight(0, max(1, 1.dp / 2)); setLayerGravity(0, TOP or FILL_HORIZONTAL); setLayerInset(0, 11.dp, 4.dp, 11.dp, 0)
            }
            // The monitors from left to right, filled where these windows are.
            before(draw(14 * max(1, monitors), 14) { paint ->
                for (i in 0 until monitors) {
                    val on = section.windows.any { it.monitor == i }
                    paint.color = color; paint.alpha = if (on) 255 else 112; paint.strokeWidth = 1.35f
                    paint.style = if (on) Paint.Style.FILL_AND_STROKE else Paint.Style.STROKE
                    drawRoundRect(i * 14 + .7f, 2.7f, i * 14 + 11.3f, 10.3f, 1.6f, 1.6f, paint)
                    if (on) drawLine(i * 14 + 2.2f, 13f, i * 14 + 9.8f, 13f, paint)
                }
            }.toDrawable(resources), 9)
        }

        private inner class Row : LinearLayout(context) {
            private val icon = picture(33)
            private val title = label(16f, FG, 550)
            private val program = label(13f, DIM)
            private val state = label(12.5f, DIM, 500)
            init {
                gravity = CENTER_VERTICAL; minimumHeight = 52.dp; setPadding(12.dp, 7.dp, 12.dp, 7.dp); background = press(14)
                addView(icon)
                addView(box(title, program, vertical = true).sized(0, WRAP_CONTENT, 1f).apply { setPadding(13.dp, 0, 13.dp, 0) })
                addView(state)
            }
            fun bind(w: Window) {
                val no = if (tapped == 1 to w.id) problem else null
                icon.show(w.program)
                icon.contentDescription = if (w.waits) "Wants attention" else null
                icon.foreground = if (!w.waits) null else LayerDrawable(arrayOf(tile(PANEL, 6), tile(AMBER, 4))).apply {
                    for (i in 0..1) { setLayerSize(i, (12 - 4 * i).dp, (12 - 4 * i).dp); setLayerGravity(i, TOP or RIGHT) }
                    setLayerInset(1, 0, 2.dp, 2.dp, 0)
                }
                title.text = w.title.ifBlank { w.program.name }
                title.maxLines = if (query == null) 1 else 4
                program.text = w.program.name
                program.isVisible = w.title.isNotBlank() && (query.isNullOrBlank() || plain(query!!.trim()) !in plain(w.program.name))
                state.text = no ?: if (w.minimized) "Minimized" else ""
                state.setTextColor(if (no != null) RED else DIM)
                state.speak(no != null)
                state.before(if (no != null || !w.minimized) null else icon(context, "M12 3V14M7 9L12 14L17 9M4 19H20", DIM, 16), 4)
                isActivated = tapped == 1 to w.id && problem == null
                setOnClickListener { tap(1, w.id) }
            }
        }

        private inner class Line : LinearLayout(context) {
            private val cells = List(columns) {
                box(picture(45), label(13.5f, FG, 530, 2).sized(MATCH_PARENT, WRAP_CONTENT).apply { gravity = CENTER_HORIZONTAL; setPadding(0, 6.dp, 0, 0) }, vertical = true)
                    .sized(0, MATCH_PARENT, 1f).also { addView(it) }
                    .apply { gravity = CENTER_HORIZONTAL; minimumHeight = 93.dp; setPadding(4.dp, 11.dp, 4.dp, 8.dp); background = press(17) }
            }
            fun bind(programs: List<*>) = cells.forEachIndexed { i, cell ->
                val p = programs.getOrNull(i) as Program?
                cell.visibility = if (p == null) INVISIBLE else VISIBLE
                if (p != null) {
                    val no = if (tapped == 2 to p.id) problem else null
                    (cell.getChildAt(0) as ImageView).show(p)
                    (cell.getChildAt(1) as TextView).apply { text = no ?: p.name; setTextColor(if (no != null) RED else FG); speak(no != null) }
                    cell.isActivated = tapped == 2 to p.id && problem == null
                    cell.setOnClickListener { tap(2, p.id) }
                }
            }
        }
    }
}
