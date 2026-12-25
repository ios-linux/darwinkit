import Foundation
import XUtils
import Subprocess

public struct Packer: Sendable {
    public let buildSettings: BuildSettings
    public let plan: Plan

    public init(buildSettings: BuildSettings, plan: Plan) {
        self.plan = plan
        self.buildSettings = buildSettings
    }

    /// Writes `data` to `url` only when the destination does not exist or its bytes differ,
    /// preserving file mtime on unchanged rebuilds so SwiftPM/llbuild skips redundant work.
    package static func writeIfChanged(_ data: Data, to url: URL) throws {
        if let existing = try? Data(contentsOf: url), existing == data {
            return
        }
        try FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try data.write(to: url, options: .atomic)
    }

    /// Generates or incrementally updates the temporary SwiftPM builder package (`xtool/.xtool-tmp`),
    /// preserving unchanged `Package.swift`, `stub.c`, and `.entitlements` mtimes while pruning stale
    /// target directories and stale entitlements files from earlier builds.
    package static func stageBuilderPackage(
        in packageDir: URL,
        plan: Plan,
        triple: String,
        packagesSourceURL: URL = URL(fileURLWithPath: "Packages")
    ) throws {
        let fm = FileManager.default
        try fm.createDirectory(at: packageDir, withIntermediateDirectories: true)

        let dstPackages = packageDir.appendingPathComponent("Packages")
        if packagesSourceURL.dirExists {
            #if os(Windows)
            if fm.fileExists(atPath: dstPackages.nativeFileSystemPath) {
                try fm.removeItem(at: dstPackages)
            }
            do {
                try fm.createSymbolicLink(atPath: dstPackages.nativeFileSystemPath, withDestinationPath: "../../Packages")
            } catch {
                try fm.copyItem(at: packagesSourceURL, to: dstPackages)
            }
            #else
            let existingLink = try? fm.destinationOfSymbolicLink(atPath: dstPackages.path)
            if existingLink != "../../Packages" {
                if existingLink != nil || fm.fileExists(atPath: dstPackages.path) {
                    try fm.removeItem(at: dstPackages)
                }
                try fm.createSymbolicLink(atPath: dstPackages.path, withDestinationPath: "../../Packages")
            }
            #endif
        } else if (try? fm.destinationOfSymbolicLink(atPath: dstPackages.nativeFileSystemPath)) != nil
            || fm.fileExists(atPath: dstPackages.nativeFileSystemPath) {
            try? fm.removeItem(at: dstPackages)
        }

        let packageSwift = packageDir.appendingPathComponent("Package.swift")
        let isMacOS = Packer.isMacOS(triple: triple)
        let isSimulator = Packer.isSimulator(triple: triple)

        var entitlementsSectionPaths: [String: String] = [:]
        var activeEntitlementFiles: Set<String> = []
        if isSimulator {
            for product in plan.allProducts where !product.hasExplicitEntitlementsSection {
                let entURL = product.entitlementsPath.map { URL(fileURLWithPath: $0) }
                if let entData = try BundleAssembler.resolveEntitlementsData(
                    entitlementsURL: entURL,
                    isSimulator: true,
                    bundleID: product.bundleID
                ) {
                    let filename = "\(product.targetName).entitlements"
                    let entFile = packageDir.appendingPathComponent(filename)
                    try writeIfChanged(entData, to: entFile)
                    activeEntitlementFiles.insert(filename)
                    entitlementsSectionPaths[product.targetName] = entFile.standardizedFileURL.nativeFileSystemPath
                }
            }
        }

        // Prune stale `.entitlements` files left over from prior simulator/product builds.
        if let topEntries = try? fm.contentsOfDirectory(at: packageDir, includingPropertiesForKeys: nil) {
            for entry in topEntries where entry.pathExtension == "entitlements" {
                if !activeEntitlementFiles.contains(entry.lastPathComponent) {
                    try? fm.removeItem(at: entry)
                }
            }
        }

        let platformClause = isMacOS
            ? ".macOS(\"\(plan.app.deploymentTarget)\"),"
            : ".iOS(\"\(plan.app.deploymentTarget)\"),"

        let contents = """
        // swift-tools-version: 6.0
        import PackageDescription
        let package = Package(
            name: "\(plan.app.product)-Builder",
            platforms: [
                \(platformClause)
            ],
            dependencies: [
                .package(name: "RootPackage", path: "../.."),
            ],
            targets: [
                \(
                    plan.allProducts.map {
                        """
                        .executableTarget(
                            name: "\($0.targetName)",
                            dependencies: [
                                .product(name: "\($0.product)", package: "RootPackage"),
                            ],
                            linkerSettings: \($0.linkerSettings(
                                isMacOS: isMacOS,
                                entitlementsSectionPath: entitlementsSectionPaths[$0.targetName]
                            ))
                        )
                        """
                    }
                    .joined(separator: ",\n")
                )
            ]
        )\n
        """
        try writeIfChanged(Data(contents.utf8), to: packageSwift)

        let sourcesRoot = packageDir.appendingPathComponent("Sources", isDirectory: true)
        try fm.createDirectory(at: sourcesRoot, withIntermediateDirectories: true)
        let activeTargets = Set(plan.allProducts.map(\.targetName))
        if let existingTargets = try? fm.contentsOfDirectory(at: sourcesRoot, includingPropertiesForKeys: nil) {
            for dir in existingTargets where !activeTargets.contains(dir.lastPathComponent) {
                try? fm.removeItem(at: dir)
            }
        }

        for product in plan.allProducts {
            let sources: URL = sourcesRoot.appendingPathComponent(product.targetName, isDirectory: true)
            try fm.createDirectory(at: sources, withIntermediateDirectories: true)
            try writeIfChanged(Data(), to: sources.appendingPathComponent("stub.c", isDirectory: false))
        }
    }

    private func build() async throws {
        let xtoolDir = URL(fileURLWithPath: "xtool")
        let packageDir = xtoolDir.appendingPathComponent(".xtool-tmp")
        try Self.stageBuilderPackage(in: packageDir, plan: plan, triple: buildSettings.triple)

        let buildConfig = try await buildSettings
            .withPackagePath(packageDir.nativeFileSystemPath)
            .swiftPMInvocation(
                forTool: "build",
                arguments: [
                    "--scratch-path", ".build",
                    // resolving can cause SwiftPM to overwrite the root package deps
                    // with just the deps needed for the builder package (which is to
                    // say, any "dev dependencies" of the root package may be removed.)
                    // fortunately we've already resolved the root package by this point
                    // in order to dump the plan, so we can skip resolution here to skirt
                    // the issue.
                    "--disable-automatic-resolution",
                ],
            )
        try await Subprocess.run(
            buildConfig,
            output: .currentStandardOutput,
            error: .currentStandardError,
        )
        .checkSuccess()
    }

    public func pack() async throws -> URL {
        try await build()

        let output = try TemporaryDirectory(name: "\(plan.app.product).app")

        let outputURL = output.url

        let binPath: String
        switch buildSettings.buildSystem {
        case .swiftPM:
            let normalized = "\(BuildSettings.normalizeSwiftSDKTriple(buildSettings.triple))/\(buildSettings.configuration.rawValue)"
            let exact = "\(buildSettings.triple)/\(buildSettings.configuration.rawValue)"
            if FileManager.default.fileExists(atPath: ".build/\(normalized)") {
                binPath = normalized
            } else if FileManager.default.fileExists(atPath: ".build/\(exact)") {
                binPath = exact
            } else {
                binPath = normalized
            }
        case .swiftBuild:
            binPath = Packer.swiftBuildProductsPath(
                configuration: buildSettings.configuration.swiftBuildValue,
                triple: buildSettings.triple
            )
        }
        let binDir = URL(
            fileURLWithPath: ".build/\(binPath)",
            isDirectory: true
        )

        try await withThrowingTaskGroup(of: Void.self) { group in
            for product in plan.allProducts {
                try pack(
                    product: product,
                    binDir: binDir,
                    outputURL: product.directory(inApp: outputURL),
                    &group
                )
            }

            while !group.isEmpty {
                do {
                    try await group.next()
                } catch is CancellationError {
                    // continue
                } catch {
                    group.cancelAll()
                    throw error
                }
            }
        }

        let dest = URL(fileURLWithPath: "xtool").appendingPathComponent(outputURL.lastPathComponent)
        try? FileManager.default.removeItem(at: dest)
        try output.persist(at: dest)
        return dest
    }

    @Sendable private func pack(
        product: Plan.Product,
        binDir: URL,
        outputURL: URL,
        _ group: inout ThrowingTaskGroup<Void, Error>
    ) throws {
        let macOSApp = product.type == .application && Packer.isMacOS(triple: buildSettings.triple)
        let resourcesPrefix = macOSApp ? "Contents/Resources/" : ""
        let frameworksPrefix = macOSApp ? "Contents/Frameworks/" : "Frameworks/"
        let executableDst = macOSApp ? "Contents/MacOS/\(product.product)" : product.product
        let infoPlistRelPath = macOSApp ? "Contents/Info.plist" : "Info.plist"

        @Sendable func packFileToRoot(srcName: String) async throws {
            let srcURL = URL(fileURLWithPath: srcName)
            let destURL = URL(
                fileURLWithPath: "\(resourcesPrefix)\(srcURL.lastPathComponent)",
                relativeTo: outputURL
            )
            try? FileManager.default.createDirectory(at: destURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            try FileManager.default.copyItem(at: srcURL, to: destURL)

            try Task.checkCancellation()
        }

        @Sendable func packFile(srcName: String, dstName: String? = nil, sign: Bool = false) async throws {
            let srcURL = URL(fileURLWithPath: srcName, relativeTo: binDir)
            let dstURL = URL(fileURLWithPath: dstName ?? srcURL.lastPathComponent, relativeTo: outputURL)
            try? FileManager.default.createDirectory(at: dstURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            try FileManager.default.copyItem(at: srcURL, to: dstURL)

            try Task.checkCancellation()
        }

        // Ensure output directory is available
        try? FileManager.default.createDirectory(at: outputURL, withIntermediateDirectories: true)
        if macOSApp {
            try? FileManager.default.createDirectory(
                at: outputURL.appendingPathComponent("Contents/Resources", isDirectory: true),
                withIntermediateDirectories: true
            )
            try? FileManager.default.createDirectory(
                at: outputURL.appendingPathComponent("Contents/MacOS", isDirectory: true),
                withIntermediateDirectories: true
            )
        }

        for command in product.resources {
            group.addTask {
                switch command {
                case .bundle(let package, let target):
                    let bundleName = "\(package)_\(target).bundle"
                    try await packFile(srcName: bundleName, dstName: "\(resourcesPrefix)\(bundleName)")
                case .binaryTarget(let name):
                    let src = URL(fileURLWithPath: "\(name).framework/\(name)", relativeTo: binDir)
                    let magic = Data("!<arch>\n".utf8)
                    let thinMagic = Data("!<thin>\n".utf8)
                    guard let bytes = try? FileHandle(forReadingFrom: src).read(upToCount: magic.count) else {
                        // if we can't find the binary, it might be a static framework that SwiftPM
                        // did not copy into the .build directory. we don't need to pack it anyway.
                        break
                    }
                    // if the magic matches one of these it's a static archive; don't embed it.
                    // https://github.com/apple/llvm-project/blob/e716ff14c46490d2da6b240806c04e2beef01f40/llvm/include/llvm/Object/Archive.h#L33
                    // swiftlint:disable:previous line_length
                    if bytes != magic && bytes != thinMagic {
                        try await packFile(srcName: "\(name).framework", dstName: "\(frameworksPrefix)\(name).framework", sign: true)
                    }
                case .library(let name):
                    try await packFile(srcName: "lib\(name).dylib", dstName: "\(frameworksPrefix)lib\(name).dylib", sign: true)
                case .root(let source):
                    try await packFileToRoot(srcName: source)
                }
            }
        }
        if let iconPath = product.iconPath {
            group.addTask {
                try await packFileToRoot(srcName: iconPath)
            }
        }
        group.addTask {
            try await packFile(srcName: product.targetName, dstName: executableDst)
        }
        group.addTask {
            let info = Packer.normalizeInfoPlist(
                product.infoPlist,
                productType: product.type,
                triple: buildSettings.triple,
                iconPath: product.iconPath
            )

            let infoPath = URL(fileURLWithPath: infoPlistRelPath, relativeTo: outputURL)
            try? FileManager.default.createDirectory(at: infoPath.deletingLastPathComponent(), withIntermediateDirectories: true)
            let encodedPlist = try PropertyListSerialization.data(
                fromPropertyList: info,
                format: .xml,
                options: 0
            )
            try encodedPlist.write(to: infoPath)

            if macOSApp {
                let pkgInfoPath = outputURL.appendingPathComponent("Contents/PkgInfo")
                let pkgType = (info["CFBundlePackageType"] as? String) ?? "APPL"
                try Data("\(pkgType)????".utf8).write(to: pkgInfoPath)
            }
        }
    }

    static func isMacOS(triple: String) -> Bool {
        cfBundleSupportedPlatforms(for: triple) == ["MacOSX"]
    }

    public static func isSimulator(triple: String) -> Bool {
        triple.split(separator: "-").contains { $0.caseInsensitiveCompare("simulator") == .orderedSame }
    }

    static func macOSMinimumSystemVersion(for triple: String) -> String {
        let components = triple.split(separator: "-").map(String.init)
        guard let appleIndex = components.firstIndex(of: "apple"),
              components.indices.contains(appleIndex + 1) else {
            return "14.0"
        }
        let osPart = components[appleIndex + 1]
        let version = osPart.drop { !$0.isNumber }
        return version.isEmpty ? "14.0" : String(version)
    }

    static func normalizeInfoPlist(
        _ infoPlist: [String: Sendable],
        productType: Plan.ProductType,
        triple: String,
        iconPath: String?
    ) -> [String: Sendable] {
        var info = infoPlist

        if productType == .application {
            let supportedPlatforms = cfBundleSupportedPlatforms(for: triple)
            if supportedPlatforms == ["MacOSX"] {
                for iosOnlyKey in [
                    "MinimumOSVersion",
                    "UIDeviceFamily",
                    "UILaunchScreen",
                    "UISupportedInterfaceOrientations",
                    "UISupportedInterfaceOrientations~ipad",
                    "LSRequiresIPhoneOS",
                    "UIRequiredDeviceCapabilities",
                ] {
                    info.removeValue(forKey: iosOnlyKey)
                }
                if info["LSMinimumSystemVersion"] == nil {
                    info["LSMinimumSystemVersion"] = macOSMinimumSystemVersion(for: triple)
                }
            } else {
                if isSimulator(triple: triple) {
                    info.removeValue(forKey: "UIRequiredDeviceCapabilities")
                } else {
                    info["UIRequiredDeviceCapabilities"] = ["arm64"]
                }
                info["LSRequiresIPhoneOS"] = true
            }
            info["CFBundleSupportedPlatforms"] = supportedPlatforms
        }

        if let iconPath {
            let iconName = URL(fileURLWithPath: iconPath).deletingPathExtension().lastPathComponent
            info["CFBundleIconFile"] = iconName
        }

        return info
    }

    static func cfBundleSupportedPlatforms(for triple: String) -> [String] {
        let components = triple.split(separator: "-").map(String.init)
        guard let appleIndex = components.firstIndex(of: "apple"),
              components.indices.contains(appleIndex + 1) else {
            return ["iPhoneOS"]
        }

        let os = components[appleIndex + 1].prefix { !$0.isNumber }
        switch os {
        case "ios" where components.contains("simulator"):
            return ["iPhoneSimulator"]
        case "ios":
            return ["iPhoneOS"]
        case "macos", "macosx":
            return ["MacOSX"]
        default:
            return ["iPhoneOS"]
        }
    }

    static func swiftBuildProductsPath(configuration: String, triple: String) -> String {
        let components = triple.split(separator: "-").map(String.init)
        let isSim = components.contains("simulator")
        guard let appleIndex = components.firstIndex(of: "apple"),
              components.indices.contains(appleIndex + 1) else {
            let platformName = isSim ? "iphonesimulator" : "iphoneos"
            return "out/Products/\(configuration)-\(platformName)"
        }

        let os = components[appleIndex + 1].prefix { !$0.isNumber }
        switch os {
        case "macos", "macosx":
            return "out/Products/\(configuration)"
        case "ios":
            return "out/Products/\(configuration)-\(isSim ? "iphonesimulator" : "iphoneos")"
        case "tvos":
            return "out/Products/\(configuration)-\(isSim ? "appletvsimulator" : "appletvos")"
        case "watchos":
            return "out/Products/\(configuration)-\(isSim ? "watchsimulator" : "watchos")"
        case "xros":
            return "out/Products/\(configuration)-\(isSim ? "xrsimulator" : "xros")"
        default:
            let platformName = isSim ? "iphonesimulator" : "iphoneos"
            return "out/Products/\(configuration)-\(platformName)"
        }
    }
}

extension Plan.Product {
    fileprivate static func swiftStringLiteral(_ raw: String) -> String {
        let escaped = raw
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
            .replacingOccurrences(of: "\n", with: "\\n")
            .replacingOccurrences(of: "\r", with: "\\r")
            .replacingOccurrences(of: "\t", with: "\\t")
        return "\"\(escaped)\""
    }

    internal func linkerSettings(
        isMacOS: Bool,
        entitlementsSectionPath: String? = nil
    ) -> String {
        var flags: [String]
        let linkedPrefix: String
        switch self.type {
        case .application:
            let rpath = isMacOS ? "@executable_path/../Frameworks" : "@executable_path/Frameworks"
            linkedPrefix = ""
            flags = [
                "-Xlinker", "-rpath", "-Xlinker", rpath,
            ]
        case .appExtension:
            linkedPrefix = """
            // Link to Foundation framework which implements the _NSExtensionMain entrypoint
            .linkedFramework("Foundation"),

            """
            flags = [
                "-Xlinker", "-e", "-Xlinker", "_NSExtensionMain",
                "-Xlinker", "-rpath", "-Xlinker", "@executable_path/../../Frameworks",
                "-Xlinker", "-rpath", "-Xlinker", "@executable_path/Frameworks",
            ]
        }
        if let entitlementsSectionPath {
            flags += [
                "-Xlinker", "-sectcreate",
                "-Xlinker", "__TEXT",
                "-Xlinker", "__entitlements",
                "-Xlinker", entitlementsSectionPath,
            ]
        }
        let formattedFlags = flags.map(Self.swiftStringLiteral).joined(separator: ", ")
        return """
        [
            \(linkedPrefix).unsafeFlags([
                \(formattedFlags),
            ]),
        ]
        """
    }
}
