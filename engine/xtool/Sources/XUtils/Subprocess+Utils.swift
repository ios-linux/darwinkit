#if canImport(Subprocess)
import Subprocess
import Foundation

extension ExecutionResult {
    @discardableResult
    public func checkSuccess() throws(SubprocessFailure) -> Self {
        try terminationStatus.checkSuccess()
        return self
    }
}

extension TerminationStatus {
    fileprivate func checkSuccess() throws(SubprocessFailure) {
        if let failure { throw failure }
    }

    private var failure: SubprocessFailure? {
        if isSuccess { return nil }
        switch self {
        case .exited(let code): return .exited(code)
        #if os(Windows)
        case .unhandledException(let code): return .signaled(code)
        #else
        case .signaled(let code): return .signaled(code)
        #endif
        }
    }
}

public enum SubprocessFailure: Error {
    case exited(TerminationStatus.Code)
    case signaled(TerminationStatus.Code)
}

extension PlatformOptions {
    public static var withGracefulShutDown: Self {
        .init().withGracefulShutDown
    }

    public var withGracefulShutDown: Self {
        #if os(Windows)
        return self
        #else
        var copy = self
        copy.teardownSequence = [
            .gracefulShutDown(
                allowedDurationToNextStep: .milliseconds(500)
            )
        ]
        return copy
        #endif
    }
}

extension Environment {
    public static func currentMap() -> [Environment.Key: String] {
        Dictionary(
            uniqueKeysWithValues: ProcessInfo.processInfo.environment.map {
                (Environment.Key(rawValue: $0)!, $1)
            }
        )
    }
}

extension OutputProtocol where Self == FileDescriptorOutput {
    /// Writes subprocess output to `d.out`'s stdout
    public static func xtoolOutput() throws -> Self {
        try makeXToolOutput(for: .stdout)
    }

    /// Writes subprocess output to `d.out`'s stderr
    public static func xtoolError() throws -> Self {
        try makeXToolOutput(for: .stderr)
    }

    private static func makeXToolOutput(for stream: CommandOutput.Stream) throws -> Self {
        #if os(Windows)
        return .fileDescriptor(
            stream == .stdout ? .standardOutput : .standardError,
            closeAfterSpawningProcess: false
        )
        #else
        let fd = try d.out.makeDescriptor(for: stream)
        return .fileDescriptor(fd, closeAfterSpawningProcess: true)
        #endif
    }
}
#endif
