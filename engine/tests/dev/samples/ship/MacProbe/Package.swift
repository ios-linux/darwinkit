// swift-tools-version: 6.0
import PackageDescription
let package = Package(
    name: "MacProbe",
    platforms: [.macOS(.v14)],
    products: [
        .executable(name: "MacProbe", targets: ["MacProbe"]),
        .library(name: "MacShare", targets: ["MacShare"]),
    ],
    targets: [
        .executableTarget(name: "MacProbe", exclude: ["Base.lproj", "MacProbe.entitlements"], resources: [.process("Resources"), .process("Assets.xcassets")]),
        .target(name: "MacShare", exclude: ["MacShare.entitlements"]),
    ]
)
