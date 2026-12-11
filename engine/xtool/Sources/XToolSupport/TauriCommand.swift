import ArgumentParser
import Foundation
import PackLib
import XCLIUtils
import XUtils

/// Tauri desktop packaging commands (`xtool tauri bundle ...`).
struct TauriCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "tauri",
        abstract: "Assemble and package Tauri macOS .app and .dmg bundles on Linux or macOS",
        subcommands: [
            TauriBundleCommand.self,
        ],
        defaultSubcommand: TauriBundleCommand.self
    )
}

/// Assembles a LaunchServices-valid macOS `.app` bundle from a Tauri v1/v2 project
/// (`tauri.conf.json` + optional `tauri.macos.conf.json`) and a cross-compiled Cargo binary,
/// with optional code signing (`xtool sign`) and zero-root `.dmg` creation (`xtool dmg`).
struct TauriBundleCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "bundle",
        abstract: "Assemble a macOS .app (and optional signed .dmg) from a Tauri project"
    )

    @Argument(help: "Path to the Tauri project directory, src-tauri/, or tauri.conf.json (defaults to '.')")
    var projectPath: String = "."

    @Option(name: .shortAndLong, help: "Additional Tauri JSON override config file (repeatable)")
    var config: [String] = []

    @Option(name: .long, help: "Path to the cross-compiled macOS Mach-O executable")
    var binary: String?

    @Option(name: .long, help: "Target triple used for binary lookup and externalBin sidecars")
    var target: String = "aarch64-apple-darwin"

    @Option(name: .shortAndLong, help: "Cargo build profile used when auto-discovering the binary (debug or release)")
    var configuration: String = "release"

    @Option(name: .shortAndLong, help: "Output directory for the assembled .app and optional .dmg")
    var output: String?

    @Flag(name: .long, help: "Also package the assembled .app into a zero-root .dmg disk image")
    var dmg = false

    @Option(name: .long, help: "Custom volume name for the .dmg (defaults to productName)")
    var volumeName: String?

    @Flag(name: .long, help: "Omit the /Applications symlink inside the .dmg")
    var noApplicationsSymlink = false

    @Flag(name: .long, help: "Apply an ad-hoc code signature to the assembled .app (and .dmg if requested)")
    var adhoc = false

    @Option(name: .long, help: "DER or PEM signing certificate")
    var signingCert: String?

    @Option(name: .long, help: "PEM private key for signing")
    var signingKey: String?

    @Option(name: .long, help: "PKCS#12 (.p12) signing identity file (requires rcodesign CLI)")
    var p12: String?

    @Option(name: .long, help: "Password for the PKCS#12 file")
    var p12Password: String?

    @Option(name: .long, help: "Environment variable containing the PKCS#12 password")
    var p12PasswordEnv: String?

    @Option(name: .long, help: "Override XML entitlements plist (defaults to bundle.macOS.entitlements if configured)")
    var entitlements: String?

    @Flag(name: .long, help: "Enable macOS Hardened Runtime (CS_RUNTIME) when signing")
    var hardenedRuntime = false

    @Flag(name: .long, help: "Request a secure timestamp from Apple's TSA when signing")
    var timestamp = false

    @Option(name: .long, help: "Custom RFC 3161 timestamp server URL")
    var timestampURL: String?

    @Flag(name: .long, help: "Verify code signatures after signing")
    var verify = false

    func run() async throws {
        let workingDir = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
        let projectURL = Self.resolvePath(projectPath, relativeTo: workingDir)
        let overrideURLs = config.map { Self.resolvePath($0, relativeTo: workingDir) }

        let tauriConfig = try TauriConfig.load(from: projectURL, overrideConfigURLs: overrideURLs)
        let binaryURL = binary.map { Self.resolvePath($0, relativeTo: workingDir) }
        let outputDirURL = output.map { Self.resolvePath($0, relativeTo: workingDir) }

        let result = try TauriBundler().bundle(
            config: tauriConfig,
            options: .init(
                targetTriple: target,
                configuration: configuration,
                binaryURL: binaryURL,
                outputDirectory: outputDirURL
            )
        )
        d.out.print("Assembled \(result.appBundleURL.path)")

        let shouldSign = adhoc
            || signingCert != nil
            || signingKey != nil
            || p12 != nil
            || hardenedRuntime
            || timestamp
            || timestampURL != nil

        let resolvedEntitlements = entitlements
            .map { Self.resolvePath($0, relativeTo: workingDir).path }
            ?? result.entitlementsURL?.path

        if shouldSign {
            let effectiveHardenedRuntime = hardenedRuntime
                || (p12 != nil && tauriConfig.macOS.hardenedRuntime)
            try await SignCommand.runSigning(
                targetURL: result.appBundleURL,
                workingDir: workingDir,
                adhoc: adhoc,
                signingCert: signingCert,
                signingKey: signingKey,
                p12: p12,
                p12Password: p12Password,
                p12PasswordEnv: p12PasswordEnv,
                entitlements: resolvedEntitlements,
                hardenedRuntime: effectiveHardenedRuntime,
                timestamp: timestamp,
                timestampURL: timestampURL,
                shallow: false,
                verify: verify
            )
        }

        if dmg {
            let dmgURL = result.appBundleURL
                .deletingPathExtension()
                .appendingPathExtension("dmg")
            let resolvedVolumeName = volumeName ?? tauriConfig.productName
            let packagedDMG = try await DMGPackager().package(
                sourceBundleURL: result.appBundleURL,
                outputDMGURL: dmgURL,
                options: .init(
                    volumeName: resolvedVolumeName,
                    includeApplicationsSymlink: !noApplicationsSymlink
                )
            )
            d.out.print("Wrote to \(packagedDMG.path)")

            if shouldSign {
                try await SignCommand.runSigning(
                    targetURL: packagedDMG,
                    workingDir: workingDir,
                    adhoc: adhoc,
                    signingCert: signingCert,
                    signingKey: signingKey,
                    p12: p12,
                    p12Password: p12Password,
                    p12PasswordEnv: p12PasswordEnv,
                    entitlements: nil,
                    hardenedRuntime: false,
                    timestamp: timestamp,
                    timestampURL: timestampURL,
                    shallow: false,
                    verify: verify
                )
            }
        }
    }

    private static func resolvePath(_ raw: String, relativeTo base: URL) -> URL {
        if raw.hasPrefix("/") {
            return URL(fileURLWithPath: raw).standardizedFileURL
        }
        return base.appendingPathComponent(raw).standardizedFileURL
    }
}
