package org.lumen

import android.app.Activity.RESULT_OK
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.NotificationManager.IMPORTANCE_HIGH
import android.app.NotificationManager.IMPORTANCE_LOW
import android.app.PendingIntent
import android.app.PendingIntent.FLAG_IMMUTABLE
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Context.RECEIVER_NOT_EXPORTED
import android.content.Intent
import android.content.Intent.FLAG_ACTIVITY_SINGLE_TOP
import android.content.IntentFilter
import android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION
import android.content.res.Configuration
import android.graphics.Rect
import android.hardware.display.DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR
import android.hardware.display.VirtualDisplay
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.os.Build.VERSION.SDK_INT
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.view.View
import android.view.WindowManager

/** Only for fingers on this phone. A viewer that controls it must not answer Lumen's own questions. */
internal fun View.local() {
    setAccessibilityDataSensitive(View.ACCESSIBILITY_DATA_SENSITIVE_YES)
    viewTreeObserver.addOnWindowFocusChangeListener { Main.shown?.focus(it) }
}

/**
 * This phone's screen, shared from Android's question until Stop, a locked screen or an error. One consent, one display.
 * Pictures and the lit screen exist only while a viewer is connected.
 */
class Share : Service() {
    companion object {
        /** Null while nothing is shared. */
        @Volatile var current: Share? = null
            private set
        /** From Android 16 on Android itself can keep a viewer's taps off Lumen's own buttons, from 17 on it always does. See [local]. */
        val offered get() = SDK_INT >= 36
        /** Whether the question about a device is on the screen, so that it needs no notice. */
        internal fun changed() = Main.shown?.shared() == true
        /** What the user has to know: why the last share ended by itself or never began, for example. */
        internal var trouble: String? = null
        internal const val FAILED = "Couldn’t share. Try again"
        internal const val UNREADABLE = "Key can’t be read"

        /** Android's question, with the whole screen already chosen. */
        fun question(context: Context): Intent = context.getSystemService(MediaProjectionManager::class.java)
            .createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())

        /** The device is out from now on. If that can't be stored it stays in the list, so its session at least has to end. */
        internal fun remove(context: Context, node: String, name: String) {
            try { current?.hosting?.remove(node) ?: Allowed(context).remove(node) } catch (_: Exception) {
                trouble = "Couldn’t remove $name. Is the storage full?"
                current?.end()
            }
        }

        fun start(context: Context, consent: Intent) {
            if (offered) context.startForegroundService(Intent(context, Share::class.java).putExtra("consent", consent))
        }
    }

    private val main = Handler(Looper.getMainLooper())
    private var projection: MediaProjection? = null
    private var display: VirtualDisplay? = null
    private var capture: Capture? = null
    private var hosting: Hosting? = null
    internal var remote: Viewer? = null
        private set
    internal var viewer: String? = null
        private set
    internal var request: Request? = null
        private set
    private var shown = Rect()
    private val screen get() = getSystemService(WindowManager::class.java).maximumWindowMetrics.bounds
    @Suppress("DEPRECATION") // Lumen has no window while another app is in front.
    private val lit by lazy { getSystemService(PowerManager::class.java).newWakeLock(PowerManager.SCREEN_BRIGHT_WAKE_LOCK, "lumen:share") }

    private val events = object : MediaProjection.Callback() {
        override fun onStop() = end()
        override fun onCapturedContentResize(width: Int, height: Int) {
            shown = Rect(0, 0, width, height)
            capture?.resize(width, height)
            controls()
        }
    }

    // Android ends a share when the phone locks, and that can be long after the screen went dark.
    private val dark = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) = end()
    }

    // While nobody watches, Android doesn't report a turn of the shared screen. The next viewer is told the shape first.
    override fun onConfigurationChanged(next: Configuration) {
        if (capture == null) {
            shown = screen
            hosting?.refresh()
        }
    }

    /** A viewer, the shape or the user's permission has come or gone. */
    internal fun controls() {
        Control.service?.active(viewer != null)
        hosting?.refresh()
    }

    internal fun shape() = fit(shown.width(), shown.height()).let { it.width to it.height }

    override fun onBind(intent: Intent?) = null

    override fun onStartCommand(intent: Intent?, flags: Int, id: Int): Int {
        val consent = intent?.getParcelableExtra("consent", Intent::class.java)
        if (consent == null || projection != null) { end(); return START_NOT_STICKY }
        trouble = null
        startForeground(2, notice(null), FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
        try {
            shown = screen
            val granted = getSystemService(MediaProjectionManager::class.java).getMediaProjection(RESULT_OK, consent)!!
            projection = granted
            granted.registerCallback(events, main)
            registerReceiver(dark, IntentFilter(Intent.ACTION_SCREEN_OFF), RECEIVER_NOT_EXPORTED)
            display = granted.createVirtualDisplay("Lumen", shown.width(), shown.height(), resources.displayMetrics.densityDpi,
                VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, null, null, null)
            hosting = Hosting(this)
            current = this
            changed()
        } catch (_: Exception) { end(FAILED) }
        return START_NOT_STICKY
    }

    /** A device wants to pair, or doesn't any more. */
    internal fun ask(next: Request?) {
        request = next
        val notices = getSystemService(NotificationManager::class.java)
        if (changed() || next == null) return notices.cancel(3)
        notices.createNotificationChannel(NotificationChannel("asks", "Pairing", IMPORTANCE_HIGH))
        // Public, because Android hides the text of other notices while the screen is shared. It ends when the phone is locked.
        notices.notify(3, Notification.Builder(this, "asks").setSmallIcon(R.drawable.notice).setContentIntent(open(FLAG_ACTIVITY_SINGLE_TOP))
            .setVisibility(Notification.VISIBILITY_PUBLIC).setContentTitle("${next.name} wants to control this $handheld").build())
    }

    /** For the request whose digits were on the screen, and no other. */
    internal fun answer(seen: Request, allow: Boolean) {
        if (seen !== request) return
        hosting?.answer(seen.number, allow)
        ask(null)
    }

    internal fun connected(viewer: Viewer, name: String) {
        disconnected()
        val shared = display ?: return viewer.close()
        shown = screen
        lit.acquire()
        remote = viewer
        this.viewer = name
        controls()
        capture = Capture(shared, shown.width(), shown.height(), viewer) { main.post { if (capture === it) end(FAILED) } }
        getSystemService(NotificationManager::class.java).notify(2, notice(name))
        changed()
    }

    internal fun disconnected() {
        val old = capture ?: return
        capture = null
        viewer = null
        remote = null
        controls()
        old.stop()
        lit.release()
        getSystemService(NotificationManager::class.java).notify(2, notice(null))
        changed()
    }

    /** Only this session, not a later one of the same device. It may come again, and sharing goes on. */
    internal fun disconnect(seen: Viewer) {
        if (remote !== seen) return
        seen.end()
        disconnected()
    }

    fun end() = end(null)

    internal fun end(why: String?) {
        if (why != null) trouble = why
        if (current === this) current = null
        hosting?.close()
        hosting = null
        disconnected()
        getSystemService(NotificationManager::class.java).cancel(3)
        display?.release()
        display = null
        projection?.run { unregisterCallback(events); unregisterReceiver(dark); stop() }
        projection = null
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
        changed()
    }

    override fun onDestroy() { end(); super.onDestroy() }

    // As from the home screen, so that a session in the background comes back and no second Lumen lies on top of it.
    // With FLAG_ACTIVITY_SINGLE_TOP Lumen also hears of the tap.
    private fun open(flags: Int = 0) = PendingIntent.getActivity(this, flags,
        packageManager.getLaunchIntentForPackage(packageName)!!.addFlags(flags), FLAG_IMMUTABLE)

    private fun notice(name: String?): Notification {
        getSystemService(NotificationManager::class.java).createNotificationChannel(NotificationChannel("share", "Sharing", IMPORTANCE_LOW))
        val stop = PendingIntent.getService(this, 1, Intent(this, Share::class.java), FLAG_IMMUTABLE)
        return Notification.Builder(this, "share").setSmallIcon(R.drawable.notice).setOngoing(true).setContentIntent(open())
            .setContentTitle(if (name == null) "Sharing your screen" else "$name is connected")
            .addAction(Notification.Action.Builder(null, "Stop", stop).build()).build()
    }
}
