import Foundation
import XKit
import Dependencies
import PackLib
import Subprocess
import XUtils

package enum SafeZIPExtractor {
    private static func readLE16(_ data: Data, _ offset: Int) -> UInt16 {
        let base = data.startIndex + offset
        return UInt16(data[base]) | (UInt16(data[base + 1]) << 8)
    }

    private static func readLE32(_ data: Data, _ offset: Int) -> UInt32 {
        let base = data.startIndex + offset
        return UInt32(data[base])
            | (UInt32(data[base + 1]) << 8)
            | (UInt32(data[base + 2]) << 16)
            | (UInt32(data[base + 3]) << 24)
    }

    private static func readLE64(_ data: Data, _ offset: Int) -> UInt64 {
        UInt64(readLE32(data, offset)) | (UInt64(readLE32(data, offset + 4)) << 32)
    }

    private static func readExact(_ fh: FileHandle, offset: UInt64, length: Int) throws -> Data {
        try fh.seek(toOffset: offset)
        let data = try fh.read(upToCount: length) ?? Data()
        guard data.count == length else {
            throw StringError("Truncated zip archive while reading \(length) bytes at offset \(offset).")
        }
        return data
    }

    private static let maxUncompressedBytes: UInt64 = 4 * 1024 * 1024 * 1024 // 4 GiB

    private static let windowsReservedNames: Set<String> = [
        "CON", "PRN", "AUX", "NUL",
        "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ]

    private static func isWindowsReservedComponent(_ part: String) -> Bool {
        if part.hasSuffix(".") || part.hasSuffix(" ") {
            return true
        }
        let stem = part.split(separator: ".", maxSplits: 1, omittingEmptySubsequences: false).first.map(String.init) ?? part
        let trimmed = stem.trimmingCharacters(in: CharacterSet(charactersIn: " "))
        return windowsReservedNames.contains(trimmed.uppercased())
    }

    private static func isDrivePrefixed(_ path: String) -> Bool {
        let chars = Array(path)
        return chars.count >= 2 && chars[0].isASCII && chars[0].isLetter && chars[1] == ":"
    }

    package static func canonicalizeEntryName(_ raw: String) throws -> String {
        guard !raw.isEmpty,
              !raw.contains("\0"),
              !raw.hasPrefix("/"),
              !raw.hasPrefix("\\"),
              !raw.contains("\\"),
              !raw.contains(":"),
              !isDrivePrefixed(raw) else {
            throw StringError("Refusing unsafe zip archive entry path '\(raw)'.")
        }
        let parts = raw.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
        var clean: [String] = []
        for (idx, part) in parts.enumerated() {
            if part.isEmpty {
                // Only allow a single trailing slash for directory entries.
                if idx == parts.count - 1 { continue }
                throw StringError("Refusing zip archive entry with empty path segment '\(raw)'.")
            }
            if part == "." { continue }
            if part == ".." {
                throw StringError("Refusing zip archive entry escaping destination '\(raw)'.")
            }
            if isWindowsReservedComponent(part) {
                throw StringError("Refusing zip archive entry with Windows reserved component '\(part)' in '\(raw)'.")
            }
            clean.append(part)
        }
        guard !clean.isEmpty else {
            throw StringError("Refusing empty zip archive entry path '\(raw)'.")
        }
        return clean.joined(separator: "/")
    }

    /// Validates ZIP extra fields (both Central Directory and Local File Header) against Info-ZIP
    /// Unicode Path (0x7075) smuggling: any 0x7075 extra field MUST match `expectedNameBytes` byte-for-byte.
    private static func validateExtraFields(_ extra: Data, expectedNameBytes: Data, rawName: String) throws {
        var ecur = 0
        while ecur + 4 <= extra.count {
            let tag = readLE16(extra, ecur)
            let sz = Int(readLE16(extra, ecur + 2))
            ecur += 4
            guard ecur + sz <= extra.count else {
                throw StringError("Refusing malformed zip archive: truncated extra field for '\(rawName)'.")
            }
            if tag == 0x7075 {
                // Info-ZIP Unicode Path Extra Field: version (1 byte, must be 1) + NameCRC32 (4 bytes) + UnicodeName.
                guard sz >= 5, extra[extra.startIndex + ecur] == 1 else {
                    throw StringError("Refusing malformed Info-ZIP Unicode Path (0x7075) extra field for '\(rawName)'.")
                }
                let unicodeBytes = Data(extra[(extra.startIndex + ecur + 5)..<(extra.startIndex + ecur + sz)])
                guard unicodeBytes == expectedNameBytes else {
                    throw StringError("Refusing zip archive with mismatched Info-ZIP Unicode Path (0x7075) extra field for '\(rawName)'.")
                }
            }
            ecur += sz
        }
    }

    private static func validateSymlinkTarget(entryPath: String, target: String) throws {
        guard !target.isEmpty,
              !target.contains("\0"),
              !target.hasPrefix("/"),
              !target.hasPrefix("\\"),
              !target.contains("\\"),
              !target.contains(":"),
              !isDrivePrefixed(target) else {
            throw StringError("Refusing zip symlink '\(entryPath)' with unsafe or absolute target '\(target)'.")
        }
        var stack = Array(entryPath.split(separator: "/").dropLast().map(String.init))
        var seenNormal = false
        for rawPart in target.split(separator: "/", omittingEmptySubsequences: true) {
            let part = String(rawPart)
            if part == "." { continue }
            if part == ".." {
                guard !seenNormal else {
                    throw StringError("Refusing zip symlink '\(entryPath)' -> '\(target)' containing '..' after normal component.")
                }
                guard !stack.isEmpty else {
                    throw StringError("Refusing zip symlink '\(entryPath)' -> '\(target)' escaping destination.")
                }
                stack.removeLast()
            } else {
                seenNormal = true
                stack.append(part)
            }
        }
    }

    /// Validates a ZIP archive's Central Directory and Local File Headers before extraction.
    /// Rejects non-ZIPs, traversal entries (`..`, leading `/`, Windows drive/ADS), special file modes,
    /// LFH/CD mismatches, escaping symlinks, compressed symlinks, and entries traversing beneath a symlink.
    package static func validateArchive(at archive: URL) throws -> [String] {
        let fh = try FileHandle(forReadingFrom: archive)
        defer { try? fh.close() }
        let fileSize = try fh.seekToEnd()
        guard fileSize >= 22 else {
            throw StringError("Refusing invalid zip archive '\(archive.lastPathComponent)' (too small: \(fileSize) bytes).")
        }
        let magic = readLE32(try readExact(fh, offset: 0, length: 4), 0)
        guard magic == 0x0403_4B50 || magic == 0x0605_4B50 else {
            throw StringError("Refusing non-ZIP archive '\(archive.lastPathComponent)' (invalid ZIP magic).")
        }

        let tailLen = Int(min(fileSize, 65_557))
        let tailOffset = fileSize - UInt64(tailLen)
        let tail = try readExact(fh, offset: tailOffset, length: tailLen)
        var eocdRel: Int?
        var idx = tailLen - 22
        while idx >= 0 {
            if readLE32(tail, idx) == 0x0605_4B50 {
                let commentLen = Int(readLE16(tail, idx + 20))
                if idx + 22 + commentLen == tailLen {
                    eocdRel = idx
                    break
                }
            }
            idx -= 1
        }
        guard let eocdIdx = eocdRel else {
            throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': missing EOCD.")
        }
        guard readLE16(tail, eocdIdx + 4) == 0 && readLE16(tail, eocdIdx + 6) == 0 else {
            throw StringError("Refusing multi-disk zip archive '\(archive.lastPathComponent)'.")
        }
        let eocdAbs = tailOffset + UInt64(eocdIdx)
        let entriesOnDisk = UInt64(readLE16(tail, eocdIdx + 8))
        var totalEntries = UInt64(readLE16(tail, eocdIdx + 10))
        var cdSize = UInt64(readLE32(tail, eocdIdx + 12))
        var cdOffset = UInt64(readLE32(tail, eocdIdx + 16))

        let locData: Data? = eocdAbs >= 20 ? try readExact(fh, offset: eocdAbs - 20, length: 20) : nil
        let hasZip64Locator = locData.map { readLE32($0, 0) == 0x0706_4B50 } ?? false
        let needsZip64 = entriesOnDisk == 0xFFFF || totalEntries == 0xFFFF || cdSize == 0xFFFF_FFFF || cdOffset == 0xFFFF_FFFF
        let expectedCdEnd: UInt64

        if needsZip64 || hasZip64Locator {
            guard let loc = locData, readLE32(loc, 0) == 0x0706_4B50,
                  readLE32(loc, 4) == 0, readLE32(loc, 16) == 1 else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)'.")
            }
            let z64Offset = readLE64(loc, 8)
            let locAbs = eocdAbs - 20
            guard z64Offset <= locAbs, locAbs - z64Offset >= 56 else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)': EOCD out of bounds.")
            }
            let z64 = try readExact(fh, offset: z64Offset, length: 56)
            guard readLE32(z64, 0) == 0x0606_4B50,
                  readLE32(z64, 16) == 0, readLE32(z64, 20) == 0 else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)'.")
            }
            totalEntries = readLE64(z64, 32)
            cdSize = readLE64(z64, 40)
            cdOffset = readLE64(z64, 48)
            expectedCdEnd = z64Offset
        } else {
            guard entriesOnDisk == totalEntries else {
                throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': entry count mismatch.")
            }
            expectedCdEnd = eocdAbs
        }

        guard totalEntries <= 200_000, cdSize <= 64 * 1024 * 1024,
              cdOffset <= expectedCdEnd, expectedCdEnd - cdOffset == cdSize else {
            throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': Central Directory bounds mismatch.")
        }

        let cd = try readExact(fh, offset: cdOffset, length: Int(cdSize))
        var cursor = 0
        var totalUncompressed: UInt64 = 0
        var canonicalEntries: [String] = []
        var seenCanonical: [String: Bool] = [:] // folded path -> isDirectory
        var symlinkFoldedPaths: Set<String> = []

        for _ in 0..<totalEntries {
            guard cursor + 46 <= cd.count, readLE32(cd, cursor) == 0x0201_4B50 else {
                throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': corrupt Central Directory entry.")
            }
            let flags = readLE16(cd, cursor + 8)
            let method = readLE16(cd, cursor + 10)
            var compSize = UInt64(readLE32(cd, cursor + 20))
            var uncompSize = UInt64(readLE32(cd, cursor + 24))
            let nameLen = Int(readLE16(cd, cursor + 28))
            let extraLen = Int(readLE16(cd, cursor + 30))
            let commentLen = Int(readLE16(cd, cursor + 32))
            let extAttr = readLE32(cd, cursor + 38)
            var lfhOffset = UInt64(readLE32(cd, cursor + 42))

            let headerEnd = cursor + 46 + nameLen + extraLen + commentLen
            guard headerEnd <= cd.count else {
                throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': truncated Central Directory entry.")
            }
            let nameStart = cursor + 46
            let nameBytes = Data(cd[nameStart..<(nameStart + nameLen)])
            guard let rawName = String(data: nameBytes, encoding: .utf8) else {
                throw StringError("Refusing zip archive '\(archive.lastPathComponent)' containing non-UTF-8 entry name.")
            }

            let extraSlice = Data(cd[(nameStart + nameLen)..<(nameStart + nameLen + extraLen)])
            try validateExtraFields(extraSlice, expectedNameBytes: nameBytes, rawName: rawName)
            if uncompSize == 0xFFFF_FFFF || compSize == 0xFFFF_FFFF || lfhOffset == 0xFFFF_FFFF {
                var ecur = 0
                while ecur + 4 <= extraSlice.count {
                    let tag = readLE16(extraSlice, ecur)
                    let sz = Int(readLE16(extraSlice, ecur + 2))
                    ecur += 4
                    guard ecur + sz <= extraSlice.count else { break }
                    if tag == 0x0001 {
                        var zcur = ecur
                        if uncompSize == 0xFFFF_FFFF && zcur + 8 <= ecur + sz {
                            uncompSize = readLE64(extraSlice, zcur); zcur += 8
                        }
                        if compSize == 0xFFFF_FFFF && zcur + 8 <= ecur + sz {
                            compSize = readLE64(extraSlice, zcur); zcur += 8
                        }
                        if lfhOffset == 0xFFFF_FFFF && zcur + 8 <= ecur + sz {
                            lfhOffset = readLE64(extraSlice, zcur)
                        }
                        break
                    }
                    ecur += sz
                }
            }

            let (nextTotal, overflow) = totalUncompressed.addingReportingOverflow(uncompSize)
            guard !overflow, nextTotal <= maxUncompressedBytes else {
                throw StringError("Refusing zip archive '\(archive.lastPathComponent)': uncompressed size exceeds \(maxUncompressedBytes) bytes.")
            }
            totalUncompressed = nextTotal

            let canonical = try canonicalizeEntryName(rawName)
            let folded = canonical.lowercased()
            let unixMode = UInt16((extAttr >> 16) & 0xFFFF)
            let fileType = unixMode & 0o170000
            if fileType == 0o010000 || fileType == 0o020000 || fileType == 0o060000 || fileType == 0o140000 {
                throw StringError("Refusing zip archive containing special device/FIFO/socket entry '\(rawName)'.")
            }
            let isSymlink = (fileType == 0o120000)
            let isDir = !isSymlink && (rawName.hasSuffix("/") || fileType == 0o040000)

            if let prevIsDir = seenCanonical[folded] {
                if !(prevIsDir && isDir) {
                    throw StringError("Refusing zip archive containing duplicate or colliding entry '\(rawName)'.")
                }
            } else {
                seenCanonical[folded] = isDir
            }

            // Cross-check Local File Header against Central Directory.
            guard lfhOffset <= fileSize, fileSize - lfhOffset >= 30 else {
                throw StringError("Refusing malformed zip archive: local header out of bounds for '\(rawName)'.")
            }
            let lfh = try readExact(fh, offset: lfhOffset, length: 30)
            guard readLE32(lfh, 0) == 0x0403_4B50 else {
                throw StringError("Refusing malformed zip archive: bad local header signature for '\(rawName)'.")
            }
            let lfhFlags = readLE16(lfh, 6)
            let lfhMethod = readLE16(lfh, 8)
            let lfhNameLen = Int(readLE16(lfh, 26))
            let lfhExtraLen = Int(readLE16(lfh, 28))
            guard lfhMethod == method, (lfhFlags & 0x0001) == (flags & 0x0001) else {
                throw StringError("Refusing zip archive with mismatched local/central metadata for '\(rawName)'.")
            }
            let lfhNameOff = lfhOffset + 30
            guard lfhNameOff <= fileSize, fileSize - lfhNameOff >= UInt64(lfhNameLen) + UInt64(lfhExtraLen) else {
                throw StringError("Refusing malformed zip archive: truncated local header for '\(rawName)'.")
            }
            let lfhNameBytes = try readExact(fh, offset: lfhNameOff, length: lfhNameLen)
            guard lfhNameBytes == nameBytes else {
                throw StringError("Refusing zip archive with mismatched local/central entry name for '\(rawName)'.")
            }
            if lfhExtraLen > 0 {
                let lfhExtraBytes = try readExact(fh, offset: lfhNameOff + UInt64(lfhNameLen), length: lfhExtraLen)
                try validateExtraFields(lfhExtraBytes, expectedNameBytes: nameBytes, rawName: rawName)
            }

            if isSymlink {
                guard (flags & 0x0001) == 0, method == 0, compSize == uncompSize, uncompSize <= 4096 else {
                    throw StringError("Refusing zip archive with encrypted, compressed, or oversized symlink '\(rawName)'.")
                }
                let dataOff = lfhNameOff + UInt64(lfhNameLen) + UInt64(lfhExtraLen)
                guard dataOff <= fileSize, fileSize - dataOff >= uncompSize else {
                    throw StringError("Refusing malformed zip archive: truncated symlink payload for '\(rawName)'.")
                }
                let targetData = try readExact(fh, offset: dataOff, length: Int(uncompSize))
                guard let target = String(data: targetData, encoding: .utf8) else {
                    throw StringError("Refusing zip archive with non-UTF-8 symlink target for '\(rawName)'.")
                }
                try validateSymlinkTarget(entryPath: canonical, target: target)
                symlinkFoldedPaths.insert(folded)
            }

            canonicalEntries.append(canonical)
            cursor = headerEnd
        }

        guard cursor == cd.count else {
            throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': trailing unvalidated bytes in Central Directory.")
        }

        // Reject any archive where an entry writes beneath a symlink directory declared in the same archive.
        if !symlinkFoldedPaths.isEmpty {
            for entry in canonicalEntries {
                let parts = entry.lowercased().split(separator: "/").map(String.init)
                if parts.count > 1 {
                    var prefix = ""
                    for part in parts.dropLast() {
                        prefix = prefix.isEmpty ? part : "\(prefix)/\(part)"
                        if symlinkFoldedPaths.contains(prefix) {
                            throw StringError("Refusing zip archive writing '\(entry)' through symbolic link '\(prefix)'.")
                        }
                    }
                }
            }
        }

        return canonicalEntries
    }

    private static func isInside(_ path: String, root: String) -> Bool {
        #if os(Windows)
        let normPath = path.replacingOccurrences(of: "\\", with: "/").lowercased()
        let normRoot = root.replacingOccurrences(of: "\\", with: "/").lowercased()
        return normPath == normRoot || normPath.hasPrefix(normRoot + "/")
        #else
        return path == root || path.hasPrefix(root + "/")
        #endif
    }

    package static func verifyExtractedSymlinks(inside root: URL) throws {
        let fm = FileManager.default
        let rootResolved = root.resolvingSymlinksInPath().nativeFileSystemPath
        guard let enumerator = fm.enumerator(at: root, includingPropertiesForKeys: [.isSymbolicLinkKey]) else {
            return
        }
        for case let child as URL in enumerator {
            guard (try? child.resourceValues(forKeys: [.isSymbolicLinkKey]))?.isSymbolicLink == true else {
                continue
            }
            let resolved = child.resolvingSymlinksInPath().nativeFileSystemPath
            guard isInside(resolved, root: rootResolved) else {
                throw StringError("Extracted symlink '\(child.lastPathComponent)' escapes destination directory.")
            }
            var current = child
            var stayedInside = false
            for _ in 0..<40 {
                guard (try? current.resourceValues(forKeys: [.isSymbolicLinkKey]))?.isSymbolicLink == true else {
                    stayedInside = true
                    break
                }
                let dest = try fm.destinationOfSymbolicLink(atPath: current.nativeFileSystemPath)
                if dest.hasPrefix("/") || dest.hasPrefix("\\") || isDrivePrefixed(dest) {
                    throw StringError("Extracted symlink '\(child.lastPathComponent)' points to absolute path '\(dest)'.")
                }
                let next = current.deletingLastPathComponent().resolvingSymlinksInPath()
                    .appendingPathComponent(dest).standardizedFileURL
                guard isInside(next.nativeFileSystemPath, root: rootResolved) else {
                    throw StringError("Extracted symlink '\(child.lastPathComponent)' escapes destination directory.")
                }
                current = next
            }
            guard stayedInside else {
                throw StringError("Extracted symlink '\(child.lastPathComponent)' exceeded maximum link depth.")
            }
        }
    }

    package static func extractSafely(archive: URL, to directory: URL) async throws {
        let validatedEntries = try validateArchive(at: archive)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)

        #if os(Windows)
        let tarList = try await Subprocess.run(
            .name("tar.exe"),
            arguments: ["-tf", archive.nativeFileSystemPath],
            output: .string(limit: 4 * 1024 * 1024),
            error: .discarded
        )
        try tarList.checkSuccess()
        let tarCanonical = try tarList.standardOutput
            .split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
            .map { try canonicalizeEntryName($0).lowercased() }
        let cdSet = Set(validatedEntries.map { $0.lowercased() })
        guard tarCanonical.count == validatedEntries.count, Set(tarCanonical) == cdSet else {
            throw StringError("Refusing zip archive: tar.exe entry list disagrees with Central Directory.")
        }
        try await Subprocess.run(
            .name("tar.exe"),
            arguments: ["-x", "-f", archive.nativeFileSystemPath, "-C", directory.nativeFileSystemPath],
            output: .discarded,
        ).checkSuccess()
        #else
        _ = validatedEntries
        try await Subprocess.run(
            .name("unzip"),
            arguments: ["-q", archive.nativeFileSystemPath, "-d", directory.nativeFileSystemPath],
            output: .discarded,
        ).checkSuccess()
        #endif

        try verifyExtractedSymlinks(inside: directory)
    }
}

extension ZIPCompressor: DependencyKey {
    public static let liveValue = ZIPCompressor(
        compress: { dir, progress in
            progress(nil)

            let dest = dir.deletingLastPathComponent().appendingPathComponent("app.ipa")

            #if os(Windows)
            try await Subprocess.run(
                .name("tar.exe"),
                arguments: [
                    "-c", "--format", "zip", "--options", "zip:compression=store",
                    "-f", dest.nativeFileSystemPath, dir.lastPathComponent,
                ],
                workingDirectory: FilePath(dir.deletingLastPathComponent()),
                output: .discarded,
            ).checkSuccess()
            #else
            try await Subprocess.run(
                .name("zip"),
                arguments: ["-yqru0", dest.nativeFileSystemPath, dir.lastPathComponent],
                workingDirectory: FilePath(dir.deletingLastPathComponent()),
                output: .discarded,
            ).checkSuccess()
            #endif

            return dest
        },
        decompress: { ipa, directory, progress in
            progress(nil)
            try await SafeZIPExtractor.extractSafely(archive: ipa, to: directory)
        }
    )
}
