// x86Sim Wave R (E4, #133): Swift 5/6 ARM64 Inline ARC Fast Paths (swift_retain, swift_release,
// swift_bridgeObjectRetain, swift_bridgeObjectRelease).
//
// Honors exact Swift 6 64-bit InlineRefCountBits ABI (verified in P2-14):
//   bit  0     : PureSwiftDealloc (MUST be 1 on fast path; 0 = ObjC-bridged class -> fallback!)
//   bits 1..31 : UnownedRefCount  (initial value = 1 -> bits = 0x3 on newly allocated HeapObject!)
//   bit  32    : IsDeiniting      (1 -> fallback)
//   bits 33..62: StrongExtraRefCount (step = 1ULL << 33)
//   bit  63    : UseSlowRC        (1 -> side table or immortal -> fallback)
//
// Gated behind X86SIM_A64_SWIFT_ARC=1 (default OFF) for falsifiable E4 measurement.
#pragma once

#include <atomic>
#include <cstdint>
#if defined(_MSC_VER)
#include <intrin.h>
#endif

namespace a64::swift_arc {

constexpr uint64_t kPureSwiftDeallocBit = 1ull << 0;
constexpr uint64_t kUnownedRefCountShift = 1u;
constexpr uint64_t kUnownedRefCountMask = 0x7fffffffull << kUnownedRefCountShift;
// Newly allocated swift_allocObject initializes refCounts to 0x3 (PureSwiftDealloc=1 | UnownedRC=1).
constexpr uint64_t kInitialRefCounts = kPureSwiftDeallocBit | (1ull << kUnownedRefCountShift);
constexpr uint64_t kIsDeinitingBit = 1ull << 32;
constexpr uint64_t kStrongExtraRefCountShift = 33u;
constexpr uint64_t kStrongExtraRefCountStep = 1ull << kStrongExtraRefCountShift;
constexpr uint64_t kStrongExtraRefCountMask = 0x3fffffffull << kStrongExtraRefCountShift;
constexpr uint64_t kUseSlowRCBit = 1ull << 63;
// Bridge object tag bits [63:61] (ObjC tagged pointer / bridged native / verbatim flags).
constexpr uint64_t kSwiftBridgeTagMask = 0xE000000000000000ull;
constexpr uint64_t kTbiMask = 0x00ffffffffffffffull;
constexpr uint64_t kRefCountOffset = 8u;

enum class ArcFastResult : uint8_t {
    FastHandled = 0,          // Updated refcount atomically (or obj == nil); return directly to LR.
    FastNil = 1,              // obj == 0; fast no-op, return directly to LR.
    FallbackTagged = 2,       // Tagged / bridged object bits set -> emit_replay_w0_fallback.
    FallbackNotPureSwift = 3, // PureSwiftDealloc == 0 (ObjC-bridged Swift class) -> fallback.
    FallbackSlowOrImmortal = 4, // UseSlowRC == 1 (side table or immortal) -> fallback.
    FallbackDeiniting = 5,    // IsDeiniting == 1 -> fallback.
    FallbackOverflow = 6,     // StrongExtraRefCount would overflow into UseSlowRC -> fallback.
    FallbackDealloc = 7,      // Release decremented StrongExtraRefCount from 0 (needs deinit) -> fallback.
    FallbackContended = 8,    // CAS contention retry budget exhausted -> fallback.
};

inline bool is_fast_handled(ArcFastResult r) {
    return r == ArcFastResult::FastHandled || r == ArcFastResult::FastNil;
}

inline uint64_t initial_heap_refcounts() { return kInitialRefCounts; }

inline uint64_t strong_extra_count(uint64_t bits) {
    return (bits & kStrongExtraRefCountMask) >> kStrongExtraRefCountShift;
}

namespace detail {

inline uint64_t atomic_load_u64_relaxed(uint64_t *p) {
#if defined(__cpp_lib_atomic_ref) && __cpp_lib_atomic_ref >= 201806L
    return std::atomic_ref<uint64_t>(*p).load(std::memory_order_relaxed);
#elif defined(_MSC_VER)
    return static_cast<uint64_t>(_InterlockedOr64(reinterpret_cast<volatile long long *>(p), 0));
#else
    return __atomic_load_n(p, __ATOMIC_RELAXED);
#endif
}

inline bool atomic_cas_u64(uint64_t *p, uint64_t &expected, uint64_t desired, std::memory_order success_ord) {
#if defined(__cpp_lib_atomic_ref) && __cpp_lib_atomic_ref >= 201806L
    return std::atomic_ref<uint64_t>(*p).compare_exchange_strong(expected, desired, success_ord,
                                                                 std::memory_order_relaxed);
#elif defined(_MSC_VER)
    (void)success_ord;
    const long long prev = _InterlockedCompareExchange64(reinterpret_cast<volatile long long *>(p),
                                                         static_cast<long long>(desired),
                                                         static_cast<long long>(expected));
    const uint64_t prev_u = static_cast<uint64_t>(prev);
    if (prev_u == expected) return true;
    expected = prev_u;
    return false;
#else
    const int mo = (success_ord == std::memory_order_acq_rel) ? __ATOMIC_ACQ_REL : __ATOMIC_RELAXED;
    return __atomic_compare_exchange_n(p, &expected, desired, /*weak=*/false, mo, __ATOMIC_RELAXED);
#endif
}

}  // namespace detail

// Fast-path atomic swift_retain / swift_bridgeObjectRetain on a 64-bit refCounts word.
// Caller supplies the address of *(uint64_t*)((obj & kTbiMask) + kRefCountOffset) after nil/tag checks,
// or passes nullptr to test nil/tag rejection.
inline ArcFastResult try_swift_retain_word(uint64_t obj, bool is_bridge, uint64_t *rc_word) {
    if (obj == 0) return ArcFastResult::FastNil;
    if (is_bridge) {
        if ((obj & kSwiftBridgeTagMask) != 0) return ArcFastResult::FallbackTagged;
    } else {
        if (static_cast<int64_t>(obj) < 0) return ArcFastResult::FallbackTagged;
    }
    if (!rc_word) return ArcFastResult::FallbackTagged;

    uint64_t bits = detail::atomic_load_u64_relaxed(rc_word);
    for (int tries = 0; tries < 4; tries++) {
        if ((bits & kPureSwiftDeallocBit) == 0) return ArcFastResult::FallbackNotPureSwift;
        if ((bits & kUseSlowRCBit) != 0) return ArcFastResult::FallbackSlowOrImmortal;
        if ((bits & kIsDeinitingBit) != 0) return ArcFastResult::FallbackDeiniting;
        const uint64_t next = bits + kStrongExtraRefCountStep;
        if ((next & kUseSlowRCBit) != 0) return ArcFastResult::FallbackOverflow;
        if (detail::atomic_cas_u64(rc_word, bits, next, std::memory_order_relaxed)) {
            return ArcFastResult::FastHandled;
        }
    }
    return ArcFastResult::FallbackContended;
}

// Fast-path atomic swift_release / swift_bridgeObjectRelease on a 64-bit refCounts word.
// Uses ACQ_REL ordering on the decrement so prior writes to object fields happen-before any
// subsequent thread observing StrongExtraRefCount == 0 and running deinit.
inline ArcFastResult try_swift_release_word(uint64_t obj, bool is_bridge, uint64_t *rc_word) {
    if (obj == 0) return ArcFastResult::FastNil;
    if (is_bridge) {
        if ((obj & kSwiftBridgeTagMask) != 0) return ArcFastResult::FallbackTagged;
    } else {
        if (static_cast<int64_t>(obj) < 0) return ArcFastResult::FallbackTagged;
    }
    if (!rc_word) return ArcFastResult::FallbackTagged;

    uint64_t bits = detail::atomic_load_u64_relaxed(rc_word);
    for (int tries = 0; tries < 4; tries++) {
        if ((bits & kPureSwiftDeallocBit) == 0) return ArcFastResult::FallbackNotPureSwift;
        if ((bits & kUseSlowRCBit) != 0) return ArcFastResult::FallbackSlowOrImmortal;
        if ((bits & kIsDeinitingBit) != 0) return ArcFastResult::FallbackDeiniting;
        if ((bits & kStrongExtraRefCountMask) == 0) return ArcFastResult::FallbackDealloc;
        const uint64_t next = bits - kStrongExtraRefCountStep;
        if (detail::atomic_cas_u64(rc_word, bits, next, std::memory_order_acq_rel)) {
            return ArcFastResult::FastHandled;
        }
    }
    return ArcFastResult::FallbackContended;
}

// Validates whether the first A64 instruction w0 of a libswiftCore ARC entry function can be
// faithfully replayed on the fallback path (mirrors dynarmic's emit_replay_w0_fallback contract).
inline bool swift_arc_w0_supported(uint32_t w0) {
    return w0 == 0xd503237fu || w0 == 0xd503245fu ||          // pacibsp / bti c
           (w0 & 0xff8003ffu) == 0xd10003ffu ||               // sub sp, sp, #imm12{, lsl #12}
           (w0 & 0xffc003e0u) == 0xa98003e0u ||               // stp Xt, Xt2, [sp, #simm7]!
           (w0 & 0xffc003e0u) == 0xa90003e0u ||               // stp Xt, Xt2, [sp, #simm7]
           (w0 & 0xffe0ffe0u) == 0xaa0003e0u ||               // mov Xd, Xm
           (w0 & 0xffc00000u) == 0xf9400000u ||               // ldr Xt, [Xn, #uimm12*8]
           (w0 & 0xfe000000u) == 0xb4000000u ||               // cbz / cbnz Xt, #simm19
           (w0 & 0x7e000000u) == 0x36000000u ||               // tbz / tbnz Xt/Wt, #bit, #simm14
           (w0 & 0x9f000000u) == 0x90000000u ||               // adrp Xd, #imm
           (w0 & 0xfc000000u) == 0x14000000u;                 // b #simm26
}

// Abstract guest-register/memory adapter for emit_replay_w0_fallback (used by both swift_arc.cpp
// and host C++ unit tests without requiring a live Dynarmic::A64::Jit).
template <typename StateAdapter>
inline bool emit_replay_w0_fallback(StateAdapter &st, uint64_t entry_pc, uint32_t w0) {
    uint64_t next_pc = entry_pc + 4;
    if (w0 == 0xd503237fu || w0 == 0xd503245fu) {
        // pacibsp / bti c: architectural no-op in userland simulator without PAC keys.
    } else if ((w0 & 0xff8003ffu) == 0xd10003ffu) {
        uint64_t imm = (w0 >> 10) & 0xfffu;
        if ((w0 >> 22) & 1u) imm <<= 12;
        st.set_sp(st.sp() - imm);
    } else if ((w0 & 0xffc003e0u) == 0xa98003e0u) {
        const int rt = static_cast<int>(w0 & 31u);
        const int rt2 = static_cast<int>((w0 >> 10) & 31u);
        const int32_t simm7 = static_cast<int32_t>((w0 >> 15) << 25) >> 25;
        const uint64_t nsp = st.sp() + static_cast<uint64_t>(static_cast<int64_t>(simm7) * 8);
        st.set_sp(nsp);
        st.wr64(nsp, rt == 31 ? 0 : st.x(rt));
        st.wr64(nsp + 8, rt2 == 31 ? 0 : st.x(rt2));
    } else if ((w0 & 0xffc003e0u) == 0xa90003e0u) {
        const int rt = static_cast<int>(w0 & 31u);
        const int rt2 = static_cast<int>((w0 >> 10) & 31u);
        const int32_t simm7 = static_cast<int32_t>((w0 >> 15) << 25) >> 25;
        const uint64_t addr = st.sp() + static_cast<uint64_t>(static_cast<int64_t>(simm7) * 8);
        st.wr64(addr, rt == 31 ? 0 : st.x(rt));
        st.wr64(addr + 8, rt2 == 31 ? 0 : st.x(rt2));
    } else if ((w0 & 0xffe0ffe0u) == 0xaa0003e0u) {
        const int rd = static_cast<int>(w0 & 31u);
        const int rm = static_cast<int>((w0 >> 16) & 31u);
        if (rd != 31) st.set_x(rd, rm == 31 ? 0 : st.x(rm));
    } else if ((w0 & 0xffc00000u) == 0xf9400000u) {
        const int rt = static_cast<int>(w0 & 31u);
        const int rn = static_cast<int>((w0 >> 5) & 31u);
        const uint64_t off = static_cast<uint64_t>((w0 >> 10) & 0xfffu) * 8u;
        const uint64_t base = rn == 31 ? st.sp() : st.x(rn);
        if (rt != 31) st.set_x(rt, st.rd64(base + off));
    } else if ((w0 & 0xfe000000u) == 0xb4000000u) {
        const int rt = static_cast<int>(w0 & 31u);
        const bool is_cbnz = ((w0 >> 24) & 1u) != 0;
        const int32_t simm19 = static_cast<int32_t>((w0 >> 5) << 13) >> 13;
        const uint64_t val = rt == 31 ? 0 : st.x(rt);
        if (is_cbnz ? (val != 0) : (val == 0)) {
            next_pc = entry_pc + static_cast<uint64_t>(static_cast<int64_t>(simm19) * 4);
        }
    } else if ((w0 & 0x7e000000u) == 0x36000000u) {
        const int rt = static_cast<int>(w0 & 31u);
        const bool is_tbnz = ((w0 >> 24) & 1u) != 0;
        const uint32_t bit = (((w0 >> 31) & 1u) << 5) | ((w0 >> 19) & 0x1fu);
        const int32_t simm14 = static_cast<int32_t>((w0 >> 5) << 18) >> 18;
        const uint64_t val = rt == 31 ? 0 : st.x(rt);
        const bool set = ((val >> bit) & 1u) != 0;
        if (is_tbnz ? set : !set) {
            next_pc = entry_pc + static_cast<uint64_t>(static_cast<int64_t>(simm14) * 4);
        }
    } else if ((w0 & 0x9f000000u) == 0x90000000u) {
        const int rd = static_cast<int>(w0 & 31u);
        const int64_t imm =
            (static_cast<int64_t>(static_cast<int32_t>((((w0 >> 5) & 0x7ffffu) << 2) | ((w0 >> 29) & 3u)) << 11) >> 11)
            << 12;
        if (rd != 31) st.set_x(rd, (entry_pc & ~0xfffull) + static_cast<uint64_t>(imm));
    } else if ((w0 & 0xfc000000u) == 0x14000000u) {
        const int32_t simm26 = static_cast<int32_t>((w0 & 0x3ffffffu) << 6) >> 6;
        next_pc = entry_pc + static_cast<uint64_t>(static_cast<int64_t>(simm26) * 4);
    } else {
        return false;
    }
    st.set_pc(next_pc);
    return true;
}

}  // namespace a64::swift_arc
