import Foundation
import KMPBuildSupport
import PackLib
import XCLIUtils
import XKit
import XUtils

/// Executes Option A (`xtool.yml` version 2) builds: produces KMP/Gradle or prebuilt
/// frameworks, compiles the application's original Swift/Obj-C host, assembles the
/// `.app` bundle with validated unique nested bundle IDs and Compose/native resources,
/// writes a sanitized receipt, and applies simulator ad-hoc entitlements/signing.
struct OriginalHostBuildOperation: Sendable {
    let schema: PackSchema
    let triple: String
    let configuration: BuildConfiguration
    let receiptPath: String?
    let frameworkOnly: Bool
    let explicitModules: Bool?
    let casDirectory: String?
    let hotReload: Bool?

    init(
        schema: PackSchema,
        triple: String,
        configuration: BuildConfiguration,
        receiptPath: String?,
        frameworkOnly: Bool,
        explicitModules: Bool? = nil,
        casDirectory: String? = nil,
        hotReload: Bool? = nil
    ) {
        self.schema = schema
        self.triple = triple
        self.configuration = configuration
        self.receiptPath = receiptPath
        self.frameworkOnly = frameworkOnly
        self.explicitModules = explicitModules
        self.casDirectory = casDirectory
        self.hotReload = hotReload
    }

    func run() async throws -> URL {
        guard let product = schema.product, let host = schema.host else {
            throw Console.Error("xtool.yml (v2) requires 'product' and 'host'.")
        }

        let workingDir = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
        let deploymentTarget = host.deploymentTarget ?? "16.0"

        #if !os(macOS)
        let darwinSDK = try DarwinSDK.current()
            .orThrow(Console.Error("No Darwin SDK configured. Please run `xtool sdk install`."))
        #else
        let darwinSDK = try DarwinSDK.current()
        #endif

        let destination = try AppleBuildDestination.resolve(
            triple: triple,
            minimumOS: deploymentTarget,
            darwinSDK: darwinSDK
        )
        let appBundleID = schema.idSpecifier.formBundleID(product: product)

        let buildTmp = try TemporaryDirectory(name: "xtool-v2-host")
        let xcframeworkStage = buildTmp.url.appendingPathComponent("xcframeworks", isDirectory: true)
        try FileManager.default.createDirectory(at: xcframeworkStage, withIntermediateDirectories: true)

        let fwConfigs = schema.frameworks ?? []

        // Discover additional .xcframework packages from xcframeworkDir/xcframeworkDirs/xcframeworks
        // and SwiftPM Package.swift .binaryTarget(...) entries natively on Linux (darwinkit#42).
        var discoveredXCFrameworks: [(name: String?, url: URL)] = []
        let explicitNames = Set(fwConfigs.map { $0.name.lowercased() })

        let dirDiscovered = try XCFrameworkResolver.discoverXCFrameworks(
            xcframeworkDir: schema.xcframeworkDir,
            xcframeworkDirs: schema.xcframeworkDirs,
            xcframeworks: schema.xcframeworks,
            workingDirectory: workingDir
        )
        for url in dirDiscovered {
            let inferred = url.deletingPathExtension().lastPathComponent
            if !explicitNames.contains(inferred.lowercased()) {
                discoveredXCFrameworks.append((nil, url))
            }
        }

        if schema.resolveBinaryTargets != false {
            let pkgSwiftURL: URL
            let isExplicitPkg: Bool
            if let explicitPkg = schema.packageSwiftPath, !explicitPkg.isEmpty {
                pkgSwiftURL = resolveURL(explicitPkg, relativeTo: workingDir)
                isExplicitPkg = true
            } else {
                pkgSwiftURL = workingDir.appendingPathComponent("Package.swift")
                isExplicitPkg = false
            }
            if isExplicitPkg && !FileManager.default.fileExists(atPath: pkgSwiftURL.nativeFileSystemPath) {
                throw Console.Error("xtool.yml (v2): configured packageSwiftPath not found at '\(pkgSwiftURL.nativeFileSystemPath)'.")
            }
            if FileManager.default.fileExists(atPath: pkgSwiftURL.nativeFileSystemPath) {
                let binaryTargets = try BinaryTargetResolver.parseBinaryTargets(fromPackageSwift: pkgSwiftURL)
                if !binaryTargets.isEmpty {
                    d.out.print("Resolving \(binaryTargets.count) SwiftPM binaryTarget(s) from \(pkgSwiftURL.lastPathComponent)...")
                    let resolvedTargets = try await BinaryTargetResolver.resolveXCFrameworks(
                        targets: binaryTargets,
                        packageDirectory: pkgSwiftURL.deletingLastPathComponent()
                    )
                    var seenXCFW = Set(discoveredXCFrameworks.map { $0.url.standardizedFileURL.nativeFileSystemPath })
                    for item in resolvedTargets {
                        if !explicitNames.contains(item.name.lowercased())
                            && seenXCFW.insert(item.xcframeworkURL.standardizedFileURL.nativeFileSystemPath).inserted {
                            discoveredXCFrameworks.append((item.name, item.xcframeworkURL))
                        }
                    }
                }
            }
        }

        var idRequests = fwConfigs.map { BundleIdentityAllocator.FrameworkRequest(name: $0.name, explicitBundleID: $0.bundleID) }
        for item in discoveredXCFrameworks {
            let fwName = item.name ?? item.url.deletingPathExtension().lastPathComponent
            if !idRequests.contains(where: { $0.name.caseInsensitiveCompare(fwName) == .orderedSame }) {
                idRequests.append(.init(name: fwName, explicitBundleID: nil))
            }
        }
        let allocator = try BundleIdentityAllocator(appBundleID: appBundleID)
        let allocatedIDs = try allocator.allocateFrameworkIDs(idRequests)

        let producer = GradleFrameworkProducer()
        var stagedFrameworks: [StagedFramework] = []
        for fwConfig in fwConfigs {
            d.out.print("Producing framework '\(fwConfig.name)' for \(destination.konanTarget)...")
            let fwBundleID = allocatedIDs[fwConfig.name] ?? "\(appBundleID).\(fwConfig.name)"
            let staged = try await producer.produce(
                config: fwConfig,
                bundleID: fwBundleID,
                destination: destination,
                configuration: configuration,
                workingDirectory: workingDir,
                stagingDirectory: xcframeworkStage
            )
            stagedFrameworks.append(staged)
        }
        if !discoveredXCFrameworks.isEmpty {
            let resolvedDiscovered: [(Int, StagedFramework)] = try await withThrowingTaskGroup(of: (Int, StagedFramework).self) { group in
                for (index, item) in discoveredXCFrameworks.enumerated() {
                    let fwName = item.name ?? item.url.deletingPathExtension().lastPathComponent
                    let fwBundleID = allocatedIDs[fwName] ?? "\(appBundleID).\(fwName)"
                    d.out.print("Resolving XCFramework '\(fwName)' for \(destination.clangTriple)...")
                    group.addTask {
                        let staged = try await XCFrameworkResolver.resolve(
                            xcframeworkURL: item.url,
                            preferredName: item.name,
                            bundleID: fwBundleID,
                            destination: destination,
                            stagingDirectory: xcframeworkStage
                        )
                        return (index, staged)
                    }
                }
                var collected: [(Int, StagedFramework)] = []
                collected.reserveCapacity(discoveredXCFrameworks.count)
                for try await entry in group {
                    collected.append(entry)
                }
                return collected
            }
            stagedFrameworks.append(contentsOf: resolvedDiscovered.sorted { $0.0 < $1.0 }.map(\.1))
        }

        if frameworkOnly {
            guard let first = stagedFrameworks.first else {
                throw Console.Error("--product-kind framework requires at least one entry under 'frameworks'.")
            }
            return first.frameworkURL
        }

        let (swiftSources, objcSources) = try resolveHostSources(host: host, workingDir: workingDir)
        let executableName = host.executableName ?? product
        let moduleName = host.moduleName ?? product

        let compiledExecutable = buildTmp.url.appendingPathComponent(executableName)

        d.out.print("Compiling original host '\(moduleName)' for \(destination.clangTriple)...")
        let compiler = OriginalHostCompiler()
        let bridgingHeader = host.bridgingHeader.map { resolveURL($0, relativeTo: workingDir) }
        let prefixHeader = host.prefixHeader.map { resolveURL($0, relativeTo: workingDir) }
        let headerSearchPaths = (host.headerSearchPaths ?? []).map { resolveURL($0, relativeTo: workingDir) }
        let emitSymbols = Self.shouldEmitDSYM(emitDSYM: host.emitDSYM, configuration: configuration)
        let symbolTool = emitSymbols ? ReleaseSymbols.tool(for: destination) : nil
        if emitSymbols && symbolTool == nil {
            d.out.print("Skipping dSYM generation because dsymutil was not found.")
        }
        let entitlementsPath = host.entitlementsPath ?? schema.entitlementsPath
        let entitlementsURL = entitlementsPath.map { resolveURL($0, relativeTo: workingDir) }
        let hasExplicitEntitlementsConfig = entitlementsURL != nil
            || !(host.entitlementsOverrides ?? [:]).isEmpty
            || (destination.isSimulator && !(host.simulatorEntitlementsOverrides ?? [:]).isEmpty)
        let explicitEntitlementsSectionInFlags = ((host.extraSwiftFlags ?? []) + (host.extraLinkerFlags ?? [])).contains {
            $0 == "__entitlements" || $0.contains(",__entitlements,") || $0.hasSuffix(",__entitlements")
        }
        let resolvedEntitlementsData = try BundleAssembler.resolveEntitlementsData(
            entitlementsURL: entitlementsURL,
            overrides: host.entitlementsOverrides,
            simulatorOverrides: host.simulatorEntitlementsOverrides,
            isSimulator: destination.isSimulator,
            bundleID: appBundleID
        )
        let entitlementsSectionURL: URL?
        if destination.isSimulator, !explicitEntitlementsSectionInFlags, let resolvedEntitlementsData {
            let entFile = buildTmp.url.appendingPathComponent("simulator.entitlements")
            try resolvedEntitlementsData.write(to: entFile, options: .atomic)
            entitlementsSectionURL = entFile
        } else {
            entitlementsSectionURL = nil
        }

        let accelConfig = SwiftBuildAccelerationConfig.resolve(
            explicitModules: explicitModules,
            casDirectory: casDirectory,
            hotReload: hotReload
        )
        var accelerationFlags: [String] = []
        if accelConfig.explicitModules, let swiftcPath = try? await BuildSettings.swiftcURL() {
            let caps = await SwiftExplicitModulesCAS.probeToolchain(swiftcPath: swiftcPath.string)
            let toolchainRoot = URL(fileURLWithPath: swiftcPath.string)
                .resolvingSymlinksInPath()
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .nativeFileSystemPath
            #if !os(macOS)
            let macroPluginDir: String? = darwinSDK.bundle.nativeFileSystemPath
            #else
            let macroPluginDir: String? = darwinSDK?.bundle.nativeFileSystemPath
            #endif
            let prefixPaths = SwiftPrefixMapPaths(
                sdkRoot: destination.sdkRootPath,
                toolchainRoot: toolchainRoot,
                bridgingHeaderDir: bridgingHeader?.deletingLastPathComponent().nativeFileSystemPath,
                macroPluginDir: macroPluginDir,
                projectRoot: workingDir.nativeFileSystemPath
            )
            accelerationFlags = SwiftExplicitModulesCAS.buildSwiftcAccelerationFlags(
                config: accelConfig,
                capabilities: caps,
                paths: prefixPaths,
                projectRoot: workingDir,
                wrapForSwiftPM: false
            )
        }
        let persistentModuleCache = XToolCache.directory
            .appendingPathComponent("module-cache/\(destination.clangTriple)", isDirectory: true)
        try? FileManager.default.createDirectory(at: persistentModuleCache, withIntermediateDirectories: true)

        var request = OriginalHostCompiler.Request(
            moduleName: moduleName,
            executableName: executableName,
            destination: destination,
            configuration: configuration,
            swiftSources: swiftSources,
            objcSources: objcSources,
            bridgingHeader: bridgingHeader,
            prefixHeader: prefixHeader,
            frameworks: stagedFrameworks,
            swiftLanguageMode: host.swiftLanguageMode ?? "5",
            swiftDefines: host.effectiveSwiftDefines(for: configuration),
            linkedFrameworks: host.linkedFrameworks ?? [],
            linkedLibraries: host.linkedLibraries ?? [],
            headerSearchPaths: headerSearchPaths,
            extraObjCFlags: host.extraObjCFlags ?? [],
            extraSwiftFlags: host.extraSwiftFlags ?? [],
            extraLinkerFlags: host.extraLinkerFlags ?? [],
            lto: host.lto,
            entitlementsSectionURL: entitlementsSectionURL,
            outputExecutableURL: compiledExecutable,
            moduleCacheDirectory: persistentModuleCache,
            accelerationFlags: accelerationFlags,
            hotReload: accelConfig.hotReload
        )
        let objectDir = buildTmp.url.appendingPathComponent(UUID().uuidString)
        if symbolTool != nil {
            try FileManager.default.createDirectory(at: objectDir, withIntermediateDirectories: false)
            request.symbolObjectsDirectory = objectDir
        }
        let resourceTmp = buildTmp.url.appendingPathComponent("resources-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: resourceTmp, withIntermediateDirectories: false)
        let resourceCompiler = NativeResourceCompiler(destination: destination, module: moduleName)
        let compileRequest = request
        // Overlap native resource compilation (actool/ibtool/strings) with Swift/ObjC compilation.
        async let compiledResourcesTask = resourceCompiler.compile(host, workingDir: workingDir, temporaryDir: resourceTmp)
        async let compiledBinaryTask = compiler.compile(compileRequest)
        let (compiledResources, _) = try await (compiledResourcesTask, compiledBinaryTask)

        let signingEntitlementsData: Data?
        if destination.isSimulator,
           !hasExplicitEntitlementsConfig,
           explicitEntitlementsSectionInFlags,
           let embedded = BundleAssembler.extractMachOEntitlementsSection(from: compiledExecutable) {
            signingEntitlementsData = embedded
        } else {
            signingEntitlementsData = resolvedEntitlementsData
        }

        return try await assembleAndSign(
            product: product,
            executableName: executableName,
            moduleName: moduleName,
            appBundleID: appBundleID,
            destination: destination,
            compiledExecutable: compiledExecutable,
            symbolTool: symbolTool,
            host: host,
            hostSourcePaths: (swiftSources + objcSources).map(\.nativeFileSystemPath),
            stagedFrameworks: stagedFrameworks,
            resources: compiledResources,
            resolvedEntitlementsData: signingEntitlementsData,
            workingDir: workingDir,
            temporaryDir: buildTmp.url
        )
    }

    // swiftlint:disable:next function_parameter_count
    private func assembleAndSign(
        product: String,
        executableName: String,
        moduleName: String,
        appBundleID: String,
        destination: AppleBuildDestination,
        compiledExecutable: URL,
        symbolTool: URL?,
        host: PackSchema.OriginalHost,
        hostSourcePaths: [String],
        stagedFrameworks: [StagedFramework],
        resources: NativeResourceCompiler.Output,
        resolvedEntitlementsData: Data?,
        workingDir: URL,
        temporaryDir: URL
    ) async throws -> URL {
        let resourceCopies = try buildResourceCopies(
            stagedFrameworks: stagedFrameworks,
            schema: schema,
            workingDir: workingDir
        )
        let hostInfoPlist = (host.infoPath ?? schema.infoPath).map { resolveURL($0, relativeTo: workingDir) }
        let hostInfoBase: [String: PlistValue]?
        if let specPath = host.xcodegenSpecPath, let specTarget = host.xcodegenTarget {
            hostInfoBase = try XcodeGenInfoExtractor.extract(
                specURL: resolveURL(specPath, relativeTo: workingDir),
                target: specTarget
            )
        } else {
            hostInfoBase = nil
        }

        d.out.print("Assembling \(product).app...")
        let assembler = BundleAssembler()
        let (bundleURL, receipt) = try assembler.assemble(.init(
            product: product,
            executableName: executableName,
            bundleID: appBundleID,
            destination: destination,
            executableURL: compiledExecutable,
            hostInfoPlistURL: hostInfoPlist,
            hostInfoBase: hostInfoBase,
            infoDefaults: host.infoDefaults ?? [:],
            infoOverrides: host.infoOverrides ?? [:],
            hostSourcePaths: hostSourcePaths,
            frameworks: stagedFrameworks,
            resources: resourceCopies + resources.copies,
            assetInfoData: resources.partialInfoData,
            marketingVersion: host.marketingVersion ?? "1.0.0",
            buildVersion: host.buildVersion ?? "1",
            outputParentDir: workingDir.appendingPathComponent("xtool", isDirectory: true)
        ))

        try await applySimulatorAdHocSigningIfNeeded(
            bundleURL: bundleURL,
            destination: destination,
            entitlementsData: resolvedEntitlementsData
        )

        let macOSExecutable = bundleURL.appendingPathComponent("Contents/MacOS/\(executableName)")
        let executable = FileManager.default.fileExists(atPath: macOSExecutable.nativeFileSystemPath)
            ? macOSExecutable
            : bundleURL.appendingPathComponent(executableName)
        try await ReleaseSymbols.publish(for: executable, bundle: bundleURL, tool: symbolTool)
        if let receiptPath {
            var detailed = receipt
            try detailed.recordUUIDs(in: bundleURL, executable: executable)
            detailed.dSYMBundleName = symbolTool.map { _ in bundleURL.lastPathComponent + ".dSYM" }
            try writeReceipt(detailed, to: resolveURL(receiptPath, relativeTo: workingDir))
        }

        return bundleURL
    }

    private func resolveHostSources(
        host: PackSchema.OriginalHost,
        workingDir: URL
    ) throws -> (swift: [URL], objc: [URL]) {
        guard let explicit = host.sources, !explicit.isEmpty else {
            throw Console.Error(
                "xtool.yml (v2): explicit 'host.sources' are required for Linux compilation " +
                "(Xcode project phase discovery is not yet automatic for '\(host.project ?? "unknown")')."
            )
        }
        var swiftFiles: [URL] = []
        var objcFiles: [URL] = []
        for entry in explicit {
            let url = resolveURL(entry, relativeTo: workingDir)
            guard FileManager.default.fileExists(atPath: url.nativeFileSystemPath) else {
                throw Console.Error("Original host source file not found: '\(entry)'")
            }
            switch url.pathExtension.lowercased() {
            case "swift":
                swiftFiles.append(url)
            case "m", "mm", "c":
                objcFiles.append(url)
            default:
                throw Console.Error("Unsupported host source extension '\(url.pathExtension)' for '\(entry)'.")
            }
        }
        return (swiftFiles, objcFiles)
    }

    private func buildResourceCopies(
        stagedFrameworks: [StagedFramework],
        schema: PackSchema,
        workingDir: URL
    ) throws -> [BundleResourceCopy] {
        var copies: [BundleResourceCopy] = []
        if let dir = schema.host?.processedResourcesDirectory {
            for entry in try BundleAssembler.processedResourceEntries(dir, workingDir: workingDir) {
                copies.append(.init(source: entry, relativeDestination: entry.lastPathComponent))
            }
        }
        for fw in stagedFrameworks {
            if let composeRes = fw.composeResourcesURL {
                copies.append(.init(
                    source: composeRes,
                    relativeDestination: "compose-resources",
                    mergeDirectory: true
                ))
            }
        }
        for mapping in schema.resourceMappings ?? [] {
            copies.append(.init(
                source: resolveURL(mapping.source, relativeTo: workingDir),
                relativeDestination: mapping.destination,
                optional: mapping.optional ?? false
            ))
        }
        for rootRes in schema.resources ?? [] {
            let url = resolveURL(rootRes, relativeTo: workingDir)
            copies.append(.init(source: url, relativeDestination: url.lastPathComponent))
        }
        if let icon = schema.iconPath {
            let url = resolveURL(icon, relativeTo: workingDir)
            copies.append(.init(source: url, relativeDestination: url.lastPathComponent))
        }
        // Auto-stage nested .bundle & PrivacyInfo.xcprivacy bundles from static XCFramework slices,
        // yielding cleanly to any explicit resourceMappings / root resources for the same destination.
        var claimedDestinations = Set(copies.map { $0.relativeDestination.lowercased() })
        for fw in stagedFrameworks {
            for autoItem in fw.autoStagedResources {
                let key = autoItem.relativeDestination.lowercased()
                if claimedDestinations.insert(key).inserted {
                    copies.append(autoItem)
                }
            }
        }
        return copies
    }

    private func applySimulatorAdHocSigningIfNeeded(
        bundleURL: URL,
        destination: AppleBuildDestination,
        entitlementsData: Data?
    ) async throws {
        guard destination.isSimulator || entitlementsData != nil else { return }
        var mapping: [URL: Data] = [:]
        if let entitlementsData {
            mapping[bundleURL] = entitlementsData
        }
        d.out.print("Applying ad-hoc signature...")
        try await d.signer.sign(
            app: bundleURL,
            identity: .adhoc,
            entitlementMapping: mapping,
            deep: true,
            progress: { _ in }
        )
    }

    package static func shouldEmitDSYM(
        emitDSYM: Bool?,
        configuration: BuildConfiguration
    ) -> Bool {
        _ = configuration
        return emitDSYM == true
    }

    private func writeReceipt(_ receipt: BuildReceipt, to url: URL) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(receipt)
        try FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try data.write(to: url, options: .atomic)
    }

    private func resolveURL(_ raw: String, relativeTo base: URL) -> URL {
        if isAbsoluteHostPath(raw) {
            return URL(fileURLWithPath: raw).standardizedFileURL
        }
        return URL(fileURLWithPath: raw, relativeTo: base).standardizedFileURL
    }
}
