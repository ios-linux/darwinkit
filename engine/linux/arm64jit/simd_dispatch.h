// x86Sim Wave R (#133): Runtime CPUID-gated SIMD dispatch (AVX2 + F16C + AVX-512 fast paths)
// with zero illegal-instruction (SIGILL) risk on baseline SSE4.1 / ARM64 / Windows CPUs.
#pragma once

#include <cstddef>
#include <cstdint>
#include <cstring>

#if defined(__x86_64__) || defined(_M_X64)
#define A64_ARCH_X86_64 1
#else
#define A64_ARCH_X86_64 0
#endif

#if defined(__aarch64__) || defined(_M_ARM64)
#define A64_ARCH_ARM64 1
#else
#define A64_ARCH_ARM64 0
#endif

namespace a64::simd {

struct CpuSimdCaps {
    bool sse41 = false;
    bool popcnt = false;
    bool avx2 = false;
    bool f16c = false;
    bool fma = false;
    bool avx512f = false;
    bool avx512bw = false;
    bool avx512vl = false;
    bool avx512dq = false;
    bool avx512vnni = false;
    bool avx512fp16 = false;
    bool neon = false;

    bool has_avx2_f16c() const { return avx2 && f16c && popcnt; }
    bool has_avx512_core() const { return avx512f && avx512bw && avx512vl && avx512dq; }
};

enum class SimdTier : uint8_t {
    Scalar = 0,
    Sse41 = 1,
    Avx2F16c = 2,
    Avx512 = 3,
    Neon = 4,
};

const CpuSimdCaps &cpu_caps();
SimdTier active_tier();
const char *tier_name(SimdTier tier);

// Runtime-dispatched pixel / buffer fast paths (scalar / AVX2 / AVX-512):
// Copies `count` 32-bit RGBA/BGRA pixels; when `swap_rb` is true, swaps channels R and B.
void copy_pixels_rgba32(uint8_t *dst, const uint8_t *src, size_t pixel_count, bool swap_rb);

// Batch IEEE-754 binary16 -> binary32 conversion (F16C / AVX-512 / scalar fp16conv fallback).
void batch_f16_to_f32(float *dst, const uint16_t *src, size_t count);

// Batch IEEE-754 binary32 -> binary16 (round-to-nearest-even) conversion.
void batch_f32_to_f16(uint16_t *dst, const float *src, size_t count);

// Counts bytes in [a, b) differing by more than `tol` (used by astc verify & image diff fast paths).
size_t count_bytes_diff_gt(const uint8_t *a, const uint8_t *b, size_t len, uint8_t tol);

// Explicit scalar reference kernels (exposed for unit tests & differential SIMD verification).
void copy_pixels_rgba32_scalar(uint8_t *dst, const uint8_t *src, size_t pixel_count, bool swap_rb);
void batch_f16_to_f32_scalar(float *dst, const uint16_t *src, size_t count);
void batch_f32_to_f16_scalar(uint16_t *dst, const float *src, size_t count);
size_t count_bytes_diff_gt_scalar(const uint8_t *a, const uint8_t *b, size_t len, uint8_t tol);

}  // namespace a64::simd
