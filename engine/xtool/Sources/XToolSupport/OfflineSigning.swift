import Foundation
import XCLIUtils
import XKit
import XUtils

/// Non-interactive offline code signing inputs for headless CI/TestFlight IPA builds.
package struct OfflineSigningOptions: Sendable, Equatable {
    package let certPath: String
    package let keyPath: String
    package let provisioningProfilePath: String?
    package let entitlementsPath: String?

    package static func resolve(
        sign: Bool,
        certPath: String?,
        keyPath: String?,
        provisioningProfilePath: String?,
        entitlementsPath: String?
    ) throws -> OfflineSigningOptions? {
        let hasAny = [certPath, keyPath, provisioningProfilePath, entitlementsPath].contains { $0 != nil }
        guard hasAny else { return nil }
        if sign {
            throw Console.Error(
                "`--sign` cannot be combined with `--signing-cert`/`--signing-key`."
            )
        }
        guard let certPath, !certPath.isEmpty, let keyPath, !keyPath.isEmpty else {
            throw Console.Error(
                "Offline signing requires both `--signing-cert` and `--signing-key`."
            )
        }
        return OfflineSigningOptions(
            certPath: certPath,
            keyPath: keyPath,
            provisioningProfilePath: provisioningProfilePath,
            entitlementsPath: entitlementsPath
        )
    }

    package func sign(app appURL: URL, workingDir: URL) async throws {
        let certURL = resolvePath(certPath, relativeTo: workingDir)
        let keyURL = resolvePath(keyPath, relativeTo: workingDir)
        let cert = try Certificate(pemOrDER: Data(contentsOf: certURL))
        let keyData = try Data(contentsOf: keyURL)
        guard !keyData.isEmpty else {
            throw Console.Error("Signing private key file '\(keyPath)' is empty.")
        }
        let key = PrivateKey(data: keyData)

        var entitlementMapping: [URL: Data] = [:]
        if let profilePath = provisioningProfilePath {
            let profileURL = resolvePath(profilePath, relativeTo: workingDir)
            let profileData = try Data(contentsOf: profileURL)
            let profile = try Mobileprovision(data: profileData)
            let destProfile = appURL.appendingPathComponent("embedded.mobileprovision")
            try? FileManager.default.removeItem(at: destProfile)
            try profile.data().write(to: destProfile)

            if entitlementsPath == nil {
                let encoder = PropertyListEncoder()
                encoder.outputFormat = .xml
                entitlementMapping[appURL] = try encoder.encode(profile.digest().entitlements)
            }
        }
        if let entitlementsPath {
            let entURL = resolvePath(entitlementsPath, relativeTo: workingDir)
            entitlementMapping[appURL] = try Data(contentsOf: entURL)
        }

        d.out.print("Signing \(appURL.lastPathComponent) offline...")
        try await d.signer.sign(
            app: appURL,
            identity: .real(cert, key),
            entitlementMapping: entitlementMapping,
            deep: true,
            progress: { _ in }
        )
    }

    private func resolvePath(_ path: String, relativeTo workingDir: URL) -> URL {
        if path.hasPrefix("/") {
            return URL(fileURLWithPath: path)
        }
        return workingDir.appendingPathComponent(path)
    }
}
