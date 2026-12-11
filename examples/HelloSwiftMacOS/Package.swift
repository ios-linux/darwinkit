// swift-tools-version:6.0
import PackageDescription

let package = Package(
    name: "HelloSwiftMacOS",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "HelloSwiftMacOS", targets: ["HelloSwiftMacOS"]),
        .library(name: "CounterModel", type: .static, targets: ["CounterModel"]),
    ],
    targets: [
        .executableTarget(name: "HelloSwiftMacOS", swiftSettings: [.swiftLanguageMode(.v5)]),
        .target(name: "CounterModel"),
    ]
)
