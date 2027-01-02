# Wave M2 + `kqchan` `memfd` — `darlingserver` Integration Design Note (E6)

- **Target submodule:** `engine/external/darling` -> `src/external/darlingserver` (pinned at `2d5e07ef`)
- **Why decoupled from `engine/external/darling`:** Keeping the `darling` submodule commit unchanged preserves the warm GHCR `darling` build cache until an intentional coordinated submodule bump is scheduled.
- **Wire contract header:** [`m2_inline_wire.h`](m2_inline_wire.h) (shared directly with `engine/tests/ipc_bench/dserver_shmring_bench.cpp`).

## 1. Inline Short-Message Path (`mach_msg` <= 2 KiB)

In `src/server/calls.cpp` (`mach_msg_overwrite_trap` RPC handler) and `src/client/rpc.c`:
1. Request path: when `send_size <= DSERVER_M2_INLINE_MAX` (`2048` bytes), the client sets `DSERVER_M2_FLAG_INLINE_REQ` in `dserver_rpc_mach_msg_m2_hdr_t` and writes the payload immediately following the fixed RPC header in the same `sendmsg()` syscall. The server reads the payload straight from the socket stream instead of issuing `process_vm_readv(client_pid, ...)`.
2. Reply path: when `dserver_m2_can_inline(rcv_size, req.flags)` holds (`rcv_size <= 2048`), the server sets `DSERVER_M2_FLAG_INLINE_REP` and appends the reply payload directly to the RPC response frame instead of issuing `process_vm_writev(client_pid, ...)`.
3. Large payloads (`> 2048` bytes): fall back seamlessly to the existing `process_vm_readv`/`process_vm_writev` path with zero wire ambiguity.

## 2. `kqchan` `memfd` Shared Armed/Sequence State

In `src/server/kqchan.cpp` (around lines 726–793):
1. Allocate a 1-page `memfd` per `kqchan_mach_port` containing `dserver_kqchan_mach_port_memfd_state_t` (`armed`, `thread_id`, `sequence`, 16 bytes aligned) and map it `MAP_SHARED` in both `darlingserver` and the client process via `SCM_RIGHTS` at channel creation.
2. Replace the 4 per-wakeup cross-process `process_vm_readv`/`process_vm_writev` syscalls (`armed`, `thread_id`, `sequence`, clear `armed`) with a single lock-free `atomic_compare_exchange` + `atomic_fetch_add` on the shared `memfd` page (0 syscalls on the hot wakeup path).

## 3. Quantitative Proof Gate (`E6`)

Run `engine/tests/ipc_bench/dserver_shmring_bench` across `64 B..16 KiB` (`--iters 5000 --json`):
- Compares Baseline (`process_vm_readv/writev` + 4× `kqchan` syscalls) vs Wave M2 (`<= 2 KiB` inline + `memfd` `kqchan`) vs `dserver-shmring` (SPSC `memfd` ring + WSL2 6.6.x-safe `eventfd` wakeup, zero busy-spinning).
- Only promote `dserver-shmring` over Wave M2 if `shmring` achieves `>= 2x` p50 AND p99 speedup over Wave M2 with `0` stalls `> 10 ms`.
