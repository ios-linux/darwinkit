import SwiftUI
import UIKit
import UniformTypeIdentifiers

@main
struct ShareQualificationApp: App {
    @State private var showShareSheet = false

    var body: some Scene {
        WindowGroup {
            VStack {
                Text("Share fixture ready")
                Button("Share synthetic sample") { showShareSheet = true }
            }
            .sheet(isPresented: $showShareSheet) {
                ShareSheet()
            }
        }
    }
}

private struct ShareSheet: UIViewControllerRepresentable {
    func makeUIViewController(context: Context) -> UIActivityViewController {
        let sample = "Qualification share sample"
        let item = NSItemProvider(item: sample as NSString, typeIdentifier: UTType.utf8PlainText.identifier)
        let configuration = UIActivityItemsConfiguration(itemProviders: [item])
        configuration.metadataProvider = { key in
            key == .title ? sample : nil
        }
        return UIActivityViewController(activityItemsConfiguration: configuration)
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}
