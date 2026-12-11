package qualification

import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.UIKitView
import androidx.compose.ui.window.ComposeUIViewController
import kotlinx.cinterop.ExperimentalForeignApi
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import platform.CoreGraphics.CGRectMake
import platform.Foundation.NSProcessInfo
import platform.UIKit.UISwitch
import platform.UIKit.UIViewController
import kotlin.time.TimeSource

@OptIn(ExperimentalForeignApi::class)
fun makeGraphicsController(
    durationSeconds: Int,
    onFrames: (String) -> Unit,
    onAnimations: (String) -> Unit,
    onComplete: () -> Unit,
): UIViewController = ComposeUIViewController {
    GraphicsScenario(durationSeconds.takeIf { it > 0 } ?: 150, onFrames, onAnimations, onComplete)
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalComposeUiApi::class, ExperimentalForeignApi::class)
@Composable
private fun GraphicsScenario(
    durationSeconds: Int,
    onFrames: (String) -> Unit,
    onAnimations: (String) -> Unit,
    onComplete: () -> Unit,
) {
    val vertical = rememberLazyListState()
    val horizontal = rememberLazyListState()
    val focus = remember { FocusRequester() }
    val focusManager = LocalFocusManager.current
    val scope = rememberCoroutineScope()
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val colorPhase = remember { Animatable(0f) }
    val springPhase = remember { Animatable(0f) }
    val pulse by rememberInfiniteTransition(label = "Canvas pulse").animateFloat(
        initialValue = 0f,
        targetValue = 1f,
        animationSpec = infiniteRepeatable(tween(800, easing = LinearEasing), RepeatMode.Reverse),
        label = "Canvas motion",
    )
    val timings = remember { mutableListOf<String>() }
    val started = remember { TimeSource.Monotonic.markNow() }
    val durationMs = durationSeconds * 1_000L
    var cycle by remember { mutableIntStateOf(0) }
    var counter by remember { mutableIntStateOf(0) }
    var navigate by remember { mutableStateOf(false) }
    var panel by remember { mutableStateOf(false) }
    var dialog by remember { mutableStateOf(false) }
    var draft by remember { mutableStateOf("") }
    var drag by remember { mutableFloatStateOf(0f) }

    // This measures the Compose frame clock, independently of the display-link callback
    // and of video capture. A callback does not prove that a frame reached the screen.
    LaunchedEffect(Unit) {
        val samples = ArrayList<Long>(650)
        var nextFlushMs = 10_000L
        while (true) {
            samples.add(withFrameNanos { it })
            val elapsedMs = started.elapsedNow().inWholeMilliseconds
            val complete = elapsedMs >= durationMs
            if (complete || elapsedMs >= nextFlushMs) {
                onFrames(samples.joinToString("\n", postfix = "\n"))
                samples.clear()
                if (timings.isNotEmpty()) {
                    onAnimations(timings.joinToString("\n", postfix = "\n"))
                    timings.clear()
                }
                nextFlushMs = (elapsedMs / 10_000L + 1) * 10_000L
            }
            if (complete) {
                onComplete()
                break
            }
        }
    }

    LaunchedEffect(Unit) {
        if (NSProcessInfo.processInfo.environment["QUALIFICATION_GRAPHICS_INPUT"] == "1") delay(28000)
        var index = 0
        while (if (durationSeconds == 150) index < 22 else started.elapsedNow().inWholeMilliseconds < durationMs) {
            val iteration = index++
            cycle = iteration
            counter++
            val fast = iteration % 2 == 0
            launch { vertical.animateScrollToItem(if (fast) 110 else 0) }
            launch { horizontal.animateScrollToItem(if (fast) 20 else 0) }
            launch { springPhase.animateTo(if (fast) 1f else 0f, spring()) }
            launch {
                val animationStart = TimeSource.Monotonic.markNow()
                colorPhase.animateTo(if (fast) 1f else 0f, tween(if (fast) 700 else 1400, easing = LinearEasing))
                val elapsedMs = animationStart.elapsedNow().inWholeMilliseconds
                if (started.elapsedNow().inWholeMilliseconds < durationMs) {
                    timings.add("$iteration,canvas-tween,${if (fast) 700 else 1400},$elapsedMs")
                }
            }
            delay(2000)
            navigate = !navigate
            panel = true
            delay(1700)
            sheetState.hide()
            panel = false
            delay(400)
            focus.requestFocus()
            for (letter in "Sample note") {
                draft += letter
                delay(80)
            }
            draft = draft.dropLast(4)
            focusManager.clearFocus()
            draft = ""
            if (iteration % 3 == 0) {
                dialog = true
                delay(1000)
                dialog = false
            }
            delay(3000)
        }
    }

    MaterialTheme(colorScheme = if (cycle % 2 == 0) lightColorScheme() else darkColorScheme()) {
        Surface(Modifier.fillMaxSize()) {
            Column(Modifier.fillMaxSize().padding(12.dp), verticalArrangement = Arrangement.spacedBy(5.dp)) {
                AnimatedContent(navigate) { detail ->
                    Text(if (detail) "Compose · Detail $cycle" else "Compose · Feed $cycle", style = MaterialTheme.typography.headlineSmall)
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(onClick = { counter++; navigate = !navigate }) { Text("Navigate $counter") }
                    Button(onClick = { panel = true }) { Text("Filters") }
                    Button(onClick = { dialog = true }) { Text("Dialog") }
                }
                OutlinedTextField(draft, { draft = it }, Modifier.fillMaxWidth().focusRequester(focus), singleLine = true)
                AnimatedVisibility(navigate) { Text("Expanded details · $cycle") }
                Canvas(Modifier.fillMaxWidth().height(55.dp).pointerInput(Unit) {
                    detectHorizontalDragGestures { _, amount -> drag += amount }
                }) {
                    for (bar in 0 until 45) {
                        val phase = (bar / 45f + colorPhase.value + springPhase.value * .16f + pulse * .18f) % 1
                        val w = size.width / 45
                        drawRect(
                            color = if (bar % 2 == 0) Color(0xFF2451A3) else Color(0xFF30B69B),
                            topLeft = Offset((w * bar + drag) % size.width, 0f),
                            size = Size(w * .75f, size.height * (.25f + .75f * phase))
                        )
                    }
                }
                UIKitView(factory = { UISwitch(CGRectMake(0.0, 0.0, 0.0, 0.0)) }, modifier = Modifier.size(58.dp, 33.dp),
                    update = { it.setOn(navigate, animated = true) })
                LazyRow(state = horizontal, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                    items(48) { index -> Text("Topic $index", Modifier.padding(8.dp)) }
                }
                LazyColumn(Modifier.fillMaxWidth().weight(1f), state = vertical) {
                    items(160) { index ->
                        ListItem(headlineContent = { Text("Article $index") },
                            supportingContent = { Text(if (navigate) "Expanded native layout" else "Summary for article $index") })
                        HorizontalDivider()
                    }
                }
            }
        }
        if (panel) ModalBottomSheet(onDismissRequest = { panel = false }, sheetState = sheetState) {
            Text("Compose · Filter options", Modifier.padding(24.dp))
            Button(onClick = { scope.launch { sheetState.hide(); panel = false } }, modifier = Modifier.padding(18.dp)) {
                Text("Apply filters")
            }
            Spacer(Modifier.height(75.dp))
        }
        if (dialog) AlertDialog(onDismissRequest = { dialog = false }, title = { Text("Compose · Notification") },
            text = { Text("Continue browsing articles") },
            confirmButton = { TextButton(onClick = { dialog = false }) { Text("Continue") } })
    }
}
