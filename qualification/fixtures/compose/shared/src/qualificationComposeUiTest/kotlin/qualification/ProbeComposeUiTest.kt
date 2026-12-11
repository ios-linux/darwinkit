package qualification

import androidx.compose.ui.test.ExperimentalTestApi
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.hasClickAction
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollToIndex
import androidx.compose.ui.test.runComposeUiTest
import kotlinx.cinterop.ExperimentalForeignApi
import kotlinx.cinterop.toKString
import kotlin.test.Test
import platform.posix.getenv

@OptIn(ExperimentalTestApi::class, ExperimentalForeignApi::class)
class ProbeComposeUiTest {
    @Test
    fun probeCounterChangesThroughComposeSemantics() = runComposeUiTest {
        setContent { ProbeContent() }
        onNodeWithText("Compose reference 42").assertExists()
        onNode(hasClickAction()).performClick()
        onNodeWithText("Compose reference 43").assertExists()
    }

    @Test
    fun probeScrollsOpensDialogAndAnimates() = runComposeUiTest {
        setContent { InteractionProbe() }
        onNodeWithText("Scroll row 1").assertIsDisplayed()
        onNodeWithTag("interaction-list").performScrollToIndex(19)
        onNodeWithText("Scroll row 20").assertIsDisplayed()
        onNodeWithText("Open dialog").performClick()
        onNodeWithText("Compose dialog is open").assertIsDisplayed()
        onNodeWithText("Close dialog").performClick()
        onNodeWithText("Compose dialog is open").assertDoesNotExist()
        onNodeWithText("Animation idle").assertIsDisplayed()
        onNodeWithText("Run animation").performClick()
        onNodeWithText("Animation completed").assertIsDisplayed()
    }

    @Test
    fun wrongLabelFailsComposeAssertion() = runComposeUiTest {
        setContent { ProbeContent() }
        onNodeWithText("Compose reference 42").assertExists()
        onNode(hasClickAction()).performClick()
        val injected = getenv("QUALIFICATION_KOTLIN_INJECT_FAILURE")?.toKString() == "1"
        val expected = if (injected) "Compose reference 44" else "Compose reference 43"
        try {
            onNodeWithText(expected).assertExists()
        } catch (failure: AssertionError) {
            println("QUALIFICATION_COMPOSE_UI_NEGATIVE")
            throw failure
        }
    }
}
