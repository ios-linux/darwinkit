import Foundation
import Subprocess
import XUtils

package enum ReleaseSymbols {
    package static func tool(for destination: AppleBuildDestination) -> URL? {
        let path = ProcessInfo.processInfo.environment["PATH"] ?? ""
        let directories = [destination.toolsetBinPath].compactMap { $0 } + path.split(separator: ":").map(String.init)
        return directories.lazy.map {
            URL(fileURLWithPath: $0).appendingPathComponent("dsymutil")
        }.first { FileManager.default.isExecutableFile(atPath: $0.path) }
    }

    package static func publish(for executable: URL, bundle: URL, tool: URL?) async throws {
        let output = bundle.deletingLastPathComponent().appendingPathComponent(bundle.lastPathComponent + ".dSYM")
        let manager = FileManager.default
        guard let tool else {
            if manager.fileExists(atPath: output.path) { try manager.removeItem(at: output) }
            return
        }
        let work = bundle.deletingLastPathComponent().appendingPathComponent(UUID().uuidString)
        try manager.createDirectory(at: work, withIntermediateDirectories: false)
        defer { try? manager.removeItem(at: work) }
        let staged = work.appendingPathComponent(output.lastPathComponent)
        try await Subprocess.run(
            .path(.init(tool.path)),
            arguments: [executable.path, "-o", staged.path],
            environment: HostToolEnvironment.child(),
            output: .currentStandardOutput,
            error: .currentStandardError
        ).checkSuccess()
        let dwarf = staged.appendingPathComponent("Contents/Resources/DWARF").appendingPathComponent(executable.lastPathComponent)
        try MachOUUID.verify(executable: MachOUUID.read(from: executable), symbols: MachOUUID.read(from: dwarf))
        if manager.fileExists(atPath: output.path) { try manager.removeItem(at: output) }
        try manager.moveItem(at: staged, to: output)
    }
}
