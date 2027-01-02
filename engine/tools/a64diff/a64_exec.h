// Wave R (E16): ARM64 Differential Executors:
//   1. Native ARM64 silicon JIT-page executor (#if defined(__aarch64__) && defined(__linux__))
//   2. Built-in exact ARMv8 + FEAT_FP16 reference interpreter (with optional BMI2 LSR64 bug oracle
//      for deterministic regression testing!)
//   3. Optional Dynarmic::A64::Jit live executor (#ifdef A64DIFF_WITH_DYNARMIC)
#pragma once

#include "a64_isa.h"

#include <algorithm>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <memory>
#include <optional>
#include <vector>

#if defined(__aarch64__) && defined(__linux__)
#include <sys/mman.h>
#endif

#if defined(A64DIFF_WITH_DYNARMIC)
#include <dynarmic/interface/A64/a64.h>
#include <dynarmic/interface/A64/config.h>
#include <dynarmic/interface/exclusive_monitor.h>
#endif

namespace a64diff {

namespace detail {

inline float h2f(uint16_t h) {
    const uint32_t s = static_cast<uint32_t>(h & 0x8000u) << 16;
    const uint32_t e = (h >> 10) & 0x1fu;
    const uint32_t m = h & 0x3ffu;
    uint32_t u = 0;
    if (e == 0x1fu) u = s | 0x7f800000u | (m << 13) | (m ? 0x400000u : 0u);
    else if (e) u = s | ((e + 112u) << 23) | (m << 13);
    else if (m) {
        int k = 0;
        uint32_t mm = m;
        while ((mm & 0x400u) == 0) { mm <<= 1; k++; }
        u = s | (static_cast<uint32_t>(113 - k) << 23) | ((mm & 0x3ffu) << 13);
    } else u = s;
    float f = 0.0f;
    std::memcpy(&f, &u, 4);
    return f;
}

inline uint16_t f2h(float x) {
    uint32_t f = 0;
    std::memcpy(&f, &x, 4);
    const uint16_t s = static_cast<uint16_t>((f >> 16) & 0x8000u);
    f &= 0x7fffffffu;
    if (f >= 0x7f800000u) return static_cast<uint16_t>(s | (f == 0x7f800000u ? 0x7c00u : (0x7e00u | ((f >> 13) & 0x3ffu))));
    if (f >= 0x38800000u) {
        if (f >= 0x477ff000u) return static_cast<uint16_t>(s | 0x7c00u);
        f += (static_cast<uint32_t>(15 - 127) << 23) + 0xfffu + ((f >> 13) & 1u);
        return static_cast<uint16_t>(s | static_cast<uint16_t>(f >> 13));
    }
    const int e = static_cast<int>(f >> 23);
    if (e < 102) return s;
    const uint32_t m = (f & 0x7fffffu) | 0x800000u;
    const int sh = 126 - e;
    uint32_t q = m >> sh;
    const uint32_t rem = m & ((1u << sh) - 1u);
    const uint32_t half = 1u << (sh - 1);
    q += (rem > half || (rem == half && (q & 1u))) ? 1u : 0u;
    return static_cast<uint16_t>(s | static_cast<uint16_t>(q));
}

inline bool isnan_h(uint16_t h) { return (h & 0x7c00u) == 0x7c00u && (h & 0x03ffu) != 0; }
inline bool issnan_h(uint16_t h) { return isnan_h(h) && (h & 0x0200u) == 0; }

// Exact ARM64 FPProcessNaNs (FPCR.DN = 0), matching engine/linux/arm64jit/fp16.cpp:25-32:
// signaling NaN first (operand 1, then operand 2), then quiet NaN (operand 1, then operand 2),
// always forcing the quiet bit (0x0200) to 1.
inline uint16_t fp16_process_nans(uint16_t a, uint16_t b) {
    if (issnan_h(a)) return static_cast<uint16_t>(a | 0x0200u);
    if (issnan_h(b)) return static_cast<uint16_t>(b | 0x0200u);
    return static_cast<uint16_t>((isnan_h(a) ? a : b) | 0x0200u);
}

// double -> binary16, round-to-nearest-even (matches engine/linux/arm64jit/fp16conv.h::d2h_rn)
inline uint16_t d2h_rn(double x) {
    uint64_t d = 0;
    std::memcpy(&d, &x, 8);
    const uint16_t s = static_cast<uint16_t>((d >> 48) & 0x8000u);
    d &= 0x7fffffffffffffffull;
    if (d >= 0x7ff0000000000000ull) {
        return static_cast<uint16_t>(
            s | (d == 0x7ff0000000000000ull ? 0x7c00u : (0x7e00u | static_cast<uint16_t>((d >> 42) & 0x03ffu))));
    }
    const int e = static_cast<int>(d >> 52);
    const uint64_t m = (d & 0xfffffffffffffull) | (e ? 0x10000000000000ull : 0ull);
    if (e >= 1009) {
        if (d >= 0x40effe0000000000ull) return static_cast<uint16_t>(s | 0x7c00u);
        uint64_t q = (static_cast<uint64_t>(e - 1008) << 10) | ((m >> 42) & 0x3ffu);
        const uint64_t rem = m & ((1ull << 42) - 1ull);
        const uint64_t half = 1ull << 41;
        q += (rem > half || (rem == half && (q & 1u))) ? 1ull : 0ull;
        return static_cast<uint16_t>(s | static_cast<uint16_t>(q));
    }
    const int sh = 1051 - e;
    if (sh > 53) return s;
    uint64_t q = m >> sh;
    const uint64_t rem = m & ((1ull << sh) - 1ull);
    const uint64_t half = 1ull << (sh - 1);
    q += (rem > half || (rem == half && (q & 1u))) ? 1ull : 0ull;
    return static_cast<uint16_t>(s | static_cast<uint16_t>(q));
}

// Exact ARM64 FEAT_FP16 FADD / FSUB lane (RN mode, FPCR = 0), matching fp16.cpp:49-56 & 137:
// - NaN inputs go through FPProcessNaNs BEFORE negating operand 2 on FSUB.
// - Invalid operations (inf - inf) return ARM64 default NaN 0x7e00 (never x86 -NaN 0xfe00).
// - Exact zero sum is -0.0 (0x8000) iff both effective operands are -0.0; else +0.0 (0x0000).
inline uint16_t fp16_add_sub_lane(uint16_t x, uint16_t y, bool is_sub) {
    if (isnan_h(x) || isnan_h(y)) return fp16_process_nans(x, y);
    const uint16_t ye = is_sub ? static_cast<uint16_t>(y ^ 0x8000u) : y;
    const double r = static_cast<double>(h2f(x)) + static_cast<double>(h2f(ye));
    if (std::isnan(r)) return 0x7e00u;
    if (r == 0.0 && !((x & 0x7fffu) == 0 && (ye & 0x7fffu) == 0 && (x >> 15) == (ye >> 15))) return 0x0000u;
    return d2h_rn(r);
}

inline bool is_fp16_vec_add_sub(uint32_t w) {
    return (w & 0xffe0fc00u) == 0x4e401400u || (w & 0xffe0fc00u) == 0x4ec01400u;
}

inline void exec_fp16_vec_add_sub_lanes(uint32_t w, const uint64_t rn_v[2], const uint64_t rm_v[2],
                                        uint64_t rd_out[2]) {
    const bool is_sub = ((w >> 23) & 1u) != 0;
    uint16_t a[8], b[8], r[8];
    std::memcpy(a, rn_v, 16);
    std::memcpy(b, rm_v, 16);
    for (int k = 0; k < 8; k++) {
        r[k] = fp16_add_sub_lane(a[k], b[k], is_sub);
    }
    std::memcpy(rd_out, r, 16);
}

inline uint64_t ror64(uint64_t v, uint32_t sh) {
    sh &= 63u;
    return sh == 0 ? v : ((v >> sh) | (v << (64u - sh)));
}
inline uint32_t ror32(uint32_t v, uint32_t sh) {
    sh &= 31u;
    return sh == 0 ? v : ((v >> sh) | (v << (32u - sh)));
}

inline uint64_t shift_reg_val(bool sf, uint64_t v, uint32_t stype, uint32_t sh) {
    if (!sf) {
        uint32_t u = static_cast<uint32_t>(v);
        sh &= 31u;
        switch (stype & 3u) {
        case 0: return static_cast<uint64_t>(u << sh);
        case 1: return static_cast<uint64_t>(u >> sh);
        case 2: return static_cast<uint64_t>(static_cast<uint32_t>(static_cast<int32_t>(u) >> sh));
        default: return static_cast<uint64_t>(ror32(u, sh));
        }
    }
    sh &= 63u;
    switch (stype & 3u) {
    case 0: return v << sh;
    case 1: return v >> sh;
    case 2: return static_cast<uint64_t>(static_cast<int64_t>(v) >> sh);
    default: return ror64(v, sh);
    }
}

inline bool cond_holds(uint32_t nzcv, uint32_t cond) {
    const bool N = ((nzcv >> 31) & 1u) != 0;
    const bool Z = ((nzcv >> 30) & 1u) != 0;
    const bool C = ((nzcv >> 29) & 1u) != 0;
    const bool V = ((nzcv >> 28) & 1u) != 0;
    bool r = false;
    switch (cond >> 1) {
    case 0: r = Z; break;
    case 1: r = C; break;
    case 2: r = N; break;
    case 3: r = V; break;
    case 4: r = C && !Z; break;
    case 5: r = (N == V); break;
    case 6: r = (N == V) && !Z; break;
    default: r = true; break;
    }
    if ((cond & 1u) && (cond >> 1) != 7) r = !r;
    return r;
}

inline uint32_t add_flags_32(uint32_t a, uint32_t b, uint32_t carry_in, uint32_t &res) {
    const uint64_t sum = static_cast<uint64_t>(a) + static_cast<uint64_t>(b) + carry_in;
    res = static_cast<uint32_t>(sum);
    const bool N = (res >> 31) != 0;
    const bool Z = res == 0;
    const bool C = (sum >> 32) != 0;
    const bool V = (((a ^ res) & (b ^ res)) >> 31) != 0;
    return (static_cast<uint32_t>(N) << 31) | (static_cast<uint32_t>(Z) << 30) |
           (static_cast<uint32_t>(C) << 29) | (static_cast<uint32_t>(V) << 28);
}

inline uint32_t add_flags_64(uint64_t a, uint64_t b, uint64_t carry_in, uint64_t &res) {
    const uint64_t ab = a + b;
    const bool c1 = ab < a;
    res = ab + carry_in;
    const bool c2 = res < ab;
    const bool N = (res >> 63) != 0;
    const bool Z = res == 0;
    const bool C = c1 || c2;
    const bool V = (((a ^ res) & (b ^ res)) >> 63) != 0;
    return (static_cast<uint32_t>(N) << 31) | (static_cast<uint32_t>(Z) << 30) |
           (static_cast<uint32_t>(C) << 29) | (static_cast<uint32_t>(V) << 28);
}

inline uint64_t bitreverse64(uint64_t v) {
    uint64_t r = 0;
    for (int i = 0; i < 64; i++) r = (r << 1) | ((v >> i) & 1u);
    return r;
}

}  // namespace detail

// Pure IR-level helper directly testing dynarmic's LogicalShiftRight64 semantics (shift >= 64 -> 0,
// shift == 63 -> operand >> 63) vs the unpatched BMI2 off-by-one bug (shift >= 63 -> 0).
inline uint64_t ir_logical_shift_right_64(uint64_t operand, uint8_t shift, bool simulate_bmi2_bug = false) {
    if (simulate_bmi2_bug) {
        return shift >= 63 ? 0ull : (operand >> shift);
    }
    return shift >= 64 ? 0ull : (operand >> shift);
}

// Built-in faithful ARMv8 + FEAT_FP16 reference interpreter covering all a64_gen.h encodings.
inline CpuState exec_reference(const std::vector<uint32_t> &insns, const CpuState &in,
                               bool simulate_bmi2_lsr64_bug = false) {
    CpuState st = in;
    st.x[28] = 0;
    auto rd_x = [&](uint32_t r) -> uint64_t { return r == 31 ? 0ull : (r < 28 ? st.x[r] : 0ull); };
    auto wr_x = [&](uint32_t r, uint64_t v, bool sf) {
        if (r < 28) st.x[r] = sf ? v : static_cast<uint64_t>(static_cast<uint32_t>(v));
    };

    for (uint32_t w : insns) {
        if (w == 0xd503201fu) continue;
        const bool sf = (w >> 31) != 0;
        const uint32_t rd = w & 31u;
        const uint32_t rn = (w >> 5) & 31u;
        const uint32_t rm = (w >> 16) & 31u;

        if ((w & 0x7fe0f000u) == 0x1ac02000u) {
            const uint32_t op2 = (w >> 10) & 3u;
            const uint64_t a = rd_x(rn);
            const uint64_t b = rd_x(rm);
            uint64_t res = 0;
            if (sf) {
                const uint32_t sh = static_cast<uint32_t>(b & 63u);
                if (op2 == 0) res = a << sh;
                else if (op2 == 1) {
                    res = (simulate_bmi2_lsr64_bug && sh >= 63u) ? 0ull : (a >> sh);
                } else if (op2 == 2) res = static_cast<uint64_t>(static_cast<int64_t>(a) >> sh);
                else res = detail::ror64(a, sh);
            } else {
                const uint32_t a32 = static_cast<uint32_t>(a);
                const uint32_t sh = static_cast<uint32_t>(b & 31u);
                if (op2 == 0) res = static_cast<uint32_t>(a32 << sh);
                else if (op2 == 1) res = static_cast<uint32_t>(a32 >> sh);
                else if (op2 == 2) res = static_cast<uint32_t>(static_cast<int32_t>(a32) >> sh);
                else res = detail::ror32(a32, sh);
            }
            wr_x(rd, res, sf);
        } else if ((w & 0x1f000000u) == 0x11000000u) {
            const bool sub = ((w >> 30) & 1u) != 0;
            const bool setf = ((w >> 29) & 1u) != 0;
            const uint64_t imm = static_cast<uint64_t>((w >> 10) & 0xfffu) << (((w >> 22) & 1u) ? 12u : 0u);
            const uint64_t a = rd_x(rn);
            if (sf) {
                uint64_t res = 0;
                const uint32_t f = detail::add_flags_64(a, sub ? ~imm : imm, sub ? 1ull : 0ull, res);
                if (setf) st.nzcv = f;
                wr_x(rd, res, true);
            } else {
                uint32_t res = 0;
                const uint32_t im = static_cast<uint32_t>(imm);
                const uint32_t f = detail::add_flags_32(static_cast<uint32_t>(a), sub ? ~im : im, sub ? 1u : 0u, res);
                if (setf) st.nzcv = f;
                wr_x(rd, res, false);
            }
        } else if ((w & 0x1f200000u) == 0x0b000000u) {
            const bool sub = ((w >> 30) & 1u) != 0;
            const bool setf = ((w >> 29) & 1u) != 0;
            const uint32_t stype = (w >> 22) & 3u;
            const uint32_t imm6 = (w >> 10) & 63u;
            const uint64_t a = rd_x(rn);
            const uint64_t b = detail::shift_reg_val(sf, rd_x(rm), stype, imm6);
            if (sf) {
                uint64_t res = 0;
                const uint32_t f = detail::add_flags_64(a, sub ? ~b : b, sub ? 1ull : 0ull, res);
                if (setf) st.nzcv = f;
                wr_x(rd, res, true);
            } else {
                uint32_t res = 0;
                const uint32_t b32 = static_cast<uint32_t>(b);
                const uint32_t f = detail::add_flags_32(static_cast<uint32_t>(a), sub ? ~b32 : b32, sub ? 1u : 0u, res);
                if (setf) st.nzcv = f;
                wr_x(rd, res, false);
            }
        } else if ((w & 0x1f000000u) == 0x0a000000u) {
            const uint32_t opc = (w >> 29) & 3u;
            const uint32_t stype = (w >> 22) & 3u;
            const bool nbit = ((w >> 21) & 1u) != 0;
            const uint32_t imm6 = (w >> 10) & 63u;
            uint64_t a = sf ? rd_x(rn) : static_cast<uint32_t>(rd_x(rn));
            uint64_t b = detail::shift_reg_val(sf, rd_x(rm), stype, imm6);
            if (nbit) b = sf ? ~b : static_cast<uint32_t>(~b);
            uint64_t res = 0;
            if (opc == 0 || opc == 3) res = a & b;
            else if (opc == 1) res = a | b;
            else res = a ^ b;
            if (opc == 3) {
                const bool N = sf ? ((res >> 63) != 0) : ((static_cast<uint32_t>(res) >> 31) != 0);
                const bool Z = sf ? (res == 0) : (static_cast<uint32_t>(res) == 0);
                st.nzcv = (static_cast<uint32_t>(N) << 31) | (static_cast<uint32_t>(Z) << 30);
            }
            wr_x(rd, res, sf);
        } else if ((w & 0x3f800000u) == 0x13000000u) {
            const uint32_t opc = (w >> 29) & 3u;
            const uint32_t width = sf ? 64u : 32u;
            const uint32_t immr = (w >> 16) & (width - 1u);
            const uint32_t imms = (w >> 10) & (width - 1u);
            const uint64_t src = sf ? rd_x(rn) : static_cast<uint32_t>(rd_x(rn));
            uint64_t res = 0;
            if (imms >= immr) {
                const uint32_t len = imms - immr + 1u;
                const uint64_t mask = (len == 64u) ? ~0ull : ((1ull << len) - 1ull);
                res = (src >> immr) & mask;
                if (opc == 0 && len < width && ((res >> (len - 1u)) & 1u)) {
                    res |= ~mask;
                }
            } else {
                const uint32_t shift = width - immr;
                const uint32_t len = imms + 1u;
                const uint64_t mask = (len == 64u) ? ~0ull : ((1ull << len) - 1ull);
                res = (src & mask) << shift;
                if (opc == 0 && ((src >> imms) & 1u)) {
                    const uint32_t top_end = shift + len;
                    if (top_end < width) res |= (~0ull << top_end);
                }
            }
            wr_x(rd, res, sf);
        } else if ((w & 0x7fe00000u) == 0x1b000000u) {
            const bool sub = ((w >> 15) & 1u) != 0;
            const uint32_t ra = (w >> 10) & 31u;
            const uint64_t prod = rd_x(rn) * rd_x(rm);
            const uint64_t acc = rd_x(ra);
            wr_x(rd, sub ? (acc - prod) : (acc + prod), sf);
        } else if ((w & 0x7fe0f800u) == 0x1ac00800u) {
            const bool is_s = ((w >> 10) & 1u) != 0;
            uint64_t res = 0;
            if (sf) {
                const uint64_t a = rd_x(rn), b = rd_x(rm);
                if (b == 0) res = 0;
                else if (is_s) {
                    const int64_t sa = static_cast<int64_t>(a), sb = static_cast<int64_t>(b);
                    res = (sa == INT64_MIN && sb == -1) ? static_cast<uint64_t>(INT64_MIN) : static_cast<uint64_t>(sa / sb);
                } else res = a / b;
            } else {
                const uint32_t a = static_cast<uint32_t>(rd_x(rn)), b = static_cast<uint32_t>(rd_x(rm));
                if (b == 0) res = 0;
                else if (is_s) {
                    const int32_t sa = static_cast<int32_t>(a), sb = static_cast<int32_t>(b);
                    res = (sa == INT32_MIN && sb == -1) ? static_cast<uint32_t>(INT32_MIN) : static_cast<uint32_t>(sa / sb);
                } else res = a / b;
            }
            wr_x(rd, res, sf);
        } else if ((w & 0x3fe00800u) == 0x1a800000u) {
            const bool op = ((w >> 30) & 1u) != 0;
            const bool o2 = ((w >> 10) & 1u) != 0;
            const uint32_t cond = (w >> 12) & 15u;
            uint64_t res = 0;
            if (detail::cond_holds(st.nzcv, cond)) {
                res = rd_x(rn);
            } else {
                res = rd_x(rm);
                if (op) res = ~res;
                if (o2) res = res + 1u;
            }
            wr_x(rd, res, sf);
        } else if ((w & 0x7ffffc00u) >= 0x5ac00000u && (w & 0x7ffffc00u) <= 0x5ac01400u) {
            const uint32_t op = (w >> 10) & 7u;
            const uint64_t a = sf ? rd_x(rn) : static_cast<uint32_t>(rd_x(rn));
            uint64_t res = 0;
            if (op == 0) {
                res = sf ? detail::bitreverse64(a) : (detail::bitreverse64(a) >> 32);
            } else if (op == 1) {
                res = ((a & 0x00ff00ff00ff00ffull) << 8) | ((a & 0xff00ff00ff00ff00ull) >> 8);
            } else if (op == 2) {
                const uint32_t lo = static_cast<uint32_t>(a);
                const uint32_t hi = static_cast<uint32_t>(a >> 32);
                auto bs32 = [](uint32_t x) {
                    return ((x & 0xffu) << 24) | ((x & 0xff00u) << 8) | ((x & 0xff0000u) >> 8) | ((x >> 24) & 0xffu);
                };
                res = sf ? (static_cast<uint64_t>(bs32(hi)) << 32) | bs32(lo) : bs32(lo);
            } else if (op == 3) {
                for (int b = 0; b < 8; b++) res = (res << 8) | ((a >> (b * 8)) & 0xffu);
            } else if (op == 4) {
                const uint32_t bits = sf ? 64u : 32u;
                uint32_t cnt = 0;
                for (int b = static_cast<int>(bits) - 1; b >= 0; b--) {
                    if ((a >> b) & 1u) break;
                    cnt++;
                }
                res = cnt;
            } else if (op == 5) {
                const uint32_t bits = sf ? 64u : 32u;
                const uint64_t sign = (a >> (bits - 1u)) & 1u;
                uint32_t cnt = 0;
                for (int b = static_cast<int>(bits) - 2; b >= 0; b--) {
                    if (((a >> b) & 1u) != sign) break;
                    cnt++;
                }
                res = cnt;
            }
            wr_x(rd, res, sf);
        } else if ((w & 0xffc00000u) == 0xf9400000u || (w & 0xffc00000u) == 0xf9000000u) {
            const bool is_ldr = ((w >> 22) & 1u) != 0;
            const size_t off = static_cast<size_t>((w >> 10) & 0xfffu) * 8u;
            if (rn == 28 && off + 8 <= kScratchBytes) {
                if (is_ldr) {
                    uint64_t v = 0;
                    std::memcpy(&v, &st.mem[off], 8);
                    wr_x(rd, v, true);
                } else {
                    const uint64_t v = rd_x(rd);
                    std::memcpy(&st.mem[off], &v, 8);
                }
            }
        } else if ((w & 0xff200c00u) == 0x1e200800u) {
            const bool dbl = ((w >> 22) & 1u) != 0;
            const uint32_t op = (w >> 12) & 7u;
            if (!dbl) {
                uint32_t ab = 0, bb = 0;
                std::memcpy(&ab, &st.v[rn][0], 4);
                std::memcpy(&bb, &st.v[rm][0], 4);
                float a = 0, b = 0, r = 0;
                std::memcpy(&a, &ab, 4);
                std::memcpy(&b, &bb, 4);
                const bool a_nan = f32_bits_isnan(ab), b_nan = f32_bits_isnan(bb);
                const bool a_snan = f32_bits_issnan(ab), b_snan = f32_bits_issnan(bb);
                const auto fmax_num = [&]() -> float {
                    if (a == 0.0f && b == 0.0f) return (std::signbit(a) && std::signbit(b)) ? -0.0f : 0.0f;
                    return a > b ? a : b;
                };
                const auto fmin_num = [&]() -> float {
                    if (a == 0.0f && b == 0.0f) return (std::signbit(a) || std::signbit(b)) ? -0.0f : 0.0f;
                    return a < b ? a : b;
                };
                switch (op) {
                case 0: r = a * b; break;
                case 1: r = a / b; break;
                case 2: r = a + b; break;
                case 3: r = a - b; break;
                case 4: r = (a_nan || b_nan) ? NAN : fmax_num(); break;
                case 5: r = (a_nan || b_nan) ? NAN : fmin_num(); break;
                // ARM64 FMAXNM / FMINNM: signaling NaN ALWAYS propagates as qNaN; only qNaN yields the numeric operand!
                case 6: r = (a_snan || b_snan || (a_nan && b_nan)) ? NAN : (a_nan ? b : (b_nan ? a : fmax_num())); break;
                default: r = (a_snan || b_snan || (a_nan && b_nan)) ? NAN : (a_nan ? b : (b_nan ? a : fmin_num())); break;
                }
                uint32_t bits = 0;
                std::memcpy(&bits, &r, 4);
                st.v[rd][0] = bits;
                st.v[rd][1] = 0;
            } else {
                const uint64_t ab = st.v[rn][0], bb = st.v[rm][0];
                double a = 0, b = 0, r = 0;
                std::memcpy(&a, &ab, 8);
                std::memcpy(&b, &bb, 8);
                const bool a_nan = f64_bits_isnan(ab), b_nan = f64_bits_isnan(bb);
                const bool a_snan = f64_bits_issnan(ab), b_snan = f64_bits_issnan(bb);
                const auto fmax_num = [&]() -> double {
                    if (a == 0.0 && b == 0.0) return (std::signbit(a) && std::signbit(b)) ? -0.0 : 0.0;
                    return a > b ? a : b;
                };
                const auto fmin_num = [&]() -> double {
                    if (a == 0.0 && b == 0.0) return (std::signbit(a) || std::signbit(b)) ? -0.0 : 0.0;
                    return a < b ? a : b;
                };
                switch (op) {
                case 0: r = a * b; break;
                case 1: r = a / b; break;
                case 2: r = a + b; break;
                case 3: r = a - b; break;
                case 4: r = (a_nan || b_nan) ? static_cast<double>(NAN) : fmax_num(); break;
                case 5: r = (a_nan || b_nan) ? static_cast<double>(NAN) : fmin_num(); break;
                case 6: r = (a_snan || b_snan || (a_nan && b_nan)) ? static_cast<double>(NAN) : (a_nan ? b : (b_nan ? a : fmax_num())); break;
                default: r = (a_snan || b_snan || (a_nan && b_nan)) ? static_cast<double>(NAN) : (a_nan ? b : (b_nan ? a : fmin_num())); break;
                }
                uint64_t bits = 0;
                std::memcpy(&bits, &r, 8);
                st.v[rd][0] = bits;
                st.v[rd][1] = 0;
            }
        } else if (detail::is_fp16_vec_add_sub(w)) {
            detail::exec_fp16_vec_add_sub_lanes(w, st.v[rn], st.v[rm], st.v[rd]);
        } else if ((w & 0xffe0fc00u) == 0x4e20d400u || (w & 0xffe0fc00u) == 0x4ea0d400u ||
                   (w & 0xffe0fc00u) == 0x6e20dc00u || (w & 0xffe0fc00u) == 0x4ea08400u ||
                   (w & 0xffe0fc00u) == 0x6e201c00u) {
            const uint32_t mask_op = w & 0xffe0fc00u;
            if (mask_op == 0x6e201c00u) {
                st.v[rd][0] = st.v[rn][0] ^ st.v[rm][0];
                st.v[rd][1] = st.v[rn][1] ^ st.v[rm][1];
            } else if (mask_op == 0x4ea08400u) {
                uint32_t a[4], b[4], r[4];
                std::memcpy(a, st.v[rn], 16);
                std::memcpy(b, st.v[rm], 16);
                for (int k = 0; k < 4; k++) r[k] = a[k] + b[k];
                std::memcpy(st.v[rd], r, 16);
            } else {
                float a[4], b[4], r[4];
                std::memcpy(a, st.v[rn], 16);
                std::memcpy(b, st.v[rm], 16);
                for (int k = 0; k < 4; k++) {
                    if (mask_op == 0x4e20d400u) r[k] = a[k] + b[k];
                    else if (mask_op == 0x4ea0d400u) r[k] = a[k] - b[k];
                    else r[k] = a[k] * b[k];
                }
                std::memcpy(st.v[rd], r, 16);
            }
        }
    }
    return st;
}

#if defined(__aarch64__) && defined(__linux__)
// Executes the exact ARM64 block natively on ARM64 silicon (e.g., ubuntu-24.04-arm Cobalt 100 / Neoverse N2)!
inline bool exec_native_arm64(const std::vector<uint32_t> &insns, const CpuState &in, CpuState &out) {
    out = in;
    out.x[28] = static_cast<uint64_t>(reinterpret_cast<uintptr_t>(out.mem));

    std::vector<uint32_t> code;
    code.reserve(insns.size() + 160);
    auto emit = [&](uint32_t w) { code.push_back(w); };

    // Prologue: save AAPCS64 callee-saved GPRs + SIMD d8..d15 + state pointer (x0) on stack.
    emit(0xa9b67bfdu);  // stp x29, x30, [sp, #-160]!
    emit(0xa90153f3u);  // stp x19, x20, [sp, #16]
    emit(0xa9025bf5u);  // stp x21, x22, [sp, #32]
    emit(0xa90363f7u);  // stp x23, x24, [sp, #48]
    emit(0xa9046bf9u);  // stp x25, x26, [sp, #64]
    emit(0xa90573fbu);  // stp x27, x28, [sp, #80]
    emit(0x6d0627e8u);  // stp d8, d9, [sp, #96]
    emit(0x6d072feau);  // stp d10, d11, [sp, #112]
    emit(0x6d0837ecu);  // stp d12, d13, [sp, #128]
    emit(0x6d093feeu);  // stp d14, d15, [sp, #144]
    emit(0xf81f0fe0u);  // str x0, [sp, #-16]!
    emit(0xaa0003fdu);  // mov x29, x0

    // Load v0..v31 from x29 + offsetof(CpuState, v)
    static_assert(offsetof(CpuState, v) < 4096 && (offsetof(CpuState, v) % 16) == 0);
    constexpr uint32_t kVOff = static_cast<uint32_t>(offsetof(CpuState, v));
    emit(0x910003bcu | ((kVOff & 0xfffu) << 10));  // add x28, x29, #kVOff
    for (uint32_t r = 0; r < 32; r += 2) {
        emit(0xad400380u | ((r & 0x7fu) << 15) | ((r + 1) << 10) | r);  // ldp q(r), q(r+1), [x28, #r*16]
    }
    // Load NZCV from x29 + offsetof(CpuState, nzcv)
    constexpr uint32_t kNzOff = static_cast<uint32_t>(offsetof(CpuState, nzcv));
    emit(0xb94003a0u | (((kNzOff / 4u) & 0xfffu) << 10));  // ldr w0, [x29, #kNzOff]
    emit(0xd51b4200u);  // msr nzcv, x0

    // Load x0..x28 from [x29]
    for (uint32_t r = 0; r < 28; r += 2) {
        emit(0xa94003a0u | ((r & 0x7fu) << 15) | ((r + 1) << 10) | r);  // ldp x(r), x(r+1), [x29, #r*8]
    }
    emit(0xf94073bcu);  // ldr x28, [x29, #224] (x[28] = &out.mem[0])

    // Emit the generated ARM64 test block verbatim!
    for (uint32_t w : insns) emit(w);

    // Epilogue: store x0..x27, NZCV, v0..v31 back into [x29]
    for (uint32_t r = 0; r < 28; r += 2) {
        emit(0xa90003a0u | ((r & 0x7fu) << 15) | ((r + 1) << 10) | r);  // stp x(r), x(r+1), [x29, #r*8]
    }
    emit(0xd53b4200u);  // mrs x0, nzcv
    emit(0xb90003a0u | (((kNzOff / 4u) & 0xfffu) << 10));  // str w0, [x29, #kNzOff]
    emit(0x910003bcu | ((kVOff & 0xfffu) << 10));  // add x28, x29, #kVOff
    for (uint32_t r = 0; r < 32; r += 2) {
        emit(0xad000380u | ((r & 0x7fu) << 15) | ((r + 1) << 10) | r);  // stp q(r), q(r+1), [x28, #r*16]
    }

    emit(0xf84107e0u);  // ldr x0, [sp], #16
    emit(0x6d493feeu);  // ldp d14, d15, [sp, #144]
    emit(0x6d4837ecu);  // ldp d12, d13, [sp, #128]
    emit(0x6d472feau);  // ldp d10, d11, [sp, #112]
    emit(0x6d4627e8u);  // ldp d8, d9, [sp, #96]
    emit(0xa94573fbu);  // ldp x27, x28, [sp, #80]
    emit(0xa9446bf9u);  // ldp x25, x26, [sp, #64]
    emit(0xa94363f7u);  // ldp x23, x24, [sp, #48]
    emit(0xa9425bf5u);  // ldp x21, x22, [sp, #32]
    emit(0xa94153f3u);  // ldp x19, x20, [sp, #16]
    emit(0xa8ca7bfdu);  // ldp x29, x30, [sp], #160
    emit(0xd65f03c0u);  // ret

    const size_t byte_len = code.size() * 4u;
    // B3: reuse a single persistent W^X code buffer across all blocks (avoids 100k mmap/munmap VMA shootdowns!).
    struct PersistentExecBuf {
        void *ptr = nullptr;
        size_t cap = 0;
        ~PersistentExecBuf() {
            if (ptr && cap) munmap(ptr, cap);
        }
        bool ensure(size_t want) {
            if (ptr && cap >= want) return true;
            if (ptr && cap) munmap(ptr, cap);
            cap = std::max<size_t>(65536u, (want + 4095u) & ~4095u);
            ptr = mmap(nullptr, cap, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
            if (ptr == MAP_FAILED) {
                ptr = nullptr;
                cap = 0;
                return false;
            }
            return true;
        }
    };
    static thread_local PersistentExecBuf exec_buf;
    if (!exec_buf.ensure(byte_len)) return false;
    if (mprotect(exec_buf.ptr, exec_buf.cap, PROT_READ | PROT_WRITE) != 0) return false;
    std::memcpy(exec_buf.ptr, code.data(), byte_len);
    __builtin___clear_cache(static_cast<char *>(exec_buf.ptr), static_cast<char *>(exec_buf.ptr) + byte_len);
    if (mprotect(exec_buf.ptr, exec_buf.cap, PROT_READ | PROT_EXEC) != 0) return false;

    using Fn = void (*)(CpuState *);
    reinterpret_cast<Fn>(exec_buf.ptr)(&out);
    out.x[28] = 0;
    return true;
}
#endif

#if defined(A64DIFF_WITH_DYNARMIC)
inline bool exec_dynarmic(const std::vector<uint32_t> &insns, const CpuState &in, NanMode nan_mode, CpuState &out) {
    struct DynarmicSlot {
        static constexpr uint64_t kCodeArenaBase = 0x10000000ull;
        static constexpr uint64_t kCodeArenaSize = 0x01000000ull;  // 16 MiB ring of guest block PCs
        static constexpr uint64_t kMemBase = 0x20000000ull;

        struct Env final : Dynarmic::A64::UserCallbacks {
            uint64_t block_base = kCodeArenaBase;
            const std::vector<uint32_t> *code = nullptr;
            uint8_t *mem = nullptr;
            Dynarmic::A64::Jit *jit = nullptr;
            bool done = false;

            std::optional<uint32_t> MemoryReadCode(uint64_t a) override {
                if (!code || a < block_base || (a & 3u) != 0) return std::nullopt;
                const size_t idx = static_cast<size_t>((a - block_base) / 4u);
                if (idx < code->size()) return (*code)[idx];
                if (idx == code->size()) return 0xd41fffe1u;  // svc #0xffff terminator
                return std::nullopt;
            }
            template <typename T> T rd(uint64_t a) {
                T v{};
                if (mem && a >= kMemBase && a + sizeof(T) <= kMemBase + kScratchBytes) {
                    std::memcpy(&v, mem + (a - kMemBase), sizeof(T));
                }
                return v;
            }
            template <typename T> void wr(uint64_t a, T v) {
                if (mem && a >= kMemBase && a + sizeof(T) <= kMemBase + kScratchBytes) {
                    std::memcpy(mem + (a - kMemBase), &v, sizeof(T));
                }
            }
            uint8_t MemoryRead8(uint64_t a) override { return rd<uint8_t>(a); }
            uint16_t MemoryRead16(uint64_t a) override { return rd<uint16_t>(a); }
            uint32_t MemoryRead32(uint64_t a) override { return rd<uint32_t>(a); }
            uint64_t MemoryRead64(uint64_t a) override { return rd<uint64_t>(a); }
            Dynarmic::A64::Vector MemoryRead128(uint64_t a) override { return rd<Dynarmic::A64::Vector>(a); }
            void MemoryWrite8(uint64_t a, uint8_t v) override { wr(a, v); }
            void MemoryWrite16(uint64_t a, uint16_t v) override { wr(a, v); }
            void MemoryWrite32(uint64_t a, uint32_t v) override { wr(a, v); }
            void MemoryWrite64(uint64_t a, uint64_t v) override { wr(a, v); }
            void MemoryWrite128(uint64_t a, Dynarmic::A64::Vector v) override { wr(a, v); }
            void InterpreterFallback(uint64_t pc, size_t num_instructions) override {
                if (!jit) return;
                // Mirror libarm64jit.so (jit.cpp:1828-1831 + fp16.cpp): execute FEAT_FP16 FADD.8H/FSUB.8H
                // with exact ARM64 FPProcessNaNs + 0x7e00 default NaN and continue without halting!
                uint64_t at = pc;
                for (size_t k = 0; k < num_instructions; k++) {
                    const auto insn = MemoryReadCode(at);
                    if (!insn || !detail::is_fp16_vec_add_sub(*insn)) break;
                    const uint32_t w = *insn;
                    const size_t rd_i = static_cast<size_t>(w & 31u);
                    const size_t rn_i = static_cast<size_t>((w >> 5) & 31u);
                    const size_t rm_i = static_cast<size_t>((w >> 16) & 31u);
                    const auto vn = jit->GetVector(rn_i);
                    const auto vm = jit->GetVector(rm_i);
                    const uint64_t rn_v[2] = {vn[0], vn[1]};
                    const uint64_t rm_v[2] = {vm[0], vm[1]};
                    uint64_t rd_v[2] = {0, 0};
                    detail::exec_fp16_vec_add_sub_lanes(w, rn_v, rm_v, rd_v);
                    jit->SetVector(rd_i, {rd_v[0], rd_v[1]});
                    at += 4u;
                }
                if (at != pc) {
                    jit->SetPC(at);
                    return;
                }
                done = true;
                jit->HaltExecution();
            }
            void CallSVC(uint32_t) override {
                done = true;
                if (jit) jit->HaltExecution();
            }
            void ExceptionRaised(uint64_t, Dynarmic::A64::Exception) override {
                done = true;
                if (jit) jit->HaltExecution();
            }
            void AddTicks(uint64_t) override {}
            uint64_t GetTicksRemaining() override { return 1000000ull; }
            uint64_t GetCNTPCT() override { return 0; }
        };

        Env env{};
        Dynarmic::ExclusiveMonitor mon{1};
        std::unique_ptr<Dynarmic::A64::Jit> jit;
        uint64_t next_pc = kCodeArenaBase;
        size_t blocks_since_clear = 0;

        explicit DynarmicSlot(NanMode mode) {
            Dynarmic::A64::UserConfig cfg{};
            cfg.callbacks = &env;
            cfg.global_monitor = &mon;
            cfg.code_cache_size = 16u << 20;
            cfg.enable_cycle_counting = false;
            if (mode == NanMode::Canonical) {
                cfg.unsafe_optimizations = true;
                cfg.optimizations |= Dynarmic::OptimizationFlag::Unsafe_InaccurateNaN;
            }
            jit = std::make_unique<Dynarmic::A64::Jit>(cfg);
            env.jit = jit.get();
        }
    };

    // Persistent thread_local JIT instance per NanMode: avoids 200k x 16 MiB mmap/munmap constructions.
    static thread_local std::unique_ptr<DynarmicSlot> slots[2];
    const size_t slot_idx = (nan_mode == NanMode::Strict) ? 1u : 0u;
    if (!slots[slot_idx]) {
        slots[slot_idx] = std::make_unique<DynarmicSlot>(nan_mode);
    }
    DynarmicSlot &slot = *slots[slot_idx];

    const uint64_t block_bytes = (static_cast<uint64_t>(insns.size()) + 2u) * 4u;
    if (slot.next_pc + block_bytes > DynarmicSlot::kCodeArenaBase + DynarmicSlot::kCodeArenaSize ||
        slot.blocks_since_clear >= 4096u) {
        slot.jit->ClearCache();
        slot.next_pc = DynarmicSlot::kCodeArenaBase;
        slot.blocks_since_clear = 0;
    }
    const uint64_t pc = slot.next_pc;
    slot.next_pc += (block_bytes + 15ull) & ~15ull;
    slot.blocks_since_clear++;

    out = in;
    slot.env.block_base = pc;
    slot.env.code = &insns;
    slot.env.mem = out.mem;
    slot.env.done = false;

    slot.jit->SetPC(pc);
    slot.jit->SetSP(0);
    slot.jit->SetPstate(out.nzcv & 0xf0000000u);
    slot.jit->SetFpcr(0);
    slot.jit->SetFpsr(0);
    for (int i = 0; i < 28; i++) slot.jit->SetRegister(static_cast<size_t>(i), out.x[i]);
    slot.jit->SetRegister(28, DynarmicSlot::kMemBase);
    slot.jit->SetRegister(29, 0);
    slot.jit->SetRegister(30, 0);
    for (int i = 0; i < 32; i++) slot.jit->SetVector(static_cast<size_t>(i), {out.v[i][0], out.v[i][1]});

    for (size_t guard = 0; !slot.env.done && guard <= insns.size() + 4u; guard++) {
        slot.jit->Run();
    }

    for (int i = 0; i < 28; i++) out.x[i] = slot.jit->GetRegister(static_cast<size_t>(i));
    out.x[28] = 0;
    out.nzcv = slot.jit->GetPstate() & 0xf0000000u;
    for (int i = 0; i < 32; i++) {
        const auto v = slot.jit->GetVector(static_cast<size_t>(i));
        out.v[i][0] = v[0];
        out.v[i][1] = v[1];
    }
    slot.env.code = nullptr;
    slot.env.mem = nullptr;
    return true;
}
#endif

}  // namespace a64diff
