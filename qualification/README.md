# iOS on Linux qualification

This project evaluates xtool, x86Sim and xcross independently for iOS builds, simulation and testing on standard GitHub Actions runners. Kotlin/Native, Compose Multiplatform and ui-test-actions are first-class workstreams.

[Consolidated engineering report](reports/consolidated-qualification.md) · [Executive summary](reports/executive-summary.md) · [Current status](STATUS.md) · [GitHub Actions](https://github.com/ios-linux/ios-linux-qualification/actions) · [Requirements](REQUIREMENTS_TRACEABILITY.csv) · [Evidence index](EVIDENCE_INDEX.json) · [Issues](https://github.com/ios-linux/ios-linux-qualification/issues)

[Engineering handoff](HANDOFF.md) · [Matched graphics benchmarks and continuous recordings](reports/performance/continuous-graphics.md)

Ubuntu built and ran the original UIKit and SwiftUI fixtures using privately staged Xcode 27.2 components. It also built the original Kotlin and Compose app with xcross's SwiftUI scene host, converted the iPhone app with x86Sim, and verified rendering and native input on iOS 27.2. The [compatibility matrix](reports/compatibility/initial.md) records which paths passed and what each one needs from macOS.

The public workflows build synthetic iOS code on Ubuntu and run the macOS ARM64 reference. A short hosted macOS job prepares selected Xcode 27.2 files for private transfer. Ubuntu fetches the iOS 27.2 runtime directly from Apple. [Input acquisition](reports/research/xcode-input.md)

Start with [Reproducibility](REPRODUCIBILITY.md). See the [architecture and upstream paths](ARCHITECTURE.md), [benchmark methodology](BENCHMARK_METHODOLOGY.md), and [wave plan](ROADMAP.md).

[Workflow comparison](reports/compatibility/workflow-configurations.md) · [Technical acceptance criteria](reports/compatibility/decision-gates.md) · [Security findings](reports/security/initial.md) · [Runner capacity](reports/cost/initial.md) · [Engineering self-review](reports/engineering-review/initial.md) · [Upstream maintenance](reports/research/maintainability.md)

The active scope is technical feasibility on standard GitHub-hosted runners. Formal production-readiness and licensing assessment is deferred.
