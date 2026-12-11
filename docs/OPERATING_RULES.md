# Operating Rules & Engineering Playbook

This document captures the exact engineering, CI, codegen, and safety protocols established across Investigations 160–176 (Waves A–L) so any engineer or AI agent can operate at peak velocity with zero regressions.

---

## 1. Free GitHub Actions Runner Policy

- Every build, test, OCI publication, compatibility run, and performance benchmark runs on free standard GitHub-hosted Ubuntu runners (`ubuntu-24.04` / `ubuntu-24.04-arm`, 4 vCPU / 16 GB RAM).
- Zero local/VPS compilation, `cargo test`, `cmake`, Docker, or simulator boots are permitted.
- `scripts/check-free-runner-policy.py` (and `ios-linux/ios-linux-qualification/scripts/validation/check-free-runner-policy.py`) validates every workflow YAML file to ensure no unapproved or paid/macOS runners slip in.

---

## 2. Three-Agent Continuous Pipeline

| Role | Ownership | Strict Boundaries |
|---|---|---|
| **Primary Engineering Agent** | Source edits, PR creation, CI fixes, merges, submodule bumps, final OCI promotion, handoffs | Keeps PRs small and testable; unwatch PRs before merging; verifies every optimization against existing code to avoid duplicate hooks |
| **Subagent 1 — Neon** | Deep quantitative root-cause analysis (`perf`, timestamped Gecko profiles, `resource-samples.json`, `mtlvk.log`, frame-interval histograms) & ranked wave blueprints | **Strictly read-only** outside RCA report directories; zero edits to `x86sim`/`dynarmic`/`metal2vulkan`/`darlingserver` |
| **Subagent 2 — Hydrogen** | Watching `x86sim-ci-image.yml` OCI builds, dispatching `2x` + `1x` `150s ABBA` paired benchmarks in parallel, downloading & extracting evidence, running sign-off suites | Uses `gh run watch --interval 30`; extracts zips in workspace scratch dir (never `/tmp`) with `< /dev/null`; reports complete structured metrics + `mtlvk.log` telemetry |

### Zero-Idle Overlapping Cadence
While **Hydrogen** benchmarks Wave `N` (`~30–38 min`), the **Primary Agent** implements and CI-verifies Wave `N+1` from **Neon's** latest blueprint. When Wave `N` finishes, **Neon** dissects Wave `N` while **Hydrogen** builds and benchmarks Wave `N+1`.

---

## 3. Paired `150s ABBA` Benchmarking Protocol

Every candidate performance wave is evaluated on `ios-linux/ios-linux-qualification` via `mtlvk-paired-ab.yml`:

- **Modes:** Always dispatch BOTH in parallel:
  - **`2x` Quality Mode (`804×1748` Retina):** `fidelity=fast`
  - **`1x` Fast CI Mode (`402×874`):** `fidelity=1x`
- **Mandatory Inputs:**
  - `arm_a_ref`: `ghcr.io/ios-linux/qualification-x86sim-ci@sha256:1457bbb9549608591e9bab14ad0a50cd7ab6f71f4e298c954d9ebb99b742afaf` (immutable PR #74 baseline `x86sim@1190fd96`)
  - `arm_b_ref`: Full `ghcr.io/ios-linux/qualification-x86sim-ci@sha256:<64-hex>` (NEVER bare `sha256:...` — `Validate inputs` fails with exit 2!)
  - `arm_b_direct_vkmtl`: **`backboardd,Qualification`** (**NEVER `all`** — `all` breaks system daemon Metal isolation and regresses stability!)
  - `mtlvk_diag`: `none`
  - `duration_sec`: `150`
  - `order`: `ABBA` (interleaves Arm A and Arm B on the exact same runner VM to cancel host turbo/noisy-neighbor variance)
- **Workload Integrity:**
  - NEVER modify `ComposeGraphicsProbe.kt`.
  - Keep the real iOS software keyboard (`InputUI` / `kbd`) active throughout the 150s typing bursts.
- **Evaluation Rules:**
  - **Primary Metric:** Matched-CPU **`B - A` paired delta** (`compose_clock_hz`, `simfb_hz`, `p50`/`p95`/`p99` ms, `host_cpu_busy_pct_median`, `compose_rss_mib_peak`).
  - GitHub-hosted `ubuntu-24.04` assigns 5 distinct CPU SKUs (`Intel Xeon 6975P-C`, `Intel Xeon 8573C`, `AMD EPYC 9V45`, `AMD EPYC 9V74`, `AMD EPYC 7763`). Raw `compose_clock_hz` varies by up to `10 Hz` across SKUs; always compare waves on the same CPU SKU or via normalized `B - A`.
  - **Strict `0`-Fault Gate:** Any candidate with `bad_simfb_frames > 0`, `black_simfb_frames > 0`, `corrupt_simfb_frames > 0`, `dmesg_renderer_faults > 0`, `renderer_log_faults > 0`, or `guest_crash_reports > 0` is rejected. *(Note: On saturated AMD EPYC 7763 runners, occasional `simfb_unobserved_sequences` with `bad=black=corrupt=0` was proven in Inv 175 to be harness `python3` ring-sampler starvation, not guest/renderer faults.)*

---

## 4. Codegen, AOT Cache & Submodule Rules

### 4.1 `kCodegenVersion` Bump Policy
- File: `ios-linux/x86sim/linux/arm64jit/jitcache.cpp` (`constexpr u64 kCodegenVersion = 0x...;`).
- **MUST bump `kCodegenVersion` by `+1`** whenever ANY change alters emitted x86-64 JIT code, `A64JitState` struct offsets, `FixedData` layout, `dynarmic` IR translation/emission, or `arm64jit` inline ObjC/SVC stubs.
- **NO bump needed** for changes strictly in `mtlvk`, `metal2vulkan`, `darlingserver`, `jetsam.rs`, `simshim.c`, or `launcher`.
- Always check `T_NEAR` on every Xbyak conditional jump (`jcc`) inside `dynarmic` emitters — short jumps (`T_AUTO`) silently overflow `rel8` (±127 bytes) when inline stubs or deferred checks grow, causing `wait home 600` boot failures (verified in Wave A Inv 165).

### 4.2 Deterministic Linux `libsimshim.dylib` Cross-Build
- `libsimshim.dylib` (`host/simshim/compat/simshim.c`, including `iosurf_shm` fast paths for `IOSurfaceClientRemoveValue`/`CopyValue`/etc.) is cross-compiled deterministically on Linux via `sim-sdk.py` and `ios-linux/ios-linux-qualification/.github/workflows/build-arm64-shim.yml` — zero macOS dependency.

### 4.3 Submodule Merge Hygiene
- Submodule dependency chain:
  - `ios-linux/dynarmic` (`x86sim` branch) → `x86sim/external/dynarmic`
  - `ios-linux/metal2vulkan` (`x86sim` branch) → `x86sim/external/metal2vulkan`
  - `ios-linux/darlingserver` (`x86sim-eeca5e9e` branch) → `ios-linux/darling` (`x86sim-eeca5e9e` branch, `src/external/darlingserver`) → `x86sim/external/darling`
- Always test submodule changes in a `x86sim` PR first (`build / appimage` + `rust-mtlvk-tests` + `rust-launcher-tests` + `web`), merge the submodule PR(s) into their tracking branch, re-pin the **exact merged commit SHA(s)** on the `x86sim` PR (GitHub `--rebase` / `--squash` changes commit SHAs!), verify green CI, and squash-merge the `x86sim` PR.

### 4.4 Fast Boot Smoke Check Rule
- When modifying boot-critical code (`dynarmic` dispatcher/patching/fastmem, `arm64jit` `FixedData`/AOT, `darlingserver` RPC protocol, `simshim.c` dyld/IOSurface shims), verify a clean `x86sim` boot-to-home before assuming a full ABBA suite will succeed; if BOTH Arm B legs fail `wait home 600` with `0` `mtlvk.sock` connections, immediately inspect `launcher-boot-device-a64-*.log` for Xbyak/SIGILL/SIGSEGV before retrying.

---

## 5. Sanitization, Security & CLI Hygiene

- **Zero Secrets / Private IDs:** Never commit tokens, private repo names/URLs, internal usernames, or Apple proprietary binaries (`Xcode.xip`, `.pkg`, iOS runtime `.dmg`, SDK headers) into any public repository.
- **Disk Hygiene (`/tmp` is small `tmpfs`):** Never extract AppImages or multi-MB CI artifact zips in `/tmp`. Use a workspace scratch directory, pass `< /dev/null` to `unzip`, and delete zip archives immediately after extraction.
- **PassKit Daemon Policy:** `passd` and `financed` remain paused by default on CI unless the app's entitlements require PassKit or the user enables `--passkit` / `X86SIM_ENABLE_PASSKIT=1` / `X86SIM_KEEP_DAEMONS`.
