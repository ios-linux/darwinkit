# Current State Manifest (Post-Wave L → Wave O/P Monorepo State)

**Snapshot Updated:** 2027-01-02
**Pipeline Status:** Unified `ios-linux/darwinkit` monorepo (`v1.2.6` baseline, `kCodegenVersion=0x60`) advancing through Waves **O0–P** hardening, boot acceleration (`E8`), release diet (`E18`), and **Wave M / 0x61** continuation (see [`docs/NEXT_WAVES_ROADMAP.md`](NEXT_WAVES_ROADMAP.md) and [`docs/CODE_SIGNING_POLICY.md`](CODE_SIGNING_POLICY.md)).

---

## 1. Authoritative OCI Digests & Codegen State

| Artifact | Full OCI Reference / Value | Notes |
|---|---|---|
| **Public unified `darwinkit` Release** | `https://github.com/ios-linux/darwinkit/releases/tag/v1.2.6` | Dual-OS official release (`ubuntu-24.04` + `windows-2025`): `darwinkit-1.2.6-x86_64.AppImage` (`SHA-256: 51436637dd8a847eedb2cfaa566b9da6fa26f3648dd79321f8affd10b47c3523`), `darwinkit-1.2.6-windows-x86_64.zip` (`SHA-256: 285e94a1d42b5b86432e6c4a85a79fb3d96ed034b064265febcc44467547ace5`), and `darwinkit-simrootfs-1.2.6-x86_64.tar.zst` (`SHA-256: afbe6e15229956372f033dac0898a843beed0c8cefb52a9c1f73b67d9a3e8d27`); pinned by `actions/setup-toolchain` |
| **Final Golden `x86sim` OCI** | `ghcr.io/ios-linux/qualification-x86sim-ci@sha256:1fc9eeb9c36081adb191e9e7a7c3e3df074e0e00a87d2578eb0e470536606481` | `ios-linux/x86sim@1938d6aa55` (Wave L.3, `x86sim-0.11.0-279-g1938d6aa-x86_64.AppImage`, `kCodegenVersion=0x5f`, fixes #13 boot memory spike, #14 `-showBuildSettings` SDK identity, & #15 OpenStep/`.strings` in `plutil`/`PlistBuddy`) |
| **Public `x86sim` Release Mirror** | `https://github.com/ios-linux/ios-on-linux/releases/tag/v0.11.0-wave-l.3` | Bit-identical Wave L.3 AppImage (`SHA-256: f367ba354f276716f21f2559b3674176104b773133eda95317026f0c9803e46b`, zero auth) |
| **Wave L `x86sim` OCI** | `ghcr.io/ios-linux/qualification-x86sim-ci@sha256:e5ad82fb4cb9fc2ec5fb0f26abd973b13f8799fe80687cfc8028b07e919a1fec` | `x86sim@93913fcabd`, `darling@765b4147ca`, `darlingserver@188d2c7fd2`, `kCodegenVersion=0x5f` |
| **Wave K `x86sim` OCI** | `ghcr.io/ios-linux/qualification-x86sim-ci@sha256:de072623736a3fee90d32678097d0085e372359f9163b9e4b1ef71ab89e7089b` | `x86sim@3153499ce1`, `dynarmic@f0f9f366`, `metal2vulkan@2f15cd996`, `kCodegenVersion=0x5f` |
| **Wave I+J `x86sim` OCI** | `ghcr.io/ios-linux/qualification-x86sim-ci@sha256:c8ea258712222976de170ec4b4d6dc7bb00abf42af4d549636525269342ea92a` | `x86sim@bac03a538f`, `dynarmic@b88438915d`, `kCodegenVersion=0x5e` |
| **Immutable `Arm A` Baseline OCI** | `ghcr.io/ios-linux/qualification-x86sim-ci@sha256:1457bbb9549608591e9bab14ad0a50cd7ab6f71f4e298c954d9ebb99b742afaf` | PR #74 baseline `x86sim-0.11.0-203-g1190fd96-x86_64.AppImage` |
| **Public `xtool` Release** | `https://github.com/ios-linux/ios-on-linux/releases/tag/xtool-280c93a8c` | Public zero-auth `xtool-x86_64.AppImage` (`SHA-256: 1284b002e34b00788b5929f49d836d69dc8c92c39ff02deb9bc387f78a15c7c2`, built on `ubuntu-24.04` in run `48460581938`) |
| **Public `macos-pkg-tools` Release** | `https://github.com/ios-linux/darwinkit/releases/tag/macos-pkg-tools-v1` | Public zero-auth `hfsplus`, `dmg`, `mkbom`, `dumpbom` (`SHA-256: 2243e9de48ef5c12e7b467323529878be1a6498766830a60d98dab389129d407`, built on `ubuntu-24.04` in run `48883742467`) |
| **Org-Internal `xtool` OCI** | `ghcr.io/ios-linux/qualification-xtool-ci@sha256:f4ea07662d0179453a23ffae018bba1fbe478012990da68b97773c0499a5c5ca` | `ios-linux/xtool@280c93a8c2` (org-private package; external repos use public release `xtool-280c93a8c`) |
| **`kCodegenVersion`** | `0x00000060ull` (`0x60`) | `engine/linux/arm64jit/jitcache.cpp:124` (updated from historical Wave L `0x5f` by `FEAT_FRINTTS` + `FEAT_FP16` AVX2+F16C; next unified codegen train is `0x61`) |
| **Target iOS Simulator Runtime** | iOS 27.2 (`24B8117`), `iPhone 17 Pro` | `1x` (`402×874`) and `2x` Retina (`804×1748`) |

---

## 2. Exact `ios-linux/*` Repository Map

| Repository | Tracking Branch | Commit SHA | Role |
|---|---|---|---|
| `ios-linux/x86sim` | `main` | `1938d6aa550679eb6b98b92fe8de1a95d500ce70` | Linux iOS Simulator runtime (`arm64jit`, `mtlvk`, `launcher`, `simshim`, `actool`, `ibtool`) |
| `ios-linux/dynarmic` | `x86sim` | `f0f9f3663a7a9d0b73e3effb5a9fc60c5a586529` | ARM64 → x86-64 JIT/AOT translator (`external/dynarmic`) |
| `ios-linux/metal2vulkan` | `x86sim` | `2f15cd9967dbce646f0592a2487a47f4fabccd61` | Metal IR → SPIR-V + Vulkan/Lavapipe runtime (`external/metal2vulkan`) |
| `ios-linux/darling` | `x86sim-eeca5e9e` | `765b4147cab2986e1bf2606272d9255c738a79e6` | Darwin userspace & Mach/BSD emulation layer (`external/darling`) |
| `ios-linux/darlingserver` | `x86sim-eeca5e9e` | `188d2c7fd28ca8cf95dcf1d947bc43c908c4762d` | Userspace Mach IPC server (`darling/src/external/darlingserver`) |
| `ios-linux/xtool` | `main` | `280c93a8c2d8258a190359c17171e059df085c2b` | Linux cross-platform Xcode/SwiftPM/KMP iOS builder & signer |
| `ios-linux/OpenAppleMacros` | `main` (`v1.5.0-x86sim.4`) | `638a945` | Native Linux SwiftSyntax macro plugins (`AppIntentsMacros`, `TipKitMacros`, `SwiftDataMacros`) |
| `ios-linux/ios-linux-qualification` | `main` | `0a67ed45ea536fd80c0bf8cb2f3969916c195fb9` | Qualification workflows, paired ABBA benchmark harness, sign-off suites, & RCA archive |
| `ios-linux/darwinkit` | `main` | *(this repo)* | Unified monorepo: engine (x86Sim + xtool) AppImage, composite actions, skills, Kotlin integration, qualification |
| `ios-linux/ios-on-linux` | `main` (frozen) | `bf589e022a` | Legacy starter workflows; superseded by `ios-linux/darwinkit` (see MIGRATION.md) |

---

## 3. Optimization Changelog (Investigations 160–176: Pre-Wave A → Wave L)

| Wave | Investigations | Key PRs / Commits | Architectural Changes |
|---|---|---|---|
| **Foundation (Inv 160–164)** | Inv 160–164 | `x86sim#119–#128`, `dynarmic#1–#4` | `AutoreleasePoolPage` TLS spill, inline `_objc_opt_self` / `__platform_memset` / SSE2 `__platform_strlen`, 2-way `FastDispatchTable` + L0 refill fix, 128-entry L1D `objc_imp_cache`, `DSERVER_SPIN_US=0`, `BrokerPlane` pool, lazy storage views, `conn2` `LoadAction::Load` pass coalescing, `AssetKit` multi-page `FACETKEYS` B-tree split. |
| **Wave A** | Inv 165–166 | `dynarmic#5–#7`, `x86sim#129–#131` (`0x55`) | Per-call-site 256-entry monomorphic ObjC IC (`objc_site_ic[256]` with private BTB `jmp`), fused L1D mask tightening, zero-SVC `DyldProgSdkAtLeast`, 15-insn branchless `_mach_msg_priority_encode`, `T_NEAR` fix in `EmitCond`/`CheckBit`, restored `scoped_ra_saved_mpx` (`35.5 Gpx` on `2x`). |
| **Wave B + C1 + Fix** | Inv 167–169 | `darlingserver#1`, `x86sim#132–#135` | `darlingserver` reply batching + message buffer pool (`DSERVER_BURST_SPIN_US=0` verified after Inv 168 proved spin=12 added `+1.5%` CPU), `iosurf_shm` fast paths for `IOSurfaceClientRemoveValue` & `CopyValue`, in-process `os_log` silencing. |
| **Wave C2** | Inv 169–170 | `x86sim#136` | Full `iosurfaced` SHM fast-path coverage (cut `iosurfaced` CPU **`-71%`**, `12.5% → 3.6%`, and cut `darlingserver` CPU another `-2.6%`). |
| **Wave D** | Inv 170–171 | `dynarmic#8–#10`, `x86sim#137–#138` | `Unsafe_InaccurateNaN` default-enabled, RIP-relative `invalidate_gen` (`FixedData`), `FoldFastmemDisplacements` `[base + disp32]` unchecked fastmem loads/stores, peak `Qualification` RSS dropped `527 → 402 MiB`. |
| **Wave E** | Inv 171–172 | `dynarmic#11–#12`, `x86sim#139` | `conn2` `E3-A` pass finalization before coalescing lookahead, `E3-B` elided-pass bridging, `E3-C` Private offscreen hoisting, `E3-D` `strip_first` full-target `quad_hole_blit` scoped Hole RP. |
| **Wave F** | Inv 172–173 | `dynarmic#13`, `x86sim#140` | `F1-P0-1` live host RFLAGS reuse across `CMP; CSEL; B.cond`, `F1-P0-2` out-of-line `A64SideExitIf` taken stubs, `F1-P1-1` `DirectOp` pinned/r15-mem operands for 2-op ALU/CMP (`1x p99` broke below `4× vsync` to `63.50 ms` on EPYC 9V45). |
| **Wave G + H1 + H2** | Inv 173–174 | `dynarmic#14`, `x86sim#141–#142` (`0x5b`) | `H1-B` expanded `conn2` `coalesced_load_passes` `8.0×` (`258 → 2,073`), `H2-1` live `CheckBitFlag` (`IsZero`/`TestBit` → `A64SideExitIfBit`/`Term::CheckBit`), hit Xeon 6975P-C records (`1x 54.066 Hz / +5.564 Hz / p99 60.63 ms`, `2x 52.309 Hz / +6.437 Hz / p95 29.10 ms`). |
| **Wave I** | Inv 174–175 | `dynarmic#15`, `x86sim#143–#144` (`0x5d`) | RIP-relative `FastDispatchTable` + 256-entry L1D monomorphic `BLR` CallSite IC, Fastmem SIB `[base + idx*scale + disp32]`, Tier A inline ObjC ARC (`_objc_storeStrong`, `_cache_getImp`, `__objc_rootAutorelease`, fail-closed `_objc_opt_respondsToSelector`), `CallSVC` `TsdMode` (`+11.836 Hz` on EPYC 7763 `2x`). |
| **Wave I+J** | Inv 175–176 | `dynarmic#16`, `x86sim#145` (`0x5e`) | Direct pinned-value Fastmem loads/stores + 1-insn `STR XZR/WZR`, `DirectOp` `Mul`/`ConditionalSelect`, `canonical_user_pc` shift elision, `J5` reversible `SCHED_IDLE` demotion for background `.app/` processes (`MobileCal` `109%` spike → `0.35%`), `skia_clear_miss` diagnostics. New Xeon 6975P-C `B−A` records (`1x +5.821 Hz / p95 23.69 ms`, `2x +6.517 Hz / RSS 374.5 MiB`). |
| **Wave K** | Inv 175–176 | `dynarmic#17`, `metal2vulkan#23`, `x86sim#146` (`0x5f`) | **K1:** Direct `UBFM`/`SBFM`/`BFM` shift/extend lowering (unlocks Wave I-2 Fastmem SIB for `LSL #1..3; ADD; LDR/STR`). **K2:** `Unsafe_InaccurateNaN` scalar 1-insn `vfmadd231s`, flag-preserving `mov+cmov` `SetFpscrNzcvFromFlags`, live `HostFlagsMode::FloatCompare` RFLAGS reuse for `GT`/`LE`/`GE`/`LT`/`VS`/`VC`. **K3:** `BlitBatch` multi-region copy coalescing + CB-opening global memory barrier omission. Hit EPYC 9V74 `2x +11.016 Hz` and Xeon 8573C `1x +7.895 Hz` (`0` faults). |
| **Wave L** | Inv 176 | `darlingserver#2`, `darling#2`, `x86sim#147` (`0x5f`) | **L1:** `conn3` `skia_solid` `OpConstantNull`/`OpSelect`/unit-clamp/recursive `describe_chain` unblocking. **L2-A/B/C:** CPU linear 4-strip copy (`try_execute_cpu_broker_strips`) for `quad_hole_blits` with fail-closed `cb_gpu_touched_roots`, post-hole trailing `Load` coalescing (`coalesce_rej[6]`), and unchanged-subpass elision + caching inside `hoisted_before`. **L3-A:** `darlingserver` `shared_lock` `Registry::registerIfAbsent`, skip-if-equal `Thread::setAddress`, lock-free atomic `isDead()`, guarded `procmem` debug log. **Final Golden OCI:** `2x` EPYC 9V45 all-time world record **`53.325 Hz` (`+7.284 Hz`, `p95 26.55 ms`, `p99 66.69 ms`, `0` faults, `0` unobserved)** (`48390231427`); `1x` EPYC 7763 record **`48.684 Hz` (`+10.871 Hz`, `0` faults)** (`48390260012`). |
