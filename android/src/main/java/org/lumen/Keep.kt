package org.lumen

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.PowerManager
import android.widget.RemoteViews

/** While another app is in front: a quiet notification, and the processor awake so that the connection stays. */
class Keep : Service() {
    companion object {
        const val LIMIT = 5 * 60_000L
        private var now: Keep? = null
        private var end: (() -> Unit)? = null

        /** Throws if Android doesn't allow it any more. */
        fun start(app: Context, name: String, end: () -> Unit) {
            app.startForegroundService(Intent(app, Keep::class.java).putExtra("name", name))
            this.end = end
        }
        // Android ends the app if a service stops before it has shown its notification.
        fun stop() { end = null; now?.stopSelf() }
    }
    private val awake by lazy { getSystemService(PowerManager::class.java)!!.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "lumen:session")
        .apply { setReferenceCounted(false) } }

    override fun onBind(intent: Intent?) = null
    override fun onStartCommand(intent: Intent, flags: Int, id: Int): Int {
        val name = intent.getStringExtra("name")
        if (name == null) end?.invoke() else {
            getSystemService(NotificationManager::class.java)!!.createNotificationChannel(
                NotificationChannel("session", "Session in the background", NotificationManager.IMPORTANCE_LOW))
            val open = PendingIntent.getActivity(this, 0, packageManager.getLaunchIntentForPackage(packageName), PendingIntent.FLAG_IMMUTABLE)
            val stop = PendingIntent.getService(this, 0, Intent(this, Keep::class.java), PendingIntent.FLAG_IMMUTABLE)
            val row = RemoteViews(packageName, R.layout.notice)
            row.setTextViewText(R.id.title, "Connected to $name")
            row.setOnClickPendingIntent(R.id.stop, stop)
            startForeground(1, Notification.Builder(this, "session").setSmallIcon(R.drawable.notice)
                .setContentTitle("Connected to $name").setContentIntent(open).setOngoing(true)
                .setVisibility(Notification.VISIBILITY_PRIVATE)
                .setStyle(Notification.DecoratedCustomViewStyle()).setCustomContentView(row).build(),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
            awake.acquire(LIMIT + 10_000)
            now = this
            if (end == null) stopSelf()
        }
        return START_NOT_STICKY
    }
    override fun onTaskRemoved(intent: Intent?) { end?.invoke() }
    override fun onDestroy() { now = null; if (awake.isHeld) awake.release() }
}
