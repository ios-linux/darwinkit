package qualification

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.ComposeUIViewController
import kotlinx.cinterop.ExperimentalForeignApi
import kotlinx.coroutines.launch
import platform.UIKit.UIViewController

@OptIn(ExperimentalForeignApi::class)
fun makeComposeSheetController(onComposed: () -> Unit): UIViewController = ComposeUIViewController {
    MaterialTheme { SheetProbe() }
    LaunchedEffect(Unit) { onComposed() }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun SheetProbe() {
    var showSheet by remember { mutableStateOf(false) }
    var applied by remember { mutableIntStateOf(0) }
    var dismissed by remember { mutableIntStateOf(0) }
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val scope = rememberCoroutineScope()
    Column(
        modifier = Modifier.fillMaxSize().background(Color(0xFFF3EBFF)).padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Text("Sheet choices applied $applied, dismissed $dismissed")
        Button(onClick = { showSheet = true }) { Text("Open Compose sheet") }
    }
    if (showSheet) {
        ModalBottomSheet(
            onDismissRequest = {
                dismissed += 1
                showSheet = false
            },
            sheetState = sheetState,
            containerColor = Color(0xFF6FD7BD),
            scrimColor = Color.Black.copy(alpha = 0.32f),
        ) {
            Column(
                modifier = Modifier.fillMaxWidth().height(220.dp).padding(24.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                Text("Compose sheet choices")
                Button(onClick = {
                    scope.launch {
                        sheetState.hide()
                        if (!sheetState.isVisible) {
                            applied += 1
                            showSheet = false
                        }
                    }
                }) { Text("Apply sample") }
            }
        }
    }
}
