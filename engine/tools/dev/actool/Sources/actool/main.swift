// Linux stand-in for Apple's actool, covering the two invocations SwiftBuild makes for an asset
// catalog in a Swift package: asset symbol generation, and compilation to Assets.car through
// AssetKit. File formats follow Xcode 27's actool 27.0 (FINDINGS.md item 24).
import AssetKit
import DarwinAssets
import Foundation

let actoolVersion = (bundle: "25098", short: "27.0")

func fail(_ message: String) -> Never {
    print("/* com.apple.actool.errors */\n: error: \(message)\n")
    exit(1)
}

// MARK: - Arguments

var catalogs: [String] = []
var options: [String: [String]] = [:]
let valueFlags: Set<String> = [
    "--compile", "--output-format", "--export-dependency-info", "--output-partial-info-plist",
    "--minimum-deployment-target", "--platform", "--app-icon", "--accent-color", "--bundle-identifier",
    "--generate-swift-asset-symbols", "--generate-objc-asset-symbols", "--generate-asset-symbol-index",
    "--generate-swift-asset-symbol-extensions", "--enable-on-demand-resources", "--development-region",
    "--target-device", "--alternate-app-icon", "--launch-image", "--widget-background-color",
    "--include-language", "--sticker-pack-strings-file", "--standalone-icon-behavior", "--ui-framework-family",
    "--lightweight-asset-runtime-mode", "--flattened-app-icon-path", "--filter-for-device-model",
    "--filter-for-device-os-version", "--filter-for-thinning-device-configuration", "--asset-pack-output-specifications",
    // iMessage Sticker extensions (e.g. Firefox Sticker.appex), optimization, watchOS/Xcode metadata.
    "--stickers-icon-role", "--sticker-pack-identifier-prefix",
    "--optimization", "--product-type", "--target-name",
    "--enable-icon-stack-fallback-generation", "--complication",
    // SwiftBuild passes these for tvOS (Game Center identifiers); without them here the prefix
    // was read as a catalog path.
    "--leaderboard-identifier-prefix", "--leaderboard-set-identifier-prefix",
]
var args = CommandLine.arguments.dropFirst().makeIterator()
while let arg = args.next() {
    if arg == "-h" || arg == "--help" {
        print("actool \(actoolVersion.short) (darwinkit cross-platform asset catalog compiler)")
        print("Usage: actool [--version] --compile <output-dir> [--platform <platform>] [--minimum-deployment-target <ver>] <Catalog.xcassets>...")
        exit(0)
    } else if valueFlags.contains(arg) {
        guard let value = args.next() else { fail("missing value for \(arg)") }
        options[arg, default: []].append(value)
    } else if arg.hasPrefix("--") {
        options[arg, default: []].append("")
    } else {
        catalogs.append(arg)
    }
}
@MainActor func option(_ name: String) -> String? { options[name]?.last }

do {
if options["--version"] != nil {
    let plist: [String: Any] = ["com.apple.actool.version": ["bundle-version": actoolVersion.bundle,
                                                              "short-bundle-version": actoolVersion.short]]
    let format: PropertyListSerialization.PropertyListFormat = option("--output-format") == "binary1" ? .binary : .xml
    FileHandle.standardOutput.write(try PropertyListSerialization.data(fromPropertyList: plist, format: format, options: 0))
    exit(0)
}

if options["--print-asset-tag-combinations"] != nil {
    var tagSets: Set<[String]> = []
    let fm = FileManager.default
    for catalogPath in catalogs {
        let root = URL(fileURLWithPath: catalogPath).resolvingSymlinksInPath()
        guard let enumerator = fm.enumerator(at: root, includingPropertiesForKeys: nil) else { continue }
        for case let url as URL in enumerator where url.lastPathComponent == "Contents.json" {
            guard let data = try? Data(contentsOf: url),
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let props = obj["properties"] as? [String: Any],
                  let tags = props["on-demand-resource-tags"] as? [String] else { continue }
            let cleaned = Array(Set(tags.filter { !$0.isEmpty })).sorted()
            if !cleaned.isEmpty { tagSets.insert(cleaned) }
        }
    }
    let combinations = tagSets.sorted { $0.lexicographicallyPrecedes($1) }
    let plist: [String: Any] = ["com.apple.actool.asset-tag-combinations": combinations]
    let format: PropertyListSerialization.PropertyListFormat = option("--output-format") == "binary1" ? .binary : .xml
    FileHandle.standardOutput.write(try PropertyListSerialization.data(fromPropertyList: plist, format: format, options: 0))
    exit(0)
}

guard let outputDir = option("--compile").map({ URL(fileURLWithPath: $0) }) else { fail("--compile is required") }
guard !catalogs.isEmpty else { fail("no .xcassets input") }
// Resolve symlinks: generated adapters link catalogs into the package, and Foundation on Linux lists a
// symlinked directory's children as non-directories, which silently emptied Mastodon's Preview Assets car.
let inputs = catalogs.map { URL(fileURLWithPath: $0).resolvingSymlinksInPath() }
for input in inputs {
    var isDir: ObjCBool = false
    let native = SingleSizeIcon.nativePath(input)
    guard FileManager.default.fileExists(atPath: native, isDirectory: &isDir) else {
        fail("The file \"\(input.lastPathComponent)\" couldn't be opened because there is no such file (\(native)).")
    }
}
try FileManager.default.createDirectory(at: outputDir, withIntermediateDirectories: true)

func report(_ outputs: [URL]) {
    print("/* com.apple.actool.compilation-results */")
    for url in outputs { print(SingleSizeIcon.nativePath(url)) }
    print("")
}

/// True when a colorset of that name survived the merge — the merge drops
/// color-less placeholder entries, so this is "the named color compiled".
func hasColorSet(named name: String, in catalog: URL) -> Bool {
    let fm = FileManager.default
    guard let enumerator = fm.enumerator(at: catalog, includingPropertiesForKeys: [.isDirectoryKey]) else {
        return false
    }
    for case let url as URL in enumerator where url.pathExtension == "colorset" {
        if url.deletingPathExtension().lastPathComponent == name { return true }
    }
    return false
}

// MARK: - Asset symbols

let symbolFlags = ["--generate-swift-asset-symbols", "--generate-objc-asset-symbols", "--generate-asset-symbol-index"]
if symbolFlags.contains(where: { options[$0] != nil }) {
    let assets = try inputs.flatMap { try AssetSymbols.collect(catalog: $0) }
    var written: [URL] = []
    if let path = option("--generate-asset-symbol-index") {
        try AssetSymbols.index(assets).write(to: URL(fileURLWithPath: path))
        written.append(URL(fileURLWithPath: path))
    }
    if let path = option("--generate-objc-asset-symbols") {
        try Data(AssetSymbols.objc(assets, bundleID: option("--bundle-identifier") ?? "").utf8)
            .write(to: URL(fileURLWithPath: path))
        written.append(URL(fileURLWithPath: path))
    }
    if let path = option("--generate-swift-asset-symbols") {
        let extOpt = option("--generate-swift-asset-symbol-extensions")?.lowercased()
        let generateExtensions = (extOpt != "no" && extOpt != "false" && extOpt != "0")
        try Data(AssetSymbols.swift(
            assets,
            generateExtensions: generateExtensions,
            deploymentTarget: option("--minimum-deployment-target"),
            platform: option("--platform")
        ).utf8)
            .write(to: URL(fileURLWithPath: path))
        written.append(URL(fileURLWithPath: path))
    }
    report(written.sorted { SingleSizeIcon.nativePath($0) < SingleSizeIcon.nativePath($1) })
    exit(0)
}

// MARK: - Compile

// SwiftBuild passes every catalog of a target in one call; AssetKit compiles one catalog and
// only some asset types. Everything left out is reported as a warning. Deselected app icon
// sets drop silently, like Apple's actool (IceCubes oracle: 30 unselected appiconsets, empty
// stdout).
let appIcon = option("--app-icon")
let alternateAppIcons = Set(options["--alternate-app-icon"] ?? [])
let includeAllAppIcons = options["--include-all-app-icons"] != nil
let standaloneLoose = option("--standalone-icon-behavior") != "none"
let prepared = try CatalogMerge.prepare(
    inputs, appIcon: appIcon, alternateAppIcons: alternateAppIcons,
    includeAllAppIcons: includeAllAppIcons)
let (source, singleSizeBundle) = try SingleSizeIcon.expandIfNeeded(
    catalog: prepared.catalog, appIcon: appIcon,
    idioms: options["--target-device"] ?? ["iphone", "ipad"],
    inPlace: true)
defer {
    for url in Set([prepared.catalog, source]) {
        try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
    }
}
if !prepared.skipped.isEmpty {
    print("/* com.apple.actool.document.warnings */")
    for item in prepared.skipped {
        let parts = item.split(separator: ":", maxSplits: 1)
        print("\(parts[0]): warning: skipped by the Linux actool:\(parts.count > 1 ? parts[1] : "")")
    }
    print("")
}
let idioms = options["--target-device"] ?? ["iphone", "ipad"]
var iconComposer = prepared.iconComposer
iconComposer?.idioms = idioms
// Alternates get the target devices themselves: with an appiconset primary (or
// no primary .icon) there is no .icon input to inherit them from, and empty
// idioms silently drop the pre-rendered Icon Image and MultiSized renditions.
let alternateIconComposers = prepared.alternateIconComposers.map { input -> IconComposerCompiler.Input in
    var input = input
    input.idioms = idioms
    return input
}
// --platform selects the car schema: macosx gets macOS 26's 13-attribute
// rendition-key layout (FINDINGS 60); every other value keeps the iOS bytes.
let result = try await XCAssetCompiler(
        deploymentTarget: option("--minimum-deployment-target") ?? "17.0",
        platform: option("--platform") ?? "iphoneos")
    .compile(catalog: source, appIconName: appIcon, iconComposer: iconComposer,
             alternateIconComposers: alternateIconComposers)
var outputs: [URL] = []
if result.renditionCount > 0 {
    // actool 27.0 writes no Assets.car when no rendition survives; an empty car stalls App Store processing.
    let car = outputDir.appendingPathComponent("Assets.car")
    try result.carData.write(to: car)
    outputs.append(car)
}

var partial: [String: Any] = [:]
if let icon = singleSizeBundle ?? result.appIconBundle, appIcon == icon.primaryIconName {
    var additions = icon.infoPlistAdditions
    // CFBundleAlternateIcons: Apple lists every compiled alternate icon with
    // just its CFBundleIconName (IceCubes oracle partial.plist), inside both
    // CFBundleIcons and CFBundleIcons~ipad. Merge result.appIconBundle's alternate
    // names when the primary icon came from SingleSizeIcon (whose bundle has no alternates).
    let alternateIconNames = !icon.alternateIconNames.isEmpty
        ? icon.alternateIconNames
        : (result.appIconBundle?.alternateIconNames ?? [])
    if !alternateIconNames.isEmpty {
        let alternates = Dictionary(uniqueKeysWithValues: alternateIconNames.map {
            ($0, ["CFBundleIconName": $0] as [String: any Sendable])
        })
        for key in ["CFBundleIcons", "CFBundleIcons~ipad"] {
            if var dict = additions[key] as? [String: any Sendable] {
                dict["CFBundleAlternateIcons"] = alternates
                additions[key] = dict
            }
        }
    }
    partial.merge(additions) { $1 }
    if standaloneLoose {
        for file in icon.looseFiles {
            let url = outputDir.appendingPathComponent(file.name)
            try file.data.write(to: url)
            outputs.append(url)
        }
    }
}
// The accent and widget-background names are only recorded when a color of
// that name actually compiled into the car (an empty placeholder colorset
// compiles to nothing and no key is written — IceCubes app oracle: empty
// AccentColor.colorset + --accent-color -> no NSAccentColorName; widget
// oracle: defined colors -> both keys).
for (flag, key) in [("--accent-color", "NSAccentColorName"),
                    ("--widget-background-color", "NSWidgetBackgroundColorName")] {
    if let name = option(flag), hasColorSet(named: name, in: source) {
        partial[key] = name
    }
}
if let path = option("--output-partial-info-plist") {
    let url = URL(fileURLWithPath: path)
    try PropertyListSerialization.data(fromPropertyList: partial, format: .xml, options: 0).write(to: url)
    outputs.append(url)
}
if let path = option("--export-dependency-info") {
    let deps = SingleSizeIcon.buildDependencyInfo(
        toolVersion: "actool-\(actoolVersion.bundle)",
        inputs: inputs,
        outputs: outputs
    )
    try deps.write(to: URL(fileURLWithPath: path))
}
report(outputs)
} catch {
    fail(error.localizedDescription)
}
