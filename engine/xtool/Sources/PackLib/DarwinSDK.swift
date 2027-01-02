import Foundation
import XUtils
import Subprocess
import Superutils

public struct DarwinSDK {
    package struct TemporaryBundle: ~Copyable {
        package let url: URL
        private var shouldDelete: Bool

        fileprivate init(url: URL) {
            self.url = url
            self.shouldDelete = true
        }

        package consuming func install(preservingXcodeFrom existing: DarwinSDK? = nil) async throws {
            guard DarwinSDK(bundle: url) != nil else {
                throw StringError("Invalid Darwin SDK at '\(url.nativeFileSystemPath)'")
            }

            // Prepare the new SDK completely before touching any existing installed bundle
            // or moving a 10 GB+ Xcode.app out of it.
            try await DarwinSDK.addHostClangResourceDir(to: url)

            let destination = url.deletingLastPathComponent()
                .appendingPathComponent("darwin.artifactbundle", isDirectory: true)
            try DarwinSDK.writePlatformLinkToolsets(in: url, installedBundle: destination)
            try commitIntoPlace(destination: destination, preservingXcodeFrom: existing)
        }

        private static func canonicalComparablePath(_ url: URL) -> String {
            let resolved = url.standardizedFileURL.resolvingSymlinksInPath().nativeFileSystemPath
            let trimmed = resolved.trimmingCharacters(in: CharacterSet(charactersIn: "/\\"))
            #if os(Windows)
            return trimmed.replacingOccurrences(of: "\\", with: "/").lowercased()
            #else
            return trimmed.isEmpty ? "/" : trimmed
            #endif
        }

        package consuming func commitIntoPlace(
            destination: URL? = nil,
            preservingXcodeFrom existing: DarwinSDK? = nil
        ) throws {
            let fm = FileManager.default
            let targetDestination = destination ?? url.deletingLastPathComponent()
                .appendingPathComponent("darwin.artifactbundle", isDirectory: true)
            let backupURL = targetDestination.deletingLastPathComponent()
                .appendingPathComponent("darwin.artifactbundle.bak-\(UUID().uuidString)", isDirectory: true)
            let hadExisting = fm.fileExists(atPath: targetDestination.nativeFileSystemPath)

            // Capture canonical path equivalence and Xcode.app presence BEFORE relocating targetDestination.
            let targetKey = Self.canonicalComparablePath(targetDestination)
            let existingIsTarget = existing.map {
                Self.canonicalComparablePath($0.bundle) == targetKey
            } ?? false
            let expectedXcode = existing.map {
                fm.fileExists(atPath: $0.bundle.appendingPathComponent("Xcode.app", isDirectory: true).nativeFileSystemPath)
            } ?? false

            if hadExisting {
                try fm.moveItem(at: targetDestination, to: backupURL)
            }

            var movedXcodeToNewBundle = false
            let sourceXcodeURL: URL?
            if let existing {
                if existingIsTarget, hadExisting {
                    sourceXcodeURL = backupURL.appendingPathComponent("Xcode.app", isDirectory: true)
                } else {
                    sourceXcodeURL = existing.bundle.appendingPathComponent("Xcode.app", isDirectory: true)
                }
            } else {
                sourceXcodeURL = nil
            }
            let newXcodeURL = url.appendingPathComponent("Xcode.app", isDirectory: true)

            do {
                if expectedXcode {
                    guard let srcXcode = sourceXcodeURL,
                          fm.fileExists(atPath: srcXcode.nativeFileSystemPath) else {
                        throw StringError(
                            "Refusing to complete SDK swap: expected Xcode.app was not found at backup location."
                        )
                    }
                    try fm.moveItem(at: srcXcode, to: newXcodeURL)
                    movedXcodeToNewBundle = true
                }
                try fm.moveItem(at: url, to: targetDestination)
                shouldDelete = false
            } catch {
                if movedXcodeToNewBundle,
                   let srcXcode = sourceXcodeURL,
                   fm.fileExists(atPath: newXcodeURL.nativeFileSystemPath) {
                    try? fm.moveItem(at: newXcodeURL, to: srcXcode)
                }
                if hadExisting, !fm.fileExists(atPath: targetDestination.nativeFileSystemPath) {
                    try? fm.moveItem(at: backupURL, to: targetDestination)
                }
                throw error
            }

            if hadExisting {
                try? fm.removeItem(at: backupURL)
            }
        }

        deinit {
            if shouldDelete {
                try? FileManager.default.removeItem(at: url)
            }
        }
    }

    public enum Flavor {
        // can't be updated in place
        case slim
        // can be updated in place, includes a whole copy of Xcode.app
        case normal
        // from before the slim/normal split existed (version "develop")
        case legacy
    }

    public let bundle: URL
    public let version: String
    public let flavor: Flavor

    static func swiftPMDirectory(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) throws -> URL {
        if let configurationDirectory = environment["XDG_CONFIG_HOME"], !configurationDirectory.isEmpty {
            guard isAbsoluteHostPath(configurationDirectory) else {
                throw StringError("XDG_CONFIG_HOME must be an absolute path: '\(configurationDirectory)'")
            }
            return URL(fileURLWithPath: configurationDirectory, isDirectory: true)
                .appendingPathComponent("swiftpm", isDirectory: true)
        } else {
            return homeDirectory.appendingPathComponent(".swiftpm", isDirectory: true)
        }
    }

    private static func swiftSDKsDirectory(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) throws -> URL {
        try swiftPMDirectory(environment: environment, homeDirectory: homeDirectory)
            .appendingPathComponent("swift-sdks", isDirectory: true)
    }

    public init?(bundle: URL) {
        self.bundle = bundle
        if let version = try? Data(contentsOf: bundle.appendingPathComponent("darwin-sdk-version.txt")) {
            self.version = String(decoding: version, as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
        } else if ["darwin.xtoolsdk", "darwin.artifactbundle", "darwin.artifactbundle.tmp"].contains(bundle.lastPathComponent) {
            self.version = "develop"
        } else {
            return nil
        }

        if version == "develop" {
            self.flavor = .legacy
        } else if bundle.appendingPathComponent("Xcode.app").dirExists {
            self.flavor = .normal
        } else {
            self.flavor = .slim
        }
    }

    package static func prepareTemporaryBundle(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser
    ) throws -> TemporaryBundle {
        let sdksDirectory = try swiftSDKsDirectory(environment: environment, homeDirectory: homeDirectory)
        try FileManager.default.createDirectory(at: sdksDirectory, withIntermediateDirectories: true)
        let bundle = sdksDirectory.appendingPathComponent("darwin.artifactbundle.tmp", isDirectory: true)
        if FileManager.default.fileExists(atPath: bundle.nativeFileSystemPath) {
            try FileManager.default.removeItem(at: bundle)
        }
        return TemporaryBundle(url: bundle)
    }

    private static func addHostClangResourceDir(to sdk: URL) async throws {
        struct SwiftTargetInfo: Decodable {
            struct Paths: Decodable {
                let runtimeResourcePath: String
            }
            let paths: Paths
        }

        let process = try await Subprocess.run(
            .path(try await BuildSettings.swiftcURL()),
            arguments: ["-print-target-info"],
            output: .data(limit: .max)
        ).checkSuccess()
        let targetInfo = try JSONDecoder().decode(
            SwiftTargetInfo.self,
            from: process.standardOutput
        )
        let hostClangResources = URL(filePath: targetInfo.paths.runtimeResourcePath).appending(path: "clang")
        let hostInclude = hostClangResources.appending(path: "include")
        let sdkInclude = sdk.appending(path: "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/include")
        try await FileManager.default.copyItem(at: hostInclude, to: sdkInclude, preserveOwner: false)
    }

    /// Writes per-platform SwiftPM toolset files referencing the installed bundle's
    /// SDK root (`-isysroot`) and Apple compiler-rt clang resource directory (`-resource-dir`)
    /// so direct `swift build` / `swift test` invocations on Linux link Darwin products
    /// without manual `-Xswiftc -Xclang-linker` workarounds.
    package static func writePlatformLinkToolsets(
        in stagingURL: URL,
        installedBundle: URL
    ) throws {
        let manifestURL = stagingURL.appendingPathComponent("swift-sdk.json")
        let baseToolsetURL = stagingURL.appendingPathComponent("toolset.json")
        guard FileManager.default.fileExists(atPath: manifestURL.nativeFileSystemPath),
              FileManager.default.fileExists(atPath: baseToolsetURL.nativeFileSystemPath),
              var manifest = try JSONSerialization.jsonObject(with: Data(contentsOf: manifestURL)) as? [String: Any],
              var targetTriples = manifest["targetTriples"] as? [String: Any],
              let baseToolset = try JSONSerialization.jsonObject(
                with: Data(contentsOf: baseToolsetURL)
              ) as? [String: Any] else {
            return
        }

        var wroteToolset: Set<String> = []
        var updatedManifest = false
        for (triple, rawEntry) in targetTriples {
            guard var entry = rawEntry as? [String: Any],
                  let platform = linkPlatform(forTriple: triple),
                  let sdkRootRel = entry["sdkRootPath"] as? String,
                  stagingURL.appendingPathComponent(sdkRootRel, isDirectory: true).dirExists else {
                continue
            }

            let toolsetFilename = "toolset-\(platform.sdkDirPlatform).json"
            if wroteToolset.insert(toolsetFilename).inserted {
                let toolset = buildPlatformToolset(
                    baseToolset: baseToolset,
                    entry: entry,
                    platform: platform,
                    sdkRootRel: sdkRootRel,
                    stagingURL: stagingURL,
                    installedBundle: installedBundle
                )
                let toolsetData = try JSONSerialization.data(
                    withJSONObject: toolset,
                    options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
                )
                try toolsetData.write(to: stagingURL.appendingPathComponent(toolsetFilename), options: .atomic)
            }

            entry["toolsetPaths"] = [toolsetFilename]
            targetTriples[triple] = entry
            updatedManifest = true
        }

        guard updatedManifest else { return }
        manifest["targetTriples"] = targetTriples
        let updatedData = try JSONSerialization.data(
            withJSONObject: manifest,
            options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        )
        try updatedData.write(to: manifestURL, options: .atomic)
    }

    // swiftlint:disable:next function_parameter_count
    private static func buildPlatformToolset(
        baseToolset: [String: Any],
        entry: [String: Any],
        platform: AppleBuildDestination.Platform,
        sdkRootRel: String,
        stagingURL: URL,
        installedBundle: URL
    ) -> [String: Any] {
        var toolset = baseToolset
        var swiftCompiler = (toolset["swiftCompiler"] as? [String: Any]) ?? [:]
        var extraOptions = (swiftCompiler["extraCLIOptions"] as? [String]) ?? []

        let rawInstalledSDKPath = installedBundle
            .appendingPathComponent(sdkRootRel, isDirectory: true)
            .standardizedFileURL.nativeFileSystemPath
        let installedSDKPath: String
        #if os(Windows)
        installedSDKPath = rawInstalledSDKPath.replacingOccurrences(of: "\\", with: "/")
        #else
        installedSDKPath = rawInstalledSDKPath
        #endif
        if !hasClangLinkerFlag("-isysroot", in: extraOptions) {
            extraOptions += ["-Xclang-linker", "-isysroot", "-Xclang-linker", installedSDKPath]
        }
        #if os(Windows)
        let ldPath = installedBundle
            .appendingPathComponent("toolset/bin/ld64.lld.exe")
            .standardizedFileURL.nativeFileSystemPath
            .replacingOccurrences(of: "\\", with: "/")
        if !hasClangLinkerFlag("--ld-path", in: extraOptions) {
            extraOptions += ["-Xclang-linker", "--ld-path=\(ldPath)"]
        }
        #endif

        let stagedSwiftResources: URL? = (entry["swiftResourcesPath"] as? String)
            .map { stagingURL.appendingPathComponent($0, isDirectory: true) }
            .flatMap { $0.dirExists ? $0 : nil }
        if let stagedClang = AppleBuildDestination.resolveClangResourceDir(
            bundle: stagingURL,
            swiftResources: stagedSwiftResources,
            platform: platform
        ), !hasClangLinkerFlag("-resource-dir", in: extraOptions) {
            let installedClangPath = remapPath(
                stagedClang.standardizedFileURL.nativeFileSystemPath,
                from: stagingURL.standardizedFileURL.nativeFileSystemPath,
                to: installedBundle
            )
            extraOptions += ["-Xclang-linker", "-resource-dir", "-Xclang-linker", installedClangPath]
        }

        swiftCompiler["extraCLIOptions"] = extraOptions
        toolset["swiftCompiler"] = swiftCompiler
        return toolset
    }

    private static func remapPath(_ path: String, from stagingRootPath: String, to installedBundle: URL) -> String {
        let normPath = path.replacingOccurrences(of: "\\", with: "/")
        let normRoot = stagingRootPath.replacingOccurrences(of: "\\", with: "/")
        let prefix = normRoot.hasSuffix("/") ? normRoot : normRoot + "/"
        guard normPath.hasPrefix(prefix) else { return normPath }
        let relative = String(normPath.dropFirst(prefix.count))
        let dst = installedBundle.appendingPathComponent(relative, isDirectory: true).standardizedFileURL
        #if os(Windows)
        return dst.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
        #else
        return dst.nativeFileSystemPath
        #endif
    }

    private static func linkPlatform(forTriple triple: String) -> AppleBuildDestination.Platform? {
        if triple.contains("-ios-simulator") {
            return .iosSimulator
        }
        if triple.contains("-ios") {
            return .iosDevice
        }
        if triple.contains("-tvos-simulator") {
            return .tvosSimulator
        }
        if triple.contains("-tvos") {
            return .tvosDevice
        }
        if triple.contains("-watchos-simulator") {
            return .watchosSimulator
        }
        if triple.contains("-watchos") {
            return .watchosDevice
        }
        if triple.contains("-xros-simulator") || triple.contains("-visionos-simulator") {
            return .xrosSimulator
        }
        if triple.contains("-xros") || triple.contains("-visionos") {
            return .xrosDevice
        }
        if triple.contains("-macos") || triple.contains("-darwin") {
            return .macos
        }
        return nil
    }

    private static func hasClangLinkerFlag(_ flag: String, in options: [String]) -> Bool {
        guard options.count >= 2 else { return false }
        for idx in 0 ..< (options.count - 1) where options[idx] == "-Xclang-linker" {
            let arg = options[idx + 1]
            if arg == flag || arg.hasPrefix("\(flag)=") {
                return true
            }
        }
        return false
    }

    public static func current() throws -> DarwinSDK? {
        let bundle = try swiftSDKsDirectory().appendingPathComponent("darwin.artifactbundle", isDirectory: true)
        guard bundle.dirExists else { return nil }
        return DarwinSDK(bundle: bundle)
    }

    public func remove() throws {
        try FileManager.default.removeItem(at: bundle)
    }
}
