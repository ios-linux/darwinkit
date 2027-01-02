import Foundation
#if os(Windows)
import WinSDK
#endif
import XUtils
import Yams

/// Extracts `targets.<target>.info.properties` from an XcodeGen YAML specification.
public enum XcodeGenInfoExtractor {
    public static func extract(specURL: URL, target: String) throws -> [String: PlistValue] {
        let yaml = try String(contentsOf: specURL, encoding: .utf8)
        guard let root = try Yams.load(yaml: yaml) as? [String: Any] else {
            throw StringError("XcodeGen spec at '\(specURL.nativeFileSystemPath)' must be a YAML mapping.")
        }
        guard let targets = root["targets"] as? [String: Any],
              let targetDef = targets[target] as? [String: Any] else {
            throw StringError("XcodeGen spec at '\(specURL.nativeFileSystemPath)' does not define target '\(target)'.")
        }
        guard let info = targetDef["info"] as? [String: Any],
              let properties = info["properties"] as? [String: Any] else {
            throw StringError("XcodeGen target '\(target)' in '\(specURL.nativeFileSystemPath)' does not define 'info.properties'.")
        }
        var result: [String: PlistValue] = [:]
        for (key, value) in properties {
            result[key] = try PlistValue(yamlObject: value)
        }
        return result
    }
}

/// Linkage classification verified from actual framework binary headers, never assumed.
public enum DetectedFrameworkLinkage: String, Sendable, Codable, Equatable {
    case `static`
    case dynamic
}

/// Compiled Swift Export modules and static archives produced from a Kotlin/Native
/// Swift Export target (Kotlin 2.5+) for direct import and linking into an Apple host (#41).
public struct SwiftExportArtifacts: Sendable, Codable, Equatable {
    public let staticLibraries: [URL]
    public let moduleSearchPaths: [URL]
    public let moduleMapPaths: [URL]
    public let headerSearchPaths: [URL]

    public init(
        staticLibraries: [URL],
        moduleSearchPaths: [URL] = [],
        moduleMapPaths: [URL] = [],
        headerSearchPaths: [URL] = []
    ) {
        self.staticLibraries = staticLibraries
        self.moduleSearchPaths = moduleSearchPaths
        self.moduleMapPaths = moduleMapPaths
        self.headerSearchPaths = headerSearchPaths
    }
}

/// Materialized framework input produced by Gradle or supplied as a prebuilt artifact
/// (`.framework`, `.xcframework` static/dynamic framework or static `.a` library, or Swift Export).
public struct StagedFramework: Sendable, Codable, Equatable {
    public let name: String
    public let frameworkURL: URL
    public let bundleID: String
    public let linkage: DetectedFrameworkLinkage
    public let composeResourcesURL: URL?
    public let swiftExport: SwiftExportArtifacts?
    public let staticLibraryURL: URL?
    public let headerSearchPaths: [URL]
    public let moduleMapPaths: [URL]
    public let autolinkFrameworks: [String]
    public let autolinkLibraries: [String]
    public let requiresObjCLinkFlag: Bool
    public let forceLoadArchiveURL: URL?
    public let containsBitcode: Bool
    public let autoStagedResources: [BundleResourceCopy]

    public init(
        name: String,
        frameworkURL: URL,
        bundleID: String,
        linkage: DetectedFrameworkLinkage,
        composeResourcesURL: URL? = nil,
        swiftExport: SwiftExportArtifacts? = nil,
        staticLibraryURL: URL? = nil,
        headerSearchPaths: [URL] = [],
        moduleMapPaths: [URL] = [],
        autolinkFrameworks: [String] = [],
        autolinkLibraries: [String] = [],
        requiresObjCLinkFlag: Bool = false,
        forceLoadArchiveURL: URL? = nil,
        containsBitcode: Bool = false,
        autoStagedResources: [BundleResourceCopy] = []
    ) {
        self.name = name
        self.frameworkURL = frameworkURL
        self.bundleID = bundleID
        self.linkage = linkage
        self.composeResourcesURL = composeResourcesURL
        self.swiftExport = swiftExport
        self.staticLibraryURL = staticLibraryURL
        self.headerSearchPaths = headerSearchPaths
        self.moduleMapPaths = moduleMapPaths
        self.autolinkFrameworks = autolinkFrameworks
        self.autolinkLibraries = autolinkLibraries
        self.requiresObjCLinkFlag = requiresObjCLinkFlag
        self.forceLoadArchiveURL = forceLoadArchiveURL
        self.containsBitcode = containsBitcode
        self.autoStagedResources = autoStagedResources
    }
}

/// Resource copy specification validated against path traversal and collisions.
public struct BundleResourceCopy: Sendable, Codable, Equatable {
    public let source: URL
    public let relativeDestination: String
    public let optional: Bool
    public let mergeDirectory: Bool

    public init(
        source: URL,
        relativeDestination: String,
        optional: Bool = false,
        mergeDirectory: Bool = false
    ) {
        self.source = source
        self.relativeDestination = relativeDestination
        self.optional = optional
        self.mergeDirectory = mergeDirectory
    }
}

/// Sanitized, machine-readable build receipt (zero SDK material, zero secrets).
public struct BuildReceipt: Sendable, Codable, Equatable {
    public struct FrameworkEntry: Sendable, Codable, Equatable {
        public let name: String
        public let bundleID: String
        public let linkage: DetectedFrameworkLinkage
        package var machOUUIDs: [MachOUUID.Slice]?
        public let embedded: Bool
    }

    public let schemaVersion: Int
    public let product: String
    public let bundleID: String
    public let destination: AppleBuildDestination
    public let hostSources: [String]
    package var hostMachOUUIDs: [MachOUUID.Slice]?
    package var dSYMBundleName: String?
    public internal(set) var frameworks: [FrameworkEntry]
    public let stagedResourceCount: Int
    public let appBundlePath: String

    package mutating func recordUUIDs(in bundle: URL, executable: URL) throws {
        hostMachOUUIDs = try MachOUUID.read(from: executable)
        for index in frameworks.indices where frameworks[index].embedded {
            let name = frameworks[index].name
            let binary = bundle.appendingPathComponent("Frameworks/\(name).framework/\(name)")
            frameworks[index].machOUUIDs = try MachOUUID.read(from: binary)
        }
    }
}

/// Shared bundle assembly engine for Option A original-host iOS apps.
public struct BundleAssembler: Sendable {
    package static func processedResourceEntries(_ relative: String, workingDir: URL) throws -> [URL] {
        let fm = FileManager.default
        func canonical(_ url: URL) -> URL {
            url.resolvingSymlinksInPath().standardizedFileURL
        }
        func strictlyInside(_ url: URL, _ parent: URL) -> Bool {
            let path = url.pathComponents
            let prefix = parent.pathComponents
            return path.count > prefix.count && path.starts(with: prefix)
        }
        guard !relative.isEmpty, !relative.hasPrefix("/"),
              !relative.hasPrefix("\\"), !relative.contains("\\"), !relative.contains(":"),
              !relative.split(separator: "/").contains("..") else {
            throw StringError("Expected a relative processed resource directory.")
        }
        let workspace = canonical(workingDir)
        let root = canonical(workspace.appendingPathComponent(relative))
        guard strictlyInside(root, workspace) else {
            throw StringError("Processed resource directory escapes the working directory.")
        }
        var visited: Set<URL> = [root]
        func children(of dir: URL) throws -> [URL] {
            try fm.contentsOfDirectory(at: dir, includingPropertiesForKeys: nil)
        }
        let entries = try children(of: root)
        var pending = entries
        while let entry = pending.popLast() {
            let target = canonical(entry)
            var directory: ObjCBool = false
            guard strictlyInside(target, root), fm.fileExists(atPath: target.nativeFileSystemPath, isDirectory: &directory) else {
                throw StringError("Invalid processed resource entry: " + entry.lastPathComponent)
            }
            if directory.boolValue, visited.insert(target).inserted {
                pending.append(contentsOf: try children(of: target))
            }
        }
        return entries.sorted { $0.lastPathComponent < $1.lastPathComponent }
    }

    public struct Request: Sendable {
        public let product: String
        public let executableName: String
        public let bundleID: String
        public let destination: AppleBuildDestination
        public let executableURL: URL
        public let hostInfoPlistURL: URL?
        public let hostInfoBase: [String: PlistValue]?
        public let infoDefaults: [String: PlistValue]
        public let infoOverrides: [String: PlistValue]
        public let hostSourcePaths: [String]
        public let frameworks: [StagedFramework]
        public let assetInfoURL: URL?
        public let assetInfoData: Data?
        public let resources: [BundleResourceCopy]
        public let marketingVersion: String
        public let buildVersion: String
        public let outputParentDir: URL

        public init(
            product: String,
            executableName: String? = nil,
            bundleID: String,
            destination: AppleBuildDestination,
            executableURL: URL,
            hostInfoPlistURL: URL? = nil,
            hostInfoBase: [String: PlistValue]? = nil,
            infoDefaults: [String: PlistValue] = [:],
            infoOverrides: [String: PlistValue] = [:],
            hostSourcePaths: [String] = [],
            frameworks: [StagedFramework] = [],
            resources: [BundleResourceCopy] = [],
            assetInfoURL: URL? = nil,
            assetInfoData: Data? = nil,
            marketingVersion: String = "1.0.0",
            buildVersion: String = "1",
            outputParentDir: URL
        ) {
            self.product = product
            self.executableName = executableName ?? product
            self.bundleID = bundleID
            self.destination = destination
            self.executableURL = executableURL
            self.hostInfoPlistURL = hostInfoPlistURL
            self.hostInfoBase = hostInfoBase
            self.infoDefaults = infoDefaults
            self.infoOverrides = infoOverrides
            self.hostSourcePaths = hostSourcePaths
            self.frameworks = frameworks
            self.assetInfoURL = assetInfoURL
            self.assetInfoData = assetInfoData
            self.resources = resources
            self.marketingVersion = marketingVersion
            self.buildVersion = buildVersion
            self.outputParentDir = outputParentDir
        }
    }

    public init() {}

    /// Inspects a framework binary's magic and Mach-O/FAT slice headers to distinguish
    /// static archives (including universal FAT archives) from dynamic MH_DYLIB Mach-O binaries.
    public static func detectFrameworkLinkage(
        at frameworkURL: URL,
        name: String,
        architecture: String = "arm64",
        expectedIsSimulator: Bool? = nil,
        expectedPlatform: AppleBuildDestination.Platform? = nil
    ) throws -> DetectedFrameworkLinkage {
        let fm = FileManager.default
        let directBinary = frameworkURL.appendingPathComponent(name)
        let binaryURL: URL
        if fm.fileExists(atPath: directBinary.nativeFileSystemPath) {
            binaryURL = directBinary
        } else {
            let versionedCandidates = [
                frameworkURL.appendingPathComponent("Versions/Current/\(name)"),
                frameworkURL.appendingPathComponent("Versions/A/\(name)"),
            ]
            if let found = versionedCandidates.first(where: { fm.fileExists(atPath: $0.nativeFileSystemPath) }) {
                binaryURL = found
            } else {
                throw StringError("Required framework binary is missing at '\(directBinary.nativeFileSystemPath)'.")
            }
        }
        let binaryPath = binaryURL.nativeFileSystemPath
        let attrs = try fm.attributesOfItem(atPath: binaryPath)
        let fileSize = (attrs[.size] as? NSNumber)?.uint64Value ?? 0
        let handle = try FileHandle(forReadingFrom: binaryURL)
        defer { try? handle.close() }
        guard let header = try handle.read(upToCount: 32), header.count >= 8 else {
            throw StringError("Framework binary '\(binaryPath)' is empty or truncated.")
        }
        let (sliceOffset, sliceSize) = try resolveFatSliceBoundsIfNeeded(
            header: header,
            handle: handle,
            fileSize: fileSize,
            architecture: architecture,
            path: binaryPath
        )
        guard sliceSize >= 8 && sliceOffset <= fileSize && sliceSize <= fileSize - sliceOffset else {
            throw StringError("Framework binary '\(binaryPath)' slice bounds exceed file size or are too small.")
        }
        try handle.seek(toOffset: sliceOffset)
        let readLen = Int(min(UInt64(32), sliceSize))
        guard let sliceHeader = try handle.read(upToCount: readLen), sliceHeader.count == readLen else {
            throw StringError("Framework binary '\(binaryPath)' has a truncated slice header.")
        }
        let linkage = try classifySliceHeader(sliceHeader, architecture: architecture, path: binaryPath)
        if linkage == .dynamic, expectedPlatform != nil || expectedIsSimulator != nil {
            try validateMachOPlatform(
                sliceHeader: sliceHeader,
                handle: handle,
                sliceOffset: sliceOffset,
                sliceSize: sliceSize,
                expectedIsSimulator: expectedIsSimulator ?? expectedPlatform?.isSimulator ?? false,
                expectedPlatform: expectedPlatform,
                path: binaryPath
            )
        }
        return linkage
    }

    private static func expectedCPUType(for architecture: String) -> UInt32 {
        switch architecture {
        case "x86_64": 0x01000007
        case "arm64_32": 0x0200000C
        default: 0x0100000C
        }
    }

    private static func resolveFatSliceBoundsIfNeeded(
        header: Data,
        handle: FileHandle,
        fileSize: UInt64,
        architecture: String,
        path: String
    ) throws -> (offset: UInt64, size: UInt64) {
        let beMagic = readUInt32BE(header, at: 0)
        guard beMagic == 0xCAFEBABE || beMagic == 0xCAFEBABF else {
            return (0, fileSize)
        }
        let isFat64 = beMagic == 0xCAFEBABF
        let nfat = readUInt32BE(header, at: 4)
        guard nfat > 0 && nfat <= 32 else {
            throw StringError("Universal framework binary '\(path)' has invalid slice count \(nfat).")
        }
        let entrySize = isFat64 ? 32 : 20
        let tableBytes = Int(nfat) * entrySize
        guard UInt64(8 + tableBytes) <= fileSize else {
            throw StringError("Universal framework binary '\(path)' has a truncated FAT architecture table.")
        }
        try handle.seek(toOffset: 8)
        guard let table = try handle.read(upToCount: tableBytes), table.count == tableBytes else {
            throw StringError("Universal framework binary '\(path)' could not read full FAT header.")
        }
        let wantCPU = expectedCPUType(for: architecture)
        for idx in 0..<Int(nfat) {
            let base = idx * entrySize
            let cpuType = readUInt32BE(table, at: base)
            let offset: UInt64 = isFat64
                ? readUInt64BE(table, at: base + 8)
                : UInt64(readUInt32BE(table, at: base + 8))
            let size: UInt64 = isFat64
                ? readUInt64BE(table, at: base + 16)
                : UInt64(readUInt32BE(table, at: base + 12))
            if cpuType == wantCPU {
                guard size >= 8 && offset <= fileSize && size <= fileSize - offset else {
                    throw StringError("Universal framework binary '\(path)' has out-of-bounds '\(architecture)' slice.")
                }
                return (offset, size)
            }
        }
        throw StringError("Universal framework binary '\(path)' does not contain a '\(architecture)' slice.")
    }

    private static func classifySliceHeader(
        _ sliceHeader: Data,
        architecture: String,
        path: String
    ) throws -> DetectedFrameworkLinkage {
        let archiveMagic = Data("!<arch>\n".utf8)
        let thinMagic = Data("!<thin>\n".utf8)
        if sliceHeader.starts(with: archiveMagic) || sliceHeader.starts(with: thinMagic) {
            return .static
        }
        let magicBE = readUInt32BE(sliceHeader, at: 0)
        let is32 = magicBE == 0xCEFAEDFE || magicBE == 0xFEEDFACE
        let isLE = magicBE == 0xCFFAEDFE || magicBE == 0xCEFAEDFE
        guard isLE || magicBE == 0xFEEDFACF || magicBE == 0xFEEDFACE else {
            throw StringError("Framework binary '\(path)' has unrecognized binary magic.")
        }
        let minHeaderLen = is32 ? 28 : 32
        guard sliceHeader.count >= minHeaderLen else {
            throw StringError("Framework Mach-O binary '\(path)' is shorter than a Mach-O header.")
        }
        let wantCPU = expectedCPUType(for: architecture)
        let cpuType = isLE ? readUInt32LE(sliceHeader, at: 4) : readUInt32BE(sliceHeader, at: 4)
        guard cpuType == wantCPU else {
            throw StringError("Framework Mach-O binary '\(path)' has cputype \(cpuType), expected '\(architecture)'.")
        }
        let mhDylib: UInt32 = 6
        let fileType = isLE ? readUInt32LE(sliceHeader, at: 12) : readUInt32BE(sliceHeader, at: 12)
        guard fileType == mhDylib else {
            throw StringError("Framework Mach-O binary '\(path)' has filetype \(fileType), expected MH_DYLIB (\(mhDylib)).")
        }
        return .dynamic
    }

    private static func validateMachOPlatform(
        sliceHeader: Data,
        handle: FileHandle,
        sliceOffset: UInt64,
        sliceSize: UInt64,
        expectedIsSimulator: Bool,
        expectedPlatform: AppleBuildDestination.Platform? = nil,
        path: String
    ) throws {
        let magicBE = readUInt32BE(sliceHeader, at: 0)
        let is32 = magicBE == 0xCEFAEDFE || magicBE == 0xFEEDFACE
        let isLE = magicBE == 0xCFFAEDFE || magicBE == 0xCEFAEDFE
        let headerBytes: UInt64 = is32 ? 28 : 32
        let ncmds = isLE ? readUInt32LE(sliceHeader, at: 16) : readUInt32BE(sliceHeader, at: 16)
        let sizeofcmds = UInt64(isLE ? readUInt32LE(sliceHeader, at: 20) : readUInt32BE(sliceHeader, at: 20))
        guard sizeofcmds <= 4 * 1024 * 1024, headerBytes + sizeofcmds <= sliceSize else {
            throw StringError("Framework Mach-O binary '\(path)' has invalid load command bounds.")
        }
        try handle.seek(toOffset: sliceOffset + headerBytes)
        guard let cmdData = try handle.read(upToCount: Int(sizeofcmds)), cmdData.count == Int(sizeofcmds) else {
            throw StringError("Framework Mach-O binary '\(path)' has truncated load commands.")
        }
        let wantPlatform: UInt32 = expectedPlatform?.machOPlatformID ?? (expectedIsSimulator ? 7 : 2)
        var offset = 0
        for _ in 0..<ncmds {
            guard offset + 8 <= cmdData.count else {
                throw StringError("Framework Mach-O binary '\(path)' has truncated load command header.")
            }
            let cmd = isLE ? readUInt32LE(cmdData, at: offset) : readUInt32BE(cmdData, at: offset)
            let cmdSize = Int(isLE ? readUInt32LE(cmdData, at: offset + 4) : readUInt32BE(cmdData, at: offset + 4))
            guard cmdSize >= 8 && offset + cmdSize <= cmdData.count else {
                throw StringError("Framework Mach-O binary '\(path)' has malformed load command size.")
            }
            if cmd == 0x32 && cmdSize >= 12 {
                let platform = isLE ? readUInt32LE(cmdData, at: offset + 8) : readUInt32BE(cmdData, at: offset + 8)
                guard platform == wantPlatform else {
                    throw StringError("Framework Mach-O binary '\(path)' targets platform \(platform), expected \(wantPlatform).")
                }
                return
            }
            if cmd == 0x24 {
                // Legacy LC_VERSION_MIN_MACOSX
                guard wantPlatform == 1 else {
                    throw StringError("Framework Mach-O binary '\(path)' legacy macOS platform does not match destination.")
                }
                return
            }
            if cmd == 0x25 {
                // Legacy LC_VERSION_MIN_IPHONEOS: x86_64 indicates iOS Simulator, arm64 indicates iPhoneOS device.
                let cpuType = isLE ? readUInt32LE(sliceHeader, at: 4) : readUInt32BE(sliceHeader, at: 4)
                let legacyPlatform: UInt32 = cpuType == 0x01000007 ? 7 : 2
                guard legacyPlatform == wantPlatform else {
                    throw StringError("Framework Mach-O binary '\(path)' legacy platform does not match destination.")
                }
                return
            }
            if cmd == 0x2F {
                // Legacy LC_VERSION_MIN_TVOS
                let cpuType = isLE ? readUInt32LE(sliceHeader, at: 4) : readUInt32BE(sliceHeader, at: 4)
                let legacyPlatform: UInt32 = cpuType == 0x01000007 ? 8 : 3
                guard legacyPlatform == wantPlatform else {
                    throw StringError("Framework Mach-O binary '\(path)' legacy tvOS platform does not match destination.")
                }
                return
            }
            if cmd == 0x30 {
                // Legacy LC_VERSION_MIN_WATCHOS
                let cpuType = isLE ? readUInt32LE(sliceHeader, at: 4) : readUInt32BE(sliceHeader, at: 4)
                let legacyPlatform: UInt32 = cpuType == 0x01000007 ? 9 : 4
                guard legacyPlatform == wantPlatform else {
                    throw StringError("Framework Mach-O binary '\(path)' legacy watchOS platform does not match destination.")
                }
                return
            }
            offset += cmdSize
        }
        throw StringError("Framework Mach-O binary '\(path)' lacks an Apple platform load command.")
    }

    private static func readUInt32BE(_ data: Data, at offset: Int) -> UInt32 {
        (UInt32(data[offset]) << 24)
            | (UInt32(data[offset + 1]) << 16)
            | (UInt32(data[offset + 2]) << 8)
            | UInt32(data[offset + 3])
    }

    private static func readUInt32LE(_ data: Data, at offset: Int) -> UInt32 {
        UInt32(data[offset])
            | (UInt32(data[offset + 1]) << 8)
            | (UInt32(data[offset + 2]) << 16)
            | (UInt32(data[offset + 3]) << 24)
    }

    private static func readUInt64BE(_ data: Data, at offset: Int) -> UInt64 {
        (UInt64(readUInt32BE(data, at: offset)) << 32) | UInt64(readUInt32BE(data, at: offset + 4))
    }

    private static func validateSingleComponent(_ value: String, label: String) throws {
        guard !value.isEmpty,
              !value.contains("/"),
              !value.contains("\\"),
              !value.contains(":"),
              value != ".",
              value != ".." else {
            throw StringError("\(label) '\(value)' must be a single path component.")
        }
    }

    private static func isSymlinkOrReparsePoint(_ url: URL) -> Bool {
        if (try? url.resourceValues(forKeys: [.isSymbolicLinkKey]))?.isSymbolicLink == true {
            return true
        }
        #if os(Windows)
        let attrs = url.nativeFileSystemPath.withCString(encodedAs: UTF16.self) { GetFileAttributesW($0) }
        if attrs != INVALID_FILE_ATTRIBUTES && (attrs & UInt32(FILE_ATTRIBUTE_REPARSE_POINT)) != 0 {
            return true
        }
        #endif
        return false
    }

    public func assemble(_ request: Request) throws -> (appURL: URL, receipt: BuildReceipt) {
        let fm = FileManager.default
        try Self.validateSingleComponent(request.product, label: "Product name")
        try Self.validateSingleComponent(request.executableName, label: "Executable name")
        guard fm.fileExists(atPath: request.executableURL.nativeFileSystemPath) else {
            throw StringError("Compiled host executable missing at '\(request.executableURL.nativeFileSystemPath)'.")
        }

        let staging = try TemporaryDirectory(name: "\(request.product).app")
        let appURL = staging.url

        let destExec = appURL.appendingPathComponent(request.executableName)
        try fm.copyItem(at: request.executableURL, to: destExec)
        #if !os(Windows)
        try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: destExec.nativeFileSystemPath)
        #endif

        var frameworkEntries: [BuildReceipt.FrameworkEntry] = []
        for fw in request.frameworks {
            let embedded = fw.linkage == .dynamic
            if embedded {
                try embedDynamicFramework(fw, into: appURL, destination: request.destination)
            }
            frameworkEntries.append(.init(
                name: fw.name,
                bundleID: fw.bundleID,
                linkage: fw.linkage,
                embedded: embedded
            ))
        }

        var stagedDestinations: Set<String> = [
            "info.plist",
            request.executableName.lowercased(),
            "frameworks",
        ]
        var mergedDirectories: Set<String> = []
        var stagedCount = 0
        for item in request.resources {
            let copied = try stageResource(
                item,
                into: appURL,
                seen: &stagedDestinations,
                mergedDirectories: &mergedDirectories
            )
            if copied { stagedCount += 1 }
        }

        let plistData = try buildAppInfoPlist(for: request)
        try plistData.write(to: appURL.appendingPathComponent("Info.plist"))

        try fm.createDirectory(at: request.outputParentDir, withIntermediateDirectories: true)
        let finalAppURL = request.outputParentDir.appendingPathComponent("\(request.product).app")
        try? fm.removeItem(at: finalAppURL)
        try staging.persist(at: finalAppURL)

        let receipt = BuildReceipt(
            schemaVersion: 2,
            product: request.product,
            bundleID: request.bundleID,
            destination: request.destination,
            hostSources: request.hostSourcePaths,
            frameworks: frameworkEntries,
            stagedResourceCount: stagedCount,
            appBundlePath: finalAppURL.nativeFileSystemPath
        )
        return (finalAppURL, receipt)
    }

    private func embedDynamicFramework(
        _ fw: StagedFramework,
        into appURL: URL,
        destination: AppleBuildDestination
    ) throws {
        try Self.validateSingleComponent(fw.name, label: "Framework name")
        let fm = FileManager.default
        let frameworksDir = appURL.appendingPathComponent("Frameworks", isDirectory: true)
        try fm.createDirectory(at: frameworksDir, withIntermediateDirectories: true)
        let destFW = frameworksDir.appendingPathComponent("\(fw.name).framework", isDirectory: true)
        try? fm.removeItem(at: destFW)
        try fm.copyItem(at: fw.frameworkURL, to: destFW)
        try Self.verifyNoEscapingSymlinks(inside: destFW, allowedRoot: appURL)

        let plistURL = destFW.appendingPathComponent("Info.plist")
        var info: [String: Any] = [:]
        if let data = try? Data(contentsOf: plistURL),
           let loaded = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any] {
            info = loaded
        }
        info["CFBundleIdentifier"] = fw.bundleID
        info["CFBundleName"] = fw.name
        info["CFBundleExecutable"] = fw.name
        info["CFBundlePackageType"] = "FMWK"
        info["CFBundleSupportedPlatforms"] = [destination.platform.sdkDirPlatform]
        info["MinimumOSVersion"] = destination.minimumOS
        info["CFBundleInfoDictionaryVersion"] = info["CFBundleInfoDictionaryVersion"] ?? "6.0"
        info["CFBundleShortVersionString"] = info["CFBundleShortVersionString"] ?? "1.0"
        info["CFBundleVersion"] = info["CFBundleVersion"] ?? "1"

        let encoded = try PropertyListSerialization.data(fromPropertyList: info, format: .xml, options: 0)
        try encoded.write(to: plistURL)
    }
}

extension BundleAssembler {
    private func stageResource(
        _ item: BundleResourceCopy,
        into appURL: URL,
        seen: inout Set<String>,
        mergedDirectories: inout Set<String>
    ) throws -> Bool {
        let fm = FileManager.default
        var isDir: ObjCBool = false
        guard fm.fileExists(atPath: item.source.nativeFileSystemPath, isDirectory: &isDir) else {
            if item.optional { return false }
            throw StringError("Required resource not found at '\(item.source.nativeFileSystemPath)'.")
        }
        let cleaned = try Self.validateRelativeDestination(item.relativeDestination)
        let folded = cleaned.lowercased()
        let resolvedRoot = appURL.resolvingSymlinksInPath().nativeFileSystemPath
        let destURL = appURL.appendingPathComponent(cleaned).standardizedFileURL

        if item.mergeDirectory && isDir.boolValue {
            return try mergeDirectoryResource(
                source: item.source,
                cleaned: cleaned,
                folded: folded,
                destURL: destURL,
                appURL: appURL,
                resolvedRoot: resolvedRoot,
                seen: &seen,
                mergedDirectories: &mergedDirectories
            )
        }

        let conflictsSeen = seen.contains {
            $0 == folded || folded.hasPrefix($0 + "/") || $0.hasPrefix(folded + "/")
        }
        let conflictsMerged = mergedDirectories.contains {
            $0 == folded || folded.hasPrefix($0 + "/") || $0.hasPrefix(folded + "/")
        }
        guard !conflictsSeen, !conflictsMerged, seen.insert(folded).inserted else {
            throw StringError("Resource destination collision or reserved path at '\(cleaned)'.")
        }

        try fm.createDirectory(at: destURL.deletingLastPathComponent(), withIntermediateDirectories: true)
        let resolvedParent = destURL.deletingLastPathComponent().resolvingSymlinksInPath().nativeFileSystemPath
        guard Self.isInside(resolvedParent, root: resolvedRoot) else {
            throw StringError("Resource destination '\(item.relativeDestination)' escapes app bundle.")
        }
        try fm.copyItem(at: item.source, to: destURL)
        try Self.verifyNoEscapingSymlinks(inside: destURL, allowedRoot: appURL)
        return true
    }

    // swiftlint:disable:next function_parameter_count
    private func mergeDirectoryResource(
        source: URL,
        cleaned: String,
        folded: String,
        destURL: URL,
        appURL: URL,
        resolvedRoot: String,
        seen: inout Set<String>,
        mergedDirectories: inout Set<String>
    ) throws -> Bool {
        let fm = FileManager.default
        let blocksAncestorOrSelf = seen.contains { $0 == folded || folded.hasPrefix($0 + "/") }
        let blocksUnmergedChild = !mergedDirectories.contains(folded)
            && seen.contains { $0.hasPrefix(folded + "/") }
        let blocksNestedMerged = mergedDirectories.contains {
            $0 != folded && (folded.hasPrefix($0 + "/") || $0.hasPrefix(folded + "/"))
        }
        guard !blocksAncestorOrSelf, !blocksUnmergedChild, !blocksNestedMerged else {
            throw StringError("Resource destination collision or reserved path at '\(cleaned)'.")
        }

        try fm.createDirectory(at: destURL, withIntermediateDirectories: true)
        let resolvedDest = destURL.resolvingSymlinksInPath().nativeFileSystemPath
        guard Self.isInside(resolvedDest, root: resolvedRoot) else {
            throw StringError("Resource destination '\(cleaned)' escapes app bundle.")
        }
        mergedDirectories.insert(folded)

        let sourcePath = source.standardizedFileURL.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
        let prefix = sourcePath.hasSuffix("/") ? sourcePath : sourcePath + "/"
        guard let enumerator = fm.enumerator(
            at: source,
            includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey]
        ) else {
            return true
        }
        for case let child as URL in enumerator {
            let values = try child.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
            let childPath = child.standardizedFileURL.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
            guard childPath.hasPrefix(prefix) else { continue }
            let relChild = String(childPath.dropFirst(prefix.count))
            let targetURL = destURL.appendingPathComponent(relChild).standardizedFileURL
            if values.isDirectory == true && !Self.isSymlinkOrReparsePoint(child) {
                try fm.createDirectory(at: targetURL, withIntermediateDirectories: true)
                continue
            }
            let childFolded = "\(folded)/\(relChild.lowercased())"
            guard seen.insert(childFolded).inserted else {
                throw StringError("Resource destination collision at '\(cleaned)/\(relChild)'.")
            }
            try fm.createDirectory(at: targetURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            try fm.copyItem(at: child, to: targetURL)
            try Self.verifyNoEscapingSymlinks(inside: targetURL, allowedRoot: appURL)
        }
        return true
    }

    static func verifyNoEscapingSymlinks(inside target: URL, allowedRoot: URL) throws {
        let fm = FileManager.default
        let rootPath = allowedRoot.resolvingSymlinksInPath().nativeFileSystemPath
        let checkURL: (URL) throws -> Void = { candidate in
            let resolved = candidate.resolvingSymlinksInPath().nativeFileSystemPath
            guard isInside(resolved, root: rootPath),
                  try symlinkChainStaysInside(candidate, root: rootPath) else {
                throw StringError("Staged symlink '\(candidate.lastPathComponent)' escapes bundle root.")
            }
        }
        try checkURL(target)
        var isDir: ObjCBool = false
        guard fm.fileExists(atPath: target.nativeFileSystemPath, isDirectory: &isDir), isDir.boolValue else { return }
        if let enumerator = fm.enumerator(at: target, includingPropertiesForKeys: [.isSymbolicLinkKey]) {
            for case let child as URL in enumerator {
                if Self.isSymlinkOrReparsePoint(child) {
                    try checkURL(child)
                }
            }
        }
    }

    private static func isAbsoluteLinkDestination(_ destination: String) -> Bool {
        if destination.hasPrefix("/") || destination.hasPrefix("\\") {
            return true
        }
        let chars = Array(destination)
        return chars.count >= 2 && chars[0].isASCII && chars[0].isLetter && chars[1] == ":"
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

    /// Follows `url`'s symlink chain by hand: `resolvingSymlinksInPath` leaves a dangling link (or one whose target
    /// is made later) as it is, inside the root, even when it points out of it. Each hop's target is taken
    /// lexically against its folder (itself resolved) and must stay inside `root`; a chain of 40 hops is a loop.
    static func symlinkChainStaysInside(_ url: URL, root: String) throws -> Bool {
        let fm = FileManager.default
        var current = url
        for _ in 0..<40 {
            guard (try? current.resourceValues(forKeys: [.isSymbolicLinkKey]))?.isSymbolicLink == true else {
                return true
            }
            let destination = try fm.destinationOfSymbolicLink(atPath: current.nativeFileSystemPath)
            let folder = current.deletingLastPathComponent().resolvingSymlinksInPath()
            let next = (isAbsoluteLinkDestination(destination)
                ? URL(fileURLWithPath: destination)
                : folder.appendingPathComponent(destination)).standardizedFileURL
            guard isInside(next.nativeFileSystemPath, root: root) else { return false }
            current = next
        }
        return false
    }

    public static func validateRelativeDestination(_ path: String) throws -> String {
        guard !path.contains("\\"), !path.contains(":") else {
            throw StringError("Resource destination '\(path)' contains forbidden Windows path syntax.")
        }
        let trimmed = path.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard !trimmed.isEmpty else {
            throw StringError("Resource destination path must not be empty.")
        }
        let parts = trimmed.split(separator: "/").map(String.init)
        guard !parts.contains("..") && !parts.contains(".") else {
            throw StringError("Resource destination '\(path)' contains forbidden traversal segment.")
        }
        return parts.joined(separator: "/")
    }

    private func buildAppInfoPlist(for request: Request) throws -> Data {
        var info: [String: Any] = [
            "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleDevelopmentRegion": "en",
            "CFBundleVersion": request.buildVersion,
            "CFBundleShortVersionString": request.marketingVersion,
            "MinimumOSVersion": request.destination.minimumOS,
            "CFBundleIdentifier": request.bundleID,
            "CFBundleName": request.product,
            "CFBundleExecutable": request.executableName,
            "CFBundleDisplayName": request.product,
            "CFBundlePackageType": "APPL",
            "UIDeviceFamily": [1, 2],
        ]

        let vars: [String: String] = [
            "PRODUCT_NAME": request.product,
            "EXECUTABLE_NAME": request.executableName,
            "PRODUCT_BUNDLE_IDENTIFIER": request.bundleID,
            "DEVELOPMENT_LANGUAGE": "en",
            "MARKETING_VERSION": request.marketingVersion,
            "CURRENT_PROJECT_VERSION": request.buildVersion,
            "PRODUCT_BUNDLE_PACKAGE_TYPE": "APPL",
        ]

        if let hostPlistURL = request.hostInfoPlistURL {
            let data = try Data(contentsOf: hostPlistURL)
            guard let raw = try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any] else {
                throw StringError("Host Info.plist at '\(hostPlistURL.nativeFileSystemPath)' is not a dictionary.")
            }
            for (key, value) in raw {
                info[key] = Self.expandXcodeVariables(value, variables: vars)
            }
        } else if let hostInfoBase = request.hostInfoBase {
            for (key, value) in hostInfoBase {
                info[key] = Self.expandXcodeVariables(value.toPropertyListObject(), variables: vars)
            }
        }

        for (key, value) in request.infoDefaults where info[key] == nil {
            info[key] = Self.expandXcodeVariables(value.toPropertyListObject(), variables: vars)
        }
        for (key, value) in request.infoOverrides {
            info[key] = Self.expandXcodeVariables(value.toPropertyListObject(), variables: vars)
        }

        if info["UILaunchScreen"] == nil, info["UILaunchStoryboardName"] == nil {
            info["UILaunchScreen"] = [String: Any]()
        }

        let assetPlistData: Data?
        if let preloaded = request.assetInfoData {
            assetPlistData = preloaded
        } else if let url = request.assetInfoURL {
            assetPlistData = try ResourceOutput.readRegularFile(url)
        } else {
            assetPlistData = nil
        }
        if let data = assetPlistData {
            guard let partial = try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any] else {
                throw StringError("Expected an actool partial plist dictionary.")
            }
            info.merge(partial) { _, compiled in compiled }
        }

        // Enforce destination invariants after merging host plist.
        info["CFBundleIdentifier"] = request.bundleID
        info["CFBundleExecutable"] = request.executableName
        info["CFBundlePackageType"] = "APPL"
        info["CFBundleSupportedPlatforms"] = [request.destination.platform.sdkDirPlatform]
        if request.destination.platform == .macos {
            info["LSMinimumSystemVersion"] = request.destination.minimumOS
            info.removeValue(forKey: "LSRequiresIPhoneOS")
            info.removeValue(forKey: "UIDeviceFamily")
            info.removeValue(forKey: "MinimumOSVersion")
            info.removeValue(forKey: "UIRequiredDeviceCapabilities")
        } else {
            info["MinimumOSVersion"] = request.destination.minimumOS
            info["LSRequiresIPhoneOS"] = true
            if !request.destination.isSimulator {
                info["UIRequiredDeviceCapabilities"] = ["arm64"]
            }
        }

        return try PropertyListSerialization.data(fromPropertyList: info, format: .xml, options: 0)
    }

    public static func expandXcodeVariables(_ value: Any, variables: [String: String]) -> Any {
        if let str = value as? String {
            var expanded = str
            for (key, replacement) in variables {
                expanded = expanded.replacingOccurrences(of: "$(\(key))", with: replacement)
                expanded = expanded.replacingOccurrences(of: "${\(key)}", with: replacement)
            }
            return expanded
        }
        if let arr = value as? [Any] {
            return arr.map { expandXcodeVariables($0, variables: variables) }
        }
        if let dict = value as? [String: Any] {
            return dict.mapValues { expandXcodeVariables($0, variables: variables) }
        }
        return value
    }

    /// Default 10-character team identifier prefix synthesized for simulator builds
    /// when no explicit team/application-identifier is configured (matching Xcode's
    /// simulator entitlement shape so Keychain APIs succeed in x86sim).
    public static let defaultSimulatorTeamPrefix = "SIMULATOR0"

    /// Merges optional base entitlements plist with `entitlementsOverrides` and
    /// simulator-only `simulatorEntitlementsOverrides`. When `isSimulator == true`
    /// and a non-empty `bundleID` is supplied, fills in default simulator
    /// `application-identifier` and `keychain-access-groups` entitlements if not
    /// explicitly set (and expands `$(AppIdentifierPrefix)` / `$(TeamIdentifierPrefix)` /
    /// `$(CFBundleIdentifier)` / `$(PRODUCT_BUNDLE_IDENTIFIER)` variables).
    /// Simulator overrides and simulator defaults are strictly ignored when
    /// `isSimulator == false` so fake simulator team prefixes never leak into
    /// physical-device builds.
    public static func resolveEntitlementsData(
        entitlementsURL: URL?,
        overrides: [String: PlistValue]? = nil,
        simulatorOverrides: [String: PlistValue]? = nil,
        isSimulator: Bool,
        bundleID: String? = nil
    ) throws -> Data? {
        let effectiveGeneral = overrides ?? [:]
        let effectiveSim = isSimulator ? (simulatorOverrides ?? [:]) : [:]
        let trimmedBundleID = bundleID?.trimmingCharacters(in: .whitespacesAndNewlines)
        let effectiveBundleID = (trimmedBundleID?.isEmpty == false) ? trimmedBundleID : nil
        let synthesizeSimDefaults = isSimulator && effectiveBundleID != nil

        if entitlementsURL == nil && effectiveGeneral.isEmpty && effectiveSim.isEmpty && !synthesizeSimDefaults {
            return nil
        }

        var merged: [String: Any] = [:]
        if let entitlementsURL {
            let data = try Data(contentsOf: entitlementsURL)
            guard let parsed = try PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any] else {
                throw StringError("Entitlements plist at '\(entitlementsURL.nativeFileSystemPath)' is not a dictionary.")
            }
            merged = parsed
        }
        for (key, value) in effectiveGeneral {
            merged[key] = value.toPropertyListObject()
        }
        for (key, value) in effectiveSim {
            merged[key] = value.toPropertyListObject()
        }

        if let bid = effectiveBundleID, isSimulator {
            // Expand bundle-ID variables first so custom `application-identifier = "TEAM.$(CFBundleIdentifier)"`
            // preserves its explicit team ID when deriving `$(AppIdentifierPrefix)`.
            let bundleVars: [String: String] = [
                "CFBundleIdentifier": bid,
                "PRODUCT_BUNDLE_IDENTIFIER": bid,
            ]
            merged = merged.mapValues { Self.expandXcodeVariables($0, variables: bundleVars) }
            let teamPrefix = Self.simulatorAppIdentifierPrefix(from: merged, bundleID: bid)
            let teamVars: [String: String] = [
                "AppIdentifierPrefix": teamPrefix,
                "TeamIdentifierPrefix": teamPrefix,
            ]
            merged = merged.mapValues { Self.expandXcodeVariables($0, variables: teamVars) }
            let defaultAppID = "\(teamPrefix)\(bid)"
            if merged["application-identifier"] == nil {
                merged["application-identifier"] = defaultAppID
            }
            if merged["keychain-access-groups"] == nil {
                merged["keychain-access-groups"] = [defaultAppID]
            }
        }

        return try PropertyListSerialization.data(fromPropertyList: merged, format: .xml, options: 0)
    }

    private static func simulatorAppIdentifierPrefix(
        from entitlements: [String: Any],
        bundleID: String
    ) -> String {
        if let rawAppID = entitlements["application-identifier"] as? String,
           !rawAppID.contains("$("),
           !rawAppID.contains("${") {
            let suffix = ".\(bundleID)"
            if rawAppID.hasSuffix(suffix) {
                let team = String(rawAppID.dropLast(suffix.count))
                if !team.isEmpty, team.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber) }) {
                    return "\(team)."
                }
            } else if let dot = rawAppID.firstIndex(of: ".") {
                let team = String(rawAppID[..<dot])
                if !team.isEmpty, team.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber) }) {
                    return "\(team)."
                }
            }
        }
        return "\(defaultSimulatorTeamPrefix)."
    }

    /// Reads the raw bytes of the `__TEXT,__entitlements` section from a 64-bit
    /// Mach-O executable (thin or fat), returning `nil` if absent or malformed.
    public static func extractMachOEntitlementsSection(from executableURL: URL) -> Data? {
        guard let data = try? Data(contentsOf: executableURL), data.count >= 32 else {
            return nil
        }
        func readU32LE(_ off: Int) -> UInt32? {
            guard off >= 0, off + 4 <= data.count else { return nil }
            return UInt32(data[off])
                | (UInt32(data[off + 1]) << 8)
                | (UInt32(data[off + 2]) << 16)
                | (UInt32(data[off + 3]) << 24)
        }
        func readU32BE(_ off: Int) -> UInt32? {
            guard off >= 0, off + 4 <= data.count else { return nil }
            return (UInt32(data[off]) << 24)
                | (UInt32(data[off + 1]) << 16)
                | (UInt32(data[off + 2]) << 8)
                | UInt32(data[off + 3])
        }
        func readU64LE(_ off: Int) -> UInt64? {
            guard let lo = readU32LE(off), let hi = readU32LE(off + 4) else { return nil }
            return UInt64(lo) | (UInt64(hi) << 32)
        }
        func readU64BE(_ off: Int) -> UInt64? {
            guard let hi = readU32BE(off), let lo = readU32BE(off + 4) else { return nil }
            return (UInt64(hi) << 32) | UInt64(lo)
        }
        func readCString(_ off: Int, maxLen: Int) -> String? {
            guard off >= 0, off + maxLen <= data.count else { return nil }
            let slice = data[off ..< (off + maxLen)]
            let trimmed = slice.prefix { $0 != 0 }
            return String(decoding: trimmed, as: UTF8.self)
        }
        func extractThin(at baseOffset: Int, sliceEnd: Int) -> Data? {
            guard baseOffset >= 0,
                  sliceEnd <= data.count,
                  baseOffset + 32 <= sliceEnd,
                  readU32LE(baseOffset) == 0xFEED_FACF, // MH_MAGIC_64
                  let ncmds = readU32LE(baseOffset + 16),
                  let sizeofcmds = readU32LE(baseOffset + 20),
                  UInt64(sizeofcmds) <= UInt64(sliceEnd - baseOffset - 32) else {
                return nil
            }
            let cmdsStart = baseOffset + 32
            let cmdsEnd = cmdsStart + Int(sizeofcmds)
            var offset = cmdsStart
            for _ in 0 ..< ncmds {
                guard offset + 8 <= cmdsEnd,
                      let cmd = readU32LE(offset),
                      let cmdsize = readU32LE(offset + 4),
                      cmdsize >= 8,
                      UInt64(cmdsize) <= UInt64(cmdsEnd - offset) else {
                    break
                }
                let cmdEnd = offset + Int(cmdsize)
                if cmd == 0x19, cmdsize >= 72, // LC_SEGMENT_64
                   readCString(offset + 8, maxLen: 16) == "__TEXT",
                   let nsects = readU32LE(offset + 64) {
                    var secOff = offset + 72
                    for _ in 0 ..< nsects {
                        guard secOff + 80 <= cmdEnd else { break }
                        if readCString(secOff, maxLen: 16) == "__entitlements",
                           readCString(secOff + 16, maxLen: 16) == "__TEXT",
                           let secSize = readU64LE(secOff + 40),
                           let fileOff = readU32LE(secOff + 48),
                           secSize > 0,
                           secSize <= UInt64(sliceEnd - baseOffset),
                           UInt64(fileOff) <= UInt64(sliceEnd - baseOffset) {
                            let (start, startOverflow) = baseOffset.addingReportingOverflow(Int(fileOff))
                            let (end, endOverflow) = start.addingReportingOverflow(Int(secSize))
                            if !startOverflow, !endOverflow, start >= baseOffset, end >= start, end <= sliceEnd {
                                return Data(data[start ..< end])
                            }
                        }
                        secOff += 80
                    }
                }
                offset = cmdEnd
            }
            return nil
        }

        guard let magic = readU32LE(0) else { return nil }
        if magic == 0xFEED_FACF {
            return extractThin(at: 0, sliceEnd: data.count)
        }
        if magic == 0xBEBA_FECA || magic == 0xBFBA_FECA { // FAT_CIGAM (32-bit) / FAT_CIGAM_64
            let isFat64 = (magic == 0xBFBA_FECA)
            let entryStride = isFat64 ? 32 : 20
            guard let nfat = readU32BE(4), nfat > 0, nfat <= 64 else { return nil }
            let tableBytes = Int(nfat) * entryStride
            guard 8 + tableBytes <= data.count else { return nil }
            var slices: [(cpu: UInt32, start: Int, end: Int)] = []
            for idx in 0 ..< Int(nfat) {
                let entryOff = 8 + idx * entryStride
                guard let cpu = readU32BE(entryOff) else { continue }
                let sliceStartU64: UInt64?
                let sliceSizeU64: UInt64?
                if isFat64 {
                    sliceStartU64 = readU64BE(entryOff + 8)
                    sliceSizeU64 = readU64BE(entryOff + 16)
                } else {
                    sliceStartU64 = readU32BE(entryOff + 8).map(UInt64.init)
                    sliceSizeU64 = readU32BE(entryOff + 12).map(UInt64.init)
                }
                guard let sStart = sliceStartU64, let sSize = sliceSizeU64,
                      sStart <= UInt64(data.count),
                      sSize <= UInt64(data.count) - sStart else {
                    continue
                }
                slices.append((cpu, Int(sStart), Int(sStart + sSize)))
            }
            // Prefer CPU_TYPE_ARM64 (0x0100000C) with MH_MAGIC_64, then first valid 64-bit slice.
            for slice in slices where slice.cpu == 0x0100_000C {
                if let found = extractThin(at: slice.start, sliceEnd: slice.end) {
                    return found
                }
            }
            for slice in slices where slice.cpu != 0x0100_000C {
                if let found = extractThin(at: slice.start, sliceEnd: slice.end) {
                    return found
                }
            }
        }
        return nil
    }
}
