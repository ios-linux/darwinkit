import Foundation
import PNG
import Testing
@testable import DarwinAssets

@Suite("DarwinAssets")
struct DarwinAssetsTests {
    private func makeSolidPNG(side: Int) throws -> Data {
        let pixels = [PNG.RGBA<UInt8>](repeating: PNG.RGBA(0x33, 0x66, 0x99, 0xFF), count: side * side)
        let image = PNG.Image(
            packing: pixels,
            size: (side, side),
            layout: .init(format: .rgba8(palette: [], fill: nil))
        )
        let tmp = FileManager.default.temporaryDirectory
            .appendingPathComponent("darwinassets-test-\(UUID().uuidString).png")
        defer { try? FileManager.default.removeItem(at: tmp) }
        try image.compress(path: SingleSizeIcon.nativePath(tmp), level: 1)
        return try Data(contentsOf: tmp)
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
}
