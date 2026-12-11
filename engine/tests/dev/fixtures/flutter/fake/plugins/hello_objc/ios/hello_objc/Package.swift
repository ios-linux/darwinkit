// swift-tools-version: 5.9
import PackageDescription

let package = Package(
  name: "hello_objc",
  platforms: [.iOS("13.0")],
  products: [.library(name: "hello-objc", targets: ["hello_objc"])],
  dependencies: [],
  targets: [
    .target(
      name: "hello_objc",
      dependencies: [],
      cSettings: [.headerSearchPath("include/hello_objc")]
    ),
  ]
)
