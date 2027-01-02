// Wave T (E3 / FEAT-T-A64): Raw ARM64 ASM signal & guest-entry trampolines.
// CRITICAL SAFETY INVARIANT (P2-14):
// While executing bare-metal iOS ARM64 code, hardware TPIDR_EL0 holds the guest's Apple TPIDRRO_EL0
// (_pthread_tsd_base) so patched `mrs Xt, tpidr_el0` executes in 1 cycle with zero traps.
// Whenever a SIGSYS (PR_SET_SYSCALL_USER_DISPATCH) or SIGTRAP (patched tpidr_el0/timer BRK) arrives,
// glibc's C runtime (`errno`, `-fstack-protector` stack canary, TLS) CANNOT run until hardware TPIDR_EL0
// is restored to `slot->host_tpidr_el0` AND `slot->sud_selector` is set to 0 (ALLOW).
// These assembly stubs perform that swap WITHOUT touching TLS or making any syscall!
//
// Struct layout (verified by static_assert in sud_trampoline.h):
//   sizeof(A64NativeThreadState) = 128 (1 << 7)
//   +0x00: host_tpidr_el0    (u64)
//   +0x08: guest_tpidrro_el0 (u64)
//   +0x10: guest_tpidr_el0   (u64)
//   +0x18: sud_selector      (u8)
//   +0x19: in_guest          (u8)
//   +0x1A: active            (u8)

#if defined(__aarch64__) && defined(__linux__)

.text
.align 4

// Helper: find A64NativeThreadState* matching current hardware TPIDR_EL0 in x9.
// Inputs:  x9 = current tpidr_el0
// Outputs: x10 = matching slot pointer (or 0 if not found), w11 = 1 if matched guest_tpidrro_el0 else 0.
// Clobbers: x10, x11, x12, x13, x14.
.macro FIND_SLOT_BY_TPIDR
    adrp    x10, g_a64native_threads
    add     x10, x10, :lo12:g_a64native_threads
    mov     x12, #256
    mov     w11, #0
1:
    ldrb    w13, [x10, #0x1A]         // slot->active
    cbz     w13, 2f
    ldr     x14, [x10, #0x08]         // slot->guest_tpidrro_el0
    cmp     x14, x9
    b.eq    3f
    ldr     x14, [x10, #0x00]         // slot->host_tpidr_el0
    cmp     x14, x9
    b.eq    4f
2:
    add     x10, x10, #128
    subs    x12, x12, #1
    b.ne    1b
    mov     x10, #0
    b       5f
3:
    mov     w11, #1                   // matched guest TLS -> must swap to host_tpidr_el0!
    b       5f
4:
    mov     w11, #0                   // already on host TLS
5:
.endm

// Shared signal entry wrapper macro.
.macro DEFINE_SIGNAL_TRAMPOLINE entry_sym, c_handler_sym
.global \entry_sym
.type \entry_sym, %function
\entry_sym:
    // Save frame + callee-saved registers used across C call (16-byte aligned stack).
    stp     x29, x30, [sp, #-48]!
    mov     x29, sp
    stp     x19, x20, [sp, #16]
    stp     x21, x22, [sp, #32]

    // Preserve signal args (x0=sig, x1=siginfo, x2=ucontext) across table scan? Table scan only clobbers x9..x14.
    mrs     x19, tpidr_el0            // x19 = entry TPIDR_EL0
    mov     x9, x19
    FIND_SLOT_BY_TPIDR                // x10 = slot*, w11 = was_guest
    mov     x20, x10                  // x20 = slot*
    mov     w21, w11                  // w21 = was_guest
    mov     w22, #0                   // w22 = saved sud_selector

    cbz     x20, 10f                  // No registered slot -> call C handler directly
    ldrb    w22, [x20, #0x18]         // Save previous sud_selector
    strb    wzr, [x20, #0x18]         // sud_selector = ALLOW (0) while in host C handler

    cbz     w21, 10f                  // Already on host TPIDR_EL0
    ldr     x14, [x20, #0x00]         // x14 = slot->host_tpidr_el0
    msr     tpidr_el0, x14            // Restore glibc host TLS BEFORE entering C!
    isb
    strb    wzr, [x20, #0x19]         // in_guest = 0

10:
    mov     x3, x20                   // 4th arg: A64NativeThreadState* slot
    bl      \c_handler_sym

    // Restore guest TPIDR_EL0 & sud_selector if we interrupted guest execution.
    cbz     x20, 11f
    cbz     w21, 12f
    // Reload guest_tpidrro_el0 from slot (in case thread_set_tsd_base updated it during SIGSYS!)
    ldr     x14, [x20, #0x08]
    msr     tpidr_el0, x14
    isb
    mov     w13, #1
    strb    w13, [x20, #0x19]         // in_guest = 1
12:
    strb    w22, [x20, #0x18]         // Restore sud_selector (BLOCK=1 if interrupted guest)

11:
    ldp     x21, x22, [sp, #32]
    ldp     x19, x20, [sp, #16]
    ldp     x29, x30, [sp], #48
    ret
.size \entry_sym, .-\entry_sym
.endm

DEFINE_SIGNAL_TRAMPOLINE a64native_sigsys_entry, a64native_sigsys_c_handler
DEFINE_SIGNAL_TRAMPOLINE a64native_sigtrap_entry, a64native_sigtrap_c_handler

// uint64_t a64native_enter_guest(void* guest_fn, uint64_t arg0, uint64_t arg1, A64NativeThreadState* slot)
//   x0 = guest_fn, x1 = arg0, x2 = arg1, x3 = slot
.global a64native_enter_guest
.type a64native_enter_guest, %function
a64native_enter_guest:
    stp     x29, x30, [sp, #-32]!
    mov     x29, sp
    stp     x19, x20, [sp, #16]

    mov     x19, x3                   // x19 = slot*
    mov     x20, x0                   // x20 = guest_fn

    // Snapshot current host TPIDR_EL0 and install guest_tpidrro_el0 into hardware TPIDR_EL0.
    mrs     x9, tpidr_el0
    str     x9, [x19, #0x00]          // slot->host_tpidr_el0 = host TLS
    ldr     x10, [x19, #0x08]         // x10 = slot->guest_tpidrro_el0
    msr     tpidr_el0, x10
    isb

    mov     w11, #1
    strb    w11, [x19, #0x19]         // slot->in_guest = 1
    strb    w11, [x19, #0x18]         // slot->sud_selector = BLOCK (1)

    // Call guest_fn(arg0, arg1)
    mov     x0, x1
    mov     x1, x2
    blr     x20

    // Immediately switch back to host mode: ALLOW host syscalls + restore host TPIDR_EL0.
    strb    wzr, [x19, #0x18]         // slot->sud_selector = ALLOW (0)
    strb    wzr, [x19, #0x19]         // slot->in_guest = 0
    ldr     x9, [x19, #0x00]
    msr     tpidr_el0, x9
    isb

    ldp     x19, x20, [sp, #16]
    ldp     x29, x30, [sp], #32
    ret
.size a64native_enter_guest, .-a64native_enter_guest

.section .note.GNU-stack,"",%progbits

#endif
