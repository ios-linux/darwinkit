package qualification

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.text.BasicText
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.ComposeUIViewController
import kotlinx.cinterop.ExperimentalForeignApi
import org.jetbrains.compose.resources.ExperimentalResourceApi
import org.jetbrains.compose.resources.Font
import org.jetbrains.compose.resources.painterResource
import org.jetbrains.compose.resources.stringResource
import platform.UIKit.UIViewController
import qualification.resources.Res
import qualification.resources.qualification_badge
import qualification.resources.qualification_marker
import qualification.resources.qualification_title

@OptIn(ExperimentalForeignApi::class, ExperimentalResourceApi::class)
fun makeResourceController(onVerified: () -> Unit): UIViewController = ComposeUIViewController {
    var verified by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        val text = Res.readBytes("files/qualification.txt").decodeToString()
        check(text == "Original Compose iOS resource payload\n") { "Compose resource bytes differ" }
        verified = true
        onVerified()
    }

    Column(
        modifier = Modifier.fillMaxSize().background(Color(0xFFF3F0E8)),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(16.dp, Alignment.CenterVertically),
    ) {
        BasicText(stringResource(Res.string.qualification_title))
        Image(
            painter = painterResource(Res.drawable.qualification_badge),
            contentDescription = "Bundled two-color image",
            modifier = Modifier.size(160.dp),
        )
        BasicText(
            text = "\uE000",
            style = TextStyle(
                color = Color(0xFF318719),
                fontFamily = FontFamily(Font(Res.font.qualification_marker)),
                fontSize = 116.sp,
            ),
        )
        if (verified) BasicText("Bundled resource bytes verified")
    }
}
