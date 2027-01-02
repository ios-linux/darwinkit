import Foundation
import Subprocess
import XUtils

package struct NativeResourceCompiler: Sendable {
    package struct Output: Sendable {
        package var copies: [BundleResourceCopy] = []
        package var partialInfoData: Data?
    }

    package let destination: AppleBuildDestination
    package let module: String

    private let environment: [String: String]

    package init(
        destination: AppleBuildDestination,
        module: String,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) {
        self.environment = environment
        self.destination = destination
        self.module = module
    }

    package func compile(_ host: PackSchema.OriginalHost, workingDir: URL, temporaryDir: URL) async throws -> Output {
        var output = Output()
        let catalogs = try (host.assetCatalogs ?? []).map {
            try input($0, extension: "xcassets", directory: true, relativeTo: workingDir)
        }
        if catalogs.isEmpty && host.appIcon != nil {
            throw StringError("host.appIcon requires host.assetCatalogs.")
        }
        let storyboardSources = try (host.storyboards ?? []).map {
            try input($0, extension: "storyboard", directory: false, relativeTo: workingDir)
        }
        let stringsSources = try (host.stringsFiles ?? []).map {
            try input($0, extension: "strings", directory: false, relativeTo: workingDir)
        }
        let overrides = host.stringsOverrides ?? [:]

        // Compile asset catalogs, storyboards, and strings concurrently while preserving deterministic output order.
        async let assetsTask: Output? = catalogs.isEmpty
            ? nil
            : try await compileAssets(catalogs, icon: host.appIcon, in: temporaryDir)
        async let storyboardsTask: [BundleResourceCopy] = storyboardSources.isEmpty
            ? []
            : try await withThrowingTaskGroup(of: (Int, BundleResourceCopy).self) { group in
                for (index, source) in storyboardSources.enumerated() {
                    group.addTask {
                        (index, try await self.compileStoryboard(source, in: temporaryDir))
                    }
                }
                var collected: [(Int, BundleResourceCopy)] = []
                collected.reserveCapacity(storyboardSources.count)
                for try await item in group {
                    collected.append(item)
                }
                return collected.sorted { $0.0 < $1.0 }.map(\.1)
            }
        async let stringsTask: [BundleResourceCopy] = stringsSources.isEmpty
            ? []
            : try await withThrowingTaskGroup(of: (Int, BundleResourceCopy).self) { group in
                for (index, source) in stringsSources.enumerated() {
                    group.addTask {
                        (index, try self.compileStrings(source, overrides: overrides, in: temporaryDir))
                    }
                }
                var collected: [(Int, BundleResourceCopy)] = []
                collected.reserveCapacity(stringsSources.count)
                for try await item in group {
                    collected.append(item)
                }
                return collected.sorted { $0.0 < $1.0 }.map(\.1)
            }

        let (assetsOut, storyboardCopies, stringsCopies) = try await (assetsTask, storyboardsTask, stringsTask)
        if let assetsOut {
            output = assetsOut
        }
        output.copies.append(contentsOf: storyboardCopies)
        output.copies.append(contentsOf: stringsCopies)
        return output
    }

    private func input(_ path: String, extension suffix: String, directory: Bool, relativeTo base: URL) throws -> URL {
        let url = URL(fileURLWithPath: path, relativeTo: base).standardizedFileURL
        var isDir: ObjCBool = false
        guard url.pathExtension == suffix, FileManager.default.fileExists(atPath: url.nativeFileSystemPath, isDirectory: &isDir),
              isDir.boolValue == directory else {
            throw StringError("Expected an existing .\(suffix) input at \(path).")
        }
        return url
    }

    private func freshDirectory(in parent: URL) throws -> URL {
        let url = parent.appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: url, withIntermediateDirectories: false)
        return url
    }

    private static func nativePath(_ url: URL) -> String {
        url.nativeFileSystemPath
    }

    private static func targetDeviceArguments(for platform: AppleBuildDestination.Platform) -> [String] {
        switch platform {
        case .iosSimulator, .iosDevice:
            return ["--target-device", "iphone", "--target-device", "ipad"]
        case .macos:
            return ["--target-device", "mac"]
        case .tvosSimulator, .tvosDevice:
            return ["--target-device", "tv"]
        case .watchosSimulator, .watchosDevice:
            return ["--target-device", "watch"]
        case .xrosSimulator, .xrosDevice:
            return ["--target-device", "vision"]
        }
    }

    private func compileAssets(_ catalogs: [URL], icon: String?, in parent: URL) async throws -> Output {
        let work = try freshDirectory(in: parent)
        let products = try freshDirectory(in: work)
        let partial = work.appendingPathComponent("partial.plist")
        let args = [
            "--compile", Self.nativePath(products),
            "--output-partial-info-plist", Self.nativePath(partial),
            "--platform", destination.platform.toolchainPlatformDir,
            "--minimum-deployment-target", destination.minimumOS,
        ] + Self.targetDeviceArguments(for: destination.platform)
        let iconArgs = icon.map { ["--app-icon", $0] } ?? []
        try await run(.assets, args + iconArgs + catalogs.map(Self.nativePath))
        try ResourceOutput.requireDirectory(work)
        let partialData = try ResourceOutput.readRegularFile(partial)
        try ResourceOutput.requireDirectory(products)
        let children = try ResourceOutput.children(products)
        if !children.isEmpty {
            let hasCarOrIcns = children.contains {
                $0.lastPathComponent == "Assets.car" || $0.pathExtension.lowercased() == "icns"
            }
            if !hasCarOrIcns {
                try ResourceOutput.requireFile(products.appendingPathComponent("Assets.car"))
            }
        }
        let copies = try children.map { url in
            let ext = url.pathExtension.lowercased()
            guard url.lastPathComponent == "Assets.car" || ext == "png" || ext == "icns" else {
                throw StringError("Unexpected actool output at \(url.nativeFileSystemPath).")
            }
            try ResourceOutput.requireFile(url)
            return BundleResourceCopy(source: url, relativeDestination: url.lastPathComponent)
        }
        return Output(copies: copies, partialInfoData: partialData)
    }

    private func compileStoryboard(_ source: URL, in parent: URL) async throws -> BundleResourceCopy {
        let work = try freshDirectory(in: parent)
        let localization = source.deletingLastPathComponent()
        let localized = localization.pathExtension == "lproj"
        let directory = localized ? work.appendingPathComponent(localization.lastPathComponent) : work
        if localized {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        }
        try await run(.storyboard, [
            "--module", module, "--minimum-deployment-target", destination.minimumOS,
            "--compilation-directory", Self.nativePath(directory), Self.nativePath(source),
        ])
        try ResourceOutput.requireDirectory(work)
        try ResourceOutput.requireDirectory(directory)
        let name = source.deletingPathExtension().lastPathComponent + ".storyboardc"
        let result = directory.appendingPathComponent(name)
        try ResourceOutput.validateStoryboard(result)
        let path = localized ? localization.lastPathComponent + "/" + name : name
        return BundleResourceCopy(source: result, relativeDestination: path)
    }

    private func compileStrings(
        _ source: URL,
        overrides: [String: String],
        in parent: URL
    ) throws -> BundleResourceCopy {
        let work = try freshDirectory(in: parent)
        let localization = source.deletingLastPathComponent()
        let localized = localization.pathExtension == "lproj"
        let compiled = try StringsCompiler.compile(Data(contentsOf: source), overrides: overrides)
        let name = source.lastPathComponent
        let dest = work.appendingPathComponent(name)
        try compiled.write(to: dest, options: .atomic)
        let relative = localized ? localization.lastPathComponent + "/" + name : name
        return BundleResourceCopy(source: dest, relativeDestination: relative)
    }

    private enum Tool {
        case assets
        case storyboard
    }

    private func run(_ tool: Tool, _ arguments: [String]) async throws {
        let key = tool == .assets ? "XTOOL_ACTOOL" : "XTOOL_IBTOOL"
        #if os(Windows)
        let override = environment.first(where: { $0.key.caseInsensitiveCompare(key) == .orderedSame })?.value
        #else
        let override = environment[key]
        #endif
        let name = override ?? (tool == .assets ? "actool" : "x86sim")
        #if os(Windows)
        let resolvedName = (name.contains("/") || name.contains("\\") || name.lowercased().hasSuffix(".exe")) ? name : "\(name).exe"
        let executable: Executable = (resolvedName.contains("/") || resolvedName.contains("\\")) ? .path(.init(resolvedName)) : .name(resolvedName)
        #else
        let executable: Executable = name.contains("/") ? .path(.init(name)) : .name(name)
        #endif
        let prefix = tool == .storyboard && override == nil ? ["tool", "ibtool"] : []
        let base = HostToolEnvironment.child(environment)
        let childEnvironment = tool == .storyboard ? base.updating(["X86SIM_IBTOOL_STRICT": "1"]) : base
        try await Subprocess.run(
            executable,
            arguments: .init(prefix + arguments),
            environment: childEnvironment,
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()
    }
}
