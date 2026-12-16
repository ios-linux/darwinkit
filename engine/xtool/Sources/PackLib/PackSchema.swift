import Foundation
import Yams
import XUtils

/// Strongly typed, `Sendable` property-list value used for `Info.plist` and
/// entitlements overrides in `xtool.yml` v2.
public enum PlistValue: Codable, Sendable, Equatable {
    case string(String)
    case bool(Bool)
    case int(Int)
    case double(Double)
    case array([PlistValue])
    case dictionary([String: PlistValue])

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if let value = try? container.decode(Bool.self) {
            self = .bool(value)
        } else if let value = try? container.decode(Int.self) {
            self = .int(value)
        } else if let value = try? container.decode(Double.self) {
            self = .double(value)
        } else if let value = try? container.decode(String.self) {
            self = .string(value)
        } else if let value = try? container.decode([PlistValue].self) {
            self = .array(value)
        } else if let value = try? container.decode([String: PlistValue].self) {
            self = .dictionary(value)
        } else {
            throw DecodingError.dataCorruptedError(
                in: container,
                debugDescription: "Unsupported property-list value type."
            )
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .string(let value): try container.encode(value)
        case .bool(let value): try container.encode(value)
        case .int(let value): try container.encode(value)
        case .double(let value): try container.encode(value)
        case .array(let value): try container.encode(value)
        case .dictionary(let value): try container.encode(value)
        }
    }

    /// Converts a dynamic object produced by `Yams.load(yaml:)` into a `PlistValue`.
    public init(yamlObject: Any) throws {
        if type(of: yamlObject) == Bool.self, let value = yamlObject as? Bool {
            self = .bool(value)
        } else if type(of: yamlObject) == Int.self, let value = yamlObject as? Int {
            self = .int(value)
        } else if type(of: yamlObject) == Double.self, let value = yamlObject as? Double {
            self = .double(value)
        } else if let value = yamlObject as? String {
            self = .string(value)
        } else if let value = yamlObject as? [Any] {
            self = .array(try value.map { try PlistValue(yamlObject: $0) })
        } else if let value = yamlObject as? [String: Any] {
            var dict: [String: PlistValue] = [:]
            for (k, v) in value {
                dict[k] = try PlistValue(yamlObject: v)
            }
            self = .dictionary(dict)
        } else {
            throw StringError("Unsupported YAML property-list value of type \(type(of: yamlObject)).")
        }
    }

    public func toPropertyListObject() -> Any {
        switch self {
        case .string(let value): return value
        case .bool(let value): return value
        case .int(let value): return value
        case .double(let value): return value
        case .array(let value): return value.map { $0.toPropertyListObject() }
        case .dictionary(let value): return value.mapValues { $0.toPropertyListObject() }
        }
    }
}

public struct PackSchemaBase: Codable, Sendable {
    public enum Version: Int, Codable, Sendable {
        case v1 = 1
        case v2 = 2
    }

    public enum FrameworkProducerKind: String, Codable, Sendable {
        case gradle
        case prebuilt
    }

    public enum FrameworkLinkageMode: String, Codable, Sendable {
        case fromGradle
        case `static`
        case dynamic
    }

    public enum FrameworkArtifactKind: String, Codable, Sendable {
        case framework
        case swiftExport
    }

    public struct OriginalHost: Codable, Sendable, Equatable {
        public var project: String?
        public var target: String?
        public var moduleName: String?
        public var executableName: String?
        public var sources: [String]?
        public var assetCatalogs: [String]?
        public var appIcon: String?
        public var storyboards: [String]?
        public var stringsFiles: [String]?
        public var stringsOverrides: [String: String]?
        public var processedResourcesDirectory: String?
        public var bridgingHeader: String?
        public var prefixHeader: String?
        public var infoPath: String?
        public var xcodegenSpecPath: String?
        public var xcodegenTarget: String?
        public var infoDefaults: [String: PlistValue]?
        public var infoOverrides: [String: PlistValue]?
        public var entitlementsPath: String?
        public var entitlementsOverrides: [String: PlistValue]?
        public var simulatorEntitlementsOverrides: [String: PlistValue]?
        public var deploymentTarget: String?
        public var marketingVersion: String?
        public var buildVersion: String?
        public var emitDSYM: Bool?
        public var lto: String?
        public var swiftLanguageMode: String?
        public var swiftDefines: [String]?
        public var debugSwiftDefines: [String]?
        public var releaseSwiftDefines: [String]?
        public var linkedFrameworks: [String]?
        public var linkedLibraries: [String]?
        public var headerSearchPaths: [String]?
        public var extraObjCFlags: [String]?
        public var extraSwiftFlags: [String]?
        public var extraLinkerFlags: [String]?

        public init(
            project: String? = nil,
            target: String? = nil,
            moduleName: String? = nil,
            executableName: String? = nil,
            sources: [String]? = nil,
            assetCatalogs: [String]? = nil,
            appIcon: String? = nil,
            storyboards: [String]? = nil,
            stringsFiles: [String]? = nil,
            stringsOverrides: [String: String]? = nil,
            processedResourcesDirectory: String? = nil,
            bridgingHeader: String? = nil,
            prefixHeader: String? = nil,
            infoPath: String? = nil,
            xcodegenSpecPath: String? = nil,
            xcodegenTarget: String? = nil,
            infoDefaults: [String: PlistValue]? = nil,
            infoOverrides: [String: PlistValue]? = nil,
            entitlementsPath: String? = nil,
            entitlementsOverrides: [String: PlistValue]? = nil,
            simulatorEntitlementsOverrides: [String: PlistValue]? = nil,
            deploymentTarget: String? = nil,
            marketingVersion: String? = nil,
            buildVersion: String? = nil,
            emitDSYM: Bool? = nil,
            lto: String? = nil,
            swiftLanguageMode: String? = nil,
            swiftDefines: [String]? = nil,
            debugSwiftDefines: [String]? = nil,
            releaseSwiftDefines: [String]? = nil,
            linkedFrameworks: [String]? = nil,
            linkedLibraries: [String]? = nil,
            headerSearchPaths: [String]? = nil,
            extraObjCFlags: [String]? = nil,
            extraSwiftFlags: [String]? = nil,
            extraLinkerFlags: [String]? = nil
        ) {
            self.project = project
            self.target = target
            self.moduleName = moduleName
            self.executableName = executableName
            self.sources = sources
            self.assetCatalogs = assetCatalogs
            self.appIcon = appIcon
            self.storyboards = storyboards
            self.stringsFiles = stringsFiles
            self.stringsOverrides = stringsOverrides
            self.processedResourcesDirectory = processedResourcesDirectory
            self.bridgingHeader = bridgingHeader
            self.prefixHeader = prefixHeader
            self.infoPath = infoPath
            self.xcodegenSpecPath = xcodegenSpecPath
            self.xcodegenTarget = xcodegenTarget
            self.infoDefaults = infoDefaults
            self.infoOverrides = infoOverrides
            self.entitlementsPath = entitlementsPath
            self.entitlementsOverrides = entitlementsOverrides
            self.simulatorEntitlementsOverrides = simulatorEntitlementsOverrides
            self.deploymentTarget = deploymentTarget
            self.marketingVersion = marketingVersion
            self.buildVersion = buildVersion
            self.emitDSYM = emitDSYM
            self.lto = lto
            self.swiftLanguageMode = swiftLanguageMode
            self.swiftDefines = swiftDefines
            self.debugSwiftDefines = debugSwiftDefines
            self.releaseSwiftDefines = releaseSwiftDefines
            self.linkedFrameworks = linkedFrameworks
            self.linkedLibraries = linkedLibraries
            self.headerSearchPaths = headerSearchPaths
            self.extraObjCFlags = extraObjCFlags
            self.extraSwiftFlags = extraSwiftFlags
            self.extraLinkerFlags = extraLinkerFlags
        }

        /// Returns combined `swiftDefines` plus configuration-specific defines (`debugSwiftDefines` or
        /// `releaseSwiftDefines`), preserving order and avoiding duplicates.
        public func effectiveSwiftDefines(for configuration: BuildConfiguration) -> [String] {
            let scoped = configuration == .release ? (releaseSwiftDefines ?? []) : (debugSwiftDefines ?? [])
            var seen: Set<String> = []
            var result: [String] = []
            for define in (swiftDefines ?? []) + scoped where seen.insert(define).inserted {
                result.append(define)
            }
            return result
        }
    }

    public struct FrameworkConfig: Codable, Sendable, Equatable {
        public var producer: FrameworkProducerKind
        public var artifactKind: FrameworkArtifactKind?
        public var root: String?
        public var wrapper: String?
        public var module: String?
        public var name: String
        public var bundleID: String?
        public var linkage: FrameworkLinkageMode?
        public var xcframeworkPath: String?
        public var frameworkPath: String?
        public var staticLibraryPath: String?
        public var swiftModulesDir: String?
        public var cHeadersDir: String?
        public var gradleTask: String?
        public var gradleArgs: [String]?
        /// Extra environment for every Gradle invocation of this producer (#41: a patched Kotlin/Native
        /// backend on Linux, e.g. XTOOL_KONAN_TARGET or KOTLIN_LINUX_APPLE for a bridge wrapper).
        public var gradleEnv: [String: String]?
        public var preLinkTasks: [String]?
        public var preLinkGradleArgs: [String]?
        public var linkGradleArgs: [String]?
        public var retryTransientRepoFailures: Bool?
        public var composeResourcesTask: String?
        public var composeResourcesPath: String?

        public init(
            producer: FrameworkProducerKind,
            artifactKind: FrameworkArtifactKind? = nil,
            root: String? = nil,
            wrapper: String? = nil,
            module: String? = nil,
            name: String,
            bundleID: String? = nil,
            linkage: FrameworkLinkageMode? = nil,
            xcframeworkPath: String? = nil,
            frameworkPath: String? = nil,
            staticLibraryPath: String? = nil,
            swiftModulesDir: String? = nil,
            cHeadersDir: String? = nil,
            gradleTask: String? = nil,
            gradleArgs: [String]? = nil,
            gradleEnv: [String: String]? = nil,
            preLinkTasks: [String]? = nil,
            preLinkGradleArgs: [String]? = nil,
            linkGradleArgs: [String]? = nil,
            retryTransientRepoFailures: Bool? = nil,
            composeResourcesTask: String? = nil,
            composeResourcesPath: String? = nil
        ) {
            self.producer = producer
            self.artifactKind = artifactKind
            self.root = root
            self.wrapper = wrapper
            self.module = module
            self.name = name
            self.bundleID = bundleID
            self.linkage = linkage
            self.xcframeworkPath = xcframeworkPath
            self.frameworkPath = frameworkPath
            self.staticLibraryPath = staticLibraryPath
            self.swiftModulesDir = swiftModulesDir
            self.cHeadersDir = cHeadersDir
            self.gradleTask = gradleTask
            self.gradleArgs = gradleArgs
            self.gradleEnv = gradleEnv
            self.preLinkTasks = preLinkTasks
            self.preLinkGradleArgs = preLinkGradleArgs
            self.linkGradleArgs = linkGradleArgs
            self.retryTransientRepoFailures = retryTransientRepoFailures
            self.composeResourcesTask = composeResourcesTask
            self.composeResourcesPath = composeResourcesPath
        }
    }

    public struct ResourceMapping: Codable, Sendable, Equatable {
        public var source: String
        public var destination: String
        public var optional: Bool?

        public init(source: String, destination: String, optional: Bool? = nil) {
            self.source = source
            self.destination = destination
            self.optional = optional
        }
    }

    public var version: Version

    public var orgID: String?
    public var bundleID: String?

    public var product: String?

    public var infoPath: String?
    public var entitlementsPath: String?

    public var iconPath: String?
    public var resources: [String]?

    public var extensions: [Extension]?

    /// Skip auto-creating the LSP support file if it's missing.
    public var skipLSP: Bool?

    /// Version 2 original-host application configuration (Option A unified xtool).
    public var host: OriginalHost?
    /// Version 2 KMP / Kotlin/Native / prebuilt framework producers.
    public var frameworks: [FrameworkConfig]?
    /// Version 2 directory or glob containing `.xcframework` bundles (zero-config discovery).
    public var xcframeworkDir: String?
    /// Version 2 list of directories or globs containing `.xcframework` bundles.
    public var xcframeworkDirs: [String]?
    /// Version 2 explicit `.xcframework` paths or globs.
    public var xcframeworks: [String]?
    /// Optional explicit path to a SwiftPM `Package.swift` for native Linux `binaryTarget` resolution.
    public var packageSwiftPath: String?
    /// Whether to resolve `.binaryTarget` entries from `Package.swift` natively on Linux (default: true when present).
    public var resolveBinaryTargets: Bool?
    /// Version 2 explicit resource destination mappings.
    public var resourceMappings: [ResourceMapping]?

    public struct Extension: Codable, Sendable {
        public var product: String
        public var bundleID: String?
        public var infoPath: String
        public var resources: [String]?
        public var entitlementsPath: String?
    }
}

@dynamicMemberLookup
public struct PackSchema: Sendable {
    public typealias Extension = PackSchemaBase.Extension
    public typealias OriginalHost = PackSchemaBase.OriginalHost
    public typealias FrameworkConfig = PackSchemaBase.FrameworkConfig
    public typealias ResourceMapping = PackSchemaBase.ResourceMapping

    public enum IDSpecifier: Sendable {
        case orgID(String)
        case bundleID(String)

        public func formBundleID(product: String) -> String {
            switch self {
            case .orgID(let orgID): "\(orgID).\(product)"
            case .bundleID(let bundleID): bundleID
            }
        }
    }

    public let base: PackSchemaBase
    public let idSpecifier: IDSpecifier

    public init(validating base: PackSchemaBase) throws {
        self.base = base

        switch (base.bundleID, base.orgID) {
        case (let bundleID?, _):
            idSpecifier = .bundleID(bundleID)
        case (nil, let orgID?):
            idSpecifier = .orgID(orgID)
        case (nil, nil):
            throw StringError("xtool.yml: Must specify either orgID or bundleID")
        }

        if let iconPath = base.iconPath {
            let ext = URL(fileURLWithPath: iconPath).pathExtension
            guard ext == "png" else {
                throw StringError("xtool.yml: iconPath should have a 'png' path extension. Got '\(ext)'.")
            }
        }

        switch base.version {
        case .v1:
            if base.host != nil || base.frameworks != nil || base.resourceMappings != nil
                || base.xcframeworkDir != nil || base.xcframeworkDirs != nil
                || base.xcframeworks != nil || base.packageSwiftPath != nil
                || base.resolveBinaryTargets != nil {
                throw StringError("xtool.yml: host, frameworks, xcframeworkDir/xcframeworks, and resourceMappings require 'version: 2'.")
            }
        case .v2:
            try Self.validateV2(base)
        }
    }

    private static func validateV2(_ base: PackSchemaBase) throws {
        guard let product = base.product, isSafeSingleComponent(product) else {
            throw StringError("xtool.yml (v2): 'product' must be a single non-empty path component.")
        }
        guard let host = base.host else {
            throw StringError("xtool.yml (v2): 'host' configuration is required to compile the original host.")
        }
        if let execName = host.executableName, !isSafeSingleComponent(execName) {
            throw StringError("xtool.yml (v2): 'host.executableName' must be a single path component.")
        }
        if let specPath = host.xcodegenSpecPath {
            if specPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                throw StringError("xtool.yml (v2): 'host.xcodegenSpecPath' cannot be empty.")
            }
            if host.infoPath != nil || base.infoPath != nil {
                throw StringError("xtool.yml (v2): cannot specify both 'infoPath' and 'host.xcodegenSpecPath'.")
            }
            guard let xcodegenTarget = host.xcodegenTarget,
                  !xcodegenTarget.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                throw StringError("xtool.yml (v2): 'host.xcodegenTarget' is required when 'host.xcodegenSpecPath' is set.")
            }
        } else if host.xcodegenTarget != nil {
            throw StringError("xtool.yml (v2): 'host.xcodegenTarget' requires 'host.xcodegenSpecPath'.")
        }
        let sources = host.sources ?? []
        guard !sources.isEmpty else {
            throw StringError("xtool.yml (v2): 'host.sources' must list the original application source files.")
        }
        let supportedExtensions = [".swift", ".m", ".mm", ".c"]
        guard sources.contains(where: { src in
            let lowered = src.lowercased()
            return supportedExtensions.contains { lowered.hasSuffix($0) }
        }) else {
            throw StringError("xtool.yml (v2): 'host.sources' must include at least one Swift or Objective-C/C source file.")
        }

        if let lto = host.lto {
            guard ["thin", "full", "none"].contains(lto.lowercased()) else {
                throw StringError("xtool.yml (v2): 'host.lto' must be 'thin', 'full', or 'none' (got '\(lto)').")
            }
        }
        try validateFrameworks(base.frameworks ?? [])
        for mapping in base.resourceMappings ?? [] {
            _ = try BundleAssembler.validateRelativeDestination(mapping.destination)
        }
    }

    private static func validateFrameworkPath(_ fw: FrameworkConfig) throws {
        if fw.artifactKind == .swiftExport {
            if fw.producer == .prebuilt && (fw.staticLibraryPath ?? "").isEmpty {
                throw StringError("Prebuilt swiftExport framework requires staticLibraryPath.")
            }
            return
        }
        if let path = fw.xcframeworkPath {
            guard fw.producer == .prebuilt, fw.frameworkPath == nil, path.hasSuffix(".xcframework") else {
                throw StringError("xcframeworkPath requires a prebuilt .xcframework and excludes frameworkPath.")
            }
        } else if fw.producer == .prebuilt && (fw.frameworkPath ?? "").isEmpty {
            throw StringError("Prebuilt framework requires frameworkPath or xcframeworkPath.")
        }
    }

    private static func validateFrameworks(_ frameworks: [FrameworkConfig]) throws {
        var seenFrameworks: Set<String> = []
        for fw in frameworks {
            guard isSafeSingleComponent(fw.name) else {
                throw StringError("xtool.yml (v2): framework 'name' must be a single non-empty path component.")
            }
            guard seenFrameworks.insert(fw.name.lowercased()).inserted else {
                throw StringError("xtool.yml (v2): duplicate framework entry '\(fw.name)'.")
            }
            try validateFrameworkPath(fw)
            if fw.producer == .gradle && (fw.module ?? "").isEmpty && (fw.gradleTask ?? "").isEmpty {
                throw StringError("xtool.yml (v2): gradle framework '\(fw.name)' requires 'module' or 'gradleTask'.")
            }
        }
    }

    private static func isSafeSingleComponent(_ value: String) -> Bool {
        !value.isEmpty && value != "." && value != ".." && !value.contains("/") && !value.contains("\\")
    }

    // swiftlint:disable:next force_try
    public static let `default` = try! PackSchema(validating: .init(
        version: .v1,
        orgID: "com.example"
    ))

    public init(yamlData data: Data) throws {
        let base = try YAMLDecoder().decode(PackSchemaBase.self, from: data)
        try Self.validateKnownKeys(in: data, version: base.version)
        try self.init(validating: base)
    }

    public init(url: URL) async throws {
        let data = try await Data(reading: url)
        try self.init(yamlData: data)
    }

    private static let allowedTopLevelKeys: Set<String> = [
        "version", "orgID", "bundleID", "product", "infoPath", "entitlementsPath",
        "iconPath", "resources", "extensions", "skipLSP", "host", "frameworks",
        "xcframeworkDir", "xcframeworkDirs", "xcframeworks", "packageSwiftPath",
        "resolveBinaryTargets", "resourceMappings",
    ]

    private static let allowedHostKeys: Set<String> = [
        "project", "target", "moduleName", "executableName", "sources",
        "assetCatalogs", "appIcon", "storyboards", "stringsFiles", "stringsOverrides",
        "processedResourcesDirectory", "bridgingHeader", "prefixHeader", "infoPath",
        "xcodegenSpecPath", "xcodegenTarget", "infoDefaults", "infoOverrides",
        "entitlementsPath", "entitlementsOverrides", "simulatorEntitlementsOverrides",
        "deploymentTarget", "marketingVersion", "buildVersion", "emitDSYM", "lto",
        "swiftLanguageMode", "swiftDefines", "debugSwiftDefines", "releaseSwiftDefines",
        "linkedFrameworks", "linkedLibraries", "headerSearchPaths", "extraObjCFlags",
        "extraSwiftFlags", "extraLinkerFlags",
    ]

    private static let allowedFrameworkKeys: Set<String> = [
        "producer", "artifactKind", "root", "wrapper", "module", "name", "bundleID", "linkage",
        "xcframeworkPath", "frameworkPath", "staticLibraryPath", "swiftModulesDir", "cHeadersDir",
        "gradleTask", "gradleArgs", "gradleEnv", "preLinkTasks", "preLinkGradleArgs", "linkGradleArgs",
        "retryTransientRepoFailures", "composeResourcesTask", "composeResourcesPath",
    ]

    private static let allowedResourceMappingKeys: Set<String> = [
        "source", "destination", "optional",
    ]

    private static let allowedExtensionKeys: Set<String> = [
        "product", "bundleID", "infoPath", "resources", "entitlementsPath",
    ]

    private static func rejectUnknownKeys(
        in dict: [String: Any],
        allowed: Set<String>,
        prefix: String,
        version: PackSchemaBase.Version
    ) throws {
        let unknown = dict.keys.filter { !allowed.contains($0) }.sorted()
        if let first = unknown.first {
            let path = prefix.isEmpty ? first : "\(prefix).\(first)"
            throw StringError("xtool.yml: unknown key '\(path)' is not supported by schema v\(version.rawValue).")
        }
    }

    private static func validateKnownKeys(in data: Data, version: PackSchemaBase.Version) throws {
        guard let text = String(data: data, encoding: .utf8),
              let root = try Yams.load(yaml: text) as? [String: Any] else {
            return
        }
        try rejectUnknownKeys(in: root, allowed: allowedTopLevelKeys, prefix: "", version: version)
        if let host = root["host"] as? [String: Any] {
            try rejectUnknownKeys(in: host, allowed: allowedHostKeys, prefix: "host", version: version)
        }
        if let frameworks = root["frameworks"] as? [[String: Any]] {
            for (idx, fw) in frameworks.enumerated() {
                try rejectUnknownKeys(in: fw, allowed: allowedFrameworkKeys, prefix: "frameworks[\(idx)]", version: version)
            }
        }
        if let mappings = root["resourceMappings"] as? [[String: Any]] {
            for (idx, mapping) in mappings.enumerated() {
                try rejectUnknownKeys(
                    in: mapping,
                    allowed: allowedResourceMappingKeys,
                    prefix: "resourceMappings[\(idx)]",
                    version: version
                )
            }
        }
        if let extensions = root["extensions"] as? [[String: Any]] {
            for (idx, ext) in extensions.enumerated() {
                try rejectUnknownKeys(in: ext, allowed: allowedExtensionKeys, prefix: "extensions[\(idx)]", version: version)
            }
        }
    }

    public subscript<Subject>(dynamicMember keyPath: KeyPath<PackSchemaBase, Subject>) -> Subject {
        self.base[keyPath: keyPath]
    }
}
