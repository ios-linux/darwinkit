// x86Sim Wave R (E2): Lock-free, async-signal-safe TBI (#GP/#SS SI_KERNEL) fault telemetry,
// top-32 PC ring/table, and epoch-safe gated adaptive TBI masking (X86SIM_A64_TBISTATS=1,
// X86SIM_A64_TBI_ADAPTIVE=1).
//
// CRITICAL SAFETY INVARIANT (P2-14 / jit.cpp:1164):
// Never acquire mutexes, allocate memory, call mprotect(), or patch live shared JIT code inside
// SIGSEGV/SIGBUS handlers. All signal-handler work here uses lock-free atomics only; adaptive
// masking promotions are queued as Pending and drained exclusively at safe points outside
// signal context.
#pragma once

#include <algorithm>
#include <array>
#include <atomic>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <vector>

namespace a64::tbi {

constexpr size_t kRingCap = 256;
constexpr size_t kTopN = 32;
constexpr size_t kPcTableCap = 64;
constexpr size_t kAdaptiveCap = 64;
constexpr uint64_t kDefaultAdaptiveThreshold = 64;

struct TbiEvent {
    uint64_t host_rip = 0;
    uint64_t guest_pc = 0;
    uint32_t is_bus = 0;
    uint32_t tid = 0;
};

struct PcSlot {
    std::atomic<uint64_t> host_rip{0};
    std::atomic<uint64_t> guest_pc{0};
    std::atomic<uint64_t> count{0};
};

struct TopEntry {
    uint64_t host_rip = 0;
    uint64_t guest_pc = 0;
    uint64_t count = 0;
};

struct TbiSummary {
    uint64_t total_faults = 0;
    uint64_t gp_faults = 0;
    uint64_t ss_faults = 0;
    double elapsed_secs = 0.0;
    double faults_per_sec = 0.0;
    double top32_coverage_pct = 0.0;
    bool e2_gate_triggered = false;  // >5,000 faults/s AND top-32 PCs cover >70%
    std::vector<TopEntry> top_pcs;
};

enum class MaskState : uint8_t {
    Empty = 0,
    Pending = 1,
    Masked = 2,
};

struct AdaptiveSlot {
    std::atomic<uint64_t> guest_pc{0};
    std::atomic<uint8_t> state{0};
};

class TbiTracker {
public:
    TbiTracker() = default;

    std::atomic<uint64_t> total_faults{0};
    std::atomic<uint64_t> gp_faults{0};
    std::atomic<uint64_t> ss_faults{0};
    std::atomic<uint64_t> first_ns{0};
    std::atomic<uint64_t> last_ns{0};
    std::atomic<uint64_t> ring_head{0};

    std::array<TbiEvent, kRingCap> ring{};
    std::array<PcSlot, kPcTableCap> pc_table{};

    // Epoch-safe adaptive TBI masking table (gated by X86SIM_A64_TBI_ADAPTIVE=1, default OFF).
    std::atomic<bool> adaptive_enabled{false};
    std::atomic<uint64_t> adaptive_threshold{kDefaultAdaptiveThreshold};
    std::atomic<uint64_t> pending_epoch{0};
    std::atomic<uint64_t> applied_epoch{0};
    std::atomic<uint64_t> masked_count{0};
    std::array<AdaptiveSlot, kAdaptiveCap> adaptive_table{};

    void reset() {
        total_faults.store(0, std::memory_order_relaxed);
        gp_faults.store(0, std::memory_order_relaxed);
        ss_faults.store(0, std::memory_order_relaxed);
        first_ns.store(0, std::memory_order_relaxed);
        last_ns.store(0, std::memory_order_relaxed);
        ring_head.store(0, std::memory_order_relaxed);
        for (auto &e : ring) e = TbiEvent{};
        for (auto &s : pc_table) {
            s.host_rip.store(0, std::memory_order_relaxed);
            s.guest_pc.store(0, std::memory_order_relaxed);
            s.count.store(0, std::memory_order_relaxed);
        }
        pending_epoch.store(0, std::memory_order_relaxed);
        applied_epoch.store(0, std::memory_order_relaxed);
        masked_count.store(0, std::memory_order_relaxed);
        for (auto &s : adaptive_table) {
            s.guest_pc.store(0, std::memory_order_relaxed);
            s.state.store(static_cast<uint8_t>(MaskState::Empty), std::memory_order_relaxed);
        }
    }

    // 100% async-signal-safe, lock-free fault recorder. Returns the approximate fault count for this PC.
    uint64_t record_fault(uint64_t host_rip, uint64_t guest_pc, bool is_bus, uint32_t tid, uint64_t now_ns) {
        total_faults.fetch_add(1, std::memory_order_relaxed);
        if (is_bus) ss_faults.fetch_add(1, std::memory_order_relaxed);
        else gp_faults.fetch_add(1, std::memory_order_relaxed);

        uint64_t expected_first = 0;
        first_ns.compare_exchange_strong(expected_first, now_ns, std::memory_order_relaxed);
        last_ns.store(now_ns, std::memory_order_relaxed);

        const uint64_t idx = ring_head.fetch_add(1, std::memory_order_relaxed) & (kRingCap - 1);
        ring[idx].host_rip = host_rip;
        ring[idx].guest_pc = guest_pc;
        ring[idx].is_bus = is_bus ? 1u : 0u;
        ring[idx].tid = tid;

        const uint64_t key = host_rip ? host_rip : guest_pc;
        uint64_t slot_count = 1;
        if (key != 0) {
            const size_t start = static_cast<size_t>((key * 0x9e3779b97f4a7c15ull) >> 58) & (kPcTableCap - 1);
            size_t min_idx = start;
            uint64_t min_cnt = ~0ull;
            bool stored = false;
            for (size_t probe = 0; probe < kPcTableCap; probe++) {
                const size_t i = (start + probe) & (kPcTableCap - 1);
                uint64_t cur = pc_table[i].host_rip.load(std::memory_order_relaxed);
                if (cur == key) {
                    slot_count = pc_table[i].count.fetch_add(1, std::memory_order_relaxed) + 1;
                    if (guest_pc && pc_table[i].guest_pc.load(std::memory_order_relaxed) == 0) {
                        pc_table[i].guest_pc.store(guest_pc, std::memory_order_relaxed);
                    }
                    stored = true;
                    break;
                }
                if (cur == 0) {
                    if (pc_table[i].host_rip.compare_exchange_strong(cur, key, std::memory_order_acq_rel,
                                                                     std::memory_order_relaxed)) {
                        pc_table[i].guest_pc.store(guest_pc, std::memory_order_relaxed);
                        slot_count = pc_table[i].count.fetch_add(1, std::memory_order_relaxed) + 1;
                        stored = true;
                        break;
                    }
                    if (cur == key) {
                        slot_count = pc_table[i].count.fetch_add(1, std::memory_order_relaxed) + 1;
                        stored = true;
                        break;
                    }
                }
                const uint64_t c = pc_table[i].count.load(std::memory_order_relaxed);
                if (c < min_cnt) {
                    min_cnt = c;
                    min_idx = i;
                }
            }
            if (!stored) {
                // Space-saving replacement of the coldest slot without locking.
                pc_table[min_idx].host_rip.store(key, std::memory_order_relaxed);
                pc_table[min_idx].guest_pc.store(guest_pc, std::memory_order_relaxed);
                slot_count = pc_table[min_idx].count.fetch_add(1, std::memory_order_relaxed) + 1;
            }
        }

        if (adaptive_enabled.load(std::memory_order_relaxed) && guest_pc != 0 &&
            slot_count >= adaptive_threshold.load(std::memory_order_relaxed)) {
            enqueue_adaptive_mask(guest_pc);
        }
        return slot_count;
    }

    // Signal-safe enqueue of a hot guest PC for deferred epoch-safe masking.
    bool enqueue_adaptive_mask(uint64_t guest_pc) {
        if (guest_pc == 0) return false;
        const size_t start = static_cast<size_t>((guest_pc * 0x9e3779b97f4a7c15ull) >> 58) & (kAdaptiveCap - 1);
        for (size_t probe = 0; probe < kAdaptiveCap; probe++) {
            const size_t i = (start + probe) & (kAdaptiveCap - 1);
            uint64_t cur = adaptive_table[i].guest_pc.load(std::memory_order_acquire);
            if (cur == guest_pc) return false;  // Already Pending or Masked.
            if (cur == 0) {
                if (adaptive_table[i].guest_pc.compare_exchange_strong(cur, guest_pc, std::memory_order_acq_rel,
                                                                       std::memory_order_acquire)) {
                    adaptive_table[i].state.store(static_cast<uint8_t>(MaskState::Pending), std::memory_order_release);
                    pending_epoch.fetch_add(1, std::memory_order_release);
                    return true;
                }
                if (cur == guest_pc) return false;
            }
        }
        return false;
    }

    // Safe-point drainer (MUST be called OUTSIDE SIGSEGV/SIGBUS). Promotes Pending -> Masked
    // and invokes on_promote(guest_pc) for each newly masked PC.
    template <typename Fn>
    size_t drain_pending_safe(Fn &&on_promote) {
        const uint64_t target_epoch = pending_epoch.load(std::memory_order_acquire);
        if (target_epoch == applied_epoch.load(std::memory_order_acquire)) return 0;
        size_t promoted = 0;
        for (auto &slot : adaptive_table) {
            uint8_t expected = static_cast<uint8_t>(MaskState::Pending);
            if (slot.state.compare_exchange_strong(expected, static_cast<uint8_t>(MaskState::Masked),
                                                   std::memory_order_acq_rel, std::memory_order_relaxed)) {
                const uint64_t pc = slot.guest_pc.load(std::memory_order_acquire);
                if (pc != 0) {
                    on_promote(pc);
                    masked_count.fetch_add(1, std::memory_order_relaxed);
                    promoted++;
                }
            }
        }
        uint64_t prev = applied_epoch.load(std::memory_order_acquire);
        while (prev < target_epoch &&
               !applied_epoch.compare_exchange_weak(prev, target_epoch, std::memory_order_release,
                                                    std::memory_order_relaxed)) {}
        return promoted;
    }

    // Lock-free query for the translator / AOT profile builder.
    bool is_masked(uint64_t guest_pc) const {
        if (guest_pc == 0 || masked_count.load(std::memory_order_relaxed) == 0) return false;
        const size_t start = static_cast<size_t>((guest_pc * 0x9e3779b97f4a7c15ull) >> 58) & (kAdaptiveCap - 1);
        for (size_t probe = 0; probe < kAdaptiveCap; probe++) {
            const size_t i = (start + probe) & (kAdaptiveCap - 1);
            const uint64_t cur = adaptive_table[i].guest_pc.load(std::memory_order_acquire);
            if (cur == 0) return false;
            if (cur == guest_pc) {
                return adaptive_table[i].state.load(std::memory_order_acquire) == static_cast<uint8_t>(MaskState::Masked);
            }
        }
        return false;
    }

    // Loads pre-profiled hot TBI guest PCs (hex per line) for AOT compile-time masking.
    size_t load_profile(const char *path) {
        if (!path || !*path) return 0;
        std::FILE *f = std::fopen(path, "r");
        if (!f) return 0;
        char line[128];
        size_t loaded = 0;
        while (std::fgets(line, sizeof line, f)) {
            if (line[0] == '#' || line[0] == '\n') continue;
            char *end = nullptr;
            const uint64_t pc = std::strtoull(line, &end, 16);
            if (end != line && pc != 0) {
                if (enqueue_adaptive_mask(pc)) loaded++;
            }
        }
        std::fclose(f);
        drain_pending_safe([](uint64_t) {});
        return loaded;
    }

    // Safe outside signal context: aggregates top-32 PCs and evaluates the E2 Go/No-Go gate.
    TbiSummary compute_summary() const {
        TbiSummary s{};
        s.total_faults = total_faults.load(std::memory_order_relaxed);
        s.gp_faults = gp_faults.load(std::memory_order_relaxed);
        s.ss_faults = ss_faults.load(std::memory_order_relaxed);
        const uint64_t t0 = first_ns.load(std::memory_order_relaxed);
        const uint64_t t1 = last_ns.load(std::memory_order_relaxed);
        if (t0 > 0 && t1 > t0) {
            s.elapsed_secs = static_cast<double>(t1 - t0) * 1e-9;
            s.faults_per_sec = static_cast<double>(s.total_faults) / s.elapsed_secs;
        }
        s.top_pcs.reserve(kPcTableCap);
        for (const auto &slot : pc_table) {
            const uint64_t rip = slot.host_rip.load(std::memory_order_relaxed);
            const uint64_t cnt = slot.count.load(std::memory_order_relaxed);
            if (rip != 0 && cnt > 0) {
                s.top_pcs.push_back({rip, slot.guest_pc.load(std::memory_order_relaxed), cnt});
            }
        }
        std::sort(s.top_pcs.begin(), s.top_pcs.end(),
                  [](const TopEntry &a, const TopEntry &b) { return a.count > b.count; });
        if (s.top_pcs.size() > kTopN) s.top_pcs.resize(kTopN);
        uint64_t top_sum = 0;
        for (const auto &e : s.top_pcs) top_sum += e.count;
        if (s.total_faults > 0) {
            s.top32_coverage_pct = 100.0 * static_cast<double>(std::min(top_sum, s.total_faults)) /
                                   static_cast<double>(s.total_faults);
        }
        s.e2_gate_triggered = (s.faults_per_sec > 5000.0) && (s.top32_coverage_pct > 70.0);
        return s;
    }
};

}  // namespace a64::tbi
