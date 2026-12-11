# Building without Xcode (the no-Xcode mode)

The no-Xcode mode builds apps for a **real iPhone** without the Xcode download. Its build files come from an iPhone
you connect (link stubs cut from its system libraries), or from Apple's public iOS update download when none is
connected, plus headers written for x86Sim (`tools/dev/nosdk/headers`) and the public Objective-C runtime headers.
Nothing here builds for the simulator: simulator builds need the SDK from Xcode.xip ([BUILDING-APPS.md](BUILDING-APPS.md)).
The mode is experimental.

```sh
x86sim dev setup toolchain --mode no-xcode            # the sysroot from a connected iPhone (USB, unlocked, trusted,
                                                      # Developer Mode on), the Swift standard library and overlays
x86sim dev setup toolchain --mode no-xcode --ipsw     # no phone: Apple's public iOS update (--ipsw=BUILD, --device MODEL)
x86sim dev nosdk flutter-build ~/src/my_flutter_app   # a Flutter app to an unsigned Runner-unsigned.ipa
x86sim dev nosdk ship --upload ~/src/my_flutter_app   # signed for the App Store, validated, uploaded to TestFlight
x86sim dev nosdk help                                 # every command
```

Everything lives under `$SDKFREE_HOME` (default `~/.local/share/omarchy-apple-dev/sdk-free`): `iPhoneOS.sdk` (the
sysroot), `toolset/` (ld64.lld, dsymutil), `bin/actool`, `swift/` (the Swift modules), and the commands under their
old names, which setup writes as one-line wrappers: `cc.sh`, `swiftc.sh`, `flutter-build.sh`, `ship.sh`,
`swiftui/swiftui-build.sh`, `swiftui/dumpgen`, `react-native/{rn-build,rncc,rn-js}.sh`, `swift/chk-undef.sh`, and
`shims/` (the stand-ins for Xcode's command-line tools that `flutter assemble` runs: xcrun, clang-darwin, lipo,
otool, install_name_tool, strip, dsymutil, ld, codesign, xcodebuild; `XCRUN_SHIM_LOG=FILE` records their calls).
Re-running setup is safe: finished stages are skipped. The phone's shared cache (about 7 GB) or the update download
lands in `$SDKFREE_HOME/cache` (`SDKFREE_TMP` moves it) and is deleted once the stubs are cut; the download route
builds the cache reader apfs-fuse from a pinned commit (fuse3 headers, cmake, a C/C++ compiler, bzip2, zlib).

## What works

- **Objective-C and C** with UIKit: `x86sim dev nosdk cc [-c] main.m -o main.o` is clang for arm64 iOS against the
  sysroot only (`NOSDK_MIN`: the deployment target, default 17.0). Link with
  `$SDKFREE_HOME/toolset/ld64.lld -arch arm64 -platform_version ios 17.0 26.0 -syslibroot $SDKFREE_HOME/iPhoneOS.sdk
  -lSystem -lobjc -framework UIKit -framework Foundation -o App main.o`.
- **Swift**: `x86sim dev nosdk swiftc [-Onone] -o OUT main.swift ...` compiles and links against the Swift runtime
  on the iPhone (`NOSDK_SWIFT_MIN`, default 17.0). `import Foundation` works through the overlay modules setup builds
  (ObjectiveC, Darwin, Dispatch, CoreGraphics, Foundation: from the last open sources, swift-5.3, over a Darwin
  include tree from apple-oss-distributions): String/NSString, Data, URL, NSArray and NSSet bridging.
  `x86sim dev nosdk chk-undef OBJECT` lists the Foundation / Objective-C class symbols an object needs that the
  sysroot's stubs do not have (exit 1 when one is missing): it would fail to link here or to load on the phone.
- **Flutter**, release and debug: `x86sim dev nosdk flutter-build [--debug] APP` runs `flutter assemble` with the
  shims, compiles the Objective-C Runner (`tools/dev/nosdk/runner`), the Objective-C plugins in `PLUGIN_SRC="DIR ..."`
  (system libraries they link: `PLUGIN_LIBS="sqlite3"`) and the Swift plugins listed in the app's
  `.flutter-plugins-dependencies` (registered by their runtime class names), links, and compiles the icons
  (actool) and storyboards (ibtool). Output: `APP/build/ios-sdkfree/<mode>/Runner.app` and `Runner-unsigned.ipa`
  (`BUNDLE_ID` overrides the bundle id). Needs flutter on PATH with Flutter's Linux iOS `gen_snapshot` for release
  builds (`x86sim dev setup flutter`), and zip and rsync. Plugins known to build: `sqflite`, `path_provider`, `geolocator`, `image_picker`,
  `permission_handler` (Objective-C), `shared_preferences_foundation`, `url_launcher_ios` (Swift). For an App Store
  upload the icon catalog must be single-size (one universal 1024 entry): a classic multi-size catalog makes an
  `Assets.car` that App Store processing never finishes.
- **Signing and TestFlight**: `x86sim dev nosdk ship [--upload] APP` stamps the release Runner.app's build keys,
  signs it with an Apple Distribution identity and an App Store profile, validates it offline and uploads it: the
  same steps and account variables as `x86sim dev ship` (`ASC_KEY_ID`, `ASC_ISSUER_ID`, `ASC_KEY_PATH`,
  `ASC_ENTITLEMENTS_PATH`, `BUILD_NUMBER`; without `ASC_KEY_ID` a TEST identity). Development installs: `x86sim dev
  ship provision-dev` + `sign-dev`, or `xtool install` with a free Apple ID (not yet checked in this mode).
- **SwiftUI**, a subset: `x86sim dev nosdk swiftui-build [-Onone] -o OUT App.swift ...` (below).
- **React Native** (0.87): `x86sim dev nosdk rn-js APP OUT` bundles the JavaScript with Metro, compiles it to Hermes
  bytecode (`HERMESC`, else the app's `node_modules/hermes-compiler`; the same version as the runtime) and runs RN's
  codegen; `x86sim dev nosdk rn-build --rn DIR --codegen DIR --out DIR [--safe-area DIR] [--name APP]` compiles the
  app target (main.m, AppDelegate.mm, RCTAppDependencyProvider.mm, the codegen providers) with `rncc` (cc with
  libc++ first and the header shims in `tools/dev/nosdk/react-native/headers`, `NOSDK_SHIM` replaces them) and links
  it against Meta's prebuilt `React`, `ReactNativeDependencies` and `hermesvm` frameworks. `--rn DIR` holds `app/`
  (the sources and Info.plist) and `artifacts/` with the ios-arm64 slices of
  `react-native-artifacts-<v>-reactnative-core-release.tar.gz` (`core/`), `-reactnative-dependencies-release.tar.gz`
  (`deps/`) and `hermes-ios-<v>-hermes-ios-release.tar.gz` (`hermes/`) from Maven Central (`com/facebook/react`,
  `com/facebook/hermes`). The template's `react-native-safe-area-context` needs its generated C++ headers first.
  A build from current sources launched on an iPhone and kept running (the screen was not checked).

## What it gives up

- SwiftUI beyond the subset below, and Swift that imports frameworks without an overlay (Combine, WebKit, ...);
  `NSDictionary(dictionary:)` in user code (a Swift 6.4 IRGen crash).
- System frameworks beyond Foundation, UIKit, CoreGraphics, QuartzCore, CoreFoundation, UserNotifications,
  SafariServices (for `url_launcher_ios`) and the C library: a plugin that needs another needs its headers first.
- App extensions and widgets, macOS apps.
- Debug builds run on a device only under a debugger (iOS 26 and later refuse the debug engine otherwise).

## SwiftUI

`tools/dev/nosdk/swiftui/SwiftUI.swift` is x86Sim's own declaration file for a `SwiftUI` module (no Apple file):
the types an app needs, with signatures checked against the mangled symbols the iPhone's SwiftUI exports.
`swiftui-build` builds it into `$SDKFREE_HOME/swift/swiftui` with library evolution (again when the source is newer),
compiles the app against it, checks every SwiftUI symbol the app object needs against the sysroot's stubs (`SwiftUI
symbols checked, missing 0`; a `MISSING` line names a symbol the device does not have, and the build stops), and
links with `-framework SwiftUI -framework SwiftUICore -framework Combine`. The demo is
`tools/dev/nosdk/swiftui/HelloApp.swift`. An older sysroot without the SwiftUI, SwiftUICore, Combine,
CoreTransferable and DeveloperToolsSupport stubs needs `x86sim dev setup repair --mode no-xcode`.

- Ran on an iPhone (iOS 27.0.1): `App`, `WindowGroup`, `VStack(alignment:spacing:)`, `Text`, `Button`, `@State`,
  `EmptyView`, `TupleView` (2 and 4 children).
- Build with a clean symbol check, not yet run on a phone: `Color` (red, green, blue, orange, gray, primary), `Font`
  (largeTitle, title, headline, body), `Image(systemName:)`, `padding(_:)`, `font(_:)`, `foregroundColor(_:)`,
  `foregroundStyle(_:)`, `ShapeStyle`; `List` (`Selection` first; `List { }` is `where Selection == Never`), `ForEach`
  over `Range<Int>`, `NavigationLink(destination:label:)`, `navigationTitle(_:)`, `LocalizedStringKey`.
- Blocked by the device: `NavigationStack` (no exported symbols); `@Binding` (`State.projectedValue` and
  `Binding`'s plain inits are not exported); `@Environment` (no exported `Environment.init(_:)`). `@Observable` needs
  the `Observation` module built from the Swift source tag first (the device has `libswiftObservation.dylib`, the
  toolchain the macro plugin).

**The layout rule.** The iPhone's SwiftUI types are frozen and pass small values in registers. A resilient
declaration (no `@frozen`, no stored fields) makes the app pass a result slot the device never writes, and the
device then frees garbage. `Text`, `HorizontalAlignment`, `State` and `TupleView` carry the device layout (`Text` is
32 bytes: a two-word payload, a tag byte, the modifier array); generic returns such as `VStack` and `WindowGroup` stay
safe through runtime metadata. `TupleView` must stay single-generic (`TupleView<T>`): the parameter-pack form mangles
differently. Result-builder methods are `@inlinable`.

**Adding a type:**

1. `x86sim dev nosdk dumpgen Color --cache <dyld_shared_cache_arm64e> --scratch <dir> [--demangled syms.txt]`
   prints the device's stored fields, nested types, conformances and how many exported symbols mention it (from
   `ipsw swift-dump`, cached in the scratch dir: keep it out of the repo).
2. Declare it in `SwiftUI.swift` with that field structure; `@frozen` only for the device's real frozen layout;
   everything else a `fatalError()` body that links the device's symbol.
3. Check its size: a `take(MemoryLayout<T>.size)` line in `tools/dev/nosdk/swiftui/layout-probe.swift`, built with
   `swiftui-build`, read from `llvm-objdump -d` of the probe (-O folds the sizes into constants in `main`).
4. Build the app: `missing 0` is the gate.
5. Run it on a phone before calling it working.

## App Store Connect records

`ship --upload` needs the App Store Connect app record for the bundle id before the first upload: the API cannot
create apps (an App Manager key may only read and update `/v1/apps`), so it is made once per bundle id in the web UI.
Bundle ids are API work: `ship` registers the bundle id when it makes the App Store profile, and it then shows in the
web UI's bundle list (within about 80 s).

1. Open https://appstoreconnect.apple.com/apps (deep links render an empty page: start at the root).
2. Click the **New App** icon button, then **New App** in its menu.
3. Fill every field (Create stays disabled until then): name, primary language, the bundle id from the list, a SKU,
   platform iOS, user access Full Access. Create.
4. For internal TestFlight testing: in the app's TestFlight tab, make an internal group and add the team's
   accounts. Internal builds need no review.
