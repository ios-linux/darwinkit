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
constexpr uint32_t kTraceMagic = 0x31464441u;  // "ADF1"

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
inline bool f64_bits_isnan(uint64_t u) {
    return ((u & 0x7ff0000000000000ull) == 0x7ff0000000000000ull) && ((u & 0x000fffffffffffffull) != 0);
}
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
    if ((w & 0x7fe0fc00u) == 0x1ac02000u) {
        static const char *const kSh[4] = {"lslv", "lsrv", "asrv", "rorv"};
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u", kSh[(w >> 10) & 3u], p, rd, p, rn, p, rm);
        return buf;
    }
    if ((w & 0x7fe0fc00u) == 0x1ac00800u) {
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u", ((w >> 10) & 1u) ? "sdiv" : "udiv", p, rd, p, rn, p, rm);
        return buf;
    }
    if ((w & 0x7f000000u) == 0x11000000u || (w & 0x7f000000u) == 0x51000000u ||
        (w & 0x7f000000u) == 0x31000000u || (w & 0x7f000000u) == 0x71000000u) {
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
    if ((w & 0x1f200000u) == 0x0a000000u) {
        static const char *const kLog[4] = {"and", "orr", "eor", "ands"};
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u", kLog[(w >> 29) & 3u], p, rd, p, rn, p, rm);
        return buf;
    }
    if ((w & 0x7f800000u) == 0x53000000u || (w & 0x7f800000u) == 0x13000000u) {
        const bool is_s = ((w >> 30) & 1u) == 0;
        const uint32_t immr = (w >> 16) & 63u;
        const uint32_t imms = (w >> 10) & 63u;
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, #%u, #%u", is_s ? "sbfm" : "ubfm", p, rd, p, rn, immr, imms);
        return buf;
    }
    if ((w & 0x7fe08000u) == 0x1b000000u) {
        const uint32_t ra = (w >> 10) & 31u;
        const bool msub = ((w >> 15) & 1u) != 0;
        std::snprintf(buf, sizeof buf, "%s %c%u, %c%u, %c%u, %c%u", msub ? "msub" : "madd", p, rd, p, rn, p, rm, p, ra);
        return buf;
    }
    if ((w & 0x5fe00c00u) == 0x1a800000u) {
        std::snprintf(buf, sizeof buf, "csel_family %c%u, %c%u, %c%u, cond=%u", p, rd, p, rn, p, rm, (w >> 12) & 15u);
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
    if ((w & 0x9f200400u) == 0x0e200400u || (w & 0x9f200400u) == 0x0e400400u) {
        std::snprintf(buf, sizeof buf, "neon_vec v%u, v%u, v%u (raw=%08x)", rd, rn, rm, w);
        return buf;
    }
    std::snprintf(buf, sizeof buf, ".word 0x%08x", w);
    return buf;
}

struct TraceCase {
    uint64_t seed = 0;
    std::vector<uint32_t> insns;
    CpuState input{};
    CpuState expected{};
};

inline bool write_trace_file(const std::string &path, const std::vector<TraceCase> &cases) {
    std::FILE *f = std::fopen(path.c_str(), "wb");
    if (!f) return false;
    const uint32_t magic = kTraceMagic;
    const uint32_t count = static_cast<uint32_t>(cases.size());
    bool ok = std::fwrite(&magic, 4, 1, f) == 1 && std::fwrite(&count, 4, 1, f) == 1;
    for (const auto &tc : cases) {
        const uint32_t n = static_cast<uint32_t>(tc.insns.size());
        ok = ok && std::fwrite(&tc.seed, 8, 1, f) == 1 && std::fwrite(&n, 4, 1, f) == 1 &&
             (n == 0 || std::fwrite(tc.insns.data(), 4, n, f) == n) &&
             std::fwrite(&tc.input, sizeof(CpuState), 1, f) == 1 &&
             std::fwrite(&tc.expected, sizeof(CpuState), 1, f) == 1;
        if (!ok) break;
    }
    if (std::fclose(f) != 0) ok = false;
    return ok;
}

inline bool read_trace_file(const std::string &path, std::vector<TraceCase> &cases) {
    std::FILE *f = std::fopen(path.c_str(), "rb");
    if (!f) return false;
    uint32_t magic = 0, count = 0;
    if (std::fread(&magic, 4, 1, f) != 1 || std::fread(&count, 4, 1, f) != 1 || magic != kTraceMagic || count > 2000000u) {
        std::fclose(f);
        return false;
    }
    cases.clear();
    cases.reserve(count);
    bool ok = true;
    for (uint32_t i = 0; i < count; i++) {
        TraceCase tc{};
        uint32_t n = 0;
        if (std::fread(&tc.seed, 8, 1, f) != 1 || std::fread(&n, 4, 1, f) != 1 || n > 1024u) {
            ok = false;
            break;
        }
        tc.insns.resize(n);
        if ((n > 0 && std::fread(tc.insns.data(), 4, n, f) != n) ||
            std::fread(&tc.input, sizeof(CpuState), 1, f) != 1 ||
            std::fread(&tc.expected, sizeof(CpuState), 1, f) != 1) {
            ok = false;
            break;
        }
        cases.push_back(std::move(tc));
    }
    std::fclose(f);
    return ok;
}

}  // namespace a64diff
