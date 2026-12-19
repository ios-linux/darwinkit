// libarm64jit: objc_msgSend fast paths.
//
// Two modes (in preference order):
//   1. Inline x86 probe in dynarmic (default): when a block at _objc_msgSend is translated,
//      EmitInlineObjCMsgSend emits the cache lookup in x86 and FastDispatches to the IMP.
//      No CallSVC, no HostCall spill. X86SIM_A64_INLINE_OBJC=0 disables.
//   2. Legacy svc stub (X86SIM_A64_NATIVE_OBJC=1): patch entry to svc; host C++ probe;
//      SetPC(IMP). Kept for comparison; slower than guest A64 (~1.8×) because of the boundary.
//
// Layout verified against iOS 27.0 sim cache (dyld_sim_shared_cache_arm64):
//   isa mask 0x7ffffffffffff8; cache at class+0x10; HIGH_16_BIG_ADDRS (mask<<48 | buckets);
//   bucket = {imp^class, sel}; scan decrements; no SEL_HASH_SHIFT_XOR on this build.
#include "a64.h"
#include "macho.h"
#include <algorithm>
#include <array>
#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <sys/mman.h>
#include <sys/uio.h>
#include <unistd.h>

namespace a64 {

namespace {

constexpr u64 kIsaMask = 0x7ffffffffffff8ull;
constexpr u64 kBucketsMask = 0xffffffffffffull;
constexpr u64 kCacheOffset = 0x10;  // offsetof(objc_class, cache)
constexpr u64 kDefaultMsgSend = 0x1c0093800ull;
constexpr u64 kDefaultUncached = 0x1c0093ae0ull;
constexpr u64 kTaggedGetClass = 0x1c0093870ull;  // past b.eq nil inside NilOrTagged

u64 g_msgsend = kDefaultMsgSend;
u64 g_msgsend_super2 = 0;
u64 g_uncached = kDefaultUncached;
u64 g_tagged = kTaggedGetClass;
u64 g_msg_forward_impcache = 0;
bool g_inline = false;
bool g_svc_native = false;
bool g_inline_arc = false;
std::array<u64, 29> g_arc_retain_x{};
std::array<u64, 29> g_arc_release_x{};
u64 g_arc_retain = 0;
u64 g_arc_release = 0;
u64 g_arc_autorelease_rv = 0;
u64 g_arc_claim_rv = 0;
u64 g_arc_retain_autorelease_rv = 0;
u64 g_tlv_get_addr = 0;
u32 g_tlv_w0 = 0;
u64 g_dispatch_once = 0;
u32 g_dispatch_once_w0 = 0;
u64 g_dispatch_once_f = 0;
u32 g_dispatch_once_f_w0 = 0;
u64 g_objc_exc_throw = 0;
u32 g_objc_exc_w0 = 0;
u64 g_objc_exc_rethrow = 0;
u32 g_objc_exc_rethrow_w0 = 0;
u64 g_cxa_throw = 0;
u32 g_cxa_throw_w0 = 0;

static bool exc_w0_supported(u32 w0) {
    return w0 == 0xd503237fu || w0 == 0xd503245fu ||          // pacibsp / bti c
           (w0 & 0xff8003ffu) == 0xd10003ffu ||               // sub sp, sp, #imm{, lsl #12}
           (w0 & 0xffc003e0u) == 0xa98003e0u ||               // stp Xt, Xt2, [sp, #simm7]!
           (w0 & 0xffc003e0u) == 0xa90003e0u ||               // stp Xt, Xt2, [sp, #simm7]
           (w0 & 0xffe00fe0u) == 0xf8000fe0u ||               // str Xt, [sp, #simm9]!
           (w0 & 0xffc003e0u) == 0x6d8003e0u ||               // stp Dt, Dt2, [sp, #simm7]!
           (w0 & 0xffe0ffe0u) == 0xaa0003e0u ||               // mov Xd, Xm
           (w0 & 0x9f000000u) == 0x90000000u ||               // adrp Xd, #imm
           (w0 & 0xfc000000u) == 0x14000000u;                 // b #rel
}
int g_arc_armed_retain = 0, g_arc_armed_release = 0, g_arc_armed_rv = 0;
int g_arc_armed_autorelease = 0, g_arc_armed_opt = 0;
int g_arc_armed_tlv = 0, g_arc_armed_once = 0, g_arc_armed_super2 = 0;
int g_arc_armed_tier_a = 0;

static bool generic_objc_w0_supported(u32 w0) {
    return w0 == 0xd503237fu || w0 == 0xd503245fu ||          // pacibsp / bti c
           (w0 & 0xffc003ffu) == 0xd10003ffu ||               // sub sp, sp, #imm12 (sh=0)
           (w0 & 0xffc003e0u) == 0xa98003e0u ||               // stp Xt, Xt2, [sp, #simm7]!
           (w0 & 0xffc003e0u) == 0xa90003e0u ||               // stp Xt, Xt2, [sp, #simm7]
           (w0 & 0xffe0ffe0u) == 0xaa0003e0u ||               // mov Xd, Xm
           (w0 & 0xffc00000u) == 0xf9400000u ||               // ldr Xt, [Xn, #uimm12*8]
           (w0 & 0xfe000000u) == 0xb4000000u;                 // cbz / cbnz Xt, #simm19
}

static bool tlv_w0_supported(u32 w0) {
    return w0 == 0xd503237fu || w0 == 0xd503245fu ||
           (w0 & 0xffffffe0u) == 0xd53bd060u ||
           (w0 & 0xffffffe0u) == 0xb9400800u ||
           (w0 & 0xffffffe0u) == 0xf9400400u ||
           (w0 & 0xffff83e0u) == 0xa9408000u;
}

static bool dispatch_once_w0_supported(u32 w0) {
    return w0 == 0xd503237fu || w0 == 0xd503245fu ||
           w0 == 0xf9400822u ||
           (w0 & 0xffffffe0u) == 0xc8dffc00u ||
           (w0 & 0xffffffe0u) == 0xf9400000u ||
           (w0 & 0xffc003ffu) == 0xd10003ffu ||
           (w0 & 0xffc003e0u) == 0xa98003e0u ||
           (w0 & 0xffe0ffe0u) == 0xaa0003e0u;
}

std::atomic<u64> g_hits{0}, g_misses{0}, g_nils{0}, g_taggeds{0};
// Plain u64 for lock-inc from emitted x86 (inline path).

static bool is_tagged(u64 obj) {
    return (int64_t)obj < 0;
}

static u64 cache_lookup(u64 cls, u64 sel) {
    u64 mask_and_buckets = GuestThread::rd<u64>(cls + kCacheOffset);
    u64 buckets = mask_and_buckets & kBucketsMask;
    u32 mask = (u32)(mask_and_buckets >> 48);
    if (!buckets) return 0;

    u32 idx = (u32)sel & mask;
    u64 cur = buckets + ((u64)idx << 4);
    u64 first = cur;

    for (;;) {
        u64 stored_imp = GuestThread::rd<u64>(cur);
        u64 bsel = GuestThread::rd<u64>(cur + 8);
        cur -= 16;
        if (bsel == sel) return stored_imp ^ cls;
        if (bsel == 0) return 0;
        if (cur >= buckets) continue;
        break;
    }
    cur = buckets + ((u64)mask << 4);
    for (;;) {
        u64 stored_imp = GuestThread::rd<u64>(cur);
        u64 bsel = GuestThread::rd<u64>(cur + 8);
        cur -= 16;
        if (bsel == sel) return stored_imp ^ cls;
        if (bsel == 0) return 0;
        if (cur > first) continue;
        return 0;
    }
}

void h_objc_msgSend(GuestThread &t, u32) {
    u64 obj = t.x(0);
    u64 sel = t.x(1);

    if (obj == 0) {
        g_nils.fetch_add(1, std::memory_order_relaxed);
        t.set_x(0, 0);
        t.set_x(1, 0);
        t.set_d(0, 0);
        t.set_d(1, 0);
        t.set_d(2, 0);
        t.set_d(3, 0);
        return;
    }

    if (is_tagged(obj)) {
        g_taggeds.fetch_add(1, std::memory_order_relaxed);
        t.jit->SetPC(g_tagged);
        return;
    }

    u64 raw_isa = GuestThread::rd<u64>(obj);
    u64 cls = raw_isa & kIsaMask;
    u64 imp = cache_lookup(cls, sel);
    if (imp) {
        g_hits.fetch_add(1, std::memory_order_relaxed);
        t.jit->SetPC(imp);
        return;
    }

    g_misses.fetch_add(1, std::memory_order_relaxed);
    t.set_x(15, cls);
    t.set_x(16, cls);
    t.jit->SetPC(g_uncached);
}

}  // namespace

static u64 g_bks_text, g_bks_hi;  // BackBoardServices' __TEXT in this runtime's cache (sim_service_patches)
static u64 g_rb_text, g_rb_hi;    // RenderBox's __TEXT in this runtime's cache (sim_service_patches)
static u64 g_objc_text_lo, g_objc_text_hi;  // libobjc's __TEXT (objc_cache_gc_guard)
static u64 g_dyld_text_lo, g_dyld_text_hi;  // libdyld's __TEXT (for _tlv_get_addr probe dump)
static std::vector<std::pair<std::string, u64>> g_arc_dump_syms;

static bool parse_arc_reg_suffix(const std::string &name, const char *prefix, int &reg_out) {
    const size_t plen = strlen(prefix);
    if (name.size() <= plen || name.compare(0, plen, prefix) != 0) return false;
    int r = 0;
    for (size_t i = plen; i < name.size(); i++) {
        if (name[i] < '0' || name[i] > '9') return false;
        r = r * 10 + (name[i] - '0');
    }
    if (r < 0 || r >= 29) return false;
    reg_out = r;
    return true;
}

void native_objc_prepare(const std::string &cache_path) {
    cache_exports(cache_path, "/System/Library/PrivateFrameworks/BackBoardServices.framework/BackBoardServices", nullptr,
                  &g_bks_text, &g_bks_hi);
    // optional: a runtime whose cache has no RenderBox (tvOS, visionOS) runs unpatched, not killed
    cache_exports(cache_path, "/System/Library/PrivateFrameworks/RenderBox.framework/RenderBox", nullptr,
                  &g_rb_text, &g_rb_hi, /*optional=*/true);
    std::vector<u64> objc_addrs;
    auto objc_names = cache_exports(cache_path, "/usr/lib/libobjc.A.dylib", &objc_addrs, &g_objc_text_lo, &g_objc_text_hi);
    std::vector<u64> dyld_addrs;
    auto dyld_names = cache_exports(cache_path, "/usr/lib/system/libdyld.dylib", &dyld_addrs, &g_dyld_text_lo, &g_dyld_text_hi);
    std::vector<u64> disp_addrs;
    auto disp_names = cache_exports(cache_path, "/usr/lib/system/libdispatch.dylib", &disp_addrs);
    const bool dump_arc = getenv("X86SIM_A64_DUMP_ARC_PROLOGUE") && atoi(getenv("X86SIM_A64_DUMP_ARC_PROLOGUE")) == 1;
    if (dump_arc) {
        static const char *const kWantObjc[] = {
            "_objc_autoreleaseReturnValue", "_objc_claimAutoreleasedReturnValue",
            "_objc_retainAutoreleaseReturnValue", "_objc_retain_x0", "_objc_release_x0",
            "_objc_retain", "_objc_release", "_objc_opt_class", "_objc_opt_isKindOfClass",
            "_objc_autorelease", "_objc_opt_self", "_objc_opt_new", "_objc_alloc",
            "_objc_alloc_init", "_objc_allocWithZone", "_objc_rootAllocWithZone",
            "_objc_autoreleasePoolPush", "_objc_autoreleasePoolPop", "_objc_rootAutorelease",
            "_object_remove_associations", "_objc_getAssociatedObject",
            "_objc_loadWeakRetained", "_objc_storeWeak",
        };
        for (size_t i = 0; i < objc_names.size(); i++) {
            if (objc_addrs[i] == ~0ull) continue;
            for (const char *w : kWantObjc)
                if (objc_names[i] == w) g_arc_dump_syms.push_back({w, objc_addrs[i]});
        }
    }
    // PR #77 / Inv 149 / Inv 151 (#60): hook _objc_exception_{throw,rethrow} and ___cxa_throw via MemoryReadCode SVC.
    const char *exc_env = getenv("X86SIM_A64_EXC_DIAG");
    if (!exc_env || *exc_env != '0') {
        auto arm_exc_from = [&](const std::vector<std::string> &names, const std::vector<u64> &addrs,
                                const char *sym, u64 &dst_addr, u32 &dst_w0) {
            u64 addr = 0;
            for (size_t i = 0; i < names.size(); i++) {
                if (addrs[i] != ~0ull && names[i] == sym) {
                    addr = addrs[i];
                    break;
                }
            }
            if (!addr) return;
            std::vector<u32> ew;
            std::vector<uint8_t> eok;
            cache_read_words(cache_path, {addr}, 1, ew, eok);
            const u32 w0 = !eok.empty() && eok[0] ? ew[0] : 0;
            if (exc_w0_supported(w0)) {
                dst_addr = addr;
                dst_w0 = w0;
            } else {
                logf("objc_exc: skip %s at %#lx (unsupported w0=%#010x)", sym, (unsigned long)addr, w0);
            }
        };
        arm_exc_from(objc_names, objc_addrs, "_objc_exception_throw", g_objc_exc_throw, g_objc_exc_w0);
        arm_exc_from(objc_names, objc_addrs, "_objc_exception_rethrow", g_objc_exc_rethrow, g_objc_exc_rethrow_w0);
        // Inv 163: caught C++ exceptions (ICU/Swift/CoreText) are frequent; trapping every ___cxa_throw into
        // CallSVC + 6x process_vm_readv burns ~79 ms/min and pollutes last_objc_exception. Only arm when requested.
        if (getenv("X86SIM_A64_LOG_EXCEPTIONS") && atoi(getenv("X86SIM_A64_LOG_EXCEPTIONS")) == 1) {
            std::vector<u64> cxxabi_addrs;
            auto cxxabi_names = cache_exports(cache_path, "/usr/lib/libc++abi.dylib", &cxxabi_addrs);
            arm_exc_from(cxxabi_names, cxxabi_addrs, "___cxa_throw", g_cxa_throw, g_cxa_throw_w0);
        }
    }
    if (dump_arc) {
        for (size_t i = 0; i < dyld_names.size(); i++)
            if (dyld_addrs[i] != ~0ull && dyld_names[i] == "__tlv_get_addr")
                g_arc_dump_syms.push_back({"__tlv_get_addr", dyld_addrs[i]});
        for (size_t i = 0; i < disp_names.size(); i++)
            if (disp_addrs[i] != ~0ull && (disp_names[i] == "_dispatch_once" || disp_names[i] == "_dispatch_once_f"))
                g_arc_dump_syms.push_back({disp_names[i], disp_addrs[i]});
    }
    // X86SIM_A64_GUEST_OBJC=1: leave guest A64 msgSend/ARC alone (baseline).
    const char *guest = getenv("X86SIM_A64_GUEST_OBJC");
    if (guest && *guest == '1') return;

    // PR #73: resolve and prologue-verify iOS 27.2 libobjc.A.dylib inline x86-64 ARC entry blocks.
    const char *arc_env = getenv("X86SIM_A64_INLINE_ARC");
    if (!arc_env || *arc_env != '0') {
        struct Cand {
            enum Kind {
                RetainX, ReleaseX, Retain0, Release0,
                AutoRV, ClaimRV, RetAutoRV,
                Autorelease, OptClass, OptIsKindOfClass, OptSelf,
                LoadWeakRetained, GetAssociatedObject
            } kind;
            int reg;
            u64 addr;
            const char *name;
        };
        std::vector<Cand> cands;
        for (size_t i = 0; i < objc_names.size(); i++) {
            u64 a = objc_addrs[i];
            if (!a || a == ~0ull) continue;
            int r = 0;
            if (parse_arc_reg_suffix(objc_names[i], "_objc_retain_x", r)) {
                cands.push_back({Cand::RetainX, r, a, objc_names[i].c_str()});
            } else if (parse_arc_reg_suffix(objc_names[i], "_objc_release_x", r)) {
                cands.push_back({Cand::ReleaseX, r, a, objc_names[i].c_str()});
            } else if (objc_names[i] == "_objc_retain") {
                cands.push_back({Cand::Retain0, 0, a, "_objc_retain"});
            } else if (objc_names[i] == "_objc_release") {
                cands.push_back({Cand::Release0, 0, a, "_objc_release"});
            } else if (objc_names[i] == "_objc_autoreleaseReturnValue") {
                cands.push_back({Cand::AutoRV, 0, a, "_objc_autoreleaseReturnValue"});
            } else if (objc_names[i] == "_objc_claimAutoreleasedReturnValue") {
                cands.push_back({Cand::ClaimRV, 0, a, "_objc_claimAutoreleasedReturnValue"});
            } else if (objc_names[i] == "_objc_retainAutoreleaseReturnValue") {
                cands.push_back({Cand::RetAutoRV, 0, a, "_objc_retainAutoreleaseReturnValue"});
            } else if (objc_names[i] == "_objc_autorelease") {
                cands.push_back({Cand::Autorelease, 0, a, "_objc_autorelease"});
            } else if (objc_names[i] == "_objc_opt_class") {
                cands.push_back({Cand::OptClass, 0, a, "_objc_opt_class"});
            } else if (objc_names[i] == "_objc_opt_isKindOfClass") {
                cands.push_back({Cand::OptIsKindOfClass, 0, a, "_objc_opt_isKindOfClass"});
            } else if (objc_names[i] == "_objc_opt_self") {
                cands.push_back({Cand::OptSelf, 0, a, "_objc_opt_self"});
            } else if (objc_names[i] == "_objc_loadWeakRetained") {
                cands.push_back({Cand::LoadWeakRetained, 0, a, "_objc_loadWeakRetained"});
            } else if (objc_names[i] == "_objc_getAssociatedObject") {
                cands.push_back({Cand::GetAssociatedObject, 0, a, "_objc_getAssociatedObject"});
            }
        }
        std::vector<u64> req;
        req.reserve(cands.size());
        for (const auto &c : cands) req.push_back(c.addr);
        constexpr size_t kArcVerifyWords = 52;
        std::vector<u32> words;
        std::vector<uint8_t> ok;
        cache_read_words(cache_path, req, kArcVerifyWords, words, ok);
        for (size_t i = 0; i < cands.size(); i++) {
            if (!ok[i]) continue;
            const u32 *w = &words[i * kArcVerifyWords];
            const auto &c = cands[i];
            const u32 want_ands = 0xea000000u | ((u32)c.reg << 16) | ((u32)c.reg << 5);
            const bool is_ble = (w[1] & 0xff00001fu) == 0x5400000du;
            if (c.kind == Cand::RetainX || c.kind == Cand::Retain0) {
                if (w[0] == want_ands && is_ble && w[9] == 0xd2e02011u) {
                    if (c.kind == Cand::RetainX) g_arc_retain_x[c.reg] = c.addr;
                    else g_arc_retain = c.addr;
                    g_arc_armed_retain++;
                }
            } else if (c.kind == Cand::ReleaseX || c.kind == Cand::Release0) {
                if (w[0] == want_ands && is_ble && w[11] == 0xd2e02011u) {
                    if (c.kind == Cand::ReleaseX) g_arc_release_x[c.reg] = c.addr;
                    else g_arc_release = c.addr;
                    g_arc_armed_release++;
                }
            } else if (c.kind == Cand::AutoRV || c.kind == Cand::ClaimRV || c.kind == Cand::RetAutoRV) {
                const bool rv_base = w[0] == 0xa9bd57f6u && w[6] == 0x52800580u && w[9] == 0x528005a0u;
                const bool auto_marker_ok =
                    c.kind != Cand::AutoRV ||
                    (w[32] == 0xf9401008u && w[33] == 0x371000c8u && w[34] == 0xb9400288u &&
                     w[35] == 0x52807fa9u && w[36] == 0x72b543a9u);
                if (rv_base && auto_marker_ok) {
                    if (c.kind == Cand::AutoRV) g_arc_autorelease_rv = c.addr;
                    else if (c.kind == Cand::ClaimRV) g_arc_claim_rv = c.addr;
                    else g_arc_retain_autorelease_rv = c.addr;
                    g_arc_armed_rv++;
                }
            } else if (c.kind == Cand::Autorelease) {
                const bool ar_ok =
                    w[0] == 0xa9bd57f6u &&
                    w[5] == 0xf100041fu &&
                    w[10] == 0x361006aau &&
                    w[12] == 0x370000e8u &&
                    w[19] == 0xd377fd08u &&
                    w[21] == 0x52800580u &&
                    w[24] == 0x528005a0u &&
                    w[45] == 0xb2400661u &&
                    w[46] == 0x52800580u &&
                    ((w[48] == 0x528005a0u && w[49] == 0xaa1403e1u) ||
                     (w[48] == 0xaa1403e1u && w[49] == 0x528005a0u)) &&
                    ((w[50] & 0xfc000000u) == 0x94000000u || (w[50] & 0xfc000000u) == 0x14000000u);
                if (ar_ok) {
                    inline_hook_register(c.addr, c.addr + 4, Dynarmic::A64::UserConfig::InlineHookKind::ObjcAutorelease);
                    g_arc_armed_autorelease++;
                }
            } else if (c.kind == Cand::OptClass) {
                const bool opt_cls_ok =
                    w[0] == 0xb4000120u && w[1] == 0xb7f80120u && w[2] == 0xf9400008u &&
                    w[3] == 0x927dcd08u && w[4] == 0x79c03d09u && w[5] == 0x36f80249u &&
                    w[6] == 0x12003d29u && w[7] == 0x721e013fu && w[8] == 0x9a800100u &&
                    w[9] == 0xd65f03c0u;
                if (opt_cls_ok) {
                    inline_hook_register(c.addr, c.addr + 4, Dynarmic::A64::UserConfig::InlineHookKind::ObjcOptClass);
                    g_arc_armed_opt++;
                }
            } else if (c.kind == Cand::OptIsKindOfClass) {
                const bool opt_ikoc_ok =
                    w[0] == 0xb40001e0u && w[1] == 0xaa0103e2u && w[2] == 0xb7f80200u &&
                    w[3] == 0xf9400008u && w[4] == 0x927dcd08u && w[5] == 0x79c03d09u &&
                    w[6] == 0x36f80329u && w[7] == 0xeb02011fu && w[8] == 0x54000100u &&
                    w[9] == 0xf9400508u && w[10] == 0xf100011fu && w[11] == 0xfa421104u &&
                    w[12] == 0x54ffffa1u && w[13] == 0xf100011fu && w[14] == 0x1a9f07e0u &&
                    w[15] == 0xd65f03c0u;
                if (opt_ikoc_ok) {
                    inline_hook_register(c.addr, c.addr + 4, Dynarmic::A64::UserConfig::InlineHookKind::ObjcOptIsKindOfClass);
                    g_arc_armed_opt++;
                }
            } else if (c.kind == Cand::OptSelf) {
                const bool opt_self_ok =
                    w[0] == 0xf100041fu && w[1] == 0x540000abu && w[2] == 0xf9400008u &&
                    w[3] == 0x927dcd08u && w[4] == 0x79c03d08u && w[5] == 0x36f80048u &&
                    w[6] == 0xd65f03c0u;
                if (opt_self_ok) {
                    inline_hook_register(c.addr, c.addr + 28, Dynarmic::A64::UserConfig::InlineHookKind::ObjcOptSelf);
                    g_arc_armed_opt++;
                }
            } else if (c.kind == Cand::LoadWeakRetained) {
                // Inv 167: iOS 27.2 _objc_loadWeakRetained prologue:
                // w[0]=sub sp,sp,#0x60; w[7]=ldr x19,[x0]; w[8]=cmp x19,#1; w[9]=b.lt return_obj
                const bool load_weak_ok =
                    w[0] == 0xd10183ffu && w[7] == 0xf9400013u && w[8] == 0xf100067fu &&
                    (w[9] & 0xff00001fu) == 0x5400000bu;
                if (load_weak_ok) {
                    inline_hook_register(c.addr, c.addr + 4, Dynarmic::A64::UserConfig::InlineHookKind::ObjcLoadWeakRetained);
                    g_arc_armed_opt++;
                }
            } else if (c.kind == Cand::GetAssociatedObject) {
                // Inv 167: iOS 27.2 _objc_getAssociatedObject nil-receiver fast path (fail-closed:
                // never reads isa.has_assoc lock-free). w[0]=sub sp,sp,#0x30; w[4]=mov x19,x1; w[5]=mov x20,x0
                const bool get_assoc_ok =
                    w[0] == 0xd100c3ffu && w[4] == 0xaa0103f3u && w[5] == 0xaa0003f4u;
                if (get_assoc_ok) {
                    inline_hook_register(c.addr, c.addr + 4, Dynarmic::A64::UserConfig::InlineHookKind::ObjcGetAssociatedObject);
                    g_arc_armed_opt++;
                }
            }
        }
        // PR #76: locate private _tlv_get_addr in libdyld.dylib __TEXT via mrs xR, tpidrro_el0 + [x0, #8] + TSD[key].
        const char *tlv_env = getenv("X86SIM_A64_INLINE_TLV");
        if ((!tlv_env || *tlv_env != '0') && g_dyld_text_hi > g_dyld_text_lo + 64) {
            const size_t nwords = std::min<size_t>((g_dyld_text_hi - g_dyld_text_lo) / 4, 256 * 1024);
            std::vector<u32> dw;
            std::vector<uint8_t> dok;
            cache_read_words(cache_path, {g_dyld_text_lo}, nwords, dw, dok);
            if (!dok.empty() && dok[0]) {
                u64 hit_addr = 0;
                u32 hit_w0 = 0;
                int hits = 0;
                for (size_t i = 0; i < nwords; i++) {
                    if ((dw[i] & 0xffffffe0u) != 0xd53bd060u) continue;
                    const u32 reg_tsd = dw[i] & 31u;
                    const size_t lo = i > 4 ? i - 4 : 0;
                    const size_t hi = std::min(nwords, i + 9);
                    size_t ldr_idx = nwords;
                    u32 reg_key = 32;
                    bool is_compact32 = false;
                    for (size_t j = lo; j < hi; j++) {
                        if ((dw[j] & 0xffffffe0u) == 0xb9400800u) {
                            ldr_idx = j;
                            reg_key = dw[j] & 31u;
                            is_compact32 = true;
                            break;
                        }
                        if ((dw[j] & 0xffffffe0u) == 0xf9400400u || (dw[j] & 0xffff83e0u) == 0xa9408000u) {
                            ldr_idx = j;
                            reg_key = dw[j] & 31u;
                            break;
                        }
                    }
                    if (ldr_idx == nwords) continue;
                    bool has_tsd_load = false;
                    bool has_offset32 = !is_compact32;
                    const size_t hi2 = std::min(nwords, i + 10);
                    for (size_t k = lo; k < hi2; k++) {
                        const u32 wk = dw[k];
                        const bool is_ldr_tsd = (wk & 0xffe0fc00u) == 0xf8607800u &&
                                                ((wk >> 5) & 31u) == reg_tsd && ((wk >> 16) & 31u) == reg_key;
                        const bool is_add_tsd = (wk & 0xffe0fc00u) == 0x8b000c00u &&
                                                ((wk >> 5) & 31u) == reg_tsd && ((wk >> 16) & 31u) == reg_key;
                        if (is_ldr_tsd || is_add_tsd) has_tsd_load = true;
                        if (is_compact32 && (wk & 0xffffffe0u) == 0xb9400c00u) has_offset32 = true;
                    }
                    if (!has_tsd_load || !has_offset32) continue;
                    size_t start = std::min(i, ldr_idx);
                    for (int back = 0; back < 2 && start > 0; back++) {
                        if (dw[start - 1] == 0xd503237fu || dw[start - 1] == 0xd503245fu) start--;
                        else break;
                    }
                    hit_addr = g_dyld_text_lo + (u64)start * 4;
                    hit_w0 = dw[start];
                    hits++;
                }
                if (hits == 1 && tlv_w0_supported(hit_w0)) {
                    g_tlv_get_addr = hit_addr;
                    g_tlv_w0 = hit_w0;
                    g_arc_armed_tlv = 1;
                }
            }
        }
        // PR #76: resolve and w[0]-verify _dispatch_once / _dispatch_once_f in libdispatch.dylib.
        u64 once_addr = 0, once_f_addr = 0;
        for (size_t i = 0; i < disp_names.size(); i++) {
            if (disp_addrs[i] == ~0ull || !disp_addrs[i]) continue;
            if (disp_names[i] == "_dispatch_once") once_addr = disp_addrs[i];
            else if (disp_names[i] == "_dispatch_once_f") once_f_addr = disp_addrs[i];
        }
        if (once_addr || once_f_addr) {
            std::vector<u64> dreq;
            if (once_addr) dreq.push_back(once_addr);
            if (once_f_addr) dreq.push_back(once_f_addr);
            std::vector<u32> dw;
            std::vector<uint8_t> dok;
            cache_read_words(cache_path, dreq, 4, dw, dok);
            size_t idx = 0;
            if (once_addr) {
                if (dok[idx] && dispatch_once_w0_supported(dw[idx * 4])) {
                    g_dispatch_once = once_addr;
                    g_dispatch_once_w0 = dw[idx * 4];
                    g_arc_armed_once++;
                }
                idx++;
            }
            if (once_f_addr) {
                if (dok[idx] && dispatch_once_w0_supported(dw[idx * 4])) {
                    g_dispatch_once_f = once_f_addr;
                    g_dispatch_once_f_w0 = dw[idx * 4];
                    g_arc_armed_once++;
                }
            }
        }
        g_inline_arc = (g_arc_armed_retain + g_arc_armed_release + g_arc_armed_rv +
                        g_arc_armed_autorelease + g_arc_armed_opt + g_arc_armed_tlv + g_arc_armed_once) > 0;
    }

    u64 text_lo = 0, text_hi = 0;
    std::vector<u64> addrs;
    auto names = cache_exports(cache_path, "/usr/lib/objc/libobjcMsgSend.dylib", &addrs, &text_lo, &text_hi);
    // Platforms 1: __objc_msgSend_uncached is not exported (27.x), so it was always the iOS 27 constant: on tvOS
    // (_objc_msgSend at 0x18009b800) every cache miss jumped into FindMyCrypto and libSystem's initializer crashed.
    // It is _objc_msgSend's own cache-miss target (the "b" at +0x68: +0x2e0), the same code on iOS, tvOS and watchOS.
    g_uncached = 0;
    u64 super2_cand = 0;
    u64 cache_get_imp_cand = 0;
    for (size_t i = 0; i < names.size(); i++) {
        if (addrs[i] == ~0ull) continue;
        if (names[i] == "_objc_msgSend") g_msgsend = addrs[i];
        else if (names[i] == "__objc_msgSend_uncached") g_uncached = addrs[i];
        else if (names[i] == "__objc_msgForward_impcache") g_msg_forward_impcache = addrs[i];
        else if (names[i] == "_cache_getImp") cache_get_imp_cand = addrs[i];
        else if (names[i] == "_objc_msgSendSuper2") {
            super2_cand = addrs[i];
            if (dump_arc) g_arc_dump_syms.push_back({"_objc_msgSendSuper2", addrs[i]});
        }
    }
    if (!arc_env || *arc_env != '0') {
        // Inv 173 (H3-1 Tier A): resolve _objc_storeStrong, __objc_rootAutorelease,
        // _objc_opt_respondsToSelector, and _cache_getImp with fail-closed w[0] verification.
        u64 store_strong_cand = 0, root_ar_cand = 0, opt_rts_cand = 0;
        for (size_t i = 0; i < objc_names.size(); i++) {
            const u64 a = objc_addrs[i];
            if (!a || a == ~0ull) continue;
            if (objc_names[i] == "_objc_storeStrong") store_strong_cand = a;
            else if (objc_names[i] == "__objc_rootAutorelease" || objc_names[i] == "_objc_rootAutorelease") root_ar_cand = a;
            else if (objc_names[i] == "_objc_opt_respondsToSelector") opt_rts_cand = a;
            else if (!cache_get_imp_cand && objc_names[i] == "_cache_getImp") cache_get_imp_cand = a;
            else if (!g_msg_forward_impcache && objc_names[i] == "__objc_msgForward_impcache") g_msg_forward_impcache = a;
        }
        auto arm_tier_a = [&](u64 addr, Dynarmic::A64::UserConfig::InlineHookKind hk) {
            if (!addr) return;
            std::vector<u32> w;
            std::vector<uint8_t> ok;
            cache_read_words(cache_path, {addr}, 1, w, ok);
            if (!ok.empty() && ok[0] && generic_objc_w0_supported(w[0])) {
                inline_hook_register(addr, addr + 4, hk, w[0]);
                g_arc_armed_tier_a++;
            }
        };
        if (g_arc_armed_retain > 0 && g_arc_armed_release > 0 && g_arc_release != 0) {
            arm_tier_a(store_strong_cand, Dynarmic::A64::UserConfig::InlineHookKind::ObjcStoreStrong);
        }
        arm_tier_a(cache_get_imp_cand, Dynarmic::A64::UserConfig::InlineHookKind::CacheGetImp);
        if (g_arc_armed_autorelease > 0) {
            arm_tier_a(root_ar_cand, Dynarmic::A64::UserConfig::InlineHookKind::ObjcRootAutorelease);
        }
        if (g_arc_armed_opt > 0 && g_msg_forward_impcache != 0) {
            arm_tier_a(opt_rts_cand, Dynarmic::A64::UserConfig::InlineHookKind::ObjcOptRespondsToSelector);
        }
        if (g_arc_armed_tier_a > 0) g_inline_arc = true;
    }
    if (super2_cand && (!arc_env || *arc_env != '0')) {
        std::vector<u32> sw;
        std::vector<uint8_t> sok;
        cache_read_words(cache_path, {super2_cand}, 4, sw, sok);
        if (!sok.empty() && sok[0] && sw[0] == 0xa9404000u && sw[1] == 0xf9400610u &&
            sw[2] == 0xaa1003efu && sw[3] == 0xf9400a0bu) {
            g_msgsend_super2 = super2_cand;
            g_arc_armed_super2 = 1;
        }
    }
    if (dump_arc || getenv("X86SIM_A64_STATS")) {
        logf("inline arc: armed retain=%d release=%d rv=%d autorelease=%d opt=%d tlv=%d(w0=%#x) once=%d super2=%d tierA=%d",
             g_arc_armed_retain, g_arc_armed_release, g_arc_armed_rv,
             g_arc_armed_autorelease, g_arc_armed_opt,
             g_arc_armed_tlv, g_tlv_w0, g_arc_armed_once, g_arc_armed_super2, g_arc_armed_tier_a);
    }
    if (!g_uncached && g_msgsend) g_uncached = g_msgsend + (kDefaultUncached - kDefaultMsgSend);
    if (!g_msgsend || !g_uncached) {
        logf("native objc: msgSend exports missing (msgsend %#lx uncached %#lx)",
             (unsigned long)g_msgsend, (unsigned long)g_uncached);
        return;
    }
    g_tagged = g_msgsend + (kTaggedGetClass - kDefaultMsgSend);

    // Default: inline x86 probe. Opt out with INLINE_OBJC=0; legacy svc with NATIVE_OBJC=1.
    const char *inline_env = getenv("X86SIM_A64_INLINE_OBJC");
    const char *native_env = getenv("X86SIM_A64_NATIVE_OBJC");
    if (native_env && *native_env == '1') {
        g_svc_native = true;
        g_inline = false;
    } else if (!inline_env || *inline_env != '0') {
        g_inline = true;
        g_svc_native = false;
    }
}

void native_objc_install(GuestThread &t) {
    // Inv 149: evict any pre-loaded AOT translations of _objc_exception_{throw,rethrow} so MemoryReadCode arms them
    // (same zero-AOT-key-break pattern as dyldapi_install).
    if (t.jit) {
        if (g_objc_exc_throw) t.jit->InvalidateCacheRange(g_objc_exc_throw, 4);
        if (g_objc_exc_rethrow) t.jit->InvalidateCacheRange(g_objc_exc_rethrow, 4);
        if (g_cxa_throw) t.jit->InvalidateCacheRange(g_cxa_throw, 4);
    }
    if (!g_arc_dump_syms.empty()) {
        static bool dumped;
        if (!dumped) {
            dumped = true;
            for (const auto &[sym, addr] : g_arc_dump_syms) {
                char buf[512];
                int n = snprintf(buf, sizeof buf, "arc_prologue %s @ %#lx:", sym.c_str(), (unsigned long)addr);
                const auto *w = (const uint32_t *)addr;
                for (int k = 0; k < 64 && n < (int)sizeof(buf) - 12; k++) {
                    n += snprintf(buf + n, sizeof(buf) - n, " %08x", w[k]);
                    if ((k & 15) == 15 && k < 63) {
                        logf("%s", buf);
                        n = snprintf(buf, sizeof buf, "arc_prologue %s+%#x:", sym.c_str(), (k + 1) * 4);
                    }
                }
                logf("%s", buf);
            }
            // Log all mrs *, tpidrro_el0 sites in libdyld.dylib __TEXT (±8 words) for exact _tlv_get_addr verification.
            if (g_dyld_text_hi > g_dyld_text_lo + 64) {
                int logged = 0;
                for (u64 a = g_dyld_text_lo; a + 4 <= g_dyld_text_hi && logged < 8; a += 4) {
                    if ((*(const uint32_t *)a & 0xffffffe0u) != 0xd53bd060u) continue;
                    const u64 s = a >= g_dyld_text_lo + 32 ? a - 32 : g_dyld_text_lo;
                    const auto *w = (const uint32_t *)s;
                    char buf[384];
                    int n = snprintf(buf, sizeof buf, "arc_prologue dyld_mrs[%d] @ %#lx (base %#lx):",
                                     logged, (unsigned long)a, (unsigned long)s);
                    for (int k = 0; k < 16 && s + (u64)(k + 1) * 4 <= g_dyld_text_hi && n < (int)sizeof(buf) - 12; k++)
                        n += snprintf(buf + n, sizeof(buf) - n, " %08x", w[k]);
                    logf("%s", buf);
                    logged++;
                }
            }
            // PR #76 -> PR #77 diagnostic: dump Darling pthread_mutex_lock/unlock code + locked/unlocked pthread_mutex_t bytes.
            auto dump_bytes = [](const char *tag, const void *ptr, size_t len) {
                if (!ptr) return;
                const auto *b = (const uint8_t *)ptr;
                char buf[384];
                int n = snprintf(buf, sizeof buf, "mutex_abi %s @ %p:", tag, ptr);
                for (size_t k = 0; k < len && n < (int)sizeof(buf) - 4; k++)
                    n += snprintf(buf + n, sizeof(buf) - n, " %02x", b[k]);
                logf("%s", buf);
            };
            auto *pm_init = (int (*)(void *, const void *))dsym("pthread_mutex_init");
            auto *pm_lock = (int (*)(void *))dsym("pthread_mutex_lock");
            auto *pm_unlock = (int (*)(void *))dsym("pthread_mutex_unlock");
            auto *pm_destroy = (int (*)(void *))dsym("pthread_mutex_destroy");
            auto *pm_self = (u64 (*)())dsym("pthread_self");
            auto *pm_mach = (u32 (*)(u64))dsym("pthread_mach_thread_np");
            dump_bytes("lock_code", (const void *)pm_lock, 64);
            dump_bytes("unlock_code", (const void *)pm_unlock, 64);
            if (pm_init && pm_lock && pm_unlock && pm_destroy) {
                alignas(16) uint8_t m[64]{};
                pm_init(m, nullptr);
                dump_bytes("after_init", m, 64);
                pm_lock(m);
                dump_bytes("after_lock", m, 64);
                pm_unlock(m);
                dump_bytes("after_unlock", m, 64);
                pm_destroy(m);
                const u64 self = pm_self ? pm_self() : 0;
                const u32 mport = (pm_mach && self) ? pm_mach(self) : 0;
                logf("mutex_abi self=%#lx mach_port=%#x", (unsigned long)self, (unsigned)mport);
            }
        }
    }
    if (g_svc_native) {
        static bool done;
        if (done) return;
        done = true;
        u64 addr = g_msgsend;
        u64 page = addr & ~0xfffull;
        u64 len = ((addr + 8 + 0xfff) & ~0xfffull) - page;
        std::lock_guard g(g_text_patch_mu);
        if (mprotect((void *)page, len, PROT_READ | PROT_WRITE | PROT_EXEC)) {
            logf("native objc: mprotect %#lx failed", (unsigned long)page);
            g_svc_native = false;
            return;
        }
        emit_stub((uint32_t *)addr, add_thunk("_objc_msgSend", h_objc_msgSend));
        mprotect((void *)page, len, PROT_READ | PROT_EXEC);
        if (getenv("X86SIM_A64_STATS"))
            logf("native objc: patched _objc_msgSend at %#lx (svc path; uncached %#lx)",
                 (unsigned long)addr, (unsigned long)g_uncached);
        return;
    }
    // Inline path: addresses are wired into each Jit's UserConfig in GuestThread().
    if (g_inline && getenv("X86SIM_A64_STATS"))
        logf("native objc: inline x86 probe at %#lx (uncached %#lx tagged %#lx)",
             (unsigned long)g_msgsend, (unsigned long)g_uncached, (unsigned long)g_tagged);
}

// Speed 5: libobjc frees a class's old method-cache buckets (cache_t::collectNolock) only when
// _collecting_in_critical() finds no thread whose PC is inside objc_msgSend / cache_getImp
// (objc_restartableRanges + thread_get_state). Under the JIT the probe runs as x86: the inline msgSend
// probe and translated blocks have no guest PC inside those ranges, so the check always passed and buckets
// were freed while another thread was still scanning them: SpringBoard SIGSEGVs in lookUpImpOrForward /
// _collecting_in_critical on garbage caches (count=1867017839, 1634885989), the "libobjc lookup crash" of
// Speed 4. Make _collecting_in_critical return true: old buckets are never freed (they stay on objc's
// garbage list; a bounded leak, at most the caches' cumulative growth). X86SIM_A64_OBJC_CACHE_GC=1 restores
// Apple's behaviour.
// Replace a shared-cache function's entry with `mov x0/w0, #ret; ret` when its first instruction matches (the
// cache text is a private mapping), and drop any translation of it (persistent cache / AOT image included).
static bool patch_return(GuestThread &t, u64 addr, uint32_t expect, uint32_t mov_ret, const char *what) {
    auto *p = (uint32_t *)addr;
    if (p[0] != expect) {
        logf("patch %s: prologue mismatch at %#lx (%#x); not patched", what, (unsigned long)addr, p[0]);
        return false;
    }
    u64 page = addr & ~0xfffull, len = ((addr + 8 + 0xfff) & ~0xfffull) - page;
    std::unique_lock g(g_text_patch_mu);
    if (mprotect((void *)page, len, PROT_READ | PROT_WRITE | PROT_EXEC)) {
        logf("patch %s: mprotect %#lx failed", what, (unsigned long)page);
        return false;
    }
    p[0] = mov_ret;
    p[1] = 0xd65f03c0u;  // ret
    mprotect((void *)page, len, PROT_READ | PROT_EXEC);
    g.unlock();
    t.jit->InvalidateCacheRange(addr, 8);
    if (getenv("X86SIM_A64_STATS")) logf("patch %s at %#lx", what, (unsigned long)addr);
    return true;
}

constexpr u64 kCollectingInCritical = 0x1c005ae50ull;  // __ZL23_collecting_in_criticalv, iOS 27.0 24A434 and 27.2
// Platforms 1: found by its first six instructions in libobjc's text (sub sp, sp, #368; stp x28, x27 / x22, x21 /
// x20, x19 / x29, x30; add x29, sp, #352): one function in iOS 27.2, tvOS 27.2 (0x180062e48) and watchOS 27.2
// (0x18006ee50). The 27.0 constant alone missed tvOS, where the cache flush then spun in thread_get_state with the
// runtime lock held: migrationpluginwrapper deadlocked, datamigrator killed it every 30 s and backboardd waited on the
// data migration for good (no home screen).
static u64 find_collecting_in_critical() {
    static const uint32_t sig[] = {0xd105c3ffu, 0xa9136ffcu, 0xa91457f6u, 0xa9154ff4u, 0xa9167bfdu, 0x910583fdu};
    u64 hit = 0;
    int n = 0;
    if (g_objc_text_lo && g_objc_text_hi > g_objc_text_lo)
        for (u64 a = g_objc_text_lo; a + sizeof sig <= g_objc_text_hi; a += 4)
            if (!memcmp((const void *)a, sig, sizeof sig)) { hit = a; n++; }
    return n == 1 ? hit : kCollectingInCritical;
}
void objc_cache_gc_guard(GuestThread &t) {
    if (const char *e = getenv("X86SIM_A64_OBJC_CACHE_GC"); e && atoi(e) == 1) return;
    // sub sp, sp, #368 -> mov w0, #1
    patch_return(t, find_collecting_in_critical(), 0xd105c3ffu, 0x52800020u, "objc _collecting_in_critical -> true");
}

// Speed 5: the simulator backboardd has no UI sensor server. BKHIDUISensorCoordinator is compiled out of the sim
// build (only the ivar's type name is left), yet backboardd's Info.plist still declares BKHIDUISensorService in the
// BKSHIDServices domain. BoardServices therefore drops it at its "automatic bootstrap deadline" (a dispatch_async to
// backboardd's main queue, queued when BSServiceManager is created: "no listener at automatic bootstrap deadline")
// and invalidates every client connection ("... because there is no listener"). SpringBoard's
// -[_BKSHIDUISensorOverseer _connectionLock_connectToRemoteServiceIfNeeded] (objc_direct, so not swizzlable)
// activates a fresh connection and aborts (brk, "we must have a remote target") if -remoteTarget is already nil. On
// a Mac the invalidation arrives after -remoteTarget returned (the same backboardd lines appear there and
// SpringBoard carries on with a dead connection, "backboardd must be exiting"). Under a cold JIT SpringBoard's
// activate -> remoteTarget window is long enough for backboardd's reply to win, so cold boots restarted
// SpringBoard 2-6 times. There is no server to reach in the simulator, so the overseer gets no remote target (what
// it ends up with on a Mac too); mode pushes and queries go to nil. X86SIM_A64_UISENSOR=1 leaves it alone.
// Speed 24: as an offset into BackBoardServices' __TEXT (0x1c8e3e22c in 27.0, 0x1c8dec22c in 27.2, 0x1c8f2622c in
// 27.1: the same code, the image moved); patch_return checks the prologue.
// Platforms 1: tvOS / watchOS 27.2 have it at +0xb0b0 (PineBoard and Carousel use the overseer too), so it is found by
// its first 9 instructions (one hit in each 27.2 runtime's BackBoardServices), else the iOS offset.
constexpr u64 kUISensorConnect = 0xb22c;  // -[_BKSHIDUISensorOverseer _connectionLock_connectToRemoteServiceIfNeeded]
// visionOS 27.2: the same function with a longer body (cbz x0 to a farther label: b4001840 at 0x1a4c5d93c), so the
// cbz's offset is not compared (mask): before, the iOS-offset fallback hit another prologue and every visionOS
// process logged "prologue mismatch ...; not patched".
static u64 find_ui_sensor_connect() {
    static const uint32_t sig[] = {0xd102c3ffu, 0xa9075ff8u, 0xa90857f6u, 0xa9094ff4u, 0xa90a7bfdu,
                                   0x910283fdu, 0xb4000000u, 0xaa0003f3u, 0x91004000u};
    static const uint32_t mask[] = {~0u, ~0u, ~0u, ~0u, ~0u, ~0u, 0xff00001fu, ~0u, ~0u};
    constexpr size_t kN = sizeof sig / sizeof sig[0];
    u64 hit = 0;
    int n = 0;
    if (g_bks_hi > g_bks_text)
        for (u64 a = g_bks_text; a + sizeof sig <= g_bks_hi; a += 4) {
            const uint32_t *w = (const uint32_t *)a;
            size_t i = 0;
            while (i < kN && (w[i] & mask[i]) == sig[i]) i++;
            if (i == kN) { hit = a; n++; }
        }
    return n == 1 ? hit : g_bks_text + kUISensorConnect;
}
// x86sim#333/#335: raise RenderBox RB::ImageProvider::wait_for_phase() GPU timeout (2000 -> 30000 ms) so cold
// Metal shader compilation doesn't make SwiftUI.ImageRenderer return blank [0,0,0,0]. X86SIM_A64_RB_TIMEOUT_MS=0 disables.
static u64 find_rb_image_provider_gpu_timeout() {
    if (!g_rb_text || g_rb_hi <= g_rb_text + 48) return 0;
    u64 hit = 0;
    int n = 0;
    for (u64 a = g_rb_text + 36; a + 12 <= g_rb_hi; a += 4) {
        const auto *w = (const uint32_t *)a;
        if (w[0] != 0x52884808u || w[1] != 0x72a001e8u || w[2] != 0x9b0802e8u) continue;
        const uint32_t adrp = w[-9], add = w[-8];
        if ((adrp & 0x9f00001fu) != 0x90000009u || (add & 0xffc003ffu) != 0x91000129u) continue;
        const int64_t imm21 = (int64_t)((((adrp >> 5) & 0x7ffffu) << 2) | ((adrp >> 29) & 3u));
        const int64_t sext = (imm21 << 43) >> 43;
        const u64 page = ((a - 36) & ~0xfffull) + ((u64)sext << 12);
        const u64 gpu_va = page + ((add >> 10) & 0xfffu);
        if ((gpu_va & 7u) != 0 || gpu_va < g_rb_text + 8 || gpu_va + 16 > g_rb_hi) continue;
        const auto *tbl = (const uint64_t *)(gpu_va - 8);
        if (tbl[0] != 250 || tbl[1] != 2000 || tbl[2] != 5000) continue;
        hit = gpu_va;
        n++;
    }
    return n == 1 ? hit : 0;
}

static void patch_rb_image_provider_timeout() {
    u64 timeout_ms = 30000;
    if (const char *e = getenv("X86SIM_A64_RB_TIMEOUT_MS")) {
        long v = atol(e);
        if (v <= 0) return;
        timeout_ms = (u64)v;
    }
    u64 gpu_va = find_rb_image_provider_gpu_timeout();
    if (!gpu_va) return;
    u64 page = gpu_va & ~0xfffull;
    u64 len = ((gpu_va + 16 + 0xfff) & ~0xfffull) - page;
    std::lock_guard g(g_text_patch_mu);
    if (mprotect((void *)page, len, PROT_READ | PROT_WRITE | PROT_EXEC)) {
        logf("patch RenderBox ImageProvider timeout: mprotect %#lx failed", (unsigned long)page);
        return;
    }
    auto *slot = (uint64_t *)gpu_va;
    slot[0] = timeout_ms;
    if (timeout_ms > slot[1]) slot[1] = timeout_ms;
    mprotect((void *)page, len, PROT_READ | PROT_EXEC);
    if (getenv("X86SIM_A64_STATS"))
        logf("patch RenderBox ImageProvider GPU timeout 2000 -> %llu ms at %#lx",
             (unsigned long long)timeout_ms, (unsigned long)gpu_va);
}

void sim_service_patches(GuestThread &t) {
    if (const char *e = getenv("X86SIM_A64_UISENSOR"); !e || atoi(e) != 1) {
        if (!g_bks_text) {
            logf("patch BKS UI sensor connect: BackBoardServices not in the cache; not patched");
        } else {
            // sub sp, sp, #0xb0 -> mov x0, #0
            patch_return(t, find_ui_sensor_connect(), 0xd102c3ffu, 0xd2800000u, "BKS UI sensor connect -> nil");
        }
    }
    patch_rb_image_provider_timeout();
}

void native_objc_configure_jit(Dynarmic::A64::UserConfig &c) {
    if (g_inline_arc) {
        c.inline_objc_retain_x = g_arc_retain_x;
        c.inline_objc_release_x = g_arc_release_x;
        c.inline_objc_retain = g_arc_retain;
        c.inline_objc_release = g_arc_release;
        c.inline_objc_autorelease_rv = g_arc_autorelease_rv;
        c.inline_objc_claim_rv = g_arc_claim_rv;
        c.inline_objc_retain_autorelease_rv = g_arc_retain_autorelease_rv;
        c.inline_tlv_get_addr = g_tlv_get_addr;
        c.inline_tlv_w0 = g_tlv_w0;
        c.inline_dispatch_once = g_dispatch_once;
        c.inline_dispatch_once_w0 = g_dispatch_once_w0;
        c.inline_dispatch_once_f = g_dispatch_once_f;
        c.inline_dispatch_once_f_w0 = g_dispatch_once_f_w0;
        c.inline_objc_msg_forward_impcache = g_msg_forward_impcache;
    }
    if (!g_inline) return;
    c.inline_objc_msgsend = g_msgsend;
    c.inline_objc_msgsend_super2 = g_msgsend_super2;
    c.inline_objc_uncached = g_uncached;
    c.inline_objc_tagged = g_tagged;
    // Perf 1f: the hit/miss counters were a `lock incq` on one shared word in every objc_msgSend, all threads (~3% of
    // a cold Settings launch on the instruction after it), for a debug line (native_objc_stats, X86SIM_A64_STATS).
    // X86SIM_A64_OBJC_COUNT=1 emits them again; the image is built without them, so only code translated live counts.
    if (getenv("X86SIM_A64_OBJC_COUNT") && atoi(getenv("X86SIM_A64_OBJC_COUNT")) == 1) {
        c.inline_objc_hit_counter = &fixed_data().objc_hits;
        c.inline_objc_miss_counter = &fixed_data().objc_misses;
    }
}

void native_objc_stats() {
    if (g_svc_native) {
        logf("native objc (svc): hits %llu misses %llu nils %llu tagged %llu",
             (unsigned long long)g_hits.load(), (unsigned long long)g_misses.load(),
             (unsigned long long)g_nils.load(), (unsigned long long)g_taggeds.load());
    } else if (g_inline) {
        logf("native objc (inline): hits %llu misses %llu msgsend %#lx",
             (unsigned long long)fixed_data().objc_hits, (unsigned long long)fixed_data().objc_misses,
             (unsigned long)g_msgsend);
    }
}

namespace {

static bool exc_safe_read(u64 addr, void *buf, size_t n) {
    addr &= GuestThread::kTbi;
    if (addr < 0x10000ull || addr >= 0x800000000000ull) return false;
    return safe_read(addr, buf, n);
}

static void exc_read_cstr(u64 addr, char *out, size_t cap) {
    out[0] = '\0';
    if (!cap) return;
    char tmp[512]{};
    const size_t n = std::min(cap - 1, sizeof(tmp) - 1);
    if (!exc_safe_read(addr, tmp, n)) {
        // Retry byte-by-byte near page boundary.
        size_t i = 0;
        for (; i < n; i++) {
            char c = 0;
            if (!exc_safe_read(addr + i, &c, 1) || !c) break;
            out[i] = (c >= 0x20 && c < 0x7f) ? c : '?';
        }
        out[i] = '\0';
        return;
    }
    size_t i = 0;
    for (; i < n && tmp[i]; i++) out[i] = (tmp[i] >= 0x20 && tmp[i] < 0x7f) ? tmp[i] : '?';
    out[i] = '\0';
}

static void exc_read_nsstring(u64 obj, char *out, size_t cap) {
    out[0] = '\0';
    if (!obj || cap < 2) return;
    // Tagged pointer string (MSB set): skip decoding obfuscated tag bits safely.
    if ((int64_t)obj < 0) {
        snprintf(out, cap, "<tagged:%#lx>", (unsigned long)obj);
        return;
    }
    uint8_t raw[256]{};
    if (!exc_safe_read(obj, raw, 64)) {
        snprintf(out, cap, "<unreadable:%#lx>", (unsigned long)obj);
        return;
    }
    // Check CFString / __NSCFConstantString layout:
    // +0x00 isa, +0x08 cfinfo (flags), +0x10 ptr (if not inline) or inline len+bytes, +0x18 len.
    u64 w1 = 0, w2 = 0, w3 = 0;
    memcpy(&w1, raw + 8, 8);
    memcpy(&w2, raw + 16, 8);
    memcpy(&w3, raw + 24, 8);
    // Out-of-line immutable/constant string: w2 looks like a user pointer and w3 is reasonable length.
    if (w2 >= 0x100000000ull && w2 < 0x800000000000ull && w3 > 0 && w3 < 4096) {
        exc_read_cstr(w2, out, cap);
        if (out[0]) return;
    }
    // Inline ASCII CFString: byte at +0x10 is length (when short) followed by ASCII bytes at +0x11.
    const uint8_t ilen = raw[16];
    if (ilen > 0 && ilen < 220 && exc_safe_read(obj, raw, std::min<size_t>(256, 17 + ilen))) {
        bool printable = true;
        for (size_t i = 0; i < ilen; i++) {
            uint8_t c = raw[17 + i];
            if (c < 0x09 || (c > 0x0d && c < 0x20) || c >= 0x7f) { printable = false; break; }
        }
        if (printable) {
            const size_t cp = std::min<size_t>(ilen, cap - 1);
            for (size_t i = 0; i < cp; i++) {
                uint8_t c = raw[17 + i];
                out[i] = (c >= 0x20 && c < 0x7f) ? (char)c : ' ';
            }
            out[cp] = '\0';
            return;
        }
    }
    snprintf(out, cap, "<NSString:%#lx>", (unsigned long)obj);
}

static void exc_read_classname(u64 obj, char *out, size_t cap) {
    out[0] = '\0';
    if (!obj || (int64_t)obj < 0) { snprintf(out, cap, "TaggedOrNil"); return; }
    u64 isa = 0;
    if (!exc_safe_read(obj, &isa, 8)) return;
    u64 cls = isa & kIsaMask;
    u64 data = 0;
    if (!exc_safe_read(cls + 0x20, &data, 8)) return;
    u64 rw = data & kIsaMask;
    u64 flags = 0;
    if (!exc_safe_read(rw, &flags, 8)) return;
    u64 ro = rw;
    if (flags & (1u << 31)) {
        // REALIZED class_rw_t: ro_or_rw_ext at +0x08
        u64 ro_or_ext = 0;
        if (!exc_safe_read(rw + 8, &ro_or_ext, 8)) return;
        if (ro_or_ext & 1) {
            if (!exc_safe_read((ro_or_ext & ~1ull), &ro, 8)) return;
        } else {
            ro = ro_or_ext;
        }
    }
    u64 name_ptr = 0;
    if (exc_safe_read(ro + 0x18, &name_ptr, 8)) exc_read_cstr(name_ptr, out, cap);
}

struct CrashReporterAnnotations {
    u64 version;           // 4 or 5 on Darwin/iOS
    u64 message;           // const char *
    u64 signature_string;  // const char *
    u64 backtrace;         // const char *
    u64 message2;          // const char *
    u64 thread;
    u64 dialog_mode;
    u64 abort_cause;
};

static void exc_read_crash_str(u64 addr, char *out, size_t cap) {
    out[0] = '\0';
    if (!addr || cap < 2) return;
    size_t pos = 0;
    while (pos + 1 < cap) {
        char chunk[64]{};
        const size_t want = std::min<size_t>(sizeof chunk, cap - 1 - pos);
        if (!exc_safe_read(addr + pos, chunk, want)) {
            for (size_t i = 0; i < want && pos + 1 < cap; i++) {
                char c = 0;
                if (!exc_safe_read(addr + pos, &c, 1) || !c) { out[pos] = '\0'; return; }
                out[pos++] = (c == '\n' || c == '\r' || c == '\t') ? ' ' : ((c >= 0x20 && c < 0x7f) ? c : '?');
            }
            break;
        }
        for (size_t i = 0; i < want; i++) {
            const char c = chunk[i];
            if (!c) { out[pos] = '\0'; return; }
            out[pos++] = (c == '\n' || c == '\r' || c == '\t') ? ' ' : ((c >= 0x20 && c < 0x7f) ? c : '?');
        }
    }
    out[pos] = '\0';
}

}  // namespace

void dump_crash_info() {
    static thread_local bool in_dump = false;
    if (in_dump) return;
    in_dump = true;

    std::vector<std::pair<u64, std::string>> imgs;
    a64_image_list(imgs);

    int emitted = 0;
    for (const auto &[mh_raw, path] : imgs) {
        const u64 mh = mh_raw & GuestThread::kTbi;
        mach_header_64 hdr{};
        if (!exc_safe_read(mh, &hdr, sizeof hdr) || hdr.magic != MH_MAGIC_64) continue;
        if (hdr.sizeofcmds == 0 || hdr.sizeofcmds > (2u << 20) || hdr.ncmds > 4096) continue;
        std::vector<uint8_t> cmds(hdr.sizeofcmds);
        if (!exc_safe_read(mh + sizeof(mach_header_64), cmds.data(), cmds.size())) continue;

        u64 text_vm = 0;
        bool have_text = false;
        size_t off = 0;
        for (u32 i = 0; i < hdr.ncmds && off + sizeof(load_command) <= cmds.size(); i++) {
            const auto *lc = (const load_command *)(cmds.data() + off);
            if (lc->cmdsize < sizeof(load_command) || off + lc->cmdsize > cmds.size()) break;
            if (lc->cmd == LC_SEGMENT_64 && lc->cmdsize >= sizeof(segment_command_64)) {
                const auto *sg = (const segment_command_64 *)lc;
                if (!strncmp(sg->segname, "__TEXT", 16)) { text_vm = sg->vmaddr; have_text = true; break; }
            }
            off += lc->cmdsize;
        }
        if (!have_text) continue;
        const u64 slide = mh - text_vm;

        off = 0;
        for (u32 i = 0; i < hdr.ncmds && off + sizeof(load_command) <= cmds.size(); i++) {
            const auto *lc = (const load_command *)(cmds.data() + off);
            if (lc->cmdsize < sizeof(load_command) || off + lc->cmdsize > cmds.size()) break;
            if (lc->cmd == LC_SEGMENT_64 && lc->cmdsize >= sizeof(segment_command_64)) {
                const auto *sg = (const segment_command_64 *)lc;
                if (!strncmp(sg->segname, "__DATA", 16) || !strncmp(sg->segname, "__DATA_DIRTY", 16)) {
                    const size_t max_s = (lc->cmdsize - sizeof(segment_command_64)) / sizeof(section_64);
                    const size_t ns = std::min<size_t>(sg->nsects, max_s);
                    const auto *sects = (const section_64 *)(sg + 1);
                    for (size_t s = 0; s < ns; s++) {
                        if (strncmp(sects[s].sectname, "__crash_info", 16) != 0) continue;
                        if (sects[s].size < 40) continue;
                        CrashReporterAnnotations ann{};
                        if (!exc_safe_read(sects[s].addr + slide, &ann, std::min<size_t>(sizeof ann, sects[s].size)))
                            continue;
                        if (ann.version < 4 || ann.version > 6) continue;
                        const char *base = strrchr(path.c_str(), '/');
                        base = base ? base + 1 : path.c_str();
                        char msg[1024]{};
                        if (ann.message) {
                            exc_read_crash_str(ann.message, msg, sizeof msg);
                            if (msg[0]) { logf("crash_info [%s]: %s", base, msg); emitted++; }
                        }
                        if (ann.message2) {
                            exc_read_crash_str(ann.message2, msg, sizeof msg);
                            if (msg[0]) { logf("crash_info2 [%s]: %s", base, msg); emitted++; }
                        }
                    }
                }
            }
            off += lc->cmdsize;
        }
    }
    if (emitted == 0) logf("crash_info: (none populated across %zu loaded images)", imgs.size());
    in_dump = false;
}

std::optional<u32> objc_exc_read_code(u64 a) {
    const u64 ca = a & GuestThread::kTbi;
    if (__builtin_expect(g_objc_exc_throw && ca == g_objc_exc_throw, 0))
        return 0xd4000001u | (kObjcExcThrowSvc << 5);
    if (__builtin_expect(g_objc_exc_rethrow && ca == g_objc_exc_rethrow, 0))
        return 0xd4000001u | (kObjcExcRethrowSvc << 5);
    if (__builtin_expect(g_cxa_throw && ca == g_cxa_throw, 0))
        return 0xd4000001u | (kCxaThrowSvc << 5);
    return std::nullopt;
}

static void exc_replay_w0(GuestThread &t, u64 entry, u32 w0) {
    if (w0 == 0xd503237fu || w0 == 0xd503245fu) {
        // pacibsp / bti c
    } else if ((w0 & 0xff8003ffu) == 0xd10003ffu) {
        u64 imm = (w0 >> 10) & 0xfffu;
        if ((w0 >> 22) & 1u) imm <<= 12;
        t.set_x(31, t.sp() - imm);
    } else if ((w0 & 0xffc003e0u) == 0xa98003e0u) {
        const int rt = (int)(w0 & 31u);
        const int rt2 = (int)((w0 >> 10) & 31u);
        const int32_t simm7 = (int32_t)((w0 >> 15) << 25) >> 25;
        const u64 sp = t.sp() + (int64_t)simm7 * 8;
        t.set_x(31, sp);
        GuestThread::wr<u64>(sp, rt == 31 ? 0 : t.x(rt));
        GuestThread::wr<u64>(sp + 8, rt2 == 31 ? 0 : t.x(rt2));
    } else if ((w0 & 0xffc003e0u) == 0xa90003e0u) {
        const int rt = (int)(w0 & 31u);
        const int rt2 = (int)((w0 >> 10) & 31u);
        const int32_t simm7 = (int32_t)((w0 >> 15) << 25) >> 25;
        const u64 sp = t.sp() + (int64_t)simm7 * 8;
        GuestThread::wr<u64>(sp, rt == 31 ? 0 : t.x(rt));
        GuestThread::wr<u64>(sp + 8, rt2 == 31 ? 0 : t.x(rt2));
    } else if ((w0 & 0xffe00fe0u) == 0xf8000fe0u) {
        const int rt = (int)(w0 & 31u);
        const int32_t simm9 = (int32_t)((w0 >> 12) << 23) >> 23;
        const u64 sp = t.sp() + (int64_t)simm9;
        t.set_x(31, sp);
        GuestThread::wr<u64>(sp, rt == 31 ? 0 : t.x(rt));
    } else if ((w0 & 0xffc003e0u) == 0x6d8003e0u) {
        const int rt = (int)(w0 & 31u);
        const int rt2 = (int)((w0 >> 10) & 31u);
        const int32_t simm7 = (int32_t)((w0 >> 15) << 25) >> 25;
        const u64 sp = t.sp() + (int64_t)simm7 * 8;
        t.set_x(31, sp);
        GuestThread::wr<u64>(sp, t.d(rt));
        GuestThread::wr<u64>(sp + 8, t.d(rt2));
    } else if ((w0 & 0xffe0ffe0u) == 0xaa0003e0u) {
        const int rd = (int)(w0 & 31u);
        const int rm = (int)((w0 >> 16) & 31u);
        if (rd != 31) t.set_x(rd, rm == 31 ? 0 : t.x(rm));
    } else if ((w0 & 0x9f000000u) == 0x90000000u) {
        const int rd = (int)(w0 & 31u);
        const int64_t imm = ((int64_t)((int32_t)((((w0 >> 5) & 0x7ffffu) << 2) | ((w0 >> 29) & 3u)) << 11) >> 11) << 12;
        if (rd != 31) t.set_x(rd, (entry & ~0xfffull) + (u64)imm);
    } else if ((w0 & 0xfc000000u) == 0x14000000u) {
        const int64_t off = (int64_t)((int32_t)((w0 & 0x3ffffffu) << 6) >> 6) * 4;
        t.jit->SetPC(entry + (u64)off);
    }
}

void objc_exc_step(GuestThread &t, bool is_rethrow) {
    if (!is_rethrow) {
        const u64 obj = t.x(0);
        char cls[64]{}, name[128]{}, reason[512]{};
        exc_read_classname(obj, cls, sizeof cls);
        u64 name_obj = 0, reason_obj = 0;
        if (obj && (int64_t)obj > 0) {
            if (exc_safe_read(obj + 0x08, &name_obj, 8)) exc_read_nsstring(name_obj, name, sizeof name);
            if (exc_safe_read(obj + 0x10, &reason_obj, 8)) exc_read_nsstring(reason_obj, reason, sizeof reason);
        }
        snprintf(t.last_objc_exception, sizeof t.last_objc_exception, "%s: name='%s' reason='%s' obj=%#lx lr=%#lx",
                 cls[0] ? cls : "?", name, reason, (unsigned long)obj, (unsigned long)t.x(30));
        if (getenv("X86SIM_A64_LOG_EXCEPTIONS") && atoi(getenv("X86SIM_A64_LOG_EXCEPTIONS")) == 1) {
            logf("objc_exception_throw: %s", t.last_objc_exception);
        }
    } else if (!t.last_objc_exception[0]) {
        const u64 obj = t.x(0);
        char cls[64]{}, name[128]{}, reason[512]{};
        exc_read_classname(obj, cls, sizeof cls);
        if (cls[0]) {
            u64 name_obj = 0, reason_obj = 0;
            if (exc_safe_read(obj + 0x08, &name_obj, 8)) exc_read_nsstring(name_obj, name, sizeof name);
            if (exc_safe_read(obj + 0x10, &reason_obj, 8)) exc_read_nsstring(reason_obj, reason, sizeof reason);
            snprintf(t.last_objc_exception, sizeof t.last_objc_exception, "<rethrow %s>: name='%s' reason='%s' obj=%#lx lr=%#lx",
                     cls, name, reason, (unsigned long)obj, (unsigned long)t.x(30));
        } else {
            snprintf(t.last_objc_exception, sizeof t.last_objc_exception, "<rethrow> lr=%#lx", (unsigned long)t.x(30));
        }
        if (getenv("X86SIM_A64_LOG_EXCEPTIONS") && atoi(getenv("X86SIM_A64_LOG_EXCEPTIONS")) == 1) {
            logf("objc_exception_rethrow: %s", t.last_objc_exception);
        }
    }
    exc_replay_w0(t, is_rethrow ? g_objc_exc_rethrow : g_objc_exc_throw, is_rethrow ? g_objc_exc_rethrow_w0 : g_objc_exc_w0);
}

void cxa_throw_step(GuestThread &t) {
    const u64 obj = t.x(0);
    const u64 tinfo = t.x(1);
    char tname[160]{};
    u64 tname_ptr = 0;
    if (tinfo && exc_safe_read(tinfo + 8, &tname_ptr, 8) && tname_ptr) {
        exc_read_crash_str(tname_ptr, tname, sizeof tname);
    }
    char cls[64]{};
    u64 inner_obj = 0;
    if (obj && exc_safe_read(obj, &inner_obj, 8) && inner_obj) {
        exc_read_classname(inner_obj, cls, sizeof cls);
    }
    if (cls[0]) {
        char name[128]{}, reason[512]{};
        u64 name_obj = 0, reason_obj = 0;
        if (exc_safe_read(inner_obj + 0x08, &name_obj, 8)) exc_read_nsstring(name_obj, name, sizeof name);
        if (exc_safe_read(inner_obj + 0x10, &reason_obj, 8)) exc_read_nsstring(reason_obj, reason, sizeof reason);
        snprintf(t.last_objc_exception, sizeof t.last_objc_exception,
                 "cxa_throw(%s -> %s): name='%s' reason='%s' obj=%#lx lr=%#lx",
                 tname[0] ? tname : "?", cls, name, reason, (unsigned long)obj, (unsigned long)t.x(30));
    } else {
        snprintf(t.last_objc_exception, sizeof t.last_objc_exception,
                 "cxa_throw(%s): obj=%#lx lr=%#lx",
                 tname[0] ? tname : "?", (unsigned long)obj, (unsigned long)t.x(30));
    }
    if (getenv("X86SIM_A64_LOG_EXCEPTIONS") && atoi(getenv("X86SIM_A64_LOG_EXCEPTIONS")) == 1) {
        logf("cxa_throw: %s", t.last_objc_exception);
    }
    exc_replay_w0(t, g_cxa_throw, g_cxa_throw_w0);
}

}  // namespace a64
