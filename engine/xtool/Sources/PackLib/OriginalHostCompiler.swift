import Foundation
import Subprocess
import XUtils

/// Compiles and links an application's original Swift and/or Objective-C host files
/// against produced static or dynamic frameworks for an AppleBuildDestination.
public struct OriginalHostCompiler: Sendable {
    public struct Request: Sendable {
        public let moduleName: String
        public let executableName: String
        public let destination: AppleBuildDestination
        public let configuration: BuildConfiguration
        public let swiftSources: [URL]
        public let objcSources: [URL]
        public let bridgingHeader: URL?
        public let prefixHeader: URL?
        public let frameworks: [StagedFramework]
        public let swiftLanguageMode: String
        public let swiftDefines: [String]
        public let linkedFrameworks: [String]
        public let linkedLibraries: [String]
        public let headerSearchPaths: [URL]
        public let extraObjCFlags: [String]
        public let extraSwiftFlags: [String]
        public let extraLinkerFlags: [String]
        public let lto: String?
        package var symbolObjectsDirectory: URL?
        public let entitlementsSectionURL: URL?
        public let outputExecutableURL: URL
        public let moduleCacheDirectory: URL?
        public let accelerationFlags: [String]
        public let hotReload: Bool

        public init(
            moduleName: String,
            executableName: String,
            destination: AppleBuildDestination,
            configuration: BuildConfiguration,
            swiftSources: [URL],
            objcSources: [URL] = [],
            bridgingHeader: URL? = nil,
            prefixHeader: URL? = nil,
            frameworks: [StagedFramework] = [],
            swiftLanguageMode: String = "5",
            swiftDefines: [String] = [],
            linkedFrameworks: [String] = [],
            linkedLibraries: [String] = [],
            headerSearchPaths: [URL] = [],
            extraObjCFlags: [String] = [],
            extraSwiftFlags: [String] = [],
            extraLinkerFlags: [String] = [],
            lto: String? = nil,
            entitlementsSectionURL: URL? = nil,
            outputExecutableURL: URL,
            moduleCacheDirectory: URL? = nil,
            accelerationFlags: [String] = [],
            hotReload: Bool = false
        ) {
            self.moduleName = moduleName
            self.executableName = executableName
            self.destination = destination
            self.configuration = configuration
            self.swiftSources = swiftSources
            self.objcSources = objcSources
            self.bridgingHeader = bridgingHeader
            self.prefixHeader = prefixHeader
            self.frameworks = frameworks
            self.swiftLanguageMode = swiftLanguageMode
            self.swiftDefines = swiftDefines
            self.linkedFrameworks = linkedFrameworks
            self.linkedLibraries = linkedLibraries
            self.headerSearchPaths = headerSearchPaths
            self.extraObjCFlags = extraObjCFlags
            self.extraSwiftFlags = extraSwiftFlags
            self.extraLinkerFlags = extraLinkerFlags
            self.lto = lto
            self.entitlementsSectionURL = entitlementsSectionURL
            self.outputExecutableURL = outputExecutableURL
            self.moduleCacheDirectory = moduleCacheDirectory
            self.accelerationFlags = accelerationFlags
            self.hotReload = hotReload
        }
    }

    public init() {}

    /// Builds the deterministic swiftc invocation arguments for compiling and linking
    /// an original Swift host without invoking a generated synthetic main.
    public static func buildSwiftcArguments(
        for request: Request,
        sdkRoot: String,
        objcObjects: [URL]
    ) -> [String] {
        var args = baseCompilerFlags(for: request, sdkRoot: sdkRoot)
        args += frameworkAndLinkerFlags(for: request, sdkRoot: sdkRoot)
        args += request.extraSwiftFlags
        args += request.extraLinkerFlags.flatMap { ["-Xlinker", $0] }
        args += request.swiftSources.map(\.nativeFileSystemPath)
        args += objcObjects.map(\.nativeFileSystemPath)
        args += ["-o", request.outputExecutableURL.nativeFileSystemPath]
        return args
    }

    private static func baseCompilerFlags(for request: Request, sdkRoot: String) -> [String] {
        var args: [String] = [
            "-sdk", sdkRoot,
            "-target", request.destination.clangTriple,
            "-module-name", request.moduleName,
            "-swift-version", request.swiftLanguageMode,
            "-parse-as-library",
            "-Xfrontend", "-enable-cross-import-overlays",
        ]
        // The SDK's Swift resource directory supplies the target's Clang importer resources.
        if let swiftResourcesPath = request.destination.swiftResourcesPath {
            args += ["-resource-dir", swiftResourcesPath]
        }
        if let moduleCacheDir = request.moduleCacheDirectory {
            args += ["-module-cache-path", moduleCacheDir.nativeFileSystemPath]
        }
        if !request.accelerationFlags.isEmpty {
            args += request.accelerationFlags
        }
        if request.hotReload {
            args += SwiftExplicitModulesCAS.hotReloadFlags(wrapForSwiftPM: false)
        }
        // Debug info goes to the frontend only: the objects keep their DWARF and the driver plans no dSYM job for the
        // linked executable (dsymutil is not on Linux runners: "unableToFind(tool: dsymutil)"); release dSYMs are made
        // separately by ReleaseSymbols from symbolObjectsDirectory.
        args += request.configuration == .release ? ["-O"] : ["-Onone", "-Xfrontend", "-g"]
        if let ltoMode = request.lto?.lowercased() {
            if ltoMode == "thin" {
                args.append("-lto=llvm-thin")
            } else if ltoMode == "full" {
                args.append("-lto=llvm-full")
            }
        }
        if let bridgingHeader = request.bridgingHeader {
            args += ["-import-objc-header", bridgingHeader.nativeFileSystemPath]
        }
        if let prefixHeader = request.prefixHeader {
            args += ["-Xcc", "-include", "-Xcc", prefixHeader.nativeFileSystemPath]
        }
        args += request.swiftDefines.flatMap { ["-D", $0] }
        let subFrameworks = URL(fileURLWithPath: sdkRoot).appendingPathComponent("System/Library/SubFrameworks")
        if subFrameworks.dirExists {
            args += ["-Xcc", "-iframework", "-Xcc", subFrameworks.nativeFileSystemPath]
        }
        var seenHeaderDirs: Set<String> = []
        for headerDir in request.headerSearchPaths {
            let hdrPath = headerDir.nativeFileSystemPath
            if seenHeaderDirs.insert(hdrPath).inserted {
                args += ["-Xcc", "-I", "-Xcc", hdrPath]
            }
        }
        var seenSwiftModuleDirs: Set<String> = []
        var seenModuleMaps: Set<String> = []
        for fw in request.frameworks {
            if let swiftExport = fw.swiftExport {
                for modDir in swiftExport.moduleSearchPaths {
                    let p = modDir.standardizedFileURL.nativeFileSystemPath
                    if seenSwiftModuleDirs.insert(p).inserted {
                        args += ["-I", p]
                    }
                }
                for hdrDir in swiftExport.headerSearchPaths {
                    let p = hdrDir.standardizedFileURL.nativeFileSystemPath
                    if seenHeaderDirs.insert(p).inserted {
                        args += ["-Xcc", "-I", "-Xcc", p]
                    }
                }
                for mapFile in swiftExport.moduleMapPaths {
                    let p = mapFile.standardizedFileURL.nativeFileSystemPath
                    if seenModuleMaps.insert(p).inserted {
                        args += ["-Xcc", "-fmodule-map-file=\(p)"]
                    }
                }
            }
            for hdrDir in fw.headerSearchPaths {
                let p = hdrDir.standardizedFileURL.nativeFileSystemPath
                if seenHeaderDirs.insert(p).inserted {
                    args += ["-Xcc", "-I", "-Xcc", p]
                }
            }
            for mapFile in fw.moduleMapPaths {
                let p = mapFile.standardizedFileURL.nativeFileSystemPath
                if seenModuleMaps.insert(p).inserted {
                    args += ["-Xcc", "-fmodule-map-file=\(p)"]
                }
            }
        }
        return args
    }

    private static func frameworkAndLinkerFlags(for request: Request, sdkRoot: String) -> [String] {
        var args: [String] = []
        var frameworkSearchDirs: Set<String> = []
        var seenArchives: Set<String> = []
        var seenForceLoads: Set<String> = []
        var needsObjC = false
        for fw in request.frameworks {
            if fw.requiresObjCLinkFlag {
                needsObjC = true
            }
            if let swiftExport = fw.swiftExport {
                for archive in swiftExport.staticLibraries {
                    let absPath = archive.standardizedFileURL.nativeFileSystemPath
                    if seenArchives.insert(absPath).inserted {
                        args += ["-Xlinker", absPath]
                    }
                }
                continue
            }
            if let staticLib = fw.staticLibraryURL {
                let absPath = staticLib.standardizedFileURL.nativeFileSystemPath
                if let forceLoad = fw.forceLoadArchiveURL {
                    let forcePath = forceLoad.standardizedFileURL.nativeFileSystemPath
                    if seenForceLoads.insert(forcePath).inserted {
                        args += ["-Xlinker", "-force_load", "-Xlinker", forcePath]
                    }
                } else if seenArchives.insert(absPath).inserted {
                    args += ["-Xlinker", absPath]
                }
                continue
            }
            let parent = fw.frameworkURL.standardizedFileURL.deletingLastPathComponent().nativeFileSystemPath
            if frameworkSearchDirs.insert(parent).inserted {
                args += ["-F", parent, "-Xcc", "-F", "-Xcc", parent]
            }
            args += ["-framework", fw.name]
            if let forceLoad = fw.forceLoadArchiveURL {
                let forcePath = forceLoad.standardizedFileURL.nativeFileSystemPath
                if seenForceLoads.insert(forcePath).inserted {
                    args += ["-Xlinker", "-force_load", "-Xlinker", forcePath]
                }
            }
        }
        // Always use the Darwin-patched toolset ld64.lld (from darwin-tools-linux-llvm, which tracks
        // Swift 6.5 LLVM for LTO bitcode compatibility and supports iOS/iOS Simulator Mach-O linking;
        // never Swift.org's bundled stub ld64.lld, which rejects iOS Simulator targets).
        if let toolsetBin = request.destination.toolsetBinPath,
           let lld = resolveToolsetLld(toolsetBin) {
            // Clang needs the linker flavor as well as the path to the SDK trampoline.
            // Darwin SDK metadata lookup in clang uses -isysroot, while swiftc forwards -sdk as --sysroot.
            args += ["-Xclang-linker", "-isysroot", "-Xclang-linker", sdkRoot]
            if let clangResourceDir = request.destination.clangResourceDirPath,
               !hasCustomClangLinkerResourceDir(in: request.extraSwiftFlags) {
                // Darwin compiler-rt archives (libclang_rt.iossim.a / libclang_rt.ios.a, e.g.
                // __isPlatformVersionAtLeast) live under the Apple SDK Clang resource directory.
                args += ["-Xclang-linker", "-resource-dir", "-Xclang-linker", clangResourceDir]
            }
            let selectors = ["-use-ld", "-ld-path", "--ld-path", "-fuse-ld"]
            let hasCustomLinker = request.extraSwiftFlags.contains { flag in
                selectors.contains { flag == $0 || flag.hasPrefix($0 + "=") }
            }
            if !hasCustomLinker {
                args += ["-use-ld=lld", "-ld-path=\(lld.nativeFileSystemPath)"]
            }
        }
        let sdkSwiftLib = URL(fileURLWithPath: sdkRoot).appendingPathComponent("usr/lib/swift")
        if sdkSwiftLib.dirExists {
            args += ["-L", sdkSwiftLib.nativeFileSystemPath]
        }
        if let platformSwiftLib = request.destination.swiftPlatformLibPath {
            args += ["-L", platformSwiftLib]
        }
        // Pass <sdkRoot>/System/Library/SubFrameworks to the linker (ld64.lld) as well as the C/ObjC
        // frontend so Xcode 26.5+ SDK subframeworks such as UIUtilities.framework resolve at link time (#56).
        let subFrameworks = URL(fileURLWithPath: sdkRoot).appendingPathComponent("System/Library/SubFrameworks")
        if subFrameworks.dirExists && frameworkSearchDirs.insert(subFrameworks.nativeFileSystemPath).inserted {
            args += ["-F", subFrameworks.nativeFileSystemPath]
        }
        let allSearchDirs = frameworkSearchDirs
            .union(extractDriverLinkerFrameworkSearchDirs(from: request.extraSwiftFlags))
            .union(extractRawLinkerFrameworkSearchDirs(from: request.extraLinkerFlags))
        var seenLinkedFrameworks: Set<String> = []
        for fwName in request.linkedFrameworks {
            if seenLinkedFrameworks.insert(fwName).inserted {
                args += ["-framework", fwName]
            }
        }
        // Only promote LC_LINKER_OPTION autolink frameworks to explicit CLI -framework flags when
        // a linkable .tbd/binary exists in the linker's search paths (#55); header-only or internal
        // frameworks stay as LC_LINKER_OPTION so ld64.lld handles them non-fatally (matching ld64).
        let candidateFrameworkDirs = resolvableFrameworkSearchDirs(sdkRoot: sdkRoot, searchDirs: allSearchDirs)
        var resolvableCache: [String: Bool] = [:]
        for fwName in request.frameworks.flatMap(\.autolinkFrameworks) {
            if seenLinkedFrameworks.contains(fwName) {
                continue
            }
            let resolvable: Bool
            if let cached = resolvableCache[fwName] {
                resolvable = cached
            } else {
                let found = isResolvableLinkFramework(fwName, candidateDirs: candidateFrameworkDirs)
                resolvableCache[fwName] = found
                resolvable = found
            }
            guard resolvable else {
                continue
            }
            if seenLinkedFrameworks.insert(fwName).inserted {
                args += ["-framework", fwName]
            }
        }
        var seenLinkedLibraries: Set<String> = []
        for libName in request.linkedLibraries + request.frameworks.flatMap(\.autolinkLibraries) {
            if seenLinkedLibraries.insert(libName).inserted {
                args.append("-l\(libName)")
            }
        }
        if needsObjC && !request.extraLinkerFlags.contains("-ObjC") {
            args += ["-Xlinker", "-ObjC"]
        }
        if let symDir = request.symbolObjectsDirectory {
            let ltoDir = symDir.appendingPathComponent("lto-objects", isDirectory: true).standardizedFileURL
            args += ["-Xlinker", "-object_path_lto", "-Xlinker", ltoDir.nativeFileSystemPath]
        }
        if let entURL = request.entitlementsSectionURL,
           !hasExplicitEntitlementsSection(extraSwiftFlags: request.extraSwiftFlags, extraLinkerFlags: request.extraLinkerFlags) {
            let entPath = entURL.standardizedFileURL.nativeFileSystemPath
            args += [
                "-Xlinker", "-sectcreate",
                "-Xlinker", "__TEXT",
                "-Xlinker", "__entitlements",
                "-Xlinker", entPath,
            ]
        }
        args += ["-Xlinker", "-rpath", "-Xlinker", "@executable_path/Frameworks"]
        args += request.destination.availableSwiftCompatibilityArchives().flatMap { ["-Xlinker", $0.standardizedFileURL.nativeFileSystemPath] }
        return args
    }

    private static func resolveToolsetLld(_ toolsetBin: String) -> URL? {
        let dir = URL(fileURLWithPath: toolsetBin)
        #if os(Windows)
        let names = ["ld64.lld.exe", "ld64.lld"]
        #else
        let names = ["ld64.lld"]
        #endif
        for name in names {
            let candidate = dir.appendingPathComponent(name)
            if FileManager.default.fileExists(atPath: candidate.nativeFileSystemPath) {
                return candidate
            }
        }
        return nil
    }

    private static func crossCompileEnvironment() -> Environment {
        #if os(Windows)
        return HostToolEnvironment.child().updating(["SDKROOT": nil])
        #else
        return HostToolEnvironment.child()
        #endif
    }

    private static func hasCustomClangLinkerResourceDir(in flags: [String]) -> Bool {
        zip(flags, flags.dropFirst()).contains { first, second in
            first == "-Xclang-linker" && (second == "-resource-dir" || second.hasPrefix("-resource-dir="))
        }
    }

    private static func hasExplicitEntitlementsSection(
        extraSwiftFlags: [String],
        extraLinkerFlags: [String]
    ) -> Bool {
        (extraSwiftFlags + extraLinkerFlags).contains { flag in
            flag == "__entitlements" || flag.contains(",__entitlements,") || flag.hasSuffix(",__entitlements")
        }
    }

    private static func extractRawLinkerFrameworkSearchDirs(from flags: [String]) -> Set<String> {
        var dirs: Set<String> = []
        var i = 0
        while i < flags.count {
            let f = flags[i]
            if f == "-F", i + 1 < flags.count {
                dirs.insert(flags[i + 1])
                i += 2
                continue
            }
            if f.hasPrefix("-F"), f.count > 2 {
                dirs.insert(String(f.dropFirst(2)))
            }
            i += 1
        }
        return dirs
    }

    private static func extractDriverLinkerFrameworkSearchDirs(from flags: [String]) -> Set<String> {
        var dirs: Set<String> = []
        var i = 0
        while i < flags.count {
            let f = flags[i]
            if f == "-Xlinker" || f == "-Xclang-linker" {
                guard i + 1 < flags.count else { break }
                let next = flags[i + 1]
                if next == "-F", i + 3 < flags.count, flags[i + 2] == f {
                    dirs.insert(flags[i + 3])
                    i += 4
                    continue
                }
                if next.hasPrefix("-F"), next.count > 2 {
                    dirs.insert(String(next.dropFirst(2)))
                } else if f == "-Xclang-linker" {
                    if next.hasPrefix("-Wl,-F,"), next.count > 7 {
                        dirs.insert(String(next.dropFirst(7)))
                    } else if next.hasPrefix("-Wl,-F"), next.count > 6 {
                        dirs.insert(String(next.dropFirst(6)))
                    }
                }
                i += 2
                continue
            }
            if f == "-Xcc" || f == "-Xfrontend" || f == "-Xllvm" {
                i += 2
                continue
            }
            if (f == "-F" || f == "-Fsystem"), i + 1 < flags.count {
                dirs.insert(flags[i + 1])
                i += 2
                continue
            }
            if f.hasPrefix("-F"), f.count > 2 {
                dirs.insert(String(f.dropFirst(2)))
            }
            i += 1
        }
        return dirs
    }

    /// Precomputes the candidate framework directories for `isResolvableLinkFramework`; returns `nil`
    /// when `sdkRoot/System/Library/Frameworks` is absent (synthetic unit-test paths stay permissive).
    private static func resolvableFrameworkSearchDirs(
        sdkRoot: String,
        searchDirs: Set<String>
    ) -> [URL]? {
        let sdkURL = URL(fileURLWithPath: sdkRoot)
        let sdkFrameworks = sdkURL.appendingPathComponent("System/Library/Frameworks")
        guard sdkFrameworks.dirExists else {
            return nil
        }
        var candidateDirs: [URL] = [
            sdkFrameworks,
            sdkURL.appendingPathComponent("System/Library/SubFrameworks"),
            sdkURL.appendingPathComponent("Library/Frameworks"),
        ]
        for dir in searchDirs.sorted() {
            candidateDirs.append(URL(fileURLWithPath: dir))
        }
        return candidateDirs
    }

    /// Returns true if `<name>.framework` has a linkable `.tbd` or Mach-O binary in the linker's
    /// framework search paths (SDK `System/Library/Frameworks`, `System/Library/SubFrameworks`,
    /// `Library/Frameworks`, and explicit `-F` directories). When `candidateDirs` is `nil`
    /// (e.g. synthetic unit-test paths), returns `true` to stay permissive.
    private static func isResolvableLinkFramework(
        _ name: String,
        candidateDirs: [URL]?
    ) -> Bool {
        guard let candidateDirs else {
            return true
        }
        let fm = FileManager.default
        for dir in candidateDirs {
            let fwDir = dir.appendingPathComponent("\(name).framework")
            let candidates = [
                fwDir.appendingPathComponent("\(name).tbd"),
                fwDir.appendingPathComponent(name),
                fwDir.appendingPathComponent("\(name).dylib"),
                fwDir.appendingPathComponent("Versions/Current/\(name).tbd"),
                fwDir.appendingPathComponent("Versions/Current/\(name)"),
            ]
            for file in candidates {
                var isDir: ObjCBool = false
                if fm.fileExists(atPath: file.nativeFileSystemPath, isDirectory: &isDir), !isDir.boolValue {
                    return true
                }
            }
        }
        return false
    }

    public func compile(_ request: Request) async throws -> URL {
        guard !request.swiftSources.isEmpty || !request.objcSources.isEmpty else {
            throw StringError("Original host build requires at least one Swift or Objective-C source file.")
        }
        guard let sdkRoot = request.destination.sdkRootPath else {
            throw StringError("No Apple SDK root resolved for destination '\(request.destination.triple)'.")
        }

        let fm = FileManager.default
        try fm.createDirectory(
            at: request.outputExecutableURL.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )

        if let directory = request.symbolObjectsDirectory {
            return try await linkWithDebugObjects(request, sdkRoot: sdkRoot, directory: directory)
        }

        if !request.objcSources.isEmpty && !request.swiftSources.isEmpty {
            let objDir = try TemporaryDirectory(name: "xtool-mixed-host-objs")
            return try await compileAndLinkMixedHost(request, sdkRoot: sdkRoot, directory: objDir.url, emitDebugInfo: request.configuration != .release)
        }
        if !request.objcSources.isEmpty {
            let objDir = try TemporaryDirectory(name: "xtool-objc-objs")
            let objcObjects = try await compileObjCSources(
                request.objcSources,
                in: objDir.url,
                prefix: "host",
                request: request,
                sdkRoot: sdkRoot
            )
            return try await linkHost(request: request, sdkRoot: sdkRoot, objcObjects: objcObjects)
        }

        return try await linkHost(request: request, sdkRoot: sdkRoot, objcObjects: [])
    }

    public static func buildSwiftObjectCompileArguments(
        for request: Request,
        sdkRoot: String,
        objectURL: URL,
        emitObjCHeaderPath: URL? = nil,
        forceDebugInfo: Bool = false
    ) -> [String] {
        var compileArgs = baseCompilerFlags(for: request, sdkRoot: sdkRoot)
        var frameworkDirs: Set<String> = []
        for framework in request.frameworks where framework.swiftExport == nil && framework.staticLibraryURL == nil {
            let parent = framework.frameworkURL.standardizedFileURL.deletingLastPathComponent().nativeFileSystemPath
            if frameworkDirs.insert(parent).inserted {
                compileArgs += ["-F", parent, "-Xcc", "-F", "-Xcc", parent]
            }
        }
        compileArgs += request.extraSwiftFlags
        if forceDebugInfo && !hasDriverDebugInfoFlag(compileArgs) {
            compileArgs.append("-g")
        }
        compileArgs += ["-whole-module-optimization", "-emit-object"]
        if let headerPath = emitObjCHeaderPath {
            compileArgs += ["-emit-objc-header", "-emit-objc-header-path", headerPath.nativeFileSystemPath]
        }
        compileArgs += request.swiftSources.map(\.nativeFileSystemPath) + ["-o", objectURL.nativeFileSystemPath]
        return compileArgs
    }

    public static func buildSwiftLinkObjectsArguments(
        for request: Request,
        sdkRoot: String,
        objects: [URL]
    ) -> [String] {
        var linkArgs = ["-sdk", sdkRoot, "-target", request.destination.clangTriple]
        if let swiftResourcesPath = request.destination.swiftResourcesPath {
            linkArgs += ["-resource-dir", swiftResourcesPath]
        }
        if let ltoMode = request.lto?.lowercased() {
            if ltoMode == "thin" {
                linkArgs.append("-lto=llvm-thin")
            } else if ltoMode == "full" {
                linkArgs.append("-lto=llvm-full")
            }
        }
        linkArgs += frameworkAndLinkerFlags(for: request, sdkRoot: sdkRoot)
        // a driver -g here would plan a dsymutil step after the link (no dsymutil on Linux runners:
        // "unableToFind(tool: dsymutil)"); the objects already carry their debug info, and release dSYMs are made
        // by ReleaseSymbols from the linked executable
        linkArgs += removingDriverDebugInfoFlags(request.extraSwiftFlags)
        linkArgs += request.extraLinkerFlags.flatMap { ["-Xlinker", $0] }
        linkArgs += objects.map(\.nativeFileSystemPath) + ["-o", request.outputExecutableURL.nativeFileSystemPath]
        return linkArgs
    }

    /// swiftc options whose next argument is a value passed through (never a driver flag of its own).
    static let passThroughOptions: Set<String> = [
        "-Xfrontend", "-Xcc", "-Xlinker", "-Xclang-linker", "-Xllvm", "-Xswiftc",
    ]

    /// Driver flags that ask for debug info (and so, when linking, a dsymutil step).
    static func isDriverDebugInfoFlag(_ arg: String) -> Bool {
        arg == "-g" || arg == "-gline-tables-only" || arg == "-gdwarf-types"
    }

    /// Whether `args` already asks the driver for debug info, not counting values of -Xfrontend / -Xcc / ...
    static func hasDriverDebugInfoFlag(_ args: [String]) -> Bool {
        var index = 0
        while index < args.count {
            if passThroughOptions.contains(args[index]) {
                index += 2
                continue
            }
            if isDriverDebugInfoFlag(args[index]) { return true }
            index += 1
        }
        return false
    }

    /// `args` without driver debug-info flags; values of -Xfrontend / -Xcc / ... are kept as they are.
    static func removingDriverDebugInfoFlags(_ args: [String]) -> [String] {
        var out: [String] = []
        var index = 0
        while index < args.count {
            let arg = args[index]
            if passThroughOptions.contains(arg) {
                out.append(arg)
                if index + 1 < args.count { out.append(args[index + 1]) }
                index += 2
                continue
            }
            if !isDriverDebugInfoFlag(arg) { out.append(arg) }
            index += 1
        }
        return out
    }

    public static func buildClangLinkArguments(
        for request: Request,
        sdkRoot: String,
        objcObjects: [URL]
    ) -> [String] {
        var args: [String] = [
            "-target", request.destination.clangTriple,
            "-isysroot", sdkRoot,
            "-fobjc-arc",
        ]
        if let ltoMode = request.lto?.lowercased() {
            if ltoMode == "thin" {
                args.append("-flto=thin")
            } else if ltoMode == "full" {
                args.append("-flto=full")
            }
        }
        if let clangResourceDir = request.destination.clangResourceDirPath {
            args += ["-resource-dir", clangResourceDir]
        }
        if let toolsetBin = request.destination.toolsetBinPath,
           let lld = resolveToolsetLld(toolsetBin) {
            args += ["-fuse-ld=lld", "--ld-path=\(lld.nativeFileSystemPath)"]
        }
        var frameworkSearchDirs: Set<String> = []
        var seenArchives: Set<String> = []
        var seenForceLoads: Set<String> = []
        var needsObjC = false
        for fw in request.frameworks {
            if fw.requiresObjCLinkFlag {
                needsObjC = true
            }
            if let swiftExport = fw.swiftExport {
                for archive in swiftExport.staticLibraries {
                    let absPath = archive.standardizedFileURL.nativeFileSystemPath
                    if seenArchives.insert(absPath).inserted {
                        args.append(absPath)
                    }
                }
                continue
            }
            if let staticLib = fw.staticLibraryURL {
                let absPath = staticLib.standardizedFileURL.nativeFileSystemPath
                if let forceLoad = fw.forceLoadArchiveURL {
                    let forcePath = forceLoad.standardizedFileURL.nativeFileSystemPath
                    if seenForceLoads.insert(forcePath).inserted {
                        args += ["-Xlinker", "-force_load", "-Xlinker", forcePath]
                    }
                } else if seenArchives.insert(absPath).inserted {
                    args.append(absPath)
                }
                continue
            }
            let parent = fw.frameworkURL.standardizedFileURL.deletingLastPathComponent().nativeFileSystemPath
            if frameworkSearchDirs.insert(parent).inserted {
                args += ["-F", parent]
            }
            args += ["-framework", fw.name]
            if let forceLoad = fw.forceLoadArchiveURL {
                let forcePath = forceLoad.standardizedFileURL.nativeFileSystemPath
                if seenForceLoads.insert(forcePath).inserted {
                    args += ["-Xlinker", "-force_load", "-Xlinker", forcePath]
                }
            }
        }
        let subFrameworks = URL(fileURLWithPath: sdkRoot).appendingPathComponent("System/Library/SubFrameworks")
        if subFrameworks.dirExists && frameworkSearchDirs.insert(subFrameworks.nativeFileSystemPath).inserted {
            args += ["-F", subFrameworks.nativeFileSystemPath]
        }
        let allSearchDirs = frameworkSearchDirs.union(
            extractRawLinkerFrameworkSearchDirs(from: request.extraLinkerFlags)
        )
        var seenLinkedFrameworks: Set<String> = []
        for fwName in request.linkedFrameworks {
            if seenLinkedFrameworks.insert(fwName).inserted {
                args += ["-framework", fwName]
            }
        }
        let candidateFrameworkDirs = resolvableFrameworkSearchDirs(sdkRoot: sdkRoot, searchDirs: allSearchDirs)
        var resolvableCache: [String: Bool] = [:]
        for fwName in request.frameworks.flatMap(\.autolinkFrameworks) {
            if seenLinkedFrameworks.contains(fwName) {
                continue
            }
            let resolvable: Bool
            if let cached = resolvableCache[fwName] {
                resolvable = cached
            } else {
                let found = isResolvableLinkFramework(fwName, candidateDirs: candidateFrameworkDirs)
                resolvableCache[fwName] = found
                resolvable = found
            }
            guard resolvable else {
                continue
            }
            if seenLinkedFrameworks.insert(fwName).inserted {
                args += ["-framework", fwName]
            }
        }
        var seenLinkedLibraries: Set<String> = []
        for libName in request.linkedLibraries + request.frameworks.flatMap(\.autolinkLibraries) {
            if seenLinkedLibraries.insert(libName).inserted {
                args.append("-l\(libName)")
            }
        }
        if needsObjC && !request.extraLinkerFlags.contains("-ObjC") {
            args.append("-ObjC")
        }
        if let symDir = request.symbolObjectsDirectory {
            let ltoDir = symDir.appendingPathComponent("lto-objects", isDirectory: true).standardizedFileURL
            args += ["-Xlinker", "-object_path_lto", "-Xlinker", ltoDir.nativeFileSystemPath]
        }
        if let entURL = request.entitlementsSectionURL,
           !hasExplicitEntitlementsSection(extraSwiftFlags: request.extraSwiftFlags, extraLinkerFlags: request.extraLinkerFlags) {
            args += [
                "-Xlinker", "-sectcreate",
                "-Xlinker", "__TEXT",
                "-Xlinker", "__entitlements",
                "-Xlinker", entURL.standardizedFileURL.nativeFileSystemPath,
            ]
        }
        args += ["-Xlinker", "-rpath", "-Xlinker", "@executable_path/Frameworks"]
        args += request.extraLinkerFlags.flatMap { ["-Xlinker", $0] }
        args += objcObjects.map { $0.standardizedFileURL.nativeFileSystemPath }
        args += ["-o", request.outputExecutableURL.standardizedFileURL.nativeFileSystemPath]
        return args
    }

    private func compileAndLinkMixedHost(
        _ request: Request,
        sdkRoot: String,
        directory: URL,
        emitDebugInfo: Bool
    ) async throws -> URL {
        let swiftc = try await BuildSettings.swiftcURL()
        let swiftObject = directory.appendingPathComponent("host-swift.o")
        let generatedHeader: URL? = request.objcSources.isEmpty
            ? nil
            : directory.appendingPathComponent("\(request.moduleName)-Swift.h")
        let compileArgs = Self.buildSwiftObjectCompileArguments(
            for: request,
            sdkRoot: sdkRoot,
            objectURL: swiftObject,
            emitObjCHeaderPath: generatedHeader,
            forceDebugInfo: emitDebugInfo
        )
        try await Subprocess.run(
            .path(swiftc),
            arguments: .init(compileArgs),
            environment: Self.crossCompileEnvironment(),
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()

        var objects = [swiftObject]
        let compiledObjC = try await compileObjCSources(
            request.objcSources,
            in: directory,
            prefix: "host-objc",
            request: request,
            sdkRoot: sdkRoot,
            generatedHeaderDir: generatedHeader?.deletingLastPathComponent()
        )
        objects.append(contentsOf: compiledObjC)
        let linkArgs = Self.buildSwiftLinkObjectsArguments(for: request, sdkRoot: sdkRoot, objects: objects)
        try await Subprocess.run(
            .path(swiftc),
            arguments: .init(linkArgs),
            environment: Self.crossCompileEnvironment(),
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()
        return request.outputExecutableURL
    }

    private func linkWithDebugObjects(_ request: Request, sdkRoot: String, directory: URL) async throws -> URL {
        let ltoDir = directory.appendingPathComponent("lto-objects", isDirectory: true)
        try FileManager.default.createDirectory(at: ltoDir, withIntermediateDirectories: true)
        if request.swiftSources.isEmpty {
            let objcObjects = try await compileObjCSources(
                request.objcSources,
                in: directory,
                prefix: "host-objc",
                request: request,
                sdkRoot: sdkRoot
            )
            return try await linkHost(request: request, sdkRoot: sdkRoot, objcObjects: objcObjects)
        }
        return try await compileAndLinkMixedHost(request, sdkRoot: sdkRoot, directory: directory, emitDebugInfo: true)
    }

    private static func hasCustomResourceDir(in flags: [String]) -> Bool {
        flags.contains { $0 == "-resource-dir" || $0.hasPrefix("-resource-dir=") }
    }

    public static func buildObjCCompileArguments(
        for source: URL,
        to objectURL: URL,
        request: Request,
        sdkRoot: String,
        generatedHeaderDir: URL? = nil
    ) -> [String] {
        var args: [String] = [
            "-target", request.destination.clangTriple,
            "-isysroot", sdkRoot,
            "-fobjc-arc",
            "-fmodules",
        ]
        if let moduleCacheDir = request.moduleCacheDirectory {
            args.append("-fmodules-cache-path=\(moduleCacheDir.nativeFileSystemPath)")
        }
        if let clangResourceDir = request.destination.clangResourceDirPath,
           !hasCustomResourceDir(in: request.extraObjCFlags) {
            args += ["-resource-dir", clangResourceDir]
        }
        let subFrameworks = URL(fileURLWithPath: sdkRoot)
            .appendingPathComponent("System/Library/SubFrameworks")
        if subFrameworks.dirExists {
            args += ["-iframework", subFrameworks.nativeFileSystemPath]
        }
        var seenHeaderDirs: Set<String> = []
        if let generatedHeaderDir, seenHeaderDirs.insert(generatedHeaderDir.nativeFileSystemPath).inserted {
            args += ["-I", generatedHeaderDir.nativeFileSystemPath]
        }
        for headerDir in request.headerSearchPaths {
            if seenHeaderDirs.insert(headerDir.nativeFileSystemPath).inserted {
                args += ["-I", headerDir.nativeFileSystemPath]
            }
        }
        var frameworkSearchDirs: Set<String> = []
        var seenModuleMaps: Set<String> = []
        for fw in request.frameworks {
            if let swiftExport = fw.swiftExport {
                for hdrDir in swiftExport.headerSearchPaths where seenHeaderDirs.insert(hdrDir.standardizedFileURL.nativeFileSystemPath).inserted {
                    args += ["-I", hdrDir.standardizedFileURL.nativeFileSystemPath]
                }
                for mapFile in swiftExport.moduleMapPaths {
                    let mp = mapFile.standardizedFileURL.nativeFileSystemPath
                    if seenModuleMaps.insert(mp).inserted {
                        args.append("-fmodule-map-file=\(mp)")
                    }
                }
                continue
            }
            for hdrDir in fw.headerSearchPaths where seenHeaderDirs.insert(hdrDir.standardizedFileURL.nativeFileSystemPath).inserted {
                args += ["-I", hdrDir.standardizedFileURL.nativeFileSystemPath]
            }
            for mapFile in fw.moduleMapPaths {
                let mp = mapFile.standardizedFileURL.nativeFileSystemPath
                if seenModuleMaps.insert(mp).inserted {
                    args.append("-fmodule-map-file=\(mp)")
                }
            }
            if fw.staticLibraryURL != nil {
                continue
            }
            let parent = fw.frameworkURL.standardizedFileURL.deletingLastPathComponent().nativeFileSystemPath
            if frameworkSearchDirs.insert(parent).inserted {
                args += ["-F", parent]
            }
        }
        if let prefixHeader = request.prefixHeader {
            args += ["-include", prefixHeader.nativeFileSystemPath]
        }
        if request.configuration == .release {
            args.append("-Os")
        } else {
            args.append("-g")
        }
        if let ltoMode = request.lto?.lowercased() {
            if ltoMode == "thin" {
                args.append("-flto=thin")
            } else if ltoMode == "full" {
                args.append("-flto=full")
            }
        }
        args += request.extraObjCFlags
        if request.symbolObjectsDirectory != nil && request.configuration == .release { args.append("-g") }
        args += ["-c", source.standardizedFileURL.nativeFileSystemPath, "-o", objectURL.standardizedFileURL.nativeFileSystemPath]
        return args
    }

    /// Compiles multiple Objective-C sources concurrently (bounded by CPU count, max 8) while
    /// preserving deterministic object ordering by source index.
    private func compileObjCSources(
        _ sources: [URL],
        in directory: URL,
        prefix: String,
        request: Request,
        sdkRoot: String,
        generatedHeaderDir: URL? = nil
    ) async throws -> [URL] {
        guard !sources.isEmpty else { return [] }
        let clangPath = try await BuildSettings.clangURL()
        if sources.count == 1 {
            let objURL = directory.appendingPathComponent("\(prefix)-0.o")
            try await compileObjCSource(
                sources[0],
                to: objURL,
                clangPath: clangPath,
                request: request,
                sdkRoot: sdkRoot,
                generatedHeaderDir: generatedHeaderDir
            )
            return [objURL]
        }
        let maxJobs = max(1, min(ProcessInfo.processInfo.activeProcessorCount, 8))
        var ordered = Array<URL?>(repeating: nil, count: sources.count)
        try await withThrowingTaskGroup(of: (Int, URL).self) { group in
            var nextIdx = 0
            for _ in 0..<min(maxJobs, sources.count) {
                let idx = nextIdx
                let src = sources[idx]
                let objURL = directory.appendingPathComponent("\(prefix)-\(idx).o")
                nextIdx += 1
                group.addTask {
                    try await self.compileObjCSource(
                        src,
                        to: objURL,
                        clangPath: clangPath,
                        request: request,
                        sdkRoot: sdkRoot,
                        generatedHeaderDir: generatedHeaderDir
                    )
                    return (idx, objURL)
                }
            }
            for try await (idx, objURL) in group {
                ordered[idx] = objURL
                if nextIdx < sources.count {
                    let cur = nextIdx
                    let src = sources[cur]
                    let nextObjURL = directory.appendingPathComponent("\(prefix)-\(cur).o")
                    nextIdx += 1
                    group.addTask {
                        try await self.compileObjCSource(
                            src,
                            to: nextObjURL,
                            clangPath: clangPath,
                            request: request,
                            sdkRoot: sdkRoot,
                            generatedHeaderDir: generatedHeaderDir
                        )
                        return (cur, nextObjURL)
                    }
                }
            }
        }
        return ordered.compactMap { $0 }
    }

    private func compileObjCSource(
        _ source: URL,
        to objectURL: URL,
        clangPath: FilePath,
        request: Request,
        sdkRoot: String,
        generatedHeaderDir: URL? = nil
    ) async throws {
        let args = Self.buildObjCCompileArguments(
            for: source,
            to: objectURL,
            request: request,
            sdkRoot: sdkRoot,
            generatedHeaderDir: generatedHeaderDir
        )

        try await Subprocess.run(
            .path(clangPath),
            arguments: .init(args),
            environment: Self.crossCompileEnvironment(),
            output: .currentStandardOutput,
            error: .currentStandardError
        )
        .checkSuccess()
    }

    private func linkHost(
        request: Request,
        sdkRoot: String,
        objcObjects: [URL]
    ) async throws -> URL {
        if request.swiftSources.isEmpty {
            let clangPath = try await BuildSettings.clangURL()
            let args = Self.buildClangLinkArguments(for: request, sdkRoot: sdkRoot, objcObjects: objcObjects)
            try await Subprocess.run(
                .path(clangPath),
                arguments: .init(args),
                environment: Self.crossCompileEnvironment(),
                output: .currentStandardOutput,
                error: .currentStandardError
            )
            .checkSuccess()
            return request.outputExecutableURL
        }
        let swiftcPath = try await BuildSettings.swiftcURL()
        let args = Self.buildSwiftcArguments(for: request, sdkRoot: sdkRoot, objcObjects: objcObjects)
        try await Subprocess.run(
            .path(swiftcPath),
            arguments: .init(args),
            environment: Self.crossCompileEnvironment(),
            output: .currentStandardOutput,
            error: .currentStandardError
        )
        .checkSuccess()
        return request.outputExecutableURL
    }
}
