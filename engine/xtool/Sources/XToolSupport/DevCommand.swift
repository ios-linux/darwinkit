import XCLIUtils
import Foundation
import ArgumentParser
import PackLib
import XKit
import Dependencies
import XUtils

struct PackOperation {
    struct BuildOptions: ParsableArguments {
        @Option(
            name: .shortAndLong,
            help: "Build with configuration"
        ) var configuration: BuildConfiguration = .debug

        @Flag(
            name: .long,
            help: "Enable Swift 6 explicit module builds (and relocatable CAS when DARWINKIT_SWIFT_CAS_DIR is set)"
        ) var explicitModules = false

        @Option(
            name: .long,
            help: "Optional local private directory for relocatable Swift/LLVM CAS (never uploaded or redistributed)"
        ) var casDir: String?

        @Flag(
            name: .long,
            help: "Inject implicit-dynamic and private-imports flags for sub-1.5s live hot-reload"
        ) var hotReload = false

        init() {}

        init(
            configuration: BuildConfiguration,
            explicitModules: Bool = false,
            casDir: String? = nil,
            hotReload: Bool = false
        ) {
            self.configuration = configuration
            self.explicitModules = explicitModules
            self.casDir = casDir
            self.hotReload = hotReload
        }
    }

    static let defaultTriple = "arm64-apple-ios"

    var triple: String?
    var buildOptions = BuildOptions(configuration: .debug)
    var xcode = false
    var receiptPath: String?
    var frameworkOnly = false

    @discardableResult
    func run() async throws -> URL {
        // TODO: support running inside a child directory

        let configPath = URL(fileURLWithPath: "xtool.yml")
        let explicitSchema: PackSchema?
        if FileManager.default.fileExists(atPath: configPath.nativeFileSystemPath) {
            explicitSchema = try await PackSchema(url: configPath)
        } else {
            explicitSchema = nil
        }

        if let explicitSchema, explicitSchema.version == .v2 {
            try await EnsureSDKOperation(quiet: true).run()
            if xcode {
                if let project = explicitSchema.host?.project {
                    return URL(fileURLWithPath: project)
                }
                throw Console.Error("xtool.yml (v2) has no 'host.project' to open.")
            }
            return try await OriginalHostBuildOperation(
                schema: explicitSchema,
                triple: triple ?? Self.defaultTriple,
                configuration: buildOptions.configuration,
                receiptPath: receiptPath,
                frameworkOnly: frameworkOnly,
                explicitModules: buildOptions.explicitModules ? true : nil,
                casDirectory: buildOptions.casDir,
                hotReload: buildOptions.hotReload ? true : nil
            ).run()
        }

        let contents = try FileManager.default.contentsOfDirectory(atPath: ".")
        guard contents.contains("Package.swift")
            || contents.contains(where: { $0.hasPrefix("Package@") && $0.hasSuffix(".swift") })
            else {
            throw Console.Error("Could not find Package.swift in this directory.")
        }

        try await EnsureSDKOperation(quiet: true).run()

        d.out.print("Planning...")

        let schema: PackSchema
        if let explicitSchema {
            schema = explicitSchema
        } else {
            schema = .default
            d.out.print("""
            warning: Could not locate configuration file '\(configPath.nativeFileSystemPath)'. Using default \
            configuration with 'com.example' organization ID.
            """)
        }

        await LSPConfig.tryEnsure(using: schema)

        let buildSettings = try await BuildSettings(
            configuration: buildOptions.configuration,
            triple: triple ?? Self.defaultTriple,
            options: [],
            explicitModules: buildOptions.explicitModules ? true : nil,
            casDirectory: buildOptions.casDir,
            hotReload: buildOptions.hotReload ? true : nil
        )

        let planner = Planner(
            buildSettings: buildSettings,
            schema: schema
        )
        let plan = try await planner.createPlan()

        if xcode {
            return try await XcodePacker(plan: plan).createProject()
        }

        let packer = Packer(
            buildSettings: buildSettings,
            plan: plan
        )
        let bundle = try await packer.pack()

        let isSimulator = Packer.isSimulator(triple: buildSettings.triple)
        var mapping: [URL: Data] = [:]
        for product in plan.allProducts {
            let productDir = product.directory(inApp: bundle)
            let entitlementsURL = product.entitlementsPath.map { URL(fileURLWithPath: $0) }
            if isSimulator,
               entitlementsURL == nil,
               product.hasExplicitEntitlementsSection,
               let embedded = BundleAssembler.extractMachOEntitlementsSection(
                   from: productDir.appendingPathComponent(product.product)
               ) {
                mapping[productDir] = embedded
                continue
            }
            if let entitlements = try BundleAssembler.resolveEntitlementsData(
                entitlementsURL: entitlementsURL,
                isSimulator: isSimulator,
                bundleID: product.bundleID
            ) {
                mapping[productDir] = entitlements
            }
        }
        if isSimulator || !mapping.isEmpty {
            d.out.print("Applying entitlements...")
            try await d.signer.sign(
                app: bundle,
                identity: .adhoc,
                entitlementMapping: mapping,
                deep: true,
                progress: { _ in }
            )
        }

        return bundle
    }
}

struct DevXcodeCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "generate-xcode-project",
        abstract: "Generate Xcode project"
    )

    func run() async throws {
        let result = try await PackOperation(xcode: true).run()
        d.out.print("Wrote to \(result.nativeFileSystemPath)")
    }
}

struct DevBuildCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "build",
        abstract: "Build app with SwiftPM",
        discussion: """
        This command builds the SwiftPM-based iOS app in the current directory
        """
    )

    @OptionGroup var packOptions: PackOperation.BuildOptions

    @Flag(
        name: .shortAndLong,
        help: "Codesign the built app",
    ) var sign = false

    @Flag(
        name: .shortAndLong,
        help: "Output a .ipa file instead of a .app"
    ) var ipa = false

    @Flag(
        name: .long,
        help: "Output a .dmg disk image instead of a .app (macOS bundles)"
    ) var dmg = false

    @Option(
        help: ArgumentHelp(
            "Custom target triple to build for",
            discussion: "Defaults to '\(PackOperation.defaultTriple)'"
        )
    ) var triple: String?

    @Option(
        name: .long,
        help: "Write sanitized JSON build receipt to this path (xtool.yml v2)"
    ) var receipt: String?

    @Flag(
        name: .long,
        help: "Stop after producing the KMP/Kotlin framework (xtool.yml v2)"
    ) var frameworkOnly = false

    @Option(
        name: .long,
        help: "DER or PEM signing certificate for non-interactive CI signing"
    ) var signingCert: String?

    @Option(
        name: .long,
        help: "PEM private key for non-interactive CI signing"
    ) var signingKey: String?

    @Option(
        name: .long,
        help: "Provisioning profile (.mobileprovision) to embed during non-interactive signing"
    ) var provisioningProfile: String?

    @Option(
        name: .long,
        help: "Optional XML entitlements plist for non-interactive signing"
    ) var signingEntitlements: String?

    package static func parseArguments(_ arguments: [String]) throws -> Self {
        try Self.parse(arguments)
    }

    func run() async throws {
        if frameworkOnly && (ipa || dmg) {
            throw Console.Error("`--framework-only` cannot be combined with `--ipa` or `--dmg`.")
        }
        if ipa && dmg {
            throw Console.Error("`--ipa` cannot be combined with `--dmg`.")
        }

        let offlineSigning = try OfflineSigningOptions.resolve(
            sign: sign,
            certPath: signingCert,
            keyPath: signingKey,
            provisioningProfilePath: provisioningProfile,
            entitlementsPath: signingEntitlements
        )
        if frameworkOnly && (sign || offlineSigning != nil) {
            throw Console.Error("`--framework-only` cannot be combined with signing options.")
        }

        let signingAuthToken: AuthToken?
        if sign {
            guard let token = try AuthToken.savedIfPresent() else {
                throw Console.Error("`build --sign` requires logging in with `xtool auth`")
            }
            signingAuthToken = token
        } else {
            signingAuthToken = nil
        }

        let workingDir = URL(
            fileURLWithPath: FileManager.default.currentDirectoryPath,
            isDirectory: true
        )
        let hasXToolManifest = FileManager.default.fileExists(
            atPath: workingDir.appendingPathComponent("xtool.yml").nativeFileSystemPath
        )
        let hasSwiftPackage = FileManager.default.fileExists(
            atPath: workingDir.appendingPathComponent("Package.swift").nativeFileSystemPath
        )
        let url: URL
        if !hasXToolManifest,
           !hasSwiftPackage,
           let tauriConfigURL = TauriBundler.findConfig(in: workingDir),
           (dmg || (triple?.contains("darwin") ?? false))
        {
            let tauriConfig = try TauriConfig.load(from: tauriConfigURL)
            let resolvedTriple = triple ?? "aarch64-apple-darwin"
            let bundleResult = try TauriBundler().bundle(
                config: tauriConfig,
                options: .init(
                    targetTriple: resolvedTriple,
                    configuration: packOptions.configuration.rawValue
                )
            )
            url = bundleResult.appBundleURL
        } else {
            url = try await PackOperation(
                triple: triple,
                buildOptions: packOptions,
                receiptPath: receipt,
                frameworkOnly: frameworkOnly
            ).run()
        }

        if let signingAuthToken {
            try await signWithAuthToken(signingAuthToken, appURL: url)
        } else if let offlineSigning {
            try await offlineSigning.sign(app: url, workingDir: workingDir)
        }

        let finalURL: URL
        if ipa {
            finalURL = try await Self.packageIPA(from: url)
        } else if dmg {
            let dmgURL = url.deletingPathExtension().appendingPathExtension("dmg")
            finalURL = try await DMGPackager().package(sourceBundleURL: url, outputDMGURL: dmgURL)
        } else {
            finalURL = url
        }
        d.out.print("Wrote to \(finalURL.nativeFileSystemPath)")
    }

    private func signWithAuthToken(_ token: AuthToken, appURL: URL) async throws {
        let installDelegate = XToolInstallerDelegate()
        let installer = IntegratedInstaller(
            auth: token.authData(),
            delegate: installDelegate
        )
        do {
            defer { d.out.print() }
            try await installer.signInPlace(app: appURL)
        } catch let error as CancellationError {
            throw error
        } catch {
            d.out.print("Error: \(error)")
            throw ExitCode.failure
        }
    }

    /// Stages `<App>.app` into a `Payload/` temporary directory by copying (so a packaging
    /// error never destroys the built `.app` and cross-drive `C:\ <-> D:\` workspaces succeed),
    /// compresses it into an `.ipa`, and moves the resulting `.ipa` next to the `.app` with a
    /// cross-volume copy+remove fallback.
    package static func packageIPA(from url: URL) async throws -> URL {
        @Dependency(\.zipCompressor) var compressor
        let fm = FileManager.default
        let finalURL = url.deletingPathExtension().appendingPathExtension("ipa")
        let tmpDir = try TemporaryDirectory(name: "Payload")
        let payloadDir = tmpDir.url
        let stagedAppURL = payloadDir.appendingPathComponent(url.lastPathComponent)
        try await fm.copyItem(at: url, to: stagedAppURL, preserveOwner: false)
        let ipaURL = try await compressor.compress(directory: payloadDir) { progress in
            if let progress {
                let percent = Int(progress * 100)
                d.out.print("\rPackaging... \(percent)%", terminator: "")
            } else {
                d.out.print("\rPackaging...", terminator: "")
            }
        }
        d.out.print()
        try moveFileReplacing(from: ipaURL, to: finalURL)
        return finalURL
    }

    private static func moveFileReplacing(from source: URL, to destination: URL) throws {
        let fm = FileManager.default
        if fm.fileExists(atPath: destination.nativeFileSystemPath) {
            try fm.removeItem(at: destination)
        }
        do {
            try fm.moveItem(at: source, to: destination)
        } catch {
            // Cross-volume moves (e.g., C:\ <-> D:\ on Windows or /tmp <-> workspace on Linux)
            // fail rename/MoveFileExW; copy into place and remove the temporary archive.
            try fm.copyItem(at: source, to: destination)
            try? fm.removeItem(at: source)
        }
    }
}

struct DevRunCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "run",
        abstract: "Build and run app with SwiftPM",
        discussion: """
        This command deploys the SwiftPM-based iOS app in the current directory
        """
    )

    @OptionGroup var packOptions: PackOperation.BuildOptions

    #if os(macOS)
    @Flag(
        name: .shortAndLong,
        help: "Target the iOS Simulator"
    ) var simulator = false

    var triple: String? {
        if simulator {
            #if arch(arm64)
            return "arm64-apple-ios-simulator"
            #elseif arch(x86_64)
            return "x86_64-apple-ios-simulator"
            #else
            #error("Unsupported architecture")
            #endif
        }
        return nil
    }
    #else
    var triple: String? { nil }
    #endif

    @OptionGroup var connectionOptions: ConnectionOptions

    func run() async throws {
        let output = try await PackOperation(triple: triple, buildOptions: packOptions).run()

        #if os(macOS)
        if simulator {
            try await SimInstallOperation(path: output).run()
            return
        }
        #endif

        let token = try AuthToken.saved()

        let client = try await connectionOptions.client()
        d.out.print("Installing to device: \(client.deviceName) (udid: \(client.udid))")

        let installDelegate = XToolInstallerDelegate()
        let installer = IntegratedInstaller(
            auth: token.authData(),
            delegate: installDelegate
        )

        defer { d.out.print() }

        do {
            try await installer.install(
                app: output,
                udid: client.udid,
                lookupMode: .only(client.connectionType),
                configureDevice: false,
            )
        } catch let error as CancellationError {
            throw error
        } catch {
            d.out.print("\nError: \(error)")
            throw ExitCode.failure
        }
    }
}

struct DevCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "dev",
        abstract: "Build and run an xtool SwiftPM project",
        subcommands: [
            DevXcodeCommand.self,
            DevBuildCommand.self,
            DevRunCommand.self,
            DevBSPCommand.self,
        ],
        defaultSubcommand: DevRunCommand.self
    )
}

extension BuildConfiguration: ExpressibleByArgument {}

#if os(macOS)
import Subprocess

struct SimInstallOperation {
    var path: URL

    // TODO: allow customizing this
    var simulator = "booted"

    func run() async throws {
        try await Subprocess.run(
            .path("/usr/bin/xcrun"),
            arguments: ["simctl", "install", simulator, path.nativeFileSystemPath],
            output: .discarded
        )
        .checkSuccess()
        d.out.print("Installed to simulator")
    }
}
#endif
