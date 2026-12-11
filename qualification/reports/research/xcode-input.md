# Stable toolchains and Xcode 27.2 inputs

The first target is Xcode 27.2 (27B52), which includes the iOS 27.2 SDK and Swift 6.4. The iOS Simulator runtime is acquired separately. Apple's catalogue lists stable iOS 27.2 runtime build 24B8117, the default selected by x86Sim, at 8,321,588,736 bytes. [Apple Xcode requirements](https://developer.apple.com/xcode/system-requirements/) · [Apple simulator catalogue](https://devimages-cdn.apple.com/downloads/xcode/simulators/index2.dvtdownloadableindex)

| Tool | Selected stable release | Xcode input |
| --- | --- | --- |
| xtool | 1.24.0 | Its pinned installation guide names Xcode 27.1. Test 27.2 first and use 27.1 only if the 27.2 attempt identifies a version-specific failure. xtool 2.0.0-beta.2 is a prerelease. |
| x86Sim | v0.11.0 | The runtime download is separate. On standard Ubuntu the upstream setup check also requires SimulatorHID and CoreSimulatorBridge. The Linux extractor accepts the Apple-signed XcodeSystemResources.pkg directly. |
| xcross | v2.1.3 | The installer accepts Xcode.xip or an extracted Xcode.app input and assembles its SDK against the Swift toolchain selected on the runner. |

[xtool installation guide](https://github.com/xtool-org/xtool/blob/1.24.0/Documentation/xtool.docc/Installation-Linux.md) · [x86Sim release](https://github.com/x86sim/x86sim/releases/tag/v0.11.0) · [xcross prerequisites](https://github.com/arxdeus/xcross/tree/v2.1.3#requirements)

## Use installed Xcode 27.2 for component preparation

The standard GitHub-hosted macOS ARM64 `xcode-27` runner supplied Xcode 27.2 build 27B52 at `/Applications/Xcode_27.2.app`. Set `DEVELOPER_DIR` explicitly. One dispatch with the default selection reported Xcode 27.1. The selected 27.2 installation supplied the iPhoneOS, iPhoneSimulator and macOS 27.2 SDKs. [Generally available image](https://blog.github.com/changelog/2026-10-15-xcode-27-runner-image-generally-available/) · [Hosted image inventory](https://github.com/actions/runner-images/blob/main/images/macos/xcode-27-arm64-Readme.md) · [Component probe](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47259499769)

Two recent private staging jobs ended before a runner was assigned. Their check-run annotation was “The job was not acquired by Runner of type hosted even after multiple attempts.” A later staging job on the same label supplied the screenshot benchmark input successfully. Count these as hosted scheduling failures when measuring CI throughput. [Successful Ubuntu handoff](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47374467716)

Its Apple-signed `Contents/Resources/Packages/XcodeSystemResources.pkg` was 152,235,308 bytes. Packages expanded on macOS in 2.43 seconds in the recorded run. The iPhoneOS platform payload contained the following inputs. The public workflow uploaded their size and checksum metadata. [Metadata artifact](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47259499769/artifacts/15804529324)

| Input | Bytes |
| --- | ---: |
| `SimulatorHID.framework/SimulatorHID` | 171,200 |
| `CoreSimulatorBridge` | 397,312 |
| `com.apple.CoreSimulator.bridge.plist` | 811 |

For x86Sim, the signed package can be staged briefly in a private Actions workflow and processed on public Ubuntu with `x86sim-ctl xip applesim PACKAGE --out DIRECTORY`. The Linux receiver verified the package checksum and extracted the iPhoneOS components using x86Sim v0.10.2. The workflow deleted the transfer artifact after extraction. Ubuntu acquires the iOS 27.2 runtime separately from Apple. [Upstream package extractor](https://github.com/x86sim/x86sim/blob/e34c5084cc80b30a096ff6eee49d753b0868eb34/tools/launcher/core/src/bin/ctl_parts/xip.rs) · [First Ubuntu run](https://github.com/ios-linux/ios-linux-private-ci/actions/runs/47260205094) · [Public Ubuntu run](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47261773108)

For build tools, the macOS workflow stages selected SDK, Swift and platform resources in the layout expected by the pinned tools. It preserves symlinks in a 222,162,634-byte compressed tar archive. xtool uses its slim SDK installer, xcross uses its Xcode.app importer, and x86Sim's development setup uses its documented SDK source directory. macOS supplies the initial Apple inputs. SDK installation, builds and the simulator run on Ubuntu. [xtool installer](https://github.com/xtool-org/xtool/blob/1.24.0/Sources/XToolSupport/SDKCommand.swift) · [xcross installer](https://github.com/arxdeus/xcross/blob/v2.1.3/packages/xcross/lib/src/shared/cli/basic/sdk_command.dart) · [x86Sim developer setup](https://github.com/x86sim/omarchy-apple-dev/blob/6988930f1e318427edc92ac422da5eeffffc1159/install-toolchain.sh) · [Public Ubuntu SDK workflow](https://github.com/ios-linux/ios-linux-qualification/actions/workflows/linux-hosted-xcode-sdk.yml)

## Acquire the full Xcode 27.2 archive

1. Sign in to Apple Developer Downloads and select Xcode 27.2 (27B52). Obtain the complete signed XIP file named `Xcode_27.2.xip`. An anonymous request from the standard Ubuntu runner returned HTTP 302 to Apple's unauthorized page, so the exact archive length must be checked on the authenticated download page or by measuring the downloaded file. [Apple Developer Downloads](https://developer.apple.com/download/all/?q=Xcode%2027.2) · [Apple CDN archive](https://download.developer.apple.com/Developer_Tools/Xcode_27.2/Xcode_27.2.xip)
2. x86Sim documents `x86sim account download-xcode 27.2` as an alternative client for the same Apple download. It requires an Apple Account session created by signing in with two-factor authentication. Both xtool and xcross also accept an extracted Xcode.app input. The public runner has no authenticated Apple session configured. [x86Sim account and download commands](https://github.com/x86sim/x86sim/blob/e34c5084cc80b30a096ff6eee49d753b0868eb34/tools/launcher/core/src/bin/x86sim_parts/help.txt)
3. If an approved private storage location is already available, put the original XIP there and create a read-only, time-limited HTTPS URL valid through the CI download. In the qualification repository, open **Settings → Secrets and variables → Actions → New repository secret** and set `XCODE_XIP_URL` to that URL. Use a URL the hosted runner can fetch directly. The Apple sign-in page and its login-gated CDN URL alone do not provide that access. [Repository Actions secrets](https://github.com/ios-linux/ios-linux-qualification/settings/secrets/actions) · [GitHub secret instructions](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets)
4. The **Ubuntu xtool and xcross Apple SDK builds** workflow reads the secret only in the archive download step. It records the downloaded checksum. Its artifact upload is limited to experiment evidence. [Workflow](../../.github/workflows/linux-apple-sdk-builds.yml)

The x86Sim workflow can use the same secret to run the documented SDK preparation before device boot. Its download-only run succeeded in obtaining the runtime itself. [Runtime setup evidence](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47257106601)

The `ios-linux-component-staging` repository is private and runs only the short macOS preparation job. The public qualification workflow receives the GitHub-generated one-minute download URL as an Actions secret. On Ubuntu, the first step verifies the checksum and unpacks the component on the ephemeral runner. The dispatcher removes the secret and deletes the private artifact after the receiving jobs verify the download. Public run logs and evidence contain diagnostics and metadata. [Public SDK handoff test](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47261461788) · [GitHub artifact downloads](https://docs.github.com/en/rest/actions/artifacts#download-an-artifact)

| Private staging input | Private artifact | Ubuntu workflow |
| --- | --- | --- |
| `sdk` | `staged-sdk` | `linux-hosted-xcode-sdk.yml` with `XCODE_SDK_HANDOFF_URL` |
| `simulator` | `staged-simulator` | `linux-x86sim-runtime.yml` with `component_package=true` and `XCODE_SIMULATOR_HANDOFF_URL` |
| `simulator-sdk` | `staged-simulator-sdk` | Same runtime workflow plus `xtool_app=true` |
| `simulator-xcuitest` | `staged-simulator-xcuitest` | Same runtime workflow plus `hybrid_xcuitest=true`. Pass the pinned original fixture revision to the private staging workflow. |

The macOS simulator Compose build uses a separate reproducible route. Its job exports the original synthetic app executable and Info.plist. The Ubuntu job verifies their archive checksum before installation. Xcode SDKs, toolchain binaries and XCTest frameworks use only the private handoff. [Runtime workflow](../../.github/workflows/linux-x86sim-runtime.yml)

## Encrypted private registry handoff

The private repository returned a billing or spending-limit annotation before assigning a runner. The public qualification repository still scheduled standard hosted macOS and Ubuntu jobs. A synthetic transfer proved that a package in the GitHub Container registry was private, rejected an anonymous pull and was readable by the Ubuntu workflow's package token. GitHub currently provides Container registry storage and bandwidth free of charge. [Synthetic transfer](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47382802244) · [Registry permissions](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry) · [GitHub billing](https://docs.github.com/en/billing/concepts/product-billing/github-packages)

The `private-xcode-registry-handoff.yml` workflow accepts the public recipient from a new age identity. It stages signed simulator support and selected SDK inputs from the preinstalled Xcode on standard macOS. It encrypts the zip before uploading it to a new private package. The same package first receives a synthetic probe so the job can confirm its visibility and deny an anonymous pull. The workflow publishes the ciphertext's immutable digest and creates no public Actions artifacts. [Publisher](../../.github/workflows/private-xcode-registry-handoff.yml) · [Verified staging run](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47383468366)

Set `QUALIFICATION_COMPONENT_REGISTRY_REF` to the published digest reference and hand the private age identity to the qualification repository through the `QUALIFICATION_COMPONENT_AGE_IDENTITY` Actions secret. Dispatch `linux-x86sim-runtime.yml` on `main` with `component_package=registry`. The receiving step pulls with a read-only package token, decrypts on the runner and verifies both input checksums before the build. GitHub documents that forks of a public repository may have access to private packages granted to that repository. The package contains only encrypted input and the identity is scoped to the explicit receiving job. [Runtime workflow](../../.github/workflows/linux-x86sim-runtime.yml) · [Package permissions](https://docs.github.com/en/packages/managing-github-packages-using-github-actions-workflows/publishing-and-installing-a-package-with-github-actions)

Three Ubuntu jobs verified their receipts. The dispatcher then removed the temporary variable and secret and ran the publisher workflow with `operation=delete` and the exact producer run ID. The delete job removed that private package. [Handoff receipts](../../evidence/results/encrypted-private-xcode-registry-transfer.json) · [Cleanup run](https://github.com/ios-linux/ios-linux-qualification/actions/runs/47384129983)
