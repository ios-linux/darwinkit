import Foundation
import PNG
import Testing
@testable import DarwinAssets

@Suite("DarwinAssets")
struct DarwinAssetsTests {
    private func makeSolidPNG(width: Int, height: Int) throws -> Data {
        let pixels = [PNG.RGBA<UInt8>](repeating: PNG.RGBA(0x33, 0x66, 0x99, 0xFF), count: width * height)
        let image = PNG.Image(
            packing: pixels,
            size: (width, height),
            layout: .init(format: .rgba8(palette: [], fill: nil))
        )
        let tmp = FileManager.default.temporaryDirectory
            .appendingPathComponent("darwinassets-test-\(UUID().uuidString).png")
        defer { try? FileManager.default.removeItem(at: tmp) }
        try image.compress(path: SingleSizeIcon.nativePath(tmp), level: 1)
        return try Data(contentsOf: tmp)
    }

    private func makeSolidPNG(side: Int) throws -> Data {
        try makeSolidPNG(width: side, height: side)
    }

    @Test func buildDependencyInfoRecursivelyIncludesInteriorCatalogFiles() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("actool-depinfo-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let catalog = root.appendingPathComponent("Assets.xcassets", isDirectory: true)
        let imgSet = catalog.appendingPathComponent("Logo.imageset", isDirectory: true)
        try FileManager.default.createDirectory(at: imgSet, withIntermediateDirectories: true)
        let contentsJSON = imgSet.appendingPathComponent("Contents.json")
        let pngFile = imgSet.appendingPathComponent("logo.png")
        try Data("{\"info\":{\"version\":1,\"author\":\"xcode\"}}".utf8).write(to: contentsJSON)
        try Data([0x89, 0x50, 0x4E, 0x47]).write(to: pngFile)

        let carOut = root.appendingPathComponent("Assets.car")
        let data = SingleSizeIcon.buildDependencyInfo(
            toolVersion: "actool-test",
            inputs: [catalog],
            outputs: [carOut]
        )

        var inputsFound: [String] = []
        var outputsFound: [String] = []
        var idx = 0
        let bytes = [UInt8](data)
        while idx < bytes.count {
            let op = bytes[idx]
            idx += 1
            let start = idx
            while idx < bytes.count && bytes[idx] != 0 { idx += 1 }
            let str = String(decoding: bytes[start..<idx], as: UTF8.self)
            idx += 1
            if op == 0x10 { inputsFound.append(str) }
            if op == 0x40 { outputsFound.append(str) }
        }

        #expect(inputsFound.contains(SingleSizeIcon.nativePath(catalog)))
        #expect(inputsFound.contains(SingleSizeIcon.nativePath(contentsJSON)))
        #expect(inputsFound.contains(SingleSizeIcon.nativePath(pngFile)))
        #expect(outputsFound == [SingleSizeIcon.nativePath(carOut)])
    }

    @Test func singleSizeIconDiscoversNestedAppIconSetPreservingSubdir() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("actool-nested-icon-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let catalog = root.appendingPathComponent("Assets.xcassets", isDirectory: true)
        let nestedSet = catalog.appendingPathComponent("Icons/AppIcon.appiconset", isDirectory: true)
        try FileManager.default.createDirectory(at: nestedSet, withIntermediateDirectories: true)
        let png = try makeSolidPNG(side: 64)
        try png.write(to: nestedSet.appendingPathComponent("icon.png"))
        let contents: [String: Any] = [
            "images": [
                ["idiom": "universal", "size": "1024x1024", "filename": "icon.png"],
            ],
            "info": ["author": "xcode", "version": 1],
        ]
        try JSONSerialization.data(withJSONObject: contents)
            .write(to: nestedSet.appendingPathComponent("Contents.json"))

        let (expanded, primary) = try SingleSizeIcon.expandIfNeeded(
            catalog: catalog,
            appIcon: "AppIcon",
            idioms: ["iphone", "ipad"],
            inPlace: false
        )
        defer { try? FileManager.default.removeItem(at: expanded.deletingLastPathComponent()) }

        #expect(primary?.primaryIconName == "AppIcon")
        #expect(primary?.looseFiles.count == 2)
        // Must preserve `Icons/AppIcon.appiconset`, NOT flatten to `AppIcon.appiconset` at root.
        let nestedContents = expanded.appendingPathComponent("Icons/AppIcon.appiconset/Contents.json")
        #expect(FileManager.default.fileExists(atPath: SingleSizeIcon.nativePath(nestedContents)))
        #expect(!FileManager.default.fileExists(atPath: SingleSizeIcon.nativePath(expanded.appendingPathComponent("AppIcon.appiconset"))))
        let parsed = try #require(
            try JSONSerialization.jsonObject(with: Data(contentsOf: nestedContents)) as? [String: Any]
        )
        let images = try #require(parsed["images"] as? [[String: Any]])
        #expect(images.count == 2)
        #expect(Set(images.compactMap { $0["idiom"] as? String }) == ["iphone", "ipad"])
    }

    @Test func singleSizeIconHandlesMultiplatformAppIconForIOSAndMac() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("actool-multiplatform-icon-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let catalog = root.appendingPathComponent("Assets.xcassets", isDirectory: true)
        let iconSet = catalog.appendingPathComponent("AppIcon.appiconset", isDirectory: true)
        try FileManager.default.createDirectory(at: iconSet, withIntermediateDirectories: true)
        try makeSolidPNG(side: 64).write(to: iconSet.appendingPathComponent("ios.png"))
        try makeSolidPNG(side: 64).write(to: iconSet.appendingPathComponent("ios-dark.png"))
        try makeSolidPNG(side: 32).write(to: iconSet.appendingPathComponent("mac16@2x.png"))

        let contents: [String: Any] = [
            "images": [
                ["idiom": "universal", "platform": "ios", "size": "1024x1024", "filename": "ios.png"],
                [
                    "idiom": "universal", "platform": "ios", "size": "1024x1024",
                    "appearances": [["appearance": "luminosity", "value": "dark"]],
                    "filename": "ios-dark.png",
                ],
                ["idiom": "mac", "scale": "2x", "size": "16x16", "filename": "mac16@2x.png"],
            ],
            "info": ["author": "xcode", "version": 1],
        ]
        try JSONSerialization.data(withJSONObject: contents)
            .write(to: iconSet.appendingPathComponent("Contents.json"))

        // iOS build must expand the universal iOS entries despite macOS classic entries coexisting.
        let (iosExpanded, iosPrimary) = try SingleSizeIcon.expandIfNeeded(
            catalog: catalog,
            appIcon: "AppIcon",
            idioms: ["iphone", "ipad"],
            inPlace: false
        )
        defer { try? FileManager.default.removeItem(at: iosExpanded.deletingLastPathComponent()) }
        #expect(iosPrimary?.primaryIconName == "AppIcon")
        #expect(iosPrimary?.looseFiles.count == 2)
        let rewritten = try #require(
            try JSONSerialization.jsonObject(
                with: Data(contentsOf: iosExpanded.appendingPathComponent("AppIcon.appiconset/Contents.json"))
            ) as? [String: Any]
        )
        let rewrittenImages = try #require(rewritten["images"] as? [[String: Any]])
        // 2 iOS variants (default + dark) x 2 target idioms (iphone + ipad) = 4 entries, no mac entries.
        #expect(rewrittenImages.count == 4)
        #expect(Set(rewrittenImages.compactMap { $0["idiom"] as? String }) == ["iphone", "ipad"])

        // iPhone-only build gates loose PNGs and omits CFBundleIcons~ipad.
        let (iphoneExpanded, iphonePrimary) = try SingleSizeIcon.expandIfNeeded(
            catalog: catalog,
            appIcon: "AppIcon",
            idioms: ["iphone"],
            inPlace: false
        )
        defer { try? FileManager.default.removeItem(at: iphoneExpanded.deletingLastPathComponent()) }
        #expect(iphonePrimary?.looseFiles.map(\.name) == ["AppIcon60x60@2x.png"])
        #expect(iphonePrimary?.infoPlistAdditions["CFBundleIcons"] != nil)
        #expect(iphonePrimary?.infoPlistAdditions["CFBundleIcons~ipad"] == nil)

        // macOS build sees only classic mac entries and leaves the catalog untouched.
        let (macExpanded, macPrimary) = try SingleSizeIcon.expandIfNeeded(
            catalog: catalog,
            appIcon: "AppIcon",
            idioms: ["mac"],
            inPlace: false
        )
        #expect(macExpanded == catalog)
        #expect(macPrimary == nil)
    }

    @Test func singleSizeIconHandlesNonSquareIconsWithoutCrashing() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("actool-nonsquare-icon-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        for (w, h) in [(120, 80), (80, 120)] {
            let catalog = root.appendingPathComponent("Cat-\(w)x\(h).xcassets", isDirectory: true)
            let iconSet = catalog.appendingPathComponent("AppIcon.appiconset", isDirectory: true)
            try FileManager.default.createDirectory(at: iconSet, withIntermediateDirectories: true)
            try makeSolidPNG(width: w, height: h).write(to: iconSet.appendingPathComponent("icon.png"))
            let contents: [String: Any] = [
                "images": [
                    ["idiom": "universal", "platform": "ios", "size": "1024x1024", "filename": "icon.png"],
                ],
                "info": ["author": "xcode", "version": 1],
            ]
            try JSONSerialization.data(withJSONObject: contents)
                .write(to: iconSet.appendingPathComponent("Contents.json"))

            let (expanded, primary) = try SingleSizeIcon.expandIfNeeded(
                catalog: catalog,
                appIcon: "AppIcon",
                idioms: ["iphone", "ipad"],
                inPlace: false
            )
            defer { try? FileManager.default.removeItem(at: expanded.deletingLastPathComponent()) }
            #expect(primary?.primaryIconName == "AppIcon")
            #expect(primary?.looseFiles.count == 2)
            for loose in primary?.looseFiles ?? [] {
                #expect(loose.data.prefix(8).elementsEqual([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]))
            }
        }

        // Undersized buffer throws a structured error instead of trapping with precondition.
        #expect(throws: SingleSizeIcon.InvalidIconImageError.self) {
            _ = try SingleSizeIcon.downsamplePremultipliedBGRA([0, 0, 0, 255], width: 4, height: 4, to: 2, height: 2)
        }
    }

    @Test func catalogMergeRecursesDottedFoldersAndDistinguishesHeifFromAvif() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("actool-merge-dotted-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let catalog = root.appendingPathComponent("Assets.xcassets", isDirectory: true)
        let imgSet = catalog.appendingPathComponent("v2.0/Badge.imageset", isDirectory: true)
        try FileManager.default.createDirectory(at: imgSet, withIntermediateDirectories: true)
        try makeSolidPNG(side: 16).write(to: imgSet.appendingPathComponent("badge.png"))
        let contents: [String: Any] = [
            "images": [["idiom": "universal", "filename": "badge.png"]],
            "info": ["author": "xcode", "version": 1],
        ]
        try JSONSerialization.data(withJSONObject: contents)
            .write(to: imgSet.appendingPathComponent("Contents.json"))

        let prepared = try CatalogMerge.prepare([catalog], appIcon: nil)
        defer { try? FileManager.default.removeItem(at: prepared.catalog.deletingLastPathComponent()) }
        #expect(prepared.skipped.isEmpty)
        let mergedImg = prepared.catalog.appendingPathComponent("v2.0/Badge.imageset/badge.png")
        #expect(FileManager.default.fileExists(atPath: SingleSizeIcon.nativePath(mergedImg)))

        // ftyp sniffing: HEIC is .heif, AVIF and MP4 are NOT .heif.
        let heicURL = root.appendingPathComponent("sample.heic")
        try Data([0, 0, 0, 24, 0x66, 0x74, 0x79, 0x70, 0x68, 0x65, 0x69, 0x63, 0, 0, 0, 0]).write(to: heicURL)
        #expect(CatalogMerge.sniffImageContainer(at: heicURL) == .heif)

        let avifURL = root.appendingPathComponent("sample.avif")
        try Data([0, 0, 0, 24, 0x66, 0x74, 0x79, 0x70, 0x61, 0x76, 0x69, 0x66, 0, 0, 0, 0]).write(to: avifURL)
        #expect(CatalogMerge.sniffImageContainer(at: avifURL) != .heif)
    }
}
