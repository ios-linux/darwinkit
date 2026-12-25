import Foundation
@testable import PackLib
import Testing

@Suite("XCFramework, BinaryTarget, Autolinking, & LTO dSYM (darwinkit#42/#43)")
struct XCFrameworkAndLTOTests {
    @Test func schemaV2AcceptsXCFrameworkDiscoveryBinaryTargetsAndLTO() throws {
        let yaml = """
        version: 2
        bundleID: com.example.multi
        product: MultiSDKApp
        xcframeworkDir: Vendor/XCFrameworks
        xcframeworkDirs:
          - ThirdParty/**/*.xcframework
        xcframeworks:
          - Extra/Custom.xcframework
        packageSwiftPath: Package.swift
        resolveBinaryTargets: true
        host:
          sources:
            - Sources/App.swift
          emitDSYM: true
          lto: thin
        """
        let schema = try PackSchema(yamlData: Data(yaml.utf8))
        #expect(schema.xcframeworkDir == "Vendor/XCFrameworks")
        #expect(schema.xcframeworkDirs == ["ThirdParty/**/*.xcframework"])
        #expect(schema.xcframeworks == ["Extra/Custom.xcframework"])
        #expect(schema.packageSwiftPath == "Package.swift")
        #expect(schema.resolveBinaryTargets == true)
        #expect(schema.host?.lto == "thin")
        #expect(schema.host?.emitDSYM == true)
    }

    @Test func schemaV2RejectsInvalidLTOAndV1RejectsXCFrameworkDir() {
        let badLTO = """
        version: 2
        bundleID: com.example.bad
        product: BadApp
        host:
          sources: [App.swift]
          lto: invalid-mode
        """
        #expect(throws: Error.self) {
            _ = try PackSchema(yamlData: Data(badLTO.utf8))
        }

        let v1Bad = """
        version: 1
        bundleID: com.example.bad
        xcframeworkDir: Vendor
        """
        #expect(throws: Error.self) {
            _ = try PackSchema(yamlData: Data(v1Bad.utf8))
        }
    }

    @Test func moduleMapParserExtractsFrameworksAndLibrariesIgnoringComments() {
        let map = """
        // link framework "IgnoredCommentFramework"
        /*
          link framework "BlockCommented"
          link "ignored_lib"
        */
        framework module FirebaseCore {
            umbrella header "FirebaseCore.h"
            export *
            link framework "StoreKit"
            link framework "SystemConfiguration"
            link "z"
            link "sqlite3"
            link "c++"
        }
        """
        let hints = MachOAutolinkInspector.parseModuleMapContents(map)
        #expect(hints.linkedFrameworks == ["StoreKit", "SystemConfiguration"])
        #expect(hints.linkedLibraries == ["z", "sqlite3", "c++"])
    }

    @Test func machOArchiveInspectorExtractsLinkerOptionsObjCCategoriesAndBitcode() {
        let macho = makeSyntheticMachO64(
            linkerOptions: [["-framework", "Security"], ["-lz"], ["-l", "c++"]],
            sectionName: "__objc_catlist",
            segmentName: "__DATA_CONST"
        )
        let bitcode = Data([0x42, 0x43, 0xC0, 0xDE, 0x00, 0x00, 0x00, 0x00])
        let archive = makeSyntheticBSDArchive(members: [
            ("__.SYMDEF SORTED", Data(repeating: 0, count: 16)),
            ("FirebaseCategoryImpl.o", macho),
            ("LTOObject.o", bitcode),
        ])

        let hints = MachOAutolinkInspector.inspectBinaryData(archive)
        #expect(hints.linkedFrameworks == ["Security"])
        #expect(hints.linkedLibraries == ["z", "c++"])
        #expect(hints.containsObjCMetadata == true)
        #expect(hints.containsBitcode == true)
    }

    @Test func fatArchitecturesDetectsUniversalSlices() {
        let thinArm = makeSyntheticMachO64(linkerOptions: [], sectionName: "__text", segmentName: "__TEXT")
        let thinX64 = makeSyntheticMachO64(linkerOptions: [], sectionName: "__text", segmentName: "__TEXT")
        var fat = Data()
        appendBE32(&fat, 0xCAFE_BABE)
        appendBE32(&fat, 2)
        let off1 = UInt32(8 + 40)
        let off2 = off1 + UInt32(thinArm.count)
        // Slice 1: arm64 (0x0100000C)
        appendBE32(&fat, 0x0100_000C)
        appendBE32(&fat, 0)
        appendBE32(&fat, off1)
        appendBE32(&fat, UInt32(thinArm.count))
        appendBE32(&fat, 0)
        // Slice 2: x86_64 (0x01000007)
        appendBE32(&fat, 0x0100_0007)
        appendBE32(&fat, 3)
        appendBE32(&fat, off2)
        appendBE32(&fat, UInt32(thinX64.count))
        appendBE32(&fat, 0)
        fat.append(thinArm)
        fat.append(thinX64)

        let archs = MachOAutolinkInspector.fatArchitectures(in: fat)
        #expect(archs == ["arm64", "x86_64"])
    }

    @Test func binaryTargetParserHandlesMultilineCommentsAndPathTargets() {
        let pkgSwift = """
        // swift-tools-version: 6.0
        import PackageDescription
        let package = Package(
            name: "Demo",
            targets: [
                // .binaryTarget(name: "CommentedOut", url: "https://example.com/a.zip", checksum: "00")
                .binaryTarget(
                    name: "FirebaseAnalytics",
                    url: "https://example.com/FirebaseAnalytics.xcframework.zip",
                    checksum: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                ),
                .binaryTarget(name: "LocalSDK", path: "Vendor/LocalSDK.xcframework")
            ]
        )
        """
        let parsed = BinaryTargetResolver.parseBinaryTargets(fromSource: pkgSwift)
        #expect(parsed.count == 2)
        #expect(parsed[0] == SwiftPMBinaryTarget(
            name: "FirebaseAnalytics",
            url: "https://example.com/FirebaseAnalytics.xcframework.zip",
            checksum: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ))
        #expect(parsed[1] == SwiftPMBinaryTarget(
            name: "LocalSDK",
            path: "Vendor/LocalSDK.xcframework"
        ))
    }

    @Test func binaryTargetArchiveEntryGuardRejectsZipSlip() {
        #expect(throws: Error.self) {
            try BinaryTargetResolver.validateArchiveEntries("Foo.xcframework/Info.plist\n../../evil.txt\n")
        }
        #expect(throws: Error.self) {
            try BinaryTargetResolver.validateArchiveEntries("/etc/passwd\n")
        }
        #expect(throws: Error.self) {
            try BinaryTargetResolver.validateArchiveEntries("C:/Windows/evil.dll\n")
        }
        #expect(throws: Error.self) {
            try BinaryTargetResolver.validateArchiveModeListing("lrwxrwxrwx  3.0 unx        7 tx defN 26-Dec-16 09:00 a -> /tmp\n")
        }
        #expect(throws: Error.self) {
            try BinaryTargetResolver.validateArchiveModeListing("lrwxrwxrwx  3.0 unx       16 tx defN 26-Dec-16 09:00 Foo/bar -> ../../etc/passwd\n")
        }
        #expect(throws: Error.self) {
            try BinaryTargetResolver.validateArchiveModeListing("lrwxrwxrwx  3.0 unx        4 tx stor 26-Dec-16 09:00 a\n")
        }
        #expect(throws: Never.self) {
            try BinaryTargetResolver.validateArchiveModeListing("""
            drwxr-xr-x  0 0      0           0 Dec 16 09:00 Foo.xcframework/macos-arm64/Foo.framework/Versions/A/
            lrwxrwxrwx  0 0      0           0 Dec 16 09:00 Foo.xcframework/macos-arm64/Foo.framework/Versions/Current -> A
            lrwxrwxrwx  0 0      0           0 Dec 16 09:00 Foo.xcframework/macos-arm64/Foo.framework/Headers -> Versions/Current/Headers
            lrwxrwxrwx  0 0      0           0 Dec 16 09:00 Foo.xcframework/macos-arm64/Foo.framework/Foo -> Versions/Current/Foo
            """)
        }
        #expect(throws: Never.self) {
            try BinaryTargetResolver.validateArchiveSymlinks(
                entries: [
                    "Foo.xcframework/Info.plist",
                    "Foo.xcframework/ios-arm64/Foo.framework/Foo",
                    "Foo.xcframework/macos-arm64/Foo.framework/Versions/A/Foo",
                    "Foo.xcframework/macos-arm64/Foo.framework/Versions/A/Headers/Foo.h",
                    "Foo.xcframework/macos-arm64/Foo.framework/Versions/Current",
                    "Foo.xcframework/macos-arm64/Foo.framework/Headers",
                    "Foo.xcframework/macos-arm64/Foo.framework/Foo",
                ],
                symlinks: [
                    (path: "Foo.xcframework/macos-arm64/Foo.framework/Versions/Current", target: "A"),
                    (path: "Foo.xcframework/macos-arm64/Foo.framework/Headers", target: "Versions/Current/Headers"),
                    (path: "Foo.xcframework/macos-arm64/Foo.framework/Foo", target: "Versions/Current/Foo"),
                ]
            )
        }
        #expect(throws: Error.self) {
            // Entry writing through an archive symlink must be rejected.
            try BinaryTargetResolver.validateArchiveSymlinks(
                entries: ["a", "a/evil.txt"],
                symlinks: [(path: "a", target: "sub")]
            )
        }
        #expect(throws: Error.self) {
            // Symlink cycle must be rejected.
            try BinaryTargetResolver.validateArchiveSymlinks(
                entries: ["a", "b"],
                symlinks: [(path: "a", target: "b"), (path: "b", target: "a")]
            )
        }
        #expect(throws: Error.self) {
            // Multi-hop directory symlink escaping archive root must be rejected.
            try BinaryTargetResolver.validateArchiveSymlinks(
                entries: ["sub/up", "sub/esc"],
                symlinks: [(path: "sub/up", target: ".."), (path: "sub/esc", target: "up/..")]
            )
        }
        #expect(throws: Error.self) {
            // Dot-segment / double-slash symlink root escape & traversal bypass must be rejected.
            try BinaryTargetResolver.validateArchiveSymlinks(
                entries: ["././././a", "a/pwned"],
                symlinks: [(path: "././././a", target: "../../../../etc")]
            )
        }
        #expect(throws: Error.self) {
            // Traversal through symlink with leading ./ or // must be rejected.
            try BinaryTargetResolver.validateArchiveSymlinks(
                entries: ["a", "./a/evil.txt"],
                symlinks: [(path: "a", target: "sub")]
            )
        }
        #expect(throws: Error.self) {
            // Case-insensitive symlink collision / traversal bypass must be rejected.
            try BinaryTargetResolver.validateArchiveSymlinks(
                entries: ["A", "a/evil.txt"],
                symlinks: [(path: "A", target: "sub")]
            )
        }
        #expect(throws: Error.self) {
            // Duplicate regular file + symlink entry must be rejected.
            try BinaryTargetResolver.validateArchiveSymlinks(
                entries: ["a", "a"],
                symlinks: [(path: "a", target: "sub")]
            )
        }
        #expect(throws: Error.self) {
            // Ambiguous double " -> " in mode listing must be rejected.
            try BinaryTargetResolver.validateArchiveModeListing("lrwxrwxrwx  3.0 unx       16 tx defN 26-Dec-16 09:00 Foo -> safe -> ../../etc/passwd\n")
        }
        #expect(throws: Never.self) {
            try BinaryTargetResolver.validateArchiveEntries("Foo.xcframework/Info.plist\nFoo.xcframework/ios-arm64/Foo.framework/Foo\n")
        }
    }

    @Test func extractZipSafelyAllowsMacOSFrameworkSymlinksAndBlocksZipSlip() async throws {
        let fm = FileManager.default
        let root = fm.temporaryDirectory.appendingPathComponent("xtool-zip-test-\(UUID().uuidString)", isDirectory: true)
        try fm.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: root) }

        func appendLE16(_ d: inout Data, _ v: UInt16) {
            d.append(UInt8(v & 0xFF)); d.append(UInt8((v >> 8) & 0xFF))
        }
        func appendLE32(_ d: inout Data, _ v: UInt32) {
            d.append(UInt8(v & 0xFF)); d.append(UInt8((v >> 8) & 0xFF))
            d.append(UInt8((v >> 16) & 0xFF)); d.append(UInt8((v >> 24) & 0xFF))
        }
        func crc32(_ data: Data) -> UInt32 {
            var crc: UInt32 = 0xFFFF_FFFF
            for b in data {
                crc ^= UInt32(b)
                for _ in 0..<8 {
                    crc = (crc & 1) != 0 ? (crc >> 1) ^ 0xEDB8_8320 : (crc >> 1)
                }
            }
            return ~crc
        }
        func makeStoredZip(_ entries: [(name: String, body: Data, unixMode: UInt16)], comment: String = "") -> Data {
            var out = Data()
            var cd = Data()
            for e in entries {
                let nameData = Data(e.name.utf8)
                let c = crc32(e.body)
                let lfhOffset = UInt32(out.count)
                appendLE32(&out, 0x0403_4B50)
                appendLE16(&out, 20)
                appendLE16(&out, 0)
                appendLE16(&out, 0)
                appendLE16(&out, 0)
                appendLE16(&out, 0)
                appendLE32(&out, c)
                appendLE32(&out, UInt32(e.body.count))
                appendLE32(&out, UInt32(e.body.count))
                appendLE16(&out, UInt16(nameData.count))
                appendLE16(&out, 0)
                out.append(nameData)
                out.append(e.body)

                appendLE32(&cd, 0x0201_4B50)
                appendLE16(&cd, (3 << 8) | 20) // Unix creator
                appendLE16(&cd, 20)
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE32(&cd, c)
                appendLE32(&cd, UInt32(e.body.count))
                appendLE32(&cd, UInt32(e.body.count))
                appendLE16(&cd, UInt16(nameData.count))
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE32(&cd, UInt32(e.unixMode) << 16)
                appendLE32(&cd, lfhOffset)
                cd.append(nameData)
            }
            let cdOffset = UInt32(out.count)
            out.append(cd)
            let commentData = Data(comment.utf8)
            appendLE32(&out, 0x0605_4B50)
            appendLE16(&out, 0)
            appendLE16(&out, 0)
            appendLE16(&out, UInt16(entries.count))
            appendLE16(&out, UInt16(entries.count))
            appendLE32(&out, UInt32(cd.count))
            appendLE32(&out, cdOffset)
            appendLE16(&out, UInt16(commentData.count))
            out.append(commentData)
            return out
        }

        // 1. Valid multi-platform XCFramework zip with versioned macOS .framework symlinks + archive comment.
        let goodZip = root.appendingPathComponent("good.xcframework.zip")
        try makeStoredZip([
            ("Foo.xcframework/Info.plist", Data("<plist/>".utf8), 0o100644),
            ("Foo.xcframework/ios-arm64/Foo.framework/Foo", Data("bin".utf8), 0o100755),
            ("Foo.xcframework/macos-arm64/Foo.framework/Versions/A/Foo", Data("macbin".utf8), 0o100755),
            ("Foo.xcframework/macos-arm64/Foo.framework/Versions/A/Headers/Foo.h", Data("// h\n".utf8), 0o100644),
            ("Foo.xcframework/macos-arm64/Foo.framework/Versions/Current", Data("A".utf8), 0o120777),
            ("Foo.xcframework/macos-arm64/Foo.framework/Headers", Data("Versions/Current/Headers".utf8), 0o120777),
            ("Foo.xcframework/macos-arm64/Foo.framework/Foo", Data("Versions/Current/Foo".utf8), 0o120777),
        ], comment: "-rw-r--r-- fake comment line\n").write(to: goodZip)
        let goodDest = root.appendingPathComponent("good-out", isDirectory: true)
        try fm.createDirectory(at: goodDest, withIntermediateDirectories: true)
        try await BinaryTargetResolver.extractZipSafely(archive: goodZip, to: goodDest)
        #expect(fm.fileExists(atPath: goodDest.appendingPathComponent("Foo.xcframework/ios-arm64/Foo.framework/Foo").path))

        // 2. Malicious dot-prefixed escaping symlink + file write must be blocked BEFORE extraction.
        let evilZip = root.appendingPathComponent("evil.zip")
        try makeStoredZip([
            ("././a", Data("../../etc".utf8), 0o120777),
            ("a/pwned", Data("x".utf8), 0o100644),
        ]).write(to: evilZip)
        let evilDest = root.appendingPathComponent("evil-out", isDirectory: true)
        try fm.createDirectory(at: evilDest, withIntermediateDirectories: true)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: evilZip, to: evilDest)
        }

        // 3. Duplicate regular file + symlink entry spoofing must be blocked.
        let dupZip = root.appendingPathComponent("dup.zip")
        try makeStoredZip([
            ("a", Data("safe/".utf8), 0o100644),
            ("a", Data("/tmp".utf8), 0o120777),
        ]).write(to: dupZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: dupZip, to: evilDest)
        }

        // 4. Non-ZIP file renamed to .zip must be blocked.
        let nonZip = root.appendingPathComponent("fake.zip")
        try Data("not a zip archive at all! padding bytes here".utf8).write(to: nonZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: nonZip, to: evilDest)
        }

        // 5. Non-Unix/macOS hostOS (e.g. BeOS = 16) escaping symlink must still be detected and blocked.
        func makeCustomZip(
            _ entries: [(name: String, body: Data, unixMode: UInt16, hostOS: UInt8, lfhMethod: UInt16, cdMethod: UInt16, cdExtra: Data)],
            overrideTotalEntries: UInt16? = nil,
            padBeforeEocd: Int = 0
        ) -> Data {
            var out = Data()
            var cd = Data()
            for e in entries {
                let nameData = Data(e.name.utf8)
                let c = crc32(e.body)
                let lfhOffset = UInt32(out.count)
                appendLE32(&out, 0x0403_4B50)
                appendLE16(&out, 20)
                appendLE16(&out, 0)
                appendLE16(&out, e.lfhMethod)
                appendLE16(&out, 0)
                appendLE16(&out, 0)
                appendLE32(&out, c)
                appendLE32(&out, UInt32(e.body.count))
                appendLE32(&out, UInt32(e.body.count))
                appendLE16(&out, UInt16(nameData.count))
                appendLE16(&out, 0)
                out.append(nameData)
                out.append(e.body)

                appendLE32(&cd, 0x0201_4B50)
                appendLE16(&cd, (UInt16(e.hostOS) << 8) | 20)
                appendLE16(&cd, 20)
                appendLE16(&cd, 0)
                appendLE16(&cd, e.cdMethod)
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE32(&cd, c)
                appendLE32(&cd, UInt32(e.body.count))
                appendLE32(&cd, UInt32(e.body.count))
                appendLE16(&cd, UInt16(nameData.count))
                appendLE16(&cd, UInt16(e.cdExtra.count))
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE16(&cd, 0)
                appendLE32(&cd, UInt32(e.unixMode) << 16)
                appendLE32(&cd, lfhOffset)
                cd.append(nameData)
                cd.append(e.cdExtra)
            }
            let cdOffset = UInt32(out.count)
            out.append(cd)
            if padBeforeEocd > 0 {
                out.append(Data(repeating: 0, count: padBeforeEocd))
            }
            let count = overrideTotalEntries ?? UInt16(entries.count)
            appendLE32(&out, 0x0605_4B50)
            appendLE16(&out, 0)
            appendLE16(&out, 0)
            appendLE16(&out, count)
            appendLE16(&out, count)
            appendLE32(&out, UInt32(cd.count))
            appendLE32(&out, cdOffset)
            appendLE16(&out, 0)
            return out
        }

        let beosZip = root.appendingPathComponent("beos-symlink.zip")
        try makeCustomZip([
            ("a", Data("/tmp".utf8), 0o120777, 16, 0, 0, Data()),
        ]).write(to: beosZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: beosZip, to: evilDest)
        }

        // 6. Trailing Central Directory records beyond totalEntries must be rejected.
        let trailingCdZip = root.appendingPathComponent("trailing-cd.zip")
        try makeCustomZip([
            ("benign.txt", Data("ok".utf8), 0o100644, 3, 0, 0, Data()),
            ("a", Data("/tmp".utf8), 0o120777, 3, 0, 0, Data()),
        ], overrideTotalEntries: 1).write(to: trailingCdZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: trailingCdZip, to: evilDest)
        }

        // 7. Non-adjacent CD -> EOCD gap (G.extra_bytes offset shift) must be rejected.
        let gapZip = root.appendingPathComponent("cd-gap.zip")
        try makeCustomZip([
            ("benign.txt", Data("ok".utf8), 0o100644, 3, 0, 0, Data()),
        ], padBeforeEocd: 16).write(to: gapZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: gapZip, to: evilDest)
        }

        // 8. Info-ZIP 0x7075 Unicode Path Extra Field overriding entry name must be rejected.
        var upExtra = Data()
        let fakeName = Data("a".utf8)
        appendLE16(&upExtra, 0x7075)
        appendLE16(&upExtra, UInt16(5 + fakeName.count))
        upExtra.append(1)
        appendLE32(&upExtra, crc32(Data("x/y/z/a".utf8)))
        upExtra.append(fakeName)
        let upZip = root.appendingPathComponent("up-override.zip")
        try makeCustomZip([
            ("x/y/z/a", Data("../../../tmp".utf8), 0o120777, 3, 0, 0, upExtra),
        ]).write(to: upZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: upZip, to: evilDest)
        }

        // 9. LFH vs CD compression method mismatch on symlink must be rejected.
        let methodMismatchZip = root.appendingPathComponent("method-mismatch.zip")
        try makeCustomZip([
            ("a", Data("safe".utf8), 0o120777, 3, 8, 0, Data()),
        ]).write(to: methodMismatchZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: methodMismatchZip, to: evilDest)
        }

        // 10. Symlink LFH bit-3 data-descriptor non-zero size mismatch & LFH 0xFFFFFFFF mismatch must be rejected.
        func makeSymlinkSizeMismatchZip(lfhFlags: UInt16, lfhSize32: UInt32, lfhExtra: Data) -> Data {
            let nameData = Data("a".utf8)
            let payload = Data("safe/../../etc".utf8) // 14 bytes
            let cdSizeClaim: UInt32 = 4 // claims "safe"
            var out = Data()
            appendLE32(&out, 0x0403_4B50)
            appendLE16(&out, 20)
            appendLE16(&out, lfhFlags)
            appendLE16(&out, 0)
            appendLE16(&out, 0); appendLE16(&out, 0)
            appendLE32(&out, crc32(payload))
            appendLE32(&out, lfhSize32)
            appendLE32(&out, lfhSize32)
            appendLE16(&out, UInt16(nameData.count))
            appendLE16(&out, UInt16(lfhExtra.count))
            out.append(nameData)
            out.append(lfhExtra)
            out.append(payload)

            let cdOffset = UInt32(out.count)
            var cd = Data()
            appendLE32(&cd, 0x0201_4B50)
            appendLE16(&cd, (3 << 8) | 20)
            appendLE16(&cd, 20)
            appendLE16(&cd, lfhFlags)
            appendLE16(&cd, 0)
            appendLE16(&cd, 0); appendLE16(&cd, 0)
            appendLE32(&cd, crc32(Data("safe".utf8)))
            appendLE32(&cd, cdSizeClaim)
            appendLE32(&cd, cdSizeClaim)
            appendLE16(&cd, UInt16(nameData.count))
            appendLE16(&cd, 0); appendLE16(&cd, 0)
            appendLE16(&cd, 0); appendLE16(&cd, 0)
            appendLE32(&cd, UInt32(0o120777) << 16)
            appendLE32(&cd, 0)
            cd.append(nameData)
            out.append(cd)

            appendLE32(&out, 0x0605_4B50)
            appendLE16(&out, 0); appendLE16(&out, 0)
            appendLE16(&out, 1); appendLE16(&out, 1)
            appendLE32(&out, UInt32(cd.count))
            appendLE32(&out, cdOffset)
            appendLE16(&out, 0)
            return out
        }

        let bit3Zip = root.appendingPathComponent("bit3-size-mismatch.zip")
        try makeSymlinkSizeMismatchZip(lfhFlags: 0x0008, lfhSize32: 14, lfhExtra: Data()).write(to: bit3Zip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: bit3Zip, to: evilDest)
        }

        var z64LfhExtra = Data()
        appendLE16(&z64LfhExtra, 0x0001)
        appendLE16(&z64LfhExtra, 16)
        appendLE32(&z64LfhExtra, 14); appendLE32(&z64LfhExtra, 0)
        appendLE32(&z64LfhExtra, 14); appendLE32(&z64LfhExtra, 0)
        let z64SizeZip = root.appendingPathComponent("z64-size-mismatch.zip")
        try makeSymlinkSizeMismatchZip(lfhFlags: 0, lfhSize32: 0xFFFF_FFFF, lfhExtra: z64LfhExtra).write(to: z64SizeZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: z64SizeZip, to: evilDest)
        }

        // 11. ZIP64 EOCD locator with z64TotalDisks == 0 or mismatched 32-bit EOCD cdOffset must be rejected.
        func makeZip64DesyncZip(z64TotalDisks: UInt32, eocd32CdOffset: UInt32) -> Data {
            let nameData = Data("a".utf8)
            let body = Data("ok".utf8)
            var out = Data()
            appendLE32(&out, 0x0403_4B50)
            appendLE16(&out, 20); appendLE16(&out, 0); appendLE16(&out, 0)
            appendLE16(&out, 0); appendLE16(&out, 0)
            appendLE32(&out, crc32(body))
            appendLE32(&out, UInt32(body.count)); appendLE32(&out, UInt32(body.count))
            appendLE16(&out, UInt16(nameData.count)); appendLE16(&out, 0)
            out.append(nameData); out.append(body)

            let cdOffset = UInt32(out.count)
            var cd = Data()
            appendLE32(&cd, 0x0201_4B50)
            appendLE16(&cd, (3 << 8) | 20); appendLE16(&cd, 20)
            appendLE16(&cd, 0); appendLE16(&cd, 0)
            appendLE16(&cd, 0); appendLE16(&cd, 0)
            appendLE32(&cd, crc32(body))
            appendLE32(&cd, UInt32(body.count)); appendLE32(&cd, UInt32(body.count))
            appendLE16(&cd, UInt16(nameData.count)); appendLE16(&cd, 0); appendLE16(&cd, 0)
            appendLE16(&cd, 0); appendLE16(&cd, 0)
            appendLE32(&cd, UInt32(0o100644) << 16)
            appendLE32(&cd, 0)
            cd.append(nameData)
            out.append(cd)

            let z64Offset = UInt32(out.count)
            // ZIP64 EOCD (56 bytes)
            appendLE32(&out, 0x0606_4B50)
            appendLE32(&out, 44); appendLE32(&out, 0)
            appendLE16(&out, 45); appendLE16(&out, 45)
            appendLE32(&out, 0); appendLE32(&out, 0)
            appendLE32(&out, 1); appendLE32(&out, 0)
            appendLE32(&out, 1); appendLE32(&out, 0)
            appendLE32(&out, UInt32(cd.count)); appendLE32(&out, 0)
            appendLE32(&out, cdOffset); appendLE32(&out, 0)
            // ZIP64 EOCD Locator (20 bytes)
            appendLE32(&out, 0x0706_4B50)
            appendLE32(&out, 0)
            appendLE32(&out, z64Offset); appendLE32(&out, 0)
            appendLE32(&out, z64TotalDisks)
            // 32-bit EOCD (22 bytes)
            appendLE32(&out, 0x0605_4B50)
            appendLE16(&out, 0); appendLE16(&out, 0)
            appendLE16(&out, 1); appendLE16(&out, 1)
            appendLE32(&out, UInt32(cd.count))
            appendLE32(&out, eocd32CdOffset)
            appendLE16(&out, 0)
            return out
        }

        let z64Disk0Zip = root.appendingPathComponent("z64-disk0.zip")
        try makeZip64DesyncZip(z64TotalDisks: 0, eocd32CdOffset: 0xFFFF_FFFF).write(to: z64Disk0Zip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: z64Disk0Zip, to: evilDest)
        }

        let z64MismatchZip = root.appendingPathComponent("z64-mismatch.zip")
        try makeZip64DesyncZip(z64TotalDisks: 1, eocd32CdOffset: 0).write(to: z64MismatchZip)
        await #expect(throws: Error.self) {
            try await BinaryTargetResolver.extractZipSafely(archive: z64MismatchZip, to: evilDest)
        }
    }

    @Test func xcframeworkResolverHandlesStaticLibraryAndStaticFrameworkResourcesAndGlobs() async throws {
        let fm = FileManager.default
        let root = fm.temporaryDirectory.appendingPathComponent("xtool-xcfw-test-\(UUID().uuidString)", isDirectory: true)
        try fm.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: root) }

        let vendor = root.appendingPathComponent("Vendor", isDirectory: true)
        let stage = root.appendingPathComponent("Stage", isDirectory: true)
        try fm.createDirectory(at: vendor, withIntermediateDirectories: true)
        try fm.createDirectory(at: stage, withIntermediateDirectories: true)

        // 1. Static .a XCFramework with Headers + Modules/module.modulemap + ObjC category + nested .bundle
        let libXCFW = vendor.appendingPathComponent("CatLib.xcframework", isDirectory: true)
        let libSlice = libXCFW.appendingPathComponent("ios-arm64-simulator", isDirectory: true)
        let libHeaders = libSlice.appendingPathComponent("Headers", isDirectory: true)
        let libModules = libSlice.appendingPathComponent("Modules", isDirectory: true)
        let libBundle = libSlice.appendingPathComponent("CatLib_UI.bundle", isDirectory: true)
        try fm.createDirectory(at: libHeaders, withIntermediateDirectories: true)
        try fm.createDirectory(at: libModules, withIntermediateDirectories: true)
        try fm.createDirectory(at: libBundle, withIntermediateDirectories: true)
        try Data("hello\n".utf8).write(to: libBundle.appendingPathComponent("greeting.txt"))
        try Data("int cat_value(void);\n".utf8).write(to: libHeaders.appendingPathComponent("CatLib.h"))
        try Data("""
        module CatLib {
            header "../Headers/CatLib.h"
            link framework "StoreKit"
            link "sqlite3"
            export *
        }
        """.utf8).write(to: libModules.appendingPathComponent("module.modulemap"))
        let obj = makeSyntheticMachO64(
            linkerOptions: [["-framework", "Security"]],
            sectionName: "__objc_catlist",
            segmentName: "__DATA_CONST"
        )
        let ar = makeSyntheticBSDArchive(members: [("Cat.o", obj)])
        try ar.write(to: libSlice.appendingPathComponent("libCatLib.a"))
        try Data("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict/></plist>".utf8)
            .write(to: libSlice.appendingPathComponent("PrivacyInfo.xcprivacy"))
        let libManifest: [String: Any] = [
            "CFBundlePackageType": "XFWK",
            "XCFrameworkFormatVersion": "1.0",
            "AvailableLibraries": [[
                "LibraryIdentifier": "ios-arm64-simulator",
                "LibraryPath": "libCatLib.a",
                "HeadersPath": "Headers",
                "SupportedArchitectures": ["arm64"],
                "SupportedPlatform": "ios",
                "SupportedPlatformVariant": "simulator",
            ]],
        ]
        let plistData = try PropertyListSerialization.data(fromPropertyList: libManifest, format: .xml, options: 0)
        try plistData.write(to: libXCFW.appendingPathComponent("Info.plist"))

        let discovered = try XCFrameworkResolver.discoverXCFrameworks(
            xcframeworkDir: "Vendor",
            workingDirectory: root
        )
        #expect(discovered.map(\.lastPathComponent) == ["CatLib.xcframework"])

        let dest = makeSimDestination(sdkRootPath: "/tmp/fake-sdk")
        let staged = try await XCFrameworkResolver.resolve(
            xcframeworkURL: libXCFW,
            bundleID: "com.example.CatLib",
            destination: dest,
            stagingDirectory: stage
        )
        #expect(staged.name == "CatLib")
        #expect(staged.linkage == .static)
        #expect(staged.staticLibraryURL?.lastPathComponent == "libCatLib.a")
        #expect(staged.requiresObjCLinkFlag == true)
        #expect(staged.forceLoadArchiveURL?.lastPathComponent == "libCatLib.a")
        #expect(staged.autolinkFrameworks.contains("Security"))
        #expect(staged.autolinkFrameworks.contains("StoreKit"))
        #expect(staged.autolinkLibraries.contains("sqlite3"))
        let autoDests = Set(staged.autoStagedResources.map(\.relativeDestination))
        #expect(autoDests.contains("CatLib_UI.bundle"))
        #expect(autoDests.contains("CatLib_Privacy.bundle"))
    }

    @Test func stagesStaticFrameworkSliceWithPrivacyBundleAndMismatchedTargetName() async throws {
        let fm = FileManager.default
        let tmp = fm.temporaryDirectory.appendingPathComponent("xtool-xcfw-staticfw-\(UUID().uuidString)", isDirectory: true)
        try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: tmp) }

        let xcfw = tmp.appendingPathComponent("VendorSDK.xcframework", isDirectory: true)
        let fw = xcfw.appendingPathComponent("ios-arm64-simulator/VendorSDK.framework", isDirectory: true)
        let resBundle = fw.appendingPathComponent("VendorSDK_Assets.bundle", isDirectory: true)
        try fm.createDirectory(at: resBundle, withIntermediateDirectories: true)
        try "hello".write(to: resBundle.appendingPathComponent("info.txt"), atomically: true, encoding: .utf8)
        try "<plist><dict/></plist>".write(
            to: fw.appendingPathComponent("PrivacyInfo.xcprivacy"),
            atomically: true,
            encoding: .utf8
        )

        let infoPlist = """
        <?xml version="1.0" encoding="UTF-8"?>
        <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
        <plist version="1.0"><dict>
            <key>AvailableLibraries</key>
            <array><dict>
                <key>LibraryIdentifier</key><string>ios-arm64-simulator</string>
                <key>LibraryPath</key><string>VendorSDK.framework</string>
                <key>SupportedArchitectures</key><array><string>arm64</string></array>
                <key>SupportedPlatform</key><string>ios</string>
                <key>SupportedPlatformVariant</key><string>simulator</string>
            </dict></array>
        </dict></plist>
        """
        try infoPlist.write(to: xcfw.appendingPathComponent("Info.plist"), atomically: true, encoding: .utf8)

        let objData = makeSyntheticMachO64(
            linkerOptions: [],
            sectionName: "__objc_catlist",
            segmentName: "__DATA_CONST"
        )
        let arData = makeSyntheticBSDArchive(members: [("VendorCat.o", objData)])
        try arData.write(to: fw.appendingPathComponent("VendorSDK"))

        let dest = makeSimDestination(sdkRootPath: "/tmp/fake-sdk")
        let stageDir = tmp.appendingPathComponent("stage", isDirectory: true)
        try fm.createDirectory(at: stageDir, withIntermediateDirectories: true)
        let staged = try await XCFrameworkResolver.resolve(
            xcframeworkURL: xcfw,
            preferredName: "SPMTargetAlias",
            strictNameMatch: false,
            bundleID: "com.example.demo.VendorSDK",
            destination: dest,
            stagingDirectory: stageDir
        )

        #expect(staged.name == "VendorSDK")
        #expect(staged.linkage == .static)
        #expect(staged.requiresObjCLinkFlag == true)
        #expect(staged.forceLoadArchiveURL == nil)
        let autoDests = Set(staged.autoStagedResources.map(\.relativeDestination))
        #expect(autoDests.contains("VendorSDK_Assets.bundle"))
        #expect(autoDests.contains("VendorSDK_Privacy.bundle"))
    }

    @Test func originalHostCompilerEmitsLTOObjectPathAutolinksAndObjCForceLoad() {
        let dest = makeSimDestination(sdkRootPath: "/tmp/sdk")
        let staticLib = StagedFramework(
            name: "CatLib",
            frameworkURL: URL(fileURLWithPath: "/tmp/vendor/libCatLib.a"),
            bundleID: "com.example.CatLib",
            linkage: .static,
            staticLibraryURL: URL(fileURLWithPath: "/tmp/vendor/libCatLib.a"),
            headerSearchPaths: [URL(fileURLWithPath: "/tmp/vendor/Headers")],
            moduleMapPaths: [URL(fileURLWithPath: "/tmp/vendor/Modules/module.modulemap")],
            autolinkFrameworks: ["StoreKit"],
            autolinkLibraries: ["sqlite3"],
            requiresObjCLinkFlag: true,
            forceLoadArchiveURL: URL(fileURLWithPath: "/tmp/vendor/libCatLib.a")
        )
        var req = OriginalHostCompiler.Request(
            moduleName: "Demo",
            executableName: "Demo",
            destination: dest,
            configuration: .release,
            swiftSources: [URL(fileURLWithPath: "/tmp/App.swift")],
            frameworks: [staticLib],
            lto: "thin",
            outputExecutableURL: URL(fileURLWithPath: "/tmp/Demo")
        )
        req.symbolObjectsDirectory = URL(fileURLWithPath: "/tmp/sym-objs")

        let compileArgs = OriginalHostCompiler.buildSwiftObjectCompileArguments(
            for: req,
            sdkRoot: "/tmp/sdk",
            objectURL: URL(fileURLWithPath: "/tmp/sym-objs/host-swift.o"),
            forceDebugInfo: true
        )
        #expect(compileArgs.contains("-lto=llvm-thin"))
        #expect(compileArgs.contains("-g"))
        #expect(compileArgs.contains("-fmodule-map-file=/tmp/vendor/Modules/module.modulemap"))

        let linkArgs = OriginalHostCompiler.buildSwiftLinkObjectsArguments(
            for: req,
            sdkRoot: "/tmp/sdk",
            objects: [URL(fileURLWithPath: "/tmp/sym-objs/host-swift.o")]
        )
        #expect(linkArgs.contains("-ObjC"))
        #expect(linkArgs.contains("-force_load"))
        #expect(linkArgs.contains("/tmp/vendor/libCatLib.a"))
        #expect(linkArgs.contains("-object_path_lto"))
        #expect(linkArgs.contains("/tmp/sym-objs/lto-objects"))
        #expect(linkArgs.contains("StoreKit"))
        #expect(linkArgs.contains("-lsqlite3"))
    }

    // MARK: - Synthetic Mach-O / BSD Archive Helpers

    private func makeSimDestination(sdkRootPath: String) -> AppleBuildDestination {
        AppleBuildDestination(
            triple: "arm64-apple-ios17.0-simulator",
            architecture: "arm64",
            platform: .iosSimulator,
            minimumOS: "17.0",
            sdkKey: "arm64-apple-ios-simulator",
            clangTriple: "arm64-apple-ios17.0-simulator",
            konanTarget: "ios_simulator_arm64",
            gradleTarget: "iosSimulatorArm64",
            sdkRootPath: sdkRootPath,
            toolsetBinPath: nil,
            swiftResourcesPath: nil,
            swiftPlatformLibPath: nil,
            clangResourceDirPath: nil
        )
    }

    private func makeSyntheticMachO64(
        linkerOptions: [[String]],
        sectionName: String,
        segmentName: String
    ) -> Data {
        var cmds = Data()
        var ncmds: UInt32 = 0

        // LC_SEGMENT_64 (0x19) with 1 section (72 + 80 = 152 bytes)
        var seg = Data(count: 152)
        writeLE32(&seg, at: 0, 0x19)
        writeLE32(&seg, at: 4, 152)
        writeLE32(&seg, at: 64, 1) // nsects
        writeFixedCString(&seg, at: 72, length: 16, sectionName)
        writeFixedCString(&seg, at: 88, length: 16, segmentName)
        cmds.append(seg)
        ncmds += 1

        // LC_LINKER_OPTION (0x2D)
        for opts in linkerOptions {
            var payload = Data()
            for s in opts {
                payload.append(Data(s.utf8))
                payload.append(0)
            }
            let rawSize = 12 + payload.count
            let aligned = (rawSize + 7) & ~7
            var cmd = Data(count: aligned)
            writeLE32(&cmd, at: 0, 0x2D)
            writeLE32(&cmd, at: 4, UInt32(aligned))
            writeLE32(&cmd, at: 8, UInt32(opts.count))
            cmd.replaceSubrange(12..<(12 + payload.count), with: payload)
            cmds.append(cmd)
            ncmds += 1
        }

        var hdr = Data(count: 32)
        writeLE32(&hdr, at: 0, 0xFEED_FACF) // MH_MAGIC_64
        writeLE32(&hdr, at: 4, 0x0100_000C) // CPU_TYPE_ARM64
        writeLE32(&hdr, at: 12, 1)          // MH_OBJECT
        writeLE32(&hdr, at: 16, ncmds)
        writeLE32(&hdr, at: 20, UInt32(cmds.count))
        hdr.append(cmds)
        return hdr
    }

    private func makeSyntheticBSDArchive(members: [(String, Data)]) -> Data {
        var out = Data("!<arch>\n".utf8)
        for (name, body) in members {
            let nameBytes = Data(name.utf8)
            let paddedNameLen = (nameBytes.count + 4) & ~3
            var paddedName = nameBytes
            paddedName.append(Data(repeating: 0, count: paddedNameLen - nameBytes.count))
            let totalSize = paddedName.count + body.count
            func pad(_ s: String, _ width: Int) -> String {
                s.count >= width ? String(s.prefix(width)) : s + String(repeating: " ", count: width - s.count)
            }
            let hdrStr = pad("#1/\(paddedName.count)", 16)
                + pad("0", 12)
                + pad("0", 6)
                + pad("0", 6)
                + pad("100644", 8)
                + pad("\(totalSize)", 10)
                + "`\n"
            out.append(Data(hdrStr.utf8))
            out.append(paddedName)
            out.append(body)
            if out.count % 2 != 0 {
                out.append(0x0A)
            }
        }
        return out
    }

    private func writeLE32(_ data: inout Data, at offset: Int, _ val: UInt32) {
        data[offset] = UInt8(val & 0xFF)
        data[offset + 1] = UInt8((val >> 8) & 0xFF)
        data[offset + 2] = UInt8((val >> 16) & 0xFF)
        data[offset + 3] = UInt8((val >> 24) & 0xFF)
    }

    private func appendBE32(_ data: inout Data, _ val: UInt32) {
        data.append(UInt8((val >> 24) & 0xFF))
        data.append(UInt8((val >> 16) & 0xFF))
        data.append(UInt8((val >> 8) & 0xFF))
        data.append(UInt8(val & 0xFF))
    }

    private func writeFixedCString(_ data: inout Data, at offset: Int, length: Int, _ str: String) {
        let bytes = Array(str.utf8.prefix(length))
        for (i, b) in bytes.enumerated() {
            data[offset + i] = b
        }
    }

    @Test func splitObjectLinkArgumentsForwardLTOFlags() throws {
        let dest = try AppleBuildDestination.resolve(triple: "arm64-apple-ios", minimumOS: "17.0")
        let req = OriginalHostCompiler.Request(
            moduleName: "LTOApp",
            executableName: "LTOApp",
            destination: dest,
            configuration: .release,
            swiftSources: [URL(fileURLWithPath: "/tmp/App.swift")],
            objcSources: [URL(fileURLWithPath: "/tmp/Helper.m")],
            lto: "thin",
            outputExecutableURL: URL(fileURLWithPath: "/tmp/LTOApp")
        )
        let swiftLinkArgs = OriginalHostCompiler.buildSwiftLinkObjectsArguments(
            for: req,
            sdkRoot: "/sdk",
            objects: [URL(fileURLWithPath: "/tmp/host-swift.o")]
        )
        #expect(swiftLinkArgs.contains("-lto=llvm-thin"))

        let clangLinkArgs = OriginalHostCompiler.buildClangLinkArguments(
            for: req,
            sdkRoot: "/sdk",
            objcObjects: [URL(fileURLWithPath: "/tmp/host-0.o")]
        )
        #expect(clangLinkArgs.contains("-flto=thin"))
    }
}
