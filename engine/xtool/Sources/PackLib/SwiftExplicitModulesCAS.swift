import Crypto
import Foundation
import Subprocess
import XUtils

/// Detected Swift 6 explicit-module and LLVM CAS compiler flags from `swiftc -help-hidden`.
public struct ToolchainCASCapabilities: Sendable, Codable, Equatable {
    public let explicitModuleBuild: Bool
    public let casPath: Bool
    public let cacheCompileJob: Bool
    public let scannerPrefixMapPaths: Bool
    public let toolchainFingerprint: String

    public static func unsupported(fingerprint: String = "") -> ToolchainCASCapabilities {
        ToolchainCASCapabilities(
            explicitModuleBuild: false,
            casPath: false,
            cacheCompileJob: false,
            scannerPrefixMapPaths: false,
            toolchainFingerprint: fingerprint
        )
    }

    public init(
        explicitModuleBuild: Bool,
        casPath: Bool,
        cacheCompileJob: Bool,
        scannerPrefixMapPaths: Bool,
        toolchainFingerprint: String
    ) {
        self.explicitModuleBuild = explicitModuleBuild
        self.casPath = casPath
        self.cacheCompileJob = cacheCompileJob
        self.scannerPrefixMapPaths = scannerPrefixMapPaths
        self.toolchainFingerprint = toolchainFingerprint
    }

    /// True when the toolchain supports explicit module builds with prefix mapping and LLVM CAS.
    public var supportsPrivateRelocatableCAS: Bool {
        explicitModuleBuild && casPath && cacheCompileJob
    }
}

/// Real host paths canonicalized via `-scanner-prefix-map-paths` so explicit Darwin SDK modules
/// and private CAS entries remain relocatable across runner temp dirs and workspaces.
public struct SwiftPrefixMapPaths: Sendable, Equatable {
    public var sdkRoot: String?
    public var toolchainRoot: String?
    public var bridgingHeaderDir: String?
    public var macroPluginDir: String?
    public var projectRoot: String?

    public init(
        sdkRoot: String? = nil,
        toolchainRoot: String? = nil,
        bridgingHeaderDir: String? = nil,
        macroPluginDir: String? = nil,
        projectRoot: String? = nil
    ) {
        self.sdkRoot = sdkRoot
        self.toolchainRoot = toolchainRoot
        self.bridgingHeaderDir = bridgingHeaderDir
        self.macroPluginDir = macroPluginDir
        self.projectRoot = projectRoot
    }

    /// Deterministic `(realPath, virtualPrefix)` pairs canonicalized with forward slashes.
    public func mappings() -> [(real: String, virtual: String)] {
        let candidates: [(String?, String)] = [
            (sdkRoot, "/^sdk"),
            (toolchainRoot, "/^tc"),
            (bridgingHeaderDir, "/^bridge"),
            (macroPluginDir, "/^macros"),
            (projectRoot, "/^src"),
        ]
        var seen: Set<String> = []
        var out: [(real: String, virtual: String)] = []
        for (raw, virtualPrefix) in candidates {
            guard let raw, !raw.isEmpty else { continue }
            let normalized = SwiftExplicitModulesCAS.normalizeMapPath(raw)
            guard !normalized.isEmpty, seen.insert(normalized).inserted else { continue }
            out.append((normalized, virtualPrefix))
        }
        return out
    }
}

/// User/CI acceleration configuration resolved from CLI flags and environment variables.
public struct SwiftBuildAccelerationConfig: Sendable, Equatable {
    public let explicitModules: Bool
    public let casDirectory: String?
    public let hotReload: Bool

    public init(
        explicitModules: Bool = false,
        casDirectory: String? = nil,
        hotReload: Bool = false
    ) {
        self.explicitModules = explicitModules
        self.casDirectory = casDirectory
        self.hotReload = hotReload
    }

    public static func resolve(
        explicitModules: Bool? = nil,
        casDirectory: String? = nil,
        hotReload: Bool? = nil,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> SwiftBuildAccelerationConfig {
        let envExplicit = Self.parseTruthyEnv("DARWINKIT_SWIFT_EXPLICIT_MODULES", in: environment)
        let resolvedExplicit = explicitModules ?? envExplicit
        let rawCAS = casDirectory ?? Self.lookupEnv("DARWINKIT_SWIFT_CAS_DIR", in: environment)
        let trimmedCAS = rawCAS?.trimmingCharacters(in: .whitespacesAndNewlines)
        let resolvedCAS = (trimmedCAS?.isEmpty == false) ? trimmedCAS : nil
        let envHotReload = Self.parseTruthyEnv("DARWINKIT_HOT_RELOAD", in: environment)
        let resolvedHotReload = hotReload ?? envHotReload
        return SwiftBuildAccelerationConfig(
            explicitModules: resolvedExplicit,
            casDirectory: resolvedCAS,
            hotReload: resolvedHotReload
        )
    }

    private static func lookupEnv(_ key: String, in environment: [String: String]) -> String? {
        #if os(Windows)
        return environment.first { $0.key.caseInsensitiveCompare(key) == .orderedSame }?.value
        #else
        return environment[key]
        #endif
    }

    private static func parseTruthyEnv(_ key: String, in environment: [String: String]) -> Bool {
        guard let raw = lookupEnv(key, in: environment)?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() else {
            return false
        }
        return raw == "1" || raw == "true" || raw == "yes" || raw == "on"
    }
}

private actor SwiftCASProbeCacheStore {
    private var memory: [String: ToolchainCASCapabilities] = [:]

    func get(fingerprint: String, diskURL: URL) -> ToolchainCASCapabilities? {
        if let hit = memory[fingerprint] {
            return hit
        }
        if let data = try? Data(contentsOf: diskURL),
           let diskMap = try? JSONDecoder().decode([String: ToolchainCASCapabilities].self, from: data),
           let hit = diskMap[fingerprint] {
            memory[fingerprint] = hit
            return hit
        }
        return nil
    }

    func put(_ caps: ToolchainCASCapabilities, diskURL: URL) {
        memory[caps.toolchainFingerprint] = caps
        var diskMap: [String: ToolchainCASCapabilities] = [:]
        if let data = try? Data(contentsOf: diskURL),
           let existing = try? JSONDecoder().decode([String: ToolchainCASCapabilities].self, from: data) {
            diskMap = existing
        }
        diskMap[caps.toolchainFingerprint] = caps
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        if let encoded = try? encoder.encode(diskMap) {
            try? FileManager.default.createDirectory(
                at: diskURL.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            try? encoded.write(to: diskURL, options: .atomic)
        }
    }

    func clearMemory() {
        memory.removeAll()
    }
}

/// Swift 6 Explicit Modules, gated private relocatable CAS, and hot-reload compiler flag plumbing.
public enum SwiftExplicitModulesCAS {
    public static let implicitDynamicFlags: [String] = [
        "-Xfrontend", "-enable-implicit-dynamic",
        "-Xfrontend", "-enable-private-imports",
    ]

    private static let probeCache = SwiftCASProbeCacheStore()
    private static let hexDigits: [UInt8] = Array("0123456789abcdef".utf8)

    private static var defaultCacheFileURL: URL {
        XToolCache.directory.appendingPathComponent("swiftc-cas-probe-v1.json")
    }

    /// Normalizes a filesystem path for `-scanner-prefix-map-paths` (forward slashes, trimmed trailing slash).
    public static func normalizeMapPath(_ raw: String) -> String {
        var s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "\\", with: "/")
        while s.count > 1 && s.hasSuffix("/") {
            s.removeLast()
        }
        return s
    }

    /// Parses `swiftc -help-hidden` output for explicit module and CAS flag support on flag boundaries.
    public static func parseHelpHiddenOutput(
        _ output: String,
        fingerprint: String
    ) -> ToolchainCASCapabilities {
        ToolchainCASCapabilities(
            explicitModuleBuild: containsFlag("-explicit-module-build", in: output),
            casPath: containsFlag("-cas-path", in: output),
            cacheCompileJob: containsFlag("-cache-compile-job", in: output),
            scannerPrefixMapPaths: containsFlag("-scanner-prefix-map-paths", in: output),
            toolchainFingerprint: fingerprint
        )
    }

    /// Computes a stable toolchain fingerprint from canonical `swiftc` path + size + mtime.
    public static func computeToolchainFingerprint(
        swiftcPath: String,
        versionHint: String? = nil
    ) -> String {
        let resolvedURL = URL(fileURLWithPath: swiftcPath).resolvingSymlinksInPath()
        let canonical = normalizeMapPath(resolvedURL.nativeFileSystemPath)
        var size: UInt64 = 0
        var mtime: Int64 = 0
        if let attrs = try? FileManager.default.attributesOfItem(atPath: resolvedURL.nativeFileSystemPath) {
            if let num = attrs[.size] as? NSNumber {
                size = num.uint64Value
            }
            if let date = attrs[.modificationDate] as? Date {
                mtime = Int64(date.timeIntervalSince1970)
            }
        }
        let material = "\(canonical)|\(size)|\(mtime)|\(versionHint ?? "")"
        let digest = SHA256.hash(data: Data(material.utf8))
        return hexEncode(digest)
    }

    /// Probes `swiftc -help-hidden` once per toolchain fingerprint (cached in memory and on disk).
    /// Fails open cleanly to `.unsupported(...)` if the compiler cannot be executed or lacks flags.
    public static func probeToolchain(
        swiftcPath: String,
        cacheFileURL: URL? = nil,
        versionHint: String? = nil
    ) async -> ToolchainCASCapabilities {
        let fingerprint = computeToolchainFingerprint(swiftcPath: swiftcPath, versionHint: versionHint)
        let diskURL = cacheFileURL ?? defaultCacheFileURL
        if let cached = await probeCache.get(fingerprint: fingerprint, diskURL: diskURL) {
            return cached
        }
        let caps: ToolchainCASCapabilities
        do {
            let result = try await Subprocess.run(
                .path(FilePath(swiftcPath)),
                arguments: ["-help-hidden"],
                environment: HostToolEnvironment.child(),
                output: .string(limit: 4 * 1024 * 1024),
                error: .string(limit: 1 * 1024 * 1024)
            )
            if result.terminationStatus.isSuccess {
                let combined = result.standardOutput + "\n" + result.standardError
                caps = parseHelpHiddenOutput(combined, fingerprint: fingerprint)
            } else {
                caps = .unsupported(fingerprint: fingerprint)
            }
        } catch {
            caps = .unsupported(fingerprint: fingerprint)
        }
        await probeCache.put(caps, diskURL: diskURL)
        return caps
    }

    /// Validates that `casDirectory` is strictly a local, non-source-tree directory so proprietary
    /// Apple SDK modules are never uploaded, committed, or redistributed.
    /// Creates the directory with a `.gitignore` (`*`) and `.darwinkit-private-cas` marker on success.
    public static func validateAndPreparePrivateCASDirectory(
        _ rawPath: String,
        projectRoot: URL? = nil,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> String? {
        let trimmed = rawPath.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let lower = trimmed.lowercased()
        // Never accept remote URLs or public-upload modes for proprietary Apple SDK module CAS.
        if lower.hasPrefix("http://")
            || lower.hasPrefix("https://")
            || lower.hasPrefix("s3://")
            || lower.hasPrefix("gs://")
            || lower.hasPrefix("file://") {
            return nil
        }
        let uploadRaw: String? = {
            #if os(Windows)
            return environment.first { $0.key.caseInsensitiveCompare("DARWINKIT_PUBLIC_UPLOAD") == .orderedSame }?.value
            #else
            return environment["DARWINKIT_PUBLIC_UPLOAD"]
            #endif
        }()
        let uploadFlag = uploadRaw?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if uploadFlag == "1" || uploadFlag == "true" || uploadFlag == "yes" {
            return nil
        }
        let casURL = canonicalizeWithExistingAncestor(URL(fileURLWithPath: trimmed, isDirectory: true))
        let normCAS = normalizeMapPath(casURL.nativeFileSystemPath)
        let resolvedProjectRoot = projectRoot.map { canonicalizeWithExistingAncestor($0) }
        if let resolvedProjectRoot {
            let normProject = normalizeMapPath(resolvedProjectRoot.nativeFileSystemPath)
            #if os(Windows)
            let casCmp = normCAS.lowercased()
            let projCmp = normProject.lowercased()
            #else
            let casCmp = normCAS
            let projCmp = normProject
            #endif
            if !projCmp.isEmpty && (casCmp == projCmp || casCmp.hasPrefix(projCmp + "/")) {
                return nil
            }
        }
        let fm = FileManager.default
        do {
            try fm.createDirectory(at: casURL, withIntermediateDirectories: true)
            let finalCAS = casURL.resolvingSymlinksInPath().standardizedFileURL
            if let resolvedProjectRoot {
                let finalNormCAS = normalizeMapPath(finalCAS.nativeFileSystemPath)
                let normProject = normalizeMapPath(resolvedProjectRoot.nativeFileSystemPath)
                #if os(Windows)
                let casCmp = finalNormCAS.lowercased()
                let projCmp = normProject.lowercased()
                #else
                let casCmp = finalNormCAS
                let projCmp = normProject
                #endif
                if !projCmp.isEmpty && (casCmp == projCmp || casCmp.hasPrefix(projCmp + "/")) {
                    return nil
                }
            }
            let gitignoreURL = finalCAS.appendingPathComponent(".gitignore")
            if !fm.fileExists(atPath: gitignoreURL.nativeFileSystemPath) {
                try Data("*\n".utf8).write(to: gitignoreURL, options: .atomic)
            }
            let markerURL = finalCAS.appendingPathComponent(".darwinkit-private-cas")
            if !fm.fileExists(atPath: markerURL.nativeFileSystemPath) {
                try Data("private-local-only=1\n".utf8).write(to: markerURL, options: .atomic)
            }
            return finalCAS.nativeFileSystemPath
        } catch {
            return nil
        }
    }

    private static func canonicalizeWithExistingAncestor(_ url: URL) -> URL {
        let fm = FileManager.default
        var current = url.standardizedFileURL
        var tail: [String] = []
        while !fm.fileExists(atPath: current.nativeFileSystemPath) {
            let parent = current.deletingLastPathComponent()
            if parent.nativeFileSystemPath == current.nativeFileSystemPath {
                break
            }
            tail.append(current.lastPathComponent)
            current = parent
        }
        var resolved = current.resolvingSymlinksInPath().standardizedFileURL
        for component in tail.reversed() {
            resolved.appendPathComponent(component)
        }
        return resolved.standardizedFileURL
    }

    /// Computes explicit-module, scanner-prefix-map, and private CAS flags for either direct `swiftc`
    /// (`wrapForSwiftPM == false`) or `swift build` (`wrapForSwiftPM == true`).
    /// Fails open cleanly to `[]` whenever the feature is disabled or unsupported by the toolchain.
    public static func buildSwiftcAccelerationFlags(
        config: SwiftBuildAccelerationConfig,
        capabilities: ToolchainCASCapabilities,
        paths: SwiftPrefixMapPaths,
        projectRoot: URL? = nil,
        environment: [String: String] = ProcessInfo.processInfo.environment,
        wrapForSwiftPM: Bool
    ) -> [String] {
        guard config.explicitModules, capabilities.explicitModuleBuild else {
            return []
        }
        var rawFlags: [String] = ["-explicit-module-build"]
        if capabilities.scannerPrefixMapPaths {
            for mapping in paths.mappings() {
                rawFlags += ["-scanner-prefix-map-paths", mapping.real, mapping.virtual]
            }
        }
        if let requestedCAS = config.casDirectory,
           capabilities.supportsPrivateRelocatableCAS,
           let validatedCAS = validateAndPreparePrivateCASDirectory(
               requestedCAS,
               projectRoot: projectRoot,
               environment: environment
           ) {
            rawFlags += ["-cache-compile-job", "-cas-path", validatedCAS]
        }
        if wrapForSwiftPM {
            return rawFlags.flatMap { ["-Xswiftc", $0] }
        }
        return rawFlags
    }

    /// Returns `-Xfrontend -enable-implicit-dynamic -Xfrontend -enable-private-imports` flags
    /// (wrapped with `-Xswiftc` for `swift build` invocations when `wrapForSwiftPM == true`).
    public static func hotReloadFlags(wrapForSwiftPM: Bool) -> [String] {
        if wrapForSwiftPM {
            return implicitDynamicFlags.flatMap { ["-Xswiftc", $0] }
        }
        return implicitDynamicFlags
    }

    package static func resetMemoryProbeCacheForTesting() async {
        await probeCache.clearMemory()
    }

    private static func containsFlag(_ flag: String, in text: String) -> Bool {
        var searchRange = text.startIndex..<text.endIndex
        while let found = text.range(of: flag, options: [], range: searchRange) {
            let leadingOK: Bool
            if found.lowerBound == text.startIndex {
                leadingOK = true
            } else {
                let prev = text[text.index(before: found.lowerBound)]
                leadingOK = prev.isWhitespace || prev == "," || prev == "(" || prev == "["
            }
            let trailingOK: Bool
            if found.upperBound == text.endIndex {
                trailingOK = true
            } else {
                let next = text[found.upperBound]
                trailingOK = next.isWhitespace || next == "=" || next == "<" || next == "," || next == ")" || next == "]"
            }
            if leadingOK && trailingOK {
                return true
            }
            searchRange = found.upperBound..<text.endIndex
        }
        return false
    }

    private static func hexEncode(_ bytes: some Sequence<UInt8>) -> String {
        var out: [UInt8] = []
        for byte in bytes {
            out.append(hexDigits[Int(byte >> 4)])
            out.append(hexDigits[Int(byte & 0x0F)])
        }
        return String(decoding: out, as: UTF8.self)
    }
}
