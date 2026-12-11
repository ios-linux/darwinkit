package qualification

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.text.BasicText
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color

@Composable
fun ProbeContent() {
    var state by remember { mutableStateOf(ProbeState()) }
    Box(
        modifier = Modifier.fillMaxSize()
            .background(if (state.isInitial) Color(0xFF85D1B2) else Color(0xFFDA916C))
            .clickable { state = state.incremented() },
        contentAlignment = Alignment.Center,
    ) {
        BasicText(state.label)
    }
}
