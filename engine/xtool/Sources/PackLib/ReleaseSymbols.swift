import Foundation
import Subprocess
import XUtils

package enum ReleaseSymbols {
    /// dsymutil's names on PATH: unversioned, then LLVM's versioned ones newest first (Ubuntu's llvm-N packages install
    /// `dsymutil-N`, apt.llvm.org's also `llvm-dsymutil-N`; ubuntu-24.04 runners have only `dsymutil-18` and the like).
    package static let dsymutilNames: [String] = ["dsymutil", "llvm-dsymutil"]
        + (14...30).reversed().flatMap { ["dsymutil-\($0)", "llvm-dsymutil-\($0)"] }

    /// The darwin SDK toolset's `dsymutil`, else the first of `dsymutilNames` found on PATH (name by name).
    package static func tool(
        for destination: AppleBuildDestination,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL? {
        let fm = FileManager.default
        #if os(Windows)
        let ext = ".exe"
        let sep: Character = ";"
        let pathVal = environment.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }?.value ?? ""
        #else
        let ext = ""
        let sep: Character = ":"
        let pathVal = environment["PATH"] ?? ""
        #endif
        if let bin = destination.toolsetBinPath {
            let toolset = URL(fileURLWithPath: bin).appendingPathComponent("dsymutil\(ext)")
            if fm.isExecutableFile(atPath: toolset.path) { return toolset }
        }
        let path = pathVal.split(separator: sep).map { URL(fileURLWithPath: String($0)) }
        for name in dsymutilNames {
            if let found = path.lazy.map({ $0.appendingPathComponent("\(name)\(ext)") })
                .first(where: { fm.isExecutableFile(atPath: $0.path) }) {
                return found
            }
        }
        return nil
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
        let res = try await Subprocess.run(
            .path(.init(tool.path)),
            arguments: [executable.standardizedFileURL.path, "-o", staged.standardizedFileURL.path],
            environment: HostToolEnvironment.child(),
            output: .string(limit: 4 * 1024 * 1024),
            error: .string(limit: 4 * 1024 * 1024)
        )
        if !res.standardOutput.isEmpty {
            try? FileHandle.standardOutput.write(contentsOf: Data(res.standardOutput.utf8))
        }
        if !res.standardError.isEmpty {
            try? FileHandle.standardError.write(contentsOf: Data(res.standardError.utf8))
        }
        try res.checkSuccess()
        let dwarf = staged.appendingPathComponent("Contents/Resources/DWARF").appendingPathComponent(executable.lastPathComponent)
        try MachOUUID.verify(executable: MachOUUID.read(from: executable), symbols: MachOUUID.read(from: dwarf))
        if manager.fileExists(atPath: output.path) { try manager.removeItem(at: output) }
        try manager.moveItem(at: staged, to: output)
    }
}
