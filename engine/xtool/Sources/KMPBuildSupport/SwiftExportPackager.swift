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

        if let extra = extraHeadersDir, extra.dirExists, headerDirSet.insert(extra.path).inserted {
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
                if headerDirSet.insert(parent.path).inserted {
                    headerDirs.append(parent)
                }
            } else if ext == "h" {
                let parent = url.deletingLastPathComponent().standardizedFileURL
                if headerDirSet.insert(parent.path).inserted {
                    headerDirs.append(parent)
                }
            } else if ext == "swiftmodule" {
                let parent = url.deletingLastPathComponent().standardizedFileURL
                if prebuiltDirSet.insert(parent.path).inserted {
                    prebuiltDirs.append(parent)
                }
            }
        }

        let modules: [ExportedModule] = swiftByDir.keys.sorted(by: { $0.path < $1.path }).map { dir in
            let sources = (swiftByDir[dir] ?? []).sorted(by: { $0.path < $1.path })
            let localMap = dir.appendingPathComponent("module.modulemap")
            let hasMap = fm.fileExists(atPath: localMap.path)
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
        let droppedDirs = Set(moduleMaps.filter { !keptMaps.contains($0) }.map { $0.deletingLastPathComponent().path })
        return (
            sortModulesTopologically(modules),
            keptMaps,
            headerDirs.filter { !droppedDirs.contains($0.path) }.sorted(by: { $0.path < $1.path }),
            prebuiltDirs.sorted(by: { $0.path < $1.path })
        )
    }

    /// Kotlin's SwiftPM package ships each Objective-C bridge map twice (`OtherIncludes/<X>/module.modulemap` and
    /// `Sources/<X>/include/module.modulemap`); passing both redefines the module (#41). Keeps one map per declared
    /// module set, preferring the target's own `Sources/<X>/include` copy.
    public static func uniqueModuleMaps(_ maps: [URL]) -> [URL] {
        func declared(_ url: URL) -> String {
            guard let text = try? String(contentsOf: url, encoding: .utf8) else { return url.path }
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
            return names.isEmpty ? url.path : names.sorted().joined(separator: ",")
        }
        func rank(_ url: URL) -> Int {
            let parts = url.pathComponents
            return parts.contains("Sources") && parts.contains("include") ? 0 : parts.contains("OtherIncludes") ? 2 : 1
        }
        var chosen: [String: URL] = [:]
        for url in maps.sorted(by: { $0.path < $1.path }) {
            let key = declared(url)
            if let current = chosen[key], rank(current) <= rank(url) { continue }
            chosen[key] = url
        }
        return chosen.values.sorted(by: { $0.path < $1.path })
    }

    /// Orders Swift Export modules so dependencies imported by other modules are compiled first.
    public static func sortModulesTopologically(_ modules: [ExportedModule]) -> [ExportedModule] {
        let byName = Dictionary(uniqueKeysWithValues: modules.map { ($0.name, $0) })
        let names = Set(byName.keys)
        var deps: [String: Set<String>] = [:]
        for mod in modules {
            var modDeps: Set<String> = []
            for src in mod.swiftSources {
                guard let text = try? String(contentsOf: src, encoding: .utf8) else { continue }
                for line in text.split(separator: "\n") {
                    let trimmed = line.trimmingCharacters(in: .whitespaces)
                    let candidate: Substring?
                    if trimmed.hasPrefix("import ") {
                        candidate = trimmed.dropFirst("import ".count)
                    } else if trimmed.hasPrefix("@_exported import ") {
                        candidate = trimmed.dropFirst("@_exported import ".count)
                    } else {
                        candidate = nil
                    }
                    if let raw = candidate?.split(whereSeparator: { $0 == " " || $0 == "." || $0 == ";" }).first {
                        let imported = String(raw)
                        if imported != mod.name && names.contains(imported) {
                            modDeps.insert(imported)
                        }
                    }
                }
            }
            deps[mod.name] = modDeps
        }

        var remaining = Set(names)
        var ordered: [ExportedModule] = []
        while !remaining.isEmpty {
            let ready = remaining.filter { name in
                (deps[name] ?? []).allSatisfy { !remaining.contains($0) }
            }.sorted()
            let batch = ready.isEmpty ? [remaining.sorted()[0]] : ready
            for name in batch {
                if let mod = byName[name] {
                    ordered.append(mod)
                }
                remaining.remove(name)
            }
        }
        return ordered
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
        guard fm.fileExists(atPath: staticLibraryURL.path) else {
            throw StringError("Swift Export static library not found at '\(staticLibraryURL.path)'.")
        }
        let discovered = try Self.discoverModules(in: swiftModulesDir, extraHeadersDir: extraHeadersDir)
        var moduleSearchPaths = discovered.prebuiltModuleDirs
        var archives: [URL] = [staticLibraryURL]

        if !discovered.modules.isEmpty {
            guard let sdkRoot = destination.sdkRootPath else {
                throw StringError("No Apple SDK root resolved for Swift Export target '\(destination.triple)'.")
            }
            let outDir = stagingDir.appendingPathComponent("swift-export-\(destination.konanTarget)", isDirectory: true)
            try fm.createDirectory(at: outDir, withIntermediateDirectories: true)
            moduleSearchPaths.append(outDir)

            let swiftc = try await BuildSettings.swiftcURL()
            let toolsDir = try Self.librarianToolsDirectory(destination: destination, stagingDir: outDir)
            for mod in discovered.modules {
                let archiveURL = outDir.appendingPathComponent("lib\(mod.name).a")
                let moduleURL = outDir.appendingPathComponent("\(mod.name).swiftmodule")
                let args = Self.buildModuleCompileArguments(
                    module: mod,
                    destination: destination,
                    configuration: configuration,
                    sdkRoot: sdkRoot,
                    moduleSearchPaths: moduleSearchPaths,
                    headerSearchPaths: discovered.headerDirs,
                    moduleMapPaths: discovered.moduleMaps,
                    outputArchiveURL: archiveURL,
                    outputModuleURL: moduleURL
                )
                try await Subprocess.run(
                    .path(swiftc),
                    arguments: .init(args + (toolsDir.map { ["-tools-directory", $0.path] } ?? [])),
                    environment: HostToolEnvironment.child(),
                    output: .currentStandardOutput,
                    error: .currentStandardError
                ).checkSuccess()
                archives.append(archiveURL)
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
        guard let tool = candidates.first(where: { fm.isExecutableFile(atPath: $0.path) }) else { return nil }
        let dir = stagingDir.appendingPathComponent("tools", isDirectory: true)
        try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        try link(dir.appendingPathComponent("libtool\(ext)"), to: tool)
        // a debug (-g) library also gets a dSYM: dsymutil from the toolset, else dsymutil[-N] / llvm-dsymutil[-N] on PATH
        let dsymutil = ReleaseSymbols.tool(for: destination, environment: environment)
        if let dsymutil { try link(dir.appendingPathComponent("dsymutil\(ext)"), to: dsymutil) }
        return dir

        func link(_ link: URL, to target: URL) throws {
            if (try? fm.destinationOfSymbolicLink(atPath: link.path)) != nil || fm.fileExists(atPath: link.path) {
                try fm.removeItem(at: link)
            }
            #if os(Windows)
            let resolved = target.resolvingSymlinksInPath()
            try fm.copyItem(at: resolved, to: link)
            let srcShim = resolved.deletingPathExtension().appendingPathExtension("shim")
            if fm.fileExists(atPath: srcShim.path) {
                let dstShim = link.deletingPathExtension().appendingPathExtension("shim")
                if fm.fileExists(atPath: dstShim.path) {
                    try fm.removeItem(at: dstShim)
                }
                try fm.copyItem(at: srcShim, to: dstShim)
            }
            #else
            let resolved = target.resolvingSymlinksInPath()
            // darwin-tools-linux-llvm >= 1.3.0 ships `bin/llvm-lib` as a shell wrapper invoking
            // `exec "$(dirname "$0")/llvm" llvm-libtool-darwin "$@"`. Symlinking it as `tools/libtool`
            // makes `$(dirname "$0")` resolve to `tools/` where `llvm` does not exist; wrap it so
            // `$0` stays inside the toolset's `bin/` directory.
            if let data = try? Data(contentsOf: resolved, options: .mappedIfSafe),
               let script = String(data: data.prefix(512), encoding: .utf8),
               script.hasPrefix("#!"),
               script.contains("dirname") {
                let quoted = resolved.path.replacingOccurrences(of: "'", with: "'\\''")
                let body = "#!/bin/sh\nexec '\(quoted)' \"$@\"\n"
                try Data(body.utf8).write(to: link)
                try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: link.path)
            } else {
                try fm.createSymbolicLink(at: link, withDestinationURL: resolved)
            }
            #endif
        }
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
        packageName: String = "KotlinSwiftExport"
    ) -> [String] {
        var args: [String] = [
            "-sdk", sdkRoot,
            "-target", destination.clangTriple,
            "-module-name", module.name,
            "-parse-as-library",
            "-emit-library",
            "-static",
            "-emit-module",
            "-emit-module-path", outputModuleURL.path,
            "-Xfrontend", "-enable-cross-import-overlays",
            // the generated sources use `package` access across the exported modules (#41)
            "-package-name", packageName,
        ]
        if let swiftResourcesPath = destination.swiftResourcesPath {
            args += ["-resource-dir", swiftResourcesPath]
        }
        // -g to the frontend only: the objects keep their DWARF, and the driver plans no dSYM for the archive
        // (its dsymutil step found no tool on Linux: "unableToFind(tool: dsymutil)")
        args += configuration == .release ? ["-O"] : ["-Onone", "-Xfrontend", "-g"]
        for dir in moduleSearchPaths {
            args += ["-I", dir.path]
        }
        for dir in headerSearchPaths {
            args += ["-Xcc", "-I", "-Xcc", dir.path]
        }
        for mapFile in moduleMapPaths {
            args += ["-Xcc", "-fmodule-map-file=\(mapFile.path)"]
        }
        args += module.swiftSources.map(\.path)
        args += ["-o", outputArchiveURL.path]
        return args
    }
}
