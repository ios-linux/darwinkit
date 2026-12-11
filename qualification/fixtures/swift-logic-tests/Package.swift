// swift-tools-version: 6.0
import Foundation
import PackageDescription

let includeRunnerFailures = ProcessInfo.processInfo.environment["QUALIFICATION_SWIFTPM_FAULTS"] == "true"
let includeParallelTests = ProcessInfo.processInfo.environment["QUALIFICATION_SWIFTPM_PARALLEL"] == "true"
let excludedTests = includeParallelTests
    ? ["CounterTests.swift", "RunnerFailureTests.swift"]
    : (includeRunnerFailures ? ["ParallelTests.swift"] : ["ParallelTests.swift", "RunnerFailureTests.swift"])

let package = Package(
    name: "QualificationLogic",
    platforms: [.iOS(.v17)],
    products: [.library(name: "QualificationLogic", targets: ["QualificationLogic"])],
    targets: [
        .target(name: "QualificationLogic"),
        .testTarget(
            name: "QualificationLogicTests",
            dependencies: ["QualificationLogic"],
            exclude: excludedTests
        ),
    ]
)
