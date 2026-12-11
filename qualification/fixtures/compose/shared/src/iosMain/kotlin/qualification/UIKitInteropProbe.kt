package qualification

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.text.BasicText
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.UIKitInteropInteractionMode
import androidx.compose.ui.viewinterop.UIKitInteropProperties
import androidx.compose.ui.viewinterop.UIKitView
import kotlinx.cinterop.ExperimentalForeignApi
import platform.CoreGraphics.CGRectMake
import platform.UIKit.UISwitch

class UIKitSwitchEvents internal constructor(private val onChange: (Boolean) -> Unit) {
    fun onValueChanged(enabled: Boolean) = onChange(enabled)
}

@OptIn(ExperimentalComposeUiApi::class, ExperimentalForeignApi::class)
@Composable
internal fun UIKitInteropProbe(configureControl: (UISwitch, UIKitSwitchEvents) -> Unit) {
    var enabled by remember { mutableStateOf(false) }
    var changes by remember { mutableStateOf(0) }
    val background = if (enabled) Color(0xFFC5EBC9) else Color(0xFFDFE7FA)
    Column(
        modifier = Modifier.fillMaxSize().background(background).padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        BasicText("Compose UIKit interoperability")
        UIKitView(
            factory = {
                UISwitch(CGRectMake(0.0, 0.0, 0.0, 0.0)).apply {
                    setOn(false, animated = false)
                    configureControl(this, UIKitSwitchEvents { currentValue ->
                        enabled = currentValue
                        changes += 1
                    })
                }
            },
            modifier = Modifier.size(width = 56.dp, height = 42.dp),
            properties = UIKitInteropProperties(
                interactionMode = UIKitInteropInteractionMode.NonCooperative,
                isNativeAccessibilityEnabled = true,
            ),
        )
        val state = if (enabled) "on" else "off"
        BasicText("Compose switch state $state, UIKit events $changes")
    }
}
