# Technical qualification roadmap

| Wave | Required outcome | Technical prerequisite |
| --- | --- | --- |
| 0 | Pin upstream revisions, isolate synthetic fixtures, and track reproducible CI evidence | Repository access |
| 1 | Verify Ubuntu runner constraints, exercise each tool independently, and boot and run an iOS fixture when the required runtime is available for that runner | iOS 27.2 runtime and Xcode 27.2 simulator components |
| 2 | Compile original Kotlin and Compose source, inspect final framework output, and verify visible rendering | Working compiler, SDK and runtime for the tested target |
| 3 | Verify native accessibility, UI interactions, XCTest and ui-test-actions | Reproducible app launch and test backend |
| 4 | Measure one- and two-device usage, then expand progressively to larger counts and test peer flows | Resource headroom and repeatable isolation |
| 5 | Reserved for the deferred production phase | Outside the active scope |
| 6 | Run correctness-matched macOS ARM64 and Ubuntu benchmarks where both configurations can execute the workload | Matching artifacts, runtime and assertions |
| 7 | Publish results, errors, limitations and reproducible evidence | Reviewed run artifacts |

Formal licensing, commercial assessment, and adoption decisions belong to a separate later phase. Apple SDK and simulator-runtime rows record the specific input restriction where it applies. Independent experiments continue in standard hosted GitHub Actions with synthetic source and data.

[Milestones](https://github.com/ios-linux/ios-linux-qualification/milestones) · [Requirements](REQUIREMENTS_TRACEABILITY.csv)

The component-based Xcode 27.2 route uses the hosted macOS ARM64 `xcode-27` image to encrypt selected Apple inputs and stage them in a private registry. Standard Ubuntu verifies and decrypts the signed input with a one-use Actions secret. Ubuntu retrieves the simulator runtime from Apple. [Acquisition and evidence](reports/research/xcode-input.md)

Ubuntu built and ran original SwiftUI and Compose applications through the separate xtool, x86Sim and xcross paths. The patched ui-test-actions verified synchronized native taps and screenshots on twelve standard Ubuntu runners and isolated native interactions in six guests on one runner. A single software-composited guest retained native state for 30 minutes. [Current status](STATUS.md) · [Device capacity](reports/performance/simulator-fanout.md)

The xcross appearance workload passed on runner Mesa. Both precompiled Kotlin framework paths built an original Swift host on Ubuntu and verified Compose rendering and native input. The original Ubuntu XCUITest source build, native screenshot attachment, Kotlin and Compose tests, and default Swift Build workspace passed. The unchanged official x86Sim Action passed cold preparation and native input on standard Ubuntu with system Darling and the recorded 8× load configuration. A separate bounded-wait run passed at the normal 2× limit. Six iOS apps exchanged TCP frames across two standard runners. Native Multipeer discovery timed out on Ubuntu. The matched XCUITest plan verified configuration selection and retry. Interrupted runtime fetch and automation-server recovery passed on Ubuntu. Remaining active experiments cover original Compose switch interaction, focused secure-field classification and matched Metal compute. [Section checklist](QUALIFICATION_CHECKPOINT.md) · [Runtime benchmarks](reports/performance/ios-27-2-runtime.md) · [Cost and capacity](reports/cost/initial.md)

## Graphics delivery and next experiments

The same-binary UIKit, SwiftUI and Compose graphics recordings passed on Ubuntu x86-64 and macOS ARM64. Ubuntu used a fast, reduced-resolution framebuffer. The hosted results distinguish app callbacks, Linux compositor sequences and encoded presentation timestamps. Metal-disabled Compose failed. Both hosts have injected-input evidence with explicit timing limits. [Graphics benchmarks and recordings](reports/performance/continuous-graphics.md)

1. Repeat the validated profile with native accessibility stage timing and a 30-minute Compose workload. Preserve every attempt and collect renderer faults, CPU, memory and exact UI state.
2. Trace local, remote and Apple UI activity through dispatch, visible response and native verification. Use this to resolve the earlier 9.551-second remote sample before proposing broad automation migration.
3. Resolve native discovery and integrate the Linux backend upstream. Complete secure-field classification and the remaining toolchain coverage against acceptance criteria.
4. Reassess production workloads, device deployment and release paths when separately authorized. [Handoff and dependency-aware acceptance criteria](HANDOFF.md)
