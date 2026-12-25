import ArgumentParser
import Foundation
import PackLib
import Subprocess
import SystemPackage
import XCLIUtils
import XKit
import XUtils

/// Standalone cross-platform code signing command (`xtool sign <path>`).
/// Supports ad-hoc signing, PEM/DER cert+key signing via embedded `RCodesignSigner`,
/// and `.p12`, hardened runtime, timestamping, verification, and `.dmg` signing via
/// the `rcodesign` CLI when installed.
struct SignCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "sign",
        abstract: "Codesign an Apple .app, .dmg, .framework, or Mach-O binary"
    )

    @Argument(help: "Path to the .app, .dmg, .framework, or Mach-O binary to sign")
    var target: String

    @Flag(name: .long, help: "Apply an ad-hoc code signature")
    var adhoc = false

    @Option(name: .long, help: "DER or PEM signing certificate")
    var signingCert: String?

    @Option(name: .long, help: "PEM private key for signing")
    var signingKey: String?

    @Option(name: .long, help: "PKCS#12 (.p12) identity file (requires rcodesign CLI)")
    var p12: String?

    @Option(name: .long, help: "Password for the PKCS#12 file")
    var p12Password: String?

    @Option(name: .long, help: "Environment variable containing the PKCS#12 password")
    var p12PasswordEnv: String?

    @Option(name: .long, help: "Optional XML entitlements plist")
    var entitlements: String?

    @Option(name: .long, help: "Optional provisioning profile (.mobileprovision) to embed")
    var provisioningProfile: String?

    @Flag(name: .long, help: "Enable macOS Hardened Runtime (CS_RUNTIME)")
    var hardenedRuntime = false

    @Flag(name: .long, help: "Request a secure timestamp from Apple's TSA")
    var timestamp = false

    @Option(name: .long, help: "Custom RFC 3161 timestamp server URL")
    var timestampURL: String?

    @Flag(name: .long, help: "Sign only the top-level target instead of signing nested code deeply")
    var shallow = false

    @Flag(name: .long, help: "Verify the code signature after signing")
    var verify = false

    func run() async throws {
        let workingDir = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
        let targetURL = Self.resolvePath(target, relativeTo: workingDir)
        try await Self.runSigning(
            targetURL: targetURL,
            workingDir: workingDir,
            adhoc: adhoc,
            signingCert: signingCert,
            signingKey: signingKey,
            p12: p12,
            p12Password: p12Password,
            p12PasswordEnv: p12PasswordEnv,
            entitlements: entitlements,
            provisioningProfile: provisioningProfile,
            hardenedRuntime: hardenedRuntime,
            timestamp: timestamp,
            timestampURL: timestampURL,
            shallow: shallow,
            verify: verify
        )
    }

    package static func runSigning(
        targetURL: URL,
        workingDir: URL,
        adhoc: Bool = false,
        signingCert: String? = nil,
        signingKey: String? = nil,
        p12: String? = nil,
        p12Password: String? = nil,
        p12PasswordEnv: String? = nil,
        entitlements: String? = nil,
        provisioningProfile: String? = nil,
        hardenedRuntime: Bool = false,
        timestamp: Bool = false,
        timestampURL: String? = nil,
        shallow: Bool = false,
        verify: Bool = false
    ) async throws {
        guard FileManager.default.fileExists(atPath: targetURL.nativeFileSystemPath) else {
            throw Console.Error("Target path does not exist: '\(targetURL.nativeFileSystemPath)'")
        }

        var cmd = SignCommand()
        cmd.target = targetURL.path
        cmd.adhoc = adhoc
        cmd.signingCert = signingCert
        cmd.signingKey = signingKey
        cmd.p12 = p12
        cmd.p12Password = p12Password
        cmd.p12PasswordEnv = p12PasswordEnv
        cmd.entitlements = entitlements
        cmd.provisioningProfile = provisioningProfile
        cmd.hardenedRuntime = hardenedRuntime
        cmd.timestamp = timestamp
        cmd.timestampURL = timestampURL
        cmd.shallow = shallow
        cmd.verify = verify

        if (signingCert != nil) != (signingKey != nil) {
            throw Console.Error("Both `--signing-cert` and `--signing-key` must be provided together.")
        }

        let isDMG = targetURL.pathExtension.lowercased() == "dmg"
        let isAdhoc = adhoc || (p12 == nil && signingCert == nil && signingKey == nil)
        let needsExternalCLI = isDMG || p12 != nil || hardenedRuntime || timestamp || timestampURL != nil

        if needsExternalCLI {
            try await cmd.signWithExternalRCodesign(targetURL: targetURL, workingDir: workingDir)
        } else {
            try await cmd.signWithEmbeddedSigner(targetURL: targetURL, workingDir: workingDir)
        }

        if verify {
            try await cmd.verifySignature(targetURL: targetURL, isAdhoc: isAdhoc, isDMG: isDMG)
        }
        d.out.print("Signed \(targetURL.path)")
    }

    private func signWithEmbeddedSigner(targetURL: URL, workingDir: URL) async throws {
        if signingCert != nil || signingKey != nil {
            if let offline = try OfflineSigningOptions.resolve(
                sign: false,
                certPath: signingCert,
                keyPath: signingKey,
                provisioningProfilePath: provisioningProfile,
                entitlementsPath: entitlements
            ) {
                try await offline.sign(app: targetURL, workingDir: workingDir, deep: !shallow)
                return
            }
        }

        guard adhoc || (signingCert == nil && signingKey == nil) else {
            throw Console.Error("Provide `--adhoc`, `--signing-cert`/`--signing-key`, or `--p12`.")
        }
        var mapping: [URL: Data] = [:]
        if let profilePath = provisioningProfile {
            let profileURL = Self.resolvePath(profilePath, relativeTo: workingDir)
            let profile = try Mobileprovision(data: Data(contentsOf: profileURL))
            var isDir: ObjCBool = false
            if FileManager.default.fileExists(atPath: targetURL.nativeFileSystemPath, isDirectory: &isDir),
               isDir.boolValue {
                let destProfile = OfflineSigningOptions.embeddedProvisioningProfileURL(for: targetURL)
                try? FileManager.default.removeItem(at: destProfile)
                try profile.data().write(to: destProfile)
            }
            if entitlements == nil {
                let encoder = PropertyListEncoder()
                encoder.outputFormat = .xml
                mapping[targetURL] = try encoder.encode(profile.digest().entitlements)
            }
        }
        if let entitlements {
            let entURL = Self.resolvePath(entitlements, relativeTo: workingDir)
            mapping[targetURL] = try Data(contentsOf: entURL)
        }
        try await d.signer.sign(
            app: targetURL,
            identity: .adhoc,
            entitlementMapping: mapping,
            deep: !shallow,
            progress: { _ in }
        )
    }

    private func signWithExternalRCodesign(targetURL: URL, workingDir: URL) async throws {
        guard let binary = Self.resolveRCodesignBinary() else {
            throw Console.Error(
                "This signing mode requires the `rcodesign` CLI in PATH or XTOOL_RCODESIGN."
            )
        }
        let resolvedPassword = p12Password
            ?? p12PasswordEnv.flatMap { ProcessInfo.processInfo.environment[$0] }
        var tempDir: URL?
        defer {
            if let tempDir {
                try? FileManager.default.removeItem(at: tempDir)
            }
        }
        func ensureTempDir() throws -> URL {
            if let tempDir { return tempDir }
            let dir = FileManager.default.temporaryDirectory
                .appendingPathComponent("xtool-sign-\(UUID().uuidString)", isDirectory: true)
            #if os(Windows)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            #else
            try FileManager.default.createDirectory(
                at: dir,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            #endif
            tempDir = dir
            return dir
        }

        var passwordFile: URL?
        if let resolvedPassword, p12 != nil {
            let dir = try ensureTempDir()
            let pwURL = dir.appendingPathComponent("pw")
            try Data(resolvedPassword.utf8).write(to: pwURL, options: .atomic)
            #if !os(Windows)
            try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: pwURL.path)
            #endif
            passwordFile = pwURL
        }

        var effectiveCertPath = signingCert
        if let certPath = signingCert, !certPath.isEmpty {
            let certURL = Self.resolvePath(certPath, relativeTo: workingDir)
            let rawCert = try Data(contentsOf: certURL)
            let isPEM = String(decoding: rawCert.prefix(64), as: UTF8.self).contains("-----BEGIN")
            if !isPEM {
                let cert = try Certificate(pemOrDER: rawCert)
                let certDER = try cert.data()
                let certB64 = certDER.base64EncodedString(options: [.lineLength64Characters, .endLineWithLineFeed])
                let certPEM = "-----BEGIN CERTIFICATE-----\n\(certB64)\n-----END CERTIFICATE-----\n"
                let dir = try ensureTempDir()
                let pemURL = dir.appendingPathComponent("signing-cert.pem")
                try Data(certPEM.utf8).write(to: pemURL, options: .atomic)
                #if !os(Windows)
                try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: pemURL.path)
                #endif
                effectiveCertPath = pemURL.nativeFileSystemPath
            }
        }

        var effectiveEntitlementsPath = entitlements
        if let profilePath = provisioningProfile, !profilePath.isEmpty,
           targetURL.pathExtension.lowercased() != "dmg" {
            let profileURL = Self.resolvePath(profilePath, relativeTo: workingDir)
            let profile = try Mobileprovision(data: Data(contentsOf: profileURL))
            var isDir: ObjCBool = false
            if FileManager.default.fileExists(atPath: targetURL.nativeFileSystemPath, isDirectory: &isDir),
               isDir.boolValue {
                let destProfile = OfflineSigningOptions.embeddedProvisioningProfileURL(for: targetURL)
                try? FileManager.default.removeItem(at: destProfile)
                try profile.data().write(to: destProfile)
            }
            if effectiveEntitlementsPath == nil {
                let encoder = PropertyListEncoder()
                encoder.outputFormat = .xml
                let entData = try encoder.encode(profile.digest().entitlements)
                let dir = try ensureTempDir()
                let entURL = dir.appendingPathComponent("profile-entitlements.plist")
                try entData.write(to: entURL, options: .atomic)
                #if !os(Windows)
                try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: entURL.path)
                #endif
                effectiveEntitlementsPath = entURL.nativeFileSystemPath
            }
        }

        let args = Self.buildExternalRCodesignArguments(
            targetURL: targetURL,
            workingDir: workingDir,
            p12Path: p12,
            p12Password: passwordFile == nil ? resolvedPassword : nil,
            p12PasswordFile: passwordFile,
            certPath: effectiveCertPath,
            keyPath: signingKey,
            entitlementsPath: effectiveEntitlementsPath,
            hardenedRuntime: hardenedRuntime,
            timestamp: timestamp,
            timestampURL: timestampURL,
            shallow: shallow
        )
        try await Subprocess.run(
            .path(FilePath(binary)),
            arguments: .init(args),
            environment: HostToolEnvironment.child(),
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()
    }

    private func verifySignature(targetURL: URL, isAdhoc: Bool, isDMG: Bool) async throws {
        if isDMG {
            try Self.verifyDMGSignature(at: targetURL, requireCMS: !isAdhoc)
            return
        }
        let verifyTarget = Self.resolveVerificationTarget(for: targetURL)
        if isAdhoc {
            try Self.verifyMachOAdHocSignature(at: verifyTarget)
            return
        }
        if let binary = Self.resolveRCodesignBinary() {
            try await Subprocess.run(
                .path(FilePath(binary)),
                arguments: ["verify", Self.hostPath(verifyTarget)],
                environment: HostToolEnvironment.child(),
                output: .currentStandardOutput,
                error: .currentStandardError
            ).checkSuccess()
            return
        }
        _ = try await d.signer.analyze(executable: verifyTarget)
    }

    /// Structurally verifies an appended UDIF `.dmg` code signature SuperBlob (`#70`).
    /// `rcodesign verify` only accepts Mach-O binaries, so DMGs must verify their `koly`
    /// trailer and embedded `0xfade0cc0` SuperBlob + `0xfade0c02` CodeDirectory directly.
    package static func verifyDMGSignature(at dmgURL: URL, requireCMS: Bool) throws {
        let data = try Data(contentsOf: dmgURL)
        let trailerSize = 512
        guard data.count >= trailerSize else {
            throw Console.Error("DMG verification failed: file smaller than 512-byte UDIF koly trailer.")
        }
        let trailerStart = data.count - trailerSize
        guard data[trailerStart..<(trailerStart + 4)] == Data("koly".utf8),
              readBE32(data, at: trailerStart + 4) == 4,
              readBE32(data, at: trailerStart + 8) == UInt32(trailerSize) else {
            throw Console.Error("DMG verification failed: invalid UDIF koly trailer.")
        }
        let xmlOffset = readBE64(data, at: trailerStart + 216)
        let xmlLength = readBE64(data, at: trailerStart + 224)
        // UDIF koly trailer: bytes 232..296 are reserved1[64]; fUDIFCodeSignOffset/Length live at 296/304 (darwinkit#38).
        let csOffset = readBE64(data, at: trailerStart + 296)
        let csLength = readBE64(data, at: trailerStart + 304)
        let trailerLimit = UInt64(trailerStart)

        let sigStart: Int
        let sigLength: Int
        if csOffset > 0, csLength > 0, csOffset <= trailerLimit, csLength <= trailerLimit - csOffset {
            sigStart = Int(csOffset)
            sigLength = Int(csLength)
        } else if xmlOffset <= trailerLimit, xmlLength <= trailerLimit - xmlOffset {
            sigStart = Int(xmlOffset + xmlLength)
            sigLength = trailerStart - sigStart
        } else {
            throw Console.Error("DMG verification failed: invalid UDIF XML/signature offsets.")
        }
        guard sigStart >= 0, sigLength >= 12, sigStart + sigLength <= trailerStart else {
            throw Console.Error("DMG verification failed: no embedded code signature found before koly trailer.")
        }
        let blob = Data(data[sigStart..<(sigStart + sigLength)])
        try verifyEmbeddedSuperBlob(blob, requireAdHocFlag: !requireCMS, requireCMS: requireCMS)
    }

    /// Structurally verifies an ad-hoc (`CS_ADHOC`) Mach-O code signature (`#70`).
    /// `rcodesign verify` requires a CMS signature blob and rejects valid ad-hoc signatures.
    package static func verifyMachOAdHocSignature(at binaryURL: URL) throws {
        let data = try Data(contentsOf: binaryURL)
        guard data.count >= 8 else {
            throw Console.Error("Ad-hoc verification failed: binary is too small.")
        }
        let magic = readBE32(data, at: 0)
        if magic == 0xCAFE_BABE || magic == 0xBEBA_FECA {
            let isSwapped = magic == 0xBEBA_FECA
            let count = Int(isSwapped ? readLE32(data, at: 4) : readBE32(data, at: 4))
            guard count > 0, 8 + count * 20 <= data.count else {
                throw Console.Error("Ad-hoc verification failed: invalid universal Mach-O header.")
            }
            for idx in 0..<count {
                let entryOff = 8 + idx * 20
                let off = Int(isSwapped ? readLE32(data, at: entryOff + 8) : readBE32(data, at: entryOff + 8))
                let size = Int(isSwapped ? readLE32(data, at: entryOff + 12) : readBE32(data, at: entryOff + 12))
                guard off >= 0, size > 0, off + size <= data.count else {
                    throw Console.Error("Ad-hoc verification failed: invalid universal slice bounds.")
                }
                try verifyThinMachOAdHocSlice(Data(data[off..<(off + size)]))
            }
            return
        }
        try verifyThinMachOAdHocSlice(data)
    }

    private static func verifyThinMachOAdHocSlice(_ slice: Data) throws {
        guard slice.count >= 32 else {
            throw Console.Error("Ad-hoc verification failed: Mach-O slice too small.")
        }
        let magicLE = readLE32(slice, at: 0)
        let headerSize: Int
        let littleEndian: Bool
        switch magicLE {
        case 0xFEED_FACF:
            headerSize = 32
            littleEndian = true
        case 0xFEED_FACE:
            headerSize = 28
            littleEndian = true
        case 0xCFFA_EDFE:
            headerSize = 32
            littleEndian = false
        case 0xCEFA_EDFE:
            headerSize = 28
            littleEndian = false
        default:
            throw Console.Error("Ad-hoc verification failed: unsupported Mach-O magic.")
        }
        let readU32: (Int) -> UInt32 = { littleEndian ? readLE32(slice, at: $0) : readBE32(slice, at: $0) }
        let ncmds = Int(readU32(16))
        var cursor = headerSize
        for _ in 0..<ncmds {
            guard cursor + 8 <= slice.count else { break }
            let cmd = readU32(cursor)
            let cmdsize = Int(readU32(cursor + 4))
            guard cmdsize >= 8, cursor + cmdsize <= slice.count else { break }
            if cmd == 0x1D && cmdsize >= 16 { // LC_CODE_SIGNATURE
                let dataoff = Int(readU32(cursor + 8))
                let datasize = Int(readU32(cursor + 12))
                guard dataoff >= 0, datasize >= 12, dataoff + datasize <= slice.count else {
                    throw Console.Error("Ad-hoc verification failed: LC_CODE_SIGNATURE bounds invalid.")
                }
                let blob = Data(slice[dataoff..<(dataoff + datasize)])
                try verifyEmbeddedSuperBlob(blob, requireAdHocFlag: true, requireCMS: false)
                return
            }
            cursor += cmdsize
        }
        throw Console.Error("Ad-hoc verification failed: missing LC_CODE_SIGNATURE load command.")
    }

    private static func verifyEmbeddedSuperBlob(
        _ blob: Data,
        requireAdHocFlag: Bool,
        requireCMS: Bool
    ) throws {
        guard blob.count >= 12,
              readBE32(blob, at: 0) == 0xFADE_0CC0 else {
            throw Console.Error("Signature verification failed: invalid SuperBlob magic.")
        }
        let declaredLen = Int(readBE32(blob, at: 4))
        let count = Int(readBE32(blob, at: 8))
        guard declaredLen >= 12, declaredLen <= blob.count, count >= 1,
              12 + count * 8 <= declaredLen else {
            throw Console.Error("Signature verification failed: malformed SuperBlob header.")
        }
        var foundCodeDirectory = false
        var foundCMS = false
        for idx in 0..<count {
            let idxOff = 12 + idx * 8
            let slotType = readBE32(blob, at: idxOff)
            let offset = Int(readBE32(blob, at: idxOff + 4))
            guard offset >= 12, offset + 8 <= declaredLen else {
                throw Console.Error("Signature verification failed: SuperBlob slot offset out of bounds.")
            }
            let subMagic = readBE32(blob, at: offset)
            let subLen = Int(readBE32(blob, at: offset + 4))
            guard subLen >= 8, offset + subLen <= declaredLen else {
                throw Console.Error("Signature verification failed: SuperBlob entry truncated.")
            }
            if slotType == 0 && subMagic == 0xFADE_0C02 { // CSSLOT_CODEDIRECTORY
                guard subLen >= 40 else {
                    throw Console.Error("Signature verification failed: CodeDirectory too short.")
                }
                let version = readBE32(blob, at: offset + 8)
                let flags = readBE32(blob, at: offset + 12)
                guard version >= 0x20000 else {
                    throw Console.Error("Signature verification failed: unsupported CodeDirectory version.")
                }
                if requireAdHocFlag && (flags & 0x2) == 0 {
                    throw Console.Error("Ad-hoc verification failed: CS_ADHOC flag not set on CodeDirectory.")
                }
                foundCodeDirectory = true
            } else if slotType == 0x10000 && subMagic == 0xFADE_0B01 && subLen > 8 {
                foundCMS = true
            }
        }
        guard foundCodeDirectory else {
            throw Console.Error("Signature verification failed: CodeDirectory slot missing.")
        }
        if requireCMS && !foundCMS {
            throw Console.Error("Signature verification failed: expected CMS signature blob is missing.")
        }
    }

    private static func readBE32(_ data: Data, at offset: Int) -> UInt32 {
        (UInt32(data[offset]) << 24)
            | (UInt32(data[offset + 1]) << 16)
            | (UInt32(data[offset + 2]) << 8)
            | UInt32(data[offset + 3])
    }

    private static func readLE32(_ data: Data, at offset: Int) -> UInt32 {
        UInt32(data[offset])
            | (UInt32(data[offset + 1]) << 8)
            | (UInt32(data[offset + 2]) << 16)
            | (UInt32(data[offset + 3]) << 24)
    }

    private static func readBE64(_ data: Data, at offset: Int) -> UInt64 {
        (UInt64(readBE32(data, at: offset)) << 32) | UInt64(readBE32(data, at: offset + 4))
    }

    /// Resolves the main Mach-O executable for `.app`/`.framework` bundle directories because
    /// `rcodesign verify` only accepts Mach-O binaries or `.dmg` files, not bundle directories.
    package static func resolveVerificationTarget(for targetURL: URL) -> URL {
        var isDir: ObjCBool = false
        guard FileManager.default.fileExists(atPath: targetURL.path, isDirectory: &isDir),
              isDir.boolValue else {
            return targetURL
        }
        let macOSInfo = targetURL.appendingPathComponent("Contents/Info.plist")
        if let execName = bundleExecutableName(fromInfoPlist: macOSInfo) {
            let macOSExec = targetURL.appendingPathComponent("Contents/MacOS/\(execName)")
            if FileManager.default.fileExists(atPath: macOSExec.path) {
                return macOSExec
            }
        }
        let iosInfo = targetURL.appendingPathComponent("Info.plist")
        if let execName = bundleExecutableName(fromInfoPlist: iosInfo) {
            let iosExec = targetURL.appendingPathComponent(execName)
            if FileManager.default.fileExists(atPath: iosExec.path) {
                return iosExec
            }
        }
        // macOS versioned .framework layout (Resources/Info.plist + <Name> or Versions/Current/<Name>, darwinkit#38)
        let fwInfo = targetURL.appendingPathComponent("Resources/Info.plist")
        if let execName = bundleExecutableName(fromInfoPlist: fwInfo) {
            for cand in [
                targetURL.appendingPathComponent(execName),
                targetURL.appendingPathComponent("Versions/Current/\(execName)"),
            ] {
                if FileManager.default.fileExists(atPath: cand.path) {
                    return cand
                }
            }
        }
        return targetURL
    }

    private static func bundleExecutableName(fromInfoPlist plistURL: URL) -> String? {
        guard let data = try? Data(contentsOf: plistURL),
              let plist = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any],
              let name = plist["CFBundleExecutable"] as? String,
              !name.isEmpty else {
            return nil
        }
        return name
    }

    private static func hostPath(_ url: URL) -> String {
        url.nativeFileSystemPath
    }

    // swiftlint:disable:next function_parameter_count
    package static func buildExternalRCodesignArguments(
        targetURL: URL,
        workingDir: URL,
        p12Path: String?,
        p12Password: String?,
        p12PasswordFile: URL? = nil,
        certPath: String?,
        keyPath: String?,
        entitlementsPath: String?,
        hardenedRuntime: Bool,
        timestamp: Bool,
        timestampURL: String?,
        shallow: Bool = false
    ) -> [String] {
        var args = ["sign"]
        if shallow {
            args.append("--shallow")
        }
        if let p12Path, !p12Path.isEmpty {
            args += ["--p12-file", hostPath(resolvePath(p12Path, relativeTo: workingDir))]
            if let p12PasswordFile {
                args += ["--p12-password-file", hostPath(p12PasswordFile)]
            } else if let p12Password {
                args += ["--p12-password", p12Password]
            }
        } else if let certPath, let keyPath {
            args += ["--pem-file", hostPath(resolvePath(certPath, relativeTo: workingDir))]
            args += ["--pem-file", hostPath(resolvePath(keyPath, relativeTo: workingDir))]
        }
        if let entitlementsPath, !entitlementsPath.isEmpty {
            let entHost = hostPath(resolvePath(entitlementsPath, relativeTo: workingDir))
            // rcodesign splits `--entitlements-xml-file` on the first `:` as `<scope>:<path>`.
            // Prefix `@main:` when the path contains `:` (e.g. Windows `C:\...` drive paths).
            let scopedEnt = entHost.contains(":") ? "@main:\(entHost)" : entHost
            args += ["--entitlements-xml-file", scopedEnt]
        }
        if hardenedRuntime {
            args += ["--code-signature-flags", "runtime"]
        }
        if let timestampURL, !timestampURL.isEmpty {
            args += ["--timestamp-url", timestampURL]
        } else if timestamp {
            args += ["--timestamp-url", "http://timestamp.apple.com/ts01"]
        }
        args.append(hostPath(targetURL))
        return args
    }

    private static func resolveRCodesignBinary(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> String? {
        let fm = FileManager.default
        for key in ["XTOOL_RCODESIGN", "IOS_ON_LINUX_RCODESIGN"] {
            if let explicit = environment[key], !explicit.isEmpty,
               fm.isExecutableFile(atPath: explicit) {
                return explicit
            }
        }
        #if os(Windows)
        // Check bundled sibling bin\rcodesign.exe (relative to xtool.exe or DARWINKIT_HOME) first, then PATH.
        var winDirURLs: [URL] = []
        if let argv0 = CommandLine.arguments.first, !argv0.isEmpty {
            let exeDir = URL(fileURLWithPath: argv0).standardizedFileURL.deletingLastPathComponent()
            winDirURLs.append(exeDir)
            winDirURLs.append(exeDir.deletingLastPathComponent().appendingPathComponent("bin", isDirectory: true))
        }
        if let dkHome = environment.first(where: { $0.key.caseInsensitiveCompare("DARWINKIT_HOME") == .orderedSame })?.value,
           !dkHome.isEmpty {
            winDirURLs.append(URL(fileURLWithPath: dkHome, isDirectory: true).appendingPathComponent("bin", isDirectory: true))
        }
        let pathVal = environment.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }?.value ?? ""
        for dir in pathVal.split(separator: ";").map(String.init) where !dir.isEmpty {
            winDirURLs.append(URL(fileURLWithPath: dir, isDirectory: true))
        }
        for dirURL in winDirURLs {
            for name in ["rcodesign.exe", "rcodesign"] {
                let candidate = dirURL.appendingPathComponent(name)
                if fm.fileExists(atPath: candidate.path) {
                    return candidate.withUnsafeFileSystemRepresentation { $0.map { String(cString: $0) } }
                        ?? candidate.path
                }
            }
        }
        #else
        var dirs = (environment["PATH"] ?? "").split(separator: ":").map(String.init)
        if let home = environment["HOME"], !home.isEmpty {
            dirs.append("\(home)/.local/bin")
        }
        dirs.append(contentsOf: ["/usr/local/bin", "/usr/bin"])
        for dir in dirs where !dir.isEmpty {
            let candidate = "\(dir)/rcodesign"
            if fm.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        #endif
        return nil
    }

    package static func resolvePath(_ raw: String, relativeTo base: URL) -> URL {
        let chars = Array(raw)
        let isWinAbs = chars.count >= 2 && chars[0].isASCII && chars[0].isLetter && chars[1] == ":"
        if raw.hasPrefix("/") || raw.hasPrefix("\\") || isWinAbs {
            return URL(fileURLWithPath: raw).standardizedFileURL
        }
        return base.appendingPathComponent(raw).standardizedFileURL
    }
}

/// Standalone zero-root `.dmg` packager command (`xtool dmg <app-path>`).
struct DMGCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "dmg",
        abstract: "Package a macOS .app bundle into a .dmg disk image without root privileges"
    )

    @Argument(help: "Path to the .app bundle to package")
    var appPath: String

    @Option(name: .shortAndLong, help: "Output .dmg file path (defaults beside the .app)")
    var output: String?

    @Option(name: .long, help: "Volume name for the disk image")
    var volumeName: String?

    @Flag(name: .long, help: "Omit the /Applications convenience symlink")
    var noApplicationsSymlink = false

    func run() async throws {
        let workingDir = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
        let sourceURL = SignCommand.resolvePath(appPath, relativeTo: workingDir)
        let outputURL: URL
        if let output {
            outputURL = SignCommand.resolvePath(output, relativeTo: workingDir)
        } else {
            outputURL = sourceURL.deletingPathExtension().appendingPathExtension("dmg")
        }
        let resolvedName = volumeName ?? sourceURL.deletingPathExtension().lastPathComponent
        let result = try await DMGPackager().package(
            sourceBundleURL: sourceURL,
            outputDMGURL: outputURL,
            options: .init(volumeName: resolvedName, includeApplicationsSymlink: !noApplicationsSymlink)
        )
        d.out.print("Wrote to \(result.path)")
    }
}
