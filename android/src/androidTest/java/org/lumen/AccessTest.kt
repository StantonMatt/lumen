package org.lumen

import android.content.ContextWrapper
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
