// Wave R (E2) unit tests for tbi_stats.h:
// Verifies lock-free fault counting, top-32 PC coverage math, E2 Go/No-Go gate (>5k/s & >70%),
// epoch-safe deferred Pending -> Masked promotion, and concurrent multi-thread safety.
#include "tbi_stats.h"

#include <cassert>
#include <cstdio>
#include <thread>
#include <vector>

namespace {

using namespace a64::tbi;

void test_e2_gate_and_top32_coverage() {
    TbiTracker tr;
    // Simulate 10,000 faults over 1.0 second (10,000 faults/s > 5,000/s):
    // 80% concentrated in 4 hot PCs, 20% spread across 20 cold PCs.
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
    assert(s.total_faults == 10000);
    assert(s.ss_faults == 1000);
    assert(s.gp_faults == 9000);
    assert(s.faults_per_sec > 9000.0);
    assert(s.top32_coverage_pct > 99.0);
    assert(s.e2_gate_triggered);
    assert(!s.top_pcs.empty());
    assert(s.top_pcs[0].count == 2000);
}

void test_e2_gate_nogo_when_below_rate() {
    TbiTracker tr;
    // 100 faults over 10 seconds -> 10 faults/s -> E2 gate MUST remain NO-GO.
    for (uint64_t i = 0; i < 100; i++) {
        tr.record_fault(0x7fffa0001000ull, 0x1c1000000ull, false, 1, 1000000000ull + i * 100000000ull);
    }
    const TbiSummary s = tr.compute_summary();
    assert(s.total_faults == 100);
    assert(s.faults_per_sec < 50.0);
    assert(!s.e2_gate_triggered);
}

void test_epoch_safe_adaptive_promotion() {
    TbiTracker tr;
    // Default OFF: never promotes even after 1000 faults.
    assert(!tr.adaptive_enabled.load());
    for (uint64_t i = 0; i < 200; i++) {
        tr.record_fault(0x7fffa0002000ull, 0x1c3000000ull, false, 1, 1000ull + i);
    }
    assert(tr.pending_epoch.load() == 0);
    assert(!tr.is_masked(0x1c3000000ull));

    // Enable gated adaptive masking with threshold 16.
    tr.reset();
    tr.adaptive_threshold.store(16, std::memory_order_release);
    tr.adaptive_enabled.store(true, std::memory_order_release);
    for (uint64_t i = 0; i < 15; i++) {
        tr.record_fault(0x7fffa0002000ull, 0x1c3000000ull, false, 1, 1000ull + i);
    }
    assert(tr.pending_epoch.load() == 0);
    tr.record_fault(0x7fffa0002000ull, 0x1c3000000ull, false, 1, 1016ull);
    assert(tr.pending_epoch.load() == 1);
    // Still Pending (not Masked yet) until safe-point drain outside signal handler!
    assert(!tr.is_masked(0x1c3000000ull));

    std::vector<uint64_t> promoted;
    const size_t n = tr.drain_pending_safe([&](uint64_t gpc) { promoted.push_back(gpc); });
    assert(n == 1 && promoted.size() == 1 && promoted[0] == 0x1c3000000ull);
    assert(tr.is_masked(0x1c3000000ull));
    assert(tr.applied_epoch.load() == tr.pending_epoch.load());
    // Subsequent drain is a fast no-op.
    assert(tr.drain_pending_safe([&](uint64_t) { assert(false); }) == 0);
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

    assert(tr.total_faults.load() == 8000);
    size_t promoted = 0;
    tr.drain_pending_safe([&](uint64_t) { promoted++; });
    assert(promoted == 8);
    assert(tr.masked_count.load() == 8);
}

}  // namespace

int main() {
    test_e2_gate_and_top32_coverage();
    test_e2_gate_nogo_when_below_rate();
    test_epoch_safe_adaptive_promotion();
    test_multithreaded_lockfree_stress();
    std::printf("tbi_stats_test: PASS (all 4 suites)\n");
    return 0;
}
