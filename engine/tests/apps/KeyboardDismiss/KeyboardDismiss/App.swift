// x86Sim test app (issue #113): a SwiftUI ScrollView with interactive keyboard dismissal above a text field, as in the
// report. The UI test (KeyboardDismissUITests) types into the field, drags the scroll view down and waits for the
// keyboard to go away. run.sh runs it with the hardware keyboard connected and disconnected.
import SwiftUI

@main
struct KeyboardDismissApp: App {
    var body: some Scene { WindowGroup { FeedView() } }
}

struct FeedView: View {
    @State private var text = ""
    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    ForEach(0..<40) { i in Text("Message \(i)").frame(maxWidth: .infinity, alignment: .leading) }
                }
                .padding()
            }
            .scrollDismissesKeyboard(.interactively)
            .accessibilityIdentifier("feed")
            TextField("Message", text: $text)
                .textFieldStyle(.roundedBorder)
                .padding()
                .accessibilityIdentifier("composer")
        }
    }
}
