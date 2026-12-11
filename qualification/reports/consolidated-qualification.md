# iOS on Linux engineering qualification

Evidence snapshot through the public repository and Actions history enumerated on 2026-12-05 UTC. Xcode 27.2 (27B52) and iOS 27.2 (24B8117) are the matched baseline. All experiments referenced here ran on standard GitHub-hosted runners. Original synthetic source and controlled inputs underpin the conclusions. Production adoption, access, signing credentials, hardware deployment and formal licensing were deferred by the owner.

## 1. Executive verdict and progress

**Use x86Sim for a controlled, non-blocking Linux CI lane. Keep official macOS for the development reference, release pipeline and production sign-off.** Ubuntu built and ran original UIKit, SwiftUI, Kotlin/Native and Compose code. Native app state, pixels, test failure propagation, scoped recovery and distributed input have repeatable evidence. Cold readiness, long-tail latency, native peer discovery, dependent build setup and unknown production coverage are the main constraints. Everyday graphical development and continuous three-framework screen recordings are **NOT TESTED**. [Status and evidence](../STATUS.md) · [Decision gates](compatibility/decision-gates.md)

The ledger is an auditable inventory of 320 rows, including scoped controls, failed historical attempts and follow-up rows from the 41-section original brief. It is not a count of 320 distinct product features. A verified row validates only its own acceptance criterion. Compile-only rows count as verified for compilation and confer no execution, hardware or release qualification. The complete table includes each ledger row, evidence, dependency, remaining work and issue, plus the 41 original section headings and scope notes. [Complete requirement table](consolidated-requirements.md) · [Original ledger](../REQUIREMENTS_TRACEABILITY.csv)

| Measure | Count |
| --- | ---: |
| Total | 320 |
| Fully implemented | 296 |
| Partially implemented | 20 |
| Pending implementation | 4, all deferred |
| Ledger evidence marked verified | 226 |
| Conservative runtime/behavioral qualification subtotal | 179, 55.94% of full ledger |
| Partial qualification | 31 |
| Failed qualification rows | 54 |
| Blocked / unsupported / unverified as formal ledger statuses | 0 / 0 / 0 |
| Deferred | 6 |
| Source reviewed only | 3 |
| Issue state | 10 open, 2 closed (#2, #3) |
| Milestones | 8 open, including deferred Wave 5 |

Zero formal blocked and unsupported rows does not remove practical blockers. Native peer discovery in the tested Linux architecture, for example, has a failed row. The release and production rows have deferred verdicts. The current running list and exact timestamp come from the [Actions census](consolidated-actions.md).

| Wave | Total | Implemented | Verified | Partial qualification | Failed | Implementation | Ledger qualification |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 0 Technical setup | 10 | 9 | 4 | 1 | 0 | 90.00% | 40.00% |
| 1 Linux feasibility | 45 | 41 | 39 | 5 | 1 | 91.11% | 86.67% |
| 2 Kotlin, Compose and framework coverage | 107 | 104 | 80 | 10 | 17 | 97.20% | 74.77% |
| 3 Testing and automation | 69 | 65 | 51 | 5 | 13 | 94.20% | 73.91% |
| 4 Device and multiplayer coverage | 38 | 36 | 24 | 4 | 10 | 94.74% | 63.16% |
| 5 Production qualification, deferred | 3 | 0 | 0 | 0 | 0 | 0.00% | 0.00% |
| 6 Optimization and reliability | 46 | 41 | 28 | 5 | 13 | 89.13% | 60.87% |
| 7 Review and delivery | 2 | 0 | 0 | 1 | 0 | 0.00% | 0.00% |
| **All rows** | **320** | **296** | **226** | **31** | **54** | **92.50%** | **70.63%** |

Percentages divide fully implemented or verified rows by all rows in the wave, with no partial credit. Excluding the six deferred rows yields **94.27%** implementation (296/314) and **71.97%** scoped experimental qualification (226/314). The conservative runtime/behavioral score subtracts 47 build-only, artifact/install-input, metadata, environment, and contract-only verified rows: **179/320 (55.94%)**, or **179/314 (57.01%)** after deferrals. This is a report-specific tally of bounded observable results. It is neither a percentage of native iOS APIs nor a production readiness score. [Excluded rows and method](consolidated-requirements.md#runtime-and-behavioral-subtotal)

No single machine-derived production-readiness percentage is justified. The ledger classifies per-row experiments and contains positive artifacts for capabilities that have separate runtime or production criteria. No production application or physical release configuration is qualified. Exact issue and per-workflow counts are in the appendices. [Issues](https://github.com/ios-linux/ios-linux-qualification/issues?q=is%3Aissue) · [Milestones](https://github.com/ios-linux/ios-linux-qualification/milestones)

## 2. Independent tool assessment

| Tool | Tested pins | Independent conclusion |
| --- | --- | --- |
| xtool | 1.24.0 `70e1568fdfcb20b560774057cd783f02361293b9`, 2.0.0-beta.2 `dd83569d75d0fde601b802f5c3666b99e0cba2a4` | SwiftPM-based cross-build and packaging are useful independently on Ubuntu x86-64 and ARM64. Ubuntu ARM64 execution was a build-only result. Simulator execution in this investigation came from x86Sim. Release replacement is unqualified. |
| x86Sim | v0.10.2 `e34c5084cc80b30a096ff6eee49d753b0868eb34`, v0.11.0 `fad3d771930c05f526d7c92d43740f1eb3d3cb24` | Real iOS execution and an independently useful native build toolchain on x86-64. The qualified release has no Linux ARM64 simulator asset. Current jobs used the prepared Apple components. |
| xcross | v2.1.3 `d618293e1ac349a82a0002ad67f31392f2980817`, release plus downstream source patches | Original Kotlin source through arm64 simulator framework and guest UI on x86-64. Upstream ARM64 package is present, and the tried pinned Compose host implementation rejected the Linux ARM64 host. An arm64 iPhone target is a build output. |
| ui-test-actions | Upstream `bdb80c8cb288f839b4ca06f45271f320b7fff1f4`, AXe v2.1.1 in reference | Downstream adapter works with scoped native Linux workflows. Upstream Linux entry point rejects iOS before it selects the backend. |

Release hashes, research revisions, attestation observations and documented advertised capabilities are recorded separately. [Pinned sources](research/upstream-pins.md) · [Architecture](../ARCHITECTURE.md) · [Maintenance](research/maintainability.md)

**xtool.** Independently compiled source, generated an arm64 simulator Mach-O and packaged original SwiftUI/SwiftPM apps. Ubuntu x86-64 Swift/SwiftUI, mixed Swift/Objective-C/C++, UIKit-level native interaction and selected Apple frameworks passed in fixture-specific runs. UIKit/SwiftUI, TLS, Core Data and Metal execution used x86Sim. Probe linkage includes locally generated native code and supported SDK libraries. Stable 1.24.0 reports SDK 17.0 on some outputs built with 27.2 inputs. Beta linked and ran the original Metal compute and reported 27.2. Beta build samples were 75.42 s and 42.53 s for the two distinct simulator fixtures. On Ubuntu ARM64, stable SDK import took 9.75 s and the build 44.15 s. The old x86-64 stable Swift fixture measured 14.31 s import and 85.69 s build, with differing conditions. [Stable build](../evidence/results/xtool-xcode-27-2-build.json) · [ARM64](../evidence/results/xtool-ubuntu-arm64-simulator-build.json) · [Mixed source](../evidence/results/xtool-ubuntu-mixed-source-runtime.json) · [Beta builds](../evidence/results/xtool-2-beta-sdk-27-2-builds.json) · [Beta Metal](../evidence/results/ubuntu-ios-27-2-xtool-beta-metal-compute.json)

The broad Xcode project/workspace, incremental/resource build comparisons and Swift Build/xcbuild results below belong to x86Sim. xtool beta has limited Xcode-container evidence. Full xtool-specific Debug vs Release vs incremental matrix, general Xcode workspaces, archive parity, full resource parity, independent Kotlin compilation and static/dynamic KMP breadth are **NOT TESTED**. Dynamic hybrid composition through bundled xtool is verified for a macOS-produced framework. Simulator linker/ad-hoc handling does not qualify device identity signing. Apple profiles, production entitlements, deployable IPA/XCArchive delivery, real iPhone, App Store Connect and TestFlight are **NOT TESTED** in this phase. A device-target xcross app does not fill those xtool gaps. xtool is a useful small native build tool and an independent cross-check. Keep Xcode for existing release workflows. [Hybrid build evidence](research/kotlin-compose.md) · [Deferred issue](https://github.com/ios-linux/ios-linux-qualification/issues/10)

**x86Sim.** The development toolchain built original Xcode project and workspace targets, Swift/Objective-C and native Swift/C++ integration, resource fixtures, XCTest, XCUITest, Kotlin and Compose. Default Swift Build passed the workspace after the Bubblewrap namespace workaround. xcbuild was a useful fallback for projects, but missed localized tables and produced a Release executable with no usable DWARF source lines in the tested variant. Assets, Interface Builder and a Share extension have installed/runtime evidence with documented workarounds. Native iPhone 17 Pro and iPad mini, iOS 27.0 and 27.2, headless screenshots, native UI, lifecycle, upgrades, saved templates/clones, scoped device pools and a stdio MCP native tap passed. The prepared official Action passed; direct archive/base configurations had setup or framebuffer failures. AppImage runtime is x86-64. The first default watchdog detected no frame at ~181 s. Later successful boot paths used an adjusted watchdog threshold or a bounded diagnostic configuration and specified the renderer. Graphical desktop and hardware Vulkan remain **NOT TESTED**. [Swift Build workspace](../evidence/results/x86sim-ubuntu-workspace-swift-build-native.json) · [Official Action](../evidence/results/x86sim-official-action-prepared-native-pool-pass.json) · [MCP](../evidence/results/ubuntu-ios-27-2-x86sim-mcp-native.json) · [Home-screen investigation](research/xcode-input.md) · [Capability matrix](compatibility/initial.md)

The built-in development path can replace separate tool invocations for the demonstrated Swift and tested simple KMP lane. Its original Kotlin/Compose workflow uses a Kotlin/Native overlay and bundled xtool tooling. It is not a guarantee for arbitrary Gradle graphs, all Xcode settings or release APIs. Maintainability depends on Apple runtime and SDK layout, x86Sim’s translation and renderer, Swift toolchain availability, version-pinned patches and retained negative tests. [Development workflow](../evidence/results/x86sim-development-kotlin-compose-runtime.json) · [Maintainability](research/maintainability.md)

**xcross.** The original Kotlin sources went beyond KLIBs on Ubuntu. The patched workflow generated KLIBs and cinterop bindings, compiled native objects, linked arm64 Mach-O, emitted a framework, linked the original Swift host and exercised actual Skia/Skiko-backed Compose frames, native UI and guest tests. Verified examples include local C, Objective-C, Swift calls and pinned xxHash. The direct simulator path required stock Kotlin/Native KLIB assistance, runner-local Apple SDK wiring, compiler/native runtime overlay and simulator link-signing changes. Stock Kotlin/Native 2.2.21 generated KLIBs for `iosArm64`, `iosSimulatorArm64`, `iosX64`. The tested xcross compiler path used 2.2.20, with tested Compose 1.9.3 and a separate successful 2.2.21 test link. A compiler-aligned Kotlin plugin retry fixed one older subclass lowering failure. [KMP stages and Gradle evidence](research/kotlin-compose.md) · [Kotlin/Compose guest tests](../evidence/results/ubuntu-kotlin-native-and-compose-source-tests.json)

| Product or target | Verdict |
| --- | --- |
| arm64 simulator original static framework and app | Verified source-to-native interaction on Ubuntu, with patch and authorized SDK. |
| Original arm64 iPhone framework/app | Verified build; simulator conversion separately passed with scene-host fix. Device install, signing and execution **NOT TESTED**. |
| Dynamic framework | Verified macOS-produced dynamic framework with Linux final link and guest execution. A computed Gradle static setting selected dynamic and the Ubuntu source-built pilot hit a loader issue. No blanket dynamic equivalence. |
| Stock iosX64 | KLIB on Linux; Release framework on hosted macOS. Linux final Intel app and execution **NOT TESTED**. |
| XCFramework / broad Debug and Release / Gradle dependency breadth | Narrow component evidence in the matrix. General XCFramework distribution, equivalent full xcross Debug/Release pairs, optimized incremental Kotlin and unchanged production dependency graph **NOT TESTED**. |

xcross is optional for the demonstrated x86Sim-managed Kotlin/Swift workflow, useful for its independently exercised Gradle/cinterop/iPhone-target path and as another build route. Use it selectively after checking the actual app’s Kotlin/Gradle versions and interop. No evidence supports building all existing apps unchanged or downgrading their Kotlin as a default policy. [Per-configuration evidence](compatibility/workflow-configurations.md)

## 3. Build, boot and operational performance

Seconds unless noted. Single values are **n=1** unless counts appear. A missing metric is **NM = NOT MEASURED**. “Preinstalled” is an observed image property. Published private pricing and per-job rounded costs are in section 13. Ratios below are descriptive across the observed jobs. They are not identical hardware speed ratios.

| Operation / matched boundary | Ubuntu x86-64 | Ubuntu ARM64 | macOS ARM64 | Difference / comparability |
| --- | ---: | ---: | ---: | --- |
| Dispatch to reported job start, native UIKit | median 3 (n=5) | NM here | median 4 (n=5) | 1 s; provisioning alone NM |
| Initial environment setup | 2 in matched Compose step; separate Swift/LLVM 22, xcross 36 | NM matched | see raw per-job steps | “Set up job” excludes workload setup |
| SDK preparation / import | xtool stable 14.31; signed receipt 17 in one Compose job | xtool 9.75 | paired image SDK preinstalled | Standalone xtool import vs signed transfer/extraction differ |
| Runtime download | combined below | no guest | runtime preinstalled | No matched standalone download time |
| Runtime extraction | fetch + unpack 244.573; separate component package extract 2.667 | no guest | runtime preinstalled | Component package extraction is distinct |
| Toolchain preparation | x86Sim source XCUITest setup 961 | signed Swift bootstrap exists; matched baseline NM | Xcode preinstalled | One Linux sample |
| Cache restoration | NM matched | NM | NM matched | Current cache inventory below |
| Clean Debug, same SwiftUI project | 53.08 | NM | 35.59 | +17.49 s |
| Clean Release, same project | 4.19 | NM | 13.23 | −9.04 s; separate dSYM trial found missing Linux DWARF |
| No-change build | 0.01 | NM | 3.52 | −3.51 s |
| Incremental Swift edit | 0.87 | NM | 6.12 | −5.25 s |
| Incremental Kotlin | NM | NM | NM matched | Separate clean compiler/link observations exist |
| Resource-only edit | 0.01 | NM | 2.74 | −2.73 s |
| K/N compilation and framework link | local simulator cinterop 9.25, whole framework build 496.28; original test link 141.70 | NM | original static/dynamic Gradle builds 177.13/367.34; iosX64 compile 149.26 + link 406.48 | Different targets/products, do not pool |
| Full Compose app build | xcross 697 and 753 in the paired jobs; separate switch source build 679 | NM | separate Apple stages 277.38 + 10.34 and 333.32 + 13.17 | Apple framework + Swift-host phase excludes extra workflow work. Linux build step boundaries vary. Compare full jobs below. |
| App packaging | Included in scoped build/link; isolated NM | NM | Included; isolated NM | No portable separate packaging sample |
| Production signing | NOT TESTED | NOT TESTED | NOT TESTED in scope | Simulator signing does not generalize |
| Cold boot to Home / bootstatus | median 228.23 (n=5) | no guest | median 113 (n=5) | +115.23 s; endpoints differ |
| Boot to usable app | after Home install, launch and native verification | no guest | after bootstatus install and native verification | See full pipeline; one matched aggregate scalar NM |
| Cold install (early UIKit) | 15.18, 15.88 | no guest | 93 | Few samples; later runner/runtime cases differ |
| App launch to startup marker | 4 | no guest | 35 | One early sample per host |
| Warm launch API / native ready | p50 1.367 / 5.081 (n=5) | no guest | p50 11.789 / 12.036 (n=5) | Linux faster here; native-ready misses 3 s |
| Complete original UIKit, creation to completion | 811 median (5 successes) | NM | 388 median (5 successes, 2 setup failures outside successful median) | +423 s, 2.09× |
| Complete original Compose, reported occupancy | 1,678 median (2 matched successes) | NM | 957.5 median (2 matched successes) | +720.5 s, 1.75× |
| Complete hybrid XCUITest, creation to completion | 909 + 137 s separate Apple producer occupancy | NM | 915 | Near equal consumer windows; staged path adds Apple work and any producer queue |
| Complete Ubuntu-built XCUITest | 2,483 s occupancy | NM | 615 s native repeat occupancy | Different build/retry profile; not an isolated tool comparison |

The “complete” figures include checkout/setup, download/transfer within job, build, tests and cleanup in their respective timing boundaries. They do not silently charge the separate Mac producer to a consumer job. Producer work, prior failed runs and platform stages remain visible in the separate cost and raw datasets. Do not sum overlapping wall-time stages to estimate elapsed time. Full success medians should not be used as a failure-rate denominator. Raw series preserve min/max, individual results, queue times and stage timing where logged. Five-attempt p95 is volatile and 15-sample nearest-rank p95 is the maximum. [Matched runtime and benchmarks](performance/ios-27-2-runtime.md) · [Raw pipeline and statistics](consolidated-benchmark-appendix.md) · [Build chart](performance/xcode-27-2-build-timings.html) · [UIKit chart](performance/native-uikit-pipeline.html) · [Compose chart](performance/repeat-native-compose-pipeline.html) · [XCUITest chart](performance/native-xcuitest-pipeline.html)

## 4–5. Everyday simulator usability, animation and graphics

Headless simulator usability is demonstrated by sustained native CI interaction. Human graphical productivity is **NOT TESTED**. The study did not measure smoothness, stutter, response under continuous exploratory usage, per-touch loss, keyboard feel, development debugger ergonomics or interactive desktop playback. Isolated fast API results do not establish continuous interaction or production navigation. There is measurable variability and a 228.23 s cold Home median on the standard Ubuntu fixture. The native backend is good enough for small agent-driven tests targeting known identifiers. It has incomplete coverage and tail latency that matter for complex sequences.

| Workload | Observed capability | Remaining measurement |
| --- | --- | --- |
| Long Compose lazy list, dialog, animation | Swipe changed visible rows from 1–9 to 13–21 on the frame. The first AX tree was stale. Dialog opened and dismissed. Animation completion required an intermediate callback and the native completion label. Combined action and settling 8.4 s; pixel match for that animation probe was weak (18/400 per state). | Animation-only duration, consistent pixels, LazyRow, uninterrupted scroll and per-frame smoothness **NM / NOT TESTED**. |
| Native Compose test tree | Original source tests passed counter, scroll, dialog and animation, with negative controls. | Per-frame data and broad navigation, AnimatedContent, AnimatedVisibility and spring parity **NOT TESTED** as named cases. |
| Material 3 sheet | Same source, independent native show/apply/reopen/dismiss plus five frames per host. Open 8.382 vs 5.187 s, apply 2.694 vs 4.974 s, reopen 6.362 vs 5.184 s, dismiss 2.302 vs 2.773 s. | These are time-to-verified-state intervals, not animation durations. |
| UIKit inside Compose | Native drag changed the switch in both directions and generated two Compose callbacks and three expected frames. Ordinary tap and standalone semantic click failed. Refreshed authenticated toggle retry returned 422. | General UIKit view embedding/input behavior **NOT TESTED**. |
| Themes, type and orientation | Original light/dark, font scale 1.0→1.6, safe insets and landscape verified with runner Mesa after a bundled renderer fault. | Sustained rotation, all form factors and visual parity **NOT TESTED**. |
| Canvas, images and text | Tested Compose resource vector and custom glyph samples. Native Core Graphics/Core Text matched five glyphs, exact sampled colors and 447 ink pixels. Draw/check 35.319 vs 87.751 ms. | Broad Compose Canvas, complex layouts, SwiftUI animation and GPU-heavy drawing **NOT TESTED**. |
| Metal and video | Four shader words matched. Complete Metal probe 6.123 vs 1.968 s (3.11×). Synthetic H.264 matched red/green sample pixels. Visible observation 32 vs 10 s with different view scope. | Systematic codec, AVPlayer lifecycle and playback FPS **NOT TESTED**. |

[Compose scroll and animation](../evidence/results/xcross-ubuntu-scroll-dialog-animation.json) · [Material 3 Ubuntu](../evidence/results/ubuntu-27-2-compose-material-sheet-revised.json) · [Material 3 Apple](../evidence/results/macos-27-2-compose-material-sheet-revised.json) · [Embedded switch drag](../evidence/results/ubuntu-27-2-compose-uikit-switch-drag.json) · [422 retry](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47479397683/artifacts/15916557182) · [H.264](../evidence/results/matched-h264-decoding-and-rendering.json) · [Graphics timing graph](performance/ios-27-2-native-graphics.html)

**Renderers.** Metal2Vulkan with CPU Vulkan rendering on standard Ubuntu did real Metal work and ran selected Compose. Both system and bundled Mesa recorded renderer faults in some jobs. Bundled Mesa 26.2.5 with one llvmpipe thread passed a six-minute sample and faulted in separate long/parallel runs. Default/multi-threaded Mesa passed original workloads and still had long-soak failures. One thread is not a demonstrated general cure. Disabling Metal in each guest launcher removed the helper and passed 30 minutes of UIKit on one and three co-resident guests. This does not qualify Metal-disabled Compose/Skiko, GPU-dependent animation, video, Metal compute or other GPU APIs. Hardware GPU, local consumer GPU and a controlled renderer cross-product are **NOT TESTED**. CPU utilization and per-renderer GPU utilization series for matched continuous UI are **NM**. [Renderer controls and failures](performance/simulator-fanout.md) · [UIKit soak](../evidence/results/x86sim-software-compositing-thirty-minute-soak.json) · [Three-guest soak](../evidence/results/ubuntu-27-2-three-guest-native-soak.json)

**Media deliverables.** The verified [six-sample UIKit screen recording](../evidence/screenshots/ui-test-actions-ios-counter-recording.gif) contains two distinct encoded frames. [Recording metadata](../evidence/results/ui-test-actions-ubuntu-native-recording.json) · [Native iPhone screenshot](../evidence/screenshots/ubuntu-twelve-runner-slot-twelve-native-tap.png) · [Compose scrolling frame](../evidence/screenshots/xcross-ubuntu-compose-scroll.png) · [Compose sheet frames and source](../evidence/results/ubuntu-27-2-compose-material-sheet-revised.json). Continuous SwiftUI, UIKit and Compose usage recordings **NOT TESTED** as requested. No FPS, frame-time, dropped-frame or jank plots can be computed from these captures. p50/p95/p99 frame times, animation multiplier, input-to-first-pixel, per-frame CPU/GPU and continuous recomposition are **NM**. The available resource and action timing charts use actual data, with the measured population identified.

## 6. ui-test-actions integration and latency

The downstream patch explicitly selects native x86Sim on Linux, keeps upstream AXe/CoreSimulator for macOS, uses an app allowlist and per-device isolation, and attaches to an already prepared guest. Scoped local HTTP/session authentication, private HTTPS over WireGuard, snapshots, native labels, lifecycle, taps, screenshots, explicit waits, native gestures and supported text routes passed end to end. CLI, authenticated HTTP and stdio MCP are distinct. OCR is omitted from the native driver tree. [Pinned patch and reproduction](../integrations/ui-test-actions/README.md) · [Linux contract with upstream rejection](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47478616557) · [MCP native tap](../evidence/results/ubuntu-ios-27-2-x86sim-mcp-native.json)

| Operation | Linux local | Linux remote | macOS native/AXe |
| --- | --- | --- | --- |
| Device discovery / session creation | Worked in scoped local jobs; matched latency NM | Verified startup in one private success; separate startup failure | Worked in reference jobs; matched latency NM |
| Warm fresh native snapshot | p50 238.2 ms, p95 4865.2 ms (75) | Distribution NM | p50 88.3 ms, p95 175.5 ms (75) |
| Loaded tree lookup | 0.562 μs p50 (100, six nodes) | NM | 1.042 μs p50 (100, eight nodes) |
| Tap API dispatch, settle off | selector 235.401 ms; point 170.274 ms (5 each) | one overall action reply 5.4791 s, internal dispatch NM | selector 494.168 ms; point 425.086 ms (5 each) |
| Tap to first visible response | NM | NM | NM |
| Tap to checked native state | selector 305.474 ms; point 235.423 ms (5 each) | one 9.5511 s | selector 661.798 ms; point 608.424 ms (5 each) |
| Double tap, long press, swipe, scroll, drag, multi-touch | Scoped actions observed; e.g. original native swipe command requested 350 ms and long press 800 ms. These are gesture parameters. Latency distributions NM. | NM | Per-operation matched distributions NM |
| Text entry / keyboard | Bounded native text, targeted Compose Unicode and Return evidence. General keyboard parity and focus transitions remain partial. | NM | Separate one-shot, clipboard and AXe trials had failed paths; scoped passing keyboard evidence |
| Capture at server | p50 108.5 ms, p95 153.5 ms (15) | NM | p50 1475.6 ms, p95 2252.1 ms (15) |
| PNG retrieval after capture | p50 0.498 ms, p95 0.705 ms (15) | Screenshot verified; transfer split NM | p50 1.601 ms, p95 9.570 ms (15) |
| Snapshot diff / automatic settle | Scoped contract and positive native results, missing full-recovery parity. Per-operation distributions NM. | NM | Matched distributions NM |
| Launch | p50 1.367 s response, 5.081 s to native ready (5) | NM | p50 11.789/12.036 s (5) |
| Termination | Lifecycle verified. Isolated p50/p95 NM. | NM | Matched p50/p95 NM |
| Complete UI scenario | UIKit and Compose pipelines in §3. One MCP tap took 231.51 ms and returned native state. | One secure transport and exact counter, latency above | UIKit, Compose and XCUITest pipelines in §3 |

Success rates are scoped to those datasets. Each of the 75 snapshot samples per host in the repeated table came from five **completed** sessions. The 15-capture and five-tap series check each result. They do not estimate success probability for arbitrary tests or a thousand-action suite. [Detailed native data and gesture scopes](performance/ios-27-2-runtime.md) · [SDK/driver failure boundaries](research/ui-test-actions.md)

**9.551-second remote action.** The original private client recorded 5.4791 s from starting the tap to receiving its response and 9.5511 s to verified counter state. The arithmetic leaves **4.0720 s after the tap response**. The two phases are the only published timing boundaries for this sample. Client preparation, network one-way/RTT, request service, lookup, dispatch, guest injection, application reaction, first changed frame, snapshot refresh, individual poll waits, settle, final assertion and response transmission were **NOT MEASURED individually** on that request. No exact responsible stage can be assigned. Later local selector medians were 0.235/0.305 s on Ubuntu and 0.494/0.662 s on macOS for response/state, with different runner times and without the remote path. A documented local slow snapshot put 8.036 of 8.119 s inside x86Sim. That rules in native latency as a possible large contributor on some runs and does not attribute this remote sample. Capture a first-frame timestamp and trace one shared event ID across both hosts, recording request/response, raw guest injection, app event, native snapshot and settle with per-host monotonic durations. Repeat equivalent local, remote and macOS workloads with the same verified outcome. Throughput for hundreds or thousands of actions stays **NOT TESTED**. [Original client and origin records](../evidence/results/ui-test-actions-x86sim-private-native-session.json) · [Local stage timing](performance/ios-27-2-runtime.md#snapshot-request-stages)

| Original target | Outcome and follow-up |
| --- | --- |
| Native p50 <100 ms | Miss in 75-sample Ubuntu set. Smaller 15-sample instrumented and two-session workloads beat it. Preserve fresh-driver timing and hold renderer/host conditions fixed. |
| Native p95 <250 ms | Miss. 4.865 s observed; some slow observations primarily inside the backend/guest. Track CPU/load and renderer faults, test safe fresh-tree reuse and correct timeouts. No current tail guarantee. |
| Loaded lookup <20 ms | Met for the audited tiny tree. Large trees and end-to-end selector lookup separate. |
| Tap dispatch p50 <100 ms | API responses miss. Internal dispatch NM. Validate trace, reduce redundant snapshots while keeping exact state tests. |
| Capture p50 <300 ms | Met, 108.5 ms server capture and 269.9 ms earlier request median. |
| Warm launch p50 <3 s | Met for response; 5.081 s to native readiness misses. Retain readiness endpoint. |
| Cold ready p50 <60 s | Miss at 228.23 s even at Home. Warm images and translation cache may help; cold guarantee unsupported by current data. |
| Six concurrent sessions | Met for brief authenticated UIKit on six co-resident devices and separately distributed. |
| Twelve multiplayer devices | Twelve distributed UI actions verified. In-app networking at 12 and ambient discovery remain unqualified. |
| Complete operational benefit | Public standard compute is free on both. Ubuntu took longer for matched UIKit/Compose. Distribution improves parallel topology, not single-workflow turnaround. |

**Official integration outstanding.** Submit the scoped opt-in adapter and tests to upstream after maintainer agreement. Cover fresh/stale identity, focus and secure rejection, timeout and cancellation, loopback and private transport, race-safe toggle and diffs, unsupported capabilities, reboots/device leases and supported x86Sim version. Pin and document SDK/runtime provisioning. Keep macOS behavior unchanged by default. Require a hosted OS matrix plus real native smoke and a repeated negative-control workload. The integration remains downstream. [Downstream contract](../integrations/ui-test-actions/README.md) · [Current tracking](https://github.com/ios-linux/ios-linux-qualification/issues/8)

## 7. Native accessibility quality

Matched UIKit comparison measured total native nodes of 4 vs 9 in one resumed-state pair. In the identified fixture subset, 3/3 matched on both hosts. iPhone before/after: 6 total nodes, 2/2 expected IDs at each observation. iPad before/after: 8 total, 2/2. Every scoped row had precision and recall **1.0** for the named IDs, expected roles, labels, visibility, enabled state and bounds. Unidentified wrappers, full hierarchy, system UI and OCR were excluded. Earlier six-vs-eight-node trees also differed in shape. Opt-in native details preserved a disabled control, native ancestry and supported traits and correctly omitted the fixture’s hidden child. Real SwiftUI and Compose semantics, sheets, dynamic state and accessibility IDs worked on scoped workloads. On the other hand, stale list results, system Settings snapshots timing out, nonactionable switches/buttons and incomplete metadata remain evidence against blanket parity. [Native metrics and source trees](../evidence/results/ios-27-2-native-uikit-accessibility-comparison.json) · [Traits and ancestry](../evidence/results/ubuntu-ios-27-2-native-accessibility-traits-and-ancestry.json)

With a configured identifier, secure field metadata and value redaction were verified. Without that override, an original focused field was recognized as native `securefield`, its value masked at the native layer and removed from the authenticated result, and its secure insertion rejected. A prior unfocused tree lacked the secure role, and native secure-to-plain transitions failed in the selected fixture. Automatic detection for every secure input at every focus state and across arbitrary apps is **NOT TESTED**. The observed limitation matters when an agent navigates complex forms and system modal UI. Use app-owned stable IDs, verified foreground, explicit waits and human review for sensitive/complex workflows. [Scoped secure success](../evidence/results/ubuntu-swiftui-secure-focus-with-visible-plain-sibling.json) · [Transition timeout](../evidence/results/ubuntu-swiftui-secure-focus-button-tap-timeout.json)

## 8–9. Capacity and reliability

Numbers are representative **observed** paths on standard public hardware. Same host and distributed results use different workloads/caps. Detailed per-case boot/installation/launch/action/screenshot timing, memory, zram, and intervals are available wherever sampled in the linked dataset. CPU percent, GPU series, per-guest shared-memory apportionment, disk use by app, independent per-guest crash rate and density-series accessibility p95 remain **NM** when no named series exists.

| Devices | One Ubuntu runner | Distributed Ubuntu | Evidence boundary |
| --- | --- | --- | --- |
| 1 | UIKit, SwiftUI, Compose native checks; UIKit 30-min soak 60/60 on software compositing | Equivalent physical topology | Build/test success is fixture-scoped; dynamic renderer path faulted in separate soaks |
| 2 | Two isolated app data containers and native sessions. One two-device run occupied 17m29s, peer Home 252.29 s, 1-minute load 17.93 on four vCPUs. Matched sessions 30 total samples. | Two-runner native Compose hybrid and separate TCP pair passed | Native discovery failed on co-resident peers |
| 3 | 3/3 short and 3/3 at 30 minutes, 180 authenticated observations; short run cap peak 12.42 GiB and 2.49 GiB charged swap | Three readiness, 3/3 actions across separate hosts; two actions overlapped in original trial | Three software-composited UIKit is the strongest observed sustained density |
| 4 | 4/4 short checks, cap reached 13 GiB, occupancy 32m31s, 33 rounded min | Earlier renderer trials 2/4, 3/4 and 1/4; corrected 4/4, 84 rounded min | No complex four-guest sustained benchmark |
| 5 | 5 booted and fifth fresh install timed out at 120 s. Preinstalled retry 5/5, 35m11s, 36 rounded min, near 12 GiB peak | Exact five separate-runner design **NOT TESTED** | Preinstall/template and zram mattered |
| 6 | 6/6 preinstalled UIKit. 12.43/13 GiB peak; 29m33s, 30 rounded min. 946.347 ms shared tap interval, zram cleaned. | 6/6 on six runners, 128 rounded min; 3+3 TCP room on two runners, 55 rounded min | Six complex/continuous Compose **NOT TESTED**; two room slices hit 96.2% and 97.8% |
| 8 | **NOT TESTED** at this bounded same-runner configuration | Seven receipts in first attempt, eighth handoff HTTP 503. Retry 8/8, 237–349 ms tap-to-state, 200 rounded min | Readiness spread 631 s; short coordinated UIKit |
| 12 | **NOT TESTED** | First 12 ready, 9/12 interactions, 249 rounded min. Retry 12/12 in 22m25s, 276 rounded min, 207.102 ms common tap overlap | This validates distributed UI concurrency, no 12-client room or sustained production workload |

[Capacity, per-host run links and retries](performance/simulator-fanout.md) · [Six co-resident measurements](../evidence/results/ubuntu-x86sim-six-guest-preinstalled-native-interaction.json) · [Twelve raw devices](../evidence/results/x86sim-twelve-hosted-native-interactions.json)

**Reliability.** UIKit 30-minute outcomes vary greatly with renderer. The two documented default/bundled Mesa 30-minute failures preceded the verified software-composited single and triple trials. The Apple sequence includes AXe startup/admission errors and intermediate observation timeouts before a stabilized 60/60 run. Count all attempts using the [failed and successful workflow census](consolidated-actions.md) and the cohort list in the [benchmark appendix](consolidated-benchmark-appendix.md); neither count is a production uptime estimate. During recovery experiments a native app crash recovered with its data in 5.909 s from relaunch, automation process interruption recovered a replacement session in 1.477 s, and simulator restart recovered the original container and native action in ~135 s with manual supported stop and start. Download interruption recovered from byte offset 418,349,056. Native app installation retry, upgrades, clones and guest state persistence have scoped evidence. Unexpected SIGKILL, renderer faults, admission load, install timeouts, HTTP 503/504 and rate-limited dependencies also occurred. A longer soak beyond 30 minutes, six-device sustained load, Compose/SwiftUI continuous scrolling, steady-state growth under identical workloads and cross-day production suite retry probability are **NOT TESTED**. A large required CI suite is premature. [Recovery results](../evidence/results/ubuntu-ios-27-2-guest-process-recovery.json) · [30-minute comparison](performance/ios-27-2-runtime.md)

## 10. Networking and multiplayer

| Capability | Qualification |
| --- | --- |
| Same-host TCP / restart | Verified explicit loopback endpoint, frames and reconnection after original client restart. |
| UDP | Matched native request/reply fixture passed; broadcast/discovery parity separate. |
| HTTP, HTTPS and TLS | Focused URLSession and exact response passed, including expected trust rejection and TLS 1.3 proof. This does not establish all DNS, ATS or certificate-store behavior. |
| WebSockets | Matched native TLS WebSocket fixture passed exact exchange. |
| DNS, Bonjour/mDNS, local discovery | Local guest registration and lookup pass. Separate guests could not see each other in the tested topology. Broad external DNS behavior and multicast parity **NOT TESTED**. |
| Multipeer Connectivity | Linux both peers reached 90 s discovery timeout. Native Apple two-guest reference found the peer after 1.160 s and verified four frames. |
| Cross-runner iOS TCP | Two Ubuntu guests passed over private WireGuard. Six-device 3+3 room returned 15 exact replies; median connect/exchange 39.798 ms, max 41.082 ms (15 exchanges). |
| Android ↔ iOS and Linux ↔ Apple | Explicit Android ADB/reverse TCP and Linux-to-macOS iOS routed TCP passed. |
| Synchronization, restart, interruption | Exact synthetic host/client exchanges and reconnect/restart evidence cover narrow scenarios. Ambient P2P, direct Bonjour room join, network-loss chaos and 12 actual clients are **NOT TESTED** or failed where exercised. |

Pinned x86Sim networking scopes Bonjour registrations to each guest and does not provide general cross-guest LAN multicast. This explains the observed Bonjour boundary and is consistent with Multipeer failure. Individual Multipeer discovery/transport internals were not isolated. Candidate work involves guest-scoped mDNS forwarding or a maintained upstream native network backend, then verifying browse, advertise, connect and reconnect without changing production app discovery. An explicitly configured TCP endpoint is suitable for testing protocol/state logic with test hooks. It cannot substitute for a test of existing native room discovery. [Linux failure](../evidence/results/ubuntu-ios-27-2-multipeer-discovery-timeout.json) · [Apple reference](../evidence/results/macos-27-2-multipeer-staged-discovery.json) · [Host networking design](https://github.com/x86sim/x86sim/blob/v0.11.0/docs/ARCHITECTURE.md#network-mdnsresponder-and-netconfig) · [Six-device TCP room](../evidence/results/ubuntu-ios-27-2-six-device-overlay-room.json) · [Compatibility matrix](compatibility/initial.md)

## 11. Actual project readiness

**Every production row is NOT TESTED.** No actual source commit, unchanged-build result, modifications, dependency completeness, runtime, rendering, animation, automation, business flows, suite compatibility or production performance was measured for these repositories. Component-coverage percentages would be invented. The evidence below is from synthetic analogues only. All six remain **Not yet tested** for production. [Deferred project issue](https://github.com/ios-linux/ios-linux-qualification/issues/10)

| Project | Relevant proven synthetic capabilities | Representative production tests required |
| --- | --- | --- |
| NativeCmpKit Showcase | Compose source, resources, sheet/dialog, UIKit embed by drag, native semantics, theme/orientation, focused WebKit | Complete component census and build with real controls, navigation, pickers, maps, WebView, animations, accessibility and platform glue. |
| Parlor | Explicit-endpoint TCP room for six lightweight apps across two hosts, retry/restart, twelve short UI interactions | Real six games, native discovery/join, synchronization, reconnection, prolonged gameplay, six-device same-host load and larger valid production game configurations. |
| POS | Original storage fixtures exercised file/defaults/SQLite, Core Data and restart, routed TCP | Master/Client build and sales, returns, inventory, real DB, persistence, restarts, ambient discovery, synchronization and transaction throughput. |
| KiraBot | Original Swift/Compose render and app-native text, network/TLS/WebSocket, injected audio recording and scoped storage | Full UI, streamed chats, voice and live voice, native audio session/interruptions, storage/security and performance. |
| PassVault | Original Keychain with explicit access group, CryptoKit and storage, focused secure AX protection, recovery | Real vault encryption/database model, Keychain/protection classes, credentials, biometric flows, import/export, upgrades and production data preservation using approved fixtures. |
| Veyra | Original H.264 decode/frame samples and scoped audio/network | Authorized real app playback, codecs, buffering, background media session, audio route and interruption, runtime lifecycle and matched UI smoothness. |

## 12. Operational architecture and Mac preparation

In the passing Linux workflows a hosted Mac selected Xcode 27.2 and prepared SDK/system-resource inputs, optionally XCTest support/templates. Inputs were encrypted, privately published with digest verification, received on ephemeral Ubuntu, and removed after verified receipt. Ubuntu fetched the iOS runtime from Apple’s catalogue and built app code on Linux for true source paths. The shared SDK path and vendor runtime were separate. Staging has demonstrated examples of 13 s for component-only and 38 s for combined input in an earlier sample, and a later one-test-bundle producer took 137 s. A matched Compose signed receipt took 17 s including verification, with sample consumer SDK/runtime boundaries in §3. Authorized reuse across more than one recipient in a scoped workflow was verified. Long-lived authorized storage and Apple-free setup equivalence have **NOT BEEN QUALIFIED**. If the exact inputs can be authorized and reproduced, a single preparation can feed several consumers, with the receipt and expiry scoped to those jobs. [Acquisition and source inputs](research/xcode-input.md) · [Workflow configurations](compatibility/workflow-configurations.md)

| Architecture | Build source / preparation | Recommendation |
| --- | --- | --- |
| x86Sim development + guest | Original selected Swift and Kotlin/Compose on Linux, Mac-prepared platform support | **Controlled CI adoption** for the verified native Swift and small Kotlin lanes. Less standalone piping, more reliance on integrated driver/shims. |
| xtool + x86Sim | Original Swift/SwiftPM on Linux, Mac-prepared SDK/support | **Controlled CI adoption** for independent native build and selected end-to-end smoke. Stable metadata and beta changes require checks. |
| xcross + x86Sim | Original KMP/Compose and Swift host on Ubuntu with patched backend and Mac-prepared platform support | **Usable with limitations** for exact validated source graph. Retain Apple fallback. |
| xcross + xtool + x86Sim | KMP build plus separate final Swift/link/package where needed, same prepared SDK | **Experimental only** as a general combined architecture. Several components verified; standalone tool ownership boundaries and all combinations vary. |
| macOS full app build → Ubuntu tests | Mac application-specific artifact, Ubuntu consumption | **Controlled CI adoption** for narrow additive fan-out. Synthetic two-consumer Compose scope. |
| macOS KMP framework → Ubuntu final link | Mac application-specific Kotlin framework, Linux original Swift/link/guest | **Usable with limitations**. Explicit link route for static to avoid duplicate Skia, and dynamic packaging/rpath verification. |
| Official macOS pipeline | Native official build and guest | Fastest matched end-to-end UIKit/Compose, simplest supported release path. Keep authoritative for production. Production workload latency remains **NOT MEASURED**. |

Apple platform input includes SimulatorHID, CoreSimulatorBridge, the selected platform SDK and optional XCTest support. In the catalog, runtime and build path have separate readiness. The same Ubuntu runner can handle the scoped simulator source-to-native-test workflow after preparation. xtool/xcross output formats and simulators do not establish physical device signing or store distribution. The actual release tooling and credentials remain an Apple reference dependency until separately demonstrated with authorized workflows.

## 13. Cost and operational efficiency

[Exact public workflow run history and accumulated occupancy](consolidated-actions.md) distinguishes run objects, attempt numbers, job windows, allocation delay and active storage. Public standard compute is free, on macOS as well as Ubuntu. Private standard rates are $0.006/min Linux x86-64, $0.005 Linux ARM64 and $0.062 standard macOS, rounded up per job before allowances. Typical public Ubuntu in this study exposed four vCPUs and ~16 GB RAM; standard private Ubuntu is listed at two vCPUs and 8 GB. The six-guest 13 GiB experiment cannot be priced as if that private runner would execute it. One historical distinct private staging repository snapshot had 38 macOS minutes, $2.356 gross and $0 net; a full private organization ledger is **NOT MEASURED**. Aggregate downloaded bytes and platform artifact GB-hours **NOT MEASURED**. Current live artifact bytes are available from the public API. [Pricing](https://docs.github.com/en/billing/reference/actions-runner-pricing) · [Runner specs](https://docs.github.com/en/actions/reference/runners/github-hosted-runners) · [Cost evidence](cost/initial.md)

Illustrative private compute, before included quota and storage, at observed public-run minute counts only. One matched-style UIKit pipeline at 14 Ubuntu rounded minutes and one Apple stage minute would be $0.146, vs seven macOS minutes at $0.434. One 28-min Ubuntu Compose plus one Mac minute would be $0.230 vs a 17-min Mac sample at $1.054. Hardware mismatch, queue, failed attempts, and staging cadence invalidate a production bill forecast from these values. The tested observed public wall times favor macOS in the matched build-and-test workflows. Linux’s capacity advantage is the tested ability to distribute and isolate many guests and the lower private Linux list price where the workload fits. No observed robust private availability advantage or representative production unit economics.

## 14. Remaining issues and engineering plan

| Severity / class | Actual failure or missing evidence | Next experiment / likely effort |
| --- | --- | --- |
| High, architecture (#9) | Native Bonjour stays guest-local; Linux Multipeer hit dual 90-s timeout | Validate a supported cross-guest discovery design against same native API and Xcode reference. Several days to weeks, depends on upstream networking support. TCP test endpoints only a partial workaround. |
| High, renderer/runtime (#5, #11) | Mesa faults with guest app SIGKILL, prolonged cold readiness, dark frames/default watchdog | Reproduce with pinned controlled app/action/session traces and bounded retries. Verify three renderer paths with frame sampling and fault logs. Several days per matched batch, upstream root-cause effort uncertain. |
| High, unknown real workload (#10) | Production code and release/device authorization deferred | Separate private plan per project plus representative suite and baseline. Multiple days per project at minimum and access dependent. |
| High, CI tails and capacity (#8, #11) | Native p95 4.865 s; remote 9.551 s aggregate; six co-resident cap nearly saturated; 12 first trial 9/12 | Correlate stages and runner occupancy, controlled same-host/remote repeat, synthetic Compose pressure and failure semantics. Days, subject to run capacity. |
| Medium, integration (#8, #7) | UIKit switch action route had null after/node on first driver-drag result. Refreshed retry returned 422. Secure-to-plain leaves focus unchanged. | Retain result and debug fresh app/native identity at each step; scope auth/credential behavior separately; preserve passing physical drag and secure denial. A few targeted iterations. |
| Medium, toolchain (#4, #5) | Swift Build catalog `CreateBuildOperation`; xcbuild omitted both tables. Release dSYM warning `no debug symbols`; source location `??:0:0`. Apple crash report was found; source frame did not resolve, Ubuntu comparison skipped. | Enabling Bubblewrap plus explicit pinned catalog compiler is implemented for next localization trial. Test debug-map support with Swift Build and preserve per-frame app-only diagnostics. Hours to days, potentially upstream. |
| Medium, compiler/dependency (#6, #7) | Kotlin simulator target/interop distribution and Maven 429; aligned versions, overlay and Google Maven Central mirror solved some fixtures. Dynamic layout/rpath unresolved in relevant pilot. | Test exact Gradle matrix and nested dependencies, record provenance, isolate loader and transient transfer failures. Days; broader scope project dependent. |
| Medium, official workflow (#5, #8) | Stock Action remote archive/bootstrap failure; stock ui-test-actions rejects Ubuntu before driver selection | Prepared Action and downstream patch pass scoped tests. Requires upstream coordination, CI contract and version review. Days of engineering, maintainer timing uncertain. |

Every failed/partial ledger entry, error class, last evidence, issue and next acceptance criterion is preserved in the [full requirement and failure table](consolidated-requirements.md). The [upstream triage](research/upstream-triage.md) has reproduction notes and classifications. No requirement was promoted by replacing a failed test with a weaker one.

## 15. Direct decisions

| # | Question | Practical answer |
| --- | --- | --- |
| 1–2 | Everyday Linux simulator and smooth interaction? | **Experimental only.** Real guest and headless state checks pass. Interactive desktop use and smoothness are **NOT TESTED**. |
| 3 | Visual correctness and responsiveness? | **Usable with limitations.** Verified scoped UIKit, SwiftUI and Compose native states and frames. Stale trees and latency tails prevent general visual/input parity. |
| 4 | Animation suitable for UI testing? | **Usable with limitations** for verified final/intermediate assertions. Smoothness, animation equivalence and full graphics CI are **NOT TESTED**. |
| 5 | Large automated suites? | **Experimental only.** Native cases, negative controls, parallel tests and bounded recovery work. Production fleet reliability and thousand-action throughput **NOT TESTED**. |
| 6 | All native APIs? | **Not currently suitable** as a universal compatibility promise. See native discovery, renderer, focus and named framework gaps. |
| 7 | KMP from original source? | **Controlled CI adoption** for the exact qualified synthetic pin/patch. Unchanged actual projects **NOT TESTED**. |
| 8 | All existing production apps intact? | **Not yet tested.** No authorized production data or repository was used. |
| 9 | Six or twelve reliably? | **Usable with limitations** for brief verified UIKit. Six same-host nearly saturated, twelve relied on distributed hosts and one retry. Sustained complex 6/12 **NOT TESTED**. |
| 10 | Replace macOS CI today? | **Not currently suitable** as a full replacement. Matched Apple pipelines were faster for UIKit and Compose and release readiness is deferred. |
| 11 | Replace any lane? | **Controlled CI adoption** for exact fixture-like source build, non-blocking smoke, native assertions and supplemental fan-out. Keep equivalent Apple required checks. |
| 12 | Remain on Apple? | Release signing/distribution, hardware, native peer discovery, broad graphics and production validation. |
| 13 | Is xtool useful alone? | Yes for original cross-build and packaging probes. Simulator execution requires a separate runtime. |
| 14 | Is xcross necessary? | Optional for the proven integrated x86Sim path. Useful for independent KMP pipeline, device-target and cinterop coverage. |
| 15 | Is x86Sim development tooling enough? | Enough for bounded verified Swift and KMP fixtures with prepared Apple inputs. Broader compatibility remains open. |
| 16 | Performance/cost advantage? | Selected warm/capture operations and distributed topology have advantages. Public compute pricing is equal; matched end-to-end UIKit and Compose favored Apple. Private dollar potential is constrained by available hardware and retry/staging cost. |
| 17 | Best combination? | Native Swift: x86Sim development + guest with xtool as an independent check. KMP: version-pinned xcross or verified integrated x86Sim, Mac release/reference. Dense UI: distributed standard Ubuntu with verified guest isolation and UIKit software compositing only where appropriate. |
| 18 | Biggest risks? | Renderer and native latency tails, no native cross-guest discovery, cold/transfer cost, patch/toolchain maintenance and unknown production dependencies. |
| 19 | Before production adoption? | Authorized actual-source tests, existing suites and matched baselines, long/dense graphical measurements, distribution/physical validation, sustained CI budgets and upstream support. |
| 20 | Further practical value? | Yes for measured agent UI traces, native discovery investigation, repeatable KMP source builds and genuine app-shaped workload trials. Return on more lightweight counter-only repetitions is limited. |

## 16. Reproduction and deliverables

- [Complete requirement and issue table](consolidated-requirements.md) · [Actions census](consolidated-actions.md) · [Benchmark appendix and raw measurements](consolidated-benchmark-appendix.md) · [Complete evidence index](../EVIDENCE_INDEX.json)
- [Compatibility matrix](compatibility/matrix.csv) · [Automation reproduction](../integrations/ui-test-actions/README.md) · [Public reproduction entry point](../README.md) · [Screenshots and scoped recording](../evidence/screenshots)
- [Runtime charts](performance/ios-27-2-runtime.md) · [Concurrent sessions](performance/concurrent-native-sessions.html) · [Native graphics timing](performance/ios-27-2-native-graphics.html) · [Engineering review](engineering-review/initial.md)

No graph or recording is supplied for an unmeasured workload. Proceed on standard GitHub Actions with the unresolved Ubuntu locale and symbol paths first, then the instrumented latency replay and continuous graphics/interactive evidence. Keep public artifacts synthetic and preserve the native Apple comparison. Production access and expenditure stay outside this phase.
