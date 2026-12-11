// x86Sim test app (issue #162): shows its launch arguments, its pid and the last URL it was opened with (scheme
// x86simopenurl). The UI test (OpenURLUITests) launches it with an argument, then opens a URL in it with
// XCUIApplication.open(_:), which goes through the IDE (Xcode, or x86sim test's IDE session).
import SwiftUI

@main
struct OpenURLApp: App {
    @State private var url = "none"
    var body: some Scene {
        WindowGroup {
            VStack(spacing: 16) {
                Text("args: " + CommandLine.arguments.dropFirst().joined(separator: " "))
                    .accessibilityIdentifier("args")
                Text("pid: \(getpid())")
                    .accessibilityIdentifier("pid")
                Text("url: " + url)
                    .accessibilityIdentifier("url")
            }
            .onOpenURL { url = $0.absoluteString }
        }
    }
}
