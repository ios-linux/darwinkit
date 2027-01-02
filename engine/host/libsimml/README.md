# `libsimml` — CoreML / Vision Zero-Copy Simulator Shim (Wave T / E15)

`libsimml.dylib` runs inside the iOS Simulator process (enabled only when `X86SIM_ML_OFFLOAD=1` and `X86SIM_ML_SOCK` points to the host `darwinkit-mlrt` daemon).

## Key Design Invariants

1. **Shared `memfd` Arena for `MLMultiArray`:** Darling syscall `599` (`SYS_X86SIM_MEMFD_FOR_REGION`) only exports backing `memfd`s for Darling `MAP_SHARED` mmaps and `IOSurface` regions — never `malloc` pointers. `libsimml` reserves a `MAP_SHARED | MAP_ANON` slab arena (`X86SIM_ML_ARENA_MB`, default `64` MiB), exports its `memfd` once via syscall 599 + `SCM_RIGHTS`, and swizzles `-[MLMultiArray initWithShape:dataType:error:]` so CoreML tensors allocate 64-byte-aligned slices directly inside that shared arena.
2. **Zero-Copy `CVPixelBuffer` (`IOSurface`):** Vision image buffers backed by an `IOSurface` are exported directly via syscall 599 `SCM_RIGHTS` (`SIMML_DTYPE_BGRA8_IOSURFACE`).
3. **Fail-Closed CPU CoreML Fallback:** If `mlrt` is unreachable or returns `SIMML_ERR_UNSUPPORTED` for a model/op, `libsimml` permanently marks that `MLModel` instance for native Apple CPU CoreML fallback with zero errors.

## Environment Variables

- `X86SIM_ML_OFFLOAD=1` — opt-in activation (default `0`, completely inert)
- `X86SIM_ML_SOCK=/path/to/mlrt.sock` — Unix socket to host `darwinkit-mlrt` daemon
- `X86SIM_ML_ARENA_MB=64` — shared `MAP_SHARED` slab arena size in MiB (`4..1024`)
- `X86SIM_ML_TRACE=1` — verbose stderr diagnostics
