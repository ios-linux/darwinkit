import AppIntents
import ProbeKit
import SwiftUI

@main
struct ShipProbeApp: App {
    var body: some Scene {
        WindowGroup { Text(ProbeKit.greeting) }
    }
}

struct OpenProbe: AppIntent {
    static let title: LocalizedStringResource = "Open Probe"
    static let openAppWhenRun = true
    func perform() async throws -> some IntentResult { .result() }
}

struct ProbeShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(intent: OpenProbe(), phrases: ["Open \(.applicationName)"], shortTitle: "Open", systemImageName: "star")
    }
}
