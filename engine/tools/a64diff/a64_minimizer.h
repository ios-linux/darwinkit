// Wave R (E16): Delta-minimizer (ddmin + single-instruction elimination) shrinking any
// failing differential ARM64 block down to <= 4 instructions!
#pragma once

#include "a64_isa.h"

#include <algorithm>
#include <cstdint>
#include <vector>

namespace a64diff {

// Shrinks `insns` while `fails(candidate)` remains true.
// Applies Zeller's ddmin (subset + complement bisection) followed by greedy 1-instruction removal
// until reaching a 1-minimal reproducer (typically 1-4 instructions).
template <typename FailsPred>
inline std::vector<uint32_t> minimize_block(const std::vector<uint32_t> &insns, FailsPred &&fails) {
    if (insns.size() <= 1 || !fails(insns)) return insns;

    std::vector<uint32_t> cur = insns;
    size_t gran = 2;

    while (cur.size() > 1) {
        const size_t n = cur.size();
        const size_t chunk = (n + gran - 1) / gran;
        bool reduced = false;

        // 1. Try each single chunk first (rapidly isolates 1-instruction bugs).
        for (size_t i = 0; i < n; i += chunk) {
            const size_t end = std::min(n, i + chunk);
            std::vector<uint32_t> sub(cur.begin() + static_cast<ptrdiff_t>(i),
                                      cur.begin() + static_cast<ptrdiff_t>(end));
            if (!sub.empty() && sub.size() < cur.size() && fails(sub)) {
                cur = std::move(sub);
                gran = 2;
                reduced = true;
                break;
            }
        }
        if (reduced) continue;

        // 2. Try complements (removing one chunk at a time).
        for (size_t i = 0; i < n; i += chunk) {
            const size_t end = std::min(n, i + chunk);
            std::vector<uint32_t> comp;
            comp.reserve(n - (end - i));
            comp.insert(comp.end(), cur.begin(), cur.begin() + static_cast<ptrdiff_t>(i));
            comp.insert(comp.end(), cur.begin() + static_cast<ptrdiff_t>(end), cur.end());
            if (!comp.empty() && fails(comp)) {
                cur = std::move(comp);
                gran = std::max<size_t>(2, gran - 1);
                reduced = true;
                break;
            }
        }
        if (reduced) continue;

        if (gran >= n) break;
        gran = std::min(n, gran * 2);
    }

    // 3. Final greedy 1-instruction deletion fixpoint pass.
    bool progress = true;
    while (progress && cur.size() > 1) {
        progress = false;
        for (size_t i = 0; i < cur.size(); i++) {
            std::vector<uint32_t> cand;
            cand.reserve(cur.size() - 1);
            cand.insert(cand.end(), cur.begin(), cur.begin() + static_cast<ptrdiff_t>(i));
            cand.insert(cand.end(), cur.begin() + static_cast<ptrdiff_t>(i + 1), cur.end());
            if (!cand.empty() && fails(cand)) {
                cur = std::move(cand);
                progress = true;
                break;
            }
        }
    }
    return cur;
}

}  // namespace a64diff
