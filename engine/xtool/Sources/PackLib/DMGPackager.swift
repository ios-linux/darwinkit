import Foundation
import Subprocess
import SystemPackage
import XUtils

/// Zero-root cross-platform `.dmg` disk image packager for macOS application bundles.
/// Uses `hdiutil` on macOS and an unprivileged HFS+/ISO-9660 image wrapped in a valid
/// Apple UDIF (`koly` + XML `blkx`) container on Linux.
public struct DMGPackager: Sendable {
    public struct Options: Sendable, Equatable {
        public let volumeName: String
        public let includeApplicationsSymlink: Bool

        public init(volumeName: String, includeApplicationsSymlink: Bool = true) {
            self.volumeName = volumeName
            self.includeApplicationsSymlink = includeApplicationsSymlink
        }
    }

    public init() {}

    public func package(
        sourceBundleURL: URL,
        outputDMGURL: URL,
        options: Options? = nil
    ) async throws -> URL {
        let fm = FileManager.default
        guard fm.fileExists(atPath: sourceBundleURL.nativeFileSystemPath) else {
            throw StringError("Cannot create DMG: input bundle does not exist at '\(sourceBundleURL.nativeFileSystemPath)'.")
        }
        let defaultName = sourceBundleURL.deletingPathExtension().lastPathComponent
        let effective = options ?? Options(volumeName: defaultName, includeApplicationsSymlink: true)

        try fm.createDirectory(
            at: outputDMGURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try? fm.removeItem(at: outputDMGURL)

        #if os(Windows)
        guard let pkgtools = Self.findWindowsPkgTools() else {
            throw StringError(
                "Creating a .dmg on Windows requires 'darwinkit-pkgtools.exe' alongside xtool.exe or on PATH."
            )
        }
        let srcPath = sourceBundleURL.nativeFileSystemPath
        let outPath = outputDMGURL.nativeFileSystemPath
        var pkgArgs = [
            "dmg",
            "--src", srcPath,
            "--out", outPath,
            "--volume-name", effective.volumeName,
        ]
        if !effective.includeApplicationsSymlink {
            pkgArgs.append("--no-applications-symlink")
        }
        try await Subprocess.run(
            .path(FilePath(pkgtools)),
            arguments: .init(pkgArgs),
            environment: HostToolEnvironment.child(),
            output: .discarded,
            error: .currentStandardError
        ).checkSuccess()
        return outputDMGURL
        #else
        #if !os(macOS)
        // Fast-path on Linux: invoke `darwinkit-pkgtools` directly on `sourceBundleURL` BEFORE
        // allocating a staging temp dir and copying the entire `.app` bundle redundantly.
        let explicitPkgTools = ProcessInfo.processInfo.environment["DARWINKIT_PKGTOOLS"]
            .flatMap { !$0.isEmpty && fm.isExecutableFile(atPath: $0) ? $0 : nil }
        if let pkgtools = explicitPkgTools ?? Self.findExecutable(named: "darwinkit-pkgtools") {
            var pkgArgs = [
                "dmg",
                "--src", sourceBundleURL.nativeFileSystemPath,
                "--out", outputDMGURL.nativeFileSystemPath,
                "--volume-name", effective.volumeName,
            ]
            if !effective.includeApplicationsSymlink {
                pkgArgs.append("--no-applications-symlink")
            }
            try await Subprocess.run(
                .path(FilePath(pkgtools)),
                arguments: .init(pkgArgs),
                environment: HostToolEnvironment.child(),
                output: .discarded,
                error: .currentStandardError
            ).checkSuccess()
            return outputDMGURL
        }
        #endif

        let stageDir = try TemporaryDirectory(name: "xtool-dmg-stage")
        let volumeDir = stageDir.url.appendingPathComponent("volume", isDirectory: true)
        try fm.createDirectory(at: volumeDir, withIntermediateDirectories: true)

        let stagedBundle = volumeDir.appendingPathComponent(sourceBundleURL.lastPathComponent)
        try fm.copyItem(at: sourceBundleURL, to: stagedBundle)
        if effective.includeApplicationsSymlink {
            let appsLink = volumeDir.appendingPathComponent("Applications")
            try fm.createSymbolicLink(atPath: appsLink.nativeFileSystemPath, withDestinationPath: "/Applications")
        }

        #if os(macOS)
        try await Subprocess.run(
            .path(FilePath("/usr/bin/hdiutil")),
            arguments: [
                "create",
                "-volname", effective.volumeName,
                "-srcfolder", volumeDir.nativeFileSystemPath,
                "-ov",
                "-format", "UDZO",
                outputDMGURL.nativeFileSystemPath,
            ],
            output: .discarded,
            error: .currentStandardError
        ).checkSuccess()
        #else
        let rawImage = stageDir.url.appendingPathComponent("raw.img")
        try await createLinuxFilesystemImage(
            from: volumeDir,
            to: rawImage,
            volumeName: effective.volumeName
        )
        if let dmgTool = Self.findExecutable(named: "dmg") {
            try await Subprocess.run(
                .path(FilePath(dmgTool)),
                arguments: ["dmg", rawImage.nativeFileSystemPath, outputDMGURL.nativeFileSystemPath],
                environment: HostToolEnvironment.child(),
                output: .discarded,
                error: .currentStandardError
            ).checkSuccess()
        } else {
            try Self.wrapRawImageAsUDIF(rawImageURL: rawImage, outputDMGURL: outputDMGURL)
        }
        #endif

        return outputDMGURL
        #endif
    }

    private func createLinuxFilesystemImage(
        from volumeDir: URL,
        to rawImageURL: URL,
        volumeName: String
    ) async throws {
        if let xorriso = Self.findExecutable(named: "xorriso") {
            try await Subprocess.run(
                .path(FilePath(xorriso)),
                arguments: [
                    "-as", "mkisofs",
                    "-V", volumeName,
                    "-hfsplus",
                    "-r",
                    "-o", rawImageURL.nativeFileSystemPath,
                    volumeDir.nativeFileSystemPath,
                ],
                output: .discarded,
                error: .currentStandardError
            ).checkSuccess()
            return
        }
        if let geniso = Self.findExecutable(named: "genisoimage") ?? Self.findExecutable(named: "mkisofs") {
            try await Subprocess.run(
                .path(FilePath(geniso)),
                arguments: [
                    "-V", volumeName,
                    "-D",
                    "-R",
                    "-apple",
                    "-no-pad",
                    "-o", rawImageURL.nativeFileSystemPath,
                    volumeDir.nativeFileSystemPath,
                ],
                output: .discarded,
                error: .currentStandardError
            ).checkSuccess()
            return
        }
        throw StringError(
            "Creating a .dmg on Linux requires 'xorriso', 'genisoimage', or 'mkisofs' in PATH."
        )
    }

    /// Wraps a raw sector-aligned filesystem image in a valid Apple UDIF `.dmg` container
    /// (raw `UDRO` chunk table in XML `plist` + big-endian 512-byte `koly` trailer with CRC-32).
    public static func wrapRawImageAsUDIF(rawImageURL: URL, outputDMGURL: URL) throws {
        var rawData = try Data(contentsOf: rawImageURL)
        let sectorSize = 512
        let remainder = rawData.count % sectorSize
        if remainder != 0 {
            rawData.append(Data(repeating: 0, count: sectorSize - remainder))
        }
        let sectorCount = UInt64(rawData.count / sectorSize)
        let dataCRC = crc32(rawData)
        let blkxData = buildUDROBlkxTable(
            sectorCount: sectorCount,
            compressedLength: UInt64(rawData.count),
            crc: dataCRC
        )
        let plistData = try buildUDIFPlist(blkx: blkxData)
        let trailer = buildKolyTrailer(
            dataForkLength: UInt64(rawData.count),
            xmlOffset: UInt64(rawData.count),
            xmlLength: UInt64(plistData.count),
            sectorCount: sectorCount,
            dataCRC: dataCRC
        )

        var output = Data(capacity: rawData.count + plistData.count + trailer.count)
        output.append(rawData)
        output.append(plistData)
        output.append(trailer)
        try output.write(to: outputDMGURL, options: .atomic)
    }

    private static func buildUDROBlkxTable(
        sectorCount: UInt64,
        compressedLength: UInt64,
        crc: UInt32
    ) -> Data {
        // Apple UDIF mish block header (204 bytes) + 2 chunk entries (40 bytes each):
        //   entry 0: raw uncompressed sectors (0x00000001)
        //   entry 1: terminator (0xFFFFFFFF)
        var table = Data()
        table.append(contentsOf: "mish".utf8)
        appendBE32(&table, 1)                // version
        appendBE64(&table, 0)                // first sector
        appendBE64(&table, sectorCount)      // sector count
        appendBE64(&table, 0)                // data start
        appendBE32(&table, 0)                // buffers needed
        appendBE32(&table, 0)                // block descriptors
        table.append(Data(repeating: 0, count: 24)) // reserved
        appendBE32(&table, 2)                // checksum type = CRC-32
        appendBE32(&table, 32)               // checksum size in bits
        appendBE32(&table, crc)              // checksum value
        table.append(Data(repeating: 0, count: 124)) // rest of 128-byte checksum data
        appendBE32(&table, 2)                // number of chunk entries

        // Chunk 0: Raw uncompressed data
        appendBE32(&table, 0x00000001)
        appendBE32(&table, 0)
        appendBE64(&table, 0)
        appendBE64(&table, sectorCount)
        appendBE64(&table, 0)
        appendBE64(&table, compressedLength)

        // Chunk 1: End-of-table terminator
        appendBE32(&table, 0xFFFFFFFF)
        appendBE32(&table, 0)
        appendBE64(&table, sectorCount)
        appendBE64(&table, 0)
        appendBE64(&table, compressedLength)
        appendBE64(&table, 0)

        return table
    }

    private static func buildUDIFPlist(blkx: Data) throws -> Data {
        let plist: [String: Any] = [
            "resource-fork": [
                "blkx": [
                    [
                        "Attributes": "0x0050",
                        "CFName": "whole disk (Apple_HFS : 0)",
                        "Data": blkx,
                        "ID": "0",
                        "Name": "whole disk (Apple_HFS : 0)",
                    ] as [String: Any],
                ],
            ],
        ]
        return try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
    }

    private static func buildKolyTrailer(
        dataForkLength: UInt64,
        xmlOffset: UInt64,
        xmlLength: UInt64,
        sectorCount: UInt64,
        dataCRC: UInt32
    ) -> Data {
        var koly = Data()
        koly.append(contentsOf: "koly".utf8) // 0..4: signature
        appendBE32(&koly, 4)                 // 4..8: version
        appendBE32(&koly, 512)               // 8..12: header size
        appendBE32(&koly, 1)                 // 12..16: flags (flattened)
        appendBE64(&koly, 0)                 // 16..24: running data fork offset
        appendBE64(&koly, 0)                 // 24..32: data fork offset
        appendBE64(&koly, dataForkLength)    // 32..40: data fork length
        appendBE64(&koly, 0)                 // 40..48: rsrc fork offset
        appendBE64(&koly, 0)                 // 48..56: rsrc fork length
        appendBE32(&koly, 1)                 // 56..60: segment number
        appendBE32(&koly, 1)                 // 60..64: segment count
        koly.append(Data(repeating: 0, count: 16)) // 64..80: segment UUID
        appendBE32(&koly, 2)                 // 80..84: data fork checksum type (CRC-32)
        appendBE32(&koly, 32)                // 84..88: checksum bit length
        appendBE32(&koly, dataCRC)           // 88..92: checksum value
        koly.append(Data(repeating: 0, count: 124)) // 92..216: rest of checksum field
        appendBE64(&koly, xmlOffset)         // 216..224: XML offset
        appendBE64(&koly, xmlLength)         // 224..232: XML length
        koly.append(Data(repeating: 0, count: 120)) // 232..352: reserved
        var masterCRCInput = Data(capacity: 4)
        appendBE32(&masterCRCInput, dataCRC)
        let masterCRC = crc32(masterCRCInput)
        appendBE32(&koly, 2)                 // 352..356: master checksum type (CRC-32)
        appendBE32(&koly, 32)                // 356..360: master checksum bit length
        appendBE32(&koly, masterCRC)         // 360..364: master checksum (CRC-32 over blkx chunk checksums, darwinkit#38)
        koly.append(Data(repeating: 0, count: 124)) // 364..488: rest of master checksum
        appendBE32(&koly, 1)                 // 488..492: image variant (UDIF device)
        appendBE64(&koly, sectorCount)       // 492..500: sector count
        koly.append(Data(repeating: 0, count: 12)) // 500..512: reserved
        return koly
    }

    private static func appendBE32(_ data: inout Data, _ value: UInt32) {
        var be = value.bigEndian
        withUnsafeBytes(of: &be) { data.append(contentsOf: $0) }
    }

    private static func appendBE64(_ data: inout Data, _ value: UInt64) {
        var be = value.bigEndian
        withUnsafeBytes(of: &be) { data.append(contentsOf: $0) }
    }

    /// Standard IEEE 802.3 CRC-32 matching Apple UDIF checksum type 2.
    public static func crc32(_ data: Data) -> UInt32 {
        var crc: UInt32 = 0xFFFFFFFF
        for byte in data {
            crc ^= UInt32(byte)
            for _ in 0..<8 {
                let mask = UInt32(bitPattern: -Int32(crc & 1))
                crc = (crc >> 1) ^ (0xEDB88320 & mask)
            }
        }
        return ~crc
    }

    #if os(Windows)
    private static func findWindowsPkgTools() -> String? {
        let fm = FileManager.default
        let env = ProcessInfo.processInfo.environment
        for envKey in ["DARWINKIT_PKGTOOLS_EXE", "DARWINKIT_PKGTOOLS"] {
            if let explicit = env.first(where: { $0.key.caseInsensitiveCompare(envKey) == .orderedSame })?.value,
               !explicit.isEmpty, fm.fileExists(atPath: explicit) {
                return explicit
            }
        }
        var dirURLs: [URL] = []
        if let argv0 = CommandLine.arguments.first, !argv0.isEmpty {
            let exeDir = URL(fileURLWithPath: argv0).standardizedFileURL.deletingLastPathComponent()
            dirURLs.append(exeDir)
            dirURLs.append(exeDir.deletingLastPathComponent().appendingPathComponent("bin", isDirectory: true))
        }
        if let dkHome = env.first(where: { $0.key.caseInsensitiveCompare("DARWINKIT_HOME") == .orderedSame })?.value,
           !dkHome.isEmpty {
            dirURLs.append(URL(fileURLWithPath: dkHome, isDirectory: true).appendingPathComponent("bin", isDirectory: true))
        }
        let pathVal = env.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }?.value ?? ""
        for dir in pathVal.split(separator: ";").map(String.init) where !dir.isEmpty {
            dirURLs.append(URL(fileURLWithPath: dir, isDirectory: true))
        }
        for dirURL in dirURLs {
            let candidate = dirURL.appendingPathComponent("darwinkit-pkgtools.exe")
            let native = candidate.nativeFileSystemPath
            if fm.fileExists(atPath: native) {
                return native
            }
        }
        return nil
    }
    #endif

    private static func findExecutable(named name: String) -> String? {
        let fm = FileManager.default
        let pathEnv = ProcessInfo.processInfo.environment["PATH"] ?? "/usr/local/bin:/usr/bin:/bin"
        for dir in pathEnv.split(separator: ":") {
            let candidate = "\(dir)/\(name)"
            if fm.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        return nil
    }
}
