import Foundation
import Testing
@testable import PackLib
import XUtils

@Suite("BuildSettings, Packer & DMGPackager")
struct BuildSettingsTests {
    @Test func normalizeSwiftSDKTripleStripsVersionDigits() {
        #expect(BuildSettings.normalizeSwiftSDKTriple("arm64-apple-ios17.0") == "arm64-apple-ios")
        #expect(BuildSettings.normalizeSwiftSDKTriple("arm64-apple-ios18.2-simulator") == "arm64-apple-ios-simulator")
        #expect(BuildSettings.normalizeSwiftSDKTriple("x86_64-apple-ios17.0-simulator") == "x86_64-apple-ios-simulator")
        #expect(BuildSettings.normalizeSwiftSDKTriple("arm64-apple-macosx14.0") == "arm64-apple-macosx")
        #expect(BuildSettings.normalizeSwiftSDKTriple("arm64-apple-ios") == "arm64-apple-ios")
    }

    @Test func appleBuildDestinationResolvesMacOSAndIOSPlatforms() throws {
        let macArm = try AppleBuildDestination.resolve(triple: "arm64-apple-macos", minimumOS: "14.0")
        #expect(macArm.platform == .macos)
        #expect(macArm.platform.sdkDirPlatform == "MacOSX")
        #expect(macArm.platform.toolchainPlatformDir == "macosx")
        #expect(macArm.platform.clangRuntimeSuffix == "osx")
        #expect(macArm.clangTriple == "arm64-apple-macos14.0")
        #expect(macArm.konanTarget == "macos_arm64")
        #expect(!macArm.isSimulator)

        let simX64 = try AppleBuildDestination.resolve(triple: "x86_64-apple-ios-simulator", minimumOS: "17.0")
        #expect(simX64.platform == .iosSimulator)
        #expect(simX64.isSimulator)
        #expect(simX64.clangTriple == "x86_64-apple-ios17.0-simulator")
    }

    @Test func packerPreservesBuilderMtimesPrunesStaleArtifactsAndSupportsMacOS() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-packer-inc-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let pkgDir = root.appendingPathComponent(".xtool-tmp", isDirectory: true)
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
        let ext = Plan.Product(
            type: .appExtension,
            product: "DemoWidget",
            deploymentTarget: "17.0",
            bundleID: "com.example.demo.widget",
            infoPlist: [:],
            resources: [],
            iconPath: nil,
            entitlementsPath: nil
        )
        let planWithExt = Plan(app: app, extensions: [ext])

        // 1. Simulator staging creates Package.swift, stub.c, and simulator .entitlements.
        let noPackages = root.appendingPathComponent("NoPackages", isDirectory: true)
        try Packer.stageBuilderPackage(in: pkgDir, plan: planWithExt, triple: "arm64-apple-ios-simulator", packagesSourceURL: noPackages)
        let pkgSwift = pkgDir.appendingPathComponent("Package.swift")
        let stubC = pkgDir.appendingPathComponent("Sources/\(app.targetName)/stub.c")
        let entFile = pkgDir.appendingPathComponent("\(app.targetName).entitlements")
        #expect(FileManager.default.fileExists(atPath: entFile.nativeFileSystemPath))
        #expect(FileManager.default.fileExists(atPath: pkgDir.appendingPathComponent("Sources/\(ext.targetName)/stub.c").nativeFileSystemPath))

        // Backdate mtime to a whole-second past timestamp and read back filesystem-truncated mtime
        // to prove identical rebuild skips rewriting.
        let past = Date(timeIntervalSince1970: floor(Date().timeIntervalSince1970) - 120)
        try FileManager.default.setAttributes([.modificationDate: past], ofItemAtPath: pkgSwift.nativeFileSystemPath)
        try FileManager.default.setAttributes([.modificationDate: past], ofItemAtPath: stubC.nativeFileSystemPath)
        let pkgMtimeBefore = try #require(
            try FileManager.default.attributesOfItem(atPath: pkgSwift.nativeFileSystemPath)[.modificationDate] as? Date
        )
        let stubMtimeBefore = try #require(
            try FileManager.default.attributesOfItem(atPath: stubC.nativeFileSystemPath)[.modificationDate] as? Date
        )
        try Packer.stageBuilderPackage(in: pkgDir, plan: planWithExt, triple: "arm64-apple-ios-simulator", packagesSourceURL: noPackages)
        let mtimeAfter = try FileManager.default.attributesOfItem(atPath: pkgSwift.nativeFileSystemPath)[.modificationDate] as? Date
        let stubMtimeAfter = try FileManager.default.attributesOfItem(atPath: stubC.nativeFileSystemPath)[.modificationDate] as? Date
        #expect(mtimeAfter == pkgMtimeBefore)
        #expect(stubMtimeAfter == stubMtimeBefore)

        // 2. Switching to device & removing extension prunes stale .entitlements and stale Sources/<ext>.
        let planAppOnly = Plan(app: app, extensions: [])
        try Packer.stageBuilderPackage(in: pkgDir, plan: planAppOnly, triple: "arm64-apple-ios", packagesSourceURL: noPackages)
        #expect(!FileManager.default.fileExists(atPath: entFile.nativeFileSystemPath))
        #expect(!FileManager.default.fileExists(atPath: pkgDir.appendingPathComponent("Sources/\(ext.targetName)").nativeFileSystemPath))

        // 3. macOS triple emits `.macOS("14.0")` platform clause instead of `.iOS(...)`.
        let macApp = Plan.Product(
            type: .application,
            product: "MacDemo",
            deploymentTarget: "14.0",
            bundleID: "com.example.macdemo",
            infoPlist: [:],
            resources: [],
            iconPath: nil,
            entitlementsPath: nil
        )
        try Packer.stageBuilderPackage(in: pkgDir, plan: Plan(app: macApp, extensions: []), triple: "arm64-apple-macosx14.0", packagesSourceURL: noPackages)
        let manifest = try String(contentsOf: pkgSwift, encoding: .utf8)
        #expect(manifest.contains(".macOS(\"14.0\")"))
        #expect(!manifest.contains(".iOS("))
    }

    @Test func normalizeInfoPlistOmitsArm64CapabilityOnSimulator() {
        let base: [String: Sendable] = [
            "CFBundleExecutable": "SimApp",
            "CFBundleIdentifier": "com.example.sim",
            "MinimumOSVersion": "17.0",
        ]
        let simX64 = Packer.normalizeInfoPlist(
            base,
            productType: .application,
            triple: "x86_64-apple-ios-simulator",
            iconPath: nil
        )
        #expect(simX64["CFBundleSupportedPlatforms"] as? [String] == ["iPhoneSimulator"])
        #expect(simX64["UIRequiredDeviceCapabilities"] == nil)

        let simArm64 = Packer.normalizeInfoPlist(
            base,
            productType: .application,
            triple: "arm64-apple-ios-simulator",
            iconPath: nil
        )
        #expect(simArm64["CFBundleSupportedPlatforms"] as? [String] == ["iPhoneSimulator"])
        #expect(simArm64["UIRequiredDeviceCapabilities"] == nil)
    }
}
