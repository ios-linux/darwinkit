# Wave M2 (`darlingserver` Inline `<= 2 KiB` `mach_msg` + `kqchan` `memfd` + `dserver-shmring` Proof)

> **GHCR Cache Discipline:** `engine/external/darling` is intentionally NOT bumped in this mega-wave
> so `ghcr.io/ios-linux/darwinkit-darling-cache` stays 100% hot while Wave R (`0x61`) lands.
> When we schedule the next intentional `ios-linux/darling` + `ios-linux/darlingserver` submodule bump,
> apply `0001-wave-m2-inline-mach-msg-and-kqchan-memfd.patch` and include `m2_inline_wire.h`.

## What This Patch Bundle Fixes (Deduplicated Against Rejected Ledger Inv 168)

1. **Wave M2 Inline Small-Payload `mach_msg` (`<= 2 KiB`):**
   - `darlingserver` currently calls `process_vm_readv` / `process_vm_writev` on every Mach XPC
     copyin/copyout (`src/process.cpp:354,382`, `duct-tape/src/memory.c:594,603`).
   - Carrying payloads `<= 2048 B` inline inside the Unix-socket `dserver_rpc_call_mach_msg` frame
     (using `dserver_rpc_mach_msg_m2_hdr_t` from `m2_inline_wire.h`) eliminates 2–4 cross-process
     kernel transitions per XPC round-trip across `runningboardd`, `InputUI`, `kbd`, `backboardd`,
     `iosurfaced`, and `metalhostd`, while seamlessly falling back to `process_vm_{readv,writev}`
     for `> 2 KiB` messages and complex OOL descriptors.
   - Works identically on stock **Linux 6.6.x WSL2** and **Ubuntu 24.04 (Linux 6.8)**.

2. **`kqchan` 16-Byte Shared `memfd` State (`src/kqchan.cpp:726-793`):**
   - Eliminates **4× `process_vm_{readv,writev}`** syscalls per armed `EVFILT_MACHPORT` inline
     wakeup by placing `dserver_kqchan_mach_port_memfd_state_t` (`armed`, `thread_port`, `sequence`)
     in a per-kqueue shared `memfd` mapped by both client and `darlingserver`.

3. **Zero-Spin & `O(1)` Monitor Dispatch (`src/server.cpp:749, 1044`):**
   - Hard-resets `DSERVER_SPIN_US_DEFAULT = 0` and `DSERVER_BURST_SPIN_US_DEFAULT = 0` (Rejected
     Ledger Inv 168: busy-spin burned `+1.51%` core CPU with 0 KBD win).
   - Replaces the `O(N)` linear scan of `std::vector<shared_ptr<Monitor>> _monitors` on every epoll
     event with an `O(1)` `std::unordered_map<Monitor*, std::shared_ptr<Monitor>>`.

4. **`E6` Proof Benchmark (`engine/tests/ipc_bench/dserver_shmring_bench.cpp`):**
   - Empirically compares **Baseline** (`process_vm_{readv,writev}` + 4× `kqchan` syscalls) vs
     **Wave M2** (inline `<= 2 KiB` + `kqchan` `memfd`) vs **`dserver-shmring`** (`memfd` SPSC ring
     with `eventfd` wakeup fallback for Linux 6.6.x WSL2, zero busy-spinning) across `64 B..16 KiB`.
   - Enforces the **E6 Go/No-Go Gate**: `dserver-shmring` is GO only if it achieves **>= 2.0×**
     lower p50/p99 latency over Wave M2 with **0** stalls `> 10 ms`.
