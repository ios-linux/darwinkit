import DarwinAssets
import Foundation

/// Generated asset symbols (ColorResource / ImageResource), in the text actool 27.0 writes.
enum AssetSymbols {
    struct Asset {
        var name: String
        var relativePath: String
        var isColor: Bool
        var catalogPath: String
    }

    private static let nonFolderAssetExtensions: Set<String> = [
        "appiconset", "icon", "brandassets", "solidimagestack", "symbolset",
        "dataset", "arresourcegroup", "arobject", "arreferenceimage",
        "complicationset", "cubetextureset", "gcdecision", "gcleaderboard",
        "gcleaderboardset", "imagestack", "imagestacklayer", "launchimage",
        "mipset", "spriteatlas", "sticker", "stickerpack", "stickersequence",
        "stickersiconset", "textureset", "universalimagestack", "iconset",
    ]

    static func collect(catalog: URL) throws -> [Asset] {
        var found: [Asset] = []
        let catalogNative = SingleSizeIcon.nativePath(catalog)
        func walk(_ dir: URL, prefix: String, relative: String) throws {
            let children = try FileManager.default.contentsOfDirectory(at: dir, includingPropertiesForKeys: [.isDirectoryKey])
            for child in children.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
                let base = child.deletingPathExtension().lastPathComponent
                let rel = "\(relative)/\(child.lastPathComponent)"
                let ext = child.pathExtension.lowercased()
                switch ext {
                case "colorset":
                    found.append(Asset(name: prefix + base, relativePath: rel, isColor: true, catalogPath: catalogNative))
                case "imageset":
                    found.append(Asset(name: prefix + base, relativePath: rel, isColor: false, catalogPath: catalogNative))
                default:
                    guard !nonFolderAssetExtensions.contains(ext),
                          child.hasDirectoryPath || (try? child.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true
                    else { continue }
                    let folderName = child.lastPathComponent
                    try walk(child, prefix: prefix + (providesNamespace(child) ? folderName + "/" : ""), relative: rel)
                }
            }
        }
        try walk(catalog, prefix: "", relative: ".")
        return found
    }

    static func providesNamespace(_ folder: URL) -> Bool {
        guard let data = try? Data(contentsOf: folder.appendingPathComponent("Contents.json")),
              let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let properties = json["properties"] as? [String: Any] else { return false }
        return properties["provides-namespace"] as? Bool ?? false
    }

    /// Splits a name into words matching Apple's actool / AssetKit PR #14:
    /// non-alphanumeric separators, lower->upper ("myColor"), before the last capital of an
    /// acronym followed by lowercase ("HTTPServer" -> HTTP, Server), and between letters and digits.
    static func words(_ name: String) -> [String] {
        var result: [String] = []
        var current: [Character] = []
        let chars = Array(name)
        func flush() {
            if !current.isEmpty { result.append(String(current)) }
            current = []
        }
        for (i, ch) in chars.enumerated() {
            guard ch.isLetter || ch.isNumber else {
                flush()
                continue
            }
            if let prev = current.last {
                let next = i + 1 < chars.count ? chars[i + 1] : nil
                let breaks =
                    (prev.isLowercase && ch.isUppercase)
                    || (prev.isUppercase && ch.isUppercase && next?.isLowercase == true)
                    || (prev.isLetter && ch.isNumber)
                    || (prev.isNumber && ch.isLetter)
                if breaks { flush() }
            }
            current.append(ch)
        }
        flush()
        return result
    }

    private static func isUncased(_ word: String) -> Bool {
        !word.contains(where: \.isLowercase)
    }

    private static func strippingSuffix(_ parts: [String]) -> [String] {
        var out = parts
        while out.count > 1, ["color", "image"].contains(out[out.count - 1].lowercased()) {
            out.removeLast()
        }
        return out
    }

    private static let swiftKeywords: Set<String> = [
        // Declarations
        "associatedtype", "class", "deinit", "enum", "extension", "fileprivate", "func", "import",
        "init", "inout", "internal", "let", "open", "operator", "private", "precedencegroup",
        "protocol", "public", "rethrows", "static", "struct", "subscript", "typealias", "var",
        // Statements
        "break", "case", "catch", "continue", "default", "defer", "do", "else", "fallthrough",
        "for", "guard", "if", "in", "repeat", "return", "switch", "throw", "where", "while",
        // Expressions & types
        "Any", "as", "await", "false", "is", "nil", "self", "Self", "super", "throws", "true", "try",
    ]

    /// "Dot" -> "dot", "brand-blue" -> "brandBlue", "HTTPServer" -> "httpServer", "URL" -> "url",
    /// "AccentColor" -> "accent".
    static func swiftName(_ name: String) -> String {
        let parts = strippingSuffix(words(name))
        guard let first = parts.first else { return "_" }
        let ident: String
        if parts.allSatisfy(isUncased) && parts.count > 1 {
            ident = parts.joined(separator: "_")
        } else {
            let head = isUncased(first) ? first.lowercased() : first.prefix(1).lowercased() + first.dropFirst()
            ident = head + parts.dropFirst().map { $0.prefix(1).uppercased() + $0.dropFirst() }.joined()
        }
        return ident.first?.isNumber == true ? "_" + ident : ident
    }

    static func escapedSwiftName(_ name: String) -> String {
        let ident = swiftName(name)
        return swiftKeywords.contains(ident) ? "`\(ident)`" : ident
    }

    /// "Dot" -> "Dot", "brand-blue" -> "BrandBlue" (ASCII-only for Objective-C identifiers).
    static func objcName(_ name: String) -> String {
        let parts = name.split(separator: "/", omittingEmptySubsequences: false).flatMap { words(String($0)) }
        let raw: String
        if parts.count > 1, parts.allSatisfy(isUncased) {
            raw = "_" + parts.joined(separator: "_")
        } else {
            raw = parts.map { $0.prefix(1).uppercased() + $0.dropFirst() }.joined()
        }
        return String(String.UnicodeScalarView(raw.unicodeScalars.filter(\.isASCII)))
    }

    private static func uniqueBySwiftName(_ assets: [Asset]) -> [Asset] {
        var seen: Set<String> = []
        return assets.filter { seen.insert(swiftName($0.name)).inserted }
    }

    private static func escapeLiteral(_ s: String) -> String {
        s.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
            .replacingOccurrences(of: "\r", with: "\\r")
            .replacingOccurrences(of: "\n", with: "\\n")
            .replacingOccurrences(of: "\0", with: "\\0")
    }

    private static func escapeDocComment(_ s: String) -> String {
        escapeLiteral(s).replacingOccurrences(of: "*/", with: "* /")
    }

    static func needsBackwardsDeployment(deploymentTarget: String?, platform: String?) -> Bool {
        guard let raw = deploymentTarget else { return false }
        let major = Int(raw.split(separator: ".").first ?? "") ?? 17
        switch (platform ?? "iphoneos").lowercased() {
        case "macosx": return major < 14
        case "watchos", "watchsimulator": return major < 10
        case "xros", "xrsimulator": return false
        default: return major < 17
        }
    }

    static func swift(
        _ assets: [Asset],
        generateExtensions: Bool = false,
        deploymentTarget: String? = nil,
        platform: String? = nil
    ) -> String {
        let backDeploy = needsBackwardsDeployment(deploymentTarget: deploymentTarget, platform: platform)
        var out = "import Foundation\n"
        if !backDeploy {
            out += """
            #if canImport(DeveloperToolsSupport)
            import DeveloperToolsSupport
            #endif

            """
        }
        if generateExtensions || backDeploy {
            out += """
            #if canImport(AppKit)
            import AppKit
            #endif
            #if canImport(UIKit)
            import UIKit
            #endif
            #if canImport(SwiftUI)
            import SwiftUI
            #endif

            """
        }
        out += """

        #if SWIFT_PACKAGE
        private nonisolated let resourceBundle = Foundation.Bundle.module
        #else
        private class ResourceBundleClass {}
        private nonisolated let resourceBundle = Foundation.Bundle(for: ResourceBundleClass.self)
        #endif


        """
        let colors = uniqueBySwiftName(assets.filter(\.isColor))
        let images = uniqueBySwiftName(assets.filter { !$0.isColor })

        for (group, isColor, kind, mark) in [(colors, true, "ColorResource", "Color"), (images, false, "ImageResource", "Image")] {
            guard !group.isEmpty else { continue }
            out += "// MARK: - \(mark) Symbols -\n\n"
            let qualified = backDeploy ? kind : "DeveloperToolsSupport.\(kind)"
            if !backDeploy {
                out += "@available(iOS 17.0, macOS 14.0, tvOS 17.0, watchOS 10.0, *)\n"
            }
            out += "nonisolated extension \(qualified) {\n\n"
            for asset in group {
                let what = isColor ? "color" : "image"
                let lit = escapeLiteral(asset.name)
                let doc = escapeDocComment(asset.name)
                out += "    /// The \"\(doc)\" asset catalog \(what) resource.\n"
                out += "    static let \(escapedSwiftName(asset.name)) = \(qualified)"
                out += "(name: \"\(lit)\", bundle: resourceBundle)\n\n"
            }
            out += "}\n\n"
        }

        if backDeploy {
            out += """
            // MARK: - Backwards Deployment Support -

            /// A color resource.
            struct ColorResource: Swift.Hashable, Swift.Sendable {

                /// An asset catalog color resource name.
                fileprivate let name: Swift.String

                /// An asset catalog color resource bundle.
                fileprivate let bundle: Foundation.Bundle

                /// Initialize a `ColorResource` with `name` and `bundle`.
                init(name: Swift.String, bundle: Foundation.Bundle) {
                    self.name = name
                    self.bundle = bundle
                }

            }

            /// An image resource.
            struct ImageResource: Swift.Hashable, Swift.Sendable {

                /// An asset catalog image resource name.
                fileprivate let name: Swift.String

                /// An asset catalog image resource bundle.
                fileprivate let bundle: Foundation.Bundle

                /// Initialize an `ImageResource` with `name` and `bundle`.
                init(name: Swift.String, bundle: Foundation.Bundle) {
                    self.name = name
                    self.bundle = bundle
                }

            }

            #if canImport(AppKit) && !targetEnvironment(macCatalyst)
            @available(macOS 10.13, *)
            extension AppKit.NSColor {
                convenience init(resource: ColorResource) {
                    self.init(named: resource.name, bundle: resource.bundle)!
                }
            }
            @available(macOS 10.7, *)
            extension AppKit.NSImage {
                convenience init(resource: ImageResource) {
                    let bundle = resource.bundle
                    let image = bundle.image(forResource: resource.name)!
                    self.init(data: image.tiffRepresentation!)!
                }
            }
            #endif

            #if canImport(UIKit) && !os(watchOS)
            @available(iOS 11.0, tvOS 11.0, *)
            extension UIKit.UIColor {
                convenience init(resource: ColorResource) {
                    self.init(named: resource.name, in: resource.bundle, compatibleWith: nil)!
                }
            }
            @available(iOS 11.0, tvOS 11.0, *)
            extension UIKit.UIImage {
                convenience init(resource: ImageResource) {
                    self.init(named: resource.name, in: resource.bundle, compatibleWith: nil)!
                }
            }
            #endif

            #if canImport(SwiftUI)
            @available(iOS 13.0, macOS 10.15, tvOS 13.0, watchOS 6.0, *)
            extension SwiftUI.Color {
                init(_ resource: ColorResource) {
                    self.init(resource.name, bundle: resource.bundle)
                }
            }
            @available(iOS 13.0, macOS 10.15, tvOS 13.0, watchOS 6.0, *)
            extension SwiftUI.Image {
                init(_ resource: ImageResource) {
                    self.init(resource.name, bundle: resource.bundle)
                }
            }
            #endif


            """
        }

        if generateExtensions {
            if !colors.isEmpty {
                out += "// MARK: - Color Extensions -\n\n"
                out += "#if canImport(AppKit) && !targetEnvironment(macCatalyst)\n"
                out += "@available(macOS 10.13, *)\n"
                out += "extension AppKit.NSColor {\n\n"
                for asset in colors {
                    let lit = escapeLiteral(asset.name)
                    let doc = escapeDocComment(asset.name)
                    out += "    /// The \"\(doc)\" asset catalog color.\n"
                    out += "    static var \(escapedSwiftName(asset.name)): AppKit.NSColor {\n"
                    out += "        AppKit.NSColor(named: \"\(lit)\", bundle: resourceBundle)!\n"
                    out += "    }\n\n"
                }
                out += "}\n#endif\n\n"

                out += "#if canImport(UIKit) && !os(watchOS)\n"
                out += "@available(iOS 11.0, tvOS 11.0, *)\n"
                out += "extension UIKit.UIColor {\n\n"
                for asset in colors {
                    let lit = escapeLiteral(asset.name)
                    let doc = escapeDocComment(asset.name)
                    out += "    /// The \"\(doc)\" asset catalog color.\n"
                    out += "    static var \(escapedSwiftName(asset.name)): UIKit.UIColor {\n"
                    out += "        UIKit.UIColor(named: \"\(lit)\", in: resourceBundle, compatibleWith: nil)!\n"
                    out += "    }\n\n"
                }
                out += "}\n#endif\n\n"

                out += "#if canImport(SwiftUI)\n"
                out += "@available(iOS 13.0, macOS 10.15, tvOS 13.0, watchOS 6.0, *)\n"
                out += "extension SwiftUI.Color {\n\n"
                for asset in colors {
                    let lit = escapeLiteral(asset.name)
                    let doc = escapeDocComment(asset.name)
                    out += "    /// The \"\(doc)\" asset catalog color.\n"
                    out += "    static var \(escapedSwiftName(asset.name)): SwiftUI.Color {\n"
                    out += "        SwiftUI.Color(\"\(lit)\", bundle: resourceBundle)\n"
                    out += "    }\n\n"
                }
                out += "}\n#endif\n\n"
            }

            if !images.isEmpty {
                out += "// MARK: - Image Extensions -\n\n"
                out += "#if canImport(AppKit) && !targetEnvironment(macCatalyst)\n"
                out += "@available(macOS 10.7, *)\n"
                out += "extension AppKit.NSImage {\n\n"
                for asset in images {
                    let lit = escapeLiteral(asset.name)
                    let doc = escapeDocComment(asset.name)
                    out += "    /// The \"\(doc)\" asset catalog image.\n"
                    out += "    static var \(escapedSwiftName(asset.name)): AppKit.NSImage {\n"
                    out += "        resourceBundle.image(forResource: \"\(lit)\")!\n"
                    out += "    }\n\n"
                }
                out += "}\n#endif\n\n"

                out += "#if canImport(UIKit) && !os(watchOS)\n"
                out += "@available(iOS 11.0, tvOS 11.0, *)\n"
                out += "extension UIKit.UIImage {\n\n"
                for asset in images {
                    let lit = escapeLiteral(asset.name)
                    let doc = escapeDocComment(asset.name)
                    out += "    /// The \"\(doc)\" asset catalog image.\n"
                    out += "    static var \(escapedSwiftName(asset.name)): UIKit.UIImage {\n"
                    out += "        UIKit.UIImage(named: \"\(lit)\", in: resourceBundle, compatibleWith: nil)!\n"
                    out += "    }\n\n"
                }
                out += "}\n#endif\n\n"

                out += "#if canImport(SwiftUI)\n"
                out += "@available(iOS 13.0, macOS 10.15, tvOS 13.0, watchOS 6.0, *)\n"
                out += "extension SwiftUI.Image {\n\n"
                for asset in images {
                    let lit = escapeLiteral(asset.name)
                    let doc = escapeDocComment(asset.name)
                    out += "    /// The \"\(doc)\" asset catalog image.\n"
                    out += "    static var \(escapedSwiftName(asset.name)): SwiftUI.Image {\n"
                    out += "        SwiftUI.Image(\"\(lit)\", bundle: resourceBundle)\n"
                    out += "    }\n\n"
                }
                out += "}\n#endif\n\n"
            }
        }
        return out
    }

    static func objc(_ assets: [Asset], bundleID: String) -> String {
        let escapedBundleID = escapeLiteral(bundleID)
        var out = """
        #import <Foundation/Foundation.h>

        #if __has_attribute(swift_private)
        #define AC_SWIFT_PRIVATE __attribute__((swift_private))
        #else
        #define AC_SWIFT_PRIVATE
        #endif

        /// The resource bundle ID.
        static NSString * const ACBundleID AC_SWIFT_PRIVATE = @"\(escapedBundleID)";


        """
        var seen: Set<String> = []
        for asset in assets.filter(\.isColor) + assets.filter({ !$0.isColor }) {
            let (what, prefix) = asset.isColor ? ("color", "ACColorName") : ("image", "ACImageName")
            let symBase = objcName(asset.name)
            guard !symBase.isEmpty else { continue }
            let fullSym = "\(prefix)\(symBase)"
            guard seen.insert(fullSym).inserted else { continue }
            let lit = escapeLiteral(asset.name)
            let doc = escapeDocComment(asset.name)
            out += "/// The \"\(doc)\" asset catalog \(what) resource.\n"
            out += "static NSString * const \(fullSym) AC_SWIFT_PRIVATE = @\"\(lit)\";\n\n"
        }
        return out + "#undef AC_SWIFT_PRIVATE\n"
    }

    static func index(_ assets: [Asset]) throws -> Data {
        func entries(_ isColor: Bool) -> [[String: String]] {
            assets.filter { $0.isColor == isColor }.map {
                ["catalogPath": $0.catalogPath, "relativePath": $0.relativePath, "swiftSymbol": swiftName($0.name),
                 "objcSymbol": (isColor ? "ACColorName" : "ACImageName") + objcName($0.name)]
            }
        }
        let plist: [String: Any] = ["colors": entries(true), "images": entries(false), "symbols": [Any]()]
        return try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
    }
}
