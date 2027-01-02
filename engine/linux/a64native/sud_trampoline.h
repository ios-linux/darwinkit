// Wave T (E3 / FEAT-T-A64): PR_SET_SYSCALL_USER_DISPATCH SIGSYS/SIGTRAP runtime,
// raw ARM64 ASM tpidr_el0-swap trampoline contract, x86-64->aarch64 syscall LUT,
// Darwin svc #0x80 trap dispatcher table, and 24 MHz cntpct_el0 scaling.
#pragma once

#include "a64_insn_codec.h"

#include <cstddef>
#include <cstdint>

namespace a64native {

// Linux PR_SET_SYSCALL_USER_DISPATCH constants (kernel >= 5.11).
inline constexpr int kPrSetSyscallUserDispatch   = 59;
inline constexpr unsigned long kPrSysDispatchOff = 0ul;
inline constexpr unsigned long kPrSysDispatchOn  = 1ul;
inline constexpr uint8_t kSudAllow               = 0u;
inline constexpr uint8_t kSudBlock               = 1u;

inline constexpr size_t kMaxNativeThreads        = 256u;

// Per-thread state accessed directly by `sud_trampoline_aarch64.S`.
// Field offsets are ABI-locked via static_assert below!
struct alignas(64) A64NativeThreadState {
    uint64_t host_tpidr_el0;    // +0x00: glibc/musl host TLS pointer
    uint64_t guest_tpidrro_el0; // +0x08: Apple _pthread_tsd_base (loaded into HW tpidr_el0 while in_guest == 1)
    uint64_t guest_tpidr_el0;   // +0x10: Apple guest tpidr_el0 shadow slot (os_cpu_number / xzone)
    volatile uint8_t sud_selector; // +0x18: 0 = ALLOW host syscalls, 1 = BLOCK -> SIGSYS
    volatile uint8_t in_guest;     // +0x19: 1 while HW tpidr_el0 == guest_tpidrro_el0
    uint8_t active;                // +0x1A: 1 while slot is registered in global table
    uint8_t pad0[5];               // +0x1B
    uint64_t host_cntfrq_hz;       // +0x20: hardware CNTFRQ_EL0 (Hz)
    uint64_t sud_traps;            // +0x28
    uint64_t darwin_syscalls;      // +0x30
    uint64_t darling_syscalls;     // +0x38
    uint64_t brk_emulations;       // +0x40
    uint64_t pad1[3];              // +0x48..0x5F (padded to 96 bytes -> 128 aligned)
};

static_assert(offsetof(A64NativeThreadState, host_tpidr_el0) == 0x00, "ASM offset mismatch");
static_assert(offsetof(A64NativeThreadState, guest_tpidrro_el0) == 0x08, "ASM offset mismatch");
static_assert(offsetof(A64NativeThreadState, guest_tpidr_el0) == 0x10, "ASM offset mismatch");
static_assert(offsetof(A64NativeThreadState, sud_selector) == 0x18, "ASM offset mismatch");
static_assert(offsetof(A64NativeThreadState, in_guest) == 0x19, "ASM offset mismatch");
static_assert(offsetof(A64NativeThreadState, active) == 0x1A, "ASM offset mismatch");
static_assert(sizeof(A64NativeThreadState) == 128u, "ASM stride mismatch (shift 7)");

// Translates Darling `svc #0xfffe` x86-64 Linux syscall numbers to native aarch64 Linux syscall numbers.
// Returns -1 if the x86-64 syscall has no direct 1:1 aarch64 number (handled via compat adapter such as
// open->openat or epoll_wait->epoll_pwait) or is unknown.
int64_t translate_x86_64_to_aarch64_syscall(int64_t x86_nr);

// Human-readable name for diagnostic logging.
const char* x86_64_syscall_name(int64_t x86_nr);

// Darwin `svc #0x80` trap result (x0 = return value, carry_err = true sets PSTATE.C on BSD errno).
struct DarwinTrapResult {
    int64_t x0 = 0;
    int64_t x1 = 0;
    bool carry_err = false;
};

using DarwinTrapFn = DarwinTrapResult (*)(int64_t num, const uint64_t args[6], A64NativeThreadState* slot);

// Registers an optional override handler for a Darwin BSD (>0) or Mach (<0) trap number.
bool register_darwin_bsd_trap(uint32_t bsd_nr, DarwinTrapFn fn);
bool register_darwin_mach_trap(uint32_t abs_mach_nr, DarwinTrapFn fn);

// Executes Darwin `svc #0x80` trap dispatch (BSD > 0, Mach < 0, ARM64 fast traps >= 0x80000000).
DarwinTrapResult dispatch_darwin_trap(int64_t x16, const uint64_t args[6], A64NativeThreadState* slot);

// Emulates a patched `BRK #0xA0xx..0xA5xx` instruction on register array `regs[31]` (`regs[31]` is xzr if rt==31).
bool emulate_patched_brk(uint32_t insn, uint64_t regs[31], A64NativeThreadState* slot, uint64_t host_cntpct);

// Thread slot registration & host runtime lifecycle.
A64NativeThreadState* allocate_thread_slot(uint64_t guest_tpidrro_el0, uint64_t guest_tpidr_el0);
void release_thread_slot(A64NativeThreadState* slot);

// Installs SIGSYS + SIGTRAP handlers (via raw ASM tpidr_el0-swap trampoline on aarch64 Linux) and enables
// PR_SET_SYSCALL_USER_DISPATCH excluding [allow_start, allow_start + allow_len).
// Returns 0 on success, -errno on failure (e.g., non-Linux or kernel < 5.11).
int install_sud_and_signal_handlers(uintptr_t allow_start, size_t allow_len, A64NativeThreadState* slot);
int disable_sud_for_current_thread();

// Reads hardware CNTPCT_EL0 and CNTFRQ_EL0 on aarch64 (portable fallback on x86_64 for unit tests).
uint64_t read_host_cntpct();
uint64_t read_host_cntfrq();

} // namespace a64native

// C-linkage symbols shared with `sud_trampoline_aarch64.S`.
extern "C" {
extern a64native::A64NativeThreadState g_a64native_threads[a64native::kMaxNativeThreads];

void a64native_sigsys_c_handler(int sig, void* siginfo, void* ucontext, a64native::A64NativeThreadState* slot);
void a64native_sigtrap_c_handler(int sig, void* siginfo, void* ucontext, a64native::A64NativeThreadState* slot);

#if defined(__aarch64__) && defined(__linux__)
void a64native_sigsys_entry(int sig, void* siginfo, void* ucontext);
void a64native_sigtrap_entry(int sig, void* siginfo, void* ucontext);
uint64_t a64native_enter_guest(void* guest_fn, uint64_t arg0, uint64_t arg1, a64native::A64NativeThreadState* slot);
#endif
}
