import Foundation
#if canImport(RCodesign)
import RCodesign
#endif

public actor RCodesignSigner: Signer {

    public enum Error: LocalizedError {
        case badFilePath
        case rcodesignNotFound
        case rcodesignFailed(Int32, String)

        public var errorDescription: String? {
            switch self {
            case .badFilePath:
                return NSLocalizedString(
                    "signer_impl.error.bad_file_path", value: "A bad file path was provided", comment: ""
                )
            case .rcodesignNotFound:
                return "rcodesign.exe was not found (set XTOOL_RCODESIGN or IOS_ON_LINUX_RCODESIGN, or add rcodesign.exe to PATH)"
            case .rcodesignFailed(let code, let detail):
                return "rcodesign exited with status \(code): \(detail)"
            }
        }
    }

    public init() {}

    public func sign(
        app: URL,
        identity: SignerIdentity,
        entitlementMapping: [URL: Data],
        deep: Bool,
        progress: @escaping @Sendable (Double?) -> Void
    ) throws {
        progress(nil)
        guard app.isFileURL else { throw Error.badFilePath }
        let root = app.standardizedFileURL.pathComponents
        var entitlements: [String: Data] = [:]
        for (bundle, value) in entitlementMapping {
            let components = bundle.standardizedFileURL.pathComponents
            guard bundle.isFileURL, components.starts(with: root) else { throw Error.badFilePath }
            // RCodesign scopes entitlements by bundle-relative path: "" for the
            // app itself and e.g. "PlugIns/Widget.appex" for an extension. Compare
            // path components so a sibling such as App.app-copy cannot match App.app.
            let path = components.dropFirst(root.count).joined(separator: "/")
            guard entitlements[path] == nil else { throw Error.badFilePath }
            entitlements[path] = value
        }

        #if canImport(RCodesign)
        let signingIdentity: RCodesign.Identity
        switch identity {
        case .real(let certificate, let privateKey):
            signingIdentity = .certificate(certificateDER: try certificate.data(), privateKeyPEM: privateKey.data)
        case .adhoc:
            signingIdentity = .adHoc
        }
        try RCodesign.sign(at: app, identity: signingIdentity, options: .init(entitlements: entitlements, shallow: !deep))
        #else
        try signWithExternalRCodesign(app: app, identity: identity, entitlements: entitlements, deep: deep)
        #endif
    }

    public func analyze(executable: URL) throws -> Data? {
        #if canImport(RCodesign)
        return try RCodesign.entitlements(at: executable)
        #else
        let rcodesign = try Self.findRCodesign()
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: rcodesign)
        proc.arguments = ["extract", "--data", "entitlements", Self.hostPath(executable)]
        let outPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = FileHandle.nullDevice
        try proc.run()
        // Drain stdout before waitUntilExit() to avoid pipe-buffer deadlock on Windows.
        let data = outPipe.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        guard proc.terminationStatus == 0 else { return nil }
        return data.isEmpty ? nil : data
        #endif
    }

    #if !canImport(RCodesign)
    private static func hostPath(_ url: URL) -> String {
        #if os(Windows)
        return url.withUnsafeFileSystemRepresentation { $0.map { String(cString: $0) } } ?? url.path
        #else
        return url.path
        #endif
    }

    private static func findRCodesign() throws -> String {
        let env = ProcessInfo.processInfo.environment
        let fm = FileManager.default
        for key in ["XTOOL_RCODESIGN", "IOS_ON_LINUX_RCODESIGN", "RCODESIGN_BIN"] {
            if let explicit = env[key], !explicit.isEmpty, fm.fileExists(atPath: explicit) {
                return explicit
            }
        }
        let sep: Character = ";"
        let pathVal = env.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }?.value ?? ""
        let dirs = pathVal.split(separator: sep).map(String.init)
        for dir in dirs where !dir.isEmpty {
            for name in ["rcodesign.exe", "rcodesign"] {
                let cand = URL(fileURLWithPath: dir).appendingPathComponent(name).path
                if fm.fileExists(atPath: cand) {
                    return cand
                }
            }
        }
        throw Error.rcodesignNotFound
    }

    private func signWithExternalRCodesign(
        app: URL,
        identity: SignerIdentity,
        entitlements: [String: Data],
        deep: Bool
    ) throws {
        let rcodesign = try Self.findRCodesign()
        let fm = FileManager.default
        let tmpDir = fm.temporaryDirectory.appendingPathComponent("xtool-sign-\(UUID().uuidString)", isDirectory: true)
        try fm.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? fm.removeItem(at: tmpDir) }

        var args: [String] = ["sign"]
        if !deep {
            args.append("--shallow")
        }
        switch identity {
        case .adhoc:
            break
        case .real(let certificate, let privateKey):
            let certDER = try certificate.data()
            let certB64 = certDER.base64EncodedString(options: [.lineLength64Characters, .endLineWithLineFeed])
            let certPEM = "-----BEGIN CERTIFICATE-----\n\(certB64)\n-----END CERTIFICATE-----\n"
            let pemFile = tmpDir.appendingPathComponent("identity.pem")
            var combined = Data(certPEM.utf8)
            combined.append(Data("\n".utf8))
            combined.append(privateKey.data)
            try combined.write(to: pemFile)
            args.append(contentsOf: ["--pem-file", Self.hostPath(pemFile)])
        }

        for (idx, entry) in entitlements.sorted(by: { $0.key < $1.key }).enumerated() {
            let entFile = tmpDir.appendingPathComponent("entitlements-\(idx).plist")
            try entry.value.write(to: entFile)
            // rcodesign splits `--entitlements-xml-file` on the first `:` as `<scope>:<path>`.
            // Always provide an explicit scope (`@main` for the main bundle) so Windows drive
            // paths (`C:\...`) are never misparsed as scope `"C"` with path `"\..."`.
            let scope = entry.key.isEmpty ? "@main" : entry.key
            let argVal = "\(scope):\(Self.hostPath(entFile))"
            args.append(contentsOf: ["--entitlements-xml-file", argVal])
        }
        args.append(Self.hostPath(app))

        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: rcodesign)
        proc.arguments = args
        let errPipe = Pipe()
        proc.standardOutput = FileHandle.nullDevice
        proc.standardError = errPipe
        try proc.run()
        // Drain stderr before waitUntilExit() to avoid pipe-buffer deadlock on Windows.
        let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        if proc.terminationStatus != 0 {
            let detail = String(decoding: errData, as: UTF8.self)
            throw Error.rcodesignFailed(proc.terminationStatus, detail.trimmingCharacters(in: .whitespacesAndNewlines))
        }
    }
    #endif
}
