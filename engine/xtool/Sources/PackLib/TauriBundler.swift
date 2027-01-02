import Foundation
import XUtils

/// Resource mapping entry normalized from Tauri v1/v2 `bundle.resources`.
public struct TauriResourceMapping: Sendable, Equatable {
    public let sourcePattern: String
    /// Relative destination inside `Contents/Resources/`. `nil` preserves source relative layout (with `..` mapped to `_up_`).
    public let destinationPath: String?

    public init(sourcePattern: String, destinationPath: String? = nil) {
        self.sourcePattern = sourcePattern
        self.destinationPath = destinationPath
    }
}

/// macOS-specific bundle settings parsed from Tauri `bundle.macOS` (v2) or `tauri.bundle.macOS` (v1).
public struct TauriMacOSConfig: Sendable, Equatable {
    public let minimumSystemVersion: String
    public let frameworks: [String]
    /// Map of destination path relative to `Contents/` -> source path relative to `tauri.conf.json` directory.
    public let files: [String: String]
    public let entitlements: String?
    public let infoPlist: String?
    public let exceptionDomain: String?
    public let signingIdentity: String?
    public let hardenedRuntime: Bool
    public let providerShortName: String?

    public init(
        minimumSystemVersion: String = "10.13",
        frameworks: [String] = [],
        files: [String: String] = [:],
        entitlements: String? = nil,
        infoPlist: String? = nil,
        exceptionDomain: String? = nil,
        signingIdentity: String? = nil,
        hardenedRuntime: Bool = true,
        providerShortName: String? = nil
    ) {
        self.minimumSystemVersion = minimumSystemVersion
        self.frameworks = frameworks
        self.files = files
        self.entitlements = entitlements
        self.infoPlist = infoPlist
        self.exceptionDomain = exceptionDomain
        self.signingIdentity = signingIdentity
        self.hardenedRuntime = hardenedRuntime
        self.providerShortName = providerShortName
    }
}

/// Unified Tauri v1 / v2 configuration model for macOS `.app` bundle assembly.
public struct TauriConfig: Sendable, Equatable {
    public let configDirectory: URL
    public let productName: String
    public let version: String
    public let identifier: String
    public let mainBinaryName: String?
    public let hasExplicitMainBinaryName: Bool
    public let icons: [String]
    public let resources: [TauriResourceMapping]
    public let externalBins: [String]
    public let category: String?
    public let shortDescription: String?
    public let longDescription: String?
    public let copyright: String?
    public let macOS: TauriMacOSConfig

    /// Executable filename placed in `Contents/MacOS/` and written to `CFBundleExecutable`.
    public var executableName: String {
        if let mainBinaryName, !mainBinaryName.isEmpty {
            return mainBinaryName
        }
        return productName
    }

    public init(
        configDirectory: URL,
        productName: String,
        version: String,
        identifier: String,
        mainBinaryName: String? = nil,
        hasExplicitMainBinaryName: Bool? = nil,
        icons: [String] = [],
        resources: [TauriResourceMapping] = [],
        externalBins: [String] = [],
        category: String? = nil,
        shortDescription: String? = nil,
        longDescription: String? = nil,
        copyright: String? = nil,
        macOS: TauriMacOSConfig = TauriMacOSConfig()
    ) {
        self.configDirectory = configDirectory
        self.productName = productName
        self.version = version
        self.identifier = identifier
        self.mainBinaryName = mainBinaryName
        self.hasExplicitMainBinaryName = hasExplicitMainBinaryName ?? (mainBinaryName != nil)
        self.icons = icons
        self.resources = resources
        self.externalBins = externalBins
        self.category = category
        self.shortDescription = shortDescription
        self.longDescription = longDescription
        self.copyright = copyright
        self.macOS = macOS
    }

    /// Locates `tauri.conf.json` inside `path` (supports passing the file directly, `src-tauri/`, or workspace root).
    public static func locateConfig(from path: URL) -> URL? {
        let fm = FileManager.default
        var isDir: ObjCBool = false
        guard fm.fileExists(atPath: path.nativeFileSystemPath, isDirectory: &isDir) else {
            return nil
        }
        if !isDir.boolValue {
            return path.standardizedFileURL
        }
        let direct = path.appendingPathComponent("tauri.conf.json")
        if fm.fileExists(atPath: direct.nativeFileSystemPath) {
            return direct.standardizedFileURL
        }
        let srcTauri = path.appendingPathComponent("src-tauri/tauri.conf.json")
        if fm.fileExists(atPath: srcTauri.nativeFileSystemPath) {
            return srcTauri.standardizedFileURL
        }
        return nil
    }

    /// Loads `tauri.conf.json`, automatically deep-merging sibling `tauri.macos.conf.json`
    /// plus any caller-supplied override JSON files.
    public static func load(
        from configOrProjectURL: URL,
        overrideConfigURLs: [URL] = []
    ) throws -> TauriConfig {
        guard let configURL = locateConfig(from: configOrProjectURL) else {
            throw StringError(
                "Could not locate tauri.conf.json in '\(configOrProjectURL.nativeFileSystemPath)' (checked tauri.conf.json and src-tauri/tauri.conf.json)."
            )
        }
        let configDir = configURL.deletingLastPathComponent().standardizedFileURL
        var merged = try readJSONObject(at: configURL)

        let macOSOverride = configDir.appendingPathComponent("tauri.macos.conf.json")
        if FileManager.default.fileExists(atPath: macOSOverride.nativeFileSystemPath) {
            let overrideDict = try readJSONObject(at: macOSOverride)
            merged = deepMergeJSON(base: merged, override: overrideDict)
        }
        for extra in overrideConfigURLs {
            let overrideDict = try readJSONObject(at: extra)
            merged = deepMergeJSON(base: merged, override: overrideDict)
        }

        return try parse(dictionary: merged, configDirectory: configDir)
    }

    static func parse(dictionary root: [String: Any], configDirectory: URL) throws -> TauriConfig {
        let cargoMeta = readCargoPackageMetadata(in: configDirectory)
        let v1Package = root["package"] as? [String: Any]
        let v1Tauri = root["tauri"] as? [String: Any]
        let bundle = (root["bundle"] as? [String: Any])
            ?? (v1Tauri?["bundle"] as? [String: Any])
            ?? [:]
        let macDict = (bundle["macOS"] as? [String: Any])
            ?? (bundle["macos"] as? [String: Any])
            ?? [:]

        let productName = nonEmptyString(root["productName"])
            ?? nonEmptyString(v1Package?["productName"])
            ?? cargoMeta.name
        guard let productName else {
            throw StringError("tauri.conf.json is missing 'productName' (and Cargo.toml has no [package].name).")
        }

        let rawVersion = nonEmptyString(root["version"])
            ?? nonEmptyString(v1Package?["version"])
            ?? cargoMeta.version
            ?? "0.1.0"
        let version = try resolveVersion(rawVersion, relativeTo: configDirectory)

        let identifier = nonEmptyString(root["identifier"])
            ?? nonEmptyString(bundle["identifier"])
        guard let identifier else {
            throw StringError("tauri.conf.json is missing bundle 'identifier'.")
        }

        let explicitMainBinaryName = nonEmptyString(root["mainBinaryName"])
        let mainBinaryName = explicitMainBinaryName
            ?? cargoMeta.defaultBinaryName(in: configDirectory)

        let icons = stringArray(bundle["icon"])
        let externalBins = stringArray(bundle["externalBin"])
        let resources = parseResources(bundle["resources"])

        let category = nonEmptyString(bundle["category"])
        let shortDescription = nonEmptyString(bundle["shortDescription"])
        let longDescription = nonEmptyString(bundle["longDescription"])
        let copyright = nonEmptyString(bundle["copyright"])

        let minSystemVersion = nonEmptyString(macDict["minimumSystemVersion"]) ?? "10.13"
        let frameworks = stringArray(macDict["frameworks"])
        var macFiles: [String: String] = [:]
        if let rawFiles = macDict["files"] as? [String: Any] {
            for (dest, srcAny) in rawFiles {
                if let src = srcAny as? String, !src.isEmpty {
                    macFiles[dest] = src
                }
            }
        }
        let entitlements = nonEmptyString(macDict["entitlements"])
        let infoPlist = nonEmptyString(macDict["infoPlist"])
        let exceptionDomain = nonEmptyString(macDict["exceptionDomain"])
        let signingIdentity = nonEmptyString(macDict["signingIdentity"])
        let hardenedRuntime = (macDict["hardenedRuntime"] as? Bool) ?? true
        let providerShortName = nonEmptyString(macDict["providerShortName"])

        return TauriConfig(
            configDirectory: configDirectory,
            productName: productName,
            version: version,
            identifier: identifier,
            mainBinaryName: mainBinaryName,
            hasExplicitMainBinaryName: explicitMainBinaryName != nil,
            icons: icons,
            resources: resources,
            externalBins: externalBins,
            category: category,
            shortDescription: shortDescription,
            longDescription: longDescription,
            copyright: copyright,
            macOS: TauriMacOSConfig(
                minimumSystemVersion: minSystemVersion,
                frameworks: frameworks,
                files: macFiles,
                entitlements: entitlements,
                infoPlist: infoPlist,
                exceptionDomain: exceptionDomain,
                signingIdentity: signingIdentity,
                hardenedRuntime: hardenedRuntime,
                providerShortName: providerShortName
            )
        )
    }

    private static func readJSONObject(at url: URL) throws -> [String: Any] {
        let data = try Data(contentsOf: url)
        let obj = try JSONSerialization.jsonObject(with: data, options: [])
        guard let dict = obj as? [String: Any] else {
            throw StringError("Expected JSON object in '\(url.nativeFileSystemPath)'.")
        }
        return dict
    }

    private static func deepMergeJSON(base: [String: Any], override: [String: Any]) -> [String: Any] {
        var result = base
        for (key, overrideVal) in override {
            if let baseSub = result[key] as? [String: Any],
               let overrideSub = overrideVal as? [String: Any] {
                result[key] = deepMergeJSON(base: baseSub, override: overrideSub)
            } else if !(overrideVal is NSNull) {
                result[key] = overrideVal
            } else {
                result.removeValue(forKey: key)
            }
        }
        return result
    }

    private static func nonEmptyString(_ value: Any?) -> String? {
        guard let s = value as? String else { return nil }
        let trimmed = s.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    private static func stringArray(_ value: Any?) -> [String] {
        if let arr = value as? [Any] {
            return arr.compactMap { nonEmptyString($0) }
        }
        if let single = nonEmptyString(value) {
            return [single]
        }
        return []
    }

    private static func parseResources(_ value: Any?) -> [TauriResourceMapping] {
        if let arr = value as? [Any] {
            return arr.compactMap { item in
                guard let pattern = nonEmptyString(item) else { return nil }
                return TauriResourceMapping(sourcePattern: pattern, destinationPath: nil)
            }
        }
        if let map = value as? [String: Any] {
            return map.keys.sorted().compactMap { src in
                guard let dst = map[src] as? String else { return nil }
                let cleanSrc = src.trimmingCharacters(in: .whitespacesAndNewlines)
                guard !cleanSrc.isEmpty else { return nil }
                return TauriResourceMapping(sourcePattern: cleanSrc, destinationPath: dst)
            }
        }
        return []
    }

    private static func resolveVersion(_ raw: String, relativeTo configDir: URL) throws -> String {
        if raw.hasSuffix(".json") {
            let pkgURL = resolveRelativePath(raw, relativeTo: configDir)
            if FileManager.default.fileExists(atPath: pkgURL.nativeFileSystemPath) {
                let dict = try readJSONObject(at: pkgURL)
                if let v = nonEmptyString(dict["version"]) {
                    return v
                }
            }
        }
        return raw
    }

    private struct CargoBinEntry {
        var name: String?
        var path: String?
    }

    private struct CargoPackageMetadata {
        var name: String?
        var version: String?
        var defaultRun: String?
        var bins: [CargoBinEntry] = []

        func defaultBinaryName(in configDir: URL) -> String? {
            if let defaultRun, !defaultRun.isEmpty {
                return defaultRun
            }
            if let mainBin = bins.first(where: { entry in
                guard let path = entry.path else { return false }
                let normalized = path.hasPrefix("./") ? String(path.dropFirst(2)) : path
                return normalized == "src/main.rs"
            }), let binName = mainBin.name, !binName.isEmpty {
                return binName
            }
            let implicitMain = configDir.appendingPathComponent("src/main.rs")
            if FileManager.default.fileExists(atPath: implicitMain.nativeFileSystemPath), let name, !name.isEmpty {
                return name
            }
            let namedBins = bins.compactMap(\.name).filter { !$0.isEmpty }
            if namedBins.count == 1 {
                return namedBins[0]
            }
            return name
        }
    }

    private static func readCargoPackageMetadata(in configDir: URL) -> CargoPackageMetadata {
        let cargoURL = configDir.appendingPathComponent("Cargo.toml")
        guard let content = try? String(contentsOf: cargoURL, encoding: .utf8) else {
            return CargoPackageMetadata()
        }
        var meta = CargoPackageMetadata()
        var section = ""
        for rawLine in content.split(whereSeparator: \.isNewline) {
            let line = rawLine.split(separator: "#", maxSplits: 1, omittingEmptySubsequences: false)[0]
                .trimmingCharacters(in: .whitespaces)
            if line.isEmpty { continue }
            if line.hasPrefix("[") && line.hasSuffix("]") {
                section = line
                if section == "[[bin]]" {
                    meta.bins.append(CargoBinEntry())
                }
                continue
            }
            guard let eq = line.firstIndex(of: "=") else { continue }
            let key = line[..<eq].trimmingCharacters(in: .whitespaces)
            let valPart = line[line.index(after: eq)...].trimmingCharacters(in: .whitespaces)
            guard valPart.hasPrefix("\"") && valPart.hasSuffix("\"") && valPart.count >= 2 else {
                continue
            }
            let val = String(valPart.dropFirst().dropLast())
            if section == "[package]" {
                if key == "name" && meta.name == nil { meta.name = val }
                if key == "version" && meta.version == nil { meta.version = val }
                if key == "default-run" && meta.defaultRun == nil { meta.defaultRun = val }
            } else if section == "[[bin]]", !meta.bins.isEmpty {
                let idx = meta.bins.count - 1
                if key == "name" && meta.bins[idx].name == nil { meta.bins[idx].name = val }
                if key == "path" && meta.bins[idx].path == nil { meta.bins[idx].path = val }
            }
        }
        return meta
    }

    static func isAbsolutePath(_ raw: String) -> Bool {
        let chars = Array(raw)
        let isWinDrive = chars.count >= 2 && chars[0].isASCII && chars[0].isLetter && chars[1] == ":"
        return raw.hasPrefix("/") || raw.hasPrefix("\\") || isWinDrive
    }

    static func resolveRelativePath(_ raw: String, relativeTo base: URL) -> URL {
        if isAbsolutePath(raw) {
            return URL(fileURLWithPath: raw).standardizedFileURL
        }
        return base.appendingPathComponent(raw).standardizedFileURL
    }
}

/// Output summary returned after assembling a macOS `.app` bundle from a Tauri project.
public struct TauriBundleResult: Sendable, Equatable {
    public let appBundleURL: URL
    public let executableURL: URL
    public let infoPlistURL: URL
    public let pkgInfoURL: URL
    public let entitlementsURL: URL?
    public let bundledSidecars: [String]
    public let bundledResourcesCount: Int
    public let bundledFrameworks: [String]
}

/// Cross-platform macOS `.app` bundler for Tauri v1 and v2 applications.
/// Assembles a LaunchServices-valid `<ProductName>.app` bundle from a pre-compiled
/// `aarch64-apple-darwin` / `x86_64-apple-darwin` Cargo binary on Linux or macOS.
public struct TauriBundler: Sendable {
    public struct Options: Sendable, Equatable {
        public let targetTriple: String
        public let configuration: String
        public let binaryURL: URL?
        public let outputDirectory: URL?

        public init(
            targetTriple: String = "aarch64-apple-darwin",
            configuration: String = "release",
            binaryURL: URL? = nil,
            outputDirectory: URL? = nil
        ) {
            self.targetTriple = targetTriple
            self.configuration = configuration
            self.binaryURL = binaryURL
            self.outputDirectory = outputDirectory
        }
    }

    public init() {}

    /// Discovers `tauri.conf.json` inside `directory` (returns `nil` when not a Tauri project).
    public static func findConfig(in directory: URL) -> URL? {
        TauriConfig.locateConfig(from: directory)
    }

    /// Assembles a LaunchServices-valid `<ProductName>.app` bundle from `config`.
    public func bundle(
        config: TauriConfig,
        options: Options = Options()
    ) throws -> TauriBundleResult {
        let fm = FileManager.default
        let binaryURL = try resolveMainBinary(config: config, options: options)

        let outputDir: URL
        if let customOut = options.outputDirectory {
            outputDir = customOut.standardizedFileURL
        } else {
            let targetRoot = locateCargoTargetRoot(from: config.configDirectory)
                ?? config.configDirectory.appendingPathComponent("target", isDirectory: true)
            outputDir = targetRoot
                .appendingPathComponent(options.targetTriple, isDirectory: true)
                .appendingPathComponent(options.configuration, isDirectory: true)
                .appendingPathComponent("bundle/macos", isDirectory: true)
        }
        try fm.createDirectory(at: outputDir, withIntermediateDirectories: true)

        let appBundleURL = outputDir
            .appendingPathComponent("\(config.productName).app", isDirectory: true)
            .standardizedFileURL
        if fm.fileExists(atPath: appBundleURL.nativeFileSystemPath) {
            try fm.removeItem(at: appBundleURL)
        }

        let contentsURL = appBundleURL.appendingPathComponent("Contents", isDirectory: true)
        let macOSDir = contentsURL.appendingPathComponent("MacOS", isDirectory: true)
        let resourcesDir = contentsURL.appendingPathComponent("Resources", isDirectory: true)
        try fm.createDirectory(at: macOSDir, withIntermediateDirectories: true)
        try fm.createDirectory(at: resourcesDir, withIntermediateDirectories: true)

        // 1. Copy main executable into Contents/MacOS/<executableName> with 0755 permissions.
        // Prefer an explicit `mainBinaryName` from tauri.conf.json; otherwise honor the explicit
        // `--binary` filename so helper `[[bin]]` targets in Cargo.toml never hijack CFBundleExecutable.
        let resolvedExecutableName: String
        if config.hasExplicitMainBinaryName, let explicit = config.mainBinaryName, !explicit.isEmpty {
            resolvedExecutableName = explicit
        } else if let explicitBinary = options.binaryURL {
            resolvedExecutableName = explicitBinary.lastPathComponent
        } else {
            resolvedExecutableName = config.executableName
        }
        let executableURL = macOSDir.appendingPathComponent(resolvedExecutableName)
        try fm.copyItem(at: binaryURL, to: executableURL)
        try makeExecutable(executableURL)

        // 2. Copy externalBin sidecars into Contents/MacOS/<bare-name> (stripping -<targetTriple>).
        let bundledSidecars = try copyExternalBins(
            config: config,
            targetTriple: options.targetTriple,
            macOSDir: macOSDir
        )

        // 3. Copy or synthesize icon.icns into Contents/Resources/.
        let iconFileName = try installIcon(config: config, resourcesDir: resourcesDir)

        // 4. Copy bundle.resources (glob array or object map) into Contents/Resources/.
        let bundledResourcesCount = try copyResources(config: config, resourcesDir: resourcesDir)

        // 5. Copy bundle.macOS.frameworks (.framework bundles & .dylibs) into Contents/Frameworks/.
        let bundledFrameworks = try copyFrameworks(config: config, contentsURL: contentsURL)

        // 6. Copy bundle.macOS.files ({ bundle-contents-rel-path: src-path }) into Contents/.
        try copyMacOSFiles(config: config, contentsURL: contentsURL)

        // 7. Write Contents/PkgInfo ("APPL????").
        let pkgInfoURL = contentsURL.appendingPathComponent("PkgInfo")
        try Data("APPL????".utf8).write(to: pkgInfoURL, options: .atomic)

        // 8. Generate and write Contents/Info.plist (merging optional custom Info.plist).
        let infoPlistURL = contentsURL.appendingPathComponent("Info.plist")
        let plistData = try buildInfoPlist(
            config: config,
            executableName: resolvedExecutableName,
            iconFileName: iconFileName
        )
        try plistData.write(to: infoPlistURL, options: .atomic)

        // 9. Resolve optional entitlements plist path for downstream signing.
        var entitlementsURL: URL?
        if let ent = config.macOS.entitlements {
            let candidate = TauriConfig.resolveRelativePath(ent, relativeTo: config.configDirectory)
            guard fm.fileExists(atPath: candidate.nativeFileSystemPath) else {
                throw StringError("Configured macOS entitlements file does not exist: '\(candidate.nativeFileSystemPath)'.")
            }
            entitlementsURL = candidate
        }

        return TauriBundleResult(
            appBundleURL: appBundleURL,
            executableURL: executableURL,
            infoPlistURL: infoPlistURL,
            pkgInfoURL: pkgInfoURL,
            entitlementsURL: entitlementsURL,
            bundledSidecars: bundledSidecars,
            bundledResourcesCount: bundledResourcesCount,
            bundledFrameworks: bundledFrameworks
        )
    }

    // MARK: - Main Binary Discovery

    private func resolveMainBinary(config: TauriConfig, options: Options) throws -> URL {
        let fm = FileManager.default
        if let explicit = options.binaryURL {
            let resolved = explicit.standardizedFileURL
            guard fm.fileExists(atPath: resolved.nativeFileSystemPath) else {
                throw StringError("Main macOS binary does not exist at '\(resolved.nativeFileSystemPath)'.")
            }
            return resolved
        }

        var seenNames = Set<String>()
        let candidateNames = [
            config.executableName,
            config.productName,
            config.productName.lowercased().replacingOccurrences(of: " ", with: "-"),
            config.productName.lowercased().replacingOccurrences(of: " ", with: "_"),
        ].filter { seenNames.insert($0).inserted }

        var targetRoots: [URL] = []
        if let envTarget = ProcessInfo.processInfo.environment["CARGO_TARGET_DIR"], !envTarget.isEmpty {
            targetRoots.append(URL(fileURLWithPath: envTarget, isDirectory: true))
        }
        targetRoots.append(config.configDirectory.appendingPathComponent("target", isDirectory: true))
        targetRoots.append(
            config.configDirectory.deletingLastPathComponent().appendingPathComponent("target", isDirectory: true)
        )

        var searched: [String] = []
        for root in targetRoots {
            let profileDirs = [
                root.appendingPathComponent(options.targetTriple).appendingPathComponent(options.configuration),
                root.appendingPathComponent(options.configuration),
            ]
            for dir in profileDirs {
                for name in candidateNames {
                    let cand = dir.appendingPathComponent(name)
                    searched.append(cand.nativeFileSystemPath)
                    var isDir: ObjCBool = false
                    if fm.fileExists(atPath: cand.nativeFileSystemPath, isDirectory: &isDir), !isDir.boolValue {
                        return cand.standardizedFileURL
                    }
                }
            }
        }
        throw StringError(
            "Could not locate cross-compiled macOS binary for '\(config.executableName)' (target '\(options.targetTriple)', configuration '\(options.configuration)'). Pass `--binary <path>` or build with Cargo first. Searched: \(searched.prefix(6).joined(separator: ", "))"
        )
    }

    private func locateCargoTargetRoot(from configDir: URL) -> URL? {
        let fm = FileManager.default
        if let envTarget = ProcessInfo.processInfo.environment["CARGO_TARGET_DIR"], !envTarget.isEmpty {
            return URL(fileURLWithPath: envTarget, isDirectory: true)
        }
        let localTarget = configDir.appendingPathComponent("target", isDirectory: true)
        if fm.fileExists(atPath: localTarget.nativeFileSystemPath) {
            return localTarget
        }
        let parentTarget = configDir.deletingLastPathComponent().appendingPathComponent("target", isDirectory: true)
        if fm.fileExists(atPath: parentTarget.nativeFileSystemPath) {
            return parentTarget
        }
        return nil
    }

    // MARK: - Sidecars (externalBin)

    private func copyExternalBins(
        config: TauriConfig,
        targetTriple: String,
        macOSDir: URL
    ) throws -> [String] {
        let fm = FileManager.default
        var installed: [String] = []
        for rawEntry in config.externalBins {
            let strippedSuffix = "-\(targetTriple)"
            let baseEntry: String
            if rawEntry.hasSuffix(strippedSuffix) {
                baseEntry = String(rawEntry.dropLast(strippedSuffix.count))
            } else {
                baseEntry = rawEntry
            }
            let baseURL = TauriConfig.resolveRelativePath(baseEntry, relativeTo: config.configDirectory)
            let tripleURL = baseURL
                .deletingLastPathComponent()
                .appendingPathComponent(baseURL.lastPathComponent + strippedSuffix)
            let sourceURL: URL
            if fm.fileExists(atPath: tripleURL.nativeFileSystemPath) {
                sourceURL = tripleURL
            } else if fm.fileExists(atPath: baseURL.nativeFileSystemPath) {
                sourceURL = baseURL
            } else {
                throw StringError(
                    "externalBin '\(rawEntry)' not found (checked '\(tripleURL.nativeFileSystemPath)' and '\(baseURL.nativeFileSystemPath)')."
                )
            }
            let destName = baseURL.lastPathComponent
            let destURL = macOSDir.appendingPathComponent(destName)
            if fm.fileExists(atPath: destURL.nativeFileSystemPath) {
                try fm.removeItem(at: destURL)
            }
            try fm.copyItem(at: sourceURL, to: destURL)
            try makeExecutable(destURL)
            installed.append(destName)
        }
        return installed
    }

    // MARK: - Icons (.icns or PNG-in-ICNS fallback)

    private func installIcon(config: TauriConfig, resourcesDir: URL) throws -> String? {
        let fm = FileManager.default
        var pngCandidates: [URL] = []
        for raw in config.icons {
            let url = TauriConfig.resolveRelativePath(raw, relativeTo: config.configDirectory)
            guard fm.fileExists(atPath: url.nativeFileSystemPath) else { continue }
            if url.pathExtension.lowercased() == "icns" {
                let dest = resourcesDir.appendingPathComponent("icon.icns")
                try? fm.removeItem(at: dest)
                try fm.copyItem(at: url, to: dest)
                return "icon.icns"
            }
            if url.pathExtension.lowercased() == "png" {
                pngCandidates.append(url)
            }
        }
        guard !pngCandidates.isEmpty else {
            return nil
        }
        let icnsData = try Self.synthesizeICNS(fromPNGURLs: pngCandidates)
        let dest = resourcesDir.appendingPathComponent("icon.icns")
        try icnsData.write(to: dest, options: .atomic)
        return "icon.icns"
    }

    /// Wraps one or more PNG images into a valid Apple `.icns` container using standard
    /// PNG-in-ICNS chunk types (`ic10`=1024, `ic09`=512, `ic08`=256, `ic07`=128, `ic12`=64, `ic11`=32).
    public static func synthesizeICNS(fromPNGURLs urls: [URL]) throws -> Data {
        let pngSignature = Data([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        var chunksByType: [String: Data] = [:]
        var orderedTypes: [String] = []

        for url in urls {
            let data = try Data(contentsOf: url)
            guard data.count >= 24, data.prefix(8) == pngSignature else {
                continue
            }
            let width = readBE32(data, offset: 16)
            let height = readBE32(data, offset: 20)
            let dim = max(width, height)
            let chunkType: String
            switch dim {
            case 1024...: chunkType = "ic10"
            case 512..<1024: chunkType = "ic09"
            case 256..<512: chunkType = "ic08"
            case 128..<256: chunkType = "ic07"
            case 64..<128: chunkType = "ic12"
            default: chunkType = "ic11"
            }
            if chunksByType[chunkType] == nil {
                orderedTypes.append(chunkType)
            }
            chunksByType[chunkType] = data
        }

        guard !orderedTypes.isEmpty else {
            throw StringError("No valid PNG files available to synthesize icon.icns.")
        }

        var body = Data()
        for typeCode in orderedTypes {
            guard let payload = chunksByType[typeCode] else { continue }
            body.append(contentsOf: typeCode.utf8)
            appendBE32(&body, UInt32(8 + payload.count))
            body.append(payload)
        }

        var icns = Data(capacity: 8 + body.count)
        icns.append(contentsOf: "icns".utf8)
        appendBE32(&icns, UInt32(8 + body.count))
        icns.append(body)
        return icns
    }

    // MARK: - Resources, Frameworks, and macOS Files

    private func copyResources(config: TauriConfig, resourcesDir: URL) throws -> Int {
        let fm = FileManager.default
        var copiedCount = 0

        for mapping in config.resources {
            let matches = try expandGlob(pattern: mapping.sourcePattern, relativeTo: config.configDirectory)
            guard !matches.isEmpty else {
                throw StringError(
                    "Resource pattern '\(mapping.sourcePattern)' matched no files under '\(config.configDirectory.nativeFileSystemPath)'."
                )
            }

            if let explicitDest = mapping.destinationPath {
                let isDirTarget = explicitDest.isEmpty
                    || explicitDest.hasSuffix("/")
                    || matches.count > 1
                let cleanDest = explicitDest.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
                for match in matches {
                    let targetRel: String
                    if isDirTarget {
                        let baseName = match.url.lastPathComponent
                        targetRel = cleanDest.isEmpty ? baseName : "\(cleanDest)/\(baseName)"
                    } else {
                        targetRel = cleanDest
                    }
                    let destURL = try safeJoin(base: resourcesDir, relativePath: targetRel)
                    copiedCount += try copyFileOrDirectory(from: match.url, to: destURL, fileManager: fm)
                }
            } else {
                for match in matches {
                    let targetRel = normalizeBundleRelativePath(match.relativePath)
                    let destURL = try safeJoin(base: resourcesDir, relativePath: targetRel)
                    copiedCount += try copyFileOrDirectory(from: match.url, to: destURL, fileManager: fm)
                }
            }
        }
        return copiedCount
    }

    private func copyFrameworks(config: TauriConfig, contentsURL: URL) throws -> [String] {
        guard !config.macOS.frameworks.isEmpty else { return [] }
        let fm = FileManager.default
        let frameworksDir = contentsURL.appendingPathComponent("Frameworks", isDirectory: true)
        var installed: [String] = []

        for raw in config.macOS.frameworks {
            let candidate = TauriConfig.resolveRelativePath(raw, relativeTo: config.configDirectory)
            // Bare system framework names (e.g. "AppKit.framework" without path) are linked, not embedded.
            if !fm.fileExists(atPath: candidate.nativeFileSystemPath) {
                if !raw.contains("/") && raw.hasSuffix(".framework") {
                    continue
                }
                throw StringError("Configured macOS framework does not exist: '\(candidate.nativeFileSystemPath)'.")
            }
            try fm.createDirectory(at: frameworksDir, withIntermediateDirectories: true)
            let dest = frameworksDir.appendingPathComponent(candidate.lastPathComponent)
            if fm.fileExists(atPath: dest.nativeFileSystemPath) {
                try fm.removeItem(at: dest)
            }
            try fm.copyItem(at: candidate, to: dest)
            installed.append(candidate.lastPathComponent)
        }
        return installed
    }

    private func copyMacOSFiles(config: TauriConfig, contentsURL: URL) throws {
        guard !config.macOS.files.isEmpty else { return }
        let fm = FileManager.default
        for destRel in config.macOS.files.keys.sorted() {
            guard let rawSrc = config.macOS.files[destRel] else { continue }
            let srcURL = TauriConfig.resolveRelativePath(rawSrc, relativeTo: config.configDirectory)
            guard fm.fileExists(atPath: srcURL.nativeFileSystemPath) else {
                throw StringError("Configured macOS file '\(rawSrc)' does not exist at '\(srcURL.nativeFileSystemPath)'.")
            }
            let destURL = try safeJoin(base: contentsURL, relativePath: destRel)
            _ = try copyFileOrDirectory(from: srcURL, to: destURL, fileManager: fm)
        }
    }

    // MARK: - Info.plist Generation & Custom Merge

    private func buildInfoPlist(
        config: TauriConfig,
        executableName: String,
        iconFileName: String?
    ) throws -> Data {
        var plist: [String: Any] = [
            "CFBundleDevelopmentRegion": "English",
            "CFBundleDisplayName": config.productName,
            "CFBundleExecutable": executableName,
            "CFBundleIdentifier": config.identifier,
            "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleName": config.productName,
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": config.version,
            "CFBundleVersion": config.version,
            "CSResourcesFileMapped": true,
            "LSMinimumSystemVersion": config.macOS.minimumSystemVersion,
            "NSHighResolutionCapable": true,
        ]
        if let iconFileName {
            plist["CFBundleIconFile"] = iconFileName
        }
        if let category = config.category {
            plist["LSApplicationCategoryType"] = category
        }
        if let copyright = config.copyright {
            plist["NSHumanReadableCopyright"] = copyright
        }
        if let exceptionDomain = config.macOS.exceptionDomain {
            plist["NSAppTransportSecurity"] = [
                "NSExceptionDomains": [
                    exceptionDomain: [
                        "NSExceptionAllowsInsecureHTTPLoads": true,
                        "NSIncludesSubdomains": true,
                    ]
                ]
            ]
        }

        // Merge custom Info.plist (explicit bundle.macOS.infoPlist or sibling src-tauri/Info.plist).
        let customPlistURL: URL?
        if let explicitPlist = config.macOS.infoPlist {
            let resolved = TauriConfig.resolveRelativePath(explicitPlist, relativeTo: config.configDirectory)
            guard FileManager.default.fileExists(atPath: resolved.nativeFileSystemPath) else {
                throw StringError("Configured custom Info.plist does not exist: '\(resolved.nativeFileSystemPath)'.")
            }
            customPlistURL = resolved
        } else {
            let sibling = config.configDirectory.appendingPathComponent("Info.plist")
            customPlistURL = FileManager.default.fileExists(atPath: sibling.nativeFileSystemPath) ? sibling : nil
        }

        if let customPlistURL {
            let rawData = try Data(contentsOf: customPlistURL)
            let decoded = try PropertyListSerialization.propertyList(from: rawData, options: [], format: nil)
            guard let customDict = decoded as? [String: Any] else {
                throw StringError("Custom Info.plist at '\(customPlistURL.nativeFileSystemPath)' must be a dictionary.")
            }
            plist = mergePlistDictionaries(base: plist, overlay: customDict)
        }

        return try PropertyListSerialization.data(
            fromPropertyList: plist,
            format: .xml,
            options: 0
        )
    }

    private func mergePlistDictionaries(base: [String: Any], overlay: [String: Any]) -> [String: Any] {
        var result = base
        for (key, value) in overlay {
            if let baseSub = result[key] as? [String: Any],
               let overlaySub = value as? [String: Any] {
                result[key] = mergePlistDictionaries(base: baseSub, overlay: overlaySub)
            } else {
                result[key] = value
            }
        }
        return result
    }

    // MARK: - Glob Expansion & Safe File Copying

    private struct GlobMatch {
        let url: URL
        let relativePath: String
    }

    private func expandGlob(pattern: String, relativeTo baseDir: URL) throws -> [GlobMatch] {
        let fm = FileManager.default
        let hasWildcard = pattern.contains("*") || pattern.contains("?")
        if !hasWildcard {
            let url = TauriConfig.resolveRelativePath(pattern, relativeTo: baseDir)
            guard fm.fileExists(atPath: url.nativeFileSystemPath) else {
                return []
            }
            return [GlobMatch(url: url, relativePath: pattern)]
        }

        // Split pattern into static directory prefix (before first wildcard segment) and wildcard suffix.
        let normalizedPattern = pattern.replacingOccurrences(of: "\\", with: "/")
        let segments = normalizedPattern.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
        var prefixSegments: [String] = []
        var wildcardStart = 0
        for (idx, seg) in segments.enumerated() {
            if seg.contains("*") || seg.contains("?") {
                wildcardStart = idx
                break
            }
            prefixSegments.append(seg)
            wildcardStart = idx + 1
        }

        let prefixRel = prefixSegments.joined(separator: "/")
        let searchRoot: URL
        if TauriConfig.isAbsolutePath(pattern) {
            let rootPath: String
            if prefixRel.isEmpty {
                rootPath = "/"
            } else if prefixRel.count == 2 && prefixRel.last == ":" {
                rootPath = prefixRel + "/"
            } else {
                rootPath = prefixRel
            }
            searchRoot = URL(fileURLWithPath: rootPath, isDirectory: true).standardizedFileURL
        } else {
            searchRoot = prefixRel.isEmpty
                ? baseDir.standardizedFileURL
                : baseDir.appendingPathComponent(prefixRel, isDirectory: true).standardizedFileURL
        }
        guard fm.fileExists(atPath: searchRoot.nativeFileSystemPath) else {
            return []
        }

        let tailPattern = segments[wildcardStart...].joined(separator: "/")
        let recursive = tailPattern.contains("**") || segments[wildcardStart...].count > 1

        var results: [GlobMatch] = []
        if !recursive {
            let entries = try fm.contentsOfDirectory(at: searchRoot, includingPropertiesForKeys: nil)
            for entry in entries.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
                let name = entry.lastPathComponent
                if Self.globMatches(pattern: tailPattern, text: name) {
                    let rel = prefixRel.isEmpty ? name : "\(prefixRel)/\(name)"
                    results.append(GlobMatch(url: entry.standardizedFileURL, relativePath: rel))
                }
            }
        } else {
            guard let enumerator = fm.enumerator(
                at: searchRoot,
                includingPropertiesForKeys: [.isDirectoryKey],
                options: []
            ) else {
                return []
            }
            let searchRootNorm = searchRoot.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
            let rootPrefix = searchRootNorm.hasSuffix("/") ? searchRootNorm : searchRootNorm + "/"
            var collected: [(URL, String)] = []
            for case let fileURL as URL in enumerator {
                let std = fileURL.standardizedFileURL
                let stdNorm = std.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
                guard stdNorm.hasPrefix(rootPrefix) else { continue }
                let relFromRoot = String(stdNorm.dropFirst(rootPrefix.count))
                if Self.globMatches(pattern: tailPattern, text: relFromRoot) {
                    let isDir = (try? std.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) ?? false
                    if !isDir {
                        let fullRel = prefixRel.isEmpty ? relFromRoot : "\(prefixRel)/\(relFromRoot)"
                        collected.append((std, fullRel))
                    }
                }
            }
            for (u, rel) in collected.sorted(by: { $0.1 < $1.1 }) {
                results.append(GlobMatch(url: u, relativePath: rel))
            }
        }
        return results
    }

    static func globMatches(pattern: String, text: String) -> Bool {
        let p = Array(pattern)
        let t = Array(text)
        func match(_ pi: Int, _ ti: Int) -> Bool {
            if pi == p.count { return ti == t.count }
            if pi + 1 < p.count && p[pi] == "*" && p[pi + 1] == "*" {
                var nextPi = pi + 2
                if nextPi < p.count && p[nextPi] == "/" {
                    // `**/` matches zero or more path segments.
                    if match(nextPi + 1, ti) { return true }
                }
                while nextPi < p.count && p[nextPi] == "*" { nextPi += 1 }
                for k in ti...t.count {
                    if match(nextPi, k) { return true }
                }
                return false
            }
            if p[pi] == "*" {
                // Single `*` matches anything except `/`.
                if match(pi + 1, ti) { return true }
                if ti < t.count && t[ti] != "/" {
                    return match(pi, ti + 1)
                }
                return false
            }
            if p[pi] == "?" {
                return ti < t.count && t[ti] != "/" && match(pi + 1, ti + 1)
            }
            return ti < t.count && p[pi] == t[ti] && match(pi + 1, ti + 1)
        }
        return match(0, 0)
    }

    /// Maps `..` segments to `_up_` (matching Tauri's macOS bundler convention) and strips leading `./` or `/`.
    private func normalizeBundleRelativePath(_ raw: String) -> String {
        let parts = raw.split(separator: "/").compactMap { seg -> String? in
            if seg.isEmpty || seg == "." { return nil }
            if seg == ".." { return "_up_" }
            return String(seg)
        }
        return parts.joined(separator: "/")
    }

    private func safeJoin(base: URL, relativePath: String) throws -> URL {
        guard !relativePath.contains("\\"), !relativePath.contains(":") else {
            throw StringError("Destination path '\(relativePath)' contains forbidden path characters.")
        }
        let cleanRel = relativePath.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        guard !cleanRel.isEmpty else {
            throw StringError("Empty destination path inside bundle.")
        }
        if cleanRel.split(separator: "/").contains("..") {
            throw StringError("Destination path '\(relativePath)' escapes bundle root.")
        }
        let candidate = base.appendingPathComponent(cleanRel).standardizedFileURL
        let baseStd = base.standardizedFileURL
        let baseNorm = baseStd.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
        let candNorm = candidate.nativeFileSystemPath.replacingOccurrences(of: "\\", with: "/")
        let basePrefix = baseNorm.hasSuffix("/") ? baseNorm : baseNorm + "/"
        #if os(Windows)
        let inside = candNorm.lowercased().hasPrefix(basePrefix.lowercased())
        #else
        let inside = candNorm.hasPrefix(basePrefix)
        #endif
        guard inside else {
            throw StringError("Destination path '\(relativePath)' escapes bundle root '\(baseStd.nativeFileSystemPath)'.")
        }
        return candidate
    }

    private func copyFileOrDirectory(from src: URL, to dst: URL, fileManager fm: FileManager) throws -> Int {
        var isDir: ObjCBool = false
        guard fm.fileExists(atPath: src.nativeFileSystemPath, isDirectory: &isDir) else {
            throw StringError("Source path does not exist: '\(src.nativeFileSystemPath)'.")
        }
        try fm.createDirectory(at: dst.deletingLastPathComponent(), withIntermediateDirectories: true)
        if !isDir.boolValue {
            if fm.fileExists(atPath: dst.nativeFileSystemPath) {
                try fm.removeItem(at: dst)
            }
            try fm.copyItem(at: src, to: dst)
            return 1
        }
        try fm.createDirectory(at: dst, withIntermediateDirectories: true)
        var count = 0
        let children = try fm.contentsOfDirectory(at: src, includingPropertiesForKeys: nil)
        for child in children.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
            let childDst = dst.appendingPathComponent(child.lastPathComponent)
            count += try copyFileOrDirectory(from: child, to: childDst, fileManager: fm)
        }
        return count
    }

    private func makeExecutable(_ url: URL) throws {
        #if !os(Windows)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: url.nativeFileSystemPath)
        #endif
    }

    private static func readBE32(_ data: Data, offset: Int) -> UInt32 {
        (UInt32(data[offset]) << 24)
            | (UInt32(data[offset + 1]) << 16)
            | (UInt32(data[offset + 2]) << 8)
            | UInt32(data[offset + 3])
    }

    private static func appendBE32(_ data: inout Data, _ value: UInt32) {
        var be = value.bigEndian
        withUnsafeBytes(of: &be) { data.append(contentsOf: $0) }
    }
}
