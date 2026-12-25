import Foundation
import XUtils

/// Destination-aware Apple target description separating architecture, platform, SDK,
/// Kotlin/Native target, Gradle target name, and minimum OS version.
public struct AppleBuildDestination: Sendable, Codable, Equatable {
    public enum Platform: String, Sendable, Codable, Equatable {
        case iosSimulator = "iPhoneSimulator"
        case iosDevice = "iPhoneOS"
        case macos = "MacOSX"

        public var sdkDirPlatform: String { rawValue }

        public var toolchainPlatformDir: String {
            switch self {
            case .iosSimulator: "iphonesimulator"
            case .iosDevice: "iphoneos"
            case .macos: "macosx"
            }
        }

        public var machOPlatform: String {
            switch self {
            case .iosSimulator: "ios-simulator"
            case .iosDevice: "ios"
            case .macos: "macos"
            }
        }

        public var clangRuntimeSuffix: String {
            switch self {
            case .iosSimulator: "iossim"
            case .iosDevice: "ios"
            case .macos: "osx"
            }
        }
    }

    public let triple: String
    public let architecture: String
    public let platform: Platform
    public let minimumOS: String
    public let sdkKey: String
    public let clangTriple: String
    public let konanTarget: String
    public let gradleTarget: String
    public let sdkRootPath: String?
    public let toolsetBinPath: String?
    public let swiftResourcesPath: String?
    public let swiftPlatformLibPath: String?
    public let clangResourceDirPath: String?

    public var isSimulator: Bool {
        platform == .iosSimulator
    }

    public static func resolve(
        triple: String,
        minimumOS: String,
        darwinSDK: DarwinSDK? = nil
    ) throws -> AppleBuildDestination {
        let components = triple.split(separator: "-").map(String.init)
        guard let arch = components.first, !arch.isEmpty else {
            throw StringError("Invalid Apple target triple: '\(triple)'")
        }
        guard components.contains("apple") else {
            throw StringError("Unsupported non-Apple target triple: '\(triple)'")
        }
        let isMacOS = components.contains { $0.hasPrefix("macos") || $0.hasPrefix("darwin") }
        let isSim = !isMacOS && components.contains("simulator")
        let platform: Platform = isMacOS ? .macos : (isSim ? .iosSimulator : .iosDevice)
        let sdkKey: String
        let konanTarget: String
        let gradleTarget: String
        switch (arch, platform) {
        case ("arm64", .iosSimulator):
            sdkKey = "arm64-apple-ios-simulator"
            konanTarget = "ios_simulator_arm64"
            gradleTarget = "iosSimulatorArm64"
        case ("x86_64", .iosSimulator):
            sdkKey = "x86_64-apple-ios-simulator"
            konanTarget = "ios_x64"
            gradleTarget = "iosX64"
        case ("arm64", .iosDevice):
            sdkKey = "arm64-apple-ios"
            konanTarget = "ios_arm64"
            gradleTarget = "iosArm64"
        case ("arm64", .macos):
            sdkKey = "arm64-apple-macos"
            konanTarget = "macos_arm64"
            gradleTarget = "macosArm64"
        case ("x86_64", .macos):
            sdkKey = "x86_64-apple-macos"
            konanTarget = "macos_x64"
            gradleTarget = "macosX64"
        default:
            throw StringError("Unsupported Apple destination triple: '\(triple)'")
        }

        let clangTriple: String = switch platform {
        case .iosSimulator: "\(arch)-apple-ios\(minimumOS)-simulator"
        case .iosDevice: "\(arch)-apple-ios\(minimumOS)"
        case .macos: "\(arch)-apple-macos\(minimumOS)"
        }

        let paths = try resolveSDKPaths(darwinSDK: darwinSDK, sdkKey: sdkKey, platform: platform)

        return AppleBuildDestination(
            triple: triple,
            architecture: arch,
            platform: platform,
            minimumOS: minimumOS,
            sdkKey: sdkKey,
            clangTriple: clangTriple,
            konanTarget: konanTarget,
            gradleTarget: gradleTarget,
            sdkRootPath: paths.sdkRoot?.nativeFileSystemPath,
            toolsetBinPath: paths.toolsetBin?.nativeFileSystemPath,
            swiftResourcesPath: paths.swiftResources?.nativeFileSystemPath,
            swiftPlatformLibPath: paths.swiftPlatformLib?.nativeFileSystemPath,
            clangResourceDirPath: paths.clangResourceDir?.nativeFileSystemPath
        )
    }

    /// Discovers genuine Apple Swift back-deployment compatibility archives present in the
    /// resolved toolchain platform directory. Never synthesizes or stubs archives.
    public func availableSwiftCompatibilityArchives() -> [URL] {
        guard let libPath = swiftPlatformLibPath else { return [] }
        let libDir = URL(fileURLWithPath: libPath, isDirectory: true)
        guard let entries = try? FileManager.default.contentsOfDirectory(
            at: libDir,
            includingPropertiesForKeys: nil
        ) else {
            return []
        }
        return entries
            .filter { url in
                let name = url.lastPathComponent
                return name.hasPrefix("libswiftCompatibility") && name.hasSuffix(".a")
            }
            .sorted { $0.lastPathComponent < $1.lastPathComponent }
    }

    private struct ResolvedSDKPaths {
        let sdkRoot: URL?
        let toolsetBin: URL?
        let swiftResources: URL?
        let swiftPlatformLib: URL?
        let clangResourceDir: URL?
    }

    private struct SwiftSDKManifest: Decodable {
        struct TripleEntry: Decodable {
            let sdkRootPath: String?
            let swiftResourcesPath: String?
        }
        let targetTriples: [String: TripleEntry]
    }

    private static func resolveSDKPaths(
        darwinSDK: DarwinSDK?,
        sdkKey: String,
        platform: Platform
    ) throws -> ResolvedSDKPaths {
        guard let darwinSDK else {
            #if os(macOS)
            return resolveMacOSHostSDKPaths(platform: platform)
            #else
            return ResolvedSDKPaths(
                sdkRoot: nil,
                toolsetBin: nil,
                swiftResources: nil,
                swiftPlatformLib: nil,
                clangResourceDir: nil
            )
            #endif
        }
        let bundle = darwinSDK.bundle
        let manifestURL = bundle.appendingPathComponent("swift-sdk.json")
        let manifest = (try? Data(contentsOf: manifestURL))
            .flatMap { try? JSONDecoder().decode(SwiftSDKManifest.self, from: $0) }
        let entry = manifest?.targetTriples[sdkKey]
            ?? (platform == .macos
                ? manifest?.targetTriples[sdkKey.replacingOccurrences(of: "-macos", with: "-macosx")]
                : nil)
        let manifestSDK = entry?.sdkRootPath.map {
            bundle.appendingPathComponent($0, isDirectory: true).standardizedFileURL
        }
        let manifestResources = entry?.swiftResourcesPath.map {
            bundle.appendingPathComponent($0, isDirectory: true).standardizedFileURL
        }
        var sdkRoot = manifestSDK.flatMap { $0.dirExists ? $0 : nil }
        var swiftResources = manifestResources.flatMap { $0.dirExists ? $0 : nil }
        if swiftResources == nil {
            let candidate = bundle.appendingPathComponent(
                "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift",
                isDirectory: true
            )
            if candidate.dirExists {
                swiftResources = candidate
            }
        }
        if sdkRoot == nil {
            let sdksDir = bundle
                .appendingPathComponent("Developer/Platforms/\(platform.sdkDirPlatform).platform/Developer/SDKs")
            if let items = try? FileManager.default.contentsOfDirectory(at: sdksDir, includingPropertiesForKeys: nil) {
                sdkRoot = items
                    .filter { $0.pathExtension == "sdk" }
                    .max { $0.lastPathComponent < $1.lastPathComponent }
            }
        }

        let toolsetCandidate = bundle.appendingPathComponent("toolset/bin", isDirectory: true)
        let toolsetBin = toolsetCandidate.dirExists ? toolsetCandidate : nil

        let swiftLibCandidate = bundle
            .appendingPathComponent(
                "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/\(platform.toolchainPlatformDir)",
                isDirectory: true
            )
        let swiftPlatformLib = swiftLibCandidate.dirExists ? swiftLibCandidate : nil

        let clangResourceDir = resolveClangResourceDir(
            bundle: bundle,
            swiftResources: swiftResources,
            platform: platform
        )

        return ResolvedSDKPaths(
            sdkRoot: sdkRoot,
            toolsetBin: toolsetBin,
            swiftResources: swiftResources,
            swiftPlatformLib: swiftPlatformLib,
            clangResourceDir: clangResourceDir
        )
    }

    static func resolveClangResourceDir(
        bundle: URL,
        swiftResources: URL?,
        platform: Platform
    ) -> URL? {
        let rtRelativePath = "lib/darwin/libclang_rt.\(platform.clangRuntimeSuffix).a"
        func hasRuntimeArchive(_ dir: URL) -> Bool {
            FileManager.default.fileExists(atPath: dir.appendingPathComponent(rtRelativePath).path)
        }

        if let swiftClang = swiftResources?.appendingPathComponent("clang", isDirectory: true),
           hasRuntimeArchive(swiftClang) {
            return swiftClang.standardizedFileURL
        }

        let toolchainClangRoot = bundle.appendingPathComponent(
            "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/clang",
            isDirectory: true
        )
        if let versions = try? FileManager.default.contentsOfDirectory(
            at: toolchainClangRoot,
            includingPropertiesForKeys: nil
        ) {
            let candidates = versions
                .filter(\.dirExists)
                .sorted { $0.lastPathComponent > $1.lastPathComponent }
            if let matched = candidates.first(where: hasRuntimeArchive) {
                return matched.standardizedFileURL
            }
        }
        if hasRuntimeArchive(toolchainClangRoot) {
            return toolchainClangRoot.standardizedFileURL
        }
        return nil
    }

    #if os(macOS)
    private static func resolveMacOSHostSDKPaths(platform: Platform) -> ResolvedSDKPaths {
        let sdkName = platform.toolchainPlatformDir
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: "/usr/bin/xcrun")
        proc.arguments = ["--sdk", sdkName, "--show-sdk-path"]
        let pipe = Pipe()
        proc.standardOutput = pipe
        proc.standardError = Pipe()
        do {
            try proc.run()
            proc.waitUntilExit()
            guard proc.terminationStatus == 0 else {
                return ResolvedSDKPaths(
                    sdkRoot: nil,
                    toolsetBin: nil,
                    swiftResources: nil,
                    swiftPlatformLib: nil,
                    clangResourceDir: nil
                )
            }
            let out = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            guard !out.isEmpty else {
                return ResolvedSDKPaths(
                    sdkRoot: nil,
                    toolsetBin: nil,
                    swiftResources: nil,
                    swiftPlatformLib: nil,
                    clangResourceDir: nil
                )
            }
            let sdkURL = URL(fileURLWithPath: out, isDirectory: true)
            let devDir = sdkURL
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .deletingLastPathComponent()
            let swiftLib = devDir
                .appendingPathComponent("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/\(sdkName)", isDirectory: true)
            return ResolvedSDKPaths(
                sdkRoot: sdkURL.dirExists ? sdkURL : nil,
                toolsetBin: nil,
                swiftResources: nil,
                swiftPlatformLib: swiftLib.dirExists ? swiftLib : nil,
                clangResourceDir: nil
            )
        } catch {
            return ResolvedSDKPaths(
                sdkRoot: nil,
                toolsetBin: nil,
                swiftResources: nil,
                swiftPlatformLib: nil,
                clangResourceDir: nil
            )
        }
    }
    #endif
}
