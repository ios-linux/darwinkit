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

}  // namespace

int main() {
    test_bmi2_lsr64_regression_and_minimizer();
    test_arm64_fmin_signed_zero_and_fmaxnm_snan();
    test_canonical_vs_strict_nan_modes();
    test_trace_roundtrip_compact_size_and_fuzz_consistency();
    std::printf("a64diff_test: PASS (all 4 suites)\n");
    return 0;
}
