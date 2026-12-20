import Foundation
import Testing
@testable import PackLib

@Test func cfBundleSupportedPlatformsFollowsBuildTriple() {
    #expect(Packer.cfBundleSupportedPlatforms(for: "arm64-apple-ios") == ["iPhoneOS"])
    #expect(Packer.cfBundleSupportedPlatforms(for: "arm64-apple-ios-simulator") == ["iPhoneSimulator"])

    #expect(Packer.cfBundleSupportedPlatforms(for: "arm64-apple-ios17.0") == ["iPhoneOS"])
    #expect(Packer.cfBundleSupportedPlatforms(for: "arm64-apple-ios17.0-simulator") == ["iPhoneSimulator"])
    #expect(Packer.cfBundleSupportedPlatforms(for: "x86_64-apple-ios-simulator") == ["iPhoneSimulator"])
    #expect(Packer.cfBundleSupportedPlatforms(for: "arm64-apple-macosx") == ["MacOSX"])
    #expect(Packer.cfBundleSupportedPlatforms(for: "x86_64-apple-macosx") == ["MacOSX"])

    #expect(Packer.cfBundleSupportedPlatforms(for: "unknown-triple") == ["iPhoneOS"])
}

@Test func swiftBuildProductsPathFollowsBuildTriple() {
    #expect(Packer.swiftBuildProductsPath(configuration: "Debug", triple: "arm64-apple-ios") == "out/Products/Debug-iphoneos")
    #expect(Packer.swiftBuildProductsPath(configuration: "Debug", triple: "arm64-apple-ios-simulator") == "out/Products/Debug-iphonesimulator")
    #expect(Packer.swiftBuildProductsPath(configuration: "Release", triple: "arm64-apple-ios17.0") == "out/Products/Release-iphoneos")
    #expect(Packer.swiftBuildProductsPath(configuration: "Debug", triple: "arm64-apple-macosx") == "out/Products/Debug")
    #expect(Packer.swiftBuildProductsPath(configuration: "Release", triple: "arm64-apple-macos15.0") == "out/Products/Release")
    #expect(Packer.swiftBuildProductsPath(configuration: "Debug", triple: "x86_64-apple-macosx") == "out/Products/Debug")
    #expect(Packer.swiftBuildProductsPath(configuration: "Debug", triple: "arm64-apple-tvos-simulator") == "out/Products/Debug-appletvsimulator")
    #expect(Packer.swiftBuildProductsPath(configuration: "Debug", triple: "arm64-apple-watchos") == "out/Products/Debug-watchos")
}

@Test func mergeUserInfoPlistExpandsXcodeVariables() throws {
    let base: [String: Sendable] = [
        "CFBundleDevelopmentRegion": "en",
        "CFBundleVersion": "1",
        "CFBundleShortVersionString": "1.0.0",
        "CFBundleIdentifier": "com.example.vlckitprobe",
        "CFBundleName": "VLCKitProbeLib",
        "CFBundleExecutable": "VLCKitProbeLib",
        "CFBundlePackageType": "APPL",
    ]
    let userInfo: [String: Sendable] = [
        "CFBundleExecutable": "$(EXECUTABLE_NAME)",
        "CFBundleIdentifier": "${PRODUCT_BUNDLE_IDENTIFIER}",
        "CFBundleName": "$(PRODUCT_NAME)",
        "CFBundlePackageType": "$(PRODUCT_BUNDLE_PACKAGE_TYPE)",
        "CFBundleDevelopmentRegion": "$(DEVELOPMENT_LANGUAGE)",
        "CFBundleShortVersionString": "$(MARKETING_VERSION)",
        "CFBundleVersion": "$(CURRENT_PROJECT_VERSION)",
        "CFBundleURLTypes": [
            [
                "CFBundleURLName": "$(PRODUCT_BUNDLE_IDENTIFIER:rfc1034identifier)",
                "CFBundleURLSchemes": ["$(PRODUCT_NAME:rfc1034identifier)"],
            ] as [String: Sendable],
        ] as [Sendable],
    ]

    let merged = try Planner.mergeUserInfoPlist(
        base: base,
        userInfo: userInfo,
        product: "VLCKitProbeLib",
        bundleID: "com.example.vlckitprobe",
        packageType: "APPL"
    )

    #expect(merged["CFBundleExecutable"] as? String == "VLCKitProbeLib")
    #expect(merged["CFBundleIdentifier"] as? String == "com.example.vlckitprobe")
    #expect(merged["CFBundleName"] as? String == "VLCKitProbeLib")
    #expect(merged["CFBundlePackageType"] as? String == "APPL")
    #expect(merged["CFBundleDevelopmentRegion"] as? String == "en")
    #expect(merged["CFBundleShortVersionString"] as? String == "1.0.0")
    #expect(merged["CFBundleVersion"] as? String == "1")

    let urlTypes = try #require(merged["CFBundleURLTypes"] as? [Any])
    let firstURLType = try #require(urlTypes.first as? [String: Any])
    #expect(firstURLType["CFBundleURLName"] as? String == "com.example.vlckitprobe")
    let schemes = try #require(firstURLType["CFBundleURLSchemes"] as? [Any]).compactMap { $0 as? String }
    #expect(schemes == ["VLCKitProbeLib"])
}

@Test func mergeUserInfoPlistRejectsUnresolvedXcodeVariable() throws {
    let base: [String: Sendable] = [
        "CFBundleExecutable": "App",
        "CFBundleIdentifier": "com.example.app",
    ]
    let userInfo: [String: Sendable] = [
        "CFBundleExecutable": "$(EXECUTABLE_NAME)",
        "CustomKey": "$(UNKNOWN_CUSTOM_SETTING)",
    ]

    #expect(throws: Error.self) {
        _ = try Planner.mergeUserInfoPlist(
            base: base,
            userInfo: userInfo,
            product: "App",
            bundleID: "com.example.app",
            packageType: "APPL"
        )
    }
}

@Test func normalizeInfoPlistUsesMacOSKeysForMacOSTriple() {
    let base: [String: Sendable] = [
        "CFBundleExecutable": "ProbeKit",
        "CFBundleIdentifier": "com.example.probekit",
        "MinimumOSVersion": "17.0",
        "UIDeviceFamily": [1, 2],
        "UILaunchScreen": [:] as [String: Sendable],
        "UISupportedInterfaceOrientations": ["UIInterfaceOrientationPortrait"],
        "UISupportedInterfaceOrientations~ipad": ["UIInterfaceOrientationPortrait"],
    ]

    let macInfo = Packer.normalizeInfoPlist(
        base,
        productType: .application,
        triple: "arm64-apple-macosx26.0",
        iconPath: nil
    )
    #expect(macInfo["CFBundleSupportedPlatforms"] as? [String] == ["MacOSX"])
    #expect(macInfo["LSMinimumSystemVersion"] as? String == "26.0")
    #expect(macInfo["MinimumOSVersion"] == nil)
    #expect(macInfo["UIDeviceFamily"] == nil)
    #expect(macInfo["UILaunchScreen"] == nil)
    #expect(macInfo["UISupportedInterfaceOrientations"] == nil)
    #expect(macInfo["UISupportedInterfaceOrientations~ipad"] == nil)
    #expect(macInfo["LSRequiresIPhoneOS"] == nil)
    #expect(macInfo["UIRequiredDeviceCapabilities"] == nil)

    let iosInfo = Packer.normalizeInfoPlist(
        base,
        productType: .application,
        triple: "arm64-apple-ios",
        iconPath: nil
    )
    #expect(iosInfo["CFBundleSupportedPlatforms"] as? [String] == ["iPhoneOS"])
    #expect(iosInfo["LSRequiresIPhoneOS"] as? Bool == true)
    #expect(iosInfo["UIRequiredDeviceCapabilities"] as? [String] == ["arm64"])
    #expect(iosInfo["MinimumOSVersion"] as? String == "17.0")
    #expect(iosInfo["LSMinimumSystemVersion"] == nil)
}

@Test func packerDetectsSimulatorTriplesAndEmitsEntitlementsSectionLinkerFlags() {
    #expect(Packer.isSimulator(triple: "arm64-apple-ios-simulator"))
    #expect(Packer.isSimulator(triple: "arm64-apple-ios17.0-simulator"))
    #expect(Packer.isSimulator(triple: "x86_64-apple-ios-simulator"))
    #expect(!Packer.isSimulator(triple: "arm64-apple-ios"))
    #expect(!Packer.isSimulator(triple: "arm64-apple-macosx14.0"))

    let app = Plan.Product(
        type: .application,
        product: "DemoApp",
        deploymentTarget: "17.0",
        bundleID: "com.example.demo",
        infoPlist: [:],
        resources: [],
        iconPath: nil,
        entitlementsPath: nil
    )
    let withoutEnt = app.linkerSettings(isMacOS: false)
    #expect(!withoutEnt.contains("__entitlements"))

    let withEnt = app.linkerSettings(
        isMacOS: false,
        entitlementsSectionPath: #"C:\work\DemoApp.entitlements"#
    )
    #expect(withEnt.contains("-sectcreate"))
    #expect(withEnt.contains("__TEXT"))
    #expect(withEnt.contains("__entitlements"))
    #expect(withEnt.contains(#"C:\\work\\DemoApp.entitlements"#))

    let withCtrl = app.linkerSettings(
        isMacOS: false,
        entitlementsSectionPath: "/tmp/line1\nline2\tapp.entitlements"
    )
    #expect(withCtrl.contains(#"/tmp/line1\nline2\tapp.entitlements"#))
}

@Test func plannerTargetSettingOnlyMatchesExplicitLinkerEntitlementsSection() throws {
    let linkerJSON = """
    {"tool": "linker", "kind": {"unsafeFlags": ["-Xlinker", "-sectcreate", "-Xlinker", "__TEXT", "-Xlinker", "__entitlements", "-Xlinker", "/tmp/ent.plist"]}}
    """
    let swiftpmSynthesizedJSON = """
    {"tool": "linker", "kind": {"unsafeFlags": {"_0": ["-Xlinker", "-sectcreate", "-Xlinker", "__TEXT", "-Xlinker", "__entitlements", "-Xlinker", "/tmp/ent.plist"]}}}
    """
    let wlJSON = """
    {"tool": "swift", "kind": {"unsafeFlags": ["-Wl,-sectcreate,__TEXT,__entitlements,/tmp/ent.plist"]}}
    """
    let cDefineJSON = """
    {"tool": "c", "kind": {"define": "SEC=__entitlements"}}
    """
    let otherUnsafeJSON = """
    {"tool": "linker", "kind": {"unsafeFlags": {"_0": ["-Xlinker", "-rpath", "-Xlinker", "/tmp/__entitlements"]}}}
    """
    let decoder = JSONDecoder()
    #expect(try decoder.decode(PackageDump.TargetSetting.self, from: Data(linkerJSON.utf8)).mentionsEntitlementsSection)
    #expect(try decoder.decode(PackageDump.TargetSetting.self, from: Data(swiftpmSynthesizedJSON.utf8)).mentionsEntitlementsSection)
    #expect(try decoder.decode(PackageDump.TargetSetting.self, from: Data(wlJSON.utf8)).mentionsEntitlementsSection)
    #expect(!(try decoder.decode(PackageDump.TargetSetting.self, from: Data(cDefineJSON.utf8)).mentionsEntitlementsSection))
    #expect(!(try decoder.decode(PackageDump.TargetSetting.self, from: Data(otherUnsafeJSON.utf8)).mentionsEntitlementsSection))
}
