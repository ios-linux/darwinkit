import Foundation
import XUtils

/// CPU type and subtype identify a slice even when a universal binary is reordered.
package enum MachOUUID {
    package struct Slice: Codable, Equatable, Sendable {
        package let cpuType: UInt32
        package let cpuSubtype: UInt32
        package let uuid: UUID?
    }

    package static func read(from url: URL) throws -> [Slice] {
        try read(Data(contentsOf: url, options: .mappedIfSafe))
    }

    private static let cpuSubtypeCapabilityMask: UInt32 = 0x00FF_FFFF

    package static func verify(executable: [Slice], symbols: [Slice]) throws {
        guard !executable.isEmpty, executable.allSatisfy({ $0.uuid != nil }),
              executable.count == symbols.count,
              executable.allSatisfy({ execSlice in
                  symbols.contains { symSlice in
                      execSlice.cpuType == symSlice.cpuType
                          && (execSlice.cpuSubtype & cpuSubtypeCapabilityMask)
                              == (symSlice.cpuSubtype & cpuSubtypeCapabilityMask)
                          && execSlice.uuid == symSlice.uuid
                  }
              }) else {
            throw StringError("dSYM UUIDs do not match the executable.")
        }
    }

    package static func read(_ data: Data) throws -> [Slice] {
        var header = Cursor(data)
        switch try header.number(4) {
        case 0xcafebabe: return try universal(&header, wide: false)
        case 0xcafebabf: return try universal(&header, wide: true)
        case 0xbebafeca, 0xbfbafeca:
            header.little = true
            return try universal(&header, wide: data.first == 0xbf)
        default: return [try thin(data)]
        }
    }

    private static func universal(_ header: inout Cursor, wide: Bool) throws -> [Slice] {
        let count = try header.number(4)
        let entrySize = wide ? 32 : 20
        guard count > 0, count <= UInt64(header.remaining.count / entrySize) else {
            throw StringError("Invalid universal Mach-O table.")
        }
        let firstSlice = 8 + Int(count) * entrySize
        var architectures = Set<UInt64>()
        var result: [Slice] = []
        for _ in 0..<count {
            let cpu = try header.number(4)
            let subtype = try header.number(4)
            let offset = try header.number(wide ? 8 : 4)
            let size = try header.number(wide ? 8 : 4)
            _ = try header.take(wide ? 8 : 4)
            guard let start = Int(exactly: offset), start >= firstSlice, start <= header.data.count,
                  size <= UInt64(header.data.count - start) else {
                throw StringError("Universal Mach-O slice exceeds file bounds.")
            }
            let bytes = header.data.dropFirst(start).prefix(Int(size))
            let slice = try thin(bytes)
            let maskedSubtype = UInt32(subtype) & cpuSubtypeCapabilityMask
            guard slice.cpuType == cpu,
                  (slice.cpuSubtype & cpuSubtypeCapabilityMask) == maskedSubtype,
                  architectures.insert(cpu << 32 | UInt64(maskedSubtype)).inserted else {
                throw StringError("Inconsistent universal Mach-O architecture.")
            }
            result.append(slice)
        }
        return result
    }

    private static func thin(_ data: Data) throws -> Slice {
        var header = Cursor(data)
        let magic = try header.number(4)
        let is64Bit: Bool
        switch magic {
        case 0xcffaedfe, 0xcefaedfe:
            header.little = true
            is64Bit = magic == 0xcffaedfe
        case 0xfeedfacf, 0xfeedface:
            is64Bit = magic == 0xfeedfacf
        default: throw StringError("Expected a Mach-O header.")
        }
        let cpu = UInt32(try header.number(4))
        let subtype = UInt32(try header.number(4))
        _ = try header.take(4)
        let count = try header.number(4)
        let length = try header.number(4)
        _ = try header.take(is64Bit ? 8 : 4)
        let alignment: UInt64 = is64Bit ? 8 : 4
        var commands = Cursor(try header.take(Int(length)), little: header.little)
        var uuid: UUID?
        for _ in 0..<count {
            let kind = try commands.number(4)
            let size = try commands.number(4)
            guard size >= 8, size.isMultiple(of: alignment) else {
                throw StringError("Invalid Mach-O command size.")
            }
            let payload = try commands.take(Int(size) - 8)
            if kind == 0x1b {
                guard size == 24, uuid == nil else { throw StringError("Invalid LC_UUID command.") }
                uuid = payload.withUnsafeBytes { UUID(uuid: $0.loadUnaligned(as: uuid_t.self)) }
            }
        }
        guard commands.remaining.isEmpty else { throw StringError("Invalid Mach-O load command count.") }
        return Slice(cpuType: cpu, cpuSubtype: subtype, uuid: uuid)
    }

    private struct Cursor {
        let data: Data
        var remaining: Data
        var little: Bool

        init(_ data: Data, little: Bool = false) {
            self.data = data
            self.remaining = data
            self.little = little
        }

        mutating func take(_ count: Int) throws -> Data {
            guard count <= remaining.count else { throw StringError("Truncated Mach-O data.") }
            let bytes = remaining.prefix(count)
            remaining = remaining.dropFirst(count)
            return bytes
        }

        mutating func number(_ width: Int) throws -> UInt64 {
            let bytes = try take(width)
            if little { return bytes.reversed().reduce(0) { $0 << 8 | UInt64($1) } }
            return bytes.reduce(0) { $0 << 8 | UInt64($1) }
        }
    }
}
