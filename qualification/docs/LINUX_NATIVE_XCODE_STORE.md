# Linux-native iOS SDK store for Xcode 27.2 (27B52)

The scratch workflow stages an iOS-only component candidate on standard GitHub-hosted `ubuntu-24.04` (x86-64). The existing encrypted store's warm lookup already runs on Ubuntu. This draft addresses cold seeding and restaging from the authorized XIP. Both release-size measurements and the end-to-end cold run remain pending.

## Authorized input

Obtain **`Xcode_27.2.xip` (27B52)** from Apple Developer More Downloads using an authorized Apple Account. Record the original whole-file SHA-256 independently and set `XCODE_27_2_27B52_XIP_SHA256` in the protected `xcode-ingest` Actions environment. Configure the approved public age recipient as `QUALIFICATION_COMPONENT_AGE_RECIPIENT`. The optional package signer SHA-256 pin is `XCODE_27_2_27B52_SYSTEM_PKG_SIGNER_SHA256`. [Apple release](https://developer.apple.com/news/releases/release-20261029a/) · [Apple Developer More Downloads](https://developer.apple.com/download/all/?q=Xcode%2027.2)

| Source | Required input |
|---|---|
| Private HTTPS | `XCODE_XIP_URL` with a short-lived authorized URL to the original XIP. This is the available route even if the original exceeds the GHCR single-layer limit. |
| Private GHCR | Same-organization immutable digest for one eligible layer titled `Xcode_27.2.xip.age`, package read access, and the dedicated `XCODE_XIP_SOURCE_AGE_IDENTITY`. ORAS verifies the layer while streaming it into age. |
| Actions artifact | A run ID in the same **private** repository with a live artifact named `authorized-xcode-27-2-xip-age`, containing the age-encrypted XIP at the ZIP root, and the dedicated source identity. The script checks repository visibility first. The current public qualification repository can use HTTPS or private GHCR. |

The workflow checks the whole-file digest and uses the pinned x86Sim v0.11.0 `account verify-xip` verifier for Apple signature and signed Content checksum before parsing. The resource package is preserved byte-for-byte and separately checked with pinned macospkg v0.7.3 for trust, signature and member digests. This is offline verification. The exact macospkg verdict for the authorized package and its compatibility with the consumer remain Actions acceptance gates. [macospkg release](https://github.com/deploymenttheory/go-macos-pkg/releases/tag/v0.7.3)

## Selection and publication

The helper locates the signed XAR Content and decompresses XZ/raw PBZX chunks in bounded memory. The first streaming pass reads the Xcode version plist in memory, inventories selected ODC entries and counts unique hardlink payloads. The second streams an ODC archive into `cpio -idmv` with explicit path patterns for the following inputs.

- Xcode’s `Contents/Info.plist` and `Contents/version.plist`, plus both iOS platform manifests.
- `iPhoneOS*.sdk` and `iPhoneSimulator*.sdk` under their respective platform SDK directories, including the unversioned aliases.
- `XcodeDefault.xctoolchain`, including its Apple binaries and Swift/Clang resources.
- Platform `Developer/Library/Frameworks`, `Developer/Library/PrivateFrameworks` and `Developer/usr/lib` where supplied for device and simulator. The simulator runner candidate requires XCTest and XCTestCore.
- The complete simulator `XCTRunner.app` and its sibling `xctest` launcher when supplied.
- `XcodeSystemResources.pkg` from Xcode's Resources/Packages directory.

Top-level Xcode documentation, unrelated platform files, and all macOS/watchOS/tvOS/visionOS SDK trees are outside the allowlist. The toolchain subtree is retained intact. When a selected hardlink's data member is outside the allowlist, the second pass emits those bytes under the first selected name. GNU cpio creates the remaining links, and the script checks the resulting types, regular file sizes and inode identity before archiving. No full Xcode bundle, standalone PBZX, raw CPIO, uncompressed tar or plaintext ZIP is staged. The Apple toolchain in the archive is a Darwin payload. Ubuntu execution uses the existing Linux Swift/LLVM and linker paths. [XIP layout](https://github.com/saagarjha/unxip/tree/6c3990517fcc4c1db6952fccf4c562fb14097601)

The producer uses the existing encrypted ZIP schema and marks `sdk_scope: ios-only` in the internal manifest and OCI annotations. It keeps the shared private package with candidate tags and a separate promotion target, `sealed-ios-xctrunner`. The existing `sealed-full-xctrunner` input serves consumers that still need the macOS SDK and platform support files. The merged xtool slim importer accepts versioned device and simulator SDKs without a macOS SDK. The producer verifies both settings formats, the resolved nonempty libSystem stubs, and the raw Apple Clang builtin headers used by Kotlin. XCTest runner consumers can copy the template from the staged archive after slim installation. [Merged xtool SDK importer](https://github.com/ios-linux/xtool/blob/f9bbb995ee15da73ab7b25dd9ac9ec5438d119e5/Sources/XToolSupport/SDKBuilder.swift)

Private package checks and anonymous denial precede upload. Only ciphertext is published. The first `ingest` produces an immutable digest to qualify. Promotion to `sealed-ios-xctrunner` checks the expected current digest, retains the prior iOS-only version under `retained-ios-…`, and rechecks visibility and the final tag. GHCR tag assignment is non-atomic. Coordinate all writers to that tag through the workflow's concurrency group. The Ubuntu consumer must qualify and pin the intended digest explicitly.

## Disk budget

The cleanup targets Android, .NET, GHC/ghcup, CodeQL, unused Go/Ruby tool caches, Boost and Azure CLI. Root space before and after cleanup is logged in bytes. The **25–30 GB** reclaim is a planning estimate. Starting from GitHub's published **14 GB** standard-runner storage figure, the arithmetic gives **39–44 GB** before tool setup, or about **36.32–40.98 GiB**. The actual filesystem observations control admission. The 14 GB and the reclaim estimate use decimal GB. The job provisions private scratch on a distinct `/mnt` filesystem if one is available and fits the branch below. A same-filesystem `/mnt` contributes zero capacity. [GitHub-hosted runner specifications](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)

| Budget term | Exact bound | Enforcement |
|---|---:|---|
| Original XIP | 17,179,869,184 B (16 GiB) | curl max file size on Ubuntu 24.04 or streamed file size limit, followed by a size check. Ciphertext input is streamed. |
| Selected tree including resource package | 17,179,869,184 B (16 GiB) | Before writing, count unique regular payloads, selected symlink payloads and 8,192 B per selected entry for block and metadata overhead. Check allocated bytes after extraction. |
| Compressed SDK tar plus resource package | ≤ 10,000,000,000 B (~9.31 GiB) | Subtract the existing package size from the output limit for the compressed tar. Move the package within the root filesystem to avoid a duplicate. |
| Encrypted layer | < 10,000,000,000 B (~9.31 GiB) | Stream ZIP into age with a file size limit and verify the final OCI layer size. ZIP and age overhead must fit inside the limit. |
| Reserve on each volume used for bulk bytes | 2,147,483,648 B (2 GiB) | Admission uses free bytes after tool setup. This reserve covers inventories, metadata, logs and runner headroom. |

| Phase | Peak bulk files | Maximum accounted bulk bytes |
|---|---|---:|
| Acquire and verify | XIP | 17,179,869,184 |
| Extract | XIP + selected tree | 34,359,738,368 |
| Archive | selected tree including package + compressed SDK tar | ≤ 27,179,869,184 |
| Seal | compressed SDK archive + package + ciphertext | < 20,000,000,000 |
| Publish | ciphertext | < 10,000,000,000 |

The root-only admission threshold is **36,507,222,016 B (34 GiB)** from the extraction overlap plus reserve. If distinct `/mnt` has at least **19,327,352,832 B (18 GiB)** free, the XIP lives there and root needs **29,327,352,832 B (~27.31 GiB)** for the archive-phase upper bound plus reserve. With a distinct `/mnt` between **12,147,483,648 B** and **19,327,352,831 B**, the encrypted layer goes there and root still needs **34 GiB** for extraction. From **3,221,225,472 B (3 GiB)** up to the layer threshold, only the job's general temporary directory goes there. Both scratch locations have exit cleanup. Root and alternate-volume availability is logged at the phase boundaries, along with XIP, selection, archive and ciphertext sizes. These are sizing caps and phase measurements. Actual peak, reclaim, `/mnt` capacity and wall time for this release are unmeasured.

## Actions acceptance

1. Use `.github/workflows/linux-native-xcode-store.yml`, which calls `scripts/setup/linux-native-xcode-ingest.sh`. Dispatch `ingest` in the protected qualification environment with the authorized XIP and independent hash.
2. Observe the disk measurement lines across cleanup, extraction, archiving and sealing on the standard runner. Verify the signed package checks, both SDK aliases, hardlinks and Mach-O slices. Independently check the immutable private candidate's inner hashes and contents.
3. Use the candidate on standard Ubuntu for the relevant Linux build, `x86sim ctl xip applesim`, and a Linux-built XCTest fixture. Record consumer paths and peak disk when receiving, decrypting and unpacking the archive. Test consumer support files explicitly. Keep the existing full digest available for older consumers.
4. Promote the accepted iOS-only digest. Compare cold Linux to the recorded **91 s end-to-end / 79 s macOS job / 68 s preparation** cold seed and **10 s end-to-end / 7 s Ubuntu job / 2 s check** warm ensure. The cold seed called macOS. The warm ensure skipped it. [Cold seed 47539808916](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47539808916) · [Warm ensure 47540319175](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47540319175)

This scratch change received syntax validation only. No workflow dispatch, repository edit, upload, local build or local test was performed.

## Warm-store cleanup proof

Run `warm-xcode-store-security.yml` on standard GitHub-hosted `ubuntu-24.04`. It seeds a known synthetic ZIP in a loopback TLS registry and asserts authenticated digest access and HTTP 401 for the same manifest without credentials. The ordinary, failure and SIGTERM cases all receive the original immutable pin. The follow-up Actions step checks the expected exit statuses, verifies that the receive staging is gone, and deletes the remaining cross-step installed files and incomplete installs from the caller-owned manifest. It then checks that the retained ciphertext store and a synthetic AppImage cache sentinel have identical file hashes.

The proof stages an age ciphertext for both readers, checks independent old and new reads, and promotes a new-reader-only digest. It requires the old reader to fail on that digest and reopens the old and overlap digests after cutover. Corrupt ciphertext and a wrong ZIP SHA-256 both have to fail before a decrypted ZIP becomes visible. The workflow logs only timings, immutable synthetic digests and verdicts.

For a reusable Ubuntu consumer, create a private directory under `RUNNER_TEMP` and register each disposable direct child before creating it. Pass the same manifest root to an `EXIT` trap and an `if: always()` step. Keep cache and ciphertext directories outside the manifest's registered paths. UITA uses the manifest for AppImage download staging and component receive staging. Its existing finalizer owns the installed runtime under `/mnt/x86sim`.

The signal case injects SIGTERM at a deterministic consumer checkpoint. Its receipt covers graceful process termination and Actions finalization. Runner loss and forced kills can prevent finalization. Compare the synthetic warm receive and rotation timings with the historical figures above while accounting for the different payload sizes and stages. Protected GHCR publication and rotation, and authorized cold ingest, have their own acceptance runs.
