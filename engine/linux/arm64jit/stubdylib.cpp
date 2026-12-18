// libarm64jit: arm64 stub dylibs for the three host libraries (libsystem_kernel/platform/pthread).
//
// The iOS 27 cache only has header-only placeholders for them; dyld_sim loads the real ones from the host's
// /usr/lib/system. We generate those at startup: an arm64 MH_DYLIB whose export trie has every name of the
// placeholder's trie (so the list is never maintained by hand). A function export is an 8-byte "svc #i; ret" stub in
// __TEXT; a data export is an absolute symbol pointing at Darling's own variable (or at a guest-specific copy, e.g.
// vm_page_size = 16K). The file lives in a memfd; open() of the install name returns it.
#include "a64.h"
#include <algorithm>
#include <cstdio>
#include <fcntl.h>
#include <map>
#include <string_view>
#include <unordered_map>
#include "macho.h"
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>

namespace a64 {

namespace {

bool uleb_checked(const uint8_t *&p, const uint8_t *end, u64 *out) {
    u64 r = 0;
    int s = 0;
    while (p < end && s < 64) {
        uint8_t c = *p++;
        r |= (u64)(c & 0x7f) << s;
        if (c < 0x80) {
            *out = r;
            return true;
        }
        s += 7;
    }
    return false;
}
void put_uleb(std::vector<uint8_t> &o, u64 v) {
    do { uint8_t c = v & 0x7f; v >>= 7; if (v) c |= 0x80; o.push_back(c); } while (v);
}
size_t uleb_len(u64 v) { size_t n = 1; while (v >= 0x80) { v >>= 7; n++; } return n; }

void walk_trie(const uint8_t *start, const uint8_t *end, const uint8_t *p, std::string &prefix, std::vector<std::string> &out,
               std::vector<u64> *values = nullptr, int depth = 0) {
    if (depth > 128 || p < start || p >= end) return;
    u64 ts = 0;
    if (!uleb_checked(p, end, &ts)) return;
    if (ts > (u64)(end - p)) return;
    if (ts) {
        out.push_back(prefix);
        if (values) {
            const uint8_t *q = p, *qend = p + ts;
            u64 fl = 0, val = 0;
            if (uleb_checked(q, qend, &fl)) {
                if (fl & 8 /* reexport */) values->push_back(~0ull);
                else if (uleb_checked(q, qend, &val)) values->push_back(val);
                else values->push_back(0);
            } else {
                values->push_back(0);
            }
        }
    }
    p += ts;
    if (p >= end) return;
    uint8_t n = *p++;
    for (uint8_t i = 0; i < n && p < end; i++) {
        const char *s = (const char *)p;
        const void *nul = memchr(p, 0, (size_t)(end - p));
        if (!nul) return;
        size_t len = (size_t)((const uint8_t *)nul - p);
        p += len + 1;
        u64 off = 0;
        if (!uleb_checked(p, end, &off) || off >= (u64)(end - start)) return;
        size_t keep = prefix.size();
        prefix.append(s, len);
        walk_trie(start, end, start + off, prefix, out, values, depth + 1);
        prefix.resize(keep);
    }
}

// ---- export trie writer ----
struct Entry { std::string name; u64 flags, value; };
struct Node {
    const Entry *term = nullptr;
    std::vector<std::pair<std::string, std::unique_ptr<Node>>> edges;
    u32 offset = 0;
};
std::unique_ptr<Node> build(const std::vector<Entry> &v, size_t lo, size_t hi, size_t depth) {
    auto n = std::make_unique<Node>();
    if (lo < hi && v[lo].name.size() == depth) n->term = &v[lo++];
    while (lo < hi) {
        char c = v[lo].name[depth];
        size_t j = lo;
        while (j < hi && v[j].name[depth] == c) j++;
        const std::string &a = v[lo].name, &b = v[j - 1].name;
        size_t L = depth;
        while (L < a.size() && L < b.size() && a[L] == b[L]) L++;
        n->edges.emplace_back(a.substr(depth, L - depth), build(v, lo, j, L));
        lo = j;
    }
    return n;
}
void collect(Node *n, std::vector<Node *> &order) { order.push_back(n); for (auto &e : n->edges) collect(e.second.get(), order); }
std::vector<uint8_t> write_trie(std::vector<Entry> entries) {
    std::sort(entries.begin(), entries.end(), [](const Entry &a, const Entry &b) { return a.name < b.name; });
    auto root = build(entries, 0, entries.size(), 0);
    std::vector<Node *> order; collect(root.get(), order);
    std::vector<uint8_t> out;
    for (bool changed = true; changed;) {  // node offsets depend on uleb sizes of other offsets: iterate to a fixpoint
        changed = false; u32 off = 0;
        for (Node *n : order) {
            if (n->offset != off) { n->offset = off; changed = true; }
            size_t ts = n->term ? uleb_len(n->term->flags) + uleb_len(n->term->value) : 0;
            off += uleb_len(ts) + ts + 1;
            for (auto &e : n->edges) off += e.first.size() + 1 + uleb_len(e.second->offset);
        }
    }
    for (Node *n : order) {
        if (n->term) {
            put_uleb(out, uleb_len(n->term->flags) + uleb_len(n->term->value));
            put_uleb(out, n->term->flags); put_uleb(out, n->term->value);
        } else out.push_back(0);
        out.push_back((uint8_t)n->edges.size());
        for (auto &e : n->edges) { out.insert(out.end(), e.first.begin(), e.first.end()); out.push_back(0); put_uleb(out, e.second->offset); }
    }
    while (out.size() % 8) out.push_back(0);
    return out;
}

// Is a native address inside an instruction section of its (Darling x86_64) Mach-O image?
bool native_is_code(const void *addr) {
    if (is_fast_fill(addr)) return true;  // our replacements for Darling's fills (host.cpp dsym)
    struct { const char *fname; void *fbase; const char *sname; void *saddr; } info{};
    if (!g_darwin->dladdr(addr, &info) || !info.fbase) return false;
    auto *mh = (const mach_header_64 *)info.fbase;
    const uint8_t *lc = (const uint8_t *)(mh + 1);
    u64 slide = 0;
    for (uint32_t i = 0; i < mh->ncmds; i++, lc += ((const load_command *)lc)->cmdsize) {
        auto *sg = (const segment_command_64 *)lc;
        if (sg->cmd == LC_SEGMENT_64 && !strcmp(sg->segname, "__TEXT")) slide = (u64)mh - sg->vmaddr;
    }
    lc = (const uint8_t *)(mh + 1);
    for (uint32_t i = 0; i < mh->ncmds; i++, lc += ((const load_command *)lc)->cmdsize) {
        auto *sg = (const segment_command_64 *)lc;
        if (sg->cmd != LC_SEGMENT_64) continue;
        auto *sc = (const section_64 *)(sg + 1);
        for (uint32_t k = 0; k < sg->nsects; k++)
            if ((u64)addr >= sc[k].addr + slide && (u64)addr < sc[k].addr + slide + sc[k].size)
                return sc[k].flags & (S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS);
    }
    return false;
}

// Guest-specific data (arm64 values where they differ from Darling's x86_64 ones).
u64 g_vm_page_size = 16384, g_vm_page_mask = 16383;
int g_vm_page_shift = 14;
int g_cpu_caps = 0;
double g_kernel_version_number = 12377.0;
const char g_kernel_version_string[] = "@(#)VERSION:Darwin Kernel Version 26.0.0: x86Sim arm64 under dynarmic";
const std::map<std::string, const void *> &guest_data() {
    static const std::map<std::string, const void *> m = {
        {"_vm_page_size", &g_vm_page_size}, {"_vm_page_mask", &g_vm_page_mask}, {"_vm_page_shift", &g_vm_page_shift},
        {"_vm_kernel_page_size", &g_vm_page_size}, {"_vm_kernel_page_mask", &g_vm_page_mask},
        {"_vm_kernel_page_shift", &g_vm_page_shift}, {"__cpu_capabilities", &g_cpu_caps},
        {"____kernelVersionNumber", &g_kernel_version_number}, {"____kernelVersionString", g_kernel_version_string},
    };
    return m;
}

std::vector<StubLib> g_libs;
u64 g_platform_memmove_pc = 0, g_platform_memcpy_pc = 0, g_platform_bzero_pc = 0;
u64 g_pthread_mutex_lock_pc = 0, g_pthread_mutex_unlock_pc = 0, g_pthread_mutex_trylock_pc = 0;

// PR #81: unified dynamic table of inline x86-64 hooks (os_unfair_lock + gheap malloc/free).
constexpr size_t kMaxInlineHooks = 128;
Dynarmic::A64::UserConfig::InlineHookEntry g_inline_hooks[kMaxInlineHooks];
size_t g_inline_hook_count = 0;
std::mutex g_inline_hook_mu;
// Platforms 1: the dyld cache's platform (its header's platform field: 7 iOS, 8 tvOS, 9 watchOS simulator). dyld_sim
// refuses a dylib built for another platform ("incompatible platform (have 'iOS-simulator', need 'tvOS-simulator')"),
// so the stubs carry the cache's own. Set by cache_exports, which every stub's export list comes from.
uint32_t g_cache_platform = 7;
u64 g_stub_code_hash = 0xcbf29ce484222325ull;  // FNV-1a over each stub's install name and __TEXT

// A real file with the stub's bytes, for F_GETPATH. dyld_sim records an image's path from F_GETPATH on the fd it
// opened; Darling answers that from /proc/self/fd, which for the memfd is "memfd:libsystem_kernel.dylib (deleted)", and
// every process's XPC service bootstrap then failed on that path in launchd (~120 "Failed to bootstrap path" errors a
// boot). The answer must not be the install name: that is also the dyld cache placeholder's path, and dyld then took the
// stub for the cache image ("Library not loaded: /usr/lib/libSystem.B.dylib" in every process).
std::string stub_real_copy(const std::string &install, const std::vector<uint8_t> &f) {
    // in the JIT cache dir (every phone and builder has one; Linux paths are seen by Darling under /Volumes/SystemRoot):
    // /run/user is not the host's inside a phone's container. One file per library, written once: the bytes differ by
    // process (data exports point at this process's Darling variables), but only the path is used (open() of the
    // install name still returns this process's memfd), so naming it by content made one copy per process.
    const char *jc = getenv("X86SIM_A64_JITCACHE_DIR");
    if (!jc || jc[0] != '/') return "";
    const std::string dir = std::string(jc) + "/stubs", file = dir + "/" + install.substr(install.rfind('/') + 1);
    struct stat st;
    if (stat(file.c_str(), &st) != 0) {
        mkdir(dir.c_str(), 0755);
        const std::string tmp = file + ".tmp." + std::to_string(getpid());
        int fd = open(tmp.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
        if (fd < 0) return "";
        const bool ok = write(fd, f.data(), f.size()) == (ssize_t)f.size();
        close(fd);
        if (!ok || rename(tmp.c_str(), file.c_str()) != 0) { unlink(tmp.c_str()); if (stat(file.c_str(), &st) != 0) return ""; }
    }
    return "/Volumes/SystemRoot" + file;
}

struct MappedCache {
    struct File { const uint8_t *p; size_t size; };
    struct Mapping { u64 addr, size, file_off; const uint8_t *file_base; size_t file_size; };
    std::string path;
    std::vector<File> files;
    std::vector<Mapping> mappings;
    std::unordered_map<std::string_view, u64> images;

    bool open(const std::string &cache_path, bool fatal_if_missing) {
        path = cache_path;
        static const char *suffixes[] = {"", ".01", ".02", ".03", ".04", ".05", ".06", ".07", ".08", ".09", ".10"};
        static auto *dopen = (int (*)(const char *, int, ...))dsym("open");
        for (const char *s : suffixes) {
            int fd = dopen((cache_path + s).c_str(), O_RDONLY);
            if (fd < 0) break;
            struct stat st{};
            if (fstat(fd, &st) != 0 || st.st_size <= 0) { close(fd); break; }
            void *p = mmap(nullptr, (size_t)st.st_size, PROT_READ, MAP_PRIVATE, fd, 0);
            close(fd);
            if (p == MAP_FAILED) {
                if (fatal_if_missing) die("cannot map %s%s", cache_path.c_str(), s);
                return false;
            }
            files.push_back({(const uint8_t *)p, (size_t)st.st_size});
        }
        if (files.empty()) {
            if (fatal_if_missing) die("cannot open the shared cache %s", cache_path.c_str());
            return false;
        }
        for (const auto &f : files) {
            if (f.size < 0x18) continue;
            uint32_t mo = 0, mc = 0;
            memcpy(&mo, f.p + 0x10, 4);
            memcpy(&mc, f.p + 0x14, 4);
            for (uint32_t i = 0; i < mc; i++) {
                if ((u64)mo + 32ull * (i + 1) > f.size) break;
                u64 a = 0, sz = 0, fo = 0;
                memcpy(&a, f.p + mo + 32 * i, 8);
                memcpy(&sz, f.p + mo + 32 * i + 8, 8);
                memcpy(&fo, f.p + mo + 32 * i + 16, 8);
                if (fo <= f.size) {
                    mappings.push_back({a, sz, fo, f.p, f.size});
                }
            }
        }
        const auto &f0 = files[0];
        if (f0.size >= 0x1C8) {
            uint32_t plat = 0;
            memcpy(&plat, f0.p + 0xD8, 4);  // dyld_cache_header.platform
            if (plat == 7 || plat == 8 || plat == 9 || plat == 12) g_cache_platform = plat;  // Platforms 2: 12 visionOS
            uint32_t io = 0, ic = 0;
            memcpy(&io, f0.p + 0x1C0, 4);
            memcpy(&ic, f0.p + 0x1C4, 4);
            if (io && ic && ic < 20000 && (u64)io + (u64)ic * 32ull <= f0.size) {
                images.reserve(ic);
                for (uint32_t i = 0; i < ic; i++) {
                    u64 addr = 0;
                    uint32_t po = 0;
                    memcpy(&addr, f0.p + io + (size_t)i * 32, 8);
                    memcpy(&po, f0.p + io + (size_t)i * 32 + 24, 4);
                    if (po < f0.size) {
                        const char *s = (const char *)(f0.p + po);
                        const void *nul = memchr(s, 0, f0.size - po);
                        if (nul) images.emplace(std::string_view(s, (const char *)nul - s), addr);
                    }
                }
            }
        }
        return true;
    }

    const uint8_t *lookup(u64 addr, size_t nbytes = 1) const {
        for (const auto &m : mappings) {
            if (addr >= m.addr && addr - m.addr <= m.size && nbytes <= m.size - (addr - m.addr)) {
                const u64 rel = addr - m.addr;
                if (rel <= m.file_size - m.file_off) {
                    const u64 off = m.file_off + rel;
                    if (nbytes <= m.file_size - off) {
                        return m.file_base + off;
                    }
                }
            }
        }
        return nullptr;
    }

    ~MappedCache() {
        for (const auto &f : files) munmap((void *)f.p, f.size);
    }
};

static std::unique_ptr<MappedCache> g_cache_session;

const MappedCache *acquire_cache(const std::string &cache_path, std::unique_ptr<MappedCache> &owned, bool fatal_if_missing) {
    if (g_cache_session && g_cache_session->path == cache_path && !g_cache_session->files.empty()) {
        return g_cache_session.get();
    }
    owned = std::make_unique<MappedCache>();
    if (!owned->open(cache_path, fatal_if_missing)) {
        owned.reset();
        return nullptr;
    }
    return owned.get();
}

}  // namespace

CacheSession::CacheSession(const std::string &cache_path) {
    auto c = std::make_unique<MappedCache>();
    if (c->open(cache_path, false)) g_cache_session = std::move(c);
}

CacheSession::~CacheSession() {
    g_cache_session.reset();
}

std::vector<std::string> cache_exports(const std::string &cache_path, const std::string &image, std::vector<u64> *addrs,
                                       u64 *text_lo, u64 *text_hi) {
    std::unique_ptr<MappedCache> owned;
    const MappedCache *mc = acquire_cache(cache_path, owned, true);
    auto rd = [&](u64 addr) -> const uint8_t * {
        if (const uint8_t *p = mc->lookup(addr)) return p;
        die("address %#lx is not in the cache", (unsigned long)addr);
    };
    std::vector<std::string> out;
    if (auto it = mc->images.find(image); it != mc->images.end()) {
        const u64 addr = it->second;
        auto *mh = (const mach_header_64 *)rd(addr);
        const uint8_t *lc = (const uint8_t *)(mh + 1);
        u64 le = 0; uint32_t toff = 0, tsize = 0;
        for (uint32_t k = 0; k < mh->ncmds; k++, lc += ((const load_command *)lc)->cmdsize) {
            auto *sg = (const segment_command_64 *)lc;
            if (sg->cmd == LC_SEGMENT_64 && !strcmp(sg->segname, "__LINKEDIT")) le = sg->vmaddr - sg->fileoff;
            if (sg->cmd == LC_SEGMENT_64 && !strcmp(sg->segname, "__TEXT") && text_lo) { *text_lo = sg->vmaddr; *text_hi = sg->vmaddr + sg->vmsize; }
            if (sg->cmd == LC_DYLD_EXPORTS_TRIE) { toff = ((const linkedit_data_command *)lc)->dataoff; tsize = ((const linkedit_data_command *)lc)->datasize; }
        }
        if (!tsize) die("%s has no export trie in the cache", image.c_str());
        const uint8_t *t = rd(le + toff);
        std::string prefix;
        walk_trie(t, t + tsize, t, prefix, out, addrs);
        if (addrs) for (u64 &v : *addrs) if (v != ~0ull) v += addr;
    }
    if (out.empty()) die("%s: not in the cache or no exports", image.c_str());
    return out;
}

void cache_read_words(const std::string &cache_path, const std::vector<u64> &addrs, size_t count,
                      std::vector<u32> &out, std::vector<uint8_t> &ok) {
    out.assign(addrs.size() * count, 0);
    ok.assign(addrs.size(), 0);
    if (addrs.empty() || count == 0) return;
    std::unique_ptr<MappedCache> owned;
    const MappedCache *mc = acquire_cache(cache_path, owned, false);
    if (!mc) return;
    const size_t nbytes = count * sizeof(u32);
    for (size_t idx = 0; idx < addrs.size(); idx++) {
        u64 addr = addrs[idx];
        if (!addr || addr == ~0ull) continue;
        if (const uint8_t *p = mc->lookup(addr, nbytes)) {
            memcpy(&out[idx * count], p, nbytes);
            ok[idx] = 1;
        }
    }
}

bool cache_iter_image_paths(const std::string &cache_path, void (*cb)(const char *path, void *ctx), void *ctx) {
    std::unique_ptr<MappedCache> owned;
    const MappedCache *mc = acquire_cache(cache_path, owned, false);
    if (!mc || mc->files.empty()) return false;
    const auto &f0 = mc->files[0];
    if (f0.size < 0x1C8) return false;
    uint32_t io = 0, ic = 0;
    memcpy(&io, f0.p + 0x1C0, 4);
    memcpy(&ic, f0.p + 0x1C4, 4);
    if (!io || !ic || ic >= 20000 || (u64)io + (u64)ic * 32ull > f0.size) return false;
    for (uint32_t i = 0; i < ic; i++) {
        uint32_t po = 0;
        memcpy(&po, f0.p + io + (size_t)i * 32 + 24, 4);
        if (po < f0.size && memchr(f0.p + po, 0, f0.size - po)) {
            cb((const char *)(f0.p + po), ctx);
        }
    }
    return true;
}

int cache_read_const_mappings(const std::string &cache_path, u64 *lo, u64 *hi, int max_n) {
    std::unique_ptr<MappedCache> owned;
    const MappedCache *mc = acquire_cache(cache_path, owned, false);
    if (!mc) return 0;
    int n = 0;
    const size_t limit = std::min<size_t>(mc->files.size(), 6);
    for (size_t fi = 0; fi < limit && n < max_n; fi++) {
        const auto &f = mc->files[fi];
        if (f.size < 0x140) continue;
        uint32_t off = 0, cnt = 0;
        memcpy(&off, f.p + 0x138, 4);
        memcpy(&cnt, f.p + 0x13C, 4);
        for (uint32_t i = 0; i < cnt && i < 16 && n < max_n; i++) {
            if ((u64)off + 56ull * (i + 1) > f.size) break;
            u64 m[7];
            memcpy(m, f.p + off + 56 * i, sizeof m);
            if (m[5] & 4) {
                lo[n] = m[0];
                hi[n] = m[0] + m[1];
                n++;
            }
        }
    }
    return n;
}

StubLib build_stub_dylib(const std::string &install, const std::vector<std::string> &exports) {
    constexpr u64 kPage = 0x4000, kCodeStart = 0x1000;
    std::vector<uint32_t> code;
    std::vector<Entry> entries;
    struct Data { std::string name; const void *src; bool ours; };
    std::vector<Data> data;
    int nfunc = 0, ndata = 0, nmissing = 0;
    for (const auto &name : exports) {
        if (auto it = guest_data().find(name); it != guest_data().end()) {
            data.push_back({name, it->second, true}); ndata++; continue;
        }
        u64 at = kCodeStart + code.size() * 4;
        if (const u64 fbase = (install == "/usr/lib/system/libsystem_platform.dylib") ? stub_fixed_address(install.c_str()) : 0) {
            if (name == "__platform_memmove") g_platform_memmove_pc = fbase + at;
            else if (name == "__platform_memcpy") g_platform_memcpy_pc = fbase + at;
            else if (name == "__platform_bzero") g_platform_bzero_pc = fbase + at;
        }
        if (const u64 pbase = (install == "/usr/lib/system/libsystem_pthread.dylib") ? stub_fixed_address(install.c_str()) : 0) {
            if (name == "_pthread_mutex_lock") g_pthread_mutex_lock_pc = pbase + at;
            else if (name == "_pthread_mutex_unlock") g_pthread_mutex_unlock_pc = pbase + at;
            else if (name == "_pthread_mutex_trylock") g_pthread_mutex_trylock_pc = pbase + at;
        }
        if (is_guest_code_export(name)) {
            const void *nat = dsym(name.c_str() + 1);  // slow path of guest-code fast paths
            Handler gh = (name.find("trylock") != std::string::npos || name.find("tryunlock") != std::string::npos)
                       ? h_generic_bool : h_generic;
            uint32_t buf[64]; size_t n = emit_guest_code(name, buf, nat ? add_thunk(name, gh, nat) : 0);
            code.insert(code.end(), buf, buf + n);
            if (const u64 fbase = (install == "/usr/lib/system/libsystem_platform.dylib") ? stub_fixed_address(install.c_str()) : 0) {
                using HK = Dynarmic::A64::UserConfig::InlineHookKind;
                HK hk = HK::None;
                if (name == "_os_unfair_lock_lock" || name == "_os_unfair_lock_lock_with_options") hk = HK::UnfairLock;
                else if (name == "_os_unfair_lock_trylock") hk = HK::UnfairTrylock;
                else if (name == "_os_unfair_lock_unlock") hk = HK::UnfairUnlock;
                else if (name == "_os_unfair_lock_assert_owner") hk = HK::UnfairAssertOwner;
                else if (name == "_os_unfair_recursive_lock_lock_with_options") hk = HK::RecLock;
                else if (name == "_os_unfair_recursive_lock_trylock") hk = HK::RecTrylock;
                else if (name == "_os_unfair_recursive_lock_unlock") hk = HK::RecUnlock;
                else if (name == "_os_unfair_recursive_lock_tryunlock4objc") hk = HK::RecTryUnlock4Objc;
                else if (name == "__platform_memset") hk = HK::PlatformMemset;
                else if (name == "__platform_strlen") hk = HK::PlatformStrlen;
                if (hk != HK::None && n >= 2) {
                    inline_hook_register(fbase + at, fbase + at + (n - 2) * 4, hk);
                }
            }
            entries.push_back({name, 0, at}); nfunc++; continue;
        }
        int nfixed = 0; const char *native_name = nullptr;
        Handler h = special_handler(name, &nfixed, &native_name);
        const void *native = dsym(native_name ? native_name : name.c_str() + 1);
        if (native && !h && !native_is_code(native)) {
            data.push_back({name, native, false}); ndata++; continue;
        }
        // special handlers that call the native function: without one they would call NULL
        if (h && !native && h != h_noop && h != h_zero && special_needs_native(name)) {
            if (getenv("X86SIM_A64_STATS")) logf("%s: special handler but no native function (missing)", name.c_str());
            h = h_missing;
        }
        if (!h) h = native ? h_generic : h_missing;
        if (!native && (h == h_generic || h == h_generic_bool || h == h_variadic)) h = h_missing;
        if (h == h_missing) nmissing++;
        u32 idx = add_thunk(name, h, native, nfixed);
        code.push_back(0); code.push_back(0);
        emit_stub(&code[code.size() - 2], idx);
        entries.push_back({name, 0, at}); nfunc++;
    }
    // Data exports are copies in our __DATA (dyld adds the image base even to absolute exports of a dylib that
    // overrides cache clients' binds). A Darling variable's size is the gap to the next exported data symbol (<= 4K);
    // values are snapshotted now (constants such as mach_task_self_, NDR_record; vm_page_size is our own 16K).
    u64 text_size = (kCodeStart + code.size() * 4 + kPage - 1) & ~(kPage - 1);
    {  // crash reports name the export of a stub pc (where())
        std::vector<std::pair<u64, std::string>> fn;
        for (auto &e : entries) fn.push_back({e.value, e.name});
        register_stub_symbols(install.substr(install.rfind('/') + 1), std::move(fn));
    }
    std::vector<const uint8_t *> starts;
    for (auto &d : data) starts.push_back((const uint8_t *)d.src);
    std::sort(starts.begin(), starts.end());
    std::vector<uint8_t> dseg;
    for (auto &d : data) {
        size_t size = 4096;
        auto nx = std::upper_bound(starts.begin(), starts.end(), (const uint8_t *)d.src);
        if (nx != starts.end() && (size_t)(*nx - (const uint8_t *)d.src) < size) size = *nx - (const uint8_t *)d.src;
        if (d.ours) size = d.name == "____kernelVersionString" ? strlen((const char *)d.src) + 1 : 8;
        while (dseg.size() % 16) dseg.push_back(0);
        entries.push_back({d.name, 0, text_size + dseg.size()});
        // Tables of per-library state start empty in the guest (its own libc/libdispatch fill them through the
        // native _os_alloc_once); copying Darling's would hand the guest the host libraries' state.
        if (d.name == "__os_alloc_once_table" || d.name == "_port_obj_table") {
            dseg.insert(dseg.end(), size, 0);
        } else {
            // Copy fault-safely via process_vm_readv so a symbol near the end of Darling's __DATA segment
            // never over-reads into an unmapped guard page (zero-filling any unreadable tail).
            const size_t base_off = dseg.size();
            dseg.resize(base_off + size, 0);
            struct iovec lo{dseg.data() + base_off, size};
            struct iovec re{const_cast<void *>(d.src), size};
            ssize_t got = syscall(SYS_process_vm_readv, getpid(), &lo, 1, &re, 1, 0);
            if (got < 0 && (errno == EPERM || errno == EACCES || errno == ENOSYS)) {
                // Fallback only if ptrace/process_vm_readv is restricted by seccomp/Yama; never on EFAULT.
                const uintptr_t addr = (uintptr_t)d.src;
                const size_t page_rem = 4096 - (addr & 4095);
                memcpy(dseg.data() + base_off, d.src, std::min(size, page_rem));
            }
        }
    }
    u64 data_size = (dseg.size() + kPage - 1) & ~(kPage - 1);
    if (!data_size) data_size = kPage;
    std::vector<uint8_t> trie = write_trie(entries);
    u64 le_off = text_size + data_size;
    u64 str_off = le_off + trie.size();
    u64 le_size = trie.size() + 8;

    std::vector<uint8_t> f(le_off + le_size, 0);
    auto *mh = (mach_header_64 *)f.data();
    mh->magic = MH_MAGIC_64; mh->cputype = CPU_TYPE_ARM64; mh->cpusubtype = 0; mh->filetype = MH_DYLIB;
    mh->flags = MH_NOUNDEFS | MH_DYLDLINK | MH_TWOLEVEL | MH_NO_REEXPORTED_DYLIBS;
    uint8_t *lc = f.data() + sizeof *mh;
    auto add = [&](const void *cmd, size_t size) { memcpy(lc, cmd, size); lc += size; mh->ncmds++; mh->sizeofcmds += size; };
    struct { segment_command_64 seg; section_64 sect; } text{};
    text.seg = {LC_SEGMENT_64, sizeof text, "__TEXT", 0, text_size, 0, text_size, VM_PROT_READ | VM_PROT_EXECUTE, VM_PROT_READ | VM_PROT_EXECUTE, 1, 0};
    strcpy(text.sect.sectname, "__text"); strcpy(text.sect.segname, "__TEXT");
    text.sect.addr = kCodeStart; text.sect.size = code.size() * 4; text.sect.offset = kCodeStart; text.sect.align = 2;
    text.sect.flags = S_REGULAR | S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS;
    add(&text, sizeof text);
    segment_command_64 le{LC_SEGMENT_64, sizeof le, "__LINKEDIT", le_off, (le_size + kPage - 1) & ~(kPage - 1), le_off, le_size, VM_PROT_READ, VM_PROT_READ, 0, 0};
    segment_command_64 dsg{LC_SEGMENT_64, sizeof dsg, "__DATA", text_size, data_size, text_size, data_size, VM_PROT_READ | VM_PROT_WRITE, VM_PROT_READ | VM_PROT_WRITE, 0, 0};
    add(&dsg, sizeof dsg);
    add(&le, sizeof le);
    std::vector<uint8_t> id(sizeof(dylib_command) + ((install.size() + 8) & ~7ull), 0);
    auto *dc = (dylib_command *)id.data();
    dc->cmd = LC_ID_DYLIB; dc->cmdsize = id.size(); dc->dylib.name_offset = sizeof *dc; dc->dylib.timestamp = 1;
    dc->dylib.current_version = 0x10000; dc->dylib.compatibility_version = 0x10000;
    memcpy(id.data() + sizeof *dc, install.data(), install.size());
    add(id.data(), id.size());
    linkedit_data_command ex{LC_DYLD_EXPORTS_TRIE, sizeof ex, (uint32_t)le_off, (uint32_t)trie.size()};
    add(&ex, sizeof ex);
    symtab_command st{LC_SYMTAB, sizeof st, (uint32_t)str_off, 0, (uint32_t)str_off, 8};
    add(&st, sizeof st);
    dysymtab_command dst{}; dst.cmd = LC_DYSYMTAB; dst.cmdsize = sizeof dst;
    add(&dst, sizeof dst);
    uuid_command uu{LC_UUID, sizeof uu, {}};
    for (size_t k = 0; k < install.size(); k++) uu.uuid[k % 16] ^= (uint8_t)(install[k] * 31 + k);
    uu.uuid[6] = (uu.uuid[6] & 0x0f) | 0x40;
    add(&uu, sizeof uu);
    build_version_command bv{LC_BUILD_VERSION, sizeof bv, g_cache_platform /* PLATFORM_*SIMULATOR */, 0x1b0000, 0x1b0000, 0};
    add(&bv, sizeof bv);
    if (sizeof *mh + mh->sizeofcmds > kCodeStart) die("stub dylib header overflow");
    memcpy(f.data() + kCodeStart, code.data(), code.size() * 4);
    if (!dseg.empty()) memcpy(f.data() + text_size, dseg.data(), dseg.size());
    memcpy(f.data() + le_off, trie.data(), trie.size());
    f[str_off] = ' ';

    for (size_t k = 0; k < install.size() + text_size; k++)
        g_stub_code_hash = (g_stub_code_hash ^ (k < install.size() ? (uint8_t)install[k] : f[k - install.size()])) * 0x100000001b3ull;
    StubLib lib; lib.install_name = install; lib.size = f.size();
    lib.fd = memfd_create(install.c_str() + install.rfind('/') + 1, MFD_CLOEXEC);
    if (lib.fd < 0 || pwrite(lib.fd, f.data(), f.size(), 0) != (ssize_t)f.size()) die("cannot write the stub dylib for %s", install.c_str());
    lib.path = stub_real_copy(install, f);
    if (g_trace || getenv("X86SIM_A64_STATS"))
        logf("%s: %d functions (%d not in Darling), %d data", install.c_str(), nfunc, nmissing, ndata);
    g_libs.push_back(lib);
    return lib;
}

u64 stub_code_hash() { return g_stub_code_hash; }
u64 stub_platform_memmove() { return g_platform_memmove_pc; }
u64 stub_platform_memcpy() { return g_platform_memcpy_pc; }
u64 stub_platform_bzero() { return g_platform_bzero_pc; }
u64 stub_pthread_mutex_lock() { return g_pthread_mutex_lock_pc; }
u64 stub_pthread_mutex_unlock() { return g_pthread_mutex_unlock_pc; }
u64 stub_pthread_mutex_trylock() { return g_pthread_mutex_trylock_pc; }

void inline_hook_register(u64 entry_pc, u64 slow_pc, Dynarmic::A64::UserConfig::InlineHookKind kind, u32 aux_w0) {
    if (!entry_pc || !slow_pc || kind == Dynarmic::A64::UserConfig::InlineHookKind::None) return;
    std::lock_guard g(g_inline_hook_mu);
    for (size_t i = 0; i < g_inline_hook_count; i++) {
        if (g_inline_hooks[i].entry_pc == entry_pc) return;
    }
    if (g_inline_hook_count >= kMaxInlineHooks) return;
    g_inline_hooks[g_inline_hook_count] = {entry_pc, slow_pc, kind, aux_w0};
    __atomic_store_n(&g_inline_hook_count, g_inline_hook_count + 1, __ATOMIC_RELEASE);
}

void inline_hooks_configure_jit(Dynarmic::A64::UserConfig &c) {
    if (getenv("X86SIM_A64_INLINE_ARC") && atoi(getenv("X86SIM_A64_INLINE_ARC")) == 0) return;
    c.inline_hooks = g_inline_hooks;
    c.inline_hook_count = &g_inline_hook_count;
}

const char *stub_path_for_fd(int fd) {
    struct stat a, b;
    if (g_libs.empty() || fstat(fd, &a) != 0) return nullptr;
    for (auto &l : g_libs)
        if (!l.path.empty() && fstat(l.fd, &b) == 0 && a.st_dev == b.st_dev && a.st_ino == b.st_ino) return l.path.c_str();
    return nullptr;
}

int stub_fd_for_path(const char *path) {
    for (auto &l : g_libs)
        if (l.install_name == path) return dup(l.fd);
    return -1;
}

}  // namespace a64
