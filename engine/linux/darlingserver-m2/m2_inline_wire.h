// x86Sim Wave R (E6): Shared C/C++ wire-format contract for:
//   1. Wave M2 inline small-payload cross-process `mach_msg` (<= 2 KiB inline inside Unix-socket
//      RPC frame, automatic `process_vm_{readv,writev}` fallback for > 2 KiB or OOL descriptors),
//   2. `kqchan` 16-byte `memfd`-backed shared state (`dserver_kqchan_mach_port_memfd_state_t`)
//      eliminating 4x `process_vm_{readv,writev}` per armed `EVFILT_MACHPORT` XPC wakeup, and
//   3. `dserver-shmring` lock-free `memfd` SPSC ring buffer with `eventfd` wakeup fallback for
//      stock Linux 6.6.x WSL2 compatibility (ZERO busy-spinning, honoring Rejected Ledger Inv 168).
#pragma once

#include <stdint.h>
#include <stddef.h>
#include <string.h>

#ifdef __cplusplus
#include <atomic>
extern "C" {
#endif

#define DSERVER_M2_WIRE_VERSION 2u
#define DSERVER_M2_INLINE_MAX 2048u

// Flags in dserver_rpc_mach_msg_m2_hdr_t::flags
#define DSERVER_M2_FLAG_INLINE_REQ  (1u << 0)  // Request carries inline mach_msg payload <= 2048 B
#define DSERVER_M2_FLAG_INLINE_REP  (1u << 1)  // Reply carries inline mach_msg payload <= 2048 B
#define DSERVER_M2_FLAG_HAS_OOL     (1u << 2)  // Complex OOL descriptor present -> fallback to process_vm_*
#define DSERVER_M2_FLAG_KQCHAN_SHM  (1u << 3)  // Kqchan armed/thread/seq lives in shared memfd

// Fixed 32-byte header preceding up to DSERVER_M2_INLINE_MAX payload bytes in Wave M2 RPC frames.
typedef struct dserver_rpc_mach_msg_m2_hdr {
    uint32_t version;        // DSERVER_M2_WIRE_VERSION
    uint32_t flags;          // DSERVER_M2_FLAG_*
    uint64_t remote_addr;    // Client VA for > 2 KiB fallback (process_vm_readv / writev)
    uint32_t send_size;      // Bytes sent from client (inline if <= DSERVER_M2_INLINE_MAX and !HAS_OOL)
    uint32_t rcv_size;       // Max reply bytes requested by client
    uint32_t seq;            // Monotonic RPC sequence number
    int32_t  mach_ret;       // Reply kern_return_t (0 = KERN_SUCCESS)
} dserver_rpc_mach_msg_m2_hdr_t;

// 16-byte shared-memfd state replacing 4x process_vm_{readv,writev} in darlingserver kqchan.cpp:726-793.
typedef struct dserver_kqchan_mach_port_memfd_state {
    uint32_t armed;          // 0 = disarmed, 1 = armed (atomic)
    uint32_t thread_port;    // Mach thread port awaiting inline delivery (atomic)
    uint64_t sequence;       // Monotonic delivery generation (atomic)
} dserver_kqchan_mach_port_memfd_state_t;

// Lock-free SPSC ring buffer header living at offset 0 of a shared memfd (`dserver-shmring`).
// Strict zero-spin policy: consumers sleep in blocking `read(eventfd)` / `FUTEX_WAIT` when empty
// and producers only signal `write(eventfd, 1)` when `consumer_sleeping != 0` (SEQ_CST Dekker pair,
// avoiding ARM64 store-load lost wakeups!).
#define DSERVER_SHMRING_MAGIC 0x4453524du  // "DSRM"
#define DSERVER_SHMRING_CAPACITY (256u * 1024u)  // 256 KiB power-of-two ring payload

typedef struct dserver_shmring_lane {
    uint32_t head;               // Producer write cursor (monotonically increasing byte offset)
    uint32_t producer_sleeping;  // 1 when producer is blocked waiting for free ring space
    uint8_t  pad0[56];           // Separate producer & consumer cache lines (64 B)
    uint32_t tail;               // Consumer read cursor (monotonically increasing byte offset)
    uint32_t consumer_sleeping;  // 1 when consumer is blocked on eventfd/futex
    uint8_t  pad1[56];
    uint8_t  data[DSERVER_SHMRING_CAPACITY];
} dserver_shmring_lane_t;

typedef struct dserver_shmring_pair {
    uint32_t magic;
    uint32_t version;
    uint32_t capacity;
    uint32_t closed;             // Non-zero closed sentinel (prevents P2-09 20 ms RpcRingLane shutdown stall!)
    uint8_t  pad[48];
    dserver_shmring_lane_t c2s;  // Client -> Server ring
    dserver_shmring_lane_t s2c;  // Server -> Client ring
} dserver_shmring_pair_t;

// 16-byte record header inside dserver_shmring_lane_t::data (always 8-byte aligned).
typedef struct dserver_shmring_msg_hdr {
    uint32_t payload_len;
    uint32_t seq;
    uint32_t flags;
    int32_t  status;
} dserver_shmring_msg_hdr_t;

static inline uint32_t dserver_m2_align8(uint32_t n) {
    return (n + 7u) & ~7u;
}

static inline int dserver_m2_can_inline(uint32_t size, uint32_t flags) {
    return size <= DSERVER_M2_INLINE_MAX && (flags & DSERVER_M2_FLAG_HAS_OOL) == 0u;
}

#ifdef __cplusplus
}  // extern "C"
#endif
