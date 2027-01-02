// Wave R (E2 + H3/B6) unit tests for tbi_stats.h & build_id.h:
// Verifies lock-free fault counting, top-32 PC coverage math, E2 Go/No-Go gate (>5k/s & >70%),
// epoch-safe deferred Pending -> Masked promotion, concurrent multi-thread safety, and zero bit
// collision / parity in build_id.h across all 64 bits.
#include "build_id.h"
#include "tbi_stats.h"

#include <cstdio>
#include <cstdlib>
#include <thread>
#include <vector>

#define CHECK(cond)                                                                                \
    do {                                                                                           \
        if (!(cond)) {                                                                             \
            std::fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);          \
            std::exit(1);                                                                          \
        }                                                                                          \
    } while (0)

namespace {

using namespace a64::tbi;

void test_e2_gate_and_top32_coverage() {
    TbiTracker tr;
    const uint64_t t0 = 1000000000ull;
    for (uint64_t i = 0; i < 8000; i++) {
        const uint64_t hot_id = i & 3u;
        tr.record_fault(0x7fffa0001000ull + hot_id * 0x40, 0x1c1000000ull + hot_id * 0x10,
                        (i & 7u) == 0, 1001, t0 + i * 100000ull);
    }
    for (uint64_t i = 0; i < 2000; i++) {
        const uint64_t cold_id = 10 + (i % 20);
        tr.record_fault(0x7fffa0005000ull + cold_id * 0x40, 0x1c2000000ull + cold_id * 0x10,
                        false, 1002, t0 + 800000000ull + i * 100000ull);
    }

    const TbiSummary s = tr.compute_summary();
    CHECK(s.total_faults == 10000);
    CHECK(s.ss_faults == 1000);
    CHECK(s.gp_faults == 9000);
    CHECK(s.faults_per_sec > 9000.0);
    CHECK(s.top32_coverage_pct > 99.0);
    CHECK(s.e2_gate_triggered);
    CHECK(!s.top_pcs.empty());
    CHECK(s.top_pcs[0].count == 2000);
}

void test_e2_gate_nogo_when_below_rate() {
    TbiTracker tr;
    for (uint64_t i = 0; i < 100; i++) {
        tr.record_fault(0x7fffa0001000ull, 0x1c1000000ull, false, 1, 1000000000ull + i * 100000000ull);
    }
    const TbiSummary s = tr.compute_summary();
    CHECK(s.total_faults == 100);
    CHECK(s.faults_per_sec < 50.0);
    CHECK(!s.e2_gate_triggered);
}

void test_epoch_safe_adaptive_promotion() {
    TbiTracker tr;
    CHECK(!tr.adaptive_enabled.load());
    for (uint64_t i = 0; i < 200; i++) {
        tr.record_fault(0x7fffa0002000ull, 0x1c3000000ull, false, 1, 1000ull + i);
    }
    CHECK(tr.pending_epoch.load() == 0);
    CHECK(!tr.is_masked(0x1c3000000ull));

    tr.reset();
    tr.adaptive_threshold.store(16, std::memory_order_release);
    tr.adaptive_enabled.store(true, std::memory_order_release);
    for (uint64_t i = 0; i < 15; i++) {
        tr.record_fault(0x7fffa0002000ull, 0x1c3000000ull, false, 1, 1000ull + i);
    }
    CHECK(tr.pending_epoch.load() == 0);
    tr.record_fault(0x7fffa0002000ull, 0x1c3000000ull, false, 1, 1016ull);
    CHECK(tr.pending_epoch.load() == 1);
    CHECK(!tr.is_masked(0x1c3000000ull));

    std::vector<uint64_t> promoted;
    const size_t n = tr.drain_pending_safe([&](uint64_t gpc) { promoted.push_back(gpc); });
    CHECK(n == 1 && promoted.size() == 1 && promoted[0] == 0x1c3000000ull);
    CHECK(tr.is_masked(0x1c3000000ull));
    CHECK(tr.applied_epoch.load() == tr.pending_epoch.load());
    CHECK(tr.drain_pending_safe([&](uint64_t) { CHECK(false); }) == 0);
}

void test_multithreaded_lockfree_stress() {
    TbiTracker tr;
    tr.adaptive_threshold.store(32, std::memory_order_release);
    tr.adaptive_enabled.store(true, std::memory_order_release);

    std::vector<std::thread> threads;
    for (int t = 0; t < 4; t++) {
        threads.emplace_back([&, t] {
            for (uint64_t i = 0; i < 2000; i++) {
                const uint64_t k = static_cast<uint64_t>(t) * 2 + (i & 1u);
                tr.record_fault(0x7fffa0100000ull + k * 64, 0x1c4000000ull + k * 16,
                                (i & 3u) == 0, static_cast<uint32_t>(t + 1), 1000000ull + i * 100);
            }
        });
    }
    for (auto &th : threads) th.join();

    CHECK(tr.total_faults.load() == 8000);
    size_t promoted = 0;
    tr.drain_pending_safe([&](uint64_t) { promoted++; });
    CHECK(promoted == 8);
    CHECK(tr.masked_count.load() == 8);
}

void test_build_id_disjoint_and_parity() {
    using namespace a64::buildkey;
    BuildIdInputs def{};
    const uint64_t b0 = compute_build_id(def);
    CHECK((b0 & kMaskCodegen) == 0x61ull);
    CHECK((b0 & (kBitFuseSvc | kBitInlineObjc | kBitTimebaseApple)) == (0x7ull << 16));

    // Verify setting device_conf_bits (all 7 bits 21..27) NEVER collides with TBI_ADAPTIVE (28) or SWIFT_ARC (29)!
    BuildIdInputs with_conf = def;
    with_conf.device_conf_bits = pack_device_conf_bits(0xffffffffu);
    CHECK(with_conf.device_conf_bits == 0x7fu);
    const uint64_t b_conf = compute_build_id(with_conf);
    CHECK((b_conf & (kBitTbiAdaptive | kBitSwiftArc | kBitInlineMemOff | kBitInlineArcOff)) == 0);

    BuildIdInputs with_all = with_conf;
    with_all.tbi_adaptive = true;
    with_all.swift_arc = true;
    with_all.inline_mem = false;
    with_all.inline_arc = false;
    const uint64_t b_all = compute_build_id(with_all);
    CHECK((b_all & kMaskDeviceConf) == (b_conf & kMaskDeviceConf));
    CHECK((b_all & kBitTbiAdaptive) != 0);
    CHECK((b_all & kBitSwiftArc) != 0);
    CHECK((b_all & kBitInlineMemOff) != 0);
    CHECK((b_all & kBitInlineArcOff) != 0);
}

}  // namespace

int main() {
    test_e2_gate_and_top32_coverage();
    test_e2_gate_nogo_when_below_rate();
    test_epoch_safe_adaptive_promotion();
    test_multithreaded_lockfree_stress();
    test_build_id_disjoint_and_parity();
    std::printf("tbi_stats_test: PASS (all 5 suites)\n");
    return 0;
}
