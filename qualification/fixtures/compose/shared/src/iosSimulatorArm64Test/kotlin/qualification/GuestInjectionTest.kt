package qualification

import kotlinx.cinterop.ExperimentalForeignApi
import kotlinx.cinterop.toKString
import platform.posix.getenv
import kotlin.test.Test
import kotlin.test.assertEquals

class GuestInjectionTest {
    @OptIn(ExperimentalForeignApi::class)
    @Test
    fun failurePropagatesInGuest() {
        val injected = getenv("QUALIFICATION_KOTLIN_INJECT_FAILURE")?.toKString() == "1"
        val expected = if (injected) "Compose reference 44" else "Compose reference 43"
        assertEquals(expected, ProbeState().incremented().label, "QUALIFICATION_KOTLIN_NEGATIVE")
    }
}
