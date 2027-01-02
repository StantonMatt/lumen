package org.lumen

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities.TRANSPORT_VPN
import android.net.NetworkRequest
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.SystemClock.elapsedRealtime
import android.os.SystemClock.uptimeMillis
import java.io.Closeable
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress
import java.net.NetworkInterface
import java.nio.ByteBuffer
import java.security.MessageDigest
import java.util.HexFormat
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit.SECONDS
import org.json.JSONArray
import org.json.JSONObject

/** Tailscale's tunnel as Android's last callback named it. Between two interfaces the index is zero for a moment. */
internal data class Tunnel(val network: Network, val address: InetAddress, val index: Int)

/** One of Android's networks. */
internal class Link(val vpn: Boolean, val index: Int, val addresses: List<InetAddress>)

/**
 * Null without a tunnel, or when another network carries the same address and could be mistaken for it. That is only a hint
 * of an attack: Android shows an app just the networks in use. What keeps foreign packets out is the wall in tailnet.rs.
 */
internal fun tunnel(links: Map<Network, Link>): Tunnel? {
    for ((network, link) in links) {
        val own = link.addresses.filter { eligible(it.address) }
        val address = own.firstOrNull { it is Inet4Address } ?: continue
        // Other VPNs use this IPv4 range as well. Only Tailscale adds an address from its own IPv6 range.
        if (link.vpn && own.any { it is Inet6Address } && links.values.count { address in it.addresses } == 1)
            return Tunnel(network, address, link.index)
    }
    return null
}

private fun ConnectivityManager.link(network: Network, p: LinkProperties) =
    Link(getNetworkCapabilities(network)?.hasTransport(TRANSPORT_VPN) == true,
        p.interfaceName?.let { runCatching { NetworkInterface.getByName(it) }.getOrNull() }?.index ?: 0,
        p.linkAddresses.map { it.address })

/** Whether there is a tunnel right now. For a tap, before Android asks anything. */
@Suppress("DEPRECATION") // The callbacks come too late for that.
internal fun ConnectivityManager.tailnet() =
    tunnel(allNetworks.mapNotNull { n -> getLinkProperties(n)?.let { n to link(n, it) } }.toMap()) != null

/** Another device wants in. Its name comes from Tailscale's DNS and proves nothing. Only the same digits on its screen do. */
internal class Request(val number: Int, val code: String, val name: String, val until: Long)

/**
 * Listens for this phone's viewers while the screen is shared, and only in Tailscale's tunnel. Ends the share when the
 * tunnel goes, changes its address, or another network claims that address.
 */
internal class Hosting(private val share: Share) : HostCallbacks, Closeable {
    companion object {
        /** Only what belongs to this phone as a host. The computers it opens itself stay paired. */
        fun reset(context: Context) {
            check(Share.current == null) // A running host would write its list again.
            Allowed(context).reset()
            Sealed(context, "host-identity").delete()
            context.getSharedPreferences("laptops", Context.MODE_PRIVATE).edit().remove("this phone").apply()
        }
    }

    private val main = Handler(Looper.getMainLooper())
    private val manager = share.getSystemService(ConnectivityManager::class.java)
    private val identity = Sealed(share, "host-identity")
    private val allowed = Allowed(share)
    private val links = LinkedHashMap<Network, LinkProperties>()
    @Volatile private var tunnel: Tunnel? = null
    private var handle = 0L
    @Volatile private var closed = false
    private var whole = uptimeMillis()
    private var gone = 0
    // Tailscale's names of all allowed devices and of those that asked. The host knows only addresses.
    private val names = ConcurrentHashMap<String, String>()

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onLinkPropertiesChanged(n: Network, p: LinkProperties) { links[n] = p; moved() }
        override fun onLost(n: Network) { links.remove(n); moved() }
    }

    // Android doesn't say when a tunnel is replaced by one of the same name, nor that there is none.
    private val watch = object : Runnable {
        override fun run() { if (!closed) { moved(); main.postDelayed(this, 1000) } }
    }

    init {
        manager.registerNetworkCallback(NetworkRequest.Builder().clearCapabilities().build(), callback, main)
        main.postDelayed(watch, 1000)
    }

    private fun moved() {
        if (closed) return
        val before = tunnel
        val now = tunnel(links.mapValues { (network, p) -> manager.link(network, p) })
        tunnel = now
        if (now != null && now.index > 0) whole = uptimeMillis()
        when {
            before != null && (now?.network != before.network || now.address != before.address) -> share.end("Tailscale disconnected")
            // Before the first tunnel and between two interfaces it waits a little. The wall lets nothing in meanwhile.
            uptimeMillis() > whole + 5000 -> share.end("Tailscale is off")
            now == null || handle == 0L && now.index == 0 -> Unit
            handle == 0L -> open(now)
            now.index != before?.index -> if (!Host.tunnel(handle, now.index)) share.end(Share.FAILED)
        }
    }

    /** The landscape that the other devices see for this phone comes from its certificate. Drawing it must not open the key. */
    private fun remember(identity: ByteArray) {
        if (identity.size <= 4) return
        val size = ByteBuffer.wrap(identity).int
        val id = MessageDigest.getInstance("SHA-256").apply { update(identity, 4, size) }.digest()
        share.getSharedPreferences("laptops", Context.MODE_PRIVATE).edit().putString("this phone", HexFormat.of().formatHex(id)).apply()
    }

    private fun open(t: Tunnel) {
        try {
            val key = identity.read()
            try {
                remember(key)
                val (width, height) = share.shape()
                names.putAll(allowed.all())
                handle = Host.start(t.address.address, t.index, width, height, Control.service != null, key, allowed.read(), this)
            } finally { key.fill(0) }
        } catch (_: Exception) { return share.end(Share.UNREADABLE) }
        if (handle == 0L) share.end(Share.FAILED)
    }

    /** Before the next viewer: the phone was turned, or control was allowed or taken away. */
    fun refresh() {
        val (width, height) = share.shape()
        if (handle != 0L) Host.shape(handle, width, height, Control.service != null)
    }

    fun answer(request: Int, allow: Boolean) { if (handle != 0L) Host.answer(handle, request, allow) }

    /** The host ends the device's session and forgets it. It takes each removal only once. */
    fun remove(node: String) { if (allowed.remove(node) && handle != 0L) Host.remove(handle, node) }

    override fun close() {
        closed = true
        manager.unregisterNetworkCallback(callback)
        val old = handle
        handle = 0L
        // Joins the worker, and the worker may be waiting for the capture.
        if (old != 0L) Executors.newSingleThreadExecutor().apply { execute { Host.stop(old) }; shutdown() }
    }

    // From here on the host's worker calls.
    override fun bind(fd: Int, protocol: Int): Int = try {
        ParcelFileDescriptor.fromFd(fd).use { tunnel!!.network.bindSocket(it.fileDescriptor) }
        0
    } catch (_: Exception) { -1 }

    override fun event(kind: Int, seq: Int, bytes: ByteArray): Int {
        when (kind) {
            1, 2 -> try {
                check(!closed) // An old host must not change the list under a new one.
                if (kind == 1) { identity.write(bytes); remember(bytes) } else allowed.write(bytes, names)
                main.post { Share.changed() }
            } catch (_: Exception) { return -1 } finally { bytes.fill(0) }
            3 -> {
                val code = bytes.decodeToString(0, 6)
                val until = elapsedRealtime() + bytes[7] * 1000L
                val address = bytes.decodeToString(8)
                // The question must not wait for a slow answer.
                CompletableFuture.supplyAsync { InetAddress.getByName(address).canonicalHostName }
                    .completeOnTimeout(address, 1, SECONDS).exceptionally { address }.thenAccept { full ->
                        val node = address.replace('.', 'x')
                        // Without an answer the name from the last time stays.
                        if (full == address) names.putIfAbsent(node, address) else names[node] = full.substringBefore('.')
                        main.post { if (!closed && seq > gone) share.ask(Request(seq, code, names[node]!!, until)) }
                    }
            }
            4 -> main.post { gone = seq; share.ask(null) }
            6 -> main.post { if (!closed) share.end(Share.FAILED) }
            8 -> main.post { if (!closed) share.disconnected() }
            9 -> {
                fun arg(i: Int) = (bytes[i].toInt() and 255 shl 8) or (bytes[i + 1].toInt() and 255)
                return Control.service?.input(seq, arg(0), arg(2), arg(4)) ?: 0
            }
        }
        return 0
    }

    override fun connected(media: Long, node: ByteArray) {
        val name = names[node.decodeToString()].orEmpty()
        main.post { if (closed) Host.release(media) else share.connected(Remote(media), name) }
    }

    /** One viewer's end of the capture. */
    private class Remote(private val media: Long) : Viewer {
        override fun budget() = Host.budget(media)
        override fun send(picture: ByteBuffer, key: Boolean) = Host.send(media, picture, picture.remaining(), key)
        override fun waiting(overdue: Boolean) = Host.waiting(media, overdue)
        override fun turned() = Host.turned(media)
        override fun end() = Host.end(media)
        override fun close() = Host.release(media)
    }
}

/**
 * The devices that may open this phone, as the host writes them but with Tailscale's names. A removal is stored at the tap,
 * even if the host never gets to it.
 */
internal class Allowed(context: Context, file: String = "host-grants") {
    private companion object {
        val lock = Any()
        // Stored already, but the running host may not know it yet and still write its old list.
        val removed = mutableSetOf<String>()
    }
    private val list = Sealed(context, file)

    private fun rows(bytes: ByteArray = list.read()): Map<String, JSONObject> {
        if (bytes.isEmpty()) return emptyMap()
        val devices = JSONObject(bytes.decodeToString()).getJSONArray("devices")
        return List(devices.length(), devices::getJSONObject).associateBy { it.getString("node") }
    }

    private fun store(rows: Map<String, JSONObject>) =
        list.write(JSONObject().put("devices", JSONArray(rows.values)).toString().encodeToByteArray())

    /** For a host that begins with this list. */
    fun read(): ByteArray = synchronized(lock) { removed.clear(); list.read() }

    /** From the host. */
    fun write(bytes: ByteArray, names: Map<String, String>) = synchronized(lock) {
        val rows = rows(bytes)
        removed.retainAll(rows.keys)
        for ((node, row) in rows) names[node]?.let { row.put("name", it) }
        store(rows - removed)
    }

    /** False when the device is gone already. Throws when that can't be stored. */
    fun remove(node: String): Boolean = synchronized(lock) {
        val rows = rows()
        if (node !in rows) return false
        store(rows - node)
        removed.add(node)
    }

    fun all(): Map<String, String> = synchronized(lock) { rows().mapValues { it.value.getString("name") } }

    fun reset() = synchronized(lock) { list.delete() }
}
