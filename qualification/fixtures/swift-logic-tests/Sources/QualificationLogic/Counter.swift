public struct Counter {
    public private(set) var value: Int

    public init(startingAt value: Int) {
        self.value = value
    }

    public mutating func increment() {
        value += 1
    }
}
