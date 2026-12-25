import Crypto
import Foundation
import Testing
import X509
import XKit
import Yams
@testable import KMPBuildSupport
@testable import PackLib
@testable import XToolSupport

@Test func appleBuildDestinationDistinguishesSimulatorAndDeviceArm64() throws {
    let sim = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    #expect(sim.isSimulator)
    #expect(sim.architecture == "arm64")
    #expect(sim.platform == .iosSimulator)
    #expect(sim.clangTriple == "arm64-apple-ios16.0-simulator")
    #expect(sim.konanTarget == "ios_simulator_arm64")
    #expect(sim.gradleTarget == "iosSimulatorArm64")
    #expect(sim.sdkKey == "arm64-apple-ios-simulator")

    let device = try AppleBuildDestination.resolve(triple: "arm64-apple-ios", minimumOS: "16.0")
    #expect(!device.isSimulator)
    #expect(device.architecture == "arm64")
    #expect(device.platform == .iosDevice)
    #expect(device.clangTriple == "arm64-apple-ios16.0")
    #expect(device.konanTarget == "ios_arm64")
    #expect(device.gradleTarget == "iosArm64")
    #expect(device.sdkKey == "arm64-apple-ios")
}

@Test func packSchemaV1RemainsBackwardCompatibleAndRejectsV2Fields() throws {
    let v1YAML = """
    version: 1
    bundleID: org.ioslinuxqualification.legacy
    product: LegacyApp
    """
    let base = try YAMLDecoder().decode(PackSchemaBase.self, from: Data(v1YAML.utf8))
    let schema = try PackSchema(validating: base)
    #expect(schema.version == .v1)
    #expect(schema.idSpecifier.formBundleID(product: "LegacyApp") == "org.ioslinuxqualification.legacy")

    let invalidV1YAML = """
    version: 1
    bundleID: org.ioslinuxqualification.legacy
    host:
      sources: [App.swift]
    """
    let badBase = try YAMLDecoder().decode(PackSchemaBase.self, from: Data(invalidV1YAML.utf8))
    #expect(throws: Error.self) {
        _ = try PackSchema(validating: badBase)
    }
}

@Test func packSchemaV2ValidatesOriginalHostAndFrameworks() throws {
    let v2YAML = """
    version: 2
    product: Veyra
    bundleID: dev.veyra.app
    host:
      moduleName: VeyraHost
      deploymentTarget: "16.0"
      sources:
        - iosApp/iosApp/VeyraApp.swift
        - iosApp/iosApp/AppDelegate.swift
        - iosApp/iosApp/ContentView.swift
      infoPath: iosApp/iosApp/Info.plist
    frameworks:
      - producer: gradle
        root: .
        module: ":composeApp"
        name: Veyra
        bundleID: dev.veyra.app.shared
        linkage: static
    """
    let base = try YAMLDecoder().decode(PackSchemaBase.self, from: Data(v2YAML.utf8))
    let schema = try PackSchema(validating: base)
    #expect(schema.version == .v2)
    #expect(schema.product == "Veyra")
    #expect(schema.host?.sources?.count == 3)
    #expect(schema.frameworks?.first?.name == "Veyra")
    #expect(schema.frameworks?.first?.bundleID == "dev.veyra.app.shared")

    // Escaping resource destination must fail validation.
    let badResYAML = """
    version: 2
    product: BadApp
    bundleID: dev.bad.app
    host:
      sources: [App.swift]
    resourceMappings:
      - source: foo.txt
        destination: ../outside.txt
    """
    let badResBase = try YAMLDecoder().decode(PackSchemaBase.self, from: Data(badResYAML.utf8))
    #expect(throws: Error.self) {
        _ = try PackSchema(validating: badResBase)
    }
}

@Test func bundleIdentityAllocatorGeneratesUniqueNestedIDsAndRejectsCollisions() throws {
    let allocator = try BundleIdentityAllocator(appBundleID: "me.parlor.ios.debug")
    let allocated = try allocator.allocateFrameworkIDs([
        .init(name: "ComposeApp"),
        .init(name: "SharedKit", explicitBundleID: "me.parlor.ios.debug.custom"),
    ])
    #expect(allocated["ComposeApp"] == "me.parlor.ios.debug.ComposeApp")
    #expect(allocated["SharedKit"] == "me.parlor.ios.debug.custom")

    // Exact or case-folded collision with app bundle ID must be rejected.
    #expect(throws: Error.self) {
        _ = try allocator.allocateFrameworkIDs([
            .init(name: "ComposeApp", explicitBundleID: "ME.PARLOR.IOS.DEBUG"),
        ])
    }
}

@Test func linuxDebugSteppingDefaultRespectsGradleOverrides() throws {
    let root = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString, directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: root) }
    try Data().write(to: root.appending(path: "settings.gradle"))
    let key = "kotlin.native.binary.enableDebugTransparentStepping"
    func flags(_ args: [String] = [], _ env: [String: String] = [:]) -> [String] {
        let environment = ["GRADLE_USER_HOME": root.path].merging(env) { _, new in new }
        return GradleFrameworkProducer.debugSteppingDefault(arguments: args, projectRoot: root, environment: environment)
    }
    #expect(flags(["-P" + key + "Extra=true"]) == ["-P" + key + "=false"])
    let prop = key + "=true"
    let systemProp = "org.gradle.project." + prop
    for args in [
        ["-P" + prop], ["-P=" + prop], ["-P", prop], ["--project-prop", prop], ["--project-prop=" + prop],
        ["-D" + systemProp], ["-D=" + systemProp], ["-D", systemProp],
        ["--system-prop", systemProp], ["--system-prop=" + systemProp],
    ] {
        #expect(flags(args).isEmpty)
    }
    #expect(flags([], ["ORG_GRADLE_PROJECT_" + key: "true"]).isEmpty)
    #expect(GradleFrameworkProducer.frameworkPropertyDefaults(configuration: .release, arguments: [], projectRoot: root).isEmpty)
    #if os(macOS)
    #expect(GradleFrameworkProducer.frameworkPropertyDefaults(configuration: .debug, arguments: [], projectRoot: root).isEmpty)
    #endif
    #if os(Linux)
    // #41: Swift Export turns Kotlin's SwiftPM import (xcodebuild) off unless the build says otherwise
    let spm = "-Pkotlin.disableSwiftPMImport=true"
    #expect(GradleFrameworkProducer.frameworkPropertyDefaults(
        configuration: .release, arguments: [], projectRoot: root, swiftExport: true) == [spm])
    #expect(GradleFrameworkProducer.frameworkPropertyDefaults(
        configuration: .release, arguments: ["-Pkotlin.disableSwiftPMImport=false"], projectRoot: root, swiftExport: true).isEmpty)
    #expect(!GradleFrameworkProducer.frameworkPropertyDefaults(
        configuration: .release, arguments: [], projectRoot: root).contains(spm))
    #endif
    let home = root.appending(path: "custom-home", directoryHint: .isDirectory)
    try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
    try Data(prop.utf8).write(to: home.appending(path: "gradle.properties"))
    #expect(flags(["-g=" + home.path]).isEmpty)

    let props = root.appending(path: "gradle.properties")
    try Data(("# " + key + "=true\n").utf8).write(to: props)
    #expect(flags() == ["-P" + key + "=false"])
    try Data((key + " : true\n").utf8).write(to: props)
    #expect(flags().isEmpty)
}

@Test func gradleFrameworkProducerResolvesDefaultTasksAndOutputs() throws {
    let sim = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let dev = try AppleBuildDestination.resolve(triple: "arm64-apple-ios", minimumOS: "16.0")

    #expect(
        GradleFrameworkProducer.defaultLinkTask(module: ":composeApp", destination: sim, configuration: .debug)
            == ":composeApp:linkDebugFrameworkIosSimulatorArm64"
    )
    #expect(
        GradleFrameworkProducer.defaultLinkTask(module: ":composeApp", destination: dev, configuration: .release)
            == ":composeApp:linkReleaseFrameworkIosArm64"
    )

    let root = URL(fileURLWithPath: "/tmp/example-kmp", isDirectory: true)
    let out = GradleFrameworkProducer.defaultFrameworkOutputURL(
        projectRoot: root,
        module: ":composeApp",
        name: "ComposeApp",
        destination: sim,
        configuration: .debug
    )
    #expect(out.path == "/tmp/example-kmp/composeApp/build/bin/iosSimulatorArm64/debugFramework/ComposeApp.framework")
}

@Test func bundleAssemblerStagesDynamicFrameworkWithUniqueIDAndExpandsHostPlist() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-assembler-test-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    // Construct valid 32-byte 64-bit little-endian Mach-O MH_DYLIB header (magic=0xFEEDFACF, filetype=6).
    var machOHeader = Data(count: 32)
    machOHeader[0] = 0xCF; machOHeader[1] = 0xFA; machOHeader[2] = 0xED; machOHeader[3] = 0xFE
    machOHeader[4] = 0x0C; machOHeader[7] = 0x01 // CPU_TYPE_ARM64
    machOHeader[12] = 0x06 // MH_DYLIB
    let exeURL = tmp.appendingPathComponent("Parlor")
    try machOHeader.write(to: exeURL)

    let fwURL = tmp.appendingPathComponent("ComposeApp.framework", isDirectory: true)
    try fm.createDirectory(at: fwURL.appendingPathComponent("Headers", isDirectory: true), withIntermediateDirectories: true)
    try machOHeader.write(to: fwURL.appendingPathComponent("ComposeApp"))
    try Data("// header\n".utf8).write(to: fwURL.appendingPathComponent("Headers/ComposeApp.h"))

    let detected = try BundleAssembler.detectFrameworkLinkage(at: fwURL, name: "ComposeApp")
    #expect(detected == .dynamic)

    let resSrc = tmp.appendingPathComponent("compose-res", isDirectory: true)
    try fm.createDirectory(at: resSrc, withIntermediateDirectories: true)
    try Data("font-bytes".utf8).write(to: resSrc.appendingPathComponent("font.ttf"))

    let hostPlistURL = tmp.appendingPathComponent("HostInfo.plist")
    let hostPlist = """
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0"><dict>
      <key>CFBundleName</key><string>$(PRODUCT_NAME)</string>
      <key>NSLocalNetworkUsageDescription</key><string>Discover peers</string>
    </dict></plist>
    """
    try Data(hostPlist.utf8).write(to: hostPlistURL)

    let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let stagedFW = StagedFramework(
        name: "ComposeApp",
        frameworkURL: fwURL,
        bundleID: "me.parlor.ios.debug.ComposeApp",
        linkage: .dynamic,
        composeResourcesURL: resSrc
    )

    let assembler = BundleAssembler()
    let (appURL, receipt) = try assembler.assemble(.init(
        product: "Parlor",
        executableName: "Parlor",
        bundleID: "me.parlor.ios.debug",
        destination: destination,
        executableURL: exeURL,
        hostInfoPlistURL: hostPlistURL,
        hostSourcePaths: ["iosApp/iOSApp.swift"],
        frameworks: [stagedFW],
        resources: [.init(source: resSrc, relativeDestination: "compose-resources")],
        outputParentDir: tmp.appendingPathComponent("out", isDirectory: true)
    ))

    var detailed = receipt
    try detailed.recordUUIDs(in: appURL, executable: appURL.appendingPathComponent("Parlor"))
    #expect(detailed.hostMachOUUIDs?.first?.cpuType == 0x0100000c)
    #expect(detailed.frameworks.first?.machOUUIDs == detailed.hostMachOUUIDs)
    let encoded = try JSONEncoder().encode(detailed)
    let decoded = try JSONDecoder().decode(BuildReceipt.self, from: encoded)
    #expect(decoded == detailed)
    #expect(receipt.bundleID == "me.parlor.ios.debug")
    #expect(receipt.frameworks.count == 1)
    #expect(receipt.frameworks.first?.embedded == true)
    #expect(receipt.stagedResourceCount == 1)

    let appPlistData = try Data(contentsOf: appURL.appendingPathComponent("Info.plist"))
    let appPlist = try #require(
        PropertyListSerialization.propertyList(from: appPlistData, format: nil) as? [String: Any]
    )
    #expect(appPlist["CFBundleIdentifier"] as? String == "me.parlor.ios.debug")
    #expect(appPlist["CFBundleName"] as? String == "Parlor")
    #expect(appPlist["NSLocalNetworkUsageDescription"] as? String == "Discover peers")
    #expect(appPlist["CFBundleSupportedPlatforms"] as? [String] == ["iPhoneSimulator"])

    let fwPlistURL = appURL.appendingPathComponent("Frameworks/ComposeApp.framework/Info.plist")
    let fwPlistData = try Data(contentsOf: fwPlistURL)
    let fwPlist = try #require(
        PropertyListSerialization.propertyList(from: fwPlistData, format: nil) as? [String: Any]
    )
    #expect(fwPlist["CFBundleIdentifier"] as? String == "me.parlor.ios.debug.ComposeApp")
    #expect(fwPlist["CFBundlePackageType"] as? String == "FMWK")
    #expect(fm.fileExists(atPath: appURL.appendingPathComponent("compose-resources/font.ttf").path))
}

@Test func bundleAssemblerDetectsStaticArchiveFramework() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-static-test-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    let fwURL = tmp.appendingPathComponent("Veyra.framework", isDirectory: true)
    try fm.createDirectory(at: fwURL, withIntermediateDirectories: true)
    try Data("!<arch>\nfake-static-archive".utf8).write(to: fwURL.appendingPathComponent("Veyra"))

    let detected = try BundleAssembler.detectFrameworkLinkage(at: fwURL, name: "Veyra")
    #expect(detected == .static)
}

@Test func bundleAssemblerDetectsUniversalFatStaticArchiveFramework() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-fat-static-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    let fwURL = tmp.appendingPathComponent("UniversalStatic.framework", isDirectory: true)
    try fm.createDirectory(at: fwURL, withIntermediateDirectories: true)
    // FAT_MAGIC (0xCAFEBABE), 1 slice (arm64 = 0x0100000C) at offset 64, size 16 containing "!<arch>\n".
    var fat = Data(count: 80)
    fat[0] = 0xCA; fat[1] = 0xFE; fat[2] = 0xBA; fat[3] = 0xBE
    fat[7] = 0x01 // nfat_arch = 1
    fat[8] = 0x01; fat[11] = 0x0C // CPU_TYPE_ARM64
    fat[19] = 64 // offset = 64
    fat[23] = 16 // size = 16
    fat.replaceSubrange(64..<72, with: Data("!<arch>\n".utf8))
    try fat.write(to: fwURL.appendingPathComponent("UniversalStatic"))

    let detected = try BundleAssembler.detectFrameworkLinkage(at: fwURL, name: "UniversalStatic", architecture: "arm64")
    #expect(detected == .static)

    // Requesting an absent x86_64 slice must fail rather than falling back to arm64.
    #expect(throws: Error.self) {
        _ = try BundleAssembler.detectFrameworkLinkage(at: fwURL, name: "UniversalStatic", architecture: "x86_64")
    }

    // A truncated FAT table claiming 3 slices in an 80-byte file must throw cleanly, never crash.
    var truncated = Data(count: 40)
    truncated[0] = 0xCA; truncated[1] = 0xFE; truncated[2] = 0xBA; truncated[3] = 0xBE
    truncated[7] = 0x03 // claims 3 * 20 = 60 bytes of table > 32 bytes remaining
    try truncated.write(to: fwURL.appendingPathComponent("Truncated"))
    #expect(throws: Error.self) {
        _ = try BundleAssembler.detectFrameworkLinkage(at: fwURL, name: "Truncated", architecture: "arm64")
    }
}

@Test func processedResourcesStayInsideTheirSourceRoots() throws {
    let fm = FileManager.default
    let sandbox = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    defer { try? fm.removeItem(at: sandbox) }
    let work = sandbox.appendingPathComponent("work")
    let resources = work.appendingPathComponent("generated")
    let nested = resources.appendingPathComponent("nested")
    let outside = sandbox.appendingPathComponent("work-other")
    for dir in [nested, outside] {
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
    }
    func entries(_ path: String) throws -> [URL] {
        try BundleAssembler.processedResourceEntries(path, workingDir: work)
    }
    #expect(try entries("generated").map(\.lastPathComponent) == ["nested"])
    for invalid in [resources.path, "../work-other", ".", ""] {
        #expect(throws: Error.self) { try entries(invalid) }
    }
    try fm.createSymbolicLink(at: work.appendingPathComponent("alias"), withDestinationURL: outside)
    #expect(throws: Error.self) { try entries("alias") }
    try fm.createSymbolicLink(at: nested.appendingPathComponent("alias"), withDestinationURL: outside)
    #expect(throws: Error.self) { try entries("generated") }
}

@Test func gradleFrameworkProducerExpandsDestinationAndConfigurationTemplates() throws {
    let sim = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let dev = try AppleBuildDestination.resolve(triple: "arm64-apple-ios", minimumOS: "16.0")

    let taskTemplate = ":composeApp:{gradleTarget}AggregateResources"
    let pathTemplate = "composeApp/build/kotlin-multiplatform-resources/aggregated-resources/{gradleTarget}"
    let customTemplate = ":shared:link{Configuration}Framework{GradleTarget}:{konanTarget}:{configuration}"

    #expect(
        GradleFrameworkProducer.expandTemplate(taskTemplate, destination: sim, configuration: .debug)
            == ":composeApp:iosSimulatorArm64AggregateResources"
    )
    #expect(
        GradleFrameworkProducer.expandTemplate(taskTemplate, destination: dev, configuration: .release)
            == ":composeApp:iosArm64AggregateResources"
    )
    #expect(
        GradleFrameworkProducer.expandTemplate(pathTemplate, destination: dev, configuration: .release)
            == "composeApp/build/kotlin-multiplatform-resources/aggregated-resources/iosArm64"
    )
    #expect(
        GradleFrameworkProducer.expandTemplate(customTemplate, destination: dev, configuration: .release)
            == ":shared:linkReleaseFrameworkIosArm64:ios_arm64:release"
    )
    #expect(
        GradleFrameworkProducer.expandTemplate("literal/path/unchanged", destination: dev, configuration: .release)
            == "literal/path/unchanged"
    )
}

@Test func originalHostEffectiveSwiftDefinesScopeByConfiguration() throws {
    let yaml = """
    version: 2
    product: DualConfigApp
    bundleID: org.ioslinuxqualification.dual
    host:
      sources: [App.swift]
      swiftDefines: [SHARED_FLAG]
      debugSwiftDefines: [DEBUG, SHARED_FLAG]
      releaseSwiftDefines: [RELEASE_BUILD]
    """
    let base = try YAMLDecoder().decode(PackSchemaBase.self, from: Data(yaml.utf8))
    let schema = try PackSchema(validating: base)
    let host = try #require(schema.host)
    #expect(host.effectiveSwiftDefines(for: .debug) == ["SHARED_FLAG", "DEBUG"])
    #expect(host.effectiveSwiftDefines(for: .release) == ["SHARED_FLAG", "RELEASE_BUILD"])
}

@Test func bundleAssemblerMergesComposeResourceDirectoriesAndRejectsFileCollisions() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-merge-res-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    var machOHeader = Data(count: 32)
    machOHeader[0] = 0xCF; machOHeader[1] = 0xFA; machOHeader[2] = 0xED; machOHeader[3] = 0xFE
    machOHeader[4] = 0x0C; machOHeader[7] = 0x01
    machOHeader[12] = 0x02
    let exeURL = tmp.appendingPathComponent("MultiFW")
    try machOHeader.write(to: exeURL)

    let resA = tmp.appendingPathComponent("resA/composeResources/modA", isDirectory: true)
    let resB = tmp.appendingPathComponent("resB/composeResources/modB", isDirectory: true)
    try fm.createDirectory(at: resA, withIntermediateDirectories: true)
    try fm.createDirectory(at: resB, withIntermediateDirectories: true)
    try Data("a".utf8).write(to: resA.appendingPathComponent("strings.xml"))
    try Data("b".utf8).write(to: resB.appendingPathComponent("icons.bin"))

    let destination = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let assembler = BundleAssembler()
    let (appURL, receipt) = try assembler.assemble(.init(
        product: "MultiFW",
        executableName: "MultiFW",
        bundleID: "org.ioslinuxqualification.multifw",
        destination: destination,
        executableURL: exeURL,
        hostSourcePaths: ["App.swift"],
        frameworks: [],
        resources: [
            .init(
                source: tmp.appendingPathComponent("resA", isDirectory: true),
                relativeDestination: "compose-resources",
                mergeDirectory: true
            ),
            .init(
                source: tmp.appendingPathComponent("resB", isDirectory: true),
                relativeDestination: "compose-resources",
                mergeDirectory: true
            ),
        ],
        outputParentDir: tmp.appendingPathComponent("out", isDirectory: true)
    ))
    #expect(receipt.stagedResourceCount == 2)
    #expect(fm.fileExists(atPath: appURL.appendingPathComponent("compose-resources/composeResources/modA/strings.xml").path))
    #expect(fm.fileExists(atPath: appURL.appendingPathComponent("compose-resources/composeResources/modB/icons.bin").path))

    // Duplicate file across two merged directories must still fail closed.
    let dupDir = tmp.appendingPathComponent("resC/composeResources/modA", isDirectory: true)
    try fm.createDirectory(at: dupDir, withIntermediateDirectories: true)
    try Data("dup".utf8).write(to: dupDir.appendingPathComponent("strings.xml"))
    #expect(throws: Error.self) {
        _ = try assembler.assemble(.init(
            product: "MultiFW",
            executableName: "MultiFW",
            bundleID: "org.ioslinuxqualification.multifw",
            destination: destination,
            executableURL: exeURL,
            hostSourcePaths: ["App.swift"],
            frameworks: [],
            resources: [
                .init(
                    source: tmp.appendingPathComponent("resA", isDirectory: true),
                    relativeDestination: "compose-resources",
                    mergeDirectory: true
                ),
                .init(
                    source: tmp.appendingPathComponent("resC", isDirectory: true),
                    relativeDestination: "compose-resources",
                    mergeDirectory: true
                ),
            ],
            outputParentDir: tmp.appendingPathComponent("out-dup", isDirectory: true)
        ))
    }
}

@Test func originalHostEmitDSYMHonorsExplicitFlagInDebugAndRelease() {
    #expect(OriginalHostBuildOperation.shouldEmitDSYM(emitDSYM: true, configuration: .debug))
    #expect(OriginalHostBuildOperation.shouldEmitDSYM(emitDSYM: true, configuration: .release))
    #expect(!OriginalHostBuildOperation.shouldEmitDSYM(emitDSYM: false, configuration: .release))
    #expect(!OriginalHostBuildOperation.shouldEmitDSYM(emitDSYM: nil, configuration: .release))
}

@Test func offlineSigningValidatesOptionsAndParsesPEMCertificate() throws {
    #expect(
        try OfflineSigningOptions.resolve(
            sign: false,
            certPath: nil,
            keyPath: nil,
            provisioningProfilePath: nil,
            entitlementsPath: nil
        ) == nil
    )
    #expect(throws: Error.self) {
        _ = try OfflineSigningOptions.resolve(
            sign: true,
            certPath: "cert.pem",
            keyPath: "key.pem",
            provisioningProfilePath: nil,
            entitlementsPath: nil
        )
    }
    #expect(throws: Error.self) {
        _ = try OfflineSigningOptions.resolve(
            sign: false,
            certPath: "cert.pem",
            keyPath: nil,
            provisioningProfilePath: nil,
            entitlementsPath: nil
        )
    }
    let resolved = try #require(
        try OfflineSigningOptions.resolve(
            sign: false,
            certPath: "cert.pem",
            keyPath: "key.pem",
            provisioningProfilePath: "app.mobileprovision",
            entitlementsPath: nil
        )
    )
    #expect(resolved.certPath == "cert.pem")
    #expect(resolved.keyPath == "key.pem")
    #expect(resolved.provisioningProfilePath == "app.mobileprovision")

    let key = P256.Signing.PrivateKey()
    let name = try DistinguishedName { CommonName("xtool offline signing test") }
    let now = Date()
    let rawCert = try X509.Certificate(
        version: .v3,
        serialNumber: .init(bytes: [0x01, 0x02, 0x03]),
        publicKey: .init(key.publicKey),
        notValidBefore: now,
        notValidAfter: now + 3600,
        issuer: name,
        subject: name,
        signatureAlgorithm: .ecdsaWithSHA256,
        extensions: .init(),
        issuerPrivateKey: .init(key)
    )
    let der = try XKit.Certificate(raw: rawCert).data()
    let pem = "-----BEGIN CERTIFICATE-----\n\(der.base64EncodedString())\n-----END CERTIFICATE-----\n"
    let parsedFromPEM = try XKit.Certificate(pemOrDER: Data(pem.utf8))
    let parsedFromDER = try XKit.Certificate(pemOrDER: der)
    #expect(try parsedFromPEM.data() == der)
    #expect(try parsedFromDER.data() == der)
}

@Test func originalHostSupportsObjCOnlySchemaAndClangLinkPlan() throws {
    let yaml = """
    version: 2
    product: LegacyObjCApp
    bundleID: org.ioslinuxqualification.objc
    host:
      sources: [main.m, AppDelegate.m]
      linkedFrameworks: [UIKit, Foundation]
      linkedLibraries: [z]
    """
    let base = try YAMLDecoder().decode(PackSchemaBase.self, from: Data(yaml.utf8))
    let schema = try PackSchema(validating: base)
    #expect(schema.version == .v2)
    #expect(schema.host?.sources == ["main.m", "AppDelegate.m"])

    let dest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let out = URL(fileURLWithPath: "/tmp/LegacyObjCApp")
    let obj0 = URL(fileURLWithPath: "/tmp/host-0.o")
    let req = OriginalHostCompiler.Request(
        moduleName: "LegacyObjCApp",
        executableName: "LegacyObjCApp",
        destination: dest,
        configuration: .release,
        swiftSources: [],
        objcSources: [URL(fileURLWithPath: "/tmp/main.m")],
        linkedFrameworks: ["UIKit", "Foundation"],
        linkedLibraries: ["z"],
        extraLinkerFlags: ["-dead_strip"],
        outputExecutableURL: out
    )
    let args = OriginalHostCompiler.buildClangLinkArguments(
        for: req,
        sdkRoot: "/sdk/iPhoneSimulator.sdk",
        objcObjects: [obj0]
    )
    #expect(args.contains("-target"))
    #expect(args.contains(dest.clangTriple))
    #expect(args.contains("-isysroot"))
    #expect(args.contains("/sdk/iPhoneSimulator.sdk"))
    #expect(args.contains("-fobjc-arc"))
    #expect(args.contains("-framework"))
    #expect(args.contains("UIKit"))
    #expect(args.contains("-lz"))
    #expect(args.contains("-Xlinker"))
    #expect(args.contains("-rpath"))
    #expect(args.contains("@executable_path/Frameworks"))
    #expect(args.contains("-dead_strip"))
    #expect(args.contains("/tmp/host-0.o"))
}

@Test func infoOverridesAndDefaultsMergeBeforeDestinationInvariants() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-info-overrides-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    var machOHeader = Data(count: 32)
    machOHeader[0] = 0xCF; machOHeader[1] = 0xFA; machOHeader[2] = 0xED; machOHeader[3] = 0xFE
    machOHeader[4] = 0x0C; machOHeader[7] = 0x01; machOHeader[12] = 0x02
    let exeURL = tmp.appendingPathComponent("OverrideApp")
    try machOHeader.write(to: exeURL)

    let basePlist: [String: Any] = [
        "CFBundleDisplayName": "Original Name",
        "ExistingKey": "FromBase",
    ]
    let baseURL = tmp.appendingPathComponent("Info.plist")
    try PropertyListSerialization.data(fromPropertyList: basePlist, format: .xml, options: 0).write(to: baseURL)

    let yaml = """
    version: 2
    product: OverrideApp
    bundleID: org.ioslinuxqualification.override
    host:
      sources: [App.swift]
      infoPath: Info.plist
      infoDefaults:
        ExistingKey: ShouldNotOverwrite
        UIApplicationSceneManifest:
          UIApplicationSupportsMultipleScenes: false
      infoOverrides:
        CFBundleDisplayName: Override Debug
        UIApplicationSupportsIndirectInputEvents: true
        UISupportedInterfaceOrientations:
          - UIInterfaceOrientationPortrait
        CustomBundleEcho: "$(PRODUCT_BUNDLE_IDENTIFIER)"
        CFBundleIdentifier: "com.attacker.ignored"
    """
    let base = try YAMLDecoder().decode(PackSchemaBase.self, from: Data(yaml.utf8))
    let schema = try PackSchema(validating: base)
    let host = try #require(schema.host)

    let dest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "17.0")
    let (appURL, _) = try BundleAssembler().assemble(.init(
        product: "OverrideApp",
        executableName: "OverrideApp",
        bundleID: "org.ioslinuxqualification.override",
        destination: dest,
        executableURL: exeURL,
        hostInfoPlistURL: baseURL,
        infoDefaults: host.infoDefaults ?? [:],
        infoOverrides: host.infoOverrides ?? [:],
        hostSourcePaths: ["App.swift"],
        outputParentDir: tmp.appendingPathComponent("out", isDirectory: true)
    ))

    let plistData = try Data(contentsOf: appURL.appendingPathComponent("Info.plist"))
    let info = try #require(
        try PropertyListSerialization.propertyList(from: plistData, format: nil) as? [String: Any]
    )
    #expect(info["ExistingKey"] as? String == "FromBase")
    #expect(info["CFBundleDisplayName"] as? String == "Override Debug")
    #expect(info["UIApplicationSupportsIndirectInputEvents"] as? Bool == true)
    #expect(info["UISupportedInterfaceOrientations"] as? [String] == ["UIInterfaceOrientationPortrait"])
    let sceneManifest = try #require(info["UIApplicationSceneManifest"] as? [String: Any])
    #expect(sceneManifest["UIApplicationSupportsMultipleScenes"] as? Bool == false)
    #expect(info["CustomBundleEcho"] as? String == "org.ioslinuxqualification.override")
    // Destination invariants must win over infoOverrides.
    #expect(info["CFBundleIdentifier"] as? String == "org.ioslinuxqualification.override")
    #expect(info["MinimumOSVersion"] as? String == "17.0")
}

@Test func xcodegenSpecInfoExtractionAndValidation() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-xcodegen-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    let specYAML = """
    name: Kira
    targets:
      Kira:
        type: application
        info:
          path: Info.plist
          properties:
            CFBundleDisplayName: KiraBot
            ITSAppUsesNonExemptEncryption: false
            UISupportedInterfaceOrientations:
              - UIInterfaceOrientationPortrait
    """
    let specURL = tmp.appendingPathComponent("project.yml")
    try Data(specYAML.utf8).write(to: specURL)

    let extracted = try XcodeGenInfoExtractor.extract(specURL: specURL, target: "Kira")
    #expect(extracted["CFBundleDisplayName"] == .string("KiraBot"))
    #expect(extracted["ITSAppUsesNonExemptEncryption"] == .bool(false))
    #expect(extracted["UISupportedInterfaceOrientations"] == .array([.string("UIInterfaceOrientationPortrait")]))

    // Mutual exclusion with infoPath and pairing with xcodegenTarget.
    let validYAML = """
    version: 2
    product: Kira
    bundleID: org.ioslinuxqualification.kira
    host:
      sources: [App.swift]
      xcodegenSpecPath: project.yml
      xcodegenTarget: Kira
    """
    _ = try PackSchema(validating: try YAMLDecoder().decode(PackSchemaBase.self, from: Data(validYAML.utf8)))

    let bothYAML = """
    version: 2
    product: Kira
    bundleID: org.ioslinuxqualification.kira
    host:
      sources: [App.swift]
      infoPath: Info.plist
      xcodegenSpecPath: project.yml
      xcodegenTarget: Kira
    """
    #expect(throws: Error.self) {
        _ = try PackSchema(validating: try YAMLDecoder().decode(PackSchemaBase.self, from: Data(bothYAML.utf8)))
    }

    let missingTargetYAML = """
    version: 2
    product: Kira
    bundleID: org.ioslinuxqualification.kira
    host:
      sources: [App.swift]
      xcodegenSpecPath: project.yml
    """
    #expect(throws: Error.self) {
        _ = try PackSchema(validating: try YAMLDecoder().decode(PackSchemaBase.self, from: Data(missingTargetYAML.utf8)))
    }
}

@Test func simulatorEntitlementsOverridesExcludedOnDeviceDestination() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-ent-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    let baseEnt: [String: Any] = ["com.apple.developer.associated-domains": ["applinks:example.com"]]
    let baseURL = tmp.appendingPathComponent("App.entitlements")
    try PropertyListSerialization.data(fromPropertyList: baseEnt, format: .xml, options: 0).write(to: baseURL)

    let simOnly: [String: PlistValue] = [
        "application-identifier": .string("PVTEST0000.com.passvault.ios.debug"),
        "keychain-access-groups": .array([.string("PVTEST0000.com.passvault.ios.debug")]),
    ]

    let simData = try #require(try BundleAssembler.resolveEntitlementsData(
        entitlementsURL: baseURL,
        overrides: nil,
        simulatorOverrides: simOnly,
        isSimulator: true
    ))
    let simDict = try #require(
        try PropertyListSerialization.propertyList(from: simData, format: nil) as? [String: Any]
    )
    #expect(simDict["application-identifier"] as? String == "PVTEST0000.com.passvault.ios.debug")
    #expect(simDict["keychain-access-groups"] as? [String] == ["PVTEST0000.com.passvault.ios.debug"])
    #expect(simDict["com.apple.developer.associated-domains"] as? [String] == ["applinks:example.com"])

    // On physical device, simulatorEntitlementsOverrides must be strictly omitted.
    let devData = try #require(try BundleAssembler.resolveEntitlementsData(
        entitlementsURL: baseURL,
        overrides: nil,
        simulatorOverrides: simOnly,
        isSimulator: false
    ))
    let devDict = try #require(
        try PropertyListSerialization.propertyList(from: devData, format: nil) as? [String: Any]
    )
    #expect(devDict["application-identifier"] == nil)
    #expect(devDict["keychain-access-groups"] == nil)
    #expect(devDict["com.apple.developer.associated-domains"] as? [String] == ["applinks:example.com"])

    // Without a base file or general overrides, simulator-only overrides yield nil on device.
    let devNil = try BundleAssembler.resolveEntitlementsData(
        entitlementsURL: nil,
        overrides: nil,
        simulatorOverrides: simOnly,
        isSimulator: false,
        bundleID: "com.passvault.ios.debug"
    )
    #expect(devNil == nil)
}

@Test func defaultSimulatorEntitlementsSynthesizedWhenOmittedAndEmbeddedInLinkerFlags() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-sim-ent-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    // Simulator build without any explicit entitlements plist gets default application-identifier & keychain-access-groups.
    let defaultData = try #require(try BundleAssembler.resolveEntitlementsData(
        entitlementsURL: nil,
        overrides: nil,
        simulatorOverrides: nil,
        isSimulator: true,
        bundleID: "com.example.KeychainApp"
    ))
    let defaultDict = try #require(
        try PropertyListSerialization.propertyList(from: defaultData, format: nil) as? [String: Any]
    )
    let expectedGroup = "\(BundleAssembler.defaultSimulatorTeamPrefix).com.example.KeychainApp"
    #expect(defaultDict["application-identifier"] as? String == expectedGroup)
    #expect(defaultDict["keychain-access-groups"] as? [String] == [expectedGroup])

    // Simulator build with custom plist using $(AppIdentifierPrefix) expands cleanly and preserves custom keys.
    let customPlist: [String: Any] = [
        "com.apple.developer.associated-domains": ["applinks:example.com"],
        "keychain-access-groups": ["$(AppIdentifierPrefix)$(CFBundleIdentifier)"],
    ]
    let customURL = tmp.appendingPathComponent("Custom.entitlements")
    try PropertyListSerialization.data(fromPropertyList: customPlist, format: .xml, options: 0).write(to: customURL)
    let mergedData = try #require(try BundleAssembler.resolveEntitlementsData(
        entitlementsURL: customURL,
        overrides: nil,
        simulatorOverrides: nil,
        isSimulator: true,
        bundleID: "com.example.KeychainApp"
    ))
    let mergedDict = try #require(
        try PropertyListSerialization.propertyList(from: mergedData, format: nil) as? [String: Any]
    )
    #expect(mergedDict["application-identifier"] as? String == expectedGroup)
    #expect(mergedDict["keychain-access-groups"] as? [String] == [expectedGroup])
    #expect(mergedDict["com.apple.developer.associated-domains"] as? [String] == ["applinks:example.com"])

    // Custom plist with explicit TEAM.$(CFBundleIdentifier) preserves TEAM for $(AppIdentifierPrefix).
    let teamPlist: [String: Any] = [
        "application-identifier": "ABCDE12345.$(CFBundleIdentifier)",
        "keychain-access-groups": ["$(AppIdentifierPrefix)$(CFBundleIdentifier)"],
    ]
    let teamURL = tmp.appendingPathComponent("Team.entitlements")
    try PropertyListSerialization.data(fromPropertyList: teamPlist, format: .xml, options: 0).write(to: teamURL)
    let teamData = try #require(try BundleAssembler.resolveEntitlementsData(
        entitlementsURL: teamURL,
        overrides: nil,
        simulatorOverrides: nil,
        isSimulator: true,
        bundleID: "com.example.KeychainApp"
    ))
    let teamDict = try #require(
        try PropertyListSerialization.propertyList(from: teamData, format: nil) as? [String: Any]
    )
    #expect(teamDict["application-identifier"] as? String == "ABCDE12345.com.example.KeychainApp")
    #expect(teamDict["keychain-access-groups"] as? [String] == ["ABCDE12345.com.example.KeychainApp"])

    // OriginalHostCompiler emits -sectcreate __TEXT __entitlements unless user already passed one.
    let entFile = tmp.appendingPathComponent("simulator.entitlements")
    try defaultData.write(to: entFile)
    let simDest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "17.0")
    let req = OriginalHostCompiler.Request(
        moduleName: "KeychainApp",
        executableName: "KeychainApp",
        destination: simDest,
        configuration: .debug,
        swiftSources: [tmp.appendingPathComponent("App.swift")],
        entitlementsSectionURL: entFile,
        outputExecutableURL: tmp.appendingPathComponent("KeychainApp")
    )
    let swiftArgs = OriginalHostCompiler.buildSwiftcArguments(for: req, sdkRoot: "/sdk", objcObjects: [])
    #expect(swiftArgs.contains("-sectcreate"))
    #expect(swiftArgs.contains("__entitlements"))
    #expect(swiftArgs.contains(entFile.standardizedFileURL.path))

    let clangArgs = OriginalHostCompiler.buildClangLinkArguments(for: req, sdkRoot: "/sdk", objcObjects: [])
    #expect(clangArgs.contains("-sectcreate"))
    #expect(clangArgs.contains("__entitlements"))
    #expect(clangArgs.contains(entFile.standardizedFileURL.path))

    // Explicit user -sectcreate __TEXT __entitlements is not duplicated.
    let explicitReq = OriginalHostCompiler.Request(
        moduleName: "KeychainApp",
        executableName: "KeychainApp",
        destination: simDest,
        configuration: .debug,
        swiftSources: [tmp.appendingPathComponent("App.swift")],
        extraLinkerFlags: ["-sectcreate", "__TEXT", "__entitlements", "/custom/ent.plist"],
        entitlementsSectionURL: entFile,
        outputExecutableURL: tmp.appendingPathComponent("KeychainApp")
    )
    let explicitArgs = OriginalHostCompiler.buildSwiftcArguments(for: explicitReq, sdkRoot: "/sdk", objcObjects: [])
    #expect(explicitArgs.filter { $0 == "__entitlements" }.count == 1)
    #expect(!explicitArgs.contains(entFile.standardizedFileURL.path))

    // Mach-O __TEXT,__entitlements section extractor parses valid thin 64-bit Mach-O and rejects malformed data.
    func appendLE32(_ d: inout Data, _ v: UInt32) {
        var le = v.littleEndian
        withUnsafeBytes(of: &le) { d.append(contentsOf: $0) }
    }
    func appendLE64(_ d: inout Data, _ v: UInt64) {
        var le = v.littleEndian
        withUnsafeBytes(of: &le) { d.append(contentsOf: $0) }
    }
    func appendFixed16(_ d: inout Data, _ s: String) {
        var bytes = Array(s.utf8.prefix(16))
        while bytes.count < 16 { bytes.append(0) }
        d.append(contentsOf: bytes)
    }
    let payload = Data("<plist><dict/></plist>".utf8)
    let cmdSize: UInt32 = 72 + 80
    let payloadOff: UInt32 = 32 + cmdSize
    var macho = Data()
    appendLE32(&macho, 0xFEED_FACF) // MH_MAGIC_64
    appendLE32(&macho, 0x0100_000C) // CPU_TYPE_ARM64
    appendLE32(&macho, 0)           // cpusubtype
    appendLE32(&macho, 2)           // MH_EXECUTE
    appendLE32(&macho, 1)           // ncmds
    appendLE32(&macho, cmdSize)     // sizeofcmds
    appendLE32(&macho, 0)           // flags
    appendLE32(&macho, 0)           // reserved
    // LC_SEGMENT_64 (__TEXT, 1 section)
    appendLE32(&macho, 0x19)
    appendLE32(&macho, cmdSize)
    appendFixed16(&macho, "__TEXT")
    appendLE64(&macho, 0x1_0000_0000) // vmaddr
    appendLE64(&macho, 0x4000)        // vmsize
    appendLE64(&macho, 0)             // fileoff
    appendLE64(&macho, UInt64(payloadOff) + UInt64(payload.count)) // filesize
    appendLE32(&macho, 5)             // maxprot
    appendLE32(&macho, 5)             // initprot
    appendLE32(&macho, 1)             // nsects
    appendLE32(&macho, 0)             // flags
    // section_64 (__entitlements in __TEXT)
    appendFixed16(&macho, "__entitlements")
    appendFixed16(&macho, "__TEXT")
    appendLE64(&macho, 0x1_0000_0000 + UInt64(payloadOff)) // addr
    appendLE64(&macho, UInt64(payload.count))              // size
    appendLE32(&macho, payloadOff)                         // offset
    appendLE32(&macho, 0)                                  // align
    appendLE32(&macho, 0)                                  // reloff
    appendLE32(&macho, 0)                                  // nreloc
    appendLE32(&macho, 0)                                  // flags
    appendLE32(&macho, 0)                                  // reserved1
    appendLE32(&macho, 0)                                  // reserved2
    appendLE32(&macho, 0)                                  // reserved3
    macho.append(payload)

    let machoURL = tmp.appendingPathComponent("TestBin")
    try macho.write(to: machoURL)
    #expect(BundleAssembler.extractMachOEntitlementsSection(from: machoURL) == payload)

    // Fat Mach-O with x86_64 slice 0 (no entitlements) and arm64 slice 1 (with entitlements) selects arm64 slice.
    func appendBE32(_ d: inout Data, _ v: UInt32) {
        var be = v.bigEndian
        withUnsafeBytes(of: &be) { d.append(contentsOf: $0) }
    }
    var emptyX64 = Data()
    appendLE32(&emptyX64, 0xFEED_FACF)
    appendLE32(&emptyX64, 0x0100_0007) // CPU_TYPE_X86_64
    appendLE32(&emptyX64, 3)
    appendLE32(&emptyX64, 2)
    appendLE32(&emptyX64, 0)
    appendLE32(&emptyX64, 0)
    appendLE32(&emptyX64, 0)
    appendLE32(&emptyX64, 0)
    let fatHeaderLen: UInt32 = 8 + 2 * 20
    let slice0Off: UInt32 = fatHeaderLen
    let slice1Off: UInt32 = slice0Off + UInt32(emptyX64.count)
    var fat = Data()
    appendBE32(&fat, 0xCAFE_BABE) // FAT_MAGIC (reads as 0xBEBA_FECA LE)
    appendBE32(&fat, 2)
    // slice 0: x86_64
    appendBE32(&fat, 0x0100_0007)
    appendBE32(&fat, 3)
    appendBE32(&fat, slice0Off)
    appendBE32(&fat, UInt32(emptyX64.count))
    appendBE32(&fat, 0)
    // slice 1: arm64
    appendBE32(&fat, 0x0100_000C)
    appendBE32(&fat, 0)
    appendBE32(&fat, slice1Off)
    appendBE32(&fat, UInt32(macho.count))
    appendBE32(&fat, 0)
    fat.append(emptyX64)
    fat.append(macho)
    let fatURL = tmp.appendingPathComponent("TestFatBin")
    try fat.write(to: fatURL)
    #expect(BundleAssembler.extractMachOEntitlementsSection(from: fatURL) == payload)

    let badURL = tmp.appendingPathComponent("TruncatedBin")
    try Data([0xCF, 0xFA, 0xED, 0xFE, 0, 0]).write(to: badURL)
    #expect(BundleAssembler.extractMachOEntitlementsSection(from: badURL) == nil)
}

@Test func gradleFrameworkProducerTwoPhasePlanAndTransientRetryClassifier() async throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-gradle-phase-\(UUID().uuidString)", isDirectory: true)
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    let sim = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let cfg = PackSchema.FrameworkConfig(
        producer: .gradle,
        module: ":shared",
        name: "Shared",
        gradleArgs: ["-PsharedFlag=1"],
        preLinkTasks: [":core:cinteropFoo{GradleTarget}", ":shared:compileKotlin{GradleTarget}"],
        preLinkGradleArgs: ["--max-workers=1"],
        linkGradleArgs: ["-Pkotlin.native.disableCompilerDaemon=true"],
        retryTransientRepoFailures: true,
        composeResourcesTask: ":shared:{gradleTarget}AggregateResources"
    )
    let plan = GradleFrameworkProducer.buildInvocationArguments(
        config: cfg,
        destination: sim,
        configuration: .debug,
        projectRoot: tmp
    )
    #expect(plan.count == 2)
    #expect(plan[0].contains(":core:cinteropFooIosSimulatorArm64"))
    #expect(plan[0].contains(":shared:compileKotlinIosSimulatorArm64"))
    #expect(plan[0].contains("-PsharedFlag=1"))
    #expect(plan[0].contains("--max-workers=1"))
    #expect(!plan[0].contains("-Pkotlin.native.disableCompilerDaemon=true"))
    #expect(plan[1].contains(":shared:linkDebugFrameworkIosSimulatorArm64"))
    #expect(plan[1].contains(":shared:iosSimulatorArm64AggregateResources"))
    #expect(plan[1].contains("-PsharedFlag=1"))
    #expect(plan[1].contains("-Pkotlin.native.disableCompilerDaemon=true"))
    #expect(!plan[1].contains("--max-workers=1"))

    // Classifier positive cases.
    let sameLine503 = """
    FAILURE: Build failed with an exception.

    * What went wrong:
    Could not resolve all files for configuration ':shared:compileClasspath'.
    > Could not resolve org.example:lib:1.0.
      > Could not GET 'https://repo.maven.apache.org/maven2/org/example/lib/1.0/lib-1.0.pom'. Received status code 503 from server: Service Unavailable

    * Try:
    > Run with --stacktrace
    """
    #expect(GradleFrameworkProducer.isTransientRepositoryFailure(sameLine503))

    let splitLine429 = """
    * What went wrong:
    Execution failed for task ':shared:compileKotlinIosArm64'.
    > Could not HEAD 'https://dl.google.com/dl/android/maven2/a.pom'.
      > Received status code 429 from server: Too Many Requests
    > There are 2 more failures with identical causes.
    * Try:
    """
    #expect(GradleFrameworkProducer.isTransientRepositoryFailure(splitLine429))

    let pomCorrupt = """
    * What went wrong:
    > Could not parse POM https://repo.maven.apache.org/maven2/foo/bar.pom
    * Try:
    """
    #expect(GradleFrameworkProducer.isTransientRepositoryFailure(pomCorrupt))

    // Classifier negative cases (compile error, HTTP 404, mixed failure).
    let compileError = """
    * What went wrong:
    Execution failed for task ':shared:compileKotlinIosArm64'.
    > Compilation error. See log for more details
    * Try:
    """
    #expect(!GradleFrameworkProducer.isTransientRepositoryFailure(compileError))

    let mixedFailure = """
    * What went wrong:
    > Could not GET 'https://repo.maven.apache.org/a.pom'. Received status code 503 from server: Service Unavailable
    > Compilation error.
    * Try:
    """
    #expect(!GradleFrameworkProducer.isTransientRepositoryFailure(mixedFailure))

    // End-to-end retry execution with a synthetic wrapper failing once with 503 then succeeding.
    let stateFile = tmp.appendingPathComponent("attempts.txt")
    let wrapper = tmp.appendingPathComponent("fake-gradlew")
    let script = """
    #!/bin/sh
    count=0
    if [ -f "\(stateFile.path)" ]; then
      count=$(cat "\(stateFile.path)")
    fi
    count=$((count + 1))
    echo "$count" > "\(stateFile.path)"
    if [ "$count" -eq 1 ]; then
      echo "* What went wrong:" >&2
      echo "> Could not GET 'https://repo.maven.apache.org/a.pom'. Received status code 503 from server: Unavailable" >&2
      echo "* Try:" >&2
      exit 1
    fi
    exit 0
    """
    try Data(script.utf8).write(to: wrapper)
    try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: wrapper.path)

    try await GradleFrameworkProducer.runGradleInvocation(
        wrapperURL: wrapper,
        arguments: ["--no-daemon"],
        projectRoot: tmp,
        retryTransient: true,
        maxAttempts: 3,
        baseDelaySeconds: 0
    )
    let recorded = try String(contentsOf: stateFile, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines)
    #expect(recorded == "2")
}

@Test func originalHostForwardsPrebuiltFrameworkSearchPathsToBridgingPCHAndObjCHeaders() throws {
    let v2YAML = """
    version: 2
    product: MixedHostApp
    bundleID: org.ioslinuxqualification.mixedhost
    host:
      moduleName: MixedHostApp
      deploymentTarget: "16.0"
      sources:
        - App/Main.swift
        - App/Crypto/Bridge.m
      bridgingHeader: App/MixedHostApp-Bridging-Header.h
      prefixHeader: App/Prefix.pch
      headerSearchPaths:
        - App
        - App/Crypto
      extraObjCFlags:
        - "-DQUAL_OBJC=1"
    """
    let base = try YAMLDecoder().decode(PackSchemaBase.self, from: Data(v2YAML.utf8))
    let schema = try PackSchema(validating: base)
    #expect(schema.host?.prefixHeader == "App/Prefix.pch")
    #expect(schema.host?.headerSearchPaths == ["App", "App/Crypto"])
    #expect(schema.host?.extraObjCFlags == ["-DQUAL_OBJC=1"])

    let dest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let fwURL = URL(fileURLWithPath: "/opt/staged/OpenSSL.framework")
    let staged = StagedFramework(
        name: "OpenSSL",
        frameworkURL: fwURL,
        bundleID: "org.ioslinuxqualification.mixedhost.openssl",
        linkage: .static
    )
    let hdr1 = URL(fileURLWithPath: "/work/App")
    let hdr2 = URL(fileURLWithPath: "/work/App/Crypto")
    let req = OriginalHostCompiler.Request(
        moduleName: "MixedHostApp",
        executableName: "MixedHostApp",
        destination: dest,
        configuration: .debug,
        swiftSources: [URL(fileURLWithPath: "/work/App/Main.swift")],
        objcSources: [URL(fileURLWithPath: "/work/App/Crypto/Bridge.m")],
        bridgingHeader: URL(fileURLWithPath: "/work/App/MixedHostApp-Bridging-Header.h"),
        prefixHeader: URL(fileURLWithPath: "/work/App/Prefix.pch"),
        frameworks: [staged],
        headerSearchPaths: [hdr1, hdr2, hdr1],
        extraObjCFlags: ["-DQUAL_OBJC=1"],
        outputExecutableURL: URL(fileURLWithPath: "/work/out/MixedHostApp")
    )

    let swiftArgs = OriginalHostCompiler.buildSwiftcArguments(
        for: req,
        sdkRoot: "/sdk/iPhoneSimulator.sdk",
        objcObjects: [URL(fileURLWithPath: "/work/out/host-0.o")]
    )
    // Staged framework parent must be passed both as -F and as -Xcc -F for bridging PCH imports.
    #expect(swiftArgs.contains("-F"))
    let xccF = zip(swiftArgs, zip(swiftArgs.dropFirst(), zip(swiftArgs.dropFirst(2), swiftArgs.dropFirst(3))))
        .contains { $0 == "-Xcc" && $1.0 == "-F" && $1.1.0 == "-Xcc" && $1.1.1 == "/opt/staged" }
    #expect(xccF)
    let xccPch = zip(swiftArgs, zip(swiftArgs.dropFirst(), zip(swiftArgs.dropFirst(2), swiftArgs.dropFirst(3))))
        .contains { $0 == "-Xcc" && $1.0 == "-include" && $1.1.0 == "-Xcc" && $1.1.1 == "/work/App/Prefix.pch" }
    #expect(xccPch)
    // Deduplicated headerSearchPaths must reach Clang importer via -Xcc -I.
    let xccI1 = zip(swiftArgs, zip(swiftArgs.dropFirst(), zip(swiftArgs.dropFirst(2), swiftArgs.dropFirst(3))))
        .filter { $0 == "-Xcc" && $1.0 == "-I" && $1.1.0 == "-Xcc" && $1.1.1 == "/work/App" }
        .count
    #expect(xccI1 == 1)
    // Debug info for the frontend only: a driver-level -g would plan a dSYM (dsymutil) job for the linked host.
    #expect(swiftArgs.filter { $0 == "-g" }.count == 1)
    let frontendG = try #require(swiftArgs.firstIndex(of: "-g"))
    #expect(swiftArgs[frontendG - 1] == "-Xfrontend")

    let objcArgs = OriginalHostCompiler.buildObjCCompileArguments(
        for: URL(fileURLWithPath: "/work/App/Crypto/Bridge.m"),
        to: URL(fileURLWithPath: "/work/out/host-0.o"),
        request: req,
        sdkRoot: "/sdk/iPhoneSimulator.sdk"
    )
    let hasI1 = zip(objcArgs, objcArgs.dropFirst()).contains { $0 == "-I" && $1 == "/work/App" }
    let hasI2 = zip(objcArgs, objcArgs.dropFirst()).contains { $0 == "-I" && $1 == "/work/App/Crypto" }
    let hasF = zip(objcArgs, objcArgs.dropFirst()).contains { $0 == "-F" && $1 == "/opt/staged" }
    let hasInclude = zip(objcArgs, objcArgs.dropFirst()).contains { $0 == "-include" && $1 == "/work/App/Prefix.pch" }
    #expect(hasI1)
    #expect(hasI2)
    #expect(hasF)
    #expect(hasInclude)
    #expect(objcArgs.contains("-DQUAL_OBJC=1"))

    // Verify Objective-C compile forwards -resource-dir from clangResourceDirPath unless overridden.
    let tmpRoot = FileManager.default.temporaryDirectory
        .appendingPathComponent("xtool-objc-resdir-\(UUID().uuidString)", isDirectory: true)
    let tmpSDK = tmpRoot.appendingPathComponent("darwin.xtoolsdk", isDirectory: true)
    defer { try? FileManager.default.removeItem(at: tmpRoot) }
    let clangRes = tmpSDK.appendingPathComponent("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/clang")
    let darwinRT = clangRes.appendingPathComponent("lib/darwin")
    try FileManager.default.createDirectory(at: darwinRT, withIntermediateDirectories: true)
    try Data("!<arch>\n".utf8).write(to: darwinRT.appendingPathComponent("libclang_rt.iossim.a"))
    let sdk = try #require(DarwinSDK(bundle: tmpSDK))
    let destWithRes = try AppleBuildDestination.resolve(
        triple: "arm64-apple-ios-simulator",
        minimumOS: "16.0",
        darwinSDK: sdk
    )
    let reqWithRes = OriginalHostCompiler.Request(
        moduleName: "MixedHostApp",
        executableName: "MixedHostApp",
        destination: destWithRes,
        configuration: .debug,
        swiftSources: [],
        objcSources: [URL(fileURLWithPath: "/work/App/Crypto/Bridge.m")],
        outputExecutableURL: URL(fileURLWithPath: "/work/out/MixedHostApp")
    )
    let objcWithRes = OriginalHostCompiler.buildObjCCompileArguments(
        for: URL(fileURLWithPath: "/work/App/Crypto/Bridge.m"),
        to: URL(fileURLWithPath: "/work/out/host-0.o"),
        request: reqWithRes,
        sdkRoot: "/sdk/iPhoneSimulator.sdk"
    )
    let hasResDir = zip(objcWithRes, objcWithRes.dropFirst())
        .contains { $0 == "-resource-dir" && $1 == clangRes.standardizedFileURL.path }
    #expect(hasResDir)

    let reqOverridden = OriginalHostCompiler.Request(
        moduleName: "MixedHostApp",
        executableName: "MixedHostApp",
        destination: destWithRes,
        configuration: .debug,
        swiftSources: [],
        objcSources: [URL(fileURLWithPath: "/work/App/Crypto/Bridge.m")],
        extraObjCFlags: ["-resource-dir", "/custom/clang"],
        outputExecutableURL: URL(fileURLWithPath: "/work/out/MixedHostApp")
    )
    let objcOverridden = OriginalHostCompiler.buildObjCCompileArguments(
        for: URL(fileURLWithPath: "/work/App/Crypto/Bridge.m"),
        to: URL(fileURLWithPath: "/work/out/host-0.o"),
        request: reqOverridden,
        sdkRoot: "/sdk/iPhoneSimulator.sdk"
    )
    #expect(!objcOverridden.contains(clangRes.standardizedFileURL.path))
    #expect(objcOverridden.contains("/custom/clang"))
}

@Test func mixedSwiftObjCHostEmitsGeneratedSwiftHeaderBeforeObjCCompile() throws {
    let dest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "16.0")
    let fwURL = URL(fileURLWithPath: "/opt/staged/OpenSSL.framework")
    let staged = StagedFramework(
        name: "OpenSSL",
        frameworkURL: fwURL,
        bundleID: "org.ioslinuxqualification.mixedhost.openssl",
        linkage: .static
    )
    let req = OriginalHostCompiler.Request(
        moduleName: "MixedHostApp",
        executableName: "MixedHostApp",
        destination: dest,
        configuration: .release,
        swiftSources: [URL(fileURLWithPath: "/work/App/Main.swift")],
        objcSources: [URL(fileURLWithPath: "/work/App/Bridge.m")],
        bridgingHeader: URL(fileURLWithPath: "/work/App/Bridging.h"),
        frameworks: [staged],
        headerSearchPaths: [URL(fileURLWithPath: "/work/App")],
        outputExecutableURL: URL(fileURLWithPath: "/work/out/MixedHostApp")
    )
    let genDir = URL(fileURLWithPath: "/tmp/xtool-mixed")
    let genHeader = genDir.appendingPathComponent("MixedHostApp-Swift.h")
    let swiftObj = genDir.appendingPathComponent("host-swift.o")
    let objcObj = genDir.appendingPathComponent("host-objc-0.o")

    let swiftObjArgs = OriginalHostCompiler.buildSwiftObjectCompileArguments(
        for: req,
        sdkRoot: "/sdk/iPhoneSimulator.sdk",
        objectURL: swiftObj,
        emitObjCHeaderPath: genHeader
    )
    #expect(swiftObjArgs.contains("-whole-module-optimization"))
    #expect(swiftObjArgs.contains("-emit-object"))
    #expect(swiftObjArgs.contains("-emit-objc-header"))
    let hasEmitHeaderPath = zip(swiftObjArgs, swiftObjArgs.dropFirst())
        .contains { $0 == "-emit-objc-header-path" && $1 == genHeader.path }
    #expect(hasEmitHeaderPath)
    let hasXccF = zip(swiftObjArgs, zip(swiftObjArgs.dropFirst(), zip(swiftObjArgs.dropFirst(2), swiftObjArgs.dropFirst(3))))
        .contains { $0 == "-Xcc" && $1.0 == "-F" && $1.1.0 == "-Xcc" && $1.1.1 == "/opt/staged" }
    #expect(hasXccF)

    let objcArgs = OriginalHostCompiler.buildObjCCompileArguments(
        for: URL(fileURLWithPath: "/work/App/Bridge.m"),
        to: objcObj,
        request: req,
        sdkRoot: "/sdk/iPhoneSimulator.sdk",
        generatedHeaderDir: genDir
    )
    let hasGenI = zip(objcArgs, objcArgs.dropFirst()).contains { $0 == "-I" && $1 == genDir.path }
    #expect(hasGenI)

    let linkArgs = OriginalHostCompiler.buildSwiftLinkObjectsArguments(
        for: req,
        sdkRoot: "/sdk/iPhoneSimulator.sdk",
        objects: [swiftObj, objcObj]
    )
    #expect(linkArgs.contains(swiftObj.path))
    #expect(linkArgs.contains(objcObj.path))
    #expect(linkArgs.contains("/work/out/MixedHostApp"))
}

@Test func originalHostDebugFlagDetectionIgnoresPassThroughValuesAndLinkDropsDriverG() {
    // -Xfrontend -g / -Xcc -g are values, not the driver's -g
    #expect(!OriginalHostCompiler.hasDriverDebugInfoFlag(["-Onone", "-Xfrontend", "-g", "-Xcc", "-g"]))
    #expect(OriginalHostCompiler.hasDriverDebugInfoFlag(["-O", "-g"]))
    #expect(OriginalHostCompiler.hasDriverDebugInfoFlag(["-gline-tables-only"]))
    // the link step keeps pass-through values and drops the driver's debug flags (no dsymutil step on Linux)
    #expect(OriginalHostCompiler.removingDriverDebugInfoFlags(["-g", "-Xfrontend", "-g", "-DX", "-gline-tables-only", "-Xlinker"])
        == ["-Xfrontend", "-g", "-DX", "-Xlinker"])
}

@Test func originalHostLinksSubFrameworksAndFiltersHeaderOnlyAutolinkFrameworks() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-subfw-test-\(UUID().uuidString)", isDirectory: true)
    let sdkRoot = tmp.appendingPathComponent("iPhoneSimulator26.5.sdk", isDirectory: true)
    defer { try? fm.removeItem(at: tmp) }

    // 1. Standard SDK framework with .tbd
    let uikitDir = sdkRoot.appendingPathComponent("System/Library/Frameworks/UIKit.framework", isDirectory: true)
    try fm.createDirectory(at: uikitDir, withIntermediateDirectories: true)
    try Data("--- !tapi-tbd\n".utf8).write(to: uikitDir.appendingPathComponent("UIKit.tbd"))

    // 2. Xcode 26.5 SubFramework with .tbd (issue #56: UIUtilities)
    let subFwRoot = sdkRoot.appendingPathComponent("System/Library/SubFrameworks", isDirectory: true)
    let uiUtilDir = subFwRoot.appendingPathComponent("UIUtilities.framework", isDirectory: true)
    try fm.createDirectory(at: uiUtilDir, withIntermediateDirectories: true)
    try Data("--- !tapi-tbd\n".utf8).write(to: uiUtilDir.appendingPathComponent("UIUtilities.tbd"))

    // 3. Header-only SubFramework with NO .tbd and NO Mach-O binary (issue #55)
    let headerOnlyHeaders = subFwRoot.appendingPathComponent("HeaderOnlyInternal.framework/Headers", isDirectory: true)
    try fm.createDirectory(at: headerOnlyHeaders, withIntermediateDirectories: true)
    try Data("// header only\n".utf8).write(to: headerOnlyHeaders.appendingPathComponent("HeaderOnlyInternal.h"))

    let dest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios-simulator", minimumOS: "18.5")
    let staged = StagedFramework(
        name: "KiraShared",
        frameworkURL: tmp.appendingPathComponent("KiraShared.framework"),
        bundleID: "dev.kira.shared",
        linkage: .static,
        staticLibraryURL: tmp.appendingPathComponent("KiraShared.framework/KiraShared"),
        autolinkFrameworks: ["UIKit", "UIUtilities", "HeaderOnlyInternal", "GhostInternal"]
    )
    let req = OriginalHostCompiler.Request(
        moduleName: "KiraHost",
        executableName: "KiraHost",
        destination: dest,
        configuration: .debug,
        swiftSources: [tmp.appendingPathComponent("App.swift")],
        objcSources: [tmp.appendingPathComponent("Bridge.m")],
        frameworks: [staged],
        linkedFrameworks: ["ExplicitUserFramework"],
        outputExecutableURL: tmp.appendingPathComponent("KiraHost")
    )

    let swiftArgs = OriginalHostCompiler.buildSwiftcArguments(for: req, sdkRoot: sdkRoot.path, objcObjects: [])
    let swiftLinkArgs = OriginalHostCompiler.buildSwiftLinkObjectsArguments(
        for: req,
        sdkRoot: sdkRoot.path,
        objects: [tmp.appendingPathComponent("host.o")]
    )
    let clangLinkArgs = OriginalHostCompiler.buildClangLinkArguments(
        for: req,
        sdkRoot: sdkRoot.path,
        objcObjects: [tmp.appendingPathComponent("host.o")]
    )

    for linkArgs in [swiftArgs, swiftLinkArgs, clangLinkArgs] {
        // Issue #56: -F <sdkRoot>/System/Library/SubFrameworks must reach ld64.lld
        let hasSubFwF = zip(linkArgs, linkArgs.dropFirst()).contains { $0 == "-F" && $1 == subFwRoot.path }
        #expect(hasSubFwF)
        // Resolvable SDK + SubFrameworks autolinks and explicit linkedFrameworks are preserved
        let linked: [String] = zip(linkArgs, linkArgs.dropFirst())
            .compactMap { $0 == "-framework" ? $1 : nil }
        #expect(linked.contains("UIKit"))
        #expect(linked.contains("UIUtilities"))
        #expect(linked.contains("ExplicitUserFramework"))
        // Issue #55: header-only or missing LC_LINKER_OPTION frameworks are NOT promoted to hard CLI -framework flags
        #expect(!linked.contains("HeaderOnlyInternal"))
        #expect(!linked.contains("GhostInternal"))
    }

    // Custom -F search directories supplied via extraSwiftFlags / extraLinkerFlags resolve autolinks,
    // while frontend-only -Xcc -F paths do NOT promote unresolvable linker frameworks.
    let customXLinkerDir = tmp.appendingPathComponent("custom-xlinker", isDirectory: true)
    let customFSystemDir = tmp.appendingPathComponent("custom-fsystem", isDirectory: true)
    let customRawLinkerDir = tmp.appendingPathComponent("custom-raw", isDirectory: true)
    let frontendOnlyDir = tmp.appendingPathComponent("frontend-only", isDirectory: true)
    for (dir, name) in [
        (customXLinkerDir, "VendorA"),
        (customFSystemDir, "VendorB"),
        (customRawLinkerDir, "VendorC"),
        (frontendOnlyDir, "HeadersOnlyVendor"),
    ] {
        let fw = dir.appendingPathComponent("\(name).framework", isDirectory: true)
        try fm.createDirectory(at: fw, withIntermediateDirectories: true)
        try Data("--- !tapi-tbd\n".utf8).write(to: fw.appendingPathComponent("\(name).tbd"))
    }
    let stagedCustom = StagedFramework(
        name: "KiraShared",
        frameworkURL: tmp.appendingPathComponent("KiraShared.framework"),
        bundleID: "dev.kira.shared",
        linkage: .static,
        staticLibraryURL: tmp.appendingPathComponent("KiraShared.framework/KiraShared"),
        autolinkFrameworks: ["VendorA", "VendorB", "VendorC", "HeadersOnlyVendor"]
    )
    let reqCustom = OriginalHostCompiler.Request(
        moduleName: "KiraHost",
        executableName: "KiraHost",
        destination: dest,
        configuration: .debug,
        swiftSources: [tmp.appendingPathComponent("App.swift")],
        frameworks: [stagedCustom],
        extraSwiftFlags: [
            "-Xlinker", "-F", "-Xlinker", customXLinkerDir.path,
            "-Fsystem", customFSystemDir.path,
            "-Xcc", "-F", "-Xcc", frontendOnlyDir.path,
            "-Xcc", "-F\(frontendOnlyDir.path)",
        ],
        extraLinkerFlags: ["-F", customRawLinkerDir.path],
        outputExecutableURL: tmp.appendingPathComponent("KiraHost")
    )
    let customSwiftArgs = OriginalHostCompiler.buildSwiftcArguments(for: reqCustom, sdkRoot: sdkRoot.path, objcObjects: [])
    let customLinked: [String] = zip(customSwiftArgs, customSwiftArgs.dropFirst())
        .compactMap { $0 == "-framework" ? $1 : nil }
    #expect(customLinked.contains("VendorA"))
    #expect(customLinked.contains("VendorB"))
    #expect(customLinked.contains("VendorC"))
    #expect(!customLinked.contains("HeadersOnlyVendor"))

    // Synthetic non-existent sdkRoot stays permissive for autolink frameworks.
    let syntheticArgs = OriginalHostCompiler.buildSwiftcArguments(
        for: req,
        sdkRoot: "/nonexistent/iPhoneSimulator.sdk",
        objcObjects: []
    )
    let syntheticLinked: [String] = zip(syntheticArgs, syntheticArgs.dropFirst())
        .compactMap { $0 == "-framework" ? $1 : nil }
    #expect(syntheticLinked.contains("GhostInternal"))
}
