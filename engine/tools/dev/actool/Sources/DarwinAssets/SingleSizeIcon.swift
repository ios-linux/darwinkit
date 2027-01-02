import AssetKit
import Foundation
import PNG

// Xcode 14+ app icons are one 1024 pt "universal" image with no scale; actool
// derives everything from it. AssetKit keys renditions per idiom and per
// appearance, so rewrite that form into the exact shape Apple's actool
// compiles for it (verified against Apple's actool 27.0 output for the NNW
// catalog, oracle/nnwcar/apple, and the IceCubes alternate-icon oracle):
//
// - one 1024x1024 1x entry per target device and appearance variant
//   (default, dark, tinted), source filenames kept: actool stores them in
//   the CSI name field,
// - loose <Name>60x60@2x.png (120 px) and <Name>76x76@2x~ipad.png (152 px)
//   downsamples for the primary icon only (gated on target idioms), as Apple
//   writes for this form (alternate icons get no loose files),
// - an AppIconBundle with Apple's partial-plist shape for the primary.
//
// Every single-size .appiconset in the catalog is expanded — the primary and
// the alternate sets (actool --alternate-app-icon / --include-all-app-icons)
// share the form. Multiplatform sets that mix a universal iOS single-size icon
// with classic macOS icons filter to the active target idioms first. Classic
// appiconsets that list every size are left untouched.
public enum SingleSizeIcon {
    public struct InvalidIconImageError: Error, CustomStringConvertible, Sendable {
        public let message: String
        public var description: String { message }
    }

    /// Returns the native OS path (`C:\...` on Windows, POSIX path on Linux/macOS).
    public static func nativePath(_ url: URL) -> String {
        #if os(Windows)
        if let fsPath = url.withUnsafeFileSystemRepresentation({ $0.map { String(cString: $0) } }),
           !fsPath.isEmpty {
            return fsPath
        }
        #endif
        return url.path
    }

    /// Builds an ld64-style dependency_info payload (0x00 version, 0x10 inputs, 0x40 outputs)
    /// recursively enumerating every interior file and subdirectory inside catalog inputs so
    /// SwiftBuild/llbuild reliably triggers incremental rebuilds on interior asset edits.
    public static func buildDependencyInfo(
        toolVersion: String,
        inputs: [URL],
        outputs: [URL]
    ) -> Data {
        let fm = FileManager.default
        var deps = Data([0x00]) + Data(toolVersion.utf8) + Data([0])
        var seenInputs: Set<String> = []
        func appendInput(_ url: URL) {
            let p = nativePath(url)
            if seenInputs.insert(p).inserted {
                deps += Data([0x10]) + Data(p.utf8) + Data([0])
            }
        }
        for input in inputs {
            appendInput(input)
            var isDir: ObjCBool = false
            guard fm.fileExists(atPath: nativePath(input), isDirectory: &isDir), isDir.boolValue,
                  let enumerator = fm.enumerator(
                    at: input,
                    includingPropertiesForKeys: nil,
                    options: [.skipsHiddenFiles]
                  ) else {
                continue
            }
            var children: [URL] = []
            for case let child as URL in enumerator {
                children.append(child)
            }
            for child in children.sorted(by: { nativePath($0) < nativePath($1) }) {
                appendInput(child)
            }
        }
        for url in outputs {
            deps += Data([0x40]) + Data(nativePath(url).utf8) + Data([0])
        }
        return deps
    }

    /// Filters an `.appiconset`'s `images` array to entries targeting `idioms`, so Xcode 15/16+
    /// multiplatform AppIcons (mixing a universal 1024x1024 iOS icon with classic macOS sizes)
    /// expand cleanly for iOS while leaving classic macOS icons untouched.
    private static func relevantImages(_ images: [[String: Any]], for idioms: [String]) -> [[String: Any]] {
        let targets = Set(idioms.map { $0.lowercased() })
        let wantsIOS = targets.contains("iphone") || targets.contains("ipad") || targets.contains("universal")
        let wantsMac = targets.contains("mac")
        let wantsWatch = targets.contains("watch")
        let wantsTV = targets.contains("tv")
        let wantsVision = targets.contains("vision") || targets.contains("reality")

        return images.filter { entry in
            if let platform = (entry["platform"] as? String)?.lowercased() {
                switch platform {
                case "ios": return wantsIOS
                case "macos", "osx": return wantsMac
                case "watchos": return wantsWatch
                case "tvos": return wantsTV
                case "xros", "visionos": return wantsVision
                default: return targets.contains(platform)
                }
            }
            if let idiom = (entry["idiom"] as? String)?.lowercased() {
                switch idiom {
                case "iphone", "ipad", "ios-marketing": return wantsIOS
                case "mac": return wantsMac
                case "watch", "watch-marketing": return wantsWatch
                case "tv", "tv-marketing": return wantsTV
                case "universal":
                    return wantsIOS || (!wantsMac && !wantsWatch && !wantsTV)
                default:
                    return targets.contains(idiom)
                }
            }
            return true
        }
    }

    /// Returns `catalog` itself (mutated in place when `inPlace` is true), or an expanded
    /// copy under a temporary directory when it contains single-size appiconsets, plus the
    /// primary icon's bundle (`--app-icon` name) or nil. `idioms` are actool's
    /// `--target-device` values.
    public static func expandIfNeeded(
        catalog: URL, appIcon: String?, idioms: [String], inPlace: Bool = false
    ) throws -> (URL, AppIconBundle?) {
        let fm = FileManager.default
        let rootStd = catalog.standardizedFileURL.pathComponents
        let rootRes = catalog.resolvingSymlinksInPath().standardizedFileURL.pathComponents
        var single: [(relComponents: [String], set: URL, images: [[String: Any]], base: String)] = []
        if let enumerator = fm.enumerator(
            at: catalog,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsHiddenFiles]
        ) {
            var iconSets: [URL] = []
            for case let entry as URL in enumerator where entry.pathExtension == "appiconset" {
                iconSets.append(entry)
                enumerator.skipDescendants()
            }
            for iconSet in iconSets.sorted(by: { nativePath($0) < nativePath($1) }) {
                let contentsURL = iconSet.appendingPathComponent("Contents.json")
                guard fm.fileExists(atPath: nativePath(contentsURL)),
                      let contents = try JSONSerialization.jsonObject(with: Data(contentsOf: contentsURL)) as? [String: Any],
                      let allImages = contents["images"] as? [[String: Any]]
                else { continue }
                let images = relevantImages(allImages, for: idioms)
                guard !images.isEmpty,
                      images.allSatisfy({
                          $0["idiom"] as? String == "universal"
                              && $0["scale"] == nil
                              && $0["size"] as? String == "1024x1024"
                      }),
                      let base = images.first(where: { $0["appearances"] == nil }),
                      let baseFilename = base["filename"] as? String
                else { continue }
                // An empty single-size set (no filename entries anywhere) is an
                // Xcode placeholder: Apple compiles it to nothing, silently.
                guard images.contains(where: { $0["filename"] != nil }) else { continue }
                let setStd = iconSet.standardizedFileURL.pathComponents
                let setRes = iconSet.resolvingSymlinksInPath().standardizedFileURL.pathComponents
                let relComponents: [String]
                if setStd.count > rootStd.count && Array(setStd.prefix(rootStd.count)) == rootStd {
                    relComponents = Array(setStd.dropFirst(rootStd.count))
                } else if setRes.count > rootRes.count && Array(setRes.prefix(rootRes.count)) == rootRes {
                    relComponents = Array(setRes.dropFirst(rootRes.count))
                } else {
                    relComponents = [iconSet.lastPathComponent]
                }
                single.append((relComponents, iconSet, images, baseFilename))
            }
        }
        guard !single.isEmpty else { return (catalog, nil) }

        let expanded: URL
        if inPlace {
            expanded = catalog
        } else {
            // Copy the catalog once when caller did not hand us a disposable staging copy.
            let work = fm.temporaryDirectory.appendingPathComponent("xcassets-\(UUID().uuidString)")
            try fm.createDirectory(at: work, withIntermediateDirectories: true)
            expanded = work.appendingPathComponent(catalog.lastPathComponent)
            try fm.copyItem(at: catalog, to: expanded)
        }

        var primaryBundle: AppIconBundle?
        for item in single {
            let setName = item.set.deletingPathExtension().lastPathComponent
            let outSet = item.relComponents.reduce(expanded) { $0.appendingPathComponent($1) }
            // Entries matching Apple's compiled shape: every variant keyed once
            // per target idiom, source filename preserved (actool puts it in the
            // CSI name field; assetutil surfaces it as RenditionName).
            let entries: [[String: Any]] = idioms.flatMap { idiom in
                item.images.filter { $0["filename"] != nil }.map { image in
                    image.merging(["idiom": idiom, "scale": "1x"]) { $1 }
                }
            }
            let newContents: [String: Any] = [
                "images": entries,
                "info": ["author": "xcode", "version": 1],
            ]
            try JSONSerialization.data(withJSONObject: newContents, options: [.prettyPrinted, .sortedKeys])
                .write(to: outSet.appendingPathComponent("Contents.json"))
            if setName == appIcon {
                primaryBundle = try primaryAppIconBundle(
                    set: outSet, name: setName, baseFilename: item.base, idioms: idioms)
            }
        }
        return (expanded, primaryBundle)
    }

    /// The primary icon's loose downsamples and partial-plist glue.
    private static func primaryAppIconBundle(
        set: URL, name: String, baseFilename: String, idioms: [String]
    ) throws -> AppIconBundle {
        let sourceURL = set.appendingPathComponent(baseFilename)
        let decoded = try PNGSource.decodeBGRA(Data(contentsOf: sourceURL))

        let targets = Set(idioms.map { $0.lowercased() })
        let hasIPhone = targets.contains("iphone") || targets.contains("universal")
        let hasIPad = targets.contains("ipad") || targets.contains("universal")

        // Loose PNGs Apple writes for this form: the home-screen sizes for active iOS idioms.
        var looseSpecs: [(points: Double, scale: Int, file: String)] = []
        if hasIPhone {
            looseSpecs.append((60, 2, "\(name)60x60@2x.png"))
        }
        if hasIPad {
            looseSpecs.append((76, 2, "\(name)76x76@2x~ipad.png"))
        }

        var loose: [LooseFile] = []
        for spec in looseSpecs {
            let side = Int((spec.points * Double(spec.scale)).rounded())
            // Downsample directly from premultiplied BGRA8 (handles both square and non-square
            // inputs without crashing, and avoids a 1M-pixel un-premultiply/re-premultiply round-trip).
            let down = try downsamplePremultipliedBGRA(
                decoded.bgra8,
                width: Int(decoded.width),
                height: Int(decoded.height),
                to: side,
                height: side
            )
            let image = PNG.Image(
                packing: down, size: (side, side),
                layout: .init(format: .rgba8(palette: [], fill: nil)))
            let file = FileManager.default.temporaryDirectory
                .appendingPathComponent("icon-\(UUID().uuidString)-\(spec.file)")
            defer { try? FileManager.default.removeItem(at: file) }
            try image.compress(path: nativePath(file), level: 4)
            let data = try Data(contentsOf: file)
            loose.append(LooseFile(name: spec.file, data: data))
        }

        var additions: [String: any Sendable] = [:]
        if hasIPhone {
            additions["CFBundleIcons"] = [
                "CFBundlePrimaryIcon": [
                    "CFBundleIconFiles": ["\(name)60x60"],
                    "CFBundleIconName": name,
                ] as [String: any Sendable],
            ] as [String: any Sendable]
        }
        if hasIPad {
            let ipadFiles = hasIPhone ? ["\(name)60x60", "\(name)76x76"] : ["\(name)76x76"]
            additions["CFBundleIcons~ipad"] = [
                "CFBundlePrimaryIcon": [
                    "CFBundleIconFiles": ipadFiles,
                    "CFBundleIconName": name,
                ] as [String: any Sendable],
            ] as [String: any Sendable]
        }
        return AppIconBundle(
            primaryIconName: name,
            infoPlistAdditions: additions,
            looseFiles: loose)
    }

    /// Area-average downsample directly from premultiplied 8-bit BGRA pixels into straight RGBA.
    /// Supports both square and rectangular source/destination dimensions and throws a structured
    /// error instead of crashing on invalid buffer sizes.
    static func downsamplePremultipliedBGRA(
        _ bgra: [UInt8], width srcW: Int, height srcH: Int, to dstW: Int, height dstH: Int
    ) throws -> [PNG.RGBA<UInt8>] {
        guard srcW > 0, srcH > 0, dstW > 0, dstH > 0 else {
            throw InvalidIconImageError(
                message: "invalid icon image dimensions: \(srcW)x\(srcH) -> \(dstW)x\(dstH)")
        }
        let (pixelCount, ov1) = srcW.multipliedReportingOverflow(by: srcH)
        let (neededBytes, ov2) = pixelCount.multipliedReportingOverflow(by: 4)
        guard !ov1, !ov2, bgra.count >= neededBytes else {
            throw InvalidIconImageError(
                message: "BGRA8 buffer too small (\(bgra.count) bytes) for \(srcW)x\(srcH) icon")
        }
        var out: [PNG.RGBA<UInt8>] = []
        out.reserveCapacity(dstW * dstH)
        bgra.withUnsafeBufferPointer { ptr in
            for y in 0..<dstH {
                let y0 = y * srcH / dstH
                let y1 = min(srcH, max(y0 + 1, (y + 1) * srcH / dstH))
                for x in 0..<dstW {
                    let x0 = x * srcW / dstW
                    let x1 = min(srcW, max(x0 + 1, (x + 1) * srcW / dstW))
                    var r = 0, g = 0, b = 0, a = 0, count = 0
                    for sy in y0..<y1 {
                        var off = (sy * srcW + x0) * 4
                        let end = (sy * srcW + x1) * 4
                        while off < end {
                            b += Int(ptr[off])
                            g += Int(ptr[off + 1])
                            r += Int(ptr[off + 2])
                            a += Int(ptr[off + 3])
                            count += 1
                            off += 4
                        }
                    }
                    let outAlpha = count > 0 ? a / count : 0
                    if outAlpha == 0 || a == 0 {
                        out.append(PNG.RGBA(0, 0, 0, 0))
                    } else {
                        let outR = UInt8(min(255, (r * 255) / a))
                        let outG = UInt8(min(255, (g * 255) / a))
                        let outB = UInt8(min(255, (b * 255) / a))
                        out.append(PNG.RGBA(outR, outG, outB, UInt8(outAlpha)))
                    }
                }
            }
        }
        return out
    }

    /// Square convenience overload delegating to the rectangular BGRA8 downsampler.
    static func downsamplePremultipliedBGRA(
        _ bgra: [UInt8], from n: Int, to m: Int
    ) throws -> [PNG.RGBA<UInt8>] {
        try downsamplePremultipliedBGRA(bgra, width: n, height: n, to: m, height: m)
    }

    /// Un-premultiplies 8-bit BGRA pixels into straight RGBA for the
    /// alpha-preserving downsampler.
    static func straightRGBA(premultipliedBGRA: [UInt8]) -> [PNG.RGBA<UInt8>] {
        var out: [PNG.RGBA<UInt8>] = []
        out.reserveCapacity(premultipliedBGRA.count / 4)
        var i = 0
        while i < premultipliedBGRA.count {
            let b = premultipliedBGRA[i], g = premultipliedBGRA[i + 1]
            let r = premultipliedBGRA[i + 2], a = premultipliedBGRA[i + 3]
            let alpha = Int(a)
            let unpre: (Int) -> UInt8 = { channel in
                alpha == 0 ? 0 : UInt8(min(255, channel * 255 / alpha))
            }
            out.append(PNG.RGBA(unpre(Int(r)), unpre(Int(g)), unpre(Int(b)), a))
            i += 4
        }
        return out
    }

    /// Area-average downsample of a square RGBA image, preserving alpha
    /// (premultiplied accumulate, then un-premultiply per target pixel).
    static func downsampleRGBA(
        _ src: [PNG.RGBA<UInt8>], from n: Int, to m: Int
    ) -> [PNG.RGBA<UInt8>] {
        var out: [PNG.RGBA<UInt8>] = []
        out.reserveCapacity(m * m)
        for y in 0..<m {
            let y0 = y * n / m, y1 = max(y0 + 1, (y + 1) * n / m)
            for x in 0..<m {
                let x0 = x * n / m, x1 = max(x0 + 1, (x + 1) * n / m)
                var r = 0, g = 0, b = 0, a = 0, count = 0
                for sy in y0..<y1 {
                    for sx in x0..<x1 {
                        let p = src[sy * n + sx], alpha = Int(p.a)
                        r += Int(p.r) * alpha; g += Int(p.g) * alpha; b += Int(p.b) * alpha
                        a += alpha; count += 1
                    }
                }
                let outAlpha = a / count
                let unpre: (Int) -> UInt8 = { channel in
                    outAlpha == 0 ? 0 : UInt8(min(255, (channel / count) * 255 / outAlpha))
                }
                out.append(PNG.RGBA(unpre(r), unpre(g), unpre(b), UInt8(outAlpha)))
            }
        }
        return out
    }
}
