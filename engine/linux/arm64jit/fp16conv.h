// Half-precision conversions in integer arithmetic. clang lowers _Float16 casts on x86-64 without AVX512-FP16 to
// libgcc's soft-fp (__extendhfsf2, __truncsfhf2, __truncdfhf2), whose exception bookkeeping
// (__sfp_handle_exceptions) took ~60 % of the CPU of a video frame's 420f -> BGRA conversion (VideoToolbox's
// vt_Copy_420vf_rgb_BGRA_neon_fp16, all FEAT_FP16 vector code). These return the same bits as those casts: every
// half, every float and the double cases of fp16conv_test.cpp (halves, midpoints and their neighbours, random).
#pragma once
#include <cstdint>
#include <cstring>
#if defined(_MSC_VER)
#include <intrin.h>
#endif

namespace fp16conv {

inline int clz32(uint32_t m) {
#if defined(_MSC_VER)
    unsigned long idx = 0;
    _BitScanReverse(&idx, m);
    return 31 - static_cast<int>(idx);
#else
    return __builtin_clz(m);
#endif
}

// half -> float: exact
inline float h2f(uint16_t h) {
    const uint32_t s = (uint32_t)(h & 0x8000) << 16, e = (h >> 10) & 0x1f, m = h & 0x3ff;
    uint32_t u;
    if (e == 0x1f) u = s | 0x7f800000u | (m << 13) | (m ? 0x400000u : 0);  // infinity; NaN: payload kept, made quiet
    else if (e) u = s | ((e + 112) << 23) | (m << 13);
    else if (m) {  // subnormal: m * 2^-24, normalised
        const int k = clz32(m) - 21;
        u = s | ((uint32_t)(113 - k) << 23) | (((m << k) & 0x3ff) << 13);
    } else u = s;
    float f;
    memcpy(&f, &u, 4);
    return f;
}
// float -> half, round to nearest even
inline uint16_t f2h(float x) {
    uint32_t f;
    memcpy(&f, &x, 4);
    const uint16_t s = (uint16_t)((f >> 16) & 0x8000);
    f &= 0x7fffffffu;
    if (f >= 0x7f800000u) return s | (f == 0x7f800000u ? 0x7c00 : (0x7e00 | ((f >> 13) & 0x3ff)));  // inf; NaN quiet
    if (f >= 0x38800000u) {  // at least 2^-14: normal, or rounds up to infinity
        if (f >= 0x477ff000u) return s | 0x7c00;  // 65520 and above
        f += ((uint32_t)(15 - 127) << 23) + 0xfff + ((f >> 13) & 1);
        return s | (uint16_t)(f >> 13);
    }
    const int e = (int)(f >> 23);
    if (e < 102) return s;  // below 2^-25: zero
    const uint32_t m = (f & 0x7fffff) | 0x800000;
    const int sh = 126 - e;  // 14..24 bits dropped: units of 2^-24
    uint32_t q = m >> sh;
    const uint32_t rem = m & ((1u << sh) - 1), half = 1u << (sh - 1);
    q += rem > half || (rem == half && (q & 1));
    return s | (uint16_t)q;
}
// double -> half, round to nearest even
inline uint16_t d2h_rn(double x) {
    uint64_t d;
    memcpy(&d, &x, 8);
    const uint16_t s = (uint16_t)((d >> 48) & 0x8000);
    d &= 0x7fffffffffffffffull;
    if (d >= 0x7ff0000000000000ull)
        return s | (d == 0x7ff0000000000000ull ? 0x7c00 : (0x7e00 | (uint16_t)((d >> 42) & 0x3ff)));
    const int e = (int)(d >> 52);
    const uint64_t m = (d & 0xfffffffffffffull) | (e ? 0x10000000000000ull : 0);
    if (e >= 1009) {  // at least 2^-14
        if (d >= 0x40effe0000000000ull) return s | 0x7c00;  // 65520 and above
        uint64_t q = ((uint64_t)(e - 1008) << 10) | ((m >> 42) & 0x3ff);
        const uint64_t rem = m & ((1ull << 42) - 1), half = 1ull << 41;
        q += rem > half || (rem == half && (q & 1));
        return s | (uint16_t)q;
    }
    const int sh = 1051 - e;  // bits dropped for units of 2^-24 (43 and more)
    if (sh > 53) return s;  // below 2^-25 (a subnormal double too)
    uint64_t q = m >> sh;
    const uint64_t rem = m & ((1ull << sh) - 1), half = 1ull << (sh - 1);
    q += rem > half || (rem == half && (q & 1));
    return s | (uint16_t)q;
}

}  // namespace fp16conv
