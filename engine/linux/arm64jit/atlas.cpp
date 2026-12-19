// libarm64jit: the process's "atlas" (compact image info), as macOS's dyld publishes it for a simulator process.
//
// On a Mac the host dyld owns dyld_all_image_infos; dyld_sim reports every image it loads or unloads to it
// (notifyMonitorOfImageListChanges, a syscall helper), and the host dyld then writes a new atlas and stores its address
// and size in compact_dyld_image_info_addr / _size. Dyld.framework reads that atlas for any task, the caller's own
// included: _dyld_process_info_create(), so CoreSymbolication's CSSymbolicatorCreateWithPid / WithTask, and with them
// Kotlin/Native's symbolicated stack traces (file and line from DWARF). With no atlas, Dyld.framework takes the process
// for one whose dyld has not run yet and "scavenges" it (task_suspend, then R-X Mach-O regions: under x86sim Darling's
// x86_64 dyld and arm64host), and CoreSymbolication finds no owner for any address of the app.
//
// X86SIM_A64_ATLAS=0 publishes none (compact_dyld_image_info_size 0, as before).
#include "a64.h"
#include <atomic>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <map>
#include <mutex>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>
#include <unistd.h>

namespace a64 {

namespace {

bool rd(u64 a, void *to, size_t n) {
    return a != 0 && safe_read(a, to, n);
}
std::string rd_str(u64 a) {
    std::string s;
    char b[64];
    for (size_t k = 0; a && k < 4096; k += sizeof b) {
        size_t n = sizeof b;
        if (!rd(a + k, b, n)) {
            n = 0;
            while (n < sizeof b && rd(a + k + n, b + n, 1)) n++;
        }
        const char *z = (const char *)memchr(b, 0, n);
        s.append(b, z ? (size_t)(z - b) : n);
        if (z || n < sizeof b) break;
    }
    return s;
}

struct BPList {
    enum Kind : uint8_t { Str, Int, Data, Arr, Dict };
    struct Obj {
        Kind k;
        int64_t i = 0;
        std::string s;
        std::vector<uint32_t> refs;
    };
    std::vector<Obj> objs;
    std::map<std::string, uint32_t> strs, datas;
    std::map<int64_t, uint32_t> ints;

    uint32_t add(Obj o) { objs.push_back(std::move(o)); return (uint32_t)objs.size() - 1; }
    uint32_t str(std::string_view s) {
        auto [it, fresh] = strs.try_emplace(std::string(s), 0);
        if (fresh) it->second = add({Str, 0, std::string(s), {}});
        return it->second;
    }
    uint32_t num(int64_t v) {
        auto [it, fresh] = ints.try_emplace(v, 0);
        if (fresh) it->second = add({Int, v, {}, {}});
        return it->second;
    }
    uint32_t data(const void *p, size_t n) {
        std::string d((const char *)p, n);
        auto [it, fresh] = datas.try_emplace(d, 0);
        if (fresh) it->second = add({Data, 0, d, {}});
        return it->second;
    }
    uint32_t arr() { return add({Arr, 0, {}, {}}); }
    uint32_t dict() { return add({Dict, 0, {}, {}}); }
    void push(uint32_t a, uint32_t v) { objs[a].refs.push_back(v); }
    void set(uint32_t d, std::string_view key, uint32_t v) {
        const uint32_t k = str(key);
        objs[d].refs.push_back(k);
        objs[d].refs.push_back(v);
    }

    static unsigned usize(u64 v) { return v < 0x100 ? 1 : v < 0x10000 ? 2 : v < 0x100000000ull ? 4 : 8; }
    static unsigned isize(int64_t v) { return v < 0 ? 8 : v < 0x80 ? 1 : v < 0x8000 ? 2 : v < 0x80000000ll ? 4 : 8; }
    static unsigned log2of(unsigned n) { return n == 1 ? 0 : n == 2 ? 1 : n == 4 ? 2 : 3; }
    static void be(std::vector<uint8_t> &o, u64 v, unsigned n) {
        for (int b = (int)n - 1; b >= 0; b--) o.push_back((uint8_t)(v >> (8 * b)));
    }
    static void count(std::vector<uint8_t> &o, uint8_t marker, u64 n) {
        if (n < 15) { o.push_back((uint8_t)(marker | n)); return; }
        o.push_back((uint8_t)(marker | 0xf));
        const unsigned s = usize(n);
        o.push_back((uint8_t)(0x10 | log2of(s)));
        be(o, n, s);
    }
    static bool utf16(const std::string &s, std::vector<uint16_t> &out) {
        bool wide = false;
        for (unsigned char c : s) wide |= c >= 0x80;
        if (!wide) return false;
        auto cont = [&](size_t i) { return i < s.size() && ((unsigned char)s[i] & 0xc0) == 0x80; };
        for (size_t i = 0; i < s.size(); i++) {
            const unsigned c = (unsigned char)s[i];
            if (c < 0x80) out.push_back((uint16_t)c);
            else if ((c & 0xe0) == 0xc0 && cont(i + 1)) {
                out.push_back((uint16_t)(((c & 0x1f) << 6) | (s[i + 1] & 0x3f)));
                i += 1;
            } else if ((c & 0xf0) == 0xe0 && cont(i + 1) && cont(i + 2)) {
                out.push_back((uint16_t)(((c & 0x0f) << 12) | ((s[i + 1] & 0x3f) << 6) | (s[i + 2] & 0x3f)));
                i += 2;
            } else if ((c & 0xf8) == 0xf0 && cont(i + 1) && cont(i + 2) && cont(i + 3)) {
                uint32_t u = ((c & 0x07) << 18) | ((s[i + 1] & 0x3f) << 12) | ((s[i + 2] & 0x3f) << 6) | (s[i + 3] & 0x3f);
                u -= 0x10000;
                out.push_back((uint16_t)(0xd800 + ((u >> 10) & 0x3ff)));
                out.push_back((uint16_t)(0xdc00 + (u & 0x3ff)));
                i += 3;
            } else {
                out.clear();
                return false;
            }
        }
        return true;
    }
    std::vector<uint8_t> encode(uint32_t root) const {
        std::vector<uint8_t> o{'b', 'p', 'l', 'i', 's', 't', '0', '0'};
        const unsigned rs = usize(objs.size());
        std::vector<u64> offs;
        offs.reserve(objs.size());
        for (const Obj &x : objs) {
            offs.push_back(o.size());
            switch (x.k) {
            case Int: {
                const unsigned n = isize(x.i);
                o.push_back((uint8_t)(0x10 | log2of(n)));
                be(o, (u64)x.i, n);
                break;
            }
            case Str: {
                std::vector<uint16_t> w;
                if (utf16(x.s, w)) {
                    count(o, 0x60, w.size());
                    for (uint16_t c : w) be(o, c, 2);
                } else {
                    count(o, 0x50, x.s.size());
                    o.insert(o.end(), x.s.begin(), x.s.end());
                }
                break;
            }
            case Data:
                count(o, 0x40, x.s.size());
                o.insert(o.end(), x.s.begin(), x.s.end());
                break;
            case Arr:
                count(o, 0xa0, x.refs.size());
                for (uint32_t r : x.refs) be(o, r, rs);
                break;
            case Dict:
                count(o, 0xd0, x.refs.size() / 2);
                for (size_t k = 0; k < x.refs.size(); k += 2) be(o, x.refs[k], rs);
                for (size_t k = 1; k < x.refs.size(); k += 2) be(o, x.refs[k], rs);
                break;
            }
        }
        const u64 table = o.size();
        const unsigned os = usize(table);
        for (u64 a : offs) be(o, a, os);
        for (int k = 0; k < 6; k++) o.push_back(0);
        o.push_back((uint8_t)os);
        o.push_back((uint8_t)rs);
        be(o, objs.size(), 8);
        be(o, root, 8);
        be(o, table, 8);
        return o;
    }
};

uint32_t crc32c(const uint8_t *p, size_t n) {
    static uint32_t table[256];
    static std::once_flag once;
    std::call_once(once, [] {
        for (uint32_t i = 0; i < 256; i++) {
            uint32_t c = i;
            for (int k = 0; k < 8; k++) c = (c >> 1) ^ (c & 1 ? 0x82f63b78u : 0);
            table[i] = c;
        }
    });
    uint32_t c = 0xffffffffu;
    for (size_t i = 0; i < n; i++) c = table[(c ^ p[i]) & 0xff] ^ (c >> 8);
    return c ^ 0xffffffffu;
}

void le(std::vector<uint8_t> &o, u64 v, unsigned n) {
    for (unsigned b = 0; b < n; b++) o.push_back((uint8_t)(v >> (8 * b)));
}

void aar_file(std::vector<uint8_t> &out, std::string_view path, const std::vector<uint8_t> &data) {
    static const char kXattr[] = "com.apple.dyld.crc32c";
    const size_t xsize = 4 + sizeof kXattr + 8;
    const unsigned dn = data.size() < 0x10000 ? 2 : data.size() < 0x100000000ull ? 4 : 8;
    std::vector<uint8_t> h{'A', 'A', '0', '1', 0, 0};
    h.insert(h.end(), {'T', 'Y', 'P', '1', 'F'});
    h.insert(h.end(), {'P', 'A', 'T', 'P'});
    le(h, path.size(), 2);
    h.insert(h.end(), path.begin(), path.end());
    h.insert(h.end(), {'D', 'A', 'T', (uint8_t)(dn == 2 ? 'A' : dn == 4 ? 'B' : 'C')});
    le(h, data.size(), dn);
    h.insert(h.end(), {'X', 'A', 'T', 'A'});
    le(h, xsize, 2);
    h[4] = (uint8_t)h.size();
    h[5] = (uint8_t)(h.size() >> 8);
    const size_t at = out.size(), total = h.size() + data.size() + xsize;
    out.insert(out.end(), h.begin(), h.end());
    out.insert(out.end(), data.begin(), data.end());
    le(out, xsize, 4);
    out.insert(out.end(), kXattr, kXattr + sizeof kXattr);
    le(out, total, 4);
    le(out, crc32c(out.data() + at, out.size() - at), 4);
}

std::string g_root, g_cache;
std::mutex g_mu;
u64 g_last_stamp = 0, g_last_count = 0;
std::deque<std::vector<uint8_t>> g_atlases;

struct CacheIndex {
    u64 base = 0;
    size_t count = 0;
    std::unordered_map<u64, uint32_t> by_addr;
};
CacheIndex g_cache_index;

const CacheIndex &cache_index(u64 base, u64 slide) {
    if (g_cache_index.base == base) return g_cache_index;
    g_cache_index = CacheIndex{};
    g_cache_index.base = base;
    char magic[16];
    u64 off = 0, n = 0;
    if (!rd(base, magic, sizeof magic) || strncmp(magic, "dyld_v1", 7) || !rd(base + 0x88, &off, 8) || !rd(base + 0x90, &n, 8) ||
        !off || n > 100000)
        return g_cache_index;
    std::vector<uint8_t> t(n * 32);
    if (!rd(base + off, t.data(), t.size())) return g_cache_index;
    g_cache_index.count = n;
    for (u64 k = 0; k < n; k++) g_cache_index.by_addr[*(const u64 *)&t[32 * k + 16] + slide] = (uint32_t)k;
    return g_cache_index;
}

bool add_image(BPList &pl, uint32_t imgs, u64 mh, const std::string &path) {
    uint32_t h[8];
    if (!rd(mh, h, sizeof h) || h[0] != 0xfeedfacf || h[5] > 0x100000) return false;
    std::vector<uint8_t> lcs(h[5]);
    if (!rd(mh + 32, lcs.data(), lcs.size())) return false;
    const uint32_t img = pl.dict();
    pl.set(img, "file", pl.str(path));
    pl.set(img, "addr", pl.num((int64_t)mh));
    u64 text = 0;
    std::string install;
    const uint8_t *uuid = nullptr;
    uint32_t segs = 0;
    for (uint32_t i = 0, off = 0; i < h[4] && off + 8 <= lcs.size(); i++) {
        const uint32_t cmd = *(const uint32_t *)&lcs[off], size = *(const uint32_t *)&lcs[off + 4];
        if (size < 8 || off + size > lcs.size()) break;
        const uint8_t *c = &lcs[off];
        if (cmd == 0x19 /* LC_SEGMENT_64 */ && size >= 72) {
            const std::string name((const char *)c + 8, strnlen((const char *)c + 8, 16));
            const u64 vmaddr = *(const u64 *)(c + 24), vmsize = *(const u64 *)(c + 32);
            const u64 fileoff = *(const u64 *)(c + 40), filesize = *(const u64 *)(c + 48);
            const int32_t initprot = *(const int32_t *)(c + 60);
            if (name == "__TEXT") text = vmaddr;
            if (name != "__PAGEZERO") {
                if (!segs) segs = pl.arr();
                const uint32_t s = pl.dict();
                pl.set(s, "name", pl.str(name));
                pl.set(s, "padr", pl.num((int64_t)vmaddr));
                pl.set(s, "size", pl.num((int64_t)vmsize));
                pl.set(s, "foff", pl.num((int64_t)fileoff));
                pl.set(s, "fsze", pl.num((int64_t)filesize));
                pl.set(s, "perm", pl.num(initprot));
                pl.push(segs, s);
            }
        } else if (cmd == 0xd /* LC_ID_DYLIB */ && size >= 24) {
            const uint32_t at = *(const uint32_t *)(c + 8);
            if (at < size) install.assign((const char *)c + at, strnlen((const char *)c + at, size - at));
        } else if (cmd == 0x1b /* LC_UUID */ && size >= 24) {
            uuid = c + 8;
        }
        off += size;
    }
    if (text) pl.set(img, "padr", pl.num((int64_t)text));
    if (!install.empty()) pl.set(img, "name", pl.str(install));
    if (uuid) pl.set(img, "uuid", pl.data(uuid, 16));
    if (segs) pl.set(img, "segs", segs);
    pl.push(imgs, img);
    return true;
}

}  // namespace

bool atlas_wanted(u64 n, const u64 *paths) {
    static std::atomic<bool> on{false};
    if (on.load(std::memory_order_relaxed)) return true;
    static const char kSuffix[] = "/Dyld.framework/Dyld";
    for (u64 k = 0; paths && k < n; k++) {
        const std::string p = rd_str(paths[k]);
        if (p.size() >= sizeof kSuffix - 1 && !p.compare(p.size() - (sizeof kSuffix - 1), sizeof kSuffix - 1, kSuffix)) {
            on = true;
            return true;
        }
    }
    return false;
}

void atlas_set_paths(const std::string &root, const std::string &cache) {
    g_root = root;
    while (g_root.size() > 1 && g_root.back() == '/') g_root.pop_back();
    g_cache.clear();
    for (char c : cache)
        if (c != '/' || g_cache.empty() || g_cache.back() != '/') g_cache += c;
}

void atlas_publish(u64 *infos, uint32_t count, u64 dyld_mh, const std::string &dyld_path) {
    static const bool off = getenv("X86SIM_A64_ATLAS") && atoi(getenv("X86SIM_A64_ATLAS")) == 0;
    infos[38] = infos[39] = 0;
    if (off) return;
    const u64 stamp = infos[23];
    std::lock_guard<std::mutex> lk(g_mu);
    if (!g_atlases.empty() && stamp == g_last_stamp && count == g_last_count) {
        infos[38] = (u64)g_atlases.back().data();
        infos[39] = g_atlases.back().size();
        return;
    }
    const u64 *array = (const u64 *)infos[1];
    const uint8_t *bytes = (const uint8_t *)infos;
    const u64 cache_base = infos[22], slide = infos[19];
    const CacheIndex *ci = cache_base ? &cache_index(cache_base, slide) : nullptr;
    std::vector<uint8_t> bitmap(ci && ci->count ? (ci->count + 7) / 8 : 0);

    BPList pl;
    const uint32_t root = pl.dict(), imgs = pl.arr();
    pl.set(root, "imgs", imgs);
    uint32_t n = 0;
    for (uint32_t i = 0; array && i < count; i++) {
        const u64 mh = array[3 * i];
        uint32_t flags = 0;
        if (!rd(mh + 24, &flags, 4)) continue;
        if (flags & 0x80000000u /* MH_DYLIB_IN_CACHE */) {
            if (ci) {
                auto it = ci->by_addr.find(mh);
                if (it != ci->by_addr.end()) bitmap[it->second / 8] |= (uint8_t)(1u << (it->second % 8));
            }
            continue;
        }
        if (add_image(pl, imgs, mh, rd_str(array[3 * i + 1]))) n++;
        if (i == 0 && dyld_mh && !dyld_path.empty() && add_image(pl, imgs, dyld_mh, dyld_path)) n++;
    }
    int64_t state = 0x10;
    if (bytes[25]) state = infos[14] != count ? 0x50 : 0x30;
    if (infos[7]) state = infos[8] ? 0x20 : 0x60;
    pl.set(root, "flag", pl.num(0));
    pl.set(root, "time", pl.num((int64_t)stamp));
    pl.set(root, "proc", pl.num(getpid()));
    pl.set(root, "stat", pl.num(state));
    pl.set(root, "plat", pl.num(*(const uint32_t *)(bytes + 320)));
    pl.set(root, "init", pl.num(1));
    if (!g_root.empty()) {
        const uint32_t env = pl.dict();
        pl.set(env, "root", pl.str(g_root));
        pl.set(root, "envp", env);
    }
    if (ci && ci->count && !g_cache.empty()) {
        const uint32_t dsc = pl.dict();
        pl.set(dsc, "addr", pl.num((int64_t)cache_base));
        pl.set(dsc, "file", pl.str(g_cache));
        pl.set(dsc, "uuid", pl.data(bytes + 160, 16));
        pl.set(dsc, "bitm", pl.data(bitmap.data(), bitmap.size()));
        pl.set(root, "dsc1", dsc);
    }
    std::vector<uint8_t> atlas;
    aar_file(atlas, "process.plist", pl.encode(root));
    if (getenv("X86SIM_A64_ATLAS_LOG")) {
        size_t in_cache = 0;
        for (uint8_t b : bitmap) in_cache += (size_t)__builtin_popcount(b);
        logf("atlas: %u images outside the shared cache, %zu in it, %zu bytes", n, in_cache, atlas.size());
    }
    g_atlases.push_back(std::move(atlas));
    while (g_atlases.size() > 8) g_atlases.pop_front();
    g_last_stamp = stamp;
    g_last_count = count;
    infos[38] = (u64)g_atlases.back().data();
    infos[39] = g_atlases.back().size();
}

}  // namespace a64
