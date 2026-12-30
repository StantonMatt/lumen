package org.lumen

import java.net.InetAddress
import java.security.MessageDigest
import java.util.HexFormat
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AccessTest {
    /** The library checks the same three certificates in client/src/lib.rs, for the Mac and the desktop. */
    @Test fun aComputerHasTheSameFaceEverywhere() {
        val ids = listOf("pin", "studio", "certificate").map { HexFormat.of().formatHex(MessageDigest.getInstance("SHA-256").digest(it.toByteArray())) }
        assertEquals(listOf(12, 21, 6), ids.map(Face::of))
    }

    @Test fun ticketlessBusyAllowsNormalOpenButTakeoverStillNeedsConsent() {
        assertEquals(0, connectStatus(3, byteArrayOf()))
        assertEquals(3, connectStatus(3, ByteArray(32)))
    }

    @Test fun consentIsExplicitTimeLimitedAndLocalToOneRequest() {
        var clock = 0L
        val first = Comparison { clock }
        val other = Comparison { clock }
        assertFalse(first.valid)
        first.decide(true)
        assertTrue(first.valid)
        assertFalse(other.valid)
        other.decide(false)
        other.decide(true)
        assertFalse(other.valid)
        clock = 119_999
        assertTrue(first.valid)
        clock++
        assertFalse(first.valid)
        val late = Comparison { clock }
        clock += 120_000
        late.decide(true)
        assertFalse(late.valid)
        val cancelled = Comparison { clock }
        cancelled.decide(true)
        cancelled.decide(false)
        assertFalse(cancelled.valid)
    }

    /** "Allow" alone must never complete a pairing: the digits count only while the computer shows them. */
    @Test fun aComputerThatStopsAskingHasToBeComparedAgain() {
        val question = Comparison { 0 }
        fun tapped() = question.decide(true).let { question.valid }
        assertTrue(tapped())
        question.heard()
        assertFalse(question.valid)
        assertFalse(tapped())
        question.heard() // It asks again, but the page shows nothing of all that yet.
        assertFalse(tapped())
        question.shown(asks = false)
        assertFalse(tapped())
        question.heard() // And can't once more.
        question.shown(asks = true)
        assertFalse(tapped())
        question.shown(asks = false)
        question.heard(); question.shown(asks = true)
        assertFalse(question.valid)
        assertTrue(tapped())
        question.decide(false)
        question.heard(); question.shown(asks = true)
        assertFalse(tapped()) // Cancelled stays cancelled.
    }

    @Test fun aSheetIgnoresTapsThatWereMeantForWhatWasThereBefore() {
        var clock = 1000L
        val sheet = Settled { clock }
        sheet.front()
        assertFalse(sheet.takes(5000)) // Nobody has seen it yet.
        sheet.shown()
        assertEquals(listOf(false, false, false, true), listOf(900L, 1000, 1499, 1500).map(sheet::takes))
        clock = 9000 // Another one above it has gone.
        sheet.front()
        assertEquals(listOf(false, true), listOf(9100L, 9500).map(sheet::takes))
    }

    @Test fun acceptsHostnamesOnly() {
        for (name in listOf("studio", "Room-4.example.ts.net.", "a".repeat(63)))
            assertTrue(name, validName(name))
        for (name in listOf("", ".desk", "a..b", "desk..", "-desk", "desk-", "desk:443", "a b",
            "https://desk", "desk.local", "a".repeat(64), "100.64.0.1.", "::1", "127.1", "0x7f000001"))
            assertFalse(name, validName(name))
    }

    @Test fun writesNamesAsTailscaleDoes() {
        for ((typed, expected) in listOf("Anna's PC" to "annas-pc", "Living  Room" to "living-room", "Anna’s" to "annas", "studio" to null, "a_b" to null,
            "a  b" to "a-b", "a - b" to "a--b")) {
            assertEquals(typed, expected, spelled(typed))
            assertEquals("$typed, typed", expected ?: typed, typed.fold("") { name, c -> name + (spelled("$c", name.lastOrNull()) ?: c) })
        }
    }

    @Test fun matchesNativeRangesAndExclusions() {
        for (ip in listOf("100.64.0.1", "100.127.255.255", "fd7a:115c:a1e0::1"))
            assertTrue(ip, eligible(InetAddress.getByName(ip).address))
        for (ip in listOf("100.63.255.255", "100.128.0.0", "127.0.0.1", "fd7a:115c:a1e0:b1a::1",
            "fd7a:115c:a1e1::1", "::1"))
            assertFalse(ip, eligible(InetAddress.getByName(ip).address))
        assertFalse(eligible(ByteArray(8)))
    }

    @Test fun mostSpecificRouteDecidesAndAmbiguityBlocks() {
        assertFalse(included(emptyList()))
        assertFalse(included(listOf(32 to false)))
        assertFalse(included(listOf(0 to true, 10 to true, 32 to false)))
        assertFalse(included(listOf(128 to false, 128 to true)))
        assertTrue(included(listOf(48 to false, 128 to true)))
        assertTrue(included(listOf(10 to true)))
    }
}
