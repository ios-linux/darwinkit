//
//  KeyValueStorage.swift
//  XKit
//
//  Created by Kabir Oberai on 08/04/20.
//  Copyright © 2020 Kabir Oberai. All rights reserved.
//

import Foundation
#if canImport(Darwin)
import Darwin
#elseif canImport(Glibc)
import Glibc
#elseif canImport(Musl)
import Musl
#elseif os(Windows)
import WinSDK
#endif
import CXKit
import ConcurrencyExtras
import Dependencies
import XUtils

public enum KeyValueStorageError: Error, LocalizedError {
    case stringConversionFailure
    case invalidKey(String)
    case securityFailure(String)
    case dpapiFailure(UInt32)

    public var errorDescription: String? {
        switch self {
        case .stringConversionFailure:
            return "Failed to convert key-value storage data to/from UTF-8 string."
        case .invalidKey(let key):
            return "Invalid key-value storage key: '\(key)'."
        case .securityFailure(let detail):
            return "Credential storage security failure: \(detail)"
        case .dpapiFailure(let code):
            return "Windows DPAPI operation failed (Win32 error \(code))."
        }
    }
}

/// Cross-platform owner-only file/directory ACL enforcement and secure zero-before-unlink helpers
/// shared across credential storage and external code-signing temp files.
public enum SecretFileSecurity: Sendable {
    #if os(Windows)
    private static let cachedWindowsSID = LockIsolated<String?>(nil)

    fileprivate static func system32Executable(_ name: String) -> String {
        let env = ProcessInfo.processInfo.environment
        let sysRoot = env.first { $0.key.caseInsensitiveCompare("SystemRoot") == .orderedSame }?.value
            ?? env.first { $0.key.caseInsensitiveCompare("WINDIR") == .orderedSame }?.value
            ?? "C:\\Windows"
        return "\(sysRoot)\\System32\\\(name)"
    }

    private static func runWindowsTool(_ executable: String, arguments: [String]) throws -> String {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: executable)
        proc.arguments = arguments
        // Merge stderr into stdout on a single pipe so large error output can never deadlock a second pipe.
        let combinedPipe = Pipe()
        proc.standardOutput = combinedPipe
        proc.standardError = combinedPipe
        try proc.run()
        let combinedData = (try? combinedPipe.fileHandleForReading.readToEnd()) ?? Data()
        proc.waitUntilExit()
        let output = String(decoding: combinedData, as: UTF8.self)
        guard proc.terminationStatus == 0 else {
            let detail = output.trimmingCharacters(in: .whitespacesAndNewlines)
            throw KeyValueStorageError.securityFailure(
                "\(executable) exited with status \(proc.terminationStatus): \(detail)"
            )
        }
        return output
    }

    /// Resolves the current Windows user SID (`S-1-...`) via `whoami /user /fo csv /nh`
    /// so NTFS ACLs are locale- and domain-independent (`*<SID>`).
    public static func currentWindowsSID() throws -> String {
        if let cached = cachedWindowsSID.value {
            return cached
        }
        let output = try runWindowsTool(system32Executable("whoami.exe"), arguments: ["/user", "/fo", "csv", "/nh"])
        let lines = output
            .split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        guard let last = lines.last else {
            throw KeyValueStorageError.securityFailure("whoami returned empty output")
        }
        let parts = last.split(separator: ",").map {
            $0.trimmingCharacters(in: CharacterSet.whitespacesAndNewlines.union(CharacterSet(charactersIn: "\"")))
        }
        guard parts.count >= 2, let sid = parts.last, sid.hasPrefix("S-1-") else {
            throw KeyValueStorageError.securityFailure("could not parse current user SID from whoami output: \(last)")
        }
        cachedWindowsSID.setValue(sid)
        return sid
    }

    /// Atomically replaces `destination` with `source` via `MoveFileExW`, retrying transient
    /// Windows Defender / indexer `ERROR_SHARING_VIOLATION` (32) and `ERROR_ACCESS_DENIED` (5)
    /// errors with short linear backoff.
    package static func moveFileReplacingWithRetry(
        from source: URL,
        to destination: URL,
        maxAttempts: Int = 10
    ) throws {
        let srcWide: [WCHAR] = Array(source.nativeFileSystemPath.utf16) + [0]
        let dstWide: [WCHAR] = Array(destination.nativeFileSystemPath.utf16) + [0]
        let flags = DWORD(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
        let errorAccessDenied: DWORD = 5
        let errorSharingViolation: DWORD = 32
        let attempts = max(1, maxAttempts)
        var lastError: DWORD = 0

        for attempt in 1...attempts {
            let moved = srcWide.withUnsafeBufferPointer { sPtr in
                dstWide.withUnsafeBufferPointer { dPtr in
                    MoveFileExW(sPtr.baseAddress, dPtr.baseAddress, flags)
                }
            }
            if moved {
                return
            }
            lastError = GetLastError()
            let isTransient = (lastError == errorSharingViolation || lastError == errorAccessDenied)
            if !isTransient || attempt == attempts {
                break
            }
            Sleep(DWORD(25 * attempt))
        }
        throw KeyValueStorageError.securityFailure(
            "MoveFileExW failed while replacing '\(destination.lastPathComponent)' (Win32 error \(lastError))"
        )
    }
    #endif

    /// Overwrites an in-memory secret buffer with zero bytes via `xkit_secure_zero` (immune to DSE)
    /// and releases its storage.
    public static func zeroBytes(_ data: inout Data) {
        if !data.isEmpty {
            data.withUnsafeMutableBytes { buf in
                xkit_secure_zero(buf.baseAddress, buf.count)
            }
        }
        data.removeAll(keepingCapacity: false)
    }

    /// Best-effort overwrites a regular file on disk with zero bytes before unlinking it.
    public static func zeroAndRemoveFile(at url: URL) {
        let fm = FileManager.default
        let native = url.nativeFileSystemPath
        guard fm.fileExists(atPath: native) else { return }
        if let attrs = try? fm.attributesOfItem(atPath: native),
           attrs[.type] as? FileAttributeType == .typeRegular,
           let size = (attrs[.size] as? NSNumber)?.intValue,
           size > 0,
           let fh = try? FileHandle(forWritingTo: url) {
            defer { try? fh.close() }
            let chunk = Data(repeating: 0, count: min(size, 64 * 1024))
            var remaining = size
            try? fh.seek(toOffset: 0)
            while remaining > 0 {
                let n = min(remaining, chunk.count)
                if n == chunk.count {
                    try? fh.write(contentsOf: chunk)
                } else {
                    try? fh.write(contentsOf: Data(repeating: 0, count: n))
                }
                remaining -= n
            }
        }
        try? fm.removeItem(at: url)
    }

    /// Restricts `url` so only the current user can access it (`0700`/`0600` on POSIX, `*<SID>` NTFS DACL on Windows).
    /// Applies Windows ACL restriction in a single atomic `icacls` call (never `/reset` first) and fails closed.
    public static func restrictOwnerOnly(at url: URL, isDirectory: Bool) throws {
        let native = url.nativeFileSystemPath
        #if os(Windows)
        let sid = try currentWindowsSID()
        let grant = isDirectory ? "*\(sid):(OI)(CI)F" : "*\(sid):F"
        let icacls = system32Executable("icacls.exe")
        _ = try runWindowsTool(icacls, arguments: [native, "/inheritance:r", "/grant:r", grant])
        #else
        let perm = isDirectory ? 0o700 : 0o600
        try FileManager.default.setAttributes([.posixPermissions: perm], ofItemAtPath: native)
        #endif
    }

    /// Creates a new secret file at `url` with owner-only permissions before/during write, failing closed
    /// and zeroing/removing the file if permission hardening fails.
    public static func writeSecretFile(_ data: Data, to url: URL) throws {
        #if os(Windows)
        // Write directly to a unique sibling temp file (avoiding Foundation's `.atomic`
        // double-rename), apply owner-only ACL BEFORE moving into place, and retry transient
        // Defender `ERROR_SHARING_VIOLATION` during `MoveFileExW`.
        let temporary = url.deletingLastPathComponent()
            .appendingPathComponent(".\(url.lastPathComponent).\(UUID().uuidString).tmp")
        do {
            try data.write(to: temporary, options: [])
            try restrictOwnerOnly(at: temporary, isDirectory: false)
            try moveFileReplacingWithRetry(from: temporary, to: url)
        } catch {
            zeroAndRemoveFile(at: temporary)
            throw error
        }
        #else
        let native = url.nativeFileSystemPath
        do {
            let fd = try FileDescriptor.open(
                FilePath(native),
                .writeOnly,
                options: [.create, .exclusiveCreate],
                permissions: [.ownerReadWrite]
            )
            try fd.closeAfter { _ = try fd.writeAll(data) }
            try restrictOwnerOnly(at: url, isDirectory: false)
        } catch {
            zeroAndRemoveFile(at: url)
            throw error
        }
        #endif
    }
}

#if os(Windows)
private typealias CryptProtectDataFn = @convention(c) (
    UnsafeMutableRawPointer,
    UnsafePointer<WCHAR>?,
    UnsafeMutableRawPointer?,
    UnsafeMutableRawPointer?,
    UnsafeMutableRawPointer?,
    DWORD,
    UnsafeMutableRawPointer
) -> Int32

private typealias CryptUnprotectDataFn = @convention(c) (
    UnsafeMutableRawPointer,
    UnsafeMutablePointer<UnsafeMutablePointer<WCHAR>?>?,
    UnsafeMutableRawPointer?,
    UnsafeMutableRawPointer?,
    UnsafeMutableRawPointer?,
    DWORD,
    UnsafeMutableRawPointer
) -> Int32

/// Win32 DPAPI (`CryptProtectData` / `CryptUnprotectData` loaded dynamically from `crypt32.dll`)
/// encrypting credentials to the current Windows user context with `CRYPTPROTECT_UI_FORBIDDEN`.
/// Uses an explicitly aligned C-ABI raw buffer for `CRYPTOAPI_BLOB` (`DWORD cbData; BYTE *pbData;`)
/// so layout is 100% deterministic across x86_64 and arm64 without linking `Crypt32.lib`.
public enum WindowsDPAPI: Sendable {
    private static let cryptProtectUIForbidden: DWORD = 0x1
    private static let blobPtrOffset = MemoryLayout<UnsafeMutableRawPointer>.alignment
    private static let blobByteSize = MemoryLayout<UnsafeMutableRawPointer>.stride * 2

    private static func wide(_ s: String) -> [WCHAR] {
        Array(s.utf16) + [0]
    }

    private static func invokeCrypt(
        symbol: String,
        input: Data,
        zeroOutputAfterCopy: Bool,
        call: (UnsafeMutableRawPointer, UnsafeMutableRawPointer, UnsafeMutableRawPointer) -> Int32
    ) throws -> Data {
        let crypt32Path = SecretFileSecurity.system32Executable("crypt32.dll")
        guard let mod = wide(crypt32Path).withUnsafeBufferPointer({ LoadLibraryW($0.baseAddress) }) else {
            throw KeyValueStorageError.dpapiFailure(UInt32(GetLastError()))
        }
        defer { _ = FreeLibrary(mod) }
        guard let sym = GetProcAddress(mod, symbol) else {
            throw KeyValueStorageError.dpapiFailure(UInt32(GetLastError()))
        }
        let fnPtr = unsafeBitCast(sym, to: UnsafeMutableRawPointer.self)
        let inBuf = UnsafeMutableRawPointer.allocate(byteCount: blobByteSize, alignment: blobPtrOffset)
        let outBuf = UnsafeMutableRawPointer.allocate(byteCount: blobByteSize, alignment: blobPtrOffset)
        defer {
            inBuf.deallocate()
            outBuf.deallocate()
        }
        _ = inBuf.initializeMemory(as: UInt8.self, repeating: 0, count: blobByteSize)
        _ = outBuf.initializeMemory(as: UInt8.self, repeating: 0, count: blobByteSize)

        let ok: Int32
        if input.isEmpty {
            var dummy: UInt8 = 0
            ok = withUnsafeMutablePointer(to: &dummy) { ptr in
                inBuf.storeBytes(of: DWORD(0), toByteOffset: 0, as: DWORD.self)
                inBuf.storeBytes(of: Optional(ptr), toByteOffset: blobPtrOffset, as: UnsafeMutablePointer<UInt8>?.self)
                return call(fnPtr, inBuf, outBuf)
            }
        } else {
            ok = input.withUnsafeBytes { raw in
                let base = UnsafeMutablePointer(mutating: raw.baseAddress!.assumingMemoryBound(to: UInt8.self))
                inBuf.storeBytes(of: DWORD(input.count), toByteOffset: 0, as: DWORD.self)
                inBuf.storeBytes(of: Optional(base), toByteOffset: blobPtrOffset, as: UnsafeMutablePointer<UInt8>?.self)
                return call(fnPtr, inBuf, outBuf)
            }
        }
        guard ok != 0 else {
            throw KeyValueStorageError.dpapiFailure(UInt32(GetLastError()))
        }
        let outCount = outBuf.load(fromByteOffset: 0, as: DWORD.self)
        let outPtr = outBuf.load(fromByteOffset: blobPtrOffset, as: UnsafeMutablePointer<UInt8>?.self)
        defer {
            if let ptr = outPtr {
                if zeroOutputAfterCopy && outCount > 0 {
                    xkit_secure_zero(ptr, Int(outCount))
                }
                _ = LocalFree(UnsafeMutableRawPointer(ptr))
            }
        }
        guard let ptr = outPtr, outCount > 0 else {
            return Data()
        }
        return Data(bytes: ptr, count: Int(outCount))
    }

    public static func protect(_ plaintext: Data) throws -> Data {
        try invokeCrypt(symbol: "CryptProtectData", input: plaintext, zeroOutputAfterCopy: false) { fnPtr, inBuf, outBuf in
            let fn = unsafeBitCast(fnPtr, to: CryptProtectDataFn.self)
            return fn(inBuf, nil, nil, nil, nil, cryptProtectUIForbidden, outBuf)
        }
    }

    public static func unprotect(_ ciphertext: Data) throws -> Data {
        try invokeCrypt(symbol: "CryptUnprotectData", input: ciphertext, zeroOutputAfterCopy: true) { fnPtr, inBuf, outBuf in
            let fn = unsafeBitCast(fnPtr, to: CryptUnprotectDataFn.self)
            return fn(inBuf, nil, nil, nil, nil, cryptProtectUIForbidden, outBuf)
        }
    }
}
#endif

public protocol KeyValueStorage: Sendable {
    func data(forKey key: String) throws -> Data?
    func setData(_ data: Data?, forKey key: String) throws
    // default implementations provided
    func string(forKey key: String) throws -> String?
    func setString(_ string: String?, forKey key: String) throws
}

private enum KeyValueStorageDependencyKey: DependencyKey {
    static let testValue: KeyValueStorage = UnimplementedKeyValueStorage()
    static let liveValue: KeyValueStorage = DirectoryStorage()
}

extension DependencyValues {
    public var keyValueStorage: KeyValueStorage {
        get { self[KeyValueStorageDependencyKey.self] }
        set { self[KeyValueStorageDependencyKey.self] = newValue }
    }
}

extension KeyValueStorage {
    public func string(forKey key: String) throws -> String? {
        try data(forKey: key).map {
            try String(data: $0, encoding: .utf8).orThrow(KeyValueStorageError.stringConversionFailure)
        }
    }

    public func setString(_ string: String?, forKey key: String) throws {
        let data = try string.map { try $0.data(using: .utf8).orThrow(KeyValueStorageError.stringConversionFailure) }
        try setData(data, forKey: key)
    }

    public subscript(dataForKey key: String) -> Data? {
        get { try? data(forKey: key) }
        nonmutating set { try? setData(newValue, forKey: key) }
    }

    public subscript(stringForKey key: String) -> String? {
        get { try? string(forKey: key) }
        nonmutating set { try? setString(newValue, forKey: key) }
    }
}

public struct UnimplementedKeyValueStorage: KeyValueStorage {
    public func data(forKey key: String) throws -> Data? {
        unimplemented(placeholder: nil)
    }

    public func setData(_ data: Data?, forKey key: String) throws {
        unimplemented()
    }
}

public struct MemoryKeyValueStorage: KeyValueStorage {

    private let dict = LockIsolated<[String: Data]>([:])
    public init() {}

    public func data(forKey key: String) throws -> Data? {
        dict[key]
    }

    public func setData(_ data: Data?, forKey key: String) throws {
        dict.withValue { $0[key] = data }
    }

}

public struct DirectoryStorage: KeyValueStorage {
    @Dependency(\.persistentDirectory) var directory

    private static let securedDirectories = LockIsolated<Set<String>>([])
    #if os(Windows)
    private static let dpapiMagic = Data("DKDPAPI1".utf8)
    #endif

    private var base: URL { directory.appendingPathComponent("data") }

    public init() {}

    package static func validateKey(_ key: String) throws {
        guard !key.isEmpty,
              key != ".",
              key != "..",
              !key.contains("/"),
              !key.contains("\\"),
              !key.contains(":"),
              !key.contains("\0") else {
            throw KeyValueStorageError.invalidKey(key)
        }
    }

    private func url(for key: String) throws -> URL {
        try Self.validateKey(key)
        return base.appendingPathComponent(key)
    }

    public func data(forKey key: String) throws -> Data? {
        let base = base
        let fileURL = try url(for: key)
        if FileManager.default.fileExists(atPath: base.nativeFileSystemPath) {
            try Self.secure(base)
        }
        guard FileManager.default.fileExists(atPath: fileURL.nativeFileSystemPath) else {
            return nil
        }
        let raw = try Data(contentsOf: fileURL)
        #if os(Windows)
        if raw.starts(with: Self.dpapiMagic) {
            return try WindowsDPAPI.unprotect(Data(raw.dropFirst(Self.dpapiMagic.count)))
        }
        // Backward-compatible migration of legacy plaintext secrets to DPAPI encryption.
        try? setData(raw, forKey: key)
        return raw
        #else
        return raw
        #endif
    }

    public func setData(_ data: Data?, forKey key: String) throws {
        let base = base
        let url = try url(for: key)
        guard let data else {
            if FileManager.default.fileExists(atPath: url.nativeFileSystemPath) {
                SecretFileSecurity.zeroAndRemoveFile(at: url)
            }
            return
        }
        #if os(Windows)
        if !FileManager.default.fileExists(atPath: base.nativeFileSystemPath) {
            try FileManager.default.createDirectory(at: base, withIntermediateDirectories: true)
        }
        try Self.secure(base)

        var payload = Self.dpapiMagic
        payload.append(try WindowsDPAPI.protect(data))
        let temporary = base.appendingPathComponent(".\(key).\(UUID().uuidString).tmp")
        do {
            // `temporary` is already unique; write directly without `.atomic` double-rename,
            // harden owner-only ACL, then atomically replace with Defender sharing-violation retry.
            try payload.write(to: temporary, options: [])
            try SecretFileSecurity.restrictOwnerOnly(at: temporary, isDirectory: false)
            try SecretFileSecurity.moveFileReplacingWithRetry(from: temporary, to: url)
        } catch {
            SecretFileSecurity.zeroAndRemoveFile(at: temporary)
            throw error
        }
        #else
        if !FileManager.default.fileExists(atPath: base.nativeFileSystemPath) {
            try FileManager.default.createDirectory(
                at: base,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        }
        try Self.secure(base)

        // Write to a fresh 0600 file and rename into place atomically (#522).
        let temporary = base.appendingPathComponent(".\(key).\(UUID().uuidString).tmp")
        do {
            let fd = try FileDescriptor.open(
                FilePath(temporary.nativeFileSystemPath),
                .writeOnly,
                options: [.create, .exclusiveCreate],
                permissions: [.ownerReadWrite]
            )
            try fd.closeAfter { _ = try fd.writeAll(data) }
            try SecretFileSecurity.restrictOwnerOnly(at: temporary, isDirectory: false)
            guard rename(temporary.nativeFileSystemPath, url.nativeFileSystemPath) == 0 else {
                throw Errno(rawValue: errno)
            }
        } catch {
            SecretFileSecurity.zeroAndRemoveFile(at: temporary)
            throw error
        }
        #endif
    }

    /// Restricts `base` to owner-only (`0700` on POSIX, `*<SID>:(OI)(CI)(F)` on Windows) and regular files
    /// inside it to owner-only (`0600` / `*<SID>:(F)`). Runs once per directory per process.
    private static func secure(_ base: URL) throws {
        let path = base.nativeFileSystemPath
        guard !securedDirectories.value.contains(path) else { return }

        let fileManager = FileManager.default
        #if os(Windows)
        try SecretFileSecurity.restrictOwnerOnly(at: base, isDirectory: true)
        for name in try fileManager.contentsOfDirectory(atPath: path) {
            let childURL = base.appendingPathComponent(name)
            let childPath = childURL.nativeFileSystemPath
            guard try fileManager.attributesOfItem(atPath: childPath)[.type] as? FileAttributeType == .typeRegular
                else { continue }
            try SecretFileSecurity.restrictOwnerOnly(at: childURL, isDirectory: false)
        }
        #else
        try restrict(path, to: 0o700, fileManager: fileManager)
        for name in try fileManager.contentsOfDirectory(atPath: path) {
            let child = base.appendingPathComponent(name).nativeFileSystemPath
            // attributesOfItem doesn't follow symlinks, so this skips anything that isn't a plain file.
            guard try fileManager.attributesOfItem(atPath: child)[.type] as? FileAttributeType == .typeRegular
                else { continue }
            try restrict(child, to: 0o600, fileManager: fileManager)
        }
        #endif

        securedDirectories.withValue { _ = $0.insert(path) }
    }

    #if !os(Windows)
    private static func restrict(_ path: String, to permissions: Int, fileManager: FileManager) throws {
        let current = try fileManager.attributesOfItem(atPath: path)[.posixPermissions] as? Int
        guard current != permissions else { return }
        try fileManager.setAttributes([.posixPermissions: permissions], ofItemAtPath: path)
    }
    #endif
}

#if canImport(Security)
import Security

public struct KeychainStorage: KeyValueStorage {

    public let service: String?
    public init(service: String? = nil) {
        self.service = service
    }

    private let lock = NSLock()

    private static func check(_ result: OSStatus, ignoreNotFound: Bool = false) throws {
        if result != errSecSuccess {
            if ignoreNotFound && result == errSecItemNotFound { return }
            let info: [String: Any]?
            if let message = SecCopyErrorMessageString(result, nil) {
                info = [NSLocalizedDescriptionKey: message as String]
            } else {
                info = nil
            }
            throw NSError(domain: NSOSStatusErrorDomain, code: .init(result), userInfo: info)
        }
    }

    private func makeQuery(forKey key: String, _ parameters: [CFString: Any]) -> CFDictionary {
        var query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrAccount: key,
            kSecUseDataProtectionKeychain: true,
        ]
        query[kSecAttrService] = service
        query.merge(parameters) { _, b in b }
        return query as CFDictionary
    }

    public func data(forKey key: String) throws -> Data? {
        lock.lock()
        defer { lock.unlock() }

        let query = makeQuery(forKey: key, [
            kSecReturnData: true
        ])

        var result: AnyObject?
        try Self.check(SecItemCopyMatching(query, &result), ignoreNotFound: true)

        return result as? Data
    }

    public func setData(_ data: Data?, forKey key: String) throws {
        lock.lock()
        defer { lock.unlock() }

        // remove old before setting new value
        try Self.check(SecItemDelete(makeQuery(forKey: key, [:])), ignoreNotFound: true)

        guard let data = data else { return }

        let query = makeQuery(forKey: key, [
            kSecValueData: data,
            kSecAttrAccessible: kSecAttrAccessibleAfterFirstUnlock
        ])

        try Self.check(SecItemAdd(query, nil))
    }

}
#endif
