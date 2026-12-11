package qualification

import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.window.ComposeUIViewController
import kotlinx.cinterop.ExperimentalForeignApi
import platform.UIKit.UISwitch
import platform.UIKit.UIViewController

@OptIn(ExperimentalForeignApi::class)
fun makeReferenceController(onComposed: () -> Unit): UIViewController = makeController(false, onComposed)

@OptIn(ExperimentalForeignApi::class)
fun makeInteractiveController(onComposed: () -> Unit): UIViewController = makeController(true, onComposed)

@OptIn(ExperimentalForeignApi::class)
fun makeKeyboardController(onComposed: () -> Unit): UIViewController = ComposeUIViewController {
    KeyboardProbe()
    LaunchedEffect(Unit) { onComposed() }
}

@OptIn(ExperimentalForeignApi::class)
fun makeUIKitInteropController(
    onComposed: () -> Unit,
    configureControl: (UISwitch, UIKitSwitchEvents) -> Unit,
): UIViewController = ComposeUIViewController {
    UIKitInteropProbe(configureControl)
    LaunchedEffect(Unit) { onComposed() }
}

@OptIn(ExperimentalForeignApi::class)
fun makeAppearanceController(onComposed: () -> Unit, onStateChanged: (String) -> Unit): UIViewController =
    ComposeUIViewController {
        AppearanceProbe(onStateChanged)
        LaunchedEffect(Unit) { onComposed() }
    }

@OptIn(ExperimentalForeignApi::class)
private fun makeController(interactive: Boolean, onComposed: () -> Unit): UIViewController = ComposeUIViewController {
    if (interactive) InteractionProbe() else ProbeContent()
    LaunchedEffect(Unit) { onComposed() }
}

// Entry for xcross's generated UIKit host. The macOS reference supplies its own callback.
fun MainViewController(): UIViewController = makeReferenceController {}
