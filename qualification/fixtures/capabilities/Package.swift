// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "CapabilitiesProbeApp",
    platforms: [.iOS(.v17)],
    products: [
        .library(name: "CapabilitiesProbeApp", targets: ["CapabilitiesProbeApp"]),
    ],
    targets: [
        .target(
            name: "CapabilitiesProbeApp",
            path: ".",
            exclude: ["Info.plist", "xtool.yml"],
            sources: ["CapabilitiesProbeApp.swift"],
            swiftSettings: [
                .swiftLanguageMode(.v5),
            ],
            linkerSettings: [
                .linkedFramework("AVFoundation"),
                .linkedFramework("Foundation"),
                .linkedFramework("MediaPlayer"),
                .linkedFramework("MultipeerConnectivity"),
                .linkedFramework("Network"),
                .linkedFramework("SwiftUI"),
                .linkedFramework("UIKit"),
            ]
        ),
    ]
)
