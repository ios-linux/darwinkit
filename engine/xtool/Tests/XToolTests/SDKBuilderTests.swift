import Dependencies
import Foundation
import PackLib
import Testing
import XCLIUtils
import XUtils
@testable import XToolSupport

struct SDKBuilderTests {
    @Test(arguments: [false, true])
    func slimImportAcceptsStagedIOSSdks(withAliases: Bool) async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        try fixture.addSDK("iPhoneOS", withAlias: withAliases)
        try fixture.addSDK("iPhoneSimulator", withAlias: withAliases)

        let definition = try await fixture.importDeveloper(mode: .buildSlim)

        #expect(Set(definition.targetTriples.keys) == [
            "arm64-apple-ios", "arm64-apple-ios-simulator", "x86_64-apple-ios-simulator",
        ])
        #expect(definition.targetTriples["arm64-apple-ios"]?.sdkRootPath == fixture.sdkPath("iPhoneOS"))
        #expect(definition.targetTriples["arm64-apple-ios-simulator"]?.sdkRootPath == fixture.sdkPath("iPhoneSimulator"))
        #expect(definition.targetTriples["x86_64-apple-ios-simulator"]?.sdkRootPath == fixture.sdkPath("iPhoneSimulator"))
        #expect(!FileManager.default.fileExists(atPath: fixture.output.appending(path: fixture.macPlatformPath).path))

        let frameworks = fixture.output.appending(path: "\(fixture.sdkPath("iPhoneOS"))/System/Library/Frameworks")
        let link = frameworks.appending(path: "XCTest.framework")
        let destination = try FileManager.default.destinationOfSymbolicLink(atPath: link.path)
        #expect(destination == "../../../../../Library/Frameworks/XCTest.framework")
    }

    @Test func slimImportSymlinksTestingCrossImportFrameworksAndSwiftLibSearchPath() async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        try fixture.addSDK("iPhoneOS")
        try fixture.addSDK("iPhoneSimulator")

        let simDev = fixture.app.appending(path: "Contents/Developer/Platforms/iPhoneSimulator.platform/Developer")
        try FileManager.default.createDirectory(
            at: simDev.appending(path: "Library/Frameworks/_Testing_Foundation.framework"),
            withIntermediateDirectories: true
        )
        try FileManager.default.createDirectory(
            at: simDev.appending(path: "usr/lib/swift"),
            withIntermediateDirectories: true
        )

        let definition = try await fixture.importDeveloper(mode: .buildSlim)

        let simFrameworks = fixture.output.appending(path: "\(fixture.sdkPath("iPhoneSimulator"))/System/Library/Frameworks")
        let overlayLink = simFrameworks.appending(path: "_Testing_Foundation.framework")
        let dest = try FileManager.default.destinationOfSymbolicLink(atPath: overlayLink.path)
        #expect(dest == "../../../../../Library/Frameworks/_Testing_Foundation.framework")
        let simTriple = try #require(definition.targetTriples["arm64-apple-ios-simulator"])
        #expect(simTriple.includeSearchPaths.contains("Developer/Platforms/iPhoneSimulator.platform/Developer/usr/lib/swift"))
        #expect(simTriple.librarySearchPaths.contains("Developer/Platforms/iPhoneSimulator.platform/Developer/usr/lib/swift"))
    }

    @Test(arguments: ["arm64-apple-ios", "arm64-apple-ios-simulator"])
    func originalHostSelectsBundledMachOLinker(triple: String) throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        let bin = fixture.output.appending(path: "toolset/bin")
        try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
        let sdk = try #require(DarwinSDK(bundle: fixture.output))
        let destination = try AppleBuildDestination.resolve(triple: triple, minimumOS: "16.0", darwinSDK: sdk)
        func arguments(_ flags: [String] = []) -> [String] {
            let request = OriginalHostCompiler.Request(
                moduleName: "Host", executableName: "Host", destination: destination,
                configuration: .release, swiftSources: [fixture.root.appending(path: "Host.swift")],
                extraSwiftFlags: flags, outputExecutableURL: fixture.root.appending(path: "Host")
            )
            return OriginalHostCompiler.buildSwiftcArguments(for: request, sdkRoot: fixture.root.path, objcObjects: [])
        }
        #expect(!arguments().contains { $0.hasPrefix("-use-ld=") || $0.hasPrefix("-ld-path=") || $0 == "-Xclang-linker" })
        let linker = bin.appending(path: "ld64.lld")
        try Data().write(to: linker)
        let args = arguments()
        let selection = args.filter { $0.hasPrefix("-use-ld=") || $0.hasPrefix("-ld-path=") }
        #expect(selection == ["-use-ld=lld", "-ld-path=\(linker.path)"])
        let forwarded = zip(args, args.dropFirst()).filter { $0.0 == "-Xclang-linker" }.map { $0.1 }
        #expect(forwarded == ["-isysroot", fixture.root.path])
        for flags in [
            ["-use-ld=/custom/ld"], ["-ld-path=/custom/ld"],
            ["-Xclang-linker", "--ld-path=/custom/ld"], ["-Xclang-linker", "-fuse-ld=custom"],
        ] {
            let custom = arguments(flags)
            #expect(flags.allSatisfy { custom.contains($0) })
            #expect(selection.allSatisfy { !custom.contains($0) })
        }

        let suffix = triple.contains("simulator") ? "iossim" : "ios"
        let clangRes = fixture.output.appending(path: "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang")
        let darwinRT = clangRes.appending(path: "lib/darwin")
        try FileManager.default.createDirectory(at: darwinRT, withIntermediateDirectories: true)
        try Data("!<arch>\n".utf8).write(to: darwinRT.appending(path: "libclang_rt.\(suffix).a"))

        let withRT = try AppleBuildDestination.resolve(triple: triple, minimumOS: "16.0", darwinSDK: sdk)
        #expect(withRT.clangResourceDirPath == clangRes.standardizedFileURL.path)
        func argumentsWithRT(_ flags: [String] = []) -> [String] {
            let request = OriginalHostCompiler.Request(
                moduleName: "Host", executableName: "Host", destination: withRT,
                configuration: .release, swiftSources: [fixture.root.appending(path: "Host.swift")],
                extraSwiftFlags: flags, outputExecutableURL: fixture.root.appending(path: "Host")
            )
            return OriginalHostCompiler.buildSwiftcArguments(for: request, sdkRoot: fixture.root.path, objcObjects: [])
        }
        let rtArgs = argumentsWithRT()
        let rtForwarded = zip(rtArgs, rtArgs.dropFirst()).filter { $0.0 == "-Xclang-linker" }.map { $0.1 }
        #expect(rtForwarded == ["-isysroot", fixture.root.path, "-resource-dir", clangRes.standardizedFileURL.path])

        for overrideFlags in [
            ["-Xclang-linker", "-resource-dir", "-Xclang-linker", "/custom/clang"],
            ["-Xclang-linker", "-resource-dir=/custom/clang"],
        ] {
            let overridden = argumentsWithRT(overrideFlags)
            let overriddenForwarded = zip(overridden, overridden.dropFirst())
                .filter { $0.0 == "-Xclang-linker" }
                .map { $0.1 }
            #expect(!overriddenForwarded.contains(clangRes.standardizedFileURL.path))
        }

        // Removing swift/clang runtime falls back to usr/lib/clang/<version>.
        try FileManager.default.removeItem(at: darwinRT)
        let versionedClang = fixture.output.appending(path: "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/clang/17")
        let versionedRT = versionedClang.appending(path: "lib/darwin")
        try FileManager.default.createDirectory(at: versionedRT, withIntermediateDirectories: true)
        try Data("!<arch>\n".utf8).write(to: versionedRT.appending(path: "libclang_rt.\(suffix).a"))
        let fallbackRT = try AppleBuildDestination.resolve(triple: triple, minimumOS: "16.0", darwinSDK: sdk)
        #expect(fallbackRT.clangResourceDirPath == versionedClang.standardizedFileURL.path)
    }

    @Test func originalHostUsesSlimSDKSwiftResources() async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        try fixture.addSDK("iPhoneOS")
        try fixture.addSDK("iPhoneSimulator")

        let resourcePath = "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
        let shims = fixture.app.appending(path: "Contents/\(resourcePath)/shims")
        let moduleMap = Data("module SwiftShims { header \"SwiftShims.h\" export * }".utf8)
        try FileManager.default.createDirectory(at: shims, withIntermediateDirectories: true)
        try moduleMap.write(to: shims.appending(path: "module.modulemap"))
        try Data("typedef int SwiftShimsFixture;\n".utf8).write(to: shims.appending(path: "SwiftShims.h"))

        let definition = try await fixture.importDeveloper(mode: .buildSlim)
        try JSONEncoder().encode(definition).write(to: fixture.output.appending(path: "swift-sdk.json"))
        try FileManager.default.removeItem(at: fixture.app)

        let sdk = try #require(DarwinSDK(bundle: fixture.output))
        let destination = try AppleBuildDestination.resolve(
            triple: "arm64-apple-ios-simulator",
            minimumOS: "17.0",
            darwinSDK: sdk
        )
        let sdkRoot = try #require(destination.sdkRootPath)
        let resources = fixture.output.appending(path: resourcePath)
        let installedModuleMap = try Data(contentsOf: resources.appending(path: "shims/module.modulemap"))
        #expect(installedModuleMap == moduleMap)
        #expect(FileManager.default.isReadableFile(atPath: resources.appending(path: "shims/SwiftShims.h").path))

        let request = OriginalHostCompiler.Request(
            moduleName: "Fixture",
            executableName: "Fixture",
            destination: destination,
            configuration: .debug,
            swiftSources: [fixture.root.appending(path: "Host.swift")],
            outputExecutableURL: fixture.root.appending(path: "Fixture")
        )
        let args = OriginalHostCompiler.buildSwiftcArguments(for: request, sdkRoot: sdkRoot, objcObjects: [])
        let flag = try #require(args.firstIndex(of: "-resource-dir"))
        #expect(args.dropFirst(flag + 1).first == resources.standardizedFileURL.path)

        let customResources = fixture.output.appending(path: "CustomSwiftResources")
        try FileManager.default.createDirectory(at: customResources, withIntermediateDirectories: true)
        var overridden = definition
        for (triple, var entry) in overridden.targetTriples {
            entry.swiftResourcesPath = "CustomSwiftResources"
            overridden.targetTriples[triple] = entry
        }
        try JSONEncoder().encode(overridden).write(to: fixture.output.appending(path: "swift-sdk.json"))
        let customDest = try AppleBuildDestination.resolve(
            triple: "arm64-apple-ios-simulator",
            minimumOS: "17.0",
            darwinSDK: sdk
        )
        #expect(customDest.swiftResourcesPath == customResources.standardizedFileURL.path)

        try FileManager.default.removeItem(at: fixture.output.appending(path: "swift-sdk.json"))
        let fallbackDest = try AppleBuildDestination.resolve(
            triple: "arm64-apple-ios-simulator",
            minimumOS: "17.0",
            darwinSDK: sdk
        )
        #expect(fallbackDest.swiftResourcesPath == resources.standardizedFileURL.path)
    }

    @Test(arguments: [SDKBuilder.Mode.buildSlim, .buildNormal])
    func fullImportKeepsMacOSTriples(mode: SDKBuilder.Mode) async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        for platform in ["iPhoneOS", "iPhoneSimulator", "MacOSX"] {
            try fixture.addSDK(platform, withAlias: true, withManifest: true)
        }

        let definition = try await fixture.importDeveloper(mode: mode)

        #expect(Set(definition.targetTriples.keys) == [
            "arm64-apple-ios", "arm64-apple-ios-simulator", "x86_64-apple-ios-simulator",
            "arm64-apple-macosx", "x86_64-apple-macosx",
        ])
        for triple in ["arm64-apple-macosx", "x86_64-apple-macosx"] {
            #expect(definition.targetTriples[triple]?.sdkRootPath == fixture.sdkPath("MacOSX"))
        }
        let manifest = fixture.output.appending(path: "\(fixture.macPlatformPath)/Info.plist")
        let contents = try String(contentsOf: manifest, encoding: .utf8)
        #expect(contents.contains("SWIFT_RESOURCE_DIR"))
        #expect(contents.contains("STRIP_BITCODE_FROM_COPIED_FILES"))
    }

    @Test func slimImportPreservesApplicationSupportStubsAndInstallsResourceToolShims() async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        try fixture.addSDK("iPhoneOS", withManifest: true)
        try fixture.addSDK("iPhoneSimulator", withManifest: true)

        let stubDir = fixture.app.appending(
            path: "Contents/Developer/Platforms/iPhoneSimulator.platform/Library/Application Support/MessagesApplicationExtensionStub"
        )
        try FileManager.default.createDirectory(at: stubDir, withIntermediateDirectories: true)
        let stubPayload = Data([0xCF, 0xFA, 0xED, 0xFE])
        try stubPayload.write(to: stubDir.appending(path: "MessagesApplicationExtensionStub"))

        _ = try await fixture.importDeveloper(mode: .buildSlim)

        let installedStub = fixture.output.appending(
            path: "Developer/Platforms/iPhoneSimulator.platform/Library/Application Support/MessagesApplicationExtensionStub/MessagesApplicationExtensionStub"
        )
        #expect(try Data(contentsOf: installedStub) == stubPayload)

        let manifest = fixture.output.appending(path: "Developer/Platforms/iPhoneSimulator.platform/Info.plist")
        let manifestData = try Data(contentsOf: manifest)
        let plist = try #require(PropertyListSerialization.propertyList(from: manifestData, format: nil) as? [String: Any])
        let defaults = try #require(plist["DefaultProperties"] as? [String: Any])
        #expect(defaults["STRIP_BITCODE_FROM_COPIED_FILES"] as? String == "NO")
        #expect(defaults["SWIFT_STDLIB_TOOL_STRIP_BITCODE"] as? String == "NO")

        let toolchainBitcodeStrip = fixture.output.appending(
            path: "Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/bitcode_strip"
        ).path
        #expect(FileManager.default.isExecutableFile(atPath: toolchainBitcodeStrip))

        let simBin = fixture.output.appending(path: "Developer/Platforms/iPhoneSimulator.platform/Developer/usr/bin")
        for tool in ["actool", "ibtool", "momc", "xcstringstool"] {
            let path = simBin.appending(path: tool).path
            #expect(FileManager.default.isExecutableFile(atPath: path))
        }
    }

    @Test func resourceToolShimsResolveUnderRestrictedSwiftBuildPath() throws {
        let root = FileManager.default.temporaryDirectory
            .appending(path: "SDKBuilderShimTests-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: root) }
        let hostBin = root.appending(path: "host-bin")
        let shimBin = root.appending(path: "shim-bin")
        try FileManager.default.createDirectory(at: hostBin, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: shimBin, withIntermediateDirectories: true)

        let fakeActool = hostBin.appending(path: "actool")
        try "#!/bin/sh\nprintf 'ACTOOL:%s\\n' \"$*\"\n".write(to: fakeActool, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeActool.path)

        let fakeX86Sim = hostBin.appending(path: "x86sim")
        try "#!/bin/sh\nprintf 'HOME=%s DATA=%s X86SIM:%s\\n' \"${HOME:-}\" \"${X86SIM_DATA:-}\" \"$*\"\n".write(to: fakeX86Sim, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeX86Sim.path)

        let fakeHome = root.appending(path: "home").path
        let fakeData = root.appending(path: "x86sim-data").path
        try SDKBuilder.installPlatformResourceToolShims(
            in: shimBin,
            environment: [
                "PATH": "\(shimBin.path):\(hostBin.path):/usr/bin:/bin",
                "HOME": fakeHome,
                "X86SIM_DATA": fakeData,
            ]
        )

        func runShim(_ name: String, args: [String]) throws -> String {
            let proc = Process()
            proc.executableURL = shimBin.appending(path: name)
            proc.arguments = args
            // Simulate Swift Build's restricted task environment with only shimBin + system dirs and unset HOME.
            proc.environment = ["PATH": "\(shimBin.path):/usr/bin:/bin"]
            let pipe = Pipe()
            proc.standardOutput = pipe
            proc.standardError = pipe
            try proc.run()
            proc.waitUntilExit()
            let output = String(data: pipe.fileHandleForReading.readDataToEndOfFile(), encoding: .utf8) ?? ""
            #expect(proc.terminationStatus == 0, "shim \(name) failed: \(output)")
            return output.trimmingCharacters(in: .whitespacesAndNewlines)
        }

        #expect(try runShim("actool", args: ["--version"]) == "ACTOOL:--version")
        #expect(try runShim("momc", args: ["Model.xcdatamodeld", "Model.momd"]) == "HOME=\(fakeHome) DATA=\(fakeData) X86SIM:tool momc Model.xcdatamodeld Model.momd")
        #expect(try runShim("ibtool", args: ["--compile", "Out.nib", "In.xib"]) == "HOME=\(fakeHome) DATA=\(fakeData) X86SIM:tool ibtool --compile Out.nib In.xib")
        #expect(try runShim("xcstringstool", args: ["compile", "Localizable.xcstrings"]) == "HOME=\(fakeHome) DATA=\(fakeData) X86SIM:tool xcstringstool compile Localizable.xcstrings")
    }

    @Test func fullImportDisablesMacOSCodeSigningWithoutAffectingIOS() async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        for platform in ["iPhoneOS", "iPhoneSimulator", "MacOSX"] {
            try fixture.addSDK(platform, withAlias: true, withManifest: true)
        }

        _ = try await fixture.importDeveloper(mode: .buildSlim)

        let macManifestURL = fixture.output.appending(path: "\(fixture.macPlatformPath)/Info.plist")
        let macManifest = try PropertyListSerialization.propertyList(
            from: Data(contentsOf: macManifestURL),
            format: nil
        ) as? [String: Any]
        let macDefaults = macManifest?["DefaultProperties"] as? [String: Any]
        #expect(macDefaults?["CODE_SIGNING_ALLOWED"] as? String == "NO")
        #expect(macDefaults?["CODE_SIGNING_REQUIRED"] as? String == "NO")

        let macSDK = fixture.output.appending(path: fixture.sdkPath("MacOSX"))
        let macPlist = try PropertyListSerialization.propertyList(
            from: Data(contentsOf: macSDK.appending(path: "SDKSettings.plist")),
            format: nil
        ) as? [String: Any]
        let macCustomPlist = macPlist?["CustomProperties"] as? [String: Any]
        #expect(macCustomPlist?["CODE_SIGNING_ALLOWED"] as? String == "NO")
        #expect(macCustomPlist?["CODE_SIGNING_REQUIRED"] as? String == "NO")

        let macJSON = try JSONSerialization.jsonObject(
            with: Data(contentsOf: macSDK.appending(path: "SDKSettings.json"))
        ) as? [String: Any]
        let macCustomJSON = macJSON?["CustomProperties"] as? [String: Any]
        #expect(macCustomJSON?["CODE_SIGNING_ALLOWED"] as? String == "NO")
        #expect(macCustomJSON?["CODE_SIGNING_REQUIRED"] as? String == "NO")

        let iosManifestURL = fixture.output.appending(path: "Developer/Platforms/iPhoneOS.platform/Info.plist")
        let iosManifest = try PropertyListSerialization.propertyList(
            from: Data(contentsOf: iosManifestURL),
            format: nil
        ) as? [String: Any]
        let iosDefaults = iosManifest?["DefaultProperties"] as? [String: Any]
        #expect(iosDefaults?["CODE_SIGNING_ALLOWED"] == nil)
    }

    @Test func normalImportRequiresMacOSSDK() async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        try fixture.addSDK("iPhoneOS", withAlias: true, withManifest: true)
        try fixture.addSDK("iPhoneSimulator", withAlias: true, withManifest: true)

        await #expect(throws: CocoaError.self) {
            try await fixture.importDeveloper(mode: .buildNormal)
        }
    }

    @Test(arguments: ["iPhoneOS", "iPhoneSimulator", "XcodeDefault.xctoolchain"])
    func stagedImportRequiresBothIOSSdksAndToolchain(missing: String) async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        for platform in ["iPhoneOS", "iPhoneSimulator"] {
            try fixture.addSDK(platform)
        }
        let path = missing == "XcodeDefault.xctoolchain"
            ? "Contents/Developer/Toolchains/\(missing)"
            : "Contents/\(fixture.sdkPath(missing))"
        try FileManager.default.removeItem(at: fixture.app.appending(path: path))

        await #expect(throws: Console.Error.self) {
            try await fixture.importDeveloper(mode: .buildSlim)
        }
    }

    @Test(arguments: ["not JSON", #"{"CanonicalName":"iphoneos27.2"}"#])
    func stagedImportRejectsInvalidSimulatorSettings(settings: String) async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        try fixture.addSDK("iPhoneOS")
        try fixture.addSDK("iPhoneSimulator")
        let manifest = fixture.app.appending(path: "Contents/\(fixture.sdkPath("iPhoneSimulator"))/SDKSettings.json")
        try Data(settings.utf8).write(to: manifest)

        await #expect(throws: Console.Error.self) {
            try await fixture.importDeveloper(mode: .buildSlim)
        }
    }

    @Test(arguments: ["iPhoneOS", "iPhoneSimulator"])
    func stagedImportRejectsMalformedSettingsPlist(platform: String) async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        try fixture.addSDK("iPhoneOS")
        try fixture.addSDK("iPhoneSimulator")
        let plist = fixture.app.appending(path: "Contents/\(fixture.sdkPath(platform))/SDKSettings.plist")
        try Data("not a valid plist".utf8).write(to: plist)

        await #expect(throws: Console.Error.self) {
            try await fixture.importDeveloper(mode: .buildSlim)
        }
    }

    enum InvalidPayload: CaseIterable {
        case missing, directory, emptyFile
    }

    @Test(arguments: ["iPhoneOS", "iPhoneSimulator"], InvalidPayload.allCases)
    func stagedImportRejectsInvalidSDKPayload(platform: String, payload: InvalidPayload) async throws {
        let fixture = try Fixture()
        defer { fixture.remove() }
        try fixture.addSDK("iPhoneOS")
        try fixture.addSDK("iPhoneSimulator")
        let libSystem = fixture.app.appending(path: "Contents/\(fixture.sdkPath(platform))/usr/lib/libSystem.tbd")
        try FileManager.default.removeItem(at: libSystem)
        switch payload {
        case .missing:
            break
        case .directory:
            try FileManager.default.createDirectory(at: libSystem, withIntermediateDirectories: false)
        case .emptyFile:
            try Data().write(to: libSystem)
        }

        await #expect(throws: Console.Error.self) {
            try await fixture.importDeveloper(mode: .buildSlim)
        }
    }

    private struct Fixture {
        let root: URL
        var app: URL { root.appending(path: "Xcode.app") }
        var output: URL { root.appending(path: "darwin.xtoolsdk") }
        var macPlatformPath: String { "Developer/Platforms/MacOSX.platform" }

        init() throws {
            root = FileManager.default.temporaryDirectory.appending(path: "SDKBuilderTests-\(UUID().uuidString)")
            let toolchain = "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
            try FileManager.default.createDirectory(
                at: app.appending(path: "\(toolchain)/clang/include"),
                withIntermediateDirectories: true
            )
            try FileManager.default.createDirectory(at: output, withIntermediateDirectories: false)
            for name in ["Info.plist", "version.plist"] {
                try Data().write(to: app.appending(path: "Contents/\(name)"))
            }
        }

        func remove() {
            try? FileManager.default.removeItem(at: root)
        }

        func sdkPath(_ platform: String) -> String {
            "Developer/Platforms/\(platform).platform/Developer/SDKs/\(platform)27.2.sdk"
        }

        func addSDK(_ platform: String, withAlias: Bool = false, withManifest: Bool = false) throws {
            let sdk = app.appending(path: "Contents/\(sdkPath(platform))")
            try FileManager.default.createDirectory(
                at: sdk.appending(path: "System/Library/Frameworks"),
                withIntermediateDirectories: true
            )
            try FileManager.default.createDirectory(
                at: sdk.appending(path: "usr/lib"),
                withIntermediateDirectories: true
            )
            try Data("--- !tapi-tbd\n".utf8).write(to: sdk.appending(path: "usr/lib/libSystem.tbd"))
            let canonical = "\(platform.lowercased())27.2"
            let sdkSettings = #"{"CanonicalName":"\#(canonical)"}"#
            try Data(sdkSettings.utf8).write(to: sdk.appending(path: "SDKSettings.json"))
            let plistData = try PropertyListSerialization.data(
                fromPropertyList: ["CanonicalName": canonical],
                format: .xml,
                options: 0
            )
            try plistData.write(to: sdk.appending(path: "SDKSettings.plist"))

            let sdks = sdk.deletingLastPathComponent()
            if withAlias {
                try FileManager.default.createSymbolicLink(
                    atPath: sdks.appending(path: "\(platform).sdk").path,
                    withDestinationPath: sdk.lastPathComponent
                )
            }
            if withManifest {
                let manifest = sdks.deletingLastPathComponent().deletingLastPathComponent().appending(path: "Info.plist")
                let plist = try PropertyListSerialization.data(fromPropertyList: [String: String](), format: .xml, options: 0)
                try plist.write(to: manifest)
            }
        }

        func importDeveloper(mode: SDKBuilder.Mode) async throws -> SDKDefinition {
            let input = try SDKBuilder.Input(path: app.path)
            let builder = SDKBuilder(input: input, output: output, arch: .x86_64, mode: mode)
            return try await withDependencies {
                $0.out.write = { _, _, _ in }
            } operation: {
                try await builder.installDeveloper(in: output)
            }
        }
    }
}
