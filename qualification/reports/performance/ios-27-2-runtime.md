# iOS 27.2 simulator runtime measurements

The runs use the same original Objective-C UIKit fixture, iOS runtime build `24B8117`, and iPhone 17 Pro. The Ubuntu host used Mesa llvmpipe with x86Sim v0.10.2 and the startup watchdog disabled. The macOS ARM64 host used Xcode 27.2 and CoreSimulator. These are individual job observations. A matched build-only benchmark is available separately. [Ubuntu first pass](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47270115842) · [Ubuntu repeat](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47271433611) · [macOS reference](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47272544874) · [Matched build benchmark](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47266010284)

| Stage | Ubuntu x86-64 | macOS ARM64 | Timing endpoint |
| --- | ---: | ---: | --- |
| Runtime fetch and unpack | 243.76 s in first pass | Runtime preinstalled | Ubuntu fetches the runtime from Apple in each fresh job. |
| Device startup | 210.19 s and 226.22 s with watchdog disabled. 194.17 s with extended threshold. | 170 s | Ubuntu waits for the home framebuffer. macOS uses `simctl bootstatus -b`. |
| Cold installation | 15.88 s and 15.18 s | 93 s | Wall time of the respective install command. |
| App launch to startup file | 4 s | 35 s | Each host checks for the same file and marker content after launching. One observation per host. |
| Native accessibility tap | 1.22 s and 1.05 s | Pending with equivalent assertion | Ubuntu measures the accessibility tap command, which also reported the updated counter. |

At the default watchdog setting, one Mesa boot stopped at the 181-second watchdog decision and the caller waited 600.19 seconds before failing. A separate Ubuntu run passed the native `ui-test-actions` check and then spent 120.35 seconds on second-device admission before failing. The extended-threshold run also measured 0.72 seconds through the launch command and 4 seconds through the startup file. Include failures when comparing end-to-end CI throughput, and collect repeated matched measurements before summarizing performance differences. [Default watchdog trace](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47270538575/artifacts/15812105847) · [Native client and admission trace](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47271433611/artifacts/15812471528) · [Extended threshold trace](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47273026017/artifacts/15813216029)

## Warm restarts

Each host completed three restarts on one standard runner and preserved the unchanged startup file in the original app container. On Ubuntu, start command plus home wait took 80.22, 104.28 and 104.28 seconds, with a median of 104.28 seconds. Shutdown took 0.42 to 0.48 seconds. On macOS ARM64, boot through `simctl bootstatus` took 86, 67 and 74 seconds, with a median of 74 seconds. Shutdown took 4 to 14 seconds. Both hosts relaunched the app afterward. Readiness endpoints and measurement precision differ. [Ubuntu observations](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47274104136/artifacts/15813641517) · [macOS observations](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47275414751/artifacts/15813508741)

## Recovery after automation-server interruption

On standard Ubuntu, the patched ui-test-actions server recovered the same original UIKit process and its native counter in 1.477 seconds, measured from dispatching SIGKILL to verifying the preserved native state in the replacement session. This includes polling for session readiness, proving stale-token rejection and checking the guest and app identity. The whole hosted step took 14 seconds and the job occupied 851 seconds. One interruption was measured. [Run evidence](../../evidence/results/ubuntu-27-2-ui-test-actions-process-recovery.json)

## Recovery after a native UIKit app crash

On standard Ubuntu, a native tap triggered the original synthetic app's intentional SIGABRT. The launcher reported it after 18.439 seconds from the request. The existing app container and committed data survived, and a fresh guest process verified native input 5.909 seconds after the relaunch request. The single hosted step took 25 seconds. [Measured crash and recovery](../../evidence/results/ubuntu-27-2-uikit-app-crash-recovery.json)

## Authenticated UIKit interaction

Four independent sessions used iPhone 17 Pro, iOS 27.2 build `24B8117`, the same UIKit workload and the pinned `ui-test-actions` client. Each verified a native counter change from 0 to 1, then made 15 successive requests for fresh native observations and timed one screenshot. Driver internals differ between x86Sim and AXe. The table reports individual sessions. [First Ubuntu](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47286227923/artifacts/15817229794) · [Second Ubuntu](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47303430524/artifacts/15825223951) · [First macOS](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47284962267/artifacts/15817262205) · [Second macOS](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47303233023/artifacts/15825746709)

| Client operation | Ubuntu first | Ubuntu second | macOS first | macOS second |
| --- | ---: | ---: | ---: | ---: |
| Median fresh observation | 666 ms | 254.4 ms | 98.9 ms | 93.3 ms |
| Slowest of 15 fresh observations | 5.817 s | 1.3949 s | 483.9 ms | 207.1 ms |
| Tap through observed state change | 9.163 s | 2.577 s | 811 ms | 826 ms |
| Screenshot request | 3.3312 s | 430.3 ms | 1.2906 s | 1.234 s |
| Verified observations per second | 0.753 | 2.98 | 7.204 | 9.92 |

An earlier Ubuntu run skipped the solo client timing after the optional Settings check failed, then hit a 600.87-second second-device wait. The completed solo runs time the native client independently of Settings. Those older Ubuntu sessions are retained as v0.10.2 evidence. [Earlier Ubuntu failure](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47282304430/artifacts/15817607535)

## Repeated x86Sim v0.11.0 and macOS ARM64 samples

Five standard Ubuntu sessions used the released x86Sim v0.11.0 with the startup watchdog disabled. Four were independent jobs in one workflow launch. Each ran one guest and the same authenticated UIKit workload. Five macOS ARM64 reference sessions passed. Two later attempts exceeded the 180-second client dependency install budget. The successful fifth sample selected Python 3.13.17 and installed Pillow's published ARM64 wheel. The other four successful Apple samples used the runner's Python 3.15.2. All samples kept Pillow at 12.2.0. [Wheel-based retry](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47329116610)

| Operation | Ubuntu x86-64 | macOS ARM64 |
| --- | ---: | ---: |
| Completed sessions | 5 | 5 |
| Native observation request p50 | 238.2 ms | 88.3 ms |
| Native observation request p95 | 4865.2 ms | 175.5 ms |
| Session median tap through observed state change | 2.203 s | 0.811 s |
| Session median screenshot request | 0.2699 s | 1.234 s |
| Median Home or bootstatus wait | 228.23 s | 113.0 s |

The requests are pooled across 75 observations on each host. The p95 uses nearest rank. The four-job Ubuntu batch produced all five slowest observations, with at least one represented from each job. Median Home or bootstatus wait uses the simulator's readiness command on each platform. The screenshot request combines capture and client receipt. Tap-to-state includes accessibility observation after dispatch. The Ubuntu workload missed the brief's 100 ms and 250 ms native observation goals and the 60-second cold readiness goal. [Raw samples](../../evidence/results/ios-27-2-repeated-native-runtime-timing.json) · [Four Ubuntu jobs](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47325575337) · [First setup timeout](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47325227399) · [Source wheel build timeout](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47327177215)

## Two co-resident Ubuntu guests

Both authenticated sessions started concurrently after the peer's staged cold boot and the primary's warm restart. Each changed its own count from 0 to 1 and completed 15 fresh native observations and a screenshot. The host load average reached 26.26 with both guests running. The capture records per-session durations. Exact overlap of the observation windows remains unmeasured. [Two-guest timing evidence](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47306071709/artifacts/15827314775)

| Client operation | Primary guest | Peer guest |
| --- | ---: | ---: |
| Median fresh observation | 381.7 ms | 283.1 ms |
| Tap through observed state change | 1.528 s | 5.647 s |
| Screenshot request | 496.5 ms | 411 ms |
| Verified observations per second | 2.903 | 3.535 |

The first aligned comparison sample passed on one Apple ARM64 runner with three vCPUs and 7 GiB of RAM. Both independently addressed UIKit apps advanced from zero to one, and the second app still showed zero after the first device's tap. Each AXe session completed 15 fresh observations. The windows overlapped for 14.370 seconds and produced 1.942 observations per second combined. Session medians were 852.6 ms and 808.6 ms. The concurrent bootstatus checks each took 501 seconds. [Apple sample and screenshots](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47435081203/artifacts/15893758958)

The matching Ubuntu run used four x86-64 vCPUs and approximately 15 GiB of host RAM. It verified the same original UIKit source and plist, iOS build, directed isolation test and native counter on two x86Sim guests with software compositing. The peer cold Home wait took 266.24 seconds and the primary warm Home wait took 130.18 seconds. The Apple devices booted simultaneously while Ubuntu used staged guest startup. [Ubuntu artifact](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47437502013/artifacts/15898915820)

| Two active sessions on one host | Ubuntu x86-64 and x86Sim | macOS ARM64 and AXe |
| --- | ---: | ---: |
| Fresh observations | 30 | 30 |
| Pooled p50 observation time | 46.2 ms | 830.5 ms |
| Pooled p95 observation time | 112.8 ms | 2,310.6 ms |
| Common observation interval | 0.725 s | 14.370 s |
| Combined observations per second | 29.508 | 1.942 |
| Job occupancy | 1,305 s | 1,140 s |

The pooled p95 uses nearest rank. The combined rate divides 30 observations by the interval from the first batch start to the last batch finish. The timings cover one job per platform and retain the different hardware, native backends and boot strategies. The Ubuntu job window starts after private component preparation. [Timing chart](concurrent-native-sessions.html) · [Samples and scope](../../evidence/results/ios-27-2-matched-two-native-sessions.json)

## Bounded cold pretranslation

On one standard Ubuntu runner with x86Sim v0.10.2 and the watchdog disabled, image preparation took 101.69 seconds and Home wait took 492.48 seconds. The resulting 1,744 MB image contained 158 chunks. The combined preparation and Home wait took 594.17 seconds. The native counter changed from 0 to 1. The median of 15 fresh native observations was 848.2 ms. Tap through observed state change took 6.712 seconds and screenshot capture took 973.7 ms. Earlier cold no-pretranslation runs took 210.19, 226.22 and 418.41 seconds to reach Home. The boot record does not establish whether the guest consumed the generated image. [Bounded trial and timing logs](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47320057449/artifacts/15837310280)

## Snapshot request stages

The first instrumented v0.11.0 Ubuntu run passed 15 fresh native observations in a median of 63.1 ms, with a 125.0 ms maximum. The median API-to-backend difference was 1.51 ms. The median difference between the backend timer and the CLI-plus-parse timer was 0.05 ms. x86Sim itself reported a median of 28 ms. This sample did not reproduce the multi-second observations from the earlier five-runner set. [Per-request data](../../evidence/results/x86sim-0-11-0-native-snapshot-timing-stages.json) · [Run](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47333732884/artifacts/15840444811)

The one-thread Mesa idle trial captured an 8.119-second native observation. The backend timed 8.114 seconds and x86Sim reported 8.036 seconds. Two other slow observations recorded 4.621 and 5.704 seconds within x86Sim. The host's Metal helper restarted after a renderer fault. The app stopped before the 180-second sample. [Stage and failure observations](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47337863829/artifacts/15844307890)

The AppImage's bundled Mesa 26.2.5 CPU driver, with one llvmpipe thread, retained native counter state in all 12 observations through 360 seconds. The median was 47.5 ms and the maximum was 286 ms, including at most 46 ms reported inside x86Sim. This was one successful run. [Bundled driver, timestamps, and final screenshot](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47341538823/artifacts/15845792561)

## Loaded tree lookup and tap response

One matched authenticated UIKit session per host verified the native counter and completed the same 15 forced observations. Looking up the Increment label in each already loaded native tree had a median of 0.562 microseconds across 100 scans on Ubuntu and 1.042 microseconds on macOS. The trees contained six and eight nodes respectively. The single tap with automatic settling disabled returned after 615.7 ms on Ubuntu and 5,771.9 ms on macOS. The native counter was subsequently verified at 1.103 and 6.001 seconds respectively. [Ubuntu timings and screenshot](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47352493268/artifacts/15852415842) · [Apple timings and screenshot](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47352467132/artifacts/15852736095)

## Original performance targets

| Target | Ubuntu evidence | Outcome |
| --- | --- | --- |
| Warm native snapshot p50 under 100 ms | 238.2 ms across 75 forced observations in five completed v0.11.0 sessions. A separate six-minute single-guest workload had a 47.5 ms median. | Missed in the repeated dataset. |
| Warm native snapshot p95 under 250 ms | 4,865.2 ms with nearest-rank p95 across the same 75 observations. | Missed. |
| Lookup in a loaded native tree p50 under 20 ms | The observed p50 was 0.562 microseconds for 100 scans of the fixture's six-node tree. | Met for this loaded tree. |
| Tap command dispatch p50 under 100 ms | With settling disabled, the median authenticated response was 235.401 ms for native selectors and 170.274 ms for coordinates in one five-tap sample per route. | Both API-response medians exceeded 100 ms. Internal dispatch time remains unmeasured. |
| Warm screenshot capture p50 under 300 ms | The original five-session full request median was 269.9 ms. The separate 15-capture trial measured server capture at 108.5 ms median and 153.5 ms p95. | Met in both workloads. The separate capture series used one hosted session. |
| Warm application launch p50 under 3 s | The median authenticated response across five new Ubuntu app processes was 1.367 s. Median native readiness was 5.081 s. | The launch response met the budget. Native readiness exceeded it. |
| Cold simulator ready p50 under 60 s | Median Home wait was 228.23 s across five standard Ubuntu sessions, before the workload assertions. | Missed even at the earlier Home endpoint. |
| Concurrent UI sessions on at least six devices | Twelve distinct standard Ubuntu runners passed native sessions with 207.102 ms of common tap-to-state overlap. Five guests on one runner passed under the 13 GiB cap with zram and a preinstalled image. [Five-guest evidence](../../evidence/results/ubuntu-x86sim-five-guest-preinstalled-native-interaction.json) | Distributed target met for the UIKit workload. |
| Extended multiplayer at twelve devices | Twelve native actions synchronized across runners. Three co-resident apps exchanged exact messages, and two-runner peers exchanged exact TCP messages across Ubuntu and between Ubuntu and macOS. Native discovery timed out in the tested Ubuntu topology. [Three-app result](../../evidence/results/ubuntu-ios-27-2-three-app-tcp-room.json) · [Cross-platform result](../../evidence/results/ios-27-2-linux-to-apple-tcp-overlay.json) | Twelve-device in-app multiplayer remains open. |
| Complete UI test workflow improves on macOS | Five successful jobs per host verified the same UIKit workload. Median job occupancy was 811 s on Ubuntu and 388 s on macOS ARM64. Two matched original Compose jobs per host had medians of 1,678 and 957.5 s. The matched XCUITest pair took 909 s and 915 s and used a separate 137 s Apple preparation job for the Ubuntu hybrid path. [Repeated Compose result](../../evidence/results/ios-27-2-repeat-matched-compose-pipeline.json) | macOS finished sooner for the UIKit and Compose workloads. The matched hybrid XCUITest job windows were within six seconds before counting its separate preparation. |

The target assessments use the repeated matching dataset where available and retain one-run observations separately. [Repeated native samples](../../evidence/results/ios-27-2-repeated-native-runtime-timing.json) · [Distributed-device progression](simulator-fanout.md) · [TCP restart evidence](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47326874816/artifacts/15838182854) · [Matched job intervals](../../evidence/results/ios-27-2-native-uikit-pipeline.json)

## Matched build stages with SDK 27.2

Both jobs built the original SwiftUI project with identical input hashes. Ubuntu used x86Sim v0.11.0 with xcbuild. The Apple host used Xcode 27.2 build 27B52. The reported durations cover each build command. Release used a fresh Release build tree after the Debug stages, with the SDK already installed. [Chart](xcode-27-2-build-timings.html) · [Ubuntu samples](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47357973034/artifacts/15854611160) · [Apple samples](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47357973034/artifacts/15853199572)

| Stage | Ubuntu x86-64 | macOS ARM64 |
| --- | ---: | ---: |
| Clean Debug | 53.08 s | 35.59 s |
| No-change Debug | 0.01 s | 3.52 s |
| Swift edit | 0.87 s | 6.12 s |
| Resource edit | 0.01 s | 2.74 s |
| First Release | 4.19 s | 13.23 s |
| Hosted job wall time | 969 s | 89 s |

Both engines changed the implementation hash on the Swift edit and preserved it on the resource edit. The Apple Debug implementation lived in a separate dylib, and Apple reported dSYM UUIDs. Ubuntu linked the Swift implementation in the app binary and produced no dSYM in this sample. The Ubuntu wall time includes hosted input preparation within that job. The preceding private staging job and application execution are outside both wall times. [Machine-readable comparison](../../evidence/results/xcode-27-2-matched-incremental-builds.json)

## Repeated authenticated native taps on iOS 27.2

The original UIKit fixture used an incrementing counter for this workload. Each host recorded five selector taps and five coordinate taps in alternating order. Each tap verified the native label for the successive count, from two through eleven. Values are medians from one hosted session per platform. [Ubuntu samples](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47359397176/artifacts/15853509024) · [Apple samples](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47359355414/artifacts/15853398720)

| Measurement | Ubuntu x86-64 | macOS ARM64 |
| --- | ---: | ---: |
| Selector response | 235.401 ms | 494.168 ms |
| Selector tap through native state | 305.474 ms | 661.798 ms |
| Coordinate response | 170.274 ms | 425.086 ms |
| Coordinate tap through native state | 235.423 ms | 608.424 ms |

### Warm application launch

Both hosts completed five authenticated launches of the same original UIKit fixture on a guest that was already booted. Each launch replaced the previous process and the client verified a native tap. Each host contributed one session. These times include the respective local automation driver. [Ubuntu samples](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47362381537/artifacts/15856651926) · [Apple samples](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47360345642/artifacts/15855181608)

| Median measurement | Ubuntu x86-64 | macOS ARM64 |
| --- | ---: | ---: |
| Authenticated launch response | 1.367 s | 11.789 s |
| Native readiness from launch | 5.081 s | 12.036 s |
| Verified native tap from launch | 6.332 s | 13.597 s |

## Software-composited 30-minute guest

A standard Ubuntu runner hosted one iOS 27.2 guest with x86Sim v0.11.0 and Metal disabled. Its authenticated native counter state remained visible in all 60 observations at 30-second intervals. The last observation completed at 1800.054 seconds. Backend latency was 42.635 ms at the median and 259.84 ms at the maximum. Available host memory stayed above 8.95 GiB in the recorded samples. This was one guest and one run of the original UIKit workload. [Run logs and final screenshot](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47357382475/artifacts/15854479548) · [Sample series](../../evidence/results/x86sim-software-compositing-thirty-minute-soak.json)

The Apple iPhone 17 Pro guest on the same iOS build recorded all 60 samples with one-shot AXe. The first five timed out from the 30- through 150-second ticks. Four returned HTTP 504 and one returned a timeout envelope over HTTP 200. The next 55 verified the counter, ending after 1802.195 seconds. Successful backend observations had a median of 2.287 seconds and a maximum of 12.824 seconds. The host reported a one-minute load average of 410.76–600.50 during the failures. The first successful sample also had high host load, 584.10. These observations do not establish what caused the timeouts. [Run logs](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47388980755/artifacts/15872683780) · [Sample series](../../evidence/results/macos-oneshot-axe-30-minute-full-series.json)

The Apple preflight repeat verified one native observation. It recorded six HTTP 504 responses and HTTP 410 before the 30-minute timer started. The instrumented repeat records lease renewal timing alongside every native sample. [Preflight series](../../evidence/results/macos-oneshot-axe-stabilization-session-ended.json) · [Instrumented repeat](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47400298310)

The stabilized Apple trial verified all 60 native observations. Three HTTP 504 responses and one HTTP 503 occurred during the 424.962-second preflight. The authenticated observation median was 2.035 seconds and the maximum was 7.604 seconds during the scheduled window. The final scheduled sample finished at 1,807.618 seconds. [Hosted series](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47418377218/artifacts/15891865225) · [Samples and preflight](../../evidence/results/macos-27-2-stabilized-30-minute-soak.json)

### Three guests on one standard Ubuntu runner

The four-vCPU runner sustained three software-composited iOS 27.2 guests for 30 minutes. Every guest retained its native UIKit counter after the authenticated tap, for **180 observations across 60 shared ticks**. The median native observation was 93.5, 92.0 and 87.5 ms across the three guests. The largest start spread across a shared tick was 2 ms. The device cgroup peaked at 12.64 GiB against a 13 GiB limit, with no sampled slice swap and zero OOM kills. Three distinct app containers and three final PNGs passed. The entire runner job occupied 55 minutes and 12 seconds. [Resource samples, per-device native trees and PNGs](../../evidence/results/ubuntu-27-2-three-guest-native-soak.json)

## Warm screenshot capture and transfer

The original UIKit counter workload ran once per host with 15 warm captures in each session. Each call captured a single frame without waiting for stability or binding an accessibility snapshot. An independent loopback request retrieved the latest PNG and verified its format, dimensions, byte count and SHA-256 against the capture metadata. Both sessions verified the native counter at one. The x86Sim client resizes the 804 × 1748 raw framebuffer to the 393 × 852 viewport reported by its native accessibility snapshot. The resulting PNGs were 12,414 bytes. Apple AXe v2.1.1 returned 402 × 874 frames at 21,406–21,571 bytes. The timing comparison covers each backend's client path, including its image processing. [Stage timing chart](screenshot-stage-timings.html) · [Ubuntu backend](../../integrations/ui-test-actions/ios_x86sim.py) · [Ubuntu logs and screenshot](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47374467716/artifacts/15861384682) · [Apple logs and screenshot](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47371460641/artifacts/15861360544)

| Measurement | Ubuntu median | Ubuntu p95 | macOS median | macOS p95 |
| --- | ---: | ---: | ---: | ---: |
| Capture at server | 108.5 ms | 153.5 ms | 1,475.6 ms | 2,252.1 ms |
| Capture request round trip | 109.664 ms | 154.526 ms | 1,480.822 ms | 2,259.769 ms |
| PNG retrieval round trip | 0.498 ms | 0.705 ms | 1.601 ms | 9.570 ms |

p95 uses nearest rank and equals the maximum with 15 observations. Times are warm operations after setup and native UI readiness. [Ubuntu samples](../../evidence/results/ubuntu-native-screenshot-capture-and-transfer.json) · [Apple samples](../../evidence/results/macos-native-screenshot-capture-and-transfer.json)

## Simulator input preparation

One standard Ubuntu job sampled available host memory and filesystem capacity before, during and after successful x86Sim preparation. Filesystem use rose by up to 34.72 GiB during runtime fetch and unpack, leaving 49.67 GiB free at the lowest sample. Available memory stayed above 12.64 GiB. The measurements describe the runner and include its background services. The app's later Swift compile failure is tracked separately. [Run artifact](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47379336746/artifacts/15865200428) · [Samples and summary](../../evidence/results/x86sim-sampled-simulator-setup-resources.json)

| Preparation stage | Wall time | Samples | Maximum sampled filesystem increase |
| --- | ---: | ---: | ---: |
| Extract the signed simulator package | 2.667 s | 4 | 39.0 MiB |
| Fetch and unpack the iOS 27.2 runtime | 244.573 s | 245 | 34.72 GiB |

## Hosted native UIKit pipeline

Five successful jobs per host verified 15 fresh authenticated observations, the same original counter transition and a screenshot on iOS 27.2. The recorded windows include dependency setup, platform-specific build and boot, native checks, and evidence publication. The encrypted Ubuntu component package was prepared before dispatch. Two further macOS jobs failed before measuring app behavior and are excluded from the successful-job medians. [Hosted analysis and underlying job records](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47395258045/artifacts/15873740126)

| Successful jobs | Ubuntu x86-64 and x86Sim | macOS ARM64 and AXe |
| --- | ---: | ---: |
| Median run creation to job completion | 811 s | 388 s |
| Median reported job occupancy | 807 s | 385 s |
| Median run creation to reported job start | 3 s | 4 s |

The median Ubuntu run window was 2.09 times the macOS window for this workload. The raw record preserves each ordered job step, including repeated checkout entries, and both failed macOS setup jobs. [Chart](native-uikit-pipeline.html) · [Job and step data](../../evidence/results/ios-27-2-native-uikit-pipeline.json)

## Original Compose pipeline

The first Apple ARM64 sample used the original Kotlin and Swift source, Xcode 27.2, the matched iOS 27.2 runtime and the pinned AXe driver. It verified native counter values 42 and 43 around one authenticated tap, both frames and 15 fresh native observations. The before and after images matched 339 and 337 of 400 sampled pixels. Median observation time was 758.4 ms, and the tap took 4.8484 seconds through the checked new native tree and frame. [Run artifacts](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47398785628/artifacts/15876854864) · [Sample data](../../evidence/results/macos-27-2-compose-native-pipeline.json)

Gradle framework compilation took 277.38 seconds, Swift host link took 10.34 seconds, and simulator readiness took 76 seconds. The hosted job occupied 779 seconds and finished 1,383 seconds after dispatch. A subsequent matched pair used the same static framework setting and shared source manifest. [Earlier Ubuntu attempt](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47401267596)

| Matched measurement | Ubuntu x86-64, xcross and x86Sim | macOS ARM64, Xcode and AXe |
| --- | ---: | ---: |
| Dispatch to job completion | 1,800 s | 969 s |
| Job occupancy | 1,796 s | 966 s |
| Authenticated tap response | 0.3121 s | 10.6934 s |
| Tap to verified native tree and changed frame | 10.3054 s | 27.2059 s |
| Median of 15 fresh native observations | 0.2162 s | 1.4806 s |
| Pixel matches before and after, out of 400 | 340 and 340 | 339 and 337 |

Both jobs verified the same fixture source manifest and native counter from 42 to 43. Ubuntu runtime download and unpack took 239 seconds, the xcross app build step took 753 seconds, and guest creation and boot took 401 seconds. The comparison includes one hosted job per platform and excludes the earlier private component preparation job. [Timing chart](native-compose-pipeline.html) · [Complete measurements](../../evidence/results/ios-27-2-native-compose-pipeline.json) · [Ubuntu screenshot](../../evidence/screenshots/ubuntu-27-2-matched-compose-after.png) · [macOS screenshot](../../evidence/screenshots/macos-27-2-matched-compose-after.png)

The Apple repeat verified the identical source manifest and both native counters and frames. Its Gradle framework build took 333.32 seconds, the Swift host link took 13.17 seconds, and the job occupied 949 seconds. Median native observation was 493.4 ms and the tap reached the verified tree and frame in 5.1299 seconds. The Ubuntu repeat used 467 job seconds and failed while fetching the Kotlin Gradle plugin BOM with HTTP 429. The runner had no Compose measurements for that attempt. The revised harness waits 60 seconds and retries this rate-limit result once. [Apple repeat](../../evidence/results/macos-27-2-compose-same-source-repeat.json) · [Ubuntu rate-limit failure](../../evidence/results/ubuntu-matched-compose-repeat-maven-rate-limit.json)

The revised Ubuntu job built on its first attempt and passed the original workload. The xcross build step took 697 seconds and device creation and boot took 275 seconds. The 1,560-second job verified the native counter and matched 340 of 400 expected pixels in each frame. Median native observation was 78.6 ms in this run. The hosted comparison checked two complete pairs with 30 fresh observations per platform. [Ubuntu repeat](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47440653898/artifacts/15899485606) · [Hosted comparison](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47444400770/artifacts/15899531384)

| Measurement across both successful jobs | Ubuntu x86-64 | macOS ARM64 |
| --- | ---: | ---: |
| Median job occupancy | 1,678 s | 957.5 s |
| Median tap to verified native tree and changed frame | 6.1906 s | 16.1679 s |
| Pooled native observation p50 | 158.8 ms | 584.05 ms |
| Pooled native observation p95 | 271.8 ms | 4,571.9 ms |

Job occupancy includes each Ubuntu runtime download and excludes the earlier private component preparation. The 467-second Maven failure is retained separately. [Complete measurements](../../evidence/results/ios-27-2-repeat-matched-compose-pipeline.json) · [Timing chart](repeat-native-compose-pipeline.html)

The UIKit switch interoperability trial used a byte-identical source manifest on Ubuntu and macOS ARM64. Ubuntu took 580.16 seconds for the xcross build command, 12.19 seconds to install and 2.56 seconds for the launch command. It then observed the initial Compose state and native switch. The point tap failed to change either state during the observation window. On Apple, 110 ms touches reached the expected native and Compose state in 4.521 and 3.727 seconds. The later Ubuntu test used two native drags with a 110 ms hold and a 450 ms traverse. It observed the two expected states in 3.228 and 4.078 seconds. This comparison describes the verified gestures on each host. [Ubuntu drag timings and frames](../../evidence/results/ubuntu-27-2-compose-uikit-switch-drag.json) [Ubuntu run, initial frame and tap failure](../../evidence/results/ubuntu-xcross-compose-uikit-switch-ordinary-tap.json) · [Apple timings and frames](../../evidence/results/macos-27-2-compose-uikit-switch-physical-touch.json)

### Matched Compose Material 3 sheet

The Ubuntu and macOS ARM64 jobs verified the same source manifest on iOS 27.2 and completed the same authenticated interaction sequence. The Ubuntu runner occupied 1,440 seconds and the Apple runner occupied 1,028 seconds. The Ubuntu xcross build command took 540.72 seconds. Runner occupancy excludes the separate Apple component preparation job.

| Action to verified native state | Ubuntu x86-64 | macOS ARM64 |
| --- | ---: | ---: |
| Open from the initial screen | 8.382 s | 5.187 s |
| Apply the selection | 2.694 s | 4.974 s |
| Reopen | 6.362 s | 5.184 s |
| Dismiss through the scrim | 2.302 s | 2.773 s |

These figures are one successful job per platform. The accepted screenshot sizes were 402 × 874 on Ubuntu and 393 × 852 on Apple. The expected panel color covered 61.32% and 65.83% of the sampled region on the respective open frames. Both jobs retained all five screenshots and native trees. [Ubuntu evidence and images](../../evidence/results/ubuntu-27-2-compose-material-sheet-revised.json) · [Apple evidence and images](../../evidence/results/macos-27-2-compose-material-sheet-revised.json)

## Matched SwiftUI XCUITest pipeline

| Measurement | Ubuntu x86-64, x86Sim with Apple-built tests | macOS ARM64, Xcode |
| --- | ---: | ---: |
| Dispatch to job completion | 909 s | 915 s |
| Job occupancy | 906 s | 911 s |
| Passing interaction command | 54.26 s | 357.79 s |
| Passing case body | 25.472 s | 293.455 s |
| Expected failure command | 149.92 s | 36.61 s |
| Expected failure case body | 0.902 s | 1.987 s |

The hosted comparison checked identical fixture manifests and one executed test per command. Xcode built the Apple test products in 205.24 seconds in its reference job. A separate 137-second hosted Apple job built and packaged the Ubuntu test products with the private simulator support. The Ubuntu job also includes runtime acquisition and native UIKit preflight. Xcode's interaction logged a missing idle notification after the secure-field focus. There were 250.27 seconds between the wait-for-idle entry and the start of typing. An earlier Apple attempt passed the same case body in 29.847 seconds, before the workflow stopped at its banner check. These timings observe one complete pair and two distinct Apple interaction times. [Hosted comparison](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47431679894/artifacts/15890719180) · [Timing chart](native-xcuitest-pipeline.html) · [Ubuntu JUnit](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47427631857/artifacts/15893456320) · [Apple case reports](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47428973390/artifacts/15893472886)

A separate Apple ARM64 repeat verified the identical source manifest and both expected case verdicts. The job occupied 615 seconds. The positive case took 44.085 seconds, and the time from the secure-field idle-wait entry to typing was 10.37 seconds. In the earlier matched comparison those measurements were 293.455 and 250.27 seconds. The Apple repeat therefore records substantial variation in the same interaction. The original cross-host sample stays available in full. [Independent Apple repeat](../../evidence/results/macos-27-2-xcuitest-same-fixture-repeat.json)

The Ubuntu source pipeline compiled the app and test target through the x86Sim Swift Build wrapper. Toolchain and SDK preparation took 961 seconds. The build command took 58.20 seconds and the complete standard runner job occupied 2,483 seconds. The original passing case took 30.151 seconds within a 279.17-second command. The expected failure took 1.290 seconds within an 89.40-second command, returned exit 1, and preserved its JUnit assertion. This sample measures the Ubuntu source build and is recorded separately from the hybrid comparison. [Source-pipeline measurements](../../evidence/results/ubuntu-x86sim-source-xcuitest-build-and-execution.json)

## Original Metal compute shader

[Native graphics timing charts](ios-27-2-native-graphics.html)

The iOS 27.2 reference on standard macOS ARM64 compiled the original Swift app in 6.34 seconds. The app took 1.968 seconds from starting the Metal probe through GPU completion and exact readback of four words. Boot took 184 seconds and installation took 188 seconds. Ubuntu matched the Swift source and all four output words. The same probe took 6.123 seconds through Mesa llvmpipe, 3.11× the Apple run across this one sample per host. The interval includes shader compilation, pipeline setup, command completion and buffer readback. Ubuntu’s source build through xtool took 64.47 seconds. [Ubuntu measurements and framebuffer](../../evidence/results/ubuntu-ios-27-2-metal-compute.json) [Apple measurements and framebuffer](../../evidence/results/macos-arm64-ios-27-2-metal-compute.json)

## Original Core Graphics and Core Text drawing

The Linux and Apple guests used the same source manifest and iOS 27.2 and independently reported the exact same blue and white bitmap pixels, five Helvetica glyphs, 76.484375-point width and 447 ink pixels. The in-app draw and bitmap verification interval was 35.319 ms on Ubuntu and 87.751 ms on macOS ARM64. One run per host was measured. The Swift application build took 96.16 seconds through xtool on Ubuntu and 10.38 seconds through Xcode’s Swift compiler on macOS. [Ubuntu frame and timing](../../evidence/results/ubuntu-ios-27-2-core-graphics-text.json) · [Apple frame and timing](../../evidence/results/macos-arm64-ios-27-2-core-graphics-text.json)
