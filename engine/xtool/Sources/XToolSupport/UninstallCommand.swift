import XUtils
import Foundation
import XKit
#if canImport(SwiftyMobileDevice)
import SwiftyMobileDevice
#endif
import ArgumentParser

struct UninstallCommand: AsyncParsableCommand {
    static let configuration = CommandConfiguration(
        commandName: "uninstall",
        abstract: "Uninstall an installed app"
    )

    @OptionGroup var connectionOptions: ConnectionOptions

    @Argument(
        help: "The app to uninstall"
    ) var bundleID: String

    func run() async throws {
        #if os(Windows)
        throw StringError("Direct USB device uninstall requires the optional Windows libimobiledevice plugin.")
        #else
        let client = try await connectionOptions.client()
        let installProxy = try InstallationProxyClient(device: client.device, label: "xtool-inst")
        do {
            try await installProxy.uninstall(
                bundleID: bundleID,
                progress: { _ in }
            )
        } catch {
            d.out.print("Failed: \(error)")
            return
        }
        d.out.print("Success!")
        #endif
    }
}
