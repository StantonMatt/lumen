package org.lumen

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.ContextWrapper
import android.content.Intent
import android.net.Uri
import android.os.PersistableBundle
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.nio.ByteBuffer
import java.nio.file.Files
import java.security.KeyStore
import java.security.MessageDigest
import java.util.HexFormat
import org.junit.Assert.*
import org.junit.Test

class VaultTest {
    private fun grant(pin: Byte, key: Byte) = ByteBuffer.allocate(15)
        .putInt(1).put(1).putInt(1).put(key).putInt(1).put(pin).array()
    private fun id(pin: Byte) = HexFormat.of().formatHex(
        MessageDigest.getInstance("SHA-256").digest(byteArrayOf(pin)))

    @Test fun pendingAndActiveStayDistinctAcrossFailuresAndReopens() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext
        val dir = Files.createTempDirectory(app.cacheDir.toPath(), "vault-test").toFile()
        val context = object : ContextWrapper(app) {
            override fun getNoBackupFilesDir(): File = dir
        }
        val vault = Vault(context, dir.name)
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        val a = id(1)
        val b = id(2)
        val first = grant(1, 4)
        val next = grant(1, 5)
        val other = grant(2, 6)
        try {
            vault.stage("studio", a, first)
            assertEquals(listOf(Device(a, "studio", true)), Vault(context, dir.name).all())
            assertThrows(Exception::class.java) { vault.credentials(a) }
            assertThrows(Exception::class.java) { vault.stage("studio", a, next) }
            assertThrows(Exception::class.java) { vault.commit(a, next) }
            assertThrows(Exception::class.java) { vault.commit(a, first) { false } }
            assertEquals(listOf(Device(a, "studio", true)), Vault(context, dir.name).all())
            assertThrows(Exception::class.java) { vault.credentials(a) }
            vault.commit(a, first)
            assertThrows(Exception::class.java) { vault.stage("STUDIO.", b, other) }
            assertThrows(Exception::class.java) { vault.stage("studio", a, other, a) }
            assertThrows(Exception::class.java) { vault.stage("studio", b, other, a) }
            vault.stage("laptop", b, other)
            vault.commit(b, other)
            val blocker = File(dir, "pairings.new")
            assertTrue(blocker.mkdir())
            assertThrows(Exception::class.java) { vault.stage("studio", a, next, a) }
            assertArrayEquals(first, vault.credentials(a))
            assertThrows(Exception::class.java) { vault.stage("studio", a, next, a) { false } }
            assertArrayEquals(first, vault.credentials(a))
            vault.stage("studio", a, next, a)
            assertTrue(blocker.mkdir())
            assertThrows(Exception::class.java) { vault.commit(a, next) }
            assertThrows(Exception::class.java) { vault.credentials(a) }
            assertArrayEquals(other, vault.credentials(b))
            vault.stage("studio", a, first, a)
            assertThrows(Exception::class.java) { vault.commit(a, next) }
            vault.commit(a, first)
            vault.forget(b)
            assertEquals(listOf(Device(a, "studio", false)), vault.all())
            assertArrayEquals(first, vault.credentials(a))
            val file = File(dir, "pairings")
            val saved = file.readBytes()
            file.writeBytes(saved.copyOf(saved.size - 1))
            assertThrows(Exception::class.java) { vault.all() }
            file.writeBytes(saved)
            vault.forget(a)
            assertTrue(vault.all().isEmpty())
            store.deleteEntry(dir.name)
            assertThrows(Exception::class.java) { vault.all() }
            assertThrows(Exception::class.java) { vault.stage("other", b, other) }
        } finally {
            store.deleteEntry(dir.name)
            dir.deleteRecursively()
        }
    }
}

class ClipsTest {
    private val runner = InstrumentationRegistry.getInstrumentation()

    @Test fun onlyFreshPlainTextLeavesThePhone() {
        val app = runner.startActivitySync(Intent(runner.targetContext,Main::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        while (!app.hasWindowFocus()) Thread.sleep(20)
        val board = app.getSystemService(ClipboardManager::class.java)
        val sent = mutableListOf<String>()
        fun main(work: () -> Unit) { runner.runOnMainSync(work); Thread.sleep(80); runner.waitForIdleSync() }
        lateinit var clips: Clips
        main { board.setPrimaryClip(ClipData.newPlainText("","before")) }
        var swap: ClipData? = null // Copied after Lumen looked at the marks, before it reads the text.
        main { clips = Clips(app,{ swap?.let(it::setPrimaryClip); swap = null; it.primaryClip }) { sent.add(it.decodeToString()) } }
        main { clips.poll() }
        main { board.setPrimaryClip(ClipData.newPlainText("","ñ 1")) }
        val secret = ClipData.newPlainText("","secret").apply {
            description.extras = PersistableBundle().apply { putBoolean(ClipDescription.EXTRA_IS_SENSITIVE,true) } }
        main { board.setPrimaryClip(secret) }
        main { assertFalse(clips.paste("secret")) }
        main { swap = secret; board.setPrimaryClip(ClipData.newPlainText("","harmless")) }
        assertNull(swap)
        main { board.setPrimaryClip(ClipData.newPlainText("","harmless")); swap = secret; assertFalse(clips.paste("secret")) }
        assertEquals(listOf("ñ 1"),sent)
        main { swap = ClipData.newPlainText("","newer"); board.setPrimaryClip(ClipData.newPlainText("","older")) }
        assertEquals(listOf("ñ 1","newer"),sent)
        sent.remove("newer")
        main { clips.take("from the desktop"); clips.poll() }
        assertEquals("from the desktop",board.primaryClip!!.getItemAt(0).text)
        main { board.setPrimaryClip(ClipData.newRawUri("",Uri.parse("content://x"))) }
        assertEquals(listOf("ñ 1"),sent)
        main { board.setPrimaryClip(ClipData.newPlainText("","again")) }
        main { assertTrue(clips.paste("again")); assertFalse(clips.paste("typed")); clips.close() }
        main { board.setPrimaryClip(ClipData.newPlainText("","after")) }
        assertEquals(listOf("ñ 1","again","again"),sent)
        app.finish()
    }
}
