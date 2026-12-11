# macOS and Xcode dependency inventory

This static census covers all **64 workflow files** in the qualification repository after the P1-7 cutover and P1-11 cache provisioning (`cache-public-tool-inputs.yml`). It follows runner labels, expressions, matrices and local reusable workflow calls. Upstream fork workflows are covered separately in [Upstream maintenance and CI](UPSTREAM_MAINTENANCE_AND_CI.md#sync-workflow-audit).

| Runner dependency | Files | Classification |
| --- | ---: | --- |
| Ubuntu-only | 42 | All reachable jobs use Ubuntu. Some consume protected Apple inputs or a retained native reference artifact. |
| Optional macOS reference | 9 | The default path runs entirely on Ubuntu. An explicit comparison or reference mode can select macOS. |
| Apple-required | 13 | At least one native check, required producer or cold-store operation needs macOS. Some files also run Ubuntu jobs. |
| **Total** | **64** | Each workflow file is counted once. |

There are 63 dispatchable workflows. `compose-graphics-fixture-ubuntu.yml` is reusable-only. `cache-public-tool-inputs.yml`, `compose-soak-30m.yml`, `linux-x86sim-runtime.yml`, `qualify-apps-uita.yml`, `qualify-option-a-apps.yml`, `warm-xcode-store-security.yml` and `x86sim-branch-verify.yml` support dispatches and reusable calls. `evidence.yml`, `linux-sdk-free.yml` and `runner-inventory.yml` also run on scoped pushes. `evidence.yml` and `warm-xcode-store-security.yml` also run on scoped pull requests.

## Ubuntu-only workflows

- `cache-public-tool-inputs.yml`
- `compose-graphics-fixture-ubuntu.yml`
- `compose-multi-device.yml`
- `compose-multidevice-soak.yml`
- `distributed-fanout-report.yml`
- `evidence.yml`
- `graphics-report.yml`
- `kotlin-klib.yml`
- `linux-apple-sdk-builds.yml`
- `linux-cinterop-qualify.yml`
- `linux-compose-control.yml`
- `linux-link-control.yml`
- `linux-native-xcode-store.yml`
- `linux-resources-qualify.yml`
- `linux-sdk-free.yml`
- `linux-swift-bootstrap.yml`
- `linux-ui-test-actions.yml`
- `linux-x86sim-development.yml`
- `linux-x86sim-jit.yml`
- `linux-x86sim-official-action.yml`
- `mesa-root-cause-ab.yml`
- `mesa-thread-matrix.yml`
- `metal2vulkan-branch-verify.yml`
- `mtlvk-surface-diag.yml`
- `native-accessibility-report.yml`
- `native-pipeline-report.yml`
- `parlor-multiplayer-qualify.yml`
- `parlor-network-summary.yml`
- `qualify-apps-uita.yml`
- `qualify-option-a-apps.yml`
- `remote-endurance-1000.yml`
- `remote-interaction-benchmark.yml`
- `upstream-packages.yml`
- `warm-xcode-store-security.yml`
- `x86sim-branch-verify.yml`
- `x86sim-ci-image.yml`
- `x86sim-keychain-probe.yml`
- `xtool-ci-image.yml`
- `xtool-integration-hosted.yml`
- `xtool-ipa-signing-qualify.yml`
- `xtool-v2-parity-qualify.yml`
- `xtool-xkit-ios.yml`

`compose-multi-device.yml` calls `compose-soak-30m.yml` with the reusable Ubuntu default and passes no build-platform override. `qualify-apps-uita.yml` and `parlor-multiplayer-qualify.yml` run on Ubuntu even when handed a retained macOS reference artifact.

## Workflows with an optional macOS reference

| Workflow | Native reference selection |
| --- | --- |
| `compose-soak-30m.yml` | An explicit `build_platform=macos-reference` selects Xcode for the fixture. |
| `linux-hosted-xcode-sdk.yml` | The Ubuntu matrix reuses the encrypted SDK store. `include_macos_reference=true` adds the selected workspace, UIKit or incremental baseline. `incremental_reference_only=true` selects the standalone native incremental baseline with the incremental inputs. |
| `linux-x86sim-runtime.yml` | The main-branch default reuses registered simulator components on Ubuntu. An Apple overlay peer, native Compose resource baseline or fresh native Compose fixture each requires an explicit selector. |
| `mtlvk-paired-ab.yml` | A reference build-platform selector switches the fixture from the default Ubuntu exporter to Xcode. |
| `private-container-transfer-probe.yml` | `macos_reference=true` selects the native publisher for the synthetic transfer comparison. |
| `release-crash-symbolication.yml` | The default replays a retained capture on Ubuntu. The reference mode captures a fresh Apple Simulator crash and runs Apple `atos` before replay. |
| `qualify-production-apps.yml` | `include_macos_reference=true` adds one `xcode-27` producer and one Ubuntu comparison job per selected app. The default calls the Option A producer and UITA acceptance on `ubuntu-24.04`. |
| `runner-inventory.yml` | Scoped pushes and default dispatch inventory Ubuntu. Explicit reference dispatch adds macOS 15. |
| `x86sim-capabilities-qualify.yml` | The reference build-platform selector switches the fixture producer from Ubuntu xtool to Xcode. |

Ubuntu crash replay takes a capture selected by `replay_fixture` or `QUALIFICATION_RELEASE_CRASH_REPLAY` as a same-repository run ID and manifest SHA-256. The capture has 14-day retention. Replay verifies the manifest, fixture files and AppImage before running matching- and wrong-UUID controls.

## Workflows with genuinely Apple-required work

| Workflow | Native requirement |
| --- | --- |
| `macos-compose.yml` | Apple Simulator Compose rendering, input, framework and architecture baselines. |
| `macos-graphics-replay.yml` | Graphics replay on Apple Simulator. |
| `macos-interface-builder.yml` | Native `ibtool` and `atos` baselines. |
| `macos-kmp-tests.yml` | Native Kotlin test linking and execution. A retained executable also supports a comparison on Ubuntu. |
| `macos-metal-reference.yml` | Native Metal and Apple framework semantics. |
| `macos-reference.yml` | SwiftUI on Apple CoreSimulator. |
| `macos-swiftpm-tests.yml` | Native SwiftPM/iOS testing. |
| `macos-two-devices.yml` | Apple Simulator concurrency and MultipeerConnectivity. |
| `macos-ui-test.yml` | Native XCUITest, including selected iOS 27, attachment and test-plan checks. |
| `macos-xcode-27-reference.yml` | Native Xcode comparison and coverage. Ubuntu can stage a synthetic video input. |
| `private-xcode-registry-handoff.yml` | Cold or forced staging and rotation seed the legacy store from installed Xcode. Warm ensure and delete run on Ubuntu. |
| `ui-test-actions-reference.yml` | Native Apple Simulator UITA fixture and transport reference. |
| `xcode-27-input-probe.yml` | Every dispatch includes an installed Xcode inventory. Ubuntu probes anonymous download access in a sibling job. |

The production dispatch defaults to a same-run `<app>-ubuntu-sim-app` handoff for Parlor, NativeCmpKit, PassVault, Veyra and KiraBot. UITA verifies the producer workflow SHA, run, artifact ID, archive checksum and pinned app identity. The standalone UITA and Parlor multiplayer workflows accept completed Option A runs as well. `app=all` schedules five Ubuntu builds and five Ubuntu acceptance jobs plus the Ubuntu selection job. An individual app schedules one build, one acceptance job and the selection job. Hosted results are required for the five-app runtime verdict.

`linux-apple-sdk-builds.yml` defaults to the warm encrypted SDK store. `sdk_input=xip` runs the cold archive probe on Ubuntu. The hosted SDK lane also supports `sdk_input=handoff` for a short-lived SDK artifact. These paths use the store's protected inputs and do not schedule an ingest job.

`linux-native-xcode-store.yml` can ingest an authorized Xcode 27.2 XIP on Ubuntu and seal an iOS-only package with the iPhoneOS and iPhoneSimulator SDKs, signed simulator component, toolchain subset and XCTest runner template. Consumers need a compatible provisioned bundle. Legacy installed-Xcode staging still covers its existing payloads and optional native-built XCUITest fixture. [Linux store details](LINUX_NATIVE_XCODE_STORE.md)

## Legacy xcross and Dart retirement

`047c93d` removed the remaining executable lanes. The hosted and Linux Apple SDK workflows dropped xcross build routes, the x86Sim runtime dropped `xcross_app`, and `qualify-production-apps.yml` dropped the transitional Ubuntu producers. UITA and Parlor multiplayer removed `ubuntu-xcross-transitional` from dispatch and receipt validation. The patched xcross builder and cinterop helpers were deleted. The surviving xcross release archive, checksum and attestation checks in `upstream-packages.yml` are provenance checks. Both the xcross CLI execution and its Compose build probe were removed. The retained patches and results describe historical runs.

Option A uses xtool to build the original Swift host and Compose framework on Ubuntu with a protected SDK. The Ubuntu cinterop matrix covers `ios_arm64` and `ios_simulator_arm64`, defaults to Kotlin 2.4.20 and 2.4.21, and uses xtool darwin-tools v1.2.0's `ld64.lld` after `105c51f`. [Option A architecture](OPTION_A_TOOLCHAIN_ARCHITECTURE.md)

## Ubuntu graphics diagnostics and SIMAX

- `compose-graphics-fixture-ubuntu.yml` is the reusable Ubuntu 24.04 producer for `mesa-root-cause-ab.yml` and `mesa-thread-matrix.yml`. It builds the original-host Option A app and uploads the synthetic fixture, checksum and provenance for the same-run measurements.
- `mtlvk-surface-diag.yml` is a main-only Ubuntu 24.04 dispatch. It verifies the diagnostic AppImage, builds a fixture with the same Ubuntu script, captures a 30-second Compose graphics window with system lavapipe, and uploads sanitized evidence. Both graphics paths still require authorized Apple components.
- `x86sim-ci-image.yml` requires the `x86sim-branch-verify.yml` SIMAX job before packing on Ubuntu 24.04. The verifier resolves the requested x86Sim source revision, removes the checked-in dylib, cross-compiles fresh arm64 iOS Simulator `libsimax.dylib`, checks Mach-O metadata, and uploads it with its source revision and SHA-256. The packer checks out that exact revision, verifies the revision and checksum, and replaces the tracked payload. Publication follows a byte-for-byte `cmp` of the new dylib against the copy streamed from the packed AppImage. The former prebuilt image mirror path is gone. SIMAX requires neither a macOS runner nor a macOS SDK. `SDK_MAC` points to an empty compatibility directory. An encrypted `iPhoneSimulator.sdk` is still required.

The graphics and SIMAX entries describe source wiring. See the live fork receipts in [Upstream maintenance and CI](UPSTREAM_MAINTENANCE_AND_CI.md#sync-workflow-audit).
