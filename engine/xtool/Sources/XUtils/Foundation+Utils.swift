import Foundation
#if canImport(Subprocess)
import Subprocess
#endif

extension Data {
    // AsyncBytes is Darwin-only :/

    package init(reading fileHandle: FileHandle) async throws {
        #if canImport(Darwin)
        self = try await fileHandle.bytes.reduce(into: Data()) { $0.append($1) }
        #else
        self = try fileHandle.readToEnd() ?? Data()
        #endif
    }

    package init(reading file: URL) async throws {
        #if canImport(Darwin)
        self = try await file.resourceBytes.reduce(into: Data()) { $0.append($1) }
        #else
        try self.init(contentsOf: file)
        #endif
    }
}

extension FileManager {
    /// Like `copyItem(at:to:)` but allows opting out of preserving the owner
    package func copyItem(
        at srcURL: URL,
        to dstURL: URL,
        preserveOwner: Bool,
    ) async throws {
        // why this is needed: https://github.com/xtool-org/xtool/issues/254

        #if canImport(Subprocess) && !os(Windows)
        if !preserveOwner {
            #if os(Linux)
            // Prefer copy-on-write reflinks on btrfs/XFS (#527), falling back to plain `cp -R` on non-GNU cp.
            let reflinkResult = try await Subprocess.run(
                .name("cp"),
                arguments: ["-R", "--reflink=auto", "--", srcURL.nativeFileSystemPath, dstURL.nativeFileSystemPath],
                output: .discarded,
                error: .string(limit: .max, encoding: UTF8.self),
            )
            if reflinkResult.terminationStatus.isSuccess {
                return
            }
            #endif
            let result = try await Subprocess.run(
                .name("cp"),
                arguments: ["-R", srcURL.nativeFileSystemPath, dstURL.nativeFileSystemPath],
                output: .discarded,
                error: .string(limit: .max, encoding: UTF8.self),
            )
            do {
                try result.checkSuccess()
            } catch {
                d.out.print("Error copying \(srcURL.nativeFileSystemPath) to \(dstURL.nativeFileSystemPath): \(result.standardError)")
                throw error
            }
            return
        }
        #endif

        try self.copyItem(at: srcURL, to: dstURL)
    }
}

extension URL {
    /// Returns the native OS filesystem path (`C:\...` on Windows via `withUnsafeFileSystemRepresentation`,
    /// POSIX path on Linux/macOS), avoiding Foundation's `/C:/...` URI path on Windows.
    public var nativeFileSystemPath: String {
        #if os(Windows)
        if let fsPath = withUnsafeFileSystemRepresentation({ $0.map { String(cString: $0) } }),
           !fsPath.isEmpty {
            return fsPath
        }
        let raw = path
        if raw.count >= 3,
           raw.first == "/",
           raw[raw.index(after: raw.startIndex)].isLetter,
           raw[raw.index(raw.startIndex, offsetBy: 2)] == ":" {
            return String(raw.dropFirst()).replacingOccurrences(of: "/", with: "\\")
        }
        return raw
        #else
        return path
        #endif
    }
}

package func stderrPrint(_ message: String, terminator: String = "\n") {
    try? FileHandle.standardError.write(contentsOf: Data("\(message)\(terminator)".utf8))
}
