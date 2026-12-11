package qualification

import androidx.compose.foundation.background
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.text.BasicText
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

@Composable
fun AppearanceProbe(onStateChanged: (String) -> Unit) {
    val dark = isSystemInDarkTheme()
    val density = LocalDensity.current
    val direction = LocalLayoutDirection.current
    val insets = WindowInsets.safeDrawing.asPaddingValues()
    val foreground = if (dark) Color(0xFFF1EFE9) else Color(0xFF131B22)
    val background = if (dark) Color(0xFF131B22) else Color(0xFFF1EFE9)
    var titleHeight by remember { mutableIntStateOf(0) }
    BoxWithConstraints(Modifier.fillMaxSize().background(background)) {
        val layout = if (maxWidth > maxHeight) "landscape" else "portrait"
        val state = """{
            "dark":$dark,"layout":"$layout","width_dp":${maxWidth.value},"height_dp":${maxHeight.value},
            "top_dp":${insets.calculateTopPadding().value},"bottom_dp":${insets.calculateBottomPadding().value},
            "left_dp":${insets.calculateLeftPadding(direction).value},"right_dp":${insets.calculateRightPadding(direction).value},
            "font_scale":${density.fontScale},"title_height_px":$titleHeight
        }""".trimIndent()
        LaunchedEffect(state) {
            if (titleHeight > 0) onStateChanged(state)
        }
        Column(Modifier.safeDrawingPadding().padding(12.dp)) {
            BasicText("Compose appearance probe", style = TextStyle(color = foreground, fontSize = 24.sp),
                onTextLayout = { titleHeight = it.size.height })
            BasicText("Appearance: ${if (dark) "Dark" else "Light"}", style = TextStyle(color = foreground))
            BasicText("Layout: $layout", style = TextStyle(color = foreground))
        }
    }
}
