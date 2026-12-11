// swift-tools-version: 5.9
import PackageDescription
let package = Package(
    name: "DemoPkg",
    products: [.library(name: "DemoLib", targets: ["DemoLib", "DemoLibInner"])],
    dependencies: [.package(url: "https://github.com/apple/swift-collections.git", from: "1.0.0")],
    targets: [
        .target(name: "DemoLib"),
        .target(name: "DemoLibInner", dependencies: ["DemoLib",
            .product(name: "Collections", package: "swift-collections")]),
    ]
)
