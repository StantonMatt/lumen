package org.lumen

import android.net.Network
import android.os.Build
import android.os.ParcelFileDescriptor.AutoCloseInputStream
import android.os.ParcelFileDescriptor.AutoCloseOutputStream
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test
import java.net.InetAddress

/** Only what comes in on Tailscale's tunnel may reach Lumen. Android's own rule for that is missing at almost every reconnect. */
class WallTest {
    private val phone = "100.101.102.103"
    private val attacker = "nsenter -t $(cat /data/local/tmp/wall) -n --"

    private fun root(script: String): String {
        val (output, input) = InstrumentationRegistry.getInstrumentation().uiAutomation.executeShellCommandRw("su 0 sh")
        AutoCloseOutputStream(input).use { it.write(script.toByteArray()) }
        return AutoCloseInputStream(output).use { it.readBytes().decodeToString().trim() }
    }

    private fun index(name: String) = root("cat /sys/class/net/$name/ifindex").toInt()

    /** What gets through of 40 datagrams and 5 connections that say nothing. */
    private fun attack(): Pair<Int, Int> {
        fun dropped() = root("grep :C35B /proc/net/udp").split(" ").last().toInt()
        val before = dropped()
        root("for i in $(seq 40); do echo x | $attacker nc -u -q1 -s 100.64.9.9 $phone 50011 & done; wait")
        val open = root("""for i in 1 2 3 4 5; do
            (sleep 0.6 | $attacker nc -s 100.64.9.9 $phone 50011) >/dev/null 2>&1 &
            sleep 0.3; $attacker ss -tnH state established; wait; done""")
        return 40 - (dropped() - before) to open.lines().count { phone in it }
    }

    /**
     * An attacker on the same Wi-Fi: another interface, a source address that looks like Tailscale, and it even sees the
     * answers. Only the emulator has root for this. A real phone never listens here.
     */
    @Test fun anAttackerOnTheSameWifiIsShutOut() {
        assumeTrue(Build.HARDWARE == "ranchu" && root("id -u") == "0")
        val clean = "ip link del tun9; ip link del lan9; ip rule del pref 9; kill $(cat /data/local/tmp/wall)"
        root("""($clean) 2>/dev/null
            ip link add tun9 type dummy; ip addr add $phone/32 dev tun9; ip link set tun9 up
            ip link add lan9 type veth peer name atk9; ip link set lan9 up
            ip rule add to 100.64.9.9 lookup 999 pref 9; ip route add 100.64.9.9 dev lan9 table 999
            unshare -n sleep 300 </dev/null >/dev/null 2>&1 & echo $! >/data/local/tmp/wall; sleep 0.3
            ip link set atk9 netns $(cat /data/local/tmp/wall)
            $attacker sh -c 'ip addr add 100.64.9.9/32 dev atk9; ip link set atk9 up; ip route add $phone dev atk9'""")
        val host = Host.start(InetAddress.getByName(phone).address, index("tun9"), 100, 100, false, ByteArray(0), ByteArray(0),
            object : HostCallbacks {
                override fun bind(fd: Int, protocol: Int) = 0
                override fun event(kind: Int, seq: Int, bytes: ByteArray) = 0
                override fun connected(media: Long, node: ByteArray) = Host.release(media)
            })
        try {
            for (i in 1..50) if (root("grep :C35B /proc/net/udp").isEmpty()) Thread.sleep(100)
            assertEquals("through the wall", 0 to 0, attack())
            // The same attack on the same open port. Only the wall now takes this interface for the tunnel.
            assertTrue(Host.tunnel(host, index("lan9")))
            assertEquals("without the wall", 40 to 5, attack())
        } finally {
            Host.stop(host)
            root(clean)
        }
    }

    @Test fun onlyAnUnmistakableTunnelCounts() {
        val (wifi, vpn) = List(2) { Network.fromNetworkHandle((101L + it shl 32) or 0xcafed00d) }
        fun link(vpn: Boolean, index: Int, vararg addresses: String) = Link(vpn, index, addresses.map(InetAddress::getByName))
        val home = link(false, 3, "192.168.1.5")
        val tail = link(true, 7, "fd7a:115c:a1e0::1", phone)
        assertEquals(Tunnel(vpn, InetAddress.getByName(phone), 7), tunnel(mapOf(wifi to home, vpn to tail)))
        val between = link(true, 0, "fd7a:115c:a1e0::1", phone)
        assertEquals("one interface gone, the next not there yet", 0, tunnel(mapOf(vpn to between))!!.index)
        for ((why, links) in mapOf(
            "no tunnel" to mapOf(wifi to home),
            "Tailscale's address on Wi-Fi" to mapOf(wifi to link(false, 3, phone)),
            "both have it" to mapOf(wifi to link(false, 3, "192.168.1.5", phone), vpn to tail),
            "another VPN" to mapOf(vpn to link(true, 7, "10.8.0.2")),
            "another VPN in the same range" to mapOf(vpn to link(true, 7, "fd00::1", phone)),
            "only IPv6" to mapOf(vpn to link(true, 7, "fd7a:115c:a1e0::1")))) assertNull(why, tunnel(links))
    }

    @Test fun aRemovedDeviceStaysOut() {
        val app = InstrumentationRegistry.getInstrumentation().targetContext
        val list = Allowed(app, "test-grants")
        fun write(vararg nodes: String) {
            val rows = nodes.joinToString(",") { "{\"ip\":\"100.64.0.1\",\"node\":\"$it\",\"name\":\"100.64.0.1\",\"certificate\":[7]}" }
            list.write("{\"devices\":[$rows]}".encodeToByteArray(), nodes.associateWith { "name of $it" })
        }
        fun shows(why: String, vararg nodes: String) = assertEquals(why, nodes.associateWith { "name of $it" }, list.all())
        try {
            write("mac", "old")
            assertTrue(list.remove("old"))
            shows("stored at the tap", "mac")
            // The host hasn't got to it yet and still writes its old list.
            write("mac", "old", "new")
            shows("still out", "mac", "new")
            write("mac")
            assertFalse("a late second tap changes nothing", list.remove("old"))
            write("mac", "old")
            shows("allowed again", "mac", "old")
            // This time the host never gets to it.
            list.remove("old")
            assertFalse("the next host", "old" in list.read().decodeToString())
            write("mac", "old")
            shows("allowed again by the next host", "mac", "old")
            // Nothing can be stored, as on a full phone.
            app.noBackupFilesDir.setWritable(false)
            try { assertThrows(Exception::class.java) { list.remove("old") } } finally { app.noBackupFilesDir.setWritable(true) }
            shows("not reported as done", "mac", "old")
        } finally { list.reset() }
    }
}
