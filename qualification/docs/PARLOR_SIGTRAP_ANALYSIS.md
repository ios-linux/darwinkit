# Parlor Ubuntu launch failure · run 47542340166

**UIKit rejected the xcross-generated Runner because it did not adopt the required UIScene lifecycle.** Runner executed a guest AArch64 `BRK #0` in the simulator shared cache. The original Parlor SwiftUI host in Option A directly addresses that condition in source. This run exercised the generated host, so successful Option A launch remains unverified.

## Evidence from artifact 15943443116

The [diagnostic archive](artifact/qualification.zip) contains 36 entries. Its SHA-256 is `b825a0599bb4eb5f3cefae85b58ea17e91992f67b5f67cb61cada99bfc88ade0`. The separate app tar digest recorded inside it is `c95a6dc8169bf35905f200daaef3cad87f0a47816ac3f0bfc6270a859a4edbac`. The archive contains neither that tar nor the final bundle plist. [GitHub Actions run](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47542340166)

1. The receipt identifies Ubuntu 24.04, arm64 iOS Simulator, xcross 2.1.3, Xcode SDK build 27B52 and Parlor commit `719926cb872267b2f7be3c07d2da12114bef465f`. The runtime fetch identifies iOS 27.2 build 24B8117. The installed executable was `Parlor.app/Runner` and the display name was “Parlor”. [Build receipt](artifact/build-receipt.json) · [Installed metadata](artifact/0006-listapps.json)
2. PID 5843 reached UIKit startup and FrontBoard scene negotiation. At line 1055, the final Runner oslog entry identifies `_UIApplicationEvaluateRuntimeIssueForNoSceneLifecycleAdoption(void)_block_invoke`, `UIApplication_RuntimeIssues.m:106`, and says “Application failed to launch: UIScene life cycle is required for apps built with this SDK.” Earlier scene/session objects are system setup and do not establish adoption by the app. The nearby multiline XPC stacks are earlier logging events on other threads, not the crash unwind. [Runner oslog](artifact/parlor-launch/oslog.Runner.5843.log)
3. The guest exception record gives PC = LR = `0x1c47c6c48`, instruction word `0xd4200000` (little-endian bytes `00 00 20 d4`), immediate bits 20–5 equal to zero, SP `0x7ffff2dfd6e0`, FP `0x7ffff2dfd720`. PID 5843 exited due to SIGTRAP at 17:04:18.863739 after 30,167 ms. The opcode alone gives no reason string. The same process's terminal UIKit diagnostic supplies it. [Launch stderr](artifact/parlor-launch/launch.stderr) · [Exit state](artifact/0018-parlor-exit-state.json)
4. The saved return address at frame 23 resolves to Runner’s `main`, UUID `4c4c44ec-5555-3144-a1f5-25f55a77bc74`, load `0x7ffff5f53000`, offset `0xd98`, unslid `0x100000d98`. It is a caller, not the faulting instruction. Frames 0–22 and 24 are classified as shared cache, frame 25 as anonymous. The archive lacks cache symbols or a cache image map sufficient to name the precise function containing PC. The oslog identifies the reporting check, not a symbolication of PC to line 106. [Symbolication](artifact/parlor-launch/symbolication.txt)
5. The first readiness probe timed out waiting for MercuryPoster. Later probes saw SpringBoard. LLDB’s subsequent attempt targeted PID 6548, already absent. Its stdout is empty. Neither supplies another crash stack. Both kernel fault snapshots and the combined renderer/kernel fault file are empty. The renderer logged delayed command buffers, including completions. The summary counted zero renderer fault lines and zero crash reports. There is no standalone dyld error file. Launch stderr records successful dyld_sim preparation and 9,167 thunk calls. The fetch log’s ignored libswiftWebKit extraction link does not explain a process that reached this explicit UIKit check. [Readiness stderr](artifact/0008-launch-ready.stderr.txt) · [LLDB stderr](artifact/0019-parlor-lldb-reproduction.stderr.txt) · [Renderer log](artifact/0016-renderer.log) · [Summary](artifact/summary.json)

## How the source accounts for the evidence

**Generated host.** In cross-mac’s `.github/workflows/qualify-production-apps.yml`, the Ubuntu trial runs `xcross compose build` and verifies `$app/Runner` plus ComposeApp.framework. In the local xcross v2.1.3 source at commit `d618293e1ac349a82a0002ad67f31392f2980817`, `packages/xcross/lib/src/shared/compose/build/objc_runner_builder.dart:154–172` emits an Objective-C application delegate. It creates a UIWindow from screen bounds in `application:didFinishLaunchingWithOptions:`, sets its root controller, and invokes UIApplicationMain with that delegate. It supplies no scene delegate or scene connection handler. This explains UIKit's rejection. The code generator establishes the host language independently of the symbol name “main”.

**Plist and resources.** The original plist already contains UIApplicationSceneManifest with UIApplicationSupportsMultipleScenes set to false. That value permits a single scene. The xcross v2.1.3 ComposeInfoPlist builder reads the original partial plist from candidate paths including Parlor's path and merges its keys. The installed-app listing is a metadata projection, not a plist dump. There is no basis for diagnosing one missing key or claiming the final plist definitely omitted the manifest. A generated legacy delegate paired with SwiftUI-oriented metadata is materially different from running the SwiftUI entry point. No missing asset, Bundle.main lookup, Swift unexpected-error message, Swift fatalError, dyld unresolved symbol or missing-framework termination appears as the cause in this capture.

**arm64host.** In `repos/x86sim/linux/arm64jit/jit.cpp:1578–1599`, the breakpoint path computes the Darwin signal and BRK ESR from the guest instruction, offers debugger and guest signal delivery, then prints guest state, walks the frame chain and dies by SIGTRAP. The implementation’s translator-fatal path instead logs “translator fatal” and aborts. The exception number 8 in the log is the translator's guest-exception enum value, not a Linux signal number. The frame walker at line 1512 prints LR separately and starts numbered entries at the saved return address at [FP+8]. The register printer pads the last row with zero for x31. SP is the separately reported value. The observed path is consistent with normal translation and delivery of the guest breakpoint.

**Option A.** At the same pinned app commit, `iosApp/iosApp/iOSApp.swift` declares a SwiftUI @main App whose body is a WindowGroup presenting ContentView. That is an app-owned scene. `cross-mac/integrations/option-a/parlor/xtool.yml` selects that file, ContentView.swift and ComposeContainerViewController.swift, and points xtool to the prepared original plist. The sibling `native-resources.py` reads the source plist, prepares debug localizations and catalog resources and writes the plist with its scene manifest preserved. In xtool, OriginalHostBuildOperation forwards that plist to BundleAssembler, which merges its keys. These inputs address the known lifecycle mismatch. The packaged resources preserve app fidelity, but the recorded failure specifically requires correcting the host lifecycle. A first-launch capture from the resulting Option A bundle reaching Parlor UI on the same runtime would verify the outcome. No x86sim, xtool or cross-mac implementation defect is established by this crash that warrants a fix.patch. The separate legacy xcross Compose generator still emits the incompatible delegate.

## Captured register file and saved return addresses

Verbatim arm64host output follows. “cache” is the reporter's mapping classification.

```text
arm64host: guest exception 8 at pc 0x1c47c6c48 cache (insn d4200000) lr 0x1c47c6c48 sp 0x7ffff2dfd6e0
arm64host:   x0  0000000300240011 x1  0000000008000100 x2  0000000000000001 x3  0000000000000000
arm64host:   x4  0101010101010101 x5  000000000000000a x6  00007ffff2dfd560 x7  0000000000000000
arm64host:   x8  000000022eeb0000 x9  6b8b4567327b2300 x10 0000000000000008 x11 000020000000078c
arm64host:   x12 0000000300240008 x13 000020000000078c x14 000000030353c600 x15 000000022e178f50
arm64host:   x16 00000001d17c24d8 x17 8000000300a00400 x18 0000000000000000 x19 0000000300240000
arm64host:   x20 000000030353c670 x21 00007ffff2dfd838 x22 0000000300206e00 x23 0000000300002200
arm64host:   x24 00000003022445c0 x25 000000022e3df000 x26 0000000301802a80 x27 0000000000000001
arm64host:   x28 0000000301019240 x29 00007ffff2dfd720 x30 00000001c47c6c48 x31 0000000000000000
arm64host:   lr 0x1c47c6c48 cache
arm64host:   #0 0x1e673ffb8 cache
arm64host:   #1 0x1e6727fa0 cache
arm64host:   #2 0x1c47e896c cache
arm64host:   #3 0x1c4210b68 cache
arm64host:   #4 0x1e2a4221c cache
arm64host:   #5 0x1e2a4271c cache
arm64host:   #6 0x1e2a4208c cache
arm64host:   #7 0x1e2aa699c cache
arm64host:   #8 0x1e2a4f344 cache
arm64host:   #9 0x1e2a695f0 cache
arm64host:   #10 0x1e2a6ac38 cache
arm64host:   #11 0x1e2a4f344 cache
arm64host:   #12 0x1e673ffb8 cache
arm64host:   #13 0x1e672a60c cache
arm64host:   #14 0x1d1840ad0 cache
arm64host:   #15 0x1d183fb74 cache
arm64host:   #16 0x1c01e5c40 cache
arm64host:   #17 0x1c01e5b88 cache
arm64host:   #18 0x1c01e5374 cache
arm64host:   #19 0x1c01e4520 cache
arm64host:   #20 0x1c01df4d4 cache
arm64host:   #21 0x21d3c19ac cache
arm64host:   #22 0x1c543f4d4 cache
arm64host:   #23 0x7ffff5f53d98 /mnt/x86sim/data/var/device-a64-qualification/data/Containers/Bundle/Application/44E010CA-38FA-4C42-88B5-38856FA1ADC2/Parlor.app/Runner+0xd98
arm64host:   #24 0x2bd9b03d4 cache
arm64host:   #25 0x7ffff5fee800 anon+0x7f800
 ```
