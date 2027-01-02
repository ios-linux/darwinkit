// Wave R (E16): a64diff CLI — Native-Silicon Differential ARM64 Fuzzer & Delta-Minimizer.
//
// Supports BOTH subcommand form AND flag-first form (Seam D M5 <-> M8 compatibility):
//   a64diff record --count N [--seed S] [--len 16] --out <file.a64trace> [--json]
//   a64diff --mode oracle --blocks N [--seed S] [--len 16] --out <file.a64trace> [--json]
//   a64diff verify --trace <file.a64trace> [--nan-mode canonical|strict] [--require-dynarmic] [--json]
//   a64diff --mode compare --oracle <file.a64trace> [--nan-mode canonical|strict] [--require-dynarmic] [--json]
//   a64diff fuzz --count N [--seed S] [--len 16] [--nan-mode canonical|strict] [--require-dynarmic] [--json]
//   a64diff --self-test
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

constexpr bool kBuiltWithDynarmic =
#if defined(A64DIFF_WITH_DYNARMIC)
    true;
#else
    false;
#endif

const char *active_dut_name(bool sim_bmi2_bug) {
    if (sim_bmi2_bug) return "reference-simulated-bmi2-bug";
    return kBuiltWithDynarmic ? "dynarmic" : "reference";
}

const char *active_oracle_name() {
#if defined(__aarch64__) && defined(__linux__)
    return "arm64-silicon";
#else
    return "reference";
#endif
}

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
    std::fprintf(stderr, "MISMATCH seed=0x%llx (%zu -> %zu insns): %s\n", static_cast<unsigned long long>(tc.seed),
                 tc.insns.size(), min_insns.size(), rep.summary.c_str());
    for (size_t i = 0; i < min_insns.size(); i++) {
        std::fprintf(stderr, "  [%zu] %08x  %s\n", i, min_insns[i], disasm_a64(min_insns[i]).c_str());
    }
}

int run_self_test() {
    const uint64_t msb = 0x8000000000000000ull;
    if (ir_logical_shift_right_64(msb, 63, false) != 1ull) return 1;
    if (ir_logical_shift_right_64(msb, 64, false) != 0ull) return 1;
    if (ir_logical_shift_right_64(msb, 63, true) != 0ull) return 1;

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
    std::printf("a64diff self-test PASS (oracle=%s dut=%s; BMI2 LSR64 x>>63 caught & shrunk %zu -> %zu insn: %s; 500/500 clean)\n",
                active_oracle_name(), active_dut_name(false), reg.insns.size(), min_insns.size(),
                disasm_a64(min_insns[0]).c_str());
    return 0;
}

}  // namespace

int main(int argc, char **argv) {
    if (argc < 2 || std::strcmp(argv[1], "--help") == 0 || std::strcmp(argv[1], "-h") == 0) {
        std::printf(
            "usage: a64diff record|--mode oracle --count|--blocks N [--seed S] [--len 16] --out FILE [--json]\n"
            "       a64diff verify|--mode compare --trace|--oracle FILE [--nan-mode canonical|strict] [--require-dynarmic] [--json]\n"
            "       a64diff fuzz|--mode fuzz --count|--blocks N [--seed S] [--len 16] [--nan-mode canonical|strict] [--require-dynarmic] [--json]\n"
            "       a64diff --self-test\n");
        return 0;
    }

    std::string cmd;
    int arg_start = 1;
    if (argv[1][0] != '-') {
        cmd = argv[1];
        arg_start = 2;
    }

    uint64_t count = 10000;
    uint64_t seed = 1;
    size_t len = 16;
    std::string out_path;
    std::string trace_path;
    NanMode nan_mode = NanMode::Canonical;
    bool sim_bmi2_bug = false;
    bool require_dynarmic = false;
    bool json_out = false;
    bool self_test = false;

    for (int i = arg_start; i < argc; i++) {
        const std::string a = argv[i];
        if (a == "--self-test") self_test = true;
        else if (a == "--mode" && i + 1 < argc) {
            const std::string m = argv[++i];
            if (m == "oracle" || m == "record") cmd = "record";
            else if (m == "compare" || m == "verify") cmd = "verify";
            else if (m == "fuzz") cmd = "fuzz";
            else {
                std::fprintf(stderr, "a64diff: unknown --mode %s\n", m.c_str());
                return 2;
            }
        } else if ((a == "--count" || a == "--blocks") && i + 1 < argc) {
            count = std::strtoull(argv[++i], nullptr, 0);
        } else if (a == "--seed" && i + 1 < argc) {
            seed = std::strtoull(argv[++i], nullptr, 0);
        } else if (a == "--len" && i + 1 < argc) {
            len = static_cast<size_t>(std::max(1, std::atoi(argv[++i])));
        } else if (a == "--out" && i + 1 < argc) {
            out_path = argv[++i];
        } else if ((a == "--trace" || a == "--oracle") && i + 1 < argc) {
            trace_path = argv[++i];
        } else if (a == "--nan-mode" && i + 1 < argc) {
            const std::string m = argv[++i];
            nan_mode = (m == "strict") ? NanMode::Strict : NanMode::Canonical;
        } else if (a == "--strict-nan") {
            nan_mode = NanMode::Strict;
        } else if (a == "--simulate-bmi2-lsr64-bug") {
            sim_bmi2_bug = true;
        } else if (a == "--require-dynarmic") {
            require_dynarmic = true;
        } else if (a == "--json") {
            json_out = true;
        } else {
            std::fprintf(stderr, "a64diff: unknown option %s\n", a.c_str());
            return 2;
        }
    }

    if (require_dynarmic && !kBuiltWithDynarmic) {
        std::fprintf(stderr,
                     "a64diff: --require-dynarmic set, but binary was built WITHOUT -DA64DIFF_WITH_DYNARMIC=ON "
                     "(refusing to fall back silently to reference interpreter!)\n");
        return 2;
    }

    if (self_test) return run_self_test();
    const auto t0 = std::chrono::steady_clock::now();

    if (cmd == "record") {
        if (out_path.empty()) {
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
            tc.input_seed = rng.next() | 1ull;
            Rng ir(tc.input_seed);
            tc.input = random_state(ir);
            tc.insns = generate_block(rng, len);
            tc.expected = run_oracle(tc.insns, tc.input);
            cases.push_back(std::move(tc));
        }
        if (!write_trace_file(out_path, cases)) {
            std::fprintf(stderr, "a64diff record: failed writing %s\n", out_path.c_str());
            return 1;
        }
        const double secs = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
        if (json_out) {
            std::printf("{\"mode\":\"record\",\"oracle\":\"%s\",\"dut\":\"%s\",\"cases\":%zu,\"out\":\"%s\",\"secs\":%.3f}\n",
                        active_oracle_name(), active_dut_name(sim_bmi2_bug), cases.size(), out_path.c_str(), secs);
        } else {
            std::printf("a64diff record: wrote %zu cases (oracle=%s) to %s in %.2fs\n", cases.size(),
                        active_oracle_name(), out_path.c_str(), secs);
        }
        return 0;
    }

    if (cmd == "verify") {
        if (trace_path.empty()) {
            std::fprintf(stderr, "a64diff verify: --trace/--oracle FILE required\n");
            return 2;
        }
        std::vector<TraceCase> cases;
        if (!read_trace_file(trace_path, cases)) {
            std::fprintf(stderr, "a64diff verify: failed reading %s\n", trace_path.c_str());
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
        const char *dut = active_dut_name(sim_bmi2_bug);
        const char *nan_s = nan_mode == NanMode::Strict ? "strict" : "canonical";
        char jbuf[512];
        std::snprintf(jbuf, sizeof jbuf,
                      "{\"mode\":\"verify\",\"dut\":\"%s\",\"cases\":%zu,\"mismatches\":%zu,\"nan_mode\":\"%s\",\"secs\":%.3f}\n",
                      dut, cases.size(), failures, nan_s, secs);
        if (!out_path.empty()) {
            if (std::FILE *rf = std::fopen(out_path.c_str(), "wb")) {
                std::fwrite(jbuf, 1, std::strlen(jbuf), rf);
                std::fclose(rf);
            } else {
                std::fprintf(stderr, "a64diff verify: failed writing report %s\n", out_path.c_str());
                return 1;
            }
        }
        if (json_out) {
            std::fputs(jbuf, stdout);
        } else {
            std::printf("a64diff verify: checked %zu cases (dut=%s) in %.2fs, mismatches=%zu (nan=%s)\n", cases.size(),
                        dut, secs, failures, nan_s);
        }
        return failures == 0 ? 0 : 1;
    }

    if (cmd == "fuzz") {
        Rng rng(seed);
        size_t failures = 0;
        {
            TraceCase reg = make_bmi2_lsr64_regression_case();
            reg.expected = run_oracle(reg.insns, reg.input);
            const CpuState got = run_dut(reg.insns, reg.input, nan_mode, sim_bmi2_bug);
            const DiffReport rep = compare_states(reg.expected, got, nan_mode);
            if (!rep.match) {
                failures++;
                const auto min_insns = minimize_block(reg.insns, [&](const std::vector<uint32_t> &cand) {
                    return !compare_states(run_oracle(cand, reg.input),
                                           run_dut(cand, reg.input, nan_mode, sim_bmi2_bug), nan_mode)
                                .match;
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
                        return !compare_states(run_oracle(cand, tc.input),
                                               run_dut(cand, tc.input, nan_mode, sim_bmi2_bug), nan_mode)
                                    .match;
                    });
                    print_minimized(tc, min_insns, rep);
                }
            }
        }
        const double secs = std::chrono::duration<double>(std::chrono::steady_clock::now() - t0).count();
        const char *dut = active_dut_name(sim_bmi2_bug);
        const char *nan_s = nan_mode == NanMode::Strict ? "strict" : "canonical";
        char jbuf[512];
        std::snprintf(jbuf, sizeof jbuf,
                      "{\"mode\":\"fuzz\",\"oracle\":\"%s\",\"dut\":\"%s\",\"blocks\":%llu,\"mismatches\":%zu,\"nan_mode\":\"%s\",\"secs\":%.3f}\n",
                      active_oracle_name(), dut, static_cast<unsigned long long>(count), failures, nan_s, secs);
        if (!out_path.empty()) {
            if (std::FILE *rf = std::fopen(out_path.c_str(), "wb")) {
                std::fwrite(jbuf, 1, std::strlen(jbuf), rf);
                std::fclose(rf);
            } else {
                std::fprintf(stderr, "a64diff fuzz: failed writing report %s\n", out_path.c_str());
                return 1;
            }
        }
        if (json_out) {
            std::fputs(jbuf, stdout);
        } else {
            std::printf("a64diff fuzz: ran %llu blocks (oracle=%s dut=%s) in %.2fs, mismatches=%zu (nan=%s)\n",
                        static_cast<unsigned long long>(count), active_oracle_name(), dut, secs, failures, nan_s);
        }
        return failures == 0 ? 0 : 1;
    }

    std::fprintf(stderr, "a64diff: unknown command/mode '%s'\n", cmd.c_str());
    return 2;
}
