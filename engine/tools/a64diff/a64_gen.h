// Wave R (E16): Deterministic ARMv8 + FEAT_FP16 block generator matching dynarmic's ISA subset,
// with boundary-value bias (shift counts 0, 1, 31, 32, 62, 63, 64, 65, 127, 255; NaN/Inf/subnormal FP).
#pragma once

#include "a64_isa.h"

#include <cstdint>
#include <cstring>
#include <vector>

namespace a64diff {

struct Rng {
    uint64_t state;
    explicit Rng(uint64_t seed) : state(seed ? seed : 0x9e3779b97f4a7c15ull) {}
    uint64_t next() {
        uint64_t z = (state += 0x9e3779b97f4a7c15ull);
        z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ull;
        z = (z ^ (z >> 27)) * 0x94d049bb133111ebull;
        return z ^ (z >> 31);
    }
    uint32_t u32(uint32_t bound) { return static_cast<uint32_t>(next() % bound); }
};

inline uint64_t interesting_u64(Rng &r) {
    static constexpr uint64_t kEdge[] = {
        0ull, 1ull, 31ull, 32ull, 62ull, 63ull, 64ull, 65ull, 127ull, 255ull,
        0x7fffffffull, 0x80000000ull, 0xffffffffull,
        0x7fffffffffffffffull, 0x8000000000000000ull, 0xffffffffffffffffull,
        0x0123456789abcdefull, 0xfedcba9876543210ull,
    };
    if (r.u32(3) == 0) return kEdge[r.u32(sizeof(kEdge) / sizeof(kEdge[0]))];
    return r.next();
}

inline uint32_t interesting_f32_bits(Rng &r) {
    static constexpr uint32_t kEdge[] = {
        0x00000000u, 0x80000000u, 0x3f800000u, 0xbf800000u, 0x40490fdbu,
        0x00000001u, 0x7f7fffffu, 0x7f800000u, 0xff800000u, 0x7fc00000u, 0x7fa00001u,
    };
    if (r.u32(3) == 0) return kEdge[r.u32(sizeof(kEdge) / sizeof(kEdge[0]))];
    return static_cast<uint32_t>(r.next());
}

inline CpuState random_state(Rng &r) {
    CpuState st{};
    for (int i = 0; i < 28; i++) st.x[i] = interesting_u64(r);
    st.nzcv = (r.u32(16) << 28);
    for (int i = 0; i < 32; i++) {
        uint32_t lanes[4] = {interesting_f32_bits(r), interesting_f32_bits(r),
                             interesting_f32_bits(r), interesting_f32_bits(r)};
        std::memcpy(st.v[i], lanes, 16);
    }
    for (size_t i = 0; i < kScratchBytes; i += 8) {
        const uint64_t w = r.next();
        std::memcpy(&st.mem[i], &w, 8);
    }
    return st;
}

inline uint32_t enc_shift_var(bool sf, uint32_t op2, uint32_t rd, uint32_t rn, uint32_t rm) {
    // Data-processing (2 source): sf 0 0 11010110 Rm 0010 op2 Rn Rd
    return (static_cast<uint32_t>(sf) << 31) | 0x1ac02000u | (rm << 16) | ((op2 & 3u) << 10) | (rn << 5) | rd;
}

inline uint32_t enc_add_sub_reg(bool sf, bool sub, bool setf, uint32_t rd, uint32_t rn, uint32_t rm, uint32_t shift_type, uint32_t imm6) {
    return (static_cast<uint32_t>(sf) << 31) | (static_cast<uint32_t>(sub) << 30) | (static_cast<uint32_t>(setf) << 29) |
           0x0b000000u | ((shift_type & 3u) << 22) | (rm << 16) | ((imm6 & (sf ? 63u : 31u)) << 10) | (rn << 5) | rd;
}

inline uint32_t enc_add_sub_imm(bool sf, bool sub, bool setf, uint32_t rd, uint32_t rn, uint32_t imm12) {
    return (static_cast<uint32_t>(sf) << 31) | (static_cast<uint32_t>(sub) << 30) | (static_cast<uint32_t>(setf) << 29) |
           0x11000000u | ((imm12 & 0xfffu) << 10) | (rn << 5) | rd;
}

inline uint32_t enc_logical_reg(bool sf, uint32_t opc, bool nbit, uint32_t rd, uint32_t rn, uint32_t rm, uint32_t shift_type, uint32_t imm6) {
    return (static_cast<uint32_t>(sf) << 31) | ((opc & 3u) << 29) | 0x0a000000u | ((shift_type & 3u) << 22) |
           (static_cast<uint32_t>(nbit) << 21) | (rm << 16) | ((imm6 & (sf ? 63u : 31u)) << 10) | (rn << 5) | rd;
}

inline uint32_t enc_bitfield(bool sf, bool is_ubfm, uint32_t rd, uint32_t rn, uint32_t immr, uint32_t imms) {
    const uint32_t opc = is_ubfm ? 2u : 0u;
    const uint32_t mask = sf ? 63u : 31u;
    return (static_cast<uint32_t>(sf) << 31) | (opc << 29) | 0x13000000u | (static_cast<uint32_t>(sf) << 22) |
           ((immr & mask) << 16) | ((imms & mask) << 10) | (rn << 5) | rd;
}

inline uint32_t enc_madd(bool sf, bool sub, uint32_t rd, uint32_t rn, uint32_t rm, uint32_t ra) {
    return (static_cast<uint32_t>(sf) << 31) | 0x1b000000u | (rm << 16) | (static_cast<uint32_t>(sub) << 15) |
           (ra << 10) | (rn << 5) | rd;
}

inline uint32_t enc_div(bool sf, bool is_signed, uint32_t rd, uint32_t rn, uint32_t rm) {
    return (static_cast<uint32_t>(sf) << 31) | 0x1ac00800u | (rm << 16) | (static_cast<uint32_t>(is_signed) << 10) |
           (rn << 5) | rd;
}

inline uint32_t enc_csel(bool sf, bool op, bool o2, uint32_t cond, uint32_t rd, uint32_t rn, uint32_t rm) {
    return (static_cast<uint32_t>(sf) << 31) | (static_cast<uint32_t>(op) << 30) | 0x1a800000u | (rm << 16) |
           ((cond & 15u) << 12) | (static_cast<uint32_t>(o2) << 10) | (rn << 5) | rd;
}

inline uint32_t enc_1src(bool sf, uint32_t opcode, uint32_t rd, uint32_t rn) {
    // RBIT (0), REV16 (1), REV32 (2), REV64 (3), CLZ (4), CLS (5)
    return (static_cast<uint32_t>(sf) << 31) | 0x5ac00000u | ((opcode & 7u) << 10) | (rn << 5) | rd;
}

inline uint32_t enc_ldr_str_scratch(bool is_ldr, uint32_t rt, uint32_t slot_8b) {
    // Uses x28 as base register into the 4 KiB scratch buffer (512 8-byte slots).
    return (is_ldr ? 0xf9400000u : 0xf9000000u) | ((slot_8b & 511u) << 10) | (28u << 5) | (rt & 31u);
}

inline uint32_t enc_fp_scalar2(bool dbl, uint32_t op, uint32_t rd, uint32_t rn, uint32_t rm) {
    // op: 0=FMUL, 1=FDIV, 2=FADD, 3=FSUB, 4=FMAX, 5=FMIN, 6=FMAXNM, 7=FMINNM
    return 0x1e200800u | (static_cast<uint32_t>(dbl) << 22) | (rm << 16) | ((op & 7u) << 12) | (rn << 5) | rd;
}

inline uint32_t enc_neon_f32(uint32_t op, uint32_t rd, uint32_t rn, uint32_t rm) {
    // 0: FADD.4S (0x4e20d400), 1: FSUB.4S (0x4ea0d400), 2: FMUL.4S (0x6e20dc00), 3: ADD.4S (0x4ea08400), 4: EOR.16B (0x6e201c00)
    static constexpr uint32_t kBase[5] = {0x4e20d400u, 0x4ea0d400u, 0x6e20dc00u, 0x4ea08400u, 0x6e201c00u};
    return kBase[op % 5u] | (rm << 16) | (rn << 5) | rd;
}

inline uint32_t enc_neon_f16_add_sub(bool is_sub, uint32_t rd, uint32_t rn, uint32_t rm) {
    // FEAT_FP16: FADD.8H (0x4e401400) / FSUB.8H (0x4ec01400)
    return (is_sub ? 0x4ec01400u : 0x4e401400u) | (rm << 16) | (rn << 5) | rd;
}

inline std::vector<uint32_t> generate_block(Rng &r, size_t n_insns) {
    std::vector<uint32_t> out;
    out.reserve(n_insns);
    auto gpr = [&] { return r.u32(28); };  // Never clobber x28 (scratch base)!
    auto vec = [&] { return r.u32(32); };

    for (size_t i = 0; i < n_insns; i++) {
        const uint32_t cat = r.u32(12);
        const bool sf = r.u32(2) != 0;
        switch (cat) {
        case 0:  // Variable shifts (LSLV/LSRV/ASRV/RORV — high coverage of x>>63 & x>>64!)
            out.push_back(enc_shift_var(sf, r.u32(4), gpr(), gpr(), gpr()));
            break;
        case 1:  // ADD/SUB shifted reg
            out.push_back(enc_add_sub_reg(sf, r.u32(2) != 0, r.u32(2) != 0, gpr(), gpr(), gpr(), r.u32(3), r.u32(64)));
            break;
        case 2:  // ADD/SUB imm
            out.push_back(enc_add_sub_imm(sf, r.u32(2) != 0, r.u32(2) != 0, gpr(), gpr(), r.u32(4096)));
            break;
        case 3:  // Logical reg
            out.push_back(enc_logical_reg(sf, r.u32(4), r.u32(2) != 0, gpr(), gpr(), gpr(), r.u32(4), r.u32(64)));
            break;
        case 4:  // UBFM / SBFM (immediate shifts & extracts)
            out.push_back(enc_bitfield(sf, r.u32(2) != 0, gpr(), gpr(), r.u32(64), r.u32(64)));
            break;
        case 5:  // MADD / MSUB
            out.push_back(enc_madd(sf, r.u32(2) != 0, gpr(), gpr(), gpr(), gpr()));
            break;
        case 6:  // SDIV / UDIV
            out.push_back(enc_div(sf, r.u32(2) != 0, gpr(), gpr(), gpr()));
            break;
        case 7:  // CSEL / CSINC / CSINV / CSNEG
            out.push_back(enc_csel(sf, r.u32(2) != 0, r.u32(2) != 0, r.u32(14), gpr(), gpr(), gpr()));
            break;
        case 8: {  // 1-source bit ops (RBIT/REV16/REV32/REV64/CLZ/CLS)
            uint32_t op = r.u32(6);
            if (!sf && op == 3) op = 2;  // REV64 invalid on 32-bit W regs
            out.push_back(enc_1src(sf, op, gpr(), gpr()));
            break;
        }
        case 9:  // Sandboxed scratch memory LDR / STR [x28, #off]
            out.push_back(enc_ldr_str_scratch(r.u32(2) != 0, gpr(), r.u32(512)));
            break;
        case 10:  // Scalar FP32 / FP64
            out.push_back(enc_fp_scalar2(r.u32(2) != 0, r.u32(8), vec(), vec(), vec()));
            break;
        default:  // NEON FP32/INT/FP16
            if (r.u32(4) == 0) out.push_back(enc_neon_f16_add_sub(r.u32(2) != 0, vec(), vec(), vec()));
            else out.push_back(enc_neon_f32(r.u32(5), vec(), vec(), vec()));
            break;
        }
    }
    return out;
}

// Explicit E16 regression vector proving detection of dynarmic@9c1974d4's BMI2 EmitLogicalShiftRight64
// off-by-one bug (cmp shift, 63; cmovnb res, 0 -> returned 0 for x >> 63 instead of 1!), plus x >> 64 check.
inline TraceCase make_bmi2_lsr64_regression_case() {
    TraceCase tc{};
    tc.seed = 0xB1120063ull;
    tc.input.x[1] = 0x8000000000000000ull;  // MSB set -> >> 63 MUST be 1!
    tc.input.x[2] = 63ull;                  // Triggers BMI2 >= 63 bug!
    tc.input.x[3] = 64ull;                  // ARM64 LSRV masks mod 64 (0), IR LSR64 saturates >=64 to 0.
    tc.input.x[4] = 0x1122334455667788ull;
    // Embed LSRV x0, x1, x2 inside a 16-instruction block with surrounding noise to also test delta-minimizer.
    tc.insns = {
        enc_add_sub_imm(true, false, false, 10, 4, 7),
        enc_logical_reg(true, 2, false, 11, 10, 4, 0, 0),
        enc_madd(true, false, 12, 10, 11, 4),
        enc_add_sub_imm(true, true, true, 13, 12, 1),
        enc_shift_var(true, 1, 0, 1, 2),   // LSRV x0, x1, x2  (x1 >> 63 -> MUST be 1!)
        enc_shift_var(true, 1, 5, 1, 3),   // LSRV x5, x1, x3  (x3 = 64 -> x3 & 63 == 0 -> MUST be x1!)
        enc_add_sub_imm(true, false, false, 14, 13, 9),
        enc_logical_reg(true, 1, false, 15, 14, 11, 0, 0),
        enc_bitfield(true, true, 16, 15, 8, 63),
        enc_1src(true, 4, 17, 16),
        enc_csel(true, false, false, 0, 18, 16, 17),
        enc_add_sub_reg(true, false, false, 19, 18, 10, 0, 0),
    };
    return tc;
}

}  // namespace a64diff
