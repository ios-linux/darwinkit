import Foundation
import Subprocess
import XUtils

package struct NativeResourceCompiler {
    package struct Output {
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
        if !catalogs.isEmpty {
            output = try await compileAssets(catalogs, icon: host.appIcon, in: temporaryDir)
        } else if host.appIcon != nil {
            throw StringError("host.appIcon requires host.assetCatalogs.")
        }
        for path in host.storyboards ?? [] {
            let source = try input(path, extension: "storyboard", directory: false, relativeTo: workingDir)
            output.copies.append(try await compileStoryboard(source, in: temporaryDir))
        }
        for path in host.stringsFiles ?? [] {
            let source = try input(path, extension: "strings", directory: false, relativeTo: workingDir)
            output.copies.append(try compileStrings(source, overrides: host.stringsOverrides ?? [:], in: temporaryDir))
        }
        return output
    }

    private func input(_ path: String, extension suffix: String, directory: Bool, relativeTo base: URL) throws -> URL {
        let url = URL(fileURLWithPath: path, relativeTo: base).standardizedFileURL
        var isDir: ObjCBool = false
        guard url.pathExtension == suffix, FileManager.default.fileExists(atPath: url.path, isDirectory: &isDir),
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
        #if os(Windows)
        return url.withUnsafeFileSystemRepresentation { $0.map { String(cString: $0) } } ?? url.path
        #else
        return url.path
        #endif
    }

    private func compileAssets(_ catalogs: [URL], icon: String?, in parent: URL) async throws -> Output {
        let work = try freshDirectory(in: parent)
        let products = try freshDirectory(in: work)
        let partial = work.appendingPathComponent("partial.plist")
        let args = ["--compile", Self.nativePath(products), "--output-partial-info-plist", Self.nativePath(partial),
                    "--platform", destination.platform.toolchainPlatformDir, "--minimum-deployment-target", destination.minimumOS,
                    "--target-device", "iphone", "--target-device", "ipad"]
        let iconArgs = icon.map { ["--app-icon", $0] } ?? []
        try await run(.assets, args + iconArgs + catalogs.map(Self.nativePath))
        try ResourceOutput.requireDirectory(work)
        let partialData = try ResourceOutput.readRegularFile(partial)
        try ResourceOutput.requireDirectory(products)
        let children = try ResourceOutput.children(products)
        if !children.isEmpty {
            try ResourceOutput.requireFile(products.appendingPathComponent("Assets.car"))
        }
        let copies = try children.map { url in
            guard url.lastPathComponent == "Assets.car" || url.pathExtension.lowercased() == "png" else {
                throw StringError("Unexpected actool output at \(url.path).")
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
        let override = environment[key]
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
