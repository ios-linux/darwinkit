// libarm64jit: native Mach-O segment, unwind-section, and section-data cache for libdyld.dylib APIs.
//
// Runtime callers (UIKit, Foundation, libobjc, libswiftCore, libunwind, Compose/Skia) repeatedly invoke
// dyld_image_header_containing_address, dyld_image_path_containing_address, _dyld_find_unwind_sections,
// getsectiondata, and getsegmentdata, which walk every Mach-O LC_SEGMENT_64 command through translated
// dyld_sim block callbacks (~309 ms self / ~2.4% main-thread CPU in 60 s interactive runs).
//
// Here the 5 libdyld.dylib exports are resolved purely by export name from the shared cache and intercepted
// via MemoryReadCode ("svc #kDyldApi*") + InvalidateCacheRange (zero AOT key break). Backed by an O(log N)
// sorted segment interval table + per-header metadata cache coherently keyed on (g_dyld_image_gen,
// infoArrayCount, infoArrayPtr). Any miss or non-standard header cleanly emulates the replaced prologue
// instruction and resumes guest libdyld.dylib.
//
// Controls:
//   X86SIM_A64_DYLD_API_NATIVE=0      disables all 5 hooks
//   X86SIM_A64_DYLD_API_NATIVE=verify compares native vs guest return values on first calls
//   X86SIM_A64_DYLD_API_STATS=1       logs per-API hit/fallback/rebuild counts at exit
#include "a64.h"
#include "macho.h"
#include <algorithm>
#include <atomic>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <mutex>
#include <shared_mutex>
#include <sys/uio.h>
#include <unistd.h>
#include <unordered_map>
#include <vector>

namespace a64 {

namespace {

enum Slot : int {
    kHdrAt = 0,
    kPathAt = 1,
    kUnwind = 2,
    kGetSect = 3,
    kGetSeg = 4,
    kProgSdkAtLeast = 5,
    kGetProgSdkVer = 6,
    kNumSlots = 7,
};
constexpr u32 kSlotSvc[kNumSlots] = {
    kDyldApiHdrAtSvc, kDyldApiPathAtSvc, kDyldApiUnwindSvc, kDyldApiGetSectSvc, kDyldApiGetSegSvc,
    kDyldApiProgSdkAtLeastSvc, kDyldApiGetProgSdkVerSvc,
};
constexpr const char *kSlotExport[kNumSlots] = {
    "_dyld_image_header_containing_address",
    "_dyld_image_path_containing_address",
    "__dyld_find_unwind_sections",
    "_getsectiondata",
    "_getsegmentdata",
    "_dyld_program_sdk_at_least",
    "_dyld_get_program_sdk_version",
};

u64 g_entry[kNumSlots] = {};
u32 g_orig[kNumSlots] = {};
std::atomic<bool> g_armed[kNumSlots] = {};
std::atomic<u64> g_hits[kNumSlots] = {};
std::atomic<u64> g_fallbacks[kNumSlots] = {};
std::atomic<u64> g_rebuilds{0};
std::atomic<u64> g_verify_checks{0}, g_verify_mismatches{0};

int mode() {  // 0 off, 1 native, 2 verify
    static const int m = [] {
        const char *e = getenv("X86SIM_A64_DYLD_API_NATIVE");
        if (!e) return 1;
        if (!strcmp(e, "verify")) return 2;
        return atoi(e) == 0 ? 0 : 1;
    }();
    return m;
}

bool stats_on() {
    static const bool on = getenv("X86SIM_A64_DYLD_API_STATS") && atoi(getenv("X86SIM_A64_DYLD_API_STATS")) != 0;
    return on;
}

bool safe_read(u64 a, void *dst, size_t n) {
    a &= GuestThread::kTbi;
    if (!a) return false;
    iovec l{dst, n}, r{(void *)a, n};
    return process_vm_readv(getpid(), &l, 1, &r, 1, 0) == (ssize_t)n;
}

bool can_emulate(u32 w) {
    if (w == 0xd503237fu) return true;                           // pacibsp
    if ((w & 0x9f000000u) == 0x90000000u) return true;           // adrp Xd, #imm
    if ((w & 0xffc003e0u) == 0xa98003e0u) return true;           // stp Xt, Xt2, [sp, #imm]!
    if ((w & 0xff8003ffu) == 0xd10003ffu) return true;           // sub sp, sp, #imm{, lsl #12}
    if ((w & 0xfc000000u) == 0x14000000u) return true;           // b #rel
    if ((w & 0xffc00000u) == 0xf9400000u) return true;           // ldr Xt, [Xn, #uimm]
    if ((w & 0xffe0ffe0u) == 0xaa0003e0u) return true;           // mov Xd, Xm (orr Xd, xzr, Xm)
    if ((w & 0xffe0ffe0u) == 0x2a0003e0u) return true;           // mov Wd, Wm (orr Wd, wzr, Wm)
    return false;
}

void fallback_exec(GuestThread &t, int slot) {
    const u64 pc = g_entry[slot];
    const u32 w = g_orig[slot];
    g_fallbacks[slot].fetch_add(1, std::memory_order_relaxed);
    if (w == 0xd503237fu) {  // pacibsp (nop without PAC)
        t.jit->SetPC(pc + 4);
        return;
    }
    if ((w & 0x9f000000u) == 0x90000000u) {  // adrp Xd, #imm
        const int rd = w & 31;
        const int64_t imm = ((int64_t)((int32_t)((((w >> 5) & 0x7ffffu) << 2) | ((w >> 29) & 3u)) << 11) >> 11) << 12;
        if (rd != 31) t.set_x(rd, (pc & ~0xfffull) + (u64)imm);
        t.jit->SetPC(pc + 4);
        return;
    }
    if ((w & 0xffc003e0u) == 0xa98003e0u) {  // stp Xt, Xt2, [sp, #imm]!
        const int rt = w & 31, rt2 = (w >> 10) & 31;
        const int64_t imm = (int64_t)((int32_t)(((w >> 15) & 0x7fu) << 25) >> 25) * 8;
        const u64 sp = t.sp() + imm;
        auto reg = [&](int r) -> u64 { return r == 31 ? 0 : t.x(r); };
        GuestThread::wr<u64>(sp, reg(rt));
        GuestThread::wr<u64>(sp + 8, reg(rt2));
        t.jit->SetSP(sp);
        t.jit->SetPC(pc + 4);
        return;
    }
    if ((w & 0xff8003ffu) == 0xd10003ffu) {  // sub sp, sp, #imm{, lsl #12}
        u64 imm = (w >> 10) & 0xfffu;
        if ((w >> 22) & 1u) imm <<= 12;
        t.jit->SetSP(t.sp() - imm);
        t.jit->SetPC(pc + 4);
        return;
    }
    if ((w & 0xfc000000u) == 0x14000000u) {  // b #rel
        const int64_t off = (int64_t)((int32_t)((w & 0x3ffffffu) << 6) >> 6) * 4;
        t.jit->SetPC(pc + (u64)off);
        return;
    }
    if ((w & 0xffc00000u) == 0xf9400000u) {  // ldr Xt, [Xn, #uimm]
        const int rt = w & 31, rn = (w >> 5) & 31;
        const u64 imm = ((u64)((w >> 10) & 0xfffu)) << 3;
        const u64 base = rn == 31 ? t.sp() : t.x(rn);
        if (rt != 31) t.set_x(rt, GuestThread::rd<u64>(base + imm));
        t.jit->SetPC(pc + 4);
        return;
    }
    if ((w & 0xffe0ffe0u) == 0xaa0003e0u) {  // mov Xd, Xm
        const int rd = w & 31, rm = (w >> 16) & 31;
        if (rd != 31) t.set_x(rd, rm == 31 ? 0 : t.x(rm));
        t.jit->SetPC(pc + 4);
        return;
    }
    if ((w & 0xffe0ffe0u) == 0x2a0003e0u) {  // mov Wd, Wm
        const int rd = w & 31, rm = (w >> 16) & 31;
        if (rd != 31) t.set_x(rd, rm == 31 ? 0 : (u32)t.x(rm));
        t.jit->SetPC(pc + 4);
        return;
    }
    die("dyldapi: unexpected unemulatable prologue %#x at %#lx", w, (unsigned long)pc);
}

struct SegEntry {
    char segname[16];
    u64 lo, hi;
};
struct SectEntry {
    char segname[16], sectname[16];
    u64 addr, size;
};
struct ImageMeta {
    u64 mh = 0;
    u32 ncmds = 0, sizeofcmds = 0;
    u64 dwarf_addr = 0, dwarf_len = 0;
    u64 unwind_addr = 0, unwind_len = 0;
    u32 build_platform = 0, build_sdk = 0, build_ver_count = 0;
    std::vector<SegEntry> segs;
    std::vector<SectEntry> sects;
};
struct SegSpan {
    u64 lo, hi;
    u64 mh;
    u64 guest_path;
    std::shared_ptr<const ImageMeta> meta;
};
struct Snapshot {
    u64 gen = 0;
    u32 info_count = 0;
    u64 info_arr = 0;
    std::vector<SegSpan> spans;  // sorted by lo
};

std::shared_mutex g_cache_mu;
std::unordered_map<u64, std::shared_ptr<const ImageMeta>> g_meta_by_mh;
std::shared_ptr<const Snapshot> g_snap;

std::shared_ptr<const ImageMeta> parse_image_meta(u64 mh) {
    mh &= GuestThread::kTbi;
    mach_header_64 hdr{};
    if (!mh || !safe_read(mh, &hdr, sizeof hdr) || hdr.magic != MH_MAGIC_64) return nullptr;
    if (hdr.sizeofcmds == 0 || hdr.sizeofcmds > (4u << 20) || hdr.ncmds > 4096) return nullptr;
    std::vector<uint8_t> buf(hdr.sizeofcmds);
    if (!safe_read(mh + sizeof(mach_header_64), buf.data(), buf.size())) return nullptr;

    // First pass: locate __TEXT vmaddr to compute slide.
    u64 text_vm = 0;
    bool have_text = false;
    size_t off = 0;
    for (u32 i = 0; i < hdr.ncmds && off + sizeof(load_command) <= buf.size(); i++) {
        const auto *lc = (const load_command *)(buf.data() + off);
        if (lc->cmdsize < sizeof(load_command) || off + lc->cmdsize > buf.size()) break;
        if (lc->cmd == LC_SEGMENT_64 && lc->cmdsize >= sizeof(segment_command_64)) {
            const auto *sg = (const segment_command_64 *)lc;
            if (!strncmp(sg->segname, "__TEXT", 16)) {
                text_vm = sg->vmaddr;
                have_text = true;
                break;
            }
        }
        off += lc->cmdsize;
    }
    if (!have_text) return nullptr;
    const u64 slide = mh - text_vm;

    auto m = std::make_shared<ImageMeta>();
    m->mh = mh;
    m->ncmds = hdr.ncmds;
    m->sizeofcmds = hdr.sizeofcmds;

    off = 0;
    for (u32 i = 0; i < hdr.ncmds && off + sizeof(load_command) <= buf.size(); i++) {
        const auto *lc = (const load_command *)(buf.data() + off);
        if (lc->cmdsize < sizeof(load_command) || off + lc->cmdsize > buf.size()) break;
        if (lc->cmd == LC_SEGMENT_64 && lc->cmdsize >= sizeof(segment_command_64)) {
            const auto *sg = (const segment_command_64 *)lc;
            const bool is_pagezero = sg->vmaddr == 0 && sg->initprot == 0 && sg->filesize == 0;
            if (!is_pagezero && sg->vmsize > 0) {
                SegEntry se{};
                memcpy(se.segname, sg->segname, 16);
                se.lo = sg->vmaddr + slide;
                se.hi = se.lo + sg->vmsize;
                m->segs.push_back(se);
            }
            const size_t max_sects = (lc->cmdsize - sizeof(segment_command_64)) / sizeof(section_64);
            const size_t nsects = std::min<size_t>(sg->nsects, max_sects);
            const auto *sects = (const section_64 *)(sg + 1);
            for (size_t s = 0; s < nsects; s++) {
                SectEntry sc{};
                memcpy(sc.segname, sects[s].segname, 16);
                memcpy(sc.sectname, sects[s].sectname, 16);
                sc.addr = sects[s].addr + slide;
                sc.size = sects[s].size;
                if (!strncmp(sc.segname, "__TEXT", 16)) {
                    if (!strncmp(sc.sectname, "__unwind_info", 16)) {
                        m->unwind_addr = sc.addr;
                        m->unwind_len = sc.size;
                    } else if (!strncmp(sc.sectname, "__eh_frame", 16)) {
                        m->dwarf_addr = sc.addr;
                        m->dwarf_len = sc.size;
                    }
                }
                m->sects.push_back(sc);
            }
        } else if (lc->cmd == LC_BUILD_VERSION && lc->cmdsize >= sizeof(build_version_command)) {
            const auto *bv = (const build_version_command *)lc;
            m->build_ver_count++;
            if (m->build_ver_count == 1) {
                m->build_platform = bv->platform;
                m->build_sdk = bv->sdk;
            }
        }
        off += lc->cmdsize;
    }
    return m;
}

// Apple dyld Platform::basePlatform() mapping for single-platform simulator binaries:
// iOSSimulator(7)->iOS(2), tvOSSimulator(8)->tvOS(3), watchOSSimulator(9)->watchOS(4),
// visionOSSimulator(12)->visionOS(11). Returns 0 for unknown/wildcard/Catalyst platforms so callers
// fall back to guest libdyld.dylib (which handles dyld_*_os_versions version sets and zippered apps).
u32 known_base_platform(u32 p) {
    switch (p) {
        case 1: return 1;            // macOS
        case 2: case 7: return 2;    // iOS / iOS Simulator
        case 3: case 8: return 3;    // tvOS / tvOS Simulator
        case 4: case 9: return 4;    // watchOS / watchOS Simulator
        case 11: case 12: return 11; // visionOS / visionOS Simulator
        default: return 0;
    }
}

struct MainSdkCache {
    u32 platform = 0;
    u32 base_platform = 0;
    u32 sdk = 0;
    bool valid = false;
};

MainSdkCache g_main_sdk{};
std::mutex g_main_sdk_mu;
std::atomic<bool> g_main_sdk_resolved{false};
u64 g_dyld_main_sdk_packed = 0;

void publish_main_sdk_packed(const MainSdkCache &sdk) {
    if (mode() == 1 && sdk.valid) {
        const u64 packed = ((u64)sdk.sdk << 32) | (u64)sdk.base_platform;
        __atomic_store_n(&g_dyld_main_sdk_packed, packed, __ATOMIC_RELEASE);
    }
}

const MainSdkCache &main_sdk_info() {
    if (!g_main_sdk_resolved.load(std::memory_order_acquire)) {
        std::lock_guard<std::mutex> l(g_main_sdk_mu);
        if (!g_main_sdk_resolved.load(std::memory_order_relaxed)) {
            u64 gen = 0, arr_ptr = 0, main_mh = 0, dyld_mh = 0;
            u32 count = 0;
            a64_raw_image_entries(gen, count, arr_ptr, main_mh, dyld_mh);
            if (!main_mh) return g_main_sdk;  // retry once dyld_sim registers main_mh
            auto meta = parse_image_meta(main_mh);
            if (meta && meta->build_ver_count == 1 && meta->build_sdk != 0) {
                // Restrict fast-path to single-platform simulator executables (7/8/9/12).
                const u32 p = meta->build_platform;
                if (p == 7 || p == 8 || p == 9 || p == 12) {
                    g_main_sdk.platform = p;
                    g_main_sdk.base_platform = known_base_platform(p);
                    g_main_sdk.sdk = meta->build_sdk;
                    g_main_sdk.valid = (g_main_sdk.base_platform != 0);
                    publish_main_sdk_packed(g_main_sdk);
                }
            }
            g_main_sdk_resolved.store(true, std::memory_order_release);
        }
    }
    return g_main_sdk;
}

std::shared_ptr<const ImageMeta> meta_for_mh(u64 mh) {
    mh &= GuestThread::kTbi;
    if (!mh) return nullptr;
    {
        std::shared_lock<std::shared_mutex> l(g_cache_mu);
        auto it = g_meta_by_mh.find(mh);
        if (it != g_meta_by_mh.end()) return it->second;
    }
    auto parsed = parse_image_meta(mh);
    if (!parsed) return nullptr;
    std::unique_lock<std::shared_mutex> l(g_cache_mu);
    auto &slot = g_meta_by_mh[mh];
    if (!slot) slot = parsed;
    return slot;
}

std::shared_ptr<const Snapshot> current_snapshot() {
    u64 gen = 0, arr = 0, main_mh = 0, dyld_mh = 0;
    u32 count = 0;
    a64_raw_image_entries(gen, count, arr, main_mh, dyld_mh);
    {
        std::shared_lock<std::shared_mutex> l(g_cache_mu);
        if (g_snap && g_snap->gen == gen && g_snap->info_count == count && g_snap->info_arr == arr) return g_snap;
    }
    // Collect (mh, guest_path) pairs outside write lock.
    std::vector<std::pair<u64, u64>> entries;
    if (arr && count > 0 && count < 65536) {
        entries.reserve(count + 2);
        for (u32 i = 0; i < count; i++) {
            u64 e[3];
            if (!safe_read(arr + 24ull * i, e, sizeof e)) break;
            if (e[0]) entries.push_back({e[0] & GuestThread::kTbi, e[1] & GuestThread::kTbi});
        }
    }
    // Inv 164: always index main_mh and dyld_mh even if omitted from dyld_all_image_infos,
    // so _dyld_find_unwind_sections / dyld_image_header_containing_address on the app binary
    // never fall back to translated dyld_sim Mach-O segment walks (~1.2% of KBD typing CPU).
    auto ensure_mh = [&](u64 m) {
        m &= GuestThread::kTbi;
        if (!m) return;
        for (const auto &p : entries) if (p.first == m) return;
        entries.push_back({m, 0});
    };
    ensure_mh(main_mh);
    ensure_mh(dyld_mh);
    auto snap = std::make_shared<Snapshot>();
    snap->gen = gen;
    snap->info_count = count;
    snap->info_arr = arr;
    snap->spans.reserve(entries.size() * 4);

    // Ensure metadata for all listed images.
    std::vector<std::pair<u64, std::shared_ptr<const ImageMeta>>> fresh;
    {
        std::shared_lock<std::shared_mutex> l(g_cache_mu);
        for (auto &[mh, gpath] : entries) {
            auto it = g_meta_by_mh.find(mh);
            std::shared_ptr<const ImageMeta> meta = (it != g_meta_by_mh.end()) ? it->second : nullptr;
            if (!meta) {
                meta = parse_image_meta(mh);
                if (meta) fresh.push_back({mh, meta});
            }
            if (!meta) continue;
            for (const auto &seg : meta->segs) {
                snap->spans.push_back(SegSpan{seg.lo, seg.hi, mh, gpath, meta});
            }
        }
    }
    std::sort(snap->spans.begin(), snap->spans.end(),
              [](const SegSpan &a, const SegSpan &b) { return a.lo < b.lo || (a.lo == b.lo && a.hi > b.hi); });
    g_rebuilds.fetch_add(1, std::memory_order_relaxed);
    std::unique_lock<std::shared_mutex> l(g_cache_mu);
    for (auto &[mh, meta] : fresh) g_meta_by_mh.try_emplace(mh, std::move(meta));
    g_snap = snap;
    return snap;
}

const SegSpan *find_span(const Snapshot &snap, u64 addr) {
    addr &= GuestThread::kTbi;
    if (!addr || snap.spans.empty()) return nullptr;
    auto it = std::upper_bound(snap.spans.begin(), snap.spans.end(), addr,
                               [](u64 a, const SegSpan &s) { return a < s.lo; });
    if (it == snap.spans.begin()) return nullptr;
    --it;
    if (addr >= it->lo && addr < it->hi) return &*it;
    // Defensive scan back a few entries in case of nested/overlapping segments.
    for (int back = 0; back < 4 && it != snap.spans.begin(); back++) {
        --it;
        if (addr >= it->lo && addr < it->hi) return &*it;
    }
    return nullptr;
}

struct DyldUnwindSections {
    u64 mh;
    u64 dwarf_section;
    u64 dwarf_section_length;
    u64 compact_unwind_section;
    u64 compact_unwind_section_length;
};

}  // namespace

const u64 *dyldapi_main_sdk_ptr() {
    return &g_dyld_main_sdk_packed;
}

void dyldapi_prepare(const std::string &cache_path) {
    if (mode() == 0) return;
    for (const char *img : {"/usr/lib/system/libdyld.dylib", "/usr/lib/system/libmacho.dylib"}) {
        std::vector<u64> addrs;
        auto names = cache_exports(cache_path, img, &addrs);
        for (size_t i = 0; i < names.size(); i++) {
            if (addrs[i] == ~0ull) continue;
            for (int k = 0; k < kNumSlots; k++) {
                if (!g_entry[k] && names[i] == kSlotExport[k]) g_entry[k] = addrs[i];
            }
        }
    }
    // Inv 165: arm zero-SVC inline x86-64 hook for _dyld_program_sdk_at_least in native mode (1),
    // verifying its entry word from the shared cache so fallback_exec is safe even before dyldapi_install.
    if (mode() == 1 && g_entry[kProgSdkAtLeast]) {
        std::vector<u32> ew;
        std::vector<uint8_t> eok;
        cache_read_words(cache_path, {g_entry[kProgSdkAtLeast]}, 1, ew, eok);
        if (!eok.empty() && eok[0] && can_emulate(ew[0])) {
            g_orig[kProgSdkAtLeast] = ew[0];
            inline_hook_register(g_entry[kProgSdkAtLeast], kDyldApiProgSdkAtLeastSvc,
                                 Dynarmic::A64::UserConfig::InlineHookKind::DyldProgSdkAtLeast);
        }
    }
}

void dyldapi_install(GuestThread &t) {
    if (mode() == 0) return;
    static std::once_flag once;
    std::call_once(once, [&] {
        (void)main_sdk_info();
        int armed = 0;
        for (int k = 0; k < kNumSlots; k++) {
            u64 a = g_entry[k];
            if (!a) {
                if (stats_on()) logf("dyldapi: missing %s", kSlotExport[k]);
                continue;
            }
            u32 w = 0;
            if (!safe_read(a, &w, 4) || !can_emulate(w)) {
                if (stats_on()) logf("dyldapi: skip %s at %#lx (word %#x)", kSlotExport[k], (unsigned long)a, w);
                continue;
            }
            g_orig[k] = w;
            g_armed[k].store(true, std::memory_order_release);
            if (t.jit) t.jit->InvalidateCacheRange(a, 4);
            armed++;
        }
        if (stats_on()) logf("dyldapi: armed %d/%d libdyld.dylib hooks", armed, kNumSlots);
    });
}

std::optional<u32> dyldapi_read_code(u64 a) {
    for (int k = 0; k < kNumSlots; k++) {
        if (g_armed[k].load(std::memory_order_relaxed) && a == g_entry[k]) {
            return 0xd4000001u | (kSlotSvc[k] << 5);
        }
    }
    return std::nullopt;
}

void dyldapi_step(GuestThread &t, u32 swi) {
    int slot = -1;
    for (int k = 0; k < kNumSlots; k++) {
        if (swi == kSlotSvc[k]) { slot = k; break; }
    }
    if (slot < 0) return;

    const bool verify = (mode() == 2) && g_verify_checks.load(std::memory_order_relaxed) < 500;
    const u64 x0 = t.x(0), x1 = t.x(1), x2 = t.x(2), x3 = t.x(3);
    u64 ret = 0;
    bool handled = false;
    DyldUnwindSections uw{};
    u64 out_size = 0;

    if (slot == kHdrAt) {
        auto snap = current_snapshot();
        if (const SegSpan *sp = find_span(*snap, x0)) {
            ret = sp->mh;
            handled = true;
        }
    } else if (slot == kPathAt) {
        auto snap = current_snapshot();
        if (const SegSpan *sp = find_span(*snap, x0); sp && sp->guest_path) {
            ret = sp->guest_path;
            handled = true;
        }
    } else if (slot == kUnwind) {
        if (x1) {
            auto snap = current_snapshot();
            if (const SegSpan *sp = find_span(*snap, x0); sp && sp->meta) {
                uw.mh = sp->mh;
                uw.dwarf_section = sp->meta->dwarf_addr;
                uw.dwarf_section_length = sp->meta->dwarf_len;
                uw.compact_unwind_section = sp->meta->unwind_addr;
                uw.compact_unwind_section_length = sp->meta->unwind_len;
                ret = 1;
                handled = true;
            }
        }
    } else if (slot == kGetSect) {
        auto meta = meta_for_mh(x0);
        if (meta && x1 && x2) {
            char seg[17] = {}, sect[17] = {};
            const char *gseg = (const char *)(x1 & GuestThread::kTbi);
            const char *gsect = (const char *)(x2 & GuestThread::kTbi);
            strncpy(seg, gseg, 16);
            strncpy(sect, gsect, 16);
            for (const auto &sc : meta->sects) {
                if (!strncmp(sc.segname, seg, 16) && !strncmp(sc.sectname, sect, 16)) {
                    ret = sc.addr;
                    out_size = sc.size;
                    break;
                }
            }
            handled = true;
        }
    } else if (slot == kGetSeg) {
        auto meta = meta_for_mh(x0);
        if (meta && x1) {
            char seg[17] = {};
            const char *gseg = (const char *)(x1 & GuestThread::kTbi);
            strncpy(seg, gseg, 16);
            for (const auto &sg : meta->segs) {
                if (!strncmp(sg.segname, seg, 16)) {
                    ret = sg.lo;
                    out_size = sg.hi - sg.lo;
                    break;
                }
            }
            handled = true;
        }
    } else if (slot == kProgSdkAtLeast) {
        const auto &sdk = main_sdk_info();
        if (sdk.valid) {
            const u32 in_platform = (u32)(x0 & 0xffffffffu);
            const u32 in_version = (u32)(x0 >> 32);
            const u32 in_base = known_base_platform(in_platform);
            if (in_base != 0) {
                ret = (in_base == sdk.base_platform && sdk.sdk >= in_version) ? 1 : 0;
                handled = true;
            }
        }
    } else if (slot == kGetProgSdkVer) {
        const auto &sdk = main_sdk_info();
        if (sdk.valid) {
            ret = sdk.sdk;
            handled = true;
        }
    }

    if (!handled) {
        if (g_orig[slot] == 0 && g_entry[slot]) {
            u32 w = 0;
            if (safe_read(g_entry[slot], &w, 4)) g_orig[slot] = w;
        }
        fallback_exec(t, slot);
        return;
    }

    if (verify) {
        // Temporarily disarm, call guest libdyld.dylib, compare results, and re-arm.
        g_verify_checks.fetch_add(1, std::memory_order_relaxed);
        u64 gsize_buf = 0;
        DyldUnwindSections guw{};
        u64 gret = 0;
        g_armed[slot].store(false, std::memory_order_release);
        if (t.jit) t.jit->InvalidateCacheRange(g_entry[slot], 4);
        if (slot == kHdrAt || slot == kPathAt || slot == kProgSdkAtLeast) gret = t.call(g_entry[slot], {x0});
        else if (slot == kGetProgSdkVer) gret = t.call(g_entry[slot], {});
        else if (slot == kUnwind) gret = t.call(g_entry[slot], {x0, (u64)&guw});
        else if (slot == kGetSect) gret = t.call(g_entry[slot], {x0, x1, x2, (u64)&gsize_buf});
        else if (slot == kGetSeg) gret = t.call(g_entry[slot], {x0, x1, (u64)&gsize_buf});
        g_armed[slot].store(true, std::memory_order_release);
        if (t.jit) t.jit->InvalidateCacheRange(g_entry[slot], 4);
        bool diff = false;
        if (slot == kUnwind) diff = ((gret & 1) != ret) || memcmp(&uw, &guw, sizeof uw) != 0;
        else if (slot == kGetSect || slot == kGetSeg) diff = (gret != ret) || (gsize_buf != out_size);
        else if (slot == kProgSdkAtLeast) diff = ((gret & 1) != ret);
        else if (slot == kGetProgSdkVer) diff = ((u32)gret != (u32)ret);
        else diff = (gret != ret);
        if (diff) {
            g_verify_mismatches.fetch_add(1, std::memory_order_relaxed);
            logf("dyldapi verify MISMATCH %s(x0=%#lx): native=%#lx(sz=%#lx) guest=%#lx(sz=%#lx)",
                 kSlotExport[slot], (unsigned long)x0, (unsigned long)ret, (unsigned long)out_size,
                 (unsigned long)gret, (unsigned long)gsize_buf);
        }
    }

    if (slot == kUnwind) {
        memcpy((void *)(x1 & GuestThread::kTbi), &uw, sizeof uw);
    } else if (slot == kGetSect && x3) {
        GuestThread::wr<u64>(x3, out_size);
    } else if (slot == kGetSeg && x2) {
        GuestThread::wr<u64>(x2, out_size);
    }
    g_hits[slot].fetch_add(1, std::memory_order_relaxed);
    t.set_x(0, ret);
    t.jit->SetPC(t.x(30));
}

void dyldapi_stats() {
    if (!stats_on() && mode() != 2) return;
    logf("dyldapi stats: hdr=%llu/%llu path=%llu/%llu unwind=%llu/%llu sect=%llu/%llu seg=%llu/%llu sdk_at_least=%llu/%llu sdk_ver=%llu/%llu rebuilds=%llu verify=%llu(bad=%llu)",
         (unsigned long long)g_hits[kHdrAt].load(), (unsigned long long)g_fallbacks[kHdrAt].load(),
         (unsigned long long)g_hits[kPathAt].load(), (unsigned long long)g_fallbacks[kPathAt].load(),
         (unsigned long long)g_hits[kUnwind].load(), (unsigned long long)g_fallbacks[kUnwind].load(),
         (unsigned long long)g_hits[kGetSect].load(), (unsigned long long)g_fallbacks[kGetSect].load(),
         (unsigned long long)g_hits[kGetSeg].load(), (unsigned long long)g_fallbacks[kGetSeg].load(),
         (unsigned long long)g_hits[kProgSdkAtLeast].load(), (unsigned long long)g_fallbacks[kProgSdkAtLeast].load(),
         (unsigned long long)g_hits[kGetProgSdkVer].load(), (unsigned long long)g_fallbacks[kGetProgSdkVer].load(),
         (unsigned long long)g_rebuilds.load(), (unsigned long long)g_verify_checks.load(),
         (unsigned long long)g_verify_mismatches.load());
}

}  // namespace a64
