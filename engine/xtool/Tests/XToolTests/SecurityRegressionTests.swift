import Dependencies
import Foundation
import Testing
@testable import KMPBuildSupport
@testable import XKit
@testable import XToolSupport
import XUtils

/// Minimal pure-Swift stored-ZIP builder for exploit-regression tests (works identically on Linux & Windows).
private func buildStoredZIP(
    entries: [(name: String, data: Data, unixMode: UInt16)]
) -> Data {
    func le16(_ v: UInt16) -> Data {
        Data([UInt8(v & 0xFF), UInt8((v >> 8) & 0xFF)])
    }
    func le32(_ v: UInt32) -> Data {
        Data([
            UInt8(v & 0xFF),
            UInt8((v >> 8) & 0xFF),
            UInt8((v >> 16) & 0xFF),
            UInt8((v >> 24) & 0xFF),
        ])
    }
    func crc32(_ data: Data) -> UInt32 {
        var crc: UInt32 = 0xFFFF_FFFF
        for b in data {
            crc ^= UInt32(b)
            for _ in 0..<8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >>= 1
                }
            }
        }
        return ~crc
    }

    var body = Data()
    var centralDir = Data()
    for entry in entries {
        let nameData = Data(entry.name.utf8)
        let crc = crc32(entry.data)
        let lfhOffset = UInt32(body.count)
        let size = UInt32(entry.data.count)

        // Local File Header
        body.append(le32(0x0403_4B50))
        body.append(le16(20)) // version needed
        body.append(le16(0)) // flags
        body.append(le16(0)) // method: stored
        body.append(le16(0)) // mod time
        body.append(le16(0)) // mod date
        body.append(le32(crc))
        body.append(le32(size))
        body.append(le32(size))
        body.append(le16(UInt16(nameData.count)))
        body.append(le16(0)) // extra len
        body.append(nameData)
        body.append(entry.data)

        // Central Directory Header
        centralDir.append(le32(0x0201_4B50))
        centralDir.append(le16((3 << 8) | 20)) // made by UNIX (3), version 2.0
        centralDir.append(le16(20)) // version needed
        centralDir.append(le16(0)) // flags
        centralDir.append(le16(0)) // method: stored
        centralDir.append(le16(0)) // mod time
        centralDir.append(le16(0)) // mod date
        centralDir.append(le32(crc))
        centralDir.append(le32(size))
        centralDir.append(le32(size))
        centralDir.append(le16(UInt16(nameData.count)))
        centralDir.append(le16(0)) // extra len
        centralDir.append(le16(0)) // comment len
        centralDir.append(le16(0)) // disk start
        centralDir.append(le16(0)) // internal attr
        centralDir.append(le32(UInt32(entry.unixMode) << 16)) // external attr
        centralDir.append(le32(lfhOffset))
        centralDir.append(nameData)
    }

    let cdOffset = UInt32(body.count)
    let cdSize = UInt32(centralDir.count)
    var out = body
    out.append(centralDir)

    // End of Central Directory
    out.append(le32(0x0605_4B50))
    out.append(le16(0)) // disk num
    out.append(le16(0)) // cd disk
    out.append(le16(UInt16(entries.count)))
    out.append(le16(UInt16(entries.count)))
    out.append(le32(cdSize))
    out.append(le32(cdOffset))
    out.append(le16(0)) // comment len
    return out
}

@Suite("Wave O0 PR2 Security Regressions (SEC-10, SEC-11, SEC-13)")
struct SecurityRegressionTests {
    @Test func safeZIPExtractorRejectsZipSlipAbsoluteDriveAndSymlinkEscapes() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-sec10-zip-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        // 1. Direct `../` Zip-Slip entry
        let dotdot = root.appendingPathComponent("dotdot.ipa")
        try buildStoredZIP(entries: [
            (name: "../escaped.txt", data: Data("pwn".utf8), unixMode: 0o100644),
        ]).write(to: dotdot)
        #expect(throws: Error.self) {
            _ = try SafeZIPExtractor.validateArchive(at: dotdot)
        }

        // 2. Leading `/` absolute entry
        let abs = root.appendingPathComponent("abs.ipa")
        try buildStoredZIP(entries: [
            (name: "/etc/evil", data: Data("pwn".utf8), unixMode: 0o100644),
        ]).write(to: abs)
        #expect(throws: Error.self) {
            _ = try SafeZIPExtractor.validateArchive(at: abs)
        }

        // 3. Windows drive-letter entry
        let winDrive = root.appendingPathComponent("drive.ipa")
        try buildStoredZIP(entries: [
            (name: "C:/Windows/evil.dll", data: Data("pwn".utf8), unixMode: 0o100644),
        ]).write(to: winDrive)
        #expect(throws: Error.self) {
            _ = try SafeZIPExtractor.validateArchive(at: winDrive)
        }

        // 4. Escaping symlink (`Payload/link -> ../../../etc/passwd`)
        let escSym = root.appendingPathComponent("esc-sym.ipa")
        try buildStoredZIP(entries: [
            (name: "Payload/link", data: Data("../../../etc/passwd".utf8), unixMode: 0o120777),
        ]).write(to: escSym)
        #expect(throws: Error.self) {
            _ = try SafeZIPExtractor.validateArchive(at: escSym)
        }

        // 5. Symlink-then-file escape (`Payload -> sub`, then `Payload/pwn.txt`)
        let symThenFile = root.appendingPathComponent("sym-then-file.ipa")
        try buildStoredZIP(entries: [
            (name: "Payload", data: Data("sub".utf8), unixMode: 0o120777),
            (name: "Payload/pwn.txt", data: Data("pwn".utf8), unixMode: 0o100644),
        ]).write(to: symThenFile)
        #expect(throws: Error.self) {
            _ = try SafeZIPExtractor.validateArchive(at: symThenFile)
        }

        // 6. Non-ZIP payload disguised as .ipa
        let notZip = root.appendingPathComponent("fake.ipa")
        try Data("not-a-zip-archive-at-all-padding-bytes".utf8).write(to: notZip)
        #expect(throws: Error.self) {
            _ = try SafeZIPExtractor.validateArchive(at: notZip)
        }

        // 7. Legitimate IPA with safe intra-bundle relative symlink passes validation
        let legit = root.appendingPathComponent("legit.ipa")
        try buildStoredZIP(entries: [
            (name: "Payload/App.app/Info.plist", data: Data("<plist/>".utf8), unixMode: 0o100644),
            (name: "Payload/App.app/Current", data: Data("Info.plist".utf8), unixMode: 0o120777),
        ]).write(to: legit)
        let validated = try SafeZIPExtractor.validateArchive(at: legit)
        #expect(validated == ["Payload/App.app/Info.plist", "Payload/App.app/Current"])
    }

    @Test func safeZIPExtractorEndToEndBlocksTraversalAndExtractsValidArchive() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-sec10-e2e-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let badArchive = root.appendingPathComponent("evil.ipa")
        try buildStoredZIP(entries: [
            (name: "../pwn.txt", data: Data("evil".utf8), unixMode: 0o100644),
        ]).write(to: badArchive)
        let badOut = root.appendingPathComponent("bad-out", isDirectory: true)
        await #expect(throws: Error.self) {
            try await SafeZIPExtractor.extractSafely(archive: badArchive, to: badOut)
        }
        #expect(!FileManager.default.fileExists(atPath: root.appendingPathComponent("pwn.txt").nativeFileSystemPath))

        let goodArchive = root.appendingPathComponent("good.ipa")
        try buildStoredZIP(entries: [
            (name: "Payload/App.app/Info.plist", data: Data("<plist/>".utf8), unixMode: 0o100644),
        ]).write(to: goodArchive)
        let goodOut = root.appendingPathComponent("good-out", isDirectory: true)
        try await SafeZIPExtractor.extractSafely(archive: goodArchive, to: goodOut)
        let extracted = goodOut.appendingPathComponent("Payload/App.app/Info.plist")
        #expect(try Data(contentsOf: extracted) == Data("<plist/>".utf8))
    }

    @Test func directoryStorageRejectsTraversalKeysHardensPermissionsAndRoundTrips() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-sec11-kv-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        try withDependencies {
            $0.persistentDirectory = root
        } operation: {
            let store = DirectoryStorage()

            // Reject traversal and separator keys on both read and write.
            for badKey in ["", ".", "..", "../escape", "a/b", "a\\b", "C:ads", "bad\0key"] {
                #expect(throws: Error.self) {
                    try store.setData(Data("secret".utf8), forKey: badKey)
                }
                #expect(throws: Error.self) {
                    _ = try store.data(forKey: badKey)
                }
            }

            // Round-trip secret storage (POSIX 0700/0600, Windows DPAPI + *SID NTFS ACL).
            let secret = Data("apple-private-key-material-test".utf8)
            try store.setData(secret, forKey: "XTLAuthToken")
            let loaded = try store.data(forKey: "XTLAuthToken")
            #expect(loaded == secret)

            let storedFile = root.appendingPathComponent("data/XTLAuthToken")
            let rawOnDisk = try Data(contentsOf: storedFile)
            #if os(Windows)
            // On Windows, on-disk file must be DPAPI-encrypted (never plaintext).
            #expect(rawOnDisk.starts(with: Data("DKDPAPI1".utf8)))
            #expect(rawOnDisk != secret)
            #else
            let dirPerm = try FileManager.default.attributesOfItem(
                atPath: root.appendingPathComponent("data").nativeFileSystemPath
            )[.posixPermissions] as? Int
            let filePerm = try FileManager.default.attributesOfItem(
                atPath: storedFile.nativeFileSystemPath
            )[.posixPermissions] as? Int
            #expect(dirPerm == 0o700)
            #expect(filePerm == 0o600)
            #expect(rawOnDisk == secret)
            #endif

            // Deleting removes the file cleanly; deleting a missing key succeeds without throwing.
            try store.setData(nil, forKey: "XTLAuthToken")
            #expect(!FileManager.default.fileExists(atPath: storedFile.nativeFileSystemPath))
            #expect(try store.data(forKey: "XTLAuthToken") == nil)
            try store.setData(nil, forKey: "NonExistentKey")
        }
    }

    @Test func secretFileSecurityPropagatesErrorsAndZeroesBuffers() throws {
        // Error propagation: restricting permissions on a non-existent path MUST throw (never silently swallowed).
        let missing = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-does-not-exist-\(UUID().uuidString)")
        #expect(throws: Error.self) {
            try SecretFileSecurity.restrictOwnerOnly(at: missing, isDirectory: false)
        }

        // In-memory zeroing wipes buffer.
        var sensitive = Data("super-secret-p12-password".utf8)
        SecretFileSecurity.zeroBytes(&sensitive)
        #expect(sensitive.isEmpty)

        // File write + zero-before-unlink removes file cleanly.
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-sec11-file-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        try SecretFileSecurity.restrictOwnerOnly(at: dir, isDirectory: true)
        let secretFile = dir.appendingPathComponent("identity.pem")
        try SecretFileSecurity.writeSecretFile(Data("PRIVATE KEY".utf8), to: secretFile)
        #if !os(Windows)
        let mode = try FileManager.default.attributesOfItem(atPath: secretFile.nativeFileSystemPath)[.posixPermissions] as? Int
        #expect(mode == 0o600)
        #endif
        SecretFileSecurity.zeroAndRemoveFile(at: secretFile)
        #expect(!FileManager.default.fileExists(atPath: secretFile.nativeFileSystemPath))
    }

    @Test func gradleWindowsBatBadButValidationAndDirectJavaBypass() throws {
        // Safe Gradle arguments pass.
        try GradleFrameworkProducer.validateWindowsBatchArguments(
            wrapperPath: "C:\\work\\gradlew.bat",
            arguments: ["--no-daemon", "--console=plain", ":shared:linkDebugFrameworkIosSimulatorArm64", "-Pfoo=bar"]
        )

        // cmd.exe metacharacters (BatBadBut) are rejected in arguments and wrapper path.
        for hostile in [
            "task&calc.exe",
            "task|whoami",
            "task>out.txt",
            "%COMSPEC%",
            "a^b",
            "a\"b",
            "a(b)",
            "line1\nline2",
        ] {
            #expect(throws: Error.self) {
                try GradleFrameworkProducer.validateWindowsBatchArguments(
                    wrapperPath: "C:\\work\\gradlew.bat",
                    arguments: [hostile]
                )
            }
        }
        #expect(throws: Error.self) {
            try GradleFrameworkProducer.validateWindowsBatchArguments(
                wrapperPath: "C:\\work\\evil&calc.bat",
                arguments: ["help"]
            )
        }

        // Direct java invocation bypasses cmd.exe/gradlew.bat whenever gradle-wrapper.jar and java exist.
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-sec13-gradle-\(UUID().uuidString)", isDirectory: true)
        let jarDir = root.appendingPathComponent("gradle/wrapper", isDirectory: true)
        let javaBin = root.appendingPathComponent("jdk/bin", isDirectory: true)
        try FileManager.default.createDirectory(at: jarDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: javaBin, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let jar = jarDir.appendingPathComponent("gradle-wrapper.jar")
        try Data("jar".utf8).write(to: jar)
        let fakeJava = javaBin.appendingPathComponent("java.exe")
        try Data("exe".utf8).write(to: fakeJava)

        let direct = try #require(
            GradleFrameworkProducer.resolveWindowsDirectJavaInvocation(
                wrapperURL: root.appendingPathComponent("gradlew.bat"),
                arguments: [":shared:assemble"],
                environment: ["JAVA_HOME": root.appendingPathComponent("jdk").nativeFileSystemPath]
            )
        )
        #expect(direct.executable == fakeJava.nativeFileSystemPath)
        #expect(direct.arguments.contains("org.gradle.wrapper.GradleWrapperMain"))
        #expect(direct.arguments.contains(":shared:assemble"))
    }
}
