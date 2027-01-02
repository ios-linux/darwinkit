import Foundation
import XUtils
#if canImport(Darwin)
import Darwin
#elseif os(Windows)
import WinSDK
#else
import Glibc
#endif

package enum ResourceOutput {
    #if os(Windows)
    private static func widePath(_ path: String) -> [WCHAR] {
        Array(path.utf16) + [0]
    }

    private static func attributes(_ url: URL) throws -> DWORD {
        let native = url.nativeFileSystemPath
        let attrs = widePath(native).withUnsafeBufferPointer { GetFileAttributesW($0.baseAddress) }
        guard attrs != INVALID_FILE_ATTRIBUTES else {
            throw StringError("Cannot inspect required output at \(native).")
        }
        return attrs
    }

    package static func requireFile(_ url: URL) throws {
        let native = url.nativeFileSystemPath
        let attrs = try attributes(url)
        guard (attrs & DWORD(FILE_ATTRIBUTE_REPARSE_POINT)) == 0,
              (attrs & DWORD(FILE_ATTRIBUTE_DIRECTORY)) == 0 else {
            throw StringError("Expected a nonempty regular file at \(native).")
        }
        let fsAttrs = try FileManager.default.attributesOfItem(atPath: native)
        let size = (fsAttrs[.size] as? NSNumber)?.int64Value ?? 0
        guard size > 0 else {
            throw StringError("Expected a nonempty regular file at \(native).")
        }
    }

    package static func readRegularFile(_ url: URL) throws -> Data {
        let native = url.nativeFileSystemPath
        let handle = widePath(native).withUnsafeBufferPointer {
            CreateFileW(
                $0.baseAddress,
                DWORD(GENERIC_READ),
                DWORD(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE),
                nil,
                DWORD(OPEN_EXISTING),
                DWORD(FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT),
                nil
            )
        }
        guard handle != nil && handle != INVALID_HANDLE_VALUE else {
            throw StringError("Cannot open required regular file at \(native).")
        }
        defer { _ = CloseHandle(handle) }
        var info = BY_HANDLE_FILE_INFORMATION()
        guard GetFileInformationByHandle(handle, &info),
              (info.dwFileAttributes & DWORD(FILE_ATTRIBUTE_REPARSE_POINT)) == 0,
              (info.dwFileAttributes & DWORD(FILE_ATTRIBUTE_DIRECTORY)) == 0 else {
            throw StringError("Expected a nonempty regular file at \(native).")
        }
        let size = (UInt64(info.nFileSizeHigh) << 32) | UInt64(info.nFileSizeLow)
        guard size > 0, size <= UInt64(Int.max) else {
            throw StringError("Expected a nonempty regular file at \(native).")
        }
        var data = Data(count: Int(size))
        var totalRead: Int = 0
        try data.withUnsafeMutableBytes { rawBuf in
            guard let base = rawBuf.baseAddress else { return }
            while totalRead < Int(size) {
                var chunkRead: DWORD = 0
                let toRead = DWORD(min(Int(size) - totalRead, Int(DWORD.max)))
                guard ReadFile(handle, base.advanced(by: totalRead), toRead, &chunkRead, nil) else {
                    throw StringError("Failed to read regular file at \(native).")
                }
                if chunkRead == 0 { break }
                totalRead += Int(chunkRead)
            }
        }
        guard totalRead == Int(size), !data.isEmpty else {
            throw StringError("Failed to read regular file at \(native).")
        }
        return data
    }

    package static func requireDirectory(_ url: URL) throws {
        let attrs = try attributes(url)
        guard (attrs & DWORD(FILE_ATTRIBUTE_REPARSE_POINT)) == 0,
              (attrs & DWORD(FILE_ATTRIBUTE_DIRECTORY)) != 0 else {
            throw StringError("Expected a directory at \(url.nativeFileSystemPath).")
        }
    }

    private static func isDirectory(_ url: URL) throws -> Bool {
        let attrs = try attributes(url)
        return (attrs & DWORD(FILE_ATTRIBUTE_REPARSE_POINT)) == 0 && (attrs & DWORD(FILE_ATTRIBUTE_DIRECTORY)) != 0
    }
    #else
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

    private static func isDirectory(_ url: URL) throws -> Bool {
        try metadata(url).st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR)
    }
    #endif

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
            if try isDirectory(child) {
                pending += try children(child)
            } else {
                try requireFile(child)
                hasNib = hasNib || child.pathExtension == "nib"
            }
        }
        guard hasNib else { throw StringError("Missing compiled nib in \(url.nativeFileSystemPath).") }
    }
}
