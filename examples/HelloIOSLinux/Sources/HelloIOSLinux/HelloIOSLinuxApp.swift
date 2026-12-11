#if canImport(SwiftUI) && os(iOS)
import HelloCore
import SwiftUI

@main
public struct HelloIOSLinuxApp: App {
    public init() {}

    public var body: some Scene {
        WindowGroup {
            ContentView()
        }
    }
}

struct ContentView: View {
    @State private var model = CounterModel()
    @State private var note = ""

    var body: some View {
        VStack(spacing: 16) {
            Text("Hello iOS on Linux")
                .font(.title2.bold())
                .accessibilityIdentifier("title_label")

            Text(model.statusLine)
                .font(.body.monospaced())
                .accessibilityIdentifier("counter_label")

            HStack(spacing: 12) {
                Button("Increment") {
                    model.increment()
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("increment_button")

                Button("Reset") {
                    model.reset()
                }
                .buttonStyle(.bordered)
                .accessibilityIdentifier("reset_button")
            }

            TextField("Type a note...", text: $note)
                .textFieldStyle(.roundedBorder)
                .accessibilityIdentifier("note_field")
                .padding(.horizontal)
        }
        .padding()
    }
}
#endif
