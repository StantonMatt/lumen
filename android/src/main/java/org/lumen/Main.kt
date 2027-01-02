package org.lumen

import android.Manifest
import android.animation.ValueAnimator
import android.annotation.SuppressLint
import android.app.Activity
import android.app.Dialog
import android.app.NotificationManager
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager.PERMISSION_GRANTED
import android.content.res.ColorStateList
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.Insets
import android.graphics.Rect
import android.graphics.RectF
import android.graphics.Typeface
import android.graphics.drawable.Drawable
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.RippleDrawable
import android.media.MediaFormat
import android.media.MediaFormat.MIMETYPE_VIDEO_HEVC
import android.net.ConnectivityManager
import android.net.Network
import android.os.*
import android.provider.Settings
import android.text.InputFilter
import android.text.InputType
import android.text.TextUtils
import android.util.Size
import android.view.*
import android.view.Gravity.*
import android.view.ViewGroup.LayoutParams.*
import android.view.animation.PathInterpolator
import android.view.inspector.WindowInspector
import android.view.inputmethod.EditorInfo
import android.widget.*
import androidx.core.graphics.drawable.toDrawable
import androidx.core.net.toUri
import androidx.core.text.bold
import androidx.core.text.buildSpannedString
import androidx.core.text.color
import androidx.core.view.ViewCompat
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat.AccessibilityActionCompat.ACTION_CLICK
import androidx.core.view.doOnAttach
import androidx.core.view.doOnDetach
import androidx.core.view.doOnLayout
import androidx.core.view.doOnPreDraw
import androidx.core.widget.doAfterTextChanged
import java.nio.ByteBuffer
import java.util.HexFormat
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.ForkJoinPool
import java.util.concurrent.TimeUnit

internal class Comparison(private val now: () -> Long = SystemClock::elapsedRealtime) {
    private val deadline = now() + 120_000
    private var decided = false
    @Volatile private var matched = false
    val remaining get() = (deadline - now()).coerceAtLeast(0)
    val valid get() = matched && remaining > 0

    // The computer's words about whether it asks: how many have come, and how many the page has shown.
    private var heard = 0
    private var shown = 0
    private var open = true

    @Synchronized fun decide(accept: Boolean) {
        if (accept && !open) return
        matched = accept && !decided && remaining > 0
        decided = true
    }
    /** On the network's thread, whatever it said. Whatever was confirmed has to be compared again, and that only the page can allow. */
    @Synchronized fun heard() {
        heard++
        open = false
        if (matched) { matched = false; decided = false }
    }
    /** The page shows it now. If more has come meanwhile, it stays closed. */
    @Synchronized fun shown(asks: Boolean) { shown++; open = asks && shown == heard }
}

/** Acts on a tap at once. Android leaves the click to a message, and that waits for the redraw that the ripple always has pending. */
internal class Box(context: Context) : LinearLayout(context) {
    private var lifted = false
    @SuppressLint("ClickableViewAccessibility") // It is View that decides what is a click, as always.
    override fun onTouchEvent(event: MotionEvent): Boolean {
        lifted = event.actionMasked == MotionEvent.ACTION_UP
        try { return super.onTouchEvent(event) } finally { lifted = false }
    }
    /** For a message that isn't taken, View does the same thing right away. */
    override fun post(action: Runnable) = !lifted && super.post(action)
}

/** A sheet takes only what begins half a second after it could be seen. The second tap on what was there before must not decide. */
internal class Settled(private val now: () -> Long = SystemClock::uptimeMillis) {
    private var seen = Long.MAX_VALUE
    /** Its first picture is on the screen. */
    fun shown() { seen = now() }
    /** It is the one in front, again perhaps. */
    fun front() { if (seen != Long.MAX_VALUE) seen = now() }
    /** [since]: when the finger came down. */
    fun takes(since: Long) = since - 500 >= seen
    /** For the action itself. */
    val ready get() = takes(now())
}

private const val TAILSCALE = "com.tailscale.ipn"
/** Somebody declined on the computer. There it is 15, which means something else here. */
private const val DENIED = 18

internal fun connectStatus(reason: Int, ticket: ByteArray) = if (reason == 3 && ticket.isEmpty()) 0 else reason

class Main : Activity() {
    companion object {
        /** Lumen's own screen, while it can be seen. */
        @Volatile internal var shown: Main? = null
            private set
        /** Whether taps land in it. Below the overview it can still be seen, but they are meant for the overview. */
        internal val front get() = shown?.focused == true
    }

    private val main = Handler(Looper.getMainLooper())
    // For what a session has to say. Android holds back other messages while a redraw is pending, and during a movement that is always.
    private val soon = Handler.createAsync(Looper.getMainLooper())
    private val io = Executors.newSingleThreadExecutor()
    private val storage = Executors.newSingleThreadExecutor()
    private val vault by lazy { Vault(applicationContext) }
    private lateinit var root: FrameLayout
    private var dialog: Dialog? = null
    private var call: Call? = null
    private var stream: Stream? = null
    private var running = false
    private var generation = 0
    private var devices = emptyList<Device>()
    private val states = mutableMapOf<String, Int>()
    // Checks run side by side, again after 15 s or a network change, while the list is on screen.
    private val checks = mutableListOf<Call>()
    private var listed = false
    private var drawn: List<Any?>? = null // What the page was drawn from. Null: something has changed it since.
    private var left = 0L // When the list was last in front.
    private var banner: Triple<Device?, Int, Boolean> = Triple(null, 0, false)
    private var lost: Pair<Device, Mark?>? = null // A session that broke off, and the window it showed. Until the next tap.
    private var mark: Mark? = null
    private var denied = "" to 0L // That computer ignores this phone until then.
    private val recheck = Runnable { check() }
    private val networks by lazy { getSystemService(ConnectivityManager::class.java)!! }
    private val network = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(n: Network) = recheck(500)
        override fun onLost(n: Network) = recheck(500)
    }
    private var editing = false
    private var noticed = false
    private var viewers = emptyMap<String, String>()
    private var name = ""
    private var notice: TextView? = null
    // Reconnecting as the desktop viewers do: a sign after 0.3 s, a new attempt every 0.5 s, for 10 s.
    private var lostAt = 0L
    private var cause = 2
    private var sign: View? = null
    private var signAt = 0L
    private var frozen: Video? = null
    // Another app is in front, for five minutes at most. What went wrong meanwhile counts on return.
    private var away = false
    private var trouble = 0
    private val leaveFor = Runnable { clear() }
    // The page over the picture until there is one. "Connecting…" only if that takes a while.
    private var cover: View? = null
    private var opening: Opening? = null // Lies over the session's page as long.
    private val connecting = Runnable { call?.run { progress(host) } }
    // Android's line would lie over ours for as long as the first picture takes. A quick one doesn't pay the 6 ms for that.
    private val late = Runnable { if (stream != null) window.insetsController?.hide(WindowInsets.Type.statusBars()) }
    private val show = Runnable {
        stream?.dim(true)
        if (sign != null) return@Runnable
        signAt = SystemClock.elapsedRealtime()
        sign = pill("Reconnecting to ${call?.host}…") { signY }
        stream?.connected(false)
    }
    private val hide = Runnable { root.removeView(sign); sign = null; stream?.dim(false); stream?.connected() }
    private val expire = Runnable { call?.failed(cause) }

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        setRecentsScreenshotEnabled(false)
        networks.registerDefaultNetworkCallback(network, main)
        root = FrameLayout(this)
        // Android's list of decoders takes a while the first time. Read it once this page is on the screen, before a picture waits for it.
        root.doOnPreDraw { it.viewTreeObserver.registerFrameCommitCallback { ForkJoinPool.commonPool().execute {
            runCatching { hardwareDecoder(MediaFormat.createVideoFormat(MIMETYPE_VIDEO_HEVC, 2560, 1440)) }
        } } }
        root.setOnApplyWindowInsetsListener { v, insets ->
            // The list of windows has a keyboard of its own. The picture behind it stays as it is.
            val bars = if (stream?.typing != false || !insets.isVisible(WindowInsets.Type.ime())) WindowInsets.Type.systemBars() or WindowInsets.Type.ime()
                else if (landscape) 0 else WindowInsets.Type.systemBars()
            val safe = insets.getInsets(bars or WindowInsets.Type.displayCutout())
            // A session has its own line beside the camera. In half a screen Android's bars stay, whatever we ask for.
            val seen = if (isInMultiWindowMode) insets.getInsets(bars) else Insets.NONE
            val beside = stream != null && phoneOnItsSide
            v.setPadding(if (beside) seen.left else safe.left, if (stream != null) seen.top else safe.top, if (beside) seen.right else safe.right, safe.bottom)
            insets
        }
        setContentView(root)
        root.local()
        onBackInvokedDispatcher.registerOnBackInvokedCallback(0) {
            when {
                stream?.shown == true -> if (!stream!!.back()) disconnect()
                call?.staging == true -> Unit
                call?.silent == false || editing && devices.isNotEmpty() -> home()
                else -> finish()
            }
        }
    }

    override fun onStart() {
        super.onStart()
        running = true
        main.removeCallbacks(look)
        focused = true // It comes a little later, but taps land here from now on.
        shown = this
        if (away) call!!.back() else if (call?.staging != true) {
            outdate()
            home()
        }
        if (call != null) shared() // A request may have come meanwhile. The list asks by itself.
    }
    @Volatile private var focused = false
    private val look = Runnable { focused = WindowInspector.getGlobalWindowViews().any { it.hasWindowFocus() } }
    /** One of Lumen's windows has got the focus or lost it, perhaps to another one of them. */
    internal fun focus(on: Boolean) { if (on) focused = true else main.postDelayed(look, 300) }
    override fun onStop() {
        running = false
        if (stream == null) left = SystemClock.elapsedRealtime()
        if (shown === this) shown = null
        compare(null)
        Share.current?.run { ask(request) } // An open question goes on as a notice.
        call?.apps?.close()
        if (call?.staging != true && call?.leave() != true) clear()
        super.onStop()
    }
    /** A tap on the notice about a device. Whatever is there stays below the question. */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        main.post { if (running) compare(Share.current?.request) }
    }
    override fun onDestroy() { if (away) clear(); networks.unregisterNetworkCallback(network); storage.shutdown(); if (call == null) io.shutdown(); super.onDestroy() }
    override fun onWindowFocusChanged(focus: Boolean) {
        super.onWindowFocusChanged(focus)
        if (!focus) stream?.release()
        call?.video?.foreground(focus)
        if (focus) call?.clips?.poll()
    }

    /** After more than a minute without the list, what it says is too old to go on showing it. Except about the computer that was there meanwhile. */
    private fun outdate() { if (SystemClock.elapsedRealtime() - left > 60_000) states.keys.retainAll { it == call?.device?.id } }

    /** [sheet]: the one of a pairing stays, its next step follows at once. */
    private fun clear(sheet: Boolean = false) {
        generation++
        if (!sheet) {
            dialog?.dismiss()
            dialog = null
        }
        if (stream != null) outdate()
        val old = call
        for (task in listOf(show, hide, expire, recheck, leaveFor, connecting, late)) main.removeCallbacks(task)
        checks.forEach { it.close() }
        checks.clear()
        lostAt = 0L
        if (away) Keep.stop()
        away = false
        trouble = 0
        sign = null
        frozen?.clear()
        frozen = null
        stream?.close()
        root.removeView(stream) // Under a list that stays, it would end up above the next one.
        root.removeView(opening)
        opening = null
        stream = null
        notice = null
        call = null
        old?.close()
        if (isDestroyed) io.shutdown()
        window.insetsController?.show(WindowInsets.Type.systemBars())
    }

    /** Everything a page shows. The same again means that it can stay. */
    private fun facts(device: Device? = null, reason: Int = 0, taken: Boolean = false) = Share.current.let {
        listOf(device, reason, taken, devices, devices.map(::kind), states.toMap(), viewers, lost, it != null, it?.viewer, Share.trouble, Configuration(resources.configuration))
    }

    private fun fresh(device: Device? = null, reason: Int = 0, taken: Boolean = false) {
        if (!listed || drawn != facts(device, reason, taken)) list(device, reason, taken)
    }

    /** The page stays until the new one is there, and each computer keeps its last state until a check says otherwise.
     *  [open]: a computer just paired. It opens as if tapped. */
    private fun home(forget: String? = null, open: String? = null) {
        clear()
        if (!running) return
        val token = generation
        (forget ?: open)?.let(states::remove) // Paired again it has the same id.
        if (forget != null) devices = devices.filter { it.id != forget }
        if (devices.isNotEmpty()) fresh() else if (forget != null) entry() else if (cover == null) page()
        storage.execute {
            val list = runCatching {
                if (forget != null) { vault.forget(forget); laptops.edit().remove(forget).remove("$forget apps").remove("$forget size").apply() }
                vault.all()
            }.getOrNull()
            val allowed = runCatching { Allowed(this).all() }.getOrDefault(emptyMap())
            main.post {
                if (token != generation) return@post
                if (list == null) return@post problem()
                devices = list
                viewers = allowed
                compare(Share.current?.request)
                if (list.isEmpty()) { if (!editing || drawn != facts()) entry(); return@post }
                fresh()
                if (open == null) check() else cover!!.doOnLayout { it.post { if (token == generation) it.findViewWithTag<View>(open)?.performClick() } }
            }
        }
    }

    private fun recheck(ms: Long) {
        main.removeCallbacks(recheck)
        main.postDelayed(recheck, ms)
    }

    private fun check() {
        if (!running || !listed || call != null) return
        for (d in devices) if (!d.pending && checks.none { it.device == d })
            Call(2, d.name, d, silent = true).also { checks += it }.begin()
        recheck(15_000)
    }

    private fun checked(c: Call, result: Int) {
        checks.remove(c)
        c.close()
        val d = c.device!!
        val same = states.put(d.id, result) == result
        if (!listed || dialog != null) return
        // A check clears the reasons a check can give. Other problems stay until the user acts.
        val (about, reason, taken) = banner
        if (!same && about == d && (result == 4 || reason in listOf(1, 2, 3, 11, 12))) fresh() else fresh(about, reason, taken)
    }

    private fun start(op: Int, host: String, d: Device? = null) {
        if (op == 1 && denied.first == host && denied.second > SystemClock.elapsedRealtime()) return stopped(host, d, DENIED)
        // The desktop makes a second attempt wait while it still hears a first one from this phone.
        val before = checks.filter { it.device == d && it.asking }
        clear(sheet = op == 1)
        val c = Call(op, host, d, silent = false)
        call = c
        c.again = lost?.second?.takeIf { d == lost?.first }
        lost = null
        mark = null
        when (op) {
            1 -> pairing(c, "Requesting pairing…")
            2 -> main.postDelayed(connecting, 500)
        }
        c.begin(before)
        if (op == 3) c.open()
    }

    private inner class Call(var op: Int, val host: String, val device: Device?, val silent: Boolean) : Callbacks {
        private val io = if (silent) Executors.newSingleThreadExecutor() else this@Main.io
        private val current get() = !closed && (call === this || this in checks)
        private var route: Route? = null
        private var id = ""
        private var handle = 0L
        val asking get() = handle != 0L
        private var offer = byteArrayOf()
        private var expires = 0L
        @Volatile private var prepared = CountDownLatch(1)
        private var size = 0
        private val places = ConcurrentHashMap<Size, Rect>() // Where on the monitor pictures of a size belong.
        private var offered = 0 // The desktop's display flags.
        private val pausable get() = offered and 32 != 0
        @Volatile private var pauses = 0 // Odd while paused.
        lateinit var comparison: Comparison
            private set
        private val warnings = mutableSetOf<String>()
        @Volatile var video: Video? = null
        var clips: Clips? = null
            private set
        var apps: Apps? = null
            private set
        @Volatile var staging = false
        @Volatile private var finalizing = false
        @Volatile private var closed = false
        private var returned = false
        var again: Mark? = null
        var later: (Boolean) -> Unit = {} // The computer can't ask anybody right now, or does after all.

        fun post(block: () -> Unit) = soon.post { if (current) block() }

        fun begin(before: List<Call> = emptyList()) {
            io.execute {
                try {
                    before.forEach { it.io.awaitTermination(1, TimeUnit.SECONDS) }
                    if (closed) return@execute
                    val r = route ?: Route(applicationContext, host) { post { if (!finalizing) failed(1) } }.also { route = it }
                    if (closed) return@execute
                    val key = if (op in 2..4) vault.credentials(device!!.id) else byteArrayOf()
                    soon.post {
                        try {
                            if (!current) return@post
                            if (!r.valid()) return@post failed(1)
                            if (op == 4 && SystemClock.elapsedRealtime() >= expires) return@post failed(3)
                            if (op == 1) comparison = Comparison()
                            if (op == 2) expires = SystemClock.elapsedRealtime() + 30_000
                            handle = Native.start(op, host, r.local, r.remote, key, offer, this)
                            offer.fill(0)
                            if (handle == 0L) failed(2)
                        } finally { key.fill(0) }
                    }
                } catch (e: Exception) { post { failed((e as? RouteFailure)?.reason ?: 15) } }
            }
        }

        override fun bind(fd: Int, protocol: Int) = if (closed) -1 else route!!.bind(fd, protocol)

        override fun event(kind: Int, seq: Int, bytes: ByteArray): Int {
            if (closed && kind != 11 && kind != 2) return -1
            when (kind) {
                1 -> post { pairing(this, "Compare codes on $host", bytes.decodeToString()) }
                16 -> return if (comparison.valid) 1 else 0
                14 -> id = HexFormat.of().formatHex(bytes)
                11, 2 -> try {
                    if (closed) return 9
                    if (kind == 11) {
                        if (!comparison.valid) {
                            post { failed(if (comparison.remaining == 0L) 6 else 8) }
                            return 9
                        }
                        if (closed || !route!!.valid() || !comparison.valid) return 9
                        staging = true
                        post { if (running) pairing(this, "Finishing pairing…") }
                        vault.stage(host, id, bytes, device?.id) { !closed && route!!.valid() && comparison.valid }
                    } else {
                        finalizing = true
                        check(staging && !closed && route!!.valid())
                        vault.commit(id, bytes) { !closed && route!!.valid() }
                        post { home(open = id) }
                    }
                } catch (_: Exception) {
                    if (kind == 2) post { failed(13) }
                    return 9
                } finally { bytes.fill(0) }
                3 -> { place(0, 0, seq ushr 16, seq and 65535); post { offered = bytes[0].toInt(); admitted(seq) } }
                4 -> {
                    val before = pauses // The next decoder can't use what waited for this one.
                    if (before % 2 != 0 || !prepared.await(2, TimeUnit.SECONDS) || before != pauses || video?.submit(seq, bytes) != true) return -1
                }
                6 -> post { clips?.let { copied(it, bytes.decodeToString()) } }
                7 -> post { failed(if (seq == 15) DENIED else seq) }
                8 -> post { warn(seq) }
                9 -> post { stream?.cursor(bytes) }
                12 -> post { status(seq, bytes) }
                13 -> post { stream?.header(host, seq ushr 16) }
                17 -> post { silent(seq == 1) }
                25 -> { comparison.heard(); post { later(seq == 1) } }
                18 -> post { say(if (seq == 1) "Not typed: another window may be in front" else "This app doesn’t accept that character") }
                19 -> post {
                    laptops.edit().putBoolean("${device?.id} apps", seq and 1 != 0).putBoolean("${device?.id} fill", seq and 8 != 0).apply()
                    if (seq and 1 != 0) offer(seq)
                }
                20 -> post { apps?.receive(seq, bytes) }
                24 -> { val names = bytes.decodeToString(); post { stream?.way(names) } }
                26 -> ByteBuffer.wrap(bytes).asCharBuffer().run { val x = get().code; val y = get().code; post { stream?.typed(x,y) } }
                21 -> ByteBuffer.wrap(bytes).asCharBuffer().run { place(get().code, get().code, get().code, get().code) }.let { post { stream?.show(it); if (stream?.part != true) mark = null } }
            }
            return 0
        }

        private fun retire() {
            val old = handle
            handle = 0L
            if (old != 0L) io.execute { Native.stop(old) }
        }

        fun close(keep: Boolean = false) {
            closed = true
            if (::comparison.isInitialized) comparison.decide(false)
            prepared.countDown()
            video?.close(keep)
            clips?.close()
            clips = null
            apps?.close()
            apps = null
            video = null
            offer.fill(0)
            retire()
            io.execute { route?.close() }
            if (silent) io.shutdown()
        }

        private fun place(x: Int, y: Int, w: Int, h: Int) = Rect(x, y, x + w, y + h).also { places[Size(w, h)] = it }

        private fun offer(what: Int) {
            val parts = what and 8 != 0
            if (parts && stream!!.asked) {
                stream!!.ask() // As it was before the connection broke. If the window is gone by now, no part comes.
                main.postDelayed({ if (current && places.size == 1) stream?.show(places.values.single()) }, 1500)
            } else if (parts) stream!!.show(Rect(0, 0, size ushr 16, size and 65535)) // "Fit" may have got lost with the connection.
            apps = Apps(this@Main, what, stream!!, { a, b -> if (parts && a in 1..2) stream!!.ask(); send(11, a, b, 0) }) { message, before, after ->
                if (parts && before != null) return@Apps // The window fills the phone. That says enough.
                say(message)
                notice!!.apply { gravity = CENTER_VERTICAL; compoundDrawablePadding = 10.dp; setCompoundDrawablesWithIntrinsicBounds(before, null, after, null) }
            }
            apps!!.chosen = { mark = it }
            apps!!.filling = { stream?.filling(it) }
            if (parts) again?.let(apps!!::bring)
            again = null
            stream!!.offer { call?.apps?.open() }
            stream!!.fills(parts) { call?.apps?.front() }
        }

        private fun status(code: Int, bytes: ByteArray) {
            retire()
            val reason = if (op == 2) connectStatus(code, bytes) else code
            if (op == 2 && code == 0) laptops.edit().putBoolean(device!!.id, bytes.isNotEmpty()).apply()
            if (reason != 0 || silent) {
                if (!silent && reason == 3 && bytes.size == 32) {
                    offer = bytes
                    list(device, 3)
                    confirm(this)
                    main.postDelayed({ if (call === this && op == 2) failed(3) }, expires - SystemClock.elapsedRealtime())
                } else failed(reason)
            } else {
                op = 3
                begin()
                open()
            }
        }

        fun confirm() {
            if (call !== this || op != 2 || offer.size != 32) return
            op = 4
            begin()
            open()
        }

        fun failed(reason: Int) {
            if (silent) return checked(this, reason)
            // Someone else is connected. Only now ask whether this phone may take over.
            if (op == 3 && reason == 3 && stream?.shown != true && size == 0) { retire(); op = 2; return begin() }
            if (away) { trouble = reason; Keep.stop(); return }
            if (reason in 1..2 && stream?.shown == true && (lostAt == 0L || SystemClock.elapsedRealtime() - lostAt < 10_000))
                return recover(reason)
            val taken = reason == 3 && (stream?.shown == true || size != 0)
            // An older desktop that is in use can't offer a takeover.
            val result = if (staging && reason != 9) 13 else if (op == 2 && reason == 10) 3 else reason
            val pairing = running && op == 1
            val broke = reason in 1..2 && stream?.shown == true
            val window = mark.takeIf { stream?.part == true }
            clear(sheet = pairing)
            if (!running) return
            if (result == DENIED) denied = host to SystemClock.elapsedRealtime() + 60_000
            if (pairing) return stopped(host, device, result)
            if (result == 15) return problem()
            if (result == 3) states.remove(device!!.id) else states[device!!.id] = result // Only a check knows whether there is an offer.
            if (broke) lost = device!! to window
            if (broke && result == 2) list() else list(device, result, taken = taken) // Its row says how it is now, beside the note.
            recheck(15_000)
        }

        private fun recover(reason: Int) {
            cause = reason
            val first = lostAt == 0L
            if (first) {
                lostAt = SystemClock.elapsedRealtime()
                stream!!.hold()
                frozen = video
                main.removeCallbacks(hide)
                main.postDelayed(show, 300)
                main.postDelayed(expire, 10_000)
            }
            stream!!.way("") // The next connection says it anew.
            reserve(stream!!)
            val next = Call(3, host, device, silent = false)
            call = next
            close(keep = first)
            main.postDelayed({ if (call === next) next.begin() }, if (first) 0 else 500)
        }

        private fun live() {
            if (video == null) return
            states[device!!.id] = 0
            stream!!.live()
            if (opening != null) {
                root.removeView(opening)
                root.removeView(cover)
                opening = null
                cover = null
                badge = null
                root.setBackgroundColor(Opening.AROUND)
                main.post(::bars)
            }
            val notify = Manifest.permission.POST_NOTIFICATIONS // For the notification while away. Asked after the first time away.
            if (returned && checkSelfPermission(notify) != PERMISSION_GRANTED && !once.contains(notify)) {
                once.edit().putBoolean(notify, true).apply()
                requestPermissions(arrayOf(notify), 0)
            }
            clips?.close() // From before Android replaced the surface. It would still read the phone's clipboard after the session.
            if (offered and 2 != 0 && "Clipboard" !in warnings) clips = Clips(this@Main) { Native.copy(handle, it) == 0 }
            if (lostAt == 0L) return
            main.removeCallbacks(show)
            main.removeCallbacks(expire)
            if (sign != null) say("Reconnected after ${(SystemClock.elapsedRealtime() - signAt + 500) / 1000} s", 3000)
            hide.run()
            lostAt = 0L
            frozen?.clear()
            frozen = null
        }

        /** Keep the session paused while another app is in front. An older desktop can't, so leaving ends it. */
        fun leave(): Boolean {
            if (!pausable || lostAt != 0L || stream?.shown != true) return false
            try { Keep.start(applicationContext, host, ::clear) } catch (_: IllegalStateException) { return false }
            away = true
            pause()
            clips?.close()
            clips = null
            main.postDelayed(leaveFor, Keep.LIMIT)
            return true
        }

        fun back() {
            away = false
            returned = true
            main.removeCallbacks(leaveFor)
            Keep.stop()
            if (trouble != 0) return failed(trouble.also { trouble = 0 })
            stream!!.turned() // Before the picture comes back, so that the first one already fits.
            resume()
            play()
        }

        private fun pause() {
            pauses = pauses or 1
            stream!!.hold()
            send(5, 1, 0, 0)
            prepared.countDown() // Let go of a picture that still waits. It's refused.
            prepared = CountDownLatch(1)
            video?.close()
            video = null
        }

        private fun resume() {
            pauses = (pauses or 1) + 1
            send(5, 2, 0, 0)
        }

        /** Android can take the surface away and give a new one at once. Go on there with a fresh picture. */
        private fun lostSurface() {
            if (away) return
            if (!pausable) return broken(7)
            pause()
            play(::resume)
        }

        // Without a flicker when packets return at once.
        private fun silent(on: Boolean) {
            if (lostAt != 0L || stream?.shown != true) return
            main.removeCallbacks(hide)
            if (on) show.run() else { stream?.dim(false); main.postDelayed(hide, 600) } // The picture is back. Only the sign stays a little.
        }

        fun send(kind: Int, a: Int, b: Int, c: Int) {
            if (handle != 0L) Native.send(handle, kind, a, b, c)
        }

        /** "Open apps" and "Fill screen" have their place, but work only once this connection offers them. Without the place the other tools would move. */
        private fun reserve(screen: Stream) {
            if (laptops.getBoolean("${device?.id} apps", false)) screen.offer(null)
            screen.fills(laptops.getBoolean("${device?.id} fill", false), null)
        }

        /** The session's page, right after the tap. It is ready before the computer answers, and until then the landscape covers it. */
        fun open() {
            if (stream != null) return
            drawn = null // The landscape leaves the list.
            left = SystemClock.elapsedRealtime()
            main.removeCallbacks(connecting)
            dialog?.dismiss()
            dialog = null
            val id = device!!.id
            val dim = night
            val color = ground
            val (from, corners) = picture(id) ?: (null to FloatArray(8))
            val screen = Stream(this@Main, { k, x, y, z -> call?.send(k, x, y, z) }, { call?.video?.input() }, ::disconnect,
                { call?.run { post { lostSurface() } } }, ::gestures) { call?.clips?.paste(it) == true }
            stream = screen
            reserve(screen)
            screen.header(host, null)
            screen.mark.setImageDrawable(face(device, night = true))
            // As large as last time, so that the landscape goes to the right place.
            laptops.getInt("$id size", 2560 shl 16 or 1440).let { screen.size(it ushr 16, it and 65535) }
            screen.rearranged = { for ((one, y) in listOf(notice to screen.noticeY, sign to screen.signY)) one?.run {
                animate().translationY(rest(y)).setDuration(200).setInterpolator(PathInterpolator(.2f, .8f, .2f, 1f))
            } }
            root.addView(screen, 0)
            bars()
            main.postDelayed(late, 150)
            opening = Opening(this@Main, id, from, corners, cover, dim, color, root::setBackgroundColor, button("Cancel", neutral) { home() }).also {
                root.addView(it)
                screen.await(it::place)
            }
        }

        private fun admitted(size: Int) {
            this.size = size
            val w = size ushr 16; val h = size and 65535
            if (w < 2 || h < 2) return failed(7)
            laptops.edit().putInt("${device!!.id} size", size).apply()
            reserve(stream!!)
            stream!!.header(host, null)
            stream!!.size(w, h)
            play()
            if (offered and 1 != 0 && !Native.audio(handle)) warn(1)
        }

        /** Leaving the app can break the picture shortly before Android says that another app is in front. */
        private fun broken(reason: Int) {
            val lost = video ?: return
            main.postDelayed({ if (current && video === lost) failed(reason) }, 1000)
        }

        private fun play(first: () -> Unit = {}) {
            stream!!.ready { view ->
                if (!closed && !away) {
                    first()
                    video = Video(view, size ushr 16, size and 65535, { Native.delays(handle) }, places::get, stream!!::cover,
                        { frame, ok -> send(8, frame, if (ok) 0 else 1, 0) },
                        { post { live() } }, { error -> post { broken(error) } })
                    prepared.countDown()
                }
            }
        }

        private fun warn(feature: Int) {
            if (feature == 2) { clips?.close(); clips = null }
            if (warnings.add(if (feature == 1) "Audio" else "Clipboard")) say(warnings.joinToString(" and ") + " unavailable")
        }
    }

    /** Never over the keys or the buttons. */
    private fun View.rest(y: Float) = minOf(y, (stream!!.floor - height - 4.dp).toFloat()).coerceAtLeast(0f)
    private fun pill(message: CharSequence, y: Stream.() -> Float) = text(message, 14, Color.WHITE).apply {
        background = shape(0xe6202b3a.toInt())
        pad(14, 10)
        addOnLayoutChangeListener { _,_,_,_,_,_,_,_,_ -> animate().cancel(); translationY = stream?.let { rest(it.y()) } ?: 0f }
        root.addView(this, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT, TOP or CENTER_HORIZONTAL))
    }

    private fun say(message: CharSequence, ms: Long = 4500, tap: () -> Unit = {}) {
        root.removeView(notice)
        notice = pill(message) { noticeY }.apply {
            setOnClickListener { root.removeView(it); tap() }
            postDelayed({ root.removeView(this) }, ms)
        }
    }

    /** Only a tap puts the text on the phone, and the notice shows none of it. */
    private fun copied(clips: Clips, text: String) {
        val tight = stream!!.tight // One short line then.
        say(buildSpannedString { append(if (tight) "Copied    " else "Copied on the computer    "); color(blue) { append("Copy to phone") } }, 6000) { clips.take(text) }
        notice!!.pad(16, if (tight) 8 else 14)
    }

    private val landscape get() = resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE
    private val phoneOnItsSide get() = landscape && resources.configuration.smallestScreenWidthDp < 600
    private val night get() = stream != null || resources.configuration.isNightModeActive
    private fun tone(light: Int, dark: Int) = (if (night) dark else light) or Color.BLACK
    private val ground get() = tone(0xf2f5f9, 0x0d121a)
    private val fg get() = tone(0x111c2b, 0xf2f6fc)
    private val sub get() = tone(0x596574, 0xb0bccb)
    private val blue get() = Tone.LINK.of(night)
    private val filled get() = Tone.HERE.of(night)
    private val onFilled get() = tone(0xffffff, 0x0d1527)
    private val neutral get() = tone(0xedf1f6, 0x283344)
    private val panel get() = tone(0xffffff, 0x19212c)
    private val border get() = tone(0xdde4ec, 0x293440)
    private val triangle = "M12 3L22 21H2ZM12 10V14M12 17v.3"
    private val padlock = "M6 11H18V20H6ZM8.5 11V8A3.5 3.5 0 0 1 15.5 8V11"
    private val red get() = tone(0xb32627, 0xffb0ab)
    private val danger = 0xffb3292c.toInt()
    private val amber get() = tone(0x994f02, 0xffd293)
    private val warning get() = tone(0xfff0d9, 0x39291a)
    private val Int.dp get() = (this * resources.displayMetrics.density + .5f).toInt()
    private fun View.pad(x: Int, y: Int) = setPadding(x.dp, y.dp, x.dp, y.dp)
    private fun shape(color: Int, radius: Int = 14) = GradientDrawable().apply {
        setColor(color)
        cornerRadius = radius.dp.toFloat()
    }
    private fun box(horizontal: Boolean = false) = Box(this).apply {
        orientation = if (horizontal) LinearLayout.HORIZONTAL else LinearLayout.VERTICAL
        gravity = CENTER_VERTICAL
    }
    private fun text(value: CharSequence, sp: Int = 16, color: Int = fg, bold: Boolean = false) = TextView(this).apply {
        text = value
        textSize = sp.toFloat()
        setTextColor(color)
        setLineSpacing(0f, 1.12f)
        if (bold) typeface = Typeface.create(Typeface.DEFAULT, 620, false)
    }
    private fun LinearLayout.put(v: View, gap: Int = 0, width: Int = MATCH_PARENT, weight: Float = 0f) {
        addView(v, LinearLayout.LayoutParams(width, WRAP_CONTENT, weight).apply { topMargin = gap.dp })
    }
    private fun button(title: String, bg: Int = filled, action: () -> Unit) =
        text(title, 15, when (bg) {
            danger -> Color.WHITE
            filled -> onFilled
            neutral -> fg
            else -> blue
        }, true).apply {
            gravity = CENTER
            minHeight = 52.dp
            pad(15, 8)
            background = shape(bg)
            // Also here, because a screen reader presses without a finger or a key.
            setOnClickListener { if ((rootView.tag as? Settled)?.ready != false) action() }
        }

    private fun bars() {
        val video = stream != null
        window.setBackgroundDrawable((if (video) Opening.AROUND else ground).toDrawable()) // Behind Android's bars in half a screen.
        window.insetsController?.apply {
            val mask = WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS or WindowInsetsController.APPEARANCE_LIGHT_NAVIGATION_BARS
            setSystemBarsAppearance(if (night || video) 0 else mask, mask)
            systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            if (video && !landscape) show(WindowInsets.Type.navigationBars())
            // Upright Android's line goes only once there is a picture. During the opening that would take 6 ms.
            if (video) { if (landscape || stream!!.shown) hide(if (landscape) WindowInsets.Type.systemBars() else WindowInsets.Type.statusBars()) }
            else show(WindowInsets.Type.systemBars())
        }
        root.requestApplyInsets() // In half a screen Android changes nothing, but a session has other margins.
    }
    override fun onConfigurationChanged(config: Configuration) {
        super.onConfigurationChanged(config)
        bars()
        for (sheet in listOfNotNull(dialog, question?.second)) sheet.fit()
        if (guide?.isShowing == true && question == null) gestures()
        if (call != null || dialog != null) return
        if (editing) entry() else if (listed) banner.let { (d, reason, taken) -> list(d, reason, taken = taken) }
    }

    /** The [content] scrolls, and the [foot] stays in sight below it. Where less than [least] would be left of the content, the foot scrolls along. */
    private inner class Column(private val content: LinearLayout, val foot: LinearLayout?, private val least: () -> Int) : LinearLayout(this@Main) {
        val scroll = ScrollView(context).apply { addView(content) }
        init {
            orientation = VERTICAL
            addView(scroll, LayoutParams(MATCH_PARENT, WRAP_CONTENT, 1f))
            foot?.let(::addView)
        }
        override fun onMeasure(w: Int, h: Int) {
            super.onMeasure(w, h)
            if (foot?.parent !== this || scroll.measuredHeight >= least()) return
            removeView(foot)
            foot.setPadding(0, 0, 0, 0)
            content.addView(foot)
            super.onMeasure(w, h)
        }
    }

    private fun page(foot: LinearLayout? = null, span: Int = 640): LinearLayout {
        listed = false
        dialog?.dismiss()
        dialog = null
        main.removeCallbacks(connecting)
        stream?.close()
        stream = null
        opening = null
        root.removeAllViews()
        bars()
        val color = ground
        root.setBackgroundColor(color)
        val content = box().apply { gravity = TOP; pad(if (editing) 24 else 16, 24) }
        val brand = box(true).apply {
            pad(if (editing) 0 else 7, 12)
            addView(ImageView(this@Main).apply { setImageResource(R.drawable.lumen) }, 44.dp, 44.dp)
            put(ImageView(this@Main).apply { setImageResource(R.drawable.word); setColorFilter(fg); pad(13, 0); contentDescription = "Lumen" }, width = WRAP_CONTENT)
        }
        if (resources.configuration.screenHeightDp >= 500) content.put(brand) // On its side the phone has no room for it.
        cover = object : FrameLayout(this) {
            // In the middle of a tablet. A button across the whole width looks lost there.
            override fun onMeasure(w: Int, h: Int) {
                val side = maxOf(0, (MeasureSpec.getSize(w) - span.dp) / 2)
                setPadding(side, 0, side, 0)
                super.onMeasure(w, h)
            }
        }.apply { setBackgroundColor(color); addView(Column(content, foot) { 160.dp }) }
        root.addView(cover)
        return content
    }

    private fun entry() {
        editing = true
        val content = page()
        drawn = facts()
        val field = EditText(this).apply {
            hint = "Its name in Tailscale"
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            imeOptions = EditorInfo.IME_ACTION_GO or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO
            isSaveEnabled = false
            isSingleLine = true
            filters = arrayOf(InputFilter { new, from, to, old, at, _ -> spelled(new.subSequence(from, to), old.getOrNull(at - 1)) })
            setTextColor(fg)
            setHintTextColor(sub)
            setText(name)
            setSelection(length())
            pad(15, 16)
        }
        val caption = text("Not a name from Tailscale", 14, red)
        val find = button("Find computer") {
            field.windowInsetsController?.hide(WindowInsets.Type.ime())
            start(1, name)
        }
        fun validate() {
            name = field.text.toString().trim('-')
            val valid = validName(name)
            val bad = name.isNotEmpty() && !valid
            field.background = shape(panel).apply { setStroke(if (field.hasFocus() || bad) 2.dp else 1.dp,
                if (bad) red else if (field.hasFocus()) blue else border) }
            find.isEnabled = valid
            find.alpha = if (valid) 1f else .48f
            if (!valid) find.background = shape(neutral)
            else find.background = shape(filled)
            find.setTextColor(if (valid) onFilled else sub)
            caption.visibility = if (bad) View.VISIBLE else View.INVISIBLE // On a line that is there anyway.
        }
        validate()
        field.doAfterTextChanged { validate() }
        field.setOnFocusChangeListener { _, _ -> validate() }
        field.setOnEditorActionListener { _, _, _ -> find.isEnabled && find.performClick() }
        content.put(box().apply { devices(phone, Face(this@Main, Kind.DESKTOP, Look.FOUND, null, here = false, night), lock = false) }, 21)
        content.titled(text("Pair a computer", 23, fg, true))
        content.put(field, 16)
        content.put(caption, 6)
        content.put(find, 12)
        if (devices.isNotEmpty()) content.put(button("Cancel", neutral) { home() }, 10) else content.phone()
    }

    // A laptop says so when it answers a check, and "apps" whether it lists its windows. Remembered, so nothing changes under the finger.
    private val laptops by lazy { getSharedPreferences("laptops", MODE_PRIVATE) }
    private val once by lazy { getSharedPreferences("once", MODE_PRIVATE) }
    private fun kind(d: Device?) = if (laptops.getBoolean(d?.id, false)) Kind.LAPTOP else Kind.DESKTOP
    private fun face(d: Device?, look: Look = Look.LIT, night: Boolean = this.night) = Face(this, kind(d), look, d?.id, here = false, night)

    private fun identity(title: String, status: String, color: Int = sub, image: Face? = face(null), whole: Boolean = false) = box(true).apply {
        setPadding(if (image == null) 5.dp else 15.dp, 12.dp, 6.dp, 12.dp)
        if (image != null) put(ImageView(this@Main).apply { setImageDrawable(image); tag = "face" }, width = WRAP_CONTENT)
        put(box().apply {
            pad(11, 0)
            put(text(title, 17, fg, true).apply { if (!whole) { isSingleLine = true; ellipsize = TextUtils.TruncateAt.MIDDLE } })
            put(text(status, 14, color).apply {
                tag = "status"
                if (!whole) { isSingleLine = true; ellipsize = TextUtils.TruncateAt.END } // Every row has the same height.
            }, 3)
        }, width = 0, weight = 1f)
    }

    private fun heading(title: String) = text(title, 14, sub, true).apply { pad(6, 0) }

    /** How many computers stand side by side. A tablet, an open foldable and a large window have room for that. A phone on its side is too low: rows show more names. */
    private fun columns(): Int = resources.configuration.run {
        if (screenWidthDp < 600 || screenHeightDp < 500) 1 else ((minOf(screenWidthDp, 1080) - 20) / (278 * maxOf(1f, fontScale) + 12)).toInt().coerceIn(1, minOf(3, devices.size))
    }

    /** How high the landscapes can be with the names in sight. In one column only one or two computers have them, also above a note. Rows if that isn't enough. */
    private fun scenery(): Int {
        val config = resources.configuration
        val columns = columns()
        fun room(lines: Int) = (config.screenHeightDp - 290 - 132 * config.fontScale) / lines - 36 - 40 * config.fontScale
        // The first line of cards keeps its names in sight, unless its landscapes would be mere strips.
        if (columns > 1) return minOf(((minOf(config.screenWidthDp, span(columns)) - 20) / columns - 12) / 2f, maxOf(room(1), 120f)).toInt()
        val room = room(devices.size)
        val wide = minOf(config.screenWidthDp, 640) - 32
        return minOf(room, wide * if (devices.size == 1) .75f else .4f).toInt().takeIf { devices.size <= 2 && it >= 96 } ?: 0
    }
    private fun span(columns: Int) = if (columns == 1) 640 else minOf(1080, columns * 432 + 20)
    private val glow = mutableMapOf<String, Float>()
    private var place = 0 // How far the list is scrolled.

    private fun list(device: Device? = null, reason: Int = 0, taken: Boolean = false) {
        editing = false
        val notes = box()
        val columns = columns()
        val content = page(notes, span(columns))
        (content.parent as ScrollView).apply {
            setOnScrollChangeListener { _, _, y, _, _ -> place = y }
            doOnLayout { scrollTo(0, place) }
        }
        listed = true
        banner = Triple(device, reason, taken)
        drawn = facts(device, reason, taken)
        // Below the list, so that nothing in it moves. The computer's row says what it is, this only what to do.
        fun note(color: Int, build: LinearLayout.() -> Unit) {
            notes.setPadding(16.dp, 0, 16.dp, 16.dp)
            notes.put(box().apply { background = shape(color, 18); pad(16, 14); build() }, 8)
        }
        val alarm = tone(0xffebeb, 0x412325)
        // Also if only a check has found it. It can mean that somebody else answers in this computer's name.
        val blocked = devices.filter { !it.pending && (if (it == device) reason else states[it.id]) == 4 }
        if (blocked.isNotEmpty()) note(alarm) { put(text(blocked.joinToString { it.name } + ": " + issue(4).second, 15)) }
        if (device != null && reason != 0 && reason != 4 && (reason != 3 || call == null)) { // Else the question about it comes next.
            val ended = reason == 17 // Somebody ended it there. Nothing went wrong.
            val (title, message) = issue(reason, d = device)
            note(if (ended) neutral else if (reason == 3) warning else alarm) {
                if (reason == 1) put(text(title, 17, red, true))
                // A computer doesn't answer a phone it no longer knows.
                put(text(if (taken) "Taken over by another device." else if (ended) "$title." else if (reason == 2) "$message If this $handheld was removed there, pair again." else message, 15))
                (if (reason == 1) tailscale(0) else if (reason == 2) button("Pair again…", 0) { start(1, device.name, device) } else null)
                    ?.let { put(it.apply { minHeight = 44.dp; setPadding(0, 0, 0, 0) }, 0, WRAP_CONTENT) }
            }
        }
        val gone = lost?.first?.takeIf { it in devices }
        if (reason == 0 && gone != null) note(neutral) { put(text("The connection to ${gone.name} was lost.", 15)) }
        content.titled(heading("Devices"), 20)
        fun card() = box().apply { background = shape(panel, 19).apply { setStroke(1.dp, border) }; clipToOutline = true }
        val height = scenery()
        val rows = if (height > 0) box() else card()
        val items = mutableListOf<View>()
        for (d in devices) {
            val state = if (d.pending) 13 else if (d == device) reason else states[d.id]
            val status = when (state) {
                null -> if (device == null) "Checking…" else "Status unknown"
                0 -> "Ready"
                1 -> "Status unknown"
                2 -> if (d == device) issue(2).first else "No answer" // Nobody has tried yet.
                3 -> "In use"
                4 -> "Blocked"
                12 -> "Offline"
                17 -> "Ended"
                13 -> "Pairing unconfirmed"
                else -> issue(state).first
            }
            val look = when (state) {
                0 -> Look.LIT
                null, 1, 17 -> Look.UNKNOWN
                3, 11 -> Look.USED
                4, 13 -> Look.LOST
                else -> if (d == device) Look.LOST else Look.OFF
            }
            val color = if (look == Look.USED) amber else if (look == Look.LOST) red else sub
            if (height == 0 && d != devices.first()) rows.addView(View(this).apply { setBackgroundColor(border) },
                LinearLayout.LayoutParams(MATCH_PARENT, 1.dp).apply { leftMargin = 70.dp })
            val row = identity(d.name, status, color, if (height > 0) null else face(d, look)).apply { put(more(d.name) { menu(d) }, width = WRAP_CONTENT) }
            val item = if (height == 0) row else card().apply {
                addView(Scene(this@Main, kind(d), look, d.id, state == null && device == null, night, glow).apply { setBackgroundColor(neutral) }, LinearLayout.LayoutParams(MATCH_PARENT, height.dp))
                put(row)
            }
            item.foreground = RippleDrawable(ColorStateList.valueOf(fg and 0xffffff or 0x24000000), null, Color.WHITE.toDrawable())
            val stuck = d.pending || state == 4 // It can't be opened like this.
            item.tag = d.id
            item.contentDescription = "${d.name}, $status"
            ViewCompat.replaceAccessibilityAction(item, ACTION_CLICK, if (stuck) "Options" else "Connect", null)
            item.setOnClickListener {
                if (stuck) return@setOnClickListener menu(d)
                // It answers at once. The page for it comes only if this takes a while.
                items.forEach { it.isClickable = false }
                drawn = null
                item.findViewWithTag<TextView>("status").apply { text = "Connecting…"; setTextColor(fg) }
                item.contentDescription = "${d.name}, Connecting…"
                item.findViewWithTag<ImageView>("face")?.setImageDrawable(face(d, Look.WAITING))
                start(if (states[d.id] == 3) 2 else 3, d.name, d) // In use, says a check: ask first. The page of a session would only come and go.
            }
            items += item
            if (columns == 1) rows.put(item, if (height > 0 && d != devices.first()) 12 else 0)
        }
        if (columns > 1) for (line in items.chunked(columns)) rows.put(box(true).apply {
            for (i in 0 until columns) addView(line.getOrNull(i) ?: Space(this@Main), LinearLayout.LayoutParams(0, WRAP_CONTENT, 1f).apply { if (i > 0) marginStart = 12.dp })
        }, if (line[0] === items[0]) 0 else 12)
        content.put(rows, 12)
        if (reason == 4) content.put(button("Back to devices", 0) { home() }, 12, WRAP_CONTENT)
        else content.put(button("＋  Pair another", 0) { clear(); lost = null; name = ""; entry() }, 12, WRAP_CONTENT)
        content.phone()
    }

    /** Where the landscape of a computer is on the page, and how round. */
    private fun picture(id: String): Pair<RectF, FloatArray>? {
        val item = cover?.findViewWithTag<View>(id) ?: return null
        val icon = item.findViewWithTag<ImageView>("face")
        val v = icon ?: (item as ViewGroup).getChildAt(0)
        val at = IntArray(2).also(v::getLocationInWindow)
        val zero = IntArray(2).also(root::getLocationInWindow)
        val area = RectF(0f, 0f, v.width.toFloat(), v.height.toFloat())
        val unit = v.width / 48f
        (icon?.drawable as? Face)?.glass?.run { area.set(left * unit, top * unit, right * unit, bottom * unit) }
        area.offset((at[0] - zero[0]).toFloat(), (at[1] - zero[1]).toFloat())
        v.visibility = View.INVISIBLE // It moves away from there.
        return area to FloatArray(8) { if (icon != null) 4.5f * unit else if (it < 4) 19.dp.toFloat() else 0f }
    }

    private fun more(name: String, open: () -> Unit) = button("⋮", 0, open).apply {
        textSize = 25f
        setTextColor(sub)
        pad(8, 0)
        minWidth = 44.dp
        contentDescription = "Options for $name"
    }

    // This phone as a host.
    /** Something about sharing has changed. Returns whether the question about a device is on the screen. */
    internal fun shared(): Boolean {
        // Over a session it comes only after a tap on the notice, unless there can be none.
        val here = running && (call == null || !getSystemService(NotificationManager::class.java).areNotificationsEnabled())
        compare(Share.current?.request?.takeIf { here || it === question?.first })
        if (stale) main.post { if (stale) home() else sign() } else sign() // Together with the card.
        return question != null
    }
    // The card is on the list, and on the first page as long as no computer is paired. A sheet ends in the list anyway.
    private val stale get() = running && call == null && dialog == null && (listed || editing && devices.isEmpty())

    /** The first line of a page. While this phone is shared it says so, because the card is further down. */
    private fun LinearLayout.titled(title: View, gap: Int = 0) {
        badge = text("", 14, bold = true).apply {
            isSingleLine = true; ellipsize = TextUtils.TruncateAt.END; maxWidth = 180.dp
            // The page for another computer has no card. The list has it.
            setOnClickListener { cover?.findViewWithTag<View>("phone")?.run { requestRectangleOnScreen(Rect(0, 0, width, height)) } ?: home() }
        }
        put(box(true).apply { put(title, width = 0, weight = 1f); put(badge!!, width = WRAP_CONTENT) }, gap)
        sign()
    }
    private var badge: TextView? = null
    private fun sign() { badge?.run {
        val share = Share.current
        visibility = if (share == null) View.GONE else View.VISIBLE
        if (share == null) return
        text = buildSpannedString { color(if (share.viewer != null) amber else Tone.HERE.of(night)) { append("●  ") }; append(share.viewer ?: "Sharing") }
        contentDescription = share.viewer?.let { "$it is connected to this $handheld" } ?: "This $handheld is shared"
    } }

    private fun LinearLayout.phone() {
        if (!Share.offered) return
        val share = Share.current
        put(heading("This $handheld"), 20)
        put(box().apply {
            tag = "phone"
            background = shape(panel, 19).apply { setStroke(1.dp, border) }
            val title = share?.viewer ?: "Sharing" // One line in every state, so that the card keeps its height.
            val status = if (share?.viewer != null) "Connected" else if (share != null) "On" else Share.trouble ?: "Off"
            val color = if (share?.viewer != null) amber else if (share == null && Share.trouble != null) red else sub
            val look = if (share?.viewer != null) Look.USED else if (share != null) Look.LIT else if (Share.trouble != null) Look.LOST else Look.OFF
            put(identity(title, status, color, Face(this@Main, Kind.PHONE, look, laptops.getString("this phone", null), here = true, night), whole = share == null && Share.trouble != null).apply {
                put(when {
                    share != null -> button("Stop", danger) { share.end() }
                    Share.trouble == Share.UNREADABLE -> button("Reset…", neutral) { reset() }
                    else -> button("Share", neutral) {}.apply { setOnClickListener { if (!networks.tailnet()) unconnected() else { isEnabled = false; alpha = .45f; drawn = null; offer() } } }
                }, width = WRAP_CONTENT)
                put(if (viewers.isNotEmpty()) more("this $handheld", ::access) else Space(this@Main).apply { minimumWidth = 9.dp }, width = WRAP_CONTENT)
            })
        }, 12)
        compare(share?.request)
    }

    /** Nothing works without Tailscale, so the way there is one tap. */
    private fun unconnected(step: Boolean = false) = issue(1).let { (title, message) -> sheet(title, step = step) {
        if (step) devices(phone, face(null, Look.OFF), over = true)
        put(text(message, color = sub), 15)
        put(answers(button("Cancel", neutral) { home() }, tailscale()), 22)
    } }
    private val installed get() = packageManager.getLaunchIntentForPackage(TAILSCALE)
    private fun tailscale(bg: Int = filled) = button(if (installed != null) "Open Tailscale" else "Get Tailscale", bg) {
        try { startActivity(installed ?: Intent(Intent.ACTION_VIEW, "https://play.google.com/store/apps/details?id=$TAILSCALE".toUri())) }
        catch (_: ActivityNotFoundException) { }
    }

    private fun access(): Unit = sheet("Allowed devices") {
        for ((node, name) in viewers) put(box(true).apply {
            put(text(name, 17), width = 0, weight = 1f)
            put(button("Remove…", neutral) { remove(node, name) }.apply { setTextColor(red) }, width = WRAP_CONTENT)
        }, 14)
        Share.current?.run { remote?.let { put(button("Disconnect $viewer", neutral) { disconnect(it); home() }, 22) } }
        put(button("Done", 0) { home() }, 12)
    }

    private fun remove(node: String, name: String) = sheet("Remove $name?", ::access) {
        put(text((if (Share.current?.viewer == name) "This ends its session. " else "") + "It can’t connect to this $handheld again until you pair it again."), 14)
        put(button("Remove", danger) { Share.remove(this@Main, node, name); home() }, 22)
        put(button("Cancel", neutral, ::access), 12)
    }

    private fun reset() = sheet("Reset sharing on this $handheld?") {
        put(text("Every device then has to ask for access again. Your paired computers stay."), 14)
        put(button("Reset", danger) {
            Hosting.reset(this@Main)
            Share.trouble = null
            home()
        }, 22)
        put(button("Cancel", neutral) { home() }, 12)
    }

    private fun offer(viewOnly: Boolean = false) {
        // Without notices nobody sees a device asking to pair while another app is in front. Android asks once.
        val notify = Manifest.permission.POST_NOTIFICATIONS
        if (!noticed && checkSelfPermission(notify) != PERMISSION_GRANTED) {
            noticed = true
            return requestPermissions(arrayOf(notify), if (viewOnly) 2 else 1)
        }
        if (Control.service != null || viewOnly) return startActivityForResult(Share.question(this), 1)
        sheet("Allow control of this $handheld") {
            put(text("Android calls this Accessibility. Lumen uses it only while you share. The connected device can then tap everything, even Android’s own questions."), 12)
            put(box(true).apply {
                put(button("View only", neutral) { home(); offer(true) }, width = WRAP_CONTENT)
                put(Space(this@Main), width = 10.dp)
                put(button("Open settings") { home(); startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) }, width = 0, weight = 1f)
            }, 18)
        }
    }

    override fun onRequestPermissionsResult(code: Int, names: Array<out String>, results: IntArray) {
        if (code != 0) offer(code == 2) // Zero is the question during a session.
    }

    @Deprecated("Android's own question answers here")
    override fun onActivityResult(asked: Int, result: Int, consent: Intent?) {
        if (result == RESULT_OK && consent != null) Share.start(this, consent) else home()
    }

    /** On top of whatever is there: the list, another sheet or a session. Null: the question is answered or withdrawn. */
    private var question: Pair<Request, Dialog>? = null
    private fun compare(r: Request?) {
        if (r === question?.first) return
        question?.second?.dismiss()
        question = null
        if (r == null) return
        val below = dialog
        dialog = null
        sheet("Allow ${r.name} to control this $handheld?", { Share.current?.answer(r, false) }) {
            devices(face(null), phone)
            val time = text("", 14, sub)
            put(digits(r.code, time), 15)
            put(text("Allow only if the code matches on ${r.name}."), 16)
            put(text("It sees the screen of this $handheld.", 15, sub), 10)
            fun tick() {
                val s = (r.until - SystemClock.elapsedRealtime() + 999).coerceAtLeast(0) / 1000
                time.text = "%d:%02d".format(s / 60, s % 60)
                time.contentDescription = "${time.text} left"
                if (s > 0) time.postDelayed(::tick, 1000)
            }
            tick()
            put(answers(button("Deny", neutral) { Share.current?.answer(r, false) },
                button("Allow") { Share.current?.answer(r, true) }.apply { filterTouchesWhenObscured = true }), 16)
        }
        question = r to dialog!!.apply { setCanceledOnTouchOutside(false) } // That would mean Deny.
        dialog = below
    }

    private inner class Sheet : Dialog(this@Main) {
        private var settled = Settled()
        private var body: View? = null
        init { requestWindowFeature(Window.FEATURE_NO_TITLE) }
        /** Shows this now. Whatever it is, it takes only what begins half a second after it could be seen. */
        fun turn(body: View, cancel: () -> Unit) {
            settle(body)
            // The next step may need less room. A window that shrinks would come off the bottom edge.
            body.minimumHeight = this.body?.height ?: 0
            this.body = body
            setContentView(body)
            setOnCancelListener { cancel() }
        }
        /** Something in it means something else now. */
        fun settle(body: View) {
            val next = Settled()
            settled = next
            window!!.decorView.tag = next
            body.doOnPreDraw { it.viewTreeObserver.registerFrameCommitCallback { main.post(next::shown) } }
            window!!.decorView.invalidate()
        }
        // Also when another sheet above it has gone.
        override fun onWindowFocusChanged(on: Boolean) { super.onWindowFocusChanged(on); if (on) settled.front() }
        override fun dispatchTouchEvent(e: MotionEvent) = !settled.takes(e.downTime) || super.dispatchTouchEvent(e)
        // Nor a key that presses a button, or is held down since before.
        override fun dispatchKeyEvent(e: KeyEvent) = e.keyCode in listOf(KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER,
            KeyEvent.KEYCODE_SPACE, KeyEvent.KEYCODE_DPAD_CENTER) && !settled.takes(e.downTime) || super.dispatchKeyEvent(e)
    }

    /** [step]: the next step of a pairing. The sheet stays where it is and only its content changes. */
    private fun sheet(title: String, cancel: () -> Unit = { home() }, image: Drawable? = null, tips: Boolean = false, step: Boolean = false,
                      build: LinearLayout.() -> Unit) {
        val same = (dialog as? Sheet)?.takeIf { step && it.isShowing }
        if (same == null) dialog?.dismiss()
        val wide = tips && landscape
        val content = box()
        if (image != null) content.put(ImageView(this).apply { setImageDrawable(image) }, width = WRAP_CONTENT)
        content.put(if (tips) text(title,22,0xfff3f6fc.toInt(),true).apply {
            typeface = Typeface.DEFAULT_BOLD; includeFontPadding = false; minHeight = 28.dp; gravity = CENTER_VERTICAL
        } else text(title, 23, fg, true), if (image != null) 14 else 0)
        content.build()
        // Two buttons side by side stay in sight when the rest has to scroll, as in half a screen. But never without the title
        // and what follows it: nobody may answer before they could see the digits.
        val answers = (content.getChildAt(content.childCount - 1) as? LinearLayout)?.takeIf { it.orientation == LinearLayout.HORIZONTAL }
        content.removeView(answers)
        val body = Column(content, answers) {
            val last = (0 until content.childCount).firstOrNull { content.getChildAt(it).tag == "digits" } ?: 1
            List(last + 1, content::getChildAt).sumOf { it.measuredHeight + (it.layoutParams as LinearLayout.LayoutParams).topMargin }
        }.apply {
            scroll.apply { // Its bar stands in the margin.
                setPadding(0, 0, 14.dp, 0); scrollBarStyle = View.SCROLLBARS_OUTSIDE_OVERLAY
                (layoutParams as LinearLayout.LayoutParams).rightMargin = -14.dp
            }
            background = shape(if (tips) 0xff1a212d.toInt() else panel).apply { cornerRadii = FloatArray(8) { if (it < 4) 28.dp.toFloat() else 0f } }
            setOnApplyWindowInsetsListener { view, insets ->
                val nav = insets.getInsets(WindowInsets.Type.navigationBars())
                val side = if (wide) 22.dp else 20.dp
                if (tips) view.setPadding(side+nav.left, if (wide) 19.dp else 22.dp, side+nav.right,
                    maxOf(if (wide) 23.dp else 28.dp, nav.bottom))
                else view.setPadding(23.dp + nav.left,24.dp,23.dp + nav.right,20.dp + nav.bottom)
                insets
            }
        }
        dialog = (same ?: Sheet()).apply {
            turn(body.apply { local() }, cancel)
            setCancelable(true)
            setCanceledOnTouchOutside(true)
            window!!.apply {
                setBackgroundDrawableResource(android.R.color.transparent)
                setDecorFitsSystemWindows(false)
                attributes = attributes.apply { setFitInsetsTypes(WindowInsets.Type.statusBars() or WindowInsets.Type.displayCutout()) }
                setGravity(BOTTOM)
                setDimAmount(.46f)
            }
            show()
            fit()
        }
    }
    private fun Dialog.fit() = window!!.setLayout(minOf(689.dp, resources.displayMetrics.widthPixels), WRAP_CONTENT)

    private fun menu(device: Device) {
        clear()
        sheet(device.name) {
            if (states[device.id] != 4) put(button("Pair again…", neutral) { start(1, device.name, device) }, 20)
            put(button("Forget…", neutral) {
                sheet("Forget ${device.name}?") {
                    put(text("This removes the saved pairing from this $handheld only. To revoke access, remove it on ${device.name} too."), 14)
                    put(button("Forget on this $handheld", danger) { home(device.id) }, 22)
                    put(button("Cancel", neutral) { home() }, 12)
                }
            }.apply { setTextColor(red) }, 12)
            put(button("Cancel", 0) { home() }, 10)
        }
    }

    private val rights get() = "This $handheld can view and control the computer, hear its sound and share copied text."

    /** Side by side, or below each other where the longest word of the second one would break. */
    private fun answers(no: TextView, yes: TextView) = object : LinearLayout(this) {
        private var tight: Boolean? = null
        override fun onMeasure(w: Int, h: Int) {
            no.measure(MeasureSpec.UNSPECIFIED, MeasureSpec.UNSPECIFIED)
            val word = yes.text.split(' ').maxOf(yes.paint::measureText) + yes.paddingLeft + yes.paddingRight
            val now = no.measuredWidth + 10.dp + word > MeasureSpec.getSize(w)
            if (now != tight) {
                tight = now
                orientation = if (now) VERTICAL else HORIZONTAL
                no.layoutParams = LayoutParams(if (now) MATCH_PARENT else WRAP_CONTENT, WRAP_CONTENT)
                yes.layoutParams = (if (now) LayoutParams(MATCH_PARENT, WRAP_CONTENT) else LayoutParams(0, WRAP_CONTENT, 1f))
                    .apply { if (now) topMargin = 10.dp else marginStart = 10.dp }
            }
            super.onMeasure(w, h)
        }
    }.apply { gravity = CENTER_VERTICAL; addView(no); addView(yes) }
    private fun View.ready(on: Boolean) { isEnabled = on; alpha = if (on) 1f else .45f }

    /** Above the title the two devices of a pairing, with a lock between them. In a low window the words need the room. [over]: nothing is awaited any more. */
    private fun LinearLayout.devices(left: Face, right: Face, lock: Boolean = true, over: Boolean = false) {
        if (resources.configuration.screenHeightDp < 500) return
        addView(box(true).apply {
            setPadding(if (left.kind == Kind.PHONE) -12.dp else -3.dp, 0, 0, 14.dp) // The drawing begins at the title's edge.
            fun dots() = text("···", 17, sub, true).apply { if (over) visibility = View.INVISIBLE; importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO }
            fun image(d: Drawable) = ImageView(this@Main).apply { setImageDrawable(d) }
            for (v in listOfNotNull(image(left), dots(), if (lock) image(icon(this@Main, padlock, sub, 18)) else null, dots().takeIf { lock }, image(right)))
                addView(v, LinearLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT).apply { marginEnd = 9.dp })
        }, 0)
    }
    private val phone get() = Face(this, Kind.PHONE, Look.LIT, null, here = true, night)

    /** The six digits, or the place where they will be. What is left of the two minutes stands beside them, or below them if both
     *  don't fit. Digits that can't be read whole must not be confirmed. */
    private fun digits(code: String?, time: TextView? = null): FrameLayout {
        val number = text(code?.chunked(3)?.joinToString(" ") ?: "", 38, fg, true).apply {
            fontFeatureSettings = "tnum"
            letterSpacing = .07f
            gravity = CENTER
            pad(12, 15)
        }
        time?.apply { fontFeatureSettings = "tnum"; pad(16, 6) }
        return object : FrameLayout(this) {
            override fun onMeasure(w: Int, h: Int) {
                time?.run {
                    measure(MeasureSpec.UNSPECIFIED, MeasureSpec.UNSPECIFIED)
                    val both = number.paint.measureText("000 000") / 2 + paint.measureText("0:00") + paddingLeft + paddingRight
                    val below = both > MeasureSpec.getSize(w) / 2
                    number.setPadding(12.dp, 15.dp, 12.dp, if (below) 9.dp + measuredHeight else 15.dp)
                    (layoutParams as LayoutParams).gravity = if (below) BOTTOM or CENTER_HORIZONTAL else CENTER_VERTICAL or END
                }
                super.onMeasure(w, h)
            }
        }.apply {
            tag = "digits"
            background = shape(neutral)
            addView(number, FrameLayout.LayoutParams(MATCH_PARENT, WRAP_CONTENT))
            time?.let { addView(it, FrameLayout.LayoutParams(WRAP_CONTENT, WRAP_CONTENT)) }
            if (code == null) addView(spinner(), FrameLayout.LayoutParams(34.dp, 34.dp, CENTER))
        }
    }

    /** One step after the request: everything stands where it will stay. Without a [code] there is nothing to confirm. */
    private fun pairing(pending: Call, title: String, code: String? = null) {
        fun cancel() { if (call === pending && !pending.staging) home() }
        sheet(title, ::cancel, step = true) {
            devices(phone, face(null))
            val time = text("", 14, sub)
            put(digits(code, time), 15)
            val confirm = "Confirm only if ${pending.host} shows this $handheld’s name and the same digits."
            val prompt = text(confirm).apply { minLines = 2 }
            val words = box().apply {
                put(prompt)
                put(text(rights, 15, sub).apply { minLines = 2 }, 10)
                if (code == null) visibility = View.INVISIBLE
            }
            val wait = text("${pending.host} can’t ask right now. It asks as soon as nobody is connected there and its screen is unlocked.").apply { visibility = View.INVISIBLE }
            put(FrameLayout(this@Main).apply { addView(words); addView(wait) }, 16) // In the same place, so that nothing moves.
            var decide = {}
            val yes = button("Codes match") { decide() }.apply { filterTouchesWhenObscured = true; ready(code != null) }
            put(answers(button("Cancel", neutral, ::cancel).apply { ready(!pending.staging) }, yes), 16)
            if (code == null) return@sheet
            pending.later = { on ->
                words.visibility = if (on) View.INVISIBLE else View.VISIBLE
                wait.visibility = if (on) View.VISIBLE else View.INVISIBLE
                prompt.text = confirm
                yes.ready(!on)
                (dialog as? Sheet)?.settle(words)
                pending.comparison.shown(asks = !on)
            }
            val match = pending.comparison
            fun tick() {
                if (call !== pending || pending.staging) return
                val s = (match.remaining + 999) / 1000
                if (s == 0L) return pending.failed(6)
                time.text = "%d:%02d".format(s / 60, s % 60)
                time.contentDescription = "${time.text} left"
                time.postDelayed(::tick, 1000)
            }
            tick()
            decide = {
                if (call === pending && !match.valid) {
                    match.decide(true)
                    if (match.valid) {
                        prompt.minHeight = prompt.height // Nothing moves.
                        prompt.text = "Waiting for approval on ${pending.host}…"
                        yes.ready(false)
                    }
                }
            }
        }
        dialog!!.setCanceledOnTouchOutside(false) // Only its buttons and Back end a pairing.
        dialog!!.setCancelable(!pending.staging)
    }

    /** Why a pairing came to nothing, in the same place: only the words change, and they stand where the digits were. */
    private fun stopped(host: String, d: Device?, reason: Int) {
        if (reason == 1) return unconnected(step = true)
        val (title, message) = issue(reason, host, d)
        sheet(title, step = true) {
            devices(phone, face(null, Look.LOST), over = true)
            put(text(if (reason == 2 && d == null) message.replace("Check", "Check the name, and") else message, color = sub), 15)
            // Unconfirmed, the desktop may have paired this phone. The list then offers "Pair again".
            if (reason == 13) return@sheet put(box(true).apply { put(button("Back to devices") { home() }) }, 22) // In a line, so that it stands at the bottom.
            val again = button("Try again") { start(1, host, d) }.apply { fontFeatureSettings = "tnum" }
            put(answers(button("Cancel", neutral) { home() }, again), 22)
            fun tick() {
                val s = (denied.second - SystemClock.elapsedRealtime() + 999) / 1000
                again.text = if (s > 0) "Try again in %d:%02d".format(s / 60, s % 60) else "Try again"
                again.ready(s <= 0)
                if (s > 0) again.postDelayed(::tick, 1000)
            }
            if (reason == DENIED) tick()
        }
    }

    private fun confirm(c: Call) {
        sheet("Take over ${c.host}?", image = face(c.device, Look.USED)) {
            put(text("This disconnects the device that is connected now.", color = sub), 14)
            put(button("Cancel") { home() }, 22)
            put(button("Take over", danger, c::confirm), 12)
        }
    }

    private var guide: Dialog? = null
    private fun gestures() {
        val wide = landscape
        val labels = listOf("Move" to "One-finger drag", "Click" to "Tap once or twice", "Right-click" to "Two-finger tap",
            "Select text" to "Double-tap & drag", "Drag" to "Hold, then move", "Scroll" to "Two-finger slide",
            "Zoom" to "Pinch or spread", "Pan" to "Slide when zoomed", "Controls" to if (phoneOnItsSide) "Tap the side button" else "Tap the top button")
        sheet("Touch gestures", { dialog = null }, tips = true) {
            val tiles = List(9) { Gesture(this@Main,it).apply {
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                background = shape(0xff1b3857.toInt(),if (wide) 15 else 18)
                clipToOutline = true
            } }
            fun label(s: String, title: Boolean) = text(s.replace("-", "-\u200b")).apply {
                textSize = (if (title) 15f else 13f) - (if (wide) .5f else 0f)
                setTextColor(if (title) 0xfff3f6fc.toInt() else 0xffaab6c8.toInt())
                if (title) typeface = Typeface.DEFAULT_BOLD
                includeFontPadding = false
                minHeight = if (title) 20.dp else 17.dp
                gravity = if (wide) CENTER_VERTICAL else CENTER
            }
            repeat(3) { row ->
                val line = box(true).apply { gravity = TOP }
                repeat(3) { col ->
                    val i = row*3+col
                    if (col>0) line.put(Space(this@Main),width=if (wide) 16.dp else 10.dp)
                    line.put(box(wide).apply {
                        put(tiles[i],width=if (wide) 87.dp else MATCH_PARENT)
                        put(box().apply {
                            if (wide) setPadding(11.dp,0,0,0)
                            put(label(labels[i].first,true)); put(label(labels[i].second,false))
                        },if (wide) 0 else 7)
                    },width=0,weight=1f)
                }
                put(line,if (row==0) 14 else if (wide) 10 else 16)
            }
            put(button("Done") { dialog?.dismiss(); dialog = null }.apply {
                minHeight = if (wide) 42.dp else 48.dp
                textSize = 15.5f; typeface = Typeface.DEFAULT_BOLD; setTextColor(0xff0d1527.toInt())
                background = shape(Tone.HERE.of(true),15)
            },if (wide) 13 else 18)
            if (ValueAnimator.areAnimatorsEnabled()) doOnAttach {
                val ticker = ValueAnimator.ofFloat(0f,1f).apply {
                    duration = 3400
                    interpolator = null
                    repeatCount = ValueAnimator.INFINITE
                    addUpdateListener { frame -> tiles.forEach { tile ->
                        tile.phase = (frame.animatedFraction+1-tile.index*.04f)%1
                        tile.invalidate()
                    } }
                }
                doOnDetach { ticker.cancel() }
                ticker.start()
            }
        }
        guide = dialog
        guide?.setOnDismissListener { if (guide === it) guide = null }
    }

    private fun disconnect() {
        stream?.release()
        sheet("Disconnect?", { dialog = null }) {
            put(button("Keep streaming") { dialog?.dismiss(); dialog = null }, 18)
            put(button("Disconnect", danger) { home() }, 12)
        }
    }

    private fun progress(host: String) = page().run {
        gravity = CENTER_HORIZONTAL
        put(spinner(), 86, WRAP_CONTENT)
        put(text("Connecting…", 23, fg, true), 20, WRAP_CONTENT)
        put(text(host, 16, sub), 10, WRAP_CONTENT)
        put(button("Cancel", neutral) { home() }, 20, WRAP_CONTENT)
    }
    private fun spinner() = ProgressBar(this).apply { indeterminateTintList = ColorStateList.valueOf(blue) }

    private fun issue(reason: Int, host: String = "the computer", d: Device? = null) = when (reason) {
        1 -> if (installed != null) "Turn on Tailscale" to "Connect this $handheld to Tailscale, then try again."
            else "Get Tailscale" to "Lumen connects your devices through Tailscale. Install it on this $handheld and sign in."
        3 -> "Another session is open" to "End the other stream before connecting."
        4 -> "Connection blocked" to "The computer’s identity no longer matches, or access was revoked there. Check on the computer itself."
        DENIED -> "Pairing declined" to "It was declined on $host."
        5, 6 -> "Pairing didn’t finish" to "Unlock $host, then try again."
        7 -> "Display unavailable" to "Check the monitor there."
        8 -> "Pairing cancelled" to "Compare all six digits and confirm on both devices."
        9 -> "Pairing wasn’t saved" to "This $handheld couldn’t save the pairing securely. The computer kept its existing pairings."
        10 -> "Pairing stopped" to "The computer didn’t accept this request. Try again in a minute, or update Lumen there."
        11 -> "Pairing in progress" to "Finish or cancel pairing on the other device, then try again."
        12 -> "Computer offline" to "Check Tailscale there."
        13 -> "Pairing unconfirmed" to "The computer may have paired this $handheld. Use “Pair again” to restore access."
        14 -> "Video stopped" to "This $handheld couldn’t decode the video. Connect again."
        15 -> "Secure storage unavailable" to "Unlock your $handheld and try again."
        16 -> "Unsupported device" to "This $handheld can’t decode HEVC video at the computer’s resolution."
        17 -> "Disconnected on the other computer" to ""
        else -> "Device unreachable" to if (kind(d) == Kind.LAPTOP) "It may be asleep, locked or not shared." else "Check Lumen, Tailscale and sharing there."
    }

    /** This phone can't read what it has saved. */
    private fun problem() {
        editing = false
        devices = emptyList()
        val (title, message) = issue(15)
        page().apply {
            gravity = CENTER_HORIZONTAL
            put(ImageView(this@Main).apply {
                setImageDrawable(icon(this@Main, triangle, red, 29))
                background = shape(tone(0xffebeb, 0x412325), 22)
                pad(19, 19)
            }, 105, WRAP_CONTENT)
            put(text(title, 23, fg, true).apply { gravity = CENTER }, 17)
            put(text(message, 15, sub).apply { gravity = CENTER; pad(18, 0) }, 8)
            put(button("Try again") { home() }, 22, WRAP_CONTENT)
        }
    }
}
