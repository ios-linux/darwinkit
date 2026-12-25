import Foundation
import XUtils
import Subprocess

public struct Planner: Sendable {
    public var buildSettings: BuildSettings
    public var schema: PackSchema

    public init(
        buildSettings: BuildSettings,
        schema: PackSchema
    ) {
        self.buildSettings = buildSettings
        self.schema = schema
    }

    private static let decoder: JSONDecoder = {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }()

    // anything older than this requires bundling the stdlib which
    // is doable but probably not worth the effort
    private static let minSupportedIOSVersion = "13.0"

    private func buildGraph() async throws -> PackageGraph {
        let dependencyRoot = try await dumpDependencies()

        let packages = try await withThrowingTaskGroup(
            of: (PackageDependency, PackageDump).self,
            returning: [String: PackageDump].self
        ) { group in
            var visited: Set<String> = []
            var queue: [PackageDependency] = []
            var stack: [PackageDependency] = [dependencyRoot]
            while let dependencyNode = stack.popLast() {
                guard visited.insert(dependencyNode.identity).inserted else { continue }
                queue.append(dependencyNode)
                stack.append(contentsOf: dependencyNode.dependencies)
            }

            // Bound concurrent `swift package describe` subprocesses so large graphs don't thrash CPU/locks.
            let maxConcurrency = min(max(ProcessInfo.processInfo.activeProcessorCount, 2), 8)
            var nextIndex = 0
            var packages: [String: PackageDump] = [:]

            while nextIndex < min(maxConcurrency, queue.count) {
                let node = queue[nextIndex]
                nextIndex += 1
                group.addTask { (node, try await dumpPackage(at: node.path)) }
            }

            while let result = await group.nextResult() {
                switch result {
                case .success((let dependency, let dump)):
                    packages[dependency.identity] = dump
                    if nextIndex < queue.count && !Task.isCancelled {
                        let node = queue[nextIndex]
                        nextIndex += 1
                        group.addTask { (node, try await dumpPackage(at: node.path)) }
                    }
                case .failure(_ as CancellationError):
                    break
                case .failure(let error):
                    group.cancelAll()
                    throw error
                }
            }

            return packages
        }

        var packagesByProductName: [String: String] = [:]
        for (packageID, package) in packages {
            for product in package.products ?? [] {
                packagesByProductName[product.name] = packageID
            }
        }

        let rootPackage = packages[dependencyRoot.identity]!

        return PackageGraph(
            root: rootPackage,
            packages: packages,
            packagesByProductName: packagesByProductName
        )
    }

    public func createPlan() async throws -> Plan {
        // TODO: cache plan using (Package.swift+Package.resolved) as the key?

        let graph = try await buildGraph()

        let app = try await product(
            from: graph,
            matching: schema.product,
            type: .application,
            plist: schema.infoPath,
            idSpecifier: schema.idSpecifier,
            iconPath: schema.iconPath,
            rootResources: schema.resources,
            entitlementsPath: schema.entitlementsPath
        )

        let extensionProducts: [Plan.Product]
        if let extensions = schema.extensions, !extensions.isEmpty {
            extensionProducts = try await withThrowingTaskGroup(of: Plan.Product.self) { group in
                for ext in extensions {
                    group.addTask {
                        try await product(
                            from: graph,
                            matching: ext.product,
                            type: .appExtension,
                            plist: ext.infoPath,
                            idSpecifier: ext.bundleID.flatMap(PackSchema.IDSpecifier.bundleID) ?? .orgID(app.bundleID),
                            iconPath: nil,
                            rootResources: ext.resources,
                            entitlementsPath: ext.entitlementsPath
                        )
                    }
                }
                return try await group.reduce(into: []) { $0.append($1) }
            }
        } else {
            extensionProducts = []
        }

        return Plan(app: app, extensions: extensionProducts)
    }

    // swiftlint:disable cyclomatic_complexity function_parameter_count
    private func product(
        from graph: PackageGraph,
        matching name: String?,
        type: Plan.ProductType,
        plist: String?,
        idSpecifier: PackSchema.IDSpecifier,
        iconPath: String?,
        rootResources: [String]?,
        entitlementsPath: String?
    ) async throws -> Plan.Product {
        let library = try selectLibrary(
            from: graph.root.products?.filter { $0.type == .autoLibrary } ?? [],
            matching: name
        )
        var resources: [Plan.Resource] = []
        var visited: Set<String> = []
        var hasExplicitEntitlementsSection = false
        var targets = library.targets.map { (graph.root, $0) }
        while let (targetPackage, targetName) = targets.popLast() {
            guard let target = targetPackage.targets?.first(where: { $0.name == targetName }) else {
                throw StringError("Could not find target '\(targetName)' in package '\(targetPackage.name)'")
            }
            guard visited.insert(targetName).inserted else { continue }
            // Macro targets are compiler plugins that run on the host, not code
            // linked into the iOS app. Skip them to avoid resolving their
            // host-only dependencies (e.g. SwiftSyntaxMacros).
            if target.type == "macro" { continue }
            if targetPackage.name == graph.root.name && target.hasExplicitEntitlementsSection {
                hasExplicitEntitlementsSection = true
            }
            if target.moduleType == "BinaryTarget" {
                resources.append(.binaryTarget(name: targetName))
            }
            if target.resources?.isEmpty == false {
                resources.append(.bundle(package: targetPackage.name, target: targetName))
            }
            for targetName in (target.targetDependencies ?? []) {
                targets.append((targetPackage, targetName))
            }
            for productName in (target.productDependencies ?? []) {
                let (package, product) = try graph.product(name: productName)
                if product.type == .dynamicLibrary {
                    resources.append(.library(name: productName))
                }
                targets.append(contentsOf: product.targets.map { (package, $0) })
            }
        }

        if let rootResources {
            resources += rootResources.map { .root(source: $0) }
        }

        let bundleID = idSpecifier.formBundleID(product: library.name)
        let deploymentTarget: String = if Packer.isMacOS(triple: buildSettings.triple) {
            graph.root.platforms?.first { $0.name == "macos" }?.version
                ?? Packer.macOSMinimumSystemVersion(for: buildSettings.triple)
        } else {
            graph.root.platforms?.first { $0.name == "ios" }?.version
                ?? Self.minSupportedIOSVersion
        }

        var infoPlist: [String: Sendable] = [
            "CFBundleInfoDictionaryVersion": "6.0",
            "CFBundleDevelopmentRegion": "en",
            "CFBundleVersion": "1",
            "CFBundleShortVersionString": "1.0.0",
            "MinimumOSVersion": deploymentTarget,
            "CFBundleIdentifier": bundleID,
            "CFBundleName": library.name,
            "CFBundleExecutable": library.name,
            "CFBundleDisplayName": library.name,
            "CFBundlePackageType": type.fourCharCode,
        ]

        switch type {
        case .application:
            infoPlist["UIDeviceFamily"] = [1, 2]
            infoPlist["UISupportedInterfaceOrientations"] = ["UIInterfaceOrientationPortrait"]
            infoPlist["UISupportedInterfaceOrientations~ipad"] = [
                "UIInterfaceOrientationPortrait",
                "UIInterfaceOrientationPortraitUpsideDown",
                "UIInterfaceOrientationLandscapeLeft",
                "UIInterfaceOrientationLandscapeRight",
            ]
            infoPlist["UILaunchScreen"] = [:] as [String: Sendable]
        case .appExtension:
            // Should set default parameters?
            infoPlist["NSExtension"] = [:] as [String: Sendable]
        }

        if let plist {
            let data = try await Data(reading: URL(fileURLWithPath: plist))
            let info = try PropertyListSerialization.propertyList(from: data, format: nil)
            if let info = info as? [String: Sendable] {
                infoPlist = try Self.mergeUserInfoPlist(
                    base: infoPlist,
                    userInfo: info,
                    product: library.name,
                    bundleID: bundleID,
                    packageType: type.fourCharCode
                )
            } else {
                throw StringError("Info.plist has invalid format: expected a dictionary.")
            }
        }

        return Plan.Product(
            type: type,
            product: library.name,
            deploymentTarget: deploymentTarget,
            bundleID: bundleID,
            infoPlist: infoPlist,
            resources: resources,
            iconPath: iconPath,
            entitlementsPath: entitlementsPath,
            hasExplicitEntitlementsSection: hasExplicitEntitlementsSection
        )
    }

    static func mergeUserInfoPlist(
        base: [String: Sendable],
        userInfo: [String: Sendable],
        product: String,
        bundleID: String,
        packageType: String
    ) throws -> [String: Sendable] {
        func literalString(_ value: Sendable?) -> String? {
            guard let str = value as? String,
                  Self.firstUnresolvedXcodeVariable(in: str) == nil else {
                return nil
            }
            return str
        }

        let devLanguage = literalString(userInfo["CFBundleDevelopmentRegion"])
            ?? (base["CFBundleDevelopmentRegion"] as? String)
            ?? "en"
        let marketingVersion = literalString(userInfo["CFBundleShortVersionString"])
            ?? (base["CFBundleShortVersionString"] as? String)
            ?? "1.0.0"
        let buildVersion = literalString(userInfo["CFBundleVersion"])
            ?? (base["CFBundleVersion"] as? String)
            ?? "1"
        let moduleName = Self.c99Identifier(product)

        var variables: [String: String] = [
            "PRODUCT_NAME": product,
            "EXECUTABLE_NAME": product,
            "PRODUCT_BUNDLE_NAME": product,
            "PRODUCT_MODULE_NAME": moduleName,
            "PRODUCT_BUNDLE_IDENTIFIER": bundleID,
            "DEVELOPMENT_LANGUAGE": devLanguage,
            "MARKETING_VERSION": marketingVersion,
            "CURRENT_PROJECT_VERSION": buildVersion,
            "PRODUCT_BUNDLE_PACKAGE_TYPE": packageType,
            "INFOPLIST_KEY_CFBundleDisplayName": product,
        ]
        for (key, value) in variables {
            variables["\(key):rfc1034identifier"] = Self.rfc1034Identifier(value)
            variables["\(key):c99extidentifier"] = Self.c99Identifier(value)
        }

        var merged = base
        for (key, rawValue) in userInfo {
            let expanded = Self.expandPlistValue(rawValue, variables: variables)
            if let unresolved = Self.findUnresolvedXcodeVariable(in: expanded) {
                throw StringError(
                    "Unresolved build setting '\(unresolved)' in Info.plist key '\(key)'."
                )
            }
            merged[key] = expanded
        }
        return merged
    }

    private static func expandPlistValue(_ value: Sendable, variables: [String: String]) -> Sendable {
        if let str = value as? String {
            return (BundleAssembler.expandXcodeVariables(str, variables: variables) as? String) ?? str
        }
        if let arr = value as? [Sendable] {
            return arr.map { expandPlistValue($0, variables: variables) }
        }
        if let dict = value as? [String: Sendable] {
            return dict.mapValues { expandPlistValue($0, variables: variables) }
        }
        return value
    }

    private static func findUnresolvedXcodeVariable(in value: Any) -> String? {
        if let str = value as? String {
            return firstUnresolvedXcodeVariable(in: str)
        }
        if let arr = value as? [Any] {
            for item in arr {
                if let unresolved = findUnresolvedXcodeVariable(in: item) {
                    return unresolved
                }
            }
            return nil
        }
        if let dict = value as? [String: Any] {
            for key in dict.keys.sorted() {
                if let nested = dict[key], let unresolved = findUnresolvedXcodeVariable(in: nested) {
                    return unresolved
                }
            }
            return nil
        }
        return nil
    }

    private static func firstUnresolvedXcodeVariable(in string: String) -> String? {
        var idx = string.startIndex
        while idx < string.endIndex {
            guard string[idx] == "$" else {
                idx = string.index(after: idx)
                continue
            }
            let next = string.index(after: idx)
            guard next < string.endIndex else { break }
            let closer: Character
            if string[next] == "(" {
                closer = ")"
            } else if string[next] == "{" {
                closer = "}"
            } else {
                idx = next
                continue
            }
            let nameStart = string.index(after: next)
            if let nameEnd = string[nameStart...].firstIndex(of: closer), nameEnd > nameStart {
                let candidate = String(string[nameStart..<nameEnd])
                let valid = candidate.allSatisfy { ch in
                    ch.isASCII && (ch.isLetter || ch.isNumber || ch == "_" || ch == ":" || ch == "." || ch == "-")
                }
                if valid {
                    return candidate
                }
            }
            idx = next
        }
        return nil
    }

    private static func rfc1034Identifier(_ input: String) -> String {
        String(input.map { ch in
            (ch.isASCII && (ch.isLetter || ch.isNumber || ch == "-" || ch == ".")) ? ch : "-"
        })
    }

    private static func c99Identifier(_ input: String) -> String {
        String(input.map { ch in
            (ch.isASCII && (ch.isLetter || ch.isNumber || ch == "_")) ? ch : "_"
        })
    }

    private func dumpDependencies() async throws -> PackageDependency {
        let tempDir = try TemporaryDirectory(name: "xtool-dump")
        let tempFileURL = tempDir.url.appendingPathComponent("dump.json")

        // SwiftPM sometimes prints extraneous data to stdout, so ask
        // it to write the JSON to a temp file instead. See:
        // https://github.com/xtool-org/xtool/pull/97#discussion_r2203618825
        _ = try await _dumpAction(
            arguments: ["-q", "show-dependencies", "--format", "json", "-o", tempFileURL.nativeFileSystemPath],
            path: buildSettings.packagePath
        )

        return try Self.decoder.decode(
            PackageDependency.self,
            from: Data(contentsOf: tempFileURL)
        )
    }

    private func dumpPackage(at path: String) async throws -> PackageDump {
        let data = try await _dumpAction(arguments: ["-q", "describe", "--type", "json"], path: path)
        try Task.checkCancellation()

        // As in dumpDependencies, we may end up with extraneous data, but `describe`
        // doesn't have a `-o` flag for a clean workaround. Resort to a heuristic,
        // looking for the opening brace.
        let fromBrace = data.drop(while: { $0 != Character("{").asciiValue })
        return try Self.decoder.decode(PackageDump.self, from: fromBrace)
    }

    private func _dumpAction(arguments: [String], path: String) async throws -> Data {
        let dumpConfig = try await buildSettings.withPackagePath(path).swiftPMInvocation(
            forTool: "package",
            arguments: arguments,
        )
        return try await Subprocess.run(
            dumpConfig,
            output: .data(limit: .max),
            error: .currentStandardError,
        )
        .checkSuccess()
        .standardOutput
    }

    private func selectLibrary(
        from products: [PackageDump.Product],
        matching name: String?
    ) throws -> PackageDump.Product {
        switch products.count {
        case 0:
            throw StringError("No library products were found in the package")
        case 1:
            let product = products[0]
            if let name, product.name != name {
                throw StringError("""
                Product name ('\(product.name)') does not match the 'product' value in the schema ('\(name)')
                """)
            }
            return product
        default:
            guard let name else {
                throw StringError("""
                Multiple library products were found (\(products.map(\.name))). Please either:
                1) Expose exactly one library product, or
                2) Specify the product you want via the 'product' key in xtool.yml.
                """)
            }
            guard let product = products.first(where: { $0.name == name }) else {
                throw StringError("""
                Schema declares a 'product' name of '\(name)' but no matching product was found.
                Found: \(products.map(\.name)).
                """)
            }
            return product
        }
    }
}

public struct Plan: Sendable {
    public var app: Product
    public var extensions: [Product]

    public var allProducts: [Product] {
        [app] + extensions
    }

    public enum Resource: Codable, Sendable, Hashable {
        case bundle(package: String, target: String)
        case binaryTarget(name: String)
        case library(name: String)
        case root(source: String)
    }

    public struct Product: Sendable {
        public var type: ProductType
        public var product: String
        public var deploymentTarget: String
        public var bundleID: String
        public var infoPlist: [String: any Sendable]
        public var resources: [Resource]
        public var iconPath: String?
        public var entitlementsPath: String?
        public var hasExplicitEntitlementsSection: Bool = false

        public var targetName: String {
            "\(self.product)-\(self.type.targetSuffix)"
        }

        public func directory(inApp baseDir: URL) -> URL {
            switch type {
            case .application:
                baseDir
                    .appendingPathComponent(".", isDirectory: true)
            case .appExtension:
                baseDir
                    .appendingPathComponent("PlugIns", isDirectory: true)
                    .appendingPathComponent(product, isDirectory: true)
                    .appendingPathExtension("appex")
            }
        }
    }

    public enum ProductType: Sendable {
        case application
        case appExtension

        fileprivate var targetSuffix: String {
            switch self {
            case .application: "App"
            case .appExtension: "Extension"
            }
        }

        fileprivate var fourCharCode: String {
            switch self {
            case .application: "APPL"
            case .appExtension: "XPC!"
            }
        }
    }
}

private struct PackageDependency: Decodable {
    let identity: String
    let name: String
    let path: String // on disk
    let dependencies: [PackageDependency]
}

internal struct PackageDump: Decodable {
    enum ProductType: Decodable {
        case executable
        case dynamicLibrary
        case staticLibrary
        case autoLibrary
        case other

        private enum CodingKeys: String, CodingKey {
            case executable
            case library
        }

        init(from decoder: Decoder) throws {
            let container = try decoder.container(keyedBy: CodingKeys.self)
            if container.contains(.executable) {
                self = .executable
            } else if let library = try container.decodeIfPresent([String].self, forKey: .library) {
                if library.count == 1 {
                    switch library[0] {
                    case "dynamic":
                        self = .dynamicLibrary
                    case "static":
                        self = .staticLibrary
                    case "automatic":
                        self = .autoLibrary
                    default:
                        self = .other
                    }
                } else {
                    self = .other
                }
            } else {
                self = .other
            }
        }
    }

    struct Product: Decodable {
        let name: String
        let targets: [String]
        let type: ProductType
    }

    struct Target: Decodable {
        let name: String
        let moduleType: String
        let type: String?
        let productDependencies: [String]?
        let targetDependencies: [String]?
        let resources: [Resource]?
        let settings: [TargetSetting]?

        var hasExplicitEntitlementsSection: Bool {
            settings?.contains(where: \.mentionsEntitlementsSection) ?? false
        }
    }

    struct TargetSetting: Decodable {
        let mentionsEntitlementsSection: Bool

        init(from decoder: Decoder) throws {
            let value = try JSONFragment(from: decoder)
            guard case .object(let dict) = value,
                  case .string(let tool) = dict["tool"],
                  tool == "linker" || tool == "swift",
                  case .object(let kind) = dict["kind"],
                  let unsafeFlagsNode = kind["unsafeFlags"] else {
                self.mentionsEntitlementsSection = false
                return
            }
            let rawFlags: [JSONFragment]
            switch unsafeFlagsNode {
            case .array(let arr):
                rawFlags = arr
            case .object(let obj):
                if case .array(let arr) = obj["_0"] {
                    rawFlags = arr
                } else {
                    self.mentionsEntitlementsSection = false
                    return
                }
            default:
                self.mentionsEntitlementsSection = false
                return
            }
            let flags: [String] = rawFlags.compactMap {
                if case .string(let s) = $0 { return s }
                return nil
            }
            self.mentionsEntitlementsSection = Self.unsafeFlagsEmbedEntitlementsSection(flags)
        }

        static func unsafeFlagsEmbedEntitlementsSection(_ flags: [String]) -> Bool {
            for flag in flags {
                if flag.contains("-sectcreate") && flag.contains("__entitlements") {
                    return true
                }
            }
            let normalized = flags.filter { $0 != "-Xlinker" }
            for i in 0 ..< normalized.count where normalized[i] == "-sectcreate" {
                if i + 2 < normalized.count,
                   normalized[i + 1] == "__TEXT",
                   normalized[i + 2] == "__entitlements" {
                    return true
                }
            }
            return false
        }
    }

    private enum JSONFragment: Decodable {
        case string(String)
        case array([JSONFragment])
        case object([String: JSONFragment])
        case other

        init(from decoder: Decoder) throws {
            if let container = try? decoder.singleValueContainer() {
                if let s = try? container.decode(String.self) {
                    self = .string(s)
                    return
                }
                if let a = try? container.decode([JSONFragment].self) {
                    self = .array(a)
                    return
                }
                if let d = try? container.decode([String: JSONFragment].self) {
                    self = .object(d)
                    return
                }
            }
            self = .other
        }
    }

    struct Resource: Decodable {
        let path: String
    }

    struct Platform: Decodable {
        let name: String
        let version: String
    }

    let name: String
    let products: [Product]?
    let targets: [Target]?
    let platforms: [Platform]?
}

private struct PackageGraph {
    let root: PackageDump
    let packages: [String: PackageDump]
    let packagesByProductName: [String: String]

    func product(name productName: String) throws -> (PackageDump, PackageDump.Product) {
        guard let packageID = packagesByProductName[productName] else {
            throw StringError("Could not find package containing product '\(productName)'")
        }
        guard let package = packages[packageID] else {
            throw StringError("Could not find package by id '\(packageID)'")
        }
        guard let product = package.products?.first(where: { $0.name == productName }) else {
            throw StringError("Could not find product '\(productName)' in package '\(packageID)'")
        }
        return (package, product)
    }
}
