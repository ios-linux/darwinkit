// Wave R (E16): a64diff shared state, NaN-aware differential comparator, disassembler,
// and binary trace serialization for ubuntu-24.04-arm <-> ubuntu-24.04 x86-64 differential testing.
#pragma once

#include <array>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <vector>

namespace a64diff {

constexpr size_t kScratchBytes = 4096;
constexpr uint32_t kTraceMagicV1 = 0x31464441u;  // "ADF1" (legacy dense format)
constexpr uint32_t kTraceMagicV2 = 0x32464441u;  // "ADF2" (compact delta format: ~200-350 B/block!)
constexpr uint32_t kTraceMagic = kTraceMagicV2;

enum class NanMode : uint8_t {
    Canonical = 0,  // Matches production Unsafe_InaccurateNaN: isnan(a) == isnan(b)
    Strict = 1,     // Matches X86SIM_A64_STRICT_NAN=1: exact bit-for-bit NaN equality
};

struct alignas(16) CpuState {
    uint64_t x[29]{};        // x0..x27 general regs; x28 reserved as sandbox scratch base
    uint32_t nzcv = 0;       // top 4 bits (31:N, 30:Z, 29:C, 28:V)
    uint32_t pad = 0;
    uint64_t v[32][2]{};     // v0..v31 128-bit SIMD/FP regs
    uint8_t mem[kScratchBytes]{};
};

struct DiffReport {
    bool match = true;
    std::string summary;
};

inline bool f32_bits_isnan(uint32_t u) { return ((u & 0x7f800000u) == 0x7f800000u) && ((u & 0x007fffffu) != 0); }
inline bool f32_bits_issnan(uint32_t u) { return f32_bits_isnan(u) && ((u & 0x00400000u) == 0); }
inline bool f64_bits_isnan(uint64_t u) {
    return ((u & 0x7ff0000000000000ull) == 0x7ff0000000000000ull) && ((u & 0x000fffffffffffffull) != 0);
}
inline bool f64_bits_issnan(uint64_t u) { return f64_bits_isnan(u) && ((u & 0x0008000000000000ull) == 0); }
inline bool f16_bits_isnan(uint16_t u) { return ((u & 0x7c00u) == 0x7c00u) && ((u & 0x03ffu) != 0); }

inline bool vec_lane_match(const uint64_t a[2], const uint64_t b[2], NanMode mode) {
    if (a[0] == b[0] && a[1] == b[1]) return true;
    if (mode == NanMode::Strict) return false;
    // Canonical NaN mode: accept two differing NaN bit patterns in f64, f32, or f16 lanes.
    bool f64_ok = true;
    for (int i = 0; i < 2; i++) {
        if (a[i] != b[i] && !(f64_bits_isnan(a[i]) && f64_bits_isnan(b[i]))) {
            f64_ok = false;
            break;
        }
    }
    if (f64_ok) return true;

    uint32_t a32[4], b32[4];
    std::memcpy(a32, a, 16);
    std::memcpy(b32, b, 16);
    bool f32_ok = true;
    for (int i = 0; i < 4; i++) {
        if (a32[i] != b32[i] && !(f32_bits_isnan(a32[i]) && f32_bits_isnan(b32[i]))) {
            f32_ok = false;
            break;
        }
    }
    if (f32_ok) return true;

    uint16_t a16[8], b16[8];
    std::memcpy(a16, a, 16);
    std::memcpy(b16, b, 16);
    for (int i = 0; i < 8; i++) {
        if (a16[i] != b16[i] && !(f16_bits_isnan(a16[i]) && f16_bits_isnan(b16[i]))) return false;
    }
    return true;
}

inline DiffReport compare_states(const CpuState &ref, const CpuState &got, NanMode mode) {
    char buf[256];
    for (int i = 0; i < 28; i++) {
        if (ref.x[i] != got.x[i]) {
            std::snprintf(buf, sizeof buf, "x%d mismatch: ref=0x%016llx got=0x%016llx", i,
                          static_cast<unsigned long long>(ref.x[i]), static_cast<unsigned long long>(got.x[i]));
            return {false, buf};
        }
    }
    const uint32_t nz_ref = ref.nzcv & 0xf0000000u;
    const uint32_t nz_got = got.nzcv & 0xf0000000u;
    if (nz_ref != nz_got) {
        std::snprintf(buf, sizeof buf, "NZCV mismatch: ref=0x%08x got=0x%08x", nz_ref, nz_got);
        return {false, buf};
    }
    for (int i = 0; i < 32; i++) {
        if (!vec_lane_match(ref.v[i], got.v[i], mode)) {
            std::snprintf(buf, sizeof buf, "v%d mismatch: ref=%016llx:%016llx got=%016llx:%016llx", i,
                          static_cast<unsigned long long>(ref.v[i][1]), static_cast<unsigned long long>(ref.v[i][0]),
                          static_cast<unsigned long long>(got.v[i][1]), static_cast<unsigned long long>(got.v[i][0]));
            return {false, buf};
        }
    }
    for (size_t i = 0; i < kScratchBytes; i++) {
        if (ref.mem[i] != got.mem[i]) {
            std::snprintf(buf, sizeof buf, "mem[+%zu] mismatch: ref=0x%02x got=0x%02x", i, ref.mem[i], got.mem[i]);
            return {false, buf};
        }
    }
    return {true, ""};
}

inline std::string disasm_a64(uint32_t w) {
    char buf[96];
    const uint32_t rd = w & 31u;
    const uint32_t rn = (w >> 5) & 31u;
    const uint32_t rm = (w >> 16) & 31u;
    const char p = (w >> 31) ? 'x' : 'w';
    if (w == 0xd503201fu) return "nop";
    if ((w & 0x7fe0f000u) == 0x1ac02000u) {
        static const char *const kSh[4] = {"lslv", "lsrv", "asrv", "rorv"};
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u", kSh[(w >> 10) & 3u], p, rd, p, rn, p, rm);
        return buf;
    }
    if ((w & 0x7fe0f800u) == 0x1ac00800u) {
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u", ((w >> 10) & 1u) ? "sdiv" : "udiv", p, rd, p, rn, p, rm);
        return buf;
    }
    if ((w & 0x1f000000u) == 0x11000000u) {
        const bool sub = ((w >> 30) & 1u) != 0;
        const bool setf = ((w >> 29) & 1u) != 0;
        const uint32_t imm12 = (w >> 10) & 0xfffu;
        std::snprintf(buf, sizeof buf, "%s%s %c%u, %c%u, #%u", sub ? "sub" : "add", setf ? "s" : "", p, rd, p, rn, imm12);
        return buf;
    }
    if ((w & 0x1f200000u) == 0x0b000000u) {
        const bool sub = ((w >> 30) & 1u) != 0;
        const bool setf = ((w >> 29) & 1u) != 0;
        std::snprintf(buf, sizeof buf, "%s%s %c%u, %c%u, %c%u", sub ? "sub" : "add", setf ? "s" : "", p, rd, p, rn, p, rm);
        return buf;
    }
    if ((w & 0x1f000000u) == 0x0a000000u) {
        static const char *const kLog[8] = {"and", "bic", "orr", "orn", "eor", "eon", "ands", "bics"};
        const uint32_t idx = (((w >> 29) & 3u) << 1) | ((w >> 21) & 1u);
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u", kLog[idx], p, rd, p, rn, p, rm);
        return buf;
    }
    if ((w & 0x3f800000u) == 0x13000000u) {
        const bool is_s = ((w >> 30) & 1u) == 0;
        const uint32_t immr = (w >> 16) & 63u;
        const uint32_t imms = (w >> 10) & 63u;
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, #%u, #%u", is_s ? "sbfm" : "ubfm", p, rd, p, rn, immr, imms);
        return buf;
    }
    if ((w & 0x7fe00000u) == 0x1b000000u) {
        const uint32_t ra = (w >> 10) & 31u;
        const bool msub = ((w >> 15) & 1u) != 0;
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u, %c%u", msub ? "msub" : "madd", p, rd, p, rn, p, rm, p, ra);
        return buf;
    }
    if ((w & 0x3fe00800u) == 0x1a800000u) {
        static const char *const kCs[4] = {"csel", "csinc", "csinv", "csneg"};
        const uint32_t idx = (((w >> 30) & 1u) << 1) | ((w >> 10) & 1u);
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u, cond=%u", kCs[idx], p, rd, p, rn, p, rm, (w >> 12) & 15u);
        return buf;
    }
    if ((w & 0x7ffffc00u) >= 0x5ac00000u && (w & 0x7ffffc00u) <= 0x5ac01400u) {
        static const char *const k1[6] = {"rbit", "rev16", "rev32", "rev", "clz", "cls"};
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u", k1[(w >> 10) & 7u], p, rd, p, rn);
        return buf;
    }
    if ((w & 0xffc00000u) == 0xf9400000u || (w & 0xffc00000u) == 0xf9000000u) {
        const bool is_ldr = ((w >> 22) & 1u) != 0;
        std::snprintf(buf, sizeof buf, "%s x%u, [x%u, #%u]", is_ldr ? "ldr" : "str", rd, rn, ((w >> 10) & 0xfffu) * 8u);
        return buf;
    }
    if ((w & 0xff200c00u) == 0x1e200800u) {
        std::snprintf(buf, sizeof buf, "fp_scalar v%u, v%u, v%u (raw=%08x)", rd, rn, rm, w);
        return buf;
    }
    if ((w & 0xffe0fc00u) == 0x4e401400u || (w & 0xffe0fc00u) == 0x4ec01400u) {
        std::snprintf(buf, sizeof buf, "%s v%u.8h, v%u.8h, v%u.8h", ((w >> 23) & 1u) ? "fsub" : "fadd", rd, rn, rm);
        return buf;
    }
    if ((w & 0xffe0fc00u) == 0x4e20d400u || (w & 0xffe0fc00u) == 0x4ea0d400u ||
        (w & 0xffe0fc00u) == 0x6e20dc00u || (w & 0xffe0fc00u) == 0x4ea08400u ||
        (w & 0xffe0fc00u) == 0x6e201c00u) {
        std::snprintf(buf, sizeof buf, "neon_vec v%u, v%u, v%u (raw=%08x)", rd, rn, rm, w);
        return buf;
    }
    std::snprintf(buf, sizeof buf, ".word 0x%08x", w);
    return buf;
}

struct Rng {
    uint64_t state;
    explicit Rng(uint64_t seed) : state(seed ? seed : 0x9e3779b97f4a7c15ull) {}
    uint64_t next() {
        uint64_t z = (state += 0x9e3779b97f4a7c15ull);
        z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ull;
        z = (z ^ (z >> 27)) * 0x94d049bb133111ebull;
        return z ^ (z >> 31);
    }
    uint32_t u32(uint32_t bound) { return static_cast<uint32_t>(next() % bound); }
};

inline uint64_t interesting_u64(Rng &r) {
    static constexpr uint64_t kEdge[] = {
        0ull, 1ull, 31ull, 32ull, 62ull, 63ull, 64ull, 65ull, 127ull, 255ull,
        0x7fffffffull, 0x80000000ull, 0xffffffffull,
        0x7fffffffffffffffull, 0x8000000000000000ull, 0xffffffffffffffffull,
        0x0123456789abcdefull, 0xfedcba9876543210ull,
    };
    if (r.u32(3) == 0) return kEdge[r.u32(sizeof(kEdge) / sizeof(kEdge[0]))];
    return r.next();
}

inline uint32_t interesting_f32_bits(Rng &r) {
    static constexpr uint32_t kEdge[] = {
        0x00000000u, 0x80000000u, 0x3f800000u, 0xbf800000u, 0x40490fdbu,
        0x00000001u, 0x7f7fffffu, 0x7f800000u, 0xff800000u, 0x7fc00000u, 0x7fa00001u,
    };
    if (r.u32(3) == 0) return kEdge[r.u32(sizeof(kEdge) / sizeof(kEdge[0]))];
    return static_cast<uint32_t>(r.next());
}

inline CpuState random_state(Rng &r) {
    CpuState st{};
    for (int i = 0; i < 28; i++) st.x[i] = interesting_u64(r);
    st.nzcv = (r.u32(16) << 28);
    for (int i = 0; i < 32; i++) {
        uint32_t lanes[4] = {interesting_f32_bits(r), interesting_f32_bits(r),
                             interesting_f32_bits(r), interesting_f32_bits(r)};
        std::memcpy(st.v[i], lanes, 16);
    }
    for (size_t i = 0; i < kScratchBytes; i += 8) {
        const uint64_t w = r.next();
        std::memcpy(&st.mem[i], &w, 8);
    }
    return st;
}

struct TraceCase {
    uint64_t seed = 0;
    uint64_t input_seed = 0;  // Non-zero => input reconstructed deterministically from random_state(Rng(input_seed))!
    std::vector<uint32_t> insns;
    CpuState input{};
    CpuState expected{};
};

namespace detail_trace {

inline bool write_sparse_state(std::FILE *f, const CpuState &st, const CpuState *base) {
    uint32_t x_mask = 0;
    for (int i = 0; i < 28; i++) {
        const uint64_t ref = base ? base->x[i] : 0ull;
        if (st.x[i] != ref) x_mask |= (1u << i);
    }
    uint32_t v_mask = 0;
    for (int i = 0; i < 32; i++) {
        const uint64_t r0 = base ? base->v[i][0] : 0ull;
        const uint64_t r1 = base ? base->v[i][1] : 0ull;
        if (st.v[i][0] != r0 || st.v[i][1] != r1) v_mask |= (1u << i);
    }
    std::vector<uint16_t> mem_offs;
    std::vector<uint64_t> mem_vals;
    for (size_t off = 0; off < kScratchBytes; off += 8u) {
        uint64_t cur = 0, ref = 0;
        std::memcpy(&cur, &st.mem[off], 8);
        if (base) std::memcpy(&ref, &base->mem[off], 8);
        if (cur != ref) {
            mem_offs.push_back(static_cast<uint16_t>(off));
            mem_vals.push_back(cur);
        }
    }
    const uint16_t mc = static_cast<uint16_t>(mem_offs.size());
    if (std::fwrite(&x_mask, 4, 1, f) != 1 || std::fwrite(&v_mask, 4, 1, f) != 1 ||
        std::fwrite(&st.nzcv, 4, 1, f) != 1 || std::fwrite(&mc, 2, 1, f) != 1) {
        return false;
    }
    for (int i = 0; i < 28; i++) {
        if ((x_mask & (1u << i)) != 0 && std::fwrite(&st.x[i], 8, 1, f) != 1) return false;
    }
    for (int i = 0; i < 32; i++) {
        if ((v_mask & (1u << i)) != 0 && std::fwrite(st.v[i], 16, 1, f) != 1) return false;
    }
    for (size_t i = 0; i < mem_offs.size(); i++) {
        if (std::fwrite(&mem_offs[i], 2, 1, f) != 1 || std::fwrite(&mem_vals[i], 8, 1, f) != 1) return false;
    }
    return true;
}

inline bool read_sparse_state(std::FILE *f, CpuState &st, const CpuState *base) {
    if (base) st = *base;
    else st = CpuState{};
    uint32_t x_mask = 0, v_mask = 0;
    uint16_t mc = 0;
    if (std::fread(&x_mask, 4, 1, f) != 1 || std::fread(&v_mask, 4, 1, f) != 1 ||
        std::fread(&st.nzcv, 4, 1, f) != 1 || std::fread(&mc, 2, 1, f) != 1 || mc > kScratchBytes / 8u) {
        return false;
    }
    for (int i = 0; i < 28; i++) {
        if ((x_mask & (1u << i)) != 0 && std::fread(&st.x[i], 8, 1, f) != 1) return false;
    }
    for (int i = 0; i < 32; i++) {
        if ((v_mask & (1u << i)) != 0 && std::fread(st.v[i], 16, 1, f) != 1) return false;
    }
    for (uint16_t i = 0; i < mc; i++) {
        uint16_t off = 0;
        uint64_t val = 0;
        if (std::fread(&off, 2, 1, f) != 1 || std::fread(&val, 8, 1, f) != 1 || off + 8u > kScratchBytes) {
            return false;
        }
        std::memcpy(&st.mem[off], &val, 8);
    }
    return true;
}

}  // namespace detail_trace

// Compact ADF2 trace writer: seed-derived inputs take 0 bytes on disk (only 8B input_seed),
// custom inputs use sparse encoding, and expected state is stored strictly as a sparse delta
// over input (~200-350 bytes/block -> ~20-35 MB for 100k blocks instead of 977 MB!).
inline bool write_trace_file(const std::string &path, const std::vector<TraceCase> &cases) {
    std::FILE *f = std::fopen(path.c_str(), "wb");
    if (!f) return false;
    const uint32_t magic = kTraceMagicV2;
    const uint32_t count = static_cast<uint32_t>(cases.size());
    bool ok = std::fwrite(&magic, 4, 1, f) == 1 && std::fwrite(&count, 4, 1, f) == 1;
    for (const auto &tc : cases) {
        const uint32_t n = static_cast<uint32_t>(tc.insns.size());
        ok = ok && std::fwrite(&tc.seed, 8, 1, f) == 1 && std::fwrite(&tc.input_seed, 8, 1, f) == 1 &&
             std::fwrite(&n, 4, 1, f) == 1 && (n == 0 || std::fwrite(tc.insns.data(), 4, n, f) == n);
        if (ok && tc.input_seed == 0) {
            ok = detail_trace::write_sparse_state(f, tc.input, nullptr);
        }
        if (ok) {
            ok = detail_trace::write_sparse_state(f, tc.expected, &tc.input);
        }
        if (!ok) break;
    }
    if (std::fclose(f) != 0) ok = false;
    return ok;
}

inline bool read_trace_file(const std::string &path, std::vector<TraceCase> &cases) {
    std::FILE *f = std::fopen(path.c_str(), "rb");
    if (!f) return false;
    uint32_t magic = 0, count = 0;
    if (std::fread(&magic, 4, 1, f) != 1 || std::fread(&count, 4, 1, f) != 1 ||
        (magic != kTraceMagicV1 && magic != kTraceMagicV2) || count > 2000000u) {
        std::fclose(f);
        return false;
    }
    cases.clear();
    cases.reserve(count);
    bool ok = true;
    for (uint32_t i = 0; i < count; i++) {
        TraceCase tc{};
        uint32_t n = 0;
        if (std::fread(&tc.seed, 8, 1, f) != 1) {
            ok = false;
            break;
        }
        if (magic == kTraceMagicV2 && std::fread(&tc.input_seed, 8, 1, f) != 1) {
            ok = false;
            break;
        }
        if (std::fread(&n, 4, 1, f) != 1 || n > 1024u) {
            ok = false;
            break;
        }
        tc.insns.resize(n);
        if (n > 0 && std::fread(tc.insns.data(), 4, n, f) != n) {
            ok = false;
            break;
        }
        if (magic == kTraceMagicV2) {
            if (tc.input_seed != 0) {
                Rng ir(tc.input_seed);
                tc.input = random_state(ir);
            } else if (!detail_trace::read_sparse_state(f, tc.input, nullptr)) {
                ok = false;
                break;
            }
            if (!detail_trace::read_sparse_state(f, tc.expected, &tc.input)) {
                ok = false;
                break;
            }
        } else {
            if (std::fread(&tc.input, sizeof(CpuState), 1, f) != 1 ||
                std::fread(&tc.expected, sizeof(CpuState), 1, f) != 1) {
                ok = false;
                break;
            }
        }
        cases.push_back(std::move(tc));
    }
    std::fclose(f);
    return ok;
}

}  // namespace a64diff
