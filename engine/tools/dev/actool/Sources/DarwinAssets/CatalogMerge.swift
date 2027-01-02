import AssetKit
import Foundation

/// Prepare actool's input catalogs for AssetKit: AssetKit compiles one catalog, knows imagesets,
/// colorsets and one appiconset, and rejects anything else. Copy every catalog side by side into
/// one temporary catalog, keeping only what AssetKit can compile and listing what was left out.
public enum CatalogMerge {
    public struct DuplicateEntry: Error, CustomStringConvertible {
        public let name: String
        public var description: String { "\(name) is defined in more than one asset catalog" }
    }

    public struct FolderConflict: Error, CustomStringConvertible {
        public let name: String
        public var description: String { "\(name) is a folder in more than one asset catalog with different properties" }
    }

    public struct Prepared {
        /// The merged catalog, inside its own temporary directory.
        public let catalog: URL
        /// Entries left out, as "<catalog>/<relative path>: <reason>".
        /// Only genuinely unsupported content; deselected app icon sets are
        /// dropped silently, like Apple's actool.
        public let skipped: [String]
        /// The --app-icon Icon Composer source, compiled layered by
        /// XCAssetCompiler instead of through the appiconset path.
        public let iconComposer: IconComposerCompiler.Input?
        /// Alternate .icon sources (--alternate-app-icon matches, or every
        /// .icon with --include-all-app-icons), compiled layered as
        /// alternate icons.
        public let alternateIconComposers: [IconComposerCompiler.Input]
    }

    /// - Parameters:
    ///   - appIcon: the primary .appiconset / .icon name (actool's --app-icon).
    ///   - alternateAppIcons: --alternate-app-icon names.
    ///   - includeAllAppIcons: --include-all-app-icons; every app icon asset
    ///     is kept. Apple 27.0 compiles deselected icon sets with no warning
    ///     (IceCubes oracle: catalog with 30 unselected appiconsets, empty
    ///     stdout), so only unsupported content lands in `skipped`.
    public static func prepare(
        _ catalogs: [URL], appIcon: String?,
        alternateAppIcons: Set<String> = [], includeAllAppIcons: Bool = false
    ) throws -> Prepared {
        let fm = FileManager.default
        let merged = fm.temporaryDirectory
            .appendingPathComponent("actool-\(UUID().uuidString)")
            .appendingPathComponent("Merged.xcassets")
        try fm.createDirectory(at: merged, withIntermediateDirectories: true)
        try Data(#"{"info":{"author":"xcode","version":1}}"#.utf8)
            .write(to: merged.appendingPathComponent("Contents.json"))
        var skipped: [String] = []
        var iconComposer: IconComposerCompiler.Input? = nil
        var alternateIconComposers: [IconComposerCompiler.Input] = []

        let unsupportedAssetExtensions: Set<String> = [
            "dataset", "arresourcegroup", "arobject", "arreferenceimage",
            "complicationset", "cubetextureset", "gcdecision", "gcleaderboard",
            "gcleaderboardset", "imagestack", "imagestacklayer", "launchimage",
            "mipset", "spriteatlas", "sticker", "stickerpack", "stickersequence",
            "stickersiconset", "textureset", "universalimagestack", "iconset",
        ]

        func copy(_ dir: URL, into dest: URL, catalog: URL) throws {
            let catNative = SingleSizeIcon.nativePath(catalog)
            let trimmedCat = (catNative.hasSuffix("/") || catNative.hasSuffix("\\"))
                ? String(catNative.dropLast())
                : catNative
            for child in try fm.contentsOfDirectory(at: dir, includingPropertiesForKeys: [.isDirectoryKey])
                .sorted(by: { $0.lastPathComponent < $1.lastPathComponent })
            where child.lastPathComponent != "Contents.json" {
                let target = dest.appendingPathComponent(child.lastPathComponent)
                let childNative = SingleSizeIcon.nativePath(child)
                let relWhere: String
                if childNative.hasPrefix(trimmedCat), childNative.count > trimmedCat.count {
                    let tail = childNative.dropFirst(trimmedCat.count)
                    relWhere = String((tail.hasPrefix("/") || tail.hasPrefix("\\")) ? tail.dropFirst() : tail)
                } else {
                    relWhere = child.lastPathComponent
                }
                let where_ = "\(trimmedCat)/\(relWhere)"
                let isDir = (try? child.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true
                switch child.pathExtension.lowercased() {
                case "imageset":
                    if let format = unsupportedImageFormat(child) {
                        skipped.append("\(where_): .\(format) images are not supported by AssetKit")
                    } else {
                        try place(child, at: target)
                        if try normalizeImageSet(target, where_: where_, skipped: &skipped) {
                            try keyBitmapsAtOneX(target)
                        }
                    }
                case "colorset":
                    if try !copyColorSet(child, to: target) {
                        skipped.append("\(where_): no color defined")
                    }
                case "symbolset":
                    try place(child, at: target)
                case "appiconset":
                    let name = child.deletingPathExtension().lastPathComponent
                    if name == appIcon || includeAllAppIcons || alternateAppIcons.contains(name) {
                        try place(child, at: target)
                        _ = try normalizeImageSet(target, where_: where_, skipped: &skipped)
                    }
                    // Deselected icon sets drop silently, like Apple's.
                case "icon":
                    // Icon Composer source: the one matching --app-icon is
                    // compiled layered as the primary; named alternates and,
                    // with --include-all-app-icons, every .icon compile as
                    // alternate icons. Others drop silently.
                    let name = child.deletingPathExtension().lastPathComponent
                    if name == appIcon {
                        let staged = try normalizeIconComposerIcon(child, in: merged.deletingLastPathComponent())
                        iconComposer = recordIconComposerIcon(staged, appIcon: appIcon)
                    } else if includeAllAppIcons || alternateAppIcons.contains(name) {
                        let staged = try normalizeIconComposerIcon(child, in: merged.deletingLastPathComponent())
                        alternateIconComposers.append(
                            IconComposerCompiler.Input(name: name, directory: staged, idioms: []))
                    }
                case "brandassets":
                    // tvOS app icon image stacks + Top Shelf images: the set
                    // named by --app-icon compiles (AssetKit's
                    // BrandAssetsCompiler); others drop, like deselected
                    // appiconsets.
                    let name = child.deletingPathExtension().lastPathComponent
                    if name == appIcon || appIcon == nil {
                        try place(child, at: target)
                    }
                case "solidimagestack":
                    // visionOS-only: actool 27.0 drops it silently for iphoneos.
                    continue
                case let ext where isDir && !unsupportedAssetExtensions.contains(ext):
                    try fm.createDirectory(at: target, withIntermediateDirectories: true)
                    let folderContents = child.appendingPathComponent("Contents.json")
                    let targetContents = target.appendingPathComponent("Contents.json")
                    // A folder of the same name in two catalogs merges, as in Apple's actool: the first Contents.json stays.
                    // Different properties (provides-namespace) would change what one catalog meant: refused.
                    if fm.fileExists(atPath: SingleSizeIcon.nativePath(folderContents)) {
                        if !fm.fileExists(atPath: SingleSizeIcon.nativePath(targetContents)) {
                            try fm.copyItem(at: folderContents, to: targetContents)
                        } else if folderProperties(folderContents) != folderProperties(targetContents) {
                            throw FolderConflict(name: child.lastPathComponent)
                        }
                    }
                    try copy(child, into: target, catalog: catalog)
                default:
                    skipped.append("\(where_): \(child.pathExtension.isEmpty ? "not an asset" : ".\(child.pathExtension) is not supported by AssetKit")")
                }
            }
        }

        func place(_ source: URL, at target: URL) throws {
            guard !fm.fileExists(atPath: SingleSizeIcon.nativePath(target)) else { throw DuplicateEntry(name: target.lastPathComponent) }
            try fm.copyItem(at: source, to: target)
        }

        /// A folder Contents.json's "properties", empty when it has none.
        func folderProperties(_ contents: URL) -> NSDictionary {
            guard let data = try? Data(contentsOf: contents),
                  let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let properties = json["properties"] as? [String: Any] else { return [:] }
            return properties as NSDictionary
        }

        /// The first source file extension AssetKit cannot read (it reads PNG, JPEG, SVG, PDF, HEIC/HEIF,
        /// plus PSD/TIFF/WebP/GIF/BMP transcoded to PNG during staging).
        func unsupportedImageFormat(_ imageSet: URL) -> String? {
            guard let data = try? Data(contentsOf: imageSet.appendingPathComponent("Contents.json")),
                  let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let images = json["images"] as? [[String: Any]] else { return nil }
            return images.compactMap { ($0["filename"] as? String).map { URL(fileURLWithPath: $0).pathExtension.lowercased() } }
                // HEIC/HEIF decode through libheif's heif-convert; PSD/TIFF/WebP/GIF/BMP transcode to PNG in normalizeImageSet.
                .first { !["png", "jpg", "jpeg", "svg", "pdf", "heic", "heif", "psd", "tif", "tiff", "webp", "gif", "bmp"].contains($0) }
        }

        /// Sniffs actual container magic bytes for every referenced image in a staged `.imageset` or `.appiconset`.
        /// Fixes misnamed assets (e.g. a Photoshop PSD `8BPS` or JPEG saved with a `.png` extension, #74) by
        /// re-keying native containers or transcoding to real PNG, and gracefully drops unreadable entries with
        /// a per-asset diagnostic instead of crashing `swift-png` with SIGILL.
        func normalizeImageSet(_ setDir: URL, where_: String, skipped: inout [String]) throws -> Bool {
            let contentsURL = setDir.appendingPathComponent("Contents.json")
            guard let raw = try? Data(contentsOf: contentsURL),
                  var contents = try? JSONSerialization.jsonObject(with: raw) as? [String: Any],
                  let images = contents["images"] as? [[String: Any]] else {
                return true
            }
            var outImages: [[String: Any]] = []
            var hadAnyFile = false
            var keptAnyFile = false
            var changed = false

            for entry in images {
                guard let filename = entry["filename"] as? String, !filename.isEmpty else {
                    outImages.append(entry)
                    continue
                }
                hadAnyFile = true
                let fileURL = setDir.appendingPathComponent(filename)
                guard fm.fileExists(atPath: SingleSizeIcon.nativePath(fileURL)) else {
                    skipped.append("\(where_)/\(filename): referenced image file is missing")
                    changed = true
                    continue
                }
                let ext = fileURL.pathExtension.lowercased()
                let actual = CatalogMerge.sniffImageContainer(at: fileURL)

                let matchesNative: Bool = switch actual {
                case .png: ext == "png"
                case .jpeg: ext == "jpg" || ext == "jpeg"
                case .heif: ext == "heic" || ext == "heif"
                case .pdf: ext == "pdf"
                case .svg: ext == "svg"
                default: false
                }
                if matchesNative {
                    if case .svg = actual {
                        CatalogMerge.normalizeSVGIntrinsicSize(at: fileURL)
                    }
                    outImages.append(entry)
                    keptAnyFile = true
                    continue
                }

                // Misnamed native AssetKit container (e.g. JPEG saved with a `.png` extension): rename staged copy.
                if let nativeExt = actual.nativeAssetKitExtension {
                    let stem = fileURL.deletingPathExtension().lastPathComponent
                    var newName = "\(stem).\(nativeExt)"
                    if fm.fileExists(atPath: SingleSizeIcon.nativePath(setDir.appendingPathComponent(newName))) {
                        newName = "\(stem)-\(UUID().uuidString.prefix(8)).\(nativeExt)"
                    }
                    let newURL = setDir.appendingPathComponent(newName)
                    try fm.moveItem(at: fileURL, to: newURL)
                    if case .svg = actual {
                        CatalogMerge.normalizeSVGIntrinsicSize(at: newURL)
                    }
                    var updated = entry
                    updated["filename"] = newName
                    outImages.append(updated)
                    keptAnyFile = true
                    changed = true
                    continue
                }

                // Non-native container (e.g. Photoshop PSD `8BPS`, TIFF, WebP, GIF, BMP) or mismatched magic:
                // attempt to transcode to real PNG; if that fails, drop only this representation with a warning.
                let tmpPNG = setDir.appendingPathComponent(".transcode-\(UUID().uuidString).png")
                if CatalogMerge.transcodeToPNG(from: fileURL, to: tmpPNG) {
                    if ext == "png" {
                        try fm.removeItem(at: fileURL)
                        try fm.moveItem(at: tmpPNG, to: fileURL)
                        outImages.append(entry)
                    } else {
                        let stem = fileURL.deletingPathExtension().lastPathComponent
                        var newName = "\(stem).png"
                        if fm.fileExists(atPath: SingleSizeIcon.nativePath(setDir.appendingPathComponent(newName))) {
                            newName = "\(stem)-\(UUID().uuidString.prefix(8)).png"
                        }
                        try fm.removeItem(at: fileURL)
                        try fm.moveItem(at: tmpPNG, to: setDir.appendingPathComponent(newName))
                        var updated = entry
                        updated["filename"] = newName
                        outImages.append(updated)
                        changed = true
                    }
                    keptAnyFile = true
                } else {
                    try? fm.removeItem(at: tmpPNG)
                    skipped.append("\(where_)/\(filename): \(actual.label) container (claimed .\(ext)) could not be decoded or transcoded to PNG")
                    changed = true
                }
            }

            if (hadAnyFile && !keptAnyFile) || (!keptAnyFile && setDir.pathExtension == "appiconset") {
                try? fm.removeItem(at: setDir)
                return false
            }
            if changed {
                contents["images"] = outImages
                try JSONSerialization.data(withJSONObject: contents).write(to: contentsURL)
            }
            return true
        }

        /// A bitmap entry with no scale (Xcode's "Single Scale" set) gets "1x", as Apple's actool keys it: AssetKit
        /// keys it at scale 0, which UIKit never matches ("No image named ..."). Vector sources stay scale-free.
        func keyBitmapsAtOneX(_ imageSet: URL) throws {
            let url = imageSet.appendingPathComponent("Contents.json")
            guard var contents = try JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any],
                  var images = contents["images"] as? [[String: Any]] else { return }
            var changed = false
            for i in images.indices where images[i]["scale"] == nil {
                guard let name = images[i]["filename"] as? String,
                      ["png", "jpg", "jpeg", "heic", "heif"].contains(URL(fileURLWithPath: name).pathExtension.lowercased())
                else { continue }
                images[i]["scale"] = "1x"
                changed = true
            }
            guard changed else { return }
            contents["images"] = images
            try JSONSerialization.data(withJSONObject: contents).write(to: url)
        }

        /// Copies a colorset without its color-less entries (Xcode's empty AccentColor placeholder).
        func copyColorSet(_ source: URL, to target: URL) throws -> Bool {
            let json = try JSONSerialization.jsonObject(with: Data(contentsOf: source.appendingPathComponent("Contents.json")))
            guard var contents = json as? [String: Any], let colors = contents["colors"] as? [[String: Any]] else {
                try place(source, at: target)
                return true
            }
            let defined = colors.filter { $0["color"] != nil }
            guard !defined.isEmpty else { return false }
            try place(source, at: target)
            contents["colors"] = defined
            try JSONSerialization.data(withJSONObject: contents).write(to: target.appendingPathComponent("Contents.json"))
            return true
        }

        for catalog in catalogs {
            if catalog.pathExtension == "icon" {
                // An Icon Composer .icon passed as its own catalog input
                // (SwiftBuild passes folder.iconcomposer.icon paths through).
                let name = catalog.deletingPathExtension().lastPathComponent
                if name == appIcon {
                    let staged = try normalizeIconComposerIcon(catalog, in: merged.deletingLastPathComponent())
                    iconComposer = recordIconComposerIcon(staged, appIcon: appIcon)
                } else if includeAllAppIcons || alternateAppIcons.contains(name) {
                    let staged = try normalizeIconComposerIcon(catalog, in: merged.deletingLastPathComponent())
                    alternateIconComposers.append(
                        IconComposerCompiler.Input(name: name, directory: staged, idioms: []))
                }
                continue
            }
            try copy(catalog, into: merged, catalog: catalog)
        }
        return Prepared(catalog: merged, skipped: skipped, iconComposer: iconComposer,
                        alternateIconComposers: alternateIconComposers)
    }

    /// Normalizes Icon Composer `"automatic"` fill strings (emitted by Xcode 26 `.icon` bundles, e.g. VLC)
    /// into AssetKit's supported `{"automatic-gradient": ...}` object in a temporary staged copy.
    static func normalizeIconComposerIcon(_ icon: URL, in tempRoot: URL) throws -> URL {
        let jsonURL = icon.appendingPathComponent("icon.json")
        guard let raw = try? Data(contentsOf: jsonURL),
              let parsed = try? JSONSerialization.jsonObject(with: raw) as? [String: Any] else {
            return icon
        }
        var changed = false
        func rewrite(_ value: Any, appearance: String?) -> Any {
            if let dict = value as? [String: Any] {
                var out = dict
                let app = (dict["appearance"] as? String) ?? appearance
                if let fill = dict["fill"] as? String, fill == "automatic" {
                    let color = app == "dark" ? "srgb:0.11,0.11,0.12,1.0" : "srgb:1.0,1.0,1.0,1.0"
                    out["fill"] = ["automatic-gradient": color]
                    changed = true
                }
                if let specs = dict["fill-specializations"] as? [Any] {
                    out["fill-specializations"] = specs.map { item -> Any in
                        guard var spec = item as? [String: Any] else { return item }
                        let specApp = (spec["appearance"] as? String) ?? app
                        if let val = spec["value"] as? String, val == "automatic" {
                            let color = specApp == "dark" ? "srgb:0.11,0.11,0.12,1.0" : "srgb:1.0,1.0,1.0,1.0"
                            spec["value"] = ["automatic-gradient": color]
                            changed = true
                        }
                        return spec
                    }
                }
                for (k, v) in out where k != "fill" && k != "fill-specializations" {
                    out[k] = rewrite(v, appearance: app)
                }
                return out
            }
            if let arr = value as? [Any] {
                return arr.map { rewrite($0, appearance: appearance) }
            }
            return value
        }
        let rewritten = rewrite(parsed, appearance: nil)
        guard changed else { return icon }
        let fm = FileManager.default
        let staged = tempRoot
            .appendingPathComponent("icons-\(UUID().uuidString)")
            .appendingPathComponent(icon.lastPathComponent)
        try fm.createDirectory(at: staged, withIntermediateDirectories: true)
        for child in try fm.contentsOfDirectory(at: icon, includingPropertiesForKeys: nil)
        where child.lastPathComponent != "icon.json" {
            let dst = staged.appendingPathComponent(child.lastPathComponent)
            do {
                try fm.createSymbolicLink(at: dst, withDestinationURL: child)
            } catch {
                #if os(Windows)
                try fm.copyItem(at: child, to: dst)
                #else
                throw error
                #endif
            }
        }
        let encoded = try JSONSerialization.data(withJSONObject: rewritten, options: [.sortedKeys])
        try encoded.write(to: staged.appendingPathComponent("icon.json"))
        return staged
    }

    /// Records an Icon Composer `.icon` as the layered app-icon input when
    /// `--app-icon` is set; the caller has already matched the name.
    /// Idioms are filled in by the caller from actool's --target-device flags.
    static func recordIconComposerIcon(
        _ icon: URL, appIcon: String?
    ) -> IconComposerCompiler.Input? {
        guard let appIcon else { return nil }
        return IconComposerCompiler.Input(name: appIcon, directory: icon, idioms: [])
    }

    enum ImageContainer: Equatable {
        case png, jpeg, heif, pdf, svg, psd, tiff, webp, gif, bmp
        case unknown([UInt8])

        var nativeAssetKitExtension: String? {
            switch self {
            case .png: return "png"
            case .jpeg: return "jpg"
            case .heif: return "heic"
            case .pdf: return "pdf"
            case .svg: return "svg"
            default: return nil
            }
        }

        var label: String {
            switch self {
            case .png: return "PNG"
            case .jpeg: return "JPEG"
            case .heif: return "HEIF/HEIC"
            case .pdf: return "PDF"
            case .svg: return "SVG"
            case .psd: return "Photoshop PSD (8BPS)"
            case .tiff: return "TIFF"
            case .webp: return "WebP"
            case .gif: return "GIF"
            case .bmp: return "BMP"
            case .unknown(let bytes):
                let hex = bytes.map { String(format: "%02x", $0) }.joined(separator: " ")
                return "unrecognized [\(hex)]"
            }
        }
    }

    static func sniffImageContainer(at url: URL) -> ImageContainer {
        guard let fh = try? FileHandle(forReadingFrom: url) else { return .unknown([]) }
        defer { try? fh.close() }
        let bytes = [UInt8](fh.readData(ofLength: 64))
        if bytes.count >= 8 && bytes.prefix(8).elementsEqual([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
            return .png
        }
        if bytes.count >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
            return .jpeg
        }
        if bytes.count >= 12 && bytes[4] == 0x66 && bytes[5] == 0x74 && bytes[6] == 0x79 && bytes[7] == 0x70 {
            // Only classify ISO-BMFF ftyp boxes with HEIF/HEIC major brands as .heif so AVIF,
            // JPEG 2000, JPEG XL, and MP4 are not misrouted to heif-convert.
            let brand = String(decoding: bytes[8..<12], as: UTF8.self)
            let heifBrands: Set<String> = [
                "heic", "heix", "hevc", "hevx", "heim", "heis", "hevm", "hevs", "mif1", "msf1",
            ]
            if heifBrands.contains(brand) {
                return .heif
            }
        }
        if bytes.count >= 5 && bytes.prefix(5).elementsEqual([0x25, 0x50, 0x44, 0x46, 0x2D]) {
            return .pdf
        }
        if bytes.count >= 4 && bytes.prefix(4).elementsEqual([0x38, 0x42, 0x50, 0x53]) {
            return .psd
        }
        if bytes.count >= 4 && (bytes.prefix(4).elementsEqual([0x49, 0x49, 0x2A, 0x00]) ||
                                bytes.prefix(4).elementsEqual([0x4D, 0x4D, 0x00, 0x2A])) {
            return .tiff
        }
        if bytes.count >= 12 && bytes.prefix(4).elementsEqual([0x52, 0x49, 0x46, 0x46]) &&
           bytes[8..<12].elementsEqual([0x57, 0x45, 0x42, 0x50]) {
            return .webp
        }
        if bytes.count >= 6 && (bytes.prefix(6).elementsEqual([0x47, 0x49, 0x46, 0x38, 0x37, 0x61]) ||
                                bytes.prefix(6).elementsEqual([0x47, 0x49, 0x46, 0x38, 0x39, 0x61])) {
            return .gif
        }
        if bytes.count >= 2 && bytes[0] == 0x42 && bytes[1] == 0x4D {
            return .bmp
        }
        // Check SVG text header (stripping optional UTF-8 BOM and leading whitespace).
        var textSlice = bytes[...]
        if textSlice.count >= 3 && textSlice.prefix(3).elementsEqual([0xEF, 0xBB, 0xBF]) {
            textSlice = textSlice.dropFirst(3)
        }
        if let prefix = String(bytes: textSlice, encoding: .utf8)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased(),
           prefix.hasPrefix("<svg") || prefix.hasPrefix("<?xml") || prefix.hasPrefix("<!doctype svg") || prefix.hasPrefix("<!--") {
            return .svg
        }
        return .unknown(Array(bytes.prefix(8)))
    }

    #if os(Windows)
    private static func findExecutableOnPath(_ names: [String]) -> String? {
        let fm = FileManager.default
        let env = ProcessInfo.processInfo.environment
        let sep: Character = ";"
        let pathVal = env.first { $0.key.caseInsensitiveCompare("PATH") == .orderedSame }?.value ?? ""
        for dir in pathVal.split(separator: sep).map(String.init) where !dir.isEmpty {
            let dirURL = URL(fileURLWithPath: dir, isDirectory: true)
            for name in names {
                let candidate = dirURL.appendingPathComponent(name)
                let p = SingleSizeIcon.nativePath(candidate)
                if fm.isExecutableFile(atPath: p) {
                    return p
                }
            }
        }
        return nil
    }
    #endif

    private static func transcodeToPNG(from source: URL, to destination: URL) -> Bool {
        let fm = FileManager.default
        let srcPath = SingleSizeIcon.nativePath(source)
        let dstPath = SingleSizeIcon.nativePath(destination)
        let pyScript = "import sys; from PIL import Image; Image.open(sys.argv[1]).convert('RGBA').save(sys.argv[2], 'PNG')"
        var attempts: [(String, [String])] = []
        #if os(Windows)
        // Guard against ImageMagick `coder:path` injection on colons beyond the Windows drive prefix.
        let safeForMagick = !srcPath.dropFirst(2).contains(":") && !dstPath.dropFirst(2).contains(":")
        if let py = findExecutableOnPath(["python3.exe", "python.exe"]) {
            attempts.append((py, ["-c", pyScript, srcPath, dstPath]))
        }
        if safeForMagick, let magick = findExecutableOnPath(["magick.exe", "convert.exe"]) {
            attempts.append((magick, ["\(srcPath)[0]", "png:\(dstPath)"]))
        }
        #else
        let safeForMagick = !srcPath.contains(":") && !dstPath.contains(":")
        attempts = [
            ("/usr/bin/python3", ["-c", pyScript, srcPath, dstPath]),
            ("/usr/bin/env", ["python3", "-c", pyScript, srcPath, dstPath]),
        ]
        if safeForMagick {
            attempts.append(("/usr/bin/magick", ["\(srcPath)[0]", "png:\(dstPath)"]))
            attempts.append(("/usr/bin/convert", ["\(srcPath)[0]", "png:\(dstPath)"]))
        }
        #endif
        for (exe, args) in attempts {
            guard fm.isExecutableFile(atPath: exe) else { continue }
            try? fm.removeItem(at: destination)
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: exe)
            proc.arguments = args
            proc.standardOutput = FileHandle.nullDevice
            proc.standardError = FileHandle.nullDevice
            do {
                try proc.run()
                proc.waitUntilExit()
                if proc.terminationStatus == 0,
                   case .png = sniffImageContainer(at: destination) {
                    return true
                }
            } catch {
                // Fall through to clean up any partial output and try the next transcoder.
            }
            try? fm.removeItem(at: destination)
        }
        return false
    }

    nonisolated(unsafe) private static let svgTagRe = try? NSRegularExpression(
        pattern: "<svg\\b[^>]*>", options: [.caseInsensitive, .dotMatchesLineSeparators])
    nonisolated(unsafe) private static let svgUnitRe = try? NSRegularExpression(
        pattern: "(\\b(?:width|height)\\s*=\\s*[\"']\\s*[0-9]+(?:\\.[0-9]+)?)(?:dp|dip|sp)(\\s*[\"'])",
        options: [.caseInsensitive])
    nonisolated(unsafe) private static let svgViewBoxRe = try? NSRegularExpression(
        pattern: "\\bviewBox\\s*=", options: [.caseInsensitive])
    nonisolated(unsafe) private static let svgViewportWidthRe = try? NSRegularExpression(
        pattern: "\\bviewportWidth\\s*=\\s*[\"']\\s*([0-9]+(?:\\.[0-9]+)?)\\s*[\"']",
        options: [.caseInsensitive])
    nonisolated(unsafe) private static let svgViewportHeightRe = try? NSRegularExpression(
        pattern: "\\bviewportHeight\\s*=\\s*[\"']\\s*([0-9]+(?:\\.[0-9]+)?)\\s*[\"']",
        options: [.caseInsensitive])

    /// Normalizes Android-authored / non-CSS root `<svg>` intrinsic sizing attributes on a staged
    /// catalog copy so AssetKit can determine its intrinsic size, matching Apple's `actool`:
    /// - Converts `dp` / `dip` / `sp` length suffixes on `width` and `height` to `px`.
    /// - Synthesizes `viewBox="0 0 <vw> <vh>"` from `viewportWidth` / `viewportHeight` when `viewBox` is absent.
    private static func normalizeSVGIntrinsicSize(at url: URL) {
        guard var text = try? String(contentsOf: url, encoding: .utf8),
              let svgRe = svgTagRe else { return }
        let fullNS = text as NSString
        guard let match = svgRe.firstMatch(in: text, range: NSRange(location: 0, length: fullNS.length)),
              let tagRange = Range(match.range, in: text) else {
            return
        }
        let origTag = String(text[tagRange])
        var tag = origTag

        // 1. Convert Android dp/dip/sp units on width/height attributes to CSS px (1:1 pt/px).
        if let unitRe = svgUnitRe {
            let ns = tag as NSString
            tag = unitRe.stringByReplacingMatches(
                in: tag,
                range: NSRange(location: 0, length: ns.length),
                withTemplate: "$1px$2"
            )
        }

        // 2. If viewBox is absent, synthesize it from viewportWidth / viewportHeight (Android VectorDrawable exports).
        let tagNS = tag as NSString
        let hasViewBox = svgViewBoxRe?.firstMatch(in: tag, range: NSRange(location: 0, length: tagNS.length)) != nil
        if !hasViewBox {
            func numericAttr(_ re: NSRegularExpression?) -> String? {
                guard let re else { return nil }
                let ns = tag as NSString
                guard let m = re.firstMatch(in: tag, range: NSRange(location: 0, length: ns.length)),
                      let r = Range(m.range(at: 1), in: tag) else { return nil }
                return String(tag[r])
            }
            if let vw = numericAttr(svgViewportWidthRe), let vh = numericAttr(svgViewportHeightRe),
               let vwNum = Double(vw), let vhNum = Double(vh), vwNum > 0, vhNum > 0 {
                let insertIdx = tag.hasSuffix("/>")
                    ? tag.index(tag.endIndex, offsetBy: -2)
                    : tag.index(before: tag.endIndex)
                tag.insert(contentsOf: " viewBox=\"0 0 \(vw) \(vh)\"", at: insertIdx)
            }
        }

        guard tag != origTag else { return }
        text.replaceSubrange(tagRange, with: tag)
        try? Data(text.utf8).write(to: url)
    }
}
