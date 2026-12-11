// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "ShipProbe",
    platforms: [.iOS(.v17)],
    products: [
        .library(name: "ShipProbe", targets: ["ShipProbe"]),
        .library(name: "ProbeShare", targets: ["ProbeShare"]),
        .library(name: "ProbeKit", type: .dynamic, targets: ["ProbeKit"]),
    ],
    targets: [
        .target(name: "ProbeKit"),
        .target(name: "ShipProbe", dependencies: ["ProbeKit"], exclude: ["Assets.xcassets"]),
        .target(name: "ProbeShare"),
    ]
)
