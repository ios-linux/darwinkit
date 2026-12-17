# Changelog

## v1.1.8 — Zero-flash Windows GPU sync (normal iOS transparency ON), contiguous AOT eviction, memory-pressure Jetsam gating, lock-free 60 FPS viewer + software keyboard, & multi-target KMP cinterop (`#60`) (PRs #61, #62)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [50108507499](https://github.com/ios-linux/darwinkit/actions/runs/50108507499)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.8-x86_64.AppImage` (SHA-256 `37938bc58e7f73230b79c6e9a4ceeb2b7bdd0e42a4ec993ece24866a0ed32f6f`) — includes rebuilt ARM64 `metalhostd` & in-process `libvkmtl.dylib` ([build-guest-shims 50107576862](https://github.com/ios-linux/darwinkit/actions/runs/50107576862)) with deadlock-free 2-pass `_pendingGpuWrites` sync & dedicated `_cqlock` leaf mutex; contiguous min-heat AOT window eviction + `FULL_LIVE_ROOM_MB = 160` (`1,832 MB` slab) + right-sized `Kind::App` static reservation (`6×`, main-exe-first); real `/proc/meminfo` Jetsam pressure gating (`< 1536 MB` or `< 20%`) with `2×` headroom grace; extended `3000 ms` `eth0` `hv_netvsc` readiness poll; out-of-the-box on-screen software keyboard (`hwkeyboard=disconnected` on new devices) + `softkb`/`hwkb` HID commands; and multi-target KMP cinterop/publishing across Kotlin `2.4.10`/`2.4.20`/`2.4.21`/`2.5.0-Beta2`/`2.5.0` (`#60`)
  - **Windows portable bundle:** `darwinkit-1.1.8-windows-x86_64.zip` (SHA-256 `c581b9a788d0d338e7a0d6d6ea0c8b1939f32fdd0ee9f172176afff5f8bb97ab`) — eliminates alternating-frame black glass/blur flashes on Windows `caps=0` transports (`InFlightTracker` post-readback `BUF_WRITE` drain, `invalidate_buf_opaque_alpha` on `< 200k px` `TexProxy`/`TexOverBuf`, full-scanline `CAP_PUSH_READBACK` widening); Phase-1 direct-only `hv_netvsc` TCP connect (`2,200 ms` `phase_deadline` before `wslrelay` loopback fallback); off-UI-thread coalesced `<= 120 Hz` HID + lock-free `WM_PAINT` frame swap + `F6`/`Ctrl+K` (`softkb`) & `Ctrl+Shift+K` (`hwkb toggle`) viewer hotkeys; and `darwinkit doctor --json` `--device` AOT status parity
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.8-x86_64.tar.zst` (SHA-256 `781c368ddb227bc8d469b3a444c8ae957a37fab59e9c122747af05df4e5145c7`) — embeds the `v1.1.8` AppImage (including rebuilt `metalhostd` + `libvkmtl.dylib`) and unified Linux 6.12+ bzImage
- **Windows 11 RTX 2050 multi-app live verification (`local-rtx-dev`, normal iOS transparency `reduce_transparency: disabled`, zero-script cold WSL2 boot, `0 B` on `C:\`):**
  - **Zero black glass-pill / screen flashes across all apps:** Safari rapid scroll `120` frames (`0` flashes, `pill_lum=[249.1..255.0]`, `max_pill_pureblack=0.4%`), Settings rapid scroll `161` frames (~`46 FPS`, `0` flashes, `pill_lum=[242.7..248.5]`, `max_pill_pureblack=1.0%`), 3rd-party `Qualification.app` (`0` flashes); on-screen software keyboard opens immediately on URL/search tap
  - **Cold WSL2 boot & transport:** Pass-1 direct `hv_netvsc` TCP (`172.x`) locked on cold boot without external pre-warm wrappers; `0` spurious Jetsam memory warnings with `> 4 GB` free
  - **ARM64 AOT assembly & doctor parity:** `1,305` chunks (`1,823 MB` code, `8,786,507` blocks, `0` stale / `0` missing / `47` previously evicted chunks re-admitted), matching `darwinkit doctor --json` (`aot_image_status: current`)
- **Resolved issues (`#60`):**
  - **`#60` (`kotlin-linux-apple` multi-target KMP cinterop & publishing):** `HostManager.kt`, `Apple.kt`, `ClangArgs.kt`, `sdk.py`, `prepare.py`, `native-tool`, and `repos.init.gradle` now support simultaneous multi-target Apple cinterop/publishing (`iosArm64` + `iosSimulatorArm64` + `iosX64` + `macosArm64` + `macosX64`) via `XTOOL_KONAN_TARGETS` + per-platform `XTOOL_*_SDKROOT` while remaining 100% backwards-compatible with single-target `XTOOL_KONAN_TARGET` + `SDKROOT` (PR #61).
- **Pins & docs:** `actions/setup-toolchain`, `actions/notarize-macos`, `actions/symbols`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows, skills, `MIGRATION.md`, and docs move to `@v1.1.8`.

## v1.1.7 — Cross-OS interactive smoothness, ARM64 AOT ABI/key fix (`2.17×` faster cold boot, `9.6×` faster Safari), persistent Vulkan shader cache, native 60 FPS desktop viewer (`darwinkit view`), & `#55`/`#56`/`#58` fixes (PRs #54, #57, #59)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [50046499390](https://github.com/ios-linux/darwinkit/actions/runs/50046499390)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.7-x86_64.AppImage` (SHA-256 `5d852cae923c10c1b5d7f16bf8ab30c601fa84cf661e64ae359f0314e9429f4f`) — fixes cross-OS ARM64 AOT `PersistHeader` ABI (`HDR=168, NB=10`) & `FLAGS=0x7<<16` key mismatch (`key.rs`/`aot.rs`/`hot.rs`), adds `x86sim raw-stream` + native `dlopen("libX11.so.6")` 60 FPS Linux desktop viewer (`x86sim view`), upgrades Web Hub default to `60 fps` (`v: 2` `localStorage` migration + `12`/`20`-frame channel headroom), adds clean `VkPipelineCache` flush on idle exit (`hang::stop`/`memstat::stop`/`libc::poll` accept/`phone_users` `x86sim-boot` guard), and fixes Xcode 26.5 `System/Library/SubFrameworks` `-F` + header-only `LC_LINKER_OPTION` autolinks (`#55`, `#56`)
  - **Windows portable bundle:** `darwinkit-1.1.7-windows-x86_64.zip` (SHA-256 `2f48821ddb237ef312e40c983679ac77c7f8396df5e95d8f4783a9d3c21193de`) — adds pure Win32 flicker-free double-buffered 60 FPS desktop viewer (`darwinkit view`, zero browser/H.264 overhead over direct `hv_netvsc` TCP), cold-boot `hv_netvsc` TCP retry loop (`3.5s` budget + `600 ms` `eth0` poll) preventing silent `stdio` fallback, zero-env portable `D:\` Vulkan pipeline cache (`<install_root>\cache\metal2vulkan-rt`, `0 B` on `C:\`) with clean `VkPipelineCache` flush on exit, `darwinkit doctor` AOT status JSON probe, and `xtool.exe` `#55`/`#56` fixes
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.7-x86_64.tar.zst` (SHA-256 `afff9135f1171aaaa054bcf73ea9e2eed13ea00393118f1c8585a3804acd0093`) — embeds the `v1.1.7` AppImage and unified Linux 6.12+ bzImage
- **Windows 11 RTX 2050 paired A/B gains (`local-rtx-dev`, zero manual env vars, `0 B` on `C:\`):**
  - **ARM64 AOT image assembly & load:** Fixed `HDR=168 / NB=10` & `0007005f` key mismatch — `x86sim aot update` cleanly assembled all `1,130/1,130` chunks (`8,013,622` pre-translated blocks, `1,744 MB` code in `33.24 s`), mapped by `SpringBoard` (`57 ms`) & `backboardd` (`7 ms`)
  - **Cold WSL2 boot to Home:** `29.90s → 13.81s` (**`2.17×` faster**) with direct `hv_netvsc` TCP locked on cold boot (`0` silent `stdio` fallbacks) and Windows `mtlvk.exe` total boot CPU `0.36 s`
  - **Interactive app launches:** Safari `8.15s / 126% CPU → 0.85–0.90s / 3% CPU` (**`9.6×` faster**); persistent Vulkan shader cache populated at `D:\darwinkit\cache\metal2vulkan-rt` (`pipelines-*` + hundreds of cached SPIR-V renders/translations)
  - **Native Win32 60 FPS Desktop Viewer (`darwinkit view`):** `653` frames painted in `15.04 s` (`p50 = 16.89 ms`, `1.34 MB/frame` raw BGRA over direct `hv_netvsc` TCP, double-buffered atomic `BitBlt` with zero browser/H.264 overhead)
- **Resolved issues (`#55`, `#56`, `#58`):**
  - **`#55` & `#56` (`xtool` Xcode 26.5 `UIUtilities` / `SubFrameworks`):** `OriginalHostCompiler` passes `-F <sdkRoot>/System/Library/SubFrameworks` to `ld64.lld` and filters unresolvable/header-only `LC_LINKER_OPTION` `autolinkFrameworks` while keeping explicit `linkedFrameworks` untouched (PR #57).
  - **`#58` (`kotlin-linux-apple` Kotlin 2.4.20 `swiftImportLdDump`):** `integrations/kotlin-linux-apple/scripts/repos.init.gradle` defaults `kotlin.disableSwiftPMImport=true` in `gradle.beforeProject` on non-macOS hosts while respecting all explicit CLI/env/`gradle.properties`/`local.properties` overrides on Gradle 8 & 9 (PR #59).
- **Pins & docs:** `actions/setup-toolchain`, `actions/notarize-macos`, `actions/symbols`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows, skills, `MIGRATION.md`, and docs move to `@v1.1.7`.

## v1.1.6 — Direct `hv_netvsc` TCP Windows/WSL2 GPU data plane + zero-`mmap` buffer pools: 60 FPS median (`16.57 ms` p50) & sub-30s cold boot (PR #53)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [49907061361](https://github.com/ios-linux/darwinkit/actions/runs/49907061361)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.6-x86_64.AppImage` (SHA-256 `d74484e2c8f320a76232b08ab99f2dd69e46f3026f2fd04b502b5066bbbe0488`) — upgrades the WSL2 GPU `stdio-bridge` bulk data plane over a token-authenticated (256-bit `/dev/urandom`, constant-time compare) direct `hv_netvsc` TCP socket (eliminating WSL2's `90.6%` CPU `Relay` pipe bottleneck with automatic synchronized `stdio` fallback) and adds bounded 4 KiB–8 MiB reusable `BufPool` buffers (`-53%` Linux `mtlvk` CPU) plus a bounded thread-local `EV_BUF_DATA` readback scratch buffer
  - **Windows portable bundle:** `darwinkit-1.1.6-windows-x86_64.zip` (SHA-256 `e0ab16f4f4c5a0638e18cd1e485405b78d2cbf2989fec27cac1c4490e85d7632`) — upgrades `mtlvk.exe wsl-serve` to outbound direct `hv_netvsc` TCP (zero Windows Firewall popups, 2s aggregate connect budget, `TCP_NODELAY`, 4 MiB socket buffers, `BufPool` recycling, synchronized `stdio` fallback via `DARWINKIT_BRIDGE_TRANSPORT=stdio`) and forwards `SIMFB_HZ` & `DARWINKIT_BRIDGE_TRANSPORT` from `x86sim.exe`
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.6-x86_64.tar.zst` (SHA-256 `067da76f8db1e225042c146d0b8afb54e29696cbb75486a1d9f4384350809695`) — embeds the `v1.1.6` AppImage and unified Linux 6.12+ bzImage
- **Windows 11 RTX 2050 paired A/B smoothness gains (`local-rtx-dev`, 16 unpinned Ryzen 7 7435HS vCPUs, zero-config):**
  - **Cold boot to Home:** `33.53s → 29.90s` (`-10.8%` vs `v1.1.5`, `-22.3%` vs `v1.1.4`)
  - **60s `1x` Home swipe cadence (`bench-windows-simfb.py`):** `1,669 → 2,818` frames (`+68.8%` vs `v1.1.5`, `+108.9%` vs `v1.1.4`), `simfb_hz 27.63 → 46.64 Hz` (`51.42 Hz` warm 15s), `active_hz 29.80 → 52.80 Hz` (`+77.2%`; up to `54.82 Hz`), **p50 `33.07 → 16.57 ms` (exact 60.35 FPS median — 2.00× faster frame pacing!)**, p95 `41.39 → 33.12 ms` (`-20.0%`), **`Relay` CPU `90.6% → 0.0%`**, Linux `mtlvk` CPU `45.6% → 22.0%` (`-51.8%`), `0` faults
  - **Settings interactive flow:** `active_hz 41.99 → 51.86 Hz` (`+23.5%`), p50 `24.90 → 18.74 ms`
  - **3-minute (180s) uninterrupted interactive stability torture + live Web Hub WebSocket:** `15` cycles (`376` ops, `0` errors), `4,022 → 5,615` frames (`+39.6%`), `active_hz 36.08 → 48.13 Hz`, p50 `24.96 → 18.65 ms`, p95 `62.15 → 49.96 ms`, p99 `560.27 → 433.15 ms`, **`max_stall_ms 3,371 → 1,841 ms` (`-45.4%`)**; live Web Hub WS delivered **`5,587` frames (`99.5%` of all simulator frames, `30.97 FPS` overall `+35.1%`, `0` disconnects)**
  - **Fallback & lifecycle checks:** Synchronized `DARWINKIT_BRIDGE_TRANSPORT=stdio` fallback verified (`34.18 Hz` active, `p50 28.88 ms`, `0` faults, clean `29s` automatic `mtlvk.exe` idle-exit to `0` processes); vendor-agnostic CPU Lavapipe fallback (`DARWINKIT_HOST_MTLVK_EXE=0`) verified (`29.81 Hz` active, `0` host `mtlvk.exe`, `0` faults)
- **Pins & docs:** `actions/setup-toolchain`, `actions/notarize-macos`, `actions/symbols`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows, skills, `MIGRATION.md`, and docs move to `@v1.1.6`.

## v1.1.5 — Windows/WSL2 hardware GPU 60 FPS pipeline, rebuilt `metalhostd` + `libvkmtl.dylib`, & `#47`/`#48`/`#50`/`#51`/`#52` fixes (PR #49)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [49855111166](https://github.com/ios-linux/darwinkit/actions/runs/49855111166)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.5-x86_64.AppImage` (SHA-256 `92525b4e834e313207a1c8956f26417f2b78f45f18d309373e4edcb4624158d4`) — includes rebuilt ARM64 `metalhostd` & in-process `libvkmtl.dylib` ([build-guest-shims 49854180942](https://github.com/ios-linux/darwinkit/actions/runs/49854180942)), proactive `VKMTL_CAP_PUSH_READBACK` (`EV_BUF_DATA`) + Clear-target upload elision (`VK_SYNC_FULL_OVERWRITE`), zero-freeze Web Hub (`TCP_NODELAY`, coalesced WS writes, dedicated control channel, zero-allocation BGRA→I420), `darwinkit symbols` fixes (`#47`, `#50`), and `xtool` pure-Swift ZIP Central Directory symlink validator (`#52`)
  - **Windows portable bundle:** `darwinkit-1.1.5-windows-x86_64.zip` (SHA-256 `c9f05e6b8c800db5860d5be14e96ab09a66e9d86cf0d6cacea0aca7ed2429e21`) — auto-enables `DSERVER_INLINE=0` & direct `X86SIM_DIRECT_VKMTL=backboardd,Qualification` over the host Vulkan GPU bridge, proactive `EV_BUF_DATA` host readback in `mtlvk.exe`, `symbols` in `--help` + real version header, and `xtool.exe` `#52` fix
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.5-x86_64.tar.zst` (SHA-256 `4654d8edd25e53a7f1f77feebb7f24dd052f40a6d5988ed619f12975605855e0`) — embeds the `v1.1.5` AppImage (with `metalhostd` + `libvkmtl.dylib`) and unified Linux 6.12+ bzImage
- **Windows 11 RTX 2050 paired A/B smoothness gains (`local-rtx-dev`, 16 unpinned Ryzen 7 7435HS vCPUs, zero-config):**
  - **Cold boot to Home:** `38.46s → 33.53s` (`-12.8%`; daemon ready in `1.35s`)
  - **Touch-to-first-frame latency:** p50 `143.39ms → 12.46ms` (`-91.3%`, 11.5× faster), p95 `372.82ms → 189.53ms` (`-49.2%`)
  - **Settings interactive flow:** launch `0.946s → 0.739s`, `active_hz 41.99 Hz` (`p50 24.90ms`), p99 `1187.25ms → 190.03ms` (`-84.0%`), `>250ms` & `>1000ms` stalls `13 / 2 → 0 / 0`
  - **60s `1x` Home swipe cadence (`bench-windows-simfb.py`):** `1349 → 1669` frames (`+23.7%` vs `v1.1.4`, `+73.1%` vs `v1.1.2`), `active_hz 25.31 → 29.80 Hz`, p50 `41.21 → 33.07ms`, p95 `70.33 → 41.39ms` (`-41.1%`), **p99 `236.17 → 50.67ms` (`-78.5%`)**, `>100ms` hitches `34 → 10` (`-70.6%`), `0` faults / `0 MB` swap
  - **3-minute (180s) uninterrupted interactive stability torture + live Web Hub WebSocket:** `354/354` ops (`0` errors), `4022` frames (`active_hz 36.08 Hz`, `p50 24.96ms`), `4135` WS video frames (`9.32 MB`, `0` disconnects), `0` faults / `0 MB` swap; CPU Lavapipe fallback verified (`31.44 Hz` active, `0` hitches >100ms, `0` faults)
- **Resolved issues (`#47`, `#48`, `#50`, `#51`, `#52`):**
  - **`#47` & `#50` (`symbols` & actions):** Added `symbols` to `--help`, unified `darwinkit_version()` for `X-CRASHLYTICS-API-CLIENT-VERSION` with header sanitization, prioritized versioned `llvm-dwarfdump-*`/`llvm-nm-*` ahead of system fallbacks, made `generate_breakpad_sym()` fail closed on non-zero `dwarfdump` exit, and exported/honored `DARWINKIT_BIN` on Windows in `actions/setup-toolchain` & `actions/symbols`.
  - **`#48` (Windows/WSL2 60 FPS GPU & Web Hub):** Defaulted `DSERVER_INLINE=0` under WSL2, wired `X86SIM_DIRECT_VKMTL=backboardd,Qualification` over the Windows host Vulkan bridge, added `VKMTL_CAP_PUSH_READBACK` (`EV_BUF_DATA`) + `VK_SYNC_FULL_OVERWRITE` Clear-target upload elision across `vkmtl.m`/`vkmtl_cmd.h`/`mtlvk`, added `com.apple.calaccessd` to quiet launch events, rebuilt & tracked ARM64 `metalhostd` + `libvkmtl.dylib`, and hardened `share/{ws,server,video}.rs` for 60 FPS Web Hub streaming.
  - **`#51` (KMP `ld64.lld`):** Removed the Swift.org stub `ld64.lld` override in `integrations/kotlin-linux-apple/scripts/toolchain.{py,sh}` when `LD64_LLD` is unset.
  - **`#52` (`xtool` `.xcframework.zip` symlinks):** Replaced text-listing zip pre-scans with direct pure-Swift ZIP Central Directory + Local File Header validation (`inspectZipArchive`), permitting safe intra-archive relative symlinks (e.g., macOS `.framework` slices) while closing symlink zip-slip, case-folded collisions, `0x7075` overrides, and ZIP64/LFH parser differentials.
- **Pins & docs:** `actions/setup-toolchain`, `actions/notarize-macos`, `actions/symbols`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows, skills, `MIGRATION.md`, and docs move to `@v1.1.5`.

## v1.1.4 — First-class `.xcframework` & SwiftPM `binaryTarget`, bulletproof Linux `.dSYM`/LTO DWARF, & native `darwinkit symbols` / Crashlytics tooling (PR #46, issues #42–#45)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [49806497407](https://github.com/ios-linux/darwinkit/actions/runs/49806497407)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.4-x86_64.AppImage` (SHA-256 `6eff37c0df8af2453ff82b433f9ff3422d06fa897f125ff1dd616d934df9ae97`) — includes first-class `.xcframework` & SwiftPM `.binaryTarget` support in `xtool`, LTO-safe `-object_path_lto` + Darwin toolset `ld64.lld` DWARF pipeline, `AppRun symbols` fast-path, and native `darwinkit symbols verify` / `upload-crashlytics` CLI
  - **Windows portable bundle:** `darwinkit-1.1.4-windows-x86_64.zip` (SHA-256 `f45d501bb71923634dc3a65ff3a5598b7e146c1d60e4efba95d007dfd103085a`) — includes Windows-native `.xcframework` / SwiftPM `.binaryTarget` resolution, LTO DWARF support, and `darwinkit symbols` CLI parity
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.4-x86_64.tar.zst` (SHA-256 `088c5e7e1d4c43d68f72226ce70c43f357949afc85924a71deed2a01cd3a05c9`) — embeds canonical `dsymutil` / `llvm-dwarfdump` / `llvm-nm` / `llvm-objdump` / `llvm-strip` symlinks and the `v1.1.4` AppImage + Linux 6.12+ bzImage
- **Eliminating per-app third-party iOS SDK workarounds on Linux (`#42`–`#45`):**
  - **First-class `.xcframework` & SwiftPM `binaryTarget` (`#42`):** `Info.plist` multi-format slice resolution for static `.framework`, static `.a` + `Headers`/`Modules`, and dynamic `.framework` (automatic `llvm-lipo` fat-arch stripping, `App.app/Frameworks/` embedding, `@executable_path/Frameworks` rpath, and deep Linux signing); zero-config nested `.bundle` and non-colliding `PrivacyInfo.xcprivacy` auto-staging; `xcframeworkDir` / `xcframeworkDirs` / `xcframeworks` directory & glob discovery in `xtool.yml` v2; native Linux `Package.swift` `.binaryTarget(name:url:checksum:)` & `path:` download, SHA-256 verification, caching, and zip-slip/symlink-safe extraction; and automatic `module.modulemap` + Mach-O `LC_LINKER_OPTION` autolinking with ObjC category safety (`-ObjC` / `-force_load`).
  - **Bulletproof Linux `.dSYM` & KMP / LTO DWARF pipeline (`#43`):** Canonical unversioned LLVM/DWARF symlinks (`dsymutil`, `llvm-dsymutil`, `dwarfdump`, `llvm-dwarfdump`, `llvm-nm`, `llvm-objdump`, `llvm-strip`) + `darwinkit` wrapper in `actions/setup-toolchain` and `simrootfs.sh`; `host.lto` (`thin`/`full`/`none`) with `-object_path_lto <temp_lto_dir>` preserved through `ReleaseSymbols.publish(...)`, Darwin toolset `ld64.lld` selection (avoiding Swift.org's unpatched stub `ld64.lld`), and canonicalized absolute archive paths for zero `unable to open object file` warnings.
  - **Native `darwinkit symbols` & Crashlytics tooling (`#44`):** `darwinkit symbols verify` (also `x86sim symbols` / `x86sim dev ship symbols` / `actions/symbols`) audits Mach-O ↔ `.dSYM` UUIDs, DWARF `DW_TAG_compile_unit` & `--statistics` coverage, `--expect-cu`, and `--ban-framework` / `--ban-symbol`; `darwinkit symbols upload-crashlytics` converts `.dSYM` bundles natively into deterministic Breakpad `.sym` / gzipped `.cSYM` payloads with stdin-piped curl config, fail-closed HTTP verification, and strict credential masking.
  - **Multi-SDK Linux E2E qualification (`#45`):** Added `.github/workflows/multi-sdk-e2e.yml` + `tests/multi-sdk-e2e/run_multi_sdk_e2e.py` verifying KMP static Release `ComposeApp.framework` + static ObjC `+Category`/`.bundle`/`PrivacyInfo.xcprivacy` `.xcframework` + ThinLTO `.a` `.xcframework` + fat-thinned signed dynamic `.xcframework` + SwiftPM `.binaryTarget(url:checksum:)` end-to-end on `ubuntu-24.04` + booted `x86sim` ([run 49794708496](https://github.com/ios-linux/darwinkit/actions/runs/49794708496), `compile_unit_count: 34`, `MULTISDK_ALL_PASS`).
- **Pins & docs:** `actions/setup-toolchain`, `actions/notarize-macos`, `actions/symbols`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows, skills, `MIGRATION.md`, and docs move to `@v1.1.4`.

## v1.1.3 — End-to-end audit hardening (#30–#39) & iOS Simulator smoothness/zero-hitch release (PR #41)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [49731850567](https://github.com/ios-linux/darwinkit/actions/runs/49731850567)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.3-x86_64.AppImage` (SHA-256 `5ea7adee0eb90e5977ec5c44be01076f378310e8c5f648baa734461a4a6958e6`) — includes rebuilt `darlingserver` (`5cc3900bf927`), rebuilt ARM64 `simfb` + `indigohid` guest shims (`build-guest-shims` [49713865271](https://github.com/ios-linux/darwinkit/actions/runs/49713865271)), `mtlvk` pipeline analysis cache + low-priority async precompile + 512 MiB Mesa disk shader cache, `arm64jit` interactive JIT threshold & priority-inversion fixes, and expanded quiet launchd / `SCHED_IDLE` background daemon gating
  - **Windows portable bundle:** `darwinkit-1.1.3-windows-x86_64.zip` (SHA-256 `16558b6856dd0511d3eee1ec10e69109540ccc6e7dde3006236bf0426da5eef4`) — non-blocking per-connection `mtlvk.exe stdio-mux` workers, clean `VkPipelineCache` flush on shutdown, Windows `caps=0` `BUF_WRITE` VRAM proxy re-seeding, HFS+ collision guard, `libtool` MRI stdin threading, and Windows `xtool` path/signing/DMG fixes
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.3-x86_64.tar.zst` (SHA-256 `407e851c4d6ee42b68c8c3a83cedcdeb40c86806117c81aea669b02a52493dcb`) — embeds the `v1.1.3` AppImage and unified Linux 6.12+ bzImage
- **Matched-CPU paired A/B iOS Simulator smoothness gains (`ubuntu-24.04`, AMD EPYC 9V45 4-vCPU, [run 49728641242](https://github.com/ios-linux/darwinkit/actions/runs/49728641242)):**
  - **Cold / warm boot:** `130.18s → 120.17s` (-7.7%) / `50.15s → 46.17s` (-7.9%)
  - **Idle host CPU (15s, 4 vCPU):** `6.93% → 4.85%` (-30.0%)
  - **Touch-to-frame p95 / max:** `636.91ms → 411.64ms` (-35.4%)
  - **Cold Settings + keyboard:** p95 `1129.00ms → 769.98ms` (-31.8%), p99 `2315.21ms → 1106.00ms` (-52.2%), `>1000ms` freezes `5 → 2` (-60%)
  - **Sustained active `1x` (402×874, 60s):** `active_hz` `50.81 → 56.08 Hz` (+10.4%), p95 `35.18 → 29.27ms` (-16.8%), p99 `53.02 → 46.62ms` (-12.1%), `>50ms` hitches `34 → 27` (-20.6%), `0` faults / `0 MB` swap
  - **Sustained active `fast` / `2x` (804×1748, 60s):** `active_hz` `51.00 → 52.85 Hz` (+3.6%), max stall `182.88 → 169.44ms` (-7.3%), `>50ms` hitches `13 → 7` (-46.2%), peak anon `-98 MB`, `0` faults / `0 MB` swap
- **Confirmed audit fixes (`#30`–`#39`):**
  - **`mtlvk` (`#30`, `#31`, `#32`):** non-blocking Windows `serve_mux_io` per-connection workers + clean `VkPipelineCache` flush, `wsl_bridge` socket shutdown, `SURFACES` self-deadlock & broker `tex_gen_state` fixes, `capture_pass_shadow` zero-work CB guard, Windows `caps=0` `BUF_WRITE` proxy re-seed with async read-buf tracking, and `State::tex_pool` in-flight quarantine.
  - **`arm64jit`, `simfb`/`indigohid`, & `launcher` (`#33`, `#34`, `#35`):** removed `nice(19)` priority inversion in file trim, bounded `jitcache` `save_live()`, fixed `timer_t == 0` sentinel & TLS/UAF races, fixed `hot.rs` v2 flags, fixed 24 MHz timebase math / watchdog leak / `lazy_timer` spin / 4ms touch filter / `poll()` event loop in `simfb`/`indigohid`, atomic seqlock in `ring.rs`, `.lifecycle.lock` holding until `Boot::run()`, per-container `a64-slim-park`, `wsl2.rs` stale socket cleanup, whole-word `apps.rs` error detection, and `pbxproj.rs` `$(VAR)/path` expansion.
  - **`darlingserver` (`#36`):** inline-mode epoll wakeup in `scheduleThread()`, `_wakeupFD` reset before drain, worker/registry/pipe FD fixes, `wait_timer_condvar`, atomic `suspension_dying`, task/VM safety, and 512-page batched `mach_vm_page_range_query`.
  - **Actions, `xtool`, `pkgtools`, & scripts (`#37`, `#38`, `#39`):** Windows `notarize-macos` PowerShell syntax fix, Windows `setup-apple-sdk` `xtool sdk install --slim` + `SWIFT_IOS_*_FLAGS` + `.tbd` fix, symlink-preserving `xtool-build-app` zip, Windows `/C:/...` path / `WindowsHTTPClient` / `SignCommand` `koly` + `--p12-password-file` / `DMGPackager` / `DarwinSDK` fixes, HFS+ collision guard, `libtool` MRI thread + MSVC flag handling, and Windows `MAX_PATH`/symlink/`.bat`-quoting fixes.
- **Pins & docs:** `actions/setup-toolchain`, `actions/notarize-macos`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows, skills, and docs move to `@v1.1.3`.

## v1.1.2 — Windows hardware GPU bridge (RTX/Vulkan in WSL2), unpinned high-core `darlingserver` boot fix, & Real-PC UX hardening (PR #29, issues #19–#28)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [49677969803](https://github.com/ios-linux/darwinkit/actions/runs/49677969803)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.2-x86_64.AppImage` (SHA-256 `feae11c0900896fb7f3b80dc1dad07ff04cd01f6a12b69ce82cbd8c905ffcd3b`) — updates `engine/external/darling` (`5e547e9` / `darlingserver` `a776d3d`) to fix the multi-core `/proc/pid/maps` livelock on Linux < 6.11 / stock WSL2 6.6, adds `mtlvk stdio-bridge`, caps Lavapipe `LP_NUM_THREADS` at `4`, and adds fast simulator `.app` validation
  - **Windows portable bundle:** `darwinkit-1.1.2-windows-x86_64.zip` (SHA-256 `0297f788eaf46546f06b99cf1441be7b051c4d230a9b8b6cfddf0ca1942915ff`) — adds native Windows hardware Vulkan GPU bridge (`mtlvk.exe stdio-mux` & `wsl-serve` auto-launched by `Wsl2Backend`), fixes `darwinkit open`, Windows `ninja.exe` / local LLVM auto-discovery, UTF BOM-safe `pbxproj` parsing, and Windows reparse-point-safe `xtool` SDK builder
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.2-x86_64.tar.zst` (SHA-256 `ad5c50167105416b4b450e7a8c7607c8e2a2c0b3b2a61d9c557bac48c0ff4431`) — embeds the `v1.1.2` AppImage, `darlingserver` `a776d3d`, `mtlvk stdio-bridge`, and `fallback_ok` `darwinkit-kernel-probe` telemetry
- **Real-PC Windows & Linux fixes (`#19`–`#28`):**
  - **Unpinned multi-core WSL2 boot fix (`#24`):** Bumped `engine/external/darling` -> `5e547e9` (`ios-linux/darlingserver` `a776d3d`), releasing `all_maps_lock` across blocking `/proc/pid/maps` pruning on stock WSL2 6.6 kernels. Eliminates the 600s unpinned 16-vCPU boot livelock on real AMD Ryzen 7 7435HS hardware (boots cleanly in `26–35s` with zero `taskset` workaround).
  - **Native Windows hardware GPU acceleration in WSL2 (`#25`):** Implemented zero-hop cross-platform VKMTL (`mtlvk.exe wsl-serve` <-> `mtlvk stdio-bridge` over Hyper-V vmbus pipes — zero TCP ports, zero Windows Firewall prompts, zero residual processes) with automatic `Wsl2Backend` startup and `LP_NUM_THREADS<=4` CPU fallback cap. Verified live on `NVIDIA GeForce RTX 2050` (`1,000 frames` in 60s `1x` at `16.58 Hz`, `p50 49.66 ms`, `p95 86.89 ms`, `0` faults, zero 10s shader compilation stalls).
  - **Windows build, KMP, & SDK hardening (`#19`, `#20`, `#21`, `#22`, `#23`):** Added `\\?\` long-path + NTFS ADS protection in `integrations/kotlin-linux-apple/scripts/prepare.py` (`#19`); automatic Windows `ninja.exe` discovery across `DARWINKIT_HOME`, WinGet, Scoop, Chocolatey, and VS `vswhere` (`#20`); UTF-8/UTF-16 BOM stripping in `pbxproj` parser + `<DARWINKIT_HOME>\toolchains\llvm` discovery + same-`major.minor` Swift skew tolerance (`#21`); Win32 `FSCTL_GET_REPARSE_POINT` relative symlink reader + 4-pass deferred symlink creation in `SDKBuilder.swift` (`#22`); and `$bin/lipo -> /usr/bin/llvm-lipo-18` symlink in `actions/setup-toolchain` (`#23`).
  - **Simulator UX & diagnostics (`#26`, `#27`, `#28`):** Fixed `darwinkit open [port]` to pass `serve --listen 127.0.0.1:<port>` (`#26`); added `fallback_ok` kernel probe telemetry and gated strict `0 MB` swap failure in `scripts/bench-windows-simfb.py` to CI (`#27`); added `<5ms` `validate_simulator_bundle` pre-install Mach-O/plist validation in `x86sim app install` (`#28`).
- **Pins & docs:** `actions/setup-toolchain`, `actions/notarize-macos`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows, skills, and docs move to `@v1.1.2`.

## v1.1.1 — real-PC Windows & Linux parity hardening, bundled `rcodesign.exe`, pre-compiled Linux `actool`, & stable Kotlin `2.5.0` (PR #18, issues #8–#17)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [49445896084](https://github.com/ios-linux/darwinkit/actions/runs/49445896084)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.1-x86_64.AppImage` (SHA-256 `1c07326c8250fe4312c2057b2c09c0b3298488f0e64755bab9d4f053a97f2bae`) — adds pre-compiled native Linux `actool`, early-exit `AppRun --help`/`--version`/unknown-flag safety, and `BrokenPipe`-safe `mtlvk --help`/`--version`
  - **Windows portable bundle:** `darwinkit-1.1.1-windows-x86_64.zip` (SHA-256 `300d430f19bc29d15289a060054235d585e5198b1e7c32b1b565736f44b73593`) — static-CRT (`+crt-static`) Rust executables in `bin\` (zero VC++ Redistributable dependency), bundled `bin\rcodesign.exe` (`0.29.0`), private Swift/VS CRT DLLs inside `xtool\`, and full `--help`/`--version` parity across every CLI
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.1-x86_64.tar.zst` (SHA-256 `e66a1e50b0bb387a7014abc487a5d0e26b946f86d02264901edbbe5411e73b20`)
- **Real-PC Windows & Linux fixes (`#8`–`#17` & `P1`–`P8`):**
  - **CLI safety (`#8`, `#15`, `#17`, `P6`):** `darwinkit uninstall --help`, `setup --help`, `open --help`, `sim-backend <subcmd> --help`, `mtlvk --help`/`--version`, `darwinkit --version` (stamped `1.1.1` via `DARWINKIT_VERSION`), and `darwinkit-pkgtools` (`lipo`/`libtool`/`dmg`/`mkbom`) now show help/version without mutating state or failing on unknown flags; Windows `uninstall` cleans `HKCU\Environment\Path` via Win32 Registry API and safely removes its own directory even when paths contain spaces or `%`/`!`.
  - **No-Developer-Mode SDKs & Windows paths (`#9`, `#10`, `P3`, `P4`, `P5`, `P7`):** `scripts/fetch-macos-sdk.py` materializes framework directory junctions after the final rename (fixing broken `AppKit.h`/`Security.h` junctions with Developer Mode OFF); `xtool dmg` / `xtool tauri bundle` / `OfflineSigning` / `SDKBuilder` / `setup-macos-swift.py` handle Windows drive paths, long `\\?\` paths, cross-volume installs (`D:\`), and non-admin copy fallbacks cleanly.
  - **Accurate WSL2 & `posix-root` diagnostics (`#11`, `#12`, `P8`):** `darwinkit doctor` and `x86sim sim-backend status` distinguish an installed WSL2 distro from the inbox `wsl.exe` stub, surface real `kernel-probe` errors, populate `posix-root` on `darwinkit setup --ios`, and use per-user private socket bridge paths.
  - **Stable Kotlin `2.5.0` KMP + Swift Export (`#13`):** Added verified stable Kotlin `2.5.0` patches and SHA-256 pins in `integrations/kotlin-linux-apple/` and upgraded Linux (`kotlin-qualification`) & Windows (`windows-kmp-parity`) qualification suites to default to `["2.4.10","2.4.21","2.5.0"]` + Swift Export.
  - **Non-TTY `xtool`, `actool`, & Windows device builds (`#14`, `#16`, `P1`, `P2`):** `xtool dev build` / `generate-xcode-project` fail fast with an actionable error instead of hanging on `Path to Xcode.xip:` in non-TTY / `TERM=dumb` shells; `xtool tauri bundle` removes the duplicate `-c` flag (`--config` is long-only); `actool` exits cleanly on missing paths; Windows `xtool dev build --triple arm64-apple-ios` passes `-Xlinker -undefined -Xlinker dynamic_lookup` and locates bundled `rcodesign.exe`; `darwinkit setup --simulator` supports optional on-demand Lavapipe provisioning (`DARWINKIT_LAVAPIPE_URL`).
  - **Permanent Real-Windows-PC & Real-Linux-PC CI gates:** Added non-admin `C:\Users\Darwin User` (Developer Mode OFF, stripped stock `PATH`, PS 5.1 & PS 7, PE static-CRT check) and spaced-path Linux UX gates to `.github/workflows/windows-release-ux.yml`, plus stale-tag enforcement in `scripts/validate-repo-contracts.py`.
- **Pins & docs:** `actions/setup-toolchain`, `actions/notarize-macos`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows, skills, and docs move to `@v1.1.1`.

## v1.1.0 — full native Windows host support & dual-OS official release pipeline (PR #7)

- **Three official zero-auth dual-OS assets** built strictly on free GitHub-hosted `ubuntu-24.04` + `windows-2025` runners (release build [49317124002](https://github.com/ios-linux/darwinkit/actions/runs/49317124002)) under one unified `SHA256SUMS`:
  - **Linux AppImage:** `darwinkit-1.1.0-x86_64.AppImage` (SHA-256 `7cb7a87a0e6735c7fcb5d5dc4e52dcc93e894c126ef5df04b41d1550da2c421b`)
  - **Windows portable bundle:** `darwinkit-1.1.0-windows-x86_64.zip` (SHA-256 `3d83fd431751cb5528edb60f76b55a3835b3dd6b25c5fce08711e408d2942bc7`) — native PE64 `darwinkit.exe`, `x86sim.exe`, `darwinkit-pkgtools.exe`, `darwinkit-shim.exe`, `mtlvk.exe`, and Swift 6.4.2 `xtool.exe` + `actool.exe` with strict private DLL isolation (`bin\` has zero DLLs)
  - **Windows on-demand simulator runtime:** `darwinkit-simrootfs-1.1.0-x86_64.tar.zst` (SHA-256 `ab2d7ff1ce86c77586def2ab3212708a5d5c0c6de9e712c91ba89846253ad64a`) — unified Linux 6.12.28 `darwinkit-bzImage` + bundled Wave L Mesa 26.2.5 (LLVM 20.1.2) Lavapipe registered at `/etc/vulkan/icd.d/lvp_icd.darwinkit.json`
- **Native Windows Plane 1 (zero WSL / zero VM):**
  - Pure-Rust `darwinkit-pkgtools.exe` (`HFS+` Apple TN1150 Unicode decomposition + `UDIF UDZO` `.dmg`, `BOMStore v1` `.pkg`, `lipo`, `libtool`), cross-platform composite actions (`setup-toolchain`, `setup-apple-sdk`, `package-macos`, `notarize-macos`, `xtool-build-app`) with NTFS ACL secret hygiene (`scripts/win_acl.py`), native `plutil`/`PlistBuddy` + per-user MSYS2 `posix-root`, and Kotlin/Native `mingw_x64` (`2.4.10`, `2.4.21`, `2.5.0-Beta2` + Swift Export).
- **Windows Plane 2 (`SimBackend`) & Workstation UX:**
  - Isolated `Wsl2Backend` (`darwinkit-runtime`, zero `.wslconfig` / `wsl --shutdown` mutation on user PCs, `<80`-byte Win32 `AF_UNIX` bridge, stock `6.6.x` `/proc/self/maps`+`pagemap` fallback) + `WhpxMicroVmBackend` (`OpenVMM`), native Windows `mtlvk.exe` (`vulkan-1.dll`, `ash` selftest + 60/120 Hz bridge), zero-UAC `scripts/install.ps1`, `darwinkit doctor`/`setup --simulator --download`/`self-update`/`uninstall`, and `winget`/`scoop` manifests.
- **Pins & docs:** `actions/setup-toolchain`, `scripts/install.ps1`, `packaging/{winget,scoop}`, reusable workflows' `darwinkit_ref` defaults, skills, and docs move to `@v1.1.0`.

## v1.0.2 — read-only Xcode 27 SDK stubs (darwinkit #6)

- **One AppImage** `darwinkit-1.0.2-x86_64.AppImage` (SHA-256 `822af60b1feae23c4eef6790b6ab3fb21340e7d84bc36cb6eb88c4fd447c3c02`), built from `engine/` on `ubuntu-24.04`
  (release run [49005526709](https://github.com/ios-linux/darwinkit/actions/runs/49005526709)). Its engine and xtool are the same source as v1.0.1. The AppImage is rebuilt so that
  the release, its tag and the actions' pin carry one version.
- **darwinkit #6:** `setup-apple-sdk` makes each `.tbd` stub writable before it strips the `arm64e.x*` tokens that
  lld-18 rejects. Xcode installs its SDK files read-only, and both an Xcode archive and xtool's slim copy keep the
  mode, so the rewrite failed with `PermissionError` on Xcode 27 SDKs (the first to carry such tokens). This applies
  on the direct-layout path and inside xtool's `darwin.artifactbundle`. Verified by `verify-build-ios-linux`
  (job *xcode-archives*).
- Pins, reusable-workflow `darwinkit_ref` defaults and the docs' `uses:` examples move to `@v1.0.2`.

## v1.0.1 — fixes from the v1.0.0 review and ios-on-linux #16 / #17

- **One AppImage** `darwinkit-1.0.1-x86_64.AppImage` (SHA-256 `4800b432c395f44a826f5f2864220ff3e768dd9bb699163dc1a9bd0ba07cfe9e`), built from `engine/` on
  `ubuntu-24.04` (release runs [48998515726](https://github.com/ios-linux/darwinkit/actions/runs/48998515726) build, [48999211743](https://github.com/ios-linux/darwinkit/actions/runs/48999211743) draft). `actions/setup-toolchain` pins it.
- **ios-on-linux #16:** `x86sim device delete NAME --stop` removes the overlay work folder in the AppImage's no-root
  (user namespace) mode, and says what to run when it cannot. **#17:** an opt-in multicast DNS bridge
  (`X86SIM_MDNS_WIRE`) shows the phones' Bonjour services on the LAN and the LAN's in the phones. See
  [docs/XTOOL_ISSUES.md](docs/XTOOL_ISSUES.md) and [MIGRATION.md](MIGRATION.md).
- **darwinkit issues #3–#5:**
  - `setup-apple-sdk` finds SDKs 7 levels down an Xcode.app-rooted archive, and Xcode's versioned SDK symlinks.
  - `scripts/create-slim-xcode-sdk.sh --macos-only` reads a real Xcode (its `MacOSX<ver>.sdk` is a symlink).
  - Its full archive keeps what `xtool sdk install --slim` needs (`usr/lib/clang`, Application Support,
    PrivateFrameworks, Agents, watchOS); without `usr/lib/clang`, xtool failed at `[Finalizing SDKs]`.
  - `setup-toolchain` exports `DARWINKIT_REF`, which option-a's `check_bundle.py` / `qualify.sh` take in place of
    `XTOOL_REF` / `SIM_REF`.
  - `xtool sdk install` gets the runner image's `swiftc` when none is on `PATH`.
- **Simulator input:** `indigohid` works out SimulatorHID's Xcode 26 digitizer layout and touch targets at start, so
  a restarted `indigohid` that takes over the parked port routes touches correctly too. It reads the framework fully
  and logs why it falls back. `openurl` for watchOS is rebuilt with the Xcode 26 MIG table.
- **Archive and download hardening:**
  - Members of Xcode.xip, Apple Archives and runtime images are written only below the extraction root and never
    through a symlink.
  - pbzx chunks and xar tables of contents are capped at 64 MiB.
  - The gdmf temp folder is private, and 7-Zip's exit status is reported.
  - xtool checks the SHA-256 of its toolset and OpenAppleMacros tarballs before unpacking them.
  - appimagetool (1.9.1) and linuxdeploy (1-alpha-20251107-1) are pinned by SHA-256, and the job token no longer
    goes into the xtool build container.
- **xtool:**
  - `dsymutil-N` (Ubuntu's LLVM package names) is found for release dSYMs and Swift Export debug archives.
  - The bundle symlink check follows dangling links by hand.
  - The original-host link step drops driver `-g`, so the driver plans no `dsymutil` step on Linux.
- **Actions and workflows:**
  - `setup-apple-sdk` finds xtool's `darwin.artifactbundle` where xtool installs it, and takes an unpacked Xcode
    (`xcode_app`).
  - New `actions/xtool-build-app` (the build step of `build-ios-linux.yml`). Without a Darwin Swift SDK it stops at
    once with a clear error, instead of waiting for an Xcode.xip path on stdin.
  - The reusable workflows check out their darwinkit helpers at a pinned ref (`darwinkit_ref`), not `main`.
  - `.p12` passwords go through a file.
  - `verify-build-ios-linux.yml` checks the iOS build path end to end.
- **Docs:**
  - `x86sim tool xcodebuild` replaces a command that does not exist.
  - The legacy release links point at the frozen ios-on-linux.
  - The examples pin `@v1.0.1`.
  - The setup skill sends macOS Swift to `apple-clt` + `install_swift`.

## v1.0.0 — unified release

First release of `ios-linux/darwinkit`, assembled from source snapshots (no legacy history) of
`ios-linux/ios-on-linux@bf589e022a`, `ios-linux/x86sim@1938d6aa55` (`engine/`), `ios-linux/xtool@280c93a8c2`
(`engine/xtool/`) and `ios-linux/ios-linux-qualification@b4708e0344` (`integrations/kotlin-linux-apple/`,
`qualification/`). The legacy repositories are untouched.

- **One AppImage** `darwinkit-1.0.0-x86_64.AppImage` (SHA-256 `6fc6c09bea136e83e173c6b023022d83d59daad218a48d52130853ddb22e6131`), built from `engine/` on
  `ubuntu-24.04`: the x86Sim engine and the xtool CLI (`AppRun xtool`). `actions/setup-toolchain` serves
  `install_xtool: 'true'` from it, with no second download and no `LD_LIBRARY_PATH` change (the libnghttp2 conflict that
  needed git/curl wrappers is gone). See [MIGRATION.md](MIGRATION.md).
- **Archive-friendly layout:** `engine/`, `qualification/`, `examples/` and `tests/` are `export-ignore`; Starter Smoke runs the
  actions from a standalone `git archive` extraction.
- **Free-runner policy:** every job runs on `ubuntu-24.04` (`scripts/check-free-runner-policy.py`).
- **Xcode 26.6 simulator parts:** the phones run CoreSimulatorBridge and SimulatorHID from Xcode 26.6 (17F113) with the
  iOS 27.2 runtime. `openurl` speaks Xcode 26's Bridge MIG table, and `indigohid` detects Xcode 26's SimulatorHID and
  uses its touchscreen message and touch target. The capabilities suite passes in all four modes.
- **ios-linux/xtool issues:** see [docs/XTOOL_ISSUES.md](docs/XTOOL_ISSUES.md) for each resolution and its CI run.
