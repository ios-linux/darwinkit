# Wave M2 Inline `mach_msg` + `kqchan` `memfd` Specification (`E6`)

This directory holds the shared wire header and design specification for Wave M2 `darlingserver` IPC acceleration without forcing an early `engine/external/darling` submodule bump (preserving the warm GHCR `darling` build cache).

- [`m2_inline_wire.h`](m2_inline_wire.h): Shared C/C++ wire structs (`DSERVER_M2_INLINE_MAX = 2048`, `dserver_rpc_mach_msg_m2_hdr_t`, `dserver_kqchan_mach_port_memfd_state_t`) consumed directly by `engine/tests/ipc_bench/dserver_shmring_bench.cpp`.
- [`DESIGN.md`](DESIGN.md): Exact `darlingserver` (`2d5e07ef`) integration specification for `calls.cpp`, `rpc.c`, and `kqchan.cpp`.
