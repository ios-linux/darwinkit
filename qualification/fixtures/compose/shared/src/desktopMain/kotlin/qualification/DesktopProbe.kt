package qualification

import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Window
import androidx.compose.ui.window.application
import androidx.compose.ui.window.rememberWindowState
import java.awt.Color
import java.awt.Point
import java.awt.Rectangle
import java.awt.Robot
import java.awt.event.InputEvent
import java.nio.file.Path
import javax.imageio.ImageIO
import kotlin.concurrent.thread
import kotlin.math.abs
import kotlin.system.exitProcess

fun main() = application {
    Window(
        onCloseRequest = ::exitApplication,
        title = "Compose qualification",
        state = rememberWindowState(width = 480.dp, height = 320.dp),
    ) {
        ProbeContent()
        val frame = window
        LaunchedEffect(Unit) {
            thread(name = "fixture-observer", isDaemon = true) {
                try {
                    val evidence = Path.of(System.getenv("COMPOSE_EVIDENCE"))
                    val robot = Robot().apply { autoDelay = 50 }
                    val bounds = java.util.concurrent.FutureTask {
                        frame.toFront()
                        frame.requestFocus()
                        val content = frame.contentPane
                        Rectangle(content.locationOnScreen, content.size)
                    }
                    java.awt.EventQueue.invokeAndWait(bounds)
                    val rect = bounds.get()
                    val probe = Point(rect.x + rect.width / 2, rect.y + rect.height / 3)
                    waitForColor(robot, probe, Color(0x85D1B2))
                    ImageIO.write(robot.createScreenCapture(rect), "png", evidence.resolve("before.png").toFile())
                    robot.mouseMove(probe.x, probe.y)
                    val start = System.nanoTime()
                    robot.mousePress(InputEvent.BUTTON1_DOWN_MASK)
                    robot.mouseRelease(InputEvent.BUTTON1_DOWN_MASK)
                    waitForColor(robot, probe, Color(0xDA916C))
                    val elapsed = (System.nanoTime() - start) / 1_000_000.0
                    ImageIO.write(robot.createScreenCapture(rect), "png", evidence.resolve("after.png").toFile())
                    evidence.resolve("interaction.txt").toFile().writeText("click_to_frame_ms=$elapsed\n")
                    exitProcess(0)
                } catch (error: Exception) {
                    error.printStackTrace()
                    exitProcess(1)
                }
            }
        }
    }
}

private fun waitForColor(robot: Robot, point: Point, expected: Color) {
    repeat(100) {
        val actual = robot.getPixelColor(point.x, point.y)
        if (abs(actual.red - expected.red) <= 8 && abs(actual.green - expected.green) <= 8 &&
            abs(actual.blue - expected.blue) <= 8
        ) return
        Thread.sleep(100)
    }
    error("Expected frame color $expected at $point")
}
