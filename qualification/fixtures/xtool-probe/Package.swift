// swift-tools-version: 6.0
import Foundation
import PackageDescription

let useNativeSources = ProcessInfo.processInfo.environment["QUALIFICATION_MIXED_SOURCE"] == "true"
let appDependencies: [Target.Dependency] = useNativeSources ? ["QualificationNative"] : []
let nativeTargets: [Target] = useNativeSources ? [.target(name: "QualificationNative")] : []
let useStorageFixture = ProcessInfo.processInfo.environment["QUALIFICATION_STORAGE_SOURCE"] == "true"
let useCoreData = ProcessInfo.processInfo.environment["QUALIFICATION_CORE_DATA_SOURCE"] == "true"
let useFrameworkFixture = ProcessInfo.processInfo.environment["QUALIFICATION_FRAMEWORKS_SOURCE"] == "true"
let useHardwareFixture = ProcessInfo.processInfo.environment["QUALIFICATION_HARDWARE_SOURCE"] == "true"
let useMetalFixture = ProcessInfo.processInfo.environment["QUALIFICATION_METAL_SOURCE"] == "true"
let useNetworkFixture = ProcessInfo.processInfo.environment["QUALIFICATION_NETWORK_SOURCE"] == "true"
var swiftSettings: [SwiftSetting] = (useStorageFixture ? [.define("QUALIFICATION_STORAGE")] : [])
    + (useCoreData ? [.define("QUALIFICATION_CORE_DATA")] : [])
    + (useFrameworkFixture ? [.define("QUALIFICATION_FRAMEWORKS")] : [])
    + (useHardwareFixture ? [.define("QUALIFICATION_HARDWARE")] : [])
    + (useNetworkFixture ? [.define("QUALIFICATION_NETWORK")] : [])
var linkerSettings: [LinkerSetting] = (useStorageFixture ? [.linkedLibrary("sqlite3"), .linkedFramework("Security")] : [])
    + (useCoreData ? [.linkedFramework("CoreData")] : [])
    + (useFrameworkFixture ? [.linkedFramework("AVFoundation"), .linkedFramework("WebKit")] : [])
    + (useHardwareFixture ? [.linkedFramework("CoreMotion")] : [])
    + (useNetworkFixture ? [.linkedFramework("Security")] : [])
if useMetalFixture {
    swiftSettings.append(.define("QUALIFICATION_METAL"))
    linkerSettings.append(.linkedFramework("Metal"))
}
if ProcessInfo.processInfo.environment["QUALIFICATION_CGTEXT_SOURCE"] == "true" {
    swiftSettings.append(.define("QUALIFICATION_CGTEXT"))
    linkerSettings += [.linkedFramework("CoreGraphics"), .linkedFramework("CoreText")]
}
if ProcessInfo.processInfo.environment["QUALIFICATION_MAPKIT_SOURCE"] == "true" {
    swiftSettings.append(.define("QUALIFICATION_MAPKIT"))
    linkerSettings += [.linkedFramework("MapKit"), .linkedFramework("CoreLocation")]
}
if let section = ProcessInfo.processInfo.environment["QUALIFICATION_KEYCHAIN_SECTION_PATH"] {
    linkerSettings.append(.unsafeFlags([
        "-Xlinker", "-sectcreate", "-Xlinker", "__TEXT", "-Xlinker", "__entitlements",
        "-Xlinker", section,
    ]))
}

let package = Package(
    name: "QualificationProbe",
    platforms: [.iOS(.v17)],
    products: [.library(name: "QualificationProbe", targets: ["QualificationProbe"])],
    targets: [
        .target(name: "QualificationProbe", dependencies: appDependencies,
                swiftSettings: swiftSettings,
                linkerSettings: linkerSettings)
    ] + nativeTargets
)
