import Testing
import Foundation

@Test(.requiresXcode) func validateXcode() {
    let xcode = TestXcode.current()
    #if os(macOS)
    let required = xcode.appending(path: "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/swift")
    #else
    // On Linux, xtool never executes macOS toolchain binaries; it consumes the SDKs and Swift runtime libraries.
    let required = xcode.appending(path: "Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift")
    #endif
    #expect(
        FileManager.default.fileExists(atPath: required.path),
        "Invalid or unrecognized layout for Xcode.app at \(xcode.path)"
    )
}
