# Architecture

Each workflow runs on a clean GitHub-hosted runner. Repository fixtures and diagnostic scripts produce small evidence bundles in the runner temporary directory. Jobs publish allowlisted evidence from those directories. Workload tokens have read access. The isolated private handoff publisher and cleanup jobs receive package write permission.

- **SDK-free control** compiles one source into device ARM64, simulator ARM64 and simulator x86-64 object files and asserts the Mach-O headers. It tests a compilation stage with no SDK input.
- **Official macOS reference** compiles the original SwiftUI source with the runner's iPhoneSimulator SDK. An app-side marker verifies SwiftUI view task execution after application launch. The screenshot is captured from the synthetic fixture.
- **Independent tool paths** keep xtool, x86Sim's development toolchain, x86Sim's runtime and xcross attributable to their own pinned dependency chains. [Upstream architecture findings](reports/research/upstream-pins.md)
- **Hybrid paths** measure macOS-built iOS applications and precompiled frameworks consumed on Ubuntu. Each result identifies every host that produced an application-specific artifact.
- **Private paths** require separate approval and infrastructure before they can use production code, signing credentials or devices. The public repository can record sanitized results.

Target triples and SDK platforms are explicit. The comparison boundary includes dependency acquisition, compilation, packaging, execution and verification.

The Kotlin workflow distinguishes an original-source Ubuntu build with xcross, an original-source Ubuntu build with x86Sim's development tooling, a hosted macOS-built application tested in x86Sim, and a hosted macOS-built framework linked by Swift on Ubuntu. The evidence records compilation hosts and the Apple input handoffs for each configuration. [Kotlin and Compose results](reports/research/kotlin-compose.md)

[Workflow and dependency diagram](reports/compatibility/workflow-configurations.md#reproduce-the-dependency-boundary)

## Build paths and pinned dependencies

| Tool | Role and inputs | Build and execution boundary |
| --- | --- | --- |
| xtool 1.24.0 | Swift packages and Xcode project parsing. The release manifest declares xtool-core, XcodeProj, the Apple Xcode project-format package, zsign and SwiftyMobileDevice. Its SDK importer lays out separate device and Simulator sysroots. | Ubuntu used the staged iOS 27.2 SDK to build and link an original arm64 Simulator app. x86Sim separately installed and executed it. Stable xtool wrote SDK 17.0 to the Mach-O load command in the HTTPS fixture. An isolated 2.0.0-beta.2 build emitted SDK 27.2. Signing, provisioning and device deployment are different paths. [Pinned manifest](https://github.com/xtool-org/xtool/blob/70e1568fdfcb20b560774057cd783f02361293b9/Package.swift) · [SDK importer](https://github.com/xtool-org/xtool/blob/70e1568fdfcb20b560774057cd783f02361293b9/Sources/XToolSupport/SDKBuilder.swift) · [Observed linker behavior](reports/research/upstream-triage.md#compare-xtool-simulator-sdk-metadata-across-releases) |
| x86Sim v0.11.0 development tooling | `x86sim dev setup toolchain` configures Swift, Clang/LLVM tools and the imported Darwin SDK. SwiftPM, the Swift Build stand-in and the xcbuild fallback supply distinct build paths. The XCUITest runner template comes from the matching Xcode installation. | Ubuntu built original Swift, UIKit and Kotlin/Compose fixtures and native tests. The hosted XCUITest Swift Build succeeded after verifying Bubblewrap user namespaces. The earlier workspace completed through xcbuild. [Pinned build documentation](https://github.com/x86sim/x86sim/blob/fad3d771930c05f526d7c92d43740f1eb3d3cb24/docs/BUILDING-APPS.md) · [Ubuntu-built XCUITest](evidence/results/ubuntu-x86sim-source-xcuitest-build-and-execution.json) · [Ubuntu-built Kotlin executable](evidence/results/ubuntu-kotlin-native-and-compose-source-tests.json) |
| xcross v2.1.3 | Gradle compiles original Kotlin and resolves KLIBs. The Linux host uses the selected Kotlin/Native overlay, extracted Apple SDK, pinned LLVM and linker inputs. The stock Linux context returns an unsupported Compose Simulator capability. | The tested iPhone product and downstream-patched direct arm64 Simulator product passed on Ubuntu. Their source coverage included local and third-party C linkage and Objective-C interop consumed by a Swift host. The stock direct Simulator path and Linux ARM64 Compose support remain limited. [Pinned Linux context](https://github.com/arxdeus/xcross/blob/d618293e1ac349a82a0002ad67f31392f2980817/packages/xcross/lib/src/composition/host/linux_xcross_context.dart) · [Framework, cinterop and app evidence](reports/research/kotlin-compose.md) |

The Apple producer reads the preinstalled Xcode from an ephemeral standard macOS runner and verifies the signature on Apple's system-resources package. It publishes an encrypted archive by immutable digest to the private registry. Ubuntu checks the decrypted component hashes and assembles the SDK or simulator support. It retrieves iOS 27.2 from Apple's runtime catalogue, then builds or runs the fixture. Hybrid variants identify their Apple-built app or framework inputs. [Input path and cleanup](reports/research/xcode-input.md#encrypted-private-registry-handoff)

## x86Sim runtime and automation

```mermaid
flowchart LR
    Runtime[Apple arm64 Simulator runtime] --> Guest[Per-device Darling prefix]
    Launcher[x86Sim launcher and device scope] --> Guest
    Guest --> CPU[arm64 JIT or AOT on Linux x86-64]
    Guest --> AX[Native UIKit accessibility and input]
    Guest --> Frame[Framebuffer ring and Linux capture]
    Guest --> Metal[Simulator Metal through metalhostd]
    Metal --> Vulkan[mtlvk and Vulkan driver]
    AX --> Tools[x86Sim CLI and stdio MCP]
    Frame --> Tools
    Tools --> Driver[Authenticated ui-test-actions adapter]
```

| Boundary | Responsibility and observed constraint |
| --- | --- |
| Darling and translated CPU | The pinned Darling fork loads Mach-O, handles XNU calls and provides Mach IPC. The guest arm64 translator uses the pinned dynarmic fork. Translation and the selected AOT image are runner-side dependencies. The release used in the runtime tests targets Linux x86-64 and executes arm64 Simulator products. [Darling revision](https://github.com/x86sim/darling/tree/235d3e974c782a2970f71ca4416ca01f5e811d4d) · [dynarmic revision](https://github.com/x86sim/dynarmic/tree/4c0aa65e585cb94cef7cd0a0b77824dcd6a5256b) · [Pinned runtime architecture](https://github.com/x86sim/x86sim/blob/fad3d771930c05f526d7c92d43740f1eb3d3cb24/docs/ARCHITECTURE.md) |
| Device lifecycle and display | The launcher starts the guest and its system services in a separate scope. Its display helpers publish frame pixels to the ring. Boot traces preserve ring sequence and image state separately from the watchdog decision. Saved device restores preserve the app data layout and require a stopped device. The six-guest run cleared a device-tagged orphan before saving. [Watchdog and saved-state reproductions](reports/research/upstream-triage.md) · [Six-guest evidence](evidence/results/ubuntu-x86sim-six-guest-preinstalled-native-interaction.json) |
| Metal and software rendering | The Metal route passes commands from the guest to `mtlvk` and the pinned metal2vulkan fork. Standard Ubuntu used CPU Vulkan in the tested Compose configuration. A separate software compositor mode passed the bounded UIKit workload. Bundled lavapipe failed one Compose appearance workload and the runner Mesa retry passed it. [Metal backend](https://github.com/x86sim/x86sim/blob/fad3d771930c05f526d7c92d43740f1eb3d3cb24/docs/METAL.md) · [metal2vulkan revision](https://github.com/x86sim/metal2vulkan/tree/635a4c21ba7813998fc48027b9d60a13b98c8604) · [Compose renderer evidence](reports/research/kotlin-compose.md) |
| Accessibility, input and network | Native snapshots come from guest accessibility queries. The input helpers and Apple's SimulatorHID perform the touch action. The adapter scopes native metadata to allowlisted app nodes and protects configured secure fields. Peer TCP, private overlay traffic and native multicast discovery have distinct behavior in the observed topology. [Native AX transport](https://github.com/x86sim/x86sim/blob/fad3d771930c05f526d7c92d43740f1eb3d3cb24/docs/protocols/SIMAX.md) · [Adapter and evidence](integrations/ui-test-actions/README.md) · [Networking results](reports/performance/simulator-fanout.md) |
| XCTest and remote boundaries | Ubuntu uses the matching Apple test runner support to execute the original native tests. Build, `.xctestrun`, guest execution, JUnit and result bundles have separate checks. The SDK and runtime-support binaries stay inside the scoped job. The private remote adapter connects through an encrypted link and uses authenticated HTTPS. The x86Sim MCP check uses a child stdio process in the same hosted job. [XCTest evidence](evidence/results/ubuntu-x86sim-source-xcuitest-build-and-execution.json) · [Private transport test](evidence/results/ui-test-actions-x86sim-private-native-session.json) · [MCP protocol](https://github.com/x86sim/x86sim/blob/fad3d771930c05f526d7c92d43740f1eb3d3cb24/docs/AGENT-TOOLS.md#mcp-server) |
