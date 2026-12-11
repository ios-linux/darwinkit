import Foundation
import SwiftUI

@main
struct LocalizationQualification: App {
    private let expected = ["en": "English catalog ready", "fr": "Catalogue français prêt"]

    var body: some Scene {
        WindowGroup {
            VStack(spacing: 16) {
                Text(verbatim: localized("en"))
                    .accessibilityIdentifier("qualification-english")
                Text(verbatim: localized("fr"))
                    .accessibilityIdentifier("qualification-french")
            }
            .task {
                let actual = ["en": localized("en"), "fr": localized("fr")]
                let evidence = [
                    "passed": actual == expected,
                    "en": actual["en"] ?? "",
                    "fr": actual["fr"] ?? "",
                ] as [String: Any]
                do {
                    let destination = URL.documentsDirectory.appendingPathComponent("qualification-localization.json")
                    let data = try JSONSerialization.data(withJSONObject: evidence, options: .sortedKeys)
                    try data.write(to: destination, options: .atomic)
                } catch {
                    print("Failed to write localization result: \(error)")
                }
            }
        }
    }

    private func localized(_ language: String) -> String {
        guard let url = Bundle.main.url(forResource: language, withExtension: "lproj"),
              let localizedBundle = Bundle(url: url) else {
            return "Missing \(language) resource"
        }
        return localizedBundle.localizedString(forKey: "qualification.message",
                                              value: "Missing \(language) translation", table: "Localizable")
    }
}
