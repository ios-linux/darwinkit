// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "HelloIOSLinux",
    platforms: [
        .iOS(.v17),
    ],
    products: [
        .library(name: "HelloCore", targets: ["HelloCore"]),
        .library(name: "HelloIOSLinux", targets: ["HelloIOSLinux"]),
    ],
    targets: [
        .target(
            name: "HelloCore",
            path: "Sources/HelloCore"
        ),
        .target(
            name: "HelloIOSLinux",
            dependencies: ["HelloCore"],
            path: "Sources/HelloIOSLinux"
        ),
        .testTarget(
            name: "HelloCoreTests",
            dependencies: ["HelloCore"],
            path: "Tests/HelloCoreTests"
        ),
    ]
)
