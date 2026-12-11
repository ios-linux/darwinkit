import Foundation
import XUtils
#if canImport(Darwin)
import Darwin
#else
import Glibc
#endif

package enum ResourceOutput {
    private static func metadata(_ url: URL) throws -> stat {
        var result = stat()
        guard lstat(url.path, &result) == 0 else {
            throw StringError("Cannot inspect required output at \(url.path).")
        }
        return result
    }

    package static func requireFile(_ url: URL) throws {
        let entry = try metadata(url)
        guard entry.st_mode & mode_t(S_IFMT) == mode_t(S_IFREG), entry.st_size > 0 else {
            throw StringError("Expected a nonempty regular file at \(url.path).")
        }
    }

    package static func readRegularFile(_ url: URL) throws -> Data {
        let fd = open(url.path, O_RDONLY | O_NOFOLLOW)
        guard fd >= 0 else {
            throw StringError("Cannot open required regular file at \(url.path).")
        }
        var entry = stat()
        guard fstat(fd, &entry) == 0,
              entry.st_mode & mode_t(S_IFMT) == mode_t(S_IFREG),
              entry.st_size > 0 else {
            close(fd)
            throw StringError("Expected a nonempty regular file at \(url.path).")
        }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        guard let data = try handle.readToEnd(), !data.isEmpty else {
            throw StringError("Failed to read regular file at \(url.path).")
        }
        return data
    }

    package static func requireDirectory(_ url: URL) throws {
        guard try metadata(url).st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR) else {
            throw StringError("Expected a directory at \(url.path).")
        }
    }

    package static func children(_ url: URL) throws -> [URL] {
        try requireDirectory(url)
        return try FileManager.default.contentsOfDirectory(at: url, includingPropertiesForKeys: nil)
            .sorted { $0.lastPathComponent < $1.lastPathComponent }
    }

    package static func validateStoryboard(_ url: URL) throws {
        try requireDirectory(url)
        try requireFile(url.appendingPathComponent("Info.plist"))
        var pending = try children(url)
        var hasNib = false
        while let child = pending.popLast() {
            if try metadata(child).st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR) {
                pending += try children(child)
            } else {
                try requireFile(child)
                hasNib = hasNib || child.pathExtension == "nib"
            }
        }
        guard hasNib else { throw StringError("Missing compiled nib in \(url.path).") }
    }
}
