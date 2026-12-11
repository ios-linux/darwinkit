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
        let base = projectRoot
            .appendingPathComponent(moduleRelPath, isDirectory: true)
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
        return (
            sortModulesTopologically(modules),
            moduleMaps.sorted(by: { $0.path < $1.path }),
            headerDirs.sorted(by: { $0.path < $1.path }),
            prebuiltDirs.sorted(by: { $0.path < $1.path })
        )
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
                    arguments: .init(args),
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
        outputModuleURL: URL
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
        ]
        if let swiftResourcesPath = destination.swiftResourcesPath {
            args += ["-resource-dir", swiftResourcesPath]
        }
        args += configuration == .release ? ["-O"] : ["-Onone", "-g"]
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
