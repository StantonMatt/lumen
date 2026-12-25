package org.lumen

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipDescription.EXTRA_IS_SENSITIVE
import android.content.ClipboardManager
import android.content.Context

private const val FROM_DESKTOP = "Lumen"

/** Plain text copied on the phone during the session, for the desktop. Nothing marked sensitive and nothing older. */
internal class Clips(context: Context, private val read: (ClipboardManager) -> ClipData? = { it.primaryClip },
                     private val send: (ByteArray) -> Boolean) : ClipboardManager.OnPrimaryClipChangedListener {
    private val board = context.getSystemService(ClipboardManager::class.java)!!
    private var seen = System.currentTimeMillis()

    init { board.addPrimaryClipChangedListener(this) }
    fun close() = board.removePrimaryClipChangedListener(this)
    override fun onPrimaryClipChanged() = poll()

    private fun open(about: ClipDescription?) =
        about != null && about.hasMimeType("text/*") && about.extras?.getBoolean(EXTRA_IS_SENSITIVE) != true

    // Android shows a note when an app reads the text, so the marks are looked at alone first. Another clip can arrive
    // in between. Only the marks and time that belong to the text itself count.
    private fun clip() = if (open(board.primaryClipDescription)) read(board)?.takeIf { open(it.description) } else null

    private fun text(clip: ClipData?) = clip?.takeIf { it.itemCount == 1 }?.getItemAt(0)
        ?.takeIf { it.uri == null && it.intent == null }?.text?.toString()

    fun poll() {
        val about = board.primaryClipDescription ?: return
        val time = about.timestamp
        if (time <= seen || about.label == FROM_DESKTOP) return
        val clip = clip()
        seen = clip?.description?.timestamp ?: time
        text(clip)?.let { send(it.encodeToByteArray()) }
    }

    /** Put the desktop's text on the phone. It doesn't go back as a copy made here. */
    fun take(text: String) = board.setPrimaryClip(ClipData.newPlainText(FROM_DESKTOP, text))

    /** Send what the user just pasted with the phone's keyboard, if that is what this text is. */
    fun paste(text: String) = text(clip()) == text && send(text.encodeToByteArray())
}
