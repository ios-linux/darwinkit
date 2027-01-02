import Crypto
import Foundation
import Subprocess
import SystemPackage
import XUtils

/// Autolinking and binary-feature metadata extracted from Mach-O binaries, static archives,
/// and Clang module maps inside `.xcframework` / `.framework` slices (darwinkit#42).
public struct AutolinkHints: Sendable, Equatable {
    public var linkedFrameworks: [String]
    public var linkedLibraries: [String]
    public var containsObjCMetadata: Bool
    public var containsBitcode: Bool

    public init(
        linkedFrameworks: [String] = [],
        linkedLibraries: [String] = [],
        containsObjCMetadata: Bool = false,
        containsBitcode: Bool = false
    ) {
        self.linkedFrameworks = linkedFrameworks
        self.linkedLibraries = linkedLibraries
        self.containsObjCMetadata = containsObjCMetadata
        self.containsBitcode = containsBitcode
    }

    public mutating func merge(_ other: AutolinkHints) {
        for fw in other.linkedFrameworks where !linkedFrameworks.contains(fw) {
            linkedFrameworks.append(fw)
        }
        for lib in other.linkedLibraries where !linkedLibraries.contains(lib) {
            linkedLibraries.append(lib)
        }
        if other.containsObjCMetadata { containsObjCMetadata = true }
        if other.containsBitcode { containsBitcode = true }
    }
}

/// Pure-Swift inspector for Mach-O load commands (`LC_LINKER_OPTION`), ObjC category/class
/// sections, LLVM bitcode magic, universal fat architectures, and Clang `module.modulemap`
/// `link` directives. Works identically on Linux, Windows, and macOS without `otool`/`nm`.
public enum MachOAutolinkInspector {
    private static let objcSectionNames: Set<String> = [
        "__objc_catlist",
        "__objc_nlcatlist",
        "__objc_classlist",
        "__objc_nlclslist",
        "__objc_protolist",
        "__objc_catlist2",
        "__category",
        "__cls_refs",
    ]

    /// Returns architecture names present in a universal FAT32/FAT64 Mach-O binary,
    /// or `[]` if the file is thin or not a fat Mach-O.
    public static func fatArchitectures(in url: URL) throws -> [String] {
        let data = try Data(contentsOf: url, options: .mappedIfSafe)
        return fatArchitectures(in: data)
    }

    public static func fatArchitectures(in data: Data) -> [String] {
        guard data.count >= 8 else { return [] }
        let magic = readBE32(data, at: 0)
        let isFat32 = magic == 0xCAFE_BABE || magic == 0xBEBA_FECA
        let isFat64 = magic == 0xCAFE_BABF || magic == 0xBFBA_FECA
        guard isFat32 || isFat64 else { return [] }
        let swapped = magic == 0xBEBA_FECA || magic == 0xBFBA_FECA
        let count = Int(swapped ? readLE32(data, at: 4) : readBE32(data, at: 4))
        let stride = isFat64 ? 32 : 20
        guard count > 0, count <= 32, 8 + count * stride <= data.count else { return [] }
        var archs: [String] = []
        for idx in 0..<count {
            let entryOff = 8 + idx * stride
            let cpuType = swapped ? readLE32(data, at: entryOff) : readBE32(data, at: entryOff)
            let name = architectureName(for: cpuType)
            if !archs.contains(name) {
                archs.append(name)
            }
        }
        return archs
    }

    private static func architectureName(for cpuType: UInt32) -> String {
        switch cpuType {
        case 0x0100_000C: return "arm64"
        case 0x0200_000C: return "arm64_32"
        case 0x0100_0007: return "x86_64"
        case 0x0000_0007: return "i386"
        case 0x0000_000C: return "armv7"
        default: return String(format: "cpu_0x%x", cpuType)
        }
    }

    /// Inspects a Mach-O file (thin or fat) or BSD/GNU static archive (`.a` / static framework)
    /// for `LC_LINKER_OPTION`, ObjC metadata sections, and LLVM bitcode objects.
    public static func inspectBinary(at url: URL, targetArchitecture: String? = nil) throws -> AutolinkHints {
        let data = try Data(contentsOf: url, options: .mappedIfSafe)
        return inspectBinaryData(data, targetArchitecture: targetArchitecture)
    }

    public static func inspectBinaryData(_ data: Data, targetArchitecture: String? = nil) -> AutolinkHints {
        var hints = AutolinkHints()
        inspectSlice(data[data.startIndex..<data.endIndex], targetArchitecture: targetArchitecture, into: &hints)
        return hints
    }

    private static func inspectSlice(
        _ slice: Data.SubSequence,
        targetArchitecture: String?,
        into hints: inout AutolinkHints,
        depth: Int = 0
    ) {
        guard depth < 8, slice.count >= 8 else { return }
        if isLLVMGenericBitcode(slice) {
            hints.containsBitcode = true
            return
        }
        let archiveMagic = Data("!<arch>\n".utf8)
        if slice.prefix(8) == archiveMagic {
            inspectArchive(slice, targetArchitecture: targetArchitecture, into: &hints, depth: depth + 1)
            return
        }
        let base = slice.startIndex
        let magicBE = readBE32(slice, at: base)
        let isFat32 = magicBE == 0xCAFE_BABE || magicBE == 0xBEBA_FECA
        let isFat64 = magicBE == 0xCAFE_BABF || magicBE == 0xBFBA_FECA
        if isFat32 || isFat64 {
            let swapped = magicBE == 0xBEBA_FECA || magicBE == 0xBFBA_FECA
            let count = Int(swapped ? readLE32(slice, at: base + 4) : readBE32(slice, at: base + 4))
            let stride = isFat64 ? 32 : 20
            let headerLimit = 8 + count * stride
            guard count > 0, count <= 32, headerLimit <= slice.count else { return }
            for idx in 0..<count {
                let entryOff = base + 8 + idx * stride
                let cpuType = swapped ? readLE32(slice, at: entryOff) : readBE32(slice, at: entryOff)
                if let targetArchitecture, architectureName(for: cpuType) != targetArchitecture {
                    continue
                }
                let offOpt: Int?
                let sizeOpt: Int?
                if isFat64 {
                    offOpt = Int(exactly: swapped ? readLE64(slice, at: entryOff + 8) : readBE64(slice, at: entryOff + 8))
                    sizeOpt = Int(exactly: swapped ? readLE64(slice, at: entryOff + 16) : readBE64(slice, at: entryOff + 16))
                } else {
                    offOpt = Int(exactly: swapped ? readLE32(slice, at: entryOff + 8) : readBE32(slice, at: entryOff + 8))
                    sizeOpt = Int(exactly: swapped ? readLE32(slice, at: entryOff + 12) : readBE32(slice, at: entryOff + 12))
                }
                guard let off = offOpt, let size = sizeOpt,
                      off >= headerLimit, off <= slice.count,
                      size > 0, size <= slice.count - off else { continue }
                inspectSlice(slice[(base + off)..<(base + off + size)], targetArchitecture: targetArchitecture, into: &hints, depth: depth + 1)
            }
            return
        }
        inspectMachO(slice, into: &hints)
    }

    private static func inspectArchive(
        _ slice: Data.SubSequence,
        targetArchitecture: String?,
        into hints: inout AutolinkHints,
        depth: Int = 0
    ) {
        guard depth < 8 else { return }
        var cursor = slice.startIndex + 8
        let end = slice.endIndex
        while cursor + 60 <= end {
            // Archive member headers are 2-byte aligned.
            if (cursor - slice.startIndex) % 2 != 0 {
                cursor += 1
                if cursor + 60 > end { break }
            }
            let nameField = String(decoding: slice[cursor..<(cursor + 16)], as: UTF8.self)
                .trimmingCharacters(in: .whitespaces)
            let sizeStr = String(decoding: slice[(cursor + 48)..<(cursor + 58)], as: UTF8.self)
                .trimmingCharacters(in: .whitespaces)
            guard let memberSize = Int(sizeStr), memberSize >= 0 else { break }
            var bodyStart = cursor + 60
            let (bodyEnd, overflow) = bodyStart.addingReportingOverflow(memberSize)
            guard !overflow, bodyEnd <= end else { break }
            var memberName = nameField
            if nameField.hasPrefix("#1/"), let extLen = Int(nameField.dropFirst(3)),
               extLen >= 0, extLen <= bodyEnd - bodyStart {
                let rawName = slice[bodyStart..<(bodyStart + extLen)]
                memberName = String(decoding: rawName.prefix(while: { $0 != 0 }), as: UTF8.self)
                bodyStart += extLen
            }
            cursor = bodyEnd
            if memberName.hasPrefix("__.SYMDEF") || memberName == "/" || memberName == "//" {
                continue
            }
            if bodyStart < bodyEnd {
                inspectSlice(slice[bodyStart..<bodyEnd], targetArchitecture: targetArchitecture, into: &hints, depth: depth + 1)
            }
        }
    }

    private static func inspectMachO(_ slice: Data.SubSequence, into hints: inout AutolinkHints) {
        guard slice.count >= 28 else { return }
        let base = slice.startIndex
        let magicLE = readLE32(slice, at: base)
        let is64: Bool
        let littleEndian: Bool
        switch magicLE {
        case 0xFEED_FACF:
            is64 = true
            littleEndian = true
        case 0xFEED_FACE:
            is64 = false
            littleEndian = true
        case 0xCFFA_EDFE:
            is64 = true
            littleEndian = false
        case 0xCEFA_EDFE:
            is64 = false
            littleEndian = false
        default:
            return
        }
        let headerSize = is64 ? 32 : 28
        guard slice.count >= headerSize else { return }
        let readU32: (Int) -> UInt32 = { littleEndian ? readLE32(slice, at: $0) : readBE32(slice, at: $0) }
        let ncmds = Int(readU32(base + 16))
        var cursor = base + headerSize
        let end = slice.endIndex

        for _ in 0..<ncmds {
            guard cursor + 8 <= end else { break }
            let cmd = readU32(cursor)
            let cmdsize = Int(readU32(cursor + 4))
            guard cmdsize >= 8, cursor + cmdsize <= end else { break }

            if cmd == 0x2D && cmdsize >= 12 { // LC_LINKER_OPTION
                let count = Int(readU32(cursor + 8))
                var strPos = cursor + 12
                let cmdEnd = cursor + cmdsize
                var tokens: [String] = []
                tokens.reserveCapacity(min(count, 16))
                for _ in 0..<count {
                    guard strPos < cmdEnd else { break }
                    let nulPos = slice[strPos..<cmdEnd].firstIndex(of: 0) ?? cmdEnd
                    let token = String(decoding: slice[strPos..<nulPos], as: UTF8.self)
                    tokens.append(token)
                    strPos = nulPos < cmdEnd ? nulPos + 1 : cmdEnd
                }
                consumeLinkerOptionTokens(tokens, into: &hints)
            } else if cmd == 0x19 && cmdsize >= 72 { // LC_SEGMENT_64
                let nsects = Int(readU32(cursor + 64))
                let sectSize = 80
                var sectPos = cursor + 72
                for _ in 0..<nsects {
                    guard sectPos + sectSize <= cursor + cmdsize else { break }
                    inspectSectionHeader(slice, at: sectPos, into: &hints)
                    sectPos += sectSize
                }
            } else if cmd == 0x01 && cmdsize >= 56 { // LC_SEGMENT
                let nsects = Int(readU32(cursor + 48))
                let sectSize = 68
                var sectPos = cursor + 56
                for _ in 0..<nsects {
                    guard sectPos + sectSize <= cursor + cmdsize else { break }
                    inspectSectionHeader(slice, at: sectPos, into: &hints)
                    sectPos += sectSize
                }
            }

            cursor += cmdsize
        }
    }

    private static func inspectSectionHeader(
        _ slice: Data.SubSequence,
        at pos: Int,
        into hints: inout AutolinkHints
    ) {
        let sectName = String(
            decoding: slice[pos..<(pos + 16)].prefix(while: { $0 != 0 }),
            as: UTF8.self
        )
        let segName = String(
            decoding: slice[(pos + 16)..<(pos + 32)].prefix(while: { $0 != 0 }),
            as: UTF8.self
        )
        if objcSectionNames.contains(sectName) {
            hints.containsObjCMetadata = true
        }
        if segName == "__LLVM" && (sectName == "__bitcode" || sectName == "__bundle") {
            hints.containsBitcode = true
        }
    }

    private static func consumeLinkerOptionTokens(_ tokens: [String], into hints: inout AutolinkHints) {
        var idx = 0
        while idx < tokens.count {
            let tok = tokens[idx]
            if tok == "-framework" && idx + 1 < tokens.count {
                let fw = tokens[idx + 1]
                if !fw.isEmpty && !hints.linkedFrameworks.contains(fw) {
                    hints.linkedFrameworks.append(fw)
                }
                idx += 2
            } else if tok == "-l" && idx + 1 < tokens.count {
                let lib = tokens[idx + 1]
                if !lib.isEmpty && !hints.linkedLibraries.contains(lib) {
                    hints.linkedLibraries.append(lib)
                }
                idx += 2
            } else if tok.hasPrefix("-l") && tok.count > 2 {
                let lib = String(tok.dropFirst(2))
                if !hints.linkedLibraries.contains(lib) {
                    hints.linkedLibraries.append(lib)
                }
                idx += 1
            } else {
                idx += 1
            }
        }
    }

    private static func isLLVMGenericBitcode(_ slice: Data.SubSequence) -> Bool {
        guard slice.count >= 4 else { return false }
        let b0 = slice[slice.startIndex]
        let b1 = slice[slice.startIndex + 1]
        let b2 = slice[slice.startIndex + 2]
        let b3 = slice[slice.startIndex + 3]
        // Raw LLVM bitcode ('B', 'C', 0xC0, 0xDE) or Darwin bitcode wrapper (0xDE, 0xC0, 0x17, 0x0B)
        return (b0 == 0x42 && b1 == 0x43 && b2 == 0xC0 && b3 == 0xDE)
            || (b0 == 0xDE && b1 == 0xC0 && b2 == 0x17 && b3 == 0x0B)
    }

    /// Parses `link framework "..."` and `link "..."` directives from a Clang `module.modulemap`.
    public static func parseModuleMap(at url: URL) throws -> AutolinkHints {
        let raw = try String(contentsOf: url, encoding: .utf8)
        return parseModuleMapContents(raw)
    }

    public static func parseModuleMapContents(_ text: String) -> AutolinkHints {
        let stripped = stripCComments(text)
        var hints = AutolinkHints()
        for line in stripped.split(whereSeparator: \.isNewline) {
            let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
            if let fw = extractQuotedDirective(trimmed, prefix: "link framework ") {
                if !fw.isEmpty && !hints.linkedFrameworks.contains(fw) {
                    hints.linkedFrameworks.append(fw)
                }
            } else if let lib = extractQuotedDirective(trimmed, prefix: "link ") {
                if !lib.isEmpty && !hints.linkedLibraries.contains(lib) {
                    hints.linkedLibraries.append(lib)
                }
            }
        }
        return hints
    }

    private static func extractQuotedDirective(_ line: String, prefix: String) -> String? {
        guard line.hasPrefix(prefix) else { return nil }
        let rest = line.dropFirst(prefix.count).trimmingCharacters(in: .whitespaces)
        guard rest.hasPrefix("\"") else { return nil }
        let afterOpen = rest.dropFirst()
        guard let closeIdx = afterOpen.firstIndex(of: "\"") else { return nil }
        return String(afterOpen[..<closeIdx])
    }

    static func stripCComments(_ text: String) -> String {
        var out = ""
        out.reserveCapacity(text.count)
        let chars = Array(text)
        var i = 0
        var inString = false
        while i < chars.count {
            let ch = chars[i]
            if inString {
                out.append(ch)
                if ch == "\\" && i + 1 < chars.count {
                    i += 1
                    out.append(chars[i])
                } else if ch == "\"" {
                    inString = false
                }
                i += 1
                continue
            }
            if ch == "\"" {
                inString = true
                out.append(ch)
                i += 1
            } else if ch == "/" && i + 1 < chars.count && chars[i + 1] == "/" {
                i += 2
                while i < chars.count && chars[i] != "\n" {
                    i += 1
                }
            } else if ch == "/" && i + 1 < chars.count && chars[i + 1] == "*" {
                i += 2
                var depth = 1
                while i < chars.count && depth > 0 {
                    if chars[i] == "/" && i + 1 < chars.count && chars[i + 1] == "*" {
                        depth += 1
                        i += 2
                    } else if chars[i] == "*" && i + 1 < chars.count && chars[i + 1] == "/" {
                        depth -= 1
                        i += 2
                    } else {
                        i += 1
                    }
                }
                out.append(" ")
            } else {
                out.append(ch)
                i += 1
            }
        }
        return out
    }

    private static func readBE32<C: Collection>(_ data: C, at offset: C.Index) -> UInt32 where C.Element == UInt8 {
        let i1 = data.index(after: offset)
        let i2 = data.index(after: i1)
        let i3 = data.index(after: i2)
        return (UInt32(data[offset]) << 24)
            | (UInt32(data[i1]) << 16)
            | (UInt32(data[i2]) << 8)
            | UInt32(data[i3])
    }

    private static func readLE32<C: Collection>(_ data: C, at offset: C.Index) -> UInt32 where C.Element == UInt8 {
        let i1 = data.index(after: offset)
        let i2 = data.index(after: i1)
        let i3 = data.index(after: i2)
        return UInt32(data[offset])
            | (UInt32(data[i1]) << 8)
            | (UInt32(data[i2]) << 16)
            | (UInt32(data[i3]) << 24)
    }

    private static func readBE64<C: Collection>(_ data: C, at offset: C.Index) -> UInt64 where C.Element == UInt8 {
        let hi = UInt64(readBE32(data, at: offset))
        let mid = data.index(offset, offsetBy: 4)
        let lo = UInt64(readBE32(data, at: mid))
        return (hi << 32) | lo
    }

    private static func readLE64<C: Collection>(_ data: C, at offset: C.Index) -> UInt64 where C.Element == UInt8 {
        let lo = UInt64(readLE32(data, at: offset))
        let mid = data.index(offset, offsetBy: 4)
        let hi = UInt64(readLE32(data, at: mid))
        return (hi << 32) | lo
    }
}

/// Multi-format `.xcframework` slice resolver supporting static `.framework`, static `.a` +
/// `Headers`/`Modules`, and dynamic `.framework` (with automatic fat-arch thinning via `llvm-lipo`,
/// nested `.bundle` + `PrivacyInfo.xcprivacy` auto-staging, and autolinking) (darwinkit#42).
public enum XCFrameworkResolver {
    private struct SliceEntry: Decodable {
        let libraryIdentifier: String
        let libraryPath: String
        let headersPath: String?
        let supportedArchitectures: [String]
        let supportedPlatform: String
        let supportedPlatformVariant: String?

        enum CodingKeys: String, CodingKey {
            case libraryIdentifier = "LibraryIdentifier"
            case libraryPath = "LibraryPath"
            case headersPath = "HeadersPath"
            case supportedArchitectures = "SupportedArchitectures"
            case supportedPlatform = "SupportedPlatform"
            case supportedPlatformVariant = "SupportedPlatformVariant"
        }
    }

    private struct Manifest: Decodable {
        let libraries: [SliceEntry]

        enum CodingKeys: String, CodingKey {
            case libraries = "AvailableLibraries"
        }
    }

    /// Discovers `.xcframework` bundles from `xcframeworkDir`, `xcframeworkDirs`, and
    /// `xcframeworks` (supporting plain directories and `*`/`**`/`?` globs) in deterministic order.
    public static func discoverXCFrameworks(
        xcframeworkDir: String? = nil,
        xcframeworkDirs: [String]? = nil,
        xcframeworks: [String]? = nil,
        workingDirectory: URL
    ) throws -> [URL] {
        var rawPatterns: [String] = []
        if let dir = xcframeworkDir, !dir.isEmpty {
            rawPatterns.append(dir)
        }
        if let dirs = xcframeworkDirs {
            rawPatterns.append(contentsOf: dirs.filter { !$0.isEmpty })
        }
        if let explicit = xcframeworks {
            rawPatterns.append(contentsOf: explicit.filter { !$0.isEmpty })
        }
        var seen: Set<String> = []
        var results: [URL] = []
        for pattern in rawPatterns {
            let expanded = try expandPattern(pattern, workingDirectory: workingDirectory)
            for url in expanded {
                let real = url.resolvingSymlinksInPath().standardizedFileURL
                if seen.insert(real.nativeFileSystemPath).inserted {
                    results.append(real)
                }
            }
        }
        return results.sorted { $0.nativeFileSystemPath < $1.nativeFileSystemPath }
    }

    private static func expandPattern(_ raw: String, workingDirectory: URL) throws -> [URL] {
        let fm = FileManager.default
        let hasGlob = raw.contains("*") || raw.contains("?")
        if !hasGlob {
            let url = resolvePath(raw, relativeTo: workingDirectory)
            guard fm.fileExists(atPath: url.nativeFileSystemPath) else {
                throw StringError("XCFramework path or directory not found: '\(raw)'")
            }
            if url.pathExtension == "xcframework" {
                return [url]
            }
            return try findXCFrameworks(under: url)
        }

        // Split into literal prefix directory before the first glob component + relative glob pattern.
        let normalized = raw.replacingOccurrences(of: "\\", with: "/")
        let components = normalized.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
        var baseParts: [String] = []
        var globParts: [String] = []
        var hitGlob = false
        for part in components {
            if !hitGlob && !part.contains("*") && !part.contains("?") {
                baseParts.append(part)
            } else {
                hitGlob = true
                globParts.append(part)
            }
        }
        let baseRaw = baseParts.isEmpty ? "." : baseParts.joined(separator: "/")
        let searchRoot = resolvePath(baseRaw.isEmpty ? "/" : baseRaw, relativeTo: workingDirectory)
        guard fm.fileExists(atPath: searchRoot.nativeFileSystemPath) else {
            return []
        }
        let globPattern = globParts.joined(separator: "/")
        let candidates = try findXCFrameworks(under: searchRoot)
        let rootPrefix = searchRoot.resolvingSymlinksInPath().standardizedFileURL.nativeFileSystemPath
            .replacingOccurrences(of: "\\", with: "/")
        return candidates.filter { cand in
            let candPath = cand.resolvingSymlinksInPath().standardizedFileURL.nativeFileSystemPath
                .replacingOccurrences(of: "\\", with: "/")
            let rel: String
            if candPath.hasPrefix(rootPrefix + "/") {
                rel = String(candPath.dropFirst(rootPrefix.count + 1))
            } else {
                rel = cand.lastPathComponent
            }
            return globMatches(pattern: globPattern, path: rel)
        }
    }

    private static func findXCFrameworks(under root: URL) throws -> [URL] {
        let fm = FileManager.default
        let resolvedRoot = root.resolvingSymlinksInPath().standardizedFileURL
        if resolvedRoot.pathExtension == "xcframework" {
            return [resolvedRoot]
        }
        var found: [URL] = []
        var visited: Set<String> = [resolvedRoot.nativeFileSystemPath]
        var stack: [URL] = [resolvedRoot]
        while let current = stack.popLast() {
            let entries = try fm.contentsOfDirectory(
                at: current,
                includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
                options: [.skipsHiddenFiles]
            )
            for entry in entries.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
                var isDir: ObjCBool = false
                guard fm.fileExists(atPath: entry.nativeFileSystemPath, isDirectory: &isDir), isDir.boolValue else {
                    continue
                }
                let canonical = entry.resolvingSymlinksInPath().standardizedFileURL
                if entry.pathExtension == "xcframework" {
                    if visited.insert(canonical.nativeFileSystemPath).inserted {
                        found.append(canonical)
                    }
                } else if visited.insert(canonical.nativeFileSystemPath).inserted {
                    stack.append(canonical)
                }
            }
        }
        return found.sorted { $0.nativeFileSystemPath < $1.nativeFileSystemPath }
    }

    static func globMatches(pattern: String, path: String) -> Bool {
        let patSegs = pattern.split(separator: "/", omittingEmptySubsequences: true).map(String.init)
        let pathSegs = path.split(separator: "/", omittingEmptySubsequences: true).map(String.init)
        return matchSegments(patSegs[...], pathSegs[...])
    }

    private static func matchSegments(_ pat: ArraySlice<String>, _ path: ArraySlice<String>) -> Bool {
        guard let p = pat.first else { return path.isEmpty }
        if p == "**" {
            if matchSegments(pat.dropFirst(), path) { return true }
            if !path.isEmpty {
                return matchSegments(pat, path.dropFirst())
            }
            return false
        }
        guard let seg = path.first else { return false }
        if wildcardMatches(pattern: p, text: seg) {
            return matchSegments(pat.dropFirst(), path.dropFirst())
        }
        return false
    }

    private static func wildcardMatches(pattern: String, text: String) -> Bool {
        let p = Array(pattern)
        let t = Array(text)
        if p.isEmpty { return t.isEmpty }
        if t.isEmpty { return p.allSatisfy { $0 == "*" } }
        var dp = Array(repeating: Array(repeating: false, count: t.count + 1), count: p.count + 1)
        dp[0][0] = true
        for i in 1...p.count where p[i - 1] == "*" {
            dp[i][0] = dp[i - 1][0]
        }
        for i in 1...p.count {
            for j in 1...t.count {
                if p[i - 1] == "*" {
                    dp[i][j] = dp[i - 1][j] || dp[i][j - 1]
                } else if p[i - 1] == "?" || p[i - 1] == t[j - 1] {
                    dp[i][j] = dp[i - 1][j - 1]
                }
            }
        }
        return dp[p.count][t.count]
    }

    /// Resolves any `.xcframework` (static `.framework`, static `.a` + `Headers`/`Modules`, or
    /// dynamic `.framework`) into a `StagedFramework` ready for compilation, linking, autolinking,
    /// fat-arch stripping, and nested resource / privacy manifest staging.
    public static func resolve(
        xcframeworkURL: URL,
        preferredName: String? = nil,
        strictNameMatch: Bool = false,
        bundleID: String,
        destination: AppleBuildDestination,
        expectedLinkage: PackSchemaBase.FrameworkLinkageMode? = nil,
        stagingDirectory: URL
    ) async throws -> StagedFramework {
        let root = xcframeworkURL.resolvingSymlinksInPath().standardizedFileURL
        let plist = root.appendingPathComponent("Info.plist")
        guard FileManager.default.fileExists(atPath: plist.nativeFileSystemPath) else {
            throw StringError("XCFramework is missing Info.plist at '\(plist.nativeFileSystemPath)'.")
        }
        let manifest = try PropertyListDecoder().decode(Manifest.self, from: Data(contentsOf: plist))
        let expectedVariant = destination.platform.xcframeworkPlatformVariant
        let matches = manifest.libraries.filter { entry in
            destination.platform.matchesXCFrameworkPlatform(entry.supportedPlatform)
                && entry.supportedPlatformVariant == expectedVariant
                && entry.supportedArchitectures.contains(destination.architecture)
        }
        guard matches.count == 1, let slice = matches.first else {
            throw StringError(
                "\(root.nativeFileSystemPath): expected one slice for \(destination.clangTriple), found \(matches.count)."
            )
        }

        let identifier = slice.libraryIdentifier
        guard isSafeRelativeSubpath(identifier), isSafeRelativeSubpath(slice.libraryPath) else {
            throw StringError("Unsafe slice path in \(root.nativeFileSystemPath): '\(identifier)/\(slice.libraryPath)'.")
        }
        let sliceDir = root.appendingPathComponent(identifier, isDirectory: true).standardizedFileURL
        try BundleAssembler.verifyNoEscapingSymlinks(inside: sliceDir, allowedRoot: root)

        let payloadURL = sliceDir.appendingPathComponent(slice.libraryPath).standardizedFileURL
        let fm = FileManager.default
        guard fm.fileExists(atPath: payloadURL.nativeFileSystemPath) else {
            throw StringError("XCFramework slice payload missing at '\(payloadURL.nativeFileSystemPath)'.")
        }

        if payloadURL.pathExtension == "framework" {
            let inferredName = payloadURL.deletingPathExtension().lastPathComponent
            if strictNameMatch, let preferredName, inferredName != preferredName {
                throw StringError(
                    "Invalid framework layout in \(root.nativeFileSystemPath): expected '\(preferredName).framework', found '\(slice.libraryPath)'."
                )
            }
            guard isSafeSingleComponent(inferredName) else {
                throw StringError("Unsafe framework name '\(inferredName)' in '\(root.nativeFileSystemPath)'.")
            }
            return try await resolveFrameworkSlice(
                name: inferredName,
                frameworkURL: payloadURL,
                sliceDir: sliceDir,
                bundleID: bundleID,
                destination: destination,
                expectedLinkage: expectedLinkage,
                stagingDirectory: stagingDirectory
            )
        } else if payloadURL.pathExtension == "a" {
            let stem = payloadURL.deletingPathExtension().lastPathComponent
            let strippedStem = stem.hasPrefix("lib") ? String(stem.dropFirst(3)) : stem
            let candidateName = preferredName ?? (strippedStem.isEmpty ? root.deletingPathExtension().lastPathComponent : strippedStem)
            guard isSafeSingleComponent(candidateName) else {
                throw StringError("Unsafe static library name '\(candidateName)' in '\(root.nativeFileSystemPath)'.")
            }
            if expectedLinkage == .dynamic {
                throw StringError("XCFramework '\(candidateName)' contains static archive '\(slice.libraryPath)' but xtool.yml requested dynamic linkage.")
            }
            return try resolveStaticLibrarySlice(
                name: candidateName,
                archiveURL: payloadURL,
                sliceDir: sliceDir,
                headersRelativePath: slice.headersPath,
                bundleID: bundleID,
                destination: destination,
                stagingDirectory: stagingDirectory
            )
        } else {
            throw StringError(
                "Unsupported XCFramework slice payload '\(slice.libraryPath)' in '\(root.nativeFileSystemPath)' (expected .framework or .a)."
            )
        }
    }

    private static func resolveFrameworkSlice(
        name: String,
        frameworkURL: URL,
        sliceDir: URL,
        bundleID: String,
        destination: AppleBuildDestination,
        expectedLinkage: PackSchemaBase.FrameworkLinkageMode?,
        stagingDirectory: URL
    ) async throws -> StagedFramework {
        let detected = try BundleAssembler.detectFrameworkLinkage(
            at: frameworkURL,
            name: name,
            architecture: destination.architecture,
            expectedIsSimulator: destination.isSimulator,
            expectedPlatform: destination.platform
        )
        if let expectedLinkage {
            switch (expectedLinkage, detected) {
            case (.static, .dynamic):
                throw StringError("Framework '\(name)' is dynamic, but xtool.yml declared 'linkage: static'.")
            case (.dynamic, .static):
                throw StringError("Framework '\(name)' is static, but xtool.yml declared 'linkage: dynamic'.")
            default:
                break
            }
        }

        let fm = FileManager.default
        var effectiveFrameworkURL = frameworkURL.standardizedFileURL
        let binaryURL = effectiveFrameworkURL.appendingPathComponent(name)

        // Strip unused architectures from fat dynamic frameworks before embedding & signing on Linux.
        if detected == .dynamic {
            let fatArchs = try MachOAutolinkInspector.fatArchitectures(in: binaryURL)
            if fatArchs.count > 1 {
                let thinnedDir = stagingDirectory
                    .appendingPathComponent("thinned-frameworks", isDirectory: true)
                    .appendingPathComponent(UUID().uuidString, isDirectory: true)
                let thinnedFW = thinnedDir.appendingPathComponent("\(name).framework", isDirectory: true)
                try fm.createDirectory(at: thinnedDir, withIntermediateDirectories: true)
                try fm.copyItem(at: effectiveFrameworkURL, to: thinnedFW)
                let thinnedEntry = thinnedFW.appendingPathComponent(name)
                let thinnedBin = thinnedEntry.resolvingSymlinksInPath()
                let fatCopy = thinnedDir.appendingPathComponent("\(name).fat.tmp")
                try fm.moveItem(at: thinnedBin, to: fatCopy)
                defer { try? fm.removeItem(at: fatCopy) }
                try await thinMachO(
                    input: fatCopy,
                    output: thinnedBin,
                    architecture: destination.architecture
                )
                #if !os(Windows)
                try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: thinnedBin.nativeFileSystemPath)
                #endif
                effectiveFrameworkURL = thinnedFW.standardizedFileURL
            }
        }

        var hints = try MachOAutolinkInspector.inspectBinary(
            at: effectiveFrameworkURL.appendingPathComponent(name),
            targetArchitecture: destination.architecture
        )
        for mapURL in discoverModuleMaps(under: effectiveFrameworkURL) {
            if let mapHints = try? MachOAutolinkInspector.parseModuleMap(at: mapURL) {
                hints.merge(mapHints)
            }
        }

        var autoResources: [BundleResourceCopy] = []
        if detected == .static {
            autoResources = try discoverStaticSliceResources(
                name: name,
                bundleID: bundleID,
                searchDirs: [effectiveFrameworkURL, sliceDir],
                stagingDirectory: stagingDirectory
            )
        }

        // Static frameworks with ObjC metadata are covered cleanly by -ObjC without forcing
        // unrelated unreferenced objects via -force_load.
        return StagedFramework(
            name: name,
            frameworkURL: effectiveFrameworkURL,
            bundleID: bundleID,
            linkage: detected,
            autolinkFrameworks: hints.linkedFrameworks,
            autolinkLibraries: hints.linkedLibraries,
            requiresObjCLinkFlag: detected == .static && hints.containsObjCMetadata,
            forceLoadArchiveURL: nil,
            containsBitcode: hints.containsBitcode,
            autoStagedResources: autoResources
        )
    }

    private static func resolveStaticLibrarySlice(
        name: String,
        archiveURL: URL,
        sliceDir: URL,
        headersRelativePath: String?,
        bundleID: String,
        destination: AppleBuildDestination,
        stagingDirectory: URL
    ) throws -> StagedFramework {
        let absArchive = archiveURL.standardizedFileURL
        var headerDirs: [URL] = []
        var moduleMaps: [URL] = []
        let fm = FileManager.default

        if let rel = headersRelativePath, isSafeRelativeSubpath(rel) {
            let dir = sliceDir.appendingPathComponent(rel, isDirectory: true).standardizedFileURL
            if fm.fileExists(atPath: dir.nativeFileSystemPath) {
                headerDirs.append(dir)
            }
        } else {
            let defaultHeaders = sliceDir.appendingPathComponent("Headers", isDirectory: true).standardizedFileURL
            if fm.fileExists(atPath: defaultHeaders.nativeFileSystemPath) {
                headerDirs.append(defaultHeaders)
            }
        }
        let modulesDir = sliceDir.appendingPathComponent("Modules", isDirectory: true).standardizedFileURL
        if fm.fileExists(atPath: modulesDir.nativeFileSystemPath) {
            moduleMaps.append(contentsOf: discoverModuleMaps(under: modulesDir))
        }
        for hdrDir in headerDirs {
            moduleMaps.append(contentsOf: discoverModuleMaps(under: hdrDir))
        }

        var hints = try MachOAutolinkInspector.inspectBinary(
            at: absArchive,
            targetArchitecture: destination.architecture
        )
        for mapURL in moduleMaps {
            if let mapHints = try? MachOAutolinkInspector.parseModuleMap(at: mapURL) {
                hints.merge(mapHints)
            }
        }

        let autoResources = try discoverStaticSliceResources(
            name: name,
            bundleID: bundleID,
            searchDirs: [sliceDir],
            stagingDirectory: stagingDirectory
        )

        return StagedFramework(
            name: name,
            frameworkURL: absArchive,
            bundleID: bundleID,
            linkage: .static,
            staticLibraryURL: absArchive,
            headerSearchPaths: headerDirs,
            moduleMapPaths: moduleMaps,
            autolinkFrameworks: hints.linkedFrameworks,
            autolinkLibraries: hints.linkedLibraries,
            requiresObjCLinkFlag: hints.containsObjCMetadata,
            forceLoadArchiveURL: hints.containsObjCMetadata ? absArchive : nil,
            containsBitcode: hints.containsBitcode,
            autoStagedResources: autoResources
        )
    }

    private static func discoverModuleMaps(under dir: URL) -> [URL] {
        let fm = FileManager.default
        guard let enumerator = fm.enumerator(
            at: dir,
            includingPropertiesForKeys: [.isRegularFileKey],
            options: [.skipsHiddenFiles]
        ) else {
            return []
        }
        var result: [URL] = []
        for case let url as URL in enumerator {
            if url.pathExtension == "modulemap" || url.lastPathComponent == "module.modulemap" {
                result.append(url.standardizedFileURL)
            }
        }
        return result.sorted { $0.nativeFileSystemPath < $1.nativeFileSystemPath }
    }

    /// Discovers nested `.bundle` directories and standalone `PrivacyInfo.xcprivacy` manifests
    /// inside a static XCFramework slice so they are automatically staged into `App.app`.
    public static func discoverStaticSliceResources(
        name: String,
        bundleID: String = "com.example.sdk",
        searchDirs: [URL],
        stagingDirectory: URL
    ) throws -> [BundleResourceCopy] {
        guard isSafeSingleComponent(name) else {
            throw StringError("Unsafe framework name '\(name)' for resource staging.")
        }
        let fm = FileManager.default
        var copies: [BundleResourceCopy] = []
        var seenBundleNames: Set<String> = []
        var standalonePrivacy: URL?

        for dir in searchDirs {
            guard fm.fileExists(atPath: dir.nativeFileSystemPath) else { continue }
            let items = (try? fm.contentsOfDirectory(
                at: dir,
                includingPropertiesForKeys: [.isDirectoryKey],
                options: [.skipsHiddenFiles]
            )) ?? []
            for item in items.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
                let lower = item.lastPathComponent.lowercased()
                if item.pathExtension == "bundle" {
                    if seenBundleNames.insert(lower).inserted {
                        copies.append(BundleResourceCopy(
                            source: item.standardizedFileURL,
                            relativeDestination: item.lastPathComponent
                        ))
                    }
                } else if item.lastPathComponent == "PrivacyInfo.xcprivacy" && standalonePrivacy == nil {
                    standalonePrivacy = item.standardizedFileURL
                }
            }
        }

        // Stage a standalone PrivacyInfo.xcprivacy inside a dedicated <Name>_Privacy.bundle so
        // third-party SDK privacy manifests never collide with App.app/PrivacyInfo.xcprivacy.
        if let privacyURL = standalonePrivacy {
            let privacyBundleName = "\(name)_Privacy.bundle"
            if !seenBundleNames.contains(privacyBundleName.lowercased()) {
                let stagedRoot = stagingDirectory
                    .appendingPathComponent("privacy-bundles", isDirectory: true)
                    .appendingPathComponent(privacyBundleName, isDirectory: true)
                try? fm.removeItem(at: stagedRoot)
                try fm.createDirectory(at: stagedRoot, withIntermediateDirectories: true)
                try fm.copyItem(at: privacyURL, to: stagedRoot.appendingPathComponent("PrivacyInfo.xcprivacy"))
                let privacyBundleID = "\(bundleID).privacy"
                let plist: [String: Any] = [
                    "CFBundleDevelopmentRegion": "en",
                    "CFBundleIdentifier": privacyBundleID,
                    "CFBundleInfoDictionaryVersion": "6.0",
                    "CFBundleName": "\(name)_Privacy",
                    "CFBundlePackageType": "BNDL",
                    "CFBundleShortVersionString": "1.0",
                    "CFBundleVersion": "1",
                ]
                let plistData = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
                try plistData.write(to: stagedRoot.appendingPathComponent("Info.plist"))
                copies.append(BundleResourceCopy(
                    source: stagedRoot,
                    relativeDestination: privacyBundleName
                ))
            }
        }

        return copies
    }

    private static func thinMachO(input: URL, output: URL, architecture: String) async throws {
        guard let lipo = findLipoTool() else {
            throw StringError(
                "Dynamic framework '\(input.lastPathComponent)' is a universal fat binary and requires `llvm-lipo` or `lipo` on PATH to strip unused architectures."
            )
        }
        try await Subprocess.run(
            .path(FilePath(lipo)),
            arguments: [input.nativeFileSystemPath, "-thin", architecture, "-output", output.nativeFileSystemPath],
            environment: HostToolEnvironment.child(),
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()
    }

    private static func findLipoTool(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> String? {
        let fm = FileManager.default
        if let explicit = environment["LLVM_LIPO"], !explicit.isEmpty, fm.isExecutableFile(atPath: explicit) {
            return explicit
        }
        #if os(Windows)
        let sep: Character = ";"
        let names = ["llvm-lipo.exe", "lipo.exe"]
        let pathVal = environment.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }?.value ?? ""
        #else
        let sep: Character = ":"
        let names = ["llvm-lipo", "lipo"] + (14...30).reversed().map { "llvm-lipo-\($0)" }
        let pathVal = environment["PATH"] ?? ""
        #endif
        let dirs = pathVal.split(separator: sep).map(String.init)
        for name in names {
            for dir in dirs where !dir.isEmpty {
                let candidate = URL(fileURLWithPath: dir).appendingPathComponent(name).nativeFileSystemPath
                if fm.isExecutableFile(atPath: candidate) {
                    return candidate
                }
            }
        }
        return nil
    }

    private static func isSafeRelativeSubpath(_ value: String) -> Bool {
        guard !value.isEmpty, !value.hasPrefix("/"), !value.hasPrefix("\\"),
              !value.contains("\\"), !value.contains(":"), !value.contains("\0") else {
            return false
        }
        let parts = value.split(separator: "/")
        return !parts.isEmpty && !parts.contains("..") && !parts.contains(".")
    }

    static func isSafeSingleComponent(_ value: String) -> Bool {
        !value.isEmpty && value != "." && value != ".."
            && !value.contains("/") && !value.contains("\\")
            && !value.contains(":") && !value.contains("\0")
    }

    static func isAbsoluteHostPath(_ raw: String) -> Bool {
        let chars = Array(raw)
        let isWinAbs = chars.count >= 2 && chars[0].isASCII && chars[0].isLetter && chars[1] == ":"
        return raw.hasPrefix("/") || raw.hasPrefix("\\") || isWinAbs || (raw as NSString).isAbsolutePath
    }

    private static func resolvePath(_ raw: String, relativeTo base: URL) -> URL {
        if isAbsoluteHostPath(raw) {
            return URL(fileURLWithPath: raw).standardizedFileURL
        }
        return URL(fileURLWithPath: raw, relativeTo: base).standardizedFileURL
    }
}

/// Parsed SwiftPM `.binaryTarget(...)` entry from `Package.swift`.
public struct SwiftPMBinaryTarget: Sendable, Equatable {
    public let name: String
    public let url: String?
    public let checksum: String?
    public let path: String?

    public init(name: String, url: String? = nil, checksum: String? = nil, path: String? = nil) {
        self.name = name
        self.url = url
        self.checksum = checksum
        self.path = path
    }
}

/// Native Linux/Windows SwiftPM `binaryTarget(name:url:checksum:)` and `binaryTarget(name:path:)`
/// resolver: downloads archives (`https://`, `http://`, `file://`), verifies SHA-256 checksums,
/// caches extracted `.xcframework`s, and feeds them directly into `XCFrameworkResolver` (darwinkit#42).
public enum BinaryTargetResolver {
    public static func parseBinaryTargets(fromPackageSwift url: URL) throws -> [SwiftPMBinaryTarget] {
        let text = try String(contentsOf: url, encoding: .utf8)
        return parseBinaryTargets(fromSource: text)
    }

    public static func parseBinaryTargets(fromSource source: String) -> [SwiftPMBinaryTarget] {
        let stripped = MachOAutolinkInspector.stripCComments(source)
        var results: [SwiftPMBinaryTarget] = []
        var searchStart = stripped.startIndex

        while let range = stripped.range(of: ".binaryTarget", range: searchStart..<stripped.endIndex) {
            var cursor = range.upperBound
            while cursor < stripped.endIndex && stripped[cursor].isWhitespace {
                cursor = stripped.index(after: cursor)
            }
            guard cursor < stripped.endIndex, stripped[cursor] == "(" else {
                searchStart = range.upperBound
                continue
            }
            guard let closeParen = findMatchingParen(in: stripped, openIndex: cursor) else {
                break
            }
            let body = String(stripped[stripped.index(after: cursor)..<closeParen])
            if let parsed = parseBinaryTargetArguments(body) {
                results.append(parsed)
            }
            searchStart = stripped.index(after: closeParen)
        }
        return results
    }

    private static func findMatchingParen(in text: String, openIndex: String.Index) -> String.Index? {
        var idx = text.index(after: openIndex)
        var depth = 1
        var inString = false
        while idx < text.endIndex {
            let ch = text[idx]
            if inString {
                if ch == "\\" {
                    let next = text.index(after: idx)
                    if next < text.endIndex {
                        idx = text.index(after: next)
                        continue
                    }
                } else if ch == "\"" {
                    inString = false
                }
            } else {
                if ch == "\"" {
                    inString = true
                } else if ch == "(" {
                    depth += 1
                } else if ch == ")" {
                    depth -= 1
                    if depth == 0 {
                        return idx
                    }
                }
            }
            idx = text.index(after: idx)
        }
        return nil
    }

    private static func parseBinaryTargetArguments(_ body: String) -> SwiftPMBinaryTarget? {
        let name = extractLabeledStringArgument("name", from: body)
        guard let name, !name.isEmpty else { return nil }
        let url = extractLabeledStringArgument("url", from: body)
        let checksum = extractLabeledStringArgument("checksum", from: body)
        let path = extractLabeledStringArgument("path", from: body)
        if url != nil || path != nil {
            return SwiftPMBinaryTarget(name: name, url: url, checksum: checksum, path: path)
        }
        return nil
    }

    private static func extractLabeledStringArgument(_ label: String, from body: String) -> String? {
        let pattern = "\(label)"
        var searchStart = body.startIndex
        while let range = body.range(of: pattern, range: searchStart..<body.endIndex) {
            if range.lowerBound > body.startIndex {
                let prev = body[body.index(before: range.lowerBound)]
                if prev.isLetter || prev.isNumber || prev == "_" {
                    searchStart = range.upperBound
                    continue
                }
            }
            var cursor = range.upperBound
            while cursor < body.endIndex && body[cursor].isWhitespace {
                cursor = body.index(after: cursor)
            }
            guard cursor < body.endIndex && body[cursor] == ":" else {
                searchStart = range.upperBound
                continue
            }
            cursor = body.index(after: cursor)
            while cursor < body.endIndex && body[cursor].isWhitespace {
                cursor = body.index(after: cursor)
            }
            guard cursor < body.endIndex && body[cursor] == "\"" else {
                searchStart = range.upperBound
                continue
            }
            cursor = body.index(after: cursor)
            var value = ""
            while cursor < body.endIndex {
                let ch = body[cursor]
                if ch == "\\" {
                    let next = body.index(after: cursor)
                    guard next < body.endIndex else { return nil }
                    value.append(body[next])
                    cursor = body.index(after: next)
                } else if ch == "\"" {
                    return value
                } else {
                    value.append(ch)
                    cursor = body.index(after: cursor)
                }
            }
            return nil
        }
        return nil
    }

    /// Resolves parsed SwiftPM binary targets into local `.xcframework` URLs, downloading and
    /// verifying SHA-256 checksums for remote/file URL targets into a persistent cache.
    public static func resolveXCFrameworks(
        targets: [SwiftPMBinaryTarget],
        packageDirectory: URL,
        cacheDirectory: URL? = nil
    ) async throws -> [(name: String, xcframeworkURL: URL)] {
        let cacheRoot = cacheDirectory ?? defaultCacheDirectory()
        let fm = FileManager.default
        var resolved: [(name: String, xcframeworkURL: URL)] = []

        for target in targets {
            if let localPath = target.path, !localPath.isEmpty {
                let url = XCFrameworkResolver.isAbsoluteHostPath(localPath)
                    ? URL(fileURLWithPath: localPath).standardizedFileURL
                    : URL(fileURLWithPath: localPath, relativeTo: packageDirectory).standardizedFileURL
                guard fm.fileExists(atPath: url.nativeFileSystemPath) else {
                    throw StringError("SwiftPM binaryTarget '\(target.name)' path not found at '\(url.nativeFileSystemPath)'.")
                }
                resolved.append((target.name, url))
                continue
            }

            guard let rawURL = target.url, !rawURL.isEmpty,
                  let expectedChecksum = target.checksum?.lowercased(),
                  expectedChecksum.count == 64,
                  expectedChecksum.allSatisfy({ $0.isHexDigit }) else {
                throw StringError(
                    "SwiftPM binaryTarget '\(target.name)' requires a valid 'url' and 64-character SHA-256 'checksum'."
                )
            }

            guard XCFrameworkResolver.isSafeSingleComponent(target.name) else {
                throw StringError("SwiftPM binaryTarget name '\(target.name)' must be a single safe path component.")
            }

            let entryDir = cacheRoot.appendingPathComponent("\(target.name)-\(expectedChecksum)", isDirectory: true)
            let marker = entryDir.appendingPathComponent(".verified")

            if fm.fileExists(atPath: marker.nativeFileSystemPath),
               let cachedXCFW = try findFirstXCFramework(under: entryDir) {
                resolved.append((target.name, cachedXCFW))
                continue
            }

            try fm.createDirectory(at: cacheRoot, withIntermediateDirectories: true)
            let staging = cacheRoot.appendingPathComponent(".tmp-\(target.name)-\(UUID().uuidString)", isDirectory: true)
            try fm.createDirectory(at: staging, withIntermediateDirectories: true)
            defer { try? fm.removeItem(at: staging) }

            let archiveFile = staging.appendingPathComponent("artifact.zip")
            try await fetchArchive(from: rawURL, to: archiveFile)

            let actualChecksum = try sha256Hex(ofFileAt: archiveFile)
            guard actualChecksum == expectedChecksum else {
                throw StringError(
                    "SwiftPM binaryTarget '\(target.name)' SHA-256 checksum mismatch for '\(rawURL)': "
                        + "expected \(expectedChecksum), got \(actualChecksum)."
                )
            }

            let extractDir = staging.appendingPathComponent("unpacked", isDirectory: true)
            try fm.createDirectory(at: extractDir, withIntermediateDirectories: true)
            try await extractZipSafely(archive: archiveFile, to: extractDir)
            try? fm.removeItem(at: archiveFile)

            guard try findFirstXCFramework(under: extractDir) != nil else {
                throw StringError(
                    "SwiftPM binaryTarget '\(target.name)' archive '\(rawURL)' did not contain an .xcframework bundle."
                )
            }
            try Data("\(expectedChecksum)\n".utf8).write(to: extractDir.appendingPathComponent(".verified"))

            if !fm.fileExists(atPath: marker.nativeFileSystemPath) {
                if fm.fileExists(atPath: entryDir.nativeFileSystemPath) {
                    try? fm.removeItem(at: entryDir)
                }
                do {
                    try fm.moveItem(at: extractDir, to: entryDir)
                } catch {
                    // Another concurrent build may have populated the exact same checksum directory.
                    if !fm.fileExists(atPath: marker.nativeFileSystemPath) {
                        throw error
                    }
                }
            }

            guard let finalXCFW = try findFirstXCFramework(under: entryDir) else {
                throw StringError("Cached binaryTarget '\(target.name)' is missing its .xcframework.")
            }
            resolved.append((target.name, finalXCFW))
        }
        return resolved
    }

    public static func sha256Hex(ofFileAt url: URL) throws -> String {
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        var hasher = SHA256()
        while true {
            let chunk = try handle.read(upToCount: 1 << 20) ?? Data()
            if chunk.isEmpty { break }
            hasher.update(data: chunk)
        }
        let digest = hasher.finalize()
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    private static func defaultCacheDirectory(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        #if os(Windows)
        let winEnv: (String) -> String? = { key in
            environment.first(where: { $0.key.caseInsensitiveCompare(key) == .orderedSame })?.value
        }
        if let override = winEnv("XTOOL_BINARY_TARGET_CACHE"), !override.isEmpty {
            return URL(fileURLWithPath: override, isDirectory: true)
        }
        if let dkHome = winEnv("DARWINKIT_HOME"), !dkHome.isEmpty {
            return URL(fileURLWithPath: dkHome, isDirectory: true)
                .appendingPathComponent("cache/binary-targets", isDirectory: true)
        }
        if let xdg = winEnv("XDG_CACHE_HOME"), !xdg.isEmpty {
            return URL(fileURLWithPath: xdg, isDirectory: true)
                .appendingPathComponent("darwinkit/binary-targets", isDirectory: true)
        }
        if let local = winEnv("LOCALAPPDATA"), !local.isEmpty {
            return URL(fileURLWithPath: local, isDirectory: true)
                .appendingPathComponent("darwinkit/cache/binary-targets", isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".cache/darwinkit/binary-targets", isDirectory: true)
        #else
        if let override = environment["XTOOL_BINARY_TARGET_CACHE"], !override.isEmpty {
            return URL(fileURLWithPath: override, isDirectory: true)
        }
        if let xdg = environment["XDG_CACHE_HOME"], !xdg.isEmpty {
            return URL(fileURLWithPath: xdg, isDirectory: true)
                .appendingPathComponent("darwinkit/binary-targets", isDirectory: true)
        }
        if let dkHome = environment["DARWINKIT_HOME"], !dkHome.isEmpty {
            return URL(fileURLWithPath: dkHome, isDirectory: true)
                .appendingPathComponent("cache/binary-targets", isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".cache/darwinkit/binary-targets", isDirectory: true)
        #endif
    }

    private static func fetchArchive(from rawURL: String, to destination: URL) async throws {
        if rawURL.hasPrefix("file://"), let parsed = URL(string: rawURL), parsed.isFileURL {
            guard FileManager.default.fileExists(atPath: parsed.nativeFileSystemPath) else {
                throw StringError("Binary target local file not found: '\(parsed.nativeFileSystemPath)'.")
            }
            try FileManager.default.copyItem(at: parsed, to: destination)
            return
        }
        guard rawURL.hasPrefix("https://") || rawURL.hasPrefix("http://") else {
            throw StringError("Unsupported binaryTarget URL scheme: '\(rawURL)'.")
        }
        #if os(Windows)
        let curlBin = "curl.exe"
        #else
        let curlBin = "curl"
        #endif
        try await Subprocess.run(
            .name(curlBin),
            arguments: [
                "-fsSL",
                "--connect-timeout", "30",
                "--speed-limit", "1024",
                "--speed-time", "60",
                "--retry", "2",
                "--retry-delay", "2",
                "-o", destination.nativeFileSystemPath,
                rawURL,
            ],
            environment: HostToolEnvironment.child(),
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()
    }

    static func extractZipSafely(archive: URL, to destination: URL) async throws {
        // Inspect the ZIP Central Directory directly in Swift BEFORE extracting to block symlink zip-slip,
        // duplicate-entry spoofing, comment desyncs, and non-ZIP format confusion, while permitting safe
        // intra-archive relative symlinks (e.g. versioned macOS .framework slices in multi-platform XCFrameworks).
        let (entries, symlinks) = try await inspectZipArchive(at: archive)
        try validateArchiveSymlinks(entries: entries, symlinks: symlinks)
        #if os(Windows)
        // Cross-check Windows bsdtar's streaming LFH view against the validated Central Directory set
        // so unindexed local file headers cannot be smuggled past Central Directory inspection.
        let tarList = try await Subprocess.run(
            .name("tar.exe"),
            arguments: ["-tf", archive.nativeFileSystemPath],
            environment: HostToolEnvironment.child(),
            output: .string(limit: 4 * 1024 * 1024),
            error: .currentStandardError
        )
        try tarList.checkSuccess()
        let tarEntries = try parseAndValidateArchiveEntries(tarList.standardOutput)
        let cdFoldedSet = Set(try entries.map { try canonicalizeArchivePath($0).lowercased() })
        let tarFoldedSet = Set(try tarEntries.map { try canonicalizeArchivePath($0).lowercased() })
        guard tarEntries.count == entries.count, tarFoldedSet == cdFoldedSet else {
            throw StringError("Refusing zip archive: tar.exe local-header entry list disagrees with Central Directory.")
        }
        try await Subprocess.run(
            .name("tar.exe"),
            arguments: ["-xf", archive.nativeFileSystemPath, "-C", destination.nativeFileSystemPath],
            environment: HostToolEnvironment.child(),
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()
        #else
        try await Subprocess.run(
            .name("unzip"),
            arguments: ["-qq", "-o", archive.nativeFileSystemPath, "-d", destination.nativeFileSystemPath],
            environment: HostToolEnvironment.child(),
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()
        #endif
        try BundleAssembler.verifyNoEscapingSymlinks(inside: destination, allowedRoot: destination)
    }

    private static let archiveModeChars = Set<Character>("-rwxstST")

    private static func isSymlinkModeToken(_ token: Substring) -> Bool {
        token.count >= 7 && token.first == "l" && token.dropFirst().allSatisfy { archiveModeChars.contains($0) }
    }

    private static func escapeUnzipGlobPattern(_ path: String) -> String {
        var out = ""
        out.reserveCapacity(path.count + 8)
        for (idx, ch) in path.enumerated() {
            if idx == 0 && ch == "-" {
                out.append("[-]")
            } else if ch == "[" || ch == "]" || ch == "*" || ch == "?" {
                out.append("[\(ch)]")
            } else if ch == "\\" {
                out.append("\\\\")
            } else {
                out.append(ch)
            }
        }
        return out
    }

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

    static func inspectZipArchive(at archive: URL) async throws -> (entries: [String], symlinks: [(path: String, target: String)]) {
        let fh = try FileHandle(forReadingFrom: archive)
        defer { try? fh.close() }
        let fileSize = try fh.seekToEnd()
        guard fileSize >= 22 else {
            throw StringError("Refusing invalid zip archive '\(archive.lastPathComponent)' (file too small: \(fileSize) bytes).")
        }
        // Reject non-ZIP archives (e.g. .tar/.tar.gz renamed to .zip, which Windows tar.exe would auto-detect).
        let magic = try readExact(fh, offset: 0, length: 4)
        let magicVal = readLE32(magic, 0)
        guard magicVal == 0x0403_4B50 || magicVal == 0x0605_4B50 else {
            throw StringError("Refusing non-ZIP archive '\(archive.lastPathComponent)' (invalid ZIP magic).")
        }

        // Locate End of Central Directory (EOCD) record within the trailing 65557 bytes.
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
            throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': missing End of Central Directory.")
        }

        let diskNum = readLE16(tail, eocdIdx + 4)
        let cdDisk = readLE16(tail, eocdIdx + 6)
        guard diskNum == 0 && cdDisk == 0 else {
            throw StringError("Refusing multi-disk zip archive '\(archive.lastPathComponent)'.")
        }
        let eocdAbs = tailOffset + UInt64(eocdIdx)
        let entriesOnDisk = UInt64(readLE16(tail, eocdIdx + 8))
        var totalEntries = UInt64(readLE16(tail, eocdIdx + 10))
        var cdSize = UInt64(readLE32(tail, eocdIdx + 12))
        var cdOffset = UInt64(readLE32(tail, eocdIdx + 16))

        // Detect ZIP64 EOCD locator even when 32-bit EOCD fields are non-sentinel (prevents hidden ZIP64 desync).
        let locData: Data? = eocdAbs >= 20 ? try readExact(fh, offset: eocdAbs - 20, length: 20) : nil
        let hasZip64Locator = locData.map { readLE32($0, 0) == 0x0706_4B50 } ?? false
        let needsZip64 = (entriesOnDisk == 0xFFFF || totalEntries == 0xFFFF || cdSize == 0xFFFF_FFFF || cdOffset == 0xFFFF_FFFF)
        let expectedCdEnd: UInt64

        if needsZip64 || hasZip64Locator {
            guard let loc = locData, readLE32(loc, 0) == 0x0706_4B50 else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)': missing or bad ZIP64 locator.")
            }
            let z64StartDisk = readLE32(loc, 4)
            let z64TotalDisks = readLE32(loc, 16)
            guard z64StartDisk == 0 && z64TotalDisks == 1 else {
                throw StringError("Refusing multi-disk or invalid ZIP64 archive '\(archive.lastPathComponent)'.")
            }
            let z64Offset = readLE64(loc, 8)
            let locAbs = eocdAbs - 20
            guard z64Offset <= locAbs, locAbs - z64Offset >= 56 else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)': ZIP64 EOCD out of bounds.")
            }
            let z64 = try readExact(fh, offset: z64Offset, length: 56)
            guard readLE32(z64, 0) == 0x0606_4B50 else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)': bad ZIP64 EOCD signature.")
            }
            let z64RecordSize = readLE64(z64, 4)
            guard z64RecordSize >= 44, locAbs - z64Offset >= 12, z64RecordSize == locAbs - z64Offset - 12 else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)': ZIP64 EOCD not adjacent to locator.")
            }
            guard readLE32(z64, 16) == 0 && readLE32(z64, 20) == 0 else {
                throw StringError("Refusing multi-disk ZIP64 EOCD in '\(archive.lastPathComponent)'.")
            }
            let z64EntriesOnDisk = readLE64(z64, 24)
            let z64TotalEntries = readLE64(z64, 32)
            let z64CdSize = readLE64(z64, 40)
            let z64CdOffset = readLE64(z64, 48)
            guard z64EntriesOnDisk == z64TotalEntries else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)': entry count mismatch.")
            }
            guard (entriesOnDisk == 0xFFFF || entriesOnDisk == z64EntriesOnDisk),
                  (totalEntries == 0xFFFF || totalEntries == z64TotalEntries),
                  (cdSize == 0xFFFF_FFFF || cdSize == z64CdSize),
                  (cdOffset == 0xFFFF_FFFF || cdOffset == z64CdOffset) else {
                throw StringError("Refusing malformed ZIP64 archive '\(archive.lastPathComponent)': 32-bit and ZIP64 EOCD mismatch.")
            }
            totalEntries = z64TotalEntries
            cdSize = z64CdSize
            cdOffset = z64CdOffset
            expectedCdEnd = z64Offset
        } else {
            guard entriesOnDisk == totalEntries else {
                throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': entry count mismatch.")
            }
            expectedCdEnd = eocdAbs
        }

        // Require exact Central Directory adjacency to EOCD/ZIP64-EOCD (blocks Info-ZIP G.extra_bytes offset shifting).
        guard totalEntries <= 500_000, cdSize <= 64 * 1024 * 1024,
              cdOffset <= expectedCdEnd, expectedCdEnd - cdOffset == cdSize else {
            throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': Central Directory bounds/adjacency mismatch.")
        }

        let cd = try readExact(fh, offset: cdOffset, length: Int(cdSize))
        var cursor = 0
        var entries: [String] = []
        var seenCanonical: [String: Bool] = [:] // key -> isDirectory
        var symlinkMeta: [(path: String, method: UInt16, compSize: UInt64, uncompSize: UInt64, lfhOffset: UInt64, rawNameBytes: Data)] = []

        for _ in 0..<totalEntries {
            guard cursor + 46 <= cd.count, readLE32(cd, cursor) == 0x0201_4B50 else {
                throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': corrupt Central Directory header.")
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

            let cdExtraStart = nameStart + nameLen
            let cdExtraSlice = Data(cd[cdExtraStart..<(cdExtraStart + extraLen)])
            try validateExtraFields(cdExtraSlice, expectedNameBytes: nameBytes, entryName: rawName, source: "Central Directory")

            // Parse ZIP64 extra field (tag 0x0001) if needed.
            if uncompSize == 0xFFFF_FFFF || compSize == 0xFFFF_FFFF || lfhOffset == 0xFFFF_FFFF {
                var ecur = 0
                while ecur + 4 <= cdExtraSlice.count {
                    let tag = readLE16(cdExtraSlice, ecur)
                    let sz = Int(readLE16(cdExtraSlice, ecur + 2))
                    ecur += 4
                    guard ecur + sz <= cdExtraSlice.count else { break }
                    if tag == 0x0001 {
                        var zcur = ecur
                        if uncompSize == 0xFFFF_FFFF && zcur + 8 <= ecur + sz {
                            uncompSize = readLE64(cdExtraSlice, zcur); zcur += 8
                        }
                        if compSize == 0xFFFF_FFFF && zcur + 8 <= ecur + sz {
                            compSize = readLE64(cdExtraSlice, zcur); zcur += 8
                        }
                        if lfhOffset == 0xFFFF_FFFF && zcur + 8 <= ecur + sz {
                            lfhOffset = readLE64(cdExtraSlice, zcur)
                        }
                        break
                    }
                    ecur += sz
                }
            }

            let canonical = try canonicalizeArchivePath(rawName)
            let folded = canonical.lowercased()
            // Inspect POSIX mode in high 16 bits of extAttr regardless of hostOS (Info-ZIP mapattr maps POSIX modes
            // for multiple creator OS values beyond 3/19; MS-DOS/NTFS attributes only occupy the low 16 bits).
            let unixMode = UInt16((extAttr >> 16) & 0xFFFF)
            let fileType = unixMode & 0o170000
            if fileType == 0o010000 || fileType == 0o020000 || fileType == 0o060000 || fileType == 0o140000 {
                throw StringError("Refusing zip archive containing special device/FIFO/socket entry '\(rawName)'.")
            }
            let isSymlink = (fileType == 0o120000)
            let isDir = !isSymlink && (rawName.hasSuffix("/") || rawName.hasSuffix("\\") || fileType == 0o040000)

            if let prevIsDir = seenCanonical[folded] {
                if !(prevIsDir && isDir) {
                    throw StringError("Refusing zip archive containing duplicate or colliding entry '\(rawName)'.")
                }
            } else {
                seenCanonical[folded] = isDir
            }

            entries.append(rawName)
            // Verify every entry's Local File Header matches its Central Directory metadata & extra fields.
            guard lfhOffset <= fileSize, fileSize - lfhOffset >= 30 else {
                throw StringError("Refusing malformed zip archive: local header out of bounds for '\(rawName)'.")
            }
            let lfh = try readExact(fh, offset: lfhOffset, length: 30)
            guard readLE32(lfh, 0) == 0x0403_4B50 else {
                throw StringError("Refusing malformed zip archive: bad local header signature for '\(rawName)'.")
            }
            let lfhFlags = readLE16(lfh, 6)
            let lfhMethod = readLE16(lfh, 8)
            let lfhCompSize = readLE32(lfh, 18)
            let lfhUncompSize = readLE32(lfh, 22)
            guard lfhMethod == method else {
                throw StringError("Refusing zip archive with mismatched local/central compression method for '\(rawName)'.")
            }
            guard (lfhFlags & 0x0001) == (flags & 0x0001) else {
                throw StringError("Refusing zip archive with mismatched local/central encryption flag for '\(rawName)'.")
            }
            let lfhNameLen = Int(readLE16(lfh, 26))
            let lfhExtraLen = Int(readLE16(lfh, 28))
            let lfhNameOffset = lfhOffset + 30
            guard lfhNameOffset <= fileSize, fileSize - lfhNameOffset >= UInt64(lfhNameLen) + UInt64(lfhExtraLen) else {
                throw StringError("Refusing malformed zip archive: truncated local header for '\(rawName)'.")
            }
            let lfhNameBytes = try readExact(fh, offset: lfhNameOffset, length: lfhNameLen)
            guard lfhNameBytes == nameBytes else {
                throw StringError("Refusing zip archive with mismatched local/central header name for '\(rawName)'.")
            }
            let lfhExtraBytes: Data
            if lfhExtraLen > 0 {
                lfhExtraBytes = try readExact(fh, offset: lfhNameOffset + UInt64(lfhNameLen), length: lfhExtraLen)
                try validateExtraFields(lfhExtraBytes, expectedNameBytes: nameBytes, entryName: rawName, source: "Local File Header")
            } else {
                lfhExtraBytes = Data()
            }

            if isSymlink {
                if (flags & 0x0001) != 0 || (lfhFlags & 0x0001) != 0 {
                    throw StringError("Refusing zip archive containing encrypted symlink entry '\(rawName)'.")
                }
                if uncompSize > 65_536 || compSize > 65_536 {
                    throw StringError("Refusing zip archive containing oversized symlink entry '\(rawName)'.")
                }
                if method == 0 && compSize != uncompSize {
                    throw StringError("Refusing zip archive with STORED symlink size mismatch for '\(rawName)'.")
                }
                var resolvedLfhComp = UInt64(lfhCompSize)
                var resolvedLfhUncomp = UInt64(lfhUncompSize)
                if lfhCompSize == 0xFFFF_FFFF || lfhUncompSize == 0xFFFF_FFFF {
                    var foundZip64Sizes = false
                    var ecur = 0
                    while ecur + 4 <= lfhExtraBytes.count {
                        let tag = readLE16(lfhExtraBytes, ecur)
                        let sz = Int(readLE16(lfhExtraBytes, ecur + 2))
                        ecur += 4
                        guard ecur + sz <= lfhExtraBytes.count else { break }
                        if tag == 0x0001 {
                            guard sz >= 16 else {
                                throw StringError("Refusing zip archive with truncated LFH ZIP64 extra field for symlink '\(rawName)'.")
                            }
                            resolvedLfhUncomp = readLE64(lfhExtraBytes, ecur)
                            resolvedLfhComp = readLE64(lfhExtraBytes, ecur + 8)
                            foundZip64Sizes = true
                            break
                        }
                        ecur += sz
                    }
                    guard foundZip64Sizes else {
                        throw StringError("Refusing zip archive with LFH 0xFFFFFFFF sentinel without ZIP64 extra field for symlink '\(rawName)'.")
                    }
                }
                if (lfhFlags & 0x0008) != 0 {
                    guard (resolvedLfhComp == 0 && resolvedLfhUncomp == 0)
                            || (resolvedLfhComp == compSize && resolvedLfhUncomp == uncompSize) else {
                        throw StringError("Refusing zip archive with data-descriptor local/central symlink size mismatch for '\(rawName)'.")
                    }
                } else {
                    guard resolvedLfhComp == compSize && resolvedLfhUncomp == uncompSize else {
                        throw StringError("Refusing zip archive with local/central symlink size mismatch for '\(rawName)'.")
                    }
                }
                let payloadOffset = lfhNameOffset + UInt64(lfhNameLen) + UInt64(lfhExtraLen)
                symlinkMeta.append((path: rawName, method: method, compSize: compSize, uncompSize: uncompSize, lfhOffset: payloadOffset, rawNameBytes: nameBytes))
            }

            cursor = headerEnd
        }

        // Reject unconsumed trailing Central Directory records beyond totalEntries.
        guard cursor == cd.count else {
            throw StringError("Refusing malformed zip archive '\(archive.lastPathComponent)': trailing Central Directory bytes beyond totalEntries.")
        }

        // Extract symlink targets from already-verified Local File Header payload offsets.
        var symlinks: [(path: String, target: String)] = []
        symlinks.reserveCapacity(symlinkMeta.count)
        for sm in symlinkMeta {
            let payloadOffset = sm.lfhOffset
            guard payloadOffset <= fileSize, fileSize - payloadOffset >= sm.compSize else {
                throw StringError("Refusing malformed zip archive: truncated symlink payload for '\(sm.path)'.")
            }

            let target: String
            if sm.method == 0 {
                let payload = try readExact(fh, offset: payloadOffset, length: Int(sm.compSize))
                guard let decoded = String(data: payload, encoding: .utf8) else {
                    throw StringError("Refusing zip archive containing non-UTF-8 symlink target for '\(sm.path)'.")
                }
                target = decoded
            } else if sm.method == 8 {
                // Rare deflated symlink entry: safe to read via extractor since duplicate entries and LFH/CD parity are verified above.
                #if os(Windows)
                if sm.path.hasPrefix("-") || sm.path.contains(where: { "*?[]".contains($0) }) {
                    throw StringError("Refusing deflated zip symlink with shell/glob metacharacters on Windows: '\(sm.path)'.")
                }
                let res = try await Subprocess.run(
                    .name("tar.exe"),
                    arguments: ["-xOf", archive.nativeFileSystemPath, sm.path],
                    environment: HostToolEnvironment.child(),
                    output: .string(limit: 64 * 1024),
                    error: .currentStandardError
                )
                #else
                let res = try await Subprocess.run(
                    .name("unzip"),
                    arguments: ["-p", archive.nativeFileSystemPath, escapeUnzipGlobPattern(sm.path)],
                    environment: HostToolEnvironment.child(),
                    output: .string(limit: 64 * 1024),
                    error: .currentStandardError
                )
                #endif
                try res.checkSuccess()
                let decoded = res.standardOutput
                guard UInt64(decoded.utf8.count) == sm.uncompSize else {
                    throw StringError("Refusing zip archive: deflated symlink payload length mismatch for '\(sm.path)'.")
                }
                target = decoded
            } else {
                throw StringError("Refusing zip archive symlink '\(sm.path)' with unsupported compression method \(sm.method).")
            }
            symlinks.append((path: sm.path, target: target))
        }

        return (entries: entries, symlinks: symlinks)
    }

    private static func validateExtraFields(
        _ extra: Data,
        expectedNameBytes: Data,
        entryName: String,
        source: String
    ) throws {
        var cur = 0
        while cur + 4 <= extra.count {
            let tag = readLE16(extra, cur)
            let sz = Int(readLE16(extra, cur + 2))
            cur += 4
            guard cur + sz <= extra.count else {
                throw StringError("Refusing malformed zip archive: truncated extra field in \(source) for '\(entryName)'.")
            }
            if tag == 0x7075 {
                // Info-ZIP Unicode Path Extra Field: version (1 byte) + NameCRC32 (4 bytes) + UnicodeName.
                guard sz >= 5, extra[extra.startIndex + cur] == 1 else {
                    throw StringError("Refusing zip archive with malformed Unicode Path extra field (0x7075) in \(source) for '\(entryName)'.")
                }
                let uStart = extra.startIndex + cur + 5
                let uBytes = Data(extra[uStart..<(extra.startIndex + cur + sz)])
                guard uBytes == expectedNameBytes else {
                    throw StringError("Refusing zip archive with mismatched Unicode Path extra field (0x7075) in \(source) for '\(entryName)'.")
                }
            }
            cur += sz
        }
    }

    static func canonicalizeArchivePath(_ raw: String) throws -> String {
        if raw.isEmpty || raw.contains("\0") || raw.contains(":") || raw.contains("\n") || raw.contains("\r") {
            throw StringError("Refusing unsafe zip archive entry '\(raw)'.")
        }
        let normalized = raw.replacingOccurrences(of: "\\", with: "/")
        if normalized.hasPrefix("/") {
            throw StringError("Refusing unsafe zip archive entry '\(raw)'.")
        }
        var canonicalParts: [Substring] = []
        for part in normalized.split(separator: "/", omittingEmptySubsequences: false) {
            if part.isEmpty || part == "." {
                continue
            }
            if part == ".." {
                throw StringError("Refusing zip archive path traversal entry '\(raw)'.")
            }
            canonicalParts.append(part)
        }
        guard !canonicalParts.isEmpty else {
            throw StringError("Refusing empty or dot-only zip archive entry '\(raw)'.")
        }
        return canonicalParts.joined(separator: "/")
    }

    static func validateArchiveModeListing(_ listing: String) throws {
        var entries: [String] = []
        var symlinks: [(path: String, target: String)] = []
        for rawLine in listing.split(whereSeparator: \.isNewline) {
            let line = String(rawLine).trimmingCharacters(in: CharacterSet(charactersIn: "\r"))
            let trimmedStart = line.drop(while: { $0 == " " || $0 == "\t" })
            guard let firstToken = trimmedStart.split(whereSeparator: \.isWhitespace).first else { continue }
            guard isSymlinkModeToken(firstToken) else { continue }
            let rest = extractEntryRemainderAfterTimestamp(String(trimmedStart))
            let parts = rest.components(separatedBy: " -> ")
            guard parts.count == 2 else {
                throw StringError("Refusing zip archive containing symlink entry without unambiguous target: '\(line)'.")
            }
            let linkPath = parts[0]
            let target = parts[1]
            _ = try canonicalizeArchivePath(linkPath)
            entries.append(linkPath)
            symlinks.append((path: linkPath, target: target))
        }
        try validateArchiveSymlinks(entries: entries, symlinks: symlinks)
    }

    private static func extractEntryRemainderAfterTimestamp(_ line: String) -> String {
        // Both `unzip -Z` ("... 26-Dec-16 09:00 path") and `tar -tvf` ("... Dec 16 09:00 path" or "... Dec 16  2026 path")
        // place the entry path immediately after the timestamp/year field.
        if let timeRange = line.range(of: #"\s\d{1,2}:\d{2}\s+"#, options: .regularExpression) {
            return String(line[timeRange.upperBound...])
        }
        if let yearRange = line.range(of: #"\s\d{4}\s+"#, options: .regularExpression) {
            return String(line[yearRange.upperBound...])
        }
        return ""
    }

    static func validateArchiveSymlinks(entries: [String], symlinks: [(path: String, target: String)]) throws {
        // Validate every entry and reject case-folded duplicate / colliding entries across files, dirs, and symlinks.
        var seenCanonical: [String: Bool] = [:]
        var canonicalEntries: [(raw: String, canonical: String)] = []
        canonicalEntries.reserveCapacity(entries.count)
        let symlinkFoldedSet = Set(try symlinks.map { try canonicalizeArchivePath($0.path).lowercased() })

        for rawEntry in entries {
            let canonical = try canonicalizeArchivePath(rawEntry)
            let folded = canonical.lowercased()
            let isDir = !symlinkFoldedSet.contains(folded) && (rawEntry.hasSuffix("/") || rawEntry.hasSuffix("\\"))
            if let prevIsDir = seenCanonical[folded] {
                if !(prevIsDir && isDir) {
                    throw StringError("Refusing zip archive containing duplicate or colliding entry '\(rawEntry)'.")
                }
            } else {
                seenCanonical[folded] = isDir
            }
            canonicalEntries.append((raw: rawEntry, canonical: canonical))
        }

        guard !symlinks.isEmpty else { return }
        var symlinkMap: [String: String] = [:] // lowercased canonical path -> normalized relative target
        symlinkMap.reserveCapacity(symlinks.count)
        var canonicalSymlinks: [(rawPath: String, canonical: String)] = []
        canonicalSymlinks.reserveCapacity(symlinks.count)

        for (rawPath, rawTarget) in symlinks {
            let canonical = try canonicalizeArchivePath(rawPath)
            let folded = canonical.lowercased()
            if rawTarget.isEmpty || rawTarget.contains("\0") || rawTarget.contains(":") || rawTarget.contains("\n") || rawTarget.contains("\r") {
                throw StringError("Refusing zip archive symlink '\(rawPath)' with unsafe target '\(rawTarget)'.")
            }
            let normalizedTarget = rawTarget.replacingOccurrences(of: "\\", with: "/")
            if normalizedTarget.hasPrefix("/") {
                throw StringError("Refusing zip archive symlink '\(rawPath)' -> '\(rawTarget)' with absolute target.")
            }
            if symlinkMap[folded] != nil {
                throw StringError("Refusing zip archive containing duplicate symlink entry '\(rawPath)'.")
            }
            symlinkMap[folded] = normalizedTarget
            canonicalSymlinks.append((rawPath: rawPath, canonical: canonical))
        }

        // 1. Validate every symlink resolves strictly inside the archive root, following chained symlinks (case-folded).
        for item in canonicalSymlinks {
            var currentComponents = item.canonical.split(separator: "/").map(String.init)
            var remaining: [String] = []
            var expansions = 0
            let initialTarget = symlinkMap[item.canonical.lowercased()]!
            currentComponents.removeLast()
            remaining.append(contentsOf: initialTarget.split(separator: "/").map(String.init))
            expansions += 1

            while !remaining.isEmpty {
                let comp = remaining.removeFirst()
                if comp.isEmpty || comp == "." {
                    continue
                }
                if comp == ".." {
                    if currentComponents.isEmpty {
                        throw StringError("Refusing zip archive symlink '\(item.rawPath)' escaping archive root.")
                    }
                    currentComponents.removeLast()
                    continue
                }
                currentComponents.append(comp)
                let candidateFolded = currentComponents.joined(separator: "/").lowercased()
                if let nextTarget = symlinkMap[candidateFolded] {
                    expansions += 1
                    if expansions > 32 {
                        throw StringError("Refusing zip archive symlink '\(item.rawPath)' exceeding max symlink chain depth (possible cycle).")
                    }
                    currentComponents.removeLast()
                    let nextParts = nextTarget.split(separator: "/").map(String.init)
                    remaining.insert(contentsOf: nextParts, at: 0)
                }
            }
        }

        // 2. Reject any archive entry whose canonical parent directory traverses a symlink entry (case-folded).
        for entry in canonicalEntries {
            let parts = entry.canonical.split(separator: "/")
            guard parts.count > 1 else { continue }
            var prefix = ""
            for i in 0..<(parts.count - 1) {
                prefix = prefix.isEmpty ? String(parts[i]) : "\(prefix)/\(parts[i])"
                if symlinkMap[prefix.lowercased()] != nil {
                    throw StringError("Refusing zip archive entry '\(entry.raw)' traversing symlink '\(prefix)'.")
                }
            }
        }
    }

    static func parseAndValidateArchiveEntries(_ listing: String) throws -> [String] {
        var entries: [String] = []
        for rawLine in listing.split(whereSeparator: \.isNewline) {
            let entry = String(rawLine).trimmingCharacters(in: CharacterSet(charactersIn: "\r"))
            guard !entry.isEmpty else { continue }
            _ = try canonicalizeArchivePath(entry)
            entries.append(entry)
        }
        return entries
    }

    static func validateArchiveEntries(_ listing: String) throws {
        _ = try parseAndValidateArchiveEntries(listing)
    }

    private static func findFirstXCFramework(under dir: URL) throws -> URL? {
        let fm = FileManager.default
        guard let enumerator = fm.enumerator(
            at: dir,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) else {
            return nil
        }
        var found: [URL] = []
        for case let url as URL in enumerator {
            if url.pathExtension == "xcframework" {
                found.append(url.standardizedFileURL)
                enumerator.skipDescendants()
            }
        }
        return found.sorted { $0.nativeFileSystemPath < $1.nativeFileSystemPath }.first
    }
}
