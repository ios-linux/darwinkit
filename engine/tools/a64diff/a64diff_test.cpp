// Wave R (E16) unit tests for a64diff:
// Verifies BMI2 LSR64 x>>63 & x>>64 regression vectors, delta-minimizer shrinking to <=4 insns,
// canonical vs strict NaN comparison, trace record/replay serialization, and native ARM64 silicon
// equivalence when running on aarch64 Linux.
#include "a64_exec.h"
#include "a64_gen.h"
#include "a64_isa.h"
#include "a64_minimizer.h"

#include <cassert>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

namespace {

using namespace a64diff;

void test_bmi2_lsr64_regression_and_minimizer() {
    // Direct IR semantics check: x >> 63 == 1 and x >> 64 == 0 (vs buggy BMI2 returning 0 for x >> 63!).
    constexpr uint64_t kMsb = 0x8000000000000000ull;
    assert(ir_logical_shift_right_64(kMsb, 63, false) == 1ull);
    assert(ir_logical_shift_right_64(kMsb, 64, false) == 0ull);
    assert(ir_logical_shift_right_64(kMsb, 63, true) == 0ull);

    // Block-level regression + delta-minimizer shrinking 12-instruction block to 1 instruction (<= 4)!
    TraceCase tc = make_bmi2_lsr64_regression_case();
    const CpuState ref = exec_reference(tc.insns, tc.input, false);
    assert(ref.x[0] == 1ull);      // LSRV x0, x1, 63 -> 1
    assert(ref.x[5] == kMsb);      // LSRV x5, x1, 64 -> (64 & 63 == 0) -> x1

    const CpuState buggy = exec_reference(tc.insns, tc.input, true);
    assert(buggy.x[0] == 0ull);    // Unpatched BMI2 bug!
    assert(!compare_states(ref, buggy, NanMode::Canonical).match);

    const auto shrunk = minimize_block(tc.insns, [&](const std::vector<uint32_t> &cand) {
        const CpuState e = exec_reference(cand, tc.input, false);
        const CpuState g = exec_reference(cand, tc.input, true);
        return !compare_states(e, g, NanMode::Canonical).match;
    });
    assert(shrunk.size() == 1);
    assert(shrunk[0] == enc_shift_var(true, 1, 0, 1, 2));
    assert(disasm_a64(shrunk[0]) == "lsrv x0, x1, x2");
}

void test_canonical_vs_strict_nan_modes() {
    CpuState a{}, b{};
    // Two distinct quiet NaN payloads in v0 lane 0 (f32): 0x7fc00000 vs 0x7fc01234.
    a.v[0][0] = 0x7fc00000ull;
    b.v[0][0] = 0x7fc01234ull;
    assert(compare_states(a, b, NanMode::Canonical).match);
    assert(!compare_states(a, b, NanMode::Strict).match);

    // Distinct FP16 NaN payloads in v1 lane 0: 0x7e00 vs 0x7e55.
    a.v[1][0] = 0x7e00ull;
    b.v[1][0] = 0x7e55ull;
    assert(compare_states(a, b, NanMode::Canonical).match);
    assert(!compare_states(a, b, NanMode::Strict).match);

    // Non-NaN mismatch fails in BOTH modes.
    a.v[2][0] = 0x3f800000ull;  // 1.0f
    b.v[2][0] = 0x40000000ull;  // 2.0f
    assert(!compare_states(a, b, NanMode::Canonical).match);
    assert(!compare_states(a, b, NanMode::Strict).match);
}

void test_trace_roundtrip_and_fuzz_consistency() {
    Rng rng(42);
    std::vector<TraceCase> cases;
    for (int i = 0; i < 64; i++) {
        TraceCase tc{};
        tc.seed = static_cast<uint64_t>(i + 1);
        tc.input = random_state(rng);
        tc.insns = generate_block(rng, 20);
        tc.expected = exec_reference(tc.insns, tc.input, false);
        cases.push_back(std::move(tc));
    }

    const std::string path = "a64diff_unit_trace.bin";
    assert(write_trace_file(path, cases));
    std::vector<TraceCase> loaded;
    assert(read_trace_file(path, loaded));
    std::remove(path.c_str());

    assert(loaded.size() == cases.size());
    for (size_t i = 0; i < loaded.size(); i++) {
        const CpuState got = exec_reference(loaded[i].insns, loaded[i].input, false);
        assert(compare_states(loaded[i].expected, got, NanMode::Strict).match);
#if defined(__aarch64__) && defined(__linux__)
        CpuState silicon{};
        assert(exec_native_arm64(loaded[i].insns, loaded[i].input, silicon));
        assert(compare_states(loaded[i].expected, silicon, NanMode::Canonical).match);
#endif
    }
}

}  // namespace

int main() {
    test_bmi2_lsr64_regression_and_minimizer();
    test_canonical_vs_strict_nan_modes();
    test_trace_roundtrip_and_fuzz_consistency();
    std::printf("a64diff_test: PASS (all 3 suites)\n");
    return 0;
}
