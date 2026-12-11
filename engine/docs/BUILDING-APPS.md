# Building and shipping apps on Linux

x86Sim runs and tests apps. The other half of iOS development without a Mac, building, signing, installing on a
real iPhone and publishing, is `x86sim dev`, the launcher's **Develop** page and the MCP server's `dev_*` tools: the
app toolchain in x86Sim's core (`tools/launcher/core/src/dev/`; its Swift, Ruby, JS, C# files, patches and pinned
versions in `tools/dev/`), which derives from [omarchy-apple-dev](https://github.com/joshuaswarren/omarchy-apple-dev).
Everything builds on Linux; no step runs on a Mac.

```sh
x86sim dev status                     # Swift, xtool, the iOS SDK, device tools, the optional pieces: what is ready
x86sim dev setup                      # install what is missing (no root): Swift from swift.org if there is none,
                                      # xtool, rcodesign, ipsw, pymobiledevice3, then a test build
x86sim dev setup sdk --xip ~/Downloads/Xcode_27.xip   # the iOS SDK, from Apple's Xcode download (free Apple ID)
x86sim dev setup xcode                # or: download Xcode.xip with the Apple Account sign-in, then the SDK from it
x86sim dev new HelloApp               # a SwiftUI app (xtool new), set up for iOS, tvOS, watchOS and visionOS
x86sim dev build HelloApp             # a simulator build; the .app's path is the last line
x86sim dev run HelloApp --phone QA    # build for that device's platform, install and launch: the edit-run loop
x86sim dev test HelloApp              # the same, then check it still runs and take a screenshot
x86sim dev test --xctest MyPackage    # a Swift package's XCTest / Swift Testing tests, built here, run on the device
x86sim dev device | ship | ship-mac | convert | auth   # real iPhones, App Store / TestFlight, macOS apps, Xcode projects
```

`x86sim dev help` lists every command. `--bg` runs a setup step in the background (one at a time; the Develop page
and MCP `dev_status` show its progress, `x86sim dev job --follow` its log).

## What a project can be

`x86sim dev build` / `run` detect the project's kind (the first rule that matches wins: the table's order, core
`dev/project.rs`) and run every step that kind needs, under the build lock, with a log; then they install and launch
the `.app`.

| Project | Detected by | How it builds | Setup beyond `x86sim dev setup` | Checked by |
|---|---|---|---|---|
| Swift package app (Swift, SwiftUI, Objective-C, C, C++) | `Package.swift` + `xtool.yml` | `xtool dev build`, then the app laid out as Xcode lays it out (Interface Builder files, privacy manifest and `ROOT_RESOURCES` at the bundle root, the app icon by `actool`, resources copied to the root) | none | `x86sim dev setup verify` |
| Kotlin Multiplatform | an xtool app whose `xtool.env` names `KMP_GRADLE_ROOT` | Gradle, Kotlin/Native's link for `ios_simulator_arm64` (Gradle skips it off a Mac), then the xtool app | Gradle | `tests/dev/kmp_e2e.py` (a Compose Multiplatform counter) |
| Xcode project or workspace | an `.xcodeproj` / `.xcworkspace` | Apple's open-source Swift Build through x86Sim's `xcodebuild` (scheme `$XCODE_SCHEME`, else the project's name) | `x86sim dev setup swiftbuild` (about 220 MB) | `tests/dev/xcode_e2e.py` (Objective-C, mixed workspace, widgets and watch apps, Swift packages) |
| Carthage | a `Cartfile` next to the Xcode project | `carthage bootstrap`, then the Xcode build | `x86sim dev setup carthage` (Carthage built from source) | `tests/dev/deps_e2e.py` |
| XcodeGen | `project.yml` | `xcodegen generate`, then the Xcode build | `x86sim dev setup xcodegen` | `tests/dev/deps_e2e.py` |
| Tuist | `Project.swift` importing ProjectDescription | the manifests evaluated with Tuist's ProjectDescription built for Linux, the project written by XcodeGen, then the Xcode build | `x86sim dev setup tuist` (needs xcodegen) | `tests/dev/deps_e2e.py` |
| CocoaPods | a `Podfile` | `pod install` (`x86sim dev pod ios install`), then the workspace | `x86sim dev setup cocoapods` (a pinned Ruby and CocoaPods in your home directory, about 70 MB) | `tests/dev/rn_e2e.py` |
| React Native, Expo | `package.json` with `react-native` / `expo` | npm install, `expo prebuild`, `pod install`, the CocoaPods workspace built by `x86sim tool xcbuild`; iPhone and iPad only | cocoapods; node / npm | `tests/dev/rn_e2e.py` (a fresh Expo app, a bare React Native app) |
| Capacitor, Ionic | `package.json` with `@capacitor/ios` (or `@capacitor/core` and a `capacitor.config.*`) | `npx cap add/sync ios` writes the Xcode project, then the Xcode build | swiftbuild; node / npm | `tests/dev/shells_e2e.py` |
| Cordova | `package.json` with `cordova-ios`, and `config.xml` | `cordova prepare ios`, then the Xcode build | swiftbuild; node / npm | `tests/dev/shells_e2e.py` |
| NativeScript | `package.json` with `@nativescript/ios` | `x86sim tool ns` prepares `platforms/ios` with a Linux-built metadata generator, then the Xcode build | swiftbuild; node / npm | `tests/dev/shells_e2e.py` |
| Godot 4 | `project.godot` | the Godot editor's headless export for iOS; always a device build (the template's simulator library is x86_64 only), converted for the simulator at install | swiftbuild; Godot and its iOS export template | `tests/dev/shells_e2e.py` |
| Unity | `ProjectSettings/ProjectVersion.txt` + `Assets/` | the Unity editor's export (IL2CPP, `tools/dev/shells/unity/X86SimBuild.cs`), then the Xcode build for the arm64 simulator | swiftbuild; the Unity editor for Linux with iOS Build Support and a license (`UNITY_EDITOR` / `UNITY_HOME`) | `tests/dev/shells_e2e.py --only unity` |
| Rust | `Cargo.toml` (or `src-tauri/Cargo.toml`) with a `[package]` name | cargo for `aarch64-apple-ios-sim` with the Darwin SDK and `ld64.lld`, then the `.app`; settings in `[package.metadata.ios]` | `x86sim dev setup rust` (rustup targets) | `tests/dev/rust_e2e.py`: UIKit through objc2, Tauri 2, Dioxus mobile, Bevy |
| .NET for iOS, MAUI | a `.csproj` whose target frameworks include `net*-ios` | the iOS workload on Linux, NativeAOT | `x86sim dev setup dotnet` (the first build runs it) | `tests/dev/dotnet_e2e.py` (a UIKit counter in C#) |
| Flutter | `pubspec.yaml` | `x86sim dev build` / `run` (MCP `dev_build` / `dev_run`): a debug build for the simulator with Flutter's simulator engine (JIT), as `flutter run` on a Mac; `x86sim dev flutter build` makes the release device build (`x86sim dev device` builds and installs, `x86sim dev ship` signs for the App Store). Plugins that ship only a podspec build with CocoaPods | `flutter` on PATH (or `FLUTTER`); for device builds `x86sim dev setup flutter` (Flutter's iOS gen_snapshot for Linux); llvm and rsync packages; cocoapods for podspec-only plugins | tests/dev/fixtures/flutter, `tests/apps/flutter_demo/build.sh` |
| Bazel `rules_apple` | `MODULE.bazel` / `WORKSPACE` naming rules_apple | does not build on Linux yet; `x86sim dev build` names the reason (`tools/dev/bazel/README.md`) | | `tests/dev/deps_e2e.py` (the refusal) |

An Xcode project next to a `Package.swift` builds as the project. A `Package.swift` without `xtool.yml` is not an app
(add one: `version: 1` and a `bundleID`). Unreal Engine iOS projects do not build on Linux: Epic builds iOS only on a
Mac (the Windows editor through Remote Build to a Mac), the engine's iOS libraries come only for macOS hosts or from
UnrealBuildTool's Xcode-driven Apple toolchain, and that toolchain has no Linux port.

Notes per toolchain:

- **Xcode projects.** Swift Build is the build engine Xcode itself uses, with Xcode's build-setting specs: product
  types, embedding of extensions, watch apps and App Clips, signing, Info.plist processing, Swift packages. x86Sim's
  `xcodebuild` (`x86sim tool xcodebuild`) is the `xcodebuild` command line on top of it (`build`, `test`,
  `build-for-testing`, `test-without-building`, `archive`, `-exportArchive`, `-create-xcframework`,
  `-showBuildSettings`, `-list`), with `xcrun`, `xcode-select` and `fastlane` beside it, so CI scripts, Makefiles and
  fastlane lanes run unchanged with x86Sim's dev bin dir (`~/.local/share/x86sim-dev/bin`, written by `x86sim dev
  setup`) first on `PATH`; `x86sim tool --wrappers DIR` writes the same into any dir. `xcodebuild test` runs the tests on an x86Sim device through `x86sim test` (the destination's `name=` or
  `$XCODEBUILD_PHONE` names it). Known gaps: UI-test targets (they need
  Xcode's XCTRunner.app), schemes Xcode would generate for a project without shared schemes (no test target), some
  App Intents metadata (the app then builds without its App Shortcuts registered, and says so), script phases that
  use BSD-only flags at absolute paths, and Interface Builder files the Linux `ibtool` refuses.
  `x86sim dev convert APP.xcodeproj [--target T] [--configuration NAME] [--bundle-id ID] [--out DIR]` turns a
  project into an xtool package for editing (in `<project dir>/omarchy-xtool`: Package.swift, xtool.yml, xtool.env,
  the Info.plists with their settings resolved, links to the sources; the app extensions it embeds become targets of
  their own; SiriKit intent definitions get their Swift from `x86sim tool intentbuilderc`); it is not needed to build
  one. What it cannot carry over (CocoaPods, ObjC sources, run-script phases, unmapped settings, Interface Builder
  files `ibtool` refuses) is one `warning:` line each.
- **React Native and Expo.** Debug builds load their JavaScript from Metro on the host, which the devices reach as
  their own localhost (port 8081); `x86sim dev run` starts it and edits arrive by Fast Refresh. `x86sim dev reload`
  reloads the JavaScript (`r` in Metro), `x86sim dev metro DIR --stop` ends Metro. `x86sim dev device` makes a
  Release device build and installs it with `xtool install`.
- **Flutter on the simulator.** `x86sim dev build` / `x86sim dev run` (MCP `dev_build` / `dev_run`) in a Flutter app,
  or `x86sim dev flutter build --simulator [DIR] [KEY=VALUE ...]`, make what `flutter run` / `flutter build ios
  --simulator` make on a Mac: a debug build in which Flutter's simulator engine (the `ios-arm64_x86_64-simulator` slice
  of Flutter.xcframework, a JIT engine) runs the app's kernel snapshot. No gen_snapshot is needed, so `x86sim dev setup
  flutter` is not either. The steps are the device build's below, against the simulator SDK in the Debug configuration
  (a flavor's `Debug-<flavor>`): `flutter assemble` (`debug_ios_bundle_flutter_assets`), the Runner and its plugins
  (CocoaPods ones for `iphonesimulator`), extensions, icons, storyboards, the Info.plist with the simulator's platform
  keys, then the bundle ad-hoc signed: `DIR/build/ios-linux-sim/Runner.app`. Flutter runs on simulators in debug mode
  only, so `--release` is refused. As with every debug Flutter build, the first passes through new code run slowly
  while the Dart VM compiles it (the first flings of a list), then it keeps up. A release device build installed with
  `app_install` runs but its screen stays black (the engine's Metal drawables are wide-gamut `BGRA10_XR`, which
  x86Sim's Metal-to-Vulkan service does not make over a surface yet); `app_install` says so in its notes.
- **Flutter on a device.** Flutter ships its iOS AOT compiler (`gen_snapshot`) for macOS only: `x86sim dev setup flutter` builds
  the same compiler from the Dart SDK at the revision the `flutter` on PATH pins (`FLUTTER` overrides it; 7 GB of
  Dart SDK and its build tools from googlesource.com in `~/.cache/omarchy-apple-dev/flutter`, about 12 minutes) and
  puts it in Flutter's engine cache, the macOS one kept beside it as `gen_snapshot_arm64.macos` (a Flutter upgrade
  restores the macOS one; the build then asks for the step again). `x86sim dev flutter build [--install] [DIR]
  [KEY=VALUE ...]` makes a release arm64 build: `flutter assemble` with x86Sim's shims for Xcode's tools first on
  PATH, the Runner and its plugins as one Swift package built by Swift Build (plugins with only a podspec through
  CocoaPods and `x86sim tool xcbuild`), the app extensions the Runner embeds as a second package
  (`PlugIns/<name>.appex`), the icons (`actool`), the storyboards the Runner target lists (`ibtool`) and the
  Info.plist with the configuration's settings. It writes `DIR/build/ios-linux/Runner.ipa` (unsigned: `--install`
  signs and installs it with xtool, as `x86sim dev device` does) and a dSYM per image in `build/ios-linux/dSYMs`.
  `KEY=VALUE` arguments are `--dart-define`s. Env: `BUNDLE_ID`, `BUILD_NAME`, `BUILD_NUMBER`, `MIN_IOS` (defaults:
  the Runner target's settings in the configuration and `pubspec.yaml`), `FLAVOR` and `TARGET` (`flutter build ios
  --flavor` and `-t`: the scheme and its Release configuration with Flutter's own matching), `SPLIT_DEBUG_INFO` and
  `DART_OBFUSCATION` (`--split-debug-info` / `--obfuscate`), `STRIP_FRAMEWORKS="A B"` (frameworks left out; one still
  loaded is refused), `WEAK_FRAMEWORKS` (weak-linked, imports included; default `SwiftUICore`, which Swift
  autolinking adds for SwiftUI importers and iOS before 18 lacks; empty: none) and `WEAK_IMPORTS` (only the Runner's
  imports made weak). `x86sim dev flutter ship [--upload] [DIR]` (also `x86sim dev ship` in a Flutter app) signs a
  copy of the build for the App Store as `x86sim dev ship` does (the TEST identity without `ASC_KEY_ID`; each
  extension with its own profile; the configuration's `CODE_SIGN_ENTITLEMENTS` unless `ASC_ENTITLEMENTS_PATH` is set),
  validates `build/ios-linux/Runner-store.ipa` offline and uploads it with `--upload`. Device builds are release
  builds; no hot reload (on the simulator either). A storyboard beyond Flutter's template may use something the Linux `ibtool` does not compile
  yet; extensions that need packages of their own do not build yet.
- **Linux versions of Xcode's tools.** `ibtool` (nibs and storyboards byte for byte as Apple's ibtool makes
  them; an iOS file it refuses goes to sweetpad's ibtool), `momc` and `xcstringstool` are x86Sim's
  (`x86sim tool NAME`); `actool` is a Swift package (`tools/dev/actool`) that setup builds. Setup writes a one-line
  `exec x86sim tool NAME` file wherever other programs look for these (the SDK bundle, x86Sim's dev bin and shim dirs).
- **Updating x86Sim.** Those files name the x86sim that wrote them; an install made before the toolchain moved into
  x86Sim (or from another checkout) has them pointing elsewhere: `x86sim dev status` shows **Tool files** to update,
  and `x86sim dev setup repair` (the Develop page's Update) rewrites them all and re-registers the SDK. It downloads
  nothing: Swift, xtool, the SDK, Swift Build, CocoaPods and the rest stay where they were installed.

## Real devices and publishing

- **Run on a device**: `x86sim dev device` (core `dev/device/`) builds, signs, installs and launches the app on an
  iPhone over USB or the tailnet, attaches LLDB, streams its console and symbolicates crash reports. It drives
  pymobiledevice3 (its venv), xtool, ipsw and lldb, which `x86sim dev setup` installs. Sign in once with `x86sim dev auth`.

  ```sh
  x86sim dev device                       # USB: build, app icon, sign, install, launch
  x86sim dev device --lldb                # ... then LLDB on it (no root; Swift p / po); --attach: the app already there
  x86sim dev device --lldb --sudo         # through a kernel tunnel and `debugserver lldb` instead
  x86sim dev device --rsd HOST PORT App.ipa --console 20 --symbolicate   # a signed build through an RSD address
  x86sim dev device tailnet-pair          # once, phone on USB, iOS 27: a pairing record that works from any host
  x86sim dev device --over-tailnet 100.x.y.z App.ipa --console          # no cable, no Mac (sudo for the TUN device)
  x86sim dev device tailnet 100.x.y.z --hold 600                        # just the tunnel: prints RSD HOST PORT
  x86sim dev device symbolicate crash.ips --binary App.app/App          # an .ips report against local Mach-O files
  ```

  `--console [SECONDS]` streams the app's output, then prints `running after N s: yes/no` and `fatal text seen:
  yes/no` and stops the app (exit 1 when the launch never started, e.g. a locked phone). `--symbolicate [DIR]` pulls
  the phone's crash reports (default `./crash-<UTC time>`) and prints each with the app's and its frameworks' frames
  resolved. LLDB: `LLDB_CMDS` (commands after the attach, one per line), `LLDB_LOAD_LEVEL=complete` (full system
  symbols, minutes over the tunnel), `LLDB_PYTHONHOME` (a CPython of the version lldb links), `LLDB_PLAIN=1` (the
  toolchain's lldb: no Swift expressions), `DDI_DIR` (another Developer Disk Image). The first `--lldb` per iOS build
  copies the phone's Swift runtime out of its shared cache (a few GB) into `~/.cache/omarchy-apple-dev/DeviceSupport`.
  Over the tailnet the phone needs Wi-Fi on (any network) and the Tailscale app connected; the pairing record
  (`~/.local/share/pymobiledevice3/remote_<udid>.plist`) holds a private key: copy it like an SSH key. `--network`
  (mDNS, same LAN) is blocked by iOS 26 for Linux hosts.
- **Publish**: `x86sim dev ship` builds an xtool project's release `.ipa` as Xcode lays it out (the build-environment
  Info.plist keys, SwiftPM's dynamic libraries as frameworks, the App Intents metadata and App Shortcuts training
  Xcode writes), signs it inside-out with rcodesign and validates it offline against what App Store Connect rejects.
  Without `ASC_KEY_ID` it signs with a local TEST identity (Apple rejects it: it checks the pipeline); with an App
  Store Connect API key (`ASC_KEY_ID`, `ASC_ISSUER_ID`, `ASC_KEY_PATH`) it makes or reuses the Apple Distribution
  certificate (the key stays on this machine), registers the bundle ids, enables the capabilities the app's
  entitlements request (`ASC_ENTITLEMENTS_PATH`: push, Sign in with Apple, Associated Domains; `APP_GROUPS`) and makes
  the App Store profiles; `--upload` sends it to TestFlight; `--xcarchive [PATH]` adds an `.xcarchive` for Xcode's
  Organizer. `ASC_EXPORT_OPTIONS` takes an Xcode ExportOptions.plist (team, certificate, named profiles);
  `ASC_SIGNING_KEY` / `ASC_SIGNING_CERT` / `ASC_PROFILE` with `x86sim dev ship given-identity` sign with an identity
  made elsewhere. `--device [TEAMID]` / `--simulator` lay the app out for an install instead. Each step also runs on
  its own: `x86sim dev ship validate | upload | publish | xcarchive | provision-dev | sign-dev | fill-team-prefix |
  appintents ...` (`publish` attaches the uploaded build to its App Store version and fills What's New from a
  release_notes.json; `provision-dev` + `sign-dev` sign a development `.ipa` for a phone without xtool). App
  Shortcuts training needs Xcode's SiriSSUKitModel resources, which `x86sim dev setup sdk` keeps beside the SDK cache
  (or `SSU_RESOURCES`).
- **macOS apps**: `x86sim dev ship-mac [DIR]` builds a SwiftPM package's macOS `.app` (`build/<PRODUCT>.app` and
  `.zip`) as Xcode lays it out: local dylibs and frameworks in Contents/Frameworks, the app target's resources also flat
  in Contents/Resources, its xibs compiled to nibs (ibtool's macOS compiler; one it cannot compile is left out with a
  warning), the app icon from its asset catalogs, Info.plist from the package root, each xtool.yml extension as
  PlugIns/<name>.appex. It signs inside-out with the Developer ID identity in `DEVELOPER_ID_DIR` (`key.pem` +
  `cert.pem`, default `~/.config/omarchy-apple-dev/developer-id`; only the Account Holder can make that certificate,
  in the developer portal), else ad hoc; `--notarize` notarizes and staples it (`ASC_KEY_ID`, `ASC_ISSUER_ID`,
  `ASC_KEY_PATH`, or `ASC_API_KEY_FILE`). Restricted entitlements (`com.apple.developer.*`) need an embedded profile:
  `x86sim dev ship-mac provision [ENTITLEMENTS] [--force]` enables the capabilities the entitlements claim and writes
  a Developer ID profile per bundle into `build/provision/` (certificate id from `DEVELOPER_ID_CERT_ID` or
  `$DEVELOPER_ID_DIR/certificate-id`). `PRODUCT`, `BUNDLE_ID`, `VERSION`, `BUILD_NUMBER`, `MACOS_MIN`,
  `ENTITLEMENTS`, `APPICON` and `ACTOOL` override the defaults.
- **Without Xcode.xip**: `x86sim dev setup toolchain --mode no-xcode` makes a sysroot from a connected iPhone (or
  Apple's public iOS update) instead, and `x86sim dev nosdk` builds Objective-C, Swift, Flutter, React Native and
  SwiftUI apps for a real iPhone with it, signs and uploads them ([NO-XCODE.md](NO-XCODE.md)).
- A device build made here also runs on x86Sim: `x86sim install` converts an `.ipa`, an `.xcarchive` or a device
  `.app` for the simulator ([USAGE.md](USAGE.md#device-builds)).

## Apple Account

One sign-in serves Xcode downloads and the dev toolchain's signing: `x86sim account`
(`tools/launcher/core/src/account.rs`) and the launcher's Settings > Apple Account.

```sh
x86sim account login me@example.com          # password (no echo, never stored) and a two-factor code
x86sim account login                         # also signs xtool in with the same password entry, once
x86sim account status                        # who is signed in, what it can do, when it needs renewing
x86sim account download-xcode --list         # the Xcode releases this account can download
x86sim account download-xcode 27.2           # Xcode.xip (resumable), checked, then the SDK and the rest from it
x86sim account verify-xip Xcode_27.2.xip     # only the check
x86sim account logout
```

- **Sign-in.** Apple's web sign-in for developer.apple.com (idmsa.apple.com): SRP-6a with SHA-256, the password
  stretched with PBKDF2. Apple gets only the SRP proof; the password never leaves the process and is not stored.
  Two-factor is the code Apple pushes to the account's trusted devices, or an SMS (`sms` at the prompt). The session
  (cookies) goes into the Secret Service keyring (`secret-tool`), else a 0600 file under `~/.config/x86sim`. The
  account holder's name is neither kept nor shown.
- **Xcode download.** `download-xcode` takes the release from developer.apple.com's download list, downloads the
  `.xip` with curl into your download folder (a `.part` file resumes) and checks it before use: its size, the xar
  table of contents' checksum, Apple's signature (the certificate chain up to Apple Root CA, pinned by fingerprint)
  and the archived checksum of its content. Then it builds the dev SDK from it (`x86sim dev setup sdk --xip`; XCTest's
  frameworks come with it), takes Xcode's 3D device models (the iPhone Duo's, into `~/.local/share/x86sim/devicemodels`)
  and compares Xcode's device types with x86Sim's (`--update-devicetypes` writes `cli/lib`). The `.xip` is kept unless
  `--delete-xip`.
- **Signing.** xtool cannot use the web session: Apple's developer services want a GrandSlam token. `login`
  drives xtool's own password sign-in once from the same password entry (and a second code if Apple asks), so the
  user signs in once. `x86sim dev auth` is xtool's sign-in by itself.
- There is no MCP tool for any of this: agents never get the user's credentials.

A free Apple ID is enough to download Xcode for the SDK and to install on your own device; TestFlight and the App Store
need a paid developer account. The toolchain installs into your home directory (`x86sim dev setup` never runs sudo;
when xtool's build needs system packages, `dev status` prints the command for your distribution).
`tools/dev/UPSTREAM.toml` records the omarchy-apple-dev commit the toolchain matches and where each of its files lives
here, for comparing with upstream by hand.
