# Next Waves Roadmap (Wave M+) & Rejected Experiments Ledger

This document provides the **exact, zero-duplication engineering roadmap** starting immediately after **Wave L**, plus a **Rejected / Dead-End Experiments Ledger** so future agents never waste runner minutes repeating proven dead ends.

---

## 1. Ready-to-Implement Wave M Blueprint

All items below were verified non-overlapping with Waves A–L during Investigations 175–176.

### M1 (P0, Est. `1x +0.2–0.5 Hz` / `2x +0.2–0.4 Hz`) — `arm64jit` Tier B `_objc_autoreleasePoolPop` + `dynarmic` `EmitPushRSB` / Shift `DirectOp`
*Requires `kCodegenVersion` bump (`0x60 → 0x61`, consolidated with the unified `0x61` codegen train since `HEAD` `engine/linux/arm64jit/jitcache.cpp:124` is already `0x60`).*

1. **Tier B Inline `_objc_autoreleasePoolPop` (`engine/linux/arm64jit/objc.cpp:219, 545-590`, formerly `ios-linux/x86sim/linux/arm64jit/objc.cpp`):**
   - Wave I armed Tier A (`_objc_storeStrong`, `__objc_rootAutorelease`, `_objc_opt_respondsToSelector`, `_cache_getImp`), leaving `_objc_autoreleasePoolPop` out-of-line.
   - Implement an inline x86-64 fast path for single-page small pools: walk `page->next` down to `token`, skip tagged pointers & `POOL_BOUNDARY`, inline non-tagged refcount decrement (falling back to the real ObjC runtime on zero-refcount dealloc, side-table overflow, or parent/child page boundary).
   - Validate hit/fallback rate with a single `X86SIM_A64_DUMP_ARC=1` diagnostic run if needed.
2. **Reduced Register Pressure in `EmitPushRSB` (`engine/external/dynarmic/src/dynarmic/backend/x64/emit_x64.cpp:380-390`):**
   - `EmitPushRSB` currently pins `RCX` plus 2 scratch GPRs on every ARM64 `BL` call, causing avoidable spills around call sites. Refactor to 1 scratch GPR + direct `[r15 + offsetof(rsb_location_descriptors) + idx*8]` store.
3. **`DirectOp` Pinned/Memory Operands for Immediate Shifts (`engine/external/dynarmic/src/dynarmic/backend/x64/emit_x64_data_processing.cpp:339-737`):**
   - Wave K1 lowered `UBFM`/`SBFM`/`BFM` directly into `LogicalShiftLeft`/`LogicalShiftRight`/`ArithmeticShiftRight`. Adding `DirectOp` support (or BMI2 `shlx`/`shrx`/`sarx` with direct `[r15+off]` source) removes the extra `mov` materialization for pinned/guest-memory shift operands.

### M2 (P1, Est. `1x +0.2–0.4 Hz` / `2x +0.2–0.4 Hz`) — `darlingserver` Inline Small-Payload Cross-Process `mach_msg` (`<= 2 KiB`)
*Coordinated RPC struct version bump across `ios-linux/darlingserver` and `ios-linux/darling` (`libsystem`).*

- **Root Cause (Inv 175):** In `1x` keyboard typing bursts, `41.7%` of `Qualification` wall time is off-CPU (~50% vsync quantization, ~50% synchronous XPC round-trips to `runningboardd`, `InputUI`/`kbd`, and `backboardd`). Every `mach_msg` XPC request+reply currently invokes `2–4` cross-process `process_vm_readv`/`process_vm_writev` syscalls (`darlingserver/src/server.cpp:296-300`, `process.cpp:275-355`, `duct-tape/src/memory.c:586-592`).
- **Design:** Carry inline payloads `<= 2 KiB` directly inside the Unix-socket `dserver_rpc_call_mach_msg` request and reply frames (with a length/flag header and automatic fallback to `process_vm_{readv,writev}` for larger messages or OOL descriptors). Cuts 2–4 kernel transitions per XPC round-trip across all 7 active daemons.

### M3 (P1/P2) — `conn3` Skia `skia_solid` Fold (`pso=0x12`, `0xfe`, `0x20f`), Per-Surface CPU Strip Eligibility, & `1x` KBD Guest CPU
1. **`conn3` Skia `skia_solid` Folding (Exact Wave L `describe_chain` Captured in `run-48390231427/leg-02-B/mtlvk.log`):**
   - Wave L verified `pso=0xd8` (`SkiaSolidLayout { vb_slot: 1, stride: 12, pos_offset: 0, color_offset: 8, color_format: UChar4Normalized, cov_attr: None }`) and printed the exact SPIR-V rejection chains for the remaining `conn3` Skia background/AA PSOs:
     - **`pso=0x12` (`skia_clear_miss kind=47 p=3 a=210 b=0 solid=false blend=PremulSrcOver sc=(0,0,804,1556) load=Clear dst=804x1556`):**
       `OpFMul (id=48) = vec4(OpFConvert(f16->f32, OpFConvert(f32->f16, clamp(cov_x, 0, 1) * clamp(cov_y, 0, 1)))) * color(loc=1)`
       (`id=44 op=79 [4,44,43,18,0,0,0,0] -> id=43 op=82 [4,43,42,18,0] -> id=42 op=115 [3,42,41] -> id=41 op=115 [13,41,40] -> id=40 op=133 [3,40,39,32] -> id=39/32 op=12 ExtInst(81=NClamp, f32=0, f32=1)`).
       Also note `kind=47` (`drawIndexedPrimitives`, `index_count=210` — Skia AA-inset indexed rect geometry), so folding `pso=0x12` requires both: (a) extending `peel_unit_clamped_scalar` to accept `OpFConvert` (`op=115`) round-trips and `OpFMul` of two clamped coverage factors, and (b) checking whether indexed draw #0 (`kind=47`) fills the full `804×1556` rect with unit interior coverage + constant color.
     - **`pso=0xfe` & `pso=0x20f`:**
       `OpFMul (id=38) = vec4(OpFConvert(f16->f32, OpFConvert(f32->f16, clamp((1 - v) * c, 0, 1)))) * color(loc=1)` (`op=115` `OpFConvert` round-trip wrapping `OpExtInst NClamp`).
2. **Per-Surface In-Flight Tracking for `conn2` CPU Broker Strips (`L2-A`):**
   - In Wave L `2x` (`48390231427`), `conn2` recorded `quad_hole_blits_bypassed = 9,460 / 9,411` with `cpu_copy_blits = 0` because the conservative connection-wide `in_flight_gpu_cbs == 0` guard gated CPU execution whenever any previous CB was still retiring.
   - Replace the coarse `in_flight_gpu_cbs == 0` gate with per-surface in-flight tracking (`HashMap<u64, u64>` root → last submitted CB sequence vs retired CB sequence): since `backboardd` triple-buffers IOSurfaces, the next frame's `dst` surface is usually idle even while the prior frame's surface is in-flight!
3. **`1x` KBD `UIKit` / `AutoLayout` Guest CPU (`~28–31%` `Qualification`, `~15%` `backboardd`):**
   - Profile post-Wave K+L with `perf` + Gecko JSON on Xeon 6975P-C to identify the top remaining un-inlined guest hotspots (e.g., `objc_retain`/`objc_release` cold paths, `dispatch_sync`/`os_unfair_lock`, `CFString`/`NSArray` CoreFoundation loops, or `libsystem_platform` `memmove`/`bzero`).

---

## 2. Rejected / Dead-End Experiments Ledger

> **DO NOT REPEAT THESE EXPERIMENTS.** Every entry below was empirically tested on GitHub Actions `150s ABBA` paired runs or mathematically disproven via artifact counters.

| Experiment | Where Tested / Analyzed | Exact Measured Outcome | Why It Failed / Why Never Repeat |
|---|---|---|---|
| **`LP_NUM_THREADS=4` on 4-vCPU runner** | Run `48254291211` (`2x`, Xeon 6975P-C, Wave A) | `50.419 Hz` vs default `51.157 Hz` (**`-0.738 Hz`**), `p99` regressed `83.3 → 87.7 ms`, host CPU busy jumped `59.0% → 64.0%`, RSS jumped `409.9 → 463.3 MiB` | On a 4-vCPU VM running `Qualification` + `backboardd` + `darlingserver` + `mtlvk`, 4 Lavapipe worker threads oversubscribe and starve guest JIT threads during KBD bursts. Keep default Lavapipe thread count (`LP_NUM_THREADS=1` for multi-device same-host). |
| **`DSERVER_BURST_SPIN_US=12` busy-spin in `darlingserver`** | Inv 168 (`48279462821` `2x` Xeon, `48279480855` `1x` EPYC; reverted in `x86sim#134`) | Added **`+1.51%` core CPU** (`+15.6%` relative: `9.67% → 11.18%` on Xeon `2x`, `B/A` worsened `+13.6 pp` on EPYC `1x`) with **zero** KBD Bucket B/C stall improvement | Spinning wastes vCPU cycles needed by guest `dynarmic` threads and Lavapipe workers. Keep `DSERVER_BURST_SPIN_US=0` (and `DSERVER_SPIN_US=0`) while keeping reply batching + buffer pool. |
| **Admitting `F:Buf1` (`fixed_frag_lpf_cpf`) to plain `quad_blit` bypass without hole-splitting** | Inv 165 analysis | Rejected fail-closed (`quad_uniforms_rejected`) | `fixed_frag_lpf_cpf` applies premul/unpremul roundtrip & non-trivial alpha inside transparent holes; only `D \ H` opaque strips (`s.a == 1.0`) are bit-exact `memcpy`, while hole `H` MUST run the real shader (which `quad_hole_blit` + `L2-A` does safely). |
| **Disjoint intra-CB render-pass barrier elision (`metal2vulkan`)** | Inv 176 (`48357494500` `2x` `mtlvk-start/end.json`) | Only `1,445 / 43,327` (**`3.3%`**) of `intra_cb_render_passes` were disjoint, AND sampled textures are unknown at pass-start time | Negligible ceiling (`3.3%`) AND unsafe to elide before draw-time sampled texture sets are known. Focus on `BlitBatch` coalescing (Wave K3) + CB-opening global barrier omission (Wave K3) + `conn2` pass coalescing/CPU strips (Wave L2) instead. |
| **Un-gated speculative `J3` hoisting without elision inside `hoisted_before`** | Inv 176 (`48357494500` `2x` Wave I+J) | Regressed `2x` `unchanged_subpasses_elided` by **`-27%`** (`2,429 → 1,768`) | Hoisted passes bypassed the main loop's `compute_subpass_elision_digest` hit check and never populated `pending_subpass_cache`. Fixed in Wave `L2-C` by running elision & cache population inside the `hoisted_before` execution loop. |
| **`arm_b_direct_vkmtl=all` in paired benchmarks** | Earlier `mtlvk` campaigns | Breaks system daemon isolation & causes renderer instability | Always pass `arm_b_direct_vkmtl=backboardd,Qualification`. |
| **Short Xbyak `jcc` (`T_AUTO`) in `dynarmic` emitters** | Wave A (`48231407051`, `48239426434`, Inv 165) | Both Arm B legs failed `wait home 600` (`no frame`, 0 `mtlvk.sock` connections) due to `rel8` jump overflow | Always pass `code.T_NEAR` on conditional jumps in `EmitCondTo`, `CheckBit`, `EmitA64SideExitIf`, and deferred fallback branches. |
