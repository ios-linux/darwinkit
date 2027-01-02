import Foundation
import Testing
@testable import PackLib
@testable import XToolSupport
import XUtils

@Suite("Wave R Build Acceleration: Swift 6 Explicit Modules, Private CAS & Hot-Reload (E12, E14)")
struct WaveRBuildAccelTests {
    @Test func parseHelpHiddenDetectsAllFlagsAndAvoidsSubstringFalsePositives() {
        let fullOutput = """
        OVERVIEW: Swift compiler
        USAGE: swiftc [options] <inputs>
          -explicit-module-build  Enable explicit module build mode
          -cas-path <path>        Path to on-disk compilation cache (CAS)
          -cache-compile-job      Enable caching of compile jobs in LLVM CAS
          -scanner-prefix-map-paths <old> <new>
                                  Remap paths in dependency scanner output
        """
        let full = SwiftExplicitModulesCAS.parseHelpHiddenOutput(fullOutput, fingerprint: "fp-full")
        #expect(full.explicitModuleBuild)
        #expect(full.casPath)
        #expect(full.cacheCompileJob)
        #expect(full.scannerPrefixMapPaths)
        #expect(full.supportsPrivateRelocatableCAS)
        #expect(full.toolchainFingerprint == "fp-full")

        let partialOutput = """
          -explicit-module-build  Enable explicit module build
          -scanner-prefix-map-paths <old> <new>
          -not-cas-path-flag      Unrelated option
          -cas-path-legacy        Unrelated option
        """
        let partial = SwiftExplicitModulesCAS.parseHelpHiddenOutput(partialOutput, fingerprint: "fp-partial")
        #expect(partial.explicitModuleBuild)
        #expect(partial.scannerPrefixMapPaths)
        #expect(!partial.casPath)
        #expect(!partial.cacheCompileJob)
        #expect(!partial.supportsPrivateRelocatableCAS)

        let empty = SwiftExplicitModulesCAS.parseHelpHiddenOutput("USAGE: swiftc", fingerprint: "fp-empty")
        #expect(!empty.explicitModuleBuild)
        #expect(!empty.casPath)
        #expect(!empty.cacheCompileJob)
        #expect(!empty.scannerPrefixMapPaths)
    }

    @Test func buildAccelerationFlagsFailOpenWhenDisabledOrUnsupported() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-wave-r-cas-\(UUID().uuidString)", isDirectory: true)
        let casDir = root.appendingPathComponent("private-cas", isDirectory: true)
        let projDir = root.appendingPathComponent("workspace", isDirectory: true)
        try FileManager.default.createDirectory(at: projDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let paths = SwiftPrefixMapPaths(
            sdkRoot: "/opt/darwin/iPhoneSimulator.sdk",
            toolchainRoot: "/usr/share/swift/usr",
            bridgingHeaderDir: "/tmp/app/Bridging",
            macroPluginDir: "/opt/darwin/OpenAppleMacros",
            projectRoot: projDir.nativeFileSystemPath
        )

        // 1. Unsupported toolchain fails open cleanly to empty flags.
        let enabledCfg = SwiftBuildAccelerationConfig(
            explicitModules: true,
            casDirectory: casDir.nativeFileSystemPath,
            hotReload: false
        )
        let unsupported = ToolchainCASCapabilities.unsupported(fingerprint: "old")
        #expect(
            SwiftExplicitModulesCAS.buildSwiftcAccelerationFlags(
                config: enabledCfg,
                capabilities: unsupported,
                paths: paths,
                projectRoot: projDir,
                wrapForSwiftPM: false
            ).isEmpty
        )

        // 2. Disabled config emits no flags even on capable toolchain.
        let fullCaps = ToolchainCASCapabilities(
            explicitModuleBuild: true,
            casPath: true,
            cacheCompileJob: true,
            scannerPrefixMapPaths: true,
            toolchainFingerprint: "swift-6.4.2"
        )
        #expect(
            SwiftExplicitModulesCAS.buildSwiftcAccelerationFlags(
                config: SwiftBuildAccelerationConfig(explicitModules: false, casDirectory: casDir.nativeFileSystemPath),
                capabilities: fullCaps,
                paths: paths,
                projectRoot: projDir,
                wrapForSwiftPM: true
            ).isEmpty
        )

        // 3. Enabled + capable toolchain emits explicit-module-build, prefix maps, and private CAS flags.
        let directFlags = SwiftExplicitModulesCAS.buildSwiftcAccelerationFlags(
            config: enabledCfg,
            capabilities: fullCaps,
            paths: paths,
            projectRoot: projDir,
            wrapForSwiftPM: false
        )
        #expect(directFlags.contains("-explicit-module-build"))
        #expect(containsSlice(["-scanner-prefix-map-paths", "/opt/darwin/iPhoneSimulator.sdk", "/^sdk"], in: directFlags))
        #expect(containsSlice(["-scanner-prefix-map-paths", "/usr/share/swift/usr", "/^tc"], in: directFlags))
        #expect(containsSlice(["-scanner-prefix-map-paths", "/tmp/app/Bridging", "/^bridge"], in: directFlags))
        #expect(containsSlice(["-scanner-prefix-map-paths", "/opt/darwin/OpenAppleMacros", "/^macros"], in: directFlags))
        #expect(!directFlags.contains("/opt/darwin/iPhoneSimulator.sdk=/^sdk"))
        #expect(directFlags.contains("-cache-compile-job"))
        #expect(directFlags.contains("-cas-path"))
        #expect(FileManager.default.fileExists(atPath: casDir.appendingPathComponent(".gitignore").nativeFileSystemPath))
        #expect(FileManager.default.fileExists(atPath: casDir.appendingPathComponent(".darwinkit-private-cas").nativeFileSystemPath))

        // 4. SwiftPM wrapping prefixes every flag with -Xswiftc.
        let spmFlags = SwiftExplicitModulesCAS.buildSwiftcAccelerationFlags(
            config: enabledCfg,
            capabilities: fullCaps,
            paths: paths,
            projectRoot: projDir,
            wrapForSwiftPM: true
        )
        #expect(spmFlags.count == directFlags.count * 2)
        for index in stride(from: 0, to: spmFlags.count, by: 2) {
            #expect(spmFlags[index] == "-Xswiftc")
        }
        #expect(
            containsSlice(
                ["-Xswiftc", "-scanner-prefix-map-paths", "-Xswiftc", "/opt/darwin/iPhoneSimulator.sdk", "-Xswiftc", "/^sdk"],
                in: spmFlags
            )
        )
    }

    @Test func privateCASValidationBlocksRemoteURLsPublicUploadAndSourceTreePaths() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-wave-r-guard-\(UUID().uuidString)", isDirectory: true)
        let projectRoot = root.appendingPathComponent("my-repo", isDirectory: true)
        let insideRepoCAS = projectRoot.appendingPathComponent("cas-inside-repo", isDirectory: true)
        let outsideCAS = root.appendingPathComponent("local-cas", isDirectory: true)
        try FileManager.default.createDirectory(at: projectRoot, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        #expect(SwiftExplicitModulesCAS.validateAndPreparePrivateCASDirectory("https://cache.example.com/cas") == nil)
        #expect(SwiftExplicitModulesCAS.validateAndPreparePrivateCASDirectory("s3://bucket/cas") == nil)
        #expect(
            SwiftExplicitModulesCAS.validateAndPreparePrivateCASDirectory(
                insideRepoCAS.nativeFileSystemPath,
                projectRoot: projectRoot
            ) == nil
        )
        #expect(
            SwiftExplicitModulesCAS.validateAndPreparePrivateCASDirectory(
                outsideCAS.nativeFileSystemPath,
                projectRoot: projectRoot,
                environment: ["DARWINKIT_PUBLIC_UPLOAD": "1"]
            ) == nil
        )

        let ok = SwiftExplicitModulesCAS.validateAndPreparePrivateCASDirectory(
            outsideCAS.nativeFileSystemPath,
            projectRoot: projectRoot,
            environment: [:]
        )
        #expect(ok != nil)

        #if !os(Windows)
        // Symlink outside projectRoot pointing into projectRoot MUST be rejected after canonicalization.
        let symlinkOutside = root.appendingPathComponent("link-into-repo")
        try FileManager.default.createSymbolicLink(at: symlinkOutside, withDestinationURL: projectRoot)
        #expect(
            SwiftExplicitModulesCAS.validateAndPreparePrivateCASDirectory(
                symlinkOutside.nativeFileSystemPath,
                projectRoot: projectRoot,
                environment: [:]
            ) == nil
        )
        #expect(
            SwiftExplicitModulesCAS.validateAndPreparePrivateCASDirectory(
                symlinkOutside.appendingPathComponent("nested-cas").nativeFileSystemPath,
                projectRoot: projectRoot,
                environment: [:]
            ) == nil
        )
        #endif
    }

    @Test func prefixMapsNormalizeWindowsBackslashesAndDeduplicate() {
        let paths = SwiftPrefixMapPaths(
            sdkRoot: #"C:\darwinkit\SDKs\iPhoneSimulator.sdk\"#,
            toolchainRoot: #"C:\Program Files\Swift\Toolchains\6.4.2\usr\"#,
            bridgingHeaderDir: #"D:\app\Headers\"#,
            macroPluginDir: #"C:\darwinkit\SDKs\iPhoneSimulator.sdk"#,
            projectRoot: #"D:\app\"#
        )
        let mappings = paths.mappings()
        #expect(mappings.count == 4)
        #expect(mappings[0].real == "C:/darwinkit/SDKs/iPhoneSimulator.sdk")
        #expect(mappings[0].virtual == "/^sdk")
        #expect(mappings[1].real == "C:/Program Files/Swift/Toolchains/6.4.2/usr")
        #expect(mappings[1].virtual == "/^tc")
        #expect(mappings[2].real == "D:/app/Headers")
        #expect(mappings[2].virtual == "/^bridge")
        #expect(mappings[3].real == "D:/app")
        #expect(mappings[3].virtual == "/^src")
    }

    @Test func probeToolchainCachesByFingerprintAndFailsOpenForMissingBinary() async throws {
        await SwiftExplicitModulesCAS.resetMemoryProbeCacheForTesting()
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-wave-r-probe-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let cacheFile = root.appendingPathComponent("probe-cache.json")
        let missingSwiftc = root.appendingPathComponent("nonexistent-swiftc").nativeFileSystemPath
        let caps = await SwiftExplicitModulesCAS.probeToolchain(
            swiftcPath: missingSwiftc,
            cacheFileURL: cacheFile,
            versionHint: "test-missing"
        )
        #expect(!caps.explicitModuleBuild)
        #expect(!caps.casPath)
        #expect(FileManager.default.fileExists(atPath: cacheFile.nativeFileSystemPath))

        // Seed disk cache for a synthetic fingerprint and prove cached capabilities are loaded without running swiftc.
        let fakeBin = root.appendingPathComponent("fake-swiftc")
        try Data("#!/bin/sh\nexit 1\n".utf8).write(to: fakeBin)
        let fp = SwiftExplicitModulesCAS.computeToolchainFingerprint(
            swiftcPath: fakeBin.nativeFileSystemPath,
            versionHint: "seeded-6.4.2"
        )
        let seeded = ToolchainCASCapabilities(
            explicitModuleBuild: true,
            casPath: true,
            cacheCompileJob: true,
            scannerPrefixMapPaths: true,
            toolchainFingerprint: fp
        )
        let encoded = try JSONEncoder().encode([fp: seeded])
        try encoded.write(to: cacheFile, options: .atomic)
        await SwiftExplicitModulesCAS.resetMemoryProbeCacheForTesting()

        let loaded = await SwiftExplicitModulesCAS.probeToolchain(
            swiftcPath: fakeBin.nativeFileSystemPath,
            cacheFileURL: cacheFile,
            versionHint: "seeded-6.4.2"
        )
        #expect(loaded == seeded)
    }

    @Test func originalHostCompilerAndHotReloadInjectExpectedFlags() throws {
        let dest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "17.0")
        let modCache = URL(fileURLWithPath: "/tmp/dk-mod-cache")
        let accelFlags = [
            "-explicit-module-build",
            "-scanner-prefix-map-paths", "/sdk", "/^sdk",
        ]
        let req = OriginalHostCompiler.Request(
            moduleName: "DemoApp",
            executableName: "DemoApp",
            destination: dest,
            configuration: .debug,
            swiftSources: [URL(fileURLWithPath: "/tmp/App.swift")],
            objcSources: [URL(fileURLWithPath: "/tmp/Helper.m")],
            outputExecutableURL: URL(fileURLWithPath: "/tmp/DemoApp"),
            moduleCacheDirectory: modCache,
            accelerationFlags: accelFlags,
            hotReload: true
        )

        let swiftArgs = OriginalHostCompiler.buildSwiftcArguments(
            for: req,
            sdkRoot: "/sdk",
            objcObjects: []
        )
        #expect(swiftArgs.contains("-module-cache-path"))
        #expect(swiftArgs.contains("-explicit-module-build"))
        #expect(swiftArgs.contains("-scanner-prefix-map-paths"))
        #expect(swiftArgs.contains("-enable-implicit-dynamic"))
        #expect(swiftArgs.contains("-enable-private-imports"))

        let objcArgs = OriginalHostCompiler.buildObjCCompileArguments(
            for: URL(fileURLWithPath: "/tmp/Helper.m"),
            to: URL(fileURLWithPath: "/tmp/Helper.o"),
            request: req,
            sdkRoot: "/sdk"
        )
        #expect(objcArgs.contains("-fmodules-cache-path=\(modCache.nativeFileSystemPath)"))

        let spmHotReload = SwiftExplicitModulesCAS.hotReloadFlags(wrapForSwiftPM: true)
        #expect(spmHotReload == [
            "-Xswiftc", "-Xfrontend",
            "-Xswiftc", "-enable-implicit-dynamic",
            "-Xswiftc", "-Xfrontend",
            "-Xswiftc", "-enable-private-imports",
        ])

        let resolvedFromEnv = SwiftBuildAccelerationConfig.resolve(
            environment: [
                "DARWINKIT_SWIFT_EXPLICIT_MODULES": "1",
                "DARWINKIT_SWIFT_CAS_DIR": "/tmp/private-cas",
                "DARWINKIT_HOT_RELOAD": "true",
            ]
        )
        #expect(resolvedFromEnv.explicitModules)
        #expect(resolvedFromEnv.casDirectory == "/tmp/private-cas")
        #expect(resolvedFromEnv.hotReload)
    }

    @Test func devBuildCommandParsesExplicitModulesCASDirAndHotReloadFlags() throws {
        let parsed = try DevBuildCommand.parseArguments([
            "--configuration", "debug",
            "--explicit-modules",
            "--cas-dir", "/tmp/dk-cas",
            "--hot-reload",
        ])
        #expect(parsed.packOptions.configuration == .debug)
        #expect(parsed.packOptions.explicitModules)
        #expect(parsed.packOptions.casDir == "/tmp/dk-cas")
        #expect(parsed.packOptions.hotReload)
    }

    private func containsSlice(_ needle: [String], in haystack: [String]) -> Bool {
        guard !needle.isEmpty, haystack.count >= needle.count else { return false }
        for idx in 0...(haystack.count - needle.count) {
            if Array(haystack[idx..<(idx + needle.count)]) == needle {
                return true
            }
        }
        return false
    }
}
