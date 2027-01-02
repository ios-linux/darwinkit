import Foundation
import XUtils

/// Destination-aware Apple target description separating architecture, platform, SDK,
/// Kotlin/Native target, Gradle target name, and minimum OS version.
public struct AppleBuildDestination: Sendable, Codable, Equatable {
    public enum Platform: String, Sendable, Codable, Equatable {
        case iosSimulator = "iPhoneSimulator"
        case iosDevice = "iPhoneOS"
        case macos = "MacOSX"
        case tvosSimulator = "AppleTVSimulator"
        case tvosDevice = "AppleTVOS"
        case watchosSimulator = "WatchSimulator"
        case watchosDevice = "WatchOS"
        case xrosSimulator = "XRSimulator"
        case xrosDevice = "XROS"

        public var sdkDirPlatform: String { rawValue }

        public var isSimulator: Bool {
            switch self {
            case .iosSimulator, .tvosSimulator, .watchosSimulator, .xrosSimulator:
                true
            case .iosDevice, .macos, .tvosDevice, .watchosDevice, .xrosDevice:
                false
            }
        }

        public var toolchainPlatformDir: String {
            switch self {
            case .iosSimulator: "iphonesimulator"
            case .iosDevice: "iphoneos"
            case .macos: "macosx"
            case .tvosSimulator: "appletvsimulator"
            case .tvosDevice: "appletvos"
            case .watchosSimulator: "watchsimulator"
            case .watchosDevice: "watchos"
            case .xrosSimulator: "xrsimulator"
            case .xrosDevice: "xros"
            }
        }

        public var machOPlatform: String {
            switch self {
            case .iosSimulator: "ios-simulator"
            case .iosDevice: "ios"
            case .macos: "macos"
            case .tvosSimulator: "tvos-simulator"
            case .tvosDevice: "tvos"
            case .watchosSimulator: "watchos-simulator"
            case .watchosDevice: "watchos"
            case .xrosSimulator: "xros-simulator"
            case .xrosDevice: "xros"
            }
        }

        /// Mach-O `LC_BUILD_VERSION` platform constant (`<mach-o/loader.h>`).
        public var machOPlatformID: UInt32 {
            switch self {
            case .macos: 1
            case .iosDevice: 2
            case .tvosDevice: 3
            case .watchosDevice: 4
            case .iosSimulator: 7
            case .tvosSimulator: 8
            case .watchosSimulator: 9
            case .xrosDevice: 11
            case .xrosSimulator: 12
            }
        }

        /// Apple XCFramework `Info.plist` `SupportedPlatform` value.
        public var xcframeworkPlatform: String {
            switch self {
            case .iosSimulator, .iosDevice: "ios"
            case .macos: "macos"
            case .tvosSimulator, .tvosDevice: "tvos"
            case .watchosSimulator, .watchosDevice: "watchos"
            case .xrosSimulator, .xrosDevice: "xros"
            }
        }

        /// Apple XCFramework `Info.plist` `SupportedPlatformVariant` value (`"simulator"` or `nil`).
        public var xcframeworkPlatformVariant: String? {
            isSimulator ? "simulator" : nil
        }

        /// Matches an XCFramework `SupportedPlatform` string against this platform (accepting
        /// both `"xros"` and `"visionos"` for visionOS manifests).
        public func matchesXCFrameworkPlatform(_ raw: String) -> Bool {
            let lower = raw.lowercased()
            switch self {
            case .xrosSimulator, .xrosDevice:
                return lower == "xros" || lower == "visionos"
            default:
                return lower == xcframeworkPlatform
            }
        }

        public var clangRuntimeSuffix: String {
            switch self {
            case .iosSimulator: "iossim"
            case .iosDevice: "ios"
            case .macos: "osx"
            case .tvosSimulator: "tvossim"
            case .tvosDevice: "tvos"
            case .watchosSimulator: "watchossim"
            case .watchosDevice: "watchos"
            case .xrosSimulator: "xrossim"
            case .xrosDevice: "xros"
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
        platform.isSimulator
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
        let lowerComponents = components.map { $0.lowercased() }
        let isSim = lowerComponents.contains("simulator")
        let platform: Platform
        if lowerComponents.contains(where: { $0.hasPrefix("macos") || $0.hasPrefix("darwin") }) {
            platform = .macos
        } else if lowerComponents.contains(where: { $0.hasPrefix("tvos") }) {
            platform = isSim ? .tvosSimulator : .tvosDevice
        } else if lowerComponents.contains(where: { $0.hasPrefix("watchos") }) {
            platform = isSim ? .watchosSimulator : .watchosDevice
        } else if lowerComponents.contains(where: { $0.hasPrefix("xros") || $0.hasPrefix("visionos") }) {
            platform = isSim ? .xrosSimulator : .xrosDevice
        } else {
            platform = isSim ? .iosSimulator : .iosDevice
        }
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
        case ("arm64", .tvosSimulator):
            sdkKey = "arm64-apple-tvos-simulator"
            konanTarget = "tvos_simulator_arm64"
            gradleTarget = "tvosSimulatorArm64"
        case ("x86_64", .tvosSimulator):
            sdkKey = "x86_64-apple-tvos-simulator"
            konanTarget = "tvos_x64"
            gradleTarget = "tvosX64"
        case ("arm64", .tvosDevice):
            sdkKey = "arm64-apple-tvos"
            konanTarget = "tvos_arm64"
            gradleTarget = "tvosArm64"
        case ("arm64", .watchosSimulator):
            sdkKey = "arm64-apple-watchos-simulator"
            konanTarget = "watchos_simulator_arm64"
            gradleTarget = "watchosSimulatorArm64"
        case ("x86_64", .watchosSimulator):
            sdkKey = "x86_64-apple-watchos-simulator"
            konanTarget = "watchos_x64"
            gradleTarget = "watchosX64"
        case ("arm64", .watchosDevice):
            sdkKey = "arm64-apple-watchos"
            konanTarget = "watchos_device_arm64"
            gradleTarget = "watchosDeviceArm64"
        case ("arm64_32", .watchosDevice):
            sdkKey = "arm64_32-apple-watchos"
            konanTarget = "watchos_arm64"
            gradleTarget = "watchosArm64"
        case ("arm64", .xrosSimulator):
            sdkKey = "arm64-apple-xros-simulator"
            konanTarget = "xros_simulator_arm64"
            gradleTarget = "xrosSimulatorArm64"
        case ("x86_64", .xrosSimulator):
            sdkKey = "x86_64-apple-xros-simulator"
            konanTarget = "xros_x64"
            gradleTarget = "xrosX64"
        case ("arm64", .xrosDevice):
            sdkKey = "arm64-apple-xros"
            konanTarget = "xros_arm64"
            gradleTarget = "xrosArm64"
        default:
            throw StringError("Unsupported Apple destination triple: '\(triple)'")
        }

        let clangTriple: String = switch platform {
        case .iosSimulator: "\(arch)-apple-ios\(minimumOS)-simulator"
        case .iosDevice: "\(arch)-apple-ios\(minimumOS)"
        case .macos: "\(arch)-apple-macos\(minimumOS)"
        case .tvosSimulator: "\(arch)-apple-tvos\(minimumOS)-simulator"
        case .tvosDevice: "\(arch)-apple-tvos\(minimumOS)"
        case .watchosSimulator: "\(arch)-apple-watchos\(minimumOS)-simulator"
        case .watchosDevice: "\(arch)-apple-watchos\(minimumOS)"
        case .xrosSimulator: "\(arch)-apple-xros\(minimumOS)-simulator"
        case .xrosDevice: "\(arch)-apple-xros\(minimumOS)"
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
            FileManager.default.fileExists(atPath: dir.appendingPathComponent(rtRelativePath).nativeFileSystemPath)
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
