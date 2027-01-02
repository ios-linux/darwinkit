import Foundation
import PackLib
import XUtils

struct XCFrameworkSlice: Decodable {
    let libraryIdentifier: String
    let libraryPath: String
    let supportedArchitectures: [String]
    let supportedPlatform: String
    let supportedPlatformVariant: String?

    private enum CodingKeys: String, CodingKey {
        case libraryIdentifier = "LibraryIdentifier"
        case libraryPath = "LibraryPath"
        case supportedArchitectures = "SupportedArchitectures"
        case supportedPlatform = "SupportedPlatform"
        case supportedPlatformVariant = "SupportedPlatformVariant"
    }

    private struct Manifest: Decodable {
        let libraries: [XCFrameworkSlice]

        enum CodingKeys: String, CodingKey {
            case libraries = "AvailableLibraries"
        }
    }

    static func resolve(in container: URL, name: String, destination: AppleBuildDestination) throws -> URL {
        let root = container.resolvingSymlinksInPath().standardizedFileURL
        let plist = root.appendingPathComponent("Info.plist")
        try ResourceOutput.requireFile(plist)
        let manifest = try PropertyListDecoder().decode(Manifest.self, from: Data(contentsOf: plist))
        let variant = destination.platform.xcframeworkPlatformVariant
        let matches = manifest.libraries.filter {
            destination.platform.matchesXCFrameworkPlatform($0.supportedPlatform)
                && $0.supportedPlatformVariant == variant
                && $0.supportedArchitectures.contains(destination.architecture)
        }
        guard matches.count == 1, let slice = matches.first else {
            throw StringError("\(container.nativeFileSystemPath): expected one slice for \(destination.clangTriple), found \(matches.count).")
        }
        let identifier = slice.libraryIdentifier
        guard !["", ".", ".."].contains(identifier), !identifier.contains("/"), !identifier.contains("\\"),
              slice.libraryPath == "\(name).framework" else {
            throw StringError("Invalid framework layout in \(container.nativeFileSystemPath) for \(name).")
        }
        let directory = root.appendingPathComponent(identifier)
        try ResourceOutput.requireDirectory(directory)
        let framework = directory.appendingPathComponent(slice.libraryPath)
        try ResourceOutput.requireDirectory(framework)
        return framework
    }
}
