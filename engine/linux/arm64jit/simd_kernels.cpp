// x86Sim Wave R (#133): Runtime CPUID-gated AVX2+F16C and AVX-512 fast-path kernels.
// Every AVX2 / F16C / AVX-512 instruction is isolated inside an explicitly targeted function
// and ONLY entered after verifying CPUID + OSXSAVE XCR0 bits at runtime.
#include "simd_dispatch.h"
#include "fp16conv.h"

#include <cstdlib>
#include <cstring>

#if A64_ARCH_X86_64
#if defined(_MSC_VER)
#include <intrin.h>
#include <immintrin.h>
#else
#include <cpuid.h>
#include <immintrin.h>
#endif
#endif

namespace a64::simd {

namespace {

#if A64_ARCH_X86_64
inline void x86_cpuid(uint32_t leaf, uint32_t subleaf, uint32_t out[4]) {
#if defined(_MSC_VER)
    int r[4] = {0, 0, 0, 0};
    __cpuidex(r, static_cast<int>(leaf), static_cast<int>(subleaf));
    for (int i = 0; i < 4; i++) out[i] = static_cast<uint32_t>(r[i]);
#else
    __cpuid_count(leaf, subleaf, out[0], out[1], out[2], out[3]);
#endif
}

inline uint64_t x86_xgetbv0() {
#if defined(_MSC_VER)
    return _xgetbv(0);
#else
    uint32_t eax = 0, edx = 0;
    __asm__ __volatile__("xgetbv" : "=a"(eax), "=d"(edx) : "c"(0));
    return (static_cast<uint64_t>(edx) << 32) | eax;
#endif
}

CpuSimdCaps probe_x86_caps() {
    CpuSimdCaps c{};
    uint32_t r[4] = {0, 0, 0, 0};
    x86_cpuid(0, 0, r);
    const uint32_t max_leaf = r[0];
    if (max_leaf < 1) return c;

    x86_cpuid(1, 0, r);
    const uint32_t ecx1 = r[2];
    c.sse41 = ((ecx1 >> 19) & 1u) != 0;
    c.popcnt = ((ecx1 >> 23) & 1u) != 0;
    const bool osxsave = ((ecx1 >> 27) & 1u) != 0;
    const bool avx = ((ecx1 >> 28) & 1u) != 0;
    const bool f16c_bit = ((ecx1 >> 29) & 1u) != 0;
    const bool fma_bit = ((ecx1 >> 12) & 1u) != 0;

    bool os_avx = false;
    bool os_avx512 = false;
    if (osxsave) {
        const uint64_t xcr0 = x86_xgetbv0();
        os_avx = (xcr0 & 0x6ull) == 0x6ull;          // XMM + YMM
        os_avx512 = os_avx && ((xcr0 & 0xe0ull) == 0xe0ull);  // OPMASK + ZMM_Hi256 + Hi16_ZMM
    }

    if (os_avx && avx) {
        c.f16c = f16c_bit;
        c.fma = fma_bit;
        if (max_leaf >= 7) {
            x86_cpuid(7, 0, r);
            const uint32_t ebx7 = r[1];
            const uint32_t ecx7 = r[2];
            const uint32_t edx7 = r[3];
            c.avx2 = ((ebx7 >> 5) & 1u) != 0;
            if (os_avx512) {
                c.avx512f = ((ebx7 >> 16) & 1u) != 0;
                c.avx512dq = ((ebx7 >> 17) & 1u) != 0;
                c.avx512bw = ((ebx7 >> 30) & 1u) != 0;
                c.avx512vl = ((ebx7 >> 31) & 1u) != 0;
                c.avx512vnni = ((ecx7 >> 11) & 1u) != 0;
                c.avx512fp16 = ((edx7 >> 23) & 1u) != 0;
            }
        }
    }
    return c;
}

#if defined(__GNUC__) || defined(__clang__)
#define A64_TARGET_AVX2_F16C __attribute__((target("avx2,f16c")))
#define A64_TARGET_AVX512 __attribute__((target("avx512f,avx512bw,avx512vl,avx512dq,avx2,f16c")))
#else
#define A64_TARGET_AVX2_F16C
#define A64_TARGET_AVX512
#endif

A64_TARGET_AVX2_F16C
void copy_pixels_rgba32_avx2(uint8_t *dst, const uint8_t *src, size_t pixel_count, bool swap_rb) {
    if (!swap_rb) {
        std::memcpy(dst, src, pixel_count * 4u);
        return;
    }
    const __m256i shuf = _mm256_setr_epi8(
        2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15,
        2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15);
    size_t i = 0;
    for (; i + 8 <= pixel_count; i += 8) {
        __m256i v = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(src + i * 4u));
        v = _mm256_shuffle_epi8(v, shuf);
        _mm256_storeu_si256(reinterpret_cast<__m256i *>(dst + i * 4u), v);
    }
    if (i < pixel_count) copy_pixels_rgba32_scalar(dst + i * 4u, src + i * 4u, pixel_count - i, true);
}

A64_TARGET_AVX512
void copy_pixels_rgba32_avx512(uint8_t *dst, const uint8_t *src, size_t pixel_count, bool swap_rb) {
    if (!swap_rb) {
        std::memcpy(dst, src, pixel_count * 4u);
        return;
    }
    const __m512i shuf = _mm512_broadcast_i32x4(
        _mm_setr_epi8(2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15));
    size_t i = 0;
    for (; i + 16 <= pixel_count; i += 16) {
        __m512i v = _mm512_loadu_si512(reinterpret_cast<const void *>(src + i * 4u));
        v = _mm512_shuffle_epi8(v, shuf);
        _mm512_storeu_si512(reinterpret_cast<void *>(dst + i * 4u), v);
    }
    if (i < pixel_count) copy_pixels_rgba32_avx2(dst + i * 4u, src + i * 4u, pixel_count - i, true);
}

A64_TARGET_AVX2_F16C
void batch_f16_to_f32_f16c(float *dst, const uint16_t *src, size_t count) {
    size_t i = 0;
    for (; i + 8 <= count; i += 8) {
        const __m128i h = _mm_loadu_si128(reinterpret_cast<const __m128i *>(src + i));
        const __m256 f = _mm256_cvtph_ps(h);
        _mm256_storeu_ps(dst + i, f);
    }
    if (i < count) batch_f16_to_f32_scalar(dst + i, src + i, count - i);
}

A64_TARGET_AVX512
void batch_f16_to_f32_avx512(float *dst, const uint16_t *src, size_t count) {
    size_t i = 0;
    for (; i + 16 <= count; i += 16) {
        const __m256i h = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(src + i));
        const __m512 f = _mm512_cvtph_ps(h);
        _mm512_storeu_ps(dst + i, f);
    }
    if (i < count) batch_f16_to_f32_f16c(dst + i, src + i, count - i);
}

A64_TARGET_AVX2_F16C
void batch_f32_to_f16_f16c(uint16_t *dst, const float *src, size_t count) {
    size_t i = 0;
    for (; i + 8 <= count; i += 8) {
        const __m256 f = _mm256_loadu_ps(src + i);
        const __m128i h = _mm256_cvtps_ph(f, _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC);
        _mm_storeu_si128(reinterpret_cast<__m128i *>(dst + i), h);
    }
    if (i < count) batch_f32_to_f16_scalar(dst + i, src + i, count - i);
}

A64_TARGET_AVX512
void batch_f32_to_f16_avx512(uint16_t *dst, const float *src, size_t count) {
    size_t i = 0;
    for (; i + 16 <= count; i += 16) {
        const __m512 f = _mm512_loadu_ps(src + i);
        const __m256i h = _mm512_cvtps_ph(f, _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC);
        _mm256_storeu_si256(reinterpret_cast<__m256i *>(dst + i), h);
    }
    if (i < count) batch_f32_to_f16_f16c(dst + i, src + i, count - i);
}

A64_TARGET_AVX2_F16C
size_t count_bytes_diff_gt_avx2(const uint8_t *a, const uint8_t *b, size_t len, uint8_t tol) {
    size_t bad = 0;
    size_t i = 0;
    const __m256i vtol = _mm256_set1_epi8(static_cast<char>(tol));
    const __m256i vzero = _mm256_setzero_si256();
    for (; i + 32 <= len; i += 32) {
        const __m256i va = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(a + i));
        const __m256i vb = _mm256_loadu_si256(reinterpret_cast<const __m256i *>(b + i));
        // |a - b| = subs_epu8(a, b) | subs_epu8(b, a); exceeding tol iff subs_epu8(diff, tol) != 0.
        const __m256i diff = _mm256_or_si256(_mm256_subs_epu8(va, vb), _mm256_subs_epu8(vb, va));
        const __m256i over = _mm256_subs_epu8(diff, vtol);
        const __m256i eq0 = _mm256_cmpeq_epi8(over, vzero);
        const uint32_t mask = ~static_cast<uint32_t>(_mm256_movemask_epi8(eq0));
#if defined(_MSC_VER)
        bad += static_cast<size_t>(__popcnt(mask));
#else
        bad += static_cast<size_t>(__builtin_popcount(mask));
#endif
    }
    if (i < len) bad += count_bytes_diff_gt_scalar(a + i, b + i, len - i, tol);
    return bad;
}

A64_TARGET_AVX512
size_t count_bytes_diff_gt_avx512(const uint8_t *a, const uint8_t *b, size_t len, uint8_t tol) {
    size_t bad = 0;
    size_t i = 0;
    const __m512i vtol = _mm512_set1_epi8(static_cast<char>(tol));
    for (; i + 64 <= len; i += 64) {
        const __m512i va = _mm512_loadu_si512(reinterpret_cast<const void *>(a + i));
        const __m512i vb = _mm512_loadu_si512(reinterpret_cast<const void *>(b + i));
        const __m512i diff = _mm512_or_si512(_mm512_subs_epu8(va, vb), _mm512_subs_epu8(vb, va));
        const __mmask64 m = _mm512_cmpgt_epu8_mask(diff, vtol);
#if defined(_MSC_VER)
        bad += static_cast<size_t>(__popcnt64(m));
#else
        bad += static_cast<size_t>(__builtin_popcountll(m));
#endif
    }
    if (i < len) bad += count_bytes_diff_gt_avx2(a + i, b + i, len - i, tol);
    return bad;
}
#endif

}  // namespace

const CpuSimdCaps &cpu_caps() {
    static const CpuSimdCaps caps = [] {
#if A64_ARCH_X86_64
        return probe_x86_caps();
#elif A64_ARCH_ARM64
        CpuSimdCaps c{};
        c.neon = true;
        return c;
#else
        return CpuSimdCaps{};
#endif
    }();
    return caps;
}

SimdTier active_tier() {
    static const SimdTier tier = [] {
        const CpuSimdCaps &c = cpu_caps();
        char ov_buf[32] = {};
#if defined(_MSC_VER)
        char *raw_ov = nullptr;
        size_t raw_len = 0;
        if (_dupenv_s(&raw_ov, &raw_len, "X86SIM_A64_ASTC_SIMD") == 0 && raw_ov) {
            const size_t n = raw_len > 0 && raw_len < sizeof(ov_buf) ? raw_len - 1 : sizeof(ov_buf) - 1;
            std::memcpy(ov_buf, raw_ov, n);
            ov_buf[n] = '\0';
            std::free(raw_ov);
        }
        const char *ov = ov_buf[0] ? ov_buf : nullptr;
#else
        (void)ov_buf;
        const char *ov = std::getenv("X86SIM_A64_ASTC_SIMD");
#endif
        if (ov && std::strcmp(ov, "scalar") == 0) return SimdTier::Scalar;
#if A64_ARCH_X86_64
        if (ov && std::strcmp(ov, "sse41") == 0) return c.sse41 ? SimdTier::Sse41 : SimdTier::Scalar;
        if (ov && std::strcmp(ov, "avx2") == 0) {
            return c.has_avx2_f16c() ? SimdTier::Avx2F16c : (c.sse41 ? SimdTier::Sse41 : SimdTier::Scalar);
        }
        if (c.has_avx512_core() && c.avx2 && c.f16c) return SimdTier::Avx512;
        if (c.has_avx2_f16c()) return SimdTier::Avx2F16c;
        if (c.sse41) return SimdTier::Sse41;
        return SimdTier::Scalar;
#elif A64_ARCH_ARM64
        (void)c;
        return SimdTier::Neon;
#else
        return SimdTier::Scalar;
#endif
    }();
    return tier;
}

const char *tier_name(SimdTier tier) {
    switch (tier) {
    case SimdTier::Scalar: return "scalar";
    case SimdTier::Sse41: return "sse4.1";
    case SimdTier::Avx2F16c: return "avx2+f16c";
    case SimdTier::Avx512: return "avx512";
    case SimdTier::Neon: return "neon";
    }
    return "unknown";
}

void copy_pixels_rgba32_scalar(uint8_t *dst, const uint8_t *src, size_t pixel_count, bool swap_rb) {
    if (!swap_rb) {
        std::memcpy(dst, src, pixel_count * 4u);
        return;
    }
    for (size_t i = 0; i < pixel_count; i++) {
        const size_t o = i * 4u;
        const uint8_t b0 = src[o + 0];
        const uint8_t b1 = src[o + 1];
        const uint8_t b2 = src[o + 2];
        const uint8_t b3 = src[o + 3];
        dst[o + 0] = b2;
        dst[o + 1] = b1;
        dst[o + 2] = b0;
        dst[o + 3] = b3;
    }
}

void batch_f16_to_f32_scalar(float *dst, const uint16_t *src, size_t count) {
    for (size_t i = 0; i < count; i++) dst[i] = fp16conv::h2f(src[i]);
}

void batch_f32_to_f16_scalar(uint16_t *dst, const float *src, size_t count) {
    for (size_t i = 0; i < count; i++) dst[i] = fp16conv::f2h(src[i]);
}

size_t count_bytes_diff_gt_scalar(const uint8_t *a, const uint8_t *b, size_t len, uint8_t tol) {
    size_t bad = 0;
    for (size_t i = 0; i < len; i++) {
        const int d = static_cast<int>(a[i]) - static_cast<int>(b[i]);
        const unsigned ad = static_cast<unsigned>(d < 0 ? -d : d);
        if (ad > tol) bad++;
    }
    return bad;
}

void copy_pixels_rgba32(uint8_t *dst, const uint8_t *src, size_t pixel_count, bool swap_rb) {
#if A64_ARCH_X86_64
    const SimdTier t = active_tier();
    if (t == SimdTier::Avx512) {
        copy_pixels_rgba32_avx512(dst, src, pixel_count, swap_rb);
        return;
    }
    if (t == SimdTier::Avx2F16c) {
        copy_pixels_rgba32_avx2(dst, src, pixel_count, swap_rb);
        return;
    }
#endif
    copy_pixels_rgba32_scalar(dst, src, pixel_count, swap_rb);
}

void batch_f16_to_f32(float *dst, const uint16_t *src, size_t count) {
#if A64_ARCH_X86_64
    const SimdTier t = active_tier();
    if (t == SimdTier::Avx512) {
        batch_f16_to_f32_avx512(dst, src, count);
        return;
    }
    if (t == SimdTier::Avx2F16c) {
        batch_f16_to_f32_f16c(dst, src, count);
        return;
    }
#endif
    batch_f16_to_f32_scalar(dst, src, count);
}

void batch_f32_to_f16(uint16_t *dst, const float *src, size_t count) {
#if A64_ARCH_X86_64
    const SimdTier t = active_tier();
    if (t == SimdTier::Avx512) {
        batch_f32_to_f16_avx512(dst, src, count);
        return;
    }
    if (t == SimdTier::Avx2F16c) {
        batch_f32_to_f16_f16c(dst, src, count);
        return;
    }
#endif
    batch_f32_to_f16_scalar(dst, src, count);
}

size_t count_bytes_diff_gt(const uint8_t *a, const uint8_t *b, size_t len, uint8_t tol) {
#if A64_ARCH_X86_64
    const SimdTier t = active_tier();
    if (t == SimdTier::Avx512) return count_bytes_diff_gt_avx512(a, b, len, tol);
    if (t == SimdTier::Avx2F16c) return count_bytes_diff_gt_avx2(a, b, len, tol);
#endif
    return count_bytes_diff_gt_scalar(a, b, len, tol);
}

}  // namespace a64::simd
