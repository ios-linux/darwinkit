import Foundation
import Testing
@testable import PackLib
@testable import XToolSupport

struct TauriBundlerTests {
    private func makeMinimalPNG(width: UInt32 = 256, height: UInt32 = 256) -> Data {
        var data = Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        // IHDR chunk length (13) + "IHDR" + width + height + 5 bytes + 4-byte CRC
        data.append(contentsOf: [0x00, 0x00, 0x00, 0x0D])
        data.append(contentsOf: "IHDR".utf8)
        var w = width.bigEndian
        var h = height.bigEndian
        withUnsafeBytes(of: &w) { data.append(contentsOf: $0) }
        withUnsafeBytes(of: &h) { data.append(contentsOf: $0) }
        data.append(contentsOf: [8, 6, 0, 0, 0, 0, 0, 0, 0])
        return data
    }

    private func makeFakeMachOBinary() -> Data {
        // Minimal 64-bit little-endian Mach-O header (MH_MAGIC_64, CPU_TYPE_ARM64, MH_EXECUTE).
        var data = Data(count: 4096)
        func le32(_ val: UInt32, at offset: Int) {
            var v = val.littleEndian
            withUnsafeBytes(of: &v) { data.replaceSubrange(offset..<(offset + 4), with: $0) }
        }
        le32(0xFEED_FACF, at: 0)   // MH_MAGIC_64
        le32(0x0100_000C, at: 4)   // CPU_TYPE_ARM64
        le32(0, at: 8)             // CPU_SUBTYPE_ARM64_ALL
        le32(2, at: 12)            // MH_EXECUTE
        le32(0, at: 16)            // ncmds
        le32(0, at: 20)            // sizeofcmds
        le32(0, at: 24)            // flags
        le32(0, at: 28)            // reserved
        return data
    }

    @Test func parsesTauriV2ConfigWithMacOSOverrideAndPackageJSONVersion() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-tauri-v2-\(UUID().uuidString)", isDirectory: true)
        let srcTauri = root.appendingPathComponent("src-tauri", isDirectory: true)
        try FileManager.default.createDirectory(at: srcTauri, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        try Data(#"{"name": "demo", "version": "2.4.1"}"#.utf8)
            .write(to: root.appendingPathComponent("package.json"))
        try Data(
            """
            {
              "productName": "Demo Desktop",
              "version": "../package.json",
              "identifier": "com.example.demo",
              "mainBinaryName": "demo-app",
              "bundle": {
                "icon": ["icons/icon.png"],
                "resources": {
                  "assets/*": "static/",
                  "config/defaults.json": "defaults.json"
                },
                "externalBin": ["binaries/helper"],
                "category": "public.app-category.developer-tools",
                "macOS": {
                  "minimumSystemVersion": "13.0",
                  "entitlements": "Entitlements.plist"
                }
              }
            }
            """.utf8
        ).write(to: srcTauri.appendingPathComponent("tauri.conf.json"))

        try Data(
            """
            {
              "bundle": {
                "macOS": {
                  "minimumSystemVersion": "14.0",
                  "frameworks": ["Frameworks/Custom.framework"],
                  "files": {
                    "Resources/extra.txt": "extra/note.txt"
                  }
                }
              }
            }
            """.utf8
        ).write(to: srcTauri.appendingPathComponent("tauri.macos.conf.json"))

        let config = try TauriConfig.load(from: root)
        #expect(config.productName == "Demo Desktop")
        #expect(config.version == "2.4.1")
        #expect(config.identifier == "com.example.demo")
        #expect(config.executableName == "demo-app")
        #expect(config.icons == ["icons/icon.png"])
        #expect(config.externalBins == ["binaries/helper"])
        #expect(config.resources.count == 2)
        #expect(config.resources.contains(TauriResourceMapping(sourcePattern: "assets/*", destinationPath: "static/")))
        #expect(config.resources.contains(TauriResourceMapping(sourcePattern: "config/defaults.json", destinationPath: "defaults.json")))
        #expect(config.category == "public.app-category.developer-tools")
        #expect(config.macOS.minimumSystemVersion == "14.0")
        #expect(config.macOS.entitlements == "Entitlements.plist")
        #expect(config.macOS.frameworks == ["Frameworks/Custom.framework"])
        #expect(config.macOS.files == ["Resources/extra.txt": "extra/note.txt"])
    }

    @Test func parsesTauriV1LegacyConfig() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-tauri-v1-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        try Data(
            """
            {
              "package": {
                "productName": "Legacy App",
                "version": "1.2.3"
              },
              "tauri": {
                "bundle": {
                  "identifier": "org.example.legacy",
                  "icon": ["icons/icon.icns"],
                  "resources": ["assets/*.txt", "../shared/schema.json"],
                  "externalBin": ["bin/sidecar"],
                  "copyright": "Copyright 2026 Example",
                  "macOS": {
                    "minimumSystemVersion": "11.0",
                    "exceptionDomain": "localhost"
                  }
                }
              }
            }
            """.utf8
        ).write(to: root.appendingPathComponent("tauri.conf.json"))

        let config = try TauriConfig.load(from: root)
        #expect(config.productName == "Legacy App")
        #expect(config.version == "1.2.3")
        #expect(config.identifier == "org.example.legacy")
        #expect(config.executableName == "Legacy App")
        #expect(config.resources == [
            TauriResourceMapping(sourcePattern: "assets/*.txt", destinationPath: nil),
            TauriResourceMapping(sourcePattern: "../shared/schema.json", destinationPath: nil),
        ])
        #expect(config.externalBins == ["bin/sidecar"])
        #expect(config.copyright == "Copyright 2026 Example")
        #expect(config.macOS.minimumSystemVersion == "11.0")
        #expect(config.macOS.exceptionDomain == "localhost")
    }

    @Test func assemblesLaunchServicesValidAppWithSidecarsResourcesCustomPlistAndUDIFDMG() async throws {
        let fm = FileManager.default
        let root = fm.temporaryDirectory
            .appendingPathComponent("xtool-tauri-bundle-\(UUID().uuidString)", isDirectory: true)
        let srcTauri = root.appendingPathComponent("src-tauri", isDirectory: true)
        try fm.createDirectory(at: srcTauri.appendingPathComponent("icons"), withIntermediateDirectories: true)
        try fm.createDirectory(at: srcTauri.appendingPathComponent("binaries"), withIntermediateDirectories: true)
        try fm.createDirectory(at: srcTauri.appendingPathComponent("assets"), withIntermediateDirectories: true)
        try fm.createDirectory(at: srcTauri.appendingPathComponent("frameworks/Sample.framework"), withIntermediateDirectories: true)
        try fm.createDirectory(at: root.appendingPathComponent("shared"), withIntermediateDirectories: true)
        try fm.createDirectory(
            at: srcTauri.appendingPathComponent("target/aarch64-apple-darwin/release"),
            withIntermediateDirectories: true
        )
        defer { try? fm.removeItem(at: root) }

        // Main binary (auto-discovered via target/aarch64-apple-darwin/release/<mainBinaryName>).
        let mainBin = srcTauri.appendingPathComponent("target/aarch64-apple-darwin/release/my-desktop")
        try makeFakeMachOBinary().write(to: mainBin)

        // Sidecar with target triple suffix.
        let sidecar = srcTauri.appendingPathComponent("binaries/worker-aarch64-apple-darwin")
        try makeFakeMachOBinary().write(to: sidecar)

        // PNG icon fallback -> should synthesize valid icon.icns.
        try makeMinimalPNG(width: 512, height: 512)
            .write(to: srcTauri.appendingPathComponent("icons/512x512.png"))

        // Resources: glob + parent-relative path.
        try Data("hello".utf8).write(to: srcTauri.appendingPathComponent("assets/a.txt"))
        try Data("world".utf8).write(to: srcTauri.appendingPathComponent("assets/b.txt"))
        try Data("{\"ok\":true}".utf8).write(to: root.appendingPathComponent("shared/config.json"))

        // Framework + extra macOS file + entitlements + custom Info.plist.
        try Data("fw".utf8).write(to: srcTauri.appendingPathComponent("frameworks/Sample.framework/Sample"))
        try Data("extra-content".utf8).write(to: srcTauri.appendingPathComponent("extra.dat"))
        try Data(
            """
            <?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>
            """.utf8
        ).write(to: srcTauri.appendingPathComponent("Entitlements.plist"))
        try Data(
            """
            <?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0"><dict><key>NSMicrophoneUsageDescription</key><string>Audio capture</string></dict></plist>
            """.utf8
        ).write(to: srcTauri.appendingPathComponent("Info.plist"))

        try Data(
            """
            {
              "productName": "My Desktop App",
              "version": "3.1.0",
              "identifier": "com.example.mydesktop",
              "mainBinaryName": "my-desktop",
              "bundle": {
                "icon": ["icons/512x512.png"],
                "resources": ["assets/*.txt", "../shared/config.json"],
                "externalBin": ["binaries/worker"],
                "macOS": {
                  "minimumSystemVersion": "13.0",
                  "frameworks": ["frameworks/Sample.framework"],
                  "files": {
                    "Resources/custom/extra.dat": "extra.dat"
                  },
                  "entitlements": "Entitlements.plist"
                }
              }
            }
            """.utf8
        ).write(to: srcTauri.appendingPathComponent("tauri.conf.json"))

        let config = try TauriConfig.load(from: root)
        let outputDir = root.appendingPathComponent("out", isDirectory: true)
        let result = try TauriBundler().bundle(
            config: config,
            options: .init(
                targetTriple: "aarch64-apple-darwin",
                configuration: "release",
                outputDirectory: outputDir
            )
        )

        #expect(result.appBundleURL.lastPathComponent == "My Desktop App.app")
        #expect(result.executableURL.lastPathComponent == "my-desktop")
        #expect(fm.fileExists(atPath: result.executableURL.path))
        #expect(fm.isExecutableFile(atPath: result.executableURL.path))

        // Sidecar triple stripped into Contents/MacOS/worker and marked executable.
        #expect(result.bundledSidecars == ["worker"])
        let bundledSidecar = result.appBundleURL.appendingPathComponent("Contents/MacOS/worker")
        #expect(fm.fileExists(atPath: bundledSidecar.path))
        #expect(fm.isExecutableFile(atPath: bundledSidecar.path))

        // PkgInfo is exact 8-byte "APPL????".
        let pkgInfo = try Data(contentsOf: result.pkgInfoURL)
        #expect(pkgInfo == Data("APPL????".utf8))

        // Synthesized icon.icns has valid "icns" magic and "ic09" chunk.
        let icnsURL = result.appBundleURL.appendingPathComponent("Contents/Resources/icon.icns")
        let icnsData = try Data(contentsOf: icnsURL)
        #expect(icnsData.prefix(4) == Data("icns".utf8))
        #expect(icnsData.subdata(in: 8..<12) == Data("ic09".utf8))

        // Resources & parent-relative _up_ normalization & macOS.files & frameworks.
        #expect(result.bundledResourcesCount == 3)
        #expect(fm.fileExists(atPath: result.appBundleURL.appendingPathComponent("Contents/Resources/assets/a.txt").path))
        #expect(fm.fileExists(atPath: result.appBundleURL.appendingPathComponent("Contents/Resources/assets/b.txt").path))
        #expect(fm.fileExists(atPath: result.appBundleURL.appendingPathComponent("Contents/Resources/_up_/shared/config.json").path))
        #expect(fm.fileExists(atPath: result.appBundleURL.appendingPathComponent("Contents/Resources/custom/extra.dat").path))
        #expect(result.bundledFrameworks == ["Sample.framework"])
        #expect(fm.fileExists(atPath: result.appBundleURL.appendingPathComponent("Contents/Frameworks/Sample.framework/Sample").path))
        #expect(result.entitlementsURL?.lastPathComponent == "Entitlements.plist")

        // Info.plist contains required LaunchServices keys + merged custom Info.plist key.
        let plistRaw = try Data(contentsOf: result.infoPlistURL)
        let decoded = try PropertyListSerialization.propertyList(from: plistRaw, options: [], format: nil) as? [String: Any]
        #expect(decoded?["CFBundleExecutable"] as? String == "my-desktop")
        #expect(decoded?["CFBundleIdentifier"] as? String == "com.example.mydesktop")
        #expect(decoded?["CFBundleName"] as? String == "My Desktop App")
        #expect(decoded?["CFBundlePackageType"] as? String == "APPL")
        #expect(decoded?["CFBundleShortVersionString"] as? String == "3.1.0")
        #expect(decoded?["CFBundleIconFile"] as? String == "icon.icns")
        #expect(decoded?["LSMinimumSystemVersion"] as? String == "13.0")
        #expect(decoded?["NSMicrophoneUsageDescription"] as? String == "Audio capture")

        // Verify SignCommand resolves the assembled macOS .app executable cleanly.
        #expect(SignCommand.resolveVerificationTarget(for: result.appBundleURL) == result.executableURL)

        // Verify UDIF wrapping produces a valid koly trailer.
        let fakeRaw = root.appendingPathComponent("raw.img")
        try Data(repeating: 0x42, count: 4096).write(to: fakeRaw)
        let dmgURL = outputDir.appendingPathComponent("My Desktop App.dmg")
        try DMGPackager.wrapRawImageAsUDIF(rawImageURL: fakeRaw, outputDMGURL: dmgURL)
        let dmgData = try Data(contentsOf: dmgURL)
        #expect(dmgData.count > 512)
        #expect(dmgData.subdata(in: (dmgData.count - 512)..<(dmgData.count - 508)) == Data("koly".utf8))
    }

    @Test func multiBinCargoProjectPrefersPackageMainAndExplicitBinaryName() throws {
        let fm = FileManager.default
        let root = fm.temporaryDirectory
            .appendingPathComponent("xtool-tauri-multibin-\(UUID().uuidString)", isDirectory: true)
        let srcTauri = root.appendingPathComponent("src-tauri", isDirectory: true)
        let srcDir = srcTauri.appendingPathComponent("src", isDirectory: true)
        let targetDir = srcTauri.appendingPathComponent("target/aarch64-apple-darwin/debug", isDirectory: true)
        try fm.createDirectory(at: srcDir, withIntermediateDirectories: true)
        try fm.createDirectory(at: targetDir, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: root) }

        try Data("fn main() {}\n".utf8).write(to: srcDir.appendingPathComponent("main.rs"))
        try Data(
            """
            [package]
            name = "desktop-suite"
            version = "1.0.0"

            [[bin]]
            name = "helper-setup-cli"
            path = "src/bin/helper.rs"
            """.utf8
        ).write(to: srcTauri.appendingPathComponent("Cargo.toml"))
        try Data(
            """
            {
              "productName": "Desktop Suite",
              "version": "1.0.0",
              "identifier": "com.example.desktopsuite"
            }
            """.utf8
        ).write(to: srcTauri.appendingPathComponent("tauri.conf.json"))

        let mainBin = targetDir.appendingPathComponent("desktop-suite")
        let customBin = targetDir.appendingPathComponent("custom-binary-name")
        try makeFakeMachOBinary().write(to: mainBin)
        try makeFakeMachOBinary().write(to: customBin)

        // 1. Auto-discovery ignores helper [[bin]] when src/main.rs exists.
        let config = try TauriConfig.load(from: root)
        #expect(config.hasExplicitMainBinaryName == false)
        #expect(config.executableName == "desktop-suite")

        let autoResult = try TauriBundler().bundle(
            config: config,
            options: .init(
                targetTriple: "aarch64-apple-darwin",
                configuration: "debug",
                outputDirectory: root.appendingPathComponent("out-auto", isDirectory: true)
            )
        )
        #expect(autoResult.executableURL.lastPathComponent == "desktop-suite")
        let autoPlist = try PropertyListSerialization.propertyList(
            from: Data(contentsOf: autoResult.infoPlistURL),
            options: [],
            format: nil
        ) as? [String: Any]
        #expect(autoPlist?["CFBundleExecutable"] as? String == "desktop-suite")

        // 2. Explicit --binary sets executable name when tauri.conf.json has no mainBinaryName.
        let explicitBinResult = try TauriBundler().bundle(
            config: config,
            options: .init(
                targetTriple: "aarch64-apple-darwin",
                configuration: "debug",
                binaryURL: customBin,
                outputDirectory: root.appendingPathComponent("out-explicit", isDirectory: true)
            )
        )
        #expect(explicitBinResult.executableURL.lastPathComponent == "custom-binary-name")
        let explicitPlist = try PropertyListSerialization.propertyList(
            from: Data(contentsOf: explicitBinResult.infoPlistURL),
            options: [],
            format: nil
        ) as? [String: Any]
        #expect(explicitPlist?["CFBundleExecutable"] as? String == "custom-binary-name")

        // 3. Explicit mainBinaryName in tauri.conf.json overrides --binary filename.
        try Data(
            """
            {
              "productName": "Desktop Suite",
              "version": "1.0.0",
              "identifier": "com.example.desktopsuite",
              "mainBinaryName": "pinned-main-bin"
            }
            """.utf8
        ).write(to: srcTauri.appendingPathComponent("tauri.conf.json"))
        let pinnedConfig = try TauriConfig.load(from: root)
        #expect(pinnedConfig.hasExplicitMainBinaryName == true)
        let pinnedResult = try TauriBundler().bundle(
            config: pinnedConfig,
            options: .init(
                targetTriple: "aarch64-apple-darwin",
                configuration: "debug",
                binaryURL: customBin,
                outputDirectory: root.appendingPathComponent("out-pinned", isDirectory: true)
            )
        )
        #expect(pinnedResult.executableURL.lastPathComponent == "pinned-main-bin")
        let pinnedPlist = try PropertyListSerialization.propertyList(
            from: Data(contentsOf: pinnedResult.infoPlistURL),
            options: [],
            format: nil
        ) as? [String: Any]
        #expect(pinnedPlist?["CFBundleExecutable"] as? String == "pinned-main-bin")
    }
}
