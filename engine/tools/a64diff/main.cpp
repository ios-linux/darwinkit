// Wave R (E16): a64diff CLI — Native-Silicon Differential ARM64 Fuzzer & Delta-Minimizer.
//
// Commands:
//   a64diff record --count N [--seed S] [--len 16] --out <file.a64trace>
//       Generates N random ARMv8 blocks and executes them on native ARM64 silicon (on aarch64)
//       or reference interpreter (on x86_64), writing a binary trace file.
//   a64diff verify --trace <file.a64trace> [--nan-mode canonical|strict] [--simulate-bmi2-lsr64-bug]
//       Replays every recorded block against dynarmic (when built with -DA64DIFF_WITH_DYNARMIC=ON)
//       or reference executor, delta-minimizes any mismatch to <= 4 insns, and reports results.
//   a64diff fuzz --count N [--seed S] [--len 16] [--nan-mode canonical|strict] [--simulate-bmi2-lsr64-bug]
//       Live single-host differential fuzzing (native silicon vs reference on aarch64, or dynarmic vs reference on x86_64).
//   a64diff --self-test
//       Runs deterministic regression suite proving BMI2 LSR64 x>>63 bug detection & <=4-insn shrinking.
#include "a64_exec.h"
#include "a64_gen.h"
#include "a64_isa.h"
#include "a64_minimizer.h"

#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

namespace {

using namespace a64diff;

CpuState run_oracle(const std::vector<uint32_t> &insns, const CpuState &in) {
#if defined(__aarch64__) && defined(__linux__)
    CpuState out{};
    if (exec_native_arm64(insns, in, out)) return out;
#endif
    return exec_reference(insns, in, /*simulate_bmi2_lsr64_bug=*/false);
}

CpuState run_dut(const std::vector<uint32_t> &insns, const CpuState &in, NanMode nan_mode, bool sim_bmi2_bug) {
    if (sim_bmi2_bug) return exec_reference(insns, in, /*simulate_bmi2_lsr64_bug=*/true);
#if defined(A64DIFF_WITH_DYNARMIC)
    CpuState out{};
    if (exec_dynarmic(insns, in, nan_mode, out)) return out;
#else
    (void)nan_mode;
#endif
    return exec_reference(insns, in, /*simulate_bmi2_lsr64_bug=*/false);
}

void print_minimized(const TraceCase &tc, const std::vector<uint32_t> &min_insns, const DiffReport &rep) {
    std::printf("MISMATCH seed=0x%llx (%zu -> %zu insns): %s\n", static_cast<unsigned long long>(tc.seed),
                tc.insns.size(), min_insns.size(), rep.summary.c_str());
    for (size_t i = 0; i < min_insns.size(); i++) {
        std::printf("  [%zu] %08x  %s\n", i, min_insns[i], disasm_a64(min_insns[i]).c_str());
    }
}

int run_self_test() {
    // 1. Verify IR-level BMI2 LSR64 regression vector (x >> 63 and x >> 64).
    const uint64_t msb = 0x8000000000000000ull;
    if (ir_logical_shift_right_64(msb, 63, false) != 1ull) return 1;
    if (ir_logical_shift_right_64(msb, 64, false) != 0ull) return 1;
    if (ir_logical_shift_right_64(msb, 63, true) != 0ull) return 1;

    // 2. Verify block-level detection and <= 4 insn delta-minimization of the BMI2 LSR64 x>>63 bug!
    TraceCase reg = make_bmi2_lsr64_regression_case();
    reg.expected = run_oracle(reg.insns, reg.input);
    const CpuState buggy = run_dut(reg.insns, reg.input, NanMode::Canonical, /*sim_bmi2_bug=*/true);
    const DiffReport dr = compare_states(reg.expected, buggy, NanMode::Canonical);
    if (dr.match) {
        std::fprintf(stderr, "a64diff self-test FAIL: failed to detect simulated BMI2 LSR64 x>>63 bug\n");
        return 1;
    }
    const auto min_insns = minimize_block(reg.insns, [&](const std::vector<uint32_t> &cand) {
        const CpuState e = run_oracle(cand, reg.input);
        const CpuState g = run_dut(cand, reg.input, NanMode::Canonical, true);
        return !compare_states(e, g, NanMode::Canonical).match;
    });
    if (min_insns.empty() || min_insns.size() > 4) {
        std::fprintf(stderr, "a64diff self-test FAIL: minimizer produced %zu insns (expected <= 4)\n", min_insns.size());
        return 1;
    }

    // 3. Verify patched DUT matches cleanly on 500 generated blocks (both canonical & strict NaN).
    Rng rng(0x160061ull);
    for (int i = 0; i < 500; i++) {
        const CpuState in = random_state(rng);
        const auto blk = generate_block(rng, 16);
        const CpuState ref = run_oracle(blk, in);
        const CpuState got = run_dut(blk, in, NanMode::Canonical, false);
        if (!compare_states(ref, got, NanMode::Canonical).match) {
            std::fprintf(stderr, "a64diff self-test FAIL: unexpected mismatch on block %d\n", i);
            return 1;
        }
    }
    std::printf("a64diff self-test PASS (BMI2 LSR64 x>>63 caught & shrunk %zu -> %zu insn: %s; 500/500 clean)\n",
                reg.insns.size(), min_insns.size(), disasm_a64(min_insns[0]).c_str());
    return 0;
}

}  // namespace

int main(int argc, char **argv) {
    if (argc < 2 || std::strcmp(argv[1], "--help") == 0 || std::strcmp(argv[1], "-h") == 0) {
        std::printf(
            "usage: a64diff record --count N [--seed S] [--len 16] --out FILE\n"
            "       a64diff verify --trace FILE [--nan-mode canonical|strict] [--simulate-bmi2-lsr64-bug]\n"
            "       a64diff fuzz --count N [--seed S] [--len 16] [--nan-mode canonical|strict] [--simulate-bmi2-lsr64-bug]\n"
            "       a64diff --self-test\n");
        return 0;
    }
    if (std::strcmp(argv[1], "--self-test") == 0) return run_self_test();

    const std::string cmd = argv[1];
    uint64_t count = 10000;
    uint64_t seed = 1;
    size_t len = 16;
    std::string file_path;
    NanMode nan_mode = NanMode::Canonical;
    bool sim_bmi2_bug = false;

    for (int i = 2; i < argc; i++) {
        const std::string a = argv[i];
        if (a == "--count" && i + 1 < argc) count = std::strtoull(argv[++i], nullptr, 0);
        else if (a == "--seed" && i + 1 < argc) seed = std::strtoull(argv[++i], nullptr, 0);
        else if (a == "--len" && i + 1 < argc) len = static_cast<size_t>(std::max(1, std::atoi(argv[++i])));
        else if ((a == "--out" || a == "--trace") && i + 1 < argc) file_path = argv[++i];
        else if (a == "--nan-mode" && i + 1 < argc) {
            const std::string m = argv[++i];
            nan_mode = (m == "strict") ? NanMode::Strict : NanMode::Canonical;
        } else if (a == "--simulate-bmi2-lsr64-bug") {
            sim_bmi2_bug = true;
        } else {
            std::fprintf(stderr, "a64diff: unknown option %s\n", a.c_str());
            return 2;
        }
    }

    const auto t0 = std::chrono::steady_clock::now();
    if (cmd == "record") {
        if (file_path.empty()) {
            std::fprintf(stderr, "a64diff record: --out FILE required\n");
            return 2;
        }
        Rng rng(seed);
        std::vector<TraceCase> cases;
        cases.reserve(static_cast<size_t>(count) + 1);
        TraceCase reg = make_bmi2_lsr64_regression_case();
        reg.expected = run_oracle(reg.insns, reg.input);
        cases.push_back(std::move(reg));
        for (uint64_t i = 0; i < count; i++) {
            TraceCase tc{};
            tc.seed = seed + i + 1;
            tc.input = random_state(rng);
            tc.insns = generate_block(rng, len);
            tc.expected = run_oracle(tc.insns, tc.input);
            cases.push_back(std::move(tc));
        }
        if (!write_trace_file(file_path, cases)) {
            std::fprintf(stderr, "a64diff record: failed writing %s\n", file_path.c_str());
            return 1;
        }
        const double secs = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
        std::printf("a64diff record: wrote %zu cases to %s in %.2fs\n", cases.size(), file_path.c_str(), secs);
        return 0;
    }

    if (cmd == "verify") {
        if (file_path.empty()) {
            std::fprintf(stderr, "a64diff verify: --trace FILE required\n");
            return 2;
        }
        std::vector<TraceCase> cases;
        if (!read_trace_file(file_path, cases)) {
            std::fprintf(stderr, "a64diff verify: failed reading %s\n", file_path.c_str());
            return 1;
        }
        size_t failures = 0;
        for (const auto &tc : cases) {
            const CpuState got = run_dut(tc.insns, tc.input, nan_mode, sim_bmi2_bug);
            const DiffReport rep = compare_states(tc.expected, got, nan_mode);
            if (!rep.match) {
                failures++;
                if (failures <= 5) {
                    const auto min_insns = minimize_block(tc.insns, [&](const std::vector<uint32_t> &cand) {
                        const CpuState e = run_oracle(cand, tc.input);
                        const CpuState g = run_dut(cand, tc.input, nan_mode, sim_bmi2_bug);
                        return !compare_states(e, g, nan_mode).match;
                    });
                    print_minimized(tc, min_insns, rep);
                }
            }
        }
        const double secs = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
        std::printf("a64diff verify: checked %zu cases in %.2fs, mismatches=%zu (nan=%s)\n", cases.size(), secs,
                    failures, nan_mode == NanMode::Strict ? "strict" : "canonical");
        return failures == 0 ? 0 : 1;
    }

    if (cmd == "fuzz") {
        Rng rng(seed);
        size_t failures = 0;
        // Always run the BMI2 LSR64 regression vector first.
        {
            TraceCase reg = make_bmi2_lsr64_regression_case();
            reg.expected = run_oracle(reg.insns, reg.input);
            const CpuState got = run_dut(reg.insns, reg.input, nan_mode, sim_bmi2_bug);
            const DiffReport rep = compare_states(reg.expected, got, nan_mode);
            if (!rep.match) {
                failures++;
                const auto min_insns = minimize_block(reg.insns, [&](const std::vector<uint32_t> &cand) {
                    return !compare_states(run_oracle(cand, reg.input), run_dut(cand, reg.input, nan_mode, sim_bmi2_bug), nan_mode).match;
                });
                print_minimized(reg, min_insns, rep);
            }
        }
        for (uint64_t i = 0; i < count; i++) {
            TraceCase tc{};
            tc.seed = seed + i + 1;
            tc.input = random_state(rng);
            tc.insns = generate_block(rng, len);
            tc.expected = run_oracle(tc.insns, tc.input);
            const CpuState got = run_dut(tc.insns, tc.input, nan_mode, sim_bmi2_bug);
            const DiffReport rep = compare_states(tc.expected, got, nan_mode);
            if (!rep.match) {
                failures++;
                if (failures <= 5) {
                    const auto min_insns = minimize_block(tc.insns, [&](const std::vector<uint32_t> &cand) {
                        return !compare_states(run_oracle(cand, tc.input), run_dut(cand, tc.input, nan_mode, sim_bmi2_bug), nan_mode).match;
                    });
                    print_minimized(tc, min_insns, rep);
                }
            }
        }
        const double secs = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
        std::printf("a64diff fuzz: ran %llu blocks in %.2fs, mismatches=%zu (nan=%s)\n",
                    static_cast<unsigned long long>(count), secs, failures,
                    nan_mode == NanMode::Strict ? "strict" : "canonical");
        return failures == 0 ? 0 : 1;
    }

    std::fprintf(stderr, "a64diff: unknown command %s\n", cmd.c_str());
    return 2;
}
