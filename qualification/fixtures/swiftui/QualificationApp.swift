import SwiftUI
import UIKit

@main
struct QualificationApp: App {
    @State private var count = 0
    @State private var samplePassword = ""
    private let assetProbe = ProcessInfo.processInfo.environment["QUALIFICATION_ASSET_CATALOG"] == "1"

    private var assetColor: UIColor? {
        assetProbe ? UIColor(named: "QualificationAccent") : nil
    }

    var body: some Scene {
        WindowGroup {
            VStack {
                Text("SwiftUI reference")
                    .accessibilityIdentifier("reference-title")
                Text("Count: \(count)")
                    .accessibilityIdentifier("reference-count")
                Button("Increment") { count += 1 }
                    .accessibilityIdentifier("reference-increment")
                SecureField("Synthetic password", text: $samplePassword)
                    .accessibilityIdentifier("reference-password")
                if let color = assetColor {
                    Rectangle()
                        .fill(Color(uiColor: color))
                        .frame(width: 96, height: 64)
                        .accessibilityLabel("Compiled asset color")
                }
            }
            .padding()
            .task {
                let documents = URL.documentsDirectory
                let marker = documents.appendingPathComponent("qualification.txt")
                do {
                    let nonce = ProcessInfo.processInfo.environment["QUALIFICATION_NONCE"]
                    let payload = nonce.map { "swiftui-view-task-executed:\($0)" }
                        ?? "swiftui-view-task-executed"
                    if let color = assetColor {
                        var red: CGFloat = 0
                        var green: CGFloat = 0
                        var blue: CGFloat = 0
                        var alpha: CGFloat = 0
                        if color.getRed(&red, green: &green, blue: &blue, alpha: &alpha) {
                            let rgba = [red, green, blue, alpha].map { Int(($0 * 255).rounded()) }
                            let data = try JSONSerialization.data(withJSONObject: rgba)
                            try data.write(to: documents.appendingPathComponent("qualification-asset-rgba.json"), options: .atomic)
                        }
                    }
                    try (payload + "\n").write(to: marker, atomically: true, encoding: .utf8)
                } catch {
                    print("Unable to write qualification marker: \(error)")
                }
            }
        }
    }
}
