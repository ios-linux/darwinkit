import Foundation
import Testing
import XUtils
@testable import PackLib

@Test func swiftPMDirectoryUsesXDGConfigHome() throws {
    let directory = try DarwinSDK.swiftPMDirectory(
        environment: ["XDG_CONFIG_HOME": "/xdg/config"],
        homeDirectory: URL(fileURLWithPath: "/home/test")
    )

    #expect(directory.path == "/xdg/config/swiftpm")
}

@Test func swiftPMDirectoryFallsBackToHomeDirectory() throws {
    let directory = try DarwinSDK.swiftPMDirectory(
        environment: [:],
        homeDirectory: URL(fileURLWithPath: "/home/test")
    )

    #expect(directory.path == "/home/test/.swiftpm")
}

@Test func swiftPMDirectoryRejectsRelativeXDGConfigHome() {
    #expect(throws: StringError.self) {
        try DarwinSDK.swiftPMDirectory(
            environment: ["XDG_CONFIG_HOME": "relative/config"],
            homeDirectory: URL(fileURLWithPath: "/home/test")
        )
    }
}

@Test func temporaryDarwinSDKBundleUsesSwiftSDKsDirectory() throws {
    let configDirectory = FileManager.default.temporaryDirectory
        .appendingPathComponent("DarwinSDKTests-\(UUID().uuidString)", isDirectory: true)
    defer { try? FileManager.default.removeItem(at: configDirectory) }

    let environment = ["XDG_CONFIG_HOME": configDirectory.nativeFileSystemPath]
    let sdksDirectory = configDirectory.appending(path: "swiftpm/swift-sdks")
    let temporaryURL = sdksDirectory.appendingPathComponent("darwin.artifactbundle.tmp", isDirectory: true)
    let installedBundle = sdksDirectory.appending(path: "darwin.artifactbundle")
    try FileManager.default.createDirectory(at: installedBundle, withIntermediateDirectories: true)
    try FileManager.default.createDirectory(at: temporaryURL, withIntermediateDirectories: false)

    do {
        let temporaryBundle = try DarwinSDK.prepareTemporaryBundle(environment: environment)
        #expect(temporaryBundle.url == temporaryURL)
        #expect(!FileManager.default.fileExists(atPath: temporaryURL.nativeFileSystemPath))

        try FileManager.default.createDirectory(at: temporaryBundle.url, withIntermediateDirectories: false)
        #expect(DarwinSDK(bundle: temporaryBundle.url)?.version == "develop")
    }

    #expect(!FileManager.default.fileExists(atPath: temporaryURL.nativeFileSystemPath))
    #expect(FileManager.default.fileExists(atPath: installedBundle.nativeFileSystemPath))
}

// swiftlint:disable:next function_body_length
@Test func writePlatformLinkToolsetsGeneratesPerPlatformSwiftPMToolsets() throws {
    let root = FileManager.default.temporaryDirectory
        .appendingPathComponent("DarwinSDKToolsetTests-\(UUID().uuidString)", isDirectory: true)
    defer { try? FileManager.default.removeItem(at: root) }

    let staging = root.appendingPathComponent("darwin.artifactbundle.tmp", isDirectory: true)
    let installed = root.appendingPathComponent("darwin.artifactbundle", isDirectory: true)
    let iosSDKRel = "Developer/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS27.2.sdk"
    let simSDKRel = "Developer/Platforms/iPhoneSimulator.platform/Developer/SDKs/iPhoneSimulator27.2.sdk"
    let swiftResRel = "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
    let clangRel = "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/clang/17"

    try FileManager.default.createDirectory(
        at: staging.appendingPathComponent(iosSDKRel, isDirectory: true),
        withIntermediateDirectories: true
    )
    try FileManager.default.createDirectory(
        at: staging.appendingPathComponent(simSDKRel, isDirectory: true),
        withIntermediateDirectories: true
    )
    try FileManager.default.createDirectory(
        at: staging.appendingPathComponent("\(clangRel)/lib/darwin", isDirectory: true),
        withIntermediateDirectories: true
    )
    try Data("rt-ios".utf8).write(
        to: staging.appendingPathComponent("\(clangRel)/lib/darwin/libclang_rt.ios.a")
    )
    try Data("rt-sim".utf8).write(
        to: staging.appendingPathComponent("\(clangRel)/lib/darwin/libclang_rt.iossim.a")
    )

    let baseToolset: [String: Any] = [
        "schemaVersion": "1.0",
        "rootPath": "toolset/bin",
        "linker": ["path": "ld64.lld"],
        "librarian": ["path": "llvm-lib"],
        "swiftCompiler": [
            "extraCLIOptions": ["-Xfrontend", "-enable-cross-import-overlays", "-use-ld=lld"],
        ],
    ]
    try JSONSerialization.data(withJSONObject: baseToolset, options: [.prettyPrinted])
        .write(to: staging.appendingPathComponent("toolset.json"))

    let manifest: [String: Any] = [
        "schemaVersion": "4.0",
        "targetTriples": [
            "arm64-apple-ios": [
                "sdkRootPath": iosSDKRel,
                "swiftResourcesPath": swiftResRel,
                "toolsetPaths": ["toolset.json"],
            ],
            "arm64-apple-ios-simulator": [
                "sdkRootPath": simSDKRel,
                "swiftResourcesPath": swiftResRel,
                "toolsetPaths": ["toolset.json"],
            ],
            "arm64-apple-macos": [
                "sdkRootPath": "Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
                "swiftResourcesPath": swiftResRel,
                "toolsetPaths": ["toolset.json"],
            ],
        ],
    ]
    try JSONSerialization.data(withJSONObject: manifest, options: [.prettyPrinted])
        .write(to: staging.appendingPathComponent("swift-sdk.json"))

    // Run twice to confirm idempotency (no duplicate flags).
    try DarwinSDK.writePlatformLinkToolsets(in: staging, installedBundle: installed)
    try DarwinSDK.writePlatformLinkToolsets(in: staging, installedBundle: installed)

    let updatedManifest = try #require(
        try JSONSerialization.jsonObject(
            with: Data(contentsOf: staging.appendingPathComponent("swift-sdk.json"))
        ) as? [String: Any]
    )
    let triples = try #require(updatedManifest["targetTriples"] as? [String: [String: Any]])
    #expect((triples["arm64-apple-ios"]?["toolsetPaths"] as? [String]) == ["toolset-iPhoneOS.json"])
    #expect((triples["arm64-apple-ios-simulator"]?["toolsetPaths"] as? [String]) == ["toolset-iPhoneSimulator.json"])
    #expect((triples["arm64-apple-macos"]?["toolsetPaths"] as? [String]) == ["toolset.json"])

    let iosToolset = try #require(
        try JSONSerialization.jsonObject(
            with: Data(contentsOf: staging.appendingPathComponent("toolset-iPhoneOS.json"))
        ) as? [String: Any]
    )
    let iosSwift = try #require(iosToolset["swiftCompiler"] as? [String: Any])
    let iosFlags = try #require(iosSwift["extraCLIOptions"] as? [String])
    let expectedIOSSDK = installed.appendingPathComponent(iosSDKRel).nativeFileSystemPath
    let expectedClang = installed.appendingPathComponent(clangRel).nativeFileSystemPath
    #expect(iosFlags.contains("-isysroot"))
    #expect(iosFlags.contains(expectedIOSSDK))
    #expect(iosFlags.contains("-resource-dir"))
    #expect(iosFlags.contains(expectedClang))
    #expect(iosFlags.filter { $0 == "-isysroot" }.count == 1)
    #expect(iosFlags.filter { $0 == "-resource-dir" }.count == 1)

    // Creating MacOSX.sdk on disk enables toolset-MacOSX.json generation for arm64-apple-macos.
    let macSDKRel = "Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"
    try FileManager.default.createDirectory(
        at: staging.appendingPathComponent(macSDKRel),
        withIntermediateDirectories: true
    )
    try DarwinSDK.writePlatformLinkToolsets(in: staging, installedBundle: installed)
    let updatedManifest2 = try #require(
        try JSONSerialization.jsonObject(
            with: Data(contentsOf: staging.appendingPathComponent("swift-sdk.json"))
        ) as? [String: Any]
    )
    let triples2 = try #require(updatedManifest2["targetTriples"] as? [String: [String: Any]])
    #expect((triples2["arm64-apple-macos"]?["toolsetPaths"] as? [String]) == ["toolset-MacOSX.json"])
    let macToolset = try #require(
        try JSONSerialization.jsonObject(
            with: Data(contentsOf: staging.appendingPathComponent("toolset-MacOSX.json"))
        ) as? [String: Any]
    )
    let macSwift = try #require(macToolset["swiftCompiler"] as? [String: Any])
    let macFlags = try #require(macSwift["extraCLIOptions"] as? [String])
    #expect(macFlags.contains("-isysroot"))
    #expect(macFlags.contains(installed.appendingPathComponent(macSDKRel).nativeFileSystemPath))
}
