# iOS on Linux — Approved Engineering Mandate

**Status:** Active, Authorized, Mandatory Continuous Execution  
**Effective Date:** 2026-12-05  
**Maintained Repositories:**
- Primary build toolchain: `ios-linux/xtool`
- Primary Linux iOS simulator: `ios-linux/x86sim`
- Qualification, benchmarks, and CI orchestration: `ios-linux/ios-linux-qualification`
- Metal-to-Vulkan research/integration: `ios-linux/metal2vulkan`
- Primary UI automation framework: `ui-test-actions`

This document is the durable engineering mandate governing all primary-agent execution, Neon (root-cause investigation) and Sol 6.2 Extra High / Hydrogen (testing & CI) subagent work, and hourly watchdog enforcement until every item in **Section 20 (Definition of Done)** is verified complete or individually proven blocked by external access, physical hardware, credentials, or an explicit user decision.

---

## 1. Approved Architecture — Unified `ios-linux/xtool` Toolchain (Option A)

Our long-term primary iOS build tool is **`ios-linux/xtool`**. Integrate the necessary `xcross` capabilities directly into our maintained `ios-linux/xtool` fork.

`ios-linux/xtool` must support:
- Swift and Objective-C applications.
- Kotlin Multiplatform (KMP).
- Kotlin/Native.
- Compose Multiplatform.
- Gradle integration.
- Kotlin dependency and compiler caches.
- KLIB generation and linking.
- Apple C/Objective-C `cinterop`.
- Static and dynamic frameworks.
- **Original application Swift and Objective-C hosts** (never replace a production app's real Swift/Obj-C host with a generic generated host unless explicitly requested for an isolated synthetic experiment).
- Compose resources, native resources, and application assets.
- Correct `Info.plist` and unique framework `CFBundleIdentifier` values.
- Simulator application packaging (`.app`).
- Physical-device application packaging (`.app` / `.ipa`).
- Application signing, provisioning, IPA generation, and deployment.

Rules:
- Start with a focused architectural prototype and validate the design with **Astra 1 (6.2 High)**.
- Temporary transitional use of `xcross` as a framework producer during migration is allowed only if explicitly documented as transitional — never as permanent architecture.
- Eliminate the external `xcross` dependency and inline workflow YAML patches by implementing the required capabilities cleanly inside `ios-linux/xtool`.
- Preserve existing `xtool` functionality, upstream compatibility, licenses, attribution, modular architecture, and comprehensive regression tests.
- Production builds must preserve the application's actual entry point, initialization, native integrations, resources, and behavior.

---

## 2. Solve Kotlin/Native Apple `cinterop` on Linux

The Linux cinterop fixture matrix passed all six version/target cells (`47564165600`). All five production apps (Veyra, Parlor, NativeCmpKit, PassVault, KiraBot) produced original-host ARM64 simulator builds on Ubuntu with `public-tool-inputs-v2` cold→warm cache reuse verified (`47575073871` → `47577256501`). Production native dependency guest runtime acceptance remains required. [Wave 15C receipts](ENGINEERING_CHECKPOINT.md#source-to-receipt-ledger)

Investigate actual Kotlin/Native compiler and `cinterop` source code (never rely solely on docs or assumptions) and implement the required combination of:
- Linux Clang and Linux-compatible `libclang`.
- Authorized iOS SDK headers and Objective-C module maps.
- Kotlin/Native compiler overrides and Linux-compatible Apple toolchain wrappers.
- LLVM and `ld64.lld`, Apple target triples, and sysroot configuration.
- Linux-hosted KLIB binding generation and resolving `cinterop` host OS restrictions.
- Native static and dynamic library compilation.
- Swift runtime and compatibility library linking.

Requirements:
- Bypassing a host OS check alone is insufficient: verify generated bindings, generated code, ABI, linked binaries, and runtime behavior.
- Start with isolated C/Objective-C fixtures, then progressively qualify real production dependencies: `nskeyvalueobserving`, `UIKit`, `Foundation`, `WebKit`, `MapKit`, `Security`, `AVFoundation`, `CryptoKit` interop, `SQLCipher`, `SQLite3MultipleCiphers`, and any other native dependencies discovered in production apps.
- Integrate the validated solution into `ios-linux/xtool` or an appropriately maintained supporting component.
- Never fake missing symbols, suppress meaningful linker errors, or declare compilation successful when required native functionality was skipped.

---

## 3. Mandatory Execution Model — 2-Subagent Continuous Engineering Pipeline

*(Supersedes all prior subagent-count and role-allocation instructions, effective 2026-12-06.)*

Operate with **exactly two active subagents** alongside the Primary Agent (no nested subagents, no passive monitor rotation):

- **Primary Agent:**
  - Engineering implementation and architectural decisions across all repositories (`ios-linux/xtool`, `ios-linux/x86sim`, `ios-linux/metal2vulkan`, `ios-linux/ios-linux-qualification`, `ui-test-actions`).
  - Writing and reviewing code changes, security implications, compatibility, and regressions.
  - Fixing the exact root causes identified by **Neon** and integrating verified patches.
  - Continuing independent engineering work across the full project while CI runs — **never idle or passively waiting on CI**.

- **Subagent 1 — Neon (`antigravity_2` / `gemini-4-neon` / `thought_level: "high"`):**
  - Dedicated **root-cause investigation and engineering analysis** agent.
  - Traces failures deeply across application code, `ui-test-actions`, `x86Sim`, Darling, `Metal2Vulkan`, Mesa, `xtool`, and supporting layers to identify exact files, functions, lines, conditions, and execution paths.
  - Must provide for every significant failure: (1) exact failing operation, (2) responsible component, (3) complete causal execution path, (4) source-code locations, (5) supporting evidence/logs, (6) concrete proposed fix, and (7) targeted regression test.
  - **NEVER used as a passive CI monitor.** Speculative explanations (CPU contention, transient errors, arbitrary timeout bumps) are rejected without concrete evidence.
  - Immediately investigates the next independent problem while the Primary Agent implements the previous fix.

- **Subagent 2 — Sol 6.2 Extra High via `pro-ac` (`codex_fbd0c9e0-05ad-4877-8524-f65c4e562a9b` / `gpt-6.2-sol` / `reasoningEffort: "xhigh"`):**
  - Exclusive owner of **testing, qualification, benchmarking, and CI operations**.
  - Dispatches GitHub Actions workflows, monitors active runs, downloads/inspects artifacts, collects complete sanitized failure evidence, runs regression tests & controlled same-runner paired benchmarks, compares against previous builds, verifies fixes, maintains a live active/completed/failed/pending ledger, and reports actionable results immediately.
  - Must verify `pro-ac` + `gpt-6.2-sol` + `xhigh` is actually running; **never silently substitute**.
  - **Fallback Policy:** Stop using Sol/`pro-ac` immediately **only if it hits a rate limit / quota error**, switching to **Hydrogen** (`antigravity_2` / `gemini-4-hydrogen` / `thought_level: "high"`) with the exact same testing/CI responsibilities. If Sol hits any other non-rate-limit error (e.g., HTTP 400 / transient provider error), **retry/test Sol up to 3 times** before falling back to Hydrogen. **Never replace Sol with Neon.**

### Section 4 — Zero Reactive Waiting & Root-Cause Discipline
- **Continuous Overlapping Pipeline:** Sol/Hydrogen runs tests & collects failure evidence → Neon identifies exact root cause → Primary Agent implements & reviews fix → Sol/Hydrogen verifies via targeted & regression tests → Neon investigates the next independent problem while Primary Agent advances unrelated engineering objectives.
- **Stop Reactive Waiting:** Never stall behind active CI runs reporting "waiting reactively" or "standing by for wakeup." Continue independent work across `x86Sim` performance/graphics/boot/AX, `Metal2Vulkan`, `xtool` Option A / cinterop / IPA packaging, `ui-test-actions`, production apps, and CI efficiency.
- **No Blind Retries or Unchanged Dispatches:** Use small targeted verification workflows before expensive full suites; never bump timeouts or re-dispatch unchanged failing workloads without a specific diagnostic or verification objective.
- **Hourly Watchdog Enforcement:** `scheduled-task:4f7b3f44-2f65-446a-b557-039931a38779` (enabled, `everyMs: 3600000`) inspects actual agent activity and engineering progress hourly and enforces this exact 2-subagent model and continuous execution discipline. Never pause or delete it without explicit user authorization.

---

## 5. Mandatory Use of `ui-test-actions`

- **`ui-test-actions` is the primary UI automation and functional qualification framework across all production applications.**
- Do NOT default to custom Python or raw `x86sim` CLI scripts for application qualification.
- A custom script or direct `x86sim` command is acceptable ONLY for: low-level simulator diagnostics, measuring a specific internal performance stage, isolating an `x86Sim` defect, testing functionality not yet exposed by `ui-test-actions`, or establishing an independent reference result.
- Every exception must document: why `ui-test-actions` could not perform the operation, why the alternative is necessary, what functionality is missing, and whether it should be implemented in `ui-test-actions`.
- When a limitation, bug, or missing capability in `ui-test-actions` is found, file a detailed issue in the `ui-test-actions` repository with reproduction steps, expected vs actual behavior, logs, and evidence — never silently work around library defects with custom scripts.
- Final production acceptance suites MUST use the maintained `ui-test-actions` integration.

---

## 6. Migrate Unnecessary macOS Workflows to Ubuntu Immediately

Convert every workflow that does not genuinely require macOS to standard GitHub-hosted Ubuntu (`ubuntu-24.04` / `ubuntu-24.04-arm`):
- `x86sim-capabilities-qualify.yml`
- `compose-soak-30m.yml`
- `mtlvk-paired-ab.yml`
- `linux-x86sim-runtime.yml`
- Synthetic Swift and Compose application builds, graphics/performance fixture builds, and all other workflows identified in the macOS dependency audit.

Rules:
- Use maintained `ios-linux/xtool` wherever required capabilities exist.
- macOS reference benchmarks may remain explicitly optional (`workflow_dispatch` opt-in), never required for normal Linux qualification.
- Measure workflow duration and resource consumption before and after migration.

---

## 7–12. Comprehensive Production Application Qualification

All pinned commits below are verified targets (update only when justified and documented):
- **Parlor** (`parlor-game/parlor` @ `719926cb872267b2f7be3c07d2da12114bef465f`, `me.parlor.ios.debug`):
  - Capture & symbolicate the exact pure-Ubuntu `SIGTRAP` (proven root cause, no guessing).
  - Compile original Swift `iosApp` host, package actual Compose & native resources, fix framework `CFBundleIdentifier` & Swift runtime/compat links in `xtool`, eliminate inline YAML workarounds, verify bundle/install/launch/stability.
  - Comprehensively test **all 6 games** via `ui-test-actions`: **Mafia, Last Light, Whodunit, Word Impostor, Egyptian Dominoes, Ghamza** — full gameplay, supported player counts, room creation, discovery, joining, approval, state sync, turns, completion, disconnect/reconnect, recovery, repeated sessions.
  - Multi-simulator multiplayer across **2, 3, 4, and 6 devices** (same-runner and distributed-runner), plus investigate higher device counts.
- **Veyra** (`Apdelrahman1911/veyra` @ `6d0e26f47befb14a035cfa8bd6e6020369c63808`, `dev.veyra.app`):
  - Complete Linux-build-to-Linux-runtime pipeline as primary qualification path (macOS optional reference).
  - Verify original host, resources/framework packaging, install/launch, Room/SQLite CRUD & recovery, **audio playback, video playback, seeking, pause/resume, background playback, native media integration, playback interruptions, network interruptions & recovery, restart persistence** using synthetic/authorized media fixtures hosted inside GitHub Actions. Never confuse playlist persistence with media playback qualification.
- **NativeCmpKit** (`NativeCmpKit/NativeCmpKit` @ `8e12f50ca9902290c211dd0908575dfc9bb5ac34`, `io.github.apdelrahman1911.nativecmpkit.sample`):
  - Resolve Linux Apple `cinterop` blocker and build entirely on Ubuntu.
  - Build comprehensive `ui-test-actions` suite covering the **full supported Showcase inventory** (Compose components, UIKit controls, SwiftUI interop, text input, native sheets, dialogs, alerts, pickers, navigation, Maps, WebView, JS execution, media, animations, permissions, file handling, share, accessibility, all variants). Record supported behavior, outcome, screenshots, exact failure evidence. Fix root defects — never disable supported components for green tests.
- **PassVault** (`Apdelrahman1911/passvault` @ `78fd0144ea9b73001c2f23109f682447f0408b38`, `com.passvault.ios.debug`):
  - Resolve Linux `cinterop` and SQLCipher build blockers; fix onboarding/keyboard-dismiss interaction.
  - Comprehensively test via `ui-test-actions`: master password create/confirm, encrypted vault creation, SQLCipher operations, credential CRUD, secure-field redaction, lock/unlock, wrong password, Keychain integration, simulator biometric behavior (accurately documenting simulator vs physical-device distinctions), import/export, backup/recovery, restart persistence, app upgrade & data preservation, security-sensitive error handling. Never weaken security.
- **KiraBot** (`kira-bots/kirabot` @ `ce0b2cd2f69efad4aed53ba64cd792ac94e72978`, `dev.kira.app`):
  - Resolve Kotlin/Native, Apple `cinterop`, and SQLite3MultipleCiphers build blockers; fix actual `x86Sim` Keychain/`securityd` failure.
  - Comprehensively qualify via `ui-test-actions` + controlled deterministic mock servers/fixtures (no exposed keys or paid external APIs): chats, message send, streaming responses, networking, provider integrations, local encrypted storage, Memory, Agents, voice messages, audio recording/playback, live voice where supported, settings, theme persistence, restart & recovery, native iOS integrations.
- **POS** (`ukkera/kmp-apps`, `apps/pos` — Private):
  - Keep on roadmap. NEVER expose private source in public repos, workflows, caches, artifacts, or logs. If private GitHub Actions authorization is genuinely required, document the exact requirement for the user and continue all unrelated work.

---

## 13. Fix Remaining `x86Sim` Platform Defects

- **Graphics & Mesa:** Resolve BOTH Ubuntu System Mesa `25.2.8` `llvmpipe` NULL-dereference crashes AND bundled Mesa `26.2.5` Compose warmup stalls. Investigate Mesa/LLVM diffs, Vulkan/lavapipe/llvmpipe, Metal2Vulkan sync, descriptor lifetime/retirement, queue stalls, render passes, texture/attachment copying, shader execution, frame pacing, thread scheduling, CPU/memory. Use controlled, repeated, CPU-model-matched comparisons. Build a maintained custom Mesa variant if evidence justifies it. Goal: nonblank rendering + 0 faults + reliable Compose startup + long-running stability + improved pacing + FPS optimized toward 60 FPS on free GitHub-hosted runners + lower resource usage. Never misreport Compose callbacks, compositor publications, or video FPS as unique visible frames.
- **Keychain & `securityd`:** Investigate and fix the root cause of iOS Keychain unavailable/locked errors in `x86Sim`. Validate real secure storage, access groups, entitlements, persistence, and error behavior — never replace with insecure fallbacks.
- **Networking & MultipeerConnectivity:** Fix cross-runner `MCSession` ICE routing over WireGuard (`IFF_POINTOPOINT`). Qualify Bonjour, mDNS, TXT record updates, `NWBrowser`, `NSNetService`, encrypted `MultipeerConnectivity`, same-host & cross-runner communication, reconnect/recovery, and real app multiplayer. Distinguish discovery from data exchange and stable encrypted sessions.

---

## 14. Comprehensive Stability and Performance Qualification

Expand beyond short tests to include:
- **100 and 1,000 consecutive remote UI actions.**
- Repeated native accessibility extraction, native & remote interaction latency, cold & warm simulator startup.
- Long-running active Compose workloads (**>=30-minute single-device** stability + long-running **3-device and 6-device** simultaneous operation, plus higher counts where feasible).
- Memory growth, CPU consumption, renderer fault detection, frame intervals, frame pacing, actual visible frame changes, crash recovery, networking recovery, repeated app launches/restarts, production app workloads.
- Always record `p50`, `p95`, `p99`, `max`, sample counts, and failure rates. Never treat isolated samples as production proof.

---

## 15. Eliminate Remaining macOS Dependencies & Persistent Versioned Encrypted Component Store

### Persistent Versioned Encrypted Private Component Store (Mandatory Optimization)
STOP deleting reusable encrypted private GHCR Xcode SDK / simulator component packages and their access configuration after each wave!
- Reuse unchanged authorized Xcode SDK and simulator components across workflows.
- Key components by exact **Xcode version, build number (e.g. `27.2-27B52`), architecture, and SHA-256 digest**.
- Avoid starting macOS (`xcode-27`) runners whenever verified components already exist in the private store.
- Enforce strict private-only access controls (verify `visibility == private` and anonymous denial), SHA-256 integrity verification, credential rotation support, and retention policies.
- **ALWAYS delete decrypted temporary SDK material from runners after job execution.**
- Never expose proprietary Apple components or credentials in public packages, caches, artifacts, repositories, or logs.
- Do not delete reusable encrypted infrastructure merely because a wave completed.
- Keep the existing cached `x86Sim` AppImage (`ghcr.io/ios-linux/qualification-x86sim-ci:main`) intact.
- Measure component preparation time **before and after** this optimization.

### Full macOS Elimination
- Continue investigating Linux-native preparation of authorized Xcode SDK inputs (`Xcode.xip` extraction, `XcodeSystemResources.pkg`, simulator runtimes, Swift/LLVM/Kotlin-Native toolchains).
- Separate one-time infrastructure prep from recurring application CI.
- Maintain a live **macOS Dependency Inventory** (in `ENGINEERING_CHECKPOINT.md` / `STATUS.md`) showing removed vs remaining dependencies and exact reasons. If acquiring an authorized Apple input requires user assistance, state exact file, version, and access method while continuing all unrelated work.

---

## 16. Qualify IPA, Signing, Physical iPhone Deployment, and Release

Use maintained `ios-linux/xtool` as primary implementation to investigate and qualify on GitHub Actions:
- ARM64 physical-device targets, Release compilation, IPA packaging, Mach-O signing, signing certificates, entitlements, provisioning profiles, framework signing, bundle validation, physical iPhone install, App Store Connect upload, TestFlight feasibility, release workflow compatibility.
- Start with synthetic signing fixtures and locally reproducible contracts on GitHub Actions.
- Distinguish simulator signing from physical-device signing and App Store distribution. Never assume feasibility from code existence alone; never publish real releases without authorization; preserve hardware/Apple-Developer-credential blockers individually while finishing everything else.

---

## 17 & 18. CI Optimization & Mandatory GitHub Actions Only Policy

- Optimize every workflow: component-level caching, verified prebuilt toolchains, incremental compilation, Kotlin/Native & Gradle caches, immutable digests, reusable workflows, path filtering, parallel jobs, cached `x86Sim` AppImage. Measure per-stage & total wall-clock duration without sacrificing correctness, security, or coverage.
- **STRICT GITHUB ACTIONS ONLY POLICY:** All compilation, builds, tests, simulators, emulators, benchmarks, profiling, and qualification MUST run exclusively on standard free GitHub-hosted Actions runners. Local machine is strictly for source inspection, editing, log/evidence review, git operations, and GitHub management. Zero local builds/tests/simulators/containers/VMs. Zero self-hosted runners. Zero paid infrastructure without explicit authorization. Every Astra and Sol subagent must explicitly receive and obey these restrictions.

---

## 19. Hourly Watchdog Policy

`scheduled-task:4f7b3f44-2f65-446a-b557-039931a38779` MUST remain enabled on an hourly schedule (`everyMs: 3600000`) and enforce this document on every invocation. Never pause or delete it without explicit user authorization.

---

## 20. Definition of Done

The project MUST NOT be declared complete until ALL of the following are satisfied:
1. Approved unified `ios-linux/xtool` (Option A) architecture is implemented and qualified.
2. Linux-hosted Kotlin/Native and Apple `cinterop` are comprehensively solved.
3. Every technically removable recurring macOS dependency is removed, and the persistent encrypted private component store is active and measured.
4. Production applications build on Ubuntu wherever technically achievable.
5. Actual Ubuntu-built applications install and run stably on `x86Sim`.
6. All major supported features of Parlor, Veyra, NativeCmpKit, PassVault, and KiraBot (plus authorized POS work) pass comprehensive `ui-test-actions` qualification.
7. Simulator graphics (Mesa/Metal2Vulkan), accessibility, networking/MultipeerConnectivity, and Keychain/`securityd` defects are resolved.
8. Performance (toward 60 FPS) and long-running single/multi-device stability (100/1,000 actions, >=30 min single-device, 3/6+ multi-device) are comprehensively measured.
9. IPA, signing, physical-device deployment, and release feasibility are qualified as far as authorized inputs permit.
10. Every remaining genuine blocker is individually documented with evidence.
11. All maintained repositories have appropriate CI, regression tests, documentation, and upstream maintenance.
