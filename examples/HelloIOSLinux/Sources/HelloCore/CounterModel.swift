import Foundation

/// Pure Swift cross-platform state model testable directly on Linux (`swift test`)
/// and bundled into the ARM64 iOS Simulator `.app` via `ios-linux/xtool`.
public struct CounterModel: Equatable, Sendable {
    public private(set) var count: Int
    public private(set) var lastAction: String

    public init(count: Int = 0, lastAction: String = "ready") {
        self.count = count
        self.lastAction = lastAction
    }

    public mutating func increment() {
        count += 1
        lastAction = "increment:\(count)"
    }

    public mutating func reset() {
        count = 0
        lastAction = "reset"
    }

    public var statusLine: String {
        "Count: \(count) (\(lastAction))"
    }
}
