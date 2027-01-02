// Wave R (E16) unit tests for a64diff:
// Verifies BMI2 LSR64 x>>63 & x>>64 regression vectors, delta-minimizer shrinking to <=4 insns,
// canonical vs strict NaN comparison, B4 ARM64 FMIN(+0.0, -0.0)==-0.0 & FMAXNM/FMINNM(sNaN, 1.0)==qNaN,
// compact ADF2 trace record/replay serialization, and native ARM64 silicon equivalence on aarch64 Linux.
#include "a64_exec.h"
#include "a64_gen.h"
#include "a64_isa.h"
#include "a64_minimizer.h"

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);          \
            std::exit(1);                                                                          \
        }                                                                                          \
    } while (0)

namespace {

using namespace a64diff;

void test_bmi2_lsr64_regression_and_minimizer() {
    constexpr uint64_t kMsb = 0x8000000000000000ull;
    CHECK(ir_logical_shift_right_64(kMsb, 63, false) == 1ull);
    CHECK(ir_logical_shift_right_64(kMsb, 64, false) == 0ull);
    CHECK(ir_logical_shift_right_64(kMsb, 63, true) == 0ull);

    TraceCase tc = make_bmi2_lsr64_regression_case();
    const CpuState ref = exec_reference(tc.insns, tc.input, false);
    CHECK(ref.x[0] == 1ull);
    CHECK(ref.x[5] == kMsb);

    const CpuState buggy = exec_reference(tc.insns, tc.input, true);
    CHECK(buggy.x[0] == 0ull);
    CHECK(!compare_states(ref, buggy, NanMode::Canonical).match);

    const auto shrunk = minimize_block(tc.insns, [&](const std::vector<uint32_t> &cand) {
        const CpuState e = exec_reference(cand, tc.input, false);
        const CpuState g = exec_reference(cand, tc.input, true);
        return !compare_states(e, g, NanMode::Canonical).match;
    });
    CHECK(shrunk.size() == 1);
    CHECK(shrunk[0] == enc_shift_var(true, 1, 0, 1, 2));
    CHECK(disasm_a64(shrunk[0]) == "lsrv x0, x1, x2");
}

void test_arm64_fmin_signed_zero_and_fmaxnm_snan() {
    // B4 regression: ARM64 FMIN(+0.0, -0.0) MUST return -0.0 (both f32 and f64),
    // and FMAXNM/FMINNM with signaling NaN (sNaN) MUST return qNaN (NOT the numeric operand)!
    auto enc_fp_bin = [](bool dbl, uint32_t op, uint32_t rd, uint32_t rn, uint32_t rm) -> uint32_t {
        return 0x1e200800u | (dbl ? (1u << 22) : 0u) | ((rm & 31u) << 16) | ((op & 7u) << 12) | ((rn & 31u) << 5) |
               (rd & 31u);
    };

    // 1. f32 FMIN(+0.0f, -0.0f) == -0.0f (0x80000000) and FMAX(+0.0f, -0.0f) == +0.0f (0x00000000)
    {
        CpuState in{};
        in.v[1][0] = 0x00000000ull;  // +0.0f
        in.v[2][0] = 0x80000000ull;  // -0.0f
        const std::vector<uint32_t> insns = {
            enc_fp_bin(false, 5, 0, 1, 2),  // fmin s0, s1, s2
            enc_fp_bin(false, 4, 3, 1, 2),  // fmax s3, s1, s2
            enc_fp_bin(false, 7, 4, 1, 2),  // fminnm s4, s1, s2
            enc_fp_bin(false, 6, 5, 1, 2),  // fmaxnm s5, s1, s2
        };
        const CpuState out = exec_reference(insns, in, false);
        CHECK(out.v[0][0] == 0x80000000ull);
        CHECK(out.v[3][0] == 0x00000000ull);
        CHECK(out.v[4][0] == 0x80000000ull);
        CHECK(out.v[5][0] == 0x00000000ull);
    }

    // 2. f32 FMAXNM(sNaN, 1.0f) == qNaN, FMAXNM(qNaN, 1.0f) == 1.0f
    {
        CpuState in{};
        in.v[1][0] = 0x7f800001ull;  // f32 sNaN (quiet bit 22 == 0!)
        in.v[2][0] = 0x3f800000ull;  // 1.0f
        in.v[3][0] = 0x7fc00001ull;  // f32 qNaN (quiet bit 22 == 1)
        const std::vector<uint32_t> insns = {
            enc_fp_bin(false, 6, 0, 1, 2),  // fmaxnm s0, sNaN, 1.0f -> qNaN!
            enc_fp_bin(false, 7, 4, 1, 2),  // fminnm s4, sNaN, 1.0f -> qNaN!
            enc_fp_bin(false, 6, 5, 3, 2),  // fmaxnm s5, qNaN, 1.0f -> 1.0f!
            enc_fp_bin(false, 7, 6, 3, 2),  // fminnm s6, qNaN, 1.0f -> 1.0f!
        };
        const CpuState out = exec_reference(insns, in, false);
        CHECK(f32_bits_isnan(static_cast<uint32_t>(out.v[0][0])));
        CHECK(f32_bits_isnan(static_cast<uint32_t>(out.v[4][0])));
        CHECK(out.v[5][0] == 0x3f800000ull);
        CHECK(out.v[6][0] == 0x3f800000ull);
    }

    // 3. f64 FMIN(+0.0, -0.0) == -0.0 & FMAXNM(sNaN, 1.0) == qNaN
    {
        CpuState in{};
        in.v[1][0] = 0x0000000000000000ull;  // +0.0
        in.v[2][0] = 0x8000000000000000ull;  // -0.0
        in.v[3][0] = 0x7ff0000000000001ull;  // f64 sNaN (bit 51 == 0!)
        in.v[4][0] = 0x3ff0000000000000ull;  // 1.0
        in.v[5][0] = 0x7ff8000000000001ull;  // f64 qNaN (bit 51 == 1)
        const std::vector<uint32_t> insns = {
            enc_fp_bin(true, 5, 0, 1, 2),  // fmin d0, +0.0, -0.0 -> -0.0
            enc_fp_bin(true, 6, 6, 3, 4),  // fmaxnm d6, sNaN, 1.0 -> qNaN
            enc_fp_bin(true, 6, 7, 5, 4),  // fmaxnm d7, qNaN, 1.0 -> 1.0
        };
        const CpuState out = exec_reference(insns, in, false);
        CHECK(out.v[0][0] == 0x8000000000000000ull);
        CHECK(f64_bits_isnan(out.v[6][0]));
        CHECK(out.v[7][0] == 0x3ff0000000000000ull);
    }
}

void test_canonical_vs_strict_nan_modes() {
    CpuState a{}, b{};
    a.v[0][0] = 0x7fc00000ull;
    b.v[0][0] = 0x7fc01234ull;
    CHECK(compare_states(a, b, NanMode::Canonical).match);
    CHECK(!compare_states(a, b, NanMode::Strict).match);

    a.v[1][0] = 0x7e00ull;
    b.v[1][0] = 0x7e55ull;
    CHECK(compare_states(a, b, NanMode::Canonical).match);
    CHECK(!compare_states(a, b, NanMode::Strict).match);

    a.v[2][0] = 0x3f800000ull;
    b.v[2][0] = 0x40000000ull;
    CHECK(!compare_states(a, b, NanMode::Canonical).match);
    CHECK(!compare_states(a, b, NanMode::Strict).match);
}

void test_trace_roundtrip_compact_size_and_fuzz_consistency() {
    Rng rng(42);
    std::vector<TraceCase> cases;
    for (int i = 0; i < 64; i++) {
        TraceCase tc{};
        tc.seed = static_cast<uint64_t>(i + 1);
        tc.input_seed = rng.next() | 1ull;
        Rng ir(tc.input_seed);
        tc.input = random_state(ir);
        tc.insns = generate_block(rng, 20);
        tc.expected = exec_reference(tc.insns, tc.input, false);
        cases.push_back(std::move(tc));
    }

    const std::string path = "a64diff_unit_trace.bin";
    CHECK(write_trace_file(path, cases));
    // Verify compact ADF2 trace is < 32 KB for 64 cases (~250-400 B/case -> ~25-35 MB for 100k blocks!).
    std::FILE *sf = std::fopen(path.c_str(), "rb");
    CHECK(sf != nullptr);
    std::fseek(sf, 0, SEEK_END);
    const long fsize = std::ftell(sf);
    std::fclose(sf);
    CHECK(fsize > 0 && fsize < 32768);

    std::vector<TraceCase> loaded;
    CHECK(read_trace_file(path, loaded));
    std::remove(path.c_str());

    CHECK(loaded.size() == cases.size());
    for (size_t i = 0; i < loaded.size(); i++) {
        const CpuState got = exec_reference(loaded[i].insns, loaded[i].input, false);
        CHECK(compare_states(loaded[i].expected, got, NanMode::Strict).match);
#if defined(__aarch64__) && defined(__linux__)
        CpuState silicon{};
        CHECK(exec_native_arm64(loaded[i].insns, loaded[i].input, silicon));
        CHECK(compare_states(loaded[i].expected, silicon, NanMode::Canonical).match);
#endif
    }
}

void test_decoder_bitmasks_and_fp16_process_nans() {
    // Regression tests for all fixed ARM64 decoder bitmasks (LSRV/ASRV/RORV, MSUB, SDIV,
    // CSINC/CSINV/CSNEG, FADD.8H/FSUB.8H) + exact ARM64 FP16 FPProcessNaNs / 0x7e00 default NaN!
    CpuState in{};
    in.x[1] = 0xffffffffffffff00ull;  // -256 signed
    in.x[2] = 4ull;
    in.x[3] = 100ull;
    in.x[4] = 7ull;
    in.x[5] = static_cast<uint64_t>(-100ll);
    in.x[6] = static_cast<uint64_t>(7ll);
    in.nzcv = 0x00000000u;  // Z=0 so EQ (cond=0) is FALSE -> selects Rm variant for CSINC/CSINV/CSNEG!

    const std::vector<uint32_t> int_insns = {
        enc_shift_var(true, 1, 10, 1, 2),          // LSRV x10, x1, x2
        enc_shift_var(true, 2, 11, 1, 2),          // ASRV x11, x1, x2
        enc_shift_var(true, 3, 12, 1, 2),          // RORV x12, x1, x2
        enc_madd(true, true, 13, 2, 4, 3),         // MSUB x13, x2, x4, x3 = 100 - 4*7 = 72
        enc_div(true, true, 14, 5, 6),             // SDIV x14, x5, x6 = -100 / 7 = -14
        enc_csel(true, false, true, 0, 15, 3, 4),  // CSINC x15, x3, x4, EQ (false -> x4 + 1 = 8)
        enc_csel(true, true, false, 0, 16, 3, 4),  // CSINV x16, x3, x4, EQ (false -> ~x4)
        enc_csel(true, true, true, 0, 17, 3, 4),   // CSNEG x17, x3, x4, EQ (false -> -x4)
    };
    for (uint32_t w : int_insns) {
        CHECK(disasm_a64(w).rfind(".word", 0) != 0);
    }
    const CpuState int_out = exec_reference(int_insns, in, false);
    CHECK(int_out.x[10] == (in.x[1] >> 4));
    CHECK(int_out.x[11] == static_cast<uint64_t>(static_cast<int64_t>(in.x[1]) >> 4));
    CHECK(int_out.x[12] == ((in.x[1] >> 4) | (in.x[1] << 60)));
    CHECK(int_out.x[13] == 72ull);
    CHECK(int_out.x[14] == static_cast<uint64_t>(-14ll));
    CHECK(int_out.x[15] == 8ull);
    CHECK(int_out.x[16] == ~7ull);
    CHECK(int_out.x[17] == static_cast<uint64_t>(-7ll));

    // Exact ARM64 FEAT_FP16 FADD.8H / FSUB.8H lane tests:
    // Lane 0: 1.5 (0x3e00) + 2.25 (0x4080) = 3.75 (0x4380); 1.5 - 2.25 = -0.75 (0xba00)
    // Lane 1: +inf (0x7c00) + -inf (0xfc00) = 0x7e00 (ARM64 default NaN!); +inf - -inf = +inf (0x7c00)
    // Lane 2: qNaN (0x7e12) op sNaN (0x7c05) -> sNaN wins & quieted (0x7e05)!
    // Lane 3: sNaN1 (0x7c03) op sNaN2 (0x7c05) -> op1 sNaN wins & quieted (0x7e03)!
    // Lane 4: 1.0 (0x3c00) op -sNaN (0xfc01) -> FSUB MUST NOT flip NaN sign -> 0xfe01!
    // Lane 5: -0.0 (0x8000) + -0.0 (0x8000) = -0.0 (0x8000); -0.0 - -0.0 = +0.0 (0x0000)
    // Lane 6: +0.0 (0x0000) + -0.0 (0x8000) = +0.0 (0x0000); +0.0 - -0.0 = +0.0 (0x0000)
    // Lane 7: +inf (0x7c00) - +inf (0x7c00) = 0x7e00 (ARM64 default NaN!)
    const uint16_t a_lanes[8] = {0x3e00u, 0x7c00u, 0x7e12u, 0x7c03u, 0x3c00u, 0x8000u, 0x0000u, 0x7c00u};
    const uint16_t b_lanes[8] = {0x4080u, 0xfc00u, 0x7c05u, 0x7c05u, 0xfc01u, 0x8000u, 0x8000u, 0x7c00u};
    CpuState fp_in{};
    std::memcpy(fp_in.v[1], a_lanes, 16);
    std::memcpy(fp_in.v[2], b_lanes, 16);
    const std::vector<uint32_t> fp16_insns = {
        enc_neon_f16_add_sub(false, 3, 1, 2),  // fadd v3.8h, v1.8h, v2.8h
        enc_neon_f16_add_sub(true, 4, 1, 2),   // fsub v4.8h, v1.8h, v2.8h
    };
    CHECK(disasm_a64(fp16_insns[0]) == "fadd v3.8h, v1.8h, v2.8h");
    CHECK(disasm_a64(fp16_insns[1]) == "fsub v4.8h, v1.8h, v2.8h");

    const CpuState fp_out = exec_reference(fp16_insns, fp_in, false);
    uint16_t add_got[8]{}, sub_got[8]{};
    std::memcpy(add_got, fp_out.v[3], 16);
    std::memcpy(sub_got, fp_out.v[4], 16);

    const uint16_t add_exp[8] = {0x4380u, 0x7e00u, 0x7e05u, 0x7e03u, 0xfe01u, 0x8000u, 0x0000u, 0x7c00u};
    const uint16_t sub_exp[8] = {0xba00u, 0x7c00u, 0x7e05u, 0x7e03u, 0xfe01u, 0x0000u, 0x0000u, 0x7e00u};
    for (int k = 0; k < 8; k++) {
        CHECK(add_got[k] == add_exp[k]);
        CHECK(sub_got[k] == sub_exp[k]);
    }

#if defined(A64DIFF_WITH_DYNARMIC)
    CpuState dyn_int{}, dyn_fp_strict{}, dyn_fp_canon{};
    CHECK(exec_dynarmic(int_insns, in, NanMode::Strict, dyn_int));
    CHECK(compare_states(int_out, dyn_int, NanMode::Strict).match);
    CHECK(exec_dynarmic(fp16_insns, fp_in, NanMode::Strict, dyn_fp_strict));
    CHECK(compare_states(fp_out, dyn_fp_strict, NanMode::Strict).match);
    CHECK(exec_dynarmic(fp16_insns, fp_in, NanMode::Canonical, dyn_fp_canon));
    CHECK(compare_states(fp_out, dyn_fp_canon, NanMode::Canonical).match);
#endif
#if defined(__aarch64__) && defined(__linux__)
    CpuState sil_int{}, sil_fp{};
    CHECK(exec_native_arm64(int_insns, in, sil_int));
    CHECK(compare_states(int_out, sil_int, NanMode::Strict).match);
    CHECK(exec_native_arm64(fp16_insns, fp_in, sil_fp));
    CHECK(compare_states(fp_out, sil_fp, NanMode::Strict).match);
#endif
}

}  // namespace

int main() {
    test_bmi2_lsr64_regression_and_minimizer();
    test_arm64_fmin_signed_zero_and_fmaxnm_snan();
    test_canonical_vs_strict_nan_modes();
    test_decoder_bitmasks_and_fp16_process_nans();
    test_trace_roundtrip_compact_size_and_fuzz_consistency();
    std::printf("a64diff_test: PASS (all 5 suites)\n");
    return 0;
}
