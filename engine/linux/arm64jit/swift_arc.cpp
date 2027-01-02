// x86Sim Wave R (E4, #133): Runtime integration for Swift ARC fast paths
// (_swift_retain, _swift_release, _swift_bridgeObjectRetain, _swift_bridgeObjectRelease).
//
// Gated behind X86SIM_A64_SWIFT_ARC=1 (default OFF) so E4 paired ABBA benchmarks can measure
// exact delta cleanly with a 0-fault gate.
#include "a64.h"
#include "swift_arc.h"

#include <atomic>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

namespace a64 {

namespace {

struct SwiftArcSite {
    u64 addr = 0;
    u32 w0 = 0;
    bool is_release = false;
    bool is_bridge = false;
    u32 svc = 0;
};

SwiftArcSite g_sites[4]{};
bool g_enabled = false;
std::atomic<u64> g_fast_retain{0}, g_fast_release{0}, g_fallback_retain{0}, g_fallback_release{0};

// Without Dynarmic direct InlineHookKind::SwiftRetain..SwiftBridgeObjectRelease support,
// intercepting via CallSVC would cross the host boundary on every ARC call (net slowdown).
// Therefore `X86SIM_A64_SWIFT_ARC=1` arms ONLY when DYNARMIC_HAS_SWIFT_ARC_HOOKS is defined;
// `X86SIM_A64_SWIFT_ARC=force` explicitly enables the CallSVC test/validation path!
enum class ArcMode { Off, InlineOnly, ForceSvc };

ArcMode env_mode() {
    static const ArcMode m = [] {
        const char *e = getenv("X86SIM_A64_SWIFT_ARC");
        if (!e || !*e || !strcmp(e, "0")) return ArcMode::Off;
        if (!strcmp(e, "force")) return ArcMode::ForceSvc;
        return atoi(e) == 1 ? ArcMode::InlineOnly : ArcMode::Off;
    }();
    return m;
}

struct GuestStateAdapter {
    GuestThread &t;
    u64 x(int r) const { return t.x(r); }
    void set_x(int r, u64 v) { t.set_x(r, v); }
    u64 sp() const { return t.sp(); }
    void set_sp(u64 v) { t.jit->SetSP(v); }
    u64 rd64(u64 a) const { return GuestThread::rd<u64>(a); }
    void wr64(u64 a, u64 v) { GuestThread::wr<u64>(a, v); }
    void set_pc(u64 pc) { t.jit->SetPC(pc); }
};

}  // namespace

void swift_arc_prepare(const std::string &cache_path) {
    const ArcMode mode = env_mode();
    if (mode == ArcMode::Off) return;
#if !defined(DYNARMIC_HAS_SWIFT_ARC_HOOKS)
    if (mode == ArcMode::InlineOnly) {
        if (getenv("X86SIM_A64_STATS") || getenv("X86SIM_A64_SWIFT_ARC_STATS")) {
            logf("swift_arc: X86SIM_A64_SWIFT_ARC=1 skipped (dynarmic built without DYNARMIC_HAS_SWIFT_ARC_HOOKS; set =force for CallSVC validation)");
        }
        return;
    }
#endif
    std::vector<u64> addrs;
    auto names = cache_exports(cache_path, "/usr/lib/swift/libswiftCore.dylib", &addrs, nullptr, nullptr, /*optional=*/true);
    if (names.empty()) return;

    struct Spec {
        const char *sym;
        bool is_release;
        bool is_bridge;
        u32 svc;
    };
    static constexpr Spec kSpecs[4] = {
        {"_swift_retain", false, false, kSwiftRetainSvc},
        {"_swift_release", true, false, kSwiftReleaseSvc},
        {"_swift_bridgeObjectRetain", false, true, kSwiftBridgeRetainSvc},
        {"_swift_bridgeObjectRelease", true, true, kSwiftBridgeReleaseSvc},
    };

    std::vector<u64> req;
    int map_idx[4] = {-1, -1, -1, -1};
    for (int s = 0; s < 4; s++) {
        for (size_t i = 0; i < names.size(); i++) {
            if (addrs[i] != 0 && addrs[i] != ~0ull && names[i] == kSpecs[s].sym) {
                map_idx[s] = static_cast<int>(req.size());
                req.push_back(addrs[i]);
                break;
            }
        }
    }
    if (req.empty()) return;

    std::vector<u32> words;
    std::vector<uint8_t> ok;
    cache_read_words(cache_path, req, 1, words, ok);

    int armed = 0;
    for (int s = 0; s < 4; s++) {
        const int idx = map_idx[s];
        if (idx < 0 || !ok[static_cast<size_t>(idx)]) continue;
        const u32 w0 = words[static_cast<size_t>(idx)];
        if (!swift_arc::swift_arc_w0_supported(w0)) {
            logf("swift_arc: skip %s at %#lx (unsupported w0=%#010x)", kSpecs[s].sym,
                 static_cast<unsigned long>(req[static_cast<size_t>(idx)]), w0);
            continue;
        }
        g_sites[s] = {req[static_cast<size_t>(idx)], w0, kSpecs[s].is_release, kSpecs[s].is_bridge, kSpecs[s].svc};
        armed++;
#if defined(DYNARMIC_HAS_SWIFT_ARC_HOOKS)
        // When linked against a dynarmic build exposing InlineHookKind::SwiftRetain..SwiftBridgeObjectRelease,
        // arm direct x86-64 inline hooks (100% AOT-persistable, zero CallSVC boundary).
        using HK = Dynarmic::A64::UserConfig::InlineHookKind;
        const HK hk = s == 0 ? HK::SwiftRetain
                    : s == 1 ? HK::SwiftRelease
                    : s == 2 ? HK::SwiftBridgeObjectRetain
                             : HK::SwiftBridgeObjectRelease;
        inline_hook_register(g_sites[s].addr, g_sites[s].addr + 4, hk, w0);
#endif
    }
    g_enabled = armed > 0;
    if (g_enabled && (getenv("X86SIM_A64_STATS") || getenv("X86SIM_A64_SWIFT_ARC_STATS"))) {
        logf("swift_arc: armed %d/4 hooks (retain=%#lx release=%#lx bridgeRetain=%#lx bridgeRelease=%#lx)", armed,
             static_cast<unsigned long>(g_sites[0].addr), static_cast<unsigned long>(g_sites[1].addr),
             static_cast<unsigned long>(g_sites[2].addr), static_cast<unsigned long>(g_sites[3].addr));
    }
}

std::optional<u32> swift_arc_read_code(u64 a) {
    if (__builtin_expect(!g_enabled, 1)) return std::nullopt;
#if defined(DYNARMIC_HAS_SWIFT_ARC_HOOKS)
    (void)a;
    return std::nullopt;
#else
    const u64 ca = a & GuestThread::kTbi;
    for (int s = 0; s < 4; s++) {
        if (g_sites[s].addr && ca == g_sites[s].addr) {
            return 0xd4000001u | (g_sites[s].svc << 5);
        }
    }
    return std::nullopt;
#endif
}

void swift_arc_step(GuestThread &t, u32 swi) {
    const int s = swi == kSwiftRetainSvc ? 0
                : swi == kSwiftReleaseSvc ? 1
                : swi == kSwiftBridgeRetainSvc ? 2
                : swi == kSwiftBridgeReleaseSvc ? 3
                                                : -1;
    if (s < 0 || !g_sites[s].addr) return;
    const SwiftArcSite &site = g_sites[s];

    const u64 obj = t.x(0);
    uint64_t *rc_word = nullptr;
    if (obj != 0) {
        const bool tagged = site.is_bridge ? ((obj & swift_arc::kSwiftBridgeTagMask) != 0)
                                           : (static_cast<int64_t>(obj) < 0);
        if (!tagged) {
            const u64 ptr = obj & GuestThread::kTbi;
            uint64_t probe_rc = 0;
            // M1: probe guest HeapObject refCounts address via safe_read before atomic host deref
            // so a corrupted/unmapped guest pointer NEVER crashes the host with SIGSEGV!
            if (ptr >= 0x10000ull && ptr < 0x800000000000ull && (ptr & 7u) == 0 &&
                safe_read(ptr + swift_arc::kRefCountOffset, &probe_rc, sizeof probe_rc)) {
                rc_word = reinterpret_cast<uint64_t *>(ptr + swift_arc::kRefCountOffset);
            }
        }
    }

    const swift_arc::ArcFastResult res =
        site.is_release ? swift_arc::try_swift_release_word(obj, site.is_bridge, rc_word)
                        : swift_arc::try_swift_retain_word(obj, site.is_bridge, rc_word);

    if (swift_arc::is_fast_handled(res)) {
        if (site.is_release) g_fast_release.fetch_add(1, std::memory_order_relaxed);
        else g_fast_retain.fetch_add(1, std::memory_order_relaxed);
        // swift_retain / swift_bridgeObjectRetain return obj in x0; swift_release preserves ABI.
        t.jit->SetPC(t.x(30));
        return;
    }

    if (site.is_release) g_fallback_release.fetch_add(1, std::memory_order_relaxed);
    else g_fallback_retain.fetch_add(1, std::memory_order_relaxed);

    GuestStateAdapter adapter{t};
    swift_arc::emit_replay_w0_fallback(adapter, site.addr, site.w0);
}

void swift_arc_stats() {
    if (!g_enabled) return;
    logf("swift_arc: retain fast=%llu fallback=%llu | release fast=%llu fallback=%llu",
         static_cast<unsigned long long>(g_fast_retain.load(std::memory_order_relaxed)),
         static_cast<unsigned long long>(g_fallback_retain.load(std::memory_order_relaxed)),
         static_cast<unsigned long long>(g_fast_release.load(std::memory_order_relaxed)),
         static_cast<unsigned long long>(g_fallback_release.load(std::memory_order_relaxed)));
}

}  // namespace a64
