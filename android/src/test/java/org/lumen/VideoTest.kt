package org.lumen

import org.junit.Assert.*
import org.junit.Test

class VideoTest {
    private var audio = doubleArrayOf(0.2, 0.2)
    private val dropped = mutableListOf<Int>()
    private val queue = Watching<Int>(7.0, { audio }) { dropped.add(it) }

    @Test fun targetBoundsAndFreshness() {
        fun goal(playout: Double = 0.06, device: Double = 0.14, path: Double = 0.01,
                 measured: Double = 9.99): Double {
            val q = Watching<Int>(7.0, { doubleArrayOf(playout, device) }) {}
            q.presented(measured, measured - path, 0.0)
            assertNull(q.target(9.999))
            return q.target(10.0)!!
        }
        assertEquals(0.19, goal(), 1e-9)
        assertEquals(0.3, goal(0.3, 0.5, 0.1), 0.0)
        assertEquals(0.0, goal(0.01, 0.02, 0.04), 0.0)
        assertEquals(0.0, goal(measured = 9.849), 0.0)
        assertEquals(0.0, goal(measured = 10.001), 0.0)
        for (bad in listOf(0.0, -1.0, Double.NaN, Double.POSITIVE_INFINITY)) {
            assertEquals(0.0, goal(bad), 0.0)
            assertEquals(0.0, goal(device = bad), 0.0)
            assertEquals(0.0, goal(path = bad), 0.0)
        }
        assertEquals(0.0, goal(0.301), 0.0)
        assertEquals(0.0, goal(device = 0.501), 0.0)
        assertEquals(0.0, goal(path = 0.101), 0.0)
    }

    @Test fun measuredPathIgnoresHoldsAndReordering() {
        audio = doubleArrayOf(0.06, 0.14)
        queue.presented(10.0, 9.75, 0.24)
        queue.presented(10.1, 10.07, 0.0)
        queue.presented(10.05, 10.0, 0.0)
        assertEquals(0.188, queue.target(10.1)!!, 1e-9)
        queue.presented(10.3, 10.26, 0.0)
        assertEquals(0.16, queue.target(10.3)!!, 1e-9)
    }

    @Test fun slewCapacityTaperAndStall() {
        repeat(1200) { id ->
            val now = 10.0 + id / 60.0
            queue.presented(now, now - 0.01, 0.0)
            queue.append(now, id)
            val before = queue.delay
            queue.tick(now)
            assertTrue(queue.delay - before in 0.0..0.000334)
        }
        assertEquals(0.3, queue.delay, 0.0)
        repeat(4) { queue.append(29.996 + it * 0.001, 1200 + it) }
        assertEquals(20, queue.count)
        assertEquals(1202, dropped.last())
        audio = doubleArrayOf(0.0, 0.1)
        queue.tick(30.0)
        assertTrue(queue.delay in 0.299666..0.299999)
        val before = queue.delay
        queue.tick(30.5)
        assertEquals(before, queue.delay, 0.0)
        queue.tick(31.0)
        assertFalse(queue.watching)
    }

    @Test fun constraintRestoresLatestAndRetainsActivity() {
        queue.presented(10.0, 9.99, 0.0)
        queue.append(10.0, 1)
        queue.append(10.01, 2)
        queue.foreground(false)
        assertEquals(2, queue.tick(10.02))
        assertNull(queue.target(10.02))
        queue.foreground(true)
        assertEquals(0.3, queue.target(10.03)!!, 0.0)
        queue.input(10.04)
        assertNull(queue.target(10.05))
    }
}
