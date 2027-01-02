#if !os(Windows)
import ConcurrencyExtras
#endif
import Dependencies
import Foundation
#if canImport(Subprocess)
import Subprocess
#endif
import Testing
@testable import KMPBuildSupport
@testable import PackLib
@testable import XKit
@testable import XToolSupport
import XUtils

private func derLength(_ count: Int) -> Data {
    if count < 0x80 {
        return Data([UInt8(count)])
    }
    var bytes: [UInt8] = []
    var remaining = count
    while remaining > 0 {
        bytes.insert(UInt8(remaining & 0xFF), at: 0)
        remaining >>= 8
    }
    return Data([UInt8(0x80 | bytes.count)]) + Data(bytes)
}

private func derTLV(_ tag: UInt8, _ value: Data) -> Data {
    Data([tag]) + derLength(value.count) + value
}

/// Wraps `payload` in a CMS SignedData container (either definite-length DER or BER
/// indefinite-length chunked OCTET STRING) parseable by both OpenSSL PKCS7 and CXKit's Windows BER parser.
private func makeCMSSignedData(payload: Data, chunkedBER: Bool) -> Data {
    let oidSignedData = Data([0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02])
    let oidData = Data([0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x01])
    let algSHA256 = derTLV(
        0x30,
        Data([0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00])
    )
    let version = derTLV(0x02, Data([0x01]))
    let digestAlgs = derTLV(0x31, algSHA256)
    let signerInfos = derTLV(0x31, Data())

    if !chunkedBER {
        let eci = derTLV(0x30, oidData + derTLV(0xA0, derTLV(0x04, payload)))
        let signedData = derTLV(0x30, version + digestAlgs + eci + signerInfos)
        return derTLV(0x30, oidSignedData + derTLV(0xA0, signedData))
    }

    var octets = Data([0x24, 0x80])
    var offset = 0
    while offset < payload.count {
        let end = min(offset + 37, payload.count)
        octets.append(derTLV(0x04, payload[offset..<end]))
        offset = end
    }
    octets.append(contentsOf: [0x00, 0x00])

    let eoc = Data([0x00, 0x00])
    let eci = Data([0x30, 0x80]) + oidData + Data([0xA0, 0x80]) + octets + eoc + eoc
    let signedData = Data([0x30, 0x80]) + version + digestAlgs + eci + signerInfos + eoc
    return Data([0x30, 0x80]) + oidSignedData + Data([0xA0, 0x80]) + signedData + eoc + eoc
}

private func makeThinMachODylib(cpuType: UInt32 = 0x0100_000C, platformID: UInt32) -> Data {
    var data = Data()
    func appendLE(_ value: UInt32) {
        data.append(contentsOf: [
            UInt8(value & 0xFF),
            UInt8((value >> 8) & 0xFF),
            UInt8((value >> 16) & 0xFF),
            UInt8((value >> 24) & 0xFF),
        ])
    }
    appendLE(0xFEED_FACF) // MH_MAGIC_64
    appendLE(cpuType)
    appendLE(0) // cpusubtype
    appendLE(6) // MH_DYLIB
    appendLE(1) // ncmds
    appendLE(24) // sizeofcmds
    appendLE(0) // flags
    appendLE(0) // reserved
    appendLE(0x32) // LC_BUILD_VERSION
    appendLE(24) // cmdsize
    appendLE(platformID)
    appendLE(0x0010_0000) // minos
    appendLE(0x0010_0000) // sdk
    appendLE(0) // ntools
    return data
}

@Suite("Wave O1 PR2 Windows & xtool Regressions (BUG-WIN-1, BUG-XTL-1)")
struct WaveO1WindowsXToolTests {
    @Test func appStoreMobileprovisionAllowsNilDevicesChunkedBERAndWildcardExpansion() throws {
        // App Store / Enterprise profiles omit ProvisionedDevices and may use wildcard TEAMID.* entitlements.
        let plistObject: [String: Any] = [
            "Name": "AppStore Wildcard Profile",
            "UUID": "11111111-2222-3333-4444-555555555555",
            "TeamIdentifier": ["ABCDE12345"],
            "CreationDate": Date(timeIntervalSince1970: 1_700_000_000),
            "ExpirationDate": Date(timeIntervalSince1970: 1_900_000_000),
            "DeveloperCertificates": [Data](),
            "Entitlements": [
                "application-identifier": "ABCDE12345.*",
                "com.apple.application-identifier": "ABCDE12345.com.example.*",
                "keychain-access-groups": [
                    "ABCDE12345.*",
                    "ABCDE12345.com.example.shared",
                    "ABCDE12345.com.other.*",
                ],
                "get-task-allow": false,
            ] as [String: Any],
        ]
        let xmlPlist = try PropertyListSerialization.data(
            fromPropertyList: plistObject,
            format: .xml,
            options: 0
        )

        for chunkedBER in [false, true] {
            let cmsBytes = makeCMSSignedData(payload: xmlPlist, chunkedBER: chunkedBER)
            let profile = try Mobileprovision(data: cmsBytes)
            let digest = try profile.digest()

            #expect(digest.name == "AppStore Wildcard Profile")
            #expect(digest.uuid == "11111111-2222-3333-4444-555555555555")
            #expect(digest.devices == nil)
            #expect(try !profile.data().isEmpty)

            let entData = try OfflineSigningOptions.resolveProfileEntitlements(
                from: profile,
                bundleIdentifier: "com.example.myapp"
            )
            let entDict = try #require(
                PropertyListSerialization.propertyList(from: entData, format: nil) as? [String: Any]
            )
            #expect(entDict["application-identifier"] as? String == "ABCDE12345.com.example.myapp")
            #expect(entDict["com.apple.application-identifier"] as? String == "ABCDE12345.com.example.myapp")
            #expect(
                entDict["keychain-access-groups"] as? [String] == [
                    "ABCDE12345.com.example.myapp",
                    "ABCDE12345.com.example.shared",
                    "ABCDE12345.com.other.*",
                ]
            )
        }
    }

    @Test func stringsCompilerDecodesUTF16BOMSurrogatePairsAndOctalEscapes() throws {
        let source = "\"greeting\" = \"Hello \\UD83D\\UDE00 \\uD83C\\uDF89 line1\\012line2\";\n"
        let utf16LEBody = try #require(source.data(using: .utf16LittleEndian))
        let utf16BEBody = try #require(source.data(using: .utf16BigEndian))

        let encodedSamples: [Data] = [
            Data([0xFF, 0xFE]) + utf16LEBody,
            Data([0xFE, 0xFF]) + utf16BEBody,
            Data([0xEF, 0xBB, 0xBF]) + Data(source.utf8),
        ]

        for sample in encodedSamples {
            let parsed = try StringsCompiler.parse(sample)
            #expect(parsed == ["greeting": "Hello 😀 🎉 line1\nline2"])

            let binary = try StringsCompiler.compile(sample, overrides: ["extra": "ok"])
            let decoded = try #require(
                PropertyListSerialization.propertyList(from: binary, format: nil) as? [String: String]
            )
            #expect(decoded["greeting"] == "Hello 😀 🎉 line1\nline2")
            #expect(decoded["extra"] == "ok")
        }

        #expect(throws: Error.self) {
            _ = try StringsCompiler.parse(Data("\"bad\" = \"\\UD83D\";".utf8))
        }
        #expect(throws: Error.self) {
            _ = try StringsCompiler.parse(Data("\"bad\" = \"\\UD83D\\U0041\";".utf8))
        }
    }

    @Test func xcframeworkResolverSupportsMacOSTVOSWatchOSAndVisionOS() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-o1-xcfw-\(UUID().uuidString)", isDirectory: true)
        let xcfw = root.appendingPathComponent("Multi.xcframework", isDirectory: true)
        let staging = root.appendingPathComponent("stage", isDirectory: true)
        try FileManager.default.createDirectory(at: xcfw, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        struct SliceSpec {
            let id: String
            let platform: String
            let variant: String?
            let triple: String
            let minOS: String
            let machOPlatformID: UInt32
        }

        let specs: [SliceSpec] = [
            .init(id: "macos-arm64", platform: "macos", variant: nil, triple: "arm64-apple-macos", minOS: "14.0", machOPlatformID: 1),
            .init(id: "tvos-arm64", platform: "tvos", variant: nil, triple: "arm64-apple-tvos", minOS: "17.0", machOPlatformID: 3),
            .init(
                id: "tvos-arm64-sim", platform: "tvos", variant: "simulator",
                triple: "arm64-apple-tvos-simulator", minOS: "17.0", machOPlatformID: 8
            ),
            .init(
                id: "watchos-arm64", platform: "watchos", variant: nil,
                triple: "arm64-apple-watchos", minOS: "10.0", machOPlatformID: 4
            ),
            .init(
                id: "watchos-arm64-sim", platform: "watchos", variant: "simulator",
                triple: "arm64-apple-watchos-simulator", minOS: "10.0", machOPlatformID: 9
            ),
            .init(id: "xros-arm64", platform: "xros", variant: nil, triple: "arm64-apple-xros", minOS: "1.0", machOPlatformID: 11),
            .init(
                id: "visionos-arm64-sim", platform: "visionos", variant: "simulator",
                triple: "arm64-apple-visionos-simulator", minOS: "1.0", machOPlatformID: 12
            ),
        ]

        var available: [[String: Any]] = []
        for spec in specs {
            let fwDir = xcfw.appendingPathComponent("\(spec.id)/Multi.framework", isDirectory: true)
            try FileManager.default.createDirectory(at: fwDir, withIntermediateDirectories: true)
            try makeThinMachODylib(platformID: spec.machOPlatformID)
                .write(to: fwDir.appendingPathComponent("Multi"))

            var entry: [String: Any] = [
                "LibraryIdentifier": spec.id,
                "LibraryPath": "Multi.framework",
                "SupportedPlatform": spec.platform,
                "SupportedArchitectures": ["arm64"],
            ]
            if let variant = spec.variant {
                entry["SupportedPlatformVariant"] = variant
            }
            available.append(entry)
        }
        let infoPlist = try PropertyListSerialization.data(
            fromPropertyList: ["AvailableLibraries": available, "XCFrameworkFormatVersion": "1.0"],
            format: .xml,
            options: 0
        )
        try infoPlist.write(to: xcfw.appendingPathComponent("Info.plist"))

        for spec in specs {
            let dest = try AppleBuildDestination.resolve(triple: spec.triple, minimumOS: spec.minOS)
            let resolved = try await XCFrameworkResolver.resolve(
                xcframeworkURL: xcfw,
                preferredName: "Multi",
                strictNameMatch: true,
                bundleID: "com.example.multi",
                destination: dest,
                stagingDirectory: staging
            )
            #expect(resolved.name == "Multi")
            #expect(resolved.linkage == .dynamic)
            #expect(resolved.frameworkURL.deletingLastPathComponent().lastPathComponent == spec.id)

            let kmpResolved = try XCFrameworkSlice.resolve(in: xcfw, name: "Multi", destination: dest)
            #expect(kmpResolved.deletingLastPathComponent().lastPathComponent == spec.id)
        }
    }

    #if canImport(Subprocess)
    @Test func subprocessEnvironmentSanitizedMapSkipsWindowsHiddenDriveKeys() throws {
        let sanitized = Subprocess.Environment.sanitizedMap(from: [
            "": "empty-key",
            "=C:": "C:\\Users\\dev\\repo",
            "=D:": "D:\\dk",
            "=ExitCode": "00000000",
            "DARWINKIT_O1_TEST": "ok",
            "PATH": "/usr/bin",
        ])
        let validKey = try #require(Subprocess.Environment.Key(rawValue: "DARWINKIT_O1_TEST"))
        let pathKey = try #require(Subprocess.Environment.Key(rawValue: "PATH"))
        #expect(sanitized[validKey] == "ok")
        #expect(sanitized[pathKey] == "/usr/bin")
        #expect(sanitized.count == 2)
    }
    #endif

    @Test func httpRequestBaseURLParsesHostPortAndRejectsMalformedAuthorities() throws {
        let hostPortReq = HTTPRequest(method: .get, scheme: "http", authority: "localhost:6969", path: "/v1")
        #expect(try HTTPRequestBaseURL.resolve(for: hostPortReq).absoluteString == "http://localhost:6969")

        let plainHost = try HTTPRequestBaseURL.resolve(scheme: "https", authority: "gsa.apple.com")
        #expect(plainHost.absoluteString == "https://gsa.apple.com")

        let ipv6Port = try HTTPRequestBaseURL.resolve(scheme: "http", authority: "[::1]:8080")
        #expect(ipv6Port.absoluteString == "http://[::1]:8080")

        let rfc3986Scheme = try HTTPRequestBaseURL.resolve(scheme: "custom+v1.0-test", authority: "example.com")
        #expect(rfc3986Scheme.absoluteString == "custom+v1.0-test://example.com")

        for (scheme, authority) in [
            (nil as String?, "example.com" as String?),
            ("", "example.com"),
            ("1http", "example.com"),
            ("ht tp", "example.com"),
            ("http!", "example.com"),
            ("ht_tp", "example.com"),
            ("https", nil),
            ("https", ""),
            ("https", "example.com/path"),
            ("https", "example.com:99999"),
            ("https", "user@example.com"),
        ] {
            #expect(throws: InvalidRequestURLError.self) {
                _ = try HTTPRequestBaseURL.resolve(scheme: scheme, authority: authority)
            }
        }
    }

    @Test func isAbsoluteHostPathDistinguishesWindowsAndPosixRules() {
        // Windows rules: drive-rooted and UNC only; drive-relative (C:foo) and single-backslash (\foo) are false.
        #expect(isAbsoluteHostPath("C:\\foo", isWindows: true))
        #expect(isAbsoluteHostPath("C:/foo", isWindows: true))
        #expect(isAbsoluteHostPath("\\\\server\\share", isWindows: true))
        #expect(isAbsoluteHostPath("//server/share", isWindows: true))
        #expect(!isAbsoluteHostPath("C:relative", isWindows: true))
        #expect(!isAbsoluteHostPath("a:b", isWindows: true))
        #expect(!isAbsoluteHostPath("\\foo", isWindows: true))
        #expect(!isAbsoluteHostPath("/foo", isWindows: true))

        // POSIX rules: strictly leading "/"; Windows/colon/backslash relative strings are false.
        #expect(isAbsoluteHostPath("/foo", isWindows: false))
        #expect(!isAbsoluteHostPath("a:b", isWindows: false))
        #expect(!isAbsoluteHostPath("C:relative", isWindows: false))
        #expect(!isAbsoluteHostPath("C:\\foo", isWindows: false))
        #expect(!isAbsoluteHostPath("\\foo", isWindows: false))
    }

    @Test func nativeFileSystemPathAndPackageIPAPreserveAppOnError() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-o1-ipa-\(UUID().uuidString)", isDirectory: true)
        let appDir = root.appendingPathComponent("Demo.app", isDirectory: true)
        try FileManager.default.createDirectory(at: appDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let marker = appDir.appendingPathComponent("Info.plist")
        try Data("<plist/>".utf8).write(to: marker)
        #expect(FileManager.default.fileExists(atPath: marker.nativeFileSystemPath))
        #if os(Windows)
        #expect(!marker.nativeFileSystemPath.hasPrefix("/"))
        #endif

        // Failing zipCompressor must leave the original Demo.app completely intact.
        await withDependencies {
            $0.zipCompressor = ZIPCompressor(
                compress: { _, _ in throw StringError("simulated compression failure") },
                decompress: { _, _, _ in }
            )
            $0.out = CommandOutput { _, _, _ in }
        } operation: {
            await #expect(throws: Error.self) {
                _ = try await DevBuildCommand.packageIPA(from: appDir)
            }
        }
        #expect(FileManager.default.fileExists(atPath: marker.nativeFileSystemPath))
    }

    @Test func darwinSDKCommitPreservesXcodeAppAndRollsBackOnFailure() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-o1-sdk-\(UUID().uuidString)", isDirectory: true)
        let sdksDir = root.appendingPathComponent("swiftpm/swift-sdks", isDirectory: true)
        let existingDir = sdksDir.appendingPathComponent("darwin.artifactbundle", isDirectory: true)
        let xcodeMarker = existingDir.appendingPathComponent("Xcode.app/Contents/version.txt")
        try FileManager.default.createDirectory(
            at: xcodeMarker.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try Data("Xcode-16-preserved".utf8).write(to: xcodeMarker)
        try Data("1.0.0\n".utf8).write(to: existingDir.appendingPathComponent("darwin-sdk-version.txt"))
        defer { try? FileManager.default.removeItem(at: root) }

        let existingSDK = try #require(DarwinSDK(bundle: existingDir))
        let env = ["XDG_CONFIG_HOME": root.nativeFileSystemPath]

        // 1. Failed commit (missing staging directory) must roll back and keep Xcode.app intact.
        #expect(throws: Error.self) {
            let failingTmp = try DarwinSDK.prepareTemporaryBundle(environment: env)
            try failingTmp.commitIntoPlace(destination: existingDir, preservingXcodeFrom: existingSDK)
        }
        #expect(try Data(contentsOf: xcodeMarker) == Data("Xcode-16-preserved".utf8))

        // 2. Successful commit with trailing-slash vs non-trailing-slash URLs preserves Xcode.app.
        let trailingExistingURL = URL(
            fileURLWithPath: existingDir.nativeFileSystemPath + "/",
            isDirectory: true
        )
        let trailingExistingSDK = try #require(DarwinSDK(bundle: trailingExistingURL))
        let succeedingTmp = try DarwinSDK.prepareTemporaryBundle(environment: env)
        try FileManager.default.createDirectory(at: succeedingTmp.url, withIntermediateDirectories: true)
        try Data("2.0.0\n".utf8).write(to: succeedingTmp.url.appendingPathComponent("darwin-sdk-version.txt"))
        try succeedingTmp.commitIntoPlace(destination: existingDir, preservingXcodeFrom: trailingExistingSDK)
        #expect(try Data(contentsOf: xcodeMarker) == Data("Xcode-16-preserved".utf8))
        #expect(DarwinSDK(bundle: existingDir)?.version == "2.0.0")
    }

    @Test func machOUUIDAcceptsCapabilityBitDifferencesInUniversalAndDSYM() throws {
        func word(_ value: UInt32, little: Bool = false) -> Data {
            withUnsafeBytes(of: little ? value.littleEndian : value.bigEndian) { Data($0) }
        }
        func thin(cpu: UInt32, subtype: UInt32) -> Data {
            let header: [UInt32] = [0xFEED_FACF, cpu, subtype, 2, 1, 24, 0, 0]
            var data = header.reduce(into: Data()) { $0.append(word($1, little: true)) }
            data += word(0x1B, little: true) + word(24, little: true) + Data(0..<16)
            return data
        }
        let x86CPU: UInt32 = 0x0100_0007
        // Universal fat_arch has subtype 0x0000_0003 while thin mach_header_64 carries CPU_SUBTYPE_LIB64 (0x8000_0003).
        let thinWithCap = thin(cpu: x86CPU, subtype: 0x8000_0003)
        let dsymWithoutCap = thin(cpu: x86CPU, subtype: 0x0000_0003)
        let offset: UInt32 = 8 + 20
        var fat = word(0xCAFE_BABE) + word(1)
        fat += word(x86CPU) + word(0x0000_0003) + word(offset) + word(UInt32(thinWithCap.count)) + word(0)
        fat += thinWithCap

        let execSlices = try MachOUUID.read(fat)
        let symSlices = try MachOUUID.read(dsymWithoutCap)
        try MachOUUID.verify(executable: execSlices, symbols: symSlices)
    }

    @Test func secretFileAndDirectoryStorageHandleRepeatedAtomicReplacements() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-o1-kv-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let secretFile = root.appendingPathComponent("key.pem")
        try SecretFileSecurity.writeSecretFile(Data("SECRET-PAYLOAD".utf8), to: secretFile)
        #expect(try Data(contentsOf: secretFile) == Data("SECRET-PAYLOAD".utf8))
        SecretFileSecurity.zeroAndRemoveFile(at: secretFile)
        #expect(!FileManager.default.fileExists(atPath: secretFile.nativeFileSystemPath))

        try withDependencies {
            $0.persistentDirectory = root
        } operation: {
            let store = DirectoryStorage()
            for version in 1...4 {
                let value = Data("token-v\(version)".utf8)
                try store.setData(value, forKey: "O1ReplacementKey")
                #expect(try store.data(forKey: "O1ReplacementKey") == value)
            }
            try store.setData(nil, forKey: "O1ReplacementKey")
            #expect(try store.data(forKey: "O1ReplacementKey") == nil)
        }
    }

    #if !os(Windows)
    @Test func ipaUploaderWriteChunkAllSlicesPartialWritesAndRejectsZeroProgress() throws {
        let payload = Data("0123456789abcdefghijklmnopqrstuvwxyz".utf8)
        var collected = Data()
        var reportedTotal = 0
        try IPAUploader.writeChunkAll(
            payload,
            write: { remaining in
                let slice = remaining.prefix(5)
                collected.append(slice)
                return slice.count
            },
            onBytesWritten: { reportedTotal += $0 }
        )
        #expect(collected == payload)
        #expect(reportedTotal == payload.count)

        #expect(throws: IPAUploader.Error.self) {
            try IPAUploader.writeChunkAll(payload, write: { _ in 0 })
        }
    }

    @Test(.timeLimit(.minutes(1)))
    func commandOutputMakeDescriptorDrainsAndClosesReadFDs() async throws {
        let received = LockIsolated<Data>(Data())
        let output = CommandOutput { data, _, _ in
            received.withValue { $0.append(data) }
        }
        let openCountBefore = (try? FileManager.default.contentsOfDirectory(atPath: "/proc/self/fd").count)

        let iterations = 48
        for index in 0..<iterations {
            let writeFD = try output.makeDescriptor(for: .stdout)
            let chunk = Data("item-\(index)\n".utf8)
            _ = try chunk.withUnsafeBytes { try writeFD.writeAll($0) }
            try writeFD.close()
        }

        let expectedCount = (0..<iterations).reduce(0) { $0 + "item-\($1)\n".utf8.count }
        let deadline = ContinuousClock.now.advanced(by: .seconds(5))
        while received.value.count < expectedCount && ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        let text = String(decoding: received.value, as: UTF8.self)
        for index in 0..<iterations {
            #expect(text.contains("item-\(index)\n"))
        }

        try await Task.sleep(for: .milliseconds(100))
        if let before = openCountBefore,
           let after = (try? FileManager.default.contentsOfDirectory(atPath: "/proc/self/fd").count) {
            // A leaked readFD per pipe would permanently add >= 48 open file descriptors.
            #expect(after - before < 24)
        }
    }
    #endif
}
