// Exercises the Observation macro (@Observable) through the Linux toolchain's host plugin,
// and SwiftPM's Darwin static-library archiving (llvm-libtool-darwin).
import Observation

@Observable
public final class Counter {
    public var value = 0

    public init() {}

    public func increment() {
        value += 1
    }
}
