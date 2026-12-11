import Foundation
import Testing
import XUtils
@testable import KMPBuildSupport
@testable import PackLib

private func slice(_ id: String, platform: String = "ios", variant: String? = nil, arch: [String]) -> [String: Any] {
    var result: [String: Any] = [
        "LibraryIdentifier": id,
        "LibraryPath": "Kit.framework",
        "SupportedPlatform": platform,
        "SupportedArchitectures": arch,
    ]
    result["SupportedPlatformVariant"] = variant
    return result
}

private func makeThinDylib(cpuType: UInt32 = 0x0100000C, platform: UInt32 = 2) -> Data {
    var data = Data()
    func appendLE(_ value: UInt32) {
        data.append(contentsOf: [
            UInt8(value & 0xFF),
            UInt8((value >> 8) & 0xFF),
            UInt8((value >> 16) & 0xFF),
            UInt8((value >> 24) & 0xFF),
        ])
    }
    // 64-bit little-endian Mach-O header (32 bytes): 1 load command of 24 bytes (LC_BUILD_VERSION)
    appendLE(0xFEEDFACF) // MH_MAGIC_64 (bytes: cf fa ed fe)
    appendLE(cpuType)
    appendLE(0) // cpusubtype
    appendLE(6) // MH_DYLIB
    appendLE(1) // ncmds
    appendLE(24) // sizeofcmds
    appendLE(0) // flags
    appendLE(0) // reserved
    // LC_BUILD_VERSION (24 bytes)
    appendLE(0x32) // cmd = LC_BUILD_VERSION
    appendLE(24) // cmdsize
    appendLE(platform) // 2 = iOS, 7 = iOS Simulator
    appendLE(0x00100000) // minos 16.0
    appendLE(0x00100000) // sdk 16.0
    appendLE(0) // ntools
    return data
}

@Test func selectOnlyTheExactXCFrameworkDestination() throws {
    let directory = try TemporaryDirectory(name: "Kit.xcframework")
    let root = directory.url
    let sim = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let device = try AppleBuildDestination.resolve(triple: "arm64-apple-ios", minimumOS: "16.0")
    let ios = slice("device", arch: ["arm64"])
    let universal = slice("universal", variant: "simulator", arch: ["x86_64", "arm64"])
    let other = [
        slice("intel", variant: "simulator", arch: ["x86_64"]),
        slice("tv", platform: "tvos", variant: "simulator", arch: ["arm64"]),
        slice("catalyst", variant: "maccatalyst", arch: ["arm64"]),
    ]
    func manifest(_ slices: [[String: Any]]) throws {
        let data = try PropertyListSerialization.data(fromPropertyList: ["AvailableLibraries": slices], format: .binary, options: 0)
        try data.write(to: root.appendingPathComponent("Info.plist"))
    }
    func resolve(_ destination: AppleBuildDestination) throws -> String {
        try XCFrameworkSlice.resolve(in: root, name: "Kit", destination: destination).deletingLastPathComponent().lastPathComponent
    }
    for id in ["device", "universal", "tv", "intel", "catalyst"] {
        let framework = root.appendingPathComponent("\(id)/Kit.framework")
        try FileManager.default.createDirectory(at: framework, withIntermediateDirectories: true)
    }
    try manifest(other + [ios])
    #expect(throws: Error.self) { try resolve(sim) }
    #expect(try resolve(device) == "device")
    try manifest([ios, universal])
    #expect(try resolve(sim) == "universal")
    try manifest([universal])
    #expect(throws: Error.self) { try resolve(device) }
    try manifest([universal, universal])
    #expect(throws: Error.self) { try resolve(sim) }
    try manifest([slice("..", variant: "simulator", arch: ["arm64"])])
    #expect(throws: Error.self) { try resolve(sim) }
}

@Test func storyboardValidationRejectsNestedSymlinks() throws {
    let directory = try TemporaryDirectory(name: "Launch.storyboardc")
    let root = directory.url
    try Data([1]).write(to: root.appendingPathComponent("Info.plist"))
    #expect(throws: Error.self) { try ResourceOutput.validateStoryboard(root) }
    let nib = root.appendingPathComponent("Scene.nib")
    try Data([1]).write(to: nib)
    try ResourceOutput.validateStoryboard(root)
    let subdir = root.appendingPathComponent("nested")
    try FileManager.default.createDirectory(at: subdir, withIntermediateDirectories: false)
    try FileManager.default.createSymbolicLink(at: subdir.appendingPathComponent("alias"), withDestinationURL: nib)
    #expect(throws: Error.self) { try ResourceOutput.validateStoryboard(root) }
}

@Test func nativeToolsFeedBundleAssembly() async throws {
    let directory = try TemporaryDirectory(name: "original host")
    let root = directory.url
    let fm = FileManager.default
    func tool(_ name: String, _ body: String) throws -> URL {
        let url = root.appendingPathComponent(name)
        try Data(("#!/bin/sh\nset -eu\n" + body).utf8).write(to: url)
        try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: url.path)
        return url
    }
    let assetTool = try tool("asset tool", """
        if [ "$(uname -s)" = Linux ]; then test "$LD_LIBRARY_PATH" = /option-a-test-host; fi
        test "$1" = --compile
        test "$3" = --output-partial-info-plist
        printf car > "$2/Assets.car"
        printf png > "$2/Primary.png"
        printf '%s' '<plist version="1.0"><dict><key>CFBundleIconName</key><string>Primary</string></dict></plist>' > "$4"
        """)
    let ibTool = try tool("ib tool", """
        if [ "$(uname -s)" = Linux ]; then test "$LD_LIBRARY_PATH" = /option-a-test-host; fi
        test "$X86SIM_IBTOOL_STRICT" = 1
        test "$5" = --compilation-directory
        mkdir "$6/Launch.storyboardc"
        printf nib > "$6/Launch.storyboardc/Scene.nib"
        printf plist > "$6/Launch.storyboardc/Info.plist"
        """)
    for path in ["Assets.xcassets", "Base.lproj"] {
        try fm.createDirectory(at: root.appendingPathComponent(path), withIntermediateDirectories: false)
    }
    try Data().write(to: root.appendingPathComponent("Base.lproj/Launch.storyboard"))
    let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let host = PackSchema.OriginalHost(
        assetCatalogs: ["Assets.xcassets"],
        appIcon: "Primary",
        storyboards: ["Base.lproj/Launch.storyboard"]
    )
    let compiler = NativeResourceCompiler(destination: destination, module: "Demo", environment: [
        "XTOOL_HOST_LD_LIBRARY_PATH": "/option-a-test-host",
        "XTOOL_ACTOOL": assetTool.path, "XTOOL_IBTOOL": ibTool.path,
    ])
    let result = try await compiler.compile(host, workingDir: root, temporaryDir: root)
    let (app, receipt) = try BundleAssembler().assemble(.init(
        product: "Demo", bundleID: "example.Demo", destination: destination,
        executableURL: ibTool, resources: result.copies, assetInfoData: result.partialInfoData, outputParentDir: root
    ))
    #expect(receipt.stagedResourceCount == 3)
    for path in ["Assets.car", "Primary.png", "Base.lproj/Launch.storyboardc/Scene.nib"] {
        #expect(fm.fileExists(atPath: app.appendingPathComponent(path).path))
    }
    let data = try Data(contentsOf: app.appendingPathComponent("Info.plist"))
    let info = try #require(PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any])
    #expect(info["CFBundleIconName"] as? String == "Primary")
    let symlinkPlist = root.appendingPathComponent("partial-link.plist")
    try fm.createSymbolicLink(at: symlinkPlist, withDestinationURL: app.appendingPathComponent("Info.plist"))
    #expect(throws: Error.self) { try ResourceOutput.readRegularFile(symlinkPlist) }
}

@Test func emptyAssetCatalogWithoutAssetsCarSucceeds() async throws {
    let directory = try TemporaryDirectory(name: "empty assets")
    let root = directory.url
    let fm = FileManager.default
    let assetTool = root.appendingPathComponent("empty-actool")
    try Data("""
        #!/bin/sh
        set -eu
        test "$1" = --compile
        test "$3" = --output-partial-info-plist
        printf '%s' '<plist version="1.0"><dict></dict></plist>' > "$4"
        """.utf8).write(to: assetTool)
    try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: assetTool.path)
    try fm.createDirectory(at: root.appendingPathComponent("Assets.xcassets"), withIntermediateDirectories: false)
    let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let host = PackSchema.OriginalHost(assetCatalogs: ["Assets.xcassets"])
    let compiler = NativeResourceCompiler(destination: destination, module: "Demo", environment: [
        "XTOOL_ACTOOL": assetTool.path,
    ])
    let result = try await compiler.compile(host, workingDir: root, temporaryDir: root)
    #expect(result.copies.isEmpty)
    #expect(result.partialInfoData != nil)
}

@Test func unknownManifestKeysFailFastWithKeyPath() throws {
    let badHostYAML = """
    version: 2
    bundleID: com.example.strict
    product: StrictApp
    host:
      sources:
        - App/Main.swift
      scriptPhases:
        - name: build-marker
          script: "echo hi"
    """
    do {
        _ = try PackSchema(yamlData: Data(badHostYAML.utf8))
        Issue.record("Expected unknown key host.scriptPhases to be rejected")
    } catch {
        #expect(String(describing: error).contains("host.scriptPhases"))
    }

    let badTopYAML = """
    version: 1
    orgID: com.example
    unsupportedTopKey: true
    """
    do {
        _ = try PackSchema(yamlData: Data(badTopYAML.utf8))
        Issue.record("Expected unknown top-level key to be rejected")
    } catch {
        #expect(String(describing: error).contains("unsupportedTopKey"))
    }
}

@Test(arguments: [DetectedFrameworkLinkage.static, .dynamic])
func selectedFrameworkUsesDetectedLinkage(_ linkage: DetectedFrameworkLinkage) async throws {
    let directory = try TemporaryDirectory(name: "vendor")
    let root = directory.url
    let xcframework = root.appendingPathComponent("Kit.xcframework")
    let framework = xcframework.appendingPathComponent("device/Kit.framework")
    let headers = framework.appendingPathComponent("Headers")
    try FileManager.default.createDirectory(at: headers, withIntermediateDirectories: true)
    try Data("// Kit".utf8).write(to: headers.appendingPathComponent("Kit.h"))
    let binary = framework.appendingPathComponent("Kit")
    let dylib = makeThinDylib(cpuType: 0x0100000C, platform: 2)
    try (linkage == .dynamic ? dylib : Data("!<arch>\n".utf8)).write(to: binary)
    let manifest = ["AvailableLibraries": [slice("device", arch: ["arm64"])]]
    let data = try PropertyListSerialization.data(fromPropertyList: manifest, format: .xml, options: 0)
    try data.write(to: xcframework.appendingPathComponent("Info.plist"))
    let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios", minimumOS: "16.0")
    let staged = try await GradleFrameworkProducer().produce(
        config: .init(producer: .prebuilt, name: "Kit", xcframeworkPath: "Kit.xcframework"),
        bundleID: "example.Demo.Kit",
        destination: destination,
        configuration: .debug,
        workingDirectory: root
    )
    #expect(staged.linkage == linkage)
    let (app, receipt) = try BundleAssembler().assemble(.init(
        product: "Demo", bundleID: "example.Demo", destination: destination,
        executableURL: binary, frameworks: [staged], outputParentDir: root
    ))
    let embedded = linkage == .dynamic
    #expect(receipt.frameworks.first?.embedded == embedded)
    #expect(FileManager.default.fileExists(atPath: app.appendingPathComponent("Frameworks/Kit.framework/Kit").path) == embedded)
}

private func makeLegacyThinDylib(cpuType: UInt32) -> Data {
    var data = Data()
    func appendLE(_ value: UInt32) {
        data.append(contentsOf: [
            UInt8(value & 0xFF),
            UInt8((value >> 8) & 0xFF),
            UInt8((value >> 16) & 0xFF),
            UInt8((value >> 24) & 0xFF),
        ])
    }
    appendLE(0xFEEDFACF) // MH_MAGIC_64
    appendLE(cpuType)
    appendLE(0)
    appendLE(6) // MH_DYLIB
    appendLE(1) // ncmds
    appendLE(16) // sizeofcmds
    appendLE(0)
    appendLE(0)
    // LC_VERSION_MIN_IPHONEOS (16 bytes)
    appendLE(0x25)
    appendLE(16)
    appendLE(0x000E0000) // version 14.0
    appendLE(0x000E0000) // sdk 14.0
    return data
}

@Test func rejectsMislabeledThinXCFrameworkSlice() async throws {
    let directory = try TemporaryDirectory(name: "mislabeled")
    let root = directory.url
    let xcframework = root.appendingPathComponent("Kit.xcframework")
    let framework = xcframework.appendingPathComponent("device/Kit.framework")
    let headers = framework.appendingPathComponent("Headers")
    try FileManager.default.createDirectory(at: headers, withIntermediateDirectories: true)
    try Data("// Kit".utf8).write(to: headers.appendingPathComponent("Kit.h"))
    let binary = framework.appendingPathComponent("Kit")
    let manifest = ["AvailableLibraries": [slice("device", arch: ["arm64"])]]
    try PropertyListSerialization.data(fromPropertyList: manifest, format: .xml, options: 0)
        .write(to: xcframework.appendingPathComponent("Info.plist"))
    let deviceDest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios", minimumOS: "16.0")
    // Wrong CPU architecture (x86_64 binary inside arm64 slice)
    try makeThinDylib(cpuType: 0x01000007, platform: 2).write(to: binary)
    await #expect(throws: Error.self) {
        _ = try await GradleFrameworkProducer().produce(
            config: .init(producer: .prebuilt, name: "Kit", xcframeworkPath: "Kit.xcframework"),
            bundleID: "example.Demo.Kit",
            destination: deviceDest,
            configuration: .debug,
            workingDirectory: root
        )
    }
    // Wrong platform (iOS Simulator LC_BUILD_VERSION=7 inside iPhoneOS device slice)
    try makeThinDylib(cpuType: 0x0100000C, platform: 7).write(to: binary)
    await #expect(throws: Error.self) {
        _ = try await GradleFrameworkProducer().produce(
            config: .init(producer: .prebuilt, name: "Kit", xcframeworkPath: "Kit.xcframework"),
            bundleID: "example.Demo.Kit",
            destination: deviceDest,
            configuration: .debug,
            workingDirectory: root
        )
    }
    // Legacy x86_64 simulator dylib with LC_VERSION_MIN_IPHONEOS must be accepted for x86_64 simulator.
    let simFramework = xcframework.appendingPathComponent("sim-x64/Kit.framework")
    try FileManager.default.createDirectory(at: simFramework.appendingPathComponent("Headers"), withIntermediateDirectories: true)
    try Data("// Kit".utf8).write(to: simFramework.appendingPathComponent("Headers/Kit.h"))
    try makeLegacyThinDylib(cpuType: 0x01000007).write(to: simFramework.appendingPathComponent("Kit"))
    let simManifest = ["AvailableLibraries": [slice("sim-x64", variant: "simulator", arch: ["x86_64"])]]
    try PropertyListSerialization.data(fromPropertyList: simManifest, format: .xml, options: 0)
        .write(to: xcframework.appendingPathComponent("Info.plist"))
    let simX64Dest = try AppleBuildDestination.resolve(triple: "x86_64-apple-ios-simulator", minimumOS: "16.0")
    let stagedLegacy = try await GradleFrameworkProducer().produce(
        config: .init(producer: .prebuilt, name: "Kit", xcframeworkPath: "Kit.xcframework"),
        bundleID: "example.Demo.Kit",
        destination: simX64Dest,
        configuration: .debug,
        workingDirectory: root
    )
    #expect(stagedLegacy.linkage == .dynamic)
}

@Test func stringsCompilerCompilesLocalizedStringsToBinaryPlist() async throws {
    let fm = FileManager.default
    let work = try TemporaryDirectory(name: "xtool-strings")
    let temp = try TemporaryDirectory(name: "xtool-strings-out")
    let lproj = work.url.appendingPathComponent("en.lproj", isDirectory: true)
    try fm.createDirectory(at: lproj, withIntermediateDirectories: true)
    let source = lproj.appendingPathComponent("InfoPlist.strings")
    let contents = """
    /* Localized display name */
    "CFBundleDisplayName" = "Parlor";
    // Escaped prompt
    "NSLocalNetworkUsageDescription" = "Play \\"nearby\\"\\nwith friends";
    """
    try Data(contents.utf8).write(to: source)

    let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let host = PackSchema.OriginalHost(
        sources: ["App.swift"],
        stringsFiles: ["en.lproj/InfoPlist.strings"],
        stringsOverrides: ["CFBundleDisplayName": "Parlor Debug"]
    )
    let compiled = try await NativeResourceCompiler(destination: destination, module: "Parlor")
        .compile(host, workingDir: work.url, temporaryDir: temp.url)
    #expect(compiled.copies.count == 1)
    let copy = try #require(compiled.copies.first)
    #expect(copy.relativeDestination == "en.lproj/InfoPlist.strings")
    let data = try Data(contentsOf: copy.source)
    #expect(data.starts(with: Data("bplist00".utf8)))
    var format: PropertyListSerialization.PropertyListFormat = .xml
    let parsed = try #require(
        PropertyListSerialization.propertyList(from: data, format: &format) as? [String: String]
    )
    #expect(format == .binary)
    #expect(parsed["CFBundleDisplayName"] == "Parlor Debug")
    #expect(parsed["NSLocalNetworkUsageDescription"] == "Play \"nearby\"\nwith friends")

    // Malformed entry without semicolon must fail closed.
    #expect(throws: Error.self) {
        _ = try StringsCompiler.parse(Data("\"Key\" = \"MissingSemicolon\"".utf8))
    }
}
