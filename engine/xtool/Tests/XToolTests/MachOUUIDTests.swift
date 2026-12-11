import Foundation
import PackLib
import Testing
import XUtils

private let arm: UInt32 = 0x0100000c
private let intel: UInt32 = 0x01000007

private func word(_ value: UInt32, little: Bool = false) -> Data {
    withUnsafeBytes(of: little ? value.littleEndian : value.bigEndian) { Data($0) }
}

private func binary(cpu: UInt32, uuid: Bool = true, seed: UInt8 = 0) -> Data {
    let header: [UInt32] = [0xfeedfacf, cpu, cpu == intel ? 3 : 0, 2, uuid ? 1 : 0, uuid ? 24 : 0, 0, 0]
    var data = header.reduce(into: Data()) { $0.append(word($1, little: true)) }
    if uuid {
        data += word(0x1b, little: true) + word(24, little: true) + Data((0..<16).map { seed + UInt8($0) })
    }
    return data
}

private func universal(wide: Bool) -> Data {
    let armSlice = binary(cpu: arm)
    let intelSlice = binary(cpu: intel, seed: 16)
    var offset = UInt32(8 + 2 * (wide ? 32 : 20))
    var data = word(wide ? 0xcafebabf : 0xcafebabe) + word(2)
    for (cpu, slice) in [(arm, armSlice), (intel, intelSlice)] {
        data += word(cpu) + word(cpu == intel ? 3 : 0)
        if wide { data += word(0) }
        data += word(offset)
        if wide { data += word(0) }
        data += word(UInt32(slice.count)) + word(0)
        if wide { data += word(0) }
        offset += UInt32(slice.count)
    }
    return data + armSlice + intelSlice
}

@Test(arguments: [arm, intel])
func readsThinUUID(_ cpu: UInt32) throws {
    let slices = try MachOUUID.read(binary(cpu: cpu))
    #expect(slices.map(\.cpuType) == [cpu])
    #expect(slices.map(\.uuid?.uuidString) == ["00010203-0405-0607-0809-0A0B0C0D0E0F"])
}

@Test(arguments: [true, false])
func readsBothUniversalSlices(_ wide: Bool) throws {
    let slices = try MachOUUID.read(universal(wide: wide))
    #expect(slices.map(\.cpuType) == [arm, intel])
    #expect(slices.map(\.uuid?.uuidString) == [
        "00010203-0405-0607-0809-0A0B0C0D0E0F", "10111213-1415-1617-1819-1A1B1C1D1E1F",
    ])
    try MachOUUID.verify(executable: slices, symbols: Array(slices.reversed()))
    #expect(throws: (any Error).self) {
        try MachOUUID.read(Data(universal(wide: wide).dropLast()))
    }
}

@Test func rejectsMissingAndMismatchedSymbolUUIDs() throws {
    let missing = try MachOUUID.read(binary(cpu: arm, uuid: false))
    #expect(missing.count == 1)
    #expect(missing[0].uuid == nil)
    let host = try MachOUUID.read(binary(cpu: arm))
    let other = try MachOUUID.read(binary(cpu: arm, seed: 1))
    #expect(throws: (any Error).self) { try MachOUUID.verify(executable: missing, symbols: missing) }
    #expect(throws: (any Error).self) { try MachOUUID.verify(executable: host, symbols: other) }
}

@Test func rejectsCommandThatCrossesTheSliceBoundary() {
    var truncated = universal(wide: false)
    // The first slice is followed by valid data, but its own extent excludes the UUID's last byte.
    truncated.replaceSubrange(20..<24, with: word(55))
    #expect(throws: (any Error).self) { try MachOUUID.read(truncated) }
}

@Test func rejectsUUIDsAssignedToTheWrongArchitecture() throws {
    let host = try MachOUUID.read(universal(wide: false))
    let wrongArm = try MachOUUID.read(binary(cpu: arm, seed: 16))
    let wrongIntel = try MachOUUID.read(binary(cpu: intel))
    #expect(throws: (any Error).self) {
        try MachOUUID.verify(executable: host, symbols: wrongArm + wrongIntel)
    }
}

@Test func publishesOnlyAVerifiedCompanion() async throws {
    let directory = try TemporaryDirectory(name: "release symbols")
    let manager = FileManager.default
    let bundle = directory.url.appendingPathComponent("Demo.app", isDirectory: true)
    try manager.createDirectory(at: bundle, withIntermediateDirectories: false)
    let host = bundle.appendingPathComponent("Runner")
    try binary(cpu: arm).write(to: host)

    let tool = directory.url.appendingPathComponent("dsymutil")
    let script = """
    #!/bin/sh
    set -eu
    test "$2" = -o
    mkdir -p "$3/Contents/Resources/DWARF"
    cp "$1.fixture" "$3/Contents/Resources/DWARF/\(host.lastPathComponent)"
    """
    try Data(script.utf8).write(to: tool)
    try manager.setAttributes([.posixPermissions: 0o755], ofItemAtPath: tool.path)
    let fixture = host.appendingPathExtension("fixture")
    let companion = directory.url.appendingPathComponent("Demo.app.dSYM")
    try binary(cpu: intel).write(to: fixture)
    await #expect(throws: Error.self) {
        try await ReleaseSymbols.publish(for: host, bundle: bundle, tool: tool)
    }
    #expect(!manager.fileExists(atPath: companion.path))

    try binary(cpu: arm).write(to: fixture)
    try await ReleaseSymbols.publish(for: host, bundle: bundle, tool: tool)
    let dwarf = companion.appendingPathComponent("Contents/Resources/DWARF/Runner")
    let emitted = try MachOUUID.read(from: dwarf)
    let expected = try MachOUUID.read(from: host)
    #expect(emitted == expected)
}
