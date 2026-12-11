import Foundation
import XUtils

/// Allocates and validates unique CFBundleIdentifier values across the root app,
/// app extensions, and embedded frameworks before signing.
public struct BundleIdentityAllocator: Sendable {
    public let appBundleID: String

    public init(appBundleID: String) throws {
        let trimmed = appBundleID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw StringError("App bundleID must not be empty.")
        }
        self.appBundleID = trimmed
    }

    public struct FrameworkRequest: Sendable, Equatable {
        public let name: String
        public let explicitBundleID: String?

        public init(name: String, explicitBundleID: String? = nil) {
            self.name = name
            self.explicitBundleID = explicitBundleID
        }
    }

    /// Returns a map from framework name to validated unique CFBundleIdentifier.
    /// Rejects exact and case-folded collisions against the app ID, extensions, or other frameworks.
    public func allocateFrameworkIDs(
        _ frameworks: [FrameworkRequest],
        reservedBundleIDs: [String] = []
    ) throws -> [String: String] {
        var seenFolded: [String: String] = [appBundleID.lowercased(): "application '\(appBundleID)'"]
        for reserved in reservedBundleIDs {
            let key = reserved.lowercased()
            if let existing = seenFolded[key] {
                throw StringError("Duplicate bundle identifier '\(reserved)' collides with \(existing).")
            }
            seenFolded[key] = "reserved bundle '\(reserved)'"
        }

        var result: [String: String] = [:]
        for fw in frameworks {
            let candidate: String
            if let explicit = fw.explicitBundleID?.trimmingCharacters(in: .whitespacesAndNewlines),
               !explicit.isEmpty {
                candidate = explicit
            } else {
                let suffix = Self.sanitizeComponent(fw.name)
                candidate = "\(appBundleID).\(suffix)"
            }
            let folded = candidate.lowercased()
            if let existing = seenFolded[folded] {
                throw StringError(
                    "Framework '\(fw.name)' bundle identifier '\(candidate)' collides with \(existing). " +
                    "Set an explicit unique bundleID for the framework in xtool.yml."
                )
            }
            seenFolded[folded] = "framework '\(fw.name)'"
            result[fw.name] = candidate
        }
        return result
    }

    public static func sanitizeComponent(_ raw: String) -> String {
        let allowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-"))
        let mapped = raw.unicodeScalars.map { allowed.contains($0) ? Character($0) : "-" }
        let collapsed = String(mapped).trimmingCharacters(in: CharacterSet(charactersIn: "-"))
        return collapsed.isEmpty ? "framework" : collapsed
    }
}
