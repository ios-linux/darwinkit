import Foundation
import PackLib
import Subprocess
import XUtils

/// Discovers and compiles Kotlin/Native Swift Export (Kotlin 2.5+) generated Swift modules
/// and C/Obj-C bridge module maps into linkable `.swiftmodule` + static archive outputs (#41).
public struct SwiftExportPackager: Sendable {
    public struct ExportedModule: Sendable, Equatable {
        public let name: String
        public let swiftSources: [URL]
        public let moduleMap: URL?
        public let headerDirectories: [URL]
    }

    public init() {}

    public static func defaultStaticLibraryTask(
        module: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration
    ) -> String {
        let configTitle = configuration == .release ? "Release" : "Debug"
        let targetTitle = destination.gradleTarget.prefix(1).uppercased()
            + destination.gradleTarget.dropFirst()
        let prefix = module.hasPrefix(":") ? module : ":\(module)"
        return "\(prefix):linkSwiftExportBinary\(configTitle)Static\(targetTitle)"
    }

    /// Kotlin 2.5's SwiftPM package task for one destination and configuration, e.g.
    /// `:shared:iosSimulatorArm64DebugGenerateSPMPackage` (writes `build/SPMPackage/<target>/<Config>`).
    public static func defaultPackageTask(
        module: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration
    ) -> String {
        let configTitle = configuration == .release ? "Release" : "Debug"
        let prefix = module.hasPrefix(":") ? module : ":\(module)"
        return "\(prefix):\(destination.gradleTarget)\(configTitle)GenerateSPMPackage"
    }

    public static func defaultStaticLibraryURL(
        projectRoot: URL,
        module: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration
    ) -> URL {
        let moduleRelPath = module
            .trimmingCharacters(in: CharacterSet(charactersIn: ":"))
            .replacingOccurrences(of: ":", with: "/")
        let configTitle = configuration == .release ? "Release" : "Debug"
        return projectRoot
            .appendingPathComponent(moduleRelPath, isDirectory: true)
            .appendingPathComponent(
                "build/bin/\(destination.gradleTarget)/SwiftExportBinary\(configTitle)Static/libSwiftExportBinary.a"
            )
    }

    public static func defaultSwiftModulesDirectory(
        projectRoot: URL,
        module: String,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration
    ) -> URL {
        let moduleRelPath = module
            .trimmingCharacters(in: CharacterSet(charactersIn: ":"))
            .replacingOccurrences(of: ":", with: "/")
        let configTitle = configuration == .release ? "Release" : "Debug"
        let moduleRoot = projectRoot.appendingPathComponent(moduleRelPath, isDirectory: true)
        // The generated SwiftPM package (#41) holds every module's sources and exactly the bridge maps they need
        let package = moduleRoot
            .appendingPathComponent("build/SPMPackage/\(destination.gradleTarget)/\(configTitle)", isDirectory: true)
        if package.dirExists { return package }
        let base = moduleRoot
            .appendingPathComponent("build/SwiftExport/\(destination.gradleTarget)/\(configTitle)/files", isDirectory: true)
        if base.dirExists { return base }
        return projectRoot
            .appendingPathComponent(moduleRelPath, isDirectory: true)
            .appendingPathComponent("build/SPMPackage", isDirectory: true)
    }

    /// Discovers exported Swift modules and C bridge module maps beneath `root`.
    /// Each directory containing `.swift` sources defines a module named after its directory.
    public static func discoverModules(
        in root: URL,
        extraHeadersDir: URL? = nil
    ) throws -> (modules: [ExportedModule], moduleMaps: [URL], headerDirs: [URL], prebuiltModuleDirs: [URL]) {
        let fm = FileManager.default
        guard root.dirExists else {
            return ([], [], extraHeadersDir.map { [$0] } ?? [], [])
        }
        var swiftByDir: [URL: [URL]] = [:]
        var moduleMaps: [URL] = []
        var headerDirSet: Set<String> = []
        var headerDirs: [URL] = []
        var prebuiltDirSet: Set<String> = []
        var prebuiltDirs: [URL] = []

        if let extra = extraHeadersDir, extra.dirExists, headerDirSet.insert(extra.nativeFileSystemPath).inserted {
            headerDirs.append(extra)
        }
        guard let enumerator = fm.enumerator(
            at: root,
            includingPropertiesForKeys: [.isRegularFileKey],
            options: [.skipsHiddenFiles]
        ) else {
            return ([], [], headerDirs, [])
        }
        for case let url as URL in enumerator {
            let ext = url.pathExtension.lowercased()
            if ext == "swift" {
                // a SwiftPM manifest is not module source
                if url.lastPathComponent == "Package.swift" { continue }
                let dir = url.deletingLastPathComponent().standardizedFileURL
                swiftByDir[dir, default: []].append(url.standardizedFileURL)
            } else if url.lastPathComponent == "module.modulemap" {
                let standardized = url.standardizedFileURL
                moduleMaps.append(standardized)
                let parent = standardized.deletingLastPathComponent()
                if headerDirSet.insert(parent.nativeFileSystemPath).inserted {
                    headerDirs.append(parent)
                }
            } else if ext == "h" {
                let parent = url.deletingLastPathComponent().standardizedFileURL
                if headerDirSet.insert(parent.nativeFileSystemPath).inserted {
                    headerDirs.append(parent)
                }
            } else if ext == "swiftmodule" {
                let parent = url.deletingLastPathComponent().standardizedFileURL
                if prebuiltDirSet.insert(parent.nativeFileSystemPath).inserted {
                    prebuiltDirs.append(parent)
                }
            }
        }

        let modules: [ExportedModule] = swiftByDir.keys.sorted(by: { $0.nativeFileSystemPath < $1.nativeFileSystemPath }).map { dir in
            let sources = (swiftByDir[dir] ?? []).sorted(by: { $0.nativeFileSystemPath < $1.nativeFileSystemPath })
            let localMap = dir.appendingPathComponent("module.modulemap")
            let hasMap = fm.fileExists(atPath: localMap.nativeFileSystemPath)
            return ExportedModule(
                name: dir.lastPathComponent,
                swiftSources: sources,
                moduleMap: hasMap ? localMap : nil,
                headerDirectories: hasMap ? [dir] : []
            )
        }
        // a dropped duplicate map's directory must not stay a header search path either: Clang would find the
        // map there by implicit module-map lookup and redefine the module
        let keptMaps = uniqueModuleMaps(moduleMaps)
        let droppedDirs = Set(moduleMaps.filter { !keptMaps.contains($0) }.map { $0.deletingLastPathComponent().nativeFileSystemPath })
        return (
            sortModulesTopologically(modules),
            keptMaps,
            headerDirs.filter { !droppedDirs.contains($0.nativeFileSystemPath) }.sorted(by: { $0.nativeFileSystemPath < $1.nativeFileSystemPath }),
            prebuiltDirs.sorted(by: { $0.nativeFileSystemPath < $1.nativeFileSystemPath })
        )
    }

    /// Kotlin's SwiftPM package ships each Objective-C bridge map twice (`OtherIncludes/<X>/module.modulemap` and
    /// `Sources/<X>/include/module.modulemap`); passing both redefines the module (#41). Keeps one map per declared
    /// module set, preferring the target's own `Sources/<X>/include` copy.
    public static func uniqueModuleMaps(_ maps: [URL]) -> [URL] {
        func declared(_ url: URL) -> String {
            guard let text = try? String(contentsOf: url, encoding: .utf8) else { return url.nativeFileSystemPath }
            var names: [String] = []
            // top-level declarations only (submodules are indented inside their parent)
            for line in text.split(separator: "\n") where !(line.first?.isWhitespace ?? true) {
                var words = line.split(whereSeparator: { $0 == " " || $0 == "\t" || $0 == "{" })[...]
                while let first = words.first, first == "framework" || first == "explicit" {
                    words = words.dropFirst()
                }
                if words.first == "module", words.count > 1 {
                    names.append(String(words[words.startIndex + 1]))
                }
            }
            return names.isEmpty ? url.nativeFileSystemPath : names.sorted().joined(separator: ",")
        }
        func rank(_ url: URL) -> Int {
            let parts = url.pathComponents
            return parts.contains("Sources") && parts.contains("include") ? 0 : parts.contains("OtherIncludes") ? 2 : 1
        }
        var chosen: [String: URL] = [:]
        for url in maps.sorted(by: { $0.nativeFileSystemPath < $1.nativeFileSystemPath }) {
            let key = declared(url)
            if let current = chosen[key], rank(current) <= rank(url) { continue }
            chosen[key] = url
        }
        return chosen.values.sorted(by: { $0.nativeFileSystemPath < $1.nativeFileSystemPath })
    }

    /// Extracts the imported module name from a single trimmed Swift source line, supporting
    /// Swift 6 access-level imports (`public`/`package`/`internal`/`fileprivate`/`private`) and
    /// leading import attributes (`@_exported`, `@_implementationOnly`, `@preconcurrency`).
    private static func importedModuleName(fromTrimmedLine line: String) -> String? {
        var rest = line[...]
        while rest.hasPrefix("@") {
            guard let sp = rest.firstIndex(where: \.isWhitespace) else { return nil }
            rest = rest[sp...].drop(while: \.isWhitespace)
        }
        for access in ["public", "package", "internal", "fileprivate", "private"] {
            if rest.hasPrefix(access) {
                let after = rest.dropFirst(access.count)
                if after.first?.isWhitespace == true {
                    rest = after.drop(while: \.isWhitespace)
                    break
                }
            }
        }
        guard rest.hasPrefix("import") else { return nil }
        let afterImport = rest.dropFirst("import".count)
        guard afterImport.first?.isWhitespace == true else { return nil }
        let body = afterImport.drop(while: \.isWhitespace)
        let tokens = body.split(whereSeparator: { $0.isWhitespace || $0 == ";" })
        guard let first = tokens.first else { return nil }
        let kindKeywords: Set<Substring> = ["typealias", "struct", "class", "enum", "protocol", "let", "var", "func"]
        let rawModule = (kindKeywords.contains(first) && tokens.count >= 2) ? tokens[1] : first
        guard let moduleRoot = rawModule.split(separator: ".").first, !moduleRoot.isEmpty else { return nil }
        return String(moduleRoot)
    }

    /// Groups Swift Export modules into topological waves where modules within each wave have
    /// no mutual dependencies and can be compiled concurrently. Cycle breaks emit 1-element waves
    /// to preserve deterministic serial fallback.
    public static func sortModulesIntoWaves(_ modules: [ExportedModule]) -> [[ExportedModule]] {
        let byName = Dictionary(uniqueKeysWithValues: modules.map { ($0.name, $0) })
        let names = Set(byName.keys)
        var deps: [String: Set<String>] = [:]
        for mod in modules {
            var modDeps: Set<String> = []
            for src in mod.swiftSources {
                guard let text = try? String(contentsOf: src, encoding: .utf8) else { continue }
                for line in text.split(whereSeparator: \.isNewline) {
                    let trimmed = line.trimmingCharacters(in: .whitespaces)
                    if let imported = importedModuleName(fromTrimmedLine: trimmed),
                       imported != mod.name && names.contains(imported) {
                        modDeps.insert(imported)
                    }
                }
            }
            deps[mod.name] = modDeps
        }

        var remaining = Set(names)
        var waves: [[ExportedModule]] = []
        while !remaining.isEmpty {
            let ready = remaining.filter { name in
                (deps[name] ?? []).allSatisfy { !remaining.contains($0) }
            }.sorted()
            let batch = ready.isEmpty ? [remaining.sorted()[0]] : ready
            waves.append(batch.compactMap { byName[$0] })
            for name in batch {
                remaining.remove(name)
            }
        }
        return waves
    }

    /// Orders Swift Export modules so dependencies imported by other modules are compiled first.
    public static func sortModulesTopologically(_ modules: [ExportedModule]) -> [ExportedModule] {
        sortModulesIntoWaves(modules).flatMap { $0 }
    }

    /// Packages a Kotlin/Native Swift Export static archive and its generated Swift modules
    /// into a `SwiftExportArtifacts` descriptor ready for `OriginalHostCompiler`.
    public func package(
        staticLibraryURL: URL,
        swiftModulesDir: URL,
        extraHeadersDir: URL?,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration,
        stagingDir: URL
    ) async throws -> SwiftExportArtifacts {
        let fm = FileManager.default
        guard fm.fileExists(atPath: staticLibraryURL.nativeFileSystemPath) else {
            throw StringError("Swift Export static library not found at '\(staticLibraryURL.nativeFileSystemPath)'.")
        }
        let discovered = try Self.discoverModules(in: swiftModulesDir, extraHeadersDir: extraHeadersDir)
        var moduleSearchPaths = discovered.prebuiltModuleDirs
        var archives: [URL] = [staticLibraryURL]

        if !discovered.modules.isEmpty {
            guard let sdkRoot = destination.sdkRootPath else {
                throw StringError("No Apple SDK root resolved for Swift Export target '\(destination.triple)'.")
            }
            let outDir = stagingDir.appendingPathComponent("swift-export-\(destination.konanTarget)", isDirectory: true)
            let moduleCacheDir = outDir.appendingPathComponent("module-cache", isDirectory: true)
            try fm.createDirectory(at: outDir, withIntermediateDirectories: true)
            try fm.createDirectory(at: moduleCacheDir, withIntermediateDirectories: true)
            moduleSearchPaths.append(outDir)

            let swiftc = try await BuildSettings.swiftcURL()
            let toolsDir = try Self.librarianToolsDirectory(destination: destination, stagingDir: outDir)
            let waves = Self.sortModulesIntoWaves(discovered.modules)
            let maxConcurrency = max(1, min(ProcessInfo.processInfo.activeProcessorCount, 6))
            let searchPathsSnapshot = moduleSearchPaths

            for wave in waves {
                if wave.count == 1, let mod = wave.first {
                    let archiveURL = outDir.appendingPathComponent("lib\(mod.name).a")
                    let moduleURL = outDir.appendingPathComponent("\(mod.name).swiftmodule")
                    let args = Self.buildModuleCompileArguments(
                        module: mod,
                        destination: destination,
                        configuration: configuration,
                        sdkRoot: sdkRoot,
                        moduleSearchPaths: searchPathsSnapshot,
                        headerSearchPaths: discovered.headerDirs,
                        moduleMapPaths: discovered.moduleMaps,
                        outputArchiveURL: archiveURL,
                        outputModuleURL: moduleURL,
                        moduleCachePath: moduleCacheDir
                    )
                    try await Subprocess.run(
                        .path(swiftc),
                        arguments: .init(args + (toolsDir.map { ["-tools-directory", $0.nativeFileSystemPath] } ?? [])),
                        environment: HostToolEnvironment.child(),
                        output: .currentStandardOutput,
                        error: .currentStandardError
                    ).checkSuccess()
                    archives.append(archiveURL)
                } else {
                    try await withThrowingTaskGroup(of: Void.self) { group in
                        var nextIdx = 0
                        while nextIdx < min(maxConcurrency, wave.count) {
                            let mod = wave[nextIdx]
                            nextIdx += 1
                            let archiveURL = outDir.appendingPathComponent("lib\(mod.name).a")
                            let moduleURL = outDir.appendingPathComponent("\(mod.name).swiftmodule")
                            let args = Self.buildModuleCompileArguments(
                                module: mod,
                                destination: destination,
                                configuration: configuration,
                                sdkRoot: sdkRoot,
                                moduleSearchPaths: searchPathsSnapshot,
                                headerSearchPaths: discovered.headerDirs,
                                moduleMapPaths: discovered.moduleMaps,
                                outputArchiveURL: archiveURL,
                                outputModuleURL: moduleURL,
                                moduleCachePath: moduleCacheDir
                            )
                            let fullArgs = args + (toolsDir.map { ["-tools-directory", $0.nativeFileSystemPath] } ?? [])
                            group.addTask {
                                try await Subprocess.run(
                                    .path(swiftc),
                                    arguments: .init(fullArgs),
                                    environment: HostToolEnvironment.child(),
                                    output: .currentStandardOutput,
                                    error: .currentStandardError
                                ).checkSuccess()
                            }
                        }
                        while let result = await group.nextResult() {
                            switch result {
                            case .success:
                                if nextIdx < wave.count && !Task.isCancelled {
                                    let mod = wave[nextIdx]
                                    nextIdx += 1
                                    let archiveURL = outDir.appendingPathComponent("lib\(mod.name).a")
                                    let moduleURL = outDir.appendingPathComponent("\(mod.name).swiftmodule")
                                    let args = Self.buildModuleCompileArguments(
                                        module: mod,
                                        destination: destination,
                                        configuration: configuration,
                                        sdkRoot: sdkRoot,
                                        moduleSearchPaths: searchPathsSnapshot,
                                        headerSearchPaths: discovered.headerDirs,
                                        moduleMapPaths: discovered.moduleMaps,
                                        outputArchiveURL: archiveURL,
                                        outputModuleURL: moduleURL,
                                        moduleCachePath: moduleCacheDir
                                    )
                                    let fullArgs = args + (toolsDir.map { ["-tools-directory", $0.nativeFileSystemPath] } ?? [])
                                    group.addTask {
                                        try await Subprocess.run(
                                            .path(swiftc),
                                            arguments: .init(fullArgs),
                                            environment: HostToolEnvironment.child(),
                                            output: .currentStandardOutput,
                                            error: .currentStandardError
                                        ).checkSuccess()
                                    }
                                }
                            case .failure(let error):
                                group.cancelAll()
                                throw error
                            }
                        }
                    }
                    for mod in wave {
                        archives.append(outDir.appendingPathComponent("lib\(mod.name).a"))
                    }
                }
            }
        }

        return SwiftExportArtifacts(
            staticLibraries: archives,
            moduleSearchPaths: moduleSearchPaths,
            moduleMapPaths: discovered.moduleMaps,
            headerSearchPaths: discovered.headerDirs
        )
    }

    /// `swiftc -emit-library -static` for an Apple target archives with Apple's `libtool`. The darwin SDK toolset
    /// ships it as `llvm-lib` (renamed for swift-build), and Linux has it as `llvm-libtool-darwin`: a directory with a
    /// `libtool` link to the first one found (and a `dsymutil` link for -g), for `-tools-directory` (nil when no
    /// librarian is there; swiftc then looks itself).
    static func librarianToolsDirectory(
        destination: AppleBuildDestination,
        stagingDir: URL,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) throws -> URL? {
        let fm = FileManager.default
        #if os(Windows)
        let ext = ".exe"
        let sep: Character = ";"
        let pathVal = environment.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }?.value ?? ""
        #else
        let ext = ""
        let sep: Character = ":"
        let pathVal = environment["PATH"] ?? ""
        #endif
        var candidates: [URL] = []
        if let bin = destination.toolsetBinPath {
            let dir = URL(fileURLWithPath: bin)
            candidates += ["llvm-lib\(ext)", "libtool\(ext)", "llvm-libtool-darwin\(ext)"].map { dir.appendingPathComponent($0) }
        }
        let path = pathVal.split(separator: sep).map { URL(fileURLWithPath: String($0)) }
        for name in ["llvm-libtool-darwin\(ext)"] + (14...30).reversed().map({ "llvm-libtool-darwin-\($0)\(ext)" }) {
            candidates += path.map { $0.appendingPathComponent(name) }
        }
        guard let tool = candidates.first(where: { fm.isExecutableFile(atPath: $0.nativeFileSystemPath) }) else { return nil }
        let dir = stagingDir.appendingPathComponent("tools", isDirectory: true)
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        try link(dir.appendingPathComponent("libtool\(ext)"), to: tool)
        // a debug (-g) library also gets a dSYM: dsymutil from the toolset, else dsymutil[-N] / llvm-dsymutil[-N] on PATH
        let dsymutil = ReleaseSymbols.tool(for: destination, environment: environment)
        if let dsymutil { try link(dir.appendingPathComponent("dsymutil\(ext)"), to: dsymutil) }
        return dir

        func link(_ link: URL, to target: URL) throws {
            if (try? fm.destinationOfSymbolicLink(atPath: link.nativeFileSystemPath)) != nil
                || fm.fileExists(atPath: link.nativeFileSystemPath) {
                try fm.removeItem(at: link)
            }
            #if os(Windows)
            let resolved = target.resolvingSymlinksInPath()
            try fm.copyItem(at: resolved, to: link)
            let srcShim = resolved.deletingPathExtension().appendingPathExtension("shim")
            if fm.fileExists(atPath: srcShim.nativeFileSystemPath) {
                let dstShim = link.deletingPathExtension().appendingPathExtension("shim")
                if fm.fileExists(atPath: dstShim.nativeFileSystemPath) {
                    try fm.removeItem(at: dstShim)
                }
                if let shimText = try? String(contentsOf: srcShim, encoding: .utf8) {
                    let baseDir = resolved.deletingLastPathComponent()
                    let rewritten = Self.absolutizeShimTargets(shimText, relativeTo: baseDir)
                    try Data(rewritten.utf8).write(to: dstShim, options: .atomic)
                } else {
                    try fm.copyItem(at: srcShim, to: dstShim)
                }
            }
            #else
            let standardizedTarget = target.standardizedFileURL
            let resolved = target.resolvingSymlinksInPath()
            // Wrap POSIX shell wrappers that inspect $0 / dirname / BASH_SOURCE / readlink
            // (e.g. `bin/llvm-lib` from darwin-tools-linux-llvm >= 1.3.0), AND wrap multicall
            // symlinks (`llvm-libtool-darwin -> llvm`) whose resolved basename differs from the
            // invoked tool name so `argv[0]` stays `llvm-libtool-darwin` instead of `libtool`.
            let needsScriptWrap: Bool
            if let data = try? Data(contentsOf: resolved, options: .mappedIfSafe),
               let script = String(data: data.prefix(1024), encoding: .utf8),
               script.hasPrefix("#!") {
                needsScriptWrap = script.contains("dirname")
                    || script.contains("$0")
                    || script.contains("${0")
                    || script.contains("BASH_SOURCE")
                    || script.contains("readlink")
            } else {
                needsScriptWrap = false
            }
            let isMulticallSymlink = resolved.lastPathComponent != standardizedTarget.lastPathComponent
            if needsScriptWrap || isMulticallSymlink {
                let execPath = isMulticallSymlink ? standardizedTarget.nativeFileSystemPath : resolved.nativeFileSystemPath
                let quoted = execPath.replacingOccurrences(of: "'", with: "'\\''")
                let body = "#!/bin/sh\nexec '\(quoted)' \"$@\"\n"
                try Data(body.utf8).write(to: link)
                try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: link.nativeFileSystemPath)
            } else {
                try fm.createSymbolicLink(at: link, withDestinationURL: resolved)
            }
            #endif
        }
    }

    /// Rewrites any relative `target=...` path inside a Windows `.shim` sidecar to an absolute
    /// path resolved against `baseDir` so copying the shim into a staging `tools/` dir stays valid.
    /// Emits `target=<path>` (no spaces or quotes) matching `darwinkit-shim`'s exact parser.
    package static func absolutizeShimTargets(_ content: String, relativeTo baseDir: URL) -> String {
        let normalized = content.replacingOccurrences(of: "\r\n", with: "\n")
        return normalized
            .split(separator: "\n", omittingEmptySubsequences: false)
            .map { rawLine -> String in
                let line = String(rawLine)
                let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
                guard let eq = trimmed.firstIndex(of: "="),
                      trimmed[..<eq].trimmingCharacters(in: .whitespaces).lowercased() == "target" else {
                    return line
                }
                let rawValue = trimmed[trimmed.index(after: eq)...]
                    .trimmingCharacters(in: .whitespacesAndNewlines)
                    .trimmingCharacters(in: CharacterSet(charactersIn: "\""))
                guard !rawValue.isEmpty else { return line }
                let isAbs = rawValue.hasPrefix("/")
                    || rawValue.hasPrefix("\\")
                    || (rawValue.count >= 2 && rawValue[rawValue.index(after: rawValue.startIndex)] == ":")
                if isAbs { return line }
                let resolved = baseDir.appendingPathComponent(rawValue.replacingOccurrences(of: "\\", with: "/")).standardizedFileURL
                return "target=\(resolved.nativeFileSystemPath)"
            }
            .joined(separator: "\n")
    }

    // swiftlint:disable:next function_parameter_count
    public static func buildModuleCompileArguments(
        module: ExportedModule,
        destination: AppleBuildDestination,
        configuration: BuildConfiguration,
        sdkRoot: String,
        moduleSearchPaths: [URL],
        headerSearchPaths: [URL],
        moduleMapPaths: [URL],
        outputArchiveURL: URL,
        outputModuleURL: URL,
        packageName: String = "KotlinSwiftExport",
        moduleCachePath: URL? = nil
    ) -> [String] {
        var args: [String] = [
            "-sdk", sdkRoot,
            "-target", destination.clangTriple,
            "-module-name", module.name,
            "-parse-as-library",
            "-emit-library",
            "-static",
            "-emit-module",
            "-emit-module-path", outputModuleURL.nativeFileSystemPath,
            "-Xfrontend", "-enable-cross-import-overlays",
            // the generated sources use `package` access across the exported modules (#41)
            "-package-name", packageName,
        ]
        if let moduleCachePath {
            args += ["-module-cache-path", moduleCachePath.nativeFileSystemPath]
        }
        if let swiftResourcesPath = destination.swiftResourcesPath {
            args += ["-resource-dir", swiftResourcesPath]
        }
        // -g to the frontend only: the objects keep their DWARF, and the driver plans no dSYM for the archive
        // (its dsymutil step found no tool on Linux: "unableToFind(tool: dsymutil)")
        args += configuration == .release ? ["-O"] : ["-Onone", "-Xfrontend", "-g"]
        for dir in moduleSearchPaths {
            args += ["-I", dir.nativeFileSystemPath]
        }
        for dir in headerSearchPaths {
            args += ["-Xcc", "-I", "-Xcc", dir.nativeFileSystemPath]
        }
        for mapFile in moduleMapPaths {
            args += ["-Xcc", "-fmodule-map-file=\(mapFile.nativeFileSystemPath)"]
        }
        args += module.swiftSources.map(\.nativeFileSystemPath)
        args += ["-o", outputArchiveURL.nativeFileSystemPath]
        return args
    }
}
