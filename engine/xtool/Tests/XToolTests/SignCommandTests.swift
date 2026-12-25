import Dependencies
import Foundation
import Testing
@testable import PackLib
@testable import XKit
@testable import XToolSupport
import XUtils

private actor RecordingSigner: Signer {
    struct Call: Sendable {
        let app: URL
        let isAdhoc: Bool
        let entitlementMapping: [URL: Data]
        let deep: Bool
    }

    private var recorded: [Call] = []

    func calls() -> [Call] {
        recorded
    }

    func sign(
        app: URL,
        identity: SignerIdentity,
        entitlementMapping: [URL: Data],
        deep: Bool,
        progress: @escaping @Sendable (Double?) -> Void
    ) async throws {
        let isAdhoc: Bool = switch identity {
        case .adhoc: true
        case .real: false
        }
        recorded.append(Call(app: app, isAdhoc: isAdhoc, entitlementMapping: entitlementMapping, deep: deep))
        progress(1.0)
    }

    func analyze(executable: URL) async throws -> Data? { nil }
}

@Suite("SignCommand & OfflineSigning")
struct SignCommandTests {
    @Test func adhocSigningWithEntitlementsReachesEmbeddedSigner() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-sign-adhoc-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let appURL = root.appendingPathComponent("Sample.app", isDirectory: true)
        try FileManager.default.createDirectory(at: appURL, withIntermediateDirectories: true)
        let entURL = root.appendingPathComponent("ent.plist")
        let entData = Data("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict/></plist>\n".utf8)
        try entData.write(to: entURL)

        let recorder = RecordingSigner()
        try await withDependencies {
            $0.signer = recorder
            $0.out.write = { _, _, _ in }
        } operation: {
            try await SignCommand.runSigning(
                targetURL: appURL,
                workingDir: root,
                adhoc: true,
                entitlements: "ent.plist",
                shallow: true,
                verify: false
            )
        }

        let calls = await recorder.calls()
        let call = try #require(calls.first)
        #expect(calls.count == 1)
        #expect(call.isAdhoc)
        #expect(call.deep == false)
        #expect(call.entitlementMapping[appURL] == entData)
    }

    @Test func embeddedProvisioningProfilePathMatchesBundlePlatform() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-profile-dest-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let macApp = root.appendingPathComponent("Desktop.app", isDirectory: true)
        try FileManager.default.createDirectory(
            at: macApp.appendingPathComponent("Contents", isDirectory: true),
            withIntermediateDirectories: true
        )
        try Data("<plist/>".utf8).write(to: macApp.appendingPathComponent("Contents/Info.plist"))
        #expect(
            OfflineSigningOptions.embeddedProvisioningProfileURL(for: macApp).path
                .hasSuffix("Desktop.app/Contents/embedded.provisionprofile")
        )

        let iosApp = root.appendingPathComponent("Mobile.app", isDirectory: true)
        try FileManager.default.createDirectory(at: iosApp, withIntermediateDirectories: true)
        try Data("<plist/>".utf8).write(to: iosApp.appendingPathComponent("Info.plist"))
        #expect(
            OfflineSigningOptions.embeddedProvisioningProfileURL(for: iosApp).path
                .hasSuffix("Mobile.app/embedded.mobileprovision")
        )
    }

    @Test func externalRCodesignArgumentsForwardShallowFlag() {
        let work = URL(fileURLWithPath: "/tmp/work", isDirectory: true)
        let target = URL(fileURLWithPath: "/tmp/work/App.app", isDirectory: true)
        let args = SignCommand.buildExternalRCodesignArguments(
            targetURL: target,
            workingDir: work,
            p12Path: "cert.p12",
            p12Password: "pw",
            certPath: nil,
            keyPath: nil,
            entitlementsPath: nil,
            hardenedRuntime: true,
            timestamp: false,
            timestampURL: nil,
            shallow: true
        )
        #expect(args.contains("--shallow"))
        #expect(args.contains("--code-signature-flags"))
    }

    @Test func nativeFileSystemPathAndFilePathRoundTrip() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("xtool-native-path-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let file = root.appendingPathComponent("probe.bin")
        try Data([1, 2, 3, 4]).write(to: file)
        let native = file.nativeFileSystemPath
        #if os(Windows)
        #expect(!native.hasPrefix("/"))
        #else
        #expect(native == file.path)
        #endif
        let fp = try #require(FilePath(file))
        #expect(fp.string == native)
        try ResourceOutput.requireDirectory(root)
        try ResourceOutput.requireFile(file)
        #expect(try ResourceOutput.readRegularFile(file) == Data([1, 2, 3, 4]))
    }
}
