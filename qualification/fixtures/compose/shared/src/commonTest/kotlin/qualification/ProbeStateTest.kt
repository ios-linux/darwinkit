package qualification

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class ProbeStateTest {
    @Test
    fun initialLabelAndRenderingState() {
        val state = ProbeState()
        assertEquals("Compose reference 42", state.label)
        assertTrue(state.isInitial)
    }

    @Test
    fun incrementChangesTheLabelAndRenderingState() {
        val state = ProbeState().incremented()
        assertEquals("Compose reference 43", state.label)
        assertFalse(state.isInitial)
    }
}
