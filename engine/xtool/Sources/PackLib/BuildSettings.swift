import Foundation
import Subprocess
import XUtils
import Superutils

public struct BuildSettings: Sendable {
    private static let customBinDir =
        // this is the same option used by SwiftPM itself for dev builds
        ProcessInfo.processInfo.environment["SWIFTPM_CUSTOM_BIN_DIR"].map { FilePath($0) }

    public var packagePath: String
    public let configuration: BuildConfiguration
    public let triple: String
    public let buildSystem: BuildSystem
    public let customOptions: [String]

    public var sdkOptions: [String]
    public var sdkEnvironment: [Environment.Key: String?]
    public let accelerationConfig: SwiftBuildAccelerationConfig

    private var configOptions: [String] {
        return [
            "--configuration", configuration.rawValue,
            "--build-system", buildSystem.pmName,
            "--package-path", packagePath,
        ]
    }

    private var resolvedBaseOptions: [String] {
        configOptions + sdkOptions + customOptions
    }

    public init(
        configuration: BuildConfiguration,
        triple: String,
        buildSystem: BuildSystem? = nil,
        packagePath: String = ".",
        options: [String] = [],
        explicitModules: Bool? = nil,
        casDirectory: String? = nil,
        hotReload: Bool? = nil
    ) async throws {
        self.packagePath = packagePath
        self.configuration = configuration
        self.customOptions = options
        self.triple = triple
        if let buildSystem {
            self.buildSystem = buildSystem
        } else if let envBS = ProcessInfo.processInfo.environment["XTOOL_BUILD_SYSTEM"]?.lowercased(), !envBS.isEmpty {
            self.buildSystem = (envBS == "native" || envBS == "swiftpm") ? .swiftPM : .swiftBuild
        } else {
            #if os(Windows)
            // Swift 6.4.2's SwiftBuild on Windows silently falls back to the host Windows platform
            // for non-simulator iOS device triples (arm64-apple-ios*). Use SwiftPM's native build
            // system with the Darwin Swift SDK bundle for iOS device builds on Windows.
            if triple.contains("-ios") && !triple.contains("simulator") {
                self.buildSystem = .swiftPM
            } else {
                self.buildSystem = try await .default()
            }
            #else
            self.buildSystem = try await .default()
            #endif
        }

        #if os(Windows)
        // SwiftPM on Windows requires SDKROOT pointing to Windows.sdk when compiling host Package.swift manifests;
        // do not wipe SDKROOT unless it points to an Apple SDK.
        if let curSDK = ProcessInfo.processInfo.environment["SDKROOT"],
           curSDK.lowercased().contains("macosx.sdk") || curSDK.lowercased().contains("iphone") {
            self.sdkEnvironment = ["SDKROOT": Self.windowsHostSDKRoot()]
        } else {
            self.sdkEnvironment = [:]
        }
        #else
        self.sdkEnvironment = [
            // xcrun passes an SDKROOT that messes with our sdk configuration
            "SDKROOT": nil,
        ]
        #endif

        switch self.buildSystem {
        case .swiftPM:
            // on macOS we don't explicitly install a Swift SDK but
            // SwiftPM vends "implicit" Darwin SDKs as of Swift 6.1,
            // i.e. we can pass `--swift-sdk arm64-apple-ios` and it
            // just works. See:
            // https://github.com/swiftlang/swift-package-manager/pull/6828
            #if os(macOS)
            self.sdkOptions = ["--swift-sdk", triple]
            #else
            let normalizedSDKTriple = Self.normalizeSwiftSDKTriple(triple)
            self.sdkOptions = ["--swift-sdk", normalizedSDKTriple]
            if let darwinSDK = try DarwinSDK.current() {
                let sdksParent = darwinSDK.bundle.deletingLastPathComponent()
                let sdksParentPath = sdksParent.nativeFileSystemPath
                self.sdkOptions = ["--swift-sdks-path", sdksParentPath, "--swift-sdk", normalizedSDKTriple]
                #if os(Windows)
                let toolsetBinPath = darwinSDK.bundle.appendingPathComponent("toolset/bin").nativeFileSystemPath
                let sdkPlatformName: String = if triple.contains("-ios") && triple.contains("simulator") {
                    "iPhoneSimulator"
                } else if triple.contains("-ios") {
                    "iPhoneOS"
                } else if triple.contains("-macos") {
                    "MacOSX"
                } else if triple.contains("-tvos") && triple.contains("simulator") {
                    "AppleTVSimulator"
                } else if triple.contains("-tvos") {
                    "AppleTVOS"
                } else if triple.contains("-watchos") && triple.contains("simulator") {
                    "WatchSimulator"
                } else if triple.contains("-watchos") {
                    "WatchOS"
                } else if (triple.contains("-xros") || triple.contains("-visionos")) && triple.contains("simulator") {
                    "XRSimulator"
                } else if triple.contains("-xros") || triple.contains("-visionos") {
                    "XROS"
                } else {
                    "iPhoneOS"
                }
                let sdksDir = darwinSDK.bundle.appendingPathComponent("Developer/Platforms/\(sdkPlatformName).platform/Developer/SDKs")
                let resolvedSDKURL: URL? = (try? FileManager.default.contentsOfDirectory(at: sdksDir, includingPropertiesForKeys: nil))?
                    .first { $0.lastPathComponent.hasPrefix(sdkPlatformName) && $0.pathExtension == "sdk" }
                if let resolvedSDKURL {
                    let sdkStr = resolvedSDKURL.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
                    self.sdkOptions += [
                        "-Xswiftc", "-Xclang-linker", "-Xswiftc", "-isysroot",
                        "-Xswiftc", "-Xclang-linker", "-Xswiftc", sdkStr,
                    ]
                }
                let ldPathFwd = "\(toolsetBinPath)\\ld64.lld.exe".replacingOccurrences(of: "\\", with: "/")
                self.sdkOptions += [
                    "-Xswiftc", "-Xclang-linker", "-Xswiftc", "--ld-path=\(ldPathFwd)",
                ]
                let hostEnv = ProcessInfo.processInfo.environment
                let pathEntry = hostEnv.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }
                let pathKey = pathEntry?.key ?? "PATH"
                let pathVal = pathEntry?.value ?? ""
                self.sdkEnvironment.merge([
                    (Environment.Key(rawValue: pathKey) ?? "PATH"): "\(toolsetBinPath);\(pathVal)",
                ]) { $1 }
                #endif
            }
            #endif
        case .swiftBuild:
            self.sdkOptions = ["--triple", triple]
            #if !os(macOS)
            let darwinSDK = try DarwinSDK.current()
                .orThrow(StringError("No Darwin SDK configured. Please run `xtool setup`."))
            let toolsetBinPath = darwinSDK.bundle.appendingPathComponent("toolset/bin").nativeFileSystemPath
            let toolsetSWBPath = darwinSDK.bundle.appendingPathComponent("toolset-swb.json").nativeFileSystemPath
            let extraPlatformsPath = darwinSDK.bundle.appendingPathComponent("Developer/Platforms").nativeFileSystemPath
            self.sdkOptions += [
                "--toolset", toolsetSWBPath,
            ]
            #if os(Windows)
            let sdkPlatformName: String = if triple.contains("-ios") && triple.contains("simulator") {
                "iPhoneSimulator"
            } else if triple.contains("-ios") {
                "iPhoneOS"
            } else if triple.contains("-macos") {
                "MacOSX"
            } else if triple.contains("-tvos") && triple.contains("simulator") {
                "AppleTVSimulator"
            } else if triple.contains("-tvos") {
                "AppleTVOS"
            } else if triple.contains("-xros") && triple.contains("simulator") {
                "XRSimulator"
            } else if triple.contains("-xros") {
                "XROS"
            } else if triple.contains("-watchos") && triple.contains("simulator") {
                "WatchSimulator"
            } else if triple.contains("-watchos") {
                "WatchOS"
            } else {
                "iPhoneSimulator"
            }
            let sdksDir = darwinSDK.bundle.appendingPathComponent("Developer/Platforms/\(sdkPlatformName).platform/Developer/SDKs")
            let resolvedSDKURL: URL? = (try? FileManager.default.contentsOfDirectory(at: sdksDir, includingPropertiesForKeys: nil))?
                .first { $0.lastPathComponent.hasPrefix(sdkPlatformName) && $0.pathExtension == "sdk" }
            if let resolvedSDKURL {
                let sdkStr = resolvedSDKURL.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
                self.sdkOptions += [
                    "-Xswiftc", "-Xclang-linker", "-Xswiftc", "-isysroot",
                    "-Xswiftc", "-Xclang-linker", "-Xswiftc", sdkStr,
                ]
            }
            let ldPathFwd = "\(toolsetBinPath)\\ld64.lld.exe".replacingOccurrences(of: "\\", with: "/")
            self.sdkOptions += [
                "-Xswiftc", "-Xclang-linker", "-Xswiftc", "--ld-path=\(ldPathFwd)",
            ]
            #endif
            #if os(Windows)
            let pathSep = ";"
            let hostEnv = ProcessInfo.processInfo.environment
            let pathEntry = hostEnv.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }
            let pathKey = pathEntry?.key ?? "PATH"
            let pathVal = pathEntry?.value ?? ""
            #else
            let pathSep = ":"
            let pathKey = "PATH"
            let pathVal = ProcessInfo.processInfo.environment["PATH"] ?? ""
            #endif
            self.sdkEnvironment.merge([
                Environment.Key(rawValue: "XCODE_EXTRA_PLATFORM_FOLDERS")!: extraPlatformsPath,
                // SWB looks for dsymutil in the PATH. Other stuff (lld, libtool) is handled by toolset-swb.json.
                (Environment.Key(rawValue: pathKey) ?? "PATH"): "\(toolsetBinPath)\(pathSep)\(pathVal)",
            ]) { $1 }
            #endif
        }

        let accel = SwiftBuildAccelerationConfig.resolve(
            explicitModules: explicitModules,
            casDirectory: casDirectory,
            hotReload: hotReload
        )
        self.accelerationConfig = accel
        if accel.explicitModules, let swiftcPath = try? await Self.swiftcURL() {
            let caps = await SwiftExplicitModulesCAS.probeToolchain(swiftcPath: swiftcPath.string)
            let darwinSDK: DarwinSDK? = (try? DarwinSDK.current()) ?? nil
            let sdkRootPath: String? = darwinSDK.flatMap { sdk in
                (try? AppleBuildDestination.resolve(triple: triple, minimumOS: "16.0", darwinSDK: sdk))?.sdkRootPath
            }
            let toolchainRootPath = URL(fileURLWithPath: swiftcPath.string)
                .resolvingSymlinksInPath()
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .nativeFileSystemPath
            let macroPluginDir = darwinSDK?.bundle.nativeFileSystemPath
            let projectRootURL = URL(fileURLWithPath: packagePath, isDirectory: true).standardizedFileURL
            let prefixPaths = SwiftPrefixMapPaths(
                sdkRoot: sdkRootPath,
                toolchainRoot: toolchainRootPath,
                macroPluginDir: macroPluginDir,
                projectRoot: projectRootURL.nativeFileSystemPath
            )
            self.sdkOptions += SwiftExplicitModulesCAS.buildSwiftcAccelerationFlags(
                config: accel,
                capabilities: caps,
                paths: prefixPaths,
                projectRoot: projectRootURL,
                wrapForSwiftPM: true
            )
        }
        if accel.hotReload {
            self.sdkOptions += SwiftExplicitModulesCAS.hotReloadFlags(wrapForSwiftPM: true)
        }
    }

    /// Normalizes versioned Apple triples (e.g. `arm64-apple-ios17.0`) to the unversioned key
    /// declared in `darwin.artifactbundle/swift-sdk.json` (e.g. `arm64-apple-ios`).
    public static func normalizeSwiftSDKTriple(_ triple: String) -> String {
        let parts = triple.split(separator: "-").map(String.init)
        guard let appleIdx = parts.firstIndex(of: "apple"), parts.indices.contains(appleIdx + 1) else {
            return triple
        }
        var updated = parts
        let osPart = parts[appleIdx + 1]
        let baseOS = String(osPart.prefix { !$0.isNumber && $0 != "." })
        if !baseOS.isEmpty {
            updated[appleIdx + 1] = baseOS
        }
        return updated.joined(separator: "-")
    }

    #if os(Windows)
    private static func windowsHostSDKRoot() -> String? {
        if let explicit = ProcessInfo.processInfo.environment["WINDOWS_SDKROOT"], !explicit.isEmpty {
            return explicit
        }
        let localApp = ProcessInfo.processInfo.environment["LOCALAPPDATA"] ?? ""
        let roots = [
            localApp.isEmpty ? "" : "\(localApp)\\Programs\\Swift\\Platforms",
            #"C:\Program Files\Swift\Platforms"#,
            #"C:\Library\Developer\Platforms"#,
        ]
        for root in roots where !root.isEmpty {
            if let versions = try? FileManager.default.contentsOfDirectory(atPath: root) {
                for ver in versions.sorted().reversed() {
                    let cand = "\(root)\\\(ver)\\Windows.platform\\Developer\\SDKs\\Windows.sdk"
                    if FileManager.default.fileExists(atPath: cand) {
                        return cand
                    }
                }
            }
        }
        return nil
    }
    #endif

    #if os(macOS)
    private static func xcrun(_ arguments: [String]) async throws -> String {
        let result = try await Subprocess.run(
            .path("/usr/bin/xcrun"),
            arguments: .init(arguments),
            output: .string(limit: .max)
        ).checkSuccess()
        return result.standardOutput.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static let _swiftURL = Task {
        try await FilePath(xcrun(["-f", "swift"]))
    }

    public static func swiftURL() async throws -> FilePath {
        try await _swiftURL.value
    }

    private static let _swiftcURL = Task {
        try await FilePath(xcrun(["-f", "swiftc"]))
    }

    public static func swiftcURL() async throws -> FilePath {
        try await _swiftcURL.value
    }
    private static let _clangURL = Task {
        try await FilePath(xcrun(["-f", "clang"]))
    }

    public static func clangURL() async throws -> FilePath {
        try await _clangURL.value
    }
    #else
    public static func swiftURL() async throws -> FilePath {
        try await FilePath(ToolRegistry.locate("swift")).orThrow(StringError("Got bad path for swift executable"))
    }

    public static func swiftcURL() async throws -> FilePath {
        try await FilePath(ToolRegistry.locate("swiftc")).orThrow(StringError("Got bad path for swiftc executable"))
    }

    /// Prefers the clang shipped alongside the active Swift toolchain so Darwin SDK
    /// module maps match the host toolchain's builtin headers copied by `xtool sdk install`.
    public static func clangURL() async throws -> FilePath {
        if let swiftc = try? await ToolRegistry.locate("swiftc") {
            let resolved = swiftc.resolvingSymlinksInPath()
            #if os(Windows)
            let clangName = "clang.exe"
            #else
            let clangName = "clang"
            #endif
            let sibling = resolved.deletingLastPathComponent().appendingPathComponent(clangName)
            if FileManager.default.isExecutableFile(atPath: sibling.nativeFileSystemPath),
               let path = FilePath(sibling) {
                return path
            }
        }
        return try await FilePath(ToolRegistry.locate("clang"))
            .orThrow(StringError("Got bad path for clang executable"))
    }
    #endif

    public func withPackagePath(_ path: String) -> Self {
        var copy = self
        copy.packagePath = path
        return copy
    }

    public func swiftPMInvocation(
        forTool tool: String,
        arguments: [String],
    ) async throws -> Subprocess.Configuration {
        let executable: Executable
        let baseArguments: [String]
        if let customBinDir = Self.customBinDir {
            #if os(Windows)
            executable = .path(customBinDir.appending("swift-\(tool).exe"))
            #else
            executable = .path(customBinDir.appending("swift-\(tool)"))
            #endif
            baseArguments = []
        } else {
            #if os(macOS) || os(Windows)
            executable = .path(try await Self.swiftURL())
            #else
            executable = .name("swift")
            #endif
            baseArguments = [tool]
        }

        return Configuration(
            executable: executable,
            arguments: .init(baseArguments + resolvedBaseOptions + arguments),
            environment: HostToolEnvironment.child().updating(sdkEnvironment),
            platformOptions: .withGracefulShutDown,
        )
    }

    // loosely based on
    // https://github.com/swiftlang/sourcekit-lsp/blob/c55899a/Sources/BuildServerIntegration/ExternalBuildServerAdapter.swift#L92
    private var baseBuildServerArguments: [String] {
        return [
            "experimental-build-server",
            "--disable-automatic-resolution",
            "--scratch-path", ".build/index-build",
            // this requires Swift 6.4 but we need 6.4 on Linux anyway, for the platform toolset fixes
            "--experimental-skip-acquiring-lock",
        ]
    }

    public var buildServerArguments: [String] {
        ["package"] + baseBuildServerArguments + resolvedBaseOptions
    }

    public func buildServerInvocation() async throws -> Subprocess.Configuration {
        try await swiftPMInvocation(forTool: "package", arguments: baseBuildServerArguments)
    }
}

public enum BuildConfiguration: String, CaseIterable, Sendable {
    case debug
    case release

    var swiftBuildValue: String {
        switch self {
        case .debug: "Debug"
        case .release: "Release"
        }
    }
}

public enum BuildSystem: Sendable {
    case swiftPM
    case swiftBuild

    public static func `default`() async throws -> Self {
        if try await SwiftVersion.current.supportsSwiftBuild {
            return .swiftBuild
        } else {
            return .swiftPM
        }
    }

    var pmName: String {
        switch self {
        case .swiftPM: "native"
        case .swiftBuild: "swiftbuild"
        }
    }
}
