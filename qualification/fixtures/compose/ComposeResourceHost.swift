import ComposeProbe
import SwiftUI
import UIKit

private struct ResourceView: UIViewControllerRepresentable {
    func makeUIViewController(context: Context) -> UIViewController {
        ResourceProbeKt.makeResourceController {
            guard let documents = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first else {
                return
            }
            do {
                try "compose-resource-bytes-verified\n".write(
                    to: documents.appendingPathComponent("qualification.txt"), atomically: true, encoding: .utf8)
            } catch {
                print("Unable to write the resource verification marker: \(error)")
            }
        }
    }

    func updateUIViewController(_ uiViewController: UIViewController, context: Context) {}
}

@main
struct ComposeResourceApp: App {
    var body: some Scene {
        WindowGroup { ResourceView() }
    }
}
