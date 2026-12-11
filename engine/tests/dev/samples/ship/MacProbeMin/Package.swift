// swift-tools-version: 6.0
import PackageDescription
let package = Package(
    name: "MacProbe",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "MacProbe", targets: ["MacProbe"]),
    ],
    targets: [
        .executableTarget(name: "MacProbe", resources: [.process("Resources")]),
    ]
)
