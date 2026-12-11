// swift-tools-version: 5.9
import PackageDescription

let package = Package(
  name: "hello_swift",
  platforms: [.iOS("13.0")],
  products: [.library(name: "hello-swift", targets: ["hello_swift"])],
  dependencies: [
    .package(name: "FlutterFramework", path: "../FlutterFramework"),
  ],
  targets: [
    .target(
      name: "hello_swift",
      dependencies: [
        .product(name: "FlutterFramework", package: "FlutterFramework"),
      ],
      resources: [.process("PrivacyInfo.xcprivacy")]
    ),
  ]
)
