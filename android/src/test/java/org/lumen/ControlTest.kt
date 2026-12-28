package org.lumen

import org.junit.Assert.*
import org.junit.Test

class ControlTest {
    /** How far a list would have scrolled: each touch counts from where it leaves Android's tolerance for a tap. */
    private fun scrolled(start: Int, by: Int, vararg later: Pair<Int, Int>): Int {
        val slop = 22
        val wheel = Wheel(start, 40..2300, slop, by)
        var sum = 0
        var last = start to 0
        for (tick in 1..5000) {
            later.filter { it.first == tick }.forEach { wheel.turn(it.second) }
            if (wheel.walk()) {
                assertTrue(wheel.at in 40..2300)
                val now = wheel.at to wheel.side
                assertNotEquals("Android refuses a stroke that goes nowhere", last, now)
                last = now
                continue
            }
            val moved = wheel.at - start
            sum += moved - Integer.signum(moved) * minOf(slop, Math.abs(moved))
            if (!wheel.again()) return sum
            last = start to 0
        }
        throw AssertionError("the finger never left the glass")
    }

    @Test fun theWheelScrollsExactlyAsFarAsAsked() {
        for (start in listOf(351, 1170, 1989)) for (by in listOf(1, -1, 7, 180, -180, 900, 2500, -2500))
            assertEquals("$by from $start", by, scrolled(start, by))
        assertEquals(1800, scrolled(1170, 180, *Array(9) { (it + 1) * 5 to 180 }))
        assertEquals("the next notch comes while the finger rests", -360, scrolled(1170, -180, 20 to -180))
        assertEquals("turned back at once", 0, scrolled(1170, 180, 3 to -180))
    }
}
