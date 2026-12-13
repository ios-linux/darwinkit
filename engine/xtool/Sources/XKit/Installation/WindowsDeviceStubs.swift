#if os(Windows)
import Foundation
import XUtils

public enum ConnectionType: String, Sendable, CustomStringConvertible {
    case usb
    case network

    public var description: String { rawValue }
}

public enum DeviceLookupMode: Sendable {
    case only(ConnectionType)
    case prefer(ConnectionType)
    case all
}

public struct ClientDevice: Sendable {
    public enum SearchMode: CaseIterable, Sendable {
        case usb
        case network
        case all
    }

    public let udid: String
    public let connectionType: ConnectionType
    public let deviceName: String

    public static func search(mode: SearchMode = .all) async throws -> AsyncStream<[ClientDevice]> {
        throw StringError(
            "Direct USB device communication is disabled in native Windows xtool builds (optional libimobiledevice plugin not loaded). Use `xtool dev build` and `x86sim` for simulator workflows."
        )
    }
}

public protocol IntegratedInstallerDelegate: AnyObject, Sendable {
    func setPresentedMessage(_ message: IntegratedInstaller.Message?)
    func installerDidUpdate(toStage stage: String, progress: Double?)
    func confirmRevocation(of certificates: [DeveloperServicesCertificate]) async -> Bool
}

extension IntegratedInstallerDelegate {
    public func confirmRevocation(of certificates: [DeveloperServicesCertificate]) async -> Bool {
        true
    }
}

public actor IntegratedInstaller {
    public enum Error: LocalizedError {
        case unsupportedOnWindows
        public var errorDescription: String? {
            "Direct USB device installation requires the optional Windows libimobiledevice plugin; use `xtool dev build` + `x86sim` for iOS Simulator workflows."
        }
    }

    public enum Message: Sendable {
        case pairDevice
        case unlockDevice
    }

    public weak var delegate: IntegratedInstallerDelegate?

    public init(auth: DeveloperAPIAuthData, delegate: IntegratedInstallerDelegate) {
        self.delegate = delegate
    }

    public func install(
        app: URL,
        udid: String,
        lookupMode: DeviceLookupMode = .all,
        configureDevice: Bool = false
    ) async throws {
        throw Error.unsupportedOnWindows
    }
}
#endif
