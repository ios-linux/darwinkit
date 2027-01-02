// Wave T (E3 / FEAT-T-A64): Exact ARM64 instruction decoder & patcher for bare-metal a64native execution.
// Covers:
//   - MRS Xt, TPIDRRO_EL0 (Apple _pthread_tsd_base) -> patched to MRS Xt, TPIDR_EL0 (0-trap fast path!)
//   - MRS Xt, TPIDR_EL0   (Apple os_cpu_number / xzone READ)  -> patched to BRK #(0xA100 | Rt)
//   - MSR TPIDR_EL0, Xt   (Apple guest TPIDR_EL0 WRITE)       -> patched to BRK #(0xA200 | Rt)
//   - MRS Xt, CNTPCT_EL0 / CNTVCT_EL0 / CNTFRQ_EL0            -> optionally patched to BRK #(0xA3xx..0xA5xx)
//   - SVC #0x80 (Darwin BSD/Mach trap) and SVC #0xFFFE (Darling x86-64 Linux host syscall)
#pragma once

#include <cstddef>
#include <cstdint>

namespace a64native {

// System register MRS/MSR base encodings (bits [31:5], Rt in bits [4:0]).
inline constexpr uint32_t kSysRegMask       = 0xFFFFFFE0u;
inline constexpr uint32_t kMrsTpidrroEl0    = 0xD53BD060u; // MRS Xt, TPIDRRO_EL0 (op0=3,op1=3,CRn=13,CRm=0,op2=3)
inline constexpr uint32_t kMrsTpidrEl0      = 0xD53BD040u; // MRS Xt, TPIDR_EL0   (op0=3,op1=3,CRn=13,CRm=0,op2=2)
inline constexpr uint32_t kMsrTpidrEl0      = 0xD51BD040u; // MSR TPIDR_EL0, Xt   (op0=3,op1=3,CRn=13,CRm=0,op2=2)
inline constexpr uint32_t kMrsCntpctEl0     = 0xD53BE020u; // MRS Xt, CNTPCT_EL0  (op0=3,op1=3,CRn=14,CRm=0,op2=1)
inline constexpr uint32_t kMrsCntvctEl0     = 0xD53BE040u; // MRS Xt, CNTVCT_EL0  (op0=3,op1=3,CRn=14,CRm=0,op2=2)
inline constexpr uint32_t kMrsCntfrqEl0     = 0xD53BE000u; // MRS Xt, CNTFRQ_EL0  (op0=3,op1=3,CRn=14,CRm=0,op2=0)

// SVC #imm16: 1101 0100 000 <imm16> 00001
inline constexpr uint32_t kSvcMask          = 0xFFE0001Fu;
inline constexpr uint32_t kSvcBase          = 0xD4000001u;
inline constexpr uint32_t kSvcDarwin0x80    = 0xD4001001u; // SVC #0x80
inline constexpr uint32_t kSvcDarling0xFFFE = 0xD41FFFC1u; // SVC #0xFFFE

// BRK #imm16: 1101 0100 001 <imm16> 00000
inline constexpr uint32_t kBrkMask          = 0xFFE0001Fu;
inline constexpr uint32_t kBrkBase          = 0xD4200000u;

// Structured BRK #imm16 opcodes used by a64native single-instruction in-place patcher.
// High byte selects emulated system-register action; low 5 bits hold ARM64 register Rt (0..31).
inline constexpr uint16_t kBrkKindMask      = 0xFF00u;
inline constexpr uint16_t kBrkRegMask       = 0x001Fu;
inline constexpr uint16_t kBrkMrsTpidrro    = 0xA000u;
inline constexpr uint16_t kBrkMrsTpidrRead  = 0xA100u;
inline constexpr uint16_t kBrkMsrTpidrWrite = 0xA200u;
inline constexpr uint16_t kBrkMrsCntpct     = 0xA300u;
inline constexpr uint16_t kBrkMrsCntvct     = 0xA400u;
inline constexpr uint16_t kBrkMrsCntfrq     = 0xA500u;

// Apple Silicon / iOS Mach absolute timebase frequency (24 MHz).
inline constexpr uint64_t kAppleTimebaseHz  = 24000000ull;

enum class SiteKind : uint8_t {
    None = 0,
    MrsTpidrroEl0,
    MrsTpidrEl0,
    MsrTpidrEl0,
    SvcDarwin0x80,
    SvcDarling0xFFFE,
    SvcOther,
    MrsCntpctEl0,
    MrsCntvctEl0,
    MrsCntfrqEl0,
};

enum class PatchPolicy : uint8_t {
    // Fast-path mode: hardware TPIDR_EL0 holds guest TPIDRRO_EL0 while in guest mode (swapped by ASM signal
    // trampoline on SIGSYS/SIGTRAP/SIGSEGV). MRS TPIDRRO_EL0 patches to 0-trap MRS TPIDR_EL0, while guest
    // MRS/MSR TPIDR_EL0 (both reads and writes!) patch to BRK #0xA1xx/#0xA2xx so they access shadow guest_tpidr_el0.
    DirectTpidrSwap = 0,
    // Diagnostic / fallback mode: trap every TPIDRRO_EL0 and TPIDR_EL0 read/write via BRK.
    TrapAll = 1,
};

inline constexpr uint32_t encode_mrs_tpidrro_el0(uint8_t rt) { return kMrsTpidrroEl0 | (rt & 31u); }
inline constexpr uint32_t encode_mrs_tpidr_el0(uint8_t rt)   { return kMrsTpidrEl0   | (rt & 31u); }
inline constexpr uint32_t encode_msr_tpidr_el0(uint8_t rt)   { return kMsrTpidrEl0   | (rt & 31u); }
inline constexpr uint32_t encode_mrs_cntpct_el0(uint8_t rt)  { return kMrsCntpctEl0  | (rt & 31u); }
inline constexpr uint32_t encode_mrs_cntvct_el0(uint8_t rt)  { return kMrsCntvctEl0  | (rt & 31u); }
inline constexpr uint32_t encode_mrs_cntfrq_el0(uint8_t rt)  { return kMrsCntfrqEl0  | (rt & 31u); }
inline constexpr uint32_t encode_svc(uint16_t imm16)         { return kSvcBase | (static_cast<uint32_t>(imm16) << 5); }
inline constexpr uint32_t encode_brk(uint16_t imm16)         { return kBrkBase | (static_cast<uint32_t>(imm16) << 5); }

inline constexpr bool is_svc(uint32_t insn, uint16_t* imm_out = nullptr) {
    if ((insn & kSvcMask) != kSvcBase) return false;
    if (imm_out) *imm_out = static_cast<uint16_t>((insn >> 5) & 0xFFFFu);
    return true;
}

inline constexpr bool is_brk(uint32_t insn, uint16_t* imm_out = nullptr) {
    if ((insn & kBrkMask) != kBrkBase) return false;
    if (imm_out) *imm_out = static_cast<uint16_t>((insn >> 5) & 0xFFFFu);
    return true;
}

inline constexpr uint8_t sysreg_rt(uint32_t insn) {
    return static_cast<uint8_t>(insn & 31u);
}

inline constexpr SiteKind classify_insn(uint32_t insn) {
    const uint32_t sys = insn & kSysRegMask;
    if (sys == kMrsTpidrroEl0) return SiteKind::MrsTpidrroEl0;
    if (sys == kMrsTpidrEl0)   return SiteKind::MrsTpidrEl0;
    if (sys == kMsrTpidrEl0)   return SiteKind::MsrTpidrEl0;
    if (sys == kMrsCntpctEl0)  return SiteKind::MrsCntpctEl0;
    if (sys == kMrsCntvctEl0)  return SiteKind::MrsCntvctEl0;
    if (sys == kMrsCntfrqEl0)  return SiteKind::MrsCntfrqEl0;
    if (insn == kSvcDarwin0x80)    return SiteKind::SvcDarwin0x80;
    if (insn == kSvcDarling0xFFFE) return SiteKind::SvcDarling0xFFFE;
    if ((insn & kSvcMask) == kSvcBase) return SiteKind::SvcOther;
    return SiteKind::None;
}

// Computes the single-instruction replacement for a classified instruction.
// Returns true if `insn` should be patched and writes the replacement to `*out_insn`.
inline constexpr bool compute_patch_insn(uint32_t insn, PatchPolicy policy, bool patch_timers, uint32_t* out_insn) {
    if (!out_insn) return false;
    const SiteKind kind = classify_insn(insn);
    const uint8_t rt = sysreg_rt(insn);
    switch (kind) {
        case SiteKind::MrsTpidrroEl0:
            *out_insn = (policy == PatchPolicy::DirectTpidrSwap)
                            ? encode_mrs_tpidr_el0(rt)
                            : encode_brk(static_cast<uint16_t>(kBrkMrsTpidrro | rt));
            return true;
        case SiteKind::MrsTpidrEl0:
            *out_insn = encode_brk(static_cast<uint16_t>(kBrkMrsTpidrRead | rt));
            return true;
        case SiteKind::MsrTpidrEl0:
            *out_insn = encode_brk(static_cast<uint16_t>(kBrkMsrTpidrWrite | rt));
            return true;
        case SiteKind::MrsCntpctEl0:
            if (!patch_timers) return false;
            *out_insn = encode_brk(static_cast<uint16_t>(kBrkMrsCntpct | rt));
            return true;
        case SiteKind::MrsCntvctEl0:
            if (!patch_timers) return false;
            *out_insn = encode_brk(static_cast<uint16_t>(kBrkMrsCntvct | rt));
            return true;
        case SiteKind::MrsCntfrqEl0:
            if (!patch_timers) return false;
            *out_insn = encode_brk(static_cast<uint16_t>(kBrkMrsCntfrq | rt));
            return true;
        default:
            return false;
    }
}

// Overflow-free exact scaling of a 64-bit hardware counter tick at `host_freq_hz` to Apple's 24 MHz timebase.
inline constexpr uint64_t scale_cntpct_to_24mhz(uint64_t ticks, uint64_t host_freq_hz) {
    if (host_freq_hz == 0 || host_freq_hz == kAppleTimebaseHz) return ticks;
    const uint64_t q = ticks / host_freq_hz;
    const uint64_t r = ticks % host_freq_hz;
    // r < host_freq_hz; for any realistic host_freq_hz <= 4 GHz, r * 24e6 < 9.6e16 < UINT64_MAX (1.84e19).
    // Guard extreme synthetic host_freq_hz (> 7e11 Hz) with halving so overflow is impossible.
    uint64_t num = r;
    uint64_t den = host_freq_hz;
    while (num > (UINT64_MAX / kAppleTimebaseHz)) {
        num >>= 1;
        den >>= 1;
    }
    const uint64_t frac = den ? (num * kAppleTimebaseHz) / den : 0;
    return q * kAppleTimebaseHz + frac;
}

inline void flush_icache_range(void* start, size_t len) {
    if (!start || len == 0) return;
#if defined(__aarch64__) && (defined(__GNUC__) || defined(__clang__))
    char* begin = static_cast<char*>(start);
    char* end = begin + len;
    __builtin___clear_cache(begin, end);
#else
    (void)start;
    (void)len;
#endif
}

} // namespace a64native
