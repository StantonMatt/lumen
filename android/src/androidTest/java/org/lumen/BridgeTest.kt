package org.lumen

import android.os.SystemClock
import android.net.TrafficStats
import android.os.Process
import android.util.Log
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.util.concurrent.CountDownLatch
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class BridgeTest : Callbacks {
    private val done = CountDownLatch(1)
    private var worker: Thread? = null
    private var status = -1

    override fun bind(fd: Int, protocol: Int): Int {
        if (fd >= 0 && protocol == 6) worker = Thread.currentThread()
        error("Reject before connect")
    }

    override fun event(kind: Int, seq: Int, bytes: ByteArray): Int {
        if (kind == 12 && bytes.isEmpty() && Thread.currentThread() === worker) status = seq
        done.countDown()
        return 0
    }

    private fun <T> onMain(call: () -> T) = FutureTask { call() }.also {
        InstrumentationRegistry.getInstrumentation().runOnMainSync(it)
    }.get()

    private fun find(remote: ByteArray = byteArrayOf(100, 64, 0, 2)) = onMain {
        Native.start(5, "fixture.test", byteArrayOf(100, 64, 0, 1), remote, byteArrayOf(), byteArrayOf(), this)
    }

    @Test fun bindingExceptionFailsClosedAndStillDeliversStatus() {
        assertEquals(0L, find(ByteArray(16)))
        assertEquals(0L, find(byteArrayOf(127, 0, 0, 1)))
        val handle = find()
        try {
            assertNotEquals(0L, handle)
            assertTrue(done.await(3, TimeUnit.SECONDS))
            assertNotSame(onMain { Thread.currentThread() }, worker)
            assertEquals(1, status)
            assertTrue(onMain { Native.send(handle, 5, 0, 0, 0) } < 0)
        } finally { Native.stop(handle) }
    }

    @Test fun silentOutputHasOnlyDeviceTiming() {
        val handle = find()
        try {
            assertTrue(onMain { Native.audio(handle) })
            val deadline = SystemClock.elapsedRealtime() + 5000
            var delays: DoubleArray
            do {
                SystemClock.sleep(20)
                delays = onMain { Native.delays(handle) }
            } while (delays[1] == 0.0 && SystemClock.elapsedRealtime() < deadline)
            assertEquals(0.0, delays[0], 0.0)
            assertTrue(delays[1] > 0 && delays[1] <= 0.5)
        } finally { Native.stop(handle) }
    }

    // Opt in only on the isolated emulator, with the synthetic fixture paired.
    @Test fun fixtureNetworkAndAudibleDelay() {
        val mode = InstrumentationRegistry.getArguments().getString("fixture")
        org.junit.Assume.assumeTrue(mode != null)
        check(android.os.Build.HARDWARE in setOf("ranchu", "goldfish"))
        val app = InstrumentationRegistry.getInstrumentation().targetContext
        val name = when (mode) {
            "outside", "absent" -> "$mode.test"
            "six" -> "six.test"
            else -> "studio.test"
        }
        val lost = CountDownLatch(1)
        fun sent() = TrafficStats.getUidTxBytes(Process.myUid()).also { check(it >= 0) }
        if (mode in listOf("excluded", "app", "absent", "outside", "off")) {
            // TrafficStats caches counters. Let earlier fixture traffic drain before sampling.
            SystemClock.sleep(2500)
            val before = sent()
            val error = assertThrows(RouteFailure::class.java) {
                Route(app, name) { lost.countDown() }.use { fail("Unexpected path") }
            }
            assertEquals(if (mode == "absent" || mode == "outside") 2 else 1, error.reason)
            SystemClock.sleep(2500)
            val tx = sent() - before
            Log.i("Fixture", "$mode reason=${error.reason} uidTx=$tx")
            // The isolated IPv4 resolver receives exactly one UDP A query if the app is on the VPN.
            assertEquals(if (mode == "off" || mode == "app") 0L else 46L + name.length, tx)
            return
        }
        val row = Vault(app).all().single { it.name == name && !it.pending }
        Route(app, name) { lost.countDown() }.use { path ->
            val family = if (mode == "six") "fd7a:115c:a1e0:77::" else "100.127.251."
            assertArrayEquals(android.net.InetAddresses.parseNumericAddress(family + "1").address, path.remote)
            assertArrayEquals(android.net.InetAddresses.parseNumericAddress(family + "2").address, path.local)
            val admitted = CountDownLatch(1)
            val callbacks = object : Callbacks {
                override fun bind(fd: Int, protocol: Int) = if (protocol == 17) path.bind(fd, protocol) else -1
                override fun event(kind: Int, seq: Int, bytes: ByteArray): Int {
                    if (kind == 3) admitted.countDown()
                    return if (kind == 4) -1 else 0
                }
            }
            val key = Vault(app).credentials(row.id)
            val handle = try {
                onMain { Native.start(3, name, path.local, path.remote, key, byteArrayOf(), callbacks) }
            } finally { key.fill(0) }
            assertNotEquals(0L, handle)
            try {
                assertTrue(admitted.await(6, TimeUnit.SECONDS))
                assertTrue(onMain { Native.audio(handle) })
                val until = SystemClock.elapsedRealtime() + 5000
                var samples = 0
                while (samples < 10 && SystemClock.elapsedRealtime() < until) {
                    SystemClock.sleep(20)
                    val (core, hardware) = onMain { Native.delays(handle) }
                    if (core > 0 && hardware > 0) {
                        assertTrue(core <= 0.3 && hardware <= 0.5)
                        if (++samples == 10) Log.i("Fixture", "$mode audible=$core device=$hardware")
                    }
                }
                assertEquals(10, samples)
                if (mode == "loss") {
                    Log.i("Fixture", "ready for synthetic network loss")
                    assertTrue(lost.await(20, TimeUnit.SECONDS))
                    assertFalse(path.valid())
                } else assertTrue(path.valid())
            } finally { Native.stop(handle) }
        }
    }
}
