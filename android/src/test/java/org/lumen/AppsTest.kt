package org.lumen

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class AppsTest {
    @Test fun searchIgnoresCaseAccentsAndWidth() {
        for ((typed, title) in listOf("cancion" to "Canción número 5", "ÜBER" to "Übermorgen", "abc" to "ＡＢＣ", "ガ" to "ｶﾞｲﾄﾞ"))
            assertTrue(typed, plain(typed) in plain(title))
    }

    @Test fun rowsOnScreenKeepTheirPlaces() {
        val rows = listOf(1L, 2, 3, 4, 5)
        fun check(expected: Boolean, first: Int, count: Int, vararg next: Long) =
            assertEquals("$first $count ${next.toList()}", expected, stays(rows, first, count, next.toList()))
        check(true, 0, 5, 1, 2, 3, 4, 5)
        check(true, 1, 3, 9, 1, 2, 3, 4, 5, 8) // New ones above and below what is on screen.
        check(true, 1, 3, 2, 3, 4)
        check(false, 1, 3, 1, 2, 9, 3, 4, 5)
        check(false, 1, 3, 1, 3, 4, 5)
        check(false, 1, 3, 1, 3, 2, 4, 5)
        check(false, 0, 5, 1, 2, 3, 4, 5, 6) // All rows are on screen, so one more makes the sheet higher.
        check(false, 0, 5, 1, 2, 3, 4)
        assertTrue(stays(emptyList(), 0, 0, rows))
    }
}
