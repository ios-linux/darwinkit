import Crypto
import Foundation
import Testing
@testable import XKit
import XToolSupport

struct SyntheticIPAContracts {
    private static let team = "SYNTH00001"
    private static let bundle = "org.example.qualification.device-release"

    private func workDirectory() throws -> URL {
        let path = try #require(ProcessInfo.processInfo.environment["XTOOL_SYNTHETIC_WORK"])
        return URL(fileURLWithPath: path, isDirectory: true).standardizedFileURL
    }

    @Test func profileSigningAndIPA() async throws {
        let work = try workDirectory()
        let app = work.appendingPathComponent("DeviceReleaseProbe.app", isDirectory: true)
        let profileData = try Data(contentsOf: work.appendingPathComponent("synthetic.mobileprovision"))
        let certificate = try XKit.Certificate(contentsOf: work.appendingPathComponent("code-cert.der"))
        let privateKey = try PrivateKey(data: Data(contentsOf: work.appendingPathComponent("code-cert.key")))
        let profile = try Mobileprovision(data: profileData)
        let digest = try profile.digest()
        let explicit = try Data(contentsOf: work.appendingPathComponent("expected-entitlements.plist"))
        let requested = try PropertyListDecoder().decode(Entitlements.self, from: explicit)
        let decodedNames = try requested.entitlements().map { type(of: $0).identifier }
        let now = Date()

        try #require(digest.name == "Synthetic Qualification Development")
        try #require(UUID(uuidString: digest.uuid) != nil)
        try #require(digest.teamIdentifiers.map(\.rawValue) == [Self.team])
        try #require(digest.creationDate <= now && now < digest.expirationDate)
        try #require(digest.devices == [String(repeating: "0", count: 40)])
        try #require(digest.certificates.count == 1)
        let profileCertData = try digest.certificates[0].data()
        let expectedCertData = try certificate.data()
        try #require(profileCertData == expectedCertData)
        let certTeamID = try certificate.teamID()
        try #require(certTeamID == Self.team)
        try #require(Set(decodedNames) == [
            "application-identifier", "com.apple.developer.team-identifier",
            "get-task-allow", "keychain-access-groups"
        ])
        try requireSameEntitlements(explicit, PropertyListEncoder().encode(digest.entitlements))
        #expect(throws: Mobileprovision.Error.self) {
            _ = try Mobileprovision(data: Data("not CMS".utf8))
        }
        try profile.data().write(to: app.appendingPathComponent("embedded.mobileprovision"))

        let signer = RCodesignSigner()
        try await signer.sign(
            app: app,
            identity: .real(certificate, privateKey),
            entitlementMapping: [app: explicit],
            deep: true,
            progress: { _ in }
        )
        let extracted = try await signer.analyze(executable: app.appendingPathComponent("DeviceReleaseProbe"))
        try requireSameEntitlements(explicit, #require(extracted))

        // Use the same XToolSupport compressor as DevBuildCommand and IPAUploader.
        let payload = work.appendingPathComponent("Payload", isDirectory: true)
        try FileManager.default.createDirectory(at: payload, withIntermediateDirectories: false)
        try FileManager.default.copyItem(at: app, to: payload.appendingPathComponent(app.lastPathComponent))
        let archive = try await ZIPCompressor.liveValue.compress(directory: payload, progress: { _ in })
        try FileManager.default.moveItem(at: archive, to: work.appendingPathComponent("synthetic-device.ipa"))
        try Data("passed\n".utf8).write(to: work.appendingPathComponent("xkit-contracts-passed"))
    }

    private func requireSameEntitlements(_ expected: Data, _ observed: Data) throws {
        let lhsObj = try PropertyListSerialization.propertyList(from: expected, format: nil)
        let rhsObj = try PropertyListSerialization.propertyList(from: observed, format: nil)
        let lhs = try #require(lhsObj as? NSDictionary)
        let rhs = try #require(rhsObj as? NSDictionary)
        try #require(lhs == rhs)
    }

    @Test func syntheticASCJWT() async throws {
        let work = try workDirectory()
        let pem = try String(contentsOf: work.appendingPathComponent("asc-synthetic.key"), encoding: .utf8)
        let issuer = "00000000-0000-0000-0000-000000000000"
        let generator = ASCJWTGenerator(key: ASCKey(id: "SYNTHKEY01", issuerID: issuer, pem: pem))
        let jwt = try await generator.generate()
        let second = try await generator.generate()
        try #require(second == jwt)
        let parts = jwt.split(separator: ".").map(String.init)
        try #require(parts.count == 3)

        func decode(_ segment: String) throws -> Data {
            let base64 = segment.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
            let padding = String(repeating: "=", count: (4 - base64.count % 4) % 4)
            return try #require(Data(base64Encoded: base64 + padding))
        }

        let headerData = try decode(parts[0])
        let claimsData = try decode(parts[1])
        let headerObj = try JSONSerialization.jsonObject(with: headerData)
        let claimsObj = try JSONSerialization.jsonObject(with: claimsData)
        let header = try #require(headerObj as? [String: String])
        let claims = try #require(claimsObj as? [String: Any])
        try #require(header == ["alg": "ES256", "typ": "JWT", "kid": "SYNTHKEY01"])
        try #require(claims["aud"] as? String == "appstoreconnect-v1")
        try #require(claims["iss"] as? String == issuer)
        let iat = try #require(claims["iat"] as? Double)
        let exp = try #require(claims["exp"] as? Double)
        try #require(abs(iat - Date().timeIntervalSince1970) < 60)
        try #require(abs((exp - iat) - 900) < 1)
        let key = try P256.Signing.PrivateKey(pemRepresentation: pem)
        let signature = try P256.Signing.ECDSASignature(rawRepresentation: decode(parts[2]))
        let message = Data((parts[0] + "." + parts[1]).utf8)
        // Keep raw key material and JWTs out of Testing's expression diagnostics.
        let isValid = key.publicKey.isValidSignature(signature, for: message)
        try #require(isValid)
        try Data("passed\n".utf8).write(to: work.appendingPathComponent("synthetic-jwt-passed"))
    }
}
