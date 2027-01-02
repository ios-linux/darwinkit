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

    package static func embeddedProvisioningProfileURL(for appURL: URL) -> URL {
        let macOSContents = appURL.appendingPathComponent("Contents", isDirectory: true)
        if FileManager.default.fileExists(atPath: macOSContents.appendingPathComponent("Info.plist").nativeFileSystemPath) {
            return macOSContents.appendingPathComponent("embedded.provisionprofile")
        }
        return appURL.appendingPathComponent("embedded.mobileprovision")
    }

    package static func bundleIdentifier(for appURL: URL) -> String? {
        for rel in ["Contents/Info.plist", "Info.plist"] {
            let plistURL = appURL.appendingPathComponent(rel)
            guard let data = try? Data(contentsOf: plistURL),
                  let dict = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any],
                  let bid = dict["CFBundleIdentifier"] as? String,
                  !bid.isEmpty else {
                continue
            }
            return bid
        }
        return nil
    }

    /// Expands wildcard provisioning profile identifiers (`TEAMID.*` or `TEAMID.com.example.*`)
    /// using the app bundle's concrete `CFBundleIdentifier` so iOS AMFI / `installd` never reject
    /// offline-signed bundles with `0xe8008016`.
    package static func expandWildcardIdentifier(_ value: String, bundleIdentifier: String) -> String {
        guard value.hasSuffix("*"), let dot = value.firstIndex(of: ".") else {
            return value
        }
        let team = String(value[..<dot])
        guard !team.isEmpty else { return value }
        let pattern = String(value[value.index(after: dot)...])
        if pattern == "*" {
            return "\(team).\(bundleIdentifier)"
        }
        if pattern.hasSuffix(".*") {
            let requiredPrefix = String(pattern.dropLast(1)) // keeps trailing "."
            if bundleIdentifier.hasPrefix(requiredPrefix) {
                return "\(team).\(bundleIdentifier)"
            }
        }
        return value
    }

    /// Serializes entitlements extracted from `profile` to XML plist data, expanding wildcard
    /// `application-identifier`, `com.apple.application-identifier`, and `keychain-access-groups`
    /// entries when `bundleIdentifier` is available.
    package static func resolveProfileEntitlements(
        from profile: Mobileprovision,
        bundleIdentifier: String?
    ) throws -> Data {
        let encoder = PropertyListEncoder()
        encoder.outputFormat = .xml
        let rawData = try encoder.encode(profile.digest().entitlements)
        guard let bundleIdentifier, !bundleIdentifier.isEmpty,
              var dict = try PropertyListSerialization.propertyList(from: rawData, format: nil) as? [String: Any] else {
            return rawData
        }
        var changed = false
        for key in ["application-identifier", "com.apple.application-identifier"] {
            if let current = dict[key] as? String {
                let expanded = expandWildcardIdentifier(current, bundleIdentifier: bundleIdentifier)
                if expanded != current {
                    dict[key] = expanded
                    changed = true
                }
            }
        }
        if let groups = dict["keychain-access-groups"] as? [String] {
            let expandedGroups = groups.map { expandWildcardIdentifier($0, bundleIdentifier: bundleIdentifier) }
            if expandedGroups != groups {
                dict["keychain-access-groups"] = expandedGroups
                changed = true
            }
        }
        guard changed else { return rawData }
        return try PropertyListSerialization.data(fromPropertyList: dict, format: .xml, options: 0)
    }

    package static func resolveProfileEntitlements(
        from profile: Mobileprovision,
        for appURL: URL
    ) throws -> Data {
        try resolveProfileEntitlements(from: profile, bundleIdentifier: bundleIdentifier(for: appURL))
    }

    package func sign(app appURL: URL, workingDir: URL, deep: Bool = true) async throws {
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
            let destProfile = Self.embeddedProvisioningProfileURL(for: appURL)
            try? FileManager.default.removeItem(at: destProfile)
            try profile.data().write(to: destProfile)

            if entitlementsPath == nil {
                entitlementMapping[appURL] = try Self.resolveProfileEntitlements(from: profile, for: appURL)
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
            deep: deep,
            progress: { _ in }
        )
    }

    private func resolvePath(_ path: String, relativeTo workingDir: URL) -> URL {
        SignCommand.resolvePath(path, relativeTo: workingDir)
    }
}
