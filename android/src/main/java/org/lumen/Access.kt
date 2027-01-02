package org.lumen

import android.app.KeyguardManager
import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkCapabilities.TRANSPORT_VPN
import android.net.RouteInfo
import android.os.ParcelFileDescriptor
import android.os.UserManager
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.system.Os
import android.system.OsConstants
import java.io.Closeable
import java.io.File
import java.net.InetAddress
import java.nio.ByteBuffer
import java.security.Key
import java.security.KeyStore
import java.security.MessageDigest
import java.util.HexFormat
import java.util.concurrent.atomic.AtomicBoolean
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.spec.GCMParameterSpec

/** What somebody types behind [before] as Tailscale writes it: "Anna's PC" is annas-pc there. Null if it's that already. Letter by letter it comes to the same. */
internal fun spelled(typed: CharSequence, before: Char? = null): String? = buildString {
    for (c in typed.toString().lowercase()) if (c.isWhitespace()) { if ((lastOrNull() ?: before) != '-') append('-') } else if (c !in "'’") append(c)
}.takeIf { it != typed.toString() }

fun validName(name: String): Boolean {
    val host = name.removeSuffix(".")
    val labels = host.split('.')
    return host.length in 1..253 && !host.endsWith(".local", ignoreCase = true) &&
        labels.all { it.length in 1..63 && it.matches(Regex("[a-zA-Z0-9-]+")) &&
            !it.startsWith('-') && !it.endsWith('-') } &&
        !labels.all { it.matches(Regex("[0-9]+|0[xX][a-fA-F0-9]+")) }
}

internal fun eligible(address: ByteArray): Boolean = when (address.size) {
    4 -> address[0].toInt() == 100 && address[1].toInt() in 64..127
    16 -> ByteBuffer.wrap(address).run {
        int == 0xfd7a115c.toInt() && short == 0xa1e0.toShort() && short.toInt() != 0xb1a
    }
    else -> false
}

// An Android VPN exclusion is an RTN_THROW route, even behind a default route.
internal fun included(matches: List<Pair<Int, Boolean>>): Boolean {
    val longest = matches.maxOfOrNull { it.first } ?: return false
    return matches.all { (prefix, allowed) -> prefix < longest || allowed }
}

private fun LinkProperties.covers(address: InetAddress) = !interfaceName.isNullOrEmpty() &&
    included(routes.filter { it.matches(address) }.map {
        it.destination.prefixLength to (it.type == RouteInfo.RTN_UNICAST && it.`interface` == interfaceName)
    })

class RouteFailure(val reason: Int) : Exception()

private inline fun <T : Any> available(check: () -> T?): T =
    try { check() } catch (_: Exception) { null } ?: throw RouteFailure(1)

class Route(context: Context, name: String, private val lost: () -> Unit) : Closeable {
    private val manager = available { context.getSystemService(ConnectivityManager::class.java) }
    val network = available {
        manager.activeNetwork?.takeIf { manager.getNetworkCapabilities(it)?.hasTransport(TRANSPORT_VPN) == true }
    }
    private val link = available { manager.getLinkProperties(network) }
    private val stale = AtomicBoolean()
    private val closed = AtomicBoolean()
    val local: ByteArray
    val remote: ByteArray

    private fun invalidate() {
        if (!stale.getAndSet(true) && !closed.get()) lost()
    }

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(n: Network) { if (n != network) invalidate() }
        override fun onLost(n: Network) { if (n == network) invalidate() }
        override fun onBlockedStatusChanged(n: Network, blocked: Boolean) { if (blocked) invalidate() }
        override fun onCapabilitiesChanged(n: Network, caps: NetworkCapabilities) {
            if (n != network || !caps.hasTransport(TRANSPORT_VPN)) invalidate()
        }
        override fun onLinkPropertiesChanged(n: Network, properties: LinkProperties) {
            if (n != network || properties != link) invalidate()
        }
    }

    init {
        if (!validName(name)) throw RouteFailure(2)
        val sources = link.linkAddresses.map { it.address }.filter { eligible(it.address) }
        if (sources.isEmpty() || link.privateDnsServerName != null ||
            link.dnsServers.isEmpty() || !link.dnsServers.all(link::covers))
            throw RouteFailure(1)
        available { manager.registerDefaultNetworkCallback(callback) }
        try {
            if (!valid()) throw RouteFailure(1)
            val answers = network.getAllByName(name)
            if (!valid()) throw RouteFailure(1)
            if (answers.any { !eligible(it.address) || it in sources }) throw RouteFailure(2)
            val target = answers.filter { peer -> sources.any { it.address.size == peer.address.size } }
                .minByOrNull { it.address.size }
                ?: throw RouteFailure(2)
            if (!link.covers(target)) throw RouteFailure(1)
            remote = target.address
            local = sources.first { it.address.size == remote.size }.address
        } catch (e: Exception) {
            close()
            throw (e as? RouteFailure ?: RouteFailure(2))
        }
    }

    fun valid(): Boolean {
        if (stale.get()) return false
        val live = try {
            manager.activeNetwork == network &&
                manager.getNetworkCapabilities(network)?.hasTransport(TRANSPORT_VPN) == true &&
                manager.getLinkProperties(network) == link
        } catch (_: Exception) { false }
        if (!live) invalidate()
        return !stale.get()
    }

    fun bind(fd: Int, protocol: Int): Int = try {
        check((protocol == 6 || protocol == 17) && valid())
        // fromFd duplicates the borrowed descriptor. Rust keeps its original.
        ParcelFileDescriptor.fromFd(fd).use { network.bindSocket(it.fileDescriptor) }
        if (valid()) 0 else -1
    } catch (_: Exception) { -1 }

    override fun close() {
        stale.set(true)
        if (!closed.getAndSet(true)) manager.unregisterNetworkCallback(callback)
    }
}

data class Device(val id: String, val name: String, val pending: Boolean)

private val recordLock = Any()
private class Record(val id: String, val name: String, var active: ByteArray, var staged: ByteArray)

private fun hostId(credentials: ByteArray): String {
    val data = ByteBuffer.wrap(credentials)
    repeat(2) {
        val size = data.int
        require(size in 1..data.remaining())
        data.position(data.position() + size)
    }
    require(data.int == data.remaining() && data.hasRemaining())
    val digest = MessageDigest.getInstance("SHA-256")
    digest.update(data)
    return HexFormat.of().formatHex(digest.digest())
}

private fun File.install(encrypted: ByteArray, previous: ByteArray?, allowed: () -> Boolean) {
    val dir = checkNotNull(parentFile)
    val temp = File(dir, "$name.new")
    fun replace(bytes: ByteArray) {
        temp.outputStream().use {
            it.write(bytes)
            it.fd.sync()
        }
        Os.rename(temp.path, path)
    }
    val fd = Os.open(dir.path, OsConstants.O_RDONLY, 0)
    try {
        replace(encrypted)
        try {
            Os.fsync(fd)
            check(allowed())
        } catch (failure: Exception) {
            // A failed save must leave the previous record visible, including pending state.
            if (previous != null) replace(previous) else Os.remove(path)
            Os.fsync(fd)
            throw failure
        }
    } finally {
        temp.delete()
        Os.close(fd)
    }
}

/** An AES key that never leaves the phone's Keystore and works only while the phone is unlocked. */
private fun secret(alias: String, create: Boolean): Key {
    val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
    return store.getKey(alias, null) ?: run {
        check(create && !store.containsAlias(alias))
        val purposes = KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        KeyGenerator.getInstance("AES", "AndroidKeyStore").apply {
            init(KeyGenParameterSpec.Builder(alias, purposes).setBlockModes("GCM")
                .setEncryptionPaddings("NoPadding").setUnlockedDeviceRequired(true).build())
        }.generateKey()
    }
}

/** One small encrypted file: this phone's own key as a host, or the devices that may open it. */
internal class Sealed(context: Context, private val name: String) {
    private val file = File(context.noBackupFilesDir, name)
    fun read(): ByteArray {
        if (!file.exists()) return byteArrayOf()
        val bytes = file.readBytes()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, secret("lumen.$name", false), GCMParameterSpec(128, bytes, 0, 12))
        return cipher.doFinal(bytes, 12, bytes.size - 12)
    }
    fun write(data: ByteArray) {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, secret("lumen.$name", !file.exists()))
        file.install(cipher.iv + cipher.doFinal(data), file.takeIf { it.exists() }?.readBytes()) { true }
    }
    fun delete() {
        file.delete()
        KeyStore.getInstance("AndroidKeyStore").apply { load(null) }.deleteEntry("lumen.$name")
    }
}

class Vault(private val context: Context, private val alias: String = "lumen.pairings") {
    fun all(): List<Device> = access { rows ->
        rows.map { Device(it.id, it.name, it.staged.isNotEmpty()) }
    }

    fun credentials(id: String): ByteArray = access { rows ->
        rows.single { it.id == id && it.staged.isEmpty() }.active.copyOf()
    }

    fun stage(name: String, id: String, credentials: ByteArray, replacing: String? = null,
              allowed: () -> Boolean = { true }) = access(true, allowed) { rows ->
        require(validName(name) && hostId(credentials) == id)
        val existing = rows.singleOrNull { it.id == id }
        require(existing?.id == replacing)
        val sameName = rows.singleOrNull { it.name.removeSuffix(".").equals(name.removeSuffix("."), true) }
        require(sameName === existing)
        if (existing == null) rows.add(Record(id, name, byteArrayOf(), credentials.copyOf()))
        else {
            existing.staged.fill(0)
            existing.staged = credentials.copyOf()
        }
        Unit
    }

    fun commit(id: String, credentials: ByteArray, allowed: () -> Boolean = { true }) = access(true, allowed) { rows ->
        val row = rows.single { it.id == id }
        require(row.staged.isNotEmpty() && row.staged.contentEquals(credentials))
        row.active.fill(0)
        row.active = row.staged
        row.staged = byteArrayOf()
    }

    fun forget(id: String) = access(true) { rows ->
        val row = rows.single { it.id == id }
        row.active.fill(0)
        row.staged.fill(0)
        rows.remove(row)
        Unit
    }

    private fun <T> access(write: Boolean = false, allowed: () -> Boolean = { true },
                           action: (MutableList<Record>) -> T): T = synchronized(recordLock) {
        check(context.getSystemService(UserManager::class.java)!!.isUserUnlocked)
        check(!context.getSystemService(KeyguardManager::class.java)!!.isDeviceLocked)
        val dir = context.noBackupFilesDir
        val file = File(dir, "pairings")
        val exists = file.name in checkNotNull(dir.list())
        val rows = mutableListOf<Record>()
        if (!exists && !write) return@synchronized action(rows)
        val key = secret(alias, !exists)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        try {
            val bytes = if (exists) file.readBytes() else null
            if (bytes != null) {
                cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, bytes, 0, 12))
                val plain = cipher.doFinal(bytes, 12, bytes.size - 12)
                try {
                    val data = ByteBuffer.wrap(plain)
                    fun field() = ByteArray(data.int).also { data.get(it) }
                    while (data.hasRemaining()) {
                        rows.add(Record(field().decodeToString(), field().decodeToString(), field(), field()))
                    }
                } finally { plain.fill(0) }
            }
            val result = action(rows)
            if (write) {
                cipher.init(Cipher.ENCRYPT_MODE, key)
                val size = rows.sumOf { 16 + it.id.length + it.name.length + it.active.size + it.staged.size }
                val data = ByteBuffer.allocate(size)
                try {
                    for (row in rows) {
                        for (field in listOf(row.id.encodeToByteArray(), row.name.encodeToByteArray(), row.active, row.staged))
                            data.putInt(field.size).put(field)
                    }
                    file.install(cipher.iv + cipher.doFinal(data.array()), bytes, allowed)
                } finally { data.array().fill(0) }
            }
            result
        } finally {
            for (row in rows) {
                row.active.fill(0)
                row.staged.fill(0)
            }
        }
    }
}
