#if !os(Windows)
//
//  IPAUploader.swift
//  XKit
//
//  Created by Kabir Oberai on 14/11/19.
//  Copyright © 2019 Kabir Oberai. All rights reserved.
//

import Foundation
import SwiftyMobileDevice
import XUtils

public final class IPAUploader: Sendable {

    public enum Error: Swift.Error {
        case unexpectedSymlink(at: URL)
        case shortWrite
    }

    private static let packagePath = URL(fileURLWithPath: "/PublicStaging")
    private static let bufferSize = 1 << 20 // 1 MB

    public final class UploadedIPA: Sendable {
        public let uploader: IPAUploader
        let location: URL
        fileprivate init(uploader: IPAUploader, location: URL) {
            self.uploader = uploader
            self.location = location
        }

        deinit { delete() }

        public func delete() {
            try? uploader.client.removeItemAndContents(at: location)
        }
    }

    private let client: AFCClient
    public init(connection: Connection) async throws {
        self.client = try await connection.startClient()
    }

    /// Writes all bytes of `buf` via `write`, advancing past partial writes with `buf.dropFirst(bufWritten)`
    /// and failing cleanly if the underlying sink makes zero forward progress.
    package static func writeChunkAll(
        _ buf: Data,
        write: (Data) throws -> Int,
        onBytesWritten: (Int) -> Void = { _ in }
    ) throws {
        let bufSize = buf.count
        var bufWritten = 0
        while bufWritten < bufSize {
            let remaining = bufWritten == 0 ? buf : Data(buf.dropFirst(bufWritten))
            let written = try write(remaining)
            guard written > 0 else {
                throw Error.shortWrite
            }
            bufWritten += written
            onBytesWritten(written)
        }
    }

    private func upload(_ src: URL, to dest: URL, progress: (Double) -> Void) async throws {
        let attrs = try FileManager.default.attributesOfItem(atPath: src.nativeFileSystemPath)
        let size = (attrs[.size] as? NSNumber)?.intValue ?? 0
        let sizeDouble = Double(size)
        let handle = try FileHandle(forReadingFrom: src)
        defer { try? handle.close() }
        let destFile = try client.open(dest, mode: .writeOnly)

        let bufferSize = Self.bufferSize

        var totalWritten = 0
        while true {
            if totalWritten != 0 {
                await Task.yield()
                try Task.checkCancellation()
            }
            guard let buf = try handle.read(upToCount: bufferSize), !buf.isEmpty else {
                break
            }
            try Self.writeChunkAll(buf, write: { try destFile.write($0) }) { written in
                totalWritten += written
                if sizeDouble > 0 {
                    progress(min(Double(totalWritten) / sizeDouble, 1.0))
                }
            }
        }
    }

    public func upload(app: URL, progress: (Double) -> Void) async throws -> UploadedIPA {
        if try !client.fileExists(at: Self.packagePath) {
            try client.createDirectory(at: Self.packagePath)
        }

        let dest = Self.packagePath.appendingPathComponent("XTool-App")
        if try client.fileExists(at: dest) {
            try client.removeItemAndContents(at: dest)
        }

        try await upload(app, to: dest, progress: progress)

        return UploadedIPA(uploader: self, location: dest)
    }

}

#endif
