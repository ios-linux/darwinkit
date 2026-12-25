import Foundation
import Testing
@testable import KMPBuildSupport
@testable import PackLib
@testable import XToolSupport

struct RemediationWaveTests {
    @Test func sdkBuilderPreservesVersionPlistAgentsWatchOSAndMetalShims() async throws {
        let root = FileManager.default.temporaryDirectory
            .appending(path: "xtool-remediation-\(UUID().uuidString)", directoryHint: .isDirectory)
        let app = root.appending(path: "Xcode.app", directoryHint: .isDirectory)
        let output = root.appending(path: "darwin.artifactbundle", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: output, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        // Root Xcode metadata (#27)
        let contentsDir = app.appending(path: "Contents", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: contentsDir, withIntermediateDirectories: true)
        let versionPlist = Data("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict/></plist>".utf8)
        try versionPlist.write(to: contentsDir.appending(path: "version.plist"))

        // Swift resources required by SDKBuilder
        let swiftClangInc = app.appending(
            path: "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang/include",
            directoryHint: .isDirectory
        )
        try FileManager.default.createDirectory(at: swiftClangInc, withIntermediateDirectories: true)

        // Stage iPhoneOS, iPhoneSimulator (with Agents/xctest #46), and optional WatchOS/WatchSimulator
        for (platform, version) in [
            ("iPhoneOS", "27.2"),
            ("iPhoneSimulator", "27.2"),
            ("WatchOS", "12.2"),
            ("WatchSimulator", "12.2"),
        ] {
            let platformDir = app.appending(path: "Contents/Developer/Platforms/\(platform).platform", directoryHint: .isDirectory)
            let sdkDir = platformDir.appending(path: "Developer/SDKs/\(platform)\(version).sdk", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(
                at: sdkDir.appending(path: "System/Library/Frameworks", directoryHint: .isDirectory),
                withIntermediateDirectories: true
            )
            try FileManager.default.createDirectory(
                at: sdkDir.appending(path: "usr/lib", directoryHint: .isDirectory),
                withIntermediateDirectories: true
            )
            try Data("{\"CanonicalName\":\"\(platform.lowercased())\"}\n".utf8)
                .write(to: sdkDir.appending(path: "SDKSettings.json"))
            try Data("--- !tapi-tbd\n".utf8).write(to: sdkDir.appending(path: "usr/lib/libSystem.tbd"))
            try FileManager.default.createDirectory(
                at: platformDir.appending(path: "Developer/usr/lib", directoryHint: .isDirectory),
                withIntermediateDirectories: true
            )
            if platform == "iPhoneSimulator" {
                let agents = platformDir.appending(path: "Developer/Library/Xcode/Agents", directoryHint: .isDirectory)
                try FileManager.default.createDirectory(at: agents, withIntermediateDirectories: true)
                try Data("stub".utf8).write(to: agents.appending(path: "xctest"))
            }
        }

        let builder = SDKBuilder(input: .app(app.path), output: output, arch: .x86_64, mode: .buildSlim)
        let definition = try await builder.installDeveloper(in: output)

        // #27: version.plist preserved at SDK root
        #expect(try Data(contentsOf: output.appending(path: "version.plist")) == versionPlist)
        // #46: Xcode/Agents/xctest preserved in slim SDK
        let xctestAgent = output.appending(
            path: "Developer/Platforms/iPhoneSimulator.platform/Developer/Library/Xcode/Agents/xctest"
        )
        #expect(FileManager.default.fileExists(atPath: xctestAgent.path))
        // Optional WatchOS / WatchSimulator triples registered
        #expect(definition.targetTriples["arm64_32-apple-watchos"] != nil)
        #expect(definition.targetTriples["arm64-apple-watchos-simulator"] != nil)
        // #15: metal and metallib forwarding shims installed
        let simBin = output.appending(path: "Developer/Platforms/iPhoneSimulator.platform/Developer/usr/bin")
        #expect(FileManager.default.isExecutableFile(atPath: simBin.appending(path: "metal").path))
        #expect(FileManager.default.isExecutableFile(atPath: simBin.appending(path: "metallib").path))
    }

    @Test func swiftExportSchemaDiscoveryOrderingAndCompilerFlags() throws {
        let yaml = """
        version: 2
        product: PeopleInSpace
        bundleID: com.surrus.peopleinspace
        host:
          sources: [iosApp/App.swift]
        frameworks:
          - producer: gradle
            artifactKind: swiftExport
            module: ":ios-export"
            name: Shared
            staticLibraryPath: ios-export/build/bin/{gradleTarget}/SwiftExportBinary{Configuration}Static/libSwiftExportBinary.a
            swiftModulesDir: ios-export/build/SwiftExport/{gradleTarget}/{Configuration}/files
        """
        let schema = try PackSchema(yamlData: Data(yaml.utf8))
        #expect(schema.frameworks?.first?.artifactKind == .swiftExport)

        let root = FileManager.default.temporaryDirectory
            .appending(path: "xtool-swiftexport-\(UUID().uuidString)", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let runtimeDir = root.appending(path: "KotlinRuntime", directoryHint: .isDirectory)
        let commonDir = root.appending(path: "Common", directoryHint: .isDirectory)
        let bridgeDir = root.appending(path: "Bridge", directoryHint: .isDirectory)
        for dir in [runtimeDir, commonDir, bridgeDir] {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        }
        try Data("public struct KotlinBase {}\n".utf8).write(to: runtimeDir.appending(path: "Runtime.swift"))
        try Data("import KotlinRuntime\npublic struct Person {}\n".utf8).write(to: commonDir.appending(path: "Common.swift"))
        try Data("module Bridge { header \"bridge.h\" export * }\n".utf8)
            .write(to: bridgeDir.appending(path: "module.modulemap"))
        try Data("void kt_bridge(void);\n".utf8).write(to: bridgeDir.appending(path: "bridge.h"))

        let discovered = try SwiftExportPackager.discoverModules(in: root)
        #expect(discovered.modules.map(\.name) == ["KotlinRuntime", "Common"])
        #expect(discovered.moduleMaps.count == 1)

        let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "18.0")
        let libA = root.appending(path: "libSwiftExportBinary.a")
        let staged = StagedFramework(
            name: "Shared",
            frameworkURL: libA,
            bundleID: "com.surrus.peopleinspace.Shared",
            linkage: .static,
            swiftExport: SwiftExportArtifacts(
                staticLibraries: [libA],
                moduleSearchPaths: [root],
                moduleMapPaths: discovered.moduleMaps,
                headerSearchPaths: discovered.headerDirs
            )
        )
        let request = OriginalHostCompiler.Request(
            moduleName: "PeopleInSpace",
            executableName: "PeopleInSpace",
            destination: destination,
            configuration: .debug,
            swiftSources: [root.appending(path: "App.swift")],
            frameworks: [staged],
            outputExecutableURL: root.appending(path: "PeopleInSpace")
        )
        let args = OriginalHostCompiler.buildSwiftcArguments(for: request, sdkRoot: "/sdk", objcObjects: [])
        #expect(args.contains("-I"))
        #expect(args.contains(root.path))
        #expect(args.contains("-fmodule-map-file=\(bridgeDir.appending(path: "module.modulemap").path)"))
        #expect(args.contains(libA.path))
        #expect(!args.contains("-framework"))
    }

    /// #41: Kotlin 2.5's generated SwiftPM package (build/SPMPackage/<target>/<Config>) is the module source: the
    /// link invocation also generates it, Package.swift is not a module, each bridge map is passed once (and its
    /// duplicate's directory is not a header path), modules share one -package-name, and gradleEnv reaches Gradle.
    @Test func swiftExportUsesGeneratedSPMPackageOnceWithPackageNameAndGradleEnv() throws {
        let yaml = """
        version: 2
        product: PeopleInSpace
        bundleID: com.surrus.peopleinspace
        host:
          sources: [iosApp/App.swift]
        frameworks:
          - producer: gradle
            artifactKind: swiftExport
            module: ":ios-export"
            name: Shared
            wrapper: bridge/gradlew
            gradleArgs: ["-Pkotlin.disableSwiftPMImport=true"]
            gradleEnv:
              XTOOL_KONAN_TARGET: "{konanTarget}"
              KOTLIN_LINUX_APPLE: /opt/kla
        """
        let schema = try PackSchema(yamlData: Data(yaml.utf8))
        let fw = try #require(schema.frameworks?.first)
        #expect(fw.gradleEnv == ["XTOOL_KONAN_TARGET": "{konanTarget}", "KOTLIN_LINUX_APPLE": "/opt/kla"])
        #expect(try GradleFrameworkProducer.gradleEnvironment(fw).count == 2)
        var bad = fw
        bad.gradleEnv = ["NOT-A-NAME": "x"]
        #expect(throws: (any Error).self) { try GradleFrameworkProducer.gradleEnvironment(bad) }

        let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "18.0")
        // Kotlin 2.5 registers the per-target Swift Export tasks only under an Xcode build phase's variables
        let xcodeEnv = GradleFrameworkProducer.swiftExportXcodeEnvironment(
            destination: destination, configuration: .debug, buildDirectory: URL(fileURLWithPath: "/w/.build/x"))
        #expect(xcodeEnv["CONFIGURATION"] == "Debug")
        #expect(xcodeEnv["SDK_NAME"] == "iphonesimulator")
        #expect(xcodeEnv["ARCHS"] == "arm64")
        #expect(xcodeEnv["TARGET_BUILD_DIR"] == "/w/.build/x/Debug-iphonesimulator")
        #expect(xcodeEnv["FRAMEWORKS_FOLDER_PATH"] == "Frameworks")
        #expect(xcodeEnv["IPHONEOS_DEPLOYMENT_TARGET"] == "18.0")
        let root = FileManager.default.temporaryDirectory
            .appending(path: "xtool-spm-\(UUID().uuidString)", directoryHint: .isDirectory)
        defer { try? FileManager.default.removeItem(at: root) }
        if destination.toolsetBinPath == nil {
            // swiftc -emit-library -static archives with `libtool`: a link to llvm-libtool-darwin found on PATH
            let bin = root.appending(path: "bin", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
            let fake = bin.appending(path: "llvm-libtool-darwin-18")
            try Data("#!/bin/sh\n".utf8).write(to: fake)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fake.path)
            let fakeDsym = bin.appending(path: "llvm-dsymutil-18")
            try Data("#!/bin/sh\n".utf8).write(to: fakeDsym)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeDsym.path)
            let tools = try #require(try SwiftExportPackager.librarianToolsDirectory(
                destination: destination, stagingDir: root.appending(path: "stage"), environment: ["PATH": bin.path]))
            let target = try FileManager.default.destinationOfSymbolicLink(atPath: tools.appending(path: "libtool").path)
            #expect(URL(fileURLWithPath: target).lastPathComponent == "llvm-libtool-darwin-18")
            let dsym = try FileManager.default.destinationOfSymbolicLink(atPath: tools.appending(path: "dsymutil").path)
            #expect(URL(fileURLWithPath: dsym).lastPathComponent == "llvm-dsymutil-18")
            #expect(try SwiftExportPackager.librarianToolsDirectory(
                destination: destination, stagingDir: root.appending(path: "stage2"), environment: ["PATH": ""]) == nil)
            // ubuntu-24.04's llvm-18 package installs only `dsymutil-18`: found too, by both lookups
            let ubuntu = root.appending(path: "ubuntu-bin", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: ubuntu, withIntermediateDirectories: true)
            for name in ["llvm-libtool-darwin-18", "dsymutil-18"] {
                let file = ubuntu.appending(path: name)
                try Data("#!/bin/sh\n".utf8).write(to: file)
                try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: file.path)
            }
            #expect(ReleaseSymbols.tool(for: destination, environment: ["PATH": ubuntu.path])?.lastPathComponent == "dsymutil-18")
            #expect(ReleaseSymbols.tool(for: destination, environment: ["PATH": ""]) == nil)
            let ubuntuTools = try #require(try SwiftExportPackager.librarianToolsDirectory(
                destination: destination, stagingDir: root.appending(path: "stage3"), environment: ["PATH": ubuntu.path]))
            let ubuntuDsym = try FileManager.default.destinationOfSymbolicLink(atPath: ubuntuTools.appending(path: "dsymutil").path)
            #expect(URL(fileURLWithPath: ubuntuDsym).lastPathComponent == "dsymutil-18")
            #if !os(Windows)
            // darwin-tools-linux-llvm >= 1.3.0 ships `bin/llvm-lib` as a shell wrapper using `$(dirname "$0")/llvm`:
            // wrapping instead of symlinking preserves `$0` so sibling `llvm` is resolved inside toolset/bin.
            let wrappedBin = root.appending(path: "wrapped-bin", directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: wrappedBin, withIntermediateDirectories: true)
            let siblingLlvm = wrappedBin.appending(path: "llvm")
            try Data("#!/bin/sh\necho \"MULTICALL:$*\"\n".utf8).write(to: siblingLlvm)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: siblingLlvm.path)
            let wrapperLib = wrappedBin.appending(path: "llvm-libtool-darwin")
            try Data("#!/bin/sh\nexec \"$(dirname \"$0\")/llvm\" llvm-libtool-darwin \"$@\"\n".utf8).write(to: wrapperLib)
            try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: wrapperLib.path)
            let wrappedTools = try #require(try SwiftExportPackager.librarianToolsDirectory(
                destination: destination, stagingDir: root.appending(path: "stage4"), environment: ["PATH": wrappedBin.path]))
            let proc = Process()
            proc.executableURL = wrappedTools.appending(path: "libtool")
            proc.arguments = ["-static", "foo.o"]
            let pipe = Pipe()
            proc.standardOutput = pipe
            try proc.run()
            proc.waitUntilExit()
            #expect(proc.terminationStatus == 0)
            let out = String(data: pipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            #expect(out.contains("MULTICALL:llvm-libtool-darwin -static foo.o"))
            #endif
        }
        let plan = GradleFrameworkProducer.buildInvocationArguments(
            config: fw, destination: destination, configuration: .debug, projectRoot: root
        )
        let link = try #require(plan.last)
        let generate = try #require(link.firstIndex(of: ":ios-export:iosSimulatorArm64DebugGenerateSPMPackage"))
        let linkTask = try #require(link.firstIndex(of: ":ios-export:linkSwiftExportBinaryDebugStaticIosSimulatorArm64"))
        #expect(generate < linkTask)
        #expect(link.contains("-Pkotlin.disableSwiftPMImport=true"))

        let package = root.appending(path: "ios-export/build/SPMPackage/iosSimulatorArm64/Debug", directoryHint: .isDirectory)
        let files: [String: String] = [
            "Package.swift": "// swift-tools-version: 5.9\nimport PackageDescription\n",
            "Sources/KotlinRuntimeSupport/KotlinRuntimeSupport.swift": "import KotlinRuntimeSupportBridge\npackage struct R {}\n",
            "Sources/Shared/Shared.swift": "import KotlinRuntimeSupport\nimport SharedBridge_Shared\npublic struct P {}\n",
            "Sources/KotlinRuntimeSupportBridge/include/module.modulemap": "module KotlinRuntimeSupportBridge {\n  header \"b.h\"\n}\n",
            "Sources/KotlinRuntimeSupportBridge/include/b.h": "void b(void);\n",
            "OtherIncludes/KotlinRuntimeSupportBridge/module.modulemap": "module KotlinRuntimeSupportBridge {\n  header \"b.h\"\n}\n",
            "OtherIncludes/KotlinRuntimeSupportBridge/b.h": "void b(void);\n",
            "OtherIncludes/KotlinRuntime/module.modulemap": "module KotlinRuntime {\n  header \"KotlinBase.h\"\n}\n",
            "OtherIncludes/KotlinRuntime/KotlinBase.h": "void k(void);\n",
        ]
        for (path, text) in files {
            let url = package.appending(path: path)
            try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try Data(text.utf8).write(to: url)
        }
        try FileManager.default.createDirectory(
            at: root.appending(path: "ios-export/build/SwiftExport/iosSimulatorArm64/Debug/files"),
            withIntermediateDirectories: true
        )
        let modulesDir = SwiftExportPackager.defaultSwiftModulesDirectory(
            projectRoot: root, module: ":ios-export", destination: destination, configuration: .debug
        )
        #expect(modulesDir.standardizedFileURL.path == package.standardizedFileURL.path)

        let discovered = try SwiftExportPackager.discoverModules(in: modulesDir)
        #expect(discovered.modules.map(\.name) == ["KotlinRuntimeSupport", "Shared"])
        let maps = discovered.moduleMaps.map { $0.path.replacingOccurrences(of: package.standardizedFileURL.path + "/", with: "") }
        #expect(maps.sorted() == [
            "OtherIncludes/KotlinRuntime/module.modulemap",
            "Sources/KotlinRuntimeSupportBridge/include/module.modulemap",
        ])
        let headers = discovered.headerDirs.map(\.lastPathComponent)
        #expect(!discovered.headerDirs.contains { $0.path.hasSuffix("OtherIncludes/KotlinRuntimeSupportBridge") })
        #expect(headers.contains("include"))

        let shared = try #require(discovered.modules.last)
        let args = SwiftExportPackager.buildModuleCompileArguments(
            module: shared, destination: destination, configuration: .debug, sdkRoot: "/sdk",
            moduleSearchPaths: [], headerSearchPaths: discovered.headerDirs, moduleMapPaths: discovered.moduleMaps,
            outputArchiveURL: root.appending(path: "libShared.a"), outputModuleURL: root.appending(path: "Shared.swiftmodule")
        )
        let name = try #require(args.firstIndex(of: "-package-name"))
        #expect(args[name + 1] == "KotlinSwiftExport")
        // debug info for the frontend only: a driver-level -g would plan a dSYM (dsymutil) for the static archive
        #expect(args.filter { $0 == "-g" }.count == 1)
        let frontendG = try #require(args.firstIndex(of: "-g"))
        #expect(args[frontendG - 1] == "-Xfrontend")
    }

    @Test func dmgPackagerWrapsRawImageWithValidUDIFKolyTrailer() throws {
        let root = FileManager.default.temporaryDirectory
            .appending(path: "xtool-dmg-\(UUID().uuidString)", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let rawURL = root.appending(path: "raw.img")
        let dmgURL = root.appending(path: "App.dmg")
        let payload = Data(repeating: 0xAB, count: 1000)
        try payload.write(to: rawURL)

        try DMGPackager.wrapRawImageAsUDIF(rawImageURL: rawURL, outputDMGURL: dmgURL)
        let dmgData = try Data(contentsOf: dmgURL)
        #expect(dmgData.count > 1024 + 512)
        let trailer = dmgData.suffix(512)
        #expect(String(data: trailer.prefix(4), encoding: .utf8) == "koly")
        let paddedPayload = payload + Data(repeating: 0, count: 24)
        #expect(DMGPackager.crc32(paddedPayload) != 0)
    }

    @Test func signCommandBuildsExternalRCodesignArguments() {
        let work = URL(fileURLWithPath: "/tmp/work", isDirectory: true)
        let target = URL(fileURLWithPath: "/tmp/work/App.dmg")
        let args = SignCommand.buildExternalRCodesignArguments(
            targetURL: target,
            workingDir: work,
            p12Path: "cert.p12",
            p12Password: "secret",
            certPath: nil,
            keyPath: nil,
            entitlementsPath: "ent.plist",
            hardenedRuntime: true,
            timestamp: true,
            timestampURL: nil
        )
        #expect(args == [
            "sign",
            "--p12-file", "/tmp/work/cert.p12",
            "--p12-password", "secret",
            "--entitlements-xml-file", "/tmp/work/ent.plist",
            "--code-signature-flags", "runtime",
            "--timestamp-url", "http://timestamp.apple.com/ts01",
            "/tmp/work/App.dmg",
        ])

        // Paths containing `:` (such as Windows drive-letter paths `C:\...`) must be
        // scoped with `@main:` so rcodesign's `splitn(2, ':')` does not treat `C` as scope.
        let colonArgs = SignCommand.buildExternalRCodesignArguments(
            targetURL: target,
            workingDir: work,
            p12Path: nil,
            p12Password: nil,
            certPath: nil,
            keyPath: nil,
            entitlementsPath: "dir:with:colon/ent.plist",
            hardenedRuntime: false,
            timestamp: false,
            timestampURL: nil
        )
        #expect(colonArgs == [
            "sign",
            "--entitlements-xml-file", "@main:/tmp/work/dir:with:colon/ent.plist",
            "/tmp/work/App.dmg",
        ])
    }

    @Test func signCommandResolvesBundleExecutableForVerification() throws {
        let root = FileManager.default.temporaryDirectory
            .appending(path: "xtool-sign-verify-\(UUID().uuidString)", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let macApp = root.appending(path: "Probe.app", directoryHint: .isDirectory)
        let macExecDir = macApp.appending(path: "Contents/MacOS", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: macExecDir, withIntermediateDirectories: true)
        let macExec = macExecDir.appending(path: "Probe")
        try Data([0xCF, 0xFA, 0xED, 0xFE]).write(to: macExec)
        let plist = try PropertyListSerialization.data(
            fromPropertyList: ["CFBundleExecutable": "Probe"],
            format: .xml,
            options: 0
        )
        try plist.write(to: macApp.appending(path: "Contents/Info.plist"))
        #expect(SignCommand.resolveVerificationTarget(for: macApp) == macExec)

        let iosApp = root.appending(path: "Mobile.app", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: iosApp, withIntermediateDirectories: true)
        let iosExec = iosApp.appending(path: "Mobile")
        try Data([0xCF, 0xFA, 0xED, 0xFE]).write(to: iosExec)
        let iosPlist = try PropertyListSerialization.data(
            fromPropertyList: ["CFBundleExecutable": "Mobile"],
            format: .xml,
            options: 0
        )
        try iosPlist.write(to: iosApp.appending(path: "Info.plist"))
        #expect(SignCommand.resolveVerificationTarget(for: iosApp) == iosExec)
    }

    @Test func sdkBuilderPinsForkedOpenAppleMacrosVersion() {
        #expect(SDKBuilder.oamVersion == "1.5.0-x86sim.4")
        // every tarball SDKBuilder downloads has a SHA-256 pin
        for arch in ["x86_64", "aarch64"] {
            for name in ["toolset-\(arch).tar.gz", "OpenAppleMacrosServer-\(arch).tar.gz"] {
                let pin = SDKBuilder.tarballSHA256[name]
                #expect(pin?.count == 64 && pin?.allSatisfy(\.isHexDigit) == true, "\(name)")
            }
        }
    }

    @Test func bundleSymlinkChecksFollowDanglingLinksByHand() throws {
        let root = FileManager.default.temporaryDirectory
            .appending(path: "xtool-dangling-\(UUID().uuidString)", directoryHint: .isDirectory)
        defer { try? FileManager.default.removeItem(at: root) }
        let app = root.appending(path: "App.app", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: app, withIntermediateDirectories: true)
        let rootPath = app.resolvingSymlinksInPath().path
        // a dangling link out of the bundle: resolvingSymlinksInPath alone leaves it looking inside
        let out = app.appending(path: "out")
        try FileManager.default.createSymbolicLink(atPath: out.path, withDestinationPath: "/nonexistent-\(UUID().uuidString)/x")
        #expect(try !BundleAssembler.symlinkChainStaysInside(out, root: rootPath))
        let up = app.appending(path: "up")
        try FileManager.default.createSymbolicLink(atPath: up.path, withDestinationPath: "../missing")
        #expect(try !BundleAssembler.symlinkChainStaysInside(up, root: rootPath))
        let inside = app.appending(path: "in")
        try FileManager.default.createSymbolicLink(atPath: inside.path, withDestinationPath: "later/file")
        #expect(try BundleAssembler.symlinkChainStaysInside(inside, root: rootPath))
        #expect(throws: (any Error).self) {
            try BundleAssembler.verifyNoEscapingSymlinks(inside: app, allowedRoot: app)
        }
    }

    @Test func signCommandVerifiesAdHocMachOAndDMGSignatures() throws {
        let root = FileManager.default.temporaryDirectory
            .appending(path: "xtool-sign-verify-70-\(UUID().uuidString)", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        func be32(_ val: UInt32) -> Data {
            Data([
                UInt8((val >> 24) & 0xFF),
                UInt8((val >> 16) & 0xFF),
                UInt8((val >> 8) & 0xFF),
                UInt8(val & 0xFF),
            ])
        }
        func le32(_ val: UInt32) -> Data {
            Data([
                UInt8(val & 0xFF),
                UInt8((val >> 8) & 0xFF),
                UInt8((val >> 16) & 0xFF),
                UInt8((val >> 24) & 0xFF),
            ])
        }

        // Build minimal CS_ADHOC SuperBlob (0xfade0cc0) containing a 44-byte CodeDirectory (0xfade0c02).
        var codeDir = Data()
        codeDir.append(be32(0xFADE_0C02))
        codeDir.append(be32(44))
        codeDir.append(be32(0x0002_0400)) // version
        codeDir.append(be32(0x0000_0002)) // CS_ADHOC
        codeDir.append(Data(repeating: 0, count: 28))

        let sbLen = UInt32(12 + 8 + codeDir.count)
        var superBlob = Data()
        superBlob.append(be32(0xFADE_0CC0))
        superBlob.append(be32(sbLen))
        superBlob.append(be32(1))
        superBlob.append(be32(0)) // CSSLOT_CODEDIRECTORY
        superBlob.append(be32(20)) // offset
        superBlob.append(codeDir)

        // 1. Ad-hoc Mach-O 64-bit binary with LC_CODE_SIGNATURE passes; unsigned rejects.
        var macho = Data()
        macho.append(le32(0xFEED_FACF)) // MH_MAGIC_64
        macho.append(le32(0x0100_000C)) // CPU_TYPE_ARM64
        macho.append(le32(0))
        macho.append(le32(2)) // MH_EXECUTE
        macho.append(le32(1)) // ncmds = 1
        macho.append(le32(16)) // sizeofcmds = 16
        macho.append(le32(0)) // flags
        macho.append(le32(0)) // reserved
        macho.append(le32(0x1D)) // LC_CODE_SIGNATURE
        macho.append(le32(16)) // cmdsize
        macho.append(le32(48)) // dataoff
        macho.append(le32(UInt32(superBlob.count))) // datasize
        macho.append(superBlob)

        let signedMachO = root.appending(path: "SignedBin")
        try macho.write(to: signedMachO)
        try SignCommand.verifyMachOAdHocSignature(at: signedMachO)

        let unsignedMachO = root.appending(path: "UnsignedBin")
        var noSig = Data(macho.prefix(32))
        noSig.replaceSubrange(16..<20, with: le32(0))
        try noSig.write(to: unsignedMachO)
        #expect(throws: Error.self) {
            try SignCommand.verifyMachOAdHocSignature(at: unsignedMachO)
        }

        // 2. UDIF DMG with appended SuperBlob between XML and koly trailer passes; unsigned rejects.
        let rawURL = root.appending(path: "raw.img")
        let dmgURL = root.appending(path: "Unsigned.dmg")
        try Data(repeating: 0xCD, count: 1024).write(to: rawURL)
        try DMGPackager.wrapRawImageAsUDIF(rawImageURL: rawURL, outputDMGURL: dmgURL)
        #expect(throws: Error.self) {
            try SignCommand.verifyDMGSignature(at: dmgURL, requireCMS: false)
        }

        let unsignedBytes = try Data(contentsOf: dmgURL)
        let bodyBeforeKoly = unsignedBytes.dropLast(512)
        let koly = unsignedBytes.suffix(512)
        var signedDMGBytes = Data(bodyBeforeKoly)
        signedDMGBytes.append(superBlob)
        signedDMGBytes.append(koly)
        let signedDMG = root.appending(path: "Signed.dmg")
        try signedDMGBytes.write(to: signedDMG)
        try SignCommand.verifyDMGSignature(at: signedDMG, requireCMS: false)
        #expect(throws: Error.self) {
            try SignCommand.verifyDMGSignature(at: signedDMG, requireCMS: true)
        }
    }

    @Test func swiftExportHandlesSwift6AccessImportsParallelWavesAndMulticallSymlinks() throws {
        let root = FileManager.default.temporaryDirectory
            .appending(path: "xtool-swiftexport-waves-\(UUID().uuidString)", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        func makeMod(_ name: String, source: String) throws -> SwiftExportPackager.ExportedModule {
            let dir = root.appending(path: name, directoryHint: .isDirectory)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            let file = dir.appending(path: "\(name).swift")
            try Data(source.utf8).write(to: file)
            return SwiftExportPackager.ExportedModule(
                name: name,
                swiftSources: [file],
                moduleMap: nil,
                headerDirectories: []
            )
        }

        // Core has no deps; Auth and Cache both import Core via Swift 6 access-level / attribute imports;
        // Feature imports both Auth and Cache -> waves must be [[Core], [Auth, Cache], [Feature]].
        let core = try makeMod("Core", source: "public struct CoreType {}\n")
        let auth = try makeMod("Auth", source: "package import Core\npublic struct AuthType {}\n")
        let cache = try makeMod("Cache", source: "@preconcurrency public import Core\npublic struct CacheType {}\n")
        let feature = try makeMod("Feature", source: "@_implementationOnly internal import Auth\nprivate import Cache\npublic struct Feat {}\n")

        let waves = SwiftExportPackager.sortModulesIntoWaves([feature, cache, auth, core])
        #expect(waves.map { $0.map(\.name) } == [["Core"], ["Auth", "Cache"], ["Feature"]])

        // Cycle breaks must emit deterministic 1-element waves rather than compiling cycle members in parallel.
        let cycA = try makeMod("CycA", source: "public import CycB\n")
        let cycB = try makeMod("CycB", source: "package import CycA\n")
        let cycWaves = SwiftExportPackager.sortModulesIntoWaves([cycB, cycA])
        #expect(cycWaves.map { $0.map(\.name) } == [["CycA"], ["CycB"]])

        // Windows .shim relative target rewriting (handles CRLF and emits exact `target=<path>` without spaces/quotes).
        let baseDir = URL(fileURLWithPath: "/opt/toolset/bin", isDirectory: true)
        let rewritten = SwiftExportPackager.absolutizeShimTargets(
            "target=orig\\llvm-lib.exe\r\narg=-static\r\n",
            relativeTo: baseDir
        )
        let firstLine = rewritten.split(whereSeparator: \.isNewline).first.map(String.init) ?? ""
        #expect(firstLine.hasPrefix("target="))
        #expect(!firstLine.contains("\""))
        #expect(!firstLine.contains(" = "))
        #expect(firstLine.hasSuffix("orig/llvm-lib.exe") || firstLine.hasSuffix("orig\\llvm-lib.exe"))
        #expect(firstLine != "target=orig\\llvm-lib.exe")

        #if !os(Windows)
        // POSIX multicall symlink (`llvm-libtool-darwin -> fake-llvm`) AND `${0%/*}` shell wrapper
        // must both be wrapped so `argv[0]` stays `llvm-libtool-darwin` instead of `libtool`.
        let mcBin = root.appending(path: "mc-bin", directoryHint: .isDirectory)
        try FileManager.default.createDirectory(at: mcBin, withIntermediateDirectories: true)
        let fakeLlvm = mcBin.appending(path: "fake-llvm")
        try Data("#!/bin/sh\necho \"ARGV0:$(basename \"$0\") ARGS:$*\"\n".utf8).write(to: fakeLlvm)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeLlvm.path)
        let mcLink = mcBin.appending(path: "llvm-libtool-darwin")
        try FileManager.default.createSymbolicLink(at: mcLink, withDestinationURL: fakeLlvm)

        let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "17.0")
        let toolsDir = try #require(
            try SwiftExportPackager.librarianToolsDirectory(
                destination: destination,
                stagingDir: root.appending(path: "mc-stage", directoryHint: .isDirectory),
                environment: ["PATH": mcBin.path]
            )
        )
        let proc = Process()
        proc.executableURL = toolsDir.appending(path: "libtool")
        proc.arguments = ["-static", "a.o"]
        let pipe = Pipe()
        proc.standardOutput = pipe
        try proc.run()
        proc.waitUntilExit()
        #expect(proc.terminationStatus == 0)
        let out = String(data: pipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
        #expect(out.contains("ARGV0:llvm-libtool-darwin ARGS:-static a.o"), "got: \(out)")
        #endif
    }
}
