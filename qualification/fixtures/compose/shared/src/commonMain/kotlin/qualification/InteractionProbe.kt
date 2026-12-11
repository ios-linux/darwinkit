package qualification

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.text.BasicText
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog

@Composable
fun InteractionProbe() {
    var started by remember { mutableStateOf(false) }
    var sawIntermediateFrame by remember { mutableStateOf(false) }
    var dialogOpen by remember { mutableStateOf(false) }
    val progress = remember { Animatable(0f) }
    LaunchedEffect(started) {
        if (started) {
            progress.animateTo(1f, tween(1200, easing = LinearEasing)) {
                if (value > 0.1f && value < 0.9f) sawIntermediateFrame = true
            }
        }
    }
    val animationLabel = when {
        !started -> "Animation idle"
        progress.value < 1f -> "Animation running"
        sawIntermediateFrame -> "Animation completed"
        else -> "Animation skipped intermediate frames"
    }
    Column(
        modifier = Modifier.fillMaxSize().background(Color.White).padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        BasicText("Compose interaction probe")
        Canvas(Modifier.fillMaxWidth().height(80.dp)) {
            drawRect(Color(0xFF6137A8))
            drawRect(Color(0xFF1B8BE1), size = Size(size.width * progress.value, size.height))
        }
        BasicText(animationLabel)
        BasicText("Run animation", Modifier.clickable(role = Role.Button) { started = true }.padding(8.dp))
        BasicText("Open dialog", Modifier.clickable(role = Role.Button) { dialogOpen = true }.padding(8.dp))
        LazyColumn(Modifier.fillMaxWidth().weight(1f).testTag("interaction-list")) {
            items(40) { index ->
                BasicText("Scroll row ${index + 1}", Modifier.fillMaxWidth().height(60.dp).padding(8.dp))
            }
        }
    }
    if (dialogOpen) {
        Dialog(onDismissRequest = { dialogOpen = false }) {
            Column(Modifier.background(Color.White).padding(24.dp)) {
                BasicText("Compose dialog is open")
                BasicText("Close dialog", Modifier.clickable(role = Role.Button) { dialogOpen = false }.padding(8.dp))
            }
        }
    }
}
